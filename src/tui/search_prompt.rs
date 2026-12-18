//! Keyboard focus, completion candidates, and layout for the live search prompt.

use std::collections::HashMap;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use super::filter_cut_view::horizontal_cursor_window;
use super::theme::Theme;
use super::widgets::{sanitize_single_line, truncate_to_width};
use super::{App, Mode, SearchScope, SearchState, visible_cell_of};

const SCOPES: [SearchScope; 3] = [
    SearchScope::CurrentCol,
    SearchScope::AllVisibleCols,
    SearchScope::WholeRow,
];
const POPUP_BASE_ROWS: u16 = 6; // Two borders, scope, input, match summary, and key hints.
const MAX_LIST_ROWS: u16 = 5;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) enum Focus {
    #[default]
    Input,
    InputAfterResize,
    Scope(usize),
    Recent(usize),
    Completion {
        items: Vec<Suggestion>,
        selected: usize,
    },
}

impl Focus {
    pub(super) fn is_input(&self) -> bool {
        matches!(self, Self::Input | Self::InputAfterResize)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Suggestion {
    value: String,
    query: String,
    count: usize,
}

#[derive(Debug)]
pub(super) struct RenderedGhost {
    revision: u64,
    width: u16,
    query: String,
}

#[derive(Clone, Copy)]
struct SearchLayout {
    prompt_width: u16,
    popup_width: u16,
    list_rows: u16,
}

impl SearchLayout {
    fn new(width: u16, table_height: u16) -> Self {
        let popup_width = if width >= 20 && table_height >= POPUP_BASE_ROWS {
            width.min(94)
        } else {
            0
        };
        Self {
            prompt_width: if popup_width == 0 {
                width
            } else {
                popup_width - 2
            },
            popup_width,
            list_rows: if popup_width == 0 {
                0
            } else {
                (table_height - POPUP_BASE_ROWS).min(MAX_LIST_ROWS)
            },
        }
    }

    fn supports(self, focus: &Focus) -> bool {
        match focus {
            Focus::Input | Focus::InputAfterResize => true,
            Focus::Scope(_) => self.popup_width > 0,
            Focus::Recent(_) | Focus::Completion { .. } => self.list_rows > 0,
        }
    }
}

impl App {
    fn search_layout(&self) -> SearchLayout {
        let height = self.last_term_h.get();
        let bars = if height >= 5 && super::chrome::has_query_bar(self) {
            3
        } else {
            2
        };
        SearchLayout::new(self.last_term_w.get(), height.saturating_sub(bars))
    }

    pub(super) fn fit_search_focus(&mut self) {
        if !matches!(&self.mode, Mode::Search(state) if !state.focus.is_input()) {
            return;
        }
        let layout = self.search_layout();
        if let Mode::Search(state) = &mut self.mode
            && !layout.supports(&state.focus)
        {
            state.focus = Focus::InputAfterResize;
            self.rendered_search_ghost.get_mut().take();
        }
    }

    pub(super) fn search_frame_drawn(&mut self) {
        if self.last_term_w.get() >= 4
            && self.last_term_h.get() >= 4
            && let Mode::Search(state) = &mut self.mode
            && state.focus == Focus::InputAfterResize
        {
            state.focus = Focus::Input;
        }
    }

    /// Consumes keys from a picker before they can reach search or filter submission.
    pub(super) fn handle_search_focus(&mut self, state: &mut SearchState, key: KeyEvent) -> bool {
        let layout = self.search_layout();
        let focus = std::mem::take(&mut state.focus);
        if !layout.supports(&focus) {
            self.rendered_search_ghost.get_mut().take();
            // This event belonged to a picker that no longer fits. In particular,
            // its Enter must not become a search submission when the picker folds.
            return true;
        }
        let plain = key.modifiers.is_empty();
        let history_prev =
            key.modifiers == KeyModifiers::CONTROL && matches!(key.code, KeyCode::Char('p' | 'P'));
        let history_next =
            key.modifiers == KeyModifiers::CONTROL && matches!(key.code, KeyCode::Char('n' | 'N'));
        if focus == Focus::InputAfterResize
            && (key.code == KeyCode::Enter
                || (key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('s' | 'S' | 'x' | 'X' | 'f' | 'F'))))
        {
            return true;
        }
        match focus {
            Focus::Input | Focus::InputAfterResize => match key.code {
                KeyCode::Up if plain => {
                    if layout.popup_width > 0 {
                        let selected = SCOPES
                            .iter()
                            .position(|&scope| scope == state.scope)
                            .unwrap();
                        state.focus = Focus::Scope(selected);
                    }
                }
                KeyCode::Down if plain => self.open_recent(state, layout),
                _ if history_prev => self.open_recent(state, layout),
                _ if history_next => {}
                KeyCode::Tab | KeyCode::BackTab if plain => {
                    let items = self.search_suggestions_at_cursor(state);
                    if let [item] = items.as_slice() {
                        self.replace_search_query(state, item.query.clone());
                    } else if items.len() > 1 && layout.list_rows > 0 {
                        let selected = if key.code == KeyCode::BackTab {
                            items.len() - 1
                        } else {
                            0
                        };
                        state.focus = Focus::Completion { items, selected };
                    }
                }
                KeyCode::Right if plain && state.cursor == state.query.len() => {
                    let ghost = self.rendered_search_ghost.get_mut().take();
                    if let Some(ghost) = ghost
                        && (ghost.revision, ghost.width)
                            == (state.preview_revision, layout.prompt_width)
                    {
                        self.replace_search_query(state, ghost.query);
                    }
                }
                _ => return false,
            },
            Focus::Scope(selected) => match key.code {
                KeyCode::Left => state.focus = Focus::Scope(selected.saturating_sub(1)),
                KeyCode::Right => state.focus = Focus::Scope((selected + 1).min(SCOPES.len() - 1)),
                KeyCode::Enter | KeyCode::Down => {
                    let scope = SCOPES[selected];
                    if scope != state.scope {
                        state.scope = scope;
                        self.update_search_preview(state);
                    }
                }
                KeyCode::Esc => {}
                _ => state.focus = Focus::Scope(selected),
            },
            Focus::Recent(selected) => match key.code {
                KeyCode::Up if selected == 0 => {}
                KeyCode::Up => state.focus = Focus::Recent(selected - 1),
                KeyCode::Down => {
                    state.focus =
                        Focus::Recent((selected + 1).min(state.history.len().saturating_sub(1)))
                }
                KeyCode::Enter => {
                    if let Some(query) = state.history.iter().rev().nth(selected).cloned() {
                        self.replace_search_query(state, query);
                    }
                }
                KeyCode::Esc => {}
                _ if history_prev => {
                    state.focus =
                        Focus::Recent((selected + 1).min(state.history.len().saturating_sub(1)))
                }
                _ if history_next && selected > 0 => state.focus = Focus::Recent(selected - 1),
                _ if history_next => {}
                _ => state.focus = Focus::Recent(selected),
            },
            Focus::Completion { items, selected } => {
                let next = match key.code {
                    KeyCode::Down => (selected + 1).min(items.len() - 1),
                    KeyCode::Up => selected.saturating_sub(1),
                    KeyCode::Tab => (selected + 1) % items.len(),
                    KeyCode::BackTab => (selected + items.len() - 1) % items.len(),
                    KeyCode::Enter => {
                        self.replace_search_query(state, items[selected].query.clone());
                        return true;
                    }
                    KeyCode::Esc => return true,
                    _ => selected,
                };
                state.focus = Focus::Completion {
                    items,
                    selected: next,
                };
            }
        }
        self.rendered_search_ghost.get_mut().take();
        true
    }

    fn open_recent(&self, state: &mut SearchState, layout: SearchLayout) {
        if layout.list_rows > 0 && !state.history.is_empty() {
            state.focus = Focus::Recent(0);
        }
    }

    fn replace_search_query(&mut self, state: &mut SearchState, query: String) {
        state.cursor = query.len();
        if state.query != query {
            state.query = query;
            self.update_search_preview(state);
        }
    }

    fn search_column_values(&self, state: &SearchState) -> Vec<(String, usize)> {
        let view = self.view();
        if !view.transposed {
            return view
                .col_order
                .get(state.origin.1)
                .map(|&physical| self.cached_col_values(physical, false))
                .unwrap_or_default();
        }

        let (vis_rows, vis_cols) = self.visible_dims();
        let col = state.origin.1;
        if col >= vis_cols {
            return Vec::new();
        }
        if let Some((epoch, cached_col, ref values)) =
            self.ex_live_caches.borrow().transposed_col_top_values
            && (epoch, cached_col) == (self.view_epoch, col)
        {
            return values.clone();
        }
        let mut counts = HashMap::new();
        for row in 0..vis_rows.min(500) {
            let value = visible_cell_of(&self.table, view, row, col);
            if !self.table.is_na(&value) {
                *counts.entry(value.into_owned()).or_insert(0) += 1;
            }
        }
        let mut values: Vec<_> = counts.into_iter().collect();
        values.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        values.truncate(24);
        self.ex_live_caches.borrow_mut().transposed_col_top_values =
            Some((self.view_epoch, col, values.clone()));
        values
    }

    fn search_suggestions(&self, state: &SearchState) -> Vec<Suggestion> {
        let needle = state.query.to_lowercase();
        self.search_column_values(state)
            .into_iter()
            .filter_map(|(value, count)| {
                let query = if state.options.literal {
                    value.clone()
                } else {
                    regex::escape(&value)
                };
                (query != state.query
                    && (value.to_lowercase().contains(&needle)
                        || query.to_lowercase().contains(&needle)))
                .then_some(Suggestion {
                    value,
                    query,
                    count,
                })
            })
            .collect()
    }

    fn search_suggestions_at_cursor(&self, state: &SearchState) -> Vec<Suggestion> {
        if state.cursor == state.query.len() {
            return self.search_suggestions(state);
        }
        let mut prefix = state.clone();
        prefix.query.truncate(prefix.cursor);
        let suffix = &state.query[state.cursor..];
        let mut items = self.search_suggestions(&prefix);
        items.retain(|item| item.query.ends_with(suffix) && item.query != state.query);
        items
    }

    fn search_ghost(&self, state: &SearchState) -> Option<String> {
        if state.query.is_empty() || state.cursor != state.query.len() {
            return None;
        }
        let extends = |candidate: &str| {
            candidate.len() > state.query.len() && candidate.starts_with(&state.query)
        };
        state
            .history
            .iter()
            .rev()
            .find(|item| extends(item))
            .cloned()
            .or_else(|| {
                self.search_suggestions(state)
                    .into_iter()
                    .map(|item| item.query)
                    .find(|query| extends(query))
            })
    }
}

pub(super) fn draw_input(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    state: &SearchState,
    theme: Theme,
) {
    let focused = state.focus.is_input() || !app.search_layout().supports(&state.focus);
    let width = area.width as usize;
    let mut cur = state.cursor.min(state.query.len());
    while !state.query.is_char_boundary(cur) {
        cur -= 1;
    }
    let (start, end, left, right) =
        horizontal_cursor_window(&state.query, cur, width.saturating_sub(1));
    let before = sanitize_single_line(&state.query[start..cur]);
    let used = 1 + usize::from(left) + before.width();
    let mut spans = vec![Span::styled(
        if state.forward { "/" } else { "?" },
        Style::default().fg(theme.accent_yellow),
    )];
    if left {
        spans.push(Span::styled("‹", Style::default().fg(theme.accent_yellow)));
    }
    let query_style = if !state.options.literal && !state.query.is_empty()
        && app.cached_search_matcher(&state.query, false, state.options).is_literal_fallback()
    {
        Style::default().fg(theme.accent_yellow).add_modifier(Modifier::UNDERLINED)
    } else {
        Style::default()
    };
    spans.push(Span::styled(before.into_owned(), query_style));
    spans.push(Span::styled(
        sanitize_single_line(&state.query[cur..end]).into_owned(), query_style,
    ));
    if focused {
        frame.set_cursor_position((area.x + used.min(width.saturating_sub(1)) as u16, area.y));
    }
    if focused && !right && cur == state.query.len() && width > used {
        let remaining = width - used - 1;
        spans.push(Span::styled("█", Style::default().fg(theme.accent_yellow)));
        if let Some(query) = app.search_ghost(state) {
            let suffix = sanitize_single_line(&query[cur..]);
            if (1..=remaining).contains(&suffix.width()) {
                spans.push(Span::styled(
                    suffix.into_owned(),
                    Style::default()
                        .fg(theme.fg_muted)
                        .add_modifier(Modifier::DIM),
                ));
                *app.rendered_search_ghost.borrow_mut() = Some(RenderedGhost {
                    revision: state.preview_revision,
                    width: area.width,
                    query,
                });
            }
        } else if state.query.is_empty() {
            spans.push(Span::styled(
                truncate_to_width(" type regex or value…", remaining),
                Style::default().fg(theme.fg_muted),
            ));
        }
    }
    if right {
        spans.push(Span::styled("›", Style::default().fg(theme.accent_yellow)));
    }
    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(theme.base_style()),
        area,
    );
}

