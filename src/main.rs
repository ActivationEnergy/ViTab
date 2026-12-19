mod diff_cli;

use std::io::{self, BufReader, Cursor, IsTerminal, Read, Write};
use std::path::Path;
use std::process::ExitCode;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;
use unicode_width::UnicodeWidthStr;

use vitab::cli::{
    CliError, ThemeMode, completion_script, dynamic_complete, parse_args, usage_text,
};
use vitab::excel::{ExcelWorkbookMeta, is_excel_path, list_sheets, load_excel_sheet};
use vitab::filetype::{FiletypeSource, InputFormat, InputOrigin, ProtectedSource};
#[cfg(test)]
use vitab::ops::run_pipeline;
use vitab::ops::{OpsError, run_pipeline_with_reports};
use vitab::sanitize_tty_text;
use vitab::table::{DataTable, LoadOptions, delimiter_label, detect_delimiter, detect_file_delimiter};
use vitab::tui::{App, build_tui_app, run_tui};
use vitab::writer::{ExportScope, write_delimited, write_pretty};

fn write_stdout_or_clean(text: &str) -> Result<(), RunExit> {
    let mut out = io::stdout().lock();
    match out.write_all(text.as_bytes()).and_then(|()| out.flush()) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Err(RunExit::Clean),
        Err(e) => Err(RunExit::Error(e.to_string())),
    }
}

fn write_stderr_report(msg: &str) {
    let mut err = io::stderr().lock();
    let line = if err.is_terminal() {
        format!("{}\n", sanitize_tty_text(msg))
    } else {
        format!("{msg}\n")
    };
    let _ = err.write_all(line.as_bytes());
}

struct LoadNotice {
    done: mpsc::Sender<()>,
    thread: Option<thread::JoinHandle<()>>,
}

impl LoadNotice {
    fn start() -> Option<Self> {
        let mut stderr = io::stderr();
        if !stderr.is_terminal() {
            return None;
        }
        let (done, waiting) = mpsc::channel();
        let thread = thread::Builder::new().name("vitab-loading".into()).spawn(move || {
            show_slow_load_notice(&waiting, Duration::from_millis(250), &mut stderr);
        }).ok()?;
        Some(Self { done, thread: Some(thread) })
    }
}

