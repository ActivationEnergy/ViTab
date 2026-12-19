//! File navigation keeps table-local state and undo history in its owning pane.

use std::path::{Path, PathBuf};

use super::{App, Mode, TableFocus, archive, browser::Initial, clamp_detail_scroll};
use crate::table::{BioFormat, DataTable, LoadOptions, detect_delimiter};

/// Dormant tables never contain a second trail. A new jump after going back
/// abandons forward history, but modified buffers remain reachable by gf or :q.
#[derive(Debug, Default)]
pub(super) struct FileTrail {
    older: Vec<App>,
    newer: Vec<App>,
    modified: Vec<App>,
    pub(super) peer_paths: Vec<PathBuf>,
}

impl FileTrail {
    fn dormant(&self) -> impl Iterator<Item = &App> {
        self.older.iter().chain(&self.newer).chain(&self.modified)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.dormant().next().is_none()
    }

    pub(super) fn has_unsaved(&self) -> bool {
        self.dormant()
            .any(|app| app.history.has_unsaved_changes_for_quit())
    }

    pub(super) fn open_paths(&self) -> impl Iterator<Item = &Path> {
        self.dormant().flat_map(|app| {
            app.source_path
                .as_deref()
                .into_iter()
                .chain(app.protected_output_paths())
        })
    }

    pub(super) fn protects(&self, target: &Path) -> bool {
        self.open_paths()
            .chain(self.peer_paths.iter().map(PathBuf::as_path))
            .any(|path| crate::writer::is_same_path(path, target))
    }

    pub(super) fn branch(&mut self) {
        self.modified.extend(self.newer.drain(..).filter(|app| {
            app.history.has_unsaved_changes_for_quit()
                || app.table.has_cell_edits()
                || app.history.has_edited_buffer()
        }));
    }

    fn take_open(&mut self, path: &Path, member: Option<&str>) -> Option<App> {
        for entries in [&mut self.older, &mut self.newer, &mut self.modified] {
            if let Some(index) = entries.iter().position(|app| app.is_open_table(path, member)) {
                return Some(entries.remove(index));
            }
        }
        None
    }
}

fn load_table(path: PathBuf, member: Option<String>, initial: Option<&Initial>) -> Result<App, String> {
    if !path.metadata().map_err(|e| e.to_string())?.is_file() {
        return Err("Expected a regular file".into());
    }
    let staged = member.as_deref().map(|name| archive::materialize(&path, name)).transpose()?;
    let input = staged.as_deref().unwrap_or(path.as_path());
    let defaults = Initial::default();
    let options = initial.unwrap_or(&defaults);
    let mut opts = options.opts;
    let plain_opts = opts;
    let (table, workbook, filetype_source) = if crate::excel::is_excel_path(input) {
        let (table, workbook) = crate::excel::load_excel_sheet(input, options.sheet.as_ref(), opts.has_header)
            .map_err(|err| err.to_string())?;
        (table, Some(workbook), crate::filetype::FiletypeSource::Workbook)
    } else {
        if options.sheet.is_some() || options.pick_sheet {
            return Err("Choose an Excel workbook to use --sheet".into());
        }
        if !options.explicit {
            opts.delimiter = detect_delimiter(input);
            opts.delimiter = crate::table::detect_file_delimiter(input, opts);
        }
        let outcome = DataTable::from_path_with_format(
            input,
            opts,
            crate::filetype::InputFormat::Auto,
            options.explicit,
        )
        .map_err(|err| err.to_string())?;
        opts.delimiter = outcome.table.delimiter();
        let src = if member.is_some() {
            crate::filetype::FiletypeSource::Archive
        } else {
            outcome.filetype_source
        };
        (outcome.table, None, src)
    };
    let format = table.bio_format();
    let (table, view, replaced, reports) = crate::ops::run_pipeline_with_reports(table, &options.ops)
        .map_err(|e| e.to_string())?;
    let protected = crate::filetype::ProtectedSource::from_path(&path, format);
    let origin = crate::filetype::InputOrigin {
        requested_format: crate::filetype::InputFormat::Auto,
        plain_opts,
        explicit_delimiter: options.explicit,
        explicit_header: None,
        explicit_quote: None,
        is_stdin: false,
        source_path: Some(path.clone()),
        canonical_source_path: std::fs::canonicalize(&path).ok(),
    };
    let mut app = super::build_tui_app(table, Some(path), format, view, opts, replaced);
    app.configure_input_context(origin, filetype_source, Some(protected));
    app.member = member.map(|name| archive::Member {
        name,
        _workbook: staged.filter(|_| workbook.is_some()),
    });
    app.excel_meta = workbook;
    if options.pick_sheet && app.excel_meta.as_ref().is_some_and(|m| m.sheets.len() > 1) {
        app.open_sheet_picker_modal();
    }
    if !reports.is_empty() {
        app.status_msg = Some(reports.join(" · "));
    }
    Ok(app)
}

impl App {
    /// Only offer the copy of the current VCF projection, never a range export
    /// or a previous revision with different cell values or row order.
    pub(super) fn editable_vcf_export(&self) -> Option<&Path> {
        if self.table.bio_format() != BioFormat::Vcf || self.view().transposed
            || self.history.has_unsaved_export()
        {
            return None;
        }
        let path = self.history.saved_edit_target()?;
        let name = path.file_name()?.to_str()?.to_ascii_lowercase();
        let stem = name.strip_suffix(".gz").unwrap_or(&name);
        (stem.ends_with(".tsv") || stem.ends_with(".csv")).then_some(path)
    }

