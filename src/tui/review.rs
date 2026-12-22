//! Read-only checkpoints and a field-level review of data edits, independent of view filters.
use super::{App, AppAction, Mode, theme::Theme, widgets::{sanitize_single_line, truncate_to_width}};
use crate::{ops::TableView, table::{BioFormat, DataTable}};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    style::Modifier,
    widgets::{Clear, Paragraph, Wrap},
};
use std::{
    collections::{BTreeSet, HashSet},
    sync::Arc,
};

#[derive(Debug)]
pub(super) struct Checkpoint {
    table: DataTable,
    removed: Arc<BTreeSet<u32>>,
}
impl Checkpoint {
    pub(super) fn capture(table: &DataTable, view: &TableView) -> Arc<Self> {
        Arc::new(Self {
            table: table.buffer_snapshot(),
            removed: view.removed_records.clone(),
        })
    }
}
#[derive(Debug)]
enum Entry {
    Field {
        row: usize,
        col: usize,
        outside: bool,
    },
    Structure(String),
}
#[derive(Debug)]
pub(super) struct Review {
    opened: bool,
    base: Arc<Checkpoint>,
    entries: Vec<Entry>,
    cursor: usize,
    expanded: bool,
    pending: Option<char>,
    message: Option<String>,
}

fn same_column_identity(original: &DataTable, current: &DataTable, col: usize) -> bool {
    if col >= original.num_cols() || col >= current.num_cols() {
        return false;
    }
    if col < original.base_num_cols() && col < current.base_num_cols() {
        return true;
    }
    crate::table::ColumnIdentity::capture(original, col).matches_physical(current, col)
}

// A round trip through the role chooser sets RowLayout::edited even after the
// original coordinates are restored. Only compare physical coordinates here.
fn same_review_rows(original: &DataTable, current: &DataTable) -> bool {
    let (old, new) = (original.row_layout(), current.row_layout());
    original.row_storage() == current.row_storage()
        && original.base_num_cols() == current.base_num_cols()
        && old.data_start == new.data_start
        && old.has_header == new.has_header
}

fn record_role_changes(original: &DataTable, current: &DataTable, entries: &mut Vec<Entry>) {
    // Native formats can have inferred column names without a source header.
    if !original.has_source_record_layout() || !current.has_source_record_layout() {
        return;
    }
    let (old, new) = (original.row_layout(), current.row_layout());
    let header_changed = original.headers().is_some() != current.headers().is_some();
    // Only the same source supports pairing by record number. A stripped
    // header or a rewritten preamble can also remove those source positions.
    if original.row_storage() != current.row_storage()
        || old.has_header != original.headers().is_some()
        || new.has_header != current.headers().is_some()
        || original.has_edited_meta() || current.has_edited_meta()
    {
        if header_changed {
            let action = if current.headers().is_some() { "added" } else { "removed" };
            entries.push(Entry::Structure(format!("Header {action}")));
        }
        return;
    }

    // Only the intervals between these boundaries can change role, even
    // when a single action reclassifies millions of source records.
    let role = |layout: crate::table::RowLayout, record| {
        if record < layout.metadata_count() {
            "Metadata"
        } else if record < layout.data_start {
            "Header"
        } else {
            "Data"
        }
    };
    let mut boundaries = [old.metadata_count(), old.data_start, new.metadata_count(), new.data_start];
    boundaries.sort_unstable();
    for pair in boundaries.windows(2) {
        let (start, end) = (pair[0], pair[1]);
        let (from, to) = (role(old, start), role(new, start));
        if start < end && from != to {
            let records = if end == start + 1 {
                format!("record {end}")
            } else {
                format!("records {}–{end}", start + 1)
            };
            entries.push(Entry::Structure(format!("Source {records} · {from} → {to}")));
        }
    }
}

// Keep the differing part visible even for long names or lines with a shared prefix.
fn change_preview(before: Option<&str>, after: Option<&str>) -> String {
    let [a, b] = preview_values(before, after, 26);
    format!("{a} → {b}")
}

