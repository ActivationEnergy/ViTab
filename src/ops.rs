use std::cmp::Ordering;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Write as _;
use std::sync::Arc;

use rayon::prelude::*;

use crate::expr::{
    ColRef, ExprError, SuspendedFilter, expr_uses_last_col, expr_uses_whole_row, rewrite_positional_refs,
};
use crate::kv::{
    KvDialect, discover_kv_keys_bounded_with_dialect, for_each_kv_pair_for_row, format_sep_pair,
    infer_kv_dialect,
};
use crate::table::{BioFormat, DataTable, ExtraColumn, PackedCol, UnpackOrigin};

const MIN_PARALLEL_ROWS: usize = 4_096;
const MAX_HISTORY_FRAMES: usize = 200;
const MAX_CACHED_ROW_FRAMES: usize = 16;
const TRANSPOSE_MATERIALIZE_ROW_LIMIT: usize = 100_000;
const TRANSPOSE_MATERIALIZE_CELL_LIMIT: usize = 5_000_000;

/// Errors produced when parsing or executing table pipeline operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum OpsError {
    #[error("{0}")]
    Analysis(String),
    #[error("{0}")]
    Expr(#[from] ExprError),
    #[error("{source}")]
    FilterSyntax { expression: String, source: ExprError },
    #[error("invalid cut specification '{spec}': {detail}")]
    InvalidCutSpec { spec: String, detail: String },
    #[error("column index {index} out of bounds (visible columns: {visible_cols})")]
    ColIndexOutOfBounds { index: usize, visible_cols: usize },
    #[error("unknown column '{name}'{hint}")]
    UnknownColumn { name: String, hint: String },
    #[error("invalid sort specification '{spec}': {detail}")]
    InvalidSortSpec { spec: String, detail: String },
    #[error(
        "cannot materialize transpose with {rows} rows (limit {limit}); apply --filter or --head first"
    )]
    TransposeLimitExceeded { rows: usize, limit: usize },
    #[error(
        "cannot materialize transpose with {cells} cells ({rows} rows x {cols} cols exceeds {limit} cell limit); apply --filter, --head, or --cut first"
    )]
    TransposeCellLimitExceeded {
        rows: usize,
        cols: usize,
        cells: usize,
        limit: usize,
    },
    #[error(
        "no key-value pairs found in column '{col}' (use -s <pair><kv> to specify custom delimiters, e.g. -s ,: or -s &=)"
    )]
    UnpackEmpty { col: String },
    #[error("{detail}")]
    UnpackKeysNotFound { detail: String },
}

/// Outcome of [`apply_unpack_detailed`], including which unpacked keys had zero matches in
/// the currently visible filtered rows (while still existing elsewhere in the full table),
/// and the non-standard `(pair_sep, kv_sep)` dialect used if any.
#[derive(Debug, Clone)]
pub struct UnpackOutcome {
    pub view: TableView,
    pub col_names: Vec<String>,
    pub zero_visible_match_keys: Vec<String>,
    pub used_sep: Option<(u8, u8)>,
}

pub(crate) fn unknown_col_hint(table: &DataTable, name: &str) -> String {
    let candidates = (0..table.num_cols()).filter_map(|c| table.col_name(c));
    if let Some(sugg) = crate::did_you_mean(name, candidates) {
        format!(" — did you mean '{sugg}'?")
    } else if table.headers().is_none() && table.extra_col_count() == 0 && table.num_cols() > 0 {
        format!(" (table has no headers — use $1..${})", table.num_cols())
    } else {
        String::new()
    }
}

fn unknown_col_error(table: &DataTable, name: &str) -> OpsError {
    OpsError::UnknownColumn {
        name: name.to_string(),
        hint: unknown_col_hint(table, name),
    }
}

/// A single filter rule attached to a [`TableView`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterRule {
    pub expr: String,
    pub enabled: bool,
    pub is_drilldown: bool,
}

/// Only rules awaiting a field get an entry. Keep it with the rule through
/// list edits and snapshots without changing the public FilterRule type.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SuspendedFilters(BTreeMap<usize, SuspendedFilter>);

impl SuspendedFilters {
    pub(crate) fn get(&self, at: usize) -> Option<&SuspendedFilter> {
        self.0.get(&at)
    }

    pub(crate) fn remove_rule(&mut self, at: usize) -> Option<SuspendedFilter> {
        let removed = self.0.remove(&at);
        let tail = self.0.split_off(&at);
        self.0.extend(tail.into_iter().map(|(i, value)| (i - 1, value)));
        removed
    }

    pub(crate) fn insert_rule(&mut self, at: usize, binding: Option<SuspendedFilter>) {
        let tail = self.0.split_off(&at);
        self.0.extend(tail.into_iter().map(|(i, value)| (i + 1, value)));
        if let Some(binding) = binding {
            self.0.insert(at, binding);
        }
    }

    pub(crate) fn truncate(&mut self, len: usize) {
        self.0.retain(|&i, _| i < len);
    }

    pub(crate) fn shift_columns(&mut self, start: usize, count: usize) {
        for binding in self.0.values_mut() {
            binding.shift_columns(start, count);
        }
    }

    /// Always try the original binding before parsing the old expression in
    /// a new layout. An unresolved disabled rule must never change its target.
    pub(crate) fn rewrite(
        &mut self,
        rules: &mut [FilterRule],
        old: (&DataTable, &[usize]),
        new: (&DataTable, &[usize]),
        rewrite: impl Fn(&str) -> Result<String, ExprError>,
    ) -> Result<(), ExprError> {
        for (index, rule) in rules.iter_mut().enumerate() {
            if let Some(binding) = self.0.get(&index) {
                if let Some(expr) = binding.restore(&rule.expr, new.0, new.1) {
                    rule.expr = expr;
                    self.forget(index);
                }
                continue;
            }
            match rewrite(&rule.expr) {
                Ok(expr) => rule.expr = expr,
                Err(_) if !rule.enabled => {
                    let binding = SuspendedFilter::capture(&rule.expr, old.0, old.1);
                    self.0.insert(index, binding);
                }
                Err(err) => return Err(err),
            }
        }
        Ok(())
    }

    pub(crate) fn forget(&mut self, at: usize) {
        self.0.remove(&at);
    }
}

/// A single sort key specifying column reference, numeric comparison, and direction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SortKey {
    pub col: ColRef,
    pub numeric: bool,
    pub reverse: bool,
}

/// A single column selector inside a [`CutSpec`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CutItem {
    Index(usize),
    Range(usize, usize),
    RangeFrom(usize),
    Name(String),
}

/// Parsed `--cut` specification (either positive selection or negative exclusion).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CutSpec {
    Select(Vec<CutItem>),
    Exclude(Vec<CutItem>),
}

/// Inverts a [`CutSpec`] (`Select` <-> `Exclude`), matching GNU `cut -v` / `--complement`.
pub fn invert_cut_spec(spec: CutSpec) -> CutSpec {
    match spec {
        CutSpec::Select(items) => CutSpec::Exclude(items),
        CutSpec::Exclude(items) => CutSpec::Select(items),
    }
}

/// An ordered pipeline operation from CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PipelineOp {
    Analysis(crate::analysis::Operation, String),
    Cut(CutSpec),
    Clean,
    Filter(String),
    Sort(Vec<SortKey>),
    Head(usize),
    Tail(usize),
    Transpose,
    Unpack {
        col: Option<ColRef>,
        keys: Option<Vec<String>>,
        keep: bool,
        sep: Option<(u8, u8)>,
    },
}

/// Logical view state evaluated in canonical order:
/// `base_row_indices -> enabled filter_rules -> sort_spec -> row_indices`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableView {
    pub base_row_indices: Arc<[u32]>,
    pub filter_rules: Vec<FilterRule>,
    pub(crate) suspended_filters: SuspendedFilters,
    pub sort_spec: Option<Vec<SortKey>>,
    pub row_indices: Arc<[u32]>,
    pub col_order: Vec<usize>,
    pub cli_prefix_ops: Vec<PipelineOp>,
    pub prefix_col_order: Option<Vec<usize>>,
    /// Why a frozen step cannot be reproduced from the original input.
    pub(crate) cli_replay_gap: Option<&'static str>,
    pub pinned_cols: usize,
    /// Manual prefix on the transposed screen, separate from ordinary fields.
    /// A shorter filter temporarily clips it without forgetting the boundary.
    pub transposed_pinned_cols: usize,
    pub transposed: bool,
    pub wrap: bool,
    pub has_manual_row_hides: bool,
    /// Explicitly removed records, independent of filters, bookmarks and projected rows.
    pub(crate) removed_records: Arc<BTreeSet<u32>>,
    pub bookmarked_rows: BTreeSet<u32>,
    /// The source of a temporary marked-row snapshot. Stored with each history
    /// frame so undo can restore both membership and the correct return view.
    pub(crate) marked_parent: Option<Arc<MarkedParent>>,
    /// Frozen `@file` membership sets captured when rules were evaluated so undo/redo beyond the
    /// 16-frame row cache reproduces the exact historical result (F03).
    pub file_list_snapshots: Arc<crate::expr::FileListSnapshots>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct MarkedParent {
    pub view: TableView,
    pub record: Option<u32>,
    pub cursor: (usize, usize),
    pub parent_id: Option<u64>,
    pub drilldown_origin: Option<u64>,
}

struct ResolvedSortKey {
    phys_col: usize,
    reverse: bool,
    numeric_vals: Option<crate::ordered_number::OrderedColumn>,
}

impl TableView {
    /// Creates the initial unfiltered, unsorted view showing all rows and columns of `table`.
    pub fn initial(table: &DataTable) -> Self {
        let all_rows: Vec<u32> = (0..table.num_rows() as u32).collect();
        let base_row_indices: Arc<[u32]> = Arc::from(all_rows);
        let row_indices = Arc::clone(&base_row_indices);
        Self {
            base_row_indices,
            filter_rules: Vec::new(),
            suspended_filters: SuspendedFilters::default(),
            sort_spec: None,
            row_indices,
            col_order: (0..table.num_cols()).collect(),
            cli_prefix_ops: Vec::new(),
            prefix_col_order: None,
            cli_replay_gap: None,
            pinned_cols: 0,
            transposed_pinned_cols: 0,
            transposed: false,
            wrap: false,
            has_manual_row_hides: false,
            removed_records: Arc::default(),
            bookmarked_rows: BTreeSet::new(),
            marked_parent: None,
            file_list_snapshots: Arc::default(),
        }
    }

    /// Manual pins only. The grid also anchors field labels in transpose.
    pub(crate) fn visible_pins(&self, headers: bool) -> usize {
        if self.transposed {
            self.transposed_pinned_cols.min(self.row_indices.len() + usize::from(headers))
        } else {
            self.pinned_cols.min(self.col_order.len())
        }
    }

    pub(crate) fn clear_filter_rules(&mut self) {
        self.filter_rules.clear();
        self.suspended_filters.0.clear();
    }

    /// Appending in a marked view changes the parent's dynamic references.
    /// Enabled dependencies were rejected before the append.
    pub(crate) fn flag_disabled_projection_filters(&mut self, table: &DataTable) {
        for (i, rule) in self.filter_rules.iter().enumerate() {
            if !rule.enabled && (expr_uses_last_col(&rule.expr) || expr_uses_whole_row(&rule.expr)) {
                self.suspended_filters.0.entry(i)
                    .or_insert_with(|| SuspendedFilter::capture(&rule.expr, table, &self.col_order));
            }
        }
    }

    /// Re-evaluates `base_row_indices -> enabled filter_rules -> sort_spec -> row_indices`.
    ///
    /// Leaves `self.row_indices` unchanged if any filter or sort key fails validation.
    pub fn recompute(&mut self, table: &DataTable) -> Result<(), OpsError> {
        self.suspended_filters.truncate(self.filter_rules.len());
        if self.suspended_filters.0.keys().any(|&i| self.filter_rules[i].enabled) {
            return Err(OpsError::Analysis("Restore the original field or replace the suspended filter".into()));
        }
        let needs_snapshots = self
            .filter_rules
            .iter()
            .any(|r| r.enabled && r.expr.contains('@'));
        let mut snaps = if needs_snapshots {
            (*self.file_list_snapshots).clone()
        } else {
            crate::expr::FileListSnapshots::new()
        };
        let resolved_sorts = resolve_sort_keys(self.sort_spec.as_deref(), table, &self.col_order, self.base_row_indices.len() >= MIN_PARALLEL_ROWS)?;

        let has_enabled_filters = self.filter_rules.iter().any(|r| r.enabled);
        if !has_enabled_filters && resolved_sorts.is_empty() {
            if needs_snapshots {
                self.file_list_snapshots = Arc::new(snaps);
            } else if !self.filter_rules.iter().any(|r| r.expr.contains('@')) {
                self.file_list_snapshots = Arc::default();
            }
            self.row_indices = Arc::clone(&self.base_row_indices);
            return Ok(());
        }

        let mut rows = self.filter_rows(
            table,
            self.filter_rules.iter().filter(|rule| rule.enabled),
            &mut snaps,
            true,
            None,
        )?;

        if needs_snapshots {
            self.file_list_snapshots = Arc::new(snaps);
        } else if !self.filter_rules.iter().any(|r| r.expr.contains('@')) {
            self.file_list_snapshots = Arc::default();
        }

        if !resolved_sorts.is_empty() {
            sort_rows_parallel(table, &resolved_sorts, &mut rows);
        }

        self.row_indices = Arc::from(rows);
        Ok(())
    }

    fn filter_rows<'a>(
        &self,
        table: &DataTable,
        rules: impl Iterator<Item = &'a FilterRule>,
        snapshots: &mut crate::expr::FileListSnapshots,
        allow_parallel: bool,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<Vec<u32>, OpsError> {
        // Compile and apply enabled filter rules sequentially so column-level KV dialect
        // inference in `has_kv()` observes the exact surviving rows seen by the user before
        // that rule (matching RowDetail / FilterModal / :unpack). Every enabled rule is still
        // compiled and validated even if an earlier rule yields 0 rows.
        crate::expr::check_preview_cancel(cancel)?;
        let mut rows = self.base_row_indices.to_vec();
        for rule in rules {
            let parallel = allow_parallel && rows.len() >= MIN_PARALLEL_ROWS;
            if let Some(body) = crate::vcf_filter::rule_body(&rule.expr) {
                let query = crate::vcf_filter::Query::compile(body, table).map_err(ExprError::Vcf)?;
                rows = query.retain(table, rows, parallel, cancel)?;
                continue;
            }
            let compiled = crate::expr::compile_filter_with_cancel(
                &rule.expr,
                table,
                &self.col_order,
                snapshots,
                &rows,
                parallel,
                cancel,
            )?;
            if parallel {
                rows = compiled.filter_rows_parallel(table, &rows);
            } else if cancel.is_some() {
                let mut kept = 0;
                for start in (0..rows.len()).step_by(1024) {
                    crate::expr::check_preview_cancel(cancel)?;
                    for index in start..(start + 1024).min(rows.len()) {
                        let row = rows[index];
                        if compiled.eval_row(table, row as usize) {
                            rows[kept] = row;
                            kept += 1;
                        }
                    }
                }
                rows.truncate(kept);
            } else {
                rows.retain(|&row_idx| compiled.eval_row(table, row_idx as usize));
            }
        }
        crate::expr::check_preview_cancel(cancel)?;
        Ok(rows)
    }

