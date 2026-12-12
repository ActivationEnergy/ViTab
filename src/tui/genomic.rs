use std::borrow::Cow;
use std::collections::HashMap;
use std::io::{self, BufRead, BufReader, BufWriter, Write};
use std::path::Path;

use super::{App, ex};
use crate::table::{BioFormat, DataTable, bed_headers_for_format};
use crate::writer::{ExportScope, commit_file_atomically, resolve_inclusive_range};

type GenomeSizes = HashMap<String, u64>;

pub(super) const BED_HELP: &str = "Usage: :bed length|len|stats|check [--genome FILE] | :bed merge | :bed extend N [--genome FILE] | :bed write FILE.bed";

#[derive(Clone, Copy)]
struct Interval<'a> {
    chrom: &'a str,
    start: u64,
    end: u64,
}

fn parse_interval<'a>(
    chrom: &'a str,
    start: &str,
    end: &str,
) -> Result<Interval<'a>, &'static str> {
    if chrom.is_empty() || chrom.bytes().any(|byte| byte.is_ascii_whitespace()) {
        return Err("invalid chromosome name");
    }
    let start = decimal(start).ok_or("chromStart must be a non-negative integer")?;
    let end = decimal(end).ok_or("chromEnd must be a non-negative integer")?;
    if end < start {
        return Err("chromEnd precedes chromStart");
    }
    Ok(Interval { chrom, start, end })
}

fn decimal(value: &str) -> Option<u64> {
    if value.bytes().all(|byte| byte.is_ascii_digit()) {
        value.parse().ok()
    } else {
        None
    }
}

fn interval_for_fields<'a>(fields: &'a [Cow<'_, str>], row: u32) -> Result<Interval<'a>, String> {
    let bad_row = |err: &str| format!("BED record {}: {err}", u64::from(row) + 1);
    let [chrom, start, end, ..] = fields else {
        return Err(bad_row("expected at least three fields"));
    };
    parse_interval(chrom, start, end).map_err(bad_row)
}

fn row_scope(app: &App, range: Option<ExportScope>) -> Result<&[u32], String> {
    if app.view().transposed {
        return Err("Return to the normal table orientation first".into());
    }
    let rows = app.view().row_indices.as_ref();
    Ok(match range.unwrap_or(ExportScope::AllVisible) {
        ExportScope::AllVisible => rows,
        ExportScope::RowRange(start, end)
        | ExportScope::RectBlock {
            r1: start, r2: end, ..
        } => &rows[resolve_inclusive_range(start, end, rows.len())],
        ExportScope::Bookmarked => return Err("Use a visible row range for this command".into()),
    })
}

fn read_chrom_sizes(path: &Path) -> Result<GenomeSizes, String> {
    let reader = BufReader::new(
        std::fs::File::open(path).map_err(|err| format!("{}: {err}", path.display()))?,
    );
    let mut sizes = HashMap::new();
    for (line_index, line) in reader.lines().enumerate() {
        let invalid =
            |description: &str| format!("{}:{}: {description}", path.display(), line_index + 1);
        let line = line.map_err(|err| invalid(&err.to_string()))?;
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let mut fields = trimmed.split_ascii_whitespace();
        let chrom = fields.next().expect("nonempty line");
        let length = fields
            .next()
            .and_then(decimal)
            .filter(|&n| n > 0)
            .ok_or_else(|| invalid("expected a sequence name and a positive length"))?;
        if sizes.insert(chrom.to_string(), length).is_some() {
            return Err(invalid("duplicate sequence name"));
        }
    }
    if sizes.is_empty() {
        return Err(format!("{} has no sequence lengths", path.display()));
    }
    Ok(sizes)
}

fn parse_genome(args: &str) -> Result<Option<GenomeSizes>, String> {
    if args.is_empty() {
        return Ok(None);
    }
    let Some(("--genome", path)) = args.split_once(char::is_whitespace) else {
        return Err(BED_HELP.into());
    };
    let path = ex::parse_path_arg(path)?.ok_or_else(|| "Missing --genome path".to_string())?;
    read_chrom_sizes(&path).map(Some)
}

fn check_bounds(interval: Interval<'_>, row: u32, sizes: &GenomeSizes) -> Result<u64, String> {
    let Some(&size) = sizes.get(interval.chrom) else {
        return Err(format!(
            "BED record {}: unknown sequence {:?}",
            u64::from(row) + 1,
            interval.chrom
        ));
    };
    if interval.end > size {
        return Err(format!(
            "BED record {}: end {} exceeds {} length {size}",
            u64::from(row) + 1,
            interval.end,
            interval.chrom,
        ));
    }
    Ok(size)
}

/// Produces a coordinate union; only positive-length intervals participate.
fn merge_intervals(intervals: &mut Vec<Interval<'_>>) {
    intervals.retain(|interval| interval.start < interval.end);
    intervals.sort_unstable_by(|a, b| (a.chrom, a.start, a.end).cmp(&(b.chrom, b.start, b.end)));
    let mut kept = 0;
    for index in 0..intervals.len() {
        let interval = intervals[index];
        if kept > 0
            && intervals[kept - 1].chrom == interval.chrom
            && interval.start <= intervals[kept - 1].end
        {
            intervals[kept - 1].end = intervals[kept - 1].end.max(interval.end);
        } else {
            intervals[kept] = interval;
            kept += 1;
        }
    }
    intervals.truncate(kept);
}

fn read_intervals<'a>(table: &'a DataTable, rows: &[u32]) -> Result<Vec<Interval<'a>>, String> {
    rows.iter()
        .map(|&row| {
            // BED records are physically stored without quote semantics.
            let chrom = table.cell(row as usize, 0);
            let start = table.cell(row as usize, 1);
            let end = table.cell(row as usize, 2);
            let Cow::Borrowed(chrom) = chrom else {
                return Err("BED chromosome names must be unquoted".into());
            };
            parse_interval(chrom, &start, &end)
                .map_err(|err| format!("BED record {}: {err}", u64::from(row) + 1))
        })
        .collect()
}

