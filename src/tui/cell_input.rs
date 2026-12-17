//! Direct cell edits and table clipboard actions.
use std::collections::{HashMap, HashSet};

#[cfg(test)]
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use super::{App, Mode, TableFocus};
use crate::table::{BioFormat, ColumnIdentity, record_fields, strict_data_record};

#[derive(Debug)]
pub(super) struct GridYank {
    pub rows: Vec<Vec<String>>,
    names: Vec<Option<String>>,
    original: Option<OriginalRows>,
}

// Only the visible rows above are ever sent to a system clipboard or another pane.
#[derive(Debug)]
struct OriginalRows {
    owner: std::sync::Weak<()>,
    data_start: usize,
    base_width: usize,
    width: usize,
    extras: Vec<ColumnIdentity>,
    columns: Vec<usize>,
    hidden: Vec<Vec<String>>,
}

impl OriginalRows {
    fn matches_table(&self, app: &App) -> bool {
        self.owner.ptr_eq(&std::sync::Arc::downgrade(&app.row_copy_owner))
            && self.data_start == app.table.row_layout().data_start
            && self.base_width == app.table.base_num_cols()
            && self.width == app.table.num_cols()
            && self.extras.iter().enumerate().all(|(i, identity)| {
                identity.matches_physical(&app.table, self.base_width + i)
            })
    }
}

impl GridYank {
    pub(super) fn block(rows: Vec<Vec<String>>) -> Self {
        Self { rows, names: Vec::new(), original: None }
    }

    pub(super) fn hidden_count(&self) -> usize {
        self.original.as_ref().map_or(0, |original| {
            original.columns.len() - self.names.len()
        })
    }
}

enum PasteTarget {
    Data { row: usize, col: usize },
    FirstRows { col: usize },
}

enum PasteOutcome {
    Edited {
        cells: usize,
        outside: usize,
    },
    Expanded {
        columns: usize,
        rows: usize,
        outside: usize,
    },
}

impl App {
    pub(super) fn editable_column(&self, col: usize) -> Result<(), String> {
        if self.table.bio_format() == BioFormat::Sam {
            return Err(
                "SAM records are read-only here. Export a TSV view to edit the values.".into(),
            );
        }
        if col >= self.table.base_num_cols()
            && self.table.unpack_origin(col).is_none()
            && self.table.extra_col_kind(col) != Some(crate::table::ExtraColumnKind::User)
        {
            return Err("Choose an original or unpacked column to edit".into());
        }
        let mut derived = self.table.base_num_cols()..self.table.num_cols();
        if self.table.bio_format() == BioFormat::Bed
            && matches!(col, 1 | 2)
            && derived
                .any(|i| self.table.extra_col_kind(i) == Some(crate::table::ExtraColumnKind::BedLength))
        {
            return Err("Undo :bed length before editing BED coordinates".into());
        }
        Ok(())
    }

    pub(super) fn edit_anchor(&self) -> Result<(usize, usize), String> {
        if self.view().transposed {
            return Err("Return to the original orientation with :transpose before editing".into());
        }
        let (rows, cols) = self.visible_dims();
        if rows == 0 {
            let view = self.view();
            return Err(if self.table.num_rows() == 0 {
                if super::editor::supports_grid_growth(&self.table) {
                    "This table has no data rows · o:add the first row"
                } else {
                    "This table has no data rows · open a table with data"
                }
            } else if view.base_row_indices.is_empty() && view.has_manual_row_hides {
                "All rows are hidden · u:undo the removal"
            } else if view.filter_rules.iter().any(|rule| rule.enabled) {
                "Filters leave no visible rows · :clear to show data"
            } else {
                "No visible rows in this view · q:back to the previous view"
            }
            .into());
        }
        match self.table_focus {
            TableFocus::Header => {
                return Err("Column header selected · ↓ to row 1, then i or paste".into());
            }
            TableFocus::MetaBanner => {
                return Err("File metadata selected · Esc to row 1, then i or paste".into());
            }
            TableFocus::Data => {}
        }
        let (r, c) = self.cursor;
        if r >= rows || c >= cols {
            return Err("Choose a visible data cell with the arrow keys".into());
        }
        Ok((r, c))
    }

    pub(super) fn can_edit_current_cell(&self) -> bool {
        self.edit_anchor().is_ok()
            && self
                .current_phys_col()
                .is_some_and(|col| self.editable_column(col).is_ok())
    }

    pub(super) fn can_paste_first_rows(&self) -> bool {
        self.table.num_rows() == 0
            && self.table.headers().is_some()
            && !self.view().transposed
            && self.table_focus != TableFocus::MetaBanner
            && self.view().col_order.get(self.cursor.1).is_some()
            && super::editor::supports_grid_growth(&self.table)
    }

    fn paste_target(&self) -> Result<PasteTarget, String> {
        if self.can_paste_first_rows() {
            return Ok(PasteTarget::FirstRows { col: self.cursor.1 });
        }
        let (row, col) = self.edit_anchor()?;
        Ok(PasteTarget::Data { row, col })
    }

    pub(super) fn row_insert_anchor(
        &self,
        above: bool,
    ) -> Result<(usize, super::editor::ViewRowAnchor, usize), String> {
        if !super::editor::supports_grid_growth(&self.table) {
            if self.table.bio_format() == BioFormat::Vcf {
                return Err("VCF · :saveas view.tsv then o to add a row in the copy".into());
            }
            return Err(
                "Add rows in TSV, CSV or Excel sheets · :w view.tsv then reopen the copy"
                    .into(),
            );
        }
        if self.view().transposed {
            return Err(
                "Return to the original orientation with :transpose before adding rows".into(),
            );
        }
        if self.table_focus == TableFocus::MetaBanner {
            return Err(
                "File metadata selected · ↓ to the column header or Esc to data, then o".into(),
            );
        }
        let col = self
            .current_phys_col()
            .ok_or("There are no visible columns for the new row")?;
        self.editable_column(col)?;
        let (at, anchor) = if self.table_focus == TableFocus::Header || self.table.num_rows() == 0 {
            (0, super::editor::ViewRowAnchor::Start)
        } else {
            let (row, _) = self.edit_anchor()?;
            let phys = self.view().row_indices[row];
            if above {
                (phys as usize, super::editor::ViewRowAnchor::Before(phys))
            } else {
                (phys as usize + 1, super::editor::ViewRowAnchor::After(phys))
            }
        };
        Ok((at, anchor, col))
    }

