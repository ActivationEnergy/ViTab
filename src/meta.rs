use std::collections::HashMap;

use crate::table::BioFormat;

/// A single structured key-value entry parsed from a file's leading header/comment lines
/// (VCF `##...`, GFF/GTF `#...`, BED `browser`/`track`/`#...`, or TSV/CSV comment preambles).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaEntry {
    pub key: String,
    pub value: String,
    pub raw: String,
}

/// Metadata extracted from a VCF `##INFO=<...>` or `##FORMAT=<...>` header line.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VcfTagMeta {
    pub id: String,
    pub number: Option<String>,
    pub value_type: Option<String>,
    pub description: Option<String>,
    pub(crate) conflicting: bool,
}

impl VcfTagMeta {
    /// Formats a compact human-readable annotation such as `[Integer, 1] Synthetic read depth`.
    pub fn short_annotation(&self) -> String {
        let type_badge = match (self.value_type.as_deref(), self.number.as_deref()) {
            (Some(t), Some(n)) if !t.eq_ignore_ascii_case("Flag") => format!("[{t}, {n}]"),
            (Some(t), _) => format!("[{t}]"),
            (None, Some(n)) => format!("[{n}]"),
            (None, None) => String::new(),
        };
        match (type_badge.is_empty(), self.description.as_deref()) {
            (false, Some(desc)) if !desc.is_empty() => format!("{type_badge} {desc}"),
            (false, _) => type_badge,
            (true, Some(desc)) => desc.to_string(),
            (true, None) => String::new(),
        }
    }
}

/// Indexed lookup dictionary built from VCF `##INFO`, `##FORMAT`, `##FILTER`, and `##ALT`
/// header lines so existing views (`RowDetail`, `:unpack`, `FilterModal`, inspector bar) can
/// display unobtrusive inline descriptions without any VCF-specific UI mode.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VcfHeaderDict {
    pub info: HashMap<String, VcfTagMeta>,
    pub format: HashMap<String, VcfTagMeta>,
    pub filter: HashMap<String, String>,
    pub alt: HashMap<String, String>,
}

impl VcfHeaderDict {
    /// Parses `VcfHeaderDict` from a VCF table's leading `##` meta lines.
    pub fn from_meta_lines(meta_lines: &[String]) -> Self {
        Self::from_lines(meta_lines.iter().map(String::as_str))
    }

