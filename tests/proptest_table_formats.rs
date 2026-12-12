mod common;

use common::{gen_adversarial_bytes, gen_adversarial_cell, run_prop};
use vitab::ops::TableView;
use vitab::table::{BioFormat, DataTable, LoadOptions, detect_bio_format_from_bytes};
use vitab::writer::{ExportScope, write_delimited};

/// P1.1: Total panic-freedom on arbitrary raw byte streams (invalid UTF-8, BOM, unclosed quotes, NUL, CRLF).
#[test]
fn prop_table_parsers_never_panic_on_arbitrary_bytes() {
    run_prop(
        "table_parsers_panic_freedom",
        0x1001,
        128,
        |rng| {
            let bytes = gen_adversarial_bytes(rng, 512);
            let has_header = rng.gen_bool(1, 2);
            let delim = *rng.choose(b"\t,;| ");
            let quote = if rng.gen_bool(2, 3) {
                Some(b'"')
            } else {
                None
            };
            (bytes, has_header, delim, quote)
        },
        |(bytes, has_header, delim, quote)| {
            let _ = detect_bio_format_from_bytes(bytes);
            let opts = LoadOptions {
                delimiter: *delim,
                has_header: *has_header,
                quote: *quote,
            };
            let _ = DataTable::from_reader(bytes.as_slice(), false, opts);
            let _ = DataTable::from_reader_auto(bytes.as_slice(), false, opts);
            for fmt in [BioFormat::Gff, BioFormat::Vcf, BioFormat::Bed, BioFormat::BedGraph] {
                let _ = DataTable::from_reader_with_format(bytes.as_slice(), false, opts, fmt);
            }
            Ok(())
        },
    );
}

/// P1.2: Delimiter == quote OR non-ASCII delimiter/quote ALWAYS returns Err.
#[test]
fn prop_invalid_delimiter_or_quote_always_errors() {
    run_prop(
        "invalid_delim_quote_rejected",
        0x1002,
        64,
        |rng| {
            let b = rng.next_u8();
            let mode = rng.next_usize(3);
            (b, mode)
        },
        |&(b, mode)| {
            let opts = match mode {
                0 => LoadOptions {
                    delimiter: b,
                    has_header: true,
                    quote: Some(b),
                },
                1 => LoadOptions {
                    delimiter: b | 0x80,
                    has_header: true,
                    quote: Some(b'"'),
                },
                _ => LoadOptions {
                    delimiter: b'\t',
                    has_header: true,
                    quote: Some(b | 0x80),
                },
            };
            if DataTable::from_reader(b"a\tb\n1\t2\n".as_slice(), false, opts).is_ok() {
                return Err(format!("expected Err for invalid opts={opts:?}"));
            }
            Ok(())
        },
    );
}

/// P1.3 + P1.4: RFC-4180 write→read roundtrip + `cell(r,c) == row_cells(r)[c]` rectangularity.
#[test]
fn prop_rfc4180_roundtrip_and_cell_row_equivalence() {
    run_prop(
        "rfc4180_roundtrip_and_cell_equiv",
        0x1003,
        64,
        |rng| {
            let delim = *rng.choose(b"\t,;|");
            let ncols = rng.range_usize(1, 6);
            let nrows = rng.range_usize(1, 10);
            let headers: Vec<String> = (0..ncols).map(|c| format!("col_{c}")).collect();
            let mut rows = Vec::with_capacity(nrows);
            for _ in 0..nrows {
                let mut row = Vec::with_capacity(ncols);
                for _ in 0..ncols {
                    let mut cell = gen_adversarial_cell(rng, true);
                    // RFC-4180 normalizes bare \r\n inside lines only on CRLF boundaries; keep \n
                    cell = cell.replace('\r', "");
                    row.push(cell);
                }
                rows.push(row);
            }
            (delim, headers, rows)
        },
        |(delim, headers, rows)| {
            let orig = DataTable::from_owned(Some(headers.clone()), rows.clone(), *delim, Some(b'"'));
            let view = TableView::initial(&orig);
            let mut buf = Vec::new();
            write_delimited(&mut buf, &orig, &view, ExportScope::AllVisible, *delim)
                .map_err(|e| e.to_string())?;

            let opts = LoadOptions {
                delimiter: *delim,
                has_header: true,
                quote: Some(b'"'),
            };
            let reloaded = DataTable::from_reader(buf.as_slice(), false, opts)
                .map_err(|e| format!("reload failed: {e}"))?;

            if reloaded.num_rows() != rows.len() || reloaded.num_cols() != headers.len() {
                return Err(format!(
                    "shape mismatch: got {}x{}, expected {}x{}",
                    reloaded.num_rows(),
                    reloaded.num_cols(),
                    rows.len(),
                    headers.len()
                ));
            }
            for (r, expected_row) in rows.iter().enumerate().take(reloaded.num_rows()) {
                let row_cells = reloaded.row_cells(r);
                for (c, expected_cell) in expected_row.iter().enumerate().take(reloaded.num_cols()) {
                    let single = reloaded.cell(r, c);
                    if single.as_ref() != row_cells[c].as_ref() {
                        return Err(format!(
                            "cell({r},{c})={single:?} != row_cells[{c}]={:?}",
                            row_cells[c]
                        ));
                    }
                    if single.as_ref() != expected_cell {
                        return Err(format!(
                            "roundtrip mismatch at ({r},{c}): got {single:?}, expected {expected_cell:?}"
                        ));
                    }
                }
            }
            Ok(())
        },
    );
}

