use std::path::{Path, PathBuf};

use crate::ops::TableView;
use crate::table::DataTable;
use crate::writer::ExportScope;
#[cfg(feature = "excel")]
use crate::writer::{TransposedCol, collect_transposed_cols, resolve_inclusive_range};

/// Returns `true` if `path` has a supported Excel/spreadsheet extension
/// (`.xlsx`, `.xlsm`, `.xls`, `.xlsb`, `.ods`, case-insensitive).
pub fn is_excel_path(path: &Path) -> bool {
    is_xlsx_path(path) || is_legacy_excel_path(path)
}

/// Returns `true` if `path` has a `.xlsx` extension (case-insensitive).
pub fn is_xlsx_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("xlsx"))
}

/// Returns `true` if `path` has a legacy/read-only spreadsheet extension
/// (`.xlsm`, `.xls`, `.xlsb`, `.ods`, case-insensitive).
pub fn is_legacy_excel_path(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| {
            e.eq_ignore_ascii_case("xlsm")
                || e.eq_ignore_ascii_case("xls")
                || e.eq_ignore_ascii_case("xlsb")
                || e.eq_ignore_ascii_case("ods")
        })
}

/// Selector for choosing a worksheet within an Excel/spreadsheet workbook.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SheetSelector {
    /// Select sheet by name (exact match, or unique case-insensitive fallback).
    Name(String),
    /// Select sheet by 1-based index.
    Index(usize),
}

/// Metadata tracking an opened Excel/spreadsheet workbook and its active sheet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExcelWorkbookMeta {
    pub path: PathBuf,
    pub sheets: Vec<String>,
    pub active_index: usize,
    pub has_header: bool,
}

impl ExcelWorkbookMeta {
    /// Returns the active sheet name, or `"Sheet1"` if empty.
    pub fn active_sheet_name(&self) -> &str {
        self.sheets
            .get(self.active_index)
            .map(String::as_str)
            .unwrap_or("Sheet1")
    }
}

/// Errors returned when reading or writing Excel/spreadsheet workbooks.
#[derive(Debug, thiserror::Error)]
pub enum ExcelError {
    #[error("I/O error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Excel read error: {0}")]
    Calamine(String),
    #[error("Excel write error: {0}")]
    XlsxWrite(String),
    #[error("workbook contains no sheets")]
    EmptyWorkbook,
    #[error("sheet {0}")]
    SheetNotFound(String),
    #[error("sheet '{name}' is ambiguous (case-insensitive matches: {matches})")]
    AmbiguousSheet { name: String, matches: String },
    #[error("sheet index {index} out of bounds (workbook has {total} sheet(s); indices are 1-based)")]
    SheetIndexOutOfBounds { index: usize, total: usize },
}

#[cfg(feature = "excel")]
fn open_workbook(path: &Path) -> Result<calamine::Sheets<std::io::BufReader<std::fs::File>>, ExcelError> {
    if crate::compress::configured_max_decompress_bytes().is_some_and(|limit| limit != usize::MAX) {
        return Err(ExcelError::Calamine(
            "Excel input cannot enforce an explicit finite --max-bytes / VITAB_MAX_BYTES limit".into(),
        ));
    }
    calamine::open_workbook_auto(path).map_err(|e| ExcelError::Calamine(e.to_string()))
}

/// Lists all worksheet names in an Excel/spreadsheet workbook.
#[cfg(feature = "excel")]
pub fn list_sheets(path: &Path) -> Result<Vec<String>, ExcelError> {
    use calamine::Reader as _;
    let wb = open_workbook(path)?;
    Ok(wb.sheet_names().to_vec())
}

/// Stub when compiled without the `excel` feature.
#[cfg(not(feature = "excel"))]
pub fn list_sheets(_path: &Path) -> Result<Vec<String>, ExcelError> {
    Err(ExcelError::Calamine(
        "Excel support is disabled in this build (enable the 'excel' feature)".to_string(),
    ))
}

/// Maximum workbook file size (in bytes) allowed for interactive/CLI `<Tab>` header peeking,
/// preventing multi-megabyte workbooks from stalling completion.
#[cfg(feature = "excel")]
const MAX_EXCEL_PEEK_BYTES: u64 = 4 * 1024 * 1024;

/// Bounded header & sample-value peek for Excel workbooks used by `<Tab>` autocomplete.
/// Skips workbooks larger than [`MAX_EXCEL_PEEK_BYTES`] and only scans the first `max_sample_rows + 1` rows.
/// Bounded `(optional_header, sample_values)` preview for one Excel column.
pub type ExcelColPeek = (Option<String>, Vec<String>);

/// Bounded worksheet-name peek for `<Tab>` completion; returns empty for workbooks exceeding
/// [`MAX_EXCEL_PEEK_BYTES`] (4 MB) so large `.ods`/`.xls` files never stall shell completion.
#[cfg(feature = "excel")]
pub fn peek_excel_sheet_names(path: &Path) -> Result<Vec<String>, ExcelError> {
    let meta = std::fs::metadata(path)?;
    if meta.len() > MAX_EXCEL_PEEK_BYTES {
        return Ok(Vec::new());
    }
    list_sheets(path)
}

/// Stub when compiled without the `excel` feature.
#[cfg(not(feature = "excel"))]
pub fn peek_excel_sheet_names(_path: &Path) -> Result<Vec<String>, ExcelError> {
    Ok(Vec::new())
}

