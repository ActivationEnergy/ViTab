//! One in-memory record draft shared by grid entry, new rows and the record form.
use super::{App, AppAction, Mode, TableFocus, is_delete_prev_word_key, prev_word_boundary};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::collections::{BTreeMap, HashSet};
use unicode_segmentation::UnicodeSegmentation;

#[derive(Debug, Clone, PartialEq)]
enum Target {
    Record(usize),
    Insert {
        at: usize,
        anchor: super::editor::ViewRowAnchor,
        above: bool,
    },
    Bulk {
        cells: Vec<(usize, usize)>,
        label: String,
        preview: Vec<(String, usize)>,
        offset: usize,
        summary: Option<(Box<super::SummaryModalState>, TableFocus)>,
    },
}

#[derive(Debug, Clone, PartialEq)]
struct Sequence {
    rows: std::sync::Arc<[u32]>,
    first: usize,
    last: usize,
    end_column: usize,
    row: usize,
}

#[derive(Debug, Clone, PartialEq)]
struct Choices {
    values: Vec<String>,
    selected: usize,
    directory: Option<std::path::PathBuf>,
    truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Prefix {
    Literal,
    Complete,
}

#[derive(Debug, Clone, PartialEq)]
pub struct CellDraft {
    target: Target,
    origin: (usize, usize),
    start: usize,
    end: usize,
    values: BTreeMap<usize, String>,
    text: String,
    cursor: usize,
    form: bool,
    /// Detail entry shows one slot per physical field, in first-visible order.
    /// Store grid positions so both the form and Tab use the same projection.
    detail_columns: Option<Vec<usize>>,
    sequence: Option<Sequence>,
    intent: char,
    changed: bool,
    suggest: bool,
    adjacent: Option<String>,
    choices: Option<Choices>,
    prefix: Option<Prefix>,
    failed: bool,
}

fn prior(s: &str, pos: usize) -> usize {
    s[..pos]
        .grapheme_indices(true)
        .next_back()
        .map_or(0, |(i, _)| i)
}
fn next(s: &str, pos: usize) -> usize {
    pos + s[pos..].graphemes(true).next().map_or(0, str::len)
}

impl CellDraft {
    pub(super) fn return_to_summary(&mut self, state: super::SummaryModalState, origin: TableFocus) {
        if let Target::Bulk { summary, .. } = &mut self.target {
            *summary = Some((Box::new(state), origin));
        }
    }

    pub(super) fn inserting(&self) -> bool {
        matches!(self.target, Target::Insert { .. })
    }
    /// During editing, the draft has a display position but no physical record yet.
    /// The second component anchors O to the following real row across diff gaps.
    pub(super) fn insertion_slot(&self, app: &App) -> Option<(usize, bool)> {
        let Target::Insert { above, .. } = self.target else { return None };
        Some(if app.table_focus == TableFocus::Header || app.table.num_rows() == 0 {
            (0, false)
        } else {
            (app.cursor.0 + usize::from(!above), above)
        })
    }

    pub(super) fn uses_form(&self, body_height: usize) -> bool {
        self.form && body_height >= 3
    }

    pub(super) fn new_row_fields(&self, body_height: usize) -> Option<&BTreeMap<usize, String>> {
        (self.inserting() && !self.uses_form(body_height)).then_some(&self.values)
    }

    fn bulk(&self) -> bool {
        matches!(self.target, Target::Bulk { .. })
    }
    fn dismiss(&mut self) {
        self.suggest = false;
        self.choices = None;
        self.adjacent = None;
        self.prefix = None;
    }
    fn replace(&mut self, start: usize, end: usize, text: &str) {
        self.dismiss();
        if start == end && text.is_empty() {
            return;
        }
        self.failed = false;
        self.text.replace_range(start..end, text);
        self.cursor = start + text.len();
        // Inserting next to a combining mark can join the graphemes on both sides.
        if self.cursor < self.text.len() {
            self.cursor = self
                .text
                .grapheme_indices(true)
                .map(|(i, _)| i)
                .find(|&i| i >= self.cursor)
                .unwrap_or(self.text.len());
        }
        self.changed = true;
    }
    pub(super) fn paste(&mut self, text: &str) -> Result<(), &'static str> {
        super::cell_input::check_pasted_text(text)?;
        self.replace(self.cursor, self.cursor, text);
        Ok(())
    }
    pub(super) fn suggestion(&self, app: &App) -> Option<String> {
        if !self.suggest || self.text.is_empty() || self.cursor != self.text.len() {
            return None;
        }
        if let Some(value) = &self.adjacent {
            return Some(value.clone());
        }
        if self.text.parse::<f64>().is_ok() {
            return None;
        }
        let mut found = None;
        for (value, _) in app.cached_col_values(app.current_phys_col()?, false) {
            if value == self.text {
                return None;
            }
            if found.is_none()
                && value.starts_with(&self.text)
                && !value.chars().any(crate::is_unsafe_terminal_char)
            {
                found = Some(value);
            }
        }
        found
    }
    fn accept(&mut self, app: &App) -> bool {
        if let Some(list) = self.choices.take() {
            let end = if list.directory.is_some() {
                self.cursor
            } else {
                self.text.len()
            };
            self.replace(0, end, &list.values[list.selected]);
            return true;
        }
        if let Some(value) = self.suggestion(app) {
            self.replace(0, self.text.len(), &value);
            return true;
        }
        false
    }
    fn choose(&mut self, app: &App, reverse: bool) -> Result<(), String> {
        if let Some(list) = &mut self.choices {
            let n = list.values.len();
            list.selected = (list.selected + if reverse { n - 1 } else { 1 }) % n;
            return Ok(());
        }
        let col = app.current_phys_col().ok_or("No current field")?;
        let values: Vec<_> = app
            .cached_col_values(col, false)
            .into_iter()
            .map(|(s, _)| s)
            .filter(|s| {
                s.starts_with(&self.text[..self.cursor])
                    && !s.chars().any(crate::is_unsafe_terminal_char)
            })
            .collect();
        self.show_choices(values, reverse)
    }
    fn show_choices(&mut self, values: Vec<String>, reverse: bool) -> Result<(), String> {
        self.dismiss();
        if values.is_empty() {
            return Err("No matching values".into());
        }
        let selected = if reverse { values.len() - 1 } else { 0 };
        self.choices = Some(Choices {
            values,
            selected,
            directory: None,
            truncated: false,
        });
        Ok(())
    }
    fn adjacent_char(&mut self, app: &App, below: bool) -> Result<(), String> {
        self.dismiss();
        let offset = match self.target {
            Target::Insert { above, .. } if below == above => 0,
            _ if below => 1,
            _ => -1,
        };
        let target = if self.inserting() && app.table_focus == TableFocus::Header {
            below.then_some(0)
        } else {
            app.cursor.0.checked_add_signed(offset)
        };
        let row = target
            .and_then(|r| app.view().row_indices.get(r))
            .ok_or("No adjacent visible row")?;
        let value = app.table.cell(
            *row as usize,
            app.current_phys_col().ok_or("No current field")?,
        );
        let index = self.text[..self.cursor].graphemes(true).count();
        let ch = value
            .graphemes(true)
            .nth(index)
            .ok_or("No character at that position")?;
        self.paste(ch)
            .map_err(|_| "Adjacent cell contains unsupported control characters")?;
        if self.cursor == self.text.len()
            && value.starts_with(&self.text)
            && value.len() > self.cursor
            && !value.chars().any(crate::is_unsafe_terminal_char)
        {
            self.suggest = true;
            self.adjacent = Some(value.into_owned());
        }
        Ok(())
    }
    fn stage(&mut self, app: &App) {
        if self.changed && !self.bulk() {
            let col = app.view().col_order[app.cursor.1];
            self.values.insert(col, self.text.clone());
        }
    }
    pub(super) fn staged(&self, app: &App, row: usize, col: usize) -> Option<&str> {
        if row != app.cursor.0 || self.inserting() {
            return None;
        }
        self.values
            .get(&app.view().col_order[col])
            .map(String::as_str)
    }
    fn field(&self, app: &App, col: usize) -> String {
        if let Some(text) = self.values.get(&col) {
            return text.clone();
        }
        match self.target {
            Target::Record(row) => app.table.cell(row, col).into_owned(),
            _ => String::new(),
        }
    }
    fn field_slot(&self, column: usize) -> usize {
        self.detail_columns.as_ref().map_or(column, |cols| cols.partition_point(|&c| c < column))
    }

