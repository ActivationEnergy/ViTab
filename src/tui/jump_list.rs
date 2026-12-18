use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use super::{App, Mode, TableFocus};
use crate::table::{DataTable, RowCoordinates};

const MAX_JUMPS: usize = 100;

#[derive(Debug, PartialEq, Eq)]
enum JumpColumn {
    Base(usize),
    Derived(String),
}

#[derive(Debug, PartialEq, Eq)]
pub(super) struct JumpPosition {
    row: Option<u32>,
    column: JumpColumn,
    occurrence: usize,
    focus: TableFocus,
    detail: Option<JumpDetail>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum JumpDetail {
    Field {
        cursor: usize,
        hide_na: bool,
        expand_kv: bool,
    },
    Definition(String),
    MetaLine(MetaLine),
}

// A view change can leave the same comments intact. Track their identity
// without retaining a second copy of potentially long metadata lines.
#[derive(Debug, Clone)]
struct MetaLine {
    source: std::sync::Weak<[String]>,
    index: usize,
}

impl PartialEq for MetaLine {
    fn eq(&self, other: &Self) -> bool {
        self.index == other.index && self.source.ptr_eq(&other.source)
    }
}

impl Eq for MetaLine {}

impl MetaLine {
    fn capture(app: &App) -> Option<Self> {
        let index = match &app.mode {
            Mode::Search(s) => s.origin_meta?,
            _ => app.focused_meta_line()?,
        };
        Some(Self { source: std::sync::Arc::downgrade(app.table.displayed_metadata()), index })
    }

    fn still_present(&self, app: &App) -> bool {
        self.source.ptr_eq(&std::sync::Arc::downgrade(app.table.displayed_metadata()))
    }
}

impl JumpPosition {
    fn capture(app: &App, cursor: (usize, usize), focus: TableFocus) -> Option<Self> {
        let view = app.view();
        let (row, col) = if view.transposed {
            (
                cursor
                    .1
                    .checked_sub(usize::from(app.table.headers().is_some())),
                cursor.0,
            )
        } else {
            (Some(cursor.0), cursor.1)
        };
        // Transpose draws the header as grid column zero. Store its logical
        // focus so a later jump can restore it in either orientation.
        let focus = if view.transposed && row.is_none() && focus == TableFocus::Data {
            TableFocus::Header
        } else {
            focus
        };
        let row = if focus == TableFocus::Data {
            Some(*view.row_indices.get(row?)?)
        } else {
            None
        };
        let physical = *view.col_order.get(col)?;
        let column = if physical < app.table.base_num_cols() {
            JumpColumn::Base(physical)
        } else {
            JumpColumn::Derived(app.table.col_name(physical)?.to_owned())
        };
        let occurrence = view.col_order[..col]
            .iter()
            .filter(|&&c| c == physical)
            .count();
        Some(Self {
            row,
            column,
            occurrence,
            focus,
            detail: match &app.mode {
                _ if focus == TableFocus::MetaBanner => MetaLine::capture(app).map(JumpDetail::MetaLine),
                Mode::RowDetail(d) => Some(JumpDetail::Field {
                    cursor: d.cursor,
                    hide_na: d.hide_na,
                    expand_kv: d.expand_kv,
                }),
                Mode::MetaDetail(d) if app.table.bio_format() == crate::table::BioFormat::Vcf => d
                    .entries
                    .get(d.cursor)
                    .map(|entry| JumpDetail::Definition(entry.raw.clone())),
                _ => None,
            },
        })
    }

    fn visible_cursor(&self, app: &App) -> Option<(usize, usize)> {
        let view = app.view();
        if let Some(JumpDetail::MetaLine(line)) = &self.detail {
            if !line.still_present(app) {
                return None;
            }
            // Comments belong to the file, not to the field under the cursor
            // when the match was found. The banner always occupies row zero.
            if view.transposed {
                return Some((0, app.cursor.1));
            }
        }
        let row = match self.row {
            Some(id) => view.row_indices.iter().position(|&visible| visible == id)?,
            None => 0,
        };
        let mut matching_columns = view
            .col_order
            .iter()
            .enumerate()
            .filter(|&(_, &visible)| match &self.column {
                JumpColumn::Base(physical) => visible == *physical,
                JumpColumn::Derived(name) => {
                    visible >= app.table.base_num_cols()
                        && app.table.col_name(visible) == Some(name.as_str())
                }
            })
            .map(|(column, _)| column);
        let Some(first) = matching_columns.next() else {
            return matches!(self.detail, Some(JumpDetail::MetaLine(_))).then_some((0, app.cursor.1));
        };
        let column = if self.occurrence == 0 {
            first
        } else {
            matching_columns.nth(self.occurrence - 1).unwrap_or(first)
        };
        Some(if view.transposed && self.focus == TableFocus::Header {
            (column, 0)
        } else if view.transposed {
            (column, row + usize::from(app.table.headers().is_some()))
        } else {
            (row, column)
        })
    }
}

#[derive(Debug, Default)]
pub(super) struct JumpList {
    coordinates: Option<RowCoordinates>,
    entries: Vec<JumpPosition>,
    // The live cursor is outside the list until the first backward jump saves it.
    index: Option<usize>,
}

impl JumpList {
    pub(super) fn discard_forward(&mut self) {
        if let Some(index) = self.index.take() {
            self.entries.truncate(index);
        }
    }