/// Bounded column-cell peek for `<Tab>` KV-key completion on small Excel workbooks (<= 4 MB).
/// Scans at most `max_rows` data rows and returns `(optional_header, cell_values)` for the
/// column selected by `col_tok` (empty / `$NF` = last col, 1-based index, or header name).
#[cfg(feature = "excel")]
pub fn peek_excel_column_with_header(
    path: &Path,
    selector: Option<&SheetSelector>,
    has_header: bool,
    col_tok: &str,
    max_rows: usize,
) -> Result<(Option<String>, Vec<String>), ExcelError> {
    use calamine::Reader as _;

    let meta = std::fs::metadata(path)?;
    if meta.len() > MAX_EXCEL_PEEK_BYTES {
        return Ok((None, Vec::new()));
    }
    let mut wb = open_workbook(path)?;
    let sheets = wb.sheet_names().to_vec();
    if sheets.is_empty() {
        return Ok((None, Vec::new()));
    }
    let active_index = resolve_sheet_index(&sheets, selector)?;
    let sheet_name = sheets[active_index].clone();
    let range = wb
        .worksheet_range(&sheet_name)
        .map_err(|e| ExcelError::Calamine(e.to_string()))?;

    let row_limit = max_rows.saturating_add(usize::from(has_header)).max(1);
    let mut rows: Vec<Vec<String>> = range
        .rows()
        .take(row_limit)
        .map(|row| row.iter().map(cell_to_string).collect())
        .collect();
    if rows.is_empty() {
        return Ok((None, Vec::new()));
    }
    let max_used_cols = rows
        .iter()
        .filter_map(|row| row.iter().rposition(|cell| !cell.is_empty()).map(|i| i + 1))
        .max()
        .unwrap_or(0);
    if max_used_cols == 0 {
        return Ok((None, Vec::new()));
    }
    let (hdr_row, data_rows) = if has_header {
        let first = rows.remove(0);
        (Some(first), rows)
    } else {
        (None, rows)
    };
    let target_col = if col_tok.is_empty()
        || col_tok.eq_ignore_ascii_case("$NF")
        || col_tok.eq_ignore_ascii_case("NF")
    {
        max_used_cols.checked_sub(1)
    } else if let Ok(n) = col_tok.strip_prefix('$').unwrap_or(col_tok).parse::<usize>()
        && n >= 1
        && n <= max_used_cols
    {
        Some(n - 1)
    } else {
        let clean = col_tok.strip_prefix('$').unwrap_or(col_tok);
        hdr_row.as_ref().and_then(|h| {
            h.iter()
                .take(max_used_cols)
                .position(|name| name.trim() == clean)
                .or_else(|| {
                    h.iter()
                        .take(max_used_cols)
                        .position(|name| name.trim().eq_ignore_ascii_case(clean))
                })
        })
    };
    let Some(c) = target_col else {
        return Ok((None, Vec::new()));
    };
    let resolved_hdr = hdr_row
        .as_ref()
        .and_then(|h| h.get(c))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let cells = data_rows
        .into_iter()
        .filter_map(|r| r.get(c).cloned())
        .collect();
    Ok((resolved_hdr, cells))
}

/// Scans at most `max_rows` data rows and returns cell values for `col_tok`.
#[cfg(feature = "excel")]
pub fn peek_excel_column_cells(
    path: &Path,
    selector: Option<&SheetSelector>,
    has_header: bool,
    col_tok: &str,
    max_rows: usize,
) -> Result<Vec<String>, ExcelError> {
    peek_excel_column_with_header(path, selector, has_header, col_tok, max_rows)
        .map(|(_, cells)| cells)
}

/// Stub when compiled without the `excel` feature.
#[cfg(not(feature = "excel"))]
pub fn peek_excel_column_with_header(
    _path: &Path,
    _selector: Option<&SheetSelector>,
    _has_header: bool,
    _col_tok: &str,
    _max_rows: usize,
) -> Result<(Option<String>, Vec<String>), ExcelError> {
    Ok((None, Vec::new()))
}

/// Stub when compiled without the `excel` feature.
#[cfg(not(feature = "excel"))]
pub fn peek_excel_column_cells(
    _path: &Path,
    _selector: Option<&SheetSelector>,
    _has_header: bool,
    _col_tok: &str,
    _max_rows: usize,
) -> Result<Vec<String>, ExcelError> {
    Ok(Vec::new())
}

#[cfg(feature = "excel")]
pub fn peek_excel_headers_and_samples(
    path: &Path,
    selector: Option<&SheetSelector>,
    has_header: bool,
    max_sample_rows: usize,
) -> Result<Vec<ExcelColPeek>, ExcelError> {
    use calamine::Reader as _;

    let meta = std::fs::metadata(path)?;
    if meta.len() > MAX_EXCEL_PEEK_BYTES {
        return Ok(Vec::new());
    }

    let mut wb = open_workbook(path)?;
    let sheets = wb.sheet_names().to_vec();
    if sheets.is_empty() {
        return Err(ExcelError::EmptyWorkbook);
    }
    let active_index = resolve_sheet_index(&sheets, selector)?;
    let sheet_name = sheets[active_index].clone();
    let range = wb
        .worksheet_range(&sheet_name)
        .map_err(|e| ExcelError::Calamine(e.to_string()))?;

    let row_limit = max_sample_rows.saturating_add(usize::from(has_header)).max(1);
    let mut rows: Vec<Vec<String>> = range
        .rows()
        .take(row_limit)
        .map(|row| row.iter().map(cell_to_string).collect())
        .collect();
    if rows.is_empty() {
        return Ok(Vec::new());
    }
    let max_used_cols = rows
        .iter()
        .filter_map(|row| row.iter().rposition(|cell| !cell.is_empty()).map(|i| i + 1))
        .max()
        .unwrap_or(0);
    if max_used_cols == 0 {
        return Ok(Vec::new());
    }
    for row in &mut rows {
        row.truncate(max_used_cols);
    }

    let (hdr_row, data_rows) = if has_header {
        let first = rows.remove(0);
        (Some(first), rows)
    } else {
        (None, rows)
    };

    let mut out = Vec::with_capacity(max_used_cols);
    for c in 0..max_used_cols {
        let header = hdr_row
            .as_ref()
            .and_then(|h| h.get(c))
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let mut samples = Vec::new();
        for r in &data_rows {
            if let Some(cell) = r.get(c) {
                let trimmed = cell.trim();
                if !trimmed.is_empty() && !samples.iter().any(|s| s == trimmed) {
                    samples.push(trimmed.to_string());
                    if samples.len() >= 3 {
                        break;
                    }
                }
            }
        }
        out.push((header, samples));
    }
    Ok(out)
}

