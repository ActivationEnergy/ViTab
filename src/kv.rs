use std::collections::{HashMap, HashSet, hash_map::Entry};

use rayon::prelude::*;

use crate::expr::escape_filter_str;
use crate::table::DataTable;

/// A single parsed key-value pair extracted from a GFF3, GTF, VCF, or delimited KV cell.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvPair {
    pub key: String,
    pub value: String,
}

/// Key-value syntax dialect for a column.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum KvDialect {
    /// Semicolon-delimited GFF3 (`k=v`), GTF (`k "v"` / `k v`), or VCF INFO (`k=v;FLAG`).
    Standard { allow_bare_flags: bool },
    /// Single-byte `(pair_sep, kv_sep)` delimited KV pairs (e.g. `(',', ':')` for GFF3 `Dbxref`,
    /// `(',', '=')`, `(';', ':')`, `('|', '=')`, `('|', ':')`, `('&', '=')`).
    Delimited { pair_sep: u8, kv_sep: u8 },
    /// VCF sample column whose colon-delimited subfields are keyed by the row's `FORMAT` column
    /// (e.g. `FORMAT = GT:AD:DP`, `SAMPLE = 0/1:12,8:20`).
    VcfSampleFormat { format_col: usize },
    /// TAB-delimited SAM optional fields, each encoded as TAG:TYPE:VALUE.
    SamTags,
}

impl KvDialect {
    pub fn is_standard(self) -> bool {
        matches!(self, Self::Standard { .. })
    }

    pub fn sep_pair(self) -> Option<(u8, u8)> {
        match self {
            Self::Standard { .. } | Self::VcfSampleFormat { .. } | Self::SamTags => None,
            Self::Delimited { pair_sep, kv_sep } => Some((pair_sep, kv_sep)),
        }
    }

    pub fn sep_label(self) -> Option<String> {
        self.sep_pair().map(|(p, k)| format_sep_pair(p, k))
    }

    /// Compact display badge for UI headers (`",:"`, `"FORMAT"`, or `None` for standard `;=`).
    pub fn badge_label(self) -> Option<String> {
        match self {
            Self::Standard { .. } => None,
            Self::Delimited { pair_sep, kv_sep } => Some(format_sep_pair(pair_sep, kv_sep)),
            Self::VcfSampleFormat { .. } => Some("FORMAT".to_string()),
            Self::SamTags => Some("TAG:TYPE:VALUE".to_string()),
        }
    }
}

/// Returns the physical column index of the VCF `FORMAT` column if `table` is a VCF and
/// `phys_col` is a sample column located to the right of `FORMAT`.
pub fn vcf_format_col_for_sample(table: &DataTable, phys_col: usize) -> Option<usize> {
    if table.bio_format() != crate::table::BioFormat::Vcf || phys_col >= table.base_num_cols() {
        return None;
    }
    let fmt_col = (0..table.base_num_cols())
        .find(|&c| table.col_name(c).is_some_and(|n| n.eq_ignore_ascii_case("FORMAT")))?;
    (phys_col > fmt_col).then_some(fmt_col)
}

/// Zero-allocation fast check for whether a `(FORMAT, SAMPLE)` cell pair yields at least one
/// non-empty VCF subfield key.
#[inline]
fn has_vcf_sample_pair(format_cell: &str, sample_cell: &str) -> bool {
    let fmt = format_cell.trim();
    let sample = sample_cell.trim();
    if fmt.is_empty() || fmt == "." || sample.is_empty() || sample == "." {
        return false;
    }
    fmt.split(':')
        .zip(sample.split(':'))
        .any(|(k, _)| !k.trim().is_empty())
}

/// Pairs a VCF `FORMAT` schema cell (`GT:AD:DP`) with a sample cell (`0/1:12,8:20`) into ordered
/// [`KvPair`] entries. Returns empty when either cell is missing/`"."`.
///
/// Follows VCF 4.2/4.3 §1.6.2: dropped trailing subfields (e.g. `FORMAT=GT:AD:DP`, `SAMPLE=./.`)
/// are omitted rather than fabricated as empty strings, while interior empty subfields (`0/1::20`)
/// stay positionally aligned.
pub fn parse_vcf_sample_pairs(format_cell: &str, sample_cell: &str) -> Vec<KvPair> {
    let fmt = format_cell.trim();
    let sample = sample_cell.trim();
    if fmt.is_empty() || fmt == "." || sample.is_empty() || sample == "." {
        return Vec::new();
    }
    fmt.split(':')
        .zip(sample.split(':'))
        .filter_map(|(k, v)| {
            let k = k.trim();
            (!k.is_empty()).then(|| KvPair {
                key: k.to_string(),
                value: v.trim().to_string(),
            })
        })
        .collect()
}

/// Formats a `(pair_sep, kv_sep)` delimiter pair for UI badges and CLI/TUI round-trip
/// (`\t` for tab, `\s` for space, `\\` for backslash).
pub fn format_sep_pair(pair_sep: u8, kv_sep: u8) -> String {
    let fmt_byte = |b: u8| -> String {
        match b {
            b'\t' => "\\t".to_string(),
            b' ' => "\\s".to_string(),
            b'\\' => "\\\\".to_string(),
            _ => (b as char).to_string(),
        }
    };
    format!("{}{}", fmt_byte(pair_sep), fmt_byte(kv_sep))
}

/// Parse the part after an unpack colon. A standalone star requests the same
/// visible-row key discovery as omitting the list, with the column still explicit.
pub(crate) fn parse_unpack_keys(raw: &str) -> Result<Option<Vec<String>>, &'static str> {
    if raw.trim() == "*" {
        return Ok(None);
    }
    if raw.contains('*') {
        return Err("Use :* alone to unpack all keys, or specify a list of key names");
    }
    let keys: Vec<_> = raw
        .split(',')
        .map(str::trim)
        .filter(|key| !key.is_empty())
        .map(str::to_owned)
        .collect();
    if keys.is_empty() {
        return Err("Expected at least one key name after ':' (e.g. +attributes:ID or +attributes:*)");
    }
    Ok(Some(keys))
}

/// Parses an explicit `-s` / `--sep` two-character delimiter spec `<pair_sep><kv_sep>`
/// (e.g. `,:`, `&=`, `|=`, `;:`, `\t=`, `\s=`).
pub fn parse_unpack_sep(raw: &str) -> Result<(u8, u8), String> {
    let bytes = raw.as_bytes();
    let mut parsed: Vec<u8> = Vec::with_capacity(2);
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            match bytes[i + 1] {
                b't' => {
                    parsed.push(b'\t');
                    i += 2;
                    continue;
                }
                b's' => {
                    parsed.push(b' ');
                    i += 2;
                    continue;
                }
                b'\\' => {
                    parsed.push(b'\\');
                    i += 2;
                    continue;
                }
                _ => {}
            }
        }
        if bytes[i].is_ascii() {
            parsed.push(bytes[i]);
            i += 1;
        } else {
            return Err(format!(
                "invalid unpack separator '{raw}': expected two ASCII characters <pair_sep><kv_sep> (e.g. ',:', '&=', '|=', '\\s=')"
            ));
        }
    }
    if parsed.len() != 2 {
        return Err(format!(
            "invalid unpack separator '{raw}': expected two characters <pair_sep><kv_sep> (e.g. ',:', '&=', '|=', '\\s=')"
        ));
    }
    let (p, k) = (parsed[0], parsed[1]);
    if matches!(p, b'\r' | b'\n') || matches!(k, b'\r' | b'\n') {
        return Err(format!(
            "invalid unpack separator '{raw}': newline characters are not allowed"
        ));
    }
    if p == k {
        return Err(format!(
            "invalid unpack separator '{raw}': pair separator and key-value separator must differ"
        ));
    }
    Ok((p, k))
}

const KV_COL_NAMES: &[&str] = &[
    "attributes",
    "attribute",
    "attr",
    "attrs",
    "info",
    "tags",
    "kv",
];

const COLON_KV_COL_NAMES: &[&str] = &[
    "dbxref",
    "db_xref",
    "xref",
    "xrefs",
    "ontology_term",
    "go",
    "go_terms",
    "tags",
    "kv",
];

/// Priority-ordered whitelist of delimited KV dialects for smart column-level auto-inference.
const DELIMITED_CANDIDATES: [(u8, u8); 6] = [
    (b',', b':'), // GFF3 Dbxref, Ontology_term
    (b',', b'='), // Comma-separated k=v
    (b';', b':'), // Semicolon-separated k:v
    (b'|', b'='), // Pipe-separated k=v
    (b'|', b':'), // Pipe-separated k:v
    (b'&', b'='), // Query-string k=v
];

fn is_valid_kv_key(s: &str) -> bool {
    is_valid_kv_key_for_sep(s, b'=')
}

fn is_valid_kv_key_in_context(s: &str, allow_digit_leading: bool) -> bool {
    if is_valid_kv_key_for_sep(s, b'=') {
        return true;
    }
    if allow_digit_leading
        && s.bytes().next().is_some_and(|b| b.is_ascii_digit())
        && s.bytes().any(|b| b.is_ascii_alphabetic())
        && s.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
    {
        return true;
    }
    false
}

fn is_valid_kv_key_for_sep(s: &str, kv_sep: u8) -> bool {
    // VCF 4.2 §1.4.1 explicitly reserves `1000G` as a valid INFO key (`^([A-Za-z_][0-9A-Za-z_.]*|1000G)$`).
    // Standalone `"1000G"` without `=` is still rejected when `!allow_bare_flags`.
    if s == "1000G" {
        return true;
    }
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    (first.is_ascii_alphabetic() || first == b'_')
        && bytes.all(|b| {
            b != kv_sep
                && (b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b':' | b'-'))
        })
}

enum RawKvSegment<'a> {
    KeyEqVal(&'a str, &'a str),
    GtfKeyVal(&'a str, &'a str),
    BareFlag(&'a str),
}

