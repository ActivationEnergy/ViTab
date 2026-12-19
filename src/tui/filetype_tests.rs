//! TUI acceptance tests covering runtime `:set ft=` / `:set ft?`, undo/redo, save/ZZ protection,
//! `:diffself`, cache invalidation, shared `Arc<String>` memory reuse, `:cli` replay, and
//! SAM FLAG status-bar + RowDetail breakdown (T06–T12, T14–T18).

use std::sync::Arc;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{Terminal, backend::TestBackend};

use super::{App, AppAction, Mode, TableFocus};
use crate::filetype::{FiletypeSource, InputFormat, InputOrigin, ProtectedSource};
use crate::table::{BioFormat, DataTable, LoadOptions};

const SAM_PAIR: &str = "pair01\t99\tchr1\t101\t60\t4M\t=\t151\t54\tACGT\tIIII\tNM:i:0\tAS:i:4\npair01\t147\tchr1\t151\t45\t4M\t=\t101\t-54\tTGCA\tIIII\tNM:i:1\n";

fn render_lines(app: &mut App, width: u16, height: u16) -> Vec<String> {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| super::render::draw(frame, app))
        .unwrap();
    let buf = terminal.backend().buffer();
    (0..height)
        .map(|y| {
            (0..width)
                .map(|x| buf[(x, y)].symbol())
                .collect::<String>()
        })
        .collect()
}

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(c: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
}

fn open_headless_sam_as_tsv(path: Option<std::path::PathBuf>) -> App {
    let opts = LoadOptions::default();
    let outcome = DataTable::from_stdin_with_format(
        SAM_PAIR.as_bytes(),
        crate::compress::Compression::None,
        opts,
        InputFormat::Tsv,
        false,
        false,
    )
    .unwrap();
    let mut app = App::new(outcome.table, path.clone(), None);
    let protected = path
        .as_deref()
        .map(|p| ProtectedSource::from_path(p, BioFormat::Standard));
    app.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Tsv,
            plain_opts: opts,
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: path.is_none(),
            source_path: path.clone(),
            canonical_source_path: path.as_deref().and_then(|p| std::fs::canonicalize(p).ok()),
        },
        FiletypeSource::Explicit,
        protected,
    );
    app
}

#[test]
fn t06_runtime_set_ft_sam_restores_first_row_enables_sam_ops_and_survives_source_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("reads.txt");
    std::fs::write(&src, SAM_PAIR).unwrap();

    let mut app = open_headless_sam_as_tsv(Some(src.clone()));
    // Initially parsed as TSV: first read became the column header, only 1 data row remains
    assert_eq!(app.table.bio_format(), BioFormat::Standard);
    assert_eq!(app.table.num_rows(), 1);

    // Delete original file on disk before switching — switch must use in-memory shared text
    std::fs::remove_file(&src).unwrap();

    super::ex::execute_ex_command(&mut app, "set ft=sam").unwrap();
    assert_eq!(app.table.bio_format(), BioFormat::Sam);
    assert_eq!(app.table.num_rows(), 2);
    assert_eq!(app.table.col_name(0), Some("QNAME"));
    assert_eq!(app.table.cell(0, 0), "pair01");
    assert_eq!(app.table.cell(0, 1), "99");
    assert_eq!(app.table.cell(1, 1), "147");
    assert!(
        app.status_msg
            .as_deref()
            .is_some_and(|m| m.contains("first row restored")),
        "status={:?}",
        app.status_msg
    );

    // `:sam stats` sees both records; `:sam write` writes exact raw lines
    super::ex::execute_ex_command(&mut app, "sam stats").unwrap();
    assert!(
        app.status_msg.as_deref().unwrap().contains("SAM 2 | mapped 2"),
        "stats={:?}",
        app.status_msg
    );
    let out_sam = dir.path().join("out.sam");
    super::ex::execute_ex_command(&mut app, &format!("sam write {}", out_sam.display())).unwrap();
    assert_eq!(std::fs::read_to_string(&out_sam).unwrap(), SAM_PAIR);

    // Undo and redo round-trip cleanly
    app.handle_key(key(KeyCode::Char('u')));
    assert_eq!(app.table.bio_format(), BioFormat::Standard);
    assert_eq!(app.table.num_rows(), 1);
    app.handle_key(ctrl('r'));
    assert_eq!(app.table.bio_format(), BioFormat::Sam);
    assert_eq!(app.table.num_rows(), 2);
}

#[test]
fn t07_switch_resets_complex_view_and_undo_restores_exact_view_and_marks() {
    let mut app = open_headless_sam_as_tsv(None);
    // Apply FULL complex view state: bookmark row 0, sort, pin 1 col, cut/hide+dup cols,
    // transpose, and filter to 0 rows!
    app.handle_key(key(KeyCode::Char(' ')));
    let orig_bookmarks = app.view().bookmarked_rows.clone();
    assert_eq!(orig_bookmarks.len(), 1);
    super::ex::execute_ex_command(&mut app, "sort -k 2").unwrap();
    super::ex::execute_ex_command(&mut app, "pin 1").unwrap();
    super::ex::execute_ex_command(&mut app, "cut 1,2,2").unwrap();
    super::ex::execute_ex_command(&mut app, "transpose").unwrap();
    super::ex::execute_ex_command(&mut app, "filter $1 == 'no_match'").unwrap();
    assert_eq!(app.view().row_indices.len(), 0);
    assert!(app.view().transposed);
    assert!(app.view().sort_spec.is_some());
    assert_eq!(app.view().pinned_cols, 1);

    super::ex::execute_ex_command(&mut app, "set ft=sam").unwrap();
    assert_eq!(app.table.bio_format(), BioFormat::Sam);
    assert_eq!(app.view().row_indices.len(), 2);
    assert!(app.view().filter_rules.is_empty());
    assert!(app.view().sort_spec.is_none());
    assert!(!app.view().transposed);
    assert_eq!(app.view().pinned_cols, 0);
    assert_eq!(app.view().transposed_pinned_cols, 0);
    assert!(app.view().bookmarked_rows.is_empty());
    assert_eq!(app.view().col_order, (0..12).collect::<Vec<_>>());
    assert!(
        app.status_msg
            .as_deref()
            .is_some_and(|m| m.contains("filters")
                && m.contains("sort")
                && m.contains("columns")
                && m.contains("transpose")
                && m.contains("pins")
                && m.contains("marks")),
        "expected reset summary to list all reset items, got {:?}",
        app.status_msg
    );

    // Undo restores EVERY piece of the complex TSV view state
    app.handle_key(key(KeyCode::Char('u')));
    assert_eq!(app.table.bio_format(), BioFormat::Standard);
    assert_eq!(app.view().row_indices.len(), 0);
    assert_eq!(app.view().col_order, vec![0, 1, 1]);
    assert!(app.view().transposed);
    assert!(app.view().sort_spec.is_some());
    assert_eq!(app.view().pinned_cols, 1);
    assert_eq!(app.view().bookmarked_rows, orig_bookmarks);

    // Redo returns to clean 2-row SAM
    app.handle_key(ctrl('r'));
    assert_eq!(app.table.bio_format(), BioFormat::Sam);
    assert_eq!(app.view().row_indices.len(), 2);
    assert!(!app.view().transposed);
    assert!(app.view().sort_spec.is_none());
    assert_eq!(app.view().pinned_cols, 0);
    assert!(app.view().bookmarked_rows.is_empty());
}

#[test]
fn t08_edits_block_switch_until_undone() {
    let mut app = open_headless_sam_as_tsv(None);
    // Edit a cell via `:s` or direct `dd`
    app.handle_key(key(KeyCode::Char('d')));
    app.handle_key(key(KeyCode::Char('d')));
    assert_eq!(app.view().removed_records.len(), 1);

    let err = super::ex::execute_ex_command(&mut app, "set ft=sam").unwrap_err();
    assert!(err.contains("Cannot change filetype"), "err={err}");
    assert_eq!(app.table.bio_format(), BioFormat::Standard);
    assert_eq!(app.view().removed_records.len(), 1);

    // Undo the edit -> switch now succeeds
    app.handle_key(key(KeyCode::Char('u')));
    assert!(app.view().removed_records.is_empty());
    super::ex::execute_ex_command(&mut app, "set ft=sam").unwrap();
    assert_eq!(app.table.bio_format(), BioFormat::Sam);
}

#[test]
fn t09_query_focus_preservation_exclusivity_dot_clearing_and_diagnostics() {
    let mut app = open_headless_sam_as_tsv(None);

    // Move focus to column Header; `:set ft?` must NOT drop focus back to Data
    app.table_focus = TableFocus::Header;
    let cmd = super::CommandState {
        input: "set ft?".into(),
        ..Default::default()
    };
    app.run_command(&cmd, "set ft?").unwrap();
    assert_eq!(app.table_focus, TableFocus::Header);
    assert!(
        app.status_msg
            .as_deref()
            .is_some_and(|m| m.contains("filetype=tsv") && m.contains("try :set ft=sam")),
        "msg={:?}",
        app.status_msg
    );

    // Mixed `:set wrap ft=sam` rejected without mutating `wrap`
    assert!(!app.view().wrap);
    assert!(super::ex::execute_ex_command(&mut app, "set wrap ft=sam").is_err());
    assert!(!app.view().wrap);

    // Invalid values rejected
    assert!(super::ex::execute_ex_command(&mut app, "set ft=bam").is_err());
    assert!(super::ex::execute_ex_command(&mut app, "set ft=").is_err());
    assert!(super::ex::execute_ex_command(&mut app, "set ft!").is_err());

    // Live diagnostics highlight mixed setting and bad value, but allow typing `:set ft=`
    let mut draft = super::CommandState {
        input: "set ft=".into(),
        ..Default::default()
    };
    assert!(super::ex::diagnostic::inspect(&app, &draft).is_none());
    draft.input = "set wrap ft=sam".into();
    assert!(super::ex::diagnostic::inspect(&app, &draft).is_some());
    draft.input = "set ft=bam".into();
    assert!(super::ex::diagnostic::inspect(&app, &draft).is_some());

    // Tab palette recommends `sam` first on plausible headless SAM TSV
    let palette = super::ex::build_ex_arg_palette(&app, "set ft=", "set ft=".len()).unwrap();
    assert_eq!(palette.candidates[0].label, "ft=sam");
    assert_eq!(palette.candidates[0].badge, "recommended");

    // Same-value `:set ft=tsv` does not push history or truncate redo
    super::ex::execute_ex_command(&mut app, "set ft=sam").unwrap();
    app.handle_key(key(KeyCode::Char('u')));
    assert!(app.history.can_redo());
    super::ex::execute_ex_command(&mut app, "set ft=tsv").unwrap();
    assert!(app.history.can_redo(), "same-value set must preserve redo");
}

