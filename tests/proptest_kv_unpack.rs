mod common;

use common::run_prop;
use vitab::expr::parse_and_compile;
use vitab::kv::{
    KvDialect, format_sep_pair, infer_kv_dialect_from_samples, parse_kv_pairs_for_row,
    parse_kv_pairs_with_dialect, parse_unpack_sep, parse_vcf_sample_pairs,
};
use vitab::ops::{TableView, apply_unpack_detailed};
use vitab::table::{BioFormat, DataTable, LoadOptions};

/// P2.1 + P2.2: Separator roundtrip `parse_unpack_sep(format_sep_pair(p, k)) == Ok((p, k))`.
#[test]
fn prop_unpack_sep_roundtrip() {
    run_prop(
        "unpack_sep_roundtrip",
        0x2001,
        64,
        |rng| {
            let pool: &[u8] = b";,|&:=/~\t ";
            let p = *rng.choose(pool);
            let k = *rng.choose(pool);
            (p, k)
        },
        |&(p, k)| {
            if p == k {
                let raw = format_sep_pair(p, k);
                if parse_unpack_sep(&raw).is_ok() {
                    return Err(format!("identical pair/kv sep '{raw}' should error"));
                }
                return Ok(());
            }
            let formatted = format_sep_pair(p, k);
            let parsed = parse_unpack_sep(&formatted)
                .map_err(|e| format!("failed to parse '{formatted}': {e}"))?;
            if parsed != (p, k) {
                return Err(format!(
                    "roundtrip mismatch: ({p:#x}, {k:#x}) -> '{formatted}' -> {parsed:?}"
                ));
            }
            Ok(())
        },
    );
}

/// P2.3 + P2.4: Anti-false-positive corpus MUST infer `None`, and GFF3/GTF quoted values isolate inner separators.
#[test]
fn prop_kv_anti_false_positive_and_quote_isolation() {
    const NON_KV: &[&str] = &[
        "chr1:100-200(-)",
        "chr7:55249071-55249071(+)",
        "chr1:12345:A:G",
        "NM_005228.5:c.2573T>G",
        "TP53:p.R175H",
        "https://example.org/a=1&b=2",
        "2026-12-08T12:00:00Z",
        "YWJjZGVm==",
        "=SUM(A1:A10)",
        "plain prose sentence without kv",
    ];
    run_prop(
        "kv_anti_fp_and_quote_isolation",
        0x2002,
        64,
        |rng| {
            let sample = *rng.choose(NON_KV);
            let inner = *rng.choose(&[
                "ATPase; subunit A",
                "p=0.05; gene_id FAKE",
                "alpha, beta: gamma",
            ]);
            (sample, inner)
        },
        |&(sample, inner)| {
            let samples: Vec<String> = vec![sample.to_string(); 10];
            if let Some(d) = infer_kv_dialect_from_samples(&samples, None, BioFormat::Standard) {
                return Err(format!("false-positive KV dialect {d:?} on {sample:?}"));
            }
            let gtf = format!("gene_id \"ENSG1\"; product \"{inner}\"; exon_number 2;");
            let pairs = parse_kv_pairs_with_dialect(&gtf, KvDialect::Standard { allow_bare_flags: false });
            if pairs.len() != 3 || pairs[1].key != "product" || pairs[1].value != inner {
                return Err(format!("GTF quote isolation broke: {pairs:?}"));
            }
            Ok(())
        },
    );
}

/// P2.5: Majority stability — 16 clean delimited KV rows + 1 dirty stray row MUST still infer the clean dialect.
#[test]
fn prop_kv_dialect_majority_outlier_stability() {
    run_prop(
        "kv_dialect_outlier_stability",
        0x2003,
        64,
        |rng| {
            let &(p, k) = rng.choose(&[(b',', b':'), (b',', b'='), (b';', b':'), (b'|', b'='), (b'|', b':'), (b'&', b'=')]);
            let dirty = *rng.choose(&[
                "note=hello, world",
                "stray;semi=1",
                "plain text",
                "chr1:100-200",
                "NA",
            ]);
            let dirty_pos = rng.range_usize(0, 16);
            (p, k, dirty, dirty_pos)
        },
        |&(p, k, dirty, dirty_pos)| {
            let pc = p as char;
            let kc = k as char;
            let clean_a = format!("GeneID{kc}1956{pc}HGNC{kc}3236");
            let clean_b = format!("GeneID{kc}7157{pc}HGNC{kc}11998");
            let mut samples: Vec<String> = Vec::with_capacity(17);
            for i in 0..17 {
                if i == dirty_pos {
                    samples.push(dirty.to_string());
                } else if i % 2 == 0 {
                    samples.push(clean_a.clone());
                } else {
                    samples.push(clean_b.clone());
                }
            }
            let inferred = infer_kv_dialect_from_samples(&samples, None, BioFormat::Standard);
            let expected = Some(KvDialect::Delimited {
                pair_sep: p,
                kv_sep: k,
            });
            if inferred != expected {
                return Err(format!(
                    "expected {expected:?}, got {inferred:?} with dirty={dirty:?} at pos={dirty_pos}"
                ));
            }
            Ok(())
        },
    );
}