    pub(crate) fn from_lines<'a>(meta_lines: impl IntoIterator<Item = &'a str>) -> Self {
        let mut dict = Self::default();
        for raw in meta_lines {
            let trimmed = raw.trim();
            let Some(rest) = trimmed.strip_prefix("##") else {
                continue;
            };
            let Some((raw_tag, raw_val)) = rest.split_once('=') else {
                continue;
            };
            let tag = raw_tag.trim();
            if !["INFO", "FORMAT", "FILTER", "ALT"].iter().any(|name| tag.eq_ignore_ascii_case(name)) {
                continue;
            }
            let val = raw_val.trim();
            let Some(inner) = val.strip_prefix('<').and_then(|s| s.strip_suffix('>')) else {
                continue;
            };
            let attrs = parse_angle_bracket_attrs(inner);
            let Some(id) = find_attr(&attrs, "ID").map(str::to_string) else {
                continue;
            };
            if id.is_empty() {
                continue;
            }
            if tag.eq_ignore_ascii_case("INFO") || tag.eq_ignore_ascii_case("FORMAT") {
                let tags = if tag.eq_ignore_ascii_case("INFO") { &mut dict.info } else { &mut dict.format };
                let number = find_attr(&attrs, "Number").map(str::to_string);
                let value_type = find_attr(&attrs, "Type").map(str::to_string);
                let conflicting = tags.get(&id).is_some_and(|previous| {
                    previous.conflicting || previous.number != number || previous.value_type != value_type
                });
                tags.insert(id.clone(), VcfTagMeta {
                    id,
                    number,
                    value_type,
                    description: find_attr(&attrs, "Description").map(str::to_string),
                    conflicting,
                });
            } else if tag.eq_ignore_ascii_case("FILTER") {
                let desc = find_attr(&attrs, "Description").unwrap_or_default();
                dict.filter.insert(id, desc.to_string());
            } else if tag.eq_ignore_ascii_case("ALT")
                && let Some(desc) = find_attr(&attrs, "Description")
                && !desc.is_empty()
            {
                dict.alt.insert(id, desc.to_string());
            }
        }
        dict
    }

    pub fn is_empty(&self) -> bool {
        self.info.is_empty()
            && self.format.is_empty()
            && self.filter.is_empty()
            && self.alt.is_empty()
    }

    /// Returns compact annotation for a VCF `INFO` key (e.g. `[Integer, 1] Read depth`).
    pub fn describe_info(&self, key: &str) -> Option<String> {
        let s = self.info.get(key)?.short_annotation();
        (!s.is_empty()).then_some(s)
    }

    /// Returns compact annotation for a VCF `FORMAT` key (e.g. `[String, 1] Genotype`).
    pub fn describe_format(&self, key: &str) -> Option<String> {
        let s = self.format.get(key)?.short_annotation();
        (!s.is_empty()).then_some(s)
    }

    /// Returns description for a VCF `FILTER` cell (supports semicolon-joined filters like `LowQual;LowDP`).
    pub fn describe_filter(&self, cell: &str) -> Option<String> {
        let trimmed = cell.trim();
        if trimmed.is_empty() || trimmed == "." {
            return None;
        }
        if trimmed.eq_ignore_ascii_case("PASS") {
            return Some(
                self.filter
                    .get("PASS")
                    .filter(|s| !s.is_empty())
                    .cloned()
                    .unwrap_or_else(|| "All filters passed".to_string()),
            );
        }
        if !trimmed.contains(';') {
            return self.filter.get(trimmed).filter(|s| !s.is_empty()).cloned();
        }
        let mut parts = Vec::new();
        for tok in trimmed.split(';').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(desc) = self.filter.get(tok).filter(|s| !s.is_empty()) {
                parts.push(format!("{tok}: {desc}"));
            }
        }
        (!parts.is_empty()).then(|| parts.join(" · "))
    }
}

/// Parses `key=value` attributes inside VCF `<...>` structured header lines, respecting
/// backslash escapes and double-quoted strings containing commas/equals.
fn parse_angle_bracket_attrs(inner: &str) -> Vec<(String, String)> {
    let bytes = inner.as_bytes();
    let mut out = Vec::new();
    let mut i = 0usize;
    let n = bytes.len();
    while i < n {
        while i < n && (bytes[i] == b',' || bytes[i].is_ascii_whitespace()) {
            i += 1;
        }
        if i >= n {
            break;
        }
        let k_start = i;
        while i < n && bytes[i] != b'=' && bytes[i] != b',' {
            i += 1;
        }
        let key = inner[k_start..i].trim().to_string();
        if i >= n || bytes[i] != b'=' {
            if !key.is_empty() {
                out.push((key, String::new()));
            }
            continue;
        }
        i += 1; // skip '='
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let val = if i < n && bytes[i] == b'"' {
            i += 1;
            let mut s = String::new();
            while i < n {
                if bytes[i] == b'\\' && i + 1 < n {
                    i += 1;
                    let Some(ch) = inner[i..].chars().next() else {
                        break;
                    };
                    s.push(ch);
                    i += ch.len_utf8();
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                let Some(ch) = inner[i..].chars().next() else {
                    break;
                };
                s.push(ch);
                i += ch.len_utf8();
            }
            while i < n && bytes[i] != b',' {
                i += 1;
            }
            s
        } else {
            let v_start = i;
            while i < n && bytes[i] != b',' {
                i += 1;
            }
            inner[v_start..i].trim().to_string()
        };
        if !key.is_empty() {
            out.push((key, val));
        }
    }
    out
}

fn find_attr<'a>(attrs: &'a [(String, String)], name: &str) -> Option<&'a str> {
    attrs
        .iter()
        .find(|(k, _)| k.eq_ignore_ascii_case(name))
        .map(|(_, v)| v.as_str())
}