#[test]
fn t10_save_zz_sequences_monotonic_protection_and_diffself_guard() {
    let dir = tempfile::tempdir().unwrap();
    let src = dir.path().join("reads.txt");
    let copy_a = dir.path().join("A.tsv");
    let copy_b = dir.path().join("B.tsv");
    std::fs::write(&src, SAM_PAIR).unwrap();

    // Sequence 1: `:saveas A.tsv` -> external change to A.tsv -> `:set ft=sam` -> `ZZ`
    // A.tsv MUST keep external bytes and ZZ MUST quit cleanly!
    let mut app = open_headless_sam_as_tsv(Some(src.clone()));
    super::ex::execute_ex_command(&mut app, &format!("saveas {}", copy_a.display())).unwrap();
    std::fs::write(&copy_a, "EXTERNAL_BYTES\n").unwrap();
    super::ex::execute_ex_command(&mut app, "set ft=sam").unwrap();
    assert!(app.save_target.is_none());
    let action = app.save_if_changed_and_quit();
    assert_eq!(action, AppAction::Quit);
    assert_eq!(std::fs::read_to_string(&copy_a).unwrap(), "EXTERNAL_BYTES\n");

    // Monotonic native protection: `.txt -> :set ft=sam -> :set ft=tsv -> :w! reads.txt` refused!
    super::ex::execute_ex_command(&mut app, "set ft=tsv").unwrap();
    let err = super::ex::execute_ex_command(&mut app, &format!("w! {}", src.display())).unwrap_err();
    assert!(
        err.contains("native SAM source"),
        "expected monotonic SAM protection, got: {err}"
    );

    // Sequence 2: `:set ft=sam` -> `:saveas B.tsv` (no edits) -> `u` -> `ZZ` quits cleanly without touching B
    let mut app2 = open_headless_sam_as_tsv(None);
    super::ex::execute_ex_command(&mut app2, "set ft=sam").unwrap();
    super::ex::execute_ex_command(&mut app2, &format!("saveas {}", copy_b.display())).unwrap();
    let b_before = std::fs::read_to_string(&copy_b).unwrap();
    app2.handle_key(key(KeyCode::Char('u')));
    assert_eq!(app2.table.bio_format(), BioFormat::Standard);
    assert_eq!(app2.save_if_changed_and_quit(), AppAction::Quit);
    assert_eq!(std::fs::read_to_string(&copy_b).unwrap(), b_before);

    // Sequence 3: TSV -> `:set ft=csv` -> edit cell -> `:saveas B.tsv` -> `u` -> `u` -> `ZZ` refuses clean quit!
    let mut app3 = open_headless_sam_as_tsv(None);
    super::ex::execute_ex_command(&mut app3, "set ft=csv").unwrap();
    // Edit row 0 col 0 in CSV interpretation with `cw` -> `X` so diffself shows `"X"` clearly
    app3.handle_key(key(KeyCode::Char('c')));
    app3.handle_key(key(KeyCode::Char('w')));
    app3.handle_key(key(KeyCode::Char('X')));
    app3.handle_key(key(KeyCode::Enter));
    assert!(app3.table.has_cell_edits());
    // `:diffself opened` refuses cross-interpretation; `:diffself` uses read-only baseline
    // WITHOUT mutating `review_saved` / `review_saved_path` / `review_saved_interpretation_id`
    assert!(super::ex::execute_ex_command(&mut app3, "diffself opened").is_err());
    assert!(super::ex::execute_ex_command(&mut app3, "diffself saved").is_err());
    let saved_before_ptr = app3.review_saved.as_ref().map(Arc::as_ptr);
    let saved_path_before = app3.review_saved_path.clone();
    let saved_id_before = app3.review_saved_interpretation_id;
    super::ex::execute_ex_command(&mut app3, "diffself").unwrap();
    assert!(app3.review.is_some());
    assert!(
        app3.review_saved.as_ref().map(Arc::as_ptr) == saved_before_ptr
            && app3.review_saved_path == saved_path_before
            && app3.review_saved_interpretation_id == saved_id_before,
        ":diffself fallback must NOT mutate review_saved* state"
    );
    let rev_screen = render_lines(&mut app3, 240, 20).join("\n");
    assert!(
        rev_screen.contains("1 changes") && rev_screen.contains("Row 1") && rev_screen.contains("X"),
        ":diffself review must reflect the 1 CSV edit (`X`): {rev_screen}"
    );
    app3.review = None;

    let copy_c = dir.path().join("C.tsv");
    super::ex::execute_ex_command(&mut app3, &format!("saveas {}", copy_c.display())).unwrap();
    let c_before = std::fs::read_to_string(&copy_c).unwrap();
    app3.handle_key(key(KeyCode::Char('u'))); // undo cell edit
    app3.handle_key(key(KeyCode::Char('u'))); // undo `:set ft=csv`, back to TSV
    assert_eq!(app3.table.delimiter(), b'\t');
    assert_eq!(
        app3.save_if_changed_and_quit(),
        AppAction::Continue,
        "ZZ must refuse clean quit when data edits were saved in another interpretation"
    );
    assert_eq!(
        std::fs::read_to_string(&copy_c).unwrap(),
        c_before,
        "refused ZZ must leave C.tsv untouched on disk"
    );
    app3.handle_key(ctrl('r'));
    assert_eq!(app3.table.delimiter(), b',');
}

#[test]
fn t11_t12_t15_shared_arena_replay_cli_and_stale_cache_cleanup() {
    let mut app = open_headless_sam_as_tsv(None);
    let raw_ptr = app.origin_raw_text.clone().unwrap();

    // Run 20 repeated switches and verify exact Arc<String> reuse (zero full-text duplication!)
    for i in 0..20 {
        let target = if i % 2 == 0 { "set ft=sam" } else { "set ft=tsv" };
        super::ex::execute_ex_command(&mut app, target).unwrap();
        let active_raw = app.table.raw_arena_text().unwrap();
        assert!(
            Arc::ptr_eq(&raw_ptr, &active_raw),
            "iteration {i} duplicated underlying raw text"
        );
    }

    // Now switch to SAM, filter by MAPQ >= 50, verify `:cli` emits `--filetype sam` without `-H`/`--no-quote`
    super::ex::execute_ex_command(&mut app, "set ft=sam").unwrap();
    super::ex::execute_ex_command(&mut app, "filter $MAPQ >= 50").unwrap();
    super::ex::execute_ex_command(&mut app, "cli").unwrap();
    let cli = app.last_yanked.as_deref().unwrap();
    assert!(cli.contains("--filetype sam"), "cli={cli}");
    assert!(!cli.contains(" -H"), "cli must not emit conflicting -H: {cli}");
    assert!(!cli.contains("--no-quote"), "cli must not emit --no-quote with --filetype sam: {cli}");
    assert!(cli.contains("$MAPQ >= 50"), "cli={cli}");
}

#[test]
fn t17_t18_sam_flag_status_bar_row_detail_cycle_scroll_copy_and_plain_tsv_isolation() {
    // 1. Real SAM table: moving onto FLAG shows live summary; moving away clears it
    let sam_table = DataTable::from_stdin_with_format(
        SAM_PAIR.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Sam,
        false,
        false,
    )
    .unwrap()
    .table;
    let mut app = App::new(sam_table, None, None);
    app.cursor = (0, 1); // row 0 (FLAG=99), col 1 (FLAG)

    let lines = render_lines(&mut app, 110, 24);
    let bottom = lines.last().unwrap();
    assert!(
        bottom.contains("FLAG 99") && bottom.contains("read1") && bottom.contains("mate-reverse") && bottom.contains("Enter:explain"),
        "bottom={bottom}"
    );
    // Status bar shows `[SAM]`
    let status = &lines[lines.len() - 2];
    assert!(status.contains("[SAM]"), "status={status}");

    // Move down to row 1 (FLAG=147): bottom updates to read2 + reverse
    app.handle_key(key(KeyCode::Char('j')));
    let lines2 = render_lines(&mut app, 110, 24);
    let bottom2 = lines2.last().unwrap();
    assert!(
        bottom2.contains("FLAG 147") && bottom2.contains("read2") && bottom2.contains("reverse") && !bottom2.contains("mate-reverse"),
        "bottom2={bottom2}"
    );

    // Move right off FLAG to RNAME: FLAG summary disappears
    app.handle_key(key(KeyCode::Char('l')));
    let lines3 = render_lines(&mut app, 110, 24);
    assert!(!lines3.last().unwrap().contains("FLAG 147"));

    // Move back to FLAG and press Enter -> opens RowDetail focused on FLAG with bit-by-bit breakdown
    app.handle_key(key(KeyCode::Char('h')));
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.mode, Mode::RowDetail(_)));
    let modal = render_lines(&mut app, 110, 24).join("\n");
    assert!(modal.contains("147  (0x93)"), "modal={modal}");
    assert!(modal.contains("0x10") && modal.contains("reverse"), "modal={modal}");
    assert!(modal.contains("0x80") && modal.contains("read2"), "modal={modal}");

    // Press `[` inside RowDetail -> switches to row 0 (FLAG=99), keeps FLAG focused, updates breakdown!
    app.handle_key(key(KeyCode::Char('[')));
    let modal_prev = render_lines(&mut app, 110, 24).join("\n");
    assert!(modal_prev.contains("99  (0x63)"), "modal_prev={modal_prev}");
    assert!(modal_prev.contains("0x20") && modal_prev.contains("mate-reverse"), "modal_prev={modal_prev}");
    assert!(modal_prev.contains("0x40") && modal_prev.contains("read1"), "modal_prev={modal_prev}");

    // Press `y` inside RowDetail -> copies raw decimal `"99"`, NEVER explanation text!
    app.handle_key(key(KeyCode::Char('y')));
    assert_eq!(app.last_yanked.as_deref(), Some("99"));

    // Close RowDetail with `q` -> zero undo frames added, table still clean!
    app.handle_key(key(KeyCode::Char('q')));
    assert!(matches!(app.mode, Mode::Normal));
    assert!(!app.history.can_undo());
    assert!(!app.history.has_unsaved_changes_for_quit());

    // Error status message beats FLAG summary!
    app.status_msg = Some("Error: something failed".into());
    let err_lines = render_lines(&mut app, 110, 24);
    assert!(err_lines.last().unwrap().contains("Error: something failed"));
    assert!(!err_lines.last().unwrap().contains("FLAG 99"));
    app.status_msg = None;

    // Transposed mode on FLAG cell still displays live FLAG summary once status_msg clears!
    super::ex::execute_ex_command(&mut app, "transpose").unwrap();
    app.status_msg = None;
    app.cursor = (1, 1); // transposed row 1 = FLAG field, col 1 = first record (99)
    let t_lines = render_lines(&mut app, 110, 24);
    assert!(
        t_lines.last().unwrap().contains("FLAG 99"),
        "transposed bottom={}",
        t_lines.last().unwrap()
    );

    // 2. Plain TSV with a column literally named `FLAG` must NEVER trigger SAM FLAG preview
    let plain_tsv = DataTable::from_reader(
        b"QNAME\tFLAG\nread1\t99\n".as_slice(),
        false,
        LoadOptions::default(),
    )
    .unwrap();
    let mut plain_app = App::new(plain_tsv, None, None);
    plain_app.cursor = (0, 1);
    let plain_lines = render_lines(&mut plain_app, 110, 24);
    assert!(
        !plain_lines.last().unwrap().contains("Enter:explain"),
        "plain TSV must not trigger SAM FLAG preview: {}",
        plain_lines.last().unwrap()
    );
}

