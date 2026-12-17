mod common;

use common::{gen_arena_tsv_raw, run_prop};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use vitab::cli::{dynamic_complete, format_cli_command, parse_args};
use vitab::expr::ColRef;
use vitab::ops::{CutItem, CutSpec, FilterRule, PipelineOp, SortKey, TableView, run_pipeline};
use vitab::table::{DataTable, LoadOptions};
use vitab::tui::{App, ex};

/// Simple POSIX shell word splitter for round-tripping `format_cli_command` output.
fn shell_split(cmd: &str) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_token = false;
    let mut chars = cmd.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\'' => {
                in_token = true;
                for c in chars.by_ref() {
                    if c == '\'' {
                        break;
                    }
                    cur.push(c);
                }
            }
            '"' => {
                in_token = true;
                while let Some(c) = chars.next() {
                    if c == '"' {
                        break;
                    }
                    if c == '\\'
                        && let Some(next) = chars.next()
                    {
                        cur.push(next);
                    } else {
                        cur.push(c);
                    }
                }
            }
            c if c.is_ascii_whitespace() => {
                if in_token {
                    out.push(std::mem::take(&mut cur));
                    in_token = false;
                }
            }
            _ => {
                in_token = true;
                cur.push(ch);
            }
        }
    }
    if in_token {
        out.push(cur);
    }
    Ok(out)
}

/// P5.1: `:cli` replay equivalence — `format_cli_command` → shell split → `parse_args` → `run_pipeline` == live view!
#[test]
fn prop_cli_replay_equivalence() {
    run_prop(
        "cli_replay_equivalence",
        0x5001,
        48,
        |rng| {
            let raw = gen_arena_tsv_raw(rng, 2, 5, 16);
            let do_filter = rng.gen_bool(2, 3);
            let do_sort = rng.gen_bool(2, 3);
            let sort_rev = rng.gen_bool(1, 2);
            let do_cut = rng.gen_bool(1, 2);
            (raw, do_filter, do_sort, sort_rev, do_cut)
        },
        |(raw, do_filter, do_sort, sort_rev, do_cut)| {
            let table = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default())
                .map_err(|e| e.to_string())?;
            let mut view = TableView::initial(&table);
            if *do_filter && table.num_cols() >= 2 {
                view.set_filter_rules(
                    &table,
                    vec![FilterRule {
                        expr: "$pos >= 300".into(),
                        enabled: true,
                        is_drilldown: false,
                    }],
                )
                .map_err(|e| e.to_string())?;
            }
            if *do_sort && table.num_cols() >= 2 {
                view.set_sort(
                    &table,
                    Some(vec![SortKey {
                        col: ColRef::Index(2),
                        numeric: true,
                        reverse: *sort_rev,
                    }]),
                )
                .map_err(|e| e.to_string())?;
            }
            if *do_cut && table.num_cols() >= 3 {
                view.apply_col_order(&table, vec![2, 0])
                    .map_err(|e| e.to_string())?;
            }

            let cmd = format_cli_command(Some("input.tsv"), &table, &view);
            let argv = shell_split(&cmd)?;
            let parsed = parse_args(argv).map_err(|e| format!("replay parse_args failed for `{cmd}`: {e}"))?;
            let table2 = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default())
                .map_err(|e| e.to_string())?;
            let (rt, rv, _) = run_pipeline(table2, &parsed.ops)
                .map_err(|e| format!("replay run_pipeline failed for `{cmd}`: {e}"))?;

            if rv.row_indices != view.row_indices || rv.col_order != view.col_order {
                return Err(format!(
                    ":cli replay diverged for `{cmd}`:\n  live:   rows={:?} cols={:?}\n  replay: rows={:?} cols={:?}",
                    view.row_indices, view.col_order, rv.row_indices, rv.col_order
                ));
            }
            let _ = rt;
            Ok(())
        },
    );
}

