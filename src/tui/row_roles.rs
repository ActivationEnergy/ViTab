//! Reclassify the prefix/header boundary of ordinary tabular inputs.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;

use super::{App, Mode, TableFocus, resolve_col_ref_to_phys, theme::Theme};
use crate::{
    expr::{ColRef, rebind_filter_columns, unique_col_name},
    table::FrontMatterOverride,
};

/// Keep the consequence visible when neither count fits in a narrow pane.
pub(super) fn role_status(message: &str, width: u16) -> &str {
    if message.starts_with("Metadata includes")
        && message.split(" · ").next().is_some_and(|counts| counts.width() > usize::from(width))
    {
        return if width < 30 { "Meta adds hidden data" } else { "Metadata includes hidden data" };
    }
    message
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RowRole {
    Metadata,
    Header,
    Data,
}

impl RowRole {
    fn name(self) -> &'static str {
        match self {
            Self::Metadata => "metadata",
            Self::Header => "header",
            Self::Data => "data",
        }
    }

    fn detail(self) -> &'static str {
        match self {
            Self::Metadata => "This row and above: metadata. Below: data.",
            Self::Header => "This row: header. Above: metadata. Below: data.",
            Self::Data => "Above: metadata. This row and below: data.",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct RowRoleControl {
    options: &'static [RowRole],
    selected: Option<usize>,
}

impl RowRoleControl {
    pub(super) fn new(current: RowRole) -> Self {
        Self {
            options: match current {
                RowRole::Metadata => &[RowRole::Header, RowRole::Data],
                RowRole::Header => &[RowRole::Data, RowRole::Metadata],
                RowRole::Data => &[RowRole::Header, RowRole::Metadata],
            },
            selected: None,
        }
    }

    pub(super) fn clear_focus(&mut self) {
        self.selected = None;
    }

    pub(super) fn handle_record(
        &mut self,
        key: KeyEvent,
        status: &mut Option<String>,
        app: &mut App,
        record: usize,
    ) -> Option<bool> {
        let handled = self.handle(key, status, |role| app.apply_row_role(record, role));
        // Count affected records on a role change, never on a redraw.
        if matches!(key.code, KeyCode::Tab | KeyCode::BackTab)
            && let Some(index) = self.selected
        {
            *status = match app.role_metadata_count(record, self.options[index]) {
                Ok(count) => app.metadata_preview(count),
                Err(message) => Some(message),
            };
        }
        handled
    }

    /// Tab moves from the content through the available actions and back.
    pub(super) fn handle(
        &mut self,
        key: KeyEvent,
        status: &mut Option<String>,
        apply: impl FnOnce(RowRole) -> Result<(), String>,
    ) -> Option<bool> {
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                let backwards = key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
                self.selected = if backwards {
                    self.selected.unwrap_or(self.options.len()).checked_sub(1)
                } else {
                    let next = self.selected.map_or(0, |i| i + 1);
                    (next < self.options.len()).then_some(next)
                };
            }
            KeyCode::Enter => match apply(self.options[self.selected?]) {
                Ok(()) => return Some(true),
                Err(err) => *status = Some(err),
            },
            _ => {
                self.clear_focus();
                return None;
            }
        }
        Some(false)
    }

    pub(super) fn lines(self, theme: Theme, width: u16, search_active: bool) -> [Line<'static>; 2] {
        let width = usize::from(width);
        let full = width >= self.options.iter().map(|role| role.name().len() + 9).sum::<usize>()
            + 2 * self.options.len().saturating_sub(1);
        let style = |index| {
            if search_active {
                Style::default().fg(theme.fg_muted)
            } else if self.selected == Some(index) {
                Style::default()
                    .bg(theme.bg_modal_selected)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(theme.accent_cyan)
            }
        };
        let mut choices = Vec::new();
        for (index, role) in self.options.iter().enumerate() {
            if index > 0 {
                choices.push(Span::raw("  "));
            }
            let name = role.name();
            let label = if full { format!("[Use as {name}]") } else { format!("[{name}]") };
            choices.push(Span::styled(label, style(index)));
        }
        let hint = "  Enter: apply · Tab: next";
        if !search_active
            && self.selected.is_some()
            && choices.iter().map(Span::width).sum::<usize>() + hint.width() <= width
        {
            choices.push(Span::raw(hint));
        }
        let detail = if search_active {
            ""
        } else if self.options.len() == 1 && self.selected.is_some() {
            "Use this row as header. Keep the old header deleted."
        } else {
            self.selected
                .map_or("Tab: choose a role · Enter: apply", |i| {
                    self.options[i].detail()
                })
        };
        [Line::from(choices), Line::raw(detail)]
    }
}

impl App {
    pub(super) fn offers_row_roles(&self) -> bool {
        self.table.has_source_record_layout()
            && !self.table.has_edited_front_matter()
            && !self.view().transposed
    }