pub(super) fn draw_popup(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    state: &SearchState,
    theme: Theme,
) -> bool {
    let layout = SearchLayout::new(area.width, area.height);
    if layout.popup_width == 0 {
        return false;
    }
    let mut list = list_lines(
        state,
        layout.list_rows as usize,
        layout.prompt_width as usize,
        theme,
    );
    let height = POPUP_BASE_ROWS + list.len() as u16;
    let popup = Rect::new(area.x, area.bottom() - height, layout.popup_width, height);
    let title = if state.forward {
        " Search (/) "
    } else {
        " Search (?) "
    };
    let block = theme.modal_block(title, theme.accent_yellow);
    let inner = block.inner(popup);
    frame.render_widget(Clear, popup);
    frame.render_widget(block, popup);

    let row = |offset| Rect::new(inner.x, inner.y + offset, inner.width, 1);
    frame.render_widget(
        Paragraph::new(scope_line(state, inner.width, app.view().transposed, theme)),
        row(0),
    );
    draw_input(frame, row(1), app, state, theme);
    frame.render_widget(Paragraph::new(match_line(app, state, theme)), row(2));
    for (offset, line) in list.drain(..).enumerate() {
        frame.render_widget(Paragraph::new(line), row(3 + offset as u16));
    }
    let hint = match (&state.focus, inner.width >= 57) {
        (Focus::Input | Focus::InputAfterResize, _)
            if app.view().transposed && state.scope == SearchScope::CurrentCol =>
        {
            "↑:scope  Enter:jump  :transpose then search a field to filter"
        }
        (Focus::Input | Focus::InputAfterResize, false) if layout.list_rows > 0 => {
            "↑ ↓ Tab Enter Esc"
        }
        (Focus::Input | Focus::InputAfterResize, _) if layout.list_rows > 0 => {
            "↑:scope  ↓:recent  Tab:complete  Enter:jump  Ctrl+s:keep  Ctrl+x:exclude  Ctrl+f:filter  Esc"
        }
        (Focus::Input | Focus::InputAfterResize, _) => "↑:scope Enter Esc",
        (Focus::Scope(_), false) => "←/→ Enter/↓ Esc",
        (Focus::Scope(_), true) => "←/→:choose scope  Enter/↓:confirm  Esc:back",
        (Focus::Recent(_), false) => "↑/↓ Enter Esc",
        (Focus::Recent(_), true) => "Recent  ↑/↓:choose  Enter:recall  Esc:back",
        (Focus::Completion { .. }, false) => "↑/↓ Tab Enter Esc",
        (Focus::Completion { .. }, true) => "Values  ↑/↓ or Tab:choose  Enter:insert  Esc:back",
    };
    frame.render_widget(
        Paragraph::new(hint).style(Style::default().fg(theme.accent_cyan)),
        row(inner.height - 1),
    );
    true
}

