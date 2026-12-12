use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use flate2::Compression;
use flate2::write::GzEncoder;
use vitab::compress::{Compression as VComp, decompress_to_vec, try_decompress_bgzf_parallel};
use vitab::ops::{SortKey, TableView, apply_unpack_detailed, clean_empty_columns};
use vitab::summary::{AggFn, GroupAggSpec, compute_col_summary, compute_group_summary};
use vitab::table::{DataTable, LoadOptions};

static TMP_SEQ: AtomicUsize = AtomicUsize::new(0);

fn unique_tmp_path(tag: &str, ext: &str) -> PathBuf {
    let n = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!(
        "vitab_phase3_{}_{}_{}.{}",
        std::process::id(),
        tag,
        n,
        ext
    ))
}

/// Constructs a valid multi-block BGZF stream (RFC 1952 with `BC` subfield) from `blocks`.
fn build_bgzf(blocks: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for block in blocks {
        let mut raw_deflate = Vec::new();
        {
            let mut enc = flate2::write::DeflateEncoder::new(&mut raw_deflate, Compression::fast());
            enc.write_all(block).unwrap();
            enc.finish().unwrap();
        }
        let crc = crc32_ieee(block);
        let isize_u32 = block.len() as u32;
        let bsize = (18 + raw_deflate.len() + 8 - 1) as u16;
        out.extend_from_slice(&[
            0x1f, 0x8b, 0x08, 0x04, // ID1, ID2, CM=deflate, FLG=FEXTRA
            0, 0, 0, 0, // MTIME
            0, 255, // XFL, OS
            6, 0, // XLEN = 6
            b'B', b'C', 2, 0, // SI1, SI2, SLEN = 2
        ]);
        out.extend_from_slice(&bsize.to_le_bytes());
        out.extend_from_slice(&raw_deflate);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&isize_u32.to_le_bytes());
    }
    // Standard empty BGZF EOF marker block.
    out.extend_from_slice(&[
        0x1f, 0x8b, 0x08, 0x04, 0, 0, 0, 0, 0, 255, 6, 0, b'B', b'C', 2, 0, 27, 0, 3, 0, 0, 0, 0,
        0, 0, 0, 0, 0,
    ]);
    out
}

fn crc32_ieee(data: &[u8]) -> u32 {
    let mut crc = 0xffff_ffffu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            if (crc & 1) != 0 {
                crc = (crc >> 1) ^ 0xedb8_8320;
            } else {
                crc >>= 1;
            }
        }
    }
    !crc
}

