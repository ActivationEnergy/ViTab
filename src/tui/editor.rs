//! Round trip an ordinary table buffer through Vim without editing the source file.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, Write},
    num::NonZeroU32,
    path::PathBuf,
    process::{Command, ExitStatus},
};

#[cfg(unix)]
use std::io::IsTerminal;

use tempfile::{Builder, TempDir};

use super::{App, Mode, TUI_OWNS_TERMINAL, TableFocus, TerminalSession};
use crate::{
    compress::{format_byte_limit, max_decompress_bytes},
    ops::{BufferChange, BufferEdits, ColumnEdit, TableView},
    table::{BioFormat, DataTable, ExtraColumn, ExtraColumnKind, PackedCol},
    writer::{ExportScope, resolve_inclusive_range, write_delimited, write_delimited_row},
};

/// The rows and columns sent to Vim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VimScope {
    Mapped(Option<ExportScope>),
    View,
    All,
    Selection(ExportScope),
    CompareEdit { row: usize, col: usize },
    CompareInsert { at: usize },
}

pub(super) fn supports_buffer(app: &App) -> bool {
    supports_grid_growth(&app.table) && app.excel_meta.is_none()
}

/// Worksheets use the same quoted grid representation as delimited tables.
/// The original workbook stays protected independently of in-memory edits.
pub(super) fn supports_grid_growth(table: &DataTable) -> bool {
    table.has_source_record_layout()
        && matches!(table.delimiter(), b'\t' | b',')
        && table.quote() == Some(b'"')
}

pub(super) fn check_buffer(app: &App) -> Result<(), String> {
    if !supports_buffer(app) {
        return Err(
            "Vim editing supports ordinary TSV and CSV buffers with standard quoting".into(),
        );
    }
    Ok(())
}

/// A projected table needs stable source coordinates for default Vim write-back.
pub(super) fn default_scope(app: &App) -> Result<VimScope, String> {
    check_buffer(app)?;
    let view = app.view();
    if view.transposed {
        return Err("Use :vim --view to replace a transposed view or :vim --all".into());
    }
    if !needs_mapping(app) {
        return Ok(VimScope::View);
    }
    has_read_only_fields(app, &view.col_order)?;
    Ok(VimScope::Mapped(None))
}

/// Preserve fixed coordinates when hidden or read-only fields limit structural edits.
pub(super) fn selection_scope(app: &App, scope: ExportScope) -> Result<VimScope, String> {
    let order = &app.view().col_order;
    let columns = match scope {
        ExportScope::RowRange(_, _) => order.as_slice(),
        ExportScope::RectBlock { c1, c2, .. } => {
            &order[resolve_inclusive_range(c1, c2, order.len())]
        }
        _ => return Err("Expected a row range or visual selection".into()),
    };
    if has_read_only_fields(app, columns)?
        || (matches!(scope, ExportScope::RowRange(_, _)) && order.len() < app.table.num_cols())
    {
        return Ok(VimScope::Mapped(Some(scope)));
    }
    Ok(VimScope::Selection(scope))
}

/// Reject a wholly read-only projection before launching Vim.
fn has_read_only_fields(app: &App, columns: &[usize]) -> Result<bool, String> {
    let mut writable = false;
    let mut first_error = None;
    for &col in columns {
        match app.editable_column(col) {
            Ok(()) => writable = true,
            Err(err) if first_error.is_none() => first_error = Some(err),
            Err(_) => {}
        }
        if writable && first_error.is_some() {
            return Ok(true);
        }
    }
    if !writable {
        return Err(first_error.unwrap_or_else(|| "The selection has no cells".into()));
    }
    Ok(false)
}

pub(super) fn needs_mapping(app: &App) -> bool {
    app.view().transposed
        || app.table.extra_col_count() != 0
        || !app.view().col_order.iter().copied().eq(0..app.table.num_cols())
        || !app.view().row_indices.iter().copied().eq(0..app.table.num_rows() as u32)
}

pub(super) fn parse_args(
    args: &str,
    range: Option<ExportScope>,
) -> Result<(VimScope, Option<NonZeroU32>), String> {
    let mut scope = None;
    let mut line = None;
    let usage = || "Usage: :vi [--view|--all] [+LINE] (LINE starts at 1)".to_owned();
    for arg in args.split_whitespace() {
        match arg {
            "--view" if scope.is_none() => scope = Some(VimScope::View),
            "--all" if scope.is_none() => scope = Some(VimScope::All),
            arg if arg.starts_with('+') && line.is_none() => {
                let number = &arg[1..];
                line = Some(
                    number
                        .bytes()
                        .all(|byte| byte.is_ascii_digit())
                        .then(|| number.parse::<NonZeroU32>().ok())
                        .flatten()
                        .ok_or_else(usage)?,
                );
            }
            _ => return Err(usage()),
        }
    }
    let scope = match range {
        None => scope.unwrap_or(VimScope::View),
        Some(range) if scope.is_none() => match range {
            ExportScope::AllVisible => VimScope::View,
            _ => VimScope::Selection(range),
        },
        Some(_) => return Err("Choose either a selection or --view/--all".into()),
    };
    Ok((scope, line))
}

struct VimSelection {
    rows: Vec<u32>,
    row_end: usize,
    cols: Vec<usize>,
    col_end: usize,
    is_row_range: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ViewRowAnchor {
    Start,
    Before(u32),
    After(u32),
    ByPhys(usize),
}

#[derive(Clone, Copy, Default)]
struct AxisInsertion {
    at: usize,
    count: usize,
}

impl AxisInsertion {
    fn shifted(self, original: usize) -> usize {
        original + if original >= self.at { self.count } else { 0 }
    }

    fn original(self, shifted: usize) -> Option<usize> {
        if shifted < self.at {
            Some(shifted)
        } else if shifted >= self.at + self.count {
            Some(shifted - self.count)
        } else {
            None
        }
    }

    fn inserted(self) -> std::ops::Range<usize> {
        self.at..self.at + self.count
    }

