use std::io::Cursor;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use vitab::cli::{dynamic_complete, parse_args};
use vitab::compress::{Compression, decompress_to_vec_limited, parse_byte_size};
use vitab::expr::{parse_and_compile, peek_external_file_columns};
use vitab::kv::parse_kv_pairs_with_flags;
use vitab::ops::{TableView, materialize_transpose};
use vitab::summary::compute_col_summary;
use vitab::table::{BioFormat, DataTable, LoadOptions, is_na_str, parse_f64_or_nan};
use vitab::tui::App;

#[test]
fn p0_filter_modal_dollar_quote_space_does_not_panic() {
    let table = DataTable::from_reader(
        b"gene\tscore\nEGFR\t10\nTP53\t20\n".as_slice(),
        false,
        LoadOptions::default(),
    )
    .unwrap();
    let mut app = App::new(table, None, None);
    // Open FilterModal -> Insert -> type `$" ` (previously panicked with slice 2..1!)
    app.handle_key(KeyEvent::new(KeyCode::Char('F'), KeyModifiers::SHIFT));
    app.handle_key(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
    for ch in ['$', '"', ' ', '=', '=', ' '] {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    // Also test Ex `:filter $" `
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    app.handle_key(KeyEvent::new(KeyCode::Char(':'), KeyModifiers::NONE));
    for ch in "filter $\" ".chars() {
        app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
}

#[test]
fn p0_shell_completion_quotes_metacharacters_and_drops_control_chars() {
    let dir = std::env::temp_dir().join(format!(
        "vitab_p1_comp_sec_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let tsv = dir.join("evil.tsv");
    std::fs::write(
        &tsv,
        "safe\t$(touch /tmp/pwned)\ta;id\tbad\x1b[31mcol\n1\t2\t3\t4\n",
    )
    .unwrap();

    let words = vec![
        "vitab".to_string(),
        tsv.to_string_lossy().into_owned(),
        "--cut".to_string(),
        "".to_string(),
    ];
    let cands = dynamic_complete(3, &words);
    assert!(cands.contains(&"safe".to_string()));
    assert!(
        cands.contains(&"'$(touch /tmp/pwned)'".to_string()),
        "command substitution must be single-quoted: {cands:?}"
    );
    assert!(
        cands.contains(&"'a;id'".to_string()),
        "semicolon command separator must be single-quoted: {cands:?}"
    );
    assert!(
        !cands.iter().any(|c| c.contains('\x1b')),
        "ANSI control chars must never appear in completion output: {cands:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p0_gff_vcf_disable_rfc4180_quotes_and_quoted_suffix_preserved() {
    // 1. GFF3 cell starting with literal `"` must not swallow subsequent rows, and `##FASTA ` with space stops parsing
    let gff = "##gff-version 3\nchr1\t.\tgene\t1\t100\t.\t+\t.\t\"unclosed_note\nchr1\t.\texon\t10\t50\t.\t+\t.\tID=e1\n##FASTA \n>chr1\nACGT\n";
    let t = DataTable::from_reader_with_format(
        gff.as_bytes(),
        false,
        LoadOptions::default(),
        BioFormat::Gff,
    )
    .unwrap();
    assert_eq!(t.num_rows(), 2);
    assert_eq!(t.cell(0, 8), "\"unclosed_note");
    assert_eq!(t.cell(1, 2), "exon");

    // 2. Standard TSV with non-RFC4180 `"5"-UTR` must not silently drop `-UTR`
    let tsv = "name\tval\n\"5\"-UTR\t100\n\"quoted\"\t200\n";
    let t2 = DataTable::from_reader(tsv.as_bytes(), false, LoadOptions::default()).unwrap();
    assert_eq!(t2.cell(0, 0), "\"5\"-UTR");
    assert_eq!(t2.cell(1, 0), "quoted");
}

#[test]
fn p0_at_file_supports_gff_and_single_hash_tsv_header() {
    let dir = std::env::temp_dir().join(format!(
        "vitab_p1_at_gff_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let gff_path = dir.join("genes.gff3");
    std::fs::write(
        &gff_path,
        "##gff-version 3\nchr7\tRefSeq\tgene\t1\t100\t.\t+\t.\tID=g1\n##FASTA \n>chr7\nACGT\n",
    )
    .unwrap();
    let hash_tsv = dir.join("counts.tsv");
    std::fs::write(&hash_tsv, "#gene\tcount\nEGFR\t10\n").unwrap();

    let main_t = DataTable::from_reader(
        b"chrom\tgene\nchr7\tEGFR\n>chr7\tTP53\nACGT\tKRAS\n".as_slice(),
        false,
        LoadOptions::default(),
    )
    .unwrap();

    let f_gff_named = parse_and_compile(
        &format!("$chrom in @{}:$seqid", gff_path.display()),
        &main_t,
        &[0, 1],
    )
    .unwrap();
    assert_eq!(f_gff_named.filter_rows_parallel(&main_t, &[0, 1, 2]), vec![0]);

    let f_gff_pos = parse_and_compile(
        &format!("$chrom in @{}:$1", gff_path.display()),
        &main_t,
        &[0, 1],
    )
    .unwrap();
    assert_eq!(
        f_gff_pos.filter_rows_parallel(&main_t, &[0, 1, 2]),
        vec![0],
        "##FASTA lines must not leak into positional @genes.gff3:$1"
    );

    let peek = peek_external_file_columns(&gff_path.to_string_lossy(), None, false);
    assert_eq!(peek[0].header.as_deref(), Some("seqid"));
    assert_eq!(peek[2].header.as_deref(), Some("type"));

    let f_hash = parse_and_compile(
        &format!("$gene in @{}:$#gene", hash_tsv.display()),
        &main_t,
        &[0, 1],
    )
    .unwrap();
    assert_eq!(f_hash.filter_rows_parallel(&main_t, &[0, 1, 2]), vec![0]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn p0_numeric_precision_and_non_finite_safety() {
    assert!(parse_f64_or_nan("inf").is_nan());
    assert!(parse_f64_or_nan("-inf").is_nan());
    assert!(parse_f64_or_nan("Infinity").is_nan());
    assert!(parse_f64_or_nan("1e-400").is_nan());
    assert!(is_na_str(" NA "));
    assert!(is_na_str("   "));

    let t = DataTable::from_reader(
        b"id_a\tid_b\tpval\tnote\n9007199254740992\t9007199254740993\t1e-400\tinf\n00123\t123\t0\t1000\n1.0\t1\t0.05\t50\n"
            .as_slice(),
        false,
        LoadOptions::default(),
    )
    .unwrap();
    let vis = [0, 1, 2, 3];

    let eq_cols = parse_and_compile("$id_a == $id_b", &t, &vis).unwrap();
    assert_eq!(
        eq_cols.filter_rows_parallel(&t, &[0, 1, 2]),
        vec![2],
        "only 1.0 == 1 must match; >2^53 ints and 00123 vs 123 must NOT match"
    );

    let eq_zero = parse_and_compile("$pval == 0", &t, &vis).unwrap();
    assert_eq!(
        eq_zero.filter_rows_parallel(&t, &[0, 1, 2]),
        vec![1],
        "1e-400 must not underflow to 0"
    );

    let gt_100 = parse_and_compile("$note > 100", &t, &vis).unwrap();
    assert_eq!(
        gt_100.filter_rows_parallel(&t, &[0, 1, 2]),
        vec![1],
        "string 'inf' must never match > 100"
    );

    // `$pval < 1e-350` must not silently become `< 0.0`
    assert!(parse_and_compile("$pval < 1e-350", &t, &vis).is_err());
}

#[test]
fn p0_decompression_bomb_and_byte_size_parser() {
    assert_eq!(parse_byte_size("4G").unwrap(), 4 * 1024 * 1024 * 1024);
    assert_eq!(parse_byte_size("512MiB").unwrap(), 512 * 1024 * 1024);
    assert_eq!(parse_byte_size("unlimited").unwrap(), usize::MAX);
    assert_eq!(parse_byte_size("0").unwrap(), usize::MAX);

    let payload = vec![b'A'; 4096];
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
    std::io::Write::write_all(&mut encoder, &payload).unwrap();
    let gz = encoder.finish().unwrap();

    let err = decompress_to_vec_limited(Cursor::new(&gz), Compression::Gzip, 1024).unwrap_err();
    assert!(err.to_string().contains("maximum decompressed size limit"));
    assert_eq!(
        decompress_to_vec_limited(Cursor::new(&gz), Compression::Gzip, 4096)
            .unwrap()
            .len(),
        4096
    );
}

#[test]
fn p1_summary_extreme_floats_vcf_1kg_and_cli_validation() {
    // 1. Extreme floats must not overflow quantile or sd to +inf
    let t = DataTable::from_reader(
        b"x\n-1e308\n1e308\n".as_slice(),
        false,
        LoadOptions::default(),
    )
    .unwrap();
    let sum = compute_col_summary(&t, &[0, 1], 0, "x".to_string());
    let num = sum.numeric.expect("numeric stats");
    assert!(num.median.is_finite(), "median overflowed: {}", num.median);
    assert_eq!(num.median, 0.0);
    assert!(num.sd.is_finite(), "sd overflowed: {}", num.sd);

    // 2. VCF INFO with 1KG_AF=0.05 must not drop DP/AF/ANN in VCF context
    let pairs = parse_kv_pairs_with_flags("DP=42;AF=0.1;1KG_AF=0.05;ANN=missense", true);
    assert_eq!(pairs.len(), 4);
    assert_eq!(pairs[2].key, "1KG_AF");

    // 3. `-D '"'` rejected & typo flags get did-you-mean suggestion & `--max-bytes` parsed
    assert!(parse_args(["vitab", "-D", "\"", "a.tsv"].into_iter().map(String::from)).is_err());
    let err = parse_args(["vitab", "--filtre", "$1 == 1", "a.tsv"].into_iter().map(String::from))
        .unwrap_err()
        .to_string();
    assert!(err.contains("--filter"), "expected did-you-mean hint: {err}");
    let args = parse_args(["vitab", "--max-bytes", "512M", "a.tsv"].into_iter().map(String::from))
        .unwrap();
    assert_eq!(args.max_bytes, Some(512 * 1024 * 1024));

    // 4. Transpose cell-limit guard
    let small = DataTable::from_owned(Some(vec!["a".into()]), vec![vec!["1".into()]], b'\t', None);
    let view = TableView::initial(&small);
    assert!(materialize_transpose(&small, &view).is_ok());

    // 5. BiDi override escaped in sanitize_tty_text
    let sanitized = vitab::sanitize_tty_text("abc\u{202e}def");
    assert!(!sanitized.contains('\u{202e}'));
    assert!(sanitized.contains("\\u{202e}"));
}