pub(super) fn preview_values(before: Option<&str>, after: Option<&str>, width: usize) -> [String; 2] {
    let (a, b) = (before.unwrap_or_default(), after.unwrap_or_default());
    let skip = if a.len().max(b.len()) <= width {
        0
    } else {
        a.chars().zip(b.chars()).take_while(|(a, b)| a == b).count()
            .saturating_sub((width.saturating_sub(5) / 2).min(8))
    };
    let preview = |value: Option<&str>| match value {
        None => "∅".to_string(),
        Some("") => "\"\"".to_string(),
        Some(value) => {
            let mut text = if skip == 0 { String::new() } else { "…".to_string() };
            text.extend(value.chars().skip(skip).take(width + 1).flat_map(char::escape_debug));
            truncate_to_width(&sanitize_single_line(&text), width)
        }
    };
    [preview(before), preview(after)]
}

fn first_metadata_change<S: AsRef<str>>(
    mut original: impl Iterator<Item = S>,
    mut current: impl Iterator<Item = S>,
) -> Option<Entry> {
    let mut line = 1;
    loop {
        let (old, new) = (original.next(), current.next());
        match (old.as_ref().map(AsRef::as_ref), new.as_ref().map(AsRef::as_ref)) {
            (None, None) => return None,
            (Some(a), Some(b)) if a == b => line += 1,
            (a, b) => return Some(Entry::Structure(format!(
                "File metadata · line {line} · {}", change_preview(a, b)
            ))),
        }
    }
}

/// Resolve path roles before an atomic replacement can change path resolution.
pub(super) struct ExportTarget {
    review: bool,
    pub default: bool,
    previous_export: bool,
    source: bool,
}

impl ExportTarget {
    pub fn new(app: &App, target: &std::path::Path) -> Self {
        let matches = |path: &std::path::Path| crate::writer::is_same_path(path, target);
        Self {
            review: app.review_saved_path.as_deref().is_some_and(matches),
            default: app.save_target.as_deref().is_some_and(matches),
            previous_export: app.history.is_saved_edit_target(target),
            source: app.source_path.as_deref().is_some_and(matches),
        }
    }

    pub fn protects_full_copy(&self, app: &App) -> bool {
        self.review || self.source || (self.default && app.save_target_is_full)
    }

    pub fn other_bed_result(&self, app: &App) -> bool {
        app.table.bio_format() == crate::table::BioFormat::Bed
            && ((self.default && app.save_target_bed.as_ref()
                .is_some_and(|saved| !app.table.matches_row_coordinates(saved)))
                || (self.review && app.review_saved.as_ref()
                    .is_some_and(|base| !app.table.matches_row_coordinates(&base.table.row_coordinates()))))
    }

    /// A visible export can cover all edits without replacing the complete review baseline.
    /// Resolve both checkpoints independently, only after writing successfully.
    pub fn finish(
        self, app: &mut App, path: &std::path::Path, delimiter: Option<u8>,
        full: bool, covers_edits: bool,
    ) {
        if self.default || app.save_target.as_deref() == Some(path) {
            app.save_target_bed = (app.table.bio_format() == crate::table::BioFormat::Bed)
                .then(|| app.table.row_coordinates());
            app.save_target_is_full = full;
        }
        if full && covers_edits {
            app.review_saved = Some(Checkpoint::capture(&app.table, app.view()));
            app.review_saved_interpretation_id = app.history.current_interpretation_id();
            app.review_saved_path = if self.source {
                app.source_path.clone()
            } else {
                Some(path.to_path_buf())
            };
        } else if self.review {
            app.review_saved = None;
            app.review_saved_path = None;
            app.history.invalidate_export_revision();
        }
        if covers_edits && (full || !self.review) {
            app.history.mark_file_saved(&app.table, path, delimiter);
        } else if self.previous_export {
            app.history.invalidate_file_save();
        }
    }
}