    fn grid_column(&self, slot: usize) -> Option<usize> {
        self.detail_columns.as_ref().map_or(Some(slot), |cols| cols.get(slot).copied())
    }

    fn step_field(&mut self, app: &mut App, back: bool) -> bool {
        if self.bulk() {
            return false;
        }
        let step = if back { -1 } else { 1 };
        let mut slot = self.field_slot(app.cursor.1);
        while let Some(next) = slot.checked_add_signed(step) {
            slot = next;
            let Some(c) = self.grid_column(slot).filter(|&c| c >= self.start && c <= self.end) else {
                break;
            };
            let col = app.view().col_order[c];
            if app.editable_column(col).is_err() {
                continue;
            }
            self.stage(app);
            if self.intent == 'c' && !self.changed {
                self.intent = 'i';
            }
            self.text = self.field(app, col);
            self.cursor = self.text.len();
            self.changed = false;
            self.dismiss();
            self.failed = false;
            app.cursor.1 = c;
            app.clamp_cursor_and_scroll();
            return true;
        }
        false
    }
    fn move_line(&mut self, down: bool) {
        self.dismiss();
        let start = self.text[..self.cursor].rfind('\n').map_or(0, |i| i + 1);
        let col = self.text[start..self.cursor].graphemes(true).count();
        let dest = if down {
            let Some(i) = self.text[self.cursor..].find('\n') else {
                return;
            };
            self.cursor + i + 1
        } else {
            if start == 0 {
                return;
            }
            self.text[..start - 1].rfind('\n').map_or(0, |i| i + 1)
        };
        let raw = &self.text[dest..];
        let line = match raw.find('\n') {
            Some(n) => raw[..n].strip_suffix('\r').unwrap_or(&raw[..n]),
            None => raw,
        };
        self.cursor = dest
            + line
                .grapheme_indices(true)
                .nth(col)
                .map_or(line.len(), |(i, _)| i);
    }
    pub(super) fn hint(&self, app: &App) -> String {
        if self.failed {
            return "Esc:discard draft · edit to retry".into();
        }
        if let Some(prefix) = self.prefix {
            return match prefix {
                Prefix::Complete => "^X  ^F:file paths  Esc:back".into(),
                Prefix::Literal => "^V  Enter:newline  Tab:literal tab".into(),
            };
        }
        if let Some(list) = self.choices.as_ref()
            && let Some(dir) = list.directory.as_ref()
        {
            let suffix = if list.truncated { " · truncated" } else { "" };
            return format!(
                "Tab:accept  Esc:dismiss  {}{suffix}",
                sanitize_single_line(&dir.to_string_lossy())
            );
        }
        if self.choices.is_some() || self.suggestion(app).is_some() {
            return "Tab:accept  Esc:dismiss  Enter:apply typed".into();
        }
        match &self.target {
            Target::Bulk { cells, label, .. } => {
                format!(
                    "{label} · {} cells · Enter:apply  Esc:cancel  PgUp/PgDn:preview",
                    cells.len()
                )
            }
            _ if self.inserting() => "Tab:next  Enter:add row  Esc:finish  ^G:form  ^Y/^E:adjacent".into(),
            _ => "Tab:next  Esc:finish  Enter:↓  Shift+Enter/^K:↑  ^G:form  ^Y/^E:adjacent  ^X^F:path".into(),
        }
    }
}