    /// Delay the switch until the user asks for a structural edit. Ordinary
    /// exports still leave native VCF filters and field editing available.
    pub(super) fn open_export_for_insertion(&mut self) -> Result<(), String> {
        let Some(path) = self.editable_vcf_export().map(Path::to_owned) else {
            return Ok(());
        };
        if self.files.protects(&path) || self.comparison_peer_path.as_deref()
            .is_some_and(|peer| crate::writer::is_same_path(peer, &path))
        {
            return Err("Export already open · return to its table to add rows".into());
        }
        let mut opts = LoadOptions {
            delimiter: detect_delimiter(&path),
            has_header: self.table.headers().is_some(),
            ..LoadOptions::default()
        };
        let default_target = self.save_target.as_deref()
            .is_some_and(|saved| crate::writer::is_same_path(saved, &path));
        let actual = self.history.saved_edit_delimiter()
            .or_else(|| default_target.then_some(self.save_target_delimiter).flatten())
            .unwrap_or(opts.delimiter);
        if !matches!(actual, b'\t' | b',') {
            return Err("Adding rows needs Tab or comma · :saveas -t fresh.tsv then o".into());
        }
        let explicit = opts.delimiter != actual || crate::table::detect_file_delimiter(&path, opts) != actual;
        opts.delimiter = actual;
        let table = DataTable::from_path_with_explicit_delimiter(&path, opts, true)
            .map_err(|e| format!("Cannot reopen {}: {e}", path.display()))?;
        let view = self.view();
        let mut source = Vec::new();
        let mut exported = Vec::new();
        if table.num_rows() != view.row_indices.len()
            || table.num_cols() != view.col_order.len()
            || view.col_order.iter().enumerate()
                .any(|(i, &c)| table.col_name(i) != self.table.col_name(c))
            || view.row_indices.iter().enumerate().any(|(i, &row)| {
                self.table.row_cells_into(row as usize, &mut source);
                table.row_cells_into(i, &mut exported);
                view.col_order.iter().enumerate().any(|(j, &c)| source[c] != exported[j])
            })
        {
            return Err("Export differs from this view · save a fresh copy with :saveas new.tsv".into());
        }
        let mut next = App::new(table, Some(path.clone()), None);
        next.explicit_delimiter = explicit;
        next.cursor = self.cursor;
        next.table_focus = self.table_focus;
        next.scroll_offset = self.scroll_offset;
        if default_target {
            next.save_target_is_full = true;
            self.save_target_is_full = false;
            next.save_target = self.save_target.take();
            next.save_target_delimiter = self.save_target_delimiter.take();
        }
        if self
            .review_saved_path
            .as_deref()
            .is_some_and(|saved| crate::writer::is_same_path(saved, &path))
        {
            self.review_saved_path = None;
        }
        self.history.detach_export_path();
        self.files.branch();
        self.jump_list.discard_forward();
        let previous = self.switch_buffer(next);
        self.files.older.push(previous);
        Ok(())
    }

    /// A complete :w can be the only saved copy even without a :saveas target.
    pub(super) fn protected_output_paths(&self) -> impl Iterator<Item = &Path> {
        // A full review copy can outlive a later filtered export, and detached save targets
        // from prior filetype interpretations stay protected too.
        // Source paths are protected by the caller and can be compared directly.
        self.save_target
            .as_deref()
            .into_iter()
            .chain(self.history.saved_edit_target())
            .chain(
                self.review_saved_path
                    .as_deref()
                    .filter(|&p| Some(p) != self.source_path.as_deref()),
            )
            .chain(self.detached_saved_paths.iter().map(PathBuf::as_path))
    }

    pub(super) fn open_cell_file(&mut self) {
        let result = (|| {
            if self.table_focus != TableFocus::Data || self.current_phys_row().is_none() {
                return Err("Choose a data cell containing a file path".into());
            }
            let value = self.visible_cell(self.cursor.0, self.cursor.1);
            if value.is_empty() || value.chars().any(crate::is_unsafe_terminal_char) {
                return Err("Choose a single non-empty file path".into());
            }
            if let Some((zip, member)) = self.member_path(&value)? {
                return self.open_member_link(zip, member);
            }
            self.open_linked_path(self.resolve_cell_path(&value)?)
        })();
        if let Err(error) = result {
            self.status_msg = Some(error);
        }
    }

    pub(super) fn open_linked_path(&mut self, path: PathBuf) -> Result<(), String> {
        if path.is_dir() || archive::is_zip(&path) {
            return self.explore(Some(path));
        }
        self.open_table(path, None, None)
    }

    pub(super) fn is_open_table(&self, path: &Path, member: Option<&str>) -> bool {
        self.member.as_ref().map(|m| m.name.as_str()) == member && self.source_path
            .as_deref().is_some_and(|source| crate::writer::is_same_path(path, source))
    }

