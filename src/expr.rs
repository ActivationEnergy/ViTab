use std::borrow::Cow;
use std::collections::HashSet;
use std::io::{BufRead, BufReader};
use std::path::Path;
use std::sync::Arc;

use rayon::prelude::*;
use regex::Regex;

use crate::table::{
    BioFormat, DataTable, TABULAR_PROBE_BYTES, detect_bio_format, detect_delimiter,
    open_regular_file, probe_tabular_file, read_tabular_record, record_fields,
};

/// A column reference in a filter expression (`$0`, `$1`, `$NF`, or `$colname` / `${col-name}` / `$"col-name"`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ColRef {
    /// Whole visible row (`$0`), matching across all columns in `col_order`.
    WholeRow,
    /// Visible fields joined by tab, available for regex matching as `$*`.
    RowText,
    /// 1-based visible column index against `col_order`.
    Index(usize),
    /// Last visible column (`$NF`), dynamically resolved to `col_order.last()`.
    Last,
    /// Column header name resolved across all columns (visible first, then hidden).
    Name(String),
}

fn format_unexpected_char(ch: char, pos: usize) -> String {
    match ch {
        '=' => format!("unexpected '=' at byte {pos} (use '==' for equality or '=~' for regex)"),
        '&' => format!("unexpected '&' at byte {pos} (use '&&' or 'and' for logical AND)"),
        '|' => format!("unexpected '|' at byte {pos} (use '||' or 'or' for logical OR)"),
        _ => format!("unexpected character '{ch}' at byte {pos}"),
    }
}

/// Errors produced when lexing, parsing, compiling, or rewriting filter expressions.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ExprError {
    #[error("{0}")]
    Vcf(String),
    #[error("filter preview cancelled")]
    PreviewCancelled,
    #[error("filter expression is empty")]
    Empty,
    #[error("{}", format_unexpected_char(*ch, *pos))]
    UnexpectedChar { pos: usize, ch: char },
    #[error("unterminated string literal starting at byte {pos}")]
    UnterminatedString { pos: usize },
    #[error("invalid column reference at byte {pos}: {detail}")]
    InvalidColRef { pos: usize, detail: String },
    #[error("unexpected token '{found}' at byte {pos}, expected {expected}")]
    UnexpectedToken {
        pos: usize,
        found: String,
        expected: &'static str,
    },
    #[error("unexpected trailing token '{found}' at byte {pos}")]
    TrailingTokens { pos: usize, found: String },
    #[error("unknown column '{name}'{hint}")]
    UnknownColumn { name: String, hint: String },
    #[error("column index ${index} out of bounds (visible columns: {visible_cols})")]
    ColIndexOutOfBounds { index: usize, visible_cols: usize },
    #[error("invalid operand for {op}: {detail}")]
    InvalidOperand { op: &'static str, detail: String },
    #[error("invalid regex '{pattern}': {message}")]
    InvalidRegex { pattern: String, message: String },
    #[error("hidden column ${index} has no header and cannot be preserved")]
    HiddenNoHeaderCol { index: usize },
    #[error("hidden duplicate column ${index} ('{name}') cannot be preserved unambiguously")]
    HiddenDuplicateCol { index: usize, name: String },
    #[error("invalid @file reference at byte {pos}: {detail}")]
    InvalidFileRef { pos: usize, detail: String },
    #[error("failed to read list file '{path}': {detail}")]
    FileRead { path: String, detail: String },
    #[error("failed to build keyword matcher for list file '{path}': {detail}")]
    KeywordMatcherBuild { path: String, detail: String },
    #[error("column '{col}' not found in list file '{path}'{hint}")]
    UnknownFileColumn {
        path: String,
        col: String,
        hint: String,
    },
}

impl ExprError {
    /// Byte offset in the original expression for errors with a source location.
    pub fn byte_position(&self) -> Option<usize> {
        match self {
            Self::UnexpectedChar { pos, .. }
            | Self::UnterminatedString { pos }
            | Self::InvalidColRef { pos, .. }
            | Self::UnexpectedToken { pos, .. }
            | Self::TrailingTokens { pos, .. }
            | Self::InvalidFileRef { pos, .. } => Some(*pos),
            _ => None,
        }
    }
}

/// Compiled filter expression ready for fast sequential or parallel row evaluation.
#[derive(Debug, Clone)]
pub struct CompiledFilter {
    root: CompiledNode,
}

impl CompiledFilter {
    /// Evaluates the compiled filter against a single physical row index.
    pub fn eval_row(&self, table: &DataTable, row_idx: usize) -> bool {
        self.root.eval(table, row_idx)
    }

    /// Evaluates the compiled filter in parallel across `rows`, preserving input order.
    pub fn filter_rows_parallel(&self, table: &DataTable, rows: &[u32]) -> Vec<u32> {
        rows.par_iter()
            .copied()
            .filter(|&row_idx| self.eval_row(table, row_idx as usize))
            .collect()
    }
}

/// Column selector for an external `@file` reference (`:$1`, `:$NF`, `:$gene`, `:${Col Name}`, `:$"Col Name"`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum FileColKey {
    /// Column selected by 1-based index or header name (`quoted = true` forces literal header matching).
    Named { col: String, quoted: bool },
    /// Last column of the external file or Excel sheet (`@file:$NF`).
    Last,
}

impl FileColKey {
    fn describe(&self) -> String {
        match self {
            Self::Last => "$NF".to_string(),
            Self::Named { col, quoted: true } => format!("${{{col}}}"),
            Self::Named { col, quoted: false } => format!("${col}"),
        }
    }
}

/// Cached external `@file` membership sets keyed by `(path, optional_sheet, sheet_quoted, col_key)`.
/// Stored on [`crate::ops::TableView`] / history snapshots so undo/redo beyond the 16-frame row
/// cache reproduces the exact historical result even if the disk file changes or is deleted (F03).
pub type FileListSnapshots = std::collections::HashMap<
    (String, Option<String>, bool, FileColKey),
    Arc<HashSet<String>>,
>;

/// Parses, resolves, and compiles a filter expression against `table` and `col_order`.
pub fn parse_and_compile(
    input: &str,
    table: &DataTable,
    col_order: &[usize],
) -> Result<CompiledFilter, ExprError> {
    let mut snapshots = FileListSnapshots::new();
    parse_and_compile_with_snapshots(input, table, col_order, &mut snapshots)
}

/// Parses, resolves, and compiles a filter expression, reusing any already-frozen `@file`
/// membership snapshots in `snapshots` and recording newly loaded ones (F03).
pub fn parse_and_compile_with_snapshots(
    input: &str,
    table: &DataTable,
    col_order: &[usize],
    snapshots: &mut FileListSnapshots,
) -> Result<CompiledFilter, ExprError> {
    parse_and_compile_with_snapshots_and_rows(input, table, col_order, snapshots, &[])
}

/// Parses, resolves, and compiles a filter expression using `sample_rows` (when non-empty)
/// to scope column-level KV dialect inference for `has_kv()` so it matches the active filtered view.
pub fn parse_and_compile_with_snapshots_and_rows(
    input: &str,
    table: &DataTable,
    col_order: &[usize],
    snapshots: &mut FileListSnapshots,
    sample_rows: &[u32],
) -> Result<CompiledFilter, ExprError> {
    compile_filter(input, table, col_order, snapshots, sample_rows, false)
}

pub(crate) fn compile_filter(
    input: &str,
    table: &DataTable,
    col_order: &[usize],
    snapshots: &mut FileListSnapshots,
    sample_rows: &[u32],
    parallel_numeric: bool,
) -> Result<CompiledFilter, ExprError> {
    compile_filter_with_cancel(input, table, col_order, snapshots, sample_rows, parallel_numeric, None)
}

pub(crate) fn check_preview_cancel(cancel: Option<&dyn Fn() -> bool>) -> Result<(), ExprError> {
    if cancel.is_some_and(|stale| stale()) {
        Err(ExprError::PreviewCancelled)
    } else {
        Ok(())
    }
}

pub(crate) fn filter_is_row_local(input: &str) -> bool {
    fn row_local(expr: &Expr) -> bool {
        match expr {
            Expr::And(items) | Expr::Or(items) => items.iter().all(row_local),
            Expr::Not(inner) => row_local(inner),
            Expr::IsNa(col) | Expr::InList { col, .. } => !matches!(col, ColRef::WholeRow),
            Expr::Compare { lhs, rhs, .. } => match (lhs, rhs) {
                (Operand::Col(col), Operand::Lit(_)) | (Operand::Lit(_), Operand::Col(col)) => {
                    !matches!(col, ColRef::WholeRow)
                }
                _ => false,
            },
            Expr::HasKv { .. } | Expr::InFile { .. } => false,
        }
    }

    tokenize(input).is_ok_and(|tokens| Parser::new(&tokens).parse().is_ok_and(|expr| row_local(&expr)))
}

pub(crate) fn filter_uses_external_file(input: &str) -> Result<bool, ExprError> {
    if crate::vcf_filter::rule_body(input).is_some() {
        return Ok(false);
    }
    Ok(tokenize(input)?
        .iter()
        .any(|token| matches!(token.kind, TokenKind::FileRef { .. })))
}

/// Compare only lists referenced by this rule. A popped rule can leave its
/// snapshot behind while other lists are still in use.
pub(crate) fn same_filter_lists(input: &str, before: &FileListSnapshots, after: &FileListSnapshots) -> bool {
    if !input.contains('@') || crate::vcf_filter::rule_body(input).is_some() {
        return true;
    }
    tokenize(input).is_ok_and(|tokens| tokens.into_iter().all(|token| {
        let TokenKind::FileRef { path, sheet, sheet_quoted, col } = token.kind else {
            return true;
        };
        let key = (path, sheet, sheet_quoted, col);
        before.get(&key).is_some_and(|values| after.get(&key) == Some(values))
    }))
}

/// Rewrite only path fields of parsed external references. Other tokens retain their original text.
pub(crate) fn map_external_filter_paths(
    input: &str,
    mut map: impl FnMut(&str) -> Option<String>,
) -> std::borrow::Cow<'_, str> {
    if !input.contains('@') {
        return input.into();
    }
    let Ok(tokens) = tokenize(input) else {
        return input.into();
    };
    let mut rewritten = String::new();
    let mut previous_end = 0;
    for token in tokens {
        let TokenKind::FileRef { path, .. } = token.kind else {
            continue;
        };
        let Some(mapped) = map(&path) else { continue };
        let start = token.start + 1;
        let quote = input.as_bytes()[start];
        let end = if matches!(quote, b'\'' | b'"') {
            let Ok((_, end)) = scan_quoted_string(input, start, quote) else {
                continue;
            };
            end
        } else {
            start + path.len()
        };
        rewritten.push_str(&input[previous_end..start]);
        rewritten.push('"');
        rewritten.push_str(&escape_filter_str(&mapped));
        rewritten.push('"');
        previous_end = end;
    }
    if previous_end == 0 {
        return input.into();
    }
    rewritten.push_str(&input[previous_end..]);
    rewritten.into()
}

pub(crate) fn compile_filter_with_cancel(
    input: &str,
    table: &DataTable,
    col_order: &[usize],
    snapshots: &mut FileListSnapshots,
    sample_rows: &[u32],
    parallel_numeric: bool,
    cancel: Option<&dyn Fn() -> bool>,
) -> Result<CompiledFilter, ExprError> {
    check_preview_cancel(cancel)?;
    let tokens = tokenize(input)?;
    let ast = Parser::new(&tokens).parse()?;
    if tokens.iter().any(|token| matches!(token.kind, TokenKind::FileRef { .. })) {
        compile_ast(&ast, table, col_order, &mut CompileMode::ValidateOnly)?;
    }
    let mut pending = FileListSnapshots::new();
    let mut mode = CompileMode::Compile {
        snapshots,
        pending: &mut pending,
        sample_rows,
        parallel_numeric,
        cancel,
    };
    let root = compile_ast(&ast, table, col_order, &mut mode);
    check_preview_cancel(cancel)?;
    let root = root?;
    snapshots.extend(pending);
    Ok(CompiledFilter { root })
}

/// Validates syntax, column references, and regex patterns without computing `numeric_col` caches
/// or reading external `@file` datasets.
pub fn validate_syntax(
    input: &str,
    table: &DataTable,
    col_order: &[usize],
) -> Result<(), ExprError> {
    if let Some(body) = crate::vcf_filter::rule_body(input) {
        return crate::vcf_filter::Query::compile(body, table).map(|_| ()).map_err(ExprError::Vcf);
    }
    let tokens = tokenize(input)?;
    let ast = Parser::new(&tokens).parse()?;
    let mut mode = CompileMode::ValidateOnly;
    let _ = compile_ast(&ast, table, col_order, &mut mode)?;
    Ok(())
}

/// During typing a missing operator can hide an earlier column typo. Keep the
/// parser's incomplete result for valid prefixes and for non-column operands.
pub(crate) fn validate_draft(
    input: &str, table: &DataTable, col_order: &[usize],
) -> Result<(), ExprError> {
    let result = validate_syntax(input, table, col_order);
    if let Err(ExprError::UnexpectedToken { pos, .. }) = &result
        && *pos == input.trim_end().len()
        && let Some(Token { kind: TokenKind::Col(col), start, end }) = tokenize(input)?.pop()
        && matches!(col, ColRef::Name(_) | ColRef::Index(_))
    {
        if let ColRef::Name(name) = &col
            && end == input.len()
            && !input[start + 1..].starts_with(['{', '"'])
            && ("NF".starts_with(name) || (0..table.num_cols()).any(|c| {
                table.col_name(c).is_some_and(|header| header.starts_with(name))
            }))
        {
            return result;
        }
        resolve_col(&col, table, col_order)?;
    }
    result
}

/// Locate a definite error in a partially typed filter. Reuse lexer boundaries
/// so a quoted value resembling a column never attracts the underline.
pub(crate) fn draft_error_span(input: &str, err: &ExprError) -> Option<std::ops::Range<usize>> {
    use ExprError::*;
    let input = input.trim_end();
    match err {
        Empty | UnterminatedString { .. } => None,
        InvalidFileRef { .. } => None, // the file and its column may still be incomplete
        InvalidColRef { pos, .. } if input.get(*pos..).is_some_and(|tail| {
            tail == "$" || (tail.starts_with("${") && !tail.contains('}'))
        }) => None,
        UnexpectedChar { pos, ch: '=' | '&' | '|' } if pos + 1 == input.len() => None,
        UnknownColumn { .. } | ColIndexOutOfBounds { .. } => {
            let token = tokenize(input).ok()?.into_iter().find(|token| match (&token.kind, err) {
                (TokenKind::Col(ColRef::Name(col)), UnknownColumn { name, .. }) => col == name,
                (TokenKind::Col(ColRef::Index(col)), ColIndexOutOfBounds { index, .. }) => col == index,
                _ => false,
            })?;
            Some(token.start..token.end)
        }
        _ => {
            let Some(start) = err.byte_position() else { return Some(0..input.len()) };
            let tail = input.get(start..)?;
            let ch = tail.chars().next()?;
            if ["contains", "in", "not", "and", "or", "!=", "!~"]
                .iter().any(|word| word.starts_with(&tail.to_ascii_lowercase()) && word.len() > tail.len())
            {
                return None;
            }
            let end = tokenize(input).ok()
                .and_then(|tokens| tokens.into_iter().find(|t| t.start == start))
                .map_or(start + ch.len_utf8(), |t| t.end);
            Some(start..end)
        }
    }
}

/// Returns `true` if `expr` references `$NF` (`ColRef::Last`).
pub fn expr_uses_last_col(expr: &str) -> bool {
    tokenize(expr)
        .map(|tokens| {
            tokens
                .iter()
                .any(|t| matches!(t.kind, TokenKind::Col(ColRef::Last)))
        })
        .unwrap_or(false)
}

/// Returns `true` if `expr` depends on the visible column projection via `$0` or `$*`.
pub fn expr_uses_whole_row(expr: &str) -> bool {
    tokenize(expr)
        .map(|tokens| {
            tokens
                .iter()
                .any(|t| matches!(t.kind, TokenKind::Col(ColRef::WholeRow | ColRef::RowText)))
        })
        .unwrap_or(false)
}

/// Rewrites positional `$N` column references when `col_order` changes.
///
/// Unique header names become `$colname` (or `${col-name}` / `$"col-name"`), while duplicate
/// headers and headerless columns are updated to `$new_N` if still visible or rejected if hidden.
pub fn rewrite_positional_refs(
    expr: &str,
    table: &DataTable,
    old_col_order: &[usize],
    new_col_order: &[usize],
) -> Result<String, ExprError> {
    if crate::vcf_filter::rule_body(expr).is_some() {
        return Ok(expr.to_owned());
    }
    let tokens = tokenize(expr)?;

    let mut out = String::with_capacity(expr.len());
    let mut last_end = 0usize;

    for tok in &tokens {
        if let TokenKind::Col(ColRef::Index(idx)) = tok.kind {
            if idx == 0 || idx > old_col_order.len() {
                return Err(ExprError::ColIndexOutOfBounds {
                    index: idx,
                    visible_cols: old_col_order.len(),
                });
            }
            let phys_col = old_col_order[idx - 1];
            let replacement = format_rewritten_col(idx, phys_col, table, new_col_order)?;
            out.push_str(&expr[last_end..tok.start]);
            out.push_str(&replacement);
            last_end = tok.end;
        } else if let TokenKind::Col(ColRef::Name(ref name)) = tok.kind {
            // F02: If a duplicate column name resolved to `old_phys` before the layout change and
            // would silently rebind to a different physical column (or disappear) under `new_col_order`,
            // preserve the original physical column binding by rewriting to positional `$N` (or
            // returning `HiddenDuplicateCol` so CLI freezes prior rows / TUI rejects ambiguously).
            if let Some(old_phys) = table.resolve_col_by_name(name, old_col_order)
                && unique_col_name(table, old_phys).is_none()
                && table.resolve_col_by_name(name, new_col_order) != Some(old_phys)
            {
                let old_idx = old_col_order
                    .iter()
                    .position(|&p| p == old_phys)
                    .map_or(old_phys + 1, |p| p + 1);
                let replacement = format_rewritten_col(old_idx, old_phys, table, new_col_order)?;
                out.push_str(&expr[last_end..tok.start]);
                out.push_str(&replacement);
                last_end = tok.end;
            }
        }
    }

    out.push_str(&expr[last_end..]);
    Ok(out)
}

#[derive(PartialEq, Eq)]
pub(crate) enum ColumnFilterScope {
    ColumnOnly,
    Shared,
    Other,
}

pub(crate) fn filter_scope_for_column(
    expression: &str,
    table: &DataTable,
    visible: &[usize],
    column: usize,
) -> ColumnFilterScope {
    let Ok(tokens) = tokenize(expression) else { return ColumnFilterScope::Other };
    let mut current = false;
    let mut other = false;
    for token in tokens {
        if let TokenKind::Col(reference) = token.kind {
            if matches!(reference, ColRef::WholeRow | ColRef::RowText) {
                return ColumnFilterScope::Shared;
            }
            if resolve_col(&reference, table, visible).ok() == Some(column) {
                current = true;
            } else {
                other = true;
            }
        }
    }
    match (current, other) {
        (true, false) => ColumnFilterScope::ColumnOnly,
        (true, true) => ColumnFilterScope::Shared,
        _ => ColumnFilterScope::Other,
    }
}

/// Whole-row predicates depend on the ordered projection. Base slots are
/// identified by their position; only derived columns need creation tokens.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SuspendedProjection {
    columns: Vec<usize>,
    base_end: usize,
    extras: Vec<(usize, crate::table::ColumnIdentity)>,
}

impl SuspendedProjection {
    fn capture(table: &DataTable, columns: &[usize]) -> Self {
        let mut base_end = 0;
        let mut extras = Vec::new();
        for &col in columns {
            if col < table.base_num_cols() {
                base_end = base_end.max(col + 1);
            } else {
                extras.push((col, crate::table::ColumnIdentity::capture(table, col)));
            }
        }
        Self { columns: columns.to_vec(), base_end, extras }
    }

    fn matches(&self, table: &DataTable, columns: &[usize]) -> bool {
        self.columns == columns && self.base_end <= table.base_num_cols()
            && self.extras.iter().all(|(col, field)| field.matches_physical(table, *col))
    }
}

/// References in a disabled expression that could not be rewritten. An
/// unbound rule must be replaced explicitly before it can run again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum SuspendedFilter {
    Fields {
        fields: Vec<(ColRef, usize, crate::table::ColumnIdentity)>,
        projection: Option<Arc<SuspendedProjection>>,
    },
    Reselect,
}

impl SuspendedFilter {
    pub(crate) fn capture(expr: &str, table: &DataTable, columns: &[usize]) -> Self {
        let Ok(tokens) = tokenize(expr) else { return Self::Reselect };
        let mut fields = Vec::new();
        let mut projection = None;
        for token in tokens {
            if let TokenKind::Col(reference) = token.kind {
                if matches!(reference, ColRef::WholeRow | ColRef::RowText) {
                    projection.get_or_insert_with(|| Arc::new(SuspendedProjection::capture(table, columns)));
                    continue;
                }
                let Ok(col) = resolve_col(&reference, table, columns) else {
                    return Self::Reselect;
                };
                fields.push((reference, col, crate::table::ColumnIdentity::capture(table, col)));
            }
        }
        Self::Fields { fields, projection }
    }

    pub(crate) fn shift_columns(&mut self, start: usize, count: usize) {
        let Self::Fields { fields, projection } = self else { return };
        let shift = |col: &mut usize| {
            if *col >= start {
                *col += count;
            }
        };
        for (_, col, _) in fields {
            shift(col);
        }
        if let Some(projection) = projection {
            let old = Arc::make_mut(projection);
            if old.base_end > start {
                old.base_end += count;
            }
            old.columns.iter_mut().for_each(shift);
            for (col, _) in &mut old.extras {
                shift(col);
            }
        }
    }

    /// Never interpret a stale $N against the intervening projection.
    pub(crate) fn restore(&self, expr: &str, table: &DataTable, columns: &[usize]) -> Option<String> {
        let Self::Fields { fields, projection } = self else { return None };
        if projection.as_ref().is_some_and(|old| !old.matches(table, columns)) {
            return None;
        }
        let mut fields = fields.iter();
        let mut result = String::with_capacity(expr.len());
        let mut previous = 0;
        for token in tokenize(expr).ok()? {
            let TokenKind::Col(reference) = token.kind else { continue };
            if matches!(reference, ColRef::WholeRow | ColRef::RowText) {
                projection.as_ref()?;
                continue;
            }
            let (original, col, identity) = fields.next()?;
            if !identity.matches_physical(table, *col) || original != &reference {
                return None;
            }
            if reference == ColRef::Last {
                if columns.last() != Some(col) {
                    return None;
                }
                continue;
            }
            result.push_str(&expr[previous..token.start]);
            result.push_str(&format_col_expr_ref(*col, table, columns)?);
            previous = token.end;
        }
        if fields.next().is_some() {
            return None;
        }
        result.push_str(&expr[previous..]);
        Some(result)
    }
}

/// Keeps named, numeric and last-column filter references bound to the same physical fields.
pub(crate) fn rebind_filter_columns(
    expression: &str,
    old: &DataTable,
    new: &DataTable,
    old_cols: &[usize],
    new_cols: &[usize],
) -> Result<String, ExprError> {
    let tokens = tokenize(expression)?;
    let mut result = String::with_capacity(expression.len());
    let mut previous = 0;
    for token in tokens {
        let TokenKind::Col(reference) = token.kind else { continue };
        if matches!(reference, ColRef::WholeRow | ColRef::RowText) {
            if old_cols != new_cols {
                return Err(ExprError::InvalidOperand {
                    op: "$0/$*",
                    detail: "the visible columns of a whole-row filter would change".to_string(),
                });
            }
            continue;
        }
        let original = resolve_col(&reference, old, old_cols)?;
        if resolve_col(&reference, new, new_cols).ok() == Some(original) {
            continue;
        }
        let replacement = format_col_expr_ref(original, new, new_cols)
            .filter(|_| original < new.num_cols())
            .ok_or_else(|| ExprError::InvalidOperand {
                op: "header",
                detail: format!("column {} has no usable reference after the header change", original + 1),
            })?;
        result.push_str(&expression[previous..token.start]);
        result.push_str(&replacement);
        previous = token.end;
    }
    result.push_str(&expression[previous..]);
    Ok(result)
}

/// Returns `Some(name)` when `phys_col` has a non-empty column name that is unique across
/// all physical columns `0..table.num_cols()` (including derived/unpacked columns on `-H` tables).
pub fn unique_col_name(table: &DataTable, phys_col: usize) -> Option<&str> {
    let name = table.col_name(phys_col)?;
    if name.is_empty() {
        return None;
    }
    let count = (0..table.num_cols())
        .filter(|&c| table.col_name(c) == Some(name))
        .count();
    (count == 1).then_some(name)
}

