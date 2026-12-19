//! ViTab — fast Vim-inspired terminal & CLI tabular data explorer for TSV, CSV, GFF/GTF, VCF,
//! BED/peak, compressed (`.gz`/BGZF/Zstd/Bzip2), and Excel workbooks.
//!
//! # Architecture
//! - [`compress`]: Magic-byte compression detection, bounded decompression (4 GiB default bomb guard),
//!   parallel BGZF block inflate, and streaming decoders.
//! - [`table`]: Zero-copy `Arc<String>` arena-backed [`table::DataTable`], compact [`table::PackedCol`]
//!   derived columns, and lazy cached numeric columns.
//! - [`expr`]: Filter expression parser, validator, and compiler with Aho-Corasick multi-needle
//!   substring matching and `@file:$col` external value sets.
//! - [`kv`]: Dialect-aware key-value parser (GFF3/GTF/VCF INFO/delimited) and parallel key discovery.
//! - [`ops`]: Non-destructive [`ops::TableView`], incremental sort/drilldown, column cut/clean/unpack,
//!   and CLI pipeline execution.
//! - [`summary`]: Parallel single-column statistics, frequency tables, histograms, and group-by aggregations.
//! - [`writer`] / [`excel`]: Atomic delimited/gzip/pretty/Markdown/XLSX exporters.
//! - [`tui`]: Vim-keybound interactive TUI with modals, live completion, and Ex command engine.

pub mod analysis;
pub mod cli;
pub mod bounded_filter;
pub mod command;
pub mod compress;
pub mod excel;
pub mod file_diff;
pub mod filetype;
pub mod expr;
pub mod kv;
pub mod meta;
mod ordered_number;
pub mod ops;
mod sam;
pub mod summary;
pub mod table;
pub mod tui;
mod vcf_filter;
pub mod writer;

/// Quotes `s` for safe POSIX single-quoted shell reuse (e.g. `:cli` pipeline export).
pub fn shell_quote_arg(s: &str) -> String {
    if !s.is_empty()
        && s.bytes().all(|b| {
            b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b':' | b',')
        })
    {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for ch in s.chars() {
        if ch == '\'' {
            out.push_str("'\"'\"'");
        } else {
            out.push(ch);
        }
    }
    out.push('\'');
    out
}

const DID_YOU_MEAN_MAX_CANDIDATES: usize = 2_048;
const DID_YOU_MEAN_MAX_CHARS: usize = 64;

/// Returns `true` if `ch` is a control character, Unicode BiDi override/isolate, or invisible
/// zero-width marker that can corrupt terminal alignment or spoof adjacent columns.
#[inline]
pub fn is_unsafe_terminal_char(ch: char) -> bool {
    ch.is_control()
        || matches!(
            ch,
            '\u{061c}'
                | '\u{200b}'
                | '\u{200e}'
                | '\u{200f}'
                | '\u{202a}'..='\u{202e}'
                | '\u{2066}'..='\u{2069}'
                | '\u{feff}'
        )
}

/// Escapes control characters, BiDi overrides/isolates, and invisible markers for safe TTY output.
pub fn sanitize_tty_text(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        if is_unsafe_terminal_char(ch) {
            let code = ch as u32;
            if code <= 0xff {
                use std::fmt::Write as _;
                let _ = write!(out, "\\x{code:02x}");
            } else {
                use std::fmt::Write as _;
                let _ = write!(out, "\\u{{{code:x}}}");
            }
        } else {
            out.push(ch);
        }
    }
    out
}

/// Sanitizes a cell value for TSV clipboard export (collapses `\r`, `\n`, `\t` to spaces).
pub fn sanitize_tsv_clipboard_cell(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(' ');
            }
            '\n' | '\t' => out.push(' '),
            c if is_unsafe_terminal_char(c) => {
                use std::fmt::Write as _;
                let code = c as u32;
                if code <= 0xff {
                    let _ = write!(out, "\\x{code:02x}");
                } else {
                    let _ = write!(out, "\\u{{{code:x}}}");
                }
            }
            _ => out.push(ch),
        }
    }
    out
}

/// Sanitizes a cell value for Markdown table export (escapes pipes + preceding backslashes,
/// collapses newlines/tabs, and escapes control/BiDi chars).
pub fn sanitize_md_cell(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    let mut backslash_run = 0usize;
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(' ');
                backslash_run = 0;
            }
            '\n' | '\t' => {
                out.push(' ');
                backslash_run = 0;
            }
            '\\' => {
                out.push('\\');
                backslash_run += 1;
            }
            '|' => {
                for _ in 0..backslash_run {
                    out.push('\\');
                }
                out.push_str("\\|");
                backslash_run = 0;
            }
            c if is_unsafe_terminal_char(c) => {
                use std::fmt::Write as _;
                let code = c as u32;
                if code <= 0xff {
                    let _ = write!(out, "\\x{code:02x}");
                } else {
                    let _ = write!(out, "\\u{{{code:x}}}");
                }
                backslash_run = 0;
            }
            _ => {
                out.push(ch);
                backslash_run = 0;
            }
        }
    }
    out
}

/// Returns the single closest candidate name to `query` for typo diagnostics
/// (case-insensitive exact match first, then bounded char-level Levenshtein).
pub(crate) fn did_you_mean<I, S>(query: &str, candidates: I) -> Option<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    did_you_mean_many(query, candidates, 1).into_iter().next()
}

