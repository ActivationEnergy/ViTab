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
    table::BioFormat,
};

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
    current: RowRole,
    selected: Option<usize>,
}

impl RowRoleControl {
    pub(super) fn new(current: RowRole) -> Self {
        Self {
            current,
            selected: None,
        }
    }

    pub(super) fn clear_focus(&mut self) {
        self.selected = None;
    }

    fn options(self) -> [RowRole; 2] {
        match self.current {
            RowRole::Metadata => [RowRole::Header, RowRole::Data],
            RowRole::Header => [RowRole::Data, RowRole::Metadata],
            RowRole::Data => [RowRole::Header, RowRole::Metadata],
        }
    }

    /// Tab moves from the content through the two actions and back to the content.
    pub(super) fn handle(
        &mut self,
        key: KeyEvent,
        status: &mut Option<String>,
        apply: impl FnOnce(RowRole) -> Result<(), String>,
    ) -> Option<bool> {
        match key.code {
            KeyCode::Tab | KeyCode::BackTab => {
                let [first, second] = if key.code == KeyCode::BackTab
                    || key.modifiers.contains(KeyModifiers::SHIFT)
                {
                    [1, 0]
                } else {
                    [0, 1]
                };
                self.selected = match self.selected {
                    None => Some(first),
                    Some(index) if index == first => Some(second),
                    Some(_) => None,
                };
            }
            KeyCode::Enter => match apply(self.options()[self.selected?]) {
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
        let options = self.options();
        let names = options.map(RowRole::name);
        let width = usize::from(width);
        let full = width >= names.iter().map(|name| name.len() + 9).sum::<usize>() + 2;
        let spans = names.map(|name| {
            if full {
                format!("[Use as {name}]")
            } else {
                format!("[{name}]")
            }
        });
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
        let [first, second] = spans;
        let mut choices = vec![
            Span::styled(first, style(0)),
            Span::raw("  "),
            Span::styled(second, style(1)),
        ];
        let hint = "  Enter: apply · Tab: next";
        if !search_active
            && self.selected.is_some()
            && choices.iter().map(Span::width).sum::<usize>() + hint.width() <= width
        {
            choices.push(Span::raw(hint));
        }
        let detail = if search_active {
            ""
        } else {
            self.selected
                .map_or("Tab: choose a role · Enter: apply", |i| {
                    options[i].detail()
                })
        };
        [Line::from(choices), Line::raw(detail)]
    }
}

impl App {
    pub(super) fn offers_row_roles(&self) -> bool {
        matches!(self.source_bio_format, BioFormat::Standard)
            && self.table.has_source_record_layout()
            && !self.view().transposed
    }

    pub(super) fn refresh_file_metadata(&mut self) {
        self.meta_banner_summary = crate::meta::format_meta_banner_summary(
            self.table.meta_lines(),
            self.table.bio_format(),
        );
    }

    pub(super) fn apply_row_role(&mut self, record: usize, role: RowRole) -> Result<(), String> {
        if !self.offers_row_roles() {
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
        let after = self
            .table
            .layout_for_roles(metadata_count, role == RowRole::Header);
        if self.table.has_edits_in_prefix(after.data_start) {
            return Err("This row role would move edited cells out of the data. Undo those edits or export and reopen first.".into());
        }
        let mut table = self.table.preview_snapshot();
        table.restore_row_layout(after);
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

        for rule in &mut next.filter_rules {
            if !rule.enabled {
                continue;
            }
            rule.expr =
                rebind_filter_columns(&rule.expr, &self.table, &table, old_cols, &next.col_order)
                    .map_err(|err| format!("Cannot keep filter `{}`: {err}", rule.expr))?;
        }
        if let Some(keys) = &mut next.sort_spec {
            for key in keys {
                let physical = resolve_col_ref_to_phys(&key.col, &self.table, old_cols)
                    .ok_or("The existing sort column is unavailable")?;
                if resolve_col_ref_to_phys(&key.col, &table, &next.col_order) != Some(physical) {
                    key.col = if let Some(name) = unique_col_name(&table, physical) {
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
            .push_row_layout(next, (0, self.cursor.1), before, after, label.to_owned());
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
