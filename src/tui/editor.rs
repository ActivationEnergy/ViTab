//! Round trip an ordinary table buffer through Vim without editing the source file.

use std::{
    borrow::Cow,
    collections::{HashMap, HashSet},
    fs::File,
    io::{self, BufRead, BufReader, BufWriter, Read, Seek, Write},
    num::NonZeroU32,
    path::PathBuf,
    process::{Command, ExitStatus},
};

#[cfg(unix)]
use std::io::IsTerminal;

use tempfile::{Builder, TempDir};

use super::{App, Mode, TUI_OWNS_TERMINAL, TableFocus, TerminalSession};
use crate::{
    compress::{format_byte_limit, max_decompress_bytes},
    ops::TableView,
    table::{DataTable, ExtraColumn, PackedCol},
    writer::{ExportScope, resolve_inclusive_range, write_delimited, write_delimited_row},
};

/// The rows and columns sent to Vim.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VimScope {
    View,
    All,
    Selection(ExportScope),
}

pub(super) fn supports_buffer(app: &App) -> bool {
    app.table.has_source_record_layout()
        && app.excel_meta.is_none()
        && matches!(app.table.delimiter(), b'\t' | b',')
        && app.table.quote() == Some(b'"')
}

pub(super) fn check_buffer(app: &App) -> Result<(), String> {
    if !supports_buffer(app) {
        return Err(
            "Vim editing supports ordinary TSV and CSV buffers with standard quoting".into(),
        );
    }
    Ok(())
}

pub(super) fn parse_args(
    args: &str,
    range: Option<ExportScope>,
) -> Result<(VimScope, Option<NonZeroU32>), String> {
    let mut scope = None;
    let mut line = None;
    let usage = || "Usage: :vi [--view|--all] [+LINE] (LINE starts at 1)".to_owned();
    for arg in args.split_whitespace() {
        match arg {
            "--view" if scope.is_none() => scope = Some(VimScope::View),
            "--all" if scope.is_none() => scope = Some(VimScope::All),
            arg if arg.starts_with('+') && line.is_none() => {
                let number = &arg[1..];
                line = Some(
                    number
                        .bytes()
                        .all(|byte| byte.is_ascii_digit())
                        .then(|| number.parse::<NonZeroU32>().ok())
                        .flatten()
                        .ok_or_else(usage)?,
                );
            }
            _ => return Err(usage()),
        }
    }
    let scope = match range {
        None => scope.unwrap_or(VimScope::View),
        Some(range) if scope.is_none() => match range {
            ExportScope::AllVisible => VimScope::View,
            _ => VimScope::Selection(range),
        },
        Some(_) => return Err("Choose either a selection or --view/--all".into()),
    };
    Ok((scope, line))
}

struct VimSelection {
    rows: Vec<u32>,
    cols: Vec<usize>,
    col_end: usize,
}

#[derive(Clone, Copy)]
struct AxisInsertion {
    at: usize,
    count: usize,
}

impl AxisInsertion {
    fn shifted(self, original: usize) -> usize {
        original + if original >= self.at { self.count } else { 0 }
    }

    fn original(self, shifted: usize) -> Option<usize> {
        if shifted < self.at {
            Some(shifted)
        } else if shifted >= self.at + self.count {
            Some(shifted - self.count)
        } else {
            None
        }
    }

    fn inserted(self) -> std::ops::Range<usize> {
        self.at..self.at + self.count
    }
}

struct SelectionEdit {
    table: DataTable,
    view: TableView,
    rows: AxisInsertion,
    cols: AxisInsertion,
}

