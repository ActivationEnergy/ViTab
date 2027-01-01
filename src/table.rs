use std::borrow::Cow;
use std::collections::HashMap;
use std::fs::File;
use std::io::{BufReader, Cursor, Read};
use std::path::Path;
use std::sync::{Arc, RwLock, Weak};

use rayon::prelude::*;

use crate::compress::{
    Compression, decompress_to_vec, decompress_to_vec_with_early_check,
    detect_binary_alignment_magic, format_byte_limit, max_decompress_bytes,
    open_decompressed_reader, peek_bgzf_binary_alignment_magic, peek_compression,
    strip_compression_ext, try_decompress_bgzf_parallel,
};
use crate::filetype::{FiletypeSource, InputFormat};

/// Result of loading or re-parsing a table with format provenance metadata.
#[derive(Debug)]
pub struct TableLoadOutcome {
    pub table: DataTable,
    pub filetype_source: FiletypeSource,
    pub weak_sam_hint: bool,
}

/// Options controlling how delimited text input is parsed into a [`DataTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoadOptions {
    pub delimiter: u8,
    pub has_header: bool,
    pub quote: Option<u8>,
}

impl Default for LoadOptions {
    fn default() -> Self {
        Self {
            delimiter: b'\t',
            has_header: true,
            quote: Some(b'"'),
        }
    }
}

/// Compact contiguous string column storage for derived/unpacked columns (`4B/row` + exact UTF-8 payload,
/// zero per-cell heap allocations). Automatically upgrades to `u64` offsets if payload exceeds 4 GiB.
#[derive(Debug, Clone)]
pub struct PackedCol {
    data: Arc<String>,
    ends: PackedOffsets,
    // Row insertions rebuild storage, but undo + re-creation must be distinct
    // even with exactly the same column name, kind and unpack provenance.
    creation: Arc<()>,
}

#[derive(Debug, Clone)]
enum PackedOffsets {
    U32(Arc<[u32]>),
    U64(Arc<[u64]>),
}

impl PackedCol {
    /// Builds a `PackedCol` from a `Vec<String>` padded/truncated to `num_rows`.
    pub fn from_strings(values: Vec<String>, num_rows: usize) -> Self {
        let total_bytes: usize = values.iter().take(num_rows).map(String::len).sum();
        let mut data = String::with_capacity(total_bytes);
        if total_bytes <= u32::MAX as usize {
            let mut ends = Vec::with_capacity(num_rows);
            for s in values.iter().take(num_rows) {
                data.push_str(s);
                ends.push(data.len() as u32);
            }
            let final_end = data.len() as u32;
            ends.resize(num_rows, final_end);
            Self::from_raw(data, ends)
        } else {
            let mut ends = Vec::with_capacity(num_rows);
            for s in values.iter().take(num_rows) {
                data.push_str(s);
                ends.push(data.len() as u64);
            }
            let final_end = data.len() as u64;
            ends.resize(num_rows, final_end);
            Self::from_raw_u64(data, ends)
        }
    }

    /// Builds a `PackedCol` directly from a pre-packed contiguous `String` and row-end offsets.
    pub fn from_raw(data: String, ends: Vec<u32>) -> Self {
        Self {
            data: Arc::new(data),
            ends: PackedOffsets::U32(Arc::from(ends)),
            creation: Arc::new(()),
        }
    }

    /// Builds a `PackedCol` directly from a pre-packed contiguous `String` and `u64` row-end offsets.
    pub fn from_raw_u64(data: String, ends: Vec<u64>) -> Self {
        Self {
            data: Arc::new(data),
            ends: PackedOffsets::U64(Arc::from(ends)),
            creation: Arc::new(()),
        }
    }

    /// Keep the creation identity across edits to the records of this column.
    pub(crate) fn replace_rows(&mut self, values: Vec<String>, row_count: usize) {
        let mut rebuilt = Self::from_strings(values, row_count);
        rebuilt.creation = self.creation.clone();
        *self = rebuilt;
    }

    #[inline]
    pub fn get(&self, row_idx: usize) -> Option<&str> {
        match &self.ends {
            PackedOffsets::U32(ends) => {
                let end = *ends.get(row_idx)? as usize;
                let start = if row_idx == 0 {
                    0
                } else {
                    ends[row_idx - 1] as usize
                };
                self.data.get(start..end)
            }
            PackedOffsets::U64(ends) => {
                let end = *ends.get(row_idx)? as usize;
                let start = if row_idx == 0 {
                    0
                } else {
                    ends[row_idx - 1] as usize
                };
                self.data.get(start..end)
            }
        }
    }

    #[inline]
    pub fn ptr_eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.data, &other.data)
    }
}

/// Table-level row backing storage: avoids per-row enum tag overhead (16B/row instead of 24B/row)
/// and holds a single zero-copy `Arc<String>` arena so cell slicing never re-validates UTF-8.
#[derive(Debug)]
enum RowBacking {
    Arena {
        arena: Arc<String>,
        bounds: Vec<(u64, u64)>,
        has_quotes: bool,
    },
    Owned(Vec<Box<[String]>>),
}

impl RowBacking {
    #[inline]
    fn len(&self) -> usize {
        match self {
            RowBacking::Arena { bounds, .. } => bounds.len(),
            RowBacking::Owned(rows) => rows.len(),
        }
    }
}

/// Biological/genomic delimited format inferred from file extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BioFormat {
    Standard,
    /// GFF / GFF3 / GTF: `#` comment/directive lines skipped and 9 standard headers assigned.
    Gff,
    /// VCF: `##` meta lines skipped so `#CHROM\tPOS...` becomes the header (stripping leading `#`).
    Vcf,
    /// Text SAM with a variable number of optional fields.
    Sam,
    /// UCSC BED (`.bed`, BED3..BED12+): skips `browser`/`track` directives & `#` comments,
    /// preserves explicit header rows, or assigns standard UCSC BED headers sized to column count.
    Bed,
    /// ENCODE narrowPeak (`.narrowPeak`, BED6+4).
    NarrowPeak,
    /// ENCODE broadPeak (`.broadPeak`, BED6+3).
    BroadPeak,
    /// UCSC bedGraph (`.bedGraph`, 4 columns).
    BedGraph,
}

impl BioFormat {
    /// Returns `true` for UCSC BED and BED-derived peak/signal formats.
    pub fn is_bed_like(self) -> bool {
        matches!(
            self,
            Self::Bed | Self::NarrowPeak | Self::BroadPeak | Self::BedGraph
        )
    }
}

const GFF_HEADERS: [&str; 9] = [
    "seqid",
    "source",
    "type",
    "start",
    "end",
    "score",
    "strand",
    "phase",
    "attributes",
];

const BED_HEADERS: [&str; 12] = [
    "chrom",
    "chromStart",
    "chromEnd",
    "name",
    "score",
    "strand",
    "thickStart",
    "thickEnd",
    "itemRgb",
    "blockCount",
    "blockSizes",
    "blockStarts",
];

const NARROW_PEAK_HEADERS: [&str; 10] = [
    "chrom",
    "chromStart",
    "chromEnd",
    "name",
    "score",
    "strand",
    "signalValue",
    "pValue",
    "qValue",
    "peak",
];

const BROAD_PEAK_HEADERS: [&str; 9] = [
    "chrom",
    "chromStart",
    "chromEnd",
    "name",
    "score",
    "strand",
    "signalValue",
    "pValue",
    "qValue",
];

const BEDGRAPH_HEADERS: [&str; 4] = ["chrom", "chromStart", "chromEnd", "value"];

/// Resolves a standard BED/narrowPeak/broadPeak/bedGraph header name (or synthetic `col_<N>`
/// beyond the format's base columns) to its 0-based column index.
pub(crate) fn bed_std_col_index(format: BioFormat, col_name: &str) -> Option<usize> {
    let base: &[&str] = match format {
        BioFormat::NarrowPeak => &NARROW_PEAK_HEADERS,
        BioFormat::BroadPeak => &BROAD_PEAK_HEADERS,
        BioFormat::BedGraph => &BEDGRAPH_HEADERS,
        _ => &BED_HEADERS,
    };
    if let Some(pos) = base.iter().position(|&h| h == col_name) {
        return Some(pos);
    }
    if let Some(rest) = col_name.strip_prefix("col_")
        && !rest.is_empty()
        && !rest.starts_with('0')
        && rest.bytes().all(|b| b.is_ascii_digit())
        && let Ok(n) = rest.parse::<usize>()
        && n > base.len()
    {
        return Some(n - 1);
    }
    None
}

/// Returns standard BED/narrowPeak/broadPeak/bedGraph headers sized to `col_count`
/// (appending `col_13`, `col_14`, ... for extra custom columns beyond the format spec).
pub fn bed_headers_for_format(format: BioFormat, col_count: usize) -> Vec<String> {
    let base: &[&str] = match format {
        BioFormat::NarrowPeak => &NARROW_PEAK_HEADERS,
        BioFormat::BroadPeak => &BROAD_PEAK_HEADERS,
        BioFormat::BedGraph => &BEDGRAPH_HEADERS,
        _ => &BED_HEADERS,
    };
    let mut out = Vec::with_capacity(col_count);
    for i in 0..col_count {
        if let Some(&name) = base.get(i) {
            out.push(name.to_string());
        } else {
            out.push(format!("col_{}", i + 1));
        }
    }
    out
}

/// Returns `true` if `line` is a strict UCSC BED display directive (`browser <cmd> ...` or
/// `track ... key=val ...`) separated by ASCII space (never tab), safe for auto-detection on stdin.
pub(crate) fn is_strict_bed_directive_line(line: &[u8]) -> bool {
    let trimmed = trim_leading_ascii_ws(line);
    if let Some(rest) = trimmed.strip_prefix(b"browser") {
        // Must be followed by ASCII space (never tab, to avoid hijacking `browser\t...` TSVs).
        if !rest.starts_with(b" ") || rest.contains(&b'\t') {
            return false;
        }
        let after = trim_leading_ascii_spaces(rest);
        let cmd_end = after
            .iter()
            .position(|b| b.is_ascii_whitespace())
            .unwrap_or(after.len());
        let cmd = &after[..cmd_end];
        return cmd.eq_ignore_ascii_case(b"position")
            || cmd.eq_ignore_ascii_case(b"hide")
            || cmd.eq_ignore_ascii_case(b"dense")
            || cmd.eq_ignore_ascii_case(b"pack")
            || cmd.eq_ignore_ascii_case(b"squish")
            || cmd.eq_ignore_ascii_case(b"full");
    }
    if let Some(rest) = trimmed.strip_prefix(b"track") {
        // Must be followed by ASCII space (never tab) and contain at least one `key=value` token.
        if !rest.starts_with(b" ") || rest.contains(&b'\t') {
            return false;
        }
        return track_has_kv_attr(rest);
    }
    false
}

/// Returns `true` if `line` is a UCSC BED display directive (`browser ...` or `track ...`)
/// inside a known BED-family file. Rejects tab-separated rows starting with `track\t` or `browser\t`
/// so contigs literally named `track` or `browser` are preserved as data rows.
pub(crate) fn is_bed_directive_line(line: &[u8]) -> bool {
    if is_strict_bed_directive_line(line) {
        return true;
    }
    // Also allow bare `browser` or `track` lines with only trailing ASCII spaces/`\r` (no `\t`).
    let trimmed = trim_leading_ascii_ws(line);
    for kw in [b"browser".as_slice(), b"track".as_slice()] {
        if let Some(rest) = trimmed.strip_prefix(kw)
            && rest.iter().all(|&b| b == b' ' || b == b'\r')
        {
            return true;
        }
    }
    false
}

fn trim_leading_ascii_spaces(mut s: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = s.split_first() {
        if first == b' ' {
            s = rest;
        } else {
            break;
        }
    }
    s
}

/// Iterates space-delimited `key=value` pairs on a UCSC `track ...` line, honoring double/single
/// quotes so `description="type=bedGraph"` stays inside the `description` value.
fn parse_ucsc_track_attrs(rest: &[u8]) -> Vec<(&[u8], &[u8])> {
    let mut out = Vec::new();
    let mut i = 0usize;
    let n = rest.len();
    while i < n {
        while i < n && (rest[i] == b' ' || rest[i] == b'\r') {
            i += 1;
        }
        if i >= n {
            break;
        }
        let key_start = i;
        while i < n && rest[i] != b'=' && rest[i] != b' ' && rest[i] != b'\r' {
            i += 1;
        }
        if i >= n || rest[i] != b'=' {
            // Skip stray non-kv token.
            while i < n && rest[i] != b' ' && rest[i] != b'\r' {
                i += 1;
            }
            continue;
        }
        let key = &rest[key_start..i];
        i += 1; // consume '='
        let val = if i < n && (rest[i] == b'"' || rest[i] == b'\'') {
            let q = rest[i];
            i += 1;
            let val_start = i;
            while i < n && rest[i] != q {
                i += 1;
            }
            let slice = &rest[val_start..i];
            if i < n && rest[i] == q {
                i += 1;
            }
            slice
        } else {
            let val_start = i;
            while i < n && rest[i] != b' ' && rest[i] != b'\r' {
                i += 1;
            }
            &rest[val_start..i]
        };
        if !key.is_empty() && key[0].is_ascii_alphabetic() {
            out.push((key, val));
        }
    }
    out
}

fn track_has_kv_attr(rest: &[u8]) -> bool {
    !parse_ucsc_track_attrs(rest).is_empty()
}

/// Extracts a specific BED subtype (`BedGraph`, `NarrowPeak`, `BroadPeak`) from a UCSC `track`
/// directive line's `type=...` attribute (case-insensitive, stripping optional quotes).
pub(crate) fn bed_subtype_from_track_line(line: &[u8]) -> Option<BioFormat> {
    let trimmed = trim_leading_ascii_ws(line);
    let rest = trimmed.strip_prefix(b"track")?;
    if !rest.starts_with(b" ") || rest.contains(&b'\t') {
        return None;
    }
    for (key, val) in parse_ucsc_track_attrs(rest) {
        if key.eq_ignore_ascii_case(b"type") {
            if val.eq_ignore_ascii_case(b"bedgraph") {
                return Some(BioFormat::BedGraph);
            } else if val.eq_ignore_ascii_case(b"narrowpeak") {
                return Some(BioFormat::NarrowPeak);
            } else if val.eq_ignore_ascii_case(b"broadpeak") {
                return Some(BioFormat::BroadPeak);
            }
        }
    }
    None
}

/// Scans leading blank / `#` comment / BED directive lines (up to 256) to refine `BioFormat::Bed`
/// into a more specific subtype (`BedGraph`, `NarrowPeak`, `BroadPeak`) when a `track type=...`
/// directive is present.
pub(crate) fn refine_bed_format_from_bytes(buf: &[u8]) -> Option<BioFormat> {
    let rest = buf.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(buf);
    let mut refined = None;
    let mut pos = 0usize;
    let mut lines_seen = 0usize;
    while pos < rest.len() && lines_seen < 256 {
        let nl = memchr::memchr(b'\n', &rest[pos..]).map_or(rest.len(), |r| pos + r);
        let raw_line = &rest[pos..nl];
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        pos = if nl < rest.len() { nl + 1 } else { rest.len() };
        lines_seen += 1;

        let trimmed = trim_leading_ascii_ws(line);
        if trimmed.is_empty() || trimmed.starts_with(b"#") {
            continue;
        }
        if is_bed_directive_line(line) {
            if let Some(sub) = bed_subtype_from_track_line(line) {
                refined = Some(sub);
            }
            continue;
        }
        break;
    }
    refined
}

/// Returns `true` if a BED-family buffer appears to be space-delimited (no tabs on the first
/// non-directive, non-comment data line and `>= 3` single-space-separated fields matching BED
/// coordinates or an explicit BED header).
pub(crate) fn detect_bed_space_delimiter(buf: &[u8]) -> bool {
    let rest = buf.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(buf);
    let mut pos = 0usize;
    let mut lines_seen = 0usize;
    let mut saw_header_candidate = false;
    while pos < rest.len() && lines_seen < 64 {
        let nl = memchr::memchr(b'\n', &rest[pos..]).map_or(rest.len(), |r| pos + r);
        let raw_line = &rest[pos..nl];
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        pos = if nl < rest.len() { nl + 1 } else { rest.len() };
        lines_seen += 1;

        let trimmed = trim_leading_ascii_ws(line);
        if trimmed.is_empty() || is_bed_directive_line(line) || trimmed.starts_with(b"#") {
            continue;
        }
        if memchr::memchr(b'\t', line).is_some() {
            return false;
        }
        let parts: Vec<&[u8]> = trimmed.split(|&b| b == b' ').collect();
        if parts.len() >= 3
            && !parts[0].is_empty()
            && is_non_neg_ascii_int_bytes(parts[1])
            && is_non_neg_ascii_int_bytes(parts[2])
        {
            return true;
        }
        if !saw_header_candidate
            && parts.len() >= 3
            && !parts[0].is_empty()
            && !parts[1].is_empty()
            && !parts[2].is_empty()
        {
            // Could be an explicit uncommented header (`chrom start end ...`); inspect the next
            // data line to confirm space-delimited integer coordinates.
            saw_header_candidate = true;
            continue;
        }
        return false;
    }
    false
}

fn is_non_neg_ascii_int_bytes(s: &[u8]) -> bool {
    !s.is_empty() && s.iter().all(|b| b.is_ascii_digit())
}

pub(crate) fn trim_leading_ascii_ws(mut s: &[u8]) -> &[u8] {
    while let Some((&first, rest)) = s.split_first() {
        if first.is_ascii_whitespace() {
            s = rest;
        } else {
            break;
        }
    }
    s
}

fn is_non_neg_ascii_int(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// Returns `true` when `fields` (from a `#`-prefixed line in a BED file) looks like an explicit
/// commented BED header such as `#chrom\tstart\tend...`.
pub(crate) fn is_bed_commented_header(fields: &[String]) -> bool {
    if fields.len() < 3 {
        return false;
    }
    let Some(first_no_hash) = fields[0].trim().strip_prefix('#') else {
        return false;
    };
    if first_no_hash.starts_with('#') {
        return false;
    }
    let f0 = first_no_hash.trim().to_ascii_lowercase();
    let looks_like_chrom = matches!(
        f0.as_str(),
        "chrom" | "chr" | "chromosome" | "seqid" | "seqname" | "contig"
    );
    looks_like_chrom && !is_non_neg_ascii_int(fields[1].trim())
}

/// Returns `true` when the first non-comment, non-directive row of a BED file looks like an
/// explicit uncommented header line (column 2 `chromStart` or column 3 `chromEnd` is non-integer).
pub(crate) fn is_bed_explicit_header(fields: &[String]) -> bool {
    fields.len() >= 3
        && (!is_non_neg_ascii_int(fields[1].trim()) || !is_non_neg_ascii_int(fields[2].trim()))
}

fn looks_like_hash_kv_comment(line: &[u8]) -> bool {
    let Some(rest) = line.strip_prefix(b"# ") else {
        return false;
    };
    let rest = trim_leading_ascii_spaces(rest);
    let Some(colon) = memchr::memchr(b':', rest) else {
        return false;
    };
    let key = &rest[..colon];
    !key.is_empty()
        && key.len() <= 24
        && key[0].is_ascii_alphabetic()
        && key
            .iter()
            .all(|&b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b' '))
}

fn line_has_finite_numeric_cell(line: &[u8], delimiter: u8, quote: Option<u8>) -> bool {
    split_record(line, delimiter, quote)
        .into_iter()
        .any(|cell| {
            let t = cell.trim();
            !t.is_empty() && !is_na_str(t) && t.parse::<f64>().is_ok_and(f64::is_finite)
        })
}

/// Conservatively classifies how many leading `#`-prefixed lines in a standard TSV/CSV file
/// are true comment/metadata preambles (as opposed to a `#`-prefixed table header like
/// `#gene\tlog2FC\tpadj`).
///
/// Rules:
/// - `##...` lines are always comments.
/// - In multi-column tables (`body_cols >= 2`), all `#` lines preceding the final `#` line are
///   comments; the final `#` line is a comment if it starts with `##`, has a different column
///   count from the body (e.g. featureCounts `# Program:...` or `# comment` with 0 delimiters),
///   or matches `# Key: ...` prose right before an uncommented non-numeric header + numeric data.
/// - In 1-column tables (`body_cols <= 1`), only `##...` lines are treated as comments so single-`#`
///   headers like `#gene` are never swallowed.
pub(crate) fn classify_standard_leading_comments(
    buf: &[u8],
    bounds: &[(u64, u64)],
    delimiter: u8,
    quote: Option<u8>,
    has_header: bool,
) -> usize {
    // Allow blank/whitespace-only lines interleaved between leading `#` comment lines, stopping
    // at the first non-blank, non-`#` body line (`body_idx`).
    let mut scan = 0usize;
    let mut n_hash = 0usize;
    while scan < bounds.len() {
        let (s, e) = bounds[scan];
        let line = &buf[s as usize..e as usize];
        if line.starts_with(b"#") {
            scan += 1;
            n_hash = scan;
        } else if s == e || trim_leading_ascii_ws(line).is_empty() {
            if n_hash == 0 {
                break;
            }
            scan += 1;
        } else {
            break;
        }
    }
    if n_hash == 0 {
        return 0;
    }
    if scan >= bounds.len() {
        // An explicitly marked preamble can be the entire file after a headerless export.
        return bounds[..n_hash]
            .iter()
            .take_while(|&&(s, e)| {
                let line = &buf[s as usize..e as usize];
                line.starts_with(b"##") || trim_leading_ascii_ws(line).is_empty()
            })
            .count();
    }

    let body_idx = scan;
    let (bs, be) = bounds[body_idx];
    let first_body_cols = count_fields(&buf[bs as usize..be as usize], delimiter, quote);

    if first_body_cols <= 1 {
        let mut last_dbl = 0usize;
        for (i, &(s, e)) in bounds.iter().enumerate().take(n_hash) {
            let line = &buf[s as usize..e as usize];
            if s == e || trim_leading_ascii_ws(line).is_empty() {
                continue;
            }
            if line.starts_with(b"##") || line.starts_with(b"# ") || line.starts_with(b"#\t") {
                last_dbl = i + 1;
            } else {
                break;
            }
        }
        return last_dbl;
    }

    let kv_preamble_ok = has_header
        && !line_has_finite_numeric_cell(&buf[bs as usize..be as usize], delimiter, quote)
        && bounds
            .get(body_idx + 1..)
            .unwrap_or(&[])
            .iter()
            .take(5)
            .any(|&(s, e)| {
                s < e && line_has_finite_numeric_cell(&buf[s as usize..e as usize], delimiter, quote)
            });

    // Walk forward so we only classify leading `#` lines that individually satisfy a comment rule
    // (`##` prefix, column-count mismatch, or `# Key: val` prose before header + numeric data).
    // Stopping at the first `#` line matching `first_body_cols` prevents swallowing `#`-prefixed
    // headers or `#`-prefixed data values (e.g. `#ff0000`, `#1`), while interleaved blank lines
    // are consumed only when followed by another classified `#` comment.
    let mut last_cmt_end = 0usize;
    for (i, &(s, e)) in bounds.iter().enumerate().take(n_hash) {
        let line = &buf[s as usize..e as usize];
        if s == e || trim_leading_ascii_ws(line).is_empty() {
            continue;
        }
        let is_comment = line.starts_with(b"##")
            || count_fields(line, delimiter, quote) != first_body_cols
            || (kv_preamble_ok && looks_like_hash_kv_comment(line));
        if is_comment {
            last_cmt_end = i + 1;
        } else {
            break;
        }
    }
    last_cmt_end
}