fn format_rewritten_col(
    old_idx: usize,
    phys_col: usize,
    table: &DataTable,
    new_col_order: &[usize],
) -> Result<String, ExprError> {
    if let Some(name) = unique_col_name(table, phys_col) {
        return Ok(format_named_col_ref(name));
    }
    if let Some(name) = table.col_name(phys_col)
        && !name.is_empty()
    {
        return match new_col_order.iter().position(|&p| p == phys_col) {
            Some(new_pos) => Ok(format!("${}", new_pos + 1)),
            None => Err(ExprError::HiddenDuplicateCol {
                index: old_idx,
                name: name.to_string(),
            }),
        };
    }

    match new_col_order.iter().position(|&p| p == phys_col) {
        Some(new_pos) => Ok(format!("${}", new_pos + 1)),
        None => Err(ExprError::HiddenNoHeaderCol { index: old_idx }),
    }
}

/// Formats a column reference (`$colname`, `${col-name}`, `$"col-name"`, or positional `$N`
/// for duplicate/headerless columns) against `table` and `col_order`.
pub fn format_col_expr_ref(
    phys_col: usize,
    table: &DataTable,
    col_order: &[usize],
) -> Option<String> {
    if let Some(name) = unique_col_name(table, phys_col) {
        return Some(format_named_col_ref(name));
    }
    col_order
        .iter()
        .position(|&p| p == phys_col)
        .map(|pos| format!("${}", pos + 1))
}

/// Formats a column header name into a filter column reference (`$name`, `${name}`, or `$"name"`).
pub fn format_named_col_ref(name: &str) -> String {
    if is_simple_ident(name) {
        format!("${name}")
    } else if !name.is_empty() && !name.contains(['}', '\n', '\r', '\\']) {
        format!("${{{name}}}")
    } else {
        let mut escaped = String::with_capacity(name.len() + 4);
        escaped.push_str("$\"");
        escaped.push_str(&escape_filter_str(name));
        escaped.push('"');
        escaped
    }
}

/// Escapes special characters inside a double-quoted filter string literal.
pub fn escape_filter_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => out.push(ch),
        }
    }
    out
}

fn is_simple_ident(s: &str) -> bool {
    if s == "NF" {
        return false;
    }
    let mut bytes = s.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    bytes.all(|b| b.is_ascii_alphanumeric() || b == b'_')
}

// ---------------------------------------------------------------------------
// Lexer
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct Token {
    kind: TokenKind,
    start: usize,
    end: usize,
}

#[derive(Debug, Clone, PartialEq)]
enum TokenKind {
    Col(ColRef),
    QuotedStr(String),
    Number { raw: String, val: f64 },
    Na,
    Bareword(String),
    FileRef {
        path: String,
        sheet: Option<String>,
        sheet_quoted: bool,
        col: FileColKey,
    },
    LParen,
    RParen,
    LBracket,
    RBracket,
    Comma,
    Not,
    IsNa,
    HasKv,
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    RegexEq,
    RegexNe,
    Contains,
    And,
    Or,
}

impl TokenKind {
    fn describe(&self) -> String {
        match self {
            TokenKind::Col(ColRef::WholeRow) => "$0".to_string(),
            TokenKind::Col(ColRef::RowText) => "$*".to_string(),
            TokenKind::Col(ColRef::Index(i)) => format!("${i}"),
            TokenKind::Col(ColRef::Last) => "$NF".to_string(),
            TokenKind::Col(ColRef::Name(n)) => format!("${{{n}}}"),
            TokenKind::QuotedStr(s) => format!("\"{s}\""),
            TokenKind::Number { raw, .. } => raw.clone(),
            TokenKind::Na => "NA".to_string(),
            TokenKind::Bareword(s) => s.clone(),
            TokenKind::FileRef {
                path,
                sheet: Some(s),
                col,
                ..
            } => format!("@{path}#{s}:{}", col.describe()),
            TokenKind::FileRef {
                path,
                sheet: None,
                col,
                ..
            } => format!("@{path}:{}", col.describe()),
            TokenKind::LParen => "(".to_string(),
            TokenKind::RParen => ")".to_string(),
            TokenKind::LBracket => "[".to_string(),
            TokenKind::RBracket => "]".to_string(),
            TokenKind::Comma => ",".to_string(),
            TokenKind::Not => "!".to_string(),
            TokenKind::IsNa => "is_na".to_string(),
            TokenKind::HasKv => "has_kv".to_string(),
            TokenKind::Eq => "==".to_string(),
            TokenKind::Ne => "!=".to_string(),
            TokenKind::Gt => ">".to_string(),
            TokenKind::Ge => ">=".to_string(),
            TokenKind::Lt => "<".to_string(),
            TokenKind::Le => "<=".to_string(),
            TokenKind::RegexEq => "=~".to_string(),
            TokenKind::RegexNe => "!~".to_string(),
            TokenKind::Contains => "contains".to_string(),
            TokenKind::And => "&&".to_string(),
            TokenKind::Or => "||".to_string(),
        }
    }
}

fn tokenize(input: &str) -> Result<Vec<Token>, ExprError> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = 0;
    let mut tokens: Vec<Token> = Vec::new();

    while i < len {
        let b = bytes[i];
        if b.is_ascii_whitespace() {
            i += 1;
            continue;
        }

        let start = i;
        let kind = match b {
            b'(' => {
                i += 1;
                TokenKind::LParen
            }
            b')' => {
                i += 1;
                TokenKind::RParen
            }
            b'[' => {
                i += 1;
                TokenKind::LBracket
            }
            b']' => {
                i += 1;
                TokenKind::RBracket
            }
            b',' => {
                i += 1;
                TokenKind::Comma
            }
            b'&' => {
                if bytes.get(i + 1) == Some(&b'&') {
                    i += 2;
                    TokenKind::And
                } else {
                    return Err(ExprError::UnexpectedChar { pos: i, ch: '&' });
                }
            }
            b'|' => {
                if bytes.get(i + 1) == Some(&b'|') {
                    i += 2;
                    TokenKind::Or
                } else {
                    return Err(ExprError::UnexpectedChar { pos: i, ch: '|' });
                }
            }
            b'=' => match bytes.get(i + 1) {
                Some(&b'=') => {
                    i += 2;
                    TokenKind::Eq
                }
                Some(&b'~') => {
                    i += 2;
                    TokenKind::RegexEq
                }
                _ => return Err(ExprError::UnexpectedChar { pos: i, ch: '=' }),
            },
            b'!' => match bytes.get(i + 1) {
                Some(&b'=') => {
                    i += 2;
                    TokenKind::Ne
                }
                Some(&b'~') => {
                    i += 2;
                    TokenKind::RegexNe
                }
                _ => {
                    i += 1;
                    TokenKind::Not
                }
            },
            b'>' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    i += 2;
                    TokenKind::Ge
                } else {
                    i += 1;
                    TokenKind::Gt
                }
            }
            b'<' => {
                if bytes.get(i + 1) == Some(&b'=') {
                    i += 2;
                    TokenKind::Le
                } else {
                    i += 1;
                    TokenKind::Lt
                }
            }
            b'~' => {
                i += 1;
                TokenKind::RegexEq
            }
            b'/' if tokens
                .last()
                .is_some_and(|t| matches!(t.kind, TokenKind::RegexEq | TokenKind::RegexNe)) =>
            {
                let (pattern, next_i) = scan_slash_regex(input, i)?;
                i = next_i;
                TokenKind::QuotedStr(pattern)
            }
            b'$' => {
                let (col_ref, next_i) = scan_col_ref(input, i)?;
                i = next_i;
                TokenKind::Col(col_ref)
            }
            b'@' => {
                let (path, sheet, sheet_quoted, col, next_i) = scan_file_ref(input, i)?;
                i = next_i;
                TokenKind::FileRef {
                    path,
                    sheet,
                    sheet_quoted,
                    col,
                }
            }
            b'"' | b'\'' => {
                let (s, next_i) = scan_quoted_string(input, i, b)?;
                i = next_i;
                TokenKind::QuotedStr(s)
            }
            _ if is_bareword_byte(b) => {
                while i < len && is_bareword_byte(bytes[i]) {
                    i += 1;
                }
                let word = &input[start..i];
                classify_word(word)
            }
            _ => {
                let ch = input[i..].chars().next().unwrap_or('\0');
                return Err(ExprError::UnexpectedChar { pos: i, ch });
            }
        };

        tokens.push(Token {
            kind,
            start,
            end: i,
        });
    }

    Ok(tokens)
}

fn is_bareword_byte(b: u8) -> bool {
    !b.is_ascii_whitespace()
        && !matches!(
            b,
            b'(' | b')'
                | b'['
                | b']'
                | b'"'
                | b'\''
                | b'$'
                | b'!'
                | b'='
                | b'<'
                | b'>'
                | b'&'
                | b'|'
                | b'~'
                | b'{'
                | b'}'
                | b','
        )
}

fn classify_word(word: &str) -> TokenKind {
    if word.eq_ignore_ascii_case("not") {
        return TokenKind::Not;
    }
    match word {
        "and" | "AND" => TokenKind::And,
        "or" | "OR" => TokenKind::Or,
        "contains" => TokenKind::Contains,
        "is_na" => TokenKind::IsNa,
        "has_kv" => TokenKind::HasKv,
        "NA" => TokenKind::Na,
        _ => {
            if let Some(val) = parse_finite_numeric_literal(word) {
                TokenKind::Number {
                    raw: word.to_string(),
                    val,
                }
            } else {
                TokenKind::Bareword(word.to_string())
            }
        }
    }
}

fn parse_finite_numeric_literal(s: &str) -> Option<f64> {
    let b = s.as_bytes();
    let starts_numeric = match b.first() {
        Some(c) if c.is_ascii_digit() => true,
        Some(b'+') | Some(b'-') => match b.get(1) {
            Some(c) if c.is_ascii_digit() => true,
            Some(b'.') => b.get(2).is_some_and(u8::is_ascii_digit),
            _ => false,
        },
        Some(b'.') => b.get(1).is_some_and(u8::is_ascii_digit),
        _ => false,
    };
    if !starts_numeric {
        return None;
    }
    let v = s.parse::<f64>().ok()?;
    if !v.is_finite() || crate::table::numeric_underflows_to_zero(s, v) {
        return None;
    }
    Some(v)
}

pub(crate) fn scan_col_ref(input: &str, dollar_pos: usize) -> Result<(ColRef, usize), ExprError> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let next = dollar_pos + 1;
    if next >= len {
        return Err(ExprError::InvalidColRef {
            pos: dollar_pos,
            detail: "expected column index or name after '$'".to_string(),
        });
    }

    match bytes[next] {
        b'*' => Ok((ColRef::RowText, next + 1)),
        b'{' => {
            let mut i = next + 1;
            let mut name = String::new();
            while i < len {
                let b = bytes[i];
                if b == b'}' {
                    if name.is_empty() {
                        return Err(ExprError::InvalidColRef {
                            pos: dollar_pos,
                            detail: "empty column name in '${}'".to_string(),
                        });
                    }
                    return Ok((ColRef::Name(name), i + 1));
                } else if b == b'\\' && i + 1 < len && matches!(bytes[i + 1], b'}' | b'\\') {
                    name.push(bytes[i + 1] as char);
                    i += 2;
                } else {
                    let Some(ch) = input[i..].chars().next() else {
                        break;
                    };
                    name.push(ch);
                    i += ch.len_utf8();
                }
            }
            Err(ExprError::InvalidColRef {
                pos: dollar_pos,
                detail: "unclosed '${...}' column reference".to_string(),
            })
        }
        b'"' => {
            let (name, end_i) = scan_quoted_string(input, next, b'"')?;
            Ok((ColRef::Name(name), end_i))
        }
        b if b.is_ascii_digit() => {
            let mut i = next;
            while i < len && bytes[i].is_ascii_digit() {
                i += 1;
            }
            if i < len && (bytes[i].is_ascii_alphabetic() || bytes[i] == b'_') {
                return Err(ExprError::InvalidColRef {
                    pos: dollar_pos,
                    detail: "column names starting with digits must use ${...} or $\"...\""
                        .to_string(),
                });
            }
            let idx = input[next..i]
                .parse::<usize>()
                .map_err(|_| ExprError::InvalidColRef {
                    pos: dollar_pos,
                    detail: "column index overflow".to_string(),
                })?;
            if idx == 0 {
                return Ok((ColRef::WholeRow, i));
            }
            Ok((ColRef::Index(idx), i))
        }
        b if b.is_ascii_alphabetic() || b == b'_' => {
            let mut i = next + 1;
            while i < len && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            let ident = &input[next..i];
            if ident == "NF" {
                Ok((ColRef::Last, i))
            } else {
                Ok((ColRef::Name(ident.to_string()), i))
            }
        }
        _ => Err(ExprError::InvalidColRef {
            pos: dollar_pos,
            detail: "invalid character after '$'".to_string(),
        }),
    }
}

pub(crate) fn scan_quoted_string(input: &str, quote_pos: usize, quote: u8) -> Result<(String, usize), ExprError> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = quote_pos + 1;
    let mut out = String::new();

    while i < len {
        let b = bytes[i];
        if b == quote {
            return Ok((out, i + 1));
        }
        if b == b'\\' && i + 1 < len {
            let esc = bytes[i + 1];
            match esc {
                b'\\' => {
                    out.push('\\');
                    i += 2;
                    continue;
                }
                b if b == quote => {
                    out.push(quote as char);
                    i += 2;
                    continue;
                }
                b'n' if quote == b'"' => {
                    out.push('\n');
                    i += 2;
                    continue;
                }
                b'r' if quote == b'"' => {
                    out.push('\r');
                    i += 2;
                    continue;
                }
                b't' if quote == b'"' => {
                    out.push('\t');
                    i += 2;
                    continue;
                }
                _ => {
                    // Preserve unknown escapes (such as regex `\d`, `\s`, `\.`).
                    out.push('\\');
                    let Some(ch) = input[i + 1..].chars().next() else {
                        break;
                    };
                    out.push(ch);
                    i += 1 + ch.len_utf8();
                    continue;
                }
            }
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }

    Err(ExprError::UnterminatedString { pos: quote_pos })
}

/// Scans a `/pattern/` or `/pattern/i` regex literal, unescaping `\/` while preserving regex escapes (e.g. `\d`).
pub(crate) fn scan_slash_regex(input: &str, slash_pos: usize) -> Result<(String, usize), ExprError> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = slash_pos + 1;
    let mut out = String::new();

    while i < len {
        let b = bytes[i];
        if b == b'/' {
            let next = i + 1;
            let mut flag_end = next;
            while flag_end < len
                && (bytes[flag_end].is_ascii_alphanumeric() || bytes[flag_end] == b'_')
            {
                flag_end += 1;
            }
            if flag_end > next {
                let flags = &input[next..flag_end];
                if flags == "i" {
                    return Ok((format!("(?i){out}"), flag_end));
                }
                return Err(ExprError::InvalidRegex {
                    pattern: out,
                    message: format!(
                        "unsupported regex flag '/{flags}' (only '/i' case-insensitive flag is supported)"
                    ),
                });
            }
            return Ok((out, next));
        }
        if b == b'\\' && i + 1 < len {
            let next = bytes[i + 1];
            if next == b'/' {
                out.push('/');
                i += 2;
                continue;
            }
            out.push('\\');
            let Some(ch) = input[i + 1..].chars().next() else {
                break;
            };
            out.push(ch);
            i += 1 + ch.len_utf8();
            continue;
        }
        let Some(ch) = input[i..].chars().next() else {
            break;
        };
        out.push(ch);
        i += ch.len_utf8();
    }

    Err(ExprError::UnterminatedString { pos: slash_pos })
}

const MISSING_FILE_COL_MSG: &str =
    "@file requires an explicit column selector (e.g. @file.tsv:$col, @file.txt:$1, @file.tsv:$NF, or @book.xlsx#Sheet2:$col)";

fn split_bare_excel_sheet(lhs: &str) -> (String, Option<String>) {
    // Scan `#` positions left-to-right for a prefix that is an Excel path so both:
    // - non-Excel filenames containing literal `#` (e.g. `foo#1.tsv`) stay untouched, and
    // - Excel sheet names containing `#` (e.g. `book.xlsx#Sheet#2`) split after `.xlsx`!
    for (pos, _) in lhs.match_indices('#') {
        let path_part = &lhs[..pos];
        if !path_part.is_empty() && crate::excel::is_excel_path(Path::new(path_part)) {
            return (path_part.to_string(), Some(lhs[pos + 1..].to_string()));
        }
    }
    (lhs.to_string(), None)
}

type ScannedFileRef = (String, Option<String>, bool, FileColKey, usize);

fn scan_file_ref(input: &str, at_pos: usize) -> Result<ScannedFileRef, ExprError> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    let mut i = at_pos + 1;
    if i >= len {
        return Err(ExprError::InvalidFileRef {
            pos: at_pos,
            detail: "expected file path after '@'".to_string(),
        });
    }

    // Case 1: Quoted file path: @"my file.xlsx"#"My Sheet":${Gene Name} or @"my file.tsv":$NF
    if matches!(bytes[i], b'"' | b'\'') {
        let (path, next_i) = scan_quoted_string(input, i, bytes[i])?;
        if path.is_empty() {
            return Err(ExprError::InvalidFileRef {
                pos: at_pos,
                detail: "file path cannot be empty".to_string(),
            });
        }
        i = next_i;
        let mut sheet = None;
        let mut sheet_quoted = false;
        if bytes.get(i) == Some(&b'#') {
            i += 1;
            let (s, sq, sheet_end) = scan_file_sheet_suffix(input, i, at_pos)?;
            sheet = Some(s);
            sheet_quoted = sq;
            i = sheet_end;
        }
        if bytes.get(i) != Some(&b':') {
            return Err(ExprError::InvalidFileRef {
                pos: at_pos,
                detail: MISSING_FILE_COL_MSG.to_string(),
            });
        }
        i += 1;
        let (col, col_end) = scan_file_col_suffix(input, i, at_pos)?;
        return Ok((path, sheet, sheet_quoted, col, col_end));
    }

    if !is_bareword_byte(bytes[i]) {
        return Err(ExprError::InvalidFileRef {
            pos: at_pos,
            detail: "expected file path after '@'".to_string(),
        });
    }

    let start = i;
    while i < len && is_bareword_byte(bytes[i]) {
        i += 1;
    }
    let raw = &input[start..i];

    // Case 2: Bare path ending with `#` followed by quoted sheet: @book.xlsx#"My Sheet":$col
    if let Some(path) = raw.strip_suffix('#')
        && i < len
        && matches!(bytes[i], b'"' | b'\'')
    {
        if path.is_empty() {
            return Err(ExprError::InvalidFileRef {
                pos: at_pos,
                detail: "empty file path before '#'".to_string(),
            });
        }
        let (sheet, next_i) = scan_quoted_string(input, i, bytes[i])?;
        if sheet.is_empty() {
            return Err(ExprError::InvalidFileRef {
                pos: at_pos,
                detail: "empty sheet selector after '#'".to_string(),
            });
        }
        if bytes.get(next_i) != Some(&b':') {
            return Err(ExprError::InvalidFileRef {
                pos: at_pos,
                detail: MISSING_FILE_COL_MSG.to_string(),
            });
        }
        let (col, col_end) = scan_file_col_suffix(input, next_i + 1, at_pos)?;
        return Ok((path.to_string(), Some(sheet), true, col, col_end));
    }

    // Case 3: Bare path (optionally with `#sheet`) ending with `:` followed by `$`-prefixed
    // selector (`@genelist.txt:$1`, `@other.tsv:$NF`, `@other.tsv:${Gene Name}`, `@other.tsv:$"Gene Name"`,
    // `@other.tsv:$gene`). Also route bare `:"..."` / `:{...}` into `scan_file_col_suffix` so it
    // emits the explicit `$`-prefix-required error.
    if let Some(lhs) = raw.strip_suffix(':')
        && i < len
        && matches!(bytes[i], b'$' | b'"' | b'\'' | b'{')
    {
        if lhs.is_empty() {
            return Err(ExprError::InvalidFileRef {
                pos: at_pos,
                detail: "empty file path before ':'".to_string(),
            });
        }
        let (path, sheet) = split_bare_excel_sheet(lhs);
        if let Some(ref s) = sheet
            && s.is_empty()
        {
            return Err(ExprError::InvalidFileRef {
                pos: at_pos,
                detail: "empty sheet selector after '#'".to_string(),
            });
        }
        let (col, col_end) = scan_file_col_suffix(input, i, at_pos)?;
        return Ok((path, sheet, false, col, col_end));
    }

    // Case 4: Bare `@path:col` without `$` — reject explicitly (preserving Windows drive guard).
    if let Some((lhs, col)) = raw.rsplit_once(':')
        && !(lhs.len() == 1 && (col.starts_with('/') || col.starts_with('\\')))
    {
        if lhs.is_empty() {
            return Err(ExprError::InvalidFileRef {
                pos: at_pos,
                detail: "empty file path before ':'".to_string(),
            });
        }
        if col.is_empty() {
            return Err(ExprError::InvalidFileRef {
                pos: at_pos,
                detail:
                    "empty column selector after ':' (expected :$1, :$NF, :$col, :${Col Name}, or :$\"Col Name\")"
                        .to_string(),
            });
        }
        return Err(ExprError::InvalidFileRef {
            pos: at_pos,
            detail:
                "external @file column selector must start with '$' (use :$1, :$NF, :$col, :${Col Name}, or :$\"Col Name\")"
                    .to_string(),
        });
    }

    Err(ExprError::InvalidFileRef {
        pos: at_pos,
        detail: MISSING_FILE_COL_MSG.to_string(),
    })
}

fn scan_file_sheet_suffix(
    input: &str,
    pos: usize,
    at_pos: usize,
) -> Result<(String, bool, usize), ExprError> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    if pos >= len {
        return Err(ExprError::InvalidFileRef {
            pos: at_pos,
            detail: "empty sheet selector after '#'".to_string(),
        });
    }
    if matches!(bytes[pos], b'"' | b'\'') {
        let (sheet, next_i) = scan_quoted_string(input, pos, bytes[pos])?;
        if sheet.is_empty() {
            return Err(ExprError::InvalidFileRef {
                pos: at_pos,
                detail: "empty sheet selector after '#'".to_string(),
            });
        }
        return Ok((sheet, true, next_i));
    }
    let mut i = pos;
    while i < len && is_bareword_byte(bytes[i]) && bytes[i] != b':' {
        i += 1;
    }
    if i == pos {
        return Err(ExprError::InvalidFileRef {
            pos: at_pos,
            detail: "empty sheet selector after '#'".to_string(),
        });
    }
    Ok((input[pos..i].to_string(), false, i))
}

fn scan_file_col_suffix(
    input: &str,
    pos: usize,
    at_pos: usize,
) -> Result<(FileColKey, usize), ExprError> {
    let bytes = input.as_bytes();
    let len = bytes.len();
    if pos >= len {
        return Err(ExprError::InvalidFileRef {
            pos: at_pos,
            detail:
                "empty column selector after ':' (expected :$1, :$NF, :$col, :${Col Name}, or :$\"Col Name\")"
                    .to_string(),
        });
    }
    // External column selectors strictly require a leading `$`, matching current-table `$col` syntax:
    // - `@file:$NF` -> last column of external file/sheet
    // - `@file:${Col Name}` / `@file:$"Col Name"` -> literal header name (even for `${NF}` / `${2025}`)
    // - `@file:$1` / `@file:$gene` -> 1-based index or header name
    if bytes[pos] != b'$' {
        return Err(ExprError::InvalidFileRef {
            pos: at_pos,
            detail:
                "external @file column selector must start with '$' (use :$1, :$NF, :$col, :${Col Name}, or :$\"Col Name\")"
                    .to_string(),
        });
    }

    let next = pos + 1;
    if next >= len {
        return Err(ExprError::InvalidFileRef {
            pos: at_pos,
            detail: "empty column selector after ':$'".to_string(),
        });
    }
    if bytes[next] == b'{' {
        let mut i = next + 1;
        let mut name = String::new();
        while i < len {
            let b = bytes[i];
            if b == b'}' {
                if name.is_empty() {
                    return Err(ExprError::InvalidFileRef {
                        pos: at_pos,
                        detail: "empty column name in '${}'".to_string(),
                    });
                }
                return Ok((
                    FileColKey::Named {
                        col: name,
                        quoted: true,
                    },
                    i + 1,
                ));
            } else if b == b'\\' && i + 1 < len && matches!(bytes[i + 1], b'}' | b'\\') {
                name.push(bytes[i + 1] as char);
                i += 2;
            } else {
                let Some(ch) = input[i..].chars().next() else {
                    break;
                };
                name.push(ch);
                i += ch.len_utf8();
            }
        }
        return Err(ExprError::InvalidFileRef {
            pos: at_pos,
            detail: "unclosed '${...}' column selector after ':'".to_string(),
        });
    }
    if matches!(bytes[next], b'"' | b'\'') {
        let (col, next_i) = scan_quoted_string(input, next, bytes[next])?;
        if col.is_empty() {
            return Err(ExprError::InvalidFileRef {
                pos: at_pos,
                detail: "empty column selector after ':$'".to_string(),
            });
        }
        return Ok((FileColKey::Named { col, quoted: true }, next_i));
    }
    let mut i = next;
    while i < len && is_bareword_byte(bytes[i]) {
        i += 1;
    }
    if i == next {
        return Err(ExprError::InvalidFileRef {
            pos: at_pos,
            detail: "empty column selector after ':$'".to_string(),
        });
    }
    let tok = &input[next..i];
    if tok == "NF" {
        return Ok((FileColKey::Last, i));
    }
    Ok((
        FileColKey::Named {
            col: tok.to_string(),
            quoted: false,
        },
        i,
    ))
}

