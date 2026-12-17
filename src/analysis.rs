//! Analysis shared by the ordered pipeline and interactive table commands.
pub(crate) mod calculation;
use crate::{
    ops::{TableView, split_brace_aware_commas},
    summary::{AggAcc, AggFn, GroupAggSpec},
    table::DataTable,
};
use calculation::ValueExpr;
use std::collections::{HashMap, HashSet};

const MAX_CROSSTAB_CELLS: usize = 1_000_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Operation {
    AddColumn,
    Dedup,
    Group,
    Crosstab,
}

impl Operation {
    pub fn name(self) -> &'static str {
        match self {
            Self::AddColumn => "addcol",
            Self::Dedup => "dedup",
            Self::Group => "group",
            Self::Crosstab => "crosstab",
        }
    }

    pub(crate) fn from_name(name: &str) -> Option<Self> {
        match name {
            "addcol" => Some(Self::AddColumn),
            "dedup" => Some(Self::Dedup),
            "group" => Some(Self::Group),
            "crosstab" => Some(Self::Crosstab),
            _ => None,
        }
    }

    pub fn produces_summary(self) -> bool {
        matches!(self, Self::Group | Self::Crosstab)
    }
}

// Use the table's integer-range policy for plain digits, even beyond i128.
// Ordering also recognises rounded integral decimal and scientific notation.
fn loses_integer_precision(raw: &str, value: f64) -> bool {
    crate::table::exceeds_f64_exact_int(raw.trim())
        || matches!(
            crate::ordered_number::OrderedNumber::from_parsed(raw, value),
            crate::ordered_number::OrderedNumber::Integer(_)
        )
}

pub(crate) fn parse_group_aggs(
    tokens: &[&str],
    table: &DataTable,
    view: &TableView,
) -> Result<Vec<GroupAggSpec>, String> {
    let aggs = parse_group_aggs_raw(tokens, table, view)?;
    check_agg_integer_precision(&aggs, table, view)?;
    Ok(aggs)
}

fn parse_group_aggs_raw(
    tokens: &[&str],
    table: &DataTable,
    view: &TableView,
) -> Result<Vec<GroupAggSpec>, String> {
    let mut aggs = Vec::new();
    for &tok in tokens {
        for raw_part in crate::ops::split_brace_aware_commas(tok) {
            let part = raw_part.trim();
            if part.is_empty() {
                continue;
            }
            let (col_str, fn_str) = part.rsplit_once(':').ok_or_else(|| {
                format!("Invalid aggregation '{part}': expected <col>:<mean|median|min|max|sum>")
            })?;
            let phys_col = resolve_column(col_str.trim(), table, view)?;
            let func = AggFn::parse(fn_str).ok_or_else(|| {
                let hint = crate::did_you_mean(fn_str, ["mean", "median", "min", "max", "sum"])
                    .map(|s| format!(" — did you mean '{s}'?"))
                    .unwrap_or_default();
                format!(
                    "Unknown aggregation function '{fn_str}'{hint} (use mean, median, min, max, sum)"
                )
            })?;
            let label = table
                .col_name(phys_col)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| col_str.trim().to_string());
            aggs.push(GroupAggSpec {
                phys_col,
                label,
                func,
            });
        }
    }
    Ok(aggs)
}

pub(crate) fn check_agg_integer_precision(
    aggs: &[GroupAggSpec],
    table: &DataTable,
    view: &TableView,
) -> Result<(), String> {
    // Both the single-key modal and the pipeline use f64 accumulators.
    // Revisit only suspect inputs in the active rows, once per metric column.
    let mut checked = HashSet::new();
    for agg in aggs {
        if !checked.insert(agg.phys_col) {
            continue;
        }
        let values = table.numeric_col(agg.phys_col);
        for (index, &row) in view.row_indices.iter().enumerate() {
            let value = values[row as usize];
            if value.abs() < (1u64 << 53) as f64 {
                continue;
            }
            let raw = table.cell(row as usize, agg.phys_col);
            if loses_integer_precision(&raw, value) {
                return Err(format!(
                    "Row {}, column '{}': integer too large for floating-point aggregation",
                    index + 1,
                    agg.label
                ));
            }
        }
    }
    Ok(())
}

