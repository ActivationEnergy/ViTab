use std::collections::HashSet;

use super::{App, Mode};

#[derive(Clone, Debug)]
pub(super) enum TableEdit {
    RemoveRows(usize),
    Clear,
    Assign(String),
    Append(String),
}

impl App {
    pub(super) fn remember_cell_edit(&mut self, text: String, append: bool) {
        self.last_table_edit = Some(if append {
            TableEdit::Append(text)
        } else {
            TableEdit::Assign(text)
        });
    }

    pub(super) fn repeat_last_table_edit(&mut self) {
        let count = self.take_count();
        self.clear_prefixes();
        let Some(edit) = self.last_table_edit.clone() else {
            self.status_msg = Some("No edit to repeat · cw change · dw clear · dd remove row".into());
            return;
        };
        if let TableEdit::RemoveRows(previous) = edit {
            self.remove_rows(self.cursor.0, count.unwrap_or(previous));
            return;
        }
        if count.is_some() {
            self.status_msg = Some("Select cells with v for a multi-cell edit".into());
            return;
        }
        let result = self.repeat_cell_edit(edit);
        if let Err(error) = result {
            self.status_msg = Some(error);
        }
    }

    fn repeat_cell_edit(&mut self, edit: TableEdit) -> Result<(), String> {
        let (r, c) = self.edit_anchor()?;
        let row = self.view().row_indices[r] as usize;
        let col = self.view().col_order[c];
        self.editable_column(col)?;
        let value = match &edit {
            TableEdit::Clear => return self.clear_or_fill((r, r, c, c), None),
            TableEdit::Assign(text) => text.clone(),
            TableEdit::Append(suffix) => format!("{}{suffix}", self.table.cell(row, col)),
            TableEdit::RemoveRows(_) => unreachable!(),
        };
        if self.table.cell(row, col) == value {
            self.status_msg = Some("Cell unchanged".into());
            return Ok(());
        }
        let outside = self.commit_cell_changes(vec![(row, col, value)], self.cursor, "Repeat edit".into())?;
        self.last_table_edit = Some(edit);
        self.report_grid_edit("Edited", 1, outside);
        Ok(())
    }

    pub(super) fn hide_current_column(&mut self) {
        self.last_table_edit = None;
        let counted = self.take_count().is_some();
        self.clear_prefixes();
        if counted {
            self.status_msg = Some("Select columns with Ctrl+v, then x to hide".into());
            return;
        }
        self.hide_columns(self.cursor.1, self.cursor.1);
    }

    fn hide_columns(&mut self, first: usize, last: usize) {
        self.last_table_edit = None;
        if self.view().transposed {
            self.status_msg = Some("Cannot edit a transposed table · :transpose to return".into());
            return;
        }
        let mut next = self.view().clone();
        let mut order = next.col_order.clone();
        if last >= order.len() || first > last {
            self.status_msg = Some("No columns selected".into());
            return;
        }
        order.drain(first..=last);
        if order.is_empty() {
            self.status_msg = Some("Cannot remove all columns".into());
            return;
        }
        if let Err(err) = next.apply_col_order(&self.table, order) {
            self.status_msg = Some(format!("Cannot hide columns: {err}"));
            return;
        }
        let n = last - first + 1;
        let unit = if n == 1 { "column" } else { "columns" };
        self.push_view_with_label(next, Some(format!("hide {n} {unit}")));
        self.finish_grid_operation((self.cursor.0, first));
        self.last_table_edit = None;
        self.status_msg = Some(format!("Hidden {n} {unit} · _ restore · u undo"));
    }

    pub(super) fn remove_rows(&mut self, start: usize, count: usize) {
        let view = self.view();
        if view.transposed {
            self.status_msg = Some("Cannot edit a transposed table · :transpose to return".into());
            return;
        }
        let end = start.saturating_add(count).min(view.row_indices.len());
        if start >= end || view.col_order.is_empty() {
            self.status_msg = Some("No visible rows to remove".into());
            return;
        }
        let removed = end - start;
        let rows = self.capture_grid((start, end - 1, 0, view.col_order.len() - 1), true);
        let removed_rows: HashSet<_> = view.row_indices[start..end].iter().copied().collect();
        let mut next = view.clone();
        next.base_row_indices = view.base_row_indices.iter().copied()
            .filter(|id| !removed_rows.contains(id)).collect();
        next.has_manual_row_hides = true;
        std::sync::Arc::make_mut(&mut next.removed_records).extend(removed_rows.iter().copied());
        if let Some(parent) = &mut next.marked_parent {
            let parent = std::sync::Arc::make_mut(parent);
            parent.view.base_row_indices = parent.view.base_row_indices.iter().copied()
                .filter(|id| !removed_rows.contains(id)).collect();
            parent.view.has_manual_row_hides = true;
            parent.view.removed_records = next.removed_records.clone();
            if let Err(error) = parent.view.recompute(&self.table) {
                self.status_msg = Some(error.to_string());
                return;
            }
        }
        if let Err(err) = next.recompute(&self.table) {
            self.status_msg = Some(format!("Cannot remove rows: {err}"));
            return;
        }
        let unit = if removed == 1 { "row" } else { "rows" };
        self.push_view_with_label(next, Some(format!("remove {removed} {unit}")));
        self.finish_grid_operation((start, self.cursor.1));
        self.copy_grid_yank(rows);
        self.last_table_edit = Some(TableEdit::RemoveRows(count));
        self.status_msg = Some(format!("Removed {removed} {unit} · u undo · . repeat"));
    }