/// Advances past any blank/whitespace-only records immediately following a leading `#` comment
/// preamble so a blank separator line is never misread as the table header or first data row.
fn skip_blank_bounds_after_comments(
    buf: &[u8],
    bounds: &[(u64, u64)],
    cmt_cnt: usize,
) -> usize {
    if cmt_cnt == 0 {
        return 0;
    }
    let mut idx = cmt_cnt;
    while idx < bounds.len() {
        let (s, e) = bounds[idx];
        if s < e && !trim_leading_ascii_ws(&buf[s as usize..e as usize]).is_empty() {
            break;
        }
        idx += 1;
    }
    idx
}

pub(crate) const TABULAR_PROBE_BYTES: usize = 64 * 1024;

pub(crate) fn open_regular_file(path: &Path) -> std::io::Result<File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        // A path can resolve to a FIFO. Validate the actual descriptor without
        // having to wait for a writer before open returns.
        options.custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "expected a regular file"));
    }
    Ok(file)
}

pub(crate) fn probe_tabular_file(path: &Path) -> std::io::Result<Vec<u8>> {
    let mut reader = BufReader::new(open_regular_file(path)?);
    let (prefix, magic) = peek_compression(&mut reader)?;
    let compression = if magic == Compression::None && !prefix.is_empty() {
        Compression::from_path(path)
    } else {
        magic
    };
    let limit = TABULAR_PROBE_BYTES.min(max_decompress_bytes());
    crate::compress::decompress_prefix(Cursor::new(prefix).chain(reader), compression, limit)
}

/// Returns the byte offset into `slice` (a BOM-stripped standard TSV/CSV prefix buffer) where the
/// first header/data line begins after any leading `#` comment lines (and trailing blank lines).
///
/// Safe on arbitrary raw byte slices (clamps to a bounded, valid UTF-8 prefix so non-UTF-8 bytes
/// or truncated 64 KB peeks never panic, and huge stdin buffers never get full-scanned here).
pub(crate) fn skip_standard_leading_comments_offset(
    slice: &[u8],
    delimiter: u8,
    quote: Option<u8>,
) -> usize {
    if !slice.starts_with(b"#") {
        return 0;
    }
    let bounded = if slice.len() > TABULAR_PROBE_BYTES {
        let head = &slice[..TABULAR_PROBE_BYTES];
        match memchr::memrchr(b'\n', head) {
            Some(pos) if pos > 0 => &head[..=pos],
            _ => head,
        }
    } else {
        slice
    };
    let valid = match std::str::from_utf8(bounded) {
        Ok(_) => bounded,
        Err(e) => &bounded[..e.valid_up_to()],
    };
    if valid.is_empty() {
        return 0;
    }
    let bounds = scan_record_bounds(valid, 0, delimiter, quote);
    let cmt_cnt = classify_standard_leading_comments(valid, &bounds, delimiter, quote, true);
    let start_idx = skip_blank_bounds_after_comments(valid, &bounds, cmt_cnt);
    if start_idx == 0 {
        0
    } else if let Some(&(s, _)) = bounds.get(start_idx) {
        s as usize
    } else {
        valid.len()
    }
}

/// Errors produced when loading or decoding a [`DataTable`].
#[derive(Debug, thiserror::Error)]
pub enum TableError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("invalid UTF-8 in input: {0}")]
    InvalidUtf8(#[from] std::str::Utf8Error),
    #[error("table exceeds maximum supported row count ({max} rows)")]
    RowLimitExceeded { max: u32 },
    #[error("{0}")]
    InvalidOptions(String),
}

/// Provenance metadata linking an unpacked column back to its source KV column, key, and dialect.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnpackOrigin {
    pub source_phys_col: usize,
    pub kv_key: String,
    pub dialect: crate::kv::KvDialect,
}

/// Origin kind of a dynamically appended extra column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExtraColumnKind {
    Unpacked,
    BedLength,
    Calculated,
    User,
}

/// A dynamically appended derived column (e.g., created by `:unpack` / `--unpack`).
#[derive(Debug, Clone)]
pub struct ExtraColumn {
    pub name: String,
    pub values: PackedCol,
    pub origin: Option<UnpackOrigin>,
    pub kind: ExtraColumnKind,
}

/// Identity of one referenced column at a particular physical position.
/// The weak handle does not keep the packed column or its values alive.
#[derive(Debug, Clone)]
pub(crate) struct ColumnIdentity {
    name: Option<String>,
    kind: Option<ExtraColumnKind>,
    origin: Option<UnpackOrigin>,
    creation: Option<std::sync::Weak<()>>,
}

impl PartialEq for ColumnIdentity {
    fn eq(&self, other: &Self) -> bool {
        self.name == other.name && self.kind == other.kind && self.origin == other.origin
            && match (&self.creation, &other.creation) {
                (None, None) => true,
                (Some(a), Some(b)) => a.ptr_eq(b),
                _ => false,
            }
    }
}

impl Eq for ColumnIdentity {}

impl ColumnIdentity {
    pub(crate) fn capture(table: &DataTable, col: usize) -> Self {
        let extra = col.checked_sub(table.base_num_cols).and_then(|i| table.extra_cols.get(i));
        Self {
            name: table.col_name(col).map(str::to_owned),
            kind: extra.map(|c| c.kind),
            origin: extra.and_then(|c| c.origin.clone()),
            creation: extra.map(|c| Arc::downgrade(&c.values.creation)),
        }
    }

    pub(crate) fn matches(&self, table: &DataTable, col: usize) -> bool {
        self.matches_physical(table, col) && self.name.as_deref() == table.col_name(col)
    }

    /// Compares stable physical column identity without coupling to display header text.
    /// Base columns are matched by physical base-column slot; extra columns require the same
    /// kind, unpack origin, and creation token.
    pub(crate) fn matches_physical(&self, table: &DataTable, col: usize) -> bool {
        col < table.num_cols()
            && self.kind == table.extra_col_kind(col)
            && self.origin.as_ref() == table.unpack_origin(col)
            && self.creation.as_ref().is_none_or(|identity| {
                col >= table.base_num_cols
                    && identity.ptr_eq(&Arc::downgrade(
                        &table.extra_cols[col - table.base_num_cols].values.creation,
                    ))
            })
    }
}

const MAX_META_LINES: usize = 50_000;

type RowEdits = Vec<(usize, Arc<str>)>;
pub(crate) type CellEdits = Arc<HashMap<usize, Arc<RowEdits>>>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RowLayout {
    pub(crate) data_start: usize,
    pub(crate) has_header: bool,
    base_width: usize,
    pub(crate) edited: bool,
}

impl RowLayout {
    pub(crate) fn contains_data_cell(self, record: usize, col: usize, extra_cols: usize) -> bool {
        record >= self.data_start && col < self.base_width + extra_cols
    }

    pub(crate) fn metadata_count(self) -> usize {
        self.data_start - usize::from(self.has_header)
    }
}

#[derive(Debug)]
pub(crate) struct RowCoordinates {
    backing: Weak<RowBacking>,
    layout: RowLayout,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrontMatterOverride {
    /// `Some(None)` = stripped header (headerless); `Some(Some(hdrs))` = custom base headers; `None` = inherit buffer/RowLayout headers.
    pub headers: Option<Option<Vec<String>>>,
    /// `Some(lines)` = complete metadata records (including blank separator lines); `None` = inherit buffer/RowLayout metadata.
    pub meta_lines: Option<Vec<String>>,
    /// Derived non-blank metadata lines capped at `MAX_META_LINES`, matching `DataTable::meta_lines()`.
    pub displayed_meta: Option<Arc<[String]>>,
    /// Extra (`>= base_num_cols`) physical columns whose header names were explicitly renamed.
    pub renamed_extra_cols: std::collections::BTreeSet<usize>,
}

impl FrontMatterOverride {
    pub(crate) fn new(
        headers: Option<Option<Vec<String>>>,
        meta_lines: Option<Vec<String>>,
        renamed_extra_cols: std::collections::BTreeSet<usize>,
    ) -> Option<Arc<Self>> {
        if headers.is_none() && meta_lines.is_none() && renamed_extra_cols.is_empty() {
            return None;
        }
        let displayed_meta = meta_lines.as_ref().map(|lines| {
            lines
                .iter()
                .filter(|line| !line.trim_ascii().is_empty())
                .take(MAX_META_LINES)
                .cloned()
                .collect()
        });
        Some(Arc::new(Self {
            headers,
            meta_lines,
            displayed_meta,
            renamed_extra_cols,
        }))
    }
}

/// Padding an incomplete header must not shadow an existing named field,
/// including when the original column order is restored by undo.
fn pad_headers(headers: &mut Vec<String>, width: usize) {
    if headers.len() >= width {
        return;
    }
    let used: std::collections::HashSet<_> = headers.iter().map(String::as_str).collect();
    let padding: Vec<_> = (headers.len()..width)
        .map(|index| {
            let name = format!("col_{}", index + 1);
            if used.contains(name.as_str()) { String::new() } else { name }
        })
        .collect();
    headers.extend(padding);
}

/// Physical tabular dataset backed by a contiguous zero-copy `Arc<String>` arena and lazy per-column `f64` cache.
#[derive(Debug)]
pub struct DataTable {
    backing: Arc<RowBacking>,
    cell_edits: CellEdits,
    data_start: usize,
    edited_layout: bool,
    synthetic_records: bool,
    headers: Option<Vec<String>>,
    meta_lines: Arc<[String]>,
    front_matter: Option<Arc<FrontMatterOverride>>,
    vcf_dict: Option<Arc<crate::meta::VcfHeaderDict>>,
    vcf_header_end: Option<usize>,
    base_headers_len: usize,
    inferred_bed_headers: bool,
    num_cols: usize,
    base_num_cols: usize,
    extra_cols: Vec<ExtraColumn>,
    delimiter: u8,
    quote: Option<u8>,
    bio_format: BioFormat,
    numeric_cache: RwLock<HashMap<usize, Arc<Vec<f64>>>>,
}

impl DataTable {
    pub(crate) fn row_coordinates(&self) -> RowCoordinates {
        RowCoordinates {
            backing: Arc::downgrade(&self.backing),
            layout: self.row_layout(),
        }
    }

    pub(crate) fn matches_row_coordinates(&self, coordinates: &RowCoordinates) -> bool {
        coordinates
            .backing
            .upgrade()
            .is_some_and(|b| Arc::ptr_eq(&b, &self.backing))
            && coordinates.layout == self.row_layout()
    }

    /// Tests whether row identity and fields used by comparison are unchanged.
    pub(crate) fn same_comparison_data(&self, previous: &Self) -> bool {
        Arc::ptr_eq(&self.backing, &previous.backing)
            && (Arc::ptr_eq(&self.cell_edits, &previous.cell_edits)
                || (self.cell_edits.is_empty() && previous.cell_edits.is_empty()))
            && self.row_layout() == previous.row_layout()
            && self.headers() == previous.headers()
            && self.front_matter == previous.front_matter
            && self.extra_cols.len() == previous.extra_cols.len()
            && self.extra_cols.iter().zip(&previous.extra_cols).all(|(a, b)| {
                a.name == b.name && a.values.ptr_eq(&b.values)
            })
    }

    pub(crate) fn declared_base_column_name(&self, col: usize) -> Option<&str> {
        let base_len = match self.front_matter.as_ref().and_then(|fm| fm.headers.as_ref()) {
            Some(Some(hdrs)) => hdrs.len(),
            Some(None) => 0,
            None => self.base_headers_len,
        };
        (col < base_len).then(|| self.col_name(col)).flatten()
    }

    pub(crate) fn front_matter(&self) -> Option<&Arc<FrontMatterOverride>> {
        self.front_matter.as_ref()
    }

    pub(crate) fn snapshot_front_matter(&self) -> Option<Arc<FrontMatterOverride>> {
        self.front_matter.clone()
    }

    pub(crate) fn set_front_matter(&mut self, front_matter: Option<Arc<FrontMatterOverride>>) {
        self.front_matter = front_matter;
    }

    pub(crate) fn has_edited_front_matter(&self) -> bool {
        self.front_matter.is_some()
    }

    pub(crate) fn has_edited_meta(&self) -> bool {
        self.front_matter
            .as_ref()
            .is_some_and(|fm| fm.meta_lines.is_some())
    }

    /// Shares immutable row data with a preview job while keeping table edits and caches isolated.
    pub(crate) fn preview_snapshot(&self) -> Self {
        Self {
            backing: Arc::clone(&self.backing),
            cell_edits: self.cell_edits.clone(),
            data_start: self.data_start,
            edited_layout: self.edited_layout,
            synthetic_records: self.synthetic_records,
            headers: self.headers.clone(),
            // Searches use the same captured comments as the banner and inspector.
            meta_lines: Arc::clone(&self.meta_lines),
            front_matter: self.front_matter.clone(),
            vcf_dict: self.vcf_dict.clone(),
            vcf_header_end: self.vcf_header_end,
            base_headers_len: self.base_headers_len,
            inferred_bed_headers: self.inferred_bed_headers,
            num_cols: self.num_cols,
            base_num_cols: self.base_num_cols,
            extra_cols: self.extra_cols.clone(),
            delimiter: self.delimiter,
            quote: self.quote,
            bio_format: self.bio_format,
            numeric_cache: RwLock::new(self.numeric_cache.read().map(|cache| cache.clone()).unwrap_or_default()),
        }
    }

    pub(crate) fn buffer_snapshot(&self) -> Self {
        self.preview_snapshot()
    }

    /// Imports explicit header/data records from the editor and retains the metadata prefix.
    /// Neither comment nor delimiter detection is appropriate for this round trip.
    pub(crate) fn replace_editor_buffer(&self, edited: String, has_header: bool) -> Result<Self, String> {
        let override_meta = self.front_matter.as_ref().and_then(|fm| fm.meta_lines.as_deref());
        let metadata_count = override_meta
            .map_or_else(|| self.row_layout().metadata_count(), <[String]>::len);
        let mut bounds = Vec::new();
        let (arena, body_start) = if metadata_count == 0 {
            (edited, 0)
        } else {
            let mut prefix = Vec::new();
            if let Some(lines) = override_meta {
                for line in lines {
                    let start = prefix.len();
                    prefix.extend_from_slice(line.as_bytes());
                    prefix.push(b'\n');
                    bounds.push((start as u64, (prefix.len() - 1) as u64));
                }
            } else {
                for record in 0..metadata_count {
                    let start = prefix.len();
                    match self.backing.as_ref() {
                        RowBacking::Arena { arena, bounds, .. } => {
                            let (a, b) = bounds[record];
                            prefix.extend_from_slice(&arena.as_bytes()[a as usize..b as usize]);
                            prefix.push(b'\n');
                        }
                        RowBacking::Owned(rows) => crate::writer::write_delimited_row(
                            &mut prefix,
                            rows[record].iter().map(|cell| Cow::Borrowed(cell.as_str())),
                            self.delimiter,
                            false,
                            false,
                        ).map_err(|err| err.to_string())?,
                    }
                    bounds.push((start as u64, (prefix.len() - 1) as u64));
                }
            }
            let body_start = prefix.len();
            prefix.extend_from_slice(edited.as_bytes());
            (String::from_utf8(prefix).expect("editor buffer and metadata are UTF-8"), body_start)
        };

        Self::parse_editor_body(arena, bounds, body_start, self.delimiter, has_header, self.meta_lines().to_vec())
    }

    fn parse_editor_body(
        arena: String, mut bounds: Vec<(u64, u64)>, body_start: usize,
        delimiter: u8, has_header: bool, meta_lines: Vec<String>,
    ) -> Result<Self, String> {
        let metadata_count = bounds.len();
        let mut start = body_start;
        let mut width = 0;
        while start < arena.len() {
            let rest = &arena.as_bytes()[start..];
            let (end, consumed, fields) = strict_data_record(rest, delimiter)
                .ok_or_else(|| format!("Invalid quoted field in Vim record {}", bounds.len() - metadata_count + 1))?;
            width = width.max(fields);
            bounds.push((start as u64, (start + end) as u64));
            start += consumed;
        }

        let headers = bounds.get(metadata_count).filter(|_| has_header).map(|&(start, end)| {
            record_fields(&arena[start as usize..end as usize], delimiter, Some(b'"'))
                .map(Cow::into_owned).collect::<Vec<_>>()
        });
        let data_start = metadata_count + usize::from(headers.is_some());
        if bounds.len() - data_start > u32::MAX as usize {
            return Err(format!("Vim buffer exceeds the supported row limit ({})", u32::MAX));
        }
        let header_width = headers.as_ref().map_or(0, Vec::len);
        let has_quotes = memchr::memchr(b'"', arena.as_bytes()).is_some();
        Ok(Self {
            backing: Arc::new(RowBacking::Arena { arena: Arc::new(arena), bounds, has_quotes }),
            cell_edits: Arc::default(),
            data_start,
            edited_layout: true,
            synthetic_records: false,
            headers,
            meta_lines: meta_lines.into(),
            front_matter: None,
            vcf_dict: None,
            vcf_header_end: None,
            base_headers_len: header_width,
            inferred_bed_headers: false,
            num_cols: width,
            base_num_cols: width,
            extra_cols: Vec::new(),
            delimiter,
            quote: Some(b'"'),
            bio_format: BioFormat::Standard,
            numeric_cache: RwLock::new(HashMap::new()),
        })
    }

    /// Imports a Vim buffer that contains the original metadata preamble, header, and data.
    pub(crate) fn replace_editor_buffer_with_metadata(
        &self,
        edited: String,
        has_header: bool,
    ) -> Result<Self, String> {
        let bytes = edited.as_bytes();
        let mut bounds = scan_record_bounds(bytes, 0, self.delimiter, Some(b'"'));
        // A user may have promoted ordinary rows to metadata. Respect that boundary
        // even when the projected column count would change automatic detection.
        let original = self
            .front_matter
            .as_ref()
            .and_then(|fm| fm.meta_lines.as_ref())
            .map_or_else(|| self.row_layout().metadata_count(), Vec::len);
        let fixed = self.standard_metadata_records().any(|text| {
            !text.trim().is_empty() && !text.starts_with('#')
        });
        let count = if fixed {
            if bounds.len() < original + usize::from(has_header) {
                return Err("Keep the manually assigned metadata and header records".into());
            }
            original
        } else {
            let count = classify_standard_leading_comments(bytes, &bounds, self.delimiter, Some(b'"'), has_header);
            skip_blank_bounds_after_comments(bytes, &bounds, count)
        };
        let body_start = bounds.get(count).map_or(edited.len(), |&(s, _)| s as usize);
        bounds.truncate(count);
        let meta = bounds.iter().map(|&(s, e)| &edited[s as usize..e as usize])
            .filter(|text| !text.trim_ascii().is_empty())
            .take(MAX_META_LINES).map(str::to_owned).collect();
        Self::parse_editor_body(edited, bounds, body_start, self.delimiter, has_header, meta)
    }

    pub(crate) fn row_storage(&self) -> *const () {
        Arc::as_ptr(&self.backing).cast()
    }

    /// Returns a shared reference to the untouched UTF-8 arena text if this table is arena-backed.
    pub fn raw_arena_text(&self) -> Option<Arc<String>> {
        match self.backing.as_ref() {
            RowBacking::Arena { arena, .. } => Some(Arc::clone(arena)),
            RowBacking::Owned(_) => None,
        }
    }

    /// Original BED record spans leave comments and explicit headers in the gaps.
    pub(crate) fn bed_layout(&self) -> Option<(&str, &[(u64, u64)])> {
        let RowBacking::Arena { arena, bounds, .. } = self.backing.as_ref() else {
            return None;
        };
        (self.bio_format == BioFormat::Bed).then(|| (arena.as_str(), &bounds[self.data_start..]))
    }

    pub(crate) fn is_synthetic_records(&self) -> bool {
        self.synthetic_records
    }

    pub(crate) fn has_edited_layout(&self) -> bool {
        self.edited_layout
    }

    pub(crate) fn has_extra_cols(&self) -> bool {
        !self.extra_cols.is_empty()
    }

    pub(crate) fn is_genomic_result(&self) -> bool {
        self.bio_format == BioFormat::Bed && self.synthetic_records
    }

    pub(crate) fn bed_result(headers: Vec<String>, rows: Vec<Vec<String>>) -> Self {
        let mut result = Self::from_owned(Some(headers), rows, b'\t', None);
        result.bio_format = BioFormat::Bed;
        result.synthetic_records = true;
        result
    }

    /// Loads a table from any byte reader, optionally decompressing concatenated gzip streams.
    pub fn from_reader<R: Read>(
        reader: R,
        is_gzip: bool,
        opts: LoadOptions,
    ) -> Result<Self, TableError> {
        Self::from_reader_with_format(reader, is_gzip, opts, BioFormat::Standard)
    }

    /// Loads a table from any byte reader, auto-detecting VCF/GFF3 headers from content bytes
    /// when `opts.has_header` is `true`.
    pub fn from_reader_auto<R: Read>(
        reader: R,
        is_gzip: bool,
        opts: LoadOptions,
    ) -> Result<Self, TableError> {
        let comp = if is_gzip {
            Compression::Gzip
        } else {
            Compression::None
        };
        Self::from_reader_impl(reader, comp, opts, None, false, false)
    }

    /// Loads a table from `stdin` with automatic format and delimiter detection:
    /// - VCF / GFF3 / GTF headers (`##...`)
    /// - Tab-separated (TSV) and comma-separated (CSV)
    /// - `ls -l` / `ls -la` / `ls -lh` long directory listings
    /// - Whitespace-aligned command outputs (`ps`, `ps aux`, `df -h`, `squeue`, `kubectl`, etc.)
    ///
    /// When `explicit_delimiter` is `true`, the caller's `opts.delimiter` is strictly honored.
    pub fn from_stdin_auto<R: Read>(
        reader: R,
        is_gzip: bool,
        opts: LoadOptions,
        explicit_delimiter: bool,
    ) -> Result<Self, TableError> {
        let comp = if is_gzip {
            Compression::Gzip
        } else {
            Compression::None
        };
        Self::from_stdin_auto_compressed(reader, comp, opts, explicit_delimiter)
    }

    /// Same as [`Self::from_stdin_auto`], accepting any supported [`Compression`] format
    /// (`.gz`/BGZF, `.zst`, `.bz2`, `.xz`, or plain text).
    pub fn from_stdin_auto_compressed<R: Read>(
        reader: R,
        compression: Compression,
        opts: LoadOptions,
        explicit_delimiter: bool,
    ) -> Result<Self, TableError> {
        Self::from_stdin_with_format(
            reader,
            compression,
            opts,
            InputFormat::Auto,
            explicit_delimiter,
            false,
        )
        .map(|outcome| outcome.table)
    }

    /// Loads a table from stdin with explicit or automatic [`InputFormat`] resolution and
    /// early BAM/CRAM magic rejection on streaming inputs.
    pub fn from_stdin_with_format<R: Read>(
        reader: R,
        compression: Compression,
        opts: LoadOptions,
        requested_format: InputFormat,
        explicit_delimiter: bool,
        allow_headless_sam: bool,
    ) -> Result<TableLoadOutcome, TableError> {
        let buf = match decompress_to_vec_with_early_check(reader, compression, max_decompress_bytes())
        {
            Ok(b) => b,
            Err(e) if e.to_string().contains("Convert BAM/CRAM first with samtools view -h") => {
                return Err(TableError::InvalidOptions(
                    "Convert BAM/CRAM first with samtools view -h".into(),
                ));
            }
            Err(e) => return Err(TableError::Io(e)),
        };
        let auto_detect_layout = requested_format == InputFormat::Auto && !explicit_delimiter;
        Self::from_raw_bytes_with_format(
            buf,
            opts,
            requested_format,
            None,
            auto_detect_layout,
            explicit_delimiter,
            allow_headless_sam,
        )
    }

