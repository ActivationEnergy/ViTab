use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use crate::excel::SheetSelector;
use crate::expr::ColRef;
use crate::filetype::InputFormat;
use crate::ops::{
    CutItem, CutSpec, OpsError, PipelineOp, SortKey, TableView, apply_cut, invert_cut_spec, parse_cut_spec,
    parse_sort_spec,
};
use crate::table::{BioFormat, DataTable, LoadOptions, TABULAR_PROBE_BYTES, detect_bio_format, detect_delimiter, gff_headers};
use crate::writer::PrettyStyle;

const CLI_FLAGS: &[&str] = &[
    "--addcol",
    "--dedup",
    "--group",
    "--crosstab",
    "--cut",
    "--clean",
    "--filter",
    "--vcf-filter",
    "-F",
    "--sort",
    "--head",
    "--tail",
    "-T",
    "--transpose",
    "--unpack",
    "-d",
    "--delimiter",
    "-D",
    "--out-delimiter",
    "--filetype",
    "--header",
    "-H",
    "--no-header",
    "--no-quote",
    "--quote",
    "-o",
    "--output",
    "-p",
    "--pretty",
    "--style",
    "--tui",
    "--no-tui",
    "--theme",
    "--sheet",
    "--pick-sheet",
    "--list-sheets",
    "--max-bytes",
    "--completions",
    "-h",
    "--help",
    "-V",
    "--version",
];

/// Terminal color theme preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ThemeMode {
    #[default]
    Auto,
    Light,
    Dark,
    Mono,
}

/// Target shell for completion script generation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShellKind {
    Zsh,
    Bash,
    Fish,
}

/// Errors returned while parsing CLI arguments.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CliError {
    #[error("help requested")]
    Help,
    #[error("version requested")]
    Version,
    #[error("missing value for option '{0}'")]
    MissingValue(String),
    #[error("invalid value '{value}' for option '{flag}': {detail}")]
    InvalidValue {
        flag: String,
        value: String,
        detail: String,
    },
    #[error("unknown option '{0}'")]
    UnknownOption(String),
    #[error("unknown option '{flag}' — did you mean '{suggestion}'?")]
    UnknownOptionWithHint { flag: String, suggestion: String },
    #[error("unexpected positional argument '{0}' (only one input file is accepted)")]
    UnexpectedArgument(String),
    #[error("{0}")]
    Ops(#[from] OpsError),
}

/// Parsed command-line arguments and ordered pipeline operations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CliArgs {
    pub file: Option<PathBuf>,
    pub input_format: InputFormat,
    pub delimiter: Option<u8>,
    pub out_delimiter: Option<u8>,
    pub has_header: bool,
    pub explicit_header: Option<bool>,
    pub no_quote: bool,
    pub quote: u8,
    pub explicit_quote: Option<Option<u8>>,
    pub output: Option<PathBuf>,
    pub pretty: Option<PrettyStyle>,
    pub force_tui: bool,
    pub no_tui: bool,
    pub theme: ThemeMode,
    pub sheet: Option<SheetSelector>,
    pub pick_sheet: bool,
    pub list_sheets: bool,
    pub max_bytes: Option<usize>,
    pub completions: Option<ShellKind>,
    pub complete_query: Option<(usize, Vec<String>)>,
    pub ops: Vec<PipelineOp>,
}

impl Default for CliArgs {
    fn default() -> Self {
        Self {
            file: None,
            input_format: InputFormat::Auto,
            delimiter: None,
            out_delimiter: None,
            has_header: true,
            explicit_header: None,
            no_quote: false,
            quote: b'"',
            explicit_quote: None,
            output: None,
            pretty: None,
            force_tui: false,
            no_tui: false,
            theme: ThemeMode::Auto,
            sheet: None,
            pick_sheet: false,
            list_sheets: false,
            max_bytes: None,
            completions: None,
            complete_query: None,
            ops: Vec::new(),
        }
    }
}

/// Returns human-readable CLI usage text for `--help`.
pub fn usage_text() -> &'static str {
    "\
vitab - Vim-native interactive & headless TSV/CSV table explorer

USAGE:
  vitab [GLOBAL_OPTIONS] [FILE|-] [ORDERED_OPS...]
  vitab DIRECTORY|ARCHIVE.zip   Browse files interactively (/ find, Enter open, h parent)
  vitdiff [OPTIONS] BASE COMPARISON
  vitab --diff [OPTIONS] BASE COMPARISON (see vitab --diff --help)
  vitab --completions <zsh|bash|fish>

GLOBAL OPTIONS:
  -d, --delimiter <DELIM>      Input delimiter (default: auto, then file suffix; presets: tab, comma, semicolon, pipe, space)
  -D, --out-delimiter <DELIM>  Output delimiter (default: inferred from -o or input delimiter; presets: tab, comma, semicolon, pipe, space)
      --filetype <TYPE>        Input filetype override: auto (default), sam, tsv, csv
      --header                 First row is header (default)
  -H, --no-header              Treat first row as data (in ViTab; note: in samtools view, -h includes SAM headers)
      --no-quote               Disable CSV quote handling
      --quote <CHAR>           Quote character (default: '\"')
  -o, --output <FILE>          Write result to FILE (.gz auto-compressed, .xlsx supported) and exit
  -p, --pretty                 Pretty-print aligned table to stdout (or -o <FILE>) and exit
      --style <STYLE>          Pretty table style: rounded (default), plain, ascii, markdown
      --tui                    Force interactive TUI (even when reading from stdin)
      --no-tui                 Force headless delimited output to stdout
      --theme <MODE>           TUI color theme: auto (default), light, dark, or mono (or VITAB_THEME)
      --sheet <NAME|INDEX|?>   Select Excel worksheet by name, 1-based index, or '?' to pick
      --pick-sheet             Open interactive Excel sheet picker on startup
      --list-sheets            List Excel worksheet names and exit
      --max-bytes <SIZE>       Text input/decompression limit (default: 4G; or VITAB_MAX_BYTES).
                              Excel rejects an explicit finite limit.
      --completions <SHELL>    Print shell completion script (zsh, bash, fish)
  -h, --help                   Print help
  -V, --version                Print version

ORDERED PIPELINE OPS (executed strictly left-to-right):
      --addcol <SPEC>          Append a new column (e.g. 'label = upper(trim($status))')
      --dedup <KEYS>           Keep the first visible row per key (e.g. group,sample)
      --group <SPEC>           Summarize groups (e.g. 'group,batch score:mean,score:median')
      --crosstab <SPEC>        Cross-tabulate rows by category (e.g. 'group status')
      --cut [-v|--complement] [-f] <SPEC>
                               Select/reorder/exclude columns (e.g. 10,1,2-4,maf or -pos,-gene)
      --clean                  Hide all-empty/NA columns (reports hidden columns to stderr)
  -F, --filter <EXPR>          Filter rows using expression (e.g. '$maf > 0.05 && $gene in @list.txt:$1')
      --vcf-filter <EXPR>      Filter VCF records with typed INFO and sample predicates
      --sort <SPEC>            Sort rows (e.g. --sort -k1,1 -k4,4nr or --sort 'maf:nr,pos:n')
      --head <N>               Keep first N rows
      --tail <N>               Keep last N rows
  -T, --transpose              Transpose rows and columns
      --unpack [-s <PK>] <SPEC>
                               Unpack keys (e.g. +attributes:gene, -s ,: +Dbxref:GeneID, or :ID,Name)
                               Use '+attributes:*' to keep the source and expand all keys in visible rows

INPUT FORMATS:
  TSV, CSV, custom-delimited text, .gz/.bgz/.zst/.bz2 and single-stream .xz (auto-decompressed),
  SAM (headed or high-confidence headless stdin, or --filetype sam), GFF/GFF3/GTF, VCF,
  BED/narrowPeak/broadPeak/bedGraph, and Excel (.xlsx, .xlsm, .xls, .xlsb, .ods)

EXAMPLES:
  vitab data.tsv
  vitab data.csv --head 20 --cut id,name
  vitab data.tsv --filter '$score > 10' --sort score:nr
  samtools view reads.bam | vitab --filetype sam --cut QNAME,FLAG,MAPQ --no-tui
  samtools view -h reads.bam | vitab --tui

OUTPUT FORMATS:
  Delimited text (TSV/CSV/custom -D), .gz (auto-compressed), pretty/Markdown (-p/--style),
  and Excel (.xlsx via -o <file.xlsx>; .xlsm/.xls/.xlsb/.ods and .zst/.bz2/.xz are read-only)
"
}

/// Parses `argv`-style tokens left-to-right, preserving pipeline operator order.
pub fn parse_args<I: IntoIterator<Item = String>>(args: I) -> Result<CliArgs, CliError> {
    let mut iter = args.into_iter();
    let _program = iter.next();
    let tokens: Vec<String> = iter.collect();

    let mut out = CliArgs::default();
    let mut pretty_requested = false;
    let mut style_override: Option<PrettyStyle> = None;
    let mut format_seen = false;

    if tokens.first().map(String::as_str) == Some("__complete") {
        let idx_str = tokens
            .get(1)
            .ok_or_else(|| CliError::MissingValue("__complete".into()))?;
        let index = idx_str.parse::<usize>().map_err(|_| CliError::InvalidValue {
            flag: "__complete".into(),
            value: idx_str.clone(),
            detail: "expected non-negative word index".into(),
        })?;
        let words_start = if tokens.get(2).map(String::as_str) == Some("--") {
            3
        } else {
            2
        };
        let words = tokens[words_start.min(tokens.len())..].to_vec();
        out.complete_query = Some((index, words));
        return Ok(out);
    }

    let mut i = 0;
    while i < tokens.len() {
        let tok = tokens[i].as_str();
        match tok {
            "-h" | "--help" => return Err(CliError::Help),
            "-V" | "--version" => return Err(CliError::Version),
            "--" => {
                i += 1;
                while i < tokens.len() {
                    assign_file(&mut out.file, &tokens[i])?;
                    i += 1;
                }
                break;
            }
            "--header" => {
                out.has_header = true;
                out.explicit_header = Some(true);
            }
            "-H" | "--no-header" => {
                out.has_header = false;
                out.explicit_header = Some(false);
            }
            "--no-quote" => {
                out.no_quote = true;
                out.explicit_quote = Some(None);
            }
            "--quote" => {
                let val = take_next(&tokens, &mut i, "--quote")?;
                out.no_quote = false;
                out.quote = parse_single_byte("--quote", val)?;
                out.explicit_quote = Some(Some(out.quote));
            }
            "--filetype" => {
                let val = take_next(&tokens, &mut i, "--filetype")?;
                if format_seen {
                    return Err(CliError::InvalidValue {
                        flag: "--filetype".to_string(),
                        value: val.to_string(),
                        detail: "cannot be specified more than once".to_string(),
                    });
                }
                out.input_format = InputFormat::parse(val).map_err(|detail| CliError::InvalidValue {
                    flag: "--filetype".to_string(),
                    value: val.to_string(),
                    detail,
                })?;
                format_seen = true;
            }
            "--diff" => {
                if format_seen {
                    return Err(CliError::InvalidValue {
                        flag: "--filetype".to_string(),
                        value: out.input_format.as_str().to_string(),
                        detail: "cannot be combined with --diff".to_string(),
                    });
                }
                return Err(CliError::UnknownOption(tok.to_string()));
            }
            "-d" | "--delimiter" => {
                let val = take_next(&tokens, &mut i, tok)?;
                out.delimiter = Some(parse_delimiter(tok, val)?);
            }
            "-D" | "--out-delimiter" => {
                let val = take_next(&tokens, &mut i, tok)?;
                let delim = parse_delimiter(tok, val)?;
                if delim == b'"' {
                    return Err(CliError::InvalidValue {
                        flag: tok.to_string(),
                        value: val.to_string(),
                        detail: "output delimiter cannot be '\"' (collides with RFC-4180 quoting)"
                            .to_string(),
                    });
                }
                out.out_delimiter = Some(delim);
            }
            "-o" | "--output" => {
                let val = take_next(&tokens, &mut i, tok)?;
                let head = val.split_once('=').map_or(val, |(f, _)| f);
                if val == "--" || CLI_FLAGS.contains(&head) {
                    return Err(CliError::InvalidValue {
                        flag: tok.to_string(),
                        value: val.to_string(),
                        detail: format!(
                            "looks like an option rather than a file path (use './{val}' or '--output={val}' for a literal filename)"
                        ),
                    });
                }
                out.output = Some(PathBuf::from(val));
            }
            "-p" | "--pretty" => pretty_requested = true,
            "--style" => {
                let val = take_next(&tokens, &mut i, "--style")?;
                style_override = Some(parse_pretty_style("--style", val)?);
            }
            "--tui" => {
                out.force_tui = true;
                out.no_tui = false;
            }
            "--no-tui" => {
                out.no_tui = true;
                out.force_tui = false;
            }
            "--theme" => {
                let val = take_next(&tokens, &mut i, "--theme")?;
                out.theme = parse_theme_mode("--theme", val)?;
            }
            "--sheet" => {
                let val = take_next(&tokens, &mut i, "--sheet")?;
                apply_sheet_arg(&mut out, "--sheet", val)?;
            }
            "--pick-sheet" => out.pick_sheet = true,
            "--list-sheets" => out.list_sheets = true,
            "--max-bytes" => {
                let val = take_next(&tokens, &mut i, "--max-bytes")?;
                let bytes = crate::compress::parse_byte_size(val).map_err(|detail| {
                    CliError::InvalidValue {
                        flag: "--max-bytes".into(),
                        value: val.into(),
                        detail,
                    }
                })?;
                out.max_bytes = Some(bytes);
            }
            "--completions" => {
                let val = take_next(&tokens, &mut i, "--completions")?;
                out.completions = Some(parse_shell_kind("--completions", val)?);
            }
            "--cut" => {
                let (spec_str, complement) = consume_cut_spec(&tokens, &mut i)?;
                let mut spec = parse_cut_spec(spec_str)?;
                if complement {
                    spec = invert_cut_spec(spec);
                }
                out.ops.push(PipelineOp::Cut(spec));
            }
            "-F" | "--filter" | "--vcf-filter" => {
                let expr = take_next(&tokens, &mut i, tok)?;
                let expression = if tok == "--vcf-filter" {
                    crate::vcf_filter::rule_text(expr)
                } else {
                    expr.to_string()
                };
                out.ops.push(PipelineOp::Filter(expression));
            }
            "--sort" => {
                let sort_tokens = consume_sort_tokens(&tokens, &mut i)?;
                out.ops.push(PipelineOp::Sort(parse_sort_spec(&sort_tokens)?));
            }
            "--head" => {
                let val = take_next(&tokens, &mut i, "--head")?;
                out.ops.push(PipelineOp::Head(parse_usize("--head", val)?));
            }
            "--tail" => {
                let val = take_next(&tokens, &mut i, "--tail")?;
                out.ops.push(PipelineOp::Tail(parse_usize("--tail", val)?));
            }
            "-T" | "--transpose" => out.ops.push(PipelineOp::Transpose),
            "--clean" => out.ops.push(PipelineOp::Clean),
            _ if let Some(kind) = tok.strip_prefix("--")
                .and_then(|s| crate::analysis::Operation::from_name(s.split('=').next()?)) =>
            {
                let spec = match tok.split_once('=') {
                    Some((_, value)) => value,
                    None => take_next(&tokens, &mut i, tok)?,
                };
                out.ops.push(PipelineOp::Analysis(kind, spec.to_string()));
            }
            "--unpack" => {
                let mut sep: Option<(u8, u8)> = None;
                let mut next = take_next(&tokens, &mut i, "--unpack")?;
                if matches!(next, "-s" | "--sep") {
                    let raw_sep = take_next(&tokens, &mut i, next)?;
                    sep = Some(crate::kv::parse_unpack_sep(raw_sep).map_err(|detail| {
                        CliError::InvalidValue {
                            flag: next.to_string(),
                            value: raw_sep.to_string(),
                            detail,
                        }
                    })?);
                    next = take_next(&tokens, &mut i, "--unpack")?;
                } else if let Some(raw_sep) = next.strip_prefix("--sep=") {
                    sep = Some(crate::kv::parse_unpack_sep(raw_sep).map_err(|detail| {
                        CliError::InvalidValue {
                            flag: "--sep".to_string(),
                            value: raw_sep.to_string(),
                            detail,
                        }
                    })?);
                    next = take_next(&tokens, &mut i, "--unpack")?;
                } else if let Some(raw_sep) = next.strip_prefix("-s")
                    && !raw_sep.is_empty()
                {
                    sep = Some(crate::kv::parse_unpack_sep(raw_sep).map_err(|detail| {
                        CliError::InvalidValue {
                            flag: "-s".to_string(),
                            value: raw_sep.to_string(),
                            detail,
                        }
                    })?);
                    next = take_next(&tokens, &mut i, "--unpack")?;
                }
                out.ops.push(parse_unpack_spec_with_sep("--unpack", next, sep)?);
            }
            "-" => assign_file(&mut out.file, tok)?,
            _ if tok.starts_with("--delimiter=") => {
                out.delimiter = Some(parse_delimiter("--delimiter", &tok["--delimiter=".len()..])?);
            }
            _ if tok.starts_with("--out-delimiter=") => {
                let raw = &tok["--out-delimiter=".len()..];
                let delim = parse_delimiter("--out-delimiter", raw)?;
                if delim == b'"' {
                    return Err(CliError::InvalidValue {
                        flag: "--out-delimiter".to_string(),
                        value: raw.to_string(),
                        detail: "output delimiter cannot be '\"' (collides with RFC-4180 quoting)"
                            .to_string(),
                    });
                }
                out.out_delimiter = Some(delim);
            }
            _ if tok.starts_with("--quote=") => {
                out.no_quote = false;
                out.quote = parse_single_byte("--quote", &tok["--quote=".len()..])?;
                out.explicit_quote = Some(Some(out.quote));
            }
            _ if tok.starts_with("--filetype=") => {
                let raw = &tok["--filetype=".len()..];
                if format_seen {
                    return Err(CliError::InvalidValue {
                        flag: "--filetype".to_string(),
                        value: raw.to_string(),
                        detail: "cannot be specified more than once".to_string(),
                    });
                }
                out.input_format =
                    InputFormat::parse(raw).map_err(|detail| CliError::InvalidValue {
                        flag: "--filetype".to_string(),
                        value: raw.to_string(),
                        detail,
                    })?;
                format_seen = true;
            }
            _ if tok.starts_with("--output=") => {
                out.output = Some(PathBuf::from(&tok["--output=".len()..]));
            }
            _ if tok.starts_with("--style=") => {
                style_override = Some(parse_pretty_style("--style", &tok["--style=".len()..])?);
            }
            _ if tok.starts_with("--sheet=") => {
                apply_sheet_arg(&mut out, "--sheet", &tok["--sheet=".len()..])?;
            }
            _ if tok.starts_with("--theme=") => {
                out.theme = parse_theme_mode("--theme", &tok["--theme=".len()..])?;
            }
            _ if tok.starts_with("--max-bytes=") => {
                let raw = &tok["--max-bytes=".len()..];
                let bytes = crate::compress::parse_byte_size(raw).map_err(|detail| {
                    CliError::InvalidValue {
                        flag: "--max-bytes".into(),
                        value: raw.into(),
                        detail,
                    }
                })?;
                out.max_bytes = Some(bytes);
            }
            _ if tok.starts_with("--completions=") => {
                out.completions = Some(parse_shell_kind(
                    "--completions",
                    &tok["--completions=".len()..],
                )?);
            }
            _ if tok.starts_with("--cut=") => {
                let raw = &tok["--cut=".len()..];
                let spec_str = strip_inline_cut_f(raw);
                out.ops.push(PipelineOp::Cut(parse_cut_spec(spec_str)?));
            }
            _ if tok.starts_with("--vcf-filter=") => {
                out.ops.push(PipelineOp::Filter(crate::vcf_filter::rule_text(
                    &tok["--vcf-filter=".len()..],
                )));
            }
            _ if tok.starts_with("--filter=") => {
                out.ops
                    .push(PipelineOp::Filter(tok["--filter=".len()..].to_string()));
            }
            _ if tok.starts_with("--sort=") => {
                let raw = tok["--sort=".len()..].to_string();
                out.ops.push(PipelineOp::Sort(parse_sort_spec(&[raw])?));
            }
            _ if tok.starts_with("--head=") => {
                out.ops
                    .push(PipelineOp::Head(parse_usize("--head", &tok["--head=".len()..])?));
            }
            _ if tok.starts_with("--tail=") => {
                out.ops
                    .push(PipelineOp::Tail(parse_usize("--tail", &tok["--tail=".len()..])?));
            }
            _ if tok.starts_with("--unpack=") => {
                let raw = &tok["--unpack=".len()..];
                out.ops.push(parse_unpack_spec("--unpack", raw)?);
            }
            _ if tok.starts_with('-')
                && !tok.starts_with("--")
                && tok.len() > 2
                && CLI_FLAGS.contains(
                    &format!(
                        "-{}",
                        tok.split_once('=').map_or(tok, |(f, _)| f).to_ascii_lowercase()
                    )
                    .as_str(),
                ) =>
            {
                let head = tok.split_once('=').map_or(tok, |(f, _)| f);
                let suggestion = format!("-{}", head.to_ascii_lowercase());
                return Err(CliError::UnknownOptionWithHint {
                    flag: tok.to_string(),
                    suggestion,
                });
            }
            _ if tok.starts_with("-d") && tok.len() > 2 => {
                out.delimiter = Some(parse_delimiter("-d", &tok[2..])?);
            }
            _ if tok.starts_with("-D") && tok.len() > 2 => {
                let raw = &tok[2..];
                let delim = parse_delimiter("-D", raw)?;
                if delim == b'"' {
                    return Err(CliError::InvalidValue {
                        flag: "-D".to_string(),
                        value: raw.to_string(),
                        detail: "output delimiter cannot be '\"' (collides with RFC-4180 quoting)"
                            .to_string(),
                    });
                }
                out.out_delimiter = Some(delim);
            }
            _ if tok.starts_with("-o") && tok.len() > 2 => {
                out.output = Some(PathBuf::from(&tok[2..]));
            }
            _ if tok.starts_with("-F") && tok.len() > 2 => {
                out.ops.push(PipelineOp::Filter(tok[2..].to_string()));
            }
            _ if tok.starts_with('-') => {
                let head = tok.split_once('=').map_or(tok, |(f, _)| f);
                if let Some(suggestion) = crate::did_you_mean(head, CLI_FLAGS.iter().copied()) {
                    return Err(CliError::UnknownOptionWithHint {
                        flag: tok.to_string(),
                        suggestion,
                    });
                }
                return Err(CliError::UnknownOption(tok.to_string()));
            }
            _ => assign_file(&mut out.file, tok)?,
        }
        i += 1;
    }

    if pretty_requested || style_override.is_some() {
        out.pretty = Some(style_override.unwrap_or(PrettyStyle::Rounded));
    }

    match out.input_format {
        InputFormat::Auto => {}
        InputFormat::Sam => {
            if let Some(d) = out.delimiter
                && d != b'\t'
            {
                return Err(CliError::InvalidValue {
                    flag: "--filetype".to_string(),
                    value: "sam".to_string(),
                    detail: "SAM requires tab delimiter (omit -d or use -d tab)".to_string(),
                });
            }
            if let Some(Some(_)) = out.explicit_quote {
                return Err(CliError::InvalidValue {
                    flag: "--filetype".to_string(),
                    value: "sam".to_string(),
                    detail: "SAM does not use CSV quoting (omit --quote or use --no-quote)"
                        .to_string(),
                });
            }
            if out.explicit_header.is_some() {
                return Err(CliError::InvalidValue {
                    flag: "--filetype".to_string(),
                    value: "sam".to_string(),
                    detail: "SAM manages optional @ headers and standard columns automatically; do not combine with --header or -H"
                        .to_string(),
                });
            }
        }
        InputFormat::Tsv => {
            if let Some(d) = out.delimiter
                && d != b'\t'
            {
                return Err(CliError::InvalidValue {
                    flag: "--filetype".to_string(),
                    value: "tsv".to_string(),
                    detail: "TSV requires tab delimiter (omit -d or use -d tab)".to_string(),
                });
            }
        }
        InputFormat::Csv => {
            if let Some(d) = out.delimiter
                && d != b','
            {
                return Err(CliError::InvalidValue {
                    flag: "--filetype".to_string(),
                    value: "csv".to_string(),
                    detail: "CSV requires comma delimiter (omit -d or use -d comma)".to_string(),
                });
            }
        }
    }

    Ok(out)
}