    fn can_replace_deleted_header(&self, record: usize) -> bool {
        self.table.has_source_record_layout()
            && !self.view().transposed
            && record == self.table.row_layout().data_start
            && self.table.front_matter().is_some_and(|fm| fm.headers == Some(None))
    }

    pub(super) fn data_row_role_control(&self, row: u32) -> Option<RowRoleControl> {
        if self.offers_row_roles() {
            Some(RowRoleControl::new(RowRole::Data))
        } else if self.can_replace_deleted_header(self.table.row_layout().data_start + row as usize) {
            Some(RowRoleControl { options: &[RowRole::Header], selected: None })
        } else {
            None
        }
    }

    pub(super) fn refresh_file_metadata(&mut self) {
        self.meta_banner_summary = crate::meta::format_meta_banner_summary(
            self.table.meta_lines(),
            self.table.bio_format(),
        );
    }

    fn role_metadata_count(&self, record: usize, role: RowRole) -> Result<usize, String> {
        if self.view().marked_parent.is_some() {
            return Err("Return from marked rows with q before changing the header".into());
        }
        if !(self.offers_row_roles() || role == RowRole::Header && self.can_replace_deleted_header(record)) {
            return Err(
                "Header changes require an ordinary table in its original orientation".into(),
            );
        }
        let view = self.view();
        if !view.cli_prefix_ops.is_empty() {
            return Err("Reopen the source without fixed CLI steps to change its header".into());
        }
        if self.table.extra_col_count() > 0 {
            return Err("Undo the unpacked columns before changing the header".into());
        }
        if view
            .filter_rules
            .iter()
            .any(|rule| rule.enabled && rule.is_drilldown)
        {
            return Err("Return from the drill-down with q before changing the header".into());
        }

        let before = self.table.row_layout();
        if record >= self.table.source_record_count() {
            return Err("That source record is no longer available".into());
        }
        let metadata_count = record + usize::from(role == RowRole::Metadata);
        // Removed IDs are physical offsets in the OLD data section. Check the
        // boundary before layout_for_roles scans the remaining rows for width.
        let data_start = metadata_count + usize::from(role == RowRole::Header);
        let absorbed = data_start.saturating_sub(before.data_start);
        if view.removed_records.first().is_some_and(|&r| (r as usize) < absorbed) {
            return Err("Cannot include removed records · undo removal or export and reopen".into());
        }
        // Editor inserts and pastes have already been folded into backing
        // records. Their mask starts at the buffer's original data boundary.
        let pending = self.history.pending_buffer_edits().is_some_and(|(edits, offset)| {
            let end = data_start.saturating_sub(offset).min(edits.rows.len());
            edits.rows[..end].contains(&true)
        });
        if pending || self.history.restored_records(&self.table).any(|record| record < data_start) {
            return Err("Cannot move unsaved records into the header or metadata · save the full table first".into());
        }
        if self.table.has_edits_in_prefix(data_start) {
            return Err("This row role would move edited cells out of the data. Undo those edits or export and reopen first.".into());
        }
        Ok(metadata_count)
    }

    pub(super) fn visible_field_mask(&self) -> Vec<bool> {
        let mut shown = vec![false; self.table.num_cols()];
        for &col in &self.view().col_order {
            shown[col] = true;
        }
        shown
    }

    fn metadata_preview(&self, metadata_count: usize) -> Option<String> {
        let before = self.table.row_layout();
        // The old header can become metadata even when no data rows move.
        if metadata_count <= before.metadata_count() || self.can_replace_deleted_header(metadata_count) {
            return None;
        }
        let view = self.view();
        let count = metadata_count.saturating_sub(before.data_start);
        let filtered = if count == 0 || view.row_indices.len() == self.table.num_rows() {
            0
        } else {
            let visible = view.row_indices.iter().filter(|&&r| (r as usize) < count).count();
            count.saturating_sub(visible)
        };
        let mut shown = self.visible_field_mask();
        // Ragged rows can omit hidden trailing fields. Stop once all hidden
        // columns have been accounted for (usually the original header).
        if let Some(last_hidden) = shown.iter().rposition(|&v| !v) {
            let mut width = 0;
            for record in before.metadata_count()..metadata_count {
                width = width.max(self.table.source_record_width(record));
                if width > last_hidden {
                    break;
                }
            }
            shown.truncate(width);
        }
        let hidden = shown.iter().filter(|&&visible| !visible).count();
        let mut included = Vec::new();
        if filtered > 0 {
            included.push(format!("{filtered} filtered row{}", if filtered == 1 { "" } else { "s" }));
        }
        if hidden > 0 {
            included.push(format!("{hidden} hidden field{}", if hidden == 1 { "" } else { "s" }));
        }
        if included.is_empty() {
            return None;
        }
        let mut msg = format!("Metadata includes {} · source order", included.join(" and "));
        if hidden > 0 {
            let names = shown.iter().enumerate()
                .filter(|&(_, visible)| !visible)
                .take(3)
                .map(|(i, _)| {
                    self.table.col_name(i)
                        .filter(|n| !n.is_empty())
                        .map_or_else(|| format!("${}", i + 1), |n| super::widgets::truncate_to_width(n, 24))
                })
                .collect::<Vec<_>>();
            msg.push_str(&format!(" · {}{}", names.join(", "), if hidden > 3 { ", …" } else { "" }));
        }
        Some(msg)
    }

