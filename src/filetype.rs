//! Input filetype selection, detection provenance, and native-source protection.

use std::path::{Path, PathBuf};

use crate::table::{BioFormat, LoadOptions, detect_bio_format};

/// User-selectable input filetype values supported by `--filetype` and `:set ft=`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum InputFormat {
    #[default]
    Auto,
    Sam,
    Tsv,
    Csv,
}

impl InputFormat {
    pub const SELECTABLE: [InputFormat; 4] = [
        InputFormat::Auto,
        InputFormat::Sam,
        InputFormat::Tsv,
        InputFormat::Csv,
    ];

    pub const SELECTABLE_NAMES: [&'static str; 4] = ["auto", "sam", "tsv", "csv"];

    /// Parses a format value ASCII case-insensitively.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err("Missing filetype value (valid: auto, sam, tsv, csv)".to_string());
        }
        match trimmed.to_ascii_lowercase().as_str() {
            "auto" => Ok(Self::Auto),
            "sam" => Ok(Self::Sam),
            "tsv" => Ok(Self::Tsv),
            "csv" => Ok(Self::Csv),
            other => {
                if matches!(other, "bam" | "cram") {
                    return Err(format!(
                        "Unsupported filetype '{trimmed}': convert BAM/CRAM first with `samtools view -h` (valid: auto, sam, tsv, csv)"
                    ));
                }
                let hint = crate::did_you_mean(other, Self::SELECTABLE_NAMES)
                    .map(|s| format!(" — did you mean '{s}'?"))
                    .unwrap_or_default();
                Err(format!(
                    "Unknown filetype '{trimmed}'{hint} (valid: auto, sam, tsv, csv)"
                ))
            }
        }
    }

    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Sam => "sam",
            Self::Tsv => "tsv",
            Self::Csv => "csv",
        }
    }

    pub const fn is_explicit(self) -> bool {
        !matches!(self, Self::Auto)
    }

    /// Returns the fixed delimiter for explicit formats, if any.
    pub const fn fixed_delimiter(self) -> Option<u8> {
        match self {
            Self::Auto => None,
            Self::Sam | Self::Tsv => Some(b'\t'),
            Self::Csv => Some(b','),
        }
    }
}

/// How the active table's filetype interpretation was determined.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FiletypeSource {
    Explicit,
    Extension,
    Header,
    Records,
    Delimiter,
    #[default]
    Auto,
    Workbook,
    Archive,
    Synthetic,
}

impl FiletypeSource {
    pub const fn query_label(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Extension => "extension",
            Self::Header => "auto: header",
            Self::Records => "auto: records",
            Self::Delimiter => "auto: delimiter",
            Self::Auto => "auto",
            Self::Workbook => "workbook",
            Self::Archive => "archive",
            Self::Synthetic => "auto: command",
        }
    }
}

/// Canonical lowercase filetype name for `:set ft?` queries.
pub fn effective_filetype_name(
    bio_format: BioFormat,
    delimiter: u8,
    is_workbook: bool,
    is_archive: bool,
    is_synthetic: bool,
) -> &'static str {
    if is_workbook {
        return "xlsx";
    }
    if is_archive {
        return "zip";
    }
    if is_synthetic {
        return "text";
    }
    match bio_format {
        BioFormat::Sam => "sam",
        BioFormat::Vcf => "vcf",
        BioFormat::Gff => "gff",
        BioFormat::Bed => "bed",
        BioFormat::NarrowPeak => "narrowpeak",
        BioFormat::BroadPeak => "broadpeak",
        BioFormat::BedGraph => "bedgraph",
        BioFormat::Standard => match delimiter {
            b'\t' => "tsv",
            b',' => "csv",
            _ => "dsv",
        },
    }
}

/// Compact uppercase tag for the status bar (e.g. `SAM`, `TSV`, `CSV`).
pub fn status_format_tag(
    bio_format: BioFormat,
    delimiter: u8,
    is_workbook: bool,
    is_archive: bool,
    is_synthetic: bool,
) -> &'static str {
    if is_workbook {
        return "XLSX";
    }
    if is_archive {
        return "ZIP";
    }
    if is_synthetic {
        return "TEXT";
    }
    match bio_format {
        BioFormat::Sam => "SAM",
        BioFormat::Vcf => "VCF",
        BioFormat::Gff => "GFF",
        BioFormat::Bed => "BED",
        BioFormat::NarrowPeak | BioFormat::BroadPeak => "PEAK",
        BioFormat::BedGraph => "BEDGRAPH",
        BioFormat::Standard => match delimiter {
            b'\t' => "TSV",
            b',' => "CSV",
            _ => "DSV",
        },
    }
}

/// Whether `bio_format` is protected from destructive plain-delimited overwrites.
pub const fn is_native_protected_format(format: BioFormat) -> bool {
    matches!(
        format,
        BioFormat::Gff
            | BioFormat::Vcf
            | BioFormat::Sam
            | BioFormat::Bed
            | BioFormat::NarrowPeak
            | BioFormat::BroadPeak
            | BioFormat::BedGraph
    )
}