/// Stub when compiled without the `excel` feature.
#[cfg(not(feature = "excel"))]
pub fn peek_excel_headers_and_samples(
    _path: &Path,
    _selector: Option<&SheetSelector>,
    _has_header: bool,
    _max_sample_rows: usize,
) -> Result<Vec<ExcelColPeek>, ExcelError> {
    Ok(Vec::new())
}

/// Loads a single worksheet from an Excel/spreadsheet workbook into a [`DataTable`].
#[cfg(feature = "excel")]
pub fn load_excel_sheet(
    path: &Path,
    selector: Option<&SheetSelector>,
    has_header: bool,
) -> Result<(DataTable, ExcelWorkbookMeta), ExcelError> {
    use calamine::Reader as _;

    let mut wb = open_workbook(path)?;
    let sheets = wb.sheet_names().to_vec();
    if sheets.is_empty() {
        return Err(ExcelError::EmptyWorkbook);
    }

    let active_index = resolve_sheet_index(&sheets, selector)?;
    let sheet_name = sheets[active_index].clone();
    let range = wb
        .worksheet_range(&sheet_name)
        .map_err(|e| ExcelError::Calamine(e.to_string()))?;

    let mut raw_rows: Vec<Vec<String>> = range
        .rows()
        .map(|row| row.iter().map(cell_to_string).collect())
        .collect();

    // Trim trailing completely-empty rows.
    while raw_rows
        .last()
        .is_some_and(|row| row.iter().all(String::is_empty))
    {
        raw_rows.pop();
    }

    // Trim trailing completely-empty columns across all remaining rows.
    let max_used_cols = raw_rows
        .iter()
        .filter_map(|row| row.iter().rposition(|cell| !cell.is_empty()).map(|i| i + 1))
        .max()
        .unwrap_or(0);
    for row in &mut raw_rows {
        row.truncate(max_used_cols);
    }

    let (headers, data_rows) = if has_header {
        if raw_rows.is_empty() {
            (None, Vec::new())
        } else {
            let hdrs = raw_rows.remove(0);
            (Some(hdrs), raw_rows)
        }
    } else {
        (None, raw_rows)
    };

    let table = DataTable::from_owned(headers, data_rows, b'\t', Some(b'"'));
    let meta = ExcelWorkbookMeta {
        path: path.to_path_buf(),
        sheets,
        active_index,
        has_header,
    };
    Ok((table, meta))
}

/// Stub when compiled without the `excel` feature.
#[cfg(not(feature = "excel"))]
pub fn load_excel_sheet(
    _path: &Path,
    _selector: Option<&SheetSelector>,
    _has_header: bool,
) -> Result<(DataTable, ExcelWorkbookMeta), ExcelError> {
    Err(ExcelError::Calamine(
        "Excel support is disabled in this build (enable the 'excel' feature)".to_string(),
    ))
}

#[cfg(feature = "excel")]
pub(crate) fn resolve_sheet_index(
    sheets: &[String],
    selector: Option<&SheetSelector>,
) -> Result<usize, ExcelError> {
    match selector {
        None => Ok(0),
        Some(SheetSelector::Index(n)) => {
            if *n == 0 || *n > sheets.len() {
                // Allow exact numeric worksheet name fallback (e.g. `--sheet 2026` on a sheet named "2026").
                let as_name = n.to_string();
                if let Some(pos) = sheets.iter().position(|s| s == &as_name) {
                    Ok(pos)
                } else {
                    Err(ExcelError::SheetIndexOutOfBounds {
                        index: *n,
                        total: sheets.len(),
                    })
                }
            } else {
                Ok(*n - 1)
            }
        }
        Some(SheetSelector::Name(name)) => {
            if let Some(pos) = sheets.iter().position(|s| s == name) {
                return Ok(pos);
            }
            let target_lower = name.to_lowercase();
            let ci_matches: Vec<usize> = sheets
                .iter()
                .enumerate()
                .filter(|(_, s)| s.to_lowercase() == target_lower)
                .map(|(i, _)| i)
                .collect();
            if ci_matches.len() == 1 {
                Ok(ci_matches[0])
            } else if ci_matches.len() > 1 {
                let matched_names: Vec<String> = ci_matches
                    .into_iter()
                    .take(8)
                    .map(|i| format!("'{}'", sheets[i]))
                    .collect();
                Err(ExcelError::AmbiguousSheet {
                    name: name.clone(),
                    matches: matched_names.join(", "),
                })
            } else {
                let hint = match crate::did_you_mean(name, sheets) {
                    Some(sugg) => format!(" — did you mean '{sugg}'?"),
                    None => String::new(),
                };
                let mut avail: Vec<String> = sheets
                    .iter()
                    .take(8)
                    .map(|s| format!("'{s}'"))
                    .collect();
                if sheets.len() > 8 {
                    avail.push(format!("... (+{} more)", sheets.len() - 8));
                }
                let avail_str = if avail.is_empty() {
                    String::new()
                } else {
                    format!(" (available: {})", avail.join(", "))
                };
                Err(ExcelError::SheetNotFound(format!(
                    "'{name}' not found{hint}{avail_str}"
                )))
            }
        }
    }
}