fn scope_line(state: &SearchState, width: u16, transposed: bool, theme: Theme) -> Line<'static> {
    let selected = if let Focus::Scope(index) = state.focus {
        Some(SCOPES[index])
    } else {
        None
    };
    let compact = width < 62;
    let labels = if compact {
        ["Col", "All", if transposed { "Record" } else { "Row" }]
    } else {
        [
            "Current Col",
            "Cells + Header + Meta",
            if transposed {
                "Whole Record"
            } else {
                "Whole Row"
            },
        ]
    };
    if width < 26 {
        let label = SCOPES
            .iter()
            .zip(labels)
            .find_map(|(&scope, label)| (scope == selected.unwrap_or(state.scope)).then_some(label))
            .unwrap();
        return Line::from(if selected.is_some() {
            format!("Choose: {label}")
        } else {
            format!("Scope: {label}")
        });
    }
    let mut spans = vec![Span::raw("Scope: ")];
    for (scope, label) in SCOPES.into_iter().zip(labels) {
        let label = format!("{}{} ", if scope == state.scope { "*" } else { "" }, label);
        let style = if selected == Some(scope) {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else if scope == state.scope {
            Style::default()
                .fg(theme.accent_yellow)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(theme.fg_muted)
        };
        spans.push(Span::styled(label, style));
    }
    if selected.is_none() && !compact {
        spans.push(Span::styled(
            " ↑:choose",
            Style::default().fg(theme.fg_muted),
        ));
    }
    Line::from(spans)
}

