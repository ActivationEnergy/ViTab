//! End-to-end CLI & binary acceptance tests for SAM input format, headless SAM auto-detection,
//! `--filetype` validation, early BAM/CRAM rejection, native overwrite protection, and completion
//! (T01–T05, T10 CLI, T12, T13).

use std::io::Write;
use std::process::{Command, Stdio};

use flate2::{Compression as GzLevel, write::GzEncoder};

fn vitab() -> Command {
    Command::new(env!("CARGO_BIN_EXE_vitab"))
}

fn run_stdin(args: &[&str], input: &[u8]) -> std::process::Output {
    let mut child = vitab()
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(input).unwrap();
    child.wait_with_output().unwrap()
}

const SAM_HEADER: &str = "@HD\tVN:1.6\tSO:coordinate\n@SQ\tSN:chr1\tLN:1000\n";
const SAM_R1: &str = "pair01\t99\tchr1\t101\t60\t4M\t=\t151\t54\tACGT\tIIII\tNM:i:0\tAS:i:4\n";
const SAM_R2: &str = "pair01\t147\tchr1\t151\t45\t4M\t=\t101\t-54\tTGCA\tIIII\tNM:i:1\n";

#[test]
fn t01_headed_headless_file_stdin_dash_and_gzip_sam_agree_on_records_and_columns() {
    let dir = tempfile::tempdir().unwrap();
    let headed = format!("{SAM_HEADER}{SAM_R1}{SAM_R2}");
    let headless = format!("{SAM_R1}{SAM_R2}");
    let expected = "QNAME\tFLAG\tMAPQ\ttags\npair01\t99\t60\t\"NM:i:0\tAS:i:4\"\npair01\t147\t45\tNM:i:1\n";

    // 1. Headed stdin (auto)
    let out = run_stdin(&["--no-tui", "--cut", "QNAME,FLAG,MAPQ,tags"], headed.as_bytes());
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);

    // 2. Headless stdin (auto high-confidence detection)
    let out = run_stdin(&["--no-tui", "--cut", "QNAME,FLAG,MAPQ,tags"], headless.as_bytes());
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);

    // 3. Headless stdin via explicit `-` and `--filetype sam` / `--filetype=SAM`
    for args in [
        &["-", "--filetype", "sam", "--no-tui", "--cut", "QNAME,FLAG,MAPQ,tags"][..],
        &["--filetype=SAM", "--no-tui", "--cut", "QNAME,FLAG,MAPQ,tags"][..],
    ] {
        let out = run_stdin(args, headless.as_bytes());
        assert!(out.status.success(), "args={args:?} out={out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
    }

    // 4. `.sam` file & `.txt` file with `--filetype sam` & `.gz` compressed headless stream
    let sam_path = dir.path().join("reads.sam");
    let txt_path = dir.path().join("reads.txt");
    std::fs::write(&sam_path, &headed).unwrap();
    std::fs::write(&txt_path, &headless).unwrap();

    for (path, extra) in [(&sam_path, vec![]), (&txt_path, vec!["--filetype", "sam"])] {
        let mut cmd = vitab();
        cmd.arg(path)
            .args(&extra)
            .args(["--no-tui", "--cut", "QNAME,FLAG,MAPQ,tags"]);
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
    }

    let mut gz = GzEncoder::new(Vec::new(), GzLevel::default());
    gz.write_all(headless.as_bytes()).unwrap();
    let gz_bytes = gz.finish().unwrap();
    let out = run_stdin(&["--no-tui", "--cut", "QNAME,FLAG,MAPQ,tags"], &gz_bytes);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), expected);
}

#[test]
fn t02_edge_records_single_empty_header_only_hash_qname_and_weak_evidence_hint() {
    // Empty input with `--filetype sam`: 12 logical columns, 0 data rows
    let out = run_stdin(&["--filetype", "sam", "--head", "0", "--no-tui"], b"");
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "QNAME\tFLAG\tRNAME\tPOS\tMAPQ\tCIGAR\tRNEXT\tPNEXT\tTLEN\tSEQ\tQUAL\ttags\n"
    );

    // Header-only SAM with `--filetype sam`
    let out = run_stdin(&["--filetype", "sam", "--head", "0", "--no-tui"], SAM_HEADER.as_bytes());
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "QNAME\tFLAG\tRNAME\tPOS\tMAPQ\tCIGAR\tRNEXT\tPNEXT\tTLEN\tSEQ\tQUAL\ttags\n"
    );

    // Single record: auto mode stays TSV and emits weak-SAM hint on stderr; `--filetype sam` parses it as 1 data row
    let auto_single = run_stdin(&["--head", "0", "--cut", "1,5", "--no-tui"], SAM_R1.as_bytes());
    assert!(auto_single.status.success(), "{auto_single:?}");
    assert_eq!(String::from_utf8_lossy(&auto_single.stdout), "pair01\t60\n");
    assert!(
        String::from_utf8_lossy(&auto_single.stderr).contains("--filetype sam"),
        "expected stderr hint, got: {}",
        String::from_utf8_lossy(&auto_single.stderr)
    );

    let explicit_single = run_stdin(
        &["--filetype", "sam", "--cut", "QNAME,MAPQ", "--no-tui"],
        SAM_R1.as_bytes(),
    );
    assert!(explicit_single.status.success(), "{explicit_single:?}");
    assert_eq!(
        String::from_utf8_lossy(&explicit_single.stdout),
        "QNAME\tMAPQ\npair01\t60\n"
    );

    // QNAME starting with '#' + QUAL containing '"' + MAPQ 255 + negative TLEN
    let tricky = "#read1\t99\tchr1\t10\t255\t4M\t=\t50\t-40\tACGT\t\"III\tNM:i:0\n#read2\t147\tchr1\t50\t255\t4M\t=\t10\t40\tTGCA\t\"III\tRG:Z:a:b\n";
    let out = run_stdin(&["--cut", "QNAME,QUAL,tags", "--no-tui"], tricky.as_bytes());
    assert!(out.status.success(), "{out:?}");
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "QNAME\tQUAL\ttags\n#read1\t\"\"\"III\"\tNM:i:0\n#read2\t\"\"\"III\"\tRG:Z:a:b\n"
    );
}