#[cfg(feature = "excel")]
fn cell_to_string(cell: &calamine::Data) -> String {
    use calamine::Data;
    match cell {
        Data::Empty => String::new(),
        Data::String(s) => s.clone(),
        Data::Int(i) => i.to_string(),
        Data::Float(f) => {
            if f.is_finite() && f.fract() == 0.0 && f.abs() < 1e15 {
                format!("{}", *f as i64)
            } else {
                f.to_string()
            }
        }
        Data::Bool(b) => {
            if *b {
                "TRUE".to_string()
            } else {
                "FALSE".to_string()
            }
        }
        Data::DateTime(dt) => {
            if let Some(ndt) = dt.as_datetime() {
                let s = ndt.to_string();
                if let Some(date_only) = s.strip_suffix(" 00:00:00") {
                    date_only.to_string()
                } else {
                    s
                }
            } else {
                dt.as_f64().to_string()
            }
        }
        Data::DateTimeIso(s) | Data::DurationIso(s) => s.clone(),
        Data::Error(e) => format!("{e}"),
    }
}

/// Sanitizes an Excel worksheet name to at most 31 chars, stripping illegal `[]:*?/\` characters,
/// leading/trailing apostrophes and whitespace, and reserving Excel's forbidden `"History"` name.
pub fn sanitize_sheet_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|&c| !matches!(c, '[' | ']' | ':' | '*' | '?' | '/' | '\\') && !c.is_control())
        .collect();
    let trimmed = cleaned.trim_matches(|c: char| c.is_whitespace() || c == '\'');
    let truncated: String = trimmed.chars().take(31).collect();
    let final_name = truncated.trim_end_matches(|c: char| c.is_whitespace() || c == '\'');
    if final_name.is_empty() {
        "Sheet1".to_string()
    } else if final_name.eq_ignore_ascii_case("history") {
        "History_".to_string()
    } else {
        final_name.to_string()
    }
}

/// Returns `Some(num)` if `val` should be written as a native Excel number rather than text.
/// Preserves leading-zero identifiers (like `"00123"`), signed `+` strings, non-zero underflow
/// (like `"1e-400"`), and numbers outside Excel's 15-digit precision as text.
#[cfg(feature = "excel")]
fn parse_excel_number(val: &str) -> Option<f64> {
    if val.is_empty() || val != val.trim() || val.starts_with('+') {
        return None;
    }
    let unsigned = val.strip_prefix('-').unwrap_or(val);
    if unsigned.is_empty() {
        return None;
    }
    // Preserve leading-zero strings like "00123", "01", "-01" as text.
    if unsigned.starts_with('0') && unsigned.len() > 1 {
        let second = unsigned.as_bytes()[1];
        if second != b'.' && second != b'e' && second != b'E' {
            return None;
        }
    }
    // Split mantissa and optional scientific exponent to check underflow and high-precision integers.
    let (mantissa, exp_opt) = match unsigned.find(['e', 'E']) {
        Some(idx) => (&unsigned[..idx], Some(&unsigned[idx + 1..])),
        None => (unsigned, None),
    };
    let has_nonzero_digit = mantissa.bytes().any(|b| matches!(b, b'1'..=b'9'));

    let num = val.parse::<f64>().ok()?;
    if !num.is_finite() {
        return None;
    }
    // Non-zero literal that underflowed to 0.0 (e.g. "1e-400") must be kept as text.
    if num == 0.0 && has_nonzero_digit {
        return None;
    }
    if exceeds_excel_precision(mantissa, exp_opt) {
        return None;
    }
    Some(num)
}

#[cfg(feature = "excel")]
fn exceeds_excel_precision(mantissa: &str, exp_opt: Option<&str>) -> bool {
    let exp: i64 = match exp_opt {
        Some(e) => match e.parse::<i64>() {
            Ok(v) => v,
            Err(_) => return false,
        },
        None => 0,
    };
    let (int_part, frac_part) = match mantissa.split_once('.') {
        Some((i, f)) => (i, f),
        None => (mantissa, ""),
    };
    if !int_part.bytes().all(|b| b.is_ascii_digit())
        || !frac_part.bytes().all(|b| b.is_ascii_digit())
    {
        return false;
    }
    // Zero-allocation significant-digit & trailing-zero analysis over `int_part` + `frac_part`.
    let total_len = int_part.len() + frac_part.len();
    let byte_at = |idx: usize| -> u8 {
        if idx < int_part.len() {
            int_part.as_bytes()[idx]
        } else {
            frac_part.as_bytes()[idx - int_part.len()]
        }
    };
    let mut first_nz = 0usize;
    while first_nz < total_len && byte_at(first_nz) == b'0' {
        first_nz += 1;
    }
    if first_nz == total_len {
        return false;
    }
    let mut last_nz = total_len - 1;
    while last_nz > first_nz && byte_at(last_nz) == b'0' {
        last_nz -= 1;
    }
    let trimmed_len = total_len - first_nz;
    let sig_len = last_nz - first_nz + 1;
    let trailing_zeros = trimmed_len - sig_len;
    let scale = exp.saturating_sub(frac_part.len() as i64);
    let eff_scale = scale.saturating_add(trailing_zeros as i64);
    sig_len > 15
        || (eff_scale >= 0 && exp_opt.is_none() && (sig_len as i64).saturating_add(eff_scale) > 15)
}

/// Writes `table` (respecting `view`, `scope`, and optional `range`) to a single-sheet `.xlsx` file.
/// Returns the number of data rows (or transposed rows) written.
#[cfg(feature = "excel")]
pub fn write_xlsx(
    path: &Path,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    range: Option<(usize, usize)>,
    sheet_name: &str,
) -> Result<usize, ExcelError> {
    write_xlsx_with_policy(
        path,
        table,
        view,
        scope,
        range,
        sheet_name,
        crate::writer::OverwritePolicy::Replace,
    )
}