fn match_line(app: &App, state: &SearchState, theme: Theme) -> Line<'static> {
    if state.query.is_empty() {
        let mode = if state.options.literal {
            "literal"
        } else {
            "regex"
        };
        return Line::from(Span::styled(
            format!("{mode}, {}", state.options.label()),
            Style::default().fg(theme.fg_muted),
        ));
    }
    let unit = if state.scope == SearchScope::WholeRow {
        "Matching rows"
    } else {
        "Matches"
    };
    let count = if state.preview_pending {
        "…".into()
    } else if state.match_rank > 0 {
        format!("[{}/{}]", state.match_rank, state.match_count)
    } else {
        state.match_count.to_string()
    };
    let fallback = !state.options.literal
        && app
            .cached_search_matcher(&state.query, false, state.options)
            .is_literal_fallback();
    let kind = if fallback {
        "literal fallback — invalid regex".into()
    } else {
        format!(
            "{}, {}",
            if state.options.literal {
                "literal"
            } else {
                "regex"
            },
            state.options.label()
        )
    };
    let mut spans = vec![
        Span::raw(format!("{unit}: ")),
        Span::styled(
            count,
            Style::default().fg(if state.preview_pending || state.match_count == 0 {
                theme.fg_muted
            } else {
                theme.accent_green
            }),
        ),
        Span::styled(
            format!("  ({kind})"),
            Style::default().fg(if fallback {
                theme.accent_yellow
            } else {
                theme.fg_muted
            }),
        ),
    ];
    if let Some(hit) = state.preview.and_then(|p| p.hit) {
        let label = match hit {
            super::SearchHit::Header(col) => Some(format!("Header {}", col + 1)),
            super::SearchHit::Meta(line) => Some(format!("Meta {}", line + 1)),
            super::SearchHit::Cell(_) => None,
        };
        if let Some(label) = label {
            spans.insert(2, Span::styled(format!("  {label}"), Style::default().fg(theme.accent_cyan)));
        }
    }
    if state.scope == SearchScope::AllVisibleCols
        && state.match_count == 0
        && !state.preview_pending
        && state.focus.is_input()
    {
        let label = if app.view().transposed {
            "whole record"
        } else {
            "whole row"
        };
        spans.push(Span::styled(
            format!("  ↑ → Enter: {label}"),
            Style::default().fg(theme.accent_cyan),
        ));
    }
    if app.rendered_search_ghost.borrow().is_some() {
        spans.push(Span::styled(
            "  →:accept",
            Style::default().fg(theme.accent_cyan),
        ));
    }
    Line::from(spans)
}

