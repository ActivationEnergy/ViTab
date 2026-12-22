use super::*;
use crate::table::LoadOptions;
use ratatui::style::Color;

fn table(text: &str) -> DataTable {
    DataTable::from_reader(text.as_bytes(), false, LoadOptions::default()).unwrap()
}

fn key(app: &mut App, c: char) -> AppAction {
    app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE))
}

fn enter(app: &mut App) -> AppAction {
    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE))
}

fn command(app: &mut App, text: &str) -> AppAction {
    key(app, ':');
    for c in text.chars() {
        key(app, c);
    }
    assert!(
        matches!(&app.active_table_mut().mode, Mode::Command(state) if state.input == text),
        "input {text:?}, state {:?}",
        app.active_table_mut().mode
    );
    enter(app)
}

fn switch(app: &mut App) {
    app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    key(app, 'w');
}

#[test]
fn switching_panes_cancels_counts_before_following_the_peer() {
    let text = "id\tvalue\n1\ta\n2\tb\n3\tc\n4\td\n";
    for prefix in ["2", "k2"] {
        let mut app = App::new(table(text), None, None);
        app.open_file_diff(table(text), "peer".into(), &DiffOptions::default(), false, false).unwrap();
        for ch in prefix.chars() {
            key(&mut app, ch);
        }
        switch(&mut app);
        key(&mut app, 'j');
        switch(&mut app);
        assert!(app.count_buf().is_empty());
        assert_eq!(app.table_focus, TableFocus::Data);
        key(&mut app, 'd');
        key(&mut app, 'd');
        assert_eq!(app.view().row_indices.len(), 3);
        assert_eq!(app.file_diff.as_ref().unwrap().right.view().row_indices.len(), 4);
    }
}

#[test]
fn difference_jumps_follow_history_without_recording_the_peer_motion() {
    let mut app = App::new(table("id\tvalue\n1\ta\n2\tb\n3\tc\n4\td\n5\te\n6\tf\n"), None, None);
    app.open_file_diff(
        table("id\tvalue\n1\ta\n2\tb\n3\tC\n4\td\n5\tE\n6\tf\n"),
        "peer".into(),
        &DiffOptions { keys: vec!["id".into()], ..Default::default() },
        false,
        false,
    ).unwrap();
    let ctrl = |app: &mut App, ch| {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL));
    };
    for ch in "]c]cj".chars() {
        key(&mut app, ch);
    }
    assert_eq!(app.cursor.0, 5);
    ctrl(&mut app, 'o');
    assert_eq!(app.cursor.0, 2);
    assert_eq!(app.file_diff.as_ref().unwrap().right.cursor.0, 2);
    ctrl(&mut app, 'i');
    assert_eq!(app.cursor.0, 5);
    switch(&mut app);
    ctrl(&mut app, 'o');
    assert_eq!(app.active_table_mut().cursor.0, 5);
    assert_eq!(app.active_table_mut().status_msg.as_deref(), Some("No earlier jump"));

    switch(&mut app);
    command(&mut app, "diffonly");
    enter(&mut app);
    assert_eq!(app.cursor.0, 2);
    ctrl(&mut app, 'o');
    assert_eq!(app.cursor.0, 5);
}

#[test]
fn standalone_diff_folds_equal_runs_but_keeps_vim_context_and_full_exports() {
    let input = |different| {
        let mut text = String::from("id\tvalue\n");
        for row in 0..80 {
            let value = if different && row == 39 { "CHANGED".to_string() } else { format!("row-{row:03}") };
            text.push_str(&format!("{row}\t{value}\n"));
        }
        text
    };
    let source = input(false);
    let mut app = App::new(table(&source), None, None);
    app.open_file_diff(table(&input(true)), "right.tsv".into(), &DiffOptions::default(), false, true)
        .unwrap();
    let diff = app.file_diff.as_ref().unwrap();
    assert_eq!(diff.projection.folds, [0..33, 46..80]);
    assert_eq!(app.cursor.0, 39);
    let screen = split_screen_at_height(&app, 24).join("\n");
    assert!(screen.contains("33 unchanged rows"));
    assert!(screen.contains("row-033"));
    assert!(screen.contains("row-045"));
    assert!(!screen.contains("row-032") && !screen.contains("row-046"));
    assert!(screen.contains("CHANGED"));

    // A range spanning a fold must not leave a previous single-row dd armed.
    for ch in "ddu20dd".chars() {
        key(&mut app, ch);
    }
    assert!(app.status_msg.as_deref().unwrap().contains("crosses a fold"));
    key(&mut app, '.');
    assert_eq!(app.view().row_indices.len(), 80);

    for right in [false, true] {
        if right {
            switch(&mut app);
            key(&mut app, '1');
        }
        key(&mut app, 'g');
        key(&mut app, 'g');
        assert_eq!(app.active_table_mut().cursor.0, 0);
        let screen = split_screen_at_height(&app, 24).join("\n");
        assert_eq!(screen.matches("33 unchanged rows").count(), 2);
        assert!(!screen.contains("row-000"));
        assert!(app.file_diff.as_ref().unwrap().open_folds.is_empty());

        key(&mut app, ']');
        key(&mut app, 'c');
        assert_eq!(app.active_table_mut().cursor.0, 39);
    }
    switch(&mut app);

    key(&mut app, '7');
    key(&mut app, 'k');
    assert_eq!(app.cursor.0, 0);
    let epoch = app.view_epoch;
    key(&mut app, 'z');
    key(&mut app, 'o');
    let expanded = split_screen_at_height(&app, 24).join("\n");
    assert_eq!(expanded.matches("row-000").count(), 2);
    assert_eq!(app.view_epoch, epoch);
    key(&mut app, 'z');
    key(&mut app, 'c');
    assert!(!split_screen_at_height(&app, 24).join("\n").contains("row-000"));
    key(&mut app, 'j');
    assert_eq!(app.cursor.0, 33);

    let temp = tempfile::tempdir().unwrap();
    let output = temp.path().join("saved.tsv");
    command(&mut app, &format!("w {}", output.display()));
    assert_eq!(std::fs::read_to_string(output).unwrap(), source);

    key(&mut app, 'z');
    key(&mut app, 'i');
    assert!(app.file_diff.as_ref().unwrap().fold_display.is_none());
    key(&mut app, 'z');
    key(&mut app, 'i');
    assert!(app.file_diff.as_ref().unwrap().fold_display.is_some());
}

#[test]
fn folded_comparison_scrolls_one_display_row_after_the_cursor_reaches_the_margin() {
    let source = |changed| {
        let mut text = String::from("id\tvalue\n");
        for row in 1..=120 {
            let value = if changed && [1, 60, 110].contains(&row) {
                "right"
            } else {
                "left"
            };
            text.push_str(&format!("{row}\t{value}\n"));
        }
        text
    };
    let mut app = App::new(table(&source(false)), None, None);
    app.open_file_diff(
        table(&source(true)),
        "peer".into(),
        &DiffOptions { keys: vec!["id".into()], ..Default::default() },
        false,
        true,
    ).unwrap();
    app.sync_table_viewports(120, 18);
    let top = |app: &App| {
        let diff = app.file_diff.as_ref().unwrap();
        let (a, b, _) = diff.panes(Rect::new(0, 0, 120, 18));
        aligned_windows(diff, app, a, b).unwrap()[0].start
    };
    assert_eq!(top(&app), 0);
    for _ in 0..8 {
        key(&mut app, 'j');
        assert_eq!(top(&app), 0);
    }
    assert_eq!(app.cursor.0 + 1, 54);
    for expected in [0, 0, 1, 2] {
        key(&mut app, 'j');
        assert_eq!(top(&app), expected);
    }
    switch(&mut app);
    assert_eq!(top(&app), 2);
    key(&mut app, 'k');
    assert_eq!(top(&app), 2);

    app.sync_table_viewports(120, 24);
    for (motion, row) in [('H', 1), ('M', 55), ('L', 65)] {
        key(&mut app, 'g');
        key(&mut app, 'g');
        split_screen_at_height(&app, 24);
        key(&mut app, motion);
        assert_eq!(app.active_table_mut().cursor.0 + 1, row);
        assert!(app.file_diff.as_ref().unwrap().open_folds.is_empty());
    }

    for keys in ["gg2d", "gg7jd"] {
        for c in keys.chars() {
            key(&mut app, c);
        }
        let diff = app.file_diff.as_ref().unwrap();
        assert!(diff.fold_enabled && diff.open_folds.is_empty(), "{keys}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let diff = app.file_diff.as_ref().unwrap();
        assert!(diff.fold_enabled && diff.open_folds.is_empty(), "{keys}");
        assert_eq!(app.active_table_mut().view().row_indices.len(), 120);
    }
}

#[test]
fn comparison_draws_a_divider_in_its_own_space_in_both_layouts() {
    let mut app = App::new(table("id\nleft\n"), None, None);
    app.open_file_diff(table("id\nright\n"), "peer".into(), &DiffOptions::default(), false, false)
        .unwrap();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 25)).unwrap();
    terminal.draw(|frame| super::super::render::draw(frame, &app)).unwrap();
    let buffer = terminal.backend().buffer();
    assert!((1..25).all(|y| buffer[(59, y)].symbol() == "│"));
    assert!(buffer[(58, 23)].symbol() != "│" && buffer[(60, 23)].symbol() != "│");

    app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    key(&mut app, 'K');
    terminal.draw(|frame| super::super::render::draw(frame, &app)).unwrap();
    let buffer = terminal.backend().buffer();
    assert!((0..120).all(|x| buffer[(x, 12)].symbol() == "─"));
}

#[test]
fn folded_context_keeps_one_sided_insertions_and_their_shared_placeholders() {
    let source = |insert| {
        let mut text = String::from("id\tvalue\n");
        for row in 1..=50 {
            if insert && row == 26 {
                text.push_str("extra-1\tINSERTED_FIRST\nextra-2\tINSERTED_LAST\n");
            }
            text.push_str(&format!("{row}\trecord-{row:03}\n"));
        }
        text
    };
    let mut app = App::new(table(&source(false)), None, None);
    app.open_file_diff(
        table(&source(true)), "peer.tsv".into(), &DiffOptions::default(), false, true,
    ).unwrap();
    let diff = app.file_diff.as_ref().unwrap();
    assert_eq!(diff.projection.folds, [0..19, 33..52]);
    assert!(app.active_right());
    let screen = split_screen_at_height(&app, 24);
    let before = screen.iter().find(|row| row.matches("record-025").count() == 2).unwrap();
    let inserted = screen.iter().find(|row| row.contains("INSERTED_FIRST")).unwrap();
    assert_blank_filler(inserted, before, 0);
    assert!(screen.iter().any(|row| row.matches("record-026").count() == 2));
    assert!(!screen.iter().any(|row| row.contains("record-019")));
}

#[test]
fn repeated_dates_with_different_separators_show_differences_in_a_narrow_terminal() {
    let dates = |separator: &str| {
        let row = "2026/12/16\t2026/12/20\t2026/12/14\n".replace('/', separator);
        table(&format!("Received_date\tReported_date\tBloodcoll_date\n{}", row.repeat(9)))
    };
    let mut app = App::new(dates("/"), None, None);
    assert!(app.open_file_diff(dates("-"), "peer.tsv".into(), &DiffOptions::default(), false, true)
        .unwrap());
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 16)).unwrap();
    terminal.draw(|frame| crate::tui::render::draw(frame, &app)).unwrap();
    let summary: String = terminal.backend().buffer().content[..80]
        .iter().map(|cell| cell.symbol()).collect();
    assert!(summary.contains("9 differing rows") && !summary.contains("unpaired"), "{summary}");
    enter(&mut app);
    let fields = split_screen(&app).join("\n");
    for date in ["2026/12/16", "2026/12/20", "2026/12/14"] {
        assert!(fields.lines().any(|line| line.contains(date) && line.contains(&date.replace('/', "-"))),
            "{fields}");
    }
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    command(&mut app, "diffonly");
    terminal.draw(|frame| crate::tui::render::draw(frame, &app)).unwrap();
    let screen = terminal.backend().to_string();
    assert_eq!(screen.matches("Received_date").count(), 2, "{screen}");
    assert_eq!(screen.matches("2026/12/16").count(), 9, "{screen}");
    assert_eq!(screen.matches("2026-12-16").count(), 9, "{screen}");
    assert!(!screen.contains("i/n") && !screen.contains("→"), "{screen}");
    key(&mut app, 'j');
    app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
    let screen = split_screen(&app).join("\n");
    assert_eq!(screen.matches("Reported_date").count(), 2, "{screen}");
    assert_eq!(screen.lines().filter(|line| ["2026/12/16", "2026/12/20", "2026/12/14",
        "2026-12-16", "2026-12-20", "2026-12-14"].iter().all(|s| line.contains(s))).count(), 9, "{screen}");
    enter(&mut app);
    assert_eq!(app.cursor, (1, 1));
    assert_eq!(app.file_diff.as_ref().unwrap().right.cursor, (1, 1));
    app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert_eq!(app.cursor, (0, 0));
}

