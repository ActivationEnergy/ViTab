use std::borrow::Cow;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions, Permissions};
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use flate2::Compression;
use flate2::write::GzEncoder;
use unicode_width::UnicodeWidthStr;

use crate::ops::TableView;
use crate::table::{BioFormat, DataTable};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Commit-stage overwrite policy for atomic file persistence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverwritePolicy {
    /// Atomically create the target only if it does not already exist (fails with `AlreadyExists`
    /// even if another process creates the path while data is being written).
    CreateNew,
    /// Atomically replace an existing target (or create a new one).
    Replace,
}

/// Returns `true` when `a` and `b` refer to the same filesystem path (resolving symlinks and
/// relative segments when possible).
pub fn is_same_path(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    if let (Ok(ca), Ok(cb)) = (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        return ca == cb;
    }
    normalize_path(a) == normalize_path(b)
}

fn normalize_path(path: &Path) -> PathBuf {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else if let Ok(cwd) = std::env::current_dir() {
        cwd.join(path)
    } else {
        path.to_path_buf()
    };
    let mut out = PathBuf::new();
    for comp in abs.components() {
        match comp {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Rejects in-place overwrite of a native GFF/VCF/BED/SAM source file, checking both
/// direct source info and any monotonic [`crate::filetype::ProtectedSource`] latch.
pub fn check_native_bio_overwrite_protected(
    protected: Option<&crate::filetype::ProtectedSource>,
    source_path: Option<&Path>,
    source_bio_format: BioFormat,
    target: &Path,
) -> Result<(), String> {
    if let Some(prot) = protected
        && let Some(prot_fmt) = prot.protected_bio_format
        && prot.matches_target(target)
    {
        return Err(
            if prot_fmt == BioFormat::Sam {
                "Refusing in-place overwrite of native SAM source — export to a new path"
            } else {
                "Refusing in-place overwrite of native GFF/VCF/BED source — export to a new path"
            }
            .to_string(),
        );
    }
    check_native_bio_overwrite(source_path, source_bio_format, target)
}

/// Rejects in-place overwrite of a native GFF/VCF/BED source file (even with force/bang or CLI `-o`),
/// because ViTab exports delimited text rather than native GFF/VCF/BED headers and directives.
pub fn check_native_bio_overwrite(
    source_path: Option<&Path>,
    source_bio_format: BioFormat,
    target: &Path,
) -> Result<(), String> {
    if (matches!(source_bio_format, BioFormat::Gff | BioFormat::Vcf | BioFormat::Sam)
        || source_bio_format.is_bed_like())
        && source_path.is_some_and(|src| is_same_path(target, src))
    {
        return Err(
            if source_bio_format == BioFormat::Sam {
                "Refusing in-place overwrite of native SAM source — export to a new path"
            } else {
                "Refusing in-place overwrite of native GFF/VCF/BED source — export to a new path"
            }
                .to_string(),
        );
    }
    Ok(())
}

/// Border and layout style for pretty-printed tables.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PrettyStyle {
    Rounded,
    Plain,
    Ascii,
    Markdown,
}

/// Subset of the visible view to export in delimited writers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExportScope {
    AllVisible,
    RowRange(usize, usize),
    RectBlock {
        r1: usize,
        r2: usize,
        c1: usize,
        c2: usize,
    },
    Bookmarked,
    /// Visual selection covering only file metadata and/or column headers (0 data rows).
    FrontMatterOnly {
        include_meta: bool,
        include_header: bool,
        c1: usize,
        c2: usize,
    },
}

impl ExportScope {
    /// Markdown's generated column labels are not a header from the source.
    pub(crate) fn includes_source_header(self, table: &DataTable, view: &TableView) -> bool {
        !view.transposed && !view.col_order.is_empty() && table.headers().is_some()
            && !matches!(self, Self::FrontMatterOnly { include_header: false, .. })
    }
}

#[derive(Debug, Clone, Copy)]
pub(crate) enum TransposedCol {
    Header,
    DataRow(u32),
}

const IO_BUF_CAPACITY: usize = 256 * 1024;

#[derive(Clone, Copy, PartialEq, Eq)]
enum DelimiterProtection {
    None,
    SingleColumn,
    MarkFirstRecord,
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum MetadataWrite {
    None,
    FullTableOnly,
    ForceInclude,
}

enum FileOutput {
    Plain,
    ReopenableTable { metadata: MetadataWrite },
}

impl DelimiterProtection {
    fn quote_first(self, field: &str, columns: usize, first_record: bool) -> bool {
        (first_record && self == Self::MarkFirstRecord)
            || (self != Self::None && columns == 1 && field.contains(['\t', ',', ';', '|']))
    }
}

/// Writes `table` as delimited text according to `view` and `scope`, returning the number of data rows written.
///
/// When `view.transposed` is `true`, emits a pure matrix transpose (without a synthetic header row),
/// returning the number of transposed rows written.
pub fn write_delimited<W: Write>(
    w: W,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    out_delim: u8,
) -> std::io::Result<usize> {
    write_delimited_buffered(w, table, view, scope, out_delim, MetadataWrite::None, DelimiterProtection::None)
        .map(|receipt| receipt.rows_written)
}

fn write_delimited_buffered<W: Write>(
    w: W,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    out_delim: u8,
    metadata: MetadataWrite,
    protection: DelimiterProtection,
) -> io::Result<WriteReceipt> {
    let mut writer = BufWriter::with_capacity(IO_BUF_CAPACITY, w);
    let written =
        write_delimited_unbuffered(&mut writer, table, view, scope, out_delim, metadata, protection)?;
    writer.flush()?;
    Ok(written)
}

fn write_delimited_unbuffered<W: Write>(
    writer: &mut W,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    out_delim: u8,
    metadata: MetadataWrite,
    protection: DelimiterProtection,
) -> std::io::Result<WriteReceipt> {
    if view.transposed {
        write_delimited_transposed(writer, table, view, scope, out_delim, protection).map(WriteReceipt::rows)
    } else {
        write_delimited_normal(writer, table, view, scope, out_delim, metadata, protection)
    }
}

/// Writes `table` to `path`, auto-compressing `.gz` outputs and inferring delimiter when `out_delim` is `None`.
///
/// Regular files are written atomically via a sibling temp file and renamed into place so write
/// failures never truncate or corrupt an existing target. Special files (such as `/dev/null`,
/// `/dev/stdout`, or FIFOs) are written directly.
pub fn write_to_path(
    path: &Path,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    out_delim: Option<u8>,
) -> io::Result<usize> {
    write_to_path_with_policy(path, table, view, scope, out_delim, OverwritePolicy::Replace)
}

/// Writes `table` to `path` enforcing `policy` atomically at file commit time.
/// Rejects output paths whose compression extension is read-only (`.zst`, `.zstd`, `.bz2`,
/// `.xz`, `.bgz`) so ViTab never silently writes uncompressed plain text under a compressed name (B1).
pub fn check_supported_output_compression(path: &Path) -> io::Result<()> {
    if let Some(ext) = path.extension().and_then(|e| e.to_str())
        && (ext.eq_ignore_ascii_case("zst")
            || ext.eq_ignore_ascii_case("zstd")
            || ext.eq_ignore_ascii_case("bz2")
            || ext.eq_ignore_ascii_case("xz")
            || ext.eq_ignore_ascii_case("zip")
            || ext.eq_ignore_ascii_case("bgz"))
    {
        return Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!(
                "writing '.{ext}' compressed output is not supported — export to uncompressed .tsv/.csv or .gz instead"
            ),
        ));
    }
    Ok(())
}

pub(crate) fn is_markdown_path(path: &Path) -> bool {
    let lower = path.to_string_lossy().to_ascii_lowercase();
    let stem = lower.strip_suffix(".gz").unwrap_or(&lower);
    stem.ends_with(".md") || stem.ends_with(".markdown")
}

pub fn write_to_path_with_policy(
    path: &Path,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    out_delim: Option<u8>,
    policy: OverwritePolicy,
) -> io::Result<usize> {
    write_table_to_path(path, table, view, scope, out_delim, policy, FileOutput::Plain)
        .map(|receipt| receipt.rows_written)
}

fn write_table_to_path(
    path: &Path,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    out_delim: Option<u8>,
    policy: OverwritePolicy,
    output: FileOutput,
) -> io::Result<WriteReceipt> {
    check_supported_output_compression(path)?;
    let is_gzip = path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("gz"));
    if out_delim.is_none() && is_markdown_path(path) {
        if is_gzip {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "cannot write Markdown to .gz file — export to an uncompressed .md file instead",
            ));
        }
        return commit_output(path, policy, |file| {
            let mut w = BufWriter::with_capacity(IO_BUF_CAPACITY, file);
            let written = write_pretty_scope(&mut w, table, view, scope, PrettyStyle::Markdown)?;
            w.flush()?;
            Ok(WriteReceipt {
                wrote_header: scope.includes_source_header(table, view),
                ..WriteReceipt::rows(written)
            })
        });
    }
    let delim = out_delim.unwrap_or_else(|| infer_output_delimiter(path, table.delimiter()));
    let suffix_delimiter = infer_output_delimiter(path, b'\t');
    let metadata = match output {
        FileOutput::ReopenableTable { metadata } => metadata,
        FileOutput::Plain => MetadataWrite::None,
    };
    let protection = if matches!(output, FileOutput::Plain) || table.bio_format() != BioFormat::Standard
        || path.metadata().is_ok_and(|meta| !meta.is_file())
    {
        DelimiterProtection::None
    } else if suffix_delimiter != delim {
        // An explicit override can contradict the suffix. The first quoted field
        // establishes the actual separator when this file is opened again.
        DelimiterProtection::MarkFirstRecord
    } else {
        DelimiterProtection::SingleColumn
    };
    commit_output(path, policy, |file| {
        if is_gzip {
            let buffer = BufWriter::with_capacity(IO_BUF_CAPACITY, file);
            let mut encoder = GzEncoder::new(buffer, Compression::default());
            let written = write_delimited_unbuffered(
                &mut encoder, table, view, scope, delim, metadata, protection,
            )?;
            encoder.finish()?.flush()?;
            Ok(written)
        } else {
            write_delimited_buffered(file, table, view, scope, delim, metadata, protection)
        }
    })
}