// ---------------------------------------------------------------------------
// AST & Pratt Parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
enum Expr {
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
    IsNa(ColRef),
    HasKv {
        col: ColRef,
        key: String,
        value: String,
    },
    Compare {
        lhs: Operand,
        op: CmpOp,
        rhs: Operand,
    },
    InList {
        col: ColRef,
        items: Vec<Literal>,
        negate: bool,
    },
    InFile {
        col: ColRef,
        path: String,
        sheet: Option<String>,
        sheet_quoted: bool,
        file_col: FileColKey,
        negate: bool,
        substring: bool,
    },
}

#[derive(Debug, Clone)]
enum Operand {
    Col(ColRef),
    Lit(Literal),
}

#[derive(Debug, Clone)]
enum Literal {
    Na,
    Numeric { raw: String, val: f64 },
    Quoted(String),
    Bareword(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CmpOp {
    Eq,
    Ne,
    Gt,
    Ge,
    Lt,
    Le,
    RegexEq,
    RegexNe,
    Contains,
}

impl CmpOp {
    fn as_str(self) -> &'static str {
        match self {
            CmpOp::Eq => "==",
            CmpOp::Ne => "!=",
            CmpOp::Gt => ">",
            CmpOp::Ge => ">=",
            CmpOp::Lt => "<",
            CmpOp::Le => "<=",
            CmpOp::RegexEq => "=~",
            CmpOp::RegexNe => "!~",
            CmpOp::Contains => "contains",
        }
    }
}

const MAX_EXPR_DEPTH: usize = 64;

struct Parser<'a> {
    tokens: &'a [Token],
    pos: usize,
    depth: usize,
}

impl<'a> Parser<'a> {
    fn new(tokens: &'a [Token]) -> Self {
        Self {
            tokens,
            pos: 0,
            depth: 0,
        }
    }

    fn peek(&self) -> Option<&'a Token> {
        self.tokens.get(self.pos)
    }

    fn peek_n(&self, offset: usize) -> Option<&'a Token> {
        self.tokens.get(self.pos + offset)
    }

    fn next(&mut self) -> Option<&'a Token> {
        let tok = self.tokens.get(self.pos)?;
        self.pos += 1;
        Some(tok)
    }

    fn eof_pos(&self) -> usize {
        self.tokens.last().map_or(0, |t| t.end)
    }

    fn parse(mut self) -> Result<Expr, ExprError> {
        if self.tokens.is_empty() {
            return Err(ExprError::Empty);
        }
        let expr = self.parse_bp(0)?;
        if let Some(tok) = self.peek() {
            return Err(ExprError::TrailingTokens {
                pos: tok.start,
                found: tok.kind.describe(),
            });
        }
        Ok(expr)
    }

    fn parse_bp(&mut self, min_bp: u8) -> Result<Expr, ExprError> {
        self.depth += 1;
        if self.depth > MAX_EXPR_DEPTH {
            return Err(ExprError::InvalidOperand {
                op: "expr",
                detail: format!("expression nesting exceeds maximum depth ({MAX_EXPR_DEPTH})"),
            });
        }
        let mut lhs = self.parse_nud()?;

        while let Some(tok) = self.peek() {
            let (l_bp, r_bp, is_or) = match tok.kind {
                TokenKind::Or => (1, 2, true),
                TokenKind::And => (3, 4, false),
                _ => break,
            };
            if l_bp < min_bp {
                break;
            }
            self.next();
            let rhs = self.parse_bp(r_bp)?;
            lhs = if is_or {
                match lhs {
                    Expr::Or(mut items) => {
                        items.push(rhs);
                        Expr::Or(items)
                    }
                    other => Expr::Or(vec![other, rhs]),
                }
            } else {
                match lhs {
                    Expr::And(mut items) => {
                        items.push(rhs);
                        Expr::And(items)
                    }
                    other => Expr::And(vec![other, rhs]),
                }
            };
        }

        self.depth -= 1;
        Ok(lhs)
    }

    fn parse_nud(&mut self) -> Result<Expr, ExprError> {
        let tok = self.next().ok_or_else(|| ExprError::UnexpectedToken {
            pos: self.eof_pos(),
            found: "<eof>".to_string(),
            expected: "expression",
        })?;

        match &tok.kind {
            TokenKind::LParen => {
                let inner = self.parse_bp(0)?;
                self.expect_rparen()?;
                Ok(inner)
            }
            TokenKind::Not => {
                // Unary `!` / `not` binds tighter than `&&` (3) and `||` (1).
                let inner = self.parse_bp(5)?;
                Ok(Expr::Not(Box::new(inner)))
            }
            TokenKind::IsNa => {
                self.expect_lparen()?;
                let col = self.expect_col_ref()?;
                self.expect_rparen()?;
                Ok(Expr::IsNa(col))
            }
            TokenKind::HasKv => {
                self.expect_lparen()?;
                let col = self.expect_col_ref()?;
                self.expect_comma()?;
                let key = self.expect_kv_arg("KV key string")?;
                self.expect_comma()?;
                let value = self.expect_kv_arg("KV value string")?;
                self.expect_rparen()?;
                Ok(Expr::HasKv { col, key, value })
            }
            _ => {
                let lhs = token_to_operand(tok)?;
                if let Some(negate) = self.try_consume_in_op() {
                    match lhs {
                        Operand::Col(col) => return self.parse_in_rhs(col, negate),
                        Operand::Lit(lit)
                            if matches!(self.peek().map(|t| &t.kind), Some(TokenKind::Col(_))) =>
                        {
                            if matches!(lit, Literal::Na) {
                                return Err(ExprError::InvalidOperand {
                                    op: if negate { "not in" } else { "in" },
                                    detail: "NA cannot be used as a substring on the left-hand side of 'in'"
                                        .to_string(),
                                });
                            }
                            // Python substring membership: `"sub" in $col` / `"sub" not in $col`
                            let rhs_col = self.expect_operand()?;
                            let cmp = Expr::Compare {
                                lhs: rhs_col,
                                op: CmpOp::Contains,
                                rhs: Operand::Lit(lit),
                            };
                            return Ok(if negate { Expr::Not(Box::new(cmp)) } else { cmp });
                        }
                        _ => {
                            return Err(ExprError::InvalidOperand {
                                op: if negate { "not in" } else { "in" },
                                detail: "left-hand side must be a column reference (or string literal before 'in $col')".to_string(),
                            });
                        }
                    }
                }
                if let Some(negate) = self.try_consume_eq_file_op() {
                    let Operand::Col(col) = lhs else {
                        return Err(ExprError::InvalidOperand {
                            op: if negate { "!=" } else { "==" },
                            detail: "left-hand side must be a column reference before '== @file' / '!= @file'"
                                .to_string(),
                        });
                    };
                    return self.parse_file_rhs(col, negate, false);
                }
                if let Some(negate) = self.try_consume_contains_file_op() {
                    let Operand::Col(col) = lhs else {
                        return Err(ExprError::InvalidOperand {
                            op: if negate { "not contains" } else { "contains" },
                            detail: "left-hand side must be a column reference before 'contains @file'"
                                .to_string(),
                        });
                    };
                    return self.parse_file_rhs(col, negate, true);
                }
                if let Some(first) = self.peek()
                    && is_kw_not(first)
                    && self.peek_n(1).is_some_and(|t| t.kind == TokenKind::Contains)
                {
                    self.next();
                    self.next();
                    let rhs = self.expect_operand()?;
                    let cmp = Expr::Compare {
                        lhs,
                        op: CmpOp::Contains,
                        rhs,
                    };
                    return Ok(Expr::Not(Box::new(cmp)));
                }
                if let Operand::Lit(Literal::Bareword(fn_name)) = &lhs
                    && matches!(self.peek().map(|t| &t.kind), Some(TokenKind::LParen))
                {
                    let lower = fn_name.to_ascii_lowercase();
                    let detail = if matches!(
                        lower.as_str(),
                        "isna" | "isnull" | "is_null" | "isnan" | "is_nan" | "empty" | "is_empty"
                    ) {
                        format!("unknown function '{fn_name}(...)' — did you mean 'is_na($col)'?")
                    } else if matches!(lower.as_str(), "haskv" | "kv" | "get_kv" | "kv_has") {
                        format!(
                            "unknown function '{fn_name}(...)' — did you mean 'has_kv($col, \"key\", \"val\")'?"
                        )
                    } else if let Some(sugg) = crate::did_you_mean(fn_name, ["is_na", "has_kv"]) {
                        format!("unknown function '{fn_name}(...)' — did you mean '{sugg}(...)'?")
                    } else {
                        format!(
                            "unknown function '{fn_name}(...)' (supported functions: is_na($col), has_kv($col, \"key\", \"val\"))"
                        )
                    };
                    return Err(ExprError::InvalidOperand {
                        op: "function",
                        detail,
                    });
                }
                let op = self.expect_cmp_op()?;
                let rhs = self.expect_operand()?;
                Ok(Expr::Compare { lhs, op, rhs })
            }
        }
    }

    fn try_consume_eq_file_op(&mut self) -> Option<bool> {
        let first = self.peek()?;
        if matches!(first.kind, TokenKind::Eq | TokenKind::Ne)
            && matches!(self.peek_n(1).map(|t| &t.kind), Some(TokenKind::FileRef { .. }))
        {
            let negate = first.kind == TokenKind::Ne;
            self.next();
            return Some(negate);
        }
        None
    }

    fn try_consume_contains_file_op(&mut self) -> Option<bool> {
        let first = self.peek()?;
        if first.kind == TokenKind::Contains
            && matches!(self.peek_n(1).map(|t| &t.kind), Some(TokenKind::FileRef { .. }))
        {
            self.next();
            return Some(false);
        }
        if is_kw_not(first)
            && self.peek_n(1).is_some_and(|t| t.kind == TokenKind::Contains)
            && matches!(self.peek_n(2).map(|t| &t.kind), Some(TokenKind::FileRef { .. }))
        {
            self.next();
            self.next();
            return Some(true);
        }
        None
    }

    fn parse_file_rhs(&mut self, col: ColRef, negate: bool, substring: bool) -> Result<Expr, ExprError> {
        let next = self.next().ok_or_else(|| ExprError::UnexpectedToken {
            pos: self.eof_pos(),
            found: "<eof>".to_string(),
            expected: "'@file'",
        })?;
        match &next.kind {
            TokenKind::FileRef {
                path,
                sheet,
                sheet_quoted,
                col: file_col,
            } => Ok(Expr::InFile {
                col,
                path: path.clone(),
                sheet: sheet.clone(),
                sheet_quoted: *sheet_quoted,
                file_col: file_col.clone(),
                negate,
                substring,
            }),
            _ => Err(ExprError::UnexpectedToken {
                pos: next.start,
                found: next.kind.describe(),
                expected: "'@file'",
            }),
        }
    }

    fn try_consume_in_op(&mut self) -> Option<bool> {
        let first = self.peek()?;
        if is_kw_in(first) {
            self.next();
            return Some(false);
        }
        if is_kw_not(first) && self.peek_n(1).is_some_and(is_kw_in) {
            self.next();
            self.next();
            return Some(true);
        }
        None
    }

    fn parse_in_rhs(&mut self, col: ColRef, negate: bool) -> Result<Expr, ExprError> {
        let next = self.next().ok_or_else(|| ExprError::UnexpectedToken {
            pos: self.eof_pos(),
            found: "<eof>".to_string(),
            expected: "'(' or '@file'",
        })?;
        match &next.kind {
            TokenKind::FileRef {
                path,
                sheet,
                sheet_quoted,
                col: file_col,
            } => Ok(Expr::InFile {
                col,
                path: path.clone(),
                sheet: sheet.clone(),
                sheet_quoted: *sheet_quoted,
                file_col: file_col.clone(),
                negate,
                substring: false,
            }),
            TokenKind::LParen | TokenKind::LBracket => {
                let closing = if next.kind == TokenKind::LBracket {
                    TokenKind::RBracket
                } else {
                    TokenKind::RParen
                };
                let closing_label = if closing == TokenKind::RBracket {
                    "']'"
                } else {
                    "')'"
                };
                let mut items = Vec::new();
                items.push(self.expect_list_literal()?);
                while self.peek().is_some_and(|t| t.kind == TokenKind::Comma) {
                    self.next();
                    if self.peek().is_some_and(|t| t.kind == closing) {
                        break;
                    }
                    items.push(self.expect_list_literal()?);
                }
                match self.next() {
                    Some(tok) if tok.kind == closing => {}
                    Some(tok) => {
                        return Err(ExprError::UnexpectedToken {
                            pos: tok.start,
                            found: tok.kind.describe(),
                            expected: closing_label,
                        });
                    }
                    None => {
                        return Err(ExprError::UnexpectedToken {
                            pos: self.eof_pos(),
                            found: "<eof>".to_string(),
                            expected: closing_label,
                        });
                    }
                }
                Ok(Expr::InList { col, items, negate })
            }
            _ => Err(ExprError::UnexpectedToken {
                pos: next.start,
                found: next.kind.describe(),
                expected: "'(', '[' or '@file'",
            }),
        }
    }

    fn expect_list_literal(&mut self) -> Result<Literal, ExprError> {
        match self.next() {
            Some(tok) => match &tok.kind {
                TokenKind::QuotedStr(s) => Ok(Literal::Quoted(s.clone())),
                TokenKind::Number { raw, val } => Ok(Literal::Numeric {
                    raw: raw.clone(),
                    val: *val,
                }),
                TokenKind::Na => Ok(Literal::Na),
                TokenKind::Bareword(s) => Ok(Literal::Bareword(s.clone())),
                _ => Err(ExprError::UnexpectedToken {
                    pos: tok.start,
                    found: tok.kind.describe(),
                    expected: "literal value",
                }),
            },
            None => Err(ExprError::UnexpectedToken {
                pos: self.eof_pos(),
                found: "<eof>".to_string(),
                expected: "literal value",
            }),
        }
    }

    fn expect_lparen(&mut self) -> Result<(), ExprError> {
        match self.next() {
            Some(tok) if tok.kind == TokenKind::LParen => Ok(()),
            Some(tok) => Err(ExprError::UnexpectedToken {
                pos: tok.start,
                found: tok.kind.describe(),
                expected: "'('",
            }),
            None => Err(ExprError::UnexpectedToken {
                pos: self.eof_pos(),
                found: "<eof>".to_string(),
                expected: "'('",
            }),
        }
    }

    fn expect_rparen(&mut self) -> Result<(), ExprError> {
        match self.next() {
            Some(tok) if tok.kind == TokenKind::RParen => Ok(()),
            Some(tok) => Err(ExprError::UnexpectedToken {
                pos: tok.start,
                found: tok.kind.describe(),
                expected: "')'",
            }),
            None => Err(ExprError::UnexpectedToken {
                pos: self.eof_pos(),
                found: "<eof>".to_string(),
                expected: "')'",
            }),
        }
    }

    fn expect_comma(&mut self) -> Result<(), ExprError> {
        match self.next() {
            Some(tok) if tok.kind == TokenKind::Comma => Ok(()),
            Some(tok) => Err(ExprError::UnexpectedToken {
                pos: tok.start,
                found: tok.kind.describe(),
                expected: "','",
            }),
            None => Err(ExprError::UnexpectedToken {
                pos: self.eof_pos(),
                found: "<eof>".to_string(),
                expected: "','",
            }),
        }
    }

    fn expect_kv_arg(&mut self, expected: &'static str) -> Result<String, ExprError> {
        match self.next() {
            Some(tok) => match &tok.kind {
                TokenKind::QuotedStr(s) | TokenKind::Bareword(s) => Ok(s.clone()),
                TokenKind::Number { raw, .. } => Ok(raw.clone()),
                TokenKind::Na => Ok("NA".to_string()),
                _ => Err(ExprError::UnexpectedToken {
                    pos: tok.start,
                    found: tok.kind.describe(),
                    expected,
                }),
            },
            None => Err(ExprError::UnexpectedToken {
                pos: self.eof_pos(),
                found: "<eof>".to_string(),
                expected,
            }),
        }
    }

    fn expect_col_ref(&mut self) -> Result<ColRef, ExprError> {
        match self.next() {
            Some(tok) => match &tok.kind {
                TokenKind::Col(c) => Ok(c.clone()),
                _ => Err(ExprError::UnexpectedToken {
                    pos: tok.start,
                    found: tok.kind.describe(),
                    expected: "column reference ($col or $1)",
                }),
            },
            None => Err(ExprError::UnexpectedToken {
                pos: self.eof_pos(),
                found: "<eof>".to_string(),
                expected: "column reference ($col or $1)",
            }),
        }
    }

    fn expect_cmp_op(&mut self) -> Result<CmpOp, ExprError> {
        match self.next() {
            Some(tok) => match tok.kind {
                TokenKind::Eq => Ok(CmpOp::Eq),
                TokenKind::Ne => Ok(CmpOp::Ne),
                TokenKind::Gt => Ok(CmpOp::Gt),
                TokenKind::Ge => Ok(CmpOp::Ge),
                TokenKind::Lt => Ok(CmpOp::Lt),
                TokenKind::Le => Ok(CmpOp::Le),
                TokenKind::RegexEq => Ok(CmpOp::RegexEq),
                TokenKind::RegexNe => Ok(CmpOp::RegexNe),
                TokenKind::Contains => Ok(CmpOp::Contains),
                _ => Err(ExprError::UnexpectedToken {
                    pos: tok.start,
                    found: tok.kind.describe(),
                    expected: "comparison operator (==, !=, >, >=, <, <=, =~, ~, !~, contains, not contains, in, not in)",
                }),
            },
            None => Err(ExprError::UnexpectedToken {
                pos: self.eof_pos(),
                found: "<eof>".to_string(),
                expected: "comparison operator (==, !=, >, >=, <, <=, =~, ~, !~, contains, not contains, in, not in)",
            }),
        }
    }

    fn expect_operand(&mut self) -> Result<Operand, ExprError> {
        match self.next() {
            Some(tok) => token_to_operand(tok),
            None => Err(ExprError::UnexpectedToken {
                pos: self.eof_pos(),
                found: "<eof>".to_string(),
                expected: "column reference or literal value",
            }),
        }
    }
}

fn is_kw_in(tok: &Token) -> bool {
    matches!(&tok.kind, TokenKind::Bareword(w) if w.eq_ignore_ascii_case("in"))
}

fn is_kw_not(tok: &Token) -> bool {
    matches!(&tok.kind, TokenKind::Not)
}

fn token_to_operand(tok: &Token) -> Result<Operand, ExprError> {
    match &tok.kind {
        TokenKind::Col(c) => Ok(Operand::Col(c.clone())),
        TokenKind::QuotedStr(s) => Ok(Operand::Lit(Literal::Quoted(s.clone()))),
        TokenKind::Number { raw, val } => Ok(Operand::Lit(Literal::Numeric {
            raw: raw.clone(),
            val: *val,
        })),
        TokenKind::Na => Ok(Operand::Lit(Literal::Na)),
        TokenKind::Bareword(s) => Ok(Operand::Lit(Literal::Bareword(s.clone()))),
        TokenKind::FileRef { .. } => Err(ExprError::UnexpectedToken {
            pos: tok.start,
            found: tok.kind.describe(),
            expected: "column reference or literal value ('@file:$col' works with in, not in, ==, !=, contains, not contains)",
        }),
        _ => Err(ExprError::UnexpectedToken {
            pos: tok.start,
            found: tok.kind.describe(),
            expected: "column reference or literal value",
        }),
    }
}

// ---------------------------------------------------------------------------
// Validation & Compilation
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NumOp {
    Gt,
    Ge,
    Lt,
    Le,
}

enum CompileMode<'a> {
    ValidateOnly,
    Compile {
        snapshots: &'a FileListSnapshots,
        pending: &'a mut FileListSnapshots,
        sample_rows: &'a [u32],
        parallel_numeric: bool,
        cancel: Option<&'a dyn Fn() -> bool>,
    },
}

impl CompileMode<'_> {
    fn numeric_col(&self, table: &DataTable, col: usize) -> Arc<Vec<f64>> {
        let parallel = matches!(self, Self::Compile { parallel_numeric: true, .. });
        table.prepare_numeric_col(col, parallel)
    }

    fn ordered_col(&self, table: &DataTable, col: usize) -> crate::ordered_number::OrderedColumn {
        match self {
            Self::Compile { parallel_numeric, .. } =>
                crate::ordered_number::OrderedColumn::prepare(table, col, *parallel_numeric),
            Self::ValidateOnly => crate::ordered_number::OrderedColumn::default(),
        }
    }
}

#[derive(Debug, Clone)]
enum TargetCols {
    Single(usize),
    Many(Vec<usize>),
}

impl TargetCols {
    #[inline]
    fn any_cell(
        &self,
        table: &DataTable,
        row_idx: usize,
        mut pred: impl FnMut(&str) -> bool,
    ) -> bool {
        match self {
            Self::Single(phys_col) => pred(table.cell(row_idx, *phys_col).as_ref()),
            Self::Many(cols) => whole_row_any_cell(table, row_idx, cols, pred),
        }
    }
}

#[derive(Debug, Clone)]
enum TargetNumCols {
    Single {
        phys_col: usize,
        nums: Option<Arc<Vec<f64>>>,
    },
    Many(Vec<(usize, Option<Arc<Vec<f64>>>)>),
}

const WHOLE_ROW_ERR_DETAIL: &str =
    "$0 (whole row) only supports ==, !=, ~, !~, contains, and in";

pub(crate) fn resolve_col(col: &ColRef, table: &DataTable, col_order: &[usize]) -> Result<usize, ExprError> {
    match col {
        ColRef::RowText => Err(ExprError::InvalidOperand {
            op: "$*",
            detail: "$* requires a regex pattern (~ or !~)".to_string(),
        }),
        ColRef::WholeRow => Err(ExprError::InvalidOperand {
            op: "$0",
            detail: WHOLE_ROW_ERR_DETAIL.to_string(),
        }),
        ColRef::Index(idx) => {
            if *idx == 0 || *idx > col_order.len() {
                return Err(ExprError::ColIndexOutOfBounds {
                    index: *idx,
                    visible_cols: col_order.len(),
                });
            }
            Ok(col_order[*idx - 1])
        }
        ColRef::Last => col_order
            .last()
            .copied()
            .ok_or(ExprError::ColIndexOutOfBounds {
                index: 1,
                visible_cols: 0,
            }),
        ColRef::Name(name) => table
            .resolve_col_by_name(name, col_order)
            .ok_or_else(|| ExprError::UnknownColumn {
                name: name.clone(),
                hint: crate::ops::unknown_col_hint(table, name),
            }),
    }
}

fn resolve_target_cols(
    col: &ColRef,
    table: &DataTable,
    col_order: &[usize],
) -> Result<TargetCols, ExprError> {
    if matches!(col, ColRef::WholeRow) {
        Ok(TargetCols::Many(col_order.to_vec()))
    } else {
        Ok(TargetCols::Single(resolve_col(col, table, col_order)?))
    }
}

fn build_target_num_cols(
    target: TargetCols,
    table: &DataTable,
    need_nums: bool,
    mode: &CompileMode<'_>,
) -> TargetNumCols {
    let is_compile = matches!(mode, CompileMode::Compile { .. });
    match target {
        TargetCols::Single(phys_col) => TargetNumCols::Single {
            phys_col,
            nums: (is_compile && need_nums).then(|| mode.numeric_col(table, phys_col)),
        },
        TargetCols::Many(cols) => TargetNumCols::Many(if is_compile {
            cols.into_iter()
                .map(|c| {
                    (
                        c,
                        (need_nums && table.sample_has_numeric(c, 64))
                            .then(|| mode.numeric_col(table, c)),
                    )
                })
                .collect()
        } else {
            Vec::new()
        }),
    }
}