    fn finish_grid_operation(&mut self, cursor: (usize, usize)) {
        self.mode = Mode::Normal;
        self.cursor = cursor;
        self.clamp_cursor_and_scroll();
        self.history.set_current_cursor(self.cursor);
    }

    pub(super) fn check_front_matter_editable(&self) -> Result<(), String> {
        if self.view().transposed {
            return Err(
                "Return to the normal layout with :transpose before editing header/metadata".into(),
            );
        }
        if self.table.bio_format() != crate::table::BioFormat::Standard {
            return Err(
                "Format headers/metadata are fixed here · use :saveas copy.tsv to edit".into(),
            );
        }
        if self.view().marked_parent.is_some() {
            return Err("Return from marked rows with q before editing header/metadata".into());
        }
        if self
            .view()
            .filter_rules
            .iter()
            .any(|rule| rule.enabled && rule.is_drilldown)
        {
            return Err("Return from the drill-down with q before editing header/metadata".into());
        }
        Ok(())
    }

    pub(super) fn delete_front_matter_and_rows(
        &mut self,
        drop_meta: bool,
        drop_header: bool,
        data_rows: Option<(usize, usize)>,
    ) {
        if (drop_meta || drop_header)
            && let Err(err) = self.check_front_matter_editable()
        {
            self.status_msg = Some(err);
            return;
        }
        let drop_meta = drop_meta && self.table.has_meta_lines();
        let drop_header = drop_header && self.table.headers().is_some();
        if !drop_meta && !drop_header {
            if let Some((first, last)) = data_rows {
                self.remove_rows(first, last - first + 1);
            } else {
                self.status_msg = Some("Nothing to delete".into());
            }
            return;
        }

        let prev_fm = self.table.front_matter();
        let next_headers = if drop_header {
            Some(None)
        } else {
            prev_fm.and_then(|fm| fm.headers.clone())
        };
        let next_meta = if drop_meta {
            Some(Vec::new())
        } else {
            prev_fm.and_then(|fm| fm.meta_lines.clone())
        };
        let next_renamed_extra = prev_fm
            .map(|fm| fm.renamed_extra_cols.clone())
            .unwrap_or_default();
        let next_fm =
            crate::table::FrontMatterOverride::new(next_headers, next_meta, next_renamed_extra);

        let mut next_table = self.table.preview_snapshot();
        next_table.set_front_matter(next_fm.clone());

        let view = self.view();
        let mut next = view.clone();
        next.cli_replay_gap = Some(
            "Cannot generate equivalent CLI for a manually changed header or metadata. Export this table with :w <file>.",
        );
        if drop_header
            && let Err(err) = super::row_roles::rebind_header(
                &self.table,
                &next_table,
                &view.col_order,
                &mut next,
            )
        {
            self.status_msg = Some(err);
            return;
        }

        let mut removed_count = 0usize;
        let mut removed_clip = None;
        if let Some((r1, r2)) = data_rows {
            let end = (r2 + 1).min(view.row_indices.len());
            if r1 < end && !view.col_order.is_empty() {
                removed_count = end - r1;
                removed_clip =
                    Some(self.capture_grid((r1, end - 1, 0, view.col_order.len() - 1), true));
                let removed_rows: HashSet<_> =
                    view.row_indices[r1..end].iter().copied().collect();
                next.base_row_indices = view
                    .base_row_indices
                    .iter()
                    .copied()
                    .filter(|id| !removed_rows.contains(id))
                    .collect();
                next.has_manual_row_hides = true;
                std::sync::Arc::make_mut(&mut next.removed_records)
                    .extend(removed_rows.iter().copied());
            }
        }
        if let Err(err) = next.recompute(&next_table) {
            self.status_msg = Some(format!("Cannot delete selection: {err}"));
            return;
        }

        let mut parts = Vec::new();
        if drop_meta {
            parts.push("metadata".to_string());
        }
        if drop_header {
            parts.push("header".to_string());
        }
        if removed_count > 0 {
            let unit = if removed_count == 1 { "row" } else { "rows" };
            parts.push(format!("{removed_count} {unit}"));
        }
        let summary = parts.join(" + ");
        let label = format!("delete {summary}");

        self.history.set_current_cursor(self.cursor);
        self.table.set_front_matter(next_fm);
        let next_row = data_rows.map_or(0, |(r1, _)| r1);
        let next_cursor = (next_row, self.cursor.1);
        self.history
            .push_front_matter(next, next_cursor, &self.table, label);
        self.view_epoch = self.view_epoch.wrapping_add(1);
        self.refresh_file_metadata();
        self.mode = Mode::Normal;
        self.cursor = next_cursor;
        self.table_focus = if self.visible_dims().0 == 0 && self.has_selectable_header() {
            super::TableFocus::Header
        } else {
            super::TableFocus::Data
        };
        self.clamp_cursor_and_scroll();
        self.history.set_current_cursor(self.cursor);
        if let Some(clip) = removed_clip {
            self.copy_grid_yank(clip);
        } else {
            self.clear_grid_yank();
        }
        self.last_table_edit = None;
        self.status_msg = Some(format!("Removed {summary} · u undo"));
    }

