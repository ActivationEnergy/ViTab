use crate::table::{DataTable, LoadOptions};
use crate::tui::{App, AppAction, Mode, ex::execute_ex_command as ex};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use std::{fs, path::Path};

const SIX: &str = "track name=sample\nchr1\t1\t6\tA\t30\t+\nchr1\t5\t8\tB\t10\t-\n";
const MERGED: &str = "chr1\t1\t8\tA;B\n";

fn open(path: &Path, text: &str) -> App {
    fs::write(path, text).unwrap();
    let table = DataTable::from_path(path, LoadOptions::default()).unwrap();
    App::new(table, Some(path.to_owned()), None)
}

fn key(app: &mut App, c: char) -> AppAction {
    let code = match c {
        '\n' => KeyCode::Enter,
        '\x1b' => KeyCode::Esc,
        _ => KeyCode::Char(c),
    };
    app.handle_key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn type_command(app: &mut App, cmd: &str) -> AppAction {
    for ch in format!(":{cmd}").chars() {
        assert_eq!(key(app, ch), AppAction::Continue);
    }
    key(app, '\n')
}

#[test]
fn bare_write_keeps_original_layout_and_tracks_undo() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.bed");
    let input =
        "track name=t\r\n#chrom\tstart\tend\tname\r\nchr1\t1\t2\tA\r\n# gap\r\nchr1\t4\t8\tB";
    let mut app = open(&path, input);
    app.cursor = (1, 3);
    app.paste_input("edit");
    ex(&mut app, "w").unwrap();
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        input.replace("\tB", "\tedit")
    );
    assert!(!app.history.has_unsaved_changes_for_quit());
    key(&mut app, 'u');
    assert!(app.history.has_unsaved_changes_for_quit());
    assert_eq!(ex(&mut app, "wq").unwrap(), AppAction::Quit);
    assert_eq!(fs::read_to_string(&path).unwrap(), input);
}

#[test]
fn merge_bang_needs_an_explicit_choice_and_defers_quit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.bed");
    let mut app = open(&path, SIX);
    ex(&mut app, "bed merge").unwrap();
    assert!(ex(&mut app, "w").is_err());
    for cancel in ['n', '\x1b', '\x03'] {
        assert_eq!(type_command(&mut app, "wq!"), AppAction::Continue);
        assert_ne!(app.mode, Mode::Normal);
        assert_eq!(key(&mut app, '\n'), AppAction::Continue);
        app.paste_input("y");
        if cancel == '\x03' {
            app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        } else {
            key(&mut app, cancel);
        }
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(fs::read_to_string(&path).unwrap(), SIX);
        assert!(app.history.has_unsaved_changes_for_quit());
    }
    assert_eq!(type_command(&mut app, "w!"), AppAction::Continue);
    assert_eq!(fs::read_to_string(&path).unwrap(), SIX);
    assert_eq!(key(&mut app, 'y'), AppAction::Continue);
    assert_eq!(fs::read_to_string(&path).unwrap(), MERGED);
    assert!(!app.history.has_unsaved_changes_for_quit());
    key(&mut app, 'u');
    assert_eq!(app.table.num_rows(), 2);
    assert_eq!(type_command(&mut app, "wq!"), AppAction::Continue);
    assert_eq!(key(&mut app, 'y'), AppAction::Quit);
    assert_eq!(fs::read_to_string(&path).unwrap(), SIX);
}

#[test]
fn bed_saveas_sets_the_default_only_after_success() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source.bed");
    let copy = dir.path().join("copy one.bed");
    let mut app = open(&src, SIX);
    ex(&mut app, &format!("saveas \"{}\"", copy.display())).unwrap();
    assert_eq!(app.save_target.as_ref(), Some(&copy));
    app.cursor = (0, 3);
    app.paste_input("C");
    ex(&mut app, "w").unwrap();
    assert_eq!(
        fs::read_to_string(&copy).unwrap(),
        SIX.replace("\tA", "\tC")
    );
    ex(&mut app, "bed merge").unwrap();
    assert!(ex(&mut app, "w").is_err());
    assert_eq!(type_command(&mut app, "w!"), AppAction::Continue);
    key(&mut app, 'y');
    assert_eq!(
        fs::read_to_string(&copy).unwrap(),
        MERGED.replace("A;", "C;")
    );
    assert_eq!(fs::read_to_string(&src).unwrap(), SIX);
    app.cursor = (0, 3);
    app.paste_input("D");
    key(&mut app, 'Z');
    assert_eq!(key(&mut app, 'Z'), AppAction::Quit);
    assert_eq!(fs::read_to_string(copy).unwrap(), "chr1\t1\t8\tD\n");
}