fn compile_ast(
    expr: &Expr,
    table: &DataTable,
    col_order: &[usize],
    mode: &mut CompileMode<'_>,
) -> Result<CompiledNode, ExprError> {
    match expr {
        Expr::And(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(compile_ast(item, table, col_order, mode)?);
            }
            Ok(CompiledNode::And(out))
        }
        Expr::Or(items) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                out.push(compile_ast(item, table, col_order, mode)?);
            }
            Ok(CompiledNode::Or(out))
        }
        Expr::Not(inner) => Ok(CompiledNode::Not(Box::new(compile_ast(
            inner, table, col_order, mode,
        )?))),
        Expr::IsNa(ColRef::WholeRow) => Err(ExprError::InvalidOperand {
            op: "is_na",
            detail: WHOLE_ROW_ERR_DETAIL.to_string(),
        }),
        Expr::IsNa(col) => Ok(CompiledNode::IsNa(resolve_col(col, table, col_order)?)),
        Expr::HasKv {
            col: ColRef::WholeRow,
            ..
        } => Err(ExprError::InvalidOperand {
            op: "has_kv",
            detail: WHOLE_ROW_ERR_DETAIL.to_string(),
        }),
        Expr::HasKv { col, key, value } => {
            let phys_col = resolve_col(col, table, col_order)?;
            let dialect = match mode {
                CompileMode::ValidateOnly => crate::kv::KvDialect::Standard {
                    allow_bare_flags: false,
                },
                CompileMode::Compile { sample_rows, .. } => {
                    let allow_bare_flags = table.bio_format() == BioFormat::Vcf
                        && table
                            .col_name(phys_col)
                            .is_some_and(|n| n.eq_ignore_ascii_case("INFO"));
                    crate::kv::infer_kv_dialect(table, sample_rows, phys_col)
                        .unwrap_or(crate::kv::KvDialect::Standard { allow_bare_flags })
                }
            };
            Ok(CompiledNode::HasKv {
                phys_col,
                key: key.clone(),
                value: value.clone(),
                dialect,
            })
        }
        Expr::Compare { lhs, op, rhs } => compile_compare(lhs, *op, rhs, table, col_order, mode),
        Expr::InList { col, items, negate } => {
            let mut str_set = HashSet::with_capacity(items.len());
            let mut num_bits = HashSet::new();
            let mut match_na = false;
            for item in items {
                match item {
                    Literal::Na => match_na = true,
                    Literal::Quoted(s) | Literal::Bareword(s) => {
                        str_set.insert(s.clone());
                    }
                    Literal::Numeric { raw, val } => {
                        str_set.insert(raw.clone());
                        if crate::table::parse_exact_f64_for_eq(raw).is_some() {
                            num_bits.insert(normalize_f64_bits(*val));
                        }
                    }
                }
            }
            let target = resolve_target_cols(col, table, col_order)?;
            let cols = build_target_num_cols(target, table, !num_bits.is_empty(), mode);
            Ok(CompiledNode::InList {
                cols,
                str_set: Arc::new(str_set),
                num_bits: Arc::new(num_bits),
                match_na,
                negate: *negate,
            })
        }
        Expr::InFile {
            col,
            path,
            sheet,
            sheet_quoted,
            file_col,
            negate,
            substring,
        } => {
            let op_name = match (*substring, *negate) {
                (false, false) => "in",
                (false, true) => "not in",
                (true, false) => "contains",
                (true, true) => "not contains",
            };
            if let FileColKey::Named {
                col: col_str,
                quoted: false,
            } = file_col
                && !col_str.is_empty()
                && col_str.bytes().all(|b| b.is_ascii_digit())
                && col_str.parse::<usize>().ok().filter(|&n| n > 0).is_none()
            {
                return Err(ExprError::InvalidOperand {
                    op: op_name,
                    detail: "file column index must be a valid 1-based integer (>= 1)".to_string(),
                });
            }
            if let Some(s) = sheet {
                if !crate::excel::is_excel_path(Path::new(path)) {
                    return Err(ExprError::InvalidOperand {
                        op: op_name,
                        detail: format!(
                            "sheet selector '#{s}' is only supported for Excel files (.xlsx/.xlsm/.xls/.xlsb/.ods)"
                        ),
                    });
                }
                if is_positional_sheet_token(s, *sheet_quoted)
                    && s.parse::<usize>().ok().filter(|&n| n > 0).is_none()
                {
                    return Err(ExprError::InvalidOperand {
                        op: op_name,
                        detail: "sheet index after '#' must be a valid 1-based integer (>= 1)"
                            .to_string(),
                    });
                }
            }
            let target = resolve_target_cols(col, table, col_order)?;
            let set = match mode {
                CompileMode::ValidateOnly => Arc::new(HashSet::new()),
                CompileMode::Compile { snapshots, pending, cancel, .. } => {
                    let key = (path.clone(), sheet.clone(), *sheet_quoted, file_col.clone());
                    if let Some(cached) = snapshots.get(&key).or_else(|| pending.get(&key)) {
                        Arc::clone(cached)
                    } else {
                        let loaded = Arc::new(load_file_value_set(
                            path,
                            sheet.as_deref(),
                            *sheet_quoted,
                            file_col,
                            *cancel,
                        )?);
                        pending.insert(key, Arc::clone(&loaded));
                        loaded
                    }
                }
            };
            if *substring {
                Ok(CompiledNode::ContainsSet {
                    target,
                    matcher: ContainsSetMatcher::build_with(&set, path, aho_corasick::AhoCorasick::new)?,
                    negate: *negate,
                })
            } else {
                Ok(CompiledNode::InSet {
                    target,
                    set,
                    negate: *negate,
                })
            }
        }
    }
}

fn normalize_f64_bits(v: f64) -> u64 {
    let norm = if v == 0.0 { 0.0 } else { v };
    norm.to_bits()
}

fn is_positional_sheet_token(s: &str, sheet_quoted: bool) -> bool {
    !sheet_quoted
        && !s.is_empty()
        && s.bytes().all(|b| b.is_ascii_digit())
        && (s == "0" || !s.starts_with('0'))
}

fn compile_compare(
    lhs: &Operand,
    op: CmpOp,
    rhs: &Operand,
    table: &DataTable,
    col_order: &[usize],
    mode: &CompileMode<'_>,
) -> Result<CompiledNode, ExprError> {
    let is_compile = matches!(mode, CompileMode::Compile { .. });
    match (lhs, rhs) {
        (Operand::Lit(_), Operand::Lit(_)) => Err(ExprError::InvalidOperand {
            op: op.as_str(),
            detail: "at least one operand must be a column reference ($col or $1)".to_string(),
        }),
        (Operand::Col(ColRef::RowText), Operand::Lit(lit))
            if matches!(op, CmpOp::RegexEq | CmpOp::RegexNe) =>
        {
            Ok(CompiledNode::RowRegex {
                cols: col_order.to_vec(),
                re: compile_regex(lit, op)?,
                negate: op == CmpOp::RegexNe,
            })
        }
        (Operand::Col(ColRef::WholeRow), Operand::Lit(lit)) => compile_target_lit(
            TargetCols::Many(col_order.to_vec()),
            op,
            op,
            lit,
            table,
            col_order,
            mode,
        ),
        (Operand::Lit(lit), Operand::Col(ColRef::WholeRow)) => match op {
            CmpOp::Eq | CmpOp::Ne => compile_target_lit(
                TargetCols::Many(col_order.to_vec()),
                op,
                op,
                lit,
                table,
                col_order,
                mode,
            ),
            CmpOp::Gt | CmpOp::Ge | CmpOp::Lt | CmpOp::Le => Err(ExprError::InvalidOperand {
                op: op.as_str(),
                detail: WHOLE_ROW_ERR_DETAIL.to_string(),
            }),
            CmpOp::RegexEq | CmpOp::RegexNe | CmpOp::Contains => Err(ExprError::InvalidOperand {
                op: op.as_str(),
                detail: "left-hand side must be a column reference".to_string(),
            }),
        },
        (Operand::Col(ColRef::WholeRow), Operand::Col(_))
        | (Operand::Col(_), Operand::Col(ColRef::WholeRow)) => Err(ExprError::InvalidOperand {
            op: op.as_str(),
            detail: WHOLE_ROW_ERR_DETAIL.to_string(),
        }),
        (Operand::Col(col), Operand::Lit(lit)) => {
            let phys_col = resolve_col(col, table, col_order)?;
            compile_target_lit(
                TargetCols::Single(phys_col),
                op,
                op,
                lit,
                table,
                col_order,
                mode,
            )
        }
        (Operand::Lit(lit), Operand::Col(col)) => {
            let phys_col = resolve_col(col, table, col_order)?;
            let flipped = match op {
                CmpOp::Eq | CmpOp::Ne => op,
                CmpOp::Gt => CmpOp::Lt,
                CmpOp::Ge => CmpOp::Le,
                CmpOp::Lt => CmpOp::Gt,
                CmpOp::Le => CmpOp::Ge,
                CmpOp::RegexEq | CmpOp::RegexNe | CmpOp::Contains => {
                    return Err(ExprError::InvalidOperand {
                        op: op.as_str(),
                        detail: "left-hand side must be a column reference".to_string(),
                    });
                }
            };
            compile_target_lit(
                TargetCols::Single(phys_col),
                flipped,
                op,
                lit,
                table,
                col_order,
                mode,
            )
        }
        (Operand::Col(lc), Operand::Col(rc)) => {
            let lhs_col = resolve_col(lc, table, col_order)?;
            let rhs_col = resolve_col(rc, table, col_order)?;
            match op {
                CmpOp::Eq | CmpOp::Ne => {
                    let both_num = is_compile
                        && table.sample_has_numeric(lhs_col, 64)
                        && table.sample_has_numeric(rhs_col, 64);
                    Ok(CompiledNode::ColColEq {
                        lhs_col,
                        lhs_nums: both_num.then(|| mode.numeric_col(table, lhs_col)),
                        rhs_col,
                        rhs_nums: both_num.then(|| mode.numeric_col(table, rhs_col)),
                        negate: op == CmpOp::Ne,
                    })
                }
                CmpOp::Gt | CmpOp::Ge | CmpOp::Lt | CmpOp::Le => {
                    let num_op = match op {
                        CmpOp::Gt => NumOp::Gt,
                        CmpOp::Ge => NumOp::Ge,
                        CmpOp::Lt => NumOp::Lt,
                        CmpOp::Le => NumOp::Le,
                        _ => unreachable!(),
                    };
                    Ok(CompiledNode::ColColNumCmp {
                        lhs_nums: mode.ordered_col(table, lhs_col),
                        op: num_op,
                        rhs_nums: mode.ordered_col(table, rhs_col),
                    })
                }
                CmpOp::Contains => Ok(CompiledNode::ColColContains { lhs_col, rhs_col }),
                CmpOp::RegexEq | CmpOp::RegexNe => Err(ExprError::InvalidOperand {
                    op: op.as_str(),
                    detail: "regex pattern must be a string literal".to_string(),
                }),
            }
        }
    }
}

fn compile_target_lit(
    target: TargetCols,
    op: CmpOp,
    orig_op: CmpOp,
    lit: &Literal,
    table: &DataTable,
    col_order: &[usize],
    mode: &CompileMode<'_>,
) -> Result<CompiledNode, ExprError> {
    match op {
        CmpOp::Eq | CmpOp::Ne => {
            let negate = op == CmpOp::Ne;
            match lit {
                Literal::Na => Ok(CompiledNode::EqNa { target, negate }),
                Literal::Numeric { raw, val } => Ok(CompiledNode::EqLitNum {
                    cols: build_target_num_cols(target, table, true, mode),
                    raw: raw.clone(),
                    val: *val,
                    negate,
                }),
                Literal::Quoted(s) | Literal::Bareword(s) => Ok(CompiledNode::EqLitStr {
                    target,
                    val: s.clone(),
                    negate,
                }),
            }
        }
        CmpOp::Gt | CmpOp::Ge | CmpOp::Lt | CmpOp::Le => {
            let TargetCols::Single(phys_col) = target else {
                return Err(ExprError::InvalidOperand {
                    op: orig_op.as_str(),
                    detail: WHOLE_ROW_ERR_DETAIL.to_string(),
                });
            };
            let num_op = match op {
                CmpOp::Gt => NumOp::Gt,
                CmpOp::Ge => NumOp::Ge,
                CmpOp::Lt => NumOp::Lt,
                CmpOp::Le => NumOp::Le,
                _ => unreachable!(),
            };
            let rhs = match lit {
                Literal::Numeric { raw, val } =>
                    Some(crate::ordered_number::OrderedNumber::from_parsed(raw, *val)),
                Literal::Na => None,
                Literal::Quoted(s) => {
                    let detail = if parse_finite_numeric_literal(s.trim()).is_some() {
                        format!(
                            "quoted \"{s}\" is text, not a number — remove quotes for numeric comparison"
                        )
                    } else {
                        format!(
                            "'{}' is numeric-only (cannot compare against quoted text \"{s}\")",
                            orig_op.as_str()
                        )
                    };
                    return Err(ExprError::InvalidOperand {
                        op: orig_op.as_str(),
                        detail,
                    });
                }
                Literal::Bareword(s) => {
                    let detail = if table.resolve_col_by_name(s, col_order).is_some() {
                        format!(
                            "expected a finite number or column reference — did you mean '{}'?",
                            format_named_col_ref(s)
                        )
                    } else {
                        format!("expected a finite number (got '{s}')")
                    };
                    return Err(ExprError::InvalidOperand {
                        op: orig_op.as_str(),
                        detail,
                    });
                }
            };
            Ok(CompiledNode::ColNumCmp {
                nums: mode.ordered_col(table, phys_col),
                op: num_op,
                rhs,
            })
        }
        CmpOp::RegexEq | CmpOp::RegexNe => {
            let negate = op == CmpOp::RegexNe;
            let re = compile_regex(lit, op)?;
            Ok(CompiledNode::Regex { target, re, negate })
        }
        CmpOp::Contains => {
            let needle = literal_as_text(lit, op)?.to_string();
            Ok(CompiledNode::Contains { target, needle })
        }
    }
}

fn compile_regex(lit: &Literal, op: CmpOp) -> Result<Regex, ExprError> {
    let pattern = literal_as_text(lit, op)?;
    Regex::new(pattern).map_err(|err| ExprError::InvalidRegex {
        pattern: pattern.to_string(),
        message: err.to_string(),
    })
}

fn literal_as_text(lit: &Literal, op: CmpOp) -> Result<&str, ExprError> {
    match lit {
        Literal::Quoted(s) | Literal::Bareword(s) => Ok(s.as_str()),
        Literal::Numeric { raw, .. } => Ok(raw.as_str()),
        Literal::Na => Err(ExprError::InvalidOperand {
            op: op.as_str(),
            detail: "bare NA cannot be used here; quote \"NA\" or use == NA / is_na($col)"
                .to_string(),
        }),
    }
}

#[derive(Debug, Clone)]
enum ContainsSetMatcher {
    Empty,
    AhoCorasick(Arc<aho_corasick::AhoCorasick>),
}

impl ContainsSetMatcher {
    fn build_with<'a, E: std::fmt::Display>(
        set: &'a HashSet<String>,
        path: &str,
        build: impl FnOnce(Vec<&'a str>) -> Result<aho_corasick::AhoCorasick, E>,
    ) -> Result<Self, ExprError> {
        let needles: Vec<&str> = set
            .iter()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .collect();
        if needles.is_empty() {
            return Ok(Self::Empty);
        }
        let matcher = build(needles).map_err(|error| ExprError::KeywordMatcherBuild {
            path: path.to_owned(),
            detail: error.to_string(),
        })?;
        Ok(Self::AhoCorasick(Arc::new(matcher)))
    }

    #[inline]
    fn is_match(&self, cell: &str) -> bool {
        match self {
            Self::Empty => false,
            Self::AhoCorasick(ac) => ac.is_match(cell),
        }
    }
}

#[derive(Debug, Clone)]
enum CompiledNode {
    And(Vec<CompiledNode>),
    Or(Vec<CompiledNode>),
    Not(Box<CompiledNode>),
    IsNa(usize),
    HasKv {
        phys_col: usize,
        key: String,
        value: String,
        dialect: crate::kv::KvDialect,
    },
    ColNumCmp {
        nums: crate::ordered_number::OrderedColumn,
        op: NumOp,
        rhs: Option<crate::ordered_number::OrderedNumber>,
    },
    ColColNumCmp {
        lhs_nums: crate::ordered_number::OrderedColumn,
        op: NumOp,
        rhs_nums: crate::ordered_number::OrderedColumn,
    },
    ColColEq {
        lhs_col: usize,
        lhs_nums: Option<Arc<Vec<f64>>>,
        rhs_col: usize,
        rhs_nums: Option<Arc<Vec<f64>>>,
        negate: bool,
    },
    ColColContains {
        lhs_col: usize,
        rhs_col: usize,
    },
    EqLitNum {
        cols: TargetNumCols,
        raw: String,
        val: f64,
        negate: bool,
    },
    EqLitStr {
        target: TargetCols,
        val: String,
        negate: bool,
    },
    EqNa {
        target: TargetCols,
        negate: bool,
    },
    RowRegex {
        cols: Vec<usize>,
        re: Regex,
        negate: bool,
    },
    Regex {
        target: TargetCols,
        re: Regex,
        negate: bool,
    },
    Contains {
        target: TargetCols,
        needle: String,
    },
    InList {
        cols: TargetNumCols,
        str_set: Arc<HashSet<String>>,
        num_bits: Arc<HashSet<u64>>,
        match_na: bool,
        negate: bool,
    },
    InSet {
        target: TargetCols,
        set: Arc<HashSet<String>>,
        negate: bool,
    },
    ContainsSet {
        target: TargetCols,
        matcher: ContainsSetMatcher,
        negate: bool,
    },
}

enum FileColSelector<'a> {
    Index(usize),
    Last,
    Name(&'a str),
}

struct PreviewListReader<'a, R> {
    inner: R,
    cancel: Option<&'a dyn Fn() -> bool>,
}

impl<R: std::io::Read> std::io::Read for PreviewListReader<'_, R> {
    fn read(&mut self, output: &mut [u8]) -> std::io::Result<usize> {
        // BufRead retries Interrupted errors. Cancellation must end this read.
        check_preview_cancel(self.cancel).map_err(std::io::Error::other)?;
        self.inner.read(output)
    }
}