    pub(super) fn commit_header_rename(
        &mut self,
        phys_col: usize,
        new_name: String,
    ) -> Result<(), String> {
        self.check_front_matter_editable()?;
        if new_name.contains(['\r', '\n']) {
            return Err("Column names cannot contain newlines".into());
        }
        if self.table.headers().is_none() {
            return Err("No header row — press Enter on row 1 → [Use as header] first".into());
        }
        let old_name = self.table.col_name(phys_col).unwrap_or("").to_string();
        if old_name == new_name {
            return Ok(());
        }

        let mut next_table = self.table.preview_snapshot();
        let cur_fm = self.table.front_matter();
        let cur_meta = cur_fm.and_then(|fm| fm.meta_lines.clone());
        let mut renamed_extra = cur_fm
            .map(|fm| fm.renamed_extra_cols.clone())
            .unwrap_or_default();
        let next_fm = if phys_col < self.table.base_num_cols() {
            let mut hdrs = self
                .table
                .headers()
                .map(|h| h[..h.len().min(self.table.base_num_cols())].to_vec())
                .unwrap_or_default();
            if hdrs.len() <= phys_col {
                hdrs.resize(self.table.base_num_cols().max(phys_col + 1), String::new());
            }
            hdrs[phys_col] = new_name.clone();
            let fm = crate::table::FrontMatterOverride::new(
                Some(Some(hdrs)),
                cur_meta,
                renamed_extra,
            );
            next_table.set_front_matter(fm.clone());
            fm
        } else {
            if !next_table.rename_extra_col(phys_col, new_name.clone()) {
                return Err("Selected column is no longer available".into());
            }
            renamed_extra.insert(phys_col);
            let cur_headers = cur_fm.and_then(|fm| fm.headers.clone());
            let fm = crate::table::FrontMatterOverride::new(cur_headers, cur_meta, renamed_extra);
            next_table.set_front_matter(fm.clone());
            fm
        };

        let view = self.view();
        let mut next = view.clone();
        next.cli_replay_gap = Some(
            "Cannot generate equivalent CLI for a manually changed header or metadata. Export this table with :w <file>.",
        );
        super::row_roles::rebind_header(&self.table, &next_table, &view.col_order, &mut next)?;
        next.recompute(&next_table).map_err(|err| err.to_string())?;

        self.history.set_current_cursor(self.cursor);
        if phys_col >= self.table.base_num_cols() {
            self.table.rename_extra_col(phys_col, new_name.clone());
        }
        self.table.set_front_matter(next_fm);
        let label = format!("rename column '{old_name}' -> '{new_name}'");
        self.history
            .push_front_matter(next, self.cursor, &self.table, label);
        self.view_epoch = self.view_epoch.wrapping_add(1);
        self.clamp_cursor_and_scroll();
        self.history.set_current_cursor(self.cursor);
        self.last_table_edit = None;
        self.status_msg = Some(format!("Renamed '{old_name}' → '{new_name}' (u to undo)"));
        Ok(())
    }

    pub(super) fn apply_meta_lines_change(
        &mut self,
        mut new_raw_lines: Vec<String>,
        label: String,
    ) -> Result<(), String> {
        self.check_front_matter_editable()?;
        // Strip orphaned leading blank lines (and clear entirely if no non-blank lines remain)
        // so write_standard_metadata never turns a leading blank line into a phantom `## `.
        while new_raw_lines
            .first()
            .is_some_and(|line| line.trim_ascii().is_empty())
        {
            new_raw_lines.remove(0);
        }
        if !new_raw_lines
            .iter()
            .any(|line| !line.trim_ascii().is_empty())
        {
            new_raw_lines.clear();
        }
        let cur_fm = self.table.front_matter();
        let cur_headers = cur_fm.and_then(|fm| fm.headers.clone());
        let renamed_extra = cur_fm
            .map(|fm| fm.renamed_extra_cols.clone())
            .unwrap_or_default();
        let next_fm =
            crate::table::FrontMatterOverride::new(cur_headers, Some(new_raw_lines), renamed_extra);
        let mut next = self.view().clone();
        next.cli_replay_gap = Some(
            "Cannot generate equivalent CLI for a manually changed header or metadata. Export this table with :w <file>.",
        );
        self.history.set_current_cursor(self.cursor);
        self.table.set_front_matter(next_fm);
        self.history
            .push_front_matter(next, self.cursor, &self.table, label);
        self.view_epoch = self.view_epoch.wrapping_add(1);
        self.refresh_file_metadata();
        self.last_table_edit = None;
        Ok(())
    }

    pub(super) fn remove_visual_selection(&mut self, key: char) {
        self.clear_prefixes();
        match self.mode {
            Mode::VisualLine { .. } if key != '-' => {
                if let Some(sel) = self.current_visual_selection() {
                    if sel.include_meta || sel.include_header {
                        self.delete_front_matter_and_rows(
                            sel.include_meta,
                            sel.include_header,
                            sel.data_rows,
                        );
                        return;
                    }
                    if let Some((first, last)) = sel.data_rows {
                        self.remove_rows(first, last - first + 1);
                        return;
                    }
                }
            }
            Mode::VisualCol { .. } => {
                if self.visual_includes_meta() {
                    self.status_msg =
                        Some("Deselect metadata (j) before hiding columns".into());
                    return;
                }
                if let Some((first, last)) = self.visual_col_range() {
                    self.hide_columns(first, last);
                    return;
                }
            }
            Mode::VisualBlock { .. } if key != '-' => {
                if self.visual_includes_front_matter() {
                    self.status_msg = Some(
                        "Move selection to data rows to edit cells (or use i on header / Enter on metadata)"
                            .into(),
                    );
                    return;
                }
                if let Some(bounds) = self.visual_block_bounds() {
                    self.last_table_edit = None;
                    if let Err(msg) = self.clear_or_fill(bounds, None) {
                        self.status_msg = Some(msg);
                    }
                    return;
                }
            }
            _ => {
                self.status_msg = Some("Select whole columns with Ctrl+v to hide them".into());
                return;
            }
        }
        self.status_msg = Some("No rows or columns selected".into());
    }