    fn insert_in_view(self, view: &mut TableView, anchor: ViewRowAnchor) -> Result<(), String> {
        let mut base = Vec::with_capacity(view.base_row_indices.len() + self.count);
        let insertion = match anchor {
            ViewRowAnchor::Start => 0,
            ViewRowAnchor::Before(phys) => view
                .base_row_indices
                .iter()
                .position(|&row| row == phys)
                .ok_or("Insertion point is no longer available")?,
            ViewRowAnchor::After(phys) => view
                .base_row_indices
                .iter()
                .position(|&row| row == phys)
                .map(|pos| pos + 1)
                .ok_or("Insertion point is no longer available")?,
            ViewRowAnchor::ByPhys(at) => {
                // Fallback for direct physical-index callers and Vim selection expansion.
                if at == 0 {
                    0
                } else {
                    view.base_row_indices
                        .iter()
                        .position(|&row| row as usize + 1 == at)
                        .map(|pos| pos + 1)
                        .or_else(|| {
                            view.base_row_indices
                                .iter()
                                .position(|&row| row as usize == at)
                        })
                        .ok_or("Insertion point is no longer available")?
                }
            }
        };
        let (before, after) = view.base_row_indices.split_at(insertion);
        base.extend(before.iter().map(|&row| self.shifted(row as usize) as u32));
        base.extend(self.inserted().map(|row| row as u32));
        base.extend(after.iter().map(|&row| self.shifted(row as usize) as u32));
        view.base_row_indices = base.into();
        if !view.removed_records.is_empty() {
            view.removed_records = std::sync::Arc::new(view.removed_records.iter()
                .map(|&row| self.shifted(row as usize) as u32).collect());
        }
        view.bookmarked_rows = view
            .bookmarked_rows
            .iter()
            .map(|&row| self.shifted(row as usize) as u32)
            .collect();
        view.row_indices = view
            .row_indices
            .iter()
            .map(|&row| self.shifted(row as usize) as u32)
            .collect();
        Ok(())
    }
}

struct SelectionEdit {
    table: DataTable,
    view: TableView,
    rows: AxisInsertion,
    cols: AxisInsertion,
    edits: BufferEdits,
}

impl VimSelection {
    fn capture(view: &TableView, scope: ExportScope) -> io::Result<Self> {
        if view.transposed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Use :transpose to return to the normal layout before editing a selection",
            ));
        }
        let (rows, cols) = match scope {
            ExportScope::RowRange(r1, r2) => (
                resolve_inclusive_range(r1, r2, view.row_indices.len()),
                0..view.col_order.len(),
            ),
            ExportScope::RectBlock { r1, r2, c1, c2 } => (
                resolve_inclusive_range(r1, r2, view.row_indices.len()),
                resolve_inclusive_range(c1, c2, view.col_order.len()),
            ),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Expected a row range or visual selection",
                ));
            }
        };
        if rows.is_empty() || cols.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The selection has no cells",
            ));
        }
        let mut unique = HashSet::with_capacity(cols.len());
        if !view.col_order[cols.clone()]
            .iter()
            .all(|col| unique.insert(*col))
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The selection includes the same source column more than once. Select one copy of each column.",
            ));
        }
        let rows = view.row_indices[rows].to_vec();
        Ok(Self {
            row_end: *rows.last().expect("nonempty selection") as usize + 1,
            rows,
            col_end: cols.end,
            cols: view.col_order[cols].to_vec(),
            is_row_range: matches!(scope, ExportScope::RowRange(_, _)),
        })
    }

    /// Compute Vim's 1-based physical line and byte column while writing the selection.
    /// Counting source rows is insufficient when fields contain quoted newlines.
    fn write(
        &self,
        table: &DataTable,
        output: &mut File,
        target: Option<(usize, usize)>,
        prefix_lines: usize,
    ) -> io::Result<Option<(usize, usize)>> {
        let mut output = BufWriter::new(output);
        let mut position = (prefix_lines + 1, 1);
        let mut fields = Vec::new();
        let base_prefix = self
            .cols
            .iter()
            .copied()
            .filter(|&c| c < table.base_num_cols())
            .max()
            .map_or(0, |c| c + 1);
        let delim = table.delimiter();
        for (index, &row) in self.rows.iter().enumerate() {
            table.base_row_prefix_into(row as usize, base_prefix, &mut fields);
            let values = self.cols.iter().map(|&col| {
                fields.get(col).map_or_else(
                    || table.cell(row as usize, col),
                    |s| Cow::Borrowed(s.as_ref()),
                )
            });
            if let Some((target_row, col)) = target {
                if index < target_row {
                    position.0 += 1 + values
                        .clone()
                        .map(|s| memchr::memchr_iter(b'\n', s.as_bytes()).count())
                        .sum::<usize>();
                } else if index == target_row {
                    if col > 0 {
                        let mut prefix = Vec::new();
                        write_delimited_row(
                            &mut prefix,
                            values.clone().take(col),
                            delim,
                            false,
                            false,
                        )?;
                        *prefix.last_mut().expect("row has a newline") = delim;
                        position.0 += memchr::memchr_iter(b'\n', &prefix).count();
                        position.1 += prefix
                            .rsplit(|&b| b == b'\n')
                            .next()
                            .unwrap_or_default()
                            .len();
                    }
                    if let Some(value) = values.clone().nth(col) {
                        position.1 += usize::from(
                            value
                                .bytes()
                                .any(|b| b == delim || matches!(b, b'"' | b'\r' | b'\n')),
                        );
                    }
                }
            }
            write_delimited_row(&mut output, values, delim, false, false)?;
        }
        output.flush()?;
        Ok(target.map(|_| position))
    }

    fn insertion_index(&self) -> Option<usize> {
        if self.row_end == 0 {
            Some(0)
        } else {
            self.rows
                .iter()
                .position(|&row| row as usize + 1 == self.row_end)
                .map(|idx| idx + 1)
        }
    }

    /// Walk each record once, including quoted fields. Repeated cell lookups
    /// would parse all preceding columns again for every field in a wide row.
    fn comparison_changes(
        &self,
        app: &App,
        edited: &DataTable,
        inserted: AxisInsertion,
        mut changed: impl FnMut(usize, usize, &str),
    ) -> Result<(), String> {
        let mut before = Vec::new();
        let mut after = Vec::new();
        for (r, &row) in self.rows.iter().enumerate() {
            app.table.row_cells_into(row as usize, &mut before);
            edited.row_cells_into(inserted.shifted(r), &mut after);
            for (index, &col) in self.cols.iter().enumerate() {
                let value = after.get(index).map_or("", |value| value.as_ref());
                if before[col] != value {
                    app.editable_column(col)?;
                    changed(row as usize, col, value);
                }
            }
        }
        Ok(())
    }

    fn apply_mapped(&self, app: &mut App, edited: &DataTable) -> Result<bool, String> {
        let invalid = "Keep the row IDs, order and fields intact · use :vim --view for replacement";
        if edited.num_rows() != self.rows.len() || edited.num_cols() != self.cols.len() + 1
            || edited.col_name(0) != Some("_vitab_row") {
            return Err(invalid.into());
        }
        for (i, &col) in self.cols.iter().enumerate() {
            let expected = format!("[{}] {}", col + 1, app.table.col_name(col).unwrap_or(""));
            if edited.col_name(i + 1) != Some(expected.as_str()) {
                return Err(invalid.into());
            }
        }
        let mut changes = Vec::new();
        for (i, &row) in self.rows.iter().enumerate() {
            let raw = edited.raw_arena_line(i).ok_or(invalid)?;
            let mut fields = crate::table::record_fields(raw, edited.delimiter(), edited.quote());
            if fields.next().as_deref() != Some(row.to_string().as_str()) {
                return Err(invalid.into());
            }
            for &col in &self.cols {
                let value = fields.next().ok_or(invalid)?;
                if value != app.table.cell(row as usize, col) {
                    app.editable_column(col)?;
                    changes.push((row as usize, col, value.into_owned()));
                }
            }
            if fields.next().is_some() {
                return Err(invalid.into());
            }
        }
        if changes.is_empty() { return Ok(false); }
        let count = changes.len();
        let outside = app.commit_cell_changes(changes, app.cursor, "Edit visible fields in Vim".into())?;
        app.report_grid_edit("Edited", count, outside);
        Ok(true)
    }

    fn apply_comparison_cells(&self, app: &mut App, edited: &DataTable) -> Result<bool, String> {
        if edited.num_rows() != self.rows.len() || edited.num_cols() < self.cols.len() {
            return Err("Keep the existing rows and columns in this Vim edit. Use o to add rows or F2 for other structural edits.".into());
        }
        let extra = edited.num_cols() - self.cols.len();
        let structure_changed = self.structure_changed(&app.table, edited);
        let rebuild = extra > 0 || structure_changed;
        let mut changes = Vec::new();
        self.comparison_changes(app, edited, AxisInsertion::default(), |row, col, value| {
            if !rebuild {
                changes.push((row, col, value.to_owned()));
            }
        })?;
        if supports_buffer(app) && rebuild {
            let names = self.appended_names(edited);
            let Some(edit) = self.replace_cells_with_columns(
                &app.table,
                app.view(),
                edited,
                &names,
                Some(self.rows.len()),
                ViewRowAnchor::ByPhys(self.row_end),
            )?
            else {
                return Ok(false);
            };
            let cursor = self
                .rows
                .get(app.cursor.0)
                .and_then(|source| edit.view.row_indices.iter().position(|row| row == source))
                .unwrap_or(app.cursor.0);
            app.apply_selection_edit(edit, (cursor, app.cursor.1), "Edit table in Vim".into());
            app.status_msg = Some("Vim changes applied · u undo".into());
            return Ok(true);
        }
        if structure_changed {
            return Err("Keep the original column names or edit a TSV export".into());
        }
        if extra > 0 {
            let appended = self.appended_names(edited);
            let values = (0..edited.num_rows())
                .map(|r| {
                    edited
                        .row_cells(r)
                        .into_iter()
                        .map(Cow::into_owned)
                        .collect()
                })
                .collect();
            app.paste_expanding_grid(Some(0), self.cols.clone(), values, &appended)?;
            app.status_msg = Some(format!(
                "Edited in Vim · retained {extra} extra columns · C choose columns · u undo"
            ));
            return Ok(true);
        }
        if changes.is_empty() {
            return Ok(false);
        }
        let count = changes.len();
        let outside = app.commit_cell_changes(changes, app.cursor, "Vim cell edit".into())?;
        app.report_grid_edit("Edited", count, outside);
        Ok(true)
    }

    fn apply_comparison_insert(&self, app: &mut App, edited: &DataTable) -> Result<bool, String> {
        let index = self
            .insertion_index()
            .ok_or("The insertion row is outside the captured view")?;
        let added = edited
            .num_rows()
            .checked_sub(self.rows.len())
            .filter(|&count| count > 0)
            .ok_or("Keep the existing records and add at least one row at the insertion point")?;
        self.comparison_changes(
            app,
            edited,
            AxisInsertion {
                at: index,
                count: added,
            },
            |_, _, _| {},
        )?;
        let extra = self.appended_names(edited);
        let Some(edit) = self.replace_cells_with_columns(
            &app.table,
            app.view(),
            edited,
            &extra,
            Some(index),
            ViewRowAnchor::ByPhys(self.row_end),
        )?
        else {
            return Ok(false);
        };
        let visible = edit
            .view
            .row_indices
            .iter()
            .position(|&row| edit.rows.inserted().contains(&(row as usize)));
        let cursor = (visible.unwrap_or(app.cursor.0), app.cursor.1);
        let count = edit.rows.count;
        app.apply_selection_edit(edit, cursor, "Add rows in Vim".into());
        let suffix = if visible.is_none() {
            " · outside current filters"
        } else {
            ""
        };
        let columns = if extra.is_empty() {
            String::new()
        } else {
            format!(" · retained {} extra columns", extra.len())
        };
        app.status_msg = Some(format!(
            "Added {count} {} in Vim{suffix}{columns} · u: undo",
            if count == 1 { "row" } else { "rows" }
        ));
        Ok(true)
    }

    fn appended_names(&self, edited: &DataTable) -> Vec<Option<String>> {
        (self.cols.len()..edited.num_cols())
            .map(|col| edited.declared_base_column_name(col).map(str::to_owned))
            .collect()
    }

    fn structure_changed(&self, table: &DataTable, edited: &DataTable) -> bool {
        if !supports_grid_growth(table) {
            return false;
        }
        !table
            .standard_metadata_records()
            .eq(edited.standard_metadata_records())
            || self.cols.iter().enumerate().any(|(idx, &source)| {
                table.col_name(source).unwrap_or("") != edited.col_name(idx).unwrap_or("")
            })
    }

    fn replace_cells(
        &self,
        table: &DataTable,
        view: &TableView,
        edited: &DataTable,
    ) -> Result<Option<SelectionEdit>, String> {
        self.replace_cells_with_columns(
            table,
            view,
            edited,
            &[],
            None,
            ViewRowAnchor::ByPhys(self.row_end),
        )
    }

    fn replace_cells_with_columns(
        &self,
        table: &DataTable,
        view: &TableView,
        edited: &DataTable,
        appended_names: &[Option<String>],
        comparison_insert_at: Option<usize>,
        view_anchor: ViewRowAnchor,
    ) -> Result<Option<SelectionEdit>, String> {
        if self.is_row_range && comparison_insert_at.is_none() {
            if edited.num_rows() < self.rows.len() {
                return Err(
                    "Row selection shrank in Vim · delete rows with dd in ViTab".into(),
                );
            }
            if edited.num_cols() < self.cols.len() {
                return Err(
                    "Row selection column count shrank in Vim · hide columns with - in ViTab"
                        .into(),
                );
            }
        }
        let rows = AxisInsertion {
            at: self.row_end,
            count: edited.num_rows().saturating_sub(self.rows.len()),
        };
        let cols = AxisInsertion {
            at: if appended_names.is_empty() {
                (*self.cols.last().expect("nonempty selection") + 1).min(table.base_num_cols())
            } else {
                table.base_num_cols()
            },
            count: edited.num_cols().saturating_sub(self.cols.len()),
        };
        let row_count = table.num_rows().saturating_add(rows.count);
        if row_count > u32::MAX as usize {
            return Err("Vim selection exceeds the supported row limit".into());
        }
        let col_count = table
            .num_cols()
            .checked_add(cols.count)
            .ok_or("Vim selection exceeds the supported column limit")?;
        let compare_structure =
            comparison_insert_at.is_some() && self.structure_changed(table, edited);
        if comparison_insert_at.is_some()
            && table.headers().is_some()
            && edited
                .headers()
                .is_none_or(|headers| headers.len() < self.cols.len())
        {
            return Err("Keep a header for each original column in the comparison".into());
        }
        if compare_structure
            && self.cols.iter().enumerate().any(|(i, &col)| {
                col >= table.base_num_cols() && table.col_name(col) != edited.col_name(i)
            })
        {
            return Err("Keep derived column names unchanged in Vim".into());
        }
        // Match by the physical coordinates captured when opening Vim, even if the view
        // was filtered, sorted, or had its columns rearranged.
        if view.marked_parent.is_some() && (cols.count != 0 || compare_structure) {
            return Err("Return from marked rows with q before changing table structure".into());
        }
        let insertion = comparison_insert_at.unwrap_or(self.rows.len());
        let original_rows = self.rows.iter().map(|&row| rows.shifted(row as usize));
        let selected_rows: HashMap<_, _> = original_rows
            .clone()
            .take(insertion)
            .chain(rows.inserted())
            .chain(original_rows.skip(insertion))
            .enumerate()
            .map(|(r, row)| (row, r))
            .collect();
        let mut selected_cols = vec![None; col_count];
        for (c, col) in self
            .cols
            .iter()
            .map(|&col| cols.shifted(col))
            .chain(cols.inserted())
            .enumerate()
        {
            selected_cols[col] = Some(c);
        }

        let inserted_names = new_column_names(table, cols.inserted(), appended_names);
        let old_base = table.base_num_cols();
        let base_width = cols.shifted(old_base);
        let mut edits = BufferEdits {
            rows: vec![false; row_count],
            cols: vec![ColumnEdit::Clean; col_count],
        };
        edits.rows[rows.inserted()].fill(true);
        edits.cols[cols.inserted()].fill(ColumnEdit::Structural);
        let mut next = if compare_structure
            || rows.count != 0
            || base_width != old_base
            || selected_cols[..base_width].iter().any(Option::is_some)
        {
            let mut text = Vec::new();
            if table.headers().is_some() {
                let mut headers: Vec<_> = (0..base_width)
                    .map(|col| {
                        if let Some(original) = cols.original(col) {
                            if compare_structure && let Some(index) = selected_cols[col] {
                                if table.col_name(original) != edited.col_name(index) {
                                    edits.cols[col] = ColumnEdit::Structural;
                                }
                                return edited.declared_base_column_name(index);
                            }
                            table.declared_base_column_name(original)
                        } else {
                            Some(inserted_names[col - cols.at].as_str())
                        }
                    })
                    .collect();
                while headers.last() == Some(&None) {
                    headers.pop();
                }
                write_delimited_row(
                    &mut text,
                    headers
                        .into_iter()
                        .map(|header| Cow::Borrowed(header.unwrap_or(""))),
                    table.delimiter(),
                    false,
                    false,
                )
                .map_err(|err| err.to_string())?;
            }
            let mut fields = Vec::new();
            let mut replacements = Vec::new();
            for row in 0..row_count {
                if let Some(original) = rows.original(row) {
                    table.base_row_prefix_into(original, old_base, &mut fields);
                } else {
                    fields.clear();
                }
                let edited_row = selected_rows.get(&row).copied();
                if let Some(r) = edited_row {
                    edited.row_cells_into(r, &mut replacements);
                }
                let values = (0..base_width).map(|c| match (edited_row, selected_cols[c]) {
                    (Some(_), Some(index)) => {
                        let value = replacements.get(index).map_or("", |s| s.as_ref());
                        let old = cols
                            .original(c)
                            .and_then(|c| fields.get(c))
                            .map_or("", |s| s.as_ref());
                        if value != old {
                            edits.rows[row] = true;
                            edits.cols[c].merge(ColumnEdit::Value(row));
                        }
                        Cow::Borrowed(value)
                    }
                    _ => cols
                        .original(c)
                        .and_then(|c| fields.get(c).map(|s| Cow::Borrowed(s.as_ref())))
                        .unwrap_or(Cow::Borrowed("")),
                });
                write_delimited_row(&mut text, values, table.delimiter(), false, false)
                    .map_err(|err| err.to_string())?;
            }
            let source = if compare_structure { edited } else { table };
            source.replace_editor_buffer(
                String::from_utf8(text).expect("delimited table is UTF-8"),
                table.headers().is_some(),
            )?
        } else {
            table.buffer_snapshot()
        };

        let previous_extra = table.snapshot_extra_columns();
        // Insertion can shift both rows and columns. Fold pending snapshot edits
        // into their packed values before these coordinates change.
        let edited_extras: HashSet<_> = table.snapshot_cell_edits().values()
            .flat_map(|fields| fields.iter().map(|(col, _)| *col))
            .filter(|&col| col >= old_base)
            .collect();
        if !edited_extras.is_empty() && next.has_cell_edits() {
            next.retain_base_edits();
        }
        let extra: Vec<_> = (base_width..col_count)
            .map(|col| {
                let source_col = cols.original(col);
                let original = source_col.map(|col| &previous_extra[col - old_base]);
                let mut column = original.cloned().unwrap_or_else(|| ExtraColumn {
                    name: inserted_names[col - cols.at].clone(),
                    values: PackedCol::from_strings(Vec::new(), 0),
                    origin: None,
                    kind: ExtraColumnKind::User,
                });
                if let Some(origin) = &mut column.origin {
                    origin.source_phys_col = cols.shifted(origin.source_phys_col);
                }
                if rows.count != 0 || selected_cols[col].is_some()
                    || source_col.is_none_or(|c| edited_extras.contains(&c))
                {
                    let previous = |row: usize| match (rows.original(row), source_col) {
                        (Some(r), Some(c)) => table.cell(r, c),
                        _ => Cow::Borrowed(""),
                    };
                    let values = (0..row_count)
                        .map(
                            |row| match (selected_rows.get(&row).copied(), selected_cols[col]) {
                                (Some(r), Some(c)) => {
                                    let value = edited.cell(r, c);
                                    let old = previous(row);
                                    if value != old {
                                        edits.rows[row] = true;
                                        edits.cols[col].merge(ColumnEdit::Value(row));
                                    }
                                    value.into_owned()
                                }
                                _ => previous(row).into_owned(),
                            },
                        )
                        .collect();
                    column.values.replace_rows(values, row_count);
                }
                column
            })
            .collect();
        if !compare_structure && !edits.rows.contains(&true) && edits.cols.iter().all(|&col| col == ColumnEdit::Clean) {
            return Ok(None);
        }
        next.restore_extra_columns(&extra);

        let old_cols = &view.col_order;
        let mut view = view.clone();
        if compare_structure && table.headers() != next.headers() {
            super::row_roles::rebind_header(table, &next, old_cols, &mut view)?;
        }
        if rows.count != 0 {
            rows.insert_in_view(&mut view, view_anchor)?;
            if let Some(parent) = &mut view.marked_parent {
                let parent = std::sync::Arc::make_mut(parent);
                rows.insert_in_view(&mut parent.view, view_anchor)?;
                parent.record = parent.record.map(|id| rows.shifted(id as usize) as u32);
            }
        }
        if cols.count != 0 {
            view.suspended_filters.shift_columns(cols.at, cols.count);
            for col in &mut view.col_order {
                *col = cols.shifted(*col);
            }
            if let Some(prefix) = &mut view.prefix_col_order {
                for col in prefix {
                    *col = cols.shifted(*col);
                }
            }
            let mut order = view.col_order.clone();
            let pos = if appended_names.is_empty() {
                self.col_end
            } else {
                order.len()
            };
            order.splice(pos..pos, cols.inserted());
            if pos < view.pinned_cols {
                view.pinned_cols += cols.count;
            }
            view.apply_col_order(&next, order)
                .map_err(|err| err.to_string())?;
        }
        view.recompute(&next).map_err(|err| err.to_string())?;
        Ok(Some(SelectionEdit {
            table: next,
            view,
            rows,
            cols,
            edits,
        }))
    }
}