#[test]
fn t14_inapplicable_contexts_reject_switch_and_preserve_query_and_narrow_status() {
    // 1. Comparison split rejects `:set ft=`, allows `:set ft?`
    let mut app = open_headless_sam_as_tsv(None);
    app.comparison_member = true;
    assert!(super::ex::execute_ex_command(&mut app, "set ft=sam").is_err());
    super::ex::execute_ex_command(&mut app, "set ft?").unwrap();
    assert!(app.status_msg.as_deref().unwrap().contains("filetype=tsv"));
    app.comparison_member = false;

    // 2. Synthetic command output (`ps aux`-style) rejects `:set ft=`, allows `:set ft?`
    let ps = b"PID  COMMAND\n100  init\n200  worker\n";
    let synth = DataTable::from_stdin_with_format(
        ps.as_slice(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Auto,
        false,
        true,
    )
    .unwrap();
    assert!(synth.table.is_synthetic_records());
    let mut synth_app = App::new(synth.table, None, None);
    assert!(super::ex::execute_ex_command(&mut synth_app, "set ft=sam").is_err());
    super::ex::execute_ex_command(&mut synth_app, "set ft?").unwrap();
    assert!(synth_app.status_msg.as_deref().unwrap().contains("filetype=text"));

    // 3. Frozen marked view (`gm`) rejects `:set ft=`
    let mut app_gm = open_headless_sam_as_tsv(None);
    app_gm.handle_key(key(KeyCode::Char(' ')));
    app_gm.handle_key(key(KeyCode::Char('g')));
    app_gm.handle_key(key(KeyCode::Char('m')));
    assert!(app_gm.view().marked_parent.is_some());
    assert!(super::ex::execute_ex_command(&mut app_gm, "set ft=sam").is_err());

    // 4. Native VCF (not in first-batch switchable domain) allows `:set ft?` and rejects `:set ft=tsv`
    let vcf = DataTable::from_reader_auto(
        b"##fileformat=VCFv4.2\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\nchr1\t10\t.\tA\tG\t50\tPASS\tDP=10\n"
            .as_slice(),
        false,
        LoadOptions::default(),
    )
    .unwrap();
    let mut vcf_app = App::new(vcf, None, None);
    super::ex::execute_ex_command(&mut vcf_app, "set ft?").unwrap();
    assert!(vcf_app.status_msg.as_deref().unwrap().contains("filetype=vcf"));
    assert!(super::ex::execute_ex_command(&mut vcf_app, "set ft=tsv").is_err());

    // 5. Narrow terminal keeps [Protected] and [+] badges ahead of filetype tag
    let sam_table = DataTable::from_stdin_with_format(
        SAM_PAIR.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Sam,
        false,
        false,
    )
    .unwrap()
    .table;
    let mut narrow_app = App::new(sam_table, Some(std::path::PathBuf::from("very_long_alignment_name.sam")), None);
    super::ex::execute_ex_command(&mut narrow_app, "filter $MAPQ >= 50").unwrap();
    narrow_app.mono_theme = true;
    let lines = render_lines(&mut narrow_app, 52, 12);
    let status = &lines[lines.len() - 2];
    assert!(status.contains("NORMAL"), "status={status}");
    assert!(status.contains("[+]"), "narrow status must preserve unsaved badge: {status}");
    assert!(status.contains("[Protected]"), "narrow status must preserve protected badge: {status}");
}

#[test]
fn t11_teardown_clears_search_sub_jump_and_survives_200_frame_eviction() {
    let three_reads = concat!(
        "pair01\t99\tchr1\t101\t60\t4M\t=\t151\t54\tACGT\tIIII\tNM:i:0\n",
        "pair02\t147\tchr1\t151\t45\t4M\t=\t101\t-54\tTGCA\tIIII\tNM:i:1\n",
        "pair03\t16\tchr1\t201\t30\t4M\t*\t0\t0\tGGGG\tIIII\tNM:i:2\n",
    );
    let outcome = DataTable::from_stdin_with_format(
        three_reads.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Tsv,
        false,
        false,
    )
    .unwrap();
    let mut app = App::new(outcome.table, None, None);
    app.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Tsv,
            plain_opts: LoadOptions::default(),
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: true,
            source_path: None,
            canonical_source_path: None,
        },
        FiletypeSource::Explicit,
        None,
    );
    // 1. Populate last_search, last_substitute_pattern (via real :s then u), rendered_bar_columns
    // (via :set bar + render), and ex_live_caches BEFORE switching — verify all are NON-EMPTY!
    app.handle_key(key(KeyCode::Char('/')));
    for ch in "pair02".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    app.handle_key(key(KeyCode::Enter));
    assert!(app.last_search.is_some());

    super::ex::execute_ex_command(&mut app, "%s/pair02/pairXX/g").unwrap();
    app.handle_key(key(KeyCode::Char('u'))); // table is clean again, last_substitute_pattern stays populated!
    assert!(
        app.last_substitute_pattern.is_some(),
        "precondition: last_substitute_pattern must be populated before switch"
    );

    super::ex::execute_ex_command(&mut app, "set bar").unwrap();
    let _ = render_lines(&mut app, 120, 20);
    assert!(
        !app.rendered_bar_columns.borrow().is_empty(),
        "precondition: rendered_bar_columns must be populated before switch"
    );
    // Populate an ex_live_caches entry (valid at current view_epoch) and verify it clears on switch
    let _ = app.cached_col_values(0, false);
    assert!(
        app.ex_live_caches.borrow().col_top_values.is_some(),
        "precondition: ex_live_caches.col_top_values must be populated before switch"
    );

    // Push >200 trivial view frames so frame 0 is evicted from the 200-frame history ring
    for _ in 0..205 {
        super::ex::execute_ex_command(&mut app, "set wrap!").unwrap();
    }
    // Switching filetype STILL works because `origin_raw_text` lives on App, not just frame 0!
    super::ex::execute_ex_command(&mut app, "set ft=sam").unwrap();
    assert_eq!(app.table.bio_format(), BioFormat::Sam);
    assert_eq!(app.table.num_rows(), 3);
    assert!(app.last_search.is_none(), "stale search must be cleared on switch");
    assert!(
        app.last_substitute_pattern.is_none(),
        "stale substitute pattern must be cleared on switch"
    );
    assert!(
        app.rendered_bar_columns.borrow().is_empty(),
        "stale rendered_bar_columns must be cleared on switch"
    );
    assert!(
        app.ex_live_caches.borrow().col_top_values.is_none(),
        "stale ex_live_caches must be cleared on switch"
    );
}

#[test]
fn review_fixes_undo_provenance_named_auto_cli_no_quote_range_dot_focus_and_stdin_badge() {
    let dir = tempfile::tempdir().unwrap();

    // Fix #1: buffer replacement (`o` insert) -> `u` -> `:set ft=sam` -> `u` restores original TSV provenance & `:cli`
    let mut app1 = open_headless_sam_as_tsv(None);
    app1.handle_key(key(KeyCode::Char('o')));
    app1.handle_key(key(KeyCode::Enter));
    assert!(app1.history.has_edited_buffer());
    app1.handle_key(key(KeyCode::Char('u')));
    assert!(!app1.history.has_edited_buffer());
    super::ex::execute_ex_command(&mut app1, "set ft=sam").unwrap();
    assert_eq!(app1.table.bio_format(), BioFormat::Sam);
    app1.handle_key(key(KeyCode::Char('u')));
    assert_eq!(app1.table.bio_format(), BioFormat::Standard);
    assert_eq!(app1.current_input_format, InputFormat::Tsv);
    super::ex::execute_ex_command(&mut app1, "cli").unwrap();
    assert!(
        !app1.last_yanked.as_deref().unwrap().contains("--filetype sam"),
        "cli leaked --filetype sam after undo: {:?}",
        app1.last_yanked
    );

    // Fix #2: named space-aligned file -> `:set ft=tsv` -> `:set ft=auto` must NOT fail as synthetic
    let notes = dir.path().join("notes.txt");
    std::fs::write(&notes, "PID  COMMAND\n100  init\n200  worker\n").unwrap();
    let plain_opts = LoadOptions::default();
    let outcome = DataTable::from_path_with_format(&notes, plain_opts, InputFormat::Auto, false).unwrap();
    let mut app2 = App::new(outcome.table, Some(notes.clone()), None);
    app2.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Auto,
            plain_opts,
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: false,
            source_path: Some(notes.clone()),
            canonical_source_path: std::fs::canonicalize(&notes).ok(),
        },
        outcome.filetype_source,
        Some(ProtectedSource::from_path(&notes, BioFormat::Standard)),
    );
    super::ex::execute_ex_command(&mut app2, "set ft=csv").unwrap();
    super::ex::execute_ex_command(&mut app2, "set ft=auto").unwrap();
    assert_eq!(app2.table.bio_format(), BioFormat::Standard);
    assert!(!app2.table.is_synthetic_records());

    // Fix #3: `.sam` -> `:set ft=tsv` -> `:set ft=auto` must NOT leak `--no-quote` into `:cli`
    let sam_file = dir.path().join("reads.sam");
    std::fs::write(&sam_file, SAM_PAIR).unwrap();
    let sam_out = DataTable::from_path_with_format(&sam_file, plain_opts, InputFormat::Auto, false).unwrap();
    let mut app3 = App::new(sam_out.table, Some(sam_file.clone()), None);
    app3.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Auto,
            plain_opts,
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: false,
            source_path: Some(sam_file.clone()),
            canonical_source_path: std::fs::canonicalize(&sam_file).ok(),
        },
        sam_out.filetype_source,
        Some(ProtectedSource::from_path(&sam_file, BioFormat::Sam)),
    );
    super::ex::execute_ex_command(&mut app3, "set ft=tsv").unwrap();
    super::ex::execute_ex_command(&mut app3, "set ft=auto").unwrap();
    assert_eq!(app3.table.bio_format(), BioFormat::Sam);
    super::ex::execute_ex_command(&mut app3, "cli").unwrap();
    assert!(
        !app3.last_yanked.as_deref().unwrap().contains("--no-quote"),
        "cli leaked --no-quote after :set ft=auto: {:?}",
        app3.last_yanked
    );

    // Fix #5: invalid range `:999set ft=sam` after `dd` must clear `.` (`last_table_edit`)
    let mut app5 = open_headless_sam_as_tsv(None);
    app5.handle_key(key(KeyCode::Char('d')));
    app5.handle_key(key(KeyCode::Char('d')));
    assert!(app5.last_table_edit.is_some());
    assert!(super::ex::execute_ex_command(&mut app5, "999set ft=sam").is_err());
    assert!(
        app5.last_table_edit.is_none(),
        "rejected ranged :set ft=sam must clear last_table_edit"
    );

    // Fix #6: same-value `:set ft=tsv` preserves Header focus
    let mut app6 = open_headless_sam_as_tsv(None);
    app6.table_focus = TableFocus::Header;
    let cmd6 = super::CommandState {
        input: "set ft=tsv".into(),
        ..Default::default()
    };
    app6.run_command(&cmd6, "set ft=tsv").unwrap();
    assert_eq!(
        app6.table_focus,
        TableFocus::Header,
        "same-value :set ft=tsv must preserve Header focus"
    );

    // Fix #8: stdin SAM status bar shows `stdin [SAM]` and NOT `[Protected]`
    let sam_stdin = DataTable::from_stdin_with_format(
        SAM_PAIR.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Sam,
        false,
        false,
    )
    .unwrap()
    .table;
    let mut app8 = App::new(sam_stdin, None, None);
    let lines8 = render_lines(&mut app8, 110, 24);
    let status8 = &lines8[lines8.len() - 2];
    assert!(status8.contains("stdin [SAM]"), "status8={status8}");
    assert!(
        !status8.contains("[Protected]"),
        "stdin SAM has no disk file and must not show [Protected]: {status8}"
    );
}