fn bed_length(app: &mut App) -> Result<String, String> {
    read_intervals(&app.table, row_scope(app, None)?)?;
    let values: Vec<_> = (0..app.table.num_rows())
        .map(|row| {
            let chrom = app.table.cell(row, 0);
            let start = app.table.cell(row, 1);
            let end = app.table.cell(row, 2);
            parse_interval(&chrom, &start, &end)
                .map(|interval| (interval.end - interval.start).to_string())
                .unwrap_or_default()
        })
        .collect();

    let existing =
        (0..app.table.num_cols()).find(|&col| app.table.col_name(col) == Some("length_bp"));
    let col = if let Some(col) = existing {
        if col < app.table.base_num_cols()
            || !values
                .iter()
                .enumerate()
                .all(|(row, n)| app.table.cell(row, col) == n.as_str())
        {
            return Err("The column name length_bp is already in use".into());
        }
        col
    } else {
        app.table.append_column("length_bp".into(), values)
    };
    if !app.view().col_order.contains(&col) {
        let mut view = app.view().clone();
        view.col_order.push(col);
        app.push_view_with_label(view, Some("BED length".into()));
    }
    Ok("BED length in length_bp (outer span, bp)".into())
}

fn bed_stats(table: &DataTable, rows: &[u32]) -> Result<String, String> {
    let mut intervals = read_intervals(table, rows)?;
    let row_sum: u128 = intervals.iter().map(|r| u128::from(r.end - r.start)).sum();
    let zero = intervals.iter().filter(|r| r.start == r.end).count();
    merge_intervals(&mut intervals);
    let union: u128 = intervals.iter().map(|r| u128::from(r.end - r.start)).sum();
    Ok(format!(
        "BED: {} records | row sum {row_sum} bp | union {union} bp | {zero} zero-length (outer spans)",
        rows.len()
    ))
}

fn bed_transform(
    app: &App,
    rows: &[u32],
    extend: Option<(u64, Option<GenomeSizes>)>,
) -> Result<(DataTable, String), String> {
    if rows.is_empty() {
        return Err("No BED records selected".into());
    }
    let width = app.table.base_num_cols();
    if !(3..=6).contains(&width) {
        return Err("BED merge and extend support BED3 through BED6".into());
    }
    if let Some((padding, genome)) = extend {
        let mut result = Vec::with_capacity(rows.len());
        let mut fields = Vec::new();
        for &row in rows {
            app.table
                .base_row_prefix_into(row as usize, width, &mut fields);
            let interval = interval_for_fields(&fields, row)?;
            let limit = genome
                .as_ref()
                .map(|sizes| check_bounds(interval, row, sizes))
                .transpose()?;
            let end = if let Some(limit) = limit {
                interval.end + padding.min(limit - interval.end)
            } else {
                interval.end.checked_add(padding).ok_or_else(|| {
                    format!("BED record {}: extended end overflows", u64::from(row) + 1)
                })?
            };
            let new_start = interval.start.saturating_sub(padding);
            let mut fields: Vec<_> = fields.iter().map(|field| field.to_string()).collect();
            fields[1] = new_start.to_string();
            fields[2] = end.to_string();
            while fields.len() > 3 && fields.last().is_some_and(String::is_empty) {
                fields.pop();
            }
            result.push(fields);
        }
        let count = result.len();
        let table = DataTable::bed_result(bed_headers_for_format(BioFormat::Bed, width), result);
        let note = if genome.is_none() {
            " | no --genome: chromosome ends unchecked"
        } else {
            ""
        };
        return Ok((
            table,
            format!("Extended {count} BED records by {padding} bp each side{note}"),
        ));
    }

    let mut intervals = read_intervals(&app.table, rows)?;
    if let Some(index) = intervals.iter().position(|r| r.start == r.end) {
        return Err(format!(
            "BED record {} has zero length; filter out zero-length records before merging",
            u64::from(rows[index]) + 1,
        ));
    }
    merge_intervals(&mut intervals);
    let result: Vec<_> = intervals
        .iter()
        .map(|r| vec![r.chrom.to_string(), r.start.to_string(), r.end.to_string()])
        .collect();
    let count = result.len();
    let table = DataTable::bed_result(bed_headers_for_format(BioFormat::Bed, 3), result);
    Ok((
        table,
        format!(
            "Merged {} BED records into {count} BED3 records",
            rows.len()
        ),
    ))
}