#[test]
fn diffonly_shows_each_rows_changes_together_without_equal_cells_or_background() {
    let mut app = App::new(table("id\tdate\tstate\tnote\nEQUAL_ROW\t1\tx\tkeep\nA\told\topen\tSAME_NOTE\nB\tSAME_DATE\tpending\tok\n"), None, None);
    app.open_file_diff(
        table("id\tdate\tstate\tnote\nEQUAL_ROW\t1\tx\tkeep\nA\tnew\tdone\tSAME_NOTE\nB\tSAME_DATE\tready\tok\n"),
        "peer".into(), &DiffOptions::default(), false, true,
    ).unwrap();
    command(&mut app, "diffonly");
    let screen = split_screen(&app).join("\n");
    for hidden in ["EQUAL_ROW", "SAME_NOTE", "SAME_DATE", "note"] {
        assert!(!screen.contains(hidden), "{screen}");
    }
    assert_eq!(screen.matches("date").count(), 2, "{screen}");
    assert_eq!(screen.matches("state").count(), 2, "{screen}");
    let line = screen.lines().find(|line| line.contains("open")).unwrap();
    let (left, right) = line.split_at(line.char_indices().nth(60).unwrap().0);
    assert!(left.contains("old") && left.contains("open"), "{line}");
    assert!(right.contains("new") && right.contains("done"), "{line}");
    let other = screen.lines().find(|line| line.contains("pending")).unwrap();
    assert!(other.contains("ready"));
    assert_eq!(line.find("open"), other.find("pending"));
    assert_eq!(line.find("done"), other.find("ready"));
    key(&mut app, 'q');
    assert!(split_screen(&app).join("\n").contains("EQUAL_ROW"));
    assert_eq!(app.view().col_order, [0, 1, 2, 3]);
    assert!(!app.history.has_unsaved_export());
}

#[test]
fn diffonly_pages_by_record_and_scrolls_changed_columns_in_sync() {
    let make = |side: &str| {
        let labels = (1..=21).map(|n| format!("field{n:02}")).collect::<Vec<_>>();
        let mut text = labels.join("\t") + "\n";
        for row in 0..40 {
            let values = (1..=21).map(|n| format!("{side}{row:02}x{n:02}")).collect::<Vec<_>>();
            text.push_str(&values.join("\t"));
            text.push('\n');
        }
        table(&text)
    };
    let mut app = App::new(make("a"), None, None);
    app.open_file_diff(make("b"), "peer".into(), &DiffOptions::default(), false, true).unwrap();
    command(&mut app, "diffonly");
    let first = split_screen_at_height(&app, 14);
    let page = first.iter().filter(|s| s.contains("x01")).count();
    assert!(page > 1);
    app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
    for _ in 0..20 { key(&mut app, 'l'); }
    let second = split_screen_at_height(&app, 14).join("\n");
    assert_eq!(second.matches("field21").count(), 2, "{second}");
    assert!(second.contains(&format!("a{page:02}x21")) && second.contains(&format!("b{page:02}x21")), "{second}");
    enter(&mut app);
    assert_eq!(app.cursor, (page, 20));
    assert_eq!(app.file_diff.as_ref().unwrap().right.cursor, (page, 20));
}

#[test]
fn diffonly_keeps_stacked_panes_and_window_commands() {
    let mut app = App::new(table("id\tvalue\nA\told\n"), None, None);
    app.open_file_diff(table("id\tvalue\nA\tnew\n"), "peer".into(), &DiffOptions::default(), true, true).unwrap();
    command(&mut app, "diffonly");
    let stacked = split_screen_at_height(&app, 24);
    assert!(stacked[..12].iter().any(|s| s.contains("old")));
    assert!(stacked[12..].iter().any(|s| s.contains("new")));
    switch(&mut app);
    assert!(app.active_right());
    app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
    key(&mut app, 'H');
    assert!(split_screen(&app).iter().any(|s| s.contains("new") && s.contains("old")));
    command(&mut app, "diffonly");
    assert!(split_screen(&app).join("\n").contains("id"));
}

#[test]
fn diffonly_transfers_the_highlighted_pair_and_refreshes_after_undo() {
    let mut app = App::new(table("id\tstate\tnote\nA\topen\tone\nB\tkeep\ttwo\n"), None, None);
    app.open_file_diff(
        table("note\tstate\tid\nnew\tkeep\tB\none\tdone\tA\n"), "peer".into(),
        &DiffOptions { keys: vec!["id".into()], columns_by_position: false }, false, true,
    ).unwrap();
    command(&mut app, "diffonly");
    for ch in "jdo".chars() { key(&mut app, ch); }
    assert_eq!(app.table.cell(1, 2), "new");
    assert_eq!(app.table.cell(0, 1), "open");
    let screen = split_screen(&app).join("\n");
    assert!(!screen.contains("note") && !screen.contains("new") && screen.contains("open"), "{screen}");
    key(&mut app, 'u');
    assert_eq!(app.table.cell(1, 2), "two");
    for ch in "ggdp".chars() { key(&mut app, ch); }
    assert_eq!(app.file_diff.as_ref().unwrap().right.table.cell(1, 1), "open");
    switch(&mut app);
    key(&mut app, 'u');
    assert_eq!(app.file_diff.as_ref().unwrap().right.table.cell(1, 1), "done");
    assert!(!app.history.has_unsaved_export());
}

#[test]
fn diffonly_distinguishes_empty_from_masked_and_does_not_filter_exports() {
    let original = "id\ttext\tcount\n1\tunchanged\t1\n2\t\t2\n3\tsame\t3\n";
    let mut app = App::new(table(original), None, None);
    app.open_file_diff(
        table("id\ttext\tcount\n1\tunchanged\t1\n2\tfilled\t2\n3\tsame\t4\n"),
        "peer".into(), &DiffOptions::default(), false, true,
    ).unwrap();
    command(&mut app, "diffonly");
    let screen = split_screen(&app).join("\n");
    assert!(screen.contains("\"\"") && screen.contains("filled") && !screen.contains("same"), "{screen}");
    let dir = tempfile::tempdir().unwrap();
    let export = dir.path().join("export.tsv");
    command(&mut app, &format!("w {}", export.display()));
    assert_eq!(std::fs::read_to_string(export).unwrap(), original);
    assert!(!split_screen(&app).join("\n").contains("unchanged"));
}

#[test]
fn diffonly_identifies_changed_added_and_removed_records_by_key() {
    let mut app = App::new(table("state\tid\nold\tS1\ngone\tS2\n"), None, None);
    app.open_file_diff(
        table("id\tstate\nS3\tadded\nS1\tnew\n"), "peer".into(),
        &DiffOptions { keys: vec!["id".into()], columns_by_position: false }, false, true,
    ).unwrap();
    command(&mut app, "diffonly");
    let screen = split_screen(&app);
    for expected in [
        &["~", "old", "new"][..],
        &["-", "S2", "gone"],
        &["+", "S3", "added"],
    ] {
        assert!(screen.iter().any(|line| expected.iter().all(|s| line.contains(s))), "{screen:?}");
    }
    enter(&mut app);
    assert_eq!(app.cursor, (0, 0));
    assert_eq!(app.file_diff.as_ref().unwrap().right.cursor, (1, 1));
}

#[test]
fn diffonly_keeps_the_change_in_view_after_a_long_shared_prefix() {
    let data = |tail| table(&format!("id\tdetail\nA\t{}{}\n", "前缀".repeat(70), tail));
    let mut app = App::new(data("旧值"), None, None);
    app.open_file_diff(data("新值"), "peer".into(), &DiffOptions::default(), false, true).unwrap();
    command(&mut app, "diffonly");
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 18)).unwrap();
    term.draw(|frame| crate::tui::render::draw(frame, &app)).unwrap();
    let screen = term.backend().to_string();
    assert_eq!(screen.matches("detail").count(), 2, "{screen}");
    assert!(screen.lines().any(|line| line.contains("旧值") && line.contains("新值")), "{screen}");
}

#[test]
fn diffonly_respects_narrow_keyed_dates_and_hidden_fields() {
    let mut app = App::new(table("id\tdate\nS001\t2026/12/16\n"), None, None);
    app.open_file_diff(
        table("id\tdate\nS001\t2026-12-16\n"), "peer".into(),
        &DiffOptions { keys: vec!["id".into()], ..Default::default() }, false, true,
    ).unwrap();
    key(&mut app, 'l');
    key(&mut app, '-');
    command(&mut app, "diffonly");
    let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(55, 16)).unwrap();
    term.draw(|frame| crate::tui::render::draw(frame, &app)).unwrap();
    let screen = term.backend().to_string();
    assert!(!screen.contains("S001"), "{screen}");
    assert!(screen.lines().any(|line| ["2026/12/16", "2026-12-16"]
        .iter().all(|s| line.contains(s))), "{screen}");
    enter(&mut app);
    assert!(app.active_right());
    assert_eq!(app.active_table_mut().current_phys_col(), Some(1));
    assert_eq!(app.view().col_order, [0]);
    key(&mut app, '-');
    command(&mut app, "diffonly");
    enter(&mut app);
    assert!(app.active_table_mut().status_msg.as_deref().unwrap().contains("hidden"));
}

#[test]
fn name_comparison_without_shared_columns_still_reports_unpaired_rows() {
    let mut app = App::new(table("a\n1\n2\n"), None, None);
    let opts = DiffOptions { columns_by_position: false, ..Default::default() };
    app.open_file_diff(table("b\n1\n"), "peer".into(), &opts, false, true).unwrap();
    let screen = split_screen(&app);
    assert!(screen[0].contains("3 unpaired (2 left, 1 right)"), "{}", screen[0]);
}

#[test]
fn identical_panes_show_one_fold_without_changing_data() {
    let text = "id\tlabel\n1\tfirst\n2\tsecond\n3\tthird\n";
    let mut app = App::new(table(text), None, None);
    assert!(!app.open_file_diff(table(text), "same".into(), &DiffOptions::default(), false, true)
        .unwrap());
    let screen = split_screen(&app).join("\n");
    assert!(screen.contains("No differences"));
    assert_eq!(screen.matches("3 unchanged rows").count(), 2);
    assert!(!screen.contains("first"));
    assert_eq!(app.visible_dims(), (3, 2));
    assert!(!app.history.has_unsaved_export());
}

#[test]
fn comparison_opens_with_wrong_header_and_recomputes_after_role_change() {
    let mut app = App::new(table("Report\tleft\nID\tLabel\tCode\n1\tx\tA\n"), None, None);
    app.open_file_diff(
        table("Report\tright\nID\tLabel\tCode\n1\tx\tA\n"),
        "right.tsv".into(), &DiffOptions::default(), false, false,
    ).unwrap();

    for side in [false, true] {
        if side {
            switch(&mut app);
        }
        assert_eq!(app.active_right(), side);
        key(&mut app, 'g');
        enter(&mut app);
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        enter(&mut app);
        assert_eq!(app.active_table_mut().table.col_name(0), Some("ID"));
    }

    let diff = app.file_diff.as_ref().unwrap();
    assert!(diff.error.is_none());
    assert!(diff.result.changed_rows.is_empty());
    assert_eq!(diff.result.metadata_changes.len(), 1);
    assert_eq!(diff.result.metadata_changes[0].kind, DiffKind::Changed);
    command(&mut app, "diffmeta");
    assert!(matches!(app.file_diff.as_ref().unwrap().inspection, Some(Inspection { panel: DiffPanel::Metadata, .. })));
    enter(&mut app);
    let backend = ratatui::backend::TestBackend::new(96, 24);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| crate::tui::render::draw(frame, &app)).unwrap();
    let screen = terminal.backend().to_string();
    assert!(screen.contains("Report left"));
    assert!(screen.contains("Report right"));
    key(&mut app, 'q');
    key(&mut app, 'q');
    key(&mut app, 'u');
    assert_eq!(app.active_table_mut().table.col_name(0), Some("Report"));
    assert_eq!(app.active_table_mut().table.meta_lines().len(), 0);
}

