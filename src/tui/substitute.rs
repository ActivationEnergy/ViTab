//! Ex substitution over decoded cells in the current table view.

use std::{borrow::Cow, collections::{HashMap, HashSet}, ops::Range};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use regex::Regex;

use super::{
    App, AppAction, Mode, TableFocus,
    substitute_pattern::Pattern,
    theme::Theme,
    widgets::{sanitize_single_line, truncate_to_width},
};
use crate::writer::ExportScope;

const USAGE: &str = "Usage: :[range]s/from/to/[gcniI]";

pub(super) fn body(command: &str) -> Option<&str> {
    let rest = command
        .strip_prefix("substitute")
        .or_else(|| command.strip_prefix('s'))?;
    // A complete command token is still an attempted substitution when
    // its delimiter is invalid. Keep longer names like :sort distinct.
    (rest.is_empty() || rest.starts_with(|ch: char| ch.is_whitespace() || ch.is_ascii_punctuation()))
        .then(|| rest.trim_start())
}

#[derive(Clone)]
struct Substitute {
    regex: Regex,
    pattern: Pattern,
    replacement: String,
    global: bool,
    confirm: bool,
    count_only: bool,
}

#[derive(Default)]
struct Flags {
    global: bool,
    confirm: bool,
    count_only: bool,
    ignore_case: Option<bool>,
}

impl Flags {
    fn parse(input: &str) -> Result<Self, String> {
        let mut flags = Self::default();
        for flag in input.trim().chars() {
            match flag {
                'g' => flags.global = true,
                'c' => flags.confirm = true,
                'n' => flags.count_only = true,
                'i' => flags.ignore_case = Some(true),
                'I' => flags.ignore_case = Some(false),
                _ => return Err(format!("Unsupported substitution flag '{flag}'. {USAGE}")),
            }
        }
        Ok(flags)
    }
}

fn delimiter(input: &str) -> Result<char, String> {
    input
        .chars()
        .next()
        .filter(|ch| ch.is_ascii_punctuation() && !matches!(*ch, '\\' | '"' | '|'))
        .ok_or_else(|| USAGE.into())
}

fn resolve_pattern(
    app: &App,
    input: &str,
    delimiter: char,
    flags: &Flags,
) -> Result<Pattern, String> {
    let pattern = if !input.is_empty() {
        Pattern::vim(input, delimiter)?
    } else if let Some(pattern) = &app.last_substitute_pattern {
        pattern.clone()
    } else if let Some(last) = &app.last_search {
        Pattern::search(last)?
    } else {
        return Err(
            "No previous search pattern. Search with / or enter a substitution pattern".into(),
        );
    };
    Ok(pattern.with_case(flags.ignore_case))
}

impl Substitute {
    fn parse(app: &App, input: &str) -> Result<Self, String> {
        let delimiter = delimiter(input)?;
        let (pattern, remainder) = take_field(&input[1..], delimiter);
        let remainder = remainder.ok_or(USAGE)?;
        let (replacement, flags) = take_field(remainder, delimiter);
        let flags = Flags::parse(flags.unwrap_or_default())?;
        let pattern = resolve_pattern(app, &pattern, delimiter, &flags)?;
        let regex = pattern.compile()?;
        let replacement = replacement_template(&replacement, delimiter, regex.captures_len())?;
        Ok(Self {
            regex,
            pattern,
            replacement,
            global: flags.global,
            confirm: flags.confirm,
            count_only: flags.count_only,
        })
    }
}

pub(super) fn has_complete_pattern(input: &str) -> bool {
    delimiter(input).is_ok_and(|delim| take_field(&input[1..], delim).1.is_some())
}

fn take_field(input: &str, delimiter: char) -> (String, Option<&str>) {
    let mut field = String::new();
    let mut chars = input.char_indices();
    while let Some((pos, ch)) = chars.next() {
        if ch == delimiter {
            return (field, Some(&input[pos + 1..]));
        }
        if ch == '\\'
            && let Some((_, next)) = chars.next()
        {
            field.push(ch);
            field.push(next);
        } else {
            field.push(ch);
        }
    }
    (field, None)
}

/// Append only valid fragments of the current Vim field. Reuse the execution
/// parser to distinguish escaped delimiters and determine available captures.
pub(super) fn completions(app: &App, body: &str) -> Vec<(String, &'static str)> {
    let Ok(d) = delimiter(body) else {
        return Vec::new();
    };
    let (pattern, rest) = take_field(&body[1..], d);
    let mut out = Vec::new();
    let Some(rest) = rest else {
        if let Some(col) = app.current_phys_col() {
            for (value, _) in app.cached_col_top_values(col).into_iter().take(12) {
                if value.is_empty() || value.chars().any(crate::is_unsafe_terminal_char) {
                    continue;
                }
                let literal = value.replace('\\', "\\\\").replace(d, &format!("\\{d}"));
                let literal = if literal.contains(['.', '*', '[', '^', '$']) {
                    format!(r"\V{literal}")
                } else {
                    literal
                };
                if let Some(extra) = literal.strip_prefix(&pattern) {
                    out.push((format!("{extra}{d}"), "Literal cell value"));
                }
            }
        }
        if !pattern.is_empty() && out.is_empty() {
            out.push((d.to_string(), "Start replacement"));
        }
        return out;
    };
    let (text, flags) = take_field(rest, d);
    if let Some(flags) = flags {
        // Execution tolerates padding, but a space ends the flag token.
        if !flags.contains(char::is_whitespace) && Flags::parse(flags).is_ok() {
            for (flag, label) in [
                ('g', "All matches"),
                ('c', "Confirm"),
                ('n', "Count only"),
                ('i', "Ignore case"),
                ('I', "Match case"),
            ] {
                if !flags.contains(flag)
                    && !(matches!(flag, 'i' | 'I') && flags.contains(['i', 'I']))
                {
                    out.push((flag.to_string(), label));
                }
            }
        }
    } else {
        let escaped = text.bytes().rev().take_while(|&ch| ch == b'\\').count() % 2 == 1;
        if !escaped {
            out.push((d.to_string(), "Finish replacement"));
            if d != '&' {
                out.push(("&".into(), "Matched text"));
            }
        }
        if let Ok(regex) =
            resolve_pattern(app, &pattern, d, &Flags::default()).and_then(|p| p.compile())
        {
            for i in 1..regex.captures_len().min(10) {
                let slash = if escaped { "" } else { "\\" };
                out.push((format!("{slash}{i}"), "Capture group"));
            }
        }
        if escaped {
            out.push(("t".into(), "Tab character"));
        }
    }
    out
}