pub(crate) fn resolve_column(
    tok: &str,
    table: &DataTable,
    view: &TableView,
) -> Result<usize, String> {
    let t = tok.trim();
    if t.is_empty() {
        return Err("Column reference cannot be empty".to_string());
    }
    if let Some(inner) = t.strip_prefix("${").and_then(|s| s.strip_suffix('}')) {
        let mut unescaped = String::with_capacity(inner.len());
        let mut chars = inner.chars();
        while let Some(ch) = chars.next() {
            if ch == '\\'
                && let Some(next) = chars.next()
            {
                unescaped.push(next);
                continue;
            }
            unescaped.push(ch);
        }
        return table
            .resolve_col_by_name(&unescaped, &view.col_order)
            .ok_or_else(|| unknown_col_msg(&unescaped, table));
    }
    if let Some(rest) = t.strip_prefix('$') {
        if rest == "NF" {
            return view
                .col_order
                .last()
                .copied()
                .ok_or_else(|| "No visible columns".to_string());
        }
        if !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()) {
            let idx = rest
                .parse::<usize>()
                .map_err(|_| format!("Invalid column index: {t}"))?;
            if idx == 0 || idx > view.col_order.len() {
                return Err(format!(
                    "Column index ${idx} out of bounds (visible columns: {})",
                    view.col_order.len()
                ));
            }
            return Ok(view.col_order[idx - 1]);
        }
        return table
            .resolve_col_by_name(rest, &view.col_order)
            .ok_or_else(|| unknown_col_msg(rest, table));
    }

    if let Some(phys) = table.resolve_col_by_name(t, &view.col_order) {
        return Ok(phys);
    }
    if t.bytes().all(|b| b.is_ascii_digit()) {
        let idx = t
            .parse::<usize>()
            .map_err(|_| format!("Invalid column index: {t}"))?;
        if idx >= 1 && idx <= view.col_order.len() {
            return Ok(view.col_order[idx - 1]);
        }
        return Err(format!(
            "Column index {idx} out of bounds (visible columns: {}; indices are 1-based)",
            view.col_order.len()
        ));
    }
    Err(unknown_col_msg(t, table))
}

pub(crate) fn split_arguments(args: &str) -> Vec<&str> {
    let mut tokens = Vec::new();
    let len = args.len();
    let mut i = 0;
    while i < len {
        while i < len && args[i..].chars().next().is_some_and(char::is_whitespace) {
            i += args[i..].chars().next().map_or(1, char::len_utf8);
        }
        if i >= len {
            break;
        }
        let start = i;
        let mut in_braces = false;
        while i < len {
            let Some(ch) = args[i..].chars().next() else {
                break;
            };
            if !in_braces && ch == '$' && args[i..].starts_with("${") {
                in_braces = true;
                i += 2;
                continue;
            }
            if in_braces {
                i += ch.len_utf8();
                if ch == '\\'
                    && let Some(next_ch) = args[i..].chars().next()
                {
                    i += next_ch.len_utf8();
                } else if ch == '}' {
                    in_braces = false;
                }
            } else if ch.is_whitespace() {
                break;
            } else {
                i += ch.len_utf8();
            }
        }
        tokens.push(&args[start..i]);
    }
    tokens
}

pub(crate) fn unknown_col_msg(name: &str, table: &DataTable) -> String {
    let candidates = (0..table.num_cols()).filter_map(|c| table.col_name(c));
    if let Some(sugg) = crate::did_you_mean(name, candidates) {
        format!("Unknown column '{name}' — did you mean '{sugg}'?")
    } else if table.headers().is_none() && table.extra_col_count() == 0 {
        format!(
            "Unknown column '{name}' (table has no headers — use $1..${})",
            table.num_cols()
        )
    } else {
        format!("Unknown column '{name}'")
    }
}

fn key_columns(table: &DataTable, view: &TableView, spec: &str) -> Result<Vec<usize>, String> {
    let mut cols = Vec::new();
    for name in split_brace_aware_commas(spec) {
        let col = resolve_column(name, table, view)?;
        if cols.contains(&col) {
            return Err(format!("Repeated key: {name}"));
        }
        cols.push(col);
    }
    if cols.is_empty() {
        return Err("Specify one or more key columns".into());
    }
    Ok(cols)
}

