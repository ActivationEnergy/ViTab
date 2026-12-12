mod common;

use common::{gen_arena_tsv_raw, gen_arena_tsv_table, run_prop};
use vitab::expr::{ColRef, parse_and_compile};
use vitab::ops::{
    CutItem, CutSpec, FilterRule, HistoryStack, PipelineOp, SortKey, TableView,
    clean_empty_columns, materialize_transpose, run_pipeline,
};
use vitab::summary::{build_drilldown_filter, compute_col_summary};
use vitab::table::{DataTable, LoadOptions, parse_f64_or_nan};
use vitab::writer::{ExportScope, write_delimited};

fn materialize_view_matrix(table: &DataTable, view: &TableView) -> Vec<Vec<String>> {
    let mut out = Vec::with_capacity(view.row_indices.len());
    for &r in view.row_indices.iter() {
        let row: Vec<String> = view
            .col_order
            .iter()
            .map(|&c| table.cell(r as usize, c).into_owned())
            .collect();
        out.push(row);
    }
    out
}

/// P4.1: Strict sequential pipeline oracle — `run_pipeline(table, ops)` MUST equal step-by-step re-materialization!
#[test]
fn prop_pipeline_matches_step_by_step_oracle() {
    run_prop(
        "pipeline_sequential_oracle",
        0x4001,
        48,
        |rng| {
            let raw = gen_arena_tsv_raw(rng, 2, 5, 16);
            let n_ops = rng.range_usize(1, 4);
            let mut ops = Vec::with_capacity(n_ops);
            for _ in 0..n_ops {
                match rng.next_usize(5) {
                    0 => ops.push(PipelineOp::Filter("$pos >= 200".into())),
                    1 => ops.push(PipelineOp::Sort(vec![SortKey {
                        col: ColRef::Index(2),
                        numeric: rng.gen_bool(1, 2),
                        reverse: rng.gen_bool(1, 2),
                    }])),
                    2 => ops.push(PipelineOp::Head(rng.range_usize(1, 10))),
                    3 => ops.push(PipelineOp::Tail(rng.range_usize(1, 10))),
                    _ => ops.push(PipelineOp::Clean),
                }
            }
            (raw, ops)
        },
        |(raw, ops)| {
            let t1 = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default())
                .map_err(|e| e.to_string())?;
            let (t_all, v_all, _) = run_pipeline(t1, ops)
                .map_err(|e| format!("combined pipeline failed: {e}"))?;
            let got = materialize_view_matrix(&t_all, &v_all);

            // Step-by-step re-materialization oracle
            let mut cur_t = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default())
                .map_err(|e| e.to_string())?;
            let mut cur_v = TableView::initial(&cur_t);
            for op in ops {
                let (next_t, next_v, _) = run_pipeline(cur_t, std::slice::from_ref(op))
                    .map_err(|e| format!("step {op:?} failed: {e}"))?;
                let mut buf = Vec::new();
                write_delimited(&mut buf, &next_t, &next_v, ExportScope::AllVisible, b'\t')
                    .map_err(|e| e.to_string())?;
                cur_t = DataTable::from_reader(buf.as_slice(), false, LoadOptions::default())
                    .map_err(|e| e.to_string())?;
                cur_v = TableView::initial(&cur_t);
            }
            let expected = materialize_view_matrix(&cur_t, &cur_v);
            if got != expected {
                return Err(format!(
                    "pipeline oracle mismatch:\n  got:      {got:?}\n  expected: {expected:?}"
                ));
            }
            Ok(())
        },
    );
}