fn assign_file(slot: &mut Option<PathBuf>, tok: &str) -> Result<(), CliError> {
    if slot.is_some() {
        return Err(CliError::UnexpectedArgument(tok.to_string()));
    }
    *slot = Some(PathBuf::from(tok));
    Ok(())
}

fn take_next<'a>(tokens: &'a [String], i: &mut usize, flag: &str) -> Result<&'a str, CliError> {
    let next_idx = *i + 1;
    let val = tokens
        .get(next_idx)
        .ok_or_else(|| CliError::MissingValue(flag.to_string()))?;
    *i = next_idx;
    Ok(val.as_str())
}

fn strip_inline_cut_f(tok: &str) -> &str {
    if let Some(rest) = tok.strip_prefix("-f")
        && !rest.is_empty()
        && (rest.as_bytes()[0].is_ascii_digit() || rest.starts_with('$') || rest.starts_with('-'))
    {
        return rest;
    }
    tok
}

fn consume_cut_spec<'a>(
    tokens: &'a [String],
    i: &mut usize,
) -> Result<(&'a str, bool), CliError> {
    let mut complement = false;
    let mut saw_f = false;
    let mut next = take_next(tokens, i, "--cut")?;
    if matches!(next, "-v" | "--complement") {
        complement = true;
        next = take_next(tokens, i, "--cut -v")?;
    }
    if next == "-f" {
        saw_f = true;
        next = take_next(tokens, i, "--cut -f")?;
        if !complement && matches!(next, "-v" | "--complement") {
            complement = true;
            next = take_next(tokens, i, "--cut -f -v")?;
        }
    }
    let spec = if saw_f {
        next
    } else {
        strip_inline_cut_f(next)
    };
    Ok((spec, complement))
}

fn consume_sort_tokens(tokens: &[String], i: &mut usize) -> Result<Vec<String>, CliError> {
    let mut sort_tokens = Vec::new();
    while let Some(next) = tokens.get(*i + 1) {
        if next == "-k" {
            *i += 1;
            sort_tokens.push("-k".to_string());
            let key = take_next(tokens, i, "-k")?;
            sort_tokens.push(key.to_string());
        } else if next.starts_with("-k") && next.len() > 2 {
            *i += 1;
            sort_tokens.push(next.clone());
        } else {
            break;
        }
    }

    if sort_tokens.is_empty() {
        let spec = take_next(tokens, i, "--sort")?;
        if spec.starts_with('-') {
            return Err(CliError::MissingValue("--sort".into()));
        }
        sort_tokens.push(spec.to_string());
    }

    Ok(sort_tokens)
}

pub(crate) fn parse_delimiter(flag: &str, raw: &str) -> Result<u8, CliError> {
    if matches!(raw, "\\t" | "\t") {
        return Ok(b'\t');
    }
    match raw.to_ascii_lowercase().as_str() {
        "tab" => Ok(b'\t'),
        "comma" => Ok(b','),
        "semicolon" => Ok(b';'),
        "pipe" => Ok(b'|'),
        "space" => Ok(b' '),
        _ => parse_single_byte(flag, raw).map_err(|_| CliError::InvalidValue {
            flag: flag.to_string(),
            value: raw.to_string(),
            detail: "expected a single non-newline ASCII character or preset (tab, comma, semicolon, pipe, space)".to_string(),
        }),
    }
}

fn parse_single_byte(flag: &str, raw: &str) -> Result<u8, CliError> {
    let bytes = raw.as_bytes();
    if bytes.len() != 1 || matches!(bytes[0], b'\n' | b'\r') {
        return Err(CliError::InvalidValue {
            flag: flag.to_string(),
            value: raw.to_string(),
            detail: "expected a single non-newline ASCII character".to_string(),
        });
    }
    Ok(bytes[0])
}

fn parse_pretty_style(flag: &str, raw: &str) -> Result<PrettyStyle, CliError> {
    match raw.to_ascii_lowercase().as_str() {
        "rounded" => Ok(PrettyStyle::Rounded),
        "plain" => Ok(PrettyStyle::Plain),
        "ascii" => Ok(PrettyStyle::Ascii),
        "markdown" | "md" => Ok(PrettyStyle::Markdown),
        _ => Err(CliError::InvalidValue {
            flag: flag.to_string(),
            value: raw.to_string(),
            detail: "expected one of: rounded, plain, ascii, markdown".to_string(),
        }),
    }
}

fn parse_theme_mode(flag: &str, raw: &str) -> Result<ThemeMode, CliError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(ThemeMode::Auto),
        "light" => Ok(ThemeMode::Light),
        "dark" => Ok(ThemeMode::Dark),
        "mono" => Ok(ThemeMode::Mono),
        _ => Err(CliError::InvalidValue {
            flag: flag.to_string(),
            value: raw.to_string(),
            detail: "expected auto, light, dark, or mono".to_string(),
        }),
    }
}

fn parse_shell_kind(flag: &str, raw: &str) -> Result<ShellKind, CliError> {
    match raw.to_ascii_lowercase().as_str() {
        "zsh" => Ok(ShellKind::Zsh),
        "bash" => Ok(ShellKind::Bash),
        "fish" => Ok(ShellKind::Fish),
        _ => Err(CliError::InvalidValue {
            flag: flag.to_string(),
            value: raw.to_string(),
            detail: "expected one of: zsh, bash, fish".to_string(),
        }),
    }
}

fn parse_usize(flag: &str, raw: &str) -> Result<usize, CliError> {
    raw.parse::<usize>().map_err(|_| CliError::InvalidValue {
        flag: flag.to_string(),
        value: raw.to_string(),
        detail: "expected non-negative integer".to_string(),
    })
}

fn apply_sheet_arg(out: &mut CliArgs, flag: &str, raw: &str) -> Result<(), CliError> {
    if raw.is_empty() {
        return Err(CliError::InvalidValue {
            flag: flag.to_string(),
            value: raw.to_string(),
            detail: "sheet name or 1-based index cannot be empty".to_string(),
        });
    }
    if raw == "?" {
        out.pick_sheet = true;
        out.sheet = None;
        return Ok(());
    }
    // Concrete sheet selection overrides any earlier `--pick-sheet` / `--sheet ?` (B3).
    out.pick_sheet = false;
    if raw.bytes().all(|b| b.is_ascii_digit()) {
        if raw == "0" {
            return Err(CliError::InvalidValue {
                flag: flag.to_string(),
                value: raw.to_string(),
                detail: "sheet index must be 1-based (>= 1)".to_string(),
            });
        }
        // Leading-zero names (e.g. "001") or >usize::MAX 31-digit names select by literal sheet name;
        // positive canonical integers select by 1-based index (with exact-name fallback in excel.rs).
        if !raw.starts_with('0')
            && let Ok(idx) = raw.parse::<usize>()
        {
            out.sheet = Some(SheetSelector::Index(idx));
        } else {
            out.sheet = Some(SheetSelector::Name(raw.to_string()));
        }
    } else {
        out.sheet = Some(SheetSelector::Name(raw.to_string()));
    }
    Ok(())
}

fn unescape_braced_col_name(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(next) = chars.next()
        {
            if matches!(next, '}' | '\\') {
                out.push(next);
            } else {
                out.push('\\');
                out.push(next);
            }
        } else {
            out.push(ch);
        }
    }
    out
}

fn find_unescaped_brace_close(s: &str) -> Option<usize> {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == b'}' {
            return Some(i);
        }
        i += 1;
    }
    None
}

fn parse_unpack_spec(flag: &str, raw: &str) -> Result<PipelineOp, CliError> {
    parse_unpack_spec_with_sep(flag, raw, None)
}

fn parse_unpack_spec_with_sep(
    flag: &str,
    raw: &str,
    sep: Option<(u8, u8)>,
) -> Result<PipelineOp, CliError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CliError::InvalidValue {
            flag: flag.to_string(),
            value: raw.to_string(),
            detail: "unpack specification cannot be empty".to_string(),
        });
    }

    let (keep, spec) = match trimmed.strip_prefix('+') {
        Some(s) => (true, s.trim_start()),
        None => (false, trimmed),
    };
    if spec.is_empty() {
        return Err(CliError::InvalidValue {
            flag: flag.to_string(),
            value: raw.to_string(),
            detail: "unpack specification cannot be empty".to_string(),
        });
    }

    let (col, keys_part) = if let Some(after_brace_open) = spec.strip_prefix("${") {
        let Some(close_rel) = find_unescaped_brace_close(after_brace_open) else {
            return Err(CliError::InvalidValue {
                flag: flag.to_string(),
                value: raw.to_string(),
                detail: "unclosed '${...}' column reference".to_string(),
            });
        };
        let raw_inner = &after_brace_open[..close_rel];
        let col_name = unescape_braced_col_name(raw_inner);
        if col_name.is_empty() {
            return Err(CliError::InvalidValue {
                flag: flag.to_string(),
                value: raw.to_string(),
                detail: "empty column reference '${}'".to_string(),
            });
        }
        let rest = after_brace_open[close_rel + 1..].trim();
        let keys_part = if rest.is_empty() {
            None
        } else if let Some(k) = rest.strip_prefix(':') {
            Some(k.trim())
        } else {
            return Err(CliError::InvalidValue {
                flag: flag.to_string(),
                value: raw.to_string(),
                detail: format!("unexpected trailing text '{rest}' after '${{{raw_inner}}}'"),
            });
        };
        (Some(ColRef::Name(col_name)), keys_part)
    } else {
        let (col_part, keys_part) = match spec.split_once(':') {
            Some((c, k)) => (c.trim(), Some(k.trim())),
            None => (spec, None),
        };

        let col = if col_part.is_empty() || col_part == "$NF" {
            Some(ColRef::Last)
        } else {
            let stripped = col_part.strip_prefix('$').unwrap_or(col_part);
            if stripped.is_empty() {
                return Err(CliError::InvalidValue {
                    flag: flag.to_string(),
                    value: raw.to_string(),
                    detail: "empty column reference '$'".to_string(),
                });
            }
            if stripped.bytes().all(|b| b.is_ascii_digit()) {
                let idx = stripped.parse::<usize>().map_err(|_| CliError::InvalidValue {
                    flag: flag.to_string(),
                    value: raw.to_string(),
                    detail: format!("invalid column index '{col_part}'"),
                })?;
                if idx == 0 {
                    return Err(CliError::InvalidValue {
                        flag: flag.to_string(),
                        value: raw.to_string(),
                        detail: "column index must be 1-based (>= 1)".to_string(),
                    });
                }
                Some(ColRef::Index(idx))
            } else {
                Some(ColRef::Name(stripped.to_string()))
            }
        };
        (col, keys_part)
    };

    let keys = match keys_part {
        None => None,
        Some(ks) => crate::kv::parse_unpack_keys(ks).map_err(|detail| CliError::InvalidValue {
            flag: flag.to_string(),
            value: raw.to_string(),
            detail: detail.to_string(),
        })?,
    };

    Ok(PipelineOp::Unpack {
        col,
        keys,
        keep,
        sep,
    })
}

/// Formats an equivalent shell-escaped `vitab ...` command for the active `table` and `view`.
pub fn format_cli_command(file: Option<&str>, table: &DataTable, view: &TableView) -> String {
    format_cli_command_with_opts(file, None, table, view)
}

/// Formats an equivalent shell-escaped `vitab ...` command, including original input `load_opts`.
pub fn format_cli_command_with_opts(
    file: Option<&str>,
    load_opts: Option<LoadOptions>,
    table: &DataTable,
    view: &TableView,
) -> String {
    format_cli_command_full(file, load_opts, None, table, view)
}

/// Formats an equivalent shell-escaped `vitab ...` command, including optional input `load_opts`
/// and Excel `sheet` selection.
pub fn format_cli_command_full(
    file: Option<&str>,
    load_opts: Option<LoadOptions>,
    sheet: Option<&str>,
    table: &DataTable,
    view: &TableView,
) -> String {
    format_cli_command_full_with_explicit(file, load_opts, false, sheet, table, view)
}

/// Formats an equivalent shell-escaped `vitab ...` command, preserving explicit stdin delimiters
/// (e.g. `-d '\t'` so replay does not trigger stdin auto-detection; F07) and `./`-prefixing
/// leading-dash relative filenames (F09).
pub fn format_cli_command_full_with_explicit(
    file: Option<&str>,
    load_opts: Option<LoadOptions>,
    explicit_delimiter: bool,
    sheet: Option<&str>,
    table: &DataTable,
    view: &TableView,
) -> String {
    format_cli_command_full_with_format(file, load_opts, explicit_delimiter, None, sheet, table, view)
}

/// Formats an equivalent shell-escaped `vitab ...` command, optionally emitting `--filetype <fmt>`
/// and suppressing conflicting plain-text flags when `--filetype sam` is active.
pub fn format_cli_command_full_with_format(
    file: Option<&str>,
    load_opts: Option<LoadOptions>,
    explicit_delimiter: bool,
    emit_format: Option<InputFormat>,
    sheet: Option<&str>,
    table: &DataTable,
    view: &TableView,
) -> String {
    let mut parts = Vec::new();
    parts.push("vitab".to_string());
    let file_arg = match file {
        None | Some("-") => "-".to_string(),
        Some(p) if p.starts_with('-') => shell_quote_arg(&format!("./{p}")),
        Some(p) => shell_quote_arg(p),
    };
    parts.push(file_arg);

    if let Some(sheet_name) = sheet
        && !sheet_name.is_empty()
    {
        parts.push(format!("--sheet {}", shell_quote_arg(sheet_name)));
    }

    let active_format = emit_format.filter(|f| f.is_explicit());
    if let Some(fmt) = active_format {
        parts.push(format!("--filetype {}", fmt.as_str()));
    }

    if let Some(opts) = load_opts {
        match active_format {
            Some(InputFormat::Sam) => {
                // SAM fixes tab delimiter, no CSV quotes, and standard SAM columns/headers;
                // never emit conflicting -H, --quote, --no-quote, or -d flags.
            }
            Some(InputFormat::Tsv) => {
                if !opts.has_header {
                    parts.push("-H".to_string());
                }
                match opts.quote {
                    None => parts.push("--no-quote".to_string()),
                    Some(q) if q != b'"' => {
                        let s = String::from(q as char);
                        parts.push(format!("--quote {}", shell_quote_arg(&s)));
                    }
                    Some(_) => {}
                }
            }
            Some(InputFormat::Csv) => {
                if !opts.has_header {
                    parts.push("-H".to_string());
                }
                match opts.quote {
                    None => parts.push("--no-quote".to_string()),
                    Some(q) if q != b'"' => {
                        let s = String::from(q as char);
                        parts.push(format!("--quote {}", shell_quote_arg(&s)));
                    }
                    Some(_) => {}
                }
            }
            None | Some(InputFormat::Auto) => {
                let is_stdin_input = matches!(file, None | Some("-"));
                let default_delim = if is_stdin_input {
                    b'\t'
                } else {
                    detect_delimiter(Path::new(file.unwrap_or("")))
                };
                if !opts.has_header {
                    parts.push("-H".to_string());
                }
                if opts.delimiter != default_delim || explicit_delimiter {
                    parts.push(format!("-d {}", format_delim_arg(opts.delimiter)));
                }
                match opts.quote {
                    None => parts.push("--no-quote".to_string()),
                    Some(q) if q != b'"' => {
                        let s = String::from(q as char);
                        parts.push(format!("--quote {}", shell_quote_arg(&s)));
                    }
                    Some(_) => {}
                }
            }
        }
    }

    for op in &view.cli_prefix_ops {
        parts.push(crate::ops::format_pipeline_op(op));
    }

    let expected_col_order = compute_expected_col_order(table, view);
    let pre_cut_sort_spec = if view.col_order != expected_col_order {
        view.sort_spec
            .as_deref()
            .filter(|keys| !keys.is_empty())
            .and_then(|keys| {
                let has_hidden_unsafe_name = keys.iter().any(|k| {
                    matches!(&k.col, ColRef::Name(n) if !is_safe_sort_col_name(n)
                        && table
                            .resolve_col_by_name(n, &view.col_order)
                            .is_some_and(|phys| !view.col_order.contains(&phys)))
                });
                if !has_hidden_unsafe_name {
                    return None;
                }
                let mut remapped = Vec::with_capacity(keys.len());
                for k in keys {
                    let phys = match &k.col {
                        ColRef::WholeRow | ColRef::RowText => {
                            remapped.push(k.clone());
                            continue;
                        }
                        ColRef::Index(i) => *view.col_order.get(i.checked_sub(1)?)?,
                        ColRef::Last => *view.col_order.last()?,
                        ColRef::Name(n) => table.resolve_col_by_name(n, &view.col_order)?,
                    };
                    let exp_pos = expected_col_order.iter().position(|&c| c == phys)?;
                    remapped.push(SortKey {
                        col: ColRef::Index(exp_pos + 1),
                        numeric: k.numeric,
                        reverse: k.reverse,
                    });
                }
                Some(format_sort_keys(&remapped, table, &expected_col_order))
            })
    } else {
        None
    };

    if let Some(ref sort_spec) = pre_cut_sort_spec {
        parts.push(format!("--sort {}", shell_quote_arg(sort_spec)));
    }

    if view.col_order != expected_col_order && !view.col_order.is_empty() {
        let cut_spec = format_col_order_as_cut_spec(table, &view.col_order, &expected_col_order);
        if !cut_spec.is_empty() {
            parts.push(format!("--cut -f {}", shell_quote_arg(&cut_spec)));
        }
    }

    for rule in view.filter_rules.iter().filter(|r| r.enabled) {
        parts.push(crate::ops::format_filter_option(&rule.expr));
    }

    if pre_cut_sort_spec.is_none()
        && let Some(keys) = &view.sort_spec
        && !keys.is_empty()
    {
        let sort_spec = format_sort_keys(keys, table, &view.col_order);
        parts.push(format!("--sort {}", shell_quote_arg(&sort_spec)));
    }

    if view.transposed {
        parts.push("-T".to_string());
    }

    parts.join(" ")
}

