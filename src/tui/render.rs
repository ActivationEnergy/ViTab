//! Top-level TUI frame coordinator dispatching to [`crate::tui::grid`], [`crate::tui::chrome`],
//! and floating modal view modules.

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::widgets::Paragraph;

pub(crate) use crate::tui::chrome::{chrome_rows_for_height, has_query_bar};
pub(crate) use crate::tui::grid::BarStatsCache;
pub(crate) use crate::tui::stats_help_view::{filtered_help_wrapped_line_count, help_search_ghost};
#[cfg(test)]
use std::collections::HashMap;
#[cfg(test)]
use crate::ops::TableView;
#[cfg(test)]
use crate::tui::filter_cut_view::horizontal_cursor_window;
#[cfg(test)]
use crate::tui::grid::{GridMeasureCtx, select_visible_cols};
#[cfg(test)]
use crate::tui::theme::{BG_VISUAL, LIGHT_RAINBOW_PALETTE, theme_for};
use crate::tui::theme::{ThemeMode, theme_for_mode};
#[cfg(test)]
use crate::tui::widgets::sanitize_single_line;
#[cfg(test)]
use crate::tui::{TableFocus, ex};
use crate::tui::{App, Mode};
#[cfg(test)]
use ratatui::style::{Color, Modifier};
#[cfg(test)]
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// Renders the entire ViTab TUI frame for `app`.
pub fn draw(frame: &mut Frame, app: &App) {
    let area = frame.area();
    if let Some(diff) = &app.file_diff {
        super::file_diff_view::draw(frame, area, app, diff);
    } else {
        draw_pane(frame, area, app, None, true);
    }
}

pub(super) fn draw_pane(frame: &mut Frame, area: Rect, app: &App, decoration: Option<&super::file_diff_view::DiffDecoration<'_>>, active: bool) {
    app.last_term_h.set(area.height);
    app.last_term_w.set(area.width);
    app.rendered_search_ghost.borrow_mut().take();
    app.rendered_bar_columns.borrow_mut().clear();
    if area.width < 4 || area.height < 4 {
        app.modal_list_rows.set(0);
        let msg = Paragraph::new("Terminal too small");
        frame.render_widget(msg, area);
        return;
    }

    let mode = if app.mono_theme {
        ThemeMode::Mono
    } else if app.light_theme {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    };
    let theme = theme_for_mode(mode);
    if let Mode::Files(browser) = &app.mode {
        super::browser::draw(frame, area, app, browser, theme);
        return;
    }
    let show_query_bar = has_query_bar(app) && area.height >= 5;

    let (table_area, query_area, status_area, prompt_area) = if show_query_bar {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(area);
        (chunks[0], Some(chunks[1]), chunks[2], chunks[3])
    } else {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(1),
                Constraint::Length(1),
                Constraint::Length(1),
            ])
            .split(area);
        (chunks[0], None, chunks[1], chunks[2])
    };

    let show_meta = app.has_visible_meta_banner_for_height(area.height);
    let reserve_meta = decoration
        .and_then(|decoration| decoration.window)
        .is_some_and(|window| window.reserve_meta);
    let grid_area = if (show_meta || reserve_meta) && table_area.height >= 3 {
        let split = Layout::vertical([Constraint::Length(1), Constraint::Min(1)]).split(table_area);
        if show_meta {
            crate::tui::grid::draw_meta_banner(frame, split[0], app, theme);
        }
        split[1]
    } else {
        table_area
    };

    let cursor_col_w = crate::tui::grid::draw_table(frame, grid_area, app, theme, decoration, active);
    if let Some(qa) = query_area {
        crate::tui::chrome::draw_query_bar(frame, qa, app, theme);
    }
    crate::tui::chrome::draw_status_line(frame, status_area, app, theme);
    let search_input_in_popup = if let Mode::Search(state) = &app.mode {
        super::search_prompt::draw_popup(frame, table_area, app, state, theme)
    } else {
        false
    };
    let diagnostic = match &app.mode {
        Mode::Command(cmd) => super::ex::diagnostic::inspect(app, cmd),
        _ => None,
    };
    let on_collapsed_fold = decoration.is_some_and(|d| d.cursor_on_collapsed_fold(app));
    let diff_enter_opens_fields = decoration.is_some_and(|d| d.enter_opens_diff_fields(app));
    let visible_ghost = if search_input_in_popup {
        None
    } else {
        crate::tui::chrome::draw_prompt_line(
            frame,
            prompt_area,
            app,
            theme,
            diagnostic.as_ref(),
            crate::tui::chrome::PromptContext {
                pane_top: area.y,
                cursor_col_w,
                on_collapsed_fold,
                diff_enter_opens_fields,
            },
        )
    };

    let mut modal_rows = 0;
    match &app.mode {
        Mode::Normal | Mode::VisualBlock { .. } | Mode::VisualLine { .. } | Mode::VisualCol { .. } | Mode::Search(_) => {}
        Mode::Substitute(_) => {}
        Mode::ConfirmBed(pending) => pending.draw(frame, area, theme),
        Mode::CellEdit(_) | Mode::HeaderEdit(_) => {}
        Mode::Command(cmd) => crate::tui::chrome::draw_command_palette(frame, table_area, app, cmd, theme, diagnostic.as_ref(), visible_ghost),
        Mode::RowDetail(detail) => crate::tui::inspect_view::draw_row_detail_modal(frame, area, app, detail, theme, &mut modal_rows),
        Mode::RowCompare(cmp) => crate::tui::inspect_view::draw_row_compare_modal(frame, area, app, cmp, theme, &mut modal_rows),
        Mode::MetaDetail(meta) => crate::tui::inspect_view::draw_meta_detail_modal(frame, area, meta, theme, &mut modal_rows),
        Mode::FilterModal(fm) => crate::tui::filter_cut_view::draw_filter_modal(frame, area, fm, theme),
        Mode::RestoreColumns(picker) => super::column_actions::draw_restore_columns(frame, area, app, picker, theme),
        Mode::CutModal(cut) => crate::tui::filter_cut_view::draw_cut_modal(frame, area, app, cut, theme, &mut modal_rows),
        Mode::SummaryModal(sum) => crate::tui::stats_help_view::draw_summary_modal(frame, area, sum, theme, &mut modal_rows),
        Mode::GroupModal(grp) => crate::tui::stats_help_view::draw_group_modal(frame, area, grp, theme, &mut modal_rows),
        Mode::Analysis(panel) => panel.draw(frame, table_area, app, theme),
        Mode::ColJump(cj) => crate::tui::stats_help_view::draw_col_jump_modal(frame, area, cj, theme),
        Mode::Files(_) => unreachable!(),
        Mode::SheetPicker(sp) => crate::tui::stats_help_view::draw_sheet_picker_modal(frame, area, sp, theme),
        Mode::Help(help) => crate::tui::stats_help_view::draw_help_modal(frame, area, help, app.pending_key() == Some('g'), theme, &mut modal_rows),
    }
    if let Some(review) = &app.review {
        review.draw(frame, area, app, theme);
    }
    // Publish the real rendered list height of the active modal so key handlers scroll with the
    // exact same viewport as the renderer.
    app.modal_list_rows.set(modal_rows);
    if theme.mono {
        for y in area.top()..area.bottom() {
            for x in area.left()..area.right() {
                frame.buffer_mut()[(x, y)]
                    .set_fg(ratatui::style::Color::Reset)
                    .set_bg(ratatui::style::Color::Reset);
            }
        }
    }
}