/// Match a VCF declaration by its ID attribute, including quoted IDs or
/// declarations where ID is not the first attribute.
pub(crate) fn vcf_declares(line: &str, section: &str, id: &str) -> bool {
    let Some((name, value)) = line.strip_prefix("##").and_then(|line| line.split_once('=')) else {
        return false;
    };
    name.trim().eq_ignore_ascii_case(section)
        && value.trim().strip_prefix('<').and_then(|v| v.strip_suffix('>'))
            .is_some_and(|attrs| find_attr(&parse_angle_bracket_attrs(attrs), "ID") == Some(id))
}

fn format_thousands(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::with_capacity(s.len() + s.len() / 3);
    for (idx, ch) in s.chars().rev().enumerate() {
        if idx > 0 && idx % 3 == 0 {
            out.push(',');
        }
        out.push(ch);
    }
    out.chars().rev().collect()
}

fn format_bp_length(len: u64) -> String {
    if len >= 1_000_000 {
        format!("{:.2} Mb ({} bp)", len as f64 / 1_000_000.0, format_thousands(len))
    } else if len >= 1_000 {
        format!("{:.1} kb ({} bp)", len as f64 / 1_000.0, format_thousands(len))
    } else {
        format!("{} bp", format_thousands(len))
    }
}

/// Parses a file's captured leading header/comment lines into clean two-column `(key, value)`
/// entries suitable for the unified File Header modal across VCF, GFF/GTF, BED, and TSV/CSV.
pub fn parse_meta_entries(meta_lines: &[String], bio_format: BioFormat) -> Vec<MetaEntry> {
    meta_lines
        .iter()
        .map(|raw| parse_single_meta_line(raw, bio_format))
        .collect()
}