/// Writes `table` to a single-sheet `.xlsx` file using atomic sibling-temp commit semantics and
/// commit-time enforcement of [`crate::writer::OverwritePolicy`].
#[cfg(feature = "excel")]
pub fn write_xlsx_with_policy(
    path: &Path,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    range: Option<(usize, usize)>,
    sheet_name: &str,
    policy: crate::writer::OverwritePolicy,
) -> Result<usize, ExcelError> {
    use rust_xlsxwriter::{Format, Workbook};
    use std::io::Write as _;
    use unicode_width::UnicodeWidthStr as _;

    let effective_scope = match (scope, range) {
        (ExportScope::AllVisible, Some((r1, r2))) => ExportScope::RowRange(r1, r2),
        _ => scope,
    };

    let mut workbook = Workbook::new();
    let worksheet = workbook.add_worksheet();
    let safe_name = sanitize_sheet_name(sheet_name);
    worksheet
        .set_name(&safe_name)
        .map_err(|e| ExcelError::XlsxWrite(e.to_string()))?;

    let header_fmt = Format::new().set_bold();

    let written = if view.transposed {
        write_xlsx_transposed(worksheet, table, view, effective_scope, &header_fmt)?
    } else {
        let cols = match effective_scope {
            ExportScope::RectBlock { c1, c2, .. }
            | ExportScope::FrontMatterOnly { c1, c2, .. } => {
                &view.col_order[resolve_inclusive_range(c1, c2, view.col_order.len())]
            }
            ExportScope::AllVisible | ExportScope::RowRange(_, _) | ExportScope::Bookmarked => {
                &view.col_order[..]
            }
        };
        if cols.is_empty() {
            0
        } else {
            const MAX_EXCEL_ROWS: usize = 1_048_576;
            const MAX_EXCEL_COLS: usize = 16_384;
            if cols.len() > MAX_EXCEL_COLS {
                return Err(ExcelError::XlsxWrite(format!(
                    "table has {} columns, exceeding Excel's .xlsx limit of {MAX_EXCEL_COLS} columns (use --cut to select fewer columns)",
                    cols.len()
                )));
            }
            let row_indices: Vec<u32> = match effective_scope {
                ExportScope::AllVisible => view.row_indices.to_vec(),
                ExportScope::RowRange(r1, r2) | ExportScope::RectBlock { r1, r2, .. } => {
                    let r = resolve_inclusive_range(r1, r2, view.row_indices.len());
                    view.row_indices[r].to_vec()
                }
                ExportScope::Bookmarked => view
                    .row_indices
                    .iter()
                    .copied()
                    .filter(|r| view.bookmarked_rows.contains(r))
                    .collect(),
                ExportScope::FrontMatterOnly { .. } => Vec::new(),
            };
            let include_header = effective_scope.includes_source_header(table, view);
            let total_excel_rows = row_indices
                .len()
                .saturating_add(usize::from(include_header));
            if total_excel_rows > MAX_EXCEL_ROWS {
                return Err(ExcelError::XlsxWrite(format!(
                    "table has {total_excel_rows} rows (including header), exceeding Excel's .xlsx limit of {MAX_EXCEL_ROWS} rows (use --filter or --head)"
                )));
            }

            let mut col_widths = vec![8usize; cols.len()];
            let mut excel_row: u32 = 0;

            if include_header {
                for (c_idx, &phys_col) in cols.iter().enumerate() {
                    let name = table.col_name(phys_col).unwrap_or("");
                    col_widths[c_idx] = col_widths[c_idx].max(name.width() + 2);
                    worksheet
                        .write_string_with_format(excel_row, c_idx as u16, name, &header_fmt)
                        .map_err(|e| ExcelError::XlsxWrite(e.to_string()))?;
                }
                worksheet
                    .set_freeze_panes(1, 0)
                    .map_err(|e| ExcelError::XlsxWrite(e.to_string()))?;
                excel_row = 1;
            }

            let mut row_buf: Vec<std::borrow::Cow<'_, str>> = Vec::with_capacity(table.num_cols());
            for &row_idx in &row_indices {
                table.row_cells_into(row_idx as usize, &mut row_buf);
                for (c_idx, &phys_col) in cols.iter().enumerate() {
                    let val = row_buf.get(phys_col).map(|c| c.as_ref()).unwrap_or("");
                    col_widths[c_idx] = col_widths[c_idx].max(val.width() + 2);
                    write_xlsx_cell(worksheet, excel_row, c_idx as u16, val)?;
                }
                excel_row = excel_row.saturating_add(1);
            }

            for (c_idx, w) in col_widths.into_iter().enumerate() {
                worksheet
                    .set_column_width(c_idx as u16, w.clamp(8, 48) as f64)
                    .map_err(|e| ExcelError::XlsxWrite(e.to_string()))?;
            }

            row_indices.len()
        }
    };

    let bytes = workbook
        .save_to_buffer()
        .map_err(|e| ExcelError::XlsxWrite(e.to_string()))?;
    crate::writer::commit_file_atomically(path, policy, |mut file| {
        file.write_all(&bytes)?;
        file.flush()?;
        Ok(written)
    })
    .map_err(|e| ExcelError::XlsxWrite(e.to_string()))?;
    Ok(written)
}

/// Stub when compiled without the `excel` feature.
#[cfg(not(feature = "excel"))]
pub fn write_xlsx(
    path: &Path,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    range: Option<(usize, usize)>,
    sheet_name: &str,
) -> Result<usize, ExcelError> {
    write_xlsx_with_policy(
        path,
        table,
        view,
        scope,
        range,
        sheet_name,
        crate::writer::OverwritePolicy::Replace,
    )
}

/// Stub when compiled without the `excel` feature.
#[cfg(not(feature = "excel"))]
pub fn write_xlsx_with_policy(
    _path: &Path,
    _table: &DataTable,
    _view: &TableView,
    _scope: ExportScope,
    _range: Option<(usize, usize)>,
    _sheet_name: &str,
    _policy: crate::writer::OverwritePolicy,
) -> Result<usize, ExcelError> {
    Err(ExcelError::XlsxWrite(
        "Excel support is disabled in this build (enable the 'excel' feature)".to_string(),
    ))
}