pub(crate) fn compute_expected_col_order(table: &DataTable, view: &TableView) -> Vec<usize> {
    if let Some(ref order) = view.prefix_col_order {
        return order.clone();
    }
    let start_idx = view
        .cli_prefix_ops
        .iter()
        .rposition(|op| matches!(op, PipelineOp::Transpose))
        .map_or(0, |pos| pos + 1);
    let mut col_order: Vec<usize> = (0..table.base_num_cols()).collect();
    for op in &view.cli_prefix_ops[start_idx..] {
        if let PipelineOp::Cut(spec) = op
            && let Ok(next_order) = apply_cut(spec, table, &col_order)
        {
            col_order = next_order;
        }
    }
    col_order
}

#[cfg(test)]
fn unquote_simple_shell_arg(raw: &str) -> Option<String> {
    if !raw.starts_with('\'') {
        return Some(raw.to_string());
    }
    let inner = raw.strip_prefix('\'')?.strip_suffix('\'')?;
    Some(inner.replace("'\"'\"'", "'"))
}

pub(crate) fn format_col_order_as_cut_spec(
    table: &DataTable,
    col_order: &[usize],
    expected_col_order: &[usize],
) -> String {
    crate::ops::format_cut_spec(&col_order_as_cut_spec(table, col_order, expected_col_order))
}

pub(crate) fn col_order_as_cut_spec(
    table: &DataTable,
    col_order: &[usize],
    expected_col_order: &[usize],
) -> CutSpec {
    let mut name_counts: HashMap<&str, usize> = HashMap::new();
    for c in 0..table.num_cols() {
        if let Some(h) = table.col_name(c) {
            *name_counts.entry(h).or_insert(0) += 1;
        }
    }

    let mut items = Vec::with_capacity(col_order.len());
    for &phys in col_order {
        if let Some(name) = table.col_name(phys)
            && name_counts.get(name).copied() == Some(1)
            && is_safe_cut_col_name(name)
        {
            items.push(CutItem::Name(name.to_string()));
        } else if let Some(pos) = expected_col_order.iter().position(|&c| c == phys) {
            items.push(CutItem::Index(pos + 1));
        } else {
            items.push(CutItem::Index(phys + 1));
        }
    }
    CutSpec::Select(items)
}

fn is_safe_cut_col_name(name: &str) -> bool {
    if name.is_empty()
        || name.starts_with('-')
        || name.starts_with('$')
        || name.bytes().all(|b| b.is_ascii_digit())
        || name.contains(',')
        || name.chars().any(char::is_whitespace)
    {
        return false;
    }
    if let Some((a, b)) = name.split_once('-')
        && !a.is_empty()
        && a.bytes().all(|ch| ch.is_ascii_digit())
        && (b.is_empty() || b.bytes().all(|ch| ch.is_ascii_digit()))
    {
        return false;
    }
    true
}

fn is_safe_sort_col_name(name: &str) -> bool {
    !name.is_empty()
        && name.trim() == name
        && !name.bytes().all(|b| b.is_ascii_digit())
        && !name.starts_with('-')
        && !name.starts_with('$')
        && !name.contains([':', ','])
}

pub(crate) fn format_sort_keys(keys: &[SortKey], table: &DataTable, col_order: &[usize]) -> String {
    let mut out = String::new();
    for (idx, key) in keys.iter().enumerate() {
        if idx > 0 {
            out.push(',');
        }
        match &key.col {
            ColRef::WholeRow => out.push_str("$0"),
            ColRef::RowText => out.push_str("$*"),
            ColRef::Index(i) => {
                let _ = write!(out, "{i}");
            }
            ColRef::Last => out.push_str("$NF"),
            ColRef::Name(name) => {
                if is_safe_sort_col_name(name) {
                    out.push_str(name);
                } else if let Some(phys) = table.resolve_col_by_name(name, col_order)
                    && let Some(vis_pos) = col_order.iter().position(|&p| p == phys)
                {
                    let _ = write!(out, "{}", vis_pos + 1);
                } else {
                    // A fixed step may already have hidden the column, leaving no visible index.
                    let escaped = name.replace('\\', "\\\\").replace('}', "\\}");
                    let _ = write!(out, "${{{escaped}}}");
                }
            }
        }
        if key.numeric || key.reverse {
            out.push(':');
            if key.numeric {
                out.push('n');
            }
            if key.reverse {
                out.push('r');
            }
        }
    }
    out
}

fn format_delim_arg(delim: u8) -> String {
    if delim == b'\t' {
        shell_quote_arg("\\t")
    } else {
        let s = String::from(delim as char);
        shell_quote_arg(&s)
    }
}

pub(crate) use crate::shell_quote_arg;