    pub(crate) fn preview_filter_count(
        &self,
        table: &DataTable,
        rules: &[FilterRule],
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<usize, OpsError> {
        let mut snapshots = crate::expr::FileListSnapshots::new();
        self.filter_rows(
            table,
            rules.iter().filter(|rule| rule.enabled && !rule.expr.trim().is_empty()),
            &mut snapshots,
            false,
            cancel,
        ).map(|rows| rows.len())
    }

    /// Atomically updates `sort_spec` and recomputes `row_indices` (fast-path sorts existing
    /// filtered rows directly without re-running filter expressions!).
    pub fn set_sort(
        &mut self,
        table: &DataTable,
        sort: Option<Vec<SortKey>>,
    ) -> Result<(), OpsError> {
        let normalized = sort.filter(|keys| !keys.is_empty());
        let mut candidate = self.clone();
        candidate.sort_spec = normalized;
        if let Some(ref keys) = candidate.sort_spec {
            let resolved_sorts = resolve_sort_keys(Some(keys), table, &candidate.col_order, candidate.row_indices.len() >= MIN_PARALLEL_ROWS)?;
            let mut rows = candidate.row_indices.to_vec();
            sort_rows_parallel(table, &resolved_sorts, &mut rows);
            candidate.row_indices = Arc::from(rows);
        } else if !candidate.filter_rules.iter().any(|r| r.enabled) {
            candidate.row_indices = Arc::clone(&candidate.base_row_indices);
        } else {
            candidate.recompute(table)?;
        }
        *self = candidate;
        Ok(())
    }

    /// Atomically replaces `filter_rules` and recomputes `row_indices` (explicit submission
    /// refreshes external `@file` snapshots from disk).
    pub fn set_filter_rules(
        &mut self,
        table: &DataTable,
        rules: Vec<FilterRule>,
    ) -> Result<(), OpsError> {
        let mut candidate = self.clone();
        candidate.filter_rules = rules;
        // Explicit rule submission reads fresh `@file` contents from disk and freezes a new snapshot.
        candidate.file_list_snapshots = Arc::default();
        candidate.recompute(table)?;
        *self = candidate;
        Ok(())
    }

    /// Atomically updates `filter_rules` while preserving already-frozen external `@file`
    /// snapshots for remaining rules (used when popping a filter layer via `q` / `Esc`).
    pub fn set_filter_rules_preserving_snapshots(
        &mut self,
        table: &DataTable,
        rules: Vec<FilterRule>,
    ) -> Result<(), OpsError> {
        let mut candidate = self.clone();
        candidate.filter_rules = rules;
        candidate.recompute(table)?;
        *self = candidate;
        Ok(())
    }

    /// Atomically appends an enabled drill-down filter rule incrementally over the currently
    /// visible rows when its result is independent of their sort order.
    pub fn push_drilldown(&mut self, table: &DataTable, expr: String) -> Result<(), OpsError> {
        let mut candidate = self.clone();
        let rule = FilterRule { expr, enabled: true, is_drilldown: true };
        // `has_kv` infers a dialect from the first 200 eligible rows. With a sort applied,
        // that sample can differ from the unsorted input to the same filter in a full recompute.
        if candidate.sort_spec.is_some() && rule.expr.contains("has_kv") {
            candidate.filter_rules.push(rule);
            candidate.recompute(table)?;
            *self = candidate;
            return Ok(());
        }
        let mut snaps = (*candidate.file_list_snapshots).clone();
        let parallel = candidate.row_indices.len() >= MIN_PARALLEL_ROWS;
        let compiled = crate::expr::compile_filter(
            &rule.expr,
            table,
            &candidate.col_order,
            &mut snaps,
            &candidate.row_indices,
            parallel,
        )?;
        let filtered = if parallel {
            compiled.filter_rows_parallel(table, &candidate.row_indices)
        } else {
            candidate.row_indices.iter().copied()
                .filter(|&row_idx| compiled.eval_row(table, row_idx as usize))
                .collect()
        };
        candidate.filter_rules.push(rule);
        if !snaps.is_empty() {
            candidate.file_list_snapshots = Arc::new(snaps);
        }
        candidate.row_indices = Arc::from(filtered);
        *self = candidate;
        Ok(())
    }

    /// Atomically updates `col_order`, rewriting positional `$N` references in `filter_rules`
    /// and `sort_spec` according to column-scoping rules before recomputing (fast-path skips
    /// `recompute()` when no enabled filter uses `$0` and resolved sort columns are unchanged!).
    pub fn apply_col_order(
        &mut self,
        table: &DataTable,
        new_col_order: Vec<usize>,
    ) -> Result<(), OpsError> {
        let mut candidate = self.clone();
        candidate.suspended_filters.rewrite(
            &mut candidate.filter_rules,
            (table, &self.col_order),
            (table, &new_col_order),
            |expr| rewrite_positional_refs(expr, table, &self.col_order, &new_col_order),
        )?;
        let rewritten_sort = rewrite_sort_refs(
            table, &self.col_order, &new_col_order, self.sort_spec.as_deref(),
        )?;

        let old_sort_phys = resolve_sort_keys(self.sort_spec.as_deref(), table, &self.col_order, false)
            .ok()
            .map(|ks| {
                ks.into_iter()
                    .map(|k| (k.phys_col, k.reverse, k.numeric_vals.is_some()))
                    .collect::<Vec<_>>()
            });
        let new_sort_phys = resolve_sort_keys(rewritten_sort.as_deref(), table, &new_col_order, false)?
            .into_iter()
            .map(|k| (k.phys_col, k.reverse, k.numeric_vals.is_some()))
            .collect::<Vec<_>>();
        let any_whole_row_or_last_filter = candidate.filter_rules.iter().any(|r| {
            r.enabled && (expr_uses_whole_row(&r.expr) || expr_uses_last_col(&r.expr))
        });

        candidate.col_order = new_col_order;
        candidate.pinned_cols = candidate.pinned_cols.min(candidate.col_order.len());
        candidate.sort_spec = rewritten_sort;

        // If no enabled filter depends on `$0`/`$NF` (which depend on visible column set) and
        // sort targets resolve to the exact same physical columns, row_indices is invariant!
        let can_skip_recompute =
            !any_whole_row_or_last_filter && old_sort_phys.as_deref() == Some(&new_sort_phys);
        if !can_skip_recompute {
            candidate.recompute(table)?;
        }
        *self = candidate;
        Ok(())
    }
}

fn resolve_sort_keys(
    keys: Option<&[SortKey]>,
    table: &DataTable,
    col_order: &[usize],
    parallel_numeric: bool,
) -> Result<Vec<ResolvedSortKey>, OpsError> {
    let Some(keys) = keys else {
        return Ok(Vec::new());
    };
    let mut resolved = Vec::with_capacity(keys.len());
    for key in keys {
        let phys_col = match &key.col {
            ColRef::WholeRow | ColRef::RowText => {
                return Err(OpsError::InvalidSortSpec {
                    spec: "$0".to_string(),
                    detail: "cannot sort by $0 (whole row)".to_string(),
                });
            }
            ColRef::Index(idx) => {
                if *idx == 0 || *idx > col_order.len() {
                    return Err(OpsError::ColIndexOutOfBounds {
                        index: *idx,
                        visible_cols: col_order.len(),
                    });
                }
                col_order[*idx - 1]
            }
            ColRef::Last => *col_order.last().ok_or(OpsError::ColIndexOutOfBounds {
                index: 1,
                visible_cols: 0,
            })?,
            ColRef::Name(name) => table
                .resolve_col_by_name(name, col_order)
                .ok_or_else(|| unknown_col_error(table, name))?,
        };
        let numeric_vals = if key.numeric {
            Some(crate::ordered_number::OrderedColumn::prepare(table, phys_col, parallel_numeric))
        } else {
            None
        };
        resolved.push(ResolvedSortKey {
            phys_col,
            reverse: key.reverse,
            numeric_vals,
        });
    }
    Ok(resolved)
}

#[inline]
fn str_prefix_u64(s: &str) -> u64 {
    let b = s.as_bytes();
    let mut buf = [0u8; 8];
    let n = b.len().min(8);
    buf[..n].copy_from_slice(&b[..n]);
    u64::from_be_bytes(buf)
}

/// Sorts `rows` in parallel using Schwartzian key pre-extraction for string sort keys,
/// eliminating `O(N log N * C)` repeated delimiter scans and quoted-CSV allocations.
fn sort_rows_parallel(table: &DataTable, keys: &[ResolvedSortKey], rows: &mut [u32]) {
    if rows.len() <= 1 || keys.is_empty() {
        return;
    }
    if rows.len() < MIN_PARALLEL_ROWS {
        rows.sort_unstable_by(|&a, &b| compare_rows(table, keys, a, b));
        return;
    }

    // Fast path 1: single numeric key uses the prepared column directly.
    if keys.len() == 1
        && let Some(nums) = &keys[0].numeric_vals
    {
        let rev = keys[0].reverse;
        if let Some(floats) = nums.uncorrected() {
            rows.par_sort_unstable_by(|&a, &b| {
                crate::ordered_number::float_sort_cmp(floats[a as usize], floats[b as usize], rev)
                    .then_with(|| a.cmp(&b))
            });
        } else {
            rows.par_sort_unstable_by(|&a, &b| {
                nums.sort_cmp(a as usize, b as usize, rev).then_with(|| a.cmp(&b))
            });
        }
        return;
    }

    // Fast path 2: primary key is a string column -> Schwartzian transform with 8-byte BE prefix!
    // Extracts `table.cell()` ONCE per row (zero-copy `Cow::Borrowed` on unquoted arena / PackedCol)
    // instead of `2 * N log2(N)` times inside the comparator.
    if keys[0].numeric_vals.is_none() {
        let primary_col = keys[0].phys_col;
        let primary_rev = keys[0].reverse;
        let tail_keys = &keys[1..];
        let mut keyed: Vec<(u64, std::borrow::Cow<'_, str>, u32)> = rows
            .par_iter()
            .map(|&r| {
                let cell = table.cell(r as usize, primary_col);
                let pfx = str_prefix_u64(cell.as_ref());
                (pfx, cell, r)
            })
            .collect();
        keyed.par_sort_unstable_by(|a, b| {
            let cmp = a
                .0
                .cmp(&b.0)
                .then_with(|| a.1.as_ref().cmp(b.1.as_ref()));
            let ord = if primary_rev { cmp.reverse() } else { cmp };
            if ord != Ordering::Equal {
                return ord;
            }
            if tail_keys.is_empty() {
                a.2.cmp(&b.2)
            } else {
                compare_rows(table, tail_keys, a.2, b.2)
            }
        });
        for (dst, (_, _, r)) in rows.iter_mut().zip(keyed) {
            *dst = r;
        }
        return;
    }

    // General multi-key fallback (numeric primary key + tie-breaker keys).
    rows.par_sort_unstable_by(|&a, &b| compare_rows(table, keys, a, b));
}

fn compare_rows(table: &DataTable, keys: &[ResolvedSortKey], row_a: u32, row_b: u32) -> Ordering {
    for key in keys {
        let ord = if let Some(nums) = &key.numeric_vals {
            nums.sort_cmp(row_a as usize, row_b as usize, key.reverse)
        } else {
            let a = table.cell(row_a as usize, key.phys_col);
            let b = table.cell(row_b as usize, key.phys_col);
            let cmp = a.as_ref().cmp(b.as_ref());
            if key.reverse { cmp.reverse() } else { cmp }
        };

        if ord != Ordering::Equal {
            return ord;
        }
    }
    row_a.cmp(&row_b)
}

fn rewrite_sort_refs(
    table: &DataTable,
    old_col_order: &[usize],
    new_col_order: &[usize],
    sort_spec: Option<&[SortKey]>,
) -> Result<Option<Vec<SortKey>>, OpsError> {
    let new_sort = match sort_spec {
        None => None,
        Some(keys) => {
            let mut out_keys = Vec::with_capacity(keys.len());
            for key in keys {
                let new_col = match &key.col {
                    ColRef::Last | ColRef::WholeRow | ColRef::RowText => key.col.clone(),
                    ColRef::Name(name) => {
                        // F02: preserve duplicate column binding if reorder/hide/show changes which
                        // physical column `name` resolves to. Always rewrite from the resolved
                        // physical column directly (never fabricate visible index 1 if hidden).
                        if let Some(old_phys) = table.resolve_col_by_name(name, old_col_order)
                            && crate::expr::unique_col_name(table, old_phys).is_none()
                            && table.resolve_col_by_name(name, new_col_order) != Some(old_phys)
                        {
                            match new_col_order.iter().position(|&p| p == old_phys) {
                                Some(pos) => ColRef::Index(pos + 1),
                                None => {
                                    let err_idx = old_col_order
                                        .iter()
                                        .position(|&p| p == old_phys)
                                        .map_or(old_phys + 1, |p| p + 1);
                                    return Err(OpsError::Expr(ExprError::HiddenDuplicateCol {
                                        index: err_idx,
                                        name: name.clone(),
                                    }));
                                }
                            }
                        } else {
                            key.col.clone()
                        }
                    }
                    ColRef::Index(idx) => {
                        rewrite_sort_col_index(*idx, table, old_col_order, new_col_order)?
                    }
                };
                out_keys.push(SortKey {
                    col: new_col,
                    numeric: key.numeric,
                    reverse: key.reverse,
                });
            }
            Some(out_keys)
        }
    };

    Ok(new_sort)
}

fn rewrite_sort_col_index(
    old_idx: usize,
    table: &DataTable,
    old_col_order: &[usize],
    new_col_order: &[usize],
) -> Result<ColRef, OpsError> {
    if old_idx == 0 || old_idx > old_col_order.len() {
        return Err(OpsError::ColIndexOutOfBounds {
            index: old_idx,
            visible_cols: old_col_order.len(),
        });
    }
    let phys_col = old_col_order[old_idx - 1];
    if let Some(name) = crate::expr::unique_col_name(table, phys_col) {
        return Ok(ColRef::Name(name.to_string()));
    }
    if let Some(name) = table.col_name(phys_col)
        && !name.is_empty()
    {
        return match new_col_order.iter().position(|&p| p == phys_col) {
            Some(pos) => Ok(ColRef::Index(pos + 1)),
            None => Err(OpsError::Expr(ExprError::HiddenDuplicateCol {
                index: old_idx,
                name: name.to_string(),
            })),
        };
    }

    match new_col_order.iter().position(|&p| p == phys_col) {
        Some(pos) => Ok(ColRef::Index(pos + 1)),
        None => Err(OpsError::Expr(ExprError::HiddenNoHeaderCol {
            index: old_idx,
        })),
    }
}

/// Lightweight specification of a [`TableView`] without cached `row_indices`.
#[derive(Debug, Clone, PartialEq, Eq)]
struct TableViewSpec {
    base_row_indices: Arc<[u32]>,
    filter_rules: Vec<FilterRule>,
    suspended_filters: SuspendedFilters,
    sort_spec: Option<Vec<SortKey>>,
    col_order: Vec<usize>,
    cli_prefix_ops: Vec<PipelineOp>,
    prefix_col_order: Option<Vec<usize>>,
    cli_replay_gap: Option<&'static str>,
    pinned_cols: usize,
    transposed_pinned_cols: usize,
    transposed: bool,
    wrap: bool,
    has_manual_row_hides: bool,
    removed_records: Arc<BTreeSet<u32>>,
    bookmarked_rows: BTreeSet<u32>,
    marked_parent: Option<Arc<MarkedParent>>,
    file_list_snapshots: Arc<crate::expr::FileListSnapshots>,
}

impl TableViewSpec {
    fn from_view(view: &TableView) -> Self {
        Self {
            base_row_indices: Arc::clone(&view.base_row_indices),
            filter_rules: view.filter_rules.clone(),
            suspended_filters: view.suspended_filters.clone(),
            sort_spec: view.sort_spec.clone(),
            col_order: view.col_order.clone(),
            cli_prefix_ops: view.cli_prefix_ops.clone(),
            prefix_col_order: view.prefix_col_order.clone(),
            cli_replay_gap: view.cli_replay_gap,
            pinned_cols: view.pinned_cols,
            transposed_pinned_cols: view.transposed_pinned_cols,
            transposed: view.transposed,
            wrap: view.wrap,
            has_manual_row_hides: view.has_manual_row_hides,
            removed_records: view.removed_records.clone(),
            bookmarked_rows: view.bookmarked_rows.clone(),
            marked_parent: view.marked_parent.clone(),
            file_list_snapshots: Arc::clone(&view.file_list_snapshots),
        }
    }

    fn to_view(&self, row_indices: Arc<[u32]>) -> TableView {
        TableView {
            base_row_indices: Arc::clone(&self.base_row_indices),
            filter_rules: self.filter_rules.clone(),
            suspended_filters: self.suspended_filters.clone(),
            sort_spec: self.sort_spec.clone(),
            row_indices,
            col_order: self.col_order.clone(),
            cli_prefix_ops: self.cli_prefix_ops.clone(),
            prefix_col_order: self.prefix_col_order.clone(),
            cli_replay_gap: self.cli_replay_gap,
            pinned_cols: self.pinned_cols,
            transposed_pinned_cols: self.transposed_pinned_cols,
            transposed: self.transposed,
            wrap: self.wrap,
            has_manual_row_hides: self.has_manual_row_hides,
            removed_records: self.removed_records.clone(),
            bookmarked_rows: self.bookmarked_rows.clone(),
            marked_parent: self.marked_parent.clone(),
            file_list_snapshots: Arc::clone(&self.file_list_snapshots),
        }
    }

    fn has_active_row_ops(&self) -> bool {
        self.filter_rules.iter().any(|r| r.enabled) || self.sort_spec.is_some()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HiddenColumn {
    old_order: Arc<[usize]>,
    index: usize,
    step: u64,
}

#[derive(Debug, Clone)]
struct HistoryFrame {
    id: u64,
    export_revision: u64,
    label: String,
    spec: TableViewSpec,
    cursor: (usize, usize),
    drilldown_depth: usize,
    parent_id: Option<u64>,
    drilldown_origin: Option<u64>,
    cached_rows: Option<Arc<[u32]>>,
    extra_cols: Vec<ExtraColumn>,
    row_layout: Option<crate::table::RowLayout>,
    front_matter: Option<Arc<crate::table::FrontMatterOverride>>,
    cell_edits: crate::table::CellEdits,
    buffer: Option<Arc<HistoryBuffer>>,
    hidden_columns: Arc<HashMap<usize, HiddenColumn>>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FrontMatterDirty {
    pub meta_dirty: bool,
    pub header_stripped: bool,
    /// Source records that used to be metadata or a header and are now data.
    pub new_data: std::ops::Range<usize>,
    pub edited_header_cols: BTreeSet<usize>,
}

impl FrontMatterDirty {
    pub(crate) fn is_empty(&self) -> bool {
        !self.meta_dirty && !self.header_stripped && self.new_data.is_empty()
            && self.edited_header_cols.is_empty()
    }
}

/// Metadata recorded alongside a source-reinterpretation history buffer so cross-interpretation
/// undo/redo restores effective load options, format provenance, and `:cli` replay intent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ReinterpretMeta {
    pub input_format: crate::filetype::InputFormat,
    pub filetype_source: crate::filetype::FiletypeSource,
    pub effective_load_opts: crate::table::LoadOptions,
    pub explicit_delimiter: bool,
}

#[derive(Debug)]
struct HistoryBuffer {
    id: u64,
    interpretation_id: u64,
    root_export_revision: u64,
    table: DataTable,
    from_source: bool,
    reinterpret: Option<ReinterpretMeta>,
    edits: Option<BufferEdits>,
    meta_edited: bool,
    header_stripped: bool,
}

/// Axes whose contents must survive an export after edits have been folded into
/// a new backing store. Each history buffer owns one mask, shared by view steps.
#[derive(Debug, Clone)]
pub(crate) struct BufferEdits {
    pub rows: Vec<bool>,
    pub cols: Vec<ColumnEdit>,
}

/// Keep structural changes independent of cell lifetimes. Track a sole owner
/// exactly, without storing a potentially table-sized second grid of edits.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ColumnEdit {
    Clean,
    Value(usize),
    MultipleRows,
    Structural,
}

impl ColumnEdit {
    pub fn merge(&mut self, change: Self) {
        use ColumnEdit::*;
        *self = match (*self, change) {
            (Structural, _) | (_, Structural) => Structural,
            (Clean, other) | (other, Clean) => other,
            (Value(a), Value(b)) if a == b => Value(a),
            _ => MultipleRows,
        };
    }
}

pub(crate) enum BufferChange {
    Generated,
    Replace,
    Patch { edits: BufferEdits, inserted_cols: std::ops::Range<usize> },
}

impl HistoryFrame {
    fn shares_buffer(&self, other: &Option<Arc<HistoryBuffer>>) -> bool {
        match (&self.buffer, other) {
            (None, None) => true,
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            _ => false,
        }
    }

    fn hidden_after(&self, order: &[usize], step: u64) -> Arc<HashMap<usize, HiddenColumn>> {
        let previous = &self.spec.col_order;
        if previous == order {
            return Arc::clone(&self.hidden_columns);
        }

        let previous_set: HashSet<_> = previous.iter().copied().collect();
        let visible: HashSet<_> = order.iter().copied().collect();
        let mut seen_previous = HashSet::new();
        let mut seen_next = HashSet::new();
        let previous_shared = previous.iter().filter(|&&c| visible.contains(&c) && seen_previous.insert(c));
        let next_shared = order.iter().filter(|&&c| previous_set.contains(&c) && seen_next.insert(c));
        if !previous_shared.eq(next_shared) {
            return Arc::default();
        }

        let mut hidden = self.hidden_columns.as_ref().clone();
        hidden.retain(|column, _| !visible.contains(column));
        if previous_set.difference(&visible).next().is_some() {
            let old_order = Arc::<[usize]>::from(previous.as_slice());
            for (index, &column) in previous.iter().enumerate() {
                if !visible.contains(&column) {
                    hidden.entry(column).or_insert_with(|| HiddenColumn {
                        old_order: Arc::clone(&old_order), index, step,
                    });
                }
            }
        }
        Arc::new(hidden)
    }
}

/// Bounded undo/redo stack (up to 200 snapshots, caching `row_indices` for up to 16 frames).
#[derive(Debug, Clone)]
pub struct HistoryStack {
    frames: Vec<HistoryFrame>,
    pos: usize,
    current_view: TableView,
    next_id: u64,
    saved_export_revision: Option<u64>,
    saved_cell_edits: crate::table::CellEdits,
    saved_front_matter: Option<Arc<crate::table::FrontMatterOverride>>,
    saved_row_layout: Option<crate::table::RowLayout>,
    saved_removed_records: Arc<BTreeSet<u32>>,
    saved_extra_col_names: Vec<String>,
    saved_edit_buffer_id: u64,
    saved_edit_had_data_edits: bool,
    saved_edit_target: Option<(std::path::PathBuf, Option<u8>)>,
}

impl HistoryStack {
    /// Initializes a history stack with frame 0 set to `initial_view` and `initial_cursor`.
    pub fn new(initial_view: TableView, initial_cursor: (usize, usize)) -> Self {
        Self::new_with_extra(initial_view, initial_cursor, Vec::new())
    }

    pub(crate) fn new_with_extra(
        initial_view: TableView,
        initial_cursor: (usize, usize),
        extra_cols: Vec<ExtraColumn>,
    ) -> Self {
        let drilldown_depth = count_drilldowns(&initial_view.filter_rules);
        let frame0 = HistoryFrame {
            id: 0,
            export_revision: 0,
            label: "initial".to_string(),
            spec: TableViewSpec::from_view(&initial_view),
            cursor: initial_cursor,
            drilldown_depth,
            parent_id: None,
            drilldown_origin: (drilldown_depth > 0).then_some(0),
            cached_rows: Some(Arc::clone(&initial_view.row_indices)),
            extra_cols,
            row_layout: None,
            front_matter: None,
            cell_edits: Arc::default(),
            buffer: None,
            hidden_columns: Arc::default(),
        };
        let saved_extra_col_names: Vec<String> = frame0.extra_cols.iter().map(|c| c.name.clone()).collect();
        Self {
            frames: vec![frame0],
            pos: 0,
            current_view: initial_view,
            next_id: 1,
            saved_export_revision: Some(0),
            saved_cell_edits: Arc::default(),
            saved_front_matter: None,
            saved_row_layout: None,
            saved_removed_records: Arc::default(),
            saved_extra_col_names,
            saved_edit_buffer_id: 0,
            saved_edit_had_data_edits: false,
            saved_edit_target: None,
        }
    }

    /// Returns `(current_step_0based, total_steps_after_initial)` for descriptive undo/redo status.
    pub fn step_position(&self) -> (usize, usize) {
        (self.pos, self.frames.len().saturating_sub(1))
    }

    /// Returns the human-readable action label of the current history frame.
    pub fn current_label(&self) -> &str {
        &self.frames[self.pos].label
    }

    /// Returns the label of the next frame that [`Self::redo`] would re-apply, if any.
    pub fn redo_label(&self) -> Option<&str> {
        self.frames.get(self.pos + 1).map(|f| f.label.as_str())
    }

    /// Places hidden columns back at their previous positions until a visible reorder.
    pub(crate) fn restored_column_order(&self, selected: &[usize]) -> Vec<usize> {
        let hidden = &self.frames[self.pos].hidden_columns;
        let mut order = self.current_view.col_order.clone();
        let mut remembered: Vec<_> = selected.iter().filter_map(|&column| hidden.get(&column).map(|state| (column, state))).collect();
        // Restore newer removals first. Columns hidden together can anchor one another.
        remembered.sort_unstable_by_key(|(_, state)| std::cmp::Reverse((state.step, state.index)));
        for (column, state) in remembered {
            let before = &state.old_order;
            let position = before[state.index + 1..].iter()
                .find_map(|next| order.iter().position(|c| c == next))
                .or_else(|| {
                    before[..state.index].iter().rev()
                        .find_map(|previous| order.iter().rposition(|c| c == previous).map(|i| i + 1))
                })
                .unwrap_or(order.len());
            order.insert(position, column);
        }
        order.extend(selected.iter().copied().filter(|column| !hidden.contains_key(column)));
        order
    }

    /// Returns the active [`TableView`].
    pub fn current_view(&self) -> &TableView {
        &self.current_view
    }

    pub(crate) fn has_unsaved_export(&self) -> bool {
        Some(self.frames[self.pos].export_revision) != self.saved_export_revision
    }

    pub(crate) fn has_data_edits_on_current_frame(&self) -> bool {
        let frame = &self.frames[self.pos];
        !frame.cell_edits.is_empty()
            || frame.front_matter.is_some()
            || frame.row_layout.is_some_and(|l| l.edited)
            || !self.current_view.removed_records.is_empty()
            || !frame.extra_cols.is_empty()
            || self.has_edited_buffer()
    }

    /// True when the active frame is an unedited root view of a reinterpreted (or freshly opened)
    /// source with no same-buffer export mismatch, invalidated save checkpoint, or cross-buffer
    /// data-edit save gap.
    pub(crate) fn is_clean_root_interpretation(&self) -> bool {
        let frame = &self.frames[self.pos];
        let root_rev = frame.buffer.as_ref().map_or(0, |b| b.root_export_revision);
        if frame.export_revision != root_rev
            || self.has_data_edits_on_current_frame()
            || self.saved_in_different_buffer()
        {
            return false;
        }
        let Some(saved_rev) = self.saved_export_revision else {
            return false;
        };
        saved_rev == root_rev || self.current_buffer_id() != self.saved_edit_buffer_id
    }

    /// True when quitting (`:q`, `:qa`, `ZZ`, `Ctrl+C`) requires confirmation or an explicit save.
    /// Separates cleanly quittable unedited reinterpretation roots from exact target-export matches.
    pub(crate) fn has_unsaved_changes_for_quit(&self) -> bool {
        self.has_unsaved_export() && !self.is_clean_root_interpretation()
    }

    pub(crate) fn mark_export_saved(&mut self) {
        self.saved_export_revision = Some(self.frames[self.pos].export_revision);
    }

    pub(crate) fn current_buffer_id(&self) -> u64 {
        self.frames[self.pos].buffer.as_ref().map_or(0, |buffer| buffer.id)
    }

    pub(crate) fn current_interpretation_id(&self) -> u64 {
        self.frames[self.pos]
            .buffer
            .as_ref()
            .map_or(0, |buffer| buffer.interpretation_id)
    }

    pub(crate) fn current_reinterpret_meta(&self) -> Option<&ReinterpretMeta> {
        self.frames[self.pos]
            .buffer
            .as_ref()
            .and_then(|buffer| buffer.reinterpret.as_ref())
    }

    pub(crate) fn current_interpretation_root_table(&self) -> Option<DataTable> {
        let buffer = self.frames[self.pos].buffer.as_ref()?;
        if buffer.interpretation_id == 0 {
            return None;
        }
        // Locate the root buffer for this interpretation (either this buffer if unedited or
        // the earliest frame sharing `interpretation_id`).
        if buffer.from_source {
            return Some(buffer.table.buffer_snapshot());
        }
        let target_interp = buffer.interpretation_id;
        self.frames
            .iter()
            .find_map(|f| {
                let b = f.buffer.as_ref()?;
                (b.id == target_interp && b.from_source).then(|| b.table.buffer_snapshot())
            })
    }

    pub(crate) fn is_in_drilldown(&self) -> bool {
        self.frames[self.pos].drilldown_depth > 0
    }

    pub(crate) fn buffer_edits(&self) -> Option<(&BufferEdits, usize)> {
        let buffer = self.frames[self.pos].buffer.as_ref()?;
        Some((buffer.edits.as_ref()?, buffer.table.row_layout().data_start))
    }

    /// A forced partial overwrite can destroy the only structural checkpoint.
    /// Do not treat its cached layout as evidence that a later subset is safe.
    pub(crate) fn lost_structure_checkpoint(&self) -> bool {
        self.saved_export_revision.is_none()
            && (self.saved_row_layout.is_some_and(|layout| layout.edited)
                || self.saved_front_matter.is_some()
                || self.saved_edit_had_data_edits)
    }

    fn saved_current_buffer(&self) -> bool {
        self.current_buffer_id() == self.saved_edit_buffer_id && self.saved_export_revision.is_some()
    }

    /// Undo may bring back a record explicitly excluded from the saved
    /// layout. Compare source positions, since a role change shifts row IDs.
    pub(crate) fn restored_records(&self, table: &DataTable) -> impl Iterator<Item = usize> + '_ {
        let start = table.row_layout().data_start;
        let removed = &self.current_view.removed_records;
        let saved = self.saved_row_layout.filter(|_| {
            self.saved_current_buffer() && !Arc::ptr_eq(removed, &self.saved_removed_records)
        });
        let mask = self.buffer_edits();
        saved.into_iter().flat_map(move |layout| {
            self.saved_removed_records.iter().filter_map(move |&row| {
                let record = layout.data_start + row as usize;
                let current = u32::try_from(record.checked_sub(start)?).ok()?;
                if removed.contains(&current) {
                    return None;
                }
                let rebuilt = mask.is_some_and(|(edits, offset)| {
                    record.checked_sub(offset).and_then(|r| edits.rows.get(r)) == Some(&true)
                });
                (layout.edited || rebuilt).then_some(record)
            })
        })
    }

    /// All view frames of a rebuilt buffer share the same immutable edit mask.
    /// Saving covers that mask without mutating it for earlier undo frames.
    pub(crate) fn pending_buffer_edits(&self) -> Option<(&BufferEdits, usize)> {
        if self.saved_current_buffer() {
            return None;
        }
        self.buffer_edits()
    }

    /// True when the active frame belongs to a different underlying row buffer than a
    /// completed save whose edits cannot be mapped into the current buffer by sparse
    /// coordinates.
    pub(crate) fn saved_in_different_buffer(&self) -> bool {
        let cur = self.current_buffer_id();
        if cur == self.saved_edit_buffer_id {
            return false;
        }
        let cur_is_generated = self.frames[self.pos]
            .buffer
            .as_ref()
            .is_some_and(|b| !b.from_source && b.edits.is_none());
        if cur_is_generated {
            return false;
        }
        self.saved_edit_had_data_edits
            || !self.saved_cell_edits.is_empty()
            || self.saved_front_matter.is_some()
            || self.saved_row_layout.is_some_and(|l| l.edited)
            || !self.saved_removed_records.is_empty()
            || !self.saved_extra_col_names.is_empty()
    }

    /// Current edits and cells restored to their import value since the last complete save.
    pub(crate) fn cells_required_for_save(&self, table: &DataTable) -> impl Iterator<Item = (usize, usize)> + '_ {
        let layout = table.row_layout();
        let extra_cols = table.extra_col_count();
        let frame = &self.frames[self.pos];
        let current = &frame.cell_edits;
        let same_buffer = self.current_buffer_id() == self.saved_edit_buffer_id;
        current.iter().flat_map(|(&row, cols)| cols.iter().map(move |(col, _)| (row, *col)))
            .chain(self.saved_cell_edits.iter()
                .filter(move |_| same_buffer)
                .flat_map(move |(&row, cols)| {
                    let current_row = current.get(&row);
                    cols.iter().filter_map(move |(col, _)| {
                        (!current_row.is_some_and(|values| values.binary_search_by_key(col, |(c, _)| *c).is_ok()))
                            .then_some((row, *col))
                    })
                }))
            // A restored cell may now be part of the metadata or a wider former
            // header. Those records are exported by the preamble writer.
            .filter(move |&(record, col)| layout.contains_data_cell(record, col, extra_cols))
    }

    pub(crate) fn mark_file_saved(&mut self, table: &DataTable, path: &std::path::Path, delimiter: Option<u8>) {
        let had_data_edits = self.has_data_edits_on_current_frame();
        let frame = &self.frames[self.pos];
        self.saved_edit_target = Some((path.to_path_buf(), delimiter));
        self.saved_cell_edits = frame.cell_edits.clone();
        self.saved_front_matter = frame.front_matter.clone();
        self.saved_row_layout = Some(table.row_layout());
        self.saved_removed_records = Arc::clone(&self.current_view.removed_records);
        self.saved_extra_col_names = frame.extra_cols.iter().map(|c| c.name.clone()).collect();
        self.saved_edit_buffer_id = self.current_buffer_id();
        self.saved_edit_had_data_edits = had_data_edits;
        self.mark_export_saved();
    }

    pub(crate) fn front_matter_dirty(&self, table: &DataTable) -> FrontMatterDirty {
        let mut dirty = FrontMatterDirty::default();
        let frame = &self.frames[self.pos];
        let same_buffer = self.current_buffer_id() == self.saved_edit_buffer_id;

        // Never compare source offsets from unrelated backing stores. A new
        // patch carries previous obligations and starts its own source layout.
        let baseline = if same_buffer {
            self.saved_row_layout
        } else {
            frame.buffer.as_ref().map(|buffer| buffer.table.row_layout())
        };
        if table.has_source_record_layout() && let Some(before) = baseline {
            let now = table.row_layout();
            dirty.meta_dirty = now.metadata_count() != before.metadata_count();
            dirty.header_stripped = now.has_header != before.has_header;
            if now.data_start < before.data_start {
                dirty.new_data = now.data_start..before.data_start;
            }
            // Appending a computed column can pad a ragged source header
            // with synthetic names. Only its declared fields changed role.
            if (dirty.meta_dirty || dirty.header_stripped) && table.headers().is_some()
                && let Some(headers) = table.base_headers_unmodified()
            {
                dirty.edited_header_cols.extend(0..headers.len());
            }
        }

        if same_buffer {
            let cur_meta = frame.front_matter.as_ref().and_then(|fm| fm.meta_lines.as_deref());
            let saved_meta = self
                .saved_front_matter
                .as_ref()
                .and_then(|fm| fm.meta_lines.as_deref());
            if cur_meta != saved_meta {
                dirty.meta_dirty = true;
            }

            let cur_hdrs = match frame.front_matter.as_ref().and_then(|fm| fm.headers.as_ref()) {
                Some(opt) => opt.as_deref(),
                None => table.base_headers_unmodified(),
            };
            let saved_hdrs = match self
                .saved_front_matter
                .as_ref()
                .and_then(|fm| fm.headers.as_ref())
            {
                Some(opt) => opt.as_deref(),
                None => table.base_headers_unmodified(),
            };
            match (cur_hdrs, saved_hdrs) {
                (Some(c), Some(s)) => {
                    let max_len = c.len().max(s.len());
                    for col in 0..max_len {
                        if c.get(col) != s.get(col) {
                            dirty.edited_header_cols.insert(col);
                        }
                    }
                }
                (None, None) => {}
                _ => {
                    dirty.header_stripped = true;
                    if let Some(restored) = cur_hdrs {
                        dirty.edited_header_cols.extend(0..restored.len());
                    }
                }
            }
            let base = table.base_num_cols();
            let renamed_extra = frame
                .front_matter
                .as_ref()
                .map(|fm| &fm.renamed_extra_cols);
            for (idx, extra) in frame.extra_cols.iter().enumerate() {
                let col = base + idx;
                let changed_since_save = match self.saved_extra_col_names.get(idx) {
                    Some(saved) => saved != &extra.name,
                    None => renamed_extra.is_some_and(|set| set.contains(&col)),
                };
                if changed_since_save {
                    dirty.edited_header_cols.insert(col);
                }
            }
        } else {
            if frame.buffer.as_ref().is_some_and(|b| b.meta_edited)
                || frame
                    .front_matter
                    .as_ref()
                    .is_some_and(|fm| fm.meta_lines.is_some())
            {
                dirty.meta_dirty = true;
            }
            if frame.buffer.as_ref().is_some_and(|b| b.header_stripped) {
                dirty.header_stripped = true;
            }
            if let Some(fm) = frame.front_matter.as_ref() {
                if let Some(hdr_override) = fm.headers.as_ref() {
                    match (hdr_override.as_deref(), table.base_headers_unmodified()) {
                        (Some(c), Some(s)) => {
                            let max_len = c.len().max(s.len());
                            for col in 0..max_len {
                                if c.get(col) != s.get(col) {
                                    dirty.edited_header_cols.insert(col);
                                }
                            }
                        }
                        (None, None) => {}
                        _ => dirty.header_stripped = true,
                    }
                }
                for &col in &fm.renamed_extra_cols {
                    if col < table.num_cols() {
                        dirty.edited_header_cols.insert(col);
                    }
                }
            }
        }
        dirty
    }

    pub(crate) fn is_saved_edit_target(&self, path: &std::path::Path) -> bool {
        self.saved_edit_target().is_some_and(|saved| crate::writer::is_same_path(saved, path))
    }

    pub(crate) fn saved_edit_target(&self) -> Option<&std::path::Path> {
        self.saved_edit_target.as_ref().map(|(path, _)| path.as_path())
    }

    pub(crate) fn saved_edit_delimiter(&self) -> Option<u8> {
        self.saved_edit_target.as_ref().and_then(|(_, delim)| *delim)
    }

    /// The exported copy now owns its path. Keep the source buffer's in-memory checkpoint.
    pub(crate) fn detach_export_path(&mut self) {
        self.saved_edit_target = None;
    }

    pub(crate) fn invalidate_export_revision(&mut self) {
        self.saved_export_revision = None;
    }

    pub(crate) fn invalidate_file_save(&mut self) {
        self.invalidate_export_revision();
        self.detach_export_path();
    }

    /// Returns the cursor position recorded for the active history frame.
    pub fn current_cursor(&self) -> (usize, usize) {
        self.frames[self.pos].cursor
    }

    /// Updates the cursor stored on the active history frame (without pushing a snapshot).
    pub fn set_current_cursor(&mut self, cursor: (usize, usize)) {
        self.frames[self.pos].cursor = cursor;
    }

    /// Mutates `bookmarked_rows` in place on the current view and active history frame
    /// without pushing a new undo snapshot.
    pub fn update_bookmarks(&mut self, f: impl FnOnce(&mut BTreeSet<u32>)) {
        f(&mut self.current_view.bookmarked_rows);
        self.frames[self.pos].spec.bookmarked_rows = self.current_view.bookmarked_rows.clone();
    }

    /// Returns the current drill-down nesting depth.
    pub fn drilldown_depth(&self) -> usize {
        self.frames[self.pos].drilldown_depth
    }

    /// Anchor a report's return target to this particular drill-down, not to
    /// a depth that can be reused after undo or clearing a filter.
    pub(crate) fn drilldown_origin(&self) -> Option<u64> {
        self.frames[self.pos].drilldown_origin
    }

    pub(crate) fn current_parent_id(&self) -> Option<u64> {
        self.frames[self.pos].parent_id
    }

    pub(crate) fn restore_drilldown_meta(
        &mut self,
        parent_id: Option<u64>,
        drilldown_origin: Option<u64>,
    ) {
        let frame = &mut self.frames[self.pos];
        frame.parent_id = parent_id;
        frame.drilldown_origin = drilldown_origin;
    }

    /// Pushes a new view snapshot with no extra columns, truncating any redo tail and enforcing the 200/16 bounds.
    pub fn push(&mut self, view: TableView, cursor: (usize, usize)) {
        let label = infer_view_transition_label(&self.current_view, &view);
        self.push_with_extra_labeled(view, cursor, Vec::new(), label);
    }

    /// Pushes a new view snapshot with an explicit descriptive undo/redo label.
    pub fn push_labeled(
        &mut self,
        view: TableView,
        cursor: (usize, usize),
        label: impl Into<String>,
    ) {
        self.push_with_extra_labeled(view, cursor, Vec::new(), label.into());
    }

    /// Pushes a new view snapshot along with a snapshot of appended extra columns,
    /// truncating any redo tail and enforcing the 200/16 bounds.
    pub fn push_with_extra(
        &mut self,
        view: TableView,
        cursor: (usize, usize),
        extra_cols: Vec<ExtraColumn>,
    ) {
        let label = infer_view_transition_label(&self.current_view, &view);
        self.push_with_extra_labeled(view, cursor, extra_cols, label);
    }

    /// Pushes a new view snapshot with extra columns and an explicit descriptive undo/redo label.
    pub fn push_with_extra_labeled(
        &mut self,
        view: TableView,
        cursor: (usize, usize),
        extra_cols: Vec<ExtraColumn>,
        label: String,
    ) {
        let current = &self.frames[self.pos];
        self.push_snapshot(
            view,
            cursor,
            extra_cols,
            label,
            current.row_layout,
            current.front_matter.clone(),
            current.cell_edits.clone(),
            None,
        );
    }

    pub(crate) fn push_table_view(
        &mut self, view: TableView, cursor: (usize, usize), table: &DataTable, label: Option<String>,
    ) {
        let label = label.unwrap_or_else(|| infer_view_transition_label(&self.current_view, &view));
        let current = &self.frames[self.pos];
        self.push_snapshot(
            view, cursor, table.snapshot_extra_columns(), label, current.row_layout,
            current.front_matter.clone(), current.cell_edits.clone(), Some(table),
        );
    }

    pub(crate) fn push_cell_edits(
        &mut self,
        view: TableView,
        cursor: (usize, usize),
        table: &DataTable,
        label: String,
    ) {
        self.push_snapshot(
            view,
            cursor,
            table.snapshot_extra_columns(),
            label,
            self.frames[self.pos].row_layout,
            self.frames[self.pos].front_matter.clone(),
            table.snapshot_cell_edits(),
            None,
        );
    }

    pub(crate) fn push_front_matter(
        &mut self,
        view: TableView,
        cursor: (usize, usize),
        table: &DataTable,
        label: String,
    ) {
        self.push_snapshot(
            view,
            cursor,
            table.snapshot_extra_columns(),
            label,
            self.frames[self.pos].row_layout,
            table.snapshot_front_matter(),
            table.snapshot_cell_edits(),
            None,
        );
    }

    pub(crate) fn push_row_layout(
        &mut self,
        view: TableView,
        cursor: (usize, usize),
        before: crate::table::RowLayout,
        after: &DataTable,
        label: String,
    ) {
        // Before the first reclassification all frames use the original import layout.
        if self.frames[self.pos].row_layout.is_none() {
            // Initial histories are built from a view, before a table layout
            // is needed. Capture it once, independently of frame eviction.
            if self.saved_row_layout.is_none() && self.current_buffer_id() == self.saved_edit_buffer_id {
                self.saved_row_layout = Some(before);
            }
            let current = self.frames[self.pos].buffer.clone();
            for frame in self.frames[..=self.pos].iter_mut().rev()
                .take_while(|frame| frame.shares_buffer(&current))
            {
                frame.row_layout = Some(before);
            }
        }
        let edits = self.frames[self.pos].cell_edits.clone();
        self.push_snapshot(
            view, cursor, Vec::new(), label, Some(after.row_layout()),
            after.snapshot_front_matter(), edits, None,
        );
    }

    /// Records a replacement table while sharing its data with subsequent view frames.
    pub(crate) fn push_replacement_buffer(
        &mut self,
        view: TableView,
        cursor: (usize, usize),
        before: &DataTable,
        after: &DataTable,
        change: BufferChange,
        label: String,
    ) {
        if self.frames[self.pos].buffer.is_none() {
            let mut original_table = before.buffer_snapshot();
            original_table.set_front_matter(None);
            let original = Arc::new(HistoryBuffer {
                id: 0,
                interpretation_id: 0,
                root_export_revision: 0,
                table: original_table,
                from_source: true,
                reinterpret: None,
                edits: None,
                meta_edited: false,
                header_stripped: false,
            });
            for frame in &mut self.frames[..=self.pos] {
                frame.buffer = Some(Arc::clone(&original));
            }
        }
        let parent_interpretation_id = self.current_interpretation_id();
        let parent_reinterpret = self.current_reinterpret_meta().cloned();
        let prev_fm_dirty = self.front_matter_dirty(before);
        let prev_meta_edited = before.has_edited_meta()
            || prev_fm_dirty.meta_dirty
            || self.frames[self.pos]
                .buffer
                .as_ref()
                .is_some_and(|b| b.meta_edited);
        let prev_header_stripped = prev_fm_dirty.header_stripped
            || self.frames[self.pos]
                .buffer
                .as_ref()
                .is_some_and(|b| b.header_stripped);
        let (edits, hidden_columns) = match change {
            BufferChange::Generated => (None, Arc::default()),
            BufferChange::Replace => (Some(BufferEdits {
                rows: vec![true; after.num_rows()],
                cols: vec![ColumnEdit::Structural; after.num_cols()],
            }), Arc::default()),
            BufferChange::Patch { edits, inserted_cols } => {
                let previous = &self.frames[self.pos].hidden_columns;
                let hidden = if inserted_cols.is_empty() {
                    Arc::clone(previous)
                } else {
                    let shift = |col| col + if col >= inserted_cols.start { inserted_cols.len() } else { 0 };
                    Arc::new(previous.iter().map(|(&col, state)| {
                        (shift(col), HiddenColumn {
                            old_order: state.old_order.iter().copied().map(shift).collect(),
                            index: state.index,
                            step: state.step,
                        })
                    }).collect())
                };
                (Some(edits), hidden)
            }
        };
        self.push_snapshot(
            view,
            cursor,
            after.snapshot_extra_columns(),
            label,
            Some(after.row_layout()),
            after.snapshot_front_matter(),
            after.snapshot_cell_edits(),
            None,
        );
        let frame = &mut self.frames[self.pos];
        frame.buffer = Some(Arc::new(HistoryBuffer {
            id: frame.id,
            interpretation_id: parent_interpretation_id,
            root_export_revision: u64::MAX,
            table: after.buffer_snapshot(),
            from_source: false,
            reinterpret: parent_reinterpret,
            edits,
            meta_edited: prev_meta_edited,
            header_stripped: prev_header_stripped,
        }));
        frame.export_revision = frame.id;
        frame.hidden_columns = hidden_columns;
    }

    /// Records a source reinterpretation (`:set ft=...`) as a dedicated clean source buffer
    /// (distinct from `Replace`/`Generated` edits), backfilling the original buffer on frame 0..=pos
    /// so undo/redo restores both the table and its interpretation metadata cleanly.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn push_reinterpretation_buffer(
        &mut self,
        view: TableView,
        cursor: (usize, usize),
        before: &DataTable,
        before_meta: ReinterpretMeta,
        after: &DataTable,
        after_meta: ReinterpretMeta,
        label: String,
    ) {
        if let Some(existing) = self.frames[self.pos].buffer.as_ref() {
            if existing.reinterpret.is_none() {
                let target_id = existing.id;
                let updated = Arc::new(HistoryBuffer {
                    id: existing.id,
                    interpretation_id: existing.interpretation_id,
                    root_export_revision: existing.root_export_revision,
                    table: existing.table.buffer_snapshot(),
                    from_source: existing.from_source,
                    reinterpret: Some(before_meta),
                    edits: None,
                    meta_edited: existing.meta_edited,
                    header_stripped: existing.header_stripped,
                });
                for frame in &mut self.frames[..=self.pos] {
                    if frame.buffer.as_ref().is_some_and(|b| b.id == target_id) {
                        frame.buffer = Some(Arc::clone(&updated));
                    }
                }
            }
        } else {
            let mut original_table = before.buffer_snapshot();
            original_table.set_front_matter(None);
            let original = Arc::new(HistoryBuffer {
                id: 0,
                interpretation_id: 0,
                root_export_revision: 0,
                table: original_table,
                from_source: true,
                reinterpret: Some(before_meta),
                edits: None,
                meta_edited: false,
                header_stripped: false,
            });
            for frame in &mut self.frames[..=self.pos] {
                frame.buffer = Some(Arc::clone(&original));
            }
        }
        self.push_snapshot(
            view,
            cursor,
            Vec::new(),
            label,
            Some(after.row_layout()),
            None,
            Arc::default(),
            None,
        );
        let frame = &mut self.frames[self.pos];
        frame.buffer = Some(Arc::new(HistoryBuffer {
            id: frame.id,
            interpretation_id: frame.id,
            root_export_revision: frame.id,
            table: after.buffer_snapshot(),
            from_source: true,
            reinterpret: Some(after_meta),
            edits: None,
            meta_edited: false,
            header_stripped: false,
        }));
        frame.export_revision = frame.id;
        frame.hidden_columns = Arc::default();
    }