fn parse_single_meta_line(raw: &str, bio_format: BioFormat) -> MetaEntry {
    let trimmed = raw.trim();
    match bio_format {
        BioFormat::Vcf => {
            if let Some(rest) = trimmed.strip_prefix("##")
                && let Some((k, v)) = rest.split_once('=')
            {
                let key = k.trim().to_string();
                let val_trimmed = v.trim();
                if let Some(inner) = val_trimmed
                    .strip_prefix('<')
                    .and_then(|s| s.strip_suffix('>'))
                {
                    let attrs = parse_angle_bracket_attrs(inner);
                    let formatted = format_vcf_structured_value(&key, &attrs, val_trimmed);
                    return MetaEntry {
                        key,
                        value: formatted,
                        raw: raw.to_string(),
                    };
                }
                return MetaEntry {
                    key,
                    value: val_trimmed.to_string(),
                    raw: raw.to_string(),
                };
            }
            let body = trimmed.trim_start_matches('#').trim();
            MetaEntry {
                key: "#".to_string(),
                value: body.to_string(),
                raw: raw.to_string(),
            }
        }
        BioFormat::Gff => {
            if let Some(rest) = trimmed.strip_prefix("##").or_else(|| trimmed.strip_prefix("#!")) {
                let rest = rest.trim();
                if let Some((k, v)) = rest.split_once(char::is_whitespace) {
                    let key = k.trim();
                    let val = v.trim();
                    if key.eq_ignore_ascii_case("sequence-region") {
                        let toks: Vec<&str> = val.split_whitespace().collect();
                        if toks.len() == 3
                            && let (Ok(s), Ok(e)) = (toks[1].parse::<u64>(), toks[2].parse::<u64>())
                        {
                            return MetaEntry {
                                key: key.to_string(),
                                value: format!(
                                    "{}  {}..{}",
                                    toks[0],
                                    format_thousands(s),
                                    format_thousands(e)
                                ),
                                raw: raw.to_string(),
                            };
                        }
                    }
                    return MetaEntry {
                        key: key.to_string(),
                        value: val.to_string(),
                        raw: raw.to_string(),
                    };
                }
                return MetaEntry {
                    key: if rest.is_empty() { "#".into() } else { rest.to_string() },
                    value: String::new(),
                    raw: raw.to_string(),
                };
            }
            let body = trimmed.trim_start_matches('#').trim();
            MetaEntry {
                key: "#".to_string(),
                value: body.to_string(),
                raw: raw.to_string(),
            }
        }
        BioFormat::Bed | BioFormat::NarrowPeak | BioFormat::BroadPeak | BioFormat::BedGraph => {
            if let Some(rest) = trimmed.strip_prefix("browser")
                && (rest.is_empty() || rest.starts_with(' '))
            {
                return MetaEntry {
                    key: "browser".to_string(),
                    value: rest.trim().to_string(),
                    raw: raw.to_string(),
                };
            }
            if let Some(rest) = trimmed.strip_prefix("track")
                && (rest.is_empty() || rest.starts_with(' '))
            {
                return MetaEntry {
                    key: "track".to_string(),
                    value: rest.trim().to_string(),
                    raw: raw.to_string(),
                };
            }
            let body = trimmed.trim_start_matches('#').trim();
            MetaEntry {
                key: "#".to_string(),
                value: body.to_string(),
                raw: raw.to_string(),
            }
        }
        BioFormat::Sam => {
            let (key, value) = raw.split_once('\t').unwrap_or((raw, ""));
            MetaEntry { key: key.to_string(), value: value.to_string(), raw: raw.to_string() }
        }
        BioFormat::Standard => {
            if let Some(rest) = trimmed.strip_prefix("##") {
                let rest = rest.trim();
                if let Some((k, v)) = rest.split_once('=')
                    && is_clean_meta_key(k.trim())
                {
                    return MetaEntry {
                        key: k.trim().to_string(),
                        value: v.trim().to_string(),
                        raw: raw.to_string(),
                    };
                }
                if let Some((k, v)) = rest.split_once(':')
                    && is_clean_meta_key(k.trim())
                {
                    return MetaEntry {
                        key: k.trim().to_string(),
                        value: v.trim().to_string(),
                        raw: raw.to_string(),
                    };
                }
                return MetaEntry {
                    key: "##".to_string(),
                    value: rest.to_string(),
                    raw: raw.to_string(),
                };
            }
            let body = trimmed.trim_start_matches('#').trim();
            if let Some((k, v)) = body.split_once(':')
                && is_clean_meta_key(k.trim())
                && !v.trim().is_empty()
            {
                return MetaEntry {
                    key: k.trim().to_string(),
                    value: v.trim().to_string(),
                    raw: raw.to_string(),
                };
            }
            MetaEntry {
                key: "#".to_string(),
                value: body.to_string(),
                raw: raw.to_string(),
            }
        }
    }
}

fn is_clean_meta_key(k: &str) -> bool {
    !k.is_empty()
        && k.len() <= 28
        && k.bytes().next().is_some_and(|b| b.is_ascii_alphabetic())
        && k.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b' '))
        && k.split_whitespace().count() <= 2
}