impl VimSelection {
    fn capture(view: &TableView, scope: ExportScope) -> io::Result<Self> {
        if view.transposed {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "Use :transpose to return to the normal layout before editing a selection",
            ));
        }
        let (rows, cols) = match scope {
            ExportScope::RowRange(r1, r2) => (
                resolve_inclusive_range(r1, r2, view.row_indices.len()),
                0..view.col_order.len(),
            ),
            ExportScope::RectBlock { r1, r2, c1, c2 } => (
                resolve_inclusive_range(r1, r2, view.row_indices.len()),
                resolve_inclusive_range(c1, c2, view.col_order.len()),
            ),
            _ => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "Expected a row range or visual selection",
                ));
            }
        };
        if rows.is_empty() || cols.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The selection has no cells",
            ));
        }
        let mut unique = HashSet::with_capacity(cols.len());
        if !view.col_order[cols.clone()].iter().all(|col| unique.insert(*col)) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "The selection includes the same source column more than once. Select one copy of each column.",
            ));
        }
        Ok(Self {
            rows: view.row_indices[rows].to_vec(),
            col_end: cols.end,
            cols: view.col_order[cols].to_vec(),
        })
    }

    fn write(&self, table: &DataTable, output: &mut File) -> io::Result<()> {
        let mut output = BufWriter::new(output);
        for &row in &self.rows {
            write_delimited_row(
                &mut output,
                self.cols.iter().map(|&col| table.cell(row as usize, col)),
                table.delimiter(),
                false,
                false,
            )?;
        }
        output.flush()
    }

    fn replace_cells(
        &self,
        table: &DataTable,
        view: &TableView,
        edited: &DataTable,
    ) -> Result<Option<SelectionEdit>, String> {
        let rows = AxisInsertion {
            at: *self.rows.last().expect("nonempty selection") as usize + 1,
            count: edited.num_rows().saturating_sub(self.rows.len()),
        };
        let cols = AxisInsertion {
            at: *self.cols.last().expect("nonempty selection") + 1,
            count: edited.num_cols().saturating_sub(self.cols.len()),
        };
        let row_count = table.num_rows().saturating_add(rows.count);
        if row_count > u32::MAX as usize {
            return Err("Vim selection exceeds the supported row limit".into());
        }
        let col_count = table
            .num_cols()
            .checked_add(cols.count)
            .ok_or("Vim selection exceeds the supported column limit")?;
        let changed = rows.count != 0
            || cols.count != 0
            || self.rows.iter().enumerate().any(|(r, &row)| {
                self.cols
                    .iter()
                    .enumerate()
                    .any(|(c, &col)| table.cell(row as usize, col) != edited.cell(r, c))
            });
        if !changed {
            return Ok(None);
        }

        // Match by the physical coordinates captured when opening Vim, even if the view
        // was filtered, sorted, or had its columns rearranged.
        let selected_rows: HashMap<_, _> = self
            .rows
            .iter()
            .map(|&row| rows.shifted(row as usize))
            .chain(rows.inserted())
            .enumerate()
            .map(|(r, row)| (row, r))
            .collect();
        let mut selected_cols = vec![None; col_count];
        for (c, col) in self
            .cols
            .iter()
            .map(|&col| cols.shifted(col))
            .chain(cols.inserted())
            .enumerate()
        {
            selected_cols[col] = Some(c);
        }

        let mut names = HashSet::new();
        if cols.count != 0 {
            names.extend(
                (0..table.num_cols())
                    .filter_map(|c| table.col_name(c))
                    .map(str::to_owned),
            );
        }
        let inserted_names: Vec<_> = cols
            .inserted()
            .map(|col| {
                let mut name = format!("col_{}", col + 1);
                while !names.insert(name.clone()) {
                    name.push('_');
                }
                name
            })
            .collect();
        let old_base = table.base_num_cols();
        let base_width = cols.shifted(old_base);
        let mut next = if rows.count != 0
            || base_width != old_base
            || selected_cols[..base_width].iter().any(Option::is_some)
        {
            let mut text = Vec::new();
            if table.headers().is_some() {
                let mut headers: Vec<_> = (0..base_width)
                    .map(|col| {
                        if let Some(original) = cols.original(col) {
                            table.declared_base_column_name(original)
                        } else {
                            Some(inserted_names[col - cols.at].as_str())
                        }
                    })
                    .collect();
                while headers.last() == Some(&None) {
                    headers.pop();
                }
                write_delimited_row(
                    &mut text,
                    headers
                        .into_iter()
                        .map(|header| Cow::Borrowed(header.unwrap_or(""))),
                    table.delimiter(),
                    false,
                    false,
                )
                .map_err(|err| err.to_string())?;
            }
            let mut fields = Vec::new();
            for row in 0..row_count {
                if let Some(original) = rows.original(row) {
                    table.base_row_prefix_into(original, old_base, &mut fields);
                } else {
                    fields.clear();
                }
                let edited_row = selected_rows.get(&row).copied();
                let values = (0..base_width).map(|c| match (edited_row, selected_cols[c]) {
                    (Some(r), Some(c)) => edited.cell(r, c),
                    _ => cols
                        .original(c)
                        .and_then(|c| fields.get(c).cloned())
                        .unwrap_or(Cow::Borrowed("")),
                });
                write_delimited_row(&mut text, values, table.delimiter(), false, false)
                    .map_err(|err| err.to_string())?;
            }
            table.replace_editor_buffer(
                String::from_utf8(text).expect("delimited table is UTF-8"),
                table.headers().is_some(),
            )?
        } else {
            table.buffer_snapshot()
        };

        let previous_extra = table.snapshot_extra_columns();
        let extra: Vec<_> = (base_width..col_count)
            .map(|col| {
                let original = cols
                    .original(col)
                    .map(|col| &previous_extra[col - old_base]);
                let mut column = original.cloned().unwrap_or_else(|| ExtraColumn {
                    name: inserted_names[col - cols.at].clone(),
                    values: PackedCol::from_strings(Vec::new(), 0),
                    origin: None,
                });
                if let Some(origin) = &mut column.origin {
                    origin.source_phys_col = cols.shifted(origin.source_phys_col);
                }
                if rows.count != 0 || selected_cols[col].is_some() || original.is_none() {
                    let values = (0..row_count)
                        .map(
                            |row| match (selected_rows.get(&row).copied(), selected_cols[col]) {
                                (Some(r), Some(c)) => edited.cell(r, c).into_owned(),
                                _ => rows
                                    .original(row)
                                    .and_then(|r| original.and_then(|col| col.values.get(r)))
                                    .unwrap_or("")
                                    .to_owned(),
                            },
                        )
                        .collect();
                    column.values = PackedCol::from_strings(values, row_count);
                }
                column
            })
            .collect();
        next.restore_extra_columns(&extra);

        let mut view = view.clone();
        if rows.count != 0 {
            let last = *self.rows.last().expect("nonempty selection");
            let mut base = Vec::with_capacity(view.base_row_indices.len() + rows.count);
            for &row in view.base_row_indices.iter() {
                base.push(rows.shifted(row as usize) as u32);
                if row == last {
                    base.extend(rows.inserted().map(|row| row as u32));
                }
            }
            view.base_row_indices = base.into();
            view.bookmarked_rows = view
                .bookmarked_rows
                .iter()
                .map(|&row| rows.shifted(row as usize) as u32)
                .collect();
            view.row_indices = view
                .row_indices
                .iter()
                .map(|&row| rows.shifted(row as usize) as u32)
                .collect();
        }
        if cols.count != 0 {
            for col in &mut view.col_order {
                *col = cols.shifted(*col);
            }
            if let Some(prefix) = &mut view.prefix_col_order {
                for col in prefix {
                    *col = cols.shifted(*col);
                }
            }
            let mut order = view.col_order.clone();
            let pos = self.col_end;
            order.splice(pos..pos, cols.inserted());
            if pos < view.pinned_cols {
                view.pinned_cols += cols.count;
            }
            view.apply_col_order(&next, order)
                .map_err(|err| err.to_string())?;
        }
        view.recompute(&next).map_err(|err| err.to_string())?;
        Ok(Some(SelectionEdit {
            table: next,
            view,
            rows,
            cols,
        }))
    }
}

