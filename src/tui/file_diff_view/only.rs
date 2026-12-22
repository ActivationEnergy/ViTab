//! A temporary projection of the live comparison. Table views, filters and
//! export scopes remain untouched. Keep one width per changed column, never
//! a second copy of the rows or a table-sized grid of changed cells.

use super::*;
use crate::file_diff::DiffColumn;
use crate::tui::{chrome::source_label, grid::COL_GAP, review::preview_values, theme::DiffFocus};

#[derive(Default)]
struct Row<'a> {
    cells: [Vec<Cow<'a, str>>; 2],
}

impl<'a> Row<'a> {
    fn read(&mut self, left: &'a App, diff: &'a DiffView, row: usize) {
        let records = diff.paired_records(row);
        for (side, table) in [&left.table, &diff.right.table].into_iter().enumerate() {
            if let Some(record) = records[side] {
                table.row_cells_into(record, &mut self.cells[side]);
            } else {
                self.cells[side].clear();
            }
        }
    }

    fn changed(&self, col: &DiffColumn) -> Option<[Option<&str>; 2]> {
        let a = col.left.and_then(|c| self.cells[0].get(c)).map(AsRef::as_ref);
        let b = col.right.and_then(|c| self.cells[1].get(c)).map(AsRef::as_ref);
        (a != b).then_some([a, b])
    }
}

#[derive(Debug)]
pub(super) struct ChangesOnly {
    pub(super) cursor: usize,
    field: usize,
    columns: Vec<(usize, usize)>,
    top: Cell<usize>,
    pending: Option<char>,
    message: Option<String>,
}

fn headers(left: &App, diff: &DiffView, col: &DiffColumn) -> [String; 2] {
    let apps = [left, &diff.right];
    [0, 1].map(|side| match [col.left, col.right][side] {
        Some(i) => apps[side]
            .table
            .col_name(i)
            .filter(|s| !s.is_empty())
            .map_or_else(
                || format!("${}", i + 1),
                |s| sanitize_single_line(s).into_owned(),
            ),
        None => "−".into(),
    })
}

impl ChangesOnly {
    pub(super) fn clear_prefix(&mut self) {
        self.pending = None;
        self.message = None;
    }

    pub(super) fn new(left: &App, diff: &DiffView, cursor: usize) -> Self {
        let mut row = Row::default();
        let mut widths = vec![0; diff.result.columns.len()];
        let cap = left.max_col_width.max(diff.right.max_col_width).clamp(6, 120);
        // A column belongs in the shared header if any displayed pair differs
        // there. Individual rows still suppress all their equal values.
        for &(pair, _) in &diff.projection.changed {
            row.read(left, diff, pair);
            for (i, col) in diff.result.columns.iter().enumerate() {
                if let Some(values) = row.changed(col) {
                    if widths[i] == 0 {
                        widths[i] = headers(left, diff, col)
                            .iter()
                            .map(|s| s.width())
                            .max()
                            .unwrap_or(0)
                            .clamp(4, cap);
                    }
                    for value in values.into_iter().flatten() {
                        if widths[i] < cap {
                            widths[i] = widths[i].max(value.width().min(cap));
                        }
                    }
                }
            }
        }
        let columns = widths.into_iter().enumerate().filter(|&(_, w)| w > 0).collect();
        let mut view = Self {
            cursor: cursor.min(diff.projection.changed.len().saturating_sub(1)),
            columns,
            field: 0,
            top: Cell::new(0),
            pending: None,
            message: None,
        };
        view.select_field(left, diff, KeyCode::Home);
        view
    }

    pub(super) fn selection(&self, diff: &DiffView) -> Option<(usize, usize)> {
        let pair = diff.projection.changed.get(self.cursor)?.0;
        Some((pair, self.columns.get(self.field)?.0))
    }

