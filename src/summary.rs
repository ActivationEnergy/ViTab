use std::borrow::Cow;
use std::collections::HashMap;

use crate::expr::escape_filter_str;
use crate::table::{DataTable, parse_f64_or_nan};

const FREQ_TOP_LIMIT: usize = 500;
const HIST_BIN_COUNT: usize = 10;

/// Descriptive summary statistics for a finite numeric column.
#[derive(Debug, Clone, PartialEq)]
pub struct NumericStats {
    pub min: f64,
    pub p25: f64,
    pub median: f64,
    pub mean: f64,
    pub sd: f64,
    pub p75: f64,
    pub max: f64,
}

/// Filter condition represented by a frequency row or histogram bin.
#[derive(Debug, Clone, PartialEq)]
pub enum FreqFilterKind {
    ExactValue(String),
    IsNa,
    NumericBin {
        lo: f64,
        hi: f64,
        hi_inclusive: bool,
    },
}

/// Single entry in a frequency table or histogram bin list.
#[derive(Debug, Clone, PartialEq)]
pub struct FreqItem {
    pub label: String,
    pub count: usize,
    pub pct: f64,
    pub filter_kind: FreqFilterKind,
}

/// Single-column summary statistics, frequency top-N table, and histogram bins.
#[derive(Debug, Clone, PartialEq)]
pub struct ColSummary {
    pub phys_col: usize,
    pub col_label: String,
    pub total_rows: usize,
    pub non_na: usize,
    pub na_count: usize,
    pub unique_count: usize,
    pub truncated_freq: bool,
    pub prefer_frequency: bool,
    pub is_chrom_col: bool,
    pub numeric: Option<NumericStats>,
    pub freq_top: Vec<FreqItem>,
    pub hist_bins: Vec<FreqItem>,
}

/// Aggregation function supported by `:group`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AggFn {
    Mean,
    Median,
    Min,
    Max,
    Sum,
}

impl AggFn {
    /// Parses a group aggregation function name (`mean`/`avg`, `median`/`med`, `min`, `max`, `sum`).
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "mean" | "avg" => Some(Self::Mean),
            "median" | "med" => Some(Self::Median),
            "min" => Some(Self::Min),
            "max" => Some(Self::Max),
            "sum" => Some(Self::Sum),
            _ => None,
        }
    }

    /// Returns the canonical lowercase function name.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Mean => "mean",
            Self::Median => "median",
            Self::Min => "min",
            Self::Max => "max",
            Self::Sum => "sum",
        }
    }
}

/// Specification of a single numeric column aggregation in `:group`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GroupAggSpec {
    pub phys_col: usize,
    pub label: String,
    pub func: AggFn,
}

/// Single group row returned by [`compute_group_summary`].
#[derive(Debug, Clone, PartialEq)]
pub struct GroupRow {
    pub key: String,
    pub count: usize,
    pub pct: f64,
    pub is_na: bool,
    pub aggs: Vec<Option<f64>>,
}

/// Group-by frequency and numeric aggregation summary (capped at 500 groups).
#[derive(Debug, Clone, PartialEq)]
pub struct GroupSummary {
    pub group_col: usize,
    pub group_label: String,
    pub is_chrom_col: bool,
    pub agg_headers: Vec<String>,
    pub rows: Vec<GroupRow>,
    pub total_rows: usize,
    pub total_groups: usize,
}

/// Computes the complete summary over `row_indices`, including exact text frequencies.
pub fn compute_col_summary(
    table: &DataTable,
    row_indices: &[u32],
    phys_col: usize,
    col_label: String,
) -> ColSummary {
    column_summary(table, row_indices, phys_col, col_label, false).0
}

/// Returns the initial modal summary and whether its exact frequencies are deferred.
pub(crate) fn initial_col_summary(
    table: &DataTable,
    row_indices: &[u32],
    phys_col: usize,
    col_label: String,
) -> (ColSummary, bool) {
    column_summary(table, row_indices, phys_col, col_label, true)
}

fn column_summary(
    table: &DataTable,
    row_indices: &[u32],
    phys_col: usize,
    col_label: String,
    defer_float_frequencies: bool,
) -> (ColSummary, bool) {
    let total_rows = row_indices.len();
    let name = table.col_name(phys_col);
    let is_chrom_col = name.is_some_and(is_chrom_col_name);
    let is_known_discrete_col = is_chrom_col
        || name.is_some_and(|name| {
            matches!(name.trim().to_ascii_lowercase().as_str(), "phase" | "strand")
        });
    let cached_nums = table.cached_numeric_col(phys_col);
    let mut frequency = (!defer_float_frequencies || is_known_discrete_col).then(HashMap::new);
    let mut na_count = 0;
    let mut non_finite = 0;
    let mut nums = Vec::new();
    for &row_idx in row_indices {
        let row = row_idx as usize;
        let value = table.cell(row, phys_col);
        if table.is_na(&value) {
            na_count += 1;
            continue;
        }
        let number = cached_nums
            .as_ref()
            .and_then(|nums| nums.get(row).copied())
            .unwrap_or_else(|| parse_f64_or_nan(&value));
        if number.is_finite() {
            nums.push(number);
        } else {
            non_finite += 1;
        }
        if let Some(frequency) = &mut frequency {
            *frequency.entry(value).or_default() += 1;
        }
    }

    let (numeric, hist_bins, all_integers) = if !nums.is_empty() && nums.len() >= non_finite {
        nums.sort_unstable_by(f64::total_cmp);
        let all_integers = nums.iter().all(|v| v.fract() == 0.0 && v.abs() < 1e15);
        let stats = compute_numeric_stats(&nums);
        let bins = build_hist_bins(&nums, stats.min, stats.max, all_integers);
        (Some(stats), bins, all_integers)
    } else {
        (None, Vec::new(), false)
    };

    let frequencies_pending = frequency.is_none()
        && !hist_bins.is_empty()
        && non_finite == 0
        && !all_integers;
    let mut summary = ColSummary {
        phys_col,
        col_label,
        total_rows,
        non_na: total_rows - na_count,
        na_count,
        unique_count: 0,
        truncated_freq: false,
        prefer_frequency: false,
        is_chrom_col,
        numeric,
        freq_top: Vec::new(),
        hist_bins,
    };
    if let Some(frequency) = frequency {
        set_col_frequencies(&mut summary, frequency);
    } else if !frequencies_pending {
        load_col_frequencies(table, row_indices, &mut summary);
    }
    summary.prefer_frequency = summary.hist_bins.is_empty()
        || non_finite > 0
        || (all_integers && summary.unique_count <= 25)
        || is_known_discrete_col;
    (summary, frequencies_pending)
}