/// Return complete edits for the field under the cursor, preserving subsequent fields.
pub(super) fn cursor_completions(
    app: &App,
    body: &str,
    cursor: usize,
) -> Vec<(String, usize, &'static str)> {
    if cursor == body.len() {
        return completions(app, body)
            .into_iter()
            .map(|(suffix, detail)| {
                let text = format!("{body}{suffix}");
                let end = text.len();
                (text, end, detail)
            })
            .collect();
    }
    let Ok(d) = delimiter(body) else {
        return Vec::new();
    };
    if cursor == 0 {
        return Vec::new();
    }
    let (pattern, rest) = take_field(&body[1..], d);
    let pattern_end = 1 + pattern.len();
    if cursor <= pattern_end {
        let suffix = &body[cursor..pattern_end];
        let trailing = &body[pattern_end..];
        return completions(app, &body[..cursor])
            .into_iter()
            .filter(|(_, detail)| *detail == "Literal cell value")
            .filter_map(|(extra, detail)| {
                let value = extra.strip_suffix(d)?;
                if value.is_empty() || !value.ends_with(suffix) || value == suffix {
                    return None;
                }
                let end = cursor + value.len() + 1;
                let trailing = trailing.strip_prefix(d).unwrap_or(trailing);
                Some((format!("{}{extra}{trailing}", &body[..cursor]), end, detail))
            })
            .collect();
    }
    let Some(rest) = rest else { return Vec::new() };
    let (replacement, flags) = take_field(rest, d);
    let replacement_end = pattern_end + 1 + replacement.len();
    // Flags may be inserted at any boundary, but must be distinct across the whole field.
    let additions = if cursor > replacement_end {
        let unpadded = body.trim_end();
        if cursor > unpadded.len() {
            return Vec::new();
        }
        completions(app, unpadded)
    } else {
        completions(app, &body[..cursor])
            .into_iter()
            .filter(|(_, detail)| *detail != "Finish replacement")
            .collect()
    };
    additions
        .into_iter()
        .filter_map(|(fragment, detail)| {
            if body[cursor..].starts_with(&fragment) {
                return None;
            }
            let text = format!("{}{fragment}{}", &body[..cursor], &body[cursor..]);
            if flags.is_some()
                && cursor <= replacement_end
                && Substitute::parse(app, &text).is_err()
            {
                return None;
            }
            Some((text, cursor + fragment.len(), detail))
        })
        .collect()
}

pub(super) fn omitted_closing_delimiter(body: &str) -> Option<char> {
    let delimiter = body.chars().next()?;
    let (_, replacement) = take_field(&body[delimiter.len_utf8()..], delimiter);
    let (_, closing) = take_field(replacement?, delimiter);
    closing.is_none().then_some(delimiter)
}