    /// Loads a table from any byte reader using explicit [`BioFormat`] header/comment rules.
    pub fn from_reader_with_format<R: Read>(
        reader: R,
        is_gzip: bool,
        opts: LoadOptions,
        format: BioFormat,
    ) -> Result<Self, TableError> {
        Self::from_reader_with_format_and_explicit_delimiter(reader, is_gzip, opts, format, false)
    }

    /// Loads a table from any byte reader using explicit [`BioFormat`] rules, optionally honoring
    /// `opts.delimiter` strictly (disabling space-delimited BED auto-detection when `true`).
    pub(crate) fn from_reader_with_format_and_explicit_delimiter<R: Read>(
        reader: R,
        is_gzip: bool,
        opts: LoadOptions,
        format: BioFormat,
        explicit_delimiter: bool,
    ) -> Result<Self, TableError> {
        let comp = if is_gzip {
            Compression::Gzip
        } else {
            Compression::None
        };
        Self::from_reader_impl(reader, comp, opts, Some(format), false, explicit_delimiter)
    }

    fn from_reader_impl<R: Read>(
        reader: R,
        compression: Compression,
        opts: LoadOptions,
        explicit_format: Option<BioFormat>,
        auto_detect_layout: bool,
        explicit_delimiter: bool,
    ) -> Result<Self, TableError> {
        let buf = match decompress_to_vec_with_early_check(reader, compression, max_decompress_bytes())
        {
            Ok(b) => b,
            Err(e) if e.to_string().contains("Convert BAM/CRAM first with samtools view -h") => {
                return Err(TableError::InvalidOptions(
                    "Convert BAM/CRAM first with samtools view -h".into(),
                ));
            }
            Err(e) => return Err(TableError::Io(e)),
        };
        Self::from_raw_bytes(buf, opts, explicit_format, auto_detect_layout, explicit_delimiter)
    }

    fn from_raw_bytes(
        buf: Vec<u8>,
        opts: LoadOptions,
        explicit_format: Option<BioFormat>,
        auto_detect_layout: bool,
        explicit_delimiter: bool,
    ) -> Result<Self, TableError> {
        let (requested, path_bio) = match explicit_format {
            Some(BioFormat::Sam) => (InputFormat::Auto, Some(BioFormat::Sam)),
            Some(BioFormat::Standard) => (InputFormat::Auto, Some(BioFormat::Standard)),
            Some(other) => (InputFormat::Auto, Some(other)),
            None => (InputFormat::Auto, None),
        };
        Self::from_raw_bytes_with_format(
            buf,
            opts,
            requested,
            path_bio,
            auto_detect_layout,
            explicit_delimiter,
            false,
        )
        .map(|outcome| outcome.table)
    }

    fn from_raw_bytes_with_format(
        buf: Vec<u8>,
        opts: LoadOptions,
        requested_format: InputFormat,
        path_bio_format: Option<BioFormat>,
        auto_detect_layout: bool,
        explicit_delimiter: bool,
        allow_headless_sam: bool,
    ) -> Result<TableLoadOutcome, TableError> {
        if let Some(msg) = detect_binary_alignment_magic(&buf) {
            return Err(TableError::InvalidOptions(msg.into()));
        }
        if path_bio_format == Some(BioFormat::Bed)
            && requested_format == InputFormat::Auto
            && matches!(buf.get(..3), Some([0x6c, 0x1b, 0 | 1]))
        {
            return Err(TableError::InvalidOptions(
                "PLINK binary BED is not a genomic interval table".into(),
            ));
        }
        // Validate UTF-8 once and wrap into a shared `Arc<String>` so runtime `:set ft=`
        // re-parses reuse the exact same text allocation without copying.
        let text_owned =
            String::from_utf8(buf).map_err(|e| TableError::InvalidUtf8(e.utf8_error()))?;
        Self::from_shared_text(
            Arc::new(text_owned),
            opts,
            requested_format,
            path_bio_format,
            auto_detect_layout,
            explicit_delimiter,
            allow_headless_sam,
        )
    }

    /// Parses (or re-parses) a table from a shared, already-validated UTF-8 [`Arc<String>`]
    /// without duplicating the underlying text buffer.
    pub fn from_shared_text(
        arena: Arc<String>,
        mut opts: LoadOptions,
        requested_format: InputFormat,
        path_bio_format: Option<BioFormat>,
        auto_detect_layout: bool,
        explicit_delimiter: bool,
        allow_headless_sam: bool,
    ) -> Result<TableLoadOutcome, TableError> {
        if let Some(fixed) = requested_format.fixed_delimiter() {
            opts.delimiter = fixed;
        }
        if !opts.delimiter.is_ascii() {
            return Err(TableError::InvalidOptions(format!(
                "delimiter byte 0x{:02x} must be valid 7-bit ASCII",
                opts.delimiter
            )));
        }
        if let Some(q) = opts.quote {
            if !q.is_ascii() {
                return Err(TableError::InvalidOptions(format!(
                    "quote byte 0x{q:02x} must be valid 7-bit ASCII"
                )));
            }
            if !auto_detect_layout && requested_format != InputFormat::Sam && q == opts.delimiter {
                let ch = (q as char).escape_default();
                return Err(TableError::InvalidOptions(format!(
                    "delimiter and quote character cannot both be '{ch}' (use --no-quote or a different --quote)"
                )));
            }
        }

        let text = arena.as_str();
        let buf = text.as_bytes();

        let (mut format, mut filetype_source, weak_sam_hint, run_auto_layout) =
            match requested_format {
                InputFormat::Sam => (BioFormat::Sam, FiletypeSource::Explicit, false, false),
                InputFormat::Tsv | InputFormat::Csv => {
                    (BioFormat::Standard, FiletypeSource::Explicit, false, false)
                }
                InputFormat::Auto => match path_bio_format {
                    Some(BioFormat::Standard) => (
                        BioFormat::Standard,
                        if explicit_delimiter {
                            FiletypeSource::Explicit
                        } else {
                            FiletypeSource::Auto
                        },
                        false,
                        auto_detect_layout,
                    ),
                    Some(BioFormat::Sam) if !opts.has_header => {
                        // `-H` / `--no-header` on a `.sam` file inspects raw lines without
                        // synthesizing SAM headers or enabling SAM-only invariants; disable
                        // RFC-4180 quoting so Phred Q=1 `"` in QUAL never swallows later lines,
                        // and honor any explicit `-d` delimiter.
                        if !explicit_delimiter {
                            opts.delimiter = b'\t';
                        }
                        opts.quote = None;
                        (
                            BioFormat::Standard,
                            if explicit_delimiter {
                                FiletypeSource::Explicit
                            } else {
                                FiletypeSource::Extension
                            },
                            false,
                            false,
                        )
                    }
                    Some(f) => (f, FiletypeSource::Extension, false, false),
                    None => {
                        let header_detected = if opts.has_header {
                            detect_bio_format_from_bytes(buf)
                        } else {
                            BioFormat::Standard
                        };
                        if header_detected != BioFormat::Standard {
                            (header_detected, FiletypeSource::Header, false, false)
                        } else if allow_headless_sam {
                            match crate::sam::probe_headless_sam(buf, true) {
                                crate::sam::HeadlessSamProbe::Strong => {
                                    (BioFormat::Sam, FiletypeSource::Records, false, false)
                                }
                                crate::sam::HeadlessSamProbe::Weak => (
                                    BioFormat::Standard,
                                    FiletypeSource::Auto,
                                    true,
                                    auto_detect_layout,
                                ),
                                crate::sam::HeadlessSamProbe::None => (
                                    BioFormat::Standard,
                                    FiletypeSource::Auto,
                                    false,
                                    auto_detect_layout,
                                ),
                            }
                        } else {
                            (
                                BioFormat::Standard,
                                if explicit_delimiter {
                                    FiletypeSource::Explicit
                                } else {
                                    FiletypeSource::Auto
                                },
                                false,
                                auto_detect_layout,
                            )
                        }
                    }
                },
            };

        if format == BioFormat::Bed
            && let Some(refined) = refine_bed_format_from_bytes(buf)
        {
            format = refined;
        }
        if matches!(format, BioFormat::Gff | BioFormat::Vcf | BioFormat::Sam) || format.is_bed_like() {
            // GFF3/GTF, VCF, SAM, and UCSC BED formats do not use RFC-4180 record-spanning quoting;
            // disabling quote mode prevents literal `"` in notes/names/attributes/QUAL from
            // swallowing subsequent rows or silently truncating suffixes like `"5"-UTR`.
            opts.quote = None;
            if format == BioFormat::Sam {
                opts.delimiter = b'\t';
            }
            if format.is_bed_like()
                && !explicit_delimiter
                && opts.delimiter == b'\t'
                && detect_bed_space_delimiter(buf)
            {
                opts.delimiter = b' ';
            }
        }

        if run_auto_layout && format == BioFormat::Standard {
            let detected = sniff_delimiter(buf, opts, true);
            if let Some(mut table) = try_parse_stdin_command_output(text, opts, detected.is_some()) {
                table.synthetic_records = true;
                return Ok(TableLoadOutcome {
                    table,
                    filetype_source: FiletypeSource::Synthetic,
                    weak_sam_hint: false,
                });
            }
            if let Some(delimiter) = detected {
                opts.delimiter = delimiter;
                filetype_source = FiletypeSource::Delimiter;
            }
            if opts.quote == Some(opts.delimiter) {
                let ch = char::from(opts.delimiter).escape_default();
                return Err(TableError::InvalidOptions(format!(
                    "delimiter and quote character cannot both be '{ch}' (use --no-quote or a different --quote)"
                )));
            }
        }

        let start_offset = if buf.starts_with(b"\xEF\xBB\xBF") { 3 } else { 0 };
        let has_quotes = opts
            .quote
            .is_some_and(|q| memchr::memchr(q, &buf[start_offset..]).is_some());
        let effective_quote = if has_quotes { opts.quote } else { None };
        let bounds = scan_record_bounds(buf, start_offset, opts.delimiter, effective_quote);

        if bounds.is_empty() {
            let table = Self {
                backing: Arc::new(RowBacking::Arena {
                    arena,
                    bounds: Vec::new(),
                    has_quotes: false,
                }),
                data_start: 0,
                edited_layout: false,
                synthetic_records: false,
                headers: (format == BioFormat::Sam)
                    .then(|| crate::sam::COLUMNS.map(str::to_string).to_vec()),
                meta_lines: Arc::default(),
                front_matter: None,
                vcf_dict: None,
                vcf_header_end: None,
                base_headers_len: if format == BioFormat::Sam {
                    crate::sam::COLUMNS.len()
                } else {
                    0
                },
                inferred_bed_headers: false,
                num_cols: if format == BioFormat::Sam {
                    crate::sam::COLUMNS.len()
                } else {
                    0
                },
                base_num_cols: if format == BioFormat::Sam {
                    crate::sam::COLUMNS.len()
                } else {
                    0
                },
                extra_cols: Vec::new(),
                delimiter: opts.delimiter,
                quote: opts.quote,
                bio_format: format,
                cell_edits: Arc::default(),
                numeric_cache: RwLock::new(HashMap::new()),
            };
            return Ok(TableLoadOutcome {
                table,
                filetype_source,
                weak_sam_hint,
            });
        }

        let mut data_start = 0;
        let mut meta_lines: Vec<String> = Vec::new();
        let mut bed_max_cols: Option<usize> = None;
        let mut vcf_header_end = None;
        let (headers, mut data_bounds): (Option<Vec<String>>, Vec<(u64, u64)>) = if opts.has_header || format == BioFormat::Sam {
            match format {
                BioFormat::Gff => {
                    let hdrs = GFF_HEADERS.iter().map(|&s| s.to_string()).collect();
                    let mut filtered = Vec::new();
                    for (s, e) in bounds {
                        let line = &buf[s as usize..e as usize];
                        if line.trim_ascii_end() == b"##FASTA" {
                            break;
                        }
                        if s < e && line.starts_with(b"#") {
                            if filtered.is_empty() && meta_lines.len() < MAX_META_LINES {
                                meta_lines.push(text[s as usize..e as usize].to_string());
                            }
                            continue;
                        }
                        if s < e {
                            filtered.push((s, e));
                        }
                    }
                    (Some(hdrs), filtered)
                }
                BioFormat::Vcf => {
                    let hdr_pos = bounds
                        .iter()
                        .position(|&(s, e)| s < e && !buf[s as usize..e as usize].starts_with(b"##"));
                    let meta_end = hdr_pos.unwrap_or(bounds.len());
                    for &(s, e) in bounds.iter().take(meta_end) {
                        if s < e && meta_lines.len() < MAX_META_LINES {
                            let line = &buf[s as usize..e as usize];
                            if line.starts_with(b"##") {
                                meta_lines.push(text[s as usize..e as usize].to_string());
                            }
                        }
                    }
                    if let Some(pos) = hdr_pos {
                        let (hs, he) = bounds[pos];
                        if buf[hs as usize..he as usize].starts_with(b"#CHROM\t") {
                            vcf_header_end = Some(he as usize);
                        }
                        let mut hdr_cells = split_record(
                            &buf[hs as usize..he as usize],
                            opts.delimiter,
                            effective_quote,
                        )
                        .into_iter()
                        .map(Cow::into_owned)
                        .collect::<Vec<_>>();
                        if let Some(first) = hdr_cells.first_mut()
                            && let Some(stripped) = first.strip_prefix('#')
                        {
                            *first = stripped.to_string();
                        }
                        let mut rest = bounds;
                        rest.drain(..=pos);
                        (Some(hdr_cells), rest)
                    } else {
                        (None, Vec::new())
                    }
                }
                BioFormat::Bed
                | BioFormat::NarrowPeak
                | BioFormat::BroadPeak
                | BioFormat::BedGraph => {
                    let mut explicit_hdrs: Option<Vec<String>> = None;
                    let mut filtered: Vec<(u64, u64)> = Vec::new();
                    for (s, e) in bounds {
                        if s >= e {
                            continue;
                        }
                        let line = &buf[s as usize..e as usize];
                        let trimmed = trim_leading_ascii_ws(line);
                        if trimmed.is_empty() {
                            continue;
                        }
                        if is_bed_directive_line(line) {
                            if filtered.is_empty() && meta_lines.len() < MAX_META_LINES {
                                meta_lines.push(text[s as usize..e as usize].to_string());
                            }
                            continue;
                        }
                        let (eff_s, eff_e) = if opts.delimiter == b' ' {
                            let mut ts = s as usize;
                            let mut te = e as usize;
                            while ts < te && buf[ts] == b' ' {
                                ts += 1;
                            }
                            while te > ts && buf[te - 1] == b' ' {
                                te -= 1;
                            }
                            (ts as u64, te as u64)
                        } else {
                            (s, e)
                        };
                        let eff_line = &buf[eff_s as usize..eff_e as usize];
                        if trimmed.starts_with(b"#") {
                            let mut promoted_to_hdr = false;
                            if explicit_hdrs.is_none() && filtered.is_empty() {
                                let hdr_src = if opts.delimiter == b' ' {
                                    eff_line
                                } else {
                                    trimmed
                                };
                                let mut cells: Vec<String> =
                                    split_record(hdr_src, opts.delimiter, effective_quote)
                                        .into_iter()
                                        .map(Cow::into_owned)
                                        .collect();
                                if is_bed_commented_header(&cells) {
                                    if let Some(first) = cells.first_mut()
                                        && let Some(stripped) = first.trim().strip_prefix('#')
                                    {
                                        *first = stripped.trim().to_string();
                                    }
                                    explicit_hdrs = Some(cells);
                                    promoted_to_hdr = true;
                                }
                            }
                            if !promoted_to_hdr
                                && filtered.is_empty()
                                && meta_lines.len() < MAX_META_LINES
                            {
                                meta_lines.push(text[s as usize..e as usize].to_string());
                            }
                            continue;
                        }
                        if explicit_hdrs.is_none() && filtered.is_empty() {
                            let cells: Vec<String> =
                                split_record(eff_line, opts.delimiter, effective_quote)
                                    .into_iter()
                                    .map(Cow::into_owned)
                                    .collect();
                            if is_bed_explicit_header(&cells) {
                                explicit_hdrs = Some(cells);
                                continue;
                            }
                        }
                        filtered.push((eff_s, eff_e));
                    }
                    let hdrs = if let Some(h) = explicit_hdrs {
                        Some(h)
                    } else if !filtered.is_empty() {
                        let max_cols = filtered
                            .par_iter()
                            .map(|&(s, e)| {
                                count_fields(&buf[s as usize..e as usize], opts.delimiter, effective_quote)
                            })
                            .max()
                            .unwrap_or(0);
                        bed_max_cols = Some(max_cols);
                        (max_cols > 0).then(|| bed_headers_for_format(format, max_cols))
                    } else {
                        None
                    };
                    (hdrs, filtered)
                }
                BioFormat::Sam => {
                    let mut records = Vec::with_capacity(bounds.len());
                    for (index, (start, end)) in bounds.into_iter().enumerate() {
                        let line = &text[start as usize..end as usize];
                        if line.is_empty() {
                            continue;
                        }
                        if records.is_empty() && crate::sam::header(line) {
                            meta_lines.push(line.to_string());
                        } else {
                            match crate::sam::validate_record(line, index + 1) {
                                Ok(_) => records.push((start, end)),
                                Err(msg) => {
                                    let detail = if filetype_source == FiletypeSource::Records {
                                        format!("{msg} (if this is plain TSV, pass --filetype tsv)")
                                    } else {
                                        msg
                                    };
                                    return Err(TableError::InvalidOptions(detail));
                                }
                            }
                        }
                    }
                    (Some(crate::sam::COLUMNS.map(str::to_string).to_vec()), records)
                }
                BioFormat::Standard => {
                    let cmt_cnt = classify_standard_leading_comments(
                        buf,
                        &bounds,
                        opts.delimiter,
                        effective_quote,
                        true,
                    );
                    for &(s, e) in bounds.iter().take(cmt_cnt) {
                        if s < e
                            && !trim_leading_ascii_ws(&buf[s as usize..e as usize]).is_empty()
                            && meta_lines.len() < MAX_META_LINES
                        {
                            meta_lines.push(text[s as usize..e as usize].to_string());
                        }
                    }
                    let hdr_idx = skip_blank_bounds_after_comments(buf, &bounds, cmt_cnt);
                    if let Some(&(hs, he)) = bounds.get(hdr_idx) {
                        let hdr_cells = split_record(
                            &buf[hs as usize..he as usize],
                            opts.delimiter,
                            effective_quote,
                        )
                        .into_iter()
                        .map(Cow::into_owned)
                        .collect::<Vec<_>>();
                        data_start = hdr_idx + 1;
                        (Some(hdr_cells), bounds)
                    } else {
                        data_start = bounds.len();
                        (None, bounds)
                    }
                }
            }
        } else if format == BioFormat::Standard {
            let cmt_cnt = classify_standard_leading_comments(
                buf,
                &bounds,
                opts.delimiter,
                effective_quote,
                false,
            );
            for &(s, e) in bounds.iter().take(cmt_cnt) {
                if s < e
                    && !trim_leading_ascii_ws(&buf[s as usize..e as usize]).is_empty()
                    && meta_lines.len() < MAX_META_LINES
                {
                    meta_lines.push(text[s as usize..e as usize].to_string());
                }
            }
            data_start = skip_blank_bounds_after_comments(buf, &bounds, cmt_cnt).min(bounds.len());
            (None, bounds)
        } else {
            // `-H` / `--no-header` on bio-format files acts as raw-line inspection mode.
            (None, bounds)
        };

        if data_bounds.len().saturating_sub(data_start) > u32::MAX as usize {
            return Err(TableError::RowLimitExceeded { max: u32::MAX });
        }

        let header_cols = headers.as_ref().map_or(0, Vec::len);
        // Reuse BED max_cols when already computed so BED files don't scan twice!
        let max_data_cols = bed_max_cols.unwrap_or_else(|| {
            if format == BioFormat::Sam {
                return crate::sam::COLUMNS.len();
            }
            data_bounds[data_start..]
                .par_iter()
                .map(|&(s, e)| {
                    count_fields(&buf[s as usize..e as usize], opts.delimiter, effective_quote)
                })
                .max()
                .unwrap_or(0)
        });
        let num_cols = header_cols.max(max_data_cols);
        data_bounds.shrink_to_fit();

        let vcf_dict = if let Some(end) = vcf_header_end {
            let dictionary = crate::meta::VcfHeaderDict::from_lines(text[start_offset..end].lines());
            (!dictionary.is_empty()).then(|| Arc::new(dictionary))
        } else if format == BioFormat::Vcf && !meta_lines.is_empty() {
            let dictionary = crate::meta::VcfHeaderDict::from_meta_lines(&meta_lines);
            (!dictionary.is_empty()).then(|| Arc::new(dictionary))
        } else {
            None
        };

        let table = Self {
            backing: Arc::new(RowBacking::Arena {
                arena,
                bounds: data_bounds,
                has_quotes,
            }),
            data_start,
            edited_layout: false,
            synthetic_records: false,
            headers,
            meta_lines: meta_lines.into(),
            front_matter: None,
            vcf_dict,
            vcf_header_end,
            base_headers_len: header_cols,
            inferred_bed_headers: bed_max_cols.is_some(),
            num_cols,
            base_num_cols: num_cols,
            extra_cols: Vec::new(),
            delimiter: opts.delimiter,
            quote: opts.quote,
            bio_format: format,
            cell_edits: Arc::default(),
            numeric_cache: RwLock::new(HashMap::new()),
        };
        Ok(TableLoadOutcome {
            table,
            filetype_source,
            weak_sam_hint,
        })
    }

    /// Loads a table from a file path, auto-detecting `.gz` compression and GFF/GTF/VCF/BED headers.
    pub fn from_path(path: &Path, opts: LoadOptions) -> Result<Self, TableError> {
        Self::from_path_with_explicit_delimiter(path, opts, false)
    }

    /// Loads a table from a file path, honoring `opts.delimiter` strictly when `explicit_delimiter`
    /// is `true` (disabling space-delimited BED auto-detection).
    pub fn from_path_with_explicit_delimiter(
        path: &Path,
        opts: LoadOptions,
        explicit_delimiter: bool,
    ) -> Result<Self, TableError> {
        Self::from_path_with_format(path, opts, InputFormat::Auto, explicit_delimiter)
            .map(|outcome| outcome.table)
    }

    /// Loads a table from a file path with explicit or automatic [`InputFormat`] resolution,
    /// returning the loaded table along with format-detection provenance.
    pub fn from_path_with_format(
        path: &Path,
        opts: LoadOptions,
        requested_format: InputFormat,
        explicit_delimiter: bool,
    ) -> Result<TableLoadOutcome, TableError> {
        if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("bam") || extension.eq_ignore_ascii_case("cram")
            })
        {
            return Err(TableError::InvalidOptions(
                "Convert BAM/CRAM first with samtools view -h".into(),
            ));
        }
        let path_bio = detect_bio_format(path);
        let mut file = File::open(path)?;
        let file_len = file
            .metadata()
            .ok()
            .filter(|m| m.is_file())
            .map(|m| m.len());
        let (prefix, magic) = peek_compression(&mut file)?;
        let comp = if magic != Compression::None {
            magic
        } else if !prefix.is_empty() {
            Compression::from_path(path)
        } else {
            Compression::None
        };
        let limit = max_decompress_bytes();

