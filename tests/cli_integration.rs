use std::io::Write;
use std::process::{Command, Stdio};

fn vitab() -> Command {
    Command::new(env!("CARGO_BIN_EXE_vitab"))
}

#[test]
fn inferred_delimiter_converges_for_files_streams_and_compressed_prefixes() {
    use flate2::{Compression, write::GzEncoder};

    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("named-csv.csv");
    let compressed = dir.path().join("no-suffix.gz");
    let data = b"## Demo; metadata\nid;note\nA;\"red, blue\nwith | and ;\"\nB;green\n";
    std::fs::write(&file, data).unwrap();
    let mut gzip = GzEncoder::new(std::fs::File::create(&compressed).unwrap(), Compression::default());
    gzip.write_all(data).unwrap();
    gzip.finish().unwrap();

    for path in [&file, &compressed] {
        let out = vitab().arg(path).args(["--head", "1", "--cut", "id", "--no-tui"]).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"id\nA\n");
    }
    let explicit = vitab().arg(&file).args(["-d", ",", "--cut", "id", "--no-tui"]).output().unwrap();
    assert!(!explicit.status.success());

    let mut piped = vitab().args(["--cut", "id", "--no-tui"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    piped.stdin.take().unwrap().write_all(data).unwrap();
    let out = piped.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"id\nA\nB\n");
}

#[test]
fn delimiter_detection_respects_ragged_tsv_and_exported_column_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("input.tsv");
    std::fs::write(&path, "ID\t\"left;right\"\nA\t\"foo;bar\"\nB\t\"baz;qux\"\textra\n").unwrap();
    let out = vitab().arg(&path).args(["--cut", "1", "--no-tui"]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert_eq!(out.stdout, b"ID\nA\nB\n");

    let projected = dir.path().join("project.tsv");
    let out = vitab().arg(&path).args(["--cut", "2", "-o"]).arg(&projected).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let reopened = vitab().arg(&projected).args(["--cut", "1", "--no-tui"]).output().unwrap();
    assert!(reopened.status.success(), "{reopened:?}");
    assert_eq!(reopened.stdout, b"left;right\nfoo;bar\nbaz;qux\n");

    let mismatched = dir.path().join("override.csv");
    std::fs::write(&path, "id\tlast,first\n1\tDoe,Jane\n2\tNg,Alex\n").unwrap();
    let out = vitab().arg(&path).args(["-D", "tab", "-o"]).arg(&mismatched).output().unwrap();
    assert!(out.status.success(), "{out:?}");
    let reopened = vitab().arg(&mismatched).args(["--cut", "2", "--no-tui"]).output().unwrap();
    assert!(reopened.status.success(), "{reopened:?}");
    assert_eq!(reopened.stdout, b"last,first\nDoe,Jane\nNg,Alex\n");
}

#[test]
fn stdin_still_parses_a_single_csv_record_with_quoted_tabs() {
    let mut child = vitab().args(["-H", "--cut", "2", "--no-tui"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    child.stdin.take().unwrap().write_all(b"a,\"b\tc\"\n").unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert_eq!(out.stdout, b"b\tc\n");
}

#[test]
fn stdin_infers_delimiters_with_the_readers_quote_rules() {
    for (args, input, expected) in [
        (
            &[][..],
            &b"left,right\n\"x\" ,foo\n\"y\" ,bar\n"[..],
            &b"right\nfoo\nbar\n"[..],
        ),
        (
            &["--quote", "\t"][..],
            &b"id;desc\nA;\tred;blue\t\nB;green\n"[..],
            &b"desc\n\"red;blue\"\ngreen\n"[..],
        ),
    ] {
        let mut child = vitab().args(args).args(["--cut", "2", "--no-tui"])
            .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
        child.stdin.take().unwrap().write_all(input).unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert_eq!(out.stdout, expected);
    }
}

#[test]
fn mismatching_delimiter_remains_detectable_in_one_record_exports() {
    let dir = tempfile::tempdir().unwrap();
    let source = dir.path().join("in.tsv");
    let target = dir.path().join("out.csv");
    for (input, args, expected) in [
        (&b"id\tname\n1\tJane\n"[..], &["--head", "0"][..], &b"name\n"[..]),
        (&b"1\tDoe,Jane\n"[..], &["-H"][..], &b"Doe,Jane\n"[..]),
    ] {
        std::fs::write(&source, input).unwrap();
        let out = vitab().arg(&source).args(args).args(["-D", "tab", "-o"])
            .arg(&target).output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let reopened = vitab().arg(&target).args(args.iter().filter(|&&arg| arg == "-H"))
            .args(["--cut", "2", "--no-tui"]).output().unwrap();
        assert!(reopened.status.success(), "{reopened:?}");
        assert_eq!(reopened.stdout, expected);
    }
}

#[test]
fn projected_leading_hash_text_round_trips_as_table_data() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("input.tsv");
    let export = temp.path().join("export.tsv");
    for (data, opts, expected) in [
        ("label\t##ID\na\t5\nb\t6\n", &[][..], "\"##ID\"\n5\n6\n"),
        ("a\t##payload\nb\tdata\n", &["-H", "--no-quote"][..], "\"##payload\"\ndata\n"),
    ] {
        std::fs::write(&input, data).unwrap();
        let written = vitab().arg(&input).args(opts).args(["--cut", "2", "-o"])
            .arg(&export).output().unwrap();
        assert!(written.status.success(), "{written:?}");
        let loaded = vitab().arg(&export).args(opts.iter().filter(|&&arg| arg == "-H"))
            .arg("--no-tui").output().unwrap();
        assert!(loaded.status.success(), "{loaded:?}");
        assert_eq!(loaded.stdout, expected.as_bytes());
    }
}

#[test]
fn hash_prefixed_data_keeps_multiline_fields_after_literal_metadata_quotes() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("hash.tsv");
    let data = b"## source\t\"open\n\nid\tvalue\n## item\t\"one\ntwo\"\n2\tintact\n";
    std::fs::write(&file, data).unwrap();
    for args in [
        &["--no-tui"][..],
        &["--head", "2", "--no-tui"][..],
        &["-d", "tab", "--no-tui"][..],
    ] {
        let output = vitab().arg(&file).args(args).output().unwrap();
        assert!(output.status.success(), "{output:?}");
        assert_eq!(output.stdout, b"id\tvalue\n## item\t\"one\ntwo\"\n2\tintact\n");
    }
    let mut piped = vitab().args(["--cut", "value", "--no-tui"])
        .stdin(Stdio::piped()).stdout(Stdio::piped()).spawn().unwrap();
    piped.stdin.take().unwrap().write_all(data).unwrap();
    let output = piped.wait_with_output().unwrap();
    assert!(output.status.success());
    assert_eq!(output.stdout, b"value\n\"one\ntwo\"\nintact\n");
}