    /// Updates the interpretation provenance stored on the active source buffer (and every
    /// buffer in the stack sharing its `interpretation_id`, grouped by buffer ID so
    /// `shares_buffer` / `Arc::ptr_eq` invariants stay intact) without pushing a new frame
    /// or truncating redo.
    pub(crate) fn update_current_reinterpret_meta(&mut self, meta: ReinterpretMeta) {
        let Some(existing) = self.frames[self.pos].buffer.as_ref() else {
            return;
        };
        if !existing.from_source || existing.edits.is_some() {
            return;
        }
        let target_interp = existing.interpretation_id;
        let mut replacements: HashMap<u64, Arc<HistoryBuffer>> = HashMap::new();
        for frame in &mut self.frames {
            let Some(buf) = frame.buffer.as_ref() else {
                continue;
            };
            if buf.interpretation_id != target_interp {
                continue;
            }
            let updated = replacements
                .entry(buf.id)
                .or_insert_with(|| {
                    Arc::new(HistoryBuffer {
                        id: buf.id,
                        interpretation_id: buf.interpretation_id,
                        root_export_revision: buf.root_export_revision,
                        table: buf.table.buffer_snapshot(),
                        from_source: buf.from_source,
                        reinterpret: Some(meta.clone()),
                        edits: buf.edits.clone(),
                        meta_edited: buf.meta_edited,
                        header_stripped: buf.header_stripped,
                    })
                });
            frame.buffer = Some(Arc::clone(updated));
        }
    }

    pub(crate) fn has_edited_buffer(&self) -> bool {
        self.frames[self.pos].buffer.as_ref().is_some_and(|buffer| !buffer.from_source)
    }

    /// Marked rows start their own drill-down stack. Inside gm only the
    /// contiguous suffix belongs to this visit; outside gm skip completed visits.
    fn drilldown_frames(&self, end: usize, marked: bool) -> impl Iterator<Item = (usize, &HistoryFrame)> {
        self.frames[..end]
            .iter()
            .enumerate()
            .rev()
            .take_while(move |(_, frame)| !marked || frame.spec.marked_parent.is_some())
            .filter(move |(_, frame)| frame.spec.marked_parent.is_some() == marked)
    }

    fn drilldown_parent_index(&self) -> Option<usize> {
        let current = &self.frames[self.pos];
        let marked = current.spec.marked_parent.is_some();
        let mut fallback = None;
        for (index, frame) in self.drilldown_frames(self.pos, marked) {
            if Some(frame.id) == current.parent_id {
                return Some(index);
            }
            if fallback.is_none() && frame.drilldown_depth < current.drilldown_depth {
                fallback = Some(index);
            }
        }
        fallback
    }