#[test]
fn minor_cleanup_all_five_edge_cases() {
    let dir = tempfile::tempdir().unwrap();

    // Minor #1 (TUI): `.sam` opened with `-H` enters raw-line Standard mode, `:set ft=sam` restores SAM,
    // `:set ft=auto` returns to raw-line `-H`
    let sam_file = dir.path().join("headed.sam");
    let headed_content = format!("@HD\tVN:1.6\tSO:coordinate\n@SQ\tSN:chr1\tLN:1000\n{SAM_PAIR}");
    std::fs::write(&sam_file, &headed_content).unwrap();
    let no_hdr_opts = LoadOptions {
        has_header: false,
        ..LoadOptions::default()
    };
    let loaded =
        DataTable::from_path_with_format(&sam_file, no_hdr_opts, InputFormat::Auto, false).unwrap();
    assert_eq!(loaded.table.bio_format(), BioFormat::Standard);
    assert!(loaded.table.headers().is_none());
    assert_eq!(loaded.table.cell(0, 0), "@HD");
    let mut app_h = App::new(loaded.table, Some(sam_file.clone()), None);
    app_h.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Auto,
            plain_opts: no_hdr_opts,
            explicit_delimiter: false,
            explicit_header: Some(false),
            explicit_quote: None,
            is_stdin: false,
            source_path: Some(sam_file.clone()),
            canonical_source_path: std::fs::canonicalize(&sam_file).ok(),
        },
        loaded.filetype_source,
        Some(ProtectedSource::from_path(&sam_file, BioFormat::Standard)),
    );
    super::ex::execute_ex_command(&mut app_h, "set ft=sam").unwrap();
    assert_eq!(app_h.table.bio_format(), BioFormat::Sam);
    assert_eq!(app_h.table.num_rows(), 2);
    super::ex::execute_ex_command(&mut app_h, "set ft=auto").unwrap();
    assert_eq!(app_h.table.bio_format(), BioFormat::Standard);
    assert!(app_h.table.headers().is_none());

    // Minor #2: headed SAM opened with `--filetype tsv` suggests `:set ft=sam` & recommends `sam` in Tab;
    // blocked contexts (comparison_member / edited) suppress the recommendation.
    let headed_as_tsv = DataTable::from_stdin_with_format(
        headed_content.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Tsv,
        false,
        false,
    )
    .unwrap();
    let mut app_headed = App::new(headed_as_tsv.table, None, None);
    assert!(
        app_headed.format_filetype_query().contains("try :set ft=sam"),
        "headed SAM as TSV should suggest :set ft=sam: {}",
        app_headed.format_filetype_query()
    );
    let pal = super::ex::build_ex_arg_palette(&app_headed, "set ft=", "set ft=".len()).unwrap();
    assert_eq!(pal.candidates[0].label, "ft=sam");
    assert_eq!(pal.candidates[0].badge, "recommended");

    app_headed.comparison_member = true;
    assert!(
        !app_headed.format_filetype_query().contains("try :set ft=sam"),
        "blocked comparison pane must not suggest :set ft=sam: {}",
        app_headed.format_filetype_query()
    );
    let pal_blocked =
        super::ex::build_ex_arg_palette(&app_headed, "set ft=", "set ft=".len()).unwrap();
    assert!(
        pal_blocked.candidates.iter().all(|c| c.badge != "recommended"),
        "blocked context must not mark sam recommended"
    );

    // Minor #3: Diff split on Changed SAM row shows `gEnter:explain` normally, but falls back to
    // `Enter:explain` when the diff has an error (where Enter opens RowDetail directly).
    let sam_a = dir.path().join("a.sam");
    let sam_b = dir.path().join("b.sam");
    std::fs::write(&sam_a, &headed_content).unwrap();
    let sam_b_content = headed_content.replace("\t99\t", "\t83\t");
    std::fs::write(&sam_b, &sam_b_content).unwrap();
    let table_a = DataTable::from_path_with_format(&sam_a, LoadOptions::default(), InputFormat::Auto, false)
        .unwrap()
        .table;
    let mut diff_app = App::new(table_a, Some(sam_a.clone()), None);
    super::ex::execute_ex_command(&mut diff_app, &format!("diffsplit {}", sam_b.display())).unwrap();
    diff_app.active_table_mut().cursor = (0, 1); // Changed row 0, FLAG col in active (top/left) diff pane
    diff_app.active_table_mut().status_msg = None;
    let diff_screen = render_lines(&mut diff_app, 140, 24).join("\n");
    assert!(
        diff_screen.contains("FLAG 99") && diff_screen.contains("gEnter:explain"),
        "changed SAM diff row should advertise gEnter:explain:\n{diff_screen}"
    );
    // Force diff error state -> Enter opens RowDetail directly, so prompt must show Enter:explain
    super::file_diff_view::set_test_diff_error(&mut diff_app, Some("synthetic diff error".into()));
    let diff_err_screen = render_lines(&mut diff_app, 140, 24).join("\n");
    assert!(
        diff_err_screen.contains("FLAG 99")
            && diff_err_screen.contains("Enter:explain")
            && !diff_err_screen.contains("gEnter:explain"),
        "errored diff should advertise Enter:explain:\n{diff_err_screen}"
    );

    // Minor #4a: `reset_items` reports `"pins"` when columns are pinned, and pin count resets/restores
    let mut app_pin = open_headless_sam_as_tsv(None);
    super::ex::execute_ex_command(&mut app_pin, "pin 1").unwrap();
    assert_eq!(app_pin.view().pinned_cols, 1);
    super::ex::execute_ex_command(&mut app_pin, "set ft=sam").unwrap();
    assert_eq!(app_pin.view().pinned_cols, 0, "switch must clear pinned_cols");
    assert!(
        app_pin
            .status_msg
            .as_deref()
            .is_some_and(|m| m.contains("pins")),
        "expected 'pins' in reset summary, got {:?}",
        app_pin.status_msg
    );
    app_pin.handle_key(key(KeyCode::Char('u')));
    assert_eq!(app_pin.view().pinned_cols, 1, "undo must restore pinned_cols");

    // Minor #4b: same-value `:set ft=sam` persists into HistoryBuffer across Ctrl+r -> u AND
    // preserves Arc::ptr_eq across sibling frames (live bookmarks survive same-buffer undo).
    let auto_sam = DataTable::from_stdin_with_format(
        SAM_PAIR.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Auto,
        false,
        true,
    )
    .unwrap();
    assert_eq!(auto_sam.table.bio_format(), BioFormat::Sam);
    assert_eq!(auto_sam.filetype_source, FiletypeSource::Records);
    let mut app_meta = App::new(auto_sam.table, None, None);
    app_meta.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Auto,
            plain_opts: LoadOptions::default(),
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: true,
            source_path: None,
            canonical_source_path: None,
        },
        auto_sam.filetype_source,
        None,
    );
    // Filter (sibling frame in same buffer 0), then switch to TSV, then undo back to filtered SAM
    super::ex::execute_ex_command(&mut app_meta, "filter $MAPQ >= 50").unwrap();
    super::ex::execute_ex_command(&mut app_meta, "set ft=tsv").unwrap();
    app_meta.handle_key(key(KeyCode::Char('u'))); // back to filtered SAM (auto: records)
    assert_eq!(app_meta.current_input_format, InputFormat::Auto);
    assert_eq!(app_meta.current_filetype_source, FiletypeSource::Records);
    // Run same-value `:set ft=sam`, then redo to TSV and undo back -> must retain Explicit Sam!
    super::ex::execute_ex_command(&mut app_meta, "set ft=sam").unwrap();
    assert_eq!(app_meta.current_input_format, InputFormat::Sam);
    assert_eq!(app_meta.current_filetype_source, FiletypeSource::Explicit);
    app_meta.handle_key(ctrl('r')); // forward to TSV
    app_meta.handle_key(key(KeyCode::Char('u'))); // back to filtered SAM
    assert_eq!(app_meta.current_input_format, InputFormat::Sam);
    assert_eq!(app_meta.current_filetype_source, FiletypeSource::Explicit);
    // Bookmark row 0 and undo filter (sibling frame in SAME buffer 0) -> live bookmark must survive!
    app_meta.handle_key(key(KeyCode::Char(' ')));
    assert_eq!(app_meta.view().bookmarked_rows.len(), 1);
    app_meta.handle_key(key(KeyCode::Char('u'))); // undo filter -> frame 0
    assert_eq!(
        app_meta.view().bookmarked_rows.len(),
        1,
        "live bookmark must survive undo between sibling frames after same-value :set ft=sam"
    );
}