impl App {
    pub(super) fn start_bulk_edit(&mut self, cells: Vec<(usize, usize)>, label: String) {
        if cells.is_empty() {
            self.status_msg = Some("No cells selected".into());
            return;
        }
        let mut unique = HashSet::new();
        for &(row, col) in &cells {
            if row >= self.table.num_rows() || !unique.insert((row, col)) {
                self.status_msg = Some("Invalid or repeated field in selection".into());
                return;
            }
            if let Err(e) = self.editable_column(col) {
                self.status_msg = Some(e);
                return;
            }
        }
        // Count distinct raw values only once, never on each keystroke or repaint.
        let mut counts = BTreeMap::new();
        for &(r, c) in &cells {
            *counts.entry(self.table.cell(r, c)).or_insert(0) += 1;
        }
        let preview = counts
            .into_iter()
            .map(|(value, n)| (value.into_owned(), n))
            .collect();
        self.begin_record(
            Target::Bulk {
                cells,
                label,
                preview,
                offset: 0,
                summary: None,
            },
            'c',
            false,
            None,
        );
    }
    pub(super) fn start_record(&mut self, key: char, detail: bool) {
        self.clear_prefixes();
        self.last_table_edit = None;
        if self.view().transposed {
            self.status_msg =
                Some("Use :transpose to return to the original layout before editing".into());
            return;
        }
        let selected = self.visual_block_bounds();
        if let Some((r, _, c, end)) = selected {
            if let Err(error) = self.editable_column(self.view().col_order[c]) {
                self.status_msg = Some(error);
                return;
            }
            let mut columns = HashSet::new();
            if self.view().col_order[c..=end]
                .iter()
                .any(|col| !columns.insert(*col))
            {
                self.status_msg = Some("Choose distinct columns for record entry".into());
                return;
            }
            self.cursor = (r, c);
        }
        let result = if matches!(key, 'o' | 'O') {
            if self.table_focus != TableFocus::MetaBanner
                && !self.view().col_order.is_empty()
                && self.cursor.1 < self.view().col_order.len()
                && let Err(error) = self.open_export_for_insertion()
            {
                self.status_msg = Some(error);
                return;
            }
            let above = key == 'O';
            self.row_insert_anchor(above)
                .map(|(at, anchor, _)| Target::Insert { at, anchor, above })
        } else {
            self.edit_anchor().and_then(|(row, col)| {
                self.editable_column(self.view().col_order[col])?;
                Ok(Target::Record(self.view().row_indices[row] as usize))
            })
        };
        match result {
            Ok(target) => {
                let seq = selected.map(|(r1, r2, _, end_column)| Sequence {
                    end_column,
                    rows: self.view().row_indices.clone(),
                    first: r1,
                    last: r2,
                    row: r1,
                });
                self.begin_record(target, key, detail, seq);
            }
            Err(e) => self.status_msg = Some(e),
        }
    }
    fn begin_record(
        &mut self,
        target: Target,
        key: char,
        detail: bool,
        sequence: Option<Sequence>,
    ) {
        let (start, end) = sequence
            .as_ref()
            .map_or((0, self.view().col_order.len().saturating_sub(1)), |seq| {
                (self.cursor.1, seq.end_column)
            });
        let text = match target {
            Target::Record(row) if key != 'c' => self
                .table
                .cell(row, self.view().col_order[self.cursor.1])
                .into_owned(),
            _ => String::new(),
        };
        let cursor = if key == 'I' { 0 } else { text.len() };
        let detail_columns = detail.then(|| {
            let mut seen = HashSet::new();
            self.view().col_order.iter().enumerate()
                .filter_map(|(index, &col)| seen.insert(col).then_some(index))
                .collect()
        });
        self.mode = Mode::CellEdit(Box::new(CellDraft {
            target,
            origin: self.cursor,
            start,
            end,
            text,
            cursor,
            values: BTreeMap::new(),
            changed: false,
            intent: key,
            form: detail,
            detail_columns,
            sequence,
            choices: None,
            suggest: false,
            adjacent: None,
            prefix: None,
            failed: false,
        }));
        self.status_msg = None;
        self.clamp_cursor_and_scroll();
    }
    fn reopen_edited_detail(&mut self, record: usize, action: &str) {
        // A filtered-out record can leave the cursor on a different record
        // at the same screen position. Never present that as the edited row.
        let hidden = self.current_phys_row().map(|r| r as usize) != Some(record);
        self.open_row_detail();
        if hidden {
            let warning = format!("{action} row outside current filters");
            if let Mode::RowDetail(detail) = &mut self.mode {
                detail.status_msg = Some(format!("{warning} · viewing another row · q then u to undo"));
                self.status_msg = None;
            } else {
                self.status_msg = Some(format!("{warning} · u to undo"));
            }
        }
    }

    fn restore_summary_focus(&mut self, origin: TableFocus) {
        // Both K and Enter can start at a header. Editing the sort key may
        // have moved the focused data record while the draft was open.
        if origin == TableFocus::Header {
            self.cursor.0 = 0;
            self.scroll_offset.0 = 0;
            self.table_focus = TableFocus::Header;
            self.clamp_cursor_and_scroll();
        }
    }

    fn finish_record(&mut self, d: &mut CellDraft, advance: bool, up: bool) -> Result<(), String> {
        d.stage(self);
        let col = self.view().col_order[self.cursor.1];
        match &d.target {
            Target::Insert { at, anchor, .. } => {
                if !advance && d.values.values().all(String::is_empty) {
                    self.status_msg = Some("New row cancelled".into());
                    if d.detail_columns.is_some() && !self.view().row_indices.is_empty() {
                        self.open_row_detail();
                        if let Mode::RowDetail(detail) = &mut self.mode {
                            detail.status_msg = Some("New row cancelled".into());
                        }
                    }
                    return Ok(());
                }
                if d.values.len() <= 1 {
                    let (column, value) = d
                        .values
                        .iter()
                        .next()
                        .map_or((col, String::new()), |(&c, v)| (c, v.clone()));
                    self.insert_editor_row_at(*at, *anchor, column, value)?;
                } else {
                    let cols = d.values.keys().copied().collect();
                    let row = d.values.values().cloned().collect();
                    let visible =
                        self.insert_grid_rows_at(*at, *anchor, cols, vec![row], "Add row")?;
                    self.status_msg = Some(
                        if visible == 0 {
                            "Added row outside current filters · u undo"
                        } else {
                            "Added row · u undo"
                        }
                        .into(),
                    );
                }
                if d.detail_columns.is_some() {
                    self.reopen_edited_detail(*at, "Added");
                }
                return Ok(());
            }
            Target::Bulk {
                cells,
                label,
                summary,
                ..
            } => {
                if !advance {
                    if let Some((old, focus)) = summary {
                        self.restore_summary_focus(*focus);
                        self.mode = Mode::SummaryModal(*old.clone());
                    }
                    self.status_msg = Some("Change cancelled".into());
                    return Ok(());
                }
                let changes = cells
                    .iter()
                    .filter(|&&(r, c)| self.table.cell(r, c) != d.text)
                    .map(|&(r, c)| (r, c, d.text.clone()))
                    .collect::<Vec<_>>();
                if changes.is_empty() {
                    self.last_table_edit = None;
                    if let Some((old, focus)) = summary {
                        self.restore_summary_focus(*focus);
                        self.mode = Mode::SummaryModal(*old.clone());
                    }
                    self.status_msg = Some("Unchanged".into());
                    return Ok(());
                }
                let count = changes.len();
                let outside = self.commit_cell_changes(changes, d.origin, label.clone())?;
                self.last_table_edit = None;
                self.report_grid_edit("Updated", count, outside);
                if let Some((old, focus)) = summary {
                    self.restore_summary_focus(*focus);
                    let mut fresh = super::SummaryModalState::rebuild(
                        self, old.summary.phys_col, false, old.frequency_order(),
                    );
                    fresh.row_role_control = old.row_role_control;
                    let is_na = self.table.is_na(&d.text);
                    let replacement = fresh.active_items().iter().position(|item| {
                        match &item.filter_kind {
                            crate::summary::FreqFilterKind::ExactValue(value) => value == &d.text,
                            crate::summary::FreqFilterKind::IsNa => is_na,
                            _ => false,
                        }
                    });
                    fresh.cursor = replacement.unwrap_or_else(|| {
                        old.cursor.min(fresh.active_items().len().saturating_sub(1))
                    });
                    let mut note = format!("Updated {count} cells");
                    if replacement.is_none() {
                        note.push_str(" · New value not listed");
                    }
                    if outside > 0 {
                        note.push_str(&format!(" · {outside} edited rows outside current filters"));
                    }
                    note.push_str(" · q then u to undo");
                    fresh.status_msg = Some(note);
                    self.mode = Mode::SummaryModal(fresh);
                }
                return Ok(());
            }
            Target::Record(_) => {}
        }
        let Target::Record(row) = d.target else {
            unreachable!()
        };
        let mut changes = d
            .values
            .iter()
            .filter(|&(&c, v)| self.table.cell(row, c) != v.as_str())
            .map(|(&c, v)| (row, c, v.clone()))
            .collect::<Vec<_>>();
        // An untouched cw clears only on this explicit submission. If validation
        // fails, moving on with Tab must not carry an implicit empty field.
        if d.intent == 'c' && d.origin.1 == self.cursor.1 && !d.changed && advance
            && !d.values.contains_key(&col) && !self.table.cell(row, col).is_empty()
        {
            changes.push((row, col, String::new()));
        }
        let rows = self.view().row_indices.clone();
        if changes.is_empty() {
            self.last_table_edit = None;
            self.status_msg = Some("Cell unchanged".into())
        } else {
            let count = changes.len();
            let mut repeat = None;
            if count == 1 && changes[0].1 == col && d.origin.1 == self.cursor.1 {
                if d.intent == 'c' {
                    repeat = Some((d.text.clone(), false))
                }
                if d.intent == 'a' {
                    repeat = d
                        .text
                        .strip_prefix(self.table.cell(row, col).as_ref())
                        .map(|suffix| (suffix.to_owned(), true))
                }
            }
            let outside = self.commit_cell_changes(changes, d.origin, "Edit record".into())?;
            self.report_grid_edit("Edited", count, outside);
            self.last_table_edit = None;
            if let Some((value, append)) = repeat {
                self.remember_cell_edit(value, append)
            }
        }
        if advance && d.detail_columns.is_none() {
            let (order, index, min, max) = match &d.sequence {
                Some(s) => (&s.rows, s.row, s.first, s.last),
                None => (&rows, d.origin.0, 0, rows.len() - 1),
            };
            let mut i = index;
            while let Some(dest) = i
                .checked_add_signed(if up { -1 } else { 1 })
                .filter(|&v| v >= min && v <= max)
            {
                i = dest;
                let Some(visible) = self
                    .view()
                    .row_indices
                    .iter()
                    .position(|&id| id == order[dest])
                else {
                    continue;
                };
                let column = if up {
                    self.cursor.1
                } else if d.sequence.is_some() {
                    d.start
                } else {
                    d.origin.1
                };
                self.cursor = (visible, column);
                let next_record = order[dest] as usize;
                if let Some(seq) = d.sequence.as_mut() {
                    seq.row = dest;
                    d.target = Target::Record(next_record);
                    d.origin = self.cursor;
                    d.values.clear();
                    d.text = d.field(self, self.view().col_order[self.cursor.1]);
                    d.cursor = d.text.len();
                    d.changed = false;
                    d.dismiss();
                    d.failed = false;
                    self.mode = Mode::CellEdit(Box::new(d.clone()));
                }
                break;
            }
        }
        self.clamp_cursor_and_scroll();
        self.history.set_current_cursor(self.cursor);
        if d.detail_columns.is_some() {
            self.reopen_edited_detail(row, "Edited");
        }
        Ok(())
    }

