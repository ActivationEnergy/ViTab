mod common;

use common::{gen_adversarial_col_name, gen_arena_tsv_table, run_prop};
use vitab::expr::{format_named_col_ref, parse_and_compile, peek_external_file_columns};
use vitab::table::{DataTable, LoadOptions, detect_delimiter, parse_f64_or_nan};

/// P3.1: Formatting ANY adversarial column name → parsing `$ref == "x"` round-trips to the exact physical column.
#[test]
fn prop_col_ref_format_parse_roundtrip() {
    run_prop(
        "col_ref_format_parse_roundtrip",
        0x3001,
        80,
        gen_adversarial_col_name,
        |col_name| {
            let table = DataTable::from_owned(
                Some(vec!["id".into(), col_name.clone()]),
                vec![vec!["1".into(), "MATCH".into()], vec!["2".into(), "OTHER".into()]],
                b'\t',
                Some(b'"'),
            );
            let formatted = format_named_col_ref(col_name);
            let expr = format!("{formatted} == \"MATCH\"");
            let compiled = parse_and_compile(&expr, &table, &[0, 1])
                .map_err(|e| format!("failed to compile `{expr}` for col {col_name:?}: {e}"))?;
            let hits = compiled.filter_rows_parallel(&table, &[0, 1]);
            if hits != vec![0] {
                return Err(format!("expected [0] for `{expr}` (col {col_name:?}), got {hits:?}"));
            }
            Ok(())
        },
    );
}

/// P3.3: Boolean complementarity laws (`P` vs `!(P)`, `contains` vs `not contains`, `in` vs `not in`).
#[test]
fn prop_expr_boolean_complementarity_and_whole_row_oracle() {
    run_prop(
        "expr_boolean_laws_and_whole_row_oracle",
        0x3002,
        64,
        |rng| {
            let table = gen_arena_tsv_table(rng, 4, 10, 20);
            let target = *rng.choose(&["EGFR", "TP53", "chr7", "0.05", "100", "NA"]);
            let op_idx = rng.next_usize(5);
            (table, target, op_idx)
        },
        |(table, target, op_idx)| {
            let vis: Vec<usize> = (0..table.num_cols()).collect();
            let all_rows: Vec<u32> = (0..table.num_rows() as u32).collect();
            let expr = match op_idx {
                0 => format!("$gene == \"{target}\""),
                1 => format!("$gene contains \"{target}\""),
                2 => format!("$0 == \"{target}\""),
                3 => format!("$0 contains \"{target}\""),
                _ => "$score > 0.1".to_string(),
            };
            let neg_expr = format!("!({expr})");
            let c_pos = parse_and_compile(&expr, table, &vis).map_err(|e| e.to_string())?;
            let c_neg = parse_and_compile(&neg_expr, table, &vis).map_err(|e| e.to_string())?;
            let pos = c_pos.filter_rows_parallel(table, &all_rows);
            let neg = c_neg.filter_rows_parallel(table, &all_rows);

            // Disjointness & completeness: pos ∩ neg == ∅ and |pos| + |neg| == |all_rows|
            if pos.len() + neg.len() != all_rows.len() {
                return Err(format!(
                    "complementarity violated for `{expr}`: |pos|={} + |neg|={} != {}",
                    pos.len(),
                    neg.len(),
                    all_rows.len()
                ));
            }
            for r in &pos {
                if neg.contains(r) {
                    return Err(format!("row {r} matched both `{expr}` and `{neg_expr}`"));
                }
            }

            // Whole-row `$0 contains` MUST equal brute-force cell-by-cell oracle
            if *op_idx == 3 {
                let oracle: Vec<u32> = all_rows
                    .iter()
                    .copied()
                    .filter(|&r| vis.iter().any(|&c| table.cell(r as usize, c).contains(target)))
                    .collect();
                if pos != oracle {
                    return Err(format!(
                        "$0 contains fast-path mismatch: got {pos:?}, oracle {oracle:?}"
                    ));
                }
            }
            Ok(())
        },
    );
}