fn load_file_value_set(
    path: &str,
    sheet: Option<&str>,
    sheet_quoted: bool,
    file_col: &FileColKey,
    cancel: Option<&dyn Fn() -> bool>,
) -> Result<HashSet<String>, ExprError> {
    check_preview_cancel(cancel)?;
    let selector = match file_col {
        FileColKey::Last => FileColSelector::Last,
        FileColKey::Named { col, quoted } => {
            if !quoted && !col.is_empty() && col.bytes().all(|b| b.is_ascii_digit()) {
                let idx = col.parse::<usize>().map_err(|_| ExprError::InvalidOperand {
                    op: "in",
                    detail: format!("invalid file column index '{col}'"),
                })?;
                if idx == 0 {
                    return Err(ExprError::InvalidOperand {
                        op: "in",
                        detail: "file column index must be 1-based (>= 1)".to_string(),
                    });
                }
                FileColSelector::Index(idx - 1)
            } else {
                FileColSelector::Name(col.as_str())
            }
        }
    };

    let p = Path::new(path);

    // Excel workbooks (`.xlsx`/`.xlsm`/`.xls`/`.xlsb`/`.ods`): load selected sheet (default #1)
    // and extract values from the explicitly requested column name, 1-based index, or `$NF`.
    if crate::excel::is_excel_path(p) {
        if cancel.is_some() {
            open_regular_file(p).map_err(|err| ExprError::FileRead {
                path: path.to_string(),
                detail: err.to_string(),
            })?;
        }
        let sheet_sel = match sheet {
            None => None,
            Some(s) if is_positional_sheet_token(s, sheet_quoted) => {
                let idx = s.parse::<usize>().map_err(|_| ExprError::InvalidOperand {
                    op: "in",
                    detail: format!("invalid sheet index '{s}'"),
                })?;
                if idx == 0 {
                    return Err(ExprError::InvalidOperand {
                        op: "in",
                        detail: "sheet index after '#' must be 1-based (>= 1)".to_string(),
                    });
                }
                Some(crate::excel::SheetSelector::Index(idx))
            }
            Some(s) => Some(crate::excel::SheetSelector::Name(s.to_string())),
        };
        let has_header = matches!(selector, FileColSelector::Name(_));
        let (tbl, _meta) =
            crate::excel::load_excel_sheet(p, sheet_sel.as_ref(), has_header).map_err(|e| {
                ExprError::FileRead {
                    path: path.to_string(),
                    detail: e.to_string(),
                }
            })?;
        let target_idx = match selector {
            FileColSelector::Index(idx) => {
                if tbl.num_rows() > 0 && idx >= tbl.num_cols() {
                    return Err(ExprError::UnknownFileColumn {
                        path: path.to_string(),
                        col: file_col.describe(),
                        hint: format!(" (file has {} column(s))", tbl.num_cols()),
                    });
                }
                idx
            }
            FileColSelector::Last => {
                if tbl.num_cols() == 0 {
                    return Ok(HashSet::new());
                }
                tbl.num_cols() - 1
            }
            FileColSelector::Name(col_name) => tbl
                .headers()
                .and_then(|hdrs| hdrs.iter().position(|h| h.trim() == col_name))
                .ok_or_else(|| {
                    let hint = tbl
                        .headers()
                        .and_then(|hdrs| {
                            crate::did_you_mean(col_name, hdrs.iter().map(|h| h.trim()))
                        })
                        .map(|s| format!(" — did you mean '{s}'?"))
                        .unwrap_or_default();
                    ExprError::UnknownFileColumn {
                        path: path.to_string(),
                        col: col_name.to_string(),
                        hint,
                    }
                })?,
        };
        let mut set = HashSet::new();
        for r in 0..tbl.num_rows() {
            if r % 1024 == 0 {
                check_preview_cancel(cancel)?;
            }
            let cell = tbl.cell(r, target_idx);
            let val = cell.trim();
            if !val.is_empty() {
                set.insert(val.to_string());
            }
        }
        return Ok(set);
    }

    let file = if cancel.is_some() { open_regular_file(p) } else { std::fs::File::open(p) }
        .map_err(|e| ExprError::FileRead {
        path: path.to_string(),
        detail: e.to_string(),
    })?;
    let name_lower = p
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let base_name = crate::compress::strip_compression_ext(&name_lower);
    let is_csv = base_name.ends_with(".csv");
    let is_tsv = base_name.ends_with(".tsv") || base_name.ends_with(".tab");
    let bio_format = detect_bio_format(p);
    let is_vcf = bio_format == BioFormat::Vcf;
    let is_gff = bio_format == BioFormat::Gff;
    let is_bed = bio_format.is_bed_like();
    let is_plain_text_positional = !is_csv
        && !is_tsv
        && !is_vcf
        && !is_gff
        && !is_bed
        && matches!(selector, FileColSelector::Index(_) | FileColSelector::Last);

    let delim = detect_delimiter(p);
    let reader =
        crate::compress::open_decompressed_reader(BufReader::new(file), Some(p)).map_err(|e| {
            ExprError::FileRead {
                path: path.to_string(),
                detail: e.to_string(),
            }
        })?;
    let mut buf_reader = BufReader::new(PreviewListReader { inner: reader, cancel });

    let mut set = HashSet::new();
    let mut line = String::new();
    let mut first_line = true;

    if bio_format == BioFormat::Sam {
        let index = match selector {
            FileColSelector::Index(index) => (index < crate::sam::COLUMNS.len()).then_some(index),
            FileColSelector::Last => Some(crate::sam::TAGS),
            FileColSelector::Name(name) => crate::sam::COLUMNS.iter().position(|&column| column == name),
        }.ok_or_else(|| ExprError::UnknownFileColumn {
            path: path.to_string(),
            col: file_col.describe(),
            hint: String::new(),
        })?;
        let mut reading_header = true;
        for line in buf_reader.lines() {
            let line = line.map_err(|err| ExprError::FileRead { path: path.to_string(), detail: err.to_string() })?;
            let line = line.trim_start_matches('\u{feff}');
            if line.is_empty() || reading_header && crate::sam::header(line) {
                continue;
            }
            reading_header = false;
            if !crate::sam::valid_record(line) {
                return Err(ExprError::FileRead { path: path.to_string(), detail: "Invalid SAM record".into() });
            }
            if let Some(cell) = crate::sam::fields(line).nth(index).filter(|value| !value.is_empty()) {
                set.insert(cell.to_string());
            }
        }
        return Ok(set);
    }

    if is_gff {
        let target_idx: Option<usize> = match selector {
            FileColSelector::Index(i) => Some(i),
            FileColSelector::Last => None,
            FileColSelector::Name(col_name) => {
                let gff_hdrs = crate::table::gff_headers();
                let idx = gff_hdrs
                    .iter()
                    .position(|&h| h == col_name)
                    .ok_or_else(|| {
                        let hint = crate::did_you_mean(col_name, gff_hdrs.iter().copied())
                            .map(|s| format!(" — did you mean '{s}'?"))
                            .unwrap_or_default();
                        ExprError::UnknownFileColumn {
                            path: path.to_string(),
                            col: col_name.to_string(),
                            hint,
                        }
                    })?;
                Some(idx)
            }
        };
        let mut seen_rows = false;
        let mut any_col_in_bounds = false;
        loop {
            line.clear();
            let n = buf_reader.read_line(&mut line).map_err(|e| ExprError::FileRead {
                path: path.to_string(),
                detail: e.to_string(),
            })?;
            if n == 0 {
                break;
            }
            let s = if first_line {
                first_line = false;
                line.strip_prefix('\u{feff}').unwrap_or(&line)
            } else {
                &line
            };
            let record = s.trim_end_matches(['\r', '\n']);
            if record.trim_end() == "##FASTA" {
                break;
            }
            if record.is_empty() || record.starts_with('#') {
                continue;
            }
            seen_rows = true;
            let cell_opt = match target_idx {
                Some(idx) => record.split(delim as char).nth(idx),
                None => record.split(delim as char).next_back(),
            };
            if let Some(cell) = cell_opt {
                any_col_in_bounds = true;
                let val = cell.trim();
                if !val.is_empty() {
                    set.insert(val.to_string());
                }
            }
        }
        if seen_rows && !any_col_in_bounds {
            return Err(ExprError::UnknownFileColumn {
                path: path.to_string(),
                col: file_col.describe(),
                hint: String::new(),
            });
        }
        return Ok(set);
    }

    if is_plain_text_positional {
        let mut seen_rows = false;
        let mut any_col_in_bounds = false;
        // Plain text word/ID lists (.txt, etc.) accessed by 1-based column index or `$NF`:
        // preserve literal quotes inside IDs rather than RFC 4180 unquoting.
        loop {
            line.clear();
            let n = buf_reader.read_line(&mut line).map_err(|e| ExprError::FileRead {
                path: path.to_string(),
                detail: e.to_string(),
            })?;
            if n == 0 {
                break;
            }
            let s = if first_line {
                first_line = false;
                line.strip_prefix('\u{feff}').unwrap_or(&line)
            } else {
                &line
            };
            let trimmed = s.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            seen_rows = true;
            let record = s.trim_end_matches(['\r', '\n']);
            let cell_opt = match selector {
                FileColSelector::Index(target_idx) => record.split('\t').nth(target_idx),
                FileColSelector::Last => record.split('\t').next_back(),
                FileColSelector::Name(_) => unreachable!(),
            };
            if let Some(cell) = cell_opt {
                any_col_in_bounds = true;
                let val = cell.trim();
                if !val.is_empty() {
                    set.insert(val.to_string());
                }
            }
        }
        if seen_rows && !any_col_in_bounds {
            return Err(ExprError::UnknownFileColumn {
                path: path.to_string(),
                col: file_col.describe(),
                hint: String::new(),
            });
        }
        return Ok(set);
    }

    if is_bed {
        // Peek up to 64 KB so format refinement and space-delimited BED detection match
        // `DataTable` and `peek_external_file_columns` identically (never hijacking tab-delimited
        // BED files on prose `#chrom ...` comments or multi-space lines).
        let mut prefix = Vec::with_capacity(8192);
        std::io::Read::read_to_end(
            &mut std::io::Read::take(std::io::Read::by_ref(&mut buf_reader), TABULAR_PROBE_BYTES as u64),
            &mut prefix,
        )
        .map_err(|e| ExprError::FileRead {
            path: path.to_string(),
            detail: e.to_string(),
        })?;
        let mut effective_format = bio_format;
        if effective_format == BioFormat::Bed
            && let Some(sub) = crate::table::refine_bed_format_from_bytes(&prefix)
        {
            effective_format = sub;
        }
        let effective_delim = if delim == b'\t' && crate::table::detect_bed_space_delimiter(&prefix)
        {
            b' '
        } else {
            delim
        };
        let mut bed_reader = BufReader::new(std::io::Read::chain(
            std::io::Cursor::new(prefix),
            buf_reader,
        ));
        let mut resolved_idx: Option<usize> = match selector {
            FileColSelector::Index(i) => Some(i),
            FileColSelector::Last | FileColSelector::Name(_) => None,
        };
        let mut used_explicit_header = false;
        let mut seen_header_or_data = false;
        let mut seen_rows = false;
        let mut any_col_in_bounds = false;
        let mut max_cols_seen = 0usize;
        loop {
            line.clear();
            let n = bed_reader.read_line(&mut line).map_err(|e| ExprError::FileRead {
                path: path.to_string(),
                detail: e.to_string(),
            })?;
            if n == 0 {
                break;
            }
            let s = if first_line {
                first_line = false;
                line.strip_prefix('\u{feff}').unwrap_or(&line)
            } else {
                &line
            };
            let trimmed_eol = s.trim_end_matches(['\r', '\n']);
            let trimmed_start = trimmed_eol.trim_start();
            if trimmed_start.is_empty() {
                continue;
            }
            if crate::table::is_bed_directive_line(trimmed_eol.as_bytes()) {
                if !seen_header_or_data
                    && effective_format == BioFormat::Bed
                    && let Some(sub) =
                        crate::table::bed_subtype_from_track_line(trimmed_eol.as_bytes())
                {
                    effective_format = sub;
                }
                continue;
            }
            if trimmed_start.starts_with('#') {
                if !seen_header_or_data {
                    let hdr_src = if effective_delim == b' ' {
                        trimmed_start.trim_end_matches(' ')
                    } else {
                        trimmed_start
                    };
                    let mut fields: Vec<String> = hdr_src
                        .split(effective_delim as char)
                        .map(|f| f.trim().to_string())
                        .collect();
                    if crate::table::is_bed_commented_header(&fields) {
                        seen_header_or_data = true;
                        used_explicit_header = true;
                        if let Some(first) = fields.first_mut()
                            && let Some(stripped) = first.strip_prefix('#')
                        {
                            *first = stripped.trim().to_string();
                        }
                        if let FileColSelector::Name(col_name) = selector {
                            let idx = fields
                                .iter()
                                .position(|f| f == col_name)
                                .ok_or_else(|| {
                                    let hint = crate::did_you_mean(col_name, &fields)
                                        .map(|s| format!(" — did you mean '{s}'?"))
                                        .unwrap_or_default();
                                    ExprError::UnknownFileColumn {
                                        path: path.to_string(),
                                        col: col_name.to_string(),
                                        hint,
                                    }
                                })?;
                            resolved_idx = Some(idx);
                        }
                    }
                }
                continue;
            }

            let split_src = if effective_delim == b' ' {
                trimmed_start.trim_end_matches(' ')
            } else {
                trimmed_eol
            };
            let fields: Vec<String> = split_src
                .split(effective_delim as char)
                .map(|f| f.trim().to_string())
                .collect();
            if !seen_header_or_data {
                seen_header_or_data = true;
                if crate::table::is_bed_explicit_header(&fields) {
                    used_explicit_header = true;
                    if let FileColSelector::Name(col_name) = selector {
                        let idx = fields
                            .iter()
                            .position(|f| f == col_name)
                            .ok_or_else(|| {
                                let hint = crate::did_you_mean(col_name, &fields)
                                    .map(|s| format!(" — did you mean '{s}'?"))
                                    .unwrap_or_default();
                                ExprError::UnknownFileColumn {
                                    path: path.to_string(),
                                    col: col_name.to_string(),
                                    hint,
                                }
                            })?;
                        resolved_idx = Some(idx);
                    }
                    continue;
                } else if let FileColSelector::Name(col_name) = selector {
                    // Resolve against the full standard schema of `effective_format` (plus
                    // `col_<N>`) so variable-column BED files (e.g. BED3 row 1, BED6 row 2)
                    // still resolve `$name` cleanly; out-of-bounds is checked after scanning.
                    resolved_idx = crate::table::bed_std_col_index(effective_format, col_name);
                }
            }

            seen_rows = true;
            max_cols_seen = max_cols_seen.max(fields.len());
            let cell_opt = match selector {
                FileColSelector::Last => fields.last(),
                FileColSelector::Index(_) | FileColSelector::Name(_) => {
                    resolved_idx.and_then(|idx| fields.get(idx))
                }
            };
            if let Some(cell) = cell_opt {
                any_col_in_bounds = true;
                if !cell.is_empty() {
                    set.insert(cell.clone());
                }
            }
        }
        if let FileColSelector::Name(col_name) = selector
            && (resolved_idx.is_none() || (!used_explicit_header && seen_rows && !any_col_in_bounds))
        {
            let hint = if !used_explicit_header && max_cols_seen > 0 {
                let std_hdrs =
                    crate::table::bed_headers_for_format(effective_format, max_cols_seen);
                crate::did_you_mean(col_name, &std_hdrs)
                    .map(|s| format!(" — did you mean '{s}'?"))
                    .unwrap_or_default()
            } else {
                String::new()
            };
            return Err(ExprError::UnknownFileColumn {
                path: path.to_string(),
                col: col_name.to_string(),
                hint,
            });
        }
        if matches!(selector, FileColSelector::Index(_)) && seen_rows && !any_col_in_bounds {
            return Err(ExprError::UnknownFileColumn {
                path: path.to_string(),
                col: file_col.describe(),
                hint: String::new(),
            });
        }
        return Ok(set);
    }

    let mut resolved_idx: Option<usize> = match selector {
        FileColSelector::Index(i) => Some(i),
        FileColSelector::Last | FileColSelector::Name(_) => None,
    };
    let mut seen_rows = false;
    let mut any_col_in_bounds = false;
    let mut record = String::new();
    // For standard TSV/CSV files, peek up to 64 KB and use `table::skip_standard_leading_comments_offset`
    // so single-`#` headers (like `#gene\tcount`) are preserved identically to `DataTable`.
    let mut std_prefix = Vec::new();
    let mut std_skip_offset = 0usize;
    if !is_vcf {
        std::io::Read::read_to_end(
            &mut std::io::Read::take(std::io::Read::by_ref(&mut buf_reader), TABULAR_PROBE_BYTES as u64),
            &mut std_prefix,
        )
        .map_err(|e| ExprError::FileRead {
            path: path.to_string(),
            detail: e.to_string(),
        })?;
        let bom_off = if std_prefix.starts_with(b"\xEF\xBB\xBF") {
            3
        } else {
            0
        };
        std_skip_offset = bom_off
            + crate::table::skip_standard_leading_comments_offset(
                &std_prefix[bom_off..],
                delim,
                Some(b'"'),
            );
    }
    let mut chained_reader = BufReader::new(std::io::Read::chain(
        std::io::Cursor::new(&std_prefix[std_skip_offset..]),
        buf_reader,
    ));
    let quote = (!is_vcf).then_some(b'"');
    let mut first_record = true;
    while read_tabular_record(
        &mut chained_reader, delim, quote, is_vcf && first_record,
        &mut first_line, &mut line, &mut record,
    ).map_err(|error| ExprError::FileRead {
        path: path.to_string(),
        detail: error.to_string(),
    })? {
        let first_rec = std::mem::replace(&mut first_record, false);

        if is_vcf
            && first_rec
            && record.starts_with('#')
            && matches!(selector, FileColSelector::Index(_) | FileColSelector::Last)
        {
            // Skip VCF `#CHROM\tPOS...` header line for positional selectors so `#CHROM` isn't a value.
            continue;
        }

        if matches!(selector, FileColSelector::Last) {
            seen_rows = true;
            if let Some(cell) = record_fields(&record, delim, quote).last() {
                any_col_in_bounds = true;
                let val = if is_vcf { cell.trim() } else { cell.as_ref() };
                if !val.is_empty() {
                    set.insert(val.to_string());
                }
            }
            continue;
        }
        let Some(target_idx) = resolved_idx else {
            let FileColSelector::Name(col_name) = selector else {
                unreachable!();
            };
            let mut fields: Vec<_> = record_fields(&record, delim, quote).collect();
            if is_vcf
                && let Some(first) = fields.first_mut()
                && let Some(stripped) = first.strip_prefix('#')
            {
                *first = Cow::Owned(stripped.to_string());
            }
            let idx = fields
                .iter()
                .position(|f| f.trim() == col_name)
                .ok_or_else(|| {
                    let hint = crate::did_you_mean(col_name, fields.iter().map(|f| f.trim()))
                        .map(|s| format!(" — did you mean '{s}'?"))
                        .unwrap_or_default();
                    ExprError::UnknownFileColumn {
                        path: path.to_string(),
                        col: col_name.to_string(),
                        hint,
                    }
                })?;
            resolved_idx = Some(idx);
            continue;
        };

        seen_rows = true;
        if let Some(cell) = record_fields(&record, delim, quote).nth(target_idx) {
            any_col_in_bounds = true;
            let val = if is_vcf { cell.trim() } else { cell.as_ref() };
            if !val.is_empty() {
                set.insert(val.to_string());
            }
        }
    }

    if let FileColSelector::Name(col_name) = selector
        && resolved_idx.is_none()
    {
        return Err(ExprError::UnknownFileColumn {
            path: path.to_string(),
            col: col_name.to_string(),
            hint: String::new(),
        });
    }
    if matches!(selector, FileColSelector::Index(_)) && seen_rows && !any_col_in_bounds {
        return Err(ExprError::UnknownFileColumn {
            path: path.to_string(),
            col: file_col.describe(),
            hint: String::new(),
        });
    }

    Ok(set)
}

/// Preview metadata for a single column of an external `@file` (used by `FilterModal` autocomplete).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExternalColPreview {
    /// 1-based column index in the external file/sheet.
    pub index: usize,
    /// Optional header name (present for delimited TSV/CSV and Excel sheets; `None` for 1-col plain text lists).
    pub header: Option<String>,
    /// Up to 3 sample values from the column.
    pub samples: Vec<String>,
}

/// Peeks the columns and sample values of an external `@file` (at most 64 KB for compressed/text files).
/// Returns an empty vector if the file does not exist or cannot be parsed.
pub fn peek_external_file_columns(
    path: &str,
    sheet: Option<&str>,
    sheet_quoted: bool,
) -> Vec<ExternalColPreview> {
    let p = Path::new(path);
    if !p.is_file() {
        return Vec::new();
    }

    #[cfg(feature = "excel")]
    if crate::excel::is_excel_path(p) {
        let selector = sheet.map(|s| {
            if is_positional_sheet_token(s, sheet_quoted)
                && let Ok(n) = s.parse::<usize>()
                && n > 0
            {
                crate::excel::SheetSelector::Index(n)
            } else {
                crate::excel::SheetSelector::Name(s.to_string())
            }
        });
        let Ok(cols) = crate::excel::peek_excel_headers_and_samples(p, selector.as_ref(), true, 12)
        else {
            return Vec::new();
        };
        return cols
            .into_iter()
            .enumerate()
            .map(|(c, (header, samples))| ExternalColPreview {
                index: c + 1,
                header,
                samples,
            })
            .collect();
    }

    #[cfg(not(feature = "excel"))]
    {
        let _ = (sheet, sheet_quoted);
        if crate::excel::is_excel_path(p) {
            return Vec::new();
        }
    }

    let Ok(mut bytes) = probe_tabular_file(p) else {
        return Vec::new();
    };
    if bytes.len() == TABULAR_PROBE_BYTES {
        if let Some(pos) = memchr::memrchr(b'\n', &bytes) {
            bytes.truncate(pos + 1);
        } else if let Err(error) = std::str::from_utf8(&bytes)
            && error.error_len().is_none()
        {
            bytes.truncate(error.valid_up_to());
        }
    }
    let name_lower = p
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let base_name = crate::compress::strip_compression_ext(&name_lower);
    let is_csv = base_name.ends_with(".csv");
    let is_tsv = base_name.ends_with(".tsv") || base_name.ends_with(".tab");
    let mut bio_format = detect_bio_format(p);
    let is_vcf = bio_format == BioFormat::Vcf;
    let is_gff = bio_format == BioFormat::Gff;
    let is_bed = bio_format.is_bed_like();
    let mut delim = detect_delimiter(p);
    if bio_format == BioFormat::Bed
        && let Some(refined) = crate::table::refine_bed_format_from_bytes(&bytes)
    {
        bio_format = refined;
    }
    if is_bed && delim == b'\t' && crate::table::detect_bed_space_delimiter(&bytes) {
        delim = b' ';
    }
    if bio_format == BioFormat::Sam {
        let data = DataTable::from_reader_with_format(bytes.as_slice(), false, crate::table::LoadOptions::default(), BioFormat::Sam);
        return crate::sam::COLUMNS.iter().enumerate().map(|(index, &header)| {
            let samples = data.as_ref().map_or_else(|_| Vec::new(), |table| {
                (0..table.num_rows().min(12)).map(|row| table.cell(row, index))
                    .filter(|value| !value.is_empty()).take(3).map(std::borrow::Cow::into_owned).collect()
            });
            ExternalColPreview { index: index + 1, header: Some(header.into()), samples }
        }).collect();
    }

    if is_gff {
        let mut cursor = BufReader::new(std::io::Cursor::new(bytes));
        let mut data_rows: Vec<Vec<String>> = Vec::new();
        let mut line = String::new();
        let mut first_line = true;
        while data_rows.len() < 12 {
            line.clear();
            let Ok(n) = cursor.read_line(&mut line) else {
                break;
            };
            if n == 0 {
                break;
            }
            let s = if first_line {
                first_line = false;
                line.strip_prefix('\u{feff}').unwrap_or(&line)
            } else {
                &line
            };
            let rec = s.trim_end_matches(['\r', '\n']);
            if rec.trim_end() == "##FASTA" {
                break;
            }
            if rec.is_empty() || rec.starts_with('#') {
                continue;
            }
            data_rows.push(rec.split(delim as char).map(|c| c.trim().to_string()).collect());
        }
        let gff_hdrs = crate::table::gff_headers();
        let num_cols = data_rows.iter().map(Vec::len).max().unwrap_or(0).max(gff_hdrs.len());
        let mut out = Vec::with_capacity(num_cols);
        for c in 0..num_cols {
            let header = gff_hdrs.get(c).map(|&h| h.to_string());
            let mut samples = Vec::new();
            for row in &data_rows {
                if let Some(cell) = row.get(c) {
                    let trimmed = cell.trim();
                    if !trimmed.is_empty() && !samples.iter().any(|s| s == trimmed) {
                        samples.push(trimmed.to_string());
                        if samples.len() >= 3 {
                            break;
                        }
                    }
                }
            }
            out.push(ExternalColPreview {
                index: c + 1,
                header,
                samples,
            });
        }
        return out;
    }
    if !is_vcf && !is_bed {
        let bom_off = if bytes.starts_with(b"\xEF\xBB\xBF") {
            3
        } else {
            0
        };
        let skip = bom_off
            + crate::table::skip_standard_leading_comments_offset(
                &bytes[bom_off..],
                delim,
                Some(b'"'),
            );
        if skip > 0 && skip <= bytes.len() {
            bytes = bytes[skip..].to_vec();
        }
    }
    let mut cursor = BufReader::new(std::io::Cursor::new(bytes));

    if is_bed {
        let mut explicit_hdrs: Option<Vec<String>> = None;
        let mut data_rows: Vec<Vec<String>> = Vec::new();
        let mut line = String::new();
        let mut first_line = true;
        while data_rows.len() < 16 {
            line.clear();
            let Ok(n) = cursor.read_line(&mut line) else {
                break;
            };
            if n == 0 {
                break;
            }
            let s = if first_line {
                first_line = false;
                line.strip_prefix('\u{feff}').unwrap_or(&line)
            } else {
                &line
            };
            let trimmed_eol = s.trim_end_matches(['\r', '\n']);
            let trimmed_start = trimmed_eol.trim_start();
            if trimmed_start.is_empty()
                || crate::table::is_bed_directive_line(trimmed_eol.as_bytes())
            {
                continue;
            }
            if trimmed_start.starts_with('#') {
                if explicit_hdrs.is_none() && data_rows.is_empty() {
                    let hdr_src = if delim == b' ' {
                        trimmed_start.trim_end_matches(' ')
                    } else {
                        trimmed_start
                    };
                    let mut fields: Vec<String> = hdr_src
                        .split(delim as char)
                        .map(|f| f.trim().to_string())
                        .collect();
                    if crate::table::is_bed_commented_header(&fields) {
                        if let Some(first) = fields.first_mut()
                            && let Some(stripped) = first.strip_prefix('#')
                        {
                            *first = stripped.trim().to_string();
                        }
                        explicit_hdrs = Some(fields);
                    }
                }
                continue;
            }
            let split_src = if delim == b' ' {
                trimmed_start.trim_end_matches(' ')
            } else {
                trimmed_eol
            };
            let fields: Vec<String> = split_src
                .split(delim as char)
                .map(|f| f.trim().to_string())
                .collect();
            if explicit_hdrs.is_none()
                && data_rows.is_empty()
                && crate::table::is_bed_explicit_header(&fields)
            {
                explicit_hdrs = Some(fields);
                continue;
            }
            if !fields.is_empty() {
                data_rows.push(fields);
            }
        }
        let num_cols = data_rows
            .iter()
            .map(Vec::len)
            .max()
            .unwrap_or(0)
            .max(explicit_hdrs.as_ref().map_or(0, Vec::len));
        if num_cols == 0 {
            return Vec::new();
        }
        let headers = explicit_hdrs
            .unwrap_or_else(|| crate::table::bed_headers_for_format(bio_format, num_cols));
        let mut out = Vec::with_capacity(num_cols);
        for c in 0..num_cols {
            let mut samples = Vec::new();
            for row in &data_rows {
                if let Some(cell) = row.get(c) {
                    let trimmed = cell.trim();
                    if !trimmed.is_empty() && !samples.iter().any(|s| s == trimmed) {
                        samples.push(trimmed.to_string());
                        if samples.len() >= 3 {
                            break;
                        }
                    }
                }
            }
            out.push(ExternalColPreview {
                index: c + 1,
                header: headers.get(c).cloned().filter(|h| !h.is_empty()),
                samples,
            });
        }
        return out;
    }

    let mut rows: Vec<Vec<String>> = Vec::new();
    let mut line = String::new();
    let mut record = String::new();
    let mut first_line = true;
    let quote = (is_csv || is_tsv).then_some(b'"');
    while rows.len() < 8
        && read_tabular_record(
            &mut cursor, delim, quote, is_vcf && rows.is_empty(),
            &mut first_line, &mut line, &mut record,
        ).unwrap_or(false)
    {
        let mut fields: Vec<_> = record_fields(&record, delim, quote)
            .map(Cow::into_owned)
            .collect();
        if is_vcf
            && rows.is_empty()
            && let Some(first) = fields.first_mut()
            && let Some(stripped) = first.strip_prefix('#')
        {
            *first = stripped.to_string();
        }
        rows.push(fields);
    }
    if rows.is_empty() {
        return Vec::new();
    }

    let num_cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let treat_first_as_header = is_csv || is_tsv || is_vcf || num_cols > 1;
    let mut out = Vec::with_capacity(num_cols);
    for c in 0..num_cols {
        let header = if treat_first_as_header {
            rows[0]
                .get(c)
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
        } else {
            None
        };
        let data_start = usize::from(treat_first_as_header);
        let mut samples = Vec::new();
        for row in rows.iter().skip(data_start) {
            if let Some(cell) = row.get(c) {
                let trimmed = cell.trim();
                if !trimmed.is_empty() && !samples.iter().any(|s| s == trimmed) {
                    samples.push(trimmed.to_string());
                    if samples.len() >= 3 {
                        break;
                    }
                }
            }
        }
        out.push(ExternalColPreview {
            index: c + 1,
            header,
            samples,
        });
    }
    out
}

/// Formats an external `@file` column selector using unified `$` syntax (`$1`, `$gene`, `${Col Name}`),
/// matching current-table column references and enabling `$NF` for the last column.
pub fn format_external_col_selector(col: &ExternalColPreview) -> String {
    match &col.header {
        Some(h) if !h.is_empty() => format_named_col_ref(h),
        _ => format!("${}", col.index),
    }
}