    pub(super) fn handle_cell_editor_key(&mut self, key: KeyEvent) -> AppAction {
        let Mode::CellEdit(mut d) = std::mem::replace(&mut self.mode, Mode::Normal) else {
            return AppAction::Continue;
        };
        self.status_msg = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let mut submit = false;
        let mut advance = false;
        let mut up = false;
        if let Some(prefix) = d.prefix.take() {
            match (prefix, key.code) {
                (Prefix::Literal, KeyCode::Enter) => d.replace(d.cursor, d.cursor, "\n"),
                (Prefix::Literal, KeyCode::Tab) => d.replace(d.cursor, d.cursor, "\t"),
                (Prefix::Complete, KeyCode::Char('f' | 'F')) if ctrl => {
                    if let Err(e) = d.complete_path(self) {
                        self.status_msg = Some(e)
                    }
                }
                (_, KeyCode::Esc) => {}
                _ => self.status_msg = Some("Unknown input combination".into()),
            }
        } else {
            match key.code {
                KeyCode::PageUp | KeyCode::PageDown if d.bulk() => {
                    if let Target::Bulk {
                        preview, offset, ..
                    } = &mut d.target
                    {
                        *offset = if key.code == KeyCode::PageDown {
                            (*offset + 1).min(preview.len().saturating_sub(1))
                        } else {
                            offset.saturating_sub(1)
                        };
                    }
                }
                KeyCode::Esc if d.choices.is_some() || d.suggestion(self).is_some() => d.dismiss(),
                KeyCode::Esc if d.failed => {
                    self.cursor = d.origin;
                    self.status_msg = Some("Invalid draft discarded".into());
                    if let Target::Bulk {
                        summary: Some((mut old, focus)),
                        ..
                    } = d.target
                    {
                        self.restore_summary_focus(focus);
                        old.status_msg = Some("Invalid draft discarded".into());
                        self.mode = Mode::SummaryModal(*old);
                    } else if d.detail_columns.is_some() && !self.view().row_indices.is_empty() {
                        self.open_row_detail();
                        if let Mode::RowDetail(detail) = &mut self.mode {
                            detail.status_msg = Some("Invalid draft discarded".into());
                        }
                    }
                    return AppAction::Continue;
                }
                KeyCode::Esc => submit = true,
                KeyCode::Enter if plain => {
                    advance = true;
                    submit = true;
                    up = key.modifiers.contains(KeyModifiers::SHIFT);
                }
                KeyCode::Char('k' | 'K') if ctrl && matches!(d.target, Target::Record(_)) => {
                    advance = true;
                    submit = true;
                    up = true;
                }
                KeyCode::Tab | KeyCode::BackTab if plain => {
                    let back =
                        key.code == KeyCode::BackTab || key.modifiers.contains(KeyModifiers::SHIFT);
                    if (back || !d.accept(self)) && !d.step_field(self, back) {
                        d.dismiss();
                        if !back && d.sequence.is_some() {
                            submit = true;
                            advance = true
                        } else {
                            self.status_msg = Some("Field boundary · Enter apply".into())
                        }
                    }
                }
                KeyCode::F(3) | KeyCode::Char('g' | 'G')
                    if !d.bulk() && (key.code == KeyCode::F(3) || ctrl) =>
                {
                    d.form = !d.form
                }
                KeyCode::F(5) => self.status_msg = Some("Finish editing before refreshing".into()),
                KeyCode::Char('v' | 'V') if ctrl => {
                    d.dismiss();
                    d.prefix = Some(Prefix::Literal)
                }
                KeyCode::Char('x' | 'X') if ctrl => {
                    d.dismiss();
                    d.prefix = Some(Prefix::Complete)
                }
                KeyCode::Char('e' | 'E' | 'y' | 'Y') if ctrl => {
                    if let Err(e) =
                        d.adjacent_char(self, matches!(key.code, KeyCode::Char('e' | 'E')))
                    {
                        self.status_msg = Some(e)
                    }
                }
                KeyCode::Char('n' | 'N' | 'p' | 'P') if ctrl => {
                    if let Err(e) = d.choose(self, matches!(key.code, KeyCode::Char('p' | 'P'))) {
                        self.status_msg = Some(e)
                    }
                }
                KeyCode::Up | KeyCode::Down => {
                    if d.choices.is_some() {
                        let _ = d.choose(self, key.code == KeyCode::Up);
                    } else {
                        d.move_line(key.code == KeyCode::Down)
                    }
                }
                KeyCode::Left => {
                    d.dismiss();
                    d.cursor = prior(&d.text, d.cursor)
                }
                KeyCode::Right => {
                    if !d.accept(self) {
                        d.dismiss();
                        d.cursor = next(&d.text, d.cursor)
                    }
                }
                KeyCode::Home | KeyCode::Char('a' | 'A') if ctrl || key.code == KeyCode::Home => {
                    d.dismiss();
                    d.cursor = 0
                }
                KeyCode::End => {
                    d.dismiss();
                    d.cursor = d.text.len()
                }
                KeyCode::Char('u' | 'U') if ctrl => d.replace(0, d.cursor, ""),
                _ if is_delete_prev_word_key(key) => {
                    d.replace(prev_word_boundary(&d.text, d.cursor), d.cursor, "")
                }
                KeyCode::Backspace => d.replace(prior(&d.text, d.cursor), d.cursor, ""),
                KeyCode::Delete => d.replace(d.cursor, next(&d.text, d.cursor), ""),
                KeyCode::Char(ch) if plain && !crate::is_unsafe_terminal_char(ch) => {
                    d.replace(d.cursor, d.cursor, &ch.to_string());
                    d.suggest = true;
                }
                _ => {}
            }
        }
        if submit {
            match self.finish_record(&mut d, advance, up) {
                Ok(()) => return AppAction::Continue,
                Err(e) => {
                    d.failed = true;
                    self.status_msg = Some(format!("{e} · Esc discard / edit to retry"))
                }
            }
        }
        self.mode = Mode::CellEdit(d);
        AppAction::Continue
    }
}

