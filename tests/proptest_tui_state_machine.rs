mod common;

use common::{Rng, gen_arena_tsv_table, gen_term_size, prop_cases, base_seed, shrink_seq};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use vitab::tui::{App, Mode, TableFocus, ex, render};

#[derive(Debug, Clone)]
enum TuiStep {
    Resize(u16, u16),
    Key(KeyCode, KeyModifiers),
    OpenCutNoEditConfirm,
    ApplyEx(String),
    Paste(&'static str),
}

fn gen_steps(rng: &mut Rng, len: usize) -> Vec<TuiStep> {
    let mut steps = Vec::with_capacity(len);
    for _ in 0..len {
        match rng.next_usize(18) {
            0 => {
                let (w, h) = gen_term_size(rng);
                steps.push(TuiStep::Resize(w, h));
            }
            1..=4 => {
                let ch = *rng.choose(&['j', 'k', 'h', 'l', 'g', 'G', '0', '$', 'w', 'b', ' ']);
                steps.push(TuiStep::Key(KeyCode::Char(ch), KeyModifiers::NONE));
            }
            5 => {
                let key = *rng.choose(&[
                    (KeyCode::Enter, KeyModifiers::NONE),
                    (KeyCode::Esc, KeyModifiers::NONE),
                    (KeyCode::Char('K'), KeyModifiers::SHIFT),
                    (KeyCode::Char('F'), KeyModifiers::SHIFT),
                    (KeyCode::Char('q'), KeyModifiers::NONE),
                    (KeyCode::F(1), KeyModifiers::NONE),
                ]);
                steps.push(TuiStep::Key(key.0, key.1));
            }
            6 => {
                let ch = *rng.choose(&['u', 'd', 'f', 'r']);
                steps.push(TuiStep::Key(
                    KeyCode::Char(ch),
                    if ch == 'u' {
                        KeyModifiers::NONE
                    } else {
                        KeyModifiers::CONTROL
                    },
                ));
            }
            7 => steps.push(TuiStep::OpenCutNoEditConfirm),
            8..=10 => {
                let cmd = *rng.choose(&[
                    "filter $pos >= 200",
                    "sort pos:nr",
                    "cut 1,1,2",
                    "clean",
                    "transpose",
                    "unpack +attributes:gene",
                    "filter $\" ",
                    "sort nonexistent_col",
                    "cut -999",
                    "group chrom",
                    "stat score",
                    "header",
                ]);
                steps.push(TuiStep::ApplyEx(cmd.to_string()));
            }
            14 => steps.push(TuiStep::Paste(rng.choose(&[
                "中", "one\tmore\nnext\tline", "\"multi\nline\"\t42", "a\t\"broken", "##x\t 文",
            ]))),
            15..=17 => {
                let code = *rng.choose(&[
                    KeyCode::Char('i'), KeyCode::Char('o'), KeyCode::Char('x'), KeyCode::Char('界'),
                    KeyCode::Home, KeyCode::Tab, KeyCode::BackTab, KeyCode::Enter,
                    KeyCode::Backspace, KeyCode::Left, KeyCode::Right, KeyCode::Delete,
                ]);
                steps.push(TuiStep::Key(code, KeyModifiers::NONE));
            }
            _ => {
                // Modal navigation / search keys
                let ch = *rng.choose(&['/', 'a', 'e', 'J', 'K', 'n', 'N', 's', 'S']);
                steps.push(TuiStep::Key(KeyCode::Char(ch), KeyModifiers::NONE));
            }
        }
    }
    steps
}

fn check_tui_invariants(
    app: &mut App,
    term_w: u16,
    term_h: u16,
    step_desc: &str,
) -> Result<(), String> {
    // 1. Viewport sync fixed-point idempotence: f(f(s)) == f(s)
    app.sync_viewport_for_size(term_w, term_h);
    let vp1 = app.viewport_rows;
    let banner1 = app.has_visible_meta_banner();
    app.sync_viewport_for_size(term_w, term_h);
    let vp2 = app.viewport_rows;
    let banner2 = app.has_visible_meta_banner();
    if vp1 != vp2 || banner1 != banner2 {
        return Err(format!(
            "viewport sync not idempotent after {step_desc} at {term_w}x{term_h}: ({vp1},{banner1}) vs ({vp2},{banner2})"
        ));
    }

    // 2. Render to real TestBackend — must NEVER panic at any size 1x1..160x50
    let backend = TestBackend::new(term_w, term_h);
    let mut terminal = Terminal::new(backend).map_err(|e| e.to_string())?;
    terminal
        .draw(|f| render::draw(f, app))
        .map_err(|e| format!("render failed at {term_w}x{term_h}: {e}"))?;

    // 3. Index integrity
    let view = app.view();
    for &r in view.row_indices.iter() {
        if (r as usize) >= app.table.num_rows() {
            return Err(format!(
                "row_indices out of bounds after {step_desc}: {r} >= {}",
                app.table.num_rows()
            ));
        }
    }
    for &c in &view.col_order {
        if c >= app.table.num_cols() {
            return Err(format!(
                "col_order out of bounds after {step_desc}: {c} >= {}",
                app.table.num_cols()
            ));
        }
    }
    if app.table.num_cols() > 0 && view.col_order.is_empty() {
        return Err(format!("col_order became empty after {step_desc}"));
    }

    // 4. Focus / cursor coherence in Normal mode
    let (vis_rows, vis_cols) = app.visible_dims();
    if matches!(app.mode, Mode::Normal) {
        if vis_rows > 0 && app.cursor.0 >= vis_rows {
            return Err(format!(
                "cursor.0={} out of vis_rows={vis_rows} after {step_desc}",
                app.cursor.0
            ));
        }
        if vis_cols > 0 && app.cursor.1 >= vis_cols {
            return Err(format!(
                "cursor.1={} out of vis_cols={vis_cols} after {step_desc}",
                app.cursor.1
            ));
        }
        match app.table_focus {
            TableFocus::Header if app.cursor.0 != 0 => {
                return Err(format!(
                    "Header focus with cursor.0={} != 0 after {step_desc}",
                    app.cursor.0
                ));
            }
            TableFocus::MetaBanner if app.cursor.0 != 0 || !app.has_visible_meta_banner() => {
                return Err(format!(
                    "MetaBanner focus invalid (cursor.0={}, banner={}) after {step_desc}",
                    app.cursor.0,
                    app.has_visible_meta_banner()
                ));
            }
            _ => {}
        }
    }
    Ok(())
}

fn run_sequence(seed: u64, steps: &[TuiStep]) -> Result<(), String> {
    let mut rng = Rng::from_seed(seed);
    let table = gen_arena_tsv_table(&mut rng, 1, 5, 14);
    let mut app = App::new(table, None, None);
    let mut term_w = 80u16;
    let mut term_h = 24u16;

    check_tui_invariants(&mut app, term_w, term_h, "init")?;

    for (idx, step) in steps.iter().enumerate() {
        let desc = format!("step#{idx}:{step:?}");
        match step {
            TuiStep::Resize(w, h) => {
                term_w = *w;
                term_h = *h;
            }
            TuiStep::Key(code, mods) => {
                app.handle_key(KeyEvent::new(*code, *mods));
            }
            TuiStep::Paste(text) => app.paste_input(text),
            TuiStep::OpenCutNoEditConfirm => {
                if matches!(app.mode, Mode::Normal) {
                    let before = app.view().col_order.clone();
                    app.handle_key(KeyEvent::new(KeyCode::Char('C'), KeyModifiers::SHIFT));
                    app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                    if app.view().col_order != before {
                        return Err(format!(
                            "CutModal no-edit confirm altered col_order: {before:?} -> {:?}",
                            app.view().col_order
                        ));
                    }
                }
            }
            TuiStep::ApplyEx(cmd) => {
                if matches!(app.mode, Mode::Normal) {
                    let rows_before = app.view().row_indices.to_vec();
                    let cols_before = app.view().col_order.clone();
                    let extra_before = app.table.extra_col_count();
                    if ex::execute_ex_command(&mut app, cmd).is_err()
                        && (app.view().row_indices.as_ref() != rows_before.as_slice()
                            || app.view().col_order != cols_before
                            || app.table.extra_col_count() != extra_before)
                    {
                        return Err(format!("failed Ex `{cmd}` mutated App state"));
                    }
                }
            }
        }
        check_tui_invariants(&mut app, term_w, term_h, &desc)?;
    }
    Ok(())
}

/// P7.1–P7.4 + Stateful TUI State Machine with automatic counterexample shrinking!
#[test]
fn prop_tui_state_machine_invariants_and_render_safety() {
    let cases = prop_cases(32);
    let seed0 = base_seed(0x7001);
    for case_idx in 0..cases {
        let case_seed = seed0.wrapping_add((case_idx as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut rng = Rng::from_seed(case_seed);
        let seq_len = rng.range_usize(15, 40);
        let steps = gen_steps(&mut rng, seq_len);
        if let Err(err) = run_sequence(case_seed, &steps) {
            let shrunk = shrink_seq(steps, |cand| run_sequence(case_seed, cand).is_err());
            let shrunk_err = run_sequence(case_seed, &shrunk).unwrap_err();
            panic!(
                "TUI state machine failed on case {case_idx}/{cases} (seed={case_seed:#x}):\n  original_err: {err}\n  shrunk ({} steps): {shrunk:?}\n  shrunk_err: {shrunk_err}",
                shrunk.len()
            );
        }
    }
}
