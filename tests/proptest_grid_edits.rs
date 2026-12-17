//! Compare the real key/paste handlers against a small independent grid model.
mod common;

use common::run_prop;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use vitab::{
    table::{DataTable, LoadOptions, detect_delimiter, detect_file_delimiter},
    tui::{App, Mode, ex::execute_ex_command},
};

#[derive(Debug)]
enum Change {
    Paste(Vec<Vec<String>>, &'static str),
    Type {
        value: String,
        insert: bool,
        escape: bool,
    },
}

fn check(table: &DataTable, rows: &[Vec<String>], width: usize) -> Result<(), String> {
    if table.meta_lines() != ["## local fixture"]
        || table.num_cols() != width
        || table.num_rows() != rows.len()
    {
        return Err(format!(
            "expected {}x{width} with metadata, got {}x{} {:?}",
            rows.len(),
            table.num_rows(),
            table.num_cols(),
            table.meta_lines()
        ));
    }
    for col in 0..width {
        let name = format!("col_{}", col + 1);
        if table.col_name(col) != Some(&name) {
            return Err(format!(
                "expected column {name}, got {:?}",
                table.col_name(col)
            ));
        }
    }
    for (r, row) in rows.iter().enumerate() {
        for (c, expected) in row.iter().enumerate() {
            let actual = table.cell(r, c);
            if actual != *expected {
                return Err(format!("({r}, {c}) expected {expected:?}, got {actual:?}"));
            }
        }
    }
    Ok(())
}

fn key(app: &mut App, code: KeyCode, mods: KeyModifiers) {
    app.handle_key(KeyEvent::new(code, mods));
}

#[test]
fn prop_grid_edits_undo_redo_and_export_preserve_every_field() {
    const VALUES: &[&str] = &[
        "",
        " ",
        "001",
        "a,b",
        "x\ty",
        "e\u{301}",
        "λ中",
        "## text",
        "two\nlines",
        "cr\rreturn",
        "a\r\nb",
        "\"quoted\"",
        "a\"b",
        "😀",
        "9007199254740993",
    ];
    let dir = tempfile::tempdir().unwrap();
    run_prop(
        "grid_edit_roundtrip",
        0x7002,
        32,
        |rng| {
            let steps = (0..rng.range_usize(5, 22))
                .map(|_| {
                    let change = if rng.gen_bool(1, 2) {
                        let block: Vec<Vec<String>> = (0..rng.range_usize(1, 4))
                            .map(|_| {
                                (0..rng.range_usize(1, 5))
                                    .map(|_| rng.choose(VALUES).to_string())
                                    .collect()
                            })
                            .collect();
                        Change::Paste(block, rng.choose(&["\n", "\r", "\r\n"]))
                    } else {
                        Change::Type {
                            value: rng.choose(VALUES).to_string(),
                            insert: rng.gen_bool(1, 3),
                            escape: rng.gen_bool(1, 4),
                        }
                    };
                    (rng.next_u8(), rng.next_u8(), change)
                })
                .collect::<Vec<_>>();
            (
                rng.gen_bool(1, 2),
                rng.choose(&["tsv", "csv", "tsv.gz", "csv.gz"]),
                steps,
            )
        },
        |(header_only, ext, steps)| {
            let mut source = "## local fixture\n\ncol_1\tcol_2\n".to_owned();
            let mut rows: Vec<Vec<String>> = Vec::new();
            if !header_only {
                source.push_str("1\tA\n2\tB\n");
                rows = vec![vec!["1".into(), "A".into()], vec!["2".into(), "B".into()]];
            }
            let data = DataTable::from_reader(source.as_bytes(), false, LoadOptions::default())
                .map_err(|e| e.to_string())?;
            let mut app = App::new(data, None, None);
            let mut width = 2;
            let mut history = vec![(rows.clone(), width)];
            for (i, (r, c, change)) in steps.iter().enumerate() {
                let (r, c) = (*r as usize % rows.len().max(1), *c as usize % width);
                app.cursor = (r, c);
                match change {
                    Change::Paste(block, newline) => {
                        let mut text = String::new();
                        for fields in block {
                            for (j, field) in fields.iter().enumerate() {
                                if j > 0 {
                                    text.push('\t');
                                }
                                text.push('"');
                                text.push_str(&field.replace('"', "\"\""));
                                text.push('"');
                            }
                            text.push_str(newline);
                        }
                        app.paste_input(&text);
                        width = width.max(c + block.iter().map(Vec::len).max().unwrap());
                        rows.resize_with(rows.len().max(r + block.len()), Vec::new);
                        for row in &mut rows {
                            row.resize(width, String::new());
                        }
                        for (j, fields) in block.iter().enumerate() {
                            rows[r + j][c..c + fields.len()].clone_from_slice(fields);
                        }
                    }
                    Change::Type {
                        value,
                        insert,
                        escape,
                    } => {
                        let insert = *insert || rows.is_empty();
                        key(
                            &mut app,
                            KeyCode::Char(if insert { 'o' } else { 'i' }),
                            KeyModifiers::NONE,
                        );
                        if !matches!(app.mode, Mode::CellEdit(_)) {
                            return Err(format!(
                                "edit failed to start at step {i}: {:?}",
                                app.status_msg
                            ));
                        }
                        key(&mut app, KeyCode::Char('u'), KeyModifiers::CONTROL);
                        app.paste_input(value);
                        let finish = if *escape { KeyCode::Esc } else { KeyCode::Enter };
                        key(&mut app, finish, KeyModifiers::NONE);
                        if !(*escape && insert && value.is_empty()) {
                            let dest = if insert { (r + 1).min(rows.len()) } else { r };
                            if insert {
                                rows.insert(dest, vec![String::new(); width]);
                            }
                            rows[dest][c].clone_from(value);
                        }
                    }
                }
                check(&app.table, &rows, width).map_err(|e| format!("step {i}: {e}"))?;
                if history.last().unwrap().0 != rows {
                    history.push((rows.clone(), width));
                }
            }
            for (rows, width) in history.iter().rev().skip(1) {
                key(&mut app, KeyCode::Char('u'), KeyModifiers::NONE);
                check(&app.table, rows, *width).map_err(|e| format!("undo: {e}"))?;
            }
            if app.history.can_undo() {
                return Err("unexpected extra undo steps".into());
            }
            for (rows, width) in history.iter().skip(1) {
                key(&mut app, KeyCode::Char('r'), KeyModifiers::CONTROL);
                check(&app.table, rows, *width).map_err(|e| format!("redo: {e}"))?;
            }
            let path = dir.path().join(format!("edited.{ext}"));
            execute_ex_command(&mut app, &format!("w! {}", path.display()))?;
            execute_ex_command(&mut app, "q")?;
            let mut opts = LoadOptions {
                delimiter: detect_delimiter(&path),
                ..LoadOptions::default()
            };
            let explicit = DataTable::from_path_with_explicit_delimiter(&path, opts, true)
                .map_err(|e| e.to_string())?;
            check(&explicit, &rows, width).map_err(|e| format!("explicit: {e}"))?;
            opts.delimiter = detect_file_delimiter(&path, opts);
            let saved = DataTable::from_path(&path, opts).map_err(|e| e.to_string())?;
            check(&saved, &rows, width).map_err(|e| format!("reopen: {e}"))
        },
    );
}