#[test]
fn t03_non_sam_inputs_and_explicit_tsv_override_preserve_plain_semantics() {
    // Fake 11-column inventory table must NOT become SAM
    let inventory = "item\t99\tbin1\t10\t60\tbox\t*\t0\t0\tred\tgood\nitem2\t147\tbin2\t20\t50\tbag\t*\t0\t0\tblue\tgood\n";
    let out = run_stdin(&["--cut", "1,6", "--no-tui"], inventory.as_bytes());
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "item\tbox\nitem2\tbag\n");

    // Plain TSV that is byte-identical to valid SAM can be forced to TSV via `--filetype tsv`
    let sam_like = format!("{SAM_R1}{SAM_R2}");
    let out = run_stdin(&["--filetype", "tsv", "--head", "0", "--cut", "1,5", "--no-tui"], sam_like.as_bytes());
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "pair01\t60\n");

    // Named `.tsv` file that looks like SAM stays TSV in auto mode (no headless SAM expansion for named files)
    let dir = tempfile::tempdir().unwrap();
    let tsv_path = dir.path().join("looks_like_sam.tsv");
    std::fs::write(&tsv_path, &sam_like).unwrap();
    let out = vitab()
        .arg(&tsv_path)
        .args(["--head", "0", "--cut", "1,5", "--no-tui"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(String::from_utf8_lossy(&out.stdout), "pair01\t60\n");
}

#[test]
fn t04_t13_invalid_sam_line_21_and_option_conflicts_fail_cleanly_without_partial_stdout() {
    // 20 valid headless SAM lines followed by invalid MAPQ=300 on line 21
    let mut twenty_one = String::new();
    for i in 1..=20 {
        twenty_one.push_str(&format!(
            "r{i}\t0\tchr1\t{}\t60\t4M\t*\t0\t0\tACGT\tIIII\tNM:i:0\n",
            i * 10
        ));
    }
    twenty_one.push_str("r21\t0\tchr1\t210\t300\t4M\t*\t0\t0\tACGT\tIIII\tNM:i:0\n");

    let out = run_stdin(&["--no-tui"], twenty_one.as_bytes());
    assert!(!out.status.success());
    assert!(out.stdout.is_empty(), "must not emit partial stdout on error");
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("line 21") && stderr.contains("MAPQ"), "stderr={stderr}");
    assert!(stderr.contains("--filetype tsv"), "auto error should suggest --filetype tsv: {stderr}");

    // T04: Existing `-o target.tsv` must remain untouched when line-21 SAM validation fails
    let dir = tempfile::tempdir().unwrap();
    let existing_out = dir.path().join("existing_target.tsv");
    std::fs::write(&existing_out, "KEEP_EXISTING_TARGET\n").unwrap();
    let out_o = run_stdin(
        &["-o", existing_out.to_str().unwrap()],
        twenty_one.as_bytes(),
    );
    assert!(!out_o.status.success());
    assert_eq!(
        std::fs::read_to_string(&existing_out).unwrap(),
        "KEEP_EXISTING_TARGET\n",
        "failed SAM load must leave existing -o target untouched"
    );

    // Option conflicts rejected without consuming stdin
    for bad_args in [
        &["--filetype", "sam", "-d", ",", "--no-tui"][..],
        &["--filetype", "sam", "-H", "--no-tui"][..],
        &["--filetype", "sam", "--header", "--no-tui"][..],
        &["--filetype", "sam", "--quote", "\"", "--no-tui"][..],
        &["--filetype", "tsv", "-d", ",", "--no-tui"][..],
        &["--filetype", "csv", "-d", "tab", "--no-tui"][..],
        &["--filetype", "sam", "--filetype", "tsv", "--no-tui"][..],
        &["--filetype", "bam", "--no-tui"][..],
        &["--format", "sam", "--no-tui"][..],
        &["--diff", "--filetype", "sam", "a.tsv", "b.tsv"][..],
        &["--filetype", "sam", "--diff", "a.tsv", "b.tsv"][..],
    ] {
        let out = run_stdin(bad_args, b"");
        assert!(!out.status.success(), "expected failure for {bad_args:?}");
        assert!(out.stdout.is_empty());
    }

    // Equivalent options allowed: `--filetype sam -d tab --no-quote`
    let ok = run_stdin(
        &["--filetype", "sam", "-d", "tab", "--no-quote", "--head", "1", "--cut", "QNAME", "--no-tui"],
        SAM_R1.as_bytes(),
    );
    assert!(ok.status.success(), "{ok:?}");
    assert_eq!(String::from_utf8_lossy(&ok.stdout), "QNAME\npair01\n");
}