    #[allow(clippy::too_many_arguments)]
    fn push_snapshot(
        &mut self,
        view: TableView,
        cursor: (usize, usize),
        extra_cols: Vec<ExtraColumn>,
        label: String,
        row_layout: Option<crate::table::RowLayout>,
        front_matter: Option<Arc<crate::table::FrontMatterOverride>>,
        cell_edits: crate::table::CellEdits,
        view_table: Option<&DataTable>,
    ) {
        self.frames.truncate(self.pos + 1);
        let prev = &self.frames[self.pos];
        let new_depth = count_drilldowns(&view.filter_rules);
        // F can edit or remove an outer condition while keeping an inner
        // drill-down. Only an unchanged prefix identifies the old report.
        let continued = new_depth.min(prev.drilldown_depth);
        // A cut can rewrite $2 to $1 while preserving the physical field.
        // Accept only the exact rewrite, and only for a view on the same table.
        let same_rules = |frame: &HistoryFrame, depth| {
            active_drilldowns(&view.filter_rules).take(depth)
                .zip(active_drilldowns(&frame.spec.filter_rules)).all(|(new, old)| {
                    old == new || (frame.spec.col_order != view.col_order
                        && frame.shares_buffer(&prev.buffer)
                        && view_table.is_some_and(|table| rewrite_positional_refs(
                            &old.expr, table, &frame.spec.col_order, &view.col_order,
                        ).is_ok_and(|expr| expr == new.expr)))
                })
        };
        let same_prefix = same_rules(prev, continued);
        let (parent_id, drilldown_origin) = if !same_prefix {
            (None, None)
        } else if new_depth > prev.drilldown_depth {
            (Some(prev.id), Some(self.next_id))
        } else if new_depth == 0 {
            (None, None)
        } else if new_depth == prev.drilldown_depth {
            (prev.parent_id, prev.drilldown_origin)
        } else {
            let marked = view.marked_parent.is_some();
            let parent_id = self.drilldown_frames(self.pos + 1, marked)
                .find(|(_, f)| f.drilldown_depth < new_depth)
                .map(|(_, f)| f.id);
            let origin = self.drilldown_frames(self.pos + 1, marked)
                .find(|(_, f)| f.drilldown_depth == new_depth)
                .filter(|(_, f)| same_rules(f, new_depth))
                .and_then(|(_, f)| f.drilldown_origin);
            (parent_id, origin)
        };

        // Presentation-only edits inherit the export revision. Row storage is shared by
        // those edits, so comparing its identity avoids scanning a large view on each push.
        let same_export = prev.row_layout == row_layout
            && prev.front_matter == front_matter
            && Arc::ptr_eq(&prev.cell_edits, &cell_edits)
            && Arc::ptr_eq(&self.current_view.row_indices, &view.row_indices)
            && self.current_view.col_order == view.col_order
            && self.current_view.transposed == view.transposed
            && prev.extra_cols.len() == extra_cols.len()
            && prev.extra_cols.iter().zip(&extra_cols).all(|(old, new)| {
                old.name == new.name && old.values.ptr_eq(&new.values)
            });
        let frame = HistoryFrame {
            id: self.next_id,
            export_revision: if same_export { prev.export_revision } else { self.next_id },
            label,
            spec: TableViewSpec::from_view(&view),
            cursor,
            drilldown_depth: new_depth,
            parent_id,
            drilldown_origin,
            cached_rows: Some(Arc::clone(&view.row_indices)),
            extra_cols,
            row_layout,
            front_matter,
            cell_edits,
            buffer: prev.buffer.clone(),
            hidden_columns: prev.hidden_after(&view.col_order, self.next_id),
        };
        self.next_id += 1;
        self.push_frame(frame, view);
    }

    fn push_frame(&mut self, frame: HistoryFrame, view: TableView) {
        self.frames.push(frame);
        if self.frames.len() > MAX_HISTORY_FRAMES {
            self.frames.remove(0);
        }
        self.pos = self.frames.len() - 1;
        self.current_view = view;
        self.evict_row_cache();
    }

    /// Steps backward one snapshot, restoring extra columns and recomputing `row_indices` on demand if outside the 16-frame cache.
    pub fn undo(&mut self, table: &mut DataTable) -> bool {
        if !self.can_undo() {
            return false;
        }
        self.move_to(self.pos - 1, table)
    }

    /// Steps forward one snapshot, restoring extra columns and recomputing `row_indices` on demand if outside the 16-frame cache.
    pub fn redo(&mut self, table: &mut DataTable) -> bool {
        if !self.can_redo() {
            return false;
        }
        self.move_to(self.pos + 1, table)
    }

    fn move_to(&mut self, target: usize, table: &mut DataTable) -> bool {
        let prev_extra = table.snapshot_extra_columns();
        let prev_edits = table.snapshot_cell_edits();
        let prev_front_matter = table.snapshot_front_matter();
        let before = table.row_layout();
        let replaced = if self.frames[self.pos].shares_buffer(&self.frames[target].buffer) {
            None
        } else if let Some(buffer) = &self.frames[target].buffer {
            Some(std::mem::replace(table, buffer.table.buffer_snapshot()))
        } else {
            return false;
        };
        if let Some(layout) = self.frames[target].row_layout {
            table.restore_row_layout(layout);
        }
        table.set_front_matter(self.frames[target].front_matter.clone());
        table.restore_cell_edits(self.frames[target].cell_edits.clone());
        table.restore_extra_columns(&self.frames[target].extra_cols);
        let view = self.materialize_frame(target, Some(table));
        let Some(mut view) = view else {
            if let Some(previous) = replaced {
                *table = previous;
            } else {
                table.restore_row_layout(before);
                table.set_front_matter(prev_front_matter);
                table.restore_cell_edits(prev_edits);
                table.restore_extra_columns(&prev_extra);
            }
            return false;
        };
        // Bookmarks are live annotations on physical rows. Filters, sorting and dd
        // change membership, not those identities. A replacement buffer or new
        // row layout instead needs its own mapped snapshot.
        if replaced.is_none() && before == table.row_layout() {
            view.bookmarked_rows = std::mem::take(&mut self.current_view.bookmarked_rows);
            self.frames[target].spec.bookmarked_rows.clone_from(&view.bookmarked_rows);
        }
        self.pos = target;
        self.current_view = view;
        self.evict_row_cache();
        true
    }

    pub fn can_undo(&self) -> bool {
        self.pos > 0
    }

    pub fn can_redo(&self) -> bool {
        self.pos + 1 < self.frames.len()
    }

    /// Formats the active drill-down trail as `"root › expr1 › expr2"`.
    pub fn breadcrumbs(&self, root_label: &str) -> String {
        let mut out = root_label.to_string();
        for rule in &self.current_view.filter_rules {
            if rule.enabled && rule.is_drilldown {
                out.push_str(" › ");
                out.push_str(&rule.expr);
            }
        }
        out
    }

    /// Returns `true` when the active drill-down layer can be cleanly popped back to its parent
    /// frame without discarding any subsequent sort, cut, row-hide, or unpack edits.
    pub fn can_cleanly_pop_drilldown(&self) -> bool {
        let current = &self.frames[self.pos];
        if current.drilldown_depth == 0 {
            return false;
        }
        let Some(p_idx) = self.drilldown_parent_index() else {
            return false;
        };
        let parent = &self.frames[p_idx];
        let mut expected_rules = current.spec.filter_rules.clone();
        let mut expected_bindings = current.spec.suspended_filters.clone();
        if let Some(last_enabled_idx) = expected_rules.iter().rposition(|r| r.enabled) {
            if !expected_rules[last_enabled_idx].is_drilldown {
                return false;
            }
            expected_rules.remove(last_enabled_idx);
            expected_bindings.remove_rule(last_enabled_idx);
        } else {
            return false;
        }
        current.parent_id == Some(parent.id)
            && parent.shares_buffer(&current.buffer)
            && parent.row_layout == current.row_layout
            && parent.front_matter == current.front_matter
            && Arc::ptr_eq(&parent.cell_edits, &current.cell_edits)
            && parent.hidden_columns == current.hidden_columns
            && parent.spec.filter_rules == expected_rules
            && parent.spec.suspended_filters == expected_bindings
            && parent.spec.sort_spec == current.spec.sort_spec
            && parent.spec.col_order == current.spec.col_order
            && (Arc::ptr_eq(&parent.spec.base_row_indices, &current.spec.base_row_indices)
                || parent.spec.base_row_indices == current.spec.base_row_indices)
            && parent.spec.has_manual_row_hides == current.spec.has_manual_row_hides
            && parent.spec.removed_records == current.spec.removed_records
            && parent.spec.cli_prefix_ops == current.spec.cli_prefix_ops
            && parent.spec.prefix_col_order == current.spec.prefix_col_order
            && parent.spec.cli_replay_gap == current.spec.cli_replay_gap
            // Re-submitting a rule can reload its list without changing its text.
            && parent.spec.filter_rules.iter().filter(|r| r.enabled).all(|rule| {
                crate::expr::same_filter_lists(&rule.expr, &parent.spec.file_list_snapshots,
                    &current.spec.file_list_snapshots)
            })
            && parent.spec.pinned_cols == current.spec.pinned_cols
            && parent.spec.transposed_pinned_cols == current.spec.transposed_pinned_cols
            && parent.spec.transposed == current.spec.transposed
            && parent.spec.wrap == current.spec.wrap
            && parent.spec.marked_parent == current.spec.marked_parent
            && parent.extra_cols.len() == current.extra_cols.len()
            && parent.extra_cols.iter().zip(&current.extra_cols).all(|(a, b)| {
                a.name == b.name && a.kind == b.kind && a.origin == b.origin
                    && a.values.ptr_eq(&b.values)
            })
    }

    /// Pops the current drill-down layer (restoring the pre-drilldown parent view) as a
    /// reversible history step when cached or trivially materializable.
    pub fn pop_drilldown(&mut self) -> bool {
        self.pop_drilldown_inner(None)
    }

    /// Pops the current drill-down layer, restoring extra columns and recomputing the parent view
    /// via `table` if evicted from the 16-frame cache.
    pub fn pop_drilldown_with_table(&mut self, table: &mut DataTable) -> bool {
        self.pop_drilldown_inner(Some(table))
    }

    fn pop_drilldown_inner(&mut self, mut table: Option<&mut DataTable>) -> bool {
        let current = &self.frames[self.pos];
        if current.drilldown_depth == 0 {
            return false;
        }

        let Some(p_idx) = self.drilldown_parent_index() else {
            return false;
        };

        let row_layout = self.frames[p_idx].row_layout;
        if row_layout != current.row_layout
            || self.frames[p_idx].front_matter != current.front_matter
            || self.frames[p_idx].spec.marked_parent != current.spec.marked_parent
            || !self.frames[p_idx].shares_buffer(&current.buffer)
            || !Arc::ptr_eq(&self.frames[p_idx].cell_edits, &current.cell_edits)
        {
            return false;
        }
        let parent_extra = self.frames[p_idx].extra_cols.clone();
        let prev_extra = table.as_deref().map(DataTable::snapshot_extra_columns);
        if let Some(t) = table.as_deref_mut() {
            t.restore_extra_columns(&parent_extra);
        }

        let Some(mut parent_view) = self.materialize_frame(p_idx, table.as_deref()) else {
            if let (Some(t), Some(prev)) = (table, prev_extra) {
                t.restore_extra_columns(&prev);
            }
            return false;
        };
        // Marks belong to records and do not affect the saved export revision.
        parent_view.bookmarked_rows.clone_from(&self.current_view.bookmarked_rows);
        let parent_cursor = self.frames[p_idx].cursor;
        let parent_depth = self.frames[p_idx].drilldown_depth;
        let parent_pid = self.frames[p_idx].parent_id;
        let parent_origin = self.frames[p_idx].drilldown_origin;
        let export_revision = self.frames[p_idx].export_revision;

        self.frames.truncate(self.pos + 1);
        let restored = HistoryFrame {
            id: self.next_id,
            export_revision,
            label: "pop drill-down".to_string(),
            spec: TableViewSpec::from_view(&parent_view),
            cursor: parent_cursor,
            drilldown_depth: parent_depth,
            parent_id: parent_pid,
            drilldown_origin: parent_origin,
            cached_rows: Some(Arc::clone(&parent_view.row_indices)),
            extra_cols: parent_extra,
            row_layout,
            front_matter: self.frames[p_idx].front_matter.clone(),
            cell_edits: self.frames[p_idx].cell_edits.clone(),
            buffer: self.frames[p_idx].buffer.clone(),
            hidden_columns: Arc::clone(&self.frames[p_idx].hidden_columns),
        };
        self.next_id += 1;
        self.push_frame(restored, parent_view);
        true
    }

    fn materialize_frame(&mut self, idx: usize, table: Option<&DataTable>) -> Option<TableView> {
        let frame = &self.frames[idx];
        if let Some(rows) = &frame.cached_rows {
            return Some(frame.spec.to_view(Arc::clone(rows)));
        }
        if !frame.spec.has_active_row_ops() {
            let rows = Arc::clone(&frame.spec.base_row_indices);
            self.frames[idx].cached_rows = Some(Arc::clone(&rows));
            return Some(self.frames[idx].spec.to_view(rows));
        }
        let table = table?;
        let mut view = frame.spec.to_view(Arc::clone(&frame.spec.base_row_indices));
        if view.recompute(table).is_err() {
            return None;
        }
        self.frames[idx].cached_rows = Some(Arc::clone(&view.row_indices));
        Some(view)
    }

    fn evict_row_cache(&mut self) {
        let cached_count = self
            .frames
            .iter()
            .filter(|f| f.cached_rows.is_some())
            .count();
        if cached_count <= MAX_CACHED_ROW_FRAMES {
            return;
        }

        let mut indices: Vec<usize> = self
            .frames
            .iter()
            .enumerate()
            .filter_map(|(i, f)| f.cached_rows.as_ref().map(|_| i))
            .collect();
        // Keep the current frame and its closest neighbors cached.
        indices.sort_by_key(|&i| (i.abs_diff(self.pos), i));
        for &evict_idx in indices.iter().skip(MAX_CACHED_ROW_FRAMES) {
            self.frames[evict_idx].cached_rows = None;
        }
    }
}

fn infer_view_transition_label(prev: &TableView, next: &TableView) -> String {
    if next.transposed != prev.transposed {
        return if next.transposed {
            "transpose on".to_string()
        } else {
            "transpose off".to_string()
        };
    }
    if next.wrap != prev.wrap {
        return if next.wrap {
            "wrap on".to_string()
        } else {
            "wrap off".to_string()
        };
    }
    if next.pinned_cols != prev.pinned_cols {
        return if next.pinned_cols == 0 {
            "unpin".to_string()
        } else {
            format!("pin {}", next.pinned_cols)
        };
    }
    if next.transposed_pinned_cols != prev.transposed_pinned_cols {
        return if next.transposed_pinned_cols == 0 {
            "unpin in transpose".into()
        } else {
            format!("pin {} in transpose", next.transposed_pinned_cols)
        };
    }
    if next.sort_spec != prev.sort_spec {
        return match &next.sort_spec {
            Some(keys) => format!("sort {}", format_sort_keys(keys)),
            None => "clear sort".to_string(),
        };
    }
    if next.filter_rules != prev.filter_rules {
        if next.filter_rules.len() > prev.filter_rules.len()
            && let Some(last) = next.filter_rules.last()
        {
            let expr = if last.expr.len() > 36 {
                format!("{}…", &last.expr[..last.expr.floor_char_boundary(35)])
            } else {
                last.expr.clone()
            };
            return format!("filter {expr}");
        }
        if next.filter_rules.is_empty() {
            return "clear filters".to_string();
        }
        return "edit filters".to_string();
    }
    if next.col_order != prev.col_order {
        if next.col_order.len() < prev.col_order.len() {
            return format!("cut ({} cols)", next.col_order.len());
        }
        if next.col_order.len() > prev.col_order.len() {
            return format!("columns ({} cols)", next.col_order.len());
        }
        return "reorder columns".to_string();
    }
    if next.cli_prefix_ops != prev.cli_prefix_ops {
        return next
            .cli_prefix_ops
            .last()
            .map(format_pipeline_op)
            .unwrap_or_else(|| "transform".to_string());
    }
    "view change".to_string()
}

fn active_drilldowns(rules: &[FilterRule]) -> impl Iterator<Item = &FilterRule> {
    rules.iter().filter(|r| r.enabled && r.is_drilldown)
}

fn count_drilldowns(rules: &[FilterRule]) -> usize {
    active_drilldowns(rules).count()
}

/// Parses a `--cut` specification such as `"gene,3-1"` or `"-pos,-gene"`.
pub fn parse_cut_spec(spec: &str) -> Result<CutSpec, OpsError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(OpsError::InvalidCutSpec {
            spec: spec.to_string(),
            detail: "specification cannot be empty".to_string(),
        });
    }

    let mut items = Vec::new();
    let mut is_exclude: Option<bool> = None;

    for raw_part in trimmed.split(',') {
        let part = raw_part.trim();
        if part.is_empty() {
            return Err(OpsError::InvalidCutSpec {
                spec: spec.to_string(),
                detail: "empty column selector".to_string(),
            });
        }

        let (neg, body) = if let Some(rest) = part.strip_prefix('-') {
            (true, rest)
        } else {
            (false, part)
        };

        if body.is_empty() {
            return Err(OpsError::InvalidCutSpec {
                spec: spec.to_string(),
                detail: format!("incomplete selector '{part}'"),
            });
        }

        match is_exclude {
            Some(prev) if prev != neg => {
                return Err(OpsError::InvalidCutSpec {
                    spec: spec.to_string(),
                    detail: "cannot mix positive and negative column selectors".to_string(),
                });
            }
            None => is_exclude = Some(neg),
            _ => {}
        }

        items.push(parse_cut_item(body, spec)?);
    }

    if is_exclude == Some(true) {
        Ok(CutSpec::Exclude(items))
    } else {
        Ok(CutSpec::Select(items))
    }
}

fn parse_cut_item(body: &str, full_spec: &str) -> Result<CutItem, OpsError> {
    if let Some(after_dollar) = body.strip_prefix('$') {
        if after_dollar.is_empty() {
            return Err(OpsError::InvalidCutSpec {
                spec: full_spec.to_string(),
                detail: "empty column reference '$'".to_string(),
            });
        }
        if after_dollar.bytes().all(|b| b.is_ascii_digit()) {
            let idx = after_dollar
                .parse::<usize>()
                .map_err(|_| OpsError::InvalidCutSpec {
                    spec: full_spec.to_string(),
                    detail: format!("invalid column index '${after_dollar}'"),
                })?;
            if idx == 0 {
                return Err(OpsError::InvalidCutSpec {
                    spec: full_spec.to_string(),
                    detail: "column index must be 1-based (>= 1)".to_string(),
                });
            }
            return Ok(CutItem::Index(idx));
        }
        return Ok(CutItem::Name(after_dollar.to_string()));
    }

    if body.bytes().all(|b| b.is_ascii_digit()) {
        let idx = body
            .parse::<usize>()
            .map_err(|_| OpsError::InvalidCutSpec {
                spec: full_spec.to_string(),
                detail: format!("invalid column index '{body}'"),
            })?;
        if idx == 0 {
            return Err(OpsError::InvalidCutSpec {
                spec: full_spec.to_string(),
                detail: "column index must be 1-based (>= 1)".to_string(),
            });
        }
        return Ok(CutItem::Index(idx));
    }

    if let Some((start_s, end_s)) = body.split_once('-')
        && !start_s.is_empty()
        && start_s.bytes().all(|b| b.is_ascii_digit())
    {
        if end_s.is_empty() {
            let start = start_s
                .parse::<usize>()
                .map_err(|_| OpsError::InvalidCutSpec {
                    spec: full_spec.to_string(),
                    detail: format!("invalid range '{body}'"),
                })?;
            if start == 0 {
                return Err(OpsError::InvalidCutSpec {
                    spec: full_spec.to_string(),
                    detail: "column range indices must be 1-based (>= 1)".to_string(),
                });
            }
            return Ok(CutItem::RangeFrom(start));
        }
        if end_s.bytes().all(|b| b.is_ascii_digit()) {
            let start = start_s
                .parse::<usize>()
                .map_err(|_| OpsError::InvalidCutSpec {
                    spec: full_spec.to_string(),
                    detail: format!("invalid range '{body}'"),
                })?;
            let end = end_s
                .parse::<usize>()
                .map_err(|_| OpsError::InvalidCutSpec {
                    spec: full_spec.to_string(),
                    detail: format!("invalid range '{body}'"),
                })?;
            if start == 0 || end == 0 {
                return Err(OpsError::InvalidCutSpec {
                    spec: full_spec.to_string(),
                    detail: "column range indices must be 1-based (>= 1)".to_string(),
                });
            }
            return Ok(CutItem::Range(start, end));
        }
    }

    Ok(CutItem::Name(body.to_string()))
}

/// Applies a [`CutSpec`] against `table` and `current_col_order`, returning the new `col_order`.
pub fn apply_cut(
    spec: &CutSpec,
    table: &DataTable,
    current_col_order: &[usize],
) -> Result<Vec<usize>, OpsError> {
    match spec {
        CutSpec::Select(items) => {
            let mut out = Vec::new();
            for item in items {
                resolve_cut_item(item, table, current_col_order, &mut out)?;
            }
            Ok(out)
        }
        CutSpec::Exclude(items) => {
            let mut targets = Vec::new();
            for item in items {
                resolve_cut_item(item, table, current_col_order, &mut targets)?;
            }
            let excluded: HashSet<usize> = targets.into_iter().collect();
            Ok(current_col_order
                .iter()
                .copied()
                .filter(|c| !excluded.contains(c))
                .collect())
        }
    }
}

fn resolve_cut_item(
    item: &CutItem,
    table: &DataTable,
    current_col_order: &[usize],
    out: &mut Vec<usize>,
) -> Result<(), OpsError> {
    match item {
        CutItem::Index(idx) => {
            if *idx == 0 || *idx > current_col_order.len() {
                return Err(OpsError::ColIndexOutOfBounds {
                    index: *idx,
                    visible_cols: current_col_order.len(),
                });
            }
            out.push(current_col_order[*idx - 1]);
        }
        CutItem::Range(start, end) => {
            if *start == 0 || *start > current_col_order.len() {
                return Err(OpsError::ColIndexOutOfBounds {
                    index: *start,
                    visible_cols: current_col_order.len(),
                });
            }
            if *end == 0 || *end > current_col_order.len() {
                return Err(OpsError::ColIndexOutOfBounds {
                    index: *end,
                    visible_cols: current_col_order.len(),
                });
            }
            if start <= end {
                for i in *start..=*end {
                    out.push(current_col_order[i - 1]);
                }
            } else {
                for i in (*end..=*start).rev() {
                    out.push(current_col_order[i - 1]);
                }
            }
        }
        CutItem::RangeFrom(start) => {
            if *start == 0 || *start > current_col_order.len() {
                return Err(OpsError::ColIndexOutOfBounds {
                    index: *start,
                    visible_cols: current_col_order.len(),
                });
            }
            for i in *start..=current_col_order.len() {
                out.push(current_col_order[i - 1]);
            }
        }
        CutItem::Name(name) => {
            let phys = table
                .resolve_col_by_name(name, current_col_order)
                .ok_or_else(|| unknown_col_error(table, name))?;
            out.push(phys);
        }
    }
    Ok(())
}

/// Parses `--sort` / `:sort` tokens (`-k2,2nr`, `-k2nr`, `maf:nr,pos:n`, etc.).
pub fn parse_sort_spec(tokens: &[String]) -> Result<Vec<SortKey>, OpsError> {
    if tokens.is_empty() {
        return Err(OpsError::InvalidSortSpec {
            spec: String::new(),
            detail: "sort specification cannot be empty".to_string(),
        });
    }

    let mut keys = Vec::new();
    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].trim();
        if tok.is_empty() {
            return Err(OpsError::InvalidSortSpec {
                spec: tokens.join(" "),
                detail: "empty sort token".to_string(),
            });
        }

        if tok == "-k" {
            i += 1;
            if i >= tokens.len() {
                return Err(OpsError::InvalidSortSpec {
                    spec: tokens.join(" "),
                    detail: "missing key after '-k'".to_string(),
                });
            }
            keys.push(parse_gnu_k_spec(tokens[i].trim(), &tokens[i])?);
        } else if let Some(rest) = tok.strip_prefix("-k") {
            if rest.is_empty() {
                return Err(OpsError::InvalidSortSpec {
                    spec: tok.to_string(),
                    detail: "empty '-k' key".to_string(),
                });
            }
            keys.push(parse_gnu_k_spec(rest, tok)?);
        } else {
            for part in split_brace_aware_commas(tok) {
                let trimmed = part.trim();
                if trimmed.is_empty() {
                    return Err(OpsError::InvalidSortSpec {
                        spec: tok.to_string(),
                        detail: "empty sort key in comma-separated list".to_string(),
                    });
                }
                keys.push(parse_named_sort_item(trimmed, tok)?);
            }
        }
        i += 1;
    }

    if keys.is_empty() {
        return Err(OpsError::InvalidSortSpec {
            spec: tokens.join(" "),
            detail: "no sort keys parsed".to_string(),
        });
    }

    Ok(keys)
}