struct VimBuffer {
    dir: TempDir,
    path: PathBuf,
    original: File,
    has_header: bool,
    selection: Option<VimSelection>,
}

impl VimBuffer {
    fn new(table: &DataTable, view: &TableView, scope: VimScope) -> io::Result<Self> {
        let dir = Builder::new().prefix("vitab-vim-").tempdir()?;
        let ext = if table.delimiter() == b',' {
            "csv"
        } else {
            "tsv"
        };
        let full_view;
        let (export, basename) = match scope {
            VimScope::View => (view, "view"),
            VimScope::All => {
                full_view = TableView::initial(table);
                (&full_view, "table")
            }
            VimScope::Selection(_) => (view, "selection"),
        };
        let selection = match scope {
            VimScope::Selection(range) => Some(VimSelection::capture(view, range)?),
            _ => None,
        };
        let path = dir.path().join(format!("{basename}.{ext}"));
        let mut original = tempfile::tempfile_in(dir.path())?;
        if let Some(selection) = &selection {
            selection.write(table, &mut original)?;
        } else {
            write_delimited(
                &mut original,
                table,
                export,
                ExportScope::AllVisible,
                table.delimiter(),
            )?;
        }
        original.rewind()?;
        io::copy(&mut original, &mut File::create(&path)?)?;
        original.rewind()?;
        Ok(Self {
            dir,
            path,
            original,
            has_header: selection.is_none() && table.headers().is_some() && !export.transposed,
            selection,
        })
    }

