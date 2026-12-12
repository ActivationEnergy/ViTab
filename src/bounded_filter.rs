//! Batched filtering for regular, fixed-width delimited files.

use std::fs::File;
use std::io::{self, BufRead, BufReader, BufWriter, Cursor, Read, Seek, Write};
use std::path::Path;

use crate::expr::{FileListSnapshots, compile_filter, filter_is_row_local};
use crate::table::{BioFormat, DataTable, LoadOptions, detect_bio_format, open_regular_file};

const BATCH_BYTES: usize = 2 * 1024 * 1024;
const BATCH_ROWS: usize = 32_768;
const MAX_RECORD_BYTES: usize = 1024 * 1024;

/// Prepares exact TSV/CSV stdout for a single row-local filter over a regular plain file.
/// Returns None for layouts or predicates that need the general table pipeline. The
/// temporary output stays private until the entire input has been checked.
pub fn stage_output(path: &Path, opts: LoadOptions, expr: &str) -> io::Result<Option<File>> {
    let delimiter = opts.delimiter;
    if detect_bio_format(path) != BioFormat::Standard
        || !path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| {
                ["tsv", "csv", "tab"]
                    .iter()
                    .any(|kind| ext.eq_ignore_ascii_case(kind))
            })
        || !opts.has_header
        || !matches!(delimiter, b'\t' | b',')
        || !matches!(opts.quote, None | Some(b'"'))
        || !filter_is_row_local(expr)
    {
        return Ok(None);
    }

    let Ok(input) = open_regular_file(path) else {
        return Ok(None);
    };
    let limit = crate::compress::max_decompress_bytes();
    let mut reader = BufReader::new(input);
    let mut line = Vec::new();
    let mut total_bytes = read_row(&mut reader, &mut line)?;
    let Some(header) = plain_row(&line) else {
        return Ok(None);
    };
    if total_bytes > limit {
        return Ok(None);
    }
    let delimiters = memchr::memchr_iter(delimiter, header.as_bytes()).count();
    let mut header = header.as_bytes().to_vec();
    header.push(b'\n');

    let mut output = BufWriter::new(tempfile::tempfile()?);
    output.write_all(&header)?;
    let mut batch = header.clone();
    let mut rows = 0;
    loop {
        let bytes = read_row(&mut reader, &mut line)?;
        if bytes == 0 {
            if !write_batch(&mut output, &batch, opts, expr, rows)? {
                return Ok(None);
            }
            break;
        }
        total_bytes = total_bytes.saturating_add(bytes);
        let Some(row) = plain_row(&line) else {
            return Ok(None);
        };
        if total_bytes > limit
            || memchr::memchr_iter(delimiter, row.as_bytes()).count() != delimiters
        {
            return Ok(None);
        }
        batch.extend_from_slice(row.as_bytes());
        batch.push(b'\n');
        rows += 1;
        if rows >= BATCH_ROWS || batch.len() >= BATCH_BYTES {
            if !write_batch(&mut output, &batch, opts, expr, rows)? {
                return Ok(None);
            }
            batch.truncate(header.len());
            rows = 0;
        }
    }
    let mut file = output
        .into_inner()
        .map_err(std::io::IntoInnerError::into_error)?;
    file.rewind()?;
    Ok(Some(file))
}

fn read_row(reader: &mut impl BufRead, line: &mut Vec<u8>) -> io::Result<usize> {
    line.clear();
    reader
        .take((MAX_RECORD_BYTES + 1) as u64)
        .read_until(b'\n', line)
}

fn plain_row(bytes: &[u8]) -> Option<&str> {
    if bytes.len() > MAX_RECORD_BYTES {
        return None;
    }
    let row = std::str::from_utf8(bytes).ok()?.trim_end_matches('\n');
    let row = row.strip_suffix('\r').unwrap_or(row);
    let first = row.trim_start_matches([' ', '\t']);
    (!first.is_empty()
        && !first.starts_with(['#', '\u{feff}'])
        && !first.starts_with("track ")
        && !first.starts_with("browser ")
        && !row.contains(['\r', '"']))
    .then_some(row)
}

fn write_batch(
    output: &mut impl Write,
    batch: &[u8],
    opts: LoadOptions,
    expr: &str,
    rows: usize,
) -> io::Result<bool> {
    let Ok(table) = DataTable::from_reader_with_format_and_explicit_delimiter(
        Cursor::new(batch),
        false,
        opts,
        BioFormat::Standard,
        true,
    ) else {
        return Ok(false);
    };
    if table.num_rows() != rows {
        return Ok(false);
    }
    let parallel = rows >= 4_096;
    let view = crate::ops::TableView::initial(&table);
    let Ok(filter) = compile_filter(
        expr,
        &table,
        &view.col_order,
        &mut FileListSnapshots::new(),
        &view.row_indices,
        parallel,
    ) else {
        return Ok(false);
    };
    if parallel {
        for row in filter.filter_rows_parallel(&table, &view.row_indices) {
            write_row(output, &table, row)?;
        }
    } else {
        for &row in view
            .row_indices
            .iter()
            .filter(|&&row| filter.eval_row(&table, row as usize))
        {
            write_row(output, &table, row)?;
        }
    }
    Ok(true)
}

fn write_row(output: &mut impl Write, table: &DataTable, row: u32) -> io::Result<()> {
    let line = table
        .raw_arena_line(row as usize)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "missing staged filter row"))?;
    output.write_all(line.as_bytes())?;
    output.write_all(b"\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::{PipelineOp, run_pipeline};
    use crate::writer::{ExportScope, write_delimited};

    #[test]
    fn bounded_filter_preserves_normal_cli_bytes_across_batches() {
        let mut source = tempfile::Builder::new().suffix(".tsv").tempfile().unwrap();
        writeln!(source, "label\tvalue").unwrap();
        for row in 0..BATCH_ROWS + 7 {
            write!(source, "item-{row}\t{}\r\n", row % 5).unwrap();
        }
        source.as_file().flush().unwrap();
        let expr = "$value >= 3 && $1 contains item";
        let mut staged = stage_output(source.path(), LoadOptions::default(), expr)
            .unwrap()
            .unwrap();
        let mut actual = Vec::new();
        staged.read_to_end(&mut actual).unwrap();
        let table = DataTable::from_path(source.path(), LoadOptions::default()).unwrap();
        let (table, view, _) = run_pipeline(table, &[PipelineOp::Filter(expr.into())]).unwrap();
        let mut expected = Vec::new();
        write_delimited(&mut expected, &table, &view, ExportScope::AllVisible, b'\t').unwrap();
        assert_eq!(actual, expected);

        writeln!(source, "ragged").unwrap();
        source.as_file().flush().unwrap();
        assert!(
            stage_output(source.path(), LoadOptions::default(), expr)
                .unwrap()
                .is_none()
        );
        assert!(
            stage_output(source.path(), LoadOptions::default(), "$0 == 3")
                .unwrap()
                .is_none()
        );
    }
}