pub(crate) fn split_brace_aware_commas(s: &str) -> Vec<&str> {
    let bytes = s.as_bytes();
    let mut parts = Vec::new();
    let mut start = 0usize;
    let mut in_brace = false;
    let mut i = 0usize;
    while i < bytes.len() {
        if in_brace {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'}' {
                in_brace = false;
            }
            i += 1;
        } else if bytes[i] == b'$' && i + 1 < bytes.len() && bytes[i + 1] == b'{' {
            in_brace = true;
            i += 2;
        } else if bytes[i] == b',' {
            parts.push(&s[start..i]);
            i += 1;
            start = i;
        } else {
            i += 1;
        }
    }
    parts.push(&s[start..]);
    parts
}

fn parse_gnu_k_spec(raw: &str, full_spec: &str) -> Result<SortKey, OpsError> {
    let bytes = raw.as_bytes();
    let mut pos = 0;
    while pos < bytes.len() && bytes[pos].is_ascii_digit() {
        pos += 1;
    }
    if pos == 0 {
        return parse_named_sort_item(raw, full_spec);
    }

    let start_idx = raw[..pos]
        .parse::<usize>()
        .map_err(|_| OpsError::InvalidSortSpec {
            spec: full_spec.to_string(),
            detail: format!("invalid column index in '{raw}'"),
        })?;
    if start_idx == 0 {
        return Err(OpsError::InvalidSortSpec {
            spec: full_spec.to_string(),
            detail: "sort column index must be 1-based (>= 1)".to_string(),
        });
    }

    if pos < bytes.len() && bytes[pos] == b',' {
        pos += 1;
        let end_start = pos;
        while pos < bytes.len() && bytes[pos].is_ascii_digit() {
            pos += 1;
        }
        if pos == end_start {
            return Err(OpsError::InvalidSortSpec {
                spec: full_spec.to_string(),
                detail: format!("expected end column after ',' in '{raw}'"),
            });
        }
        let end_idx = raw[end_start..pos]
            .parse::<usize>()
            .map_err(|_| OpsError::InvalidSortSpec {
                spec: full_spec.to_string(),
                detail: format!("invalid end column in '{raw}'"),
            })?;
        if end_idx == 0 {
            return Err(OpsError::InvalidSortSpec {
                spec: full_spec.to_string(),
                detail: "sort column index must be 1-based (>= 1)".to_string(),
            });
        }
        if end_idx != start_idx {
            return Err(OpsError::InvalidSortSpec {
                spec: full_spec.to_string(),
                detail: format!(
                    "multi-column range '-k{start_idx},{end_idx}' is not supported; pass separate keys (e.g. -k{start_idx},{start_idx} -k{end_idx},{end_idx})"
                ),
            });
        }
    }

    let (numeric, reverse) = parse_sort_flags(&raw[pos..], full_spec)?;
    Ok(SortKey {
        col: ColRef::Index(start_idx),
        numeric,
        reverse,
    })
}

fn find_unescaped_sort_brace_close(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'}' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn unescape_sort_braced_name(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(next) = chars.next()
        {
            out.push(next);
            continue;
        }
        out.push(ch);
    }
    out
}

fn parse_chained_sort_flags(rest: &str, item: &str, full_spec: &str) -> Result<(bool, bool), OpsError> {
    if rest.is_empty() {
        return Ok((false, false));
    }
    let Some(after_colon) = rest.strip_prefix(':') else {
        return Err(OpsError::InvalidSortSpec {
            spec: full_spec.to_string(),
            detail: format!("unexpected trailing text '{rest}' in '{item}'"),
        });
    };
    let mut numeric = false;
    let mut reverse = false;
    for seg in after_colon.split(':') {
        let seg = seg.trim();
        if seg.is_empty() {
            return Err(OpsError::InvalidSortSpec {
                spec: full_spec.to_string(),
                detail: format!("empty sort modifiers after ':' in '{item}'"),
            });
        }
        let (n, r) = parse_sort_flags(seg, full_spec)?;
        numeric |= n;
        reverse |= r;
    }
    Ok((numeric, reverse))
}

fn parse_named_sort_item(item: &str, full_spec: &str) -> Result<SortKey, OpsError> {
    // Branch 1: Braced `${...}` column reference parsed BEFORE any `:` modifier splitting,
    // so headers containing `:` or spaces (e.g. `${chr:pos}:n:r`, `${my col}:nr`) work cleanly.
    if let Some(after_open) = item.strip_prefix("${") {
        let Some(close_rel) = find_unescaped_sort_brace_close(after_open) else {
            return Err(OpsError::InvalidSortSpec {
                spec: full_spec.to_string(),
                detail: format!("unclosed '${{...}}' column reference in '{item}'"),
            });
        };
        let col_name = unescape_sort_braced_name(&after_open[..close_rel]);
        if col_name.is_empty() {
            return Err(OpsError::InvalidSortSpec {
                spec: full_spec.to_string(),
                detail: "empty column reference '${}'".to_string(),
            });
        }
        let rest = after_open[close_rel + 1..].trim();
        let (numeric, reverse) = parse_chained_sort_flags(rest, item, full_spec)?;
        return Ok(SortKey {
            col: ColRef::Name(col_name),
            numeric,
            reverse,
        });
    }

    // Branch 2: Unbraced `col[:n][:r]` — require rightmost `:` segment to be valid flags, then
    // peel any additional chained `:n` / `:r` / `:g` / `:nr` segments (e.g. `maf:n:r`).
    let (mut col_part, mut numeric, mut reverse) = match item.rsplit_once(':') {
        Some((c, f)) => {
            let f = f.trim();
            if f.is_empty() {
                return Err(OpsError::InvalidSortSpec {
                    spec: full_spec.to_string(),
                    detail: format!("empty sort modifiers after ':' in '{item}'"),
                });
            }
            let (n, r) = parse_sort_flags(f, full_spec)?;
            (c.trim(), n, r)
        }
        None => (item, false, false),
    };

    while let Some((lhs, seg)) = col_part.rsplit_once(':') {
        let lhs_trim = lhs.trim();
        let seg_trim = seg.trim();
        if !lhs_trim.is_empty()
            && !seg_trim.is_empty()
            && seg_trim
                .bytes()
                .all(|b| matches!(b, b'n' | b'g' | b'r'))
        {
            let (n, r) = parse_sort_flags(seg_trim, full_spec)?;
            numeric |= n;
            reverse |= r;
            col_part = lhs_trim;
        } else {
            break;
        }
    }

    if col_part.is_empty() {
        return Err(OpsError::InvalidSortSpec {
            spec: full_spec.to_string(),
            detail: format!("missing column name/index in '{item}'"),
        });
    }

    let col = parse_sort_col_ref(col_part, full_spec)?;
    Ok(SortKey {
        col,
        numeric,
        reverse,
    })
}

fn parse_sort_col_ref(col_part: &str, full_spec: &str) -> Result<ColRef, OpsError> {
    if let Some(rest) = col_part.strip_prefix('$') {
        if rest.is_empty() {
            return Err(OpsError::InvalidSortSpec {
                spec: full_spec.to_string(),
                detail: "empty column reference '$'".to_string(),
            });
        }
        if rest == "NF" {
            return Ok(ColRef::Last);
        }
        if rest.bytes().all(|b| b.is_ascii_digit()) {
            let idx = rest
                .parse::<usize>()
                .map_err(|_| OpsError::InvalidSortSpec {
                    spec: full_spec.to_string(),
                    detail: format!("invalid column index '${rest}'"),
                })?;
            if idx == 0 {
                return Err(OpsError::InvalidSortSpec {
                    spec: full_spec.to_string(),
                    detail: "sort column index must be 1-based (>= 1)".to_string(),
                });
            }
            return Ok(ColRef::Index(idx));
        }
        return Ok(ColRef::Name(rest.to_string()));
    }

    if col_part.bytes().all(|b| b.is_ascii_digit()) {
        let idx = col_part
            .parse::<usize>()
            .map_err(|_| OpsError::InvalidSortSpec {
                spec: full_spec.to_string(),
                detail: format!("invalid column index '{col_part}'"),
            })?;
        if idx == 0 {
            return Err(OpsError::InvalidSortSpec {
                spec: full_spec.to_string(),
                detail: "sort column index must be 1-based (>= 1)".to_string(),
            });
        }
        return Ok(ColRef::Index(idx));
    }

    Ok(ColRef::Name(col_part.to_string()))
}

fn parse_sort_flags(flags: &str, full_spec: &str) -> Result<(bool, bool), OpsError> {
    let mut numeric = false;
    let mut reverse = false;
    for ch in flags.chars() {
        match ch {
            'n' | 'g' => numeric = true,
            'r' => reverse = true,
            _ => {
                return Err(OpsError::InvalidSortSpec {
                    spec: full_spec.to_string(),
                    detail: format!(
                        "unsupported sort modifier '{ch}' (valid: 'n'/'g' numeric, 'r' reverse)"
                    ),
                });
            }
        }
    }
    Ok((numeric, reverse))
}

/// Detailed result of `:clean` / `--clean` (hiding all-empty / all-NA columns).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CleanOutcome {
    pub kept_col_order: Vec<usize>,
    pub hidden_col_names: Vec<String>,
    pub kept_fallback_first: bool,
    pub skipped_no_rows: bool,
}

/// Scans currently visible rows `view.row_indices` for each column in `view.col_order`,
/// hiding ONLY columns that are 100% empty / NA (`table.is_na`).
///
/// Constant non-NA columns (such as VCF `FORMAT` = `"GT"` or single-chromosome `CHROM`) are
/// preserved. Always keeps at least 1 column if every visible column is empty/NA, and skips
/// hiding when there are 0 visible rows (`view.row_indices.is_empty()`).
pub fn clean_empty_columns(table: &DataTable, view: &TableView) -> CleanOutcome {
    if view.col_order.is_empty() {
        return CleanOutcome {
            kept_col_order: Vec::new(),
            hidden_col_names: Vec::new(),
            kept_fallback_first: false,
            skipped_no_rows: false,
        };
    }

    if view.row_indices.is_empty() {
        return CleanOutcome {
            kept_col_order: view.col_order.clone(),
            hidden_col_names: Vec::new(),
            kept_fallback_first: false,
            skipped_no_rows: true,
        };
    }

    let base_cols = table.base_num_cols();
    let mut pending: Vec<_> = view.col_order.iter().copied().enumerate().collect();
    let mut is_all_na = vec![true; pending.len()];
    let mut row_buf = Vec::new();
    for &row in view.row_indices.iter() {
        if pending.is_empty() {
            break;
        }
        if let &[(pos, col)] = pending.as_slice() {
            if !table.is_na(&table.cell(row as usize, col)) {
                is_all_na[pos] = false;
                break;
            }
            continue;
        }
        let base_prefix = pending.iter().map(|&(_, col)| col)
            .filter(|&col| col < base_cols).max().map_or(0, |col| col + 1);
        table.base_row_prefix_into(row as usize, base_prefix, &mut row_buf);
        pending.retain(|&(pos, col)| {
            let absent = if let Some(value) = row_buf.get(col) {
                table.is_na(value)
            } else {
                table.is_na(&table.cell(row as usize, col))
            };
            is_all_na[pos] = absent;
            absent
        });
    }

    let mut kept = Vec::with_capacity(view.col_order.len());
    let mut hidden_col_names = Vec::new();

    for (&phys_col, &all_na) in view.col_order.iter().zip(is_all_na.iter()) {
        if all_na {
            let name = table
                .col_name(phys_col)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("col_{}", phys_col + 1));
            hidden_col_names.push(name);
        } else {
            kept.push(phys_col);
        }
    }

    let mut kept_fallback_first = false;
    if kept.is_empty() {
        kept.push(view.col_order[0]);
        if !hidden_col_names.is_empty() {
            hidden_col_names.remove(0);
        }
        kept_fallback_first = true;
    }

    CleanOutcome {
        kept_col_order: kept,
        hidden_col_names,
        kept_fallback_first,
        skipped_no_rows: false,
    }
}

/// Formats a concise human-readable report describing what `:clean` / `--clean` hid.
pub fn format_clean_report(outcome: &CleanOutcome, for_tui: bool) -> String {
    let kept_n = outcome.kept_col_order.len();
    let hidden_n = outcome.hidden_col_names.len();
    let kept_word = if kept_n == 1 { "col" } else { "cols" };
    if outcome.skipped_no_rows {
        return if for_tui {
            format!("Cleaned: 0 visible rows — skipped (all {kept_n} {kept_word} kept)")
        } else {
            format!("vitab: clean skipped (0 visible rows; all {kept_n} {kept_word} kept)")
        };
    }
    if hidden_n == 0 {
        if outcome.kept_fallback_first {
            return if for_tui {
                format!("Cleaned: sole col is empty/NA ({kept_n} {kept_word} kept)")
            } else {
                format!("vitab: cleaned 0 cols (sole col is empty/NA; {kept_n} {kept_word} kept)")
            };
        }
        return if for_tui {
            format!("Cleaned: 0 empty/NA cols found (all {kept_n} {kept_word} kept)")
        } else {
            format!("vitab: cleaned 0 empty/NA cols (all {kept_n} {kept_word} kept)")
        };
    }
    let col_word = if hidden_n == 1 { "col" } else { "cols" };
    let preview = if hidden_n <= 4 {
        outcome.hidden_col_names.join(", ")
    } else {
        format!(
            "{}, +{} more",
            outcome.hidden_col_names[..4].join(", "),
            hidden_n - 4
        )
    };
    let fallback_note = if outcome.kept_fallback_first {
        " (all empty; kept first col)"
    } else {
        ""
    };
    if for_tui {
        format!(
            "Cleaned: hid {hidden_n} empty/NA {col_word} ({preview}) · {kept_n} kept{fallback_note} (u to undo)"
        )
    } else {
        format!(
            "vitab: cleaned {hidden_n} empty/NA {col_word} ({preview}); {kept_n} {kept_word} kept{fallback_note}"
        )
    }
}

struct UnpackColumnBuffer {
    data: String,
    offsets: Vec<u32>,
    wide_offsets: Option<Vec<u64>>,
}

impl UnpackColumnBuffer {
    fn new(num_rows: usize) -> Self {
        Self { data: String::new(), offsets: Vec::with_capacity(num_rows), wide_offsets: None }
    }

    fn end_row(&mut self, num_rows: usize) {
        let end = self.data.len();
        if let Some(offsets) = &mut self.wide_offsets {
            offsets.push(end as u64);
        } else if let Ok(end) = u32::try_from(end) {
            self.offsets.push(end);
        } else {
            let mut wide = Vec::with_capacity(num_rows);
            wide.extend(std::mem::take(&mut self.offsets).into_iter().map(u64::from));
            wide.push(end as u64);
            self.wide_offsets = Some(wide);
        }
    }

    fn finish(self) -> PackedCol {
        if let Some(offsets) = self.wide_offsets {
            PackedCol::from_raw_u64(self.data, offsets)
        } else {
            PackedCol::from_raw(self.data, self.offsets)
        }
    }
}

/// Unpacks a key-value column (`phys_col`) into derived physical columns appended to `table`,
/// returning `(next_view, created_column_names)`.
pub fn apply_unpack(
    table: &mut DataTable,
    view: &TableView,
    phys_col: usize,
    requested_keys: Option<&[String]>,
    keep_source: bool,
) -> Result<(TableView, Vec<String>), OpsError> {
    let outcome =
        apply_unpack_detailed(table, view, phys_col, requested_keys, keep_source, None)?;
    Ok((outcome.view, outcome.col_names))
}

/// Unpacks a key-value column (`phys_col`) into derived physical columns appended to `table`,
/// returning detailed metadata including keys that exist in the full table but have zero
/// matches in the currently visible (filtered) rows, and any non-standard `(pair_sep, kv_sep)`.
pub fn apply_unpack_detailed(
    table: &mut DataTable,
    view: &TableView,
    phys_col: usize,
    requested_keys: Option<&[String]>,
    keep_source: bool,
    explicit_sep: Option<(u8, u8)>,
) -> Result<UnpackOutcome, OpsError> {
    if phys_col >= table.num_cols() {
        return Err(OpsError::ColIndexOutOfBounds {
            index: phys_col + 1,
            visible_cols: table.num_cols(),
        });
    }

    let source_col_name = table
        .col_name(phys_col)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("col_{}", phys_col + 1));

    let allow_bare_flags = table.bio_format() == BioFormat::Vcf
        && table
            .col_name(phys_col)
            .is_some_and(|n| n.eq_ignore_ascii_case("INFO"));

    let dialect = match explicit_sep {
        Some((pair_sep, kv_sep)) => KvDialect::Delimited { pair_sep, kv_sep },
        None => infer_kv_dialect(table, &view.row_indices, phys_col)
            .unwrap_or(KvDialect::Standard { allow_bare_flags }),
    };
    let used_sep = dialect.sep_pair();

    let explicit_requested = requested_keys.is_some_and(|ks| !ks.is_empty());
    let keys: Vec<String> = match requested_keys {
        Some(ks) if !ks.is_empty() => {
            let mut seen = HashSet::new();
            let mut deduped = Vec::new();
            for k in ks {
                let trimmed = k.trim();
                if !trimmed.is_empty() && seen.insert(trimmed.to_string()) {
                    deduped.push(trimmed.to_string());
                }
            }
            deduped
        }
        _ => discover_kv_keys_bounded_with_dialect(
            table,
            &view.row_indices,
            phys_col,
            None,
            dialect,
            None,
        ),
    };

    if keys.is_empty() {
        return Err(OpsError::UnpackEmpty {
            col: source_col_name,
        });
    }

    enum UnpackSlot {
        Reused(usize),
        New(usize),
    }

    let mut slots = Vec::with_capacity(keys.len());
    let mut new_keys: Vec<String> = Vec::new();
    for key in &keys {
        if let Some(existing_phys) = table.find_unpacked_column(phys_col, key, dialect) {
            slots.push(UnpackSlot::Reused(existing_phys));
        } else {
            let new_idx = new_keys.len();
            new_keys.push(key.clone());
            slots.push(UnpackSlot::New(new_idx));
        }
    }

    let prev_extra_len = table.extra_col_count();
    let prev_header_len = table.raw_header_len();

    let mut created_phys_for_new = Vec::with_capacity(new_keys.len());
    let mut new_zero_visible: Vec<bool> = Vec::with_capacity(new_keys.len());
    if !new_keys.is_empty() {
        // Pure reuse can move columns in the child, but adds nothing to its
        // parent. Check mixed requests before packing or appending any keys.
        crate::analysis::check_marked_parent_append(view).map_err(OpsError::Analysis)?;
        let num_new = new_keys.len();
        let num_rows = table.num_rows();
        if explicit_requested && num_rows == 0 {
            return Err(OpsError::UnpackEmpty {
                col: source_col_name,
            });
        }
        let key_to_idx: HashMap<&str, usize> = new_keys
            .iter()
            .enumerate()
            .map(|(i, k)| (k.as_str(), i))
            .collect();

        if explicit_requested {
            // Reject invalid keys before allocating packed output columns. A valid list
            // usually resolves in the first rows, even when the table is large.
            let mut any_kv = false;
            let mut full_hits = vec![false; num_new];
            let mut missing_count = num_new;
            for row in 0..num_rows {
                for_each_kv_pair_for_row(table, row, phys_col, dialect, |key, _| {
                    any_kv = true;
                    if let Some(&index) = key_to_idx.get(key)
                        && !full_hits[index]
                    {
                        full_hits[index] = true;
                        missing_count -= 1;
                    }
                });
                if missing_count == 0 {
                    break;
                }
            }
            if !any_kv {
                return Err(OpsError::UnpackEmpty {
                    col: source_col_name,
                });
            }
            let missing: Vec<&str> = new_keys
                .iter()
                .enumerate()
                .filter(|(i, _)| !full_hits[*i])
                .map(|(_, k)| k.as_str())
                .collect();
            if !missing.is_empty() {
                let sample_rows: Vec<u32> = if !view.row_indices.is_empty() {
                    view.row_indices.iter().copied().take(200).collect()
                } else {
                    (0..num_rows.min(200)).map(|r| r as u32).collect()
                };
                let sample_keys = discover_kv_keys_bounded_with_dialect(
                    table,
                    &sample_rows,
                    phys_col,
                    Some(200),
                    dialect,
                    Some(1_000),
                );
                let detail = if missing.len() == 1 {
                    let k = missing[0];
                    let suggestions = crate::did_you_mean_many(k, &sample_keys, 3);
                    if suggestions.is_empty() {
                        format!("key '{k}' not found in '{source_col_name}'")
                    } else {
                        let quoted: Vec<String> =
                            suggestions.into_iter().map(|s| format!("'{s}'")).collect();
                        format!(
                            "key '{k}' not found in '{source_col_name}' — did you mean {}?",
                            quoted.join(", ")
                        )
                    }
                } else {
                    let parts: Vec<String> = missing
                        .into_iter()
                        .map(|k| match crate::did_you_mean(k, &sample_keys) {
                            Some(s) => format!("'{k}' (did you mean '{s}'?)"),
                            None => format!("'{k}'"),
                        })
                        .collect();
                    format!(
                        "keys not found in '{source_col_name}': {}",
                        parts.join(", ")
                    )
                };
                return Err(OpsError::UnpackKeysNotFound { detail });
            }
        }

        let mut visible = vec![false; num_rows];
        for &row in view.row_indices.iter() {
            if let Some(present) = visible.get_mut(row as usize) {
                *present = true;
            }
        }
        new_zero_visible.resize(num_new, true);
        let mut buffers: Vec<_> = (0..num_new)
            .map(|_| UnpackColumnBuffer::new(num_rows))
            .collect();

        let extract = |row: usize| {
            let mut hits: Vec<(usize, String)> = Vec::new();
            for_each_kv_pair_for_row(table, row, phys_col, dialect, |key, value| {
                if let Some(&index) = key_to_idx.get(key) {
                    if let Some((_, existing)) = hits.iter_mut().find(|(i, _)| *i == index) {
                        if !value.is_empty() {
                            if !existing.is_empty() {
                                existing.push(',');
                            }
                            existing.push_str(value);
                        }
                    } else {
                        hits.push((index, value.to_string()));
                    }
                }
            });
            hits
        };
        // Collect only one batch of extracted rows at a time. An indexed Rayon range
        // keeps the order within each batch, and packing follows physical row order.
        const UNPACK_BATCH_ROWS: usize = 4096;
        for start in (0..num_rows).step_by(UNPACK_BATCH_ROWS) {
            let end = start.saturating_add(UNPACK_BATCH_ROWS).min(num_rows);
            let batch: Vec<_> = if num_rows >= MIN_PARALLEL_ROWS {
                (start..end).into_par_iter().map(&extract).collect()
            } else {
                (start..end).map(&extract).collect()
            };
            for (offset, hits) in batch.into_iter().enumerate() {
                let is_visible = visible[start + offset];
                for (index, value) in hits {
                    buffers[index].data.push_str(&value);
                    if is_visible {
                        new_zero_visible[index] = false;
                    }
                }
                for buffer in &mut buffers {
                    buffer.end_row(num_rows);
                }
            }
        }
        let packed_cols: Vec<_> = buffers.into_iter().map(UnpackColumnBuffer::finish).collect();

        let mut existing_names: HashSet<String> = (0..table.num_cols())
            .filter_map(|c| table.col_name(c).map(str::to_string))
            .collect();
        for i in 0..table.num_cols() {
            if table.col_name(i).is_none() {
                existing_names.insert(format!("col_{}", i + 1));
            }
        }

        for (key, packed) in new_keys.into_iter().zip(packed_cols) {
            let chosen = if !existing_names.contains(&key) {
                key.clone()
            } else {
                let base = format!("{key}@{source_col_name}");
                if !existing_names.contains(&base) {
                    base
                } else {
                    let mut suffix = 2usize;
                    loop {
                        let cand = format!("{base}_{suffix}");
                        if !existing_names.contains(&cand) {
                            break cand;
                        }
                        suffix += 1;
                    }
                }
            };
            existing_names.insert(chosen.clone());
            let new_idx = table.append_packed_column_with_origin(
                chosen,
                packed,
                Some(UnpackOrigin {
                    source_phys_col: phys_col,
                    kv_key: key,
                    dialect,
                }),
            );
            created_phys_for_new.push(new_idx);
        }
    }

    let mut target_phys_cols = Vec::with_capacity(slots.len());
    let mut result_names = Vec::with_capacity(slots.len());
    let mut zero_visible_match_keys = Vec::new();
    for (slot, orig_key) in slots.into_iter().zip(keys) {
        let (p, zero_vis) = match slot {
            UnpackSlot::Reused(existing) => {
                let all_empty = !view.row_indices.is_empty()
                    && view
                        .row_indices
                        .iter()
                        .all(|&r| table.cell(r as usize, existing).is_empty());
                (existing, all_empty)
            }
            UnpackSlot::New(ni) => (created_phys_for_new[ni], new_zero_visible[ni]),
        };
        let col_name = table
            .col_name(p)
            .map(str::to_string)
            .unwrap_or_else(|| format!("col_{}", p + 1));
        if zero_vis {
            zero_visible_match_keys.push(orig_key);
        }
        target_phys_cols.push(p);
        result_names.push(col_name);
    }
    let target_set: HashSet<usize> = target_phys_cols.iter().copied().collect();

    let mut new_col_order = Vec::with_capacity(view.col_order.len() + target_phys_cols.len());
    let mut inserted = false;
    for &c in &view.col_order {
        if c == phys_col {
            if !inserted {
                if keep_source {
                    new_col_order.push(c);
                }
                new_col_order.extend_from_slice(&target_phys_cols);
                inserted = true;
            } else if keep_source {
                new_col_order.push(c);
            }
        } else if target_set.contains(&c) {
            // Relocate reused unpacked columns cleanly into the unpacked group without duplicates.
            continue;
        } else {
            new_col_order.push(c);
        }
    }
    if !inserted {
        new_col_order.extend_from_slice(&target_phys_cols);
    }

    let mut next_view = view.clone();
    if let Err(err) = next_view.apply_col_order(table, new_col_order) {
        table.rollback_column_append(prev_extra_len, prev_header_len);
        return Err(err);
    }
    Ok(UnpackOutcome {
        view: next_view,
        col_names: result_names,
        zero_visible_match_keys,
        used_sep,
    })
}