        let refine_source = |mut outcome: TableLoadOutcome| -> TableLoadOutcome {
            if requested_format == InputFormat::Auto
                && outcome.table.bio_format() == BioFormat::Standard
                && outcome.filetype_source == FiletypeSource::Auto
            {
                let lower = path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let inner = strip_compression_ext(&lower);
                let delim = outcome.table.delimiter();
                let ext_matches_delim = ((inner.ends_with(".tsv") || inner.ends_with(".tab"))
                    && delim == b'\t')
                    || (inner.ends_with(".csv") && delim == b',');
                if ext_matches_delim {
                    outcome.filetype_source = FiletypeSource::Extension;
                } else {
                    outcome.filetype_source = FiletypeSource::Delimiter;
                }
            }
            outcome
        };

        // Fast path 1: uncompressed regular file -> 1 pre-sized allocation, zero Vec doublings!
        if comp == Compression::None
            && let Some(len_u64) = file_len
        {
            if let Some(msg) = detect_binary_alignment_magic(&prefix) {
                return Err(TableError::InvalidOptions(msg.into()));
            }
            if limit != usize::MAX && len_u64 > limit as u64 {
                return Err(TableError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "input exceeds maximum decompressed size limit of {} (pass --max-bytes <SIZE> or --max-bytes unlimited / VITAB_MAX_BYTES to override)",
                        format_byte_limit(limit)
                    ),
                )));
            }
            let cap = usize::try_from(len_u64).unwrap_or(prefix.len());
            let mut buf = Vec::with_capacity(cap);
            buf.extend_from_slice(&prefix);
            let remaining = limit.saturating_sub(prefix.len());
            file.take((remaining as u64).saturating_add(1))
                .read_to_end(&mut buf)?;
            if buf.len() > limit {
                return Err(TableError::Io(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "input exceeds maximum decompressed size limit of {} (pass --max-bytes to override)",
                        format_byte_limit(limit)
                    ),
                )));
            }
            return Self::from_raw_bytes_with_format(
                buf,
                opts,
                requested_format,
                Some(path_bio),
                false,
                explicit_delimiter,
                false,
            )
            .map(refine_source);
        }

        // Fast path 2: BGZF-compressed file (`.vcf.gz`/`.gff.gz`/`.bed.gz`/`.bgz`) -> parallel block inflate!
        if comp == Compression::Gzip
            && prefix.len() >= 4
            && (prefix[3] & 0x04) != 0
            && let Some(len_u64) = file_len
            && len_u64 <= (limit as u64).min(2 * 1024 * 1024 * 1024)
        {
            // Peek the opening block before reading/inflating a potentially huge renamed BAM file.
            let mut probe = Vec::with_capacity(4096);
            probe.extend_from_slice(&prefix);
            file.by_ref().take(4096).read_to_end(&mut probe)?;
            if let Some(msg) = peek_bgzf_binary_alignment_magic(&probe) {
                return Err(TableError::InvalidOptions(msg.into()));
            }
            let cap = usize::try_from(len_u64).unwrap_or(probe.len());
            let mut compressed = Vec::with_capacity(cap);
            compressed.extend_from_slice(&probe);
            file.read_to_end(&mut compressed)?;
            if let Some(bgzf_res) = try_decompress_bgzf_parallel(&compressed, limit) {
                let raw = bgzf_res?;
                return Self::from_raw_bytes_with_format(
                    raw,
                    opts,
                    requested_format,
                    Some(path_bio),
                    false,
                    explicit_delimiter,
                    false,
                )
                .map(refine_source);
            }
            let raw = decompress_to_vec(Cursor::new(compressed), Compression::Gzip)?;
            return Self::from_raw_bytes_with_format(
                raw,
                opts,
                requested_format,
                Some(path_bio),
                false,
                explicit_delimiter,
                false,
            )
            .map(refine_source);
        }

        let br = BufReader::with_capacity(256 * 1024, file);
        let buf = match decompress_to_vec_with_early_check(
            Cursor::new(prefix).chain(br),
            comp,
            limit,
        ) {
            Ok(b) => b,
            Err(e) if e.to_string().contains("Convert BAM/CRAM first with samtools view -h") => {
                return Err(TableError::InvalidOptions(
                    "Convert BAM/CRAM first with samtools view -h".into(),
                ));
            }
            Err(e) => return Err(TableError::Io(e)),
        };
        Self::from_raw_bytes_with_format(
            buf,
            opts,
            requested_format,
            Some(path_bio),
            false,
            explicit_delimiter,
            false,
        )
        .map(refine_source)
    }

    /// Streaming fast path for headless pipelines starting with `--head N`: reads only the
    /// leading metadata/header lines plus at least `max_data_rows` logical records (and at least
    /// a 64 KiB sniffing window when not at EOF) before parsing, so `vitab huge.tsv.gz --head 20`
    /// runs in O(N) time and O(N) memory instead of decompressing gigabytes.
    ///
    /// Falls back to full loading for BED-like formats (whose column count depends on scanning
    /// all records) or large `max_data_rows` (`> 50_000`).
    pub fn from_path_head_prefix(
        path: &Path,
        opts: LoadOptions,
        explicit_delimiter: bool,
        max_data_rows: usize,
    ) -> Result<Self, TableError> {
        if path
            .extension()
            .and_then(|extension| extension.to_str())
            .is_some_and(|extension| {
                extension.eq_ignore_ascii_case("bam") || extension.eq_ignore_ascii_case("cram")
            })
        {
            return Err(TableError::InvalidOptions(
                "Convert BAM/CRAM first with samtools view -h".into(),
            ));
        }
        let format = detect_bio_format(path);
        if format == BioFormat::Sam || format.is_bed_like() || max_data_rows > 50_000 {
            return Self::from_path_with_explicit_delimiter(path, opts, explicit_delimiter);
        }
        let file = File::open(path)?;
        let reader =
            open_decompressed_reader(BufReader::with_capacity(TABULAR_PROBE_BYTES, file), Some(path))?;
        Self::read_head_prefix(reader, opts, Some(format), explicit_delimiter, max_data_rows)
    }

    /// Head-prefix loading for stdin when the caller specified a delimiter explicitly.
    pub fn from_stdin_head_prefix(
        reader: impl Read + 'static,
        opts: LoadOptions,
        max_data_rows: usize,
    ) -> Result<Self, TableError> {
        let mut reader = open_decompressed_reader(BufReader::with_capacity(TABULAR_PROBE_BYTES, reader), None)?;
        let mut buf = Self::peek_head_magic(&mut reader)?;
        if max_data_rows > 50_000 {
            reader.read_to_end(&mut buf)?;
            return Self::from_raw_bytes(buf, opts, None, false, true);
        }
        Self::read_head_prefix_with_buf(reader, buf, opts, None, true, max_data_rows)
    }

    fn peek_head_magic(reader: &mut impl Read) -> Result<Vec<u8>, TableError> {
        let peek_len = 6usize.min(max_decompress_bytes());
        let mut buf = Vec::with_capacity(peek_len);
        let mut scratch = [0u8; 6];
        while buf.len() < peek_len {
            let want = (peek_len - buf.len()).min(scratch.len());
            match reader.read(&mut scratch[..want]) {
                Ok(0) => break,
                Ok(n) => buf.extend_from_slice(&scratch[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(e) => return Err(TableError::Io(e)),
            }
        }
        if let Some(msg) = detect_binary_alignment_magic(&buf) {
            return Err(TableError::InvalidOptions(msg.into()));
        }
        Ok(buf)
    }

    fn read_head_prefix(
        mut reader: impl Read,
        opts: LoadOptions,
        format: Option<BioFormat>,
        explicit_delimiter: bool,
        max_data_rows: usize,
    ) -> Result<Self, TableError> {
        let buf = Self::peek_head_magic(&mut reader)?;
        Self::read_head_prefix_with_buf(reader, buf, opts, format, explicit_delimiter, max_data_rows)
    }

    fn read_head_prefix_with_buf(
        mut reader: impl Read,
        mut buf: Vec<u8>,
        opts: LoadOptions,
        format: Option<BioFormat>,
        explicit_delimiter: bool,
        max_data_rows: usize,
    ) -> Result<Self, TableError> {
        // Parse complete physical lines with the normal parser. The final parsed row may
        // still be inside a quoted field, so only trust rows preceding it until EOF.
        // Doubling the window keeps total reparsing linear for long records or metadata.
        let mut window = TABULAR_PROBE_BYTES.saturating_sub(buf.len());
        loop {
            let n = reader.by_ref().take(window as u64).read_to_end(&mut buf)?;
            if n < window {
                return Self::from_raw_bytes(buf, opts, format, false, explicit_delimiter);
            }
            if let Some(end) = memchr::memrchr(b'\n', &buf) {
                let prefix = Self::from_raw_bytes(
                    buf[..=end].to_vec(), opts, format, false, explicit_delimiter,
                )?;
                if prefix.bio_format().is_bed_like() || prefix.bio_format() == BioFormat::Sam {
                    reader.read_to_end(&mut buf)?;
                    return Self::from_raw_bytes(buf, opts, format, false, explicit_delimiter);
                }
                if prefix.num_rows() > max_data_rows {
                    return Ok(prefix);
                }
            }
            window = buf.len().max(TABULAR_PROBE_BYTES);
        }
    }

    /// Constructs an in-memory table directly from owned headers and row vectors.
    pub fn from_owned(
        headers: Option<Vec<String>>,
        rows: Vec<Vec<String>>,
        delimiter: u8,
        quote: Option<u8>,
    ) -> Self {
        let header_cols = headers.as_ref().map_or(0, Vec::len);
        let max_data_cols = rows.iter().map(Vec::len).max().unwrap_or(0);
        let num_cols = header_cols.max(max_data_cols);
        let data_start = usize::from(headers.is_some());
        let stored_rows = headers.iter().cloned().chain(rows).map(Vec::into_boxed_slice).collect();

        Self {
            backing: Arc::new(RowBacking::Owned(stored_rows)),
            data_start,
            edited_layout: false,
            synthetic_records: false,
            headers,
            meta_lines: Arc::default(),
            front_matter: None,
            vcf_dict: None,
            vcf_header_end: None,
            base_headers_len: header_cols,
            inferred_bed_headers: false,
            num_cols,
            base_num_cols: num_cols,
            extra_cols: Vec::new(),
            delimiter,
            quote,
            bio_format: BioFormat::Standard,
            cell_edits: Arc::default(),
            numeric_cache: RwLock::new(HashMap::new()),
        }
    }

    pub fn num_rows(&self) -> usize {
        self.backing.len() - self.data_start
    }

    pub(crate) fn has_source_record_layout(&self) -> bool {
        self.bio_format == BioFormat::Standard && !self.synthetic_records
    }

    pub(crate) fn row_layout(&self) -> RowLayout {
        RowLayout {
            data_start: self.data_start,
            has_header: self.headers.is_some(),
            base_width: self.base_num_cols,
            edited: self.edited_layout,
        }
    }

    pub(crate) fn source_record_count(&self) -> usize {
        self.backing.len()
    }

    pub(crate) fn layout_for_roles(&self, metadata_count: usize, has_header: bool) -> RowLayout {
        let width = (metadata_count..self.backing.len())
            .into_par_iter()
            .map(|r| self.source_record_width(r))
            .max()
            .unwrap_or(0);
        RowLayout {
            data_start: metadata_count + usize::from(has_header),
            has_header,
            base_width: width,
            edited: true,
        }
    }

    /// Rebuilds header and displayed metadata from the immutable, already decoded source records.
    pub(crate) fn restore_row_layout(&mut self, layout: RowLayout) {
        if layout == self.row_layout() {
            return;
        }
        self.data_start = layout.data_start;
        self.edited_layout = layout.edited;
        let prefix = layout.metadata_count();
        self.headers = layout.has_header.then(|| self.source_record_fields(prefix));
        self.base_headers_len = self.headers.as_ref().map_or(0, Vec::len);
        self.base_num_cols = layout.base_width;
        self.num_cols = layout.base_width;
        self.extra_cols.clear();
        self.meta_lines = (0..prefix)
            .filter(|&record| self.is_displayed_meta_record(record))
            .take(MAX_META_LINES)
            .map(|record| self.source_record_text(record).into_owned())
            .collect();
        self.numeric_cache.get_mut().unwrap_or_else(|err| err.into_inner()).clear();
    }

    pub(crate) fn meta_source_record(&self, displayed_index: usize) -> Option<usize> {
        if self.bio_format != BioFormat::Standard || displayed_index >= self.meta_lines.len() {
            return None;
        }
        let prefix = self.row_layout().metadata_count();
        (0..prefix).filter(|&record| self.is_displayed_meta_record(record)).nth(displayed_index)
    }

    fn is_displayed_meta_record(&self, record: usize) -> bool {
        match self.backing.as_ref() {
            RowBacking::Arena { arena, bounds, .. } => {
                let (start, end) = bounds[record];
                !arena[start as usize..end as usize].trim_ascii().is_empty()
            }
            RowBacking::Owned(_) => true,
        }
    }

    /// Visits the uncapped source preamble, including separators omitted from the metadata panel.
    pub(crate) fn standard_metadata_records(&self) -> impl ExactSizeIterator<Item = Cow<'_, str>> + '_ {
        debug_assert_eq!(self.bio_format, BioFormat::Standard);
        let override_lines = self.front_matter.as_ref().and_then(|fm| fm.meta_lines.as_deref());
        let len = override_lines.map_or_else(|| self.row_layout().metadata_count(), <[String]>::len);
        (0..len).map(move |idx| match override_lines {
            Some(lines) => Cow::Borrowed(lines[idx].as_str()),
            None => self.source_record_text(idx),
        })
    }

    pub(crate) fn all_standard_metadata_records_vec(&self) -> Vec<String> {
        self.standard_metadata_records().map(Cow::into_owned).collect()
    }

    pub(crate) fn copyable_meta_lines(&self) -> Vec<String> {
        if self.bio_format == BioFormat::Standard {
            self.all_standard_metadata_records_vec()
        } else {
            self.meta_lines().to_vec()
        }
    }

    pub(crate) fn base_headers_unmodified(&self) -> Option<&[String]> {
        self.headers
            .as_deref()
            .map(|h| &h[..self.base_headers_len.min(h.len())])
    }

    pub(crate) fn displayed_meta_raw_indices(&self) -> Vec<usize> {
        if self.bio_format != BioFormat::Standard {
            return Vec::new();
        }
        self.standard_metadata_records()
            .enumerate()
            .filter_map(|(idx, line)| (!line.trim_ascii().is_empty()).then_some(idx))
            .take(MAX_META_LINES)
            .collect()
    }

    pub(crate) fn is_meta_truncated(&self) -> bool {
        if self.bio_format != BioFormat::Standard {
            return false;
        }
        self.standard_metadata_records()
            .filter(|line| !line.trim_ascii().is_empty())
            .take(MAX_META_LINES + 1)
            .count()
            > MAX_META_LINES
    }

    pub(crate) fn is_meta_at_edit_limit(&self) -> bool {
        if self.bio_format != BioFormat::Standard {
            return false;
        }
        self.standard_metadata_records()
            .filter(|line| !line.trim_ascii().is_empty())
            .take(MAX_META_LINES)
            .count()
            >= MAX_META_LINES
    }

    fn source_record_text(&self, record: usize) -> Cow<'_, str> {
        match self.backing.as_ref() {
            RowBacking::Arena { arena, bounds, .. } => {
                let (start, end) = bounds[record];
                Cow::Borrowed(&arena[start as usize..end as usize])
            }
            RowBacking::Owned(rows) => Cow::Owned(rows[record].join(&(self.delimiter as char).to_string())),
        }
    }

    fn source_record_fields(&self, record: usize) -> Vec<String> {
        match self.backing.as_ref() {
            RowBacking::Arena { arena, bounds, has_quotes } => {
                let (start, end) = bounds[record];
                let quote = if *has_quotes { self.quote } else { None };
                record_fields(&arena[start as usize..end as usize], self.delimiter, quote)
                    .map(Cow::into_owned)
                    .collect()
            }
            RowBacking::Owned(rows) => rows[record].to_vec(),
        }
    }

    /// Physical width of a source record, before padding ragged rows for display.
    pub(crate) fn source_record_width(&self, record: usize) -> usize {
        let raw_width = match self.backing.as_ref() {
            RowBacking::Arena { arena, bounds, has_quotes } => {
                let (start, end) = bounds[record];
                let quote = if *has_quotes { self.quote } else { None };
                count_fields(&arena.as_bytes()[start as usize..end as usize], self.delimiter, quote)
            }
            RowBacking::Owned(rows) => rows[record].len(),
        };
        let edited_width = self
            .cell_edits
            .get(&record)
            .and_then(|row| row.iter().rev().find(|(col, _)| *col < self.base_num_cols))
            .map_or(0, |(col, _)| col + 1);
        raw_width.max(edited_width)
    }

    pub fn num_cols(&self) -> usize {
        self.num_cols
    }

    pub fn base_num_cols(&self) -> usize {
        self.base_num_cols
    }

    /// Width contributed by the declared header and the retained records, before derived columns.
    pub(crate) fn head_base_width(&self, rows: &[u32]) -> usize {
        let declared = if self.inferred_bed_headers { 0 } else { self.base_headers_len };
        if declared == self.base_num_cols {
            return declared;
        }
        let mut width = declared;
        for &row in rows {
            let fields = self.source_record_width(self.data_start + row as usize);
            width = width.max(fields);
            if width == self.base_num_cols {
                break;
            }
        }
        width
    }

    pub fn headers(&self) -> Option<&[String]> {
        match self.front_matter.as_ref().and_then(|fm| fm.headers.as_ref()) {
            Some(opt) => opt.as_deref(),
            None => self.headers.as_deref(),
        }
    }

    /// Returns leading file header/comment lines captured during load (VCF `##...`, GFF `#...`,
    /// BED `browser`/`track`/`#...`, or standard TSV/CSV leading `#` comment preambles).
    pub fn meta_lines(&self) -> &[String] {
        self.displayed_metadata()
    }

    pub(crate) fn displayed_metadata(&self) -> &Arc<[String]> {
        self.front_matter.as_ref()
            .and_then(|fm| fm.displayed_meta.as_ref())
            .unwrap_or(&self.meta_lines)
    }

    /// Returns `true` when the file had captured leading header/comment lines.
    pub fn has_meta_lines(&self) -> bool {
        !self.meta_lines().is_empty()
    }

    /// Returns the parsed VCF `##INFO`/`##FORMAT`/`##FILTER`/`##ALT` dictionary, if applicable.
    pub fn vcf_header_dict(&self) -> Option<&crate::meta::VcfHeaderDict> {
        self.vcf_dict.as_deref()
    }

    /// Returns the original VCF header, including the `#CHROM` line.
    pub(crate) fn raw_vcf_header(&self) -> Option<&str> {
        let end = self.vcf_header_end?;
        let RowBacking::Arena { arena, .. } = self.backing.as_ref() else {
            return None;
        };
        Some(arena[..end].trim_start_matches('\u{feff}'))
    }

    /// Patch only original VCF fields, keeping each record's actual width. Empty
    /// padding in a rectangular table must not become a new genotype column.
    pub(crate) fn vcf_record(&self, row: usize) -> Result<Cow<'_, str>, String> {
        if let Some(line) = self.raw_arena_line(row) {
            return Ok(Cow::Borrowed(line));
        }
        let record = self.data_start + row;
        let edits = self.cell_edits.get(&record).ok_or("source record unavailable")?;
        let raw = self.source_record_text(record);
        let mut fields: Vec<_> = raw.split('\t').collect();
        for (col, value) in edits.iter().take_while(|(col, _)| *col < self.base_num_cols) {
            let name = self.col_name(*col).unwrap_or("unknown");
            let field = fields.get_mut(*col)
                .ok_or_else(|| format!("field {name} is absent from the source record"))?;
            if value.is_empty() || value.chars().any(char::is_control) {
                return Err(format!("invalid {name}: use . for missing data and no control characters"));
            }
            *field = value;
        }
        Ok(Cow::Owned(fields.join("\t")))
    }

    pub fn col_name(&self, phys_col: usize) -> Option<&str> {
        if phys_col < self.base_num_cols {
            self.headers()
                .and_then(|hdrs| hdrs.get(phys_col).map(String::as_str))
        } else {
            self.extra_cols
                .get(phys_col - self.base_num_cols)
                .map(|c| c.name.as_str())
        }
    }

    pub(crate) fn rename_extra_col(&mut self, phys_col: usize, name: String) -> bool {
        if let Some(extra) = phys_col
            .checked_sub(self.base_num_cols)
            .and_then(|idx| self.extra_cols.get_mut(idx))
        {
            extra.name = name.clone();
            if let Some(hdrs) = &mut self.headers
                && let Some(slot) = hdrs.get_mut(phys_col)
            {
                *slot = name;
            }
            true
        } else {
            false
        }
    }

    /// Appends a derived physical column with header `name` and per-row `values`,
    /// returning its new physical column index.
    pub fn append_column(&mut self, name: String, values: Vec<String>) -> usize {
        self.append_column_with_kind(name, values, ExtraColumnKind::Calculated)
    }

    /// Appends a derived physical column with an explicit [`ExtraColumnKind`],
    /// returning its new physical column index.
    pub fn append_column_with_kind(
        &mut self,
        name: String,
        values: Vec<String>,
        kind: ExtraColumnKind,
    ) -> usize {
        let packed = PackedCol::from_strings(values, self.num_rows());
        self.append_packed_column_with_kind(name, packed, None, kind)
    }

    /// Appends a derived physical column with optional [`UnpackOrigin`] provenance metadata,
    /// returning its new physical column index.
    pub fn append_column_with_origin(
        &mut self,
        name: String,
        values: Vec<String>,
        origin: Option<UnpackOrigin>,
    ) -> usize {
        let packed = PackedCol::from_strings(values, self.num_rows());
        self.append_packed_column_with_origin(name, packed, origin)
    }

    /// Appends a pre-packed contiguous [`PackedCol`] column directly (zero intermediate `Vec<String>`).
    pub fn append_packed_column_with_origin(
        &mut self,
        name: String,
        values: PackedCol,
        origin: Option<UnpackOrigin>,
    ) -> usize {
        let kind = if origin.is_some() {
            ExtraColumnKind::Unpacked
        } else {
            ExtraColumnKind::Calculated
        };
        self.append_packed_column_with_kind(name, values, origin, kind)
    }

    fn append_packed_column_with_kind(
        &mut self,
        name: String,
        values: PackedCol,
        origin: Option<UnpackOrigin>,
        kind: ExtraColumnKind,
    ) -> usize {
        let new_idx = self.num_cols;
        if let Some(hdrs) = &mut self.headers {
            pad_headers(hdrs, self.num_cols);
            hdrs.push(name.clone());
        }
        self.extra_cols.push(ExtraColumn {
            name,
            values,
            origin,
            kind,
        });
        self.num_cols += 1;
        if let Ok(mut cache) = self.numeric_cache.write() {
            cache.remove(&new_idx);
        }
        new_idx
    }

    /// Returns the [`ExtraColumnKind`] for a dynamically appended physical column, if any.
    pub fn extra_col_kind(&self, phys_col: usize) -> Option<ExtraColumnKind> {
        phys_col
            .checked_sub(self.base_num_cols)
            .and_then(|offset| self.extra_cols.get(offset))
            .map(|c| c.kind)
    }

    /// Finds an already-unpacked physical column matching `(source_phys_col, kv_key, dialect)`.
    pub fn find_unpacked_column(
        &self,
        source_phys_col: usize,
        kv_key: &str,
        dialect: crate::kv::KvDialect,
    ) -> Option<usize> {
        self.extra_cols.iter().enumerate().find_map(|(offset, col)| {
            let origin = col.origin.as_ref()?;
            (origin.source_phys_col == source_phys_col
                && origin.kv_key == kv_key
                && origin.dialect == dialect)
                .then_some(self.base_num_cols + offset)
        })
    }

    /// Returns the unpack provenance metadata for `phys_col`, if it was created by `:unpack`.
    pub fn unpack_origin(&self, phys_col: usize) -> Option<&UnpackOrigin> {
        if phys_col < self.base_num_cols {
            return None;
        }
        self.extra_cols
            .get(phys_col - self.base_num_cols)
            .and_then(|c| c.origin.as_ref())
    }

    /// Returns the human-readable source column name for an unpacked column `phys_col`.
    pub fn unpack_source_name(&self, phys_col: usize) -> Option<String> {
        let origin = self.unpack_origin(phys_col)?;
        Some(
            self.col_name(origin.source_phys_col)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("col_{}", origin.source_phys_col + 1)),
        )
    }

    /// Returns the number of appended extra columns beyond the original base columns.
    pub fn extra_col_count(&self) -> usize {
        self.extra_cols.len()
    }

    /// Snapshots appended extra columns for history undo/redo synchronization.
    pub fn snapshot_extra_columns(&self) -> Vec<ExtraColumn> {
        self.extra_cols.clone()
    }

    /// Restores appended extra columns from a history snapshot, updating `num_cols`,
    /// `headers`, and evicting `numeric_cache` only for changed/removed extra columns.
    pub fn restore_extra_columns(&mut self, extra: &[ExtraColumn]) {
        let prev = std::mem::take(&mut self.extra_cols);
        self.extra_cols = extra.to_vec();
        self.num_cols = self.base_num_cols + self.extra_cols.len();
        if let Some(ref mut hdrs) = self.headers {
            hdrs.truncate(self.base_headers_len);
            if !self.extra_cols.is_empty() {
                pad_headers(hdrs, self.base_num_cols);
                for col in &self.extra_cols {
                    hdrs.push(col.name.clone());
                }
            }
        }
        if let Ok(mut cache) = self.numeric_cache.write() {
            let base = self.base_num_cols;
            cache.retain(|&col, _| {
                if col < base {
                    return true;
                }
                let off = col - base;
                match (prev.get(off), self.extra_cols.get(off)) {
                    (Some(a), Some(b)) => a.values.ptr_eq(&b.values),
                    _ => false,
                }
            });
        }
    }

    /// Appending columns only pads and extends the backing header. Its length
    /// can differ from both the table width and a renamed or stripped overlay.
    pub(crate) fn raw_header_len(&self) -> usize {
        self.headers.as_ref().map_or(0, Vec::len)
    }

    pub(crate) fn rollback_column_append(&mut self, extra_len: usize, header_len: usize) {
        if self.extra_cols.len() == extra_len {
            return;
        }
        self.truncate_extra_columns(extra_len, None);
        if let Some(headers) = &mut self.headers {
            headers.truncate(header_len);
        }
    }

    /// Truncates appended extra columns back to `target_extra_len`, optionally restoring
    /// `headers` and evicting `numeric_cache` entries for removed columns.
    pub fn truncate_extra_columns(
        &mut self,
        target_extra_len: usize,
        restore_headers: Option<Option<Vec<String>>>,
    ) {
        if target_extra_len < self.extra_cols.len() {
            let old_num_cols = self.num_cols;
            self.extra_cols.truncate(target_extra_len);
            self.num_cols = self.base_num_cols + self.extra_cols.len();
            if let Ok(mut cache) = self.numeric_cache.write() {
                for idx in self.num_cols..old_num_cols {
                    cache.remove(&idx);
                }
            }
        }
        if let Some(prev_headers) = restore_headers {
            self.headers = prev_headers;
        } else if let Some(hdrs) = &mut self.headers {
            hdrs.truncate(self.num_cols);
        }
    }

    pub(crate) fn snapshot_cell_edits(&self) -> CellEdits {
        self.cell_edits.clone()
    }

    pub(crate) fn restore_cell_edits(&mut self, edits: CellEdits) {
        if !Arc::ptr_eq(&self.cell_edits, &edits) {
            self.cell_edits = edits;
            self.numeric_cache
                .get_mut()
                .unwrap_or_else(|err| err.into_inner())
                .clear();
        }
    }

    /// Builds a sparse snapshot keyed by source record, so view order cannot retarget an edit.
    pub(crate) fn with_cell_edits(
        &self,
        changes: impl IntoIterator<Item = (usize, usize, String)>,
    ) -> CellEdits {
        let mut edits = self.cell_edits.clone();
        let edited_rows = Arc::make_mut(&mut edits);
        for (row, col, value) in changes {
            let record = self.data_start + row;
            if self.original_cell(row, col) == value {
                if let Some(row_edits) = edited_rows.get_mut(&record) {
                    let cells = Arc::make_mut(row_edits);
                    if let Ok(index) = cells.binary_search_by_key(&col, |(column, _)| *column) {
                        cells.remove(index);
                    }
                    if cells.is_empty() {
                        edited_rows.remove(&record);
                    }
                }
                continue;
            }
            let cells = Arc::make_mut(edited_rows.entry(record).or_default());
            match cells.binary_search_by_key(&col, |(column, _)| *column) {
                Ok(index) => cells[index].1 = value.into(),
                Err(index) => cells.insert(index, (col, value.into())),
            }
        }
        edits
    }

    pub(crate) fn has_cell_edits(&self) -> bool {
        !self.cell_edits.is_empty()
    }

    /// Structural edits rebuild the packed columns with current values. Preserve only
    /// overlays on base fields when the base backing itself is reused.
    pub(crate) fn retain_base_edits(&mut self) {
        let base = self.base_num_cols;
        Arc::make_mut(&mut self.cell_edits).retain(|_, row| {
            if row.last().is_some_and(|(col, _)| *col >= base) {
                Arc::make_mut(row).retain(|(col, _)| *col < base);
            }
            !row.is_empty()
        });
    }

    pub(crate) fn has_edits_in_prefix(&self, end: usize) -> bool {
        self.cell_edits.keys().any(|&record| record < end)
    }

    /// Returns the raw UTF-8 line of an unedited arena-backed row for zero-copy access.
    #[inline]
    pub fn raw_arena_line(&self, row_idx: usize) -> Option<&str> {
        let record = self.data_start.checked_add(row_idx)?;
        if self.cell_edits.get(&record)
            .and_then(|edits| edits.first())
            .is_some_and(|(col, _)| *col < self.base_num_cols)
        {
            return None;
        }
        match self.backing.as_ref() {
            RowBacking::Arena { arena, bounds, .. } => {
                let &(s, e) = bounds.get(record)?;
                Some(&arena[s as usize..e as usize])
            }
            RowBacking::Owned(_) => None,
        }
    }

    /// Returns `true` if this arena-backed table actually contains any quote bytes.
    #[inline]
    pub fn has_quotes(&self) -> bool {
        match self.backing.as_ref() {
            RowBacking::Arena { has_quotes, .. } => *has_quotes,
            RowBacking::Owned(_) => self.quote.is_some(),
        }
    }

    /// Returns the decoded cell string for `(row_idx, phys_col)`, or `""` when ragged/out of range.
    #[inline]
    pub fn cell(&self, row_idx: usize, phys_col: usize) -> Cow<'_, str> {
        if phys_col >= self.num_cols || row_idx >= self.num_rows() {
            return Cow::Borrowed("");
        }
        if let Some(row) = self.cell_edits.get(&(self.data_start + row_idx))
            && let Ok(index) = row.binary_search_by_key(&phys_col, |(col, _)| *col)
        {
            return Cow::Borrowed(&row[index].1);
        }
        self.original_cell(row_idx, phys_col)
    }

    fn original_cell(&self, row_idx: usize, phys_col: usize) -> Cow<'_, str> {
        if phys_col >= self.base_num_cols {
            return self.extra_cols[phys_col - self.base_num_cols]
                .values
                .get(row_idx)
                .map(Cow::Borrowed)
                .unwrap_or(Cow::Borrowed(""));
        }
        match self.backing.as_ref() {
            RowBacking::Owned(rows) => rows
                .get(self.data_start + row_idx)
                .and_then(|cells| cells.get(phys_col))
                .map(|s| Cow::Borrowed(s.as_str()))
                .unwrap_or(Cow::Borrowed("")),
            RowBacking::Arena {
                arena,
                bounds,
                has_quotes,
            } => {
                let Some(&(start, end)) = bounds.get(self.data_start + row_idx) else {
                    return Cow::Borrowed("");
                };
                let line = &arena[start as usize..end as usize];
                if self.bio_format == BioFormat::Sam {
                    return Cow::Borrowed(crate::sam::fields(line).nth(phys_col).unwrap_or(""));
                }
                if !*has_quotes
                    || self
                        .quote
                        .is_none_or(|q| memchr::memchr(q, line.as_bytes()).is_none())
                {
                    Cow::Borrowed(extract_unquoted_cell_str(line, self.delimiter, phys_col))
                } else {
                    record_fields(line, self.delimiter, self.quote)
                        .nth(phys_col)
                        .unwrap_or(Cow::Borrowed(""))
                }
            }
        }
    }

    /// Decodes all `num_cols` cells for `row_idx` into a caller-owned scratch buffer (reusing its
    /// capacity across rows to eliminate per-row `Vec` allocations).
    pub fn row_cells_into<'a>(&'a self, row_idx: usize, out: &mut Vec<Cow<'a, str>>) {
        self.base_row_prefix_into(row_idx, self.base_num_cols, out);
        if row_idx >= self.num_rows() {
            out.resize(self.num_cols, Cow::Borrowed(""));
            return;
        }
        for col in self.base_num_cols..self.num_cols {
            out.push(self.cell(row_idx, col));
        }
    }

    /// Decodes only the requested prefix of base fields, padding ragged rows.
    pub(crate) fn base_row_prefix_into<'a>(
        &'a self,
        row_idx: usize,
        cols: usize,
        out: &mut Vec<Cow<'a, str>>,
    ) {
        out.clear();
        let cols = cols.min(self.base_num_cols);
        if cols == 0 {
            return;
        }
        let record = self.data_start.checked_add(row_idx);
        match self.backing.as_ref() {
            RowBacking::Owned(rows) => {
                if let Some(row) = record.and_then(|r| rows.get(r)) {
                    out.extend(row.iter().take(cols).map(|s| Cow::Borrowed(s.as_str())));
                }
            }
            RowBacking::Arena {
                arena,
                bounds,
                has_quotes,
            } => {
                if let Some(&(start, end)) = record.and_then(|r| bounds.get(r)) {
                    let line = &arena[start as usize..end as usize];
                    if self.bio_format == BioFormat::Sam {
                        out.extend(crate::sam::fields(line).take(cols).map(Cow::Borrowed));
                        out.resize(cols, Cow::Borrowed(""));
                        return;
                    }
                    let quote = if *has_quotes { self.quote } else { None };
                    let limit = if cols == self.base_num_cols {
                        usize::MAX
                    } else {
                        cols
                    };
                    split_record_str_into(line, self.delimiter, quote, limit, out);
                }
            }
        }
        out.resize(cols, Cow::Borrowed(""));
        if let Some(edits) = record.and_then(|r| self.cell_edits.get(&r)) {
            for (col, value) in edits.iter().take_while(|(col, _)| *col < cols) {
                out[*col] = Cow::Borrowed(value);
            }
        }
    }

    /// Joins decoded fields in the requested order for whole-record matching.
    pub(crate) fn join_row_fields<'a>(
        &'a self,
        row_idx: usize,
        columns: &[usize],
        cells: &mut Vec<Cow<'a, str>>,
        text: &mut String,
    ) {
        self.row_cells_into(row_idx, cells);
        text.clear();
        for (i, &col) in columns.iter().enumerate() {
            if i > 0 {
                text.push('\t');
            }
            if let Some(value) = cells.get(col) {
                text.push_str(value);
            }
        }
    }

    /// Returns all `num_cols` decoded cells for `row_idx`, padding ragged rows with `""`.
    pub fn row_cells(&self, row_idx: usize) -> Vec<Cow<'_, str>> {
        let mut cells = Vec::with_capacity(self.num_cols);
        self.row_cells_into(row_idx, &mut cells);
        cells
    }

    /// Returns an already-cached `numeric_col` without triggering a full-table parse.
    pub fn cached_numeric_col(&self, phys_col: usize) -> Option<Arc<Vec<f64>>> {
        self.numeric_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&phys_col)
            .map(Arc::clone)
    }

    /// Samples up to `sample_limit` rows (spread across start/middle/end) to check whether
    /// `phys_col` has any finite numeric value before allocating a full `numeric_col` cache.
    pub fn sample_has_numeric(&self, phys_col: usize, sample_limit: usize) -> bool {
        let n = self.num_rows();
        if n == 0 || phys_col >= self.num_cols || sample_limit == 0 {
            return false;
        }
        if self.cached_numeric_col(phys_col).is_some() {
            return true;
        }
        let step = (n / sample_limit).max(1);
        let mut idx = 0usize;
        let mut checked = 0usize;
        while idx < n && checked < sample_limit {
            let cell = self.cell(idx, phys_col);
            if !is_na_str_for_format(cell.as_ref(), self.bio_format)
                && parse_f64_or_nan(cell.as_ref()).is_finite()
            {
                return true;
            }
            idx += step;
            checked += 1;
        }
        // Always check the last row too.
        let last = self.cell(n - 1, phys_col);
        !is_na_str_for_format(last.as_ref(), self.bio_format)
            && parse_f64_or_nan(last.as_ref()).is_finite()
    }

    /// Returns a cached numeric column, preparing it sequentially on first use.
    pub fn numeric_col(&self, phys_col: usize) -> Arc<Vec<f64>> {
        self.prepare_numeric_col(phys_col, false)
    }

    pub(crate) fn prepare_numeric_col(&self, phys_col: usize, parallel: bool) -> Arc<Vec<f64>> {
        if let Some(cached) = self
            .numeric_cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(&phys_col)
        {
            return Arc::clone(cached);
        }

        let parse_row = |row| {
            let cell = self.cell(row, phys_col);
            if self.is_na(&cell) {
                f64::NAN
            } else {
                parse_f64_or_nan(&cell)
            }
        };
        let rows = 0..self.num_rows();
        let values = if parallel {
            rows.into_par_iter().map(parse_row).collect()
        } else {
            rows.map(parse_row).collect()
        };
        let computed = Arc::new(values);

        let mut guard = self
            .numeric_cache
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .entry(phys_col)
            .or_insert_with(|| Arc::clone(&computed));
        Arc::clone(entry)
    }

    /// Resolves a header name to a physical column index: leftmost visible match first, then hidden.
    pub fn resolve_col_by_name(&self, name: &str, col_order: &[usize]) -> Option<usize> {
        for &phys in col_order {
            if self.col_name(phys).is_some_and(|h| h == name) {
                return Some(phys);
            }
        }
        (0..self.num_cols).find(|&phys| self.col_name(phys).is_some_and(|h| h == name))
    }

    /// Collects up to `limit` distinct non-NA sample values for `phys_col` across `row_indices`.
    pub fn sample_values(&self, phys_col: usize, row_indices: &[u32], limit: usize) -> Vec<String> {
        if limit == 0 || phys_col >= self.num_cols {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(limit);
        for &row_idx in row_indices {
            let val = self.cell(row_idx as usize, phys_col);
            if !self.is_na(&val) && !out.iter().any(|existing| existing == val.as_ref()) {
                out.push(val.into_owned());
                if out.len() >= limit {
                    break;
                }
            }
        }
        out
    }

    pub fn delimiter(&self) -> u8 {
        self.delimiter
    }

    pub fn quote(&self) -> Option<u8> {
        self.quote
    }

    pub fn bio_format(&self) -> BioFormat {
        self.bio_format
    }

    /// Returns `true` if `s` represents a missing value for this table's [`BioFormat`]
    /// (treating `"."` as NA for GFF/GTF/VCF files in addition to standard NA tokens).
    pub fn is_na(&self, s: &str) -> bool {
        is_na_str_for_format(s, self.bio_format)
    }
}