#[test]
fn unpack_wildcard_replay_keeps_the_source_and_custom_separator_after_filtering() {
    let source = b"id\tmy:attr\tgroup\nA\tID:A,Name:Bob\tkeep\nB\tID:B,Age:20\tkeep\nC\tID:C,Rare:1\tdrop\n";
    let load = || DataTable::from_reader(source.as_slice(), false, LoadOptions::default()).unwrap();
    let mut app = App::new(load(), None, None);
    ex::execute_ex_command(&mut app, "filter $group == keep").unwrap();
    ex::execute_ex_command(&mut app, "unpack -s ,: +${my:attr}:*").unwrap();
    let command = format_cli_command(Some("input.tsv"), &app.table, app.view());
    let replay = parse_args(shell_split(&command).unwrap()).unwrap();
    let (table, view, _) = run_pipeline(load(), &replay.ops).unwrap();
    assert_eq!(view.col_order, app.view().col_order);
    assert_eq!(view.row_indices.as_ref(), &[0, 1]);
    assert_eq!(view.col_order, [0, 1, 3, 4, 5, 2]);
    assert_eq!(table.cell(0, 4), "Bob");
    assert_eq!(table.cell(1, 5), "20");
    assert_eq!(table.cell(1, 4), "");
}

#[test]
fn replay_retains_filter_bindings_before_hiding_a_duplicate_and_unpacking() {
    let source = b"status\tstatus\tmy attr\nkeep\tz\tID=A;score=3\ndrop\ta\tID=B;score=1\nkeep\tb\tID=C;score=5\n";
    let load = || DataTable::from_reader(source.as_slice(), false, LoadOptions::default()).unwrap();
    let ops = [
        PipelineOp::Filter("$1 == keep".into()),
        PipelineOp::Cut(CutSpec::Select(vec![CutItem::Index(2), CutItem::Index(3)])),
        PipelineOp::Unpack { col: Some(ColRef::Index(2)), keys: Some(vec!["ID".into()]), keep: true, sep: None },
        PipelineOp::Sort(vec![SortKey { col: ColRef::Index(1), numeric: false, reverse: false }]),
    ];
    let (table, view, _) = run_pipeline(load(), &ops).unwrap();
    assert_eq!(view.row_indices.as_ref(), &[2, 0]);
    let command = format_cli_command(Some("source.tsv"), &table, &view);
    let replay = parse_args(shell_split(&command).unwrap()).unwrap();
    let (replay_table, replay_view, _) = run_pipeline(load(), &replay.ops).unwrap();
    assert_eq!(replay_view.col_order, view.col_order);
    assert_eq!(replay_view.row_indices, view.row_indices);
    assert_eq!(replay_table.cell(2, 3), "C");
    assert_eq!(replay_table.cell(0, 3), "A");
}

