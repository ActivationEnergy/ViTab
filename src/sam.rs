//! Text SAM records, strict validation, headless stream probing, and FLAG explanation.
//!
//! Optional tags (column 12+) share one logical table cell (`tags`).

use unicode_width::UnicodeWidthStr;

pub(crate) const FLAG_COL: usize = 1;
pub(crate) const TAGS: usize = 11;
pub(crate) const COLUMNS: [&str; 12] = [
    "QNAME", "FLAG", "RNAME", "POS", "MAPQ", "CIGAR", "RNEXT", "PNEXT", "TLEN", "SEQ", "QUAL",
    "tags",
];

pub(crate) const PAIRED: u16 = 0x1;
pub(crate) const PROPER_PAIR: u16 = 0x2;
pub(crate) const UNMAPPED: u16 = 0x4;
pub(crate) const MATE_UNMAPPED: u16 = 0x8;
pub(crate) const REVERSE: u16 = 0x10;
pub(crate) const MATE_REVERSE: u16 = 0x20;
pub(crate) const READ1: u16 = 0x40;
pub(crate) const READ2: u16 = 0x80;
pub(crate) const SECONDARY: u16 = 0x100;
pub(crate) const QC_FAIL: u16 = 0x200;
pub(crate) const DUPLICATE: u16 = 0x400;
pub(crate) const SUPPLEMENTARY: u16 = 0x800;
pub(crate) const RESERVED_MASK: u16 = 0xF000;

const PAIRING_CONTEXT_BITS: u16 = PROPER_PAIR | MATE_UNMAPPED | MATE_REVERSE | READ1 | READ2;
const MAX_SAM_POS: u32 = 2_147_483_647; // 2^31 - 1
const MAX_SAM_TLEN: i32 = 2_147_483_647;

pub(crate) const HEADLESS_PROBE_MAX_BYTES: usize = 64 * 1024;
pub(crate) const HEADLESS_PROBE_MAX_RECORDS: usize = 20;
pub(crate) const HEADLESS_PROBE_MIN_RECORDS: usize = 2;

/// Single SAM FLAG bit definition (SAMv1 §1.4) shared by filtering, completion, and UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FlagBit {
    pub(crate) mask: u16,
    pub(crate) name: &'static str,
    pub(crate) description: &'static str,
}

pub(crate) const FLAGS: [FlagBit; 12] = [
    FlagBit {
        mask: PAIRED,
        name: "paired",
        description: "Multiple segments in this template",
    },
    FlagBit {
        mask: PROPER_PAIR,
        name: "proper-pair",
        description: "Aligner marks the pair as proper",
    },
    FlagBit {
        mask: UNMAPPED,
        name: "unmapped",
        description: "Current segment is unmapped",
    },
    FlagBit {
        mask: MATE_UNMAPPED,
        name: "mate-unmapped",
        description: "Next segment in this template is unmapped",
    },
    FlagBit {
        mask: REVERSE,
        name: "reverse",
        description: "Sequence is reverse complemented (reverse strand when mapped)",
    },
    FlagBit {
        mask: MATE_REVERSE,
        name: "mate-reverse",
        description: "Next segment's sequence is reverse complemented",
    },
    FlagBit {
        mask: READ1,
        name: "read1",
        description: "First segment in this template",
    },
    FlagBit {
        mask: READ2,
        name: "read2",
        description: "Last segment in this template",
    },
    FlagBit {
        mask: SECONDARY,
        name: "secondary",
        description: "Secondary alignment",
    },
    FlagBit {
        mask: QC_FAIL,
        name: "qc-fail",
        description: "Failed platform/vendor quality checks",
    },
    FlagBit {
        mask: DUPLICATE,
        name: "duplicate",
        description: "Marked as PCR or optical duplicate",
    },
    FlagBit {
        mask: SUPPLEMENTARY,
        name: "supplementary",
        description: "Supplementary alignment",
    },
];

/// Evidence extracted from a strictly validated SAM alignment record.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct RecordEvidence {
    /// True when the record carries positive alignment structure (`RNAME != *`, `POS > 0`,
    /// `CIGAR != *`) or at least one typed optional tag with a non-empty value.
    pub(crate) strong: bool,
}

/// Result of probing a headless byte stream for SAM alignment records.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HeadlessSamProbe {
    /// At least 2 complete valid records in the probe window with at least 1 strong-evidence record.
    Strong,
    /// Valid SAM record(s) found, but insufficient for automatic switching (e.g. single record or
    /// all records lack strong alignment/tag evidence).
    Weak,
    /// Not a valid headless SAM candidate.
    None,
}

pub(crate) fn fields(record: &str) -> impl Iterator<Item = &str> {
    record.splitn(COLUMNS.len(), '\t')
}

pub(crate) fn header(line: &str) -> bool {
    let (kind, body) = line.split_once('\t').unwrap_or((line, ""));
    match kind {
        "@CO" => true,
        "@HD" | "@SQ" | "@RG" | "@PG" => {
            !body.is_empty()
                && body.split('\t').all(|part| {
                    let bytes = part.as_bytes();
                    bytes.len() >= 3
                        && bytes[0].is_ascii_alphabetic()
                        && bytes[1].is_ascii_alphanumeric()
                        && bytes[2] == b':'
                })
        }
        _ => false,
    }
}

pub(crate) fn has_header(bytes: &[u8]) -> bool {
    let bytes = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    let mut saw_structured_header = false;
    let mut saw_header = false;
    for raw in bytes.split(|&byte| byte == b'\n') {
        let Ok(line) = std::str::from_utf8(raw.strip_suffix(b"\r").unwrap_or(raw)) else {
            return false;
        };
        if line.is_empty() {
            continue;
        }
        if !header(line) {
            return saw_header && valid_record(line);
        }
        saw_header = true;
        saw_structured_header |= !line.starts_with("@CO");
    }
    saw_structured_header
}

fn is_ascii_digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

fn is_valid_qname(s: &str) -> bool {
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 254
        && bytes.iter().all(|&b| (0x21..=0x7e).contains(&b) && b != b'@')
}