#[test]
fn round1_audit_regression_a1_a2_a3_a4() {
    // A1: Stdin opened with `--filetype csv` -> `:set ft=auto` must reset leaked `,` delimiter back to `\t`
    // and auto-detect headless SAM (not stay stuck on `,`).
    let csv_opts = LoadOptions {
        delimiter: b',',
        ..LoadOptions::default()
    };
    let csv_out = DataTable::from_stdin_with_format(
        SAM_PAIR.as_bytes(),
        crate::compress::Compression::None,
        csv_opts,
        InputFormat::Csv,
        false,
        false,
    )
    .unwrap();
    let mut app_a1 = App::new(csv_out.table, None, None);
    app_a1.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Csv,
            plain_opts: csv_opts, // simulates leaked `,` in plain_opts when explicit_delimiter=false
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: true,
            source_path: None,
            canonical_source_path: None,
        },
        FiletypeSource::Explicit,
        None,
    );
    super::ex::execute_ex_command(&mut app_a1, "set ft=auto").unwrap();
    assert_eq!(
        app_a1.table.bio_format(),
        BioFormat::Sam,
        "A1: stdin opened with --filetype csv must auto-detect SAM after :set ft=auto"
    );
    assert_eq!(app_a1.table.delimiter(), b'\t');

    // A1 (non-SAM TSV with commas inside cells): stdin opened with `--filetype csv` -> `:set ft=auto`
    // must reset delimiter to `\t` so the table parses as 2-col TSV, not broken CSV!
    let plain_tsv_with_commas = b"gene\tnotes\ntp53\ta,b\nbrca1\tc\n";
    let csv_plain = DataTable::from_stdin_with_format(
        plain_tsv_with_commas.as_slice(),
        crate::compress::Compression::None,
        csv_opts,
        InputFormat::Csv,
        false,
        false,
    )
    .unwrap();
    let mut app_a1_plain = App::new(csv_plain.table, None, None);
    app_a1_plain.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Csv,
            plain_opts: csv_opts,
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: true,
            source_path: None,
            canonical_source_path: None,
        },
        FiletypeSource::Explicit,
        None,
    );
    super::ex::execute_ex_command(&mut app_a1_plain, "set ft=auto").unwrap();
    assert_eq!(app_a1_plain.table.delimiter(), b'\t');
    assert_eq!(app_a1_plain.table.num_cols(), 2);
    assert_eq!(app_a1_plain.table.cell(0, 1), "a,b");

    // A2: Narrow status bar at width 40 and width 50 preserves BOTH `[+]` and `[Protected]`
    let sam_table = DataTable::from_stdin_with_format(
        SAM_PAIR.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Sam,
        false,
        false,
    )
    .unwrap()
    .table;
    let mut app_a2 = App::new(
        sam_table,
        Some(std::path::PathBuf::from("very_long_alignment_name.sam")),
        None,
    );
    super::ex::execute_ex_command(&mut app_a2, "filter $MAPQ >= 50").unwrap();
    app_a2.mono_theme = true;
    for width in [40u16, 50u16] {
        let lines = render_lines(&mut app_a2, width, 12);
        let status = &lines[lines.len() - 2];
        assert!(
            status.contains("NORMAL") && status.contains("[+]") && status.contains("[Protected]"),
            "A2: width={width} status dropped priority badges: {status:?}"
        );
    }
    let status50 = &render_lines(&mut app_a2, 50, 12)[10];
    assert!(
        status50.contains("Row 1/1/2"),
        "A2: width=50 should fit both priority badges and Row/Col: {status50:?}"
    );

    // A3: `:set ftt=sam` suggests `ft=` and lists `ft?` / `ft=auto|sam|tsv|csv`
    let mut app_a3 = open_headless_sam_as_tsv(None);
    let err_a3 = super::ex::execute_ex_command(&mut app_a3, "set ftt=sam").unwrap_err();
    assert!(
        err_a3.contains("did you mean 'ft='"),
        "A3: missing did_you_mean hint: {err_a3}"
    );
    assert!(
        err_a3.contains("ft?") && err_a3.contains("ft=auto|sam|tsv|csv"),
        "A3: valid list missing ft options: {err_a3}"
    );

    // A4: Refusal wording after edit must NOT suggest `:e` (which fails on protected copy)
    app_a3.handle_key(key(KeyCode::Char('d')));
    app_a3.handle_key(key(KeyCode::Char('d')));
    let err_a4 = super::ex::execute_ex_command(&mut app_a3, "set ft=sam").unwrap_err();
    assert!(
        !err_a4.contains("reopen with :e"),
        "A4: misleading :e suggestion remained: {err_a4}"
    );
}

#[test]
fn t06_stdin_and_txt_auto_roundtrip_and_unpack_sam_tags() {
    // 1. Stdin-origin: TSV -> `:set ft=sam` -> `:unpack +tags:NM` extracts exact NM values
    let mut app_stdin = open_headless_sam_as_tsv(None);
    super::ex::execute_ex_command(&mut app_stdin, "set ft=sam").unwrap();
    assert_eq!(app_stdin.table.bio_format(), BioFormat::Sam);
    super::ex::execute_ex_command(&mut app_stdin, "unpack +tags:NM").unwrap();
    let nm_col = (0..app_stdin.table.num_cols())
        .find(|&c| app_stdin.table.col_name(c) == Some("NM"))
        .expect("NM column unpacked");
    assert_eq!(app_stdin.table.cell(0, nm_col), "0");
    assert_eq!(app_stdin.table.cell(1, nm_col), "1");

    // Undo unpack -> `:set ft=auto` on stdin keeps SAM with `FiletypeSource::Records` (zero re-reads)
    app_stdin.handle_key(key(KeyCode::Char('u')));
    super::ex::execute_ex_command(&mut app_stdin, "set ft=auto").unwrap();
    assert_eq!(app_stdin.table.bio_format(), BioFormat::Sam);
    assert_eq!(app_stdin.current_filetype_source, FiletypeSource::Records);

    // 2. `.txt` file: `:set ft=sam` -> `:set ft=auto` returns to TSV (named `.txt` does not auto-SAM)
    let dir = tempfile::tempdir().unwrap();
    let txt = dir.path().join("reads.txt");
    std::fs::write(&txt, SAM_PAIR).unwrap();
    let mut app_txt = open_headless_sam_as_tsv(Some(txt));
    super::ex::execute_ex_command(&mut app_txt, "set ft=sam").unwrap();
    assert_eq!(app_txt.table.bio_format(), BioFormat::Sam);
    super::ex::execute_ex_command(&mut app_txt, "set ft=auto").unwrap();
    assert_eq!(app_txt.table.bio_format(), BioFormat::Standard);
    assert_eq!(app_txt.table.num_rows(), 1);
}

#[test]
fn t08_all_nine_edit_sources_and_save_still_block_switch_until_undone() {
    let dir = tempfile::tempdir().unwrap();

    // Helper verifying switch is blocked, edits survive refusal, and undo restores switchability
    let assert_blocked_then_undo_unblocks = |label: &str, app: &mut App, target_ft: &str| {
        let err = super::ex::execute_ex_command(app, &format!("set ft={target_ft}")).unwrap_err();
        assert!(
            err.contains("Cannot change filetype"),
            "{label}: expected edit-block error, got: {err}"
        );
        app.handle_key(key(KeyCode::Char('u')));
        super::ex::execute_ex_command(app, &format!("set ft={target_ft}"))
            .unwrap_or_else(|e| panic!("{label}: switch should succeed after undo, got: {e}"));
    };

    // 1. Cell edit (`i` + `X` + `Enter`) + "saveas copy.tsv -> STILL rejected"
    let mut app1 = open_headless_sam_as_tsv(None);
    app1.handle_key(key(KeyCode::Char('i')));
    app1.handle_key(key(KeyCode::Char('X')));
    app1.handle_key(key(KeyCode::Enter));
    assert!(app1.table.has_cell_edits());
    let saved_copy = dir.path().join("edited_copy.tsv");
    super::ex::execute_ex_command(&mut app1, &format!("saveas {}", saved_copy.display())).unwrap();
    let err_after_save = super::ex::execute_ex_command(&mut app1, "set ft=sam").unwrap_err();
    assert!(err_after_save.contains("Cannot change filetype"), "err={err_after_save}");
    assert!(app1.table.has_cell_edits(), "cell edit must survive refusal");
    app1.handle_key(key(KeyCode::Char('u')));
    super::ex::execute_ex_command(&mut app1, "set ft=sam").unwrap();
    assert_eq!(app1.table.bio_format(), BioFormat::Sam);

    // 2. Row insert (`o` + `Enter`)
    let mut app2 = open_headless_sam_as_tsv(None);
    app2.handle_key(key(KeyCode::Char('o')));
    app2.handle_key(key(KeyCode::Enter));
    assert_blocked_then_undo_unblocks("row_insert", &mut app2, "sam");

    // 3. Row delete (`dd`)
    let mut app3 = open_headless_sam_as_tsv(None);
    app3.handle_key(key(KeyCode::Char('d')));
    app3.handle_key(key(KeyCode::Char('d')));
    assert_blocked_then_undo_unblocks("row_delete", &mut app3, "sam");

    // 4. Header rename (focus Header -> `i` + `X` + `Enter`)
    let mut app4 = open_headless_sam_as_tsv(None);
    app4.table_focus = TableFocus::Header;
    app4.handle_key(key(KeyCode::Char('i')));
    app4.handle_key(key(KeyCode::Char('X')));
    app4.handle_key(key(KeyCode::Enter));
    assert!(app4.table.has_edited_front_matter());
    assert_blocked_then_undo_unblocks("header_rename", &mut app4, "sam");

    // 5. Metadata edit (TSV with `#` metadata banner -> MetaDetail -> `i` + `X` + `Esc` + `q`)
    let meta_tsv = format!("## comment=orig\n{SAM_PAIR}");
    let meta_loaded = DataTable::from_stdin_with_format(
        meta_tsv.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Tsv,
        false,
        false,
    )
    .unwrap();
    let mut app5 = App::new(meta_loaded.table, None, None);
    app5.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Tsv,
            plain_opts: LoadOptions::default(),
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: true,
            source_path: None,
            canonical_source_path: None,
        },
        FiletypeSource::Explicit,
        None,
    );
    assert!(!app5.table.meta_lines().is_empty());
    app5.table_focus = TableFocus::MetaBanner;
    app5.handle_key(key(KeyCode::Enter)); // open MetaDetail
    app5.handle_key(key(KeyCode::Char('i')));
    app5.handle_key(key(KeyCode::Char('X')));
    app5.handle_key(key(KeyCode::Esc)); // commits MetaDetail edit
    app5.handle_key(key(KeyCode::Char('q'))); // close MetaDetail
    assert!(app5.table.has_edited_front_matter());
    assert_blocked_then_undo_unblocks("metadata_edit", &mut app5, "csv");

    // 6. Row-role change (`apply_row_role`)
    let mut app6 = open_headless_sam_as_tsv(None);
    app6.apply_row_role(0, super::row_roles::RowRole::Data).unwrap();
    assert!(app6.table.row_layout().edited);
    assert_blocked_then_undo_unblocks("row_role", &mut app6, "sam");

    // 7a. Derived column via `:addcol`
    let mut app7a = open_headless_sam_as_tsv(None);
    super::ex::execute_ex_command(&mut app7a, "addcol extra = 1").unwrap();
    assert!(app7a.table.has_extra_cols());
    assert_blocked_then_undo_unblocks("addcol", &mut app7a, "sam");

    // 7b. Derived column via `:unpack`
    let mut app7b = open_headless_sam_as_tsv(None);
    super::ex::execute_ex_command(&mut app7b, "set ft=sam").unwrap();
    super::ex::execute_ex_command(&mut app7b, "unpack +tags:NM").unwrap();
    assert!(app7b.table.has_extra_cols());
    assert_blocked_then_undo_unblocks("unpack", &mut app7b, "tsv");

    // 8. Buffer replacement (`push_replacement_buffer` / Vim buffer replace / genomic replace)
    let mut app8 = open_headless_sam_as_tsv(None);
    let replacement = DataTable::from_reader(
        b"colA\tcolB\n1\t2\n".as_slice(),
        false,
        LoadOptions::default(),
    )
    .unwrap();
    app8.replace_genomic_table(replacement, "Buffer replace".into());
    assert!(app8.history.has_edited_buffer());
    assert_blocked_then_undo_unblocks("buffer_replace", &mut app8, "sam");

    // 9. Substitution / buffer edit (`:%s/...`)
    let mut app9 = open_headless_sam_as_tsv(None);
    super::ex::execute_ex_command(&mut app9, "%s/pair01/pair99/g").unwrap();
    assert!(app9.table.has_cell_edits());
    assert_blocked_then_undo_unblocks("substitute", &mut app9, "sam");
}