    pub(super) fn clear_current_cell(&mut self) {
        self.last_table_edit = None;
        if self.take_count().is_some() {
            self.status_msg = Some("Select cells with v, then d to clear".into());
            return;
        }
        let result = self.edit_anchor().and_then(|(row, col)| {
            self.clear_or_fill((row, row, col, col), None)
        });
        if let Err(msg) = result {
            self.status_msg = Some(msg);
        }
    }

    pub(super) fn fill_visual_selection(&mut self, above: bool) {
        self.clear_prefixes();
        let Some(bounds) = self.visual_block_bounds() else {
            self.status_msg = Some("Select a rectangle with v to fill".into());
            return;
        };
        let source = if above { bounds.0.checked_sub(1) } else { Some(bounds.1 + 1) };
        let Some(source) = source.filter(|&r| r < self.view().row_indices.len()) else {
            self.status_msg = Some("No adjacent row to fill from".into());
            return;
        };
        self.last_table_edit = None;
        if let Err(msg) = self.clear_or_fill(bounds, Some(source)) {
            self.status_msg = Some(msg);
        }
    }

    fn validate_grid_columns(&self, first: usize, last: usize) -> Result<(), String> {
        self.edit_anchor()?;
        let mut seen = HashSet::new();
        for &col in &self.view().col_order[first..=last] {
            if !seen.insert(col) {
                return Err("Selection repeats a source column".into());
            }
            self.editable_column(col)?;
        }
        Ok(())
    }

    pub(super) fn change_visual_selection(&mut self) {
        self.clear_prefixes();
        let (rows, cols) = self.visible_dims();
        if rows == 0 || cols == 0 {
            self.status_msg = Some("No visible cells to change".into());
            return;
        }
        let (r1, r2) = self.visual_row_range().unwrap_or((0, rows - 1));
        let (c1, c2) = self.visual_col_range().unwrap_or((0, cols - 1));
        if let Err(msg) = self.validate_grid_columns(c1, c2) {
            self.status_msg = Some(msg);
            return;
        }
        let view = self.view();
        let cells = view.row_indices[r1..=r2].iter().flat_map(|&row| {
            view.col_order[c1..=c2].iter().map(move |&col| (row as usize, col))
        }).collect();
        self.start_bulk_edit(cells, "Change selection".into());
    }