impl CompiledNode {
    fn eval(&self, table: &DataTable, row_idx: usize) -> bool {
        match self {
            CompiledNode::And(items) => items.iter().all(|n| n.eval(table, row_idx)),
            CompiledNode::Or(items) => items.iter().any(|n| n.eval(table, row_idx)),
            CompiledNode::Not(inner) => !inner.eval(table, row_idx),
            CompiledNode::IsNa(phys_col) => table.is_na(table.cell(row_idx, *phys_col).as_ref()),
            CompiledNode::HasKv {
                phys_col,
                key,
                value,
                dialect,
            } => crate::kv::row_has_kv_pair(table, row_idx, *phys_col, *dialect, key, value),
            CompiledNode::ColNumCmp { nums, op, rhs } => {
                cmp_number(nums.get(row_idx), *op, *rhs)
            }
            CompiledNode::ColColNumCmp {
                lhs_nums,
                op,
                rhs_nums,
            } => {
                cmp_number(lhs_nums.get(row_idx), *op, rhs_nums.get(row_idx))
            }
            CompiledNode::ColColEq {
                lhs_col,
                lhs_nums,
                rhs_col,
                rhs_nums,
                negate,
            } => {
                let eq = if let (Some(lnums), Some(rnums)) = (lhs_nums, rhs_nums) {
                    let ln = lnums.get(row_idx).copied().unwrap_or(f64::NAN);
                    let rn = rnums.get(row_idx).copied().unwrap_or(f64::NAN);
                    if ln.is_finite() && rn.is_finite() {
                        ln == rn
                            && exact_cell_numeric_eq(
                                table.cell(row_idx, *lhs_col).as_ref(),
                                table.cell(row_idx, *rhs_col).as_ref(),
                            )
                    } else {
                        table.cell(row_idx, *lhs_col).as_ref()
                            == table.cell(row_idx, *rhs_col).as_ref()
                    }
                } else {
                    let a = table.cell(row_idx, *lhs_col);
                    let b = table.cell(row_idx, *rhs_col);
                    exact_cell_numeric_eq(a.as_ref(), b.as_ref())
                };
                if *negate { !eq } else { eq }
            }
            CompiledNode::ColColContains { lhs_col, rhs_col } => {
                let needle = table.cell(row_idx, *rhs_col);
                table.cell(row_idx, *lhs_col).contains(needle.as_ref())
            }
            CompiledNode::EqLitNum {
                cols,
                raw,
                val,
                negate,
            } => {
                let matched = match cols {
                    TargetNumCols::Single { phys_col, nums } => {
                        eval_eq_lit_num_cell(table, row_idx, *phys_col, nums.as_deref(), raw, *val)
                    }
                    TargetNumCols::Many(cols) => match cols.as_slice() {
                        [] => false,
                        [(phys_col, nums)] => eval_eq_lit_num_cell(
                            table,
                            row_idx,
                            *phys_col,
                            nums.as_deref(),
                            raw,
                            *val,
                        ),
                        _ => {
                            let mut decoded = None;
                            cols.iter().any(|(phys_col, nums)| {
                                if let Some(nums) = nums {
                                    let num = nums.get(row_idx).copied().unwrap_or(f64::NAN);
                                    if num.is_finite() {
                                        if num != *val {
                                            return false;
                                        }
                                        let cells = decoded
                                            .get_or_insert_with(|| table.row_cells(row_idx));
                                        let cell =
                                            cells.get(*phys_col).map(|c| c.as_ref()).unwrap_or("");
                                        exact_cell_numeric_eq(cell, raw)
                                    } else {
                                        let cells = decoded
                                            .get_or_insert_with(|| table.row_cells(row_idx));
                                        cells.get(*phys_col).map(|c| c.as_ref()).unwrap_or("")
                                            == raw
                                    }
                                } else {
                                    let cells =
                                        decoded.get_or_insert_with(|| table.row_cells(row_idx));
                                    let cell =
                                        cells.get(*phys_col).map(|c| c.as_ref()).unwrap_or("");
                                    exact_cell_numeric_eq(cell, raw)
                                }
                            })
                        }
                    },
                };
                if *negate { !matched } else { matched }
            }
            CompiledNode::EqLitStr {
                target,
                val,
                negate,
            } => {
                let matched = target.any_cell(table, row_idx, |s| s == val);
                if *negate { !matched } else { matched }
            }
            CompiledNode::EqNa { target, negate } => {
                let matched = target.any_cell(table, row_idx, |s| table.is_na(s));
                if *negate { !matched } else { matched }
            }
            CompiledNode::RowRegex { cols, re, negate } => {
                let mut text = String::new();
                let mut cells = Vec::new();
                table.join_row_fields(row_idx, cols, &mut cells, &mut text);
                re.is_match(&text) != *negate
            }
            CompiledNode::Regex { target, re, negate } => {
                let matched = target.any_cell(table, row_idx, |s| re.is_match(s));
                if *negate { !matched } else { matched }
            }
            CompiledNode::Contains { target, needle } => {
                target.any_cell(table, row_idx, |s| s.contains(needle.as_str()))
            }
            CompiledNode::InList {
                cols,
                str_set,
                num_bits,
                match_na,
                negate,
            } => {
                let matched = match cols {
                    TargetNumCols::Single { phys_col, nums } => {
                        let cell = table.cell(row_idx, *phys_col);
                        eval_in_list_cell(
                            table,
                            row_idx,
                            cell.as_ref(),
                            nums.as_deref(),
                            str_set,
                            num_bits,
                            *match_na,
                        )
                    }
                    TargetNumCols::Many(cols) => match cols.as_slice() {
                        [] => false,
                        [(phys_col, nums)] => {
                            let cell = table.cell(row_idx, *phys_col);
                            eval_in_list_cell(
                                table,
                                row_idx,
                                cell.as_ref(),
                                nums.as_deref(),
                                str_set,
                                num_bits,
                                *match_na,
                            )
                        }
                        _ => {
                            let cells = table.row_cells(row_idx);
                            cols.iter().any(|(phys_col, nums)| {
                                let cell = cells.get(*phys_col).map(|c| c.as_ref()).unwrap_or("");
                                eval_in_list_cell(
                                    table,
                                    row_idx,
                                    cell,
                                    nums.as_deref(),
                                    str_set,
                                    num_bits,
                                    *match_na,
                                )
                            })
                        }
                    },
                };
                if *negate { !matched } else { matched }
            }
            CompiledNode::InSet {
                target,
                set,
                negate,
            } => {
                let matched = target.any_cell(table, row_idx, |s| set.contains(s));
                if *negate { !matched } else { matched }
            }
            CompiledNode::ContainsSet {
                target,
                matcher,
                negate,
            } => {
                let matched = target.any_cell(table, row_idx, |s| matcher.is_match(s));
                if *negate { !matched } else { matched }
            }
        }
    }
}

#[inline]
fn eval_eq_lit_num_cell(
    table: &DataTable,
    row_idx: usize,
    phys_col: usize,
    nums: Option<&Vec<f64>>,
    raw: &str,
    val: f64,
) -> bool {
    if let Some(nums) = nums {
        let num = nums.get(row_idx).copied().unwrap_or(f64::NAN);
        if num.is_finite() {
            num == val && exact_cell_numeric_eq(table.cell(row_idx, phys_col).as_ref(), raw)
        } else {
            table.cell(row_idx, phys_col).as_ref() == raw
        }
    } else {
        exact_cell_numeric_eq(table.cell(row_idx, phys_col).as_ref(), raw)
    }
}

#[inline]
fn eval_in_list_cell(
    table: &DataTable,
    row_idx: usize,
    cell: &str,
    nums: Option<&Vec<f64>>,
    str_set: &HashSet<String>,
    num_bits: &HashSet<u64>,
    match_na: bool,
) -> bool {
    if (match_na && table.is_na(cell)) || str_set.contains(cell) {
        return true;
    }
    if let Some(nums) = nums {
        let v = nums.get(row_idx).copied().unwrap_or(f64::NAN);
        v.is_finite()
            && num_bits.contains(&normalize_f64_bits(v))
            && crate::table::parse_exact_f64_for_eq(cell).is_some()
    } else if !num_bits.is_empty() {
        crate::table::parse_exact_f64_for_eq(cell)
            .is_some_and(|v| num_bits.contains(&normalize_f64_bits(v)))
    } else {
        false
    }
}

fn whole_row_any_cell(
    table: &DataTable,
    row_idx: usize,
    cols: &[usize],
    mut pred: impl FnMut(&str) -> bool,
) -> bool {
    const LAZY_PROBE_COLS: usize = 2;
    const LAZY_ONLY_MAX_COLS: usize = 4;

    if cols.len() <= LAZY_ONLY_MAX_COLS {
        return cols
            .iter()
            .any(|&phys_col| pred(table.cell(row_idx, phys_col).as_ref()));
    }

    // Probe the first couple of visible columns lazily so high-hit / first-cell-hit predicates
    // short-circuit without decoding all hidden physical columns.
    for &phys_col in &cols[..LAZY_PROBE_COLS] {
        if pred(table.cell(row_idx, phys_col).as_ref()) {
            return true;
        }
    }

    // Wide miss path: decode the row once in bulk rather than re-scanning from byte 0 per column.
    let cells = table.row_cells(row_idx);
    cols[LAZY_PROBE_COLS..]
        .iter()
        .any(|&phys_col| pred(cells.get(phys_col).map(|c| c.as_ref()).unwrap_or("")))
}

/// Verifies lossless equality between two cells/literals that already matched as finite `f64`,
/// preventing false positives on `>2^53` integers, leading-zero IDs (`"00123"` vs `"123"`),
/// and subnormal underflow (`"1e-400"` vs `"0"`).
#[inline]
fn exact_cell_numeric_eq(a: &str, b: &str) -> bool {
    if a == b {
        return true;
    }
    match (
        crate::table::parse_exact_f64_for_eq(a),
        crate::table::parse_exact_f64_for_eq(b),
    ) {
        (Some(va), Some(vb)) => va == vb,
        _ => false,
    }
}