/// P3.5: `@file:$col` membership and completion samples agree with `DataTable`.
#[test]
fn prop_at_file_matches_datatable_extraction() {
    let dir = std::env::temp_dir().join(format!("vitab_prop_atfile_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    run_prop(
        "at_file_matches_datatable",
        0x3003,
        32,
        |rng| {
            let kind = rng.next_usize(5);
            let vals: Vec<String> = (0..rng.range_usize(1, 6))
                .map(|_| (*rng.choose(&["EGFR", "TP53", "KRAS", "BRCA1", "MYC"])).to_string())
                .collect();
            (kind, vals)
        },
        |(kind, vals)| {
            let main_t = DataTable::from_reader(
                b"gene\nEGFR\nTP53\nKRAS\nBRCA1\nMYC\nALK\n".as_slice(),
                false,
                LoadOptions::default(),
            )
            .unwrap();
            let all_rows = [0, 1, 2, 3, 4, 5];

            let (path, selector) = match kind {
                0 => {
                    let p = dir.join("list.csv");
                    let mut s = String::from("sym,note\n");
                    for v in vals {
                        s.push_str(&format!("\"{v}\",\"multi\nline\"\n"));
                    }
                    std::fs::write(&p, &s).unwrap();
                    (p, "$sym")
                }
                1 => {
                    let p = dir.join("list.gff3");
                    let mut s = String::from("##gff-version 3\n");
                    for v in vals {
                        s.push_str(&format!("{v}\t.\tgene\t1\t10\t.\t+\t.\tID=g1\n"));
                    }
                    s.push_str("##FASTA \n>ALK\nACGT\n");
                    std::fs::write(&p, &s).unwrap();
                    (p, "$seqid")
                }
                2 => {
                    let p = dir.join("list.vcf");
                    let mut s = String::from("##fileformat=VCFv4.2\n#CHROM\tPOS\tID\nchr1\t100\t\"literal\n");
                    for v in vals {
                        s.push_str(&format!("chr1\t100\t{v}\n"));
                    }
                    std::fs::write(&p, &s).unwrap();
                    (p, "$ID")
                }
                3 => {
                    let p = dir.join("list.bed");
                    let mut s = String::from("track name=peaks\n#chrom\tchromStart\tchromEnd\tname\n");
                    for v in vals {
                        s.push_str(&format!("chr1\t0\t100\t{v}\n"));
                    }
                    std::fs::write(&p, &s).unwrap();
                    (p, "$name")
                }
                _ => {
                    let p = dir.join("list.tsv");
                    let mut s = String::from("##metadata\n#symbol\tnote\n");
                    for v in vals {
                        s.push_str(&format!("{v}\tx\n"));
                    }
                    std::fs::write(&p, &s).unwrap();
                    (p, "${#symbol}")
                }
            };

            let loaded = DataTable::from_path(
                &path,
                LoadOptions {
                    delimiter: detect_delimiter(&path),
                    ..LoadOptions::default()
                },
            )
            .map_err(|e| format!("DataTable::from_path failed: {e}"))?;
            let col_idx = match kind {
                2 => 2,
                3 => 3,
                _ => 0,
            };
            let oracle_set: std::collections::HashSet<String> = (0..loaded.num_rows())
                .map(|r| loaded.cell(r, col_idx).trim().to_string())
                .filter(|s| !s.is_empty())
                .collect();
            let preview = peek_external_file_columns(path.to_str().unwrap(), None, false);
            let Some(col) = preview.get(col_idx) else {
                return Err(format!("preview omitted column {col_idx} for kind {kind}"));
            };
            let mut samples = Vec::new();
            for r in 0..loaded.num_rows() {
                let value = loaded.cell(r, col_idx).trim().to_string();
                if !value.is_empty() && !samples.contains(&value) {
                    samples.push(value);
                }
                if samples.len() == 3 {
                    break;
                }
            }
            if col.header.as_deref() != loaded.col_name(col_idx) || col.samples != samples {
                return Err(format!("preview mismatch (kind={kind}): {col:?}, wanted {samples:?}"));
            }

            let expr_in = format!("$gene in @{}:{selector}", path.display());
            let expr_eq = format!("$gene == @{}:{selector}", path.display());
            let got_in = parse_and_compile(&expr_in, &main_t, &[0])
                .map_err(|e| e.to_string())?
                .filter_rows_parallel(&main_t, &all_rows);
            let got_eq = parse_and_compile(&expr_eq, &main_t, &[0])
                .map_err(|e| e.to_string())?
                .filter_rows_parallel(&main_t, &all_rows);
            let oracle: Vec<u32> = all_rows
                .iter()
                .copied()
                .filter(|&r| oracle_set.contains(main_t.cell(r as usize, 0).as_ref()))
                .collect();

            if got_in != oracle || got_eq != oracle {
                return Err(format!(
                    "@file mismatch (kind={kind}): in={got_in:?}, eq={got_eq:?}, oracle={oracle:?}"
                ));
            }
            Ok(())
        },
    );

    let _ = std::fs::remove_dir_all(&dir);
}

/// P3.6: Numeric parser NEVER returns ±inf; lossless equality never conflates >2^53 ints, leading-zero IDs, or underflow.
#[test]
fn prop_numeric_finiteness_and_lossless_equality() {
    run_prop(
        "numeric_finiteness_and_lossless_eq",
        0x3004,
        64,
        |rng| {
            let base: u64 = (1u64 << 53) + (rng.next_u64() % 1000) * 2;
            let lz_num = rng.range_usize(1, 9999);
            (base, lz_num)
        },
        |&(base, lz_num)| {
            for non_fin in ["inf", "-inf", "+inf", "Infinity", "-Infinity", "INF", "1e-400", "-1e-350"] {
                let v = parse_f64_or_nan(non_fin);
                if !v.is_nan() {
                    return Err(format!("parse_f64_or_nan({non_fin:?}) returned {v} instead of NaN"));
                }
            }
            let a = base.to_string();
            let b = (base + 1).to_string();
            let lz = format!("00{lz_num}");
            let bare = lz_num.to_string();
            let t = DataTable::from_owned(
                Some(vec!["x".into(), "y".into()]),
                vec![vec![a, b], vec![lz, bare]],
                b'\t',
                None,
            );
            let compiled = parse_and_compile("$x == $y", &t, &[0, 1]).map_err(|e| e.to_string())?;
            let hits = compiled.filter_rows_parallel(&t, &[0, 1]);
            if !hits.is_empty() {
                return Err(format!("lossy numeric equality false positive: hits={hits:?}"));
            }
            Ok(())
        },
    );
}