/// P5.2: `dynamic_complete` NEVER panics on arbitrary `cword` / words, and NEVER emits raw control/BiDi chars or unquoted command injection.
#[test]
fn prop_dynamic_complete_panic_free_and_injection_safe() {
    let dir = std::env::temp_dir().join(format!("vitab_prop_comp_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let evil_tsv = dir.join("evil.tsv");
    std::fs::write(
        &evil_tsv,
        "gene\t$(id)\ta;rm\ta|cat\t`whoami`\tcol\x1b[31m\tcol\u{202e}x\n1\t2\t3\t4\t5\t6\t7\n",
    )
    .unwrap();

    run_prop(
        "dynamic_complete_safety",
        0x5002,
        80,
        |rng| {
            let flags = ["--cut", "--sort", "--unpack", "--filter", "--delimiter", "--theme", "--style", "--max-bytes", "--"];
            let f = *rng.choose(&flags);
            let cur_pool = ["", "-", "$", "${", "$\"", "+a:", "a:b:", "'", "\"", "中文", "\u{3000}", "="];
            let cur = *rng.choose(&cur_pool);
            let words = vec![
                "vitab".to_string(),
                evil_tsv.to_string_lossy().into_owned(),
                f.to_string(),
                cur.to_string(),
            ];
            let idx = rng.range_usize(0, words.len() + 2);
            (idx, words)
        },
        |(idx, words)| {
            let cands = dynamic_complete(*idx, words);
            for c in &cands {
                if c.chars().any(vitab::is_unsafe_terminal_char) {
                    return Err(format!("unsafe control/BiDi char in completion candidate: {c:?}"));
                }
                // Check unquoted command-injection patterns
                let single_quoted = c.starts_with('\'') && c.ends_with('\'');
                if !single_quoted && (c.contains("$(") || c.contains('`')) {
                    return Err(format!("unquoted command substitution in completion: {c:?}"));
                }
            }
            Ok(())
        },
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// P5.3: Arbitrary malformed Ex commands and FilterModal autocomplete strings NEVER panic and leave view untouched on error.
#[test]
fn prop_ex_and_filter_autocomplete_total_safety_and_atomicity() {
    // Another generated fragment can close the quote and turn a malformed
    // write into a valid command. Keep any resulting files in this fixture.
    let outputs = tempfile::tempdir().unwrap();
    let write_prefix = format!("w \"{}", outputs.path().join("unterminated").display());
    run_prop(
        "ex_and_filter_ac_safety",
        0x5003,
        80,
        |rng| {
            const FRAGS: &[&str] = &[
                "$\"",
                "$\" ",
                "${",
                "${a\\}b}",
                "$",
                "filter ",
                "cut ",
                "sort ",
                "unpack ",
                "g/",
                "v/",
                "in (",
                "in ",
                "clean ",
                "w \"unterminated",
                "1,2g/x",
                "@file:$",
                "@file:${}",
                "has_kv($\", ",
                "\u{3000}",
                "中文",
                "== ",
                "!",
                ":",
                ",",
            ];
            let k = rng.range_usize(1, 4);
            let mut s = String::new();
            for _ in 0..k {
                s.push_str(rng.choose(FRAGS));
            }
            s
        },
        |input| {
            let table = DataTable::from_reader(
                b"gene\tscore\tattr\nEGFR\t10\tID=1;gene=EGFR\nTP53\t20\tID=2;gene=TP53\n".as_slice(),
                false,
                LoadOptions::default(),
            )
            .unwrap();
            let mut app = App::new(table, None, None);

            // 1. Live Ex palette & Tab completion via real `:` keystrokes must never panic
            let _ = ex::match_commands(input);
            app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
            for ch in input.chars().take(24) {
                app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
            }
            app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

            // 2. Executing arbitrary Ex command: on Err, state must be unchanged (atomicity)
            let rows_before = app.view().row_indices.to_vec();
            let cols_before = app.view().col_order.clone();
            let n_cols_before = app.table.num_cols();
            let command = input.replace("w \"unterminated", &write_prefix);
            if ex::execute_ex_command(&mut app, &command).is_err()
                && (app.view().row_indices.as_ref() != rows_before.as_slice()
                    || app.view().col_order != cols_before
                    || app.table.num_cols() != n_cols_before)
            {
                return Err(format!("failed Ex command `{input}` mutated App state!"));
            }

            // 3. Typing arbitrary input into FilterModal Insert mode must never panic (catches `$" `)
            let mut app2 = App::new(
                DataTable::from_reader(
                    b"gene\tscore\nEGFR\t10\n".as_slice(),
                    false,
                    LoadOptions::default(),
                )
                .unwrap(),
                None,
                None,
            );
            app2.handle_key(KeyEvent::new(KeyCode::Char('F'), KeyModifiers::SHIFT));
            app2.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
            for ch in input.chars().take(24) {
                app2.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
            }
            Ok(())
        },
    );
}

#[test]
fn addcol_with_spaces_and_dedup_replay_faithfully_via_cli() {
    let source = b"id\tgroup\tscore\n1\tA\t10\n2\tA\t20\n3\tB\t30\n";
    let load = || DataTable::from_reader(source.as_slice(), false, LoadOptions::default()).unwrap();
    let mut app = App::new(load(), None, None);
    ex::execute_ex_command(&mut app, "addcol total score = $score * 2").unwrap();
    ex::execute_ex_command(&mut app, "dedup group").unwrap();
    let command = format_cli_command(Some("input.tsv"), &app.table, app.view());
    let replay = parse_args(shell_split(&command).unwrap()).unwrap();
    let (rt, rv, _) = run_pipeline(load(), &replay.ops).unwrap();
    assert_eq!(rv.row_indices, app.view().row_indices);
    assert_eq!(rv.col_order, app.view().col_order);
    assert_eq!(rt.cell(0, 3), "20");
    assert_eq!(rt.cell(2, 3), "60");
}
