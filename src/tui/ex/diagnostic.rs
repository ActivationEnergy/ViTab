//! Live Ex diagnostics. Only inspect syntax and schema; never run the command.
use super::{App, COMMANDS};
use crate::{analysis::calculation::ValueExpr, expr, tui::CommandState};
use std::ops::Range;

#[derive(Debug)]
pub(crate) struct Diagnostic {
    pub range: Range<usize>,
    pub message: String,
}

impl Diagnostic {
    fn new(range: Range<usize>, message: impl Into<String>) -> Self {
        Self {
            range,
            message: message.into(),
        }
    }
}

pub(crate) fn inspect(app: &App, cmd: &CommandState) -> Option<Diagnostic> {
    if cmd.history_search {
        return None;
    }
    let input = cmd.input.as_str();
    let draft = check(app, input);
    if let Some(message) = &cmd.last_error {
        return Some(Diagnostic::new(
            draft.map_or(0..input.len(), |issue| issue.range),
            message,
        ));
    }
    draft
}

fn check(app: &App, input: &str) -> Option<Diagnostic> {
    let raw = input.trim_start().trim_start_matches(':').trim_start();
    let trimmed = raw.trim_end();
    if trimmed.is_empty()
        || trimmed.bytes().all(|ch| ch.is_ascii_digit())
        || matches!(trimmed, "." | "$")
        || "'<,'>".starts_with(trimmed)
    {
        return None;
    }
    if let Some((_, body)) = super::substitution_command(raw) {
        if body.is_empty() || !crate::tui::substitute::has_complete_pattern(body) {
            return None;
        }
        return app
            .substitute_preview(raw)
            .err()
            .map(|e| Diagnostic::new(input.len() - body.len()..input.len(), e));
    }
    if raw.starts_with('$') && !raw.starts_with("$,") {
        return filter(app, raw, input.len() - raw.len());
    }
    if raw.starts_with("g/") || raw.starts_with("v/") {
        return super::check_vim_grep_suffix(&trimmed[2..], raw.starts_with('v'))
            .err()
            .map(|e| Diagnostic::new(input.len() - raw.len()..input.trim_end().len(), e));
    }

    let (range, tail) = super::completion_range_syntax(raw);
    let rest = tail.trim_start();
    if rest.is_empty() || (range.is_some() && rest.trim_end() == ",") {
        return None;
    }
    let (name, bang, args) = super::split_command_and_args(rest);
    let start = input.len() - rest.len();
    let token = start..start + name.len() + usize::from(bang);
    let names = |spec: &super::CommandSpec| spec.name == name || spec.aliases.contains(&name);
    let spec = COMMANDS.iter().find(|spec| names(spec));
    let Some(spec) = spec else {
        if !bang
            && name == rest
            && COMMANDS
                .iter()
                .any(|s| s.name.starts_with(name) || s.aliases.iter().any(|a| a.starts_with(name)))
        {
            return None;
        }
        if matches!(name, "vertical" | "vert" | "horizontal" | "hor") && !bang && range.is_none() {
            let verb = args.split_whitespace().next().unwrap_or("");
            if "diffsplit".starts_with(verb) {
                return None;
            }
            let pos = input.len() - args.len();
            return Some(Diagnostic::new(
                pos..pos + verb.len(),
                "Expected diffsplit <file>",
            ));
        }
        return Some(Diagnostic::new(token, super::unknown_command(name)));
    };
    let command = spec.name;
    if let Some(range) = range
        && range.split(',').any(|addr| addr == ".")
        && let Err(message) = super::resolve_range(app, range)
    {
        return Some(Diagnostic::new(input.len() - raw.len()..start, message));
    }
    if range == Some("'<,'>") && super::requires_data_selection(command, args)
        && let Err(message) = app.require_visual_data()
    {
        return Some(Diagnostic::new(token, message));
    }
    if range.is_some() && !super::is_range_capable_command(command) {
        return Some(Diagnostic::new(
            input.len() - raw.len()..start,
            format!(":{name} does not accept a range"),
        ));
    }
    if bang && command == "addcol" && app.view().marked_parent.is_none() {
        return Some(Diagnostic::new(
            token.end - 1..token.end,
            ":addcol! is only available in gm",
        ));
    }
    if bang
        && !matches!(
            command,
            "w" | "wq"
                | "saveas"
                | "mw"
                | "tomd"
                | "q"
                | "qa"
                | "sort"
                | "sheet"
                | "addcol"
                | "bed"
                | "sam"
                | "vcf"
        )
    {
        return Some(Diagnostic::new(
            token.end - 1..token.end,
            format!(":{name} does not accept !"),
        ));
    }
    if args.is_empty() {
        return None;
    }
    let pos = input.len() - args.len();
    let all = pos..input.trim_end().len();
    let arg = args.trim_end();
    let message = match command {
        "filter" => return filter(app, args, pos),
        "mutate" | "addcol" => {
            return formula(app, args, pos, command == "mutate", range.is_some());
        }
        "pin" | "unpin" if arg.parse::<usize>().is_err() => "Expected a non-negative column count".into(),
        "diffself" if !["saved", "opened"].iter().any(|v| v.starts_with(arg)) => {
            "Use :diffself [saved|opened]".into()
        }
        "set" => {
            let mut spans = Vec::new();
            let mut tail = args;
            for word in args.split_whitespace() {
                tail = tail.trim_start();
                let at = input.len() - tail.len();
                tail = &tail[word.len()..];
                spans.push((word, at, at + word.len()));
            }
            let has_ft = spans.iter().any(|(w, _, _)| super::is_filetype_set_token(w));
            if has_ft && spans.len() > 1 {
                let (_, start, end) = spans
                    .iter()
                    .find(|(w, _, _)| super::is_filetype_set_token(w))
                    .copied()
                    .unwrap_or(("", 0, input.len()));
                return Some(Diagnostic::new(
                    start..end,
                    "Filetype (ft / filetype) cannot be combined with other :set options",
                ));
            }
            for (word, at, end) in spans {
                let lower = word.to_ascii_lowercase();
                if super::is_filetype_set_token(word) {
                    if matches!(lower.as_str(), "ft?" | "filetype?") {
                        continue;
                    }
                    if matches!(lower.as_str(), "ft!" | "filetype!") {
                        return Some(Diagnostic::new(
                            at..end,
                            "Force modifier '!' is not supported for filetype",
                        ));
                    }
                    if matches!(lower.as_str(), "ft" | "filetype") {
                        if end == input.len() {
                            continue;
                        }
                        return Some(Diagnostic::new(
                            at..end,
                            "Use :set ft? to query or :set ft=<auto|sam|tsv|csv>",
                        ));
                    }
                    if let Some((_, val)) = lower.split_once('=') {
                        if val.is_empty() {
                            // Allow `:set ft=` while typing to show completion candidates.
                            if end == input.len() {
                                continue;
                            }
                            return Some(Diagnostic::new(
                                at..end,
                                "Missing filetype value (valid: auto, sam, tsv, csv)",
                            ));
                        }
                        if crate::filetype::InputFormat::parse(val).is_ok() {
                            continue;
                        }
                        if end == input.len()
                            && crate::filetype::InputFormat::SELECTABLE_NAMES
                                .iter()
                                .any(|name| name.starts_with(val))
                        {
                            continue;
                        }
                        let msg = crate::filetype::InputFormat::parse(val)
                            .err()
                            .unwrap_or_else(|| format!("Unknown filetype '{val}'"));
                        return Some(Diagnostic::new(at..end, msg));
                    }
                }
                let valid = super::VALID_SET_OPTS.contains(&word)
                    || ["cw=", "colwidth="].iter().any(|prefix| {
                        word.strip_prefix(prefix)
                            .is_some_and(|s| s.parse::<usize>().is_ok())
                    });
                if !valid
                    && !(end == input.len()
                        && super::VALID_SET_OPTS.iter().any(|v| v.starts_with(word)))
                {
                    return Some(Diagnostic::new(
                        at..end,
                        format!("Unknown or invalid option '{word}'"),
                    ));
                }
            }
            return None;
        }
        "cut" => cut_preview(app, arg).err()?,
        "sort" => {
            let tokens = super::split_unpack_args(arg)
                .into_iter()
                .map(str::to_string)
                .collect::<Vec<_>>();
            let result = super::parse_sort_spec(&tokens)
                .map_err(|e| e.to_string())
                .and_then(|keys| {
                    for key in keys {
                        expr::resolve_col(&key.col, &app.table, &app.view().col_order)
                            .map_err(|e| e.to_string())?;
                    }
                    Ok(())
                });
            let err = result.err()?;
            if column_prefix(app, arg) || arg.ends_with([':', ',']) || matches!(arg, "-" | "-k") {
                return None;
            }
            err
        }
        "q" | "qa" | "nohlsearch" | "clear" | "clean" | "header" | "marked" | "refresh" | "cmp"
        | "transpose" | "diffonly" | "diffcolumns" | "diffdetail" | "diffmeta"
        | "cli" | "help" => format!(":{name} takes no arguments"),
        _ => return None,
    };
    Some(Diagnostic::new(all, message))
}