    pub(super) fn open_table(
        &mut self,
        path: PathBuf,
        member: Option<String>,
        initial: Option<&Initial>,
    ) -> Result<(), String> {
        if member.as_deref().is_some_and(|name| archive::is_zip(Path::new(name))) {
            return Err("Nested ZIP archives are not supported".into());
        }
        let same = |other: &Path| crate::writer::is_same_path(&path, other);
        if self.is_open_table(&path, member.as_deref()) {
            return Err("Already in this table".into());
        }
        let mut next = if let Some(open) = self.files.take_open(&path, member.as_deref()) {
            open
        } else {
            if self.comparison_peer_path.as_deref().is_some_and(same)
                || self.files.peer_paths.iter().any(|peer| same(peer))
            {
                return Err("File already open in the other pane · Ctrl+w w to switch".into());
            }
            // Different members of the same read-only archive are distinct tables.
            if self.protected_output_paths().any(same)
                || self.files.dormant().any(|app| {
                    app.protected_output_paths().any(same)
                        || (app.source_path.as_deref().is_some_and(same)
                            && (app.member.is_none() || member.is_none()))
                })
            {
                return Err("Path is used as a save target by an open table · save or switch from its table".into());
            }
            let source = member.clone().unwrap_or_else(|| path.display().to_string());
            load_table(path, member, initial).map_err(|err| format!("{err} · {source}"))?
        };
        let status = next.status_msg.take();
        self.files.branch();
        self.jump_list.discard_forward();
        let previous = self.switch_buffer(next);
        if initial.is_none() {
            self.files.older.push(previous);
        } else {
            self.status_msg = status.or_else(|| Some(":Ex browse files".into()));
        }
        if self.member.is_some() {
            self.status_msg = Some("ZIP · :saveas copy.tsv to save separately · :Ex browse".into());
        }
        Ok(())
    }

    /// Move a whole table, including its review baseline, without moving pane
    /// ownership, the shared register, or asynchronous render/preview identities.
    fn switch_buffer(&mut self, mut next: App) -> App {
        next.files = std::mem::take(&mut self.files);
        next.comparison_member = self.comparison_member;
        next.comparison_peer_path
            .clone_from(&self.comparison_peer_path);
        next.grid_yank.clone_from(&self.grid_yank);
        next.command_history.clone_from(&self.command_history);
        next.search_history.clone_from(&self.search_history);
        next.show_line_numbers = self.show_line_numbers;
        next.show_bars = self.show_bars;
        next.align_numeric = self.align_numeric;
        next.max_col_width = self.max_col_width;
        next.semantic_colors = self.semantic_colors;
        next.light_theme = self.light_theme;
        next.mono_theme = self.mono_theme;
        next.background_previews = self.background_previews;
        next.view_epoch = self.view_epoch.wrapping_add(1);
        next.last_interrupt = None;
        next.status_msg = Some("Ctrl+o back · Ctrl+i forward · :q close file".into());
        next.viewport_rows = self.viewport_rows;
        next.viewport_cols = self.viewport_cols;
        next.clamp_cursor_and_scroll();
        self.mode = Mode::Normal;
        self.clear_prefixes();
        std::mem::replace(self, next)
    }

    pub(super) fn jump_file(&mut self, forward: bool) -> bool {
        let target = if forward {
            self.files.newer.pop()
        } else {
            self.files.older.pop()
        };
        let Some(target) = target else { return false };
        let previous = self.switch_buffer(target);
        if forward {
            self.files.older.push(previous);
        } else {
            self.files.newer.push(previous);
        }
        true
    }

    pub(super) fn close_linked_file(&mut self) -> bool {
        let target = self
            .files
            .older
            .pop()
            .or_else(|| self.files.newer.pop())
            .or_else(|| self.files.modified.pop());
        let Some(target) = target else { return false };
        self.switch_buffer(target);
        self.status_msg = Some("Closed file".into());
        true
    }

    fn definition_error(&mut self, message: impl Into<String>) {
        if let Mode::RowDetail(detail) = &mut self.mode {
            detail.status_msg = Some(message.into());
        } else {
            self.status_msg = Some(message.into());
        }
    }

    pub(super) fn go_to_definition(&mut self) {
        if self.table_focus != TableFocus::Data {
            self.definition_error("Choose a data cell to inspect its definition");
            return;
        }
        let selected = match &self.mode {
            Mode::RowDetail(state) => {
                let Some(field) = state.display_rows().into_iter().nth(state.cursor) else {
                    self.definition_error("No field shown · H to show NA fields");
                    return;
                };
                Some(field)
            }
            _ => None,
        };
        let Some(column) = selected
            .as_ref()
            .map(|r| r.col_idx)
            .or_else(|| self.current_phys_col())
        else {
            self.definition_error("No field under cursor");
            return;
        };
        let origin = self.table.unpack_origin(column).cloned();
        let source = origin.as_ref().map_or(column, |info| info.source_phys_col);
        let name = self.table.col_name(source).unwrap_or("");
        let key = selected
            .as_ref()
            .and_then(|s| s.kv_key.as_deref())
            .or_else(|| origin.as_ref().map(|info| info.kv_key.as_str()));

        let mut definitions = Vec::new();
        if self.table.bio_format() == BioFormat::Vcf
            && let Some(row) = self.current_phys_row()
        {
            definitions = if name == "FILTER" {
                let value = self.table.cell(row as usize, column);
                self.table
                    .vcf_header_dict()
                    .map(|dict| {
                        value
                            .split(';')
                            .filter(|name| dict.filter.contains_key(*name))
                            .flat_map(|name| self.vcf_definitions("FILTER", name))
                            .collect()
                    })
                    .unwrap_or_default()
            } else if let Some(key) = key {
                self.vcf_definitions(if name == "INFO" { "INFO" } else { "FORMAT" }, key)
            } else {
                Vec::new()
            };
            if !definitions.is_empty() && origin.is_none() {
                self.show_meta_entries(definitions);
                return;
            }
        }

        if let Some(info) = origin {
            let Some(row) = self.current_phys_row() else {
                self.definition_error("Choose a record first");
                return;
            };
            let current = self.table.cell(row as usize, column).into_owned();
            let source_pairs =
                crate::kv::parse_kv_pairs_for_row(&self.table, row as usize, source, info.dialect);
            let values = source_pairs
                .iter()
                .filter(|p| p.key == info.kv_key)
                .map(|p| p.value.as_str())
                .collect::<Vec<_>>();
            let status = format!(
                "{} = {} · source {}: {}",
                info.kv_key,
                current,
                name,
                if values.is_empty() {
                    "key missing".to_string()
                } else {
                    values.join(", ")
                }
            );
            if !definitions.is_empty() {
                self.show_meta_entries(definitions);
                if let Mode::MetaDetail(detail) = &mut self.mode {
                    detail.status_msg = Some(status);
                }
                return;
            }
            self.open_row_detail();
            let height = self.list_viewport_rows();
            if let Mode::RowDetail(detail) = &mut self.mode {
                detail.hide_na = false;
                detail.fields[source].kv_pairs = Some(source_pairs);
                let rows = detail.display_rows();
                detail.cursor = rows
                    .iter()
                    .position(|r| r.col_idx == source && r.kv_key.as_ref() == Some(&info.kv_key))
                    .or_else(|| rows.iter().position(|r| r.col_idx == source))
                    .unwrap_or(0);
                detail.status_msg = Some(status);
                clamp_detail_scroll(detail, height);
            }
            return;
        }
        let Some(visible) = self.view().col_order.iter().position(|&c| c == column) else {
            self.definition_error("Field is hidden · close details and press _ to restore");
            return;
        };
        if self.table.headers().is_none() {
            self.definition_error(format!("Column {} · no header", visible + 1));
            return;
        }
        self.mode = Mode::Normal;
        if self.view().transposed {
            self.cursor = (visible, 0);
        } else {
            self.table_focus = TableFocus::Header;
            self.cursor = (0, visible);
        }
        self.scroll_offset.0 = 0;
        self.status_msg = None;
        self.clamp_cursor_and_scroll();
    }