/// Options governing unified file export (`export_to_path`) shared by CLI and TUI.
#[derive(Debug, Clone, Copy)]
pub struct ExportOptions<'a> {
    pub scope: ExportScope,
    pub out_delim: Option<u8>,
    pub pretty: Option<PrettyStyle>,
    pub policy: OverwritePolicy,
    pub source_path: Option<&'a Path>,
    pub source_bio_format: BioFormat,
    pub source_is_excel: bool,
    pub excel_sheet_name: &'a str,
}

/// Result summary returned by [`export_to_path`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExportReport {
    pub rows_written: usize,
    pub xlsx_sheet: Option<String>,
}

/// Internal result from the actual writer, including selections with no data rows.
#[derive(Debug, Default)]
pub(crate) struct WriteReceipt {
    pub rows_written: usize,
    pub xlsx_sheet: Option<String>,
    pub wrote_metadata: bool,
    pub wrote_header: bool,
}

impl WriteReceipt {
    fn rows(rows_written: usize) -> Self {
        Self { rows_written, ..Self::default() }
    }
}

/// Unified file export entry point shared by CLI headless mode and TUI `:w` / `:saveas` / `:mw`:
/// enforces native bio-format overwrite guards, unsupported compression checks, Excel workbook
/// safety checks, `.xlsx` / `--pretty` / Markdown / gzip / delimited dispatch, and atomic commits.
pub fn export_to_path(
    target: &Path,
    table: &DataTable,
    view: &TableView,
    opts: ExportOptions<'_>,
) -> Result<ExportReport, String> {
    let receipt = export_to_path_with_metadata(target, table, view, opts, MetadataWrite::None)?;
    Ok(ExportReport { rows_written: receipt.rows_written, xlsx_sheet: receipt.xlsx_sheet })
}

pub(crate) fn export_to_path_with_metadata(
    target: &Path,
    table: &DataTable,
    view: &TableView,
    opts: ExportOptions<'_>,
    metadata: MetadataWrite,
) -> Result<WriteReceipt, String> {
    check_native_bio_overwrite(opts.source_path, opts.source_bio_format, target)?;
    match crate::table::detect_bio_format(target) {
        BioFormat::Bed => return Err("Use :bed write <file.bed> for native BED, or :w <file.tsv> for the table view".into()),
        BioFormat::Sam => return Err("Use :sam write <file.sam> for native SAM, or :w <file.tsv> for the table view".into()),
        BioFormat::Vcf => return Err("Use :vcf write <file.vcf> for native VCF, or :w <file.tsv> for the table view".into()),
        _ => {}
    }
    check_supported_output_compression(target).map_err(|e| e.to_string())?;
    if opts.source_is_excel
        && opts.source_path.is_some_and(|src| is_same_path(target, src))
    {
        return Err(
            "refusing in-place overwrite of Excel workbook (export writes a single data-only sheet and would drop other sheets/formulas) — use a new -o <out.xlsx> path"
                .into(),
        );
    }
    if crate::excel::is_legacy_excel_path(target) {
        return Err(
            "writing legacy Excel formats (.xlsm/.xls/.xlsb/.ods) is not supported — use -o <file.xlsx> or -o <file.tsv>"
                .into(),
        );
    }
    if matches!(opts.scope, ExportScope::FrontMatterOnly { include_header: false, .. })
        && (crate::excel::is_xlsx_path(target)
            || opts.pretty.is_some()
            || (opts.out_delim.is_none() && is_markdown_path(target)))
    {
        return Err("Metadata-only selections require delimited text output (.tsv/.csv)".into());
    }
    if crate::excel::is_xlsx_path(target) {
        if opts.pretty.is_some() {
            return Err(
                "cannot combine --pretty/--style with .xlsx output — use a text/markdown file path"
                    .into(),
            );
        }
        let rows = crate::excel::write_xlsx_with_policy(
            target,
            table,
            view,
            opts.scope,
            None,
            opts.excel_sheet_name,
            opts.policy,
        )
        .map_err(|e| e.to_string())?;
        return Ok(WriteReceipt {
            xlsx_sheet: Some(crate::excel::sanitize_sheet_name(opts.excel_sheet_name)),
            wrote_header: opts.scope.includes_source_header(table, view),
            ..WriteReceipt::rows(rows)
        });
    }
    if let Some(style) = opts.pretty {
        if target
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("gz"))
        {
            return Err(
                "cannot combine --pretty/--style with .gz output — write to an uncompressed text/markdown file"
                    .into(),
            );
        }
        let rows = commit_file_atomically(target, opts.policy, |file| {
            write_pretty_scope(file, table, view, opts.scope, style)
        })
        .map_err(|e| e.to_string())?;
        return Ok(WriteReceipt {
            wrote_header: opts.scope.includes_source_header(table, view),
            ..WriteReceipt::rows(rows)
        });
    }
    let out_delim = if is_markdown_path(target) {
        opts.out_delim
    } else {
        Some(output_delimiter(target, table.delimiter(), opts.source_path, opts.out_delim))
    };
    write_table_to_path(
        target,
        table,
        view,
        opts.scope,
        out_delim,
        opts.policy,
        FileOutput::ReopenableTable {
            metadata: if crate::table::detect_bio_format(target) == BioFormat::Standard {
                metadata
            } else {
                MetadataWrite::None
            },
        },
    )
    .map_err(|e| e.to_string())
}

enum TargetWritePlan {
    Direct,
    Atomic {
        actual_target: PathBuf,
        existing_perms: Option<Permissions>,
    },
}

fn plan_write_target(path: &Path) -> io::Result<TargetWritePlan> {
    let mut actual_target = path.to_path_buf();
    let meta = loop {
        let meta = match std::fs::symlink_metadata(&actual_target) {
            Ok(m) => m,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                return Ok(TargetWritePlan::Atomic { actual_target, existing_perms: None });
            }
            Err(e) => return Err(e),
        };
        if !meta.is_symlink() {
            break meta;
        }
        match std::fs::canonicalize(&actual_target) {
            Ok(resolved) => {
                actual_target = resolved;
                break std::fs::metadata(&actual_target)?;
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {
                // Follow each dangling link relative to its own directory. Stage
                // the write beside the final destination, never in the link itself.
                let next = std::fs::read_link(&actual_target)?;
                actual_target.pop();
                actual_target.push(next);
            }
            Err(e) => return Err(e),
        }
    };

    if !meta.is_file() {
        return Ok(TargetWritePlan::Direct);
    }

    if meta.permissions().readonly() {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            format!("cannot overwrite read-only file: {}", path.display()),
        ));
    }

    Ok(TargetWritePlan::Atomic {
        actual_target,
        existing_perms: Some(meta.permissions()),
    })
}

pub(crate) fn create_sibling_temp_file(target: &Path, private_mode: bool) -> io::Result<(File, PathBuf)> {
    let dir = match target.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let pid = std::process::id();
    for _ in 0..64 {
        let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let tmp_path = dir.join(format!(".vitab.tmp.{pid}.{seq}"));
        let mut opts = OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        if private_mode {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private_mode;
        match opts.open(&tmp_path) {
            Ok(file) => return Ok((file, tmp_path)),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
    Err(io::Error::new(
        io::ErrorKind::AlreadyExists,
        "failed to create unique temporary file",
    ))
}

/// Persists data produced by `write_fn` to `path` with atomic sibling-temp commit semantics and
/// commit-time enforcement of [`OverwritePolicy`].
///
/// - [`OverwritePolicy::CreateNew`]: rejects existing paths immediately and commits via atomic
///   non-clobbering link (`hard_link` on Unix), failing with `AlreadyExists` and cleaning up the
///   temp file if another process creates `path` during the write.
/// - [`OverwritePolicy::Replace`]: writes directly to special files (`/dev/null`, FIFOs), resolves
///   symlinks without replacing the link itself, rejects read-only targets before creating a temp
///   file, preserves permissions, and atomically renames the completed temp file into place.
pub fn commit_file_atomically<F>(
    path: &Path,
    policy: OverwritePolicy,
    write_fn: F,
) -> io::Result<usize>
where
    F: FnOnce(File) -> io::Result<usize>,
{
    commit_output(path, policy, write_fn)
}

fn commit_output<T>(
    path: &Path,
    policy: OverwritePolicy,
    write_fn: impl FnOnce(File) -> io::Result<T>,
) -> io::Result<T> {
    if policy == OverwritePolicy::CreateNew {
        if std::fs::symlink_metadata(path).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("file already exists: {}", path.display()),
            ));
        }
        let (file, tmp_path) = create_sibling_temp_file(path, false)?;
        match write_fn(file) {
            Ok(written) => {
                let commit_res = commit_create_new(&tmp_path, path);
                let _ = std::fs::remove_file(&tmp_path);
                commit_res?;
                Ok(written)
            }
            Err(e) => {
                let _ = std::fs::remove_file(&tmp_path);
                Err(e)
            }
        }
    } else {
        match plan_write_target(path)? {
            TargetWritePlan::Direct => {
                let file = File::create(path)?;
                write_fn(file)
            }
            TargetWritePlan::Atomic {
                actual_target,
                existing_perms,
            } => {
                let (file, tmp_path) =
                    create_sibling_temp_file(&actual_target, existing_perms.is_some())?;
                if let Some(perms) = existing_perms
                    && let Err(e) = file.set_permissions(perms)
                {
                    drop(file);
                    let _ = std::fs::remove_file(&tmp_path);
                    return Err(e);
                }
                match write_fn(file) {
                    Ok(written) => {
                        if let Err(e) = std::fs::rename(&tmp_path, &actual_target) {
                            let _ = std::fs::remove_file(&tmp_path);
                            return Err(e);
                        }
                        Ok(written)
                    }
                    Err(e) => {
                        let _ = std::fs::remove_file(&tmp_path);
                        Err(e)
                    }
                }
            }
        }
    }
}