fn column_prefix(app: &App, arg: &str) -> bool {
    let last = arg
        .rsplit(',')
        .next()
        .unwrap_or("")
        .trim_start()
        .trim_start_matches('-');
    if last.is_empty() || last.starts_with("${") && !last.ends_with('}') {
        return true;
    }
    let name = last.trim_start_matches('$');
    (0..app.table.num_cols())
        .filter_map(|col| app.table.col_name(col))
        .any(|col| col.len() > name.len() && col.starts_with(name))
}

pub(crate) fn cut_preview(app: &App, arg: &str) -> Result<Option<usize>, String> {
    if arg.is_empty() || super::split_cut_flags_prefix(arg).2.is_empty() {
        return Ok(None);
    }
    match super::preview_cut_spec_col_count(app, arg) {
        Ok(0) => Err("Select at least one visible column".into()),
        Ok(n) => Ok(Some(n)),
        Err(_) if column_prefix(app, arg) || arg.ends_with(',') => Ok(None),
        Err(e) => Err(e),
    }
}

fn filter(app: &App, source: &str, offset: usize) -> Option<Diagnostic> {
    let err = expr::validate_draft(source, &app.table, &app.view().col_order).err()?;
    let span = expr::draft_error_span(source, &err)?;
    if span.end == source.len()
        && source[span.clone()].starts_with('$')
        && column_prefix(app, &source[span.clone()])
    {
        return None;
    }
    Some(Diagnostic::new(
        offset + span.start..offset + span.end,
        err.to_string(),
    ))
}