fn is_valid_rname(s: &str) -> bool {
    if s == "*" {
        return true;
    }
    let bytes = s.as_bytes();
    !bytes.is_empty()
        && bytes[0] != b'*'
        && bytes[0] != b'='
        && bytes.iter().all(|&b| (0x21..=0x7e).contains(&b))
}

fn is_valid_rnext(s: &str) -> bool {
    s == "=" || is_valid_rname(s)
}

/// Parses a SAM CIGAR string, returning `Ok(Some(query_len))` for non-`*` CIGARs (sum of
/// query-consuming ops `M/I/S/=/X`) or `Ok(None)` for `"*"`.
fn parse_cigar_query_len(s: &str) -> Option<Option<usize>> {
    if s == "*" {
        return Some(None);
    }
    if s.is_empty() {
        return None;
    }
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut saw_op = false;
    let mut qlen: usize = 0;
    while i < bytes.len() {
        let mut len: u32 = 0;
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            let digit = u32::from(bytes[i] - b'0');
            len = len.checked_mul(10)?.checked_add(digit)?;
            i += 1;
        }
        if i == start || len == 0 || i >= bytes.len() {
            return None;
        }
        match bytes[i] {
            b'M' | b'I' | b'S' | b'=' | b'X' => {
                qlen = qlen.checked_add(len as usize)?;
            }
            b'D' | b'N' | b'H' | b'P' => {}
            _ => return None,
        }
        saw_op = true;
        i += 1;
    }
    saw_op.then_some(Some(qlen))
}

fn is_valid_tlen(s: &str) -> bool {
    let digits = s.strip_prefix('-').unwrap_or(s);
    if !is_ascii_digits(digits) {
        return false;
    }
    s.parse::<i32>()
        .is_ok_and(|v| (-MAX_SAM_TLEN..=MAX_SAM_TLEN).contains(&v))
}

fn is_valid_seq(s: &str) -> bool {
    s == "*"
        || (!s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphabetic() || b == b'=' || b == b'.'))
}

fn is_valid_qual(s: &str) -> bool {
    s == "*" || (!s.is_empty() && s.bytes().all(|b| (0x21..=0x7e).contains(&b)))
}

fn validate_optional_tag(field: &str) -> Result<bool, &'static str> {
    let mut parts = field.splitn(3, ':');
    let (Some(tag), Some(kind), Some(value)) = (parts.next(), parts.next(), parts.next()) else {
        return Err("optional tag must have TAG:TYPE:VALUE format");
    };
    let tb = tag.as_bytes();
    if tb.len() != 2 || !tb[0].is_ascii_alphabetic() || !tb[1].is_ascii_alphanumeric() {
        return Err("optional tag name must be 2 ASCII alphanumeric characters starting with a letter");
    }
    match kind {
        "A" => {
            let vb = value.as_bytes();
            if vb.len() != 1 || !(0x21..=0x7e).contains(&vb[0]) {
                return Err("optional tag type A must have a single printable character");
            }
            Ok(true)
        }
        "i" => {
            let digits = value
                .strip_prefix('-')
                .or_else(|| value.strip_prefix('+'))
                .unwrap_or(value);
            if !is_ascii_digits(digits) || value.parse::<i64>().is_err() {
                return Err("optional tag type i must be a valid integer");
            }
            Ok(true)
        }
        "f" => {
            if value.is_empty() || !value.parse::<f64>().is_ok_and(f64::is_finite) {
                return Err("optional tag type f must be a finite floating-point number");
            }
            Ok(true)
        }
        "Z" => {
            if !value.bytes().all(|b| (0x20..=0x7e).contains(&b)) {
                return Err("optional tag type Z must contain printable ASCII characters");
            }
            Ok(!value.is_empty())
        }
        "H" => {
            if value.is_empty()
                || !value.len().is_multiple_of(2)
                || !value.bytes().all(|b| b.is_ascii_hexdigit())
            {
                return Err("optional tag type H must be an even-length hex string");
            }
            Ok(true)
        }
        "B" => {
            let mut elems = value.split(',');
            let Some(sub) = elems.next() else {
                return Err("optional tag type B requires a numeric subtype");
            };
            if !matches!(sub, "c" | "C" | "s" | "S" | "i" | "I" | "f") {
                return Err("optional tag type B must start with one of c, C, s, S, i, I, f");
            }
            let parse_signed = |item: &str, min: i64, max: i64| -> bool {
                let digits = item
                    .strip_prefix('-')
                    .or_else(|| item.strip_prefix('+'))
                    .unwrap_or(item);
                is_ascii_digits(digits)
                    && item.parse::<i64>().is_ok_and(|v| (min..=max).contains(&v))
            };
            let parse_unsigned = |item: &str, max: u64| -> bool {
                let digits = item.strip_prefix('+').unwrap_or(item);
                is_ascii_digits(digits)
                    && digits.parse::<u64>().is_ok_and(|v| v <= max)
            };
            let mut count = 0usize;
            for item in elems {
                let ok = match sub {
                    "c" => parse_signed(item, i64::from(i8::MIN), i64::from(i8::MAX)),
                    "C" => parse_unsigned(item, u64::from(u8::MAX)),
                    "s" => parse_signed(item, i64::from(i16::MIN), i64::from(i16::MAX)),
                    "S" => parse_unsigned(item, u64::from(u16::MAX)),
                    "i" => parse_signed(item, i64::from(i32::MIN), i64::from(i32::MAX)),
                    "I" => parse_unsigned(item, u64::from(u32::MAX)),
                    "f" => !item.is_empty() && item.parse::<f64>().is_ok_and(f64::is_finite),
                    _ => false,
                };
                if !ok {
                    return Err("optional tag type B contains an invalid numeric element");
                }
                count += 1;
            }
            Ok(count > 0)
        }
        _ => Err("optional tag type must be one of A, i, f, Z, H, B"),
    }
}

