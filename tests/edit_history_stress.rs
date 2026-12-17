//! Check retained snapshots against full row copies, including filtered-out cells.
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use vitab::{
    table::{DataTable, LoadOptions},
    tui::{App, Mode},
};

type Rows = Vec<[String; 3]>;

fn type_keys(app: &mut App, text: &str) {
    for c in text.chars() {
        let key = match c {
            '\t' => KeyCode::Tab,
            '\n' => KeyCode::Enter,
            _ => KeyCode::Char(c),
        };
        app.handle_key(KeyEvent::new(key, KeyModifiers::NONE));
    }
}

fn visible(rows: &Rows) -> Vec<u32> {
    let mut ids: Vec<_> = (0..rows.len() as u32)
        .filter(|&r| rows[r as usize][0] == "keep")
        .collect();
    ids.sort_by_key(|&r| rows[r as usize][1].parse::<usize>().unwrap());
    ids
}

fn check(app: &App, rows: &Rows, step: usize) {
    assert!(
        matches!(app.mode, Mode::Normal),
        "step {step}: {:?}",
        app.status_msg
    );
    assert_eq!(
        app.table.num_rows(),
        rows.len(),
        "step {step}: {:?}",
        app.status_msg
    );
    assert_eq!(app.table.num_cols(), 3);
    assert_eq!(app.view().col_order, [0, 1, 2]);
    assert_eq!(
        app.view().row_indices.as_ref(),
        visible(rows),
        "step {step}"
    );
    for (r, row) in rows.iter().enumerate() {
        for (c, value) in row.iter().enumerate() {
            assert_eq!(app.table.cell(r, c), *value, "step {step}, cell ({r}, {c})");
        }
    }
}

fn edit(app: &mut App, rows: &mut Rows, step: usize) {
    let ids = visible(rows);
    let index = step % ids.len();
    let row = ids[index] as usize;
    let rank = (100 + step).to_string();
    match step % 10 {
        0 => {
            app.cursor = (index, 0);
            type_keys(app, &format!("okeep\t{rank}\n"));
            rows.insert(row + 1, ["keep".into(), rank, String::new()]);
        }
        5 => {
            app.cursor = (index, 0);
            type_keys(app, "cwskip\n");
            rows[row][0] = "skip".into();
        }
        2 | 7 => {
            app.cursor = (index, 1);
            let label = format!("λ-{step}");
            app.paste_input(&format!("{rank}\t{label}"));
            rows[row][1] = rank;
            rows[row][2] = label;
        }
        _ => {
            app.cursor = (index, 1);
            type_keys(app, &format!("cw{rank}\n"));
            rows[row][1] = rank;
        }
    }
    check(app, rows, step);
    assert!(
        !app.history.can_redo(),
        "step {step} retained a stale branch"
    );
}

#[test]
fn filtered_sorted_edits_branch_and_evict_old_snapshots() {
    let source = "group\trank\tlabel\nkeep\t30\ta\nskip\t1\tb\nkeep\t20\tc\nkeep\t10\td\n";
    let table = DataTable::from_reader(source.as_bytes(), false, LoadOptions::default()).unwrap();
    let mut app = App::new(table, None, None);
    let rows: Rows = source
        .lines()
        .skip(1)
        .map(|line| {
            let mut fields = line.split('\t');
            std::array::from_fn(|_| fields.next().unwrap().to_owned())
        })
        .collect();
    type_keys(&mut app, "=ls");
    check(&app, &rows, 0);

    // Keep the complete timeline in the oracle. Only the latest 200 snapshots
    // should remain reachable, including the current one.
    let mut timeline = vec![rows];
    let mut step = 0;
    for (batch, discard) in [(220, 17), (35, 25), (35, 25), (35, 0)] {
        for _ in 0..batch {
            step += 1;
            let mut next = timeline.last().unwrap().clone();
            edit(&mut app, &mut next, step);
            timeline.push(next);
        }
        let tip = timeline.len() - 1;
        let oldest = tip - 199;
        for pos in (oldest..tip).rev().chain([oldest]) {
            type_keys(&mut app, "u");
            check(&app, &timeline[pos], pos);
            assert_eq!(app.history.can_undo(), pos != oldest);
            assert!(app.history.can_redo());
        }
        let end = tip - discard;
        for (pos, snapshot) in timeline.iter().enumerate().take(end + 1).skip(oldest + 1) {
            app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
            check(&app, snapshot, pos);
            assert_eq!(app.history.can_redo(), pos != tip);
        }
        timeline.truncate(end + 1);
    }
}