/// Returns the static shell completion script for `shell`.
pub fn completion_script(shell: ShellKind) -> &'static str {
    match shell {
        ShellKind::Zsh => {
            r#"#compdef vitab vitdiff vitabdiff

_vitab() {
    local -a completions
    local idx=$((CURRENT - 1))
    local line
    while IFS= read -r line; do
        [[ -n "$line" ]] && completions+=("$line")
    done < <(command vitab __complete "$idx" -- "${words[@]}" 2>/dev/null)

    if (( ${#completions[@]} > 0 )); then
        compadd -Q -U -a completions
    else
        _files
    fi
}

compdef _vitab vitab vitdiff vitabdiff
"#
        }
        ShellKind::Bash => {
            r#"_vitab_completions() {
    local cur="${COMP_WORDS[COMP_CWORD]}"
    local line
    COMPREPLY=()
    while IFS= read -r line; do
        [[ -n "$line" ]] && COMPREPLY+=("$line")
    done < <(command vitab __complete "$COMP_CWORD" -- "${COMP_WORDS[@]}" 2>/dev/null)

    if [[ "$cur" == *:* && "$COMP_WORDBREAKS" == *:* ]]; then
        local colon_prefix="${cur%"${cur##*:}"}"
        local i
        for i in "${!COMPREPLY[@]}"; do
            COMPREPLY[$i]="${COMPREPLY[$i]#"$colon_prefix"}"
            # The wildcard suffix was quoted before readline split off the colon.
            if [[ "$cur" == : && "${COMPREPLY[$i]}" == "':*'" ]]; then
                COMPREPLY[$i]="'*'"
            fi
        done
    fi
}

complete -o default -F _vitab_completions vitab vitdiff vitabdiff
"#
        }
        ShellKind::Fish => {
            r#"function __vitab_complete
    set -l tokens (commandline -opc)
    set -l cur (commandline -ct)
    set -l idx (count $tokens)
    set -l words $tokens $cur
    if __vitab_diff_value
        # Fish quotes candidates on insertion. Pass the decoded argument.
        command vitab __complete $idx -- $words 2>/dev/null | while read -l candidate
            string unescape --style=script -- "$candidate"
        end
    else if string match -q -- '*:' "$cur"
        command vitab __complete $idx -- $words 2>/dev/null | while read -l candidate
            if string match -q -- "*:\\*'" "$candidate"
                string unescape --style=script -- "$candidate"
            else
                echo "$candidate"
            end
        end
    else
        command vitab __complete $idx -- $words 2>/dev/null
    end
end

complete -c vitab -a "(__vitab_complete)"
complete -c vitdiff -a "(__vitab_complete)"
complete -c vitabdiff -a "(__vitab_complete)"
function __vitab_diff_value
    set -l args (commandline -opc)
    if contains -- -- $args
        return 1
    end
    if test "$args[2]" = --diff; or string match -qr '(^|/)(vitdiff|vitabdiff)$' -- "$args[1]"
        contains -- "$args[-1]" --columns --key -d --delimiter
        return
    end
    return 1
end
complete -c vitab -c vitdiff -c vitabdiff -f -n __vitab_diff_value
"#
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CompleteMode {
    Style,
    Theme,
    Format,
    Completions,
    Delimiter,
    Quote,
    HeadTail,
    Sheet,
    Filter,
    Cut,
    Sort,
    Unpack,
    Flag,
    FileOrValue,
}

fn matches_prefix_ci(candidate: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    candidate.starts_with(query) || candidate.to_lowercase().starts_with(&query.to_lowercase())
}

fn is_colon_join_boundary(idx: usize, words: &[String]) -> bool {
    if idx == 0 {
        return true;
    }
    let Some(w) = words.get(idx).map(String::as_str) else {
        return true;
    };
    let head = w.split_once('=').map_or(w, |(f, _)| f);
    if w == "="
        || matches!(
            head,
            "--" | "-k" | "-f" | "-v" | "--complement" | "-s" | "--sep"
        )
        || CLI_FLAGS.contains(&head)
    {
        return true;
    }
    if w.starts_with("-s")
        && w.len() > 2
        && words.get(idx - 1).map(String::as_str) == Some("--unpack")
    {
        return true;
    }
    if idx >= 2
        && matches!(words.get(idx - 1).map(String::as_str), Some("-s" | "--sep"))
        && words.get(idx - 2).map(String::as_str) == Some("--unpack")
    {
        return true;
    }
    idx >= 3
        && words.get(idx - 1).map(String::as_str) == Some("=")
        && words.get(idx - 2).map(String::as_str) == Some("--sep")
        && words.get(idx - 3).map(String::as_str) == Some("--unpack")
}

/// Returns `true` if `words[idx]` is a trailing `:` or `=` of a preceding `--unpack`
/// separator value split by Bash `COMP_WORDBREAKS` (e.g. `["-s", ",", ":"]`, `["-s", ",", "="]`,
/// or `["--sep=,", ":"]`).
fn is_sep_value_break(idx: usize, words: &[String]) -> bool {
    if !matches!(words.get(idx).map(String::as_str), Some(":" | "=")) {
        return false;
    }
    let is_single_pair_sep = |raw: &str| -> bool {
        let s = strip_matching_shell_quotes(raw);
        s.len() == 1 || matches!(s, "\\t" | "\\s" | "\\\\")
    };
    if idx >= 2
        && matches!(words[idx - 2].as_str(), "-s" | "--sep")
        && is_single_pair_sep(&words[idx - 1])
    {
        return true;
    }
    if idx >= 3
        && words[idx - 2] == "="
        && words[idx - 3] == "--sep"
        && is_single_pair_sep(&words[idx - 1])
    {
        return true;
    }
    if idx >= 1 {
        let prev = words[idx - 1].as_str();
        if let Some(rest) = prev.strip_prefix("--sep=")
            && is_single_pair_sep(rest)
        {
            return true;
        }
        if let Some(rest) = prev.strip_prefix("-s")
            && !rest.is_empty()
            && is_single_pair_sep(rest)
        {
            return true;
        }
    }
    false
}

/// Rejoins adjacent Bash `COMP_WORDBREAKS` colon-split tokens (e.g. `["maf", ":", "n"]` ->
/// `("maf:n", "maf:", Some("--sort"), ...)`), returning
/// `(effective_cur, strip_prefix, token_start, prev, prev2)` so Bash receives only the suffix
/// replacing `COMP_WORDS[COMP_CWORD]`.
fn rejoin_bash_colon_token(
    index: usize,
    words: &[String],
) -> (String, String, usize, Option<&str>, Option<&str>) {
    let raw_cur = words.get(index).map(String::as_str).unwrap_or("");
    let mut start = index.min(words.len());
    // Walk backwards across `[..., part, ":", cur]` or `[..., ":", cur]` chains, never crossing
    // option flags, `"="`, `"--"`, `-s <p>:` separator tokens, or `argv[0]`.
    while start > 1 {
        let p = words[start - 1].as_str();
        if p == ":" && !is_sep_value_break(start - 1, words) {
            // Consume the `:` token first; then consume its left-hand segment ONLY if not a boundary.
            start -= 1;
            if start > 1
                && !is_colon_join_boundary(start - 1, words)
                && !is_sep_value_break(start - 1, words)
            {
                start -= 1;
            }
        } else if start < words.len()
            && words[start] == ":"
            && !is_colon_join_boundary(start - 1, words)
            && !is_sep_value_break(start - 1, words)
        {
            start -= 1;
        } else {
            break;
        }
    }

    let end_exclusive = index.min(words.len());
    let mut prefix_joined = String::new();
    for w in &words[start..end_exclusive] {
        prefix_joined.push_str(w);
    }
    let full_cur = format!("{prefix_joined}{raw_cur}");
    let prev = start.checked_sub(1).and_then(|i| words.get(i)).map(String::as_str);
    let prev2 = start.checked_sub(2).and_then(|i| words.get(i)).map(String::as_str);
    (full_cur, prefix_joined, start, prev, prev2)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UnpackCompleteCtx {
    /// Completing `-s` / `--sep=` modifier immediately after `--unpack`.
    ModifierFlag,
    /// Completing the `<pair><kv>` delimiter value for `--unpack -s` / `--sep`.
    SepValue,
    /// Completing the `<spec>` argument (with optional explicit `-s` / `--sep` delimiter).
    Spec { explicit_sep: Option<(u8, u8)> },
}

fn inspect_unpack_context(
    start: usize,
    words: &[String],
    cur: &str,
) -> Option<UnpackCompleteCtx> {
    if cur.starts_with("--unpack=") {
        return Some(UnpackCompleteCtx::Spec { explicit_sep: None });
    }
    let w = |offset_back: usize| -> Option<&str> {
        start
            .checked_sub(offset_back)
            .and_then(|i| words.get(i))
            .map(String::as_str)
    };

    // Directly after `--unpack` (or Bash `--unpack =`).
    let directly_after_unpack =
        w(1) == Some("--unpack") || (w(1) == Some("=") && w(2) == Some("--unpack"));
    if directly_after_unpack {
        if cur.starts_with("--sep=") || (cur.starts_with("-s") && cur.len() > 2) {
            return Some(UnpackCompleteCtx::SepValue);
        }
        if cur.starts_with('-') {
            return Some(UnpackCompleteCtx::ModifierFlag);
        }
        return Some(UnpackCompleteCtx::Spec { explicit_sep: None });
    }

    // Completing the value of `--unpack -s <TAB>` or `--unpack --sep <TAB>` or `--unpack --sep = <TAB>`.
    if (matches!(w(1), Some("-s" | "--sep")) && w(2) == Some("--unpack"))
        || (w(1) == Some("=") && w(2) == Some("--sep") && w(3) == Some("--unpack"))
    {
        return Some(UnpackCompleteCtx::SepValue);
    }

    // In Bash, typing `--unpack -s ,=<TAB>` splits `cur` onto `"="`; treat as SepValue, not Spec.
    if cur == "="
        && ((matches!(w(2), Some("-s" | "--sep")) && w(3) == Some("--unpack"))
            || (w(2) == Some("=") && w(3) == Some("--sep") && w(4) == Some("--unpack"))
            || (w(2) == Some("--unpack")
                && w(1).is_some_and(|p| p.starts_with("--sep=") || (p.starts_with("-s") && p.len() > 2))))
    {
        return Some(UnpackCompleteCtx::SepValue);
    }

    // Completing `<SPEC>` right after `--unpack -s <SEP>` / `--unpack --sep <SEP>` / `--unpack --sep=<SEP>`,
    // including Bash `COMP_WORDBREAKS` splits on `:` or `=` (e.g. `",", ":"` or `",", "="`).
    let raw_sep: Option<String> = if matches!(w(2), Some("-s" | "--sep")) && w(3) == Some("--unpack")
    {
        w(1).map(|s| strip_matching_shell_quotes(s).to_string())
    } else if let Some(brk) = w(1)
        && matches!(brk, ":" | "=")
        && matches!(w(3), Some("-s" | "--sep"))
        && w(4) == Some("--unpack")
    {
        w(2).map(|p| format!("{}{brk}", strip_matching_shell_quotes(p)))
    } else if w(2) == Some("=") && w(3) == Some("--sep") && w(4) == Some("--unpack") {
        w(1).map(|s| strip_matching_shell_quotes(s).to_string())
    } else if let Some(brk) = w(1)
        && matches!(brk, ":" | "=")
        && w(3) == Some("=")
        && w(4) == Some("--sep")
        && w(5) == Some("--unpack")
    {
        w(2).map(|p| format!("{}{brk}", strip_matching_shell_quotes(p)))
    } else if w(2) == Some("--unpack")
        && let Some(prev) = w(1)
        && (prev.starts_with("--sep=") || (prev.starts_with("-s") && prev.len() > 2))
    {
        let rest = prev
            .strip_prefix("--sep=")
            .or_else(|| prev.strip_prefix("-s"))
            .unwrap_or("");
        Some(strip_matching_shell_quotes(rest).to_string())
    } else if let Some(brk) = w(1)
        && matches!(brk, ":" | "=")
        && w(3) == Some("--unpack")
        && let Some(prev) = w(2)
        && (prev.starts_with("--sep=") || (prev.starts_with("-s") && prev.len() > 2))
    {
        let rest = prev
            .strip_prefix("--sep=")
            .or_else(|| prev.strip_prefix("-s"))
            .unwrap_or("");
        Some(format!("{}{brk}", strip_matching_shell_quotes(rest)))
    } else {
        None
    };

    raw_sep.map(|sep_str| UnpackCompleteCtx::Spec {
        explicit_sep: crate::kv::parse_unpack_sep(&sep_str).ok(),
    })
}

/// Use only the base input for key suggestions. The comparison path may follow it.
fn complete_comparison(args: &[String], query: &str) -> Vec<String> {
    let mut peek = vec!["vitab".to_owned()];
    let mut base = None;
    let mut waiting = None;
    for arg in args {
        if let Some(flag) = waiting.take() {
            if flag != "--columns" && flag != "--key" {
                peek.push(arg.clone());
            }
            continue;
        }
        match arg.as_str() {
            "--columns" | "--key" => waiting = Some(arg.as_str()),
            "-d" | "--delimiter" => {
                waiting = Some(arg.as_str());
                peek.push(arg.clone());
            }
            "-H" | "--no-header" | "--header" | "--no-quote" => peek.push(arg.clone()),
            path if !path.starts_with('-') && base.is_none() => base = Some(arg),
            _ => {}
        }
    }
    let options: &[&str] = match waiting {
        Some("--columns") => &["name", "position"],
        Some("--key") => {
            let Some(path) = base else { return Vec::new() };
            peek.push(path.clone());
            let Some(opts) = peek_input_file_and_opts(peek.len(), &peek) else {
                return Vec::new();
            };
            let headers = peek_input_columns(&opts);
            let mut seen = std::collections::HashMap::new();
            for name in &headers {
                *seen.entry(name).or_insert(0) += 1;
            }
            let mut keys = Vec::new();
            for (index, name) in headers.iter().enumerate() {
                if opts.has_header
                    && !name.is_empty()
                    && seen[name] == 1
                    && name.starts_with(query)
                    && !name
                        .strip_prefix('$')
                        .is_some_and(|n| n.parse::<usize>().is_ok())
                {
                    keys.push(name.clone());
                }
                let pos = format!("{}{}", '$', index + 1);
                if pos.starts_with(query) {
                    keys.push(pos);
                }
            }
            return harden_file_derived_completions(keys, query, true, false);
        }
        Some(_) => &["tab", "comma", "semicolon", "pipe", "space"],
        None if query.starts_with('-') => &[
            "--key",
            "--columns",
            "--header",
            "--no-header",
            "--no-quote",
            "--delimiter",
            "-H",
            "-d",
            "-o",
            "-O",
            "--tui",
            "--no-tui",
            "--help",
            "--version",
        ],
        None => return Vec::new(),
    };
    options
        .iter()
        .filter(|v| v.starts_with(query))
        .map(|s| s.to_string())
        .collect()
}

/// Return dynamic completion candidates for the word at the cursor.
pub fn dynamic_complete(index: usize, words: &[String]) -> Vec<String> {
    if index == 0 || words.is_empty() {
        return Vec::new();
    }
    // After `--`, all remaining tokens are positional filenames — fall back to shell file completion.
    let end = index.min(words.len());
    if end > 1 && words[1..end].iter().any(|w| w == "--") {
        return Vec::new();
    }

    let invocation = Path::new(&words[0]).file_name().and_then(|s| s.to_str());
    let standalone = matches!(invocation, Some("vitdiff" | "vitabdiff"));
    if standalone || (index > 1 && words.get(1).is_some_and(|w| w == "--diff")) {
        let start = if standalone { 1 } else { 2 };
        return complete_comparison(
            &words[start..end],
            words.get(index).map_or("", String::as_str),
        );
    }

    let (full_cur, colon_strip_prefix, token_start, prev, prev2) =
        rejoin_bash_colon_token(index, words);
    // Handle Bash `COMP_CWORD` sitting right on `=` in `vitab --style=<Tab>` (`cur == "="`).
    // Because `=` is in Bash's `COMP_WORDBREAKS`, readline replaces *after* `=`, so emit the
    // bare value without a leading `=` (avoiding `--style==rounded`).
    let cur_str: &str = if full_cur == "=" && prev.is_some_and(|p| p.starts_with("--")) {
        ""
    } else {
        full_cur.as_str()
    };

    if let Some(unpack_ctx) = inspect_unpack_context(token_start, words, cur_str) {
        let is_file_derived = matches!(unpack_ctx, UnpackCompleteCtx::Spec { .. });
        let raw_out = match unpack_ctx {
            UnpackCompleteCtx::ModifierFlag => ["-s", "--sep="]
                .into_iter()
                .filter(|f| f.starts_with(cur_str))
                .map(String::from)
                .collect(),
            UnpackCompleteCtx::SepValue => {
                let (out_prefix, prefix) = if let Some(rest) = cur_str.strip_prefix("--sep=") {
                    ("--sep=", rest)
                } else if let Some(rest) = cur_str.strip_prefix("-s")
                    && !rest.is_empty()
                    && !matches!(prev, Some("-s" | "--sep"))
                {
                    ("-s", rest)
                } else {
                    ("", cur_str)
                };
                // Quote shell metacharacters (`;`, `|`, `&`) so Tab never inserts a command separator.
                [",:", ",=", "';:'", "'|='", "'|:'", "'&='", "/="]
                    .into_iter()
                    .filter(|s| {
                        prefix.is_empty()
                            || s.starts_with(prefix)
                            || strip_matching_shell_quotes(s).starts_with(prefix)
                    })
                    .map(|s| format!("{out_prefix}{s}"))
                    .collect()
            }
            UnpackCompleteCtx::Spec { explicit_sep } => {
                let headers = peek_headers_from_words(index, words);
                complete_unpack_cli(index, words, cur_str, &headers, explicit_sep)
            }
        };
        // Bash replaces just the suffix after a word break. Quote the replacement
        // after splitting so a quoted wildcard cannot hide the prefix to remove.
        let replacements = if colon_strip_prefix.is_empty() {
            raw_out
        } else {
            raw_out
                .into_iter()
                .filter_map(|c| c.strip_prefix(&colon_strip_prefix).map(String::from))
                .collect()
        };
        return if is_file_derived {
            let current_word = words.get(index).map_or("", String::as_str);
            harden_file_derived_completions(replacements, current_word, false, false)
        } else {
            replacements
        };
    }

    let mode = detect_complete_mode(cur_str, prev, prev2);
    let raw_out: Vec<String> = match mode {
        CompleteMode::Style => {
            let prefix = cur_str.strip_prefix("--style=").unwrap_or(cur_str);
            let out_prefix = if cur_str.starts_with("--style=") {
                "--style="
            } else {
                ""
            };
            ["rounded", "plain", "ascii", "markdown"]
                .into_iter()
                .filter(|s| matches_prefix_ci(s, prefix))
                .map(|s| format!("{out_prefix}{s}"))
                .collect()
        }
        CompleteMode::Theme => {
            let prefix = cur_str.strip_prefix("--theme=").unwrap_or(cur_str);
            let out_prefix = if cur_str.starts_with("--theme=") {
                "--theme="
            } else {
                ""
            };
            ["auto", "light", "dark", "mono"]
                .into_iter()
                .filter(|s| matches_prefix_ci(s, prefix))
                .map(|s| format!("{out_prefix}{s}"))
                .collect()
        }
        CompleteMode::Completions => {
            let prefix = cur_str.strip_prefix("--completions=").unwrap_or(cur_str);
            let out_prefix = if cur_str.starts_with("--completions=") {
                "--completions="
            } else {
                ""
            };
            ["zsh", "bash", "fish"]
                .into_iter()
                .filter(|s| matches_prefix_ci(s, prefix))
                .map(|s| format!("{out_prefix}{s}"))
                .collect()
        }
        CompleteMode::Delimiter => {
            let (out_prefix, prefix) = if let Some(rest) = cur_str.strip_prefix("--delimiter=") {
                ("--delimiter=", rest)
            } else if let Some(rest) = cur_str.strip_prefix("--out-delimiter=") {
                ("--out-delimiter=", rest)
            } else if let Some(rest) = cur_str.strip_prefix("-d")
                && !rest.is_empty()
                && !matches!(prev, Some("-d" | "--delimiter" | "-D" | "--out-delimiter"))
            {
                ("-d", rest)
            } else if let Some(rest) = cur_str.strip_prefix("-D")
                && !rest.is_empty()
                && !matches!(prev, Some("-d" | "--delimiter" | "-D" | "--out-delimiter"))
            {
                ("-D", rest)
            } else {
                ("", cur_str)
            };
            ["tab", "comma", "semicolon", "pipe", "space"]
                .into_iter()
                .filter(|s| matches_prefix_ci(s, prefix))
                .map(|s| format!("{out_prefix}{s}"))
                .collect()
        }
        CompleteMode::Quote => {
            let (out_prefix, prefix) = if let Some(rest) = cur_str.strip_prefix("--quote=") {
                ("--quote=", rest)
            } else {
                ("", cur_str)
            };
            // Emit shell-safe quoted literals (`'"'` and `"'"`) so Tab never inserts an
            // unterminated quote in Bash, Zsh (`compadd -Q`), or Fish.
            ["'\"'", "\"'\""]
                .into_iter()
                .filter(|s| prefix.is_empty() || s.starts_with(prefix))
                .map(|s| format!("{out_prefix}{s}"))
                .collect()
        }
        CompleteMode::Format => {
            let (out_prefix, prefix) = if let Some(rest) = cur_str.strip_prefix("--filetype=") {
                ("--filetype=", rest)
            } else {
                ("", cur_str)
            };
            InputFormat::SELECTABLE_NAMES
                .into_iter()
                .filter(|s| matches_prefix_ci(s, prefix))
                .map(|s| format!("{out_prefix}{s}"))
                .collect()
        }
        CompleteMode::HeadTail => {
            let (out_prefix, prefix) = if let Some(rest) = cur_str.strip_prefix("--head=") {
                ("--head=", rest)
            } else if let Some(rest) = cur_str.strip_prefix("--tail=") {
                ("--tail=", rest)
            } else {
                ("", cur_str)
            };
            ["10", "20", "50", "100"]
                .into_iter()
                .filter(|s| s.starts_with(prefix))
                .map(|s| format!("{out_prefix}{s}"))
                .collect()
        }
        CompleteMode::Sheet => {
            let (out_prefix, prefix) = if let Some(rest) = cur_str.strip_prefix("--sheet=") {
                ("--sheet=", rest)
            } else {
                ("", cur_str)
            };
            let mut out = Vec::new();
            #[cfg(feature = "excel")]
            if let Some(opts) = peek_input_file_and_opts(index, words)
                && crate::excel::is_excel_path(opts.path)
                && let Ok(sheets) = crate::excel::peek_excel_sheet_names(opts.path)
            {
                for name in sheets {
                    if matches_prefix_ci(&name, prefix) {
                        out.push(format!("{out_prefix}{name}"));
                    }
                }
            }
            if matches_prefix_ci("?", prefix) {
                out.push(format!("{out_prefix}?"));
            }
            out
        }
        CompleteMode::Flag => CLI_FLAGS
            .iter()
            .copied()
            .chain((index == 1).then_some("--diff"))
            .filter(|f| f.starts_with(cur_str))
            .map(String::from)
            .collect(),
        CompleteMode::FileOrValue => Vec::new(),
        CompleteMode::Filter => {
            if let Some(at_hits) = complete_filter_at_ref(cur_str) {
                at_hits
            } else {
                let headers = peek_headers_from_words(index, words);
                complete_filter_columns(cur_str, &headers)
            }
        }
        CompleteMode::Cut => {
            let headers = peek_headers_from_words(index, words);
            complete_cut_columns(cur_str, prev, prev2, &headers)
        }
        CompleteMode::Sort => {
            let headers = peek_headers_from_words(index, words);
            complete_sort_columns(cur_str, &headers)
        }
        CompleteMode::Unpack => {
            let headers = peek_headers_from_words(index, words);
            complete_unpack_cli(index, words, cur_str, &headers, None)
        }
    };

    let safe_out = match mode {
        CompleteMode::Sheet => harden_file_derived_completions(raw_out, cur_str, true, false),
        CompleteMode::Cut | CompleteMode::Sort | CompleteMode::Unpack => {
            harden_file_derived_completions(raw_out, cur_str, false, false)
        }
        CompleteMode::Filter => harden_file_derived_completions(raw_out, cur_str, false, true),
        _ => raw_out,
    };

    if colon_strip_prefix.is_empty() {
        safe_out
    } else {
        safe_out
            .into_iter()
            .filter_map(|c| c.strip_prefix(&colon_strip_prefix).map(String::from))
            .collect()
    }
}

/// Sanitizes and shell-quotes untrusted file-derived completion candidates (column headers,
/// Excel sheet names, KV keys) so malicious headers like `$(touch /tmp/pwned)` or `a;id`
/// or embedded `\n`/ANSI escapes can never execute shell commands or corrupt completion output.
fn harden_file_derived_completions(
    candidates: Vec<String>,
    cur_str: &str,
    quote_dollar_and_braces: bool,
    is_filter_expr: bool,
) -> Vec<String> {
    let mut out = Vec::with_capacity(candidates.len());
    for cand in candidates {
        // Never emit control characters, newlines, or BiDi override/isolate chars.
        if cand.chars().any(crate::is_unsafe_terminal_char) {
            continue;
        }
        let (opt_prefix, val) = if let Some(eq_pos) = cand.find('=')
            && cand.starts_with("--")
            && cand[2..eq_pos]
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
        {
            (&cand[..=eq_pos], &cand[eq_pos + 1..])
        } else {
            ("", cand.as_str())
        };
        // Keep `--sheet ?` picker shortcut literal.
        if quote_dollar_and_braces && val == "?" {
            out.push(cand);
            continue;
        }
        // An opening shell quote belongs to the current word. File-derived quotes are data.
        let typed_value = cur_str.strip_prefix(opt_prefix).unwrap_or(cur_str);
        let opening_quote = typed_value.chars().next().filter(|q| matches!(q, '\'' | '"'));
        let body = opening_quote.and_then(|q| val.strip_prefix(q)).unwrap_or(val);
        if (opening_quote.is_some() || (is_filter_expr && typed_value.contains(char::is_whitespace)))
            && !body.contains(['`', '\'', '"', '\\', ';', '|', '&', '<', '>'])
            && !body.contains("$(")
        {
            out.push(cand);
            continue;
        }
        let has_dangerous_meta = val.contains("$(")
            || val.bytes().any(|b| {
                b.is_ascii_whitespace()
                    || matches!(
                        b,
                        b'`' | b';'
                            | b'|'
                            | b'&'
                            | b'('
                            | b')'
                            | b'<'
                            | b'>'
                            | b'*'
                            | b'?'
                            | b'['
                            | b']'
                            | b'~'
                            | b'#'
                            | b'\''
                            | b'"'
                            | b'\\'
                    )
                    || (quote_dollar_and_braces && matches!(b, b'$' | b'{' | b'}'))
            });
        if has_dangerous_meta {
            out.push(format!("{opt_prefix}{}", shell_quote_arg(body)));
        } else {
            out.push(cand);
        }
    }
    out
}

fn detect_complete_mode(cur: &str, prev: Option<&str>, prev2: Option<&str>) -> CompleteMode {
    // Handle Bash COMP_WORDBREAKS splitting `--opt=val` into `["--opt", "=", "val"]` (B6).
    let eff_prev = if prev == Some("=") { prev2 } else { prev };

    if eff_prev == Some("--style") || cur.starts_with("--style=") {
        return CompleteMode::Style;
    }
    if eff_prev == Some("--theme") || cur.starts_with("--theme=") {
        return CompleteMode::Theme;
    }
    if eff_prev == Some("--filetype") || cur.starts_with("--filetype=") {
        return CompleteMode::Format;
    }
    if eff_prev == Some("--completions") || cur.starts_with("--completions=") {
        return CompleteMode::Completions;
    }
    if matches!(
        eff_prev,
        Some("-d" | "--delimiter" | "-D" | "--out-delimiter")
    ) || cur.starts_with("--delimiter=")
        || cur.starts_with("--out-delimiter=")
        || (cur.starts_with("-d") && cur.len() > 2 && !cur.starts_with("--"))
        || (cur.starts_with("-D") && cur.len() > 2)
    {
        return CompleteMode::Delimiter;
    }
    if eff_prev == Some("--quote") || cur.starts_with("--quote=") {
        return CompleteMode::Quote;
    }
    if matches!(eff_prev, Some("--head" | "--tail"))
        || cur.starts_with("--head=")
        || cur.starts_with("--tail=")
    {
        return CompleteMode::HeadTail;
    }
    if eff_prev == Some("--sheet") || cur.starts_with("--sheet=") {
        return CompleteMode::Sheet;
    }
    if matches!(eff_prev, Some("--filter" | "-F"))
        || cur.starts_with("--filter=")
        || (cur.starts_with("-F") && cur.len() > 2)
    {
        return CompleteMode::Filter;
    }
    if eff_prev == Some("--cut")
        || (matches!(prev, Some("-f" | "-v" | "--complement"))
            && matches!(prev2, Some("--cut" | "-f" | "-v" | "--complement")))
        || prev == Some("-f")
        || cur.starts_with("--cut=")
    {
        return CompleteMode::Cut;
    }
    if matches!(eff_prev, Some("--sort" | "-k"))
        || cur.starts_with("--sort=")
        || (cur.starts_with("-k") && cur.len() > 2)
    {
        return CompleteMode::Sort;
    }
    if eff_prev == Some("--unpack") || cur.starts_with("--unpack=") {
        return CompleteMode::Unpack;
    }
    if matches!(eff_prev, Some("-o" | "--output")) {
        return CompleteMode::FileOrValue;
    }
    if cur.starts_with('-') {
        return CompleteMode::Flag;
    }
    CompleteMode::FileOrValue
}

/// Splits optional `--filter=` / `-F` prefix and a single leading outer shell quote (`'` or `"`)
/// passed verbatim by Zsh/Bash (e.g. `'$gene in @panel.tsv:$`), preserving the prefix on output.
fn split_filter_flag_and_shell_quote(cur: &str) -> (&str, &str) {
    let flag_len = if cur.starts_with("--filter=") {
        "--filter=".len()
    } else if cur.starts_with("-F") {
        "-F".len()
    } else {
        0
    };
    let after_flag = &cur[flag_len..];
    if after_flag.starts_with('\'') || after_flag.starts_with('"') {
        (&cur[..flag_len + 1], &cur[flag_len + 1..])
    } else {
        (&cur[..flag_len], after_flag)
    }
}

fn complete_filter_at_ref(cur: &str) -> Option<Vec<String>> {
    use crate::tui::modals::{
        AtContext, extract_external_col_query, filter_external_col_items, inspect_at_context,
    };
    let (flag_prefix, body) = split_filter_flag_and_shell_quote(cur);
    let ctx = inspect_at_context(body, body.len())?;
    match ctx {
        AtContext::Path { at_pos, raw_prefix } => {
            let before_at = &body[..at_pos];
            let unquoted = crate::tui::ex::unquote_at_file_prefix(&raw_prefix);
            let out = crate::tui::ex::list_fs_path_candidates(&unquoted)
                .into_iter()
                .map(|p| {
                    let ins = crate::tui::ex::format_at_file_insert(&p, true);
                    format!("{flag_prefix}{before_at}{ins}")
                })
                .collect();
            Some(out)
        }
        AtContext::Sheet {
            sheet_start,
            path,
            raw_prefix,
        } => {
            let before_sheet = &body[..sheet_start];
            let q = crate::tui::ex::unquote_at_file_prefix(&raw_prefix);
            #[cfg(feature = "excel")]
            let out = crate::excel::peek_excel_sheet_names(Path::new(&path))
                .unwrap_or_default()
                .into_iter()
                .filter(|name| matches_prefix_ci(name, &q))
                .map(|name| {
                    let is_num = !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit());
                    let needs_q = is_num
                        || name.chars().any(char::is_whitespace)
                        || name.contains([':', '#', '"', '\'', '(', ')', ',']);
                    let ins = if needs_q {
                        format!("\"{}\":$", name.replace('\\', "\\\\").replace('"', "\\\""))
                    } else {
                        format!("{name}:$")
                    };
                    format!("{flag_prefix}{before_sheet}{ins}")
                })
                .collect();
            #[cfg(not(feature = "excel"))]
            let out = {
                let _ = (before_sheet, path, q);
                Vec::new()
            };
            Some(out)
        }
        AtContext::Col {
            col_start,
            path,
            sheet,
            sheet_quoted,
            raw_prefix,
        } => {
            let before_col = &body[..col_start];
            let cols = crate::expr::peek_external_file_columns(
                &path,
                sheet.as_deref(),
                sheet_quoted,
            );
            let query = extract_external_col_query(&raw_prefix);
            let out = filter_external_col_items(&cols, &query)
                .into_iter()
                .map(|item| format!("{flag_prefix}{before_col}{}", item.insert_text))
                .collect();
            Some(out)
        }
    }
}

fn complete_filter_columns(cur: &str, headers: &[String]) -> Vec<String> {
    let (flag_prefix, body) = split_filter_flag_and_shell_quote(cur);

    // Right after `$col ` -> offer filter operators!
    if let Some((op_start, op_query)) =
        crate::tui::modals::detect_filter_operator_context(body, body.len())
    {
        let before_op = &body[..op_start];
        return crate::tui::modals::complete_filter_operator_items(op_query)
            .into_iter()
            .map(|item| format!("{flag_prefix}{before_op}{}", item.insert_text.trim_end()))
            .collect();
    }

    let (expr_prefix, col_query, braced, has_dollar) =
        if let Some(dollar_pos) = crate::tui::modals::find_active_dollar_token(body, body.len()) {
            let before = &body[..dollar_pos];
            let after = &body[dollar_pos + 1..];
            if let Some(after_brace) = after.strip_prefix('{') {
                (before, after_brace, true, true)
            } else {
                (before, after, false, true)
            }
        } else {
            ("", body, false, false)
        };

    let mut seen = HashSet::new();
    let mut exact_case = Vec::new();
    let mut ci_only = Vec::new();
    for h in headers {
        if !seen.insert(h.as_str()) {
            continue;
        }
        let formatted = if braced {
            let escaped = h.replace('\\', "\\\\").replace('}', "\\}");
            format!("${{{escaped}}}")
        } else {
            crate::expr::format_named_col_ref(h)
        };
        if h.starts_with(col_query) {
            exact_case.push(format!("{flag_prefix}{expr_prefix}{formatted}"));
        } else if matches_prefix_ci(h, col_query) {
            ci_only.push(format!("{flag_prefix}{expr_prefix}{formatted}"));
        }
    }
    exact_case.extend(ci_only);
    if has_dollar && !braced {
        if matches_prefix_ci("NF", col_query) {
            exact_case.push(format!("{flag_prefix}{expr_prefix}$NF"));
        }
        if col_query.is_empty() || "0".starts_with(col_query) {
            exact_case.push(format!("{flag_prefix}{expr_prefix}$0"));
        }
    }
    exact_case
}

fn complete_cut_columns(
    cur: &str,
    prev: Option<&str>,
    prev2: Option<&str>,
    headers: &[String],
) -> Vec<String> {
    let (flag_prefix, body) = if let Some(rest) = cur.strip_prefix("--cut=") {
        let stripped = strip_inline_cut_f(rest);
        let used_f = stripped.len() != rest.len();
        (if used_f { "--cut=-f" } else { "--cut=" }, stripped)
    } else if matches!(prev, Some("--cut" | "-v" | "--complement")) {
        let stripped = strip_inline_cut_f(cur);
        if stripped.len() != cur.len() {
            ("-f", stripped)
        } else {
            ("", cur)
        }
    } else {
        ("", cur)
    };

    let (list_prefix, last_seg) = match body.rfind(',') {
        Some(pos) => (&body[..=pos], &body[pos + 1..]),
        None => ("", body),
    };

    let (seg_prefix, query) = if let Some(rest) = last_seg.strip_prefix("-$") {
        ("-$", rest)
    } else if let Some(rest) = last_seg.strip_prefix('-') {
        ("-", rest)
    } else if let Some(rest) = last_seg.strip_prefix('$') {
        ("$", rest)
    } else {
        ("", last_seg)
    };

    let mut seen = HashSet::new();
    let mut exact_case = Vec::new();
    let mut ci_only = Vec::new();
    for h in headers {
        if !seen.insert(h.as_str()) {
            continue;
        }
        if h.starts_with(query) {
            exact_case.push(format!("{flag_prefix}{list_prefix}{seg_prefix}{h}"));
        } else if matches_prefix_ci(h, query) {
            ci_only.push(format!("{flag_prefix}{list_prefix}{seg_prefix}{h}"));
        }
    }
    exact_case.extend(ci_only);

    // Offer `--cut` sub-flags (`-v`, `--complement`, `-f`) when typing `-`/`--` right after `--cut` or its first flag.
    if flag_prefix.is_empty() && list_prefix.is_empty() && last_seg.starts_with('-') {
        let allowed_flags: &[&str] = match (prev, prev2) {
            (Some("--cut"), _) => &["-v", "--complement", "-f"],
            (Some("-v" | "--complement"), Some("--cut")) => &["-f"],
            (Some("-f"), Some("--cut")) => &["-v", "--complement"],
            _ => &[],
        };
        for &flag in allowed_flags {
            if flag.starts_with(last_seg) && !exact_case.iter().any(|s| s == flag) {
                exact_case.push(flag.to_string());
            }
        }
    }
    exact_case
}

fn complete_sort_columns(cur: &str, headers: &[String]) -> Vec<String> {
    if cur == "-" {
        return vec!["-k".to_string()];
    }
    let (flag_prefix, body) = if let Some(rest) = cur.strip_prefix("--sort=") {
        ("--sort=", rest)
    } else if let Some(rest) = cur.strip_prefix("-k") {
        ("-k", rest)
    } else {
        ("", cur)
    };

    let (list_prefix, last_seg) = match body.rfind(',') {
        Some(pos) => (&body[..=pos], &body[pos + 1..]),
        None => ("", body),
    };

    if let Some(colon_pos) = last_seg.find(':') {
        let col_part = &last_seg[..colon_pos];
        let mod_q = last_seg[colon_pos + 1..].to_lowercase();
        return ["n", "r", "nr", "rn"]
            .into_iter()
            .filter(|m| mod_q.is_empty() || m.starts_with(&mod_q))
            .map(|m| format!("{flag_prefix}{list_prefix}{col_part}:{m}"))
            .collect();
    }

    let (seg_prefix, query) = if let Some(rest) = last_seg.strip_prefix('$') {
        ("$", rest)
    } else {
        ("", last_seg)
    };

    let mut seen = HashSet::new();
    let mut exact_case = Vec::new();
    let mut ci_only = Vec::new();
    for h in headers {
        if !seen.insert(h.as_str()) {
            continue;
        }
        if h.starts_with(query) {
            exact_case.push(format!("{flag_prefix}{list_prefix}{seg_prefix}{h}"));
        } else if matches_prefix_ci(h, query) {
            ci_only.push(format!("{flag_prefix}{list_prefix}{seg_prefix}{h}"));
        }
    }
    exact_case.extend(ci_only);
    if !seg_prefix.is_empty() && matches_prefix_ci("NF", query) {
        exact_case.push(format!("{flag_prefix}{list_prefix}$NF"));
    }
    exact_case
}

/// Brace-aware split of `--unpack` column target and `:keys` (skips `:` inside `${a:b}`).
fn split_unpack_cli_col_and_keys(s: &str) -> Option<(&str, &str)> {
    if let Some(after_brace) = s.strip_prefix("${") {
        let bytes = after_brace.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            if bytes[i] == b'\\' && i + 1 < bytes.len() {
                i += 2;
                continue;
            }
            if bytes[i] == b'}' {
                let close = 2 + i + 1;
                if s.as_bytes().get(close) == Some(&b':') {
                    return Some((&s[..close], &s[close + 1..]));
                }
                return None;
            }
            i += 1;
        }
        return None;
    }
    s.split_once(':')
}

fn format_unpack_cli_col_name(name: &str, dollar_prefix: &str) -> String {
    let needs_braces = name == "NF"
        || name.bytes().all(|b| b.is_ascii_digit())
        || name.starts_with(['+', '$', '-'])
        || name.contains([':', '{', '}', '\\']);
    if needs_braces {
        let escaped = name.replace('\\', "\\\\").replace('}', "\\}");
        format!("${{{escaped}}}")
    } else {
        format!("{dollar_prefix}{name}")
    }
}

fn complete_unpack_cli(
    index: usize,
    words: &[String],
    cur: &str,
    headers: &[String],
    explicit_sep: Option<(u8, u8)>,
) -> Vec<String> {
    let (flag_prefix, body) = if let Some(rest) = cur.strip_prefix("--unpack=") {
        ("--unpack=", rest)
    } else {
        ("", cur)
    };
    let (keep_prefix, after_plus) = if let Some(rest) = body.strip_prefix('+') {
        ("+", rest)
    } else {
        ("", body)
    };

    // Live KV key completion when `:` is present outside `${...}` (e.g. `--unpack +attributes:ge` or `--unpack :ID,`)!
    if let Some((col_part, keys_part)) = split_unpack_cli_col_and_keys(after_plus) {
        if keys_part.contains('*') {
            return Vec::new();
        }
        let (before_comma, key_q) = match keys_part.rfind(',') {
            Some(pos) => (&keys_part[..=pos], &keys_part[pos + 1..]),
            None => ("", keys_part),
        };
        let already: HashSet<&str> = before_comma
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        let mut keys = peek_kv_keys_from_words(index, words, col_part, explicit_sep);
        if keys_part.is_empty() {
            keys.insert(0, "*".into());
        }
        return keys
            .into_iter()
            .filter(|k| !already.contains(k.as_str()) && matches_prefix_ci(k, key_q))
            .map(|k| format!("{flag_prefix}{keep_prefix}{col_part}:{before_comma}{k}"))
            .collect();
    }

    let (dollar_prefix, query) = if let Some(rest) = after_plus.strip_prefix("${") {
        ("${", rest)
    } else if let Some(rest) = after_plus.strip_prefix('$') {
        ("$", rest)
    } else {
        ("", after_plus)
    };
    let mut seen = HashSet::new();
    let mut exact_case = Vec::new();
    let mut ci_only = Vec::new();
    for h in headers {
        if !seen.insert(h.as_str()) {
            continue;
        }
        let formatted = if dollar_prefix == "${" {
            let escaped = h.replace('\\', "\\\\").replace('}', "\\}");
            format!("${{{escaped}}}")
        } else {
            format_unpack_cli_col_name(h, dollar_prefix)
        };
        if h.starts_with(query) {
            exact_case.push(format!("{flag_prefix}{keep_prefix}{formatted}"));
        } else if matches_prefix_ci(h, query) {
            ci_only.push(format!("{flag_prefix}{keep_prefix}{formatted}"));
        }
    }
    exact_case.extend(ci_only);
    if dollar_prefix == "$" && matches_prefix_ci("NF", query) {
        exact_case.push(format!("{flag_prefix}{keep_prefix}$NF"));
    }
    exact_case
}

fn peek_kv_keys_from_words(
    index: usize,
    words: &[String],
    col_tok: &str,
    explicit_sep: Option<(u8, u8)>,
) -> Vec<String> {
    let Some(opts) = peek_input_file_and_opts(index, words) else {
        return Vec::new();
    };
    let normalized_col_tok = if let Some(inner) =
        col_tok.strip_prefix("${").and_then(|s| s.strip_suffix('}'))
    {
        unescape_braced_col_name(inner)
    } else {
        col_tok.to_string()
    };
    if crate::excel::is_excel_path(opts.path) {
        #[cfg(feature = "excel")]
        {
            let sel = opts.sheet_arg.map(|raw| {
                if !raw.is_empty()
                    && !raw.starts_with('0')
                    && raw.bytes().all(|b| b.is_ascii_digit())
                    && let Ok(n) = raw.parse::<usize>()
                    && n >= 1
                {
                    SheetSelector::Index(n)
                } else {
                    SheetSelector::Name(raw.to_string())
                }
            });
            let Ok((resolved_hdr, cells)) = crate::excel::peek_excel_column_with_header(
                opts.path,
                sel.as_ref(),
                opts.has_header,
                &normalized_col_tok,
                200,
            ) else {
                return Vec::new();
            };
            let dialect = if let Some((pair_sep, kv_sep)) = explicit_sep {
                crate::kv::KvDialect::Delimited { pair_sep, kv_sep }
            } else {
                let non_na_cells: Vec<String> = cells
                    .iter()
                    .filter_map(|c| {
                        let t = c.trim();
                        (!t.is_empty() && t != "." && !crate::table::is_na_str(t))
                            .then(|| t.to_string())
                    })
                    .collect();
                let col_hint = resolved_hdr.as_deref().or(if normalized_col_tok.is_empty() {
                    None
                } else {
                    Some(normalized_col_tok.as_str())
                });
                crate::kv::infer_kv_dialect_from_samples(
                    &non_na_cells,
                    col_hint,
                    BioFormat::Standard,
                )
                .unwrap_or(crate::kv::KvDialect::Standard {
                    allow_bare_flags: false,
                })
            };
            let mut counts: std::collections::HashMap<String, (usize, usize)> =
                std::collections::HashMap::new();
            let mut next_order = 0usize;
            for cell in &cells {
                let mut seen = std::collections::HashSet::new();
                for pair in crate::kv::parse_kv_pairs_with_dialect(cell, dialect) {
                    if seen.insert(pair.key.clone()) {
                        let entry = counts.entry(pair.key).or_insert_with(|| {
                            let ord = next_order;
                            next_order += 1;
                            (0, ord)
                        });
                        entry.0 += 1;
                    }
                }
            }
            let mut ranked: Vec<(String, usize, usize)> = counts
                .into_iter()
                .map(|(k, (cnt, ord))| (k, cnt, ord))
                .collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.2.cmp(&b.2)));
            return ranked.into_iter().map(|(k, _, _)| k).collect();
        }
        #[cfg(not(feature = "excel"))]
        return Vec::new();
    }
    let Ok(buf) = crate::table::probe_tabular_file(opts.path) else {
        return Vec::new();
    };
    // Trim trailing partial line ONLY when capped at `TABULAR_PROBE_BYTES` so small files without a
    // trailing newline keep their final data row!
    let safe_slice = if buf.len() == TABULAR_PROBE_BYTES {
        match memchr::memrchr(b'\n', &buf) {
            Some(pos) => &buf[..=pos],
            None => &buf[..],
        }
    } else {
        &buf[..]
    };
    let quote_char = if opts.no_quote { None } else { Some(opts.quote) };
    let format = match opts.input_format {
        InputFormat::Sam => BioFormat::Sam,
        InputFormat::Tsv | InputFormat::Csv => BioFormat::Standard,
        InputFormat::Auto => detect_bio_format(opts.path),
    };
    let mut load = LoadOptions {
        delimiter: opts
            .input_format
            .fixed_delimiter()
            .or(opts.delimiter_override)
            .unwrap_or_else(|| detect_delimiter(opts.path)),
        has_header: opts.has_header || opts.input_format == InputFormat::Sam,
        quote: if format == BioFormat::Sam { None } else { quote_char },
    };
    if opts.input_format == InputFormat::Auto
        && opts.delimiter_override.is_none()
        && format == BioFormat::Standard
    {
        load.delimiter = crate::table::sniff_delimiter(&buf, load, false).unwrap_or(load.delimiter);
    }
    let Ok(table) = DataTable::from_reader_with_format_and_explicit_delimiter(
        safe_slice,
        false,
        load,
        format,
        opts.delimiter_override.is_some(),
    ) else {
        return Vec::new();
    };
    let col_order: Vec<usize> = (0..table.num_cols()).collect();
    // Match `parse_unpack_spec`: empty `col_tok` (`--unpack :keys`) always targets the LAST column!
    let target_col = if col_tok.is_empty() {
        table.num_cols().checked_sub(1)
    } else if col_tok.starts_with("${") && col_tok.ends_with('}') {
        table.resolve_col_by_name(&normalized_col_tok, &col_order)
    } else {
        let clean = col_tok.strip_prefix('$').unwrap_or(col_tok);
        if let Ok(n) = clean.parse::<usize>()
            && n >= 1
            && n <= table.num_cols()
        {
            Some(n - 1)
        } else if clean.eq_ignore_ascii_case("NF") {
            table.num_cols().checked_sub(1)
        } else {
            table.resolve_col_by_name(clean, &col_order)
        }
    };
    let Some(phys_col) = target_col else {
        return Vec::new();
    };
    let row_ids: Vec<u32> = (0..table.num_rows().min(200) as u32).collect();
    if let Some((pair_sep, kv_sep)) = explicit_sep {
        crate::kv::discover_kv_keys_bounded_with_dialect(
            &table,
            &row_ids,
            phys_col,
            Some(200),
            crate::kv::KvDialect::Delimited { pair_sep, kv_sep },
            None,
        )
    } else {
        crate::kv::discover_kv_keys(&table, &row_ids, phys_col, Some(200))
    }
}

struct PeekFileOpts<'a> {
    path: &'a Path,
    input_format: InputFormat,
    has_header: bool,
    delimiter_override: Option<u8>,
    no_quote: bool,
    quote: u8,
    #[cfg(feature = "excel")]
    sheet_arg: Option<&'a str>,
}

fn consume_opt_value<'a>(
    words: &'a [String],
    i: &mut usize,
    cursor_index: usize,
) -> Option<&'a str> {
    let is_long = words.get(*i).is_some_and(|w| w.starts_with("--"));
    if is_long && words.get(*i + 1).map(String::as_str) == Some("=") {
        if *i + 1 == cursor_index {
            *i += 1;
            return None;
        }
        *i += 2;
        if *i == cursor_index {
            return None;
        }
        words.get(*i).map(String::as_str)
    } else {
        *i += 1;
        if *i == cursor_index {
            return None;
        }
        words.get(*i).map(String::as_str)
    }
}