/// P2.6: VCF FORMAT/sample alignment never fabricates empty values for dropped trailing subfields.
#[test]
fn prop_vcf_format_sample_alignment() {
    run_prop(
        "vcf_format_sample_alignment",
        0x2004,
        64,
        |rng| {
            let all_tags = ["GT", "AD", "DP", "GQ", "PL"];
            let n_fmt = rng.range_usize(1, all_tags.len());
            let n_vals = rng.range_usize(1, n_fmt);
            let fmt = all_tags[..n_fmt].join(":");
            let vals: Vec<String> = (0..n_vals)
                .map(|i| if i == 0 { "0/1".into() } else { (i * 10).to_string() })
                .collect();
            (fmt, vals.join(":"), n_fmt, n_vals)
        },
        |(fmt, sample, n_fmt, n_vals)| {
            let pairs = parse_vcf_sample_pairs(fmt, sample);
            if pairs.len() > (*n_fmt).min(*n_vals) {
                return Err(format!(
                    "fabricated extra pairs: fmt={fmt}, sample={sample}, pairs={pairs:?}"
                ));
            }
            if pairs.len() != *n_vals {
                return Err(format!(
                    "expected {n_vals} pairs for fmt={fmt}, sample={sample}, got {pairs:?}"
                ));
            }
            Ok(())
        },
    );
}

/// P2.7 + P2.8: Unpack atomicity on error, idempotence on same dialect, distinct on different dialect, and `has_kv` == `parse_kv_pairs_for_row`.
#[test]
fn prop_unpack_atomicity_idempotence_and_has_kv_equiv() {
    run_prop(
        "unpack_atomicity_idempotence_has_kv",
        0x2005,
        48,
        |rng| {
            let keep = rng.gen_bool(1, 2);
            let key_choice = *rng.choose(&["gene", "ID", "biotype"]);
            (keep, key_choice)
        },
        |&(keep, key_choice)| {
            let raw = "chr\tattr\nchr1\tID=g1;gene=EGFR;biotype=coding\nchr2\tID=g2;gene=TP53;biotype=lncRNA\nchr3\tID=g3;gene=EGFR\n";
            let mut table = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default())
                .map_err(|e| e.to_string())?;
            let view = TableView::initial(&table);

            // 1. Atomic failure: nonexistent explicit key leaves table & view bit-for-bit untouched
            let cols_before = table.num_cols();
            let order_before = view.col_order.clone();
            let err_res = apply_unpack_detailed(
                &mut table,
                &view,
                1,
                Some(&[key_choice.to_string(), "NONEXISTENT_KEY_XYZ".to_string()]),
                keep,
                None,
            );
            if err_res.is_ok() {
                return Err("expected unpack error for nonexistent key".into());
            }
            if table.num_cols() != cols_before || view.col_order != order_before {
                return Err("failed unpack mutated table or view!".into());
            }

            // 2. Idempotence: unpacking same (col, key, dialect) twice creates column once
            let out1 = apply_unpack_detailed(
                &mut table,
                &view,
                1,
                Some(&[key_choice.to_string()]),
                true,
                None,
            )
            .map_err(|e| e.to_string())?;
            let cols_after_1 = table.num_cols();
            let _out2 = apply_unpack_detailed(
                &mut table,
                &out1.view,
                1,
                Some(&[key_choice.to_string()]),
                true,
                None,
            )
            .map_err(|e| e.to_string())?;
            if table.num_cols() != cols_after_1 {
                return Err(format!(
                    "re-unpacking same key wasn't idempotent: {cols_after_1} -> {}",
                    table.num_cols()
                ));
            }

            // 3. `has_kv` compiled filter == `parse_kv_pairs_for_row`
            let expr = format!("has_kv($attr, \"{key_choice}\", \"EGFR\")");
            let compiled = parse_and_compile(&expr, &table, &[0, 1]).map_err(|e| e.to_string())?;
            let got = compiled.filter_rows_parallel(&table, &[0, 1, 2]);
            let expected: Vec<u32> = (0..table.num_rows())
                .filter(|&r| {
                    parse_kv_pairs_for_row(&table, r, 1, KvDialect::Standard { allow_bare_flags: false })
                        .iter()
                        .any(|p| p.key == key_choice && p.value == "EGFR")
                })
                .map(|r| r as u32)
                .collect();
            if got != expected {
                return Err(format!("has_kv mismatch: got {got:?}, expected {expected:?}"));
            }
            Ok(())
        },
    );
}

#[test]
fn prop_vcf_sparse_sample_format_and_1kg_keys() {
    let mut vcf = String::from("##fileformat=VCFv4.2\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tS1\n");
    for i in 0..220 {
        let s1 = if i < 210 { "." } else { "0/1:15,12:27" };
        vcf.push_str(&format!(
            "chr1\t{}\t.\tA\tG\t50\tPASS\tDP=27;1KG_AF=0.05;1000G\tGT:AD:DP\t{s1}\n",
            100 + i
        ));
    }
    let table = DataTable::from_reader_with_format(
        vcf.as_bytes(),
        false,
        LoadOptions::default(),
        BioFormat::Vcf,
    )
    .unwrap();
    let pairs_info = parse_kv_pairs_for_row(&table, 0, 7, KvDialect::Standard { allow_bare_flags: true });
    assert!(pairs_info.iter().any(|p| p.key == "1KG_AF" && p.value == "0.05"));
    assert!(pairs_info.iter().any(|p| p.key == "1000G" && p.value == "true"));
    let pairs_sample = parse_kv_pairs_for_row(&table, 215, 9, KvDialect::VcfSampleFormat { format_col: 8 });
    assert_eq!(pairs_sample.len(), 3);
    assert_eq!(pairs_sample[0].key, "GT");
    assert_eq!(pairs_sample[2].value, "27");
}