#[test]
fn t05_bam_and_cram_streams_rejected_early_even_with_small_max_bytes() {
    let mut raw_bam = b"BAM\x01".to_vec();
    raw_bam.resize(65_536, 0x55);
    let mut gz = GzEncoder::new(Vec::new(), GzLevel::fast());
    gz.write_all(&raw_bam).unwrap();
    let gz_bam = gz.finish().unwrap();

    // Compressed BAM stream with `--max-bytes 48` must report BAM conversion, NOT decompression limit
    let out = run_stdin(&["--max-bytes", "48", "--no-tui"], &gz_bam);
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("samtools view -h"),
        "expected BAM hint, got stderr={stderr}"
    );

    // Uncompressed CRAM stream
    let out = run_stdin(&["--max-bytes", "48", "--no-tui"], b"CRAM\x03\x00payload");
    assert!(!out.status.success());
    assert!(String::from_utf8_lossy(&out.stderr).contains("samtools view -h"));

    // Fix #4: `-d tab --head 5 --max-bytes 48` fastpath on gzipped BAM still reports BAM conversion
    let out = run_stdin(
        &["-d", "tab", "--head", "5", "--max-bytes", "48", "--no-tui"],
        &gz_bam,
    );
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("samtools view -h"),
        "head fastpath must reject BAM early, got stderr={stderr}"
    );
}

#[test]
fn t10_cli_native_sam_source_protected_even_via_format_tsv_and_symlink_alias() {
    let dir = tempfile::tempdir().unwrap();
    let sam_path = dir.path().join("reads.sam");
    let alias_path = dir.path().join("alias.txt");
    let content = format!("{SAM_HEADER}{SAM_R1}{SAM_R2}");
    std::fs::write(&sam_path, &content).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(&sam_path, &alias_path).unwrap();

    #[cfg(unix)]
    {
        let out = vitab()
            .arg(&sam_path)
            .args(["--filetype", "tsv", "-o"])
            .arg(&alias_path)
            .output()
            .unwrap();
        assert!(!out.status.success(), "must refuse overwriting .sam via symlink alias");
        assert_eq!(std::fs::read_to_string(&sam_path).unwrap(), content);
    }
}