fn new_column_names(
    table: &DataTable,
    columns: std::ops::Range<usize>,
    preferred: &[Option<String>],
) -> Vec<String> {
    if columns.is_empty() {
        return Vec::new();
    }
    let mut used: HashSet<_> = (0..table.num_cols())
        .filter_map(|c| table.col_name(c))
        .map(str::to_owned)
        .collect();
    columns
        .enumerate()
        .map(|(index, col)| {
            if let Some(Some(name)) = preferred.get(index)
                && !name.is_empty()
                && used.insert(name.clone())
            {
                return name.clone();
            }
            let mut name = format!("col_{}", col + 1);
            while !used.insert(name.clone()) {
                name.push('_');
            }
            name
        })
        .collect()
}

struct VimBuffer {
    dir: TempDir,
    path: PathBuf,
    original: File,
    has_header: bool,
    metadata_bytes: usize,
    native_prefix_bytes: usize,
    selection: Option<VimSelection>,
    scope: VimScope,
    insert_position: Option<(usize, usize)>,
}

impl VimBuffer {
    fn new(table: &DataTable, view: &TableView, scope: VimScope) -> io::Result<Self> {
        let dir = Builder::new().prefix("vitab-vim-").tempdir()?;
        let ext = if table.delimiter() == b',' {
            "csv"
        } else {
            "tsv"
        };
        let full_view;
        let (export, basename) = match scope {
            VimScope::View => (view, "view"),
            VimScope::Mapped(_) => (view, "visible"),
            VimScope::All => {
                full_view = TableView::initial(table);
                (&full_view, "table")
            }
            VimScope::Selection(_) => (view, "selection"),
            VimScope::CompareEdit { .. } => (view, "comparison"),
            VimScope::CompareInsert { .. } => (view, "comparison-insert"),
        };
        let selection = match scope {
            VimScope::Selection(range) => Some(VimSelection::capture(view, range)?),
            VimScope::Mapped(range) => Some(VimSelection::capture(
                view,
                range.unwrap_or(ExportScope::RowRange(
                    0,
                    view.row_indices.len().saturating_sub(1),
                )),
            )?),
            VimScope::CompareEdit { .. } => Some(VimSelection::capture(
                view,
                ExportScope::RowRange(0, view.row_indices.len().saturating_sub(1)),
            )?),
            VimScope::CompareInsert { at } => {
                let mut seen = HashSet::new();
                if view.col_order.is_empty() || !view.col_order.iter().all(|&col| seen.insert(col))
                {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Choose distinct visible columns before adding rows",
                    ));
                }
                Some(VimSelection {
                    rows: view.row_indices.to_vec(),
                    row_end: at,
                    cols: view.col_order.clone(),
                    col_end: view.col_order.len(),
                    is_row_range: false,
                })
            }
            _ => None,
        };
        let target = match scope {
            VimScope::CompareEdit { row, col } => {
                if row >= view.row_indices.len() || col >= view.col_order.len() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Choose a visible cell first",
                    ));
                }
                Some((row, col))
            }
            VimScope::CompareInsert { .. } => {
                let selection = selection
                    .as_ref()
                    .expect("comparison insert has a selection");
                let index = selection.insertion_index().ok_or_else(|| {
                    io::Error::new(
                        io::ErrorKind::InvalidInput,
                        "Choose a visible record before adding rows",
                    )
                })?;
                Some((index, 0))
            }
            _ => None,
        };
        let path = dir.path().join(format!("{basename}.{ext}"));
        let mut original = tempfile::tempfile_in(dir.path())?;
        let comparison = target.is_some();
        let structured = (selection.is_none() || comparison) && !export.transposed;
        let has_header = matches!(scope, VimScope::Mapped(_)) || (structured && table.headers().is_some());
        let mut prefix = Vec::new();
        if structured {
            if table.bio_format() == BioFormat::Standard {
                for record in table.standard_metadata_records() {
                    writeln!(prefix, "{record}")?;
                }
            } else if let Some(header) = table.raw_vcf_header() {
                if let Some((metadata, _)) = header.rsplit_once('\n') {
                    writeln!(prefix, "{metadata}")?;
                }
            } else {
                for line in table.meta_lines() {
                    writeln!(prefix, "{line}")?;
                }
            }
        }
        let metadata_bytes = prefix.len();
        if comparison && has_header {
            let headers = export.col_order.iter().map(|&col| {
                let name = table.col_name(col).unwrap_or("");
                if table.bio_format() == BioFormat::Vcf && col == 0 && name == "CHROM" {
                    Cow::Borrowed("#CHROM")
                } else {
                    Cow::Borrowed(name)
                }
            });
            let protect_hash = table.bio_format() == BioFormat::Standard;
            write_delimited_row(&mut prefix, headers, table.delimiter(), protect_hash, false)?;
        }
        let native_prefix_bytes = if comparison && !supports_grid_growth(table) {
            prefix.len()
        } else {
            0
        };
        original.write_all(&prefix)?;
        let insert_position = if matches!(scope, VimScope::Mapped(_)) {
            let selection = selection.as_ref().expect("mapped vim has a selection");
            let mut writer = BufWriter::new(&mut original);
            let headers = std::iter::once("_vitab_row".to_owned()).chain(
                selection
                    .cols
                    .iter()
                    .map(|&col| format!("[{}] {}", col + 1, table.col_name(col).unwrap_or(""))),
            );
            write_delimited_row(&mut writer, headers.map(Cow::Owned), table.delimiter(), false, false)?;
            for &row in &selection.rows {
                let values = std::iter::once(Cow::Owned(row.to_string())).chain(
                    selection.cols.iter().map(|&col| table.cell(row as usize, col)),
                );
                write_delimited_row(&mut writer, values, table.delimiter(), false, false)?;
            }
            writer.flush()?;
            None
        } else if let Some(selection) = &selection {
            let lines = memchr::memchr_iter(b'\n', &prefix).count();
            let mut position = selection.write(table, &mut original, target, lines)?;
            if matches!(scope, VimScope::CompareInsert { .. }) {
                // The newly opened line is empty, even if the next record begins in quotes.
                position = position.map(|(row, _)| (row, 1));
            }
            position
        } else {
            write_delimited(
                &mut original,
                table,
                export,
                ExportScope::AllVisible,
                table.delimiter(),
            )?;
            None
        };
        original.rewind()?;
        io::copy(&mut original, &mut File::create(&path)?)?;
        original.rewind()?;
        Ok(Self {
            dir,
            path,
            original,
            has_header,
            metadata_bytes,
            native_prefix_bytes,
            selection,
            scope,
            insert_position,
        })
    }

    fn build_command(&self, line: Option<NonZeroU32>) -> Command {
        let mut command = Command::new("vim");
        // User startup hooks can re-enable modelines after --cmd, before
        // Vim reads this data. Use a clean session for temporary table files.
        command.args([
            "-N",
            "-u",
            "NONE",
            "-U",
            "NONE",
            "-n",
            "-i",
            "NONE",
            "--cmd",
            "set nomodeline modelines=0 nobackup nowritebackup",
            "-c",
            "nnoremap <silent> <buffer> <F2> :update<Bar>qall<CR>",
            "-c",
            "inoremap <silent> <buffer> <F2> <Esc>:update<Bar>qall<CR>",
        ]);
        if let Some(line) = line {
            command.arg(format!("+{line}"));
        }
        if let Some((row, col)) = self.insert_position {
            if matches!(self.scope, VimScope::CompareInsert { .. }) {
                // Seed the draft inside Vim so :q! leaves the original buffer unchanged.
                command.arg("-c");
                if row > 1
                    || self
                        .selection
                        .as_ref()
                        .is_some_and(|selection| !selection.rows.is_empty())
                {
                    command.arg(format!("call append({}, '')", row - 1));
                } else {
                    command.arg("call setline(1, '')");
                }
            }
            command.args(["-c", "setlocal virtualedit=onemore", "-c"]);
            command.arg(format!("call cursor({row}, {col})"));
            command.args(["-c", "startinsert"]);
        }
        command.arg("--").arg(&self.path);
        command
    }

    fn command(&self, line: Option<NonZeroU32>) -> io::Result<Command> {
        let mut command = self.build_command(line);
        #[cfg(unix)]
        if !io::stdout().is_terminal() || !io::stderr().is_terminal() {
            let tty = std::fs::OpenOptions::new().write(true).open("/dev/tty")?;
            command.stdout(tty.try_clone()?).stderr(tty);
        }
        Ok(command)
    }

    fn read_saved(
        &mut self,
        table: &DataTable,
        status: ExitStatus,
    ) -> Result<Option<DataTable>, String> {
        if !std::fs::symlink_metadata(&self.path)
            .map_err(|err| err.to_string())?
            .is_file()
        {
            return Err("Vim buffer is not a regular file".into());
        }
        let mut edited = File::open(&self.path).map_err(|err| err.to_string())?;
        self.original.rewind().map_err(|err| err.to_string())?;
        if same_bytes(&mut self.original, &mut edited).map_err(|err| err.to_string())? {
            return Ok(None);
        }
        if !status.success() {
            return Err(format!("Vim exited with {status}"));
        }
        edited.rewind().map_err(|err| err.to_string())?;
        let limit = max_decompress_bytes();
        let mut bytes = Vec::new();
        edited
            .take((limit as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|err| err.to_string())?;
        if bytes.len() > limit {
            return Err(format!(
                "Vim buffer exceeds the input limit of {}",
                format_byte_limit(limit)
            ));
        }
        let text =
            String::from_utf8(bytes).map_err(|_| "Vim buffer is not valid UTF-8".to_owned())?;
        let comparison = matches!(
            self.scope,
            VimScope::CompareEdit { .. } | VimScope::CompareInsert { .. }
        );
        if comparison && !supports_grid_growth(table) {
            let Some(body) = text.get(self.native_prefix_bytes..) else {
                return Err("Keep the original format's metadata and column names".into());
            };
            if !self.same_prefix(text.as_bytes(), self.native_prefix_bytes)? {
                return Err("Keep native metadata and column names or edit a TSV export".into());
            }
            let scratch = DataTable::from_owned(None, Vec::new(), table.delimiter(), Some(b'"'));
            return scratch
                .replace_editor_buffer(body.to_owned(), false)
                .map(Some);
        }
        let unchanged = self.same_prefix(text.as_bytes(), self.metadata_bytes)?;
        let added_metadata =
            unchanged && self.has_header && text[self.metadata_bytes..].starts_with("##");
        if matches!(self.scope, VimScope::Mapped(_)) && added_metadata {
            return Err("Cannot add metadata to a mapped view · use :vim --all".into());
        }
        let parsed = if added_metadata || !unchanged {
            table.replace_editor_buffer_with_metadata(text, self.has_header)?
        } else if self.metadata_bytes == 0 {
            table.replace_editor_buffer(text, self.has_header)?
        } else {
            table.replace_editor_buffer(text[self.metadata_bytes..].to_owned(), self.has_header)?
        };
        Ok(Some(parsed))
    }

    fn same_prefix(&mut self, edited: &[u8], len: usize) -> Result<bool, String> {
        let Some(prefix) = edited.get(..len) else {
            return Ok(false);
        };
        self.original.rewind().map_err(|err| err.to_string())?;
        let mut bytes = [0; 8192];
        for chunk in prefix.chunks(bytes.len()) {
            self.original
                .read_exact(&mut bytes[..chunk.len()])
                .map_err(|err| err.to_string())?;
            if &bytes[..chunk.len()] != chunk {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn keep(self) -> PathBuf {
        let Self { dir, path, .. } = self;
        let _ = dir.keep();
        path
    }
}

fn same_bytes(original: &mut File, edited: &mut File) -> io::Result<bool> {
    if original.metadata()?.len() != edited.metadata()?.len() {
        return Ok(false);
    }
    let mut original = BufReader::new(original);
    let mut received = [0; 8192];
    loop {
        let expected = original.fill_buf()?;
        let len = expected.len();
        if len == 0 {
            return Ok(true);
        }
        edited.read_exact(&mut received[..len])?;
        if received[..len] != *expected {
            return Ok(false);
        }
        original.consume(len);
    }
}

impl TerminalSession {
    fn run_editor(&mut self, command: &mut Command) -> io::Result<io::Result<ExitStatus>> {
        self.terminal.show_cursor()?;
        super::leave_screen(self.terminal.backend_mut())?;
        TUI_OWNS_TERMINAL.set(false);
        crossterm::terminal::disable_raw_mode()?;

        let status = command.status();

        crossterm::terminal::enable_raw_mode()?;
        TUI_OWNS_TERMINAL.set(true);
        super::enter_screen(self.terminal.backend_mut())?;
        self.terminal.hide_cursor()?;
        self.terminal.clear()?;
        Ok(status)
    }
}

pub(super) fn edit_in_vim(
    app: &mut App,
    session: &mut TerminalSession,
    scope: VimScope,
    line: Option<NonZeroU32>,
) -> io::Result<()> {
    let pane = app.active_table_mut();
    let (mut buffer, mut command) = match VimBuffer::new(&pane.table, pane.view(), scope)
        .and_then(|buffer| buffer.command(line).map(|command| (buffer, command)))
    {
        Ok(prepared) => prepared,
        Err(err) => {
            pane.status_msg = Some(format!("Cannot prepare Vim buffer: {err}"));
            return Ok(());
        }
    };
    let status = match session.run_editor(&mut command) {
        Ok(Ok(status)) => status,
        Ok(Err(err)) => {
            pane.status_msg = Some(format!("Cannot start Vim: {err}"));
            return Ok(());
        }
        Err(err) => {
            let path = buffer.keep();
            return Err(io::Error::new(
                err.kind(),
                format!("{err}. Vim buffer: {}", path.display()),
            ));
        }
    };
    match buffer.read_saved(&pane.table, status) {
        Ok(Some(table)) => {
            let imported = if let Some(selection) = &buffer.selection {
                let result = match scope {
                    VimScope::Mapped(_) => selection.apply_mapped(pane, &table),
                    VimScope::CompareEdit { .. } => selection.apply_comparison_cells(pane, &table),
                    VimScope::CompareInsert { .. } => {
                        selection.apply_comparison_insert(pane, &table)
                    }
                    _ => selection.cols.iter()
                        .try_for_each(|&column| pane.editable_column(column))
                        .and_then(|()| selection.replace_cells(&pane.table, pane.view(), &table))
                        .map(|edit| {
                            if let Some(edit) = edit {
                                pane.apply_editor_selection(edit);
                                true
                            } else {
                                false
                            }
                        }),
                };
                match result {
                    Ok(true) => true,
                    Ok(false) => {
                        pane.last_table_edit = None;
                        pane.visual_feedback = pane.mode.is_visual();
                        pane.status_msg = Some("Vim selection unchanged".into());
                        false
                    }
                    Err(err) => {
                        let path = buffer.keep();
                        pane.status_msg = Some(format!(
                            "Cannot apply Vim selection · draft kept at\n{}\n{err}",
                            path.display()
                        ));
                        false
                    }
                }
            } else {
                pane.apply_editor_buffer(table);
                true
            };
            if imported {
                app.refresh_file_diff();
            }
        }
        Ok(None) => {
            // F2 returns after the input handler has finished. Keep the
            // selection, but show the result until the next action.
            pane.visual_feedback = pane.mode.is_visual();
            pane.status_msg = Some(if status.success() {
                "Vim buffer unchanged".into()
            } else {
                format!("Vim exited with {status} · buffer unchanged")
            });
        }
        Err(err) => {
            let path = buffer.keep();
            pane.status_msg = Some(format!(
                "Cannot import Vim buffer · draft kept at\n{}\n{err}",
                path.display()
            ));
        }
    }
    Ok(())
}

impl App {
    fn apply_editor_buffer(&mut self, table: DataTable) {
        self.row_copy_owner = std::sync::Arc::new(());
        let mut view = TableView::initial(&table);
        view.wrap = self.view().wrap;
        self.history.set_current_cursor(self.cursor);
        self.history.push_replacement_buffer(
            view,
            (0, 0),
            &self.table,
            &table,
            BufferChange::Replace,
            "Vim edit".into(),
        );
        self.cursor = (0, 0);
        self.scroll_offset = (0, 0);
        self.finish_editor_edit(table);
        self.status_msg = Some("Vim edit imported · buffer replaced · u: undo".into());
    }

    fn apply_editor_selection(&mut self, edit: SelectionEdit) {
        let message = if edit.rows.count == 0 && edit.cols.count == 0 {
            "Vim selection imported · u: undo".into()
        } else {
            format!(
                "Vim selection imported · +{} rows, +{} cols · u: undo",
                edit.rows.count, edit.cols.count
            )
        };
        self.apply_selection_edit(edit, self.cursor, "Vim selection".into());
        self.status_msg = Some(message);
    }

    fn apply_selection_edit(
        &mut self,
        mut edit: SelectionEdit,
        cursor: (usize, usize),
        label: String,
    ) {
        self.history.set_current_cursor(self.cursor);
        // Re-encoding folds sparse cell changes into the backing. Carry their
        // save requirements forward using source records, never display order.
        let start = self.table.row_layout().data_start;
        let removed = &self.view().removed_records;
        let is_removed = |record: usize| {
            record
                .checked_sub(start)
                .and_then(|r| u32::try_from(r).ok())
                .is_some_and(|id| removed.contains(&id))
        };
        let mut include_record = |record: usize| -> bool {
            if is_removed(record) {
                return false;
            }
            if let Some(row) = record.checked_sub(start) {
                edit.edits.rows[edit.rows.shifted(row)] = true;
                return true;
            }
            false
        };
        if let Some((prev, offset)) = self.history.pending_buffer_edits() {
            let mut had_prev_dirty_rows = false;
            let mut has_surviving_prev_dirty_rows = false;
            for (row, &changed) in prev.rows.iter().enumerate() {
                if changed {
                    had_prev_dirty_rows = true;
                    if include_record(offset + row) {
                        has_surviving_prev_dirty_rows = true;
                    }
                }
            }
            for (col, &changed) in prev.cols.iter().enumerate().take(self.table.num_cols()) {
                let target = edit.cols.shifted(col);
                let change = match changed {
                    ColumnEdit::Value(row) => {
                        let record = offset + row;
                        if is_removed(record) || record < start {
                            continue;
                        }
                        ColumnEdit::Value(edit.rows.shifted(record - start))
                    }
                    ColumnEdit::MultipleRows if had_prev_dirty_rows && !has_surviving_prev_dirty_rows => continue,
                    other => other,
                };
                edit.edits.cols[target].merge(change);
            }
        }
        for (record, col) in self.history.cells_required_for_save(&self.table) {
            if is_removed(record) {
                continue;
            }
            if include_record(record) {
                let row = edit.rows.shifted(record - start);
                edit.edits.cols[edit.cols.shifted(col)].merge(ColumnEdit::Value(row));
            }
        }
        let fm_dirty = self.history.front_matter_dirty(&self.table);
        // Former headers and comments are now data. Keep their obligations
        // when a paste or insertion shifts both axes into a fresh buffer.
        for record in fm_dirty.new_data.chain(self.history.restored_records(&self.table)) {
            if include_record(record) {
                let row = edit.rows.shifted(record - start);
                for col in 0..self.table.source_record_width(record) {
                    edit.edits.cols[edit.cols.shifted(col)].merge(ColumnEdit::Value(row));
                }
            }
        }
        for col in fm_dirty.edited_header_cols {
            if col < self.table.num_cols() {
                let target = edit.cols.shifted(col);
                if target < edit.edits.cols.len() {
                    edit.edits.cols[target].merge(ColumnEdit::Structural);
                }
            }
        }
        let change = BufferChange::Patch {
            edits: edit.edits,
            inserted_cols: edit.cols.inserted(),
        };
        self.history.push_replacement_buffer(
            edit.view,
            cursor,
            &self.table,
            &edit.table,
            change,
            label,
        );
        self.cursor = cursor;
        self.finish_editor_edit(edit.table);
    }

    /// Overwrite available visible records and insert any overflow after the last
    /// captured source record, leaving filtered-out records in place.
    pub(super) fn paste_expanding_grid(
        &mut self,
        start_row: Option<usize>,
        columns: Vec<usize>,
        values: Vec<Vec<String>>,
        appended_names: &[Option<String>],
    ) -> Result<usize, String> {
        if !supports_grid_growth(&self.table) {
            let row = start_row.ok_or("Open a TSV view to add new rows to this table")?;
            return self.paste_with_extra_view_columns(row, &columns, &values, appended_names);
        }
        let rows = start_row.map_or_else(Vec::new, |row| {
            self.view().row_indices[row..]
                .iter()
                .take(values.len())
                .copied()
                .collect()
        });
        let selection = VimSelection {
            row_end: rows.last().map_or(0, |&row| row as usize + 1),
            rows,
            cols: columns,
            col_end: self.view().col_order.len(),
            is_row_range: false,
        };
        let values =
            DataTable::from_owned(None, values, self.table.delimiter(), self.table.quote());
        let anchor = selection
            .rows
            .last()
            .copied()
            .map_or(ViewRowAnchor::Start, ViewRowAnchor::After);
        let Some(edit) = selection.replace_cells_with_columns(
            &self.table,
            self.view(),
            &values,
            appended_names,
            None,
            anchor,
        )?
        else {
            return Ok(0);
        };
        let focus = start_row
            .map(|row| edit.rows.shifted(self.view().row_indices[row] as usize))
            .unwrap_or(0);
        let cursor = (
            edit.view
                .row_indices
                .iter()
                .position(|&row| row as usize == focus)
                .unwrap_or(self.cursor.0),
            self.cursor.1,
        );
        let changed = edit.edits.rows.iter().filter(|&&dirty| dirty).count();
        let visible = edit
            .view
            .row_indices
            .iter()
            .filter(|&&r| edit.edits.rows[r as usize])
            .count();
        self.apply_selection_edit(edit, cursor, "Paste cells".into());
        Ok(changed.saturating_sub(visible))
    }

    /// Keep the source record format intact by attaching the additional fields to the view.
    fn paste_with_extra_view_columns(
        &mut self,
        start: usize,
        columns: &[usize],
        values: &[Vec<String>],
        preferred: &[Option<String>],
    ) -> Result<usize, String> {
        let sources = &self.view().row_indices[start..start + values.len()];
        let mut next = self.table.buffer_snapshot();
        let original = &self.table;
        let changes = sources.iter().zip(values).flat_map(|(&row, values)| {
            columns
                .iter()
                .copied()
                .zip(values)
                .filter_map(move |(col, value)| {
                    if original.cell(row as usize, col) != value.as_str() {
                        Some((row as usize, col, value.clone()))
                    } else {
                        None
                    }
                })
        });
        let edits = self.table.with_cell_edits(changes);
        next.restore_cell_edits(edits);
        let added = self.table.num_cols()..self.table.num_cols() + preferred.len();
        let names = new_column_names(&self.table, added.clone(), preferred);
        let mut extra = self.table.snapshot_extra_columns();
        for (index, name) in names.into_iter().enumerate() {
            let mut fields = vec![String::new(); self.table.num_rows()];
            for (&row, values) in sources.iter().zip(values) {
                if let Some(value) = values.get(columns.len() + index) {
                    fields[row as usize].clone_from(value);
                }
            }
            extra.push(ExtraColumn {
                name,
                values: PackedCol::from_strings(fields, self.table.num_rows()),
                origin: None,
                kind: ExtraColumnKind::User,
            });
        }
        next.restore_extra_columns(&extra);
        let mut view = self.view().clone();
        let order = view.col_order.iter().copied().chain(added).collect();
        view.apply_col_order(&next, order)
            .map_err(|err| err.to_string())?;
        view.recompute(&next).map_err(|err| err.to_string())?;
        let cursor = (
            sources
                .first()
                .and_then(|source| view.row_indices.iter().position(|row| row == source))
                .unwrap_or(self.cursor.0),
            self.cursor.1,
        );
        let outside = if view.row_indices.len() == next.num_rows() {
            0
        } else {
            let visible: HashSet<_> = view.row_indices.iter().copied().collect();
            sources.iter().filter(|row| !visible.contains(row)).count()
        };
        let mut edits = BufferEdits {
            rows: vec![false; next.num_rows()],
            cols: vec![ColumnEdit::Clean; next.num_cols()],
        };
        edits.cols[self.table.num_cols()..].fill(ColumnEdit::Structural);
        for (&row, values) in sources.iter().zip(values) {
            edits.rows[row as usize] = values
                .iter()
                .skip(columns.len())
                .any(|value| !value.is_empty());
        }
        let edit = SelectionEdit {
            table: next,
            view,
            rows: AxisInsertion { at: 0, count: 0 },
            cols: AxisInsertion {
                at: self.table.num_cols(),
                count: preferred.len(),
            },
            edits,
        };
        self.apply_selection_edit(edit, cursor, "Paste and add view columns".into());
        Ok(outside)
    }

    #[cfg(test)]
    pub(super) fn insert_editor_row(
        &mut self,
        at: usize,
        column: usize,
        value: String,
    ) -> Result<(), String> {
        self.insert_editor_row_at(at, ViewRowAnchor::ByPhys(at), column, value)
    }

    pub(super) fn insert_editor_row_at(
        &mut self,
        at: usize,
        anchor: ViewRowAnchor,
        column: usize,
        value: String,
    ) -> Result<(), String> {
        let visible =
            self.insert_grid_rows_at(at, anchor, vec![column], vec![vec![value]], "Add row")?;
        self.status_msg = Some(if visible > 0 {
            "Added row · i: edit · p: paste · u: undo".into()
        } else {
            "Added row outside the current filters · :clear to show it".into()
        });
        Ok(())
    }

    /// Add mapped rows together in a single undo step using the structural editor.
    #[cfg(test)]
    pub(super) fn insert_grid_rows(
        &mut self,
        at: usize,
        columns: Vec<usize>,
        values: Vec<Vec<String>>,
        label: &str,
    ) -> Result<usize, String> {
        self.insert_grid_rows_at(at, ViewRowAnchor::ByPhys(at), columns, values, label)
    }

    pub(super) fn insert_grid_rows_at(
        &mut self,
        at: usize,
        anchor: ViewRowAnchor,
        columns: Vec<usize>,
        values: Vec<Vec<String>>,
        label: &str,
    ) -> Result<usize, String> {
        self.insert_grid_rows_with_columns_at(at, anchor, columns, values, &[], label)
    }

    pub(super) fn insert_grid_rows_with_columns_at(
        &mut self,
        at: usize,
        anchor: ViewRowAnchor,
        columns: Vec<usize>,
        values: Vec<Vec<String>>,
        names: &[Option<String>],
        label: &str,
    ) -> Result<usize, String> {
        let selection = VimSelection {
            rows: Vec::new(),
            row_end: at,
            cols: columns,
            col_end: self.cursor.1 + 1,
            is_row_range: false,
        };
        let values =
            DataTable::from_owned(None, values, self.table.delimiter(), self.table.quote());
        let Some(edit) = selection.replace_cells_with_columns(
            &self.table,
            self.view(),
            &values,
            names,
            None,
            anchor,
        )? else {
            return Err("Could not add rows".into());
        };
        let mut rows = edit
            .view
            .row_indices
            .iter()
            .enumerate()
            .filter(|&(_, &row)| edit.rows.inserted().contains(&(row as usize)));
        let visible = rows.next().map(|(idx, _)| idx);
        let count = usize::from(visible.is_some()) + rows.count();
        let current = self.view().row_indices.get(self.cursor.0).and_then(|&row| {
            let source = edit.rows.shifted(row as usize);
            edit.view
                .row_indices
                .iter()
                .position(|&row| row as usize == source)
        });
        let destination = visible.or(current).unwrap_or(self.cursor.0);
        self.apply_selection_edit(edit, (destination, self.cursor.1), label.into());
        Ok(count)
    }

    fn finish_editor_edit(&mut self, table: DataTable) {
        self.table = table;
        self.table_focus = TableFocus::Data;
        self.mode = Mode::Normal;
        self.last_search = None;
        self.search_position = None;
        self.last_table_edit = None;
        self.view_epoch = self.view_epoch.wrapping_add(1);
        self.refresh_file_metadata();
        self.clamp_cursor_and_scroll();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{table::LoadOptions, tui::ex::execute_ex_command};
    use std::os::unix::process::ExitStatusExt;

    fn table(text: &str) -> DataTable {
        DataTable::from_reader(text.as_bytes(), false, LoadOptions::default()).unwrap()
    }

    #[test]
    fn mapped_vim_checks_row_ids_before_applying_visible_edits() {
        let mut app = App::new(table("id\tname\n1\tone\n2\ttwo\n"), None, None);
        execute_ex_command(&mut app, "cut name").unwrap();
        let scope = default_scope(&app).unwrap();
        assert_eq!(scope, VimScope::Mapped(None));
        assert_eq!(
            execute_ex_command(&mut app, "%vim").unwrap(),
            super::super::AppAction::EditInVim {
                scope: VimScope::Mapped(None),
                line: None
            },
        );
        assert!(execute_ex_command(&mut app, "vi --cell").is_err());
        assert!(execute_ex_command(&mut app, "vi --insert").is_err());
        let mut buf = VimBuffer::new(&app.table, app.view(), scope).unwrap();
        let original = std::fs::read_to_string(&buf.path).unwrap();
        for variant in ["metadata", "short", "order", "valid"] {
            let invalid = variant != "valid";
            let mut text = original.replace("one", "first");
            if variant == "metadata" {
                text = format!("##note\n{text}");
            } else if variant == "short" {
                text = text.replace("1\ttwo", "1");
            } else if variant == "order" {
                text = text.replace("1\ttwo", "0\ttwo");
            }
            std::fs::write(&buf.path, text).unwrap();
            let parsed = buf.read_saved(&app.table, ExitStatus::from_raw(0));
            if variant == "metadata" {
                assert!(parsed.unwrap_err().contains("metadata"));
                continue;
            }
            let parsed = parsed.unwrap().unwrap();
            let result = buf.selection.as_ref().unwrap().apply_mapped(&mut app, &parsed);
            assert_eq!(result.is_err(), invalid);
            assert_eq!(app.table.cell(0, 1), if invalid { "one" } else { "first" });
            assert_eq!(app.table.cell(0, 0), "1");
        }
    }

    #[test]
    fn comparison_vim_position_accounts_for_quoted_multiline_values() {
        let data = table("id\tname\n1\t\"a\nb\"\n2\tBeta\n");
        let app = App::new(data, None, None);
        let scope = VimScope::CompareEdit { row: 1, col: 1 };
        let buffer = VimBuffer::new(&app.table, app.view(), scope).unwrap();
        assert_eq!(buffer.insert_position, Some((4, 3)));
        assert_eq!(
            std::fs::read_to_string(&buffer.path).unwrap(),
            "id\tname\n1\t\"a\nb\"\n2\tBeta\n"
        );
    }

    #[test]
    fn comparison_vim_adds_multicolumn_rows_and_keeps_the_existing_rows() {
        let mut app = App::new(table("id\tname\n1\tone\n2\ttwo\n"), None, None);
        let mut buffer =
            VimBuffer::new(&app.table, app.view(), VimScope::CompareInsert { at: 1 }).unwrap();
        assert_eq!(
            std::fs::read_to_string(&buffer.path).unwrap(),
            "id\tname\n1\tone\n2\ttwo\n"
        );
        assert_eq!(buffer.insert_position, Some((3, 1)));
        assert!(
            buffer
                .read_saved(&app.table, ExitStatus::from_raw(0))
                .unwrap()
                .is_none()
        );
        std::fs::write(
            &buffer.path,
            "id\tname\textra\n1\tedited\n3\tthree\textra\n4\tfour\n2\ttwo\n",
        )
        .unwrap();
        let values = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        assert!(
            buffer
                .selection
                .as_ref()
                .unwrap()
                .apply_comparison_insert(&mut app, &values)
                .unwrap()
        );
        assert_eq!(app.table.num_cols(), 3);
        assert_eq!(app.table.col_name(2), Some("extra"));
        assert_eq!(app.table.cell(0, 1), "edited");
        assert_eq!(app.table.cell(1, 2), "extra");
        assert_eq!(app.table.num_rows(), 4);
        assert_eq!(app.table.cell(1, 1), "three");
        assert_eq!(app.table.cell(2, 1), "four");
        assert_eq!(app.table.cell(3, 1), "two");
        app.traverse_history(false);
        assert_eq!(app.table.num_rows(), 2);
    }

    #[test]
    fn comparison_vim_edit_retains_filtered_out_records_and_save_protection() {
        let mut app = App::new(table("id\tname\n1\tone\n2\ttwo\n"), None, None);
        app.apply_filter_expr("$id == 2".into()).unwrap();
        let mut buffer = VimBuffer::new(
            &app.table,
            app.view(),
            VimScope::CompareEdit { row: 0, col: 1 },
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&buffer.path).unwrap(),
            "id\tname\n2\ttwo\n"
        );
        std::fs::write(&buffer.path, "id\tname\n2\tchanged\n").unwrap();
        let values = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        assert!(
            buffer
                .selection
                .as_ref()
                .unwrap()
                .apply_comparison_cells(&mut app, &values)
                .unwrap()
        );
        assert_eq!(app.table.cell(0, 1), "one");
        assert_eq!(app.table.cell(1, 1), "changed");
        assert!(app.history.has_unsaved_export());
    }

    #[test]
    fn comparison_header_rename_survives_removal_of_the_only_edited_row() {
        let mut app = App::new(table("id\tname\n1\tone\n2\ttwo\n"), None, None);
        let mut buffer = VimBuffer::new(
            &app.table,
            app.view(),
            VimScope::CompareEdit { row: 0, col: 1 },
        )
        .unwrap();
        std::fs::write(&buffer.path, "id\tlabel\n1\tchanged\n2\ttwo\n").unwrap();
        let edited = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        buffer
            .selection
            .as_ref()
            .unwrap()
            .apply_comparison_cells(&mut app, &edited)
            .unwrap();
        app.remove_rows(0, 1);
        execute_ex_command(&mut app, "cut id").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.tsv");
        let cmd = format!("wq {}", path.display());
        let err = execute_ex_command(&mut app, &cmd).unwrap_err();
        assert!(err.contains("hidden columns"), "{err}");
        assert!(!path.exists());
        execute_ex_command(&mut app, "cut id,label").unwrap();
        execute_ex_command(&mut app, &cmd).unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "id\tlabel\n2\ttwo\n");
    }

    #[test]
    fn comparison_edits_preamble_and_projected_headers_together_with_values() {
        let text = "## old\n\nid\tname\tnote\n1\tone\tkeep\n2\ttwo\tkeep too\n";
        let mut app = App::new(table(text), None, None);
        app.apply_filter_expr("$name == two".into()).unwrap();
        execute_ex_command(&mut app, "cut name,id").unwrap();
        let mut buffer = VimBuffer::new(
            &app.table,
            app.view(),
            VimScope::CompareEdit { row: 0, col: 1 },
        )
        .unwrap();
        assert_eq!(
            std::fs::read_to_string(&buffer.path).unwrap(),
            "## old\n\nname\tid\ntwo\t2\n"
        );
        assert_eq!(buffer.insert_position, Some((4, 5)));
        std::fs::write(&buffer.path, "## new\n\nlabel\tid\ntwo\t22\n").unwrap();
        let edited = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        assert!(
            buffer
                .selection
                .as_ref()
                .unwrap()
                .apply_comparison_cells(&mut app, &edited)
                .unwrap()
        );
        assert_eq!(app.table.meta_lines(), ["## new"]);
        assert_eq!(app.table.col_name(1), Some("label"));
        assert_eq!(app.table.cell(1, 0), "22");
        assert_eq!(app.table.cell(0, 2), "keep");
        assert_eq!(app.view().row_indices.as_ref(), [1]);
        assert_eq!(app.view().col_order, [1, 0]);
        app.traverse_history(false);
        assert_eq!(app.table.meta_lines(), ["## old"]);
        assert_eq!(app.table.col_name(1), Some("name"));
        assert_eq!(app.table.cell(1, 0), "2");
        app.traverse_history(true);
        assert_eq!(app.table.meta_lines(), ["## new"]);
        assert_eq!(app.table.cell(1, 0), "22");
    }

    #[test]
    fn comparison_insert_uses_visible_order_but_preserves_hidden_records() {
        let mut app = App::new(table("id\tlabel\n1\tone\n2\ttwo\n3\tthree\n"), None, None);
        app.apply_filter_expr("$id != 2".into()).unwrap();
        execute_ex_command(&mut app, "sort! id:n").unwrap();
        let mut buffer =
            VimBuffer::new(&app.table, app.view(), VimScope::CompareInsert { at: 3 }).unwrap();
        assert_eq!(buffer.insert_position, Some((3, 1)));
        assert_eq!(
            std::fs::read_to_string(&buffer.path).unwrap(),
            "id\tlabel\n3\tthree\n1\tone\n"
        );
        std::fs::write(&buffer.path, "id\tlabel\n3\tTHREE\n4\tfour\n1\tONE\n").unwrap();
        let edited = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        assert!(
            buffer
                .selection
                .as_ref()
                .unwrap()
                .apply_comparison_insert(&mut app, &edited)
                .unwrap()
        );
        assert_eq!(app.view().row_indices.as_ref(), [3, 2, 0]);
        assert_eq!(app.table.cell(0, 1), "ONE");
        assert_eq!(app.table.cell(1, 1), "two");
        assert_eq!(app.table.cell(2, 1), "THREE");
        assert_eq!(app.table.cell(3, 1), "four");
    }

    #[test]
    fn native_comparison_exposes_the_real_header_and_applies_data_only() {
        let original = include_str!("../../examples/synthetic-variants.example.vcf");
        let data = DataTable::from_reader_auto(original.as_bytes(), false, LoadOptions::default())
            .unwrap();
        assert_eq!(data.bio_format(), BioFormat::Vcf);
        let mut app = App::new(data, None, None);
        let scope = VimScope::CompareEdit { row: 0, col: 2 };
        let mut buffer = VimBuffer::new(&app.table, app.view(), scope).unwrap();
        assert_eq!(std::fs::read_to_string(&buffer.path).unwrap(), original);
        assert_eq!(buffer.insert_position, Some((11, 11)));
        std::fs::write(&buffer.path, original.replace("#CHROM", "#RENAMED")).unwrap();
        assert!(
            buffer
                .read_saved(&app.table, ExitStatus::from_raw(0))
                .is_err()
        );
        std::fs::write(&buffer.path, original.replace("demo001", "changed")).unwrap();
        let edited = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        assert!(
            buffer
                .selection
                .as_ref()
                .unwrap()
                .apply_comparison_cells(&mut app, &edited)
                .unwrap()
        );
        assert_eq!(app.table.cell(0, 2), "changed");
        assert_eq!(
            app.table.raw_vcf_header(),
            original.split_once("\ndemo1").map(|(header, _)| header)
        );
        app.traverse_history(false);
        assert_eq!(app.table.cell(0, 2), "demo001");
    }

    #[test]
    fn adding_the_first_metadata_line_does_not_turn_the_header_into_data() {
        let app = App::new(table("id\tname\n1\tone\n"), None, None);
        let mut buffer = VimBuffer::new(&app.table, app.view(), VimScope::View).unwrap();
        std::fs::write(&buffer.path, "## first\nid\tname\n1\tone\n").unwrap();
        let edited = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        assert_eq!(edited.meta_lines(), ["## first"]);
        assert_eq!(edited.col_name(0), Some("id"));
        assert_eq!(edited.num_rows(), 1);
        assert_eq!(edited.cell(0, 1), "one");
    }

    #[test]
    fn appending_metadata_to_a_preamble_keeps_the_header() {
        let app = App::new(table("## report\nid\tname\n1\tone\n"), None, None);
        let mut buffer = VimBuffer::new(&app.table, app.view(), VimScope::All).unwrap();
        std::fs::write(&buffer.path, "## report\n## note\nid\tname\n1\tone\n").unwrap();
        let edited = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        assert_eq!(edited.meta_lines(), ["## report", "## note"]);
        assert_eq!(edited.col_name(0), Some("id"));
        assert_eq!(edited.num_rows(), 1);
    }

    #[test]
    fn comparison_first_insert_follows_multiline_header_and_metadata() {
        let app = App::new(table("## report\nid\t\"first\nname\"\n"), None, None);
        let buffer =
            VimBuffer::new(&app.table, app.view(), VimScope::CompareInsert { at: 0 }).unwrap();
        assert_eq!(buffer.insert_position, Some((4, 1)));
        assert!(
            buffer
                .build_command(None)
                .get_args()
                .any(|arg| arg == "call append(3, '')")
        );
    }

    #[test]
    fn preamble_does_not_disable_strict_editor_import() {
        let app = App::new(table("## report\nid\tname\n1\tone\n"), None, None);
        let mut buffer = VimBuffer::new(&app.table, app.view(), VimScope::View).unwrap();
        std::fs::write(&buffer.path, "## edited\nid\tname\n1\t\"broken\n2\tlost\n").unwrap();
        assert!(
            buffer
                .read_saved(&app.table, ExitStatus::from_raw(0))
                .unwrap_err()
                .contains("Invalid quoted field")
        );
    }

    #[test]
    fn vim_region_rejects_duplicate_physical_columns_but_accepts_one_occurrence() {
        let mut app = App::new(table("id\tvalue\nx\toriginal\n"), None, None);
        execute_ex_command(&mut app, "cut id,value,value").unwrap();
        let result = VimSelection::capture(app.view(), ExportScope::RowRange(0, 0));
        assert!(matches!(result, Err(error) if error.to_string().contains("same source column")));
        let selection = VimSelection::capture(
            app.view(),
            ExportScope::RectBlock {
                r1: 0,
                r2: 0,
                c1: 2,
                c2: 2,
            },
        )
        .unwrap();
        let edit = selection
            .replace_cells(
                &app.table,
                app.view(),
                &DataTable::from_reader(
                    b"changed\n".as_slice(),
                    false,
                    LoadOptions {
                        has_header: false,
                        ..Default::default()
                    },
                )
                .unwrap(),
            )
            .unwrap()
            .unwrap();
        assert_eq!(edit.view.col_order, vec![0, 1, 1]);
        assert_eq!(edit.table.cell(0, 1), "changed");
    }

    #[test]
    fn vim_round_trip_edits_the_full_table_and_preserves_older_view_history() {
        let text = "## report\nname\tcount\nnorth\t1\nsouth\t2\n";
        let mut app = App::new(table(text), None, None);
        app.apply_filter_expr("$name == north".into()).unwrap();
        execute_ex_command(&mut app, "cut name").unwrap();
        let mut buffer = VimBuffer::new(&app.table, app.view(), VimScope::All).unwrap();
        assert_eq!(
            std::fs::read_to_string(&buffer.path).unwrap(),
            "## report\nname\tcount\nnorth\t1\nsouth\t2\n"
        );
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
        assert_eq!(app.view().col_order, [0]);
        let edited = "## report\nregion\tcount\tnote\nnorth\t3\t\"a\tb\"\nsouth\t2\t\"a\nb\"\nwest\t4\tnew\n";
        std::fs::write(&buffer.path, edited).unwrap();
        let replacement = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        app.apply_editor_buffer(replacement);
        assert_eq!(app.table.meta_lines(), ["## report"]);
        assert_eq!(app.table.col_name(0), Some("region"));
        assert_eq!(app.table.cell(1, 2), "a\nb");
        assert_eq!(app.view().col_order, [0, 1, 2]);
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1, 2]);
        assert!(app.history.has_unsaved_export());
        assert!(
            execute_ex_command(&mut app, "cli")
                .unwrap_err()
                .contains("Cannot replay table edits")
        );

        app.traverse_history(false);
        assert_eq!(app.table.col_name(0), Some("name"));
        assert_eq!(app.table.cell(0, 1), "1");
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
        assert_eq!(app.view().col_order, [0]);
        assert_eq!(app.view().filter_rules.len(), 1);
        app.traverse_history(false);
        assert_eq!(app.view().col_order, [0, 1]);
        app.traverse_history(true);
        app.traverse_history(true);
        assert_eq!(app.table.col_name(0), Some("region"));
        assert_eq!(app.table.cell(2, 0), "west");
    }

    #[test]
    fn vim_view_includes_and_applies_metadata_and_header_lines() {
        let text = "# source=old\nid\tname\n1\talpha\n";
        let app = App::new(table(text), None, None);
        let mut buffer = VimBuffer::new(&app.table, app.view(), VimScope::View).unwrap();
        assert_eq!(
            std::fs::read_to_string(&buffer.path).unwrap(),
            "# source=old\nid\tname\n1\talpha\n"
        );
        std::fs::write(
            &buffer.path,
            "# source=new\nidentifier\tlabel\n1\talpha\n2\tbeta\n",
        )
        .unwrap();
        let edited = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        assert_eq!(edited.meta_lines(), ["# source=new"]);
        assert_eq!(edited.col_name(0), Some("identifier"));
        assert_eq!(edited.cell(1, 1), "beta");
    }

    #[test]
    fn unchanged_unsuccessful_and_malformed_edits_are_not_imported() {
        let original = table("name\tvalue\nA\t1\n");
        let view = TableView::initial(&original);
        let mut buffer = VimBuffer::new(&original, &view, VimScope::View).unwrap();
        assert!(
            buffer
                .read_saved(&original, ExitStatus::from_raw(0))
                .unwrap()
                .is_none()
        );
        let mut malformed = VimBuffer::new(&original, &view, VimScope::View).unwrap();
        std::fs::write(&malformed.path, "name\tvalue\nA\t\"unfinished\nB\t2\n").unwrap();
        assert!(
            malformed
                .read_saved(&original, ExitStatus::from_raw(0))
                .unwrap_err()
                .contains("Invalid quoted field")
        );
        let mut canceled = VimBuffer::new(&original, &view, VimScope::View).unwrap();
        std::fs::write(&canceled.path, "name\tvalue\nA\t8\n").unwrap();
        assert!(
            canceled
                .read_saved(&original, ExitStatus::from_raw(1 << 8))
                .unwrap_err()
                .contains("Vim exited")
        );
        assert_eq!(original.cell(0, 1), "1");
    }

    #[test]
    fn role_change_keeps_unwritten_vim_and_paste_records_in_data() {
        use crate::tui::row_roles::RowRole;

        for via_vim in [false, true] {
            let mut app = App::new(table("id\tval\nA\t1\nB\t2\n"), None, None);
            if via_vim {
                let mut buffer = VimBuffer::new(&app.table, app.view(), VimScope::View).unwrap();
                std::fs::write(&buffer.path, "id\tval\nA\t1\nB\tNEW\n").unwrap();
                let edited = buffer.read_saved(&app.table, ExitStatus::from_raw(0)).unwrap().unwrap();
                app.apply_editor_buffer(edited);
            } else {
                app.cursor = (1, 0);
                app.paste_input("B\tNEW\nC\t3");
                assert_eq!(app.table.num_rows(), 3);
            }
            let position = app.history.step_position();
            assert!(app.apply_row_role(2, RowRole::Metadata).is_err());
            assert_eq!(app.history.step_position(), position);
            assert_eq!(app.table.cell(1, 1), "NEW");
            let dir = tempfile::tempdir().unwrap();
            let saved = dir.path().join("data.tsv");
            execute_ex_command(&mut app, &format!("w {}", saved.display())).unwrap();
            app.apply_row_role(2, RowRole::Header).unwrap();
            assert_eq!(app.table.col_name(1), Some("NEW"));
        }
    }

    #[test]
    fn vim_and_substitution_restore_their_own_buffer_edits() {
        let mut app = App::new(table("name\tvalue\nA\t1\nB\t2\n"), None, None);
        execute_ex_command(&mut app, "%s/2/20/").unwrap();
        assert_eq!(app.table.cell(1, 1), "20");
        let backup = tempfile::tempdir().unwrap();
        let path = backup.path().join("saved.tsv");
        execute_ex_command(&mut app, &format!("w {}", path.display())).unwrap();

        let edited = app
            .table
            .replace_editor_buffer("name\tvalue\nC\t3\n".into(), true)
            .unwrap();
        app.apply_editor_buffer(edited);
        assert_eq!(app.history.cells_required_for_save(&app.table).count(), 0);
        execute_ex_command(&mut app, "s/3/30/").unwrap();
        assert_eq!(app.table.cell(0, 1), "30");

        app.traverse_history(false);
        assert_eq!(app.table.cell(0, 1), "3");
        app.traverse_history(false);
        assert_eq!(app.table.cell(1, 1), "20");
        app.traverse_history(false);
        assert_eq!(app.table.cell(1, 1), "2");
        app.traverse_history(true);
        assert_eq!(app.table.cell(1, 1), "20");
        app.traverse_history(true);
        app.traverse_history(true);
        assert_eq!(app.table.cell(0, 1), "30");
    }

    #[test]
    fn csv_editor_records_keep_comma_newline_and_hash_as_data() {
        let opts = LoadOptions {
            delimiter: b',',
            has_header: false,
            ..Default::default()
        };
        let csv = DataTable::from_reader(b"A,1\n".as_slice(), false, opts).unwrap();
        let edited = csv
            .replace_editor_buffer("## item,\"a,b\nc\"\n".into(), false)
            .unwrap();
        assert!(edited.headers().is_none());
        assert!(edited.meta_lines().is_empty());
        assert_eq!(edited.num_rows(), 1);
        assert_eq!(edited.cell(0, 0), "## item");
        assert_eq!(edited.cell(0, 1), "a,b\nc");
        let empty = edited.replace_editor_buffer(String::new(), false).unwrap();
        assert_eq!(empty.num_rows(), 0);
        assert_eq!(empty.num_cols(), 0);
    }

    #[test]
    fn both_ex_names_request_vim_with_an_optional_start_line() {
        let mut app = App::new(table("name\tvalue\nA\t1\n"), None, None);
        assert_eq!(
            execute_ex_command(&mut app, "vi").unwrap(),
            super::super::AppAction::EditInVim {
                scope: VimScope::View,
                line: None
            }
        );
        assert_eq!(
            execute_ex_command(&mut app, "vim +2 --all").unwrap(),
            super::super::AppAction::EditInVim {
                scope: VimScope::All,
                line: NonZeroU32::new(2)
            }
        );
        assert!(execute_ex_command(&mut app, "vim +0").is_err());
        assert_eq!(
            execute_ex_command(&mut app, "1vi").unwrap(),
            super::super::AppAction::EditInVim {
                scope: VimScope::Selection(ExportScope::RowRange(0, 0)),
                line: None,
            }
        );
        assert!(execute_ex_command(&mut app, "1vi --all").is_err());
        assert!(execute_ex_command(&mut app, "vi --view --all").is_err());
    }

    #[test]
    fn f2_opens_vim_from_the_table_without_stealing_modal_input() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new(table("name\tvalue\nA\t1\n"), None, None);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(
            app.handle_key(key(KeyCode::F(2))),
            super::super::AppAction::EditInVim {
                scope: VimScope::View,
                line: None
            }
        );
        app.handle_key(key(KeyCode::Char(':')));
        assert_eq!(
            app.handle_key(key(KeyCode::F(2))),
            super::super::AppAction::Continue
        );
        assert!(matches!(app.mode, Mode::Command(_)));
    }

    #[test]
    fn view_edit_replaces_the_buffer_and_keeps_the_previous_view_for_undo() {
        let mut app = App::new(table("name\tcount\nnorth\t1\nsouth\t2\n"), None, None);
        app.apply_filter_expr("$name == north".into()).unwrap();
        execute_ex_command(&mut app, "cut count").unwrap();
        let before = app.history.step_position().0;
        let mut buffer = VimBuffer::new(&app.table, app.view(), VimScope::View).unwrap();
        assert_eq!(std::fs::read_to_string(&buffer.path).unwrap(), "count\n1\n");
        std::fs::write(&buffer.path, "code\ttotal\nwest\t5\n").unwrap();
        std::fs::write(&buffer.path, "code\ttotal\nwest\t8\neast\t9\n").unwrap();
        let edited = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        app.apply_editor_buffer(edited);
        assert_eq!(app.history.step_position().0, before + 1);
        assert_eq!(app.table.col_name(0), Some("code"));
        assert_eq!(app.table.cell(0, 0), "west");
        assert_eq!(app.table.cell(1, 1), "9");
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1]);
        assert!(app.view().filter_rules.is_empty());
        app.traverse_history(false);
        assert_eq!(app.table.cell(1, 0), "south");
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
        assert_eq!(app.view().col_order, [1]);
    }

    #[test]
    fn a_selection_grows_down_and_right_without_overwriting_neighboring_cells() {
        let mut app = App::new(
            table(
                "name\tcount\tgroup\nnorth\t1\tred\nsouth\t2\tblue\nwest\t3\tgreen\neast\t4\tyellow\n",
            ),
            None,
            None,
        );
        execute_ex_command(&mut app, "cut count,name").unwrap();
        app.apply_filter_expr("$2 != south".into()).unwrap();
        let scope = VimScope::Selection(ExportScope::RectBlock {
            r1: 0,
            r2: 1,
            c1: 0,
            c2: 0,
        });
        let mut buffer = VimBuffer::new(&app.table, app.view(), scope).unwrap();
        assert_eq!(std::fs::read_to_string(&buffer.path).unwrap(), "1\n3\n");
        std::fs::write(&buffer.path, "10\t999\n20\t888\n30\t777\n").unwrap();
        let edited = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        let selection = buffer.selection.as_ref().unwrap();
        let updated = selection
            .replace_cells(&app.table, app.view(), &edited)
            .unwrap()
            .unwrap();
        app.apply_editor_selection(updated);
        assert_eq!(app.table.cell(0, 1), "10");
        assert_eq!(app.table.cell(1, 1), "2");
        assert_eq!(app.table.cell(2, 1), "20");
        assert_eq!(app.table.cell(2, 2), "888");
        assert_eq!(app.table.cell(2, 3), "green");
        assert_eq!(app.table.cell(3, 1), "30");
        assert_eq!(app.table.cell(3, 2), "777");
        assert_eq!(app.table.cell(4, 0), "east");
        assert_eq!(app.table.cell(4, 3), "yellow");
        assert_eq!(app.table.col_name(1), Some("count"));
        assert_eq!(app.table.col_name(3), Some("group"));
        assert_eq!(app.view().col_order, [1, 2, 0]);
        assert!(!app.view().row_indices.contains(&1));
        assert!(app.view().row_indices.contains(&3));
        app.traverse_history(false);
        assert_eq!(app.table.cell(2, 1), "3");
        assert_eq!(app.table.cell(3, 0), "east");
        assert_eq!(app.view().col_order, [1, 0]);

        let smaller = app
            .table
            .replace_editor_buffer("11\n".into(), false)
            .unwrap();
        let patched = selection
            .replace_cells(&app.table, app.view(), &smaller)
            .unwrap()
            .unwrap();
        app.apply_editor_selection(patched);
        assert_eq!(app.table.cell(0, 1), "11");
        assert_eq!(app.table.cell(1, 1), "2");
        assert_eq!(app.table.cell(2, 1), "");
        assert_eq!(app.table.cell(2, 2), "green");
        assert_eq!(app.table.cell(3, 1), "4");
    }

    #[test]
    fn visual_f2_and_ex_range_capture_the_same_selection() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new(table("name\tvalue\nA\t1\nB\t2\n"), None, None);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.handle_key(key(KeyCode::Char('v')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('l')));
        let expected = super::super::AppAction::EditInVim {
            scope: VimScope::Selection(ExportScope::RectBlock {
                r1: 0,
                r2: 1,
                c1: 0,
                c2: 1,
            }),
            line: None,
        };
        assert_eq!(app.handle_key(key(KeyCode::F(2))), expected);
        app.handle_key(key(KeyCode::Char(':')));
        assert_eq!(execute_ex_command(&mut app, "'<,'>vim").unwrap(), expected);
    }

    #[test]
    fn transposed_view_and_empty_editor_output_are_imported_without_inventing_headers() {
        let mut app = App::new(table("name\tcount\nnorth\t1\nsouth\t2\n"), None, None);
        execute_ex_command(&mut app, "transpose").unwrap();
        let mut buffer = VimBuffer::new(&app.table, app.view(), VimScope::View).unwrap();
        assert_eq!(
            std::fs::read_to_string(&buffer.path).unwrap(),
            "name\tnorth\tsouth\ncount\t1\t2\n"
        );
        std::fs::write(&buffer.path, "label\tnorth\tsouth\ncount\t4\t2\n").unwrap();
        let edited = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        assert!(edited.headers().is_none());
        assert_eq!(edited.cell(0, 0), "label");
        assert_eq!(edited.cell(1, 1), "4");

        let empty = app
            .table
            .replace_editor_buffer(String::new(), true)
            .unwrap();
        assert!(empty.headers().is_none());
        assert_eq!(empty.num_rows(), 0);
        assert_eq!(empty.num_cols(), 0);
    }

    #[test]
    fn vim_selection_maps_mixed_fields_and_blocks_read_only_selections() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut app = App::new(table("id\tn\nA\t2\n"), None, None);
        execute_ex_command(&mut app, "addcol twice = $n * 2").unwrap();
        let range = ExportScope::RowRange(0, 0);
        assert_eq!(
            execute_ex_command(&mut app, "1vim").unwrap(),
            super::super::AppAction::EditInVim { scope: VimScope::Mapped(Some(range)), line: None }
        );
        app.handle_key(key(KeyCode::Char('v')));
        assert_eq!(app.handle_key(key(KeyCode::F(2))), super::super::AppAction::Continue);
        assert!(app.status_msg.as_deref().unwrap().contains("original or unpacked"));
        app.handle_key(key(KeyCode::Char('h')));
        let scope = VimScope::Mapped(Some(ExportScope::RectBlock {
            r1: 0, r2: 0, c1: 1, c2: 2,
        }));
        assert_eq!(app.handle_key(key(KeyCode::F(2))), super::super::AppAction::EditInVim { scope, line: None });
        let mut buffer = VimBuffer::new(&app.table, app.view(), scope).unwrap();
        let original = std::fs::read_to_string(&buffer.path).unwrap();
        assert_eq!(original, "_vitab_row\t[2] n\t[3] twice\n0\t2\t4\n");
        for readonly_value in ["8", "4"] {
            std::fs::write(&buffer.path, original.replace("0\t2\t4", &format!("0\t3\t{readonly_value}"))).unwrap();
            let edited = buffer.read_saved(&app.table, ExitStatus::from_raw(0)).unwrap().unwrap();
            let result = buffer.selection.as_ref().unwrap().apply_mapped(&mut app, &edited);
            assert_eq!(result.is_ok(), readonly_value == "4");
            assert_eq!(app.table.cell(0, 1), if result.is_ok() { "3" } else { "2" });
            assert_eq!(app.table.cell(0, 2), "4");
        }
        execute_ex_command(&mut app, "cut twice").unwrap();
        for command in ["1vim", "%vim", "vi"] {
            assert!(execute_ex_command(&mut app, command).is_err(), "{command}");
        }
        assert_eq!(app.handle_key(key(KeyCode::F(2))), super::super::AppAction::Continue);
    }

    #[test]
    fn ordinary_unpacked_selection_keeps_rectangular_editing() {
        let mut app = App::new(table("id\tattrs\nA\tID=1\n"), None, None);
        execute_ex_command(&mut app, "unpack +attrs:ID").unwrap();
        let row = ExportScope::RowRange(0, 0);
        assert_eq!(selection_scope(&app, row), Ok(VimScope::Selection(row)));
        let rect = ExportScope::RectBlock { r1: 0, r2: 0, c1: 2, c2: 2 };
        assert_eq!(selection_scope(&app, rect), Ok(VimScope::Selection(rect)));
    }

    #[test]
    fn row_selection_vim_rejects_shrink_and_maps_when_columns_are_hidden() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);

        // 1. All columns visible: deleting a row in V+F2 is rejected instead of blanking the tail.
        let mut app = App::new(table("id\tname\n1\tAlice\n2\tBob\n3\tCharlie\n"), None, None);
        app.handle_key(key(KeyCode::Char('V')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('j')));
        let scope = match app.handle_key(key(KeyCode::F(2))) {
            super::super::AppAction::EditInVim { scope, .. } => scope,
            other => panic!("expected EditInVim, got {other:?}"),
        };
        let mut buf = VimBuffer::new(&app.table, app.view(), scope).unwrap();
        std::fs::write(&buf.path, "2\tBob\n3\tCharlie\n").unwrap();
        let edited = buf
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        let sel = buf.selection.as_ref().unwrap();
        assert!(sel.replace_cells(&app.table, app.view(), &edited).is_err());
        assert_eq!(app.table.cell(2, 1), "Charlie");

        // 2. Hidden column present: V+F2 routes to VimScope::Mapped(Some(RowRange)) and rejects reorder.
        let mut app = App::new(table("id\tname\n1\tAlice\n2\tBob\n3\tCharlie\n"), None, None);
        execute_ex_command(&mut app, "cut name").unwrap();
        app.handle_key(key(KeyCode::Char('V')));
        app.handle_key(key(KeyCode::Char('j')));
        let scope = match app.handle_key(key(KeyCode::F(2))) {
            super::super::AppAction::EditInVim { scope, .. } => scope,
            other => panic!("expected EditInVim, got {other:?}"),
        };
        assert_eq!(scope, VimScope::Mapped(Some(ExportScope::RowRange(0, 1))));
        let mut buf = VimBuffer::new(&app.table, app.view(), scope).unwrap();
        let exported = std::fs::read_to_string(&buf.path).unwrap();
        assert_eq!(exported, "_vitab_row\t[2] name\n0\tAlice\n1\tBob\n");
        std::fs::write(&buf.path, "_vitab_row\t[2] name\n1\tBob\n0\tAlice\n").unwrap();
        let edited = buf
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        assert!(buf.selection.as_ref().unwrap().apply_mapped(&mut app, &edited).is_err());
        assert_eq!(app.table.cell(0, 1), "Alice");
    }

    #[test]
    fn non_monotonic_view_anchors_insert_before_and_after_exact_rows() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut app = App::new(
            table("id\tinfo\n3\tk=a\n1\tk=b\n2\tk=c\n"),
            None,
            None,
        );
        execute_ex_command(&mut app, "sort id:n").unwrap();
        execute_ex_command(&mut app, "unpack +info:k").unwrap();
        // Frozen non-monotonic base_row_indices: [1 (id=1), 2 (id=2), 0 (id=3)]
        assert_eq!(app.view().row_indices.as_ref(), &[1, 2, 0]);

        // O on visible row 0 (phys=1) inserts before id=1 (index 0, NOT bottom).
        app.cursor = (0, 0);
        app.handle_key(key(KeyCode::Char('O')));
        app.paste_input("TOP");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.visible_cell(0, 0), "TOP");
        assert_eq!(app.visible_cell(1, 0), "1");

        // O on visible row 3 (phys=0 originally, now shifted to phys=0? Check id=3 at last row)
        // Undo and test O directly on visible row 2 (phys=0, id=3): must insert before id=3, NOT index 0!
        app.handle_key(key(KeyCode::Char('u')));
        assert_eq!(app.view().row_indices.as_ref(), &[1, 2, 0]);
        app.cursor = (2, 0);
        app.handle_key(key(KeyCode::Char('O')));
        app.paste_input("BEFORE3");
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.visible_cell(0, 0), "1");
        assert_eq!(app.visible_cell(1, 0), "2");
        assert_eq!(app.visible_cell(2, 0), "BEFORE3");
        assert_eq!(app.visible_cell(3, 0), "3");
    }

    #[test]
    fn ddp_on_edited_row_allows_clean_wq_and_counted_paste_respects_limit() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        let mut app = App::new(table("id\tval\nA\t1\nB\t2\nC\t3\n"), None, None);
        app.cursor = (0, 1);
        app.handle_key(key(KeyCode::Char('c')));
        app.handle_key(key(KeyCode::Char('w')));
        app.paste_input("99");
        app.handle_key(key(KeyCode::Enter));
        app.cursor = (0, 0);
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('d')));
        app.handle_key(key(KeyCode::Char('p')));
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("moved.tsv");
        execute_ex_command(&mut app, &format!("wq {}", out.display())).unwrap();
        let written = std::fs::read_to_string(&out).unwrap();
        assert_eq!(written, "id\tval\nB\t2\nA\t99\nC\t3\n");

        // Counted paste ceiling prevents OOM expansion.
        let mut small = App::new(table("a\n1\n"), None, None);
        for ch in "yy100000000p".chars() {
            small.handle_key(key(KeyCode::Char(ch)));
        }
        assert_eq!(small.table.num_rows(), 1);
        assert!(
            small
                .status_msg
                .as_deref()
                .is_some_and(|m| m.contains("Too many pasted rows") || m.contains("size limit"))
        );
    }
}