/// Returns up to `limit` closest candidate names to `query` for typo diagnostics.
///
/// Uses a zero-allocation stack DP buffer (`[usize; 65]`), Unicode char-level
/// case-folded comparison, and hard caps on query/candidate length and scan count
/// so error paths remain sub-millisecond even on wide tables.
pub(crate) fn did_you_mean_many<I, S>(query: &str, candidates: I, limit: usize) -> Vec<String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    if limit == 0 {
        return Vec::new();
    }
    let q_lower = query.to_lowercase();
    let q_chars: Vec<char> = q_lower.chars().collect();
    let q_len = q_chars.len();
    if q_len == 0 || q_len > DID_YOU_MEAN_MAX_CHARS {
        return Vec::new();
    }
    let max_dist = match q_len {
        1 => 0,
        2..=4 => 1,
        5..=8 => 2,
        _ => 3,
    };

    let mut scored: Vec<(usize, u8, usize, String)> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let mut prev2 = [0usize; DID_YOU_MEAN_MAX_CHARS + 1];
    let mut prev = [0usize; DID_YOU_MEAN_MAX_CHARS + 1];
    let mut curr = [0usize; DID_YOU_MEAN_MAX_CHARS + 1];

    for (idx, raw) in candidates.into_iter().enumerate() {
        if idx >= DID_YOU_MEAN_MAX_CANDIDATES {
            break;
        }
        let cand = raw.as_ref();
        if cand.is_empty() || cand == query || !seen.insert(cand.to_string()) {
            continue;
        }
        let c_lower = cand.to_lowercase();
        let c_chars: Vec<char> = c_lower.chars().collect();
        let c_len = c_chars.len();
        if c_len == 0 || c_len > DID_YOU_MEAN_MAX_CHARS {
            continue;
        }
        if q_len.abs_diff(c_len) > max_dist {
            continue;
        }
        if let Some(dist) =
            bounded_damerau(&q_chars, &c_chars, max_dist, &mut prev2, &mut prev, &mut curr)
        {
            let prefix_rank = if c_lower.starts_with(&q_lower) { 0 } else { 1 };
            scored.push((dist, prefix_rank, idx, cand.to_string()));
        }
    }

    scored.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)).then_with(|| a.2.cmp(&b.2)));
    scored.into_iter().take(limit).map(|(_, _, _, s)| s).collect()
}

fn bounded_damerau(
    a: &[char],
    b: &[char],
    max_dist: usize,
    prev2: &mut [usize; DID_YOU_MEAN_MAX_CHARS + 1],
    prev: &mut [usize; DID_YOU_MEAN_MAX_CHARS + 1],
    curr: &mut [usize; DID_YOU_MEAN_MAX_CHARS + 1],
) -> Option<usize> {
    let n = a.len();
    let m = b.len();
    if n.abs_diff(m) > max_dist {
        return None;
    }
    for (j, slot) in prev.iter_mut().enumerate().take(m + 1) {
        *slot = j;
    }
    for (i, &ac) in a.iter().enumerate() {
        let i1 = i + 1;
        curr[0] = i1;
        let mut row_min = i1;
        for (j, &bc) in b.iter().enumerate() {
            let cost = usize::from(ac != bc);
            let del = prev[j + 1] + 1;
            let ins = curr[j] + 1;
            let sub = prev[j] + cost;
            let mut best = del.min(ins).min(sub);
            if i > 0 && j > 0 && ac == b[j - 1] && a[i - 1] == bc {
                best = best.min(prev2[j - 1] + 1);
            }
            curr[j + 1] = best;
            if best < row_min {
                row_min = best;
            }
        }
        if row_min > max_dist {
            return None;
        }
        prev2[..=m].copy_from_slice(&prev[..=m]);
        prev[..=m].copy_from_slice(&curr[..=m]);
    }
    let d = prev[m];
    (d <= max_dist).then_some(d)
}

#[cfg(test)]
mod tests {
    use super::{did_you_mean, did_you_mean_many};

    #[test]
    fn did_you_mean_handles_case_typos_unicode_and_short_queries() {
        let cols = ["seqid", "gene", "ID", "Name", "attributes", "基因名"];
        // Exact case-insensitive match wins even for 2-char and 1-char queries
        assert_eq!(did_you_mean("id", cols).as_deref(), Some("ID"));
        assert_eq!(did_you_mean("Gene", cols).as_deref(), Some("gene"));
        // Typo match
        assert_eq!(did_you_mean("gnee", cols).as_deref(), Some("gene"));
        assert_eq!(did_you_mean("atributes", cols).as_deref(), Some("attributes"));
        // Unicode / CJK char-level edit distance
        assert_eq!(did_you_mean("基因", cols).as_deref(), Some("基因名"));
        // 1-char query only suggests case-only mismatch, never unrelated 1-char names
        assert_eq!(did_you_mean("x", ["a", "b", "c"]), None);
        assert_eq!(did_you_mean("x", ["a", "X", "b"]).as_deref(), Some("X"));
        // Multi-suggestion cap & deterministic order
        let top = did_you_mean_many("gen", ["gene", "gene_id", "gbkey", "gen2"], 2);
        assert_eq!(top, vec!["gene", "gen2"]);
    }
}