pub(crate) fn load_col_frequencies(
    table: &DataTable,
    row_indices: &[u32],
    summary: &mut ColSummary,
) {
    let mut frequency = HashMap::new();
    for &row in row_indices {
        let value = table.cell(row as usize, summary.phys_col);
        if !table.is_na(&value) {
            *frequency.entry(value).or_default() += 1;
        }
    }
    set_col_frequencies(summary, frequency);
}

fn set_col_frequencies(summary: &mut ColSummary, frequency: HashMap<Cow<'_, str>, usize>) {
    summary.unique_count = frequency.len();
    summary.truncated_freq = summary.unique_count > FREQ_TOP_LIMIT;
    summary.freq_top = build_freq_top(frequency, summary.na_count, summary.total_rows);
}

/// Computes group-by counts and optional numeric aggregations over `row_indices`, sorted by
/// descending count and capped at 500 groups.
pub fn compute_group_summary(
    table: &DataTable,
    row_indices: &[u32],
    group_col: usize,
    group_label: String,
    aggs: &[GroupAggSpec],
) -> GroupSummary {
    let agg_headers: Vec<String> = aggs
        .iter()
        .map(|a| format!("{}:{}", a.label, a.func.as_str()))
        .collect();
    let total_rows = row_indices.len();
    let is_chrom_col = table.col_name(group_col).is_some_and(is_chrom_col_name);
    if total_rows == 0 || group_col >= table.num_cols() {
        return GroupSummary {
            group_col,
            group_label,
            is_chrom_col,
            agg_headers,
            rows: Vec::new(),
            total_rows,
            total_groups: 0,
        };
    }

    let numeric_cols: Vec<_> = aggs.iter().map(|a| table.numeric_col(a.phys_col)).collect();

    /// O(1)-memory streaming accumulator for Mean/Sum/Min/Max; only Median keeps values.
    enum AggAcc {
        Mean { count: usize, mean: f64 },
        Sum { any: bool, sum: f64 },
        Min(Option<f64>),
        Max(Option<f64>),
        Median(Vec<f64>),
    }

    impl AggAcc {
        fn new(func: AggFn) -> Self {
            match func {
                AggFn::Mean => Self::Mean { count: 0, mean: 0.0 },
                AggFn::Sum => Self::Sum { any: false, sum: 0.0 },
                AggFn::Min => Self::Min(None),
                AggFn::Max => Self::Max(None),
                AggFn::Median => Self::Median(Vec::new()),
            }
        }

        #[inline]
        fn push(&mut self, v: f64) {
            match self {
                Self::Mean { count, mean } => {
                    *count += 1;
                    let delta = v - *mean;
                    if delta.is_finite() {
                        *mean += delta / (*count as f64);
                    } else {
                        *mean = (*mean * ((*count - 1) as f64 / *count as f64))
                            + (v / (*count as f64));
                    }
                }
                Self::Sum { any, sum } => {
                    *any = true;
                    *sum += v;
                }
                Self::Min(cur) => {
                    *cur = Some(match *cur {
                        Some(m) => m.min(v),
                        None => v,
                    });
                }
                Self::Max(cur) => {
                    *cur = Some(match *cur {
                        Some(m) => m.max(v),
                        None => v,
                    });
                }
                Self::Median(vals) => vals.push(v),
            }
        }

        fn finish(self) -> Option<f64> {
            match self {
                Self::Mean { count, mean } => (count > 0).then_some(mean),
                Self::Sum { any, sum } => any.then_some(sum),
                Self::Min(v) | Self::Max(v) => v,
                Self::Median(mut vals) => {
                    if vals.is_empty() {
                        return None;
                    }
                    let n = vals.len();
                    let mid = n / 2;
                    if n % 2 == 1 {
                        let (_, &mut med, _) = vals.select_nth_unstable_by(mid, f64::total_cmp);
                        Some(med)
                    } else {
                        let (left, &mut hi, _) = vals.select_nth_unstable_by(mid, f64::total_cmp);
                        let lo = left
                            .iter()
                            .copied()
                            .fold(f64::NEG_INFINITY, f64::max);
                        let diff = hi - lo;
                        Some(if diff.is_finite() {
                            lo + 0.5 * diff
                        } else {
                            lo * 0.5 + hi * 0.5
                        })
                    }
                }
            }
        }
    }

    struct Bucket {
        count: usize,
        is_na: bool,
        accs: Vec<AggAcc>,
    }

    impl Bucket {
        fn new(is_na: bool, aggs: &[GroupAggSpec]) -> Self {
            Self {
                count: 0,
                is_na,
                accs: aggs.iter().map(|a| AggAcc::new(a.func)).collect(),
            }
        }
    }

    // Preserve the visible row order for floating-point accumulation.
    let mut groups: HashMap<String, Bucket> = HashMap::new();
    let mut na_bucket: Option<Bucket> = None;
    for &row_idx in row_indices {
        let cell = table.cell(row_idx as usize, group_col);
        let s = cell.as_ref();
        let bucket = if table.is_na(s) {
            na_bucket.get_or_insert_with(|| Bucket::new(true, aggs))
        } else if let Some(existing) = groups.get_mut(s) {
            existing
        } else {
            groups
                .entry(cell.into_owned())
                .or_insert_with(|| Bucket::new(false, aggs))
        };
        bucket.count += 1;
        for (i, num_col) in numeric_cols.iter().enumerate() {
            if let Some(&v) = num_col.get(row_idx as usize)
                && v.is_finite()
            {
                bucket.accs[i].push(v);
            }
        }
    }

    let total_f = total_rows as f64;
    let mut rows = Vec::with_capacity(groups.len() + usize::from(na_bucket.is_some()));

    let finish_bucket = |key: String, b: Bucket| -> GroupRow {
        let computed = b.accs.into_iter().map(AggAcc::finish).collect();
        GroupRow {
            key,
            count: b.count,
            pct: (b.count as f64) * 100.0 / total_f,
            is_na: b.is_na,
            aggs: computed,
        }
    };

    for (key, b) in groups {
        rows.push(finish_bucket(key, b));
    }
    if let Some(b) = na_bucket {
        rows.push(finish_bucket("<NA>".to_string(), b));
    }

    rows.sort_by(|a, b| {
        b.count
            .cmp(&a.count)
            .then_with(|| a.key.cmp(&b.key))
            .then_with(|| b.is_na.cmp(&a.is_na))
    });
    let total_groups = rows.len();
    rows.truncate(FREQ_TOP_LIMIT);

    GroupSummary {
        group_col,
        group_label,
        is_chrom_col,
        agg_headers,
        rows,
        total_rows,
        total_groups,
    }
}