pub(crate) fn validate_new_column<'a>(raw_name: &'a str, table: &DataTable) -> Result<&'a str, String> {
    let name = raw_name.trim();
    if name.is_empty() || name.chars().any(crate::is_unsafe_terminal_char) {
        return Err("Expected a new column name, e.g. grade = upper($group)".into());
    }
    if (0..table.num_cols()).any(|c| {
        table
            .col_name(c)
            .map_or_else(|| name == format!("col_{}", c + 1), |n| n == name)
    }) {
        return Err(format!(
            "Column '{name}' already exists. Choose a new name."
        ));
    }
    Ok(name)
}

/// Both calculated and unpacked columns extend the parent projection in gm.
/// Do not silently change the fields used by a live filter or sort on return.
pub(crate) fn check_marked_parent_append(view: &TableView) -> Result<(), String> {
    let Some(parent) = &view.marked_parent else { return Ok(()) };
    let parent = &parent.view;
    if parent.filter_rules.iter().any(|rule| {
        rule.enabled && (crate::expr::expr_uses_last_col(&rule.expr)
            || crate::expr::expr_uses_whole_row(&rule.expr))
    }) || parent.sort_spec.as_ref().is_some_and(|keys| {
        keys.iter().any(|key| matches!(key.col, crate::expr::ColRef::Last))
    }) {
        return Err(
            "Adding a column changes a parent filter or sort using $NF, $0 or $* · q to return and use a fixed column"
                .into(),
        );
    }
    Ok(())
}