#[test]
fn t09_invalid_sam_refusal_invariants_metabanner_and_dot_semantics() {
    // 1. Invalid SAM opened as TSV -> `:set ft=sam` rejected cleanly with full negative invariants
    let bad_tsv = b"gene\tscore\nTP53\t10\nEGFR\t20\n";
    let loaded = DataTable::from_stdin_with_format(
        bad_tsv.as_slice(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Tsv,
        false,
        false,
    )
    .unwrap();
    let mut app = App::new(loaded.table, None, None);
    app.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Tsv,
            plain_opts: LoadOptions::default(),
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: true,
            source_path: None,
            canonical_source_path: None,
        },
        FiletypeSource::Explicit,
        None,
    );
    // Create a redo frame + a real last_table_edit (`.`) before trying rejected mutating `:set ft=sam`
    app.handle_key(key(KeyCode::Char('d')));
    app.handle_key(key(KeyCode::Char('d')));
    assert!(app.last_table_edit.is_some());
    app.handle_key(key(KeyCode::Char('u'))); // undo dd so table is clean, redo is available, and `.` is populated
    assert!(app.history.can_redo());
    assert!(app.last_table_edit.is_some());
    app.cursor = (1, 1);
    app.table_focus = TableFocus::Header;

    // `:set ft?` preserves BOTH `TableFocus::Header` AND `.` (`last_table_edit`)
    let q_cmd = super::CommandState {
        input: "set ft?".into(),
        ..Default::default()
    };
    app.run_command(&q_cmd, "set ft?").unwrap();
    assert_eq!(app.table_focus, TableFocus::Header);
    assert!(app.last_table_edit.is_some(), ":set ft? must preserve `.`");

    // Same-value `:set ft=tsv` preserves `.`, redo, and step_position()
    let step_before = app.history.step_position();
    let same_cmd = super::CommandState {
        input: "set ft=tsv".into(),
        ..Default::default()
    };
    app.run_command(&same_cmd, "set ft=tsv").unwrap();
    assert!(app.last_table_edit.is_some(), "same-value :set ft= must preserve `.`");
    assert!(app.history.can_redo(), "same-value :set ft= must preserve redo");
    assert_eq!(app.history.step_position(), step_before);

    // Rejected mutating `:set ft=sam` on non-SAM clears `.` WITHOUT truncating redo or mutating table/cursor/focus
    let err = super::ex::execute_ex_command(&mut app, "set ft=sam").unwrap_err();
    assert!(err.contains("Invalid SAM"), "err={err}");
    assert_eq!(app.table.bio_format(), BioFormat::Standard);
    assert_eq!(app.table.num_rows(), 2);
    assert_eq!(app.cursor, (1, 1));
    assert_eq!(app.table_focus, TableFocus::Header);
    assert!(app.history.can_redo(), "rejected :set ft=sam must NOT truncate redo");
    assert!(app.last_table_edit.is_none(), "rejected mutating :set ft=sam must clear `.`");

    // 2. `:set ft?` preserves `TableFocus::MetaBanner(0)` on a headed SAM table
    let headed = format!("@HD\tVN:1.6\n{SAM_PAIR}");
    let sam_tbl = DataTable::from_stdin_with_format(
        headed.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Sam,
        false,
        false,
    )
    .unwrap()
    .table;
    let mut app_meta = App::new(sam_tbl, None, None);
    app_meta.table_focus = TableFocus::MetaBanner;
    app_meta.run_command(&q_cmd, "set ft?").unwrap();
    assert_eq!(
        app_meta.table_focus,
        TableFocus::MetaBanner,
        ":set ft? must preserve MetaBanner focus"
    );

    // 3. Live diagnostic catches `:set ftt=sam`
    let typo_draft = super::CommandState {
        input: "set ftt=sam".into(),
        ..Default::default()
    };
    assert!(
        super::ex::diagnostic::inspect(&app, &typo_draft).is_some(),
        "live diagnostic must flag :set ftt=sam"
    );

    // 4. Interactive Mode::Command preserves draft input on rejected `:set ft=bam<Enter>`
    app.handle_key(key(KeyCode::Char(':')));
    for ch in "set ft=bam".chars() {
        app.handle_key(key(KeyCode::Char(ch)));
    }
    app.handle_key(key(KeyCode::Enter));
    assert!(
        matches!(
            &app.mode,
            Mode::Command(cmd) if cmd.input == "set ft=bam" && cmd.last_error.is_some()
        ),
        "rejected interactive :set ft=bam must stay in Command mode with draft preserved: {:?}",
        app.mode
    );
    app.handle_key(key(KeyCode::Esc));
}

#[test]
fn t10_protected_sam_write_symlink_and_detached_saved_paths() {
    let dir = tempfile::tempdir().unwrap();
    let sam_path = dir.path().join("reads.sam");
    let alias_txt = dir.path().join("alias_link.txt");
    let alias_sam = dir.path().join("alias_link.sam");
    let copy_a = dir.path().join("A.tsv");
    let copy_b = dir.path().join("B.tsv");
    let headed = format!("@HD\tVN:1.6\n{SAM_PAIR}");
    std::fs::write(&sam_path, &headed).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&sam_path, &alias_txt).unwrap();
        std::os::unix::fs::symlink(&sam_path, &alias_sam).unwrap();
    }

    let loaded =
        DataTable::from_path_with_format(&sam_path, LoadOptions::default(), InputFormat::Auto, false)
            .unwrap();
    let mut app = App::new(loaded.table, Some(sam_path.clone()), None);
    app.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Auto,
            plain_opts: LoadOptions::default(),
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: false,
            source_path: Some(sam_path.clone()),
            canonical_source_path: std::fs::canonicalize(&sam_path).ok(),
        },
        loaded.filetype_source,
        Some(ProtectedSource::from_path(&sam_path, BioFormat::Sam)),
    );

    // 1. `:sam write!` onto protected source AND `.sam` symlink alias refused
    let err_sw = super::ex::execute_ex_command(&mut app, &format!("sam write! {}", sam_path.display()))
        .unwrap_err();
    assert!(err_sw.contains("native SAM source"), "err={err_sw}");
    #[cfg(unix)]
    {
        let err_sw_alias =
            super::ex::execute_ex_command(&mut app, &format!("sam write! {}", alias_sam.display()))
                .unwrap_err();
        assert!(err_sw_alias.contains("native SAM source"), "err={err_sw_alias}");
    }

    // 2. `.sam` -> `:set ft=tsv` -> `:w! reads.sam` AND `:w! symlink_alias.txt` refused, bytes untouched
    super::ex::execute_ex_command(&mut app, "set ft=tsv").unwrap();
    let err_w = super::ex::execute_ex_command(&mut app, &format!("w! {}", sam_path.display())).unwrap_err();
    assert!(err_w.contains("native SAM source"), "err={err_w}");
    #[cfg(unix)]
    {
        let err_w_alias =
            super::ex::execute_ex_command(&mut app, &format!("w! {}", alias_txt.display())).unwrap_err();
        assert!(err_w_alias.contains("native SAM source"), "err={err_w_alias}");
    }
    assert_eq!(std::fs::read_to_string(&sam_path).unwrap(), headed);

    // 3. `detached_saved_paths`: `:saveas A.tsv` -> `:set ft=sam` -> `:saveas B.tsv` keeps A.tsv protected
    super::ex::execute_ex_command(&mut app, &format!("saveas {}", copy_a.display())).unwrap();
    super::ex::execute_ex_command(&mut app, "set ft=sam").unwrap();
    super::ex::execute_ex_command(&mut app, &format!("saveas {}", copy_b.display())).unwrap();
    assert!(
        app.detached_saved_paths.iter().any(|p| p == &copy_a),
        "A.tsv must remain tracked in detached_saved_paths: {:?}",
        app.detached_saved_paths
    );
    let err_reopen_a = super::ex::execute_ex_command(&mut app, &format!("e {}", copy_a.display())).unwrap_err();
    assert!(
        err_reopen_a.contains("save target"),
        "detached saved copy A.tsv should be guarded from :e re-entry: {err_reopen_a}"
    );
}

#[test]
fn t11_row_copy_owner_jump_list_view_epoch_and_row_cache_eviction() {
    // 1. Prove `row_copy_owner` rotation blocks hidden-field structural restore EVEN when switching
    // TSV -> CSV -> TSV back to identical schema (same width, same column names `a, b, c`)!
    let tsv_raw = "a\tb\tc\n1\t2\thidden_secret\n3\t4\tkeep_me\n";
    let tsv_out = DataTable::from_stdin_with_format(
        tsv_raw.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Tsv,
        false,
        false,
    )
    .unwrap();
    let mut app_owner = App::new(tsv_out.table, None, None);
    app_owner.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Tsv,
            plain_opts: LoadOptions::default(),
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: true,
            source_path: None,
            canonical_source_path: None,
        },
        FiletypeSource::Explicit,
        None,
    );
    super::ex::execute_ex_command(&mut app_owner, "cut 1,2").unwrap();
    let owner_before = Arc::clone(&app_owner.row_copy_owner);
    app_owner.handle_key(key(KeyCode::Char('y')));
    app_owner.handle_key(key(KeyCode::Char('y')));
    assert!(
        app_owner
            .grid_yank
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|y| y.hidden_count() == 1),
        "yy with hidden column `c` must capture 1 hidden field"
    );
    super::ex::execute_ex_command(&mut app_owner, "set ft=csv").unwrap();
    super::ex::execute_ex_command(&mut app_owner, "set ft=tsv").unwrap();
    assert!(
        !Arc::ptr_eq(&owner_before, &app_owner.row_copy_owner),
        "row_copy_owner must rotate on filetype switch"
    );
    // Paste with `p`: inserts row with ONLY visible fields (`1`, `2`); hidden `hidden_secret` MUST NOT restore!
    app_owner.handle_key(key(KeyCode::Char('p')));
    assert_eq!(app_owner.table.num_rows(), 3);
    assert_eq!(app_owner.table.cell(1, 0), "1");
    assert_eq!(app_owner.table.cell(1, 1), "2");
    assert_eq!(
        app_owner.table.cell(1, 2),
        "",
        "hidden_secret must NOT be structurally restored after row_copy_owner rotation"
    );
    // Plain-text clipboard paste (`paste_input`) still works cleanly after switch
    app_owner.handle_key(key(KeyCode::Char('u'))); // undo p
    app_owner.cursor = (0, 0);
    app_owner.paste_input("plain_a\tplain_b");
    assert_eq!(app_owner.table.cell(0, 0), "plain_a");
    assert_eq!(app_owner.table.cell(0, 1), "plain_b");

    // 2. Real non-tautological Jump list (`Ctrl+o`) clearing on a 3-row table, `view_epoch` advance,
    // and 16-frame row cache eviction + rematerialization across >18 switches and undo/redo
    let three_reads = concat!(
        "pair01\t99\tchr1\t101\t60\t4M\t=\t151\t54\tACGT\tIIII\tNM:i:0\n",
        "pair02\t147\tchr1\t151\t45\t4M\t=\t101\t-54\tTGCA\tIIII\tNM:i:1\n",
        "pair03\t16\tchr1\t201\t30\t4M\t*\t0\t0\tGGGG\tIIII\tNM:i:2\n",
    );
    let sam3 = DataTable::from_stdin_with_format(
        three_reads.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Sam,
        false,
        false,
    )
    .unwrap();
    let mut app = App::new(sam3.table, None, None);
    app.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Sam,
            plain_opts: LoadOptions::default(),
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: true,
            source_path: None,
            canonical_source_path: None,
        },
        FiletypeSource::Explicit,
        None,
    );
    // Jump from row 0 -> row 2 (`G`) and PROVE `Ctrl+o` actually jumps back to row 0 before switching!
    assert_eq!(app.cursor.0, 0);
    app.handle_key(key(KeyCode::Char('G')));
    assert_eq!(app.cursor.0, 2);
    app.handle_key(ctrl('o'));
    assert_eq!(app.cursor.0, 0, "precondition: Ctrl+o must jump back to row 0 before switch");
    app.handle_key(key(KeyCode::Char('G'))); // jump back to row 2 so jump_list is non-empty
    assert_eq!(app.cursor.0, 2);

    let epoch_before = app.view_epoch;
    super::ex::execute_ex_command(&mut app, "set ft=tsv").unwrap();
    app.cursor = (1, 0);
    app.handle_key(ctrl('o'));
    assert_eq!(app.cursor, (1, 0), "jump_list must be cleared on switch");
    assert_ne!(app.view_epoch, epoch_before, "view_epoch must advance on switch");
    super::ex::execute_ex_command(&mut app, "set ft=sam").unwrap();

    // 2. 16-frame row cache eviction + rematerialization across >18 switches & undo/redo
    for i in 0..18 {
        let cmd = if i % 2 == 0 { "set ft=tsv" } else { "set ft=sam" };
        super::ex::execute_ex_command(&mut app, cmd).unwrap();
    }
    assert_eq!(app.table.bio_format(), BioFormat::Sam);
    assert_eq!(app.table.cell(0, 0), "pair01");
    assert_eq!(app.table.cell(1, 1), "147");
    for _ in 0..18 {
        app.handle_key(key(KeyCode::Char('u')));
    }
    assert_eq!(app.table.bio_format(), BioFormat::Sam);
    assert_eq!(app.table.cell(0, 0), "pair01");
    assert_eq!(app.table.cell(1, 1), "147");
}