/// Builds a filter expression combining the selected frequency or histogram drill-down items with `||`.
pub fn build_drilldown_filter(col_expr_ref: &str, selected: &[&FreqFilterKind]) -> String {
    if selected.is_empty() {
        return String::new();
    }

    let mut parts = Vec::with_capacity(selected.len());
    for &kind in selected {
        match kind {
            FreqFilterKind::ExactValue(val) => {
                parts.push(format!("{col_expr_ref} == \"{}\"", escape_filter_str(val)));
            }
            FreqFilterKind::IsNa => {
                parts.push(format!("is_na({col_expr_ref})"));
            }
            FreqFilterKind::NumericBin {
                lo,
                hi,
                hi_inclusive,
            } => {
                let lo_str = format_exact_f64(*lo);
                let hi_str = format_exact_f64(*hi);
                let upper_op = if *hi_inclusive { "<=" } else { "<" };
                parts.push(format!(
                    "({col_expr_ref} >= {lo_str} && {col_expr_ref} {upper_op} {hi_str})"
                ));
            }
        }
    }
    parts.join(" || ")
}

/// Builds a negated filter expression excluding all rows matching `selected` items.
pub fn build_exclude_filter(col_expr_ref: &str, selected: &[&FreqFilterKind]) -> String {
    match selected {
        [] => String::new(),
        [FreqFilterKind::ExactValue(val)] => {
            format!("{col_expr_ref} != \"{}\"", escape_filter_str(val))
        }
        [FreqFilterKind::IsNa] => format!("!is_na({col_expr_ref})"),
        _ => format!("!({})", build_drilldown_filter(col_expr_ref, selected)),
    }
}

fn build_freq_top(
    freq_map: HashMap<Cow<'_, str>, usize>,
    na_count: usize,
    total_rows: usize,
) -> Vec<FreqItem> {
    let total_f = total_rows as f64;
    let mut entries: Vec<_> = freq_map.into_iter().collect();
    let cmp_freq_entry =
        |a: &(Cow<'_, str>, usize), b: &(Cow<'_, str>, usize)| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0));

    if entries.len() > FREQ_TOP_LIMIT {
        entries.select_nth_unstable_by(FREQ_TOP_LIMIT, cmp_freq_entry);
        entries.truncate(FREQ_TOP_LIMIT);
    }
    entries.sort_unstable_by(cmp_freq_entry);

    let extra = usize::from(na_count > 0);
    let mut items = Vec::with_capacity(entries.len() + extra);
    for (val, count) in entries {
        let val = val.into_owned();
        items.push(FreqItem {
            label: val.clone(),
            count,
            pct: (count as f64) * 100.0 / total_f,
            filter_kind: FreqFilterKind::ExactValue(val),
        });
    }

    if na_count > 0 {
        items.push(FreqItem {
            label: "<NA>".to_string(),
            count: na_count,
            pct: (na_count as f64) * 100.0 / total_f,
            filter_kind: FreqFilterKind::IsNa,
        });
        items.sort_by(|a, b| {
            b.count
                .cmp(&a.count)
                .then_with(|| a.label.cmp(&b.label))
                .then_with(|| is_na_rank(&a.filter_kind).cmp(&is_na_rank(&b.filter_kind)))
        });
        items.truncate(FREQ_TOP_LIMIT);
    }

    items
}

fn is_na_rank(kind: &FreqFilterKind) -> u8 {
    match kind {
        FreqFilterKind::IsNa => 0,
        FreqFilterKind::ExactValue(_) => 1,
        FreqFilterKind::NumericBin { .. } => 2,
    }
}

fn compute_numeric_stats(sorted: &[f64]) -> NumericStats {
    let n = sorted.len();
    let min = sorted[0];
    let max = sorted[n - 1];

    let sum: f64 = sorted.iter().copied().sum();
    let mean = if sum.is_finite() {
        sum / (n as f64)
    } else {
        sorted.iter().map(|&x| x / (n as f64)).sum()
    };

    let sd = if n <= 1 {
        0.0
    } else {
        // Scale deviations by max_abs_dev so squaring never overflows to +inf on extreme floats
        // like [-1e200, 1e200] or [-1e308, 1e308].
        let max_abs_dev = sorted
            .iter()
            .map(|&x| (x - mean).abs())
            .fold(0.0_f64, f64::max);
        if max_abs_dev == 0.0 || !max_abs_dev.is_finite() {
            if max_abs_dev == 0.0 {
                0.0
            } else {
                // Fallback when `x - mean` itself overflows (e.g. min=-1e308, max=1e308, mean=0):
                // halve before differencing.
                let half_mean = mean * 0.5;
                let max_half = sorted
                    .iter()
                    .map(|&x| (x * 0.5 - half_mean).abs())
                    .fold(0.0_f64, f64::max);
                if max_half == 0.0 {
                    0.0
                } else {
                    let sq_sum: f64 = sorted
                        .iter()
                        .map(|&x| {
                            let d = (x * 0.5 - half_mean) / max_half;
                            d * d
                        })
                        .sum();
                    (max_half * (sq_sum / ((n - 1) as f64)).sqrt()) * 2.0
                }
            }
        } else {
            let sq_sum: f64 = sorted
                .iter()
                .map(|&x| {
                    let d = (x - mean) / max_abs_dev;
                    d * d
                })
                .sum();
            max_abs_dev * (sq_sum / ((n - 1) as f64)).sqrt()
        }
    };

    NumericStats {
        min,
        p25: quantile(sorted, 0.25),
        median: quantile(sorted, 0.50),
        mean,
        sd,
        p75: quantile(sorted, 0.75),
        max,
    }
}

fn quantile(sorted: &[f64], p: f64) -> f64 {
    let n = sorted.len();
    if n == 0 {
        return f64::NAN;
    }
    if n == 1 {
        return sorted[0];
    }
    let idx = p * ((n - 1) as f64);
    let lo = idx.floor() as usize;
    let hi = idx.ceil() as usize;
    let frac = idx - (lo as f64);
    let diff = sorted[hi] - sorted[lo];
    if diff.is_finite() {
        sorted[lo] + frac * diff
    } else {
        // Overflow-safe linear interpolation when `sorted[hi] - sorted[lo]` overflows f64.
        sorted[lo] * (1.0 - frac) + sorted[hi] * frac
    }
}