fn split_kv_segments(s: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut start = 0usize;
    let mut in_quotes = false;
    let mut escaped = false;
    let mut seg_seen_non_ws = false;
    let mut seg_seen_ws = false;
    let mut seg_is_key_eq = false;

    for (i, &b) in bytes.iter().enumerate() {
        if in_quotes {
            if escaped {
                escaped = false;
            } else if b == b'\\' {
                escaped = true;
            } else if b == b'"' {
                in_quotes = false;
            }
            continue;
        }

        if b == b';' {
            out.push(&s[start..i]);
            start = i + 1;
            seg_seen_non_ws = false;
            seg_seen_ws = false;
            seg_is_key_eq = false;
            continue;
        }

        if b.is_ascii_whitespace() {
            if seg_seen_non_ws {
                seg_seen_ws = true;
            }
            continue;
        }

        if b == b'=' && !seg_seen_ws {
            seg_is_key_eq = true;
        } else if b == b'"'
            && !seg_is_key_eq
            && seg_seen_ws
            && i > start
            && bytes[i - 1].is_ascii_whitespace()
        {
            in_quotes = true;
            escaped = false;
        }
        seg_seen_non_ws = true;
    }
    out.push(&s[start..]);
    out
}

fn parse_quoted_gtf_value(val_raw: &str) -> Option<&str> {
    let bytes = val_raw.as_bytes();
    if bytes.len() < 2 || bytes[0] != b'"' {
        return None;
    }
    let mut escaped = false;
    for (i, &b) in bytes.iter().enumerate().skip(1) {
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            return (i == bytes.len() - 1).then_some(&val_raw[1..bytes.len() - 1]);
        }
    }
    None
}

fn parse_kv_pairs_inner(cell: &str, allow_bare_flags: bool) -> (Vec<KvPair>, bool) {
    let trimmed = cell.trim();
    if trimmed.is_empty() {
        return (Vec::new(), false);
    }

    let mut raw_segments = Vec::new();
    let mut has_eq = false;
    let mut has_quoted_gtf = false;

    for part in split_kv_segments(trimmed) {
        let seg = part.trim();
        if seg.is_empty() {
            continue;
        }

        let eq_pos = seg
            .bytes()
            .position(|b| b == b'=' || b.is_ascii_whitespace() || b == b'"')
            .filter(|&pos| seg.as_bytes()[pos] == b'=');

        if let Some(pos) = eq_pos {
            let key = seg[..pos].trim();
            if !is_valid_kv_key_in_context(key, allow_bare_flags) {
                return (Vec::new(), false);
            }
            has_eq = true;
            raw_segments.push(RawKvSegment::KeyEqVal(key, seg[pos + 1..].trim()));
        } else if let Some(ws_idx) = seg.find(|c: char| c.is_ascii_whitespace()) {
            let key = &seg[..ws_idx];
            if !is_valid_kv_key(key) {
                return (Vec::new(), false);
            }
            let val_raw = seg[ws_idx..].trim();
            if val_raw.is_empty() {
                return (Vec::new(), false);
            }
            if let Some(unquoted) = parse_quoted_gtf_value(val_raw) {
                has_quoted_gtf = true;
                raw_segments.push(RawKvSegment::GtfKeyVal(key, unquoted));
            } else if !val_raw.bytes().any(|b| b.is_ascii_whitespace())
                && !val_raw.starts_with('"')
                && !val_raw.ends_with('"')
            {
                raw_segments.push(RawKvSegment::GtfKeyVal(key, val_raw));
            } else {
                // Multi-word unquoted text (e.g. prose sentence) or unmatched quote is not a GTF KV pair.
                return (Vec::new(), false);
            }
        } else if is_valid_kv_key(seg) {
            raw_segments.push(RawKvSegment::BareFlag(seg));
        } else {
            return (Vec::new(), false);
        }
    }

    if raw_segments.is_empty() {
        return (Vec::new(), false);
    }

    let mut out = Vec::with_capacity(raw_segments.len());
    for seg in raw_segments {
        match seg {
            RawKvSegment::KeyEqVal(k, v) | RawKvSegment::GtfKeyVal(k, v) => {
                out.push(KvPair {
                    key: k.to_string(),
                    value: v.to_string(),
                });
            }
            RawKvSegment::BareFlag(k) => {
                if !has_eq && !allow_bare_flags {
                    return (Vec::new(), false);
                }
                out.push(KvPair {
                    key: k.to_string(),
                    value: "true".to_string(),
                });
            }
        }
    }
    (out, has_eq || has_quoted_gtf)
}

/// Parses a semicolon-delimited GFF3 (`k=v`), GTF (`k "v"` / `k v`), or VCF INFO (`k=v;FLAG`)
/// cell into ordered key-value pairs.
///
/// When `allow_bare_flags` is `true`, standalone valid-key tokens (excluding `"."`) are emitted
/// as `value = "true"` even when the cell contains no `key=value` pair (e.g. VCF INFO `"SOMATIC"`
/// or `"SOMATIC;DB"`). When `false`, bare flags require at least one explicit `key=value` pair.
pub fn parse_kv_pairs_with_flags(cell: &str, allow_bare_flags: bool) -> Vec<KvPair> {
    parse_kv_pairs_inner(cell, allow_bare_flags).0
}

/// Parses a semicolon-delimited GFF3 (`k=v`), GTF (`k "v"` / `k v`), or VCF INFO (`k=v;FLAG`)
/// cell into ordered key-value pairs.
///
/// Bare flags are emitted as `value = "true"` only when the cell also contains at least one
/// explicit `key=value` pair, preventing prose or plain ID lists from being misclassified.
pub fn parse_kv_pairs(cell: &str) -> Vec<KvPair> {
    parse_kv_pairs_with_flags(cell, false)
}

fn find_balanced_quoted_value_end(bytes: &[u8], quote_pos: usize, pair_sep: u8) -> Option<usize> {
    let mut i = quote_pos + 1;
    let mut escaped = false;
    while i < bytes.len() {
        let b = bytes[i];
        if escaped {
            escaped = false;
        } else if b == b'\\' {
            escaped = true;
        } else if b == b'"' {
            // Closing quote is only valid if followed by optional whitespace before `pair_sep` or EOL.
            let mut after = i + 1;
            while after < bytes.len() && bytes[after] != pair_sep && bytes[after].is_ascii_whitespace() {
                after += 1;
            }
            if after == bytes.len() || bytes[after] == pair_sep {
                return Some(i);
            }
            return None;
        }
        i += 1;
    }
    None
}

fn split_delimited_kv_segments(s: &str, pair_sep: u8, kv_sep: u8) -> Vec<&str> {
    let bytes = s.as_bytes();
    let allow_quotes = pair_sep != b'"' && kv_sep != b'"';
    let mut out = Vec::new();
    let mut start = 0usize;
    let mut seen_key_char = false;
    let mut seen_kv_sep = false;
    let mut at_val_start = false;
    let mut i = 0usize;
    while i < bytes.len() {
        let b = bytes[i];
        if b == pair_sep {
            out.push(&s[start..i]);
            i += 1;
            start = i;
            seen_key_char = false;
            seen_kv_sep = false;
            at_val_start = false;
            continue;
        }
        if !seen_kv_sep {
            if seen_key_char && b == kv_sep {
                seen_kv_sep = true;
                at_val_start = true;
            } else if !b.is_ascii_whitespace() {
                seen_key_char = true;
            }
            i += 1;
            continue;
        }
        if at_val_start {
            if allow_quotes
                && b == b'"'
                && let Some(close_pos) = find_balanced_quoted_value_end(bytes, i, pair_sep)
            {
                i = close_pos + 1;
                at_val_start = false;
                continue;
            }
            if !b.is_ascii_whitespace() {
                at_val_start = false;
            }
        }
        i += 1;
    }
    out.push(&s[start..]);
    out
}

fn parse_delimited_kv_pairs(cell: &str, pair_sep: u8, kv_sep: u8) -> Vec<KvPair> {
    let kv_ch = kv_sep as char;
    let trimmed = if kv_sep.is_ascii_whitespace() {
        cell.trim_start()
            .trim_end_matches(|c: char| c.is_ascii_whitespace() && c != kv_ch)
    } else {
        cell.trim()
    };
    if trimmed.is_empty() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for part in split_delimited_kv_segments(trimmed, pair_sep, kv_sep) {
        let seg = if kv_sep.is_ascii_whitespace() {
            part.trim_start()
                .trim_end_matches(|c: char| c.is_ascii_whitespace() && c != kv_ch)
        } else {
            part.trim()
        };
        if seg.is_empty() {
            continue;
        }
        let Some((raw_key, raw_val)) = seg.split_once(kv_ch) else {
            return Vec::new();
        };
        let key = raw_key.trim();
        if !is_valid_kv_key_for_sep(key, kv_sep) {
            return Vec::new();
        }
        let val_trimmed = raw_val.trim();
        let val = if pair_sep != b'"' && kv_sep != b'"' {
            parse_quoted_gtf_value(val_trimmed).unwrap_or(val_trimmed)
        } else {
            val_trimmed
        };
        out.push(KvPair {
            key: key.to_string(),
            value: val.to_string(),
        });
    }
    out
}