impl CellDraft {
    fn complete_path(&mut self, app: &App) -> Result<(), String> {
        const MAX_SCAN_ENTRIES: usize = 2_000;
        const MAX_COLLECT_MATCHES: usize = 200;
        let typed = &self.text[..self.cursor];
        if typed == "~" {
            let home = app.resolve_cell_path(typed)?;
            self.show_choices(vec!["~/".into()], false)?;
            if let Some(list) = self.choices.as_mut() {
                list.directory = Some(home);
            }
            return Ok(());
        }
        let (dir, query) = typed.split_at(typed.rfind('/').map_or(0, |p| p + 1));
        if let Some((path, mut prefix)) = app.member_path(dir)? {
            if !prefix.is_empty() { prefix.push('/'); }
            let mut matches = super::archive::list(&path, &prefix)?.into_iter()
                .filter(|(name, _)| name.starts_with(query))
                .map(|(name,size)| format!("{dir}{name}{}", if size.is_none() { "/" } else { "" }))
                .take(MAX_COLLECT_MATCHES + 1).collect::<Vec<_>>();
            let truncated = matches.len() > MAX_COLLECT_MATCHES;
            matches.truncate(MAX_COLLECT_MATCHES);
            self.show_choices(matches, false).map_err(|_| "No matches in ZIP".to_string())?;
            if let Some(list) = self.choices.as_mut() {
                list.directory = Some(format!("{}!/{prefix}", path.display()).into());
                list.truncated = truncated;
            }
            return Ok(());
        }
        let base = app.resolve_cell_path(if dir.is_empty() { "." } else { dir })?;
        let mut values = Vec::new();
        let mut truncated = false;
        for (scanned, entry) in std::fs::read_dir(&base)
            .map_err(|e| format!("{}: {e}", base.display()))?
            .enumerate()
        {
            if scanned >= MAX_SCAN_ENTRIES {
                truncated = true;
                break;
            }
            let Ok(entry) = entry else {
                continue;
            };
            let name_os = entry.file_name();
            let Some(name) = name_os.to_str() else {
                continue;
            };
            if name.starts_with(query) && !name.chars().any(crate::is_unsafe_terminal_char) {
                if values.len() >= MAX_COLLECT_MATCHES {
                    truncated = true;
                    break;
                }
                let is_dir = match entry.file_type() {
                    Ok(ft) if ft.is_symlink() => entry.path().is_dir(),
                    Ok(ft) => ft.is_dir(),
                    Err(_) => false,
                };
                let suffix = if is_dir { "/" } else { "" };
                values.push(format!("{dir}{name}{suffix}"));
            }
        }
        values.sort();
        self.show_choices(values, false).map_err(|_| {
            if truncated {
                format!(
                    "No matches in first {MAX_SCAN_ENTRIES} entries of {} (truncated)",
                    base.display()
                )
            } else {
                format!("No matches in {}", base.display())
            }
        })?;
        if let Some(list) = self.choices.as_mut() {
            list.directory = Some(base);
            list.truncated = truncated;
        }
        Ok(())
    }
}
impl App {
    pub(super) fn resolve_cell_path(&self, path: &str) -> Result<std::path::PathBuf, String> {
        if super::ex::paths::home_suffix(path).is_some() {
            return super::ex::resolve_ex_path(path);
        }
        let base = self
            .source_path
            .as_deref()
            .and_then(std::path::Path::parent)
            .unwrap_or(std::path::Path::new("."));
        Ok(base.join(path))
    }
}

use super::{
    theme::Theme,
    widgets::{sanitize_single_line, truncate_to_width},
};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph},
};
use unicode_width::UnicodeWidthStr;

fn single(text: &str) -> String {
    sanitize_single_line(
        &text
            .replace('\t', "⇥")
            .replace('\r', "␍")
            .replace('\n', "↵"),
    )
    .into_owned()
}