    fn command(&self, line: Option<NonZeroU32>) -> io::Result<Command> {
        let mut command = Command::new("vim");
        command.args([
            "-n",
            "-i",
            "NONE",
            "-c",
            "nnoremap <silent> <buffer> <F2> :update<Bar>qall<CR>",
            "-c",
            "inoremap <silent> <buffer> <F2> <Esc>:update<Bar>qall<CR>",
        ]);
        if let Some(line) = line {
            command.arg(format!("+{line}"));
        }
        command.arg("--").arg(&self.path);
        #[cfg(unix)]
        if !io::stdout().is_terminal() || !io::stderr().is_terminal() {
            let tty = std::fs::OpenOptions::new().write(true).open("/dev/tty")?;
            command.stdout(tty.try_clone()?).stderr(tty);
        }
        Ok(command)
    }

    fn read_saved(
        &mut self,
        table: &DataTable,
        status: ExitStatus,
    ) -> Result<Option<DataTable>, String> {
        if !std::fs::symlink_metadata(&self.path)
            .map_err(|err| err.to_string())?
            .is_file()
        {
            return Err("Vim buffer is not a regular file".into());
        }
        let mut edited = File::open(&self.path).map_err(|err| err.to_string())?;
        if same_bytes(&mut self.original, &mut edited).map_err(|err| err.to_string())? {
            return Ok(None);
        }
        if !status.success() {
            return Err(format!("Vim exited with {status}"));
        }
        edited.rewind().map_err(|err| err.to_string())?;
        let limit = max_decompress_bytes();
        let mut bytes = Vec::new();
        edited
            .take((limit as u64).saturating_add(1))
            .read_to_end(&mut bytes)
            .map_err(|err| err.to_string())?;
        if bytes.len() > limit {
            return Err(format!(
                "Vim buffer exceeds the input limit of {}",
                format_byte_limit(limit)
            ));
        }
        let text =
            String::from_utf8(bytes).map_err(|_| "Vim buffer is not valid UTF-8".to_owned())?;
        table.replace_editor_buffer(text, self.has_header).map(Some)
    }

    fn keep(self) -> PathBuf {
        let Self { dir, path, .. } = self;
        let _ = dir.keep();
        path
    }
}

fn same_bytes(original: &mut File, edited: &mut File) -> io::Result<bool> {
    if original.metadata()?.len() != edited.metadata()?.len() {
        return Ok(false);
    }
    let mut original = BufReader::new(original);
    let mut received = [0; 8192];
    loop {
        let expected = original.fill_buf()?;
        let len = expected.len();
        if len == 0 {
            return Ok(true);
        }
        edited.read_exact(&mut received[..len])?;
        if received[..len] != *expected {
            return Ok(false);
        }
        original.consume(len);
    }
}

impl TerminalSession {
    fn run_editor(&mut self, command: &mut Command) -> io::Result<io::Result<ExitStatus>> {
        self.terminal.show_cursor()?;
        crossterm::execute!(
            self.terminal.backend_mut(),
            crossterm::terminal::LeaveAlternateScreen
        )?;
        crossterm::terminal::disable_raw_mode()?;
        TUI_OWNS_TERMINAL.set(false);

        let status = command.status();

        crossterm::terminal::enable_raw_mode()?;
        TUI_OWNS_TERMINAL.set(true);
        crossterm::execute!(
            self.terminal.backend_mut(),
            crossterm::terminal::EnterAlternateScreen
        )?;
        self.terminal.hide_cursor()?;
        self.terminal.clear()?;
        Ok(status)
    }
}