/// Returns `true` if `s` (after trimming surrounding whitespace) represents a missing value
/// (`""`, `"NA"`, `"NaN"`, `"NAN"`, `"nan"`, `"null"`, `"NULL"`, `"#N/A"`).
pub fn is_na_str(s: &str) -> bool {
    matches!(
        s.trim(),
        "" | "NA" | "NaN" | "NAN" | "nan" | "null" | "NULL" | "#N/A"
    )
}

/// Returns `true` if `s` represents a missing value under `bio_format`
/// (recognizing `"."` as NA for GFF/GTF, VCF, and BED/peak/bedGraph tables).
pub fn is_na_str_for_format(s: &str, bio_format: BioFormat) -> bool {
    let t = s.trim();
    matches!(
        t,
        "" | "NA" | "NaN" | "NAN" | "nan" | "null" | "NULL" | "#N/A"
    ) || ((matches!(bio_format, BioFormat::Gff | BioFormat::Vcf) || bio_format.is_bed_like())
        && t == ".")
}

/// Returns `true` if `trimmed` has a non-zero digit in its mantissa yet parses as `0.0` (underflow, e.g. `1e-350`).
pub fn numeric_underflows_to_zero(trimmed: &str, parsed: f64) -> bool {
    if parsed != 0.0 {
        return false;
    }
    let mantissa = trimmed
        .split_once(['e', 'E'])
        .map_or(trimmed, |(m, _)| m);
    mantissa.bytes().any(|b| matches!(b, b'1'..=b'9'))
}

/// Returns `true` if `trimmed` is a leading-zero multi-digit integer identifier like `"00123"` or `"-01"`.
pub fn has_leading_zero_int(trimmed: &str) -> bool {
    let unsigned = trimmed
        .strip_prefix(['+', '-'])
        .unwrap_or(trimmed);
    unsigned.len() > 1
        && unsigned.as_bytes()[0] == b'0'
        && unsigned.as_bytes()[1].is_ascii_digit()
        && unsigned.bytes().all(|b| b.is_ascii_digit())
}

/// Returns `true` if `trimmed` is an integer literal whose magnitude exceeds IEEE-754 `f64`'s
/// 53-bit exact integer range (`2^53 = 9_007_199_254_740_992`), so `f64` equality would conflate distinct IDs.
pub fn exceeds_f64_exact_int(trimmed: &str) -> bool {
    let unsigned = trimmed
        .strip_prefix(['+', '-'])
        .unwrap_or(trimmed);
    let unsigned = unsigned.trim_start_matches('0');
    if unsigned.is_empty() || !unsigned.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    if unsigned.len() > 16 {
        return true;
    }
    if unsigned.len() < 16 {
        return false;
    }
    unsigned
        .parse::<u64>()
        .map_or(true, |v| v > (1u64 << 53))
}

/// Parses `s` as a finite `f64`, returning `f64::NAN` for missing values, non-numeric text,
/// non-finite tokens (`"inf"`, `"Infinity"`), or subnormal underflow (`"1e-400"`).
pub fn parse_f64_or_nan(s: &str) -> f64 {
    let trimmed = s.trim();
    if matches!(
        trimmed,
        "" | "NA" | "NaN" | "NAN" | "nan" | "null" | "NULL" | "#N/A"
    ) {
        return f64::NAN;
    }
    match trimmed.parse::<f64>() {
        Ok(v) if v.is_finite() && !numeric_underflows_to_zero(trimmed, v) => v,
        _ => f64::NAN,
    }
}

/// Parses `s` as an `f64` suitable for lossless numeric equality checks: rejects leading-zero
/// identifiers (`"00123"`), `>2^53` integers (`"9007199254740993"`), non-finite strings, and
/// non-zero subnormal underflow (`"1e-400"`).
pub fn parse_exact_f64_for_eq(s: &str) -> Option<f64> {
    let trimmed = s.trim();
    if trimmed.is_empty()
        || has_leading_zero_int(trimmed)
        || exceeds_f64_exact_int(trimmed)
    {
        return None;
    }
    let v = trimmed.parse::<f64>().ok()?;
    if !v.is_finite() || numeric_underflows_to_zero(trimmed, v) {
        return None;
    }
    Some(v)
}

/// Checks whether `tok` is a POSIX `ls -l` mode field (e.g. `-rw-r--r--@`, `drwxr-xr-x+`).
fn is_ls_long_mode(tok: &str) -> bool {
    let bytes = tok.as_bytes();
    if bytes.len() < 10 || bytes.len() > 11 {
        return false;
    }
    if bytes.len() == 11 && !matches!(bytes[10], b'@' | b'+' | b'.') {
        return false;
    }
    matches!(bytes[0], b'-' | b'd' | b'l' | b'c' | b'b' | b'p' | b's' | b'D')
        && matches!(bytes[1], b'r' | b'-')
        && matches!(bytes[2], b'w' | b'-')
        && matches!(bytes[3], b'x' | b's' | b'S' | b'-')
        && matches!(bytes[4], b'r' | b'-')
        && matches!(bytes[5], b'w' | b'-')
        && matches!(bytes[6], b'x' | b's' | b'S' | b'-')
        && matches!(bytes[7], b'r' | b'-')
        && matches!(bytes[8], b'w' | b'-')
        && matches!(bytes[9], b'x' | b't' | b'T' | b'-')
}

fn is_ls_total_line(line: &str) -> bool {
    let trimmed = line.trim();
    if let Some(rest) = trimmed.strip_prefix("total ") {
        let r = rest.trim();
        !r.is_empty() && r.bytes().next().is_some_and(|b| b.is_ascii_digit())
    } else {
        false
    }
}

/// Splits `line` into at most `max_cols` whitespace-separated fields, preserving all internal
/// whitespace in the final column (e.g. `COMMAND` in `ps aux` or `Mounted on` in `df -h`).
fn split_whitespace_max_cols(line: &str, max_cols: usize) -> Vec<String> {
    if max_cols == 0 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity(max_cols);
    let mut rest = line.trim_start();
    while !rest.is_empty() && out.len() + 1 < max_cols {
        match rest.find(char::is_whitespace) {
            Some(pos) => {
                out.push(rest[..pos].to_string());
                rest = rest[pos..].trim_start();
            }
            None => {
                out.push(rest.to_string());
                rest = "";
            }
        }
    }
    if !rest.is_empty() {
        out.push(rest.trim_end_matches(['\r', '\n']).to_string());
    }
    out
}

/// Parses a single `ls -l` / `ls -la` / `ls -lh` entry into 7 columns:
/// `[PERMS, LINKS, USER, GROUP, SIZE, MODIFIED, NAME]`, preserving spaces & symlinks in `NAME`.
fn parse_ls_long_line(line: &str) -> Option<Vec<String>> {
    let rest = line.trim_start();
    fn take_tok(s: &str) -> Option<(&str, &str)> {
        let s = s.trim_start();
        if s.is_empty() {
            return None;
        }
        match s.find(char::is_whitespace) {
            Some(pos) => Some((&s[..pos], s[pos..].trim_start())),
            None => Some((s, "")),
        }
    }
    let (perms, r) = take_tok(rest)?;
    if !is_ls_long_mode(perms) {
        return None;
    }
    let (links, r) = take_tok(r)?;
    let (user, r) = take_tok(r)?;
    let (group, r) = take_tok(r)?;
    let (size_tok, r) = take_tok(r)?;
    // Device nodes (`c`/`b`) have `major, minor` (e.g. `3, 0`) instead of a single byte count.
    let (size, r) = if size_tok.ends_with(',') {
        let (minor, r2) = take_tok(r)?;
        (format!("{size_tok} {minor}"), r2)
    } else {
        (size_tok.to_string(), r)
    };
    // Date formats:
    // - ISO: `2026-12-06 13:04` (2 tokens) or `2026-12-06` (1 token)
    // - Traditional POSIX/BSD/GNU: `Dec  6 13:04` or `Dec  6  2025` (3 tokens)
    let (d1, r) = take_tok(r)?;
    let (modified, name_rest) = if d1.contains('-') && d1.len() >= 8 {
        if let Some((d2, r2)) = take_tok(r)
            && d2.contains(':')
            && !r2.is_empty()
        {
            (format!("{d1} {d2}"), r2)
        } else {
            (d1.to_string(), r)
        }
    } else {
        let (d2, r2) = take_tok(r)?;
        let (d3, r3) = take_tok(r2)?;
        (format!("{d1} {d2} {d3}"), r3)
    };
    let name = name_rest.trim_end_matches(['\r', '\n']).to_string();
    Some(vec![
        perms.to_string(),
        links.to_string(),
        user.to_string(),
        group.to_string(),
        size,
        modified,
        name,
    ])
}