#[cfg(feature = "excel")]
fn write_xlsx_cell(
    worksheet: &mut rust_xlsxwriter::Worksheet,
    row: u32,
    col: u16,
    val: &str,
) -> Result<(), ExcelError> {
    if let Some(num) = parse_excel_number(val) {
        worksheet
            .write_number(row, col, num)
            .map_err(|e| ExcelError::XlsxWrite(e.to_string()))?;
    } else {
        worksheet
            .write_string(row, col, val)
            .map_err(|e| ExcelError::XlsxWrite(e.to_string()))?;
    }
    Ok(())
}

#[cfg(feature = "excel")]
fn write_xlsx_transposed(
    worksheet: &mut rust_xlsxwriter::Worksheet,
    table: &DataTable,
    view: &TableView,
    scope: ExportScope,
    header_fmt: &rust_xlsxwriter::Format,
) -> Result<usize, ExcelError> {
    use unicode_width::UnicodeWidthStr as _;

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
    const MAX_EXCEL_ROWS: usize = 1_048_576;
    const MAX_EXCEL_COLS: usize = 16_384;
    if trows.len() > MAX_EXCEL_ROWS {
        return Err(ExcelError::XlsxWrite(format!(
            "transposed table has {} rows, exceeding Excel's .xlsx limit of {MAX_EXCEL_ROWS} rows",
            trows.len()
        )));
    }
    if tcols.len() > MAX_EXCEL_COLS {
        return Err(ExcelError::XlsxWrite(format!(
            "transposed table has {} columns, exceeding Excel's .xlsx limit of {MAX_EXCEL_COLS} columns (use --filter or --head before -T)",
            tcols.len()
        )));
    }

    let mut col_widths = vec![8usize; tcols.len()];
    for (r_idx, &phys_col) in trows.iter().enumerate() {
        for (c_idx, &tcol) in tcols.iter().enumerate() {
            match tcol {
                TransposedCol::Header => {
                    let name = table.col_name(phys_col).unwrap_or("");
                    col_widths[c_idx] = col_widths[c_idx].max(name.width() + 2);
                    worksheet
                        .write_string_with_format(r_idx as u32, c_idx as u16, name, header_fmt)
                        .map_err(|e| ExcelError::XlsxWrite(e.to_string()))?;
                }
                TransposedCol::DataRow(row_idx) => {
                    let val = table.cell(row_idx as usize, phys_col);
                    col_widths[c_idx] = col_widths[c_idx].max(val.width() + 2);
                    write_xlsx_cell(worksheet, r_idx as u32, c_idx as u16, val.as_ref())?;
                }
            }
        }
    }

    for (c_idx, w) in col_widths.into_iter().enumerate() {
        worksheet
            .set_column_width(c_idx as u16, w.clamp(8, 48) as f64)
            .map_err(|e| ExcelError::XlsxWrite(e.to_string()))?;
    }

    Ok(trows.len())
}

#[cfg(all(test, feature = "excel"))]
mod tests {
    use super::*;
    use rust_xlsxwriter::{ExcelDateTime, Format, Workbook};

    fn unique_tmp_xlsx(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir().join(format!(
            "vitab_excel_{tag}_{}_{nanos}.xlsx",
            std::process::id()
        ))
    }

    fn build_sample_workbook(path: &Path) {
        let mut wb = Workbook::new();

        // Sheet 1: Patients (mixed types: strings, ints, floats, bools, dates, #N/A, empty, leading-zero IDs)
        let ws1 = wb.add_worksheet();
        ws1.set_name("Patients").unwrap();
        ws1.write_string(0, 0, "ID").unwrap();
        ws1.write_string(0, 1, "Age").unwrap();
        ws1.write_string(0, 2, "Score").unwrap();
        ws1.write_string(0, 3, "Active").unwrap();
        ws1.write_string(0, 4, "VisitDate").unwrap();
        ws1.write_string(0, 5, "Note").unwrap();

        let date_fmt = Format::new().set_num_format("yyyy-mm-dd");
        let dt_fmt = Format::new().set_num_format("yyyy-mm-dd hh:mm:ss");

        ws1.write_string(1, 0, "00123").unwrap();
        ws1.write_number(1, 1, 65.0).unwrap();
        ws1.write_number(1, 2, 0.875).unwrap();
        ws1.write_boolean(1, 3, true).unwrap();
        ws1.write_datetime_with_format(
            1,
            4,
            ExcelDateTime::from_ymd(2026, 12, 6).unwrap(),
            &date_fmt,
        )
        .unwrap();
        ws1.write_string(1, 5, "#N/A").unwrap();

        ws1.write_string(2, 0, "00456").unwrap();
        ws1.write_number(2, 1, 42.0).unwrap();
        ws1.write_number(2, 2, 1.5).unwrap();
        ws1.write_boolean(2, 3, false).unwrap();
        ws1.write_datetime_with_format(
            2,
            4,
            ExcelDateTime::from_ymd(2026, 12, 6)
                .unwrap()
                .and_hms(14, 30, 5)
                .unwrap(),
            &dt_fmt,
        )
        .unwrap();
        // Leave (2, 5) empty.

        // Sheet 2: Metrics
        let ws2 = wb.add_worksheet();
        ws2.set_name("Metrics").unwrap();
        ws2.write_string(0, 0, "gene").unwrap();
        ws2.write_string(0, 1, "maf").unwrap();
        ws2.write_string(1, 0, "TP53").unwrap();
        ws2.write_number(1, 1, 0.12).unwrap();
        ws2.write_string(2, 0, "EGFR").unwrap();
        ws2.write_number(2, 1, 0.45).unwrap();
        ws2.write_string(3, 0, "KRAS").unwrap();
        ws2.write_number(3, 1, 0.08).unwrap();

        wb.save(path).unwrap();
    }