fn skip_unpack_args(words: &[String], i: &mut usize, cursor_index: usize) {
    if words.get(*i + 1).map(String::as_str) == Some("=") {
        if *i + 1 == cursor_index {
            *i += 1;
            return;
        }
        *i += 2;
        if *i != cursor_index {
            skip_bash_colon_tail(words, i, cursor_index);
        }
        return;
    }
    if *i + 1 == cursor_index {
        *i += 1;
        return;
    }
    if let Some(next) = words.get(*i + 1).map(String::as_str) {
        if matches!(next, "-s" | "--sep") {
            *i += 1;
            let _ = consume_opt_value(words, i, cursor_index);
            if *i == cursor_index {
                return;
            }
            if is_sep_value_break(*i + 1, words) && *i + 1 != cursor_index {
                *i += 1;
            }
        } else if next.starts_with("--sep=") || (next.starts_with("-s") && next.len() > 2) {
            *i += 1;
            if is_sep_value_break(*i + 1, words) && *i + 1 != cursor_index {
                *i += 1;
            }
        }
    }
    if *i + 1 == cursor_index {
        *i += 1;
        return;
    }
    *i += 1;
    if *i != cursor_index {
        skip_bash_colon_tail(words, i, cursor_index);
    }
}

fn skip_cut_args(words: &[String], i: &mut usize, cursor_index: usize) {
    if words.get(*i + 1).map(String::as_str) == Some("=") {
        if *i + 1 == cursor_index {
            *i += 1;
        } else {
            *i += 2;
        }
        return;
    }
    if *i + 1 == cursor_index {
        *i += 1;
        return;
    }
    if let Some(next) = words.get(*i + 1).map(String::as_str)
        && matches!(next, "-v" | "--complement")
    {
        *i += 1;
        if *i + 1 == cursor_index {
            *i += 1;
            return;
        }
    }
    if words.get(*i + 1).map(String::as_str) == Some("-f") {
        *i += 1;
        if *i + 1 == cursor_index {
            *i += 1;
            return;
        }
        if let Some(next) = words.get(*i + 1).map(String::as_str)
            && matches!(next, "-v" | "--complement")
        {
            *i += 1;
            if *i + 1 == cursor_index {
                *i += 1;
                return;
            }
        }
    }
    *i += 1;
}

fn skip_sort_args(words: &[String], i: &mut usize, cursor_index: usize) {
    if words.get(*i + 1).map(String::as_str) == Some("=") {
        if *i + 1 == cursor_index {
            *i += 1;
            return;
        }
        *i += 2;
        if *i != cursor_index {
            skip_bash_colon_tail(words, i, cursor_index);
        }
        return;
    }
    let mut consumed_k = false;
    while let Some(next) = words.get(*i + 1) {
        if *i + 1 == cursor_index {
            *i += 1;
            return;
        }
        if next == "-k" {
            *i += 1;
            if *i + 1 == cursor_index {
                *i += 1;
                return;
            }
            *i += 1;
            skip_bash_colon_tail(words, i, cursor_index);
            consumed_k = true;
        } else if next.starts_with("-k") && next.len() > 2 {
            *i += 1;
            skip_bash_colon_tail(words, i, cursor_index);
            consumed_k = true;
        } else {
            break;
        }
    }
    if !consumed_k
        && *i + 1 != cursor_index
        && words.get(*i + 1).is_some_and(|w| !w.starts_with('-'))
    {
        *i += 1;
        skip_bash_colon_tail(words, i, cursor_index);
    }
}

/// Strips a pair of matching outer shell quotes (`'...'` or `"..."`) from a raw completion word.
fn strip_matching_shell_quotes(s: &str) -> &str {
    if s.len() >= 2
        && ((s.starts_with('\'') && s.ends_with('\''))
            || (s.starts_with('"') && s.ends_with('"')))
    {
        &s[1..s.len() - 1]
    } else {
        s
    }
}

/// Skips any trailing Bash `COMP_WORDBREAKS` colon-split fragments (`:`, `val`) attached to an option value,
/// stopping before consuming tokens past `cursor_index`.
fn skip_bash_colon_tail(words: &[String], i: &mut usize, cursor_index: usize) {
    if *i == cursor_index {
        return;
    }
    // Handle leading `:` values like `--unpack :ID,gene` split into `["--unpack", ":", "ID,gene"]`.
    if words.get(*i).map(String::as_str) == Some(":")
        && *i + 1 < words.len()
        && *i + 1 != cursor_index
        && words[*i + 1] != ":"
        && !is_colon_join_boundary(*i + 1, words)
    {
        *i += 1;
    }
    while words.get(*i + 1).map(String::as_str) == Some(":") {
        if *i + 1 == cursor_index {
            *i += 1;
            return;
        }
        *i += 1;
        if *i + 1 < words.len()
            && *i + 1 != cursor_index
            && words[*i + 1] != ":"
            && !is_colon_join_boundary(*i + 1, words)
        {
            *i += 1;
        }
    }
}

fn peek_input_format_from_words(index: usize, words: &[String]) -> InputFormat {
    let mut i = 1;
    let mut fmt = InputFormat::Auto;
    while i < words.len() {
        if i == index {
            i += 1;
            continue;
        }
        let w = words[i].as_str();
        match w {
            "--" => break,
            "--filetype" => {
                if let Some(val) = consume_opt_value(words, &mut i, index)
                    && let Ok(parsed) = InputFormat::parse(strip_matching_shell_quotes(val))
                {
                    fmt = parsed;
                }
            }
            "-d" | "--delimiter" | "-D" | "--out-delimiter" | "--quote" | "-o" | "--output"
            | "--style" | "--theme" | "--sheet" | "--completions" | "--head" | "--tail"
            | "--max-bytes" => {
                let _ = consume_opt_value(words, &mut i, index);
            }
            "--filter" | "-F" | "--vcf-filter" | "--group" | "--addcol" | "--dedup"
            | "--crosstab" => {
                let _ = consume_opt_value(words, &mut i, index);
                if i != index {
                    skip_bash_colon_tail(words, &mut i, index);
                }
            }
            "--unpack" => skip_unpack_args(words, &mut i, index),
            "--cut" => skip_cut_args(words, &mut i, index),
            "--sort" => skip_sort_args(words, &mut i, index),
            _ => {
                if let Some(rest) = w.strip_prefix("--filetype=")
                    && let Ok(parsed) = InputFormat::parse(strip_matching_shell_quotes(rest))
                {
                    fmt = parsed;
                }
            }
        }
        i += 1;
    }
    fmt
}