impl Drop for LoadNotice {
    fn drop(&mut self) {
        let _ = self.done.send(());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn show_slow_load_notice(done: &mpsc::Receiver<()>, delay: Duration, stderr: &mut impl Write) {
    if done.recv_timeout(delay) != Err(mpsc::RecvTimeoutError::Timeout) {
        return;
    }
    let written = stderr.write_all(b"Loading input...").and_then(|()| stderr.flush());
    if written.is_ok() {
        let _ = done.recv();
        let _ = stderr.write_all(b"\r\x1b[K").and_then(|()| stderr.flush());
    }
}

fn main() -> ExitCode {
    let mut invocation = std::env::args_os();
    let program = invocation.next();
    // Read the name used to invoke the program so a symlink can select diff mode.
    if let Some(name @ (diff_cli::COMMAND_NAME | "vitabdiff")) = program
        .as_deref()
        .and_then(|name| Path::new(name).file_stem())
        .and_then(|name| name.to_str())
    {
        return diff_cli::dispatch(name, std::env::args().skip(1));
    }
    if invocation.next().is_some_and(|arg| arg == "--diff") {
        return diff_cli::dispatch(diff_cli::COMMAND_NAME, std::env::args().skip(2));
    }
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(RunExit::Clean) => ExitCode::SUCCESS,
        Err(RunExit::UsageError(msg)) => {
            write_stderr_report(&format!("vitab: {msg}"));
            ExitCode::from(2)
        }
        Err(RunExit::Error(msg)) => {
            write_stderr_report(&format!("vitab: {msg}"));
            ExitCode::FAILURE
        }
        Err(RunExit::FilterSyntax { expression, source }) => {
            let msg = sanitize_tty_text(&source.to_string());
            let mut err = io::stderr().lock();
            let _ = writeln!(err, "vitab: {msg}");
            if let Some(prefix) = source.byte_position().and_then(|pos| expression.get(..pos)) {
                let width = sanitize_tty_text(prefix).width();
                let _ = writeln!(err, "  {}\n  {:width$}^", sanitize_tty_text(&expression), "");
            }
            ExitCode::FAILURE
        }
    }
}

enum RunExit {
    Clean,
    UsageError(String),
    Error(String),
    FilterSyntax { expression: String, source: vitab::expr::ExprError },
}

fn version_text(program: &str) -> String {
    format!(
        "{program} {} (build {}, git {}, {})\n",
        env!("CARGO_PKG_VERSION"),
        env!("VITAB_BUILD_TIME"),
        env!("VITAB_BUILD_GIT"),
        env!("VITAB_BUILD_PROFILE"),
    )
}

fn run() -> Result<(), RunExit> {
    if std::env::args_os().len() == 1 && io::stdin().is_terminal() && io::stdout().is_terminal() {
        return write_stdout_or_clean(
            "Open a table   vitab data.tsv\nPreview rows   vitab data.tsv --head 10\nFrom a pipe    cat data.tsv | vitab\nGet help       vitab --help (F1 or :help in the grid)\n",
        );
    }
    let args = match parse_args(std::env::args()) {
        Ok(a) => a,
        Err(CliError::Help) => {
            write_stdout_or_clean(usage_text())?;
            return Err(RunExit::Clean);
        }
        Err(CliError::Version) => {
            write_stdout_or_clean(&version_text("vitab"))?;
            return Err(RunExit::Clean);
        }
        Err(e) => return Err(RunExit::UsageError(e.to_string())),
    };

    if let Some(limit) = args.max_bytes {
        vitab::compress::set_max_decompress_bytes(limit);
    }

    if let Some(shell) = args.completions {
        write_stdout_or_clean(completion_script(shell))?;
        return Ok(());
    }

    if let Some((index, words)) = args.complete_query {
        let mut buf = String::new();
        for cand in dynamic_complete(index, &words) {
            buf.push_str(&cand);
            buf.push('\n');
        }
        write_stdout_or_clean(&buf)?;
        return Ok(());
    }

    let is_stdin = args.file.is_none() || args.file.as_deref() == Some(Path::new("-"));
    if is_stdin && io::stdin().is_terminal() {
        return Err(RunExit::UsageError(
            "no input file specified (pass a file path or pipe data to stdin; try --help)".into(),
        ));
    }

    let plain_delimiter = args.delimiter.unwrap_or_else(|| {
        if is_stdin {
            b'\t'
        } else {
            detect_delimiter(args.file.as_deref().expect("checked non-stdin file"))
        }
    });
    let delimiter = args
        .input_format
        .fixed_delimiter()
        .unwrap_or(plain_delimiter);
    let quote = if args.no_quote { None } else { Some(args.quote) };
    let plain_opts = LoadOptions {
        delimiter: plain_delimiter,
        has_header: args.has_header,
        quote,
    };
    let mut opts = LoadOptions {
        delimiter,
        has_header: args.has_header,
        quote,
    };

    let headless = args.output.is_some()
        || args.pretty.is_some()
        || args.no_tui
        || (!io::stdout().is_terminal() && !args.force_tui);

    if !is_stdin
        && args.file.as_deref().is_some_and(|path| {
            path.is_dir() || path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
        })
    {
        if args.input_format.is_explicit() {
            return Err(RunExit::UsageError(format!(
                "--filetype {} cannot be used with directories or ZIP archives",
                args.input_format.as_str()
            )));
        }
        if headless || args.list_sheets {
            return Err(RunExit::UsageError(
                "Directory and ZIP browsing requires the interactive terminal. Select a table in ViTab or pass a regular file for batch operations.".into(),
            ));
        }
        let mut app = App::browse(&args).map_err(RunExit::Error)?;
        set_startup_theme(&mut app, args.theme);
        return run_tui(app).map_err(|e| RunExit::Error(e.to_string()));
    }

    let head_prefix_limit = if headless && !args.input_format.is_explicit() {
        match args.ops.first() {
            Some(vitab::ops::PipelineOp::Head(n)) => Some(*n),
            _ => None,
        }
    } else {
        None
    };

    let excel_input = !is_stdin && args.file.as_deref().is_some_and(is_excel_path);
    if excel_input && args.input_format.is_explicit() {
        return Err(RunExit::UsageError(format!(
            "--filetype {} cannot override an Excel workbook",
            args.input_format.as_str()
        )));
    }
    if !excel_input && (args.list_sheets || args.sheet.is_some() || args.pick_sheet) {
        let flag = if args.list_sheets {
            "--list-sheets"
        } else if args.pick_sheet {
            "--pick-sheet / --sheet ?"
        } else {
            "--sheet"
        };
        let source = if is_stdin {
            String::new()
        } else {
            format!(", got '{}'", args.file.as_deref().expect("checked non-stdin file").display())
        };
        return Err(RunExit::Error(format!(
            "{flag} requires an Excel input file (.xlsx/.xlsm/.xls/.xlsb/.ods){source}"
        )));
    }
    let loading = LoadNotice::start();
    if args.input_format == InputFormat::Auto
        && args.delimiter.is_none()
        && !excel_input
        && !is_stdin
        && let Some(path) = args.file.as_deref()
    {
        opts.delimiter = detect_file_delimiter(path, opts);
    }
    if headless
        && args.input_format == InputFormat::Auto
        && args.output.is_none()
        && args.pretty.is_none()
        && args.out_delimiter.is_none_or(|out| out == opts.delimiter)
        && let Some(path) = args.file.as_deref().filter(|p| *p != Path::new("-"))
        && let [vitab::ops::PipelineOp::Filter(expr)] = args.ops.as_slice()
        && path.metadata().is_ok_and(|meta| {
            meta.is_file() && meta.len() >= 32 * 1024 * 1024
                && meta.len() <= vitab::compress::max_decompress_bytes() as u64
        })
        && let Some(mut staged) = vitab::bounded_filter::stage_output(path, opts, expr)
            .map_err(|err| RunExit::Error(format!("Could not stage filter output: {err}")))?
    {
        drop(loading);
        let mut stdout = io::stdout().lock();
        return match io::copy(&mut staged, &mut stdout).and_then(|_| stdout.flush()) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Err(RunExit::Clean),
            Err(err) => Err(RunExit::Error(err.to_string())),
        };
    }