fn list_lines(state: &SearchState, rows: usize, width: usize, theme: Theme) -> Vec<Line<'static>> {
    if rows == 0 {
        return Vec::new();
    }
    let (title, len, selected) = match &state.focus {
        Focus::Completion { items, selected } => ("Column values", items.len(), Some(*selected)),
        Focus::Recent(selected) => ("Recent", state.history.len(), Some(*selected)),
        _ => ("Recent", state.history.len(), None),
    };
    if len == 0 {
        return Vec::new();
    }
    let mut lines = Vec::new();
    if rows > 1 {
        lines.push(Line::from(Span::styled(
            title,
            Style::default().fg(theme.fg_muted),
        )));
    }
    let available = rows - lines.len();
    let start =
        super::widgets::effective_list_offset(selected.unwrap_or_default(), 0, len, available);
    for index in start..(start + available).min(len) {
        let label = if let Focus::Completion { items, .. } = &state.focus {
            let item = &items[index];
            format!(
                "{}  [{} rows]",
                sanitize_single_line(&item.value),
                item.count
            )
        } else {
            sanitize_single_line(&state.history[len - 1 - index]).into_owned()
        };
        let active = selected == Some(index);
        let style = if active {
            Style::default().add_modifier(Modifier::REVERSED | Modifier::BOLD)
        } else {
            Style::default().fg(theme.fg_secondary)
        };
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                &format!("{} {label}", if active { ">" } else { " " }),
                width,
            ),
            style,
        )));
    }
    lines
}