fn peek_input_file_and_opts<'a>(index: usize, words: &'a [String]) -> Option<PeekFileOpts<'a>> {
    let mut input_format = InputFormat::Auto;
    let mut has_header = true;
    let mut delimiter_override: Option<u8> = None;
    let mut no_quote = false;
    let mut quote = b'"';
    let mut candidate_file: Option<&'a Path> = None;
    #[cfg(feature = "excel")]
    let mut sheet_arg: Option<&'a str> = None;

    let mut i = 1;
    while i < words.len() {
        let w = words[i].as_str();
        if i == index {
            i += 1;
            continue;
        }
        match w {
            "-H" | "--no-header" => has_header = false,
            "--header" => has_header = true,
            "--no-quote" => no_quote = true,
            "--quote" => {
                if let Some(val) = consume_opt_value(words, &mut i, index)
                    && let Ok(q) = parse_single_byte("--quote", strip_matching_shell_quotes(val))
                {
                    no_quote = false;
                    quote = q;
                }
            }
            "-d" | "--delimiter" => {
                if let Some(val) = consume_opt_value(words, &mut i, index)
                    && let Ok(d) = parse_delimiter(w, strip_matching_shell_quotes(val))
                {
                    delimiter_override = Some(d);
                }
            }
            "--sheet" => {
                let val = consume_opt_value(words, &mut i, index).map(strip_matching_shell_quotes);
                #[cfg(feature = "excel")]
                if val.is_some_and(|v| v != "?") {
                    sheet_arg = val;
                }
                #[cfg(not(feature = "excel"))]
                let _ = val;
            }
            "--unpack" => skip_unpack_args(words, &mut i, index),
            "--filetype" => {
                if let Some(val) = consume_opt_value(words, &mut i, index)
                    && let Ok(parsed) = InputFormat::parse(strip_matching_shell_quotes(val))
                {
                    input_format = parsed;
                }
            }
            "-D" | "--out-delimiter" | "-o" | "--output" | "--style" | "--theme"
            | "--completions" | "--head" | "--tail" | "--max-bytes" => {
                let _ = consume_opt_value(words, &mut i, index);
            }
            "--" => {
                if candidate_file.is_none()
                    && let Some(next_w) = words.get(i + 1)
                    && i + 1 != index
                {
                    let p = Path::new(strip_matching_shell_quotes(next_w));
                    if p.is_file() {
                        candidate_file = Some(p);
                    }
                }
                break;
            }
            "--filter" | "-F" | "--vcf-filter" | "--group" | "--addcol" | "--dedup" | "--crosstab" => {
                let _ = consume_opt_value(words, &mut i, index);
                if i != index {
                    skip_bash_colon_tail(words, &mut i, index);
                }
            }
            "--cut" => skip_cut_args(words, &mut i, index),
            "--sort" => skip_sort_args(words, &mut i, index),
            _ if w.starts_with("--sheet=") => {
                #[cfg(feature = "excel")]
                {
                    let v = strip_matching_shell_quotes(&w["--sheet=".len()..]);
                    if v != "?" {
                        sheet_arg = Some(v);
                    }
                }
            }
            _ if w.starts_with("-d") && w.len() > 2 => {
                if let Ok(d) = parse_delimiter("-d", strip_matching_shell_quotes(&w[2..])) {
                    delimiter_override = Some(d);
                }
            }
            _ if w.starts_with("--delimiter=") => {
                if let Ok(d) = parse_delimiter(
                    "--delimiter",
                    strip_matching_shell_quotes(&w["--delimiter=".len()..]),
                ) {
                    delimiter_override = Some(d);
                }
            }
            _ if w.starts_with("--filetype=") => {
                if let Ok(parsed) =
                    InputFormat::parse(strip_matching_shell_quotes(&w["--filetype=".len()..]))
                {
                    input_format = parsed;
                }
            }
            _ if w.starts_with("--quote=") => {
                if let Ok(q) = parse_single_byte(
                    "--quote",
                    strip_matching_shell_quotes(&w["--quote=".len()..]),
                ) {
                    no_quote = false;
                    quote = q;
                }
            }
            _ if w.starts_with('-') => {}
            _ => {
                if candidate_file.is_none() {
                    let p = Path::new(strip_matching_shell_quotes(w));
                    if p.is_file() {
                        candidate_file = Some(p);
                    }
                }
            }
        }
        i += 1;
    }

    Some(PeekFileOpts {
        path: candidate_file?,
        input_format,
        has_header,
        delimiter_override,
        no_quote,
        quote,
        #[cfg(feature = "excel")]
        sheet_arg,
    })
}

fn peek_headers_from_words(index: usize, words: &[String]) -> Vec<String> {
    if peek_input_format_from_words(index, words) == InputFormat::Sam {
        return crate::sam::COLUMNS.map(str::to_string).to_vec();
    }
    let Some(opts) = peek_input_file_and_opts(index, words) else {
        return Vec::new();
    };
    if !opts.has_header {
        return Vec::new();
    }
    peek_input_columns(&opts)
}

fn peek_input_columns(opts: &PeekFileOpts<'_>) -> Vec<String> {
    if opts.input_format == InputFormat::Sam {
        return crate::sam::COLUMNS.map(str::to_string).to_vec();
    }
    #[cfg(feature = "excel")]
    if crate::excel::is_excel_path(opts.path) {
        let sel = opts.sheet_arg.map(|raw| {
            if !raw.starts_with('0')
                && raw.bytes().all(|b| b.is_ascii_digit())
                && let Ok(n) = raw.parse::<usize>()
                && n >= 1
            {
                SheetSelector::Index(n)
            } else {
                SheetSelector::Name(raw.to_string())
            }
        });
        if let Ok(cols) = crate::excel::peek_excel_headers_and_samples(
            opts.path,
            sel.as_ref(),
            opts.has_header,
            0,
        ) {
            return cols
                .into_iter()
                .map(|(h, _)| h.unwrap_or_default())
                .collect();
        }
        return Vec::new();
    }
    let delim = opts
        .input_format
        .fixed_delimiter()
        .or(opts.delimiter_override)
        .unwrap_or_else(|| detect_delimiter(opts.path));
    let quote_char = if opts.no_quote { None } else { Some(opts.quote) };
    read_first_row_headers_inner_with_format(
        opts.path,
        opts.input_format,
        delim,
        quote_char,
        opts.delimiter_override.is_some() || opts.input_format.is_explicit(),
    )
}

#[cfg(test)]
fn read_first_row_headers(path: &Path, delimiter: u8, quote: Option<u8>) -> Vec<String> {
    read_first_row_headers_inner_with_format(path, InputFormat::Auto, delimiter, quote, false)
}

fn trim_trailing_ascii_spaces(mut s: &[u8]) -> &[u8] {
    while let Some((&last, rest)) = s.split_last() {
        if last == b' ' {
            s = rest;
        } else {
            break;
        }
    }
    s
}

fn read_first_row_headers_inner_with_format(
    path: &Path,
    input_format: InputFormat,
    mut delimiter: u8,
    mut quote: Option<u8>,
    explicit_delimiter: bool,
) -> Vec<String> {
    // Never scan binary Excel ZIP/OLE files as raw delimited text (F10).
    if crate::excel::is_excel_path(path) {
        return Vec::new();
    }
    if input_format == InputFormat::Sam {
        return crate::sam::COLUMNS.map(str::to_string).to_vec();
    }
    let mut format = if input_format.is_explicit() {
        BioFormat::Standard
    } else {
        detect_bio_format(path)
    };
    if format == BioFormat::Gff {
        return gff_headers().iter().map(|&s| s.to_string()).collect();
    }
    if format == BioFormat::Sam {
        return crate::sam::COLUMNS.map(str::to_string).to_vec();
    }

    let Ok(buf) = crate::table::probe_tabular_file(path) else {
        return Vec::new();
    };

    if format == BioFormat::Bed
        && let Some(refined) = crate::table::refine_bed_format_from_bytes(&buf)
    {
        format = refined;
    }
    if format == BioFormat::Vcf {
        quote = None;
    }
    if format == BioFormat::Standard && !explicit_delimiter {
        let opts = LoadOptions { delimiter, quote, has_header: true };
        delimiter = crate::table::sniff_delimiter(&buf, opts, false).unwrap_or(delimiter);
    }
    if format.is_bed_like() {
        quote = None;
        if !explicit_delimiter
            && delimiter == b'\t'
            && crate::table::detect_bed_space_delimiter(&buf)
        {
            delimiter = b' ';
        }
    }

    let start = if buf.starts_with(b"\xEF\xBB\xBF") {
        3
    } else {
        0
    };
    let mut slice = &buf[start..];
    if slice.is_empty() {
        return Vec::new();
    }

    if format == BioFormat::Vcf {
        while slice.starts_with(b"##") {
            let nl = memchr::memchr(b'\n', slice).unwrap_or(slice.len());
            if nl >= slice.len() {
                return Vec::new();
            }
            slice = &slice[nl + 1..];
        }
    } else if format.is_bed_like() {
        let mut sampled_data_rows = 0usize;
        let mut max_cols = 0usize;
        while !slice.is_empty() && sampled_data_rows < 16 {
            let nl = memchr::memchr(b'\n', slice).unwrap_or(slice.len());
            let mut line = &slice[..nl];
            if line.ends_with(b"\r") {
                line = &line[..line.len() - 1];
            }
            let advance = if nl < slice.len() { nl + 1 } else { slice.len() };
            slice = &slice[advance..];

            let trimmed = crate::table::trim_leading_ascii_ws(line);
            if trimmed.is_empty() || crate::table::is_bed_directive_line(line) {
                continue;
            }
            if trimmed.starts_with(b"#") {
                if sampled_data_rows == 0 {
                    let hdr_src = if delimiter == b' ' {
                        trim_trailing_ascii_spaces(trimmed)
                    } else {
                        trimmed
                    };
                    let text = String::from_utf8_lossy(hdr_src);
                    let mut cells = split_header_cells(text.as_ref(), delimiter, None);
                    if crate::table::is_bed_commented_header(&cells) {
                        if let Some(first) = cells.first_mut()
                            && let Some(stripped) = first.trim().strip_prefix('#')
                        {
                            *first = stripped.trim().to_string();
                        }
                        return cells.into_iter().filter(|h| !h.is_empty()).collect();
                    }
                }
                continue;
            }
            let split_src = if delimiter == b' ' {
                trim_trailing_ascii_spaces(trimmed)
            } else {
                line
            };
            let text = String::from_utf8_lossy(split_src);
            let cells = split_header_cells(text.as_ref(), delimiter, None);
            if sampled_data_rows == 0 && crate::table::is_bed_explicit_header(&cells) {
                return cells.into_iter().filter(|h| !h.is_empty()).collect();
            }
            max_cols = max_cols.max(cells.len());
            sampled_data_rows += 1;
        }
        return if max_cols > 0 {
            crate::table::bed_headers_for_format(format, max_cols)
        } else {
            Vec::new()
        };
    }

    if format == BioFormat::Standard {
        let skip = crate::table::skip_standard_leading_comments_offset(slice, delimiter, quote);
        slice = &slice[skip..];
        if slice.is_empty() {
            return Vec::new();
        }
    }

    let end = crate::table::first_record_end(slice, delimiter, quote);
    let first_line = &slice[..end];
    let text = String::from_utf8_lossy(first_line);
    let mut cols = split_header_cells(text.as_ref(), delimiter, quote);
    if format == BioFormat::Vcf
        && let Some(first) = cols.first_mut()
        && let Some(stripped) = first.strip_prefix('#')
    {
        *first = stripped.to_string();
    }
    cols.into_iter().filter(|h| !h.is_empty()).collect()
}