/// P1.5 + P1.6: Bio-format anti-hijack invariants (GFF3 ##FASTA + trailing spaces + quotes, BED quotes + directives, `ls -l` device nodes, `#ff0000` data rows).
#[test]
fn prop_bio_format_anti_hijack_and_quote_safety() {
    run_prop(
        "bio_format_anti_hijack",
        0x1004,
        64,
        |rng| {
            let n_gff = rng.range_usize(1, 6);
            let trailing_ws = *rng.choose(&["", " ", "  ", "\t"]);
            let leading_quote = rng.gen_bool(1, 2);
            let n_bed = rng.range_usize(1, 6);
            let bed_space = rng.gen_bool(1, 2);
            (n_gff, trailing_ws, leading_quote, n_bed, bed_space)
        },
        |&(n_gff, trailing_ws, leading_quote, n_bed, bed_space)| {
            // 1. GFF3 with optional leading `"` in attributes and `##FASTA<ws>`
            let mut gff = String::from("##gff-version 3\n");
            for i in 0..n_gff {
                let attr = if leading_quote && i == 0 {
                    format!("\"unclosed_note_{i}")
                } else {
                    format!("ID=g{i};Name=gene{i}")
                };
                gff.push_str(&format!("chr1\t.\tgene\t{}\t{}\t.\t+\t.\t{attr}\n", i * 10 + 1, i * 10 + 9));
            }
            gff.push_str(&format!("##FASTA{trailing_ws}\n>chr1\nACGTACGT\nTTTTAAAA\n"));
            let tgff = DataTable::from_reader_with_format(
                gff.as_bytes(),
                false,
                LoadOptions::default(),
                BioFormat::Gff,
            )
            .map_err(|e| e.to_string())?;
            if tgff.num_rows() != n_gff {
                return Err(format!("GFF row count {}, expected {n_gff}", tgff.num_rows()));
            }

            // 2. BED with leading `"` in name column must never swallow subsequent rows
            let sep = if bed_space { " " } else { "\t" };
            let mut bed = String::from("browser position chr1:1-1000\ntrack name=\"peaks\"\n");
            for i in 0..n_bed {
                bed.push_str(&format!(
                    "chr1{sep}{}{sep}{}{sep}\"peak_{i}\n",
                    i * 100,
                    i * 100 + 50
                ));
            }
            let tbed = DataTable::from_reader_with_format(
                bed.as_bytes(),
                false,
                LoadOptions::default(),
                BioFormat::Bed,
            )
            .map_err(|e| e.to_string())?;
            if tbed.num_rows() != n_bed {
                return Err(format!("BED row count {}, expected {n_bed}", tbed.num_rows()));
            }

            // 3. TSV starting with `track\t` must NOT be hijacked as BED
            let tsv_track = "a\tb\tc\ntrack\t10\t20\nfoo\t30\t40\n";
            let t_trk = DataTable::from_reader_auto(tsv_track.as_bytes(), false, LoadOptions::default())
                .map_err(|e| e.to_string())?;
            if t_trk.bio_format() != BioFormat::Standard || t_trk.num_rows() != 2 {
                return Err(format!("track\\t hijacked: fmt={:?}, rows={}", t_trk.bio_format(), t_trk.num_rows()));
            }

            // 4. `#`-prefixed data rows matching header arity are NEVER dropped
            let hash_data = "color\tval\n#ff0000\t1\n#00ff00\t2\n";
            let t_hash = DataTable::from_reader(hash_data.as_bytes(), false, LoadOptions::default())
                .map_err(|e| e.to_string())?;
            if t_hash.num_rows() != 2 || t_hash.cell(0, 0) != "#ff0000" {
                return Err(format!("#ff0000 data row dropped: rows={}", t_hash.num_rows()));
            }
            Ok(())
        },
    );
}