fn commit_create_new(tmp_path: &Path, target: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        match std::fs::hard_link(tmp_path, target) {
            Ok(()) => Ok(()),
            // Filesystems without hard-link support (exFAT, FAT32, SMB, SSHFS, FUSE — macOS
            // returns EOPNOTSUPP/Unsupported; Linux vfat/exfat returns EPERM): re-check target
            // absence and fall back to rename.
            Err(e)
                if e.kind() == io::ErrorKind::Unsupported
                    || e.raw_os_error() == Some(libc::EPERM) =>
            {
                if std::fs::symlink_metadata(target).is_ok() {
                    return Err(io::Error::new(
                        io::ErrorKind::AlreadyExists,
                        format!("file already exists: {}", target.display()),
                    ));
                }
                std::fs::rename(tmp_path, target)
            }
            Err(e) => Err(e),
        }
    }
    #[cfg(not(unix))]
    {
        if std::fs::symlink_metadata(target).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!("file already exists: {}", target.display()),
            ));
        }
        std::fs::rename(tmp_path, target)
    }
}

/// Formats `table` according to `view` as an aligned terminal table in `style`.
pub fn write_pretty<W: Write>(
    w: W,
    table: &DataTable,
    view: &TableView,
    style: PrettyStyle,
) -> std::io::Result<()> {
    write_pretty_scope(w, table, view, ExportScope::AllVisible, style).map(|_| ())
}

/// Formats `scope` of `table` according to `view` as an aligned terminal table in `style`,
/// returning the number of data (or transposed) rows formatted.
pub fn write_pretty_scope<W: Write>(
    w: W,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    style: PrettyStyle,
) -> std::io::Result<usize> {
    let mut writer = BufWriter::with_capacity(IO_BUF_CAPACITY, w);
    let written = if view.transposed {
        write_pretty_transposed(&mut writer, table, view, scope, style)?
    } else {
        write_pretty_normal(&mut writer, table, view, scope, style)?
    };
    writer.flush()?;
    Ok(written)
}

fn infer_output_delimiter(path: &Path, fallback: u8) -> u8 {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let base = name.strip_suffix(".gz").unwrap_or(&name);
    if base.ends_with(".csv") {
        b','
    } else if base.ends_with(".tsv") {
        b'\t'
    } else {
        fallback
    }
}

pub(crate) fn output_delimiter(
    path: &Path,
    input: u8,
    source_path: Option<&Path>,
    specified: Option<u8>,
) -> u8 {
    specified.unwrap_or_else(|| {
        if source_path.is_some_and(|source| is_same_path(path, source)) {
            input
        } else {
            infer_output_delimiter(path, input)
        }
    })
}

pub(crate) fn resolve_inclusive_range(a: usize, b: usize, len: usize) -> std::ops::Range<usize> {
    if len == 0 {
        return 0..0;
    }
    let lo = a.min(b);
    if lo >= len {
        return 0..0;
    }
    let hi = a.max(b).min(len - 1);
    lo..hi + 1
}

fn write_delimited_normal<W: Write>(
    writer: &mut W,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    out_delim: u8,
    metadata: MetadataWrite,
    protection: DelimiterProtection,
) -> std::io::Result<WriteReceipt> {
    if out_delim == b'"' {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "output delimiter cannot be '\"' because it collides with RFC-4180 quoting",
        ));
    }
    let cols = match scope {
        ExportScope::RectBlock { c1, c2, .. }
        | ExportScope::FrontMatterOnly { c1, c2, .. } => {
            &view.col_order[resolve_inclusive_range(c1, c2, view.col_order.len())]
        }
        ExportScope::AllVisible | ExportScope::RowRange(_, _) | ExportScope::Bookmarked => {
            &view.col_order[..]
        }
    };
    let protect_hash = table.bio_format() == BioFormat::Standard;
    let should_write_meta = match scope {
        ExportScope::FrontMatterOnly { include_meta, .. } => include_meta,
        ExportScope::AllVisible => protect_hash && metadata != MetadataWrite::None,
        ExportScope::RowRange(_, _) | ExportScope::RectBlock { .. } | ExportScope::Bookmarked => {
            metadata == MetadataWrite::ForceInclude
        }
    };
    let should_write_header = scope.includes_source_header(table, view);
    let wrote_metadata = if should_write_meta {
        if protect_hash {
            let body_width = if should_write_header
                || (!matches!(scope, ExportScope::FrontMatterOnly { .. })
                    && !view.row_indices.is_empty())
            {
                cols.len()
            } else {
                0
            };
            write_standard_metadata(writer, table, out_delim, body_width)?
        } else {
            let meta = table.meta_lines();
            for line in meta {
                writer.write_all(line.as_bytes())?;
                writer.write_all(b"\n")?;
            }
            !meta.is_empty()
        }
    } else {
        false
    };
    let mut receipt = WriteReceipt {
        wrote_metadata,
        wrote_header: should_write_header,
        ..WriteReceipt::default()
    };
    if cols.is_empty() {
        return Ok(receipt);
    }

    if should_write_header {
        let headers = cols.iter().map(|&c| table.col_name(c).unwrap_or(""));
        let first_quote = protection.quote_first(table.col_name(cols[0]).unwrap_or(""), cols.len(), true);
        write_delimited_row_with_first_quote(
            writer,
            headers.map(Cow::Borrowed),
            out_delim,
            protect_hash,
            wrote_metadata,
            first_quote,
        )?;
    }
    if matches!(scope, ExportScope::FrontMatterOnly { .. }) {
        return Ok(receipt);
    }

    let passthrough_ok = table.bio_format() != BioFormat::Sam && !table.has_quotes()
        && out_delim == table.delimiter()
        && table.extra_col_count() == 0
        && cols.len() == table.base_num_cols()
        && cols.iter().enumerate().all(|(i, &c)| i == c);
    let expected_delims = cols.len().saturating_sub(1);
    let base_cols = table.base_num_cols();
    let base_prefix = cols.iter().copied().filter(|&col| col < base_cols).max()
        .map_or(0, |col| col + 1);
    let mut row_buf = Vec::with_capacity(base_prefix);

    let mut protect_initial_data = protect_hash && table.headers().is_none();
    let mut write_one = |row_idx: u32| -> std::io::Result<()> {
        let protect_hash = std::mem::take(&mut protect_initial_data);
        let protect_blank = protect_hash && wrote_metadata;
        if passthrough_ok
            && let Some(raw) = table.raw_arena_line(row_idx as usize)
        {
            let b = raw.as_bytes();
            if (!protect_hash || !needs_leading_quote(raw))
                && (!protect_blank || !b.trim_ascii().is_empty())
                && !protection.quote_first(raw, cols.len(), protect_hash)
                && memchr::memchr3(b'"', b'\n', b'\r', b).is_none()
                && memchr::memchr_iter(out_delim, b).count() == expected_delims
            {
                writer.write_all(b)?;
                writer.write_all(b"\n")?;
                return Ok(());
            }
        }
        if cols.len() == 1 {
            let cell = table.cell(row_idx as usize, cols[0]);
            write_delimited_field(
                writer, cell.as_ref(), out_delim, protect_hash, protect_blank,
                protection.quote_first(cell.as_ref(), cols.len(), protect_hash),
            )?;
            writer.write_all(b"\n")
        } else {
            let force_first = protection == DelimiterProtection::MarkFirstRecord && protect_hash;
            table.base_row_prefix_into(row_idx as usize, base_prefix, &mut row_buf);
            for (idx, &phys_col) in cols.iter().enumerate() {
                if idx > 0 {
                    writer.write_all(&[out_delim])?;
                }
                let fallback;
                let val = if let Some(val) = row_buf.get(phys_col) {
                    val
                } else {
                    fallback = table.cell(row_idx as usize, phys_col);
                    &fallback
                };
                write_delimited_field(
                    writer,
                    val.as_ref(),
                    out_delim,
                    protect_hash && idx == 0,
                    protect_blank && idx == 0,
                    idx == 0 && force_first,
                )?;
            }
            writer.write_all(b"\n")
        }
    };

    let mut written = 0usize;
    match scope {
        ExportScope::AllVisible => {
            for &row_idx in view.row_indices.iter() {
                write_one(row_idx)?;
                written += 1;
            }
        }
        ExportScope::RowRange(r1, r2) | ExportScope::RectBlock { r1, r2, .. } => {
            let range = resolve_inclusive_range(r1, r2, view.row_indices.len());
            for &row_idx in &view.row_indices[range] {
                write_one(row_idx)?;
                written += 1;
            }
        }
        ExportScope::Bookmarked => {
            for &row_idx in view.row_indices.iter() {
                if view.bookmarked_rows.contains(&row_idx) {
                    write_one(row_idx)?;
                    written += 1;
                }
            }
        }
        ExportScope::FrontMatterOnly { .. } => {}
    }

    receipt.rows_written = written;
    Ok(receipt)
}