#[test]
fn tabular_file_lookup_preserves_spaces_in_decoded_values() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("in.tsv");
    let named = temp.path().join("named.csv");
    let positional = temp.path().join("positional.csv");
    std::fs::write(&input, "id\tkey\n1\talpha\n2\t\" alpha \"\n3\t\" \"\n").unwrap();
    std::fs::write(&named, "key\n\" alpha \"\n\" \"\n").unwrap();
    std::fs::write(&positional, "\" alpha \"\n\" \"\n").unwrap();
    for (list, selector) in [(&named, "$key"), (&positional, "$1"), (&positional, "$NF")] {
        for (op, expected) in [("in", b"id\n2\n3\n".as_slice()), ("not in", b"id\n1\n".as_slice())] {
            let filter = format!("$key {op} @\"{}\":{selector}", list.display());
            let out = vitab().arg(&input).args(["--filter", &filter, "--cut", "id", "--no-tui"])
                .output().unwrap();
            assert!(out.status.success(), "{out:?}");
            assert_eq!(out.stdout, expected, "{filter}");
        }
    }
}

#[test]
fn sheet_flags_are_checked_before_the_large_file_fast_path() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("plain.tsv");
    let mut file = std::fs::File::create(&input).unwrap();
    file.write_all(b"id\tdata\n").unwrap();
    let row = format!("1\t{}\n", "x".repeat(512 * 1024));
    for _ in 0..64 {
        file.write_all(row.as_bytes()).unwrap();
    }
    drop(file);
    for opts in [&["--list-sheets"][..], &["--sheet", "1"][..], &["--pick-sheet"][..]] {
        let out = vitab().arg(&input).args(opts).args(["--filter", "$id == absent", "--no-tui"])
            .output().unwrap();
        assert!(!out.status.success());
        assert!(String::from_utf8_lossy(&out.stderr).contains("requires an Excel input file"));
        assert!(out.stdout.is_empty());
    }
}

#[cfg(feature = "excel")]
#[test]
fn excel_refuses_a_finite_limit_and_preserves_high_precision_decimals() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("input.tsv");
    let book = temp.path().join("book.xlsx");
    let data = b"value\n0.1234567890123456789\n0.1234567890123456788\n9007199254740993.01\n";
    std::fs::write(&input, data).unwrap();
    let saved = vitab().arg(&input).arg("-o").arg(&book).output().unwrap();
    assert!(saved.status.success(), "{saved:?}");
    for flag in ["--no-tui", "--list-sheets"] {
        let rejected = vitab().arg(&book).args([flag, "--max-bytes", "2"]).output().unwrap();
        assert!(!rejected.status.success());
        assert!(rejected.stdout.is_empty());
        assert!(String::from_utf8_lossy(&rejected.stderr).contains("explicit finite"));
    }
    let rejected = vitab().env("VITAB_MAX_BYTES", "2").arg(&book).arg("--no-tui").output().unwrap();
    assert!(!rejected.status.success());
    let loaded = vitab().env("VITAB_MAX_BYTES", "2").arg(&book)
        .args(["--max-bytes", "unlimited", "--no-tui"]).output().unwrap();
    assert!(loaded.status.success(), "{loaded:?}");
    assert_eq!(loaded.stdout, data);
}

#[test]
fn ordering_filters_and_parallel_sort_preserve_adjacent_large_integers() {
    let temp = tempfile::tempdir().unwrap();
    let input = temp.path().join("numbers.tsv");
    let basic = "id\tvalue\tlimit\nhigh\t9.007199254740993e15\t9007199254740992\nlow\t9007199254740992\t9007199254740993.0\nmissing\tNA\t0\n";
    std::fs::write(&input, basic).unwrap();
    for filter in ["$value > 9007199254740992", "$value > $limit"] {
        let out = vitab().arg(&input).args(["--filter", filter, "--cut", "id", "--no-tui"])
            .output().unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(out.stdout, b"id\nhigh\n");
    }
    for extra in [0, 4_096] {
        let mut data = basic.to_owned();
        data.push_str(&"low\t9007199254740992\t0\n".repeat(extra));
        std::fs::write(&input, data).unwrap();
        let out = vitab().arg(&input).args(["--sort", "value:n", "--cut", "id", "--no-tui"])
            .output().unwrap();
        assert!(out.status.success(), "{out:?}");
        let expected = format!("id\n{}high\nmissing\n", "low\n".repeat(extra + 1));
        assert_eq!(out.stdout, expected.as_bytes());
    }
}

#[test]
fn vcf_cli_filter_can_follow_projection_and_mix_with_table_rules() {
    let input = concat!(env!("CARGO_MANIFEST_DIR"), "/tests/fixtures/vcf-filter.vcf");
    let output = vitab()
        .args([input, "--cut", "ID", "--vcf-filter=any_sample(FMT/DP >= 10 && FMT/GQ >= 20 && FMT/GT == \"alt\")",
               "--filter", "$ID != \"cross-sample\"", "--no-tui"])
        .output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.stdout, b"ID\nsame-sample\n");

    let output = vitab().args([input, "--vcf-filter", "INFO/DP != 25", "--cut", "ID", "--no-tui"]).output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.stdout, b"ID\nsame-sample\ncross-alt\nsame-alt\nplaceholder\n");
}

#[test]
fn version_reports_the_same_build_on_one_line_for_normal_and_diff_modes() {
    for flag in ["--version", "-V"] {
        let normal = vitab().arg(flag).output().unwrap();
        let diff = vitab().args(["--diff", flag]).output().unwrap();
        for (name, output) in [("vitab", normal), ("vitdiff", diff)] {
            assert!(output.status.success() && output.stderr.is_empty());
            let text = String::from_utf8(output.stdout).unwrap();
            assert_eq!(text.lines().count(), 1);
            assert!(text.ends_with('\n') && !text.contains('\r'));
            assert!(text.starts_with(&format!("{name} {} ", env!("CARGO_PKG_VERSION"))));
            for field in [env!("VITAB_BUILD_TIME"), env!("VITAB_BUILD_GIT"), env!("VITAB_BUILD_PROFILE")] {
                assert!(text.contains(field), "missing {field} from {text}");
            }
        }
    }
}