#[test]
fn invalid_bed_never_reaches_confirmation_or_replaces_any_target() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.bed");
    let target = dir.path().join("copy.bed");
    for (col, value) in [
        (0, "#hidden"),
        (1, "-1"),
        (2, "0"),
        (3, "two\tfields"),
        (4, "1001"),
        (5, "X"),
    ] {
        let mut app = open(&path, SIX);
        fs::write(&target, "chr1\t1\t8\n").unwrap();
        app.commit_cell_changes(vec![(0, col, value.into())], (0, col), "bad".into())
            .unwrap();
        for cmd in [
            "w!".to_owned(),
            format!("saveas! {}", target.display()),
            format!("bed write! {}", path.display()),
        ] {
            let err = ex(&mut app, &cmd).unwrap_err();
            assert!(err.contains("BED record 1"), "{err}");
            assert_eq!(app.mode, Mode::Normal);
            assert_eq!(fs::read_to_string(&path).unwrap(), SIX);
            assert_eq!(fs::read_to_string(&target).unwrap(), "chr1\t1\t8\n");
            assert!(app.save_target.is_none());
            assert!(app.history.has_unsaved_changes_for_quit());
        }
    }
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn changed_file_cancels_pending_overwrite_and_preserves_edits() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.bed");
    let mut app = open(&path, SIX);
    ex(&mut app, "bed extend 4").unwrap();
    assert!(ex(&mut app, "w").is_err());
    type_command(&mut app, "w!");
    assert!(matches!(app.mode, Mode::ConfirmBed(_)));
    fs::write(&path, "chrX\t1\t9\n").unwrap();
    assert_eq!(key(&mut app, 'y'), AppAction::Continue);
    assert!(app.status_msg.as_ref().unwrap().contains("changed on disk"));
    assert!(ex(&mut app, "w!").is_err());
    assert_eq!(fs::read_to_string(path).unwrap(), "chrX\t1\t9\n");
    assert!(app.history.has_unsaved_changes_for_quit());
}

#[test]
fn bed_source_guard_applies_to_reinterpreted_or_compressed_inputs_and_peers() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("source.bed");
    let mut app = open(&path, SIX);
    app.comparison_peer_path = Some(path.clone());
    assert!(ex(&mut app, "w!").unwrap_err().contains("other pane"));
    app.comparison_peer_path = None;
    assert!(ex(&mut app, "w! -d comma").is_err());
    assert!(ex(&mut app, &format!("tomd! {}", path.display())).is_err());
    assert!(ex(&mut app, "transpose").is_ok());
    assert!(ex(&mut app, "w!").is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), SIX);

    let text = DataTable::from_reader(SIX.as_bytes(), false, LoadOptions::default()).unwrap();
    let mut plain = App::new(text, Some(path.clone()), None);
    assert!(ex(&mut plain, "w!").is_err());
    let compressed = dir.path().join("input.bed.gz");
    use std::io::Write;
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    encoder.write_all(SIX.as_bytes()).unwrap();
    let bytes = encoder.finish().unwrap();
    fs::write(&compressed, &bytes).unwrap();
    let table = DataTable::from_path(&compressed, LoadOptions::default()).unwrap();
    let mut zipped = App::new(table, Some(compressed.clone()), None);
    assert!(ex(&mut zipped, "w!").is_err());
    assert_eq!(fs::read(compressed).unwrap(), bytes);
}

#[test]
fn destructive_overwrite_of_a_written_copy_cannot_skip_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("original.bed");
    let copy = dir.path().join("out.bed");
    let mut app = open(&src, SIX);
    ex(&mut app, &format!("w {}", copy.display())).unwrap();
    ex(&mut app, "bed merge").unwrap();
    type_command(&mut app, &format!("w! {}", copy.display()));
    assert_eq!(fs::read_to_string(&copy).unwrap(), SIX);
    assert!(matches!(app.mode, Mode::ConfirmBed(_)));
    key(&mut app, 'n');
    assert_eq!(fs::read_to_string(&copy).unwrap(), SIX);
}

#[cfg(unix)]
#[test]
fn text_alias_cannot_replace_an_active_native_default() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("source.bed");
    let copy = dir.path().join("copy.bed");
    let alias = dir.path().join("alias.tsv");
    let mut app = open(&src, SIX);
    ex(&mut app, &format!("saveas {}", copy.display())).unwrap();
    std::os::unix::fs::symlink(&copy, &alias).unwrap();
    assert!(ex(&mut app, &format!("w! {}", alias.display())).is_err());
    assert_eq!(fs::read_to_string(copy).unwrap(), SIX);
}

#[test]
fn filtered_bed_overwrite_never_silently_loses_an_edit() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.bed");
    let mut app = open(&path, SIX);
    app.cursor = (0, 3);
    app.paste_input("edited");
    ex(&mut app, "filter $name == \"B\"").unwrap();
    assert!(ex(&mut app, "w").is_err());
    assert!(ex(&mut app, "wq!").is_err());
    assert_eq!(fs::read_to_string(&path).unwrap(), SIX);
    type_command(&mut app, "w!");
    key(&mut app, 'y');
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "track name=sample\nchr1\t5\t8\tB\t10\t-\n"
    );
    assert!(ex(&mut app, "q").is_err());
    ex(&mut app, "clear").unwrap();
    assert_eq!(app.table.cell(0, 3), "edited");
}

