//! Text SAM records and metadata. The optional fields share one logical table cell.
pub(crate) const TAGS: usize = 11;
pub(crate) const COLUMNS: [&str; 12] = [
    "QNAME", "FLAG", "RNAME", "POS", "MAPQ", "CIGAR", "RNEXT", "PNEXT", "TLEN", "SEQ", "QUAL",
    "tags",
];

pub(crate) const UNMAPPED: u16 = 0x4;
pub(crate) const SECONDARY: u16 = 0x100;
pub(crate) const DUPLICATE: u16 = 0x400;
pub(crate) const SUPPLEMENTARY: u16 = 0x800;

pub(crate) const FLAGS: [(&str, u16); 12] = [
    ("paired", 0x1),
    ("proper-pair", 0x2),
    ("unmapped", UNMAPPED),
    ("mate-unmapped", 0x8),
    ("reverse", 0x10),
    ("mate-reverse", 0x20),
    ("read1", 0x40),
    ("read2", 0x80),
    ("secondary", SECONDARY),
    ("qc-fail", 0x200),
    ("duplicate", DUPLICATE),
    ("supplementary", SUPPLEMENTARY),
];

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

pub(crate) fn valid_record(line: &str) -> bool {
    let mut parts = fields(line);
    parts
        .next()
        .is_some_and(|name| !name.is_empty() && !name.starts_with('@'))
        && parts.next().is_some_and(|flag| flag.parse::<u16>().is_ok())
        && parts.nth(1).is_some_and(|pos| pos.parse::<u32>().is_ok())
        && parts.next().is_some_and(|mapq| mapq.parse::<u8>().is_ok())
        && parts.nth(5).is_some_and(|qual| !qual.is_empty())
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

pub(crate) fn flag_description(flag: u16) -> String {
    let mut words = Vec::new();
    if flag & UNMAPPED == 0 {
        words.push("mapped");
    }
    if flag & (SECONDARY | SUPPLEMENTARY) == 0 {
        words.push("primary");
    }
    words.extend(
        FLAGS
            .into_iter()
            .filter_map(|(label, mask)| (flag & mask != 0).then_some(label)),
    );
    words.join(", ")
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
}