    fn sync(&mut self, table: &DataTable) {
        if !self
            .coordinates
            .as_ref()
            .is_some_and(|coordinates| table.matches_row_coordinates(coordinates))
        {
            self.entries.clear();
            self.index = None;
            self.coordinates = Some(table.row_coordinates());
        }
    }
}

pub(super) fn history_direction(key: KeyEvent) -> Option<bool> {
    if key.code == KeyCode::Tab && key.modifiers.is_empty() {
        return Some(true);
    }
    if key.modifiers.contains(KeyModifiers::CONTROL) && !key.modifiers.contains(KeyModifiers::ALT) {
        match key.code {
            KeyCode::Char('o' | 'O') => return Some(false),
            KeyCode::Char('i' | 'I') => return Some(true),
            _ => {}
        }
    }
    None
}

impl App {
    pub(super) fn jump_position(&self) -> Option<JumpPosition> {
        JumpPosition::capture(self, self.cursor, self.table_focus)
    }

    pub(super) fn jump_origin_for_key(&self, key: KeyEvent) -> Option<JumpPosition> {
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match &self.mode {
            Mode::Normal if plain => match (self.pending_key, key.code) {
                (None, KeyCode::Char('G' | 'n' | 'N' | '*' | '#'))
                | (Some('g'), KeyCode::Char('g' | 'd'))
                | (Some('[' | ']'), KeyCode::Char('m')) => self.jump_position(),
                _ => None,
            },
            Mode::RowDetail(d) if d.pending_g && plain && key.code == KeyCode::Char('d') => {
                self.jump_position()
            }
            Mode::Search(state) if key.code == KeyCode::Enter && !state.query.is_empty() => {
                JumpPosition::capture(self, state.origin, state.origin_focus)
            }
            Mode::Command(state) if key.code == KeyCode::Enter && !state.history_search => {
                let target = state.input.trim();
                (!target.is_empty() && target.bytes().all(|byte| byte.is_ascii_digit()))
                    .then(|| self.jump_position())
                    .flatten()
            }
            Mode::ColJump(_) if key.code == KeyCode::Enter => self.jump_position(),
            _ => None,
        }
    }

    pub(super) fn record_jump(&mut self, origin: Option<JumpPosition>) {
        let Some(origin) = origin else {
            return;
        };
        if self.jump_position().is_none_or(|current| current == origin) {
            return;
        }
        self.jump_list.sync(&self.table);
        self.files.branch();
        let history = &mut self.jump_list;
        history.discard_forward();
        history.entries.retain(|entry| *entry != origin);
        if history.entries.len() >= MAX_JUMPS {
            history.entries.remove(0);
        }
        history.entries.push(origin);
    }

    pub(super) fn go_to_jump(&mut self, forward: bool) {
        let count = self.take_count().unwrap_or(1);
        self.clear_prefixes();
        for step in 0..count {
            if !self.jump_within_table(forward) && !self.jump_file(forward) {
                if step == 0 {
                    self.status_msg = Some(
                        if forward {
                            "No later jump"
                        } else {
                            "No earlier jump"
                        }
                        .into(),
                    );
                }
                break;
            }
        }
    }

    fn jump_within_table(&mut self, forward: bool) -> bool {
        self.jump_list.sync(&self.table);
        let history = &self.jump_list;
        let index = history.index.unwrap_or(history.entries.len());
        let resolve = |(index, entry): (usize, &JumpPosition)| {
            entry
                .visible_cursor(self)
                .map(|cursor| (index, cursor, entry.focus, entry.detail.clone()))
        };
        let target = if forward {
            history
                .entries
                .iter()
                .enumerate()
                .skip(index.saturating_add(1))
                .find_map(resolve)
        } else {
            history.entries[..index]
                .iter()
                .enumerate()
                .rev()
                .find_map(resolve)
        };
        let Some((index, cursor, focus, detail)) = target else {
            return false;
        };
        if self.jump_list.index.is_none()
            && let Some(current) = self.jump_position()
        {
            self.jump_list.entries.push(current);
        }
        self.jump_list.index = Some(index);
        self.cursor = cursor;
        self.table_focus = focus;
        self.search_meta_line = match &detail {
            Some(JumpDetail::MetaLine(line)) => Some((self.view_epoch, line.index)),
            _ => None,
        };
        self.clamp_cursor_and_scroll();
        self.status_msg = None;
        self.mode = Mode::Normal;
        match detail {
            Some(JumpDetail::Field {
                cursor,
                hide_na,
                expand_kv,
            }) => {
                self.open_row_detail();
                let height = self.list_viewport_rows();
                if let Mode::RowDetail(state) = &mut self.mode {
                    state.hide_na = hide_na;
                    state.expand_kv = expand_kv;
                    state.cursor = cursor.min(state.display_rows().len().saturating_sub(1));
                    super::clamp_detail_scroll(state, height);
                }
            }
            Some(JumpDetail::Definition(line)) => {
                self.show_meta_entries(crate::meta::parse_meta_entries(
                    &[line],
                    self.table.bio_format(),
                ));
            }
            Some(JumpDetail::MetaLine(..)) | None => {}
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::LoadOptions;

    fn table() -> DataTable {
        DataTable::from_reader(
            "id\tvalue\n1\tone\n2\ttwo\n3\tthree\n4\tfour\n5\tfive\n6\tsix\n7\tseven\n".as_bytes(),
            false,
            LoadOptions::default(),
        )
        .unwrap()
    }

    fn keys(app: &mut App, text: &str) {
        for ch in text.chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
    }

    fn ctrl(app: &mut App, ch: char) {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL));
    }