    fn vcf_definitions(&self, section: &str, name: &str) -> Vec<crate::meta::MetaEntry> {
        let lines = self
            .table
            .raw_vcf_header()
            .into_iter()
            .flat_map(str::lines)
            .filter(|line| crate::meta::vcf_declares(line, section, name))
            .map(|line| line.to_string())
            .collect::<Vec<_>>();
        crate::meta::parse_meta_entries(&lines, BioFormat::Vcf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::{AppAction, ex::execute_ex_command};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn table(path: &Path, text: &str) -> App {
        std::fs::write(path, text).unwrap();
        App::new(
            DataTable::from_path(path, LoadOptions::default()).unwrap(),
            Some(path.to_owned()),
            None,
        )
    }

    fn key(app: &mut App, code: KeyCode) -> AppAction {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn keys(app: &mut App, keys: &str) {
        for ch in keys.chars() {
            key(app, KeyCode::Char(ch));
        }
    }

    fn jump(app: &mut App, key: char) {
        app.handle_key(KeyEvent::new(KeyCode::Char(key), KeyModifiers::CONTROL));
    }

    fn zz(app: &mut App) -> AppAction {
        assert_eq!(key(app, KeyCode::Char('Z')), AppAction::Continue);
        key(app, KeyCode::Char('Z'))
    }

    #[test]
    fn zz_does_not_rewrite_a_clean_or_missing_default_copy() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = table(&dir.path().join("input.tsv"), "id\tval\nA\t1\nB\t2\n");
        let saved = dir.path().join("saved.tsv.gz");
        execute_ex_command(&mut app, &format!("saveas {}", saved.display())).unwrap();
        let position = app.history.step_position();
        std::fs::remove_file(&saved).unwrap();
        assert_eq!(zz(&mut app), AppAction::Continue);
        assert!(!saved.exists());
        assert_eq!(app.history.step_position(), position);
        assert!(app.status_msg.as_deref().unwrap().contains(":q"));
        std::fs::write(&saved, "external").unwrap();
        assert_eq!(zz(&mut app), AppAction::Quit);
        assert_eq!(std::fs::read(&saved).unwrap(), b"external");
    }

    #[test]
    fn zz_does_not_copy_a_later_export_back_to_the_default_target() {
        let dir = tempfile::tempdir().unwrap();
        let data = "id\tval\nA\t1\n";
        let mut app = table(&dir.path().join("input.tsv"), data);
        let a = dir.path().join("a.tsv");
        let b = dir.path().join("b.tsv");
        execute_ex_command(&mut app, &format!("saveas {}", a.display())).unwrap();
        app.paste_input("edited");
        execute_ex_command(&mut app, &format!("w {}", b.display())).unwrap();
        let position = app.history.step_position();
        assert!(!app.history.has_unsaved_export());
        assert_eq!(zz(&mut app), AppAction::Continue);
        assert_eq!(app.history.step_position(), position);
        assert_eq!(app.history.saved_edit_target(), Some(b.as_path()));
        assert_eq!(app.save_target.as_deref(), Some(a.as_path()));
        assert_eq!(std::fs::read_to_string(&a).unwrap(), data);
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "id\tval\nedited\t1\n");
        assert_eq!(execute_ex_command(&mut app, "wq").unwrap(), AppAction::Quit);
        assert_eq!(std::fs::read(a).unwrap(), std::fs::read(b).unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn zz_requires_a_resolvable_alias_for_a_different_save_path() {
        let dir = tempfile::tempdir().unwrap();
        let original = "id\tval\nA\t1\n";
        let mut app = table(&dir.path().join("input.tsv"), original);
        let default = dir.path().join("copy.tsv");
        let other = dir.path().join("other");
        std::fs::create_dir_all(other.join("child")).unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(other.join("child"), &link).unwrap();
        let latest = link.join("../copy.tsv");
        std::fs::write(other.join("copy.tsv"), "old").unwrap();
        execute_ex_command(&mut app, &format!("saveas {}", default.display())).unwrap();
        app.paste_input("updated");
        execute_ex_command(&mut app, &format!("w! {}", latest.display())).unwrap();
        assert_eq!(std::fs::read_to_string(other.join("copy.tsv")).unwrap(), "id\tval\nupdated\t1\n");
        std::fs::remove_file(other.join("copy.tsv")).unwrap();
        assert!(!app.history.has_unsaved_export());
        assert_eq!(zz(&mut app), AppAction::Continue);
        assert_eq!(app.table.cell(0, 0), "updated");
        assert_eq!(std::fs::read_to_string(default).unwrap(), original);
        assert!(!latest.exists());
    }

    #[test]
    fn zz_keeps_the_table_open_after_a_range_only_saveas() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = table(&dir.path().join("input.tsv"), "id\tval\nA\t1\nB\t2\n");
        let partial = dir.path().join("first.tsv");
        execute_ex_command(&mut app, &format!("1saveas {}", partial.display())).unwrap();
        assert!(!app.history.has_unsaved_export());
        assert_eq!(zz(&mut app), AppAction::Continue);
        assert_eq!(std::fs::read_to_string(partial).unwrap(), "id\tval\nA\t1\n");
        assert_eq!(app.view().row_indices.len(), 2);
    }

    #[cfg(feature = "excel")]
    #[test]
    fn zz_closes_clean_excel_copy_but_keeps_unsaved_edits_open() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = table(&dir.path().join("input.tsv"), "id\tval\nA\t1\n");
        let saved = dir.path().join("saved.xlsx");
        execute_ex_command(&mut app, &format!("saveas! {}", saved.display())).unwrap();
        let before = std::fs::read(&saved).unwrap();
        app.paste_input("edited");
        let position = app.history.step_position();
        assert_eq!(zz(&mut app), AppAction::Continue);
        assert_eq!(app.history.step_position(), position);
        assert_eq!(app.table.cell(0, 0), "edited");
        assert!(app.history.has_unsaved_export());
        assert_eq!(std::fs::read(&saved).unwrap(), before);
        keys(&mut app, "u");
        std::fs::write(&saved, "external").unwrap();
        assert_eq!(zz(&mut app), AppAction::Quit);
        assert_eq!(std::fs::read(saved).unwrap(), b"external");
    }

    #[test]
    fn zz_closes_only_the_current_pane_or_linked_table() {
        let dir = tempfile::tempdir().unwrap();
        for split in [false, true] {
            let mut app = table(&dir.path().join("index.tsv"), "file\tval\nB.tsv\t1\n");
            let peer = table(&dir.path().join("B.tsv"), "id\tval\nB\t2\n");
            keys(&mut app, "l");
            app.paste_input("pending");
            if split {
                app.open_comparison(peer, &Default::default(), false, false).unwrap();
                jump(&mut app, 'w');
                keys(&mut app, "w");
            } else {
                keys(&mut app, "hgf");
            }
            assert_eq!(app.active_table_mut().table.cell(0, 0), "B");
            let saved = dir.path().join(format!("copy-{split}.tsv"));
            execute_ex_command(app.active_table_mut(), &format!("saveas {}", saved.display())).unwrap();
            std::fs::write(&saved, "external").unwrap();
            assert_eq!(zz(&mut app), AppAction::Continue);
            assert_eq!(app.table.cell(0, 1), "pending");
            assert!(app.history.has_unsaved_export());
            assert_eq!(std::fs::read(saved).unwrap(), b"external");
        }
    }

    #[cfg(unix)]
    #[test]
    fn zz_recognizes_path_aliases_and_a_transferred_vcf_copy() {
        let dir = tempfile::tempdir().unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
        let saved = alias.join("copy.tsv");
        let real = dir.path().join("copy.tsv");
        let source = dir.path().join("original.vcf");
        let original = include_str!("../../examples/synthetic-variants.example.vcf");
        for reopen in [false, true] {
            let mut app = table(&source, original);
            execute_ex_command(&mut app, &format!("saveas! {}", saved.display())).unwrap();
            execute_ex_command(&mut app, &format!("w {}", real.display())).unwrap();
            if reopen {
                keys(&mut app, "o");
                key(&mut app, KeyCode::Esc);
                assert_eq!(app.source_path.as_deref(), Some(real.as_path()));
                assert!(app.history.saved_edit_target().is_none());
            }
            std::fs::write(&real, "external").unwrap();
            if reopen {
                assert_eq!(zz(&mut app), AppAction::Continue);
                assert_eq!(app.source_path.as_ref(), Some(&source));
                assert!(app.files.is_empty());
            } else {
                assert_eq!(zz(&mut app), AppAction::Quit);
            }
            assert_eq!(std::fs::read(&real).unwrap(), b"external");
            assert_eq!(std::fs::read_to_string(&source).unwrap(), original);
        }
    }

    #[test]
    fn protected_exports_follow_their_own_checkpoints() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("data.tsv");
        let full = dir.path().join("full.tsv");
        let subset = dir.path().join("subset.tsv");
        let mut app = table(&source, "id\tscore\nA\t10\nB\t20\n");
        let write = |app: &mut App, command: &str, path: &Path| {
            execute_ex_command(app, &format!("{command} {}", path.display())).unwrap()
        };
        write(&mut app, "w", &full);
        app.apply_filter_expr("$score == 10".into()).unwrap();
        write(&mut app, "w", &subset);
        for path in [&full, &subset] {
            assert!(app.open_linked_path(path.clone()).is_err());
            assert!(execute_ex_command(&mut app, &format!("diffsplit {}", path.display())).is_err());
        }
        write(&mut app, "1,1w!", &full);
        assert!(app.review_saved.is_none());
        assert!(app.history.has_unsaved_export());
        assert_eq!(app.history.saved_edit_target(), Some(subset.as_path()));
        assert!(app.open_linked_path(subset.clone()).is_err());
        write(&mut app, "w!", &subset);
        assert!(!app.history.has_unsaved_export());
        assert!(app.open_linked_path(subset.clone()).is_err());
        write(&mut app, "1,1w!", &subset);
        assert!(app.history.saved_edit_target().is_none());
        assert!(app.history.saved_edit_delimiter().is_none());
        app.open_linked_path(subset).unwrap();
    }