#[test]
fn diff_help_returns_to_the_same_expanded_value_and_pane() {
    let mut app = App::new(table("id\tname\n1\tleft\n2\ta\n"), None, None);
    app.open_file_diff(
        table("id\tname\n1\tright\n2\tb\n"),
        "peer.tsv".into(),
        &DiffOptions::default(),
        false,
        false,
    )
    .unwrap();
    switch(&mut app);
    command(&mut app, "diffdetail");
    enter(&mut app);
    let snapshot = |app: &App| {
        let diff = app.file_diff.as_ref().unwrap();
        let panel = diff.inspection.as_ref().unwrap();
        (
            diff.active_right,
            panel.panel,
            panel.cursor,
            panel.value_scroll,
        )
    };
    let before = snapshot(&app);
    assert_eq!(before.3, Some(0));
    let f1 = KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE);
    app.handle_key(f1);
    assert!(matches!(app.active_table_mut().mode, Mode::Help(_)));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(snapshot(&app), before);
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(snapshot(&app).3, None);
}

#[test]
fn both_panes_keep_normal_keys_and_undo_without_realigning_hidden_records() {
    let mut app = App::new(table("id\tvalue\nA\t1\nX\t9\nK\t2\nB\t3\n"), None, None);
    app.open_file_diff(
        table("id\tvalue\nA\t1\nK\t2\nB\t3\n"),
        "right.tsv".into(),
        &DiffOptions::default(),
        false,
        false,
    )
    .unwrap();
    let aligned = app.file_diff.as_ref().unwrap().result.rows.as_ptr();

    key(&mut app, 'l');
    key(&mut app, '-');
    assert_eq!(app.view().col_order, [0]);
    assert_eq!(
        app.file_diff.as_ref().unwrap().right.view().col_order,
        [0, 1]
    );
    key(&mut app, 'u');
    assert_eq!(app.view().col_order, [0, 1]);
    key(&mut app, '3');
    key(&mut app, 'G');
    assert_eq!(app.current_phys_row(), Some(2));
    key(&mut app, 'd');
    assert_eq!(app.view().row_indices.len(), 4);
    key(&mut app, 'd');
    let diff = app.file_diff.as_ref().unwrap();
    assert_eq!(&*app.view().row_indices, &[0, 1, 3]);
    assert_eq!(diff.right.view().row_indices.len(), 3);
    assert_eq!(diff.projection.marks[0][1], DiffKind::Removed);
    assert_eq!(diff.projection.marks[1][1], DiffKind::Added);
    assert_eq!(diff.result.rows.as_ptr(), aligned);

    key(&mut app, 'u');
    assert_eq!(
        app.file_diff.as_ref().unwrap().projection.marks[1][1],
        DiffKind::Equal
    );
    switch(&mut app);
    key(&mut app, '-');
    assert_eq!(
        app.file_diff.as_ref().unwrap().right.view().col_order.len(),
        1
    );
    assert_eq!(app.view().col_order, [0, 1]);
    key(&mut app, 'u');
    key(&mut app, 'd');
    key(&mut app, 'd');
    assert_eq!(
        app.file_diff
            .as_ref()
            .unwrap()
            .right
            .view()
            .row_indices
            .len(),
        2
    );
    assert_eq!(app.view().row_indices.len(), 4);
    key(&mut app, 'u');
    assert_eq!(
        app.file_diff
            .as_ref()
            .unwrap()
            .right
            .view()
            .row_indices
            .len(),
        3
    );
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    assert_eq!(
        app.file_diff
            .as_ref()
            .unwrap()
            .right
            .view()
            .row_indices
            .len(),
        2
    );
    key(&mut app, 'u');
    assert_eq!(
        app.file_diff.as_ref().unwrap().result.rows.as_ptr(),
        aligned
    );
}

#[test]
fn substitution_refreshes_comparison_marks_and_undo_clears_them() {
    let source = "id\tvalue\nA\told\n";
    let mut app = App::new(table(source), None, None);
    let options = DiffOptions {
        keys: vec!["id".into()],
        ..DiffOptions::default()
    };
    app.open_file_diff(table(source), "peer.tsv".into(), &options, false, false)
        .unwrap();

    command(&mut app, "s/old/new/");
    assert_eq!(app.table.cell(0, 1), "new");
    let diff = app.file_diff.as_ref().unwrap();
    assert_eq!(diff.right.table.cell(0, 1), "old");
    assert_eq!(diff.projection.marks[0][0], DiffKind::Changed);
    key(&mut app, 'u');
    assert_eq!(app.table.cell(0, 1), "old");
    assert_eq!(app.file_diff.as_ref().unwrap().projection.marks[0][0], DiffKind::Equal);
}

#[test]
fn rejected_transfers_disarm_only_the_requesting_pane() {
    let source = "id\tvalue\tflag\nA\ta\t0\nB\tb\t1\nC\tc\t0\n";
    for (peer, setup, keys, reason) in [
        ("id\tvalue\tflag\nA\ta\t0\nC\tc\t0\n", "", "ldddo", "unpaired"),
        (source, "", "ldddp", "already match"),
        (source, "cut id,flag", "ldddp", "Reveal both"),
        (source, "addcol metric = 0", "dddp", "original or unpacked"),
    ] {
        // Give the peer its own repeatable assignment on an editable field.
        let mut other = App::new(table(peer), None, None);
        let mut app = App::new(table(source), None, None);
        if setup.starts_with("addcol") {
            // Derived fields only pair with other derived fields.
            command(&mut app, "addcol metric = 1");
            command(&mut other, setup);
        }
        for c in "0lcwseed".chars() { key(&mut other, c); }
        other.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        if setup.starts_with("cut") {
            command(&mut other, setup);
        }
        let before = other.history.step_position();
        let removed = app.history.step_position().0 + 1;
        let options = DiffOptions { keys: vec!["id".into()], ..Default::default() };
        app.open_comparison(other, &options, false, false).unwrap();
        for c in keys.chars() { key(&mut app, c); }
        assert!(app.status_msg.as_deref().unwrap().contains(reason), "{:?}", app.status_msg);
        key(&mut app, '.');
        assert_eq!(app.view().row_indices.as_ref(), &[1, 2], "{reason}");
        assert_eq!(app.history.step_position(), (removed, removed));
        switch(&mut app);
        assert_eq!(app.active_table_mut().history.step_position(), before);
        if setup.starts_with("cut") {
            command(&mut app, "cut id,value,flag");
        }
        for c in "G0l.".chars() { key(&mut app, c); }
        let peer = app.active_table_mut();
        assert_eq!(peer.table.cell(peer.table.num_rows() - 1, 1), "seed", "{reason}");
    }
}

#[test]
fn transfers_reset_repeat_on_the_initiator_and_the_changed_target() {
    for (right, inspect, push) in [(false, false, true), (true, true, true), (true, false, false), (false, true, false)] {
        let mut app = App::new(table("id\tv\nA\t0\nB\tleft\nC\t3\n"), None, None);
        let options = DiffOptions { keys: vec!["id".into()], ..Default::default() };
        app.open_file_diff(table("id\tv\nA\t0\nB\tright\nC\t3\n"), "peer".into(), &options, false, false).unwrap();
        if !right { switch(&mut app); }
        for c in "lcwseed".chars() { key(&mut app, c); }
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        switch(&mut app);
        assert_eq!(app.active_right(), right);
        for c in "0ldd".chars() { key(&mut app, c); }
        if inspect {
            enter(&mut app);
            assert!(matches!(app.file_diff.as_ref().unwrap().inspection,
                Some(Inspection { panel: DiffPanel::Fields, .. })));
        }
        key(&mut app, 'd');
        key(&mut app, if push { 'p' } else { 'o' });
        key(&mut app, '.');
        let expected = if right == push { "right" } else { "left" };
        let requesting = app.active_table_mut();
        assert_eq!(requesting.view().row_indices.as_ref(), &[1, 2]);
        assert_eq!(requesting.table.cell(1, 1), expected);
        assert_eq!(requesting.history.step_position().0, if push { 1 } else { 2 });
        switch(&mut app);
        assert_eq!(app.active_table_mut().table.cell(1, 1), expected);
        if push {
            key(&mut app, '.');
            assert_eq!(app.active_table_mut().history.step_position(), (2, 2));
        } else {
            switch(&mut app);
        }
        key(&mut app, 'u');
        assert_eq!(app.active_table_mut().table.cell(1, 1), if expected == "left" { "right" } else { "left" });
    }
}

#[test]
fn folded_records_do_not_intercept_header_metadata_or_review_keys() {
    let text = "## note\nid\tvalue\nA\t1\nB\t2\nC\t3\n";
    let folded = || {
        let mut app = App::new(table(text), None, None);
        app.open_file_diff(table(text), "peer".into(), &DiffOptions::default(), false, true).unwrap();
        for c in "zodduzcgg".chars() { key(&mut app, c); }
        assert!(app.last_table_edit.is_some());
        assert!(app.file_diff.as_ref().unwrap().displayed_folds(&app).unwrap().at(0).is_some());
        app
    };
    for (keys, focus) in [("k", TableFocus::Header), ("kk", TableFocus::MetaBanner)] {
        for action in [".", "dw", "do", "dp"] {
            let mut app = folded();
            for c in keys.chars().chain(action.chars()) {
                key(&mut app, c);
            }
            assert_eq!(app.table_focus, focus, "{keys}{action}");
            let hint = app.status_msg.as_deref().unwrap();
            assert!(!hint.contains("fold"), "{keys}{action}: {hint}");
            assert_eq!(app.view().row_indices.as_ref(), &[0, 1, 2]);
            if action != "." {
                assert!(app.last_table_edit.is_none(), "{keys}{action}");
            }
        }
    }
    let mut app = folded();
    command(&mut app, "diffself");
    assert!(app.review.is_some());
    for c in ".qzo.".chars() { key(&mut app, c); }
    assert_eq!(app.view().row_indices.as_ref(), &[1, 2]);
}

#[test]
fn matching_transfer_cannot_replay_the_previous_deletion() {
    let source = "id\tvalue\nA\t1\nB\t2\nC\t3\n";
    let mut app = App::new(table(source), None, None);
    let options = DiffOptions { keys: vec!["id".into()], ..Default::default() };
    app.open_file_diff(table(source), "peer".into(), &options, false, false).unwrap();
    for c in "dddo".chars() {
        key(&mut app, c);
    }
    assert_eq!(app.status_msg.as_deref(), Some("Fields already match"));
    key(&mut app, '.');
    assert_eq!(&*app.view().row_indices, &[1, 2]);
}