/// P4.2: Sort permutation, monotonicity, stability, and NA strictly last (even under `:r`).
#[test]
fn prop_sort_permutation_monotonicity_and_na_last() {
    run_prop(
        "sort_invariants",
        0x4002,
        64,
        |rng| {
            let table = gen_arena_tsv_table(rng, 4, 5, 24);
            let reverse = rng.gen_bool(1, 2);
            let numeric = rng.gen_bool(2, 3);
            (table, numeric, reverse)
        },
        |(table, numeric, reverse)| {
            let mut view = TableView::initial(table);
            view.set_sort(
                table,
                Some(vec![SortKey {
                    col: ColRef::Name("score".into()),
                    numeric: *numeric,
                    reverse: *reverse,
                }]),
            )
            .map_err(|e| e.to_string())?;

            // Bijection / permutation check
            let mut sorted_ids: Vec<u32> = view.row_indices.to_vec();
            sorted_ids.sort_unstable();
            let expected_ids: Vec<u32> = (0..table.num_rows() as u32).collect();
            if sorted_ids != expected_ids {
                return Err("sort output is not a bijection of input rows".into());
            }

            // Monotonicity + NA strictly last for numeric sort
            if *numeric {
                let mut seen_non_finite = false;
                let mut prev: Option<(f64, u32)> = None;
                for &r in view.row_indices.iter() {
                    let v = parse_f64_or_nan(table.cell(r as usize, 3).as_ref());
                    if !v.is_finite() {
                        seen_non_finite = true;
                        continue;
                    }
                    if seen_non_finite {
                        return Err(format!("finite value {v} appeared after NA/non-finite (reverse={reverse})"));
                    }
                    if let Some((pv, pr)) = prev {
                        let bad = if *reverse { v > pv } else { v < pv };
                        if bad {
                            return Err(format!("order violated: {pv} before {v} (reverse={reverse})"));
                        }
                        if v == pv && r < pr {
                            return Err(format!("stability violated for equal value {v}: row {pr} before {r}"));
                        }
                    }
                    prev = Some((v, r));
                }
            }
            Ok(())
        },
    );
}

/// P4.3: `:clean` preserves all columns on 0 rows, is idempotent, never drops constant non-NA cols, always keeps ≥1 col.
#[test]
fn prop_clean_invariants() {
    run_prop(
        "clean_invariants",
        0x4003,
        64,
        |rng| {
            let nrows = rng.range_usize(0, 8);
            let ncols = rng.range_usize(1, 6);
            let headers: Vec<String> = (0..ncols).map(|c| format!("c{c}")).collect();
            let col_kinds: Vec<usize> = (0..ncols).map(|_| rng.next_usize(3)).collect();
            let mut rows = Vec::with_capacity(nrows);
            for r in 0..nrows {
                let mut row = Vec::with_capacity(ncols);
                for &kind in &col_kinds {
                    let v = match kind {
                        0 => *rng.choose(&["", "NA", " NA ", "   "]),
                        1 => "CONST_VAL",
                        _ => if r % 2 == 0 { "A" } else { "B" },
                    };
                    row.push(v.to_string());
                }
                rows.push(row);
            }
            (DataTable::from_owned(Some(headers), rows, b'\t', None), col_kinds)
        },
        |(table, col_kinds)| {
            let view = TableView::initial(table);
            let out1 = clean_empty_columns(table, &view);
            if table.num_rows() == 0 {
                if !out1.hidden_col_names.is_empty()
                    || out1.kept_col_order != view.col_order
                    || !out1.skipped_no_rows
                {
                    return Err("clean dropped columns on 0-row table".into());
                }
                return Ok(());
            }
            if out1.kept_col_order.is_empty() {
                return Err("clean dropped ALL columns".into());
            }
            for (c, &kind) in col_kinds.iter().enumerate() {
                if kind >= 1 && !out1.kept_col_order.contains(&c) {
                    return Err(format!("clean dropped non-empty/constant column c{c}"));
                }
            }
            // Idempotence
            let mut next_view = view.clone();
            next_view
                .apply_col_order(table, out1.kept_col_order.clone())
                .map_err(|e| e.to_string())?;
            let out2 = clean_empty_columns(table, &next_view);
            if !out2.hidden_col_names.is_empty() || out2.kept_col_order != out1.kept_col_order {
                return Err("clean is not idempotent".into());
            }
            Ok(())
        },
    );
}