    let origin = InputOrigin {
        requested_format: args.input_format,
        plain_opts,
        explicit_delimiter: args.delimiter.is_some(),
        explicit_header: args.explicit_header,
        explicit_quote: args.explicit_quote,
        is_stdin,
        source_path: if is_stdin { None } else { args.file.clone() },
        canonical_source_path: if is_stdin {
            None
        } else {
            args.file.as_deref().and_then(|p| std::fs::canonicalize(p).ok())
        },
    };
    let allow_headless_sam = origin.allows_headless_sam_auto();

    let (table, excel_meta, filetype_source, weak_sam_hint): (
        DataTable,
        Option<ExcelWorkbookMeta>,
        FiletypeSource,
        bool,
    ) = if is_stdin {
        let stdin = io::stdin();
        if args.input_format == InputFormat::Auto
            && args.delimiter.is_some()
            && let Some(rows) = head_prefix_limit
        {
            let t = DataTable::from_stdin_head_prefix(stdin, opts, rows)
                .map_err(|e| RunExit::Error(e.to_string()))?;
            (t, None, FiletypeSource::Explicit, false)
        } else {
            let mut reader = BufReader::new(stdin.lock());
            let (prefix, compression) = vitab::compress::peek_compression(&mut reader)
                .map_err(|e| RunExit::Error(e.to_string()))?;
            let outcome = DataTable::from_stdin_with_format(
                Cursor::new(prefix).chain(reader),
                compression,
                opts,
                args.input_format,
                args.delimiter.is_some(),
                allow_headless_sam,
            )
            .map_err(|e| RunExit::Error(e.to_string()))?;
            (outcome.table, None, outcome.filetype_source, outcome.weak_sam_hint)
        }
    } else {
        let path = args.file.as_deref().expect("checked non-stdin file");
        if excel_input {
            if args.list_sheets {
                let sheets = list_sheets(path).map_err(|e| RunExit::Error(e.to_string()))?;
                drop(loading);
                let is_tty = io::stdout().is_terminal();
                let mut buf = String::new();
                for (idx, name) in sheets.iter().enumerate() {
                    if is_tty {
                        buf.push_str(&format!("{}\t{}\n", idx + 1, sanitize_tty_text(name)));
                    } else {
                        buf.push_str(&format!("{}\t{name}\n", idx + 1));
                    }
                }
                write_stdout_or_clean(&buf)?;
                return Ok(());
            }
            let (t, meta) = load_excel_sheet(path, args.sheet.as_ref(), opts.has_header)
                .map_err(|e| RunExit::Error(e.to_string()))?;
            (t, Some(meta), FiletypeSource::Workbook, false)
        } else if let Some(n) = head_prefix_limit {
            let t = DataTable::from_path_head_prefix(path, opts, args.delimiter.is_some(), n)
                .map_err(|e| RunExit::Error(e.to_string()))?;
            let src = if args.delimiter.is_some() {
                FiletypeSource::Explicit
            } else {
                FiletypeSource::Extension
            };
            (t, None, src, false)
        } else {
            let outcome = DataTable::from_path_with_format(
                path,
                opts,
                args.input_format,
                args.delimiter.is_some(),
            )
            .map_err(|e| RunExit::Error(e.to_string()))?;
            (outcome.table, None, outcome.filetype_source, outcome.weak_sam_hint)
        }
    };
    drop(loading);