fn split_header_cells(line: &str, delimiter: u8, quote: Option<u8>) -> Vec<String> {
    crate::table::record_fields(line, delimiter, quote)
        .map(std::borrow::Cow::into_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ops::{FilterRule, parse_cut_spec, parse_sort_spec, run_pipeline};
    use crate::table::LoadOptions;
    use flate2::Compression;
    use flate2::write::GzEncoder;
    use std::io::Write;

    #[test]
    fn parses_ordered_pipeline_with_cut_f_and_multi_sort_k() {
        let args = parse_args(
            [
                "vitab",
                "variants.tsv",
                "--cut",
                "-f",
                "10,1,2,8",
                "--sort",
                "-k1,1",
                "-k4,4nr",
                "--filter",
                "$4 > 0.05 && $read_depth >= 100",
                "--head",
                "20",
                "--pretty",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();
        assert_eq!(args.ops.len(), 4);
        assert!(matches!(args.ops[0], PipelineOp::Cut(_)));
        assert!(matches!(args.ops[1], PipelineOp::Sort(ref k) if k.len() == 2));
        assert!(matches!(args.ops[2], PipelineOp::Filter(_)));
        assert!(matches!(args.ops[3], PipelineOp::Head(20)));
        assert!(args.pretty.is_some());
    }

    #[test]
    fn dynamic_complete_reads_example_gff_headers() {
        let path = format!(
            "{}/examples/GRCh38.p14_genomic.gff.example.gz",
            env!("CARGO_MANIFEST_DIR")
        );
        let words = vec!["vitab".into(), path, "--cut".into(), "-f".into(), "st".into()];
        let hits = dynamic_complete(4, &words);
        assert!(hits.iter().any(|h| h == "start"));
        assert!(hits.iter().any(|h| h == "strand"));
    }

    #[test]
    fn parses_all_global_flags_and_variants() {
        let args = parse_args(
            [
                "vitab",
                "-d",
                ",",
                "-D",
                "\\t",
                "-H",
                "--quote",
                "'",
                "-o",
                "out.tsv.gz",
                "--style",
                "markdown",
                "--pretty",
                "--no-tui",
                "input.csv",
                "-F$1 != NA",
                "--cut",
                "-f1-3",
                "--sort",
                "1:nr",
                "--tail",
                "10",
                "-T",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();

        assert_eq!(args.file, Some(PathBuf::from("input.csv")));
        assert_eq!(args.delimiter, Some(b','));
        assert_eq!(args.out_delimiter, Some(b'\t'));
        assert!(!args.has_header);
        assert!(!args.no_quote);
        assert_eq!(args.quote, b'\'');
        assert_eq!(args.output, Some(PathBuf::from("out.tsv.gz")));
        assert_eq!(args.pretty, Some(PrettyStyle::Markdown));
        assert!(args.no_tui);
        assert!(!args.force_tui);
        assert_eq!(args.ops.len(), 5);
        assert!(matches!(args.ops[0], PipelineOp::Filter(_)));
        assert!(matches!(args.ops[1], PipelineOp::Cut(_)));
        assert!(matches!(args.ops[2], PipelineOp::Sort(_)));
        assert!(matches!(args.ops[3], PipelineOp::Tail(10)));
        assert!(matches!(args.ops[4], PipelineOp::Transpose));
    }

    #[test]
    fn parses_negative_cut_even_starting_with_f_and_separate_sort_k() {
        let args = parse_args(
            [
                "vitab",
                "a.tsv",
                "--cut",
                "-fold_change,-pos",
                "--sort",
                "-k",
                "1,1",
                "-k",
                "2nr",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();
        assert_eq!(args.ops.len(), 2);
        assert_eq!(
            args.ops[0],
            PipelineOp::Cut(parse_cut_spec("-fold_change,-pos").unwrap())
        );
        assert_eq!(
            args.ops[1],
            PipelineOp::Sort(
                parse_sort_spec(&["-k".into(), "1,1".into(), "-k".into(), "2nr".into()]).unwrap()
            )
        );
    }

    #[test]
    fn parses_complete_and_completions_and_help_version() {
        let comp = parse_args(
            [
                "vitab",
                "__complete",
                "3",
                "--",
                "vitab",
                "a.tsv",
                "--filter",
                "--help",
            ]
            .into_iter()
            .map(String::from),
        )
        .unwrap();
        assert_eq!(
            comp.complete_query,
            Some((
                3,
                vec![
                    "vitab".into(),
                    "a.tsv".into(),
                    "--filter".into(),
                    "--help".into()
                ]
            ))
        );

        let zsh = parse_args(["vitab", "--completions", "zsh"].into_iter().map(String::from))
            .unwrap();
        assert_eq!(zsh.completions, Some(ShellKind::Zsh));

        assert_eq!(
            parse_args(["vitab", "--help"].into_iter().map(String::from)),
            Err(CliError::Help)
        );
        assert_eq!(
            parse_args(["vitab", "-V"].into_iter().map(String::from)),
            Err(CliError::Version)
        );
    }

    #[test]
    fn format_cli_command_reproduces_pipeline_and_stdin() {
        let raw = "chrom\tpos\tmaf\tgene\n1\t200\t0.8\tTP73\n1\t100\t0.2\tMTOR\n2\t300\t0.9\tEGFR\n";
        let table = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let ops = vec![
            PipelineOp::Cut(parse_cut_spec("gene,maf,pos").unwrap()),
            PipelineOp::Filter("$maf > 0.1".into()),
            PipelineOp::Sort(parse_sort_spec(&["maf:nr".into()]).unwrap()),
            PipelineOp::Head(2),
            PipelineOp::Transpose,
        ];
        let (tbl, mut view, _replaced) = run_pipeline(table, &ops).unwrap();
        let mut rules = view.filter_rules.clone();
        rules.push(FilterRule {
            expr: "$gene != \"\"".into(),
            enabled: true,
            is_drilldown: false,
        });
        rules.push(FilterRule {
            expr: "$pos < 0".into(),
            enabled: false,
            is_drilldown: false,
        });
        view.set_filter_rules(&tbl, rules).unwrap();

        let cmd = format_cli_command(None, &tbl, &view);
        assert!(cmd.starts_with("vitab - "));
        assert!(cmd.contains("--cut -f gene,maf,pos"));
        assert!(cmd.contains("--head 2"));
        assert!(cmd.contains("--filter '$gene != \"\"'"));
        assert!(!cmd.contains("$pos < 0"));
        assert!(cmd.ends_with(" -T"));
        assert_eq!(cmd.matches("--cut").count(), 1);
    }

    #[test]
    fn format_cli_command_handles_simple_cut_and_sort_without_head() {
        let raw = "chrom\tpos\tmaf\tgene\n1\t200\t0.8\tTP73\n1\t100\t0.2\tMTOR\n";
        let table = DataTable::from_reader(raw.as_bytes(), false, LoadOptions::default()).unwrap();
        let ops = vec![
            PipelineOp::Cut(parse_cut_spec("gene,maf").unwrap()),
            PipelineOp::Filter("$maf > 0.5".into()),
            PipelineOp::Sort(parse_sort_spec(&["2:nr".into()]).unwrap()),
        ];
        let (tbl, view, _) = run_pipeline(table, &ops).unwrap();
        let cmd = format_cli_command(Some("my file.tsv"), &tbl, &view);
        assert_eq!(
            cmd,
            "vitab 'my file.tsv' --cut -f gene,maf --filter '$maf > 0.5' --sort 2:nr"
        );
    }

    #[test]
    fn dynamic_complete_handles_filter_dollar_and_gzip_64kb() {
        let path = format!(
            "{}/examples/GRCh38.p14_genomic.gff.example.gz",
            env!("CARGO_MANIFEST_DIR")
        );
        let filter_words = vec!["vitab".into(), path, "--filter".into(), "$s".into()];
        let hits = dynamic_complete(3, &filter_words);
        assert!(hits.contains(&"$seqid".to_string()));
        assert!(hits.contains(&"$start".to_string()));
        assert!(hits.contains(&"$strand".to_string()));

        let tmp = std::env::temp_dir().join("vitab_test_complete_64kb.tsv.gz");
        {
            let f = std::fs::File::create(&tmp).unwrap();
            let mut gz = GzEncoder::new(f, Compression::fast());
            writeln!(gz, "alpha_col\tbeta_col\tgamma_col").unwrap();
            let row = "1234567890\tabcdefghij\t0.12345678\n";
            for _ in 0..3000 {
                gz.write_all(row.as_bytes()).unwrap();
            }
            gz.finish().unwrap();
        }
        let gz_words = vec![
            "vitab".into(),
            tmp.to_string_lossy().into_owned(),
            "--sort".into(),
            "be".into(),
        ];
        let gz_hits = dynamic_complete(3, &gz_words);
        let _ = std::fs::remove_file(&tmp);
        assert_eq!(gz_hits, vec!["beta_col".to_string()]);
    }

    #[test]
    fn shell_comparison_arguments_follow_their_own_grammar() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("base.tsv");
        std::fs::write(&path, "id\tname\n1\tx\n").unwrap();
        for mut words in [
            vec!["vitab".to_owned(), "--diff".into()],
            vec!["vitdiff".into()],
        ] {
            words.extend([path.display().to_string(), "--key".into(), "i".into()]);
            assert_eq!(dynamic_complete(words.len() - 1, &words), ["id"]);
            words.extend(["--columns".into(), "p".into()]);
            assert_eq!(dynamic_complete(words.len() - 1, &words), ["position"]);
        }
        let words = [
            "vitdiff".into(),
            "-H".into(),
            path.display().to_string(),
            "--key".into(),
            "".into(),
        ];
        let candidates = dynamic_complete(words.len() - 1, &words);
        assert_eq!(candidates.len(), 2);
        assert!(candidates[0].contains("$1") && candidates[1].contains("$2"));
    }

    #[test]
    fn completion_scripts_include_dynamic_callback() {
        for shell in [ShellKind::Zsh, ShellKind::Bash, ShellKind::Fish] {
            let script = completion_script(shell);
            assert!(script.contains("__complete"));
        }
    }

    fn split_shell_words(cmd: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut in_token = false;
        let mut in_single = false;
        let mut in_double = false;
        let mut chars = cmd.chars().peekable();
        while let Some(ch) = chars.next() {
            if in_single {
                if ch == '\'' {
                    in_single = false;
                } else {
                    cur.push(ch);
                }
            } else if in_double {
                if ch == '"' {
                    in_double = false;
                } else if ch == '\\' && let Some(next) = chars.next() {
                    cur.push(next);
                } else {
                    cur.push(ch);
                }
            } else {
                match ch {
                    '\'' => {
                        in_single = true;
                        in_token = true;
                    }
                    '"' => {
                        in_double = true;
                        in_token = true;
                    }
                    c if c.is_ascii_whitespace() => {
                        if in_token {
                            out.push(std::mem::take(&mut cur));
                            in_token = false;
                        }
                    }
                    c => {
                        cur.push(c);
                        in_token = true;
                    }
                }
            }
        }
        if in_token {
            out.push(cur);
        }
        out
    }

    #[test]
    fn replay_distinguishes_leading_hyphen_headers_from_sort_and_unpack_flags() {
        let load = || DataTable::from_reader(
            b"id\t-k1\t-sample\nA\t2\tK=beta\nB\t1\tK=alpha\n".as_slice(),
            false,
            LoadOptions::default(),
        ).unwrap();
        for argv in [
            ["vitab", "-", "--sort", "${-k1}", "--unpack", "${-sample}:*"],
            ["vitab", "-", "--unpack", "${-sample}:*", "--sort", "${-sample}"],
        ] {
            let args = parse_args(argv.map(str::to_owned)).unwrap();
            let (table, view, _) = run_pipeline(load(), &args.ops).unwrap();
            let cmd = format_cli_command(None, &table, &view);
            let replay = parse_args(split_shell_words(&cmd)).unwrap();
            let (result, actual, _) = run_pipeline(load(), &replay.ops).unwrap();
            assert_eq!(actual.row_indices.as_ref(), &[1, 0], "{cmd}");
            assert_eq!(actual.col_order, view.col_order, "{cmd}");
            assert_eq!(result.cell(1, 3), "alpha", "{cmd}");
        }
    }

    #[test]
    fn format_cli_command_with_opts_preserves_input_flags_and_round_trips() {
        let opts = LoadOptions {
            delimiter: b',',
            has_header: false,
            quote: None,
        };
        let table = DataTable::from_reader(b"1,2\n3,4\n".as_slice(), false, opts).unwrap();
        let view = TableView::initial(&table);

        // Stdin CSV with -H and --no-quote must emit -H, -d , and --no-quote
        let stdin_cmd = format_cli_command_with_opts(None, Some(opts), &table, &view);
        assert_eq!(stdin_cmd, "vitab - -H -d , --no-quote");
        let parsed = parse_args(split_shell_words(&stdin_cmd)).unwrap();
        assert_eq!(parsed.file, Some(PathBuf::from("-")));
        assert!(!parsed.has_header);
        assert_eq!(parsed.delimiter, Some(b','));
        assert!(parsed.no_quote);

        // .csv file with default comma delimiter and custom quote char omits -d , and emits --quote
        let csv_opts = LoadOptions {
            delimiter: b',',
            has_header: true,
            quote: Some(b'\''),
        };
        let csv_cmd = format_cli_command_with_opts(Some("data.csv"), Some(csv_opts), &table, &view);
        assert!(!csv_cmd.contains(" -d "));
        assert!(!csv_cmd.contains(" -H"));
        assert!(csv_cmd.contains("--quote "));
        let parsed_csv = parse_args(split_shell_words(&csv_cmd)).unwrap();
        assert_eq!(parsed_csv.file, Some(PathBuf::from("data.csv")));
        assert!(parsed_csv.has_header);
        assert_eq!(parsed_csv.quote, b'\'');
        assert!(!parsed_csv.no_quote);

        // .csv.gz opened with tab delimiter emits -d '\t' and round-trips
        let tsv_in_csv_opts = LoadOptions {
            delimiter: b'\t',
            has_header: true,
            quote: Some(b'"'),
        };
        let tsv_in_csv_cmd =
            format_cli_command_with_opts(Some("data.csv.gz"), Some(tsv_in_csv_opts), &table, &view);
        assert_eq!(tsv_in_csv_cmd, "vitab data.csv.gz -d '\\t'");
        let parsed_tsv_in_csv = parse_args(split_shell_words(&tsv_in_csv_cmd)).unwrap();
        assert_eq!(parsed_tsv_in_csv.delimiter, Some(b'\t'));
    }

    #[test]
    fn parses_cut_complement_and_v_before_or_after_f() {
        let a1 = parse_args([
            "vitab".into(),
            "in.tsv".into(),
            "--cut".into(),
            "--complement".into(),
            "-f".into(),
            "1,2".into(),
        ])
        .unwrap();
        assert_eq!(
            a1.ops,
            vec![PipelineOp::Cut(invert_cut_spec(parse_cut_spec("1,2").unwrap()))]
        );

        let a2 = parse_args([
            "vitab".into(),
            "in.tsv".into(),
            "--cut".into(),
            "-v".into(),
            "-f".into(),
            "3,5".into(),
        ])
        .unwrap();
        assert_eq!(
            a2.ops,
            vec![PipelineOp::Cut(invert_cut_spec(parse_cut_spec("3,5").unwrap()))]
        );

        let a3 = parse_args([
            "vitab".into(),
            "in.tsv".into(),
            "--cut".into(),
            "-f".into(),
            "-v".into(),
            "3,5".into(),
        ])
        .unwrap();
        assert_eq!(a3.ops, a2.ops);

        let a4 = parse_args([
            "vitab".into(),
            "in.tsv".into(),
            "--cut".into(),
            "-v".into(),
            "3,5".into(),
        ])
        .unwrap();
        assert_eq!(a4.ops, a2.ops);
    }

    #[test]
    fn unpack_wildcard_is_an_explicit_column_with_automatic_keys() {
        for args in [
            vec!["vitab", "in.tsv", "--unpack", "+${my:attr}:*"],
            vec!["vitab", "in.tsv", "--unpack=+${my:attr}:*"],
        ] {
            let parsed = parse_args(args.into_iter().map(str::to_owned)).unwrap();
            assert!(matches!(parsed.ops.as_slice(),
                [PipelineOp::Unpack { col: Some(ColRef::Name(name)), keep: true, keys: None, .. }]
                    if name == "my:attr"));
        }
        for invalid in ["attrs:*,ID", "attrs:ID,*", "attrs:*,", "attrs:*,*", "attrs:gene*", "attrs:"] {
            assert!(parse_unpack_spec("--unpack", invalid).is_err(), "{invalid}");
        }
        let words = ["vitab", "--unpack", "+attrs:"].map(str::to_owned);
        assert_eq!(dynamic_complete(2, &words), ["'+attrs:*'"]);
        let bash = ["vitab", "--unpack", "+attrs", ":", ""].map(str::to_owned);
        assert_eq!(dynamic_complete(4, &bash), ["'*'"]);
        let mixed = ["vitab", "--unpack", "+attrs:ID,"].map(str::to_owned);
        assert!(dynamic_complete(2, &mixed).is_empty());
    }

    #[test]
    fn parses_unpack_cli_flag_variants() {
        let a1 = parse_args(["vitab".into(), "in.gff3".into(), "--unpack".into(), "attributes".into()]).unwrap();
        assert_eq!(
            a1.ops,
            vec![PipelineOp::Unpack {
                col: Some(ColRef::Name("attributes".into())),
                keys: None,
                keep: false,
                sep: None,
            }]
        );

        let a2 = parse_args(["vitab".into(), "in.gff3".into(), "--unpack".into(), "9:ID,Name,gbkey".into()]).unwrap();
        assert_eq!(
            a2.ops,
            vec![PipelineOp::Unpack {
                col: Some(ColRef::Index(9)),
                keys: Some(vec!["ID".into(), "Name".into(), "gbkey".into()]),
                keep: false,
                sep: None,
            }]
        );

        let a3 = parse_args(["vitab".into(), "in.gff3".into(), "--unpack=:ID,Name".into()]).unwrap();
        assert_eq!(
            a3.ops,
            vec![PipelineOp::Unpack {
                col: Some(ColRef::Last),
                keys: Some(vec!["ID".into(), "Name".into()]),
                keep: false,
                sep: None,
            }]
        );

        // Braced ${...} column name (including dash and colon inside braces)
        let a4 = parse_args(["vitab".into(), "in.tsv".into(), "--unpack".into(), "${my-col}:ID,Name".into()]).unwrap();
        assert_eq!(
            a4.ops,
            vec![PipelineOp::Unpack {
                col: Some(ColRef::Name("my-col".into())),
                keys: Some(vec!["ID".into(), "Name".into()]),
                keep: false,
                sep: None,
            }]
        );
        let a5 = parse_args(["vitab".into(), "in.tsv".into(), "--unpack".into(), "${a:b}:ID".into()]).unwrap();
        assert_eq!(
            a5.ops,
            vec![PipelineOp::Unpack {
                col: Some(ColRef::Name("a:b".into())),
                keys: Some(vec!["ID".into()]),
                keep: false,
                sep: None,
            }]
        );

        // Local `-s <pair><kv>` and `--sep=<pair><kv>` per-stage unpack overrides!
        let a6 = parse_args([
            "vitab".into(),
            "in.gff3".into(),
            "--unpack".into(),
            "+attributes:Dbxref".into(),
            "--unpack".into(),
            "-s".into(),
            ",:".into(),
            "+Dbxref:GeneID,HGNC".into(),
        ])
        .unwrap();
        assert_eq!(
            a6.ops,
            vec![
                PipelineOp::Unpack {
                    col: Some(ColRef::Name("attributes".into())),
                    keys: Some(vec!["Dbxref".into()]),
                    keep: true,
                    sep: None,
                },
                PipelineOp::Unpack {
                    col: Some(ColRef::Name("Dbxref".into())),
                    keys: Some(vec!["GeneID".into(), "HGNC".into()]),
                    keep: true,
                    sep: Some((b',', b':')),
                },
            ]
        );
        let a7 = parse_args([
            "vitab".into(),
            "in.tsv".into(),
            "--unpack".into(),
            "--sep=&=".into(),
            "query:utm".into(),
        ])
        .unwrap();
        assert_eq!(
            a7.ops,
            vec![PipelineOp::Unpack {
                col: Some(ColRef::Name("query".into())),
                keys: Some(vec!["utm".into()]),
                keep: false,
                sep: Some((b'&', b'=')),
            }]
        );
        assert!(
            parse_args([
                "vitab".into(),
                "in.tsv".into(),
                "--unpack".into(),
                "-s".into(),
                "::".into(),
                "Dbxref".into(),
            ])
            .is_err()
        );

        // Round-trip format_pipeline_op -> parse_unpack_spec for special names and +keep
        let cases = [
            PipelineOp::Unpack {
                col: Some(ColRef::Name("a:b".into())),
                keys: Some(vec!["ID".into()]),
                keep: false,
                sep: None,
            },
            PipelineOp::Unpack {
                col: Some(ColRef::Name("123".into())),
                keys: Some(vec!["ID".into()]),
                keep: false,
                sep: None,
            },
            PipelineOp::Unpack {
                col: Some(ColRef::Name("attributes".into())),
                keys: Some(vec!["ID".into(), "Name".into()]),
                keep: true,
                sep: None,
            },
            PipelineOp::Unpack {
                col: Some(ColRef::Name("NF".into())),
                keys: None,
                keep: false,
                sep: None,
            },
        ];
        for op in cases {
            let formatted = crate::ops::format_pipeline_op(&op);
            let raw_arg = formatted.strip_prefix("--unpack ").unwrap();
            let unquoted = unquote_simple_shell_arg(raw_arg).unwrap();
            let parsed = parse_unpack_spec("--unpack", &unquoted).unwrap();
            assert_eq!(parsed, op, "failed round-trip for {formatted}");
        }
    }

    #[test]
    fn cut_and_sort_formatting_guards_and_peek_headers_skips_unpack_cut_v_and_sort_spec() {
        assert!(!is_safe_cut_col_name("3-"));
        assert!(!is_safe_cut_col_name("3-5"));
        assert!(!is_safe_cut_col_name("a\u{00A0}b"));
        assert!(is_safe_cut_col_name("3-a"));

        let t = DataTable::from_reader(
            b"123\ta:b\tplain\n1\t2\t3\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let mut v = TableView::initial(&t);
        v.sort_spec = Some(vec![
            SortKey {
                col: ColRef::Name("123".into()),
                numeric: true,
                reverse: false,
            },
            SortKey {
                col: ColRef::Name("a:b".into()),
                numeric: false,
                reverse: true,
            },
        ]);
        let cmd = format_cli_command(Some("in.tsv"), &t, &v);
        assert!(cmd.contains("--sort 1:n,2:r"), "got: {cmd}");

        let path = format!(
            "{}/examples/GRCh38.p14_genomic.gff.example.gz",
            env!("CARGO_MANIFEST_DIR")
        );
        let words = vec![
            "vitab".into(),
            "--unpack".into(),
            "attributes:ID".into(),
            "--cut".into(),
            "-v".into(),
            "1".into(),
            "--sort".into(),
            "start:nr".into(),
            path,
            "--filter".into(),
            "$st".into(),
        ];
        let hits = dynamic_complete(10, &words);
        assert!(hits.contains(&"$start".to_string()));
        assert!(hits.contains(&"$strand".to_string()));
    }

    #[test]
    fn cut_f_does_not_double_strip_and_sort_col_name_rejects_edge_whitespace() {
        // `--cut -f -f1` must preserve `-f1` as the column spec rather than stripping `-f` twice.
        let args = parse_args(
            ["vitab", "--cut", "-f", "-f1", "in.tsv"]
                .into_iter()
                .map(String::from),
        )
        .unwrap();
        assert_eq!(
            args.ops,
            vec![PipelineOp::Cut(parse_cut_spec("-f1").unwrap())]
        );

        // `--cut -f1` still strips the single inline `-f`.
        let inline = parse_args(
            ["vitab", "--cut", "-f1", "in.tsv"]
                .into_iter()
                .map(String::from),
        )
        .unwrap();
        assert_eq!(
            inline.ops,
            vec![PipelineOp::Cut(parse_cut_spec("1").unwrap())]
        );

        // Leading/trailing whitespace in sort column name falls back to positional index.
        assert!(!is_safe_sort_col_name(" gene"));
        assert!(!is_safe_sort_col_name("gene "));
        assert!(is_safe_sort_col_name("gene"));

        let t = DataTable::from_reader(
            b" gene \tval\nTP53\t1\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let mut v = TableView::initial(&t);
        v.sort_spec = Some(vec![SortKey {
            col: ColRef::Name(" gene ".into()),
            numeric: false,
            reverse: true,
        }]);
        let cmd = format_cli_command(Some("in.tsv"), &t, &v);
        assert!(cmd.contains("--sort 1:r"), "got: {cmd}");
    }

    #[test]
    fn f07_f09_f10_explicit_stdin_dash_filename_and_completion_boundaries() {
        let t = DataTable::from_reader(
            b"a\tb\n1\t2\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let v = TableView::initial(&t);

        // F07: explicit `-d '\t'` on stdin emits `-d '\t'`; implicit stdin omits `-d`.
        let explicit_cmd = format_cli_command_full_with_explicit(
            None,
            Some(LoadOptions::default()),
            true,
            None,
            &t,
            &v,
        );
        assert!(
            explicit_cmd.contains("-d '\\t'"),
            "F07 explicit stdin tab must preserve -d: {explicit_cmd}"
        );
        let auto_cmd = format_cli_command_full_with_explicit(
            None,
            Some(LoadOptions::default()),
            false,
            None,
            &t,
            &v,
        );
        assert!(
            !auto_cmd.contains("-d "),
            "F07 auto stdin must not force -d: {auto_cmd}"
        );

        // F09: leading-dash relative filename is normalized to `./-sample.tsv`.
        let dash_cmd = format_cli_command(Some("-sample.tsv"), &t, &v);
        assert!(
            dash_cmd.starts_with("vitab ./-sample.tsv"),
            "F09 leading-dash filename must get ./ prefix: {dash_cmd}"
        );
        let stdin_cmd = format_cli_command(Some("-"), &t, &v);
        assert!(stdin_cmd.starts_with("vitab -"), "stdin '-' preserved: {stdin_cmd}");

        // F10: `-d,` matches `-d ,`, mid-field quote does not swallow next line, and `.xlsx` yields empty.
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vitab_f10_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let q_path = dir.join("midquote.tsv");
        std::fs::write(&q_path, "a\"b\tvalue\n1\t2\n").unwrap();
        let q_headers = read_first_row_headers(&q_path, b'\t', Some(b'"'));
        assert_eq!(q_headers, vec!["a\"b", "value"]);

        let c_path = dir.join("plain.txt");
        std::fs::write(&c_path, "x,y\n1,2\n").unwrap();
        let c_str = c_path.to_string_lossy().into_owned();
        let w_attached = vec!["vitab".into(), "-d,".into(), c_str.clone(), "--cut".into(), "".into()];
        let w_separate = vec!["vitab".into(), "-d".into(), ",".into(), c_str, "--cut".into(), "".into()];
        assert_eq!(
            peek_headers_from_words(4, &w_attached),
            peek_headers_from_words(5, &w_separate)
        );
        assert_eq!(peek_headers_from_words(4, &w_attached), vec!["x", "y"]);

        let fake_xlsx = dir.join("book.xlsx");
        std::fs::write(&fake_xlsx, b"PK\x03\x04\x14\x00\x00\x00binary_zip_payload").unwrap();
        assert!(read_first_row_headers(&fake_xlsx, b'\t', Some(b'"')).is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn r1_completions_theme_bash_equals_unpack_dashdash_and_sheet_override() {
        // 1. `--sheet ? --sheet 2` clears pick_sheet; `--sheet 01` parses as Name("01")
        let a1 = parse_args(
            ["vitab", "--sheet", "?", "--sheet", "2", "a.xlsx"]
                .into_iter()
                .map(String::from),
        )
        .unwrap();
        assert!(!a1.pick_sheet);
        assert_eq!(a1.sheet, Some(crate::excel::SheetSelector::Index(2)));

        let a2 = parse_args(
            ["vitab", "--sheet", "01", "a.xlsx"]
                .into_iter()
                .map(String::from),
        )
        .unwrap();
        assert_eq!(
            a2.sheet,
            Some(crate::excel::SheetSelector::Name("01".to_string()))
        );

        // 2. Dynamic completion for `--theme` (including Bash `=` split) and `--unpack` + `--`
        let theme_words = vec!["vitab".into(), "--theme".into(), "d".into()];
        let theme_hits = dynamic_complete(2, &theme_words);
        assert!(theme_hits.iter().any(|c| c == "dark"));

        let bash_eq_words = vec!["vitab".into(), "--theme".into(), "=".into(), "l".into()];
        let bash_eq_hits = dynamic_complete(3, &bash_eq_words);
        assert!(bash_eq_hits.iter().any(|c| c == "light"));

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vitab_cli_r1_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let weird = dir.join("-weird.tsv");
        std::fs::write(&weird, "INFO\tgene\nDP=10\tTP53\n").unwrap();
        let weird_str = weird.to_string_lossy().into_owned();

        let dd_words = vec![
            "vitab".into(),
            "--theme".into(),
            "dark".into(),
            "--unpack".into(),
            "".into(),
            "--".into(),
            weird_str,
        ];
        assert_eq!(peek_headers_from_words(4, &dd_words), vec!["INFO", "gene"]);
        let unpack_hits = dynamic_complete(4, &dd_words);
        assert!(unpack_hits.iter().any(|c| c == "INFO"));

        // 3. R2-B2/B7: Bash `=` splitting in earlier options, completion after `--`, `--cut -fam`, `--unpack +`
        let csv_file = dir.join("bash_eq.csv");
        std::fs::write(&csv_file, "fold_change,gene\n1,TP53\n").unwrap();
        let other_file = dir.join("other_out.tsv");
        std::fs::write(&other_file, "wrong_col\n1\n").unwrap();
        let bash_delim_words = vec![
            "vitab".into(),
            "--delimiter".into(),
            "=".into(),
            ",".into(),
            "--output".into(),
            "=".into(),
            other_file.to_string_lossy().into_owned(),
            csv_file.to_string_lossy().into_owned(),
            "--cut".into(),
            "-fol".into(),
        ];
        let cut_neg_hits = dynamic_complete(9, &bash_delim_words);
        assert_eq!(cut_neg_hits, vec!["-fold_change".to_string()]);

        let after_dd_words = vec!["vitab".into(), "--".into(), "-d".into()];
        assert!(
            dynamic_complete(2, &after_dd_words).is_empty(),
            "after `--`, completion must not emit CLI flags"
        );

        let unpack_plus_words = vec![
            "vitab".into(),
            csv_file.to_string_lossy().into_owned(),
            "--unpack".into(),
            "+ge".into(),
        ];
        assert_eq!(
            dynamic_complete(3, &unpack_plus_words),
            vec!["+gene".to_string()]
        );

        // 4. R2-B3: `:cli` sorting by hidden unsafe column name emits `--sort` BEFORE `--cut`
        let t_unsafe = crate::table::DataTable::from_owned(
            Some(vec!["gene".into(), "a,b".into(), "-score".into(), "123".into()]),
            vec![
                vec!["TP53".into(), "2".into(), "10".into(), "5".into()],
                vec!["EGFR".into(), "1".into(), "20".into(), "3".into()],
            ],
            b'\t',
            None,
        );
        let mut v_unsafe = crate::ops::TableView::initial(&t_unsafe);
        v_unsafe
            .set_sort(
                &t_unsafe,
                Some(vec![crate::ops::SortKey {
                    col: crate::expr::ColRef::Name("a,b".into()),
                    numeric: true,
                    reverse: false,
                }]),
            )
            .unwrap();
        v_unsafe.apply_col_order(&t_unsafe, vec![0]).unwrap();
        let cli_cmd = format_cli_command(Some("in.tsv"), &t_unsafe, &v_unsafe);
        let sort_pos = cli_cmd.find("--sort").expect("missing --sort");
        let cut_pos = cli_cmd.find("--cut").expect("missing --cut");
        assert!(
            sort_pos < cut_pos,
            "hidden unsafe sort column must emit --sort before --cut: {cli_cmd}"
        );
        assert!(cli_cmd.contains("--sort 2:n"), "expected 1-based pre-cut sort key: {cli_cmd}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn universal_cli_dynamic_complete_at_file_unpack_kv_sort_mod_delim_and_cut_range() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("vitab_cli_univ_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();

        let main_tsv = dir.join("main.tsv");
        std::fs::write(
            &main_tsv,
            "seqid\tgene\tmaf\tattributes\nchr7\tEGFR\t0.1\tID=g1;gene=EGFR;biotype=coding\n",
        )
        .unwrap();
        let ext_panel = dir.join("panel.tsv");
        std::fs::write(&ext_panel, "sym\tcategory\nEGFR\toncogene\n").unwrap();

        // 1. `--filter "$gene in @panel.tsv:$"` completes EXTERNAL file columns (never main headers!)
        let filter_at_words = vec![
            "vitab".into(),
            main_tsv.to_string_lossy().into_owned(),
            "--filter".into(),
            format!("$gene in @{}:$", ext_panel.display()),
        ];
        let at_hits = dynamic_complete(3, &filter_at_words);
        assert!(
            at_hits.iter().any(|h| h.ends_with(":$sym"))
                && at_hits.iter().any(|h| h.ends_with(":$NF"))
                && !at_hits.iter().any(|h| h.ends_with(":$seqid")),
            "expected external panel cols only, got: {at_hits:?}"
        );

        // 2. `--unpack +attributes:ge` completes live KV keys from main file!
        let unpack_kv_words = vec![
            "vitab".into(),
            main_tsv.to_string_lossy().into_owned(),
            "--unpack".into(),
            "+attributes:ge".into(),
        ];
        assert_eq!(
            dynamic_complete(3, &unpack_kv_words),
            vec!["+attributes:gene".to_string()]
        );

        // 3. `--sort maf:` completes modifiers `:n`, `:r`, `:nr`, `:rn`!
        let sort_mod_words = vec![
            "vitab".into(),
            main_tsv.to_string_lossy().into_owned(),
            "--sort".into(),
            "maf:".into(),
        ];
        assert_eq!(
            dynamic_complete(3, &sort_mod_words),
            vec!["maf:n", "maf:r", "maf:nr", "maf:rn"]
        );

        // 4. `-d c` completes `comma`, hyphenated `--cut gene-i` completes `gene-id`,
        //    and `--cut -` offers `-v`/`-f`/`--complement`!
        let delim_words = vec!["vitab".into(), "-d".into(), "c".into()];
        assert_eq!(dynamic_complete(2, &delim_words), vec!["comma".to_string()]);

        let hyphen_tsv = dir.join("hyphen.tsv");
        std::fs::write(&hyphen_tsv, "gene-id\tmaf\tattributes\nEGFR\t0.1\tgene=EGFR;ID=g1\n").unwrap();
        let cut_hyphen_words = vec![
            "vitab".into(),
            hyphen_tsv.to_string_lossy().into_owned(),
            "--cut".into(),
            "gene-i".into(),
        ];
        assert_eq!(
            dynamic_complete(3, &cut_hyphen_words),
            vec!["gene-id".to_string()]
        );

        let cut_flag_words = vec![
            "vitab".into(),
            hyphen_tsv.to_string_lossy().into_owned(),
            "--cut".into(),
            "-".into(),
        ];
        let cut_flags = dynamic_complete(3, &cut_flag_words);
        assert!(cut_flags.iter().any(|c| c == "-v"));
        assert!(cut_flags.iter().any(|c| c == "-f"));

        // 5. `dynamic_complete(0, ...)` and empty words never panic!
        assert!(dynamic_complete(0, &[]).is_empty());
        assert!(dynamic_complete(0, &["vitab".into()]).is_empty());

        // 6. Bash `COMP_WORDBREAKS` colon splitting (`maf`, `:`, `n`) and `=` splitting (`--sort`, `=`, `m`)
        let bash_sort_colon = vec![
            "vitab".into(),
            main_tsv.to_string_lossy().into_owned(),
            "--sort".into(),
            "maf".into(),
            ":".into(),
            "n".into(),
        ];
        assert_eq!(
            dynamic_complete(5, &bash_sort_colon),
            vec!["n".to_string(), "nr".to_string()]
        );
        let bash_eq = vec![
            "vitab".into(),
            main_tsv.to_string_lossy().into_owned(),
            "--sort".into(),
            "=".into(),
            "ma".into(),
        ];
        assert_eq!(dynamic_complete(4, &bash_eq), vec!["maf".to_string()]);

        // 7. Shell-quoted `--filter '$gene in @panel.tsv:$'` preserves outer quote!
        let quoted_filter_words = vec![
            "vitab".into(),
            main_tsv.to_string_lossy().into_owned(),
            "--filter".into(),
            format!("'$gene in @{}:$", ext_panel.display()),
        ];
        let quoted_cands = dynamic_complete(3, &quoted_filter_words);
        assert!(
            quoted_cands
                .iter()
                .any(|c| c.starts_with("'$gene in ") && c.ends_with(":$NF")),
            "expected quoted @file:$NF completion, got: {quoted_cands:?}"
        );

        // 8. `--unpack :ge` resolves empty col_tok to LAST column (`attributes`), and `-H` still completes `--unpack 3:`!
        let unpack_last_words = vec![
            "vitab".into(),
            main_tsv.to_string_lossy().into_owned(),
            "--unpack".into(),
            ":ge".into(),
        ];
        assert_eq!(
            dynamic_complete(3, &unpack_last_words),
            vec![":gene".to_string()]
        );
        let no_hdr_tsv = dir.join("nohdr.tsv");
        std::fs::write(&no_hdr_tsv, "chr1\t100\tgene=EGFR;ID=g1\n").unwrap();
        let no_hdr_unpack = vec![
            "vitab".into(),
            "-H".into(),
            no_hdr_tsv.to_string_lossy().into_owned(),
            "--unpack".into(),
            "3:ge".into(),
        ];
        assert_eq!(
            dynamic_complete(4, &no_hdr_unpack),
            vec!["3:gene".to_string()]
        );

        // 9. R2 fixes: Bash colon-rejoin boundaries (`--unpack :ge`, `--unpack :`, `--unpack=:ge`, `vitab : x`),
        //    Bash `--style=<Tab>` no double `=`, no-trailing-newline KV peek, shell-quoted `-d ','`,
        //    escaped `${a\}b}` parse_unpack_spec, and shell-safe `--quote` candidates!
        let bash_unpack_colon = vec![
            "vitab".into(),
            main_tsv.to_string_lossy().into_owned(),
            "--unpack".into(),
            ":".into(),
            "ge".into(),
        ];
        assert_eq!(
            dynamic_complete(4, &bash_unpack_colon),
            vec!["gene".to_string()]
        );
        let bash_unpack_eq_colon = vec![
            "vitab".into(),
            main_tsv.to_string_lossy().into_owned(),
            "--unpack".into(),
            "=".into(),
            ":".into(),
            "ge".into(),
        ];
        assert_eq!(
            dynamic_complete(5, &bash_unpack_eq_colon),
            vec!["gene".to_string()]
        );
        assert!(dynamic_complete(2, &["vitab".into(), ":".into(), "x".into()]).is_empty());

        let bash_style_eq = vec!["vitab".into(), "--style".into(), "=".into()];
        let style_hits = dynamic_complete(2, &bash_style_eq);
        assert!(
            style_hits.contains(&"rounded".to_string())
                && !style_hits.iter().any(|s| s.starts_with('=')),
            "Bash --style=<Tab> must not double `=`: {style_hits:?}"
        );

        let no_eol_tsv = dir.join("noeol.tsv");
        std::fs::write(&no_eol_tsv, "gene\tattributes\nEGFR\tID=g1;gene=EGFR").unwrap();
        let no_eol_kv = vec![
            "vitab".into(),
            no_eol_tsv.to_string_lossy().into_owned(),
            "--unpack".into(),
            "attributes:ge".into(),
        ];
        assert_eq!(
            dynamic_complete(3, &no_eol_kv),
            vec!["attributes:gene".to_string()]
        );

        let quoted_delim_csv = dir.join("qdelim.txt");
        std::fs::write(&quoted_delim_csv, "gene_id,score\nEGFR,0.9\n").unwrap();
        let quoted_delim_words = vec![
            "vitab".into(),
            "-d".into(),
            "','".into(),
            format!("\"{}\"", quoted_delim_csv.display()),
            "--cut".into(),
            "ge".into(),
        ];
        assert_eq!(
            dynamic_complete(5, &quoted_delim_words),
            vec!["gene_id".to_string()]
        );

        assert!(parse_unpack_spec("--unpack", r"${a\}b}:gene").is_ok());
        assert!(parse_unpack_spec("--unpack", r"${a\\b}:gene").is_ok());

        let quote_hits = dynamic_complete(2, &["vitab".into(), "--quote".into(), "".into()]);
        assert_eq!(quote_hits, vec!["'\"'".to_string(), "\"'\"".to_string()]);

        // R1-A (H1): `--unpack -s` / `--sep` shell completion (Zsh/Fish & Bash colon-split)
        let dbxref_tsv = dir.join("dbxref.tsv");
        std::fs::write(
            &dbxref_tsv,
            "gene\tDbxref\tcustom\nEGFR\tGeneID:54884,HGNC:HGNC:25991\tk1~v1/k2~v2\n",
        )
        .unwrap();
        let dbx_s = dbxref_tsv.to_string_lossy().into_owned();
        // `--unpack -<Tab>` offers `-s` and `--sep=`
        let mod_hits = dynamic_complete(
            3,
            &["vitab".into(), dbx_s.clone(), "--unpack".into(), "-".into()],
        );
        assert!(mod_hits.contains(&"-s".to_string()) && mod_hits.contains(&"--sep=".to_string()));
        // `--unpack -s <Tab>` offers delimiter presets
        let sep_hits = dynamic_complete(
            4,
            &[
                "vitab".into(),
                dbx_s.clone(),
                "--unpack".into(),
                "-s".into(),
                "".into(),
            ],
        );
        assert!(sep_hits.contains(&",:".to_string()));
        // `--unpack -s /~ +custom:k<Tab>` discovers keys under explicit `/~`
        let custom_hits = dynamic_complete(
            5,
            &[
                "vitab".into(),
                dbx_s.clone(),
                "--unpack".into(),
                "-s".into(),
                "/~".into(),
                "+custom:k".into(),
            ],
        );
        assert_eq!(
            custom_hits,
            vec!["+custom:k1".to_string(), "+custom:k2".to_string()]
        );
        // Bash colon-split: `--unpack -s ,: +Dbxref:Ge<Tab>` -> `["-s", ",", ":", "+Dbxref", ":", "Ge"]`
        let bash_sep_hits = dynamic_complete(
            8,
            &[
                "vitab".into(),
                dbx_s.clone(),
                "--unpack".into(),
                "-s".into(),
                ",".into(),
                ":".into(),
                "+Dbxref".into(),
                ":".into(),
                "Ge".into(),
            ],
        );
        assert_eq!(bash_sep_hits, vec!["GeneID".to_string()]);
        // Bash colon-split right after `-s ,: <Tab>` completes column names
        let bash_after_sep_cols = dynamic_complete(
            6,
            &[
                "vitab".into(),
                dbx_s,
                "--unpack".into(),
                "-s".into(),
                ",".into(),
                ":".into(),
                "Db".into(),
            ],
        );
        assert_eq!(bash_after_sep_cols, vec!["Dbxref".to_string()]);

        // R1-B (C1/H2/H3): `read_first_row_headers` on variable-column & space-delimited & quoted BED
        let var_bed = dir.join("var.bed");
        std::fs::write(
            &var_bed,
            "   \nchr1\t10\t20\nchr1\t30\t40\t\"5'UTR\"_peak\t500\t+\n",
        )
        .unwrap();
        assert_eq!(
            read_first_row_headers(&var_bed, b'\t', Some(b'"')),
            vec!["chrom", "chromStart", "chromEnd", "name", "score", "strand"]
        );
        let sp_bed = dir.join("sp.bed");
        std::fs::write(&sp_bed, "track type=bedGraph\nchr1 0 100 4.5\n").unwrap();
        assert_eq!(
            read_first_row_headers(&sp_bed, b'\t', Some(b'"')),
            vec!["chrom", "chromStart", "chromEnd", "value"]
        );

        // R2-A #1 & #3: Attached `-s,:` parses cleanly in `parse_args`, and Bash `=`-split
        // `-s ,=` completes column & KV keys properly!
        let parsed_attached = parse_args(vec![
            "vitab".into(),
            dbxref_tsv.to_string_lossy().into_owned(),
            "--unpack".into(),
            "-s,:".into(),
            "+Dbxref:GeneID".into(),
        ])
        .unwrap();
        assert!(matches!(
            parsed_attached.ops.first(),
            Some(crate::ops::PipelineOp::Unpack {
                sep: Some((b',', b':')),
                ..
            })
        ));
        let eq_tsv = dir.join("eqkv.tsv");
        std::fs::write(&eq_tsv, "id\tparams\n1\talpha=1,beta=2\n").unwrap();
        let eq_s = eq_tsv.to_string_lossy().into_owned();
        let bash_eq_sep_hits = dynamic_complete(
            8,
            &[
                "vitab".into(),
                eq_s,
                "--unpack".into(),
                "-s".into(),
                ",".into(),
                "=".into(),
                "params".into(),
                ":".into(),
                "al".into(),
            ],
        );
        assert_eq!(bash_eq_sep_hits, vec!["alpha".to_string()]);

        // R2-B #4: `:cli` preserves explicit `-d '\t'` on space-delimited BED files!
        let sp_t = DataTable::from_path_with_explicit_delimiter(
            &sp_bed,
            LoadOptions::default(),
            true,
        )
        .unwrap();
        let sp_v = crate::ops::TableView::initial(&sp_t);
        let cli_bed = format_cli_command_full_with_explicit(
            Some(&sp_bed.to_string_lossy()),
            Some(LoadOptions::default()),
            true,
            None,
            &sp_t,
            &sp_v,
        );
        assert!(cli_bed.contains("-d "), "expected explicit -d on BED replay: {cli_bed}");

        #[cfg(feature = "excel")]
        {
            let ex_xlsx = Path::new("examples/GRCh38.p14_genomic.gff.example.xlsx");
            if ex_xlsx.is_file() {
                let xlsx_kv = vec![
                    "vitab".into(),
                    ex_xlsx.to_string_lossy().into_owned(),
                    "--unpack".into(),
                    "attributes:ge".into(),
                ];
                let hits = dynamic_complete(3, &xlsx_kv);
                assert!(
                    hits.iter().any(|h| h == "attributes:gene"),
                    "expected live Excel KV key completion, got: {hits:?}"
                );
            }
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn cli_guards_single_dash_long_flags_output_flag_values_and_ci_delimiters() {
        // 1. Single-dash long-flag typos (`-output`, `-output=foo`, `-Filter`) rejected with hint!
        let err_out = parse_args(["vitab".into(), "-output".into(), "in.tsv".into()])
            .unwrap_err()
            .to_string();
        assert!(err_out.contains("did you mean '--output'?"), "got: {err_out}");

        let err_out_eq = parse_args(["vitab".into(), "-output=out.tsv".into(), "in.tsv".into()])
            .unwrap_err()
            .to_string();
        assert!(err_out_eq.contains("did you mean '--output'?"), "got: {err_out_eq}");

        let err_flt = parse_args(["vitab".into(), "in.tsv".into(), "-Filter".into(), "$a==1".into()])
            .unwrap_err()
            .to_string();
        assert!(err_flt.contains("did you mean '--filter'?"), "got: {err_flt}");

        // Attached short flags still work cleanly
        let ok_attached = parse_args(["vitab".into(), "in.tsv".into(), "-oout.tsv".into(), "-d,".into()]).unwrap();
        assert_eq!(ok_attached.output.as_deref(), Some(Path::new("out.tsv")));
        assert_eq!(ok_attached.delimiter, Some(b','));

        // 2. `-o` rejects CLI flags (`--pretty`, `--style=md`, `--`) while preserving `-o -`
        assert!(parse_args(["vitab".into(), "in.tsv".into(), "-o".into(), "--pretty".into()]).is_err());
        assert!(parse_args(["vitab".into(), "in.tsv".into(), "-o".into(), "--style=md".into()]).is_err());
        assert!(parse_args(["vitab".into(), "in.tsv".into(), "-o".into(), "--".into()]).is_err());
        let ok_stdout = parse_args(["vitab".into(), "in.tsv".into(), "-o".into(), "-".into()]).unwrap();
        assert_eq!(ok_stdout.output.as_deref(), Some(Path::new("-")));

        // 3. Case-insensitive delimiter presets (`COMMA`, `PIPE`) + preset list in error
        let ci_d = parse_args(["vitab".into(), "in.tsv".into(), "-d".into(), "COMMA".into(), "-D".into(), "PIPE".into()]).unwrap();
        assert_eq!(ci_d.delimiter, Some(b','));
        assert_eq!(ci_d.out_delimiter, Some(b'|'));
        let err_d = parse_args(["vitab".into(), "in.tsv".into(), "-d".into(), "bad".into()]).unwrap_err().to_string();
        assert!(err_d.contains("comma") && err_d.contains("pipe"), "got: {err_d}");
    }
}