#[test]
fn dot_repeat_keeps_each_panes_edit_and_ignores_alignment_placeholders() {
    let mut app = App::new(
        table("id\tcommon\ttail\nA\t1\ta\nK\t2\tk\nB\t3\tb\nC\t4\tc\n"),
        None,
        None,
    );
    app.open_file_diff(
        table("id\tcommon\textra\ttail\nA\t1\tx\ta\nX\t9\tx\tx\nK\t2\tx\tk\nB\t3\tx\tb\nC\t4\tx\tc\n"),
        "peer".into(),
        &DiffOptions {
            keys: vec!["id".into()],
            ..Default::default()
        },
        false,
        false,
    )
    .unwrap();

    // A left-side display gap for X must not become an edit target.
    for c in "dd.".chars() {
        key(&mut app, c);
    }
    assert_eq!(&*app.view().row_indices, &[2, 3]);

    switch(&mut app);
    key(&mut app, '.');
    let right = &app.file_diff.as_ref().unwrap().right;
    assert_eq!(&*right.view().row_indices, &[0, 1, 2, 3, 4]);
    assert!(right.status_msg.as_deref().unwrap().starts_with("No edit to repeat"));

    // Hiding on the right affects that pane only and disables dot repeat there.
    for c in "l-.".chars() {
        key(&mut app, c);
    }
    assert_eq!(app.file_diff.as_ref().unwrap().right.view().col_order, [0, 2, 3]);
    assert_eq!(app.view().col_order, [0, 1, 2]);
    key(&mut app, 'u');
    assert_eq!(app.file_diff.as_ref().unwrap().right.view().col_order, [0, 1, 2, 3]);

    switch(&mut app);
    key(&mut app, '.');
    assert_eq!(&*app.view().row_indices, &[3]);
    assert_eq!(&*app.file_diff.as_ref().unwrap().right.view().row_indices, &[0, 1, 2, 3, 4]);
}

#[test]
fn hiding_a_column_reprojects_when_a_whole_row_filter_changes_membership() {
    let source = "id\ttext\nA\tneedle\nB\tnone\n";
    let mut app = App::new(table(source), None, None);
    app.open_file_diff(
        table(source),
        "peer".into(),
        &DiffOptions::default(),
        false,
        false,
    )
    .unwrap();
    let base_alignment = app.file_diff.as_ref().unwrap().result.rows.as_ptr();
    command(&mut app, "filter $0 ~ /needle/");
    assert_eq!(&*app.view().row_indices, &[0]);
    assert_eq!(
        app.file_diff.as_ref().unwrap().projection.marks[1],
        [DiffKind::Equal, DiffKind::Added]
    );
    key(&mut app, 'l');
    key(&mut app, '-');
    assert!(app.view().row_indices.is_empty());
    assert_eq!(
        app.file_diff.as_ref().unwrap().projection.marks[1],
        [DiffKind::Added; 2]
    );
    assert_eq!(
        app.file_diff.as_ref().unwrap().result.rows.as_ptr(),
        base_alignment
    );
}

#[test]
fn diffonly_can_jump_into_right_when_left_has_no_rows() {
    let mut app = App::new(table("id\tvalue\nA\t1\n"), None, None);
    app.apply_filter_expr("$id == missing".into()).unwrap();
    app.open_file_diff(
        table("id\tvalue\nA\t1\n"),
        "right.tsv".into(),
        &DiffOptions::default(),
        false,
        false,
    )
    .unwrap();
    assert_eq!(
        app.file_diff.as_ref().unwrap().projection.marks[1][0],
        DiffKind::Added
    );
    command(&mut app, "diffonly");
    assert!(app.file_diff.as_ref().unwrap().only.is_some());
    enter(&mut app);
    assert!(app.active_right());
    assert_eq!(app.active_table_mut().current_phys_row(), Some(0));
}

#[test]
fn enter_on_a_confirmed_difference_shows_the_changed_field_in_either_pane() {
    let headers = (0..24).map(|i| format!("col_{i}")).collect::<Vec<_>>().join("\t");
    let values = vec!["same"; 23].join("\t");
    let mut app = App::new(table(&format!("{headers}\n{values}\tbefore\n")), None, None);
    app.open_file_diff(
        table(&format!("{headers}\n{values}\tafter\n")),
        "peer".into(),
        &DiffOptions::default(),
        false,
        false,
    )
    .unwrap();
    split_screen(&app);
    for right in [false, true] {
        if right {
            switch(&mut app);
        }
        enter(&mut app);
        let diff = app.file_diff.as_ref().unwrap();
        assert!(matches!(
            diff.inspection,
            Some(Inspection { panel: DiffPanel::Fields, cursor: 23, .. })
        ));
        assert!(split_screen(&app).iter().any(|line| line.contains("before") && line.contains("after")));
        key(&mut app, 'q');
        assert_eq!(app.active_right(), right);
        assert!(matches!(app.active_table_mut().mode, Mode::Normal));
    }
}

#[test]
fn enter_keeps_regular_row_details_on_equal_rows_and_compares_one_sided_rows() {
    let mut app = App::new(table("id\tvalue\nA\tsame\nB\tleft-only\n"), None, None);
    app.open_file_diff(
        table("id\tvalue\nA\tsame\nC\tright-only\n"),
        "peer".into(),
        &DiffOptions { keys: vec!["id".into()], ..Default::default() },
        false,
        false,
    )
    .unwrap();
    enter(&mut app);
    assert!(matches!(app.active_table_mut().mode, Mode::RowDetail(_)));
    key(&mut app, 'q');

    for (right, value) in [(false, "left-only"), (true, "right-only")] {
        if right {
            switch(&mut app);
        }
        key(&mut app, 'j');
        enter(&mut app);
        assert!(split_screen(&app).iter().any(|line| line.contains(value) && line.contains("(absent)")));
        key(&mut app, 'q');
    }
}

#[test]
fn row_markers_survive_nonumber_bookmarks_mono_and_transpose() {
    let mut app = App::new(table("id\tvalue\nA\t1\nB\t3\n"), None, None);
    app.open_file_diff(
        table("id\tvalue\nA\t2\nB\t3\n"),
        "right.tsv".into(),
        &DiffOptions::default(),
        false,
        false,
    )
    .unwrap();
    app.show_line_numbers = false;
    app.mono_theme = true;
    key(&mut app, ' ');
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
    terminal
        .draw(|frame| super::super::render::draw(frame, &app))
        .unwrap();
    let text = |terminal: &ratatui::Terminal<ratatui::backend::TestBackend>| {
        let buf = terminal.backend().buffer();
        buf.content
            .chunks(buf.area.width as usize)
            .map(|row| row.iter().map(|cell| cell.symbol()).collect::<String>())
            .collect::<Vec<_>>()
    };
    assert!(
        text(&terminal)
            .iter()
            .any(|line| line.contains("~★") && line.matches('~').count() == 2),
        "{:?}",
        text(&terminal)
    );
    command(&mut app, "transpose");
    terminal
        .draw(|frame| super::super::render::draw(frame, &app))
        .unwrap();
    assert!(
        text(&terminal).iter().any(|line| line.contains("~ row_1")),
        "{:?}",
        text(&terminal)
    );
}

#[test]
fn search_in_front_matter_does_not_follow_a_spurious_first_record() {
    let data = "## cohort\nid\tgroup\nA\tx\nB\ty\n";
    let mut app = App::new(table(data), None, None);
    app.open_file_diff(table(data), "right.tsv".into(), &Default::default(), false, false).unwrap();
    key(&mut app, 'G');
    for (pattern, focus, row) in [
        ("/cohort", TableFocus::MetaBanner, 1),
        ("/group", TableFocus::Header, 1),
        ("/^A$", TableFocus::Data, 0),
    ] {
        for ch in pattern.chars() { key(&mut app, ch); }
        enter(&mut app);
        assert_eq!(app.table_focus, focus, "{pattern}");
        assert_eq!(app.file_diff.as_ref().unwrap().right.cursor.0, row, "{pattern}");
    }
}

#[test]
fn committed_search_follows_its_pair_and_only_different_cells_get_field_emphasis() {
    let mut app = App::new(
        table("id\tlabel\tvalue\nA\tsame\t1\nB\tsame\t2\nC\tcommon\told\n"),
        None,
        None,
    );
    app.open_file_diff(
        table("id\tlabel\tvalue\nA\tsame\t1\nB\tsame\t2\nC\tcommon\tnew\n"),
        "right.tsv".into(),
        &DiffOptions {
            keys: vec!["id".into()],
            ..Default::default()
        },
        false,
        false,
    )
    .unwrap();

    key(&mut app, '/');
    for c in "common".chars() {
        key(&mut app, c);
    }
    assert_eq!(app.cursor.0, 2);
    assert_eq!(app.file_diff.as_ref().unwrap().right.cursor.0, 0);
    enter(&mut app);
    assert_eq!(app.file_diff.as_ref().unwrap().right.cursor.0, 2);

    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 24)).unwrap();
    terminal
        .draw(|frame| super::super::render::draw(frame, &app))
        .unwrap();
    let buf = terminal.backend().buffer();
    let tagged = |word: &str, x0: u16, x1: u16| -> bool {
        (0..buf.area.height)
            .find_map(|y| {
                (x0..x1.saturating_sub(word.len() as u16))
                    .find(|&x| {
                        (0..word.len() as u16)
                            .map(|d| buf[(x + d, y)].symbol())
                            .collect::<String>()
                            == word
                    })
                    .map(|x| buf[(x, y)].modifier.contains(Modifier::UNDERLINED))
            })
            .unwrap()
    };
    assert!(tagged("old", 0, 60));
    assert!(tagged("new", 60, 120));
    // Skip the active search highlight and check the equal field in the other pane.
    assert!(!tagged("common", 60, 120));
}

#[test]
fn entering_comparison_and_counted_difference_jumps_keep_counterparts() {
    let mut app = App::new(table("id\tv\nA\t1\nB\t2\nC\t3\nD\t4\n"), None, None);
    app.cursor.0 = 3;
    app.open_file_diff(
        table("id\tv\nA\t2\nB\t3\nC\t4\nD\t5\n"),
        "label.tsv".into(),
        &DiffOptions {
            keys: vec!["id".into()],
            ..Default::default()
        },
        false,
        false,
    )
    .unwrap();
    let right = &app.file_diff.as_ref().unwrap().right;
    assert_eq!(right.cursor.0, 3);
    assert!(right.source_path.is_none());
    key(&mut app, '2');
    key(&mut app, '[');
    key(&mut app, 'c');
    assert_eq!(app.cursor.0, 1);
    assert_eq!(app.file_diff.as_ref().unwrap().right.cursor.0, 1);
    key(&mut app, '2');
    key(&mut app, ']');
    key(&mut app, 'c');
    assert_eq!(app.cursor.0, 3);
    assert_eq!(app.file_diff.as_ref().unwrap().right.cursor.0, 3);
}

#[test]
fn difference_jumps_respect_header_focus_and_empty_pane_direction() {
    let mut app = App::new(table("id\tv\nA\t1\nB\t2\nC\t3\n"), None, None);
    app.open_file_diff(
        table("id\tv\nA\t9\nB\t2\nC\t3\n"),
        "peer".into(),
        &DiffOptions {
            keys: vec!["id".into()],
            ..Default::default()
        },
        false,
        true,
    )
    .unwrap();
    key(&mut app, 'k');
    assert_eq!(app.table_focus, TableFocus::Header);
    key(&mut app, ']');
    key(&mut app, 'c');
    assert_eq!(app.table_focus, TableFocus::Data);
    assert_eq!(app.current_phys_row(), Some(0));
    command(&mut app, "filter $id == absent");
    key(&mut app, '2');
    key(&mut app, ']');
    key(&mut app, 'c');
    assert!(app.active_right());
    assert_eq!(app.active_table_mut().current_phys_row(), Some(1));
    switch(&mut app);
    key(&mut app, '[');
    key(&mut app, 'c');
    assert!(app.active_right());
    assert_eq!(app.active_table_mut().current_phys_row(), Some(2));
}

#[test]
fn saving_and_closing_one_pane_keeps_the_unsaved_pane_open() {
    for close in ["ZZ", "wq"] {
        let temp = tempfile::tempdir().unwrap();
        let target = temp.path().join("right.tsv");
        let source = "id\tvalue\nA\t1\nB\t2\n";
        let mut app = App::new(table(source), None, None);
        app.open_file_diff(
            table(source),
            "other.tsv".into(),
            &DiffOptions::default(),
            false,
            true,
        )
        .unwrap();
        key(&mut app, 'l');
        key(&mut app, '-');
        switch(&mut app);
        command(&mut app, &format!("saveas \"{}\"", target.display()));
        key(&mut app, 'z');
        key(&mut app, 'o');
        key(&mut app, 'd');
        key(&mut app, 'd');
        assert!(app.active_table_mut().history.has_unsaved_export());
        let action = if close == "ZZ" {
            key(&mut app, 'Z');
            key(&mut app, 'Z')
        } else {
            command(&mut app, close)
        };
        assert_eq!(action, AppAction::Continue);
        assert!(app.file_diff.is_none());
        assert!(app.history.has_unsaved_export());
        assert_eq!(app.view().col_order, [0]);
        assert_eq!(
            std::fs::read_to_string(target).unwrap(),
            "id\tvalue\nB\t2\n"
        );
    }
}

