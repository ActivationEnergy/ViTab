//! One keyboard model for filesystem directories and ZIP folders.
use super::{
    App, AppAction, Mode, archive,
    theme::Theme,
    widgets::{sanitize_single_line, truncate_to_width},
};
use crate::{
    ops::PipelineOp,
    table::{DataTable, LoadOptions},
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::Paragraph,
};
use std::path::{Path, PathBuf};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(super) struct Initial {
    pub opts: LoadOptions,
    pub explicit: bool,
    pub ops: Vec<PipelineOp>,
    pub sheet: Option<crate::excel::SheetSelector>,
    pub pick_sheet: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Place {
    Directory(PathBuf),
    Zip(PathBuf, String),
}

impl Place {
    fn at(path: PathBuf) -> Result<Self, String> {
        let meta = path
            .metadata()
            .map_err(|e| format!("{}: {e}", path.display()))?;
        if meta.is_dir() {
            Ok(Self::Directory(
                path.canonicalize().map_err(|e| e.to_string())?,
            ))
        } else if meta.is_file() && archive::is_zip(&path) {
            Ok(Self::Zip(
                std::path::absolute(path).map_err(|e| e.to_string())?,
                String::new(),
            ))
        } else {
            Err("Choose a directory or ZIP archive".into())
        }
    }

    fn parent(&self) -> Option<(Self, String)> {
        match self {
            Self::Zip(path, prefix) if !prefix.is_empty() => {
                let (dir, leaf) = split_member(prefix.trim_end_matches('/'));
                Some((Self::Zip(path.clone(), dir.into()), leaf.into()))
            }
            Self::Directory(path) | Self::Zip(path, _) => {
                let parent = path.parent()?.to_owned();
                Some((
                    Self::Directory(parent),
                    path.file_name()?.to_string_lossy().into_owned(),
                ))
            }
        }
    }

    fn entries(&self) -> Result<Vec<Entry>, String> {
        let mut items = match self {
            Self::Directory(path) => super::ex::paths::read_directory(path)
                .map_err(|e| format!("{}: {e}", path.display()))?
                .into_iter()
                .map(|s| {
                    let directory = s.ends_with('/');
                    let name = s.trim_end_matches('/').to_owned();
                    let size = if directory {
                        None
                    } else {
                        path.join(&name).metadata().ok().map(|m| m.len())
                    };
                    Entry::new(name, directory, size)
                })
                .collect::<Vec<_>>(),
            Self::Zip(path, prefix) => archive::list(path, prefix)?
                .into_iter()
                .map(|(name, size)| Entry::new(name, size.is_none(), size))
                .collect(),
        };
        items.sort_unstable_by(|a, b| {
            b.directory
                .cmp(&a.directory)
                .then_with(|| a.lower.cmp(&b.lower))
                .then_with(|| a.name.cmp(&b.name))
        });
        // Both the filesystem and the ZIP reader exclude real ".." entries.
        // Add the navigation row after sorting so it always comes first.
        if self.parent().is_some() {
            items.insert(0, Entry::new("..".into(), true, None));
        }
        Ok(items)
    }
}

fn split_member(name: &str) -> (&str, &str) {
    name.rfind('/').map_or(("", name), |i| name.split_at(i + 1))
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Entry {
    name: String,
    lower: String,
    directory: bool,
    size: Option<u64>,
}
impl Entry {
    fn is_parent(&self) -> bool {
        self.name == ".."
    }

    fn new(name: String, directory: bool, size: Option<u64>) -> Self {
        Self {
            lower: name.to_lowercase(),
            name,
            directory,
            size,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Browser {
    place: Place,
    initial: Option<Initial>,
    entries: Vec<Entry>,
    visible: Vec<usize>,
    cursor: usize,
    hidden: bool,
    query: String,
    searching: bool,
    pending_g: bool,
    error: Option<String>,
}

impl Browser {
    fn new(place: Place, focus: &str, initial: Option<Initial>) -> Result<Self, String> {
        let mut browser = Self {
            entries: place.entries()?,
            place,
            initial,
            visible: Vec::new(),
            cursor: 0,
            hidden: focus.starts_with('.'),
            query: String::new(),
            searching: false,
            pending_g: false,
            error: None,
        };
        browser.filter(focus);
        Ok(browser)
    }

    fn filter(&mut self, focus: &str) {
        let query = self.query.to_lowercase();
        self.visible.clear();
        self.visible
            .extend(self.entries.iter().enumerate().filter_map(|(i, e)| {
                if e.is_parent() {
                    return query.is_empty().then_some(i);
                }
                let hidden = e.name.starts_with('.')
                    || (matches!(self.place, Place::Zip(..)) && e.name == "__MACOSX");
                ((self.hidden || query.starts_with('.') || !hidden) && e.lower.contains(&query))
                    .then_some(i)
            }));
        self.cursor = self
            .visible
            .iter()
            .position(|&i| self.entries[i].name == focus)
            // Keep Enter on the first real entry unless the folder is empty.
            .unwrap_or_else(|| self.first_item().min(self.visible.len().saturating_sub(1)));
    }

    fn first_item(&self) -> usize {
        usize::from(
            self.visible
                .first()
                .is_some_and(|&i| self.entries[i].is_parent()),
        )
    }

    fn go_up(&mut self) -> Result<(), String> {
        if let Some((parent, focus)) = self.place.parent() {
            self.navigate(parent, &focus)?;
        }
        Ok(())
    }

    fn selected(&self) -> Option<&Entry> {
        self.visible.get(self.cursor).map(|&i| &self.entries[i])
    }

    fn navigate(&mut self, place: Place, focus: &str) -> Result<(), String> {
        self.entries = place.entries()?;
        self.place = place;
        self.query.clear();
        self.searching = false;
        self.hidden |= focus.starts_with('.');
        self.filter(focus);
        Ok(())
    }

    pub(super) fn paste(&mut self, text: &str) {
        self.searching = true;
        self.error = None;
        self.query.extend(
            text.chars()
                .filter(|&ch| !crate::is_unsafe_terminal_char(ch)),
        );
        self.filter("");
    }

    fn open(&mut self, app: &mut App) -> Result<Outcome, String> {
        let entry = self.selected().ok_or("No matching entry")?;
        if entry.is_parent() {
            self.go_up()?;
            return Ok(Outcome::Stay);
        }
        match &self.place {
            Place::Directory(path) => {
                let target = path.join(&entry.name);
                if entry.directory || archive::is_zip(&target) {
                    self.navigate(Place::at(target)?, "")?;
                } else {
                    if !app.is_open_table(&target, None) {
                        app.open_table(target, None, self.initial.as_ref())?;
                    }
                    return Ok(Outcome::Opened);
                }
            }
            Place::Zip(path, prefix) => {
                let member = format!("{prefix}{}", entry.name);
                if entry.directory {
                    self.navigate(Place::Zip(path.clone(), format!("{member}/")), "")?;
                } else {
                    if !app.is_open_table(path, Some(&member)) {
                        app.open_table(path.clone(), Some(member), self.initial.as_ref())?;
                    }
                    return Ok(Outcome::Opened);
                }
            }
        }
        Ok(Outcome::Stay)
    }

    fn key(&mut self, app: &mut App, key: KeyEvent) -> Result<Outcome, String> {
        use KeyCode::*;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let pending = std::mem::take(&mut self.pending_g);
        self.error = None;
        let step = app.modal_list_rows.get().max(1);
        let last = self.visible.len().saturating_sub(1);
        match key.code {
            Esc | Char('c' | 'C') if key.code == Esc || ctrl => {
                if self.searching || !self.query.is_empty() {
                    let focus = self.selected().map(|e| e.name.clone()).unwrap_or_default();
                    self.searching = false;
                    self.query.clear();
                    self.filter(&focus);
                } else {
                    return Ok(Outcome::Cancel);
                }
            }
            Enter | Right => return self.open(app),
            Up | BackTab => self.cursor = self.cursor.saturating_sub(1),
            Down | Tab => self.cursor = (self.cursor + 1).min(last),
            PageUp => self.cursor = self.cursor.saturating_sub(step),
            PageDown => self.cursor = (self.cursor + step).min(last),
            Home => self.cursor = 0,
            End => self.cursor = last,
            Char('u') if ctrl && self.searching => {
                self.query.clear();
                self.filter("");
            }
            Char('u') if ctrl => self.cursor = self.cursor.saturating_sub((step / 2).max(1)),
            Char('d') if ctrl => self.cursor = (self.cursor + (step / 2).max(1)).min(last),
            Char('n') if ctrl => self.cursor = (self.cursor + 1).min(last),
            Char('p') if ctrl => self.cursor = self.cursor.saturating_sub(1),
            Char(_) if ctrl || key.modifiers.contains(KeyModifiers::ALT) => {}
            Backspace if self.searching => {
                if let Some((i, _)) = self.query.grapheme_indices(true).next_back() {
                    self.query.truncate(i);
                    self.filter("");
                } else {
                    self.searching = false;
                }
            }
            Char(c) if self.searching => {
                if !crate::is_unsafe_terminal_char(c) {
                    self.query.push(c);
                    self.filter("");
                }
            }
            Char('q') => return Ok(Outcome::Cancel),
            Char('j') => self.cursor = (self.cursor + 1).min(last),
            Char('k') => self.cursor = self.cursor.saturating_sub(1),
            Char('g') if pending => self.cursor = 0,
            Char('g') => self.pending_g = true,
            Char('G') => self.cursor = last,
            Char('l') => return self.open(app),
            Char('h' | '-') | Left | Backspace => self.go_up()?,
            Char('/') => self.searching = true,
            Char('.') | Char('r') | F(5) => {
                let focus = self.selected().map(|e| e.name.clone()).unwrap_or_default();
                if key.code == Char('.') {
                    self.hidden = !self.hidden;
                } else {
                    self.entries = self.place.entries()?;
                }
                self.filter(&focus);
            }
            _ => {}
        }
        Ok(Outcome::Stay)
    }
}

enum Outcome {
    Stay,
    Opened,
    Cancel,
}

pub(super) fn handle(app: &mut App, key: KeyEvent) -> AppAction {
    let Mode::Files(mut browser) = std::mem::replace(&mut app.mode, Mode::Normal) else {
        unreachable!()
    };
    match browser.key(app, key) {
        Ok(Outcome::Opened) => return AppAction::Continue,
        Ok(Outcome::Cancel) => {
            return if browser.initial.is_some() {
                AppAction::Quit
            } else {
                AppAction::Continue
            };
        }
        Ok(Outcome::Stay) => {}
        Err(err) => browser.error = Some(err),
    }
    app.mode = Mode::Files(browser);
    AppAction::Continue
}

impl App {
    /// A startup browser never becomes a blank table in the user's file trail.
    pub fn browse(args: &crate::cli::CliArgs) -> Result<Self, String> {
        let path = args.file.clone().ok_or("Choose a directory or ZIP file")?;
        let initial = Initial {
            opts: LoadOptions {
                has_header: args.has_header,
                quote: (!args.no_quote).then_some(args.quote),
                delimiter: args.delimiter.unwrap_or(b'\t'),
            },
            explicit: args.delimiter.is_some(),
            ops: args.ops.clone(),
            sheet: args.sheet.clone(),
            pick_sheet: args.pick_sheet,
        };
        let browser = Browser::new(Place::at(path)?, "", Some(initial))?;
        let mut app = Self::new(
            DataTable::from_owned(None, Vec::new(), b'\t', Some(b'"')),
            None,
            None,
        );
        app.mode = Mode::Files(Box::new(browser));
        Ok(app)
    }

    // Relative links in an archive must never fall through to the host filesystem.
    pub(super) fn member_path(&self, value: &str) -> Result<Option<(PathBuf, String)>, String> {
        let (Some(member), Some(path)) = (&self.member, &self.source_path) else {
            return Ok(None);
        };
        if Path::new(value).is_absolute() || super::ex::paths::home_suffix(value).is_some() {
            return Ok(None);
        }
        let mut parts: Vec<_> = split_member(&member.name)
            .0
            .split('/')
            .filter(|s| !s.is_empty())
            .collect();
        for part in value.split('/') {
            match part {
                "" | "." => (),
                ".." => {
                    parts.pop().ok_or("Cannot navigate above the ZIP root")?;
                }
                _ => parts.push(part),
            }
        }
        Ok(Some((path.clone(), parts.join("/"))))
    }

    pub(super) fn open_member_link(&mut self, path: PathBuf, name: String) -> Result<(), String> {
        let (directory, leaf) = split_member(&name);
        let is_dir = name.is_empty()
            || archive::list(&path, directory)?
                .iter()
                .any(|(n, size)| n == leaf && size.is_none());
        if is_dir {
            let prefix = if name.is_empty() {
                name
            } else {
                format!("{name}/")
            };
            self.mode = Mode::Files(Box::new(Browser::new(Place::Zip(path, prefix), "", None)?));
            self.status_msg = None;
            Ok(())
        } else {
            self.open_table(path, Some(name), None)
        }
    }

    pub(super) fn explore(&mut self, path: Option<PathBuf>) -> Result<(), String> {
        let (place, focus) = if let Some(path) = path {
            (Place::at(path)?, "")
        } else if let Some(path) = &self.source_path {
            if let Some(member) = &self.member {
                let (prefix, leaf) = split_member(&member.name);
                (Place::Zip(path.clone(), prefix.into()), leaf)
            } else {
                (
                    Place::at(
                        path.parent()
                            .filter(|p| !p.as_os_str().is_empty())
                            .unwrap_or(Path::new("."))
                            .to_owned(),
                    )?,
                    path.file_name().and_then(|n| n.to_str()).unwrap_or(""),
                )
            }
        } else {
            (Place::at(".".into())?, "")
        };
        self.mode = Mode::Files(Box::new(Browser::new(place, focus, None)?));
        self.status_msg = None;
        Ok(())
    }
}

fn size_text(n: u64) -> String {
    let mut size = n as f64;
    for unit in ["B", "KiB", "MiB", "GiB"] {
        if size < 1024.0 || unit == "GiB" {
            return if unit == "B" {
                format!("{n} B")
            } else {
                format!("{size:.1} {unit}")
            };
        }
        size /= 1024.0;
    }
    unreachable!()
}

pub(super) fn tail(text: &str, width: usize) -> String {
    if width == 0 {
        return String::new();
    }
    if text.width() <= width {
        return text.to_owned();
    }
    let mut used = 1;
    let mut start = text.len();
    for (idx, ch) in text.grapheme_indices(true).rev() {
        used += ch.width();
        if used > width {
            break;
        }
        start = idx;
    }
    format!("…{}", &text[start..])
}

pub(super) fn draw(frame: &mut Frame, area: Rect, app: &App, browser: &Browser, theme: Theme) {
    let base = theme.base_style();
    let bold = base.add_modifier(Modifier::BOLD);
    let muted = base.fg(theme.fg_muted);
    let width = area.width as usize;
    let height = area.height as usize;
    let fields = width >= 42;
    let header = if height >= 7 { 2 } else { 1 };
    let rows = height - header - 2;
    app.modal_list_rows.set(rows);
    let (title, path) = match &browser.place {
        Place::Directory(path) => (" FILES ", path.display().to_string()),
        Place::Zip(path, prefix) => (" ZIP ", format!("{}!/{prefix}", path.display())),
    };
    let path = sanitize_single_line(&path);
    let mut lines = vec![Line::from(vec![
        Span::styled(title, bold.fg(theme.accent_cyan).bg(theme.bg_status)),
        Span::styled(
            format!(" {}", tail(&path, width.saturating_sub(title.len() + 2))),
            bold,
        ),
    ])];
    let name_width = width.saturating_sub(if fields { 26 } else { 5 });
    let columns = |name: String, kind: &str, size: String, style, prefix: &str, detail| {
        let name = truncate_to_width(&name, name_width);
        let pad = name_width.saturating_sub(name.width());
        let mut spans = vec![Span::styled(format!(" {prefix} {name}"), style)];
        if fields {
            spans.push(Span::styled(
                format!("{:pad$}  {kind:<7} {size:>11} ", ""),
                detail,
            ));
        }
        Line::from(spans)
    };
    if header == 2 {
        lines.push(columns(
            "Name".into(),
            "Type",
            "Size".into(),
            muted,
            " ",
            muted,
        ));
    }
    let total = browser.visible.len();
    let start = browser
        .cursor
        .saturating_sub(rows / 2)
        .min(total.saturating_sub(rows));
    for (i, &index) in browser.visible.iter().enumerate().skip(start).take(rows) {
        let entry = &browser.entries[index];
        let (name, kind, color) = if entry.directory {
            (
                format!("{}/", entry.name),
                "DIR".to_string(),
                theme.accent_cyan,
            )
        } else {
            let path = Path::new(&entry.name);
            let ext = path
                .extension()
                .and_then(|v| v.to_str())
                .filter(|s| s.is_ascii() && s.len() <= 7)
                .map_or_else(|| "FILE".into(), str::to_ascii_uppercase);
            let color = if archive::is_zip(path) {
                theme.accent_yellow
            } else {
                theme.fg_primary
            };
            (entry.name.clone(), ext, color)
        };
        let selected = i == browser.cursor;
        let line = columns(
            name,
            &kind,
            entry.size.map(size_text).unwrap_or_default(),
            if selected {
                bold.fg(color)
            } else {
                base.fg(color)
            },
            if selected { "›" } else { " " },
            muted,
        );
        lines.push(if selected {
            line.style(base.bg(theme.bg_modal_selected))
        } else {
            line
        });
    }
    let first = browser.first_item();
    let total = total - first;
    if total == 0 && rows > first {
        let text = if browser.searching {
            " No matching files"
        } else if browser.entries.len() == first {
            " Empty directory"
        } else {
            " No visible files · . show hidden"
        };
        lines.push(Line::styled(text, muted));
    }
    lines.resize_with(height - 2, Line::default);
    let count = if total == 0 {
        0
    } else {
        browser.cursor + 1 - first
    };
    let status = if browser.searching {
        format!(
            " /{}▏  {count}/{total}",
            tail(&browser.query, width.saturating_sub(15))
        )
    } else if browser.cursor < first {
        format!(" Parent directory · {total} entries")
    } else {
        format!(
            " {count}/{total}  {}",
            if browser.hidden {
                "all files"
            } else {
                "visible"
            }
        )
    };
    lines.push(Line::styled(
        status,
        bold.fg(theme.accent_cyan).bg(theme.bg_status),
    ));
    lines.push(if let Some(error) = &browser.error {
        Line::styled(
            format!(" {}", sanitize_single_line(error)),
            base.fg(theme.accent_red),
        )
    } else {
        Line::styled(
            if browser.searching {
                " Enter open   ↑↓ select   Ctrl+u clear   Esc cancel"
            } else {
                " Enter open   h parent   / find   j/k move   . hidden   F5 refresh   q close"
            },
            muted,
        )
    });
    frame.render_widget(Paragraph::new(lines).style(base), area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tui::ex::execute_ex_command as ex;
    use std::{fs, io::Write};

    fn press(app: &mut App, code: KeyCode) -> AppAction {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    fn keys(app: &mut App, text: &str) {
        for c in text.chars() {
            press(
                app,
                if c == '\n' {
                    KeyCode::Enter
                } else {
                    KeyCode::Char(c)
                },
            );
        }
    }

    fn browser(app: &App) -> &Browser {
        let Mode::Files(b) = &app.mode else {
            panic!("expected files, got {:?}", app.mode)
        };
        b
    }

    fn start(path: &Path) -> App {
        App::browse(&crate::cli::CliArgs {
            file: Some(path.to_owned()),
            ..Default::default()
        })
        .unwrap()
    }

    fn fixture(path: &Path) {
        let mut zip = zip::ZipWriter::new(fs::File::create(path).unwrap());
        for (name, data) in [
            ("层/one.csv", "link,note\ntwo.tsv,first\n"),
            ("层/two.tsv", "id\tnote\nB\tsecond\n"),
            ("层/sub/more.tsv", "id\nC\n"),
            ("empty.txt", ""),
            (".secret.tsv", "id\nhidden\n"),
        ] {
            zip.start_file(name, zip::write::SimpleFileOptions::default())
                .unwrap();
            zip.write_all(data.as_bytes()).unwrap();
        }
        zip.finish().unwrap();
    }

    #[test]
    fn directory_navigation_reload_and_startup_options() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path();
        fs::create_dir(path.join("sub")).unwrap();
        fs::write(path.join(".hidden"), "id\n1\n").unwrap();
        let mut app = App::browse(&crate::cli::CliArgs {
            file: Some(path.to_owned()),
            delimiter: Some(b'|'),
            has_header: false,
            ops: vec![PipelineOp::Tail(1)],
            ..Default::default()
        })
        .unwrap();
        assert_eq!(browser(&app).visible.len(), 2);
        assert_eq!(browser(&app).selected().unwrap().name, "sub");
        keys(&mut app, ".");
        assert_eq!(browser(&app).visible.len(), 3);
        keys(&mut app, "l");
        assert_eq!(browser(&app).visible.len(), 1);
        assert!(browser(&app).selected().unwrap().is_parent());
        fs::write(path.join("sub/My Sample.tsv"), "a|1\nb|2\n").unwrap();
        press(&mut app, KeyCode::F(5));
        assert_eq!(browser(&app).visible.len(), 2);
        keys(&mut app, "h");
        assert_eq!(browser(&app).selected().unwrap().name, "sub");
        keys(&mut app, "l/nope\n");
        assert!(browser(&app).error.is_some());
        press(&mut app, KeyCode::Esc);
        app.paste_input("sample");
        press(&mut app, KeyCode::Enter);
        assert!(app.files.is_empty());
        assert!(app.table.headers().is_none());
        assert_eq!(app.table.cell(1, 1), "2");
        assert_eq!(app.view().row_indices.as_ref(), [1]);
        keys(&mut app, "u");
        assert_eq!(app.view().row_indices.as_ref(), [0, 1]);
        ex(&mut app, "Ex").unwrap();
        assert_eq!(browser(&app).selected().unwrap().name, "My Sample.tsv");
        assert_eq!(press(&mut app, KeyCode::Esc), AppAction::Continue);
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(press(&mut start(path), KeyCode::Esc), AppAction::Quit);
    }

    #[test]
    fn zip_history_is_per_member_and_never_writes_back() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("bundle.ZIP");
        fixture(&zip);
        let original = fs::read(&zip).unwrap();
        fs::write(dir.path().join("two.tsv"), "id\nwrong\n").unwrap();
        let mut app = start(&zip);
        assert_eq!(browser(&app).visible.len(), 3);
        keys(&mut app, "l/one\n");
        assert_eq!(app.table.cell(0, 1), "first");
        assert!(app.files.is_empty());
        keys(&mut app, "lcwchanged\n0gf");
        assert_eq!(app.table.cell(0, 1), "second");
        assert!(ex(&mut app, "qa").is_err());
        ex(&mut app, "Explore").unwrap();
        assert_eq!(browser(&app).selected().unwrap().name, "two.tsv");
        keys(&mut app, "/one\n");
        assert_eq!(app.table.cell(0, 1), "changed");
        for cmd in [
            "w!".to_string(),
            format!("wq! {}", zip.display()),
            format!("tomd! {}", zip.display()),
            "cli".to_string(),
        ] {
            assert!(ex(&mut app, &cmd).is_err(), "{cmd}");
        }
        assert!(app.history.has_unsaved_export());
        let copy = dir.path().join("copy.tsv");
        ex(&mut app, &format!("saveas {}", copy.display())).unwrap();
        assert_eq!(
            fs::read_to_string(copy).unwrap(),
            "link\tnote\ntwo.tsv\tchanged\n"
        );
        assert_eq!(fs::read(zip).unwrap(), original);
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        assert_eq!(app.table.cell(0, 1), "second");
        app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::CONTROL));
        assert_eq!(app.table.cell(0, 1), "changed");
    }

    #[test]
    fn bad_archive_or_missing_file_does_not_discard_a_table() {
        let dir = tempfile::tempdir().unwrap();
        let archive = dir.path().join("broken.zip");
        fs::write(&archive, b"not a zip").unwrap();
        let mut app = start(dir.path());
        keys(&mut app, "\n");
        assert!(browser(&app).error.as_ref().unwrap().contains("ZIP"));
        fs::write(dir.path().join("real.csv"), "id,note\n1,ok\n").unwrap();
        press(&mut app, KeyCode::F(5));
        keys(&mut app, "/real\nlcwkeep\n");
        assert!(ex(&mut app, &format!("e {}", archive.display())).is_err());
        assert!(app.files.is_empty());
        ex(&mut app, "Ex").unwrap();
        fs::remove_file(dir.path().join("real.csv")).unwrap();
        keys(&mut app, "/broken\n");
        assert!(browser(&app).error.is_some());
        press(&mut app, KeyCode::Esc);
        press(&mut app, KeyCode::Esc);
        assert_eq!(app.table.cell(0, 1), "keep");
        assert!(app.history.has_unsaved_export());
    }

    #[test]
    fn parent_row_is_selectable_but_not_a_search_result() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir(dir.path().join("empty")).unwrap();
        let mut app = start(dir.path());
        keys(&mut app, "k");
        assert!(browser(&app).selected().unwrap().is_parent());
        keys(&mut app, "/..");
        assert!(browser(&app).visible.is_empty());
        press(&mut app, KeyCode::Esc);
        keys(&mut app, "\n");
        assert!(browser(&app).selected().unwrap().is_parent());
        keys(&mut app, "\n");
        assert_eq!(browser(&app).selected().unwrap().name, "empty");
        assert!(app.files.is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn filesystem_root_has_no_parent_row() {
        let app = start(Path::new("/"));
        assert!(!browser(&app).entries.iter().any(Entry::is_parent));
    }

    #[test]
    fn zip_parents_and_terminal_bounds() {
        let dir = tempfile::tempdir().unwrap();
        let zip = dir.path().join("data.zip");
        fixture(&zip);
        let mut app = start(&zip);
        keys(&mut app, "llgg\n");
        assert_eq!(browser(&app).selected().unwrap().name, "sub");
        keys(&mut app, "-");
        assert_eq!(browser(&app).selected().unwrap().name, "层");
        keys(&mut app, "kl");
        assert_eq!(browser(&app).selected().unwrap().name, "data.zip");
        for (w, h) in [(1, 1), (4, 4), (24, 8), (100, 28)] {
            let mut term =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            term.draw(|frame| super::super::render::draw(frame, &app))
                .unwrap();
        }
    }
}