    pub(super) fn apply_row_role(&mut self, record: usize, role: RowRole) -> Result<(), String> {
        self.last_table_edit = None;
        let metadata_count = self.role_metadata_count(record, role)?;
        let before = self.table.row_layout();
        let view = self.view();
        let after = self
            .table
            .layout_for_roles(metadata_count, role == RowRole::Header);
        let mut table = self.table.preview_snapshot();
        table.restore_row_layout(after);
        if self.can_replace_deleted_header(record) {
            // The backing still contains the stripped header. Freeze only the effective
            // preamble so the new boundary cannot expose that record as a comment.
            table.set_front_matter(FrontMatterOverride::new(
                None, Some(self.table.all_standard_metadata_records_vec()), Default::default(),
            ));
        }
        if table.num_rows() > u32::MAX as usize {
            return Err("The new data section exceeds the supported row count".into());
        }
        let mut next = view.clone();
        let old_cols = &view.col_order;
        if table.num_cols() == 0 || old_cols.iter().copied().eq(0..self.table.num_cols()) {
            next.col_order = (0..table.num_cols()).collect();
        } else {
            next.col_order.retain(|&col| col < table.num_cols());
            if next.col_order.is_empty() {
                return Err("Show the original columns before changing the header".into());
            }
        }
        next.pinned_cols = next.pinned_cols.min(next.col_order.len());

        rebind_header(&self.table, &table, old_cols, &mut next)?;

        let remap = |row: u32| {
            (before.data_start + row as usize)
                .checked_sub(after.data_start)
                .and_then(|row| u32::try_from(row).ok())
        };
        next.base_row_indices = (after.data_start..before.data_start)
            .map(|source| (source - after.data_start) as u32)
            .chain(view.base_row_indices.iter().copied().filter_map(remap))
            .collect::<Vec<_>>()
            .into();
        next.removed_records = std::sync::Arc::new(
            view.removed_records.iter().copied().filter_map(remap).collect(),
        );
        next.has_manual_row_hides = !next.removed_records.is_empty();
        next.bookmarked_rows = view
            .bookmarked_rows
            .iter()
            .copied()
            .filter_map(remap)
            .collect();
        next.recompute(&table).map_err(|err| err.to_string())?;

        let label = match role {
            RowRole::Header => "Set table header",
            RowRole::Metadata => "Set file metadata",
            RowRole::Data => "Start data at selected row",
        };
        self.history.set_current_cursor(self.cursor);
        self.table = table;
        self.history
            .push_row_layout(next, (0, self.cursor.1), before, &self.table, label.to_owned());
        self.last_table_edit = None;
        self.cursor.0 = 0;
        self.scroll_offset.0 = 0;
        self.table_focus = if after.has_header {
            TableFocus::Header
        } else {
            TableFocus::Data
        };
        self.mode = Mode::Normal;
        self.view_epoch = self.view_epoch.wrapping_add(1);
        self.refresh_file_metadata();
        self.clamp_cursor_and_scroll();
        self.history.set_current_cursor(self.cursor);
        self.status_msg = Some(format!("{label} (u to undo)"));
        Ok(())
    }
}

/// Bind active rules to the same physical columns after a header change.
pub(super) fn rebind_header(
    old: &crate::table::DataTable,
    new: &crate::table::DataTable,
    old_cols: &[usize],
    next: &mut crate::ops::TableView,
) -> Result<(), String> {
    next.suspended_filters.rewrite(
        &mut next.filter_rules,
        (old, old_cols),
        (new, &next.col_order),
        |expr| rebind_filter_columns(expr, old, new, old_cols, &next.col_order),
    ).map_err(|err| format!("Cannot keep filter after header change: {err}"))?;
    if let Some(keys) = &mut next.sort_spec {
        for key in keys {
            let physical = resolve_col_ref_to_phys(&key.col, old, old_cols)
                .ok_or("The existing sort column is unavailable")?;
            if resolve_col_ref_to_phys(&key.col, new, &next.col_order) != Some(physical) {
                key.col = if let Some(name) = unique_col_name(new, physical) {
                    ColRef::Name(name.to_owned())
                } else {
                    let position = next.col_order.iter().position(|&c| c == physical).ok_or(
                        "Clear the sort before changing the header: its column is unavailable",
                    )?;
                    ColRef::Index(position + 1)
                };
            }
        }
    }
    Ok(())
}