#[test]
fn force_quit_discards_only_the_active_pane_and_keeps_the_other_history() {
    for standalone in [false, true] {
        for close_right in [false, true] {
            let source = "id\tvalue\nA\t1\nB\t2\n";
            let mut app = App::new(table(source), None, None);
            app.source_label = Some("left.tsv".into());
            app.open_file_diff(
                table(source),
                "right.tsv".into(),
                &DiffOptions::default(),
                false,
                standalone,
            )
            .unwrap();

            key(&mut app, 'l');
            key(&mut app, '-');
            switch(&mut app);
            key(&mut app, 'z');
            key(&mut app, 'o');
            key(&mut app, 'd');
            key(&mut app, 'd');
            if !close_right {
                switch(&mut app);
            }
            assert_eq!(command(&mut app, "q"), AppAction::Continue);
            assert!(app.file_diff.is_some());
            assert!(
                app.active_table_mut()
                    .status_msg
                    .as_deref()
                    .is_some_and(|msg| msg.contains("Unsaved"))
            );
            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

            let action = if close_right {
                command(&mut app, "q!")
            } else {
                key(&mut app, 'Z');
                key(&mut app, 'Q')
            };
            assert_eq!(action, AppAction::Continue);
            assert!(app.file_diff.is_none());
            let remaining = if close_right { "left.tsv" } else { "right.tsv" };
            assert_eq!(app.source_label.as_deref(), Some(remaining));
            assert!(app.history.has_unsaved_export());
            if close_right {
                assert_eq!(app.view().col_order, [0]);
            } else {
                assert_eq!(&*app.view().row_indices, &[1]);
            }
            key(&mut app, 'u');
            assert_eq!(app.view().col_order, [0, 1]);
            assert_eq!(&*app.view().row_indices, &[0, 1]);
            assert!(!app.history.has_unsaved_export());
            assert_eq!(command(&mut app, "q"), AppAction::Quit);
        }
    }
}

#[test]
fn quit_and_window_shortcuts_close_a_clean_pane_with_an_unsaved_peer() {
    for close in [':', 'q', 'c'] {
        let source = "id\tvalue\nA\t1\nB\t2\n";
        let mut app = App::new(table(source), None, None);
        app.open_file_diff(
            table(source),
            "right.tsv".into(),
            &DiffOptions::default(),
            false,
            true,
        )
        .unwrap();
        switch(&mut app);
        key(&mut app, 'z');
        key(&mut app, 'o');
        key(&mut app, 'd');
        key(&mut app, 'd');
        switch(&mut app);

        assert_eq!(command(&mut app, "qa"), AppAction::Continue);
        assert!(app.file_diff.is_some());
        assert!(
            app.status_msg
                .as_deref()
                .is_some_and(|msg| msg.contains(":qa!"))
        );

        let action = if close == ':' {
            command(&mut app, "q")
        } else {
            app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
            key(&mut app, close)
        };
        assert_eq!(action, AppAction::Continue);
        assert!(app.file_diff.is_none());
        assert_eq!(app.source_label.as_deref(), Some("right.tsv"));
        assert!(app.history.has_unsaved_export());
        assert_eq!(&*app.view().row_indices, &[1]);
    }
}

#[test]
fn explicit_quit_all_exits_both_panes_and_requires_force_for_unsaved_changes() {
    for force in [false, true] {
        let source = "id\tvalue\nA\t1\nB\t2\n";
        let mut app = App::new(table(source), None, None);
        app.open_file_diff(
            table(source),
            "right.tsv".into(),
            &DiffOptions::default(),
            false,
            false,
        )
        .unwrap();
        if force {
            key(&mut app, 'd');
            key(&mut app, 'd');
            switch(&mut app);
            key(&mut app, 'd');
            key(&mut app, 'd');
            assert_eq!(command(&mut app, "qa"), AppAction::Continue);
            assert!(app.file_diff.is_some());
        }
        assert_eq!(
            command(&mut app, if force { "qa!" } else { "qa" }),
            AppAction::Quit
        );
    }
}

#[test]
#[cfg(feature = "excel")]
fn switching_the_right_sheet_with_the_same_shape_rebuilds_the_comparison() {
    let temp = tempfile::tempdir().unwrap();
    let path = temp.path().join("comparison.xlsx");
    let mut workbook = rust_xlsxwriter::Workbook::new();
    for (name, value) in [("Same", "one"), ("Different", "two")] {
        let sheet = workbook.add_worksheet();
        sheet.set_name(name).unwrap();
        sheet.write_string(0, 0, "id").unwrap();
        sheet.write_string(0, 1, "value").unwrap();
        sheet.write_string(1, 0, "A").unwrap();
        sheet.write_string(1, 1, value).unwrap();
    }
    workbook.save(&path).unwrap();
    let (right, meta) =
        crate::file_diff::load_diff_input(&path, LoadOptions::default(), false).unwrap();
    let mut other = App::new(right, Some(path), None);
    other.excel_meta = meta;
    let mut app = App::new(table("id\tvalue\nA\tone\n"), None, None);
    assert!(
        !app.open_comparison(other, &DiffOptions::default(), false, false)
            .unwrap()
    );
    switch(&mut app);
    command(&mut app, "sheet 2");
    let diff = app.file_diff.as_ref().unwrap();
    assert_eq!(
        diff.right.excel_meta.as_ref().unwrap().active_sheet_name(),
        "Different"
    );
    assert_eq!(diff.projection.marks[0][0], DiffKind::Changed);
    assert_eq!(diff.projection.marks[1][0], DiffKind::Changed);
    command(&mut app, "sheet 1");
    assert!(
        app.file_diff
            .as_ref()
            .unwrap()
            .projection
            .changed
            .is_empty()
    );
}

#[test]
fn pane_exports_use_only_the_focused_table_and_protect_the_other_source() {
    let temp = tempfile::tempdir().unwrap();
    let left = temp.path().join("left.tsv");
    let right = temp.path().join("right.tsv");
    let output = temp.path().join("filtered.tsv");
    std::fs::write(&left, "id\tvalue\nA\t1\n").unwrap();
    std::fs::write(&right, "id\tvalue\nA\t2\nB\t3\n").unwrap();
    let mut app = App::new(table("id\tvalue\nA\t1\n"), Some(left.clone()), None);
    let other = App::new(table("id\tvalue\nA\t2\nB\t3\n"), Some(right.clone()), None);
    app.open_comparison(
        other,
        &DiffOptions {
            keys: vec!["id".into()],
            ..Default::default()
        },
        false,
        false,
    )
    .unwrap();
    command(&mut app, &format!("w! {}", right.display()));
    assert!(
        app.status_msg
            .as_deref()
            .is_some_and(|msg| msg.contains("other pane"))
    );
    assert_eq!(
        std::fs::read_to_string(&right).unwrap(),
        "id\tvalue\nA\t2\nB\t3\n"
    );
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    switch(&mut app);
    key(&mut app, 'd');
    key(&mut app, 'd');
    switch(&mut app);
    key(&mut app, 'Z');
    key(&mut app, 'Q');
    assert!(app.file_diff.is_none());
    assert_eq!(app.source_path.as_ref(), Some(&right));
    command(&mut app, &format!("w \"{}\"", output.display()));
    assert!(
        output.exists(),
        "{output:?}: {:?}",
        app.active_table_mut().status_msg
    );
    assert_eq!(
        std::fs::read_to_string(output).unwrap(),
        "id\tvalue\nB\t3\n"
    );
    key(&mut app, 'Z');
    assert_eq!(key(&mut app, 'Q'), AppAction::Quit);
    assert!(app.file_diff.is_none());
    assert_eq!(std::fs::read_to_string(left).unwrap(), "id\tvalue\nA\t1\n");
}

fn split_screen(app: &App) -> Vec<String> {
    split_screen_at_height(app, 16)
}

fn split_screen_at_height(app: &App, height: u16) -> Vec<String> {
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, height)).unwrap();
    terminal
        .draw(|frame| super::super::render::draw(frame, app))
        .unwrap();
    terminal
        .backend()
        .buffer()
        .content
        .chunks(120)
        .map(|line| line.iter().map(|cell| cell.symbol()).collect())
        .collect()
}

#[test]
fn comparison_cursor_bands_keep_changes_readable_in_both_themes() {
    for light in [false, true] {
        let mut app = App::new(table("id\tvalue\tnote\nalpha\told\tkept\nbeta\tsame\tplain\n"), None, None);
        app.light_theme = light;
        app.open_file_diff(
            table("id\tvalue\tnote\nalpha\tnew\tkept\nbeta\tsame\tplain\n"),
            "peer".into(),
            &DiffOptions { keys: vec!["id".into()], ..Default::default() },
            false,
            false,
        )
        .unwrap();
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 16)).unwrap();
        let render = |terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>, app: &App| {
            terminal.draw(|frame| super::super::render::draw(frame, app)).unwrap();
        };
        let cell = |terminal: &ratatui::Terminal<ratatui::backend::TestBackend>, word: &str| {
            let buf = terminal.backend().buffer();
            buf.content.chunks(120)
                .find_map(|line| {
                    line.windows(word.len()).find(|cells| {
                        cells.iter().zip(word.bytes())
                            .all(|(cell, byte)| cell.symbol().as_bytes() == [byte])
                    })
                })
                .unwrap()[0]
                .clone()
        };

        use super::super::theme::{DiffFocus, theme_for_mode};
        let theme = theme_for_mode(if light { ThemeMode::Light } else { ThemeMode::Dark });
        let style = |focus, different, side| theme.diff_focus_style(Style::default(), focus, different, side);
        let diff_row = style(DiffFocus::Row, true, None).bg.unwrap();
        let clean_col = style(DiffFocus::Column, false, None).bg.unwrap();
        let diff_cell = style(DiffFocus::Cell, true, None).bg.unwrap();

        render(&mut terminal, &app);
        assert_eq!(cell(&terminal, "alpha").bg, diff_cell);
        assert_eq!(cell(&terminal, "kept").bg, diff_row);
        assert_eq!(cell(&terminal, "beta").bg, clean_col);
        assert_eq!(cell(&terminal, "plain").bg, Color::Reset);
        let changed = cell(&terminal, "old");
        assert_eq!(changed.bg, diff_row);
        assert!(changed.modifier.contains(Modifier::UNDERLINED));
        assert_ne!(changed.fg, cell(&terminal, "kept").fg);
        let peer_style = cell(&terminal, "new");

        key(&mut app, 'l');
        render(&mut terminal, &app);
        let focused = cell(&terminal, "old");
        assert_eq!(focused.bg, diff_cell);
        assert_eq!(focused.fg, style(DiffFocus::Cell, true, Some(false)).fg.unwrap());
        assert!(focused.modifier.contains(Modifier::BOLD | Modifier::UNDERLINED));
        assert_eq!(cell(&terminal, "same").bg, clean_col);
        assert_eq!(cell(&terminal, "beta").bg, Color::Reset);
        assert_eq!(cell(&terminal, "new"), peer_style);

        key(&mut app, 'v');
        render(&mut terminal, &app);
        let selected = cell(&terminal, "old");
        assert_eq!(selected.bg, theme.bg_visual);
        assert!(selected.modifier.contains(Modifier::UNDERLINED | Modifier::REVERSED));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        key(&mut app, 'j');
        render(&mut terminal, &app);
        assert_eq!(cell(&terminal, "same").bg, style(DiffFocus::Cell, false, None).bg.unwrap());
        assert_eq!(cell(&terminal, "old").bg, style(DiffFocus::Column, true, None).bg.unwrap());
        assert_eq!(cell(&terminal, "kept").bg, theme.bg_diff_row);
    }
}