    let source_bio_format = table.bio_format();
    if !excel_input && args.delimiter.is_none() && !args.input_format.is_explicit() {
        opts.delimiter = table.delimiter();
    }
    let source_path = if is_stdin { None } else { args.file.clone() };
    let protected_source = source_path
        .as_deref()
        .map(|p| ProtectedSource::from_path(p, source_bio_format));
    let effective_protected_bio_format = protected_source
        .as_ref()
        .and_then(|p| p.protected_bio_format)
        .unwrap_or(source_bio_format);
    let (table, view, table_replaced, pipeline_reports) =
        run_pipeline_with_reports(table, &args.ops).map_err(|err| match err {
            OpsError::FilterSyntax { expression, source } => RunExit::FilterSyntax { expression, source },
            other => RunExit::Error(other.to_string()),
        })?;

    if headless {
        if args.pick_sheet {
            return Err(RunExit::Error(
                "--pick-sheet / --sheet ? requires interactive TUI (use --sheet <name|index> or --list-sheets in headless mode)".into(),
            ));
        }
        let output_file = args
            .output
            .as_deref()
            .filter(|p| *p != std::path::Path::new("-"));
        if let Some(out_path) = output_file {
            let sheet_name = excel_meta
                .as_ref()
                .map_or("Sheet1", ExcelWorkbookMeta::active_sheet_name);
            vitab::writer::check_native_bio_overwrite_protected(
                protected_source.as_ref(),
                source_path.as_deref(),
                effective_protected_bio_format,
                out_path,
            )
            .map_err(RunExit::Error)?;
            vitab::writer::export_to_path(
                out_path,
                &table,
                &view,
                vitab::writer::ExportOptions {
                    scope: ExportScope::AllVisible,
                    out_delim: args.out_delimiter,
                    pretty: args.pretty,
                    policy: vitab::writer::OverwritePolicy::Replace,
                    source_path: source_path.as_deref(),
                    source_bio_format: effective_protected_bio_format,
                    source_is_excel: excel_meta.is_some(),
                    excel_sheet_name: sheet_name,
                },
            )
            .map_err(RunExit::Error)?;
            for msg in &pipeline_reports {
                write_stderr_report(msg);
            }
            if weak_sam_hint {
                write_stderr_report(
                    "vitab: input looks like headerless SAM (row 1 treated as header); pass --filetype sam to parse as SAM",
                );
            }
            return Ok(());
        }
        let res = if let Some(style) = args.pretty {
            write_pretty(io::stdout().lock(), &table, &view, style)
        } else {
            let out_delim = args.out_delimiter.unwrap_or_else(|| table.delimiter());
            write_delimited(
                io::stdout().lock(),
                &table,
                &view,
                ExportScope::AllVisible,
                out_delim,
            )
            .map(|_| ())
        };

        return match res {
            Ok(()) => {
                for msg in &pipeline_reports {
                    write_stderr_report(msg);
                }
                if weak_sam_hint {
                    write_stderr_report(
                        "vitab: input looks like headerless SAM (row 1 treated as header); pass --filetype sam to parse as SAM",
                    );
                }
                Ok(())
            }
            Err(e) if e.kind() == io::ErrorKind::BrokenPipe => Err(RunExit::Clean),
            Err(e) => Err(RunExit::Error(e.to_string())),
        };
    }