/// P4.5: Histogram / summary bin partition conservation + extreme-float finiteness.
#[test]
fn prop_summary_partition_conservation_and_drilldown() {
    run_prop(
        "summary_partition_conservation",
        0x4004,
        48,
        |rng| {
            let nrows = rng.range_usize(1, 30);
            let mode = rng.next_usize(3);
            let mut rows = Vec::with_capacity(nrows);
            for i in 0..nrows {
                let val = match mode {
                    0 => {
                        let pool = ["-100", "-1.5", "0", "0.25", "10", "1000", "NA", ""];
                        (*rng.choose(&pool)).to_string()
                    }
                    1 => ((i as i64) * 7 - 50).to_string(),
                    _ => {
                        let pool = ["-1e308", "1e308", "-1e200", "1e200", "0"];
                        (*rng.choose(&pool)).to_string()
                    }
                };
                rows.push(vec![val]);
            }
            DataTable::from_owned(Some(vec!["x".into()]), rows, b'\t', None)
        },
        |table| {
            let all_rows: Vec<u32> = (0..table.num_rows() as u32).collect();
            let sum = compute_col_summary(table, &all_rows, 0, "x".to_string());
            if let Some(num) = &sum.numeric
                && (!num.min.is_finite()
                    || !num.max.is_finite()
                    || !num.median.is_finite()
                    || !num.sd.is_finite())
            {
                return Err(format!("non-finite numeric summary stats: {num:?}"));
            }
            if !sum.hist_bins.is_empty() {
                let bin_total: usize = sum.hist_bins.iter().map(|b| b.count).sum();
                if bin_total + sum.na_count != all_rows.len() {
                    return Err(format!(
                        "histogram bin counts ({bin_total}) + na_count ({}) != {}",
                        sum.na_count,
                        all_rows.len()
                    ));
                }
                for bin in &sum.hist_bins {
                    let expr = build_drilldown_filter("$x", &[&bin.filter_kind]);
                    let compiled = parse_and_compile(&expr, table, &[0])
                        .map_err(|e| format!("drilldown expr `{expr}` failed: {e}"))?;
                    let matched = compiled.filter_rows_parallel(table, &all_rows);
                    if matched.len() != bin.count {
                        return Err(format!(
                            "drilldown `{expr}` matched {} rows, expected bin count {}",
                            matched.len(),
                            bin.count
                        ));
                    }
                }
            }
            Ok(())
        },
    );
}

/// P4.6: History snapshot fidelity beyond 16-frame cache when external `@file` is deleted from disk + transpose cell count.
#[test]
fn prop_history_snapshot_fidelity_past_cache_eviction() {
    let dir = std::env::temp_dir().join(format!("vitab_prop_hist_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let list_path = dir.join("genes.txt");
    std::fs::write(&list_path, "EGFR\nTP53\n").unwrap();

    let raw = b"gene\tscore\nEGFR\t10\nTP53\t20\nKRAS\t30\nBRCA1\t40\n";
    let mut table = DataTable::from_reader(raw.as_slice(), false, LoadOptions::default()).unwrap();

    let base = TableView::initial(&table);
    let mut history = HistoryStack::new(base.clone(), (0, 0));

    // Frame 1: filter using external @file
    let mut v1 = base.clone();
    v1.set_filter_rules(
        &table,
        vec![FilterRule {
            expr: format!("$gene in @{}:$1", list_path.display()),
            enabled: true,
            is_drilldown: false,
        }],
    )
    .unwrap();
    let expected_v1_rows = v1.row_indices.to_vec();
    assert_eq!(expected_v1_rows, vec![0, 1]);
    history.push(v1, (0, 0));

    // Push 18 more frames (evicting Frame 1 from the 16-frame row cache!)
    for step in 0..18usize {
        let mut vn = history.current_view().clone();
        vn.apply_col_order(&table, if step % 2 == 0 { vec![1, 0] } else { vec![0, 1] })
            .unwrap();
        history.push(vn, (0, 0));
    }

    // Delete external @file from disk!
    std::fs::remove_file(&list_path).unwrap();

    // Undo all 18 steps back to Frame 1 — must replay from snapshotted @file without disk error!
    for _ in 0..18 {
        assert!(history.undo(&mut table));
    }
    assert_eq!(history.current_view().row_indices.as_ref(), expected_v1_rows.as_slice());

    // Transpose + Cut duplicate col preservation
    let dup_cut = CutSpec::Select(vec![CutItem::Index(1), CutItem::Index(1), CutItem::Index(2)]);
    let t_fresh = DataTable::from_reader(raw.as_slice(), false, LoadOptions::default()).unwrap();
    let (t_cut, v_cut, _) = run_pipeline(t_fresh, &[PipelineOp::Cut(dup_cut)]).unwrap();
    assert_eq!(v_cut.col_order, vec![0, 0, 1]);
    let tr = materialize_transpose(&t_cut, &v_cut).unwrap();
    assert_eq!(tr.num_rows(), 3);

    let _ = std::fs::remove_dir_all(&dir);
}