/// Calls `on_pair(key, val)` for each parsed KV pair in `cell` without allocating `KvPair` Strings.
pub fn for_each_kv_pair_with_dialect<'a>(
    cell: &'a str,
    dialect: KvDialect,
    mut on_pair: impl FnMut(&'a str, &'a str),
) {
    match dialect {
        KvDialect::Standard { allow_bare_flags } => {
            let trimmed = cell.trim();
            if trimmed.is_empty() {
                return;
            }
            let mut raw_segments = Vec::new();
            let mut has_eq = false;
            for part in split_kv_segments(trimmed) {
                let seg = part.trim();
                if seg.is_empty() {
                    continue;
                }
                let eq_pos = seg
                    .bytes()
                    .position(|b| b == b'=' || b.is_ascii_whitespace() || b == b'"')
                    .filter(|&pos| seg.as_bytes()[pos] == b'=');
                if let Some(pos) = eq_pos {
                    let key = seg[..pos].trim();
                    if !is_valid_kv_key_in_context(key, allow_bare_flags) {
                        return;
                    }
                    has_eq = true;
                    raw_segments.push(RawKvSegment::KeyEqVal(key, seg[pos + 1..].trim()));
                } else if let Some(ws_idx) = seg.find(|c: char| c.is_ascii_whitespace()) {
                    let key = &seg[..ws_idx];
                    if !is_valid_kv_key(key) {
                        return;
                    }
                    let val_raw = seg[ws_idx..].trim();
                    if val_raw.is_empty() {
                        return;
                    }
                    if let Some(unquoted) = parse_quoted_gtf_value(val_raw) {
                        raw_segments.push(RawKvSegment::GtfKeyVal(key, unquoted));
                    } else if !val_raw.bytes().any(|b| b.is_ascii_whitespace())
                        && !val_raw.starts_with('"')
                        && !val_raw.ends_with('"')
                    {
                        raw_segments.push(RawKvSegment::GtfKeyVal(key, val_raw));
                    } else {
                        return;
                    }
                } else if is_valid_kv_key(seg) {
                    raw_segments.push(RawKvSegment::BareFlag(seg));
                } else {
                    return;
                }
            }
            if !has_eq && !allow_bare_flags && raw_segments.iter().any(|s| matches!(s, RawKvSegment::BareFlag(_))) {
                return;
            }
            for seg in raw_segments {
                match seg {
                    RawKvSegment::KeyEqVal(k, v) | RawKvSegment::GtfKeyVal(k, v) => on_pair(k, v),
                    RawKvSegment::BareFlag(k) => on_pair(k, "true"),
                }
            }
        }
        KvDialect::Delimited { pair_sep, kv_sep } => {
            let trimmed = cell.trim();
            if trimmed.is_empty() || pair_sep == kv_sep {
                return;
            }
            let segs = split_delimited_kv_segments(trimmed, pair_sep, kv_sep);
            let mut parsed: Vec<(&str, &str)> = Vec::with_capacity(segs.len());
            for part in segs {
                let seg = if pair_sep == b' ' || kv_sep == b' ' {
                    part.trim_matches('\t')
                } else {
                    part.trim()
                };
                if seg.is_empty() {
                    continue;
                }
                let Some(pos) = seg.as_bytes().iter().position(|&b| b == kv_sep) else {
                    return;
                };
                let key = seg[..pos].trim();
                if !is_valid_kv_key_for_sep(key, kv_sep) {
                    return;
                }
                let val_raw = seg[pos + 1..].trim();
                let val = if let Some(unquoted) = parse_quoted_gtf_value(val_raw) {
                    unquoted
                } else {
                    val_raw
                };
                parsed.push((key, val));
            }
            for (k, v) in parsed {
                on_pair(k, v);
            }
        }
        KvDialect::VcfSampleFormat { .. } => {}
        KvDialect::SamTags => {
            for (key, value) in crate::sam::tags(cell) {
                on_pair(key, value);
            }
        }
    }
}

/// Calls `on_pair(key, val)` for each parsed KV pair of `(row_idx, phys_col)` without allocating `KvPair` Strings.
pub fn for_each_kv_pair_for_row(
    table: &DataTable,
    row_idx: usize,
    phys_col: usize,
    dialect: KvDialect,
    mut on_pair: impl FnMut(&str, &str),
) {
    match dialect {
        KvDialect::VcfSampleFormat { format_col } => {
            let fmt = table.cell(row_idx, format_col);
            let sample = table.cell(row_idx, phys_col);
            let fmt_t = fmt.trim();
            let sample_t = sample.trim();
            if fmt_t.is_empty() || fmt_t == "." || sample_t.is_empty() || sample_t == "." {
                return;
            }
            for (k, v) in fmt_t.split(':').zip(sample_t.split(':')) {
                let kt = k.trim();
                if !kt.is_empty() {
                    on_pair(kt, v.trim());
                }
            }
        }
        other => {
            let cell = table.cell(row_idx, phys_col);
            for_each_kv_pair_with_dialect(&cell, other, on_pair);
        }
    }
}

/// Zero-allocation check for `has_kv($col, key, value)` in filter expressions.
pub fn row_has_kv_pair(
    table: &DataTable,
    row_idx: usize,
    phys_col: usize,
    dialect: KvDialect,
    target_key: &str,
    target_value: &str,
) -> bool {
    let mut found = false;
    for_each_kv_pair_for_row(table, row_idx, phys_col, dialect, |k, v| {
        if !found && k == target_key && v == target_value {
            found = true;
        }
    });
    found
}

/// Parses a cell into ordered key-value pairs according to `dialect`.
pub fn parse_kv_pairs_with_dialect(cell: &str, dialect: KvDialect) -> Vec<KvPair> {
    match dialect {
        KvDialect::Standard { allow_bare_flags } => parse_kv_pairs_with_flags(cell, allow_bare_flags),
        KvDialect::Delimited { pair_sep, kv_sep } => parse_delimited_kv_pairs(cell, pair_sep, kv_sep),
        KvDialect::VcfSampleFormat { .. } => Vec::new(),
        KvDialect::SamTags => crate::sam::tags(cell).map(|(key, value)| KvPair { key: key.into(), value: value.into() }).collect(),
    }
}

/// Parses `(row_idx, phys_col)` into ordered key-value pairs according to `dialect`,
/// supporting cross-column VCF `FORMAT`-paired sample columns as well as single-cell KV dialects.
pub fn parse_kv_pairs_for_row(
    table: &DataTable,
    row_idx: usize,
    phys_col: usize,
    dialect: KvDialect,
) -> Vec<KvPair> {
    match dialect {
        KvDialect::VcfSampleFormat { format_col } => {
            let fmt = table.cell(row_idx, format_col);
            let sample = table.cell(row_idx, phys_col);
            parse_vcf_sample_pairs(&fmt, &sample)
        }
        other => {
            let cell = table.cell(row_idx, phys_col);
            parse_kv_pairs_with_dialect(&cell, other)
        }
    }
}

/// Parses KV pairs according to `dialect` and merges duplicate keys' values with `","` in
/// first-seen key order.
pub fn parse_kv_merged_with_dialect(cell: &str, dialect: KvDialect) -> Vec<KvPair> {
    merge_kv_pairs(parse_kv_pairs_with_dialect(cell, dialect))
}

/// Parses `(row_idx, phys_col)` according to `dialect` and merges duplicate keys' values with `","`.
pub fn parse_kv_merged_for_row(
    table: &DataTable,
    row_idx: usize,
    phys_col: usize,
    dialect: KvDialect,
) -> Vec<KvPair> {
    merge_kv_pairs(parse_kv_pairs_for_row(table, row_idx, phys_col, dialect))
}

fn merge_kv_pairs(pairs: Vec<KvPair>) -> Vec<KvPair> {
    let mut index_by_key: HashMap<String, usize> = HashMap::new();
    let mut merged: Vec<KvPair> = Vec::with_capacity(pairs.len());

    for pair in pairs {
        if let Some(&idx) = index_by_key.get(&pair.key) {
            if !pair.value.is_empty() {
                if !merged[idx].value.is_empty() {
                    merged[idx].value.push(',');
                }
                merged[idx].value.push_str(&pair.value);
            }
        } else {
            let idx = merged.len();
            index_by_key.insert(pair.key.clone(), idx);
            merged.push(pair);
        }
    }
    merged
}

/// Parses KV pairs (optionally allowing standalone bare flags) and merges duplicate keys' values
/// with `","` in first-seen key order.
pub fn parse_kv_merged_with_flags(cell: &str, allow_bare_flags: bool) -> Vec<KvPair> {
    merge_kv_pairs(parse_kv_pairs_with_flags(cell, allow_bare_flags))
}

/// Parses KV pairs and merges duplicate keys' values with `","` in first-seen key order.
pub fn parse_kv_merged(cell: &str) -> Vec<KvPair> {
    parse_kv_merged_with_flags(cell, false)
}

fn is_chrom_like_key(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("chr") {
        return !rest.is_empty()
            && (rest.bytes().all(|b| b.is_ascii_digit())
                || matches!(rest, "x" | "y" | "m" | "mt")
                || rest.starts_with("un_"));
    }
    key.starts_with("NC_") || key.starts_with("NT_") || key.starts_with("NW_")
}

