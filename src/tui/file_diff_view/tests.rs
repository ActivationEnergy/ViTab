use super::*;
use crate::table::LoadOptions;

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

    // Removing a right-only column still affects only the active pane.
    for c in "lx.".chars() {
        key(&mut app, c);
    }
    assert_eq!(app.file_diff.as_ref().unwrap().right.view().col_order, [0, 3]);
    assert_eq!(app.view().col_order, [0, 1, 2]);
    key(&mut app, 'u');
    assert_eq!(app.file_diff.as_ref().unwrap().right.view().col_order, [0, 2, 3]);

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
fn diff_list_can_jump_into_right_when_left_has_no_rows() {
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
    assert!(app.file_diff.as_ref().unwrap().inspection.is_some());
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
fn comparison_keeps_difference_styles_when_the_cursor_crosses_them() {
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

        render(&mut terminal, &app);
        let changed = cell(&terminal, "old");
        let row_background = cell(&terminal, "kept").bg;
        assert_eq!(cell(&terminal, "value").bg, row_background);
        assert_ne!(cell(&terminal, "note").bg, row_background);
        assert_eq!(cell(&terminal, "alpha").bg, row_background);
        assert_ne!(changed.bg, row_background);
        let cursor_band = super::super::theme::theme_for(light).bg_cursorline;
        assert_eq!(cell(&terminal, "beta").bg, cursor_band);
        assert_eq!(cell(&terminal, "plain").bg, ratatui::style::Color::Reset);
        assert_ne!(cursor_band, row_background);
        assert_ne!(changed.bg, cell(&terminal, "new").bg);

        key(&mut app, 'l');
        render(&mut terminal, &app);
        let focused = cell(&terminal, "old");
        assert_eq!((focused.fg, focused.bg), (changed.fg, changed.bg));
        assert!(focused.modifier.contains(Modifier::BOLD | Modifier::UNDERLINED));
        assert_eq!(focused.modifier, changed.modifier);
        assert_eq!(cell(&terminal, "kept").bg, row_background);
        assert_eq!(cell(&terminal, "value").bg, row_background);
        assert_eq!(cell(&terminal, "same").bg, cursor_band);
        assert_eq!(cell(&terminal, "beta").bg, ratatui::style::Color::Reset);

        key(&mut app, 'v');
        render(&mut terminal, &app);
        let selected = cell(&terminal, "old");
        assert_eq!(selected.fg, changed.fg);
        assert_eq!(selected.bg, super::super::theme::theme_for(light).bg_visual);
    }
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
    let row_color = super::super::theme::theme_for(true).bg_diff_row;
    render(&mut terminal, &app);
    assert!(!row(&terminal, 1).contains("changed_column"));
    assert!(!row(&terminal, 2).contains("before"));
    for pane_start in [0, 30] {
        let gutter = &terminal.backend().buffer()[(pane_start, 2)];
        assert_eq!(gutter.symbol(), "~");
        assert_eq!(gutter.bg, row_color);
    }
    key(&mut app, '2');
    key(&mut app, 'l');
    render(&mut terminal, &app);
    let headings = row(&terminal, 1);
    let headings: Vec<_> = headings.match_indices("changed_column").collect();
    assert_eq!(headings.len(), 2);
    for (x, _) in headings {
        assert_eq!(terminal.backend().buffer()[(x as u16, 1)].bg, row_color);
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
    let search_background = super::super::theme::theme_for(false).bg_search;
    let row = buffer.content.chunks(120)
        .find(|line| line.iter().any(|cell| cell.symbol() == "h"))
        .unwrap();
    for offset in [0, 60] {
        let highlighted: String = row[offset..offset + 60].iter()
            .filter(|cell| cell.bg == search_background)
            .map(|cell| cell.symbol()).collect();
        assert_eq!(highlighted, if offset == 0 { "hithit" } else { "" });
    }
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
fn uncertain_region_does_not_hide_a_confirmed_gap_elsewhere() {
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
    assert_eq!(app.file_diff.as_ref().unwrap().projection.uncertain, 4);
    let screen = split_screen(&app);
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