#[test]
fn duplicate_key_after_paste_can_be_undone_or_repaired_in_the_active_pane() {
    let input = "id\tvalue\nA\tfirst\nB\tlast\n";
    let mut app = App::new(table(input), None, None);
    app.open_file_diff(
        table(input), "peer.tsv".into(),
        &DiffOptions { keys: vec!["id".into()], ..Default::default() }, false, false,
    ).unwrap();
    switch(&mut app);
    app.paste_input("B\tupdated");
    assert!(app.file_diff.as_ref().unwrap().error.as_ref().unwrap().contains("duplicate key"));
    let backend = ratatui::backend::TestBackend::new(96, 24);
    let mut terminal = ratatui::Terminal::new(backend).unwrap();
    terminal.draw(|frame| crate::tui::render::draw(frame, &app)).unwrap();
    assert!(terminal.backend().to_string().contains("duplicate key"));
    key(&mut app, 'u');
    let diff = app.file_diff.as_ref().unwrap();
    assert!(diff.error.is_none() && diff.result.changed_rows.is_empty());
    app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
    assert!(app.file_diff.as_ref().unwrap().error.is_some());
    app.paste_input("A");
    let diff = app.file_diff.as_ref().unwrap();
    assert!(diff.error.is_none());
    assert_eq!(diff.result.changed_rows.len(), 1);
    assert_eq!(diff.right.table.cell(0, 1), "updated");
    assert_eq!(app.table.cell(0, 1), "first");
}

#[test]
fn comparison_shares_table_copy_and_pastes_only_into_the_active_pane() {
    let mut app = App::new(table("id\tvalue\nA\tleft\n"), None, None);
    app.open_file_diff(
        table("id\tvalue\nA\tright\n"), "peer".into(),
        &DiffOptions { keys: vec!["id".into()], ..Default::default() }, false, false,
    ).unwrap();
    key(&mut app, 'l');
    key(&mut app, 'y');
    key(&mut app, 'w');
    switch(&mut app);
    app.active_table_mut().cursor.1 = 1;
    key(&mut app, 'p');
    assert_eq!(app.active_table_mut().table.cell(0, 1), "left");
    let diff = app.file_diff.as_ref().unwrap();
    assert!(diff.result.changed_rows.is_empty());
    assert!(diff.right.history.has_unsaved_export());
    assert!(!app.history.has_unsaved_export());
    key(&mut app, 'u');
    assert_eq!(app.active_table_mut().table.cell(0, 1), "right");
    assert_eq!(app.table.cell(0, 1), "left");
}

#[test]
fn row_paste_fills_a_header_only_peer_even_if_all_column_names_differ() {
    let mut app = App::new(table("id\tname\textra\n1\tvalue\tignored\n"), None, None);
    app.open_file_diff(
        table("record\tlabel\n"), "empty.tsv".into(), &DiffOptions::default(), true, false,
    ).unwrap();
    key(&mut app, 'y');
    key(&mut app, 'y');
    switch(&mut app);
    key(&mut app, 'p');
    let pane = app.active_table_mut();
    assert_eq!(pane.table.num_rows(), 1);
    assert_eq!(pane.table.col_name(0), Some("record"));
    assert_eq!(pane.table.cell(0, 0), "1");
    assert_eq!(pane.table.cell(0, 1), "value");
    assert_eq!(pane.table.col_name(2), Some("extra"));
    assert_eq!(pane.table.cell(0, 2), "ignored");
    assert!(pane.status_msg.as_deref().unwrap().contains("used column order"));
    assert_eq!(app.table.cell(0, 2), "ignored");
    key(&mut app, 'u');
    assert_eq!(app.active_table_mut().table.num_rows(), 0);
}

#[test]
fn o_adds_a_row_in_the_active_empty_comparison_pane_then_accepts_paste() {
    let mut app = App::new(table("id\tname\n1\tleft\n"), None, None);
    app.open_file_diff(table("id\tname\n"), "empty.tsv".into(), &DiffOptions::default(), true, false).unwrap();
    key(&mut app, 'y');
    key(&mut app, 'y');
    switch(&mut app);
    assert_eq!(app.active_table_mut().table.num_rows(), 0);
    assert_eq!(key(&mut app, 'o'), AppAction::Continue);
    assert!(matches!(app.active_table_mut().mode, Mode::CellEdit(_)));
    enter(&mut app);
    assert_eq!(app.active_table_mut().table.num_rows(), 1);
    key(&mut app, 'V');
    key(&mut app, 'p');
    assert_eq!(app.active_table_mut().table.cell(0, 1), "left");
    assert_eq!(app.table.cell(0, 1), "left");
    assert!(app.file_diff.as_ref().unwrap().result.changed_rows.is_empty());
    key(&mut app, 'u');
    assert_eq!(app.active_table_mut().table.cell(0, 1), "");
    key(&mut app, 'u');
    assert_eq!(app.active_table_mut().table.num_rows(), 0);
}

#[test]
fn stacked_comparison_tracks_removed_rows_and_never_focuses_filler() {
    let mut app = App::new(table("id\tvalue\nA\tone\nB\ttwo\nC\tthree\nD\tfour\n"), None, None);
    app.light_theme = true;
    app.open_file_diff(
        table("id\tvalue\nB\ttwo\n"),
        "peer".into(),
        &DiffOptions { keys: vec!["id".into()], ..Default::default() },
        true,
        false,
    ).unwrap();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 30)).unwrap();
    let render = |terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>, app: &App| {
        terminal.draw(|frame| super::super::render::draw(frame, app)).unwrap();
    };
    use super::super::theme::DiffFocus;
    let theme = theme_for_mode(ThemeMode::Light);
    let band = |focus, different| theme.diff_focus_style(Style::default(), focus, different, None).bg.unwrap();

    render(&mut terminal, &app);
    let bg = |terminal: &ratatui::Terminal<ratatui::backend::TestBackend>, y| terminal.backend().buffer()[(0, y)].bg;
    let purple = band(DiffFocus::Row, true);
    let teal = band(DiffFocus::Row, false);
    assert_eq!(bg(&terminal, 2), purple);
    assert_eq!(bg(&terminal, 4), theme.bg_diff_row);
    key(&mut app, 'j');
    render(&mut terminal, &app);
    assert_eq!(bg(&terminal, 2), theme.bg_diff_row);
    assert_eq!(bg(&terminal, 3), teal);
    key(&mut app, 'j');
    render(&mut terminal, &app);
    assert_eq!(bg(&terminal, 4), purple);

    switch(&mut app);
    render(&mut terminal, &app);
    assert_eq!(bg(&terminal, 4), theme.bg_diff_row);
    let buffer = terminal.backend().buffer();
    assert_eq!(buffer.content.iter().filter(|cell| cell.symbol() == "−" && cell.bg == theme.bg_modal_selected).count(), 3);
    assert!(buffer.content.iter().any(|cell| cell.symbol() == "B" && cell.bg == band(DiffFocus::Cell, false)));
}

#[test]
fn monochrome_comparison_keeps_the_cell_cursor_on_a_changed_row() {
    let mut app = App::new(table("id\tvalue\nA\tleft\n"), None, None);
    app.mono_theme = true;
    app.open_file_diff(table("id\tvalue\nA\tright\n"), "peer".into(), &DiffOptions::default(), false, false).unwrap();
    key(&mut app, 'l');
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 15)).unwrap();
    terminal.draw(|frame| super::super::render::draw(frame, &app)).unwrap();
    let row = &terminal.backend().buffer().content[200..300];
    let left = row[..50].iter().find(|cell| cell.symbol() == "l").unwrap();
    let right = row[50..].iter().find(|cell| cell.symbol() == "r").unwrap();
    assert!(left.modifier.contains(Modifier::REVERSED | Modifier::UNDERLINED));
    assert!(right.modifier.contains(Modifier::UNDERLINED));
    assert!(!right.modifier.contains(Modifier::REVERSED));
    assert!(row.iter().all(|cell| cell.bg == Color::Reset && cell.fg == Color::Reset));
}

#[test]
fn narrow_comparison_keeps_the_row_mark_as_its_changed_field_scrolls_into_view() {
    let base = "identifier\tfirst_column\tchanged_column\nrow_id\tlong_unchanged_text\tbefore\n";
    let peer = base.replace("before", "after");
    let mut app = App::new(table(base), None, None);
    app.light_theme = true;
    app.open_file_diff(
        table(&peer),
        "peer".into(),
        &DiffOptions { keys: vec!["identifier".into()], ..Default::default() },
        false,
        false,
    )
    .unwrap();
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(60, 16)).unwrap();
    let render = |terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>, app: &App| {
        terminal.draw(|frame| super::super::render::draw(frame, app)).unwrap();
    };
    let row = |terminal: &ratatui::Terminal<ratatui::backend::TestBackend>, y| {
        (0..60).map(|x| terminal.backend().buffer()[(x, y)].symbol()).collect::<String>()
    };
    use super::super::theme::{DiffFocus, theme_for_mode};
    let theme = theme_for_mode(ThemeMode::Light);
    let row_color = theme.bg_diff_row;
    let focus_row = theme.diff_focus_style(Style::default(), DiffFocus::Row, true, None).bg.unwrap();
    let focus_col = theme.diff_focus_style(Style::default(), DiffFocus::Column, true, None).bg.unwrap();
    render(&mut terminal, &app);
    assert!(!row(&terminal, 1).contains("changed_column"));
    assert!(!row(&terminal, 2).contains("before"));
    for pane_start in [0, 30] {
        let gutter = &terminal.backend().buffer()[(pane_start, 2)];
        assert_eq!(gutter.symbol(), "~");
        assert_eq!(gutter.bg, if pane_start == 0 { focus_row } else { row_color });
    }
    key(&mut app, '2');
    key(&mut app, 'l');
    render(&mut terminal, &app);
    let headings = row(&terminal, 1);
    let headings: Vec<_> = headings.match_indices("changed_column").collect();
    assert_eq!(headings.len(), 2);
    for (x, _) in headings {
        assert_eq!(terminal.backend().buffer()[(x as u16, 1)].bg, if x < 30 { focus_col } else { row_color });
    }
    assert!(row(&terminal, 2).contains("before") && row(&terminal, 2).contains("after"));
}

#[test]
fn diffdetail_uses_compact_width_and_pages_by_the_current_window_height() {
    let headers = (0..72).map(|i| format!("C{i:02}")).collect::<Vec<_>>().join("\t");
    let row = vec!["same"; 72].join("\t");
    let mut app = App::new(table(&format!("{headers}\n{row}\n")), None, None);
    app.open_file_diff(
        table(&format!("{headers}\n{row}\n")),
        "peer".into(),
        &DiffOptions::default(),
        false,
        false,
    )
    .unwrap();
    command(&mut app, "diffdetail");
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(160, 24)).unwrap();
    let draw = |terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>, app: &App| {
        terminal.draw(|frame| super::super::render::draw(frame, app)).unwrap();
    };
    let press = |app: &mut App, c| {
        app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL));
    };
    let state = |app: &App| {
        let view = app.file_diff.as_ref().unwrap().inspection.as_ref().unwrap();
        (view.cursor, view.top.get())
    };
    draw(&mut terminal, &app);
    let buffer = terminal.backend().buffer();
    // At 160 terminal columns, the centered dialog uses 80, with borders at 40 and 119.
    assert_eq!(buffer[(40, 3)].symbol(), "┌");
    assert_eq!(buffer[(119, 3)].symbol(), "┐");

    // The modal is 18 rows high, with four rows occupied by borders, heading and footer.
    press(&mut app, 'f');
    draw(&mut terminal, &app);
    assert_eq!(state(&app), (14, 14));
    press(&mut app, 'd');
    draw(&mut terminal, &app);
    assert_eq!(state(&app), (21, 21));
    press(&mut app, 'u');
    press(&mut app, 'b');
    draw(&mut terminal, &app);
    assert_eq!(state(&app), (0, 0));

    terminal.backend_mut().resize(160, 18);
    draw(&mut terminal, &app);
    app.handle_key(KeyEvent::new(KeyCode::PageDown, KeyModifiers::NONE));
    assert_eq!(state(&app), (10, 10));
    key(&mut app, 'G');
    assert_eq!(state(&app), (71, 62));
    key(&mut app, 'g');
    key(&mut app, 'g');
    assert_eq!(state(&app), (0, 0));
}