fn write_standard_metadata<W: Write>(
    writer: &mut W,
    table: &DataTable,
    delimiter: u8,
    body_width: usize,
) -> io::Result<bool> {
    let mut wrote_metadata = false;
    for record in table.standard_metadata_records() {
        for line in record.split('\n') {
            let raw = line.as_bytes();
            // A projection or delimiter change can make a single-hash comment look like a row.
            // Double-hash comments also make literal quotes safe when the file is reopened.
            let is_safe_comment = raw.starts_with(b"##")
                || (raw.starts_with(b"#")
                    && !raw.contains(&b'"')
                    && match body_width {
                        0 => false,
                        1 => raw.starts_with(b"# ") || raw.starts_with(b"#\t"),
                        _ => memchr::memchr_iter(delimiter, raw).count() + 1 != body_width,
                    });
            if !(is_safe_comment || wrote_metadata && raw.trim_ascii().is_empty()) {
                writer.write_all(b"## ")?;
            }
            writer.write_all(raw)?;
            writer.write_all(b"\n")?;
            wrote_metadata = true;
        }
    }
    Ok(wrote_metadata)
}

fn write_delimited_transposed<W: Write>(
    writer: &mut W,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    out_delim: u8,
    protection: DelimiterProtection,
) -> std::io::Result<usize> {
    let trows = match scope {
        ExportScope::RowRange(r1, r2) | ExportScope::RectBlock { r1, r2, .. } => {
            &view.col_order[resolve_inclusive_range(r1, r2, view.col_order.len())]
        }
        ExportScope::AllVisible | ExportScope::Bookmarked | ExportScope::FrontMatterOnly { .. } => &view.col_order[..],
    };
    if trows.is_empty() {
        return Ok(0);
    }

    let all_tcols = collect_transposed_cols(table, view, matches!(scope, ExportScope::Bookmarked));
    let tcols = match scope {
        ExportScope::RectBlock { c1, c2, .. } => {
            &all_tcols[resolve_inclusive_range(c1, c2, all_tcols.len())]
        }
        ExportScope::AllVisible
        | ExportScope::RowRange(_, _)
        | ExportScope::Bookmarked
        | ExportScope::FrontMatterOnly { .. } => &all_tcols[..],
    };
    if tcols.is_empty() {
        return Ok(0);
    }
    if out_delim == b'"' {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "output delimiter cannot be '\"' because it collides with RFC-4180 quoting",
        ));
    }

    for (idx, &phys_col) in trows.iter().enumerate() {
        let fields = tcols.iter().map(|&tcol| transposed_cell(table, phys_col, tcol));
        let first_quote = (protection == DelimiterProtection::MarkFirstRecord && idx == 0)
            || (protection != DelimiterProtection::None && tcols.len() == 1
                && protection.quote_first(&transposed_cell(table, phys_col, tcols[0]), 1, false));
        write_delimited_row_with_first_quote(
            writer,
            fields,
            out_delim,
            idx == 0 && table.bio_format() == BioFormat::Standard,
            false,
            first_quote,
        )?;
    }

    Ok(trows.len())
}

pub(crate) fn collect_transposed_cols(
    table: &DataTable,
    view: &TableView,
    bookmarked_only: bool,
) -> Vec<TransposedCol> {
    let has_header = table.headers().is_some();
    let mut tcols = Vec::with_capacity(usize::from(has_header) + view.row_indices.len());
    if has_header {
        tcols.push(TransposedCol::Header);
    }
    let mut matched_data = false;
    for &row_idx in view.row_indices.iter() {
        if !bookmarked_only || view.bookmarked_rows.contains(&row_idx) {
            tcols.push(TransposedCol::DataRow(row_idx));
            matched_data = true;
        }
    }
    if bookmarked_only && !matched_data {
        return Vec::new();
    }
    tcols
}

fn transposed_cell<'a>(
    table: &'a DataTable,
    phys_col: usize,
    tcol: TransposedCol,
) -> Cow<'a, str> {
    match tcol {
        TransposedCol::Header => Cow::Borrowed(table.col_name(phys_col).unwrap_or("")),
        TransposedCol::DataRow(row_idx) => table.cell(row_idx as usize, phys_col),
    }
}

pub(crate) fn write_delimited_row<'a, W, I>(
    writer: &mut W, fields: I, delim: u8, protect_hash: bool, protect_blank: bool,
) -> std::io::Result<()>
where
    W: Write,
    I: IntoIterator<Item = Cow<'a, str>>,
{
    write_delimited_row_with_first_quote(writer, fields, delim, protect_hash, protect_blank, false)
}

fn write_delimited_row_with_first_quote<'a, W, I>(
    writer: &mut W, fields: I, delim: u8, protect_hash: bool, protect_blank: bool, force_first: bool,
) -> io::Result<()>
where
    W: Write,
    I: IntoIterator<Item = Cow<'a, str>>,
{
    let mut first = true;
    for field in fields {
        if !first {
            writer.write_all(&[delim])?;
        }
        write_delimited_field(
            writer,
            field.as_ref(),
            delim,
            first && protect_hash,
            first && protect_blank,
            first && force_first,
        )?;
        first = false;
    }
    writer.write_all(b"\n")
}

// A literal U+FEFF exposed by a projection would be stripped as a file BOM.
// Use the same rule for raw passthrough and re-encoded fields.
fn needs_leading_quote(field: &str) -> bool {
    field.starts_with(['#', '\u{feff}'])
}

fn write_delimited_field<W: Write>(
    writer: &mut W, field: &str, delim: u8, protect_hash: bool, protect_blank: bool, force_quote: bool,
) -> std::io::Result<()> {
    let bytes = field.as_bytes();
    // A projected or reclassified record can legitimately begin with a comment marker.
    let needs_quote = force_quote || (protect_hash && needs_leading_quote(field))
        || (protect_blank && bytes.trim_ascii().is_empty())
        || memchr::memchr3(delim, b'"', b'\n', bytes).is_some()
        || memchr::memchr(b'\r', bytes).is_some();
    if !needs_quote {
        return writer.write_all(bytes);
    }

    writer.write_all(b"\"")?;
    let mut first = true;
    for part in bytes.split(|&b| b == b'"') {
        if !first {
            writer.write_all(b"\"\"")?;
        }
        first = false;
        writer.write_all(part)?;
    }
    writer.write_all(b"\"")
}

fn sanitize_pretty_cell<'a>(s: Cow<'a, str>, escape_pipes: bool) -> Cow<'a, str> {
    let needs_sanitize = s.chars().any(|ch| {
        ch == '\n'
            || ch == '\r'
            || ch == '\t'
            || crate::is_unsafe_terminal_char(ch)
            || (escape_pipes && ch == '|')
    });
    if !needs_sanitize {
        return s;
    }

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
            '|' if escape_pipes => {
                for _ in 0..backslash_run {
                    out.push('\\');
                }
                out.push_str("\\|");
                backslash_run = 0;
            }
            c if crate::is_unsafe_terminal_char(c) => {
                let code = c as u32;
                if code <= 0xFF {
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
    Cow::Owned(out)
}

fn write_pretty_normal<W: Write>(
    writer: &mut W,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    style: PrettyStyle,
) -> std::io::Result<usize> {
    let cols = match scope {
        ExportScope::RectBlock { c1, c2, .. }
        | ExportScope::FrontMatterOnly { c1, c2, .. } => {
            &view.col_order[resolve_inclusive_range(c1, c2, view.col_order.len())]
        }
        ExportScope::AllVisible | ExportScope::RowRange(_, _) | ExportScope::Bookmarked => {
            &view.col_order[..]
        }
    };
    if cols.is_empty() {
        return Ok(0);
    }

    let selected_rows: Cow<'_, [u32]> = match scope {
        ExportScope::AllVisible => Cow::Borrowed(&view.row_indices),
        ExportScope::RowRange(r1, r2) | ExportScope::RectBlock { r1, r2, .. } => {
            let range = resolve_inclusive_range(r1, r2, view.row_indices.len());
            Cow::Borrowed(&view.row_indices[range])
        }
        ExportScope::Bookmarked => Cow::Owned(
            view.row_indices
                .iter()
                .copied()
                .filter(|r| view.bookmarked_rows.contains(r))
                .collect(),
        ),
        ExportScope::FrontMatterOnly { .. } => Cow::Borrowed(&[]),
    };

    let has_native_header = scope.includes_source_header(table, view);
    if !has_native_header && selected_rows.is_empty() {
        return Ok(0);
    }

    let escape_pipes = style == PrettyStyle::Markdown;
    let synthetic_headers: Option<Vec<String>> =
        if !has_native_header && style == PrettyStyle::Markdown {
            Some(
                cols.iter()
                    .enumerate()
                    .map(|(i, &phys_col)| {
                        let raw = table
                            .col_name(phys_col)
                            .filter(|s| !s.is_empty())
                            .map(Cow::Borrowed)
                            .unwrap_or_else(|| Cow::Owned(format!("col_{}", i + 1)));
                        sanitize_pretty_cell(raw, escape_pipes).into_owned()
                    })
                    .collect(),
            )
        } else {
            None
        };

    let mut widths = vec![1usize; cols.len()];
    if has_native_header {
        for (i, &phys_col) in cols.iter().enumerate() {
            let cell = sanitize_pretty_cell(
                Cow::Borrowed(table.col_name(phys_col).unwrap_or("")),
                escape_pipes,
            );
            widths[i] = widths[i].max(cell.width());
        }
    } else if let Some(ref synth) = synthetic_headers {
        for (i, hdr) in synth.iter().enumerate() {
            widths[i] = widths[i].max(hdr.width());
        }
    }

    let mut row_buf: Vec<Cow<'_, str>> = Vec::with_capacity(table.num_cols());
    for &row_idx in selected_rows.iter() {
        table.row_cells_into(row_idx as usize, &mut row_buf);
        for (i, &phys_col) in cols.iter().enumerate() {
            let raw = row_buf.get(phys_col).cloned().unwrap_or(Cow::Borrowed(""));
            let cell = sanitize_pretty_cell(raw, escape_pipes);
            widths[i] = widths[i].max(cell.width());
        }
    }

    let header_cells: Option<Vec<Cow<'_, str>>> = if has_native_header {
        Some(
            cols.iter()
                .map(|&phys_col| {
                    sanitize_pretty_cell(
                        Cow::Borrowed(table.col_name(phys_col).unwrap_or("")),
                        escape_pipes,
                    )
                })
                .collect(),
        )
    } else {
        synthetic_headers
            .as_ref()
            .map(|hdrs| hdrs.iter().map(|s| Cow::Borrowed(s.as_str())).collect())
    };

    let align_right: Vec<_> = cols.iter().map(|&col| {
        crate::table::is_col_mostly_numeric(table, &selected_rows, col)
    }).collect();
    render_pretty_table(
        writer,
        style,
        &widths,
        &align_right,
        header_cells,
        selected_rows.iter().map(|&row_idx| {
            cols.iter()
                .map(move |&phys_col| {
                    sanitize_pretty_cell(table.cell(row_idx as usize, phys_col), escape_pipes)
                })
                .collect()
        }),
        !selected_rows.is_empty(),
    )?;
    Ok(selected_rows.len())
}