fn build_hist_bins(sorted: &[f64], min: f64, max: f64, all_integers: bool) -> Vec<FreqItem> {
    let non_na = sorted.len();
    if non_na == 0 {
        return Vec::new();
    }

    if min == max {
        let label = if all_integers {
            format!("[{}]", format_bin_bound(min))
        } else {
            format!("[{}, {}]", format_bin_bound(min), format_bin_bound(max))
        };
        return vec![FreqItem {
            label,
            count: non_na,
            pct: 100.0,
            filter_kind: FreqFilterKind::NumericBin {
                lo: min,
                hi: max,
                hi_inclusive: true,
            },
        }];
    }

    let use_log = min > 0.0 && (max / min) >= 1000.0;

    // Discrete integer columns (e.g. chrom 1..22, exon_number, age) use clean inclusive integer
    // bins `[lo, hi]` (or `[v]` when step == 1) so bin edges never show nonsensical decimals.
    if all_integers && !use_log {
        let span_int = (max - min) + 1.0;
        if span_int.is_finite() && span_int >= 1.0 {
            let step = (span_int / (HIST_BIN_COUNT as f64)).ceil().max(1.0);
            let mut ranges: Vec<(f64, f64)> = Vec::with_capacity(HIST_BIN_COUNT);
            let mut lo = min;
            while lo <= max && ranges.len() < HIST_BIN_COUNT {
                let hi = (lo + step - 1.0).min(max);
                ranges.push((lo, hi));
                lo += step;
            }
            let mut counts = vec![0usize; ranges.len()];
            for &v in sorted {
                let idx = (((v - min) / step).floor() as usize).min(ranges.len() - 1);
                counts[idx] += 1;
            }
            return ranges
                .into_iter()
                .zip(counts)
                .map(|((lo, hi), count)| {
                    let label = if lo == hi {
                        format!("[{}]", format_bin_bound(lo))
                    } else {
                        format!("[{}, {}]", format_bin_bound(lo), format_bin_bound(hi))
                    };
                    FreqItem {
                        label,
                        count,
                        pct: (count as f64) * 100.0 / (non_na as f64),
                        filter_kind: FreqFilterKind::NumericBin {
                            lo,
                            hi,
                            hi_inclusive: true,
                        },
                    }
                })
                .collect();
        }
    }

    // Keep boundaries monotonically non-decreasing in [min, max], and assign values using the
    // exact same `< hi` / `<= max` predicates that `build_drilldown_filter` generates.
    // For highly skewed positive distributions (e.g. p-values 1e-12..0.99 or allele frequencies),
    // switch automatically to log10-spaced bin edges.
    let mut edges = [0.0_f64; HIST_BIN_COUNT + 1];
    edges[0] = min;
    if use_log {
        let log_min = min.log10();
        let log_max = max.log10();
        let log_step = (log_max - log_min) / (HIST_BIN_COUNT as f64);
        for i in 1..HIST_BIN_COUNT {
            edges[i] = 10.0_f64
                .powf(log_min + log_step * (i as f64))
                .clamp(edges[i - 1], max);
        }
    } else {
        let span = max - min;
        let width = if span.is_finite() {
            span / (HIST_BIN_COUNT as f64)
        } else {
            (max / (HIST_BIN_COUNT as f64)) - (min / (HIST_BIN_COUNT as f64))
        };
        for i in 1..HIST_BIN_COUNT {
            edges[i] = (min + width * (i as f64)).clamp(edges[i - 1], max);
        }
    }
    edges[HIST_BIN_COUNT] = max;

    let mut counts = [0usize; HIST_BIN_COUNT];
    for &v in sorted {
        let mut bin = HIST_BIN_COUNT - 1;
        for i in 0..(HIST_BIN_COUNT - 1) {
            if v < edges[i + 1] {
                bin = i;
                break;
            }
        }
        counts[bin] += 1;
    }

    (0..HIST_BIN_COUNT)
        .map(|i| {
            let lo = edges[i];
            let hi = edges[i + 1];
            let hi_inclusive = i == HIST_BIN_COUNT - 1;
            let right_bracket = if hi_inclusive { ']' } else { ')' };
            let count = counts[i];
            FreqItem {
                label: format!(
                    "[{}, {}{}",
                    format_bin_bound(lo),
                    format_bin_bound(hi),
                    right_bracket
                ),
                count,
                pct: (count as f64) * 100.0 / (non_na as f64),
                filter_kind: FreqFilterKind::NumericBin {
                    lo,
                    hi,
                    hi_inclusive,
                },
            }
        })
        .collect()
}

fn format_exact_f64(v: f64) -> String {
    let normalized = if v == 0.0 { 0.0 } else { v };
    normalized.to_string()
}

fn format_bin_bound(v: f64) -> String {
    let normalized = if v == 0.0 { 0.0 } else { v };
    let abs = normalized.abs();
    if abs == 0.0 {
        return "0".to_string();
    }
    if !(1e-4..1e6).contains(&abs) {
        return format!("{normalized:.3e}");
    }
    let s = format!("{normalized:.4}");
    let trimmed = s.trim_end_matches('0').trim_end_matches('.');
    if trimmed == "-0" {
        "0".to_string()
    } else {
        trimmed.to_string()
    }
}

/// Returns `true` when `name` is a standard chromosome / contig column header.
pub fn is_chrom_col_name(name: &str) -> bool {
    matches!(
        name.trim().trim_start_matches('#').to_ascii_lowercase().as_str(),
        "chrom" | "chr" | "chromosome" | "seqid" | "seqname" | "contig" | "rname"
    )
}

/// Compares two frequency / group labels using chromosome-aware or natural numeric-aware order.
///
/// - When `chrom_aware` is `true`, canonical chromosomes sort in genomic order:
///   autosomes `1..N` numerically, then `X`, `Y`, `M`/`MT`, then unplaced/alt contigs in natural
///   order (supporting both bare `1`/`X`/`MT` and `chr1`/`chrX`/`chrM` prefixes).
/// - Otherwise, finite numbers compare numerically and general text compares with natural
///   numeric-chunk ordering (`exon2 < exon10`, `2 < 10`).
pub fn cmp_smart_label(a: &str, b: &str, chrom_aware: bool) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    if chrom_aware {
        let ka = parse_chrom_sort_key(a);
        let kb = parse_chrom_sort_key(b);
        let ord = ka
            .0
            .cmp(&kb.0)
            .then_with(|| ka.1.cmp(&kb.1))
            .then_with(|| cmp_natural(ka.2, kb.2));
        if ord != Ordering::Equal {
            return ord;
        }
        return a.cmp(b);
    }

    // Strict total order: finite numbers precede non-numeric strings so `slice::sort_by`
    // (Rust driftsort) can never observe a transitivity violation like `"2" < "1e2" < "1x" < "2"`.
    let pa = a.trim().parse::<f64>().ok().filter(|v| v.is_finite());
    let pb = b.trim().parse::<f64>().ok().filter(|v| v.is_finite());
    match (pa, pb) {
        (Some(na), Some(nb)) => na.total_cmp(&nb).then_with(|| a.cmp(b)),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => cmp_natural(a, b),
    }
}