    #[test]
    fn vcf_reopen_respects_the_written_delimiter_and_does_not_switch_on_failure() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("data.vcf");
        let original = include_str!("../../examples/synthetic-variants.example.vcf");
        let mut app = table(&source, original);
        let path = dir.path().join("copy.tsv");
        execute_ex_command(&mut app, &format!("saveas -d ' ' {}", path.display())).unwrap();
        keys(&mut app, "o");
        assert!(app.status_msg.as_deref().unwrap().contains("-t fresh.tsv"));
        assert!(app.files.is_empty());
        assert_eq!(app.source_path.as_ref(), Some(&source));
        assert_eq!(app.save_target.as_ref(), Some(&path));

        let mut app = table(&source, original);
        app.apply_filter_expr("$POS == 0".into()).unwrap();
        execute_ex_command(&mut app, &format!("w! -d , {}", path.display())).unwrap();
        keys(&mut app, "o");
        assert!(matches!(app.mode, Mode::CellEdit(_)), "{:?}", app.status_msg);
        assert_eq!(app.table.delimiter(), b',');
        assert!(app.explicit_delimiter);
        assert_eq!(app.table.num_cols(), 11);

        let mut app = table(&source, original);
        execute_ex_command(&mut app, "cut INFO").unwrap();
        execute_ex_command(&mut app, &format!("w! {}", path.display())).unwrap();
        keys(&mut app, "o");
        assert!(matches!(app.mode, Mode::CellEdit(_)), "{:?}", app.status_msg);
        assert_eq!(app.table.num_cols(), 1);
        assert_eq!(app.table.cell(0, 0), "DP=42;AF=0.24;DB");
    }

    #[cfg(unix)]
    #[test]
    fn vcf_export_transfers_default_target_across_path_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let alias = dir.path().join("alias");
        std::os::unix::fs::symlink(dir.path(), &alias).unwrap();
        let mut app = table(&dir.path().join("a.vcf"), include_str!("../../examples/synthetic-variants.example.vcf"));
        let saved = alias.join("copy.tsv");
        let real = dir.path().join("copy.tsv");
        execute_ex_command(&mut app, &format!("saveas {}", saved.display())).unwrap();
        execute_ex_command(&mut app, &format!("w {}", real.display())).unwrap();
        keys(&mut app, "oA");
        key(&mut app, KeyCode::Enter);
        assert!(!app.files.protects(&real));
        execute_ex_command(&mut app, "w").unwrap();
        assert_eq!(std::fs::read_to_string(&real).unwrap().lines().count(), 8);
    }

    #[test]
    fn vcf_row_insert_opens_the_saved_projection_and_preserves_the_native_table() {
        let directory = tempfile::tempdir().unwrap();
        let original = include_str!("../../examples/synthetic-variants.example.vcf");
        for (command, file) in [("saveas", "copy.tsv"), ("w", "out.csv.gz")] {
            let path = directory.path().join("original.vcf");
            let target = directory.path().join(file);
            let mut app = table(&path, original);
            execute_ex_command(&mut app, "filter $CHROM == \"demo1\"").unwrap();
            execute_ex_command(&mut app, "cut ID,POS").unwrap();
            app.cursor = (1, 1);
            execute_ex_command(&mut app, &format!("{command} {}", target.display())).unwrap();
            assert_eq!(app.table.bio_format(), BioFormat::Vcf);
            keys(&mut app, "o");
            assert!(matches!(&app.mode, Mode::CellEdit(d) if d.inserting()), "{:?}", app.status_msg);
            assert_eq!(app.source_path.as_ref(), Some(&target));
            assert_eq!(app.cursor, (1, 1));
            assert_eq!(app.visible_dims(), (3, 2));
            app.paste_input("200");
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.table.cell(2, 1), "200");
            assert_eq!(app.table.cell(3, 0), "demo003");
            let write = if command == "saveas" { "w" } else { "w!" };
            execute_ex_command(&mut app, write).unwrap();
            let saved = DataTable::from_path(&target, app.load_opts).unwrap();
            assert_eq!(saved.cell(2, 1), "200");
            assert_eq!(saved.num_rows(), 4);
            jump(&mut app, 'o');
            assert_eq!(app.source_path.as_ref(), Some(&path));
            assert_eq!(app.table.bio_format(), BioFormat::Vcf);
            assert_eq!(app.visible_dims(), (3, 2));
            assert_eq!(std::fs::read_to_string(path).unwrap(), original);
        }
    }

    #[test]
    fn vcf_row_insert_rejects_changed_copy_or_stale_view() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("original.vcf");
        let target = directory.path().join("copy.tsv");
        let mut app = table(&path, include_str!("../../examples/synthetic-variants.example.vcf"));
        execute_ex_command(&mut app, &format!("w {}", target.display())).unwrap();
        let text = std::fs::read_to_string(&target).unwrap();
        std::fs::write(&target, text.replace("demo002", "changed")).unwrap();
        keys(&mut app, "O");
        assert!(app.status_msg.as_deref().unwrap().contains("differs"));
        assert_eq!(app.source_path.as_ref(), Some(&path));
        assert!(app.files.is_empty());
        std::fs::write(&target, &text).unwrap();
        app.apply_filter_expr("$POS < 300".into()).unwrap();
        keys(&mut app, "o");
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.table.bio_format(), BioFormat::Vcf);
        assert_eq!(std::fs::read_to_string(target).unwrap(), text);
    }

    #[test]
    fn linked_tables_retain_both_dirty_buffers_and_their_jumps() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("list.tsv");
        let mut app = table(&path, "id\tfile\n1\tnone\n2\tresult 甲.csv\n");
        std::fs::write(
            dir.path().join("result 甲.csv"),
            "id,name\n1,first\n2,second\n",
        )
        .unwrap();
        app.apply_filter_expr("$id == 2".into()).unwrap();
        app.paste_input("2");
        keys(&mut app, "lgf");
        assert_eq!(app.table.cell(0, 1), "first");
        assert_eq!(app.table.delimiter(), b',');
        assert!(execute_ex_command(&mut app, "qa").is_err());
        assert!(execute_ex_command(&mut app, &format!("w! {}", path.display())).is_err());
        keys(&mut app, "jl");
        app.paste_input("edited");
        keys(&mut app, "gd");
        assert_eq!(app.table_focus, TableFocus::Header);
        jump(&mut app, 'o');
        assert_eq!(app.cursor, (1, 1));
        assert_eq!(app.table_focus, TableFocus::Data);
        jump(&mut app, 'o');
        assert_eq!(app.visible_dims(), (1, 2));
        assert_eq!(app.cursor, (0, 1));
        assert_eq!(app.source_path.as_ref(), Some(&path));
        assert!(execute_ex_command(&mut app, "qa").is_err());
        jump(&mut app, 'i');
        assert_eq!(app.table.cell(1, 1), "edited");
        jump(&mut app, 'i');
        assert_eq!(app.table_focus, TableFocus::Header);
        jump(&mut app, 'o');
        keys(&mut app, "u");
        assert_eq!(app.table.cell(1, 1), "second");
        keys(&mut app, ":q");
        assert_eq!(key(&mut app, KeyCode::Enter), AppAction::Continue);
        assert_eq!(app.source_path.as_ref(), Some(&path));
        assert!(app.history.has_unsaved_export());
        assert!(app.files.is_empty());
    }

    #[test]
    fn linked_table_cannot_overwrite_another_tables_only_saved_copy() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = table(&dir.path().join("index.tsv"), "file\tname\nB.tsv\tone\n");
        std::fs::write(dir.path().join("B.tsv"), "name\nother\n").unwrap();
        let saved = dir.path().join("saved.tsv");
        keys(&mut app, "l");
        app.paste_input("edited");
        execute_ex_command(&mut app, &format!("w {}", saved.display())).unwrap();
        assert!(app.save_target.is_none());
        keys(&mut app, "hgf");
        assert_eq!(app.table.cell(0, 0), "other");
        assert!(execute_ex_command(&mut app, &format!("w! {}", saved.display())).is_err());
        assert!(std::fs::read_to_string(saved).unwrap().contains("edited"));
    }

    #[test]
    fn comparison_tracks_peer_save_targets_even_without_view_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = table(&dir.path().join("left.tsv"), "id\tname\n1\tone\n");
        let right = table(&dir.path().join("right.tsv"), "id\tname\n1\ttwo\n");
        app.open_comparison(right, &Default::default(), false, false)
            .unwrap();
        let saved = dir.path().join("saved.tsv");
        let latest = dir.path().join("latest.tsv");
        keys(&mut app, "l");
        app.paste_input("edited");
        for (cmd, path) in [("saveas", &saved), ("w", &latest)] {
            keys(&mut app, &format!(":{cmd} {}", path.display()));
            key(&mut app, KeyCode::Enter);
            assert!(std::fs::read_to_string(path).unwrap().contains("edited"));
        }
        jump(&mut app, 'w');
        keys(&mut app, "w");
        assert!(app.active_right());
        for path in [&saved, &latest] {
            let command = format!("w! {}", path.display());
            assert!(execute_ex_command(app.active_table_mut(), &command).is_err());
            assert!(std::fs::read_to_string(path).unwrap().contains("edited"));
        }
    }

    #[test]
    fn directory_picker_preserves_path_and_failed_launch_adds_no_history() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = table(
            &dir.path().join("index.tsv"),
            "path\nmissing.tsv\nfolder/\n",
        );
        std::fs::create_dir(dir.path().join("folder")).unwrap();
        std::fs::write(dir.path().join("folder/name.tsv"), "id\nrow\n").unwrap();
        keys(&mut app, "gf");
        assert!(app.status_msg.as_ref().unwrap().contains("missing.tsv"));
        assert!(app.files.is_empty());
        keys(&mut app, "jgf");
        assert!(matches!(app.mode, Mode::Files(_)));
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.cursor, (1, 0));
        keys(&mut app, "gf");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.table.cell(0, 0), "row");
        jump(&mut app, 'o');
        assert_eq!(app.cursor, (1, 0));
    }

    #[test]
    fn detail_role_controls_consume_local_prefixes() {
        let dir = tempfile::tempdir().unwrap();
        for prefix in ["c", "g"] {
            let mut app = table(&dir.path().join("roles.tsv"), "id\tval\nA\t1\nB\t2\n");
            key(&mut app, KeyCode::Enter);
            keys(&mut app, prefix);
            key(&mut app, KeyCode::Tab);
            assert_eq!(app.pending_key(), None);
            assert!(matches!(&app.mode, Mode::RowDetail(d) if !d.pending_g()));
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.table_focus, TableFocus::Header);
            keys(&mut app, "w");
            assert_eq!(app.mode, Mode::Normal);
            assert_eq!(app.table.col_name(0), Some("A"));
        }
    }

    #[test]
    fn detail_definition_errors_stay_with_the_selected_field() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = table(&dir.path().join("detail.tsv"), "id\tval\nA\t1\nNA\tNA\n");
        execute_ex_command(&mut app, "cut id").unwrap();
        key(&mut app, KeyCode::Enter);
        keys(&mut app, "jgd");
        assert!(matches!(&app.mode, Mode::RowDetail(d) if d.cursor == 1
            && d.status_msg.as_deref().is_some_and(|msg| msg.contains("hidden"))));
        keys(&mut app, "]H");
        for action in ["gd", "i", "cw", "o"] {
            keys(&mut app, action);
            assert!(matches!(&app.mode, Mode::RowDetail(d) if d.display_rows().is_empty()
                && d.status_msg.as_deref().is_some_and(|msg| msg.contains("show"))), "{action}");
            assert_eq!(app.current_phys_row(), Some(1));
        }
        keys(&mut app, "Hgd");
        assert_eq!(app.table_focus, TableFocus::Header);
        assert_eq!(app.mode, Mode::Normal);
    }

    #[test]
    fn hidden_origin_and_vcf_definition_are_reachable_and_reversible() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = table(
            &dir.path().join("sample.tsv"),
            "id\tattributes\nA\tTag=x;Other=y\n",
        );
        execute_ex_command(&mut app, "unpack attributes:Other").unwrap();
        app.cursor = (0, 1);
        app.paste_input("new");
        keys(&mut app, "gd");
        let Mode::RowDetail(detail) = &app.mode else {
            panic!("source")
        };
        let rows = detail.display_rows();
        assert_eq!(rows[detail.cursor].kv_key.as_deref(), Some("Other"));
        assert_eq!(rows[detail.cursor].value, "y");
        assert!(detail.status_msg.as_ref().unwrap().contains("new"));
        jump(&mut app, 'o');
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.cursor, (0, 1));
        jump(&mut app, 'i');
        assert!(matches!(app.mode, Mode::RowDetail(_)));

        let mut app = table(
            &dir.path().join("example.vcf"),
            include_str!("../../tests/fixtures/vcf-filter.vcf"),
        );
        execute_ex_command(&mut app, "unpack +INFO:DP").unwrap();
        app.cursor = (0, 7);
        app.paste_input("DP=10");
        app.cursor = (0, 8);
        app.paste_input("42");
        keys(&mut app, "gd");
        let Mode::MetaDetail(meta) = &app.mode else {
            panic!("definition")
        };
        assert!(meta.entries[0].raw.starts_with("##INFO=<ID=DP,"));
        assert_eq!(
            meta.status_msg.as_deref(),
            Some("DP = 42 · source INFO: 10")
        );
        jump(&mut app, 'o');
        assert_eq!(app.cursor, (0, 8));
        assert!(matches!(app.mode, Mode::Normal));
        jump(&mut app, 'i');
        assert!(matches!(app.mode, Mode::MetaDetail(_)));
    }

    #[test]
    fn linked_comparison_preserves_the_peer_and_checks_dormant_changes() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = table(&dir.path().join("left.tsv"), "file\tid\nB.tsv\t1\n");
        let right = table(&dir.path().join("right.tsv"), "file\tid\nC.tsv\t1\n");
        std::fs::write(dir.path().join("B.tsv"), "file\tid\naaa\t2\n").unwrap();
        app.open_comparison(right, &Default::default(), false, false)
            .unwrap();
        keys(&mut app, "l");
        app.paste_input("20");
        keys(&mut app, "hgf");
        assert_eq!(app.table.cell(0, 0), "aaa");
        keys(&mut app, ":qa");
        assert_eq!(key(&mut app, KeyCode::Enter), AppAction::Continue);
        jump(&mut app, 'w');
        keys(&mut app, "w");
        assert_eq!(app.active_table_mut().table.cell(0, 0), "C.tsv");
        let command = format!("w! {}", dir.path().join("left.tsv").display());
        assert!(execute_ex_command(app.active_table_mut(), &command).is_err());
        jump(&mut app, 'w');
        keys(&mut app, "w");
        jump(&mut app, 'o');
        assert_eq!(app.table.cell(0, 1), "20");
        keys(&mut app, ":qa!");
        assert_eq!(key(&mut app, KeyCode::Enter), AppAction::Quit);
    }

    #[test]
    fn new_jump_discards_forward_route_but_not_unsaved_data() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = table(&dir.path().join("index.tsv"), "file\nB.tsv\nC.tsv\n");
        for name in ["B.tsv", "C.tsv"] {
            std::fs::write(dir.path().join(name), "x\noriginal\n").unwrap();
        }
        keys(&mut app, "gf");
        app.paste_input("dirty");
        jump(&mut app, 'o');
        keys(&mut app, "G");
        jump(&mut app, 'i');
        assert_eq!(app.table.cell(1, 0), "C.tsv");
        keys(&mut app, "gf");
        assert!(execute_ex_command(&mut app, "qa").is_err());
        jump(&mut app, 'o');
        keys(&mut app, "kgf");
        assert_eq!(app.table.cell(0, 0), "dirty");
        keys(&mut app, ":qa!");
        assert_eq!(key(&mut app, KeyCode::Enter), AppAction::Quit);
    }
}