#[test]
fn t12_dynamic_completion_supports_format_values_and_sam_columns_without_file() {
    // `--filetype <Tab>`
    let out = vitab()
        .args(["__complete", "2", "--", "vitab", "--filetype", ""])
        .output()
        .unwrap();
    assert!(out.status.success());
    let stdout = String::from_utf8_lossy(&out.stdout);
    for fmt in ["auto", "sam", "tsv", "csv"] {
        assert!(stdout.lines().any(|l| l == fmt), "missing {fmt} in {stdout}");
    }

    // `--filetype=s<Tab>`
    let out = vitab()
        .args(["__complete", "1", "--", "vitab", "--filetype=s"])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "--filetype=sam");

    // Stdin pipeline with `--filetype sam --cut <Tab>` completes QNAME/MAPQ/tags without reading stdin
    let out = vitab()
        .args(["__complete", "4", "--", "vitab", "--filetype", "sam", "--cut", "Q"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let cols = String::from_utf8_lossy(&out.stdout);
    assert!(cols.lines().any(|l| l == "QNAME"), "cols={cols}");
    assert!(cols.lines().any(|l| l == "QUAL"), "cols={cols}");

    // `.txt` file with `--filetype=sam --cut M<Tab>` completes MAPQ
    let dir = tempfile::tempdir().unwrap();
    let txt = dir.path().join("reads.txt");
    std::fs::write(&txt, SAM_R1).unwrap();
    let out = vitab()
        .args([
            "__complete",
            "4",
            "--",
            "vitab",
            txt.to_str().unwrap(),
            "--filetype=sam",
            "--cut",
            "M",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "MAPQ");

    // Minor #5: `--` terminates option parsing, and `-o --filetype=sam` is an option value,
    // so neither should inject SAM columns into dynamic completion.
    let plain = dir.path().join("plain.tsv");
    std::fs::write(&plain, "alpha\tbeta\n1\t2\n").unwrap();
    let after_dd = vitab()
        .args(["__complete", "2", "--", "vitab", "--cut", "Q", "--", "--filetype=sam"])
        .output()
        .unwrap();
    assert!(after_dd.status.success());
    assert!(
        !String::from_utf8_lossy(&after_dd.stdout).contains("QNAME"),
        "must not treat post-`--` token as --filetype=sam: {}",
        String::from_utf8_lossy(&after_dd.stdout)
    );
    let after_out_opt = vitab()
        .args([
            "__complete",
            "5",
            "--",
            "vitab",
            plain.to_str().unwrap(),
            "-o",
            "--filetype=sam",
            "--cut",
            "Q",
        ])
        .output()
        .unwrap();
    assert!(after_out_opt.status.success());
    assert!(
        !String::from_utf8_lossy(&after_out_opt.stdout).contains("QNAME"),
        "must not treat `-o` value as --filetype=sam: {}",
        String::from_utf8_lossy(&after_out_opt.stdout)
    );
}

#[test]
fn minor1_sam_file_with_no_header_uses_raw_line_mode_while_keeping_native_protection() {
    let dir = tempfile::tempdir().unwrap();
    let sam_path = dir.path().join("reads.sam");
    let content = format!("{SAM_HEADER}{SAM_R1}{SAM_R2}");
    std::fs::write(&sam_path, &content).unwrap();

    // `vitab reads.sam -H --head 2 --no-tui` inspects raw lines (`@HD` & `@SQ`), not synthesized `QNAME`
    let out = vitab()
        .arg(&sam_path)
        .args(["-H", "--head", "2", "--no-tui"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(stdout.starts_with("@HD\tVN:1.6"), "expected raw @HD line, got: {stdout}");
    assert!(!stdout.contains("QNAME"), "must not synthesize QNAME header under -H: {stdout}");

    // Native `.sam` write protection still holds even under `-H`!
    let out_ow = vitab()
        .arg(&sam_path)
        .args(["-H", "-o"])
        .arg(&sam_path)
        .output()
        .unwrap();
    assert!(!out_ow.status.success(), "must still refuse overwriting .sam under -H");
    assert_eq!(std::fs::read_to_string(&sam_path).unwrap(), content);

    // R1 Finding 1: `.sam -H -d ,` must honor explicit `-d ,` instead of silently clobbering to tab
    let comma_sam = dir.path().join("comma.sam");
    std::fs::write(&comma_sam, "a,b\n1,2\n").unwrap();
    let out_d = vitab()
        .arg(&comma_sam)
        .args(["-H", "-d", ",", "--cut", "2", "--no-tui"])
        .output()
        .unwrap();
    assert!(out_d.status.success(), "{out_d:?}");
    assert_eq!(String::from_utf8_lossy(&out_d.stdout), "b\n2\n");

    // R1 Finding 2: `.sam -H` with Phred Q=1 `"` in QUAL must NOT swallow subsequent lines
    let quoted_qual_sam = dir.path().join("quoted_qual.sam");
    std::fs::write(
        &quoted_qual_sam,
        "@HD\tVN:1.6\nr1\t99\tchr1\t10\t60\t4M\t=\t50\t40\tACGT\t\"III\nr2\t147\tchr1\t50\t60\t4M\t=\t10\t-40\tTGCA\tIIII\n",
    )
    .unwrap();
    let out_q = vitab()
        .arg(&quoted_qual_sam)
        .args(["-H", "--cut", "1", "--no-tui"])
        .output()
        .unwrap();
    assert!(out_q.status.success(), "{out_q:?}");
    assert_eq!(String::from_utf8_lossy(&out_q.stdout), "@HD\nr1\nr2\n");

    // R1 Findings 3, 4, 5: dynamic completion with short `-o =`, `-d =`, cursor on Bash `=` / `-f` / `-k`,
    // and colon-split `--unpack tags : --filetype=sam` must all preserve `--filetype=sam` / `--filetype sam`.
    let cases: &[(&str, &[&str], &[&str])] = &[
        ("short -o =", &["__complete", "5", "--", "vitab", "-o", "=", "--filetype=sam", "--cut", ""], &["QNAME", "FLAG", "POS", "tags"]),
        ("short -d =", &["__complete", "6", "--", "vitab", "-d", "=", "--filetype", "sam", "--cut", ""], &["QNAME", "FLAG", "POS", "tags"]),
        ("cursor on --cut =", &["__complete", "2", "--", "vitab", "--cut", "=", "--filetype", "sam"], &["QNAME", "FLAG", "POS", "tags"]),
        ("cursor on --filter =", &["__complete", "2", "--", "vitab", "--filter", "=", "--filetype", "sam"], &["$QNAME", "$FLAG", "$POS"]),
        ("cursor on --sort =", &["__complete", "2", "--", "vitab", "--sort", "=", "--filetype", "sam"], &["QNAME", "FLAG", "POS", "tags"]),
        ("cursor on --cut -f", &["__complete", "2", "--", "vitab", "--cut", "-f", "--filetype", "sam"], &["-FLAG", "-f"]),
        ("cursor on --sort -k", &["__complete", "2", "--", "vitab", "--sort", "-k", "--filetype", "sam"], &["-kQNAME", "-kFLAG", "-kPOS", "-ktags"]),
        ("colon boundary --sort POS :", &["__complete", "6", "--", "vitab", "--sort", "POS", ":", "--filetype=sam", "--cut", ""], &["QNAME", "FLAG", "POS", "tags"]),
    ];
    for (label, args, expected) in cases {
        let out = vitab().args(*args).output().unwrap();
        assert!(out.status.success(), "{label}: {out:?}");
        let stdout = String::from_utf8_lossy(&out.stdout);
        let lines: Vec<&str> = stdout.lines().collect();
        for tok in *expected {
            assert!(
                lines.contains(tok),
                "case `{label}` missing expected completion `{tok}`; lines={lines:?}"
            );
        }
    }
    // Also verify `--sort -k <TAB> --filetype sam` (cursor AFTER `-k`) completes SAM columns
    let after_sort_k = vitab()
        .args(["__complete", "3", "--", "vitab", "--sort", "-k", "", "--filetype", "sam"])
        .output()
        .unwrap();
    assert!(after_sort_k.status.success(), "{after_sort_k:?}");
    let after_sort_k_lines: Vec<String> = String::from_utf8_lossy(&after_sort_k.stdout)
        .lines()
        .map(str::to_string)
        .collect();
    for tok in ["QNAME", "FLAG", "POS", "tags"] {
        assert!(
            after_sort_k_lines.iter().any(|l| l == tok),
            "--sort -k <TAB> missing `{tok}`; lines={after_sort_k_lines:?}"
        );
    }

    // R2 Finding 1: mid-line `--unpack INFO:<TAB> data.tsv` must not swallow `data.tsv`
    let kv_file = dir.path().join("kv.tsv");
    std::fs::write(&kv_file, "id\tINFO\n1\tDP=10;AF=0.5\n").unwrap();
    let r2_1 = vitab()
        .args([
            "__complete",
            "3",
            "--",
            "vitab",
            "--unpack",
            "INFO",
            ":",
            kv_file.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(r2_1.status.success(), "{r2_1:?}");
    assert!(
        String::from_utf8_lossy(&r2_1.stdout).contains("DP"),
        "mid-line --unpack INFO:<TAB> swallowed file: {}",
        String::from_utf8_lossy(&r2_1.stdout)
    );

    // R2 Finding 2: `--unpack -s ';=' :ID` and `--unpack --sep=/~ :ID` must not absorb separator into `:ID`
    let kv_semi = dir.path().join("kv_semi.tsv");
    std::fs::write(&kv_semi, "id\tattrs\n1\tID=g1;Name=foo\n").unwrap();
    let r2_2a = vitab()
        .args([
            "__complete",
            "6",
            "--",
            "vitab",
            kv_semi.to_str().unwrap(),
            "--unpack",
            "-s",
            "';='",
            ":",
            "I",
        ])
        .output()
        .unwrap();
    assert!(r2_2a.status.success(), "{r2_2a:?}");
    assert!(
        String::from_utf8_lossy(&r2_2a.stdout).contains("ID"),
        "quoted -s ';=' broke :ID completion: {}",
        String::from_utf8_lossy(&r2_2a.stdout)
    );
    let r2_2b = vitab()
        .args([
            "__complete",
            "5",
            "--",
            "vitab",
            kv_semi.to_str().unwrap(),
            "--unpack",
            "--sep=;=",
            ":",
            "I",
        ])
        .output()
        .unwrap();
    assert!(r2_2b.status.success(), "{r2_2b:?}");
    assert!(
        String::from_utf8_lossy(&r2_2b.stdout).contains("ID"),
        "--sep=;= broke :ID completion: {}",
        String::from_utf8_lossy(&r2_2b.stdout)
    );

    // R2 Finding 3: explicit `--filetype sam -H --unpack tags:<TAB>` must still discover SAM tags
    let r2_3 = vitab()
        .args([
            "__complete",
            "8",
            "--",
            "vitab",
            sam_path.to_str().unwrap(),
            "-H",
            "--filetype",
            "sam",
            "--unpack",
            "tags",
            ":",
            "",
        ])
        .output()
        .unwrap();
    assert!(r2_3.status.success(), "{r2_3:?}");
    assert!(
        String::from_utf8_lossy(&r2_3.stdout).contains("NM"),
        "--filetype sam -H lost SAM tags completion: {}",
        String::from_utf8_lossy(&r2_3.stdout)
    );

    // R2 Finding 4: `--unpack --sep=;= = kv.tsv --cut <TAB>` must not swallow `kv.tsv`
    let r2_4 = vitab()
        .args([
            "__complete",
            "6",
            "--",
            "vitab",
            "--unpack",
            "--sep=;=",
            "=",
            kv_file.to_str().unwrap(),
            "--cut",
            "",
        ])
        .output()
        .unwrap();
    assert!(r2_4.status.success(), "{r2_4:?}");
    assert!(
        String::from_utf8_lossy(&r2_4.stdout).contains("INFO"),
        "--unpack --sep=;= = swallowed file: {}",
        String::from_utf8_lossy(&r2_4.stdout)
    );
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

fn build_bgzf(blocks: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for block in blocks {
        let mut raw_deflate = Vec::new();
        {
            let mut enc = flate2::write::DeflateEncoder::new(&mut raw_deflate, GzLevel::fast());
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
    // Standard 28-byte empty BGZF EOF marker block.
    out.extend_from_slice(&[
        0x1f, 0x8b, 0x08, 0x04, 0, 0, 0, 0, 0, 255, 6, 0, b'B', b'C', 2, 0, 27, 0, 3, 0, 0, 0, 0,
        0, 0, 0, 0, 0,
    ]);
    out
}

#[test]
fn t01_t05_real_multiblock_bgzf_sam_all_12_cols_meta_invariants_and_renamed_bam_rejection() {
    use vitab::compress::Compression;
    use vitab::filetype::InputFormat;
    use vitab::table::{BioFormat, DataTable, LoadOptions};

    let dir = tempfile::tempdir().unwrap();
    let expected_all_12 = concat!(
        "QNAME\tFLAG\tRNAME\tPOS\tMAPQ\tCIGAR\tRNEXT\tPNEXT\tTLEN\tSEQ\tQUAL\ttags\n",
        "pair01\t99\tchr1\t101\t60\t4M\t=\t151\t54\tACGT\tIIII\t\"NM:i:0\tAS:i:4\"\n",
        "pair01\t147\tchr1\t151\t45\t4M\t=\t101\t-54\tTGCA\tIIII\tNM:i:1\n"
    );

    // 1. Multi-block BGZF headless SAM over stdin AND `.sam.bgz` on disk — verify ALL 12 columns
    let bgzf_headless = build_bgzf(&[SAM_R1.as_bytes(), SAM_R2.as_bytes()]);
    let out_stdin = run_stdin(&["--no-tui"], &bgzf_headless);
    assert!(out_stdin.status.success(), "{out_stdin:?}");
    assert_eq!(String::from_utf8_lossy(&out_stdin.stdout), expected_all_12);

    let bgz_path = dir.path().join("reads.sam.bgz");
    let bgzf_headed = build_bgzf(&[SAM_HEADER.as_bytes(), SAM_R1.as_bytes(), SAM_R2.as_bytes()]);
    std::fs::write(&bgz_path, &bgzf_headed).unwrap();
    let out_file = vitab().arg(&bgz_path).arg("--no-tui").output().unwrap();
    assert!(out_file.status.success(), "{out_file:?}");
    assert_eq!(String::from_utf8_lossy(&out_file.stdout), expected_all_12);

    // Non-BAM BGZF plain TSV also passes cleanly
    let bgz_tsv = dir.path().join("plain.tsv.bgz");
    std::fs::write(&bgz_tsv, build_bgzf(&[b"a\tb\n1\t2\n", b"3\t4\n"])).unwrap();
    let out_tsv = vitab().arg(&bgz_tsv).arg("--no-tui").output().unwrap();
    assert!(out_tsv.status.success(), "{out_tsv:?}");
    assert_eq!(String::from_utf8_lossy(&out_tsv.stdout), "a\tb\n1\t2\n3\t4\n");

    // 2. Headed retains @HD/@SQ meta_lines; headless fabricates ZERO meta_lines
    let headed_tbl = DataTable::from_stdin_with_format(
        format!("{SAM_HEADER}{SAM_R1}{SAM_R2}").as_bytes(),
        Compression::None,
        LoadOptions::default(),
        InputFormat::Auto,
        false,
        true,
    )
    .unwrap()
    .table;
    assert_eq!(headed_tbl.bio_format(), BioFormat::Sam);
    assert_eq!(headed_tbl.meta_lines().len(), 2);
    assert!(headed_tbl.meta_lines()[0].starts_with("@HD"));
    assert!(headed_tbl.meta_lines()[1].starts_with("@SQ"));

    let headless_tbl = DataTable::from_stdin_with_format(
        format!("{SAM_R1}{SAM_R2}").as_bytes(),
        Compression::None,
        LoadOptions::default(),
        InputFormat::Auto,
        false,
        true,
    )
    .unwrap()
    .table;
    assert_eq!(headless_tbl.bio_format(), BioFormat::Sam);
    assert!(
        headless_tbl.meta_lines().is_empty(),
        "headless SAM must fabricate ZERO @HD/@SQ meta_lines, got {:?}",
        headless_tbl.meta_lines()
    );

    // 3. Real multi-block BGZF BAM renamed on disk (`renamed.dat`) rejected early with samtools hint
    let mut b0 = b"BAM\x01".to_vec();
    b0.resize(16 * 1024, 0x33);
    let b1 = vec![0x77u8; 16 * 1024];
    let bgzf_bam = build_bgzf(&[&b0, &b1]);
    let renamed_bam = dir.path().join("renamed.dat");
    std::fs::write(&renamed_bam, &bgzf_bam).unwrap();
    let out_bam_file = vitab()
        .arg(&renamed_bam)
        .args(["--max-bytes", "48", "--no-tui"])
        .output()
        .unwrap();
    assert!(!out_bam_file.status.success());
    assert!(out_bam_file.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out_bam_file.stderr).contains("samtools view -h"),
        "renamed BGZF BAM must be rejected early: {}",
        String::from_utf8_lossy(&out_bam_file.stderr)
    );

    // 4. Uncompressed `BAM\x01` via CLI stdin rejected early with samtools hint
    let out_raw_bam = run_stdin(&["--max-bytes", "48", "--no-tui"], b"BAM\x01raw_payload_bytes");
    assert!(!out_raw_bam.status.success());
    assert!(out_raw_bam.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&out_raw_bam.stderr).contains("samtools view -h"),
        "uncompressed BAM stdin stderr={}",
        String::from_utf8_lossy(&out_raw_bam.stderr)
    );
}

#[test]
fn t02_t03_t04_unmapped_non_sam_corpus_crlf_ultralong_and_non_leakage() {
    // T02: All-unmapped (FLAG=4), no-tags, and mixed-* records
    let all_unmapped = "u1\t4\t*\t0\t0\t*\t*\t0\t0\t*\t*\nu2\t4\t*\t0\t0\t*\t*\t0\t0\tACGT\t*\n";
    let auto_unmapped = run_stdin(&["--head", "0", "--cut", "1,2", "--no-tui"], all_unmapped.as_bytes());
    assert!(auto_unmapped.status.success(), "{auto_unmapped:?}");
    assert_eq!(String::from_utf8_lossy(&auto_unmapped.stdout), "u1\t4\n");
    assert!(
        String::from_utf8_lossy(&auto_unmapped.stderr).contains("--filetype sam"),
        "all-unmapped auto mode should emit weak-SAM hint: {}",
        String::from_utf8_lossy(&auto_unmapped.stderr)
    );
    let explicit_unmapped = run_stdin(&["--filetype", "sam", "--no-tui"], all_unmapped.as_bytes());
    assert!(explicit_unmapped.status.success(), "{explicit_unmapped:?}");
    assert_eq!(
        String::from_utf8_lossy(&explicit_unmapped.stdout),
        "QNAME\tFLAG\tRNAME\tPOS\tMAPQ\tCIGAR\tRNEXT\tPNEXT\tTLEN\tSEQ\tQUAL\ttags\nu1\t4\t*\t0\t0\t*\t*\t0\t0\t*\t*\t\nu2\t4\t*\t0\t0\t*\t*\t0\t0\tACGT\t*\t\n"
    );

    // T03: Full non-SAM regression corpus stays byte-for-byte faithful
    // 3a. Quoted CSV with embedded comma
    let csv = "name,note\n\"alice\",\"hello, world\"\n\"bob\",\"ok\"\n";
    let out_csv = run_stdin(&["--no-tui"], csv.as_bytes());
    assert!(out_csv.status.success(), "{out_csv:?}");
    assert_eq!(String::from_utf8_lossy(&out_csv.stdout), "name,note\nalice,\"hello, world\"\nbob,ok\n");

    // 3b. Plain `@` / lone `@CO` non-SAM TSV
    let lone_co = "@CO\tjust a note\na\tb\n1\t2\n";
    let out_co = run_stdin(&["--no-tui"], lone_co.as_bytes());
    assert!(out_co.status.success(), "{out_co:?}");
    assert!(!String::from_utf8_lossy(&out_co.stdout).starts_with("QNAME\tFLAG"));

    // 3c. VCF
    let vcf = "##fileformat=VCFv4.2\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\nchr1\t10\t.\tA\tG\t50\tPASS\tDP=10\n";
    let out_vcf = run_stdin(&["--cut", "CHROM,POS,REF", "--no-tui"], vcf.as_bytes());
    assert!(out_vcf.status.success(), "{out_vcf:?}");
    assert_eq!(String::from_utf8_lossy(&out_vcf.stdout), "CHROM\tPOS\tREF\nchr1\t10\tA\n");

    // 3d. BED
    let bed = "chr1\t100\t200\tpeak1\nchr1\t300\t400\tpeak2\n";
    let out_bed = run_stdin(&["--no-tui"], bed.as_bytes());
    assert!(out_bed.status.success(), "{out_bed:?}");
    assert_eq!(String::from_utf8_lossy(&out_bed.stdout), bed);

    // 3e. GFF
    let gff = "##gff-version 3\nchr1\t.\tgene\t1\t100\t.\t+\t.\tID=g1\n";
    let out_gff = run_stdin(&["--cut", "seqid,type,start", "--no-tui"], gff.as_bytes());
    assert!(out_gff.status.success(), "{out_gff:?}");
    assert_eq!(String::from_utf8_lossy(&out_gff.stdout), "seqid\ttype\tstart\nchr1\tgene\t1\n");

    // 3f. Space-aligned `ps` output
    let ps = "PID  COMMAND\n100  init\n200  worker\n";
    let out_ps = run_stdin(&["--cut", "PID,COMMAND", "--no-tui"], ps.as_bytes());
    assert!(out_ps.status.success(), "{out_ps:?}");
    assert_eq!(String::from_utf8_lossy(&out_ps.stdout), "PID\tCOMMAND\n100\tinit\n200\tworker\n");

    // T04: CRLF + no trailing newline + ultra-long (>64 KiB) valid SAM record in `--filetype sam`
    let long_seq = "A".repeat(70_000);
    let long_qual = "I".repeat(70_000);
    let crlf_no_nl = format!(
        "r1\t0\tchr1\t1\t60\t70000M\t*\t0\t0\t{long_seq}\t{long_qual}\r\nr2\t16\tchr1\t50\t50\t4M\t*\t0\t0\tACGT\tIIII"
    );
    let out_long = run_stdin(&["--filetype", "sam", "--cut", "QNAME,FLAG,MAPQ", "--no-tui"], crlf_no_nl.as_bytes());
    assert!(out_long.status.success(), "{out_long:?}");
    assert_eq!(
        String::from_utf8_lossy(&out_long.stdout),
        "QNAME\tFLAG\tMAPQ\nr1\t0\t60\nr2\t16\t50\n"
    );

    // T04 CLI sentinel non-leakage on malformed record
    let bad_secret = "SECRET_PATIENT_ID\t0\tchr1\t10\t999\t4M\t*\t0\t0\tACGT\tIIII\tRG:Z:SECRET_TAG\n";
    let out_bad = run_stdin(&["--filetype", "sam", "--no-tui"], bad_secret.as_bytes());
    assert!(!out_bad.status.success());
    assert!(out_bad.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&out_bad.stderr);
    assert!(stderr.contains("line 1") && stderr.contains("MAPQ"), "stderr={stderr}");
    assert!(
        !stderr.contains("SECRET_PATIENT_ID") && !stderr.contains("SECRET_TAG"),
        "CLI error leaked raw SAM payload: {stderr}"
    );
}

#[test]
fn t12_t13_t14_head_cut_f_bounded_filter_bypass_chunked_reads_and_container_rejection() {
    use std::io::Read;
    use vitab::compress::Compression;
    use vitab::filetype::InputFormat;
    use vitab::table::{BioFormat, DataTable, LoadOptions};

    let dir = tempfile::tempdir().unwrap();

    // T12: `--head` + `--cut -f` + `--filetype sam`
    let out_hc = run_stdin(
        &["--filetype", "sam", "--head", "1", "--cut", "-f", "QNAME,FLAG", "--no-tui"],
        format!("{SAM_R1}{SAM_R2}").as_bytes(),
    );
    assert!(out_hc.status.success(), "{out_hc:?}");
    assert_eq!(String::from_utf8_lossy(&out_hc.stdout), "QNAME\tFLAG\npair01\t99\n");

    // T12: Real >= 32 MiB `.tsv`-named headless SAM file with a single `--filter '$MAPQ >= 50'` op
    // (the exact shape that triggers `bounded_filter::stage_output` under Auto mode!) MUST bypass
    // `bounded_filter` when `--filetype sam` is given, producing SAM header `QNAME\tFLAG\t...` and
    // exact filtered rows!
    let big_tsv = dir.path().join("big_headless_33m.tsv");
    {
        let mut f = std::io::BufWriter::new(std::fs::File::create(&big_tsv).unwrap());
        let seq_pad = "A".repeat(120);
        let qual_pad = "I".repeat(120);
        let row_hi = format!("read_hi\t0\tchr1\t10\t60\t120M\t*\t0\t0\t{seq_pad}\t{qual_pad}\tNM:i:0\n");
        let row_lo = format!("read_lo\t0\tchr1\t20\t20\t120M\t*\t0\t0\t{seq_pad}\t{qual_pad}\tNM:i:0\n");
        let mut written = 0usize;
        let mut hi_count = 0usize;
        let mut idx = 0usize;
        while written < 33 * 1024 * 1024 {
            if idx.is_multiple_of(1000) {
                f.write_all(row_hi.as_bytes()).unwrap();
                written += row_hi.len();
                hi_count += 1;
            } else {
                f.write_all(row_lo.as_bytes()).unwrap();
                written += row_lo.len();
            }
            idx += 1;
        }
        f.flush().unwrap();
        assert!(std::fs::metadata(&big_tsv).unwrap().len() >= 32 * 1024 * 1024);

        let out_big = vitab()
            .arg(&big_tsv)
            .args(["--filetype", "sam", "--filter", "$MAPQ >= 50", "--no-tui"])
            .output()
            .unwrap();
        assert!(out_big.status.success(), "{out_big:?}");
        let big_stdout = String::from_utf8_lossy(&out_big.stdout);
        let big_lines: Vec<&str> = big_stdout.lines().collect();
        assert_eq!(
            big_lines[0],
            "QNAME\tFLAG\tRNAME\tPOS\tMAPQ\tCIGAR\tRNEXT\tPNEXT\tTLEN\tSEQ\tQUAL\ttags",
            "must bypass bounded_filter and emit SAM schema header"
        );
        assert_eq!(big_lines.len(), 1 + hi_count, "expected header + all MAPQ>=50 rows");
        assert!(big_lines[1].starts_with("read_hi\t0\tchr1\t10\t60\t"));
    }

    // T13: 1..3 byte chunked Read stream (plain AND gzip) matches whole-buffer load identically
    struct TinyChunkReader<'a> {
        data: &'a [u8],
        pos: usize,
        step: usize,
    }
    impl Read for TinyChunkReader<'_> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let take = (self.data.len() - self.pos).min(buf.len()).min(self.step);
            buf[..take].copy_from_slice(&self.data[self.pos..self.pos + take]);
            self.pos += take;
            self.step = (self.step % 3) + 1;
            Ok(take)
        }
    }
    let headless = format!("{SAM_R1}{SAM_R2}");
    let whole = DataTable::from_stdin_with_format(
        headless.as_bytes(),
        Compression::None,
        LoadOptions::default(),
        InputFormat::Auto,
        false,
        true,
    )
    .unwrap()
    .table;
    let chunked_plain = DataTable::from_stdin_with_format(
        TinyChunkReader {
            data: headless.as_bytes(),
            pos: 0,
            step: 1,
        },
        Compression::None,
        LoadOptions::default(),
        InputFormat::Auto,
        false,
        true,
    )
    .unwrap()
    .table;
    assert_eq!(chunked_plain.bio_format(), BioFormat::Sam);
    assert_eq!(chunked_plain.num_rows(), whole.num_rows());
    assert_eq!(chunked_plain.cell(0, 0), whole.cell(0, 0));
    assert_eq!(chunked_plain.cell(1, 11), whole.cell(1, 11));

    let mut gz = GzEncoder::new(Vec::new(), GzLevel::default());
    gz.write_all(headless.as_bytes()).unwrap();
    let gz_bytes = gz.finish().unwrap();
    let chunked_gz = DataTable::from_stdin_with_format(
        TinyChunkReader {
            data: &gz_bytes,
            pos: 0,
            step: 1,
        },
        Compression::Gzip,
        LoadOptions::default(),
        InputFormat::Auto,
        false,
        true,
    )
    .unwrap()
    .table;
    assert_eq!(chunked_gz.bio_format(), BioFormat::Sam);
    assert_eq!(chunked_gz.num_rows(), whole.num_rows());
    assert_eq!(chunked_gz.cell(0, 11), whole.cell(0, 11));

    // T14: CLI `--filetype sam` rejected on directory, `.zip`, and `.xlsx`
    let sub_dir = dir.path().join("subdir");
    std::fs::create_dir(&sub_dir).unwrap();
    let zip_path = dir.path().join("archive.zip");
    std::fs::write(&zip_path, b"PK\x03\x04dummy").unwrap();
    let xlsx_path = dir.path().join("sheet.xlsx");
    std::fs::write(&xlsx_path, b"PK\x03\x04dummy").unwrap();
    for path in [&sub_dir, &zip_path, &xlsx_path] {
        let out = vitab()
            .arg(path)
            .args(["--filetype", "sam", "--no-tui"])
            .output()
            .unwrap();
        assert!(!out.status.success(), "expected --filetype sam rejection on {path:?}");
        assert!(out.stdout.is_empty());
        assert!(
            String::from_utf8_lossy(&out.stderr).contains("--filetype sam"),
            "expected clear --filetype error for {path:?}, got: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}