    fn select_field(&mut self, left: &App, diff: &DiffView, key: KeyCode) {
        let Some(&(pair, _)) = diff.projection.changed.get(self.cursor) else {
            return;
        };
        let mut row = Row::default();
        row.read(left, diff, pair);
        let mut fields = self
            .columns
            .iter()
            .enumerate()
            .filter_map(|(slot, &(col, _))| row.changed(&diff.result.columns[col]).map(|_| slot));
        let target = match key {
            KeyCode::Left | KeyCode::Char('h') => fields.rfind(|&slot| slot < self.field),
            KeyCode::Right | KeyCode::Char('l') => fields.find(|&slot| slot > self.field),
            KeyCode::End | KeyCode::Char('$') => fields.next_back(),
            KeyCode::Home | KeyCode::Char('0') => fields.next(),
            _ => fields.min_by_key(|slot| slot.abs_diff(self.field)),
        };
        if let Some(slot) = target {
            self.field = slot;
        }
    }

    pub(super) fn summary(&self, diff: &DiffView, tag: &str) -> String {
        if let Some(msg) = &self.message {
            return sanitize_single_line(msg).into_owned();
        }
        let count = diff.projection.changed.len();
        if count == 0 {
            return if !diff.result.metadata_changes.is_empty() {
                "No data row differences · :diffmeta for file metadata · Esc Back".into()
            } else if diff.result.schema_changed() {
                "Column changes only · :diffcolumns · Esc Back".into()
            } else {
                "No differences in view · Esc Back".into()
            };
        }
        format!(
            "{tag} active · Changes only · {}/{} rows · {} columns · Esc Back",
            self.cursor + 1,
            count,
            self.columns.len()
        )
    }
}

fn page_height(areas: [Rect; 2]) -> usize {
    usize::from(areas[0].height.min(areas[1].height).saturating_sub(3)).max(1)
}

impl DiffView {
    pub(super) fn only_key(&mut self, left: &mut App, key: KeyEvent) {
        let mut view = self.only.take().expect("active changes-only comparison");
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let pending = view.pending.take();
        view.message = None;
        let (a, b, _) = self.panes(self.terminal_area.get());
        let page = page_height([a, b]);
        let len = self.projection.changed.len();
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if plain => return,
            KeyCode::Char('c') if ctrl => return,
            KeyCode::Char('w' | 'W') if ctrl => self.window_pending = true,
            KeyCode::F(1) => self.active(left).open_context_help("diffonly"),
            KeyCode::Enter => {
                if let Some((row, field)) = view.selection(self) {
                    self.jump_to_pair(left, row, Some(field));
                }
                return;
            }
            KeyCode::Char('o' | 'p') if plain && pending == Some('d') => {
                self.only = Some(view);
                self.active(left).last_table_edit = None;
                if let Err(error) = self.transfer(left, key.code == KeyCode::Char('p'))
                    && let Some(view) = &mut self.only
                {
                    view.message = Some(error);
                }
                return;
            }
            KeyCode::Char('g') if plain && pending == Some('g') => {
                view.cursor = 0;
                view.select_field(left, self, KeyCode::Home);
            }
            KeyCode::Char(c @ ('g' | 'd' | '[' | ']')) if plain => view.pending = Some(c),
            KeyCode::Char('G') if plain => {
                view.cursor = len.saturating_sub(1);
                view.select_field(left, self, KeyCode::Home);
            }
            KeyCode::Left
            | KeyCode::Right
            | KeyCode::Home
            | KeyCode::End
            | KeyCode::Char('h' | 'l' | '0' | '$')
                if plain =>
            {
                view.select_field(left, self, key.code)
            }
            _ => {
                let delta = match (pending, key.code) {
                    (Some(']'), KeyCode::Char('c')) => Some(1),
                    (Some('['), KeyCode::Char('c')) => Some(-1),
                    _ => vertical_motion(key, page),
                };
                if let Some(delta) = delta {
                    view.cursor = view
                        .cursor
                        .saturating_add_signed(delta)
                        .min(len.saturating_sub(1));
                    if delta.unsigned_abs() > 1 {
                        view.top.set(view.top.get().saturating_add_signed(delta));
                    }
                    view.select_field(left, self, key.code);
                }
            }
        }
        self.only = Some(view);
    }

    pub(super) fn focus_list_field(&mut self, left: &mut App, row: usize, field: usize) {
        let records = self.paired_records(row);
        let column = &self.result.columns[field];
        let mut visible = [false; 2];
        for (side, pane) in [&mut *left, &mut self.right].into_iter().enumerate() {
            if records[side].is_some()
                && let Some(col) = [column.left, column.right][side]
                && let Some(pos) = pane.view().col_order.iter().position(|&c| c == col)
            {
                if pane.view().transposed {
                    pane.cursor.0 = pos;
                } else {
                    pane.cursor.1 = pos;
                }
                pane.clamp_cursor_and_scroll();
                visible[side] = true;
            }
        }
        if !visible[0] && !visible[1] {
            self.active(left).status_msg = Some("Field hidden · press _ to restore columns".into());
        } else if !visible[usize::from(self.active_right)] {
            self.active_right = !self.active_right;
        }
    }
}

