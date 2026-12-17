//! Column-specific filter clearing and a picker for restoring hidden fields.

use std::collections::BTreeSet;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Layout, Rect},
    style::{Modifier, Style},
    text::Line,
    widgets::{Clear, Paragraph},
};

use crate::expr::{ColumnFilterScope, filter_scope_for_column};

use super::{
    App, AppAction, Mode, is_delete_prev_word_key, prev_word_boundary,
    theme::Theme,
    widgets::{centered_rect, sanitize_single_line},
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RestoreColumns {
    hidden: Vec<usize>,
    matches: Vec<usize>,
    selected: BTreeSet<usize>,
    cursor: usize,
    query: String,
    pub(super) searching: bool,
    error: Option<String>,
}

impl RestoreColumns {
    fn update_query(&mut self, app: &App) {
        let pattern = self.query.to_lowercase();
        self.matches = self
            .hidden
            .iter()
            .copied()
            .filter(|&col| {
                app.table
                    .col_name(col)
                    .is_some_and(|name| name.to_lowercase().contains(&pattern))
                    || format!("${}", col + 1).contains(&pattern)
            })
            .collect();
        self.cursor = 0;
    }
}

impl App {
    pub(super) fn clear_current_column_filters(&mut self) {
        let Some(col) = self.current_phys_col() else {
            self.status_msg = Some("Choose a column to clear its filters".into());
            return;
        };
        let view = self.view();
        let mut next = view.clone();
        let mut shared = false;
        let previous = next.filter_rules.len();
        let mut rules = std::mem::take(&mut next.filter_rules);
        let mut kept = 0;
        rules.retain(|rule| {
            if next.suspended_filters.get(kept).is_some() {
                kept += 1;
                return true;
            }
            let keep = match filter_scope_for_column(&rule.expr, &self.table, &view.col_order, col) {
                ColumnFilterScope::ColumnOnly => false,
                ColumnFilterScope::Shared => {
                    shared |= rule.enabled;
                    true
                }
                ColumnFilterScope::Other => true,
            };
            if keep {
                kept += 1;
            } else {
                next.suspended_filters.remove_rule(kept);
            }
            keep
        });
        let removed = previous - rules.len();
        let title = self
            .table
            .col_name(col)
            .filter(|name| !name.is_empty())
            .map_or_else(|| format!("Column {}", col + 1), str::to_owned);
        if removed == 0 {
            self.status_msg = Some(if shared {
                format!("{title}: shared filters are still active (F to edit)")
            } else {
                format!("{title}: no column-specific filters")
            });
            return;
        }
        if let Err(error) = next.set_filter_rules_preserving_snapshots(&self.table, rules) {
            self.status_msg = Some(error.to_string());
            return;
        }
        self.push_view(next);
        self.status_msg = Some(if shared {
            format!(
                "{title}: removed {removed} filters; shared filters are still active (u to undo)"
            )
        } else {
            format!("{title}: any value allowed by this column (u to undo)")
        });
    }

    pub(super) fn open_hidden_columns(&mut self) {
        let visible: BTreeSet<_> = self.view().col_order.iter().copied().collect();
        let hidden = (0..self.table.num_cols())
            .filter(|col| !visible.contains(col))
            .collect::<Vec<_>>();
        if hidden.is_empty() {
            self.status_msg = Some("No hidden columns".into());
            return;
        }
        self.mode = Mode::RestoreColumns(RestoreColumns {
            matches: hidden.clone(),
            hidden,
            selected: BTreeSet::new(),
            cursor: 0,
            query: String::new(),
            searching: false,
            error: None,
        });
    }

    pub(super) fn handle_restore_columns(&mut self, key: KeyEvent) -> AppAction {
        let Mode::RestoreColumns(mut picker) = std::mem::replace(&mut self.mode, Mode::Normal)
        else {
            return AppAction::Continue;
        };
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        picker.error = None;
        match key.code {
            KeyCode::Esc if picker.searching => picker.searching = false,
            KeyCode::Esc => return AppAction::Continue,
            KeyCode::Char('q') if plain && !picker.searching => return AppAction::Continue,
            KeyCode::Enter if plain && picker.searching => picker.searching = false,
            KeyCode::Enter if plain => {
                let choice: Vec<_> = if picker.selected.is_empty() {
                    picker
                        .matches
                        .get(picker.cursor)
                        .copied()
                        .into_iter()
                        .collect()
                } else {
                    picker.selected.iter().copied().collect()
                };
                if choice.is_empty() {
                    picker.error = Some("No matching hidden columns".into());
                } else {
                    let count = choice.len();
                    let mut next = self.view().clone();
                    let order = self.history.restored_column_order(&choice);
                    let first_restored = order.iter().position(|col| choice.contains(col)).unwrap_or(0);
                    match next.apply_col_order(&self.table, order) {
                        Ok(()) => {
                            self.push_view(next);
                            if !self.view().transposed {
                                self.cursor.1 = first_restored;
                            }
                            self.clamp_cursor_and_scroll();
                            self.history.set_current_cursor(self.cursor);
                            self.status_msg =
                                Some(format!("Restored {count} column(s) (u to undo)"));
                            return AppAction::Continue;
                        }
                        Err(err) => picker.error = Some(err.to_string()),
                    }
                }
            }
            KeyCode::Up | KeyCode::Down if plain => {
                if key.code == KeyCode::Up {
                    picker.cursor = picker.cursor.saturating_sub(1);
                } else {
                    picker.cursor = (picker.cursor + 1).min(picker.matches.len().saturating_sub(1));
                }
            }
            KeyCode::Tab | KeyCode::Right if plain && picker.searching => {
                if let Some(&col) = picker.matches.get(picker.cursor) {
                    picker.query = self
                        .table
                        .col_name(col)
                        .filter(|s| {
                            !picker.query.starts_with('$')
                                && !s.is_empty()
                                && !s.chars().any(char::is_control)
                        })
                        .map_or_else(|| format!("{}{}", '$', col + 1), str::to_owned);
                    picker.update_query(self);
                    picker.cursor = picker.matches.iter().position(|&i| i == col).unwrap_or(0);
                }
            }
            KeyCode::Backspace if picker.searching => {
                picker.query.pop();
                picker.update_query(self);
            }
            _ if picker.searching && is_delete_prev_word_key(key) => {
                picker
                    .query
                    .truncate(prev_word_boundary(&picker.query, picker.query.len()));
                picker.update_query(self);
            }
            KeyCode::Char(ch) if plain && picker.searching => {
                picker.query.push(ch);
                picker.update_query(self);
            }
            KeyCode::Char('/') if plain => picker.searching = true,
            KeyCode::Char('k') if plain => picker.cursor = picker.cursor.saturating_sub(1),
            KeyCode::Char('j') if plain => {
                picker.cursor = (picker.cursor + 1).min(picker.matches.len().saturating_sub(1));
            }
            KeyCode::Char(' ') if plain => {
                if let Some(&col) = picker.matches.get(picker.cursor)
                    && !picker.selected.remove(&col)
                {
                    picker.selected.insert(col);
                }
            }
            _ => {}
        }
        self.mode = Mode::RestoreColumns(picker);
        AppAction::Continue
    }
}

pub(super) fn draw_restore_columns(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    picker: &RestoreColumns,
    theme: Theme,
) {
    let modal = centered_rect(68, 68, area);
    frame.render_widget(Clear, modal);
    let block = theme.modal_block(
        format!(
            " Restore hidden columns · {} selected ",
            picker.selected.len()
        ),
        theme.accent_cyan,
    );
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    let panels = Layout::vertical([
        Constraint::Length(1),
        Constraint::Min(1),
        Constraint::Length(1),
    ])
    .split(inner);
    let status = if picker.searching {
        format!("/{}▏", sanitize_single_line(&picker.query))
    } else if picker.query.is_empty() {
        format!("{} hidden columns", picker.hidden.len())
    } else {
        format!(
            "{} matching /{}",
            picker.matches.len(),
            sanitize_single_line(&picker.query)
        )
    };
    frame.render_widget(Paragraph::new(status), panels[0]);
    let height = panels[1].height as usize;
    let offset = picker
        .cursor
        .saturating_sub(height / 2)
        .min(picker.matches.len().saturating_sub(height));
    let lines: Vec<_> = picker
        .matches
        .iter()
        .enumerate()
        .skip(offset)
        .take(height)
        .map(|(i, &col)| {
            let mark = if picker.selected.contains(&col) {
                "x"
            } else {
                " "
            };
            let selected = if i == picker.cursor { ">" } else { " " };
            let name = sanitize_single_line(app.table.col_name(col).unwrap_or(""));
            let line = format!("{selected} [{mark}] ${}  {name}", col + 1);
            let style = if i == picker.cursor {
                Style::default()
                    .bg(theme.bg_modal_selected)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            Line::styled(line, style)
        })
        .collect();
    frame.render_widget(Paragraph::new(lines), panels[1]);
    let footer = picker.error.as_deref().unwrap_or(if picker.searching && picker.matches.is_empty() {
        "No matches · Edit query · Esc List · F1 Help"
    } else if picker.searching {
        "Tab/→ Complete · ↑↓ Pick · Enter/Esc List"
    } else {
        "↑/↓ Move · Space Select · Enter Restore · / Find · q/Esc Cancel"
    });
    frame.render_widget(Paragraph::new(sanitize_single_line(footer)), panels[2]);
}