    let mut app = build_tui_app(
        table,
        source_path,
        source_bio_format,
        view,
        opts,
        table_replaced,
    );
    app.configure_input_context(origin, filetype_source, protected_source);
    set_startup_theme(&mut app, args.theme);
    if !pipeline_reports.is_empty() && app.status_msg.is_none() {
        let clean_msgs: Vec<&str> = pipeline_reports
            .iter()
            .map(|s| s.strip_prefix("vitab: ").unwrap_or(s.as_str()))
            .collect();
        app.status_msg = Some(clean_msgs.join(" · "));
    }
    if !excel_input
        && source_bio_format == vitab::table::BioFormat::Standard
        && args.delimiter.is_none()
        && !args.input_format.is_explicit()
        && app.status_msg.is_none()
    {
        if weak_sam_hint {
            app.status_msg = Some(format!(
                "Delimiter: {} (auto) · looks like headerless SAM (row 1 may be header) — try :set ft=sam",
                delimiter_label(opts.delimiter)
            ));
        } else {
            app.status_msg = Some(format!("Delimiter: {} (auto)", delimiter_label(opts.delimiter)));
        }
    } else if weak_sam_hint && app.status_msg.is_none() {
        app.status_msg = Some(
            "Input looks like headerless SAM (row 1 may be header) — try :set ft=sam".to_string(),
        );
    }
    if let Some(meta) = excel_meta {
        let multi = meta.sheets.len() > 1;
        let active_name = meta.active_sheet_name().to_string();
        let active_idx1 = meta.active_index + 1;
        let total = meta.sheets.len();
        app.excel_meta = Some(meta);
        if args.pick_sheet && multi {
            app.open_sheet_picker_modal();
        } else if multi {
            app.status_msg = Some(format!(
                "Loaded sheet '{active_name}' ({active_idx1}/{total}) — press gs or :sheet to switch"
            ));
        }
    }

    run_tui(app).map_err(|e| RunExit::Error(e.to_string()))?;
    Ok(())
}

#[cfg(test)]
fn peek_gzip_magic<R: Read>(reader: &mut R) -> io::Result<(Vec<u8>, bool)> {
    let (prefix, comp) = vitab::compress::peek_compression(reader)?;
    Ok((prefix, comp == vitab::compress::Compression::Gzip))
}

