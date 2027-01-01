pub(super) mod paths;
pub(super) mod diagnostic;
use std::collections::HashSet;
use std::path::{Path, PathBuf};

use crate::expr::{ColRef, escape_filter_str, format_col_expr_ref};
use crate::kv::{
    col_has_any_kv_sample, discover_kv_keys_bounded_with_dialect, format_sep_pair,
    infer_kv_dialect, parse_unpack_sep,
};
use crate::ops::{
    PipelineOp, SortKey, TableView, apply_cut, apply_unpack_detailed, clean_empty_columns,
    format_clean_report, invert_cut_spec, parse_cut_spec, parse_sort_spec,
};
use crate::analysis::{
    parse_group_aggs, resolve_column as resolve_ex_col, split_arguments as split_unpack_args,
    unknown_col_msg,
};
use crate::table::DataTable;
use crate::tui::{App, AppAction, CommandState, build_search_filter_expr};
use crate::writer::{ExportScope, PrettyStyle, write_pretty_scope};

/// Metadata describing a supported Ex command for the `:` fuzzy command palette.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommandSpec {
    pub name: &'static str,
    pub aliases: &'static [&'static str],
    pub desc: &'static str,
}

const COMMANDS: &[CommandSpec] = &[
    CommandSpec {
        name: "Explore",
        aliases: &["Ex", "explore", "ex"],
        desc: "Browse the current directory or ZIP archive",
    },
    CommandSpec {
        name: "edit",
        aliases: &["e"],
        desc: "Open a file, directory or ZIP archive",
    },
    CommandSpec {
        name: "diffself",
        aliases: &[],
        desc: "Review changes since the last save or :diffself opened",
    },
    CommandSpec {
        name: "vi",
        aliases: &["vim"],
        desc: "Edit the view or selected cells in Vim. --all opens the full buffer.",
    },
    CommandSpec {
        name: "w",
        aliases: &["write"],
        desc: "Write the view, or save native fields for BED",
    },
    CommandSpec {
        name: "w!",
        aliases: &["write!"],
        desc: "Overwrite target (confirm destructive BED changes)",
    },
    CommandSpec {
        name: "saveas",
        aliases: &["sav"],
        desc: "Save to a new path and set the default target",
    },
    CommandSpec {
        name: "mw",
        aliases: &[],
        desc: "Write bookmarked rows to file",
    },
    CommandSpec {
        name: "mw!",
        aliases: &[],
        desc: "Force write bookmarked rows / overwrite target file",
    },
    CommandSpec {
        name: "filter",
        aliases: &["f"],
        desc: "Filter rows by expression (or open Filter modal)",
    },
    CommandSpec {
        name: "g/pat/",
        aliases: &[],
        desc: "Keep rows where any visible col matches pattern ($0 ~ /pat/)",
    },
    CommandSpec {
        name: "substitute",
        aliases: &["s"],
        desc: "Replace text in visible cells (:s/from/to/gc)",
    },
    CommandSpec {
        name: "v/pat/",
        aliases: &[],
        desc: "Exclude rows where any visible col matches pattern ($0 !~ /pat/)",
    },
    CommandSpec {
        name: "in",
        aliases: &[],
        desc: "Filter current col matching list or @file:$col (or @book.xlsx#sheet:$col)",
    },
    CommandSpec {
        name: "notin",
        aliases: &[],
        desc: "Exclude rows where current col matches list or @file:$col",
    },
    CommandSpec {
        name: "clear",
        aliases: &["nf", "nofilter", "unfilter"],
        desc: "Clear editable filter rules (fixed steps remain)",
    },
    CommandSpec {
        name: "cut",
        aliases: &["c"],
        desc: "Select, reorder, or exclude columns (or open Cut modal)",
    },
    CommandSpec {
        name: "clean",
        aliases: &["signal"],
        desc: "Hide all-empty/NA columns and report hidden cols (u to undo)",
    },
    CommandSpec {
        name: "vcf",
        aliases: &[],
        desc: super::genomic::VCF_HELP,
    },
    CommandSpec {
        name: "bed",
        aliases: &[],
        desc: super::genomic::BED_HELP,
    },
    CommandSpec {
        name: "sam",
        aliases: &[],
        desc: super::genomic::SAM_HELP,
    },
    CommandSpec {
        name: "header",
        aliases: &["meta"],
        desc: "Inspect file metadata (or press ↑ to focus the metadata banner)",
    },
    CommandSpec {
        name: "unpack",
        aliases: &["kv"],
        desc: "Unpack visible keys (e.g. :unpack +attributes:* or :unpack +attributes:gene,Name)",
    },
    CommandSpec {
        name: "nohlsearch",
        aliases: &["noh", "nohls"],
        desc: "Clear search highlighting without changing filters",
    },
    CommandSpec {
        name: "stat",
        aliases: &[],
        desc: "Open summary statistics modal",
    },
    CommandSpec {
        name: "addcol",
        aliases: &[],
        desc: "Append a new column, e.g. :addcol grade = upper(trim($group))",
    },
    CommandSpec {
        name: "addcol!",
        aliases: &[],
        desc: "In gm, include filtered parent rows when adding a new column",
    },
    CommandSpec {
        name: "mutate",
        aliases: &[],
        desc: "Preview updates, e.g. :mutate group = upper(trim(value()))",
    },
    CommandSpec {
        name: "dedup",
        aliases: &[],
        desc: "Keep the first visible row per exact key, e.g. :dedup id,batch",
    },
    CommandSpec {
        name: "crosstab",
        aliases: &[],
        desc: "Count by two columns, e.g. :crosstab group status",
    },
    CommandSpec {
        name: "group",
        aliases: &["grp"],
        desc: "Group rows by column with optional numeric aggregations",
    },
    CommandSpec {
        name: "diffsplit",
        aliases: &[
            "vertical diffsplit",
            "vert diffsplit",
            "horizontal diffsplit",
            "hor diffsplit",
        ],
        desc: "Compare two tables in synchronized panes. Optional --key COLUMN.",
    },
    CommandSpec {
        name: "diffonly",
        aliases: &[],
        desc: "Toggle differences only in both comparison panes",
    },
    CommandSpec {
        name: "diffdetail",
        aliases: &[],
        desc: "Inspect matching records in both panes",
    },
    CommandSpec {
        name: "diffmeta",
        aliases: &[],
        desc: "Inspect file metadata differences",
    },
    CommandSpec {
        name: "diffcolumns",
        aliases: &[],
        desc: "Inspect paired columns and column changes",
    },
    CommandSpec {
        name: "marked",
        aliases: &[],
        desc: "Review a snapshot of the bookmarked records (gm)",
    },
    CommandSpec {
        name: "refresh",
        aliases: &[],
        desc: "Recompute the view and remove unmarked rows from gm (gr)",
    },
    CommandSpec {
        name: "cmp",
        aliases: &["compare"],
        desc: "Compare Space-bookmarked rows side by side (2-6 rows)",
    },
    CommandSpec {
        name: "tomd",
        aliases: &[],
        desc: "Copy visible/selected table as Markdown table (or write to new file)",
    },
    CommandSpec {
        name: "tomd!",
        aliases: &[],
        desc: "Force-overwrite a Markdown/text file with visible/selected table",
    },
    CommandSpec {
        name: "sort",
        aliases: &[],
        desc: "Sort rows by column specification",
    },
    CommandSpec {
        name: "sort!",
        aliases: &[],
        desc: "Reverse-sort rows by column specification",
    },
    CommandSpec {
        name: "transpose",
        aliases: &["T"],
        desc: "Toggle transposed view",
    },
    CommandSpec {
        name: "pin",
        aliases: &[],
        desc: "Pin the first N columns or through the cursor (Shift+Space or g Space to toggle)",
    },
    CommandSpec {
        name: "unpin",
        aliases: &[],
        desc: "Unpin N columns from the right of the pinned area, or all if omitted",
    },
    CommandSpec {
        name: "set",
        aliases: &[],
        desc: "Set view option (wrap, number, colwidth=<N>, bar, semantic, light/dark)",
    },
    CommandSpec {
        name: "cli",
        aliases: &[],
        desc: "Copy the equivalent vitab command to the clipboard",
    },
    CommandSpec {
        name: "sheet",
        aliases: &[],
        desc: "Switch Excel worksheet (or open Sheet Picker)",
    },
    CommandSpec {
        name: "help",
        aliases: &["h"],
        desc: "Open keybinding and Ex-command cheat-sheet",
    },
    CommandSpec {
        name: "q",
        aliases: &["quit"],
        desc: "Close the current pane",
    },
    CommandSpec {
        name: "q!",
        aliases: &["quit!"],
        desc: "Close the current pane and discard its changes",
    },
    CommandSpec {
        name: "qa",
        aliases: &["qall", "quitall"],
        desc: "Quit ViTab when all panes are saved",
    },
    CommandSpec {
        name: "qa!",
        aliases: &["qall!", "quitall!"],
        desc: "Quit ViTab and discard changes in all panes",
    },
    CommandSpec {
        name: "wq",
        aliases: &["x"],
        desc: "Write file and quit",
    },
];

/// Returns matching Ex-command specs for `prefix` (ranked exact -> prefix -> substring -> fuzzy).
pub fn match_commands(prefix: &str) -> Vec<&'static CommandSpec> {
    let trimmed = prefix.trim().trim_start_matches(':').trim_start();
    let (_, after_range) = split_range_syntax(trimmed);
    let query = after_range.trim_start();

    if query.is_empty() {
        return COMMANDS.iter().collect();
    }

    let query_lower = query.to_lowercase();
    let mut scored: Vec<(MatchRank, &'static CommandSpec)> = Vec::new();

    for (idx, spec) in COMMANDS.iter().enumerate() {
        let mut best: Option<(u8, u8, usize)> = None;
        for (is_alias, cand) in std::iter::once((0u8, spec.name))
            .chain(spec.aliases.iter().map(|&a| (1u8, a)))
        {
            if let Some(tier) = match_tier(&query_lower, cand) {
                let key = (tier, is_alias, cand.len());
                if best.is_none_or(|prev| key < prev) {
                    best = Some(key);
                }
            }
        }
        if let Some((tier, is_alias, len)) = best {
            scored.push((
                MatchRank {
                    tier,
                    is_alias,
                    len,
                    idx,
                },
                spec,
            ));
        }
    }

    scored.sort_by_key(|(rank, _)| *rank);
    scored.into_iter().map(|(_, spec)| spec).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct MatchRank {
    tier: u8,
    is_alias: u8,
    len: usize,
    idx: usize,
}

fn match_tier(query_lower: &str, candidate: &str) -> Option<u8> {
    let cand_lower = candidate.to_lowercase();
    if cand_lower == query_lower {
        Some(0)
    } else if cand_lower.starts_with(query_lower) {
        Some(1)
    } else if cand_lower.contains(query_lower) {
        Some(2)
    } else if is_subsequence(query_lower, &cand_lower) {
        Some(3)
    } else {
        None
    }
}

use crate::tui::widgets::is_subsequence;

pub use super::clipboard::{
    ClipboardResult, copy_osc52, copy_to_clipboard, encode_osc52, format_clipboard_status,
    resolve_clipboard_result,
};

/// Retains significant replacement whitespace when command history trims the line.
pub(super) fn history_input(raw: &str) -> std::borrow::Cow<'_, str> {
    if raw.ends_with(char::is_whitespace) {
        let input = raw.trim_start().trim_start_matches(':').trim_start();
        if let Some((_, body)) = substitution_command(input)
            && let Some(delimiter) = super::substitute::omitted_closing_delimiter(body)
        {
            return std::borrow::Cow::Owned(format!("{input}{delimiter}"));
        }
    }
    std::borrow::Cow::Borrowed(raw)
}

/// Parses and executes a `:` Ex-command string against `app`.
pub fn execute_ex_command(app: &mut App, input: &str) -> Result<AppAction, String> {
    let leading = input.trim_start().trim_start_matches(':').trim_start();
    if let Some((range, body)) = substitution_command(leading) {
        // A failed address, malformed expression or aborted confirmation must
        // not replay a previous deletion. Only a completed count is a query.
        let previous = app.last_table_edit.take();
        let scope = range.map(|range| resolve_substitute_range(app, range)).transpose()?;
        if matches!(super::substitute::execute(app, body, scope)?, super::substitute::Execution::Counted)
            && range != Some("'<,'>")
        {
            app.last_table_edit = previous;
        }
        return Ok(AppAction::Continue);
    }
    let raw = leading.trim_end();
    if raw.is_empty() {
        return Ok(AppAction::Continue);
    }

    if raw.bytes().all(|b| b.is_ascii_digit()) {
        return jump_to_row_1based(app, raw);
    }
    if raw == "$" {
        return jump_to_last_row(app);
    }
    if raw.starts_with('$') && !raw.starts_with("$,") {
        return dispatch_command(app, "filter", false, raw, None, false);
    }
    if raw == "." {
        return Ok(AppAction::Continue);
    }
    if let Some(body) = raw.strip_prefix("g/") {
        return execute_global_grep(app, body, false);
    }
    if let Some(body) = raw.strip_prefix("v/") {
        return execute_global_grep(app, body, true);
    }

    let (range_prefix, rest) = split_range_syntax(raw);
    let is_visual_range = range_prefix == Some("'<,'>");
    let rest = rest.trim_start();
    let (cmd_name, bang, args) = split_command_and_args(rest);
    // Resolve the verb first: a bad range can fail before dispatch. Keep live
    // diagnostics, command completion, searches and view-only actions read-only.
    if matches!(cmd_name, "vi" | "vim" | "mutate" | "addcol" | "dedup" | "unpack" | "kv")
        || (cmd_name == "set" && range_prefix.is_some() && is_mutating_filetype_args(args))
    {
        app.last_table_edit = None;
    }
    let scope = match range_prefix {
        Some(rp) => Some(resolve_range(app, rp)?),
        None => None,
    };

    if rest.is_empty() {
        if let Some(ExportScope::RowRange(r1, _)) = scope {
            app.table_focus = super::TableFocus::Data;
            app.cursor.0 = r1;
            app.clamp_cursor_and_scroll();
        }
        return Ok(AppAction::Continue);
    }

    if rest.starts_with("g/") || rest.starts_with("v/") {
        let verb = if rest.starts_with("v/") { "v/" } else { "g/" };
        reject_range(scope, verb)?;
    }

    dispatch_command(app, cmd_name, bang, args, scope, is_visual_range)
}

fn check_vim_grep_suffix(body: &str, exclude: bool) -> Result<(), String> {
    for suffix in ["/d", "/delete"] {
        if let Some(prefix) = body.strip_suffix(suffix)
            && !prefix.is_empty()
            && !ends_with_odd_backslashes(prefix)
            && !has_unescaped_slash(prefix)
        {
            let suggestion = if exclude {
                format!(":g/{prefix}/")
            } else {
                format!(":v/{prefix}/")
            };
            return Err(format!(
                "Vim trailing '{suffix}' command is not supported — use '{suggestion}' (or escape '\\/' for literal '{suffix}')"
            ));
        }
    }
    Ok(())
}

fn has_unescaped_slash(s: &str) -> bool {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'/' {
            return true;
        }
        i += 1;
    }
    false
}

fn execute_global_grep(app: &mut App, body: &str, exclude: bool) -> Result<AppAction, String> {
    check_vim_grep_suffix(body, exclude)?;
    let (pattern, force_ci) = parse_slash_grep_body(body);
    if pattern.is_empty() {
        return Err("Usage: :g/pattern/ or :v/pattern/".to_string());
    }
    let expr = if force_ci {
        let op = if exclude { "!~" } else { "~" };
        let pat_escaped = if regex::Regex::new(pattern).is_ok() {
            crate::tui::escape_slash_regex(pattern)
        } else {
            crate::tui::escape_slash_regex(&regex::escape(pattern))
        };
        format!("$0 {op} /{pat_escaped}/i")
    } else {
        build_search_filter_expr(pattern, "$0", false, exclude)
    };
    app.apply_filter_expr(expr.clone())?;
    if let Some(ref mut ls) = app.last_search {
        ls.highlight_active = false;
    }
    let verb = if exclude { "Excluded" } else { "Filtered" };
    app.status_msg = Some(format!(
        "{verb}: {expr} ({} rows, Esc/q to pop)",
        app.view().row_indices.len()
    ));
    Ok(AppAction::Continue)
}

fn parse_slash_grep_body(body: &str) -> (&str, bool) {
    if let Some(prefix) = body.strip_suffix("/i")
        && !ends_with_odd_backslashes(prefix)
    {
        return (prefix, true);
    }
    if let Some(prefix) = body.strip_suffix('/')
        && !ends_with_odd_backslashes(prefix)
    {
        return (prefix, false);
    }
    (body, false)
}

fn ends_with_odd_backslashes(s: &str) -> bool {
    let bs = s.bytes().rev().take_while(|&b| b == b'\\').count();
    bs % 2 == 1
}

fn jump_to_row_1based(app: &mut App, raw: &str) -> Result<AppAction, String> {
    let n = raw
        .parse::<usize>()
        .map_err(|_| format!("Invalid row number: {raw}"))?;
    let (vis_rows, _) = app.visible_dims();
    if vis_rows == 0 {
        return Err("Table has no visible rows".to_string());
    }
    app.table_focus = super::TableFocus::Data;
    app.cursor.0 = n.saturating_sub(1).min(vis_rows - 1);
    app.clamp_cursor_and_scroll();
    app.status_msg = None;
    Ok(AppAction::Continue)
}

fn jump_to_last_row(app: &mut App) -> Result<AppAction, String> {
    let (vis_rows, _) = app.visible_dims();
    if vis_rows == 0 {
        return Err("Table has no visible rows".to_string());
    }
    app.table_focus = super::TableFocus::Data;
    app.cursor.0 = vis_rows - 1;
    app.clamp_cursor_and_scroll();
    app.status_msg = None;
    Ok(AppAction::Continue)
}

/// Keeps the last-row address distinct from the existing shorthand column expression.
pub(super) fn substitution_command(input: &str) -> Option<(Option<&str>, &str)> {
    let (range, command) = split_substitute_range(input);
    let body = super::substitute::body(command.trim_start())?;
    let named = command.starts_with(char::is_whitespace)
        && command.trim_start().starts_with("substitute");
    if range == Some("$") && !body.starts_with('/') && !named {
        return None;
    }
    Some((range, body))
}

pub(super) fn substitute_preview(app: &App, input: &str) -> Result<Option<super::substitute::Preview>, String> {
    let Some((range, body)) = substitution_command(input.trim_start())
        .filter(|(_, body)| !body.is_empty())
    else {
        return Ok(None);
    };
    super::substitute::Preview::parse(app, body, || {
        range.map(|range| resolve_substitute_range(app, range)).transpose()
    })
}

fn split_substitute_range(input: &str) -> (Option<&str>, &str) {
    if input.starts_with('%') || input.starts_with("'<,'>") {
        return split_range_syntax(input);
    }
    let Some(first) = scan_substitute_addr(input) else { return (None, input); };
    let tail = &input[first..];
    if let Some(second) = tail.trim_start().strip_prefix(',') {
        let second = second.trim_start();
        if let Some(len) = scan_substitute_addr(second) {
            let end = input.len() - second.len() + len;
            return (Some(&input[..end]), &input[end..]);
        }
    }
    (Some(&input[..first]), tail)
}

fn scan_substitute_addr(input: &str) -> Option<usize> {
    let mut end = scan_addr(input).unwrap_or(0);
    while input[end..].starts_with(['+', '-']) {
        end += 1;
        end += input[end..].bytes().take_while(u8::is_ascii_digit).count();
    }
    (end > 0).then_some(end)
}

fn resolve_substitute_range(app: &App, range: &str) -> Result<ExportScope, String> {
    match range {
        "%" => return Ok(ExportScope::AllVisible),
        "'<,'>" => {
            app.require_visual_data()?;
            return app.current_visual_export_scope()
                .or_else(|| app.last_visual_export_scope())
                .ok_or_else(|| "No visual selection for this view. Select the cells or rows again".into());
        }
        _ => {}
    }
    let (count, _) = app.visible_dims();
    if count == 0 {
        return Err("No visible data rows".into());
    }
    let resolve = |address: &str| {
        let address = address.trim();
        let base_len = scan_addr(address).unwrap_or(0);
        let base = &address[..base_len];
        let mut tail = &address[base_len..];
        if (base.is_empty() || base == ".") && app.table_focus != super::TableFocus::Data {
            return Err("Move to a data row before using a relative address".into());
        }
        let mut row = if base.is_empty() { app.cursor.0 } else { resolve_addr(base, count, app.cursor.0)? };
        let out_of_bounds = || format!("Address {address} out of bounds (visible rows: {count})");
        while let Some(sign) = tail.as_bytes().first() {
            let len = tail[1..].bytes().take_while(u8::is_ascii_digit).count();
            let offset = if len == 0 { 1 } else {
                tail[1..1 + len].parse::<usize>().map_err(|_| out_of_bounds())?
            };
            row = if *sign == b'+' { row.checked_add(offset) } else { row.checked_sub(offset) }
                .ok_or_else(out_of_bounds)?;
            tail = &tail[1 + len..];
        }
        if row >= count { return Err(out_of_bounds()); }
        Ok(row)
    };
    let (first, last) = range.split_once(',').unwrap_or((range, range));
    let (first, last) = (resolve(first)?, resolve(last)?);
    if first > last {
        return Err("Invalid range: start row exceeds end row".into());
    }
    Ok(ExportScope::RowRange(first, last))
}

fn split_range_syntax(s: &str) -> (Option<&str>, &str) {
    if let Some(after) = s.strip_prefix("'<,'>") {
        return (Some("'<,'>"), after);
    }
    if let Some(after) = s.strip_prefix('%') {
        return (Some("%"), after);
    }

    let Some(end1) = scan_addr(s) else {
        return (None, s);
    };
    let after1 = &s[end1..];
    if let Some(after_comma) = after1.strip_prefix(',')
        && let Some(end2) = scan_addr(after_comma)
    {
        let total_end = end1 + 1 + end2;
        return (Some(&s[..total_end]), &s[total_end..]);
    }

    // Single address only counts as a range when followed by a command (not bare digits/./$).
    if !after1.trim_start().is_empty() {
        return (Some(&s[..end1]), after1);
    }
    (None, s)
}

fn scan_addr(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return None;
    }
    if matches!(bytes[0], b'.' | b'$') {
        return Some(1);
    }
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i > 0 { Some(i) } else { None }
}

fn resolve_range(app: &App, range: &str) -> Result<ExportScope, String> {
    if range == "'<,'>" {
        return app
            .current_visual_export_scope()
            .or_else(|| app.last_visual_export_scope())
            .ok_or_else(|| "No visual selection".to_string());
    }
    if range == "%" {
        return Ok(ExportScope::AllVisible);
    }

    let (vis_rows, _) = app.visible_dims();
    if vis_rows == 0 {
        return Err("Table has no visible rows".to_string());
    }

    if app.table_focus != super::TableFocus::Data && range.split(',').any(|addr| addr == ".") {
        return Err("Move to a data row before using a relative address".into());
    }
    if let Some((a, b)) = range.split_once(',') {
        let r1 = resolve_addr(a, vis_rows, app.cursor.0)?;
        let r2_raw = resolve_addr(b, vis_rows, app.cursor.0)?;
        if r1 >= vis_rows {
            return Err(format!(
                "Range start {} out of bounds (visible rows: {vis_rows})",
                r1 + 1
            ));
        }
        let r2 = r2_raw.min(vis_rows - 1);
        if r2 < r1 {
            return Err("Invalid range: start row exceeds end row".to_string());
        }
        Ok(ExportScope::RowRange(r1, r2))
    } else {
        let r = resolve_addr(range, vis_rows, app.cursor.0)?;
        if r >= vis_rows {
            return Err(format!(
                "Row {r_one} out of bounds (visible rows: {vis_rows})",
                r_one = r + 1
            ));
        }
        Ok(ExportScope::RowRange(r, r))
    }
}

fn resolve_addr(addr: &str, vis_rows: usize, cursor_row: usize) -> Result<usize, String> {
    match addr {
        "." => Ok(cursor_row.min(vis_rows.saturating_sub(1))),
        "$" => Ok(vis_rows.saturating_sub(1)),
        digits => {
            let n = digits
                .parse::<usize>()
                .map_err(|_| format!("Invalid range address: {addr}"))?;
            if n == 0 {
                return Err("Row numbers are 1-based (>= 1)".to_string());
            }
            Ok(n - 1)
        }
    }
}

fn split_command_and_args(s: &str) -> (&str, bool, &str) {
    let tok_end = s.find(char::is_whitespace).unwrap_or(s.len());
    let tok = &s[..tok_end];
    let rest = s[tok_end..].trim_start();

    if let Some(bang_pos) = tok.find('!') {
        let cmd = &tok[..bang_pos];
        let inline_arg = &tok[bang_pos + 1..];
        if !inline_arg.is_empty() {
            // Re-slice from original string so both inline arg and rest are preserved.
            let arg_start = bang_pos + 1;
            return (cmd, true, s[arg_start..].trim_start());
        }
        return (cmd, true, rest);
    }

    (tok, false, rest)
}

fn reject_bang(bang: bool, cmd: &str) -> Result<(), String> {
    if bang {
        Err(format!("Command :{cmd} does not accept '!'"))
    } else {
        Ok(())
    }
}

fn reject_trailing_args(args: &str, cmd: &str) -> Result<(), String> {
    let trimmed = args.trim();
    if !trimmed.is_empty() {
        Err(format!(
            "Command :{cmd} takes no arguments (unexpected '{trimmed}')"
        ))
    } else {
        Ok(())
    }
}

pub(super) fn resolve_ex_path(path: &str) -> Result<PathBuf, String> {
    if let Some(rest) = paths::home_suffix(path) {
        return std::env::home_dir()
            .map(|home| home.join(rest))
            .ok_or_else(|| "Home directory unavailable · enter an absolute path".into());
    }
    Ok(path.into())
}

fn requires_data_selection(cmd: &str, args: &str) -> bool {
    matches!(cmd, "vi" | "vim" | "mutate")
        || (cmd == "bed" && matches!(args.split_whitespace().next(), Some("merge" | "extend")))
}

fn dispatch_command(
    app: &mut App,
    cmd: &str,
    bang: bool,
    args: &str,
    range: Option<ExportScope>,
    is_visual_range: bool,
) -> Result<AppAction, String> {
    if is_visual_range && requires_data_selection(cmd, args) {
        app.require_visual_data()?;
    }
    match cmd {
        "Explore" | "Ex" | "explore" | "ex" | "edit" | "e" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            let path = parse_path_arg(args)?;
            if matches!(cmd, "edit" | "e") && let Some(path) = path {
                app.open_linked_path(path)?;
            } else {
                app.explore(path)?;
            }
            Ok(AppAction::Continue)
        }
        "diffself" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            app.start_review(args)?;
            Ok(AppAction::Continue)
        }
        "vi" | "vim" => {
            reject_bang(bang, cmd)?;
            if range.is_none() && matches!(args.trim(), "--cell" | "--insert") {
                if super::editor::needs_mapping(app) {
                    return Err("Projected data needs stable positions · use F2 for mapped fields or o to insert".into());
                }
                let scope = if args.trim() == "--cell" {
                    let (row, col) = app.edit_anchor()?;
                    app.editable_column(app.view().col_order[col])?;
                    super::VimScope::CompareEdit { row, col }
                } else {
                    if app.excel_meta.is_some() {
                        return Err("Use o or O to add worksheet rows directly in ViTab".into());
                    }
                    let (at, _, _) = app.row_insert_anchor(false)?;
                    super::VimScope::CompareInsert { at }
                };
                return Ok(AppAction::EditInVim { scope, line: None });
            }
            super::editor::check_buffer(app)?;
            let (mut scope, line) = super::editor::parse_args(args, range)?;
            if matches!(range, None | Some(ExportScope::AllVisible))
                && !args.split_whitespace().any(|arg| arg.starts_with("--"))
            {
                scope = super::editor::default_scope(app)?;
            } else if let super::VimScope::Selection(sel) = scope {
                scope = super::editor::selection_scope(app, sel)?;
            }
            Ok(AppAction::EditInVim { scope, line })
        }
        "w" | "write" => {
            execute_write(app, range, is_visual_range, args, bang, false)?;
            Ok(AppAction::Continue)
        }
        "saveas" | "sav" => {
            execute_saveas(app, range, is_visual_range, args, bang)?;
            Ok(AppAction::Continue)
        }
        "mw" => {
            reject_range(range, cmd)?;
            execute_mark_write(app, args, bang)?;
            Ok(AppAction::Continue)
        }
        "wq" | "x" => {
            if app.history.has_unsaved_changes_for_quit() && range.is_some_and(|s| s != ExportScope::AllVisible) {
                return Err("Unsaved view changes. Use :wq <file> to export the full view, or :w <file> to export just the range.".into());
            }
            execute_write(app, range, is_visual_range, args, bang, true)?;
            if matches!(app.mode, super::Mode::ConfirmBed(_)) {
                return Ok(AppAction::Continue);
            }
            Ok(AppAction::Quit)
        }
        "q" | "quit" | "qa" | "qall" | "quitall" => {
            reject_range(range, cmd)?;
            reject_trailing_args(args, cmd)?;
            if matches!(cmd, "qa" | "qall" | "quitall") {
                if app.comparison_member {
                    return Ok(AppAction::QuitAll { force: bang });
                }
                if !app.files.is_empty() {
                    if !bang && (app.history.has_unsaved_changes_for_quit() || app.files.has_unsaved()) {
                        return Err("Unsaved changes in an open table. Save first or use :qa! to discard all.".into());
                    }
                    return Ok(AppAction::QuitAll { force: bang });
                }
            }
            if !bang && app.history.has_unsaved_changes_for_quit() {
                return Err("Unsaved view changes. Use :w <file> to export or :q! to discard.".into());
            }
            Ok(AppAction::Quit)
        }
        "nohlsearch" | "nohls" | "noh" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            reject_trailing_args(args, cmd)?;
            app.clear_search_highlight();
            Ok(AppAction::Continue)
        }
        "filter" | "f" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            let expr = args.trim();
            if expr.is_empty() {
                app.open_filter_modal(None);
            } else {
                app.apply_filter_expr(expr.to_string())?;
                app.status_msg = Some(format!("Filtered: {} rows", app.view().row_indices.len()));
            }
            Ok(AppAction::Continue)
        }
        "in" | "notin" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            execute_in(app, args, cmd == "notin")?;
            Ok(AppAction::Continue)
        }
        "clear" | "nf" | "nofilter" | "unfilter" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            reject_trailing_args(args, cmd)?;
            let has_fixed_prefix = app
                .view()
                .cli_prefix_ops
                .iter()
                .any(|op| !matches!(op, crate::ops::PipelineOp::Transpose));
            if app.view().filter_rules.is_empty() {
                app.status_msg = Some(if has_fixed_prefix {
                    "No editable filters to clear (fixed prefix steps still active)".into()
                } else {
                    "No editable filters to clear".into()
                });
                return Ok(AppAction::Continue);
            }
            let mut next = app.view().clone();
            next.set_filter_rules(&app.table, Vec::new())
                .map_err(|e| e.to_string())?;
            app.push_view(next);
            app.status_msg = Some(if has_fixed_prefix {
                "Cleared editable filters (fixed prefix steps still active; u to undo)".to_string()
            } else {
                "Cleared all filters (u to undo)".to_string()
            });
            Ok(AppAction::Continue)
        }
        "cut" | "c" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            if args.trim().is_empty() {
                app.open_cut_modal();
            } else {
                apply_cut_spec_input(app, args)?;
            }
            Ok(AppAction::Continue)
        }
        "clean" | "signal" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            reject_trailing_args(args, cmd)?;
            execute_clean(app)?;
            Ok(AppAction::Continue)
        }
        "vcf" => {
            super::genomic::vcf(app, args, range, bang)?;
            Ok(AppAction::Continue)
        }
        "bed" => {
            super::genomic::bed(app, args, range, bang)?;
            Ok(AppAction::Continue)
        }
        "sam" => {
            super::genomic::sam(app, args, range, bang)?;
            Ok(AppAction::Continue)
        }
        "header" | "meta" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            reject_trailing_args(args, cmd)?;
            app.open_meta_detail();
            Ok(AppAction::Continue)
        }
        "unpack" | "kv" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            execute_unpack(app, args)?;
            Ok(AppAction::Continue)
        }
        "stat" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            let col_arg = args.trim();
            if col_arg.is_empty() {
                app.open_summary_modal();
            } else {
                let phys_col = resolve_ex_col(col_arg, &app.table, app.view())?;
                app.open_summary_modal_for_col(phys_col);
            }
            Ok(AppAction::Continue)
        }
        "group" | "grp" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            execute_group(app, args)?;
            Ok(AppAction::Continue)
        }
        _ if let Some(kind) = crate::analysis::Operation::from_name(cmd) => {
            reject_range(range, cmd)?;
            if kind != crate::analysis::Operation::AddColumn || app.view().marked_parent.is_none() {
                reject_bang(bang, cmd)?;
            }
            super::analysis::execute(app, kind, args, bang)?;
            Ok(AppAction::Continue)
        }
        "mutate" => {
            reject_bang(bang, cmd)?;
            super::analysis::preview(app, args, range)?;
            Ok(AppAction::Continue)
        }
        "marked" | "refresh" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            reject_trailing_args(args, cmd)?;
            if cmd == "marked" {
                app.open_marked_rows()?;
            } else {
                app.refresh_view()?;
            }
            Ok(AppAction::Continue)
        }
        "cmp" | "compare" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            reject_trailing_args(args, cmd)?;
            app.open_compare_bookmarked()?;
            Ok(AppAction::Continue)
        }
        "tomd" => {
            execute_tomd(app, range, args, bang, is_visual_range)?;
            Ok(AppAction::Continue)
        }
        "sort" => {
            reject_range(range, cmd)?;
            execute_sort(app, args, bang)?;
            Ok(AppAction::Continue)
        }
        "transpose" | "T" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            reject_trailing_args(args, cmd)?;
            let mut next = app.view().clone();
            next.transposed = !next.transposed;
            let transposed = next.transposed;
            app.push_view(next);
            app.status_msg = Some(if transposed {
                "Transposed view".to_string()
            } else {
                "Normal view".to_string()
            });
            Ok(AppAction::Continue)
        }
        "pin" | "unpin" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            let count = if args.trim().is_empty() {
                None
            } else {
                Some(args.trim().parse::<usize>().map_err(|_| {
                    format!("Invalid {cmd} count '{}' (expected a non-negative integer)", args.trim())
                })?)
            };
            let n = if cmd == "unpin" {
                count.map_or(0, |n| app.view().visible_pins(app.table.headers().is_some()).saturating_sub(n))
            } else {
                count.map_or_else(|| pin_boundary(app), |n| n.min(app.visible_dims().1))
            };
            if cmd == "unpin" && count == Some(0) {
                app.status_msg = Some("No columns released".into());
            } else {
                set_pinned_columns(app, n);
            }
            Ok(AppAction::Continue)
        }
        "diffsplit" | "vertical" | "vert" | "horizontal" | "hor" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            if app.comparison_member {
                return Err("Close the current comparison before opening another".into());
            }
            let stacked = !matches!(cmd, "vertical" | "vert");
            let args = if cmd == "diffsplit" {
                args
            } else {
                let (subcommand, bang, supplied) = split_command_and_args(args);
                if subcommand != "diffsplit" || bang {
                    return Err(format!("Use :{cmd} diffsplit <file>"));
                }
                supplied
            };
            let input = crate::file_diff::parse_ex_arguments(args)?;
            let (path, config) = crate::file_diff::parse_arguments(input, app.load_opts)?;
            let [path] = path.as_slice() else {
                return Err("Use :diffsplit <file> [--key column]".into());
            };
            let resolved = resolve_ex_path(path.to_str().ok_or("Invalid comparison path")?)?;
            let path = &resolved;
            if app.files.protects(path)
                || app
                    .protected_output_paths()
                    .any(|p| crate::writer::is_same_path(p, path))
            {
                return Err(
                    "That file is already open or used as a save target in this session".into(),
                );
            }
            let explicit_delimiter = config.explicit_delimiter || app.explicit_delimiter;
            let (table, excel_meta) = crate::file_diff::load_diff_input(path, config.load, explicit_delimiter)?;
            let mut other = App::new(table, Some(path.clone()), None);
            other.explicit_delimiter = explicit_delimiter;
            other.excel_meta = excel_meta;
            app.open_comparison(other, &config.options, config.stacked.unwrap_or(stacked), false)?;
            Ok(AppAction::Continue)
        }
        "diffonly" | "diffcolumns" | "diffdetail" | "diffmeta" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            reject_trailing_args(args, cmd)?;
            if !app.comparison_member {
                return Err("Open a file comparison with :diffsplit first".into());
            }
            let panel = match cmd {
                "diffonly" => super::DiffPanel::Rows,
                "diffcolumns" => super::DiffPanel::Columns,
                "diffmeta" => super::DiffPanel::Metadata,
                _ => super::DiffPanel::Fields,
            };
            Ok(AppAction::InspectDiff(panel))
        }
        "set" => {
            let mutating_ft = is_mutating_filetype_args(args);
            let res = (|| {
                reject_range(range, cmd)?;
                reject_bang(bang, cmd)?;
                execute_set(app, args)
            })();
            if res.is_err() && mutating_ft {
                // Rejected mutating `:set ft=` attempts clear `.` so a follow-up `.` never
                // replays an older destructive edit, while preserving undo/redo intact.
                app.last_table_edit = None;
            }
            res?;
            Ok(AppAction::Continue)
        }
        "cli" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            reject_trailing_args(args, cmd)?;
            execute_cli(app)?;
            Ok(AppAction::Continue)
        }
        "sheet" => {
            reject_range(range, cmd)?;
            execute_sheet(app, args, bang)?;
            Ok(AppAction::Continue)
        }
        "help" | "h" => {
            reject_range(range, cmd)?;
            reject_bang(bang, cmd)?;
            reject_trailing_args(args, cmd)?;
            app.open_help_modal();
            Ok(AppAction::Continue)
        }
        _ => Err(unknown_command(cmd)),
    }
}

fn unknown_command(cmd: &str) -> String {
    let names = COMMANDS.iter().flat_map(|spec| {
        std::iter::once(spec.name).chain(spec.aliases.iter().copied().filter(|alias| !alias.ends_with('!')))
    });
    if let Some(sugg) = crate::did_you_mean(cmd, names) {
        format!("Unknown command: {cmd} — did you mean ':{sugg}'? (type :help for all commands)")
    } else {
        format!("Unknown command: {cmd} (type :help for all commands)")
    }
}

fn reject_range(range: Option<ExportScope>, cmd: &str) -> Result<(), String> {
    if range.is_some() {
        Err(format!("Command :{cmd} does not accept a range"))
    } else {
        Ok(())
    }
}

pub(super) fn check_target_access(app: &App, target: &Path) -> Result<(), String> {
    if app.member.is_some() && app.source_path.as_deref()
        .is_some_and(|source| crate::writer::is_same_path(target, source))
    {
        return Err("ZIP archives are read-only. Use :saveas copy.tsv to save separately.".into());
    }
    if app.files.protects(target) {
        return Err("Another open table is using that path. Save from its own table.".into());
    }
    if app.comparison_peer_path.as_deref().is_some_and(|peer| crate::writer::is_same_path(target, peer))
    {
        return Err("The other pane is using that source file. Save to a different path.".into());
    }
    crate::writer::check_supported_output_compression(target).map_err(|e| e.to_string())?;
    if app.excel_meta.is_some()
        && app.source_path.as_deref().is_some_and(|source| crate::writer::is_same_path(target, source))
    {
        return Err("Keep the original workbook. Use :w! copy.xlsx for a data-only sheet or :w view.tsv".into());
    }
    Ok(())
}

pub(super) fn check_write_target_policy(
    app: &App,
    target: &Path,
    bang: bool,
    cmd_name: &str,
    allow_save_target: bool,
    allow_xlsx: bool,
) -> Result<crate::writer::OverwritePolicy, String> {
    check_target_access(app, target)?;
    if crate::excel::is_legacy_excel_path(target) {
        return Err(
            "Writing legacy Excel formats (.xlsm/.xls/.xlsb/.ods) is not supported — use :w! <file.xlsx> or :w <file.tsv>"
                .to_string(),
        );
    }
    if crate::excel::is_xlsx_path(target) {
        if !allow_xlsx {
            return Err(format!(
                "Refusing to write Markdown into Excel workbook {} — export to a .md or .txt file instead",
                target.display()
            ));
        }
        if !bang {
            return Err(format!(
                "Excel (.xlsx) export is read-only by default (only active sheet is exported without formulas/styles) — use :{cmd_name}! {} to force, or :w <file.tsv>",
                target.display()
            ));
        }
    }
    crate::writer::check_native_bio_overwrite_protected(
        app.protected_source.as_ref(),
        app.source_path.as_deref(),
        app.effective_protected_bio_format(),
        target,
    )?;
    // A text alias must not replace a native BED file with a projected table.
    if (cmd_name == "tomd" && super::bed_save::is_bed(target))
        || (!super::bed_save::is_bed(target)
            && target.canonicalize().is_ok_and(|path| super::bed_save::is_bed(&path)))
    {
        return Err("Use the .bed path for native BED or choose a separate text file.".into());
    }
    // Atomic writes follow symlinks, while the encoder uses the supplied
    // filename. Never let a different suffix corrupt a known gzip copy.
    let gzip = |path: &Path| path.extension().is_some_and(|ext| ext.eq_ignore_ascii_case("gz"));
    if app.source_path.as_deref().into_iter().chain(app.protected_output_paths())
        .any(|known| gzip(known) != gzip(target) && crate::writer::is_same_path(known, target))
    {
        return Err("Compression differs from the open or saved path. Use its original filename.".into());
    }
    let is_existing_save_target = allow_save_target
        && app.save_target.as_deref().is_some_and(|st| crate::writer::is_same_path(target, st));
    let editing_saved_copy = is_existing_save_target && app.save_target.as_deref()
        .zip(app.source_path.as_deref())
        .is_some_and(|(saved, source)| crate::writer::is_same_path(saved, source));
    if !bang && !editing_saved_copy
        && app
            .source_path
            .as_deref()
            .is_some_and(|src| crate::writer::is_same_path(target, src))
    {
        return Err(format!(
            "Refusing to overwrite original input {} without '!' (use :{cmd_name}! to force)",
            target.display()
        ));
    }
    if !bang && target.exists() && !is_existing_save_target {
        return Err(format!(
            "File exists: {} (use :{cmd_name}! {} to overwrite)",
            target.display(),
            target.display()
        ));
    }
    let policy = if bang || is_existing_save_target {
        crate::writer::OverwritePolicy::Replace
    } else {
        crate::writer::OverwritePolicy::CreateNew
    };
    Ok(policy)
}

fn write_delimiter(
    app: &App,
    target: &Path,
    specified: Option<u8>,
) -> Option<u8> {
    if crate::writer::is_markdown_path(target)
        || crate::excel::is_xlsx_path(target)
        || crate::table::detect_bio_format(target) != crate::table::BioFormat::Standard
    {
        return None;
    }
    let saved = app.save_target.as_deref()
        .filter(|path| crate::writer::is_same_path(path, target))
        .and(app.save_target_delimiter);
    Some(crate::writer::output_delimiter(
        target, app.table.delimiter(), app.source_path.as_deref(), specified.or(saved),
    ))
}

pub(crate) fn write_target_with_policy(
    app: &mut App,
    target: &Path,
    scope: ExportScope,
    bang: bool,
    cmd_name: &str,
    delimiter: Option<u8>,
) -> Result<String, String> {
    write_target_with_visual(app, target, scope, bang, cmd_name, delimiter, false)
}

fn row_count(rows: usize) -> String {
    let unit = if rows == 1 { "row" } else { "rows" };
    format!("{rows} {unit}")
}

fn write_target_with_visual(
    app: &mut App,
    target: &Path,
    scope: ExportScope,
    bang: bool,
    cmd_name: &str,
    delimiter: Option<u8>,
    is_visual_range: bool,
) -> Result<String, String> {
    let out_delim = write_delimiter(app, target, delimiter);
    if delimiter.is_some() && out_delim.is_none() {
        return Err("Delimiter options apply to delimited text output".into());
    }
    if super::bed_save::is_bed(target) && app.table.bio_format() == crate::table::BioFormat::Bed {
        use super::bed_save::Kind;
        let kind = match cmd_name {
            "w" => Kind::Write,
            "saveas" => Kind::SaveAs,
            "wq" => Kind::Quit,
            _ => return Err("Use :bed write for native BED rows or :mw marks.tsv".into()),
        };
        return super::bed_save::save(app, target, scope, bang, kind);
    }
    let policy = check_write_target_policy(app, target, bang, cmd_name, true, true)?;
    let include_meta = is_visual_range && app.visual_export_force_meta(scope);
    let columns = if scope == ExportScope::AllVisible {
        Some(app.view().col_order.as_slice())
    } else if cmd_name == "saveas" && out_delim.is_some() {
        selected_save_columns(app, scope, include_meta)
    } else {
        None
    };
    let full_checkpoint = columns.is_some_and(|cols| cols.len() == app.view().col_order.len())
        && is_full_table_checkpoint(app, target);
    let save_gap = edit_save_gap(app, target, columns, full_checkpoint);
    let covers_edits = columns.is_some() && save_gap.is_none();
    if cmd_name == "wq" && let Some(gap) = &save_gap {
        return Err(gap.clone());
    }
    let destination = super::review::ExportTarget::new(app, target);
    if destination.other_bed_result(app) && (cmd_name == "wq" || !bang) {
        return Err("That file belongs to a different BED result. Use :saveas new.tsv or :w! separately.".into());
    }
    if !full_checkpoint && destination.protects_full_copy(app) && (cmd_name == "wq" || !bang) {
        return Err("Partial view would replace a full copy. Use :w new.tsv or :w! separately to replace it.".into());
    }
    let sheet_name = app
        .excel_meta
        .as_ref()
        .map_or("Sheet1", |m| m.active_sheet_name());
    let metadata_write = match scope {
        ExportScope::FrontMatterOnly { include_meta: true, .. } => {
            crate::writer::MetadataWrite::ForceInclude
        }
        ExportScope::FrontMatterOnly { include_meta: false, .. } => {
            crate::writer::MetadataWrite::None
        }
        ExportScope::RowRange(_, _) | ExportScope::RectBlock { .. }
            if include_meta =>
        {
            crate::writer::MetadataWrite::ForceInclude
        }
        _ => crate::writer::MetadataWrite::FullTableOnly,
    };
    let report = crate::writer::export_to_path_with_metadata(
        target,
        &app.table,
        app.view(),
        crate::writer::ExportOptions {
            scope,
            out_delim,
            pretty: None,
            policy,
            source_path: app.source_path.as_deref(),
            source_bio_format: app.effective_protected_bio_format(),
            source_is_excel: app.excel_meta.is_some(),
            excel_sheet_name: sheet_name,
        },
        metadata_write,
    )
    .map_err(|e| format!("Write failed: {e}"))?;
    app.ex_live_caches.borrow_mut().clear_io_caches();
    if cmd_name == "saveas" {
        app.save_target = Some(target.to_path_buf());
        app.bed_copy = None;
        app.save_target_delimiter = out_delim;
    } else if destination.default && delimiter.is_some() {
        app.save_target_delimiter = out_delim;
    }
    destination.finish(app, target, out_delim, full_checkpoint, covers_edits);
    let sheet_note = report.xlsx_sheet.as_ref().map_or_else(String::new, |name| format!(" (sheet: {name})"));
    let verb = if cmd_name == "saveas" && covers_edits && !app.history.has_unsaved_changes_for_quit() {
        "Saved"
    } else {
        "Wrote"
    };
    let format_note = out_delim.map_or_else(String::new, |d| format!(" · Delimiter: {}", crate::table::delimiter_label(d)));
    let contents = match scope {
        ExportScope::Bookmarked => {
            let marks = app.bookmark_counts();
            let unit = if marks.visible == 1 { "row" } else { "rows" };
            let transposed = if app.view().transposed { " (transposed)" } else { "" };
            format!("{} bookmarked {unit}{transposed}{}", marks.visible, marks.exclusions())
        }
        ExportScope::FrontMatterOnly { .. } => {
            match (report.wrote_metadata, report.wrote_header) {
                (true, true) => "metadata and header".to_string(),
                (true, false) => "metadata".to_string(),
                (false, true) => "header".to_string(),
                _ => "no metadata".to_string(),
            }
        }
        _ => {
            let mut contents = row_count(report.rows_written);
            if is_visual_range && !app.view().transposed {
                if report.wrote_header {
                    contents.push_str(" + header");
                }
                if report.wrote_metadata {
                    contents.push_str(" + metadata");
                }
            }
            contents
        }
    };
    let omitted = if metadata_write == crate::writer::MetadataWrite::ForceInclude && !report.wrote_metadata {
        " · file comments omitted"
    } else {
        ""
    };
    let written = format!("{verb} {contents}{omitted} to {}{sheet_note}{format_note}", target.display());
    Ok(if let Some(gap) = save_gap {
        format!("{gap} — {written}")
    } else if app.editable_vcf_export().is_some_and(|p| crate::writer::is_same_path(p, target)) {
        if matches!(out_delim, Some(b',' | b'\t')) {
            format!("{written} · o/O: add a row in the exported copy")
        } else {
            format!("{written} · for row insertion use :saveas -t fresh.tsv")
        }
    } else {
        written
    })
}

/// A delimited :saveas of entire columns can cover edits just like :cut followed by
/// :saveas. Keep the writer's actual selection and never add omitted file comments.
fn selected_save_columns(app: &App, scope: ExportScope, include_meta: bool) -> Option<&[usize]> {
    let view = app.view();
    if view.transposed || app.table.bio_format() != crate::table::BioFormat::Standard
        || (!include_meta && app.table.standard_metadata_records().len() != 0)
    {
        return None;
    }
    let last = view.row_indices.len().checked_sub(1)?;
    match scope {
        ExportScope::RowRange(0, end) if end == last => Some(&view.col_order),
        ExportScope::RectBlock { r1: 0, r2, c1, c2 } if r2 == last => view.col_order.get(c1..=c2),
        _ => None,
    }
}

/// Returns `true` only when the entire view represents the complete, lossless table
/// suitable for rebasing the `:diffself` saved checkpoint.
fn is_full_table_checkpoint(app: &App, target: &Path) -> bool {
    let view = app.view();
    !view.transposed
        && !crate::writer::is_markdown_path(target)
        && !crate::excel::is_xlsx_path(target)
        && crate::table::detect_bio_format(target) == crate::table::BioFormat::Standard
        && view.row_indices.len() + view.removed_records.len() == app.table.num_rows()
        && view.col_order.len() == app.table.num_cols()
        && (view.col_order.iter().copied().eq(0..app.table.num_cols())
            || view.col_order.iter().collect::<std::collections::HashSet<_>>().len() == app.table.num_cols())
}

/// A full ordinary delimited view can represent all edited fields, including restored values.
fn edit_save_gap(
    app: &App, target: &Path, columns: Option<&[usize]>, full_checkpoint: bool,
) -> Option<String> {
    if app.table.has_source_record_layout() && app.history.lost_structure_checkpoint()
        && !full_checkpoint
    {
        return Some("Structure still unsaved · restore the full table and save as TSV or CSV".into());
    }
    let mut required = app.history.cells_required_for_save(&app.table).peekable();
    let buffer = app.history.buffer_edits();
    let fm_dirty = app.history.front_matter_dirty(&app.table);
    let cross_buffer_save = app.history.saved_in_different_buffer();
    let mut restored = app.history.restored_records(&app.table).peekable();
    let has_cell_or_buf = buffer.is_some() || required.peek().is_some() || cross_buffer_save
        || restored.peek().is_some();
    if !has_cell_or_buf && fm_dirty.is_empty() {
        return None;
    }
    // A data-only worksheet can carry an ordinary rename, but not a
    // preamble or a change that removes the header used when reopening it.
    let has_preamble = app.table.has_source_record_layout()
        && app.table.standard_metadata_records().len() != 0;
    let needs_delimited_only = has_cell_or_buf || fm_dirty.meta_dirty
        || has_preamble || app.table.headers().is_none() || !fm_dirty.new_data.is_empty();
    if app.view().transposed
        || crate::writer::is_markdown_path(target)
        || (needs_delimited_only && crate::excel::is_xlsx_path(target))
        || crate::table::detect_bio_format(target) != crate::table::BioFormat::Standard
    {
        return Some(if !has_cell_or_buf {
            "Header or metadata edits still unsaved · save the table as TSV or CSV".into()
        } else {
            "Edits still unsaved. Export an ordinary TSV or CSV view to save the edited fields".into()
        });
    }
    let Some(columns) = columns else {
        return Some("Range export only · write the full view to save all edits".into());
    };
    if app.view().row_indices.len() == app.table.num_rows()
        && columns.iter().copied().eq(0..app.table.num_cols())
    {
        return None;
    }
    let start = app.table.row_layout().data_start;
    let removed = &app.view().removed_records;
    let is_removed = |record: usize| {
        record
            .checked_sub(start)
            .and_then(|r| u32::try_from(r).ok())
            .is_some_and(|id| removed.contains(&id))
    };
    let mut omitted_rows = std::collections::HashSet::new();
    let mut omitted_cols = std::collections::HashSet::new();
    omitted_cols.extend(fm_dirty.edited_header_cols.iter().copied());
    for record in restored {
        omitted_rows.insert(record);
        omitted_cols.extend(0..app.table.source_record_width(record));
    }
    if cross_buffer_save {
        omitted_cols.extend(0..app.table.num_cols());
    }
    for (record, col) in required {
        if is_removed(record) {
            continue;
        }
        omitted_rows.insert(record);
        omitted_cols.insert(col);
    }
    // A rectangular export covers every edit iff it covers both axes. For a full
    // buffer replacement, use the compact row mask instead of hashing every row.
    let mut missing = Vec::new();
    if cross_buffer_save {
        missing = vec![true; app.table.num_rows()];
        for (i, changed) in missing.iter_mut().enumerate() {
            if is_removed(start + i) {
                *changed = false;
            }
        }
    } else if let Some((edits, offset)) = buffer {
        // Index the union by current data row, even when a role change has
        // exposed records preceding the original buffer's first data row.
        missing.resize(offset.saturating_sub(start), false);
        missing.extend_from_slice(edits.rows.get(start.saturating_sub(offset)..).unwrap_or_default());
        let had_dirty_rows = missing.iter().any(|&dirty| dirty);
        for (i, changed) in missing.iter_mut().enumerate() {
            if *changed && is_removed(start + i) {
                *changed = false;
            }
        }
        let has_surviving_dirty_rows = missing.iter().any(|&dirty| dirty);
        use crate::ops::ColumnEdit;
        omitted_cols.extend(edits.cols.iter().take(app.table.num_cols()).enumerate()
            .filter_map(|(col, &changed)| {
                let required = match changed {
                    ColumnEdit::Clean => false,
                    ColumnEdit::Value(row) => offset + row >= start && !is_removed(offset + row),
                    ColumnEdit::MultipleRows => !had_dirty_rows || has_surviving_dirty_rows,
                    ColumnEdit::Structural => true,
                };
                required.then_some(col)
            }));
    }
    if !fm_dirty.new_data.is_empty() {
        let count = fm_dirty.new_data.len();
        missing.resize(missing.len().max(count), false);
        let mut width = 0;
        for record in fm_dirty.new_data {
            if !is_removed(record) {
                missing[record - start] = true;
                width = width.max(app.table.source_record_width(record));
            }
        }
        omitted_cols.extend(0..width);
    }
    for &row in app.view().row_indices.iter() {
        let record = start + row as usize;
        omitted_rows.remove(&record);
        if let Some(value) = missing.get_mut(row as usize) {
            *value = false;
        }
        if missing.is_empty() && omitted_rows.is_empty() {
            break;
        }
    }
    for col in columns {
        omitted_cols.remove(col);
    }
    let missing_rows = omitted_rows.len() + missing.iter().enumerate()
        .filter(|&(row, &changed)| changed && !omitted_rows.contains(&(start + row))).count();
    if missing_rows == 0 && omitted_cols.is_empty() {
        return None;
    }
    if !omitted_cols.is_empty() && columns.len() < app.view().col_order.len() {
        return Some("Edits still unsaved · include all edited rows and columns in the selection".into());
    }
    let hint = match (missing_rows == 0, omitted_cols.is_empty()) {
        (false, false) => "show the edited rows and columns first",
        (false, true) => "show the edited rows first (try :clear)",
        _ => "show the edited columns first (press _)",
    };
    Some(format!(
        "Edits still unsaved ({missing_rows} excluded rows, {} hidden columns). {hint}",
        omitted_cols.len()
    ))
}

fn execute_write(
    app: &mut App,
    range: Option<ExportScope>,
    is_visual_range: bool,
    args: &str,
    bang: bool,
    exiting: bool,
) -> Result<(), String> {
    let scope = range.unwrap_or(ExportScope::AllVisible);
    let (delimiter, path) = split_write_args(args)?;
    let path_arg = parse_path_arg(path)?;

    let target = match path_arg {
        Some(p) => p,
        None => {
            if let Some(saved) = app.save_target.clone() {
                saved
            } else if let Some(source) = super::bed_save::source_target(app) {
                source.to_owned()
            } else if bang {
                app.source_path.clone().ok_or_else(|| {
                    "No file name; use :saveas <file> or :w <file>".to_string()
                })?
            } else {
                return Err(
                    "Refusing to overwrite original input with bare :w; use :saveas <file> or :w!"
                        .to_string(),
                );
            }
        }
    };

    let cmd = if exiting { "wq" } else { "w" };
    let msg = write_target_with_visual(app, &target, scope, bang, cmd, delimiter, is_visual_range)?;
    app.status_msg = Some(msg);
    Ok(())
}

fn execute_saveas(
    app: &mut App,
    range: Option<ExportScope>,
    is_visual_range: bool,
    args: &str,
    bang: bool,
) -> Result<(), String> {
    let (delimiter, path) = split_write_args(args)?;
    let target = parse_path_arg(path)?
        .ok_or_else(|| "Usage: :saveas <file>".to_string())?;
    let scope = range.unwrap_or(ExportScope::AllVisible);
    let msg = write_target_with_visual(
        app,
        &target,
        scope,
        bang,
        "saveas",
        delimiter,
        is_visual_range,
    )?;
    app.status_msg = Some(msg);
    Ok(())
}

fn execute_mark_write(app: &mut App, args: &str, bang: bool) -> Result<(), String> {
    let (delimiter, path) = split_write_args(args)?;
    let target = parse_path_arg(path)?
        .or_else(|| app.save_target.clone())
        .ok_or_else(|| "Usage: :mw <file>".to_string())?;
    let msg = write_target_with_policy(
        app,
        &target,
        ExportScope::Bookmarked,
        bang,
        "mw",
        delimiter,
    )?;
    app.status_msg = Some(msg);
    Ok(())
}

/// Parses leading write flags, leaving the path to the usual Ex path parser.
fn split_write_args(args: &str) -> Result<(Option<u8>, &str), String> {
    let mut rest = args.trim_start();
    let mut delimiter = None;
    while rest.starts_with('-') {
        let (flag, tail) = rest.split_once(char::is_whitespace).unwrap_or((rest, ""));
        rest = tail.trim_start();
        if flag == "--" {
            break;
        }
        if delimiter.is_some() {
            return Err("Use one of -t or -d <delimiter>".into());
        }
        let value = match flag {
            "-t" | "--tabs" => b'\t',
            "-d" | "--delimiter" => {
                let end = match rest.as_bytes().first() {
                    Some(&q @ (b'\'' | b'"')) => {
                        2 + rest[1..].find(char::from(q)).ok_or("Unterminated delimiter quote")?
                    }
                    Some(_) => rest.find(char::is_whitespace).unwrap_or(rest.len()),
                    None => return Err("Missing delimiter after -d".into()),
                };
                let (_, value) = unquote_single_arg(&rest[..end], "delimiter")?;
                rest = &rest[end..];
                if !rest.is_empty() && !rest.starts_with(char::is_whitespace) {
                    return Err("Put a space between the delimiter and the file path".into());
                }
                rest = rest.trim_start();
                crate::cli::parse_delimiter(flag, value).map_err(|e| e.to_string())?
            }
            _ => return Err(format!("Unknown write option '{flag}' (use -- before a filename starting with '-')")),
        };
        delimiter = Some(value);
    }
    Ok((delimiter, rest))
}

fn execute_sheet(app: &mut App, args: &str, bang: bool) -> Result<(), String> {
    if app.excel_meta.is_none() {
        return Err("Not an Excel workbook".to_string());
    }
    let trimmed = args.trim();
    if trimmed.is_empty() {
        if bang {
            return Err("Usage: :sheet! <name or index>".into());
        }
        app.open_sheet_picker_modal();
        return Ok(());
    }
    let (was_quoted, unquoted) = unquote_single_arg(trimmed, "sheet name")?;
    if !was_quoted && unquoted == "0" {
        return Err("Sheet index must be 1-based (>= 1)".to_string());
    }
    let selector = if !was_quoted
        && !unquoted.is_empty()
        && !unquoted.starts_with('0')
        && unquoted.bytes().all(|b| b.is_ascii_digit())
        && let Ok(idx) = unquoted.parse::<usize>()
    {
        crate::excel::SheetSelector::Index(idx)
    } else {
        crate::excel::SheetSelector::Name(unquoted.to_string())
    };
    app.switch_excel_sheet_with_policy(&selector, bang)
}

fn unquote_single_arg<'a>(trimmed: &'a str, kind: &str) -> Result<(bool, &'a str), String> {
    if let Some(q @ (b'"' | b'\'')) = trimmed.as_bytes().first().copied() {
        if trimmed.len() < 2 || trimmed.as_bytes().last() != Some(&q) {
            return Err(format!("Unterminated quote in {kind}"));
        }
        return Ok((true, &trimmed[1..trimmed.len() - 1]));
    }
    Ok((false, trimmed))
}

fn execute_sort(app: &mut App, args: &str, bang: bool) -> Result<(), String> {
    let tokens: Vec<String> = split_unpack_args(args)
        .into_iter()
        .map(str::to_string)
        .collect();
    let mut keys = if tokens.is_empty() {
        let col_count = app.view().col_order.len();
        if col_count == 0 {
            return Err("No visible columns to sort".to_string());
        }
        let vis_col = if app.view().transposed {
            app.cursor.0.min(col_count - 1)
        } else {
            app.cursor.1.min(col_count - 1)
        };
        let phys_col = app.view().col_order[vis_col];
        let numeric =
            super::is_col_mostly_numeric(&app.table, &app.view().row_indices, phys_col);
        vec![SortKey {
            col: ColRef::Index(vis_col + 1),
            numeric,
            reverse: bang,
        }]
    } else {
        let mut parsed = parse_sort_spec(&tokens).map_err(|e| e.to_string())?;
        if bang {
            for key in &mut parsed {
                key.reverse = !key.reverse;
            }
        }
        parsed
    };
    if keys.is_empty() {
        return Err("No sort keys provided".to_string());
    }
    let mut next = app.view().clone();
    next.set_sort(&app.table, Some(std::mem::take(&mut keys)))
        .map_err(|e| e.to_string())?;
    app.push_view(next);
    app.status_msg = Some("Sorted table".to_string());
    Ok(())
}

fn pin_boundary(app: &App) -> usize {
    (app.cursor.1 + 1).min(app.visible_dims().1)
}

pub(super) fn toggle_pin(app: &mut App) {
    app.clear_prefixes();
    let through = pin_boundary(app);
    let current = app.view().visible_pins(app.table.headers().is_some());
    set_pinned_columns(app, if through == current { 0 } else { through });
}

fn set_pinned_columns(app: &mut App, n: usize) {
    let view = app.view();
    let previous = if view.transposed { view.transposed_pinned_cols } else { view.pinned_cols };
    // A no-op should not consume an undo step or discard a redo branch.
    if previous != n {
        let mut next = app.view().clone();
        if next.transposed {
            next.transposed_pinned_cols = n;
        } else {
            next.pinned_cols = n;
        }
        app.push_view(next);
    }
    app.status_msg = Some(match n {
        0 if app.view().transposed && app.table.headers().is_some() =>
            "No manual pins · field names stay visible in transpose".into(),
        0 if previous == 0 => "No pinned columns".into(),
        0 => "Unpinned all columns".into(),
        _ if app.view().transposed && app.table.headers().is_some() =>
            format!("Pinned {n} · field names + {} records", n - 1),
        1 => "Pinned 1 column".into(),
        _ => format!("Pinned {n} columns"),
    });
}

/// Enumerate only the decimal intervals matching the typed prefix. A
/// transposed table may have millions of columns, even for a two-field TSV.
fn pin_candidates(query: &str, minimum: usize, maximum: usize, current: usize, cursor: usize) -> Vec<usize> {
    const LIMIT: usize = 48;
    let mut result = Vec::new();
    if query.is_empty() {
        result.extend((minimum..=maximum).take(LIMIT));
    } else if query == "0" && minimum == 0 {
        result.push(0);
    } else if !query.starts_with('0') && query.bytes().all(|b| b.is_ascii_digit())
        && let Ok(mut start) = query.parse::<usize>()
    {
        let mut end = start;
        while start <= maximum && result.len() < LIMIT {
            result.extend((start..=end.min(maximum)).take(LIMIT - result.len()));
            let Some(next) = start.checked_mul(10) else { break };
            start = next;
            end = end.saturating_mul(10).saturating_add(9);
        }
    }
    for n in [current, cursor, maximum] {
        if (minimum..=maximum).contains(&n) && n.to_string().starts_with(query) && !result.contains(&n) {
            result.push(n);
        }
    }
    result.sort_unstable();
    result
}

const VALID_SET_OPTS: &[&str] = &[
    "wrap", "nowrap", "wrap!", "invwrap", "number", "nonumber", "number!", "nu", "nonu",
    "nu!", "invnumber", "invnu", "colwidth=", "cw=", "bar", "nobar", "bar!", "invbar",
    "semantic", "nosemantic", "semantic!", "invsemantic", "light", "dark", "theme=light",
    "theme=dark", "mono", "theme=mono", "align", "noalign", "theme=auto", "ft?", "filetype?",
    "ft=", "filetype=",
];

pub(super) fn is_filetype_set_token(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    matches!(lower.as_str(), "ft?" | "filetype?" | "ft!" | "filetype!" | "ft" | "filetype")
        || lower.starts_with("ft=")
        || lower.starts_with("filetype=")
}

pub(super) fn is_filetype_query_token(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    matches!(lower.as_str(), "ft?" | "filetype?")
}

fn is_mutating_filetype_args(args: &str) -> bool {
    let words: Vec<&str> = args.split_whitespace().collect();
    if words.len() == 1 && is_filetype_query_token(words[0]) {
        return false;
    }
    words.iter().any(|w| is_filetype_set_token(w))
}

/// Returns `true` when `command` (stripped of leading `:`) is a `:set ft...` / `:set filetype...` command.
pub(super) fn is_filetype_set_command(command: &str) -> bool {
    let mut parts = command.split_whitespace();
    let Some(verb) = parts.next() else {
        return false;
    };
    verb == "set" && parts.any(is_filetype_set_token)
}

/// Returns `true` when `command` (stripped of leading `:`) is a read-only `:set ft?` / `:set filetype?` query.
pub(super) fn is_read_only_set_query(command: &str) -> bool {
    let mut parts = command.split_whitespace();
    let Some(verb) = parts.next() else {
        return false;
    };
    if verb != "set" {
        return false;
    }
    let Some(arg) = parts.next() else {
        return false;
    };
    parts.next().is_none() && is_filetype_query_token(arg)
}

fn execute_set(app: &mut App, args: &str) -> Result<(), String> {
    let opts: Vec<&str> = args.split_whitespace().collect();
    if opts.is_empty() {
        return Err(
            "Usage: :set <ft?|ft=auto|sam|tsv|csv|wrap|nowrap|wrap!|number|nonumber|colwidth=<N>|cw=<N>|bar|nobar|bar!|semantic|nosemantic|semantic!|light|dark|theme=light|theme=dark|theme=auto>"
                .to_string(),
        );
    }

    if opts.iter().any(|opt| is_filetype_set_token(opt)) {
        if opts.len() > 1 {
            return Err(
                "Filetype option (ft / filetype) cannot be combined with other :set options"
                    .to_string(),
            );
        }
        let tok = opts[0];
        let lower = tok.to_ascii_lowercase();
        if matches!(lower.as_str(), "ft?" | "filetype?") {
            app.status_msg = Some(app.format_filetype_query());
            return Ok(());
        }
        if matches!(lower.as_str(), "ft!" | "filetype!") {
            return Err(
                "Force modifier '!' is not supported for filetype — use :set ft=<auto|sam|tsv|csv>"
                    .to_string(),
            );
        }
        if matches!(lower.as_str(), "ft" | "filetype") {
            return Err(
                "Specify a filetype value (:set ft=<auto|sam|tsv|csv>) or query with :set ft?"
                    .to_string(),
            );
        }
        let val = tok
            .split_once('=')
            .map(|(_, v)| v)
            .unwrap_or("");
        let requested = crate::filetype::InputFormat::parse(val)?;
        let msg = app.switch_filetype(requested)?;
        app.status_msg = Some(msg);
        return Ok(());
    }
    let mut next_wrap = app.view().wrap;
    let mut wrap_touched = false;
    let mut next_numbers = app.show_line_numbers;
    let mut next_colwidth = app.max_col_width;
    let mut next_bars = app.show_bars;
    let mut next_semantic = app.semantic_colors;
    let mut next_light = app.light_theme;
    let mut next_mono = app.mono_theme;
    let mut next_align = app.align_numeric;

    for opt in opts {
        if let Some(val) = opt.strip_prefix("colwidth=").or_else(|| opt.strip_prefix("cw=")) {
            let n = val
                .parse::<usize>()
                .map_err(|_| format!("Invalid colwidth value '{val}' (expected integer 6..=120)"))?;
            next_colwidth = n.clamp(6, 120);
            continue;
        }
        if let Some(val) = opt.strip_prefix("theme=") {
            next_mono = val == "mono";
            match val {
                "light" => next_light = true,
                "dark" => next_light = false,
                "auto" => next_light = crate::tui::detect_light_theme_from_env(),
                "mono" => {}
                _ => {
                    let hint = crate::did_you_mean(val, ["light", "dark", "mono", "auto"])
                        .map(|s| format!(" — did you mean 'theme={s}'?"))
                        .unwrap_or_default();
                    return Err(format!(
                        "Invalid theme value '{val}'{hint} (valid: light, dark, mono, auto)"
                    ));
                }
            }
            continue;
        }
        match opt {
            "wrap" => {
                next_wrap = true;
                wrap_touched = true;
            }
            "nowrap" => {
                next_wrap = false;
                wrap_touched = true;
            }
            "wrap!" | "invwrap" => {
                next_wrap = !next_wrap;
                wrap_touched = true;
            }
            "number" | "nu" => next_numbers = true,
            "nonumber" | "nonu" => next_numbers = false,
            "number!" | "nu!" | "invnumber" | "invnu" => next_numbers = !next_numbers,
            "bar" => next_bars = true,
            "nobar" => next_bars = false,
            "bar!" | "invbar" => next_bars = !next_bars,
            "semantic" => next_semantic = true,
            "nosemantic" => next_semantic = false,
            "semantic!" | "invsemantic" => next_semantic = !next_semantic,
            "light" | "dark" => {
                next_light = opt == "light";
                next_mono = false;
            }
            "mono" => next_mono = true,
            "align" => next_align = true,
            "noalign" => next_align = false,
            _ => {
                let key_probe = opt.split_once('=').map(|(k, _)| format!("{k}="));
                let hint = crate::did_you_mean(opt, VALID_SET_OPTS)
                    .or_else(|| {
                        key_probe
                            .as_deref()
                            .and_then(|k| crate::did_you_mean(k, VALID_SET_OPTS))
                    })
                    .map(|s| format!(" — did you mean '{s}'?"))
                    .unwrap_or_default();
                return Err(format!(
                    "Unknown option '{opt}'{hint} (valid: ft?, ft=auto|sam|tsv|csv, wrap, number, colwidth=6..120, bar, semantic, theme=light|dark|mono|auto)"
                ));
            }
        }
    }

    if wrap_touched {
        let mut next = app.view().clone();
        next.wrap = next_wrap;
        app.push_view(next);
    }
    app.show_line_numbers = next_numbers;
    app.max_col_width = next_colwidth;
    app.show_bars = next_bars;
    app.semantic_colors = next_semantic;
    app.light_theme = next_light;
    app.align_numeric = next_align;
    app.mono_theme = next_mono || (!cfg!(test) && super::theme::detect_no_color_env());
    app.status_msg = Some(format!(
        "wrap={}, number={}, colwidth={}, bar={}, semantic={}, theme={}",
        if app.view().wrap { "on" } else { "off" },
        if app.show_line_numbers { "on" } else { "off" },
        app.max_col_width,
        if app.show_bars { "on" } else { "off" },
        if app.semantic_colors { "on" } else { "off" },
        if app.mono_theme { "mono" } else if app.light_theme { "light" } else { "dark" },
    ));
    Ok(())
}

fn execute_group(app: &mut App, args: &str) -> Result<(), String> {
    let tokens = split_unpack_args(args);
    if tokens.first().is_some_and(|key| {
        let parts = crate::ops::split_brace_aware_commas(key);
        parts.len() > 1 && parts.iter().all(|part| split_unpack_col_and_keys(part).is_none())
    }) {
        return super::analysis::execute(app, crate::analysis::Operation::Group, args, false);
    }
    if tokens.is_empty() {
        let group_col = app
            .current_phys_col()
            .ok_or_else(|| "No column under cursor".to_string())?;
        app.open_group_modal(group_col, &[]);
        return Ok(());
    }

    if tokens.len() == 1
        && tokens[0].contains(':')
        && resolve_ex_col(tokens[0], &app.table, app.view()).is_err()
    {
        let aggs = parse_group_aggs(&tokens, &app.table, app.view())?;
        let group_col = app
            .current_phys_col()
            .ok_or_else(|| "No column under cursor".to_string())?;
        app.open_group_modal(group_col, &aggs);
        return Ok(());
    }

    let group_col = resolve_ex_col(tokens[0], &app.table, app.view())?;
    let aggs = parse_group_aggs(&tokens[1..], &app.table, app.view())?;
    app.open_group_modal(group_col, &aggs);
    Ok(())
}

fn execute_tomd(
    app: &mut App,
    range: Option<ExportScope>,
    args: &str,
    bang: bool,
    is_visual_range: bool,
) -> Result<(), String> {
    let scope = range.unwrap_or(ExportScope::AllVisible);
    if matches!(scope, ExportScope::FrontMatterOnly { include_header: false, .. }) {
        return Err("Select table columns or rows for :tomd".to_string());
    }
    let path_arg = parse_path_arg(args)?;
    let mut buf = Vec::new();
    let rows = write_pretty_scope(&mut buf, &app.table, app.view(), scope, PrettyStyle::Markdown)
        .map_err(|e| format!("Markdown export failed: {e}"))?;
    let md = String::from_utf8(buf).map_err(|e| e.to_string())?;
    let contents = if matches!(scope, ExportScope::FrontMatterOnly { include_header: true, .. }) {
        "header".to_owned()
    } else {
        row_count(rows)
    };
    let omitted = if is_visual_range && app.visual_export_force_meta(scope) {
        " · file comments omitted"
    } else {
        ""
    };
    if let Some(path) = path_arg {
        // Strict policy for `:tomd`: never silently overwrite `save_target` without `!`, never
        // write Markdown into `.xlsx` or `.gz` even with `!`, and emit `:tomd!` in collision hints (F01/C1).
        if path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("gz"))
        {
            return Err(
                "Cannot write Markdown to .gz file — export to an uncompressed .md or .txt file instead"
                    .to_string(),
            );
        }
        let policy = check_write_target_policy(app, &path, bang, "tomd", false, false)?;
        let destination = super::review::ExportTarget::new(app, &path);
        crate::writer::commit_file_atomically(&path, policy, |mut file| {
            std::io::Write::write_all(&mut file, md.as_bytes())?;
            Ok(rows)
        })
        .map_err(|e| format!("Write failed: {e}"))?;
        app.ex_live_caches.borrow_mut().clear_io_caches();
        destination.finish(app, &path, None, false, false);
        let clip_res = app.copy_text_only(md);
        let clip_note = match clip_res {
            ClipboardResult::NativeCopied => "and copied to clipboard",
            ClipboardResult::Osc52Sent => "and sent via OSC52",
            ClipboardResult::Failed => "(clipboard unavailable)",
        };
        app.status_msg = Some(format!(
            "Wrote Markdown table ({contents}){omitted} to {} {clip_note}",
            path.display()
        ));
    } else {
        let clip_res = app.copy_text_only(md);
        app.status_msg = Some(format_clipboard_status(
            clip_res,
            format!("Markdown table ({contents}){omitted} to clipboard"),
        ));
    }
    Ok(())
}

const RESTORED_COLUMNS: &str = "Cannot replay these restored columns after the fixed CLI steps. Export the view with :w <file>.";

fn cut_replays(table: &DataTable, view: &TableView, expected: &[usize], cut: &crate::ops::CutSpec) -> bool {
    parse_cut_spec(&crate::ops::format_cut_spec(cut))
        .and_then(|spec| apply_cut(&spec, table, expected))
        .is_ok_and(|order| order == view.col_order)
}

fn execute_cli(app: &mut App) -> Result<(), String> {
    if app.member.is_some() {
        return Err("ZIP entries are interactive only. Export the table and reopen it before :cli.".into());
    }
    if app.view().marked_parent.is_some() {
        return Err("Marked row snapshots cannot be replayed. Export with :w <file>.".into());
    }
    if app.table.has_cell_edits() {
        return Err("Cell replacements require an export. Use :w <file> to save the edited view.".into());
    }
    if app.table.is_genomic_result() || app.table.bio_format() == crate::table::BioFormat::Bed
        && (app.table.base_num_cols()..app.table.num_cols()).any(|col| {
            app.table.extra_col_kind(col) == Some(crate::table::ExtraColumnKind::BedLength)
        })
    {
        return Err("This genomic transform has no CLI replay. Export the current view with :w.".into());
    }
    if app.history.has_edited_buffer() {
        return Err("Cannot replay table edits from the original input. Export this table with :w <file>.".into());
    }
    if app.table.row_layout().edited || app.table.has_edited_front_matter() {
        return Err("Cannot generate equivalent CLI for a manually changed header or metadata. Export this table with :w <file>.".into());
    }
    if app.view().has_manual_row_hides {
        return Err(
            "Cannot generate equivalent CLI: manually removed rows (dd/V-d) have no CLI flag — use :w <file> to export current view"
                .to_string(),
        );
    }
    let view = app.view();
    let prefix_filters = view.cli_prefix_ops.iter().filter_map(|op| match op {
        crate::ops::PipelineOp::Filter(expr) => Some(expr.as_str()),
        _ => None,
    });
    let active_filters = view.filter_rules.iter().filter(|rule| rule.enabled)
        .map(|rule| rule.expr.as_str());
    for filter in prefix_filters.chain(active_filters) {
        if crate::expr::filter_uses_external_file(filter).map_err(|err| err.to_string())? {
            return Err("Cannot replay a filter with a frozen @file list. Use :w <file> to export the current view.".into());
        }
    }
    let expected = crate::cli::compute_expected_col_order(&app.table, view);
    if let Some(reason) = view.cli_replay_gap {
        return Err(reason.into());
    }
    if view.col_order != expected && !cut_replays(
        &app.table, view, &expected,
        &crate::cli::col_order_as_cut_spec(&app.table, &view.col_order, &expected),
    ) {
        return Err(RESTORED_COLUMNS.into());
    }
    let file_str = app
        .source_path
        .as_deref()
        .map(|p| p.to_string_lossy().into_owned());
    let sheet_opt = app.excel_meta.as_ref().and_then(|meta| {
        if meta.sheets.len() > 1 || meta.active_index > 0 {
            let name = meta.active_sheet_name();
            // Match `src/cli.rs::apply_sheet_arg`: any all-ASCII-digit string (even > usize::MAX,
            // e.g. a 31-digit Excel sheet name) or literal "?" is parsed specially by `--sheet`
            // rather than as a sheet name; emit the unambiguous 1-based index instead (UX01).
            if (!name.is_empty() && name.bytes().all(|b| b.is_ascii_digit())) || name == "?" {
                Some((meta.active_index + 1).to_string())
            } else {
                Some(name.to_string())
            }
        } else {
            None
        }
    });
    let emit_format = if app.current_input_format.is_explicit() {
        Some(app.current_input_format)
    } else if app.table.bio_format() == crate::table::BioFormat::Sam
        && app.current_filetype_source == crate::filetype::FiletypeSource::Records
    {
        Some(crate::filetype::InputFormat::Sam)
    } else {
        None
    };
    let replay_load_opts = match emit_format {
        Some(crate::filetype::InputFormat::Tsv | crate::filetype::InputFormat::Csv) => {
            app.input_origin.plain_opts
        }
        _ => app.load_opts,
    };
    let cli_cmd = crate::cli::format_cli_command_full_with_format(
        file_str.as_deref(),
        Some(replay_load_opts),
        app.explicit_delimiter,
        emit_format,
        sheet_opt.as_deref(),
        &app.table,
        app.view(),
    );
    let clip_res = app.copy_text_only(cli_cmd.clone());
    app.status_msg = Some(format_clipboard_status(
        clip_res,
        if app.source_path.is_none() {
            format!("CLI (stdin input uses '-'): {cli_cmd}")
        } else {
            format!("CLI: {cli_cmd}")
        },
    ));
    Ok(())
}

fn execute_in(app: &mut App, args: &str, negate: bool) -> Result<(), String> {
    let cmd_name = if negate { "notin" } else { "in" };
    let raw = args.trim();
    if raw.is_empty() {
        return Err(format!("Usage: :{cmd_name} <values_or_@file:$col>"));
    }
    let Some(phys_col) = app.current_phys_col() else {
        return Err("No column under cursor".to_string());
    };
    let Some(col_ref) = format_col_expr_ref(phys_col, &app.table, &app.view().col_order) else {
        return Err("No column under cursor".to_string());
    };

    let op = if negate { "not in" } else { "in" };
    let expr = if raw.starts_with('@') {
        format!("{col_ref} {op} {raw}")
    } else {
        let body = strip_balanced_outer_parens(raw, cmd_name)?;
        let values = parse_ex_in_values(body)?;
        if values.is_empty() {
            return Err(format!("Usage: :{cmd_name} <values_or_@file:$col>"));
        }
        let quoted: Vec<String> = values
            .iter()
            .map(|v| format!("\"{}\"", escape_filter_str(v)))
            .collect();
        format!("{col_ref} {op} ({})", quoted.join(", "))
    };

    app.apply_filter_expr(expr)?;
    app.status_msg = Some(format!(
        "Filtered: {} rows (Esc/q to pop)",
        app.view().row_indices.len()
    ));
    Ok(())
}

/// Strips a single pair of outer `(...)` ONLY when the opening `(` at byte 0 matches the
/// closing `)` at `raw.len() - 1` (ignoring parens inside quotes), so `:in (EGFR)` and
/// `:in (EGFR, TP53)` work while `:in (a), (b)` is preserved intact and `:in (EGFR` errors.
fn strip_balanced_outer_parens<'a>(raw: &'a str, cmd_name: &str) -> Result<&'a str, String> {
    if !raw.starts_with('(') {
        return Ok(raw);
    }
    let mut depth = 0usize;
    let mut in_quote: Option<char> = None;
    let mut esc = false;
    let mut first_close_end: Option<usize> = None;
    for (idx, ch) in raw.char_indices() {
        if esc {
            esc = false;
            continue;
        }
        if let Some(q) = in_quote {
            if ch == '\\' {
                esc = true;
            } else if ch == q {
                in_quote = None;
            }
            continue;
        }
        match ch {
            '"' | '\'' => in_quote = Some(ch),
            '(' => depth += 1,
            ')' => {
                depth = depth.saturating_sub(1);
                if depth == 0 && first_close_end.is_none() {
                    first_close_end = Some(idx + 1);
                }
            }
            _ => {}
        }
    }
    if depth > 0 {
        return Err(format!(
            "Unclosed '(' in :{cmd_name} list — close with ')' or quote literal value"
        ));
    }
    if first_close_end == Some(raw.len()) {
        Ok(&raw[1..raw.len() - 1])
    } else {
        Ok(raw)
    }
}

fn parse_ex_in_values(raw: &str) -> Result<Vec<String>, String> {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;
    let mut out = Vec::new();

    while i < len {
        while i < len && (bytes[i].is_ascii_whitespace() || bytes[i] == b',') {
            i += 1;
        }
        if i >= len {
            break;
        }
        if matches!(bytes[i], b'"' | b'\'') {
            let quote = bytes[i];
            i += 1;
            let mut val = String::new();
            let mut closed = false;
            while i < len {
                if bytes[i] == quote {
                    i += 1;
                    closed = true;
                    break;
                }
                if bytes[i] == b'\\' && i + 1 < len {
                    let esc = bytes[i + 1];
                    match esc {
                        b'\\' => val.push('\\'),
                        b if b == quote => val.push(quote as char),
                        b'n' if quote == b'"' => val.push('\n'),
                        b'r' if quote == b'"' => val.push('\r'),
                        b't' if quote == b'"' => val.push('\t'),
                        _ => {
                            val.push('\\');
                            let Some(ch) = raw[i + 1..].chars().next() else {
                                break;
                            };
                            val.push(ch);
                            i += 1 + ch.len_utf8();
                            continue;
                        }
                    }
                    i += 2;
                    continue;
                }
                let Some(ch) = raw[i..].chars().next() else {
                    break;
                };
                val.push(ch);
                i += ch.len_utf8();
            }
            if !closed {
                return Err("Unterminated quote in value list".to_string());
            }
            out.push(val);
        } else {
            let start = i;
            while i < len && !bytes[i].is_ascii_whitespace() && bytes[i] != b',' {
                i += 1;
            }
            out.push(raw[start..i].to_string());
        }
    }

    Ok(out)
}

fn execute_clean(app: &mut App) -> Result<(), String> {
    let view = app.view();
    if view.col_order.is_empty() {
        return Err("No visible columns to clean".to_string());
    }
    let outcome = clean_empty_columns(&app.table, view);
    let report = format_clean_report(&outcome, true);
    if outcome.hidden_col_names.is_empty() {
        app.status_msg = Some(report);
        return Ok(());
    }
    let mut next = view.clone();
    next.apply_col_order(&app.table, outcome.kept_col_order)
        .map_err(|e| e.to_string())?;
    app.push_view(next);
    app.status_msg = Some(report);
    Ok(())
}

fn unescape_braced_col_name(inner: &str) -> String {
    if !inner.contains('\\') {
        return inner.to_string();
    }
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(next) = chars.next()
        {
            out.push(next);
        } else {
            out.push(ch);
        }
    }
    out
}

fn resolve_dollar_col_token(
    tok: &str,
    table: &DataTable,
    col_order: &[usize],
) -> Result<usize, String> {
    let raw_body = tok
        .strip_prefix('$')
        .ok_or_else(|| format!("Invalid column reference: {tok}"))?;
    let (body, braced) = match raw_body
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
    {
        Some(inner) => (unescape_braced_col_name(inner), true),
        None => (raw_body.to_string(), false),
    };
    if body.is_empty() {
        return Err("Empty column reference '$'".to_string());
    }
    if !braced && body == "NF" {
        return col_order
            .last()
            .copied()
            .ok_or_else(|| "No visible columns".to_string());
    }
    if !braced && body.bytes().all(|b| b.is_ascii_digit()) {
        let idx = body
            .parse::<usize>()
            .map_err(|_| format!("Invalid column index: {tok}"))?;
        if idx == 0 || idx > col_order.len() {
            return Err(format!(
                "Column index {idx} out of bounds (visible columns: {})",
                col_order.len()
            ));
        }
        return Ok(col_order[idx - 1]);
    }
    table
        .resolve_col_by_name(&body, col_order)
        .ok_or_else(|| format!("Unknown column '{body}'"))
}

/// Splits a unified `:unpack` token into `(col_part, keys_part)` at the first `:` outside `${...}`.
fn split_unpack_col_and_keys(tok: &str) -> Option<(&str, &str)> {
    if let Some(after_open) = tok.strip_prefix("${") {
        let bytes = after_open.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'}' {
                let col_end = 2 + i + 1;
                let rest = &tok[col_end..];
                let keys_part = rest.strip_prefix(':')?;
                return Some((&tok[..col_end], keys_part));
            }
            i += 1;
        }
        return None;
    }
    tok.split_once(':')
}

/// Resolves a `:unpack` column token (with or without leading `$`, e.g. `$attributes`, `${my col}`,
/// `$NF`, `$9`, `attributes`, `9`) into a physical column index.
fn resolve_unpack_col_token(
    tok: &str,
    table: &DataTable,
    col_order: &[usize],
) -> Result<usize, String> {
    if tok.starts_with('$') {
        return resolve_dollar_col_token(tok, table, col_order);
    }
    if tok.is_empty() {
        return Err("Empty column reference".to_string());
    }
    if tok.bytes().all(|b| b.is_ascii_digit()) {
        let idx = tok
            .parse::<usize>()
            .map_err(|_| format!("Invalid column index: {tok}"))?;
        if idx == 0 || idx > col_order.len() {
            return Err(format!(
                "Column index {idx} out of bounds (visible columns: {})",
                col_order.len()
            ));
        }
        return Ok(col_order[idx - 1]);
    }
    table
        .resolve_col_by_name(tok, col_order)
        .ok_or_else(|| unknown_col_msg(tok, table))
}

/// Resolves an unprefixed bare `:unpack` token (no `+`, `$`, `:`, or `,`) as a target column
/// using an `O(1)` KV-column heuristic that never misclassifies rare KV keys on a KV cursor col.
fn resolve_bare_unpack_target_col(
    tok: &str,
    table: &DataTable,
    view: &TableView,
    cur_col: Option<usize>,
    explicit_sep: Option<(u8, u8)>,
) -> Option<usize> {
    if tok.is_empty() || tok.contains(',') || tok.contains(':') || tok.starts_with(['$', '+', '-'])
    {
        return None;
    }
    let cand_phys = resolve_unpack_col_token(tok, table, &view.col_order).ok()?;
    if tok.bytes().all(|b| b.is_ascii_digit()) {
        return Some(cand_phys);
    }
    let col_has_kv = |phys: usize| -> bool {
        if let Some((pair_sep, kv_sep)) = explicit_sep {
            !discover_kv_keys_bounded_with_dialect(
                table,
                &view.row_indices,
                phys,
                Some(200),
                crate::kv::KvDialect::Delimited { pair_sep, kv_sep },
                Some(1),
            )
            .is_empty()
        } else {
            col_has_any_kv_sample(table, &view.row_indices, phys, 200)
        }
    };
    let cur_is_kv = cur_col.is_some_and(col_has_kv);
    if !cur_is_kv {
        return Some(cand_phys);
    }
    let cur_phys = cur_col?;
    let cur_dialect = explicit_sep
        .map(|(pair_sep, kv_sep)| crate::kv::KvDialect::Delimited { pair_sep, kv_sep })
        .or_else(|| infer_kv_dialect(table, &view.row_indices, cur_phys));
    let cur_keys = match cur_dialect {
        Some(dialect) => discover_kv_keys_bounded_with_dialect(
            table,
            &view.row_indices,
            cur_phys,
            Some(200),
            dialect,
            Some(1_000),
        ),
        None => Vec::new(),
    };
    if cur_keys.iter().any(|k| k == tok) {
        return None;
    }
    if cand_phys == cur_phys {
        return Some(cand_phys);
    }
    if col_has_kv(cand_phys) {
        Some(cand_phys)
    } else {
        None
    }
}

fn push_comma_keys(raw_keys: &mut Vec<String>, s: &str) {
    for part in s.split(',') {
        let k = part.trim();
        if !k.is_empty() {
            raw_keys.push(k.to_string());
        }
    }
}

/// Strips matching outer single/double quotes from a TUI `:unpack -s` separator token
/// when `len >= 4` (e.g. `';:'` -> `;:`) so CLI-copied `-s ';:'` works verbatim in Ex mode
/// without colliding with valid 2-byte literal quote delimiters like `'=` or `'"`.
fn strip_tui_sep_quotes(s: &str) -> &str {
    if s.len() >= 4
        && ((s.starts_with('\'') && s.ends_with('\''))
            || (s.starts_with('"') && s.ends_with('"')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// Freeze earlier operations in order for :cli replay before a stage changes
/// the visible columns or binds derived data to today's input rows.
pub(super) fn freeze_view(app: &App) -> TableView {
    let mut view = app.view().clone();
    // A later edit may restore the input but leave a derived snapshot or
    // frozen row order that was computed from the intermediate values.
    if app.table.has_cell_edits() {
        view.cli_replay_gap = Some("A fixed step used edited values. Export the view with :w <file>.");
    }
    let expected = crate::cli::compute_expected_col_order(&app.table, &view);
    if view.col_order != expected {
        let cut = crate::cli::col_order_as_cut_spec(&app.table, &view.col_order, &expected);
        if !cut_replays(&app.table, &view, &expected, &cut) {
            view.cli_replay_gap = Some(RESTORED_COLUMNS);
        }
        view.cli_prefix_ops.push(PipelineOp::Cut(cut));
    }
    for rule in view.filter_rules.iter().filter(|rule| rule.enabled) {
        view.cli_prefix_ops.push(PipelineOp::Filter(rule.expr.clone()));
    }
    if let Some(keys) = view.sort_spec.take().filter(|keys| !keys.is_empty()) {
        view.cli_prefix_ops.push(PipelineOp::Sort(keys));
    }
    view.base_row_indices = view.row_indices.clone();
    view.clear_filter_rules();
    view
}

pub(super) fn note_marked_columns(view: &mut TableView) {
    if let Some(parent) = &mut view.marked_parent {
        std::sync::Arc::make_mut(parent).view.cli_replay_gap =
            Some("Columns created in marked rows cannot be replayed. Export the view with :w <file>.");
    }
}

fn execute_unpack(app: &mut App, args: &str) -> Result<(), String> {
    if app.view().transposed {
        return Err("Unpack is unavailable in transposed view".to_string());
    }

    let view = app.view().clone();
    let cur_col = app.current_phys_col();
    let mut keep_source = false;
    let mut explicit_sep: Option<(u8, u8)> = None;
    let mut target_phys_col: Option<usize> = None;
    let mut raw_keys: Vec<String> = Vec::new();
    let mut all_keys = false;

    let tokens = split_unpack_args(args);
    let mut idx = 0usize;
    while idx < tokens.len() {
        let tok = tokens[idx];
        idx += 1;

        if matches!(tok, "-k" | "--keep") {
            keep_source = true;
            continue;
        }
        if matches!(tok, "-s" | "--sep") {
            let Some(&raw_sep) = tokens.get(idx) else {
                return Err(format!(
                    "Missing separator after '{tok}' (expected <pair_sep><kv_sep>, e.g. {tok} ,:)"
                ));
            };
            idx += 1;
            explicit_sep = Some(parse_unpack_sep(strip_tui_sep_quotes(raw_sep))?);
            continue;
        }
        if let Some(raw_sep) = tok.strip_prefix("--sep=") {
            explicit_sep = Some(parse_unpack_sep(strip_tui_sep_quotes(raw_sep))?);
            continue;
        }
        if let Some(raw_sep) = tok.strip_prefix("-s")
            && !raw_sep.is_empty()
        {
            explicit_sep = Some(parse_unpack_sep(strip_tui_sep_quotes(raw_sep))?);
            continue;
        }
        if tok.starts_with('-') {
            return Err(format!(
                "Unknown unpack flag '{tok}' (use -k / --keep, -s <pair><kv> / --sep <pair><kv>, or +col:keys)"
            ));
        }
        if tok == "+" {
            keep_source = true;
            continue;
        }
        if all_keys {
            return Err("Use :* alone without additional key names".into());
        }

        // Unified CLI/TUI syntax: leading `+` keeps the source column (e.g. `:unpack +attributes:gene`,
        // `:unpack +attributes`, `:unpack +$NF:gene`, `:unpack +:gene`).
        let (has_plus, body) = match tok.strip_prefix('+') {
            Some(rest) if !rest.is_empty() => {
                keep_source = true;
                (true, rest)
            }
            _ => (false, tok),
        };

        // Explicit `col:key1,key2` (or `:key1,key2` for cursor col).
        if let Some((col_part, keys_part)) = split_unpack_col_and_keys(body) {
            if target_phys_col.is_some() || !raw_keys.is_empty() {
                return Err(format!(
                    "Unexpected column/key spec '{tok}' (target or keys already specified)"
                ));
            }
            if !col_part.is_empty() {
                target_phys_col =
                    Some(resolve_unpack_col_token(col_part, &app.table, &view.col_order)?);
            }
            match crate::kv::parse_unpack_keys(keys_part)? {
                Some(keys) => raw_keys = keys,
                None => all_keys = true,
            }
            continue;
        }

        // Explicit `$col` / `+$col` / `+col` target column.
        if body.starts_with('$') {
            if target_phys_col.is_some() || !raw_keys.is_empty() {
                return Err(format!(
                    "Unexpected column reference '{tok}' (specify target column before keys)"
                ));
            }
            target_phys_col = Some(resolve_dollar_col_token(body, &app.table, &view.col_order)?);
            continue;
        }
        if has_plus {
            if target_phys_col.is_some() || !raw_keys.is_empty() {
                return Err(format!(
                    "Unexpected '+{body}' (specify +col or +:keys first)"
                ));
            }
            target_phys_col = Some(resolve_unpack_col_token(body, &app.table, &view.col_order)?);
            continue;
        }

        // Bare column name before keys (e.g. `:unpack attributes` or `:unpack attributes ID,Name`).
        if target_phys_col.is_none()
            && raw_keys.is_empty()
            && !body.contains(',')
            && let Some(resolved) =
                resolve_bare_unpack_target_col(body, &app.table, &view, cur_col, explicit_sep)
        {
            target_phys_col = Some(resolved);
            continue;
        }

        if body.contains('*') {
            return Err("Use :* alone to unpack all keys, or specify a list of key names".into());
        }
        push_comma_keys(&mut raw_keys, body);
    }

    let phys_col = match target_phys_col {
        Some(c) => c,
        None => cur_col.ok_or_else(|| "No column under cursor".to_string())?,
    };

    let source_name = app
        .table
        .col_name(phys_col)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("col_{}", phys_col + 1));

    let unpack_col_ref = if let Some(name) = crate::expr::unique_col_name(&app.table, phys_col) {
        Some(ColRef::Name(name.to_string()))
    } else if let Some(vis_pos) = view.col_order.iter().position(|&c| c == phys_col) {
        Some(ColRef::Index(vis_pos + 1))
    } else if let Some(name) = app.table.col_name(phys_col)
        && !name.is_empty()
        && app.table.resolve_col_by_name(name, &view.col_order) == Some(phys_col)
    {
        Some(ColRef::Name(name.to_string()))
    } else {
        Some(ColRef::Index(phys_col + 1))
    };

    let pre_unpack_view = freeze_view(app);

    let requested = if raw_keys.is_empty() {
        None
    } else {
        Some(raw_keys.as_slice())
    };
    let prev_extra_len = app.table.extra_col_count();
    let prev_num_cols = app.table.num_cols();
    let outcome = apply_unpack_detailed(
        &mut app.table,
        &pre_unpack_view,
        phys_col,
        requested,
        keep_source,
        explicit_sep,
    )
    .map_err(|e| e.to_string())?;
    let mut next_view = outcome.view;
    let created = outcome.col_names;
    let newly_created = app.table.extra_col_count().saturating_sub(prev_extra_len);
    if newly_created > 0 {
        if let Some(parent) = &mut next_view.marked_parent {
            let parent = std::sync::Arc::make_mut(parent);
            parent.view.flag_disabled_projection_filters(&app.table);
            for col in prev_num_cols..app.table.num_cols() {
                if !parent.view.col_order.contains(&col) {
                    parent.view.col_order.push(col);
                }
                if let Some(prefix) = &mut parent.view.prefix_col_order
                    && !prefix.contains(&col)
                {
                    prefix.push(col);
                }
            }
        }
        note_marked_columns(&mut next_view);
    }
    let reused = created.len().saturating_sub(newly_created);
    let unpack_op = PipelineOp::Unpack {
        col: unpack_col_ref,
        keys: requested.map(|ks| ks.to_vec()),
        keep: keep_source,
        sep: explicit_sep,
    };
    next_view.cli_prefix_ops.push(unpack_op);
    next_view.prefix_col_order = Some(next_view.col_order.clone());
    app.push_view(next_view);
    if newly_created > 0 {
        app.last_table_edit = None;
    }
    let sep_note = match outcome.used_sep {
        Some((p, k)) => format!("sep {}; ", format_sep_pair(p, k)),
        None => String::new(),
    };
    let zero_vis_note = if outcome.zero_visible_match_keys.is_empty() {
        String::new()
    } else if outcome.zero_visible_match_keys.len() == 1 {
        format!(
            "; 0 matches for '{}' in current filtered rows",
            outcome.zero_visible_match_keys[0]
        )
    } else {
        format!(
            "; 0 matches for {} keys in current filtered rows",
            outcome.zero_visible_match_keys.len()
        )
    };
    app.status_msg = Some(if reused == 0 {
        format!(
            "Unpacked {} keys from {source_name} ({sep_note}u to undo{zero_vis_note})",
            created.len()
        )
    } else if newly_created == 0 {
        format!(
            "Reused {reused} unpacked key{} from {source_name} ({sep_note}u to undo{zero_vis_note})",
            if reused == 1 { "" } else { "s" }
        )
    } else {
        format!(
            "Unpacked {} keys from {source_name} (+{newly_created} new, {reused} reused; {sep_note}u to undo{zero_vis_note})",
            created.len()
        )
    });
    Ok(())
}

pub(super) fn parse_path_arg(args: &str) -> Result<Option<PathBuf>, String> {
    let trimmed = args.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let (_, unquoted) = unquote_single_arg(trimmed, "file path")?;
    if unquoted.is_empty() {
        return Err("File path cannot be empty".to_string());
    }
    Ok(Some(resolve_ex_path(unquoted)?))
}

/// Returns true when `Ctrl+f` in `:` mode should escalate to `CutModal` instead of `FilterModal`.
pub(crate) fn should_open_cut_modal(input: &str) -> bool {
    let raw = input.trim().trim_start_matches(':').trim();
    let (_, after_range) = split_range_syntax(raw);
    let after_range = after_range.trim_start();
    let first_word = after_range
        .split_whitespace()
        .next()
        .unwrap_or("");
    matches!(first_word, "cut" | "c")
}

/// Parses and applies a cut specification string (with optional `-v`/`--complement` and `-f`) onto `app`.
pub(crate) fn preview_cut_spec_col_count(app: &App, raw_spec: &str) -> Result<usize, String> {
    let (_, complement, spec_str) = split_cut_flags_prefix(raw_spec.trim());
    if spec_str.is_empty() {
        return Err("Missing column specification".to_string());
    }
    let mut spec = parse_cut_spec(spec_str).map_err(|e| e.to_string())?;
    if complement {
        spec = invert_cut_spec(spec);
    }
    let new_order =
        apply_cut(&spec, &app.table, &app.view().col_order).map_err(|e| e.to_string())?;
    Ok(new_order.len())
}

pub(crate) fn apply_cut_spec_input(app: &mut App, raw_spec: &str) -> Result<(), String> {
    let (_, complement, spec_str) = split_cut_flags_prefix(raw_spec.trim());
    if spec_str.is_empty() {
        return Err("Missing column specification for :cut".to_string());
    }
    let mut spec = parse_cut_spec(spec_str).map_err(|e| e.to_string())?;
    if complement {
        spec = invert_cut_spec(spec);
    }
    let new_order =
        apply_cut(&spec, &app.table, &app.view().col_order).map_err(|e| e.to_string())?;
    if new_order.is_empty() {
        return Err("Select at least one visible column".to_string());
    }
    let mut next = app.view().clone();
    next.apply_col_order(&app.table, new_order)
        .map_err(|e| e.to_string())?;
    let ncols = next.col_order.len();
    app.push_view(next);
    app.status_msg = Some(format!("Cut: {ncols} cols"));
    Ok(())
}

/// Extracts a draft filter expression from `:` mode input when escalating via `Ctrl+f`.
pub(crate) fn extract_filter_draft(input: &str) -> Option<String> {
    let raw = input.trim().trim_start_matches(':').trim();
    if raw.starts_with('$') && raw != "$" && !raw.starts_with("$,") {
        return Some(raw.to_string());
    }
    extract_cmd_draft(input, &["filter", "f"])
}

/// Extracts a draft cut specification from `:` mode input when escalating via `Ctrl+f`.
pub(crate) fn extract_cut_draft(input: &str) -> Option<String> {
    extract_cmd_draft(input, &["cut", "c"])
}

fn extract_cmd_draft(input: &str, cmds: &[&str]) -> Option<String> {
    let raw = input.trim().trim_start_matches(':').trim();
    let (_, after_range) = split_range_syntax(raw);
    let after_range = after_range.trim_start();
    let (cmd, _, args) = split_command_and_args(after_range);
    if cmds.contains(&cmd) {
        let draft = args.trim();
        if !draft.is_empty() {
            return Some(draft.to_string());
        }
    }
    None
}

/// Returns `(range_prefix_with_leading_ws, after_range_trimmed)` for preserving ranges like `'<,'>`.
pub(crate) fn split_input_range_prefix(input: &str) -> (&str, &str) {
    let raw = input.trim_start();
    let leading_len = input.len() - raw.len();
    let (range_prefix, after_range) = completion_range_syntax(raw);
    let range_len = range_prefix.map_or(0, str::len);
    let prefix_end = leading_len + range_len;
    (&input[..prefix_end], after_range.trim_start())
}

fn completion_range_syntax(raw: &str) -> (Option<&str>, &str) {
    let (range, tail) = split_substitute_range(raw);
    let query = tail.trim_start();
    if !query.is_empty() && ("substitute".starts_with(query) || substitution_command(raw).is_some()) {
        (range, tail)
    } else {
        split_range_syntax(raw)
    }
}

/// Returns whether a command name accepts an explicit line range prefix (e.g. `'<,'>`).
fn is_range_capable_command(name: &str) -> bool {
    matches!(name, "w" | "w!" | "saveas" | "wq" | "tomd" | "tomd!" | "bed" | "sam" | "vcf" | "vi" | "substitute" | "mutate")
}

/// Formats the insertion text for a command chosen from the Ex Command Palette
/// (e.g. `g/pat/` inserts `g/` without literal `pat/ `, zero-arg commands omit trailing space).
pub(crate) fn format_palette_command_insert(name: &str) -> String {
    match name {
        "g/pat/" => "g/".to_string(),
        "substitute" => "s/".to_string(),
        "v/pat/" => "v/".to_string(),
        _ if is_zero_arg_command(name) => name.to_string(),
        _ => format!("{name} "),
    }
}

/// Returns fuzzy command palette matches for the active `:` command input.
pub(crate) fn match_commands_for_input(input: &str) -> Vec<&'static CommandSpec> {
    let raw = input.trim_start().trim_start_matches(':').trim_start();
    if raw.starts_with('$') && !raw.starts_with("$,") {
        return Vec::new();
    }
    if raw.starts_with("g/") || raw.starts_with("v/") {
        return Vec::new();
    }
    let (range_prefix, after_range) = completion_range_syntax(raw);
    let after_range = after_range.trim_start();
    if after_range.contains(char::is_whitespace) {
        return Vec::new();
    }
    let mut hits = match_commands(after_range);
    if range_prefix.is_some() {
        hits.retain(|spec| is_range_capable_command(spec.name));
    }
    hits
}

/// Returns `true` for Ex commands that take no required arguments and can execute directly.
pub(crate) fn is_zero_arg_command(name: &str) -> bool {
    matches!(
        name,
        "transpose"
            | "Explore"
            | "clean"
            | "clear"
            | "cli"
            | "tomd"
            | "header"
            | "meta"
            | "help"
            | "q"
            | "q!"
            | "qa"
            | "qa!"
            | "wq"
            | "stat"
            | "marked"
            | "refresh"
            | "cmp"
            | "unpin"
            | "nohlsearch"
            | "vi"
            | "w"
            | "w!"
    )
}

/// Origin of an inline Fish-style ghost autosuggestion in `:` Command mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GhostSource {
    History,
    Completion,
}

/// Inline Fish-style ghost suggestion computed for the current `:` command input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct GhostSuggestion {
    /// Complete suggested command string to insert on acceptance.
    pub full: String,
    /// Trailing suffix displayed in dimmed ghost text immediately after `cmd.input`.
    pub suffix: String,
    pub source: GhostSource,
}

/// Strips a case-insensitive prefix `prefix` from `candidate` on exact char boundaries,
/// returning the remaining suffix slice if `candidate` is strictly longer than `prefix`.
fn strip_prefix_ci<'a>(candidate: &'a str, prefix: &str) -> Option<&'a str> {
    if let Some(rest) = candidate.strip_prefix(prefix) {
        return (!rest.is_empty()).then_some(rest);
    }
    let mut cand_chars = candidate.char_indices();
    for p_ch in prefix.chars() {
        let (_, c_ch) = cand_chars.next()?;
        if !c_ch.eq_ignore_ascii_case(&p_ch) && c_ch.to_lowercase().ne(p_ch.to_lowercase()) {
            return None;
        }
    }
    let next_byte = cand_chars.next().map(|(i, _)| i)?;
    Some(&candidate[next_byte..])
}

/// Returns `ghost_full` up through the next word chunk of `ghost_suffix` (for `Alt+Right` / `Alt+f`),
/// normalizing prefix casing to match `ghost_full` on case-insensitive matches.
pub(crate) fn accept_ghost_next_word(ghost_full: &str, ghost_suffix: &str) -> String {
    let mut end = ghost_suffix.len();
    let mut seen_non_ws = false;
    for (idx, ch) in ghost_suffix.char_indices() {
        if ch.is_whitespace() {
            if seen_non_ws {
                end = idx + ch.len_utf8();
                break;
            }
        } else {
            seen_non_ws = true;
        }
    }
    let prefix_len = ghost_full.len().saturating_sub(ghost_suffix.len());
    if ghost_full.is_char_boundary(prefix_len)
        && ghost_full.is_char_boundary(prefix_len + end)
    {
        ghost_full[..prefix_len + end].to_string()
    } else {
        ghost_full.to_string()
    }
}

/// Matches command history entries against `query` for `Ctrl+r` reverse history search.
///
/// Ranking tiers (within each tier, newest entry first):
/// - Tier 0: prefix match (case-insensitive)
/// - Tier 1: contiguous substring match (case-insensitive)
/// - Tier 2: all whitespace-separated query tokens appear as substrings (case-insensitive)
/// - Tier 3: single-token fuzzy subsequence fallback
pub(crate) fn match_command_history<'a>(history: &'a [String], query: &str) -> Vec<&'a str> {
    let q = query.trim();
    if q.is_empty() {
        return history.iter().rev().map(String::as_str).collect();
    }
    let q_lower = q.to_lowercase();
    let tokens: Vec<&str> = q_lower.split_whitespace().collect();

    let mut scored: Vec<(u8, usize, &'a str)> = Vec::new();
    for (rev_idx, entry) in history.iter().rev().enumerate() {
        let lower = entry.to_lowercase();
        let tier = if lower.starts_with(&q_lower) {
            Some(0u8)
        } else if lower.contains(&q_lower) {
            Some(1u8)
        } else if tokens.len() > 1 && tokens.iter().all(|tok| lower.contains(tok)) {
            Some(2u8)
        } else if tokens.len() == 1 && is_subsequence(&q_lower, &lower) {
            Some(3u8)
        } else {
            None
        };
        if let Some(t) = tier {
            scored.push((t, rev_idx, entry.as_str()));
        }
    }
    scored.sort_by_key(|(t, rev_idx, _)| (*t, *rev_idx));
    scored.into_iter().map(|(_, _, s)| s).collect()
}

/// Unquotes and unescapes a (possibly partial) `@file` path prefix after `@`.
pub(crate) fn unquote_at_file_prefix(raw: &str) -> String {
    let Some((quote, body)) = raw
        .strip_prefix('"')
        .map(|b| ('"', b))
        .or_else(|| raw.strip_prefix('\'').map(|b| ('\'', b)))
    else {
        return raw.to_string();
    };
    let mut out = String::with_capacity(body.len());
    let mut chars = body.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            if let Some(next) = chars.next() {
                out.push(next);
            }
        } else if c == quote {
            break;
        } else {
            out.push(c);
        }
    }
    out
}

/// Formats a filesystem path candidate as an `@file` reference: quotes paths containing spaces
/// or expression delimiter characters, leaves directories and partial LCP expansions open for
/// further completion, and appends `:` for complete regular files so the cursor lands ready for
/// the mandatory column selector (I2).
pub(crate) fn format_at_file_insert(path: &str, is_complete_file: bool) -> String {
    let needs_quotes = path.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '"' | '\''
                    | '('
                    | ')'
                    | '['
                    | ']'
                    | '{'
                    | '}'
                    | '\\'
                    | ','
                    | ':'
                    | '#'
                    | ';'
                    | '='
                    | '<'
                    | '>'
                    | '!'
                    | '~'
                    | '&'
                    | '|'
                    | '$'
            )
    });
    if path.ends_with('/') || !is_complete_file {
        if needs_quotes {
            format!("@\"{}", escape_filter_str(path))
        } else {
            format!("@{path}")
        }
    } else if needs_quotes {
        format!("@\"{}\":$", escape_filter_str(path))
    } else {
        format!("@{path}:$")
    }
}

fn pick_candidate<T>(items: &[T], selected: usize, backward: bool) -> Option<&T> {
    if items.is_empty() {
        return None;
    }
    let idx = if backward {
        selected.min(items.len() - 1)
    } else {
        selected % items.len()
    };
    Some(&items[idx])
}

fn split_last_unpack_token(s: &str) -> (&str, &str) {
    let bytes = s.as_bytes();
    let mut i = 0;
    let mut in_braces = false;
    let mut last_ws_end = 0;
    while i < bytes.len() {
        if !in_braces && bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            in_braces = true;
            i += 2;
            continue;
        }
        if in_braces {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'}' {
                in_braces = false;
            }
            i += 1;
            continue;
        }
        let Some(ch) = s[i..].chars().next() else {
            break;
        };
        if ch.is_whitespace() {
            last_ws_end = i + ch.len_utf8();
        }
        i += ch.len_utf8();
    }
    (&s[..last_ws_end], &s[last_ws_end..])
}

fn split_last_ws_token(s: &str) -> (&str, &str) {
    match s.rfind(char::is_whitespace) {
        Some(pos) => {
            let split_at = pos + s[pos..].chars().next().map_or(1, char::len_utf8);
            (&s[..split_at], &s[split_at..])
        }
        None => ("", s),
    }
}

fn collect_ex_col_names(table: &DataTable, view: &TableView) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for &phys in &view.col_order {
        if let Some(name) = table.col_name(phys)
            && !name.is_empty()
            && seen.insert(name.to_string())
        {
            out.push(name.to_string());
        }
    }
    for phys in 0..table.num_cols() {
        if view.col_order.contains(&phys) {
            continue;
        }
        if let Some(name) = table.col_name(phys)
            && !name.is_empty()
            && table.resolve_col_by_name(name, &view.col_order) == Some(phys)
            && seen.insert(name.to_string())
        {
            out.push(name.to_string());
        }
    }
    out
}

fn match_col_names(query: &str, names: &[String]) -> Vec<String> {
    if query.is_empty() {
        return names.to_vec();
    }
    let query_lower = query.to_lowercase();
    let mut scored: Vec<((u8, usize, usize), &String)> = Vec::new();
    for (idx, name) in names.iter().enumerate() {
        let tier = if name == query {
            Some(0)
        } else if name.starts_with(query) {
            Some(1)
        } else {
            let lower = name.to_lowercase();
            if lower == query_lower {
                Some(2)
            } else if lower.starts_with(&query_lower) {
                Some(3)
            } else if lower.contains(&query_lower) {
                Some(4)
            } else if is_subsequence(&query_lower, &lower) {
                Some(5)
            } else {
                None
            }
        };
        if let Some(t) = tier {
            scored.push(((t, name.len(), idx), name));
        }
    }
    scored.sort_by_key(|(rank, _)| *rank);
    scored.into_iter().map(|(_, s)| s.clone()).collect()
}

/// Splits optional `-v` / `--complement` and `-f` prefixes (in either order) from a cut specification.
pub(crate) fn split_cut_flags_prefix(args: &str) -> (&str, bool, &str) {
    let mut rest = args;
    let mut complement = false;
    let mut saw_f = false;

    for _ in 0..2 {
        if !complement && let Some(after) = strip_complement_flag(rest) {
            complement = true;
            rest = after;
            continue;
        }
        if !saw_f {
            let (f_prefix, after_f) = split_cut_f_prefix(rest);
            if !f_prefix.is_empty() {
                saw_f = true;
                rest = after_f;
                continue;
            }
        }
        break;
    }

    let consumed = &args[..args.len() - rest.len()];
    (consumed, complement, rest)
}

fn strip_complement_flag(s: &str) -> Option<&str> {
    if let Some(rest) = s.strip_prefix("--complement")
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return Some(rest.trim_start());
    }
    if let Some(rest) = s.strip_prefix("-v")
        && (rest.is_empty() || rest.starts_with(char::is_whitespace))
    {
        return Some(rest.trim_start());
    }
    None
}

/// Splits an optional leading `-f` (or `-f `) prefix from a cut specification.
pub(crate) fn split_cut_f_prefix(args: &str) -> (&str, &str) {
    if let Some(rest) = args.strip_prefix("-f") {
        if rest.is_empty() {
            return ("-f", "");
        }
        if let Some(first_ch) = rest.chars().next() {
            if first_ch.is_whitespace() {
                let trimmed_rest = rest.trim_start();
                let prefix_len = args.len() - trimmed_rest.len();
                return (&args[..prefix_len], trimmed_rest);
            }
            if first_ch.is_ascii_digit() || matches!(first_ch, '$' | '-') {
                return ("-f", rest);
            }
        }
    }
    ("", args)
}

/// Completes the column name segment before `cursor` in a `:cut` or `CutModal` spec input.
pub(crate) fn complete_cut_spec_input(
    spec: &mut String,
    cursor: &mut usize,
    table: &DataTable,
    view: &TableView,
) {
    let mut cur = (*cursor).min(spec.len());
    while cur > 0 && !spec.is_char_boundary(cur) {
        cur -= 1;
    }
    let before = &spec[..cur];
    let after = &spec[cur..];
    let trimmed = before.trim_start();
    let leading_ws = &before[..before.len() - trimmed.len()];

    let (f_prefix, _, body) = split_cut_flags_prefix(trimmed);
    if !f_prefix.is_empty() && body.is_empty() && !f_prefix.ends_with(char::is_whitespace) {
        let new_before = format!("{leading_ws}{f_prefix} ");
        *cursor = new_before.len();
        *spec = format!("{new_before}{after}");
        return;
    }
    let (list_prefix, raw_last) = match body.rfind(',') {
        Some(pos) => (&body[..=pos], &body[pos + 1..]),
        None => ("", body),
    };
    let ws_len = raw_last.len() - raw_last.trim_start().len();
    let seg_ws = &raw_last[..ws_len];
    let last_seg = &raw_last[ws_len..];
    let (seg_prefix, query) = if let Some(rest) = last_seg.strip_prefix("-$") {
        ("-$", rest)
    } else if let Some(rest) = last_seg.strip_prefix('-') {
        ("-", rest)
    } else if let Some(rest) = last_seg.strip_prefix('$') {
        ("$", rest)
    } else {
        ("", last_seg)
    };
    let names = collect_ex_col_names(table, view);
    let matches = match_col_names(query, &names);
    let Some(chosen) = matches.first() else {
        return;
    };
    let new_before = format!("{leading_ws}{f_prefix}{list_prefix}{seg_ws}{seg_prefix}{chosen}");
    *cursor = new_before.len();
    *spec = format!("{new_before}{after}");
}

/// Lists all filesystem entries matching `prefix` (directories end with `/`) without collapsing
/// multiple matches into a synthetic longest common prefix.
pub(crate) fn list_fs_path_candidates(prefix: &str) -> Vec<String> {
    let (dir_part, file_prefix) = match prefix.rfind('/') {
        Some(pos) => (&prefix[..=pos], &prefix[pos + 1..]),
        None => ("", prefix),
    };
    let dir_path = if dir_part.is_empty() {
        Path::new(".")
    } else {
        Path::new(dir_part)
    };
    paths::read_directory(dir_path)
        .unwrap_or_default()
        .into_iter()
        .filter(|s| s.starts_with(file_prefix))
        .map(|s| format!("{dir_part}{s}"))
        .collect()
}

fn longest_common_prefix(items: &[String]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let mut end = first.len();
    for item in &items[1..] {
        let mut new_end = 0;
        for (a, b) in first[..end].chars().zip(item.chars()) {
            if a == b {
                new_end += a.len_utf8();
            } else {
                break;
            }
        }
        end = new_end;
        if end == 0 {
            break;
        }
    }
    first[..end].to_string()
}

/// A single live candidate row displayed in the contextual `:` Ex Argument Drawer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExArgCandidate {
    /// Short primary label displayed on the left (e.g. `gene`, `+attributes:`, `$NF`, `wrap`).
    pub label: String,
    /// Optional compact metadata badge (e.g. `[KV]`, `[188/200]`, `[ON]`, `[OFF]`, `[dir]`).
    pub badge: String,
    /// Optional secondary preview / description (e.g. `e.g. EGFR, ALK`).
    pub detail: String,
    /// Full replacement for `cmd.input` when accepted.
    pub full_input: String,
    /// Cursor byte offset inside `full_input` after accepting this candidate.
    pub cursor_pos: usize,
}

impl ExArgCandidate {
    fn new(
        label: impl Into<String>,
        badge: impl Into<String>,
        detail: impl Into<String>,
        full_input: impl Into<String>,
    ) -> Self {
        let full_input = full_input.into();
        let cursor_pos = full_input.len();
        Self {
            label: label.into(),
            badge: badge.into(),
            detail: detail.into(),
            full_input,
            cursor_pos,
        }
    }
}

/// Live contextual argument helper & autocomplete drawer shown while typing Ex command arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExArgPalette {
    pub title: String,
    pub syntax_hint: String,
    pub candidates: Vec<ExArgCandidate>,
    /// True when candidates represent filesystem paths eligible for Tab LCP expansion.
    pub is_fs_path: bool,
}

/// Finish an external path without consuming its sheet, column or expression.
pub(super) fn at_file_edit(name: &str, raw_prefix: &str, tail: &str) -> Option<(String, usize)> {
    let mut insert = format_at_file_insert(name, true);
    if tail.is_empty() {
        return Some((insert, 0));
    }
    let q = raw_prefix
        .as_bytes()
        .first()
        .copied()
        .filter(|b| matches!(b, b'\'' | b'"'));
    let (end, suffix) = if let Some(q) = q {
        let joined = format!("{raw_prefix}{tail}");
        match super::modals::scan_quoted_end(joined.as_bytes(), 0) {
            Some(close) if close < raw_prefix.len() => (0, String::new()),
            Some(close) => {
                let end = close - raw_prefix.len();
                let suffix = unquote_at_file_prefix(&format!(
                    "{}{rest}",
                    char::from(q),
                    rest = &tail[..end]
                ));
                (end + 1, suffix)
            }
            None => {
                let suffix = unquote_at_file_prefix(&format!("{}{tail}", char::from(q)));
                (tail.len(), suffix)
            }
        }
    } else {
        let end = tail
            .find(|c: char| {
                c.is_whitespace()
                    || matches!(
                        c,
                        ':' | '#' | ')' | ']' | ',' | '&' | '|' | '<' | '>' | '=' | '!'
                    )
            })
            .unwrap_or(tail.len());
        (end, tail[..end].to_owned())
    };
    if let Some((segment, subpath)) = suffix.split_once('/') {
        let dir = name.strip_suffix('/')?;
        if !dir.ends_with(segment) {
            return None;
        }
        insert = format_at_file_insert(&format!("{dir}/{subpath}"), true);
    } else if !name.trim_end_matches('/').ends_with(&suffix) {
        return None;
    }
    if tail[end..].starts_with([':', '#']) {
        insert.truncate(insert.strip_suffix(":$")?.len());
    }
    Some((insert, end))
}

fn attach_cursor_tail(mut pal: ExArgPalette, head: &str, tail: &str) -> ExArgPalette {
    if tail.is_empty() {
        return pal;
    }
    if pal.is_fs_path
        && let Some(super::modals::AtContext::Path { at_pos, raw_prefix }) =
            super::modals::inspect_at_context(head, head.len())
    {
        pal.candidates.retain_mut(|cand| {
            let Some((insert, skip)) = at_file_edit(&cand.label, &raw_prefix, tail) else {
                return false;
            };
            cand.full_input = format!("{}{insert}{}", &head[..at_pos], &tail[skip..]);
            cand.cursor_pos = at_pos + insert.len();
            cand.full_input != format!("{head}{tail}")
        });
        if pal.candidates.is_empty() {
            pal.syntax_hint = "No matching path at the cursor · edit the filename".into();
        }
        return pal;
    }
    let end = completion_atom_end(head, tail);
    for cand in &mut pal.candidates {
        if end > 0 && cand.full_input.ends_with(' ') && tail[end..].starts_with(char::is_whitespace)
        {
            cand.full_input.pop();
        }
        cand.cursor_pos = cand.full_input.len();
        cand.full_input.push_str(&tail[end..]);
    }
    pal.candidates
        .retain(|c| c.full_input != format!("{head}{tail}"));
    pal
}

/// Find the right boundary of the atom being edited. Quotes and braced columns
/// can contain spaces, whereas a plain atom stops before the next operator.
pub(super) fn completion_atom_end(head: &str, tail: &str) -> usize {
    let mut chars = head.char_indices();
    let mut group = None;
    while let Some((pos, ch)) = chars.next() {
        match group {
            Some(end) if ch == end => group = None,
            Some(_) if ch == '\\' => {
                chars.next();
            }
            None if matches!(ch, '\'' | '"') => group = Some(ch),
            None if ch == '{' && head[..pos].ends_with('$') => group = Some('}'),
            _ => {}
        }
    }
    if let Some(end) = group {
        let mut chars = tail.char_indices();
        while let Some((pos, ch)) = chars.next() {
            if ch == end {
                return pos + ch.len_utf8();
            }
            if ch == '\\' {
                chars.next();
            }
        }
        return tail.len();
    }
    if head.ends_with(|c: char| c.is_whitespace() || matches!(c, ',' | '(' | '[')) {
        return 0;
    }
    let operator = |c| matches!(c, '=' | '!' | '<' | '>' | '&' | '|');
    if head.ends_with(operator) {
        return tail.find(|c| !operator(c)).unwrap_or(tail.len());
    }
    tail.find(|c: char| !c.is_alphanumeric() && !matches!(c, '_' | '-' | '.'))
        .unwrap_or(tail.len())
}

fn col_sample_preview(table: &DataTable, view: &TableView, phys_col: usize) -> String {
    let mut samples = Vec::new();
    for &r in view.row_indices.iter().take(12) {
        let cell = table.cell(r as usize, phys_col);
        let trimmed = cell.trim();
        if !trimmed.is_empty()
            && !table.is_na(trimmed)
            && !samples.iter().any(|s: &String| s == trimmed)
        {
            samples.push(trimmed.to_string());
            if samples.len() >= 2 {
                break;
            }
        }
    }
    if samples.is_empty() {
        String::new()
    } else {
        format!("e.g. {}", samples.join(", "))
    }
}

fn col_position_badge(view: &TableView, phys_col: usize) -> String {
    match view.col_order.iter().position(|&c| c == phys_col) {
        Some(vis_idx) => format!("${}", vis_idx + 1),
        None => format!("hidden #{}", phys_col + 1),
    }
}

fn format_unpack_col_target(name: &str, plus: bool, dollar: bool) -> String {
    let needs_braces = name == "NF"
        || name.starts_with(['+', '-'])
        || name.bytes().all(|b| b.is_ascii_digit())
        || name.contains(['$', '{', '}', ':', '\\'])
        || name.chars().any(char::is_whitespace);
    let p = if plus { "+" } else { "" };
    let suffix = if dollar { "" } else { ":" };
    if needs_braces {
        let escaped = name.replace('\\', "\\\\").replace('}', "\\}");
        format!("{p}${{{escaped}}}{suffix}")
    } else if dollar {
        format!("{p}${name}")
    } else {
        format!("{p}{name}:")
    }
}

fn build_at_ref_candidates(
    app: &App,
    prefix_before_expr: &str,
    expr_str: &str,
) -> Option<ExArgPalette> {
    use crate::tui::modals::{
        AtContext, extract_external_col_query, filter_external_col_items, inspect_at_context,
    };
    let ctx = inspect_at_context(expr_str, expr_str.len())?;
    match ctx {
        AtContext::Path { at_pos, raw_prefix } => {
            let path_prefix = unquote_at_file_prefix(&raw_prefix);
            let before_at = &expr_str[..at_pos];
            let paths = match app.path_matches(&path_prefix) {
                Ok(items) if items.is_empty() => {
                    return Some(paths::hint(
                        "External file",
                        "No matching file · edit the path",
                    ));
                }
                Ok(items) => items,
                Err(e) => return Some(paths::hint("External file", &e)),
            };
            let cands = paths
                .into_iter()
                .map(|p| {
                    let is_dir = p.ends_with('/');
                    let ins = format_at_file_insert(&p, true);
                    ExArgCandidate::new(
                        p,
                        if is_dir { "dir" } else { "file" },
                        if is_dir {
                            "Tab to browse"
                        } else {
                            "adds :$ for column selector"
                        },
                        format!("{prefix_before_expr}{before_at}{ins}"),
                    )
                })
                .collect();
            Some(ExArgPalette {
                title: " External File (@file) ".to_string(),
                syntax_hint:
                    "Pick file (@file:$col or @book.xlsx#sheet:$col) · Tab/↑↓:select · Enter:insert"
                        .to_string(),
                candidates: cands,
                is_fs_path: true,
            })
        }
        AtContext::Sheet {
            sheet_start,
            path,
            raw_prefix,
        } => {
            let before_sheet = &expr_str[..sheet_start];
            let query = unquote_at_file_prefix(&raw_prefix).to_lowercase();
            let cands: Vec<ExArgCandidate> = app
                .cached_excel_sheets(&path)
                .into_iter()
                .enumerate()
                .filter(|(idx, name)| {
                    query.is_empty()
                        || name.to_lowercase().contains(&query)
                        || (idx + 1).to_string().starts_with(&query)
                })
                .map(|(idx, name)| {
                    let is_numeric =
                        !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit());
                    let needs_quotes = is_numeric
                        || name.chars().any(char::is_whitespace)
                        || name.contains([':', '#', '"', '\'', '(', ')', ',']);
                    let ins = if needs_quotes {
                        format!("\"{}\":$", escape_filter_str(&name))
                    } else {
                        format!("{name}:$")
                    };
                    ExArgCandidate::new(
                        name,
                        format!("#{}", idx + 1),
                        "Excel sheet (adds :$)",
                        format!("{prefix_before_expr}{before_sheet}{ins}"),
                    )
                })
                .collect();
            Some(ExArgPalette {
                title: format!(" External Sheets — {path} "),
                syntax_hint: "Pick Excel sheet (#name or #1-based index) · then pick :$col"
                    .to_string(),
                candidates: cands,
                is_fs_path: false,
            })
        }
        AtContext::Col {
            col_start,
            path,
            sheet,
            sheet_quoted,
            raw_prefix,
        } => {
            let before_col = &expr_str[..col_start];
            let cols = app.cached_external_file_cols(&path, sheet.as_deref(), sheet_quoted);
            let query = extract_external_col_query(&raw_prefix);
            let cands = filter_external_col_items(&cols, &query)
                .into_iter()
                .map(|item| {
                    let detail = if item.sample_preview.is_empty() {
                        String::new()
                    } else {
                        format!("e.g. {}", item.sample_preview)
                    };
                    ExArgCandidate::new(
                        item.display_label,
                        item.insert_text.clone(),
                        detail,
                        format!("{prefix_before_expr}{before_col}{}", item.insert_text),
                    )
                })
                .collect();
            let src = match sheet {
                Some(ref s) => format!("{path}#{s}"),
                None => path,
            };
            Some(ExArgPalette {
                title: format!(" External Columns — {src} "),
                syntax_hint:
                    "Pick external column ($1, $NF, $colname, ${Col Name}) · Tab/↑↓:select"
                        .to_string(),
                candidates: cands,
                is_fs_path: false,
            })
        }
    }
}

fn build_filter_arg_palette(
    app: &App,
    prefix: &str,
    expr_str: &str,
) -> ExArgPalette {
    let syntax_hint =
        "Ops: == != > >= < <= ~ /re/ contains in (a,b) in @file:$col/$NF │ Ctrl+f: Filter modal"
            .to_string();

    // 1. Inside `@file` / `@file#sheet` / `@file:$col` (check FIRST so `@file:$` never leaks current cols!)
    if let Some(pal) = build_at_ref_candidates(app, prefix, expr_str) {
        return pal;
    }

    // 2. Inside `has_kv($col, "key", "val")` -> suggest live KV keys / values!
    if let Some(kv_ctx) = crate::tui::modals::detect_filter_has_kv_context(
        expr_str,
        expr_str.len(),
        &app.table,
        &app.view().col_order,
    ) {
        let before_arg = &expr_str[..kv_ctx.replace_start];
        let q = kv_ctx.query.trim_matches(['"', '\'']).to_lowercase();
        let col_name = app
            .table
            .col_name(kv_ctx.phys_col)
            .filter(|s| !s.is_empty())
            .unwrap_or("column");
        let summaries = app.cached_kv_key_summaries(kv_ctx.phys_col);
        let is_value = kv_ctx.selected_key.is_some();
        let candidates: Vec<ExArgCandidate> = if let Some(ref wanted_key) = kv_ctx.selected_key {
            let mut vals: Vec<(String, String)> = Vec::new();
            let mut seen = HashSet::new();
            for s in &summaries {
                if !wanted_key.is_empty() && !s.key.eq_ignore_ascii_case(wanted_key) {
                    continue;
                }
                for sample in &s.samples {
                    if (q.is_empty() || sample.to_lowercase().contains(&q))
                        && seen.insert(sample.clone())
                    {
                        vals.push((sample.clone(), format!("key {}", s.key)));
                    }
                }
            }
            vals.into_iter()
                .take(24)
                .map(|(v, badge)| {
                    let ins = format!("\"{}\")", escape_filter_str(&v));
                    ExArgCandidate::new(
                        v,
                        badge,
                        "KV value match",
                        format!("{prefix}{before_arg}{ins}"),
                    )
                })
                .collect()
        } else {
            summaries
                .iter()
                .filter(|s| q.is_empty() || s.key.to_lowercase().contains(&q))
                .take(24)
                .map(|s| {
                    let ins = format!("\"{}\"", escape_filter_str(&s.key));
                    let detail = if s.samples.is_empty() {
                        String::new()
                    } else {
                        format!("e.g. {}", s.samples.join(", "))
                    };
                    ExArgCandidate::new(
                        s.key.clone(),
                        format!("{}/{}", s.row_count, s.sampled_rows),
                        detail,
                        format!("{prefix}{before_arg}{ins}"),
                    )
                })
                .collect()
        };
        return ExArgPalette {
            title: if is_value {
                format!(" KV Values — {col_name} ")
            } else {
                format!(" KV Keys — {col_name} ")
            },
            syntax_hint: format!(
                "Syntax: has_kv(${col_name}, \"key\", \"value\")"
            ),
            candidates,
            is_fs_path: false,
        };
    }

    // 3. Inside `$col` / `${col` anywhere (including `is_na($ge`, `has_kv($at`, `!$col`)
    if let Some(dollar_pos) =
        crate::tui::modals::find_active_dollar_token(expr_str, expr_str.len())
    {
        let before_dollar = &expr_str[..dollar_pos];
        let raw_q = &expr_str[dollar_pos + 1..];
        let query = raw_q
            .strip_prefix('{')
            .or_else(|| raw_q.strip_prefix('"'))
            .unwrap_or(raw_q);
        let items = crate::tui::modals::complete_columns(query, &app.table, app.view());
        let candidates = items
            .into_iter()
            .map(|item| {
                let detail = if item.sample_preview.is_empty() {
                    String::new()
                } else {
                    format!("e.g. {}", item.sample_preview)
                };
                ExArgCandidate::new(
                    item.display_label,
                    item.insert_text.clone(),
                    detail,
                    format!("{prefix}{before_dollar}{}", item.insert_text),
                )
            })
            .collect();
        return ExArgPalette {
            title: " Filter Columns ($col) ".to_string(),
            syntax_hint,
            candidates,
            is_fs_path: false,
        };
    }

    // 4. Right after `$col == ` / `!= ` / `contains ` / `in (` -> live RHS top values!
    if let Some(rhs) = crate::tui::modals::detect_filter_rhs_value_context(
        expr_str,
        expr_str.len(),
        &app.table,
        &app.view().col_order,
    ) {
        let before_val = &expr_str[..rhs.replace_start];
        let col_name = app.table.col_name(rhs.phys_col).filter(|s| !s.is_empty()).unwrap_or("column");
        let candidates = crate::tui::modals::filter_rhs_items(app, &rhs)
            .into_iter()
            .map(|item| ExArgCandidate::new(
                item.display_label,
                item.sample_preview,
                if rhs.is_in_list {
                    "list item (add ',' or ')')"
                } else {
                    "column value (or type @file:$col)"
                },
                format!("{prefix}{before_val}{}", item.insert_text),
            ))
            .collect();
        return ExArgPalette {
            title: format!(" Values in '{col_name}' "),
            syntax_hint:
                "Pick value from column · or type @file:$col for external list · Ctrl+f: Filter modal"
                    .to_string(),
            candidates,
            is_fs_path: false,
        };
    }

    // 5. Right after a complete predicate (`$col == "x" `, `$a == $b `, `$a in @file:$1 `) -> boolean combinators!
    // Checked BEFORE operator context so RHS column/external-column refs offer `&&`/`||` instead of `==`.
    if let Some((comb_start, comb_q)) = crate::tui::modals::detect_filter_combinator_context(
        expr_str,
        expr_str.len(),
        &app.table,
        &app.view().col_order,
    ) {
        let before_comb = &expr_str[..comb_start];
        let candidates: Vec<ExArgCandidate> =
            crate::tui::modals::complete_filter_combinator_items(comb_q)
            .into_iter()
            .map(|item| {
                ExArgCandidate::new(
                    item.display_label,
                    item.insert_text.trim_end().to_string(),
                    item.sample_preview,
                    format!("{prefix}{before_comb}{}", item.insert_text),
                )
            })
            .collect();
        if !candidates.is_empty() {
            return ExArgPalette {
                title: " Combine Conditions ".to_string(),
                syntax_hint: "Enter: run filter │ or pick && / || to add another condition"
                    .to_string(),
                candidates,
                is_fs_path: false,
            };
        }
    }

    // 6. Right after a valid `$col ` or `$col not ` reference -> show live filter operators!
    if let Some((op_start, op_query)) = crate::tui::modals::detect_valid_filter_operator_context(
        expr_str,
        expr_str.len(),
        &app.table,
        &app.view().col_order,
    ) {
        let before_op = &expr_str[..op_start];
        let candidates = crate::tui::modals::complete_filter_operator_items(op_query)
            .into_iter()
            .map(|item| {
                ExArgCandidate::new(
                    item.display_label,
                    item.insert_text.trim_end().to_string(),
                    item.sample_preview,
                    format!("{prefix}{before_op}{}", item.insert_text),
                )
            })
            .collect();
        return ExArgPalette {
            title: " Filter Operators ".to_string(),
            syntax_hint,
            candidates,
            is_fs_path: false,
        };
    }

    // 7. Empty or right after boolean connector -> show starter functions + current columns!
    let mut candidates = Vec::new();
    let trimmed_end = expr_str.trim_end_matches(' ');
    let at_clause_start = expr_str.trim().is_empty()
        || expr_str.ends_with("&& ")
        || expr_str.ends_with("|| ")
        || expr_str.ends_with("and ")
        || expr_str.ends_with("or ")
        || expr_str.ends_with("not ")
        || trimmed_end.ends_with('(');
    if at_clause_start {
        for item in
            crate::tui::modals::complete_filter_starter_items("", &app.table, app.view())
        {
            let is_col = item.phys_col != usize::MAX;
            let badge = if is_col {
                item.insert_text.clone()
            } else {
                "fn".to_string()
            };
            let detail = if !is_col || item.sample_preview.is_empty() {
                item.sample_preview
            } else {
                format!("e.g. {}", item.sample_preview)
            };
            candidates.push(ExArgCandidate::new(
                item.display_label,
                badge,
                detail,
                format!("{prefix}{expr_str}{}", item.insert_text),
            ));
        }
    } else {
        // Partial word at clause start (e.g. `is_`, `has_`, `not`) -> match starter functions!
        let (tok_prefix, last_tok) = split_last_ws_token(expr_str);
        if !last_tok.is_empty() && !last_tok.starts_with(['"', '\'', '/', '@', '$']) {
            for item in crate::tui::modals::complete_filter_starter_items(
                last_tok,
                &app.table,
                app.view(),
            ) {
                if item.phys_col == usize::MAX {
                    candidates.push(ExArgCandidate::new(
                        item.display_label,
                        "fn",
                        item.sample_preview,
                        format!("{prefix}{tok_prefix}{}", item.insert_text),
                    ));
                }
            }
        }
    }
    ExArgPalette {
        title: " Filter Expression ".to_string(),
        syntax_hint,
        candidates,
        is_fs_path: false,
    }
}

fn unpack_star_palette(valid: bool) -> ExArgPalette {
    let hint = if valid {
        "All keys in visible rows · Enter:unpack"
    } else {
        "Use :* alone without additional key names"
    };
    ExArgPalette {
        title: " Unpack KV Keys ".into(),
        syntax_hint: hint.into(),
        candidates: Vec::new(),
        is_fs_path: false,
    }
}

fn build_unpack_arg_palette(app: &App, prefix: &str, arg_prefix: &str, at_end: bool) -> ExArgPalette {
    let view = app.view();
    if view.transposed {
        return ExArgPalette {
            title: " Unpack Unavailable (Transposed) ".to_string(),
            syntax_hint:
                "Unpack is not supported while transposed — press T or run :transpose first"
                    .to_string(),
            candidates: Vec::new(),
            is_fs_path: false,
        };
    }
    let table = &app.table;
    let cur_col = app.current_phys_col();
    let (prefix_before_tok, last_tok) = split_last_unpack_token(arg_prefix);

    let (plus_str, tok_body) = match last_tok.strip_prefix('+') {
        Some(rest) => ("+", rest),
        None => ("", last_tok),
    };

    // Scan preceding tokens up front so `-k` / `--keep` / `-s <pk>` / `+` / `+$col` are respected.
    let mut explicit_target: Option<usize> = None;
    let mut keep_flag = !plus_str.is_empty();
    let mut explicit_sep: Option<(u8, u8)> = None;
    let mut expecting_sep_value = false;
    let prev_tokens = split_unpack_args(prefix_before_tok);
    for tok in prev_tokens {
        if expecting_sep_value {
            explicit_sep = parse_unpack_sep(strip_tui_sep_quotes(tok)).ok();
            expecting_sep_value = false;
            continue;
        }
        if matches!(tok, "-k" | "--keep" | "+") {
            keep_flag = true;
        } else if matches!(tok, "-s" | "--sep") {
            expecting_sep_value = true;
        } else if let Some(raw_sep) = tok.strip_prefix("--sep=") {
            explicit_sep = parse_unpack_sep(strip_tui_sep_quotes(raw_sep)).ok();
        } else if let Some(raw_sep) = tok.strip_prefix("-s")
            && !raw_sep.is_empty()
        {
            explicit_sep = parse_unpack_sep(strip_tui_sep_quotes(raw_sep)).ok();
        } else {
            let (tok_plus, rest) = match tok.strip_prefix('+') {
                Some(r) => (true, r),
                None => (false, tok),
            };
            if let Some((_, keys)) = split_unpack_col_and_keys(rest)
                && keys.contains('*')
            {
                return unpack_star_palette(keys == "*" && last_tok.is_empty());
            }
            if tok_plus {
                keep_flag = true;
            }
            if rest.starts_with('$')
                && let Ok(resolved) = resolve_dollar_col_token(rest, table, &view.col_order)
            {
                explicit_target = Some(resolved);
            } else if explicit_target.is_none() && !rest.is_empty() {
                let col_tok = split_unpack_col_and_keys(rest)
                    .map(|(c, _)| c)
                    .unwrap_or(rest);
                if (tok_plus || rest.contains(':'))
                    && !col_tok.is_empty()
                    && let Ok(resolved) = resolve_unpack_col_token(col_tok, table, &view.col_order)
                {
                    explicit_target = Some(resolved);
                } else if !tok_plus
                    && !rest.contains(':')
                    && let Some(resolved) =
                        resolve_bare_unpack_target_col(rest, table, view, cur_col, explicit_sep)
                {
                    explicit_target = Some(resolved);
                }
            }
        }
    }

    // Case 0a: Delimiter preset completion after `-s ` / `--sep ` / `--sep=`
    let sep_eq_prefix = tok_body.strip_prefix("--sep=");
    if expecting_sep_value || sep_eq_prefix.is_some() {
        let q = sep_eq_prefix.unwrap_or(last_tok);
        let ins_prefix = if sep_eq_prefix.is_some() {
            "--sep="
        } else {
            ""
        };
        let presets = [
            (",:", "Dbxref / Ontology", "Comma pairs, colon key:value (e.g. GeneID:54884,HGNC:HGNC:25991)"),
            (",=", "Comma KV", "Comma pairs, equals key=value (e.g. a=1,b=2)"),
            (";:", "Semicolon colon", "Semicolon pairs, colon key:value (e.g. k1:v1;k2:v2)"),
            ("|=", "Pipe KV", "Pipe pairs, equals key=value (e.g. k1=v1|k2=v2)"),
            ("|:", "Pipe colon", "Pipe pairs, colon key:value (e.g. k1:v1|k2:v2)"),
            ("&=", "Query KV", "Ampersand pairs, equals key=value (e.g. a=1&b=2)"),
        ];
        let candidates: Vec<ExArgCandidate> = presets
            .into_iter()
            .filter(|(p, _, _)| q.is_empty() || p.starts_with(q))
            .map(|(p, badge, desc)| {
                ExArgCandidate::new(
                    p,
                    badge,
                    desc,
                    format!("{prefix}{prefix_before_tok}{ins_prefix}{p} "),
                )
            })
            .collect();
        return ExArgPalette {
            title: " Unpack Delimiters (-s <pair><kv>) ".to_string(),
            syntax_hint: "Enter 2 chars <pair_sep><kv_sep> (e.g. ,: or &=) · Tab/↑↓:pick preset"
                .to_string(),
            candidates,
            is_fs_path: false,
        };
    }

    // Case 0b: Flag completion (`-`, `-k`, `--keep`, `-s`, `--sep`)
    if plus_str.is_empty() && tok_body.starts_with('-') && !tok_body.contains(':') {
        let q = tok_body.to_lowercase();
        let candidates: Vec<ExArgCandidate> = [
            ("-k", "keep source", "Keep original packed column alongside unpacked keys"),
            ("--keep", "keep source", "Same as -k / +col:keys"),
            ("-s", "custom sep", "Specify <pair_sep><kv_sep> delimiters (e.g. -s ,: or -s &=)"),
            ("--sep", "custom sep", "Same as -s <pair_sep><kv_sep>"),
        ]
        .into_iter()
        .filter(|(f, _, _)| f.starts_with(&q))
        .map(|(f, badge, desc)| {
            ExArgCandidate::new(
                f,
                badge,
                desc,
                format!("{prefix}{prefix_before_tok}{f} "),
            )
        })
        .collect();
        return ExArgPalette {
            title: " Unpack Flags (:unpack) ".to_string(),
            syntax_hint:
                "Syntax: :unpack [-s <pair><kv>] [+|-k] [col][:k1,k2] │ -k/+ keeps source · -s sets delimiters"
                    .to_string(),
            candidates,
            is_fs_path: false,
        };
    }

    // Case 1: Unified `[+]col:key1,key2` (e.g. `:unpack +attributes:`, `:unpack -k attributes:ge`)
    if let Some((col_part, keys_part)) = split_unpack_col_and_keys(tok_body) {
        let target_col = if col_part.is_empty() {
            explicit_target.or(cur_col)
        } else {
            resolve_unpack_col_token(col_part, table, &view.col_order).ok()
        };
        let keep_label = if keep_flag {
            "keep source"
        } else {
            "replace source (add + or -k to keep)"
        };
        let Some(phys_col) = target_col else {
            let col_msg = unknown_col_msg(col_part, table);
            return ExArgPalette {
                title: " Unpack KV Keys ".to_string(),
                syntax_hint: format!("{col_msg} · Syntax: :unpack [-s <pk>] [+|-k] [col][:k1,k2]"),
                candidates: Vec::new(),
                is_fs_path: false,
            };
        };
        if keys_part.contains('*') {
            return unpack_star_palette(keys_part == "*");
        }
        let col_display = table
            .col_name(phys_col)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("${}", phys_col + 1));

        let (before_comma, key_query) = match keys_part.rfind(',') {
            Some(pos) => (&keys_part[..=pos], &keys_part[pos + 1..]),
            None => ("", keys_part),
        };
        let already_used: HashSet<&str> = before_comma
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let summaries = app.cached_kv_key_summaries_with_sep(phys_col, explicit_sep);
        let sep_badge = match explicit_sep {
            Some((p, k)) => format!("sep {} · ", format_sep_pair(p, k)),
            None => app
                .cached_col_kv_dialect(phys_col)
                .and_then(|d| d.badge_label())
                .map(|s| format!("auto {s} · "))
                .unwrap_or_default(),
        };
        let available: Vec<_> = summaries
            .iter()
            .filter(|s| !already_used.contains(s.key.as_str()))
            .collect();
        let available_names: Vec<String> = available.iter().map(|s| s.key.clone()).collect();
        let matched_names = match_col_names(key_query, &available_names);
        let by_key: std::collections::HashMap<&str, &crate::kv::KvKeySummary> =
            available.iter().map(|s| (s.key.as_str(), *s)).collect();

        let active_dialect = explicit_sep
            .map(|(pair_sep, kv_sep)| crate::kv::KvDialect::Delimited { pair_sep, kv_sep })
            .or_else(|| app.cached_col_kv_dialect(phys_col));
        let vcf_dict = table.vcf_header_dict();
        let is_vcf_sample = matches!(
            active_dialect,
            Some(crate::kv::KvDialect::VcfSampleFormat { .. })
        );
        let is_vcf_info = table.bio_format() == crate::table::BioFormat::Vcf
            && table
                .col_name(phys_col)
                .is_some_and(|n| n.eq_ignore_ascii_case("INFO"));
        let mut candidates: Vec<ExArgCandidate> = matched_names
            .into_iter()
            .filter_map(|k| {
                let s = by_key.get(k.as_str())?;
                let vcf_desc = vcf_dict.and_then(|d| {
                    if is_vcf_sample {
                        d.describe_format(&k)
                    } else if is_vcf_info {
                        d.describe_info(&k)
                    } else {
                        None
                    }
                });
                let samples_part = if s.samples.is_empty() {
                    String::new()
                } else {
                    format!("e.g. {}", s.samples.join(", "))
                };
                let detail = match (vcf_desc, samples_part.is_empty()) {
                    (Some(desc), false) => format!("{desc} · {samples_part}"),
                    (Some(desc), true) => desc,
                    (None, _) => samples_part,
                };
                let status_suffix = match active_dialect
                    .and_then(|d| table.find_unpacked_column(phys_col, &k, d))
                {
                    Some(existing_phys) if view.col_order.contains(&existing_phys) => " · shown",
                    Some(_) => " · hidden",
                    None => "",
                };
                Some(ExArgCandidate::new(
                    k.clone(),
                    format!("{}/{}{status_suffix}", s.row_count, s.sampled_rows),
                    detail,
                    format!(
                        "{prefix}{prefix_before_tok}{plus_str}{col_part}:{before_comma}{k}"
                    ),
                ))
            })
            .collect();

        if at_end && keys_part.is_empty() {
            candidates.insert(0, ExArgCandidate::new(
                "*",
                "all keys",
                "Expand all attributes found across visible rows",
                format!("{prefix}{arg_prefix}*"),
            ));
        }
        let trimmed_q = key_query.trim();
        let syntax_hint = if summaries.is_empty() {
            let scope = if view.row_indices.len() > 200 {
                "first 200 visible rows of "
            } else {
                ""
            };
            format!(
                "No key-value pairs found in {scope}'{col_display}' (use -s <pair><kv> for custom delimiters, e.g. -s ,: or -s &=)"
            )
        } else if !trimmed_q.is_empty() && candidates.is_empty() {
            let all_summary_names: Vec<&str> = summaries.iter().map(|s| s.key.as_str()).collect();
            let closest = crate::did_you_mean_many(trimmed_q, &all_summary_names, 3);
            let scope = if view.row_indices.len() > 200 {
                "first 200 visible rows of "
            } else {
                ""
            };
            if closest.is_empty() {
                format!("No matching key '{trimmed_q}' in {scope}'{col_display}'")
            } else {
                format!(
                    "No matching key '{trimmed_q}' in {scope}'{col_display}' — closest: {}",
                    closest.join(", ")
                )
            }
        } else {
            format!(
                "Target: {col_display} ({sep_badge}{keep_label}) · Tab/↑↓:pick key · type ',' to add more keys · Enter:unpack"
            )
        };

        return ExArgPalette {
            title: format!(" Unpack KV Keys — {col_display} ({sep_badge}{keep_label}) "),
            syntax_hint,
            candidates,
            is_fs_path: false,
        };
    }

    // Helper to list columns with KV-containing columns prioritized at the top!
    let build_col_candidates = |query: &str, plus: bool, dollar: bool| -> Vec<ExArgCandidate> {
        let kv_cols = app.cached_kv_cols();
        let all_names = collect_ex_col_names(table, view);
        let matched = match_col_names(query, &all_names);
        let mut kv_first = Vec::new();
        let mut others = Vec::new();
        for name in matched {
            let phys = table.resolve_col_by_name(&name, &view.col_order);
            let kv_count = phys.and_then(|p| kv_cols.get(&p).copied());
            let target_str = format_unpack_col_target(&name, plus, dollar);
            let badge = match (kv_count, phys) {
                (Some(n), _) => format!("KV · {n} keys"),
                (None, Some(p)) => col_position_badge(view, p),
                (None, None) => String::new(),
            };
            let detail = phys
                .map(|p| col_sample_preview(table, view, p))
                .unwrap_or_default();
            let cand = ExArgCandidate::new(
                target_str.clone(),
                badge,
                detail,
                format!("{prefix}{prefix_before_tok}{target_str}"),
            );
            if kv_count.is_some() {
                kv_first.push(cand);
            } else {
                others.push(cand);
            }
        }
        kv_first.extend(others);
        kv_first
    };

    // Case 2: Completing `$col` / `+$col` / `+col`
    if let Some(col_query) = tok_body.strip_prefix('$') {
        let q = col_query.strip_prefix('{').unwrap_or(col_query);
        return ExArgPalette {
            title: " Unpack Target Column ".to_string(),
            syntax_hint:
                "Pick column to unpack (KV columns listed first) · :unpack [+|-k] [col][:k1,k2]"
                    .to_string(),
            candidates: build_col_candidates(q, !plus_str.is_empty(), true),
            is_fs_path: false,
        };
    }
    if !plus_str.is_empty() {
        return ExArgPalette {
            title: " Unpack Keep Source (+col:keys) ".to_string(),
            syntax_hint: "Pick column to unpack while keeping source · Tab adds ':' to pick KV keys"
                .to_string(),
            candidates: build_col_candidates(tok_body, true, false),
            is_fs_path: false,
        };
    }

    // Case 3: Bare argument after `:unpack ` / `:unpack -k ` / `:unpack $col ` / `:unpack +$col `
    let target_col = explicit_target.or(cur_col);
    let summaries = target_col
        .map(|c| app.cached_kv_key_summaries_with_sep(c, explicit_sep))
        .unwrap_or_default();

    let mut candidates = Vec::new();
    if !summaries.is_empty() {
        let (before_comma, key_query) = match last_tok.rfind(',') {
            Some(pos) => (&last_tok[..=pos], &last_tok[pos + 1..]),
            None => ("", last_tok),
        };
        let already_used: HashSet<&str> = before_comma
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let available: Vec<_> = summaries
            .iter()
            .filter(|s| !already_used.contains(s.key.as_str()))
            .collect();
        let available_names: Vec<String> = available.iter().map(|s| s.key.clone()).collect();
        let matched_names = match_col_names(key_query, &available_names);
        let by_key: std::collections::HashMap<&str, &crate::kv::KvKeySummary> =
            available.iter().map(|s| (s.key.as_str(), *s)).collect();

        let active_dialect = explicit_sep
            .map(|(pair_sep, kv_sep)| crate::kv::KvDialect::Delimited { pair_sep, kv_sep })
            .or_else(|| target_col.and_then(|pc| app.cached_col_kv_dialect(pc)));
        let vcf_dict = table.vcf_header_dict();
        let is_vcf_sample = matches!(
            active_dialect,
            Some(crate::kv::KvDialect::VcfSampleFormat { .. })
        );
        let is_vcf_info = table.bio_format() == crate::table::BioFormat::Vcf
            && target_col
                .and_then(|pc| table.col_name(pc))
                .is_some_and(|n| n.eq_ignore_ascii_case("INFO"));
        for k in matched_names {
            if let Some(s) = by_key.get(k.as_str()) {
                let vcf_desc = vcf_dict.and_then(|d| {
                    if is_vcf_sample {
                        d.describe_format(&k)
                    } else if is_vcf_info {
                        d.describe_info(&k)
                    } else {
                        None
                    }
                });
                let samples_part = if s.samples.is_empty() {
                    String::new()
                } else {
                    format!("e.g. {}", s.samples.join(", "))
                };
                let detail = match (vcf_desc, samples_part.is_empty()) {
                    (Some(desc), false) => format!("{desc} · {samples_part}"),
                    (Some(desc), true) => desc,
                    (None, _) => samples_part,
                };
                let status_suffix = target_col
                    .zip(active_dialect)
                    .and_then(|(pc, d)| table.find_unpacked_column(pc, &k, d))
                    .map_or("", |existing_phys| {
                        if view.col_order.contains(&existing_phys) {
                            " · shown"
                        } else {
                            " · hidden"
                        }
                    });
                candidates.push(ExArgCandidate::new(
                    k.clone(),
                    format!("{}/{}{status_suffix}", s.row_count, s.sampled_rows),
                    detail,
                    format!("{prefix}{prefix_before_tok}{before_comma}{k}"),
                ));
            }
        }
        // If user is typing a column name like `:unpack attr`, also offer matching KV columns!
        if explicit_target.is_none() && before_comma.is_empty() && !last_tok.is_empty() {
            let kv_cols = app.cached_kv_cols();
            let all_names = collect_ex_col_names(table, view);
            for name in match_col_names(last_tok, &all_names) {
                if let Some(p) = table.resolve_col_by_name(&name, &view.col_order)
                    && let Some(&nkeys) = kv_cols.get(&p)
                {
                    let target_str = format_unpack_col_target(&name, false, false);
                    candidates.push(ExArgCandidate::new(
                        target_str.clone(),
                        format!("KV · {nkeys} keys"),
                        "column target (or prefix + to keep source)",
                        format!("{prefix}{prefix_before_tok}{target_str}"),
                    ));
                }
            }
        }
        let col_name = target_col
            .and_then(|p| table.col_name(p))
            .filter(|s| !s.is_empty())
            .unwrap_or("current col");
        let keep_tip = if keep_flag {
            "keep source"
        } else {
            "type +col: or -k to keep source"
        };
        let trimmed_q = key_query.trim();
        let syntax_hint = if !trimmed_q.is_empty() && candidates.is_empty() {
            let all_summary_names: Vec<&str> = summaries.iter().map(|s| s.key.as_str()).collect();
            let closest = crate::did_you_mean_many(trimmed_q, &all_summary_names, 3);
            let scope = if view.row_indices.len() > 200 {
                "first 200 visible rows of "
            } else {
                ""
            };
            if closest.is_empty() {
                format!("No matching key '{trimmed_q}' in {scope}'{col_name}'")
            } else {
                format!(
                    "No matching key '{trimmed_q}' in {scope}'{col_name}' — closest: {}",
                    closest.join(", ")
                )
            }
        } else {
            format!("Syntax: :unpack [+|-k] [col][:k1,k2] │ Target: {col_name} ({keep_tip})")
        };
        return ExArgPalette {
            title: format!(" Unpack KV Keys — {col_name} "),
            syntax_hint,
            candidates,
            is_fs_path: false,
        };
    }

    // Cursor column has no KV pairs -> proactively surface KV-containing columns!
    // When `-s <pair><kv>` is set, probe columns under that custom delimiter too so custom-delimited
    // columns (e.g. `a=1/b=2` with `-s /=`) are surfaced instead of showing an empty drawer.
    let all_names = collect_ex_col_names(table, view);
    let matched = match_col_names(last_tok, &all_names);
    if let Some((pair_sep, kv_sep)) = explicit_sep {
        let sep_str = format_sep_pair(pair_sep, kv_sep);
        let mut probed = 0usize;
        for name in &matched {
            if probed >= 64 {
                break;
            }
            if let Some(p) = table.resolve_col_by_name(name, &view.col_order) {
                probed += 1;
                let nkeys = app
                    .cached_kv_key_summaries_with_sep(p, explicit_sep)
                    .len();
                if nkeys > 0 {
                    let keep_target = format_unpack_col_target(name, true, false);
                    candidates.push(ExArgCandidate::new(
                        keep_target.clone(),
                        format!("sep {sep_str} · {nkeys} keys · keep"),
                        col_sample_preview(table, view, p),
                        format!("{prefix}{prefix_before_tok}{keep_target}"),
                    ));
                    let repl_target = format_unpack_col_target(name, false, false);
                    candidates.push(ExArgCandidate::new(
                        repl_target.clone(),
                        format!("sep {sep_str} · {nkeys} keys"),
                        "replaces source col",
                        format!("{prefix}{prefix_before_tok}{repl_target}"),
                    ));
                }
            }
        }
    }
    if candidates.is_empty() {
        let kv_cols = app.cached_kv_cols();
        for name in matched {
            if let Some(p) = table.resolve_col_by_name(&name, &view.col_order)
                && let Some(&nkeys) = kv_cols.get(&p)
            {
                let keep_target = format_unpack_col_target(&name, true, false);
                candidates.push(ExArgCandidate::new(
                    keep_target.clone(),
                    format!("KV · {nkeys} keys · keep"),
                    col_sample_preview(table, view, p),
                    format!("{prefix}{prefix_before_tok}{keep_target}"),
                ));
                let repl_target = format_unpack_col_target(&name, false, false);
                candidates.push(ExArgCandidate::new(
                    repl_target.clone(),
                    format!("KV · {nkeys} keys"),
                    "replaces source col",
                    format!("{prefix}{prefix_before_tok}{repl_target}"),
                ));
            }
        }
    }
    ExArgPalette {
        title: " Unpack KV Column ".to_string(),
        syntax_hint:
            "Syntax: :unpack [-s <pair><kv>] [+|-k] [col][:k1,k2] │ + keeps source col │ e.g. :unpack -s ,: +Dbxref:GeneID"
                .to_string(),
        candidates,
        is_fs_path: false,
    }
}

pub(super) fn preview_grep_pattern(input: &str) -> Option<(&str, bool)> {
    let input = input.trim();
    let exclude = input.starts_with("v/");
    let body = input.strip_prefix(if exclude { "v/" } else { "g/" })?;
    check_vim_grep_suffix(body, exclude).ok()?;
    let parsed = parse_slash_grep_body(body);
    (!parsed.0.is_empty()).then_some(parsed)
}

fn build_grep_arg_palette(
    app: &App,
    leading_ws: &str,
    raw_cmd: &str,
    cursor: usize,
) -> ExArgPalette {
    let trimmed_cmd = raw_cmd.trim_end();
    let is_exclude = trimmed_cmd.starts_with("v/");
    let verb = if is_exclude { "v" } else { "g" };
    let after_slash = &trimmed_cmd[2..];

    // Parse pattern and optional trailing `/` or `/i` identically to `execute_global_grep`.
    let (pat, force_ci) = parse_slash_grep_body(after_slash);
    let has_closing_slash = force_ci
        || (after_slash.ends_with('/')
            && !ends_with_odd_backslashes(&after_slash[..after_slash.len() - 1]));
    let total = app.view().row_indices.len();

    let mut candidates = Vec::new();
    let syntax_hint = if let Err(msg) = check_vim_grep_suffix(after_slash, is_exclude) {
        msg
    } else if pat.is_empty() {
        if is_exclude {
            "Syntax: :v/regex/[i] — exclude rows matching pattern across visible columns (smart-case)"
                .to_string()
        } else {
            "Syntax: :g/regex/[i] — keep rows matching pattern across visible columns (smart-case)"
                .to_string()
        }
    } else {
        let ci_tag = if force_ci { " [case-insensitive]" } else { "" };
        if has_closing_slash && !force_ci {
            candidates.push(ExArgCandidate::new(
                "i",
                "flag",
                "Force case-insensitive match",
                format!("{leading_ws}{trimmed_cmd}i"),
            ));
        } else if !has_closing_slash {
            candidates.push(ExArgCandidate::new(
                "/i",
                "flag",
                "Close pattern with case-insensitive flag",
                format!("{leading_ws}{trimmed_cmd}/i"),
            ));
        }
        if let Some((matched, lit_fallback)) = app.cached_grep_match_count(pat, force_ci) {
            let fallback_tag = if lit_fallback { " (literal fallback)" } else { "" };
            if is_exclude {
            let kept = total.saturating_sub(matched);
            format!(
                "Preview: keeps {kept} / {total} rows (excludes {matched}){ci_tag}{fallback_tag} │ Enter: apply"
            )
            } else {
            format!(
                "Preview: keeps {matched} / {total} rows{ci_tag}{fallback_tag} │ Enter: apply"
            )
            }
        } else {
            format!("Counting matching rows…{ci_tag} │ Enter: apply")
        }
    };

    let field_cursor = cursor.saturating_sub(2);
    if check_vim_grep_suffix(after_slash, is_exclude).is_ok()
        && cursor >= 2
        && field_cursor <= pat.len()
    {
        let mut patterns = Vec::new();
        if let Some(col) = app.current_phys_col() {
            patterns.extend(
                app.cached_col_top_values(col)
                    .into_iter()
                    .take(12)
                    .filter(|(v, _)| {
                        !v.is_empty() && !v.chars().any(crate::is_unsafe_terminal_char)
                    })
                    .map(|(v, n)| {
                        (
                            regex::escape(&v).replace('/', "\\/"),
                            format!("{n} sampled rows"),
                        )
                    }),
            );
        }
        if let Some(last) = &app.last_search
            && !last.query.is_empty()
            && !last.query.chars().any(crate::is_unsafe_terminal_char)
        {
            let pattern = if last.exact_cell || last.options.literal {
                regex::escape(&last.query)
            } else {
                last.query.clone()
            };
            // Preserve existing escape boundaries. A history pattern containing
            // a slash can still be used through the ordinary search prompt.
            if !pattern.contains('/') {
                patterns.push((pattern, "Previous search".into()));
            }
        }
        for (value, detail) in patterns {
            if value.starts_with(&pat[..field_cursor])
                && value.ends_with(&pat[field_cursor..])
                && value != pat
            {
                let ending = if force_ci { "/i" } else { "/" };
                let full = format!("{leading_ws}{verb}/{value}{ending}");
                if !candidates.iter().any(|c| c.full_input == full) {
                    candidates.push(ExArgCandidate::new(&value, "pattern", detail, full));
                }
            }
        }
    }
    if cursor < raw_cmd.len() {
        candidates.retain(|item| item.badge == "pattern");
    }

    ExArgPalette {
        title: if is_exclude {
            " Exclude Matching Rows (:v/pat/) ".to_string()
        } else {
            " Keep Matching Rows (:g/pat/) ".to_string()
        },
        syntax_hint,
        candidates,
        is_fs_path: false,
    }
}

fn vcf_filter_palette(app: &App, prefix: &str, expression: &str) -> ExArgPalette {
    let (start, items) = super::genomic::vcf_completions(app, expression);
    let candidates = items.into_iter().map(|item| {
        ExArgCandidate::new(item.display_label, "", item.sample_preview,
            format!("{prefix}filter {}{}", &expression[..start], item.insert_text))
    }).collect();
    ExArgPalette {
        title: " VCF filter ".into(),
        syntax_hint: "Tab:complete field  Enter:open filter preview".into(),
        candidates,
        is_fs_path: false,
    }
}

/// Keep one path listing shared between redraw, ghost, navigation and acceptance.
/// Entering a new prompt clears the snapshot. Execution always checks the target again.
pub(super) fn live_palette(
    app: &App,
    input: &str,
    cursor: usize,
) -> Option<std::sync::Arc<ExArgPalette>> {
    let cache = paths::owns_input(input);
    if cache
        && let Some((seed, offset, palette)) = &app.ex_live_caches.borrow().path_palette
        && seed == input
        && *offset == cursor
    {
        return Some(palette.clone());
    }
    let palette = std::sync::Arc::new(build_ex_arg_palette(app, input, cursor)?);
    if cache {
        app.ex_live_caches.borrow_mut().path_palette =
            Some((input.into(), cursor, palette.clone()));
    }
    Some(palette)
}

/// Builds a live contextual argument drawer (`ExArgPalette`) whenever `input` is in Ex argument
/// mode (`:unpack ...`, `:cut ...`, `:sort ...`, `:group ...`, `:in ...`, `:filter ...`, `:$...`,
/// `:w ...`, `:sheet ...`, `:set ...`, `:pin ...`, `:g/...`, `:v/...`, line jumps/ranges, or
/// zero-arg commands with trailing space).
///
/// Cursor-aware: `cursor` is the current byte offset inside `input`; completion operates on
/// `&input[..cursor]` and preserves `&input[cursor..]` on acceptance.
pub(crate) fn build_ex_arg_palette(app: &App, input: &str, cursor: usize) -> Option<ExArgPalette> {
    let mut cur = cursor.min(input.len());
    while cur > 0 && !input.is_char_boundary(cur) {
        cur -= 1;
    }
    let head = &input[..cur];
    let tail = &input[cur..];

    let raw_full = input.trim_start();
    let leading_ws_full = &input[..input.len() - raw_full.len()];
    // `:g/pat/` or `:v/pat/` checked FIRST (before range splitting) and inspected on full input so
    // editing mid-regex still shows live match-count preview!
    if raw_full.starts_with("g/") || raw_full.starts_with("v/") {
        return Some(build_grep_arg_palette(
            app,
            leading_ws_full,
            raw_full,
            cur.saturating_sub(leading_ws_full.len()),
        ));
    }

    if let Some((_, "")) = substitution_command(raw_full) {
        return Some(ExArgPalette {
            title: " Replace text ".into(),
            syntax_hint: "Choose a delimiter · pattern, replacement and optional g/c/n/i/I".into(),
            candidates: ["/", "#"]
                .into_iter()
                .map(|d| {
                    ExArgCandidate::new(
                        d,
                        "delimiter",
                        "Start a Vim pattern",
                        format!("{}{d}", input.trim_end()),
                    )
                })
                .collect(),
            is_fs_path: false,
        });
    }

    if let Some((range, body)) = substitution_command(raw_full)
        && !body.is_empty()
    {
        let mut chars = body.chars();
        let previous = chars.next().is_some_and(|delimiter| chars.next() == Some(delimiter));
        let pattern = if previous { "Previous search or replacement pattern" } else { "Vim pattern" };
        let scope = match range {
            None => "current row",
            Some("%") => "visible rows",
            Some("'<,'>") => "visual selection",
            Some(_) => "visible row range",
        };
        let syntax_hint = match app.substitute_preview(raw_full) {
            Ok(Some(preview)) => match app.substitute_summary(&preview) {
                Some(summary) => {
                    let matches = if summary.matches == 1 { "match" } else { "matches" };
                    let rows = if summary.rows == 1 { "row" } else { "rows" };
                    format!("{} {matches} in {} {rows}  ·  {scope}  ·  gc confirm", summary.matches, summary.rows)
                },
                None => format!("Searching {scope}…  ·  {pattern}"),
            },
            Ok(None) => format!("{pattern}  ·  {scope}  ·  gn count  ·  gc confirm"),
            Err(error) => format!("Pattern preview: {}", error.lines().last().unwrap_or(&error)),
        };
        return Some(ExArgPalette {
            title: " Replace text ".to_string(),
            syntax_hint,
            candidates: {
                let start = input.len() - body.len();
                cur.checked_sub(start)
                    .into_iter()
                    .flat_map(|offset| super::substitute::cursor_completions(app, body, offset))
                    .map(|(edited, offset, detail)| {
                        let mut candidate = ExArgCandidate::new(
                            &edited,
                            "insert",
                            detail,
                            format!("{}{edited}", &input[..start]),
                        );
                        candidate.cursor_pos = start + offset;
                        candidate
                    })
                    .collect()
            },
            is_fs_path: false,
        });
    }

    let raw = head.trim_start();
    let leading_ws = &head[..head.len() - raw.len()];

    // Bare `:$` — Enter jumps to last row, OR pick a column to start a `:$col` filter!
    if raw == "$" && tail.is_empty() {
        let (total, _) = app.visible_dims();
        let candidates = crate::tui::modals::complete_columns("", &app.table, app.view())
            .into_iter()
            .map(|item| {
                let detail = if item.sample_preview.is_empty() {
                    String::new()
                } else {
                    format!("e.g. {}", item.sample_preview)
                };
                ExArgCandidate::new(
                    item.display_label,
                    item.insert_text.clone(),
                    detail,
                    format!("{leading_ws}{}", item.insert_text),
                )
            })
            .collect();
        return Some(ExArgPalette {
            title: " Last Row (:$) or Filter Column ($col) ".to_string(),
            syntax_hint: format!(
                "Enter: jump to last row ({total}) │ Tab/↑↓: pick column for :$col filter"
            ),
            candidates,
            is_fs_path: false,
        });
    }

    // Direct `:$...` filter expression shortcut
    if raw.starts_with('$') && raw != "$" && !raw.starts_with("$,") {
        return Some(attach_cursor_tail(
            build_filter_arg_palette(app, leading_ws, raw),
            head,
            tail,
        ));
    }

    // Bare row jump (`:42`), bare current-row address (`:.`), or partial range (`:1,`, `:.,`, `:$,`)
    // checked explicitly before `split_range_syntax` (which requires a trailing command for single addrs).
    if tail.is_empty() && !raw.is_empty() {
        let (total, _) = app.visible_dims();
        let is_pure_num = raw.bytes().all(|b| b.is_ascii_digit());
        if is_pure_num {
            if total == 0 {
                return Some(ExArgPalette {
                    title: format!(" Row Jump / Range (:{raw}) "),
                    syntax_hint: "Table has no visible rows".to_string(),
                    candidates: Vec::new(),
                    is_fs_path: false,
                });
            }
            let line_no = raw.parse::<usize>().unwrap_or(1);
            let target = line_no.clamp(1, total);
            let candidates = vec![
                ExArgCandidate::new(
                    "w ",
                    "export",
                    "Export this row to .tsv/.csv/.xlsx/.md",
                    format!("{leading_ws}{raw}w "),
                ),
                ExArgCandidate::new(
                    "tomd ",
                    "markdown",
                    "Export this row as Markdown table",
                    format!("{leading_ws}{raw}tomd "),
                ),
                ExArgCandidate::new(
                    ",$w ",
                    "to end",
                    format!("Export rows {target}..{total} to file"),
                    format!("{leading_ws}{raw},$w "),
                ),
            ];
            return Some(ExArgPalette {
                title: format!(" Row Jump / Range (:{raw}) "),
                syntax_hint: format!(
                    "Enter: jump to row {target} / {total} │ or append range command: :{raw},Nw file.tsv"
                ),
                candidates,
                is_fs_path: false,
            });
        }
        if raw == "." {
            if total == 0 {
                return Some(ExArgPalette {
                    title: " Current Row Range (:.) ".to_string(),
                    syntax_hint: "Table has no visible rows".to_string(),
                    candidates: Vec::new(),
                    is_fs_path: false,
                });
            }
            let cur_row = app.cursor.0.min(total - 1) + 1;
            let candidates = vec![
                ExArgCandidate::new(
                    "w ",
                    "export",
                    "Export current row to .tsv/.csv/.xlsx/.md",
                    format!("{leading_ws}.w "),
                ),
                ExArgCandidate::new(
                    ",$w ",
                    "to end",
                    format!("Export rows {cur_row}..{total} to file"),
                    format!("{leading_ws}.,$w "),
                ),
                ExArgCandidate::new(
                    "tomd ",
                    "markdown",
                    "Export current row as Markdown table",
                    format!("{leading_ws}.tomd "),
                ),
            ];
            return Some(ExArgPalette {
                title: " Current Row Range (:.) ".to_string(),
                syntax_hint: format!(
                    "Current row ({cur_row} / {total}) │ append ,$w <file> or w <file> to export range"
                ),
                candidates,
                is_fs_path: false,
            });
        }
        if let Some(addr_a) = raw.strip_suffix(',')
            && !addr_a.is_empty()
            && scan_addr(addr_a) == Some(addr_a.len())
        {
            if total == 0 {
                return Some(ExArgPalette {
                    title: format!(" Range End (:{raw}<end>) "),
                    syntax_hint: "Table has no visible rows".to_string(),
                    candidates: Vec::new(),
                    is_fs_path: false,
                });
            }
            let cur_row = app.cursor.0.min(total - 1) + 1;
            let candidates = vec![
                ExArgCandidate::new(
                    "$w ",
                    "to end",
                    format!("Export from {addr_a} through last row ({total})"),
                    format!("{leading_ws}{raw}$w "),
                ),
                ExArgCandidate::new(
                    ".w ",
                    "to cursor",
                    format!("Export from {addr_a} through current row ({cur_row})"),
                    format!("{leading_ws}{raw}.w "),
                ),
                ExArgCandidate::new(
                    "$tomd ",
                    "markdown",
                    format!("Export from {addr_a} through last row as Markdown"),
                    format!("{leading_ws}{raw}$tomd "),
                ),
            ];
            return Some(ExArgPalette {
                title: format!(" Range End (:{raw}<end>) "),
                syntax_hint: format!(
                    "Type end row (1..{total}, '.' or '$') followed by w <file> or tomd <file>"
                ),
                candidates,
                is_fs_path: false,
            });
        }
    }

    let (range_prefix, after_range) = split_range_syntax(raw);
    let range_str = range_prefix.unwrap_or("");
    let ws_before_cmd_len = after_range.len() - after_range.trim_start().len();
    let ws_before_cmd = &after_range[..ws_before_cmd_len];
    let cmd_and_args = &after_range[ws_before_cmd_len..];

    // Range-prefixed `:g/` or `:v/` — execution rejects ranges on `:g/`/`:v/`, so warn clearly!
    if cmd_and_args.starts_with("g/") || cmd_and_args.starts_with("v/") {
        if !range_str.is_empty() {
            let verb = if cmd_and_args.starts_with("v/") {
                ":v/"
            } else {
                ":g/"
            };
            return Some(ExArgPalette {
                title: format!(" Range Not Supported for {verb} "),
                syntax_hint: format!(
                    "Range '{range_str}' only applies to export commands (:w, :tomd) — remove range prefix for {verb}"
                ),
                candidates: Vec::new(),
                is_fs_path: false,
            });
        }
        let lead = format!("{leading_ws}{ws_before_cmd}");
        return Some(attach_cursor_tail(
            build_grep_arg_palette(app, &lead, cmd_and_args, cmd_and_args.len()),
            head,
            tail,
        ));
    }

    // Complete range without command yet (e.g. `:1,10`, `:'<,'>`, `:%`)
    if !range_str.is_empty() && cmd_and_args.is_empty() && tail.is_empty() {
        let (total, _) = app.visible_dims();
        let selection = (range_str == "'<,'>").then(|| app.visual_command_selection()).flatten();
        let syntax_hint = if let Some(sel) = selection {
            let mut parts = Vec::new();
            if sel.include_meta { parts.push("metadata".to_owned()); }
            if sel.include_header { parts.push("header".to_owned()); }
            if let Some((first, last)) = sel.data_rows {
                parts.push(format!("rows {}..{}", first + 1, last + 1));
            }
            format!("{} · w <file> to export", parts.join(" + "))
        } else {
            format!("Range '{range_str}' (rows 1..{total}) │ append w <file> or tomd <file> to export")
        };
        let mut candidates = vec![
            ExArgCandidate::new(
                "w ",
                "export",
                "Export selected range to .tsv/.csv/.xlsx/.md",
                format!("{leading_ws}{range_str}w "),
            ),
            ExArgCandidate::new(
                "tomd ",
                "markdown",
                "Export selected range as Markdown table",
                format!("{leading_ws}{range_str}tomd "),
            ),
        ];
        if selection.is_some_and(|s| s.include_meta && s.data_rows.is_none() && !s.include_header) {
            candidates.truncate(1);
            candidates[0].detail = "Export metadata to .tsv/.csv".to_owned();
        }
        return Some(ExArgPalette {
            title: format!(" Range Action (:{range_str}) "),
            syntax_hint,
            candidates,
            is_fs_path: false,
        });
    }

    let space_idx = cmd_and_args.find(char::is_whitespace)?;
    let cmd_tok = &cmd_and_args[..space_idx];
    let base_cmd = cmd_tok.trim_end_matches('!');
    if cmd_tok.ends_with('!')
        && !matches!(
            base_cmd,
            "w" | "write"
                | "wq"
                | "x"
                | "addcol"
                | "saveas"
                | "sav"
                | "mw"
                | "tomd"
                | "sort"
                | "sheet"
                | "bed"
                | "sam"
                | "vcf"
                | "q"
                | "quit"
                | "qa"
                | "qall"
                | "quitall"
        )
    {
        return Some(paths::hint(
            cmd_tok,
            "This command does not accept ! · remove it",
        ));
    }
    let after_cmd = &cmd_and_args[space_idx..];
    let arg_ws_len = after_cmd.len() - after_cmd.trim_start().len();
    let arg_ws = &after_cmd[..arg_ws_len];
    let arg_prefix = &after_cmd[arg_ws_len..];
    let prefix = format!("{leading_ws}{range_str}{ws_before_cmd}{cmd_tok}{arg_ws}");
    let view = app.view();
    let table = &app.table;

    // Warn when a range prefix is combined with a command that doesn't accept a range.
    if !range_str.is_empty()
        && !matches!(
            base_cmd,
            "w" | "write"
                | "saveas"
                | "sav"
                | "wq"
                | "x"
                | "tomd"
                | "bed"
                | "sam"
                | "vcf"
                | "vi"
                | "vim"
                | "mutate"
        )
    {
        return Some(ExArgPalette {
            title: format!(" Range Not Supported for :{base_cmd} "),
            syntax_hint: format!(
                "Range '{range_str}' is not supported by :{base_cmd} — remove the range"
            ),
            candidates: Vec::new(),
            is_fs_path: false,
        });
    }

    use crate::table::BioFormat;
    if base_cmd == "vcf"
        && (!range_str.is_empty() || cmd_tok.ends_with('!'))
        && arg_prefix.starts_with("filter ")
    {
        return Some(paths::hint("VCF", "filter does not accept a range or !"));
    }
    let required_format = match base_cmd {
        "bed" => Some((BioFormat::Bed, "Open a BED table to use this command")),
        "sam" => Some((BioFormat::Sam, "Open a SAM table to use this command")),
        "vcf" => Some((BioFormat::Vcf, "Open a VCF table to use this command")),
        _ => None,
    };
    if let Some((format, message)) = required_format
        && table.bio_format() != format
    {
        return Some(paths::hint(cmd_tok, message));
    }
    if base_cmd == "sam" && !range_str.is_empty() && arg_prefix.starts_with("flag ") {
        return Some(paths::hint("SAM flag", "flag does not accept a range"));
    }

    let pal = match base_cmd {
        "vcf" if arg_prefix.starts_with("filter ") => {
            vcf_filter_palette(app, &prefix, &arg_prefix["filter ".len()..])
        }
        "bed" | "sam" | "vcf" if !arg_prefix.contains(char::is_whitespace) => {
            let (help, options): (_, &[(&str, &str)]) = if base_cmd == "bed" {
                (super::genomic::BED_HELP, &[
                    ("length", "Append interval length in bp"),
                    ("len", "Alias for length"),
                    ("stats", "Summarize interval lengths and coverage"),
                    ("check", "Validate coordinates"),
                    ("merge", "Merge overlapping or adjacent intervals, joining distinct names with ';'"),
                    ("extend", "Extend intervals on both sides"),
                    ("write", "Export native BED"),
                    ("write!", "Replace an existing BED export where allowed"),
                ])
            } else if base_cmd == "vcf" {
                (super::genomic::VCF_HELP, &[
                    ("filter", "Preview a typed VCF filter"),
                    ("write", "Export the selected records as native VCF"),
                    ("write!", "Replace an existing VCF export where allowed"),
                ])
            } else {
                (super::genomic::SAM_HELP, &[
                    ("flag", "Filter by named alignment flags"),
                    ("stats", "Count alignment records by flag"),
                    ("write", "Export native SAM"),
                    ("write!", "Replace an existing SAM export where allowed"),
                ])
            };
            ExArgPalette {
                title: format!(" :{base_cmd} "),
                syntax_hint: help.into(),
                candidates: options.iter().filter(|&(verb, _)| verb.starts_with(arg_prefix)
                    && (!cmd_tok.ends_with('!') || *verb == "write")
                    && (range_str.is_empty() || !matches!(*verb, "length" | "len" | "filter" | "flag")))
                    .map(|&(verb, desc)| ExArgCandidate::new(verb, "", desc, format!("{prefix}{verb} ")))
                    .collect(),
                is_fs_path: false,
            }
        }
        "unpack" | "kv" => build_unpack_arg_palette(app, &prefix, arg_prefix, tail.is_empty()),
        "filter" | "f" => build_filter_arg_palette(app, &prefix, arg_prefix),
        "cut" | "c" => {
            let trimmed = arg_prefix.trim_start();
            let lead = &arg_prefix[..arg_prefix.len() - trimmed.len()];
            let (f_prefix, has_complement, body) = split_cut_flags_prefix(trimmed);
            let need_space_after_flag =
                !f_prefix.is_empty() && body.is_empty() && !f_prefix.ends_with(char::is_whitespace);
            let flag_sep = if need_space_after_flag { " " } else { "" };

            let (list_prefix, raw_last) = match body.rfind(',') {
                Some(pos) => (&body[..=pos], &body[pos + 1..]),
                None => ("", body),
            };
            let ws_len = raw_last.len() - raw_last.trim_start().len();
            let seg_ws = &raw_last[..ws_len];
            let last_seg = &raw_last[ws_len..];
            let (seg_prefix, query) = if let Some(rest) = last_seg.strip_prefix("-$") {
                ("-$", rest)
            } else if let Some(rest) = last_seg.strip_prefix('-') {
                ("-", rest)
            } else if let Some(rest) = last_seg.strip_prefix('$') {
                ("$", rest)
            } else {
                ("", last_seg)
            };

            let mut candidates = Vec::new();
            let flag_candidates = || -> Vec<ExArgCandidate> {
                let mut fc = Vec::new();
                if list_prefix.is_empty() && (last_seg.is_empty() || last_seg.starts_with('-')) {
                    if !has_complement && ("-v".starts_with(last_seg) || last_seg.is_empty()) {
                        fc.push(ExArgCandidate::new(
                            "-v",
                            "flag",
                            "Invert selection (exclude listed columns)",
                            format!("{prefix}{lead}{f_prefix}{flag_sep}-v "),
                        ));
                    }
                    if !f_prefix.contains("-f")
                        && ("-f".starts_with(last_seg) || last_seg.is_empty())
                    {
                        fc.push(ExArgCandidate::new(
                            "-f",
                            "flag",
                            "Fields list (optional POSIX cut style)",
                            format!("{prefix}{lead}{f_prefix}{flag_sep}-f "),
                        ));
                    }
                    if !has_complement
                        && ("--complement".starts_with(last_seg) || last_seg.is_empty())
                    {
                        fc.push(ExArgCandidate::new(
                            "--complement",
                            "flag",
                            "Same as -v (exclude listed columns)",
                            format!("{prefix}{lead}{f_prefix}{flag_sep}--complement "),
                        ));
                    }
                }
                fc
            };

            // When user explicitly started typing `-`, `--`, `-v`, `-f`, or `--complement`, put matching
            // flags first; otherwise list columns first so `:cut -f ` + Tab completes column #1 immediately.
            let prioritize_flags = list_prefix.is_empty()
                && !last_seg.is_empty()
                && last_seg.starts_with('-')
                && (matches!(last_seg, "-" | "--" | "-v" | "-f")
                    || "--complement".starts_with(last_seg));
            if prioritize_flags {
                candidates.extend(flag_candidates());
            }

            let names = collect_ex_col_names(table, view);
            for chosen in match_col_names(query, &names) {
                let phys = table.resolve_col_by_name(&chosen, &view.col_order);
                candidates.push(ExArgCandidate::new(
                    format!("{seg_prefix}{chosen}"),
                    phys.map(|p| col_position_badge(view, p)).unwrap_or_default(),
                    phys.map(|p| col_sample_preview(table, view, p))
                        .unwrap_or_default(),
                    format!(
                        "{prefix}{lead}{f_prefix}{flag_sep}{list_prefix}{seg_ws}{seg_prefix}{chosen}"
                    ),
                ));
            }
            if !prioritize_flags {
                candidates.extend(flag_candidates());
            }
            ExArgPalette {
                title: " Cut Columns (:cut) ".to_string(),
                syntax_hint:
                    "Syntax: :cut [-v] col1,col2,-col3 │ -col excludes │ -v inverts │ Ctrl+f: Cut modal"
                        .to_string(),
                candidates,
                is_fs_path: false,
            }
        }
        "sort" => {
            let (tok_prefix, last_tok) = split_last_ws_token(arg_prefix);
            let (k_prefix, body) = match last_tok.strip_prefix("-k") {
                Some(rest) if !rest.is_empty() && !rest.as_bytes()[0].is_ascii_digit() => {
                    ("-k", rest)
                }
                _ => ("", last_tok),
            };
            let (list_prefix, last_seg) = match body.rfind(',') {
                Some(pos) => (&body[..=pos], &body[pos + 1..]),
                None => ("", body),
            };
            // Use `find(':')` so `col:n:` never suggests duplicate `:n:n`!
            let candidates = if let Some(colon_pos) = last_seg.find(':') {
                let col_part = &last_seg[..colon_pos];
                let mod_part = &last_seg[colon_pos + 1..];
                let mod_clean = mod_part.replace(':', "").to_lowercase();
                [
                    ("n", "numeric", "sort numerically (10 > 2)"),
                    ("r", "reverse", "descending order"),
                    ("nr", "num desc", "numeric descending"),
                    ("rn", "num desc", "numeric descending"),
                ]
                .into_iter()
                .filter(|(m, _, _)| mod_clean.is_empty() || m.starts_with(&mod_clean))
                .map(|(m, badge, desc)| {
                    ExArgCandidate::new(
                        format!("{col_part}:{m}"),
                        badge,
                        desc,
                        format!("{prefix}{tok_prefix}{k_prefix}{list_prefix}{col_part}:{m}"),
                    )
                })
                .collect()
            } else {
                let (seg_prefix, query) = match last_seg.strip_prefix('$') {
                    Some(rest) => ("$", rest),
                    None => ("", last_seg),
                };
                let names = collect_ex_col_names(table, view);
                match_col_names(query, &names)
                    .into_iter()
                    .map(|chosen| {
                        let phys = table.resolve_col_by_name(&chosen, &view.col_order);
                        ExArgCandidate::new(
                            format!("{seg_prefix}{chosen}"),
                            phys.map(|p| col_position_badge(view, p)).unwrap_or_default(),
                            phys.map(|p| col_sample_preview(table, view, p))
                                .unwrap_or_default(),
                            format!(
                                "{prefix}{tok_prefix}{k_prefix}{list_prefix}{seg_prefix}{chosen}"
                            ),
                        )
                    })
                    .collect()
            };
            ExArgPalette {
                title: " Sort Rows (:sort) ".to_string(),
                syntax_hint:
                    "Syntax: :sort col[:n][:r],col2 │ :n numeric  :r reverse  :nr num-desc │ :sort! reverses"
                        .to_string(),
                candidates,
                is_fs_path: false,
            }
        }
        "stat" => {
            let trimmed = arg_prefix.trim_start();
            let lead = &arg_prefix[..arg_prefix.len() - trimmed.len()];
            let (seg_prefix, query) = match trimmed.strip_prefix('$') {
                Some(rest) => ("$", rest),
                None => ("", trimmed),
            };
            let names = collect_ex_col_names(table, view);
            let candidates = match_col_names(query, &names)
                .into_iter()
                .map(|chosen| {
                    let phys = table.resolve_col_by_name(&chosen, &view.col_order);
                    ExArgCandidate::new(
                        format!("{seg_prefix}{chosen}"),
                        phys.map(|p| col_position_badge(view, p)).unwrap_or_default(),
                        phys.map(|p| col_sample_preview(table, view, p))
                            .unwrap_or_default(),
                        format!("{prefix}{lead}{seg_prefix}{chosen}"),
                    )
                })
                .collect();
            ExArgPalette {
                title: " Column Summary (:stat) ".to_string(),
                syntax_hint: "Syntax: :stat [col] │ Blank uses cursor column · Tab/↑↓:pick column"
                    .to_string(),
                candidates,
                is_fs_path: false,
            }
        }
        "addcol" | "mutate" => {
            let mut candidates = Vec::new();
            let query = arg_prefix.trim_start();
            let assignment = query.contains('=') || !range_str.is_empty();
            let last_reference = query.rfind('$').filter(|&index| {
                query[index + 1..].chars().all(|c| c == '_' || c.is_alphanumeric())
            });
            if let Some(index) = last_reference.or_else(||
                (base_cmd == "mutate" && !assignment).then_some(0)
            ) {
                let partial = query[index..].trim_start_matches('$');
                for &column in &view.col_order {
                    let Some(reference) = format_col_expr_ref(column, table, &view.col_order) else { continue };
                    let name = table.col_name(column).unwrap_or(&reference).trim_start_matches('$');
                    if !name.starts_with(partial) { continue; }
                    let suffix = if assignment { "" } else { " = " };
                    candidates.push(ExArgCandidate::new(
                        &reference, "column", col_sample_preview(table, view, column),
                        format!("{prefix}{}{reference}{suffix}", &query[..index]),
                    ));
                }
            }
            let hint = match (base_cmd, range_str.is_empty()) {
                ("addcol", _) if cmd_tok.ends_with('!') && view.marked_parent.is_none() =>
                    "Use :addcol without ! outside marked rows",
                ("addcol", _) if cmd_tok.ends_with('!') =>
                    "Include filtered parent rows · name must be new",
                ("addcol", _) => ":addcol name = expression · e.g. grade = upper($group)",
                (_, false) => "Preview selected fields · e.g. upper(trim(value())) · Enter:preview",
                _ => ":mutate column = expression · value() reads the original cell · Enter:preview",
            };
            ExArgPalette {
                title: format!(" :{base_cmd} "),
                syntax_hint: hint.into(),
                candidates,
                is_fs_path: false,
            }
        }
        "group" | "grp" | "dedup" | "crosstab" => {
            let (tok_prefix, last_tok) = split_last_ws_token(arg_prefix);
            // Split on `,` FIRST, THEN check `:` on the trailing segment!
            // Also works for 1-arg `:group maf:` (groups on current column, aggregates `maf`)!
            let (list_prefix, last_seg) = match last_tok.rfind(',') {
                Some(pos) => (&last_tok[..=pos], &last_tok[pos + 1..]),
                None => ("", last_tok),
            };
            let candidates = if let Some(colon_pos) = last_seg.rfind(':') && base_cmd != "dedup" {
                let col_part = &last_seg[..colon_pos];
                let fn_q = last_seg[colon_pos + 1..].to_lowercase();
                [
                    ("mean", "average of numeric values"),
                    ("median", "median (50th percentile)"),
                    ("min", "minimum value"),
                    ("max", "maximum value"),
                    ("sum", "sum of numeric values"),
                ]
                .into_iter()
                .filter(|(f, _)| fn_q.is_empty() || f.starts_with(&fn_q))
                .map(|(f, desc)| {
                    ExArgCandidate::new(
                        format!("{col_part}:{f}"),
                        "agg",
                        desc,
                        format!("{prefix}{tok_prefix}{list_prefix}{col_part}:{f}"),
                    )
                })
                .collect()
            } else {
                let (seg_prefix, query) = match last_seg.strip_prefix('$') {
                    Some(rest) => ("$", rest),
                    None => ("", last_seg),
                };
                let names = collect_ex_col_names(table, view);
                match_col_names(query, &names)
                    .into_iter()
                    .map(|chosen| {
                        let phys = table.resolve_col_by_name(&chosen, &view.col_order);
                        ExArgCandidate::new(
                            format!("{seg_prefix}{chosen}"),
                            phys.map(|p| col_position_badge(view, p)).unwrap_or_default(),
                            phys.map(|p| col_sample_preview(table, view, p))
                                .unwrap_or_default(),
                            format!("{prefix}{tok_prefix}{list_prefix}{seg_prefix}{chosen}"),
                        )
                    })
                    .collect()
            };
            let (title, hint) = match base_cmd {
                "dedup" => (" Deduplicate ", ":dedup key[,key] · keep first visible row"),
                "crosstab" => (" Crosstab ", ":crosstab group status [score:mean] · Enter:open"),
                _ => (" Group & Aggregate (:group) ", "Syntax: :group key[,key] [column:mean|median|min|max|sum,...]"),
            };
            ExArgPalette {
                title: title.into(),
                syntax_hint: hint.into(),
                candidates,
                is_fs_path: false,
            }
        }
        "in" | "notin" => {
            if arg_prefix.trim_start().starts_with('@')
                && let Some(pal) = build_at_ref_candidates(app, &prefix, arg_prefix)
            {
                return Some(attach_cursor_tail(pal, head, tail));
            }
            let cur_col = app.current_phys_col();
            let col_name = cur_col
                .and_then(|p| table.col_name(p))
                .filter(|s| !s.is_empty())
                .unwrap_or("current col");
            // Support both comma-separated and space-separated value lists (quote-aware and
            // UTF-8 safe for multi-byte Unicode whitespace like `\u{3000}` / NBSP!).
            let sep_end = {
                let mut in_q: Option<char> = None;
                let mut esc = false;
                let mut last_sep_end = None;
                for (i, ch) in arg_prefix.char_indices() {
                    if esc {
                        esc = false;
                        continue;
                    }
                    if ch == '\\' && in_q.is_some() {
                        esc = true;
                        continue;
                    }
                    if let Some(q) = in_q {
                        if ch == q {
                            in_q = None;
                        }
                    } else if ch == '"' || ch == '\'' {
                        in_q = Some(ch);
                    } else if ch == ',' || ch.is_whitespace() {
                        last_sep_end = Some(i + ch.len_utf8());
                    }
                }
                last_sep_end
            };
            let (before_val, val_q) = match sep_end {
                Some(end) => (&arg_prefix[..end], arg_prefix[end..].trim_start()),
                None => ("", arg_prefix),
            };
            let already: HashSet<String> = parse_ex_in_values(before_val)
                .unwrap_or_default()
                .into_iter()
                .collect();
            let q_lower = val_q.trim_matches(['"', '\'']).to_lowercase();
            let candidates: Vec<ExArgCandidate> = cur_col
                .map(|p| app.cached_col_top_values(p))
                .unwrap_or_default()
                .into_iter()
                .filter(|(v, _)| {
                    !already.contains(v.as_str())
                        && (q_lower.is_empty() || v.to_lowercase().contains(&q_lower))
                })
                .map(|(v, cnt)| {
                    let formatted = if v.starts_with('(')
                        || v.chars().any(|c| c.is_whitespace() || c == ',' || c == '"')
                    {
                        format!("\"{}\"", escape_filter_str(&v))
                    } else {
                        v.clone()
                    };
                    ExArgCandidate::new(
                        v,
                        format!("{cnt} rows"),
                        "exact match value (or type @file:$col)",
                        format!("{prefix}{before_val}{formatted}"),
                    )
                })
                .collect();
            let verb = if base_cmd == "notin" { "Exclude" } else { "Keep" };
            ExArgPalette {
                title: format!(" {verb} Values in '{col_name}' (:{base_cmd}) "),
                syntax_hint: format!(
                    "Syntax: :{base_cmd} val1,val2  OR  :{base_cmd} @file:$col (type @ for external files)"
                ),
                candidates,
                is_fs_path: false,
            }
        }
        "Explore" | "Ex" | "explore" | "ex" | "edit" | "e" => {
            return Some(paths::open(app, &prefix, arg_prefix, tail));
        }
        "w" | "write" | "saveas" | "sav" | "mw" | "wq" | "x" | "tomd" => {
            return Some(paths::write(app, &prefix, cmd_tok, arg_prefix, tail));
        }
        "diffsplit" | "vertical" | "vert" | "horizontal" | "hor" => {
            return Some(paths::diff(app, &prefix, base_cmd, arg_prefix, tail));
        }
        "bed" | "sam" | "vcf" => {
            return Some(paths::native(app, &prefix, cmd_tok, arg_prefix, tail));
        }
        "sheet" => {
            let (syntax_hint, candidates) = if let Some(ref meta) = app.excel_meta {
                let q = arg_prefix
                    .trim()
                    .trim_matches(['"', '\''])
                    .to_lowercase();
                let cands = meta
                    .sheets
                    .iter()
                    .enumerate()
                    .filter(|(idx, name)| {
                        q.is_empty()
                            || name.to_lowercase().contains(&q)
                            || (idx + 1).to_string().starts_with(&q)
                    })
                    .filter(|(_, name)| !name.chars().any(crate::is_unsafe_terminal_char))
                    .flat_map(|(idx, name)| {
                        let is_pos_int = !name.is_empty()
                            && (name == "0" || !name.starts_with('0'))
                            && name.bytes().all(|b| b.is_ascii_digit());
                        let formatted = if name.chars().any(char::is_whitespace) || is_pos_int
                            || name.starts_with(['"', '\'']) {
                            format!("\"{name}\"")
                        } else {
                            name.clone()
                        };
                        let active = idx == meta.active_index;
                        let named = ExArgCandidate::new(
                            name.clone(),
                            if active {
                                format!("#{} · active", idx + 1)
                            } else {
                                format!("#{}", idx + 1)
                            },
                            if active {
                                "current sheet"
                            } else {
                                "Enter to switch"
                            },
                            format!("{prefix}{formatted}"),
                        );
                        let index = (idx + 1).to_string();
                        let by_number = (!q.is_empty() && index.starts_with(&q)
                            && (name != &index || is_pos_int)).then(|| {
                            ExArgCandidate::new(
                                index.clone(), "index", format!("Sheet {name}"),
                                format!("{prefix}{index}"),
                            )
                        });
                        std::iter::once(named).chain(by_number)
                    })
                    .collect();
                (
                    if app.history.has_unsaved_changes_for_quit() && !cmd_tok.ends_with('!') {
                        "Unsaved changes · save first or use :sheet! <name | index>".into()
                    } else if cmd_tok.ends_with('!') {
                        "Choose a name or 1-based index · discards unsaved changes".into()
                    } else {
                        "Switch worksheet · enter its name or 1-based index, or open the picker".into()
                    },
                    cands,
                )
            } else {
                (
                    "Current file is not an Excel workbook (.xlsx/.xls/.ods)".to_string(),
                    Vec::new(),
                )
            };
            ExArgPalette {
                title: " Excel Worksheet (:sheet) ".to_string(),
                syntax_hint,
                candidates,
                is_fs_path: false,
            }
        }
        "set" => {
            let (tok_prefix, last) = split_last_ws_token(arg_prefix);
            let q = last.to_lowercase();
            let has_prior_tokens = !tok_prefix.trim().is_empty();
            // Exclusivity: once any ft/filetype token appears earlier, do not suggest more options.
            if tok_prefix.split_whitespace().any(is_filetype_set_token) {
                return Some(attach_cursor_tail(
                    ExArgPalette {
                        title: " Filetype (:set ft=) ".to_string(),
                        syntax_hint:
                            "Filetype must be the sole option in :set (cannot mix with wrap/number/etc.)"
                                .to_string(),
                        candidates: Vec::new(),
                        is_fs_path: false,
                    },
                    head,
                    tail,
                ));
            }
            // Live filetype candidates when typing `:set ft=` or `:set filetype=` as the sole token.
            if !has_prior_tokens
                && let Some((ft_prefix, val_q)) = q
                    .strip_prefix("filetype=")
                    .map(|r| ("filetype=", r))
                    .or_else(|| q.strip_prefix("ft=").map(|r| ("ft=", r)))
            {
                let cur_name = crate::filetype::effective_filetype_name(
                    app.table.bio_format(),
                    app.table.delimiter(),
                    app.excel_meta.is_some(),
                    app.member.is_some(),
                    app.table.is_synthetic_records(),
                );
                let eligibility = app.check_filetype_switch_eligible();
                let sam_plausible = app.is_sam_plausible();
                let mut choices: Vec<(&str, &str)> = if sam_plausible {
                    vec![
                        ("sam", "Parse raw input as SAM alignments (QNAME..tags)"),
                        ("tsv", "Parse raw input as tab-separated text"),
                        ("csv", "Parse raw input as comma-separated text"),
                        ("auto", "Re-run automatic detection using opening options"),
                    ]
                } else {
                    vec![
                        ("auto", "Re-run automatic detection using opening options"),
                        ("sam", "Parse raw input as SAM alignments (QNAME..tags)"),
                        ("tsv", "Parse raw input as tab-separated text"),
                        ("csv", "Parse raw input as comma-separated text"),
                    ]
                };
                choices.retain(|(name, _)| val_q.is_empty() || name.starts_with(val_q));
                let candidates = choices
                    .into_iter()
                    .map(|(name, desc)| {
                        let badge = if (name == "auto" && app.current_input_format == crate::filetype::InputFormat::Auto)
                            || name == cur_name
                        {
                            "active"
                        } else if name == "sam" && sam_plausible {
                            "recommended"
                        } else {
                            "format"
                        };
                        ExArgCandidate::new(
                            format!("{ft_prefix}{name}"),
                            badge,
                            desc,
                            format!("{prefix}{tok_prefix}{ft_prefix}{name}"),
                        )
                    })
                    .collect();
                let syntax_hint = if let Err(reason) = eligibility {
                    reason
                } else if app.has_view_adjustments_for_switch() {
                    "Reparse all input · filters, sort, columns, pins and marks will reset · u restores them"
                        .to_string()
                } else {
                    format!(
                        "Current: {cur_name} ({}) │ Tab fills candidate, Enter applies · u undoes",
                        app.current_filetype_source.query_label()
                    )
                };
                return Some(attach_cursor_tail(
                    ExArgPalette {
                        title: " Filetype (:set ft=) ".to_string(),
                        syntax_hint,
                        candidates,
                        is_fs_path: false,
                    },
                    head,
                    tail,
                ));
            }
            // Live numeric presets when typing `:set colwidth=` or `:set cw=`
            if let Some((cw_prefix, num_q)) = q
                .strip_prefix("colwidth=")
                .map(|r| ("colwidth=", r))
                .or_else(|| q.strip_prefix("cw=").map(|r| ("cw=", r)))
            {
                let presets = [12usize, 20, 30, 40, 60, 80, 120];
                let candidates = presets
                    .into_iter()
                    .filter(|n| num_q.is_empty() || n.to_string().starts_with(num_q))
                    .map(|n| {
                        ExArgCandidate::new(
                            format!("{cw_prefix}{n}"),
                            if n == app.max_col_width {
                                "active"
                            } else {
                                "cols"
                            },
                            format!("Set max column width to {n} chars"),
                            format!("{prefix}{tok_prefix}{cw_prefix}{n}"),
                        )
                    })
                    .collect();
                return Some(attach_cursor_tail(
                    ExArgPalette {
                        title: " Column Width (:set colwidth=N) ".to_string(),
                        syntax_hint: format!(
                            "Valid range: 6..120 (current: {}) │ Pick preset or type any number",
                            app.max_col_width
                        ),
                        candidates,
                        is_fs_path: false,
                    },
                    head, tail,
                ));
            }
            let on_off = |b: bool| if b { "ON" } else { "OFF" };
            let cur_ft = crate::filetype::effective_filetype_name(
                app.table.bio_format(),
                app.table.delimiter(),
                app.excel_meta.is_some(),
                app.member.is_some(),
                app.table.is_synthetic_records(),
            );
            let mut opts: Vec<(&str, String, &str)> = vec![
                ("wrap!", on_off(view.wrap).to_string(), "Toggle multi-line cell wrapping"),
                ("wrap", on_off(view.wrap).to_string(), "Enable multi-line cell wrapping"),
                ("nowrap", on_off(!view.wrap).to_string(), "Disable multi-line cell wrapping"),
                ("nu!", on_off(app.show_line_numbers).to_string(), "Toggle row line numbers"),
                ("number", on_off(app.show_line_numbers).to_string(), "Show row line numbers"),
                ("nonumber", on_off(!app.show_line_numbers).to_string(), "Hide row line numbers"),
                ("bar!", on_off(app.show_bars).to_string(), "Toggle inline numeric sparkline bars"),
                ("bar", on_off(app.show_bars).to_string(), "Enable inline numeric bars"),
                ("nobar", on_off(!app.show_bars).to_string(), "Disable inline numeric bars"),
                ("semantic!", on_off(app.semantic_colors).to_string(), "Toggle bio/semantic cell coloring"),
                ("semantic", on_off(app.semantic_colors).to_string(), "Enable semantic cell coloring"),
                ("nosemantic", on_off(!app.semantic_colors).to_string(), "Disable semantic cell coloring"),
                ("light", if app.light_theme { "active" } else { "" }.to_string(), "Switch to light color theme"),
                ("dark", if !app.light_theme { "active" } else { "" }.to_string(), "Switch to dark color theme"),
                ("theme=dark", if !app.light_theme { "active" } else { "" }.to_string(), "Switch to dark color theme"),
                ("theme=light", if app.light_theme { "active" } else { "" }.to_string(), "Switch to light color theme"),
                ("align", on_off(app.align_numeric).to_string(), "Right-align numeric columns"),
                ("noalign", on_off(!app.align_numeric).to_string(), "Left-align all columns"),
                ("theme=mono", if app.mono_theme { "active" } else { "" }.to_string(), "Disable foreground and background colors"),
                ("theme=auto", String::new(), "Auto-detect terminal theme"),
                ("colwidth=", format!("now {}", app.max_col_width), "Set max column width (6..120)"),
            ];
            if !has_prior_tokens {
                opts.push(("ft?", cur_ft.to_string(), "Inspect current filetype and detection source"));
                opts.push(("ft=", cur_ft.to_string(), "Re-parse input as auto, sam, tsv, or csv"));
                opts.push(("filetype?", cur_ft.to_string(), "Inspect current filetype and detection source"));
                opts.push(("filetype=", cur_ft.to_string(), "Re-parse input as auto, sam, tsv, or csv"));
            }
            let mut scored: Vec<(u8, usize, ExArgCandidate)> = opts
                .into_iter()
                .enumerate()
                .filter_map(|(idx, (opt, badge, desc))| {
                    let tier = if q.is_empty() || opt.starts_with(&q) {
                        0u8
                    } else if opt.contains(&q) {
                        1u8
                    } else if desc.to_lowercase().contains(&q) {
                        2u8
                    } else {
                        return None;
                    };
                    Some((
                        tier,
                        idx,
                        ExArgCandidate::new(
                            opt,
                            badge,
                            desc,
                            format!("{prefix}{tok_prefix}{opt}"),
                        ),
                    ))
                })
                .collect();
            scored.sort_by_key(|(tier, idx, _)| (*tier, *idx));
            let candidates = scored.into_iter().map(|(_, _, c)| c).collect();
            ExArgPalette {
                title: " Settings (:set) ".to_string(),
                syntax_hint:
                    "Syntax: :set <option>  │  Append ! to toggle (wrap!, bar!, nu!)  │  colwidth=N"
                        .to_string(),
                candidates,
                is_fs_path: false,
            }
        }
        "pin" | "unpin" => {
            let unpin = base_cmd == "unpin";
            let headers = table.headers().is_some();
            let active = view.visible_pins(headers);
            let max_pin = if unpin { active } else { app.visible_dims().1 };
            let q = arg_prefix.trim();
            let mut candidates = Vec::new();
            for n in pin_candidates(q, usize::from(unpin), max_pin, active, pin_boundary(app)) {
                let s = n.to_string();
                let detail = if unpin {
                    format!("Unpin {n} from the right · {} remain pinned", max_pin - n)
                } else if n == 0 {
                    "Unpin all manual columns".to_string()
                } else if view.transposed && headers {
                    format!("Field names + {} records", n - 1)
                } else if view.transposed {
                    format!("First {n} records")
                } else {
                    let col_lbl = view
                        .col_order
                        .get(n - 1)
                        .and_then(|&p| table.col_name(p))
                        .filter(|c| !c.is_empty())
                        .map(|c| format!("through '{c}'"))
                        .unwrap_or_else(|| format!("first {n} cols"));
                    format!("Pin first {n} col(s) ({col_lbl})")
                };
                candidates.push(ExArgCandidate::new(
                    s.clone(),
                    if !unpin && n == active { "active" } else { "" },
                    detail,
                    format!("{prefix}{s}"),
                ));
            }
            ExArgPalette {
                title: if unpin { " Unpin Columns (:unpin) " } else { " Pin Columns (:pin) " }.into(),
                syntax_hint: if view.transposed && headers {
                    format!(":{base_cmd} [N] · Field names stay visible and count as column 1 · {active} pinned")
                } else if unpin {
                    format!(":unpin [N] · Release N from the right or all if omitted · {max_pin} pinned")
                } else {
                    format!(":pin [N] · First N visible columns or through cursor · {active} pinned")
                },
                candidates,
                is_fs_path: false,
            }
        }
        // Zero-arg commands with trailing space: still show live contextual hint instead of empty box!
        "help" | "h" => ExArgPalette {
            title: " Help (:help) ".to_string(),
            syntax_hint: "Press Enter to open the interactive Keybindings & Commands Reference"
                .to_string(),
            candidates: Vec::new(),
            is_fs_path: false,
        },
        "clear" | "nf" | "nofilter" | "unfilter" => ExArgPalette {
            title: " Clear Filters (:clear) ".to_string(),
            syntax_hint: format!(
                "Clear {} editable filter(s) · {} fixed step(s) remain",
                view.filter_rules.len(),
                view.cli_prefix_ops.iter().filter(|op| !matches!(op, crate::ops::PipelineOp::Transpose)).count()
            ),
            candidates: Vec::new(),
            is_fs_path: false,
        },
        "marked" | "refresh" => ExArgPalette {
            title: " View ".into(),
            syntax_hint: if view.marked_parent.is_some() {
                "Refresh the snapshot and drop unmarked rows · q returns".into()
            } else if cmd_tok == "marked" {
                let marks = app.bookmark_counts();
                if view.transposed {
                    "Return to the original orientation with :transpose first".into()
                } else if marks.available == 0 {
                    format!("No marked rows available{} · Space to mark", marks.exclusions())
                } else {
                    format!("Review {} marked rows · {} visible{} · q returns", marks.available, marks.visible, marks.exclusions())
                }
            } else {
                "Press Enter to recompute the view from the in-memory table".into()
            },
            candidates: Vec::new(),
            is_fs_path: false,
        },
        "cmp" | "compare" => {
            let marks = app.bookmark_counts();
            let vis_bm = marks.visible;
            ExArgPalette {
                title: " Compare Rows (:cmp) ".to_string(),
                syntax_hint: if view.transposed {
                    "Row compare unavailable in transposed view".to_string()
                } else if let Err(message) = App::check_compare_limit(vis_bm) {
                    format!("{message}{}", marks.exclusions())
                } else if vis_bm >= 2 {
                    format!("Press Enter to compare {vis_bm} visible marked rows{}", marks.exclusions())
                } else {
                    format!("{vis_bm} visible marked rows{} · mark 2–6 with Space or use V", marks.exclusions())
                },
                candidates: Vec::new(),
                is_fs_path: false,
            }
        }
        "transpose" | "T" => ExArgPalette {
            title: " Transpose Table (:transpose) ".to_string(),
            syntax_hint: format!(
                "Press Enter to toggle transposed view (currently: {})",
                if view.transposed { "ON" } else { "OFF" }
            ),
            candidates: Vec::new(),
            is_fs_path: false,
        },
        "cli" => ExArgPalette {
            title: " Export CLI Pipeline (:cli) ".to_string(),
            syntax_hint:
                "Press Enter to copy the reproducible headless `vitab` CLI command to clipboard"
                    .to_string(),
            candidates: Vec::new(),
            is_fs_path: false,
        },
        "clean" | "signal" => ExArgPalette {
            title: " Clean Empty/NA Columns (:clean) ".to_string(),
            syntax_hint:
                "Press Enter to hide all-empty / NA columns (constant columns kept; press u to undo)"
                    .to_string(),
            candidates: Vec::new(),
            is_fs_path: false,
        },
        "header" | "meta" => {
            let n = app.table.meta_lines().len();
            let hint = if n > 0 {
                let lw = if n == 1 { "line" } else { "lines" };
                format!("Press Enter to inspect {n} metadata {lw} (Key/Value & raw)")
            } else {
                "No file metadata".to_string()
            };
            ExArgPalette {
                title: " File metadata (:meta) ".to_string(),
                syntax_hint: hint,
                candidates: Vec::new(),
                is_fs_path: false,
            }
        }
        "vi" | "vim" => paths::vim(&prefix, arg_prefix, !range_str.is_empty()),
        "diffself" => paths::hint(cmd_tok, "Enter: review changes since save · opened: compare original"),
        "diffonly" | "diffcolumns" | "diffdetail" | "diffmeta" => paths::hint(cmd_tok,
            if app.comparison_member { "Enter: inspect differences" } else { "Open a comparison with :diffsplit <file> first" }),
        "nohlsearch" | "noh" | "nohls" => paths::hint(cmd_tok, "Enter: clear highlighting · n/N: resume"),
        "qa" | "qall" | "quitall" => paths::hint(cmd_tok, if cmd_tok.ends_with('!') { "Discard changes and quit all panes" } else { "Quit all panes" }),
        "q" | "quit" => ExArgPalette {
            title: " Quit (:q) ".to_string(),
            syntax_hint: match (app.comparison_member, cmd_tok.ends_with('!'), app.history.has_unsaved_changes_for_quit()) {
                (true, true, _) => "Discard changes and close this pane",
                (false, true, _) => "Discard changes and exit ViTab",
                (_, false, true) => "Unsaved changes · use :w <file> to save first",
                (true, false, false) => "Press Enter to close the current pane",
                (false, false, false) => "Press Enter to exit ViTab",
            }
            .to_string(),
            candidates: Vec::new(),
            is_fs_path: false,
        },
        _ => return None,
    };

    Some(attach_cursor_tail(pal, head, tail))
}

/// Completes `cmd.input` in `:` mode using `app`'s live argument drawer as the single source of truth.
pub(crate) fn complete_command_input_for_app(
    app: &App,
    cmd: &mut CommandState,
    backward: bool,
) {
    // 1. If user explicitly highlighted a candidate in the live argument drawer with ↑/↓, accept it!
    if cmd.palette_navigated
        && let Some(pal) = live_palette(app, &cmd.input, cmd.cursor)
        && !pal.candidates.is_empty()
    {
        let idx = cmd.selected.min(pal.candidates.len() - 1);
        cmd.input = pal.candidates[idx].full_input.clone();
        cmd.cursor = pal.candidates[idx].cursor_pos;
        cmd.selected = 0;
        cmd.palette_navigated = false;
        cmd.clear_arg_complete();
        return;
    }

    let is_continuing = cmd.arg_complete_prefix.is_some();
    let seed_input = cmd
        .arg_complete_prefix
        .as_deref()
        .unwrap_or(&cmd.input)
        .to_string();
    let mut seed_cursor = cmd.arg_complete_cursor.unwrap_or(cmd.cursor).min(seed_input.len());
    while seed_cursor > 0 && !seed_input.is_char_boundary(seed_cursor) {
        seed_cursor -= 1;
    }

    // 2. Unified single source of truth: `build_ex_arg_palette` drives Drawer, Tab, and Ghost!
    if let Some(pal) = live_palette(app, &seed_input, seed_cursor) {
        if pal.candidates.is_empty() {
            return;
        }
        // Preserve shell-like longest common prefix expansion for filesystem paths on first Tab.
        if pal.is_fs_path
            && !is_continuing
            && seed_cursor == seed_input.len()
            && !backward
            && pal.candidates.len() > 1
        {
            let heads: Vec<String> = pal
                .candidates
                .iter()
                .map(|c| c.full_input[..c.cursor_pos].to_string())
                .collect();
            let lcp = longest_common_prefix(&heads);
            if lcp.len() > seed_cursor && lcp.starts_with(&seed_input) {
                let tail = &seed_input[seed_cursor..];
                cmd.input = format!("{lcp}{tail}");
                cmd.cursor = lcp.len();
                cmd.clear_arg_complete();
                return;
            }
        }
        if pal.candidates.len() == 1 {
            if let Some(cand) = pal.candidates.first() {
                cmd.input = cand.full_input.clone();
                cmd.cursor = cand.cursor_pos;
                cmd.clear_arg_complete();
            }
        } else {
            let next_idx = if is_continuing {
                if backward {
                    (cmd.arg_complete_idx + pal.candidates.len() - 1) % pal.candidates.len()
                } else {
                    (cmd.arg_complete_idx + 1) % pal.candidates.len()
                }
            } else {
                cmd.arg_complete_prefix = Some(seed_input);
                cmd.arg_complete_cursor = Some(seed_cursor);
                if backward {
                    pal.candidates.len() - 1
                } else {
                    0
                }
            };
            cmd.arg_complete_idx = next_idx;
            cmd.input = pal.candidates[next_idx].full_input.clone();
            cmd.cursor = pal.candidates[next_idx].cursor_pos;
        }
        return;
    }

    // 3. Replace the entire command token, keeping any argument tail.
    cmd.clear_arg_complete();
    let head = &seed_input[..seed_cursor];
    let tail = &seed_input[seed_cursor..];
    let raw = head.trim_start();
    let leading_ws = &head[..head.len() - raw.len()];
    let (range_prefix, after_range) = completion_range_syntax(raw);
    let range_str = range_prefix.unwrap_or("");
    let ws_before_cmd_len = after_range.len() - after_range.trim_start().len();
    let ws_before_cmd = &after_range[..ws_before_cmd_len];
    let cmd_tok = &after_range[ws_before_cmd_len..];
    let tail = if cmd_tok.is_empty() {
        tail
    } else {
        &tail[tail.find(char::is_whitespace).unwrap_or(tail.len())..]
    };

    let mut hits = match_commands(cmd_tok);
    if range_prefix.is_some() {
        hits.retain(|spec| is_range_capable_command(spec.name));
    }
    let Some(&chosen) = pick_candidate(&hits, cmd.selected, backward) else {
        return;
    };
    let mut inserted = if chosen.name == "diffsplit"
        && matches!(cmd_tok, "vert" | "vertical" | "hor" | "horizontal")
    {
        format!("{cmd_tok} diffsplit ")
    } else {
        format_palette_command_insert(chosen.name)
    };
    // Avoid double space when completing a command name before an existing argument tail.
    if tail.starts_with(char::is_whitespace) && inserted.ends_with(' ') {
        inserted.pop();
    }
    let new_head = format!("{leading_ws}{range_str}{ws_before_cmd}{inserted}");
    cmd.cursor = new_head.len();
    cmd.input = format!("{new_head}{tail}");
    cmd.selected = 0;
}

/// Prefer live file completions over history when editing a path.
pub(crate) fn compute_ghost_suggestion_for_app(
    app: &App,
    cmd: &CommandState,
) -> Option<GhostSuggestion> {
    if cmd.history_search
        || cmd.input.is_empty()
        || cmd.cursor != cmd.input.len()
        || cmd.arg_complete_prefix.is_some()
        || cmd.palette_navigated
    {
        return None;
    }

    // Argument completion and Tab operate on the same draft and candidate order.
    if let Some(pal) = live_palette(app, &cmd.input, cmd.cursor) {
        let (cand, rest) = pal.candidates.iter().find_map(|cand| {
            let rest = cand.full_input.strip_prefix(&cmd.input)?;
            (!rest.is_empty()).then_some((cand, rest))
        })?;
        return (!rest.is_empty()).then(|| GhostSuggestion {
            full: cand.full_input.clone(),
            suffix: rest.to_owned(),
            source: GhostSource::Completion,
        });
    }

    // 1. Prefer most recent matching command history (case-sensitive prefix, then case-insensitive).
    for entry in app.command_history.iter().rev() {
        if let Some(rest) = entry.strip_prefix(&cmd.input)
            && !rest.is_empty()
        {
            return Some(GhostSuggestion {
                full: entry.clone(),
                suffix: rest.to_string(),
                source: GhostSource::History,
            });
        }
    }
    for entry in app.command_history.iter().rev() {
        if let Some(rest) = strip_prefix_ci(entry, &cmd.input) {
            return Some(GhostSuggestion {
                full: entry.clone(),
                suffix: rest.to_string(),
                source: GhostSource::History,
            });
        }
    }

    // 3. Command-name completion (strict prefix match against Ex commands).
    let raw = cmd.input.trim_start();
    let leading_ws = &cmd.input[..cmd.input.len() - raw.len()];
    let (range_prefix, after_range) = completion_range_syntax(raw);
    let range_str = range_prefix.unwrap_or("");
    let ws_before_cmd_len = after_range.len() - after_range.trim_start().len();
    let ws_before_cmd = &after_range[..ws_before_cmd_len];
    let cmd_tok = &after_range[ws_before_cmd_len..];
    if cmd_tok.is_empty() || cmd_tok.contains(char::is_whitespace) {
        return None;
    }
    let mut hits = match_commands(cmd_tok);
    if range_prefix.is_some() {
        hits.retain(|spec| is_range_capable_command(spec.name));
    }
    // Never suggest a force-variant (`!`) when the user already typed an exact canonical command
    // (e.g. `:w` must not ghost `!` -> `:w!`, nor `:q` -> `:q!`).
    if hits
        .first()
        .is_some_and(|spec| spec.name.eq_ignore_ascii_case(cmd_tok))
    {
        return None;
    }
    for spec in hits {
        if let Some(rest) = strip_prefix_ci(spec.name, cmd_tok) {
            let trailing_space = if is_zero_arg_command(spec.name) {
                ""
            } else {
                " "
            };
            let full = format!("{leading_ws}{range_str}{ws_before_cmd}{}{trailing_space}", spec.name);
            let suffix = format!("{rest}{trailing_space}");
            return Some(GhostSuggestion {
                full,
                suffix,
                source: GhostSource::Completion,
            });
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{DataTable, LoadOptions};
    use crate::tui::{App, AppAction, Mode};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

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

    fn after_row_removal() -> App {
        let mut app = App::new(make_table(b"id\tvalue\nA\t1\nB\t2\nC\t3\n"), None, None);
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        }
        assert_eq!(app.view().row_indices.as_ref(), &[1, 2]);
        app
    }

    #[test]
    fn rejected_edit_commands_disarm_dot_before_range_and_argument_checks() {
        for command in [
            ":999mutate id = \"new\"", "999 vi", "999vim", "999addcol x = 1",
            "999s/B/C/", "999substitute#B#C#", "'<,'>mutate 1", "vi!", "vim --bad",
            "mutate missing = 1", "addcol broken", "addcol! broken", "dedup missing",
            "unpack --bad", "kv --bad", "s/[/x/", "substitute#B#X#bad", "s/B/X/nnz",
            "s B X", "substitute 中文", "999s B X", ".+1substitute invalid",
        ] {
            let mut app = after_row_removal();
            let step = app.history.step_position();
            assert!(execute_ex_command(&mut app, command).is_err(), "{command}");
            app.handle_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE));
            assert_eq!(app.view().row_indices.as_ref(), &[1, 2], "{command}");
            assert_eq!(app.history.step_position(), step, "{command}");
        }
    }

    #[test]
    fn counts_queries_and_cancelled_command_drafts_preserve_dot() {
        for command in [
            "s#B#x#gn", ":1,$substitute/B/x/n", "s/B/none/nic", "s/absent/x/n",
            "filter $value > 1", "sort id", "stat value", "group id", "crosstab id value",
        ] {
            let mut app = after_row_removal();
            execute_ex_command(&mut app, command).unwrap();
            if !matches!(app.mode, Mode::Normal) {
                app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            }
            assert_eq!(app.table.cell(1, 0), "B", "{command}");
            app.handle_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE));
            assert_eq!(app.view().row_indices.as_ref(), &[2], "{command}");
        }
        let mut app = after_row_removal();
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        app.paste_input("s/B/changed/");
        assert!(app.substitute_preview("s/B/changed/").unwrap().is_some());
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE));
        assert_eq!(app.view().row_indices.as_ref(), &[2]);
    }

    #[test]
    fn substitution_cancel_and_literal_n_never_restore_a_previous_delete() {
        for command in ["s/B/X/c", "s/not_found/X/", "s/B/n", "s#B#n", "s/B/B/"] {
            let mut app = after_row_removal();
            execute_ex_command(&mut app, command).unwrap();
            if command.ends_with("/c") {
                assert!(matches!(app.mode, Mode::Substitute(_)));
                app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
            }
            let expected = if command.ends_with('n') { "n" } else { "B" };
            assert_eq!(app.table.cell(1, 0), expected, "{command}");
            let step = app.history.step_position();
            app.handle_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE));
            assert_eq!(app.view().row_indices.as_ref(), &[1, 2], "{command}");
            assert_eq!(app.history.step_position(), step, "{command}");
        }
        let mut app = after_row_removal();
        for ch in "kVj:".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert!(execute_ex_command(&mut app, "'<,'>s/B/X/n").is_err());
        for _ in 0..2 {
            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        }
        execute_ex_command(&mut app, "s/B/X/n").unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Char('.'), KeyModifiers::NONE));
        assert_eq!(app.view().row_indices.as_ref(), &[1, 2]);
    }

    #[test]
    fn cli_replay_rejects_external_lists_in_active_rules_and_frozen_cli_prefixes() {
        let temp = tempfile::tempdir().unwrap();
        let list = temp.path().join("panel.tsv");
        std::fs::write(&list, "id\na\n").unwrap();
        let filter = format!("$id in @\"{}\":$id", list.display());
        let input = || make_table(b"id\tvalue\na\tx\nb\t\n");
        let mut app = App::new(input(), None, None);
        app.apply_filter_expr(filter.clone()).unwrap();
        std::fs::write(&list, "id\nb\n").unwrap();
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
        assert!(execute_cli(&mut app).unwrap_err().contains("frozen @file"));
        assert!(app.last_yanked.is_none());

        let (table, view, _) = crate::ops::run_pipeline(
            input(),
            &[crate::ops::PipelineOp::Filter(filter), crate::ops::PipelineOp::Clean],
        ).unwrap();
        assert!(view.filter_rules.is_empty());
        let mut app = App::new(table, None, None);
        app.push_startup_view(view);
        assert!(execute_cli(&mut app).unwrap_err().contains("frozen @file"));
        assert!(!crate::expr::filter_uses_external_file(r#"$id contains "@" "#).unwrap());
    }

    #[test]
    fn fuzzy_matches_commands_and_protects_bare_write() {
        let hits = match_commands("tr");
        assert!(hits.iter().any(|c| c.name == "transpose"));

        let t = make_table(b"a\tb\n1\t2\n");
        let mut app = App::new(t, Some("orig.tsv".into()), None);
        let err = execute_ex_command(&mut app, "w").unwrap_err();
        assert!(err.contains("saveas") || err.contains("w!"));
    }

    #[test]
    fn transposed_pins_follow_the_display_axis_without_changing_normal_pins() {
        let mut app = App::new(make_table(b"id\tv\nA\t1\nB\t2\nC\t3\nD\t4\nE\t5\n"), None, None);
        execute_ex_command(&mut app, "pin 2").unwrap();
        execute_ex_command(&mut app, "transpose").unwrap();
        assert_eq!(app.view().visible_pins(true), 0);
        execute_ex_command(&mut app, "pin 5").unwrap();
        assert_eq!(app.view().visible_pins(true), 5);
        assert_eq!(app.view().pinned_cols, 2);
        app.traverse_history(false);
        assert_eq!(app.view().visible_pins(true), 0);
        app.traverse_history(true);
        assert_eq!(app.view().visible_pins(true), 5);
        execute_ex_command(&mut app, "filter $v <= 2").unwrap();
        assert_eq!(app.view().visible_pins(true), 3);
        execute_ex_command(&mut app, "clear").unwrap();
        assert_eq!(app.view().visible_pins(true), 5);
        execute_ex_command(&mut app, "unpin 2").unwrap();
        assert_eq!(app.view().visible_pins(true), 3);
        app.cursor.1 = 2;
        for ch in "g ".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert_eq!(app.view().visible_pins(true), 0);
        execute_ex_command(&mut app, "pin").unwrap();
        assert_eq!(app.view().visible_pins(true), 3);
        execute_ex_command(&mut app, "transpose").unwrap();
        assert_eq!(app.view().visible_pins(true), 2);
        execute_ex_command(&mut app, "unpin").unwrap();
        execute_ex_command(&mut app, "transpose").unwrap();
        assert_eq!(app.view().visible_pins(true), 3);
        execute_ex_command(&mut app, "pin 999").unwrap();
        assert_eq!(app.view().visible_pins(true), 6);

        let input = b"A\t1\t2\t3\t4\t5\nB\t6\t7\t8\t9\t10\n";
        let opts = LoadOptions { has_header: false, ..LoadOptions::default() };
        let mut app = App::new(DataTable::from_reader(&input[..], false, opts).unwrap(), None, None);
        execute_ex_command(&mut app, "transpose").unwrap();
        execute_ex_command(&mut app, "pin 5").unwrap();
        assert_eq!(app.view().visible_pins(false), 2);
        assert_eq!(app.view().pinned_cols, 0);
        execute_ex_command(&mut app, "filter $1 == absent").unwrap();
        assert_eq!(app.view().visible_pins(false), 0);
        execute_ex_command(&mut app, "unpin").unwrap();
        execute_ex_command(&mut app, "clear").unwrap();
        assert_eq!(app.view().visible_pins(false), 0);
    }

    #[test]
    fn unpin_releases_rightmost_columns_and_preserves_redo_on_noop() {
        let mut app = App::new(make_table(b"a\tb\tc\td\te\n1\t2\t3\t4\t5\n"), None, None);
        execute_ex_command(&mut app, "pin 5").unwrap();
        let palette = build_ex_arg_palette(&app, "unpin ", 6).unwrap();
        assert_eq!(palette.candidates.len(), 5);
        assert_eq!(palette.candidates[1].full_input, "unpin 2");
        assert!(palette.candidates[1].detail.contains("3 remain pinned"));
        execute_ex_command(&mut app, "unpin 2").unwrap();
        assert_eq!(app.view().pinned_cols, 3);
        app.traverse_history(false);
        assert_eq!(app.view().pinned_cols, 5);
        let step = app.history.step_position();
        for invalid in ["unpin -1", "unpin 1 2", "unpin!", "1unpin 1"] {
            assert!(execute_ex_command(&mut app, invalid).is_err(), "{invalid}");
        }
        execute_ex_command(&mut app, "unpin 0").unwrap();
        execute_ex_command(&mut app, "pin 5").unwrap();
        assert_eq!(app.history.step_position(), step);
        app.traverse_history(true);
        assert_eq!(app.view().pinned_cols, 3);
        execute_ex_command(&mut app, "unpin 9").unwrap();
        assert_eq!(app.view().pinned_cols, 0);
        assert!(!app.history.has_unsaved_export());
        assert_eq!(app.view().col_order, [0, 1, 2, 3, 4]);
    }

    #[test]
    fn executes_range_export_pin_set_wrap_and_cli() {
        let t = make_table(b"a\tb\n1\t2\n3\t4\n5\t6\n");
        let mut app = App::new(t, Some("in.tsv".into()), None);
        let tmp = std::env::temp_dir().join("vitab_ex_range_test.tsv");
        execute_ex_command(&mut app, &format!("1,2w {}", tmp.display())).unwrap();
        assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "a\tb\n1\t2\n3\t4\n");
        let _ = std::fs::remove_file(&tmp);

        execute_ex_command(&mut app, "pin 1").unwrap();
        assert_eq!(app.view().pinned_cols, 1);
        execute_ex_command(&mut app, "set wrap!").unwrap();
        assert!(app.view().wrap);
        assert_eq!(execute_ex_command(&mut app, "q").unwrap(), AppAction::Quit);
    }

    #[test]
    fn ex_and_filter_modal_complete_exact_cell_values() {
        let table = make_table(b"id\n01\n 01 \n1\nNA\n");
        let mut app = App::new(table, None, None);
        let draft = "$id == 01";
        let palette = build_filter_arg_palette(&app, "filter ", draft);
        let command = palette.candidates.iter().find(|c| c.label == " 01 ").unwrap().full_input.clone();
        assert_eq!(command, "filter $id == \" 01 \"");
        app.handle_key(KeyEvent::new(KeyCode::Char('F'), KeyModifiers::NONE));
        for ch in draft.chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let Mode::FilterModal(state) = &mut app.mode else { panic!("expected filter modal"); };
        let menu = state.autocomplete.as_mut().unwrap();
        let (index, item) = menu.items.iter().enumerate().find(|(_, c)| c.display_label == " 01 ").unwrap();
        assert_eq!(item.insert_text, "\" 01 \"");
        menu.selected = index;
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(&app.mode, Mode::FilterModal(state) if state.rules[0].expr == "$id == \" 01 \""));
        execute_ex_command(&mut app, &command).unwrap();
        assert_eq!(app.view().row_indices.as_ref(), &[1]);
    }

    #[test]
    fn partial_write_quit_checks_destination_before_replacement() {
        let dir = tempfile::tempdir().unwrap();
        let full = dir.path().join("full.tsv");
        let input = b"id\tvalue\nA\t1\nB\t2\nC\t3\n";
        let mut app = App::new(make_table(input), None, None);
        execute_ex_command(&mut app, &format!("saveas {}", full.display())).unwrap();
        // A clean history is not permission to truncate the saved table.
        for cmd in ["1,1wq", "1,1wq!", "1,1x"] {
            assert!(execute_ex_command(&mut app, cmd).is_err(), "{cmd}");
            assert_eq!(std::fs::read(&full).unwrap(), input);
        }
        execute_ex_command(&mut app, "filter $value > 1").unwrap();
        let subset = dir.path().join("subset.tsv");
        assert_eq!(execute_ex_command(&mut app, &format!("wq {}", subset.display())).unwrap(), AppAction::Quit);
        assert_eq!(std::fs::read_to_string(&subset).unwrap(), "id\tvalue\nB\t2\nC\t3\n");
        let position = app.history.step_position();
        for cmd in ["w", "wq", "wq!", "x", "x!"] {
            assert!(execute_ex_command(&mut app, cmd).is_err(), "{cmd}");
        }
        for _ in 0..2 {
            assert_eq!(app.handle_key(KeyEvent::new(KeyCode::Char('Z'), KeyModifiers::NONE)), AppAction::Continue);
        }
        assert!(app.status_msg.as_deref().unwrap().contains("full copy"));
        assert_eq!(std::fs::read(&full).unwrap(), input);
        assert_eq!(app.history.step_position(), position);
        assert_eq!(app.review_saved_path.as_ref(), Some(&full));
        assert_eq!(app.history.saved_edit_target(), Some(subset.as_path()));
        execute_ex_command(&mut app, "clear").unwrap();
        execute_ex_command(&mut app, "cut 1,1").unwrap();
        assert!(execute_ex_command(&mut app, "wq").is_err());
        app.traverse_history(false);
        execute_ex_command(&mut app, "cut 2,1").unwrap();
        execute_ex_command(&mut app, "sort value:n").unwrap();
        assert_eq!(execute_ex_command(&mut app, "wq").unwrap(), AppAction::Quit);
        assert_eq!(std::fs::read_to_string(full).unwrap(), "value\tid\n1\tA\n2\tB\n3\tC\n");
    }

    #[test]
    fn marked_save_checks_actual_coverage_before_replacing_the_full_copy() {
        for count in [1, 2] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("full.tsv");
            let original = b"id\tvalue\nA\t1\nB\t2\n";
            let mut app = App::new(make_table(original), None, None);
            execute_ex_command(&mut app, &format!("saveas {}", path.display())).unwrap();
            app.history.update_bookmarks(|marks| marks.extend(0..count));
            app.open_marked_rows().unwrap();
            let result = execute_ex_command(&mut app, "wq");
            if count == 2 {
                assert_eq!(result.unwrap(), AppAction::Quit);
            } else {
                assert!(result.unwrap_err().contains("Partial view"));
            }
            assert_eq!(std::fs::read(path).unwrap(), original);
        }
    }

    #[cfg(unix)]
    #[test]
    fn saved_copy_cannot_be_reencoded_through_a_conflicting_gzip_alias() {
        for (name, link) in [("full.tsv.gz", "alias.tsv"), ("full.tsv", "alias.tsv.gz")] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(name);
            let alias = dir.path().join(link);
            std::os::unix::fs::symlink(&path, &alias).unwrap();
            let mut app = App::new(make_table(b"id\tvalue\nA\t1\nB\t2\n"), None, None);
            execute_ex_command(&mut app, &format!("saveas {}", path.display())).unwrap();
            let before = std::fs::read(&path).unwrap();
            app.paste_input("edited");
            let err = execute_ex_command(&mut app, &format!("wq {}", alias.display())).unwrap_err();
            assert!(err.contains("Compression differs"), "{err}");
            assert!(app.history.has_unsaved_export());
            assert_eq!(std::fs::read(path).unwrap(), before);
        }
    }

    #[cfg(unix)]
    #[test]
    fn same_source_comparison_cannot_write_through_an_alias() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("original.bed");
        let alias = dir.path().join("alias.tsv");
        let original = b"chr1\t0\t1\nchr2\t2\t3\nchr3\t4\t5\n";
        std::fs::write(&source, original).unwrap();
        std::os::unix::fs::symlink(&source, &alias).unwrap();
        let mut app = App::new(make_table(original), Some(alias.clone()), None);
        app.comparison_peer_path = Some(source.clone());
        let err = execute_ex_command(&mut app, &format!("1w! {}", alias.display())).unwrap_err();
        assert!(err.contains("other pane"), "{err}");
        assert_eq!(std::fs::read(source).unwrap(), original);
    }

    #[test]
    fn deleted_value_column_is_not_required_by_an_unrelated_insert() {
        let mut app = App::new(make_table(b"id\tvalue\nA\t1\nB\t2\n"), None, None);
        app.cursor = (0, 1);
        app.paste_input("changed");
        app.insert_editor_row(1, 0, "added".into()).unwrap();
        execute_ex_command(&mut app, "cut id").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.tsv");
        let cmd = format!("wq {}", path.display());
        assert!(execute_ex_command(&mut app, &cmd).unwrap_err().contains("hidden columns"));
        app.remove_rows(0, 1);
        execute_ex_command(&mut app, &cmd).unwrap();
        assert_eq!(std::fs::read_to_string(path).unwrap(), "id\nadded\nB\n");
    }

    #[test]
    fn deleting_the_only_changed_record_still_requires_the_added_column() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("result.tsv");
        let mut app = App::new(make_table(b"id\tvalue\nA\t1\nB\t2\nC\t3\n"), None, None);
        app.paste_input("A\t9\textra");
        for ch in "$-dd".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let cmd = format!("wq {}", path.display());
        assert!(execute_ex_command(&mut app, &cmd).unwrap_err().contains("hidden columns"));
        assert!(!path.exists());
        // Carry the structural obligation through a second rebuild.
        app.insert_editor_row(2, 0, "new".into()).unwrap();
        assert!(execute_ex_command(&mut app, &cmd).unwrap_err().contains("hidden columns"));
        assert!(!path.exists());
        execute_ex_command(&mut app, "cut 1,2").unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Char('_'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(execute_ex_command(&mut app, &cmd).unwrap(), AppAction::Quit);
        assert!(std::fs::read_to_string(path).unwrap().starts_with("id\tvalue\tcol_3\n"));
    }

    #[test]
    fn role_change_after_saving_sparse_values_cannot_revert_to_source_text() {
        use crate::tui::row_roles::RowRole;

        let dir = tempfile::tempdir().unwrap();
        let saved = dir.path().join("sparse.tsv");
        let mut app = App::new(make_table(b"id\tval\nA\t1\nB\t2\n"), None, None);
        app.paste_input("NEW");
        execute_ex_command(&mut app, &format!("w {}", saved.display())).unwrap();
        assert!(app.apply_row_role(1, RowRole::Header).is_err());
        assert_eq!(app.table.cell(0, 0), "NEW");
        app.traverse_history(false);
        app.apply_row_role(1, RowRole::Header).unwrap();
        assert_eq!(app.table.col_name(0), Some("A"));
        execute_ex_command(&mut app, "cut 2").unwrap();
        assert!(execute_ex_command(&mut app, &format!("wq! {}", saved.display())).is_err());
        assert_eq!(std::fs::read_to_string(saved).unwrap(), "id\tval\nNEW\t1\nB\t2\n");
    }

    #[test]
    fn role_change_protects_a_rebuilt_header_through_cache_eviction_and_zz() {
        use crate::tui::row_roles::RowRole;

        let mut app = App::new(make_table(b"id\tval\nA\t1\nB\t2\n"), None, None);
        app.apply_row_role(1, RowRole::Header).unwrap();
        app.insert_editor_row(1, 0, "C".into()).unwrap();
        for i in 0..20 {
            execute_ex_command(&mut app, if i % 2 == 0 { "pin 1" } else { "unpin" }).unwrap();
        }
        for _ in 0..20 { app.traverse_history(false); }
        execute_ex_command(&mut app, "cut 1").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let saved = dir.path().join("partial.tsv");
        execute_ex_command(&mut app, &format!("saveas {}", saved.display())).unwrap();
        assert!(app.history.has_unsaved_export());
        assert!(app.status_msg.as_deref().unwrap().contains("hidden columns"));
        std::fs::write(&saved, "KEEP").unwrap();
        let z = KeyEvent::new(KeyCode::Char('Z'), KeyModifiers::NONE);
        assert_eq!(app.handle_key(z), AppAction::Continue);
        assert_eq!(app.handle_key(z), AppAction::Continue);
        assert_eq!(std::fs::read_to_string(&saved).unwrap(), "KEEP");
        app.traverse_history(false);
        assert_eq!(execute_ex_command(&mut app, "wq").unwrap(), AppAction::Quit);
        assert_eq!(std::fs::read_to_string(saved).unwrap(), "## id\tval\nA\t1\nB\t2\nC\t\n");
    }

    #[test]
    fn role_change_ignores_generated_padding_in_ragged_headers() {
        use crate::tui::row_roles::RowRole;

        let data = b"id\tval\nH1\tH2\nB\t2\textra\n";
        let mut app = App::new(make_table(data), None, None);
        app.apply_row_role(1, RowRole::Header).unwrap();
        execute_ex_command(&mut app, "addcol score = 7").unwrap();
        execute_ex_command(&mut app, "cut 1,2,4").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("subset.tsv");
        execute_ex_command(&mut app, &format!("wq {}", out.display())).unwrap();
        assert_eq!(std::fs::read_to_string(out).unwrap(), "## id\tval\nH1\tH2\tscore\nB\t2\t7\n");
    }

    #[test]
    fn role_change_loss_of_the_full_copy_after_another_export() {
        use crate::tui::row_roles::RowRole;

        let mut app = App::new(make_table(b"id\tval\nA\t1\nB\t2\n"), None, None);
        let dir = tempfile::tempdir().unwrap();
        let full = dir.path().join("full.tsv");
        let other = dir.path().join("export.md");
        app.apply_row_role(0, RowRole::Metadata).unwrap();
        execute_ex_command(&mut app, &format!("saveas {}", full.display())).unwrap();
        execute_ex_command(&mut app, &format!("w {}", other.display())).unwrap();
        execute_ex_command(&mut app, &format!("1w! {}", full.display())).unwrap();
        assert!(app.history.has_unsaved_export());
        let prev = std::fs::read(&other).unwrap();
        assert!(execute_ex_command(&mut app, &format!("wq! {}", other.display())).is_err());
        assert_eq!(std::fs::read(other).unwrap(), prev);
        assert_eq!(execute_ex_command(&mut app, "wq").unwrap(), AppAction::Quit);
        assert_eq!(std::fs::read_to_string(full).unwrap(), "## id\tval\nA\t1\nB\t2\n");
    }

    #[test]
    fn role_change_undo_after_deleting_the_former_header_requires_its_row() {
        use crate::tui::row_roles::RowRole;

        for rebuild in [false, true] {
            let mut app = App::new(make_table(b"id\tval\nA\t1\nB\t2\n"), None, None);
            app.apply_row_role(0, RowRole::Data).unwrap();
            app.remove_rows(0, 1);
            let dir = tempfile::tempdir().unwrap();
            let saved = dir.path().join("without.tsv");
            let other = dir.path().join("other.tsv");
            execute_ex_command(&mut app, &format!("saveas {}", saved.display())).unwrap();
            app.traverse_history(false);
            if rebuild {
                app.insert_editor_row(3, 0, "C".into()).unwrap();
            }
            app.apply_filter_expr("$1 != id".into()).unwrap();
            let cmd = format!("wq {}", other.display());
            assert!(execute_ex_command(&mut app, &cmd).is_err());
            assert!(!other.exists());
            execute_ex_command(&mut app, "clear").unwrap();
            assert_eq!(execute_ex_command(&mut app, &cmd).unwrap(), AppAction::Quit);
            assert!(std::fs::read_to_string(other).unwrap().starts_with("id\tval\nA\t1\nB\t2\n"));
        }
    }

    #[test]
    fn role_change_invalidated_copy_requires_recovery_before_quit() {
        use crate::tui::row_roles::RowRole;

        for in_header in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let saved = dir.path().join("full.tsv");
            let other = dir.path().join(if in_header { "subset.tsv" } else { "lossy.md" });
            let data = b"id\tval\nA\t1\nB\t2\n";
            let opts = LoadOptions { has_header: !in_header, ..LoadOptions::default() };
            let table = DataTable::from_reader(&data[..], false, opts).unwrap();
            let mut app = App::new(table, None, None);
            app.apply_row_role(0, if in_header { RowRole::Header } else { RowRole::Metadata }).unwrap();
            execute_ex_command(&mut app, &format!("saveas {}", saved.display())).unwrap();
            let full = std::fs::read(&saved).unwrap();
            if in_header {
                execute_ex_command(&mut app, "cut 1").unwrap();
                execute_ex_command(&mut app, "w!").unwrap();
            } else {
                execute_ex_command(&mut app, "1,1w!").unwrap();
            }
            assert_ne!(std::fs::read(&saved).unwrap(), full);
            assert!(app.history.has_unsaved_export());
            std::fs::write(&other, "KEEP").unwrap();
            assert!(execute_ex_command(&mut app, &format!("wq! {}", other.display())).is_err());
            assert_eq!(std::fs::read_to_string(&other).unwrap(), "KEEP");
            if in_header {
                app.traverse_history(false);
            }
            assert_eq!(execute_ex_command(&mut app, "wq").unwrap(), AppAction::Quit);
            assert_eq!(std::fs::read(&saved).unwrap(), full);
        }
    }

    #[test]
    fn role_change_undo_removal_does_not_certify_an_unwritten_insert() {
        use crate::tui::row_roles::RowRole;

        for rebuild in [false, true] {
            let mut app = App::new(make_table(b"id\tval\nA\t1\nB\t2\n"), None, None);
            app.insert_editor_row(1, 0, "never-saved".into()).unwrap();
            app.remove_rows(1, 1);
            let dir = tempfile::tempdir().unwrap();
            let saved = dir.path().join("saved.tsv");
            execute_ex_command(&mut app, &format!("saveas {}", saved.display())).unwrap();
            assert!(!std::fs::read_to_string(&saved).unwrap().contains("never-saved"));
            app.traverse_history(false);
            if rebuild {
                app.insert_editor_row(3, 0, "later".into()).unwrap();
            }
            assert_eq!(app.table.cell(1, 0), "never-saved");
            assert!(app.apply_row_role(2, RowRole::Header).is_err());
            app.apply_row_role(1, RowRole::Header).unwrap();
            assert_eq!(app.table.cell(0, 0), "never-saved");
        }
    }

    #[test]
    fn role_change_rejects_unsaved_insertions_but_keeps_unrelated_boundaries() {
        use crate::tui::row_roles::RowRole;

        for keys in ["oH1\tH2\n", "yyp"] {
            let mut app = App::new(make_table(b"id\tval\nA\t1\nB\t2\n"), None, None);
            for c in keys.chars() {
                let code = match c {
                    '\n' => KeyCode::Enter,
                    '\t' => KeyCode::Tab,
                    _ => KeyCode::Char(c),
                };
                app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
            }
            assert_eq!(app.table.num_rows(), 3);
            let state = (app.cursor, app.history.step_position(), app.table.row_layout());
            for role in [RowRole::Header, RowRole::Metadata] {
                assert!(app.apply_row_role(2, role).is_err(), "{keys}");
                assert_eq!((app.cursor, app.history.step_position(), app.table.row_layout()), state);
            }
            // A becomes the header, leaving the inserted row in the body.
            app.apply_row_role(1, RowRole::Header).unwrap();
            assert_eq!(app.table.num_rows(), 2);
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("after.tsv");
            execute_ex_command(&mut app, "filter $1 == B").unwrap();
            assert!(execute_ex_command(&mut app, &format!("wq {}", out.display())).is_err());
            assert!(!out.exists());
        }
    }

    #[test]
    fn role_change_distinguishes_a_saved_insert_from_a_later_append() {
        use crate::tui::row_roles::RowRole;

        let dir = tempfile::tempdir().unwrap();
        let mut app = App::new(make_table(b"id\tval\nA\t1\nB\t2\n"), None, None);
        app.insert_editor_row(1, 0, "first".into()).unwrap();
        execute_ex_command(&mut app, &format!("saveas {}", dir.path().join("saved.tsv").display())).unwrap();
        execute_ex_command(&mut app, "pin 1").unwrap();
        app.insert_editor_row(3, 0, "second".into()).unwrap();
        assert!(app.apply_row_role(4, RowRole::Metadata).is_err());
        app.apply_row_role(2, RowRole::Header).unwrap();
        assert_eq!(app.table.col_name(0), Some("first"));
        assert_eq!(app.table.cell(1, 0), "second");
    }

    #[test]
    fn role_change_requires_new_data_after_rebuild_unless_explicitly_removed() {
        use crate::tui::row_roles::RowRole;

        for insert in [false, true] {
            let mut app = App::new(make_table(b"id\tval\nA\t1\nB\t2\n"), None, None);
            app.apply_row_role(0, RowRole::Data).unwrap();
            if insert {
                app.insert_editor_row(0, 0, "first".into()).unwrap();
            }
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("data.tsv");
            let cmd = format!("wq {}", out.display());
            execute_ex_command(&mut app, "filter $1 != id").unwrap();
            assert!(execute_ex_command(&mut app, &cmd).is_err(), "{insert}");
            assert!(!out.exists());
            execute_ex_command(&mut app, "clear").unwrap();
            app.remove_rows(usize::from(insert), 1);
            assert_eq!(execute_ex_command(&mut app, &cmd).unwrap(), AppAction::Quit);
            let data = std::fs::read_to_string(out).unwrap();
            assert!(data.ends_with("A\t1\nB\t2\n"));
            assert!(!data.contains("id"));
        }
    }

    #[test]
    fn role_change_lossy_export_cannot_replace_checkpoint_or_quit() {
        use crate::tui::row_roles::RowRole;

        let dir = tempfile::tempdir().unwrap();
        let saved = dir.path().join("full.tsv");
        let other = dir.path().join("other.md");
        let mut app = App::new(make_table(b"id\tval\nA\t1\nB\t2\n"), None, None);
        execute_ex_command(&mut app, &format!("saveas {}", saved.display())).unwrap();
        app.apply_row_role(0, RowRole::Metadata).unwrap();
        std::fs::write(&other, "KEEP").unwrap();
        for cmd in ["wq!", "x!"] {
            assert!(execute_ex_command(&mut app, &format!("{cmd} {}", other.display())).is_err());
            assert_eq!(std::fs::read_to_string(&other).unwrap(), "KEEP");
        }
        execute_ex_command(&mut app, &format!("w! {}", other.display())).unwrap();
        assert!(!std::fs::read_to_string(&other).unwrap().contains("## id"));
        assert!(app.status_msg.as_deref().unwrap().contains("unsaved"));
        assert!(execute_ex_command(&mut app, "q").is_err());
        assert_eq!(app.history.saved_edit_target(), Some(saved.as_path()));
        assert_eq!(app.review_saved_path.as_deref(), Some(saved.as_path()));
        execute_ex_command(&mut app, "transpose").unwrap();
        assert!(execute_ex_command(&mut app, &format!("wq {}", dir.path().join("x.tsv").display())).is_err());
        app.traverse_history(false);
        execute_ex_command(&mut app, "w").unwrap();
        assert_eq!(std::fs::read_to_string(saved).unwrap(), "## id\tval\nA\t1\nB\t2\n");
        app.traverse_history(false);
        assert!(execute_ex_command(&mut app, &format!("wq! {}", other.display())).is_err());
        app.traverse_history(true);
        assert!(!app.history.has_unsaved_export());
    }

    #[test]
    fn role_change_requires_each_header_field_after_duplicate_projection() {
        use crate::tui::row_roles::RowRole;

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("header.tsv");
        let opts = LoadOptions { has_header: false, ..LoadOptions::default() };
        let data = b"id\tval\nA\t1\nB\t2\n";
        let table = DataTable::from_reader(&data[..], false, opts).unwrap();
        let mut app = App::new(table, None, None);
        app.apply_row_role(0, RowRole::Header).unwrap();
        execute_ex_command(&mut app, "cut 1,1").unwrap();
        let cmd = format!("wq {}", out.display());
        assert!(execute_ex_command(&mut app, &cmd).is_err());
        assert!(!out.exists());
        app.traverse_history(false);
        assert_eq!(execute_ex_command(&mut app, &cmd).unwrap(), AppAction::Quit);
        assert_eq!(std::fs::read(out).unwrap(), data);
    }

    #[cfg(feature = "excel")]
    #[test]
    fn role_change_excel_is_a_data_export_when_structure_is_lost() {
        use crate::tui::row_roles::RowRole;

        for action in ["strip", "rename", "metadata"] {
            let dir = tempfile::tempdir().unwrap();
            let out = dir.path().join("copy.xlsx");
            let mut app = App::new(make_table(b"## source\nid\tval\n00123\t1\n"), None, None);
            match action {
                "strip" => app.delete_front_matter_and_rows(false, true, None),
                "rename" => app.commit_header_rename(0, "key".into()).unwrap(),
                _ => app.apply_row_role(app.table.row_layout().metadata_count(), RowRole::Metadata).unwrap(),
            }
            assert_eq!(app.table.headers().is_some(), action == "rename");
            assert!(execute_ex_command(&mut app, &format!("wq! {}", out.display())).is_err(), "{action}");
            assert!(!out.exists());
            execute_ex_command(&mut app, &format!("saveas! {}", out.display())).unwrap();
            assert!(app.history.has_unsaved_export(), "{action}");
            let (copy, _) = crate::excel::load_excel_sheet(&out, None, action == "rename").unwrap();
            assert_eq!(copy.cell(0, 0), "00123");
            assert!(execute_ex_command(&mut app, "q").is_err());
        }
    }

    #[test]
    fn structural_save_rejects_filtered_insert_but_allows_unrelated_filters() {
        let mut app = App::new(make_table(b"id\tname\n1\tone\n2\ttwo\n"), None, None);
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("result.tsv");
        execute_ex_command(&mut app, "filter $id == 1").unwrap();
        app.insert_editor_row(1, 0, "3".into()).unwrap();
        assert_eq!(app.view().row_indices.as_ref(), [0]);
        let cmd = format!("wq {}", out.display());
        assert!(execute_ex_command(&mut app, &cmd).is_err());
        assert!(!out.exists());
        execute_ex_command(&mut app, &format!("saveas {}", out.display())).unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "id\tname\n1\tone\n");
        assert!(execute_ex_command(&mut app, "q").is_err());
        execute_ex_command(&mut app, "clear").unwrap();
        execute_ex_command(&mut app, "filter $id != 2").unwrap();
        assert_eq!(execute_ex_command(&mut app, "wq").unwrap(), AppAction::Quit);
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "id\tname\n1\tone\n3\t\n");
    }

    #[test]
    fn structural_save_tracks_changed_columns_and_preceding_cell_edits() {
        let mut app = App::new(make_table(b"id\tname\n1\tone\n2\ttwo\n"), None, None);
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("result.tsv");
        app.cursor = (1, 1);
        app.paste_input("revised");
        app.cursor = (0, 0);
        app.paste_input("1\tfirst\textra");
        app.insert_editor_row(1, 0, "3".into()).unwrap();
        let cmd = format!("wq {}", out.display());
        execute_ex_command(&mut app, "filter $id != 2").unwrap();
        assert!(execute_ex_command(&mut app, &cmd).is_err());
        assert!(!out.exists());
        execute_ex_command(&mut app, "clear").unwrap();
        execute_ex_command(&mut app, "cut id,name").unwrap();
        assert!(execute_ex_command(&mut app, &cmd).is_err());
        app.traverse_history(false);
        assert_eq!(execute_ex_command(&mut app, &cmd).unwrap(), AppAction::Quit);
        assert_eq!(std::fs::read_to_string(&out).unwrap(),
            "id\tname\tcol_3\n1\tfirst\textra\n3\t\t\n2\trevised\t\n");
    }

    #[test]
    fn structural_save_invalidates_checkpoint_only_when_its_file_is_overwritten() {
        let mut app = App::new(make_table(b"id\tname\n1\tone\n"), None, None);
        app.insert_editor_row(1, 0, "2".into()).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("saved.tsv");
        let copy = dir.path().join("partial.tsv");
        execute_ex_command(&mut app, &format!("saveas {}", out.display())).unwrap();
        execute_ex_command(&mut app, &format!("1w {}", copy.display())).unwrap();
        assert_eq!(execute_ex_command(&mut app, "q").unwrap(), AppAction::Quit);
        assert!(execute_ex_command(&mut app, "1w").is_err());
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "id\tname\n1\tone\n2\t\n");
        execute_ex_command(&mut app, "1w!").unwrap();
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "id\tname\n1\tone\n");
        assert!(execute_ex_command(&mut app, "q").is_err());
        assert_eq!(execute_ex_command(&mut app, "wq").unwrap(), AppAction::Quit);
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "id\tname\n1\tone\n2\t\n");
    }

    #[test]
    fn quit_and_partial_exports_protect_unsaved_views() {
        let table = make_table(b"name\tvalue\na\t1\nb\t2\nc\t3\n");
        let mut app = App::new(table, None, None);
        let dir = std::env::temp_dir().join(format!("vitab-quit-guard-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let partial = dir.join("partial.tsv");
        let full = dir.join("full.tsv");

        execute_ex_command(&mut app, "filter $value > 1").unwrap();
        assert!(execute_ex_command(&mut app, "q").unwrap_err().contains(":q!"));
        assert_eq!(execute_ex_command(&mut app, "q!").unwrap(), AppAction::Quit);
        assert!(execute_ex_command(&mut app, &format!("1wq {}", partial.display())).is_err());
        assert!(!partial.exists());

        execute_ex_command(&mut app, &format!("1w {}", partial.display())).unwrap();
        assert!(execute_ex_command(&mut app, "q").is_err());
        assert!(execute_ex_command(&mut app, &format!("w {}", partial.display())).is_err());
        assert!(execute_ex_command(&mut app, "qa").is_err());

        execute_ex_command(&mut app, &format!("saveas {}", full.display())).unwrap();
        assert_eq!(std::fs::read_to_string(&full).unwrap(), "name\tvalue\nb\t2\nc\t3\n");
        assert_eq!(execute_ex_command(&mut app, "q").unwrap(), AppAction::Quit);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert!(execute_ex_command(&mut app, "q").is_err());
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(execute_ex_command(&mut app, "q").unwrap(), AppAction::Quit);
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn range_dot_dollar_visual_and_bookmarked_exports() {
        let t = make_table(b"a\tb\tc\n1\t2\t3\n4\t5\t6\n7\t8\t9\n");
        let mut app = App::new(t, Some("in.tsv".into()), None);

        // Move to row 1 (second data row), export .,$
        app.cursor = (1, 0);
        let tmp_dot = std::env::temp_dir().join("vitab_ex_dot_dollar.tsv");
        execute_ex_command(&mut app, &format!(".,$w {}", tmp_dot.display())).unwrap();
        assert_eq!(
            std::fs::read_to_string(&tmp_dot).unwrap(),
            "a\tb\tc\n4\t5\t6\n7\t8\t9\n"
        );
        let _ = std::fs::remove_file(&tmp_dot);

        // VisualBlock '<,'>w exports rectangular selection
        app.cursor = (0, 0);
        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        let tmp_rect = std::env::temp_dir().join("vitab_ex_rect.tsv");
        for c in format!("w {}", tmp_rect.display()).chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            std::fs::read_to_string(&tmp_rect).unwrap(),
            "a\tb\n1\t2\n4\t5\n"
        );
        let _ = std::fs::remove_file(&tmp_rect);

        // VisualLine '<,'>w exports selected rows x all visible cols
        app.cursor = (1, 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('V'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        let tmp_line = std::env::temp_dir().join("vitab_ex_vline.tsv");
        for c in format!("w {}", tmp_line.display()).chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            std::fs::read_to_string(&tmp_line).unwrap(),
            "a\tb\tc\n4\t5\t6\n7\t8\t9\n"
        );
        let _ = std::fs::remove_file(&tmp_line);

        // Bookmarked :mw export
        app.cursor = (0, 0);
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        app.cursor = (2, 0);
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        let tmp_mw = std::env::temp_dir().join("vitab_ex_mw.tsv");
        execute_ex_command(&mut app, &format!("mw {}", tmp_mw.display())).unwrap();
        assert_eq!(
            std::fs::read_to_string(&tmp_mw).unwrap(),
            "a\tb\tc\n1\t2\t3\n7\t8\t9\n"
        );
        let _ = std::fs::remove_file(&tmp_mw);
    }

    #[test]
    fn saveas_enables_subsequent_w_and_wq() {
        let t = make_table(b"a\tb\n1\t2\n");
        let mut app = App::new(t, Some("orig.tsv".into()), None);
        let tmp = std::env::temp_dir().join("vitab_ex_saveas.tsv");
        let _ = std::fs::remove_file(&tmp);

        execute_ex_command(&mut app, &format!("saveas {}", tmp.display())).unwrap();
        assert_eq!(app.save_target.as_deref(), Some(tmp.as_path()));
        assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "a\tb\n1\t2\n");

        execute_ex_command(&mut app, "w").unwrap();
        assert_eq!(execute_ex_command(&mut app, "wq").unwrap(), AppAction::Quit);
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn filter_cut_sort_transpose_set_cli_and_row_jump() {
        let t = make_table(b"gene\tmaf\tchrom\nTP53\t0.5\t17\nMTOR\t0.1\t1\nBRAF\t0.3\t7\n");
        let mut app = App::new(t, None, None);

        // Bare number jumps to visible row (1-based)
        execute_ex_command(&mut app, "3").unwrap();
        assert_eq!(app.cursor.0, 2);

        // :filter / :f
        execute_ex_command(&mut app, "f $maf >= 0.3").unwrap();
        assert_eq!(app.view().row_indices.len(), 2);

        // :sort / :sort!
        execute_ex_command(&mut app, "sort maf:n").unwrap();
        assert_eq!(app.visible_cell(0, 0), "BRAF");
        execute_ex_command(&mut app, "sort! maf:n").unwrap();
        assert_eq!(app.visible_cell(0, 0), "TP53");

        // :cut / :c
        execute_ex_command(&mut app, "c chrom,gene").unwrap();
        assert_eq!(app.visible_dims().1, 2);
        assert_eq!(app.visible_cell(0, 0), "17");

        // :transpose / :T
        execute_ex_command(&mut app, "T").unwrap();
        assert!(app.view().transposed);
        execute_ex_command(&mut app, "transpose").unwrap();
        assert!(!app.view().transposed);

        // :unpin
        execute_ex_command(&mut app, "pin 1").unwrap();
        assert_eq!(app.view().pinned_cols, 1);
        execute_ex_command(&mut app, "unpin").unwrap();
        assert_eq!(app.view().pinned_cols, 0);

        // :set number / nonumber / wrap / nowrap
        execute_ex_command(&mut app, "set nonumber").unwrap();
        assert!(!app.show_line_numbers);
        execute_ex_command(&mut app, "set number").unwrap();
        assert!(app.show_line_numbers);
        execute_ex_command(&mut app, "set wrap").unwrap();
        assert!(app.view().wrap);
        execute_ex_command(&mut app, "set nowrap").unwrap();
        assert!(!app.view().wrap);

        // :cli with stdin (source_path = None) sets stdin note & OSC52 payload
        execute_ex_command(&mut app, "cli").unwrap();
        let msg = app.status_msg.as_deref().unwrap();
        assert!(msg.contains("vitab -"));
        assert!(msg.to_lowercase().contains("stdin"));
        assert_eq!(encode_osc52("hello"), "\x1b]52;c;aGVsbG8=\x07");

        // Modal-opening commands with no args
        execute_ex_command(&mut app, "stat").unwrap();
        assert!(matches!(app.mode, Mode::SummaryModal(_)));
        execute_ex_command(&mut app, "filter").unwrap();
        assert!(matches!(app.mode, Mode::FilterModal(_)));
        execute_ex_command(&mut app, "cut").unwrap();
        assert!(matches!(app.mode, Mode::CutModal(_)));
    }

    #[test]
    fn every_listed_ex_spelling_has_context_and_help() {
        let app = App::new(make_table(b"id\tlabel\n1\talpha\n"), None, None);
        for spec in COMMANDS {
            for spelling in std::iter::once(spec.name).chain(spec.aliases.iter().copied()) {
                let draft = match spelling {
                    "g/pat/" => "g/".into(),
                    "v/pat/" => "v/".into(),
                    _ => format!("{spelling} "),
                };
                let palette = build_ex_arg_palette(&app, &draft, draft.len())
                    .unwrap_or_else(|| panic!("No help for :{draft}"));
                assert!(!palette.syntax_hint.trim().is_empty(), "{draft}");
                if matches!(
                    spec.name,
                    "clear"
                        | "clean"
                        | "header"
                        | "nohlsearch"
                        | "diffonly"
                        | "diffdetail"
                        | "diffcolumns"
                        | "diffmeta"
                        | "cmp"
                        | "transpose"
                        | "cli"
                        | "help"
                        | "q"
                        | "q!"
                        | "qa"
                        | "qa!"
                ) {
                    assert!(palette.candidates.is_empty(), "{draft}");
                }
            }
        }
        for (draft, message) in [
            ("1,2mw ", "not supported"),
            ("1,2diffsplit ", "not supported"),
            ("diffsplit! ", "does not accept !"),
            ("sam flag ", "Open a SAM table"),
            ("1,2vcf filter ", "does not accept"),
            ("quit! ", "Discard"),
        ] {
            let palette = build_ex_arg_palette(&app, draft, draft.len()).unwrap();
            assert!(
                palette.syntax_hint.contains(message),
                "{draft}: {palette:?}"
            );
            assert!(palette.candidates.is_empty());
        }
    }

    #[test]
    fn space_after_substitute_flags_ends_completion_without_changing_the_command() {
        let data = format!("type\n{}", "exon exon\n".repeat(10));
        let mut app = App::new(make_table(data.as_bytes()), None, None);
        let draft = "1,10s/exon//c";
        app.command_history.push(format!("{draft} g"));
        for ch in format!(":{draft}").chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let Mode::Command(cmd) = &app.mode else { panic!() };
        assert_eq!(compute_ghost_suggestion_for_app(&app, cmd).unwrap().suffix, "g");

        for code in [KeyCode::Char(' '), KeyCode::Tab, KeyCode::Right] {
            app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
            let Mode::Command(cmd) = &app.mode else { panic!() };
            assert_eq!(cmd.input, format!("{draft} "));
            assert!(compute_ghost_suggestion_for_app(&app, cmd).is_none());
            assert!(live_palette(&app, &cmd.input, cmd.cursor).unwrap().candidates.is_empty());
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Substitute(_)));
        app.handle_key(KeyEvent::new(KeyCode::Char('a'), KeyModifiers::NONE));
        assert_eq!(app.table.cell(0, 0), " exon");
        assert_eq!(app.table.cell(9, 0), " exon");
    }

    #[test]
    fn middle_completion_preserves_replacement_flags_and_rejects_unrelated_path_suffixes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("output.txt"), "id\n1\n").unwrap();
        let mut app = App::new(make_table(b"id\tlabel\n1\talpha\n"), None, None);
        app.cursor.1 = 1;
        let mut cmd = CommandState {
            input: "s/ala/beta/g".into(),
            cursor: "s/al".len(),
            ..Default::default()
        };
        complete_command_input_for_app(&app, &mut cmd, false);
        assert_eq!(cmd.input, "s/alpha/beta/g");

        let head = format!("in @{}/ou", dir.path().display());
        let draft = format!("{head}.csv:$id");
        let palette = build_ex_arg_palette(&app, &draft, head.len()).unwrap();
        assert!(palette.candidates.is_empty());
    }

    fn completion_table_for_command(input: &str, default: &App) -> Option<App> {
        use crate::table::BioFormat;
        let (format, text) = if input.starts_with("bed ") {
            (BioFormat::Bed, "chr1\t1\t3\n")
        } else if input.starts_with("sam ") {
            (BioFormat::Sam, "@SQ\tSN:chr1\tLN:100\nr1\t0\tchr1\t1\t60\t1M\t*\t0\t0\tA\tF\n")
        } else if input.starts_with("vcf ") {
            (BioFormat::Vcf, include_str!("../../tests/fixtures/vcf-filter.vcf"))
        } else {
            return None;
        };
        let t = DataTable::from_reader_with_format(text.as_bytes(), false, default.load_opts, format).unwrap();
        Some(App::new(t, None, None))
    }

    #[test]
    fn context_completions_respect_flags_roles_and_history() {
        let mut app = App::new(make_table(b"id\tlabel\n1\tx\n2\ty\n"), None, None);
        for (input, expect) in [
            ("vertical d", "vertical diffsplit "),
            ("diffsplit --key $", "diffsplit --key $1"),
            ("w -d se", "w -d semicolon"),
            ("1,2vi ", "1,2vi +1"),
            ("sam flag !du", "sam flag !duplicate"),
            ("bed extend 2 --g", "bed extend 2 --genome "),
            (r"s/\(a\)/\", r"s/\(a\)/\1"),
            ("s/a/b/g", "s/a/b/gc"),
        ] {
            let native = completion_table_for_command(input, &app);
            let pal = build_ex_arg_palette(native.as_ref().unwrap_or(&app), input, input.len()).unwrap();
            assert!(
                pal.candidates.iter().any(|c| c.full_input == expect),
                "{input}: {pal:?}"
            );
        }
        let dir = tempfile::tempdir().unwrap();
        let draft = format!("w {}/new.tx", dir.path().display());
        app.command_history.push(format!("{draft}wrong"));
        app.mode = Mode::Command(CommandState {
            input: draft.clone(),
            cursor: draft.len(),
            ..Default::default()
        });
        let before = app.mode.clone();
        app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Help(_)));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.mode, before);
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(&app.mode,Mode::Command(c) if c.input==format!("{draft}t")));
        assert!(!dir.path().join("new.txt").exists());
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("new.txt")).unwrap(),
            "id\tlabel\n1\tx\n2\ty\n"
        );
    }

    #[test]
    fn complete_paths_at_cursor_and_keep_diff_options() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().display();
        let mut app = App::new(make_table(b"id\tlabel\n1\tx\n"), None, None);
        for file in ["output.txt", "other table.tsv"] {
            std::fs::write(dir.path().join(file), "id\tlabel\n1\ty\n").unwrap();
        }
        for (draft, expected) in [
            ("w ROOT/ou|.txt", "w ROOT/output.txt"),
            ("w ROOT/ou|tput.txt", "w ROOT/output.txt"),
            ("w -d ',' ROOT/new.tx|", "w -d ',' ROOT/new.txt"),
            (
                "diffsplit ROOT/oth| --key id",
                "diffsplit \"ROOT/other table.tsv\" --key id",
            ),
            (
                "vert diffsplit \"ROOT/oth| table.tsv\" --key id",
                "vert diffsplit \"ROOT/other table.tsv\" --key id",
            ),
            (
                "horizontal diffsplit --key i| ROOT/output.txt",
                "horizontal diffsplit --key id ROOT/output.txt",
            ),
            (
                "diffsplit ROOT/output.txt --columns n|",
                "diffsplit ROOT/output.txt --columns name",
            ),
            (
                "bed check --genome ROOT/ou|",
                "bed check --genome ROOT/output.txt",
            ),
            ("sam write ROOT/new.s|", "sam write ROOT/new.sam"),
            ("in @ROOT/ou|.txt:$id", "in @ROOT/output.txt:$id"),
            (
                "in @\"ROOT/oth| table.tsv\":$id",
                "in @\"ROOT/other table.tsv\":$id",
            ),
            ("saveas ROOT/new.tx|", "saveas ROOT/new.txt"),
            ("wq ROOT/new.tsv.|", "wq ROOT/new.tsv.gz"),
            ("tomd ROOT/new.m|", "tomd ROOT/new.md"),
            (
                "bed extend 10 --genome ROOT/ou|",
                "bed extend 10 --genome ROOT/output.txt",
            ),
            ("vcf write! ROOT/new.v|", "vcf write! ROOT/new.vcf"),
        ] {
            let draft = draft.replace("ROOT", &root.to_string());
            let cursor = draft.find('|').unwrap();
            let mut native = completion_table_for_command(&draft, &app);
            let app = native.as_mut().unwrap_or(&mut app);
            app.mode = Mode::Command(CommandState {
                input: draft.replace('|', ""),
                cursor,
                ..Default::default()
            });
            app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
            let Mode::Command(cmd) = &app.mode else {
                panic!("Tab executed {draft}")
            };
            assert_eq!(
                cmd.input,
                expected.replace("ROOT", &root.to_string()),
                "{draft}"
            );
            assert!(cmd.input.is_char_boundary(cmd.cursor));
        }
    }

    #[test]
    fn command_mode_tab_completion_and_ctrl_f_escalation() {
        let t = make_table(b"a\tb\n1\t2\n");
        let mut app = App::new(t, None, None);

        // :tr<Tab> completes to transpose and executes on Enter
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        if let Mode::Command(ref cmd) = app.mode {
            assert_eq!(cmd.input, "transpose");
        } else {
            panic!("expected Command mode");
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(app.view().transposed);

        // :cut + Ctrl+f opens CutModal
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        for c in "cut".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert!(matches!(app.mode, Mode::CutModal(_)));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // :c + Ctrl+f opens CutModal
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        assert!(matches!(app.mode, Mode::CutModal(_)));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // :cut -f a + Ctrl+f opens CutModal with pre-filled spec_input in editing_spec mode
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        for c in "cut -f a".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        match app.mode {
            Mode::CutModal(ref cut) => {
                assert!(cut.editing_spec);
                assert_eq!(cut.spec_input, "-f a");
            }
            _ => panic!("expected CutModal"),
        }
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // :f $a == 1 + Ctrl+f opens FilterModal with draft
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        for c in "f $a == 1".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
        match app.mode {
            Mode::FilterModal(ref fm) => {
                assert_eq!(fm.initial_draft.as_deref(), Some("$a == 1"));
            }
            _ => panic!("expected FilterModal"),
        }
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // Path completion in :w <dir/prefix><Tab>
        let comp_dir = std::env::temp_dir().join("vitab_ex_comp_dir");
        let _ = std::fs::remove_dir_all(&comp_dir);
        std::fs::create_dir_all(&comp_dir).unwrap();
        let target_file = comp_dir.join("unique_output.tsv");
        std::fs::write(&target_file, "").unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        for c in format!("w {}/unique_", comp_dir.display()).chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        if let Mode::Command(ref cmd) = app.mode {
            assert_eq!(cmd.input, format!("w {}", target_file.display()));
        } else {
            panic!("expected Command mode");
        }
        let _ = std::fs::remove_dir_all(&comp_dir);
    }

    #[test]
    fn force_write_and_default_column_sort() {
        let tmp = std::env::temp_dir().join("vitab_ex_force_write.tsv");
        std::fs::write(&tmp, "a\tb\n2\tx\n1\ty\n").unwrap();
        let t = make_table(b"a\tb\n2\tx\n1\ty\n");
        let mut app = App::new(t, Some(tmp.clone()), None);

        // Sort current column (col 0) ascending then descending with no args
        execute_ex_command(&mut app, "sort").unwrap();
        assert_eq!(app.visible_cell(0, 0), "1");
        execute_ex_command(&mut app, "sort!").unwrap();
        assert_eq!(app.visible_cell(0, 0), "2");

        // Bare :w fails, :w! overwrites source_path
        assert!(execute_ex_command(&mut app, "w").is_err());
        execute_ex_command(&mut app, "w!").unwrap();
        assert_eq!(std::fs::read_to_string(&tmp).unwrap(), "a\tb\n2\tx\n1\ty\n");
        let _ = std::fs::remove_file(&tmp);
    }

    #[test]
    fn full_write_preserves_metadata_and_ranges_still_export_the_table() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("input.tsv");
        let input = b"## run\n\n# batch, demo\nid\tcount\nA\t2\nB\t1\n";
        std::fs::write(&source, input).unwrap();
        let mut app = App::new(make_table(input), Some(source.clone()), None);
        execute_ex_command(&mut app, "filter $id == \"A\"").unwrap();

        let tsv = temp.path().join("out.tsv");
        execute_ex_command(&mut app, &format!("w {}", tsv.display())).unwrap();
        assert_eq!(std::fs::read(&tsv).unwrap(), b"## run\n\n# batch, demo\nid\tcount\nA\t2\n");
        assert_eq!(std::fs::read(&source).unwrap(), input);

        let gzip = temp.path().join("out.csv.gz");
        execute_ex_command(&mut app, &format!("saveas {}", gzip.display())).unwrap();
        execute_ex_command(&mut app, "w").unwrap();
        let csv = LoadOptions { delimiter: b',', ..LoadOptions::default() };
        let reopened = DataTable::from_path(&gzip, csv).unwrap();
        assert_eq!(reopened.meta_lines(), &["## run", "## # batch, demo"]);
        assert_eq!(reopened.headers().unwrap(), &["id", "count"]);
        assert_eq!(reopened.num_rows(), 1);
        assert_eq!(reopened.cell(0, 0), "A");

        let range = temp.path().join("range.tsv");
        execute_ex_command(&mut app, &format!("1,1w {}", range.display())).unwrap();
        assert_eq!(std::fs::read(range).unwrap(), b"id\tcount\nA\t2\n");
    }

    #[test]
    fn write_flags_and_save_targets_keep_the_selected_delimiter() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.csv");
        let bytes = b"## demo\nid;score\nA;2\nB;3\n";
        let opts = LoadOptions { delimiter: b';', ..LoadOptions::default() };
        std::fs::write(&source, bytes).unwrap();
        let table = DataTable::from_path(&source, opts).unwrap();
        let mut app = App::new(table, Some(source.clone()), None);
        execute_ex_command(&mut app, "w!").unwrap();
        let marked = b"## demo\n\"id\";score\nA;2\nB;3\n";
        assert_eq!(std::fs::read(&source).unwrap(), marked);

        let csv = temp.path().join("copy.csv");
        execute_ex_command(&mut app, &format!("w {}", csv.display())).unwrap();
        assert_eq!(std::fs::read(&csv).unwrap(), b"## demo\nid,score\nA,2\nB,3\n");

        let target = temp.path().join("my report.csv");
        execute_ex_command(&mut app, &format!("saveas -d ';' \"{}\"", target.display())).unwrap();
        execute_ex_command(&mut app, "w").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), marked);

        let other = temp.path().join("tab.txt");
        execute_ex_command(&mut app, &format!("w -t \"{}\"", other.display())).unwrap();
        assert_eq!(std::fs::read(&other).unwrap(), b"## demo\nid\tscore\nA\t2\nB\t3\n");
        execute_ex_command(&mut app, "w").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), marked);

        execute_ex_command(&mut app, r"w -d '\t'").unwrap();
        let marked_tab = b"## demo\n\"id\"\tscore\nA\t2\nB\t3\n";
        assert_eq!(std::fs::read(&target).unwrap(), marked_tab);
        execute_ex_command(&mut app, "w").unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), marked_tab);
        assert!(execute_ex_command(&mut app, "w -t -d '|'").is_err());
        assert!(execute_ex_command(&mut app, &format!("w -t {}/file.md", temp.path().display())).is_err());
        assert!(!temp.path().join("file.md").exists());

        let command = format!("w -d '\\t' {}/pending.", temp.path().display());
        let palette = build_ex_arg_palette(&app, &command, command.len()).unwrap();
        assert!(palette.title.contains("semicolon → Tab"));
        assert!(palette.candidates.iter().any(|c| {
            c.full_input.starts_with(r"w -d '\t' ") && c.full_input.ends_with("pending.tsv")
        }));
    }

    #[test]
    fn restored_wide_cell_can_become_metadata_before_an_insert() {
        use crate::tui::row_roles::RowRole;

        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("saved.tsv");
        let input = b"report\tversion\tnote\nbuild\tv1\told\nid\tname\n1\talpha\n";
        let mut app = App::new(make_table(input), None, None);
        app.cursor.1 = 2;
        app.paste_input("new");
        execute_ex_command(&mut app, &format!("saveas {}", out.display())).unwrap();
        app.paste_input("old");
        app.apply_row_role(2, RowRole::Header).unwrap();
        assert_eq!(app.table.num_cols(), 2);
        app.insert_editor_row(1, 0, "2".into()).unwrap();
        assert_eq!(execute_ex_command(&mut app, "wq").unwrap(), AppAction::Quit);
        let saved = DataTable::from_path(&out, LoadOptions::default()).unwrap();
        assert_eq!(saved.meta_lines(), ["## report\tversion\tnote", "## build\tv1\told"]);
        assert_eq!(saved.row_cells(0), ["1", "alpha"]);
        assert_eq!(saved.row_cells(1), ["2", ""]);
    }

    #[test]
    fn force_write_preserves_rows_reclassified_as_metadata() {
        use crate::tui::row_roles::RowRole;

        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("input.tsv");
        let input = b"report\tversion 3\nid\tcount\nA\t2\n";
        std::fs::write(&source, input).unwrap();
        let mut app = App::new(make_table(input), Some(source.clone()), None);
        app.apply_row_role(1, RowRole::Header).unwrap();
        execute_ex_command(&mut app, "w!").unwrap();

        let reopened = DataTable::from_path(&source, LoadOptions::default()).unwrap();
        assert_eq!(reopened.meta_lines(), &["## report\tversion 3"]);
        assert_eq!(reopened.headers().unwrap(), &["id", "count"]);
        assert_eq!(reopened.num_rows(), 1);
        assert_eq!(reopened.cell(0, 0), "A");
    }

    #[test]
    fn writes_headerless_metadata_with_empty_first_record_or_no_visible_rows() {
        let temp = tempfile::tempdir().unwrap();
        let opts = LoadOptions { has_header: false, ..LoadOptions::default() };
        let table = DataTable::from_reader(&b"## run\n\"\"\nA\n"[..], false, opts).unwrap();
        let mut app = App::new(table, None, None);
        let out = temp.path().join("out.tsv");
        execute_ex_command(&mut app, &format!("saveas {}", out.display())).unwrap();
        let reopened = DataTable::from_path(&out, opts).unwrap();
        assert_eq!(reopened.meta_lines(), &["## run"]);
        assert_eq!(reopened.num_rows(), 2);
        assert_eq!(reopened.cell(0, 0), "");

        execute_ex_command(&mut app, "filter $1 == \"missing\"").unwrap();
        assert!(execute_ex_command(&mut app, "w").is_err());
        execute_ex_command(&mut app, "w!").unwrap();
        let reopened = DataTable::from_path(&out, opts).unwrap();
        assert_eq!(reopened.meta_lines(), &["## run"]);
        assert_eq!(reopened.num_rows(), 0);
    }

    #[test]
    fn cli_command_emits_load_opts_flags_for_stdin_csv_no_header_and_no_quote() {
        let opts = LoadOptions {
            delimiter: b',',
            has_header: false,
            quote: None,
        };
        let t = DataTable::from_reader(b"1,2\n3,4\n".as_slice(), false, opts).unwrap();
        let mut app = App::new(t, None, None);

        execute_ex_command(&mut app, "cli").unwrap();
        let yanked = app.last_yanked.as_deref().unwrap();
        assert_eq!(yanked, "vitab - -H -d , --no-quote");
    }

    #[test]
    fn tab_completion_supports_cut_sort_and_filter_dollar_columns() {
        let t = make_table(b"chrom\tpos\tmaf\tmax_som_maf\n1\t10\t0.5\t0.6\n");
        let mut app = App::new(t, None, None);

        let run_tab = |app: &mut App, typed: &str| -> String {
            app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
            for c in typed.chars() {
                app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
            }
            app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
            let out = match app.mode {
                Mode::Command(ref cmd) => cmd.input.clone(),
                _ => panic!("expected Command mode"),
            };
            app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
            out
        };

        assert_eq!(run_tab(&mut app, "cut chrom,ma"), "cut chrom,maf");
        assert_eq!(run_tab(&mut app, "cut -f chrom,ma"), "cut -f chrom,maf");
        assert_eq!(run_tab(&mut app, "cut -f "), "cut -f chrom");
        assert_eq!(run_tab(&mut app, "c -ma"), "c -maf");
        assert_eq!(run_tab(&mut app, "c -f -ma"), "c -f -maf");
        assert_eq!(run_tab(&mut app, "sort ma"), "sort maf");
        assert_eq!(run_tab(&mut app, "sort! chrom,ma"), "sort! chrom,maf");
        assert_eq!(run_tab(&mut app, "sort -k1,1 ma"), "sort -k1,1 maf");
        assert_eq!(run_tab(&mut app, "filter $ma"), "filter $maf");
        assert_eq!(
            run_tab(&mut app, "f $chrom == 1 && $ma"),
            "f $chrom == 1 && $maf"
        );
        // Tokens not starting with `$` in :filter remain untouched
        assert_eq!(run_tab(&mut app, "filter maf"), "filter maf");
    }

    #[test]
    fn set_colwidth_clear_help_and_cut_dash_f_open_ended_range() {
        let t = make_table(b"c1\tc2\tc3\tc4\tc5\tc6\tc7\tc8\n1\t2\t3\t4\t5\t6\t7\t8\n9\t2\t3\t4\t5\t6\t7\t8\n");
        let mut app = App::new(t, None, None);

        // :set colwidth=16 and :set cw=200 (clamped 6..=120)
        assert_eq!(app.max_col_width, 24);
        execute_ex_command(&mut app, "set colwidth=16").unwrap();
        assert_eq!(app.max_col_width, 16);
        execute_ex_command(&mut app, "set cw=200").unwrap();
        assert_eq!(app.max_col_width, 120);
        execute_ex_command(&mut app, "set cw=2").unwrap();
        assert_eq!(app.max_col_width, 6);

        // :clear / :nf / :nofilter / :unfilter clear all filters and are undoable with u
        app.apply_filter_expr("$c1 == 1".into()).unwrap();
        assert_eq!(app.view().row_indices.len(), 1);
        execute_ex_command(&mut app, "clear").unwrap();
        assert_eq!(app.view().filter_rules.len(), 0);
        assert_eq!(app.view().row_indices.len(), 2);
        assert_eq!(
            app.status_msg.as_deref(),
            Some("Cleared all filters (u to undo)")
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(app.view().row_indices.len(), 1);
        execute_ex_command(&mut app, "nf").unwrap();
        assert_eq!(app.view().row_indices.len(), 2);

        // :h and :help open Mode::Help
        execute_ex_command(&mut app, "h").unwrap();
        assert!(matches!(app.mode, Mode::Help(_)));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal));
        execute_ex_command(&mut app, "help").unwrap();
        assert!(matches!(app.mode, Mode::Help(_)));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // :cut -f 3,5,2,7- selects [2, 4, 1, 6, 7]
        execute_ex_command(&mut app, "cut -f 3,5,2,7-").unwrap();
        assert_eq!(app.view().col_order, vec![2, 4, 1, 6, 7]);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(app.view().col_order, vec![0, 1, 2, 3, 4, 5, 6, 7]);
    }

    #[test]
    fn ex_in_notin_and_clean_signal_commands() {
        let dir = std::env::temp_dir().join("vitab_ex_in_clean_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let panel = dir.join("panel.tsv");
        std::fs::write(&panel, "idx\tgene\n1\tTP53\n2\tEGFR\n").unwrap();

        let t = make_table(
            b"gene\tchrom\tall_na\tconst_col\n\
              TP53\t17\tNA\tPASS\n\
              EGFR\t7\t\tPASS\n\
              MTOR\t1\tnull\tPASS\n\
              BRAF\tX\tNA\tPASS\n",
        );
        let mut app = App::new(t, None, None);

        // Command palette recognizes :in, :notin, :clean, :signal
        assert!(match_commands("in").iter().any(|c| c.name == "in"));
        assert!(match_commands("notin").iter().any(|c| c.name == "notin"));
        assert!(match_commands("signal").iter().any(|c| c.name == "clean"));

        // :in with comma-separated values on cursor col 0 (gene)
        execute_ex_command(&mut app, "in TP53,EGFR,MTOR").unwrap();
        assert_eq!(app.view().row_indices.len(), 3);
        assert_eq!(app.view().filter_rules[0].expr, "$gene in (\"TP53\", \"EGFR\", \"MTOR\")");
        // Poppable with Esc
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.view().row_indices.len(), 4);

        // :in with whitespace-separated values on col 1 (chrom)
        app.cursor = (0, 1);
        execute_ex_command(&mut app, "in 1 7 X").unwrap();
        assert_eq!(app.view().row_indices.len(), 3);
        assert_eq!(app.view().filter_rules[0].expr, "$chrom in (\"1\", \"7\", \"X\")");
        // Undoable with u
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(app.view().row_indices.len(), 4);

        // :notin with @file:$col on col 0 (gene)
        app.cursor = (0, 0);
        execute_ex_command(&mut app, &format!("notin @{}:$gene", panel.display())).unwrap();
        assert_eq!(app.view().row_indices.as_ref(), &[2, 3]);
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert_eq!(app.view().row_indices.len(), 4);

        // :in @<Tab> path completion
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        for c in format!("in @{}/pan", dir.display()).chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        if let Mode::Command(ref cmd) = app.mode {
            assert_eq!(cmd.input, format!("in @{}:$", panel.display()));
        } else {
            panic!("expected Command mode");
        }
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // :clean hides ONLY the 1 all-NA column (keeps constant col 3); u restores; :signal alias works
        execute_ex_command(&mut app, "clean").unwrap();
        assert_eq!(app.view().col_order, vec![0, 1, 3]);
        assert!(
            app.status_msg
                .as_deref()
                .is_some_and(|s| s.contains("hid 1 empty/NA col") && s.contains("u to undo")),
            "got: {:?}",
            app.status_msg
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(app.view().col_order, vec![0, 1, 2, 3]);
        execute_ex_command(&mut app, "signal").unwrap();
        assert_eq!(app.view().col_order, vec![0, 1, 3]);

        // Duplicate column $N safety guard when :clean would drop referenced all-NA duplicate col
        let dup_t = make_table(b"dup\tdup\tkeep\nNA\tNA\t1\nNA\tNA\t2\n");
        let mut dup_app = App::new(dup_t, None, None);
        dup_app.apply_filter_expr("is_na($2)".into()).unwrap();
        assert!(execute_ex_command(&mut dup_app, "clean").is_err());
        assert_eq!(dup_app.view().col_order, vec![0, 1, 2]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ex_set_bar_semantic_light_dark_and_cmp_group_tomd_commands() {
        let dir = std::env::temp_dir().join("vitab_ex_wave_b_test");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let md_path = dir.join("out.md");

        let t = make_table(
            b"gene\tchrom\tmaf\tcnt\n\
              TP53\t17\t0.5\t10\n\
              TP53\t17\t0.8\t20\n\
              EGFR\t7\t0.2\t5\n\
              MTOR\t1\t0.1\t3\n",
        );
        let mut app = App::new(t, None, None);

        // Command completion recognizes :group, :cmp, :tomd
        assert!(match_commands("group").iter().any(|c| c.name == "group"));
        assert!(match_commands("cmp").iter().any(|c| c.name == "cmp"));
        assert!(match_commands("compare").iter().any(|c| c.name == "cmp"));
        assert!(match_commands("tomd").iter().any(|c| c.name == "tomd"));

        // :set bar / nobar / bar!, semantic / nosemantic / semantic!, light / dark / theme=light / theme=dark
        assert!(!app.show_bars);
        assert!(app.semantic_colors);
        assert!(!app.light_theme);

        execute_ex_command(&mut app, "set bar").unwrap();
        assert!(app.show_bars);
        execute_ex_command(&mut app, "set nobar").unwrap();
        assert!(!app.show_bars);
        execute_ex_command(&mut app, "set bar!").unwrap();
        assert!(app.show_bars);

        execute_ex_command(&mut app, "set nosemantic").unwrap();
        assert!(!app.semantic_colors);
        execute_ex_command(&mut app, "set semantic!").unwrap();
        assert!(app.semantic_colors);

        execute_ex_command(&mut app, "set light").unwrap();
        assert!(app.light_theme);
        execute_ex_command(&mut app, "set dark").unwrap();
        assert!(!app.light_theme);
        execute_ex_command(&mut app, "set theme=light nobar").unwrap();
        assert!(app.light_theme);
        assert!(!app.show_bars);
        execute_ex_command(&mut app, "set theme=dark").unwrap();
        assert!(!app.light_theme);

        // :cmp errors cleanly when < 2 rows are bookmarked; works when 2+ rows are bookmarked
        assert!(execute_ex_command(&mut app, "cmp").is_err());
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char(' '), KeyModifiers::NONE));
        execute_ex_command(&mut app, "compare").unwrap();
        assert!(matches!(app.mode, Mode::RowCompare(ref cmp) if cmp.phys_rows == vec![0, 2]));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal));

        // :group bare uses cursor col 0 (gene), :group gene maf:max,cnt:sum computes aggs & Enter drills down
        app.cursor = (0, 0);
        execute_ex_command(&mut app, "group").unwrap();
        assert!(matches!(app.mode, Mode::GroupModal(ref g) if g.summary.group_col == 0 && g.summary.rows.len() == 3));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        execute_ex_command(&mut app, "group gene maf:max,cnt:sum").unwrap();
        match app.mode {
            Mode::GroupModal(ref g) => {
                assert_eq!(g.summary.agg_headers, vec!["maf:max", "cnt:sum"]);
                assert_eq!(g.summary.rows[0].key, "TP53");
                assert_eq!(g.summary.rows[0].count, 2);
                assert_eq!(g.summary.rows[0].aggs, vec![Some(0.8), Some(30.0)]);
            }
            _ => panic!("expected GroupModal"),
        }
        // Enter drills down to TP53 (2 rows), Esc pops filter, u can restore/undo cleanly
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1]);
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.view().row_indices.len(), 4);
        assert!(matches!(app.mode, Mode::GroupModal(ref g) if g.summary.rows[g.cursor].key == "TP53"));
        app.handle_key(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
        assert_eq!(app.mode, Mode::Normal);

        // :tomd full visible, :1,2tomd, :'<,'>tomd (VisualBlock), and :tomd <file>
        execute_ex_command(&mut app, "tomd").unwrap();
        assert_eq!(
            app.status_msg.as_deref(),
            Some("Copied Markdown table (4 rows) to clipboard")
        );
        let full_md = app.last_yanked.as_deref().unwrap();
        assert!(full_md.starts_with("| gene"));
        assert!(full_md.contains("| TP53"));
        assert!(full_md.contains("| MTOR"));

        execute_ex_command(&mut app, "1,2tomd").unwrap();
        assert_eq!(
            app.status_msg.as_deref(),
            Some("Copied Markdown table (2 rows) to clipboard")
        );
        let slice_md = app.last_yanked.as_deref().unwrap();
        assert!(slice_md.contains("| TP53"));
        assert!(!slice_md.contains("| EGFR"));

        // Visual block select rows 1..=2, cols 0..=1 then :'<,'>tomd
        app.cursor = (1, 0);
        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        for c in "tomd".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let vis_md = app.last_yanked.as_deref().unwrap();
        assert_eq!(
            vis_md,
            "| gene | chrom |\n|------|------:|\n| TP53 |    17 |\n| EGFR |     7 |\n"
        );

        execute_ex_command(&mut app, &format!("tomd {}", md_path.display())).unwrap();
        let disk_md = std::fs::read_to_string(&md_path).unwrap();
        assert_eq!(disk_md, app.last_yanked.as_deref().unwrap());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn dollar_expr_shorthand_filters_while_bare_dollar_jumps_and_cut_v_inverts() {
        let t = make_table(b"chrom\tgene\tmaf\tnote\n1\tTP53\t0.02\tgermline\n7\tEGFR\t0.30\tsomatic\n17\tDDX11L1\t0.50\tsomatic\n");
        let mut app = App::new(t, None, None);

        // Bare :$ still jumps to the last row (index 2)
        execute_ex_command(&mut app, "$").unwrap();
        assert_eq!(app.cursor.0, 2);

        // :$maf > 0.05 shorthand dispatches as :filter $maf > 0.05
        execute_ex_command(&mut app, "$maf > 0.05").unwrap();
        assert_eq!(app.view().row_indices.as_ref(), &[1, 2]);
        assert_eq!(app.view().filter_rules[0].expr, "$maf > 0.05");

        // :$NF ~ /somatic/ filters on the last visible column
        execute_ex_command(&mut app, "$NF ~ /somatic/").unwrap();
        assert_eq!(app.view().row_indices.as_ref(), &[1, 2]);

        // :cut -v -f 1,2 excludes cols 1 and 2, keeping maf & note
        execute_ex_command(&mut app, "cut -v -f 1,2").unwrap();
        assert_eq!(app.view().col_order, vec![2, 3]);

        // Undo restores all 4 columns, then :cut -f --complement 1,2 works identically
        app.history.undo(&mut app.table);
        assert_eq!(app.view().col_order, vec![0, 1, 2, 3]);
        execute_ex_command(&mut app, "cut -f --complement 1,2").unwrap();
        assert_eq!(app.view().col_order, vec![2, 3]);
    }

    #[test]
    fn unpack_star_completion_discovers_visible_keys_beyond_the_preview_sample() {
        let mut data = String::from("meta\tattributes\tgroup\n");
        for _ in 0..200 {
            data.push_str("attributes=red\tID=A\tkeep\n");
        }
        data.push_str("attributes=blue\tID=B;Late=found\tkeep\n");
        data.push_str("attributes=green\tID=C;Hidden=1\tdrop\n");
        let mut app = App::new(make_table(data.as_bytes()), None, None);
        execute_ex_command(&mut app, "filter $group == keep").unwrap();
        for ch in ":unpack attributes:".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(&app.mode, Mode::Command(c) if c.input == "unpack attributes:*"));
        assert_eq!(app.table.extra_col_count(), 0);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, [0, 3, 4, 2]);
        assert_eq!(app.table.col_name(4), Some("Late"));
        assert_eq!(app.table.cell(200, 4), "found");
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(app.table.extra_col_count(), 0);
        assert_eq!(app.visible_dims(), (201, 3));
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(app.table.cell(200, 4), "found");
        execute_ex_command(&mut app, "unpack +attributes:*").unwrap();
        assert_eq!(app.table.extra_col_count(), 2);
    }

    #[test]
    fn unpack_star_rejects_mixed_and_partial_keys_without_affecting_the_table() {
        let mut app = App::new(make_table(b"id\tattrs\nA\tID=a;Name=A\n"), None, None);
        for args in ["attrs:*,ID", "attrs:*,", "attrs:*,*", "attrs:ID,*", "attrs:N*", "attrs:* ID", ":* ID", "attrs *"] {
            assert!(execute_ex_command(&mut app, &format!("unpack {args}")).is_err(), "{args}");
            assert_eq!(app.table.extra_col_count(), 0);
            assert!(!app.history.can_undo());
        }
        let input = "unpack +attrs:ID,";
        let palette = build_ex_arg_palette(&app, input, input.len()).unwrap();
        assert!(palette.candidates.iter().all(|c| c.label != "*"));
    }

    #[test]
    fn unpack_rollback_keeps_header_undo_and_hidden_rename_save_guard() {
        let input = b"id\tattr\nA\tDP=11\nB\tDP=12\n";
        for strip in [false, true] {
            let mut app = App::new(make_table(input), None, None);
            if strip {
                app.delete_front_matter_and_rows(false, true, None);
            } else {
                app.commit_header_rename(1, "id".into()).unwrap();
            }
            // Only the low-level call sees this positional sort. The Ex
            // command freezes sorting before it changes the projection.
            let mut view = app.view().clone();
            view.set_sort(&app.table, Some(crate::ops::parse_sort_spec(&["2".into()]).unwrap())).unwrap();
            let step = app.history.step_position();
            assert!(crate::ops::apply_unpack(&mut app.table, &view, 1, None, false).is_err());
            assert_eq!(app.history.step_position(), step);
            if !strip {
                execute_ex_command(&mut app, "cut 1").unwrap();
                let dir = tempfile::tempdir().unwrap();
                let out = dir.path().join("missing.tsv");
                assert!(execute_ex_command(&mut app, &format!("wq {}", out.display())).is_err());
                assert!(!out.exists());
                app.traverse_history(false);
            }
            app.traverse_history(false);
            assert_eq!(app.table.col_name(0), Some("id"));
            assert_eq!(app.table.col_name(1), Some("attr"));
        }
        let mut app = App::new(make_table(input), None, None);
        for ch in "kddls".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        execute_ex_command(&mut app, "unpack $2:DP").unwrap();
        assert_eq!(app.table.cell(0, 2), "11");
        app.traverse_history(false);
        app.traverse_history(false);
        assert!(app.table.headers().is_none());
        app.traverse_history(false);
        assert_eq!(app.table.col_name(1), Some("attr"));
    }

    #[test]
    fn marked_unpack_suspends_disabled_parent_only_when_fields_are_added() {
        for (command, creates) in [
            ("unpack +attr:k", false),
            ("unpack +attr:k,z", true),
            ("addcol label = 1", true),
        ] {
            let mut app = App::new(make_table(b"id\tattr\nA\tk=1;z=B\nB\tk=2;z=A\n"), None, None);
            execute_ex_command(&mut app, "unpack +attr:k").unwrap();
            execute_ex_command(&mut app, "filter $NF == 1").unwrap();
            for code in [KeyCode::Char('F'), KeyCode::Char(' '), KeyCode::Enter] {
                app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
            }
            assert!(!app.view().filter_rules[0].enabled);
            app.history.update_bookmarks(|marks| { marks.insert(0); });
            app.open_marked_rows().unwrap();
            execute_ex_command(&mut app, command).unwrap();
            assert!(app.pop_filter_or_drilldown());
            assert_eq!(app.view().suspended_filters.get(0).is_some(), creates, "{command}");
            assert_eq!(app.view().row_indices.as_ref(), &[0, 1]);
        }
    }

    #[test]
    fn marked_unpack_checks_new_keys_before_mutating_parent_or_history() {
        let input = b"id\tNF\tattr\nfirst\t1\tk=1;z=B\nsecond\t2\tk=2;z=A\n";
        for command in ["filter $NF ~ /k=1/", "filter $0 ~ /k=1/", "filter $* ~ /k=1/", "sort $NF"] {
            let mut app = App::new(make_table(input), None, None);
            execute_ex_command(&mut app, command).unwrap();
            let parent = app.view().clone();
            app.history.update_bookmarks(|marks| { marks.insert(0); });
            app.open_marked_rows().unwrap();
            let before = app.view().clone();
            let step = app.history.step_position();
            for unpack in ["unpack +attr:z", "kv +attr:*"] {
                let error = execute_ex_command(&mut app, unpack).unwrap_err();
                assert!(error.contains("fixed column"), "{command}: {error}");
                assert_eq!(app.view(), &before);
                assert_eq!(app.table.num_cols(), 3);
                assert_eq!(app.history.step_position(), step);
            }
            assert!(app.pop_filter_or_drilldown());
            assert_eq!(app.view().row_indices, parent.row_indices);
            assert_eq!(app.view().sort_spec, parent.sort_spec);
            assert_eq!(app.view().filter_rules, parent.filter_rules);
        }
        let mut app = App::new(make_table(input), None, None);
        execute_ex_command(&mut app, r#"filter ${NF} == 1 && $id != "$NF" && $id !~ /\$NF/"#).unwrap();
        app.history.update_bookmarks(|marks| { marks.insert(0); });
        app.open_marked_rows().unwrap();
        execute_ex_command(&mut app, "unpack +attr:k").unwrap();
        assert!(app.pop_filter_or_drilldown());
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
        assert_eq!(app.table.cell(1, 3), "2");
        execute_ex_command(&mut app, "sort $NF").unwrap();
        app.open_marked_rows().unwrap();
        let before = app.view().clone();
        assert!(execute_ex_command(&mut app, "unpack +attr:k,z").is_err());
        assert_eq!(app.view(), &before);
        assert_eq!(app.table.num_cols(), 4);
        execute_ex_command(&mut app, "unpack +attr:k").unwrap();
        assert_eq!(app.table.num_cols(), 4);
        assert!(app.pop_filter_or_drilldown());
        assert_eq!(app.view().col_order, [0, 1, 2, 3]);
    }

    #[test]
    fn ex_unpack_kv_keep_undo_and_tab_key_completion() {
        let t = make_table(
            b"seqid\ttype\tattributes\n\
              chr1\tgene\tID=g1;Name=TP53;gbkey=Gene\n\
              chr1\texon\tID=e1;Name=TP53;gbkey=Exon\n",
        );
        let mut app = App::new(t, None, None);
        app.cursor = (0, 2); // on `attributes`

        // Tab completion for `:unpack gb` -> `:unpack gbkey`
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        for c in "unpack gb".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        if let crate::tui::Mode::Command(ref cmd) = app.mode {
            assert_eq!(cmd.input, "unpack gbkey");
        } else {
            panic!("expected Command mode");
        }

        // Comma-separated completion: `,Na` -> `,Name`
        for c in ",Na".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        if let crate::tui::Mode::Command(ref cmd) = app.mode {
            assert_eq!(cmd.input, "unpack gbkey,Name");
        } else {
            panic!("expected Command mode");
        }
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // Execute `:unpack --keep ID,Name`
        execute_ex_command(&mut app, "unpack --keep ID,Name").unwrap();
        assert_eq!(app.view().col_order.len(), 5);
        assert!(app.status_msg.as_deref().unwrap().contains("Unpacked 2 keys from attributes"));
        assert_eq!(app.table.cell(0, app.view().col_order[3]), "g1");
        assert_eq!(app.table.cell(0, app.view().col_order[4]), "TP53");

        // Undo `u` restores original 3-column order
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(app.view().col_order, vec![0, 1, 2]);

        // `:kv $3 gbkey` unpacks column 3 hiding source
        app.cursor = (0, 0);
        execute_ex_command(&mut app, "kv $3 gbkey").unwrap();
        assert_eq!(app.view().col_order.len(), 3);
        assert!(!app.view().col_order.contains(&2));
        assert_eq!(app.table.cell(1, app.view().col_order[2]), "Exon");
    }

    #[test]
    fn cut_complement_zero_cols_rejected_and_bare_flag_completion_safe() {
        let t = make_table(b"chrom\tpos\tmaf\nchr1\t100\t0.1\n");
        let mut app = App::new(t, None, None);

        // Excluding all columns via :cut -v must fail cleanly and not push a 0-col view
        let err = execute_ex_command(&mut app, "cut -v -f 1-3").unwrap_err();
        assert!(err.contains("Select at least one visible column"), "err: {err}");
        assert_eq!(app.view().col_order, vec![0, 1, 2]);

        // Bare :cut -v and :cut -f return a clear missing-spec error
        assert!(execute_ex_command(&mut app, "cut -v").is_err());
        assert!(execute_ex_command(&mut app, "cut -f").is_err());

        // Bare flag completion adds a trailing space rather than gluing or mangling
        for flag in ["--complement", "-v", "-f"] {
            let mut spec = flag.to_string();
            let mut cur = spec.len();
            complete_cut_spec_input(&mut spec, &mut cur, &app.table, app.view());
            assert_eq!(spec, format!("{flag} "));
            assert_eq!(cur, spec.len());
        }

        // :$set does not show :set in command palette
        assert!(match_commands_for_input("$set").is_empty());
    }

    #[test]
    fn unpack_cli_export_and_headerless_undo_preserve_headers() {
        // 1. :unpack -> :cli reproduces --unpack without spurious --cut
        let t = make_table(
            b"chrom\tattributes\n\
              chr1\tID=g1;Name=TP53\n",
        );
        let mut app = App::new(t, Some(PathBuf::from("in.tsv")), None);
        app.cursor = (0, 1);
        execute_ex_command(&mut app, "unpack ID,Name").unwrap();
        execute_ex_command(&mut app, "cli").unwrap();
        let cli_cmd = app.last_yanked.as_deref().unwrap();
        assert!(cli_cmd.contains("--unpack attributes:ID,Name"), "got: {cli_cmd}");
        assert!(!cli_cmd.contains("--cut"), "spurious --cut in: {cli_cmd}");

        // 2. :unpack --keep -> :cli reproduces --unpack '+attributes:ID' without spurious --cut
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        execute_ex_command(&mut app, "unpack --keep ID").unwrap();
        execute_ex_command(&mut app, "cli").unwrap();
        let cli_keep = app.last_yanked.as_deref().unwrap();
        assert!(cli_keep.contains("--unpack '+attributes:ID'"), "got: {cli_keep}");
        assert!(!cli_keep.contains("--cut"), "spurious --cut in: {cli_keep}");

        // 3. Headerless -H :unpack -> u undo preserves table.headers().is_none() and writes no header
        let nh = DataTable::from_reader(
            b"chr1\tID=g1;Name=TP53\n".as_slice(),
            false,
            crate::table::LoadOptions {
                delimiter: b'\t',
                has_header: false,
                quote: None,
            },
        )
        .unwrap();
        let mut nh_app = App::new(nh, Some(PathBuf::from("nh.tsv")), None);
        nh_app.cursor = (0, 1);
        execute_ex_command(&mut nh_app, "unpack ID").unwrap();
        assert!(nh_app.table.headers().is_none());
        nh_app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert!(nh_app.table.headers().is_none());
        let mut out = Vec::new();
        crate::writer::write_delimited(
            &mut out,
            &nh_app.table,
            nh_app.view(),
            ExportScope::AllVisible,
            b'\t',
        )
        .unwrap();
        assert_eq!(String::from_utf8(out).unwrap(), "chr1\tID=g1;Name=TP53\n");
    }

    #[test]
    fn tab_and_backtab_cycle_through_ex_argument_candidates() {
        let t = make_table(
            b"gene\tmaf\tattributes\nTP53\t0.1\tID=g1;Name=TP53;Tag=x\nMTOR\t0.8\tID=g2;Name=MTOR;Tag=y\n",
        );
        let mut app = App::new(t, None, None);
        app.cursor = (0, 2); // on `attributes`

        let send_str = |app: &mut App, s: &str| {
            for ch in s.chars() {
                app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
            }
        };
        let cmd_input = |app: &App| match &app.mode {
            Mode::Command(c) => c.input.clone(),
            other => panic!("expected Command mode, got {other:?}"),
        };

        // 1. `:unpack ` cycles through discovered KV keys: ID -> Name -> Tag -> (BackTab) Name
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        send_str(&mut app, "unpack ");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(cmd_input(&app), "unpack ID");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(cmd_input(&app), "unpack Name");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(cmd_input(&app), "unpack Tag");
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(cmd_input(&app), "unpack Name");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 2. `:sort ` cycles through columns: gene -> maf -> attributes -> (BackTab) maf
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        send_str(&mut app, "sort ");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(cmd_input(&app), "sort gene");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(cmd_input(&app), "sort maf");
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(cmd_input(&app), "sort gene");
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 3. `:filter $` cycles through column refs and resets when edited
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        send_str(&mut app, "filter $");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(cmd_input(&app), "filter $gene");
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(cmd_input(&app), "filter $maf");
        app.handle_key(KeyEvent::new(KeyCode::BackTab, KeyModifiers::SHIFT));
        assert_eq!(cmd_input(&app), "filter $gene");
    }

    #[test]
    fn headerless_unpacked_col_uses_unique_name_for_eq_filter_and_allows_hiding() {
        let t = DataTable::from_reader(
            b"chr1\tID=g1;Name=TP53\nchr2\tID=g2;Name=MTOR\n".as_slice(),
            false,
            LoadOptions {
                has_header: false,
                ..LoadOptions::default()
            },
        )
        .unwrap();
        let mut app = App::new(t, None, None);
        app.cursor = (0, 1);

        // `:unpack` on `-H` table creates uniquely named `ID` and `Name` columns.
        execute_ex_command(&mut app, "unpack").unwrap();
        assert_eq!(app.view().col_order.len(), 3); // [0 (unnamed), 2 (ID), 3 (Name)]

        // Move to unpacked `Name` column and press `=` to filter by exact value.
        app.cursor = (0, 2);
        app.handle_key(KeyEvent::new(KeyCode::Char('='), KeyModifiers::NONE));
        assert_eq!(app.view().row_indices.len(), 1);
        assert_eq!(app.view().filter_rules.len(), 1);
        assert!(
            app.view().filter_rules[0].expr.starts_with("$Name =="),
            "expected named ref $Name, got: {}",
            app.view().filter_rules[0].expr
        );

        // Hiding the unpacked `Name` column (`-`) succeeds without HiddenNoHeaderCol.
        app.handle_key(KeyEvent::new(KeyCode::Char('-'), KeyModifiers::NONE));
        assert_eq!(app.view().col_order.len(), 2);
        assert_eq!(app.view().row_indices.len(), 1);
    }

    #[test]
    fn cut_flags_prefix_does_not_double_strip_f_and_unpack_flushes_prior_ops() {
        assert_eq!(split_cut_flags_prefix("-f -f1"), ("-f ", false, "-f1"));
        assert_eq!(split_cut_flags_prefix("-f1"), ("-f", false, "1"));
        assert_eq!(split_cut_flags_prefix("-v -f -f1"), ("-v -f ", true, "-f1"));
        assert_eq!(split_cut_flags_prefix("-f -v -f1"), ("-f -v ", true, "-f1"));

        let t = make_table(
            b"gene\tmaf\tattributes\nTP53\t0.8\tID=g1;Name=TP53\nMTOR\t0.2\tID=g2;Name=MTOR\nEGFR\t0.9\tID=g3;Name=EGFR\n",
        );
        let mut app = App::new(t, Some("in.tsv".into()), None);

        // Apply :cut, :filter (including $NF), and :sort before :unpack.
        execute_ex_command(&mut app, "cut gene,attributes").unwrap();
        execute_ex_command(&mut app, "filter $NF =~ \"ID=g[13]\"").unwrap();
        execute_ex_command(&mut app, "sort gene").unwrap();
        assert_eq!(app.view().row_indices.len(), 2);

        // Now :unpack $attributes: prior cut/filter/sort must flush into cli_prefix_ops
        // before --unpack, and $NF filter must NOT re-evaluate on the new last column!
        execute_ex_command(&mut app, "unpack $attributes ID,Name").unwrap();
        assert_eq!(app.view().row_indices.len(), 2);
        assert!(app.view().filter_rules.is_empty());
        assert!(app.view().sort_spec.is_none());

        let cmd = crate::cli::format_cli_command_with_opts(
            Some("in.tsv"),
            Some(app.load_opts),
            &app.table,
            app.view(),
        );
        let cut_pos = cmd.find("--cut -f gene,attributes").expect("missing --cut");
        let filter_pos = cmd.find("--filter").expect("missing --filter");
        let sort_pos = cmd.find("--sort gene").expect("missing --sort");
        let unpack_pos = cmd
            .find("--unpack attributes:ID,Name")
            .expect("missing --unpack");
        assert!(
            cut_pos < filter_pos && filter_pos < sort_pos && sort_pos < unpack_pos,
            "expected cut < filter < sort < unpack in: {cmd}"
        );
        // No duplicate --filter or --sort after --unpack.
        assert_eq!(cmd.matches("--filter").count(), 1, "got: {cmd}");
        assert_eq!(cmd.matches("--sort").count(), 1, "got: {cmd}");

        // Pressing `u` restores the pre-unpack frame with its filter_rules and sort_spec intact.
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(app.view().filter_rules.len(), 1);
        assert!(app.view().sort_spec.is_some());
    }

    #[test]
    fn unpack_completion_braces_nf_numeric_and_special_column_names() {
        let t = make_table(b"NF\t1\ta{b}\tattributes\nx\ty\tID=2;Name=BRCA1\tID=1;Name=TP53\n");
        let mut app = App::new(t, None, None);
        let pal = build_ex_arg_palette(&app, "unpack $", "unpack $".len()).unwrap();
        let cands: Vec<&str> = pal
            .candidates
            .iter()
            .filter_map(|c| c.full_input.strip_prefix("unpack "))
            .collect();
        assert!(cands.contains(&"${NF}") && cands.contains(&"${1}") && cands.contains(&"$attributes"), "got: {cands:?}");
        let brace_ref = r"${a{b\}}";
        assert_eq!(format_unpack_col_target("a{b}", false, true), brace_ref);
        assert!(cands.contains(&brace_ref), "got: {cands:?}");
        assert_eq!(
            resolve_dollar_col_token(brace_ref, &app.table, &app.view().col_order).unwrap(),
            2
        );
        // Resolving `${NF}` targets physical col 0 (literally named "NF"), not last col 3.
        assert_eq!(
            resolve_dollar_col_token("${NF}", &app.table, &app.view().col_order).unwrap(),
            0
        );
        // Unbraced `$NF` still targets the last visible column (col 3).
        assert_eq!(
            resolve_dollar_col_token("$NF", &app.table, &app.view().col_order).unwrap(),
            3
        );
        execute_ex_command(&mut app, &format!("unpack +{brace_ref}:Name")).unwrap();
        assert_eq!(app.table.cell(0, 4), "BRCA1");
    }

    #[test]
    fn unpack_undo_redo_syncs_extra_cols_without_ghost_leaks() {
        let t = make_table(
            b"chrom\tattributes\n\
              chr1\tID=g1;Name=TP53\n\
              chr2\tID=g2;Name=MTOR\n",
        );
        let mut app = App::new(t, None, None);
        app.cursor = (0, 1);

        // 1. :unpack ID creates extra col 2 named "ID"
        execute_ex_command(&mut app, "unpack ID").unwrap();
        assert_eq!(app.table.num_cols(), 3);
        assert_eq!(app.table.col_name(2), Some("ID"));
        assert_eq!(app.view().col_order, vec![0, 2]);

        // 2. Undo (`u`) reverts table.num_cols() to base (2) and eliminates ghost "ID" everywhere
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(app.table.num_cols(), 2);
        assert_eq!(app.table.headers(), Some(&["chrom".into(), "attributes".into()][..]));
        assert_eq!(app.view().col_order, vec![0, 1]);

        // complete_columns must NOT leak "ID"
        let comps = crate::tui::complete_columns("", &app.table, app.view());
        assert!(
            comps.iter().all(|c| !c.display_label.contains("ID")),
            "complete_columns leaked ghost ID: {comps:?}"
        );

        // CutModal must NOT leak "ID"
        app.open_cut_modal();
        if let crate::tui::Mode::CutModal(ref cm) = app.mode {
            assert_eq!(cm.chip_candidates.len(), 2);
            assert!(
                cm.chip_candidates
                    .iter()
                    .all(|c| !c.display_label.contains("ID"))
            );
        } else {
            panic!("expected CutModal");
        }
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // RowDetail must NOT leak "ID"
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        if let crate::tui::Mode::RowDetail(ref rd) = app.mode {
            assert_eq!(rd.fields.len(), 2);
            assert!(rd.fields.iter().all(|f| f.name != "ID"));
        } else {
            panic!("expected RowDetail");
        }
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 3. Ctrl+r Redo restores "ID" cleanly
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(app.table.num_cols(), 3);
        assert_eq!(app.table.col_name(2), Some("ID"));
        assert_eq!(app.view().col_order, vec![0, 2]);
        assert_eq!(app.table.cell(0, 2), "g1");

        // 4. Undo again and re-run `:unpack ID,Name` -> cleanly named "ID" and "Name" (NO "attributes.ID")
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(app.table.num_cols(), 2);
        app.cursor = (0, 1);
        execute_ex_command(&mut app, "unpack ID,Name").unwrap();
        assert_eq!(app.table.num_cols(), 4);
        assert_eq!(app.table.col_name(2), Some("ID"));
        assert_eq!(app.table.col_name(3), Some("Name"));
        assert_eq!(app.table.cell(1, 2), "g2");
        assert_eq!(app.table.cell(1, 3), "MTOR");
    }

    #[test]
    fn unpack_braced_whitespace_col_completion_execution_and_hidden_dup_cli() {
        let t = make_table(
            b"chrom\tmy col\tattributes\n\
              chr1\tID=g1;Name=TP53\tID=a1;Name=EGFR\n",
        );
        let mut app = App::new(t, None, None);

        // `:unpack ${attr<Tab>` completes to `$attributes`
        let cands_attr: Vec<String> = build_ex_arg_palette(&app, "unpack ${attr", "unpack ${attr".len())
            .unwrap()
            .candidates
            .into_iter()
            .map(|c| c.full_input)
            .collect();
        assert_eq!(cands_attr, vec!["unpack $attributes"]);

        // `:unpack ${my c<Tab>` completes to `${my col}` (braced due to whitespace)
        let cands_ws: Vec<String> = build_ex_arg_palette(&app, "unpack ${my c", "unpack ${my c".len())
            .unwrap()
            .candidates
            .into_iter()
            .map(|c| c.full_input)
            .collect();
        assert_eq!(cands_ws, vec!["unpack ${my col}"]);

        // Key completion after `${my col} ` resolves the whitespace column
        let key_cands: Vec<String> = build_ex_arg_palette(&app, "unpack ${my col} N", "unpack ${my col} N".len())
            .unwrap()
            .candidates
            .into_iter()
            .map(|c| c.full_input)
            .collect();
        assert_eq!(key_cands, vec!["unpack ${my col} Name"]);

        // `:unpack ${my col} ID` executes without splitting on the space inside `${my col}`
        execute_ex_command(&mut app, "unpack ${my col} ID").unwrap();
        assert_eq!(app.table.num_cols(), 4);
        assert_eq!(app.table.col_name(3), Some("ID"));
        assert_eq!(app.table.cell(0, 3), "g1");

        // Hidden duplicate column whose name resolves back to `phys_col` emits ColRef::Name in `:cli`
        let dup = make_table(
            b"chrom\tinfo\tinfo\n\
              chr1\tID=first\tID=second\n",
        );
        let mut dup_app = App::new(dup, Some("dup.tsv".into()), None);
        // Hide both `info` columns so resolve_col_by_name("info", &[0]) == Some(1)
        execute_ex_command(&mut dup_app, "cut chrom").unwrap();
        execute_ex_command(&mut dup_app, "unpack $info ID").unwrap();
        execute_ex_command(&mut dup_app, "cli").unwrap();
        let cli_cmd = dup_app.last_yanked.as_deref().unwrap();
        assert!(
            cli_cmd.contains("--unpack info:ID"),
            "expected named --unpack info:ID, got: {cli_cmd}"
        );
    }

    #[test]
    fn global_grep_g_and_v_commands_filter_whole_row() {
        let t = make_table(
            b"gene\tstatus\n\
              EGFR\tPASS\n\
              TP53\tFAIL\n\
              egfr_mut\tPASS\n",
        );
        let mut app = App::new(t, None, None);

        // :g/egfr/ (lowercase -> smart-case case-insensitive)
        execute_ex_command(&mut app, "g/egfr/").unwrap();
        assert_eq!(&*app.view().row_indices, &[0, 2]);
        assert_eq!(app.view().filter_rules[0].expr, "$0 ~ /egfr/i");

        // Undo, test :g/EGFR/i (explicit /i flag overrides uppercase)
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        execute_ex_command(&mut app, "g/EGFR/i").unwrap();
        assert_eq!(&*app.view().row_indices, &[0, 2]);
        assert_eq!(app.view().filter_rules[0].expr, "$0 ~ /EGFR/i");

        // Undo, test :v/PASS/ (exclude uppercase literal)
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        execute_ex_command(&mut app, "v/PASS/").unwrap();
        assert_eq!(&*app.view().row_indices, &[1]);
        assert_eq!(app.view().filter_rules[0].expr, "\"PASS\" not in $0");

        // Undo, test :v/fail without trailing slash
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        execute_ex_command(&mut app, "v/fail").unwrap();
        assert_eq!(&*app.view().row_indices, &[0, 2]);

        // Palette includes g/pat/ and v/pat/
        assert!(match_commands("g/").iter().any(|c| c.name == "g/pat/"));
        assert!(match_commands("v/").iter().any(|c| c.name == "v/pat/"));
    }

    #[test]
    fn write_existing_file_overwrite_guard_and_bare_sort_numeric_autodetect() {
        let existing = std::env::temp_dir().join("vitab_ex_existing_guard.tsv");
        let fresh = std::env::temp_dir().join("vitab_ex_fresh_guard.tsv");
        let _ = std::fs::remove_file(&existing);
        let _ = std::fs::remove_file(&fresh);
        std::fs::write(&existing, "sentinel\n").unwrap();

        let t = make_table(b"name\tval\na\t100\nb\t2\nc\t10\n");
        let mut app = App::new(t, None, None);

        // Bare :sort on numeric col `val` auto-detects numeric ordering (2, 10, 100)
        app.cursor.1 = 1;
        execute_ex_command(&mut app, "sort").unwrap();
        assert_eq!(app.visible_cell(0, 1), "2");
        assert_eq!(app.visible_cell(1, 1), "10");
        assert_eq!(app.visible_cell(2, 1), "100");
        assert!(app.view().sort_spec.as_ref().unwrap()[0].numeric);

        // `:w <existing>` refuses without `!`
        let err = execute_ex_command(&mut app, &format!("w {}", existing.display())).unwrap_err();
        assert!(err.contains("File exists:") && err.contains(":w!"));
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "sentinel\n");

        // `:w! <existing>` overwrites cleanly
        execute_ex_command(&mut app, &format!("w! {}", existing.display())).unwrap();
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "name\tval\nb\t2\nc\t10\na\t100\n"
        );

        // `:saveas <fresh>` creates new file, and subsequent `:w <fresh>` succeeds because save_target matches
        execute_ex_command(&mut app, &format!("saveas {}", fresh.display())).unwrap();
        execute_ex_command(&mut app, &format!("w {}", fresh.display())).unwrap();

        let _ = std::fs::remove_file(&existing);
        let _ = std::fs::remove_file(&fresh);
    }

    #[test]
    fn ex_group_sum_accumulates_in_visible_row_order() {
        use std::fmt::Write as _;

        let mut data = String::from("group\tvalue\torder\n");
        for order in (0..8192).rev() {
            let value = match order {
                0 => "1e16",
                1..4096 => "0",
                4096 => "-1e16",
                _ => "1",
            };
            writeln!(data, "g\t{value}\t{order}").unwrap();
        }
        let mut app = App::new(make_table(data.as_bytes()), None, None);
        execute_ex_command(&mut app, "sort order:n").unwrap();
        execute_ex_command(&mut app, "group group value:sum").unwrap();

        let Mode::GroupModal(group) = &app.mode else {
            panic!("expected the group summary");
        };
        assert_eq!(group.summary.rows[0].count, 8192);
        assert_eq!(group.summary.rows[0].aggs, [Some(4095.0)]);
    }

    #[test]
    fn wave_g_group_agg_fn_completion_and_range_palette_filtering() {
        let t = make_table(b"gene\tmaf\tscore\nTP53\t0.1\t10\nMTOR\t0.5\t20\n");
        let app = App::new(t, None, None);

        // `:group gene maf:` Tab completion suggests mean, median, min, max, sum
        let mut cmd = CommandState {
            input: "group gene maf:".to_string(),
            cursor: "group gene maf:".len(),
            ..CommandState::default()
        };
        complete_command_input_for_app(&app, &mut cmd, false);
        assert_eq!(cmd.input, "group gene maf:mean");
        complete_command_input_for_app(&app, &mut cmd, false);
        assert_eq!(cmd.input, "group gene maf:median");

        // `:group gene maf:su` completes uniquely to `sum`
        let mut cmd2 = CommandState {
            input: "group gene maf:su".to_string(),
            cursor: "group gene maf:su".len(),
            ..CommandState::default()
        };
        complete_command_input_for_app(&app, &mut cmd2, false);
        assert_eq!(cmd2.input, "group gene maf:sum");

        // Range-aware `:'<,'>` palette only shows range-capable commands
        let range_hits: Vec<&str> = match_commands_for_input("'<,'>")
            .into_iter()
            .map(|c| c.name)
            .collect();
        for command in ["vi", "w", "w!", "saveas", "bed", "sam", "vcf", "substitute", "tomd", "tomd!", "wq", "mutate"] {
            assert!(range_hits.contains(&command), "Missing {command} in {range_hits:?}");
        }
        assert_eq!(range_hits.len(), 12);
        let draft = "'<,'>mutate upper($ge";
        let palette = build_ex_arg_palette(&app, draft, draft.len()).unwrap();
        assert!(palette.syntax_hint.contains("preview"));
        assert_eq!(palette.candidates[0].full_input, "'<,'>mutate upper($gene");
    }

    #[cfg(feature = "excel")]
    #[test]
    fn excel_ex_write_guard_and_sheet_switching() {
        use rust_xlsxwriter::Workbook;

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let src_xlsx = dir.join("book.xlsx");

        let mut wb = Workbook::new();
        let ws1 = wb.add_worksheet();
        ws1.set_name("Patients").unwrap();
        ws1.write_string(0, 0, "id").unwrap();
        ws1.write_string(0, 1, "age").unwrap();
        ws1.write_string(1, 0, "001").unwrap();
        ws1.write_number(1, 1, 60.0).unwrap();
        ws1.write_string(2, 0, "002").unwrap();
        ws1.write_number(2, 1, 70.0).unwrap();

        let ws2 = wb.add_worksheet();
        ws2.set_name("Metrics").unwrap();
        ws2.write_string(0, 0, "gene").unwrap();
        ws2.write_string(0, 1, "maf").unwrap();
        ws2.write_string(1, 0, "TP53").unwrap();
        ws2.write_number(1, 1, 0.25).unwrap();
        wb.save(&src_xlsx).unwrap();

        let (table, meta) = crate::excel::load_excel_sheet(&src_xlsx, None, true).unwrap();
        let mut app = App::new(table, Some(src_xlsx.clone()), None);
        app.excel_meta = Some(meta);

        let original = std::fs::read(&src_xlsx).unwrap();
        for cmd in ["w!".to_owned(), format!("saveas! {}", src_xlsx.display())] {
            assert!(execute_ex_command(&mut app, &cmd).unwrap_err().contains("workbook"));
        }
        #[cfg(unix)]
        {
            let alias = dir.join("book-alias.tsv");
            std::os::unix::fs::symlink(&src_xlsx, &alias).unwrap();
            assert!(execute_ex_command(&mut app, &format!("w! {}", alias.display())).is_err());
            assert!(execute_ex_command(&mut app, &format!("tomd! {}", alias.display())).is_err());
        }
        assert_eq!(std::fs::read(&src_xlsx).unwrap(), original);
        assert!(app.save_target.is_none());

        // `:w out.xlsx` refused without `!`
        let out_xlsx = dir.join("out.xlsx");
        let err = execute_ex_command(&mut app, &format!("w {}", out_xlsx.display())).unwrap_err();
        assert!(err.contains("read-only") && err.contains(":w!"));
        assert!(!out_xlsx.exists());

        // `:saveas out.xlsx` refused without `!`
        assert!(execute_ex_command(&mut app, &format!("saveas {}", out_xlsx.display())).is_err());

        // `:w! out.xlsx` succeeds
        execute_ex_command(&mut app, &format!("w! {}", out_xlsx.display())).unwrap();
        assert!(out_xlsx.exists());
        assert!(app.status_msg.as_deref().unwrap().contains("sheet: Patients"));
        let (written_t, _) = crate::excel::load_excel_sheet(&out_xlsx, None, true).unwrap();
        assert_eq!(written_t.num_rows(), 2);
        assert_eq!(written_t.cell(0, 0), "001");

        // `:mw marked.xlsx` refused without `!`, `:mw! marked.xlsx` succeeds
        let mut v = app.view().clone();
        v.bookmarked_rows.insert(1);
        app.push_view(v);
        let marked_xlsx = dir.join("marked.xlsx");
        assert!(execute_ex_command(&mut app, &format!("mw {}", marked_xlsx.display())).is_err());
        execute_ex_command(&mut app, &format!("mw! {}", marked_xlsx.display())).unwrap();
        let (bm_t, _) = crate::excel::load_excel_sheet(&marked_xlsx, None, true).unwrap();
        assert_eq!(bm_t.num_rows(), 1);
        assert_eq!(bm_t.cell(0, 0), "002");

        // `:w out.tsv` succeeds without `!`
        let out_tsv = dir.join("out.tsv");
        execute_ex_command(&mut app, &format!("w {}", out_tsv.display())).unwrap();
        assert!(out_tsv.exists());

        // `:w! out.xls` refused
        let out_xls = dir.join("out.xls");
        let xls_err =
            execute_ex_command(&mut app, &format!("w! {}", out_xls.display())).unwrap_err();
        assert!(xls_err.contains("legacy Excel"));

        // `:sheet <Tab>` completes sheet names
        let mut cmd = CommandState {
            input: "sheet ".to_string(),
            cursor: "sheet ".len(),
            ..CommandState::default()
        };
        complete_command_input_for_app(&app, &mut cmd, false);
        assert_eq!(cmd.input, "sheet Patients");
        complete_command_input_for_app(&app, &mut cmd, false);
        assert_eq!(cmd.input, "sheet Metrics");

        // An unsuccessful switch retains the current view and its save destination.
        let saved = dir.join("saved.tsv");
        execute_ex_command(&mut app, &format!("saveas {}", saved.display())).unwrap();
        execute_ex_command(&mut app, "filter $id == 001").unwrap();
        assert!(execute_ex_command(&mut app, "sheet 2").unwrap_err().contains(":sheet!"));
        assert!(execute_ex_command(&mut app, "sheet! 99").is_err());
        assert_eq!(app.save_target.as_deref(), Some(saved.as_path()));
        assert_eq!(app.review_saved_path.as_deref(), Some(saved.as_path()));
        assert!(app.history.has_unsaved_export());
        execute_ex_command(&mut app, "sheet! 2").unwrap();
        assert_eq!(app.excel_meta.as_ref().unwrap().active_index, 1);
        assert_eq!(app.table.cell(0, 0), "TP53");
        assert!(app.save_target.is_none());
        assert_eq!(app.review_saved_path, app.source_path);
        assert!(!app.history.has_unsaved_export());
        assert!(!app.history.can_undo());

        // Bare `:sheet` opens Mode::SheetPicker
        execute_ex_command(&mut app, "sheet").unwrap();
        assert!(matches!(app.mode, crate::tui::Mode::SheetPicker(_)));
    }

    #[test]
    fn mw_enforces_unified_overwrite_guard_and_supports_bang() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "vitab_ex_mw_guard_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let src = dir.join("source.tsv");
        let existing = dir.join("existing.tsv");
        let fresh_empty = dir.join("empty_bm.tsv");
        std::fs::write(&src, "gene\tval\nTP53\t1\nMTOR\t2\n").unwrap();
        std::fs::write(&existing, "do-not-clobber\n").unwrap();

        let table = DataTable::from_path(&src, LoadOptions::default()).unwrap();
        let mut app = App::new(table, Some(src.clone()), None);

        // Empty bookmarks to a new file preserves header-only output semantics
        execute_ex_command(&mut app, &format!("mw {}", fresh_empty.display())).unwrap();
        assert_eq!(std::fs::read_to_string(&fresh_empty).unwrap(), "gene\tval\n");

        // Bookmark row 1 (MTOR)
        let mut v = app.view().clone();
        v.bookmarked_rows.insert(1);
        app.push_view(v);

        // `:mw <existing>` refused without `!`
        let err = execute_ex_command(&mut app, &format!("mw {}", existing.display())).unwrap_err();
        assert!(err.contains("File exists:"), "unexpected err: {err}");
        assert_eq!(std::fs::read_to_string(&existing).unwrap(), "do-not-clobber\n");

        // `:mw <src>` refused without `!`
        let src_err = execute_ex_command(&mut app, &format!("mw {}", src.display())).unwrap_err();
        assert!(src_err.contains("original input"), "unexpected err: {src_err}");

        // `:mw! <existing>` overwrites cleanly
        execute_ex_command(&mut app, &format!("mw! {}", existing.display())).unwrap();
        assert_eq!(
            std::fs::read_to_string(&existing).unwrap(),
            "gene\tval\nMTOR\t2\n"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn bio_format_refuses_inplace_overwrite_even_with_bang_but_allows_new_tsv() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "vitab_ex_bio_guard_{}_{nanos}",
            std::process::id()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        let vcf_path = dir.join("variants.vcf");
        let vcf_raw = "##fileformat=VCFv4.2\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\nchr1\t100\t.\tA\tG\t99\tPASS\tDP=50\n";
        std::fs::write(&vcf_path, vcf_raw).unwrap();

        let table = DataTable::from_path(&vcf_path, LoadOptions::default()).unwrap();
        let mut app = App::new(table, Some(vcf_path.clone()), None);

        // Bare `:w!`, explicit `:w! <src>`, `:mw! <src>`, `:saveas! <src>` all refused
        for cmd in [
            "w!".to_string(),
            format!("w! {}", vcf_path.display()),
            format!("mw! {}", vcf_path.display()),
            format!("saveas! {}", vcf_path.display()),
        ] {
            let err = execute_ex_command(&mut app, &cmd).unwrap_err();
            assert!(
                err.contains("Refusing in-place overwrite of native GFF/VCF/BED source"),
                "cmd `{cmd}` gave unexpected error: {err}"
            );
        }
        assert_eq!(std::fs::read_to_string(&vcf_path).unwrap(), vcf_raw);

        // Exporting to a new .tsv succeeds cleanly
        let out_tsv = dir.join("variants_export.tsv");
        execute_ex_command(&mut app, &format!("w {}", out_tsv.display())).unwrap();
        let exported = std::fs::read_to_string(&out_tsv).unwrap();
        assert!(exported.starts_with("CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\nchr1\t100\t"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn f01_f11_f12_tomd_protection_transposed_detail_jump_and_cut_roundtrip() {
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vitab_f01_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // F01: `:tomd <source>` must be refused and leave original bytes untouched.
        let src = dir.join("source.tsv");
        let orig = "gene\tval\nA\t1\nB\t2\n";
        std::fs::write(&src, orig).unwrap();
        let table = DataTable::from_path(&src, LoadOptions::default()).unwrap();
        let mut app = App::new(table, Some(src.clone()), None);
        execute_ex_command(&mut app, "filter $gene == \"A\"").unwrap();
        let err = execute_ex_command(&mut app, &format!("tomd {}", src.display())).unwrap_err();
        assert!(err.contains("Refusing to overwrite"), "F01 err: {err}");
        assert_eq!(std::fs::read_to_string(&src).unwrap(), orig);

        // New file succeeds, existing file refused without `!`, allowed with `!`.
        let out_md = dir.join("out.md");
        execute_ex_command(&mut app, &format!("tomd {}", out_md.display())).unwrap();
        assert!(std::fs::read_to_string(&out_md).unwrap().contains("| A"));
        let exists_err = execute_ex_command(&mut app, &format!("tomd {}", out_md.display())).unwrap_err();
        assert!(exists_err.contains("File exists"), "F01 exists err: {exists_err}");
        execute_ex_command(&mut app, &format!("tomd! {}", out_md.display())).unwrap();
        let _ = std::fs::remove_dir_all(&dir);

        // F11: `:cut -f 3 -> :transpose -> Enter -> Enter` jumps to row 0 without "hidden" error.
        let t11 = DataTable::from_reader(b"a\tb\tc\n1\t2\t3\n".as_slice(), false, LoadOptions::default()).unwrap();
        let mut app11 = App::new(t11, None, None);
        execute_ex_command(&mut app11, "cut -f 3").unwrap();
        execute_ex_command(&mut app11, "transpose").unwrap();
        app11.handle_key(KeyEvent::new(KeyCode::Char('l'), KeyModifiers::NONE));
        app11.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app11.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(app11.mode, Mode::Normal),
            "F11 transposed detail jump to visible col c must close detail and jump cleanly"
        );
        assert_eq!(app11.cursor.0, 0);

        // F12: `[0,0,1]` -> C -> Backspace -> Esc -> i -> Enter preserves `[0,0]` (not `[0]`).
        let t12 = DataTable::from_reader(b"a\tb\n1\t2\n".as_slice(), false, LoadOptions::default()).unwrap();
        let mut app12 = App::new(t12, None, None);
        execute_ex_command(&mut app12, "cut -f 1,1,2").unwrap();
        assert_eq!(app12.view().col_order, vec![0, 0, 1]);
        app12.handle_key(KeyEvent::new(KeyCode::Char('C'), KeyModifiers::NONE));
        app12.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)); // [0, 0]
        app12.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // -> Checklist
        app12.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE)); // -> ChipPicker
        app12.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)); // apply
        assert_eq!(
            app12.view().col_order,
            vec![0, 0],
            "F12 INPUT draft via unedited LIST round-trip must preserve duplicate cols [0, 0]"
        );
    }

    #[test]
    fn tui_unpack_unified_plus_col_keys_and_live_arg_palette_completion() {
        let gff = b"seqid\ttype\tattributes\nchr7\tgene\tID=gene-EGFR;gene=EGFR;gene_biotype=protein_coding\nchr2\tgene\tID=gene-ALK;gene=ALK;gene_biotype=protein_coding\n";
        let t = make_table(gff);
        let mut app = App::new(t, None, None);

        // Bug 1A regression: `:unpack +attributes:gene` while cursor is on `attributes` (or `seqid`)
        // MUST keep `attributes` intact AND add populated `gene` column next to it!
        app.cursor = (0, 2); // on `attributes`
        execute_ex_command(&mut app, "unpack +attributes:gene").unwrap();
        assert_eq!(app.visible_dims().1, 4);
        assert_eq!(app.table.col_name(app.view().col_order[2]), Some("attributes"));
        assert_eq!(app.table.col_name(app.view().col_order[3]), Some("gene"));
        assert!(
            app.visible_cell(0, 2).contains("ID=gene-EGFR;gene=EGFR"),
            "attributes must keep full content, got: {}",
            app.visible_cell(0, 2)
        );
        assert_eq!(app.visible_cell(0, 3), "EGFR");
        assert_eq!(app.visible_cell(1, 3), "ALK");

        // Undo and test `:unpack attributes:gene,gene_biotype` (replace source)
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert_eq!(app.visible_dims().1, 3);
        execute_ex_command(&mut app, "unpack attributes:gene,gene_biotype").unwrap();
        assert_eq!(app.visible_dims().1, 4);
        assert_eq!(app.table.col_name(app.view().col_order[2]), Some("gene"));
        assert_eq!(
            app.table.col_name(app.view().col_order[3]),
            Some("gene_biotype")
        );
        assert_eq!(app.visible_cell(0, 2), "EGFR");
        assert_eq!(app.visible_cell(0, 3), "protein_coding");

        // Undo and verify `:unpack +attributes:` rejects missing keys after `:` cleanly
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        let err = execute_ex_command(&mut app, "unpack +attributes:").unwrap_err();
        assert!(err.contains("key name"), "expected clear error, got: {err}");

        // Live ExArgPalette tests:
        // 1. Typing `:unpack +` surfaces KV column `+attributes:` first with KV badge
        let pal_plus = build_ex_arg_palette(&app, "unpack +", "unpack +".len())
            .expect("palette for :unpack +");
        assert!(
            pal_plus
                .candidates
                .first()
                .is_some_and(|c| c.label == "+attributes:" && c.badge.contains("KV")),
            "expected +attributes: [KV] first, got: {:?}",
            pal_plus.candidates
        );

        // 2. Typing `:unpack +attributes:` lists live discovered KV keys with prevalence & samples!
        let pal_keys = build_ex_arg_palette(
            &app,
            "unpack +attributes:",
            "unpack +attributes:".len(),
        )
        .expect("palette for keys");
        assert!(
            pal_keys
                .candidates
                .iter()
                .any(|c| c.label == "gene" && c.detail.contains("EGFR") && c.full_input == "unpack +attributes:gene"),
            "expected live KV key 'gene' with EGFR sample, got: {:?}",
            pal_keys.candidates
        );

        // 3. Typing `:unpack +attributes:ge` generates instant ghost text `ne`!
        let cmd_state = CommandState {
            input: "unpack +attributes:ge".to_string(),
            cursor: "unpack +attributes:ge".len(),
            ..CommandState::default()
        };
        let ghost = compute_ghost_suggestion_for_app(&app, &cmd_state)
            .expect("cached KV key ghost suggestion");
        assert_eq!(ghost.full, "unpack +attributes:gene");
        assert_eq!(ghost.suffix, "ne");

        // 4. Interactive ↑/↓ + Enter inserts selected candidate from ExArgPalette without executing early!
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        for c in "unpack +attributes:g".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(
            matches!(app.mode, Mode::Command(ref c) if c.input == "unpack +attributes:gene"),
            "Down+Enter in arg palette must insert candidate, got: {:?}",
            app.mode
        );
        // Pressing Enter again executes cleanly!
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.visible_dims().1, 4);
        assert_eq!(app.visible_cell(0, 3), "EGFR");

        // 5. `:in ` offers top values of current col; `:sort start:` offers `:n/:r/:nr`; `:filter $seqid ` offers operators
        app.cursor = (0, 0); // seqid
        let pal_in = build_ex_arg_palette(&app, "in ", "in ".len()).expect("palette for :in ");
        assert!(pal_in.candidates.iter().any(|c| c.label == "chr7"));
        let pal_sort = build_ex_arg_palette(&app, "sort seqid:", "sort seqid:".len())
            .expect("palette for :sort col:");
        assert!(pal_sort.candidates.iter().any(|c| c.label == "seqid:nr"));
        let pal_filter_op =
            build_ex_arg_palette(&app, "filter $seqid ", "filter $seqid ".len())
                .expect("palette for :filter $col ");
        assert!(
            pal_filter_op
                .candidates
                .iter()
                .any(|c| c.full_input == "filter $seqid contains @")
        );
    }

    #[test]
    fn tab_replaces_command_token_with_cursor_inside_it() {
        let t = make_table(b"col1\tcol2\nx\ty\n");
        let mut app = App::new(t, None, None);
        app.mode = Mode::Command(CommandState {
            input: "cut col1".to_string(),
            cursor: "cu".len(),
            ..CommandState::default()
        });
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Command(ref cmd)
            if cmd.input == "cut col1" && cmd.cursor == "cut".len()), "{:?}", app.mode);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.view().col_order, [0]);
    }

    #[test]
    fn universal_ex_midline_grep_live_count_filter_rhs_and_edge_fixes() {
        let t = make_table(
            b"seqid\tgene\tscore\tattributes\n\
              chr7\tEGFR\t10\tID=g1;gene=EGFR;biotype=coding\n\
              chr17\tTP53\t25\tID=g2;gene=TP53;biotype=coding\n",
        );
        let mut app = App::new(t, None, None);

        // 1. Mid-line cursor completion preserves trailing expression and places cursor after token!
        let mid_in = "filter $ge == \"EGFR\"";
        let mid_cur = "filter $ge".len();
        let mut cmd = CommandState {
            input: mid_in.to_string(),
            cursor: mid_cur,
            ..CommandState::default()
        };
        complete_command_input_for_app(&app, &mut cmd, false);
        assert_eq!(cmd.input, "filter $gene == \"EGFR\"");
        assert_eq!(cmd.cursor, "filter $gene".len());

        // 2. `:g/EGFR` shows live match preview, `/i` completion, and Enter executes without clobbering to `:g/pat/ `!
        let pal_g = build_ex_arg_palette(&app, "g/EGFR", "g/EGFR".len()).expect("palette for :g/");
        assert!(pal_g.syntax_hint.contains("keeps 1 / 2 rows"));
        assert!(pal_g.candidates.iter().any(|c| c.full_input == "g/EGFR/i"));
        app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
        for c in "g/EGFR".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.len(), 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));

        // 3. `:filter $gene == ` RHS top values, `has_kv($attributes, ` KV keys, combinators, bare `:$`
        let pal_rhs = build_ex_arg_palette(&app, "filter $gene == ", "filter $gene == ".len())
            .expect("RHS value palette");
        assert!(pal_rhs.candidates.iter().any(|c| c.label == "EGFR"));
        let pal_kv = build_ex_arg_palette(
            &app,
            "filter has_kv($attributes, ",
            "filter has_kv($attributes, ".len(),
        )
        .expect("has_kv key palette");
        assert!(pal_kv.candidates.iter().any(|c| c.label == "biotype"));
        let pal_comb = build_ex_arg_palette(
            &app,
            "filter $gene == \"EGFR\" ",
            "filter $gene == \"EGFR\" ".len(),
        )
        .expect("combinator palette");
        assert!(pal_comb.candidates.iter().any(|c| c.full_input.ends_with("&& ")));
        let pal_dollar = build_ex_arg_palette(&app, "$", 1).expect("bare :$ palette");
        assert!(pal_dollar.syntax_hint.contains("last row"));
        assert!(pal_dollar.candidates.iter().any(|c| c.badge == "$gene"));

        // 4. `:cut -v` adds space instead of gluing `-vseqid`; `:group seqid score:mean,se` splits `,` before `:`
        let pal_cut_v = build_ex_arg_palette(&app, "cut -v", "cut -v".len()).expect(":cut -v");
        assert!(
            pal_cut_v
                .candidates
                .iter()
                .any(|c| c.full_input == "cut -v seqid"),
            "got: {:?}",
            pal_cut_v.candidates
        );
        let pal_grp = build_ex_arg_palette(
            &app,
            "group seqid score:mean,se",
            "group seqid score:mean,se".len(),
        )
        .expect(":group after comma");
        assert!(
            pal_grp
                .candidates
                .iter()
                .any(|c| c.full_input == "group seqid score:mean,seqid"),
            "got: {:?}",
            pal_grp.candidates
        );

        // 5. `:set colwidth=` numeric presets, `:unpack -k attributes:ge` keep-source label, `:w out.` extensions
        let pal_cw = build_ex_arg_palette(&app, "set colwidth=", "set colwidth=".len())
            .expect(":set colwidth= presets");
        assert!(pal_cw.candidates.iter().any(|c| c.label == "colwidth=40"));
        let pal_unp_k = build_ex_arg_palette(
            &app,
            "unpack -k attributes:ge",
            "unpack -k attributes:ge".len(),
        )
        .expect(":unpack -k");
        assert!(pal_unp_k.title.contains("keep source"));
        let pal_w_ext = build_ex_arg_palette(&app, "w out.", "w out.".len()).expect(":w out.");
        assert!(pal_w_ext.candidates.iter().any(|c| c.full_input == "w out.tsv"));
        assert_eq!(pal_w_ext.candidates.iter().any(|c| c.full_input == "w out.xlsx"), cfg!(feature = "excel"));
    }

    #[test]
    fn r1_ex_grep_polarity_ranges_clean_qa_unpack_braces_and_combinators() {
        let t = make_table(
            b"my col\tgene\tother\tattributes\nval1\tEGFR\tEGFR\tgene=EGFR;ID=g1\nval2\tTP53\tBRAF\tgene=TP53;ID=g2\n",
        );
        let mut app = App::new(t, None, None);

        // 1. Valid `:g/EGFR` MUST NOT show `(literal fallback)`, invalid `:g/[abc` MUST show it!
        let pal_valid = build_ex_arg_palette(&app, "g/EGFR", "g/EGFR".len()).unwrap();
        assert!(
            !pal_valid.syntax_hint.contains("(literal fallback)"),
            "valid regex falsely marked literal: {}",
            pal_valid.syntax_hint
        );
        let pal_invalid = build_ex_arg_palette(&app, "g/[abc", "g/[abc".len()).unwrap();
        assert!(
            pal_invalid.syntax_hint.contains("(literal fallback)"),
            "invalid regex missing literal fallback tag: {}",
            pal_invalid.syntax_hint
        );

        // 2. Range-prefixed `:1,2g/EGFR` warns Range Not Supported
        let pal_range_g = build_ex_arg_palette(&app, "1,2g/EGFR", "1,2g/EGFR".len()).unwrap();
        assert!(
            pal_range_g.title.contains("Range Not Supported"),
            "got title: {}",
            pal_range_g.title
        );

        // 3. Bare `:2`, `:.`, and `:1,` live drawers are reachable!
        let pal_num = build_ex_arg_palette(&app, "2", 1).expect("bare :2 palette");
        assert!(pal_num.syntax_hint.contains("jump to row 2 / 2"));
        let pal_dot = build_ex_arg_palette(&app, ".", 1).expect("bare :. palette");
        assert!(pal_dot.syntax_hint.contains("Current row (1 / 2)"));
        let pal_partial = build_ex_arg_palette(&app, "1,", 2).expect("partial :1, palette");
        assert!(pal_partial.title.contains("Range End"));

        // 4. `:clean ` describes empty/NA column cleanup (NOT Reset View), and `:qa` executes Quit!
        let pal_clean = build_ex_arg_palette(&app, "clean ", 6).expect(":clean palette");
        assert!(pal_clean.syntax_hint.contains("all-empty / NA"));
        assert_eq!(execute_ex_command(&mut app, "qa").unwrap(), AppAction::Quit);

        // 5. `:unpack +${my col}:` keeps `${my col}` as one brace-aware token!
        let (_, last_tok) = split_last_unpack_token("+${my col}:ge");
        assert_eq!(last_tok, "+${my col}:ge");

        // 6. `:filter $gene == $other ` offers combinators (`&&`/`||`), NOT operators (`==`)!
        let pal_comb = build_ex_arg_palette(
            &app,
            "filter $gene == $other ",
            "filter $gene == $other ".len(),
        )
        .expect("combinator after $col == $col");
        assert!(
            pal_comb.title.contains("Combine Conditions"),
            "expected Combine Conditions, got: {}",
            pal_comb.title
        );

        // 7. R2 fixes: `:in` with multi-byte Unicode whitespace (`\u{3000}`) never panics;
        //    `:g/EGFR/ ` trailing space matches execution; `:unpack +attributes ` keeps target;
        //    `:1,2g/EGFR` Enter returns range error; `:qa` in match_commands!
        let in_uni = "in foo\u{3000}bar";
        let _ = build_ex_arg_palette(&app, in_uni, in_uni.len()).expect("Unicode ws :in");

        let pal_g_ws = build_ex_arg_palette(&app, "g/EGFR/ ", "g/EGFR/ ".len()).unwrap();
        assert!(
            pal_g_ws.syntax_hint.contains("keeps 1 / 2 rows"),
            "trailing space broke :g/ preview: {}",
            pal_g_ws.syntax_hint
        );

        let pal_unp_sp = build_ex_arg_palette(
            &app,
            "unpack +attributes ",
            "unpack +attributes ".len(),
        )
        .unwrap();
        assert!(
            pal_unp_sp.candidates.iter().any(|c| c.label == "gene")
                || pal_unp_sp.title.contains("attributes"),
            "expected +attributes target preserved, got title={} cands={:?}",
            pal_unp_sp.title,
            pal_unp_sp.candidates
        );

        let err_range_g = execute_ex_command(&mut app, "1,2g/EGFR").unwrap_err();
        assert!(
            err_range_g.to_lowercase().contains("range"),
            "expected range error, got: {err_range_g}"
        );
        assert!(match_commands("qa").iter().any(|c| c.name == "qa"));

        // 8. Unpack idempotent reuse + ` · shown` / ` · hidden` live drawer badges!
        execute_ex_command(&mut app, "unpack +attributes:ID").unwrap();
        let pal_shown = build_ex_arg_palette(
            &app,
            "unpack +attributes:",
            "unpack +attributes:".len(),
        )
        .unwrap();
        assert!(
            pal_shown
                .candidates
                .iter()
                .any(|c| c.label == "ID" && c.badge.contains("shown")),
            "expected `shown` badge for unpacked ID, got: {:?}",
            pal_shown.candidates
        );
        execute_ex_command(&mut app, "cut -ID").unwrap();
        let pal_hidden = build_ex_arg_palette(
            &app,
            "unpack +attributes:",
            "unpack +attributes:".len(),
        )
        .unwrap();
        assert!(
            pal_hidden
                .candidates
                .iter()
                .any(|c| c.label == "ID" && c.badge.contains("hidden")),
            "expected `hidden` badge for hidden unpacked ID, got: {:?}",
            pal_hidden.candidates
        );
        execute_ex_command(&mut app, "unpack +attributes:ID").unwrap();
        assert!(
            app.status_msg
                .as_deref()
                .is_some_and(|s| s.contains("Reused 1 unpacked key")),
            "expected reused status message, got: {:?}",
            app.status_msg
        );
    }

    #[test]
    fn unpack_rejects_typos_bad_flags_resolves_bare_targets_and_warns_in_drawer() {
        let raw = "seqid\ttype\tattributes\n\
                   chr7\texon\tID=e1;gene=EGFR\n\
                   chr2\tCDS\tID=c1;gene=ALK;product=ALK_protein\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let mut app = App::new(t, None, None);
        app.cursor = (0, 0); // on `seqid` (non-KV)

        // 1. Typo in `+col` fails with `did you mean`, never creates empty column on cursor col!
        let err_col = execute_ex_command(&mut app, "unpack +atributes").unwrap_err();
        assert!(
            err_col.contains("Unknown column 'atributes'") && err_col.contains("attributes"),
            "got: {err_col}"
        );
        assert_eq!(app.table.extra_col_count(), 0);

        // 2. Unknown flag rejected instead of treated as KV key name!
        let err_flag =
            execute_ex_command(&mut app, "unpack --keep-source attributes:gene").unwrap_err();
        assert!(err_flag.contains("Unknown unpack flag '--keep-source'"), "got: {err_flag}");
        assert_eq!(app.table.extra_col_count(), 0);

        // 3. Misspelled key fails atomically with `did you mean`!
        let err_key = execute_ex_command(&mut app, "unpack +attributes:Gene").unwrap_err();
        assert!(
            err_key.contains("key 'Gene' not found") && err_key.contains("did you mean 'gene'"),
            "got: {err_key}"
        );
        assert_eq!(app.table.extra_col_count(), 0);

        // 4. Live drawer shows immediate 0-match warning with closest suggestion!
        let pal = build_ex_arg_palette(&app, "unpack +attributes:gnee", "unpack +attributes:gnee".len())
            .unwrap();
        assert!(pal.candidates.is_empty());
        assert!(
            pal.syntax_hint.contains("No matching key 'gnee'") && pal.syntax_hint.contains("gene"),
            "got: {}",
            pal.syntax_hint
        );

        // 5. Bare `:unpack attributes gene` from non-KV cursor col `seqid` targets `attributes`!
        execute_ex_command(&mut app, "unpack -k attributes gene").unwrap();
        assert_eq!(app.table.extra_col_count(), 1);
        assert_eq!(app.table.col_name(3), Some("gene"));
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));

        // 6. Filtered view 0-hit (product exists on CDS, filtered to exon) succeeds with gentle note!
        execute_ex_command(&mut app, "filter $type == \"exon\"").unwrap();
        execute_ex_command(&mut app, "unpack +attributes:product").unwrap();
        assert!(
            app.status_msg
                .as_deref()
                .is_some_and(|s| s.contains("0 matches for 'product' in current filtered rows")),
            "got: {:?}",
            app.status_msg
        );
    }

    #[test]
    fn commit2_systemic_ex_modal_writer_and_table_validation() {
        // 1. DataTable rejects delimiter == quote (including -d '"' default quote collision)
        let err_dq = DataTable::from_reader(
            b"a\"b\n1\"2\n".as_slice(),
            false,
            LoadOptions {
                delimiter: b'"',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap_err()
        .to_string();
        assert!(err_dq.contains("cannot both be"), "got: {err_dq}");

        let raw = "gene\tmaf\tmy col\t-log10p\n\
                   EGFR\t0.15\t0/1\t12.4\n\
                   ALK\t0.02\tA/G\t3.1\n\
                   (a)\t0.50\t(b)\t1.0\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let mut app = App::new(t, None, None);

        // 2. `:stat maf` opens SummaryModal for `maf` directly; invalid `:stat foo` errors with hint!
        execute_ex_command(&mut app, "stat maf").unwrap();
        assert!(
            matches!(app.mode, crate::tui::Mode::SummaryModal(ref s) if s.summary.col_label.contains("maf"))
        );
        app.mode = crate::tui::Mode::Normal;
        assert!(
            execute_ex_command(&mut app, "stat mfa")
                .unwrap_err()
                .contains("did you mean 'maf'?")
        );

        // 3. Zero-arg commands reject trailing args; unsupported `!` rejected; unknown cmd suggests!
        assert!(execute_ex_command(&mut app, "clear $gene").is_err());
        assert!(execute_ex_command(&mut app, "q extra").is_err());
        assert!(execute_ex_command(&mut app, "filter! $maf > 0.1").is_err());
        assert!(execute_ex_command(&mut app, "cut! gene").is_err());
        assert!(execute_ex_command(&mut app, "unpack! gene").is_err());
        let err_cmd = execute_ex_command(&mut app, "fliter $maf > 0.1").unwrap_err();
        assert!(err_cmd.contains("did you mean ':filter'?"), "got: {err_cmd}");

        // 4. `:set` typo & invalid theme suggestions
        let err_set = execute_ex_command(&mut app, "set wrpa").unwrap_err();
        assert!(err_set.contains("did you mean 'wrap'?"), "got: {err_set}");
        let err_theme = execute_ex_command(&mut app, "set theme=drak").unwrap_err();
        assert!(err_theme.contains("did you mean 'theme=dark'?"), "got: {err_theme}");

        // 5. `:g/EGFR/d` rejected suggesting `:v/EGFR/`, while `:g/0/1` and `:g/A/G` still work!
        let err_gd = execute_ex_command(&mut app, "g/EGFR/d").unwrap_err();
        assert!(err_gd.contains(":v/EGFR/"), "got: {err_gd}");
        execute_ex_command(&mut app, "g/0/1").unwrap();
        assert_eq!(app.view().row_indices.len(), 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        execute_ex_command(&mut app, "g/A/G").unwrap();
        assert_eq!(app.view().row_indices.len(), 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));

        // 6. `:in (EGFR)` strips parens, `:in (a), (b)` preserved, `:in (EGFR` errors!
        app.cursor = (0, 0);
        execute_ex_command(&mut app, "in (EGFR)").unwrap();
        assert_eq!(app.view().row_indices.len(), 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));
        assert!(execute_ex_command(&mut app, "in (EGFR").unwrap_err().contains("Unclosed '('"));
        execute_ex_command(&mut app, "in (a), (b)").unwrap();
        assert_eq!(app.view().row_indices.len(), 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));

        // 7. `:w "out.tsv` rejects unterminated quote; `:w out.md` writes actual Markdown!
        assert!(execute_ex_command(&mut app, "w \"out.tsv").unwrap_err().contains("Unterminated quote"));
        let dir = std::env::temp_dir().join(format!(
            "vitab_w_md_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let md_path = dir.join("out.md");
        execute_ex_command(&mut app, &format!("w {}", md_path.display())).unwrap();
        let md_text = std::fs::read_to_string(&md_path).unwrap();
        assert!(md_text.contains("| gene |") && md_text.contains("|---"), "expected Markdown table, got: {md_text}");
        let md_gz = dir.join("out.md.gz");
        assert!(execute_ex_command(&mut app, &format!("w {}", md_gz.display())).is_err());
        let _ = std::fs::remove_dir_all(&dir);

        // 8. `:group` fixes: `maf:avgg` real agg error, `$NF`, `${my col}`, OOB `999`
        let err_agg = execute_ex_command(&mut app, "group maf:avgg").unwrap_err();
        assert!(err_agg.contains("Unknown aggregation function 'avgg'"), "got: {err_agg}");
        let err_oob = execute_ex_command(&mut app, "group 999").unwrap_err();
        assert!(err_oob.contains("out of bounds"), "got: {err_oob}");
        execute_ex_command(&mut app, "group ${my col} $NF:mean").unwrap();
        assert!(matches!(app.mode, crate::tui::Mode::GroupModal(_)));
        app.mode = crate::tui::Mode::Normal;

        // 9. `FilterModal` operator context: `$wrongcol ` returns None; `$gene ` & `$0 ` return Some!
        assert!(
            crate::tui::modals::detect_valid_filter_operator_context(
                "$wrongcol ",
                "$wrongcol ".len(),
                &app.table,
                &app.view().col_order,
            )
            .is_none()
        );
        assert!(
            crate::tui::modals::detect_valid_filter_operator_context(
                "$gene ",
                "$gene ".len(),
                &app.table,
                &app.view().col_order,
            )
            .is_some()
        );
        assert!(
            crate::tui::modals::detect_valid_filter_operator_context(
                "$0 ",
                "$0 ".len(),
                &app.table,
                &app.view().col_order,
            )
            .is_some()
        );

        // 10. `CutModal` header-aware `-gene` (exclude) vs `-log10p` (select GWAS col!) vs `--log10p` (exclude!)
        app.open_cut_modal();
        let crate::tui::Mode::CutModal(ref cut) = app.mode else {
            panic!("expected CutModal");
        };
        assert!(crate::tui::modals::looks_like_explicit_cut_spec_for_items("-gene", &cut.items));
        assert!(!crate::tui::modals::looks_like_explicit_cut_spec_for_items("-log10p", &cut.items));
        assert!(crate::tui::modals::looks_like_explicit_cut_spec_for_items("--log10p", &cut.items));
        app.mode = crate::tui::Mode::Normal;

        // 11. `ColJump` (`gc`) Enter on 0 matches with non-empty query stays open with status msg!
        app.open_col_jump_modal();
        for ch in "zzzz".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.mode, crate::tui::Mode::ColJump(_)));
        assert!(app.status_msg.as_deref().is_some_and(|s| s.contains("No column matching 'zzzz'")));
        app.mode = crate::tui::Mode::Normal;

        // 12. Excel sheet diagnostics: AmbiguousSheet + SheetNotFound with `did you mean`
        #[cfg(feature = "excel")]
        {
            let sheets = vec!["Summary".to_string(), "Data".to_string(), "data".to_string()];
            let err_amb = crate::excel::resolve_sheet_index(
                &sheets,
                Some(&crate::excel::SheetSelector::Name("DATA".into())),
            )
            .unwrap_err();
            assert!(matches!(err_amb, crate::excel::ExcelError::AmbiguousSheet { .. }));
            let err_nf = crate::excel::resolve_sheet_index(
                &sheets,
                Some(&crate::excel::SheetSelector::Name("Summry".into())),
            )
            .unwrap_err()
            .to_string();
            assert!(
                err_nf.contains("did you mean 'Summary'?") && err_nf.contains("available:"),
                "got: {err_nf}"
            );
        }
    }

    #[test]
    fn nested_dbxref_auto_dialect_has_kv_row_detail_and_explicit_sep_override() {
        let gff = "seqid\tattributes\tcustom\n\
                   chr1\tID=r1;Dbxref=GeneID:54884,GenBank:NP_060220.3,HGNC:HGNC:25991,MIM:617597\tk1~v1/k2~v2\n\
                   chr2\tID=r2;Dbxref=GeneID:4893,HGNC:HGNC:7989,MIM:164790\tk1~v3/k2~v4\n";
        let t = DataTable::from_reader(gff.as_bytes(), false, LoadOptions::default()).unwrap();
        let mut app = App::new(t, Some(PathBuf::from("in.tsv")), None);

        // 1. Unpack Dbxref from attributes (standard ;=)
        execute_ex_command(&mut app, "unpack +attributes:Dbxref").unwrap();

        // 2. Live drawer on `:unpack +Dbxref:` auto-detects `,:` and lists GeneID/HGNC/MIM!
        let pal = build_ex_arg_palette(&app, "unpack +Dbxref:", "unpack +Dbxref:".len()).unwrap();
        assert!(pal.title.contains("auto ,:"), "got title: {}", pal.title);
        assert!(pal.candidates.iter().any(|c| c.label == "HGNC" && c.detail.contains("HGNC:25991")));
        assert!(pal.candidates.iter().any(|c| c.label == "GeneID" && c.detail.contains("54884")));

        // 3. `has_kv($Dbxref, "HGNC", "HGNC:25991")` shares the same smart column-level dialect!
        execute_ex_command(&mut app, "filter has_kv($Dbxref, \"HGNC\", \"HGNC:25991\")").unwrap();
        assert_eq!(app.view().row_indices.len(), 1);
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::NONE));

        // 4. `Enter` RowDetail expands `Dbxref` with `[4 keys · ,:]` and `HGNC -> HGNC:25991`!
        app.open_row_detail();
        let crate::tui::Mode::RowDetail(ref detail) = app.mode else {
            panic!("expected RowDetail");
        };
        let drows = detail.display_rows();
        assert!(drows.iter().any(|r| r.is_kv_header && r.label == "Dbxref" && r.value.contains(",:")));
        assert!(drows.iter().any(|r| r.kv_key.as_deref() == Some("HGNC") && r.value == "HGNC:25991"));
        app.mode = crate::tui::Mode::Normal;

        // 5. Unpack Dbxref directly without any `-s` flag -> GeneID, HGNC (`HGNC:25991`), MIM!
        execute_ex_command(&mut app, "unpack +Dbxref:GeneID,HGNC").unwrap();
        assert!(
            app.status_msg.as_deref().is_some_and(|s| s.contains("sep ,:")),
            "got: {:?}",
            app.status_msg
        );
        let gene_id_col = app.table.resolve_col_by_name("GeneID", &app.view().col_order).unwrap();
        let hgnc_col = app.table.resolve_col_by_name("HGNC", &app.view().col_order).unwrap();
        assert_eq!(app.table.cell(0, gene_id_col), "54884");
        assert_eq!(app.table.cell(0, hgnc_col), "HGNC:25991");

        // 6. Custom non-whitelist format (`k1~v1/k2~v2`): auto fails with `-s` hint, `-s /~` succeeds!
        let err_custom = execute_ex_command(&mut app, "unpack +custom:k1").unwrap_err();
        assert!(err_custom.contains("-s <pair><kv>"), "got: {err_custom}");
        execute_ex_command(&mut app, "unpack -s /~ +custom:k1,k2").unwrap();
        let k1_col = app.table.resolve_col_by_name("k1", &app.view().col_order).unwrap();
        assert_eq!(app.table.cell(0, k1_col), "v1");

        // 7. `:cli` preserves `-s` cleanly in exported CLI pipeline!
        execute_ex_command(&mut app, "cli").unwrap();
        let cli_cmd = app.last_yanked.as_deref().unwrap();
        assert!(cli_cmd.contains("--unpack -s '/~' '+custom:k1,k2'"), "got: {cli_cmd}");

        // 8. R1-A (H4/M1): bare `:unpack -s /~ custom` & Tab completion with `-s` work cleanly!
        let comp: Vec<String> = build_ex_arg_palette(
            &app,
            "unpack -s /~ +custom:k",
            "unpack -s /~ +custom:k".len(),
        )
        .unwrap()
        .candidates
        .into_iter()
        .map(|c| c.full_input)
        .collect();
        assert!(
            comp.contains(&"unpack -s /~ +custom:k1".to_string())
                && comp.contains(&"unpack -s /~ +custom:k2".to_string()),
            "got: {comp:?}"
        );
        let pal_custom =
            build_ex_arg_palette(&app, "unpack -s /~ ", "unpack -s /~ ".len()).unwrap();
        assert!(
            pal_custom.candidates.iter().any(|c| c.label.contains("custom")),
            "expected custom column surfaced under -s /~, got: {:?}",
            pal_custom.candidates.iter().map(|c| &c.label).collect::<Vec<_>>()
        );
        app.cursor.1 = 0; // non-KV cursor col (`seqid`)
        execute_ex_command(&mut app, "unpack -s /~ custom k2").unwrap();

        // 9. R2-A #1 & #9: TUI `:unpack -s` accepts attached `-s/~` and shell-quoted `'/~'`!
        execute_ex_command(&mut app, "unpack -s '/~' +custom:k1").unwrap();
        execute_ex_command(&mut app, "unpack -s/~ +custom:k2").unwrap();
    }
}