/// Strictly validates a single SAM alignment record per SAMv1 §1.4.
///
/// Errors report the 1-based physical input line number and offending field without
/// printing raw untrusted field contents.
pub(crate) fn validate_record(line: &str, line_no: usize) -> Result<RecordEvidence, String> {
    let mut iter = line.split('\t');
    let qname = iter
        .next()
        .ok_or_else(|| format!("Invalid SAM at line {line_no}: expected at least 11 tab-separated fields"))?;
    let flag = iter
        .next()
        .ok_or_else(|| format!("Invalid SAM at line {line_no}: expected at least 11 tab-separated fields"))?;
    let rname = iter
        .next()
        .ok_or_else(|| format!("Invalid SAM at line {line_no}: expected at least 11 tab-separated fields"))?;
    let pos_str = iter
        .next()
        .ok_or_else(|| format!("Invalid SAM at line {line_no}: expected at least 11 tab-separated fields"))?;
    let mapq = iter
        .next()
        .ok_or_else(|| format!("Invalid SAM at line {line_no}: expected at least 11 tab-separated fields"))?;
    let cigar = iter
        .next()
        .ok_or_else(|| format!("Invalid SAM at line {line_no}: expected at least 11 tab-separated fields"))?;
    let rnext = iter
        .next()
        .ok_or_else(|| format!("Invalid SAM at line {line_no}: expected at least 11 tab-separated fields"))?;
    let pnext = iter
        .next()
        .ok_or_else(|| format!("Invalid SAM at line {line_no}: expected at least 11 tab-separated fields"))?;
    let tlen = iter
        .next()
        .ok_or_else(|| format!("Invalid SAM at line {line_no}: expected at least 11 tab-separated fields"))?;
    let seq = iter
        .next()
        .ok_or_else(|| format!("Invalid SAM at line {line_no}: expected at least 11 tab-separated fields"))?;
    let qual = iter
        .next()
        .ok_or_else(|| format!("Invalid SAM at line {line_no}: expected at least 11 tab-separated fields"))?;

    if !is_valid_qname(qname) {
        return Err(format!(
            "Invalid SAM at line {line_no}: QNAME must be 1–254 printable non-whitespace characters without '@'"
        ));
    }
    if !is_ascii_digits(flag) || flag.parse::<u16>().is_err() {
        return Err(format!("Invalid SAM at line {line_no}: FLAG must be 0–65535"));
    }
    if !is_valid_rname(rname) {
        return Err(format!("Invalid SAM at line {line_no}: invalid RNAME"));
    }
    let pos = if is_ascii_digits(pos_str) {
        pos_str
            .parse::<u32>()
            .ok()
            .filter(|&v| v <= MAX_SAM_POS)
    } else {
        None
    }
    .ok_or_else(|| format!("Invalid SAM at line {line_no}: POS must be 0–{MAX_SAM_POS}"))?;
    if !is_ascii_digits(mapq) || mapq.parse::<u8>().is_err() {
        return Err(format!("Invalid SAM at line {line_no}: MAPQ must be 0–255"));
    }
    let cigar_qlen = parse_cigar_query_len(cigar)
        .ok_or_else(|| format!("Invalid SAM at line {line_no}: invalid CIGAR"))?;
    if !is_valid_rnext(rnext) {
        return Err(format!("Invalid SAM at line {line_no}: invalid RNEXT"));
    }
    if !is_ascii_digits(pnext) || !pnext.parse::<u32>().is_ok_and(|v| v <= MAX_SAM_POS) {
        return Err(format!(
            "Invalid SAM at line {line_no}: PNEXT must be 0–{MAX_SAM_POS}"
        ));
    }
    if !is_valid_tlen(tlen) {
        return Err(format!("Invalid SAM at line {line_no}: invalid TLEN"));
    }
    if !is_valid_seq(seq) {
        return Err(format!("Invalid SAM at line {line_no}: invalid SEQ"));
    }
    if !is_valid_qual(qual) {
        return Err(format!("Invalid SAM at line {line_no}: invalid QUAL"));
    }
    if seq != "*" && qual != "*" && seq.len() != qual.len() {
        return Err(format!(
            "Invalid SAM at line {line_no}: SEQ and QUAL lengths must match"
        ));
    }

    let mut has_strong_tag = false;
    for tag_field in iter {
        match validate_optional_tag(tag_field) {
            Ok(non_empty) => has_strong_tag |= non_empty,
            Err(reason) => return Err(format!("Invalid SAM at line {line_no}: {reason}")),
        }
    }

    let cigar_matches_seq = match cigar_qlen {
        Some(qlen) if seq != "*" => qlen == seq.len(),
        Some(_) => true,
        None => false,
    };
    let strong = (rname != "*" && pos > 0 && cigar_matches_seq) || has_strong_tag;
    Ok(RecordEvidence { strong })
}

pub(crate) fn valid_record(line: &str) -> bool {
    validate_record(line, 1).is_ok()
}

/// Probes an auto-mode stdin byte buffer for headless SAM records within the first 64 KiB
/// (up to 20 complete non-empty physical lines).
///
/// Never guesses from truncated trailing fragments or split UTF-8 codepoints at the 64 KiB
/// boundary; only complete physical lines (or the final line when `is_eof` and within budget)
/// are inspected.
pub(crate) fn probe_headless_sam(bytes: &[u8], is_eof: bool) -> HeadlessSamProbe {
    let rest = bytes.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(bytes);
    if rest.is_empty() {
        return HeadlessSamProbe::None;
    }

    let truncated_by_budget = rest.len() > HEADLESS_PROBE_MAX_BYTES;
    let window = &rest[..rest.len().min(HEADLESS_PROBE_MAX_BYTES)];
    let scan_slice = if truncated_by_budget || !is_eof {
        match memchr::memrchr(b'\n', window) {
            Some(last_nl) => &window[..last_nl],
            None => return HeadlessSamProbe::None,
        }
    } else {
        window
    };

    let mut count = 0usize;
    let mut strong_count = 0usize;
    let mut line_no = 0usize;

    for raw in scan_slice.split(|&b| b == b'\n') {
        line_no += 1;
        let trimmed = raw.strip_suffix(b"\r").unwrap_or(raw);
        let Ok(line) = std::str::from_utf8(trimmed) else {
            return HeadlessSamProbe::None;
        };
        if line.is_empty() {
            continue;
        }
        if count == 0 && header(line) {
            return HeadlessSamProbe::None;
        }
        let Ok(evidence) = validate_record(line, line_no) else {
            return HeadlessSamProbe::None;
        };
        count += 1;
        if evidence.strong {
            strong_count += 1;
        }
        if count >= HEADLESS_PROBE_MAX_RECORDS {
            break;
        }
    }

    if count >= HEADLESS_PROBE_MIN_RECORDS && strong_count >= 1 {
        HeadlessSamProbe::Strong
    } else if (count == 1 && strong_count >= 1) || (count >= HEADLESS_PROBE_MIN_RECORDS && strong_count == 0) {
        HeadlessSamProbe::Weak
    } else {
        HeadlessSamProbe::None
    }
}