    #[test]
    fn path_helpers_detect_excel_extensions_case_insensitively() {
        assert!(is_excel_path(Path::new("a.xlsx")));
        assert!(is_excel_path(Path::new("a.XLSX")));
        assert!(is_xlsx_path(Path::new("a.Xlsx")));
        assert!(!is_legacy_excel_path(Path::new("a.xlsx")));

        for ext in ["xlsm", "xls", "xlsb", "ods", "XLS", "ODS"] {
            let p = format!("file.{ext}");
            assert!(is_excel_path(Path::new(&p)));
            assert!(is_legacy_excel_path(Path::new(&p)));
            assert!(!is_xlsx_path(Path::new(&p)));
        }
        assert!(!is_excel_path(Path::new("a.tsv")));
        assert!(!is_excel_path(Path::new("a.csv.gz")));
    }

    #[test]
    fn list_and_load_multi_sheet_workbook_with_types_and_dates() {
        let path = unique_tmp_xlsx("read");
        build_sample_workbook(&path);

        let sheets = list_sheets(&path).unwrap();
        assert_eq!(sheets, vec!["Patients", "Metrics"]);

        // Default sheet 1
        let (t1, meta1) = load_excel_sheet(&path, None, true).unwrap();
        assert_eq!(meta1.active_index, 0);
        assert_eq!(meta1.active_sheet_name(), "Patients");
        assert_eq!(
            t1.headers(),
            Some(
                &[
                    "ID".to_string(),
                    "Age".to_string(),
                    "Score".to_string(),
                    "Active".to_string(),
                    "VisitDate".to_string(),
                    "Note".to_string(),
                ][..]
            )
        );
        assert_eq!(t1.num_rows(), 2);
        assert_eq!(t1.cell(0, 0), "00123");
        assert_eq!(t1.cell(0, 1), "65");
        assert_eq!(t1.cell(0, 2), "0.875");
        assert_eq!(t1.cell(0, 3), "TRUE");
        assert_eq!(t1.cell(0, 4), "2026-12-06");
        assert_eq!(t1.cell(0, 5), "#N/A");
        assert!(crate::table::is_na_str(&t1.cell(0, 5)));

        assert_eq!(t1.cell(1, 0), "00456");
        assert_eq!(t1.cell(1, 1), "42");
        assert_eq!(t1.cell(1, 3), "FALSE");
        assert_eq!(t1.cell(1, 4), "2026-12-06 14:30:05");
        assert_eq!(t1.cell(1, 5), "");

        // Select by 1-based index
        let (t2, meta2) = load_excel_sheet(&path, Some(&SheetSelector::Index(2)), true).unwrap();
        assert_eq!(meta2.active_index, 1);
        assert_eq!(t2.num_rows(), 3);
        assert_eq!(t2.cell(0, 0), "TP53");
        assert_eq!(t2.cell(1, 1), "0.45");

        // Select by case-insensitive name
        let (t2_ci, meta2_ci) =
            load_excel_sheet(&path, Some(&SheetSelector::Name("metrics".into())), true).unwrap();
        assert_eq!(meta2_ci.active_index, 1);
        assert_eq!(t2_ci.cell(2, 0), "KRAS");

        // Headerless (-H)
        let (t2_nohdr, _) =
            load_excel_sheet(&path, Some(&SheetSelector::Index(2)), false).unwrap();
        assert!(t2_nohdr.headers().is_none());
        assert_eq!(t2_nohdr.num_rows(), 4);
        assert_eq!(t2_nohdr.cell(0, 0), "gene");

        // Out of bounds / not found errors
        assert!(matches!(
            load_excel_sheet(&path, Some(&SheetSelector::Index(0)), true),
            Err(ExcelError::SheetIndexOutOfBounds { index: 0, total: 2 })
        ));
        assert!(matches!(
            load_excel_sheet(&path, Some(&SheetSelector::Index(3)), true),
            Err(ExcelError::SheetIndexOutOfBounds { index: 3, total: 2 })
        ));
        assert!(matches!(
            load_excel_sheet(&path, Some(&SheetSelector::Name("Nope".into())), true),
            Err(ExcelError::SheetNotFound(_))
        ));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn write_xlsx_round_trips_all_visible_row_range_bookmarked_and_leading_zeros() {
        let src = unique_tmp_xlsx("src");
        build_sample_workbook(&src);
        let (table, _) = load_excel_sheet(&src, Some(&SheetSelector::Index(1)), true).unwrap();
        let mut view = TableView::initial(&table);
        view.bookmarked_rows.insert(1);

        // AllVisible
        let out_all = unique_tmp_xlsx("out_all");
        let n_all = write_xlsx(
            &out_all,
            &table,
            &view,
            ExportScope::AllVisible,
            None,
            "Exported:Bad/Name*With?LongTitle1234567890",
        )
        .unwrap();
        assert_eq!(n_all, 2);
        let (rt_all, rt_meta) = load_excel_sheet(&out_all, None, true).unwrap();
        assert!(rt_meta.active_sheet_name().chars().count() <= 31);
        assert!(!rt_meta.active_sheet_name().contains([':', '/', '*', '?']));
        // Leading-zero ID "00123" must remain string "00123", not become "123"!
        assert_eq!(rt_all.cell(0, 0), "00123");
        assert_eq!(rt_all.cell(0, 1), "65");
        assert_eq!(rt_all.cell(0, 2), "0.875");

        // RowRange (row 0..=0)
        let out_range = unique_tmp_xlsx("out_range");
        let n_range = write_xlsx(
            &out_range,
            &table,
            &view,
            ExportScope::RowRange(0, 0),
            None,
            "FirstOnly",
        )
        .unwrap();
        assert_eq!(n_range, 1);
        let (rt_range, _) = load_excel_sheet(&out_range, None, true).unwrap();
        assert_eq!(rt_range.num_rows(), 1);
        assert_eq!(rt_range.cell(0, 0), "00123");

        // Bookmarked (only row 1)
        let out_bm = unique_tmp_xlsx("out_bm");
        let n_bm = write_xlsx(
            &out_bm,
            &table,
            &view,
            ExportScope::Bookmarked,
            None,
            "Marked",
        )
        .unwrap();
        assert_eq!(n_bm, 1);
        let (rt_bm, _) = load_excel_sheet(&out_bm, None, true).unwrap();
        assert_eq!(rt_bm.num_rows(), 1);
        assert_eq!(rt_bm.cell(0, 0), "00456");

        let _ = std::fs::remove_file(&src);
        let _ = std::fs::remove_file(&out_all);
        let _ = std::fs::remove_file(&out_range);
        let _ = std::fs::remove_file(&out_bm);
    }

    #[test]
    fn write_xlsx_with_policy_enforces_create_new_and_preserves_readonly_and_empty_cols() {
        let target = unique_tmp_xlsx("atomic_policy");
        let t = DataTable::from_reader(
            b"id\tval\n1\thello\n".as_slice(),
            false,
            crate::table::LoadOptions::default(),
        )
        .unwrap();
        let v = TableView::initial(&t);

        // Initial CreateNew succeeds and produces a readable workbook
        let n = write_xlsx_with_policy(
            &target,
            &t,
            &v,
            ExportScope::AllVisible,
            None,
            "Sheet1",
            crate::writer::OverwritePolicy::CreateNew,
        )
        .unwrap();
        assert_eq!(n, 1);
        let orig_bytes = std::fs::read(&target).unwrap();

        // Second CreateNew fails without modifying existing bytes
        let err = write_xlsx_with_policy(
            &target,
            &t,
            &v,
            ExportScope::AllVisible,
            None,
            "Sheet1",
            crate::writer::OverwritePolicy::CreateNew,
        )
        .unwrap_err();
        assert!(err.to_string().contains("exists") || err.to_string().contains("Exists"));
        assert_eq!(std::fs::read(&target).unwrap(), orig_bytes);

        // Empty-column branch also respects atomic boundary & readonly rejection
        let mut empty_v = v.clone();
        empty_v.col_order.clear();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o444)).unwrap();
            let ro_err = write_xlsx_with_policy(
                &target,
                &t,
                &empty_v,
                ExportScope::AllVisible,
                None,
                "Sheet1",
                crate::writer::OverwritePolicy::Replace,
            );
            assert!(ro_err.is_err());
            assert_eq!(std::fs::read(&target).unwrap(), orig_bytes);
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(0o644)).unwrap();
        }

        let _ = std::fs::remove_file(&target);
    }

    #[cfg(feature = "excel")]
    #[test]
    fn f08_excel_number_guard_protects_underflow_and_high_precision_integer_forms() {
        // Unsafe conversions must fall back to text (`None`).
        assert_eq!(parse_excel_number("1e-400"), None);
        assert_eq!(parse_excel_number("-1e-400"), None);
        assert_eq!(parse_excel_number("123456789012345678.0"), None);
        assert_eq!(parse_excel_number("9.007199254740993e15"), None);
        assert_eq!(parse_excel_number("00123"), None);
        assert_eq!(parse_excel_number("1234567890123456"), None);
        assert_eq!(parse_excel_number("0.1234567890123456789"), None);
        assert_eq!(parse_excel_number("0.1234567890123456788"), None);
        assert_eq!(parse_excel_number("9007199254740993.01"), None);

        // Normal safe numbers continue writing as native Excel numbers.
        assert_eq!(parse_excel_number("0"), Some(0.0));
        assert_eq!(parse_excel_number("0.0"), Some(0.0));
        assert_eq!(parse_excel_number("0.1000"), Some(0.1));
        assert_eq!(parse_excel_number("1.5e-8"), Some(1.5e-8));
        assert_eq!(parse_excel_number("123456789012345"), Some(123456789012345.0));

        // Round-trip through real `.xlsx` file confirms exact text preservation.
        let t = DataTable::from_owned(
            Some(vec!["val".into()]),
            vec![
                vec!["1e-400".into()],
                vec!["123456789012345678.0".into()],
                vec!["9.007199254740993e15".into()],
                vec!["42.5".into()],
            ],
            b'\t',
            None,
        );
        let v = TableView::initial(&t);
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!("vitab_f08_{}_{nanos}.xlsx", std::process::id()));
        write_xlsx(&path, &t, &v, ExportScope::AllVisible, None, "Sheet1").unwrap();
        let (reloaded, _) = load_excel_sheet(&path, None, true).unwrap();
        assert_eq!(reloaded.cell(0, 0), "1e-400");
        assert_eq!(reloaded.cell(1, 0), "123456789012345678.0");
        assert_eq!(reloaded.cell(2, 0), "9.007199254740993e15");
        assert_eq!(reloaded.cell(3, 0), "42.5");
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn r1_sanitize_sheet_name_and_numeric_sheet_name_fallback() {
        assert_eq!(sanitize_sheet_name("' 'hello'"), "hello");
        assert_eq!(sanitize_sheet_name("History"), "History_");
        assert_eq!(sanitize_sheet_name("history"), "History_");
        assert_eq!(sanitize_sheet_name("a\x07b\nc"), "abc");
        assert_eq!(sanitize_sheet_name("'''   '''"), "Sheet1");

        let sheets = vec!["Summary".to_string(), "2026".to_string()];
        assert_eq!(
            resolve_sheet_index(&sheets, Some(&SheetSelector::Index(2026))).unwrap(),
            1
        );
        assert!(resolve_sheet_index(&sheets, Some(&SheetSelector::Index(999))).is_err());
    }
}
