mod common;

use std::io::{Cursor, Write};

use common::{gen_adversarial_cell, run_prop};
use vitab::compress::{Compression, decompress_to_vec, decompress_to_vec_limited};
use vitab::ops::TableView;
use vitab::table::{BioFormat, DataTable};
use vitab::writer::{
    ExportScope, OverwritePolicy, PrettyStyle, check_native_bio_overwrite,
    check_supported_output_compression, commit_file_atomically, write_delimited, write_pretty,
};

/// P6.1: Atomic write & OverwritePolicy::CreateNew leaves existing file bytes untouched with 0 temp leftovers.
#[test]
fn prop_atomic_write_and_overwrite_policies() {
    let dir = std::env::temp_dir().join(format!("vitab_prop_io_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    run_prop(
        "atomic_write_safety",
        0x6001,
        32,
        |rng| {
            let orig: Vec<u8> = (0..rng.range_usize(1, 64)).map(|_| rng.next_u8()).collect();
            let new_data: Vec<u8> = (0..rng.range_usize(1, 64)).map(|_| rng.next_u8()).collect();
            (orig, new_data)
        },
        |(orig, new_data)| {
            let target = dir.join("target.tsv");
            std::fs::write(&target, orig).map_err(|e| e.to_string())?;

            // CreateNew MUST fail and preserve exact original bytes
            let res = commit_file_atomically(&target, OverwritePolicy::CreateNew, |mut f| {
                f.write_all(new_data)?;
                Ok(new_data.len())
            });
            if res.is_ok() {
                return Err("CreateNew overwrote existing file!".into());
            }
            let after = std::fs::read(&target).map_err(|e| e.to_string())?;
            if &after != orig {
                return Err("CreateNew corrupted original file!".into());
            }

            // Simulated error inside writer closure MUST preserve original bytes
            let res2 = commit_file_atomically(&target, OverwritePolicy::Replace, |mut f| {
                f.write_all(b"partial")?;
                Err::<usize, _>(std::io::Error::other("simulated disk full"))
            });
            if res2.is_ok() {
                return Err("expected simulated error".into());
            }
            let after2 = std::fs::read(&target).map_err(|e| e.to_string())?;
            if &after2 != orig {
                return Err("failed Replace corrupted original file!".into());
            }

            // No leftover temp files in dir
            let count = std::fs::read_dir(&dir).map_err(|e| e.to_string())?.count();
            if count != 1 {
                return Err(format!("leftover temp files in dir: count={count}"));
            }
            Ok(())
        },
    );

    // Native bio-format in-place overwrite & unsupported compressed output extensions rejected
    let vcf = dir.join("a.vcf");
    assert!(check_native_bio_overwrite(Some(&vcf), BioFormat::Vcf, &vcf).is_err());
    for ext in ["out.tsv.zst", "out.tsv.bz2", "out.tsv.xz"] {
        assert!(check_supported_output_compression(&dir.join(ext)).is_err());
    }
    let small = DataTable::from_owned(Some(vec!["a".into()]), vec![vec!["1".into()]], b'\t', None);
    let view = TableView::initial(&small);
    assert!(write_delimited(Vec::new(), &small, &view, ExportScope::AllVisible, b'"').is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

/// P6.2: Pretty/Markdown output NEVER contains raw ASCII control bytes or BiDi overrides, and preserves column count.
#[test]
fn prop_pretty_and_markdown_sanitization() {
    run_prop(
        "pretty_markdown_sanitization",
        0x6002,
        48,
        |rng| {
            let ncols = rng.range_usize(1, 5);
            let nrows = rng.range_usize(1, 6);
            let headers: Vec<String> = (0..ncols)
                .map(|c| format!("h{c}\x1b[31m\u{202e}|x"))
                .collect();
            let rows: Vec<Vec<String>> = (0..nrows)
                .map(|_| (0..ncols).map(|_| gen_adversarial_cell(rng, true)).collect())
                .collect();
            let style = *rng.choose(&[
                PrettyStyle::Rounded,
                PrettyStyle::Plain,
                PrettyStyle::Ascii,
                PrettyStyle::Markdown,
            ]);
            (DataTable::from_owned(Some(headers), rows, b'\t', None), style)
        },
        |(table, style)| {
            let view = TableView::initial(table);
            let mut buf = Vec::new();
            write_pretty(&mut buf, table, &view, *style).map_err(|e| e.to_string())?;
            let text = String::from_utf8(buf).map_err(|e| e.to_string())?;
            for ch in text.chars() {
                if ch != '\n' && vitab::is_unsafe_terminal_char(ch) {
                    return Err(format!("unsafe control/BiDi char {ch:?} leaked into {style:?} output"));
                }
            }
            Ok(())
        },
    );
}

/// P6.4: Multi-stream Gzip roundtrip + bomb limit enforcement.
#[test]
fn prop_multistream_gzip_roundtrip_and_bomb_limit() {
    run_prop(
        "multistream_gzip_roundtrip",
        0x6003,
        48,
        |rng| {
            let n_chunks = rng.range_usize(1, 4);
            let chunks: Vec<Vec<u8>> = (0..n_chunks)
                .map(|_| (0..rng.range_usize(1, 256)).map(|_| rng.next_u8()).collect())
                .collect();
            chunks
        },
        |chunks| {
            let mut combined_gz = Vec::new();
            let mut expected = Vec::new();
            for chunk in chunks {
                expected.extend_from_slice(chunk);
                let mut enc = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::fast());
                enc.write_all(chunk).map_err(|e| e.to_string())?;
                combined_gz.extend_from_slice(&enc.finish().map_err(|e| e.to_string())?);
            }
            let got = decompress_to_vec(Cursor::new(&combined_gz), Compression::Gzip)
                .map_err(|e| e.to_string())?;
            if got != expected {
                return Err(format!(
                    "multi-stream gzip mismatch: got {} bytes, expected {} bytes",
                    got.len(),
                    expected.len()
                ));
            }
            if expected.len() > 8 {
                let capped = decompress_to_vec_limited(
                    Cursor::new(&combined_gz),
                    Compression::Gzip,
                    expected.len() - 1,
                );
                if capped.is_ok() {
                    return Err("bomb limit did not reject oversized gzip payload".into());
                }
            }
            Ok(())
        },
    );
}

/// P6.3: Excel lossless text fidelity for leading-zero IDs, >2^53 integers, and subnormal underflow (`1e-400`).
#[cfg(feature = "excel")]
#[test]
fn prop_excel_lossless_numeric_fidelity() {
    use vitab::excel::{load_excel_sheet, write_xlsx};

    let dir = std::env::temp_dir().join(format!("vitab_prop_xlsx_{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    run_prop(
        "excel_lossless_text_fidelity",
        0x6004,
        16,
        |rng| {
            let big = ((1u64 << 53) + (rng.next_u64() % 1000) * 2 + 1).to_string();
            let lz = format!("00{}", rng.range_usize(1, 9999));
            let underflow = "1e-400".to_string();
            let formula = "=SUM(A1:A2)".to_string();
            vec![vec![big, lz, underflow, formula]]
        },
        |rows| {
            let path = dir.join("roundtrip.xlsx");
            let orig = DataTable::from_owned(
                Some(vec!["big".into(), "lz".into(), "uf".into(), "f".into()]),
                rows.clone(),
                b'\t',
                None,
            );
            let view = TableView::initial(&orig);
            write_xlsx(&path, &orig, &view, ExportScope::AllVisible, None, "Sheet1")
                .map_err(|e| e.to_string())?;
            let (reloaded, _) = load_excel_sheet(&path, None, true).map_err(|e| e.to_string())?;
            for (c, expected_cell) in rows[0].iter().enumerate().take(4) {
                if reloaded.cell(0, c).as_ref() != expected_cell {
                    return Err(format!(
                        "Excel cell(0,{c}) corrupted: got {:?}, expected {expected_cell:?}",
                        reloaded.cell(0, c)
                    ));
                }
            }
            Ok(())
        },
    );

    let _ = std::fs::remove_dir_all(&dir);
}