    pub(super) fn can_insert_row(&self) -> bool {
        self.row_insert_anchor(false).is_ok()
            || (self.editable_vcf_export().is_some()
                && matches!(self.history.saved_edit_delimiter(), Some(b',' | b'\t')))
    }

    pub(super) fn capture_grid(
        &self,
        (r1, r2, c1, c2): (usize, usize, usize, usize),
        whole_rows: bool,
    ) -> GridYank {
        let view = self.view();
        if view.transposed || !whole_rows {
            let rows = (r1..=r2)
                .map(|r| (c1..=c2).map(|c| self.visible_cell(r, c).into_owned()).collect())
                .collect();
            return GridYank::block(rows);
        }
        let mut columns = view.col_order.clone();
        let visible: HashSet<_> = columns.iter().copied().collect();
        columns.extend((0..self.table.num_cols()).filter(|col| !visible.contains(col)));
        let hidden_indices = &columns[view.col_order.len()..];
        let mut rows = Vec::with_capacity(r2 - r1 + 1);
        let mut hidden = Vec::new();
        let mut fields = Vec::new();
        for &row in &view.row_indices[r1..=r2] {
            self.table.row_cells_into(row as usize, &mut fields);
            rows.push(view.col_order.iter().map(|&c| fields[c].to_string()).collect());
            if !hidden_indices.is_empty() {
                hidden.push(hidden_indices.iter().map(|&c| fields[c].to_string()).collect());
            }
        }
        GridYank {
            rows,
            names: self.yank_column_names(),
            original: Some(OriginalRows {
                owner: std::sync::Arc::downgrade(&self.row_copy_owner),
                data_start: self.table.row_layout().data_start,
                base_width: self.table.base_num_cols(),
                width: self.table.num_cols(),
                extras: (self.table.base_num_cols()..self.table.num_cols())
                    .map(|col| ColumnIdentity::capture(&self.table, col))
                    .collect(),
                columns,
                hidden,
            }),
        }
    }

    pub(super) fn copy_grid_yank(&self, clip: GridYank) {
        *self.grid_yank.lock().unwrap_or_else(|e| e.into_inner()) = Some(clip);
    }

    /// A text-only copy supersedes the shared table register. Even when
    /// the terminal cannot confirm delivery, p must not paste an older row.
    pub(super) fn copy_text_only(&mut self, text: String) -> super::clipboard::ClipboardResult {
        let result = super::clipboard::copy_to_clipboard(&text);
        self.clear_grid_yank();
        self.last_yanked = Some(text);
        result
    }

