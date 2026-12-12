use std::collections::HashSet;

use super::{App, Mode, TableFocus};

#[derive(Clone, Copy, Debug)]
pub(super) enum TableEdit {
    RemoveRows(usize),
    RemoveColumns(usize),
}

impl App {
    pub(super) fn repeat_last_table_edit(&mut self) {
        let count = self.take_count();
        self.clear_prefixes();
        let Some(edit) = self.last_table_edit else {
            self.status_msg =
                Some("No edit to repeat. Use dd to remove rows or x to remove columns".into());
            return;
        };
        match edit {
            TableEdit::RemoveRows(previous) => {
                self.apply_table_edit(
                    TableEdit::RemoveRows(count.unwrap_or(previous)),
                    self.cursor.0,
                );
            }
            TableEdit::RemoveColumns(previous) => {
                self.apply_table_edit(
                    TableEdit::RemoveColumns(count.unwrap_or(previous)),
                    self.cursor.1,
                );
            }
        }
    }

    pub(super) fn remove_visual_selection(&mut self, key: char) {
        self.clear_prefixes();
        let selection = match self.mode {
            Mode::VisualLine { .. } if key != '-' => self
                .visual_row_range()
                .map(|(first, last)| (TableEdit::RemoveRows(last - first + 1), first)),
            Mode::VisualCol { .. } => self
                .visual_col_range()
                .map(|(first, last)| (TableEdit::RemoveColumns(last - first + 1), first)),
            Mode::VisualBlock { .. } => {
                self.status_msg = Some("Cannot remove a cell block · V:rows · Ctrl+v:cols".into());
                return;
            }
            _ => return,
        };
        let Some((edit, start)) = selection else {
            self.status_msg = Some("No rows or columns selected".into());
            return;
        };
        if self.apply_table_edit(edit, start) {
            self.mode = Mode::Normal;
        }
    }

    pub(super) fn apply_table_edit(&mut self, edit: TableEdit, start: usize) -> bool {
        let view = self.view();
        if view.transposed {
            self.status_msg = Some("Cannot edit a transposed table · :transpose to return".into());
            return false;
        }
        let (len, count, unit) = match edit {
            TableEdit::RemoveRows(count) => (view.row_indices.len(), count, "row"),
            TableEdit::RemoveColumns(count) => (view.col_order.len(), count, "column"),
        };
        if len == 0 {
            self.status_msg = Some(format!("No visible {unit}s to remove"));
            return false;
        }
        let start = start.min(len - 1);
        let end = start.saturating_add(count).min(len);
        let removed = end - start;
        let mut next = view.clone();
        let result = match edit {
            TableEdit::RemoveRows(_) => {
                let removed_rows: HashSet<_> =
                    view.row_indices[start..end].iter().copied().collect();
                next.base_row_indices = view
                    .base_row_indices
                    .iter()
                    .copied()
                    .filter(|id| !removed_rows.contains(id))
                    .collect();
                next.has_manual_row_hides = true;
                next.recompute(&self.table)
            }
            TableEdit::RemoveColumns(_) => {
                if removed == len {
                    self.status_msg = Some("Cannot remove all columns".into());
                    return false;
                }
                let mut order = view.col_order.clone();
                order.drain(start..end);
                next.apply_col_order(&self.table, order)
            }
        };
        if let Err(err) = result {
            self.status_msg = Some(format!("Cannot remove {unit}s: {err}"));
            return false;
        }

        let unit = if removed == 1 {
            unit.to_string()
        } else {
            format!("{unit}s")
        };
        self.push_view_with_label(next, Some(format!("remove {removed} {unit}")));
        match edit {
            TableEdit::RemoveRows(_) => self.cursor.0 = start,
            TableEdit::RemoveColumns(_) => self.cursor.1 = start,
        }
        self.clamp_cursor_and_scroll();
        self.history.set_current_cursor(self.cursor);
        self.last_table_edit = Some(edit);
        let repeat_hint = if self.table_focus == TableFocus::Header {
            "↓ then . repeat"
        } else {
            ". repeat"
        };
        self.status_msg = Some(format!("Removed {removed} {unit} · u undo · {repeat_hint}"));
        true
    }
}