    // Capture values and identities before one commit can reorder or filter the rows.
    fn clear_or_fill(
        &mut self,
        bounds: (usize, usize, usize, usize),
        fill_source: Option<usize>,
    ) -> Result<(), String> {
        let (r1, r2, c1, c2) = bounds;
        self.validate_grid_columns(c1, c2)?;
        let view = self.view();
        let old_rows = view.row_indices.clone();
        let mut changes = Vec::new();
        for &col in &view.col_order[c1..=c2] {
            let value = fill_source.map(|source| {
                self.table.cell(old_rows[source] as usize, col).into_owned()
            }).unwrap_or_default();
            for &row in &old_rows[r1..=r2] {
                if self.table.cell(row as usize, col) != value {
                    changes.push((row as usize, col, value.clone()));
                }
            }
        }
        if changes.is_empty() {
            return Err("Selection unchanged".into());
        }
        let count = changes.len();
        let deleted = fill_source.is_none().then(|| self.capture_grid(bounds, false));
        let label = if deleted.is_some() { "Clear" } else { "Fill" };
        let outside = self.commit_cell_changes(changes, self.cursor, format!("{label} cells"))?;
        if let Some(clip) = deleted {
            self.copy_grid_yank(clip);
        }
        let new_rows = &self.view().row_indices;
        let row = new_rows.iter().position(|&row| row == old_rows[r1]).unwrap_or_else(|| {
            let visible: HashSet<_> = new_rows.iter().copied().collect();
            old_rows[r1..].iter().chain(old_rows[..r1].iter().rev())
                .find(|row| visible.contains(row))
                .and_then(|next| new_rows.iter().position(|row| row == next))
                .unwrap_or(0)
        });
        self.finish_grid_operation((row, c1));
        self.last_table_edit = (fill_source.is_none() && r1 == r2 && c1 == c2).then_some(TableEdit::Clear);
        self.report_grid_edit(if fill_source.is_some() { "Filled" } else { "Cleared" }, count, outside);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{DataTable, LoadOptions};
    use crate::tui::ex::execute_ex_command;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn table(data: &str) -> App {
        let t = DataTable::from_reader(data.as_bytes(), false, LoadOptions::default()).unwrap();
        App::new(t, None, None)
    }

    fn press(app: &mut App, chars: &str) {
        for c in chars.chars() {
            let code = match c {
                '\n' => KeyCode::Enter,
                '\x1b' => KeyCode::Esc,
                _ => KeyCode::Char(c),
            };
            app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
        }
    }

    fn ctrl(app: &mut App, c: char) {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    }

    fn ids(app: &App) -> Vec<String> {
        app.view().row_indices.iter().map(|&row| {
            app.table.cell(row as usize, 0).into_owned()
        }).collect()
    }

    #[test]
    fn unrelated_writes_do_not_replay_an_earlier_delete() {
        for command in [
            "%s/drop/new/g",
            "%s/drop/drop/g",
            "mutate kind = upper(value())",
            "addcol copy = $id",
            "unpack +attrs:ID",
        ] {
            let mut app = table("id\tkind\tattrs\nA\tkeep\tID=1\nB\tdrop\tID=2\nC\tkeep\tID=3\n");
            press(&mut app, "dd");
            execute_ex_command(&mut app, command).unwrap();
            if matches!(app.mode, Mode::Analysis(_)) {
                press(&mut app, "\n");
            }
            let before = app.history.step_position();
            press(&mut app, ".");
            assert_eq!(ids(&app), ["B", "C"], "{command}");
            assert_eq!(app.history.step_position(), before, "{command}");
        }
    }

    #[test]
    fn repeat_survives_navigation_but_stops_at_a_layout_change() {
        let mut app = table("id\tvalue\nA\t1\nB\t2\nC\t3\n");
        press(&mut app, "dd");
        execute_ex_command(&mut app, "filter $value > 1").unwrap();
        press(&mut app, "j.");
        assert_eq!(ids(&app), ["B"]);
        press(&mut app, "uu");
        app.apply_row_role(0, crate::tui::row_roles::RowRole::Data).unwrap();
        press(&mut app, ".");
        assert_eq!(ids(&app), ["id", "B", "C"]);
    }

    #[test]
    fn repeat_does_not_cross_a_table_replacement() {
        let mut app = table("id\tvalue\nA\t1\nB\t2\nC\t3\n");
        press(&mut app, "dd/B\n");
        assert!(app.last_search.is_some());
        let owner = app.row_copy_owner.clone();
        app.replace_genomic_table(table("id\nX\nY\n").table, "New table".into());
        press(&mut app, ".");
        assert_eq!(ids(&app), ["X", "Y"]);
        assert!(app.last_search.is_none() && app.search_position.is_none());
        assert!(!std::sync::Arc::ptr_eq(&owner, &app.row_copy_owner));
    }

    #[test]
    fn assignment_append_and_clear_repeat_across_records() {
        for (keys, expected) in [
            ("cwPASS\x1bj.j.", ["PASS", "PASS", "PASS"]),
            ("a!\x1bj.j.", ["A!", "B!", "C!"]),
            ("dwj.j.", ["", "", ""]),
        ] {
            let mut app = table("id\tvalue\nA\t1\nB\t2\nC\t3\n");
            press(&mut app, keys);
            assert_eq!(ids(&app), expected, "{keys}");
            press(&mut app, "uuu");
            assert_eq!(ids(&app), ["A", "B", "C"]);
            for _ in 0..3 {
                ctrl(&mut app, 'r');
            }
            assert_eq!(ids(&app), expected);
        }
    }

    #[test]
    fn rejected_hide_cannot_repeat_an_earlier_delete() {
        let mut app = table("id\tvalue\nA\t1\nB\t2\nC\t3\n");
        press(&mut app, "dd3-.");
        assert_eq!(ids(&app), ["B", "C"]);
        press(&mut app, "udd3dw.");
        assert_eq!(ids(&app), ["B", "C"]);
        assert_eq!(app.view().col_order, [0, 1]);
    }

    #[test]
    fn rectangles_clear_and_move_from_top_left_in_either_direction() {
        for keys in ["vljd", "ljvhkx"] {
            let mut app = table("a\tb\tc\td\n10\t\tC\tD\nNA\t\"中文\n😀\"\tE\tF\n");
            press(&mut app, keys);
            assert_eq!(app.cursor, (0, 0));
            assert_eq!(app.mode, Mode::Normal);
            assert_eq!(app.table.row_cells(0), ["", "", "C", "D"]);
            assert_eq!(app.table.row_cells(1), ["", "", "E", "F"]);
            assert!(app.status_msg.as_deref().unwrap().contains("Cleared 3"));
            press(&mut app, "llp");
            assert_eq!(app.table.row_cells(0), ["", "", "10", ""]);
            assert_eq!(app.table.row_cells(1), ["", "", "NA", "中文\n😀"]);
            press(&mut app, "u");
            assert_eq!(app.table.row_cells(0), ["", "", "C", "D"]);
            press(&mut app, "u");
            assert_eq!(app.table.row_cells(1), ["NA", "中文\n😀", "E", "F"]);
            assert!(!app.history.can_undo());
            ctrl(&mut app, 'r');
            ctrl(&mut app, 'r');
            assert_eq!(app.table.row_cells(1), ["", "", "NA", "中文\n😀"]);
        }
    }

    #[test]
    fn failed_and_empty_deletes_preserve_register_and_history() {
        let mut app = table("id\tempty\tvalue\nA\t\tX\nB\t\tY\n");
        press(&mut app, "ywlvd");
        assert!(matches!(app.mode, Mode::VisualBlock { .. }));
        assert!(!app.history.can_undo());
        press(&mut app, "\x1b");
        execute_ex_command(&mut app, "cut 1,3,3,2").unwrap();
        app.cursor = (0, 1);
        let before = app.history.step_position();
        press(&mut app, "vljd");
        assert!(app.status_msg.as_deref().unwrap().contains("repeats"));
        assert_eq!(app.history.step_position(), before);
        assert_eq!(app.table.cell(1, 2), "Y");
        press(&mut app, "\x1b0p");
        assert_eq!(app.table.cell(1, 0), "A");
    }

    #[test]
    fn rectangle_fill_uses_visible_rows_and_filtering_preserves_next_focus() {
        let mut app = table("id\tgroup\nA\tkeep\nB\thide\nC\tnew\nD\tnew\nE\told\n");
        app.apply_filter_expr("$group != hide".into()).unwrap();
        press(&mut app, "ljvj");
        ctrl(&mut app, 'y');
        assert_eq!(app.table.cell(1, 1), "hide");
        assert_eq!(app.table.cell(2, 1), "keep");
        assert_eq!(app.table.cell(3, 1), "keep");
        press(&mut app, "vj");
        ctrl(&mut app, 'e');
        assert_eq!(app.table.cell(2, 1), "old");
        press(&mut app, "uu");
        app.apply_filter_expr("$group != \"\"".into()).unwrap();
        app.cursor = (1, 1);
        press(&mut app, "vjd");
        assert_eq!(app.current_phys_row(), Some(4));
        assert_eq!(ids(&app), ["A","E"]);
        press(&mut app, "u");
        assert_eq!(ids(&app), ["A","C","D","E"]);
    }

    #[test]
    fn yank_operators_keep_empty_positions_and_cancel_without_replacing_register() {
        let mut app = table("a\tb\tc\td\te\nHuman\tNA\t\tLiver\tPASS\nCat\t3\t4\t5\t6\n");
        press(&mut app, "4yw");
        assert_eq!(app.last_yanked.as_deref(), Some("Human\tNA\t\tLiver"));
        press(&mut app, "4y\x1b");
        assert_eq!(app.last_yanked.as_deref(), Some("Human\tNA\t\tLiver"));
        press(&mut app, "YY");
        assert_eq!(app.last_yanked.as_deref(), Some("Human\nCat"));
        press(&mut app, "l2YY");
        assert_eq!(app.last_yanked.as_deref(), Some("NA\t\n3\t4"));
        press(&mut app, "y0");
        assert_eq!(app.last_yanked.as_deref(), Some("Human\tNA"));
        press(&mut app, "y$");
        assert_eq!(app.last_yanked.as_deref(), Some("NA\t\tLiver\tPASS"));
        press(&mut app, "jygg");
        let all = app.last_yanked.clone();
        assert_eq!(all.as_deref(), Some("Human\tNA\t\tLiver\tPASS\nCat\t3\t4\t5\t6"));
        press(&mut app, "ggyG");
        assert_eq!(app.last_yanked, all);
    }

    #[test]
    fn explicit_block_paste_requires_the_same_shape_and_uses_the_top_left_corner() {
        let mut app = table("a\tb\tc\nA\tB\tC\nD\tE\tF\n");
        press(&mut app, "vlyjvp");
        assert!(matches!(app.mode, Mode::VisualBlock { .. }));
        assert!(!app.history.can_undo());
        press(&mut app, "lp");
        assert_eq!(app.table.row_cells(1), ["D", "A", "B"]);
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn row_insert_delete_paste_and_repeat_keep_every_surrounding_record() {
        let mut app = table("id\tval\nA\t1\nB\t2\nC\t3\nD\t4\n");
        press(&mut app, "yyjddp");
        assert_eq!(ids(&app), ["A","C","B","D"]);
        execute_ex_command(&mut app, "clear").unwrap();
        assert_eq!(ids(&app), ["A","C","B","D"]);
        press(&mut app, "uu");
        assert_eq!(ids(&app), ["A","B","C","D"]);
        app.cursor = (1, 0);
        press(&mut app, "yy3p");
        assert_eq!(ids(&app), ["A","B","B","B","B","C","D"]);
        assert_eq!(app.cursor, (2,0));
        press(&mut app, "u");
        assert_eq!(ids(&app), ["A","B","C","D"]);
        press(&mut app, "gg4yyp");
        assert_eq!(ids(&app), ["A","A","B","C","D","B","C","D"]);
        press(&mut app, "ujddP");
        assert_eq!(ids(&app), ["A","B","C","D"]);
        press(&mut app, "Gddp");
        assert_eq!(ids(&app), ["A","B","C","D"]);
    }

    #[test]
    fn row_yank_restores_hidden_fields_only_when_pasting_back_into_same_table() {
        let mut app = table("id\tname\nsecret\tA\nother\tB\n");
        let mut peer = table("id\tname\n1\tZ\n");
        peer.grid_yank = app.grid_yank.clone();
        press(&mut app, "-yyp");
        assert_eq!(app.last_yanked.as_deref(), Some("A"));
        assert_eq!(app.table.row_cells(1), ["secret", "A"]);
        press(&mut peer, "p");
        assert_eq!(peer.table.row_cells(0), ["1", "Z"]);
        assert_eq!(peer.table.row_cells(1), ["", "A"]);
        press(&mut app, "p");
        assert_eq!(app.table.row_cells(2), ["secret", "A"]);
    }

    #[test]
    fn selected_row_paste_maps_unnamed_and_unpacked_fields_without_touching_hidden_ids() {
        let mut app = table("id\t\tinfo\nA\ta\tDP=1\nB\tb\tDP=2\n");
        execute_ex_command(&mut app, "unpack +info:DP").unwrap();
        app.cursor = (0, 0);
        press(&mut app, "yy-jVp");
        assert_eq!(app.table.row_cells(1), ["B", "a", "DP=1", "1"]);
        assert_eq!(app.table.unpack_origin(3).unwrap().kv_key, "DP");
        press(&mut app, "u");
        assert_eq!(app.table.row_cells(1), ["B", "b", "DP=2", "2"]);
        assert_eq!(app.view().col_order, [1, 2, 3]);
    }

    #[test]
    fn row_paste_matches_named_snapshots_across_panes_for_insert_and_overwrite() {
        let mut source = table("id\tinfo\nA\tDP=1\n");
        let mut peer = table("info\tid\nDP=2\tB\n");
        peer.grid_yank = source.grid_yank.clone();
        for pane in [&mut source, &mut peer] {
            execute_ex_command(pane, "unpack +info:DP").unwrap();
        }
        source.cursor = (0, 2);
        source.paste_input("independent");
        press(&mut source, "yy");
        press(&mut peer, "p");
        assert_eq!(peer.table.row_cells(1), ["DP=1", "A", "independent"]);
        press(&mut peer, "uVp");
        assert_eq!(peer.table.row_cells(0), ["DP=1", "A", "independent"]);
        press(&mut peer, "u");
        assert_eq!(peer.table.row_cells(0), ["DP=2", "B", "2"]);
    }

    #[test]
    fn drilldown_marks_preserve_the_actual_parent_revision_and_cursor() {
        let mut app = table("id\tgroup\nR1\tA\nR2\tB\nR3\tA\n");
        let dir = tempfile::tempdir().unwrap();
        let saved = dir.path().join("parent.tsv");
        let marked = dir.path().join("marked.tsv");
        execute_ex_command(&mut app, &format!("saveas {}", saved.display())).unwrap();
        press(&mut app, "lK\nj qq");
        assert_eq!(app.cursor, (0, 1));
        assert!(!app.history.has_unsaved_export());
        execute_ex_command(&mut app, &format!("mw {}", marked.display())).unwrap();
        assert_eq!(std::fs::read_to_string(marked).unwrap(), "id\tgroup\nR3\tA\n");
        press(&mut app, "u");
        assert_eq!(ids(&app), ["R1", "R3"]);
        assert!(app.history.has_unsaved_export());
        ctrl(&mut app, 'r');
        assert!(!app.history.has_unsaved_export());
        std::fs::write(&saved, "external").unwrap();
        press(&mut app, "ZZ");
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "external");
    }

    #[test]
    fn drilldown_returns_do_not_mark_real_changes_saved() {
        for case in ["parent", "child", "delete", "save"] {
            let dir = tempfile::tempdir().unwrap();
            let mut app = table("id\tgroup\nR1\tA\nR2\tB\nR3\tA\n");
            if case == "parent" { app.paste_input("new"); }
            press(&mut app, "lK\n");
            match case {
                "child" => { press(&mut app, "h"); app.paste_input("new"); }
                "delete" => press(&mut app, "dd"),
                "save" => {
                    execute_ex_command(&mut app, &format!("saveas {}", dir.path().join("child.tsv").display())).unwrap();
                    assert!(!app.history.has_unsaved_export());
                }
                _ => {}
            }
            press(&mut app, " qq");
            assert!(app.history.has_unsaved_export(), "{case}");
            assert!(execute_ex_command(&mut app, "q").is_err());
            assert_eq!(ids(&app), match case {
                "delete" => vec!["R2","R3"],
                "save" => vec!["R1","R2","R3"],
                _ => vec!["new","R2","R3"],
            });
        }
    }

    #[test]
    fn drilldown_with_reloaded_external_list_keeps_new_membership() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("ids.tsv");
        std::fs::write(&path, "id\nA\nB\n").unwrap();
        let mut app = table("id\tgroup\nA\tx\nB\tx\nC\ty\n");
        app.apply_filter_expr(format!("$id in @\"{}\":$id", path.display())).unwrap();
        let unused = dir.path().join("other.tsv");
        std::fs::write(&unused, "id\nA\n").unwrap();
        app.apply_filter_expr(format!("$id in @\"{}\":$id", unused.display())).unwrap();
        press(&mut app, "q");
        std::fs::remove_file(unused).unwrap();
        let saved = dir.path().join("saved.tsv");
        execute_ex_command(&mut app, &format!("saveas {}", saved.display())).unwrap();
        press(&mut app, "l=F\nq");
        assert_eq!(ids(&app), ["A", "B"]);
        assert!(!app.history.has_unsaved_export());
        press(&mut app, "l=");
        assert!(app.history.can_cleanly_pop_drilldown());
        std::fs::write(&path, "id\nB\nC\n").unwrap();
        press(&mut app, "F\n");
        assert_eq!(ids(&app), ["B"]);
        assert!(!app.history.can_cleanly_pop_drilldown());
        std::fs::remove_file(path).unwrap();
        press(&mut app, " q");
        assert_eq!(ids(&app), ["B","C"]);
        assert!(app.history.has_unsaved_export());
        assert_eq!(app.view().bookmarked_rows.iter().copied().collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn bookmarks_follow_physical_records_through_view_undo_and_redo() {
        fn exported_ids(app: &App) -> Vec<String> {
            let mut bytes = Vec::new();
            crate::writer::write_delimited(
                &mut bytes, &app.table, app.view(), crate::writer::ExportScope::Bookmarked, b'\t',
            ).unwrap();
            String::from_utf8(bytes).unwrap().lines().skip(1)
                .map(|line| line.split('\t').next().unwrap().to_owned()).collect()
        }

        let mut app = table("id\tvalue\nA\t3\nB\t2\nC\t1\n");
        execute_ex_command(&mut app, "pin 2").unwrap();
        press(&mut app, " u");
        assert_eq!(exported_ids(&app), ["A"]);
        press(&mut app, " j "); // Replace A with B without changing the mark count.
        ctrl(&mut app, 'r');
        assert_eq!(exported_ids(&app), ["B"]);
        press(&mut app, "ggdd u"); // Remove A, unmark B, undo removal.
        assert!(exported_ids(&app).is_empty());
        ctrl(&mut app, 'r');
        press(&mut app, " u"); // Mark B while A is removed, then restore A.
        assert_eq!(exported_ids(&app), ["B"]);
        press(&mut app, "ls "); // Ascending values put C first.
        press(&mut app, "u");
        assert_eq!(exported_ids(&app), ["B", "C"]);
        ctrl(&mut app, 'r');
        assert_eq!(exported_ids(&app), ["C", "B"]);
        execute_ex_command(&mut app, "filter $value == 1").unwrap();
        assert_eq!(app.cached_visible_bookmark_count(), 1);
        press(&mut app, " u");
        assert_eq!(exported_ids(&app), ["B"]);
        ctrl(&mut app, 'r');
        assert_eq!(app.cached_visible_bookmark_count(), 0);
    }

    #[test]
    fn bookmarks_survive_header_edits_and_cache_eviction_but_not_unmapped_rows() {
        let mut app = table("## note\nid\tvalue\nA\t1\nB\t2\nC\t3\n");
        app.commit_header_rename(0, "key".into()).unwrap();
        app.apply_meta_lines_change(vec!["## edited".into()], "edit note".into()).unwrap();
        for i in 0..20 {
            execute_ex_command(&mut app, if i % 2 == 0 { "pin 1" } else { "unpin" }).unwrap();
        }
        press(&mut app, "j ");
        press(&mut app, &"u".repeat(22));
        assert_eq!(app.table.col_name(0), Some("id"));
        assert_eq!(app.table.meta_lines(), ["## note"]);
        assert_eq!(app.view().bookmarked_rows.iter().copied().collect::<Vec<_>>(), [1]);
        press(&mut app, "yyp"); // A replacement buffer has its own row coordinates.
        press(&mut app, " u");
        assert_eq!(ids(&app), ["A", "B", "C"]);
        assert_eq!(app.view().bookmarked_rows.iter().copied().collect::<Vec<_>>(), [1]);
        app.apply_row_role(2, crate::tui::row_roles::RowRole::Header).unwrap();
        assert_eq!(app.view().bookmarked_rows.iter().copied().collect::<Vec<_>>(), [0]);
        press(&mut app, "u");
        assert_eq!(app.view().bookmarked_rows.iter().copied().collect::<Vec<_>>(), [1]);
    }

    #[test]
    fn marked_snapshot_keeps_cleared_marks_until_refresh_and_tracks_insertions() {
        let mut app = table("id\tgroup\nA\tkeep\nB\thide\nC\tkeep\nD\tkeep\n");
        press(&mut app, " j j ");
        app.apply_filter_expr("$group == keep".into()).unwrap();
        press(&mut app, "gm");
        assert_eq!(ids(&app), ["A","B","C"]);
        assert!(execute_ex_command(&mut app, "cli").is_err());
        press(&mut app, " ");
        assert_eq!(ids(&app), ["A","B","C"]);
        press(&mut app, "gr");
        assert_eq!(ids(&app), ["B","C"]);
        press(&mut app, "yyp");
        assert_eq!(ids(&app), ["B","B","C"]);
        press(&mut app, "q");
        assert_eq!(ids(&app), ["A","C","D"]);
        assert_eq!(app.view().bookmarked_rows.iter().copied().collect::<Vec<_>>(), [1,3]);
        press(&mut app, "u");
        assert!(app.view().marked_parent.is_some());
        press(&mut app, "q");
        execute_ex_command(&mut app, "clear").unwrap();
        assert_eq!(ids(&app), ["A","B","B","C","D"]);
    }

    #[test]
    fn frequency_change_edits_only_selected_visible_exact_values() {
        let mut app = table("id\tgroup\nA\tCtrl\nB\tCTRL\nC\tctrl\nD\tCtrl\n");
        app.apply_filter_expr("$id != D".into()).unwrap();
        press(&mut app, "lK j cX");
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(96, 16)).unwrap();
        terminal.draw(|frame| super::super::render::draw(frame, &app)).unwrap();
        let screen: String = terminal.backend().buffer().content.iter().map(|cell| cell.symbol()).collect();
        assert!(screen.contains("1 × “CTRL” → “X”"), "{screen}");
        assert!(screen.contains("1 × “Ctrl” → “X”"), "{screen}");
        press(&mut app, "\x1b");
        assert!(matches!(app.mode, Mode::SummaryModal(_)));
        assert_eq!(app.table.cell(0,1), "Ctrl");
        press(&mut app, "ccommon\n");
        assert_eq!(app.table.cell(0,1), "common");
        assert_eq!(app.table.cell(1,1), "common");
        assert_eq!(app.table.cell(2,1), "ctrl");
        assert_eq!(app.table.cell(3,1), "Ctrl");
        let Mode::SummaryModal(summary) = &app.mode else { panic!() };
        assert_eq!(summary.summary.freq_top[0].count, 2);
        press(&mut app, "qu");
        assert_eq!(app.table.cell(1,1), "CTRL");
    }
}