/// Translates Vim's replacement references to regex's expansion syntax.
fn replacement_template(input: &str, delimiter: char, groups: usize) -> Result<String, String> {
    let mut template = String::new();
    let mut chars = input.chars();
    while let Some(ch) = chars.next() {
        match ch {
            '$' => template.push_str("$$"),
            '&' => template.push_str("${0}"),
            '~' => {
                return Err(
                    "Use \\~ for a literal tilde. Previous replacement is unsupported".into(),
                );
            }
            '\\' => match chars.next() {
                Some(next) if next == delimiter || matches!(next, '&' | '~' | '\\') => {
                    if next == '$' {
                        template.push('$');
                    }
                    template.push(next);
                }
                Some('t') => template.push('\t'),
                Some(n @ '0'..='9') if ((n as u8 - b'0') as usize) < groups => {
                    template.push_str("${");
                    template.push(n);
                    template.push('}');
                }
                Some(n @ '0'..='9') => return Err(format!("No capture group \\{n} in pattern")),
                Some(next) => return Err(format!("Unsupported replacement escape \\{next}")),
                None => {
                    return Err(
                        "Trailing backslash in replacement. Use \\\\ for a backslash".into(),
                    );
                }
            },
            ch if ch.is_control() && ch != '\t' => {
                return Err("Replacement must fit within a single cell".into());
            }
            _ => template.push(ch),
        }
    }
    Ok(template)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Occurrence {
    span: Range<usize>,
    replacement: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Cell {
    position: (usize, usize),
    physical: (usize, usize),
    text: String,
    hit: Option<Occurrence>,
    previous_end: usize,
    copied_until: usize,
    output: String,
}

impl Cell {
    fn step(&mut self, regex: &Regex, template: &str) -> bool {
        self.hit = next_occurrence(regex, template, &self.text, self.previous_end, true);
        self.hit.is_some()
    }

    fn answer(&mut self, accept: bool) -> bool {
        let hit = self.hit.take().expect("answer requires a current match");
        self.previous_end = hit.span.end;
        let changed = accept && self.text[hit.span.clone()] != hit.replacement;
        if changed {
            self.output
                .push_str(&self.text[self.copied_until..hit.span.start]);
            self.output.push_str(&hit.replacement);
            self.copied_until = hit.span.end;
        }
        changed
    }
}

fn next_match<T>(
    text: &str,
    start: usize,
    continuing: bool,
    mut find: impl FnMut(usize) -> Option<(Range<usize>, T)>,
) -> Option<(Range<usize>, T)> {
    let hit = find(start)?;
    if continuing && hit.0.start == start && hit.0.is_empty() {
        // Vim advances past a repeated empty match and stops when that reaches end of line.
        let next = start + text[start..].chars().next()?.len_utf8();
        (next < text.len()).then(|| find(next)).flatten()
    } else {
        Some(hit)
    }
}

fn next_occurrence(
    regex: &Regex,
    template: &str,
    text: &str,
    start: usize,
    continuing: bool,
) -> Option<Occurrence> {
    let (span, captures) = next_match(text, start, continuing, |start| {
        let captures = regex.captures_at(text, start)?;
        Some((captures.get(0)?.range(), captures))
    })?;
    let mut replacement = String::new();
    captures.expand(template, &mut replacement);
    Some(Occurrence { span, replacement })
}

#[derive(Debug, Clone)]
pub struct Confirmation {
    regex: Regex,
    replacement: String,
    global: bool,
    rows: Range<usize>,
    columns: Vec<(usize, usize)>,
    row_prefix: Option<usize>,
    column: usize,
    current: Option<Cell>,
    changes: Vec<(usize, usize, String)>,
    // Only interactive confirmations need an index. The bulk and BED scans
    // keep using the original streaming path and never build this map.
    confirmed: HashMap<(usize, usize), usize>,
    partial: Option<String>,
    accepted: usize,
    found: bool,
    origin: (usize, usize),
    origin_scroll: (usize, usize),
    origin_focus: TableFocus,
}

impl PartialEq for Confirmation {
    fn eq(&self, other: &Self) -> bool {
        self.regex.as_str() == other.regex.as_str()
            && self.replacement == other.replacement
            && self.global == other.global
            && self.rows == other.rows
            && self.columns == other.columns
            && self.row_prefix == other.row_prefix
            && self.column == other.column
            && self.current == other.current
            && self.changes == other.changes
            && self.accepted == other.accepted
            && self.found == other.found
            && self.origin == other.origin
            && self.origin_scroll == other.origin_scroll
            && self.origin_focus == other.origin_focus
    }
}

#[derive(Default)]
struct RowScan<'a> {
    row: Option<usize>,
    fields: Vec<Cow<'a, str>>,
}

impl<'a> RowScan<'a> {
    fn cell(
        &mut self,
        table: &'a crate::table::DataTable,
        row: usize,
        column: usize,
        prefix: Option<usize>,
    ) -> Cow<'_, str> {
        let Some(prefix) = prefix.filter(|_| column < table.base_num_cols()) else {
            return table.cell(row, column);
        };
        if self.row != Some(row) {
            table.base_row_prefix_into(row, prefix, &mut self.fields);
            self.row = Some(row);
        }
        Cow::Borrowed(&self.fields[column])
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Target {
    rows: Range<usize>,
    columns: Vec<(usize, usize)>,
    row_prefix: Option<usize>,
}

impl Target {
    fn from_columns(rows: Range<usize>, columns: Vec<(usize, usize)>) -> Self {
        let row_prefix =
            (columns.len() > 1).then(|| columns.iter().map(|(_, col)| col + 1).max().unwrap_or(0));
        Self { rows, columns, row_prefix }
    }

    /// Without 'g', a match in an earlier visible column consumes that row.
    fn bed_coordinate_scan(&self, global: bool) -> Option<Self> {
        let last = self.columns.iter().rposition(|&(_, col)| matches!(col, 1 | 2))?;
        let columns = self.columns[..=last]
            .iter()
            .copied()
            .filter(|&(_, col)| !global || matches!(col, 1 | 2))
            .collect();
        Some(Self::from_columns(self.rows.clone(), columns))
    }

    fn new(app: &App, scope: Option<ExportScope>) -> Result<Self, String> {
        if app.view().transposed {
            return Err(
                "Return to the original orientation with :transpose before replacing".into(),
            );
        }
        if app.visible_dims().0 == 0 {
            return Err("No visible data rows".into());
        }
        if scope.is_none() && app.table_focus != TableFocus::Data {
            return Err("Move to a data row or use :%s to replace in visible data rows".into());
        }
        let (row_count, col_count) = app.visible_dims();
        let all_columns = 0..col_count;
        let (rows, columns) = match scope {
            None => (app.cursor.0..app.cursor.0 + 1, all_columns),
            Some(ExportScope::AllVisible) => (0..row_count, all_columns),
            Some(ExportScope::RowRange(start, end)) => (start..end + 1, all_columns),
            Some(ExportScope::RectBlock { r1, r2, c1, c2 }) => (r1..r2 + 1, c1..c2 + 1),
            Some(ExportScope::Bookmarked | ExportScope::FrontMatterOnly { .. }) => {
                return Err("Select a row range to replace".into());
            }
        };
        let mut seen = HashSet::new();
        let columns: Vec<_> = columns
            .filter_map(|visible| {
                let physical = *app.view().col_order.get(visible)?;
                ((physical < app.table.base_num_cols()
                    || app.table.unpack_origin(physical).is_some()
                    || app.table.extra_col_kind(physical)
                        == Some(crate::table::ExtraColumnKind::User))
                    && seen.insert(physical))
                    .then_some((visible, physical))
            })
            .collect();
        if columns.is_empty() {
            return Err(
                "The range has no editable columns. Show an original or unpacked column and retry".into(),
            );
        }
        Ok(Self::from_columns(rows, columns))
    }

    fn summarize(
        &self,
        table: &crate::table::DataTable,
        view: &crate::ops::TableView,
        regex: &Regex,
        global: bool,
        cancelled: impl Fn() -> bool,
    ) -> Option<MatchSummary> {
        let mut scan = RowScan::default();
        let mut summary = MatchSummary::default();
        for row in self.rows.clone() {
            let physical_row = view.row_indices[row] as usize;
            let mut row_matched = false;
            for &(visible, column) in &self.columns {
                if cancelled() {
                    return None;
                }
                let text = scan.cell(table, physical_row, column, self.row_prefix);
                let mut hits = 0;
                let mut start = 0;
                while let Some((span, ())) = next_match(&text, start, hits > 0, |start| {
                    regex.find_at(&text, start).map(|hit| (hit.range(), ()))
                }) {
                    hits += 1;
                    if !global {
                        break;
                    }
                    if cancelled() {
                        return None;
                    }
                    start = span.end;
                }
                if hits > 0 {
                    summary.first.get_or_insert((row, visible));
                    summary.matches += hits;
                    summary.cells += 1;
                    row_matched = true;
                    if !global {
                        break;
                    }
                }
            }
            summary.rows += usize::from(row_matched);
        }
        Some(summary)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct MatchSummary {
    pub(super) first: Option<(usize, usize)>,
    pub(super) matches: usize,
    pub(super) cells: usize,
    pub(super) rows: usize,
}

#[derive(Debug)]
pub(super) struct Preview {
    pattern: Pattern,
    regex: Regex,
    target: Target,
    global: bool,
}

impl PartialEq for Preview {
    fn eq(&self, other: &Self) -> bool {
        self.pattern == other.pattern && self.target == other.target && self.global == other.global
    }
}
impl Eq for Preview {}

impl Preview {
    pub(super) fn parse(
        app: &App,
        input: &str,
        resolve: impl FnOnce() -> Result<Option<ExportScope>, String>,
    ) -> Result<Option<Self>, String> {
        let delimiter = delimiter(input)?;
        let (pattern, remainder) = take_field(&input[1..], delimiter);
        if pattern.is_empty() && remainder.is_none() {
            return Ok(None);
        }
        let flags = remainder.and_then(|tail| take_field(tail, delimiter).1);
        let flags = Flags::parse(flags.unwrap_or_default())?;
        let target = Target::new(app, resolve()?)?;
        let pattern = resolve_pattern(app, &pattern, delimiter, &flags)?;
        let regex = pattern.compile()?;
        Ok(Some(Self {
            pattern,
            regex,
            target,
            global: flags.global,
        }))
    }

    pub(super) fn summarize(
        &self,
        table: &crate::table::DataTable,
        view: &crate::ops::TableView,
        cancelled: impl Fn() -> bool,
    ) -> Option<MatchSummary> {
        self.target
            .summarize(table, view, &self.regex, self.global, cancelled)
    }

    /// With the default flags, only the first matching cell across a row is eligible.
    pub(super) fn row_highlights(
        &self,
        table: &crate::table::DataTable,
        view: &crate::ops::TableView,
        row: usize,
        columns: impl IntoIterator<Item = (usize, usize)>,
    ) -> Vec<Vec<Range<usize>>> {
        let columns = columns.into_iter();
        if !self.target.rows.contains(&row) {
            return columns.map(|_| Vec::new()).collect();
        }
        let physical_row = view.row_indices[row] as usize;
        let first_col = if self.global {
            None
        } else {
            let mut scan = RowScan::default();
            self.target.columns.iter().find_map(|&(visible, physical)| {
                let text = scan.cell(table, physical_row, physical, self.target.row_prefix);
                self.regex.is_match(&text).then_some(visible)
            })
        };
        columns
            .map(|(col, visible_bytes)| {
                if !self.global && first_col != Some(col) {
                    return Vec::new();
                }
                let Ok(index) = self
                    .target
                    .columns
                    .binary_search_by_key(&col, |&(visible, _)| visible)
                else {
                    return Vec::new();
                };
                let raw = table.cell(physical_row, self.target.columns[index].1);
                let mut spans = Vec::new();
                let mut start = 0;
                let mut continuing = false;
                while let Some((span, ())) = next_match(&raw, start, continuing, |start| {
                    self.regex.find_at(&raw, start).map(|hit| (hit.range(), ()))
                }) {
                    if span.start >= visible_bytes {
                        break;
                    }
                    start = span.end;
                    continuing = true;
                    if !span.is_empty() {
                        spans.push(span);
                    }
                    if !self.global {
                        break;
                    }
                }
                super::search_highlight::display_ranges(&raw, spans)
            })
            .collect()
    }
}

impl Confirmation {
    fn new(app: &App, spec: Substitute, target: Target) -> Self {
        let Target {
            rows,
            columns,
            row_prefix,
        } = target;
        Self {
            regex: spec.regex,
            replacement: spec.replacement,
            global: spec.global,
            rows,
            columns,
            row_prefix,
            column: 0,
            current: None,
            changes: Vec::new(),
            confirmed: HashMap::new(),
            partial: None,
            accepted: 0,
            found: false,
            origin: app.cursor,
            origin_scroll: app.scroll_offset,
            origin_focus: app.table_focus,
        }
    }

    /// Scans in display order, keeping only the current occurrence for confirmation.
    fn advance<'a>(&mut self, app: &'a App, scan: &mut RowScan<'a>) -> bool {
        if self.global
            && let Some(cell) = &mut self.current
            && cell.step(&self.regex, &self.replacement)
        {
            return true;
        }
        self.stage_cell();
        while !self.rows.is_empty() {
            let row = self.rows.start;
            let (col, physical_col) = self.columns[self.column];
            self.column += 1;
            if self.column == self.columns.len() {
                self.rows.next();
                self.column = 0;
            }
            let physical_row = app.view().row_indices[row] as usize;
            let text = scan.cell(&app.table, physical_row, physical_col, self.row_prefix);
            let Some(hit) = next_occurrence(&self.regex, &self.replacement, &text, 0, false) else {
                continue;
            };
            if !self.global && self.column != 0 {
                self.rows.next();
                self.column = 0;
            }
            self.found = true;
            self.current = Some(Cell {
                position: (row, col),
                physical: (physical_row, physical_col),
                text: text.into_owned(),
                hit: Some(hit),
                previous_end: 0,
                copied_until: 0,
                output: String::new(),
            });
            return true;
        }
        false
    }

    fn answer(&mut self, accept: bool) {
        if let Some(cell) = &mut self.current {
            self.accepted += usize::from(cell.answer(accept));
        }
    }

    fn stage_cell(&mut self) {
        if let Some(mut cell) = self.current.take()
            && (cell.copied_until != 0 || !cell.output.is_empty())
        {
            cell.output.push_str(&cell.text[cell.copied_until..]);
            if cell.output != cell.text {
                self.changes
                    .push((cell.physical.0, cell.physical.1, cell.output));
            }
        }
    }

    /// Keep original matches and record positions fixed until a single commit.
    /// A global substitution can still be inside the cell just edited.
    fn display_progress(&mut self, previous_len: usize) {
        if self.changes.len() > previous_len {
            let (row, col, _) = &self.changes[previous_len];
            self.confirmed.insert((*row, *col), previous_len);
        }
        self.partial = self.current.as_ref().and_then(|cell| {
            (cell.copied_until != 0 || !cell.output.is_empty()).then(|| {
                let mut value = cell.output.clone();
                value.push_str(&cell.text[cell.copied_until..]);
                value
            })
        });
    }

    pub(super) fn displayed(&self, row: usize, col: usize) -> Option<&str> {
        if self.current.as_ref().is_some_and(|cell| cell.physical == (row, col)) {
            return self.partial.as_deref();
        }
        self.confirmed.get(&(row, col)).map(|&index| self.changes[index].2.as_str())
    }

    fn current_range(&self) -> Option<Range<usize>> {
        let cell = self.current.as_ref()?;
        let span = &cell.hit.as_ref()?.span;
        let start = cell.output.len() + (span.start - cell.copied_until);
        Some(start..start + span.len())
    }

    pub(super) fn highlight(&self, row: usize, col: usize) -> Vec<Range<usize>> {
        let Some(cell) = &self.current else { return Vec::new() };
        if cell.position != (row, col) { return Vec::new(); }
        let raw = self.partial.as_deref().unwrap_or(&cell.text);
        super::search_highlight::display_ranges(raw, self.current_range().into_iter().collect())
    }

    fn focus(&self, app: &mut App) {
        if let Some(cell) = &self.current {
            app.cursor = cell.position;
            app.table_focus = TableFocus::Data;
            app.clamp_cursor_and_scroll();
        }
    }

    pub(super) fn restore_position(&self, app: &mut App) {
        app.cursor = self.origin;
        app.scroll_offset = self.origin_scroll;
        app.table_focus = self.origin_focus;
    }

    fn commit(mut self, app: &mut App) -> Result<(), String> {
        self.stage_cell();
        if self.changes.is_empty() {
            self.restore_position(app);
            app.last_table_edit = None;
            app.status_msg = Some(
                if self.found {
                    "No changes"
                } else {
                    "No matches in the selected range"
                }
                .into(),
            );
            return Ok(());
        }
        if app.table.bio_format() == crate::table::BioFormat::Sam {
            self.restore_position(app);
            return Err("SAM alignment records are read-only. Export a TSV view and reopen it to replace text.".into());
        }
        if has_bed_length_lock(app)
            && self.changes.iter().any(|(_, col, _)| matches!(col, 1 | 2))
        {
            self.restore_position(app);
            return Err("Undo :bed length before replacing BED coordinates.".into());
        }
        let count = self.changes.len();
        let label = format!("Replace in {count} {}", if count == 1 { "cell" } else { "cells" });
        let omitted = match app.commit_cell_changes(std::mem::take(&mut self.changes), self.origin, label) {
            Ok(omitted) => omitted,
            Err(err) => {
                self.restore_position(app);
                return Err(err);
            }
        };
        let filter_hint = if omitted == 0 {
            String::new()
        } else {
            format!(" — {omitted} edited rows outside current filters (try :clear)")
        };
        app.status_msg = Some(format!(
            "{} {} replaced in {count} {} (u to undo){filter_hint}",
            self.accepted,
            if self.accepted == 1 {
                "match"
            } else {
                "matches"
            },
            if count == 1 { "cell" } else { "cells" },
        ));
        Ok(())
    }
}

fn has_bed_length_lock(app: &App) -> bool {
    app.table.bio_format() == crate::table::BioFormat::Bed
        && (app.table.base_num_cols()..app.table.num_cols()).any(|col| {
            app.table.extra_col_kind(col) == Some(crate::table::ExtraColumnKind::BedLength)
        })
}

pub(super) enum Execution {
    Counted,
    Edit,
}

pub(super) fn execute(app: &mut App, body: &str, scope: Option<ExportScope>) -> Result<Execution, String> {
    let spec = Substitute::parse(app, body)?;
    let target = Target::new(app, scope)?;
    let (confirm, count_only) = (spec.confirm, spec.count_only);
    app.last_substitute_pattern = Some(spec.pattern.clone());
    if count_only {
        let summary = target
            .summarize(&app.table, app.view(), &spec.regex, spec.global, || false)
            .expect("count is never cancelled");
        let MatchSummary {
            matches,
            cells,
            rows,
            ..
        } = summary;
        app.status_msg = Some(format!(
            "{matches} matches in {cells} cells across {rows} rows"
        ));
        return Ok(Execution::Counted);
    }
    if app.table.bio_format() == crate::table::BioFormat::Sam {
        return Err(
            "SAM alignment records are read-only. Export a TSV view and reopen it to replace text."
                .into(),
        );
    }
    if confirm && has_bed_length_lock(app)
        && let Some(scan_target) = target.bed_coordinate_scan(spec.global)
    {
        let mut dry = Confirmation::new(app, spec.clone(), scan_target);
        let mut dry_scan = RowScan::default();
        loop {
            // advance also flushes the last edited cell when no matches remain.
            let found = dry.advance(app, &mut dry_scan);
            if dry.changes.drain(..).any(|(_, col, _)| matches!(col, 1 | 2)) {
                return Err("Undo :bed length before replacing BED coordinates.".into());
            }
            if !found {
                break;
            }
            dry.answer(true);
        }
    }
    let mut session = Confirmation::new(app, spec, target);
    let mut scan = RowScan::default();
    while session.advance(app, &mut scan) {
        if confirm {
            session.focus(app);
            app.mode = Mode::Substitute(Box::new(session));
            return Ok(Execution::Edit);
        }
        session.answer(true);
    }
    session.commit(app)?;
    Ok(Execution::Edit)
}

fn confirmation_keys(width: usize, theme: Theme) -> Line<'static> {
    let key = Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD);
    let description = Style::default().fg(theme.fg_primary);
    let mut keys = Line::default();
    if width < 72 {
        for label in ["y", "n", "a", "l", "q"] {
            if !keys.spans.is_empty() {
                keys.push_span(Span::styled("/", Style::default().fg(theme.fg_muted)));
            }
            keys.push_span(Span::styled(label, key));
        }
        return keys;
    }
    for (label, action) in [
        ("y", " replace"),
        ("n", " skip"),
        ("a", " all"),
        ("l", " last"),
        ("q/Esc", " stop"),
    ] {
        if !keys.spans.is_empty() {
            keys.push_span("  ");
        }
        keys.push_span(Span::styled(label, key));
        keys.push_span(Span::styled(action, description));
    }
    if width >= 92 {
        keys.push_span("  ");
        keys.push_span(Span::styled("^C", key));
        keys.push_span(Span::styled(" cancel", description));
    }
    keys
}

pub(super) fn handle(app: &mut App, key: KeyEvent) -> AppAction {
    if key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        return AppAction::Continue;
    }
    let Mode::Substitute(mut session) = std::mem::replace(&mut app.mode, Mode::Normal) else {
        return AppAction::Continue;
    };
    match key.code {
        KeyCode::Char('y' | 'n') => {
            let previous_len = session.changes.len();
            session.answer(key.code == KeyCode::Char('y'));
            if session.advance(app, &mut RowScan::default()) {
                session.display_progress(previous_len);
                session.focus(app);
                app.mode = Mode::Substitute(session);
                return AppAction::Continue;
            }
        }
        KeyCode::Char('a') => {
            session.answer(true);
            let mut scan = RowScan::default();
            while session.advance(app, &mut scan) {
                session.answer(true);
            }
        }
        KeyCode::Char('l') => session.answer(true),
        KeyCode::Char('q') | KeyCode::Esc => {}
        _ => {
            app.mode = Mode::Substitute(session);
            return AppAction::Continue;
        }
    }

    if let Err(err) = session.commit(app) {
        app.status_msg = Some(err);
    }
    AppAction::Continue
}