#[test]
fn cli_ordered_pipeline_on_example_gff() {
    let example = format!(
        "{}/examples/GRCh38.p14_genomic.gff.example.gz",
        env!("CARGO_MANIFEST_DIR")
    );
    let out = vitab()
        .args([
            &example,
            "--filter",
            "$type == \"gene\"",
            "--cut",
            "-f",
            "seqid,type,start,end,strand",
            "--sort",
            "-k3,3nr",
            "--head",
            "3",
            "--no-tui",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines[0], "seqid\ttype\tstart\tend\tstrand");
    assert_eq!(lines.len(), 4);
}

#[test]
fn cli_transpose_identity_and_gz_output() {
    let tmp = std::env::temp_dir().join(format!("vitab_int_test_{}.tsv.gz", std::process::id()));
    let example = format!(
        "{}/examples/GRCh38.p14_genomic.gff.example.gz",
        env!("CARGO_MANIFEST_DIR")
    );
    let st = vitab()
        .args([
            &example,
            "--cut",
            "-f",
            "1-4",
            "--head",
            "5",
            "-o",
            tmp.to_str().unwrap(),
        ])
        .status()
        .unwrap();
    assert!(st.success());

    let t1 = vitab()
        .args([tmp.to_str().unwrap(), "-T", "--no-tui"])
        .output()
        .unwrap();
    assert!(t1.status.success());
    assert!(String::from_utf8(t1.stdout)
        .unwrap()
        .starts_with("seqid\tNC_000001.11\t"));

    let t2 = vitab()
        .args([tmp.to_str().unwrap(), "-T", "-T", "--no-tui"])
        .output()
        .unwrap();
    assert!(t2.status.success());
    let orig = vitab()
        .args([tmp.to_str().unwrap(), "--no-tui"])
        .output()
        .unwrap();
    assert!(orig.status.success());
    assert_eq!(t2.stdout, orig.stdout);

    let _ = std::fs::remove_file(&tmp);
}

#[test]
fn cli_dynamic_completion_returns_columns() {
    let example = format!(
        "{}/examples/GRCh38.p14_genomic.gff.example.gz",
        env!("CARGO_MANIFEST_DIR")
    );
    let out = vitab()
        .args([
            "__complete",
            "3",
            "--",
            "vitab",
            &example,
            "--filter",
            "$st",
        ])
        .output()
        .unwrap();
    assert!(out.status.success());
    let s = String::from_utf8(out.stdout).unwrap();
    assert!(s.contains("$start"), "got: {s}");
    assert!(s.contains("$strand"), "got: {s}");
}

#[test]
fn cli_piped_stdin_pretty_and_completions() {
    let mut child = vitab()
        .args(["--pretty", "--style", "markdown", "--filter", "$maf > 0.2"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let stdin = child.stdin.as_mut().unwrap();
        stdin
            .write_all(b"gene\tmaf\nMTOR\t0.5\nTP53\t0.1\nBRAF\t0.8\n")
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    assert!(stdout.contains("| gene | maf |"), "stdout: {stdout}");
    assert!(stdout.contains("MTOR"), "stdout: {stdout}");
    assert!(!stdout.contains("TP53"), "stdout: {stdout}");

    for shell in ["zsh", "bash", "fish"] {
        let comp = vitab().args(["--completions", shell]).output().unwrap();
        assert!(comp.status.success());
        let txt = String::from_utf8(comp.stdout).unwrap();
        assert!(txt.contains("__complete"), "shell {shell}: {txt}");
    }
}

#[test]
fn cli_unpack_gff3_and_filter_unpacked_column() {
    let tmp = std::env::temp_dir().join(format!("vitab_unpack_test_{}.gff3", std::process::id()));
    let gff = "\
##gff-version 3
chr1\tENSEMBL\tgene\t100\t500\t.\t+\t.\tID=g1;Name=TP53;gbkey=Gene
chr1\tENSEMBL\texon\t100\t200\t.\t+\t.\tID=e1;Name=EGFR;gbkey=Exon
";
    std::fs::write(&tmp, gff).unwrap();

    let out = vitab()
        .args([
            tmp.to_str().unwrap(),
            "--unpack",
            "attributes:ID,Name,gbkey",
            "--filter",
            "$Name == \"TP53\"",
            "--cut",
            "-f",
            "seqid,ID,Name,gbkey",
            "--no-tui",
        ])
        .output()
        .unwrap();
    let _ = std::fs::remove_file(&tmp);

    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines, vec!["seqid\tID\tName\tgbkey", "chr1\tg1\tTP53\tGene"]);
}

#[cfg(feature = "excel")]
#[test]
fn cli_excel_list_sheets_pipeline_and_xlsx_output() {
    use rust_xlsxwriter::Workbook;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "vitab_cli_excel_{}_{nanos}",
        std::process::id()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let book = dir.join("clinical.xlsx");

    let mut wb = Workbook::new();
    let ws1 = wb.add_worksheet();
    ws1.set_name("Overview").unwrap();
    ws1.write_string(0, 0, "k").unwrap();
    ws1.write_string(1, 0, "v").unwrap();

    let ws2 = wb.add_worksheet();
    ws2.set_name("Patients").unwrap();
    ws2.write_string(0, 0, "ID").unwrap();
    ws2.write_string(0, 1, "Age").unwrap();
    ws2.write_string(0, 2, "Stage").unwrap();
    ws2.write_string(1, 0, "001").unwrap();
    ws2.write_number(1, 1, 65.0).unwrap();
    ws2.write_string(1, 2, "III").unwrap();
    ws2.write_string(2, 0, "002").unwrap();
    ws2.write_number(2, 1, 40.0).unwrap();
    ws2.write_string(2, 2, "I").unwrap();
    wb.save(&book).unwrap();

    // 1) --list-sheets
    let list_out = vitab()
        .args([book.to_str().unwrap(), "--list-sheets"])
        .output()
        .unwrap();
    assert!(
        list_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&list_out.stderr)
    );
    let list_stdout = String::from_utf8(list_out.stdout).unwrap();
    let list_lines: Vec<&str> = list_stdout.lines().collect();
    assert_eq!(list_lines, vec!["1\tOverview", "2\tPatients"]);

    // 2) --sheet 2 --filter '$Age >= 60' --cut ID,Stage --no-tui
    let pipe_out = vitab()
        .args([
            book.to_str().unwrap(),
            "--sheet",
            "2",
            "--filter",
            "$Age >= 60",
            "--cut",
            "ID,Stage",
            "--no-tui",
        ])
        .output()
        .unwrap();
    assert!(
        pipe_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&pipe_out.stderr)
    );
    let pipe_stdout = String::from_utf8(pipe_out.stdout).unwrap();
    let pipe_lines: Vec<&str> = pipe_stdout.lines().collect();
    assert_eq!(pipe_lines, vec!["ID\tStage", "001\tIII"]);

    // 3) -o out.xlsx
    let out_xlsx = dir.join("elderly.xlsx");
    let export_out = vitab()
        .args([
            book.to_str().unwrap(),
            "--sheet",
            "Patients",
            "--filter",
            "$Age >= 60",
            "-o",
            out_xlsx.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        export_out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&export_out.stderr)
    );
    let (rt_table, rt_meta) = vitab::excel::load_excel_sheet(&out_xlsx, None, true).unwrap();
    assert_eq!(rt_meta.active_sheet_name(), "Patients");
    assert_eq!(rt_table.num_rows(), 1);
    assert_eq!(rt_table.cell(0, 0), "001");
    assert_eq!(rt_table.cell(0, 1), "65");

    // 4) -o out.xls refused
    let out_xls = dir.join("bad.xls");
    let bad_out = vitab()
        .args([book.to_str().unwrap(), "-o", out_xls.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!bad_out.status.success());
    let stderr = String::from_utf8_lossy(&bad_out.stderr);
    assert!(stderr.contains("legacy Excel"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_refuses_inplace_overwrite_of_native_vcf_source() {
    let dir = std::env::temp_dir().join(format!("vitab_cli_f4_vcf_{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let vcf = dir.join("source.vcf");
    let vcf_bytes = b"##fileformat=VCFv4.2\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n1\t100\t.\tA\tG\t50\tPASS\tDP=10\n";
    std::fs::write(&vcf, vcf_bytes).unwrap();

    // In-place overwrite must be refused and original bytes preserved
    let out = vitab()
        .args([vcf.to_str().unwrap(), "-o", vcf.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(!out.status.success(), "expected CLI in-place VCF overwrite to fail");
    assert_eq!(std::fs::read(&vcf).unwrap(), vcf_bytes);

    // Exporting to a new .tsv succeeds
    let out_tsv = dir.join("exported.tsv");
    let ok = vitab()
        .args([vcf.to_str().unwrap(), "-o", out_tsv.to_str().unwrap()])
        .output()
        .unwrap();
    assert!(
        ok.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ok.stderr)
    );
    assert!(out_tsv.exists());

    let _ = std::fs::remove_dir_all(&dir);
}

fn unique_test_dir(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("vitab_{tag}_{}_{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Minimal POSIX-style shell word splitter for round-tripping `:cli` output in tests.
fn split_shell_words(cmd: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut in_single = false;
    let mut in_double = false;
    let mut chars = cmd.chars().peekable();
    while let Some(c) = chars.next() {
        if in_single {
            if c == '\'' {
                in_single = false;
            } else {
                cur.push(c);
            }
        } else if in_double {
            if c == '"' {
                in_double = false;
            } else if c == '\\' {
                if let Some(next) = chars.next() {
                    cur.push(next);
                }
            } else {
                cur.push(c);
            }
        } else {
            match c {
                '\'' => in_single = true,
                '"' => in_double = true,
                '\\' => {
                    if let Some(next) = chars.next() {
                        cur.push(next);
                    }
                }
                c if c.is_whitespace() => {
                    if !cur.is_empty() {
                        words.push(std::mem::take(&mut cur));
                    }
                }
                _ => cur.push(c),
            }
        }
    }
    if !cur.is_empty() {
        words.push(cur);
    }
    words
}

#[test]
fn cli_deep_interleaved_pipeline_order_semantics() {
    let dir = unique_test_dir("interleaved");
    let tsv = dir.join("cohort.tsv");
    std::fs::write(
        &tsv,
        "\
sample\tgene\tmaf\tpass\tcohort
S1\tTP53\t0.10\tyes\tA
S2\tTP53\t0.40\tyes\tB
S3\tEGFR\t0.40\tyes\tA
S4\tALK\t0.25\tno\tA
S5\tBRAF\t0.40\tyes\tC
S6\tKRAS\t0.05\tyes\tA
",
    )
    .unwrap();

    // 1) --filter hides S4 (pass == "no"), then --cut HIDES `pass` & reorders columns to
    //    `gene,maf,sample,cohort`, then two consecutive --sort merge (primary maf desc, tiebreak gene asc),
    //    then --head 4 -> --tail 3 -> second --filter using NEW visible $1/$2 & $NF!
    let out = vitab()
        .args([
            tsv.to_str().unwrap(),
            "--filter",
            "$pass == \"yes\"",
            "--cut",
            "-f",
            "gene,maf,sample,cohort",
            "--sort",
            "-k",
            "gene",
            "--sort",
            "-k",
            "maf:nr",
            "--head",
            "4",
            "--tail",
            "3",
            "--filter",
            "$2 >= 0.10 && $NF != \"C\"",
            "--no-tui",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    // After filter pass==yes + sort (maf desc, gene asc):
    //   1: BRAF 0.40 S5 C
    //   2: EGFR 0.40 S3 A
    //   3: TP53 0.40 S2 B
    //   4: TP53 0.10 S1 A
    //   5: KRAS 0.05 S6 A
    // --head 4 -> top 4; --tail 3 -> rows 2,3,4; second --filter ($2 >= 0.10 && $NF != "C") -> all 3!
    assert_eq!(
        lines,
        vec![
            "gene\tmaf\tsample\tcohort",
            "EGFR\t0.40\tS3\tA",
            "TP53\t0.40\tS2\tB",
            "TP53\t0.10\tS1\tA",
        ]
    );

    // 2) Complement --cut -v followed by whole-row $0 filter
    let out2 = vitab()
        .args([
            tsv.to_str().unwrap(),
            "--cut",
            "-v",
            "-f",
            "pass,cohort",
            "--filter",
            "$0 ~ /TP53|BRAF/",
            "--sort",
            "-k",
            "1",
            "--no-tui",
        ])
        .output()
        .unwrap();
    assert!(
        out2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let stdout2 = String::from_utf8(out2.stdout).unwrap();
    let lines2: Vec<&str> = stdout2.lines().collect();
    assert_eq!(
        lines2,
        vec![
            "sample\tgene\tmaf",
            "S1\tTP53\t0.10",
            "S2\tTP53\t0.40",
            "S5\tBRAF\t0.40",
        ]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_mid_pipeline_transpose_then_filter_sort_cut() {
    let dir = unique_test_dir("mid_transpose");
    let tsv = dir.join("matrix.tsv");
    std::fs::write(
        &tsv,
        "\
metric\ts1\ts2\ts3
depth\t100\t20\t80
qscore\t35\t15\t40
af\t0.5\t0.1\t0.3
",
    )
    .unwrap();

    // Pure matrix -T produces a headerless transposed table where:
    //   row 0: metric  depth  qscore  af
    //   row 1: s1      100    35      0.5
    //   row 2: s2      20     15      0.1
    //   row 3: s3      80     40      0.3
    // Subsequent pipeline ops reference columns positionally ($1..$4).
    let out = vitab()
        .args([
            tsv.to_str().unwrap(),
            "-T",
            "--filter",
            "$2 >= 50",
            "--sort",
            "-k",
            "3,3nr",
            "--cut",
            "-f",
            "1,3,2",
            "--no-tui",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(lines, vec!["s3\t40\t80", "s1\t35\t100"]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_csv_quoted_commas_newlines_and_no_header_pipeline() {
    let dir = unique_test_dir("csv_and_noheader");

    // 1) RFC 4180 CSV with embedded commas, escaped quotes, and multiline values -> -o out.csv
    let in_csv = dir.join("notes.csv");
    let out_csv = dir.join("filtered.csv");
    std::fs::write(
        &in_csv,
        "id,score,note\n1,90,\"high, \"\"urgent\"\"\"\n2,10,\"low\"\n3,75,\"line1\nline2\"\n",
    )
    .unwrap();
    let st = vitab()
        .args([
            in_csv.to_str().unwrap(),
            "--filter",
            "$score >= 50",
            "--sort",
            "-k",
            "score:n",
            "--cut",
            "id,note",
            "-o",
            out_csv.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        st.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&st.stderr)
    );
    let saved = std::fs::read_to_string(&out_csv).unwrap();
    assert_eq!(
        saved,
        "id,note\n3,\"line1\nline2\"\n1,\"high, \"\"urgent\"\"\"\n"
    );

    // 2) Headerless (-H) TSV: filter by $2, then cut hides $2 and reorders to $3,$1, then sort by $1
    let no_hdr = dir.join("nohdr.tsv");
    std::fs::write(&no_hdr, "a\t5\tz\nb\t20\tm\nc\t15\ta\n").unwrap();
    let out_h = vitab()
        .args([
            no_hdr.to_str().unwrap(),
            "-H",
            "--filter",
            "$2 >= 10",
            "--cut",
            "3,1",
            "--sort",
            "-k",
            "1",
            "--no-tui",
        ])
        .output()
        .unwrap();
    assert!(
        out_h.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out_h.stderr)
    );
    let stdout_h = String::from_utf8(out_h.stdout).unwrap();
    let lines: Vec<&str> = stdout_h.lines().collect();
    assert_eq!(lines, vec!["a\tc", "m\tb"]);

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_filter_in_at_file_and_unpack_vcf_pipeline() {
    let dir = unique_test_dir("vcf_at_file");
    let vcf = dir.join("variants.vcf");
    let ids = dir.join("target_ids.txt");
    std::fs::write(
        &vcf,
        "\
##fileformat=VCFv4.2
##INFO=<ID=DP,Number=1,Type=Integer,Description=\"Depth\">
##INFO=<ID=AF,Number=A,Type=Float,Description=\"Allele Frequency\">
##INFO=<ID=SOMATIC,Number=0,Type=Flag,Description=\"Somatic\">
#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO
chr7\t55249071\trs121434568\tC\tT\t99\tPASS\tDP=120;AF=0.35;SOMATIC
chr17\t7577538\trs28934576\tC\tT\t95\tPASS\tDP=40;AF=0.50;SOMATIC
chr2\t29443695\trs113994087\tG\tA\t88\tPASS\tDP=85;AF=0.22
chr12\t25398284\trs121913529\tC\tA\t90\tPASS\tDP=200;AF=0.45;SOMATIC
",
    )
    .unwrap();
    std::fs::write(&ids, "rs121434568\nrs28934576\nrs113994087\n").unwrap();

    let filter_expr = format!("$DP >= 50 && $ID in @{}:$1", ids.display());
    let out = vitab()
        .args([
            vcf.to_str().unwrap(),
            "--unpack",
            "INFO:DP,AF,SOMATIC",
            "--filter",
            &filter_expr,
            "--cut",
            "CHROM,ID,DP,AF,SOMATIC",
            "--sort",
            "-k",
            "DP:nr",
            "--no-tui",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        vec![
            "CHROM\tID\tDP\tAF\tSOMATIC",
            "chr7\trs121434568\t120\t0.35\ttrue",
            "chr2\trs113994087\t85\t0.22\t",
        ]
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_error_exit_codes_and_diagnostics() {
    let dir = unique_test_dir("cli_errors");
    let tsv = dir.join("small.tsv");
    std::fs::write(&tsv, "gene\tscore\nTP53\t10\n").unwrap();

    let missing = dir.join("missing.tsv");
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (vec![tsv.to_str().unwrap(), "--bogus-flag", "--no-tui"], "unknown"),
        (
            vec![tsv.to_str().unwrap(), "--filter", "$gene ==", "--no-tui"],
            "filter",
        ),
        (
            vec![tsv.to_str().unwrap(), "--cut", "no_such_col", "--no-tui"],
            "no_such_col",
        ),
        (
            vec![tsv.to_str().unwrap(), "--filter", "$99 > 0", "--no-tui"],
            "$99",
        ),
        (
            vec![missing.to_str().unwrap(), "--no-tui"],
            "missing.tsv",
        ),
        (vec![tsv.to_str().unwrap(), "--head"], "--head"),
    ];

    for (args, expected_hint) in cases {
        let out = vitab().args(&args).output().unwrap();
        assert!(
            !out.status.success(),
            "expected non-zero exit for args={args:?}, stdout={}",
            String::from_utf8_lossy(&out.stdout)
        );
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            !stderr.trim().is_empty() && !stderr.contains("panicked"),
            "expected clean diagnostic without panic for args={args:?}, got stderr={stderr:?}"
        );
        assert!(
            stderr.to_lowercase().contains(&expected_hint.to_lowercase())
                || stderr.to_lowercase().contains("error")
                || stderr.to_lowercase().contains("column")
                || stderr.to_lowercase().contains("missing"),
            "unexpected stderr for args={args:?}: {stderr:?}"
        );
    }

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_filter_error_points_at_the_failing_expression_in_display_columns() {
    let dir = unique_test_dir("cli_filter_pointer");
    let tsv = dir.join("small.tsv");
    std::fs::write(&tsv, "gene\tscore\n基因\t10\n").unwrap();

    for (input, display_width) in [("$gene == \"基因\" & $score > 0", 16), ("$gene ==", 8)] {
        let result = vitab()
            .arg(&tsv)
            .args(["--filter", "$score > 0", "--filter", input, "--no-tui"])
            .output()
            .unwrap();
        assert_eq!(result.status.code(), Some(1));
        assert!(result.stdout.is_empty());
        let error = String::from_utf8(result.stderr).unwrap();
        let lines: Vec<_> = error.lines().collect();
        assert_eq!(lines[1], format!("  {input}"));
        assert_eq!(lines[2], format!("{}^", " ".repeat(display_width + 2)));
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn cli_replay_reads_the_current_external_list_without_changing_the_view() {
    let temp = tempfile::tempdir().unwrap();
    let source = temp.path().join("records.tsv");
    let list = temp.path().join("Sam's list.tsv");
    std::fs::write(&source, "id\tvalue\na\t1\nb\t2\n").unwrap();
    std::fs::write(&list, "group\tname\nx\ta\n").unwrap();
    let table = vitab::table::DataTable::from_path(&source, Default::default()).unwrap();
    let mut app = vitab::tui::App::new(table, Some(source.clone()), None);
    app.apply_filter_expr(format!(r#"$id in @"{}":$name"#, list.display())).unwrap();

    let cmd = vitab::cli::format_cli_command(source.to_str(), &app.table, app.view());
    let args = split_shell_words(&cmd);
    let replay = || vitab().args(&args[1..]).arg("--no-tui").output().unwrap();
    let original = replay();
    assert!(original.status.success(), "{original:?}");
    assert_eq!(original.stdout, b"id\tvalue\na\t1\n");

    std::fs::write(&list, "group\tname\nx\tb\n").unwrap();
    let updated = replay();
    assert!(updated.status.success(), "{updated:?}");
    assert_eq!(updated.stdout, b"id\tvalue\nb\t2\n");
    assert_eq!(app.view().row_indices.as_ref(), &[0]);

    std::fs::remove_file(&list).unwrap();
    let missing = replay();
    assert!(!missing.status.success());
    assert!(missing.stdout.is_empty());
    assert!(String::from_utf8_lossy(&missing.stderr).contains("Sam's list.tsv"));
}

#[test]
fn cli_reproducible_command_roundtrip_matches_tui_view() {
    let dir = unique_test_dir("cli_roundtrip");
    let tsv = dir.join("variants.tsv");
    std::fs::write(
        &tsv,
        "gene\tmaf\tscore\nTP53\t0.01\t100\nEGFR\t0.25\t50\nALK\t0.02\t80\nBRAF\t0.40\t10\n",
    )
    .unwrap();

    let load_opts = vitab::table::LoadOptions {
        delimiter: b'\t',
        has_header: true,
        quote: Some(b'"'),
    };
    let table = vitab::table::DataTable::from_path(&tsv, load_opts).unwrap();
    let mut app = vitab::tui::App::new(table, Some(tsv.clone()), None);
    app.apply_filter_expr("$maf < 0.30".to_string()).unwrap();

    // Apply cut + sort via TableView (same path as TUI)
    let mut view = app.view().clone();
    let cut_spec = vitab::ops::parse_cut_spec("gene,score,maf").unwrap();
    let new_order = vitab::ops::apply_cut(&cut_spec, &app.table, &view.col_order).unwrap();
    view.apply_col_order(&app.table, new_order).unwrap();
    let sort_keys = vitab::ops::parse_sort_spec(&["score:nr".to_string()]).unwrap();
    view.set_sort(&app.table, Some(sort_keys)).unwrap();

    // Generate expected TSV directly from the TUI view
    let mut expected_bytes = Vec::new();
    vitab::writer::write_delimited(
        &mut expected_bytes,
        &app.table,
        &view,
        vitab::writer::ExportScope::AllVisible,
        b'\t',
    )
    .unwrap();

    // Format reproducible CLI command and run it against the real `vitab` binary!
    let cmd_str = vitab::cli::format_cli_command_with_opts(
        Some(tsv.to_str().unwrap()),
        Some(app.load_opts),
        &app.table,
        &view,
    );
    let mut tokens = split_shell_words(&cmd_str);
    assert_eq!(tokens.remove(0), "vitab");
    tokens.push("--no-tui".to_string());

    let out = vitab().args(&tokens).output().unwrap();
    assert!(
        out.status.success(),
        "roundtrip cmd={cmd_str:?} failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(
        out.stdout,
        expected_bytes,
        "roundtrip CLI output diverged from TUI view for cmd={cmd_str:?}"
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_empty_result_pipeline_preserves_headers_cleanly() {
    let dir = unique_test_dir("empty_pipe");
    let tsv = dir.join("data.tsv");
    std::fs::write(&tsv, "gene\tmaf\tscore\nTP53\t0.1\t50\nEGFR\t0.2\t60\n").unwrap();

    let out = vitab()
        .args([
            tsv.to_str().unwrap(),
            "--filter",
            "$score > 9999",
            "--sort",
            "-k",
            "maf:nr",
            "--cut",
            "score,gene",
            "--head",
            "5",
            "--tail",
            "5",
            "--no-tui",
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "score\tgene\n");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn cli_stdin_parses_ps_aux_and_ls_l_pipelines() {
    // 1. Piped `ps aux` -> filter + sort + cut
    let ps_input = "\
USER       PID  %CPU %MEM    VSZ   RSS TT  STAT STARTED      TIME COMMAND
alice     1001   1.2  0.5 100000 50000 s01 S    09:00AM   0:01.00 /usr/bin/python3 train.py --epochs 10
root         1   0.0  0.1  50000  5000 ??  Ss   08:00AM   0:10.00 /sbin/launchd
alice     2002  15.8  2.1 200000 90000 s01 R    09:30AM   2:05.00 cargo build --release
";
    let mut child = vitab()
        .args([
            "--filter",
            "$USER == \"alice\"",
            "--sort",
            "-k",
            "3,3nr",
            "--cut",
            "PID,%CPU,COMMAND",
            "--no-tui",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(ps_input.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout).unwrap();
    let lines: Vec<&str> = stdout.lines().collect();
    assert_eq!(
        lines,
        vec![
            "PID\t%CPU\tCOMMAND",
            "2002\t15.8\tcargo build --release",
            "1001\t1.2\t/usr/bin/python3 train.py --epochs 10",
        ]
    );

    // 2. Piped `ls -l` -> filter directories + sort by SIZE desc + cut NAME,SIZE
    let ls_input = "\
total 128
drwxr-xr-x@  5 alice   staff    160 Dec  5 20:40 docs
-rw-r--r--@  1 alice   staff  32011 Dec  6 13:04 Cargo.lock
drwxr-xr-x@ 12 alice   staff    384 Dec  6 19:26 My Reports
";
    let mut child2 = vitab()
        .args([
            "--filter",
            "$PERMS ~ /^d/",
            "--sort",
            "-k",
            "SIZE:nr",
            "--cut",
            "NAME,SIZE",
            "--no-tui",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    child2
        .stdin
        .as_mut()
        .unwrap()
        .write_all(ls_input.as_bytes())
        .unwrap();
    let out2 = child2.wait_with_output().unwrap();
    assert!(
        out2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    let stdout2 = String::from_utf8(out2.stdout).unwrap();
    let lines2: Vec<&str> = stdout2.lines().collect();
    assert_eq!(
        lines2,
        vec!["NAME\tSIZE", "My Reports\t384", "docs\t160"]
    );
}

#[test]
fn cli_r1_pretty_output_file_same_xlsx_refusal_and_unsupported_compress_output() {
    let dir = unique_test_dir("r1_cli_checks");
    let tsv = dir.join("data.tsv");
    std::fs::write(&tsv, "gene\tscore\nTP53\t0.99\nEGFR\t0.42\n").unwrap();

    // 1. `--pretty --style markdown -o out.md` writes pretty Markdown directly to file
    let md_out = dir.join("out.md");
    let out = vitab()
        .args([
            tsv.to_str().unwrap(),
            "--pretty",
            "--style",
            "markdown",
            "-o",
            md_out.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let md_text = std::fs::read_to_string(&md_out).unwrap();
    assert!(md_text.contains("| gene | score |"), "md_text: {md_text}");
    assert!(md_text.contains("| TP53 |  0.99 |") && md_text.contains("|------|------:|"), "md_text: {md_text}");

    // 2. `--pretty -o out.tsv.gz` is rejected cleanly without creating a file
    let pretty_gz = dir.join("pretty.tsv.gz");
    let out_pgz = vitab()
        .args([
            tsv.to_str().unwrap(),
            "--pretty",
            "-o",
            pretty_gz.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert!(!out_pgz.status.success());
    assert!(!pretty_gz.exists());

    // 3. `-o out.tsv.zst` / `.bz2` / `.xz` is rejected cleanly without creating plaintext files
    for name in ["out.tsv.zst", "out.tsv.bz2", "out.tsv.xz"] {
        let p = dir.join(name);
        let res = vitab()
            .args([tsv.to_str().unwrap(), "-o", p.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(!res.status.success(), "{name} should be rejected");
        assert!(!p.exists(), "{name} must not be created");
    }

    // 4. `--sheet ? --no-tui` is rejected cleanly
    let res_pick = vitab()
        .args([tsv.to_str().unwrap(), "--sheet", "?", "--no-tui"])
        .output()
        .unwrap();
    assert!(!res_pick.status.success());

    // 5. `-o <same.xlsx>` in-place overwrite is refused without clobbering original workbook
    #[cfg(feature = "excel")]
    {
        let wb_path = dir.join("multi.xlsx");
        let mut wb = rust_xlsxwriter::Workbook::new();
        let ws1 = wb.add_worksheet();
        ws1.set_name("Sheet1").unwrap();
        ws1.write_string(0, 0, "gene").unwrap();
        ws1.write_string(1, 0, "TP53").unwrap();
        let ws2 = wb.add_worksheet();
        ws2.set_name("Sheet2").unwrap();
        ws2.write_string(0, 0, "keep").unwrap();
        wb.save(&wb_path).unwrap();
        let orig_bytes = std::fs::read(&wb_path).unwrap();

        let res_same = vitab()
            .args([wb_path.to_str().unwrap(), "-o", wb_path.to_str().unwrap()])
            .output()
            .unwrap();
        assert!(!res_same.status.success(), "in-place .xlsx -o must fail");
        assert_eq!(std::fs::read(&wb_path).unwrap(), orig_bytes);

        // R2-B6: Symlink `link.tsv -> multi.xlsx` must ALSO be refused without overwriting workbook
        #[cfg(unix)]
        {
            let link_tsv = dir.join("link.tsv");
            std::os::unix::fs::symlink(&wb_path, &link_tsv).unwrap();
            let res_link = vitab()
                .args([wb_path.to_str().unwrap(), "-o", link_tsv.to_str().unwrap()])
                .output()
                .unwrap();
            assert!(!res_link.status.success(), "symlink to .xlsx source must fail");
            assert_eq!(std::fs::read(&wb_path).unwrap(), orig_bytes);
        }
    }

    // 6. R2-B1: `-o -` and `--pretty -o -` write to stdout and never create a literal `./-` file
    let out_dash = vitab()
        .current_dir(&dir)
        .args([tsv.to_str().unwrap(), "-o", "-"])
        .output()
        .unwrap();
    assert!(out_dash.status.success());
    assert_eq!(
        String::from_utf8(out_dash.stdout).unwrap(),
        "gene\tscore\nTP53\t0.99\nEGFR\t0.42\n"
    );
    assert!(!dir.join("-").exists(), "-o - must not create literal '-' file");

    let out_pretty_dash = vitab()
        .current_dir(&dir)
        .args([tsv.to_str().unwrap(), "--pretty", "--style", "markdown", "-o", "-"])
        .output()
        .unwrap();
    assert!(out_pretty_dash.status.success());
    assert!(String::from_utf8(out_pretty_dash.stdout).unwrap().contains("| gene | score |"));
    assert!(!dir.join("-").exists());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn r1_cli_strict_at_file_dollar_unpack_keep_and_complete_zero_index() {
    let dir = std::env::temp_dir().join(format!(
        "vitab_r1_integ_{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let main_tsv = dir.join("main.tsv");
    std::fs::write(
        &main_tsv,
        "gene\tattributes\nEGFR\tID=g1;gene=EGFR\nTP53\tID=g2;gene=TP53\n",
    )
    .unwrap();
    let list_txt = dir.join("genes.txt");
    std::fs::write(&list_txt, "EGFR\n").unwrap();

    // 1. Bare `@file:1` without `$` is strictly rejected with helpful `$` hint
    let bad = vitab()
        .args([
            main_tsv.to_str().unwrap(),
            "--filter",
            &format!("$gene in @{}:1", list_txt.display()),
        ])
        .output()
        .unwrap();
    assert!(!bad.status.success(), "bare @file:1 must fail");
    let stderr = String::from_utf8(bad.stderr).unwrap();
    assert!(
        stderr.contains('$'),
        "expected `$` syntax hint in stderr, got: {stderr}"
    );

    // 2. `@file:$1` succeeds cleanly
    let good = vitab()
        .args([
            main_tsv.to_str().unwrap(),
            "--filter",
            &format!("$gene in @{}:$1", list_txt.display()),
        ])
        .output()
        .unwrap();
    assert!(good.status.success());
    let stdout = String::from_utf8(good.stdout).unwrap();
    assert!(stdout.contains("EGFR") && !stdout.contains("TP53"));

    // 3. `--unpack +attributes:gene` keeps original `attributes` column!
    let unp = vitab()
        .args([main_tsv.to_str().unwrap(), "--unpack", "+attributes:gene"])
        .output()
        .unwrap();
    assert!(unp.status.success());
    let unp_out = String::from_utf8(unp.stdout).unwrap();
    let first_line = unp_out.lines().next().unwrap_or("");
    assert!(
        first_line.contains("attributes") && first_line.contains("gene"),
        "expected both attributes and unpacked gene in header: {first_line}"
    );

    // 4. `vitab __complete 0 -- vitab` never panics and exits 0
    let comp0 = vitab()
        .args(["__complete", "0", "--", "vitab"])
        .output()
        .unwrap();
    assert!(comp0.status.success(), "__complete 0 must succeed without panicking");

    // 5. CLI `--clean` hides ONLY all-empty/NA columns (keeps constant cols) and reports to stderr!
    let clean_tsv = dir.join("clean_test.tsv");
    std::fs::write(
        &clean_tsv,
        "gene\tempty_col\tconst_col\tscore\nEGFR\tNA\tGT\t0.9\nTP53\t\tGT\t0.8\n",
    )
    .unwrap();
    let cleaned = vitab()
        .args([clean_tsv.to_str().unwrap(), "--clean", "--no-tui"])
        .output()
        .unwrap();
    assert!(cleaned.status.success());
    let clean_stdout = String::from_utf8(cleaned.stdout).unwrap();
    let clean_stderr = String::from_utf8(cleaned.stderr).unwrap();
    assert_eq!(
        clean_stdout.lines().next().unwrap_or(""),
        "gene\tconst_col\tscore",
        "stdout must keep constant col and hide empty_col: {clean_stdout}"
    );
    assert!(
        clean_stderr.contains("cleaned 1 empty/NA col (empty_col)")
            && !clean_stdout.contains("vitab: cleaned"),
        "report must go to stderr only: stderr={clean_stderr:?}"
    );

    // 6. CLI `--clean` and `--unpack +DEMO_A:GT` on synthetic VCF keep FORMAT and unpack GT!
    let vcf_clean = vitab()
        .args([
            "examples/synthetic-variants.example.vcf",
            "--clean",
            "--unpack",
            "+DEMO_A:GT",
            "--no-tui",
        ])
        .output()
        .unwrap();
    assert!(
        vcf_clean.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&vcf_clean.stderr)
    );
    let vcf_out = String::from_utf8(vcf_clean.stdout).unwrap();
    let vcf_err = String::from_utf8(vcf_clean.stderr).unwrap();
    let vcf_hdr = vcf_out.lines().next().unwrap_or("");
    assert!(
        vcf_hdr.contains("\tFORMAT\t") && vcf_hdr.contains("\tGT\t"),
        "VCF header must retain FORMAT and unpack GT: {vcf_hdr}"
    );
    assert!(vcf_err.contains("0 empty/NA"), "stderr: {vcf_err}");

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn diff_reports_metadata_only_changes_with_unnamed_columns() {
    let directory = tempfile::tempdir().unwrap();
    let before = directory.path().join("base.csv");
    let after = directory.path().join("comparison.csv");
    let left = b"## Note: before\tvalue\nID,Label,\n1,A,x\n";
    let right = b"## Note: after\tvalue\nID,Label,\n1,A,x\n";
    std::fs::write(&before, left).unwrap();
    std::fs::write(&after, right).unwrap();
    let diff = Command::new(env!("CARGO_BIN_EXE_vitab"))
        .args(["--diff", "--no-tui"])
        .args([&before, &after])
        .output()
        .unwrap();
    assert_eq!(diff.status.code(), Some(1));
    assert!(diff.stderr.is_empty());
    let report = String::from_utf8(diff.stdout).unwrap();
    assert_eq!(report.lines().count(), 1);
    let record: serde_json::Value = serde_json::from_str(&report).unwrap();
    assert_eq!(record["kind"], "metadata");
    assert_eq!(record["change"], "changed");
    assert_eq!(record["base"], "## Note: before\tvalue");
    assert_eq!(record["comparison"], "## Note: after\tvalue");
    assert_eq!(std::fs::read(&before).unwrap(), left);
    assert_eq!(std::fs::read(&after).unwrap(), right);
}

#[test]
fn diff_entry_points_report_changes_and_distinct_exit_codes() {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().join("before.tsv");
    let comparison = tmp.path().join("after.tsv");
    std::fs::write(&base, "id\tfield\nx\t\"a\tb\"\n").unwrap();
    std::fs::write(&comparison, "id\tfield\nx\t\"a\nb\"\n").unwrap();
    let exe = env!("CARGO_BIN_EXE_vitab");
    let mut entries = vec![(std::path::PathBuf::from(exe), &["--diff"][..], "vitdiff")];
    #[cfg(unix)]
    for name in ["vitdiff", "vitabdiff"] {
        let alias = tmp.path().join(name);
        std::os::unix::fs::symlink(exe, &alias).unwrap();
        entries.push((alias, &[], name));
    }

    for (program, prefix, name) in entries {
        let run = |file: &std::path::Path| {
            Command::new(&program)
                .args(prefix)
                .args(["--key", "id", "-o", "--no-tui"])
                .arg(&base)
                .arg(file)
                .output()
                .unwrap()
        };
        let different = run(&comparison);
        assert_eq!(different.status.code(), Some(1));
        let row: serde_json::Value = serde_json::from_slice(&different.stdout).unwrap();
        assert_eq!(row["cells"][0]["base"], "a\tb");
        assert_eq!(row["cells"][0]["comparison"], "a\nb");
        let equal = run(&base);
        assert_eq!(equal.status.code(), Some(0));
        assert!(equal.stdout.is_empty());
        let bad = run(&tmp.path().join("missing.tsv"));
        assert_eq!(bad.status.code(), Some(2));
        assert!(String::from_utf8_lossy(&bad.stderr).starts_with(&format!("{name}: ")));

        let help = Command::new(&program).args(prefix).arg("--help").output().unwrap();
        assert!(help.status.success());
        let help = String::from_utf8(help.stdout).unwrap();
        assert!(help.starts_with("Usage: vitdiff "));
        assert!(help.contains("vitab --diff "));
        let version = Command::new(&program).args(prefix).arg("--version").output().unwrap();
        assert!(version.status.success());
        assert_eq!(String::from_utf8_lossy(&version.stdout).lines().count(), 1);
        assert!(String::from_utf8_lossy(&version.stdout).starts_with(&format!("{name} {}", env!("CARGO_PKG_VERSION"))));
    }
}