impl CellDraft {
    pub(super) fn draw(
        &self,
        f: &mut Frame,
        area: Rect,
        anchor: Option<Rect>,
        app: &App,
        t: Theme,
    ) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let mut field = anchor.unwrap_or(Rect::new(area.x, area.y, area.width, 1));
        if self.uses_form(usize::from(area.height)) {
            let block = t.modal_block(
                if self.inserting() {
                    " New record "
                } else {
                    " Edit record "
                },
                t.accent_cyan,
            );
            let inner = block.inner(area);
            f.render_widget(Clear, area);
            f.render_widget(block, area);
            if inner.is_empty() {
                return;
            }
            let names = (inner.width / 3).min(26);
            let height = (inner.height / 2).clamp(1, 6);
            let available = inner.height - height + 1;
            let focus = self.field_slot(app.cursor.1);
            let start = focus.saturating_sub(usize::from(available / 2));
            let mut y = inner.y;
            for c in (start..).take(available as usize) {
                let Some(&physical) = self.grid_column(c).and_then(|i| app.view().col_order.get(i)) else {
                    break;
                };
                let name = app
                    .table
                    .col_name(physical)
                    .map_or_else(|| format!("Column {}", physical + 1), single);
                let color = if c == focus {
                    t.accent_cyan
                } else if app.editable_column(physical).is_err() {
                    t.fg_muted
                } else {
                    t.fg_primary
                };
                f.render_widget(
                    Paragraph::new(name).style(t.base_style().fg(color)),
                    Rect::new(inner.x, y, names, 1),
                );
                let rect = Rect::new(inner.x + names, y, inner.width - names, 1);
                if c == focus {
                    field = Rect { height, ..rect };
                    y += height;
                } else {
                    f.render_widget(
                        Paragraph::new(single(&self.field(app, physical))).style(t.base_style()),
                        rect,
                    );
                    y += 1;
                }
            }
        } else {
            let extra = self.suggestion(app).map_or(0, |s| s.width());
            let needed = single(&self.text).width().max(extra).saturating_add(2);
            field.width = usize::from(field.width)
                .max(needed)
                .min(usize::from(area.width)) as u16;
            field.x = field.x.min(area.right() - field.width).max(area.x);
            if self.text.contains('\n') && area.height >= 8 {
                field.height = 4;
                field.y = field.y.min(area.bottom() - 4);
            }
        }
        if field.is_empty() {
            return;
        }
        let style = Style::default()
            .fg(t.fg_primary)
            .bg(t.bg_modal_selected)
            .add_modifier(Modifier::UNDERLINED);
        let width = field.width as usize;
        // Retain at most one viewport, including the caret's wrapped line.
        let height = usize::from(field.height);
        let mut lines = std::collections::VecDeque::from([String::new()]);
        let mut cursor = None;
        let mut x = 0;
        let mut wrap = false;
        for (idx, g) in self
            .text
            .grapheme_indices(true)
            .chain(std::iter::once((self.text.len(), "")))
        {
            let token = match g {
                "\t" => "⇥",
                "\n" => "↵",
                "\r" => "␍",
                "\r\n" => "␍↵",
                _ => g,
            };
            let w = token.width();
            if wrap || (x > 0 && x + w.max(1) > width) {
                if lines.len() == height {
                    if cursor.is_some() {
                        break;
                    }
                    lines.pop_front();
                }
                lines.push_back(String::new());
                x = 0;
            }
            if idx == self.cursor {
                cursor = Some((x, lines.len() - 1));
            }
            lines.back_mut().unwrap().push_str(token);
            x += w;
            wrap = height > 1 && g.ends_with('\n');
        }
        let (cx, cy) = cursor.unwrap_or_default();
        f.render_widget(Clear, field);
        for (y, text) in lines.iter().enumerate() {
            let mut spans = vec![Span::raw(sanitize_single_line(text))];
            if y == cy
                && let Some(value) = self.suggestion(app)
            {
                let suffix = &value[self.text.len()..];
                spans.push(Span::styled(
                    truncate_to_width(&single(suffix), width.saturating_sub(cx)),
                    Style::default().fg(t.fg_muted).add_modifier(Modifier::DIM),
                ));
            }
            f.render_widget(
                Paragraph::new(Line::from(spans)).style(style),
                Rect::new(field.x, field.y + y as u16, field.width, 1),
            );
        }
        f.set_cursor_position((field.x + cx.min(width - 1) as u16, field.y + cy as u16));
        if self.choices.is_none()
            && let Target::Bulk {
                preview, offset, ..
            } = &self.target
        {
            let above = field.y - area.y;
            let below = area.bottom() - field.bottom();
            let height = below.max(above).min(6);
            let start = (*offset).min(preview.len().saturating_sub(height as usize));
            let y = if below >= above {
                field.bottom()
            } else {
                field.y - height
            };
            let limit = area.width.saturating_sub(15) as usize / 2;
            let value = truncate_to_width(&single(&self.text), limit);
            for (i, (old, count)) in preview.iter().skip(start).take(height as usize).enumerate() {
                let old = truncate_to_width(&single(old), limit);
                let line = format!("{count} × “{old}” → “{value}”");
                let rect = Rect::new(area.x, y + i as u16, area.width, 1);
                f.render_widget(Clear, rect);
                f.render_widget(Paragraph::new(line).style(t.base_style()), rect);
            }
        }
        if let Some(list) = &self.choices {
            let above = field.y - area.y;
            let below = area.bottom() - field.bottom();
            let height = below.max(above).min(list.values.len().min(6) as u16);
            let start = (list.selected + 1).saturating_sub(height as usize);
            let w = area.width.min(64);
            let x = field.x.min(area.right() - w);
            let y = if below >= above {
                field.bottom()
            } else {
                field.y - height
            };
            if height > 0 {
                f.render_widget(Clear, Rect::new(x, y, w, height));
            }
            for (i, value) in list
                .values
                .iter()
                .enumerate()
                .skip(start)
                .take(height as usize)
            {
                let style = if i == list.selected {
                    t.base_style().add_modifier(Modifier::REVERSED)
                } else {
                    t.base_style()
                };
                f.render_widget(
                    Paragraph::new(single(value)).style(style),
                    Rect::new(x, y + (i - start) as u16, w, 1),
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{DataTable, LoadOptions};
    fn sample() -> App {
        let data =
            b"id\tstatus\tnote\nA\tpending\talpha\nB\tpending\tsecond\nC\tcompleted\tthird\n";
        let t = DataTable::from_reader(&data[..], false, LoadOptions::default()).unwrap();
        let mut app = App::new(t, None, None);
        app.cursor.1 = 1;
        app
    }
    fn press(app: &mut App, key: KeyCode) {
        app.handle_key(KeyEvent::new(key, KeyModifiers::NONE));
    }
    fn type_keys(app: &mut App, keys: &str) {
        for ch in keys.chars() {
            press(app, KeyCode::Char(ch))
        }
    }
    fn text(app: &App) -> &str {
        let Mode::CellEdit(d) = &app.mode else {
            panic!("{:?}", app.status_msg)
        };
        &d.text
    }
    fn complete_file(app: &mut App) {
        for ch in ['x', 'f'] {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL));
        }
    }

    #[test]
    fn detail_form_visits_and_renders_each_physical_field_once() {
        use ratatui::{Terminal, backend::TestBackend};
        for action in ["cw", "o"] {
            let mut app = sample();
            super::super::ex::execute_ex_command(&mut app, "cut 1,1,2,1,3,2").unwrap();
            app.cursor = (0, 0);
            press(&mut app, KeyCode::Enter);
            type_keys(&mut app, action);
            type_keys(&mut app, "X");
            press(&mut app, KeyCode::Tab);
            assert_eq!(app.cursor.1, 2);
            type_keys(&mut app, "Y");
            press(&mut app, KeyCode::Tab);
            assert_eq!(app.cursor.1, 4);
            press(&mut app, KeyCode::Tab);
            assert_eq!(app.cursor.1, 4);
            press(&mut app, KeyCode::BackTab);
            assert_eq!(app.cursor.1, 2);
            let mut term = Terminal::new(TestBackend::new(110, 24)).unwrap();
            // Draw only the form: the grid header intentionally repeats projected fields.
            let Mode::CellEdit(draft) = &app.mode else { panic!("expected edit form") };
            term.draw(|f| draft.draw(f, f.area(), None, &app, super::super::theme::theme_for(false))).unwrap();
            let buffer = term.backend().buffer();
            let screen = buffer.content.iter().map(|cell| cell.symbol()).collect::<String>();
            for field in ["id", "status", "note"] {
                assert_eq!(screen.matches(field).count(), 1, "{screen}");
            }
            press(&mut app, KeyCode::BackTab);
            assert_eq!(app.cursor.1, 0);
            assert_eq!(text(&app), "X");
            press(&mut app, KeyCode::Enter);
            let row = usize::from(action == "o");
            assert_eq!(app.table.cell(row, 0), "X");
            assert_eq!(app.table.cell(row, 1), if row == 1 { "Y" } else { "pendingY" });
        }
    }

    #[test]
    fn detail_form_reports_filtered_changes_in_the_active_surface() {
        for action in ["cwclosed", "oclosed"] {
            let mut app = sample();
            app.apply_filter_expr("$status == pending".into()).unwrap();
            press(&mut app, KeyCode::Enter);
            type_keys(&mut app, action);
            press(&mut app, KeyCode::Enter);
            let Mode::RowDetail(d) = &app.mode else { panic!("expected remaining record") };
            assert!(d.status_msg.as_deref().is_some_and(|s| s.contains("outside")), "{action}: {:?}", d.status_msg);
            assert_eq!(d.fields[1].value, "pending");
            assert_eq!(app.table.cell(usize::from(action == "oclosed"), 1), "closed");
            type_keys(&mut app, "qu");
            assert_eq!(app.table.num_rows(), 3);
            assert_eq!(app.table.cell(0, 1), "pending");
        }
        let mut app = sample();
        app.apply_filter_expr("$status == completed".into()).unwrap();
        press(&mut app, KeyCode::Enter);
        type_keys(&mut app, "cwclosed");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.mode, Mode::Normal);
        assert!(app.view().row_indices.is_empty());
        assert!(app.status_msg.as_deref().unwrap().contains("outside"));
    }