fn write_native(
    app: &App,
    args: &str,
    extension: &str,
    bang: bool,
    emit: impl FnOnce(&mut BufWriter<std::fs::File>) -> io::Result<usize>,
) -> Result<String, String> {
    let target =
        ex::parse_path_arg(args)?.ok_or_else(|| format!("Specify an output .{extension} path"))?;
    if !target
        .extension()
        .and_then(|part| part.to_str())
        .is_some_and(|part| part.eq_ignore_ascii_case(extension))
    {
        return Err(format!("Expected a .{extension} output path"));
    }
    let policy = ex::check_write_target_policy(
        app,
        &target,
        bang,
        &format!("{extension} write"),
        false,
        false,
    )?;
    let count = commit_file_atomically(&target, policy, |file| {
        let mut writer = BufWriter::new(file);
        let count = emit(&mut writer)?;
        writer.flush()?;
        Ok(count)
    })
    .map_err(|err| format!("Write failed: {err}"))?;
    Ok(format!(
        "Wrote {count} {extension} records to {}",
        target.display()
    ))
}

fn bed_write(app: &App, rows: &[u32], args: &str, bang: bool) -> Result<String, String> {
    write_native(app, args, "bed", bang, |out| {
        for line in app.table.meta_lines() {
            writeln!(out, "{line}")?;
        }
        let width = app.table.base_num_cols();
        let mut fields = Vec::new();
        let mut output_width = None;
        for &row in rows {
            app.table
                .base_row_prefix_into(row as usize, width, &mut fields);
            interval_for_fields(&fields, row).map_err(invalid_data)?;
            while fields.len() > 3 && fields.last().is_some_and(|field| field.is_empty()) {
                fields.pop();
            }
            if *output_width.get_or_insert(fields.len()) != fields.len() {
                return Err(invalid_data(format!(
                    "BED record {}: inconsistent field count",
                    u64::from(row) + 1
                )));
            }
            for (index, field) in fields.iter().enumerate() {
                if field
                    .bytes()
                    .any(|byte| matches!(byte, b'\t' | b'\r' | b'\n' | 0))
                {
                    return Err(invalid_data(format!(
                        "BED record {}: field contains a delimiter or control character",
                        u64::from(row) + 1
                    )));
                }
                if index > 0 {
                    out.write_all(b"\t")?;
                }
                out.write_all(field.as_bytes())?;
            }
            out.write_all(b"\n")?;
        }
        Ok(rows.len())
    })
}

fn mark_exact_native_export(app: &mut App, range: Option<ExportScope>, source_order: bool) {
    if matches!(range, None | Some(ExportScope::AllVisible))
        && app.table.extra_col_count() == 0
        && app
            .view()
            .col_order
            .iter()
            .copied()
            .eq(0..app.table.base_num_cols())
        && (!source_order || app.view().row_indices.is_sorted())
    {
        app.history.mark_export_saved();
    }
}