/// Parses a chromosome label into `(tier, numeric_id, natural_rest)`:
/// - tier 0: canonical autosomes (`1`..`999`, `chr1`..`chr999`)
/// - tier 1: `X` / `chrX`
/// - tier 2: `Y` / `chrY`
/// - tier 3: `M` / `MT` / `chrM` / `chrMT`
/// - tier 4: other contigs/scaffolds (e.g. `chr1_random`, `GL000220.1`, `chrUn`)
fn parse_chrom_sort_key(raw: &str) -> (u8, u64, &str) {
    let s = raw.trim();
    // Compare ASCII bytes first so byte index 3 is guaranteed to be a UTF-8 char boundary.
    let body = if s.len() > 3 && s.as_bytes()[..3].eq_ignore_ascii_case(b"chr") {
        let rest = &s[3..];
        if rest
            .as_bytes()
            .first()
            .is_some_and(|b| b.is_ascii_digit() || matches!(b.to_ascii_uppercase(), b'X' | b'Y' | b'M' | b'U'))
        {
            rest
        } else {
            s
        }
    } else {
        s
    };

    if !body.is_empty() && body.bytes().all(|b| b.is_ascii_digit())
        && let Ok(n) = body.parse::<u64>()
    {
        return (0, n, "");
    }
    if body.eq_ignore_ascii_case("X") {
        return (1, 0, "");
    }
    if body.eq_ignore_ascii_case("Y") {
        return (2, 0, "");
    }
    if body.eq_ignore_ascii_case("M") || body.eq_ignore_ascii_case("MT") {
        return (3, 0, body);
    }
    (4, 0, body)
}