fn write_pretty_transposed<W: Write>(
    writer: &mut W,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    style: PrettyStyle,
) -> std::io::Result<usize> {
    let trows = match scope {
        ExportScope::RowRange(r1, r2) | ExportScope::RectBlock { r1, r2, .. } => {
            &view.col_order[resolve_inclusive_range(r1, r2, view.col_order.len())]
        }
        ExportScope::AllVisible | ExportScope::Bookmarked | ExportScope::FrontMatterOnly { .. } => &view.col_order[..],
    };
    if trows.is_empty() {
        return Ok(0);
    }
    let all_tcols = collect_transposed_cols(table, view, matches!(scope, ExportScope::Bookmarked));
    let tcols = match scope {
        ExportScope::RectBlock { c1, c2, .. } => {
            &all_tcols[resolve_inclusive_range(c1, c2, all_tcols.len())]
        }
        ExportScope::AllVisible
        | ExportScope::RowRange(_, _)
        | ExportScope::Bookmarked
        | ExportScope::FrontMatterOnly { .. } => &all_tcols[..],
    };
    if tcols.is_empty() {
        return Ok(0);
    }
    const PRETTY_TRANSPOSE_MAX_COLS: usize = 10_000;
    const PRETTY_TRANSPOSE_MAX_CELLS: usize = 5_000_000;
    if tcols.len() > PRETTY_TRANSPOSE_MAX_COLS
        || trows.len().saturating_mul(tcols.len()) > PRETTY_TRANSPOSE_MAX_CELLS
    {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "transposed pretty output too large ({} rows x {} cols; limits: {} cols / {} cells) — apply --head, --filter, or --cut first",
                trows.len(),
                tcols.len(),
                PRETTY_TRANSPOSE_MAX_COLS,
                PRETTY_TRANSPOSE_MAX_CELLS
            ),
        ));
    }

    let escape_pipes = style == PrettyStyle::Markdown;
    let synthetic_headers: Option<Vec<String>> = if style == PrettyStyle::Markdown {
        Some((1..=tcols.len()).map(|i| format!("col_{i}")).collect())
    } else {
        None
    };

    let mut widths = vec![1usize; tcols.len()];
    if let Some(ref synth) = synthetic_headers {
        for (i, hdr) in synth.iter().enumerate() {
            widths[i] = widths[i].max(hdr.width());
        }
    }
    for &phys_col in trows {
        for (i, &tcol) in tcols.iter().enumerate() {
            let cell = sanitize_pretty_cell(transposed_cell(table, phys_col, tcol), escape_pipes);
            widths[i] = widths[i].max(cell.width());
        }
    }

    let header_cells: Option<Vec<Cow<'_, str>>> = synthetic_headers
        .as_ref()
        .map(|hdrs| hdrs.iter().map(|s| Cow::Borrowed(s.as_str())).collect());

    render_pretty_table(
        writer,
        style,
        &widths,
        &[],
        header_cells,
        trows.iter().map(|&phys_col| {
            tcols
                .iter()
                .map(|&tcol| {
                    sanitize_pretty_cell(transposed_cell(table, phys_col, tcol), escape_pipes)
                })
                .collect()
        }),
        true,
    )?;
    Ok(trows.len())
}

fn render_pretty_table<'a, W, I>(
    writer: &mut W,
    style: PrettyStyle,
    widths: &[usize],
    align_right: &[bool],
    header: Option<Vec<Cow<'a, str>>>,
    rows: I,
    has_body_rows: bool,
) -> std::io::Result<()>
where
    W: Write,
    I: IntoIterator<Item = Vec<Cow<'a, str>>>,
{
    match style {
        PrettyStyle::Rounded => {
            write_rule(writer, widths, &[], '╭', '─', '┬', '╮')?;
            if let Some(hdr) = header {
                write_boxed_row(writer, &hdr, widths, &[], '│', '│', '│')?;
                if has_body_rows {
                    write_rule(writer, widths, &[], '├', '─', '┼', '┤')?;
                }
            }
            for row in rows {
                write_boxed_row(writer, &row, widths, align_right, '│', '│', '│')?;
            }
            write_rule(writer, widths, &[], '╰', '─', '┴', '╯')?;
        }
        PrettyStyle::Ascii => {
            write_rule(writer, widths, &[], '+', '-', '+', '+')?;
            if let Some(hdr) = header {
                write_boxed_row(writer, &hdr, widths, &[], '|', '|', '|')?;
                if has_body_rows {
                    write_rule(writer, widths, &[], '+', '-', '+', '+')?;
                }
            }
            for row in rows {
                write_boxed_row(writer, &row, widths, align_right, '|', '|', '|')?;
            }
            write_rule(writer, widths, &[], '+', '-', '+', '+')?;
        }
        PrettyStyle::Markdown => {
            if let Some(hdr) = header {
                write_boxed_row(writer, &hdr, widths, &[], '|', '|', '|')?;
                write_rule(writer, widths, align_right, '|', '-', '|', '|')?;
            }
            for row in rows {
                write_boxed_row(writer, &row, widths, align_right, '|', '|', '|')?;
            }
        }
        PrettyStyle::Plain => {
            if let Some(hdr) = header {
                write_plain_row(writer, &hdr, widths, &[])?;
            }
            for row in rows {
                write_plain_row(writer, &row, widths, align_right)?;
            }
        }
    }
    Ok(())
}

fn write_rule<W: Write>(
    writer: &mut W,
    widths: &[usize],
    align_right: &[bool],
    left: char,
    fill: char,
    mid: char,
    right: char,
) -> std::io::Result<()> {
    let mut line = String::new();
    line.push(left);
    for (i, &w) in widths.iter().enumerate() {
        if i > 0 {
            line.push(mid);
        }
        let right = usize::from(align_right.get(i) == Some(&true));
        line.extend(std::iter::repeat_n(fill, (w + 2 - right).max(3)));
        if right > 0 {
            line.push(':');
        }
    }
    line.push(right);
    line.push('\n');
    writer.write_all(line.as_bytes())
}