/// Looks for a stable field count in complete, quote-aware records from a bounded sample.
pub(crate) fn sniff_delimiter(bytes: &[u8], opts: LoadOptions, stdin: bool) -> Option<u8> {
    let limit = TABULAR_PROBE_BYTES.min(max_decompress_bytes());
    let limited = bytes.len() >= limit;
    let bytes = &bytes[..bytes.len().min(limit)];
    let bytes = match std::str::from_utf8(bytes) {
        Ok(text) => text.as_bytes(),
        Err(err) => &bytes[..err.valid_up_to()],
    };
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);

    let mut candidates = b"\t,;|".iter().copied().filter(|&delimiter| {
        if opts.quote == Some(delimiter) {
            return false;
        }
        let mut bounds = scan_record_bounds(bytes, 0, delimiter, opts.quote);
        if limited && bounds.last().is_some_and(|&(_, end)| {
            !matches!(bytes.get(end as usize..), Some([b'\n', ..] | [b'\r', b'\n', ..]))
        }) {
            bounds.pop();
        }
        let preamble = classify_standard_leading_comments(
            bytes, &bounds, delimiter, opts.quote, opts.has_header,
        );
        let mut lines = bounds[preamble..].iter()
            .map(|&(start, end)| &bytes[start as usize..end as usize])
            // A row with just separators can still represent several empty cells.
            .filter(|line| !line.trim_ascii().is_empty() || line.contains(&delimiter))
            .take(20);
        let Some(first) = lines.next() else {
            return false;
        };
        let width = |line: &[u8]| match opts.quote {
            Some(quote) => strict_record_width(line, delimiter, quote, true).unwrap_or(0),
            None => count_fields(line, delimiter, None),
        };
        let first_width = width(first);
        if first_width < 2 {
            return false;
        }
        if let Some(second) = lines.next() {
            std::iter::once(second).chain(lines).all(|line| {
                let other = width(line);
                // Preserve ragged tables when the expected separator still occurs in each row.
                other == first_width || (delimiter == opts.delimiter && other > 1)
            })
        } else {
            // A quoted first field exposes its closing boundary even in a one-record file.
            (opts.quote.is_some() && first.first().copied() == opts.quote)
                || (stdin && delimiter == b',' && !csv_has_unquoted_tab(bytes_to_str(first), opts.quote))
        }
    });
    let first = candidates.next()?;
    match candidates.next() {
        None => Some(first),
        Some(second) => [first, second].into_iter().chain(candidates).find(|&d| d == opts.delimiter),
    }
}

fn csv_has_unquoted_tab(record: &str, quote: Option<u8>) -> bool {
    if !record.contains('\t') {
        return false;
    }
    let mut fields = RecordFields { remaining: Some(record), delimiter: b',', quote };
    while let Some(rest) = fields.remaining {
        let quoted = quote.is_some() && rest.as_bytes().first().copied() == quote;
        if let Some(field) = fields.next()
            && !quoted && field.contains('\t')
        {
            return true;
        }
    }
    false
}

/// Returns the byte offset where the `nth_0based` whitespace-separated token starts in `line`.
fn nth_whitespace_token_start(line: &str, nth_0based: usize) -> Option<usize> {
    let bytes = line.as_bytes();
    let mut i = 0usize;
    let mut seen = 0usize;
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        if seen == nth_0based {
            return Some(i);
        }
        seen += 1;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
            i += 1;
        }
    }
    None
}

/// Detects whether a whitespace-aligned table appears to have multi-word interior columns (such as
/// `ps -o pid,lstart,comm` where `STARTED` is `Fri Nov 27 08:11:10 2026`), which would cause
/// `split_whitespace_max_cols` to assign tokens into the wrong columns (F06).
fn has_ambiguous_interior_multiword_cols(
    hdr_line: &str,
    headers: &[String],
    data_sample: &[&str],
) -> bool {
    let ncols = headers.len();
    if ncols < 2 {
        return false;
    }
    let Some(last_hdr_col) = nth_whitespace_token_start(hdr_line, ncols - 1) else {
        return false;
    };
    for &row in data_sample {
        let Some(last_tok_start) = nth_whitespace_token_start(row, ncols - 1) else {
            continue;
        };
        // If the N-th token starts well to the left of the final header column AND either:
        // (a) any multi-space gap in the remainder aligns its following token near/at `last_hdr_col`
        //     (handles date padding like `Dec  6` before the real column gap), or
        // (b) any whitespace-delimited token in the remainder starts right at `last_hdr_col`
        //     (handles single-space separation like `... 2026 /sbin/launchd` in `ps -o pid,lstart,comm`),
        // then an interior column almost certainly contained embedded spaces and overflowed.
        if last_tok_start + 2 < last_hdr_col {
            let tail = &row[last_tok_start..];
            let mut scan = 0usize;
            while let Some(ws_off) = tail[scan..].find(|c: char| c.is_ascii_whitespace()) {
                let ws_rel = scan + ws_off;
                let Some(after_off) = tail[ws_rel..].find(|c: char| !c.is_ascii_whitespace())
                else {
                    break;
                };
                let after_rel = ws_rel + after_off;
                let gap_len = after_rel - ws_rel;
                let tok_col = last_tok_start + after_rel;
                if (gap_len >= 2 && tok_col + 2 >= last_hdr_col)
                    || tok_col.abs_diff(last_hdr_col) <= 1
                {
                    return true;
                }
                scan = after_rel;
            }
        }
    }
    false
}

/// Attempts to parse tab-free Unix command output from `stdin`:
/// 1. `ls -l` / `ls -la` / `ls -lh` listings (synthesizing clean headers).
/// 2. Whitespace-aligned tables like `ps`, `ps aux`, `ps -ef`, `df -h`, `squeue`, `kubectl`, etc.
fn try_parse_stdin_command_output(text: &str, opts: LoadOptions, delimited: bool) -> Option<DataTable> {
    let text = text.strip_prefix('\u{feff}').unwrap_or(text);
    let sample: Vec<&str> = text
        .lines()
        .filter(|l| !l.trim().is_empty())
        .take(20)
        .collect();
    if sample.is_empty() || sample.iter().any(|l| l.contains('\t')) {
        return None;
    }

    // 1. Detect `ls -l` output (optional `total N` preamble + POSIX permission mode tokens).
    let ls_sample: Vec<&str> = sample
        .iter()
        .copied()
        .filter(|l| !is_ls_total_line(l))
        .collect();
    if !ls_sample.is_empty()
        && ls_sample
            .iter()
            .filter(|l| {
                l.split_whitespace()
                    .next()
                    .is_some_and(is_ls_long_mode)
            })
            .count()
            * 2
            >= ls_sample.len()
    {
        let mut rows = Vec::new();
        for line in text.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || is_ls_total_line(trimmed) {
                continue;
            }
            if let Some(parsed) = parse_ls_long_line(line) {
                rows.push(parsed);
            }
        }
        if !rows.is_empty() {
            let headers = if opts.has_header {
                Some(vec![
                    "PERMS".to_string(),
                    "LINKS".to_string(),
                    "USER".to_string(),
                    "GROUP".to_string(),
                    "SIZE".to_string(),
                    "MODIFIED".to_string(),
                    "NAME".to_string(),
                ])
            } else {
                None
            };
            return Some(DataTable::from_owned(headers, rows, b'\t', opts.quote));
        }
    }

    // Preserve the dedicated ls parser, then prefer structurally delimited tables.
    if delimited {
        return None;
    }

    // 2. General whitespace-aligned command output (`ps`, `ps aux`, `df -h`, `squeue`, `kubectl`, ...).
    let first_toks: Vec<&str> = sample[0].split_whitespace().collect();
    if first_toks.len() < 2 {
        return None;
    }
    let multi_col_rows = sample
        .iter()
        .skip(1)
        .filter(|l| l.split_whitespace().count() >= 2)
        .count();
    if sample.len() > 1 && multi_col_rows == 0 {
        return None;
    }

    let mut non_empty = text.lines().filter(|l| !l.trim().is_empty());
    if opts.has_header {
        let hdr_line = non_empty.next()?;
        let mut headers: Vec<String> = hdr_line.split_whitespace().map(String::from).collect();
        // Common `df -h` header ends with two-word `"Mounted on"`.
        if headers.len() >= 2
            && headers[headers.len() - 2] == "Mounted"
            && headers[headers.len() - 1] == "on"
        {
            headers.pop();
            if let Some(last) = headers.last_mut() {
                *last = "Mounted on".to_string();
            }
        }
        let ncols = headers.len();
        let data_sample: Vec<&str> = sample.iter().skip(1).copied().collect();
        if has_ambiguous_interior_multiword_cols(hdr_line, &headers, &data_sample) {
            return None;
        }
        let rows: Vec<Vec<String>> = non_empty
            .map(|l| split_whitespace_max_cols(l, ncols))
            .collect();
        Some(DataTable::from_owned(
            Some(headers),
            rows,
            b'\t',
            opts.quote,
        ))
    } else {
        let rows: Vec<Vec<String>> = non_empty
            .map(|l| l.split_whitespace().map(String::from).collect())
            .collect();
        Some(DataTable::from_owned(None, rows, b'\t', opts.quote))
    }
}

/// Detects the default delimiter from a file path (`,` for `.csv` with optional compression extension, `\t` otherwise).
pub fn detect_delimiter(path: &Path) -> u8 {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let base = strip_compression_ext(&name);
    if base.ends_with(".csv") {
        b','
    } else {
        b'\t'
    }
}

/// Picks a delimiter for an ordinary text input, using its suffix when the sample is inconclusive.
pub fn detect_file_delimiter(path: &Path, opts: LoadOptions) -> u8 {
    if detect_bio_format(path) != BioFormat::Standard {
        return opts.delimiter;
    }
    probe_tabular_file(path).ok()
        .and_then(|prefix| sniff_delimiter(&prefix, opts, false))
        .unwrap_or(opts.delimiter)
}

/// Short display name shared by the input notice and write status.
pub fn delimiter_label(delimiter: u8) -> String {
    match delimiter {
        b'\t' => "Tab".into(),
        b',' => "comma".into(),
        b';' => "semicolon".into(),
        b'|' => "pipe".into(),
        b' ' => "space".into(),
        other => format!("{:?}", char::from(other)),
    }
}

/// Detects [`BioFormat`] (`.gff`/`.gff3`/`.gtf`, `.vcf`, `.bed`, `.narrowPeak`, `.broadPeak`,
/// `.bedGraph`, with optional compression extension) from `path`.
pub fn detect_bio_format(path: &Path) -> BioFormat {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let base = strip_compression_ext(&name);
    if base.ends_with(".gff") || base.ends_with(".gff3") || base.ends_with(".gtf") {
        BioFormat::Gff
    } else if base.ends_with(".vcf") {
        BioFormat::Vcf
    } else if base.ends_with(".sam") {
        BioFormat::Sam
    } else if base.ends_with(".bed") {
        BioFormat::Bed
    } else if base.ends_with(".narrowpeak") {
        BioFormat::NarrowPeak
    } else if base.ends_with(".broadpeak") {
        BioFormat::BroadPeak
    } else if base.ends_with(".bedgraph") {
        BioFormat::BedGraph
    } else {
        BioFormat::Standard
    }
}

/// Detects [`BioFormat`] from decompressed content bytes (skipping an optional UTF-8 BOM).
pub fn detect_bio_format_from_bytes(buf: &[u8]) -> BioFormat {
    let rest = buf.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(buf);
    if rest.starts_with(b"##fileformat=VCF") {
        return BioFormat::Vcf;
    }
    if rest.starts_with(b"##gff-version") {
        return BioFormat::Gff;
    }
    if crate::sam::has_header(rest) {
        return BioFormat::Sam;
    }
    // Scan up to 256 leading blank / `#` comment / strict UCSC BED directive lines so multi-line
    // `browser` + `track type=bedGraph|narrowPeak|broadPeak` headers are classified accurately
    // without hijacking ordinary TSVs whose header starts with `track\t` or `browser\t`.
    let mut saw_bed_directive = false;
    let mut refined: Option<BioFormat> = None;
    let mut pos = 0usize;
    let mut lines_seen = 0usize;
    while pos < rest.len() && lines_seen < 256 {
        let nl = memchr::memchr(b'\n', &rest[pos..]).map_or(rest.len(), |r| pos + r);
        let raw_line = &rest[pos..nl];
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        pos = if nl < rest.len() { nl + 1 } else { rest.len() };
        lines_seen += 1;

        let trimmed = trim_leading_ascii_ws(line);
        if trimmed.is_empty() || trimmed.starts_with(b"#") {
            continue;
        }
        if is_strict_bed_directive_line(line) {
            saw_bed_directive = true;
            if let Some(sub) = bed_subtype_from_track_line(line) {
                refined = Some(sub);
            }
            continue;
        }
        break;
    }
    if saw_bed_directive {
        refined.unwrap_or(BioFormat::Bed)
    } else {
        BioFormat::Standard
    }
}

/// Returns the standard 9 column names for GFF/GFF3/GTF files.
pub fn gff_headers() -> &'static [&'static str; 9] {
    &GFF_HEADERS
}

fn bytes_to_str(bytes: &[u8]) -> &str {
    // Arena was validated as UTF-8 on load; ASCII delimiter/quote splits preserve UTF-8 boundaries.
    std::str::from_utf8(bytes).expect("arena slice must be valid UTF-8")
}

fn scan_record_bounds(
    buf: &[u8],
    start_offset: usize,
    delimiter: u8,
    quote: Option<u8>,
) -> Vec<(u64, u64)> {
    let mut bounds = Vec::new();
    if start_offset >= buf.len() {
        return bounds;
    }

    let Some(q) = quote else {
        let mut line_start = start_offset;
        for rel_nl in memchr::memchr_iter(b'\n', &buf[start_offset..]) {
            let nl = start_offset + rel_nl;
            let end = trim_trailing_cr(buf, line_start, nl);
            bounds.push((line_start as u64, end as u64));
            line_start = nl + 1;
        }
        if line_start < buf.len() {
            let end = trim_trailing_cr(buf, line_start, buf.len());
            bounds.push((line_start as u64, end as u64));
        }
        return bounds;
    };

    let mut line_start = start_offset;
    let mut preamble = true;
    while line_start < buf.len() {
        let rest = &buf[line_start..];
        // A leading ## metadata line can contain unpaired literal quotes. After
        // the first ordinary record, ## is just a possible first-field value.
        let quote = (!(preamble && rest.starts_with(b"##"))).then_some(q);
        let newline = find_data_record_newline(rest, delimiter, quote, false, false);
        let line_end = newline.map_or(buf.len(), |offset| line_start + offset);
        let end = trim_trailing_cr(buf, line_start, line_end);
        if preamble && !rest.starts_with(b"#") && !buf[line_start..end].trim_ascii().is_empty() {
            preamble = false;
        }
        bounds.push((line_start as u64, end as u64));
        line_start = line_end + 1;
    }

    bounds
}

/// Parses one explicit editor/clipboard record, with no '#' comment detection.
/// Returns the field-data length, bytes consumed (including CR, LF or CRLF), and width.
pub(crate) fn strict_data_record(bytes: &[u8], delimiter: u8) -> Option<(usize, usize, usize)> {
    let end = find_data_record_newline(bytes, delimiter, Some(b'"'), false, true).unwrap_or(bytes.len());
    let width = strict_record_width(&bytes[..end], delimiter, b'"', false)?;
    let consumed = if bytes[end..].starts_with(b"\r\n") { end + 2 } else { (end + 1).min(bytes.len()) };
    Some((end, consumed, width))
}

fn find_data_record_newline(
    bytes: &[u8], delimiter: u8, quote: Option<u8>, mut in_quotes: bool, split_cr: bool,
) -> Option<usize> {
    let Some(quote) = quote else {
        return memchr::memchr(b'\n', bytes);
    };
    let mut pos = 0;
    while pos < bytes.len() {
        if in_quotes {
            let end = pos + memchr::memchr(quote, &bytes[pos..])?;
            in_quotes = bytes.get(end + 1) == Some(&quote);
            pos = end + if in_quotes { 2 } else { 1 };
        } else {
            let idx = pos + if split_cr {
                memchr::memchr3(quote, b'\n', b'\r', &bytes[pos..])?
            } else {
                memchr::memchr2(quote, b'\n', &bytes[pos..])?
            };
            if bytes[idx] != quote {
                return Some(idx);
            }
            in_quotes = idx == 0 || bytes[idx - 1] == delimiter;
            pos = idx + 1;
        }
    }
    None
}

// Unlike the normal reader, reject an incomplete quoted field instead of consuming the
// remainder of the edited file as one cell. Literal quotes inside unquoted fields are valid.
fn strict_record_width(mut bytes: &[u8], delimiter: u8, quote: u8, allow_padding: bool) -> Option<usize> {
    let mut width = 1;
    loop {
        let end = if bytes.first() == Some(&quote) {
            let mut cursor = 1;
            loop {
                let close = cursor + memchr::memchr(quote, &bytes[cursor..])?;
                cursor = close + 1;
                if bytes.get(cursor) != Some(&quote) {
                    break if allow_padding {
                        cursor + bytes[cursor..].iter().take_while(|&&byte| byte == b' ').count()
                    } else {
                        cursor
                    };
                }
                cursor += 1;
            }
        } else {
            memchr::memchr(delimiter, bytes).unwrap_or(bytes.len())
        };
        if end == bytes.len() {
            return Some(width);
        }
        if bytes[end] != delimiter {
            return None;
        }
        bytes = &bytes[end + 1..];
        width += 1;
    }
}

pub(crate) fn first_record_end(bytes: &[u8], delimiter: u8, quote: Option<u8>) -> usize {
    let end = find_data_record_newline(bytes, delimiter, quote, false, false).unwrap_or(bytes.len());
    trim_trailing_cr(bytes, 0, end)
}

/// Reads a complete logical record, stripping the BOM and skipping blank records and, optionally,
/// leading VCF metadata. Continuation lines inside a quoted field retain their original line ending.
pub(crate) fn read_tabular_record(
    reader: &mut impl std::io::BufRead,
    delimiter: u8,
    quote: Option<u8>,
    skip_double_hash: bool,
    first_line: &mut bool,
    line: &mut String,
    record: &mut String,
) -> std::io::Result<bool> {
    record.clear();
    loop {
        line.clear();
        if reader.read_line(line)? == 0 {
            return Ok(!record.is_empty());
        }
        let text = if std::mem::take(first_line) {
            line.strip_prefix('\u{feff}').unwrap_or(line)
        } else {
            line.as_str()
        };
        if record.is_empty()
            && (text.trim().is_empty()
                || (skip_double_hash && text.trim_start().starts_with("##")))
        {
            continue;
        }
        if !text.ends_with('\n') {
            record.push_str(text.strip_suffix('\r').unwrap_or(text));
            return Ok(true);
        }
        if let Some(newline) = find_data_record_newline(
            text.as_bytes(), delimiter, quote, !record.is_empty(), false,
        ) {
            let end = trim_trailing_cr(text.as_bytes(), 0, newline);
            record.push_str(&text[..end]);
            return Ok(true);
        }
        record.push_str(text);
    }
}

#[inline]
fn trim_trailing_cr(buf: &[u8], line_start: usize, line_end: usize) -> usize {
    if line_end > line_start && buf[line_end - 1] == b'\r' {
        line_end - 1
    } else {
        line_end
    }
}

fn count_fields(line: &[u8], delimiter: u8, quote: Option<u8>) -> usize {
    let Some(q) = quote else {
        return memchr::memchr_iter(delimiter, line).count() + 1;
    };
    if memchr::memchr(q, line).is_none() {
        return memchr::memchr_iter(delimiter, line).count() + 1;
    }
    // Zero-allocation RFC-4180 quote-aware field counter.
    let mut count = 0usize;
    let mut i = 0usize;
    let n = line.len();
    loop {
        count += 1;
        if i < n && line[i] == q {
            i += 1;
            let mut closed = false;
            while let Some(rel) = memchr::memchr(q, &line[i..]) {
                let q_pos = i + rel;
                if q_pos + 1 < n && line[q_pos + 1] == q {
                    i = q_pos + 2;
                } else {
                    i = q_pos + 1;
                    closed = true;
                    break;
                }
            }
            if !closed {
                break;
            }
            if i < n && line[i] == delimiter {
                i += 1;
            } else if let Some(d_rel) = memchr::memchr(delimiter, &line[i..]) {
                i += d_rel + 1;
            } else {
                break;
            }
        } else if let Some(d_rel) = memchr::memchr(delimiter, &line[i..]) {
            i += d_rel + 1;
        } else {
            break;
        }
    }
    count
}

#[inline]
fn extract_unquoted_cell_str(line: &str, delimiter: u8, phys_col: usize) -> &str {
    let bytes = line.as_bytes();
    let mut col = 0usize;
    let mut pos = 0usize;
    for d in memchr::memchr_iter(delimiter, bytes) {
        if col == phys_col {
            return &line[pos..d];
        }
        col += 1;
        pos = d + 1;
    }
    if col == phys_col {
        &line[pos..]
    } else {
        ""
    }
}

fn split_record_str_into<'a>(
    line: &'a str,
    delimiter: u8,
    quote: Option<u8>,
    limit: usize,
    out: &mut Vec<Cow<'a, str>>,
) {
    let bytes = line.as_bytes();
    if let Some(q) = quote
        && (limit != usize::MAX || memchr::memchr(q, bytes).is_some())
    {
        out.extend(record_fields(line, delimiter, Some(q)).take(limit));
        return;
    }

    let mut start = 0usize;
    for d in memchr::memchr_iter(delimiter, bytes).take(limit) {
        out.push(Cow::Borrowed(&line[start..d]));
        start = d + 1;
    }
    if out.len() < limit {
        out.push(Cow::Borrowed(&line[start..]));
    }
}

fn finish_quoted_field_str<'a>(buf: Option<String>, tail: &'a str) -> Cow<'a, str> {
    if let Some(mut out) = buf {
        out.push_str(tail);
        Cow::Owned(out)
    } else {
        Cow::Borrowed(tail)
    }
}

/// Decodes fields on demand so a projected column can stop at its own position.
pub(crate) fn record_fields(
    line: &str,
    delimiter: u8,
    quote: Option<u8>,
) -> impl Iterator<Item = Cow<'_, str>> {
    RecordFields { remaining: Some(line), delimiter, quote }
}

struct RecordFields<'a> {
    remaining: Option<&'a str>,
    delimiter: u8,
    quote: Option<u8>,
}