/// Materializes a pure matrix transpose of `view` over `table` as a headerless `DataTable`.
///
/// Errors if `view.row_indices.len() > 100_000`.
pub fn materialize_transpose(table: &DataTable, view: &TableView) -> Result<DataTable, OpsError> {
    let num_visible_rows = view.row_indices.len();
    if num_visible_rows > TRANSPOSE_MATERIALIZE_ROW_LIMIT {
        return Err(OpsError::TransposeLimitExceeded {
            rows: num_visible_rows,
            limit: TRANSPOSE_MATERIALIZE_ROW_LIMIT,
        });
    }
    let num_visible_cols = view.col_order.len();
    let total_cells = num_visible_rows.saturating_mul(num_visible_cols);
    if total_cells > TRANSPOSE_MATERIALIZE_CELL_LIMIT {
        return Err(OpsError::TransposeCellLimitExceeded {
            rows: num_visible_rows,
            cols: num_visible_cols,
            cells: total_cells,
            limit: TRANSPOSE_MATERIALIZE_CELL_LIMIT,
        });
    }

    let has_header = table.headers().is_some();
    let row_cap = num_visible_rows + usize::from(has_header);
    let mut rows: Vec<Vec<String>> = view
        .col_order
        .iter()
        .map(|&phys_col| {
            let mut out_row = Vec::with_capacity(row_cap);
            if has_header {
                out_row.push(table.col_name(phys_col).unwrap_or("").to_string());
            }
            out_row
        })
        .collect();

    if view.col_order.len() > 1 {
        for &row_idx in view.row_indices.iter() {
            let cells = table.row_cells(row_idx as usize);
            for (out_row, &phys_col) in rows.iter_mut().zip(view.col_order.iter()) {
                let val = cells
                    .get(phys_col)
                    .map(|c| c.as_ref().to_string())
                    .unwrap_or_default();
                out_row.push(val);
            }
        }
    } else if let Some(&phys_col) = view.col_order.first() {
        let out_row = &mut rows[0];
        for &row_idx in view.row_indices.iter() {
            out_row.push(table.cell(row_idx as usize, phys_col).into_owned());
        }
    }

    Ok(DataTable::from_owned(
        None,
        rows,
        table.delimiter(),
        table.quote(),
    ))
}

/// Executes an ordered sequence of [`PipelineOp`] stages.
///
/// Returns `(table, view, table_replaced)`. Consecutive `--sort A --sort B` ops
/// merge as `[B..., A...]` so `B` is primary and `A` breaks ties.
pub fn run_pipeline(
    table: DataTable,
    ops: &[PipelineOp],
) -> Result<(DataTable, TableView, bool), OpsError> {
    let (t, v, rep, _) = run_pipeline_with_reports(table, ops).map_err(|err| match err {
        OpsError::FilterSyntax { source, .. } => OpsError::Expr(source),
        other => other,
    })?;
    Ok((t, v, rep))
}

/// Like [`run_pipeline`], also returning any human-readable diagnostic reports (e.g. from `--clean`)
/// for CLI `stderr` or TUI status reporting.
pub fn run_pipeline_with_reports(
    mut table: DataTable,
    ops: &[PipelineOp],
) -> Result<(DataTable, TableView, bool, Vec<String>), OpsError> {
    let mut view = TableView::initial(&table);
    let mut table_replaced = false;
    let mut pending_ops: Vec<PipelineOp> = Vec::new();
    let mut reports: Vec<String> = Vec::new();

    for op in ops {
        if view.transposed {
            table = materialize_transpose(&table, &view)?;
            table_replaced = true;
            let mut prefix = view.cli_prefix_ops;
            prefix.append(&mut pending_ops);
            prefix.push(PipelineOp::Transpose);
            view = TableView::initial(&table);
            view.cli_prefix_ops = prefix;
            view.prefix_col_order = Some(view.col_order.clone());
        }

        match op {
            PipelineOp::Analysis(kind, args) => {
                view.cli_prefix_ops.append(&mut pending_ops);
                if kind.produces_summary() {
                    let report = crate::analysis::Report::compute(*kind, args, &table, &view)
                        .map_err(OpsError::Analysis)?;
                    table = DataTable::from_owned(
                        Some(report.headers), report.rows, table.delimiter(), table.quote(),
                    );
                    table_replaced = true;
                    let prefix = view.cli_prefix_ops;
                    view = TableView::initial(&table);
                    view.cli_prefix_ops = prefix;
                    view.prefix_col_order = Some(view.col_order.clone());
                } else {
                    crate::analysis::apply_stage(*kind, args, &mut table, &mut view, false)
                        .map_err(OpsError::Analysis)?;
                }
                view.cli_prefix_ops.push(op.clone());
            }
            PipelineOp::Clean => {
                let outcome = clean_empty_columns(&table, &view);
                reports.push(format_clean_report(&outcome, false));
                // Only freeze prior pending filters/sorts when `:clean` actually hid columns;
                // when 0 columns were hidden (or skipped on 0 visible rows), leave prior
                // `--filter`/`--sort` live & editable in the TUI without pushing a no-op frame.
                if outcome.kept_col_order != view.col_order {
                    view.cli_prefix_ops.append(&mut pending_ops);
                    view.cli_prefix_ops.push(op.clone());
                    view.base_row_indices = Arc::clone(&view.row_indices);
                    view.clear_filter_rules();
                    view.sort_spec = None;
                    view.col_order = outcome.kept_col_order;
                    view.pinned_cols = view.pinned_cols.min(view.col_order.len());
                    view.prefix_col_order = Some(view.col_order.clone());
                }
            }
            PipelineOp::Cut(spec) => {
                let new_col_order = apply_cut(spec, &table, &view.col_order)?;
                if new_col_order.is_empty() {
                    return Err(OpsError::InvalidCutSpec {
                        spec: format_pipeline_op(op),
                        detail: "cut excluded all columns — select at least one column".to_string(),
                    });
                }
                let has_rules_or_sort = !view.filter_rules.is_empty() || view.sort_spec.is_some();
                let last_col_changed = new_col_order.last() != view.col_order.last();
                let col_order_changed = new_col_order != view.col_order;
                let uses_visible_col_dep = (last_col_changed
                    && (view
                        .filter_rules
                        .iter()
                        .any(|r| r.enabled && expr_uses_last_col(&r.expr))
                        || view.sort_spec.as_ref().is_some_and(|keys| {
                            keys.iter().any(|k| matches!(k.col, ColRef::Last))
                        })))
                    || (col_order_changed
                        && view
                            .filter_rules
                            .iter()
                            .any(|r| r.enabled && expr_uses_whole_row(&r.expr)));
                if uses_visible_col_dep {
                    view.cli_prefix_ops.append(&mut pending_ops);
                    view.prefix_col_order = Some(view.col_order.clone());
                    view.base_row_indices = Arc::clone(&view.row_indices);
                    view.clear_filter_rules();
                    view.sort_spec = None;
                    view.col_order = new_col_order;
                    view.pinned_cols = view.pinned_cols.min(view.col_order.len());
                    view.recompute(&table)?;
                } else if has_rules_or_sort {
                    match view.apply_col_order(&table, new_col_order.clone()) {
                        Ok(()) => {}
                        Err(OpsError::Expr(
                            ExprError::HiddenNoHeaderCol { .. }
                            | ExprError::HiddenDuplicateCol { .. },
                        )) => {
                            // Earlier CLI --filter/--sort referenced a headerless or duplicate
                            // column by $N before this --cut hid it; freeze those pre-cut rows.
                            view.cli_prefix_ops.append(&mut pending_ops);
                            view.prefix_col_order = Some(view.col_order.clone());
                            view.base_row_indices = Arc::clone(&view.row_indices);
                            view.clear_filter_rules();
                            view.sort_spec = None;
                            view.col_order = new_col_order;
                            view.pinned_cols = view.pinned_cols.min(view.col_order.len());
                            view.recompute(&table)?;
                        }
                        Err(e) => return Err(e),
                    }
                } else {
                    view.col_order = new_col_order;
                    view.pinned_cols = view.pinned_cols.min(view.col_order.len());
                }
                pending_ops.push(op.clone());
            }
            PipelineOp::Filter(expr) => {
                let mut rules = view.filter_rules.clone();
                rules.push(FilterRule {
                    expr: expr.clone(),
                    enabled: true,
                    is_drilldown: false,
                });
                view.set_filter_rules(&table, rules).map_err(|err| match err {
                    OpsError::Expr(source) if source.byte_position().is_some() => {
                        OpsError::FilterSyntax { expression: expr.clone(), source }
                    }
                    other => other,
                })?;
                pending_ops.push(op.clone());
            }
            PipelineOp::Sort(keys) => {
                let merged = match &view.sort_spec {
                    Some(prev) => {
                        let mut combined = keys.clone();
                        combined.extend(prev.iter().cloned());
                        combined
                    }
                    None => keys.clone(),
                };
                view.set_sort(&table, Some(merged))?;
                pending_ops.push(op.clone());
            }
            PipelineOp::Head(n) => {
                let sliced: Vec<u32> = view.row_indices.iter().take(*n).copied().collect();
                let width = table.head_base_width(&sliced);
                view.col_order.retain(|&col| col < width || col >= table.base_num_cols());
                let arc: Arc<[u32]> = Arc::from(sliced);
                view.base_row_indices = Arc::clone(&arc);
                view.row_indices = arc;
                view.clear_filter_rules();
                view.sort_spec = None;
                view.cli_prefix_ops.append(&mut pending_ops);
                view.cli_prefix_ops.push(op.clone());
                view.prefix_col_order = Some(view.col_order.clone());
            }
            PipelineOp::Tail(n) => {
                let start = view.row_indices.len().saturating_sub(*n);
                let sliced: Vec<u32> = view.row_indices[start..].to_vec();
                let arc: Arc<[u32]> = Arc::from(sliced);
                view.base_row_indices = Arc::clone(&arc);
                view.row_indices = arc;
                view.clear_filter_rules();
                view.sort_spec = None;
                view.cli_prefix_ops.append(&mut pending_ops);
                view.cli_prefix_ops.push(op.clone());
                view.prefix_col_order = Some(view.col_order.clone());
            }
            PipelineOp::Transpose => {
                view.transposed = true;
            }
            PipelineOp::Unpack {
                col,
                keys,
                keep,
                sep,
            } => {
                let phys_col = match col {
                    None | Some(ColRef::Last) => {
                        *view.col_order.last().ok_or(OpsError::ColIndexOutOfBounds {
                            index: 1,
                            visible_cols: 0,
                        })?
                    }
                    Some(ColRef::WholeRow | ColRef::RowText) => {
                        return Err(OpsError::ColIndexOutOfBounds {
                            index: 0,
                            visible_cols: view.col_order.len(),
                        });
                    }
                    Some(ColRef::Index(idx)) => {
                        if *idx == 0 || *idx > view.col_order.len() {
                            return Err(OpsError::ColIndexOutOfBounds {
                                index: *idx,
                                visible_cols: view.col_order.len(),
                            });
                        }
                        view.col_order[*idx - 1]
                    }
                    Some(ColRef::Name(name)) => table
                        .resolve_col_by_name(name, &view.col_order)
                        .ok_or_else(|| unknown_col_error(&table, name))?,
                };
                view.base_row_indices = Arc::clone(&view.row_indices);
                view.cli_prefix_ops.append(&mut pending_ops);
                view.clear_filter_rules();
                view.sort_spec = None;
                let outcome = apply_unpack_detailed(
                    &mut table,
                    &view,
                    phys_col,
                    keys.as_deref(),
                    *keep,
                    *sep,
                )?;
                let mut next_view = outcome.view;
                next_view.cli_prefix_ops.push(op.clone());
                next_view.prefix_col_order = Some(next_view.col_order.clone());
                view = next_view;
            }
        }
    }

    Ok((table, view, table_replaced, reports))
}

pub(crate) fn format_filter_option(expression: &str) -> String {
    let (flag, value) = crate::vcf_filter::rule_body(expression)
        .map_or(("--filter", expression), |body| ("--vcf-filter", body));
    format!("{flag} {}", shell_quote_arg(value))
}

pub(crate) fn format_pipeline_op(op: &PipelineOp) -> String {
    match op {
        PipelineOp::Analysis(kind, args) => format!("--{} {}", kind.name(), shell_quote_arg(args)),
        PipelineOp::Cut(spec) => format!("--cut -f {}", shell_quote_arg(&format_cut_spec(spec))),
        PipelineOp::Clean => "--clean".to_string(),
        PipelineOp::Filter(expr) => format_filter_option(expr),
        PipelineOp::Sort(keys) => format!("--sort {}", shell_quote_arg(&format_sort_keys(keys))),
        PipelineOp::Head(n) => format!("--head {n}"),
        PipelineOp::Tail(n) => format!("--tail {n}"),
        PipelineOp::Transpose => "-T".to_string(),
        PipelineOp::Unpack {
            col,
            keys,
            keep,
            sep,
        } => {
            let spec = format_unpack_arg(col.as_ref(), keys.as_deref(), *keep);
            if let Some((p, k)) = sep {
                let sep_str = format_sep_pair(*p, *k);
                format!(
                    "--unpack -s {} {}",
                    shell_quote_arg(&sep_str),
                    shell_quote_arg(&spec)
                )
            } else {
                format!("--unpack {}", shell_quote_arg(&spec))
            }
        }
    }
}

pub(crate) fn format_unpack_arg(col: Option<&ColRef>, keys: Option<&[String]>, keep: bool) -> String {
    let col_part = match col {
        None | Some(ColRef::Last) => String::new(),
        Some(ColRef::WholeRow) => "$0".to_string(),
        Some(ColRef::RowText) => "$*".to_string(),
        Some(ColRef::Index(i)) => i.to_string(),
        Some(ColRef::Name(n)) => {
            if n.is_empty()
                || n.contains([':', '{', '}', '\\'])
                || n.starts_with(['$', '+', '-'])
                || n.bytes().all(|b| b.is_ascii_digit())
                || n == "NF"
                || n.trim() != n
            {
                let escaped = n.replace('\\', "\\\\").replace('}', "\\}");
                format!("${{{escaped}}}")
            } else {
                n.clone()
            }
        }
    };
    let base_spec = match keys {
        Some(ks) if !ks.is_empty() => format!("{col_part}:{}", ks.join(",")),
        _ if !col_part.is_empty() => col_part,
        _ => "$NF".to_string(),
    };
    if keep {
        format!("+{base_spec}")
    } else {
        base_spec
    }
}

pub(crate) fn format_cut_spec(spec: &CutSpec) -> String {
    let (prefix, items) = match spec {
        CutSpec::Select(items) => ("", items),
        CutSpec::Exclude(items) => ("-", items),
    };
    let mut out = String::new();
    for (idx, item) in items.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        out.push_str(prefix);
        match item {
            CutItem::Index(i) => {
                let _ = write!(out, "{i}");
            }
            CutItem::Range(a, b) => {
                let _ = write!(out, "{a}-{b}");
            }
            CutItem::RangeFrom(a) => {
                let _ = write!(out, "{a}-");
            }
            CutItem::Name(name) => {
                if prefix.is_empty() && name.starts_with('-') {
                    // Preserve leading-hyphen column names like `-log10p` without being re-parsed
                    // as `CutSpec::Exclude`.
                    let escaped = name.replace('\\', "\\\\").replace('}', "\\}");
                    let _ = write!(out, "${{{escaped}}}");
                } else {
                    out.push_str(name);
                }
            }
        }
    }
    out
}

fn format_sort_keys(keys: &[SortKey]) -> String {
    let mut out = String::new();
    for (idx, key) in keys.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        match &key.col {
            ColRef::WholeRow => out.push_str("$0"),
            ColRef::RowText => out.push_str("$*"),
            ColRef::Index(i) => {
                let _ = write!(out, "{i}");
            }
            ColRef::Last => out.push_str("$NF"),
            ColRef::Name(name) => {
                let needs_braces = name.is_empty()
                    || name.contains([':', ',', '{', '}', '\\'])
                    || name.starts_with(['$', '-'])
                    || name.bytes().all(|b| b.is_ascii_digit())
                    || name == "NF"
                    || name.trim() != name;
                if needs_braces {
                    let escaped = name.replace('\\', "\\\\").replace('}', "\\}");
                    let _ = write!(out, "${{{escaped}}}");
                } else {
                    out.push_str(name);
                }
            }
        }
        if key.numeric || key.reverse {
            out.push(':');
            if key.numeric {
                out.push('n');
            }
            if key.reverse {
                out.push('r');
            }
        }
    }
    out
}