#[test]
fn plain_bed_writes_all_base_fields_and_tsv_respects_projection() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.bed");
    let copy = dir.path().join("copy.bed");
    let text = dir.path().join("copy.tsv");
    let mut app = open(&path, SIX);
    ex(&mut app, "cut name,chrom").unwrap();
    ex(&mut app, &format!("w {}", text.display())).unwrap();
    assert_eq!(
        fs::read_to_string(text).unwrap(),
        "name\tchrom\nA\tchr1\nB\tchr1\n"
    );
    let cmd = format!("w {}", copy.display());
    ex(&mut app, &cmd).unwrap();
    assert!(ex(&mut app, &cmd).is_err());
    app.cursor = (0, 0);
    app.paste_input("new");
    ex(&mut app, &format!("w! {}", copy.display())).unwrap();
    assert_eq!(
        fs::read_to_string(&copy).unwrap(),
        SIX.replace("\tA", "\tnew")
    );
    assert_eq!(fs::read_to_string(path).unwrap(), SIX);
}

#[test]
fn bad_blocks_or_inconsistent_fields_cannot_replace_the_source() {
    for input in [
        "chr1\t1\t3\tA\nchr1\t2\t5\n",
        "chr1\t1\t3\tA\t0\t+\t1\t3\t0\t2\t2,1\t0,1\n",
        "chr1\t1\t3\tA\t0\t+\t1\t3\t0\t1\t2\t1\n",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("input.bed");
        let mut app = open(&path, input);
        assert!(ex(&mut app, "w!").is_err());
        assert_eq!(fs::read_to_string(path).unwrap(), input);
    }
}

#[test]
fn zz_on_an_unchanged_bed_closes_without_writing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("original.bed");
    let mut app = open(&path, SIX);
    key(&mut app, 'Z');
    assert_eq!(key(&mut app, 'Z'), AppAction::Quit);
    assert_eq!(fs::read_to_string(path).unwrap(), SIX);
}

#[test]
fn explicit_original_after_saveas_still_requires_confirmation() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("original.bed");
    let copy = dir.path().join("copy.bed");
    let mut app = open(&src, SIX);
    ex(&mut app, "bed merge").unwrap();
    ex(&mut app, &format!("saveas {}", copy.display())).unwrap();
    ex(&mut app, "w!").unwrap();
    assert_eq!(app.mode, Mode::Normal);
    assert_eq!(fs::read_to_string(&src).unwrap(), SIX);
    type_command(&mut app, &format!("w! {}", src.display()));
    assert!(matches!(app.mode, Mode::ConfirmBed(_)));
    let repeated = KeyEvent::new_with_kind(
        KeyCode::Char('y'),
        KeyModifiers::NONE,
        crossterm::event::KeyEventKind::Repeat,
    );
    app.handle_key(repeated);
    assert_eq!(fs::read_to_string(&src).unwrap(), SIX);
    key(&mut app, 'y');
    assert_eq!(fs::read_to_string(&src).unwrap(), MERGED);
    assert_eq!(app.save_target, Some(copy));
}

#[test]
fn narrow_confirmation_shows_target_and_allows_cancel() {
    use ratatui::{Terminal, backend::TestBackend};
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("original.bed");
    let mut app = open(&src, SIX);
    ex(&mut app, "bed merge").unwrap();
    ex(&mut app, "w!").unwrap();
    app.sync_viewport_for_size(22, 4);
    key(&mut app, 'y');
    assert_eq!(fs::read_to_string(&src).unwrap(), SIX);
    assert!(matches!(app.mode, Mode::ConfirmBed(_)));
    let mut terminal = Terminal::new(TestBackend::new(42, 12)).unwrap();
    app.sync_viewport_for_size(42, 12);
    let frame = terminal
        .draw(|f| crate::tui::render::draw(f, &app))
        .unwrap();
    let shown: String = frame
        .buffer
        .content()
        .iter()
        .map(|cell| cell.symbol())
        .collect();
    for part in [
        "original.bed",
        "2 → 1",
        "BED6 → BED4",
        "score, strand",
        "[y]",
        "Cancel",
    ] {
        assert!(shown.contains(part), "{part:?} missing in {shown:?}");
    }
    key(&mut app, 'n');
    assert_eq!(fs::read_to_string(src).unwrap(), SIX);
}

#[test]
fn saveas_and_filtered_write_quit_defer_until_confirmed() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("input.bed");
    let mut app = open(&src, SIX);
    ex(&mut app, "filter $name == \"A\"").unwrap();
    ex(&mut app, &format!("saveas! {}", src.display())).unwrap();
    assert!(app.save_target.is_none());
    key(&mut app, 'n');
    assert!(app.save_target.is_none());
    assert!(ex(&mut app, "wq").is_err());
    assert_eq!(type_command(&mut app, "wq!"), AppAction::Continue);
    assert_eq!(fs::read_to_string(&src).unwrap(), SIX);
    assert_eq!(key(&mut app, 'y'), AppAction::Quit);
    assert!(!app.history.has_unsaved_changes_for_quit());
    assert_eq!(
        fs::read_to_string(src).unwrap(),
        "track name=sample\nchr1\t1\t6\tA\t30\t+\n"
    );
}