    #[test]
    fn jumps_remember_landing_positions_and_discard_forward_entries_after_a_new_jump() {
        let mut app = App::new(table(), None, None);
        keys(&mut app, "3G5Gj");
        assert_eq!(app.cursor, (5, 0));
        ctrl(&mut app, 'o');
        assert_eq!(app.cursor, (2, 0));
        keys(&mut app, "jl");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(app.cursor, (5, 0));
        ctrl(&mut app, 'o');
        assert_eq!(app.cursor, (2, 0));
        keys(&mut app, "G");
        ctrl(&mut app, 'i');
        assert_eq!(app.cursor, (6, 0));
        keys(&mut app, "2");
        ctrl(&mut app, 'o');
        assert_eq!(app.cursor, (0, 0));
    }

    #[test]
    fn transposed_definition_jumps_return_to_the_original_record_and_header() {
        let mut app = App::new(table(), None, None);
        crate::tui::ex::execute_ex_command(&mut app, "transpose").unwrap();
        app.cursor = (1, 3);
        keys(&mut app, "gd");
        assert_eq!(app.cursor, (1, 0));
        ctrl(&mut app, 'o');
        assert_eq!(app.cursor, (1, 3));
        assert_eq!(app.current_phys_row(), Some(2));
        ctrl(&mut app, 'i');
        assert_eq!(app.cursor, (1, 0));
        assert_eq!(app.table_focus, TableFocus::Data);
        assert_eq!(app.current_phys_row(), None);
    }

    #[test]
    fn history_restores_the_visible_occurrence_of_a_repeated_column() {
        let mut app = App::new(table(), None, None);
        crate::tui::ex::execute_ex_command(&mut app, "cut id,value,value").unwrap();
        keys(&mut app, "2lG");
        assert_eq!(app.cursor, (6, 2));
        ctrl(&mut app, 'o');
        assert_eq!(app.cursor, (0, 2));
        ctrl(&mut app, 'i');
        assert_eq!(app.cursor, (6, 2));
        crate::tui::ex::execute_ex_command(&mut app, "cut id,value").unwrap();
        ctrl(&mut app, 'o');
        assert_eq!(app.cursor, (0, 1));
    }

    #[test]
    fn confirmed_search_records_its_origin_and_canceled_preview_does_not() {
        let mut app = App::new(table(), None, None);
        keys(&mut app, "3G/six");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        ctrl(&mut app, 'o');
        assert_eq!(app.cursor, (0, 0));
        ctrl(&mut app, 'i');
        assert_eq!(app.cursor, (2, 0));

        keys(&mut app, "/six");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.current_phys_row(), Some(5));
        ctrl(&mut app, 'o');
        assert_eq!(app.cursor, (2, 0));
        ctrl(&mut app, 'i');
        assert_eq!(app.current_phys_row(), Some(5));
    }

    #[test]
    fn jumps_resolve_physical_rows_in_the_current_view_and_clear_for_a_new_table() {
        let mut app = App::new(table(), None, None);
        keys(&mut app, "4GG");
        app.apply_filter_expr("$id >= 3".into()).unwrap();
        ctrl(&mut app, 'o');
        assert_eq!(app.current_phys_row(), Some(3));
        ctrl(&mut app, 'o');
        assert_eq!(app.current_phys_row(), Some(3));
        assert_eq!(app.status_msg.as_deref(), Some("No earlier jump"));
        ctrl(&mut app, 'i');
        assert_eq!(app.current_phys_row(), Some(6));

        app.replace_genomic_table(table(), "Replace input".into());
        ctrl(&mut app, 'o');
        assert_eq!(app.cursor, (0, 0));
        assert_eq!(app.status_msg.as_deref(), Some("No earlier jump"));
    }
}