impl App {
    pub(super) fn start_review(&mut self, which: &str) -> Result<(), String> {
        let mode = match which.trim() {
            "" => 0u8,       // default (saved in current interpretation, or read-only interpretation baseline)
            "saved" => 1u8,  // explicit saved baseline
            "opened" => 2u8, // opened baseline
            _ => return Err("Usage: :diffself [saved|opened]".into()),
        };
        let opened = mode == 2;
        let cur_interp = self.history.current_interpretation_id();
        let base = if opened {
            if cur_interp != 0 {
                return Err(
                    "Filetype interpretation changed since opening — undo (u) to review against opened file, or use :diffself for the current interpretation"
                        .into(),
                );
            }
            self.review_opened.clone()
        } else if self.review_saved_interpretation_id == cur_interp {
            self.review_saved
                .clone()
                .ok_or("Saved checkpoint overwritten · use :diffself opened")?
        } else if mode == 1 {
            return Err(
                "Saved baseline belongs to a different filetype interpretation — save a copy in this interpretation or undo (u) to compare"
                    .into(),
            );
        } else if let Some(root_table) = self.history.current_interpretation_root_table() {
            // Read-only same-interpretation baseline for edits made after `:set ft=`, without
            // mutating the disk-save checkpoint (`review_saved` / `review_saved_path`).
            let root_view = TableView::initial(&root_table);
            Checkpoint::capture(&root_table, &root_view)
        } else {
            return Err(
                "Saved baseline belongs to a different filetype interpretation — save a copy or undo (u) to compare"
                    .into(),
            );
        };
        let original = &base.table;
        let mut entries = Vec::new();
        record_role_changes(original, &self.table, &mut entries);
        if same_review_rows(original, &self.table) {
            let matching: Vec<_> = (0..self.table.num_cols())
                .map(|col| same_column_identity(original, &self.table, col))
                .collect();
            let old = original.snapshot_cell_edits();
            let current = self.table.snapshot_cell_edits();
            let mut cells = BTreeSet::new();
            let start = self.table.row_layout().data_start;
            for (&record, values) in old.iter().chain(current.iter()) {
                let Some(row) = record.checked_sub(start) else {
                    continue;
                };
                if row >= self.table.num_rows() {
                    continue;
                }
                for &(col, _) in values.iter() {
                    if matching.get(col) == Some(&true) {
                        cells.insert((row, col));
                    }
                }
            }
            // A structural editor can materialize values in a snapshot column
            // without replacing the underlying records or leaving sparse edits.
            let prior = original.snapshot_extra_columns();
            for (index, current) in self.table.snapshot_extra_columns().iter().enumerate() {
                let col = self.table.base_num_cols() + index;
                if let Some(old) = prior.get(index)
                    && matching[col]
                    && !old.values.ptr_eq(&current.values)
                {
                    for row in 0..self.table.num_rows() {
                        if original.cell(row, col) != self.table.cell(row, col) {
                            cells.insert((row, col));
                        }
                    }
                }
            }
            let visible: HashSet<_> = self.view().row_indices.iter().copied().collect();
            let columns: HashSet<_> = self.view().col_order.iter().copied().collect();
            if original.num_cols() != self.table.num_cols() || matching.contains(&false) {
                entries.push(Entry::Structure(format!(
                    "Column layout changed · {} → {} fields",
                    original.num_cols(),
                    self.table.num_cols()
                )));
            }
            if original.headers().is_some() == self.table.headers().is_some() {
                for (col, &matched) in matching.iter().enumerate() {
                    let (old, new) = (original.col_name(col), self.table.col_name(col));
                    if matched && old != new {
                        entries.push(Entry::Structure(format!(
                            "Column {} · {}", col + 1, change_preview(old, new)
                        )));
                    }
                }
            }
            for row in self.view().removed_records.difference(&base.removed) {
                entries.push(Entry::Structure(format!(
                    "Record {} removed from view",
                    u64::from(*row) + 1
                )));
            }
            for row in base.removed.difference(&self.view().removed_records) {
                entries.push(Entry::Structure(format!(
                    "Record {} returned to view",
                    u64::from(*row) + 1
                )));
            }
            for (row, col) in cells {
                if original.cell(row, col) != self.table.cell(row, col) {
                    entries.push(Entry::Field {
                        row,
                        col,
                        outside: !visible.contains(&(row as u32)) || !columns.contains(&col),
                    });
                }
            }
        } else {
            if !self.view().removed_records.is_empty() || !base.removed.is_empty() {
                entries.push(Entry::Structure(format!(
                    "Rebuilt table · {} excluded records in current data ({} at baseline)",
                    self.view().removed_records.len(),
                    base.removed.len()
                )));
            }
            let comparison = crate::file_diff::compare(original, &self.table, &Default::default())?;
            if comparison.schema_changed() {
                entries.push(Entry::Structure("Column layout changed".into()));
            }
            for &idx in &comparison.changed_rows {
                let pair = &comparison.rows[idx];
                let label =
                    |r: Option<usize>| r.map_or_else(|| "—".into(), |r| (r + 1).to_string());
                entries.push(Entry::Structure(format!(
                    "{} Record {} → {} · structural edit, use u",
                    pair.kind.symbol(),
                    label(pair.left),
                    label(pair.right)
                )));
            }
        }
        // Inspect the raw records so that blank separators and metadata beyond
        // the display limit still count, without cloning the entire preamble.
        let metadata = if original.bio_format() == BioFormat::Standard
            && self.table.bio_format() == BioFormat::Standard
        {
            first_metadata_change(original.standard_metadata_records(), self.table.standard_metadata_records())
        } else {
            first_metadata_change(original.meta_lines().iter(), self.table.meta_lines().iter())
        };
        if let Some(change) = metadata {
            entries.insert(0, change);
        }
        self.mode = Mode::Normal;
        self.clear_prefixes();
        self.status_msg = None;
        self.review = Some(Review {
            opened,
            base,
            entries,
            cursor: 0,
            expanded: false,
            pending: None,
            message: None,
        });
        Ok(())
    }