    #[test]
    fn interaction_boundary_paths_expand_home_but_keep_explicit_relative_tilde() {
        let Some(home) = std::env::home_dir() else { return };
        let mut app = sample();
        app.source_path = Some("data/sample.tsv".into());
        assert_eq!(app.resolve_cell_path("~").unwrap(), home);
        assert_eq!(app.resolve_cell_path("~//a").unwrap(), home.join("a"));
        assert_eq!(app.resolve_cell_path("./~").unwrap(), std::path::Path::new("data/~"));
        assert_eq!(crate::tui::ex::parse_path_arg("~").unwrap(), Some(home));
        assert_eq!(crate::tui::ex::parse_path_arg("./~").unwrap(), Some("./~".into()));
        assert_eq!(app.path_matches("~").unwrap(), ["~/"]);
        type_keys(&mut app, "cw~");
        complete_file(&mut app);
        press(&mut app, KeyCode::Tab);
        assert_eq!(text(&app), "~/");
    }

    #[test]
    fn interaction_boundary_file_completion_reports_incomplete_zero_matches() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = sample();
        app.source_path = Some(dir.path().join("sample.tsv"));
        type_keys(&mut app, "cwmissing");
        complete_file(&mut app);
        assert!(!app.status_msg.as_deref().unwrap().contains("truncated"));
        for i in 0..=2_000 {
            std::fs::write(dir.path().join(i.to_string()), []).unwrap();
        }
        complete_file(&mut app);
        assert!(app.status_msg.as_deref().unwrap().contains("truncated"));
        assert_eq!(text(&app), "missing");
    }

    #[test]
    fn shift_enter_and_ctrl_k_apply_and_move_to_previous_visible_record() {
        for key in [
            KeyEvent::new(KeyCode::Enter, KeyModifiers::SHIFT),
            KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL),
        ] {
            let mut app = sample();
            app.apply_filter_expr("$status == \"pending\"".into()).unwrap();
            app.cursor = (1, 1);
            type_keys(&mut app, "cwreviewed");
            app.handle_key(key);
            assert_eq!(app.table.cell(1, 1), "reviewed");
            assert_eq!(app.current_phys_row(), Some(0));
            assert_eq!(app.cursor, (0, 1));
            assert!(matches!(app.mode, Mode::Normal));
            press(&mut app, KeyCode::Char('u'));
            assert_eq!(app.table.cell(1, 1), "pending");
        }
    }

    #[test]
    fn new_row_is_visible_before_commit_and_leaves_neighbors_intact() {
        for (action, position) in [('o', 1), ('O', 0)] {
            let mut app = sample();
            app.cursor = (0, 0);
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 15)).unwrap();
            let mut screen = |app: &App| {
                term.draw(|f| crate::tui::render::draw(f, app)).unwrap();
                term.backend().to_string()
            };
            press(&mut app, KeyCode::Char(action));
            let initial = screen(&app);
            let draft = initial.lines().position(|line| line.contains("+ ")).unwrap();
            assert_eq!(draft, 1 + position, "{initial}");
            assert!(initial.contains("alpha") && initial.contains("second"), "{initial}");
            assert!(initial.lines().nth(draft).unwrap().matches('│').count() >= 3);
            app.paste_input("D");
            press(&mut app, KeyCode::Tab);
            app.paste_input("ready");
            let filled = screen(&app);
            let line = filled.lines().nth(draft).unwrap();
            assert!(line.contains("D") && line.contains("ready"), "{filled}");
            assert_eq!(app.table.num_rows(), 3);
            assert!(!app.history.can_undo());
            press(&mut app, KeyCode::Enter);
            assert_eq!(app.table.cell(position, 0), "D");
            assert_eq!(app.table.cell(position, 1), "ready");
            press(&mut app, KeyCode::Char('u'));
            assert_eq!(app.table.num_rows(), 3);
        }
    }

    #[test]
    fn empty_draft_shifts_rows_back_on_escape_and_stays_visible_at_the_bottom() {
        let mut app = sample();
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(70, 6)).unwrap();
        let mut screen = |app: &App| {
            term.draw(|f| crate::tui::render::draw(f, app)).unwrap();
            term.backend().to_string()
        };
        let before = screen(&app);
        type_keys(&mut app, "o");
        assert!(screen(&app).contains("+  2"));
        press(&mut app, KeyCode::Esc);
        assert_eq!(screen(&app).lines().take(4).collect::<Vec<_>>(), before.lines().take(4).collect::<Vec<_>>());
        app.cursor = (2, 0);
        type_keys(&mut app, "o");
        let last = screen(&app);
        assert!(last.contains("+  4") && last.contains("third"), "{last}");
    }

    #[test]
    fn transposed_selection_never_uses_record_numbers_as_columns() {
        let mut app = sample();
        super::super::ex::execute_ex_command(&mut app, "transpose").unwrap();
        app.cursor = (0, 0);
        type_keys(&mut app, "vllli");
        assert!(matches!(app.mode, Mode::VisualBlock { .. }));
        assert!(app.status_msg.as_deref().unwrap().contains("transpose"));
    }

    #[test]
    fn ghost_rejection_and_changing_multiple_fields_are_one_edit() {
        let mut app = sample();
        type_keys(&mut app, "cwcomp");
        press(&mut app, KeyCode::Esc);
        assert_eq!(text(&app), "comp");
        press(&mut app, KeyCode::Tab);
        assert_eq!(text(&app), "alpha");
        app.paste_input("🌱");
        press(&mut app, KeyCode::F(3));
        let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 14)).unwrap();
        term.draw(|f| crate::tui::render::draw(f, &app)).unwrap();
        let view = term.backend().to_string();
        assert!(
            view.contains("Edit record") && view.contains("comp"),
            "{view}"
        );
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.table.row_cells(0), ["A", "comp", "alpha🌱"]);
        type_keys(&mut app, "u");
        assert_eq!(app.table.row_cells(0), ["A", "pending", "alpha"]);
        assert!(!app.history.can_undo());
    }
    #[test]
    fn tab_accepts_then_moves_and_enter_advances_from_first_column() {
        let mut app = sample();
        type_keys(&mut app, "cwcomp");
        press(&mut app, KeyCode::Tab);
        assert_eq!(text(&app), "completed");
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.cursor, (1, 1));
        assert_eq!(app.table.cell(0, 1), "completed");
        type_keys(&mut app, "cw");
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.table.cell(1, 1), "pending");
    }
    #[test]
    fn failed_implicit_clear_does_not_follow_tab_into_another_field() {
        for suffix in ["", "X"] {
            let source = include_bytes!("../../examples/synthetic-variants.example.vcf");
            let table = DataTable::from_reader_with_format(
                source.as_slice(), false, LoadOptions::default(), crate::table::BioFormat::Vcf,
            ).unwrap();
            let mut app = App::new(table, None, None);
            app.apply_filter_expr(crate::vcf_filter::rule_text("POS > 0")).unwrap();
            let before = app.history.step_position();
            type_keys(&mut app, "lcw");
            press(&mut app, KeyCode::Enter);
            assert!(matches!(&app.mode, Mode::CellEdit(d) if d.failed));
            assert_eq!(app.history.step_position(), before);
            assert_eq!(app.table.cell(0, 1), "105");
            press(&mut app, KeyCode::Tab);
            assert_eq!(text(&app), "demo001");
            type_keys(&mut app, suffix);
            press(&mut app, KeyCode::Esc);
            assert_eq!(app.mode, Mode::Normal, "{:?}", app.status_msg);
            assert_eq!(app.table.cell(0, 1), "105");
            assert_eq!(app.table.cell(0, 2), format!("demo001{suffix}"));
            assert_eq!(app.history.step_position().0, before.0 + usize::from(!suffix.is_empty()));
        }
    }

    #[test]
    fn implicit_clear_commits_once_and_explicit_empty_values_survive_tab() {
        for commit in [KeyCode::Enter, KeyCode::Tab] {
            let mut app = sample();
            type_keys(&mut app, "cw");
            if commit == KeyCode::Tab {
                type_keys(&mut app, "X");
                press(&mut app, KeyCode::Backspace);
            }
            press(&mut app, commit);
            if commit == KeyCode::Tab {
                press(&mut app, KeyCode::Esc);
            }
            assert_eq!(app.table.cell(0, 1), "");
            assert_eq!(app.history.step_position(), (1, 1));
            type_keys(&mut app, "u");
            assert_eq!(app.table.cell(0, 1), "pending");
        }
    }

    #[test]
    fn empty_delete_does_not_turn_an_untouched_change_into_a_clear() {
        let mut app = sample();
        for code in [KeyCode::Backspace, KeyCode::Delete] {
            type_keys(&mut app, "cw");
            press(&mut app, code);
            press(&mut app, KeyCode::Esc);
            assert_eq!(app.table.cell(0, 1), "pending");
            assert!(!app.history.can_undo());
        }
        type_keys(&mut app, "cwX");
        press(&mut app, KeyCode::Backspace);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.table.cell(0, 1), "");
        type_keys(&mut app, "u");
        assert_eq!(app.table.cell(0, 1), "pending");
    }
    #[test]
    fn returning_to_unchanged_origin_cannot_repeat_its_value_as_an_edit() {
        let mut app = sample();
        app.cursor = (0, 0);
        type_keys(&mut app, "cwA");
        press(&mut app, KeyCode::Tab);
        type_keys(&mut app, "X");
        press(&mut app, KeyCode::BackTab);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.table.row_cells(0), ["A", "pendingX", "alpha"]);
        type_keys(&mut app, "j.");
        assert_eq!(app.table.cell(1, 0), "B");
        type_keys(&mut app, "u");
        assert_eq!(app.table.cell(0, 1), "pending");
        assert!(!app.history.can_undo());
    }
    #[test]
    fn enter_tracks_filtered_successor_and_esc_repeats_append() {
        let mut app = sample();
        app.apply_filter_expr("$status == \"pending\"".into())
            .unwrap();
        app.cursor.1 = 1;
        type_keys(&mut app, "cwok");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.current_phys_row(), Some(1));
        type_keys(&mut app, "u");
        app.cursor = (0, 2);
        type_keys(&mut app, "a!");
        press(&mut app, KeyCode::Esc);
        type_keys(&mut app, "j.");
        assert_eq!(app.table.cell(1, 2), "second!");
    }
    #[test]
    fn adjacent_character_and_multicolumn_insert_keep_unicode_intact() {
        let mut app = sample();
        app.cursor = (1, 0);
        type_keys(&mut app, "OZ");
        press(&mut app, KeyCode::Tab);
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::CONTROL));
        assert_eq!(text(&app), "p");
        press(&mut app, KeyCode::Tab);
        press(&mut app, KeyCode::Tab);
        app.paste_input("中e\u{301}");
        press(&mut app, KeyCode::Backspace);
        assert_eq!(text(&app), "中");
        press(&mut app, KeyCode::Enter);
        assert_eq!(app.table.row_cells(1), ["Z", "pending", "中"]);
        type_keys(&mut app, "u");
        assert_eq!(app.table.num_rows(), 3);
    }
}