fn is_genomic_coord_pair(key: &str, val: &str) -> bool {
    let v = val
        .strip_suffix("(+)")
        .or_else(|| val.strip_suffix("(-)"))
        .or_else(|| val.strip_suffix("(.)"))
        .or_else(|| val.strip_suffix(":+"))
        .or_else(|| val.strip_suffix(":-"))
        .or_else(|| val.strip_suffix(":."))
        .unwrap_or(val)
        .trim();
    if let Some((a, b)) = v.split_once('-').or_else(|| v.split_once(".."))
        && !a.is_empty()
        && !b.is_empty()
        && a.bytes().all(|c| c.is_ascii_digit())
        && b.bytes().all(|c| c.is_ascii_digit())
    {
        return true;
    }
    if is_chrom_like_key(key) {
        // Point coordinate (`chr1:12345`) or CPRA variant ID (`chr1:12345:A:G`)
        if !v.is_empty() && v.bytes().all(|c| c.is_ascii_digit()) {
            return true;
        }
        let mut parts = v.split(':');
        if let (Some(pos), Some(r), Some(a), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
            && !pos.is_empty()
            && pos.bytes().all(|c| c.is_ascii_digit())
            && !r.is_empty()
            && !a.is_empty()
        {
            return true;
        }
    }
    false
}

fn is_hgvs_pair(_key: &str, val: &str) -> bool {
    let Some(rest) = val
        .strip_prefix("c.")
        .or_else(|| val.strip_prefix("p."))
        .or_else(|| val.strip_prefix("g."))
        .or_else(|| val.strip_prefix("n."))
        .or_else(|| val.strip_prefix("r."))
        .or_else(|| val.strip_prefix("m."))
    else {
        return false;
    };
    let Some(first) = rest.as_bytes().first().copied() else {
        return false;
    };
    first.is_ascii_digit() || first.is_ascii_alphabetic() || matches!(first, b'*' | b'-' | b'?')
}

struct DelimitedEval {
    dialect: KvDialect,
    parsed_cells: usize,
    multi_pair_cells: usize,
}

fn evaluate_delimited_candidate(
    samples: &[String],
    pair_sep: u8,
    kv_sep: u8,
    is_known_kv_col: bool,
    is_known_colon_kv_col: bool,
) -> Option<DelimitedEval> {
    let sampled = samples.len();
    if sampled == 0 {
        return None;
    }
    let mut parsed_cells = 0usize;
    let mut multi_pair_cells = 0usize;
    let mut total_pairs = 0usize;
    let mut genomic_coord_pairs = 0usize;
    let mut hgvs_pairs = 0usize;
    let mut any_space_in_single_val = false;

    for cell in samples {
        let pairs = parse_delimited_kv_pairs(cell, pair_sep, kv_sep);
        if pairs.is_empty() {
            continue;
        }
        if kv_sep == b':' && pairs.iter().any(|p| p.value.starts_with("//")) {
            // URL scheme (http://, https://, ftp://) is never a colon KV pair.
            return None;
        }
        parsed_cells += 1;
        if pairs.len() >= 2 {
            multi_pair_cells += 1;
        } else if pairs[0].value.bytes().any(|b| b.is_ascii_whitespace()) {
            any_space_in_single_val = true;
        }
        for pair in &pairs {
            total_pairs += 1;
            if kv_sep == b':' {
                if is_genomic_coord_pair(&pair.key, &pair.value) {
                    genomic_coord_pairs += 1;
                }
                if is_hgvs_pair(&pair.key, &pair.value) {
                    hgvs_pairs += 1;
                }
            }
        }
    }

    if parsed_cells == 0 || parsed_cells * 10 < sampled * 6 {
        return None;
    }

    if kv_sep == b':' {
        // Reject genomic coordinate lists (`chr1:100-200`, `chr1:12345`, `chr1:12345:A:G`)
        // and HGVS notation lists (`NM_001.1:c.123A>G`, `TP53:p.Arg175His`) using majority threshold.
        if total_pairs > 0 && genomic_coord_pairs * 10 >= total_pairs * 6 {
            return None;
        }
        if total_pairs > 0 && hgvs_pairs * 10 >= total_pairs * 6 {
            return None;
        }
        let has_strong_evidence = multi_pair_cells > 0
            || (is_known_colon_kv_col
                && parsed_cells * 10 >= sampled * 8
                && !any_space_in_single_val);
        if !has_strong_evidence {
            return None;
        }
    } else if multi_pair_cells == 0 && !is_known_kv_col {
        return None;
    }

    Some(DelimitedEval {
        dialect: KvDialect::Delimited { pair_sep, kv_sep },
        parsed_cells,
        multi_pair_cells,
    })
}

/// Smart column-level inference of [`KvDialect`] over pre-collected non-empty / non-NA cell samples.
pub fn infer_kv_dialect_from_samples(
    samples: &[String],
    col_name: Option<&str>,
    bio_format: crate::table::BioFormat,
) -> Option<KvDialect> {
    if samples.is_empty() {
        return None;
    }
    let lower_name = col_name.map(|n| n.trim().to_ascii_lowercase());
    let is_known_kv_col = lower_name
        .as_deref()
        .is_some_and(|n| KV_COL_NAMES.contains(&n));
    let is_known_colon_kv_col = lower_name
        .as_deref()
        .is_some_and(|n| COLON_KV_COL_NAMES.contains(&n) || KV_COL_NAMES.contains(&n));
    let allow_bare_flags = bio_format == crate::table::BioFormat::Vcf
        && lower_name.as_deref() == Some("info");

    // 1. Evaluate `Standard` (`;=` / GTF / VCF INFO).
    let mut std_parsed = 0usize;
    let mut std_multi_pair = 0usize;
    let mut std_has_semicolon_or_gtf = false;
    for cell in samples {
        let (pairs, has_eq_or_quoted) = parse_kv_pairs_inner(cell, allow_bare_flags);
        if !pairs.is_empty() && (has_eq_or_quoted || allow_bare_flags) {
            std_parsed += 1;
            if pairs.len() >= 2 {
                std_multi_pair += 1;
            }
            if cell.contains(';') || (!cell.contains('=') && has_eq_or_quoted) {
                std_has_semicolon_or_gtf = true;
            }
        }
    }

    // Check `=`-based delimited dialects (`a=1,b=2`, `a=1|b=2`, `a=1&b=2`) first when they clearly
    // outperform `Standard` in multi-pair evidence (e.g. 19 `,=` rows + 1 dirty or `;` row).
    // Maximize `(multi_pair_cells, parsed_cells)` so 1 stray `,` cannot hijack `|=` or `&=`.
    let mut best_eq_delim: Option<DelimitedEval> = None;
    for (p, k) in [(b',', b'='), (b'|', b'='), (b'&', b'=')] {
        if let Some(ev) =
            evaluate_delimited_candidate(samples, p, k, is_known_kv_col, is_known_colon_kv_col)
            && ev.multi_pair_cells > std_multi_pair
            && best_eq_delim.as_ref().is_none_or(|cur| {
                (ev.multi_pair_cells, ev.parsed_cells) > (cur.multi_pair_cells, cur.parsed_cells)
            })
        {
            best_eq_delim = Some(ev);
        }
    }
    if let Some(ev) = best_eq_delim {
        return Some(ev.dialect);
    }

    // Standard `;=` / GTF / VCF INFO wins when it covers at least 50% of non-NA samples
    // (or VCF INFO with bare flags) AND has multi-pair / semicolon / GTF evidence or known KV col.
    if std_parsed > 0 && (std_parsed * 10 >= samples.len() * 5 || allow_bare_flags) {
        if std_multi_pair > 0 || std_has_semicolon_or_gtf {
            return Some(KvDialect::Standard { allow_bare_flags });
        }
        if (is_known_kv_col || allow_bare_flags) && std_parsed * 10 >= samples.len() * 6 {
            return Some(KvDialect::Standard { allow_bare_flags });
        }
    }

    // 2. Evaluate all delimited whitelist candidates (`Dbxref` `,:`, `,=`, `;:`, `|=`, `|:`, `&=`)
    // and select the strongest by `(multi_pair_cells, parsed_cells)` (whitelist order breaks ties)
    // so a single row with `,` cannot hijack a `;:` or `|:` column.
    let mut best_delim: Option<DelimitedEval> = None;
    for &(pair_sep, kv_sep) in &DELIMITED_CANDIDATES {
        if let Some(ev) = evaluate_delimited_candidate(
            samples,
            pair_sep,
            kv_sep,
            is_known_kv_col,
            is_known_colon_kv_col,
        ) && best_delim.as_ref().is_none_or(|cur| {
            (ev.multi_pair_cells, ev.parsed_cells) > (cur.multi_pair_cells, cur.parsed_cells)
        }) {
            best_delim = Some(ev);
        }
    }

    best_delim.map(|ev| ev.dialect)
}

/// Smart column-level inference of [`KvDialect`] over up to 200 non-empty / non-NA cells.
///
/// Prioritizes the standard GFF3/GTF/VCF dialect (`;=` / GTF), then checks common delimited
/// dialects (`,:` for GFF3 `Dbxref` / `Ontology_term`, `,=`, `;:`, `|=`, `|:`, `&=`) with
/// strict anti-false-positive guards against URLs, timestamps, genomic coordinates, HGVS
/// notations, Base64/single-equals strings, and prose.
pub fn infer_kv_dialect(
    table: &DataTable,
    row_indices: &[u32],
    phys_col: usize,
) -> Option<KvDialect> {
    if phys_col >= table.num_cols() {
        return None;
    }

    if table.bio_format() == crate::table::BioFormat::Sam && phys_col == crate::sam::TAGS {
        return Some(KvDialect::SamTags);
    }

    // VCF sample columns to the right of `FORMAT` pair naturally with each row's `FORMAT` schema.
    // Use a zero-allocation check (terminates at row 0 on dense VCFs, skips redundant full-table
    // rescan when `row_indices` already covers the table, and returns `None` immediately if the
    // sample is all `.`/empty so it never falls through to 2 more generic KV scans).
    if let Some(format_col) = vcf_format_col_for_sample(table, phys_col) {
        let mut has_pair = false;
        if !row_indices.is_empty() {
            for &r in row_indices {
                if has_vcf_sample_pair(
                    &table.cell(r as usize, format_col),
                    &table.cell(r as usize, phys_col),
                ) {
                    has_pair = true;
                    break;
                }
            }
        }
        if !has_pair && row_indices.len() < table.num_rows() {
            for r in 0..table.num_rows() {
                if has_vcf_sample_pair(&table.cell(r, format_col), &table.cell(r, phys_col)) {
                    has_pair = true;
                    break;
                }
            }
        }
        return has_pair.then_some(KvDialect::VcfSampleFormat { format_col });
    }

    // Collect up to 200 non-empty / non-NA cells from `row_indices` (falling back to full table
    // if the filtered view currently has 0 rows so `has_kv` / `unpack` still know the column dialect).
    let mut samples: Vec<String> = Vec::new();
    let sample_limit = 200usize;
    if !row_indices.is_empty() {
        for &r in row_indices {
            let cell = table.cell(r as usize, phys_col);
            let trimmed = cell.trim();
            if trimmed.is_empty() || trimmed == "." || table.is_na(trimmed) {
                continue;
            }
            samples.push(trimmed.to_string());
            if samples.len() >= sample_limit {
                break;
            }
        }
    }
    if samples.is_empty() && table.num_rows() > 0 {
        for r in 0..table.num_rows() {
            let cell = table.cell(r, phys_col);
            let trimmed = cell.trim();
            if trimmed.is_empty() || trimmed == "." || table.is_na(trimmed) {
                continue;
            }
            samples.push(trimmed.to_string());
            if samples.len() >= sample_limit {
                break;
            }
        }
    }
    infer_kv_dialect_from_samples(&samples, table.col_name(phys_col), table.bio_format())
}

/// Returns `true` if `cell` should be treated as a structured key-value cell.
///
/// Requires at least 2 parsed pairs, or 1 pair when `col_name` (case-insensitive) is one of
/// `attributes`, `attribute`, `attr`, `attrs`, `info`, `tags`, or `kv`.
pub fn is_kv_cell(cell: &str, col_name: Option<&str>) -> bool {
    let (pairs, has_eq_or_quoted) = parse_kv_pairs_inner(cell, false);
    if !has_eq_or_quoted {
        return false;
    }
    if pairs.len() >= 2 {
        return true;
    }
    if pairs.len() == 1
        && let Some(name) = col_name
    {
        let lower = name.trim().to_ascii_lowercase();
        return KV_COL_NAMES.contains(&lower.as_str());
    }
    false
}

/// Scans `row_indices` (up to `sample_limit` if `Some`) in `phys_col` and returns discovered
/// KV keys sorted by `(row_count DESC, first_seen_index ASC)` using auto-inferred [`KvDialect`].
pub fn discover_kv_keys(
    table: &DataTable,
    row_indices: &[u32],
    phys_col: usize,
    sample_limit: Option<usize>,
) -> Vec<String> {
    let Some(dialect) = infer_kv_dialect(table, row_indices, phys_col) else {
        return Vec::new();
    };
    discover_kv_keys_bounded_with_dialect(table, row_indices, phys_col, sample_limit, dialect, None)
}

/// Returns `true` if `phys_col` has a valid inferred [`KvDialect`] over the sampled rows.
pub fn col_has_any_kv_sample(
    table: &DataTable,
    row_indices: &[u32],
    phys_col: usize,
    _sample_limit: usize,
) -> bool {
    infer_kv_dialect(table, row_indices, phys_col).is_some()
}

/// Scans `row_indices` (up to `sample_limit` if `Some`) in `phys_col` and returns discovered
/// KV keys sorted by `(row_count DESC, first_seen_index ASC)`, optionally allowing standalone
/// bare flags (e.g. VCF `INFO` cells like `"SOMATIC"` or `"SOMATIC;DB"`).
pub fn discover_kv_keys_with_flags(
    table: &DataTable,
    row_indices: &[u32],
    phys_col: usize,
    sample_limit: Option<usize>,
    allow_bare_flags: bool,
) -> Vec<String> {
    discover_kv_keys_bounded(table, row_indices, phys_col, sample_limit, allow_bare_flags, None)
}

/// Like [`discover_kv_keys_with_flags`], with an optional cap (`max_unique_keys`) on distinct
/// collected keys for fast error-path diagnostics.
pub fn discover_kv_keys_bounded(
    table: &DataTable,
    row_indices: &[u32],
    phys_col: usize,
    sample_limit: Option<usize>,
    allow_bare_flags: bool,
    max_unique_keys: Option<usize>,
) -> Vec<String> {
    discover_kv_keys_bounded_with_dialect(
        table,
        row_indices,
        phys_col,
        sample_limit,
        KvDialect::Standard { allow_bare_flags },
        max_unique_keys,
    )
}

/// Scans `row_indices` in `phys_col` using `dialect` and returns discovered KV keys sorted by
/// `(row_count DESC, first_seen_index ASC)`. A unique-key cap admits keys in first-seen
/// order and counts them across all sampled rows.
pub fn discover_kv_keys_bounded_with_dialect(
    table: &DataTable,
    row_indices: &[u32],
    phys_col: usize,
    sample_limit: Option<usize>,
    dialect: KvDialect,
    max_unique_keys: Option<usize>,
) -> Vec<String> {
    if phys_col >= table.num_cols() {
        return Vec::new();
    }
    let slice = match sample_limit {
        Some(limit) => &row_indices[..row_indices.len().min(limit)],
        None => row_indices,
    };

    discover_kv_key_counts(table, slice, phys_col, dialect, max_unique_keys)
        .into_iter()
        .map(|(key, _)| key)
        .collect()
}

struct KeyCount {
    rows: usize,
    first: (usize, usize),
    last_row: usize,
}

fn discover_kv_key_counts(
    table: &DataTable,
    rows: &[u32],
    phys_col: usize,
    dialect: KvDialect,
    cap: Option<usize>,
) -> Vec<(String, usize)> {
    let count_row = |mut counts: HashMap<String, KeyCount>, (pos, &row): (usize, &u32)| {
        let mut pair_pos = 0;
        for_each_kv_pair_for_row(table, row as usize, phys_col, dialect, |key, _| {
            let first = (pos, pair_pos);
            pair_pos += 1;
            if let Some(count) = counts.get_mut(key) {
                if count.last_row != pos {
                    count.rows += 1;
                    count.last_row = pos;
                }
            } else if cap.is_none_or(|limit| counts.len() < limit) {
                counts.insert(key.to_owned(), KeyCount { rows: 1, first, last_row: pos });
            }
        });
        counts
    };

    // Capped diagnostics use source order to admit keys and retain counts after reaching the cap.
    // Full scans can count independently because every partition admits every key.
    let counts = if cap.is_some() || rows.len() < 4_096 {
        rows.iter().enumerate().fold(HashMap::new(), count_row)
    } else {
        rows.par_iter()
            .enumerate()
            .fold(HashMap::new, count_row)
            .reduce(HashMap::new, |mut left, right| {
                for (key, count) in right {
                    match left.entry(key) {
                        Entry::Occupied(mut entry) => {
                            let total = entry.get_mut();
                            total.rows += count.rows;
                            total.first = total.first.min(count.first);
                        }
                        Entry::Vacant(entry) => {
                            entry.insert(count);
                        }
                    }
                }
                left
            })
    };

    let mut entries: Vec<_> = counts.into_iter().collect();
    entries.sort_unstable_by(|(_, a), (_, b)| b.rows.cmp(&a.rows).then_with(|| a.first.cmp(&b.first)));
    entries.into_iter().map(|(key, count)| (key, count.rows)).collect()
}

/// Summary metadata for a discovered KV key (for live `:unpack` autocomplete).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KvKeySummary {
    pub key: String,
    pub row_count: usize,
    pub sampled_rows: usize,
    pub samples: Vec<String>,
}