/// Add a computed snapshot or keep the first occurrence of each exact tuple.
/// A column created in gm is also visible after leaving the marked view.
/// Require explicit scope expansion before evaluating filtered parent records.
pub(crate) fn apply_stage(
    kind: Operation,
    args: &str,
    table: &mut DataTable,
    view: &mut TableView,
    include_filtered_parent: bool,
) -> Result<(), String> {
    match kind {
        Operation::AddColumn => {
            let Some((raw_name, formula)) = args.split_once('=') else {
                return Err(
                    "Expected <name> = <expression>, e.g. grade = upper($group)".into(),
                );
            };
            let name = validate_new_column(raw_name, table)?;
            const MAX_COLUMN_BYTES: usize = 256 * 1024 * 1024;
            let byte_limit = MAX_COLUMN_BYTES.min(crate::compress::max_decompress_bytes());
            let expr = ValueExpr::parse(formula, table, view, false)?;
            check_marked_parent_append(view)?;
            let rows = if let Some(parent) = &view.marked_parent {
                // The parent's cached visible IDs can predate an insert or an
                // edit to a filter key. Its base includes newly inserted rows
                // and excludes explicit deletions and earlier fixed steps.
                let parent = &parent.view;
                let mut refreshed = parent.clone();
                refreshed.recompute(table).map_err(|e| e.to_string())?;
                if !include_filtered_parent && refreshed.row_indices.len() < parent.base_row_indices.len() {
                    // Both lists are unique subsets of the parent's base.
                    // Only index the marked subset, not the full parent table.
                    let mut extra_visible: HashSet<_> = view.row_indices.iter().copied().collect();
                    for row in refreshed.row_indices.iter() {
                        extra_visible.remove(row);
                    }
                    let known = refreshed.row_indices.len() + extra_visible.len();
                    let hidden = parent.base_row_indices.len().saturating_sub(known);
                    if hidden > 0 {
                        return Err(format!(
                            "{hidden} additional filtered parent rows · use :addcol! to include them or q to return"
                        ));
                    }
                }
                &parent.base_row_indices
            } else {
                &view.row_indices
            };
            let mut values = vec![String::new(); table.num_rows()];
            let mut total_bytes: usize = 0;
            for (index, &row) in rows.iter().enumerate() {
                let val = expr
                    .eval(table, row as usize, None)
                    .map_err(|e| {
                        if view.marked_parent.is_some() {
                            format!("Parent record {}: {e}", u64::from(row) + 1)
                        } else {
                            format!("Row {}: {e}", index + 1)
                        }
                    })?;
                total_bytes = total_bytes
                    .checked_add(val.len())
                    .filter(|&b| b <= byte_limit)
                    .ok_or("Calculated column exceeds size limit")?;
                values[row as usize] = val;
            }
            let column = table.append_column(name.to_owned(), values);
            view.col_order.push(column);
            if let Some(parent) = &mut view.marked_parent {
                let parent = std::sync::Arc::make_mut(parent);
                if !parent.view.col_order.contains(&column) {
                    parent.view.flag_disabled_projection_filters(table);
                    parent.view.col_order.push(column);
                }
                if let Some(prefix) = &mut parent.view.prefix_col_order
                    && !prefix.contains(&column)
                {
                    prefix.push(column);
                }
            }
        }
        Operation::Dedup => {
            let cols = key_columns(table, view, args)?;
            let mut seen = HashSet::new();
            let mut rows = Vec::new();
            for &row in view.row_indices.iter() {
                let key: Vec<_> = cols.iter().map(|&c| table.cell(row as usize, c)).collect();
                if seen.insert(key) {
                    rows.push(row);
                }
            }
            view.row_indices = rows.into();
        }
        Operation::Group | Operation::Crosstab => {
            return Err("A summary requires a separate result table".into());
        }
    }
    view.clear_filter_rules();
    view.sort_spec = None;
    view.base_row_indices = view.row_indices.clone();
    view.prefix_col_order = Some(view.col_order.clone());
    Ok(())
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Report {
    pub headers: Vec<String>,
    pub rows: Vec<Vec<String>>,
    pub keys: Vec<usize>,
    pub axis: Option<usize>,
    pub aggs: Vec<GroupAggSpec>,
    pub labels: Vec<String>,
    pub stride: usize,
}

fn category(table: &DataTable, row: u32, col: usize) -> String {
    let value = table.cell(row as usize, col);
    if table.is_na(&value) {
        "NA".into()
    } else {
        value.into_owned()
    }
}

fn label(table: &DataTable, col: usize) -> String {
    table
        .col_name(col)
        .filter(|s| !s.is_empty())
        .map(str::to_owned)
        .unwrap_or_else(|| format!("col_{}", col + 1))
}

fn check_dimensions(rows: usize, cols: usize, stride: usize) -> Result<(), String> {
    if rows
        .checked_mul(cols)
        .and_then(|n| n.checked_mul(stride))
        .is_none_or(|n| n > MAX_CROSSTAB_CELLS)
    {
        return Err(format!(
            "Crosstab too large: at least {rows} × {cols} × {stride} cells (limit 1,000,000). Filter rows or use DuckDB, Polars or R."
        ));
    }
    Ok(())
}

struct Bucket {
    count: usize,
    metrics: Vec<AggAcc>,
}

impl Report {
    /// Preserve the typed tuple boundaries for drill-down, even when labels
    /// contain punctuation or whitespace. Materialize the matrix only after
    /// checking both dimensions and the number of metrics.
    pub(crate) fn compute(
        kind: Operation,
        args: &str,
        table: &DataTable,
        view: &TableView,
    ) -> Result<Self, String> {
        let tokens = split_arguments(args);
        let Some((first, rest)) = tokens.split_first() else {
            return Err(format!("Expected :{} <columns>", kind.name()));
        };
        let keys = key_columns(table, view, first)?;
        let (axis, aggs) = if kind == Operation::Crosstab {
            let Some((name, metrics)) = rest.split_first() else {
                return Err("Expected :crosstab row_column column_column [score:mean]".into());
            };
            (
                Some(resolve_column(name, table, view)?),
                parse_group_aggs_raw(metrics, table, view)?,
            )
        } else {
            (None, parse_group_aggs_raw(rest, table, view)?)
        };
        Self::compute_resolved(keys, axis, aggs, table, view)
    }

    pub(crate) fn compute_resolved(
        keys: Vec<usize>,
        axis: Option<usize>,
        aggs: Vec<GroupAggSpec>,
        table: &DataTable,
        view: &TableView,
    ) -> Result<Self, String> {
        if keys.iter().any(|&c| c >= table.num_cols())
            || axis.is_some_and(|c| c >= table.num_cols())
            || aggs.iter().any(|a| a.phys_col >= table.num_cols())
        {
            return Err("Summary columns are no longer available in this table".into());
        }
        // A drill-down may have edited the metrics since the initial parse.
        check_agg_integer_precision(&aggs, table, view)?;
        let stride = aggs.len().max(1);
        let mut groups = HashMap::new();
        let mut categories = HashMap::new();
        let mut labels = Vec::new();
        let mut buckets = HashMap::new();
        let numeric: Vec<_> = aggs.iter().map(|a| table.numeric_col(a.phys_col)).collect();
        for &row in view.row_indices.iter() {
            let key: Vec<_> = keys.iter().map(|&c| category(table, row, c)).collect();
            let n = groups.len();
            let r = *groups.entry(key).or_insert(n);
            let c = if let Some(col) = axis {
                let label = category(table, row, col);
                let c = *categories.entry(label.clone()).or_insert_with(|| {
                    let index = labels.len();
                    labels.push(label);
                    index
                });
                check_dimensions(groups.len(), labels.len(), stride)?;
                c
            } else {
                0
            };
            let bucket = buckets.entry((r, c)).or_insert_with(|| Bucket {
                count: 0,
                metrics: aggs.iter().map(|a| AggAcc::new(a.func)).collect(),
            });
            bucket.count += 1;
            for (metric, values) in bucket.metrics.iter_mut().zip(&numeric) {
                if let Some(&x) = values.get(row as usize)
                    && x.is_finite()
                {
                    metric.push(x);
                }
            }
        }
        let mut headers: Vec<_> = keys.iter().map(|&c| label(table, c)).collect();
        let metrics: Vec<_> = aggs
            .iter()
            .map(|a| format!("{}:{}", a.label, a.func.as_str()))
            .collect();
        if axis.is_some() {
            for label in &labels {
                if metrics.is_empty() {
                    headers.push(label.clone())
                } else {
                    headers.extend(metrics.iter().map(|m| format!("{label}:{m}")));
                }
            }
        } else {
            headers.push("count".to_owned());
            headers.extend(metrics);
        }
        // A downstream named filter would silently bind to the leftmost
        // occurrence, even if the user intended the generated metric.
        let mut names = HashSet::new();
        if let Some(duplicate) = headers.iter().find(|name| !names.insert(name.as_str())) {
            return Err(format!(
                "Duplicate summary column '{duplicate}'. Choose different metrics or use :addcol to give a key a distinct name."
            ));
        }
        let mut rows = vec![Vec::new(); groups.len()];
        for (key, index) in groups {
            let mut row = key;
            for col in 0..labels.len().max(1) {
                let bucket = buckets.remove(&(index, col));
                if axis.is_none() || aggs.is_empty() {
                    row.push(bucket.as_ref().map_or(0, |b| b.count).to_string());
                }
                if let Some(bucket) = bucket {
                    for metric in bucket.metrics {
                        let n = metric.finish();
                        if n.is_some_and(|v| !v.is_finite()) {
                            return Err("Numeric aggregate overflow".into());
                        }
                        row.push(
                            n.map(|v| (if v == 0.0 { 0.0 } else { v }).to_string())
                                .unwrap_or_else(|| "NA".into()),
                        );
                    }
                } else {
                    row.extend(aggs.iter().map(|_| "NA".into()));
                }
            }
            rows[index] = row;
        }
        Ok(Self {
            headers,
            rows,
            keys,
            axis,
            aggs,
            labels,
            stride,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{cli::parse_args, ops::run_pipeline, table::LoadOptions};

    #[test]
    fn calculations_keep_integer_math_exact_and_reject_lossy_float_inputs() {
        let input = b"id\tvalue\nA\t9007199254740993\nB\t340282366920938463463374607431768211455\n";
        let mut table =
            DataTable::from_reader(input.as_slice(), false, LoadOptions::default()).unwrap();
        let mut view = TableView::initial(&table);
        let before = view.clone();
        let spec = "next = $value + 1";
        let err = apply_stage(Operation::AddColumn, spec, &mut table, &mut view, false).unwrap_err();
        assert!(
            err.contains("Row 2") && err.contains("Integer too large"),
            "{err}"
        );
        assert_eq!(table.num_cols(), 2);
        assert_eq!(view, before);
        let expr = ValueExpr::parse("value() / 2", &table, &view, true).unwrap();
        assert!(expr.eval(&table, 0, Some(1)).is_err());
        view.row_indices = vec![0].into();
        apply_stage(Operation::AddColumn, spec, &mut table, &mut view, false).unwrap();
        assert_eq!(table.cell(0, 2), "9007199254740994");
    }

    #[test]
    fn summaries_check_only_visible_numeric_metrics_for_integer_precision() {
        for raw in [
            "9007199254740993",
            "-9007199254740993.0",
            "9.007199254740993e15",
            "340282366920938463463374607431768211455",
        ] {
            let input = format!("id\ttag\tvalue\nA\tx\t10\nA\tx\t{raw}\n");
            let table =
                DataTable::from_reader(input.as_bytes(), false, LoadOptions::default()).unwrap();
            let mut view = TableView::initial(&table);
            let keys = Report::compute(Operation::Group, "value", &table, &view).unwrap();
            assert_eq!(keys.rows[1][0], raw);
            for (kind, spec) in [
                (Operation::Group, "id value:min,value:max"),
                (Operation::Crosstab, "id tag value:mean"),
            ] {
                let err = Report::compute(kind, spec, &table, &view).unwrap_err();
                assert!(err.contains("Row 2") && err.contains("value"), "{err}");
            }
            view.row_indices = vec![0].into();
            let result = Report::compute(Operation::Group, "id value:max", &table, &view).unwrap();
            assert_eq!(result.rows[0], ["A", "1", "10"]);
        }
    }

    #[test]
    fn crosstab_rejects_overflow_and_too_many_cells() {
        assert!(check_dimensions(2000, 500, 1).is_ok());
        assert!(check_dimensions(2000, 501, 1).is_err());
        assert!(check_dimensions(usize::MAX, 2, 1).is_err());
        let rows = (0..1001)
            .map(|i| vec![i.to_string(), i.to_string()])
            .collect();
        let table =
            DataTable::from_owned(Some(vec!["r".into(), "c".into()]), rows, b'\t', Some(b'"'));
        let view = TableView::initial(&table);
        let error = Report::compute(Operation::Crosstab, "r c", &table, &view).unwrap_err();
        assert!(error.contains("1,000,000"));
    }

    #[test]
    fn ambiguous_output_names_stop_before_a_following_filter() {
        for (option, spec) in [("--group", "count"), ("--crosstab", "count status")] {
            let input = b"count\tstatus\nA\tcount\nA\tdone\nB\tcount\n";
            let table =
                DataTable::from_reader(input.as_slice(), false, LoadOptions::default()).unwrap();
            let args = parse_args(
                ["vitab", option, spec, "--filter", "$count > 1"].map(str::to_owned),
            )
            .unwrap();
            let err = run_pipeline(table, &args.ops).unwrap_err();
            assert!(err.to_string().contains("Duplicate summary column 'count'"));
        }
    }

    #[test]
    fn ordered_summary_groups_composite_keys_and_computes_cross_metrics() {
        let input =
            b"group\tstatus\tscore\nA\tpending\t10\nA\tpending\t20\nB\tpending\t5\nA\tdone\t0\n";
        let load =
            || DataTable::from_reader(input.as_slice(), false, LoadOptions::default()).unwrap();
        let parsed = parse_args(
            [
                "vitab",
                "--group",
                "group,status score:median",
                "--filter",
                "$count > 1",
            ]
            .map(str::to_owned),
        )
        .unwrap();
        let (summary, view, replaced) = run_pipeline(load(), &parsed.ops).unwrap();
        assert!(replaced);
        assert_eq!(view.row_indices.as_ref(), &[0]);
        assert_eq!(summary.cell(0, 3), "15");
        let parsed = parse_args(
            ["vitab", "--crosstab=group status score:sum,score:mean"].map(str::to_owned),
        )
        .unwrap();
        let (cross, _, _) = run_pipeline(load(), &parsed.ops).unwrap();
        assert_eq!(cross.num_cols(), 5);
        assert_eq!(cross.cell(0, 1), "30");
        assert_eq!(cross.cell(0, 2), "15");
        assert_eq!(cross.cell(1, 3), "NA");
    }
}