/// Confirmation belongs on the existing prompt line so it never covers a record.
pub(super) fn prompt(app: &App, session: &Confirmation, width: usize, theme: Theme) -> Line<'static> {
    let keys = confirmation_keys(width, theme);
    let Some(cell) = &session.current else { return keys };
    let Some(hit) = &cell.hit else { return keys };
    let label = if width >= 72 {
        format!(" row {} · {}  ", cell.position.0 + 1,
            truncate_to_width(&sanitize_single_line(&column_name(app, cell.physical.1)), 12))
    } else { " ".into() };
    let budget = width.saturating_sub(keys.width() + unicode_width::UnicodeWidthStr::width(label.as_str()) + 5);
    let shown = |value: &str, empty: &str| {
        if value.is_empty() { return empty.to_string(); }
        let mut chars = value.chars();
        let mut visible: String = chars.by_ref().take(budget).map(|ch| match ch {
            '\t' => '␉', '\r' => '␍', '\n' => '␊', _ => ch,
        }).collect();
        if chars.next().is_some() { visible.push('…'); }
        sanitize_single_line(&visible).into_owned()
    };
    let before = shown(&cell.text[hit.span.clone()], "∅");
    let after = shown(&hit.replacement, if budget >= 9 { "(delete)" } else { "∅" });
    let left = (budget / 2).max(budget.saturating_sub(unicode_width::UnicodeWidthStr::width(after.as_str())));
    let before = truncate_to_width(&before, left);
    let right = budget.saturating_sub(unicode_width::UnicodeWidthStr::width(before.as_str()));
    let emphasis = Style::default().add_modifier(Modifier::BOLD);
    let mut line = Line::from(vec![
        Span::styled(label, Style::default().fg(theme.fg_muted)),
        Span::styled(before, emphasis.fg(theme.accent_yellow)),
        Span::raw(" → "),
        Span::styled(truncate_to_width(&after, right), emphasis.fg(theme.accent_green)),
        Span::raw("  "),
    ]);
    line.spans.extend(keys.spans);
    line
}