    pub(super) fn clear_grid_yank(&self) {
        *self.grid_yank.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    pub(super) fn put_grid_yank(&mut self, before: bool) {
        let copies = self.take_count().unwrap_or(1);
        self.clear_prefixes();
        let mut target = match self.paste_target() {
            Ok(anchor) => anchor,
            Err(err) => {
                self.status_msg = Some(err);
                return;
            }
        };
        let shared = self.grid_yank.clone();
        let clip = shared.lock().unwrap_or_else(|e| e.into_inner());
        let Some(clip) = clip.as_ref() else {
            self.status_msg =
                Some("No grid data to paste · yw cell · yy row · YY column".into());
            return;
        };
        if let Some((r1, r2, c1, c2)) = self.visual_block_bounds() {
            if clip.original.is_some() || copies != 1 || clip.rows.len() != r2 - r1 + 1
                || clip.rows.iter().any(|row| row.len() != c2 - c1 + 1)
            {
                self.status_msg = Some("Select a rectangle matching the copied cells".into());
                return;
            }
            target = PasteTarget::Data { row: r1, col: c1 };
        } else if matches!(self.mode, Mode::VisualLine { .. }) {
            let Some((first, last)) = self.visual_row_range() else {
                self.status_msg = Some("Select data rows to replace".into());
                return;
            };
            if clip.original.is_none() || last - first + 1 != clip.rows.len() || copies != 1 {
                self.status_msg = Some("Select as many rows as copied with yy".into());
                return;
            }
            target = PasteTarget::Data { row: first, col: 0 };
        } else if let Some(original) = &clip.original {
            let (at, anchor) = match target {
                PasteTarget::FirstRows { .. } => (0, super::editor::ViewRowAnchor::Start),
                PasteTarget::Data { row, .. } => {
                    let phys = self.view().row_indices[row];
                    if before {
                        (phys as usize, super::editor::ViewRowAnchor::Before(phys))
                    } else {
                        (phys as usize + 1, super::editor::ViewRowAnchor::After(phys))
                    }
                }
            };
            self.status_msg = Some(
                self.insert_yanked_rows(at, anchor, clip, original, copies)
                    .unwrap_or_else(|error| error),
            );
            return;
        } else if copies != 1 || before {
            self.status_msg = Some("Use p for cells · counts and P insert whole rows".into());
            return;
        }
        self.put_grid(target, clip);
    }

    fn insert_yanked_rows(
        &mut self,
        at: usize,
        anchor: super::editor::ViewRowAnchor,
        clip: &GridYank,
        original: &OriginalRows,
        copies: usize,
    ) -> Result<String, String> {
        const MAX_PASTE_ROWS: usize = 200_000;
        const MAX_PASTE_BYTES: usize = 64 * 1024 * 1024;
        if !super::editor::supports_grid_growth(&self.table) {
            return Err("Insert rows in TSV, CSV or Excel sheets · V then p to replace".into());
        }
        let total = copies
            .checked_mul(clip.rows.len())
            .filter(|&n| n <= MAX_PASTE_ROWS)
            .ok_or("Too many pasted rows")?;
        if total > u32::MAX as usize - self.table.num_rows() {
            return Err("Too many pasted rows".into());
        }
        let same_table = original.matches_table(self);
        let (targets, positional) = if same_table {
            (original.columns.iter().copied().map(Some).collect(), false)
        } else {
            self.paste_columns(clip, 0, clip.names.len())
        };
        let mut seen = HashSet::new();
        let mut columns = Vec::new();
        let mut indices = Vec::new();
        let mut extra = Vec::new();
        let mut names = Vec::new();
        for (index, target) in targets.into_iter().enumerate() {
            if let Some(col) = target {
                if !seen.insert(col) {
                    return Err("Paste range repeats a source column".into());
                }
                if !same_table {
                    self.editable_column(col)?;
                }
                columns.push(col);
                indices.push(index);
            } else {
                extra.push(index);
                names.push(clip.names[index].clone());
            }
        }
        indices.extend(extra);
        // Bound row/byte expansion before cloning register values, independent of VITAB_MAX_BYTES=unlimited.
        let per_copy_bytes = clip.rows.len().saturating_mul(128).saturating_add(
            clip.rows
                .iter()
                .chain(&original.hidden)
                .flatten()
                .map(|v| std::mem::size_of::<String>() + v.len())
                .sum::<usize>(),
        );
        let byte_limit = MAX_PASTE_BYTES.min(crate::compress::max_decompress_bytes());
        if per_copy_bytes
            .checked_mul(copies)
            .is_none_or(|b| b > byte_limit)
        {
            return Err("Repeated paste exceeds size limit".into());
        }
        let values = (0..total).map(|n| {
            let r = n % clip.rows.len();
            let row = &clip.rows[r];
            indices.iter().map(|&index| {
                if index < row.len() {
                    row[index].clone()
                } else {
                    original.hidden[r][index - row.len()].clone()
                }
            }).collect()
        }).collect();
        let visible = self.insert_grid_rows_with_columns_at(
            at,
            anchor,
            columns,
            values,
            &names,
            "Paste rows",
        )?;
        let mut status = format!("Pasted {total} new rows");
        if !names.is_empty() {
            status.push_str(&format!(" · retained {} extra columns", names.len()));
        }
        if positional {
            status.push_str(" · used column order because no names matched");
        }
        if visible < total {
            status.push_str(&format!(" · {} outside current filters", total - visible));
        }
        Ok(format!("{status} · u undo"))
    }

    pub(super) fn put_terminal_grid(&mut self, text: &str) {
        self.clear_prefixes();
        if !text.is_empty() {
            self.last_table_edit = None;
        }
        let target = match self.paste_target() {
            Ok(anchor) => anchor,
            Err(err) => {
                self.status_msg = Some(err);
                return;
            }
        };
        match parse_terminal_grid(text) {
            Ok(clip) => self.put_grid(target, &clip),
            Err(err) => self.status_msg = Some(err.into()),
        }
    }

    fn put_grid(&mut self, target: PasteTarget, clip: &GridYank) {
        let result = (|| {
            let (anchor_col, start_row) = match target {
                PasteTarget::Data { row, col } => (col, Some(row)),
                PasteTarget::FirstRows { col } => (col, None),
            };
            let col = if clip.original.is_some() { 0 } else { anchor_col };
            let (vis_rows, _) = self.visible_dims();
            let width = clip.rows.iter().map(Vec::len).max().unwrap_or(0);
            if width == 0 {
                return Err("Clipboard is empty".into());
            }
            let available = start_row.map_or(0, |row| vis_rows - row);
            let added_rows = clip.rows.len().saturating_sub(available);
            if added_rows > 0 && !super::editor::supports_grid_growth(&self.table) {
                return Err(format!(
                    "Paste needs {added_rows} more rows · :w view.tsv and reopen to add rows"
                ));
            }
            // Vp overwrites only fields visible both when yanked and now. A
            // hidden field is neither an insertion request nor a paste target.
            let same_table = clip.original.as_ref().filter(|rows| rows.matches_table(self));
            let (columns, positional_fallback) = if let Some(original) = same_table {
                let visible: HashSet<_> = self.view().col_order.iter().copied().collect();
                if visible.len() != self.view().col_order.len() {
                    return Err("Paste range repeats a source column".into());
                }
                let columns = original.columns[..width].iter()
                    .map(|&col| visible.contains(&col).then_some(col))
                    .collect::<Vec<_>>();
                if columns.iter().all(Option::is_none) {
                    return Err("Restore the copied columns before replacing rows".into());
                }
                (columns, false)
            } else {
                self.paste_columns(clip, col, width)
            };
            let mut seen = HashSet::new();
            for &physical in columns.iter().flatten() {
                if !seen.insert(physical) {
                    return Err("Paste range repeats a source column. Choose a range with distinct columns.".into());
                }
                self.editable_column(physical)?;
            }
            let extra: Vec<_> = columns
                .iter()
                .enumerate()
                .filter_map(|(index, target)| (same_table.is_none() && target.is_none()).then_some(index))
                .collect();
            if !extra.is_empty() || added_rows > 0 {
                let mapped: Vec<_> = columns
                    .iter()
                    .enumerate()
                    .filter_map(|(index, target)| target.map(|col| (index, col)))
                    .collect();
                let names: Vec<_> = extra
                    .iter()
                    .map(|&index| clip.names.get(index).cloned().flatten())
                    .collect();
                let values = clip
                    .rows
                    .iter()
                    .enumerate()
                    .map(|(offset, values)| {
                        let existing = start_row
                            .and_then(|row| self.view().row_indices.get(row + offset))
                            .map(|&row| row as usize);
                        mapped
                            .iter()
                            .map(|&(index, col)| {
                                values
                                    .get(index)
                                    .cloned()
                                    .or_else(|| {
                                        existing.map(|row| self.table.cell(row, col).into_owned())
                                    })
                                    .unwrap_or_default()
                            })
                            .chain(
                                extra
                                    .iter()
                                    .map(|&index| values.get(index).cloned().unwrap_or_default()),
                            )
                            .collect()
                    })
                    .collect();
                let outside = self.paste_expanding_grid(
                    start_row,
                    mapped.into_iter().map(|(_, col)| col).collect(),
                    values,
                    &names,
                )?;
                return Ok((
                    PasteOutcome::Expanded {
                        columns: extra.len(),
                        rows: added_rows,
                        outside,
                    },
                    positional_fallback,
                ));
            }
            let row =
                start_row.expect("a nonempty paste into a header-only table always adds rows");
            let mut changes = Vec::new();
            for (offset, values) in clip.rows.iter().enumerate() {
                let source = self.view().row_indices[row + offset] as usize;
                for (target, value) in columns.iter().zip(values) {
                    let Some(physical) = *target else {
                        continue;
                    };
                    if self.table.cell(source, physical) != value.as_str() {
                        changes.push((source, physical, value.clone()));
                    }
                }
            }
            let count = changes.len();
            let outside = if count == 0 {
                0
            } else {
                self.commit_cell_changes(changes, self.cursor, "Paste cells".into())?
            };
            Ok((
                PasteOutcome::Edited {
                    cells: count,
                    outside,
                },
                positional_fallback,
            ))
        })();
        match result {
            Ok((outcome, positional_fallback)) => {
                self.mode = Mode::Normal;
                self.last_table_edit = None;
                match outcome {
                    PasteOutcome::Edited { cells: 0, .. } => {
                        self.status_msg = Some("Paste made no changes".into())
                    }
                    PasteOutcome::Edited { cells, outside } => {
                        self.report_grid_edit("Pasted", cells, outside)
                    }
                    PasteOutcome::Expanded {
                        columns,
                        rows,
                        outside,
                    } => {
                        let column_unit = if columns == 1 { "column" } else { "columns" };
                        let row_unit = if rows == 1 { "row" } else { "rows" };
                        let mut msg = if columns == 0 {
                            format!("Pasted {rows} new {row_unit}")
                        } else {
                            let added = if rows == 0 {
                                String::new()
                            } else {
                                format!(" and {rows} new {row_unit}")
                            };
                            format!(
                                "Pasted · retained {columns} extra {column_unit}{added} · C choose columns"
                            )
                        };
                        if outside > 0 {
                            msg.push_str(&format!(" · {outside} outside current filters"));
                        }
                        self.status_msg = Some(format!("{msg} · u undo"));
                    }
                }
                if positional_fallback && let Some(message) = &mut self.status_msg {
                    message.push_str(" · used column order because no names matched");
                }
            }
            Err(err) => self.status_msg = Some(err),
        }
    }

    fn paste_columns(
        &self,
        clip: &GridYank,
        start: usize,
        width: usize,
    ) -> (Vec<Option<usize>>, bool) {
        let visible = &self.view().col_order[start..];
        let positional = || {
            (0..width)
                .map(|index| visible.get(index).copied())
                .collect()
        };
        let target_names: Vec<_> = visible.iter().map(|&col| self.paste_column_name(col)).collect();
        if clip.original.is_some()
            && clip.names.iter().any(Option::is_some)
            && target_names.iter().any(Option::is_some)
        {
            let mut source_counts = HashMap::new();
            for name in clip.names.iter().flatten() {
                *source_counts.entry(name.as_str()).or_insert(0) += 1;
            }
            let mut destinations = HashMap::new();
            for (name, &col) in target_names.into_iter().zip(visible) {
                if let Some(name) = name {
                    destinations
                        .entry(name)
                        .and_modify(|target| *target = None)
                        .or_insert(Some(col));
                }
            }
            let mut columns = vec![None; width];
            for (index, name) in clip.names.iter().take(width).enumerate() {
                if let Some(name) = name.as_deref()
                    && source_counts.get(name) == Some(&1)
                {
                    columns[index] = destinations.get(name).copied().flatten();
                }
            }
            if columns.iter().any(Option::is_some) {
                return (columns, false);
            }
            return (positional(), true);
        }
        (positional(), clip.original.is_some())
    }

    fn paste_column_name(&self, col: usize) -> Option<&str> {
        if col >= self.table.base_num_cols() {
            self.table.col_name(col)
        } else {
            self.table.declared_base_column_name(col)
        }
        .filter(|name| !name.is_empty())
    }

    fn yank_column_names(&self) -> Vec<Option<String>> {
        self.view()
            .col_order
            .iter()
            .map(|&col| self.paste_column_name(col).map(str::to_owned))
            .collect()
    }

    pub(super) fn report_grid_edit(&mut self, action: &str, count: usize, outside: usize) {
        let cells = if count == 1 { "cell" } else { "cells" };
        let hidden = if outside > 0 {
            format!(" · {outside} edited rows outside current filters")
        } else {
            String::new()
        };
        self.status_msg = Some(format!("{action} {count} {cells} · u undo{hidden}"));
    }

    /// Commit physical cell coordinates as one history entry and recompute the current view.
    pub(super) fn commit_cell_changes(
        &mut self,
        changes: Vec<(usize, usize, String)>,
        undo_cursor: (usize, usize),
        label: String,
    ) -> Result<usize, String> {
        let header_offset = usize::from(self.table.headers().is_some());
        let focused = if self.view().transposed {
            self.cursor
                .1
                .checked_sub(header_offset)
                .and_then(|i| self.view().row_indices.get(i).copied())
        } else {
            self.view().row_indices.get(self.cursor.0).copied()
        };
        let mut edited_rows = HashSet::new();
        if self.view().filter_rules.iter().any(|rule| rule.enabled) {
            edited_rows.extend(changes.iter().map(|(row, _, _)| *row as u32));
        }
        let mut next_view = self.view().clone();
        let before = self.table.snapshot_cell_edits();
        let after = self.table.with_cell_edits(changes);
        self.table.restore_cell_edits(after);
        if let Err(err) = next_view.recompute(&self.table) {
            self.table.restore_cell_edits(before);
            return Err(err.to_string());
        }
        for row in next_view.row_indices.iter() {
            if edited_rows.is_empty() {
                break;
            }
            edited_rows.remove(row);
        }
        self.history.set_current_cursor(undo_cursor);
        if let Some(new_row) =
            focused.and_then(|row| next_view.row_indices.iter().position(|&r| r == row))
        {
            if next_view.transposed {
                self.cursor.1 = new_row + header_offset;
            } else {
                self.cursor.0 = new_row;
            }
        }
        let visual = self
            .last_visual_export_scope()
            .filter(|_| self.same_visible_mapping(&next_view));
        self.history
            .push_cell_edits(next_view, self.cursor, &self.table, label);
        // A previous action such as dd must not survive an unrelated write.
        // Callers with explicit repeat semantics register the new action after commit.
        self.last_table_edit = None;
        self.advance_edit_epoch(visual);
        self.table_focus = TableFocus::Data;
        self.clamp_cursor_and_scroll();
        self.history.set_current_cursor(self.cursor);
        Ok(edited_rows.len())
    }
}

pub(super) fn check_pasted_text(text: &str) -> Result<(), &'static str> {
    if text
        .chars()
        .any(|ch| !matches!(ch, '\r' | '\n' | '\t') && crate::is_unsafe_terminal_char(ch))
    {
        return Err("Clipboard contains unsupported control characters");
    }
    Ok(())
}