pub(super) fn edit_in_vim(
    app: &mut App,
    session: &mut TerminalSession,
    scope: VimScope,
    line: Option<NonZeroU32>,
) -> io::Result<()> {
    let pane = app.active_table_mut();
    let (mut buffer, mut command) = match VimBuffer::new(&pane.table, pane.view(), scope)
        .and_then(|buffer| buffer.command(line).map(|command| (buffer, command)))
    {
        Ok(prepared) => prepared,
        Err(err) => {
            pane.status_msg = Some(format!("Cannot prepare Vim buffer: {err}"));
            return Ok(());
        }
    };
    let status = match session.run_editor(&mut command) {
        Ok(Ok(status)) => status,
        Ok(Err(err)) => {
            pane.status_msg = Some(format!("Cannot start Vim: {err}"));
            return Ok(());
        }
        Err(err) => {
            let path = buffer.keep();
            return Err(io::Error::new(
                err.kind(),
                format!("{err}. Vim buffer: {}", path.display()),
            ));
        }
    };
    match buffer.read_saved(&pane.table, status) {
        Ok(Some(table)) => {
            let imported = if let Some(selection) = &buffer.selection {
                match selection.replace_cells(&pane.table, pane.view(), &table) {
                    Ok(Some(edit)) => {
                        pane.apply_editor_selection(edit);
                        true
                    }
                    Ok(None) => {
                        pane.status_msg = Some("Vim selection unchanged".into());
                        false
                    }
                    Err(err) => {
                        let path = buffer.keep();
                        pane.status_msg = Some(format!(
                            "Cannot apply Vim selection · kept at {} · {err}",
                            path.display()
                        ));
                        false
                    }
                }
            } else {
                pane.apply_editor_buffer(table);
                true
            };
            if imported {
                app.refresh_file_diff();
            }
        }
        Ok(None) => {
            pane.status_msg = Some(if status.success() {
                "Vim buffer unchanged".into()
            } else {
                format!("Vim exited with {status} · buffer unchanged")
            });
        }
        Err(err) => {
            let path = buffer.keep();
            pane.status_msg = Some(format!(
                "Cannot import Vim buffer · kept at {} · {err}",
                path.display()
            ));
        }
    }
    Ok(())
}

impl App {
    fn apply_editor_buffer(&mut self, table: DataTable) {
        let mut view = TableView::initial(&table);
        view.wrap = self.view().wrap;
        self.history.set_current_cursor(self.cursor);
        self.history
            .push_replacement_buffer(view, (0, 0), &self.table, &table, "Vim edit".into());
        self.cursor = (0, 0);
        self.scroll_offset = (0, 0);
        self.finish_editor_edit(table);
        self.status_msg = Some("Vim edit imported · buffer replaced · u: undo".into());
    }

    fn apply_editor_selection(&mut self, edit: SelectionEdit) {
        self.history.set_current_cursor(self.cursor);
        if edit.cols.count == 0 {
            self.history.push_patched_buffer(
                edit.view,
                self.cursor,
                &self.table,
                &edit.table,
                "Vim selection".into(),
            );
        } else {
            self.history.push_replacement_buffer(
                edit.view,
                self.cursor,
                &self.table,
                &edit.table,
                "Vim selection".into(),
            );
        }
        self.finish_editor_edit(edit.table);
        self.status_msg = Some(if edit.rows.count == 0 && edit.cols.count == 0 {
            "Vim selection imported · u: undo".into()
        } else {
            format!(
                "Vim selection imported · +{} rows, +{} cols · u: undo",
                edit.rows.count, edit.cols.count
            )
        });
    }

    fn finish_editor_edit(&mut self, table: DataTable) {
        self.table = table;
        self.table_focus = TableFocus::Data;
        self.mode = Mode::Normal;
        self.last_search = None;
        self.search_position = None;
        self.last_table_edit = None;
        self.view_epoch = self.view_epoch.wrapping_add(1);
        self.refresh_file_metadata();
        self.clamp_cursor_and_scroll();
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::{table::LoadOptions, tui::ex::execute_ex_command};
    use std::os::unix::process::ExitStatusExt;

    fn table(text: &str) -> DataTable {
        DataTable::from_reader(text.as_bytes(), false, LoadOptions::default()).unwrap()
    }

    #[test]
    fn vim_region_rejects_duplicate_physical_columns_but_accepts_one_occurrence() {
        let mut app = App::new(table("id\tvalue\nx\toriginal\n"), None, None);
        execute_ex_command(&mut app, "cut id,value,value").unwrap();
        let result = VimSelection::capture(app.view(), ExportScope::RowRange(0, 0));
        assert!(matches!(result, Err(error) if error.to_string().contains("same source column")));
        let selection = VimSelection::capture(
            app.view(),
            ExportScope::RectBlock { r1: 0, r2: 0, c1: 2, c2: 2 },
        ).unwrap();
        let edit = selection.replace_cells(
            &app.table, app.view(), &DataTable::from_reader(b"changed\n".as_slice(), false,
                LoadOptions { has_header: false, ..Default::default() }).unwrap(),
        ).unwrap().unwrap();
        assert_eq!(edit.view.col_order, vec![0, 1, 1]);
        assert_eq!(edit.table.cell(0, 1), "changed");
    }

    #[test]
    fn vim_round_trip_edits_the_full_table_and_preserves_older_view_history() {
        let text = "## report\nname\tcount\nnorth\t1\nsouth\t2\n";
        let mut app = App::new(table(text), None, None);
        app.apply_filter_expr("$name == north".into()).unwrap();
        execute_ex_command(&mut app, "cut name").unwrap();
        let mut buffer = VimBuffer::new(&app.table, app.view(), VimScope::All).unwrap();
        assert_eq!(
            std::fs::read_to_string(&buffer.path).unwrap(),
            "name\tcount\nnorth\t1\nsouth\t2\n"
        );
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
        assert_eq!(app.view().col_order, [0]);
        let edited = "region\tcount\tnote\nnorth\t3\t\"a\tb\"\nsouth\t2\t\"a\nb\"\nwest\t4\tnew\n";
        std::fs::write(&buffer.path, edited).unwrap();
        let replacement = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        app.apply_editor_buffer(replacement);
        assert_eq!(app.table.meta_lines(), ["## report"]);
        assert_eq!(app.table.col_name(0), Some("region"));
        assert_eq!(app.table.cell(1, 2), "a\nb");
        assert_eq!(app.view().col_order, [0, 1, 2]);
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1, 2]);
        assert!(app.history.has_unsaved_export());
        assert!(
            execute_ex_command(&mut app, "cli")
                .unwrap_err()
                .contains("Vim edits")
        );