fn format_vcf_structured_value(
    tag: &str,
    attrs: &[(String, String)],
    fallback: &str,
) -> String {
    let id = find_attr(attrs, "ID").unwrap_or("");
    if id.is_empty() {
        return fallback.to_string();
    }
    if tag.eq_ignore_ascii_case("INFO") || tag.eq_ignore_ascii_case("FORMAT") {
        let meta = VcfTagMeta {
            conflicting: false,
            id: id.to_string(),
            number: find_attr(attrs, "Number").map(str::to_string),
            value_type: find_attr(attrs, "Type").map(str::to_string),
            description: find_attr(attrs, "Description").map(str::to_string),
        };
        let ann = meta.short_annotation();
        if ann.is_empty() {
            id.to_string()
        } else {
            format!("{id}  {ann}")
        }
    } else if tag.eq_ignore_ascii_case("FILTER") || tag.eq_ignore_ascii_case("ALT") {
        match find_attr(attrs, "Description") {
            Some(desc) if !desc.is_empty() => format!("{id}  — {desc}"),
            _ => id.to_string(),
        }
    } else if tag.eq_ignore_ascii_case("contig") {
        let mut extras = Vec::new();
        if let Some(len_str) = find_attr(attrs, "length")
            && let Ok(len) = len_str.parse::<u64>()
        {
            extras.push(format_bp_length(len));
        }
        for (k, v) in attrs {
            if !k.eq_ignore_ascii_case("ID")
                && !k.eq_ignore_ascii_case("length")
                && !v.is_empty()
            {
                extras.push(format!("{k}={v}"));
            }
        }
        if extras.is_empty() {
            id.to_string()
        } else {
            format!("{id}  ({})", extras.join(" · "))
        }
    } else {
        let mut parts = vec![id.to_string()];
        for (k, v) in attrs {
            if !k.eq_ignore_ascii_case("ID") && !v.is_empty() {
                parts.push(format!("{k}={v}"));
            }
        }
        parts.join(" · ")
    }
}