pub(crate) fn tags(cell: &str) -> impl Iterator<Item = (&str, &str)> {
    cell.split('\t').filter_map(|field| {
        let mut parts = field.splitn(3, ':');
        let (tag, kind, value) = (parts.next()?, parts.next()?, parts.next()?);
        let bytes = tag.as_bytes();
        (bytes.len() == 2
            && bytes[0].is_ascii_alphabetic()
            && bytes[1].is_ascii_alphanumeric()
            && matches!(kind, "A" | "i" | "f" | "Z" | "H" | "B"))
        .then_some((tag, value))
    })
}

/// Compact comma-separated description used for non-focused RowDetail annotations.
pub(crate) fn flag_description(flag: u16) -> String {
    let mut words: Vec<String> = Vec::new();
    if flag & UNMAPPED == 0 {
        words.push("mapped".to_string());
        if flag & (SECONDARY | SUPPLEMENTARY) == 0 {
            words.push("primary".to_string());
        }
    }
    words.extend(
        FLAGS
            .into_iter()
            .filter(|bit| flag & bit.mask != 0)
            .map(|bit| bit.name.to_string()),
    );
    let reserved = flag & RESERVED_MASK;
    if reserved != 0 {
        words.push(format!("reserved:0x{reserved:x}"));
    }
    words.join(", ")
}

/// Parsed state of a SAM FLAG cell.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FlagCell {
    Valid(u16),
    Missing,
    Invalid,
}

pub(crate) fn parse_flag_cell(raw: &str) -> FlagCell {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "*" {
        return FlagCell::Missing;
    }
    if is_ascii_digits(trimmed)
        && let Ok(flag) = trimmed.parse::<u16>()
    {
        return FlagCell::Valid(flag);
    }
    FlagCell::Invalid
}

fn status_bar_flag_tokens(flag: u16) -> Vec<String> {
    if flag == 0 {
        return vec![
            "mapped".to_string(),
            "primary".to_string(),
            "no bits set".to_string(),
        ];
    }
    let mut tokens = Vec::new();
    // Prioritize unmapped, then read1/read2, then remaining known bits in bit order.
    let priority: [u16; 3] = [UNMAPPED, READ1, READ2];
    for mask in priority {
        if flag & mask != 0
            && let Some(bit) = FLAGS.iter().find(|b| b.mask == mask)
        {
            tokens.push(bit.name.to_string());
        }
    }
    for bit in FLAGS {
        if flag & bit.mask != 0 && !priority.contains(&bit.mask) {
            tokens.push(bit.name.to_string());
        }
    }
    let reserved = flag & RESERVED_MASK;
    if reserved != 0 {
        tokens.push(format!("reserved:0x{reserved:x}"));
    }
    tokens
}

fn truncate_display_width(text: &str, max_width: usize) -> String {
    if text.width() <= max_width {
        return text.to_string();
    }
    if max_width == 0 {
        return String::new();
    }
    if max_width == 1 {
        return "…".to_string();
    }
    let mut out = String::new();
    let mut w = 0usize;
    let limit = max_width - 1;
    for ch in text.chars() {
        let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
        if w + cw > limit {
            break;
        }
        out.push(ch);
        w += cw;
    }
    out.push('…');
    out
}

/// Formats a single-line SAM FLAG summary for the bottom hint bar.
///
/// Preserves the numeric value and `enter_hint` on narrow screens, truncating the bit
/// summary with `…` if space is constrained.
pub(crate) fn format_flag_status_bar(raw: &str, max_width: usize, enter_hint: &str) -> String {
    let (prefix, body) = match parse_flag_cell(raw) {
        FlagCell::Valid(flag) => {
            let prefix = format!(" FLAG {flag} (0x{flag:x})");
            let body = status_bar_flag_tokens(flag).join(" · ");
            (prefix, body)
        }
        FlagCell::Missing => (
            " FLAG <missing>".to_string(),
            "no SAM FLAG value".to_string(),
        ),
        FlagCell::Invalid => {
            let safe = crate::sanitize_tty_text(raw.trim());
            let short = truncate_display_width(&safe, 16);
            (
                format!(" FLAG {short}"),
                "invalid SAM FLAG (expected 0–65535)".to_string(),
            )
        }
    };

    let suffix = if enter_hint.is_empty() {
        String::new()
    } else {
        format!("   {enter_hint}")
    };
    let full = format!("{prefix}  {body}{suffix}");
    if max_width == 0 || full.width() <= max_width {
        return full;
    }

    // Keep numeric prefix and enter_hint; truncate the middle summary with ellipsis.
    let fixed_w = prefix.width() + suffix.width() + 2;
    if fixed_w + 4 <= max_width {
        let body_budget = max_width - fixed_w;
        let short_body = truncate_display_width(&body, body_budget);
        return format!("{prefix}  {short_body}{suffix}");
    }

    // Ultra-narrow terminal: keep prefix, explicit ellipsis for omitted bits, and enter_hint.
    let compact = if enter_hint.is_empty() {
        format!("{prefix} …")
    } else {
        format!("{prefix} … {enter_hint}")
    };
    truncate_display_width(&compact, max_width)
}

fn format_bit_mask(mask: u16) -> String {
    if mask < 0x100 {
        format!("0x{mask:02x}")
    } else if mask < 0x1000 {
        format!("0x{mask:03x}")
    } else {
        format!("0x{mask:04x}")
    }
}