/// Natural alphanumeric comparator: digit runs compare by integer value, text runs compare
/// case-insensitively with exact-byte tie-breaking.
fn cmp_natural(a: &str, b: &str) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    let (mut ia, mut ib) = (0usize, 0usize);
    let mut tie_break = Ordering::Equal;

    while ia < ab.len() && ib < bb.len() {
        let da = ab[ia].is_ascii_digit();
        let db = bb[ib].is_ascii_digit();
        if da && db {
            let sa = ia;
            while ia < ab.len() && ab[ia].is_ascii_digit() {
                ia += 1;
            }
            let sb = ib;
            while ib < bb.len() && bb[ib].is_ascii_digit() {
                ib += 1;
            }
            let num_a = &ab[sa..ia];
            let num_b = &bb[sb..ib];
            let trim_a = num_a
                .iter()
                .position(|&c| c != b'0')
                .map(|p| &num_a[p..])
                .unwrap_or(&[]);
            let trim_b = num_b
                .iter()
                .position(|&c| c != b'0')
                .map(|p| &num_b[p..])
                .unwrap_or(&[]);
            let ord = trim_a.len().cmp(&trim_b.len()).then_with(|| trim_a.cmp(trim_b));
            if ord != Ordering::Equal {
                return ord;
            }
            if tie_break == Ordering::Equal {
                tie_break = num_a.len().cmp(&num_b.len());
            }
        } else if da != db {
            return if da { Ordering::Less } else { Ordering::Greater };
        } else {
            let ca = ab[ia].to_ascii_lowercase();
            let cb = bb[ib].to_ascii_lowercase();
            if ca != cb {
                return ca.cmp(&cb);
            }
            if tie_break == Ordering::Equal && ab[ia] != bb[ib] {
                tie_break = ab[ia].cmp(&bb[ib]);
            }
            ia += 1;
            ib += 1;
        }
    }

    (ab.len() - ia)
        .cmp(&(bb.len() - ib))
        .then(tie_break)
        .then_with(|| a.cmp(b))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::expr::parse_and_compile;
    use crate::table::{DataTable, LoadOptions};

    #[test]
    fn summarizes_categorical_numeric_and_empty_tables() {
        let mut s = String::from("cat\tval\n");
        for i in 0..30 {
            s.push_str(&format!(
                "{}\t{}\n",
                if i < 20 { "A" } else { "B" },
                i as f64 / 10.0
            ));
        }
        let t = DataTable::from_reader(
            s.as_bytes(),
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        let rows: Vec<u32> = (0..30).collect();

        let cat = compute_col_summary(&t, &rows, 0, "$1 cat".into());
        assert!(cat.numeric.is_none());
        assert_eq!(cat.freq_top[0].label, "A");
        assert_eq!(cat.freq_top[0].count, 20);

        let num = compute_col_summary(&t, &rows, 1, "$2 val".into());
        let ns = num.numeric.as_ref().unwrap();
        assert!((ns.min - 0.0).abs() < 1e-9 && (ns.max - 2.9).abs() < 1e-9);
        assert_eq!(num.hist_bins.len(), 10);

        let empty = compute_col_summary(&t, &[], 1, "$2 val".into());
        assert_eq!(empty.total_rows, 0);
        assert!(empty.numeric.is_none());
        assert!(empty.freq_top.is_empty());
        assert!(empty.hist_bins.is_empty());
    }

    #[test]
    fn builds_drilldown_filter_expressions() {
        let expr = build_drilldown_filter(
            "$id",
            &[
                &FreqFilterKind::ExactValue("001".into()),
                &FreqFilterKind::ExactValue("a\"b".into()),
            ],
        );
        assert_eq!(expr, "$id == \"001\" || $id == \"a\\\"b\"");

        let bin = build_drilldown_filter(
            "$maf",
            &[&FreqFilterKind::NumericBin {
                lo: 0.2,
                hi: 0.4,
                hi_inclusive: false,
            }],
        );
        assert_eq!(bin, "($maf >= 0.2 && $maf < 0.4)");

        // Last bin MUST include upper bound <= max so max value is never dropped!
        let last_bin = build_drilldown_filter(
            "$maf",
            &[&FreqFilterKind::NumericBin {
                lo: 0.8,
                hi: 1.0,
                hi_inclusive: true,
            }],
        );
        assert_eq!(last_bin, "($maf >= 0.8 && $maf <= 1)");

        assert_eq!(build_drilldown_filter("$maf", &[]), "");
        assert_eq!(
            build_drilldown_filter("$maf", &[&FreqFilterKind::IsNa]),
            "is_na($maf)"
        );
    }

    #[test]
    fn collapses_constant_numeric_column_to_single_inclusive_bin() {
        let t = DataTable::from_owned(
            Some(vec!["x".into()]),
            vec![vec!["4.5".into()], vec!["4.50".into()], vec!["NA".into()]],
            b'\t',
            Some(b'"'),
        );
        let rows: Vec<u32> = (0..3).collect();
        let sum = compute_col_summary(&t, &rows, 0, "$1 x".into());

        assert_eq!(sum.total_rows, 3);
        assert_eq!(sum.non_na, 2);
        assert_eq!(sum.na_count, 1);
        assert_eq!(sum.unique_count, 2);

        let ns = sum.numeric.as_ref().unwrap();
        assert_eq!(ns.min, 4.5);
        assert_eq!(ns.p25, 4.5);
        assert_eq!(ns.median, 4.5);
        assert_eq!(ns.mean, 4.5);
        assert_eq!(ns.sd, 0.0);
        assert_eq!(ns.p75, 4.5);
        assert_eq!(ns.max, 4.5);

        assert_eq!(sum.hist_bins.len(), 1);
        assert_eq!(sum.hist_bins[0].count, 2);
        assert_eq!(
            sum.hist_bins[0].filter_kind,
            FreqFilterKind::NumericBin {
                lo: 4.5,
                hi: 4.5,
                hi_inclusive: true,
            }
        );

        let filter_expr = build_drilldown_filter("$x", &[&sum.hist_bins[0].filter_kind]);
        let compiled = parse_and_compile(&filter_expr, &t, &[0]).unwrap();
        let matched = compiled.filter_rows_parallel(&t, &rows);
        assert_eq!(matched.len(), 2);
    }

    #[test]
    fn hist_bin_drilldown_counts_match_displayed_bin_counts_exactly() {
        let mut raw_rows = Vec::new();
        for i in 0..=100 {
            raw_rows.push(vec![format!("{}", (i as f64) * 0.01)]);
        }
        raw_rows.push(vec!["NA".into()]);
        raw_rows.push(vec!["".into()]);

        let t = DataTable::from_owned(Some(vec!["maf".into()]), raw_rows, b'\t', Some(b'"'));
        let rows: Vec<u32> = (0..t.num_rows() as u32).collect();
        let sum = compute_col_summary(&t, &rows, 0, "$1 maf".into());

        assert_eq!(sum.non_na, 101);
        assert_eq!(sum.na_count, 2);
        assert_eq!(sum.hist_bins.len(), 10);
        assert_eq!(
            sum.hist_bins.iter().map(|b| b.count).sum::<usize>(),
            sum.non_na
        );

        // Every single bin's drill-down filter must match the exact bin count, including max.
        for bin in &sum.hist_bins {
            let expr = build_drilldown_filter("$maf", &[&bin.filter_kind]);
            let compiled = parse_and_compile(&expr, &t, &[0]).unwrap();
            let matched = compiled.filter_rows_parallel(&t, &rows);
            assert_eq!(matched.len(), bin.count, "mismatch for expr: {expr}");
        }

        // Combined drill-down across last bin + NA bucket must match their sum.
        let combined = build_drilldown_filter(
            "$maf",
            &[&sum.hist_bins[9].filter_kind, &FreqFilterKind::IsNa],
        );
        let compiled = parse_and_compile(&combined, &t, &[0]).unwrap();
        let matched = compiled.filter_rows_parallel(&t, &rows);
        assert_eq!(matched.len(), sum.hist_bins[9].count + sum.na_count);
    }

    #[test]
    fn non_finite_and_all_na_columns_are_non_numeric_and_freq_capped_at_500() {
        // Majority-finite column tolerates a stray non-finite token (e.g. inf)
        let t_inf = DataTable::from_owned(
            Some(vec!["v".into()]),
            vec![vec!["1.0".into()], vec!["inf".into()], vec!["2.0".into()]],
            b'\t',
            Some(b'"'),
        );
        let sum_inf = compute_col_summary(&t_inf, &[0, 1, 2], 0, "$1 v".into());
        let ns = sum_inf.numeric.as_ref().unwrap();
        assert_eq!(ns.min, 1.0);
        assert_eq!(ns.max, 2.0);

        // Majority non-finite column stays non-numeric
        let t_mixed = DataTable::from_owned(
            Some(vec!["v".into()]),
            vec![vec!["1.0".into()], vec!["inf".into()], vec!["abc".into()]],
            b'\t',
            Some(b'"'),
        );
        let sum_mixed = compute_col_summary(&t_mixed, &[0, 1, 2], 0, "$1 v".into());
        assert!(sum_mixed.numeric.is_none());
        assert!(sum_mixed.hist_bins.is_empty());

        let t_na = DataTable::from_owned(
            Some(vec!["v".into()]),
            vec![vec!["".into()], vec!["NA".into()], vec!["null".into()]],
            b'\t',
            Some(b'"'),
        );
        let sum_na = compute_col_summary(&t_na, &[0, 1, 2], 0, "$1 v".into());
        assert_eq!(sum_na.non_na, 0);
        assert_eq!(sum_na.na_count, 3);
        assert_eq!(sum_na.unique_count, 0);
        assert!(!sum_na.truncated_freq);
        assert!(sum_na.numeric.is_none());
        assert_eq!(sum_na.freq_top.len(), 1);
        assert_eq!(sum_na.freq_top[0].filter_kind, FreqFilterKind::IsNa);
        assert_eq!(sum_na.freq_top[0].count, 3);

        // > 500 distinct values -> unique_count preserves total, freq_top caps at 500, truncated_freq = true
        let mut many_rows = Vec::with_capacity(605);
        for i in 0..600 {
            many_rows.push(vec![format!("val_{i:04}")]);
        }
        for _ in 0..5 {
            many_rows.push(vec!["val_0599".into()]);
        }
        let t_many = DataTable::from_owned(Some(vec!["k".into()]), many_rows, b'\t', Some(b'"'));
        let all_rows: Vec<u32> = (0..605).collect();
        let sum_many = compute_col_summary(&t_many, &all_rows, 0, "$1 k".into());
        assert_eq!(sum_many.unique_count, 600);
        assert!(sum_many.truncated_freq);
        assert_eq!(sum_many.freq_top.len(), 500);
        assert_eq!(sum_many.freq_top[0].label, "val_0599");
        assert_eq!(sum_many.freq_top[0].count, 6);
        assert_eq!(sum_many.freq_top[1].label, "val_0000");
        assert_eq!(sum_many.freq_top[1].count, 1);

        let grp_many = compute_group_summary(&t_many, &all_rows, 0, "$1 k".into(), &[]);
        assert_eq!(grp_many.total_groups, 600);
        assert_eq!(grp_many.rows.len(), 500);
    }

    #[test]
    fn gff_vcf_dot_recognized_as_na_and_log10_hist_bins_spread_skewed_values() {
        use crate::table::BioFormat;
        let gff = "##gff-version 3\nchr1\t.\tgene\t100\t200\t.\t+\t.\tID=g1\nchr1\t.\tgene\t300\t400\t50.0\t+\t.\tID=g2\n";
        let t_gff = DataTable::from_reader_with_format(
            gff.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::Gff,
        )
        .unwrap();
        let sum_score = compute_col_summary(&t_gff, &[0, 1], 5, "$6 score".into());
        assert_eq!(sum_score.na_count, 1);
        assert_eq!(sum_score.non_na, 1);
        assert_eq!(sum_score.numeric.as_ref().unwrap().mean, 50.0);

        // Standard TSV still treats "." as a literal non-NA string
        let t_std = DataTable::from_reader(
            b"score\n.\n50.0\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let sum_std = compute_col_summary(&t_std, &[0, 1], 0, "$1 score".into());
        assert_eq!(sum_std.na_count, 0);
        assert_eq!(sum_std.non_na, 2);

        // Skewed bio p-values (1e-12..0.99) spread across log10 bins instead of collapsing into bin 0
        let pvals: Vec<Vec<String>> = vec![
            "1e-12", "1e-10", "1e-8", "1e-6", "1e-4", "1e-2", "0.1", "0.5", "0.99",
        ]
        .into_iter()
        .map(|v| vec![v.to_string()])
        .collect();
        let t_pv = DataTable::from_owned(Some(vec!["pval".into()]), pvals, b'\t', Some(b'"'));
        let rows: Vec<u32> = (0..t_pv.num_rows() as u32).collect();
        let sum_pv = compute_col_summary(&t_pv, &rows, 0, "$1 pval".into());
        assert_eq!(sum_pv.hist_bins.len(), 10);
        let non_empty_bins = sum_pv.hist_bins.iter().filter(|b| b.count > 0).count();
        assert!(
            non_empty_bins >= 6,
            "expected skewed p-values to spread across log10 bins, got {non_empty_bins} non-empty: {:?}",
            sum_pv.hist_bins
        );
        assert_eq!(
            sum_pv.hist_bins.iter().map(|b| b.count).sum::<usize>(),
            t_pv.num_rows()
        );
        // Verify drilldown filters match bin counts exactly even for log10 bins
        for bin in &sum_pv.hist_bins {
            let expr = build_drilldown_filter("$pval", &[&bin.filter_kind]);
            let compiled = parse_and_compile(&expr, &t_pv, &[0]).unwrap();
            assert_eq!(
                compiled.filter_rows_parallel(&t_pv, &rows).len(),
                bin.count,
                "log10 bin mismatch for {expr}"
            );
        }
    }

    #[test]
    fn exact_value_drilldown_preserves_leading_zeros_escapes_and_distinguishes_na() {
        let t = DataTable::from_owned(
            Some(vec!["id".into()]),
            vec![
                vec!["001".into()],
                vec!["1".into()],
                vec!["a\\b\"c\nd".into()],
                vec!["NA".into()],
                vec!["".into()],
            ],
            b'\t',
            Some(b'"'),
        );
        let rows: Vec<u32> = (0..5).collect();

        // ExactValue("001") must NOT match "1".
        let expr_001 = build_drilldown_filter("$id", &[&FreqFilterKind::ExactValue("001".into())]);
        let matched_001 = parse_and_compile(&expr_001, &t, &[0])
            .unwrap()
            .filter_rows_parallel(&t, &rows);
        assert_eq!(matched_001, vec![0]);

        // Escaped backslash, quote, newline roundtrips cleanly.
        let expr_esc =
            build_drilldown_filter("$id", &[&FreqFilterKind::ExactValue("a\\b\"c\nd".into())]);
        let matched_esc = parse_and_compile(&expr_esc, &t, &[0])
            .unwrap()
            .filter_rows_parallel(&t, &rows);
        assert_eq!(matched_esc, vec![2]);

        // IsNa matches both "NA" and "".
        let expr_na = build_drilldown_filter("$id", &[&FreqFilterKind::IsNa]);
        let matched_na = parse_and_compile(&expr_na, &t, &[0])
            .unwrap()
            .filter_rows_parallel(&t, &rows);
        assert_eq!(matched_na, vec![3, 4]);
    }

    #[test]
    fn computes_group_summary_with_aggregations_na_and_500_cap() {
        let t = DataTable::from_owned(
            Some(vec!["gene".into(), "maf".into(), "cnt".into()]),
            vec![
                vec!["MTOR".into(), "0.2".into(), "10".into()],
                vec!["MTOR".into(), "0.8".into(), "30".into()],
                vec!["MTOR".into(), "NA".into(), "20".into()],
                vec!["TP53".into(), "0.5".into(), "5".into()],
                vec!["NA".into(), "bad".into(), "4".into()],
                vec!["".into(), "".into(), "6".into()],
            ],
            b'\t',
            Some(b'"'),
        );
        let rows: Vec<u32> = (0..6).collect();
        let aggs = vec![
            GroupAggSpec {
                phys_col: 1,
                label: "maf".into(),
                func: AggFn::Max,
            },
            GroupAggSpec {
                phys_col: 2,
                label: "cnt".into(),
                func: AggFn::Mean,
            },
            GroupAggSpec {
                phys_col: 2,
                label: "cnt".into(),
                func: AggFn::Median,
            },
            GroupAggSpec {
                phys_col: 2,
                label: "cnt".into(),
                func: AggFn::Min,
            },
            GroupAggSpec {
                phys_col: 2,
                label: "cnt".into(),
                func: AggFn::Sum,
            },
        ];
        let g = compute_group_summary(&t, &rows, 0, "$1 gene".into(), &aggs);
        assert_eq!(
            g.agg_headers,
            vec!["maf:max", "cnt:mean", "cnt:median", "cnt:min", "cnt:sum"]
        );
        assert_eq!(g.total_rows, 6);
        assert_eq!(g.rows.len(), 3);
        assert_eq!(g.rows[0].key, "MTOR");
        assert_eq!(g.rows[0].count, 3);
        assert!(!g.rows[0].is_na);
        assert!((g.rows[0].aggs[0].unwrap() - 0.8).abs() < 1e-12);
        assert!((g.rows[0].aggs[1].unwrap() - 20.0).abs() < 1e-12);
        assert!((g.rows[0].aggs[2].unwrap() - 20.0).abs() < 1e-12);
        assert!((g.rows[0].aggs[3].unwrap() - 10.0).abs() < 1e-12);
        assert!((g.rows[0].aggs[4].unwrap() - 60.0).abs() < 1e-12);

        // <NA> bucket combines "NA" and "" and gets None for non-numeric maf
        let na_row = g.rows.iter().find(|r| r.is_na).unwrap();
        assert_eq!(na_row.key, "<NA>");
        assert_eq!(na_row.count, 2);
        assert_eq!(na_row.aggs[0], None);
        assert!((na_row.aggs[1].unwrap() - 5.0).abs() < 1e-12);

        // > 500 distinct groups capped at 500
        let many: Vec<Vec<String>> = (0..550).map(|i| vec![format!("g_{i}")]).collect();
        let tm = DataTable::from_owned(Some(vec!["g".into()]), many, b'\t', Some(b'"'));
        let r_many: Vec<u32> = (0..550).collect();
        let gm = compute_group_summary(&tm, &r_many, 0, "$1 g".into(), &[]);
        assert_eq!(gm.rows.len(), 500);
    }

    #[test]
    fn builds_exclude_filter_expressions() {
        assert_eq!(build_exclude_filter("$gene", &[]), "");
        assert_eq!(
            build_exclude_filter("$gene", &[&FreqFilterKind::ExactValue("TP53".into())]),
            "$gene != \"TP53\""
        );
        assert_eq!(
            build_exclude_filter("$gene", &[&FreqFilterKind::IsNa]),
            "!is_na($gene)"
        );
        assert_eq!(
            build_exclude_filter(
                "$gene",
                &[
                    &FreqFilterKind::ExactValue("TP53".into()),
                    &FreqFilterKind::ExactValue("EGFR".into()),
                ]
            ),
            "!($gene == \"TP53\" || $gene == \"EGFR\")"
        );
    }

    #[test]
    fn build_freq_top_select_nth_preserves_exact_order_and_na_tiebreak() {
        let mut raw_rows = Vec::with_capacity(610);
        for i in 0..600 {
            raw_rows.push(vec![format!("val_{i:04}")]);
        }
        // Make val_0550 count=5, val_0420 count=5, literal "<NA>" count=3, real NA count=3
        for _ in 0..4 {
            raw_rows.push(vec!["val_0550".into()]);
            raw_rows.push(vec!["val_0420".into()]);
        }
        for _ in 0..3 {
            raw_rows.push(vec!["<NA>".into()]);
            raw_rows.push(vec!["NA".into()]);
        }
        let t = DataTable::from_owned(Some(vec!["k".into()]), raw_rows, b'\t', Some(b'"'));
        let rows: Vec<u32> = (0..t.num_rows() as u32).collect();
        let sum = compute_col_summary(&t, &rows, 0, "$1 k".into());
        assert_eq!(sum.unique_count, 601); // 600 val_* + literal "<NA>"
        assert_eq!(sum.freq_top.len(), 500);
        // Count 5 tie broken lexicographically: val_0420 before val_0550
        assert_eq!(sum.freq_top[0].label, "val_0420");
        assert_eq!(sum.freq_top[0].count, 5);
        assert_eq!(sum.freq_top[1].label, "val_0550");
        assert_eq!(sum.freq_top[1].count, 5);
        // Count 3 tie between IsNa ("<NA>") and ExactValue("<NA>"): IsNa ranks first
        assert_eq!(sum.freq_top[2].label, "<NA>");
        assert_eq!(sum.freq_top[2].filter_kind, FreqFilterKind::IsNa);
        assert_eq!(sum.freq_top[2].count, 3);
        assert_eq!(sum.freq_top[3].label, "<NA>");
        assert_eq!(
            sum.freq_top[3].filter_kind,
            FreqFilterKind::ExactValue("<NA>".into())
        );
        assert_eq!(sum.freq_top[3].count, 3);
    }

    #[test]
    fn discrete_integer_hist_uses_integer_bins_and_chrom_prefers_frequency() {
        let mut raw_rows: Vec<Vec<String>> = (1..=22).map(|c| vec![c.to_string()]).collect();
        raw_rows.push(vec!["X".into()]);
        let t = DataTable::from_owned(Some(vec!["chrom".into()]), raw_rows, b'\t', Some(b'"'));
        let rows: Vec<u32> = (0..t.num_rows() as u32).collect();
        let sum = compute_col_summary(&t, &rows, 0, "$1 chrom".into());
        assert!(sum.prefer_frequency, "chrom with 1..22 + X should default to Frequency");
        assert!(!sum.hist_bins.is_empty());
        // Every bin edge must be an integer (no decimal point like 3.1 or 5.2!)
        for bin in &sum.hist_bins {
            assert!(
                !bin.label.contains('.'),
                "integer histogram bin should not contain decimals: {}",
                bin.label
            );
        }
        assert_eq!(sum.hist_bins[0].label, "[1, 3]");
        assert_eq!(sum.hist_bins[0].count, 3);
        assert_eq!(sum.hist_bins.last().unwrap().label, "[22]");
        assert_eq!(sum.hist_bins.last().unwrap().count, 1);
    }

    #[test]
    fn chrom_sort_key_multibyte_utf8_and_smart_label_strict_total_order() {
        use std::cmp::Ordering;
        // Multi-byte UTF-8 inputs must never panic on ASCII prefix check.
        assert_eq!(parse_chrom_sort_key("éé").0, 4);
        assert_eq!(parse_chrom_sort_key("a中文").0, 4);
        assert_eq!(parse_chrom_sort_key("chr中文").0, 4);
        assert_eq!(parse_chrom_sort_key("chr10"), (0, 10, ""));

        // Verify strict total order (reflexive, antisymmetric, transitive) for both chrom_aware modes.
        let samples = [
            "2", "1e2", "1x", "-5", "0", "-0", "!", "10", "1e-3", "nan", "inf", "-inf", "a",
            "chr1", "chr2", "chr10", "chrX", "éé", "1.0", "1.00",
        ];
        for chrom_aware in [false, true] {
            for &a in &samples {
                assert_eq!(cmp_smart_label(a, a, chrom_aware), Ordering::Equal);
                for &b in &samples {
                    assert_eq!(
                        cmp_smart_label(a, b, chrom_aware),
                        cmp_smart_label(b, a, chrom_aware).reverse()
                    );
                    for &c in &samples {
                        if cmp_smart_label(a, b, chrom_aware) != Ordering::Greater
                            && cmp_smart_label(b, c, chrom_aware) != Ordering::Greater
                        {
                            assert_ne!(
                                cmp_smart_label(a, c, chrom_aware),
                                Ordering::Greater,
                                "transitivity violated (chrom_aware={chrom_aware}) for ({a:?}, {b:?}, {c:?})"
                            );
                        }
                    }
                }
            }
            let mut sorted = samples.to_vec();
            sorted.sort_by(|a, b| cmp_smart_label(a, b, chrom_aware));
        }
    }
}