impl ChangesOnly {
    pub(super) fn draw(
        &self,
        frame: &mut Frame,
        areas: [Rect; 2],
        left: &App,
        diff: &DiffView,
        theme: Theme,
    ) {
        let apps = [left, &diff.right];
        let height = page_height(areas);
        let rows = &diff.projection.changed;
        let top = self
            .top
            .get()
            .clamp((self.cursor + 1).saturating_sub(height), self.cursor)
            .min(rows.len().saturating_sub(height));
        self.top.set(top);
        let width = areas[0].width.min(areas[1].width);
        let gutter = apps
            .iter()
            .map(|app| super::super::grid::compute_gutter_width(app, app.view().row_indices.len(), width))
            .max()
            .unwrap_or(0);
        let budget = usize::from(width).saturating_sub(gutter);
        let mut start = self.field;
        let mut used = self.columns.get(start).map_or(0, |c| c.1);
        while start > 0 && used + COL_GAP + self.columns[start - 1].1 <= budget {
            start -= 1;
            used += COL_GAP + self.columns[start].1;
        }
        let mut visible = Vec::new();
        let mut remaining = budget;
        for &(field, w) in self.columns.iter().skip(start) {
            if remaining == 0 || (!visible.is_empty() && w > remaining) {
                break;
            }
            visible.push((field, w.min(remaining)));
            remaining = remaining.saturating_sub(w + COL_GAP);
        }

        let active = usize::from(diff.active_right);
        let mut panes: [Vec<Line>; 2] = Default::default();
        let mut header: [Vec<Span>; 2] = Default::default();
        for side in 0..2 {
            let hint = if start > 0 { "‹" } else { " " };
            let marker = if apps[side].show_line_numbers { "#" } else { "" };
            header[side].push(Span::styled(
                pad_to_width(
                    &format!("{marker:>n$} │{hint}", n = gutter.saturating_sub(3)),
                    gutter,
                ),
                theme.base_style().fg(theme.fg_muted),
            ));
        }
        for (slot, &(field, w)) in visible.iter().enumerate() {
            let labels = headers(left, diff, &diff.result.columns[field]);
            for side in 0..2 {
                if slot > 0 {
                    header[side].push(Span::styled(" │ ", theme.base_style().fg(theme.fg_muted)));
                }
                let mut style = theme.diff_axis_style(theme.base_style().add_modifier(Modifier::UNDERLINED));
                if side == active && slot + start == self.field {
                    style = theme.diff_focus_style(style, DiffFocus::Column, true, None);
                }
                header[side].push(Span::styled(pad_to_width(&labels[side], w), style));
            }
        }
        for (side, spans) in header.into_iter().enumerate() {
            panes[side].push(Line::from(spans));
        }
        let mut row = Row::default();
        for (i, &(pair, kind)) in rows.iter().enumerate().skip(top).take(height) {
            row.read(left, diff, pair);
            let records = diff.paired_records(pair);
            let mut lines: [Vec<Span>; 2] = Default::default();
            for side in 0..2 {
                let marker = if let Some(record) = records[side] {
                    let n = diff.projection.positions[side][record].unwrap() + 1;
                    if apps[side].show_line_numbers {
                        format!(
                            "{} {n:>digits$} ┃ ",
                            kind.symbol(),
                            digits = gutter.saturating_sub(5)
                        )
                    } else {
                        format!("{} ┃ ", kind.symbol())
                    }
                } else {
                    "−".into()
                };
                let mut style = theme.diff_axis_style(theme.base_style());
                if i == self.cursor && side == active {
                    style = theme.diff_focus_style(style, DiffFocus::Row, true, None);
                }
                lines[side].push(Span::styled(pad_to_width(&marker, gutter), style));
            }
            for (slot, &(field, w)) in visible.iter().enumerate() {
                let values = row
                    .changed(&diff.result.columns[field])
                    .map(|[a, b]| preview_values(a, b, w));
                for side in 0..2 {
                    if slot > 0 {
                        lines[side].push(Span::styled(" │ ", theme.base_style().fg(theme.fg_muted)));
                    }
                    let mut style = theme.base_style();
                    let text = if let Some(values) = &values
                        && records[side].is_some()
                    {
                        style = theme.diff_field_style(style, side == 1);
                        let focus = match (i == self.cursor, slot + start == self.field) {
                            (true, true) => Some(DiffFocus::Cell),
                            (true, false) => Some(DiffFocus::Row),
                            (false, true) => Some(DiffFocus::Column),
                            _ => None,
                        };
                        if side == active
                            && let Some(focus) = focus
                        {
                            style = theme.diff_focus_style(style, focus, true, Some(side == 1));
                        }
                        &values[side]
                    } else {
                        ""
                    };
                    lines[side].push(Span::styled(pad_to_width(text, w), style));
                }
            }
            for (side, spans) in lines.into_iter().enumerate() {
                panes[side].push(Line::from(spans));
            }
        }
        for (side, lines) in panes.into_iter().enumerate() {
            let area = areas[side];
            if area.height < 4 || area.width < 4 {
                continue;
            }
            let app = apps[side];
            frame.render_widget(
                Paragraph::new(lines).style(theme.base_style()),
                Rect {
                    height: area.height - 2,
                    ..area
                },
            );
            if start + visible.len() < self.columns.len() {
                frame.render_widget(
                    Paragraph::new("›").style(theme.base_style().fg(theme.accent_yellow)),
                    Rect::new(area.right() - 1, area.top(), 1, 1),
                );
            }
            let label = source_label(app);
            let dirty = if app.history.has_unsaved_changes_for_quit() {
                " [+]"
            } else {
                ""
            };
            let status = format!(
                " {}{} │ {} │ {}/{} ",
                if side == 0 { "Left" } else { "Right" },
                dirty,
                sanitize_single_line(&label),
                (self.cursor + 1).min(rows.len()),
                rows.len()
            );
            frame.render_widget(
                Paragraph::new(status).style(theme.base_style().bg(theme.bg_status).add_modifier(
                    if side == active {
                        Modifier::BOLD
                    } else {
                        Modifier::empty()
                    },
                )),
                Rect::new(area.x, area.bottom() - 2, area.width, 1),
            );
            let keys = if side == active {
                " hjkl Move · Enter Jump · Esc Back · F1 Help"
            } else {
                " Ctrl+w w Switch · H/K Layout"
            };
            frame.render_widget(
                Paragraph::new(keys).style(theme.base_style().fg(theme.fg_muted)),
                Rect::new(area.x, area.bottom() - 1, area.width, 1),
            );
        }
    }
}