fn write_boxed_row<W: Write>(
    writer: &mut W,
    cells: &[Cow<'_, str>],
    widths: &[usize],
    align_right: &[bool],
    left: char,
    sep: char,
    right: char,
) -> std::io::Result<()> {
    let mut line = String::new();
    line.push(left);
    for (i, (cell, &w)) in cells.iter().zip(widths.iter()).enumerate() {
        if i > 0 {
            line.push(sep);
        }
        let pad = w.saturating_sub(cell.width());
        let leading = if align_right.get(i) == Some(&true) { pad } else { 0 };
        line.extend(std::iter::repeat_n(' ', leading + 1));
        line.push_str(cell.as_ref());
        line.extend(std::iter::repeat_n(' ', pad - leading + 1));
    }
    line.push(right);
    line.push('\n');
    writer.write_all(line.as_bytes())
}

fn write_plain_row<W: Write>(
    writer: &mut W,
    cells: &[Cow<'_, str>],
    widths: &[usize],
    align_right: &[bool],
) -> std::io::Result<()> {
    let mut line = String::new();
    let last_idx = cells.len().saturating_sub(1);
    for (i, (cell, &w)) in cells.iter().zip(widths.iter()).enumerate() {
        let pad = w.saturating_sub(cell.width());
        let leading = if align_right.get(i) == Some(&true) { pad } else { 0 };
        line.extend(std::iter::repeat_n(' ', leading));
        line.push_str(cell.as_ref());
        if i < last_idx {
            line.extend(std::iter::repeat_n(' ', pad - leading + 2));
        }
    }
    line.push('\n');
    writer.write_all(line.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::{CutItem, CutSpec, PipelineOp, TableView, run_pipeline};
    use crate::table::{DataTable, LoadOptions};

    #[test]
    fn pure_matrix_transpose_round_trips_losslessly() {
        let raw = "chrom\tpos\n1\t100\n2\t200\n";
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
        let mut v = TableView::initial(&t);
        v.transposed = true;
        let mut buf = Vec::new();
        let rows = write_delimited(&mut buf, &t, &v, ExportScope::AllVisible, b'\t').unwrap();
        assert_eq!(rows, 2);
        assert_eq!(
            String::from_utf8(buf.clone()).unwrap(),
            "chrom\t1\t2\npos\t100\t200\n"
        );

        let t2 = DataTable::from_reader(
            &buf[..],
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: false,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        let mut v2 = TableView::initial(&t2);
        v2.transposed = true;
        let mut back = Vec::new();
        let back_rows =
            write_delimited(&mut back, &t2, &v2, ExportScope::AllVisible, b'\t').unwrap();
        assert_eq!(back_rows, 3);
        assert_eq!(String::from_utf8(back).unwrap(), raw);
    }

    #[test]
    fn exports_rect_block_row_range_and_pretty_markdown() {
        let raw = "a\tb\tc\n1\t2\t3\n4\t5\t6\n";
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
        let v = TableView::initial(&t);
        let mut rect = Vec::new();
        let rows = write_delimited(
            &mut rect,
            &t,
            &v,
            ExportScope::RectBlock {
                r1: 0,
                r2: 0,
                c1: 1,
                c2: 2,
            },
            b',',
        )
        .unwrap();
        assert_eq!(rows, 1);
        assert_eq!(String::from_utf8(rect).unwrap(), "b,c\n2,3\n");

        let mut pretty = Vec::new();
        write_pretty(&mut pretty, &t, &v, PrettyStyle::Markdown).unwrap();
        let md = String::from_utf8(pretty).unwrap();
        assert!(md.contains("| a | b | c |\n|---:|---:|---:|"));
    }

    #[test]
    fn minimal_rfc4180_quoting_and_crlf_normalization_and_ragged_padding() {
        let raw = "h1,h2,h3\r\n\"plain\",\"has,comma\",\"say \"\"hi\"\"\"\r\n\"multi\nline\"\r\n";
        let t = DataTable::from_reader(
            raw.as_bytes(),
            false,
            LoadOptions {
                delimiter: b',',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        let v = TableView::initial(&t);

        let mut csv_out = Vec::new();
        let rows = write_delimited(&mut csv_out, &t, &v, ExportScope::AllVisible, b',').unwrap();
        assert_eq!(rows, 2);
        assert_eq!(
            String::from_utf8(csv_out).unwrap(),
            "h1,h2,h3\nplain,\"has,comma\",\"say \"\"hi\"\"\"\n\"multi\nline\",,\n"
        );

        let mut tsv_out = Vec::new();
        write_delimited(&mut tsv_out, &t, &v, ExportScope::AllVisible, b'\t').unwrap();
        // Comma is not quoted when out_delim is tab; embedded newline and quotes still are.
        assert_eq!(
            String::from_utf8(tsv_out).unwrap(),
            "h1\th2\th3\nplain\thas,comma\t\"say \"\"hi\"\"\"\n\"multi\nline\"\t\t\n"
        );
    }

    #[test]
    fn leading_bom_in_a_field_survives_projection_and_reopening() {
        for (raw, has_header, skip) in [
            ("\"\u{feff}id\"\tlabel\n1\tA\n", true, 0),
            ("\"\u{feff}123\"\nsecond\n", false, 0),
            ("first\t1\n\u{feff}#literal\t2\nlast\t3\n", false, 1),
        ] {
            let opts = LoadOptions { has_header, ..Default::default() };
            let table = DataTable::from_reader(raw.as_bytes(), false, opts).unwrap();
            let view = TableView::initial(&table);
            let scope = if skip == 0 {
                ExportScope::AllVisible
            } else {
                ExportScope::RowRange(skip, table.num_rows() - 1)
            };
            let mut bytes = Vec::new();
            write_delimited(&mut bytes, &table, &view, scope, b'\t').unwrap();
            let reopened = DataTable::from_reader(bytes.as_slice(), false, opts).unwrap();
            assert_eq!(reopened.headers(), table.headers());
            assert_eq!(reopened.num_rows(), table.num_rows() - skip);
            for row in 0..reopened.num_rows() {
                assert_eq!(reopened.row_cells(row), table.row_cells(row + skip));
            }
        }
    }

    #[test]
    fn edited_roles_roundtrip_comment_like_headers_and_first_data_rows() {
        let mut table = DataTable::from_reader(
            b"## report\nname\tscore\na\t1\n".as_slice(),
            false,
            LoadOptions::default(),
        ).unwrap();
        let promoted = table.layout_for_roles(0, true);
        table.restore_row_layout(promoted);
        for has_header in [true, false] {
            if !has_header {
                let demoted = table.layout_for_roles(0, false);
                table.restore_row_layout(demoted);
            }
            let mut bytes = Vec::new();
            write_delimited(&mut bytes, &table, &TableView::initial(&table), ExportScope::AllVisible, b'\t').unwrap();
            assert!(bytes.starts_with(b"\"## report\"\t"));
            let opts = LoadOptions { has_header, ..Default::default() };
            let reopened = DataTable::from_reader(bytes.as_slice(), false, opts).unwrap();
            assert_eq!(reopened.headers().is_some(), has_header);
            assert_eq!(reopened.num_cols(), table.num_cols());
            assert_eq!(reopened.col_name(0), table.col_name(0));
            assert_eq!(reopened.num_rows(), table.num_rows());
            assert_eq!(reopened.row_cells(0), table.row_cells(0));
            let mut written_again = Vec::new();
            write_delimited(&mut written_again, &reopened, &TableView::initial(&reopened), ExportScope::AllVisible, b'\t').unwrap();
            assert!(written_again.starts_with(b"\"## report\"\t"));
        }
    }

    #[test]
    fn delimited_exports_match_for_raw_and_owned_rows_and_round_trip() {
        for input in [
            "id\tattr\tnote\r\n1\tName=a,b\t\r\n2\tName=b\r\n3\tName=c\tplain\r\n",
            "id\tattr\tnote\r\n1\tName=a,b\t\r\n2\tName=b\r\n3\tName=c\t\"line\r\nwith \"\"quotes\"\"\"\r\n",
        ] {
            let opts = LoadOptions::default();
            let mut arena = DataTable::from_reader(input.as_bytes(), false, opts).unwrap();
            let mut owned = DataTable::from_owned(
                arena.headers().map(<[String]>::to_vec),
                (0..arena.num_rows())
                    .map(|row| arena.row_cells(row).into_iter().map(Cow::into_owned).collect())
                    .collect(),
                b'\t',
                opts.quote,
            );
            let mut a = TableView::initial(&arena);
            let mut b = TableView::initial(&owned);
            for (columns, delimiter) in [(vec![0, 1, 2], b'\t'), (vec![2, 0], b',')] {
                a.col_order.clone_from(&columns);
                b.col_order = columns;
                assert_delimited_roundtrip(&arena, &a, &owned, &b, delimiter);
            }
            let a = TableView::initial(&arena);
            let b = TableView::initial(&owned);
            let (a, _) = crate::ops::apply_unpack(&mut arena, &a, 1, None, false).unwrap();
            let (b, _) = crate::ops::apply_unpack(&mut owned, &b, 1, None, false).unwrap();
            assert_delimited_roundtrip(&arena, &a, &owned, &b, b',');
        }
    }

    fn assert_delimited_roundtrip(
        arena: &DataTable,
        a: &TableView,
        owned: &DataTable,
        b: &TableView,
        delimiter: u8,
    ) {
        let export = |table, view| {
            let mut bytes = Vec::new();
            assert_eq!(write_delimited(&mut bytes, table, view, ExportScope::AllVisible, delimiter).unwrap(), 3);
            bytes
        };
        let bytes = export(arena, a);
        assert_eq!(bytes, export(owned, b));
        let read = DataTable::from_reader(
            bytes.as_slice(),
            false,
            LoadOptions { delimiter, ..LoadOptions::default() },
        ).unwrap();
        assert_eq!(read.num_rows(), 3);
        assert_eq!(read.num_cols(), a.col_order.len());
        for (out_col, &phys_col) in a.col_order.iter().enumerate() {
            assert_eq!(read.col_name(out_col), arena.col_name(phys_col));
            for (out_row, &phys_row) in a.row_indices.iter().enumerate() {
                assert_eq!(read.cell(out_row, out_col), arena.cell(phys_row as usize, phys_col));
            }
        }
    }

    #[test]
    fn row_range_bookmarked_and_reordered_columns() {
        let raw = "a\tb\tc\n10\t20\t30\n40\t50\t60\n70\t80\t90\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let (t, mut v, _) = run_pipeline(
            t,
            &[PipelineOp::Cut(CutSpec::Select(vec![
                CutItem::Name("c".to_string()),
                CutItem::Name("a".to_string()),
            ]))],
        )
        .unwrap();
        v.bookmarked_rows.insert(2);
        v.bookmarked_rows.insert(0);

        let mut range_buf = Vec::new();
        let n = write_delimited(
            &mut range_buf,
            &t,
            &v,
            ExportScope::RowRange(2, 1),
            b'\t',
        )
        .unwrap();
        assert_eq!(n, 2);
        assert_eq!(
            String::from_utf8(range_buf).unwrap(),
            "c\ta\n60\t40\n90\t70\n"
        );

        let mut bm_buf = Vec::new();
        let bm_n =
            write_delimited(&mut bm_buf, &t, &v, ExportScope::Bookmarked, b'\t').unwrap();
        assert_eq!(bm_n, 2);
        assert_eq!(
            String::from_utf8(bm_buf).unwrap(),
            "c\ta\n30\t10\n90\t70\n"
        );

        // Out-of-bounds range yields header only and 0 data rows.
        let mut oob_buf = Vec::new();
        let oob_n =
            write_delimited(&mut oob_buf, &t, &v, ExportScope::RowRange(10, 20), b'\t').unwrap();
        assert_eq!(oob_n, 0);
        assert_eq!(String::from_utf8(oob_buf).unwrap(), "c\ta\n");
    }

    #[test]
    fn transposed_rect_block_and_bookmarked() {
        let raw = "id\tval\nalpha\t1\nbeta\t2\ngamma\t3\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let mut v = TableView::initial(&t);
        v.transposed = true;
        v.bookmarked_rows.insert(0);
        v.bookmarked_rows.insert(2);

        let mut rect = Vec::new();
        let n = write_delimited(
            &mut rect,
            &t,
            &v,
            ExportScope::RectBlock {
                r1: 1,
                r2: 1,
                c1: 0,
                c2: 2,
            },
            b'\t',
        )
        .unwrap();
        assert_eq!(n, 1);
        assert_eq!(String::from_utf8(rect).unwrap(), "val\t1\t2\n");

        let mut bm = Vec::new();
        let bm_n = write_delimited(&mut bm, &t, &v, ExportScope::Bookmarked, b'\t').unwrap();
        assert_eq!(bm_n, 2);
        assert_eq!(
            String::from_utf8(bm).unwrap(),
            "id\talpha\tgamma\nval\t1\t3\n"
        );
    }

    #[test]
    fn write_to_path_infers_delimiter_and_gzips() {
        let dir = std::env::temp_dir().join(format!("vitab_writer_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let raw = "x\ty\n1\t2\n3\t4\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let v = TableView::initial(&t);

        let csv_gz = dir.join("out.csv.gz");
        let n_csv = write_to_path(&csv_gz, &t, &v, ExportScope::AllVisible, None).unwrap();
        assert_eq!(n_csv, 2);
        let read_csv = DataTable::from_path(
            &csv_gz,
            LoadOptions {
                delimiter: b',',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        assert_eq!(read_csv.num_rows(), 2);
        assert_eq!(read_csv.cell(1, 1), "4");

        // Non-csv/tsv extension falls back to table's delimiter.
        let txt_path = dir.join("out.txt");
        write_to_path(&txt_path, &t, &v, ExportScope::AllVisible, None).unwrap();
        assert_eq!(std::fs::read_to_string(&txt_path).unwrap(), raw);

        // Explicit delimiter overrides extension.
        let pipe_csv = dir.join("custom.csv");
        write_to_path(&pipe_csv, &t, &v, ExportScope::AllVisible, Some(b'|')).unwrap();
        assert_eq!(
            std::fs::read_to_string(&pipe_csv).unwrap(),
            "x|y\n1|2\n3|4\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn write_pretty_handles_styles_cjk_widths_and_empty_tables() {
        let raw = "name\tnote\n中文\tok\na\tline1\nline2\n";
        let raw_quoted = "name\tnote\n中文\tok\na\t\"line1\nline2\"\n";
        let _ = raw;
        let t = DataTable::from_reader(raw_quoted.as_bytes(), false, LoadOptions::default())
            .unwrap();
        let v = TableView::initial(&t);

        let mut rounded = Vec::new();
        write_pretty(&mut rounded, &t, &v, PrettyStyle::Rounded).unwrap();
        let rounded_s = String::from_utf8(rounded).unwrap();
        assert!(rounded_s.starts_with("╭──────┬─────────────╮\n"));
        assert!(rounded_s.contains("│ 中文 │ ok          │\n"));
        assert!(rounded_s.contains("│ a    │ line1 line2 │\n"));
        assert!(rounded_s.ends_with("╰──────┴─────────────╯\n"));

        let mut ascii = Vec::new();
        write_pretty(&mut ascii, &t, &v, PrettyStyle::Ascii).unwrap();
        let ascii_s = String::from_utf8(ascii).unwrap();
        assert!(ascii_s.starts_with("+------+-------------+\n"));
        assert!(ascii_s.contains("| 中文 | ok          |\n"));

        let mut plain = Vec::new();
        write_pretty(&mut plain, &t, &v, PrettyStyle::Plain).unwrap();
        let plain_s = String::from_utf8(plain).unwrap();
        assert_eq!(
            plain_s,
            "name  note\n中文  ok\na     line1 line2\n"
        );

        // 0-row table with headers does not panic in delimited or pretty.
        let empty_hdr = DataTable::from_reader("a\tb\n".as_bytes(), false, LoadOptions::default())
            .unwrap();
        let empty_hdr_v = TableView::initial(&empty_hdr);
        let mut out_delim = Vec::new();
        assert_eq!(
            write_delimited(
                &mut out_delim,
                &empty_hdr,
                &empty_hdr_v,
                ExportScope::AllVisible,
                b'\t'
            )
            .unwrap(),
            0
        );
        assert_eq!(String::from_utf8(out_delim).unwrap(), "a\tb\n");

        for style in [
            PrettyStyle::Rounded,
            PrettyStyle::Plain,
            PrettyStyle::Ascii,
            PrettyStyle::Markdown,
        ] {
            let mut buf = Vec::new();
            write_pretty(&mut buf, &empty_hdr, &empty_hdr_v, style).unwrap();
            assert!(!buf.is_empty());
        }

        // Completely empty 0-row, 0-col table does not panic and emits nothing.
        let empty_all = DataTable::from_reader("".as_bytes(), false, LoadOptions::default()).unwrap();
        let empty_all_v = TableView::initial(&empty_all);
        let mut buf = Vec::new();
        assert_eq!(
            write_delimited(
                &mut buf,
                &empty_all,
                &empty_all_v,
                ExportScope::AllVisible,
                b'\t'
            )
            .unwrap(),
            0
        );
        assert!(buf.is_empty());
        write_pretty(&mut buf, &empty_all, &empty_all_v, PrettyStyle::Rounded).unwrap();
        assert!(buf.is_empty());
    }

    #[test]
    fn write_pretty_transposed_and_markdown_pipe_escaping() {
        let raw = "col\tval\na|b\t1\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let mut v = TableView::initial(&t);

        let mut md_normal = Vec::new();
        write_pretty(&mut md_normal, &t, &v, PrettyStyle::Markdown).unwrap();
        let md_s = String::from_utf8(md_normal).unwrap();
        assert_eq!(
            md_s,
            "| col  | val |\n|------|----:|\n| a\\|b |   1 |\n"
        );

        v.transposed = true;
        let mut rounded_tr = Vec::new();
        write_pretty(&mut rounded_tr, &t, &v, PrettyStyle::Rounded).unwrap();
        assert_eq!(
            String::from_utf8(rounded_tr).unwrap(),
            "╭─────┬─────╮\n│ col │ a|b │\n│ val │ 1   │\n╰─────┴─────╯\n"
        );

        let mut md_tr = Vec::new();
        write_pretty(&mut md_tr, &t, &v, PrettyStyle::Markdown).unwrap();
        assert_eq!(
            String::from_utf8(md_tr).unwrap(),
            "| col_1 | col_2 |\n|-------|-------|\n| col   | a\\|b  |\n| val   | 1     |\n"
        );
    }

    #[test]
    fn write_pretty_scope_supports_row_range_rect_block_and_bookmarked() {
        let raw = "a\tb\tc\n1\tx\tp\n2\ty\tq\n3\tz\tr\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let mut v = TableView::initial(&t);
        v.bookmarked_rows.insert(0);
        v.bookmarked_rows.insert(2);

        let mut rr = Vec::new();
        let n_rr = write_pretty_scope(
            &mut rr,
            &t,
            &v,
            ExportScope::RowRange(0, 1),
            PrettyStyle::Markdown,
        )
        .unwrap();
        assert_eq!(n_rr, 2);
        assert_eq!(
            String::from_utf8(rr).unwrap(),
            "| a | b | c |\n|---:|---|---|\n| 1 | x | p |\n| 2 | y | q |\n"
        );

        let mut rect = Vec::new();
        let n_rect = write_pretty_scope(
            &mut rect,
            &t,
            &v,
            ExportScope::RectBlock {
                r1: 1,
                r2: 2,
                c1: 1,
                c2: 2,
            },
            PrettyStyle::Markdown,
        )
        .unwrap();
        assert_eq!(n_rect, 2);
        assert_eq!(
            String::from_utf8(rect).unwrap(),
            "| b | c |\n|---|---|\n| y | q |\n| z | r |\n"
        );

        let mut bm = Vec::new();
        let n_bm = write_pretty_scope(
            &mut bm,
            &t,
            &v,
            ExportScope::Bookmarked,
            PrettyStyle::Markdown,
        )
        .unwrap();
        assert_eq!(n_bm, 2);
        assert_eq!(
            String::from_utf8(bm).unwrap(),
            "| a | b | c |\n|---:|---|---|\n| 1 | x | p |\n| 3 | z | r |\n"
        );
    }

    #[test]
    fn markdown_escapes_backslash_before_pipe_and_transposed_zero_bookmarks_writes_nothing() {
        let raw = "col\tval\na\\|b\ta\\\\|c\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let mut v = TableView::initial(&t);

        let mut md = Vec::new();
        write_pretty(&mut md, &t, &v, PrettyStyle::Markdown).unwrap();
        let out = String::from_utf8(md).unwrap();
        assert!(out.contains(r"a\\\|b"), "expected doubled backslash + escaped pipe, got: {out}");
        assert!(out.contains(r"a\\\\\|c"), "expected 4 backslashes + escaped pipe, got: {out}");

        // Transposed view with 0 bookmarked rows writes nothing and returns 0
        v.transposed = true;
        let mut del = Vec::new();
        let n_del = write_delimited(&mut del, &t, &v, ExportScope::Bookmarked, b'\t').unwrap();
        assert_eq!(n_del, 0);
        assert!(del.is_empty());

        let mut pr = Vec::new();
        let n_pr = write_pretty_scope(&mut pr, &t, &v, ExportScope::Bookmarked, PrettyStyle::Markdown).unwrap();
        assert_eq!(n_pr, 0);
        assert!(pr.is_empty());
    }

    #[test]
    fn markdown_headerless_table_uses_unpacked_col_names_and_escapes_pipes() {
        let raw = "chr1\tID=g1;Name=TP53\nchr2\tID=g2;Name=MTOR\n";
        let mut t = DataTable::from_reader(
            raw.as_bytes(),
            false,
            LoadOptions {
                has_header: false,
                ..LoadOptions::default()
            },
        )
        .unwrap();
        let v0 = TableView::initial(&t);
        let (mut v1, _) = crate::ops::apply_unpack(&mut t, &v0, 1, None, false).unwrap();
        let pipe_col = t.append_column("a|b".to_string(), vec!["x".into(), "y".into()]);
        v1.col_order.push(pipe_col);

        let mut md = Vec::new();
        write_pretty(&mut md, &t, &v1, PrettyStyle::Markdown).unwrap();
        let out = String::from_utf8(md).unwrap();
        let first_line = out.lines().next().unwrap();
        assert_eq!(first_line, r"| col_1 | ID | Name | a\|b |");
    }

    #[test]
    #[cfg(unix)]
    fn atomic_write_preserves_symlink_chains_even_when_the_destination_does_not_exist() {
        use std::os::unix::fs::symlink;
        let dir = tempfile::tempdir().unwrap();
        let link = dir.path().join("export.tsv");
        let folder = dir.path().join("output");
        std::fs::create_dir(&folder).unwrap();
        let intermediate = folder.join("latest.tsv");
        let file = folder.join("result.tsv");
        symlink("output/latest.tsv", &link).unwrap();
        symlink("result.tsv", &intermediate).unwrap();
        for before in [None, Some("previous\n")] {
            if let Some(text) = before {
                std::fs::write(&file, text).unwrap();
            }
            let err = commit_file_atomically(&link, OverwritePolicy::Replace, |mut writer| {
                writer.write_all(b"partial")?;
                Err(io::Error::other("simulated disk full"))
            }).unwrap_err();
            assert!(err.to_string().contains("simulated disk full"));
            assert_eq!(std::fs::read_to_string(&file).ok().as_deref(), before);
            commit_file_atomically(&link, OverwritePolicy::Replace, |mut writer| {
                writer.write_all(b"complete\n")?;
                Ok(1)
            }).unwrap();
            assert_eq!(std::fs::read_to_string(&file).unwrap(), "complete\n");
            assert!(link.is_symlink() && intermediate.is_symlink());
            assert_eq!(std::fs::read_dir(&folder).unwrap().count(), 2);
        }
    }

    #[test]
    fn atomic_write_preserves_old_file_on_error_and_rejects_readonly_target() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "vitab_atomic_write_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("data.tsv");
        std::fs::write(&target, "original-content\n").unwrap();

        // Simulated mid-write failure leaves existing target intact and removes temp file
        let err = commit_file_atomically(&target, OverwritePolicy::Replace, |mut f| {
            f.write_all(b"partial-corrupt")?;
            Err(io::Error::other("simulated disk full"))
        })
        .unwrap_err();
        assert!(err.to_string().contains("simulated disk full"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original-content\n");
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with(".vitab.tmp."))
            .collect();
        assert!(leftovers.is_empty(), "temp file leaked: {leftovers:?}");

        // Read-only target is rejected with PermissionDenied before temp file creation
        let mut perms = std::fs::metadata(&target).unwrap().permissions();
        perms.set_readonly(true);
        std::fs::set_permissions(&target, perms.clone()).unwrap();

        let t = DataTable::from_reader(b"a\tb\n1\t2\n".as_slice(), false, LoadOptions::default())
            .unwrap();
        let v = TableView::initial(&t);
        let ro_err = write_to_path(&target, &t, &v, ExportScope::AllVisible, None).unwrap_err();
        assert_eq!(ro_err.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "original-content\n");

        // Restore writable permissions so cleanup succeeds
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        // Special device (/dev/null) writes directly without rename
        #[cfg(unix)]
        {
            let n = write_to_path(
                Path::new("/dev/null"),
                &t,
                &v,
                ExportScope::AllVisible,
                None,
            )
            .unwrap();
            assert_eq!(n, 1);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn pretty_escapes_terminal_control_sequences_while_tsv_preserves_raw_bytes() {
        let osc52 = "\x1b]52;c;YWJj\x07";
        let raw = format!("id\tpayload\n1\t{osc52}\n2\t\u{009b}31mred\n");
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let v = TableView::initial(&t);

        let mut pretty = Vec::new();
        write_pretty(&mut pretty, &t, &v, PrettyStyle::Rounded).unwrap();
        let pretty_str = String::from_utf8(pretty).unwrap();
        assert!(!pretty_str.contains('\x1b'), "ESC leaked: {pretty_str:?}");
        assert!(!pretty_str.contains('\x07'), "BEL leaked: {pretty_str:?}");
        assert!(!pretty_str.contains('\u{009b}'), "C1 CSI leaked: {pretty_str:?}");
        assert!(pretty_str.contains("\\x1b]52;c;YWJj\\x07"));
        assert!(pretty_str.contains("\\x9b31mred"));

        // Raw delimited TSV export preserves exact bytes
        let mut tsv = Vec::new();
        write_delimited(&mut tsv, &t, &v, ExportScope::AllVisible, b'\t').unwrap();
        let tsv_str = String::from_utf8(tsv).unwrap();
        assert_eq!(tsv_str, raw);
    }

    #[test]
    fn write_delimited_normal_handles_reordered_duplicate_ragged_single_and_extra_cols() {
        let raw = "a\tb\tc\n1\t2\t3\n4\t5\n";
        let mut t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let extra = t.append_column("d".into(), vec!["x".into(), "y".into()]);
        assert_eq!(extra, 3);

        // Reordered + duplicate + ragged + extra column
        let mut v = TableView::initial(&t);
        v.col_order = vec![3, 2, 0, 2];
        let mut buf = Vec::new();
        let n = write_delimited(&mut buf, &t, &v, ExportScope::AllVisible, b'\t').unwrap();
        assert_eq!(n, 2);
        assert_eq!(
            String::from_utf8(buf).unwrap(),
            "d\tc\ta\tc\nx\t3\t1\t3\ny\t\t4\t\n"
        );

        v.col_order = vec![extra, extra];
        let mut derived = Vec::new();
        write_delimited(&mut derived, &t, &v, ExportScope::AllVisible, b'\t').unwrap();
        assert_eq!(derived, b"d\td\nx\tx\ny\ty\n");

        // Single-column fast path
        v.col_order = vec![2];
        let mut single = Vec::new();
        let n1 = write_delimited(&mut single, &t, &v, ExportScope::AllVisible, b'\t').unwrap();
        assert_eq!(n1, 2);
        assert_eq!(String::from_utf8(single).unwrap(), "c\n3\n\n");
    }

    #[test]
    fn create_new_commit_does_not_clobber_concurrently_created_file() {
        let dir = std::env::temp_dir().join(format!(
            "vitab_f1_race_{}_{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("race.tsv");

        let err = commit_file_atomically(&target, OverwritePolicy::CreateNew, |mut f| {
            f.write_all(b"OUR_TABLE_CONTENT\n")?;
            f.flush()?;
            // Simulate another task creating `race.tsv` after our temp file was written.
            std::fs::write(&target, b"EXTERNAL_RESULT_DO_NOT_CLOBBER")?;
            Ok(1)
        })
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(
            std::fs::read(&target).unwrap(),
            b"EXTERNAL_RESULT_DO_NOT_CLOBBER"
        );
        // No leftover `.vitab.tmp.*` files.
        let leftovers: Vec<_> = std::fs::read_dir(&dir)
            .unwrap()
            .filter_map(Result::ok)
            .filter(|e| e.file_name().to_string_lossy().starts_with(".vitab.tmp."))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r1_rejects_unsupported_compressed_output_extensions() {
        let dir = std::env::temp_dir().join(format!(
            "vitab_r1_comp_out_{}_{}",
            std::process::id(),
            TMP_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let t = DataTable::from_owned(
            Some(vec!["a".into()]),
            vec![vec!["1".into()]],
            b'\t',
            None,
        );
        let v = TableView::initial(&t);

        for ext in ["out.tsv.zst", "out.tsv.zstd", "out.tsv.bz2", "out.tsv.xz", "out.tsv.bgz"] {
            let p = dir.join(ext);
            let err = write_to_path(&p, &t, &v, ExportScope::AllVisible, None).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::Unsupported, "ext={ext}");
            assert!(!p.exists(), "must not create file for {ext}");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