fn column_name(app: &App, col: usize) -> String {
    app.table
        .col_name(col)
        .filter(|name| !name.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("Column {}", col + 1))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{BioFormat, DataTable, LoadOptions};
    use crate::tui::ex::execute_ex_command;
    use crate::writer::write_delimited;

    pub(super) fn table(input: &str) -> App {
        let table =
            DataTable::from_reader(input.as_bytes(), false, LoadOptions::default()).unwrap();
        App::new(table, None, None)
    }

    pub(super) fn key(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    pub(super) fn type_command(app: &mut App, command: &str) {
        for ch in command.chars() {
            key(app, KeyCode::Char(ch));
        }
        key(app, KeyCode::Enter);
    }

    #[test]
    fn substitution_preserves_sam_and_bed_derived_column_invariants() {
        let data = "r\t0\tchr1\t1\t60\t1M\t*\t0\t0\tA\t*\n";
        let sam = DataTable::from_reader_with_format(data.as_bytes(), false, LoadOptions::default(), BioFormat::Sam).unwrap();
        let mut app = App::new(sam, None, None);
        assert!(execute_ex_command(&mut app, "s/60/x/").unwrap_err().contains("read-only"));
        assert_eq!(app.table.cell(0, 4), "60");
        execute_ex_command(&mut app, "sam stats").unwrap();

        let bed = DataTable::from_reader_with_format(b"chr1\t3\t7\n".as_slice(), false, LoadOptions::default(), BioFormat::Bed).unwrap();
        let mut app = App::new(bed, None, None);
        execute_ex_command(&mut app, "bed len").unwrap();
        assert!(execute_ex_command(&mut app, "s/7/9/").unwrap_err().contains("Undo :bed length"));
        assert_eq!(app.table.cell(0, 2), "7");
        assert_eq!(app.table.cell(0, 3), "4");
    }

    #[test]
    fn bed_confirm_preflight_respects_first_match_order_and_actual_value_changes() {
        let data = "chr3\t3\t7\tchr3\n".repeat(1024);
        let bed = DataTable::from_reader_with_format(
            data.as_bytes(), false, LoadOptions::default(), BioFormat::Bed,
        ).unwrap();
        let mut app = App::new(bed, None, None);
        execute_ex_command(&mut app, "bed len").unwrap();
        // The first '3' is in chrom, so a non-global match never touches the start.
        execute_ex_command(&mut app, "%s/3/4/c").unwrap();
        key(&mut app, KeyCode::Char('a'));
        assert_eq!(app.table.cell(1023, 0), "chr4");
        assert_eq!(app.table.cell(1023, 1), "3");
        key(&mut app, KeyCode::Char('u'));
        assert!(execute_ex_command(&mut app, "%s/3/4/gc").unwrap_err().contains("Undo :bed length"));
        execute_ex_command(&mut app, "%s/3/3/gc").unwrap();
        key(&mut app, KeyCode::Char('a'));
        assert_eq!(app.status_msg.as_deref(), Some("No changes"));

        execute_ex_command(&mut app, "cut 2,1,3,4").unwrap();
        assert!(execute_ex_command(&mut app, "%s/3/4/c").unwrap_err().contains("Undo :bed length"));
        assert!(execute_ex_command(&mut app, "%s/7/8/gc").unwrap_err().contains("Undo :bed length"));
        execute_ex_command(&mut app, "cut 2,4").unwrap();
        execute_ex_command(&mut app, "%s/chr/CHR/gc").unwrap();
        key(&mut app, KeyCode::Char('a'));
        assert_eq!(app.table.cell(1023, 0), "CHR3");
        assert_eq!(app.table.cell(1023, 3), "CHR3");
    }

    #[test]
    fn substitution_uses_visible_sorted_ranges_and_exported_values() {
        let mut app =
            table("id\tname\tnote\n3\tchr1 chr1\tchr1\n1\tchr1 chr1\tchr1\n2\tchr1 chr1\tchr1\n");
        execute_ex_command(&mut app, "filter $id < 3").unwrap();
        execute_ex_command(&mut app, "sort id").unwrap();
        execute_ex_command(&mut app, "cut id,name").unwrap();
        execute_ex_command(&mut app, "1s/chr1/1/").unwrap();
        assert_eq!(app.table.cell(1, 1), "1 chr1");
        assert_eq!(app.table.cell(0, 1), "chr1 chr1");
        assert!(execute_ex_command(&mut app, "1,3s/chr1/FAIL/g").is_err());

        execute_ex_command(&mut app, ".,$s/chr1/1/g").unwrap();
        assert_eq!(app.table.cell(1, 1), "1 1");
        assert_eq!(app.table.cell(2, 1), "1 1");
        assert_eq!(app.table.cell(2, 2), "chr1");
        assert_eq!(app.table.cell(0, 1), "chr1 chr1");
        assert!(execute_ex_command(&mut app, "cli").is_err());

        let mut out = Vec::new();
        write_delimited(
            &mut out,
            &app.table,
            app.view(),
            ExportScope::AllVisible,
            b'\t',
        )
        .unwrap();
        assert_eq!(out, b"id\tname\n1\t1 1\n2\t1 1\n");
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.cell(1, 1), "1 chr1");
        assert_eq!(app.table.cell(2, 1), "chr1 chr1");
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(app.table.cell(1, 1), "1 1");
    }

    #[test]
    fn confirm_shows_each_answer_before_advancing_and_keeps_one_undo() {
        let mut app = table("id\ttype\n1\texon1\n2\texon2\n3\texon3\n4\texon4\n5\texon5\n6\texon6\n7\texon7\n8\texon8\n9\texon9\n10\texon10\n");
        type_command(&mut app, ":1,10s/exon//c");
        key(&mut app, KeyCode::Char('y'));
        assert_eq!(app.visible_cell(0, 1), "1");
        assert_eq!(app.visible_cell(1, 1), "exon2");
        assert_eq!(app.cursor, (1, 1));
        let mut terminal = ratatui::Terminal::new(ratatui::backend::TestBackend::new(100, 18)).unwrap();
        terminal.draw(|frame| super::super::render::draw(frame, &app)).unwrap();
        let screen = terminal.backend().to_string();
        assert!(!screen.contains("exon1 ") && !screen.contains("Before") && !screen.contains("After"));
        assert!(screen.contains("exon → (delete)") && screen.contains("exon10"), "{screen}");
        key(&mut app, KeyCode::Char('n'));
        key(&mut app, KeyCode::Char('y'));
        assert_eq!(app.visible_cell(0, 1), "1");
        assert_eq!(app.visible_cell(1, 1), "exon2");
        assert_eq!(app.visible_cell(2, 1), "3");
        assert_eq!(app.cursor, (3, 1));
        key(&mut app, KeyCode::Char('q'));
        assert_eq!(app.table.cell(0, 1), "1");
        assert_eq!(app.table.cell(2, 1), "3");
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.cell(0, 1), "exon1");
        assert_eq!(app.table.cell(2, 1), "exon3");
        assert!(!app.history.can_undo());
    }

    #[test]
    fn confirmed_global_match_moves_with_unicode_replacement_and_cancel_restores_view() {
        let mut app = table("key\tvalue\n1\tx-x-x\n2\tx\n");
        type_command(&mut app, ":%s/x/中文/gc");
        key(&mut app, KeyCode::Char('y'));
        assert_eq!(app.visible_cell(0, 1), "中文-x-x");
        let Mode::Substitute(session) = &app.mode else { panic!() };
        assert_eq!(session.highlight(0, 1).as_slice(), std::slice::from_ref(&(7..8)));
        key(&mut app, KeyCode::Char('n'));
        assert_eq!(app.visible_cell(0, 1), "中文-x-x");
        key(&mut app, KeyCode::Char('y'));
        assert_eq!(app.visible_cell(0, 1), "中文-x-中文");
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(app.visible_cell(0, 1), "x-x-x");
        assert_eq!(app.cursor, (0, 0));
        assert!(!app.history.can_undo());
    }

    #[test]
    fn confirm_reveals_clipped_match_and_empty_insertion_point_in_grid() {
        let mut app = table("key\tvalue\n1\tlong-long-long-long-long-long-中文-target\n");
        for (command, expected) in [(":s/target/new/c", "target"), (":s/$/tail/gc", "▏")] {
            type_command(&mut app, command);
            let mut term = ratatui::Terminal::new(ratatui::backend::TestBackend::new(90, 10)).unwrap();
            term.draw(|frame| super::super::render::draw(frame, &app)).unwrap();
            let row: String = term.backend().buffer().content().chunks(90).nth(1).unwrap()
                .iter().map(|cell| cell.symbol()).collect();
            assert!(row.contains(expected), "{command} {row}");
            key(&mut app, KeyCode::Esc);
        }
    }

    #[test]
    fn substitution_confirms_by_occurrence_with_a_single_undo() {
        let mut app = table("a\tb\nx x\tx\nx\tx\n");
        type_command(&mut app, ":%s/x/y/gc");
        assert!(matches!(app.mode, Mode::Substitute(_)));
        key(&mut app, KeyCode::Char('n'));
        assert_eq!(app.cursor, (0, 0));
        key(&mut app, KeyCode::Char('y'));
        assert_eq!(app.cursor, (0, 1));
        assert_eq!(app.table.cell(0, 0), "x x");
        key(&mut app, KeyCode::Char('l'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.table.row_cells(0), ["x y", "y"]);
        assert_eq!(app.table.row_cells(1), ["x", "x"]);
        assert!(app.history.has_unsaved_export());
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.row_cells(0), ["x x", "x"]);
        assert!(!app.history.has_unsaved_export());

        type_command(&mut app, ":%s/x/y/gc");
        key(&mut app, KeyCode::Char('y'));
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.table.row_cells(0), ["y x", "x"]);
        type_command(&mut app, ":%s/x/z/gc");
        key(&mut app, KeyCode::Char('y'));
        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        assert_eq!(app.table.row_cells(0), ["y x", "x"]);
        type_command(&mut app, ":%s/x/z/gc");
        key(&mut app, KeyCode::Char('n'));
        key(&mut app, KeyCode::Char('a'));
        assert_eq!(app.table.row_cells(0), ["y x", "z"]);
        assert_eq!(app.table.row_cells(1), ["z", "z"]);
    }

    #[test]
    fn confirmation_emphasizes_keys_separately_from_descriptions() {
        use crate::tui::theme::{ThemeMode, theme_for_mode};
        for mode in [ThemeMode::Light, ThemeMode::Dark, ThemeMode::Mono] {
            let theme = theme_for_mode(mode);
            for width in [48, 80, 120] {
                let line = confirmation_keys(width, theme);
                let mut emphasized = Vec::new();
                for span in &line.spans {
                    if span.style.add_modifier.contains(Modifier::BOLD) {
                        assert_eq!(span.style.fg, Some(theme.accent_cyan));
                        emphasized.push(span.content.as_ref());
                    } else if !span.content.trim().is_empty() && width >= 72 {
                        assert_eq!(span.style.fg, Some(theme.fg_primary));
                    }
                }
                let expected = match width {
                    48 => vec!["y", "n", "a", "l", "q"],
                    80 => vec!["y", "n", "a", "l", "q/Esc"],
                    _ => vec!["y", "n", "a", "l", "q/Esc", "^C"],
                };
                assert_eq!(emphasized, expected);
            }
        }
    }

    #[test]
    fn substitution_follows_visual_columns_and_exposes_the_preview() {
        let mut app = table("id\tcontig\tnote\n1\tchr1\tchr1\n2\tchr2\tchr2\n3\tchr3\tchr3\n");
        key(&mut app, KeyCode::Char('l'));
        key(&mut app, KeyCode::Char('v'));
        key(&mut app, KeyCode::Char('j'));
        type_command(&mut app, r":s/^chr\([0-9]\+\)$/\1/gc");
        let backend = ratatui::backend::TestBackend::new(84, 16);
        let mut terminal = ratatui::Terminal::new(backend).unwrap();
        terminal
            .draw(|frame| super::super::render::draw(frame, &app))
            .unwrap();
        let captured = terminal.backend().to_string();
        for expected in ["row 1", "contig", "chr1 → 1", "y replace"] {
            assert!(
                captured.contains(expected),
                "missing {expected:?} in {captured}"
            );
        }

        key(&mut app, KeyCode::Char('a'));
        assert_eq!(app.table.row_cells(0), ["1", "1", "chr1"]);
        assert_eq!(app.table.row_cells(1), ["2", "2", "chr2"]);
        assert_eq!(app.table.row_cells(2), ["3", "chr3", "chr3"]);
    }

    #[test]
    fn substitution_respects_field_boundaries_and_refreshes_numeric_sort_and_filter() {
        let mut app = table("id\n10\n2\n20\n");
        execute_ex_command(&mut app, "filter $id >= 2").unwrap();
        execute_ex_command(&mut app, "sort id:n").unwrap();
        assert_eq!(&*app.view().row_indices, &[1, 0, 2]);
        execute_ex_command(&mut app, "%s/^2$/30/g").unwrap();
        assert_eq!(&*app.view().row_indices, &[0, 2, 1]);
        execute_ex_command(&mut app, "$s/^30$/0/").unwrap();
        assert_eq!(&*app.view().row_indices, &[0, 2]);
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(&*app.view().row_indices, &[0, 2, 1]);

        let mut app = table("x\ty\nfoo\tbar\n");
        execute_ex_command(&mut app, r"%s/foo\s\+bar/invalid/g").unwrap();
        assert!(!app.history.can_undo());
        execute_ex_command(&mut app, r"%s#foo#&/\&$#g").unwrap();
        assert_eq!(app.table.cell(0, 0), "foo/&$");
        execute_ex_command(&mut app, r"s/^\|$/界/g").unwrap();
        assert_eq!(app.table.row_cells(0), ["界foo/&$界", "界bar界"]);
        execute_ex_command(&mut app, r"s#foo/\&\$##g").unwrap();
        assert_eq!(app.table.cell(0, 0), "界界");
    }

    #[test]
    fn substitution_history_retains_trailing_replacement_space() {
        let mut app = table("col\nx\n");
        type_command(&mut app, ":s/x/y ");
        assert_eq!(app.table.cell(0, 0), "y ");
        assert_eq!(app.command_history.last().unwrap(), "s/x/y /");
    }

    #[test]
    fn substitution_edits_sources_and_snapshots_independently() {
        let mut app = table("attributes\tnote\nGene=OLD\tOLD\n");
        execute_ex_command(&mut app, "unpack +attributes:Gene").unwrap();
        execute_ex_command(&mut app, "%s/OLD/NEW/g").unwrap();
        assert_eq!(app.table.row_cells(0), ["Gene=NEW", "NEW", "NEW"]);
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.row_cells(0), ["Gene=OLD", "OLD", "OLD"]);
        execute_ex_command(&mut app, "cut note,Gene").unwrap();
        execute_ex_command(&mut app, "%s/OLD/NEW/g").unwrap();
        assert_eq!(app.table.row_cells(0), ["Gene=OLD", "NEW", "NEW"]);
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.row_cells(0), ["Gene=OLD", "OLD", "OLD"]);
    }
}