impl<'a> RecordFields<'a> {
    // Skipping a field uses the same boundaries and omits decoding its escaped quotes.
    // A skipped field still returns Some so nth can distinguish it from the end of the record.
    fn read_field<const DECODE: bool>(&mut self) -> Option<Cow<'a, str>> {
        let field = self.remaining.take()?;
        let bytes = field.as_bytes();
        if let Some(quote) = self.quote.filter(|&q| bytes.first() == Some(&q)) {
            let mut pos = 1;
            let mut segment_start = 1;
            let mut decoded: Option<String> = None;
            while let Some(rel) = memchr::memchr(quote, &bytes[pos..]) {
                let close = pos + rel;
                if bytes.get(close + 1) == Some(&quote) {
                    pos = close + 2;
                    if DECODE {
                        let text = decoded.get_or_insert_with(String::new);
                        text.push_str(&field[segment_start..close]);
                        text.push(quote as char);
                        segment_start = pos;
                    }
                    continue;
                }
                let suffix = close + 1;
                let end = if bytes.get(suffix) == Some(&self.delimiter) {
                    suffix
                } else {
                    memchr::memchr(self.delimiter, &bytes[suffix..])
                        .map_or(bytes.len(), |rel| suffix + rel)
                };
                self.remaining = field.get(end + 1..);
                return Some(if !DECODE {
                    Cow::Borrowed("")
                } else if bytes[suffix..end].iter().any(|b| !b.is_ascii_whitespace()) {
                    Cow::Borrowed(&field[..end])
                } else {
                    finish_quoted_field_str(decoded, &field[segment_start..close])
                });
            }
            Some(if DECODE {
                finish_quoted_field_str(decoded, &field[segment_start..])
            } else {
                Cow::Borrowed("")
            })
        } else if let Some(end) = memchr::memchr(self.delimiter, bytes) {
            self.remaining = Some(&field[end + 1..]);
            Some(Cow::Borrowed(&field[..end]))
        } else {
            Some(Cow::Borrowed(field))
        }
    }
}

impl<'a> Iterator for RecordFields<'a> {
    type Item = Cow<'a, str>;

    fn next(&mut self) -> Option<Self::Item> {
        self.read_field::<true>()
    }

    fn nth(&mut self, n: usize) -> Option<Self::Item> {
        for _ in 0..n {
            self.read_field::<false>()?;
        }
        self.next()
    }
}

fn split_record(line: &[u8], delimiter: u8, quote: Option<u8>) -> Vec<Cow<'_, str>> {
    let s = bytes_to_str(line);
    let mut out = Vec::new();
    split_record_str_into(s, delimiter, quote, usize::MAX, &mut out);
    out
}