/// Formats the compact single-line dim preview banner displayed above the table header
/// when the file has captured leading header/comment lines.
pub fn format_meta_banner_summary(meta_lines: &[String], bio_format: BioFormat) -> String {
    let n = meta_lines.len();
    if n == 0 {
        return String::new();
    }
    let line_word = if n == 1 { "line" } else { "lines" };
    let count = format!("{n} metadata {line_word}");

    if bio_format == BioFormat::Vcf {
        // Fast zero-allocation tag scan (called on every TUI frame at `scroll_offset.0 == 0`).
        let mut fileformat: Option<&str> = None;
        let mut counts: Vec<(&str, usize)> = Vec::new();
        let mut bump = |name: &'static str| {
            if let Some((_, c)) = counts.iter_mut().find(|(k, _)| *k == name) {
                *c += 1;
            } else {
                counts.push((name, 1));
            }
        };
        for raw in meta_lines {
            let trimmed = raw.trim();
            let Some(rest) = trimmed.strip_prefix("##") else {
                continue;
            };
            let Some((raw_tag, raw_val)) = rest.split_once('=') else {
                continue;
            };
            let tag = raw_tag.trim();
            if tag.eq_ignore_ascii_case("fileformat") {
                fileformat = Some(raw_val.trim());
            } else if tag.eq_ignore_ascii_case("INFO") {
                bump("INFO");
            } else if tag.eq_ignore_ascii_case("FORMAT") {
                bump("FORMAT");
            } else if tag.eq_ignore_ascii_case("FILTER") {
                bump("FILTER");
            } else if tag.eq_ignore_ascii_case("contig") {
                bump("contig");
            } else if tag.eq_ignore_ascii_case("ALT") {
                bump("ALT");
            }
        }
        let mut parts = vec![count];
        if let Some(ff) = fileformat {
            parts.push(ff.to_string());
        }
        if !counts.is_empty() {
            let group_str: Vec<String> = counts.iter().map(|(k, c)| format!("{k}({c})")).collect();
            parts.push(group_str.join(" "));
        }
        return parts.join(" · ");
    }

    // Non-VCF banners only preview the first 3 lines — avoid parsing thousands of entries per frame.
    let entries = parse_meta_entries(&meta_lines[..n.min(3)], bio_format);
    let mut preview_parts = Vec::new();
    for e in &entries {
        let item = if e.key == "#" || e.key == "##" {
            e.value.clone()
        } else if e.value.is_empty() {
            e.key.clone()
        } else {
            format!("{} {}", e.key, e.value)
        };
        if !item.is_empty() {
            preview_parts.push(item);
        }
    }
    if preview_parts.is_empty() {
        count
    } else {
        format!("{count} · {}", preview_parts.join(" · "))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_vcf_header_dict_and_meta_entries_cleanly() {
        let lines = vec![
            "##fileformat=VCFv4.3".to_string(),
            "##source=ViTabSyntheticExample".to_string(),
            "##contig=<ID=demo1,length=10000>".to_string(),
            "##FILTER=<ID=LowQual,Description=\"Low quality, < 30\">".to_string(),
            "##INFO=<ID=DP,Number=1,Type=Integer,Description=\"Synthetic read depth\">".to_string(),
            "##INFO=<ID=DB,Number=0,Type=Flag,Description=\"Database flag\">".to_string(),
            "##FORMAT=<ID=GT,Number=1,Type=String,Description=\"Genotype\">".to_string(),
        ];
        let dict = VcfHeaderDict::from_meta_lines(&lines);
        assert_eq!(
            dict.describe_info("DP").as_deref(),
            Some("[Integer, 1] Synthetic read depth")
        );
        assert_eq!(
            dict.describe_info("DB").as_deref(),
            Some("[Flag] Database flag")
        );
        assert_eq!(
            dict.describe_format("GT").as_deref(),
            Some("[String, 1] Genotype")
        );
        assert_eq!(
            dict.describe_filter("LowQual").as_deref(),
            Some("Low quality, < 30")
        );
        assert_eq!(
            dict.describe_filter("PASS").as_deref(),
            Some("All filters passed")
        );

        let entries = parse_meta_entries(&lines, BioFormat::Vcf);
        assert_eq!(entries[0].key, "fileformat");
        assert_eq!(entries[0].value, "VCFv4.3");
        assert_eq!(entries[2].key, "contig");
        assert!(entries[2].value.contains("10.0 kb"), "got: {}", entries[2].value);
        assert_eq!(entries[4].key, "INFO");
        assert!(entries[4].value.starts_with("DP  [Integer, 1]"));

        let summary = format_meta_banner_summary(&lines, BioFormat::Vcf);
        assert!(summary.contains("7 metadata lines") && summary.contains("VCFv4.3") && summary.contains("INFO(2)"));
    }

    #[test]
    fn parses_gff_bed_and_standard_tsv_meta_entries() {
        let gff_lines = vec![
            "##gff-version 3".to_string(),
            "##sequence-region chr1 1 248956422".to_string(),
            "#!genome-build GRCh38.p14".to_string(),
        ];
        let gff_e = parse_meta_entries(&gff_lines, BioFormat::Gff);
        assert_eq!(gff_e[0].key, "gff-version");
        assert_eq!(gff_e[0].value, "3");
        assert_eq!(gff_e[1].value, "chr1  1..248,956,422");
        assert_eq!(gff_e[2].key, "genome-build");
        assert_eq!(gff_e[2].value, "GRCh38.p14");

        let bed_lines = vec![
            "browser position chr7:1-1000".to_string(),
            "track name=\"peaks\" description=\"demo\"".to_string(),
        ];
        let bed_e = parse_meta_entries(&bed_lines, BioFormat::Bed);
        assert_eq!(bed_e[0].key, "browser");
        assert_eq!(bed_e[1].key, "track");

        let tsv_lines = vec![
            "# Program:featureCounts v2.0.1".to_string(),
            "##cohort=batch2".to_string(),
        ];
        let tsv_e = parse_meta_entries(&tsv_lines, BioFormat::Standard);
        assert_eq!(tsv_e[0].key, "Program");
        assert_eq!(tsv_e[0].value, "featureCounts v2.0.1");
        assert_eq!(tsv_e[1].key, "cohort");
        assert_eq!(tsv_e[1].value, "batch2");
    }
}