/// Whether `bio_format` participates in first-batch runtime `:set ft=` switching.
pub const fn is_switchable_bio_format(format: BioFormat) -> bool {
    matches!(format, BioFormat::Standard | BioFormat::Sam)
}

/// Captures the original open-time input request and plain-text options so runtime
/// `:set ft=tsv`, `:set ft=csv`, and `:set ft=auto` can restore them without losing user flags.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InputOrigin {
    pub requested_format: InputFormat,
    pub plain_opts: LoadOptions,
    pub explicit_delimiter: bool,
    pub explicit_header: Option<bool>,
    pub explicit_quote: Option<Option<u8>>,
    pub is_stdin: bool,
    pub source_path: Option<PathBuf>,
    pub canonical_source_path: Option<PathBuf>,
}

impl Default for InputOrigin {
    fn default() -> Self {
        Self {
            requested_format: InputFormat::Auto,
            plain_opts: LoadOptions::default(),
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: false,
            source_path: None,
            canonical_source_path: None,
        }
    }
}

impl InputOrigin {
    /// Whether automatic headless SAM inference is permitted for this origin.
    pub fn allows_headless_sam_auto(&self) -> bool {
        self.is_stdin
            && self.requested_format == InputFormat::Auto
            && !self.explicit_delimiter
            && self.explicit_header.is_none()
            && self.explicit_quote.is_none()
    }
}

/// Monotonic native-source write-protection latch for a loaded file path.
///
/// Once armed (by file extension, canonical target extension, load-time detection,
/// explicit `--filetype`, or runtime `:set ft=sam`), protection never downgrades even if
/// the user switches the view to TSV/CSV or undoes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProtectedSource {
    pub raw_path: PathBuf,
    pub canonical_path: Option<PathBuf>,
    pub protected_bio_format: Option<BioFormat>,
}

impl ProtectedSource {
    pub fn from_path(path: &Path, loaded_format: BioFormat) -> Self {
        let canonical = std::fs::canonicalize(path).ok();
        let mut protected = None;
        for candidate in [
            Some(loaded_format),
            Some(detect_bio_format(path)),
            canonical.as_deref().map(detect_bio_format),
        ]
        .into_iter()
        .flatten()
        {
            if is_native_protected_format(candidate) {
                protected = Some(candidate);
                break;
            }
        }
        Self {
            raw_path: path.to_path_buf(),
            canonical_path: canonical,
            protected_bio_format: protected,
        }
    }

    pub fn arm_format(&mut self, format: BioFormat) {
        if self.protected_bio_format.is_none() && is_native_protected_format(format) {
            self.protected_bio_format = Some(format);
        }
    }

    pub fn matches_target(&self, target: &Path) -> bool {
        if crate::writer::is_same_path(target, &self.raw_path) {
            return true;
        }
        if let Some(canon) = self.canonical_path.as_deref()
            && crate::writer::is_same_path(target, canon)
        {
            return true;
        }
        if let Ok(target_canon) = std::fs::canonicalize(target) {
            if self.canonical_path.as_deref() == Some(target_canon.as_path()) {
                return true;
            }
            if crate::writer::is_same_path(&target_canon, &self.raw_path) {
                return true;
            }
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn input_format_parses_case_insensitively_and_rejects_bam() {
        assert_eq!(InputFormat::parse("sam").unwrap(), InputFormat::Sam);
        assert_eq!(InputFormat::parse("SAM").unwrap(), InputFormat::Sam);
        assert_eq!(InputFormat::parse("Tsv").unwrap(), InputFormat::Tsv);
        assert_eq!(InputFormat::parse("CSV").unwrap(), InputFormat::Csv);
        assert_eq!(InputFormat::parse("Auto").unwrap(), InputFormat::Auto);

        let err = InputFormat::parse("").unwrap_err();
        assert!(err.contains("auto, sam, tsv, csv"));

        let bam_err = InputFormat::parse("bam").unwrap_err();
        assert!(bam_err.contains("samtools view -h"));

        let typo_err = InputFormat::parse("sma").unwrap_err();
        assert!(typo_err.contains("sam"));
    }

    #[test]
    fn protected_source_latches_monotonically() {
        let mut p = ProtectedSource {
            raw_path: PathBuf::from("/tmp/reads.txt"),
            canonical_path: None,
            protected_bio_format: None,
        };
        assert_eq!(p.protected_bio_format, None);
        p.arm_format(BioFormat::Standard);
        assert_eq!(p.protected_bio_format, None);
        p.arm_format(BioFormat::Sam);
        assert_eq!(p.protected_bio_format, Some(BioFormat::Sam));
        p.arm_format(BioFormat::Standard);
        assert_eq!(p.protected_bio_format, Some(BioFormat::Sam));
    }
}