#[test]
fn diffcolumns_aligns_header_changes_and_column_mappings() {
    let wide_name = format!("{}-complete-name-tail", "長列".repeat(8));
    let mut left_header = ["", "", "", "", "", "", "", "", "", "", "left-only"];
    left_header[0] = "id";
    left_header[1] = &wide_name;
    let right_header = ["id", "right-header", "", "", "", "", "", "", "", ""];
    let data = "A\tx\tx\tx\tx\tx\tx\tx\tx\tx";
    let mut app = App::new(table(&format!("{}\n{data}\n", left_header.join("\t"))), None, None);
    let right = format!("{}\n{data}\n", right_header.join("\t"));
    app.open_file_diff(
        DataTable::from_reader(
            right.as_bytes(),
            false,
            LoadOptions { has_header: false, ..Default::default() },
        ).unwrap(),
        "peer".into(),
        &DiffOptions::default(),
        false,
        false,
    ).unwrap();
    command(&mut app, "diffcolumns");
    let result = &app.file_diff.as_ref().unwrap().result;
    assert_eq!(result.header_changes.len(), 1);
    assert_eq!(result.columns.len(), 11);

    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(74, 24)).unwrap();
    terminal.draw(|frame| super::super::render::draw(frame, &app)).unwrap();
    let buffer = terminal.backend().buffer();
    let modal = inspection_rect(DiffPanel::Columns, buffer.area);
    let row = |y| (modal.x + 1..modal.right() - 1)
        .map(|x| buffer[(x, y)].symbol()).collect::<Vec<_>>();
    let header = row(modal.y + 1);
    let separator = header.iter().position(|&text| text == "│").unwrap();
    assert!(header.concat().contains('…') && header.concat().contains("right-header"));
    for y in modal.y + 2..modal.y + 13 {
        assert_eq!(row(y)[separator], "│");
    }
    let last = row(modal.y + 12);
    assert!(last[..separator].concat().contains("11 left-only"));
    assert_eq!(last[separator + 1..].concat().trim(), "—");

    key(&mut app, 'j');
    key(&mut app, 'j');
    enter(&mut app);
    terminal.draw(|frame| super::super::render::draw(frame, &app)).unwrap();
    let screen = terminal.backend().to_string();
    assert!(screen.contains("complete-name-tail") && screen.contains(" Right "));
    key(&mut app, 'q');
    terminal.draw(|frame| super::super::render::draw(frame, &app)).unwrap();
    assert!(terminal.backend().to_string().contains("Column and header differences"));
}

#[test]
fn diffdetail_aligns_values_and_keeps_the_right_value_visible() {
    let long_value = format!("左側の長い値を何度も繰り返す {}complete-tail", "x".repeat(320));
    let mut app = App::new(
        table(&format!("id\t长字段名称\tempty\tleft-only\nA\t{long_value}\t\tx\n")),
        None,
        None,
    );
    app.open_file_diff(
        table("id\t长字段名称\tempty\nA\tright\t\n"),
        "peer".into(),
        &DiffOptions { keys: vec!["id".into()], ..Default::default() },
        false,
        false,
    )
    .unwrap();
    command(&mut app, "diffdetail");
    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(54, 16)).unwrap();
    let screen = |terminal: &mut ratatui::Terminal<ratatui::backend::TestBackend>, app: &App| {
        terminal.draw(|frame| super::super::render::draw(frame, app)).unwrap();
        terminal.backend().buffer().content.chunks(54)
            .map(|line| line.iter().map(|cell| cell.symbol().to_owned()).collect::<Vec<_>>())
            .collect::<Vec<_>>()
    };
    let rows = screen(&mut terminal, &app);
    let find = |needle: &str| rows.iter().find(|row| row.concat().contains(needle)).unwrap();
    let dividers = |row: &[String]| row.iter().enumerate()
        .filter_map(|(i, text)| (text == "│").then_some(i)).collect::<Vec<_>>();
    let heading = find("Field");
    let changed = find("right");
    assert!(heading.concat().contains("Left") && heading.concat().contains("Right"));
    assert!(changed.concat().contains('…') && changed.concat().contains('~'));
    assert_eq!(dividers(heading), dividers(changed));
    assert_eq!(dividers(heading), dividers(find("(absent)")));
    assert_eq!(dividers(heading), dividers(find("\"\"")));

    key(&mut app, 'j');
    enter(&mut app);
    screen(&mut terminal, &app);
    app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
    assert!(matches!(
        app.file_diff.as_ref().unwrap().inspection.as_ref().unwrap().value_scroll,
        Some(3)
    ));
    key(&mut app, 'G');
    let expanded: Vec<_> = screen(&mut terminal, &app).iter().map(|row| row.concat()).collect();
    assert!(expanded.concat().replace([' ', '│'], "").contains("complete-tail"), "{expanded:#?}");
    assert!(expanded.iter().any(|row| row.contains("right")));
    key(&mut app, 'q');
    assert!(screen(&mut terminal, &app).iter().any(|row| row.concat().contains("Field")));
}

#[test]
fn search_highlighting_is_visible_in_a_focused_changed_cell() {
    let mut app = App::new(table("id\tvalue\nA\tAAhit-hitBB\n"), None, None);
    app.open_file_diff(
        table("id\tvalue\nA\tCChit-hitDD\n"),
        "peer".into(),
        &DiffOptions { keys: vec!["id".into()], ..Default::default() },
        false,
        false,
    )
    .unwrap();
    for ch in "g/hit".chars() {
        key(&mut app, ch);
    }
    enter(&mut app);

    let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 16)).unwrap();
    terminal.draw(|frame| super::super::render::draw(frame, &app)).unwrap();
    let buffer = terminal.backend().buffer();
    let row = buffer.content.chunks(120)
        .find(|line| line.iter().any(|cell| cell.symbol() == "h"))
        .unwrap();
    let left = &row[..60];
    let changed = left.iter().find(|cell| cell.symbol() == "A" && cell.modifier.contains(Modifier::UNDERLINED)).unwrap();
    let highlighted: String = left.iter()
        .filter(|cell| cell.bg == changed.bg && cell.modifier.contains(Modifier::REVERSED))
        .map(|cell| cell.symbol()).collect();
    assert_eq!(highlighted, "hithit");
    assert!(!row[60..].iter().any(|cell| cell.modifier.contains(Modifier::REVERSED)));
}

fn assert_blank_filler(row: &str, reference: &str, pane: usize) {
    let pane_cells = |line: &str| {
        line.chars().skip(pane * 60).take(60).collect::<Vec<_>>()
    };
    let cells = pane_cells(row);
    assert_eq!(cells[0], '−');
    assert!(
        cells.iter().skip(1).all(|&c| matches!(c, '│' | '┃' | ' ')),
        "{row}"
    );
    let dividers = |cells: Vec<char>| {
        cells.into_iter().enumerate()
            .filter(|&(_, c)| matches!(c, '│' | '┃'))
            .collect::<Vec<_>>()
    };
    let expected = dividers(pane_cells(reference));
    assert!(expected.len() >= 2, "{reference}");
    assert_eq!(dividers(cells), expected, "{row}");
}

fn insertion_pair(data: &str) -> App {
    let mut app = App::new(table(data), None, None);
    app.open_file_diff(
        table("id\tv\nALPHA\t1\nINSERTED\t2\nOMEGA\t3\n"),
        "peer".into(),
        &DiffOptions {
            keys: vec!["id".into()],
            ..Default::default()
        },
        false,
        false,
    )
    .unwrap();
    app
}

#[test]
fn interaction_boundary_inline_draft_stays_next_to_anchor_across_fillers() {
    for (data, keys, expected) in [
        ("id\tv\nALPHA\t1\nOMEGA\t3\n", "o", "A+−Z"),
        ("id\tv\nALPHA\t1\nOMEGA\t3\n", "jO", "A−+Z"),
        ("id\tv\nALPHA\t1\n", "o", "A+−−"),
        ("id\tv\nOMEGA\t3\n", "O", "−−+Z"),
        ("id\tv\nOMEGA\t3\n", "kO", "+−−Z"),
        ("id\tv\n", "O", "+−−−"),
        ("id\tv\n", "o", "+−−−"),
    ] {
        let mut app = insertion_pair(data);
        for c in keys.chars() {
            key(&mut app, c);
        }
        let screen = split_screen(&app);
        let rows: String = screen.iter().filter_map(|line| {
            let left: String = line.chars().take(60).collect();
            match left.chars().next()? {
                marker @ ('+' | '−') => Some(marker),
                _ if left.contains("ALPHA") => Some('A'),
                _ if left.contains("OMEGA") => Some('Z'),
                _ => None,
            }
        }).collect();
        assert_eq!(rows, expected, "{keys}: {screen:?}");
    }
}

#[test]
fn interaction_boundary_form_uses_active_pane_height_before_alignment() {
    let mut app = insertion_pair("id\tv\nALPHA\t1\nOMEGA\t3\n");
    key(&mut app, 'o');
    app.handle_key(KeyEvent::new(KeyCode::F(3), KeyModifiers::NONE));
    for (active, peer, expected) in [(6, 5, 2), (5, 6, 1)] {
        let windows = aligned_windows(
            app.file_diff.as_ref().unwrap(),
            &app,
            Rect::new(0, 0, 120, active),
            Rect::new(0, active, 120, peer),
        ).unwrap();
        assert_eq!(windows[0].end - windows[0].start, expected);
    }
}

#[test]
fn keyed_insertions_leave_blank_display_slots_without_changing_row_operations() {
    let mut app = App::new(
        table("## Left notes\nid\tv\nALPHA\t1\nOMEGA\t3\n"),
        None,
        None,
    );
    app.open_file_diff(
        table("id\tv\nALPHA\t1\nINSERTED\t2\nOMEGA\t3\n"),
        "peer".into(),
        &DiffOptions {
            keys: vec!["id".into()],
            ..Default::default()
        },
        false,
        false,
    )
    .unwrap();

    let screen = split_screen(&app);
    let inserted = screen
        .iter()
        .find(|line| line.contains("INSERTED"))
        .unwrap();
    let paired = screen.iter().find(|line| line.matches("ALPHA").count() == 2).unwrap();
    assert_blank_filler(inserted, paired, 0);
    assert!(
        screen.iter().any(|line| line.matches("OMEGA").count() == 2),
        "{screen:?}"
    );
    key(&mut app, 'j');
    assert_eq!(app.cursor.0, 1);
    assert_eq!(app.current_phys_row(), Some(1));
    key(&mut app, 'd');
    key(&mut app, 'd');
    assert_eq!(&*app.view().row_indices, &[0]);
    assert_eq!(
        &*app.file_diff.as_ref().unwrap().right.view().row_indices,
        &[0, 1, 2]
    );
    key(&mut app, 'u');
    assert_eq!(&*app.view().row_indices, &[0, 1]);

    switch(&mut app);
    command(&mut app, "sort id:r");
    let comparison = app.file_diff.as_ref().unwrap();
    assert_eq!(&*comparison.right.view().row_indices, &[2, 1, 0]);
    assert!(comparison.projection.alignment.is_none());
}

#[test]
fn completely_empty_pane_can_render_fillers() {
    let mut app = App::new(table(""), None, None);
    app.open_file_diff(
        table("id\tv\nALPHA\t1\nOMEGA\t3\n"),
        "peer".into(),
        &DiffOptions::default(),
        false,
        false,
    )
    .unwrap();
    let screen = split_screen(&app);
    for value in ["ALPHA", "OMEGA"] {
        let row = screen.iter().find(|line| line.contains(value)).unwrap();
        // The empty pane has no data row of its own. Its headers use the same column slots.
        assert_blank_filler(row, &screen[1], 0);
    }
}

#[test]
fn consecutive_replacements_after_a_deletion_keep_their_relative_alignment() {
    let mut app = App::new(
        table("id\tv\nSTART\t1\nREMOVED\t2\nANCHOR\t3\nLEFT_ONE\t4\nLEFT_TWO\t5\nEND\t8\n"),
        None,
        None,
    );
    app.open_file_diff(
        table("id\tv\nSTART\t1\nANCHOR\t3\nRIGHT_ONE\t6\nRIGHT_TWO\t7\nEND\t8\n"),
        "peer".into(),
        &DiffOptions::default(),
        false,
        false,
    )
    .unwrap();
    let screen = split_screen(&app);
    assert!(screen[0].contains("3 differing rows"));
    assert!(screen.iter().any(|line| line.contains("LEFT_ONE") && line.contains("RIGHT_ONE")));
    assert!(screen.iter().any(|line| line.contains("LEFT_TWO") && line.contains("RIGHT_TWO")));
    let deleted = screen.iter().find(|line| line.contains("REMOVED")).unwrap();
    let paired = screen.iter().find(|line| line.matches("ANCHOR").count() == 2).unwrap();
    assert_blank_filler(deleted, paired, 1);
}