#[cfg(test)]
mod follow_up_tests {
    use super::{
        tests::{key, table, type_command},
        *,
    };
    use crate::tui::ex::execute_ex_command;
    use std::fs;

    #[test]
    fn substitution_save_covers_filtered_edits_and_guards_all_quit_paths() {
        let mut app = table("id\tstate\n1\told\n2\tnew\n");
        let temp = tempfile::tempdir().unwrap();
        let out = temp.path().join("partial.tsv");
        execute_ex_command(&mut app, r#"filter $state == "old""#).unwrap();
        execute_ex_command(&mut app, "%s/^old$/new/g").unwrap();
        assert_eq!(app.visible_dims().0, 0);
        assert!(
            app.status_msg
                .as_deref()
                .unwrap()
                .contains("outside current filters")
        );
        for command in ["wq", "x"] {
            assert!(execute_ex_command(&mut app, &format!("{command} {}", out.display())).is_err());
            assert!(!out.exists());
        }
        execute_ex_command(&mut app, &format!("saveas {}", out.display())).unwrap();
        assert_eq!(fs::read_to_string(&out).unwrap(), "id\tstate\n");
        assert!(execute_ex_command(&mut app, "q").is_err());
        key(&mut app, KeyCode::Char('Z'));
        assert_eq!(
            app.handle_key(KeyEvent::new(KeyCode::Char('Z'), KeyModifiers::NONE)),
            AppAction::Continue
        );
        assert_eq!(fs::read_to_string(&out).unwrap(), "id\tstate\n");
        execute_ex_command(&mut app, "clear").unwrap();
        assert_eq!(execute_ex_command(&mut app, "wq").unwrap(), AppAction::Quit);
        assert_eq!(
            fs::read_to_string(&out).unwrap(),
            "id\tstate\n1\tnew\n2\tnew\n"
        );
    }

    #[test]
    fn substitution_checkpoint_covers_restoration_and_invalidates_on_partial_overwrite() {
        let mut app = table("id\tstate\n1\told\n2\tnew\n");
        let temp = tempfile::tempdir().unwrap();
        let out = temp.path().join("saved.tsv");
        execute_ex_command(&mut app, "%s/^old$/changed/g").unwrap();
        execute_ex_command(&mut app, &format!("saveas {}", out.display())).unwrap();
        execute_ex_command(&mut app, "cut id").unwrap();
        assert!(execute_ex_command(&mut app, &format!("w {}", temp.path().display())).is_err());
        assert!(execute_ex_command(&mut app, "w").unwrap_err().contains("Partial view"));
        assert_eq!(fs::read_to_string(&out).unwrap(), "id\tstate\n1\tchanged\n2\tnew\n");
        execute_ex_command(&mut app, "w!").unwrap();
        assert_eq!(fs::read_to_string(&out).unwrap(), "id\n1\n2\n");
        key(&mut app, KeyCode::Char('u'));
        assert!(execute_ex_command(&mut app, "q").is_err());
        execute_ex_command(&mut app, "%s/^changed$/old/g").unwrap();
        assert!(!app.table.has_cell_edits());
        execute_ex_command(&mut app, "cut id").unwrap();
        assert!(execute_ex_command(&mut app, "wq").is_err());
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(execute_ex_command(&mut app, "wq").unwrap(), AppAction::Quit);
        assert_eq!(
            fs::read_to_string(&out).unwrap(),
            "id\tstate\n1\told\n2\tnew\n"
        );
    }

    #[test]
    fn substitution_ranges_preserve_filters_and_reuse_only_the_same_visual_mapping() {
        let mut app = table("s\tsubstitute\nx\ta\nx\tb\nx\tc\nx\td\n");
        execute_ex_command(&mut app, r#"$s == "x""#).unwrap();
        execute_ex_command(&mut app, r"$substitute ~ /./").unwrap();
        execute_ex_command(&mut app, "$s/x/w/").unwrap();
        execute_ex_command(&mut app, "clear").unwrap();
        execute_ex_command(&mut app, "., .+2s/x/y/g").unwrap();
        assert_eq!(app.table.cell(2, 0), "y");
        assert_eq!(app.table.cell(3, 0), "w");
        assert!(execute_ex_command(&mut app, "1-1s/y/z/g").is_err());

        key(&mut app, KeyCode::Char('V'));
        key(&mut app, KeyCode::Char('j'));
        type_command(&mut app, ":s/y/z/g");
        execute_ex_command(&mut app, "'<,'>s/z/v/g").unwrap();
        assert_eq!(app.table.cell(0, 0), "v");
        assert_eq!(app.table.cell(2, 0), "y");
        execute_ex_command(&mut app, "sort s:r").unwrap();
        assert!(execute_ex_command(&mut app, "'<,'>s/v/W/g").is_err());
    }

    #[test]
    fn substitution_vim_modes_are_explicit_and_invalid_patterns_are_atomic() {
        let mut app = table("value\nA\nC\nA|C\nNC_0001.11\nNC_0001X11\n");
        execute_ex_command(&mut app, r"%s/A\|C/X/g").unwrap();
        assert_eq!(
            (
                app.table.cell(0, 0),
                app.table.cell(1, 0),
                app.table.cell(2, 0)
            ),
            ("X".into(), "X".into(), "X|X".into())
        );
        execute_ex_command(&mut app, r"%s/\VNX_0001.11/1/g").unwrap();
        assert_eq!(app.table.cell(3, 0), "1");
        assert_eq!(app.table.cell(4, 0), "NX_0001X11");
        let steps = app.history.step_position();
        assert!(execute_ex_command(&mut app, r"%s/\v(?=X)/Y/g").is_err());
        assert_eq!(steps, app.history.step_position());
        execute_ex_command(&mut app, r"%s/\v^(X)(\|X)$/\2\1/").unwrap();
        assert_eq!(app.table.cell(2, 0), "|XX");
    }

    #[test]
    fn live_substitute_uses_the_range_flags_and_pattern_of_the_draft() {
        let app = table("a\tb\nA C A\tA\nC\tA\n");
        let make = |input| app.substitute_preview(input).unwrap().unwrap();
        let draft = make(r"1s/A\|C");
        let summary = app.substitute_summary(&draft).unwrap();
        assert_eq!(summary.matches, 1);
        assert_eq!(
            draft.row_highlights(&app.table, app.view(), 0, [(0, 20), (1, 20)]),
            [vec![Range { start: 0, end: 1 }], Vec::new()]
        );
        assert_eq!(
            draft.row_highlights(&app.table, app.view(), 1, [(0, 20)]),
            [Vec::<Range<usize>>::new()]
        );

        let all = make(r"1s/A\|C/new/g");
        assert_eq!(app.substitute_summary(&all).unwrap().matches, 4);
        assert_eq!(
            all.row_highlights(&app.table, app.view(), 0, [(0, 20), (1, 20)]),
            [vec![0..1, 2..3, 4..5], vec![Range { start: 0, end: 1 }]]
        );
        assert!(app.substitute_preview("1s/[A").is_err());
        assert!(!app.table.has_cell_edits());
    }

    #[test]
    fn substitution_vim_zero_width_progress_matches_count_and_execution() {
        let mut app = table("seq\naaa\naaa b\nb\n界\n");
        execute_ex_command(&mut app, "%s/a*/X/gn").unwrap();
        assert_eq!(
            app.status_msg.as_deref(),
            Some("5 matches in 4 cells across 4 rows")
        );
        execute_ex_command(&mut app, "%s/a*/X/g").unwrap();
        assert_eq!(app.table.cell(0, 0), "X");
        assert_eq!(app.table.cell(1, 0), "X Xb");
        assert_eq!(app.table.cell(2, 0), "Xb");
        assert_eq!(app.table.cell(3, 0), "X界");
    }

    #[test]
    fn substitution_count_reuses_search_case_and_leaves_data_and_history_untouched() {
        let mut app = table("a\tb\nFoo foo\tFOO\nfoo\tother\n");
        type_command(&mut app, "/foo");
        let cursor = app.cursor;
        let steps = app.history.step_position();
        execute_ex_command(&mut app, r"%s//bar/gnc").unwrap();
        assert_eq!(
            app.status_msg.as_deref(),
            Some("4 matches in 3 cells across 2 rows")
        );
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.cursor, cursor);
        assert_eq!(app.history.step_position(), steps);
        assert!(!app.history.has_unsaved_export());
        execute_ex_command(&mut app, r"%s//bar/gnI").unwrap();
        assert_eq!(
            app.status_msg.as_deref(),
            Some("2 matches in 2 cells across 2 rows")
        );
        execute_ex_command(&mut app, r"%s//bar/gc").unwrap();
        key(&mut app, KeyCode::Char('a'));
        assert_eq!(app.table.row_cells(0), ["Foo bar", "FOO"]);
        assert_eq!(app.table.row_cells(1), ["bar", "other"]);
    }
}