        app.traverse_history(false);
        assert_eq!(app.table.col_name(0), Some("name"));
        assert_eq!(app.table.cell(0, 1), "1");
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
        assert_eq!(app.view().col_order, [0]);
        assert_eq!(app.view().filter_rules.len(), 1);
        app.traverse_history(false);
        assert_eq!(app.view().col_order, [0, 1]);
        app.traverse_history(true);
        app.traverse_history(true);
        assert_eq!(app.table.col_name(0), Some("region"));
        assert_eq!(app.table.cell(2, 0), "west");
    }

    #[test]
    fn unchanged_unsuccessful_and_malformed_edits_are_not_imported() {
        let original = table("name\tvalue\nA\t1\n");
        let view = TableView::initial(&original);
        let mut buffer = VimBuffer::new(&original, &view, VimScope::View).unwrap();
        assert!(
            buffer
                .read_saved(&original, ExitStatus::from_raw(0))
                .unwrap()
                .is_none()
        );
        let mut malformed = VimBuffer::new(&original, &view, VimScope::View).unwrap();
        std::fs::write(&malformed.path, "name\tvalue\nA\t\"unfinished\nB\t2\n").unwrap();
        assert!(
            malformed
                .read_saved(&original, ExitStatus::from_raw(0))
                .unwrap_err()
                .contains("Invalid quoted field")
        );
        let mut canceled = VimBuffer::new(&original, &view, VimScope::View).unwrap();
        std::fs::write(&canceled.path, "name\tvalue\nA\t8\n").unwrap();
        assert!(
            canceled
                .read_saved(&original, ExitStatus::from_raw(1 << 8))
                .unwrap_err()
                .contains("Vim exited")
        );
        assert_eq!(original.cell(0, 1), "1");
    }

    #[test]
    fn vim_and_substitution_restore_their_own_buffer_edits() {
        let mut app = App::new(table("name\tvalue\nA\t1\nB\t2\n"), None, None);
        execute_ex_command(&mut app, "%s/2/20/").unwrap();
        assert_eq!(app.table.cell(1, 1), "20");
        let backup = tempfile::tempdir().unwrap();
        let path = backup.path().join("saved.tsv");
        execute_ex_command(&mut app, &format!("w {}", path.display())).unwrap();

        let edited = app.table.replace_editor_buffer("name\tvalue\nC\t3\n".into(), true).unwrap();
        app.apply_editor_buffer(edited);
        assert_eq!(app.history.cells_required_for_save().count(), 0);
        execute_ex_command(&mut app, "s/3/30/").unwrap();
        assert_eq!(app.table.cell(0, 1), "30");

        app.traverse_history(false);
        assert_eq!(app.table.cell(0, 1), "3");
        app.traverse_history(false);
        assert_eq!(app.table.cell(1, 1), "20");
        app.traverse_history(false);
        assert_eq!(app.table.cell(1, 1), "2");
        app.traverse_history(true);
        assert_eq!(app.table.cell(1, 1), "20");
        app.traverse_history(true);
        app.traverse_history(true);
        assert_eq!(app.table.cell(0, 1), "30");
    }

    #[test]
    fn csv_editor_records_keep_comma_newline_and_hash_as_data() {
        let opts = LoadOptions {
            delimiter: b',',
            has_header: false,
            ..Default::default()
        };
        let csv = DataTable::from_reader(b"A,1\n".as_slice(), false, opts).unwrap();
        let edited = csv
            .replace_editor_buffer("## item,\"a,b\nc\"\n".into(), false)
            .unwrap();
        assert!(edited.headers().is_none());
        assert!(edited.meta_lines().is_empty());
        assert_eq!(edited.num_rows(), 1);
        assert_eq!(edited.cell(0, 0), "## item");
        assert_eq!(edited.cell(0, 1), "a,b\nc");
        let empty = edited.replace_editor_buffer(String::new(), false).unwrap();
        assert_eq!(empty.num_rows(), 0);
        assert_eq!(empty.num_cols(), 0);
    }

    #[test]
    fn both_ex_names_request_vim_with_an_optional_start_line() {
        let mut app = App::new(table("name\tvalue\nA\t1\n"), None, None);
        assert_eq!(
            execute_ex_command(&mut app, "vi").unwrap(),
            super::super::AppAction::EditInVim {
                scope: VimScope::View,
                line: None
            }
        );
        assert_eq!(
            execute_ex_command(&mut app, "vim +2 --all").unwrap(),
            super::super::AppAction::EditInVim {
                scope: VimScope::All,
                line: NonZeroU32::new(2)
            }
        );
        assert!(execute_ex_command(&mut app, "vim +0").is_err());
        assert_eq!(
            execute_ex_command(&mut app, "1vi").unwrap(),
            super::super::AppAction::EditInVim {
                scope: VimScope::Selection(ExportScope::RowRange(0, 0)),
                line: None,
            }
        );
        assert!(execute_ex_command(&mut app, "1vi --all").is_err());
        assert!(execute_ex_command(&mut app, "vi --view --all").is_err());
    }

    #[test]
    fn f2_opens_vim_from_the_table_without_stealing_modal_input() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new(table("name\tvalue\nA\t1\n"), None, None);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        assert_eq!(
            app.handle_key(key(KeyCode::F(2))),
            super::super::AppAction::EditInVim {
                scope: VimScope::View,
                line: None
            }
        );
        app.handle_key(key(KeyCode::Char(':')));
        assert_eq!(
            app.handle_key(key(KeyCode::F(2))),
            super::super::AppAction::Continue
        );
        assert!(matches!(app.mode, Mode::Command(_)));
    }

    #[test]
    fn view_edit_replaces_the_buffer_and_keeps_the_previous_view_for_undo() {
        let mut app = App::new(table("name\tcount\nnorth\t1\nsouth\t2\n"), None, None);
        app.apply_filter_expr("$name == north".into()).unwrap();
        execute_ex_command(&mut app, "cut count").unwrap();
        let before = app.history.step_position().0;
        let mut buffer = VimBuffer::new(&app.table, app.view(), VimScope::View).unwrap();
        assert_eq!(std::fs::read_to_string(&buffer.path).unwrap(), "count\n1\n");
        std::fs::write(&buffer.path, "code\ttotal\nwest\t5\n").unwrap();
        std::fs::write(&buffer.path, "code\ttotal\nwest\t8\neast\t9\n").unwrap();
        let edited = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        app.apply_editor_buffer(edited);
        assert_eq!(app.history.step_position().0, before + 1);
        assert_eq!(app.table.col_name(0), Some("code"));
        assert_eq!(app.table.cell(0, 0), "west");
        assert_eq!(app.table.cell(1, 1), "9");
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1]);
        assert!(app.view().filter_rules.is_empty());
        app.traverse_history(false);
        assert_eq!(app.table.cell(1, 0), "south");
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
        assert_eq!(app.view().col_order, [1]);
    }

    #[test]
    fn a_selection_grows_down_and_right_without_overwriting_neighboring_cells() {
        let mut app = App::new(
            table(
                "name\tcount\tgroup\nnorth\t1\tred\nsouth\t2\tblue\nwest\t3\tgreen\neast\t4\tyellow\n",
            ),
            None,
            None,
        );
        execute_ex_command(&mut app, "cut count,name").unwrap();
        app.apply_filter_expr("$2 != south".into()).unwrap();
        let scope = VimScope::Selection(ExportScope::RectBlock {
            r1: 0,
            r2: 1,
            c1: 0,
            c2: 0,
        });
        let mut buffer = VimBuffer::new(&app.table, app.view(), scope).unwrap();
        assert_eq!(std::fs::read_to_string(&buffer.path).unwrap(), "1\n3\n");
        std::fs::write(&buffer.path, "10\t999\n20\t888\n30\t777\n").unwrap();
        let edited = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        let selection = buffer.selection.as_ref().unwrap();
        let updated = selection
            .replace_cells(&app.table, app.view(), &edited)
            .unwrap()
            .unwrap();
        app.apply_editor_selection(updated);
        assert_eq!(app.table.cell(0, 1), "10");
        assert_eq!(app.table.cell(1, 1), "2");
        assert_eq!(app.table.cell(2, 1), "20");
        assert_eq!(app.table.cell(2, 2), "888");
        assert_eq!(app.table.cell(2, 3), "green");
        assert_eq!(app.table.cell(3, 1), "30");
        assert_eq!(app.table.cell(3, 2), "777");
        assert_eq!(app.table.cell(4, 0), "east");
        assert_eq!(app.table.cell(4, 3), "yellow");
        assert_eq!(app.table.col_name(1), Some("count"));
        assert_eq!(app.table.col_name(3), Some("group"));
        assert_eq!(app.view().col_order, [1, 2, 0]);
        assert!(!app.view().row_indices.contains(&1));
        assert!(app.view().row_indices.contains(&3));
        app.traverse_history(false);
        assert_eq!(app.table.cell(2, 1), "3");
        assert_eq!(app.table.cell(3, 0), "east");
        assert_eq!(app.view().col_order, [1, 0]);

        let smaller = app
            .table
            .replace_editor_buffer("11\n".into(), false)
            .unwrap();
        let patched = selection
            .replace_cells(&app.table, app.view(), &smaller)
            .unwrap()
            .unwrap();
        app.apply_editor_selection(patched);
        assert_eq!(app.table.cell(0, 1), "11");
        assert_eq!(app.table.cell(1, 1), "2");
        assert_eq!(app.table.cell(2, 1), "");
        assert_eq!(app.table.cell(2, 2), "green");
        assert_eq!(app.table.cell(3, 1), "4");
    }

    #[test]
    fn visual_f2_and_ex_range_capture_the_same_selection() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let mut app = App::new(table("name\tvalue\nA\t1\nB\t2\n"), None, None);
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.handle_key(key(KeyCode::Char('v')));
        app.handle_key(key(KeyCode::Char('j')));
        app.handle_key(key(KeyCode::Char('l')));
        let expected = super::super::AppAction::EditInVim {
            scope: VimScope::Selection(ExportScope::RectBlock {
                r1: 0,
                r2: 1,
                c1: 0,
                c2: 1,
            }),
            line: None,
        };
        assert_eq!(app.handle_key(key(KeyCode::F(2))), expected);
        app.handle_key(key(KeyCode::Char(':')));
        assert_eq!(execute_ex_command(&mut app, "'<,'>vim").unwrap(), expected);
    }

    #[test]
    fn transposed_view_and_empty_editor_output_are_imported_without_inventing_headers() {
        let mut app = App::new(table("name\tcount\nnorth\t1\nsouth\t2\n"), None, None);
        execute_ex_command(&mut app, "transpose").unwrap();
        let mut buffer = VimBuffer::new(&app.table, app.view(), VimScope::View).unwrap();
        assert_eq!(
            std::fs::read_to_string(&buffer.path).unwrap(),
            "name\tnorth\tsouth\ncount\t1\t2\n"
        );
        std::fs::write(&buffer.path, "label\tnorth\tsouth\ncount\t4\t2\n").unwrap();
        let edited = buffer
            .read_saved(&app.table, ExitStatus::from_raw(0))
            .unwrap()
            .unwrap();
        assert!(edited.headers().is_none());
        assert_eq!(edited.cell(0, 0), "label");
        assert_eq!(edited.cell(1, 1), "4");

        let empty = app
            .table
            .replace_editor_buffer(String::new(), true)
            .unwrap();
        assert!(empty.headers().is_none());
        assert_eq!(empty.num_rows(), 0);
        assert_eq!(empty.num_cols(), 0);
    }
}