/// Use the file writer's field boundaries for row and block transport.
/// An ordinary single-cell yank deliberately bypasses this and copies raw text.
pub(super) fn clipboard_grid_tsv(headers: Option<&[String]>, rows: &[Vec<String>]) -> String {
    let mut bytes = Vec::new();
    for row in headers.into_iter().chain(rows.iter().map(Vec::as_slice)) {
        crate::writer::write_delimited_row(
            &mut bytes,
            row.iter()
                .map(|value| std::borrow::Cow::Borrowed(value.as_str())),
            b'\t',
            false,
            row.len() == 1,
        )
        .expect("writing to memory cannot fail");
    }
    // A quoted singleton needs an explicit record terminator to distinguish
    // it from plain text containing literal quotes on a terminal paste.
    if !(headers.is_none() && rows.len() == 1 && rows[0].len() == 1 && bytes.starts_with(b"\"")) {
        bytes.pop();
    }
    String::from_utf8(bytes).expect("UTF-8 cells and ASCII separators")
}

fn parse_terminal_grid(mut text: &str) -> Result<GridYank, &'static str> {
    if text.is_empty() {
        return Err("Clipboard is empty");
    }
    check_pasted_text(text)?;
    if !text.contains(['\n', '\t', '\r']) {
        return Ok(GridYank::block(vec![vec![text.to_owned()]]));
    }
    let mut rows: Vec<Vec<String>> = Vec::new();
    while !text.is_empty() {
        let (end, consumed, _) = strict_data_record(text.as_bytes(), b'\t')
            .ok_or("Invalid quoted TSV field · check quotes or paste inside a cell with i")?;
        let values = record_fields(&text[..end], b'\t', Some(b'"'))
            .map(|field| field.into_owned())
            .collect::<Vec<_>>();
        rows.push(values);
        text = &text[consumed..];
    }
    Ok(GridYank::block(rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{DataTable, LoadOptions};

    fn app(input: &str) -> App {
        App::new(
            DataTable::from_reader(input.as_bytes(), false, LoadOptions::default()).unwrap(),
            None,
            None,
        )
    }

    fn key(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    #[cfg(feature = "excel")]
    #[test]
    fn excel_rows_insert_paste_and_roundtrip_without_touching_the_workbook() {
        use crate::tui::ex::execute_ex_command as ex;
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("original.xlsx");
        let mut book = rust_xlsxwriter::Workbook::new();
        let sheet = book.add_worksheet();
        sheet.set_name("Data").unwrap();
        sheet.write_row(0, 0, ["id", "note"]).unwrap();
        sheet.write_row(1, 0, ["001", "first"]).unwrap();
        sheet.write_row(2, 0, ["002", "second"]).unwrap();
        book.add_worksheet().write_row(0, 0, ["id", "note"]).unwrap();
        book.save(&source).unwrap();
        let original = std::fs::read(&source).unwrap();
        let (table, meta) = crate::excel::load_excel_sheet(&source, None, true).unwrap();
        let mut app = App::new(table, Some(source.clone()), None);
        app.excel_meta = Some(meta);

        key(&mut app, KeyCode::Char('o'));
        assert!(matches!(&app.mode, Mode::CellEdit(d) if d.inserting()), "{:?}", app.status_msg);
        app.paste_input("003");
        key(&mut app, KeyCode::Tab);
        app.paste_input("中文\t\"quoted\"\nline");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.table.row_cells(1), ["003", "中文\t\"quoted\"\nline"]);
        assert_eq!(app.table.row_cells(2), ["002", "second"]);
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.num_rows(), 2);
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(app.table.cell(1, 0), "003");
        assert!(ex(&mut app, "sheet 2").is_err());
        assert!(ex(&mut app, "w!").is_err());
        let copy = dir.path().join("copy.xlsx");
        ex(&mut app, &format!("w! {}", copy.display())).unwrap();
        let (saved, _) = crate::excel::load_excel_sheet(&copy, None, true).unwrap();
        assert_eq!(saved.num_rows(), 3);
        for row in 0..3 {
            assert_eq!(saved.row_cells(row), app.table.row_cells(row));
        }

        key(&mut app, KeyCode::Char('u'));
        for ch in "yyp".chars() {
            key(&mut app, KeyCode::Char(ch));
        }
        assert_eq!(app.table.num_rows(), 3, "{:?}", app.status_msg);
        assert_eq!(app.table.row_cells(1), ["001", "first"]);
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.num_rows(), 2);
        // An insert starts in the current column, including after undo.
        key(&mut app, KeyCode::Char('0'));
        key(&mut app, KeyCode::Char('O'));
        app.paste_input("000");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.table.cell(0, 0), "000");
        key(&mut app, KeyCode::Char('u'));
        app.cursor = (1, 0);
        app.paste_input("B\tbeta\nC\tgamma");
        assert_eq!(app.table.row_cells(2), ["C", "gamma"]);
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.row_cells(1), ["002", "second"]);
        ex(&mut app, "sheet 2").unwrap();
        assert!(app.can_paste_first_rows());
        app.paste_input("X\tone\nY\ttwo");
        assert_eq!(app.table.row_cells(1), ["Y", "two"]);
        assert_eq!(std::fs::read(source).unwrap(), original);
    }

    #[test]
    fn unpack_snapshot_history_retains_origin_and_value_across_insert_and_cache_eviction() {
        use crate::tui::ex::execute_ex_command;
        let mut app = app("id\tinfo\n1\tTag=abc\n2\tTag=def\n");
        execute_ex_command(&mut app, "unpack +info:Tag").unwrap();
        app.cursor = (1, 2);
        app.paste_input("changed");
        assert_eq!(app.table.cell(1, 2), "changed");
        assert_eq!(app.table.raw_arena_line(1), Some("2\tTag=def"));
        assert!(execute_ex_command(&mut app, "cli").is_err());
        app.insert_grid_rows(1, vec![0], vec![vec!["new".into()]], "Add row").unwrap();
        assert_eq!(app.table.row_cells(2), ["2", "Tag=def", "changed"]);
        assert_eq!(app.table.cell(1, 2), "");
        assert_eq!(app.table.unpack_origin(2).unwrap().kv_key, "Tag");
        for i in 0..20 {
            app.commit_cell_changes(vec![(0, 2, i.to_string())], app.cursor, "Edit".into()).unwrap();
        }
        for _ in 0..21 {
            app.traverse_history(false);
        }
        assert_eq!(app.table.row_cells(1), ["2", "Tag=def", "changed"]);
        app.traverse_history(false);
        assert_eq!(app.table.row_cells(1), ["2", "Tag=def", "def"]);
        for _ in 0..22 {
            app.traverse_history(true);
        }
        assert_eq!(app.table.row_cells(2), ["2", "Tag=def", "changed"]);
        assert_eq!(app.table.cell(0, 2), "19");
    }

    #[test]
    fn draft_esc_and_enter_apply_once() {
        let mut app = app("id\tname\n1\talpha\n2\tbeta\n");
        app.cursor.1 = 1;
        key(&mut app, KeyCode::Char('i'));
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        app.paste_input("新值");
        assert_eq!(app.table.cell(0, 1), "alpha");
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.table.cell(0, 1), "新值");
        key(&mut app, KeyCode::Char('u'));
        assert!(!app.history.can_undo());

        key(&mut app, KeyCode::Char('i'));
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        key(&mut app, KeyCode::Char('b'));
        key(&mut app, KeyCode::Tab);
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.table.cell(0, 1), "beta");
        assert!(app.history.has_unsaved_export());
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.cell(0, 1), "alpha");
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(app.table.cell(0, 1), "beta");
    }

    #[test]
    fn grid_clipboard_roundtrips_quoted_rows_and_visual_headers() {
        let mut app = app(
            "id\t\"label\tname\"\tnote\n1\t\"A\tB\"\t\"first\nsecond \"\"quote\"\"\"\n2\tend\t\n",
        );
        let expected = vec!["1", "A\tB", "first\nsecond \"quote\""];
        key(&mut app, KeyCode::Char('y'));
        key(&mut app, KeyCode::Char('y'));
        let one = parse_terminal_grid(app.last_yanked.as_deref().unwrap()).unwrap();
        assert_eq!(one.rows.as_slice(), std::slice::from_ref(&expected));
        key(&mut app, KeyCode::Char('V'));
        key(&mut app, KeyCode::Char('j'));
        key(&mut app, KeyCode::Char('Y'));
        let block = parse_terminal_grid(app.last_yanked.as_deref().unwrap()).unwrap();
        assert_eq!(
            block.rows,
            [
                vec!["id", "label\tname", "note"],
                expected,
                vec!["2", "end", ""],
            ]
        );
    }

    #[test]
    fn clipboard_preserves_a_final_empty_row_and_raw_single_cell_copy() {
        let mut app = app("note\n\"\"\"value\"\"\"\n\"\"\n");
        key(&mut app, KeyCode::Char('y'));
        key(&mut app, KeyCode::Char('w'));
        assert_eq!(app.last_yanked.as_deref(), Some("\"value\""));
        key(&mut app, KeyCode::Char('y'));
        key(&mut app, KeyCode::Char('y'));
        let one = parse_terminal_grid(app.last_yanked.as_deref().unwrap()).unwrap();
        assert_eq!(one.rows, [vec!["\"value\""]]);
        key(&mut app, KeyCode::Char('V'));
        key(&mut app, KeyCode::Char('j'));
        key(&mut app, KeyCode::Char('y'));
        let block = parse_terminal_grid(app.last_yanked.as_deref().unwrap()).unwrap();
        assert_eq!(block.rows, [vec!["\"value\""], vec![""]]);
    }

    #[test]
    fn yanks_preserve_shape_and_row_copy_starts_at_the_first_column() {
        let mut app = app("left\tright\n1\tone\n2\ttwo\n3\tthree\n");
        app.cursor.1 = 1;
        key(&mut app, KeyCode::Char('y'));
        key(&mut app, KeyCode::Char('w'));
        key(&mut app, KeyCode::Char('j'));
        key(&mut app, KeyCode::Char('p'));
        assert_eq!(app.table.cell(1, 1), "one");
        assert_eq!(app.table.cell(1, 0), "2");

        key(&mut app, KeyCode::Char('y'));
        key(&mut app, KeyCode::Char('y'));
        key(&mut app, KeyCode::Char('j'));
        key(&mut app, KeyCode::Char('V'));
        key(&mut app, KeyCode::Char('p'));
        assert_eq!(app.table.cell(2, 0), "2");
        assert_eq!(app.table.cell(2, 1), "one");
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.cell(2, 0), "3");
        assert_eq!(app.table.cell(2, 1), "three");

        app.cursor = (0, 0);
        key(&mut app, KeyCode::Char('v'));
        key(&mut app, KeyCode::Char('l'));
        key(&mut app, KeyCode::Char('Y'));
        app.cursor = (2, 0);
        key(&mut app, KeyCode::Char('p'));
        assert_eq!(
            app.table.cell(2, 0),
            "1",
            "visual Y pastes data without a header"
        );
        assert_eq!(app.table.cell(2, 1), "one");
    }

    #[test]
    fn header_and_empty_view_report_the_actual_blocker_and_keep_cells_safe() {
        let mut app = app("id\tname\n1\talpha\n2\tbeta\n");
        app.cursor.1 = 1;
        key(&mut app, KeyCode::Up);
        assert_eq!(app.table_focus, TableFocus::Header);
        app.paste_input("bad target");
        assert_eq!(app.table.cell(0, 1), "alpha");
        assert!(
            app.status_msg
                .as_deref()
                .unwrap()
                .contains("Column header selected")
        );
        key(&mut app, KeyCode::Char('i'));
        assert!(matches!(app.mode, Mode::HeaderEdit(_)));
        key(&mut app, KeyCode::Esc);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.table_focus, TableFocus::Header);

        key(&mut app, KeyCode::Char('y'));
        key(&mut app, KeyCode::Down);
        key(&mut app, KeyCode::Char('p'));
        assert_eq!(app.table.cell(0, 1), "name");
        key(&mut app, KeyCode::Char('i'));
        assert!(matches!(app.mode, Mode::CellEdit(_)));
        key(&mut app, KeyCode::Esc);

        app.apply_filter_expr("$id == 999".into()).unwrap();
        app.paste_input("hidden target");
        assert!(
            app.status_msg
                .as_deref()
                .unwrap()
                .contains(":clear to show data")
        );
        assert_eq!(app.table.cell(0, 1), "name");
    }

    #[test]
    fn o_adds_a_row_after_the_source_record_and_is_undoable() {
        let mut app = app("id\tname\n1\talpha\n2\tbeta\n");
        app.cursor.1 = 1;
        key(&mut app, KeyCode::Char('o'));
        assert!(matches!(&app.mode, Mode::CellEdit(draft) if draft.inserting()));
        assert_eq!(app.table.num_rows(), 2);
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.table.num_rows(), 2);
        assert!(!app.history.can_undo());

        key(&mut app, KeyCode::Char('o'));
        app.paste_input("inserted");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.table.num_rows(), 3);
        assert_eq!(app.table.cell(1, 0), "");
        assert_eq!(app.table.cell(1, 1), "inserted");
        assert_eq!(app.table.cell(2, 1), "beta");
        assert_eq!(app.cursor, (1, 1));
        assert!(app.history.has_unsaved_export());
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.num_rows(), 2);
        assert_eq!(app.cursor, (0, 1));
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(app.table.cell(1, 1), "inserted");
        assert_eq!(app.cursor, (1, 1));
    }

    #[test]
    fn o_handles_a_header_only_input_and_does_not_modify_native_layouts() {
        let mut empty = app("id\tname\n");
        assert_eq!(empty.table.num_rows(), 0);
        key(&mut empty, KeyCode::Char('o'));
        key(&mut empty, KeyCode::Enter);
        assert_eq!(empty.table.num_rows(), 1);
        assert_eq!(empty.table.num_cols(), 2);
        empty.paste_input("9\tfirst");
        assert_eq!(empty.table.cell(0, 1), "first");

        let vcf = include_bytes!("../../examples/synthetic-variants.example.vcf");
        let native = DataTable::from_reader_with_format(
            vcf.as_slice(),
            false,
            LoadOptions::default(),
            BioFormat::Vcf,
        )
        .unwrap();
        let mut app = App::new(native, None, None);
        let rows = app.table.num_rows();
        key(&mut app, KeyCode::Char('o'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.table.num_rows(), rows);
        assert!(!app.history.can_undo());
        assert!(app.status_msg.unwrap().contains(":saveas view.tsv"));
    }

    #[test]
    fn clipboard_paste_creates_all_first_rows_under_the_current_header() {
        let mut app = app("id\tvalue\n");
        app.table_focus = TableFocus::Header;
        app.cursor.1 = 1;
        app.paste_input("第一行\t额外\n第二行");
        assert_eq!(app.table.num_rows(), 2);
        assert_eq!(app.table.col_name(0), Some("id"));
        assert_eq!(app.table.col_name(1), Some("value"));
        assert_eq!(app.table.cell(0, 0), "");
        assert_eq!(app.table.cell(0, 1), "第一行");
        assert_eq!(app.table.cell(0, 2), "额外");
        assert_eq!(app.table.col_name(2), Some("col_3"));
        assert_eq!(app.table.cell(1, 1), "第二行");
        assert!(app.status_msg.as_deref().unwrap().contains("retained 1"));
        assert_eq!(app.table_focus, TableFocus::Data);
        assert!(app.history.has_unsaved_export());
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.num_rows(), 0);
        assert_eq!(app.table.num_cols(), 2);
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(app.table.cell(1, 1), "第二行");
    }

    #[test]
    fn whole_row_copy_uses_visible_order_when_no_names_match() {
        let mut source = app("id\tvalue\tspare\n9\tv\textra\n");
        let mut target = app("record\tlabel\n1\told\n");
        target.grid_yank = source.grid_yank.clone();
        key(&mut source, KeyCode::Char('y'));
        key(&mut source, KeyCode::Char('y'));
        key(&mut target, KeyCode::Char('V'));
        key(&mut target, KeyCode::Char('p'));
        assert_eq!(target.table.cell(0, 0), "9");
        assert_eq!(target.table.cell(0, 1), "v");
        assert_eq!(target.table.col_name(2), Some("spare"));
        assert_eq!(target.table.cell(0, 2), "extra");
        let status = target.status_msg.unwrap();
        assert!(status.contains("retained 1") && status.contains("used column order"));
    }

    #[test]
    fn wider_or_ragged_terminal_paste_keeps_extra_columns() {
        let mut app = app("id\tname\n1\tone\n2\ttwo\n");
        app.paste_input("3\tthree\textra\n4");
        assert_eq!(app.table.cell(0, 0), "3");
        assert_eq!(app.table.cell(0, 1), "three");
        assert_eq!(app.table.cell(1, 0), "4");
        assert_eq!(app.table.cell(1, 1), "two");
        assert_eq!(app.table.cell(0, 2), "extra");
        assert_eq!(app.table.cell(1, 2), "");
        assert!(app.status_msg.as_deref().unwrap().contains("retained 1"));
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.cell(0, 1), "one");
    }

    #[test]
    fn whole_row_copy_matches_destination_names_even_when_columns_differ() {
        let mut source = app("id\tposition\tname\n9\t999\tnine\n");
        let mut target = app("name\tid\tnote\nold\t1\tkeep\n");
        target.grid_yank = source.grid_yank.clone();
        key(&mut source, KeyCode::Char('y'));
        key(&mut source, KeyCode::Char('y'));
        key(&mut target, KeyCode::Char('V'));
        key(&mut target, KeyCode::Char('p'));
        assert_eq!(target.table.cell(0, 0), "nine");
        assert_eq!(target.table.cell(0, 1), "9");
        assert_eq!(target.table.cell(0, 2), "keep");
        assert_eq!(target.table.col_name(3), Some("position"));
        assert_eq!(target.table.cell(0, 3), "999");
        assert!(target.status_msg.as_deref().unwrap().contains("retained 1"));
    }

    #[test]
    fn pasted_excess_fields_preserve_a_native_table_as_view_columns() {
        let original = include_bytes!("../../examples/synthetic-variants.example.vcf");
        let source = DataTable::from_reader_with_format(
            original.as_slice(),
            false,
            LoadOptions::default(),
            BioFormat::Vcf,
        )
        .unwrap();
        let mut app = App::new(source, None, None);
        let original_width = app.table.num_cols();
        app.cursor.1 = original_width - 1;
        app.paste_input("0/0\tannotation");
        assert_eq!(app.table.bio_format(), BioFormat::Vcf);
        assert_eq!(app.table.base_num_cols(), original_width);
        assert_eq!(app.table.num_cols(), original_width + 1);
        assert_eq!(app.table.cell(0, original_width), "annotation");
        assert_eq!(app.table.cell(1, original_width), "");
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.num_cols(), original_width);
    }

    #[test]
    fn surplus_columns_can_be_hidden_without_discarding_the_paste() {
        let mut app = app("id\tname\n1\told\n");
        app.paste_input("2\tnew\tkeep");
        app.cursor.1 = 2;
        key(&mut app, KeyCode::Char('-'));
        assert_eq!(app.view().col_order, vec![0, 1]);
        assert_eq!(app.table.cell(0, 2), "keep");
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.view().col_order, vec![0, 1, 2]);
        assert_eq!(app.table.cell(0, 2), "keep");
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.num_cols(), 2);
        assert_eq!(app.table.cell(0, 1), "old");
    }

    #[test]
    fn paste_can_grow_both_axes_in_one_undo_step() {
        let mut app = app("left\tright\n1\tone\n2\ttwo\n");
        app.cursor = (1, 1);
        app.paste_input("x\ty\nz\tw");
        assert_eq!(app.table.num_rows(), 3);
        assert_eq!(app.table.num_cols(), 3);
        assert_eq!(app.table.row_cells(0), ["1", "one", ""]);
        assert_eq!(app.table.row_cells(1), ["2", "x", "y"]);
        assert_eq!(app.table.row_cells(2), ["", "z", "w"]);
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.num_rows(), 2);
        assert_eq!(app.table.num_cols(), 2);
        assert_eq!(app.table.cell(1, 1), "two");
        assert!(!app.history.can_undo());
    }

    #[test]
    fn growing_a_filtered_paste_inserts_after_visible_rows_without_replacing_hidden_ones() {
        let mut app = app("id\tlabel\n1\tone\n2\ttwo\n3\tthree\n");
        app.apply_filter_expr("$id < 3".into()).unwrap();
        app.cursor = (1, 0);
        app.paste_input("2\tupdated\n4\tfour");
        assert_eq!(app.table.num_rows(), 4);
        assert_eq!(app.table.row_cells(1), ["2", "updated"]);
        assert_eq!(app.table.row_cells(2), ["4", "four"]);
        assert_eq!(app.table.row_cells(3), ["3", "three"]);
        assert!(app.status_msg.unwrap().contains("outside"));
    }

    #[test]
    fn malformed_grid_paste_leaves_all_rows_intact() {
        let mut app = app("id\tlabel\n1\tone\n2\ttwo\n");
        for text in ["1\tfine\n2\t\"incomplete\n", "1\t\"value\"suffix\n2\tnew"] {
            app.paste_input(text);
            assert!(app.status_msg.as_deref().unwrap().contains("quoted"));
            assert!(!app.history.can_undo());
            assert_eq!(app.table.row_cells(0), ["1", "one"]);
            assert_eq!(app.table.row_cells(1), ["2", "two"]);
        }
    }

    #[test]
    fn terminal_grid_preserves_hash_rows_cr_separators_and_quoted_tsv_cells() {
        let mut app = app("left\tright\n1\tone\n2\ttwo\n");
        app.paste_input("##literal\t\"a\nb\"\"c\"\r2\tend\r");
        assert_eq!(app.table.row_cells(0), ["##literal", "a\nb\"c"]);
        assert_eq!(app.table.row_cells(1), ["2", "end"]);
        key(&mut app, KeyCode::Char('u'));
        app.cursor = (0, 0);
        app.paste_input("15\t\"A\tB\"\r\n25\t\r\n");
        assert_eq!(app.table.cell(0, 0), "15");
        assert_eq!(app.table.cell(0, 1), "A\tB");
        assert_eq!(app.table.cell(1, 1), "");
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.cell(0, 1), "one");
        assert_eq!(app.table.cell(1, 1), "two");
    }

    #[test]
    fn draft_shows_literal_separators_and_does_not_hide_a_rejected_paste() {
        let mut app = app("id\tlabel\n1\tone\n");
        app.cursor.1 = 1;
        key(&mut app, KeyCode::Char('i'));
        app.paste_input("\t中\nx");
        app.paste_input("invalid\u{7}text");
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 15)).unwrap();
        term.draw(|f| crate::tui::render::draw(f, &app)).unwrap();
        let screen = term.backend().to_string();
        assert!(
            screen.contains("unsupported control characters"),
            "{screen}"
        );
        assert!(screen.contains("one⇥中↵"), "{screen}");
        assert!(
            screen.lines().any(|line| line.trim_matches(['"', ' ']) == "x"),
            "{screen}"
        );
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.table.cell(0, 1), "one\t中\nx");
    }

    #[test]
    fn draft_paste_keeps_tabs_and_line_breaks_in_one_cell() {
        let mut app = app("id\tlabel\n1\tone\n");
        app.cursor.1 = 1;
        key(&mut app, KeyCode::Char('i'));
        app.paste_input("\t中\r\n文");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.table.row_cells(0), ["1", "one\t中\r\n文"]);
        assert_eq!(app.table.num_rows(), 1);
        assert_eq!(app.table.num_cols(), 2);
    }

    #[test]
    fn crlf_move_line_preserves_crlf_and_visual_sequence_keeps_start_col() {
        // 1. Moving Up from a longer line onto a shorter CRLF line must NOT split `\r\n`.
        let mut crlf = app("id\tlabel\n1\t\"a\r\ndefg\"\n");
        crlf.cursor.1 = 1;
        key(&mut crlf, KeyCode::Char('i'));
        key(&mut crlf, KeyCode::Up);
        key(&mut crlf, KeyCode::Char('X'));
        key(&mut crlf, KeyCode::Enter);
        assert_eq!(crlf.table.cell(0, 1), "aX\r\ndefg");

        // 2. Shift+Enter / Ctrl+k in v+i sequence must NOT clobber start column on later Enter.
        let mut seq = app("a\tb\tc\n1\t2\t3\n4\t5\t6\n7\t8\t9\n");
        seq.cursor = (0, 1);
        for c in "vjjl".chars() {
            key(&mut seq, KeyCode::Char(c));
        }
        key(&mut seq, KeyCode::Char('i'));
        key(&mut seq, KeyCode::Enter); // -> (1, 1)
        assert_eq!(seq.cursor, (1, 1));
        key(&mut seq, KeyCode::Tab); // -> (1, 2)
        assert_eq!(seq.cursor, (1, 2));
        seq.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL)); // -> (0, 2)
        assert_eq!(seq.cursor, (0, 2));
        key(&mut seq, KeyCode::Enter); // must return to start col (1, 1), NOT (1, 2)
        assert_eq!(seq.cursor, (1, 1));

        // 3. resolve_cell_path strips repeated slashes after `~/`.
        if let Some(home) = std::env::home_dir() {
            assert_eq!(
                seq.resolve_cell_path("~//etc/hosts").unwrap(),
                home.join("etc/hosts")
            );
        }
    }
}