#[test]
fn t14_drilldown_cli_prefix_ops_and_buffer_switch_isolation() {
    let dir = tempfile::tempdir().unwrap();

    // 1. Inside drilldown (`:group` + `Enter`): `:set ft=` rejected, `:set ft?` allowed
    let mut app_dd = open_headless_sam_as_tsv(None);
    super::ex::execute_ex_command(&mut app_dd, "set ft=sam").unwrap();
    super::ex::execute_ex_command(&mut app_dd, "group QNAME").unwrap();
    app_dd.handle_key(key(KeyCode::Enter)); // enter drilldown
    assert!(app_dd.history.is_in_drilldown());
    let err_dd = super::ex::execute_ex_command(&mut app_dd, "set ft=tsv").unwrap_err();
    assert!(err_dd.contains("drilldown"), "err={err_dd}");
    super::ex::execute_ex_command(&mut app_dd, "set ft?").unwrap();
    assert!(app_dd.status_msg.as_deref().unwrap().contains("filetype=sam"));

    // 2. CLI prefix ops non-empty: `:set ft=` rejected
    let mut app_cli = open_headless_sam_as_tsv(None);
    let mut next_view = app_cli.view().clone();
    next_view.cli_prefix_ops.push(crate::ops::PipelineOp::Head(5));
    app_cli.push_view(next_view);
    let err_cli = super::ex::execute_ex_command(&mut app_cli, "set ft=sam").unwrap_err();
    assert!(err_cli.contains("CLI startup operations"), "err={err_cli}");

    // 3. `:e other.tsv` does NOT leak `ft=sam` from buffer 1 into buffer 2
    let sam_txt = dir.path().join("buf1.txt");
    let other_tsv = dir.path().join("other.tsv");
    std::fs::write(&sam_txt, SAM_PAIR).unwrap();
    std::fs::write(&other_tsv, "gene\tscore\nTP53\t10\n").unwrap();
    let mut app_buf = open_headless_sam_as_tsv(Some(sam_txt));
    super::ex::execute_ex_command(&mut app_buf, "set ft=sam").unwrap();
    assert_eq!(app_buf.table.bio_format(), BioFormat::Sam);
    super::ex::execute_ex_command(&mut app_buf, &format!("e {}", other_tsv.display())).unwrap();
    assert_eq!(app_buf.table.bio_format(), BioFormat::Standard);
    assert_eq!(app_buf.current_input_format, InputFormat::Auto);
    // 4. TUI Excel workbook and ZIP archive member refuse `:set ft=` and allow `:set ft?`
    let xl_tbl = DataTable::from_reader(b"a\tb\n1\t2\n".as_slice(), false, LoadOptions::default()).unwrap();
    let mut app_xl = App::new(xl_tbl, Some(dir.path().join("book.xlsx")), None);
    app_xl.excel_meta = Some(crate::excel::ExcelWorkbookMeta {
        path: dir.path().join("book.xlsx"),
        sheets: vec!["Sheet1".into()],
        active_index: 0,
        has_header: true,
    });
    assert!(super::ex::execute_ex_command(&mut app_xl, "set ft=tsv").is_err());
    super::ex::execute_ex_command(&mut app_xl, "set ft?").unwrap();
    assert!(app_xl.status_msg.as_deref().unwrap().contains("filetype=xlsx"));

    let zip_tbl = DataTable::from_reader(b"a\tb\n1\t2\n".as_slice(), false, LoadOptions::default()).unwrap();
    let mut app_zip = App::new(zip_tbl, Some(dir.path().join("data.zip")), None);
    app_zip.member = Some(super::archive::Member {
        name: "inner.tsv".into(),
        _workbook: None,
    });
    assert!(super::ex::execute_ex_command(&mut app_zip, "set ft=csv").is_err());
    super::ex::execute_ex_command(&mut app_zip, "set ft?").unwrap();
    assert!(app_zip.status_msg.as_deref().unwrap().contains("filetype=zip"));

    // 5. Auto-detected headless SAM (`FiletypeSource::Records`, no manual `:set ft=sam`) emits `--filetype sam` in `:cli`
    let auto_sam = DataTable::from_stdin_with_format(
        SAM_PAIR.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Auto,
        false,
        true,
    )
    .unwrap();
    assert_eq!(auto_sam.filetype_source, FiletypeSource::Records);
    let mut app_auto = App::new(auto_sam.table, None, None);
    app_auto.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Auto,
            plain_opts: LoadOptions::default(),
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: true,
            source_path: None,
            canonical_source_path: None,
        },
        auto_sam.filetype_source,
        None,
    );
    super::ex::execute_ex_command(&mut app_auto, "cli").unwrap();
    assert!(
        app_auto
            .last_yanked
            .as_deref()
            .is_some_and(|c| c.contains("--filetype sam")),
        "auto-detected headless SAM :cli must emit --filetype sam: {:?}",
        app_auto.last_yanked
    );
}