fn set_startup_theme(app: &mut App, mode: ThemeMode) {
    app.light_theme = match mode {
        ThemeMode::Auto => vitab::tui::detect_light_theme_from_env(),
        ThemeMode::Light => true,
        ThemeMode::Dark | ThemeMode::Mono => false,
    };
    app.mono_theme |= mode == ThemeMode::Mono
        || (mode == ThemeMode::Auto
            && std::env::var("VITAB_THEME").is_ok_and(|v| v.trim().eq_ignore_ascii_case("mono")));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use vitab::ops::PipelineOp;
    use vitab::table::LoadOptions;

    #[test]
    fn tui_handoff_preserves_raw_frame0_and_post_cli_frame1() {
        let raw = DataTable::from_reader(
            b"gene\tmaf\nMTOR\t0.8\nTP53\t0.1\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let (table, view, replaced) =
            run_pipeline(raw, &[PipelineOp::Filter("$maf > 0.5".to_string())]).unwrap();
        assert!(!replaced);
        let mut app = build_tui_app(
            table,
            Some("in.tsv".into()),
            vitab::table::BioFormat::Standard,
            view,
            LoadOptions::default(),
            replaced,
        );
        assert_eq!(app.view().row_indices.len(), 1);
        assert!(app.history.can_undo());

        // Pressing `u` in TUI reverts to Frame 0 (raw un-pipelined table)
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(app.view().row_indices.len(), 2);
        assert!(!app.history.can_undo());
    }

    #[test]
    fn tui_handoff_frame0_hides_cli_unpacked_extra_columns_on_undo() {
        let raw = DataTable::from_reader(
            b"id\tattributes\n1\tID=g1;Name=TP53\n2\tID=g2;Name=MTOR\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        assert_eq!(raw.base_num_cols(), 2);
        let (table, view, replaced) = run_pipeline(
            raw,
            &[PipelineOp::Unpack {
                col: Some(vitab::expr::ColRef::Name("attributes".to_string())),
                keys: Some(vec!["ID".to_string(), "Name".to_string()]),
                keep: false,
                sep: None,
            }],
        )
        .unwrap();
        assert!(!replaced);
        assert_eq!(table.base_num_cols(), 2);
        assert_eq!(table.num_cols(), 4);
        assert_eq!(view.col_order, vec![0, 2, 3]);

        let mut app = build_tui_app(
            table,
            Some("in.gff".into()),
            vitab::table::BioFormat::Standard,
            view,
            LoadOptions::default(),
            replaced,
        );
        assert_eq!(app.view().col_order, vec![0, 2, 3]);
        assert!(app.history.can_undo());
        assert_eq!(vitab::tui::ex::execute_ex_command(&mut app, "q").unwrap(), vitab::tui::AppAction::Quit);

        // Pressing `u` reverts to Frame 0 showing ONLY original base columns [0, 1]
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(app.view().col_order, vec![0, 1]);
        assert_eq!(app.table.num_cols(), 2);
        assert!(!app.history.can_undo());

        // Pressing `Ctrl+r` redoes back to Frame 1 restoring the CLI unpacked extra columns
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(app.view().col_order, vec![0, 2, 3]);
        assert_eq!(app.table.num_cols(), 4);
        assert_eq!(app.table.col_name(2), Some("ID"));
        assert_eq!(app.table.col_name(3), Some("Name"));
    }

    #[test]
    fn tui_handoff_preserves_original_load_opts_across_mid_transpose() {
        let opts = LoadOptions {
            delimiter: b',',
            has_header: true,
            quote: None,
        };
        let raw = DataTable::from_reader(b"gene,maf\nMTOR,0.8\n".as_slice(), false, opts).unwrap();
        let (table, view, replaced) = run_pipeline(
            raw,
            &[
                PipelineOp::Transpose,
                PipelineOp::Filter("$2 == \"0.8\"".to_string()),
            ],
        )
        .unwrap();
        assert!(replaced);
        assert!(table.headers().is_none());

        let app = build_tui_app(
            table,
            None,
            vitab::table::BioFormat::Standard,
            view,
            opts,
            replaced,
        );
        assert_eq!(app.load_opts, opts);
        let cmd = vitab::cli::format_cli_command_with_opts(
            None,
            Some(app.load_opts),
            &app.table,
            app.view(),
        );
        assert!(!cmd.contains(" -H"));
        assert!(cmd.contains(" -d , --no-quote -T "));
    }

    #[test]
    fn tui_handoff_preserves_transpose_and_pre_transpose_ops_on_frame0_undo() {
        let opts = LoadOptions::default();
        let raw = DataTable::from_reader(
            b"gene\tmaf\nMTOR\t0.8\nTP53\t0.1\n".as_slice(),
            false,
            opts,
        )
        .unwrap();
        let (table, view, replaced) = run_pipeline(
            raw,
            &[
                PipelineOp::Filter("$maf > 0.5".to_string()),
                PipelineOp::Transpose,
                PipelineOp::Filter("$2 == \"0.8\"".to_string()),
            ],
        )
        .unwrap();
        assert!(replaced);

        let mut app = build_tui_app(
            table,
            Some("in.tsv".into()),
            vitab::table::BioFormat::Standard,
            view,
            opts,
            replaced,
        );
        assert_eq!(app.view().row_indices.len(), 1);
        assert!(app.history.can_undo());

        // Pressing `u` reverts to Frame 0 (post-transpose table, before post-T filter).
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(app.view().row_indices.len(), 2);
        assert!(!app.history.can_undo());

        // `:cli` on Frame 0 must still retain pre-`-T` filter and `-T`!
        let cmd = vitab::cli::format_cli_command_with_opts(
            Some("in.tsv"),
            Some(app.load_opts),
            &app.table,
            app.view(),
        );
        assert!(
            cmd.contains("--filter '$maf > 0.5' -T"),
            "Frame 0 :cli must preserve pre-T ops and -T, got: {cmd}"
        );
        assert!(
            !cmd.contains("0.8"),
            "Frame 0 :cli must not retain undone post-T filter, got: {cmd}"
        );
    }

    #[test]
    fn peek_gzip_magic_handles_one_byte_chunked_reads() {
        struct OneByteReader {
            data: Vec<u8>,
            pos: usize,
        }
        impl Read for OneByteReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                if self.pos >= self.data.len() || buf.is_empty() {
                    return Ok(0);
                }
                buf[0] = self.data[self.pos];
                self.pos += 1;
                Ok(1)
            }
        }

        let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
        io::Write::write_all(&mut enc, b"a\tb\n1\t2\n").unwrap();
        let gz_bytes = enc.finish().unwrap();

        let mut reader = OneByteReader {
            data: gz_bytes,
            pos: 0,
        };
        let (prefix, is_gzip) = peek_gzip_magic(&mut reader).unwrap();
        assert!(is_gzip);
        assert!(prefix.starts_with(&[0x1f, 0x8b]) && prefix.len() == 6);

        let t = DataTable::from_reader(
            Cursor::new(prefix).chain(reader),
            is_gzip,
            LoadOptions::default(),
        )
        .unwrap();
        assert_eq!(t.num_rows(), 1);
        assert_eq!(t.cell(0, 1), "2");
    }

    #[test]
    fn tui_handoff_preserves_source_bio_format_across_transpose_and_blocks_inplace_w_bang() {
        let dir = std::env::temp_dir().join(format!("vitab_f4_vcf_tui_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let vcf_path = dir.join("source.vcf");
        let vcf_bytes = b"##fileformat=VCFv4.2\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n1\t100\t.\tA\tG\t50\tPASS\tDP=10\n";
        std::fs::write(&vcf_path, vcf_bytes).unwrap();

        let opts = LoadOptions::default();
        let raw = DataTable::from_path(&vcf_path, opts).unwrap();
        let source_bio_format = raw.bio_format();
        assert_eq!(source_bio_format, vitab::table::BioFormat::Vcf);

        let (table, view, replaced) =
            run_pipeline(raw, &[PipelineOp::Transpose, PipelineOp::Head(1)]).unwrap();
        assert!(replaced);
        // Materialized transposed table becomes Standard, but App retains source_bio_format == Vcf.
        assert_eq!(table.bio_format(), vitab::table::BioFormat::Standard);

        let mut app = build_tui_app(
            table,
            Some(vcf_path.clone()),
            source_bio_format,
            view,
            opts,
            replaced,
        );
        let res = vitab::tui::ex::execute_ex_command(&mut app, "w!");
        assert!(res.is_err(), "expected :w! on transposed VCF source to be refused");
        assert_eq!(std::fs::read(&vcf_path).unwrap(), vcf_bytes);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