fn invalid_data(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

pub(super) fn bed(
    app: &mut App,
    args: &str,
    range: Option<ExportScope>,
    bang: bool,
) -> Result<(), String> {
    let (verb, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let rest = rest.trim();
    let bang = bang || verb == "write!";
    let verb = if verb == "write!" { "write" } else { verb };
    if verb.is_empty() {
        app.status_msg = Some(BED_HELP.into());
        return Ok(());
    }
    if app.table.bio_format() != BioFormat::Bed {
        return Err("Open a BED table first".into());
    }
    if bang && verb != "write" {
        return Err("Only the write command accepts !".into());
    }
    let rows = row_scope(app, range)?;
    let result = match (verb, rest) {
        ("len" | "length", "") if range.is_none() => bed_length(app)?,
        ("stats", "") => bed_stats(&app.table, rows)?,
        ("check", spec) => {
            let sizes = parse_genome(spec)?;
            let intervals = read_intervals(&app.table, rows)?;
            if let Some(sizes) = sizes.as_ref() {
                for (&row, interval) in rows.iter().zip(intervals) {
                    check_bounds(interval, row, sizes)?;
                }
            }
            format!("Checked {} BED records", rows.len())
        }
        ("merge", "") => {
            let (table, message) = bed_transform(app, rows, None)?;
            app.replace_genomic_table(table, "BED merge".into());
            message
        }
        ("extend", spec) => {
            let (padding, genome) = spec.split_once(char::is_whitespace).unwrap_or((spec, ""));
            let padding = decimal(padding)
                .ok_or_else(|| "Specify a non-negative extension in bp".to_string())?;
            let genome = parse_genome(genome.trim())?;
            let (table, message) = bed_transform(app, rows, Some((padding, genome)))?;
            app.replace_genomic_table(table, "BED extend".into());
            message
        }
        ("write", path) => {
            let message = bed_write(app, rows, path, bang)?;
            mark_exact_native_export(app, range, false);
            message
        }
        _ => return Err(BED_HELP.into()),
    };
    app.status_msg = Some(result);
    Ok(())
}

pub(super) const SAM_HELP: &str =
    "Usage: :sam flag mapped primary !duplicate | :sam stats | :sam write FILE.sam";

fn sam_flag_filter(app: &mut App, flags: &str) -> Result<String, String> {
    use crate::sam::{FLAGS, SECONDARY, SUPPLEMENTARY, UNMAPPED};

    let mut conditions = Vec::new();
    for word in flags.split_ascii_whitespace() {
        let (name, inverted) = word
            .strip_prefix('!')
            .map_or((word, false), |name| (name, true));
        let (mask, set) = match name {
            "mapped" => (UNMAPPED, false),
            "primary" => (SECONDARY | SUPPLEMENTARY, false),
            name => (
                FLAGS
                    .iter()
                    .find(|(label, _)| label == &name)
                    .map(|(_, mask)| *mask)
                    .ok_or_else(|| format!("Unknown SAM flag {name:?}"))?,
                true,
            ),
        };
        conditions.push((mask, set != inverted));
    }
    if conditions.is_empty() {
        return Err(SAM_HELP.into());
    }

    let matching: std::collections::BTreeSet<_> = (0..app.table.num_rows())
        .filter_map(|row| {
            let value = app.table.cell(row, 1);
            let flag = value.parse::<u16>().ok()?;
            conditions
                .iter()
                .all(|&(mask, set)| (flag & mask != 0) == set)
                .then(|| crate::expr::escape_filter_str(&value))
        })
        .collect();
    let expression = if matching.is_empty() {
        "$FLAG == -1".to_string()
    } else {
        let values = matching
            .into_iter()
            .map(|value| format!("\"{value}\""))
            .collect::<Vec<_>>();
        format!("$FLAG in [{}]", values.join(","))
    };
    app.apply_filter_expr(expression)?;
    Ok(format!(
        "SAM flags {flags} | {} records",
        app.view().row_indices.len()
    ))
}

fn sam_stats(table: &DataTable, rows: &[u32]) -> String {
    use crate::sam::{DUPLICATE, SECONDARY, SUPPLEMENTARY, UNMAPPED};

    let (mut mapped, mut primary, mut second, mut supp, mut dup, mut unknown) = (0, 0, 0, 0, 0, 0);
    for &row in rows {
        let flag = table
            .cell(row as usize, 1)
            .parse::<u16>()
            .expect("SAM flags are validated on load");
        mapped += usize::from(flag & UNMAPPED == 0);
        primary += usize::from(flag & (SECONDARY | SUPPLEMENTARY) == 0);
        second += usize::from(flag & SECONDARY != 0);
        supp += usize::from(flag & SUPPLEMENTARY != 0);
        dup += usize::from(flag & DUPLICATE != 0);
        unknown += usize::from(table.cell(row as usize, 4).parse::<u8>() == Ok(255));
    }
    format!(
        "SAM {} | mapped {mapped} | primary {primary} | secondary {second} | supp {supp} | dup {dup} | MAPQ n/a {unknown}",
        rows.len()
    )
}

fn sam_write(app: &App, rows: &[u32], args: &str, bang: bool) -> Result<String, String> {
    write_native(app, args, "sam", bang, |out| {
        for line in app.table.meta_lines() {
            writeln!(out, "{line}")?;
        }
        let mut source_order = rows.to_vec();
        source_order.sort_unstable();
        for row in source_order {
            let record = app.table.raw_arena_line(row as usize).ok_or_else(|| {
                invalid_data(format!(
                    "Missing original SAM record {}",
                    u64::from(row) + 1
                ))
            })?;
            writeln!(out, "{record}")?;
        }
        Ok(rows.len())
    })
}

pub(super) fn sam(
    app: &mut App,
    args: &str,
    range: Option<ExportScope>,
    bang: bool,
) -> Result<(), String> {
    let (verb, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let rest = rest.trim();
    let bang = bang || verb == "write!";
    let verb = if verb == "write!" { "write" } else { verb };
    if verb.is_empty() {
        app.status_msg = Some(SAM_HELP.into());
        return Ok(());
    }
    if app.table.bio_format() != BioFormat::Sam {
        return Err("Open a SAM table first. Convert BAM or CRAM with samtools view -h.".into());
    }
    if bang && verb != "write" {
        return Err("Only the write command accepts !".into());
    }
    let rows = row_scope(app, range)?;
    let result = match (verb, rest) {
        ("flag", flags) if range.is_none() => sam_flag_filter(app, flags)?,
        ("stats", "") => sam_stats(&app.table, rows),
        ("write", path) => {
            let message = sam_write(app, rows, path, bang)?;
            mark_exact_native_export(app, range, true);
            message
        }
        _ => return Err(SAM_HELP.into()),
    };
    app.status_msg = Some(result);
    Ok(())
}

/// Returns a replacement offset and VCF header-derived completion candidates.
pub(super) fn vcf_completions(
    app: &App,
    expression: &str,
) -> (usize, Vec<super::AutocompleteItem>) {
    let mut items = Vec::new();
    if let Some((before, sample_prefix)) = expression.rsplit_once("sample(\"")
        && !before.ends_with(|ch: char| ch.is_ascii_alphanumeric() || ch == '_')
        && !sample_prefix.contains('"')
        && let Ok(samples) = crate::vcf_filter::header_samples(&app.table)
    {
        for name in samples
            .into_iter()
            .filter(|name| name.starts_with(sample_prefix))
            .take(60)
        {
            let quoted = serde_json::to_string(name).expect("sample name is text");
            items.push(super::AutocompleteItem {
                phys_col: 0,
                insert_text: format!("{quoted}, "),
                display_label: name.to_owned(),
                sample_preview: "sample".into(),
            });
        }
        return (before.len() + "sample(".len(), items);
    }
    let start = expression
        .rfind(|ch: char| !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '/' | '.' | '-'))
        .map_or(0, |index| {
            index
                + expression[index..]
                    .chars()
                    .next()
                    .expect("character boundary")
                    .len_utf8()
        });
    let token = &expression[start..];
    let mut add = |name: &str, detail: String| {
        if name.starts_with(token) && items.len() < 60 {
            items.push(super::AutocompleteItem {
                phys_col: 0,
                insert_text: name.into(),
                display_label: name.into(),
                sample_preview: detail,
            });
        }
    };
    for name in [
        "CHROM",
        "POS",
        "ID",
        "REF",
        "ALT",
        "QUAL",
        "FILTER",
        "has_filter(",
        "is_na(",
        "any_sample(",
        "sample(\"",
    ] {
        add(name, String::new());
    }
    if let Some(dictionary) = app.table.vcf_header_dict() {
        for (namespace, tags) in [("INFO", &dictionary.info), ("FMT", &dictionary.format)] {
            let mut entries: Vec<_> = tags
                .iter()
                .filter(|(name, _)| format!("{namespace}/{name}").starts_with(token))
                .collect();
            entries.sort_unstable_by_key(|(name, _)| name.as_str());
            for (name, meta) in entries.into_iter().take(60) {
                add(
                    &format!("{namespace}/{name}"),
                    crate::sanitize_tty_text(&meta.short_annotation()),
                );
            }
        }
    }
    (start, items)
}

pub(super) const VCF_HELP: &str = "Usage: :vcf filter [EXPR] | :vcf write FILE.vcf";

fn vcf_write(app: &App, rows: &[u32], args: &str, bang: bool) -> Result<String, String> {
    let sample_count = crate::vcf_filter::header_samples(&app.table)?.len();
    let header = app.table.raw_vcf_header().expect("validated VCF header");
    write_native(app, args, "vcf", bang, |out| {
        writeln!(out, "{header}")?;
        let mut source_order = rows.to_vec();
        source_order.sort_unstable();
        for row in source_order {
            let record = app.table.raw_arena_line(row as usize).ok_or_else(|| {
                invalid_data(format!("VCF record {} has no unedited source row. Undo cell replacements or export TSV.", u64::from(row) + 1))
            })?;
            crate::vcf_filter::validate_source_record(record, sample_count).map_err(|error| {
                invalid_data(format!("VCF record {}: {error}", u64::from(row) + 1))
            })?;
            writeln!(out, "{record}")?;
        }
        Ok(rows.len())
    })
}

pub(super) fn vcf(
    app: &mut App,
    args: &str,
    range: Option<ExportScope>,
    bang: bool,
) -> Result<(), String> {
    let (verb, rest) = args.split_once(char::is_whitespace).unwrap_or((args, ""));
    let rest = rest.trim();
    if verb.is_empty() {
        app.status_msg = Some(VCF_HELP.into());
        return Ok(());
    }
    match verb {
        "filter" if !bang && range.is_none() => {
            crate::vcf_filter::header_samples(&app.table)?;
            let draft = crate::vcf_filter::rule_text(rest);
            if rest.is_empty() {
                app.open_filter_modal_insert(draft);
            } else {
                app.open_filter_modal(Some(draft));
            }
        }
        "write" | "write!" => {
            let rows = row_scope(app, range)?;
            let message = vcf_write(app, rows, rest, bang || verb == "write!")?;
            mark_exact_native_export(app, range, true);
            app.status_msg = Some(message);
        }
        _ => return Err(VCF_HELP.into()),
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::LoadOptions;
    use crate::tui::ex::execute_ex_command;

    fn app(data: &str, format: BioFormat) -> App {
        let table = DataTable::from_reader_with_format(
            data.as_bytes(),
            false,
            LoadOptions::default(),
            format,
        )
        .unwrap();
        App::new(table, None, None)
    }

    const VCF: &str = include_str!("../../tests/fixtures/vcf-filter.vcf");

    #[test]
    fn vcf_preview_apply_undo_and_replay_use_the_same_rule() {
        use crate::tui::Mode;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = app(VCF, BioFormat::Vcf);
        execute_ex_command(&mut app, "cut ID").unwrap();
        execute_ex_command(
            &mut app,
            "vcf filter any_sample(FMT/GT == \"alt\" && FMT/DP >= 10 && FMT/GQ >= 20)",
        )
        .unwrap();
        assert!(
            matches!(&app.mode, Mode::FilterModal(state) if state.preview_match_count == Some(1))
        );
        assert_eq!(app.view().row_indices.len(), 7);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal), "{:?}", app.mode);
        assert_eq!(app.view().row_indices.as_ref(), &[1]);
        let command = crate::cli::format_cli_command(Some("calls.vcf"), &app.table, app.view());
        assert!(command.contains("--vcf-filter 'any_sample("), "{command}");

        app.traverse_history(false);
        assert_eq!(app.view().row_indices.len(), 7);
        app.traverse_history(true);
        assert_eq!(app.view().row_indices.as_ref(), &[1]);
        execute_ex_command(&mut app, "vcf filter any_sample(FMT/UNKNOWN > 4)").unwrap();
        assert!(matches!(&app.mode, Mode::FilterModal(state) if state.syntax_status.is_err()));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.view().row_indices.as_ref(), &[1]);
        execute_ex_command(&mut app, "clear").unwrap();
        assert_eq!(app.view().row_indices.len(), 7);
    }

    #[test]
    fn vcf_header_completion_works_in_ex_and_filter_preview() {
        use crate::tui::Mode;
        use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

        let mut app = app(VCF, BioFormat::Vcf);
        let field = "vcf filter INFO/D";
        let palette = ex::build_ex_arg_palette(&app, field, field.len()).unwrap();
        assert!(
            palette
                .candidates
                .iter()
                .any(|candidate| candidate.full_input == "vcf filter INFO/DP")
        );
        let sample = "vcf filter sample(\"A";
        let palette = ex::build_ex_arg_palette(&app, sample, sample.len()).unwrap();
        assert!(
            palette
                .candidates
                .iter()
                .any(|candidate| candidate.full_input == "vcf filter sample(\"A\", ")
        );

        execute_ex_command(&mut app, "vcf filter").unwrap();
        for ch in "INFO/DP".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(
            matches!(&app.mode, Mode::FilterModal(state) if state.rules[0].expr == "vcf: INFO/DP")
        );
        for ch in " > 26".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.view().row_indices.as_ref(), &[1, 5]);
    }

    #[test]
    fn vcf_native_write_keeps_complete_header_and_source_records() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("reviewed.vcf");
        let report = dir.path().join("report.tsv");
        // Place a required field definition beyond the display metadata limit.
        let (first, rest) = VCF.split_once('\n').unwrap();
        let mut data = format!("{first}\n");
        for index in 0..50_001 {
            data.push_str(&format!("##fixture={index}\n"));
        }
        data.push_str(rest);
        let mut app = app(&data, BioFormat::Vcf);
        assert_eq!(app.table.meta_lines().len(), 50_000);
        app.apply_filter_expr(crate::vcf_filter::rule_text("INFO/DP >= 25"))
            .unwrap();
        execute_ex_command(&mut app, "sort POS:nr").unwrap();
        execute_ex_command(&mut app, "cut ID").unwrap();
        assert!(
            execute_ex_command(&mut app, &format!("w {}", path.display()))
                .unwrap_err()
                .contains("vcf write")
        );
        execute_ex_command(&mut app, &format!("vcf write {}", path.display())).unwrap();
        let header = data.split("chr1\t100\t").next().unwrap();
        let records: Vec<_> = data.lines().filter(|line| !line.starts_with('#')).collect();
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            format!("{header}{}\n{}\n{}\n", records[0], records[1], records[5])
        );
        execute_ex_command(&mut app, &format!("w {}", report.display())).unwrap();
        assert_eq!(
            std::fs::read_to_string(&report).unwrap(),
            "ID\nplaceholder\nsame-sample\ncross-sample\n"
        );

        app.apply_filter_expr(crate::vcf_filter::rule_text("POS > 500"))
            .unwrap();
        execute_ex_command(&mut app, &format!("vcf write! {}", path.display())).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), header);
    }

    #[test]
    fn vcf_native_write_rejects_edited_rows_without_replacing_the_destination() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.vcf");
        let path = dir.path().join("existing.vcf");
        std::fs::write(&source, VCF).unwrap();
        std::fs::write(&path, "existing").unwrap();
        let table = DataTable::from_path(&source, LoadOptions::default()).unwrap();
        let mut app = App::new(table, Some(source.clone()), None);
        assert!(
            execute_ex_command(&mut app, &format!("vcf write! {}", source.display()))
                .unwrap_err()
                .contains("in-place")
        );
        execute_ex_command(&mut app, "s/cross-sample/edited/").unwrap();
        assert!(
            execute_ex_command(&mut app, &format!("vcf write! {}", path.display()))
                .unwrap_err()
                .contains("unedited source")
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "existing");
        assert_eq!(std::fs::read_to_string(&source).unwrap(), VCF);
        let bad = VCF.replace("chr1\t101\t", "chr1\tnot-a-position\t");
        let mut malformed = self::app(&bad, BioFormat::Vcf);
        let error = execute_ex_command(&mut malformed, &format!("vcf write! {}", path.display()))
            .unwrap_err();
        assert!(
            error.contains("VCF record 2") && error.contains("invalid POS"),
            "{error}"
        );
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "existing");
    }

    #[test]
    fn bed_stats_lengths_and_transforms_are_undoable() {
        let mut app = app(
            "track name=original\nchr1\t175\t200\nchr1\t100\t150\nchr2\t5\t10\nchr1\t130\t175\n",
            BioFormat::Bed,
        );
        execute_ex_command(&mut app, "bed stats").unwrap();
        let status = app.status_msg.as_deref().unwrap();
        assert!(status.contains("sum 125 bp") && status.contains("union 105 bp"));
        execute_ex_command(&mut app, "bed len").unwrap();
        execute_ex_command(&mut app, "bed length").unwrap();
        assert_eq!(app.table.num_cols(), 4);
        assert_eq!(app.table.cell(1, 3), "50");

        execute_ex_command(&mut app, "bed merge").unwrap();
        assert_eq!(app.table.num_rows(), 2);
        assert_eq!(app.table.cell(0, 1), "100");
        assert_eq!(app.table.cell(0, 2), "200");
        assert!(!app.table.has_meta_lines());

        execute_ex_command(&mut app, "2bed extend 30").unwrap();
        assert_eq!(app.table.num_rows(), 1);
        assert_eq!(app.table.cell(0, 1), "0");
        assert_eq!(app.table.cell(0, 2), "40");
        assert!(
            app.status_msg
                .as_deref()
                .unwrap()
                .contains("ends unchecked")
        );

        app.traverse_history(false);
        assert_eq!(app.table.cell(0, 1), "100");
        app.traverse_history(false);
        assert_eq!(app.table.num_rows(), 4);
        assert_eq!(app.table.cell(1, 3), "50");
        assert!(app.table.has_meta_lines());
        app.traverse_history(true);
        app.traverse_history(true);
        assert_eq!(app.table.cell(0, 2), "40");
    }

    #[test]
    fn bed_reference_limits_and_native_write_are_atomic() {
        let dir = tempfile::tempdir().unwrap();
        let chrom_sizes = dir.path().join("chr sizes.fai");
        std::fs::write(&chrom_sizes, "chr1\t220\t0\t60\t61\n").unwrap();
        let mut app = app("chr1\t175\t200\ttarget\t0\t+\n", BioFormat::Bed);
        execute_ex_command(
            &mut app,
            &format!("bed extend 30 --genome \"{}\"", chrom_sizes.display()),
        )
        .unwrap();
        execute_ex_command(&mut app, "bed len").unwrap();
        execute_ex_command(&mut app, "cut name").unwrap();
        let output = dir.path().join("new.bed");
        assert!(
            execute_ex_command(&mut app, &format!("w {}", output.display()))
                .unwrap_err()
                .contains("bed write")
        );
        execute_ex_command(&mut app, &format!("bed write {}", output.display())).unwrap();
        assert_eq!(
            std::fs::read_to_string(&output).unwrap(),
            "chr1\t145\t220\ttarget\t0\t+\n"
        );
        assert!(execute_ex_command(&mut app, &format!("bed write {}", output.display())).is_err());
        std::fs::write(&chrom_sizes, "chrX\t220\n").unwrap();
        let result = execute_ex_command(
            &mut app,
            &format!("bed extend 30 --genome \"{}\"", chrom_sizes.display()),
        );
        assert!(result.unwrap_err().contains("unknown sequence"));
        assert_eq!(app.table.cell(0, 2), "220");

        let mut points = self::app("chr1\t5\t5\n", BioFormat::Bed);
        assert!(
            execute_ex_command(&mut points, "bed merge")
                .unwrap_err()
                .contains("zero length")
        );
        execute_ex_command(&mut points, "bed stats").unwrap();
        assert!(
            points
                .status_msg
                .as_deref()
                .unwrap()
                .contains("1 zero-length")
        );
    }

    #[test]
    fn failed_native_replacement_preserves_target_and_source() {
        let dir = tempfile::tempdir().unwrap();
        let source = dir.path().join("source.bed");
        let contents = "chr1\t1\t2\nchr1\t2\tnot-a-number\n";
        std::fs::write(&source, contents).unwrap();
        let table = DataTable::from_path(&source, LoadOptions::default()).unwrap();
        let mut app = App::new(table, Some(source.clone()), None);
        let target = dir.path().join("target.bed");
        std::fs::write(&target, "chrX\t1\t2\n").unwrap();

        let result = execute_ex_command(&mut app, &format!("bed write! {}", source.display()));
        assert!(result.unwrap_err().contains("in-place overwrite"));
        let result = execute_ex_command(&mut app, &format!("bed write! {}", target.display()));
        assert!(result.unwrap_err().contains("BED record 2"));
        assert_eq!(std::fs::read_to_string(&target).unwrap(), "chrX\t1\t2\n");
        assert_eq!(std::fs::read_to_string(&source).unwrap(), contents);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn sam_optional_fields_filtering_and_source_order_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let header = "@HD\tVN:1.6\tSO:coordinate\n@SQ\tSN:chr1\tLN:1000\n@RG\tID:readgroup\n";
        let first = "a\t0\tchr1\t10\t30\t1M\t*\t0\t0\tA\tI\tNM:i:2\tZZ:Z:x:y\tXY:B:i,1,2\n";
        let second = "b\t1024\tchr1\t20\t255\t1M\t*\t0\t0\tC\tI\n";
        let third = "c\t2048\tchr1\t30\t40\t1M\t*\t0\t0\tT\tI\n";
        let data = format!("{header}{first}{second}{third}");
        let loaded =
            DataTable::from_stdin_auto(data.as_bytes(), false, LoadOptions::default(), false)
                .unwrap();
        assert_eq!(loaded.bio_format(), BioFormat::Sam);
        assert_eq!(loaded.cell(0, 11), "NM:i:2\tZZ:Z:x:y\tXY:B:i,1,2");
        let mut app = App::new(loaded, None, None);
        execute_ex_command(&mut app, "sam stats").unwrap();
        assert!(app.status_msg.as_deref().unwrap().contains("MAPQ n/a 1"));
        execute_ex_command(&mut app, "unpack +tags:NM,ZZ,XY").unwrap();
        assert_eq!(app.table.cell(0, 12), "2");
        assert_eq!(app.table.cell(0, 13), "x:y");
        assert_eq!(app.table.cell(0, 14), "i,1,2");
        execute_ex_command(&mut app, "sam flag mapped primary !duplicate").unwrap();
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
        app.traverse_history(false);
        execute_ex_command(&mut app, "sort! POS:n").unwrap();
        assert_eq!(app.view().row_indices.as_ref(), &[2, 1, 0]);
        execute_ex_command(&mut app, "cut QNAME,NM,ZZ,XY").unwrap();
        let output = dir.path().join("out.sam");
        assert!(
            execute_ex_command(&mut app, &format!("w {}", output.display()))
                .unwrap_err()
                .contains("sam write")
        );
        execute_ex_command(&mut app, &format!("sam write {}", output.display())).unwrap();
        assert_eq!(std::fs::read_to_string(&output).unwrap(), data);
        let output = dir.path().join("summary.tsv");
        execute_ex_command(&mut app, &format!("w {}", output.display())).unwrap();
        assert!(
            std::fs::read_to_string(&output)
                .unwrap()
                .starts_with("QNAME\tNM\tZZ\tXY\n")
        );
    }
}