/// Scans `row_indices` (up to `sample_limit` if `Some`) in `phys_col` using auto-inferred
/// [`KvDialect`] and returns discovered KV keys with row-prevalence counts and up to 2 sample
/// values, sorted by `(row_count DESC, first_seen_index ASC)`.
pub fn discover_kv_key_summaries(
    table: &DataTable,
    row_indices: &[u32],
    phys_col: usize,
    sample_limit: Option<usize>,
) -> Vec<KvKeySummary> {
    let Some(dialect) = infer_kv_dialect(table, row_indices, phys_col) else {
        return Vec::new();
    };
    discover_kv_key_summaries_with_dialect(table, row_indices, phys_col, sample_limit, dialect)
}

/// Like [`discover_kv_key_summaries`], using an explicit [`KvDialect`].
pub fn discover_kv_key_summaries_with_dialect(
    table: &DataTable,
    row_indices: &[u32],
    phys_col: usize,
    sample_limit: Option<usize>,
    dialect: KvDialect,
) -> Vec<KvKeySummary> {
    if phys_col >= table.num_cols() {
        return Vec::new();
    }
    let slice = match sample_limit {
        Some(limit) => &row_indices[..row_indices.len().min(limit)],
        None => row_indices,
    };
    let sampled_rows = slice.len();

    let mut counts: HashMap<String, (usize, usize, Vec<String>)> = HashMap::new();
    let mut next_order = 0usize;
    let mut row_seen: HashSet<String> = HashSet::new();

    for &row_idx in slice {
        let pairs = parse_kv_pairs_for_row(table, row_idx as usize, phys_col, dialect);
        if pairs.is_empty() {
            continue;
        }
        row_seen.clear();
        for pair in pairs {
            let first_in_row = row_seen.insert(pair.key.clone());
            let entry = counts.entry(pair.key).or_insert_with(|| {
                let order = next_order;
                next_order += 1;
                (0, order, Vec::new())
            });
            if first_in_row {
                entry.0 += 1;
            }
            let val = pair.value.trim();
            if !val.is_empty()
                && entry.2.len() < 2
                && !entry.2.iter().any(|existing| existing == val)
            {
                entry.2.push(val.to_string());
            }
        }
    }

    let mut entries: Vec<(String, usize, usize, Vec<String>)> = counts
        .into_iter()
        .map(|(k, (cnt, first, samples))| (k, cnt, first, samples))
        .collect();
    entries.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
    entries
        .into_iter()
        .map(|(key, row_count, _, samples)| KvKeySummary {
            key,
            row_count,
            sampled_rows,
            samples,
        })
        .collect()
}