#[test]
fn t17_t18_reordered_dup_flag_empty_fold_narrow_scroll_collapse_pan_and_filter() {
    let dir = tempfile::tempdir().unwrap();
    let rich_sam = concat!(
        "r_all\t65535\tchr1\t101\t60\t4M\t=\t151\t54\tACGT\tIIII\tNM:i:0\n",
        "r_99\t99\tchr1\t201\t60\t4M\t=\t251\t54\tACGT\tIIII\tNM:i:1\n",
    );
    let sam_tbl = DataTable::from_stdin_with_format(
        rich_sam.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Sam,
        false,
        false,
    )
    .unwrap()
    .table;
    let mut app = App::new(sam_tbl, None, None);
    app.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Sam,
            plain_opts: LoadOptions::default(),
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: true,
            source_path: None,
            canonical_source_path: None,
        },
        FiletypeSource::Explicit,
        None,
    );

    // T17a: Reordered AND duplicated FLAG columns (`:cut RNAME,FLAG,QNAME,FLAG`) both trigger FLAG bar
    super::ex::execute_ex_command(&mut app, "cut RNAME,FLAG,QNAME,FLAG").unwrap();
    app.status_msg = None;
    for col in [1usize, 3usize] {
        app.cursor = (1, col);
        let bottom = render_lines(&mut app, 110, 20).pop().unwrap();
        assert!(
            bottom.contains("FLAG 99") && bottom.contains("Enter:explain"),
            "duplicated/reordered FLAG at visual col {col} failed: {bottom}"
        );
    }
    app.cursor = (1, 0); // RNAME -> no FLAG bar
    assert!(!render_lines(&mut app, 110, 20).pop().unwrap().contains("FLAG 99"));

    // T17b: Narrow screen (`width = 40`) renders FLAG summary with ellipsis `…` + `Enter:explain`
    app.cursor = (1, 1);
    let narrow_bottom = render_lines(&mut app, 40, 16).pop().unwrap();
    assert!(
        narrow_bottom.contains("99") && narrow_bottom.contains('…') && narrow_bottom.contains("Enter:explain"),
        "narrow screen FLAG bottom={narrow_bottom:?}"
    );

    // T17c: Filtered-to-empty SAM never panics or shows stale FLAG preview
    super::ex::execute_ex_command(&mut app, "filter $MAPQ > 999").unwrap();
    app.status_msg = None;
    let empty_bottom = render_lines(&mut app, 110, 16).pop().unwrap();
    assert!(!empty_bottom.contains("FLAG 99") && !empty_bottom.contains("Enter:explain"));
    app.handle_key(key(KeyCode::Char('u'))); // undo filter
    app.handle_key(key(KeyCode::Char('u'))); // undo cut

    // T17d: SAM -> `:set ft=tsv` hides FLAG preview; `u` restores it
    app.cursor = (1, 1);
    super::ex::execute_ex_command(&mut app, "set ft=tsv").unwrap();
    app.status_msg = None;
    app.cursor = (0, 1);
    assert!(!render_lines(&mut app, 110, 16).pop().unwrap().contains("Enter:explain"));
    app.handle_key(key(KeyCode::Char('u')));
    app.status_msg = None;
    app.cursor = (1, 1);
    assert!(render_lines(&mut app, 110, 16).pop().unwrap().contains("FLAG 99"));

    // T17e: Collapsed diff fold marker NEVER shows FLAG preview
    let mut big_a = String::from("@HD\tVN:1.6\n");
    let mut big_b = String::from("@HD\tVN:1.6\n");
    for i in 0..20 {
        let line = format!("r{i}\t99\tchr1\t{}\t60\t4M\t=\t151\t54\tACGT\tIIII\tNM:i:0\n", i + 1);
        big_a.push_str(&line);
        if i == 19 {
            big_b.push_str(&line.replace("\t99\t", "\t83\t"));
        } else {
            big_b.push_str(&line);
        }
    }
    let pa = dir.path().join("fold_a.sam");
    let pb = dir.path().join("fold_b.sam");
    std::fs::write(&pa, &big_a).unwrap();
    std::fs::write(&pb, &big_b).unwrap();
    let ta = DataTable::from_path_with_format(&pa, LoadOptions::default(), InputFormat::Auto, false)
        .unwrap()
        .table;
    let mut diff_app = App::new(ta, Some(pa.clone()), None);
    super::ex::execute_ex_command(&mut diff_app, &format!("diffsplit {}", pb.display())).unwrap();
    // Collapse unchanged prefix with `zi` so row 0 becomes the collapsed fold marker
    diff_app.handle_key(key(KeyCode::Char('z')));
    diff_app.handle_key(key(KeyCode::Char('i')));
    diff_app.active_table_mut().cursor = (0, 1);
    diff_app.active_table_mut().status_msg = None;
    let fold_screen = render_lines(&mut diff_app, 120, 24).join("\n");
    assert!(
        fold_screen.contains("unchanged") && !fold_screen.contains("FLAG 99"),
        "collapsed diff fold row must NOT show FLAG preview:\n{fold_screen}"
    );

    // T18: RowDetail scroll (`J`/`K`) on short viewport with `FLAG = 65535`, `[`/`]` reset,
    // `j`/`k` collapse & re-expand, `h`/`l`/`w` pan/restore, no duplicate inline annotation, `=` filter!
    app.cursor = (0, 1); // row 0 has FLAG = 65535 (12 bits + reserved)
    app.handle_key(key(KeyCode::Enter));
    assert!(matches!(app.mode, Mode::RowDetail(_)));

    // Render on wide viewport (110x24) first to verify focused FLAG does NOT duplicate inline
    // `row.annotation` (` · paired` / ` · mapped` / ` · unmapped`) that appears when unfocused!
    let wide_focused = render_lines(&mut app, 110, 24).join("\n");
    let flag_header_lines: Vec<&str> = wide_focused
        .lines()
        .filter(|l| l.contains("FLAG") && l.contains("65535"))
        .collect();
    assert!(
        !flag_header_lines.is_empty(),
        "expected focused FLAG header row in wide RowDetail:\n{wide_focused}"
    );
    assert!(
        flag_header_lines
            .iter()
            .all(|l| !l.contains(" · paired") && !l.contains(" · mapped") && !l.contains(" · unmapped")),
        "focused FLAG row must not duplicate inline annotation: {flag_header_lines:?}"
    );

    // Render on short viewport (70x10) so FLAG 65535 overflows the detail box vertically
    let before_scroll = render_lines(&mut app, 70, 10).join("\n");
    assert!(before_scroll.contains("65535  (0xffff)"), "before_scroll:\n{before_scroll}");

    // Press `J` to scroll down inside RowDetail -> value_scroll advances and view changes!
    app.handle_key(key(KeyCode::Char('J')));
    app.handle_key(key(KeyCode::Char('J')));
    let scroll_after_j = match &app.mode {
        Mode::RowDetail(d) => d.value_scroll,
        _ => panic!("expected RowDetail"),
    };
    assert!(scroll_after_j > 0, "J must scroll expanded FLAG breakdown on short viewport");
    let after_scroll = render_lines(&mut app, 70, 10).join("\n");
    assert_ne!(after_scroll, before_scroll, "J scrolling must update rendered modal lines");

    // Press `K` to scroll back up
    app.handle_key(key(KeyCode::Char('K')));
    let scroll_after_k = match &app.mode {
        Mode::RowDetail(d) => d.value_scroll,
        _ => panic!("expected RowDetail"),
    };
    assert!(scroll_after_k < scroll_after_j, "K must scroll back up");

    // Press `]` to switch to row 1 (FLAG=99) -> value_scroll resets to 0!
    app.handle_key(key(KeyCode::Char(']')));
    let scroll_after_next = match &app.mode {
        Mode::RowDetail(d) => d.value_scroll,
        _ => panic!("expected RowDetail"),
    };
    assert_eq!(scroll_after_next, 0, "] must reset value_scroll to 0");
    let row1_modal = render_lines(&mut app, 90, 20).join("\n");
    assert!(row1_modal.contains("99  (0x63)"), "row1_modal:\n{row1_modal}");

    // Press `l`/`h` horizontal pan and `w` wrap toggle restore cleanly
    app.handle_key(key(KeyCode::Char('l')));
    let h_after_l = match &app.mode {
        Mode::RowDetail(d) => d.horizontal_offset,
        _ => panic!("expected RowDetail"),
    };
    assert!(h_after_l.is_some_and(|n| n > 0), "l must pan horizontally: {h_after_l:?}");
    app.handle_key(key(KeyCode::Char('h')));
    app.handle_key(key(KeyCode::Char('w'))); // restore wrapped mode
    let h_after_w = match &app.mode {
        Mode::RowDetail(d) => d.horizontal_offset,
        _ => panic!("expected RowDetail"),
    };
    assert_eq!(h_after_w, None, "w must restore wrapped mode (horizontal_offset=None)");

    // Press `j` to move off FLAG -> collapses bit-by-bit breakdown to single-line inline summary;
    // press `k` -> re-expands bit-by-bit breakdown!
    app.handle_key(key(KeyCode::Char('j')));
    let collapsed = render_lines(&mut app, 90, 20).join("\n");
    assert!(
        !collapsed.contains("0x20") && !collapsed.contains("0x40") && collapsed.contains("99 · mapped"),
        "moving off FLAG with j must collapse bit breakdown to inline summary:\n{collapsed}"
    );
    app.handle_key(key(KeyCode::Char('k')));
    let reexpanded = render_lines(&mut app, 90, 20).join("\n");
    assert!(
        reexpanded.contains("0x20") && reexpanded.contains("mate-reverse"),
        "moving back onto FLAG with k must re-expand bit breakdown:\n{reexpanded}"
    );

    // Press `=` inside RowDetail on FLAG (value 99) -> filters table by raw decimal `"99"`, matching 1 row!
    app.handle_key(key(KeyCode::Char('=')));
    assert_eq!(
        app.view().row_indices.len(),
        1,
        "= filter in RowDetail must match raw decimal FLAG=99"
    );
    assert_eq!(app.table.cell(app.view().row_indices[0] as usize, 1), "99");
}

#[test]
fn round2_audit_regressions_p1_p2_p3() {
    let dir = tempfile::tempdir().unwrap();

    // R2-P1a: Ultra-narrow status bar (width 24 in NORMAL, width 29 in COL HEADER) on modified
    // protected SAM must NEVER drop `[+]` or protection indicator in favor of Row/Col!
    let sam_tbl = DataTable::from_stdin_with_format(
        SAM_PAIR.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Sam,
        false,
        false,
    )
    .unwrap()
    .table;
    let mut app_sam = App::new(sam_tbl, Some(std::path::PathBuf::from("reads.sam")), None);
    super::ex::execute_ex_command(&mut app_sam, "filter $MAPQ >= 50").unwrap();
    let status24 = &render_lines(&mut app_sam, 24, 10)[8];
    assert!(
        status24.contains("[+]") && (status24.contains("[Protected]") || status24.contains("[RO]")),
        "R2-P1a width=24 NORMAL dropped badges: {status24:?}"
    );
    app_sam.table_focus = TableFocus::Header;
    let status29_hdr = &render_lines(&mut app_sam, 29, 10)[8];
    assert!(
        status29_hdr.contains("[+]")
            && (status29_hdr.contains("[Protected]") || status29_hdr.contains("[RO]")),
        "R2-P1a width=29 COL HEADER dropped badges: {status29_hdr:?}"
    );

    // R2-P1b: Excel workbook at width 34 (typical vertical diffsplit pane) keeps protection + `[+]`
    let xl_tbl = DataTable::from_reader(b"a\tb\n1\t2\n".as_slice(), false, LoadOptions::default()).unwrap();
    let mut app_xl = App::new(xl_tbl, Some(std::path::PathBuf::from("book.xlsx")), None);
    app_xl.excel_meta = Some(crate::excel::ExcelWorkbookMeta {
        path: std::path::PathBuf::from("book.xlsx"),
        sheets: vec!["Sheet1".into()],
        active_index: 0,
        has_header: true,
    });
    super::ex::execute_ex_command(&mut app_xl, "filter $a == '1'").unwrap();
    let status34_xl = &render_lines(&mut app_xl, 34, 10)[8];
    assert!(
        status34_xl.contains("[+]")
            && (status34_xl.contains("[Original protected]")
                || status34_xl.contains("[Protected]")
                || status34_xl.contains("[RO]")),
        "R2-P1b width=34 Excel dropped badges: {status34_xl:?}"
    );

    // R2-P2: `.tsv` file containing CSV payload sniffed to `,` must report `Delimiter`, NOT `Extension`
    let misleading_tsv = dir.path().join("actually_csv.tsv");
    std::fs::write(&misleading_tsv, "a,b\n1,2\n3,4\n").unwrap();
    let base_opts = LoadOptions::default();
    let sniffed_opts = LoadOptions {
        delimiter: crate::table::detect_file_delimiter(&misleading_tsv, base_opts),
        ..base_opts
    };
    assert_eq!(sniffed_opts.delimiter, b',');
    let out_p2 =
        DataTable::from_path_with_format(&misleading_tsv, sniffed_opts, InputFormat::Auto, false)
            .unwrap();
    assert_eq!(
        out_p2.filetype_source,
        FiletypeSource::Delimiter,
        "R2-P2: sniffed CSV inside .tsv must report Delimiter, not Extension"
    );
    let mut app_p2 = App::new(out_p2.table, Some(misleading_tsv.clone()), None);
    app_p2.configure_input_context(
        InputOrigin {
            requested_format: InputFormat::Auto,
            plain_opts: base_opts,
            explicit_delimiter: false,
            explicit_header: None,
            explicit_quote: None,
            is_stdin: false,
            source_path: Some(misleading_tsv.clone()),
            canonical_source_path: std::fs::canonicalize(&misleading_tsv).ok(),
        },
        out_p2.filetype_source,
        Some(ProtectedSource::from_path(&misleading_tsv, BioFormat::Standard)),
    );
    super::ex::execute_ex_command(&mut app_p2, "set ft=tsv").unwrap();
    super::ex::execute_ex_command(&mut app_p2, "set ft=auto").unwrap();
    assert_eq!(
        app_p2.current_filetype_source,
        FiletypeSource::Delimiter,
        "R2-P2: :set ft=auto on comma-delimited .tsv must report Delimiter"
    );

    // R2-P3: Unfocused RowDetail FLAG annotation agrees with focused `parse_flag_cell` on `+99` and ` 99 `
    let sam_p3 = DataTable::from_stdin_with_format(
        SAM_PAIR.as_bytes(),
        crate::compress::Compression::None,
        LoadOptions::default(),
        InputFormat::Sam,
        false,
        false,
    )
    .unwrap()
    .table;
    let mut app_p3 = App::new(sam_p3, None, None);
    // Edit row 0 FLAG to `+99` and row 1 FLAG to ` 99 `
    app_p3.cursor = (0, 1);
    app_p3.paste_input("+99");
    app_p3.cursor = (1, 1);
    app_p3.paste_input(" 99 ");
    // Open RowDetail on row 0 focused on QNAME (so FLAG is unfocused): `+99` must NOT get inline annotation!
    app_p3.cursor = (0, 0);
    app_p3.handle_key(key(KeyCode::Enter));
    let modal_plus = render_lines(&mut app_p3, 110, 20).join("\n");
    assert!(
        !modal_plus.contains("+99 ·"),
        "R2-P3: invalid `+99` must not receive unfocused inline annotation:\n{modal_plus}"
    );
    app_p3.handle_key(key(KeyCode::Char('q')));
    // Open RowDetail on row 1 focused on QNAME: ` 99 ` MUST receive valid inline annotation!
    app_p3.cursor = (1, 0);
    app_p3.handle_key(key(KeyCode::Enter));
    let modal_ws = render_lines(&mut app_p3, 110, 20).join("\n");
    assert!(
        modal_ws.contains("99") && modal_ws.contains("· mapped, primary"),
        "R2-P3: whitespace-padded ` 99 ` should receive consistent inline annotation:\n{modal_ws}"
    );
}