    pub(super) fn handle_review_key(&mut self, key: KeyEvent) -> AppAction {
        let mut panel = self.review.take().unwrap();
        let pending = panel.pending.take();
        let last = panel.entries.len().saturating_sub(1);
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        panel.message = None;
        match key.code {
            KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                if panel.expanded {
                    panel.expanded = false
                } else {
                    return AppAction::Continue;
                }
            }
            KeyCode::Esc | KeyCode::Char('q') if plain => {
                if panel.expanded {
                    panel.expanded = false
                } else if pending.is_none() {
                    return AppAction::Continue;
                }
            }
            KeyCode::Char('[' | ']' | 'd') if plain => {
                if let KeyCode::Char(ch) = key.code {
                    panel.pending = Some(ch)
                }
            }
            KeyCode::Down | KeyCode::Char('j') => panel.cursor = (panel.cursor + 1).min(last),
            KeyCode::Up | KeyCode::Char('k') => panel.cursor = panel.cursor.saturating_sub(1),
            KeyCode::Char('c') if pending == Some(']') => {
                panel.cursor = (panel.cursor + 1).min(last)
            }
            KeyCode::Char('c') if pending == Some('[') => {
                panel.cursor = panel.cursor.saturating_sub(1)
            }
            KeyCode::Enter => panel.expanded = !panel.expanded,
            KeyCode::Char('u') | KeyCode::Char('r')
                if key.code == KeyCode::Char('u') && plain
                    || key.code == KeyCode::Char('r')
                        && key.modifiers.contains(KeyModifiers::CONTROL) =>
            {
                self.traverse_history(key.code == KeyCode::Char('r'));
                return self.refresh_review(panel);
            }
            KeyCode::Char('o') if pending == Some('d') && plain => {
                self.last_table_edit = None;
                if let Some(&Entry::Field { row, col, .. }) = panel.entries.get(panel.cursor) {
                    let base = &panel.base.table;
                    let result = self.editable_column(col).and_then(|()| {
                        if !same_review_rows(base, &self.table)
                            || !same_column_identity(base, &self.table, col)
                        {
                            return Err("Field identity unavailable · use u".into());
                        }
                        self.commit_cell_changes(
                            vec![(row, col, base.cell(row, col).into_owned())],
                            self.cursor,
                            "Restore reviewed value".into(),
                        )
                    });
                    match result {
                        Ok(_) => return self.refresh_review(panel),
                        Err(e) => panel.message = Some(e),
                    }
                } else {
                    panel.message = Some("Only mapped fields can be restored · u undo".into())
                }
            }
            _ => {}
        }
        self.review = Some(panel);
        AppAction::Continue
    }
    fn refresh_review(&mut self, old: Review) -> AppAction {
        if let Err(e) = self.start_review(if old.opened { "opened" } else { "saved" }) {
            self.status_msg = Some(e);
        } else if let Some(panel) = &mut self.review {
            panel.cursor = old.cursor.min(panel.entries.len().saturating_sub(1));
        }
        AppAction::Continue
    }
}