fn formula(app: &App, args: &str, pos: usize, editing: bool, ranged: bool) -> Option<Diagnostic> {
    let rhs = if editing {
        match crate::tui::analysis::parse_mutate_target(args, &app.table, app.view()) {
            Ok(Some((_, rhs))) => rhs,
            Ok(None) if ranged => args,
            Ok(None) => return None,
            Err(e) => {
                return Some(Diagnostic::new(
                    pos..pos
                        + args
                            .split_once('=')
                            .map_or(args.len(), |(name, _)| name.trim_end().len()),
                    e,
                ));
            }
        }
    } else {
        let (name, rhs) = args.split_once('=')?;
        if let Err(e) = crate::analysis::validate_new_column(name, &app.table) {
            return Some(Diagnostic::new(pos..pos + name.trim_end().len().max(1), e));
        }
        rhs
    };
    let (at, message) = ValueExpr::validate(rhs, &app.table, app.view(), editing).err()?;
    let rest = &rhs[at..];
    let offset = pos + args.len() - rhs.len();
    if rest.is_empty() {
        return None;
    }
    let span = if rest.starts_with('$') {
        let (_, end) = expr::scan_col_ref(rest, 0).ok()?;
        if rest.len() == end && column_prefix(app, rest) {
            return None;
        }
        at..at + end
    } else {
        if rest.starts_with(['\'', '"']) {
            return None;
        }
        let len = rest
            .bytes()
            .take_while(|b| b.is_ascii_alphanumeric() || *b == b'_')
            .count();
        at..at + len.max(rest.chars().next()?.len_utf8())
    };
    Some(Diagnostic::new(
        offset + span.start..offset + span.end,
        message,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{DataTable, LoadOptions};

    fn app() -> App {
        let table = DataTable::from_reader(
            "name\tscore\t数量\nA\t2\t3\nB\t4\t5\n".as_bytes(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        App::new(table, None, None)
    }

    #[test]
    fn valid_drafts_and_incomplete_prefixes_are_not_errors() {
        let app = app();
        for input in [
            "",
            "fil",
            "f ",
            "filter $sco",
            "filter $score =",
            "filter $score >",
            "filter $score > 3 &&",
            "filter $name con",
            "filter $name == \"unfinished",
            "filter $name ~ /unfinished",
            "filter $name in @missing.tsv:$1",
            "$score > 10",
            "1",
            "1,",
            "1,2",
            "$",
            ".",
            "'<,'>mutate upper(value())",
            "1,2s/exon//c",
            "%s@a@b@gc",
            ".,.+1s/abc",
            "write! file.tsv",
            "wq!",
            "x!",
            "T",
            "Ex",
            "vert diffsplit base.tsv",
            "sort score:nr",
            "sort sc",
            "cut 1,2",
            "set nowrap nu theme=da",
            "addcol label = ",
            "addcol label = upper(trim($name)",
            "addcol label = if($score > 2",
            "addcol label = if($score >= 2, \"中\", \"文\")",
            "mutate $score = value() + 1",
            "filter ${数量} == 2",
            "filter $score == 999",
            "filter $name == \"$missing\"",
        ] {
            assert!(
                check(&app, input).is_none(),
                "{input:?} {:?}",
                check(&app, input)
            );
        }
        assert_eq!(app.table.num_cols(), 3);
        assert!(!app.history.can_undo());
    }

    #[test]
    fn command_diagnostics_point_to_actual_draft_bytes() {
        let app = app();
        for (input, expected) in [
            ("filtter $score > 1", "filtter"),
            ("  :flter", "flter"),
            ("1,2help", "1,2"),
            ("filter! $score > 1", "!"),
            ("q foo", "foo"),
            ("filter $score = 4", "="),
            ("filter $scroe", "$scroe"),
            ("$scroe > 1", "$scroe"),
            ("filter $88 == 2", "$88"),
            ("filter $name == \"$missing\" && $missing > 0", "$missing"),
            ("filter ${数量} == 2 & $score > 0", "&"),
            ("set nu theme=drak", "theme=drak"),
            ("pin wrong", "wrong"),
            ("unpin -1", "-1"),
            ("cut 88", "88"),
            ("sort wrong:n", "wrong:n"),
            ("addcol score = 3", "score"),
            ("addcol extra = $scroe + 2", "$scroe"),
            ("addcol a = if($score = 4,1,0)", "="),
            ("mutate score = bad(value())", "bad"),
            ("mutate score = value() + * 3", "*"),
            ("mutate wrong = 123", "wrong"),
            ("1,2s/abc/xyz/gz", "/abc/xyz/gz"),
        ] {
            let issue = check(&app, input).unwrap_or_else(|| panic!("unmarked {input}"));
            assert_eq!(&input[issue.range.clone()], expected, "{input} {issue:?}");
            assert_eq!(issue.range.start, input.rfind(expected).unwrap(), "{input}");
        }
        assert_eq!(app.table.cell(0, 1), "2");
        assert!(!app.history.can_undo());
    }
}