/// Returns `true` when at least half of up to 200 sampled non-NA values in `phys_col`
/// (across `row_indices`) parse as finite `f64` numbers (and at least one finite value exists).
pub fn is_col_mostly_numeric(table: &DataTable, row_indices: &[u32], phys_col: usize) -> bool {
    let bio_format = table.bio_format();
    let mut finite = 0usize;
    let mut non_finite = 0usize;
    for &r in row_indices {
        let cell = table.cell(r as usize, phys_col);
        let trimmed = cell.trim();
        if is_na_str_for_format(trimmed, bio_format) {
            continue;
        }
        if trimmed.parse::<f64>().is_ok_and(f64::is_finite) {
            finite += 1;
        } else {
            non_finite += 1;
        }
        if finite + non_finite >= 200 {
            break;
        }
    }
    finite > 0 && finite >= non_finite
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn head_prefix_reads_only_two_windows_for_a_record_spanning_the_boundary() {
        let data = format!(
            "id\tnote\n1\t\"{}\na second line\"\n{}",
            "x".repeat(TABULAR_PROBE_BYTES),
            "2\tshort\n".repeat(TABULAR_PROBE_BYTES),
        );
        let mut reader = Cursor::new(data.as_bytes());
        let table = DataTable::read_head_prefix(
            &mut reader, LoadOptions::default(), Some(BioFormat::Standard), true, 1,
        ).unwrap();
        assert_eq!(reader.position(), (2 * TABULAR_PROBE_BYTES) as u64);
        assert!(table.cell(0, 1).ends_with("\na second line"));
    }
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    #[test]
    fn loads_bom_crlf_ragged_and_preserves_literals() {
        let raw = "\u{feff}chrom\tpos\tmaf\r\n1\t100\t0.1234500\r\nX\t200\r\nY\t300\t5.5e-08\textra\r\n";
        let t = DataTable::from_reader(
            raw.as_bytes(),
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        assert_eq!(
            t.headers(),
            Some(&["chrom".into(), "pos".into(), "maf".into()][..])
        );
        assert_eq!(t.num_rows(), 3);
        assert_eq!(t.num_cols(), 4);
        assert_eq!(t.cell(0, 2), "0.1234500");
        assert_eq!(t.cell(1, 2), "");
        assert_eq!(t.cell(2, 3), "extra");
    }

    #[test]
    fn projected_fields_follow_the_same_quote_rules_as_sequential_decoding() {
        let cases: &[(&str, u8, u8, &[&str])] = &[
            ("\"中文\t\"\"quote\"\"\n\"\t\"5\"-UTR\t\"NA\"  \t", b'\t', b'"',
             &["中文\t\"quote\"\n", "\"5\"-UTR", "NA", ""]),
            ("id\t\"unterminated\t\"\"quote", b'\t', b'"',
             &["id", "unterminated\t\"quote"]),
            ("'a;''b';last", b';', b'\'', &["a;'b", "last"]),
        ];
        for &(line, delimiter, quote, expected) in cases {
            let all: Vec<_> = record_fields(line, delimiter, Some(quote)).collect();
            assert_eq!(all, expected);
            for (index, &value) in expected.iter().enumerate() {
                let mut fields = record_fields(line, delimiter, Some(quote));
                assert_eq!(fields.nth(index).as_deref(), Some(value));
                assert_eq!(fields.next().as_deref(), expected.get(index + 1).copied());
            }
            assert!(record_fields(line, delimiter, Some(quote)).nth(expected.len()).is_none());
        }
    }

    #[test]
    fn handles_rfc4180_quoted_newlines_and_no_quote_mode() {
        let csv = "a,b\n\"hello\nworld\",\"say \"\"hi\"\"\"\n";
        let t = DataTable::from_reader(
            csv.as_bytes(),
            false,
            LoadOptions {
                delimiter: b',',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        assert_eq!(t.num_rows(), 1);
        assert_eq!(t.cell(0, 0), "hello\nworld");
        assert_eq!(t.cell(0, 1), "say \"hi\"");

        let raw_tsv = "a\tb\n1\t\"unbalanced\n2\tok\n";
        let t2 = DataTable::from_reader(
            raw_tsv.as_bytes(),
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: true,
                quote: None,
            },
        )
        .unwrap();
        assert_eq!(t2.num_rows(), 2);
        assert_eq!(t2.cell(0, 1), "\"unbalanced");
    }

    #[test]
    fn loads_gzip_and_caches_numeric_column_with_na() {
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(b"k\tv\n1\t5.5e-08\n2\tNA\n3\t\n").unwrap();
        let gz = enc.finish().unwrap();
        let t = DataTable::from_reader(
            &gz[..],
            true,
            LoadOptions {
                delimiter: b'\t',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        let nums = t.numeric_col(1);
        assert!((nums[0] - 5.5e-8).abs() < 1e-15);
        assert!(nums[1].is_nan() && nums[2].is_nan());
    }

    #[test]
    fn no_header_mode_keeps_first_row_as_data() {
        let t = DataTable::from_reader(
            &b"1\tfoo\n2\tbar\n"[..],
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: false,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        assert_eq!(t.headers(), None);
        assert_eq!(t.num_rows(), 2);
        assert_eq!(t.cell(0, 1), "foo");
    }

    #[test]
    fn resolves_duplicate_headers_visible_first_then_hidden() {
        let raw = "a\tscore\tb\tscore\n1\t10\t2\t20\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        // Column 3 is visible first in col_order, column 1 is hidden.
        assert_eq!(t.resolve_col_by_name("score", &[0, 3]), Some(3));
        // Neither score column is visible; falls back to leftmost hidden match (col 1).
        assert_eq!(t.resolve_col_by_name("score", &[0, 2]), Some(1));
        assert_eq!(t.resolve_col_by_name("missing", &[0, 1, 2, 3]), None);
        assert_eq!(t.col_name(1), Some("score"));
        assert_eq!(t.col_name(9), None);
    }

    #[test]
    fn samples_distinct_non_na_values_and_parses_na_variants() {
        let raw = "v\nNA\n\nNaN\nnull\nNULL\nalpha\nalpha\nbeta\ngamma\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let rows: Vec<u32> = (0..t.num_rows() as u32).collect();
        assert_eq!(t.sample_values(0, &rows, 2), vec!["alpha", "beta"]);
        assert!(is_na_str(""));
        assert!(is_na_str("NA"));
        assert!(is_na_str("NaN"));
        assert!(is_na_str("nan"));
        assert!(is_na_str("null"));
        assert!(is_na_str("NULL"));
        assert!(is_na_str("#N/A"));
        assert!(!is_na_str("0"));
        assert!(parse_f64_or_nan("null").is_nan());
        assert!((parse_f64_or_nan(" -1.25e2 ") + 125.0).abs() < 1e-12);
    }

    #[test]
    fn detects_delimiters_and_supports_owned_and_row_cells() {
        assert_eq!(detect_delimiter(Path::new("a.csv")), b',');
        assert_eq!(detect_delimiter(Path::new("a.CSV.GZ")), b',');
        assert_eq!(detect_delimiter(Path::new("a.tsv.gz")), b'\t');
        assert_eq!(detect_delimiter(Path::new("a.txt")), b'\t');

        let owned = DataTable::from_owned(
            Some(vec!["x".into(), "y".into()]),
            vec![vec!["1".into()], vec!["2".into(), "3".into(), "4".into()]],
            b'\t',
            None,
        );
        assert_eq!(owned.num_cols(), 3);
        assert_eq!(owned.row_cells(0), vec!["1", "", ""]);
        assert_eq!(owned.row_cells(1), vec!["2", "3", "4"]);
        assert_eq!(owned.delimiter(), b'\t');
        assert_eq!(owned.quote(), None);
    }

    #[test]
    fn loads_public_example_gff_and_handles_empty_input() {
        let empty = DataTable::from_reader(&b""[..], false, LoadOptions::default()).unwrap();
        assert_eq!(empty.num_rows(), 0);
        assert_eq!(empty.num_cols(), 0);
        assert_eq!(empty.headers(), None);

        let ex = DataTable::from_path(
            Path::new("examples/GRCh38.p14_genomic.gff.example.gz"),
            LoadOptions::default(),
        )
        .unwrap();
        assert!(ex.num_rows() > 1000);
        assert_eq!(ex.num_cols(), 9);
        assert_eq!(
            ex.headers().unwrap().first().map(String::as_str),
            Some("seqid")
        );
    }

    #[test]
    fn loads_gff3_gtf_and_vcf_with_auto_headers_and_comment_skipping() {
        let dir = std::env::temp_dir().join("vitab_bio_format_tests");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let gff_path = dir.join("genes.gff3");
        let gff_content = "\
##gff-version 3
# comment line
chr1\tENSEMBL\tgene\t11869\t14409\t.\t+\t.\tID=ENSG00000223972;Name=DDX11L1
###
chr1\tENSEMBL\texon\t11869\t12227\t.\t+\t.\tParent=ENST00000456328
";
        std::fs::write(&gff_path, gff_content).unwrap();
        let gff = DataTable::from_path(&gff_path, LoadOptions::default()).unwrap();
        assert_eq!(
            gff.headers(),
            Some(
                &[
                    "seqid".into(),
                    "source".into(),
                    "type".into(),
                    "start".into(),
                    "end".into(),
                    "score".into(),
                    "strand".into(),
                    "phase".into(),
                    "attributes".into()
                ][..]
            )
        );
        assert_eq!(gff.num_rows(), 2);
        assert_eq!(gff.cell(0, 0), "chr1");
        assert_eq!(gff.cell(0, 8), "ID=ENSG00000223972;Name=DDX11L1");
        assert_eq!(gff.cell(1, 2), "exon");

        let gtf_gz_path = dir.join("ann.gtf.gz");
        let gtf_content = "#!genome-build GRCh38\nchr17\tHAVANA\texon\t7668421\t7669690\t.\t-\t.\tgene_id \"TP53\";\n";
        let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
        enc.write_all(gtf_content.as_bytes()).unwrap();
        std::fs::write(&gtf_gz_path, enc.finish().unwrap()).unwrap();
        let gtf = DataTable::from_path(&gtf_gz_path, LoadOptions::default()).unwrap();
        assert_eq!(gtf.headers().unwrap()[8], "attributes");
        assert_eq!(gtf.num_rows(), 1);
        assert_eq!(gtf.cell(0, 8), "gene_id \"TP53\";");

        let vcf_path = dir.join("calls.vcf");
        let vcf_content = "\
##fileformat=VCFv4.2
##INFO=<ID=DP,Number=1,Type=Integer,Description=\"Depth\">
#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO
chr1\t100\trs1\tA\tG\t99\tPASS\tDP=42
chr17\t7675088\t.\tC\tT\t80\tPASS\tDP=120
";
        std::fs::write(&vcf_path, vcf_content).unwrap();
        let vcf = DataTable::from_path(&vcf_path, LoadOptions::default()).unwrap();
        assert_eq!(
            vcf.headers(),
            Some(
                &[
                    "CHROM".into(),
                    "POS".into(),
                    "ID".into(),
                    "REF".into(),
                    "ALT".into(),
                    "QUAL".into(),
                    "FILTER".into(),
                    "INFO".into()
                ][..]
            )
        );
        assert_eq!(vcf.num_rows(), 2);
        assert_eq!(vcf.cell(0, 0), "chr1");
        assert_eq!(vcf.cell(1, 6), "PASS");
        assert_eq!(vcf.cell(1, 7), "DP=120");

        let vcf_gz_path = dir.join("calls.vcf.gz");
        let mut enc_v = GzEncoder::new(Vec::new(), Compression::fast());
        enc_v.write_all(vcf_content.as_bytes()).unwrap();
        std::fs::write(&vcf_gz_path, enc_v.finish().unwrap()).unwrap();
        let vcf_gz = DataTable::from_path(&vcf_gz_path, LoadOptions::default()).unwrap();
        assert_eq!(vcf_gz.headers().unwrap()[0], "CHROM");
        assert_eq!(vcf_gz.num_rows(), 2);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn append_column_works_for_headered_and_headerless_tables() {
        let mut t = DataTable::from_reader(
            b"a\tb\n1\tx\n2\ty\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let c2 = t.append_column("extra".into(), vec!["10.5".into(), "20.5".into()]);
        assert_eq!(c2, 2);
        assert_eq!(t.num_cols(), 3);
        assert_eq!(t.col_name(2), Some("extra"));
        assert_eq!(t.cell(0, 2), "10.5");
        assert_eq!(t.cell(1, 2), "20.5");
        assert_eq!(t.row_cells(0), vec!["1", "x", "10.5"]);
        let nums = t.numeric_col(2);
        assert!((nums[0] - 10.5).abs() < 1e-12);
        assert!((nums[1] - 20.5).abs() < 1e-12);

        // Headerless table preserves headers() == None while exposing col_name() for extra cols
        let mut nh = DataTable::from_reader(
            b"1\tx\n2\ty\n".as_slice(),
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: false,
                quote: None,
            },
        )
        .unwrap();
        let idx = nh.append_column("k".into(), vec!["v1".into(), "v2".into()]);
        assert_eq!(idx, 2);
        assert_eq!(nh.headers(), None);
        assert_eq!(nh.col_name(0), None);
        assert_eq!(nh.col_name(1), None);
        assert_eq!(nh.col_name(2), Some("k"));
        assert_eq!(nh.resolve_col_by_name("k", &[0, 1, 2]), Some(2));
        assert_eq!(nh.cell(1, 2), "v2");
    }

    #[test]
    fn append_column_resizes_evicts_numeric_cache_and_truncates_cleanly() {
        let mut t = DataTable::from_reader(
            b"a\tb\n1\tx\n2\ty\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        // Short vec is padded to num_rows; long vec is truncated to num_rows
        let c2 = t.append_column("short".into(), vec!["42".into()]);
        assert_eq!(t.cell(0, c2), "42");
        assert_eq!(t.cell(1, c2), "");
        let nums = t.numeric_col(c2);
        assert!((nums[0] - 42.0).abs() < 1e-12);
        assert!(nums[1].is_nan());

        // Truncate back to 0 extra columns and re-append a different numeric column at same index
        t.truncate_extra_columns(0, Some(Some(vec!["a".into(), "b".into()])));
        assert_eq!(t.num_cols(), 2);
        assert_eq!(t.extra_col_count(), 0);
        let c2_new = t.append_column(
            "fresh".into(),
            vec!["99".into(), "100".into(), "overflow".into()],
        );
        assert_eq!(c2_new, 2);
        let nums2 = t.numeric_col(c2_new);
        assert_eq!(nums2.len(), 2);
        assert!((nums2[0] - 99.0).abs() < 1e-12);
        assert!((nums2[1] - 100.0).abs() < 1e-12);
    }

    #[test]
    fn gff3_fasta_directive_stops_annotation_parsing_without_affecting_standard_tsv() {
        let gff3 = concat!(
            "##gff-version 3\n",
            "##sequence-region chr1 1 1000\n",
            "chr1\tENSEMBL\tgene\t10\t200\t.\t+\t.\tID=g1\n",
            "##FASTA\r\n",
            ">chr1\n",
            "ACGTACGTACGT\n",
            "TTTTTTTTAAAA\n",
        );
        let gff = DataTable::from_reader_with_format(
            gff3.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::Gff,
        )
        .unwrap();
        assert_eq!(gff.bio_format(), BioFormat::Gff);
        assert_eq!(gff.num_rows(), 1);
        assert_eq!(gff.cell(0, 0), "chr1");
        assert_eq!(gff.cell(0, 8), "ID=g1");

        // --no-header disables GFF comment/FASTA stopping
        let gff_nh = DataTable::from_reader_with_format(
            gff3.as_bytes(),
            false,
            LoadOptions {
                has_header: false,
                ..LoadOptions::default()
            },
            BioFormat::Gff,
        )
        .unwrap();
        assert_eq!(gff_nh.num_rows(), 7);

        // Standard TSV containing literal "##FASTA" is completely unaffected
        let tsv = "col1\tcol2\n##FASTA\tkeep\n>chr1\talso_keep\n";
        let std_t = DataTable::from_reader(tsv.as_bytes(), false, LoadOptions::default()).unwrap();
        assert_eq!(std_t.bio_format(), BioFormat::Standard);
        assert_eq!(std_t.num_rows(), 2);
        assert_eq!(std_t.cell(0, 0), "##FASTA");
        assert_eq!(std_t.cell(1, 0), ">chr1");
    }

    #[test]
    fn from_reader_auto_detects_gzipped_vcf_and_gff3_without_misclassifying_tsv() {
        let vcf_raw = concat!(
            "\u{feff}##fileformat=VCFv4.2\n",
            "##INFO=<ID=DP,Number=1,Type=Integer>\n",
            "#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n",
            "chr1\t42\t.\tA\tG\t99\tPASS\tDP=50\n",
            "chr1\t100\trs1\tC\tT\t80\tPASS\tDP=120\n",
        );
        let mut enc_v = GzEncoder::new(Vec::new(), Compression::fast());
        enc_v.write_all(vcf_raw.as_bytes()).unwrap();
        let vcf_gz = enc_v.finish().unwrap();

        let vcf = DataTable::from_reader_auto(&vcf_gz[..], true, LoadOptions::default()).unwrap();
        assert_eq!(vcf.bio_format(), BioFormat::Vcf);
        assert_eq!(vcf.headers().unwrap()[0], "CHROM");
        assert_eq!(vcf.headers().unwrap()[1], "POS");
        assert_eq!(vcf.num_rows(), 2);
        assert_eq!(vcf.cell(1, 1), "100");

        let gff_raw = concat!(
            "##gff-version 3\n",
            "chr2\tHAVANA\texon\t500\t600\t.\t-\t0\tID=e1\n",
            "##FASTA\n",
            ">chr2\n",
            "GGGCCC\n",
        );
        let mut enc_g = GzEncoder::new(Vec::new(), Compression::fast());
        enc_g.write_all(gff_raw.as_bytes()).unwrap();
        let gff_gz = enc_g.finish().unwrap();

        let gff = DataTable::from_reader_auto(&gff_gz[..], true, LoadOptions::default()).unwrap();
        assert_eq!(gff.bio_format(), BioFormat::Gff);
        assert_eq!(gff.headers().unwrap(), &gff_headers()[..]);
        assert_eq!(gff.num_rows(), 1);
        assert_eq!(gff.cell(0, 0), "chr2");

        // Ordinary TSV stays Standard
        let tsv_raw = "gene\tmaf\nTP53\t0.1\n";
        let tsv = DataTable::from_reader_auto(tsv_raw.as_bytes(), false, LoadOptions::default())
            .unwrap();
        assert_eq!(tsv.bio_format(), BioFormat::Standard);
        assert_eq!(tsv.num_rows(), 1);
    }

    #[test]
    fn from_stdin_auto_parses_ps_aux_ls_l_df_h_and_csv() {
        // 1. `ps aux` preserves spaces & arguments in COMMAND column
        let ps = "\
USER               PID  %CPU %MEM      VSZ    RSS   TT  STAT STARTED      TIME COMMAND
alice            12345   2.5  0.8 41000000 120000 s001  S    10:00AM   0:05.12 python3 run.py --arg foo bar
root                 1   0.0  0.1  4000000  15000 ??    Ss   Sat09AM   1:23.45 /sbin/launchd
";
        let t_ps = DataTable::from_stdin_auto(ps.as_bytes(), false, LoadOptions::default(), false)
            .unwrap();
        assert_eq!(t_ps.num_cols(), 11);
        assert_eq!(t_ps.num_rows(), 2);
        assert_eq!(t_ps.col_name(10), Some("COMMAND"));
        assert_eq!(t_ps.cell(0, 0), "alice");
        assert_eq!(t_ps.cell(0, 10), "python3 run.py --arg foo bar");

        // 2. `ls -l` skips `total N`, synthesizes 7 headers, preserves spaces & symlinks in NAME
        let ls = "\
total 6488
drwxr-xr-x@  5 alice   staff      160 Dec  5 20:40 My Docs Folder
-rw-r--r--@  1 alice   staff    32011 Dec  6 13:04 Cargo.lock
lrwxr-xr-x   1 alice   staff       12 2026-12-06 13:05 link -> target file
";
        let t_ls = DataTable::from_stdin_auto(ls.as_bytes(), false, LoadOptions::default(), false)
            .unwrap();
        assert_eq!(
            t_ls.headers().unwrap(),
            &["PERMS", "LINKS", "USER", "GROUP", "SIZE", "MODIFIED", "NAME"]
        );
        assert_eq!(t_ls.num_rows(), 3);
        assert_eq!(t_ls.cell(0, 0), "drwxr-xr-x@");
        assert_eq!(t_ls.cell(0, 5), "Dec 5 20:40");
        assert_eq!(t_ls.cell(0, 6), "My Docs Folder");
        assert_eq!(t_ls.cell(2, 5), "2026-12-06 13:05");
        assert_eq!(t_ls.cell(2, 6), "link -> target file");

        // 3. `df -h` merges `Mounted on` header and preserves mount paths with spaces
        let df = "\
Filesystem     Size  Used Avail Capacity  Mounted on
/dev/disk3s1  460Gi  13Gi  66Gi      17%  /System/Volumes/My Data
";
        let t_df = DataTable::from_stdin_auto(df.as_bytes(), false, LoadOptions::default(), false)
            .unwrap();
        assert_eq!(t_df.col_name(5), Some("Mounted on"));
        assert_eq!(t_df.cell(0, 5), "/System/Volumes/My Data");

        // 4. Unflagged CSV on stdin auto-detects comma delimiter
        let csv = "gene,maf\nTP53,0.01\nEGFR,0.20\n";
        let t_csv =
            DataTable::from_stdin_auto(csv.as_bytes(), false, LoadOptions::default(), false)
                .unwrap();
        assert_eq!(t_csv.num_cols(), 2);
        assert_eq!(t_csv.cell(1, 0), "EGFR");
        assert_eq!(t_csv.cell(1, 1), "0.20");

        // 5. F05: Quoted CSV with internal commas, tabs, and multiline quoted fields on stdin
        let quoted_csv = "gene,note\nTP53,\"tumor, suppressor\t(p53)\"\nEGFR,\"growth\nfactor\"\n";
        let t_qcsv = DataTable::from_stdin_auto(
            quoted_csv.as_bytes(),
            false,
            LoadOptions::default(),
            false,
        )
        .unwrap();
        assert_eq!(t_qcsv.num_cols(), 2);
        assert_eq!(t_qcsv.headers().unwrap(), &["gene", "note"]);
        assert_eq!(t_qcsv.cell(0, 1), "tumor, suppressor\t(p53)");
        assert_eq!(t_qcsv.cell(1, 1), "growth\nfactor");

        // 5b. Quoted TSV with internal tabs and commas on stdin
        let quoted_tsv = "gene\tnote\nTP53\t\"a\tb,c\"\nEGFR\t\"x\ty\"\n";
        let t_qtsv = DataTable::from_stdin_auto(
            quoted_tsv.as_bytes(),
            false,
            LoadOptions::default(),
            false,
        )
        .unwrap();
        assert_eq!(t_qtsv.num_cols(), 2);
        assert_eq!(t_qtsv.headers().unwrap(), &["gene", "note"]);
        assert_eq!(t_qtsv.cell(0, 1), "a\tb,c");
        assert_eq!(t_qtsv.cell(1, 1), "x\ty");

        // 5c. R2 (F05): UTF-8 BOM + quoted header containing comma auto-detects as 2-col CSV
        let bom_qcsv = "\u{feff}\"gene,name\",note\nTP53,\"tumor, suppressor\"\nEGFR,growth\n";
        let t_bom = DataTable::from_stdin_auto(
            bom_qcsv.as_bytes(),
            false,
            LoadOptions::default(),
            false,
        )
        .unwrap();
        assert_eq!(t_bom.num_cols(), 2);
        assert_eq!(t_bom.headers().unwrap(), &["gene,name", "note"]);
        assert_eq!(t_bom.cell(0, 1), "tumor, suppressor");
        assert_eq!(t_bom.cell(1, 1), "growth");

        // 6. F06 / R3: `ps -p 1 -o pid,lstart,comm` with multi-word interior STARTED safely falls
        // back for BOTH two-digit (`Nov 27`) and space-padded single-digit (`Dec  6`) dates.
        for date_str in ["Fri Nov 27 08:11:10 2026", "Sun Dec  6 08:11:10 2026"] {
            let lstart = format!(
                "PID STARTED                        COMM\n  1 {date_str}       /sbin/launchd\n"
            );
            let t_lstart = DataTable::from_stdin_auto(
                lstart.as_bytes(),
                false,
                LoadOptions::default(),
                false,
            )
            .unwrap();
            assert_eq!(
                t_lstart.num_cols(),
                1,
                "ambiguous interior multi-word layout (`{date_str}`) must fall back safely"
            );
        }

        // 7. A6: Single-space separation aligned right at the last header column must also fall back
        let tight_lstart =
            "PID STARTED                  COMM\n  1 Fri Nov 27 08:11:10 2026 /sbin/launchd\n";
        let t_tight = DataTable::from_stdin_auto(
            tight_lstart.as_bytes(),
            false,
            LoadOptions::default(),
            false,
        )
        .unwrap();
        assert_eq!(
            t_tight.num_cols(),
            1,
            "single-space aligned multi-word interior column must fall back safely"
        );
    }

    #[test]
    fn bed_narrowpeak_broadpeak_bedgraph_directives_headers_and_na() {
        // 1. Extension detection (including compressed variants)
        assert_eq!(detect_bio_format(Path::new("peaks.bed")), BioFormat::Bed);
        assert_eq!(detect_bio_format(Path::new("peaks.bed.gz")), BioFormat::Bed);
        assert_eq!(detect_bio_format(Path::new("peaks.narrowPeak.bgz")), BioFormat::NarrowPeak);
        assert_eq!(detect_bio_format(Path::new("peaks.broadPeak")), BioFormat::BroadPeak);
        assert_eq!(detect_bio_format(Path::new("signal.bedGraph.zst")), BioFormat::BedGraph);

        // 2. BED6 with UCSC browser/track directives, `#` comment, and `.` NA placeholder
        let bed6 = "browser position chr7:55000000-55300000\n\
                    track name=\"EGFR_exons\" description=\"demo\"\n\
                    # generated by bedtools\n\
                    chr7\t55019016\t55019365\tEGFR_exon1\t100\t+\n\
                    chr2\t29192773\t29193000\t.\t0\t.\n";
        let t6 = DataTable::from_reader_with_format(
            bed6.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::Bed,
        )
        .unwrap();
        assert_eq!(t6.bio_format(), BioFormat::Bed);
        assert_eq!(
            t6.headers().unwrap(),
            &["chrom", "chromStart", "chromEnd", "name", "score", "strand"]
        );
        assert_eq!(t6.num_rows(), 2);
        assert_eq!(t6.cell(0, 3), "EGFR_exon1");
        assert!(t6.is_na("."));

        // 3. BED3 sizes headers to 3 columns only (no phantom 12 cols!), BED13 appends col_13
        let bed3 = "chr1\t100\t200\nchr2\t300\t400\n";
        let t3 = DataTable::from_reader_with_format(
            bed3.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::Bed,
        )
        .unwrap();
        assert_eq!(t3.headers().unwrap(), &["chrom", "chromStart", "chromEnd"]);
        assert_eq!(t3.num_cols(), 3);

        let bed13 = "chr1\t10\t20\tn\t0\t+\t10\t20\t0\t1\t10\t0\textra_val\n";
        let t13 = DataTable::from_reader_with_format(
            bed13.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::Bed,
        )
        .unwrap();
        assert_eq!(t13.num_cols(), 13);
        assert_eq!(t13.col_name(11), Some("blockStarts"));
        assert_eq!(t13.col_name(12), Some("col_13"));

        // 4. Explicit `#chrom` commented header & explicit uncommented header preserved!
        let bed_hash_hdr = "#chrom\tstart\tend\tgene\nchr7\t100\t200\tEGFR\n";
        let th1 = DataTable::from_reader_with_format(
            bed_hash_hdr.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::Bed,
        )
        .unwrap();
        assert_eq!(th1.headers().unwrap(), &["chrom", "start", "end", "gene"]);
        assert_eq!(th1.num_rows(), 1);

        let bed_plain_hdr = "chrom\tstart\tend\tpval\nchr7\t100\t200\t1e-8\n";
        let th2 = DataTable::from_reader_with_format(
            bed_plain_hdr.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::Bed,
        )
        .unwrap();
        assert_eq!(th2.headers().unwrap(), &["chrom", "start", "end", "pval"]);
        assert_eq!(th2.num_rows(), 1);

        // 5. narrowPeak & stdin `track type=bedGraph` auto-detection
        let np = "chr1\t100\t250\tpk1\t500\t.\t12.5\t8.1\t6.2\t75\n";
        let tnp = DataTable::from_reader_with_format(
            np.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::NarrowPeak,
        )
        .unwrap();
        assert_eq!(
            tnp.headers().unwrap(),
            &["chrom", "chromStart", "chromEnd", "name", "score", "strand", "signalValue", "pValue", "qValue", "peak"]
        );

        let bg_stdin = "track type=bedGraph name=\"cov\"\nchr1\t0\t100\t4.5\n";
        let tbg = DataTable::from_stdin_auto(
            bg_stdin.as_bytes(),
            false,
            LoadOptions::default(),
            false,
        )
        .unwrap();
        assert_eq!(tbg.bio_format(), BioFormat::BedGraph);
        assert_eq!(tbg.headers().unwrap(), &["chrom", "chromStart", "chromEnd", "value"]);
        assert_eq!(tbg.num_rows(), 1);
    }

    #[test]
    fn r1_bed_quotes_strict_directives_subtypes_and_space_delimiter() {
        // C1-B: Unclosed or leading `"` in BED `name` must NOT swallow subsequent rows!
        let quoted_bed = "track name=\"demo\"\n\
                          chr1\t100\t200\t\"5'UTR\"_exon\t10\t+\n\
                          chr1\t300\t400\t\"unclosed_quote\t20\t-\n\
                          chr1\t500\t600\tnormal_peak\t30\t+\n";
        let tq = DataTable::from_reader_with_format(
            quoted_bed.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::Bed,
        )
        .unwrap();
        assert_eq!(tq.num_rows(), 3);
        assert_eq!(tq.cell(0, 3), "\"5'UTR\"_exon");
        assert_eq!(tq.cell(1, 3), "\"unclosed_quote");
        assert_eq!(tq.cell(2, 3), "normal_peak");

        // C2-B: Stdin TSVs whose headers start with `track\t` or `browser\t` MUST NOT be hijacked!
        let music_tsv = "track\tartist\tduration\n1\tBach\t180\n2\tMozart\t210\n";
        let t_music =
            DataTable::from_stdin_auto(music_tsv.as_bytes(), false, LoadOptions::default(), false)
                .unwrap();
        assert_eq!(t_music.bio_format(), BioFormat::Standard);
        assert_eq!(t_music.headers().unwrap(), &["track", "artist", "duration"]);
        assert_eq!(t_music.num_rows(), 2);

        let browser_tsv = "browser\tusers\tshare\nFirefox\t100\t0.2\n";
        let t_br = DataTable::from_stdin_auto(
            browser_tsv.as_bytes(),
            false,
            LoadOptions::default(),
            false,
        )
        .unwrap();
        assert_eq!(t_br.bio_format(), BioFormat::Standard);
        assert_eq!(t_br.headers().unwrap(), &["browser", "users", "share"]);

        // C2-B: BED contigs literally named `track` or `browser` must NOT be dropped!
        let contig_bed = "track\t100\t200\tfeat1\nbrowser\t300\t400\tfeat2\n";
        let t_contig = DataTable::from_reader_with_format(
            contig_bed.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::Bed,
        )
        .unwrap();
        assert_eq!(t_contig.num_rows(), 2);
        assert_eq!(t_contig.cell(0, 0), "track");
        assert_eq!(t_contig.cell(1, 0), "browser");

        // H1-B: Multi-line `browser` + quoted `track type="bedGraph"` refines BOTH stdin and `.bed`,
        // while `description="type=bedGraph"` does NOT falsely trigger BedGraph!
        let multi_bg = "browser position chr1:1-1000\n\
                        track name=\"Cov\" type=\"bedGraph\"\n\
                        chr1\t0\t100\t4.5\n";
        let t_mbg_stdin =
            DataTable::from_stdin_auto(multi_bg.as_bytes(), false, LoadOptions::default(), false)
                .unwrap();
        assert_eq!(t_mbg_stdin.bio_format(), BioFormat::BedGraph);
        assert_eq!(t_mbg_stdin.headers().unwrap(), &["chrom", "chromStart", "chromEnd", "value"]);

        let t_mbg_bed = DataTable::from_reader_with_format(
            multi_bg.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::Bed,
        )
        .unwrap();
        assert_eq!(t_mbg_bed.bio_format(), BioFormat::BedGraph);

        let fake_desc = "track name=\"peaks\" description=\"not type=bedGraph\"\n\
                         chr1\t0\t100\tpeak1\n";
        let t_fake = DataTable::from_stdin_auto(
            fake_desc.as_bytes(),
            false,
            LoadOptions::default(),
            false,
        )
        .unwrap();
        assert_eq!(t_fake.bio_format(), BioFormat::Bed);
        assert_eq!(t_fake.headers().unwrap(), &["chrom", "chromStart", "chromEnd", "name"]);

        // H3-B + M1-B: Space-delimited BED & bedGraph + whitespace-only lines & indented `#` comments!
        let spaced_bg = "   \n  # indented comment\ntrack type=bedGraph name=\"sp\"\nchr1 0 100 4.5\nchr1 100 200 7.2\n";
        let t_sp = DataTable::from_stdin_auto(
            spaced_bg.as_bytes(),
            false,
            LoadOptions::default(),
            false,
        )
        .unwrap();
        assert_eq!(t_sp.bio_format(), BioFormat::BedGraph);
        assert_eq!(t_sp.delimiter(), b' ');
        assert_eq!(t_sp.headers().unwrap(), &["chrom", "chromStart", "chromEnd", "value"]);
        assert_eq!(t_sp.num_rows(), 2);
        assert_eq!(t_sp.cell(1, 3), "7.2");

        // R2-B #1: Space-delimited BED with leading & trailing spaces must NOT eat row 0 as header
        // or invent phantom empty columns!
        let indented_bg = "track type=bedGraph name=\"cov\"\n  chr1 100 200 4.5  \n  chr2 300 400 8.2\n";
        let t_ind = DataTable::from_stdin_auto(
            indented_bg.as_bytes(),
            false,
            LoadOptions::default(),
            false,
        )
        .unwrap();
        assert_eq!(t_ind.bio_format(), BioFormat::BedGraph);
        assert_eq!(t_ind.delimiter(), b' ');
        assert_eq!(t_ind.num_cols(), 4);
        assert_eq!(t_ind.num_rows(), 2);
        assert_eq!(t_ind.headers().unwrap(), &["chrom", "chromStart", "chromEnd", "value"]);
        assert_eq!(t_ind.cell(0, 0), "chr1");
        assert_eq!(t_ind.cell(0, 3), "4.5");
        assert_eq!(t_ind.cell(1, 0), "chr2");
        assert_eq!(t_ind.cell(1, 3), "8.2");

        // R2-B #6: `bed_std_col_index` rejects leading-zero `col_013` and accepts `col_13`.
        assert_eq!(bed_std_col_index(BioFormat::Bed, "col_13"), Some(12));
        assert_eq!(bed_std_col_index(BioFormat::Bed, "col_013"), None);
    }

    #[test]
    fn leading_comments_vs_headers_captured_accurately_across_formats() {
        // 1. Standard TSV with `#gene\tlog2FC\tpadj` header stays header (NOT swallowed as comment)
        let hash_hdr = "#gene\tlog2FC\tpadj\nTP53\t2.31\t1e-5\nEGFR\t-1.4\t0.002\n";
        let t1 = DataTable::from_reader(hash_hdr.as_bytes(), false, LoadOptions::default()).unwrap();
        assert!(!t1.has_meta_lines());
        assert_eq!(t1.headers().unwrap(), &["#gene", "log2FC", "padj"]);
        assert_eq!(t1.num_rows(), 2);

        // 2. Single-column TSV with `#gene` stays header; `##` before `#gene` becomes meta line
        let one_col = "#gene\nTP53\nEGFR\n";
        let t2 = DataTable::from_reader(one_col.as_bytes(), false, LoadOptions::default()).unwrap();
        assert!(!t2.has_meta_lines());
        assert_eq!(t2.headers().unwrap(), &["#gene"]);

        let one_col_dbl = "## generated by R\n#gene\nTP53\n";
        let t2b = DataTable::from_reader(one_col_dbl.as_bytes(), false, LoadOptions::default()).unwrap();
        assert_eq!(t2b.meta_lines(), &["## generated by R"]);
        assert_eq!(t2b.headers().unwrap(), &["#gene"]);
        assert_eq!(t2b.num_rows(), 1);

        // 3. featureCounts-style comment preamble (1 col comment before 3-col table)
        let fc = "# Program:featureCounts v2.0.1\nGeneid\tChr\tStart\nENSG1\tchr1\t100\n";
        let t3 = DataTable::from_reader(fc.as_bytes(), false, LoadOptions::default()).unwrap();
        assert_eq!(t3.meta_lines(), &["# Program:featureCounts v2.0.1"]);
        assert_eq!(t3.headers().unwrap(), &["Geneid", "Chr", "Start"]);
        assert_eq!(t3.num_rows(), 1);

        // 4. Multi-line `#` preamble followed by `#gene\tscore` header -> preamble captured, header kept
        let multi = "# comment 1\n# comment 2\n#gene\tscore\nTP53\t0.9\n";
        let t4 = DataTable::from_reader(multi.as_bytes(), false, LoadOptions::default()).unwrap();
        assert_eq!(t4.meta_lines(), &["# comment 1", "# comment 2"]);
        assert_eq!(t4.headers().unwrap(), &["#gene", "score"]);
        assert_eq!(t4.num_rows(), 1);

        // 5. CSV with `# Note: hg38, batch 2, normalized` (3 comma parts!) before uncommented header + numeric data
        let csv_cmt = "# Note: hg38, batch 2, normalized\ngene,log2FC,padj\nTP53,2.31,1e-5\n";
        let t5 = DataTable::from_reader(
            csv_cmt.as_bytes(),
            false,
            LoadOptions {
                delimiter: b',',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        assert_eq!(t5.meta_lines(), &["# Note: hg38, batch 2, normalized"]);
        assert_eq!(t5.headers().unwrap(), &["gene", "log2FC", "padj"]);
        assert_eq!(t5.num_rows(), 1);

        // 6. VCF captures `##` meta lines and builds `VcfHeaderDict`
        let vcf = DataTable::from_path(
            Path::new("examples/synthetic-variants.example.vcf"),
            LoadOptions::default(),
        )
        .unwrap();
        assert_eq!(vcf.bio_format(), BioFormat::Vcf);
        assert_eq!(vcf.meta_lines().len(), 9);
        let dict = vcf.vcf_header_dict().expect("VCF header dict parsed");
        assert!(dict.describe_info("DP").unwrap().contains("Synthetic read depth"));
        assert!(dict.describe_format("GT").unwrap().contains("Genotype"));
        assert!(dict.describe_filter("LowQual").unwrap().contains("Low quality"));

        // 7. R1-A HIGH-3: `#`-prefixed header + `#`-prefixed data rows (`#ff0000`) are NOT swallowed!
        let hex_tsv = "#id\tcolor\tscore\n#ff0000\tred\t10\n#00ff00\tgreen\t20\n0000ff\tblue\t30\n";
        let t_hex = DataTable::from_reader(hex_tsv.as_bytes(), false, LoadOptions::default()).unwrap();
        assert!(t_hex.meta_lines().is_empty(), "got meta: {:?}", t_hex.meta_lines());
        assert_eq!(t_hex.headers().unwrap(), &["#id", "color", "score"]);
        assert_eq!(t_hex.num_rows(), 3);
        assert_eq!(t_hex.cell(0, 0), "#ff0000");

        // Headerless `--no-header` with `#1`, `#2` data values must NOT swallow row 0!
        let nohdr_tsv = "#1\tfoo\tbar\n#2\tbaz\tqux\n3\thello\tworld\n";
        let t_nohdr = DataTable::from_reader(
            nohdr_tsv.as_bytes(),
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: false,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        assert!(t_nohdr.meta_lines().is_empty());
        assert_eq!(t_nohdr.num_rows(), 3);
        assert_eq!(t_nohdr.cell(0, 0), "#1");

        // 8. R1-A HIGH-4: Blank line between `#` comment preamble and header must not become header!
        let blank_sep = "# Program: featureCounts v2.0.1\n\nGeneid\tChr\tStart\nENSG1\tchr1\t100\n";
        let t_blank =
            DataTable::from_reader(blank_sep.as_bytes(), false, LoadOptions::default()).unwrap();
        assert_eq!(t_blank.meta_lines(), &["# Program: featureCounts v2.0.1"]);
        assert_eq!(t_blank.headers().unwrap(), &["Geneid", "Chr", "Start"]);
        assert_eq!(t_blank.num_rows(), 1);
        assert_eq!(t_blank.cell(0, 0), "ENSG1");

        // 9. R1-A MEDIUM-1: Stdin CSV with leading `#` comment auto-detects comma delimiter cleanly!
        let stdin_csv = "# Note: cohort A\ngene,desc\nTP53,tumor suppressor\n";
        let t_stdin =
            DataTable::from_stdin_auto(stdin_csv.as_bytes(), false, LoadOptions::default(), false)
                .unwrap();
        assert_eq!(t_stdin.delimiter(), b',');
        assert_eq!(t_stdin.meta_lines(), &["# Note: cohort A"]);
        assert_eq!(t_stdin.headers().unwrap(), &["gene", "desc"]);
        assert_eq!(t_stdin.num_rows(), 1);
        assert_eq!(t_stdin.cell(0, 1), "tumor suppressor");

        // 10. R2-A HIGH-1: `skip_standard_leading_comments_offset` handles non-UTF-8 bytes cleanly.
        let non_utf8 = b"# comment\ngene\tdesc\nTP53\tcaf\xE9\n";
        let off = skip_standard_leading_comments_offset(non_utf8, b'\t', Some(b'"'));
        assert_eq!(&non_utf8[off..off + 9], b"gene\tdesc");

        // 11. R2-A HIGH-2: `ls -l` device nodes with commas (`3, 2`) are NOT hijacked as CSV!
        let ls_dev = "crw-rw-rw-  1 root  wheel    3,   2 Dec  8 11:00 /dev/null\ncrw-rw-rw-  1 root  wheel    3,   3 Dec  8 11:00 /dev/zero\n";
        let t_ls =
            DataTable::from_stdin_auto(ls_dev.as_bytes(), false, LoadOptions::default(), false)
                .unwrap();
        assert_eq!(t_ls.headers().unwrap()[0], "PERMS");
        assert_eq!(t_ls.num_cols(), 7);
        assert_eq!(t_ls.num_rows(), 2);

        // 12. R2-A MEDIUM-3: Interleaved blank line between `#` comments & multi-line `# Key: val` CSV!
        let interleaved = "# Program: featureCounts\n\n# Version: 2.0.1\nGeneid\tChr\tStart\nENSG1\tchr1\t100\n";
        let t_int = DataTable::from_reader(interleaved.as_bytes(), false, LoadOptions::default())
            .unwrap();
        assert_eq!(
            t_int.meta_lines(),
            &["# Program: featureCounts", "# Version: 2.0.1"]
        );
        assert_eq!(t_int.headers().unwrap(), &["Geneid", "Chr", "Start"]);
        assert_eq!(t_int.num_rows(), 1);

        let multi_kv_csv = "# Note: cohort A, batch 1\n# Author: Alice\ngene,score\nTP53,10\n";
        let t_mkv = DataTable::from_reader(
            multi_kv_csv.as_bytes(),
            false,
            LoadOptions {
                delimiter: b',',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        assert_eq!(
            t_mkv.meta_lines(),
            &["# Note: cohort A, batch 1", "# Author: Alice"]
        );
        assert_eq!(t_mkv.headers().unwrap(), &["gene", "score"]);
        assert_eq!(t_mkv.num_rows(), 1);

        // 13. R2-A LOW-6: `##` metadata line with unclosed `"` after delimiter does not swallow body!
        let unclosed_meta = "## Cmd:\t\"unclosed\ngene\tscore\nTP53\t10\n";
        let t_um =
            DataTable::from_reader(unclosed_meta.as_bytes(), false, LoadOptions::default())
                .unwrap();
        assert_eq!(t_um.meta_lines(), &["## Cmd:\t\"unclosed"]);
        assert_eq!(t_um.headers().unwrap(), &["gene", "score"]);
        assert_eq!(t_um.num_rows(), 1);
    }
}