impl Review {
    pub(super) fn draw(&self, f: &mut Frame, area: Rect, app: &App, t: Theme) {
        let hidden = self
            .entries
            .iter()
            .filter(|e| matches!(e, Entry::Field { outside: true, .. }))
            .count();
        let name = if self.opened { "opened" } else { "saved" };
        let title = format!(
            " Review vs {name} · {} changes · {hidden} outside · view {}×{} ",
            self.entries.len(),
            app.visible_dims().0,
            app.visible_dims().1
        );
        let block = t.modal_block(&title, t.accent_cyan);
        let inner = block.inner(area);
        f.render_widget(Clear, area);
        f.render_widget(block, area);
        if inner.height < 2 {
            return;
        }
        let h = inner.height as usize - 1;
        let top = (self.cursor + 1).saturating_sub(h);
        let describe = |entry: &Entry, full: bool| match entry {
            Entry::Structure(msg) => msg.clone(),
            &Entry::Field { row, col, outside } => {
                let field = app.table.col_name(col).unwrap_or("Field");
                let before = self.base.table.cell(row, col);
                let after = app.table.cell(row, col);
                let label = format!(
                    "{}  Row {} · {} {}",
                    if outside { "[outside]" } else { "" },
                    row + 1,
                    col + 1,
                    sanitize_single_line(field)
                );
                if full {
                    format!("{label}\n\nOriginal\n{before:?}\n\nCurrent\n{after:?}")
                } else {
                    format!("{label}    {before:?} → {after:?}")
                }
            }
        };
        if self.entries.is_empty() {
            f.render_widget(
                Paragraph::new("No data changes · q back").style(t.base_style()),
                inner,
            );
        } else if self.expanded {
            f.render_widget(
                Paragraph::new(describe(&self.entries[self.cursor], true))
                    .wrap(Wrap { trim: false })
                    .style(t.base_style()),
                inner,
            );
        } else {
            for (i, entry) in self.entries.iter().enumerate().skip(top).take(h) {
                let style = if i == self.cursor {
                    t.base_style().add_modifier(Modifier::REVERSED)
                } else {
                    t.base_style()
                };
                f.render_widget(
                    Paragraph::new(describe(entry, false)).style(style),
                    Rect::new(inner.x, inner.y + (i - top) as u16, inner.width, 1),
                );
            }
        }
        let hint = self
            .message
            .as_deref()
            .unwrap_or("]c/[c jump · Enter detail · do restore · u undo · q back");
        f.render_widget(
            Paragraph::new(hint).style(t.base_style().fg(t.accent_cyan)),
            Rect::new(inner.x, inner.bottom() - 1, inner.width, 1),
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::LoadOptions;
    #[test]
    fn structural_change_preview_distinguishes_literal_whitespace() {
        assert_eq!(change_preview(Some("## DP\t42"), Some("## DP 42")), "## DP\\t42 → ## DP 42");
    }

    #[test]
    fn review_separates_marked_scope_from_removed_records() {
        let data = b"id\tstatus\nA\tone\nB\ttwo\nC\tthree\nD\tfour\n";
        let t = DataTable::from_reader(&data[..], false, LoadOptions::default()).unwrap();
        let mut app = App::new(t, None, None);
        for ch in " jddgm".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(app.view().row_indices.len(), 1);
        app.start_review("opened").unwrap();
        assert!(matches!(app.review.as_ref().unwrap().entries.as_slice(),
            [Entry::Structure(msg)] if msg.contains("Record 2 removed")));
    }

    #[test]
    fn partial_exports_do_not_rebase_or_make_hidden_edits_unrecoverable() {
        let t = DataTable::from_reader(
            &b"id\tstatus\nA\tone\nB\ttwo\n"[..],
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let mut app = App::new(t, None, None);
        app.commit_cell_changes(vec![(0, 1, "new".into())], (0, 1), "edit".into())
            .unwrap();
        app.apply_filter_expr("$id == \"B\"".into()).unwrap();
        let temp = tempfile::tempdir().unwrap();
        let cmd =
            |app: &mut App, input: &str| super::super::ex::execute_ex_command(app, input).unwrap();
        cmd(
            &mut app,
            &format!("w {}", temp.path().join("partial.tsv").display()),
        );
        cmd(&mut app, "diffself");
        assert!(matches!(
            app.review.as_ref().unwrap().entries.as_slice(),
            [Entry::Field { outside: true, .. }]
        ));
        for ch in "douq".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(app.table.cell(0, 1), "new");
        cmd(&mut app, "clear");
        cmd(
            &mut app,
            &format!("w {}", temp.path().join("all.tsv").display()),
        );
        cmd(&mut app, "diffself");
        assert!(app.review.as_ref().unwrap().entries.is_empty());
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        cmd(&mut app, "diffself opened");
        assert_eq!(app.review.as_ref().unwrap().entries.len(), 1);
    }

    #[test]
    fn filtered_visible_edit_write_preserves_review_saved_and_initial_overwrite_invalidates() {
        let temp = tempfile::tempdir().unwrap();
        let src = temp.path().join("data.tsv");
        std::fs::write(&src, "id\tstatus\nA\tone\nB\ttwo\n").unwrap();
        let load = || DataTable::from_path(&src, LoadOptions::default()).unwrap();
        let cmd =
            |app: &mut App, input: &str| super::super::ex::execute_ex_command(app, input).unwrap();

        // Case 1: Filtered `:w subset.tsv` with all edited cells visible does NOT rebase review_saved.
        let mut app = App::new(load(), Some(src.clone()), None);
        app.commit_cell_changes(vec![(0, 1, "changed".into())], (0, 1), "edit".into())
            .unwrap();
        app.apply_filter_expr("$id == \"A\"".into()).unwrap();
        let subset = temp.path().join("subset.tsv");
        cmd(&mut app, &format!("w {}", subset.display()));
        cmd(&mut app, "diffself");
        assert_eq!(app.review.as_ref().unwrap().entries.len(), 1);
        // Ctrl+c closes :diffself unconditionally even with pending prefix.
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert!(app.review.is_none());

        // Case 2: Overwriting initial source file with partial view invalidates review_saved & blocks :q.
        cmd(&mut app, &format!("w! {}", src.display()));
        assert!(super::super::ex::execute_ex_command(&mut app, "diffself").is_err());
        assert!(super::super::ex::execute_ex_command(&mut app, "q").is_err());

        // Case 3: Overwriting initial file via :1,1w! before any full :w invalidates review_saved.
        std::fs::write(&src, "id\tstatus\nA\tone\nB\ttwo\n").unwrap();
        let mut app2 = App::new(load(), Some(src.clone()), None);
        cmd(&mut app2, &format!("1,1w! {}", src.display()));
        assert!(super::super::ex::execute_ex_command(&mut app2, "diffself").is_err());
        assert!(super::super::ex::execute_ex_command(&mut app2, "q").is_err());
    }

    #[test]
    fn diffself_reports_role_changes_even_when_records_are_identical() {
        use crate::tui::row_roles::RowRole;

        let raw = b"id\tvalue\nA\t1\nB\t2\n";
        for (has_header, role, expected, reverse) in [
            (true, RowRole::Data, "Header → Data", "Data → Header"),
            (false, RowRole::Header, "Data → Header", "Header → Data"),
            (true, RowRole::Metadata, "Header → Metadata", "Metadata → Header"),
        ] {
            let opts = LoadOptions { has_header, ..LoadOptions::default() };
            let t = DataTable::from_reader(raw.as_slice(), false, opts).unwrap();
            let mut app = App::new(t, None, None);
            app.apply_row_role(0, role).unwrap();
            let check = |app: &mut App, which: &str, expected: Option<&str>| {
                app.start_review(which).unwrap();
                let panel = app.review.take().unwrap();
                if let Some(expected) = expected {
                    assert!(panel.entries.iter().any(|entry| {
                        matches!(entry, Entry::Structure(msg) if msg.contains(expected))
                    }), "{which} expected {expected}: {:?}", panel.entries);
                } else {
                    assert!(panel.entries.is_empty(), "{which}: {:?}", panel.entries);
                }
            };
            check(&mut app, "saved", Some(expected));
            let dir = tempfile::tempdir().unwrap();
            let saved = dir.path().join("copy.tsv");
            super::super::ex::execute_ex_command(&mut app, &format!("saveas {}", saved.display())).unwrap();
            check(&mut app, "saved", None);
            check(&mut app, "opened", Some(expected));
            app.traverse_history(false);
            check(&mut app, "opened", None);
            check(&mut app, "saved", Some(reverse));
            app.traverse_history(true);
            check(&mut app, "saved", None);
        }
    }

    #[test]
    fn diffself_groups_source_role_ranges_and_keeps_blank_separators_in_the_count() {
        use crate::tui::row_roles::RowRole;

        let raw = b"## first\n\nid\tv\nA\t1\nB\t2\nC\t3\nD\t4\n";
        let t = DataTable::from_reader(raw.as_slice(), false, LoadOptions::default()).unwrap();
        let mut app = App::new(t, None, None);
        app.apply_row_role(5, RowRole::Header).unwrap();
        app.start_review("opened").unwrap();
        let panel = app.review.take().unwrap();
        for expected in [
            "Source record 3 · Header → Metadata",
            "Source records 4–5 · Data → Metadata",
            "Source record 6 · Data → Header",
        ] {
            assert!(panel.entries.iter().any(|e| matches!(e, Entry::Structure(s) if s == expected)),
                "{expected}: {:?}", panel.entries);
        }
    }

    #[test]
    fn diffself_ignores_layout_bookkeeping_and_unrelated_rebuilds() {
        use crate::tui::row_roles::RowRole;

        let raw = b"## note\n\nid\tvalue\nA\t1\nB\t2\n";
        let t = DataTable::from_reader(raw.as_slice(), false, LoadOptions::default()).unwrap();
        let mut app = App::new(t, None, None);
        app.apply_row_role(2, RowRole::Data).unwrap();
        app.apply_row_role(2, RowRole::Header).unwrap();
        app.start_review("opened").unwrap();
        assert!(app.review.take().unwrap().entries.is_empty());
        app.insert_editor_row(2, 0, "C".into()).unwrap();
        app.start_review("opened").unwrap();
        let panel = app.review.take().unwrap();
        assert!(!panel.entries.is_empty());
        assert!(!panel.entries.iter().any(|e| matches!(e, Entry::Structure(s)
            if s.starts_with("Source record") || s.starts_with("Header"))));
    }

    #[test]
    fn diffself_does_not_treat_inferred_headers_as_source_records() {
        let data = b"chr1\t0\t10\nchr1\t12\t18\n";
        let t = DataTable::from_reader_with_format(
            data.as_slice(), false, LoadOptions::default(), BioFormat::Bed,
        ).unwrap();
        assert!(t.headers().is_some());
        assert_eq!(t.row_layout().data_start, 0);
        let mut app = App::new(t, None, None);
        app.start_review("opened").unwrap();
        assert!(app.review.unwrap().entries.is_empty());
    }

    #[test]
    fn diffself_previews_the_first_raw_metadata_difference_safely() {
        let raw = b"## note\n\n## tag=old\nid\tval\nA\t1\n";
        let t = DataTable::from_reader(raw.as_slice(), false, LoadOptions::default()).unwrap();
        let mut app = App::new(t, None, None);
        app.apply_meta_lines_change(
            vec!["## note".into(), String::new(), "## tag=new\x1b[31m".into()],
            "change metadata".into(),
        ).unwrap();
        app.start_review("opened").unwrap();
        let [Entry::Structure(msg)] = app.review.as_ref().unwrap().entries.as_slice() else {
            panic!("expected a single metadata difference");
        };
        assert!(msg.contains("3") && msg.contains("tag=old") && msg.contains("tag=new"), "{msg}");
        assert!(!msg.contains('\x1b'));
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert!(app.review.as_ref().unwrap().entries.is_empty());
    }

    #[test]
    fn diffself_tracks_and_restores_field_edits_after_header_rename_or_strip() {
        let send = |app: &mut App, seq: &str| {
            for ch in seq.chars() {
                let code = match ch {
                    '\n' => KeyCode::Enter,
                    '\x1b' => KeyCode::Esc,
                    _ => KeyCode::Char(ch),
                };
                app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
            }
        };

        // Case 1: Base column rename (`id` -> `gene`) + cell edit (`A` -> `X`)
        let t1 = DataTable::from_reader(b"id\tval\nA\t1\nB\t2\n".as_slice(), false, LoadOptions::default()).unwrap();
        let mut app1 = App::new(t1, None, None);
        send(&mut app1, "kcwgene\njcwX\n");
        assert_eq!(app1.table.col_name(0), Some("gene"));
        assert_eq!(app1.table.cell(0, 0), "X");
        super::super::ex::execute_ex_command(&mut app1, "diffself").unwrap();
        let entries1 = &app1.review.as_ref().unwrap().entries;
        assert!(entries1.iter().any(|e| matches!(e, Entry::Structure(s) if s.contains("id → gene"))));
        let field_idx = entries1
            .iter()
            .position(|e| matches!(e, Entry::Field { row: 0, col: 0, .. }))
            .expect("field change must be reported in renamed column");
        app1.review.as_mut().unwrap().cursor = field_idx;
        send(&mut app1, "do");
        assert_eq!(app1.table.cell(0, 0), "A");

        // Case 2: Header strip (`kdd`) + cell edit (`A` -> `X`)
        let t2 = DataTable::from_reader(b"id\tval\nA\t1\nB\t2\n".as_slice(), false, LoadOptions::default()).unwrap();
        let mut app2 = App::new(t2, None, None);
        send(&mut app2, "kddcwX\n");
        assert!(app2.table.headers().is_none());
        assert_eq!(app2.table.cell(0, 0), "X");
        super::super::ex::execute_ex_command(&mut app2, "diffself").unwrap();
        let entries2 = &app2.review.as_ref().unwrap().entries;
        let field_idx2 = entries2
            .iter()
            .position(|e| matches!(e, Entry::Field { row: 0, col: 0, .. }))
            .expect("field change must be reported after header strip");
        app2.review.as_mut().unwrap().cursor = field_idx2;
        send(&mut app2, "do");
        assert_eq!(app2.table.cell(0, 0), "A");
    }
}