// ---------------------------------------------------------------------------
// TestBackend Render Smoke Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{DataTable, LoadOptions};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn make_table(tsv: &[u8]) -> DataTable {
        DataTable::from_reader(
            tsv,
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap()
    }

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn render_to_string(app: &App, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, app)).unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                out.push_str(buf[(x, y)].symbol());
            }
            out.push('\n');
        }
        out
    }

    #[test]
    fn grid_search_reveals_clipped_metadata_and_highlights_the_header() {
        let text = format!("## source\n## {}needle\nid\tneedle\nA\tvalue\n", "样例".repeat(80));
        let mut app = App::new(make_table(text.as_bytes()), None, None);
        for ch in "/needle".chars() { app.handle_key(key(ch)); }
        let screen = render_to_string(&app, 85, 19);
        let first = screen.lines().next().unwrap();
        assert!(first.contains("Meta 2/2") && first.contains("needle"), "{screen}");
        assert!(screen.contains("[1/2]") && screen.contains("Header + Meta"), "{screen}");
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let small = render_to_string(&app, 36, 8);
        assert!(small.lines().next().unwrap().contains("needle"), "{small}");
        app.handle_key(key('n'));
        assert_eq!(app.table_focus, crate::tui::TableFocus::Header);
        let mut term = Terminal::new(TestBackend::new(90, 16)).unwrap();
        term.draw(|f| draw(f, &app)).unwrap();
        let buf = term.backend().buffer();
        assert!((0..90).any(|x| {
            let c = &buf[(x, 1)];
            c.symbol() == "n" && c.bg == theme_for(false).bg_search
        }));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(!app.last_search.as_ref().unwrap().highlight_active);
    }

    #[test]
    fn status_line_shows_header_focus_instead_of_a_data_row() {
        let mut app = App::new(make_table(b"id\n1\n"), None, None);
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        let header = render_to_string(&app, 80, 12);
        assert!(header.contains("COL HEADER") && !header.contains("Row 1/1"), "{header}");
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let body = render_to_string(&app, 80, 12);
        assert!(body.contains("NORMAL") && body.contains("Row 1/1"), "{body}");
    }

    #[test]
    fn path_drawer_shows_completion_and_selection_even_in_small_panes() {
        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(make_table(b"id\n1\n"), None, None);
        let input = format!("w {}/report.tx", dir.path().display());
        app.mode = Mode::Command(crate::tui::CommandState {
            cursor: input.len(),
            input,
            ..Default::default()
        });
        for (width, height) in [(120, 30), (80, 24), (40, 8), (40, 7)] {
            let screen = render_to_string(&app, width, height);
            assert!(
                screen.contains("report.txt") && screen.contains("Tab"),
                "{screen}"
            );
        }
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        render_to_string(&app, 20, 5);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(&app.mode, Mode::Command(c) if c.input.ends_with("/report.tx")));
        assert!(!dir.path().join("report.tx").exists());
        render_to_string(&app, 40, 8);
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        for height in [7, 8] {
            let screen = render_to_string(&app, 40, height);
            assert!(
                screen.contains("Enter") && screen.to_lowercase().contains("insert"),
                "{screen}"
            );
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(&app.mode, Mode::Command(c) if c.input.ends_with("/report.txt")));
        assert!(!dir.path().join("report.txt").exists());
    }

    #[test]
    fn vim_recovery_path_survives_wrapping_inside_a_narrow_pane() {
        let mut app = App::new(make_table(b"a\tb\n1\t2\n"), None, None);
        let path = "/tmp/a-long-directory/inside/another-long-directory/vitab-vim-demo/comparison.tsv";
        app.status_msg = Some(format!("Cannot import Vim buffer · draft kept at\n{path}\nInvalid quoted field"));
        for (width, height) in [(40, 8), (80, 24), (120, 30)] {
            let screen = render_to_string(&app, width, height);
            let unwrapped = screen.lines().map(str::trim_end).collect::<String>();
            assert!(unwrapped.contains(path), "{screen}");
            assert!(screen.contains("Invalid quoted field"), "{screen}");
        }
    }

    #[test]
    fn renders_normal_pinned_wrapped_transposed_and_empty_tables() {
        let t = make_table(
            b"gene\tchrom\tpos\tmaf\tlong_comment\n\
              MTOR\t1\t10000\t0.677\tvery_long_annotation_value_that_gets_inspected\n\
              TP53\t17\t20000\t0.342\tNA\n",
        );
        let mut app = App::new(t, Some("variants.tsv".into()), None);
        app.apply_filter_expr("$maf > 0.1".into()).unwrap();

        // Normal render
        let normal_screen = render_to_string(&app, 100, 24);
        assert!(normal_screen.contains("NORMAL"));
        assert!(normal_screen.contains("variants.tsv"));
        assert!(normal_screen.contains("Filter [1]: [1] $maf > 0.1"));
        assert!(normal_screen.contains("Row 1/2  Col 1/5"));

        // Pinned + scrolled horizontally to rightmost column
        ex::execute_ex_command(&mut app, "pin 1").unwrap();
        app.handle_key(key('$'));
        let pinned_screen = render_to_string(&app, 80, 20);
        assert!(pinned_screen.contains("gene"));
        assert!(pinned_screen.contains("MTOR"));
        assert!(pinned_screen.contains("very_long_annotation"));

        // Wrap mode
        ex::execute_ex_command(&mut app, "set wrap").unwrap();
        let wrapped_screen = render_to_string(&app, 60, 20);
        assert!(wrapped_screen.contains("WRAP"));

        // Virtual transpose
        ex::execute_ex_command(&mut app, "transpose").unwrap();
        let trans_screen = render_to_string(&app, 90, 20);
        assert!(trans_screen.contains("column"));
        assert!(trans_screen.contains("row_1"));
        assert!(trans_screen.contains("long_comment"));

        // Empty (0-row) table
        let empty = make_table(b"a\tb\n");
        let mut eapp = App::new(empty, None, None);
        let empty_screen = render_to_string(&eapp, 80, 16);
        assert!(empty_screen.contains("0 matching rows"));
        assert!(empty_screen.contains("Row 0/0  Col 1/2"));
        eapp.handle_key(key('V'));
        let rejected = render_to_string(&eapp, 80, 16);
        assert!(rejected.contains("No rows to select"), "{rejected}");
        eapp.handle_key(key('k'));
        eapp.handle_key(key('V'));
        let selection = render_to_string(&eapp, 80, 16);
        assert!(selection.contains("[V-LINE +HDR]"), "{selection}");

        // Tiny terminal must not panic
        let _ = render_to_string(&app, 10, 4);
        let _ = render_to_string(&app, 3, 2);
    }

    #[test]
    fn renders_search_command_detail_and_all_three_modals() {
        let t = make_table(
            b"gene\tmaf\tcomment\n\
              MTOR\t0.8\texample_comment_one\n\
              TP73\t0.2\texample_comment_two\n\
              BRAF\t0.5\tNA\n",
        );
        let mut app = App::new(t, Some("sample.tsv".into()), None);

        // Search popup
        app.handle_key(key('/'));
        app.handle_key(key('m'));
        app.handle_key(key('t'));
        let search_screen = render_to_string(&app, 100, 28);
        assert!(search_screen.contains("Search (/)"));
        assert!(search_screen.contains("Matches: [1/1]"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // Command palette
        app.handle_key(key(':'));
        app.handle_key(key('t'));
        app.handle_key(key('r'));
        let cmd_screen = render_to_string(&app, 100, 28);
        assert!(cmd_screen.contains("Ex Command Palette"));
        assert!(cmd_screen.contains("transpose"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // RowDetail modal
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let detail_screen = render_to_string(&app, 100, 28);
        assert!(detail_screen.contains("Row Detail"));
        assert!(detail_screen.contains("example_comment_one"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // FilterModal + Insert + $ autocomplete (opens in Insert mode when empty)
        app.handle_key(key('F'));
        app.handle_key(key('$'));
        let filter_screen = render_to_string(&app, 100, 28);
        assert!(filter_screen.contains("Filter Rules [INSERT]"));
        assert!(filter_screen.contains("Columns ($ autocomplete)"));
        assert!(filter_screen.contains("$1 gene"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // close autocomplete
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // Insert -> Normal
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // close FilterModal

        // CutModal (Two-zone: Top [INPUT] default, Esc -> Bottom [LIST], S -> Spec [INSERT])
        app.handle_key(key('C'));
        let chip_screen = render_to_string(&app, 100, 28);
        assert!(chip_screen.contains("Cut & Reorder Columns [INPUT]"));
        assert!(chip_screen.contains("Selected:"));
        assert!(chip_screen.contains("Tab:toggle"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // drop to Bottom [LIST]
        let cut_screen = render_to_string(&app, 100, 28);
        assert!(cut_screen.contains("Cut & Reorder Columns"));
        assert!(cut_screen.contains("[x]"));
        assert!(cut_screen.contains("(#1)"));
        app.handle_key(key('S'));
        let cut_spec_screen = render_to_string(&app, 100, 28);
        assert!(cut_spec_screen.contains("Spec [INSERT]:"));
        assert!(cut_spec_screen.contains("Tab/→:complete"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // exit spec bar
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // close CutModal

        // SummaryModal (categorical + numeric histogram)
        app.handle_key(key('K'));
        let sum_cat = render_to_string(&app, 100, 28);
        assert!(sum_cat.contains("Summary: $1 gene"));
        assert!(sum_cat.contains("Frequency Top-500"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        app.handle_key(key('l')); // move to maf numeric col
        app.handle_key(key('K'));
        let sum_num = render_to_string(&app, 100, 28);
        assert!(sum_num.contains("Summary: $2 maf"));
        assert!(sum_num.contains("Histogram"));
        assert!(sum_num.contains("Median:"));
    }

    #[test]
    fn transposed_50k_rows_jump_to_last_col_renders_fast() {
        let rows: Vec<Vec<String>> = (0..50_000)
            .map(|i| vec![format!("g{i}"), format!("v{i}")])
            .collect();
        let t = DataTable::from_owned(
            Some(vec!["gene".into(), "val".into()]),
            rows,
            b'\t',
            Some(b'"'),
        );
        let mut app = App::new(t, None, None);
        ex::execute_ex_command(&mut app, "transpose").unwrap();
        app.handle_key(key('$'));
        assert_eq!(app.cursor.1, 50_000);

        let started = std::time::Instant::now();
        let screen = render_to_string(&app, 100, 20);
        let elapsed = started.elapsed();

        assert!(
            elapsed < std::time::Duration::from_millis(500),
            "render took too long: {elapsed:?}"
        );
        assert!(screen.contains("column"));
        assert!(screen.contains("row_50000"));
        assert!(screen.contains("v49999"));
    }

    #[test]
    fn wrapped_nonumber_gutter_aligns_continuation_lines() {
        let long_val = "A".repeat(75);
        let t = DataTable::from_owned(
            Some(vec!["col".into()]),
            vec![vec![long_val]],
            b'\t',
            Some(b'"'),
        );
        let mut app = App::new(t, None, None);
        ex::execute_ex_command(&mut app, "set nonumber wrap").unwrap();

        let screen = render_to_string(&app, 60, 12);
        let lines: Vec<&str> = screen.lines().collect();
        assert!(lines[0].starts_with("  │ col"), "hdr: {:?}", lines[0]);
        assert!(lines[1].starts_with("  │ AAAA"), "row0: {:?}", lines[1]);
        assert!(lines[2].starts_with("    AAAA"), "cont: {:?}", lines[2]);
    }

    #[test]
    fn summary_modal_formats_extreme_magnitudes_scientifically() {
        let t = make_table(b"pval\n5.5048e-8\n2.5e7\n");
        let mut app = App::new(t, None, None);
        app.handle_key(key('K'));
        let screen = render_to_string(&app, 120, 28);
        assert!(screen.contains("5.5048e-8"), "screen: {screen}");
        assert!(screen.contains("2.5000e7"), "screen: {screen}");
        assert!(!screen.contains("Min: 0.0000"), "screen: {screen}");
    }

    #[test]
    fn releasing_pins_keeps_the_previously_visible_columns_in_view() {
        let mut app = App::new(make_table(b"first\tsecond\tthird\tfourth\nf1\tf2\tf3\tf4\n"), None, None);
        app.cursor.1 = 2;
        ex::execute_ex_command(&mut app, "pin").unwrap();
        assert!(render_to_string(&app, 100, 12).contains("third ┃ fourth"));
        ex::execute_ex_command(&mut app, "unpin 2").unwrap();
        assert!(render_to_string(&app, 100, 12).contains("first ┃ second │ third"));
        app.handle_key(key('u'));
        assert!(render_to_string(&app, 100, 12).contains("third ┃ fourth"));
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert!(render_to_string(&app, 100, 12).contains("first ┃ second │ third"));
        ex::execute_ex_command(&mut app, "unpin").unwrap();
        assert!(render_to_string(&app, 100, 12).contains("first │ second │ third"));
    }

    #[test]
    fn renders_column_dividers_pin_boundary_and_configurable_colwidth() {
        let long_text = "ABCDEFGHIJKLMNOPQRSTUVWXYZ012345"; // 32 chars
        let t = DataTable::from_owned(
            Some(vec!["gene".into(), "chrom".into(), "notes".into(), "extra".into()]),
            vec![vec![
                "MTOR".into(),
                "1".into(),
                long_text.into(),
                "tail_column_content".into(),
            ]],
            b'\t',
            Some(b'"'),
        );
        let mut app = App::new(t, None, None);

        // When columns overflow terminal width (width=46 -> extra doesn't fit), default colwidth=24 clamps notes
        let constrained = render_to_string(&app, 46, 12);
        let lines: Vec<&str> = constrained.lines().collect();
        assert!(lines[0].contains("gene │ chrom │ notes"), "hdr: {:?}", lines[0]);
        assert!(
            lines[1].contains("MTOR │     1 │ ABCDEFGHIJKLMNOPQRSTUVW…"),
            "row: {:?}",
            lines[1]
        );

        ex::execute_ex_command(&mut app, "set noalign").unwrap();
        assert!(render_to_string(&app, 46, 12).contains("MTOR │ 1     │"));
        ex::execute_ex_command(&mut app, "set align").unwrap();

        // :set colwidth=16 clamps grid column width to 16 when columns overflow (width=40)
        ex::execute_ex_command(&mut app, "set colwidth=16").unwrap();
        let narrow = render_to_string(&app, 40, 12);
        assert!(narrow.contains("ABCDEFGHIJKLMNO…"), "narrow: {narrow}");
        assert!(
            !narrow.contains("ABCDEFGHIJKLMNOP"),
            "should truncate at 16: {narrow}"
        );

        // Pinned boundary renders " ┃ " in Yellow + BOLD (and wide terminal expands notes!)
        ex::execute_ex_command(&mut app, "pin 1").unwrap();
        let backend = TestBackend::new(100, 12);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();
        let buf = terminal.backend().buffer();
        let mut hdr_row = String::new();
        for x in 0..100 {
            hdr_row.push_str(buf[(x, 0)].symbol());
        }
        assert!(hdr_row.contains("gene ┃ chrom │ notes"), "hdr_row: {hdr_row:?}");
        let boundary_x = hdr_row
            .char_indices()
            .take_while(|(_, c)| *c != '┃')
            .map(|(_, c)| c.width().unwrap_or(0))
            .sum::<usize>() as u16;
        assert_eq!(buf[(boundary_x, 0)].fg, Color::Yellow);
        assert!(buf[(boundary_x, 0)].modifier.contains(Modifier::BOLD));
        assert_eq!(buf[(boundary_x, 1)].fg, Color::Yellow);
        assert!(buf[(boundary_x, 1)].modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn sticky_horizontal_scroll_with_one_col_margin() {
        let t = make_table(
            b"c1\tc2\tc3\tc4\tc5\tc6\tc7\tc8\n\
              val11111\tval22222\tval33333\tval44444\tval55555\tval66666\tval77777\tval88888\n",
        );
        let mut app = App::new(t, None, None);

        // Width 46 -> gutter 7 ("  12 │ ") + grid_width 39 -> fits 3 cols (8+3+8+3+8 = 30 <= 39; 4th needs 41)
        let _ = render_to_string(&app, 46, 12);
        assert_eq!(app.rendered_col_start.get(), 0);

        // Move to col 1 -> stays sticky at 0
        app.handle_key(key('l'));
        assert_eq!(app.cursor.1, 1);
        let _ = render_to_string(&app, 46, 12);
        assert_eq!(app.rendered_col_start.get(), 0);

        // Move to col 2 (right edge) -> shifts right to preserve col 3 as right context
        app.handle_key(key('l'));
        assert_eq!(app.cursor.1, 2);
        let s_right = render_to_string(&app, 46, 12);
        assert_eq!(app.rendered_col_start.get(), 1);
        assert!(s_right.contains("val44444"), "right margin col 3 visible: {s_right}");

        // Move back left to col 1 (== cur_start) -> scrolls left with 1-col margin to 0
        app.handle_key(key('h'));
        assert_eq!(app.cursor.1, 1);
        let s_left = render_to_string(&app, 46, 12);
        assert_eq!(app.rendered_col_start.get(), 0);
        assert!(s_left.contains("val11111"), "left margin col 0 visible: {s_left}");

        // With pin 1, moving cursor onto pinned col 0 preserves rendered_col_start
        ex::execute_ex_command(&mut app, "pin 1").unwrap();
        app.cursor.1 = 5;
        let _ = render_to_string(&app, 46, 12);
        let scrolled = app.rendered_col_start.get();
        assert!(scrolled > 1);
        app.cursor.1 = 0;
        let _ = render_to_string(&app, 46, 12);
        assert_eq!(app.rendered_col_start.get(), scrolled);
    }

    #[test]
    fn renders_help_modal_and_status_line_hint() {
        let t = make_table(b"a\tb\n1\t2\n");
        let mut app = App::new(t, None, None);
        app.viewport_rows = 24;

        let root_screen = render_to_string(&app, 110, 24);
        assert!(root_screen.contains("F1:help"), "action bar: {root_screen}");
        assert!(root_screen.contains("F2:Vim"), "action bar: {root_screen}");

        app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        let help_top = render_to_string(&app, 110, 28);
        assert!(help_top.contains("HELP"));
        assert!(help_top.contains("ViTab Help"));

        // Scroll to bottom of cheat-sheet with G to verify Ex command entries render
        app.handle_key(key('G'));
        let help_bot = render_to_string(&app, 110, 28);
        assert!(help_bot.contains(":cut -f 3,5,2,7-"), "help_bot: {help_bot}");
        assert!(help_bot.contains(":clear"), "help_bot: {help_bot}");
    }

    #[test]
    fn filter_modal_normal_mode_renders_block_cursor_and_clear_hint() {
        let t = make_table(b"gene\tmaf\nMTOR\t0.5\n");
        let mut app = App::new(t, None, None);
        app.apply_filter_expr("$maf > 0.1".into()).unwrap();

        // Reopen FilterModal -> Normal mode with cursor on last char ('1')
        app.handle_key(key('F'));
        let backend = TestBackend::new(100, 24);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();
        let buf = terminal.backend().buffer();
        let mut full = String::new();
        let mut reversed_syms = Vec::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let cell = &buf[(x, y)];
                full.push_str(cell.symbol());
                if cell.modifier.contains(Modifier::REVERSED | Modifier::BOLD) {
                    reversed_syms.push(cell.symbol().to_string());
                }
            }
            full.push('\n');
        }
        assert!(full.contains("x/BS/D:del"), "footer: {full}");
        assert!(reversed_syms.iter().any(|s| s == "1"), "expected reversed '1', got {reversed_syms:?}");

        // Clear line with cc -> Esc hides ambient Starters popup, 2nd Esc -> Normal on empty rule
        app.handle_key(key('c'));
        app.handle_key(key('c'));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let mut terminal2 = Terminal::new(TestBackend::new(100, 24)).unwrap();
        terminal2.draw(|f| draw(f, &app)).unwrap();
        let buf2 = terminal2.backend().buffer();
        let mut has_rev_space = false;
        for y in 0..buf2.area.height {
            for x in 0..buf2.area.width {
                let cell = &buf2[(x, y)];
                if cell.modifier.contains(Modifier::REVERSED | Modifier::BOLD)
                    && cell.symbol() == " "
                {
                    has_rev_space = true;
                }
            }
        }
        assert!(has_rev_space, "expected reversed space block cursor on empty Normal rule");
    }

    #[test]
    fn renders_visual_col_highlights_headers_cells_and_status_badge() {
        let t = make_table(b"c0\tc1\tc2\na0\ta1\ta2\nb0\tb1\tb2\n");
        let mut app = App::new(t, None, None);

        app.handle_key(key('l')); // cursor at (0, 1) -> c1
        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        app.handle_key(key('l')); // select c1..=c2
        assert!(matches!(app.mode, Mode::VisualCol { anchor_col: 1, .. }));

        let backend = TestBackend::new(100, 10);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();
        let buf = terminal.backend().buffer();

        let mut full = String::new();
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                full.push_str(buf[(x, y)].symbol());
            }
            full.push('\n');
        }
        assert!(full.contains(" VISUAL COL "), "status badge missing: {full}");

        // Find x positions of headers "c0", "c1", "c2" on row 0
        let find_col_x = |ch1: &str, ch2: &str| -> u16 {
            (0..buf.area.width.saturating_sub(1))
                .find(|&x| buf[(x, 0)].symbol() == ch1 && buf[(x + 1, 0)].symbol() == ch2)
                .unwrap()
        };
        let x_c0 = find_col_x("c", "0");
        let x_c1 = find_col_x("c", "1");
        let x_c2 = find_col_x("c", "2");

        // c0 is NOT selected -> no BG_VISUAL
        assert_ne!(buf[(x_c0, 0)].bg, BG_VISUAL);
        assert_ne!(buf[(x_c0, 1)].bg, BG_VISUAL);
        assert_ne!(buf[(x_c0, 2)].bg, BG_VISUAL);

        // Starting Ctrl+v in Data highlights only body cells (headers stay off BG_VISUAL until extended up with k)
        assert_ne!(buf[(x_c1, 0)].bg, BG_VISUAL);
        assert_ne!(buf[(x_c2, 0)].bg, BG_VISUAL);
        assert_eq!(buf[(x_c1, 1)].bg, BG_VISUAL);
        assert_eq!(buf[(x_c2, 1)].bg, BG_VISUAL);
        assert_eq!(buf[(x_c1, 2)].bg, BG_VISUAL);
        assert_eq!(buf[(x_c2, 2)].bg, BG_VISUAL);

        // Extending upward with k includes c1 and c2 headers in BG_VISUAL
        app.handle_key(key('k'));
        terminal.draw(|f| draw(f, &app)).unwrap();
        let buf2 = terminal.backend().buffer();
        assert_ne!(buf2[(x_c0, 0)].bg, BG_VISUAL);
        assert_eq!(buf2[(x_c1, 0)].bg, BG_VISUAL);
        assert_eq!(buf2[(x_c2, 0)].bg, BG_VISUAL);
    }

    #[test]
    fn bookmark_feedback_separates_removed_filtered_and_fixed_rows() {
        let mut app = App::new(make_table(b"id\tvalue\nA\t1\nB\t2\nC\t3\nD\t4\n"), None, None);
        let dir = tempfile::tempdir().unwrap();
        let export = |app: &mut App, name: &str| {
            let out = dir.path().join(name);
            ex::execute_ex_command(app, &format!("mw {}", out.display())).unwrap();
            std::fs::read_to_string(out).unwrap()
        };
        app.handle_key(key(' '));
        app.handle_key(key('d'));
        app.handle_key(key('d'));
        app.status_msg = None;
        let screen = render_to_string(&app, 110, 12);
        assert!(screen.contains("★0/1") && screen.contains("1 removed"), "{screen}");
        assert!(app.open_marked_rows().unwrap_err().contains("1 removed"));
        assert_eq!(export(&mut app, "empty.tsv"), "id\tvalue\n");
        assert!(app.status_msg.as_deref().unwrap().contains("1 removed"));
        for ch in "]m".chars() { app.handle_key(key(ch)); }
        assert!(app.status_msg.as_deref().unwrap().contains("1 removed"));
        app.handle_key(key('u'));
        assert_eq!(export(&mut app, "undo.tsv"), "id\tvalue\nA\t1\n");
        for ch in "j j ".chars() { app.handle_key(key(ch)); }
        ex::execute_ex_command(&mut app, "filter $id != B").unwrap();
        ex::execute_ex_command(&mut app, "addcol twice = $value * 2").unwrap();
        app.status_msg = None;
        let screen = render_to_string(&app, 120, 12);
        assert!(screen.contains("1 outside fixed scope") && !screen.contains("removed"), "{screen}");
        ex::execute_ex_command(&mut app, "filter $id != A").unwrap();
        let cmp = app.open_compare_bookmarked().unwrap_err();
        assert!(cmp.contains("1 filtered") && cmp.contains("1 outside fixed scope"), "{cmp}");
        assert_eq!(export(&mut app, "filtered.tsv"), "id\tvalue\ttwice\nC\t3\t6\n");
        app.open_marked_rows().unwrap();
        assert_eq!(app.view().row_indices.as_ref(), &[0, 2]);
        app.handle_key(key(' '));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 2]);
        app.status_msg = None;
        let screen = render_to_string(&app, 144, 14);
        assert!(screen.contains("MARKED ★1 ☆1") && screen.contains("1 unmarked"), "{screen}");
        assert!(!screen.contains("removed"), "{screen}");
        assert_eq!(export(&mut app, "snapshot.tsv"), "id\tvalue\ttwice\nC\t3\t6\n");
        for ch in "gr".chars() { app.handle_key(key(ch)); }
        assert_eq!(app.view().row_indices.as_ref(), &[2]);
    }

    #[test]
    fn bookmark_feedback_tracks_removed_marks_by_id_and_clears_stale_hints() {
        let mut app = App::new(make_table(b"id\nA\nB\nC\n"), None, None);
        for ch in " j dd".chars() { app.handle_key(key(ch)); }
        let error = app.open_compare_bookmarked().unwrap_err();
        assert!(error.contains("1 removed") && !error.contains("filter"), "{error}");
        for input in ["marked ", "cmp ", "mw "] {
            let hint = ex::build_ex_arg_palette(&app, input, input.len()).unwrap().syntax_hint;
            assert!(hint.contains("1 removed"), "{input}: {hint}");
        }
        // Two marks before and after removing B, but only A is currently available.
        app.handle_key(key('u'));
        app.open_compare_bookmarked().unwrap();
        assert!(matches!(app.mode, Mode::RowCompare(ref cmp) if cmp.phys_rows == [0, 1]));
    }

    #[test]
    fn renders_row_detail_non_na_toggle_and_wave_a_help_entries() {
        let t = make_table(b"gene\taa_change\tmaf\tnote\nMTOR\tNA\t0.42\t\n");
        let mut app = App::new(t, None, None);

        // Open RowDetail -> shows all 4 fields including aa_change and note
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let full_screen = render_to_string(&app, 110, 20);
        assert!(full_screen.contains("aa_change"), "expected aa_change: {full_screen}");
        assert!(full_screen.contains("e:expand"));
        assert!(full_screen.contains("Space/H:NA"));
        assert!(full_screen.contains("=/!:filter"));

        // Press 'H' -> Non-NA only: hides aa_change & note inside the modal and updates title/footer badge
        app.handle_key(key('H'));
        let filtered_screen = render_to_string(&app, 110, 20);
        assert!(
            filtered_screen.contains("[Non-NA only: 2/4 fields | Space/H:toggle NA]"),
            "missing badge: {filtered_screen}"
        );
        let modal_body: String = filtered_screen
            .lines()
            .filter(|l| l.contains("│> ") || l.contains("│  "))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(!modal_body.contains("aa_change"), "aa_change should be hidden in modal: {modal_body}");
        assert!(!modal_body.contains("note"), "note should be hidden in modal: {modal_body}");
        assert!(modal_body.contains("MTOR"));
        assert!(modal_body.contains("0.42"));

        // Press Space -> restores all 4 fields
        app.handle_key(key(' '));
        let restored_screen = render_to_string(&app, 110, 20);
        assert!(restored_screen.contains("aa_change"), "aa_change should reappear: {restored_screen}");
        let restored_body: String = restored_screen
            .lines()
            .filter(|l| l.contains("│> ") || l.contains("│  "))
            .collect::<Vec<_>>()
            .join("\n");
        assert!(restored_body.contains("aa_change"), "aa_change should reappear in modal: {restored_body}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // Help modal contains =/!, >/<, :in/:notin, and :clean
        app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        for _ in 0..10 {
            app.handle_key(key('j'));
        }
        let help_with_edit = render_to_string(&app, 110, 32);
        assert!(help_with_edit.contains("i / p · Cell edit"), "{help_with_edit}");
        assert!(help_with_edit.contains("Shift+Enter"), "{help_with_edit}");
        assert!(help_with_edit.contains(":saveas copy.tsv"), "{help_with_edit}");
        for _ in 0..12 {
            app.handle_key(key('j'));
        }
        let help_mid = render_to_string(&app, 110, 42);
        assert!(help_mid.contains("Repeat last edit"), "help_mid: {help_mid}");
        assert!(help_mid.contains("= / !"), "help_mid: {help_mid}");
        assert!(help_mid.contains("> / <"), "help_mid: {help_mid}");
        app.handle_key(key('G'));
        let help_bot = render_to_string(&app, 110, 28);
        assert!(help_bot.contains(":in / :notin"), "help_bot: {help_bot}");
        assert!(help_bot.contains(":clean"), "help_bot: {help_bot}");
        assert!(help_bot.contains(":group"), "help_bot: {help_bot}");
        assert!(help_bot.contains(":cmp"), "help_bot: {help_bot}");
        assert!(help_bot.contains(":tomd"), "help_bot: {help_bot}");
    }

    #[test]
    fn cut_multi_highlights_query_and_keeps_search_matches_visible() {
        let mut app = App::new(make_table(b"id\tdate_a\tdate_b\nA\t1\t2\n"), None, None);
        app.handle_key(key('C'));
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        for c in "date".chars() { app.handle_key(key(c)); }
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let screen = render_to_string(&app, 100, 22);
        for text in ["[MULTI]", "[date_a]", "│ date", "> [ ]", "date_b", "Space:toggle"] {
            assert!(screen.contains(text), "{text}: {screen}");
        }
        assert!(!screen.contains("date█"), "{screen}");
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        let screen = render_to_string(&app, 100, 22);
        assert!(screen.contains("[INPUT]") && screen.contains("date█"), "{screen}");
    }

    #[test]
    fn renders_cut_chip_picker_filter_preview_and_row_compare_modals() {
        let t = make_table(
            b"chrom\tgene\tmaf\n\
              1\tMTOR\t0.5\n\
              1\tTP53\t0.1\n\
              2\tEGFR\t0.8\n",
        );
        let mut app = App::new(t, None, None);

        // CutModal Top [INPUT] default + Ctrl+u clear + Tab pick
        app.handle_key(key('C'));
        let top_out = render_to_string(&app, 110, 24);
        assert!(top_out.contains("Selected: [chrom] [gene] [maf]"), "top_out: {top_out}");
        assert!(top_out.contains("[x]"), "top_out: {top_out}");
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL)); // clear all
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)); // pick chrom (1/3 picked)
        let cut_out = render_to_string(&app, 110, 24);
        assert!(cut_out.contains("[INPUT] (1/3 picked)"), "cut_out: {cut_out}");
        assert!(cut_out.contains("Selected:"), "cut_out: {cut_out}");
        assert!(cut_out.contains("[chrom]"), "cut_out: {cut_out}");
        assert!(cut_out.contains("Tab:toggle"), "cut_out: {cut_out}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // -> Bottom [LIST]
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // close CutModal

        // FilterModal rendering: operator cheat strip, Preview: N / total rows, Ctrl+s:apply now
        app.handle_key(key('F'));
        for c in "$maf >= 0.5".chars() {
            app.handle_key(key(c));
        }
        let fm_out = render_to_string(&app, 110, 24);
        assert!(
            fm_out.contains("Ops: == != > >= < <= ~ /re/ contains is_na() has_kv() in (a,b) @file:$col/$NF"),
            "missing ops strip: {fm_out}"
        );
        assert!(fm_out.contains("Syntax: OK │ Preview: 2 / 3 rows"), "missing preview: {fm_out}");
        assert!(fm_out.contains("^s:apply"), "missing Ctrl+s hint: {fm_out}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(key('q'));

        // RowCompare via VisualLine (rows 0..=1) + d (diff-only) + TestBackend style check
        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let cmp_all = render_to_string(&app, 110, 20);
        assert!(cmp_all.contains("Field"), "cmp_all: {cmp_all}");
        assert!(cmp_all.contains("Row #1"), "cmp_all: {cmp_all}");
        assert!(cmp_all.contains("Row #2"), "cmp_all: {cmp_all}");
        assert!(cmp_all.contains("2/3 differing"), "cmp_all: {cmp_all}");

        app.handle_key(key('d'));
        let backend = TestBackend::new(110, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal.draw(|f| draw(f, &app)).unwrap();
        let buf = terminal.backend().buffer();
        let mut cmp_diff = String::new();
        let mut saw_yellow_bold_gene = false;
        for y in 0..buf.area.height {
            for x in 0..buf.area.width {
                let cell = &buf[(x, y)];
                cmp_diff.push_str(cell.symbol());
                if cell.symbol() == "M"
                    && cell.fg == Color::Yellow
                    && cell.modifier.contains(Modifier::BOLD)
                {
                    saw_yellow_bold_gene = true;
                }
            }
            cmp_diff.push('\n');
        }
        assert!(
            cmp_diff.contains("[Diff-only: 2/3 fields | d/Space:toggle diff]"),
            "cmp_diff: {cmp_diff}"
        );
        assert!(saw_yellow_bold_gene, "expected differing value MTOR in Yellow+Bold");
    }

    #[test]
    fn grid_suggests_inspecting_kv_but_leaves_plain_cells_without_the_hint() {
        let mut app = App::new(make_table(b"plain\tattr\nTP53\tID=a;Name=TP53\n"), None, None);
        assert!(!render_to_string(&app, 100, 15).contains(":unpack:extract"));
        app.cursor.1 = 1;
        assert!(render_to_string(&app, 100, 15).contains(":unpack:extract"));
    }

    #[test]
    fn row_detail_formats_json_without_altering_the_copied_value_and_can_pan() {
        let json = r#"{"z":9007199254740993,"a":["测试",{}],"z":2}"#;
        let long = format!("{}TAIL_SENTINEL", "界".repeat(62));
        let data = format!("json\tsequence\n{json}\t{long}\n");
        let mut app = App::new(make_table(data.as_bytes()), None, None);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let Mode::RowDetail(state) = &app.mode else { panic!("expected inspector"); };
        let fields = state.display_rows();
        let pretty = fields[0].formatted_json.as_deref().unwrap();
        assert_eq!(pretty, "{\n  \"z\": 9007199254740993,\n  \"a\": [\n    \"测试\",\n    {}\n  ],\n  \"z\": 2\n}");
        assert_eq!(fields[0].value, json);
        assert!(render_to_string(&app, 100, 26).contains("\"z\": 9007199254740993"));
        app.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!(app.last_yanked.as_deref(), Some(json));

        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        for _ in 0..5 {
            app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        }
        assert!(render_to_string(&app, 70, 19).contains("TAIL_SENTINEL"));
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE));
        assert!(matches!(&app.mode, Mode::RowDetail(state) if state.horizontal_offset.is_none()));
        assert!(super::super::inspect_view::format_json_value("{\"unclosed\"").is_none());
    }

    #[test]
    fn clipboard_feedback_is_scoped_to_the_selection_and_expires() {
        let mut app = App::new(make_table(b"a\tb\nfirst\tsecond\n"), None, None);
        let mut terminal = Terminal::new(TestBackend::new(45, 12)).unwrap();
        app.flash_yank(crate::tui::ex::ClipboardResult::NativeCopied, (0, 0, 1, 1));
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let row = terminal.backend().buffer().content().chunks(45).nth(1).unwrap();
        assert!(row.iter().any(|c| c.symbol() == "s" && c.modifier.contains(Modifier::UNDERLINED)));
        assert!(row.iter().all(|c| c.symbol() != "f" || !c.modifier.contains(Modifier::UNDERLINED)));

        app.yank_flash.as_mut().unwrap().until = std::time::Instant::now();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let row = terminal.backend().buffer().content().chunks(45).nth(1).unwrap();
        assert!(row.iter().all(|c| c.symbol() != "s" || !c.modifier.contains(Modifier::UNDERLINED)));
    }

    #[test]
    fn live_command_errors_mark_only_invalid_text_and_clear_after_correction() {
        let mut app = App::new(make_table(b"id\tscore\n1\t2\n"), None, None);
        let mut term = Terminal::new(TestBackend::new(88, 14)).unwrap();
        let mut marked = |app: &App| -> String {
            term.draw(|f| draw(f, app)).unwrap();
            term.backend().buffer().content().chunks(88).last().unwrap().iter()
                .filter(|cell| cell.modifier.contains(Modifier::UNDERLINED))
                .map(|cell| {
                    if !app.mono_theme { assert_eq!(cell.fg, theme_for(false).accent_red); }
                    cell.symbol()
                }).collect()
        };
        app.light_theme = false;
        for c in ":fil".chars() { app.handle_key(key(c)); }
        assert_eq!(marked(&app), "");
        app.handle_key(key('x'));
        assert_eq!(marked(&app), "filx");
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        app.paste_input("ter $score > ");
        assert_eq!(marked(&app), "");
        app.paste_input("3 && $scroe > 0");
        assert_eq!(marked(&app), "$scroe");
        app.mono_theme = true;
        assert_eq!(marked(&app), "$scroe");
        assert!(!app.history.can_undo());
        assert_eq!(app.table.cell(0, 1), "2");
    }

    #[test]
    fn search_literal_fallback_is_a_warning_and_zero_matches_are_valid() {
        let mut app = App::new(make_table(b"note\nexample\n"), None, None);
        let mut term = Terminal::new(TestBackend::new(90, 18)).unwrap();
        for c in "/[".chars() { app.handle_key(key(c)); }
        term.draw(|f| draw(f, &app)).unwrap();
        let warned = |cell: &ratatui::buffer::Cell| cell.symbol() == "[" && cell.modifier.contains(Modifier::UNDERLINED);
        assert!(term.backend().buffer().content().iter().any(warned));
        for c in "Z]".chars() { app.handle_key(key(c)); }
        term.draw(|f| draw(f, &app)).unwrap();
        assert!(!term.backend().buffer().content().iter().any(warned));
    }

    #[test]
    fn filter_modal_marks_the_invalid_token_and_shows_its_display_column() {
        let mut app = App::new(make_table("gene\tscore\n基因\t10\n".as_bytes()), None, None);
        app.open_filter_modal(Some("$gene == \"基因\" & $score > 0".into()));

        let screen = render_to_string(&app, 120, 25);
        assert!(screen.contains("Syntax Error at col 17"), "{screen}");

        let mut terminal = Terminal::new(TestBackend::new(120, 25)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        assert!(terminal.backend().buffer().content.iter().any(|cell| {
            cell.symbol() == "&" && cell.modifier.contains(Modifier::UNDERLINED)
        }));
    }

    #[test]
    fn renders_inline_bars_semantic_colors_light_theme_and_group_modal() {
        let t = make_table(
            b"gene\tpval\tflag\tstatus\tcls\n\
              HDR1\t0.5\tTRUE\tPASS\tsomatic\n\
              TP53\t1e-12\tFALSE\tFAIL\tpathogenic\n\
              EGFR\t0.001\tTRUE\tPASS\tgermline\n",
        );
        let mut app = App::new(t, None, None);

        // Semantic coloring (default on): check row 2/3 cells away from cursor (0,0)
        {
            let backend = TestBackend::new(120, 12);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| draw(f, &app)).unwrap();
            let buf = terminal.backend().buffer();
            let find_row_x = |row_y: u16, ch: &str| -> u16 {
                (0..buf.area.width)
                    .find(|&x| buf[(x, row_y)].symbol() == ch)
                    .unwrap()
            };
            // Row 1 (y=1): "TRUE" at 'T', "PASS" at 'P', "somatic" at 's'
            let x_true = (0..buf.area.width - 3)
                .find(|&x| buf[(x, 1)].symbol() == "T" && buf[(x + 1, 1)].symbol() == "R")
                .unwrap();
            assert_eq!(buf[(x_true, 1)].fg, Color::Green);
            let x_pass = (0..buf.area.width - 3)
                .find(|&x| buf[(x, 1)].symbol() == "P" && buf[(x + 1, 1)].symbol() == "A")
                .unwrap();
            assert_eq!(buf[(x_pass, 1)].fg, Color::Yellow);
            assert!(buf[(x_pass, 1)].modifier.contains(Modifier::BOLD));
            let x_som = find_row_x(1, "s");
            assert_eq!(buf[(x_som, 1)].fg, Color::LightRed);
            assert!(buf[(x_som, 1)].modifier.contains(Modifier::BOLD));

            // Row 2 (y=2): "FALSE" -> DarkGray, "pathogenic" -> bold LightRed
            let x_false = (0..buf.area.width - 4)
                .find(|&x| buf[(x, 2)].symbol() == "F" && buf[(x + 1, 2)].symbol() == "A" && buf[(x + 2, 2)].symbol() == "L")
                .unwrap();
            assert_eq!(buf[(x_false, 2)].fg, Color::DarkGray);
            let x_path = (0..buf.area.width - 3)
                .find(|&x| buf[(x, 2)].symbol() == "p" && buf[(x + 1, 2)].symbol() == "a")
                .unwrap();
            assert_eq!(buf[(x_path, 2)].fg, Color::LightRed);
            assert!(buf[(x_path, 2)].modifier.contains(Modifier::BOLD));
        }

        // :set bar renders proportional Unicode bars (with -log10 scaling for pval 1e-12 vs 0.5)
        app.show_bars = true;
        let bar_screen = render_to_string(&app, 120, 12);
        assert!(bar_screen.contains("BAR"), "status flag missing: {bar_screen}");
        let bar_lines: Vec<&str> = bar_screen.lines().collect();
        // pval 1e-12 should get full 4-block bar "████" and pval 0.5 should get minimal hair bar "▏"
        assert!(bar_lines[1].contains('▏'), "expected small -log10 bar for 0.5: {}", bar_lines[1]);
        assert!(bar_lines[2].contains("████"), "expected full -log10 bar for 1e-12: {}", bar_lines[2]);

        // :set light switches cursorline/cursorcol and LIGHT badge
        app.light_theme = true;
        {
            let backend = TestBackend::new(120, 12);
            let mut terminal = Terminal::new(backend).unwrap();
            terminal.draw(|f| draw(f, &app)).unwrap();
            let buf = terminal.backend().buffer();
            // Cursor is at (0,0) -> non-cursor col on row 0 uses light bg_cursorline Indexed(254)
            let x_true = (0..buf.area.width - 3)
                .find(|&x| buf[(x, 1)].symbol() == "T" && buf[(x + 1, 1)].symbol() == "R")
                .unwrap();
            assert_eq!(buf[(x_true, 1)].bg, Color::Indexed(254));
            // Non-cursor row 2 under cursor col 0 uses bg_cursorcol Indexed(255) and dark rainbow fg Indexed(25)
            let x_tp53 = (0..buf.area.width)
                .find(|&x| buf[(x, 2)].symbol() == "T")
                .unwrap();
            assert_eq!(buf[(x_tp53, 2)].bg, Color::Indexed(255));
            assert_eq!(buf[(x_tp53, 2)].fg, LIGHT_RAINBOW_PALETTE[0]);

            let mut full = String::new();
            for y in 0..buf.area.height {
                for x in 0..buf.area.width {
                    full.push_str(buf[(x, y)].symbol());
                }
            }
            assert!(
                !full.contains("LIGHT"),
                "redundant LIGHT badge should be omitted: {full}"
            );
        }

        // :group modal rendering
        app.light_theme = false;
        let agg = vec![crate::summary::GroupAggSpec {
            phys_col: 1,
            label: "pval".to_string(),
            func: crate::summary::AggFn::Min,
        }];
        app.open_group_modal(2, &agg);
        let grp_out = render_to_string(&app, 110, 20);
        assert!(grp_out.contains("Group By:"), "grp_out: {grp_out}");
        assert!(grp_out.contains("pval:min"), "grp_out: {grp_out}");
        assert!(grp_out.contains("TRUE"), "grp_out: {grp_out}");
        assert!(grp_out.contains('█'), "grp_out bar missing: {grp_out}");
    }

    #[test]
    fn smart_remaining_width_expands_gff_attributes_on_wide_terminal() {
        let dir = std::env::temp_dir().join("vitab_gff_smart_width_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let gff_path = dir.join("genes.gff3");
        let long_attr = "ID=gene-TP53;Name=TP53;biotype=protein_coding";
        std::fs::write(
            &gff_path,
            format!(
                "##gff-version 3\n\
                 chr17\thavana\tgene\t7661779\t7687550\t.\t-\t.\t{long_attr}\n"
            ),
        )
        .unwrap();

        let t = DataTable::from_path(&gff_path, LoadOptions::default()).unwrap();
        let app = App::new(t, Some(gff_path), None);

        // At 110 cols, 76 chars are used by gutter + cols 1..8, leaving 34 chars (> 24 max_col_width)
        let med = render_to_string(&app, 110, 6);
        assert!(
            med.contains("ID=gene-TP53;Name=TP53;biotype=pr…"),
            "expected attributes to expand past default max_col_width=24 at width 110: {med}"
        );

        // At 130 cols, all 9 GFF columns fit with spare space so the full 45-char attribute fits unclipped!
        let wide = render_to_string(&app, 130, 6);
        assert!(wide.contains(long_attr), "expected unclipped attributes at width 130: {wide}");
        assert!(!wide.contains('…'), "unexpected ellipsis when spare width exists: {wide}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn renders_three_layer_contextual_help_hints_which_key_and_filtered_f1() {
        let t = make_table(b"gene\tmaf\nTP53\t0.1\nEGFR\t0.2\n");
        let mut app = App::new(t, None, None);

        // Layer 1: Normal mode hint bar (full >= 96 cols & compact < 96 cols)
        let normal_screen = render_to_string(&app, 120, 12);
        assert!(
            normal_screen.contains("/:search  F:filter  C:cols  s/S:sort  K:stat  yw/yy/YY:copy"),
            "normal hint missing: {normal_screen}"
        );
        let compact_screen = render_to_string(&app, 80, 12);
        assert!(
            compact_screen.contains("/:find F:filter C:cols yw:copy i:edit p:paste Enter:view"),
            "compact hint missing: {compact_screen}"
        );

        // Layer 1: Visual Line / Col / Block hint bars with live counts
        app.handle_key(key('V'));
        let vline_screen = render_to_string(&app, 120, 12);
        assert!(
            vline_screen.contains("[V-LINE 1R] j/k:extend  F2:Vim  d/x:remove"),
            "visual line hint missing: {vline_screen}"
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        let vcol_screen = render_to_string(&app, 120, 12);
        assert!(
            vcol_screen.contains("[V-COL 1C] h/l:extend  k:hdr/meta  F2:Vim  d/x/-:hide cols"),
            "visual col hint missing: {vcol_screen}"
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        app.handle_key(key('v'));
        let vblk_screen = render_to_string(&app, 120, 12);
        assert!(
            vblk_screen.contains("[V-BLK 1R×1C] hjkl:extend  F2:Vim  y:copy  Y:+hdr"),
            "visual block hint missing: {vblk_screen}"
        );
        app.handle_key(key('d'));
        let blocked = render_to_string(&app, 90, 14);
        assert!(matches!(app.mode, Mode::Normal), "{blocked}");
        assert_eq!(app.table.cell(0, 0), "");
        app.handle_key(key('u'));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // Layer 2: Pending key which-key live hints (g, z, d, Z)
        app.handle_key(key('g'));
        let g_hint = render_to_string(&app, 120, 12);
        assert!(g_hint.contains("[g]  gg: first row"), "g hint: {g_hint}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        app.handle_key(key('z'));
        let z_hint = render_to_string(&app, 120, 12);
        assert!(z_hint.contains("[z]  zz: center row"), "z hint: {z_hint}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        app.handle_key(key('d'));
        let d_hint = render_to_string(&app, 120, 12);
        assert!(d_hint.contains("[d]  dd: remove rows from the table"), "d hint: {d_hint}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        app.handle_key(key('Z'));
        let big_z_hint = render_to_string(&app, 120, 12);
        assert!(big_z_hint.contains("[Z]  ZQ: quit without saving"), "Z hint: {big_z_hint}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // Layer 3: Searchable F1 Help modal filters live
        app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        app.handle_key(key('/'));
        for c in "$NF".chars() {
            app.handle_key(key(c));
        }
        let filtered_help = render_to_string(&app, 120, 24);
        assert!(filtered_help.contains("/$NF"), "search bar: {filtered_help}");
        assert!(filtered_help.contains("2 matches"), "match count: {filtered_help}");
        assert!(filtered_help.contains("~ /re/i, $0, and $NF"), "entry: {filtered_help}");
        assert!(!filtered_help.contains(":tomd"), "unrelated entry should be filtered out: {filtered_help}");
    }

    #[test]
    fn renders_row_detail_and_row_compare_with_kv_tree_connectors() {
        let t = make_table(
            b"seqid\tattributes\n\
              chr1\tID=g1;Name=TP53;gbkey=Gene\n\
              chr1\tID=g2;Name=TP53;gbkey=Exon\n",
        );
        let mut app = App::new(t, None, None);

        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let detail_screen = render_to_string(&app, 110, 20);
        assert!(detail_screen.contains("[3 keys]"), "detail: {detail_screen}");
        assert!(detail_screen.contains("├─"), "detail: {detail_screen}");
        assert!(detail_screen.contains("└─"), "detail: {detail_screen}");
        assert!(detail_screen.contains("TP53"), "detail: {detail_screen}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let cmp_screen = render_to_string(&app, 110, 20);
        assert!(cmp_screen.contains("├─ ID"), "cmp: {cmp_screen}");
        assert!(cmp_screen.contains("└─ gbkey"), "cmp: {cmp_screen}");
        assert!(cmp_screen.contains("e KV-expand"), "cmp: {cmp_screen}");
    }

    #[test]
    fn horizontal_cursor_window_handles_cjk_eol_and_narrow_widths() {
        let s = "你好世界测试";
        for avail_w in 1..=12 {
            let (ws, we, has_left, _has_right) = horizontal_cursor_window(s, s.len(), avail_w);
            assert!(s.is_char_boundary(ws));
            assert!(s.is_char_boundary(we));
            assert!(ws <= we && we <= s.len());
            let budget = avail_w.saturating_sub(1);
            let before_w = UnicodeWidthStr::width(&s[ws..s.len()]) + usize::from(has_left);
            assert!(
                before_w <= budget,
                "avail_w={avail_w}: before_w={before_w} > budget={budget} (slice={:?})",
                &s[ws..we]
            );
            if avail_w <= 2 {
                assert!(!has_left);
            }
        }
    }

    #[test]
    fn transposed_pin_completion_and_measurement_are_bounded_by_the_viewport() {
        let raw = format!("id\tv\n{}tail\tend\n", "A\t1\n".repeat(49_999));
        let mut app = App::new(make_table(raw.as_bytes()), None, None);
        ex::execute_ex_command(&mut app, "transpose").unwrap();
        ex::execute_ex_command(&mut app, "pin 50000").unwrap();
        for (query, hit) in [("pin ", "pin 50001"), ("pin 4999", "pin 49999"), ("unpin 5000", "unpin 50000")] {
            let palette = ex::build_ex_arg_palette(&app, query, query.len()).unwrap();
            assert!(palette.candidates.len() <= 64);
            assert!(palette.candidates.iter().all(|c| c.full_input.starts_with(query)));
            assert!(palette.candidates.iter().any(|c| c.full_input == hit));
        }
        for cursor in [49_999, 50_000] {
            app.cursor = (0, cursor);
            let mut widths = HashMap::new();
            let mut context = GridMeasureCtx {
                app: &app, row_start: 0, row_end: 2, has_hdr: true,
                marks: &[], widths: &mut widths,
            };
            let cols = select_visible_cols(&mut context, 50_000, 50_000, 50_001, 40, cursor);
            assert!(widths.len() <= 7, "measured {} columns", widths.len());
            assert_eq!(cols[0].vis_col, 0);
            assert!(cols.iter().any(|c| c.vis_col == cursor));
            let screen = render_to_string(&app, 100, 12);
            assert!(screen.contains("PIN:50000"), "{screen}");
        }
        ex::execute_ex_command(&mut app, "unpin").unwrap();
        let screen = render_to_string(&app, 50, 12);
        assert!(screen.contains("id") && screen.contains("tail"), "{screen}");
        assert!(!screen.contains("PIN:"));
    }

    #[test]
    fn pinned_and_left_scroll_always_render_cursor_col() {
        let t = make_table(
            b"pinned_very_long_col1\tpinned_very_long_col2\tscroll_wide_col3\tscroll_target_col4\n\
              aaaaaaaaaaaaaaaaaaaa\tbbbbbbbbbbbbbbbbbbbb\tcccccccccccccccccccc\tTARGET_CELL\n",
        );
        let mut app = App::new(t, None, None);
        let mut v = app.view().clone();
        v.pinned_cols = 2;
        app.push_view(v);
        app.cursor = (0, 3); // scrollable column while 2 wide pinned cols exceed narrow width

        let screen = render_to_string(&app, 44, 10);
        assert!(
            screen.contains("scro") || screen.contains("TAR"),
            "cursor col 3 must be rendered despite wide pinned cols: {screen}"
        );

        // Scroll left from col 3 to col 2 when col 2 is wide: col 2 must stay rendered
        app.cursor = (0, 2);
        let screen2 = render_to_string(&app, 44, 10);
        assert!(
            screen2.contains("scr") || screen2.contains("ccc"),
            "cursor col 2 must remain rendered on left scroll: {screen2}"
        );
    }

    #[test]
    fn row_detail_wrapped_scroll_keeps_cursor_visible() {
        let long_a = "A".repeat(260);
        let long_b = "B".repeat(260);
        let tsv = format!("f1\tf2\tf3\n{long_a}\t{long_b}\tTARGET_FIELD_VALUE\n");
        let t = make_table(tsv.as_bytes());
        let mut app = App::new(t, None, None);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        // Move cursor to f3 (index 2)
        app.handle_key(key('j'));
        app.handle_key(key('j'));

        let screen = render_to_string(&app, 60, 14);
        assert!(
            screen.contains("TARGET_FIELD_VALUE"),
            "RowDetail cursor row must scroll into view past tall wrapped fields: {screen}"
        );
    }

    #[test]
    fn pinned_cursor_col_stays_visible_on_narrow_terminal_and_combining_mark_skipped() {
        let t = make_table(
            b"pin_wide_col0\tpin_wide_col1\tpin_target_col2\tpin_wide_col3\n\
              aaaaaaaaaaaaaa\tbbbbbbbbbbbbbb\tTARGET_PINNED\tdddddddddddddd\n",
        );
        let mut app = App::new(t, None, None);
        let mut v = app.view().clone();
        v.pinned_cols = 4;
        app.push_view(v);
        app.cursor = (0, 2); // cursor is inside pinned region on narrow terminal

        for width in [16u16, 24, 32] {
            let screen = render_to_string(&app, width, 8);
            assert!(
                screen.contains("pin_") || screen.contains("TAR"),
                "width={width}: pinned cursor col 2 must be rendered: {screen}"
            );
            let mut widths = HashMap::new();
            let grid_w = (width as usize).saturating_sub(7).max(4);
            let mut mctx = GridMeasureCtx {
                app: &app,
                row_start: 0,
                row_end: 1,
                has_hdr: true,
                marks: &[],
                widths: &mut widths,
            };
            let cols = select_visible_cols(&mut mctx, 4, 4, 4, grid_w, app.cursor.1);
            assert!(
                cols.iter().any(|c| c.vis_col == 2),
                "grid_w={grid_w}: cursor col 2 missing from selected cols"
            );
        }

        // horizontal_cursor_window must not start on a zero-width combining mark when has_left is true
        let s = "abcdefe\u{0301}ghijklmno";
        for avail_w in 5..=10 {
            let (ws, _we, has_left, _) = horizontal_cursor_window(s, s.len(), avail_w);
            if has_left && ws < s.len() {
                let first_ch = s[ws..].chars().next().unwrap();
                assert_ne!(
                    UnicodeWidthChar::width(first_ch),
                    Some(0),
                    "avail_w={avail_w}: win_start landed on combining mark {first_ch:?}"
                );
            }
        }

        // horizontal_cursor_window counts `\t`, `\n`, `\r` as width 1 matching sanitize_single_line
        let ctrl_s = "a\tb\nc\rd\te\nf";
        let avail_w = 8;
        let (ws, we, has_left, has_right) = horizontal_cursor_window(ctrl_s, ctrl_s.len(), avail_w);
        assert!(has_left);
        assert!(!has_right);
        let sanitized_w = UnicodeWidthStr::width(sanitize_single_line(&ctrl_s[ws..we]).as_ref());
        assert!(
            sanitized_w + usize::from(has_left) < avail_w,
            "sanitized_w={sanitized_w} exceeds avail_w={avail_w}"
        );
    }

    #[test]
    fn whole_row_highlight_only_marks_the_matching_parts_of_cells() {
        let mut app = App::new(
            make_table(b"sample\tscore\tevent\npre_somatic\t1.0\thomozygous_deletion\n"),
            None, None,
        );
        app.show_bars = false;
        for c in "g/soma.*homo".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let mut term = Terminal::new(TestBackend::new(120, 16)).unwrap();
        term.draw(|frame| draw(frame, &app)).unwrap();
        let cells = term.backend().buffer();
        let find = |text: &str| -> (u16, u16) {
            for y in 0..cells.area.height {
                for x in 0..cells.area.width - (text.len() as u16) {
                    if (0..text.len() as u16).map(|dx| cells[(x + dx, y)].symbol()).collect::<String>() == text {
                        return (x, y);
                    }
                }
            }
            panic!("missing text {text}")
        };
        let (left, y) = find("pre_somatic");
        assert!(!cells[(left, y)].modifier.contains(Modifier::UNDERLINED));
        assert!(cells[(left + 4, y)].modifier.contains(Modifier::UNDERLINED));
        let (right, y) = find("homozygous_deletion");
        let theme = theme_for(false);
        assert_eq!(cells[(right, y)].bg, theme.bg_search);
        assert_eq!(cells[(right + 3, y)].bg, theme.bg_search);
        assert_ne!(cells[(right + 4, y)].bg, theme.bg_search);
    }

    #[test]
    fn substitution_preview_reveals_remote_matches_without_moving_the_command_origin() {
        let rows = (0..50)
            .map(|index| vec![if index == 40 { "MATCH".into() } else { "other".into() }])
            .collect();
        let table = crate::table::DataTable::from_owned(Some(vec!["name".into()]), rows, b'\t', None);
        let mut app = App::new(table, None, None);
        for ch in ":%s/MATCH".chars() {
            app.handle_key(crossterm::event::KeyEvent::new(
                crossterm::event::KeyCode::Char(ch), crossterm::event::KeyModifiers::NONE,
            ));
        }
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(80, 12)).unwrap();
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        let frame = terminal.backend().buffer();
        let grid = &frame.content[..80 * 7];
        assert!(grid.iter().any(|cell| cell.symbol() == "M" && cell.bg == theme_for(false).bg_search));
        assert!(terminal.backend().to_string().contains("1 match in 1 row"));
        assert_eq!(app.cursor, (0, 0));
        assert_eq!(app.scroll_offset, (0, 0));
        assert!(app.last_search.is_none());
        assert!(!app.history.can_undo());
        app.handle_key(crossterm::event::KeyEvent::new(
            crossterm::event::KeyCode::Esc, crossterm::event::KeyModifiers::NONE,
        ));
        terminal.draw(|frame| draw(frame, &app)).unwrap();
        assert!(!terminal.backend().to_string().contains("MATCH"));
    }

    #[test]
    fn search_highlights_all_occurrences_and_noh_only_clears_highlights() {
        for input in ["/hit", "g/hit"] {
            let mut app = App::new(
                make_table(b"id\tone\ttwo\nKEEP\tAAhit-hitBB\tCChit-hitDD\nDROP\tother\tvalue\n"),
                None,
                None,
            );
            app.show_bars = false;
            app.handle_key(key('='));
            assert_eq!(app.view().row_indices.len(), 1);
            for ch in input.chars() {
                app.handle_key(key(ch));
            }
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            let mut term = Terminal::new(TestBackend::new(80, 12)).unwrap();
            let assert_highlights = |term: &mut Terminal<TestBackend>, app: &App, enabled| {
                term.draw(|frame| draw(frame, app)).unwrap();
                let theme = theme_for(false);
                let buffer = term.backend().buffer();
                let row = buffer
                    .content
                    .chunks(80)
                    .find(|line| line.iter().any(|cell| cell.symbol() == "h"))
                    .unwrap();
                let text = row.iter().map(|cell| cell.symbol()).collect::<String>();
                let glyph_index = |value| text[..text.find(value).unwrap()].chars().count();
                for word in ["AAhit-hitBB", "CChit-hitDD"] {
                    let offset = glyph_index(word);
                    for (index, cell) in row[offset..offset + word.len()].iter().enumerate() {
                        let is_highlighted = cell.bg == theme.bg_search
                            || cell.modifier.contains(Modifier::UNDERLINED);
                        let is_match = (2..5).contains(&index) || (6..9).contains(&index);
                        assert_eq!(
                            is_highlighted,
                            enabled && is_match,
                            "{input}: {word} at {index}"
                        );
                    }
                }
            };
            assert_highlights(&mut term, &app, true);

            for command in [":noh", ":nohls", ":nohlsearch"] {
                for ch in command.chars() {
                    app.handle_key(key(ch));
                }
                app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
                assert_eq!(&*app.view().row_indices, &[0]);
                assert_eq!(app.view().filter_rules.len(), 1);
                assert_highlights(&mut term, &app, false);
                app.handle_key(key('n'));
                assert_highlights(&mut term, &app, true);
            }

            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            assert_highlights(&mut term, &app, false);
            assert_eq!(app.view().filter_rules.len(), 1);
        }
    }

    #[test]
    fn search_renders_one_input_between_scope_and_history_and_short_scope_picker() {
        let mut app = App::new(make_table(b"a\tb\nalpha\tzeta\n"), None, None);
        app.search_history = vec!["older-term".into(), "newer-term".into()];
        for ch in "/draft".chars() {
            app.handle_key(key(ch));
        }
        let screen = render_to_string(&app, 100, 18);
        let input = screen.find("/draft").unwrap();
        assert_eq!(screen.matches("/draft").count(), 1);
        assert!(screen.find("Scope:").unwrap() < input);
        assert!(input < screen.find("Recent").unwrap());
        assert!(screen.find("newer-term").unwrap() < screen.find("older-term").unwrap());

        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        let compact = render_to_string(&app, 20, 10);
        assert!(compact.contains("Choose: Row"), "{compact}");
        let fallback = render_to_string(&app, 18, 6);
        assert!(fallback.contains("/draft"), "{fallback}");
        assert!(!fallback.contains("Choose:"), "{fallback}");
    }

    #[test]
    fn renders_search_popup_hints_live_match_pill_and_truncated_summary_headers() {
        let t = make_table(b"gene\tstatus\nEGFR\tPASS\nTP53\tFAIL\negfr_dup\tPASS\n");
        let mut app = App::new(t, None, None);

        // Empty search popup shows neutral "Type pattern..." and new footer
        app.handle_key(key('/'));
        let empty_search = render_to_string(&app, 110, 14);
        assert!(
            empty_search.contains("type regex or value…"),
            "empty search popup: {empty_search}"
        );
        assert!(
            empty_search.contains("Ctrl+s:keep"),
            "missing Ctrl+s hint: {empty_search}"
        );
        assert!(
            empty_search.contains("Ctrl+x:exclude"),
            "missing Ctrl+x hint: {empty_search}"
        );

        // Typing & committing search shows `Search /egfr (col)` in Query Bar (once, no duplicate!)
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        for c in "egfr".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let highlighted = render_to_string(&app, 110, 14);
        assert!(
            highlighted.contains("Search /egfr ($gene)"),
            "expected Search /egfr ($gene) in Query Bar: {highlighted}"
        );
        assert_eq!(
            highlighted.matches("/egfr").count(),
            1,
            "/egfr must appear only once: {highlighted}"
        );

        // Esc clears Search /egfr
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        let cleared = render_to_string(&app, 110, 14);
        assert!(
            !cleared.contains("Search /egfr"),
            "Search /egfr should clear on Esc: {cleared}"
        );
    }

    #[test]
    fn renders_wave_f_sort_arrows_col_jump_bookmark_banner_overflow_and_visual_priority() {
        let t = make_table(
            b"col_alpha\tcol_beta\tcol_gamma\tcol_delta\tcol_epsilon\n\
              10\t20\t30\t40\t50\n\
              2\t25\t35\t45\t55\n\
              100\t15\t25\t35\t45\n",
        );
        let mut app = App::new(t, None, None);

        // 1. Sort ascending -> header has `▲` and status has `SORT:col_alpha▲`
        app.handle_key(key('s'));
        let asc_screen = render_to_string(&app, 110, 14);
        assert!(asc_screen.contains("col_alpha ▲"), "asc header: {asc_screen}");
        assert!(asc_screen.contains("SORT:col_alpha▲"), "asc status: {asc_screen}");

        // Sort descending -> header has `▼` and status has `SORT:col_alpha▼`
        app.handle_key(key('S'));
        let desc_screen = render_to_string(&app, 110, 14);
        assert!(desc_screen.contains("col_alpha ▼"), "desc header: {desc_screen}");
        assert!(desc_screen.contains("SORT:col_alpha▼"), "desc status: {desc_screen}");
        app.handle_key(key('S')); // clear sort

        // 2. VisualLine hint takes priority over status_msg, and pending `g` hint takes priority in Visual mode
        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.status_msg = Some("transient status".into());
        let vline_screen = render_to_string(&app, 110, 14);
        assert!(
            vline_screen.contains("[V-LINE 2R]"),
            "visual hint must beat status_msg: {vline_screen}"
        );
        app.handle_key(key('g'));
        let vline_g = render_to_string(&app, 110, 14);
        assert!(
            vline_g.contains("[g]  gg: extend selection to first row"),
            "pending key hint must work in Visual mode: {vline_g}"
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // cancel g
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // exit Visual

        // 3. Bookmark >= 2 rows shows ★2 marked banner when status_msg is None
        app.status_msg = None;
        app.handle_key(key(' '));
        app.handle_key(key('j'));
        app.handle_key(key(' '));
        let bm_screen = render_to_string(&app, 110, 14);
        assert!(
            bm_screen.contains("★2 marked — :cmp compare"),
            "bookmark banner missing: {bm_screen}"
        );

        // 4. `gc` fuzzy column jumper modal renders cleanly
        app.handle_key(key('g'));
        app.handle_key(key('c'));
        let cj_screen = render_to_string(&app, 100, 20);
        assert!(cj_screen.contains("Jump to Column (gc)"), "col jump modal: {cj_screen}");
        assert!(cj_screen.contains("$1 col_alpha"), "col jump items: {cj_screen}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 5. Horizontal overflow markers `›` (right) and `‹` (left) on narrow viewport
        app.handle_key(key('0'));
        let right_ovf = render_to_string(&app, 42, 12);
        let right_hdr = right_ovf.lines().next().unwrap_or("");
        assert!(right_hdr.contains('›'), "expected right overflow › in header: {right_hdr}");

        app.handle_key(key('$'));
        let left_ovf = render_to_string(&app, 42, 12);
        let left_hdr = left_ovf.lines().next().unwrap_or("");
        assert!(left_hdr.contains('‹'), "expected left overflow ‹ in header: {left_hdr}");
    }

    #[test]
    fn renders_wave_g_detail_footer_compare_strip_filter_and_group_badges_and_wrapped_help() {
        let t = make_table(
            b"gene\tdesc\tmaf\nTP53\tsuper_long_description_value_for_compare_strip_test\t0.1\nMTOR\tanother_very_long_description_value_for_compare\t0.5\n",
        );
        let mut app = App::new(t, None, None);

        // 1. RowDetail footer shows copied feedback directly inside the modal
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_key(key('y'));
        let rd_screen = render_to_string(&app, 100, 18);
        assert!(rd_screen.contains("Copied gene"), "expected footer status in RowDetail: {rd_screen}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 2. RowCompare renders ID labels and focused unwrapped 2-line preview strip
        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_key(key('j')); // focus `desc`
        let cmp_screen = render_to_string(&app, 100, 20);
        assert!(cmp_screen.contains("Row #1 (TP53)"), "expected ID label: {cmp_screen}");
        assert!(
            cmp_screen.contains("super_long_description_value_for_compare_strip_test"),
            "expected unwrapped value in focused preview strip: {cmp_screen}"
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 3. FilterModal renders neutral blank hint and AND divider for 2+ enabled rules
        app.handle_key(key('F'));
        let fm_blank = render_to_string(&app, 110, 20);
        assert!(
            fm_blank.contains("Type expression (e.g. $maf > 0.05) — $ for cols, @ for file"),
            "expected neutral blank hint: {fm_blank}"
        );
        for c in "$maf > 0.05".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
        let fm_and = render_to_string(&app, 110, 20);
        assert!(fm_and.contains("AND "), "expected AND divider between rules: {fm_and}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 4. GroupModal renders [1 selected] badge, [x] checkbox, and sort arrow
        crate::tui::ex::execute_ex_command(&mut app, "group gene maf:mean").unwrap();
        app.handle_key(key(' '));
        let grp_screen = render_to_string(&app, 100, 18);
        assert!(grp_screen.contains("[1 selected]"), "expected selected badge: {grp_screen}");
        assert!(grp_screen.contains("[x]"), "expected checkbox: {grp_screen}");
        assert!(grp_screen.contains("Count▼"), "expected sort arrow: {grp_screen}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 5. Help modal wraps long descriptions cleanly on narrow terminal (60 cols)
        app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        let help_narrow = render_to_string(&app, 60, 24);
        assert!(
            help_narrow.contains("numeric count"),
            "expected wrapped help description content: {help_narrow}"
        );
        assert!(
            help_narrow.contains("e.g. 10j)"),
            "expected wrapped continuation text not clipped on 60-col terminal: {help_narrow}"
        );
    }

    #[test]
    fn inspector_bar_shows_live_progressive_filter_trail_and_updates_on_q_u_redo() {
        let t = make_table(
            b"gene\ttype\tmaf\n\
              EGFR\texon\t0.01\n\
              EGFR\tintron\t0.50\n\
              TP53\texon\t0.02\n",
        );
        let mut app = App::new(t, None, None);

        // Unfiltered & no search: Query Bar auto-collapses (no Filter, no Cell for short values)
        let s0 = render_to_string(&app, 110, 14);
        assert!(!s0.contains("Filter ["), "unfiltered: {s0}");
        assert!(s0.contains("Row 1/3  Col 1/3"), "unfiltered symmetric coords: {s0}");

        // Step 1: '=' on EGFR -> Filter [1]: [1] $gene == "EGFR"
        app.handle_key(key('='));
        app.status_msg = None; // simulate next cursor motion clearing transient status_msg
        let s1 = render_to_string(&app, 110, 14);
        assert!(s1.contains("Filter [1]: [1] $gene == \"EGFR\""), "step 1: {s1}");
        assert!(s1.contains("q/Esc:pop filter"), "action bar shows q/Esc:pop filter: {s1}");
        assert!(!s1.contains("F:1"), "status bar must not duplicate F:1: {s1}");

        // Step 2: add :filter $type == "exon" -> Filter [2]: [1] ... › [2] ...
        app.apply_filter_expr("$type == \"exon\"".into()).unwrap();
        let s2 = render_to_string(&app, 110, 14);
        assert!(
            s2.contains("Filter [2]: [1] $gene == \"EGFR\" › [2] $type == \"exon\""),
            "step 2: {s2}"
        );

        // Narrow terminal with 2 filters omits step 1 with "…(1) › [2]"
        let s2_narrow = render_to_string(&app, 45, 14);
        assert!(
            s2_narrow.contains("…(1) › [2] $type == \"exon\""),
            "narrow omitted count: {s2_narrow}"
        );

        // Combined Filter + Search: both appear on Line -3 without duplication, and Esc belongs ONLY to clear search!
        app.handle_key(key('/'));
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        for c in "EGFR".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let s_both = render_to_string(&app, 110, 14);
        assert!(s_both.contains("│  Search /EGFR ($gene)"), "combined query bar: {s_both}");
        assert_eq!(s_both.matches("/EGFR").count(), 1, "no duplicate /EGFR: {s_both}");
        assert!(s_both.contains("Esc:clear search  q:pop filter"), "clear Esc priority: {s_both}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // clear search

        // Pop 1 layer with 'q' -> back to Filter [1]
        app.handle_key(key('q'));
        let s3 = render_to_string(&app, 110, 14);
        assert!(s3.contains("Filter [1]: [1] $gene == \"EGFR\""), "after q: {s3}");
        assert!(!s3.contains("$type == \"exon\""), "popped filter should vanish: {s3}");

        // Undo 'q' with 'u' -> restores Filter [2], then redo with 'U' -> back to Filter [1]
        app.handle_key(key('u'));
        let s4 = render_to_string(&app, 110, 14);
        assert!(s4.contains("Filter [2]:"), "after u: {s4}");
        app.handle_key(key('U'));
        let s5 = render_to_string(&app, 110, 14);
        assert!(s5.contains("Filter [1]:"), "after U redo: {s5}");

        // Pop last filter with 'q' -> Query Bar collapses cleanly
        app.handle_key(key('q'));
        let s6 = render_to_string(&app, 110, 14);
        assert!(!s6.contains("Filter ["), "back to unfiltered: {s6}");
        assert!(s6.contains("Row 1/3  Col 1/3"), "back to unfiltered coords: {s6}");
    }

    #[test]
    fn renders_three_layer_bottom_chrome_edge_cases() {
        let long_desc = "a_very_long_clinical_variant_annotation_exceeding_column_width_12345_extra_padding_to_guarantee_truncation_in_90_col_view";
        let raw = format!(
            "gene\tdesc\tscore\nEGFR\t{long_desc}\t10\nKRAS\tshort\t20\nEGFR\tanother_long_desc\t30\n"
        );
        let table = make_table(raw.as_bytes());
        let mut app = App::new(table, None, None);

        // 1. Narrow terminal widths (30, 40, 50) with 2 filters + search never clip the Search segment.
        app.apply_filter_expr("$gene == \"EGFR\"".into()).unwrap();
        app.apply_filter_expr("$score >= 10".into()).unwrap();
        app.handle_key(key('/'));
        for c in "EGFR".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        for width in [30u16, 40, 50] {
            let rendered = render_to_string(&app, width, 10);
            let query_line = rendered.lines().nth(7).unwrap_or("");
            assert!(
                query_line.contains("/EGFR"),
                "width={width} must keep /EGFR visible on Query Bar, got: {query_line:?}"
            );
        }

        // 2. Tiny terminal height == 4 suppresses Query Bar so at least 1 data row stays visible.
        assert_eq!(chrome_rows_for_height(&app, 4), 3);
        assert_eq!(chrome_rows_for_height(&app, 5), 4);
        let tiny = render_to_string(&app, 80, 4);
        assert!(
            tiny.contains("EGFR"),
            "height=4 must render at least 1 data row: {tiny}"
        );
        assert!(
            !tiny.contains("Filter ["),
            "height=4 must suppress Query Bar: {tiny}"
        );

        // Clear search so we can verify Line -1 priority with an active filter.
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.status_msg = None;

        // 3. With an active filter, truncated cell preview still appears on Line -1 when unwrapped,
        //    and disappears when wrap mode is enabled.
        app.handle_key(key('g'));
        app.handle_key(key('g')); // back to row 1 (which has long_desc)
        app.handle_key(key('l')); // move to "desc" column with long_desc
        let unwrapped = render_to_string(&app, 90, 10);
        assert!(
            unwrapped.contains("Cell [$2 desc]:"),
            "active filter must not hide truncated cell preview: {unwrapped}"
        );
        assert!(
            unwrapped.contains("(Enter:detail)"),
            "truncated cell preview must show Enter:detail hint: {unwrapped}"
        );

        app.handle_key(key('w')); // toggle wrap on
        app.status_msg = None;
        let wrapped = render_to_string(&app, 90, 10);
        assert!(
            !wrapped.contains("Cell [$2 desc]:"),
            "wrap mode must suppress truncated cell preview: {wrapped}"
        );
        app.handle_key(key('w')); // toggle wrap off
        app.status_msg = None;

        // 4. With an active filter, >= 2 bookmarked rows banner still appears on Line -1.
        app.handle_key(key(' ')); // bookmark row 0
        app.handle_key(key('j'));
        app.handle_key(key(' ')); // bookmark row 1
        app.status_msg = None;
        let bm = render_to_string(&app, 100, 10);
        assert!(
            bm.contains("★2 marked"),
            "active filter must not hide bookmark banner: {bm}"
        );

        // 5. Standalone -T in cli_prefix_ops does NOT spawn a fake Filter bar or bogus q/Esc hint.
        let mut view_t = TableView::initial(&make_table(b"a\tb\n1\t2\n"));
        view_t.cli_prefix_ops.push(crate::ops::PipelineOp::Transpose);
        let app_t = App::new(make_table(b"a\tb\n1\t2\n"), None, Some(view_t));
        assert!(
            !has_query_bar(&app_t),
            "standalone -T must not activate Query Bar"
        );
        let st = render_to_string(&app_t, 90, 10);
        assert!(!st.contains("Filter ["), "no Filter bar for -T: {st}");
        assert!(
            !st.contains("q/Esc:pop filter"),
            "no bogus q/Esc:pop filter for -T: {st}"
        );

        // 6. Non-filter cli_prefix_ops (e.g. --head 10) shows on Query Bar, but does NOT advertise bogus q/Esc:pop filter.
        let mut view_head = TableView::initial(&make_table(b"a\tb\n1\t2\n"));
        view_head.cli_prefix_ops.push(crate::ops::PipelineOp::Head(10));
        let app_head = App::new(make_table(b"a\tb\n1\t2\n"), None, Some(view_head));
        let sh = render_to_string(&app_head, 90, 10);
        assert!(
            sh.contains("head(10)"),
            "head prefix op shown on Query Bar: {sh}"
        );
        assert!(
            !sh.contains("q/Esc:pop filter"),
            "prefix-only op must not advertise bogus q/Esc:pop filter: {sh}"
        );
    }

    #[test]
    fn command_footer_distinguishes_list_and_inline_suggestion() {
        let draft = || {
            let table = make_table(b"id\tattributes\n1\ttag=a;Parent=G1;transcript_id=T1\n");
            let mut app = App::new(table, None, None);
            for ch in "l:unpack a".chars() {
                app.handle_key(key(ch));
            }
            app
        };
        let mut app = draft();
        let screen = render_to_string(&app, 100, 18);
        assert!(screen.contains(":unpack attributes:"), "{screen}");
        assert!(screen.contains("Tab candidate  ^E accept suggestion"), "{screen}");
        for (width, height) in [(24, 12), (32, 7), (80, 7)] {
            let small = render_to_string(&app, width, height);
            assert!(small.contains("^E accept"), "{width}x{height}: {small}");
        }
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(&app.mode, Mode::Command(cmd) if cmd.input == "unpack tag"), "{:?}", app.mode);
        let cycling = render_to_string(&app, 100, 18);
        assert!(cycling.contains("Tab cycle") && !cycling.contains("^E"), "{cycling}");

        let mut app = draft();
        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        assert!(matches!(&app.mode, Mode::Command(cmd) if cmd.input == "unpack attributes:"));
        assert!(!app.history.can_undo());

        let mut app = draft();
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        let selected = render_to_string(&app, 100, 18);
        assert!(selected.contains("Tab/Enter insert") && !selected.contains("^E"), "{selected}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(render_to_string(&app, 100, 18).contains("^E accept suggestion"));
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert!(!render_to_string(&app, 100, 18).contains("^E"));
    }

    #[test]
    fn command_footer_only_advertises_a_rendered_suggestion_and_emphasizes_keys() {
        let mut app = App::new(make_table(b"id\n1\n"), None, None);
        app.record_command_history("filter $id == 1234567890123456789");
        for ch in ":fil".chars() {
            app.handle_key(key(ch));
        }
        for mono in [false, true] {
            app.mono_theme = mono;
            let mut terminal = Terminal::new(TestBackend::new(80, 14)).unwrap();
            terminal.draw(|f| draw(f, &app)).unwrap();
            let buf = terminal.backend().buffer();
            let row = buf.content().chunks(80).find(|row| {
                row.iter().map(|c| c.symbol()).collect::<String>().contains("Tab/^E accept suggestion")
            }).expect("history can be accepted by either key");
            let key = row.iter().position(|cell| cell.symbol() == "^").unwrap();
            assert!(row[key].modifier.contains(Modifier::BOLD));
            assert!(!row[key + 3].modifier.contains(Modifier::BOLD));
            if !mono {
                assert_ne!(row[key].fg, row[key + 3].fg);
            }
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert!(!render_to_string(&app, 80, 14).contains("^E"));

        // A single remaining cell cannot show a meaningful suggestion.
        let prefix = "abcdefghijklmnopqrstuv";
        app.record_command_history(&format!("{prefix}more"));
        app.mode = Mode::Command(crate::tui::CommandState {
            input: prefix.into(),
            cursor: prefix.len(),
            ..Default::default()
        });
        assert!(render_to_string(&app, 80, 14).contains("^E accept suggestion"));
        assert!(!render_to_string(&app, 24, 14).contains("^E"));
    }

    #[test]
    fn renders_command_ghost_autosuggestion_recent_palette_and_ctrl_r_history_modal() {
        let mut app = App::new(
            make_table(b"gene\tmaf\nTP53\t0.01\nEGFR\t0.20\n"),
            None,
            None,
        );
        app.record_command_history("filter $gene == \"EGFR\"");
        app.record_command_history("sort -k maf:n");

        // 1. Empty ':' palette surfaces Recent history entries at top.
        app.handle_key(key(':'));
        let s_empty = render_to_string(&app, 90, 14);
        assert!(
            s_empty.contains("↺ :sort -k maf:n") && s_empty.contains("(recent)"),
            "empty palette must show recent commands: {s_empty}"
        );

        // 2. Typing prefix renders Fish-style inline ghost text on Line -1.
        for c in "fil".chars() {
            app.handle_key(key(c));
        }
        let s_ghost = render_to_string(&app, 90, 14);
        assert!(
            s_ghost.contains(":filter $gene == \"EGFR\""),
            "ghost autosuggestion suffix must appear inline on prompt line: {s_ghost}"
        );

        // 3. Ctrl+r switches status badge to HISTORY, prompt to (history):, and popup to Command History.
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        for c in "egfr".chars() {
            app.handle_key(key(c));
        }
        let s_hist = render_to_string(&app, 90, 14);
        assert!(s_hist.contains("HISTORY"), "HISTORY mode badge: {s_hist}");
        assert!(
            s_hist.contains("Command History (1/2)"),
            "history modal header count: {s_hist}"
        );
        assert!(
            s_hist.contains("(history): egfr"),
            "history prompt line: {s_hist}"
        );
        assert!(
            s_hist.contains("Tab/Enter fill"),
            "honest fill-first footer hint: {s_hist}"
        );
    }

    #[test]
    fn ux01_through_ux12_adversarial_fixes_verified() {
        // UX01: manual row hides (dd) cause :cli to refuse instead of returning non-equivalent CLI.
        let mut app1 = App::new(make_table(b"gene\tscore\nA\t10\nB\t20\n"), None, None);
        app1.handle_key(key('d'));
        app1.handle_key(key('d'));
        assert_eq!(app1.view().row_indices.len(), 1);
        assert!(app1.view().has_manual_row_hides);
        let cli_err = ex::execute_ex_command(&mut app1, "cli").unwrap_err();
        assert!(
            cli_err.contains("manually removed rows"),
            "UX01 must refuse :cli after dd: {cli_err}"
        );
        // Undo restores has_manual_row_hides=false so :cli succeeds again.
        app1.handle_key(key('u'));
        assert!(!app1.view().has_manual_row_hides);
        ex::execute_ex_command(&mut app1, "cli").unwrap();

        // UX02: hiding active search source column blocks BOTH n jump and g= filter consistently.
        let mut app2 = App::new(
            make_table(b"gene\tnote\nA\tother\nB\tA\n"),
            None,
            None,
        );
        app2.handle_key(key('/'));
        app2.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        app2.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app2.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app2.handle_key(key('A'));
        app2.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app2.handle_key(key('-')); // hide 'gene'
        app2.handle_key(key('n'));
        assert!(
            app2.status_msg
                .as_deref()
                .is_some_and(|m| m.contains("hidden")),
            "UX02 n must report hidden search column: {:?}",
            app2.status_msg
        );
        app2.handle_key(key('g'));
        app2.handle_key(key('='));
        assert_eq!(
            app2.view().row_indices.len(),
            2,
            "UX02 g= must not filter on hidden source column"
        );
        let s2 = render_to_string(&app2, 80, 12);
        assert!(
            s2.contains("$gene hidden"),
            "UX02 Query Bar must show hidden column identity: {s2}"
        );

        // UX03: CutModal open + no-edit Enter AND pane-switching `C -> Esc -> i -> Enter` preserve duplicates [0, 0, 1].
        let mut app3 = App::new(make_table(b"a\tb\n1\t2\n"), None, None);
        ex::execute_ex_command(&mut app3, "cut -f 1,1,2").unwrap();
        assert_eq!(app3.view().col_order, vec![0, 0, 1]);
        app3.handle_key(key('C'));
        app3.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // ChipPicker -> Checklist
        app3.handle_key(key('i')); // Checklist -> ChipPicker (no edits!)
        app3.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            app3.view().col_order,
            vec![0, 0, 1],
            "UX03 C -> Esc -> i -> Enter must preserve duplicate cols"
        );

        // UX04: Modals show modal-accurate Line -1 prompt (never main-table F1:help / Enter:view).
        app3.handle_key(key('F'));
        let sf = render_to_string(&app3, 80, 20);
        assert!(sf.contains("[FILTER"), "UX04 Filter modal Line -1: {sf}");
        assert!(!sf.contains("Enter:view"), "UX04 no stale Enter:view: {sf}");
        assert!(sf.contains("Enter/^s:apply"), "UX04 Filter footer Enter visible: {sf}");
        // When `$` opens autocomplete in FilterModal, local footer and rule hint must align with
        // autocomplete actions (no conflicting `Enter/^s:apply`, `Enter: apply`, or `Esc:Normal`).
        app3.handle_key(key('$'));
        let sf_ac = render_to_string(&app3, 80, 20);
        assert!(
            sf_ac.contains("Esc:close list")
                && !sf_ac.contains("Enter/^s:apply")
                && !sf_ac.contains("Enter: apply")
                && !sf_ac.contains("Esc:Normal"),
            "UX04 Filter autocomplete hints must match active list: {sf_ac}"
        );
        app3.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // close autocomplete
        app3.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // Insert -> Normal
        app3.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // close FilterModal

        // UX04: CutModal ChipPicker with non-empty query shows Esc:clear query (not Esc:list).
        app3.handle_key(key('C'));
        app3.handle_key(key('a'));
        let sc_q = render_to_string(&app3, 90, 20);
        assert!(
            sc_q.contains("Esc:clear query") && !sc_q.contains("Esc:list"),
            "UX04 Cut ChipPicker non-empty query must show Esc:clear query: {sc_q}"
        );
        app3.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // clear query
        app3.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // ChipPicker -> Checklist
        app3.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // close CutModal

        // UX01: 31-digit pure numeric sheet name & "?" emit unambiguous 1-based `--sheet <idx>`.
        for special_name in ["1234567890123456789012345678901", "?"] {
            let mut app_s = App::new(
                make_table(b"a\tb\n1\t2\n"),
                Some(std::path::PathBuf::from("num.xlsx")),
                None,
            );
            app_s.excel_meta = Some(crate::excel::ExcelWorkbookMeta {
                path: std::path::PathBuf::from("num.xlsx"),
                sheets: vec!["Sheet1".to_string(), special_name.to_string()],
                active_index: 1,
                has_header: true,
            });
            ex::execute_ex_command(&mut app_s, "cli").unwrap();
            let yanked = app_s.last_yanked.as_deref().unwrap_or("");
            assert!(
                yanked.contains("--sheet 2") && !yanked.contains(special_name),
                "UX01 special sheet name `{special_name}` must emit --sheet 2, got: {yanked}"
            );
        }

        // UX05: Failed :command stays in Command mode with draft intact and inline error.
        app3.handle_key(key(':'));
        for c in "filter $a >".chars() {
            app3.handle_key(key(c));
        }
        app3.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(app3.mode, Mode::Command(ref c) if c.input == "filter $a >" && c.last_error.is_some()),
            "UX05 failed :command must preserve draft in Command mode"
        );
        let serr = render_to_string(&app3, 80, 16);
        assert!(serr.contains("✗ "), "UX05 inline error banner: {serr}");
        app3.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // UX06: Fixed prefix ops are clearly distinguished from editable filter rules on :clear and q.
        let mut view6 = TableView::initial(&make_table(b"a\tb\n1\t2\n"));
        view6.cli_prefix_ops.push(crate::ops::PipelineOp::Head(10));
        let mut app6 = App::new(make_table(b"a\tb\n1\t2\n"), None, Some(view6));
        app6.handle_key(key('q'));
        assert!(
            app6.status_msg
                .as_deref()
                .is_some_and(|m| m.contains("fixed prefix")),
            "UX06 q must explain fixed prefix: {:?}",
            app6.status_msg
        );
        ex::execute_ex_command(&mut app6, "clear").unwrap();
        assert!(
            app6.status_msg
                .as_deref()
                .is_some_and(|m| m.contains("fixed prefix")),
            "UX06 :clear must explain fixed prefix: {:?}",
            app6.status_msg
        );
        let s6 = render_to_string(&app6, 80, 12);
        assert!(s6.contains("[fixed] head(10)"), "UX06 Query Bar tags [fixed]: {s6}");

        // UX07: Filtered bookmarks show visible/total count and clear :cmp error.
        let mut app7 = App::new(make_table(b"gene\nA\nB\n"), None, None);
        app7.handle_key(key(' '));
        app7.handle_key(key('j'));
        app7.handle_key(key(' '));
        app7.apply_filter_expr("$gene == \"A\"".to_string()).unwrap();
        app7.status_msg = None;
        let s7 = render_to_string(&app7, 100, 12);
        assert!(
            s7.contains("★1/2 visible marked"),
            "UX07 bookmark banner must show vis/total: {s7}"
        );
        let cmp_err = ex::execute_ex_command(&mut app7, "cmp").unwrap_err();
        assert!(
            cmp_err.contains("1 of 2"),
            "UX07 :cmp error must explain filtered bookmarks: {cmp_err}"
        );

        // UX08: Clipboard result helper distinguishes NativeCopied / Osc52Sent / Failed.
        assert_eq!(
            ex::resolve_clipboard_result(false, false),
            ex::ClipboardResult::Failed
        );
        assert_eq!(
            ex::resolve_clipboard_result(false, true),
            ex::ClipboardResult::Osc52Sent
        );
        let fail_msg = ex::format_clipboard_status(ex::ClipboardResult::Failed, "cell");
        assert!(
            !fail_msg.starts_with("Copied ") && fail_msg.contains("failed"),
            "UX08 failed copy must not claim Copied: {fail_msg}"
        );

        // UX10: RowDetail J/K scrolls inside super-long field to reach tail sentinel, clamps
        //       past-bottom J presses so a single K immediately scrolls back up, and resets on Ctrl+d/u.
        let huge = format!("{}TAIL_MARKER_999", "x".repeat(2500));
        let raw10 = format!("id\tlong_col\tother\n1\t{huge}\tok\n");
        let mut app10 = App::new(make_table(raw10.as_bytes()), None, None);
        app10.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app10.handle_key(key('j')); // focus long_col
        let _ = render_to_string(&app10, 80, 20); // populate last_max_value_scroll
        for _ in 0..50 {
            app10.handle_key(key('J'));
        }
        let s10 = render_to_string(&app10, 80, 20);
        assert!(
            s10.contains("TAIL_MARKER_999"),
            "UX10 J scrolling in RowDetail must reach tail of long field: {s10}"
        );
        // Single K after 50 J's must immediately move value_scroll back (no dead offset accumulated).
        let before_k = match &app10.mode {
            Mode::RowDetail(d) => d.value_scroll,
            _ => unreachable!(),
        };
        app10.handle_key(key('K'));
        let after_k = match &app10.mode {
            Mode::RowDetail(d) => d.value_scroll,
            _ => unreachable!(),
        };
        assert!(
            after_k < before_k,
            "UX10 K must respond immediately after hitting bottom ({after_k} < {before_k})"
        );
        // Paging to another field with Ctrl+d resets value_scroll to 0.
        app10.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL));
        assert!(matches!(app10.mode, Mode::RowDetail(ref d) if d.value_scroll == 0));

        // Searching to another field via `/other` + Enter also resets value_scroll to 0,
        // while searching that stays on the same field preserves value_scroll.
        app10.handle_key(key('k')); // back to long_col
        let _ = render_to_string(&app10, 80, 20);
        for _ in 0..10 {
            app10.handle_key(key('J'));
        }
        let scrolled = match &app10.mode {
            Mode::RowDetail(d) => d.value_scroll,
            _ => unreachable!(),
        };
        assert!(scrolled > 0, "UX10 precondition: scrolled > 0");
        app10.handle_key(key('/'));
        for c in "long_col".chars() {
            app10.handle_key(key(c));
        }
        app10.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(app10.mode, Mode::RowDetail(ref d) if d.value_scroll == scrolled),
            "UX10 same-field search must preserve value_scroll"
        );
        app10.handle_key(key('/'));
        for c in "other".chars() {
            app10.handle_key(key(c));
        }
        app10.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(app10.mode, Mode::RowDetail(ref d) if d.cursor == 2 && d.value_scroll == 0),
            "UX10 field-switching search must reset value_scroll to 0"
        );

        // UX11: CutModal with very long column name + long query keeps insertion cursor `█` visible.
        let long_hdr = "very_long_genomic_annotation_column_name_exceeding_fifty_chars_0123456789";
        let raw11 = format!("{long_hdr}\tb\n1\t2\n");
        let mut app11 = App::new(make_table(raw11.as_bytes()), None, None);
        app11.handle_key(key('C'));
        for c in "abcdefghijklmnopqrstuvwxyz0123456789".chars() {
            app11.handle_key(key(c));
        }
        let s11 = render_to_string(&app11, 60, 16);
        assert!(
            s11.contains('█'),
            "UX11 CutModal cursor must stay visible on 60x16 with long col + long query: {s11}"
        );

        // UX12: Narrow 60x16 Group modal keeps sorted 3rd agg column AND direction arrow visible even with long metric names.
        let mut app12 = App::new(
            make_table(
                b"gene\tscore\tdepth\tvery_long_quality\nTP53\t10\t100\t99\nEGFR\t20\t200\t88\n",
            ),
            None,
            None,
        );
        ex::execute_ex_command(
            &mut app12,
            "group gene score:max,depth:mean,very_long_quality:max",
        )
        .unwrap();
        // Cycle sort to 3rd agg column (very_long_quality:max): Group -> Count -> Agg(0) -> Agg(1) -> Agg(2)
        for _ in 0..4 {
            app12.handle_key(key('s'));
        }
        let s12 = render_to_string(&app12, 60, 16);
        assert!(
            s12.contains("very_long") && (s12.contains('▼') || s12.contains('▲')),
            "UX12 60x16 Group modal must keep sorted long metric AND sort arrow visible: {s12}"
        );
    }

    #[test]
    fn modal_lists_move_highlight_immediately_on_k_from_bottom() {
        // Regression: modal key handlers used the main-table viewport height (larger than the
        // modal list), so after `G`, pressing `k` kept the highlight pinned to the last row for
        // several presses while the list scrolled underneath.
        let mut raw = String::from("gene\tscore\n");
        for i in 0..80 {
            raw.push_str(&format!("g{i:02}\t{i}\n"));
        }
        let mut app = App::new(make_table(raw.as_bytes()), None, None);
        app.viewport_rows = 40;

        let cursor_line_idx = |out: &str| -> (usize, usize) {
            let rows: Vec<&str> = out.lines().filter(|l| l.contains("[ ]") || l.contains("[x]")).collect();
            let pos = rows.iter().position(|l| l.contains("> [")).expect("cursor row");
            (pos, rows.len())
        };

        // SummaryModal (K)
        app.handle_key(key('K'));
        let _ = render_to_string(&app, 100, 30);
        app.handle_key(key('G'));
        let out = render_to_string(&app, 100, 30);
        let (pos_bottom, total) = cursor_line_idx(&out);
        assert_eq!(pos_bottom, total - 1, "G puts highlight on last visible row: {out}");
        app.handle_key(key('k'));
        let out = render_to_string(&app, 100, 30);
        let (pos_after, _) = cursor_line_idx(&out);
        assert_eq!(pos_after, total - 2, "single k must move highlight up one row: {out}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // GroupModal (:group)
        ex::execute_ex_command(&mut app, "group gene").unwrap();
        let _ = render_to_string(&app, 100, 30);
        app.handle_key(key('G'));
        let out = render_to_string(&app, 100, 30);
        let (pos_bottom, total) = cursor_line_idx(&out);
        assert_eq!(pos_bottom, total - 1, "group G: {out}");
        app.handle_key(key('k'));
        let out = render_to_string(&app, 100, 30);
        let (pos_after, _) = cursor_line_idx(&out);
        assert_eq!(pos_after, total - 2, "group single k must move highlight: {out}");
    }

    #[test]
    fn renders_live_ex_arg_drawer_filter_hints_and_modal_search_match_counts() {
        let gff = b"seqid\ttype\tattributes\nchr7\tgene\tID=gene-EGFR;gene=EGFR;gene_biotype=protein_coding\nchr2\tgene\tID=gene-ALK;gene=ALK;gene_biotype=protein_coding\n";
        let mut app = App::new(make_table(gff), None, None);

        // 1. Live Ex Argument Drawer while typing `:unpack +attributes:`
        app.handle_key(key(':'));
        for c in "unpack +attributes:".chars() {
            app.handle_key(key(c));
        }
        let unpack_out = render_to_string(&app, 100, 22);
        assert!(
            unpack_out.contains("Unpack KV Keys") && unpack_out.contains("attributes"),
            "missing unpack drawer header: {unpack_out}"
        );
        assert!(
            unpack_out.contains("gene") && unpack_out.contains("EGFR"),
            "missing live KV keys & samples in drawer: {unpack_out}"
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 2. FilterModal always-on live Operators popup & contextual hint after `$attributes `
        app.handle_key(key('F'));
        for c in "$attributes ".chars() {
            app.handle_key(key(c));
        }
        let fm_hint = render_to_string(&app, 110, 22);
        assert!(
            fm_hint.contains("Hint: pick operator")
                && fm_hint.contains("Filter Operators")
                && fm_hint.contains("contains @file"),
            "expected always-on live operator hint & popup in FilterModal: {fm_hint}"
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // close popup
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // Normal
        app.handle_key(key('q')); // close FilterModal

        // 3. RowDetail `/` search bar shows live `[match/total]` count + hints
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_key(key('/'));
        for c in "EGFR".chars() {
            app.handle_key(key(c));
        }
        let detail_search = render_to_string(&app, 100, 20);
        assert!(
            detail_search.contains("/EGFR") && detail_search.contains("[") && detail_search.contains("Enter:jump"),
            "expected live match count & key hint in RowDetail search bar: {detail_search}"
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // exit search
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // close RowDetail

        // 4. R1 UX checks: count prefix hint, CutModal Visual footer, HelpModal active-filter prompt line
        app.handle_key(key('5'));
        let count_out = render_to_string(&app, 100, 14);
        assert!(count_out.contains("[count: 5]"), "missing count hint: {count_out}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        app.handle_key(key('C'));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // Checklist
        app.handle_key(key('V'));
        app.handle_key(key('j'));
        let cut_vis = render_to_string(&app, 110, 20);
        assert!(cut_vis.contains("[VISUAL 2 cols]"), "missing CutModal Visual footer: {cut_vis}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // exit Visual
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // close CutModal

        app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        app.handle_key(key('/'));
        for c in "unpack".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let help_filt = render_to_string(&app, 110, 20);
        assert!(
            help_filt.contains("[HELP FILTER] Esc:clear filter"),
            "missing Help active-filter prompt hint: {help_filt}"
        );
    }

    #[test]
    fn renders_unpacked_col_provenance_and_dimmed_at_source_in_cut_detail_and_header() {
        let gff = b"seqid\ttype\tattributes\nchr7\tmRNA\tgene=EGFR;type=tx\nchr2\texon\tgene=ALK;type=ex\n";
        let mut app = App::new(make_table(gff), None, None);
        crate::tui::ex::execute_ex_command(&mut app, "unpack +attributes:gene,type").unwrap();
        let theme = theme_for(app.light_theme);

        // 1. Main table header: bare `gene` has NO `@attributes`; conflict `type@attributes` shows
        //    `type` in column color and `@attributes` in muted gray!
        let mut term = Terminal::new(TestBackend::new(110, 10)).unwrap();
        term.draw(|f| draw(f, &app)).unwrap();
        let buf = term.backend().buffer();
        let mut hdr_row = String::new();
        let mut at_fg = None;
        for x in 0..buf.area.width {
            let sym = buf[(x, 0)].symbol();
            hdr_row.push_str(sym);
            if sym == "@" {
                at_fg = Some(buf[(x, 0)].fg);
            }
        }
        assert!(
            hdr_row.contains("gene")
                && !hdr_row.contains("gene@attributes")
                && hdr_row.contains("type@attributes"),
            "unexpected main header: {hdr_row}"
        );
        assert_eq!(
            at_fg,
            Some(theme.fg_muted),
            "expected `@attributes` in conflict header to use fg_muted"
        );

        // 2. CutModal ChipPicker & Checklist show `gene@attributes` and `type@attributes`
        //    (no double `@attributes@attributes`) with muted `@`!
        app.handle_key(key('C'));
        let cut_chip = render_to_string(&app, 110, 20);
        assert!(
            cut_chip.contains("gene@attributes")
                && cut_chip.contains("type@attributes")
                && !cut_chip.contains("type@attributes@attributes"),
            "CutModal ChipPicker provenance mismatch: {cut_chip}"
        );
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // Checklist
        let mut term_cl = Terminal::new(TestBackend::new(110, 20)).unwrap();
        term_cl.draw(|f| draw(f, &app)).unwrap();
        let buf_cl = term_cl.backend().buffer();
        let mut found_muted_at = false;
        let mut cl_text = String::new();
        for y in 0..buf_cl.area.height {
            for x in 0..buf_cl.area.width {
                let c = &buf_cl[(x, y)];
                cl_text.push_str(c.symbol());
                if c.symbol() == "@" && c.fg == theme.fg_muted {
                    found_muted_at = true;
                }
            }
            cl_text.push('\n');
        }
        assert!(
            cl_text.contains("gene@attributes")
                && cl_text.contains("type@attributes")
                && !cl_text.contains("type@attributes@attributes"),
            "CutModal Checklist provenance mismatch: {cl_text}"
        );
        assert!(found_muted_at, "expected muted `@` in CutModal Checklist");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // close CutModal

        // 3. RowDetail shows `gene@attributes` and `type@attributes` with muted `@`!
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let detail_out = render_to_string(&app, 110, 20);
        assert!(
            detail_out.contains("gene@attributes")
                && detail_out.contains("type@attributes")
                && !detail_out.contains("type@attributes@attributes"),
            "RowDetail provenance mismatch: {detail_out}"
        );
    }

    #[test]
    fn meta_banner_header_and_data_gutters_align_pixel_for_pixel() {
        let vcf = DataTable::from_path(
            std::path::Path::new("examples/synthetic-variants.example.vcf"),
            LoadOptions::default(),
        )
        .unwrap();
        let mut app = App::new(
            vcf,
            Some(std::path::PathBuf::from("synthetic-variants.example.vcf")),
            None,
        );

        for show_nums in [true, false] {
            app.show_line_numbers = show_nums;
            app.table_focus = TableFocus::Data;
            let frame = render_to_string(&app, 120, 14);
            let lines: Vec<&str> = frame.lines().collect();
            let bar_col = |line: &str| {
                line.chars()
                    .take_while(|&c| c != '│')
                    .map(|c| c.width().unwrap_or(0))
                    .sum::<usize>()
            };
            let b0 = bar_col(lines[0]);
            let b1 = bar_col(lines[1]);
            let b2 = bar_col(lines[2]);
            assert_eq!(
                b0, b1,
                "meta banner bar must align with header bar (show_nums={show_nums}):\n{}\n{}",
                lines[0], lines[1]
            );
            assert_eq!(
                b1, b2,
                "header bar must align with data row bar (show_nums={show_nums}):\n{}\n{}",
                lines[1], lines[2]
            );
            assert!(
                lines[0].contains("│ 9 metadata lines"),
                "meta banner should start cleanly after aligned gutter bar: {}",
                lines[0]
            );
        }

        // Verify Header focus and MetaBanner focus indicators & prompt hints.
        app.show_line_numbers = true;
        app.table_focus = TableFocus::Header;
        let hdr_frame = render_to_string(&app, 120, 14);
        let hdr_lines: Vec<&str> = hdr_frame.lines().collect();
        assert!(hdr_lines[1].starts_with(">  # │"), "got: {}", hdr_lines[1]);
        assert!(
            hdr_frame.contains("[HEADER: CHROM]") && hdr_frame.contains("Enter:summary"),
            "missing header prompt hint:\n{hdr_frame}"
        );

        app.table_focus = TableFocus::MetaBanner;
        let meta_frame = render_to_string(&app, 120, 14);
        let meta_lines: Vec<&str> = meta_frame.lines().collect();
        assert!(meta_lines[0].starts_with("> ## │"), "got: {}", meta_lines[0]);
        assert!(
            meta_frame.contains("[FILE METADATA]") && meta_frame.contains("Enter:inspect/edit lines"),
            "missing meta banner prompt hint:\n{meta_frame}"
        );

        // R1-B MEDIUM-3 & MEDIUM-6: MetaDetail renders its own `[META]` prompt hint (no Normal
        // leak) and renders cleanly even on a narrow 18-col terminal without panicking/clipping!
        app.open_meta_detail();
        let modal_frame = render_to_string(&app, 110, 16);
        assert!(
            modal_frame.contains("[META] Esc/q:close"),
            "MetaDetail must render dedicated prompt hint:\n{modal_frame}"
        );
        let narrow_modal = render_to_string(&app, 18, 12);
        assert!(narrow_modal.contains("│"));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // R1-B MEDIUM-5: Focused Header right-overflow marker `›` carries `bg_cursorline`!
        app.table_focus = TableFocus::Header;
        let theme = theme_for(app.light_theme);
        let mut term = Terminal::new(TestBackend::new(40, 12)).unwrap();
        term.draw(|f| draw(f, &app)).unwrap();
        let buf = term.backend().buffer();
        // Header row is y=1 (y=0 is meta banner). Rightmost cell is x=39.
        let right_cell = &buf[(39, 1)];
        assert_eq!(right_cell.symbol(), "›");
        assert_eq!(
            right_cell.bg, theme.bg_cursorline,
            "right overflow › on focused Header must keep bg_cursorline"
        );

        // R2-B LOW-3: `draw` updates `last_term_h` even on `< 4`-row tiny frames.
        let mut tiny = Terminal::new(TestBackend::new(40, 3)).unwrap();
        tiny.draw(|f| draw(f, &app)).unwrap();
        assert_eq!(app.last_term_h.get(), 3);
        assert!(!app.has_visible_meta_banner());

        // R2-B MEDIUM-1: Short `#` key in MetaDetail keeps >= 6-col key width on wide terminals
        // so continuation `[sub/total J/K]` hints are not collapsed to `"…"`.
        let long_cmt = format!("# {}\ngene\tscore\nTP53\t10\n", "alpha ".repeat(40));
        let t_cmt =
            DataTable::from_reader(long_cmt.as_bytes(), false, LoadOptions::default()).unwrap();
        let mut app_cmt = App::new(t_cmt, None, None);
        app_cmt.open_meta_detail();
        let wide_meta = render_to_string(&app_cmt, 80, 10);
        assert!(
            wide_meta.contains("> #      │"),
            "short `#` key should keep 6-col width on wide terminal:\n{wide_meta}"
        );
    }

    #[test]
    fn promoting_a_data_row_shows_one_column_header_and_labels_earlier_rows_as_metadata() {
        let mut app = App::new(
            make_table(b"## batch\nOLD_HEADER\told_units\nintro\tplaceholder\nNEW_HEADER\tnew_units\nFIRST_DATA\t123\n"),
            None,
            None,
        );
        app.handle_key(key('j'));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));

        let screen = render_to_string(&app, 100, 14);
        let lines: Vec<_> = screen.lines().collect();
        assert!(lines[0].contains("3 metadata lines"), "{screen}");
        assert!(lines[0].contains("OLD_HEADER") && lines[0].contains("intro"), "{screen}");
        assert!(lines[1].contains("NEW_HEADER") && !lines[1].contains("OLD_HEADER"));
        assert!(lines[2].contains("FIRST_DATA"));
        assert_eq!(app.table.meta_lines(), ["## batch", "OLD_HEADER\told_units", "intro\tplaceholder"]);
        assert_eq!(app.view().row_indices.as_ref(), &[0]);

        let mut exported = Vec::new();
        crate::writer::write_delimited(
            &mut exported,
            &app.table,
            app.view(),
            crate::writer::ExportScope::AllVisible,
            b'\t',
        )
        .unwrap();
        assert_eq!(exported, b"NEW_HEADER\tnew_units\nFIRST_DATA\t123\n");

        assert!(app.open_meta_detail());
        let inspector = render_to_string(&app, 100, 14);
        assert!(inspector.contains("File metadata — 3 lines"), "{inspector}");
        assert!(inspector.contains("OLD_HEADER"), "{inspector}");
    }

    #[test]
    fn row_role_guard_preserves_removed_records_and_undo() {
        let source = b"## note\nid\tgroup\nR1\tA\nR2\tB\nR3\tA\n";
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        let dir = tempfile::tempdir().unwrap();
        for (keys, tabs, write) in [("dd", 1, "w"), ("Vd", 2, "wq")] {
            let mut app = App::new(make_table(source), None, None);
            for c in keys.chars() {
                app.handle_key(key(c));
            }
            let history = app.history.step_position();
            app.handle_key(enter);
            for _ in 0..tabs {
                app.handle_key(tab);
            }
            app.handle_key(enter);
            assert!(matches!(app.mode, Mode::RowDetail(_)));
            let screen = render_to_string(&app, 100, 20);
            assert!(screen.contains("removed records"), "{screen}");
            assert_eq!(app.history.step_position(), history);
            app.handle_key(key('q'));
            let out = dir.path().join(format!("{keys}.tsv"));
            ex::execute_ex_command(&mut app, &format!("{write} {}", out.display())).unwrap();
            assert_eq!(
                std::fs::read_to_string(out).unwrap(),
                "## note\nid\tgroup\nR2\tB\nR3\tA\n"
            );
            app.handle_key(key('u'));
            assert_eq!(app.view().row_indices.as_ref(), &[0, 1, 2]);
        }

        // R3 falls exactly at the new start of data. Its removal must survive.
        let mut app = App::new(make_table(source), None, None);
        for c in "jjdd".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter);
        app.handle_key(tab);
        app.handle_key(enter);
        assert_eq!(app.table.col_name(0), Some("R2"));
        assert!(app.view().row_indices.is_empty());
        assert!(app.view().removed_records.contains(&0));
    }

    #[test]
    fn row_role_preview_and_detail_distinguish_hidden_fields_and_records() {
        let source = b"id\tgroup\tstatus\tscore\nR1\tA\tdone\t10\nR2\tB\tnew\t20\nR3\tB\tnew\t30\n";
        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        let mut app = App::new(make_table(source), None, None);
        ex::execute_ex_command(&mut app, "filter $group == B").unwrap();
        ex::execute_ex_command(&mut app, "cut score,id").unwrap();
        app.handle_key(enter);
        let detail = render_to_string(&app, 116, 20);
        assert!(detail.contains("2/4 fields visible"), "{detail}");
        assert!(detail.contains("[hidden] group"), "{detail}");
        assert!(detail.contains("[hidden] status"), "{detail}");
        assert!(!detail.contains("[hidden] id"));
        app.handle_key(tab);
        let preview = render_to_string(&app, 116, 20);
        assert!(preview.contains("1 filtered"), "{preview}");
        assert!(preview.contains("2 hidden"), "{preview}");
        assert!(preview.contains("group, status"), "{preview}");
        let narrow = render_to_string(&app, 44, 16);
        assert!(narrow.contains("Metadata includes hidden data"), "{narrow}");
        assert!(narrow.contains("~ group"), "{narrow}");
        app.handle_key(key('q'));
        app.handle_key(key('k'));
        app.handle_key(enter);
        app.handle_key(tab);
        app.handle_key(tab);
        let preview = render_to_string(&app, 116, 20);
        assert!(preview.contains("2 hidden"), "{preview}");
        assert!(!preview.contains("1 filtered"));
    }

    #[test]
    fn row_role_preview_skips_trailing_fields_absent_from_the_new_metadata() {
        let source = b"id\tgroup\nR1\tA\nR2\tB\textra\nR3\tB\tvalue\n";
        let mut app = App::new(make_table(source), None, None);
        ex::execute_ex_command(&mut app, "cut id").unwrap();
        app.handle_key(key('j'));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
        app.handle_key(tab); // R2 is the new header, only R1 and the old header are promoted.
        let preview = render_to_string(&app, 105, 20);
        assert!(preview.contains("1 hidden field"), "{preview}");
        app.handle_key(tab); // R2 now joins the metadata.
        let preview = render_to_string(&app, 105, 20);
        assert!(preview.contains("2 hidden fields"), "{preview}");
    }

    #[test]
    fn enter_shows_both_alternative_roles_and_closing_metadata_keeps_table_focus() {
        for (focus, first, second, first_effect, second_effect) in [
            (
                TableFocus::Data, "Use as header", "Use as metadata",
                "Above: metadata. Below: data.", "This row and above: metadata. Below: data.",
            ),
            (
                TableFocus::Header, "Use as data", "Use as metadata",
                "Above: metadata. This row and below: data.", "This row and above: metadata. Below: data.",
            ),
            (
                TableFocus::MetaBanner, "Use as header", "Use as data",
                "Above: metadata. Below: data.", "Above: metadata. This row and below: data.",
            ),
        ] {
            let mut app = App::new(
                make_table(b"## report\n## notes\nid\tscore\nA\t1\n"),
                None,
                None,
            );
            app.table_focus = focus;
            let cursor = app.cursor;
            app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
            let screen = render_to_string(&app, 100, 20);
            assert!(screen.contains(first) && screen.contains(second), "{screen}");
            assert_eq!(app.cursor, cursor);
            let tab = KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE);
            app.handle_key(tab);
            assert!(render_to_string(&app, 100, 20).contains(first_effect));
            app.handle_key(tab);
            assert!(render_to_string(&app, 100, 20).contains(second_effect));
            app.handle_key(tab);
            assert!(render_to_string(&app, 100, 20).contains("Tab: choose a role"));
            app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
            assert!(render_to_string(&app, 100, 20).contains(second_effect));
            app.handle_key(key('/'));
            assert!(!render_to_string(&app, 100, 20).contains("Tab: choose a role"));
            app.handle_key(tab);
            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            assert!(render_to_string(&app, 100, 20).contains("Tab: choose a role"));
            if focus == TableFocus::MetaBanner {
                assert_eq!(app.table_focus, focus);
                app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
                assert!(matches!(app.mode, Mode::Normal));
                assert_eq!(app.table_focus, focus);
                assert_eq!(app.cursor, cursor);
            }
        }
    }

    #[test]
    fn visual_action_feedback_beats_hints_until_the_next_motion() {
        let mut app = App::new(make_table(b"id\tvalue\nA\t1\nB\t2\n"), None, None);
        ex::execute_ex_command(&mut app, "cut 1,1,2").unwrap();
        app.handle_key(key('v'));
        app.handle_key(key('l'));
        let selection = app.current_visual_selection();
        app.handle_key(key('d'));
        for width in [60, 140] {
            let rejected = render_to_string(&app, width, 18);
            assert!(rejected.contains("Selection repeats a source column"), "{rejected}");
        }
        assert_eq!(app.current_visual_selection(), selection);
        app.handle_key(key('g'));
        let pending = render_to_string(&app, 140, 18);
        assert!(pending.contains("[g]") && !pending.contains("Selection repeats"), "{pending}");
        app.handle_key(key('g'));
        let restored = render_to_string(&app, 140, 18);
        assert!(restored.contains("[V-BLK") && !restored.contains("Selection repeats"), "{restored}");
        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        app.handle_key(key('$'));
        app.handle_key(key('o'));
        let unchanged = render_to_string(&app, 140, 18);
        assert!(unchanged.contains("All columns already selected"), "{unchanged}");
        app.handle_key(key('h'));
        let moved = render_to_string(&app, 140, 18);
        assert!(moved.contains("[V-COL") && !moved.contains("already selected"), "{moved}");
        assert_eq!(app.view().col_order, [0, 0, 1]);
        assert_eq!(app.history.step_position(), (1, 1));
    }

    #[test]
    fn visual_rejections_consume_only_the_attempted_command() {
        let mut app = App::new(make_table(b"id\tvalue\nA\t1\nB\t2\n"), None, None);
        app.handle_key(key('v'));
        app.handle_key(key('p'));
        let empty = render_to_string(&app, 140, 18);
        assert!(empty.contains("No grid data to paste"), "{empty}");
        app.handle_key(key('k'));
        app.handle_key(key('3'));
        let count = render_to_string(&app, 140, 18);
        assert!(count.contains("[count: 3]") && !count.contains("grid data to paste"), "{count}");
        app.handle_key(key('m'));
        let mixed = render_to_string(&app, 140, 18);
        assert!(mixed.contains("Deselect header/metadata") && !mixed.contains("[count:"), "{mixed}");
        assert!(app.count_buf().is_empty());
        app.handle_key(key('j'));
        assert_eq!(app.cursor.0, 0);
        app.handle_key(key('g'));
        app.paste_input("unapplied");
        assert!(app.pending_key().is_none());
        let paste = render_to_string(&app, 140, 18);
        assert!(paste.contains("leave the selection before terminal paste"), "{paste}");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.mode, Mode::Normal);
        let closed = render_to_string(&app, 140, 18);
        assert!(!closed.contains("terminal paste"), "{closed}");
        assert_eq!(app.history.step_position(), (0, 0));
        assert_eq!(app.table.cell(0, 0), "A");
    }

    #[test]
    fn visual_action_feedback_stays_in_the_active_comparison_pane() {
        let source = b"id\tvalue\nA\t1\nB\t2\n";
        let mut app = App::new(make_table(source), None, None);
        app.open_file_diff(make_table(source), "peer".into(), &Default::default(), false, false).unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        app.handle_key(key('w'));
        assert!(app.active_right());
        app.handle_key(key('V'));
        app.handle_key(key('p'));
        let screen = render_to_string(&app, 180, 22);
        let prompt = screen.lines().last().unwrap();
        assert!(prompt.chars().skip(90).collect::<String>().contains("No grid data"), "{screen}");
        assert!(!prompt.chars().take(90).collect::<String>().contains("No grid data"));
        app.handle_key(key('j'));
        let extended = render_to_string(&app, 180, 22);
        assert!(extended.contains("[V-LINE 2R]") && !extended.contains("No grid data"), "{extended}");
    }

    #[test]
    fn visual_front_matter_guard_renders_status_message() {
        let mut app = App::new(
            make_table(b"## note\nid\tscore\nA\t1\nB\t2\n"),
            None,
            None,
        );
        // Enter VisualBlock on Data(0), extend up into Header, then press `i` -> guard message must render visibly!
        app.handle_key(key('v'));
        app.handle_key(key('k'));
        let normal_visual = render_to_string(&app, 120, 16);
        assert!(normal_visual.contains("[V-BLK +HDR 1R×1C]"), "{normal_visual}");
        app.handle_key(key('i'));
        let guarded = render_to_string(&app, 120, 16);
        assert!(
            guarded.contains("Move selection to data rows to edit cells"),
            "{guarded}"
        );
        // Switching visual mode clears the guard message and restores the visual banner
        app.handle_key(key('V'));
        let restored = render_to_string(&app, 120, 16);
        assert!(restored.contains("[V-LINE +HDR 1R]"), "{restored}");
    }
}