/// Builds a structured KV filter expression matching (or excluding) a specific `key`/`value`
/// inside a KV column (`has_kv($col, "key", "value")` or `!has_kv($col, "key", "value")`).
pub fn build_kv_filter_expr(col_expr_ref: &str, key: &str, value: &str, exclude: bool) -> String {
    let prefix = if exclude { "!" } else { "" };
    format!(
        "{prefix}has_kv({col_expr_ref}, \"{}\", \"{}\")",
        escape_filter_str(key),
        escape_filter_str(value),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expr::parse_and_compile;

    #[test]
    fn parses_gff3_gtf_vcf_flags_and_merges_duplicates() {
        let gff3 = "ID=NC_000001.11:1..248956422;Dbxref=taxon:9606;Name=1;gbkey=Src;mol_type=genomic DNA";
        let pairs = parse_kv_pairs(gff3);
        assert_eq!(pairs.len(), 5);
        assert_eq!(pairs[0], KvPair { key: "ID".into(), value: "NC_000001.11:1..248956422".into() });
        assert_eq!(pairs[4], KvPair { key: "mol_type".into(), value: "genomic DNA".into() });
        assert!(is_kv_cell(gff3, None));

        let gtf = r#"gene_id "ENSG00000223972"; gene_name "DDX11L1"; exon_number 1;"#;
        let gtf_pairs = parse_kv_pairs(gtf);
        assert_eq!(
            gtf_pairs,
            vec![
                KvPair { key: "gene_id".into(), value: "ENSG00000223972".into() },
                KvPair { key: "gene_name".into(), value: "DDX11L1".into() },
                KvPair { key: "exon_number".into(), value: "1".into() },
            ]
        );
        assert!(is_kv_cell(gtf, None));

        let vcf = "AC=2;AF=0.01;DB;SOMATIC";
        let vcf_pairs = parse_kv_pairs(vcf);
        assert_eq!(
            vcf_pairs,
            vec![
                KvPair { key: "AC".into(), value: "2".into() },
                KvPair { key: "AF".into(), value: "0.01".into() },
                KvPair { key: "DB".into(), value: "true".into() },
                KvPair { key: "SOMATIC".into(), value: "true".into() },
            ]
        );

        let dup = "Tag=a;ID=1;Tag=b;Tag=c";
        assert_eq!(parse_kv_pairs(dup).len(), 4);
        assert_eq!(
            parse_kv_merged(dup),
            vec![
                KvPair { key: "Tag".into(), value: "a,b,c".into() },
                KvPair { key: "ID".into(), value: "1".into() },
            ]
        );
    }

    #[test]
    fn rejects_non_kv_prose_and_single_pair_without_kv_col_name() {
        assert!(parse_kv_pairs("just some plain prose text").is_empty());
        assert!(parse_kv_pairs("The quick brown fox; jumps over the lazy dog").is_empty());
        assert!(parse_kv_pairs("rs1;rs2;rs3").is_empty());
        assert!(parse_kv_pairs(".").is_empty());
        assert!(parse_kv_pairs("").is_empty());

        // Single pair: only considered KV if column name is a known KV column
        assert!(!is_kv_cell("ID=1", Some("gene")));
        assert!(!is_kv_cell("ID=1", None));
        assert!(is_kv_cell("ID=1", Some("attributes")));
        assert!(is_kv_cell("AF=0.01", Some("INFO")));
        assert!(is_kv_cell("tag=x", Some("tags")));
    }

    #[test]
    fn discovers_keys_sorted_by_row_count_desc_then_first_seen() {
        let table = DataTable::from_owned(
            Some(vec!["attributes".into()]),
            vec![
                vec!["ID=1;Name=a;Tag=x;Tag=y".into()],
                vec!["Name=b;ID=2;Dbxref=9606".into()],
                vec!["Name=c".into()],
            ],
            b'\t',
            None,
        );
        let rows = vec![0, 1, 2];
        // Name appears in 3 rows, ID in 2 rows, Tag in 1 row (seen first), Dbxref in 1 row (seen later).
        assert_eq!(
            discover_kv_keys(&table, &rows, 0, None),
            vec!["Name", "ID", "Tag", "Dbxref"]
        );
        // With sample_limit = 1, only row 0 is scanned -> ID, Name, Tag
        assert_eq!(
            discover_kv_keys(&table, &rows, 0, Some(1)),
            vec!["ID", "Name", "Tag"]
        );
    }

    #[test]
    fn large_vcf_key_discovery_matches_serial_order_at_every_thread_count() {
        let mut input = String::from(
            "##fileformat=VCFv4.3\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n",
        );
        use std::fmt::Write as _;
        for i in 0..8_192 {
            let info = match i {
                0 => "Zulu;Alpha;1KG_AF=0.1;Zulu".to_string(),
                1..6_144 => format!("noise{i}=1;n2_{i}=2;n3_{i}=3"),
                6_144..8_191 => format!("noise{i}=1;n2_{i}=2;n3_{i}=3;1KG_AF=0.2;1KG_AF=0.3"),
                _ => "Alpha;Zulu".to_string(),
            };
            writeln!(input, "chr1\t{}\t.\tA\tG\t.\tPASS\t{info}", i + 1).unwrap();
        }
        let table = DataTable::from_reader_auto(
            input.as_bytes(),
            false,
            crate::table::LoadOptions::default(),
        )
        .unwrap();
        let rows: Vec<u32> = (0..table.num_rows() as u32).collect();
        let dialect = infer_kv_dialect(&table, &rows, 7).unwrap();
        assert_eq!(dialect, KvDialect::Standard { allow_bare_flags: true });
        let serial: Vec<_> = discover_kv_key_summaries_with_dialect(&table, &rows, 7, None, dialect)
            .into_iter()
            .map(|summary| (summary.key, summary.row_count))
            .collect();
        let capped: Vec<_> = serial
            .iter()
            .filter(|(key, _)| matches!(key.as_str(), "Zulu" | "Alpha" | "1KG_AF"))
            .cloned()
            .collect();
        assert_eq!(capped, [("1KG_AF".into(), 2_048), ("Zulu".into(), 2), ("Alpha".into(), 2)]);

        for threads in [1, 2, 4] {
            let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
            let keys = pool.install(|| {
                discover_kv_keys_bounded_with_dialect(&table, &rows, 7, None, dialect, Some(3))
            });
            assert_eq!(keys, ["1KG_AF", "Zulu", "Alpha"], "{threads} threads");
            pool.install(|| {
                assert_eq!(discover_kv_key_counts(&table, &rows, 7, dialect, Some(3)), capped);
                assert_eq!(discover_kv_key_counts(&table, &rows, 7, dialect, None), serial);
            });
        }
    }

    #[test]
    fn build_kv_filter_expr_compiles_and_evaluates_for_gff3_gtf_and_vcf() {
        let table = DataTable::from_owned(
            Some(vec!["attributes".into()]),
            vec![
                vec!["ID=NC_000001.11:1..248956422;Dbxref=taxon:9606;Name=1;gbkey=Src;mol_type=genomic DNA".into()],
                vec!["ID=NC_000001.11:100..200;Name=10;gbkey=Gene;mol_type=mRNA".into()],
                vec![r#"gene_id "ENSG00000223972"; gene_name "DDX11L1";"#.into()],
                vec!["AC=2;AF=0.01;DB".into()],
                vec!["AC=4;AF=0.05;DB=false".into()],
            ],
            b'\t',
            None,
        );
        let rows: Vec<u32> = (0..5).collect();

        // GFF3 exact value with dots and colons
        let e_id = build_kv_filter_expr("$attributes", "ID", "NC_000001.11:1..248956422", false);
        let m_id = parse_and_compile(&e_id, &table, &[0])
            .unwrap()
            .filter_rows_parallel(&table, &rows);
        assert_eq!(m_id, vec![0]);

        // GFF3 value "1" must not match "10"
        let e_name = build_kv_filter_expr("$attributes", "Name", "1", false);
        let m_name = parse_and_compile(&e_name, &table, &[0])
            .unwrap()
            .filter_rows_parallel(&table, &rows);
        assert_eq!(m_name, vec![0]);

        // GFF3 value with space
        let e_mol = build_kv_filter_expr("$attributes", "mol_type", "genomic DNA", false);
        let m_mol = parse_and_compile(&e_mol, &table, &[0])
            .unwrap()
            .filter_rows_parallel(&table, &rows);
        assert_eq!(m_mol, vec![0]);

        // GTF quoted value
        let e_gtf = build_kv_filter_expr("$attributes", "gene_name", "DDX11L1", false);
        let m_gtf = parse_and_compile(&e_gtf, &table, &[0])
            .unwrap()
            .filter_rows_parallel(&table, &rows);
        assert_eq!(m_gtf, vec![2]);

        // VCF bare flag DB == true matches row 3, NOT row 4 (DB=false)
        let e_flag = build_kv_filter_expr("$attributes", "DB", "true", false);
        let m_flag = parse_and_compile(&e_flag, &table, &[0])
            .unwrap()
            .filter_rows_parallel(&table, &rows);
        assert_eq!(m_flag, vec![3]);

        // Exclude mode
        let e_excl = build_kv_filter_expr("$attributes", "DB", "true", true);
        let m_excl = parse_and_compile(&e_excl, &table, &[0])
            .unwrap()
            .filter_rows_parallel(&table, &rows);
        assert_eq!(m_excl, vec![0, 1, 2, 4]);
    }

    #[test]
    fn quote_aware_gtf_semicolons_equals_unmatched_quotes_and_prose_rejection() {
        // Quoted semicolon & escaped quote inside GTF value
        let gtf_semi = r#"gene_id "ENSG1"; product "ATPase; subunit \"A\""; description "p=0.05";"#;
        let pairs = parse_kv_pairs(gtf_semi);
        assert_eq!(
            pairs,
            vec![
                KvPair { key: "gene_id".into(), value: "ENSG1".into() },
                KvPair { key: "product".into(), value: r#"ATPase; subunit \"A\""#.into() },
                KvPair { key: "description".into(), value: "p=0.05".into() },
            ]
        );
        assert!(is_kv_cell(gtf_semi, None));

        // Unmatched quotes in unquoted GTF values must be rejected
        assert!(parse_kv_pairs(r#"gene_id "ENSG1"#).is_empty());
        assert!(parse_kv_pairs(r#"gene_id ENSG1""#).is_empty());

        // Keys starting with a digit must be rejected
        assert!(parse_kv_pairs("1bad=foo;good=bar").is_empty());
        assert!(parse_kv_pairs("123 abc; 456 def").is_empty());

        // Prose false positives rejected in is_kv_cell
        assert!(!is_kv_cell("not tested", Some("info")));
        assert!(!is_kv_cell("TP53 missense; EGFR amp", None));
        assert!(!is_kv_cell("chr1 100; chr2 200", Some("attributes")));
        // Valid GTF with at least one quoted value passes
        assert!(is_kv_cell(r#"gene_id "ENSG1"; exon_number 1;"#, None));
        assert!(is_kv_cell(r#"gene_id "ENSG1""#, Some("attributes")));

        // build_kv_filter_expr must not match mismatched quotes like Name=foo" or Name "foo
        let table = DataTable::from_owned(
            Some(vec!["attributes".into()]),
            vec![
                vec!["Name=foo".into()],
                vec![r#"Name "foo""#.into()],
                vec!["Name foo".into()],
                vec![r#"Name=foo""#.into()],
                vec![r#"Name "foo"#.into()],
                vec![r#"Name foo""#.into()],
            ],
            b'\t',
            None,
        );
        let rows: Vec<u32> = (0..6).collect();
        let expr = build_kv_filter_expr("$attributes", "Name", "foo", false);
        let matched = parse_and_compile(&expr, &table, &[0])
            .unwrap()
            .filter_rows_parallel(&table, &rows);
        assert_eq!(matched, vec![0, 1, 2]);
    }

    #[test]
    fn escape_aware_gtf_quotes_and_key_eq_unmatched_quote_safety() {
        // Escaped trailing quote without a real closing quote must be rejected
        assert!(parse_kv_pairs(r#"gene_id "foo\""#).is_empty());
        assert!(!is_kv_cell(r#"gene_id "foo\""#, Some("attributes")));

        // Escaped backslash immediately before a real closing quote is valid
        assert_eq!(
            parse_kv_pairs(r#"gene_id "foo\\"; gene_name "bar";"#),
            vec![
                KvPair { key: "gene_id".into(), value: r#"foo\\"#.into() },
                KvPair { key: "gene_name".into(), value: "bar".into() },
            ]
        );

        // Prose with multiple quoted substrings inside one segment must be rejected
        assert!(
            parse_kv_pairs(r#"See "Table 1" and "Figure 2"; Read "Section 3" and "Section 4""#)
                .is_empty()
        );
        assert!(
            !is_kv_cell(
                r#"See "Table 1" and "Figure 2"; Read "Section 3" and "Section 4""#,
                None
            )
        );

        // GFF3 key=value containing an unmatched inch mark `"` must not swallow `;Name=foo`
        let gff_inch = r#"ID=1;Note=5" overhang;Name=foo"#;
        assert_eq!(
            parse_kv_pairs(gff_inch),
            vec![
                KvPair { key: "ID".into(), value: "1".into() },
                KvPair { key: "Note".into(), value: r#"5" overhang"#.into() },
                KvPair { key: "Name".into(), value: "foo".into() },
            ]
        );

        // GFF3 key=value with space before an unmatched `"` must also not enter GTF quote mode
        let gff_space_quote = r#"ID=1;Note=a "5 inch;Name=foo"#;
        assert_eq!(
            parse_kv_pairs(gff_space_quote),
            vec![
                KvPair { key: "ID".into(), value: "1".into() },
                KvPair { key: "Note".into(), value: r#"a "5 inch"#.into() },
                KvPair { key: "Name".into(), value: "foo".into() },
            ]
        );
    }

    #[test]
    fn build_kv_filter_expr_empty_value_does_not_match_vcf_flags() {
        let t = DataTable::from_reader(
            b"info\nNOTE=;ID=1\nNOTE \"\";ID=2\nNOTE ;ID=3\nNOTE;ID=4\nNOTE=abc;ID=5\n".as_slice(),
            false,
            crate::table::LoadOptions::default(),
        )
        .unwrap();
        let expr = build_kv_filter_expr("$info", "NOTE", "", false);
        let compiled = parse_and_compile(&expr, &t, &[0]).unwrap();
        let matches: Vec<usize> = (0..t.num_rows())
            .filter(|&r| compiled.eval_row(&t, r))
            .collect();
        // Matches `NOTE=;ID=1` (row 0) and `NOTE "";ID=2` (row 1),
        // NOT `NOTE ;ID=3`, `NOTE;ID=4`, or `NOTE=abc;ID=5`.
        assert_eq!(matches, vec![0, 1], "expr was: {expr}");
    }

    #[test]
    fn vcf_pure_bare_flags_with_flags_and_ordinary_text_rejected() {
        // R3: standalone VCF flags parsed when allow_bare_flags == true, "." excluded
        assert_eq!(
            parse_kv_pairs_with_flags("SOMATIC", true),
            vec![KvPair {
                key: "SOMATIC".into(),
                value: "true".into(),
            }]
        );
        assert_eq!(
            parse_kv_pairs_with_flags("SOMATIC;DB", true),
            vec![
                KvPair {
                    key: "SOMATIC".into(),
                    value: "true".into(),
                },
                KvPair {
                    key: "DB".into(),
                    value: "true".into(),
                },
            ]
        );
        assert!(parse_kv_pairs_with_flags(".", true).is_empty());

        // Ordinary text is still rejected by default parse_kv_pairs and is_kv_cell
        assert!(parse_kv_pairs("TP53").is_empty());
        assert!(parse_kv_pairs("SOMATIC").is_empty());
        assert!(!is_kv_cell("TP53", Some("gene")));
        assert!(!is_kv_cell("TP53", Some("INFO")));
        assert!(!is_kv_cell("SOMATIC", Some("INFO")));
    }

    #[test]
    fn build_kv_filter_expr_emits_has_kv_and_ignores_semicolons_in_quoted_values() {
        let e = build_kv_filter_expr("$attributes", "gene_id", "TP53", false);
        assert_eq!(e, r#"has_kv($attributes, "gene_id", "TP53")"#);
        let e_excl = build_kv_filter_expr("$attributes", "gene_id", "TP53", true);
        assert_eq!(e_excl, r#"!has_kv($attributes, "gene_id", "TP53")"#);

        // R5 adversarial case: semicolon + fake key/val inside a quoted GTF value
        let table = DataTable::from_owned(
            Some(vec!["attributes".into()]),
            vec![
                vec![r#"gene_id "TP53"; description "tumor suppressor";"#.into()],
                vec![r#"description "x; gene_id TP53; y"; gene_id "EGFR";"#.into()],
            ],
            b'\t',
            None,
        );
        let compiled = parse_and_compile(&e, &table, &[0]).unwrap();
        assert_eq!(compiled.filter_rows_parallel(&table, &[0, 1]), vec![0]);

        let compiled_excl = parse_and_compile(&e_excl, &table, &[0]).unwrap();
        assert_eq!(compiled_excl.filter_rows_parallel(&table, &[0, 1]), vec![1]);
    }

    #[test]
    fn f04_vcf_1000g_reserved_key_parses_in_vcf_context_only() {
        // VCF 4.2 §1.4.1 reserved key `1000G` must not blank out the whole INFO cell.
        assert_eq!(
            parse_kv_pairs_with_flags("DP=10;1000G", true),
            vec![
                KvPair {
                    key: "DP".into(),
                    value: "10".into(),
                },
                KvPair {
                    key: "1000G".into(),
                    value: "true".into(),
                },
            ]
        );
        assert_eq!(
            parse_kv_pairs_with_flags("1000G", true),
            vec![KvPair {
                key: "1000G".into(),
                value: "true".into(),
            }]
        );
        // Non-VCF default context stays conservative.
        assert!(parse_kv_pairs("1bad=foo;good=bar").is_empty());
        assert!(parse_kv_pairs("1000G").is_empty());

        // VCF 4.2 "1000G" inside a multi-token INFO string parses even without allow_bare_flags
        // (e.g., VCF-derived TSV loaded without native VCF header).
        assert!(is_kv_cell("DP=10;1000G", Some("INFO")));
        assert_eq!(
            parse_kv_pairs("DP=10;1000G"),
            vec![
                KvPair {
                    key: "DP".into(),
                    value: "10".into(),
                },
                KvPair {
                    key: "1000G".into(),
                    value: "true".into(),
                },
            ]
        );
        // Duplicate key where a later occurrence is empty must not leave a trailing comma.
        assert_eq!(
            parse_kv_merged("Tag=a;Tag="),
            vec![KvPair {
                key: "Tag".into(),
                value: "a".into(),
            }]
        );
    }

    #[test]
    fn smart_kv_dialect_inference_handles_dbxref_and_rejects_false_positives() {
        let raw = "Dbxref\tcomma_eq\turl\tcoords\thgvs\ttime\tnote\tplain\n\
                   GeneID:54884,GenBank:NP_060220.3,HGNC:HGNC:25991,MIM:617597\ta=1,b=2\thttps://example.com,http://foo.org\tchr1:100-200,chr2:300-400\tNM_001.1:c.123A>G,NM_002.1:c.456C>T\t12:30:00\tNote: see fig 1\tEGFR\n\
                   Ensembl:ENST00000369535.5,GeneID:4893,HGNC:HGNC:7989\ta=3,b=4\thttps://ncbi.nlm.nih.gov\tchr7:550-900\tNM_003.2:p.Leu858Arg\t09:15:45\tWarning: low depth\tALK\n";
        let table =
            DataTable::from_reader(raw.as_bytes(), false, crate::table::LoadOptions::default())
                .unwrap();
        let rows = [0u32, 1u32];

        // 1. GFF3 Dbxref auto-inferred as `,:`, preserving `HGNC:25991` after first `:`!
        let dbxref_d = infer_kv_dialect(&table, &rows, 0);
        assert_eq!(
            dbxref_d,
            Some(KvDialect::Delimited {
                pair_sep: b',',
                kv_sep: b':',
            })
        );
        let parsed = parse_kv_pairs_with_dialect(&table.cell(0, 0), dbxref_d.unwrap());
        assert_eq!(
            parsed,
            vec![
                KvPair { key: "GeneID".into(), value: "54884".into() },
                KvPair { key: "GenBank".into(), value: "NP_060220.3".into() },
                KvPair { key: "HGNC".into(), value: "HGNC:25991".into() },
                KvPair { key: "MIM".into(), value: "617597".into() },
            ]
        );

        // 2. Comma-equals (`a=1,b=2`) auto-inferred as `,=` (not misread as single `a -> "1,b=2"`!)
        assert_eq!(
            infer_kv_dialect(&table, &rows, 1),
            Some(KvDialect::Delimited {
                pair_sep: b',',
                kv_sep: b'=',
            })
        );

        // 3. Anti-false-positive guards: URL, genomic coords, HGVS, timestamps, prose, plain text -> None!
        assert_eq!(infer_kv_dialect(&table, &rows, 2), None, "URL must not infer KV");
        assert_eq!(infer_kv_dialect(&table, &rows, 3), None, "genomic coords must not infer KV");
        assert_eq!(infer_kv_dialect(&table, &rows, 4), None, "HGVS must not infer KV");
        assert_eq!(infer_kv_dialect(&table, &rows, 5), None, "timestamp must not infer KV");
        assert_eq!(infer_kv_dialect(&table, &rows, 6), None, "prose note must not infer KV");
        assert_eq!(infer_kv_dialect(&table, &rows, 7), None, "plain gene must not infer KV");

        // 4. `parse_unpack_sep` validation & round-trip escapes (`\t`, `\s`, `\\`)
        assert_eq!(parse_unpack_sep(",:"), Ok((b',', b':')));
        assert_eq!(parse_unpack_sep("\\t="), Ok((b'\t', b'=')));
        assert_eq!(parse_unpack_sep("\\s="), Ok((b' ', b'=')));
        assert_eq!(format_sep_pair(b' ', b'='), "\\s=");
        assert_eq!(format_sep_pair(b'\\', b't'), "\\\\t");
        assert_eq!(parse_unpack_sep("\\\\t"), Ok((b'\\', b't')));
        assert!(parse_unpack_sep("::").is_err());
        assert!(parse_unpack_sep(":").is_err());
        assert!(parse_unpack_sep(",:=").is_err());
    }

    #[test]
    fn r1_delimited_quotes_and_anti_false_positive_guards() {
        use crate::table::BioFormat;
        // C2: literal internal quote or unclosed quote must not swallow subsequent KV pairs,
        // while balanced quoted values containing `pair_sep` stay intact.
        let d_ceq = KvDialect::Delimited {
            pair_sep: b',',
            kv_sep: b'=',
        };
        assert_eq!(
            parse_kv_pairs_with_dialect(r#"a=5"prime,b=2"#, d_ceq),
            vec![
                KvPair { key: "a".into(), value: r#"5"prime"#.into() },
                KvPair { key: "b".into(), value: "2".into() },
            ]
        );
        assert_eq!(
            parse_kv_pairs_with_dialect(r#"a="unclosed,b=2"#, d_ceq),
            vec![
                KvPair { key: "a".into(), value: r#""unclosed"#.into() },
                KvPair { key: "b".into(), value: "2".into() },
            ]
        );
        assert_eq!(
            parse_kv_pairs_with_dialect(r#"a="1,2",b=3"#, d_ceq),
            vec![
                KvPair { key: "a".into(), value: "1,2".into() },
                KvPair { key: "b".into(), value: "3".into() },
            ]
        );

        // H3: stranded intervals (`(-)`), single-point coords, CPRA variant IDs, gene-prefixed HGVS,
        // and majority-interval columns must NOT be misclassified as colon-KV.
        assert_eq!(
            infer_kv_dialect_from_samples(
                &[
                    "chr1:100-200(-),chr2:300-400(+)".into(),
                    "chrX:500-600(-),chrY:700-800(.)".into(),
                ],
                Some("loci"),
                BioFormat::Standard
            ),
            None
        );
        assert_eq!(
            infer_kv_dialect_from_samples(
                &["chr1:12345,chr2:67890".into(), "chr1:12345:A:G,chr2:999:C:T".into()],
                Some("variants"),
                BioFormat::Standard
            ),
            None
        );
        assert_eq!(
            infer_kv_dialect_from_samples(
                &[
                    "TP53:p.Arg175His,BRCA1:c.68_69del".into(),
                    "EGFR:p.Leu858Arg,KRAS:c.35G>A".into(),
                ],
                Some("hgvs"),
                BioFormat::Standard
            ),
            None
        );

        // H3: Base64 / spreadsheet formulas must not falsely trigger Standard KV.
        assert_eq!(
            infer_kv_dialect_from_samples(
                &["dGVzdA==".into(), "YWJjZA==".into(), "Zm9v=".into()],
                Some("token"),
                BioFormat::Standard
            ),
            None
        );

        // H3: 1 stray `;` or `=` row must not hijack 19 `,=` or `,:` rows.
        let mut comma_eq_rows: Vec<String> = (0..19).map(|i| format!("a={i},b={}", i + 1)).collect();
        comma_eq_rows.push("note=x;y=1".into());
        assert_eq!(
            infer_kv_dialect_from_samples(&comma_eq_rows, Some("params"), BioFormat::Standard),
            Some(KvDialect::Delimited {
                pair_sep: b',',
                kv_sep: b'=',
            })
        );

        let mut colon_rows: Vec<String> = (0..19).map(|i| format!("k1:{i},k2:{}", i + 1)).collect();
        colon_rows.push("misc=note".into());
        assert_eq!(
            infer_kv_dialect_from_samples(&colon_rows, Some("tags"), BioFormat::Standard),
            Some(KvDialect::Delimited {
                pair_sep: b',',
                kv_sep: b':',
            })
        );

        // H3: Single-entry known colon-KV column with >= 80% valid cells still infers `,:`.
        let mut mostly_single_dbxref: Vec<String> = (0..9).map(|i| format!("GeneID:{i}")).collect();
        mostly_single_dbxref.push("unknown_text".into());
        assert_eq!(
            infer_kv_dialect_from_samples(&mostly_single_dbxref, Some("Dbxref"), BioFormat::Standard),
            Some(KvDialect::Delimited {
                pair_sep: b',',
                kv_sep: b':',
            })
        );

        // R2-A #2a: 1 stray comma row must NOT hijack `;:` or `|=` columns via first-match!
        let mut semi_colon_rows: Vec<String> = (0..19)
            .map(|i| format!("gene:G{i};effect:missense"))
            .collect();
        semi_colon_rows.push("gene:BRCA1;note:see_a,ref:123".into());
        assert_eq!(
            infer_kv_dialect_from_samples(&semi_colon_rows, Some("ann"), BioFormat::Standard),
            Some(KvDialect::Delimited {
                pair_sep: b';',
                kv_sep: b':',
            })
        );
        let mut pipe_eq_rows: Vec<String> = (0..19).map(|i| format!("a={i}|b={}", i + 1)).collect();
        pipe_eq_rows.push("a=1,b=2".into());
        assert_eq!(
            infer_kv_dialect_from_samples(&pipe_eq_rows, Some("params"), BioFormat::Standard),
            Some(KvDialect::Delimited {
                pair_sep: b'|',
                kv_sep: b'=',
            })
        );

        // R2-A #2b: 1 dirty row (`note=hello, world`) must NOT let Standard hijack `,=`!
        let mut dirty_comma_eq: Vec<String> = (0..19).map(|i| format!("a={i},b={}", i + 1)).collect();
        dirty_comma_eq.push("note=hello, world".into());
        assert_eq!(
            infer_kv_dialect_from_samples(&dirty_comma_eq, Some("tags"), BioFormat::Standard),
            Some(KvDialect::Delimited {
                pair_sep: b',',
                kv_sep: b'=',
            })
        );

        // R2-A #6: Whitespace `kv_sep` (`\s`, `\t`) preserves quoted pair_sep & empty values!
        assert_eq!(
            parse_kv_pairs_with_dialect(
                r#"a "1;2"; b "3;4""#,
                KvDialect::Delimited {
                    pair_sep: b';',
                    kv_sep: b' ',
                }
            ),
            vec![
                KvPair { key: "a".into(), value: "1;2".into() },
                KvPair { key: "b".into(), value: "3;4".into() },
            ]
        );
        assert_eq!(
            parse_kv_pairs_with_dialect(
                "a\t;b\t2",
                KvDialect::Delimited {
                    pair_sep: b';',
                    kv_sep: b'\t',
                }
            ),
            vec![
                KvPair { key: "a".into(), value: "".into() },
                KvPair { key: "b".into(), value: "2".into() },
            ]
        );

        // R1-A MEDIUM-2: VCF dropped trailing fields (`./.`) omit absent keys; interior empty stays aligned.
        assert_eq!(
            parse_vcf_sample_pairs("GT:AD:DP", "./."),
            vec![KvPair { key: "GT".into(), value: "./.".into() }]
        );
        assert_eq!(
            parse_vcf_sample_pairs("GT:AD:DP", "0/1::20"),
            vec![
                KvPair { key: "GT".into(), value: "0/1".into() },
                KvPair { key: "AD".into(), value: "".into() },
                KvPair { key: "DP".into(), value: "20".into() },
            ]
        );
        assert_eq!(
            parse_vcf_sample_pairs("GT::DP", "0/1:ignored:20"),
            vec![
                KvPair { key: "GT".into(), value: "0/1".into() },
                KvPair { key: "DP".into(), value: "20".into() },
            ]
        );

        // R1-A MEDIUM-3: Sparse VCF sample with `.` in rows 0..205 still infers `VcfSampleFormat`.
        let mut vcf_txt = String::from(
            "##fileformat=VCFv4.3\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tS1\n",
        );
        for i in 1..=205 {
            vcf_txt.push_str(&format!("chr1\t{i}\t.\tA\tG\t50\tPASS\t.\tGT:DP\t.\n"));
        }
        vcf_txt.push_str("chr1\t206\t.\tA\tG\t50\tPASS\t.\tGT:DP\t0/1:30\n");
        let sparse_vcf = DataTable::from_reader_auto(
            vcf_txt.as_bytes(),
            false,
            crate::table::LoadOptions::default(),
        )
        .unwrap();
        let all_rows: Vec<u32> = (0..sparse_vcf.num_rows() as u32).collect();
        assert_eq!(
            infer_kv_dialect(&sparse_vcf, &all_rows, 9),
            Some(KvDialect::VcfSampleFormat { format_col: 8 })
        );
    }
}