use crate::shell_quote_arg;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{DataTable, LoadOptions};

    fn make_table() -> DataTable {
        let raw = "chrom\tpos\tmaf\tgene\n1\t200\tNA\tA\n1\t100\t0.2\tB\n2\t300\t0.9\tC\n";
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
    fn cut_reorders_ranges_and_rejects_mixed_sign() {
        let t = make_table();
        let all = [0, 1, 2, 3];
        let spec = parse_cut_spec("gene,3-1").unwrap();
        assert_eq!(apply_cut(&spec, &t, &all).unwrap(), vec![3, 2, 1, 0]);
        let excl = parse_cut_spec("-pos,-gene").unwrap();
        assert_eq!(apply_cut(&excl, &t, &all).unwrap(), vec![0, 2]);
        assert!(parse_cut_spec("1,-2").is_err());

        // Open-ended ranges like 3- and -3-
        assert_eq!(
            parse_cut_spec("colname3,5,colname2,7-").unwrap(),
            CutSpec::Select(vec![
                CutItem::Name("colname3".into()),
                CutItem::Index(5),
                CutItem::Name("colname2".into()),
                CutItem::RangeFrom(7),
            ])
        );
        let open_sel = parse_cut_spec("3-").unwrap();
        assert_eq!(apply_cut(&open_sel, &t, &all).unwrap(), vec![2, 3]);
        let open_excl = parse_cut_spec("-3-").unwrap();
        assert_eq!(apply_cut(&open_excl, &t, &all).unwrap(), vec![0, 1]);
        assert!(parse_cut_spec("0-").is_err());
        assert!(apply_cut(&parse_cut_spec("5-").unwrap(), &t, &all).is_err());
    }

    #[test]
    fn sort_numeric_puts_na_last_and_persists_across_filter_toggle() {
        let t = make_table();
        let mut view = TableView::initial(&t);
        let keys = parse_sort_spec(&["-k3,3nr".into()]).unwrap();
        view.set_sort(&t, Some(keys)).unwrap();
        assert_eq!(&*view.row_indices, &[2, 1, 0]); // 0.9, 0.2, NA last!

        view.set_filter_rules(
            &t,
            vec![FilterRule {
                expr: "$1 == 1".into(),
                enabled: true,
                is_drilldown: false,
            }],
        )
        .unwrap();
        assert_eq!(&*view.row_indices, &[1, 0]); // still sorted: 0.2 then NA!
    }

    #[test]
    fn handles_empty_filter_result_and_transpose_cap() {
        let t = make_table();
        let mut view = TableView::initial(&t);
        view.set_filter_rules(
            &t,
            vec![FilterRule {
                expr: "$4 == NONE".into(),
                enabled: true,
                is_drilldown: false,
            }],
        )
        .unwrap();
        assert!(view.row_indices.is_empty());
        let tr = materialize_transpose(&t, &view).unwrap();
        assert_eq!(tr.num_rows(), 4); // 4 header names, 0 data columns beyond col 0
    }

    #[test]
    fn pop_drilldown_keeps_the_latest_marks_in_the_restored_frame() {
        for with_table in [false, true] {
            let mut table = make_table();
            let mut hist = HistoryStack::new(TableView::initial(&table), (1, 0));
            hist.update_bookmarks(|marks| { marks.insert(0); });
            let mut view = hist.current_view().clone();
            view.push_drilldown(&table, "$chrom == 1".into()).unwrap();
            hist.push(view, (0, 0));
            hist.update_bookmarks(|marks| {
                marks.clear();
                marks.insert(1);
            });
            if with_table {
                assert!(hist.pop_drilldown_with_table(&mut table));
            } else {
                assert!(hist.pop_drilldown());
            }
            assert_eq!(hist.current_view().bookmarked_rows, BTreeSet::from([1]));
            assert_eq!(hist.frames[hist.pos].spec.bookmarked_rows, BTreeSet::from([1]));
            assert_eq!(hist.frames[0].spec.bookmarked_rows, BTreeSet::from([0]));
            assert!(!hist.has_unsaved_export());
            assert_eq!(hist.current_cursor(), (1, 0));
        }
    }

    #[test]
    fn drilldown_stack_and_undo_history() {
        let t = make_table();
        let mut hist = HistoryStack::new(TableView::initial(&t), (0, 0));
        let mut v1 = hist.current_view().clone();
        v1.push_drilldown(&t, "$chrom == 1".into()).unwrap();
        hist.push(v1, (0, 0));
        assert_eq!(hist.breadcrumbs("a.tsv"), "a.tsv › $chrom == 1");
        assert!(hist.pop_drilldown());
        assert_eq!(hist.current_view().row_indices.len(), 3);
    }

    #[test]
    fn numeric_sort_ascending_also_puts_na_last_and_tiebreaks_by_row_index() {
        let raw = "k\tv\n1\tNA\n2\t0.5\n3\t\n4\t0.5\n5\t-1.2\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let mut view = TableView::initial(&t);
        let keys = parse_sort_spec(&["v:n".into()]).unwrap();
        view.set_sort(&t, Some(keys)).unwrap();
        // -1.2 (row 4), 0.5 (row 1 before row 3), then NAs (row 0 before row 2)
        assert_eq!(&*view.row_indices, &[4, 1, 3, 0, 2]);
    }

    #[test]
    fn sort_spec_parses_gnu_and_named_forms() {
        let k1 = parse_sort_spec(&["-k".into(), "2,2nr".into(), "-k1,1".into()]).unwrap();
        assert_eq!(
            k1,
            vec![
                SortKey {
                    col: ColRef::Index(2),
                    numeric: true,
                    reverse: true
                },
                SortKey {
                    col: ColRef::Index(1),
                    numeric: false,
                    reverse: false
                },
            ]
        );

        let k2 = parse_sort_spec(&["-k8,8gr".into(), "maf:nr,pos:n".into()]).unwrap();
        assert_eq!(
            k2,
            vec![
                SortKey {
                    col: ColRef::Index(8),
                    numeric: true,
                    reverse: true
                },
                SortKey {
                    col: ColRef::Name("maf".into()),
                    numeric: true,
                    reverse: true
                },
                SortKey {
                    col: ColRef::Name("pos".into()),
                    numeric: true,
                    reverse: false
                },
            ]
        );

        assert!(parse_sort_spec(&[]).is_err());
        assert!(parse_sort_spec(&["-k0,0".into()]).is_err());
        assert!(parse_sort_spec(&["maf:x".into()]).is_err());
    }

    #[test]
    fn transpose_limit_rejects_over_100k_rows() {
        let rows: Vec<Vec<String>> = (0..=100_000).map(|i| vec![i.to_string()]).collect();
        let t = DataTable::from_owned(Some(vec!["id".into()]), rows, b'\t', Some(b'"'));
        let view = TableView::initial(&t);
        let err = materialize_transpose(&t, &view).unwrap_err();
        assert!(matches!(
            err,
            OpsError::TransposeLimitExceeded {
                rows: 100_001,
                limit: 100_000
            }
        ));
    }

    #[test]
    fn pipeline_merges_consecutive_sorts_and_handles_mid_transpose() {
        let t = make_table();
        let ops = vec![
            PipelineOp::Sort(parse_sort_spec(&["pos:n".into()]).unwrap()),
            PipelineOp::Sort(parse_sort_spec(&["chrom:n".into()]).unwrap()),
        ];
        let (_, view, replaced) = run_pipeline(t, &ops).unwrap();
        assert!(!replaced);
        // Primary key chrom asc (1,1,2), secondary pos asc (100 then 200 for chrom=1)
        assert_eq!(&*view.row_indices, &[1, 0, 2]);
        assert_eq!(
            view.sort_spec.as_ref().unwrap(),
            &vec![
                SortKey {
                    col: ColRef::Name("chrom".into()),
                    numeric: true,
                    reverse: false
                },
                SortKey {
                    col: ColRef::Name("pos".into()),
                    numeric: true,
                    reverse: false
                },
            ]
        );

        // Mid-pipeline transpose materializes and allows subsequent filter
        let t2 = make_table();
        let ops2 = vec![
            PipelineOp::Cut(parse_cut_spec("chrom,gene").unwrap()),
            PipelineOp::Transpose,
            PipelineOp::Filter("$1 == gene".into()),
        ];
        let (tr_table, tr_view, replaced2) = run_pipeline(t2, &ops2).unwrap();
        assert!(replaced2);
        assert!(!tr_view.transposed);
        assert_eq!(tr_table.headers(), None);
        assert_eq!(tr_view.row_indices.len(), 1);
        assert_eq!(tr_table.cell(tr_view.row_indices[0] as usize, 1), "A");
    }

    #[test]
    fn pipeline_handles_no_header_filter_then_cut_hiding_col() {
        let raw = "1\t200\n2\t100\n";
        let t = DataTable::from_reader(
            raw.as_bytes(),
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: false,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        let ops = vec![
            PipelineOp::Filter("$1 == 2".into()),
            PipelineOp::Cut(parse_cut_spec("2").unwrap()),
        ];
        let (tbl, view, replaced) = run_pipeline(t, &ops).unwrap();
        assert!(!replaced);
        assert_eq!(&*view.row_indices, &[1]);
        assert_eq!(view.col_order, vec![1]);
        assert_eq!(tbl.cell(view.row_indices[0] as usize, view.col_order[0]), "100");
        assert!(!view.cli_prefix_ops.is_empty());
    }

    #[test]
    fn apply_col_order_rewrites_positional_refs_and_guards_duplicates() {
        let raw = "score\tpos\tscore\n10\t1\t90\n20\t2\t80\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let mut view = TableView::initial(&t);
        view.set_filter_rules(
            &t,
            vec![FilterRule {
                expr: "$2 >= 1 && $3 > 85".into(),
                enabled: true,
                is_drilldown: false,
            }],
        )
        .unwrap();

        // Reordering while keeping duplicate col 2 visible updates $2 -> $pos and $3 -> $1
        view.apply_col_order(&t, vec![2, 1]).unwrap();
        assert_eq!(view.filter_rules[0].expr, "$pos >= 1 && $1 > 85");
        assert_eq!(&*view.row_indices, &[0]);

        // Hiding referenced duplicate column fails atomically without mutating view
        let err = view.apply_col_order(&t, vec![1]).unwrap_err();
        assert!(matches!(err, OpsError::Expr(ExprError::HiddenDuplicateCol { .. })));
        assert_eq!(view.col_order, vec![2, 1]);
        assert_eq!(&*view.row_indices, &[0]);
    }

    #[test]
    fn history_stack_caps_at_200_caches_16_and_supports_reversible_pop() {
        let raw = "a\tb\n1\tx\n2\ty\n3\tz\n";
        let mut t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let mut hist = HistoryStack::new(TableView::initial(&t), (0, 0));

        // Drilldown -> Sort -> Pop -> Undo -> Redo
        let mut v1 = hist.current_view().clone();
        v1.push_drilldown(&t, "$a != 3".into()).unwrap();
        hist.push(v1, (1, 0));

        let mut v2 = hist.current_view().clone();
        v2.set_sort(&t, Some(parse_sort_spec(&["a:nr".into()]).unwrap()))
            .unwrap();
        hist.push(v2, (0, 1));
        assert_eq!(&*hist.current_view().row_indices, &[1, 0]);

        assert!(hist.pop_drilldown_with_table(&mut t));
        assert_eq!(&*hist.current_view().row_indices, &[0, 1, 2]);
        assert_eq!(hist.drilldown_depth(), 0);

        // Undo accidental q restores sorted drilldown
        assert!(hist.undo(&mut t));
        assert_eq!(&*hist.current_view().row_indices, &[1, 0]);
        assert_eq!(hist.drilldown_depth(), 1);

        // Redo re-pops
        assert!(hist.redo(&mut t));
        assert_eq!(&*hist.current_view().row_indices, &[0, 1, 2]);

        // Push > 200 snapshots and verify cap + undo recomputation past 16 cached frames
        for i in 0..210 {
            let mut v = TableView::initial(&t);
            let expr = if i % 2 == 0 {
                "$a >= 1".to_string()
            } else {
                "$a >= 2".to_string()
            };
            v.set_filter_rules(
                &t,
                vec![FilterRule {
                    expr,
                    enabled: true,
                    is_drilldown: false,
                }],
            )
            .unwrap();
            hist.push(v, (0, 0));
        }
        assert_eq!(hist.frames.len(), 200);
        assert_eq!(
            hist.frames
                .iter()
                .filter(|f| f.cached_rows.is_some())
                .count(),
            16
        );

        // Undo 25 times (past the 16-frame cache) -> recomputes cleanly
        for _ in 0..25 {
            assert!(hist.undo(&mut t));
        }
        assert!(!hist.current_view().row_indices.is_empty());
    }

    #[test]
    fn empty_table_operations_do_not_panic() {
        let empty = DataTable::from_reader(b"".as_slice(), false, LoadOptions::default()).unwrap();
        let (tbl, view, replaced) = run_pipeline(empty, &[PipelineOp::Head(10), PipelineOp::Tail(5)]).unwrap();
        assert!(!replaced);
        assert_eq!(tbl.num_rows(), 0);
        assert!(view.row_indices.is_empty());
        let tr = materialize_transpose(&tbl, &view).unwrap();
        assert_eq!(tr.num_rows(), 0);
        assert_eq!(tr.num_cols(), 0);
    }

    #[test]
    fn cancelled_filter_preview_preserves_the_view_and_can_be_retried() {
        let table = DataTable::from_owned(
            Some(vec!["gene".into()]), (0..8_000).map(|_| vec!["TP53".into()]).collect(), b'\t', None,
        );
        let view = TableView::initial(&table);
        let rules = [FilterRule { expr: "$gene == TP53".into(), enabled: true, is_drilldown: false }];
        let attempts = std::cell::Cell::new(0);
        let cancel = || {
            attempts.set(attempts.get() + 1);
            attempts.get() >= 6
        };
        assert!(matches!(view.preview_filter_count(&table, &rules, Some(&cancel)), Err(OpsError::Expr(ExprError::PreviewCancelled))));
        assert_eq!(view.row_indices.len(), 8_000);
        assert!(view.filter_rules.is_empty());
        assert_eq!(view.preview_filter_count(&table, &rules, None).unwrap(), 8_000);
    }

    #[test]
    fn clean_empty_columns_drops_only_all_na_and_preserves_constant_cols() {
        let raw = "id\tall_na\tconst_col\tsparse_sig\tfiltered_empty\n\
                   1\tNA\tPASS\tNA\tA\n\
                   2\t\tPASS\thit\tNA\n\
                   3\tnull\tPASS\tNA\t\n";
        let t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let mut view = TableView::initial(&t);

        // Full view: hides ONLY `all_na` (col 1); keeps constant `const_col` (`PASS`)!
        let out = clean_empty_columns(&t, &view);
        assert_eq!(out.kept_col_order, vec![0, 2, 3, 4]);
        assert_eq!(out.hidden_col_names, vec!["all_na"]);
        assert!(format_clean_report(&out, true).contains("all_na"));
        assert!(format_clean_report(&out, false).contains("vitab: cleaned 1 empty/NA col (all_na)"));

        // Filter out row 0 -> `filtered_empty` is now all-NA across visible rows, so both are hidden,
        // while constant `const_col` STILL stays visible!
        view.set_filter_rules(
            &t,
            vec![FilterRule {
                expr: "$id >= 2".into(),
                enabled: true,
                is_drilldown: false,
            }],
        )
        .unwrap();
        let out2 = clean_empty_columns(&t, &view);
        assert_eq!(out2.kept_col_order, vec![0, 2, 3]);
        assert_eq!(out2.hidden_col_names, vec!["all_na", "filtered_empty"]);

        // If ALL columns are empty/NA, keeps at least column 0 as fallback.
        let all_empty = DataTable::from_reader(
            b"a\tb\tc\nNA\t\tnull\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let sv = TableView::initial(&all_empty);
        let out_s = clean_empty_columns(&all_empty, &sv);
        assert_eq!(out_s.kept_col_order, vec![0]);
        assert_eq!(out_s.hidden_col_names, vec!["b", "c"]);
        assert!(out_s.kept_fallback_first);

        // CLI pipeline `--clean` emits report and drops only empty/NA columns.
        let t_pipe = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let (_, pv, _, reports) = run_pipeline_with_reports(t_pipe, &[PipelineOp::Clean]).unwrap();
        assert_eq!(pv.col_order, vec![0, 2, 3, 4]);
        assert_eq!(reports.len(), 1);
        assert!(reports[0].contains("all_na"), "got: {:?}", reports);
    }

    #[test]
    fn clean_checks_the_last_pending_quoted_column_across_visible_rows() {
        let raw = b"id\tnote\tlast\n1\t\"a\t\"\"b\"\"\"\t\"NA\"\n2\t\"c\nd\"\n3\t\"e\"\t\"keep\"\n";
        let table = DataTable::from_reader(raw.as_slice(), false, LoadOptions::default()).unwrap();
        let view = TableView::initial(&table);
        assert_eq!(clean_empty_columns(&table, &view).kept_col_order, [0, 1, 2]);

        let (_, view, _, reports) = run_pipeline_with_reports(
            table, &[PipelineOp::Head(2), PipelineOp::Clean],
        ).unwrap();
        assert_eq!(view.col_order, [0, 1]);
        assert!(reports.iter().any(|report| report.contains("(last)")));
    }

    #[test]
    fn apply_unpack_auto_explicit_keep_collisions_and_pipeline() {
        let raw = "seqid\tID\tattributes\n\
                   chr1\tr1\tID=g1;Name=TP53;Tag=a;Tag=b\n\
                   chr2\tr2\tID=g2;Name=EGFR;Extra=1\n";
        let mut t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let view0 = TableView::initial(&t);

        // Auto-discover keys, hide source, disambiguate colliding "ID" -> "ID@attributes"
        let (v1, created) = apply_unpack(&mut t, &view0, 2, None, false).unwrap();
        assert_eq!(created, vec!["ID@attributes", "Name", "Tag", "Extra"]);
        assert_eq!(v1.col_order.len(), 6); // seqid, ID, ID@attributes, Name, Tag, Extra
        assert!(!v1.col_order.contains(&2)); // attributes hidden
        assert_eq!(t.cell(0, v1.col_order[2]), "g1");
        assert_eq!(t.cell(0, v1.col_order[3]), "TP53");
        assert_eq!(t.cell(0, v1.col_order[4]), "a,b");
        assert_eq!(t.cell(0, v1.col_order[5]), "");
        assert_eq!(t.cell(1, v1.col_order[5]), "1");

        // Keep source + explicit keys
        let mut t2 = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let v0_2 = TableView::initial(&t2);
        let (v_keep, created_keep) = apply_unpack(
            &mut t2,
            &v0_2,
            2,
            Some(&["Name".into(), "Tag".into()]),
            true,
        )
        .unwrap();
        assert_eq!(created_keep, vec!["Name", "Tag"]);
        assert_eq!(v_keep.col_order, vec![0, 1, 2, 3, 4]);

        // UnpackEmpty error on non-KV column
        let err = apply_unpack(&mut t2, &v0_2, 0, None, false).unwrap_err();
        assert!(matches!(err, OpsError::UnpackEmpty { .. }));

        // Pipeline unpack + filter on unpacked column
        let t3 = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let (pt, pv, replaced) = run_pipeline(
            t3,
            &[
                PipelineOp::Unpack {
                    col: Some(ColRef::Name("attributes".into())),
                    keys: Some(vec!["Name".into(), "Extra".into()]),
                    keep: false,
                    sep: None,
                },
                PipelineOp::Filter("$Name == \"EGFR\"".into()),
            ],
        )
        .unwrap();
        assert!(!replaced);
        assert_eq!(pv.row_indices.as_ref(), &[1]);
        assert_eq!(pt.col_name(pv.col_order[2]), Some("Name"));
    }

    #[test]
    fn unpack_failure_restores_the_raw_header_under_overrides_and_preserves_cache() {
        use crate::table::FrontMatterOverride;
        for (strip, existing, reuse) in [(true, false, false), (false, true, false), (false, true, true)] {
            // The third physical column has no title. The first append pads
            // the raw header before adding its own title.
            let mut table = DataTable::from_reader(
                b"attr\tid\nA=1;B=2\t1\t5\nA=3;B=4\t2\t6\n".as_slice(),
                false,
                LoadOptions::default(),
            ).unwrap();
            let mut view = TableView::initial(&table);
            if existing {
                (view, _) = apply_unpack(&mut table, &view, 0, Some(&["A".into()]), true).unwrap();
            }
            let raw = table.headers().unwrap().to_vec();
            let headers = (!strip).then(|| vec!["id".into(), "id".into()]);
            table.set_front_matter(FrontMatterOverride::new(
                Some(headers.clone()), None, BTreeSet::new(),
            ));
            view.set_sort(&table, Some(parse_sort_spec(&["1".into()]).unwrap())).unwrap();
            let cached_col = table.num_cols() - 1;
            let cached = table.numeric_col(cached_col);
            let key = if reuse { "A" } else { "B" };
            let err = apply_unpack(&mut table, &view, 0, Some(&[key.into()]), false).unwrap_err();
            assert!(matches!(err, OpsError::Expr(ExprError::HiddenNoHeaderCol { .. }
                | ExprError::HiddenDuplicateCol { .. })), "{err}");
            assert_eq!(table.headers(), headers.as_deref());
            assert_eq!(table.num_cols(), cached_col + 1);
            assert!(Arc::ptr_eq(&cached, &table.numeric_col(cached_col)));
            table.set_front_matter(None);
            assert_eq!(table.headers(), Some(raw.as_slice()), "{strip} {existing} {reuse}");
            if existing {
                assert_eq!(table.cell(0, cached_col), "1");
            }
        }
    }

    #[test]
    fn apply_unpack_handles_headerless_col_n_collision_duplicate_phys_col_and_rollback() {
        // Headerless table where KV key is literally "col_1" -> must disambiguate to col_1@col_2
        let mut nh = DataTable::from_reader(
            b"x\tcol_1=v1;Name=TP53\ny\tcol_1=v2;Name=EGFR\n".as_slice(),
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: false,
                quote: None,
            },
        )
        .unwrap();
        let v_nh = TableView::initial(&nh);
        let (v_after, created) = apply_unpack(&mut nh, &v_nh, 1, None, false).unwrap();
        assert_eq!(created, vec!["col_1@col_2", "Name"]);
        assert_eq!(nh.headers(), None);
        assert_eq!(nh.col_name(0), None);
        assert_eq!(nh.col_name(1), None);
        assert_eq!(nh.col_name(2), Some("col_1@col_2"));
        assert_eq!(nh.col_name(3), Some("Name"));
        assert_eq!(nh.resolve_col_by_name("Name", &v_after.col_order), Some(3));
        assert_eq!(v_after.col_order, vec![0, 2, 3]);

        // Duplicate phys_col in col_order: keep_source = false omits ALL occurrences
        let mut t_dup = DataTable::from_reader(
            b"id\tattr\n1\tA=10;B=20\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let mut v_dup = TableView::initial(&t_dup);
        v_dup.col_order = vec![0, 1, 0, 1];
        let (v_dup_out, _) = apply_unpack(&mut t_dup, &v_dup, 1, Some(&["A".into()]), false).unwrap();
        assert_eq!(v_dup_out.col_order, vec![0, 2, 0]);

        // Atomic rollback when apply_col_order fails (e.g. enabled filter on hidden duplicate col)
        let mut t_rb = DataTable::from_reader(
            b"attr\tattr\nA=1;B=2\tA=3;B=4\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let mut v_rb = TableView::initial(&t_rb);
        v_rb.set_filter_rules(
            &t_rb,
            vec![FilterRule {
                expr: "$1 =~ \"A\"".into(),
                enabled: true,
                is_drilldown: false,
            }],
        )
        .unwrap();
        let err = apply_unpack(&mut t_rb, &v_rb, 0, Some(&["A".into()]), false).unwrap_err();
        assert!(matches!(err, OpsError::Expr(ExprError::HiddenDuplicateCol { .. })));
        assert_eq!(t_rb.num_cols(), 2);
        assert_eq!(t_rb.extra_col_count(), 0);
        assert_eq!(t_rb.headers(), Some(&["attr".into(), "attr".into()][..]));
    }

    #[test]
    fn disabled_filter_rule_does_not_abort_col_order_change_and_pipeline_unpack_flushes_prefix() {
        let t = DataTable::from_reader(
            b"a\ta\tb\n1\t2\tID=x;Name=y\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let mut v = TableView::initial(&t);
        v.filter_rules.push(FilterRule {
            expr: "$1 == 1".into(),
            enabled: false,
            is_drilldown: false,
        });
        // Hiding duplicate col $1 succeeds because rule is disabled; original expr preserved
        v.apply_col_order(&t, vec![2]).unwrap();
        assert_eq!(v.filter_rules[0].expr, "$1 == 1");
        assert!(!v.filter_rules[0].enabled);

        // run_pipeline flushes --unpack into cli_prefix_ops and shell-quotes cut/sort specs
        let t2 = DataTable::from_reader(
            b"my col\tattr\n1\tID=g1;Name=TP53\n2\tID=g2;Name=EGFR\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let (_pt, pv, _) = run_pipeline(
            t2,
            &[
                PipelineOp::Cut(CutSpec::Select(vec![
                    CutItem::Name("my col".into()),
                    CutItem::Name("attr".into()),
                ])),
                PipelineOp::Unpack {
                    col: Some(ColRef::Name("attr".into())),
                    keys: Some(vec!["ID".into()]),
                    keep: false,
                    sep: None,
                },
            ],
        )
        .unwrap();
        assert_eq!(
            pv.cli_prefix_ops,
            vec![
                PipelineOp::Cut(CutSpec::Select(vec![CutItem::Name("my col".into()), CutItem::Name("attr".into())])),
                PipelineOp::Unpack { col: Some(ColRef::Name("attr".into())), keys: Some(vec!["ID".into()]), keep: false, sep: None },
            ]
        );
    }

    #[test]
    fn materialize_transpose_matches_multi_col_and_single_col() {
        let t = DataTable::from_reader(
            b"a\tb\tc\n1\t2\t3\n4\t5\t6\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let mut v = TableView::initial(&t);
        v.col_order = vec![2, 0, 2];
        let tr = materialize_transpose(&t, &v).unwrap();
        assert_eq!(tr.num_rows(), 3);
        assert_eq!(tr.row_cells(0), vec!["c", "3", "6"]);
        assert_eq!(tr.row_cells(1), vec!["a", "1", "4"]);
        assert_eq!(tr.row_cells(2), vec!["c", "3", "6"]);
    }

    #[test]
    fn pipeline_freezes_nf_filter_before_unpack_and_cut_and_parses_sort_nf() {
        // 1. --filter '$NF =~ "TP53"' --unpack attributes:ID must keep the matched row (1 row, not 0)
        let t = DataTable::from_reader(
            b"chrom\tattributes\nchr1\tID=g1;Name=TP53\nchr2\tID=g2;Name=EGFR\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let (pt, pv, _) = run_pipeline(
            t,
            &[
                PipelineOp::Filter("$NF =~ \"TP53\"".into()),
                PipelineOp::Unpack {
                    col: Some(ColRef::Name("attributes".into())),
                    keys: Some(vec!["ID".into()]),
                    keep: false,
                    sep: None,
                },
            ],
        )
        .unwrap();
        assert_eq!(pv.row_indices.as_ref(), &[0]);
        assert_eq!(pt.cell(0, pv.col_order[1]), "g1");
        assert_eq!(pv.prefix_col_order, Some(pv.col_order.clone()));

        // 2. --filter '$NF =~ "TP53"' --cut 1 must freeze $NF filter before cut changes last col
        let t2 = DataTable::from_reader(
            b"chrom\tattributes\nchr1\tID=g1;Name=TP53\nchr2\tID=g2;Name=EGFR\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let (_, pv2, _) = run_pipeline(
            t2,
            &[
                PipelineOp::Filter("$NF =~ \"TP53\"".into()),
                PipelineOp::Cut(parse_cut_spec("1").unwrap()),
            ],
        )
        .unwrap();
        assert_eq!(pv2.row_indices.as_ref(), &[0]);
        assert_eq!(pv2.col_order, vec![0]);

        // 3. parse_sort_spec recognizes $NF as ColRef::Last
        let keys = parse_sort_spec(&["$NF:nr".into()]).unwrap();
        assert_eq!(
            keys,
            vec![SortKey {
                col: ColRef::Last,
                numeric: true,
                reverse: true,
            }]
        );
    }

    #[test]
    fn apply_unpack_vcf_info_pure_flags_and_missing_dot() {
        let raw = "##fileformat=VCFv4.2\n\
                   #CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n\
                   chr1\t100\t.\tA\tG\t50\tPASS\tSOMATIC\n\
                   chr1\t200\t.\tC\tT\t60\tPASS\tSOMATIC;DB\n\
                   chr1\t300\t.\tG\tA\t70\tPASS\t.\n";
        let mut table = DataTable::from_reader_with_format(
            raw.as_bytes(),
            false,
            crate::table::LoadOptions::default(),
            BioFormat::Vcf,
        )
        .unwrap();
        assert_eq!(table.bio_format(), BioFormat::Vcf);
        let view = TableView::initial(&table);
        let info_col = 7usize;

        let (next_view, created) = apply_unpack(&mut table, &view, info_col, None, false).unwrap();
        assert_eq!(created, vec!["SOMATIC", "DB"]);

        let somatic_col = next_view.col_order[7];
        let db_col = next_view.col_order[8];
        assert_eq!(table.cell(0, somatic_col), "true");
        assert_eq!(table.cell(0, db_col), "");
        assert_eq!(table.cell(1, somatic_col), "true");
        assert_eq!(table.cell(1, db_col), "true");
        assert_eq!(table.cell(2, somatic_col), "");
        assert_eq!(table.cell(2, db_col), "");
    }

    #[test]
    fn f02_duplicate_header_named_filter_preserves_binding_across_cut() {
        let raw = "a\ta\tid\nX\tY\tr0\nY\tX\tr1\n";
        let make_t = || {
            DataTable::from_reader(
                raw.as_bytes(),
                false,
                crate::table::LoadOptions::default(),
            )
            .unwrap()
        };

        // Reorder duplicate columns after `--filter '$a == "X"'`: must still keep r0 (not r1).
        let ops_reorder = vec![
            PipelineOp::Filter("$a == \"X\"".into()),
            PipelineOp::Cut(parse_cut_spec("2,1,3").unwrap()),
        ];
        let (t1, v1, _) = run_pipeline(make_t(), &ops_reorder).unwrap();
        assert_eq!(v1.row_indices.as_ref(), &[0]);
        assert_eq!(t1.cell(v1.row_indices[0] as usize, 2), "r0");

        // Hide the leftmost `a` after `--filter '$a == "X"'`: must freeze r0.
        let ops_hide = vec![
            PipelineOp::Filter("$a == \"X\"".into()),
            PipelineOp::Cut(parse_cut_spec("2,3").unwrap()),
        ];
        let (t2, v2, _) = run_pipeline(make_t(), &ops_hide).unwrap();
        assert_eq!(v2.row_indices.as_ref(), &[0]);
        assert_eq!(t2.cell(v2.row_indices[0] as usize, 2), "r0");

        // R1 (F02): sorting by hidden duplicate `a` (phys 0) then showing the second `a` (phys 1)
        // must NEVER silently rebind the sort key to `id` (phys 2); it must atomically reject the
        // ambiguous layout change and keep the original sort/rows intact.
        let sort_tbl = DataTable::from_reader(
            b"a\ta\tid\n2\t0\tA\n1\t9\tB\n".as_slice(),
            false,
            crate::table::LoadOptions::default(),
        )
        .unwrap();
        let mut sv = TableView::initial(&sort_tbl);
        sv.apply_col_order(&sort_tbl, vec![2]).unwrap(); // `:cut id`
        sv.set_sort(
            &sort_tbl,
            Some(vec![SortKey {
                col: ColRef::Name("a".into()),
                numeric: false,
                reverse: false,
            }]),
        )
        .unwrap();
        assert_eq!(sv.row_indices.as_ref(), &[1, 0]);
        let err = sv.apply_col_order(&sort_tbl, vec![2, 1]).unwrap_err();
        assert!(matches!(
            err,
            OpsError::Expr(ExprError::HiddenDuplicateCol { .. })
        ));
        assert_eq!(sv.col_order, vec![2]);
        assert_eq!(sv.row_indices.as_ref(), &[1, 0]);
        assert_eq!(
            sv.sort_spec.as_deref().map(|k| &k[0].col),
            Some(&ColRef::Name("a".into()))
        );
    }

    #[test]
    fn f03_at_file_undo_beyond_row_cache_preserves_historical_snapshot() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let panel = std::env::temp_dir().join(format!("vitab_f03_{}_{nanos}.txt", std::process::id()));
        std::fs::write(&panel, "A\n").unwrap();

        let mut table = DataTable::from_reader(
            b"gene\nA\nB\n".as_slice(),
            false,
            crate::table::LoadOptions::default(),
        )
        .unwrap();
        let initial = TableView::initial(&table);
        let mut history = HistoryStack::new(initial, (0, 0));

        // Filter using `@panel` while panel == "A"
        let mut filtered = history.current_view().clone();
        filtered
            .set_filter_rules(
                &table,
                vec![FilterRule {
                    expr: format!("$gene in @{}:$1", panel.display()),
                    enabled: true,
                    is_drilldown: false,
                }],
            )
            .unwrap();
        assert_eq!(filtered.row_indices.as_ref(), &[0]);
        history.push(filtered, (0, 0));

        // Push 20 wrap toggles to evict early frames from the 16-frame row cache.
        for _ in 0..20 {
            let mut next = history.current_view().clone();
            next.wrap = !next.wrap;
            history.push(next, (0, 0));
        }

        // Mutate panel to "B", then delete it entirely.
        std::fs::write(&panel, "B\n").unwrap();
        for _ in 0..18 {
            assert!(history.undo(&mut table));
            assert_eq!(
                history.current_view().row_indices.as_ref(),
                &[0],
                "F03 undo must still restore historical 'A' even after panel.txt changed to 'B'"
            );
        }
        let _ = std::fs::remove_file(&panel);
        assert!(history.undo(&mut table));
        assert_eq!(
            history.current_view().row_indices.as_ref(),
            &[0],
            "F03 undo must still restore historical 'A' even after panel.txt was deleted"
        );

        // R2-A4: Popping the last `@file` rule clears stale snapshots from TableView.
        let mut popped = history.current_view().clone();
        assert!(!popped.file_list_snapshots.is_empty());
        popped
            .set_filter_rules_preserving_snapshots(&table, Vec::new())
            .unwrap();
        assert!(
            popped.file_list_snapshots.is_empty(),
            "popping last @file rule must clear stale file_list_snapshots"
        );

        // R2-A5: `can_cleanly_pop_drilldown` must return false when a non-drilldown filter was
        // inserted above a drilldown rule.
        let mut dd_hist = HistoryStack::new(TableView::initial(&table), (0, 0));
        let mut dd1 = dd_hist.current_view().clone();
        dd1.push_drilldown(&table, "$gene == \"A\"".to_string()).unwrap();
        dd_hist.push(dd1, (0, 0));
        assert!(dd_hist.can_cleanly_pop_drilldown());
        let mut reordered = dd_hist.current_view().clone();
        reordered
            .set_filter_rules(
                &table,
                vec![
                    FilterRule {
                        expr: "$gene != \"Z\"".to_string(),
                        enabled: true,
                        is_drilldown: false,
                    },
                    FilterRule {
                        expr: "$gene == \"A\"".to_string(),
                        enabled: true,
                        is_drilldown: true,
                    },
                ],
            )
            .unwrap();
        dd_hist.push(reordered, (0, 0));
        assert!(
            !dd_hist.can_cleanly_pop_drilldown(),
            "must not wipe reordered non-drilldown filter when popping drilldown"
        );
    }

    #[test]
    fn apply_unpack_idempotent_reuse_hidden_reshow_and_key_at_source_collision() {
        let raw = "seqid\ttype\tattributes\n\
                   chr7\tmRNA\tID=r1;gene=ROS1;Name=NM_1;type=tx\n\
                   chr2\texon\tID=r2;gene=ALK;Name=NM_2;type=ex\n";
        let mut t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let v0 = TableView::initial(&t);

        // 1. First unpack: `+attributes:gene,Name` -> creates #4 `gene` and #5 `Name` (no prefix)
        let (v1, names1) = apply_unpack(
            &mut t,
            &v0,
            2,
            Some(&["gene".into(), "Name".into()]),
            true,
        )
        .unwrap();
        assert_eq!(names1, vec!["gene", "Name"]);
        assert_eq!(t.extra_col_count(), 2);
        assert_eq!(t.unpack_source_name(3).as_deref(), Some("attributes"));
        assert_eq!(t.unpack_source_name(4).as_deref(), Some("attributes"));

        // 2. Hide `Name` (#4) via cut
        let mut v2 = v1.clone();
        v2.apply_col_order(&t, vec![0, 1, 2, 3]).unwrap();

        // 3. Re-unpack `+attributes:gene,ID,Name,type`:
        //    - `gene` (visible) & `Name` (hidden) MUST be reused (no duplicates, no `gene@attributes`!)
        //    - `ID` is new without collision -> `ID`
        //    - `type` collides with original #2 `type` -> `type@attributes`
        let (v3, names3) = apply_unpack(
            &mut t,
            &v2,
            2,
            Some(&["gene".into(), "ID".into(), "Name".into(), "type".into()]),
            true,
        )
        .unwrap();
        assert_eq!(names3, vec!["gene", "ID", "Name", "type@attributes"]);
        assert_eq!(
            t.extra_col_count(),
            4,
            "must only add ID and type@attributes, not duplicate gene/Name"
        );
        assert_eq!(v3.col_order, vec![0, 1, 2, 3, 5, 4, 6]);
        assert_eq!(t.col_name(6), Some("type@attributes"));
        assert_eq!(t.unpack_source_name(6).as_deref(), Some("attributes"));
    }

    #[test]
    fn batched_unpack_keeps_physical_order_and_only_counts_visible_keys() {
        let mut table = DataTable::from_owned(
            Some(vec!["id".into(), "attr".into()]),
            (0..4100).map(|row| {
                let value = match row {
                    4095 => "ID=before;ID=duplicate;hidden=only-before".into(),
                    4096 => "ID=after".into(),
                    _ => format!("ID={row}"),
                };
                vec![row.to_string(), value]
            }).collect(), b'\t', None,
        );
        let mut view = TableView::initial(&table);
        view.set_filter_rules(&table, vec![FilterRule {
            expr: "$id >= 4096".into(), enabled: true, is_drilldown: false,
        }]).unwrap();
        let result = apply_unpack_detailed(
            &mut table, &view, 1, Some(&["ID".into(), "hidden".into()]), true, Some((b';', b'=')),
        ).unwrap();
        assert_eq!(result.zero_visible_match_keys, ["hidden"]);
        assert_eq!(table.cell(4095, 2), "before,duplicate");
        assert_eq!(table.cell(4096, 2), "after");
        assert_eq!(table.cell(4099, 2), "4099");
        assert_eq!(table.cell(4095, 3), "only-before");
        assert_eq!(table.cell(4096, 3), "");
    }

    #[test]
    fn apply_unpack_strict_key_validation_suggestions_non_kv_and_filtered_zero_hits() {
        let raw = "seqid\ttype\tattributes\n\
                   chr7\texon\tID=e1;gene=EGFR;empty_k=\n\
                   chr2\tCDS\tID=c1;gene=ALK;product=ALK_protein\n";
        let mut t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let v0 = TableView::initial(&t);

        // 1. Typo / case-mismatch single key fails atomically with `did you mean` and no table mutation.
        let err_case = apply_unpack(&mut t, &v0, 2, Some(&["Gene".into()]), false).unwrap_err();
        let msg_case = err_case.to_string();
        assert!(
            msg_case.contains("key 'Gene' not found in 'attributes'")
                && msg_case.contains("did you mean 'gene'"),
            "unexpected error: {msg_case}"
        );
        assert_eq!(t.extra_col_count(), 0);

        // 2. Multi-key partial miss fails atomically (does not create `gene` half-way).
        let err_multi =
            apply_unpack(&mut t, &v0, 2, Some(&["gene".into(), "prodct".into()]), true)
                .unwrap_err();
        assert!(err_multi.to_string().contains("did you mean 'product'"));
        assert_eq!(t.extra_col_count(), 0);

        // 3. Plain non-KV column with explicit key matching a cell value MUST NOT fabricate "true"!
        let err_non_kv =
            apply_unpack(&mut t, &v0, 0, Some(&["chr7".into()]), true).unwrap_err();
        assert!(
            matches!(err_non_kv, OpsError::UnpackEmpty { .. }),
            "expected UnpackEmpty on non-KV col, got: {err_non_kv}"
        );
        assert_eq!(t.extra_col_count(), 0);

        // 4. Empty-value KV key (`empty_k=`) counts as present and succeeds!
        let (v_empty_val, names) =
            apply_unpack(&mut t, &v0, 2, Some(&["empty_k".into()]), true).unwrap();
        assert_eq!(names, vec!["empty_k"]);
        assert_eq!(v_empty_val.col_order.len(), 4);

        // 5. Filtered view where key exists in full table (`product` on CDS) but has 0 hits in
        //    filtered rows (`exon`): succeeds and reports `zero_visible_match_keys = ["product"]`.
        let mut v_filt = TableView::initial(&t);
        v_filt
            .set_filter_rules(
                &t,
                vec![FilterRule {
                    expr: "$type == \"exon\"".into(),
                    enabled: true,
                    is_drilldown: false,
                }],
            )
            .unwrap();
        let outcome =
            apply_unpack_detailed(&mut t, &v_filt, 2, Some(&["product".into()]), true, None)
                .unwrap();
        assert_eq!(outcome.col_names, vec!["product"]);
        assert_eq!(outcome.zero_visible_match_keys, vec!["product"]);
    }

    #[test]
    fn sort_chained_flags_braced_cols_k_range_rejection_and_empty_cut_pipeline() {
        // 1. `:sort maf:n:r`, `${chr:pos}:n:r`, `${a,b}:nr` parse cleanly!
        let k1 = parse_sort_spec(&["maf:n:r".into()]).unwrap();
        assert_eq!(k1.len(), 1);
        assert_eq!(k1[0].col, ColRef::Name("maf".into()));
        assert!(k1[0].numeric && k1[0].reverse);

        let k2 = parse_sort_spec(&["${chr:pos}:n:r,${a,b}:nr".into()]).unwrap();
        assert_eq!(k2.len(), 2);
        assert_eq!(k2[0].col, ColRef::Name("chr:pos".into()));
        assert!(k2[0].numeric && k2[0].reverse);
        assert_eq!(k2[1].col, ColRef::Name("a,b".into()));
        assert!(k2[1].numeric && k2[1].reverse);

        // 2. Multi-column `-k1,3` rejected (while `-k1,1nr` stays accepted)
        assert!(parse_sort_spec(&["-k1,1nr".into()]).is_ok());
        let err_k = parse_sort_spec(&["-k1,3".into()]).unwrap_err().to_string();
        assert!(err_k.contains("not supported"), "got: {err_k}");

        // 3. Unsupported sort modifier lists valid modifiers
        let err_mod = parse_sort_spec(&["maf:d".into()]).unwrap_err().to_string();
        assert!(err_mod.contains("'n'/'g'") && err_mod.contains("'r'"), "got: {err_mod}");

        // 4. `run_pipeline` rejects `--cut` excluding all columns, and `UnknownColumn` suggests typo
        let raw = "gene\tmaf\nEGFR\t0.1\n";
        let t1 = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let err_cut = run_pipeline(
            t1,
            &[PipelineOp::Cut(CutSpec::Exclude(vec![CutItem::Range(1, 2)]))],
        )
        .unwrap_err()
        .to_string();
        assert!(err_cut.contains("excluded all columns"), "got: {err_cut}");

        let t2 = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let err_unk = run_pipeline(
            t2,
            &[PipelineOp::Cut(CutSpec::Select(vec![CutItem::Name("gnee".into())]))],
        )
        .unwrap_err()
        .to_string();
        assert!(err_unk.contains("did you mean 'gene'?"), "got: {err_unk}");
    }

    #[test]
    fn r1_unpack_dialect_aware_origin_and_filtered_view_has_kv_scope() {
        // C1-A: Re-unpacking the same `(source_phys_col, kv_key)` with a different `-s` dialect
        // must NOT reuse the stale column from the previous dialect!
        let raw = "id\tmixed\n1\ta=1,b=2;c=3\n2\ta=10,b=20;c=30\n";
        let mut t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let v0 = TableView::initial(&t);
        let out1 = apply_unpack_detailed(
            &mut t,
            &v0,
            1,
            Some(&["a".into()]),
            true,
            Some((b';', b'=')),
        )
        .unwrap();
        let col_semi = out1.view.col_order[2];
        assert_eq!(t.cell(0, col_semi), "1,b=2");

        let out2 = apply_unpack_detailed(
            &mut t,
            &out1.view,
            1,
            Some(&["a".into()]),
            true,
            Some((b',', b'=')),
        )
        .unwrap();
        let col_comma = out2.view.col_order[2];
        assert_ne!(col_comma, col_semi, "different dialect must create a distinct column");
        assert_eq!(t.cell(0, col_comma), "1");

        // H2-A: Sequential filter rules infer `has_kv` dialect on surviving rows (rows 200..205),
        // even when rows 0..200 of the full table are non-KV `"none"`.
        let mut lines = String::from("keep\txref\n");
        for _ in 0..205 {
            lines.push_str("no\tnone\n");
        }
        for i in 1..=5 {
            lines.push_str(&format!("yes\tGeneID:{i},MIM:900{i}\n"));
        }
        let t_big = DataTable::from_reader(lines.as_bytes(), false, LoadOptions::default()).unwrap();
        let mut v_big = TableView::initial(&t_big);
        v_big
            .set_filter_rules(
                &t_big,
                vec![
                    FilterRule {
                        expr: "$keep == \"yes\"".into(),
                        enabled: true,
                        is_drilldown: false,
                    },
                    FilterRule {
                        expr: "has_kv($xref, \"GeneID\", \"3\")".into(),
                        enabled: true,
                        is_drilldown: true,
                    },
                ],
            )
            .unwrap();
        assert_eq!(v_big.row_indices.len(), 1);
        assert_eq!(t_big.cell(v_big.row_indices[0] as usize, 1), "GeneID:3,MIM:9003");
    }

    #[test]
    fn clean_zero_rows_one_empty_col_and_pipeline_cli_no_duplication() {
        // R1-A HIGH-1: `:clean` / `--clean` on a 0-row view must skip and preserve all columns.
        let t = DataTable::from_reader(
            b"gene\tscore\tnote\nTP53\t1.0\t\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let mut empty_view = TableView::initial(&t);
        empty_view
            .set_filter_rules(
                &t,
                vec![FilterRule {
                    expr: "$gene == \"NONEXISTENT\"".into(),
                    enabled: true,
                    is_drilldown: false,
                }],
            )
            .unwrap();
        assert!(empty_view.row_indices.is_empty());
        let out = clean_empty_columns(&t, &empty_view);
        assert!(out.skipped_no_rows);
        assert_eq!(out.kept_col_order, vec![0, 1, 2]);
        assert!(out.hidden_col_names.is_empty());
        assert!(format_clean_report(&out, false).contains("skipped"));
        assert!(format_clean_report(&out, true).contains("skipped"));

        // R1-A LOW-1: 1-column all-empty table reports sole empty col accurately.
        let t_one = DataTable::from_reader(
            b"empty_col\nNA\n\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let out_one = clean_empty_columns(&t_one, &TableView::initial(&t_one));
        assert!(out_one.kept_fallback_first);
        assert!(format_clean_report(&out_one, true).contains("sole col is empty/NA"));
        assert!(format_clean_report(&out_one, false).contains("sole col is empty/NA"));

        // R1-A HIGH-2: `--filter ... --clean` freezes pending filter into `cli_prefix_ops` once
        // with zero duplication in `filter_rules` / `:cli`.
        let (_, view, _, reports) = run_pipeline_with_reports(
            t,
            &[
                PipelineOp::Filter("$score > 0.5".into()),
                PipelineOp::Clean,
            ],
        )
        .unwrap();
        assert_eq!(reports.len(), 1);
        assert!(view.filter_rules.is_empty(), "pending filter must be frozen into cli_prefix_ops");
        assert!(view.sort_spec.is_none());
        assert_eq!(
            view.cli_prefix_ops,
            vec![PipelineOp::Filter("$score > 0.5".into()), PipelineOp::Clean]
        );
        assert_eq!(view.col_order, vec![0, 1]);

        // R2-A MEDIUM-4: When `--clean` hides 0 cols (or skips on 0 visible rows), prior
        // `--filter` stays live & editable in `filter_rules` instead of being frozen!
        let t_full = DataTable::from_reader(
            b"gene\tscore\nTP53\t1.0\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let (_, v_noop, _, r_noop) = run_pipeline_with_reports(
            t_full,
            &[
                PipelineOp::Filter("$gene == \"TYPO\"".into()),
                PipelineOp::Clean,
            ],
        )
        .unwrap();
        assert_eq!(r_noop.len(), 1);
        assert!(r_noop[0].contains("skipped"));
        assert!(v_noop.cli_prefix_ops.is_empty());
        assert_eq!(v_noop.filter_rules.len(), 1);
    }
}