/// Formats multi-line bit-by-bit SAM FLAG breakdown for the focused FLAG field in RowDetail.
///
/// Separates derived predicates (`mapped`, `primary`) from actual set bits, handles unmapped
/// and non-paired context caveats, and surfaces reserved bits (`0xF000`) explicitly.
pub(crate) fn format_flag_detail_lines(raw: &str, width: usize) -> Vec<String> {
    let wrap_w = width.max(8);
    let mut logical = Vec::new();
    match parse_flag_cell(raw) {
        FlagCell::Missing => {
            logical.push("<missing>   No SAM FLAG value in this cell".to_string());
        }
        FlagCell::Invalid => {
            let safe = crate::sanitize_tty_text(raw.trim());
            logical.push(format!("{safe}   Invalid SAM FLAG (expected integer 0–65535)"));
        }
        FlagCell::Valid(flag) => {
            let is_unmapped = flag & UNMAPPED != 0;
            let is_primary_mask = flag & (SECONDARY | SUPPLEMENTARY) == 0;
            let derived = if is_unmapped {
                "unmapped"
            } else if is_primary_mask {
                "mapped · primary"
            } else {
                "mapped · non-primary"
            };
            logical.push(format!("{flag}  (0x{flag:x})   {derived}"));

            if flag == 0 {
                logical.push("no bits set    Mapped primary alignment (no flag bits set)".to_string());
            } else {
                for bit in FLAGS {
                    if flag & bit.mask != 0 {
                        let desc = if bit.mask == REVERSE && is_unmapped {
                            "Sequence is stored reverse complemented (unmapped; strand not aligned)"
                        } else {
                            bit.description
                        };
                        let mask_str = format_bit_mask(bit.mask);
                        logical.push(format!("{mask_str:<6} {:<14} {desc}", bit.name));
                    }
                }
                let reserved = flag & RESERVED_MASK;
                if reserved != 0 {
                    let mask_str = format_bit_mask(reserved);
                    logical.push(format!(
                        "{mask_str:<6} {:<14} Reserved/unknown SAM FLAG bits",
                        "reserved"
                    ));
                }
            }

            if is_unmapped && is_primary_mask {
                logical.push(
                    "note: unmapped segment — :sam flag primary checks (FLAG & 0x900) == 0 only"
                        .to_string(),
                );
            }
            if flag & PAIRED == 0 && flag & PAIRING_CONTEXT_BITS != 0 {
                logical.push(
                    "note: paired (0x01) is not set — multi-segment context is absent".to_string(),
                );
            }
            if flag & READ1 != 0 && flag & READ2 != 0 {
                logical.push(
                    "note: read1 (0x40) and read2 (0x80) both set — middle segment in template"
                        .to_string(),
                );
            }
        }
    }

    logical
        .into_iter()
        .flat_map(|line| crate::tui::widgets::wrap_to_width(&line, wrap_w))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recognition_requires_alignment_shape_or_header_only_input() {
        assert!(has_header(b"@SQ\tSN:ref\tLN:20\n"));
        assert!(!has_header(b"@HD\tVN:1.6\nvalue\tcount\n"));
        assert!(!has_header(b"@CO\tcount\nname\t1\n"));
        assert!(valid_record("r\t4\t*\t0\t0\t*\t*\t0\t0\tA\t*"));
        assert!(!valid_record("r\t4\t*\t0\t0\t*\t*\t0\t0\tA"));
    }

    #[test]
    fn strict_validator_rejects_pseudo_sam_and_accepts_legal_edge_cases() {
        // R1.2 pseudo-SAM with invalid CIGAR/PNEXT/TLEN must fail
        assert!(
            validate_record("item\t0\tzone\t10\t60\tNOT_CIGAR\t*\tNaN\tcost\tname\tvalue", 2)
                .is_err()
        );
        assert!(!has_header(
            b"@HD\tVN:1.6\nitem\t0\tzone\t10\t60\tNOT_CIGAR\t*\tNaN\tcost\tname\tvalue\n"
        ));

        // Legal edge cases: # QNAME, MAPQ 255, negative TLEN, *, colons in Z tag, B/H/f/A/i tags
        let ok = validate_record(
            "#read_1\t147\tchr1\t151\t255\t2M1I1M\t=\t101\t-54\tACGT\tIIII\tRG:Z:lane:1:a\tNM:i:0\tAS:f:1.5\tXX:A:!\tHH:H:0A1B\tBB:B:i,1,-2,3",
            1,
        )
        .unwrap();
        assert!(ok.strong);

        // Legal all-unmapped without tags: valid but weak evidence
        let weak = validate_record("u1\t4\t*\t0\t0\t*\t*\t0\t0\t*\t*", 1).unwrap();
        assert!(!weak.strong);

        // SEQ / QUAL length mismatch
        let err = validate_record("r1\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIII", 7).unwrap_err();
        assert!(err.contains("line 7") && err.contains("SEQ and QUAL"));

        // Invalid MAPQ
        let err = validate_record("r1\t0\tchr1\t10\t256\t4M\t*\t0\t0\tACGT\tIIII", 21).unwrap_err();
        assert!(err.contains("line 21") && err.contains("MAPQ"));

        // Invalid CIGAR overflow
        let err =
            validate_record("r1\t0\tchr1\t10\t60\t99999999999999M\t*\t0\t0\tACGT\tIIII", 3)
                .unwrap_err();
        assert!(err.contains("line 3") && err.contains("CIGAR"));

        // Malformed optional tag
        let err = validate_record("r1\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII\tbadtag", 4)
            .unwrap_err();
        assert!(err.contains("line 4") && err.contains("optional tag"));

        // A5: SAM B: array tag subtype sign & integer range validation
        for bad_tag in [
            "XA:B:C,-1",
            "XA:B:S,-1",
            "XA:B:I,-1",
            "XA:B:C,256",
            "XA:B:c,128",
            "XA:B:c,-129",
            "XA:B:s,32768",
            "XA:B:S,65536",
            "XA:B:i,2147483648",
            "XA:B:I,4294967296",
            "XA:B:f,NaN",
            "XA:B:f,inf",
            "XA:B:C,",
        ] {
            let line = format!("r1\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII\t{bad_tag}");
            assert!(
                validate_record(&line, 9).is_err(),
                "expected B-tag `{bad_tag}` to be rejected"
            );
        }
        for good_tag in [
            "XA:B:c,-128,0,127",
            "XA:B:C,0,255",
            "XA:B:s,-32768,32767",
            "XA:B:S,0,65535",
            "XA:B:i,-2147483648,2147483647",
            "XA:B:I,0,4294967295",
            "XA:B:f,-1.5,0,2.5e-3",
        ] {
            let line = format!("r1\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII\t{good_tag}");
            assert!(
                validate_record(&line, 9).is_ok(),
                "expected B-tag `{good_tag}` to be accepted"
            );
        }

        // T04: Comprehensive illegal field variants + sentinel non-leakage check
        let long_qname = "Q".repeat(255);
        let invalid_cases: &[(&str, &str, &str)] = &[
            ("too_few_cols", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT", "11"),
            ("empty_qname", "\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII", "QNAME"),
            ("space_qname", "SECRET QNAME\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII", "QNAME"),
            ("at_qname", "@SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII", "QNAME"),
            ("flag_neg", "SECRET_QNAME\t-1\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII", "FLAG"),
            ("flag_high", "SECRET_QNAME\t65536\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII", "FLAG"),
            ("flag_str", "SECRET_QNAME\tabc\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII", "FLAG"),
            ("rname_empty", "SECRET_QNAME\t0\t\t10\t60\t4M\t*\t0\t0\tACGT\tIIII", "RNAME"),
            ("rname_bad", "SECRET_QNAME\t0\t=chr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII", "RNAME"),
            ("pos_neg", "SECRET_QNAME\t0\tchr1\t-5\t60\t4M\t*\t0\t0\tACGT\tIIII", "POS"),
            ("pos_high", "SECRET_QNAME\t0\tchr1\t2147483648\t60\t4M\t*\t0\t0\tACGT\tIIII", "POS"),
            ("mapq_neg", "SECRET_QNAME\t0\tchr1\t10\t-1\t4M\t*\t0\t0\tACGT\tIIII", "MAPQ"),
            ("cigar_op", "SECRET_QNAME\t0\tchr1\t10\t60\t4Q\t*\t0\t0\tACGT\tIIII", "CIGAR"),
            ("cigar_empty", "SECRET_QNAME\t0\tchr1\t10\t60\t\t*\t0\t0\tACGT\tIIII", "CIGAR"),
            ("rnext_empty", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t\t0\t0\tACGT\tIIII", "RNEXT"),
            ("pnext_neg", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t-1\t0\tACGT\tIIII", "PNEXT"),
            ("pnext_high", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t2147483648\t0\tACGT\tIIII", "PNEXT"),
            ("tlen_str", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t0\tBAD_TLEN\tACGT\tIIII", "TLEN"),
            ("tlen_high", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t0\t2147483648\tACGT\tIIII", "TLEN"),
            ("seq_bad", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t0\t0\t1234\tIIII", "SEQ"),
            ("seq_empty", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t0\t0\t\t*", "SEQ"),
            ("qual_ctrl", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\t\x1fIII", "QUAL"),
            ("qual_del", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\t\x7fIII", "QUAL"),
            ("tag_A_multi", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII\tXA:A:SECRET_TAG", "tag"),
            ("tag_i_bad", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII\tNM:i:SECRET_TAG", "tag"),
            ("tag_f_nan", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII\tXF:f:NaN", "tag"),
            ("tag_Z_ctrl", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII\tXZ:Z:SECRET\x07TAG", "tag"),
            ("tag_H_odd", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII\tXH:H:ABC", "tag"),
            ("tag_B_sub", "SECRET_QNAME\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII\tXB:B:q,1", "tag"),
        ];
        for (name, line, expected_field) in invalid_cases {
            let err = validate_record(line, 12).unwrap_err();
            assert!(
                err.contains("line 12") && err.contains(expected_field),
                "case `{name}` expected line 12 + `{expected_field}`, got: {err}"
            );
            assert!(
                !err.contains("SECRET") && !err.contains("BAD_TLEN"),
                "case `{name}` leaked raw untrusted field content into error: {err}"
            );
        }
        let over_qname = format!("{long_qname}\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII");
        let err_long = validate_record(&over_qname, 13).unwrap_err();
        assert!(err_long.contains("QNAME") && !err_long.contains("QQQQ"));

        // Valid optional tags of all 6 SAMv1 types (A, i, f, Z, H, B)
        let all_tags = "r1\t0\tchr1\t10\t60\t4M\t*\t0\t0\tACGT\tIIII\tXA:A:x\tNM:i:-3\tXF:f:1.25e-2\tRG:Z:lib 1:a\tXH:H:0aFF\tXB:B:i,-1,2";
        assert!(validate_record(all_tags, 1).unwrap().strong);
    }

    #[test]
    fn headless_probe_handles_thresholds_bom_crlf_and_truncation() {
        let r1 = "pair01\t99\tchr1\t101\t60\t4M\t=\t151\t54\tACGT\tIIII\tNM:i:0\n";
        let r2 = "pair01\t147\tchr1\t151\t45\t4M\t=\t101\t-54\tTGCA\tIIII\tNM:i:1\n";

        // 2 strong records -> Strong
        let two = format!("{r1}{r2}");
        assert_eq!(probe_headless_sam(two.as_bytes(), true), HeadlessSamProbe::Strong);

        // 1 strong record -> Weak (never auto-switch)
        assert_eq!(probe_headless_sam(r1.as_bytes(), true), HeadlessSamProbe::Weak);

        // 2 weak all-unmapped records without tags -> Weak
        let weak_two = "u1\t4\t*\t0\t0\t*\t*\t0\t0\t*\t*\nu2\t4\t*\t0\t0\t*\t*\t0\t0\t*\t*\n";
        assert_eq!(probe_headless_sam(weak_two.as_bytes(), true), HeadlessSamProbe::Weak);

        // BOM + CRLF + no trailing newline at EOF
        let bom_crlf = format!(
            "\u{feff}{}\r\n{}",
            r1.trim_end_matches('\n'),
            r2.trim_end_matches('\n')
        );
        assert_eq!(
            probe_headless_sam(bom_crlf.as_bytes(), true),
            HeadlessSamProbe::Strong
        );
        // Same input NOT at EOF: second line is incomplete, so only 1 complete line -> Weak
        assert_eq!(
            probe_headless_sam(bom_crlf.as_bytes(), false),
            HeadlessSamProbe::Weak
        );

        // Single huge >64KiB record truncated inside budget -> None
        let huge_seq = "A".repeat(70_000);
        let huge_qual = "I".repeat(70_000);
        let huge_line = format!("r1\t0\tchr1\t1\t60\t70000M\t*\t0\t0\t{huge_seq}\t{huge_qual}\n");
        assert_eq!(
            probe_headless_sam(huge_line.as_bytes(), true),
            HeadlessSamProbe::None
        );

        // Fake 11-column inventory TSV -> None
        let tsv = "item\t99\tbin1\t10\t60\tbox\t*\t0\t0\tred\tgood\nitem2\t147\tbin2\t20\t50\tbag\t*\t0\t0\tblue\tgood\n";
        assert_eq!(probe_headless_sam(tsv.as_bytes(), true), HeadlessSamProbe::None);

        // Fix #13: TSV with CIGAR-like token `2M` whose query length (2) disagrees with SEQ len (3)
        // must NOT trigger Strong headless SAM detection
        let cigar_mismatch = "item1\t10\tzoneA\t100\t50\t2M\t*\t0\t0\tred\tbad\nitem2\t12\tzoneB\t200\t40\t2M\t*\t0\t0\tblu\tbad\n";
        assert_ne!(
            probe_headless_sam(cigar_mismatch.as_bytes(), true),
            HeadlessSamProbe::Strong
        );

        // T13: Exact 20-record probe window boundaries
        // 19 weak + 20th strong -> Strong (20th is inside window)
        let weak_line = "u\t4\t*\t0\t0\t*\t*\t0\t0\t*\t*\n";
        let mut nineteen_plus_one = weak_line.repeat(19);
        nineteen_plus_one.push_str(r1);
        assert_eq!(
            probe_headless_sam(nineteen_plus_one.as_bytes(), true),
            HeadlessSamProbe::Strong
        );
        // 20 weak + 21st strong -> Weak (21st is outside the 20-record window)
        let mut twenty_plus_one = weak_line.repeat(20);
        twenty_plus_one.push_str(r1);
        assert_eq!(
            probe_headless_sam(twenty_plus_one.as_bytes(), true),
            HeadlessSamProbe::Weak
        );

        // T13: 64 KiB boundary with a multi-byte UTF-8 character straddling byte 65536
        let mut straddle = format!("{r1}{r2}").into_bytes();
        // Pad with a third line so a 3-byte UTF-8 char ("中" = E4 B8 AD) starts at byte 65535
        while straddle.len() + 64 < HEADLESS_PROBE_MAX_BYTES {
            straddle.extend_from_slice(r1.as_bytes());
        }
        let pad_len = HEADLESS_PROBE_MAX_BYTES - 1 - straddle.len();
        straddle.extend(std::iter::repeat_n(b'x', pad_len));
        straddle.extend_from_slice("中".as_bytes()); // bytes 65535, 65536, 65537
        straddle.push(b'\n');
        assert_eq!(
            probe_headless_sam(&straddle, false),
            HeadlessSamProbe::Strong,
            "split multi-byte UTF-8 across 64 KiB boundary must back up to last complete newline cleanly"
        );
    }

    #[test]
    fn flag_explanation_covers_t16_values_and_context_rules() {
        // 0: mapped · primary · no bits set
        let bar0 = format_flag_status_bar("0", 120, "Enter:explain");
        assert!(bar0.contains("FLAG 0 (0x0)") && bar0.contains("mapped · primary · no bits set"));
        let det0 = format_flag_detail_lines("0", 100).join("\n");
        assert!(det0.contains("mapped · primary") && det0.contains("no bits set"));

        // 99 vs 147: 99 has read1 + mate-reverse (NOT reverse); 147 has read2 + reverse (NOT mate-reverse)
        let bar99 = format_flag_status_bar("99", 120, "Enter:explain");
        assert!(bar99.contains("read1 · paired · proper-pair · mate-reverse"));
        assert!(!bar99.contains("· reverse"));
        let bar147 = format_flag_status_bar("147", 120, "Enter:explain");
        assert!(bar147.contains("read2 · paired · proper-pair · reverse"));
        assert!(!bar147.contains("mate-reverse"));

        // 4 & 20: unmapped; 20's 0x10 must not claim aligned reverse strand
        let bar4 = format_flag_status_bar("4", 120, "Enter:explain");
        assert!(bar4.contains("unmapped") && !bar4.contains("mapped ·"));
        let det20 = format_flag_detail_lines("20", 100).join("\n");
        assert!(det20.contains("unmapped") && det20.contains("stored reverse complemented"));

        // 193 (0xC1): paired + read1 + read2 -> middle segment note
        let det193 = format_flag_detail_lines("193", 100).join("\n");
        assert!(det193.contains("read1") && det193.contains("read2") && det193.contains("middle segment"));

        // 64 (0x40 without 0x01): missing paired context note
        let det64 = format_flag_detail_lines("64", 100).join("\n");
        assert!(det64.contains("paired (0x01) is not set"));

        // 4096 (0x1000): reserved bit, NOT 0
        let bar4096 = format_flag_status_bar("4096", 120, "Enter:explain");
        assert!(bar4096.contains("4096") && bar4096.contains("reserved:0x1000"));
        assert!(!bar4096.contains("no bits set"));
        let det4096 = format_flag_detail_lines("4096", 100).join("\n");
        assert!(det4096.contains("0x1000") && det4096.contains("reserved"));

        // 65535 (0xFFFF): all 12 bits + reserved 0xf000
        let det_all = format_flag_detail_lines("65535", 100).join("\n");
        for bit in FLAGS {
            assert!(det_all.contains(bit.name), "missing {}", bit.name);
        }
        assert!(det_all.contains("0xf000"));

        // All 12 individual single bits: verify exact bit line & absence of other 11 bit masks
        for bit in FLAGS {
            let raw = bit.mask.to_string();
            let bar = format_flag_status_bar(&raw, 140, "Enter:explain");
            assert!(
                bar.contains(&format!("FLAG {raw} (0x{:x})", bit.mask))
                    && bar.contains(bit.name),
                "bar missing exact header/name for {raw}: {bar}"
            );
            let det_lines = format_flag_detail_lines(&raw, 120);
            let det = det_lines.join("\n");
            let mask_tag = format!("0x{:02x}", bit.mask);
            assert!(
                det_lines.iter().any(|l| {
                    let mut w = l.split_whitespace();
                    w.next() == Some(mask_tag.as_str()) && w.next() == Some(bit.name)
                }),
                "detail missing exact line `{mask_tag} {}` for {raw}:\n{det}",
                bit.name
            );
            for other in FLAGS {
                if other.mask != bit.mask {
                    let other_mask = format!("0x{:02x}", other.mask);
                    assert!(
                        !det_lines
                            .iter()
                            .any(|l| l.split_whitespace().next() == Some(other_mask.as_str())),
                        "single bit {raw} unexpectedly listed {other_mask} ({}):\n{det}",
                        other.name
                    );
                }
            }
        }

        // B8 + T16: All 16 checkpoint values checked on BOTH status bar AND RowDetail with exact
        // bit-row presence/absence and negative invariants (never colliding `reverse` vs `mate-reverse`)
        let checkpoints: &[(u16, &[&str], &[&str])] = &[
            (0, &[], &["mapped · primary · no bits set"]),
            (4, &["unmapped"], &["unmapped"]),
            (16, &["reverse"], &["reverse"]),
            (20, &["unmapped", "reverse"], &["unmapped", "reverse"]),
            (65, &["paired", "read1"], &["read1", "paired"]),
            (83, &["paired", "proper-pair", "reverse", "read1"], &["read1", "paired", "proper-pair", "reverse"]),
            (99, &["paired", "proper-pair", "mate-reverse", "read1"], &["read1", "paired", "proper-pair", "mate-reverse"]),
            (147, &["paired", "proper-pair", "reverse", "read2"], &["read2", "paired", "proper-pair", "reverse"]),
            (163, &["paired", "proper-pair", "mate-reverse", "read2"], &["read2", "paired", "proper-pair", "mate-reverse"]),
            (193, &["paired", "read1", "read2"], &["read1", "read2", "paired"]),
            (260, &["unmapped", "secondary"], &["unmapped", "secondary"]),
            (1024, &["duplicate"], &["duplicate"]),
            (1123, &["paired", "proper-pair", "mate-reverse", "read1", "duplicate"], &["read1", "paired", "proper-pair", "mate-reverse", "duplicate"]),
            (2064, &["reverse", "supplementary"], &["reverse", "supplementary"]),
            (4096, &[], &["reserved:0x1000"]),
            (65535, &["paired", "proper-pair", "unmapped", "mate-unmapped", "reverse", "mate-reverse", "read1", "read2", "secondary", "qc-fail", "duplicate", "supplementary"], &["unmapped", "reserved:0xf000"]),
        ];
        for &(val, expected_bits, bar_tokens) in checkpoints {
            let raw = val.to_string();
            let bar = format_flag_status_bar(&raw, 200, "Enter:explain");
            assert!(
                bar.contains(&format!("FLAG {val} (0x{val:x})")),
                "val={val} bar missing decimal+hex header: {bar}"
            );
            for tok in bar_tokens {
                assert!(bar.contains(tok), "val={val} bar missing `{tok}`: {bar}");
            }
            let det_lines = format_flag_detail_lines(&raw, 120);
            let det = det_lines.join("\n");
            // Exact set of bit rows matching `0x<mask>` + exact bit name
            for bit in FLAGS {
                let want = expected_bits.contains(&bit.name);
                let mask_prefix = format!("0x{:02x}", bit.mask);
                let found = det_lines.iter().any(|l| {
                    let mut w = l.split_whitespace();
                    w.next() == Some(mask_prefix.as_str()) && w.next() == Some(bit.name)
                });
                assert_eq!(
                    found, want,
                    "val={val} bit {} ({mask_prefix}) expected={want}, got={found}:\n{det}",
                    bit.name
                );
            }
            // Negative invariants for unmapped flags (4, 20, 260, 65535)
            if val & 0x4 != 0 {
                let summary_tokens: Vec<&str> = bar
                    .split_once(')')
                    .map(|(_, rest)| {
                        rest.trim()
                            .split("   ")
                            .next()
                            .unwrap_or("")
                            .split(" · ")
                            .map(str::trim)
                            .collect()
                    })
                    .unwrap_or_default();
                assert!(
                    !summary_tokens.contains(&"mapped"),
                    "unmapped val={val} bar must not claim mapped: {bar} (tokens={summary_tokens:?})"
                );
                assert!(
                    !det.contains("reverse strand when mapped"),
                    "unmapped val={val} detail must not claim aligned reverse strand:\n{det}"
                );
                if val & 0x10 != 0 {
                    assert!(
                        det.contains("strand not aligned"),
                        "unmapped+0x10 val={val} detail must note unaligned strand:\n{det}"
                    );
                }
            }
        }

        // Missing & invalid values never treated as 0
        assert!(format_flag_status_bar("", 80, "Enter:explain").contains("<missing>"));
        assert!(format_flag_status_bar("*", 80, "Enter:explain").contains("<missing>"));
        assert!(format_flag_status_bar("70000", 80, "Enter:explain").contains("invalid"));
        assert!(format_flag_detail_lines("-1", 80).join("\n").contains("Invalid SAM FLAG"));

        // Narrow screen keeps value and Enter hint with ellipsis
        let narrow = format_flag_status_bar("99", 36, "Enter:explain");
        assert!(narrow.width() <= 36);
        assert!(narrow.contains("99"));
        assert!(narrow.contains("Enter:explain"));
        assert!(narrow.contains('…'));
    }
}