fn wide_table(columns: impl IntoIterator<Item = usize>) -> DataTable {
    let headers: Vec<_> = columns.into_iter().map(|index| format!("FIELD_{index:02}")).collect();
    let values = vec!["x"; headers.len()].join("\t");
    table(&format!("{}\n{values}\n", headers.join("\t")))
}

#[test]
fn matching_column_orders_share_the_horizontal_view_in_both_directions() {
    let mut app = App::new(wide_table(0..16), None, None);
    app.open_file_diff(
        wide_table(0..16), "peer".into(), &DiffOptions::default(), false, true,
    ).unwrap();

    for key_value in "12l".chars() {
        key(&mut app, key_value);
    }
    let header = split_screen(&app)[1].chars().collect::<Vec<_>>();
    let left = header[..60].iter().collect::<String>();
    let right = header[60..].iter().collect::<String>();
    assert!(left.contains("FIELD_12") && right.contains("FIELD_12"), "{left:?} | {right:?}");
    assert_eq!(app.file_diff.as_ref().unwrap().right.cursor.1, 12);
    assert!(!app.active_right());

    switch(&mut app);
    for key_value in "5h".chars() {
        key(&mut app, key_value);
    }
    let header = split_screen(&app)[1].chars().collect::<Vec<_>>();
    assert!(header[..60].iter().collect::<String>().contains("FIELD_07"));
    assert!(header[60..].iter().collect::<String>().contains("FIELD_07"));
    assert_eq!(app.cursor.1, 7);
    assert!(app.active_right());
    assert!(!app.history.has_unsaved_export());

    for key_value in "gcFIELD_14".chars() {
        key(&mut app, key_value);
    }
    enter(&mut app);
    assert_eq!(app.cursor.1, 14);
    assert_eq!(app.file_diff.as_ref().unwrap().right.cursor.1, 14);
    assert!(app.active_right());
}

#[test]
fn exiting_cell_or_header_edit_follows_the_final_column_in_either_pane() {
    let data = "id\tlabel\tvalue\nA\tone\t1\nB\ttwo\t2\n";
    for right in [false, true] {
        for header in [false, true] {
            for changed in [false, true] {
                let mut app = App::new(table(data), None, None);
                app.open_file_diff(table(data), "peer".into(), &DiffOptions::default(), right, false).unwrap();
                if right {
                    switch(&mut app);
                }
                if header {
                    key(&mut app, 'k');
                }
                key(&mut app, 'i');
                app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
                if changed {
                    key(&mut app, 'X');
                }
                let peer = if right { &app } else { &app.file_diff.as_ref().unwrap().right };
                assert_eq!(peer.cursor.1, 0, "do not follow a draft");
                app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                assert_eq!(app.active_right(), right);
                let (left, other) = (&app, app.file_diff.as_ref().unwrap().right.as_ref());
                let (active, peer) = if right { (other, left) } else { (left, other) };
                assert_eq!(active.mode, Mode::Normal);
                assert_eq!(active.cursor.1, 1);
                assert_eq!(peer.cursor.1, 1, "right={right} header={header} changed={changed}");
                assert_eq!(active.history.has_unsaved_export(), changed);
                assert!(!peer.history.has_unsaved_export());
                assert_eq!(peer.table.col_name(1), Some("label"));
                assert_eq!(peer.table.cell(0, 1), "one");
            }
        }
    }
}

#[test]
fn edit_exit_respects_reordered_and_unpaired_fields() {
    let left = "id\tfirst\tsecond\tleft_only\nA\tx\ty\tz\n";
    let right = "id\tsecond\tfirst\nA\ty\tx\n";
    let options = DiffOptions { columns_by_position: false, ..Default::default() };
    let mut app = App::new(table(left), None, None);
    app.open_file_diff(table(right), "peer".into(), &options, false, false).unwrap();
    for c in "lli".chars() { key(&mut app, c); }
    app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
    key(&mut app, 'X');
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.table.cell(0, 1), "xX");
    assert_eq!(app.file_diff.as_ref().unwrap().right.cursor.1, 2);
    key(&mut app, 'i');
    for _ in 0..2 {
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    }
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(app.cursor.1, 3);
    assert_eq!(app.file_diff.as_ref().unwrap().right.cursor.1, 2);
}

#[test]
fn header_edit_exit_follows_the_new_name_not_the_old_mapping() {
    let mut app = App::new(table("id\tlabel\nA\told\n"), None, None);
    let options = DiffOptions { columns_by_position: false, ..Default::default() };
    app.open_file_diff(table("id\tother\tlabelX\nA\tother\tnew\n"), "peer".into(), &options, false, false).unwrap();
    for c in "ki".chars() { key(&mut app, c); }
    app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    key(&mut app, 'X');
    enter(&mut app);
    assert_eq!(app.table.col_name(1), Some("labelX"));
    assert_eq!(app.file_diff.as_ref().unwrap().right.cursor.1, 2);
}

#[test]
fn reordered_columns_follow_the_corresponding_physical_field() {
    let mut app = App::new(wide_table(0..16), None, None);
    let options = DiffOptions { columns_by_position: false, ..Default::default() };
    app.open_file_diff(wide_table((0..16).rev()), "peer".into(), &options, false, true).unwrap();

    for key_value in "12l".chars() {
        key(&mut app, key_value);
    }
    let right = &app.file_diff.as_ref().unwrap().right;
    assert_eq!(right.cursor.1, 3);
    let header = split_screen(&app)[1].chars().collect::<Vec<_>>();
    assert!(header[..60].iter().collect::<String>().contains("FIELD_12"));
    assert!(header[60..].iter().collect::<String>().contains("FIELD_12"));
    assert_eq!(right.view().col_order, (0..16).collect::<Vec<_>>());

    switch(&mut app);
    for key_value in "3l".chars() {
        key(&mut app, key_value);
    }
    assert_eq!(app.cursor.1, 9);
    assert!(app.active_right());
}

#[test]
fn shared_columns_keep_substitution_preview_temporary() {
    let names: Vec<_> = (0..16).map(|index| format!("FIELD_{index:02}")).collect();
    let mut values = ["value"; 16];
    values[12] = "target";
    let text = format!("{}\n{}\n", names.join("\t"), values.join("\t"));
    let mut app = App::new(table(&text), None, None);
    app.open_file_diff(table(&text), "peer".into(), &DiffOptions::default(), false, true)
        .unwrap();
    let header = split_screen(&app)[1].clone();
    assert!(!header.contains("FIELD_12"));
    let start = app.rendered_col_start.get();

    for ch in ":%s/target".chars() {
        key(&mut app, ch);
    }
    let preview = split_screen(&app)[1].chars().collect::<Vec<_>>();
    assert!(preview[..60].iter().collect::<String>().contains("FIELD_12"));
    assert!(preview[60..].iter().collect::<String>().contains("FIELD_12"));
    assert_eq!(app.cursor.1, 0);
    assert_eq!(app.rendered_col_start.get(), start);

    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert_eq!(split_screen(&app)[1], header);
}

#[test]
fn missing_columns_keep_headers_and_cells_aligned_without_becoming_real_columns() {
    let mut app = App::new(table("id\tcommon\ttail\nA\twide_value\tlast\n"), None, None);
    app.open_file_diff(
        table("id\tcommon\textra\ttail\nA\tx\tinserted\tlast\n"),
        "peer".into(),
        &DiffOptions {
            keys: vec!["id".into()],
            columns_by_position: false,
        },
        false,
        false,
    )
    .unwrap();
    let lines = split_screen(&app);
    let header: Vec<_> = lines[1].chars().collect();
    let row: Vec<_> = lines[2].chars().collect();
    let in_pane =
        |line: &[char], pane: usize| line[pane * 60..(pane + 1) * 60].iter().collect::<String>();
    let left_header = in_pane(&header, 0);
    let right_header = in_pane(&header, 1);
    let left_row = in_pane(&row, 0);
    let right_row = in_pane(&row, 1);
    let index = |text: &str, value: &str| text.find(value).map(|pos| text[..pos].chars().count());
    assert_eq!(
        index(&left_header, "−"),
        index(&right_header, "extra"),
        "{lines:?}"
    );
    assert_eq!(
        index(&left_header, "tail"),
        index(&right_header, "tail"),
        "{lines:?}"
    );
    let insert_at = index(&right_row, "inserted").unwrap();
    assert!(
        left_row
            .chars()
            .skip(insert_at)
            .take("inserted".len())
            .all(char::is_whitespace),
        "{lines:?}"
    );

    key(&mut app, 'l');
    key(&mut app, 'l');
    assert_eq!(app.current_phys_col(), Some(2));
    key(&mut app, '-');
    assert_eq!(app.view().col_order, [0, 1]);
    assert_eq!(
        app.file_diff.as_ref().unwrap().right.view().col_order,
        [0, 1, 2, 3]
    );
    key(&mut app, 'u');
    assert_eq!(app.view().col_order, [0, 1, 2]);
}

#[test]
fn take_and_push_use_record_keys_and_column_names_and_target_history() {
    let mut app = App::new(table("id\tname\nA\told\nB\tstay\n"), None, None);
    let options = DiffOptions { keys: vec!["id".into()], columns_by_position: false };
    app.open_file_diff(table("name\tid\nstay\tB\nnew\tA\n"), "right.tsv".into(), &options, false, false).unwrap();
    for c in "ldo".chars() { key(&mut app, c); }
    assert_eq!(app.table.cell(0, 1), "new");
    assert!(app.file_diff.as_ref().unwrap().result.changed_rows.is_empty());
    for c in "udp".chars() { key(&mut app, c); }
    assert_eq!(app.file_diff.as_ref().unwrap().right.table.cell(1, 0), "old");
    assert_eq!(app.file_diff.as_ref().unwrap().right.table.cell(0, 0), "stay");
    switch(&mut app);
    key(&mut app, 'u');
    assert_eq!(app.active_table_mut().table.cell(1, 0), "new");
}

#[test]
fn folded_rows_need_an_explicit_target_for_destructive_actions() {
    let source = "id\tvalue\nA\t1\nB\t2\n";
    let mut app = App::new(table(source), None, None);
    app.open_file_diff(table(source), "peer.tsv".into(), &DiffOptions::default(), false, true).unwrap();
    for c in "dddw".chars() {
        key(&mut app, c);
    }
    assert!(!app.history.has_unsaved_export());
    assert_eq!(app.table.cell(0, 0), "A");
    assert_eq!(&*app.view().row_indices, &[0, 1]);
    for c in "zodd".chars() {
        key(&mut app, c);
    }
    assert_eq!(&*app.view().row_indices, &[1]);
}

#[test]
fn resolving_last_difference_keeps_the_edit_or_next_record_visible() {
    let mut source = String::from("id\tvalue\n");
    for row in 0..80 {
        source.push_str(&format!("{row}\trow-{row:03}\n"));
    }
    for (finish, landing) in [(KeyCode::Enter, 40), (KeyCode::Esc, 39)] {
        let mut app = App::new(table(&source.replace("row-039", "different")), None, None);
        app.open_file_diff(table(&source), "right.tsv".into(), &DiffOptions::default(), false, true).unwrap();
        app.cursor.1 = 1;
        key(&mut app, 'c');
        key(&mut app, 'w');
        app.paste_input("row-039");
        app.handle_key(KeyEvent::new(finish, KeyModifiers::NONE));
        assert!(app.file_diff.as_ref().unwrap().result.changed_rows.is_empty());
        assert_eq!(app.cursor, (landing, 1));
        assert!(split_screen_at_height(&app, 24).join("\n").contains(&format!("row-{landing:03}")));
    }
}
