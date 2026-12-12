use std::{
    io::{self, IsTerminal},
    process::ExitCode,
};

use vitab::{
    cli::ThemeMode,
    file_diff::{compare, load_diff_input, parse_arguments, write_report},
    sanitize_tty_text,
    table::LoadOptions,
    tui::{App, run_tui},
};

pub(super) const COMMAND_NAME: &str = "vitdiff";

const USAGE: &str =
    "Usage: vitdiff [OPTIONS] BASE COMPARISON
       vitab --diff [OPTIONS] BASE COMPARISON

  -O       Side-by-side panes (default)
  -o       Stacked panes
  --key    Match by a unique column. Repeat for composite keys.
  --columns name|position
           Match fields by position (default), or prefer unique column names.
  --no-tui Emit JSON Lines. Exit code: 0 equal, 1 different, 2 error.
  -H, -d   Headerless input or explicit delimiter.
";

pub(super) fn dispatch(name: &str, args: impl Iterator<Item = String>) -> ExitCode {
    match run(name, args) {
        Ok(differs) => ExitCode::from(u8::from(differs)),
        Err(err) => {
            eprintln!("{name}: {}", sanitize_tty_text(&err));
            ExitCode::from(2)
        }
    }
}

fn run(name: &str, args: impl Iterator<Item = String>) -> Result<bool, String> {
    let args = args.collect::<Vec<_>>();
    match args.as_slice() {
        [opt] if opt == "--help" || opt == "-h" => {
            print!("{USAGE}");
            return Ok(false);
        }
        [opt] if opt == "--version" || opt == "-V" => {
            print!("{}", crate::version_text(name));
            return Ok(false);
        }
        _ => {}
    }
    let (paths, config) = parse_arguments(args, LoadOptions::default())?;
    let [base, comparison] = paths.as_slice() else {
        return Err("Expected exactly two input files. See vitab --diff --help.".into());
    };
    let (left, left_meta) = load_diff_input(base, config.load, config.explicit_delimiter)?;
    let (right, right_meta) = load_diff_input(comparison, config.load, config.explicit_delimiter)?;
    if config.tui.unwrap_or_else(|| io::stdout().is_terminal()) {
        let mut app = App::new(left, Some(base.clone()), None);
        let mut other = App::new(right, Some(comparison.clone()), None);
        crate::set_startup_theme(&mut app, ThemeMode::Auto);
        app.excel_meta = left_meta;
        other.excel_meta = right_meta;
        app.explicit_delimiter = config.explicit_delimiter;
        other.explicit_delimiter = config.explicit_delimiter;
        let differs = app.open_comparison(
            other,
            &config.options,
            config.stacked.unwrap_or(false),
            true,
        )?;
        run_tui(app).map_err(|err| err.to_string())?;
        Ok(differs)
    } else {
        let diff = compare(&left, &right, &config.options)?;
        match write_report(io::stdout().lock(), &diff, &left, &right) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::BrokenPipe => {}
            Err(err) => return Err(err.to_string()),
        }
        Ok(diff.differs())
    }
}