#[test]
fn parallel_cli_operations_preserve_order_and_results_across_thread_counts() {
    use std::fmt::Write as _;

    let path = unique_tmp_path("thread_counts", "tsv");
    let mut input = String::from("id\tscore\tattributes\r\n");
    for row in 0..8193 {
        let score = if row % 5 == 0 { "NA" } else { "4.25" };
        writeln!(input, "{row}\t{score}\tDP=7;Name=\"n{row}\"").unwrap();
    }
    input.push_str("8193\tNA\tDP=5;Name=last\textra\n");
    std::fs::write(&path, input).unwrap();

    let run = |threads: &str, args: &[&str]| {
        let output = Command::new(env!("CARGO_BIN_EXE_vitab"))
            .env("RAYON_NUM_THREADS", threads)
            .arg(&path)
            .args(args)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{args:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        output.stdout
    };
    for args in [
        &[][..],
        &["--filter", "$score >= 4", "--cut", "id,score"][..],
        &["--sort", "score:nr", "--cut", "id,score"][..],
        &["--unpack", "attributes", "--cut", "id,DP,Name"][..],
    ] {
        let single = run("1", args);
        for threads in ["4", "12"] {
            assert_eq!(run(threads, args), single, "{args:?} with {threads} threads");
        }
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn bgzf_parallel_inflate_matches_sequential_gzip() {
    let b1 = "chr1\t100\t200\tgeneA\n".repeat(400);
    let b2 = "chr2\t300\t400\tgeneB\n".repeat(400);
    let b3 = "chr3\t500\t600\tgeneC\n".repeat(400);
    let b4 = "chr4\t700\t800\tgeneD\n".repeat(400);
    let bgzf = build_bgzf(&[b1.as_bytes(), b2.as_bytes(), b3.as_bytes(), b4.as_bytes()]);

    let seq = decompress_to_vec(std::io::Cursor::new(&bgzf), VComp::Gzip)
        .expect("sequential gzip should succeed");
    let short = build_bgzf(&[b1.as_bytes()]);
    assert!(try_decompress_bgzf_parallel(&short, b1.len()).is_none());
    assert_eq!(decompress_to_vec(short.as_slice(), VComp::Gzip).unwrap(), b1.as_bytes());

    let truncated = &bgzf[..bgzf.len() - 1];
    assert!(try_decompress_bgzf_parallel(truncated, seq.len()).is_none());
    assert!(decompress_to_vec(truncated, VComp::Gzip).is_err());

    let mut corrupt = bgzf.clone();
    let first_block_len = u16::from_le_bytes([bgzf[16], bgzf[17]]) as usize + 1;
    corrupt[first_block_len - 8] ^= 1;
    for threads in [1, 4, 12] {
        let pool = rayon::ThreadPoolBuilder::new().num_threads(threads).build().unwrap();
        pool.install(|| {
            let par = try_decompress_bgzf_parallel(&bgzf, seq.len()).unwrap().unwrap();
            assert_eq!(par, seq);
            assert!(try_decompress_bgzf_parallel(&bgzf, seq.len() - 1).unwrap().is_err());
            assert!(try_decompress_bgzf_parallel(&corrupt, seq.len()).unwrap().is_err());
        });
    }

    // Limit enforcement must reject payloads exceeding max_bytes.
    let too_small = try_decompress_bgzf_parallel(&bgzf, 1024)
        .expect("valid BGZF should still be parsed for limit check");
    assert!(too_small.is_err());
}

#[test]
fn streaming_head_prefix_matches_full_load_on_large_gzipped_table() {
    let path = unique_tmp_path("head_prefix", "tsv.gz");
    {
        let f = std::fs::File::create(&path).unwrap();
        let mut gz = GzEncoder::new(f, Compression::fast());
        writeln!(gz, "##meta=version1").unwrap();
        writeln!(gz, "id\tval\tnote").unwrap();
        for i in 0..8_000 {
            writeln!(gz, "row_{i}\t{}\t\"hello\nline2_{i}\"", i * 3).unwrap();
        }
        gz.finish().unwrap();
    }

    let opts = LoadOptions {
        delimiter: b'\t',
        has_header: true,
        quote: Some(b'"'),
    };
    let fast = DataTable::from_path_head_prefix(&path, opts, true, 25).unwrap();
    let full = DataTable::from_path_with_explicit_delimiter(&path, opts, true).unwrap();
    let _ = std::fs::remove_file(&path);

    assert!(
        fast.num_rows() < full.num_rows(),
        "head prefix should stop early instead of reading all {} rows (read {})",
        full.num_rows(),
        fast.num_rows()
    );
    assert!(fast.num_rows() >= 25);
    assert_eq!(fast.headers(), full.headers());
    assert_eq!(fast.meta_lines(), full.meta_lines());
    for r in 0..25 {
        for c in 0..full.num_cols() {
            assert_eq!(fast.cell(r, c), full.cell(r, c), "mismatch at ({r}, {c})");
        }
    }
}

#[test]
fn aho_corasick_large_contains_set_matches_exact_semantics() {
    let needle_path = unique_tmp_path("ac_needles", "tsv");
    {
        let mut f = std::fs::File::create(&needle_path).unwrap();
        writeln!(f, "pat").unwrap();
        for i in 0..400 {
            writeln!(f, "TOKEN_{i:04}").unwrap();
        }
    }
    let mut rows = Vec::new();
    for i in 0..500 {
        let val = if i % 7 == 0 {
            format!("prefix_TOKEN_{:04}_suffix", i % 400)
        } else {
            format!("plain_value_{i}")
        };
        rows.push(vec![i.to_string(), val]);
    }
    let table = DataTable::from_owned(
        Some(vec!["id".into(), "text".into()]),
        rows,
        b'\t',
        Some(b'"'),
    );
    let expr_str = format!("$text contains @\"{}\":$pat", needle_path.display());
    let mut view = TableView::initial(&table);
    view.push_drilldown(&table, expr_str).unwrap();
    let _ = std::fs::remove_file(&needle_path);

    let expected: Vec<u32> = (0..500u32).filter(|r| r % 7 == 0).collect();
    assert_eq!(*view.row_indices, expected);
}

#[test]
fn incremental_sort_drilldown_clean_and_parallel_summary_are_exact() {
    let mut rows = Vec::with_capacity(6_000);
    for i in 0..6_000 {
        let grp = format!("G{}", i % 10);
        let score = ((i * 73) % 1000) as f64 / 10.0;
        let kv = format!("ID=g{i};DP={};TAG=t{}", i % 50, i % 5);
        rows.push(vec![
            grp,
            format!("{score:.1}"),
            String::new(), // always-empty column for clean_empty_columns
            kv,
        ]);
    }
    let mut table = DataTable::from_owned(
        Some(vec![
            "grp".into(),
            "score".into(),
            "empty".into(),
            "attr".into(),
        ]),
        rows,
        b'\t',
        Some(b'"'),
    );

    let mut view = TableView::initial(&table);
    let clean = clean_empty_columns(&table, &view);
    assert_eq!(clean.hidden_col_names, vec!["empty"]);
    assert_eq!(clean.kept_col_order, vec![0, 1, 3]);
    view.apply_col_order(&table, clean.kept_col_order).unwrap();
    assert_eq!(view.col_order, vec![0, 1, 3]);

    // Incremental sort & drilldown
    view.set_sort(
        &table,
        Some(vec![SortKey {
            col: vitab::expr::ColRef::Index(2),
            reverse: true,
            numeric: true,
        }]),
    )
    .unwrap();
    let mut ref_view = view.clone();
    ref_view.recompute(&table).unwrap();
    assert_eq!(view.row_indices, ref_view.row_indices);

    view.push_drilldown(&table, "$grp == \"G3\"".to_string())
        .unwrap();
    let mut ref_after_dd = view.clone();
    ref_after_dd.recompute(&table).unwrap();
    assert_eq!(view.row_indices, ref_after_dd.row_indices);
    assert_eq!(view.row_indices.len(), 600);
    for expr in ["$grp == \"G3\"", "$grp == \"absent\"", "$grp == \"G3\""] {
        view.push_drilldown(&table, expr.to_string()).unwrap();
        let mut full = view.clone();
        full.recompute(&table).unwrap();
        assert_eq!(view.row_indices, full.row_indices);
    }
    assert!(view.row_indices.is_empty());
    view.set_sort(&table, None).unwrap();
    assert!(view.row_indices.is_empty());

    // Parallel column summary & group summary (> 4096 rows on full view)
    let full_view = TableView::initial(&table);
    let col_sum = compute_col_summary(&table, &full_view.row_indices, 1, "score".to_string());
    assert_eq!(col_sum.total_rows, 6_000);
    assert_eq!(col_sum.non_na, 6_000);
    let stats = col_sum.numeric.unwrap();
    assert!((stats.min - 0.0).abs() < 1e-9);
    assert!((stats.max - 99.9).abs() < 1e-9);

    let grp_sum = compute_group_summary(
        &table,
        &full_view.row_indices,
        0,
        "grp".to_string(),
        &[
            GroupAggSpec {
                phys_col: 1,
                label: "score".to_string(),
                func: AggFn::Mean,
            },
            GroupAggSpec {
                phys_col: 1,
                label: "score".to_string(),
                func: AggFn::Median,
            },
            GroupAggSpec {
                phys_col: 1,
                label: "score".to_string(),
                func: AggFn::Min,
            },
            GroupAggSpec {
                phys_col: 1,
                label: "score".to_string(),
                func: AggFn::Max,
            },
            GroupAggSpec {
                phys_col: 1,
                label: "score".to_string(),
                func: AggFn::Sum,
            },
        ],
    );
    assert_eq!(grp_sum.rows.len(), 10);
    assert!(grp_sum.rows.iter().all(|r| r.count == 600));
    assert!(grp_sum.rows.iter().all(|r| r.aggs.iter().all(Option::is_some)));

    // PackedCol unpack + snapshot restore retains values
    let unpack_view = TableView::initial(&table);
    let keys = vec!["ID".to_string(), "DP".to_string()];
    let report =
        apply_unpack_detailed(&mut table, &unpack_view, 3, Some(&keys), false, None).unwrap();
    assert_eq!(report.col_names, vec!["ID", "DP"]);
    let dp_col = table.num_cols() - 1;
    assert_eq!(table.cell(17, dp_col).as_ref(), "17");
    let snap = table.snapshot_extra_columns();
    table.restore_extra_columns(&snap);
    assert_eq!(table.cell(17, dp_col).as_ref(), "17");
}

#[test]
fn sorted_kv_drilldown_matches_full_recompute() {
    let table = DataTable::from_owned(
        Some(vec!["score".into(), "tags".into()]),
        (0..600).map(|i| {
            let cell = if i < 300 { "gene:EGFR,tag:x" } else { "gene=TP53;tag=y" };
            vec![i.to_string(), cell.into()]
        }).collect(),
        b'\t',
        None,
    );
    let mut view = TableView::initial(&table);
    view.set_sort(&table, Some(vec![SortKey {
        col: vitab::expr::ColRef::Index(1),
        reverse: true,
        numeric: true,
    }])).unwrap();
    view.push_drilldown(&table, r#"has_kv($tags, "gene", "EGFR")"#.into()).unwrap();
    let mut full = view.clone();
    full.recompute(&table).unwrap();
    let expected: Vec<u32> = (0..300).rev().collect();
    assert_eq!(view.row_indices.as_ref(), full.row_indices.as_ref());
    assert_eq!(view.row_indices.as_ref(), expected.as_slice());
}

#[test]
fn cli_head_schema_depends_only_on_header_and_selected_records() {
    let path = unique_tmp_path("head_schema", "tsv");
    for (args, prefix) in [
        (vec!["--head", "1"], "a\tb\n1\t\"two\nlines\"\n"),
        (vec!["-H", "--head", "1"], "1\t\"two\nlines\"\n"),
        (vec!["--head", "0"], "a\tb\n"),
    ] {
        let run = |data: &str| {
            std::fs::write(&path, data).unwrap();
            let output = std::process::Command::new(env!("CARGO_BIN_EXE_vitab"))
                .arg(&path).args(&args).output().unwrap();
            assert!(output.status.success(), "{:?}", output.stderr);
            output.stdout
        };
        let expected = run(prefix);
        assert_eq!(run(&format!("{prefix}3\t4\t5\n")), expected);
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn cli_head_crosses_sniff_window_and_respects_input_limits() {
    let path = unique_tmp_path("long_quote", "tsv");
    let record = format!("1\t\"{}\n{}\"\r\n", "x".repeat(65_500), "y".repeat(3_000));
    let data = format!("id\tnote\r\n{record}{}", "2\tshort\r\n".repeat(10_000));
    std::fs::write(&path, &data).unwrap();

    let args = ["-d", "tab", "--head", "1", "--cut", "note"];
    let file = Command::new(env!("CARGO_BIN_EXE_vitab"))
        .arg(&path).args(args).args(["--max-bytes", "128KiB"]).output().unwrap();
    let stdin = |limit, explicit_delimiter| {
        let stdin_args = if explicit_delimiter { &args[..] } else { &args[2..] };
        let mut child = Command::new(env!("CARGO_BIN_EXE_vitab"))
            .arg("-").args(stdin_args).args(["--max-bytes", limit])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
        let mut input = child.stdin.take().unwrap();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                if let Err(err) = input.write_all(data.as_bytes()) {
                    assert_eq!(err.kind(), std::io::ErrorKind::BrokenPipe);
                }
                drop(input);
            });
            child.wait_with_output().unwrap()
        })
    };
    assert!(file.status.success(), "{}", String::from_utf8_lossy(&file.stderr));
    let expected = format!("note\n{}\n", record.strip_prefix("1\t").unwrap().trim_end());
    assert_eq!(file.stdout, expected.as_bytes());
    let automatic = stdin("128KiB", false);
    assert!(!automatic.status.success());
    assert!(String::from_utf8_lossy(&automatic.stderr).contains("size limit"));
    let too_small = stdin("64KiB", true);
    assert!(!too_small.status.success());
    let prefix = stdin("128KiB", true);
    assert!(prefix.status.success(), "{}", String::from_utf8_lossy(&prefix.stderr));
    assert_eq!(prefix.stdout, file.stdout);
    let full = stdin("unlimited", false);
    assert!(full.status.success(), "{}", String::from_utf8_lossy(&full.stderr));
    assert_eq!(full.stdout, file.stdout);

    let mut child = Command::new(env!("CARGO_BIN_EXE_vitab"))
        .arg(&path).args(args).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
    drop(child.stdout.take());
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    std::fs::remove_file(path).unwrap();
}

#[test]
fn cli_bed_head_matches_explicit_and_inferred_headers() {
    let path = unique_tmp_path("head_header", "bed");
    for header in ["", "chrom\tchromStart\tchromEnd\tname\n", "#chrom\tchromStart\tchromEnd\tname\n"] {
        std::fs::write(&path, format!("track name=peaks\n{header}chr1\t0\t10\ta\nchr1\t10\t30\tb\t1\t+\n")).unwrap();
        let output = Command::new(env!("CARGO_BIN_EXE_vitab"))
            .arg(&path).args(["--head", "1", "--cut", "name,chromStart"]).output().unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        assert_eq!(output.stdout, b"name\tchromStart\na\t0\n");
    }
    std::fs::remove_file(path).unwrap();
}

#[test]
fn bgzf_rejects_nonempty_block_with_zero_declared_size() {
    let mut data = build_bgzf(&[b"first", b"second", b"third", b"fourth", b"fifth"]);
    let end = usize::from(u16::from_le_bytes([data[16], data[17]])) + 1;
    data[end - 4..end].fill(0);
    assert!(try_decompress_bgzf_parallel(&data, 1024).unwrap().is_err());
}