fn cmp_number(
    lhs: Option<crate::ordered_number::OrderedNumber>,
    op: NumOp,
    rhs: Option<crate::ordered_number::OrderedNumber>,
) -> bool {
    let (Some(lhs), Some(rhs)) = (lhs, rhs) else {
        return false;
    };
    let order = lhs.cmp(rhs);
    match op {
        NumOp::Gt => order.is_gt(),
        NumOp::Ge => order.is_ge(),
        NumOp::Lt => order.is_lt(),
        NumOp::Le => order.is_le(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keyword_matcher_build_failure_is_an_expression_error() {
        let set = HashSet::from([String::from("TP53")]);
        let error = ContainsSetMatcher::build_with(&set, "genes.txt", |patterns| {
            assert_eq!(patterns, vec!["TP53"]);
            Err("pattern length exceeds the builder limit")
        }).unwrap_err();
        assert_eq!(error, ExprError::KeywordMatcherBuild {
            path: "genes.txt".into(),
            detail: "pattern length exceeds the builder limit".into(),
        });
    }

    #[test]
    fn invalid_column_is_reported_before_external_io() {
        let table = sample_table();
        let result = parse_and_compile(
            "$1 contains @missing_dir/genes.txt:$1 and $missing == 1", &table, &[0],
        );
        assert!(matches!(result, Err(ExprError::UnknownColumn { .. })), "{result:?}");
    }

    #[test]
    fn failed_filter_compilation_discards_new_file_snapshots() {
        let table = DataTable::from_reader(b"gene\nTP53\n".as_slice(), false, Default::default()).unwrap();
        let path = std::env::temp_dir().join(format!("vitab_snapshot_abort_{}.txt", std::process::id()));
        std::fs::write(&path, "TP53\n").unwrap();
        let mut snapshots = FileListSnapshots::new();
        let expr = format!(r#"$gene contains @"{0}":$1 and $gene contains @"{0}/missing":$1"#, path.display());
        let result = parse_and_compile_with_snapshots(&expr, &table, &[0], &mut snapshots);
        std::fs::remove_file(path).unwrap();
        assert!(matches!(result, Err(ExprError::FileRead { .. })), "{result:?}");
        assert!(snapshots.is_empty());
    }
    use crate::table::{DataTable, LoadOptions};

    fn sample_table() -> DataTable {
        let raw = "chrom\tmaf\tgene-id\tread_depth\ttag\n1\t0.50\tMTOR\t200\tCNV\n2\tNA\tTP73\t50\tNA\nX\t5e-08\tFAAP20\t300\t\n";
        DataTable::from_reader(
            raw.as_bytes(),
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap()
    }

    #[test]
    fn evaluates_barewords_na_vs_quoted_na_and_hidden_colname() {
        let t = sample_table();
        // Visible cols: [0 (chrom), 4 (tag)] -> read_depth (3) & maf (1) are hidden!
        let vis = [0usize, 4];
        let f1 = parse_and_compile("$2 != NA && $read_depth >= 100 && $2 == CNV", &t, &vis).unwrap();
        assert_eq!(f1.filter_rows_parallel(&t, &[0, 1, 2]), vec![0]);

        let f2 = parse_and_compile("$2 == \"NA\"", &t, &vis).unwrap();
        assert_eq!(f2.filter_rows_parallel(&t, &[0, 1, 2]), vec![1]); // does NOT match empty ""

        let f3 = parse_and_compile("$2 == NA", &t, &vis).unwrap();
        assert_eq!(f3.filter_rows_parallel(&t, &[0, 1, 2]), vec![1, 2]); // matches both "NA" and ""
    }

    #[test]
    fn evaluates_numeric_sci_notation_regex_contains_and_special_header() {
        let t = sample_table();
        let vis = [0, 1, 2, 3, 4];
        let f = parse_and_compile("${gene-id} =~ \"^MT|FA\" && $maf > 1e-9", &t, &vis).unwrap();
        assert_eq!(f.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 2]);

        let f_eq = parse_and_compile("$maf == 0.5", &t, &vis).unwrap();
        assert_eq!(f_eq.filter_rows_parallel(&t, &[0, 1, 2]), vec![0]); // "0.50" == 0.5
    }

    #[test]
    fn rejects_out_of_bounds_visible_index_and_rewrites_on_reorder() {
        let t = sample_table();
        assert!(parse_and_compile("$3 == MTOR", &t, &[0, 4]).is_err());

        let rewritten =
            rewrite_positional_refs("$2 > 0.1 && $1 == 1", &t, &[0, 1, 2], &[2, 0]).unwrap();
        assert_eq!(rewritten, "$maf > 0.1 && $chrom == 1");
    }

    #[test]
    fn duplicate_header_rewrite_keeps_new_index_and_rejects_ambiguous_hide() {
        let t = DataTable::from_reader(
            &b"score\tscore\n0.1\t0.9\n"[..],
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        // Swapping [0, 1] -> [1, 0]: $1 must update to $2 (NOT $score, which would rebind to 0.9!)
        let rw = rewrite_positional_refs("$1 < 0.5", &t, &[0, 1], &[1, 0]).unwrap();
        assert_eq!(rw, "$2 < 0.5");
        // Hiding referenced duplicate col 0 must be safely rejected
        assert!(rewrite_positional_refs("$1 < 0.5", &t, &[0, 1], &[1]).is_err());
    }

    #[test]
    fn no_header_rewrite_updates_index_or_errors_when_hidden() {
        let t = DataTable::from_reader(
            &b"1\t0.5\n2\t0.1\n"[..],
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: false,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        let rw = rewrite_positional_refs("$2 > 0.2", &t, &[0, 1], &[1, 0]).unwrap();
        assert_eq!(rw, "$1 > 0.2");
        assert!(rewrite_positional_refs("$2 > 0.2", &t, &[0, 1], &[0]).is_err());
    }

    #[test]
    fn evaluates_contains_not_regex_is_na_and_precedence() {
        let t = sample_table();
        let vis = [0, 1, 2, 3, 4];

        let f_contains = parse_and_compile("$\"gene-id\" contains \"AP2\"", &t, &vis).unwrap();
        assert_eq!(f_contains.filter_rows_parallel(&t, &[0, 1, 2]), vec![2]);

        let f_missing_col = parse_and_compile("$gene_id_missing == \"x\"", &t, &vis);
        assert!(matches!(f_missing_col, Err(ExprError::UnknownColumn { .. })));

        let f_bang_re = parse_and_compile("${gene-id} !~ \"^MT\" && !is_na($tag)", &t, &vis).unwrap();
        assert_eq!(f_bang_re.filter_rows_parallel(&t, &[0, 1, 2]), Vec::<u32>::new());

        // Precedence: && binds tighter than ||
        // row 0: chrom=1 (false for == X), maf=0.5 (true), read_depth=200 (true) -> true via left side
        // row 1: chrom=2 (false), maf=NA (false), read_depth=50 (false) -> false
        // row 2: chrom=X (true) -> true even though tag == ""
        let f_prec = parse_and_compile(
            "$chrom == X or $maf >= 0.5 and $read_depth > 100",
            &t,
            &vis,
        )
        .unwrap();
        assert_eq!(f_prec.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 2]);

        // Parentheses override && > ||
        let f_paren = parse_and_compile(
            "($chrom == X or $maf >= 0.5) and $read_depth >= 300",
            &t,
            &vis,
        )
        .unwrap();
        assert_eq!(f_paren.filter_rows_parallel(&t, &[0, 1, 2]), vec![2]);

        // `not` unary operator & regex escape preservation (`\d+`)
        let f_not = parse_and_compile("not is_na($maf) && ${gene-id} =~ \"\\d+\"", &t, &vis).unwrap();
        assert_eq!(f_not.filter_rows_parallel(&t, &[0, 1, 2]), vec![2]);
    }

    #[test]
    fn evaluates_numeric_nan_non_numeric_and_equality_variants() {
        let t = sample_table();
        let vis = [0, 1, 2, 3, 4];

        // Non-numeric cell ("X") and NA cell ("NA") return false for <, <=, >, >=
        let f_lt = parse_and_compile("$chrom < 2", &t, &vis).unwrap();
        assert_eq!(f_lt.filter_rows_parallel(&t, &[0, 1, 2]), vec![0]);
        let f_le = parse_and_compile("$maf <= 1", &t, &vis).unwrap();
        assert_eq!(f_le.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 2]);

        // Non-numeric RHS in numeric comparison returns false (never panics or matches)
        let f_rhs_na = parse_and_compile("$maf > NA", &t, &vis).unwrap();
        assert_eq!(f_rhs_na.filter_rows_parallel(&t, &[0, 1, 2]), Vec::<u32>::new());

        // Quoted numeric literal uses exact string comparison: "0.50" != "0.5"
        let f_quoted_num = parse_and_compile("$maf == \"0.5\"", &t, &vis).unwrap();
        assert_eq!(f_quoted_num.filter_rows_parallel(&t, &[0, 1, 2]), Vec::<u32>::new());

        // Numeric != on NA/non-numeric row evaluates !(==) -> true
        let f_ne_num = parse_and_compile("$maf != 0.5", &t, &vis).unwrap();
        assert_eq!(f_ne_num.filter_rows_parallel(&t, &[0, 1, 2]), vec![1, 2]);

        // Reversed literal < col and col-to-col comparisons
        let f_rev = parse_and_compile("100 < $read_depth", &t, &vis).unwrap();
        assert_eq!(f_rev.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 2]);
        let f_col_col = parse_and_compile("$read_depth > $chrom", &t, &vis).unwrap();
        assert_eq!(f_col_col.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 1]);
    }

    #[test]
    fn cancelled_list_read_never_publishes_a_partial_snapshot() {
        let path = std::env::temp_dir().join(format!("vitab-cancel-list-{}.tsv", std::process::id()));
        std::fs::write(&path, format!("gene\n{}", "TP53\n".repeat(100_000))).unwrap();
        let table = DataTable::from_owned(Some(vec!["gene".into()]), vec![vec!["TP53".into()]], b'\t', None);
        let attempts = std::cell::Cell::new(0);
        let cancel = || {
            attempts.set(attempts.get() + 1);
            attempts.get() >= 6
        };
        let mut snapshots = FileListSnapshots::new();
        let rule = format!("$gene in @\"{}\":$gene", path.display());
        let result = compile_filter_with_cancel(&rule, &table, &[0], &mut snapshots, &[0], false, Some(&cancel));
        assert!(matches!(result, Err(ExprError::PreviewCancelled)));
        assert!(snapshots.is_empty());
        assert!(compile_filter(&rule, &table, &[0], &mut snapshots, &[0], false).unwrap().eval_row(&table, 0));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn validate_syntax_checks_errors_and_accepts_valid_exprs() {
        let t = sample_table();
        let vis = [0, 1, 2, 3, 4];

        assert!(validate_syntax("$maf > 0.1 && !is_na($tag)", &t, &vis).is_ok());
        assert!(matches!(validate_syntax("   ", &t, &vis), Err(ExprError::Empty)));
        assert!(validate_syntax("$0 == 1", &t, &vis).is_ok());
        assert!(matches!(
            validate_syntax("$0 > 1", &t, &vis),
            Err(ExprError::InvalidOperand { op: ">", .. })
        ));
        assert!(matches!(
            validate_syntax("is_na($0)", &t, &vis),
            Err(ExprError::InvalidOperand { op: "is_na", .. })
        ));
        assert!(matches!(
            validate_syntax("$6 == 1", &t, &vis),
            Err(ExprError::ColIndexOutOfBounds { index: 6, visible_cols: 5 })
        ));
        assert!(matches!(
            validate_syntax("${gene-id} =~ \"[unclosed\"", &t, &vis),
            Err(ExprError::InvalidRegex { .. })
        ));
        assert!(matches!(
            validate_syntax("maf > 0.1", &t, &vis),
            Err(ExprError::InvalidOperand { .. })
        ));
        let single_eq_err = validate_syntax("$maf = 0.1", &t, &vis).unwrap_err();
        assert!(matches!(
            single_eq_err,
            ExprError::UnexpectedChar { ch: '=', .. }
        ));
        assert!(
            single_eq_err.to_string().contains("use '==' for equality"),
            "unexpected message: {single_eq_err}"
        );
        assert!(matches!(
            validate_syntax("$maf > 0.1 $chrom == 1", &t, &vis),
            Err(ExprError::TrailingTokens { .. })
        ));
        assert!(matches!(
            validate_syntax("$maf == \"unterminated", &t, &vis),
            Err(ExprError::UnterminatedString { .. })
        ));
    }

    #[test]
    fn rewrite_preserves_quoted_dollar_and_formats_special_unique_headers() {
        let t = sample_table();
        let rw = rewrite_positional_refs(
            "$3 contains \"$1\" && $1 == 1",
            &t,
            &[0, 1, 2, 3, 4],
            &[4, 2, 0],
        )
        .unwrap();
        assert_eq!(rw, "${gene-id} contains \"$1\" && $chrom == 1");
    }

    #[test]
    fn evaluates_in_and_not_in_inline_lists_and_rewrites_lhs() {
        let t = DataTable::from_reader(
            b"chrom\tmaf\tgene\ttag\temail\n\
              1\t0.50\tMTOR\tCNV\talice@example.com\n\
              2\t0.10\tc d\tNA\tbob@example.com\n\
              IN\t5e-08\tTP73\t\tcarol@example.com\n"
                .as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let vis = [0, 1, 2, 3, 4];

        // Case-insensitive in / not in, barewords, numbers, quoted strings
        let f_in = parse_and_compile("$gene in (MTOR, \"c d\", X)", &t, &vis).unwrap();
        assert_eq!(f_in.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 1]);

        let f_in_upper = parse_and_compile("$gene IN (MTOR, TP73)", &t, &vis).unwrap();
        assert_eq!(f_in_upper.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 2]);

        let f_not_in = parse_and_compile("$gene not in (MTOR, \"c d\")", &t, &vis).unwrap();
        assert_eq!(f_not_in.filter_rows_parallel(&t, &[0, 1, 2]), vec![2]);

        let f_not_in_upper = parse_and_compile("$gene NOT IN (MTOR, TP73)", &t, &vis).unwrap();
        assert_eq!(f_not_in_upper.filter_rows_parallel(&t, &[0, 1, 2]), vec![1]);

        // Numeric matching inside in (...) matches "0.50" == 0.5
        let f_num = parse_and_compile("$maf in (0.5, 5e-08)", &t, &vis).unwrap();
        assert_eq!(f_num.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 2]);

        // NA inside in (...) matches NA and ""
        let f_na = parse_and_compile("$tag in (NA, OTHER)", &t, &vis).unwrap();
        assert_eq!(f_na.filter_rows_parallel(&t, &[0, 1, 2]), vec![1, 2]);

        // Bareword `IN` as value inside list and ==, and `@` inside email bareword
        let f_bare_in = parse_and_compile("$chrom In (1, IN) && $email == alice@example.com", &t, &vis).unwrap();
        assert_eq!(f_bare_in.filter_rows_parallel(&t, &[0, 1, 2]), vec![0]);
        let f_eq_in = parse_and_compile("$chrom == IN", &t, &vis).unwrap();
        assert_eq!(f_eq_in.filter_rows_parallel(&t, &[0, 1, 2]), vec![2]);

        // Unary `not` / `NOT` before `in`
        let f_unary = parse_and_compile("NOT $gene in (MTOR)", &t, &vis).unwrap();
        assert_eq!(f_unary.filter_rows_parallel(&t, &[0, 1, 2]), vec![1, 2]);

        // Rejects literal LHS and empty list
        assert!(matches!(
            validate_syntax("\"MTOR\" in (MTOR, TP73)", &t, &vis),
            Err(ExprError::InvalidOperand { op: "in", .. })
        ));
        assert!(validate_syntax("$gene in ()", &t, &vis).is_err());

        // rewrite_positional_refs rewrites LHS $N while preserving in (...) / not in @file
        let rw = rewrite_positional_refs(
            "$3 in (MTOR, \"c d\") && $1 not in @panel.tsv:$2",
            &t,
            &vis,
            &[4, 2, 0],
        )
        .unwrap();
        assert_eq!(rw, "$gene in (MTOR, \"c d\") && $chrom not in @panel.tsv:$2");
    }

    #[test]
    fn evaluates_in_and_not_in_at_file_plain_tsv_cols_spaces_and_gzip() {
        use flate2::Compression;
        use flate2::write::GzEncoder;
        use std::io::Write;

        let dir = std::env::temp_dir().join("vitab_expr_at_file_tests");
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let list_txt = dir.join("tmp_list.txt");
        std::fs::write(
            &list_txt,
            "\u{feff}# header comment\n  # indented comment\n\n  MTOR  \r\nFAAP20\n",
        )
        .unwrap();

        let spaced_txt = dir.join("my gene list.txt");
        std::fs::write(&spaced_txt, "TP73\n").unwrap();

        let table_tsv = dir.join("tmp_table.tsv");
        std::fs::write(
            &table_tsv,
            "# metadata line\nid\tgene\tnote\n1\tMTOR\thit\n2\t\tblank_gene\n3\tFAAP20\thit2\n",
        )
        .unwrap();

        let table_gz = dir.join("tmp_table.tsv.gz");
        {
            let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
            enc.write_all(b"id\tgene\n1\tTP73\n").unwrap();
            std::fs::write(&table_gz, enc.finish().unwrap()).unwrap();
        }

        let panel_csv = dir.join("tmp_panel.csv");
        std::fs::write(&panel_csv, "id,gene\n1,\"MTOR\"\n2,\"TP73\"\n").unwrap();

        let empty_txt = dir.join("empty.txt");
        std::fs::write(&empty_txt, "# only comment\n\n   \n").unwrap();

        let t = sample_table();
        let vis = [0, 1, 2, 3, 4];

        // @tmp_list.txt:$1 (plain 1-col with comments & blanks; explicit :$1 required)
        let f1 = parse_and_compile(&format!("${{gene-id}} in @{}:$1", list_txt.display()), &t, &vis).unwrap();
        assert_eq!(f1.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 2]);

        // not in @tmp_list.txt:$1
        let f2 = parse_and_compile(&format!("${{gene-id}} not in @{}:$1", list_txt.display()), &t, &vis).unwrap();
        assert_eq!(f2.filter_rows_parallel(&t, &[0, 1, 2]), vec![1]);

        // @"path with spaces.txt":$1
        let f_sp = parse_and_compile(&format!("${{gene-id}} in @\"{}\":$1", spaced_txt.display()), &t, &vis).unwrap();
        assert_eq!(f_sp.filter_rows_parallel(&t, &[0, 1, 2]), vec![1]);

        // @tmp_table.tsv:$2 and @tmp_table.tsv:$gene
        let f_col2 = parse_and_compile(&format!("${{gene-id}} in @{}:$2", table_tsv.display()), &t, &vis).unwrap();
        assert_eq!(f_col2.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 2]);

        let f_col_name = parse_and_compile(&format!("${{gene-id}} in @{}:$gene", table_tsv.display()), &t, &vis).unwrap();
        assert_eq!(f_col_name.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 2]);

        // .gz file with :$gene column selector
        let f_gz = parse_and_compile(&format!("${{gene-id}} in @{}:$gene", table_gz.display()), &t, &vis).unwrap();
        assert_eq!(f_gz.filter_rows_parallel(&t, &[0, 1, 2]), vec![1]);

        // .csv file with quoted fields
        let f_csv = parse_and_compile(&format!("${{gene-id}} in @{}:$gene", panel_csv.display()), &t, &vis).unwrap();
        assert_eq!(f_csv.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 1]);

        // Empty file -> empty HashSet (no error)
        let f_empty = parse_and_compile(&format!("${{gene-id}} in @{}:$1", empty_txt.display()), &t, &vis).unwrap();
        assert_eq!(f_empty.filter_rows_parallel(&t, &[0, 1, 2]), Vec::<u32>::new());

        // Bare @file without :$col AND bare @file:1 / @file:gene / @file:"gene" without '$' are rejected!
        for bad in [
            format!("${{gene-id}} in @{}", list_txt.display()),
            format!("${{gene-id}} in @\"{}\"", spaced_txt.display()),
            format!("${{gene-id}} in @{}:1", list_txt.display()),
            format!("${{gene-id}} in @{}:gene", table_tsv.display()),
            format!("${{gene-id}} in @{}:\"gene\"", table_tsv.display()),
            format!("${{gene-id}} in @\"{}\":1", spaced_txt.display()),
            format!("${{gene-id}} in @\"{}\":\"gene\"", spaced_txt.display()),
            "${gene-id} in @book.xlsx#Sheet2:gene".to_string(),
            "${gene-id} in @book.xlsx#\"My Sheet\":\"Gene Symbol\"".to_string(),
        ] {
            assert!(
                matches!(validate_syntax(&bad, &t, &vis), Err(ExprError::InvalidFileRef { .. })),
                "expected InvalidFileRef for bare @file selector: {bad}"
            );
        }

        // validate_syntax allows uncompiled @file:$1 without disk I/O, catches :$0 index
        let missing = dir.join("does_not_exist.txt");
        assert!(validate_syntax(&format!("${{gene-id}} in @{}:$1", missing.display()), &t, &vis).is_ok());
        assert!(validate_syntax(&format!("${{gene-id}} in @{}:$0", table_tsv.display()), &t, &vis).is_err());

        // parse_and_compile reports missing file and unknown file column
        assert!(matches!(
            parse_and_compile(&format!("${{gene-id}} in @{}:$1", missing.display()), &t, &vis),
            Err(ExprError::FileRead { .. })
        ));
        assert!(matches!(
            parse_and_compile(&format!("${{gene-id}} in @{}:$missing_col", table_tsv.display()), &t, &vis),
            Err(ExprError::UnknownFileColumn { .. })
        ));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn evaluates_awk_tilde_slash_regex_and_nf_last_visible_col() {
        let raw = "c1\tc2\tc3\tc4\tc5\tc6\tc7\tc8\tc9\tc10\tgene\n\
                   1\t2\t3\t4\t5\t6\t7\t8\t9\tgermline\tMTOR\n\
                   1\t2\t3\t4\t5\t6\t7\t8\t9\tsomatic\tTP53\n\
                   1\t2\t3\t4\t5\t6\t7\t8\t9\tsomatic/sub\tDDX11L1\n";
        let t = DataTable::from_reader(
            raw.as_bytes(),
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        let all: Vec<usize> = (0..11).collect();

        let f_tilde = parse_and_compile("$gene ~ /^MT|TP/", &t, &all).unwrap();
        assert_eq!(f_tilde.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 1]);

        let f_not_tilde = parse_and_compile("$10 !~ /germline/", &t, &all).unwrap();
        assert_eq!(f_not_tilde.filter_rows_parallel(&t, &[0, 1, 2]), vec![1, 2]);

        let f_esc = parse_and_compile("$10 ~ /somatic\\/sub/", &t, &all).unwrap();
        assert_eq!(f_esc.filter_rows_parallel(&t, &[0, 1, 2]), vec![2]);

        let f_nf = parse_and_compile("$NF ~ /DDX11L1/", &t, &all).unwrap();
        assert_eq!(f_nf.filter_rows_parallel(&t, &[0, 1, 2]), vec![2]);

        // Reordered visible columns: $NF tracks the new last visible column (col 9 = c10)
        let vis_reordered = [10usize, 0, 9];
        let f_nf_reordered = parse_and_compile("$NF ~ /somatic/", &t, &vis_reordered).unwrap();
        assert_eq!(
            f_nf_reordered.filter_rows_parallel(&t, &[0, 1, 2]),
            vec![1, 2]
        );

        // rewrite_positional_refs preserves $NF while rewriting $10
        let rw = rewrite_positional_refs("$10 !~ /germline/ && $NF ~ /DDX11L1/", &t, &all, &[9, 10])
            .unwrap();
        assert_eq!(rw, "$c10 !~ /germline/ && $NF ~ /DDX11L1/");

        // Empty col_order cannot resolve $NF
        assert!(matches!(
            parse_and_compile("$NF ~ /x/", &t, &[]),
            Err(ExprError::ColIndexOutOfBounds {
                visible_cols: 0,
                ..
            })
        ));
    }

    #[test]
    fn evaluates_python_logical_operators_and_or_not_with_precedence() {
        let t = DataTable::from_reader(
            &b"gene\tmaf\timpact\n\
               TP53\t0.01\tHIGH\n\
               MTOR\t0.25\tLOW\n\
               EGFR\t0.02\tMODERATE\n\
               BRCA1\tNA\tHIGH\n"[..],
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let all = [0usize, 1, 2];

        // Python lowercase: and / or / not (precedence: not > and > or)
        let f1 = parse_and_compile(
            "$gene == \"MTOR\" or $maf < 0.05 and not $impact == \"MODERATE\"",
            &t,
            &all,
        )
        .unwrap();
        assert_eq!(f1.filter_rows_parallel(&t, &[0, 1, 2, 3]), vec![0, 1]);

        // Uppercase AND / OR / NOT and `not is_na()`
        let f2 = parse_and_compile(
            "NOT is_na($maf) AND ($impact == \"HIGH\" OR $impact == \"MODERATE\")",
            &t,
            &all,
        )
        .unwrap();
        assert_eq!(f2.filter_rows_parallel(&t, &[0, 1, 2, 3]), vec![0, 2]);

        // `not in (...)` still works cleanly alongside `not (...)`
        let f3 = parse_and_compile(
            "$gene not in (MTOR, EGFR) and not ($impact == \"LOW\")",
            &t,
            &all,
        )
        .unwrap();
        assert_eq!(f3.filter_rows_parallel(&t, &[0, 1, 2, 3]), vec![0, 3]);

        // Python list `[...]` syntax for `in` / `not in`
        let f4 = parse_and_compile("$gene in [\"TP53\", \"EGFR\"]", &t, &all).unwrap();
        assert_eq!(f4.filter_rows_parallel(&t, &[0, 1, 2, 3]), vec![0, 2]);
        let f5 = parse_and_compile("$gene not in [MTOR, BRCA1]", &t, &all).unwrap();
        assert_eq!(f5.filter_rows_parallel(&t, &[0, 1, 2, 3]), vec![0, 2]);

        // Python substring membership `"sub" in $col` and `"sub" not in $col`
        let f6 = parse_and_compile("\"53\" in $gene or \"MOD\" in $impact", &t, &all).unwrap();
        assert_eq!(f6.filter_rows_parallel(&t, &[0, 1, 2, 3]), vec![0, 2]);
        let f7 = parse_and_compile("\"HIGH\" not in $impact", &t, &all).unwrap();
        assert_eq!(f7.filter_rows_parallel(&t, &[0, 1, 2, 3]), vec![1, 2]);
    }

    #[test]
    fn nf_column_name_formats_as_braced_and_file_col_overflow_rejected_in_validate_syntax() {
        assert_eq!(format_named_col_ref("NF"), "${NF}");
        let t = DataTable::from_reader(
            b"NF\tother\n10\t20\n30\t40\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        // Rewriting $1 (header "NF") must produce ${NF}, not $NF (which means last col "other")
        let rewritten = rewrite_positional_refs("$1 == 10", &t, &[0, 1], &[1, 0]).unwrap();
        assert_eq!(rewritten, "${NF} == 10");
        let compiled = parse_and_compile(&rewritten, &t, &[1, 0]).unwrap();
        assert_eq!(compiled.filter_rows_parallel(&t, &[0, 1]), vec![0]);

        // Overflowing numeric @file column index must fail at validate_syntax time
        let err = validate_syntax(
            "$other in @genes.txt:$999999999999999999999999999999",
            &t,
            &[0, 1],
        )
        .unwrap_err();
        assert!(matches!(err, ExprError::InvalidOperand { .. }));
    }

    #[test]
    fn na_in_col_reports_in_op_and_mixed_case_not_is_consistent() {
        let t = DataTable::from_reader(
            b"gene\nTP53\nMTOR\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();

        let err_in = parse_and_compile("NA in $gene", &t, &[0]).unwrap_err();
        assert!(
            matches!(err_in, ExprError::InvalidOperand { op: "in", .. }),
            "expected InvalidOperand with op=\"in\", got {err_in:?}"
        );

        let err_not_in = parse_and_compile("NA not in $gene", &t, &[0]).unwrap_err();
        assert!(
            matches!(err_not_in, ExprError::InvalidOperand { op: "not in", .. }),
            "expected InvalidOperand with op=\"not in\", got {err_not_in:?}"
        );

        // Mixed-case `Not` behaves consistently with `not` and `NOT`
        let f_unary = parse_and_compile("Not $gene == \"TP53\"", &t, &[0]).unwrap();
        assert_eq!(f_unary.filter_rows_parallel(&t, &[0, 1]), vec![1]);
        let f_not_in = parse_and_compile("$gene Not in (TP53)", &t, &[0]).unwrap();
        assert_eq!(f_not_in.filter_rows_parallel(&t, &[0, 1]), vec![1]);

        // `Not in $gene` must fail just like `not in $gene` (not parse `Not` as a bareword LHS)
        assert!(parse_and_compile("not in $gene", &t, &[0]).is_err());
        assert!(parse_and_compile("Not in $gene", &t, &[0]).is_err());
    }

    #[test]
    fn evaluates_whole_row_dollar_zero_and_case_insensitive_slash_regex() {
        let raw = "chrom\tgene\tinfo\nchr7\tEGFR\tPASS\nchr17\tTP53\tmissense\nchr1\tbraf\tlow_qual\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let all_cols = [0usize, 1, 2];
        let all_rows = [0u32, 1, 2];

        // Substring membership: "EGFR" in $0 / "EGFR" not in $0
        let f_in = parse_and_compile("\"EGFR\" in $0", &t, &all_cols).unwrap();
        assert_eq!(f_in.filter_rows_parallel(&t, &all_rows), vec![0]);

        let f_not_in = parse_and_compile("\"EGFR\" not in $0", &t, &all_cols).unwrap();
        assert_eq!(f_not_in.filter_rows_parallel(&t, &all_rows), vec![1, 2]);

        // Case-insensitive /pat/i regex on $0 and on a named column
        let f_ci = parse_and_compile("$0 ~ /egfr/i", &t, &all_cols).unwrap();
        assert_eq!(f_ci.filter_rows_parallel(&t, &all_rows), vec![0]);

        let f_ci_col = parse_and_compile("$gene ~ /BRAF/i", &t, &all_cols).unwrap();
        assert_eq!(f_ci_col.filter_rows_parallel(&t, &all_rows), vec![2]);

        let f_ci_neg = parse_and_compile("$0 !~ /egfr|tp53/i", &t, &all_cols).unwrap();
        assert_eq!(f_ci_neg.filter_rows_parallel(&t, &all_rows), vec![2]);

        // Exact equality and inequality on $0
        let f_eq = parse_and_compile("$0 == \"TP53\"", &t, &all_cols).unwrap();
        assert_eq!(f_eq.filter_rows_parallel(&t, &all_rows), vec![1]);

        let f_ne = parse_and_compile("$0 != \"TP53\"", &t, &all_cols).unwrap();
        assert_eq!(f_ne.filter_rows_parallel(&t, &all_rows), vec![0, 2]);

        // $0 in (...) / $0 not in (...)
        let f_list = parse_and_compile("$0 in (\"EGFR\", \"missense\")", &t, &all_cols).unwrap();
        assert_eq!(f_list.filter_rows_parallel(&t, &all_rows), vec![0, 1]);

        let f_not_list =
            parse_and_compile("$0 not in (\"EGFR\", \"missense\")", &t, &all_cols).unwrap();
        assert_eq!(f_not_list.filter_rows_parallel(&t, &all_rows), vec![2]);

        // Visible-col scoping: hiding col 1 (gene) means $0 no longer sees "TP53"
        let visible_no_gene = [0usize, 2];
        let f_cut = parse_and_compile("$0 == \"TP53\"", &t, &visible_no_gene).unwrap();
        assert!(f_cut.filter_rows_parallel(&t, &all_rows).is_empty());

        // rewrite_positional_refs preserves $0
        let rw =
            rewrite_positional_refs("$0 ~ /egfr/i && $2 == \"EGFR\"", &t, &all_cols, &[2, 0, 1])
                .unwrap();
        assert_eq!(rw, "$0 ~ /egfr/i && $gene == \"EGFR\"");

        // Rejects ordering and is_na on $0
        assert!(matches!(
            parse_and_compile("$0 > 5", &t, &all_cols),
            Err(ExprError::InvalidOperand { op: ">", .. })
        ));
        assert!(matches!(
            parse_and_compile("$0 <= 5", &t, &all_cols),
            Err(ExprError::InvalidOperand { op: "<=", .. })
        ));
        assert!(matches!(
            parse_and_compile("is_na($0)", &t, &all_cols),
            Err(ExprError::InvalidOperand { op: "is_na", .. })
        ));
    }

    #[test]
    fn at_file_multiline_quoted_csv_tsv_comments_and_plain_txt_quotes() {
        let dir = std::env::temp_dir().join(format!(
            "vitab_r4_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();

        // 1. Multiline quoted CSV with embedded newline, comma, and `#` inside quoted field
        let csv_path = dir.join("panel.csv");
        std::fs::write(
            &csv_path,
            "\u{feff}# file header comment\ngene,note\nTP53,\"hello\nEGFR,stuff\"\nBRCA1,\"line1\n#not_a_comment\nline3\"\n",
        )
        .unwrap();

        // 2. Quoted TSV
        let tsv_path = dir.join("panel.tsv");
        std::fs::write(&tsv_path, "\"TP53\"\t100\n\"BRCA1\"\t200\n").unwrap();

        // 3. Plain .txt word list must preserve literal quotes
        let txt_path = dir.join("words.txt");
        std::fs::write(&txt_path, "# comment\n\"TP53\"\nEGFR\n").unwrap();

        let table = DataTable::from_owned(
            Some(vec!["gene".into()]),
            vec![
                vec!["TP53".into()],
                vec!["EGFR".into()],
                vec!["BRCA1".into()],
                vec!["\"TP53\"".into()],
            ],
            b'\t',
            None,
        );
        let rows = [0u32, 1, 2, 3];

        // CSV: matches ONLY TP53 (row 0) and BRCA1 (row 2), NOT EGFR (row 1)
        let f_csv =
            parse_and_compile(&format!("$gene in @{}:$gene", csv_path.display()), &table, &[0])
                .unwrap();
        assert_eq!(f_csv.filter_rows_parallel(&table, &rows), vec![0, 2]);

        // Quoted TSV: unquotes "TP53" -> TP53 and "BRCA1" -> BRCA1
        let f_tsv =
            parse_and_compile(&format!("$gene in @{}:$1", tsv_path.display()), &table, &[0]).unwrap();
        assert_eq!(f_tsv.filter_rows_parallel(&table, &rows), vec![0, 2]);

        // Plain .txt: preserves literal quotes so "\"TP53\"" matches row 3, NOT row 0
        let f_txt =
            parse_and_compile(&format!("$gene in @{}:$1", txt_path.display()), &table, &[0]).unwrap();
        assert_eq!(f_txt.filter_rows_parallel(&table, &rows), vec![1, 3]);

        // Compressed @file (.zst, .bz2, .xz) + DataTable::from_path round-trip
        let bz2_bytes: &[u8] = &[
            66, 90, 104, 57, 49, 65, 89, 38, 83, 89, 248, 143, 32, 22, 0, 0, 13, 95, 128, 0, 48, 0,
            1, 94, 32, 3, 128, 84, 0, 10, 129, 152, 0, 32, 0, 34, 32, 13, 52, 98, 12, 133, 26, 50,
            6, 141, 50, 52, 59, 108, 162, 34, 22, 12, 17, 32, 203, 40, 106, 180, 127, 59, 83, 140,
            252, 248, 187, 146, 41, 194, 132, 135, 196, 121, 0, 176,
        ];
        let zst_bytes: &[u8] = &[
            40, 181, 47, 253, 4, 88, 249, 0, 0, 103, 101, 110, 101, 9, 115, 99, 111, 114, 101, 10,
            84, 80, 53, 51, 9, 48, 46, 57, 57, 10, 69, 71, 70, 82, 9, 48, 46, 52, 50, 10, 15, 252,
            31, 100,
        ];
        let mut xz_bytes = Vec::new();
        lzma_rs::xz_compress(
            &mut std::io::Cursor::new(b"gene\tscore\nTP53\t0.99\nEGFR\t0.42\n"),
            &mut xz_bytes,
        )
        .unwrap();
        for (ext, bytes) in [("zst", zst_bytes), ("bz2", bz2_bytes), ("xz", xz_bytes.as_slice())] {
            let cp = dir.join(format!("panel.tsv.{ext}"));
            std::fs::write(&cp, bytes).unwrap();
            let loaded = DataTable::from_path(&cp, LoadOptions::default()).unwrap();
            assert_eq!(loaded.num_rows(), 2);
            assert_eq!(loaded.cell(0, 0), "TP53");
            let f_comp =
                parse_and_compile(&format!("$gene in @{}:$gene", cp.display()), &table, &[0])
                    .unwrap();
            assert_eq!(f_comp.filter_rows_parallel(&table, &rows), vec![0, 1]);
        }

        // Excel @file validation (syntax checks always run even without excel feature)
        assert!(validate_syntax("$gene in @book.xlsx", &table, &[0]).is_err());
        assert!(validate_syntax("$gene in @book.xlsx#Sheet2", &table, &[0]).is_err());
        assert!(validate_syntax("$gene in @book.xlsx#0:$gene", &table, &[0]).is_err());
        assert!(validate_syntax("$gene in @\"plain.tsv\"#Sheet2:$gene", &table, &[0]).is_err());
        assert!(validate_syntax("$gene in @book.xlsx#Sheet2:$gene", &table, &[0]).is_ok());
        assert!(validate_syntax("$gene in @book.xlsx#\"My Sheet\":$\"Gene Symbol\"", &table, &[0]).is_ok());
        assert!(validate_syntax("$gene in @book.xlsx#\"My Sheet\":${Gene Symbol}", &table, &[0]).is_ok());
        assert!(
            validate_syntax(
                "$gene in @\"my dir/my book.xlsx\"#\"My Sheet\":$\"Gene Symbol\"",
                &table,
                &[0]
            )
            .is_ok()
        );

        #[cfg(feature = "excel")]
        {
            let spaced_dir = dir.join("my dir");
            std::fs::create_dir_all(&spaced_dir).unwrap();
            let xlsx_path = spaced_dir.join("my book.xlsx");
            let mut wb = rust_xlsxwriter::Workbook::new();
            let s1 = wb.add_worksheet();
            s1.set_name("Sheet1").unwrap();
            s1.write_string(0, 0, "id").unwrap();
            s1.write_string(0, 1, "gene").unwrap();
            s1.write_string(1, 0, "1").unwrap();
            s1.write_string(1, 1, "TP53").unwrap();
            let s2 = wb.add_worksheet();
            s2.set_name("My Sheet").unwrap();
            s2.write_string(0, 0, "Gene Symbol").unwrap();
            s2.write_string(1, 0, "BRCA1").unwrap();
            wb.save(&xlsx_path).unwrap();

            // Default first sheet by col name and 1-based col index
            let fx1 = parse_and_compile(
                &format!("$gene in @\"{}\":$gene", xlsx_path.display()),
                &table,
                &[0],
            )
            .unwrap();
            assert_eq!(fx1.filter_rows_parallel(&table, &rows), vec![0]);
            let fx1_idx = parse_and_compile(
                &format!("$gene in @\"{}\":$2", xlsx_path.display()),
                &table,
                &[0],
            )
            .unwrap();
            assert_eq!(fx1_idx.filter_rows_parallel(&table, &rows), vec![0]);

            // Second sheet with spaces in path, sheet name, AND column name
            let fx2 = parse_and_compile(
                &format!(
                    "$gene in @\"{}\"#\"My Sheet\":$\"Gene Symbol\"",
                    xlsx_path.display()
                ),
                &table,
                &[0],
            )
            .unwrap();
            assert_eq!(fx2.filter_rows_parallel(&table, &rows), vec![2]);

            // Second sheet by 1-based index `#2:$1`
            let fx2_idx = parse_and_compile(
                &format!("$gene in @\"{}\"#2:$1", xlsx_path.display()),
                &table,
                &[0],
            )
            .unwrap();
            assert_eq!(fx2_idx.filter_rows_parallel(&table, &rows), vec![2]);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn has_kv_handles_quoted_semicolons_duplicates_empty_vcf_flags_and_rewrite() {
        let table = DataTable::from_owned(
            Some(vec!["attributes".into(), "other".into()]),
            vec![
                vec![r#"gene_id "TP53"; Tag=a; Tag=b; NOTE "";"#.into(), "1".into()],
                vec![
                    r#"description "x; gene_id TP53; y"; gene_id "EGFR";"#.into(),
                    "2".into(),
                ],
                vec!["Tag=a;Tag=b;NOTE=".into(), "3".into()],
            ],
            b'\t',
            None,
        );
        let rows = [0u32, 1, 2];

        // Quoted semicolon adversarial case
        let f_tp53 =
            parse_and_compile(r#"has_kv($attributes, "gene_id", "TP53")"#, &table, &[0, 1]).unwrap();
        assert_eq!(f_tp53.filter_rows_parallel(&table, &rows), vec![0]);

        let f_not_tp53 = parse_and_compile(
            r#"!has_kv($attributes, "gene_id", "TP53")"#,
            &table,
            &[0, 1],
        )
        .unwrap();
        assert_eq!(f_not_tp53.filter_rows_parallel(&table, &rows), vec![1, 2]);

        // Duplicate keys Tag=a;Tag=b -> TRUE for "a", TRUE for "b", FALSE for "a,b"
        let f_a = parse_and_compile(r#"has_kv($attributes, "Tag", "a")"#, &table, &[0, 1]).unwrap();
        assert_eq!(f_a.filter_rows_parallel(&table, &rows), vec![0, 2]);
        let f_b = parse_and_compile(r#"has_kv($attributes, "Tag", "b")"#, &table, &[0, 1]).unwrap();
        assert_eq!(f_b.filter_rows_parallel(&table, &rows), vec![0, 2]);
        let f_ab =
            parse_and_compile(r#"has_kv($attributes, "Tag", "a,b")"#, &table, &[0, 1]).unwrap();
        assert!(f_ab.filter_rows_parallel(&table, &rows).is_empty());

        // Empty value ""
        let f_empty =
            parse_and_compile(r#"has_kv($attributes, "NOTE", "")"#, &table, &[0, 1]).unwrap();
        assert_eq!(f_empty.filter_rows_parallel(&table, &rows), vec![0, 2]);

        // Positional ref rewriting inside has_kv($1, ...)
        let rw = rewrite_positional_refs(
            r#"has_kv($1, "gene_id", "TP53")"#,
            &table,
            &[0, 1],
            &[1, 0],
        )
        .unwrap();
        assert_eq!(rw, r#"has_kv($attributes, "gene_id", "TP53")"#);

        // VCF INFO standalone bare flag "SOMATIC" matches has_kv($INFO, "SOMATIC", "true")
        let vcf_raw = "##fileformat=VCFv4.2\n\
                       #CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n\
                       chr1\t100\t.\tA\tG\t50\tPASS\tSOMATIC\n\
                       chr1\t200\t.\tC\tT\t60\tPASS\tSOMATIC;DB\n\
                       chr1\t300\t.\tG\tA\t70\tPASS\t.\n";
        let vcf = DataTable::from_reader_with_format(
            vcf_raw.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::Vcf,
        )
        .unwrap();
        let all_vcf_cols: Vec<usize> = (0..vcf.num_cols()).collect();
        let f_vcf =
            parse_and_compile(r#"has_kv($INFO, "SOMATIC", "true")"#, &vcf, &all_vcf_cols).unwrap();
        assert_eq!(f_vcf.filter_rows_parallel(&vcf, &[0, 1, 2]), vec![0, 1]);
    }

    #[test]
    fn whole_row_dollar_zero_quoted_reordered_duplicate_ragged_and_extra_cols() {
        let csv = "a,b,c\n\"x,1\",42,\"hello,world\"\n\"y,2\"\n\"z,3\",99,NA\n";
        let mut t = DataTable::from_reader(
            csv.as_bytes(),
            false,
            LoadOptions {
                delimiter: b',',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        let extra = t.append_column("extra".into(), vec!["e0".into(), "e1".into(), "e2".into()]);
        // Reordered + duplicate + extra col
        let col_order = [extra, 2, 0, 2, 1];
        let rows = [0u32, 1, 2];

        assert_eq!(
            parse_and_compile("$0 == \"hello,world\"", &t, &col_order)
                .unwrap()
                .filter_rows_parallel(&t, &rows),
            vec![0]
        );
        assert_eq!(
            parse_and_compile("$0 == 42", &t, &col_order)
                .unwrap()
                .filter_rows_parallel(&t, &rows),
            vec![0]
        );
        assert_eq!(
            parse_and_compile("$0 == \"e1\"", &t, &col_order)
                .unwrap()
                .filter_rows_parallel(&t, &rows),
            vec![1]
        );
        // Ragged row 1 has empty cells (NA) and row 2 has "NA"
        assert_eq!(
            parse_and_compile("$0 == NA", &t, &col_order)
                .unwrap()
                .filter_rows_parallel(&t, &rows),
            vec![1, 2]
        );
        assert_eq!(
            parse_and_compile("$0 contains \"y,2\"", &t, &col_order)
                .unwrap()
                .filter_rows_parallel(&t, &rows),
            vec![1]
        );
        assert_eq!(
            parse_and_compile("$0 in (\"e2\", 42)", &t, &col_order)
                .unwrap()
                .filter_rows_parallel(&t, &rows),
            vec![0, 2]
        );
    }

    #[test]
    fn whole_row_any_cell_lazy_and_wide_paths_match_identically() {
        let mut raw = String::new();
        for c in 0..128 {
            if c > 0 {
                raw.push('\t');
            }
            raw.push_str(&format!("c{c}"));
        }
        raw.push('\n');
        for r in 0..5 {
            for c in 0..128 {
                if c > 0 {
                    raw.push('\t');
                }
                if r == 0 && c == 0 {
                    raw.push_str("NEEDLE_FIRST");
                } else if r == 2 && c == 120 {
                    raw.push_str("NEEDLE_LATE");
                } else {
                    raw.push_str("plain");
                }
            }
            raw.push('\n');
        }
        let opts = LoadOptions {
            delimiter: b'\t',
            has_header: true,
            quote: None,
        };
        let t = DataTable::from_reader(raw.as_bytes(), false, opts).unwrap();
        let rows: Vec<u32> = (0..5).collect();

        // 2 visible cols (lazy path)
        let two_cols = vec![0, 1];
        assert_eq!(
            parse_and_compile("$0 contains \"NEEDLE\"", &t, &two_cols)
                .unwrap()
                .filter_rows_parallel(&t, &rows),
            vec![0]
        );

        // All 128 visible cols: row 0 hits in probe col 0, row 2 hits in bulk col 120
        let all_cols: Vec<usize> = (0..128).collect();
        assert_eq!(
            parse_and_compile("$0 contains \"NEEDLE\"", &t, &all_cols)
                .unwrap()
                .filter_rows_parallel(&t, &rows),
            vec![0, 2]
        );
    }

    #[test]
    fn r1_depth_limit_quoted_numeric_file_cols_excel_hash_and_oob_errors() {
        let t = sample_table();
        let vis = [0, 1, 2, 3, 4];

        // 1. Expression nesting depth guard prevents stack overflow
        let deep = format!("{}$1 == 1{}", "(".repeat(400), ")".repeat(400));
        let err = parse_and_compile(&deep, &t, &vis).unwrap_err();
        assert!(
            err.to_string().to_lowercase().contains("depth"),
            "unexpected depth err: {err}"
        );

        // 1b. R2-A2: Flat 10_000-element `||` and `&&` chains compile, evaluate, and drop iteratively
        let long_or = vec!["$1 == \"1\""; 10_000].join(" || ");
        let c_or = parse_and_compile(&long_or, &t, &vis).unwrap();
        assert_eq!(c_or.filter_rows_parallel(&t, &[0, 1, 2]), vec![0]);
        let long_and = vec!["$1 == \"1\""; 10_000].join(" && ");
        let c_and = parse_and_compile(&long_and, &t, &vis).unwrap();
        assert_eq!(c_and.filter_rows_parallel(&t, &[0, 1, 2]), vec![0]);

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vitab_expr_r1_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        // 2. Quoted numeric column name `:$"2025"` resolves by header name (NOT 1-based index 2025)
        let years_tsv = dir.join("years.tsv");
        std::fs::write(&years_tsv, "label\t2025\nfoo\tMTOR\nbar\tTP73\n").unwrap();
        let expr_quoted_num = format!("$3 in @{}:$\"2025\"", years_tsv.display());
        let compiled = parse_and_compile(&expr_quoted_num, &t, &vis).unwrap();
        assert_eq!(compiled.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 1]);

        // 3. Out-of-bounds numeric column index on non-empty delimited file errors cleanly
        let expr_oob = format!("$3 in @{}:$99", years_tsv.display());
        assert!(matches!(
            parse_and_compile(&expr_oob, &t, &vis),
            Err(ExprError::UnknownFileColumn { .. })
        ));

        // 4. Excel: bare sheet containing `#` (`Sheet#2`), quoted numeric sheet `#"2025"`, and OOB index
        #[cfg(feature = "excel")]
        {
            let wb_path = dir.join("book.xlsx");
            let mut wb = rust_xlsxwriter::Workbook::new();
            let ws1 = wb.add_worksheet();
            ws1.set_name("Sheet#2").unwrap();
            ws1.write_string(0, 0, "gene").unwrap();
            ws1.write_string(1, 0, "MTOR").unwrap();
            let ws2 = wb.add_worksheet();
            ws2.set_name("2025").unwrap();
            ws2.write_string(0, 0, "2025").unwrap();
            ws2.write_string(1, 0, "FAAP20").unwrap();
            wb.save(&wb_path).unwrap();

            let expr_hash_sheet = format!("$3 in @{}#Sheet#2:$gene", wb_path.display());
            let c1 = parse_and_compile(&expr_hash_sheet, &t, &vis).unwrap();
            assert_eq!(c1.filter_rows_parallel(&t, &[0, 1, 2]), vec![0]);

            let expr_quoted_sheet_col = format!("$3 in @{}#\"2025\":$\"2025\"", wb_path.display());
            let c2 = parse_and_compile(&expr_quoted_sheet_col, &t, &vis).unwrap();
            assert_eq!(c2.filter_rows_parallel(&t, &[0, 1, 2]), vec![2]);

            let expr_xlsx_oob = format!("$3 in @{}:$99", wb_path.display());
            assert!(matches!(
                parse_and_compile(&expr_xlsx_oob, &t, &vis),
                Err(ExprError::UnknownFileColumn { .. })
            ));
        }

        // 5. Required `$` prefix after `:` (`@file:$1`, `@file:$col`), `contains @file:$col`,
        //    `not contains @file:$col`, and `peek_external_file_columns`.
        let list_txt = dir.join("genelist.txt");
        std::fs::write(&list_txt, "MTOR\nFAAP\n").unwrap();
        let expr_dollar_col = format!("$3 in @{}:$1", list_txt.display());
        assert_eq!(
            parse_and_compile(&expr_dollar_col, &t, &vis)
                .unwrap()
                .filter_rows_parallel(&t, &[0, 1, 2]),
            vec![0]
        );
        let expr_contains_file = format!("$3 contains @{}:$1", list_txt.display());
        assert_eq!(
            parse_and_compile(&expr_contains_file, &t, &vis)
                .unwrap()
                .filter_rows_parallel(&t, &[0, 1, 2]),
            vec![0, 2]
        );
        let expr_not_contains_file = format!("$3 not contains @{}:$1", list_txt.display());
        assert_eq!(
            parse_and_compile(&expr_not_contains_file, &t, &vis)
                .unwrap()
                .filter_rows_parallel(&t, &[0, 1, 2]),
            vec![1]
        );
        let expr_whole_contains_file = format!("$0 contains @{}:$1", list_txt.display());
        assert_eq!(
            parse_and_compile(&expr_whole_contains_file, &t, &vis)
                .unwrap()
                .filter_rows_parallel(&t, &[0, 1, 2]),
            vec![0, 2]
        );
        let peeked = peek_external_file_columns(&list_txt.to_string_lossy(), None, false);
        assert_eq!(peeked.len(), 1);
        assert_eq!(peeked[0].index, 1);
        assert_eq!(peeked[0].header, None);
        assert_eq!(peeked[0].samples, vec!["MTOR", "FAAP"]);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn external_file_dollar_nf_and_braced_selectors_and_contains_partial_semantics() {
        let dir = std::env::temp_dir().join(format!(
            "vitab_ext_nf_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let ext_tsv = dir.join("panel.tsv");
        std::fs::write(
            &ext_tsv,
            "id\tGene Name\tNF\ttarget_last\n1\tEGFR\tWRONG_NF\tALK\n2\tROS1\tALSO_WRONG\tRET\n",
        )
        .unwrap();

        let ext_txt = dir.join("genes.txt");
        std::fs::write(&ext_txt, "EGFR\nRET\n").unwrap();

        let t = DataTable::from_reader(
            b"gene\tattributes\nEGFR\tID=1;gene=EGFR\nEGFR2\tID=2;gene=EGFR2\nALK\tID=3;gene=ALK\nRET\tID=4;gene=RET\nROS1\tID=5;gene=ROS1\n"
                .as_slice(),
            false,
            crate::table::LoadOptions::default(),
        )
        .unwrap();
        let vis = vec![0, 1];

        // 1. `@file:$NF` selects the LAST column (`target_last`: ALK, RET), NOT the literal header `NF`!
        let f_nf = parse_and_compile(&format!("$gene in @{}:$NF", ext_tsv.display()), &t, &vis)
            .unwrap();
        assert_eq!(f_nf.filter_rows_parallel(&t, &[0, 1, 2, 3, 4]), vec![2, 3]);

        // 2. `@file:${NF}` selects the literal header named `NF`, NOT the last column!
        let f_lit_nf = parse_and_compile(
            &format!("$gene in @{}:${{NF}}", ext_tsv.display()),
            &t,
            &vis,
        )
        .unwrap();
        assert_eq!(f_lit_nf.filter_rows_parallel(&t, &[0, 1, 2, 3, 4]), Vec::<u32>::new());

        // 3. `@file:${Gene Name}` selects a spaced header cleanly!
        let f_braced = parse_and_compile(
            &format!("$gene in @{}:${{Gene Name}}", ext_tsv.display()),
            &t,
            &vis,
        )
        .unwrap();
        assert_eq!(f_braced.filter_rows_parallel(&t, &[0, 1, 2, 3, 4]), vec![0, 4]);

        // 4. `@file:$NF` works on plain-text single-column lists too!
        let f_txt_nf = parse_and_compile(
            &format!("$NF contains @{}:$NF", ext_txt.display()),
            &t,
            &vis,
        )
        .unwrap();
        // `contains` is partial substring match -> matches EGFR (0), EGFR2 (1), and RET (3)
        assert_eq!(f_txt_nf.filter_rows_parallel(&t, &[0, 1, 2, 3, 4]), vec![0, 1, 3]);

        // 5. `in` / `==` are exact match -> matches EGFR (0) and RET (3), NOT EGFR2 (1);
        //    `!=` is exact non-match -> matches EGFR2 (1), ALK (2), ROS1 (4)
        let f_exact = parse_and_compile(
            &format!("$gene in @{}:$1", ext_txt.display()),
            &t,
            &vis,
        )
        .unwrap();
        assert_eq!(f_exact.filter_rows_parallel(&t, &[0, 1, 2, 3, 4]), vec![0, 3]);

        let f_eq_file = parse_and_compile(
            &format!("$gene == @{}:$1", ext_txt.display()),
            &t,
            &vis,
        )
        .unwrap();
        assert_eq!(f_eq_file.filter_rows_parallel(&t, &[0, 1, 2, 3, 4]), vec![0, 3]);

        let f_ne_file = parse_and_compile(
            &format!("$gene != @{}:$1", ext_txt.display()),
            &t,
            &vis,
        )
        .unwrap();
        assert_eq!(f_ne_file.filter_rows_parallel(&t, &[0, 1, 2, 3, 4]), vec![1, 2, 4]);

        let f_row_eq_file = parse_and_compile(
            &format!("$0 == @{}:$1", ext_txt.display()),
            &t,
            &vis,
        )
        .unwrap();
        assert_eq!(f_row_eq_file.filter_rows_parallel(&t, &[0, 1, 2, 3, 4]), vec![0, 3]);

        let err_gt_file = parse_and_compile(
            &format!("$gene > @{}:$1", ext_txt.display()),
            &t,
            &vis,
        )
        .unwrap_err()
        .to_string();
        assert!(
            err_gt_file.contains("in, not in, ==, !=, contains, not contains"),
            "expected helpful @file operator hint, got: {err_gt_file}"
        );

        // 6. `format_external_col_selector` emits unified `$` syntax (`$1`, `$gene`, `${Gene Name}`, `${NF}`)
        assert_eq!(
            format_external_col_selector(&ExternalColPreview {
                index: 1,
                header: None,
                samples: vec![]
            }),
            "$1"
        );
        assert_eq!(
            format_external_col_selector(&ExternalColPreview {
                index: 2,
                header: Some("Gene Name".to_string()),
                samples: vec![]
            }),
            "${Gene Name}"
        );
        assert_eq!(
            format_external_col_selector(&ExternalColPreview {
                index: 3,
                header: Some("NF".to_string()),
                samples: vec![]
            }),
            "${NF}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r1_not_contains_general_and_strict_at_file_edge_cases() {
        let dir = std::env::temp_dir().join(format!(
            "vitab_r1_expr_test_{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let ext_special = dir.join("special.tsv");
        std::fs::write(&ext_special, "a}b\ta\"b\nEGFR\tTP53\n").unwrap();

        let t = DataTable::from_reader(
            b"gene\tdesc\nEGFR\tkinase_egfr\nTP53\ttumor_sup\nEGFR2\tkinase_egfr2\n".as_slice(),
            false,
            crate::table::LoadOptions::default(),
        )
        .unwrap();
        let vis = vec![0, 1];

        // 1. General `$col not contains <expr>` (string literal, column ref, AND `$0` whole-row!)
        let f_nc_lit = parse_and_compile("$desc not contains \"egfr\"", &t, &vis).unwrap();
        assert_eq!(f_nc_lit.filter_rows_parallel(&t, &[0, 1, 2]), vec![1]);

        let f_nc_col = parse_and_compile("$desc not contains $gene", &t, &vis).unwrap();
        assert_eq!(f_nc_col.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 1, 2]);
        let t_match = DataTable::from_reader(
            b"gene\tdesc\nEGFR\tpath_EGFR_mut\nTP53\ttumor_sup\n".as_slice(),
            false,
            crate::table::LoadOptions::default(),
        )
        .unwrap();
        let f_nc_col2 = parse_and_compile("$desc not contains $gene", &t_match, &vis).unwrap();
        assert_eq!(f_nc_col2.filter_rows_parallel(&t_match, &[0, 1]), vec![1]);

        let f_nc_row = parse_and_compile("$0 not contains \"EGFR\"", &t, &vis).unwrap();
        assert_eq!(f_nc_row.filter_rows_parallel(&t, &[0, 1, 2]), vec![1]);

        // 2. Escaped `${a\}b}` and `$"a\"b"` in `@file:$col`
        let f_esc_brace = parse_and_compile(
            &format!("$gene in @{}:${{a\\}}b}}", ext_special.display()),
            &t,
            &vis,
        )
        .unwrap();
        assert_eq!(f_esc_brace.filter_rows_parallel(&t, &[0, 1, 2]), vec![0]);

        let f_esc_quote = parse_and_compile(
            &format!("$gene in @{}:$\"a\\\"b\"", ext_special.display()),
            &t,
            &vis,
        )
        .unwrap();
        assert_eq!(f_esc_quote.filter_rows_parallel(&t, &[0, 1, 2]), vec![1]);

        // 3. Malformed empty `@file:` / `@file:$` / `@file:${}` / `@file:$""` / `@file#1:1` must fail with `$` guidance
        for bad in [
            format!("$gene in @{}:", ext_special.display()),
            format!("$gene in @{}:$", ext_special.display()),
            format!("$gene in @{}:${{}}", ext_special.display()),
            format!("$gene in @{}:$\"\"", ext_special.display()),
            format!("$gene in @{}#1:1", ext_special.display()),
        ] {
            assert!(
                parse_and_compile(&bad, &t, &vis).is_err(),
                "expected error for malformed external ref: {bad}"
            );
        }

        // 4. Windows-style drive letter colon (`@C:\dir\a.tsv:$1`) validates cleanly without splitting at `C:`!
        assert!(validate_syntax(r"$gene in @C:\dir\a.tsv:$1", &t, &vis).is_ok());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn numeric_cmp_validation_hints_nan_vcf_and_leading_zero_sheet() {
        let raw = "gene\tstart\tend\tmaf\n\
                   EGFR\t10\t20\t0.15\n\
                   ALK\t30\t25\tNAN\n\
                   #TAG\t5\t8\t0.02\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let vis: Vec<usize> = (0..t.num_cols()).collect();

        // 1. Numeric comparisons reject Quoted & Bareword with targeted hints (and preserve orig_op!).
        let err_q = parse_and_compile("$maf > \"0.05\"", &t, &vis).unwrap_err().to_string();
        assert!(err_q.contains("remove quotes"), "got: {err_q}");

        let err_rev = parse_and_compile("\"0.05\" < $maf", &t, &vis).unwrap_err().to_string();
        assert!(err_rev.contains("for <:") && err_rev.contains("remove quotes"), "got: {err_rev}");

        let err_inf = parse_and_compile("$maf > \"inf\"", &t, &vis).unwrap_err().to_string();
        assert!(!err_inf.contains("remove quotes") && err_inf.contains("numeric-only"), "got: {err_inf}");

        let err_col = parse_and_compile("$start > end", &t, &vis).unwrap_err().to_string();
        assert!(err_col.contains("did you mean '$end'?"), "got: {err_col}");

        let err_typo = parse_and_compile("$maf > 0.05a", &t, &vis).unwrap_err().to_string();
        assert!(err_typo.contains("finite number"), "got: {err_typo}");

        // 2. `is_na` recognizes uppercase "NAN" consistently with numeric parsing.
        let f_na = parse_and_compile("is_na($maf)", &t, &vis).unwrap();
        assert_eq!(f_na.filter_rows_parallel(&t, &[0, 1, 2]), vec![1]);

        // 3. Helpful parser hints: single `&`/`|`, unknown functions, unsupported regex flags, unknown col.
        assert!(parse_and_compile("$start > 1 & $end > 1", &t, &vis).unwrap_err().to_string().contains("&&"));
        assert!(parse_and_compile("$start > 1 | $end > 1", &t, &vis).unwrap_err().to_string().contains("||"));
        assert!(parse_and_compile("isna($maf)", &t, &vis).unwrap_err().to_string().contains("is_na($col)"));
        assert!(parse_and_compile("haskv($gene, \"a\", \"b\")", &t, &vis).unwrap_err().to_string().contains("has_kv"));
        assert!(parse_and_compile("$gene =~ /egfr/g", &t, &vis).unwrap_err().to_string().contains("only '/i'"));
        assert!(parse_and_compile("$mfa > 0.1", &t, &vis).unwrap_err().to_string().contains("did you mean 'maf'?"));

        // 4. Leading-zero `@book.xlsx#001:$1` validates as sheet name (while `#0` still errors).
        assert!(validate_syntax("$gene in @book.xlsx#001:$1", &t, &vis).is_ok());
        assert!(validate_syntax("$gene in @book.xlsx#0:$1", &t, &vis).is_err());

        // 5. External VCF (`#CHROM` header) & post-header `#` data rows in `.tsv` + autocomplete peek.
        let dir = std::env::temp_dir().join(format!(
            "vitab_expr_vcf_hash_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let vcf_path = dir.join("calls.vcf");
        std::fs::write(
            &vcf_path,
            "##fileformat=VCFv4.2\n#CHROM\tPOS\tID\nEGFR\t100\trs1\n",
        )
        .unwrap();
        let f_vcf_name =
            parse_and_compile(&format!("$gene in @{}:$CHROM", vcf_path.display()), &t, &vis)
                .unwrap();
        assert_eq!(f_vcf_name.filter_rows_parallel(&t, &[0, 1, 2]), vec![0]);
        let f_vcf_idx =
            parse_and_compile(&format!("$gene in @{}:$1", vcf_path.display()), &t, &vis).unwrap();
        assert_eq!(f_vcf_idx.filter_rows_parallel(&t, &[0, 1, 2]), vec![0]);
        let peeked = peek_external_file_columns(&vcf_path.to_string_lossy(), None, false);
        assert_eq!(peeked[0].header.as_deref(), Some("CHROM"));

        let tsv_path = dir.join("tags.tsv");
        std::fs::write(&tsv_path, "# comment before header\ngene\nEGFR\n#TAG\n").unwrap();
        let f_hash_row =
            parse_and_compile(&format!("$gene in @{}:$gene", tsv_path.display()), &t, &vis)
                .unwrap();
        assert_eq!(f_hash_row.filter_rows_parallel(&t, &[0, 1, 2]), vec![0, 2]);
        let err_fcol =
            parse_and_compile(&format!("$gene in @{}:$gnee", tsv_path.display()), &t, &vis)
                .unwrap_err()
                .to_string();
        assert!(err_fcol.contains("did you mean 'gene'?"), "got: {err_fcol}");

        // 6. External BED file (`@targets.bed:$name` & `peek_external_file_columns` + overwrite guard)
        let bed_path = dir.join("targets.bed");
        std::fs::write(
            &bed_path,
            "track name=\"targets\"\n# bed comment\nchr7\t100\t200\tEGFR\t500\t+\n",
        )
        .unwrap();
        let f_bed_name =
            parse_and_compile(&format!("$gene in @{}:$name", bed_path.display()), &t, &vis)
                .unwrap();
        assert_eq!(f_bed_name.filter_rows_parallel(&t, &[0, 1, 2]), vec![0]);
        let bed_peek = peek_external_file_columns(&bed_path.to_string_lossy(), None, false);
        assert_eq!(bed_peek.len(), 6);
        assert_eq!(bed_peek[0].header.as_deref(), Some("chrom"));
        assert_eq!(bed_peek[3].header.as_deref(), Some("name"));
        assert_eq!(bed_peek[3].samples, vec!["EGFR"]);
        assert!(
            crate::writer::check_native_bio_overwrite(Some(&bed_path), BioFormat::Bed, &bed_path)
                .is_err()
        );

        // 7. R1-B: Variable-column headerless BED (row 1 BED3, row 2 BED6) + space-delimited BED
        let var_bed = dir.join("varcols.bed");
        std::fs::write(
            &var_bed,
            "chr1\t10\t20\nchr7\t100\t200\tEGFR\t500\t+\n",
        )
        .unwrap();
        let f_var_bed =
            parse_and_compile(&format!("$gene in @{}:$name", var_bed.display()), &t, &vis)
                .unwrap();
        assert_eq!(f_var_bed.filter_rows_parallel(&t, &[0, 1, 2]), vec![0]);

        let bed3_only = dir.join("bed3only.bed");
        std::fs::write(&bed3_only, "chr1\t10\t20\nchr2\t30\t40\n").unwrap();
        assert!(
            parse_and_compile(&format!("$gene in @{}:$name", bed3_only.display()), &t, &vis)
                .is_err()
        );

        let spaced_bed = dir.join("spaced.bed");
        std::fs::write(&spaced_bed, "  # comment\nchr7 100 200 EGFR 500 +\n").unwrap();
        let f_sp_bed =
            parse_and_compile(&format!("$gene in @{}:$name", spaced_bed.display()), &t, &vis)
                .unwrap();
        assert_eq!(f_sp_bed.filter_rows_parallel(&t, &[0, 1, 2]), vec![0]);
        let sp_peek = peek_external_file_columns(&spaced_bed.to_string_lossy(), None, false);
        assert_eq!(sp_peek.len(), 6);
        assert_eq!(sp_peek[3].header.as_deref(), Some("name"));
        assert_eq!(sp_peek[3].samples, vec!["EGFR"]);

        // 8. R2-B #2: Tab-delimited BED with `#chrom ...` prose comment must NOT be hijacked as space-delimited!
        let prose_cmt_bed = dir.join("prose_cmt.bed");
        std::fs::write(
            &prose_cmt_bed,
            "#chrom coordinates in hg38 (0-based)\nchr7\t100\t200\tEGFR\t500\t+\n",
        )
        .unwrap();
        let f_prose_bed =
            parse_and_compile(&format!("$gene in @{}:$name", prose_cmt_bed.display()), &t, &vis)
                .unwrap();
        assert_eq!(f_prose_bed.filter_rows_parallel(&t, &[0, 1, 2]), vec![0]);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
