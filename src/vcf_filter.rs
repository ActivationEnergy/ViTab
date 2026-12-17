//! Typed predicates over current VCF records, independent of the visible column projection.

use std::borrow::Cow;
use std::cell::OnceCell;
use std::collections::{HashMap, HashSet};

use rayon::prelude::*;

use crate::expr::{ExprError, check_preview_cancel};
use crate::table::DataTable;

pub(crate) const RULE_PREFIX: &str = "vcf:";
const FIXED: [&str; 8] = [
    "#CHROM", "POS", "ID", "REF", "ALT", "QUAL", "FILTER", "INFO",
];

pub(crate) fn rule_body(expression: &str) -> Option<&str> {
    expression
        .trim_start()
        .strip_prefix(RULE_PREFIX)
        .map(str::trim)
}

pub(crate) fn rule_text(body: &str) -> String {
    format!("{RULE_PREFIX} {}", body.trim())
}

/// Read the source sample names, preserving their order and exact spelling.
pub(crate) fn header_samples(table: &DataTable) -> Result<Vec<&str>, String> {
    let header = table
        .raw_vcf_header()
        .ok_or("Open a VCF with a complete tab-separated #CHROM header")?;
    let mut lines = header.lines();
    let columns = lines.next_back().ok_or("Missing VCF column header")?;
    if !lines
        .next()
        .is_some_and(|line| line.starts_with("##fileformat=VCFv"))
        || lines.any(|line| !line.starts_with("##"))
    {
        return Err(
            "VCF header must start with ##fileformat and contain only metadata before #CHROM"
                .into(),
        );
    }
    let mut columns = columns.split('\t');
    if !FIXED
        .into_iter()
        .all(|expected| columns.next() == Some(expected))
    {
        return Err("Invalid VCF fixed columns in #CHROM header".into());
    }
    match columns.next() {
        None => Ok(Vec::new()),
        Some("FORMAT") => {
            let names: Vec<_> = columns.collect();
            let mut seen = HashSet::new();
            if names.is_empty()
                || names
                    .iter()
                    .any(|&name| name.is_empty() || !seen.insert(name))
            {
                return Err("VCF sample names must be present and unique".into());
            }
            Ok(names)
        }
        Some(_) => Err("Expected FORMAT before VCF sample names".into()),
    }
}

/// Use the same edited line and validation for native queries and output.
/// Untouched rows retain their original byte representation and lazy query checks.
pub(crate) fn effective_record(
    table: &DataTable,
    row: usize,
    sample_count: usize,
) -> Result<Cow<'_, str>, String> {
    let line = table.vcf_record(row)?;
    if let Cow::Owned(text) = &line {
        let record = validate_source_record(text, sample_count)?;
        validate_edit(table, &record)?;
    }
    Ok(line)
}

/// Check the mandatory text-record shape before passing a row to a native writer.
fn validate_source_record(line: &str, sample_count: usize) -> Result<Record<'_>, &'static str> {
    let record = Record::parse(line, sample_count != 0)?;
    if !record.fixed[1].bytes().all(|byte| byte.is_ascii_digit())
        || record.fixed[1].parse::<u32>().is_err()
    {
        return Err("invalid POS");
    }
    if sample_count > 0 {
        let mut actual = 0;
        for sample in record.samples.split('\t') {
            if sample.is_empty() {
                return Err("an empty sample field must be represented by .");
            }
            actual += 1;
        }
        if actual != sample_count {
            return Err("sample count does not match the #CHROM header");
        }
    }
    Ok(record)
}

pub(crate) fn validate_original(line: &str, sample_count: usize) -> Result<(), &'static str> {
    validate_source_record(line, sample_count).map(drop)
}

fn bases(s: &str) -> bool {
    !s.is_empty()
        && s.bytes().all(|b| matches!(b.to_ascii_uppercase(), b'A' | b'C' | b'G' | b'T' | b'N'))
}

// A paired breakend places one local sequence before or after a remote
// locus enclosed in two identical brackets.
fn paired_breakend(value: &str) -> bool {
    let Some(first) = value.find(['[', ']']) else { return false };
    let bracket = value.as_bytes()[first] as char;
    let Some((locus, suffix)) = value[first + 1..].split_once(bracket) else { return false };
    let prefix = &value[..first];
    if !(prefix.is_empty() && bases(suffix) || suffix.is_empty() && bases(prefix)) {
        return false;
    }
    locus.rsplit_once(':').is_some_and(|(chrom, pos)| {
        !chrom.is_empty() && !chrom.contains(['[', ']']) && chrom != "."
            && pos.bytes().all(|c| c.is_ascii_digit()) && pos.parse::<u32>().is_ok()
    })
}

fn validate_edit(table: &DataTable, record: &Record<'_>) -> Result<(), String> {
    let [chrom, _, id, reference, alt, qual, filter, info] = record.fixed;
    if chrom == "." || chrom.starts_with('#') || chrom.contains(char::is_whitespace) {
        return Err("invalid CHROM".into());
    }
    if id.contains(char::is_whitespace) || id.split(';').any(str::is_empty) {
        return Err("invalid ID".into());
    }
    if !bases(reference) {
        return Err("invalid REF".into());
    }
    if alt != "." && alt.split(',').any(|value| {
        value.contains(char::is_whitespace)
            || !(bases(value) || value == "*"
                || value.strip_prefix('<').and_then(|v| v.strip_suffix('>'))
                    .is_some_and(|v| !v.is_empty() && !v.contains(['<', '>', '[', ']']))
                || value.strip_prefix('.').or_else(|| value.strip_suffix('.')).is_some_and(bases)
                || paired_breakend(value))
    }) {
        return Err("invalid ALT".into());
    }
    if qual != "." && !qual.parse::<f64>().is_ok_and(|n| n.is_finite() && n >= 0.0) {
        return Err("invalid QUAL".into());
    }
    let dict = table.vcf_header_dict();
    if !matches!(filter, "." | "PASS") {
        let mut seen = HashSet::new();
        for name in filter.split(';') {
            if matches!(name, "" | "." | "0" | "PASS")
                || name.contains(char::is_whitespace)
                || !seen.insert(name)
                || !dict.is_some_and(|d| d.filter.contains_key(name))
            {
                return Err(format!("invalid, repeated or undeclared FILTER {name:?}"));
            }
        }
    }
    if info != "." {
        let mut seen = HashSet::new();
        for item in info.split(';') {
            let (key, value) = item.split_once('=').map_or((item, None), |(k, v)| (k, Some(v)));
            if key.is_empty() || key.contains(char::is_whitespace) {
                return Err(format!("invalid INFO key {key:?}"));
            }
            if !seen.insert(key) {
                return Err(format!("repeated INFO/{key}"));
            }
            let tag = dict.and_then(|d| d.info.get(key))
                .ok_or_else(|| format!("undeclared INFO/{key}"))?;
            validate_tag(record, tag, value, true, None)
                .map_err(|why| format!("INFO/{key}: {why}"))?;
        }
    }
    if record.samples.is_empty() {
        return Ok(());
    }
    if record.format == "." && record.samples.split('\t').all(|s| s == ".") {
        return Ok(());
    }
    let mut seen = HashSet::new();
    let mut tags = Vec::new();
    for key in record.format.split(':') {
        if key.is_empty()
            || key.contains(char::is_whitespace)
            || !seen.insert(key)
            || (key == "GT" && !tags.is_empty())
        {
            return Err(format!("invalid FORMAT key {key:?}: repeated key or misplaced GT"));
        }
        tags.push(dict.and_then(|d| d.format.get(key))
            .ok_or_else(|| format!("undeclared FORMAT/{key}"))?);
    }
    for (i, sample) in record.samples.split('\t').enumerate() {
        let mut ploidy = None;
        for (j, value) in sample.split(':').enumerate() {
            let tag = tags.get(j).ok_or_else(|| format!("sample {} exceeds FORMAT width", i + 1))?;
            if tag.id == "GT" {
                genotype(value, record)?;
                ploidy = (value != ".").then(|| genotype_alleles(value).count());
            }
            validate_tag(record, tag, Some(value), false, ploidy)
                .map_err(|why| format!("sample {} FORMAT/{}: {why}", i + 1, tag.id))?;
        }
    }
    Ok(())
}

enum ExpectedCount {
    Any,
    Exact(usize),
    AnyPloidyG,
}

fn genotype_combinations(alt_count: usize, ploidy: usize) -> Option<usize> {
    let mut count = 1usize;
    for i in 1..=ploidy {
        count = count.checked_mul(alt_count.checked_add(i)?)? / i;
    }
    Some(count)
}

fn validate_tag(
    record: &Record<'_>,
    tag: &crate::meta::VcfTagMeta,
    value: Option<&str>,
    info: bool,
    ploidy: Option<usize>,
) -> Result<(), &'static str> {
    if tag.conflicting {
        return Err("conflicting declarations");
    }
    let kind = tag.value_type.as_deref().ok_or("missing Type")?;
    let number = tag.number.as_deref().ok_or("missing Number")?;
    if info && kind == "Flag" && number == "0" && value.is_none() {
        return Ok(());
    }
    let value = value.ok_or("missing value")?;
    if !matches!(kind, "Integer" | "Float" | "String" | "Character") {
        return Err("invalid Type or non-bare flag");
    }
    if value == "." {
        return Ok(());
    }
    let expected = match number {
        "." => ExpectedCount::Any,
        "A" => ExpectedCount::Exact(record.alt_count),
        "R" => ExpectedCount::Exact(record.alt_count + 1),
        "G" => match ploidy {
            Some(p) => ExpectedCount::Exact(
                genotype_combinations(record.alt_count, p).ok_or("Number=G overflow")?,
            ),
            None => ExpectedCount::AnyPloidyG,
        },
        n => ExpectedCount::Exact(n.parse::<usize>().map_err(|_| "unsupported Number")?),
    };
    let mut count = 0;
    for item in value.split(',') {
        count += 1;
        if item == "." {
            continue;
        }
        if item.is_empty() || item.contains([';', '=']) || item.contains(char::is_whitespace) {
            return Err("empty or unescaped value");
        }
        match kind {
            "Integer" if item.parse::<i32>().is_err() => return Err("invalid Integer"),
            "Float" if item.parse::<f64>().is_err() => return Err("invalid Float"),
            "Character" if item.chars().count() != 1 => return Err("invalid Character"),
            _ => {}
        }
    }
    match expected {
        ExpectedCount::Any => {}
        ExpectedCount::Exact(n) => {
            if n != count {
                return Err("value count does not match Number");
            }
        }
        ExpectedCount::AnyPloidyG => {
            let mut matched = false;
            for p in 1..=8 {
                let Some(c) = genotype_combinations(record.alt_count, p) else {
                    break;
                };
                if c == count {
                    matched = true;
                    break;
                }
                if c > count {
                    break;
                }
            }
            if !matched {
                return Err("value count does not match Number");
            }
        }
    }
    Ok(())
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Integer,
    Float,
    Text,
    Filter,
    Genotype,
    Flag,
}

#[derive(Clone, Copy)]
enum Width {
    Exact(usize),
    Alt,
    RefAlt,
    Variable,
}

#[derive(Clone, Copy)]
enum Element {
    Scalar,
    Index(usize),
    Any,
}

#[derive(Clone, Copy)]
enum Source {
    Column(usize),
    Info,
    Format,
}

struct Field {
    label: String,
    source: Source,
    kind: Kind,
    width: Option<Width>,
    element: Element,
}

impl Field {
    fn allele_use(&self) -> (bool, bool) {
        let allele_specific = match (self.width, self.element) {
            (Some(Width::RefAlt), Element::Index(0)) => false,
            (Some(Width::Alt | Width::RefAlt), _) => true,
            _ => false,
        };
        (
            allele_specific,
            allele_specific && matches!(self.element, Element::Any),
        )
    }

    fn number(&self, value: &str) -> Result<Option<f64>, String> {
        let parsed = if self.kind == Kind::Integer {
            value.parse::<i32>().map(f64::from).ok()
        } else {
            value.parse::<f64>().ok()
        };
        let number = parsed
            .ok_or_else(|| format!("{} has an invalid numeric value {value:?}", self.label))?;
        Ok(number.is_finite().then_some(number))
    }

    fn value<'a>(
        &self,
        record: &Record<'a>,
        sample: Option<&'a str>,
    ) -> Result<Option<&'a str>, String> {
        let value = match self.source {
            Source::Column(index) => Some(record.fixed[index]),
            Source::Info => {
                let key = &self.label["INFO/".len()..];
                let mut matches = record.fixed[7].split(';').filter_map(|entry| {
                    let (name, value) = entry
                        .split_once('=')
                        .map_or((entry, None), |(name, value)| (name, Some(value)));
                    (name == key).then_some(value)
                });
                let first = matches.next();
                if matches.next().is_some() {
                    return Err(format!("{} occurs more than once", self.label));
                }
                match (self.kind, first) {
                    (Kind::Flag, Some(None)) => Some("true"),
                    (Kind::Flag, None) => Some("false"),
                    (Kind::Flag, Some(Some(_))) => {
                        return Err(format!("{} must be a bare VCF flag", self.label));
                    }
                    (_, Some(None)) => return Err(format!("{} requires a value", self.label)),
                    (_, value) => value.flatten(),
                }
            }
            Source::Format => {
                let sample = sample.ok_or("FORMAT field requires a sample")?;
                let key = &self.label["FMT/".len()..];
                let index = record
                    .format_indices
                    .get_or_init(|| {
                        let mut keys = HashMap::new();
                        for (index, key) in record.format.split(':').enumerate() {
                            if key == "." && index == 0 && record.format == "." {
                                break;
                            }
                            if key.is_empty() || keys.insert(key, index).is_some() {
                                return Err("empty or repeated FORMAT key");
                            }
                        }
                        Ok(keys)
                    })
                    .as_ref()
                    .map_err(|error| error.to_string())?
                    .get(key);
                index.and_then(|&index| sample.split(':').nth(index))
            }
        };
        if value == Some("") {
            return Err(format!(
                "{} has an empty value; use . for missing",
                self.label
            ));
        }
        if value == Some(".") && self.kind != Kind::Filter {
            return Ok(None);
        }
        if let (Some(value), Some(width)) = (value, self.width) {
            let expected = match width {
                Width::Exact(size) => Some(size),
                Width::Alt => Some(record.alt_count),
                Width::RefAlt => Some(record.alt_count + 1),
                Width::Variable => None,
            };
            let mut actual = 0;
            for element in value.split(',') {
                if element.is_empty() {
                    return Err(format!(
                        "{} has an empty array element; use . for missing",
                        self.label
                    ));
                }
                actual += 1;
            }
            if let Some(expected) = expected
                && expected != actual
            {
                return Err(format!(
                    "{} has {actual} values; expected {expected}",
                    self.label
                ));
            }
        }
        Ok(value)
    }

    fn eval<'a>(
        &self,
        record: &Record<'a>,
        sample: Option<&'a str>,
        mut predicate: impl FnMut(Option<&str>) -> Evaluation,
    ) -> Evaluation {
        let value = self.value(record, sample)?;
        match (self.element, value) {
            (Element::Scalar, value) => predicate(value),
            (_, None) => predicate(None),
            (Element::Index(index), Some(value)) => predicate(
                value
                    .split(',')
                    .nth(index)
                    .filter(|&element| element != "."),
            ),
            (Element::Any, Some(value)) => reduce(
                value
                    .split(',')
                    .map(|element| predicate((element != ".").then_some(element))),
                false,
            ),
        }
    }
}

struct Record<'a> {
    fixed: [&'a str; 8],
    format: &'a str,
    samples: &'a str,
    format_indices: OnceCell<Result<HashMap<&'a str, usize>, &'static str>>,
    alt_count: usize,
}

impl<'a> Record<'a> {
    fn parse(line: &'a str, has_samples: bool) -> Result<Self, &'static str> {
        let mut fields = line.splitn(10, '\t');
        let fixed = std::array::from_fn(|_| fields.next().unwrap_or(""));
        if fixed[0].starts_with('#') || fixed.iter().any(|value| value.is_empty()) {
            return Err("incomplete VCF data record");
        }
        let (format, samples) = if has_samples {
            (
                fields.next().ok_or("missing FORMAT column")?,
                fields.next().ok_or("missing sample columns")?,
            )
        } else {
            if fields.next().is_some() {
                return Err("sample fields are present in a sites-only VCF");
            }
            ("", "")
        };
        if has_samples && format.is_empty() {
            return Err("empty FORMAT column");
        }
        let alt_count = if fixed[4] == "." {
            0
        } else {
            fixed[4].split(',').count()
        };
        Ok(Self {
            fixed,
            format,
            samples,
            format_indices: OnceCell::new(),
            alt_count,
        })
    }
}

#[derive(Clone, Copy)]
enum Compare {
    Eq,
    Ne,
    Ge,
    Le,
    Gt,
    Lt,
}

impl Compare {
    fn test(self, order: std::cmp::Ordering) -> bool {
        use std::cmp::Ordering::{Equal, Greater, Less};
        match self {
            Self::Eq => order == Equal,
            Self::Ne => order != Equal,
            Self::Ge => order != Less,
            Self::Le => order != Greater,
            Self::Gt => order == Greater,
            Self::Lt => order == Less,
        }
    }

    fn equality(self, equal: bool) -> bool {
        match self {
            Self::Eq => equal,
            Self::Ne => !equal,
            _ => false,
        }
    }

    fn is_equality(self) -> bool {
        matches!(self, Self::Eq | Self::Ne)
    }
}

enum Literal {
    Number(f64),
    Text(String),
}

enum Predicate {
    And(Vec<Self>),
    Or(Vec<Self>),
    Not(Box<Self>),
    AnySample(Box<Self>),
    Sample(usize, Box<Self>),
    Missing(Field),
    HasFilter(String),
    Flag(Field),
    Compare(Field, Compare, Literal),
}

// None means unknown. A missing comparison cannot become a match through negation.
type Evaluation = Result<Option<bool>, String>;

fn reduce(values: impl IntoIterator<Item = Evaluation>, all: bool) -> Evaluation {
    let mut unknown = false;
    for value in values {
        match value? {
            Some(value) if value != all => return Ok(Some(value)),
            None => unknown = true,
            _ => {}
        }
    }
    Ok((!unknown).then_some(all))
}

impl Predicate {
    fn allele_use(&self) -> (bool, bool) {
        match self {
            Self::And(items) | Self::Or(items) => items.iter().map(Self::allele_use).fold(
                (false, false),
                |(allele, wildcard), (next_allele, next_wildcard)| {
                    (allele || next_allele, wildcard || next_wildcard)
                },
            ),
            Self::Not(inner) | Self::AnySample(inner) | Self::Sample(_, inner) => {
                inner.allele_use()
            }
            Self::Missing(field) | Self::Compare(field, ..) => field.allele_use(),
            _ => (false, false),
        }
    }

    fn eval<'a>(
        &self,
        row: &Record<'a>,
        sample: Option<&'a str>,
        sample_count: usize,
    ) -> Evaluation {
        match self {
            Self::And(items) => reduce(items.iter().map(|item| item.eval(row, sample, sample_count)), true),
            Self::Or(items) => reduce(items.iter().map(|item| item.eval(row, sample, sample_count)), false),
            Self::Not(predicate) => Ok(predicate.eval(row, sample, sample_count)?.map(|value| !value)),
            Self::AnySample(predicate) => {
                let mut cells = row.samples.split('\t');
                reduce((0..sample_count).map(|_| {
                    let sample = cells.next().ok_or("missing sample column")?;
                    predicate.eval(row, Some(sample), sample_count)
                }), false)
            }
            Self::Sample(index, predicate) => {
                let sample = row.samples.split('\t').nth(*index).ok_or("missing selected sample column")?;
                predicate.eval(row, Some(sample), sample_count)
            }
            Self::Missing(field) => field.eval(row, sample, |value| {
                let missing = match (field.kind, value) {
                    (_, None | Some(".")) => true,
                    (Kind::Genotype, Some(gt)) => genotype(gt, row)?.missing,
                    (Kind::Integer | Kind::Float, Some(value)) => field.number(value)?.is_none(),
                    _ => false,
                };
                Ok(Some(missing))
            }),
            Self::HasFilter(label) => Ok(Some(row.fixed[6].split(';').any(|code| code == label))),
            Self::Flag(field) => field.eval(row, sample, |value| Ok(value.map(|flag| flag == "true"))),
            Self::Compare(field, operator, literal) => field.eval(row, sample, |value| {
                let Some(value) = value else {
                    if matches!(literal, Literal::Text(text) if field.kind == Kind::Genotype && text == "missing") {
                        return Ok(Some(operator.equality(true)));
                    }
                    return Ok(None);
                };
                match literal {
                    Literal::Number(right) => Ok(field.number(value)?
                        .map(|number| operator.test(number.partial_cmp(right).expect("finite comparison")))),
                    Literal::Text(right) if field.kind == Kind::Genotype => {
                        let gt = genotype(value, row)?;
                        let equal = match right.as_str() {
                            "missing" => Some(gt.missing),
                            _ if gt.missing && !is_gt_literal(right) => None,
                            "alt" => Some(gt.alternate),
                            "ref" => Some(!gt.nonreference),
                            "het" if !gt.placeholder => Some(gt.heterogeneous),
                            "hom" if !gt.placeholder => Some(!gt.heterogeneous),
                            "het" | "hom" => None,
                            _ => Some(value == right),
                        };
                        Ok(equal.map(|equal| operator.equality(equal)))
                    }
                    Literal::Text(right) if field.kind == Kind::Filter => {
                        let equal = value.split(';').all(|label| right.split(';').any(|other| label == other))
                            && right.split(';').all(|label| value.split(';').any(|other| label == other));
                        Ok(Some(operator.equality(equal)))
                    }
                    Literal::Text(right) => Ok(Some(operator.equality(value == right))),
                }
            }),
        }
    }
}

#[derive(Default)]
struct Genotype {
    missing: bool,
    alternate: bool,
    nonreference: bool,
    heterogeneous: bool,
    placeholder: bool,
}

fn genotype_alleles(gt: &str) -> impl Iterator<Item = &str> {
    gt.split(['/', '|'])
}

fn genotype_index(allele: &str) -> Option<usize> {
    if allele.bytes().all(|byte| byte.is_ascii_digit()) {
        allele.parse().ok()
    } else {
        None
    }
}

fn is_gt_literal(gt: &str) -> bool {
    genotype_alleles(gt).all(|allele| allele == "." || genotype_index(allele).is_some())
}

fn genotype(gt: &str, row: &Record<'_>) -> Result<Genotype, String> {
    let mut result = Genotype::default();
    let mut first = None;
    for allele in genotype_alleles(gt) {
        if allele == "." {
            result.missing = true;
            continue;
        }
        let index = genotype_index(allele).ok_or_else(|| format!("Invalid FMT/GT value {gt:?}"))?;
        if index > row.alt_count {
            return Err(format!("FMT/GT allele {index} exceeds the ALT count"));
        }
        if index != 0 {
            result.nonreference = true;
            let alt = row.fixed[4]
                .split(',')
                .nth(index - 1)
                .expect("validated ALT index");
            if matches!(alt, "<NON_REF>" | "<*>") {
                result.placeholder = true;
            } else {
                result.alternate = true;
            }
        }
        result.heterogeneous |= *first.get_or_insert(index) != index;
    }
    Ok(result)
}

pub(crate) struct Query {
    predicate: Predicate,
    sample_count: usize,
}

impl Query {
    pub(crate) fn compile(expression: &str, table: &DataTable) -> Result<Self, String> {
        let samples = header_samples(table)?;
        let mut parser = Parser {
            text: expression,
            remaining: expression,
            table,
            samples: &samples,
        };
        let predicate = parser.expression(0, false)?;
        if !parser.remaining.trim().is_empty() {
            return Err(parser.error("unexpected text after the VCF expression"));
        }
        Ok(Self {
            predicate,
            sample_count: samples.len(),
        })
    }

    fn keeps(&self, table: &DataTable, row: u32) -> Result<bool, ExprError> {
        let result = (|| {
            let raw = effective_record(table, row as usize, self.sample_count)?;
            let record = Record::parse(&raw, self.sample_count != 0)?;
            self.predicate.eval(&record, None, self.sample_count)
        })();
        result
            .map(|value| value == Some(true))
            .map_err(|error| ExprError::Vcf(format!("VCF record {}: {error}", u64::from(row) + 1)))
    }

    pub(crate) fn retain(
        &self,
        table: &DataTable,
        mut rows: Vec<u32>,
        parallel: bool,
        cancel: Option<&dyn Fn() -> bool>,
    ) -> Result<Vec<u32>, ExprError> {
        if parallel && cancel.is_none() {
            // Chunks preserve input order and the first malformed-record diagnostic.
            let chunks: Vec<Result<Vec<_>, _>> = rows
                .par_chunks(1024)
                .map(|chunk| {
                    chunk
                        .iter()
                        .copied()
                        .filter_map(|row| match self.keeps(table, row) {
                            Ok(true) => Some(Ok(row)),
                            Ok(false) => None,
                            Err(error) => Some(Err(error)),
                        })
                        .collect()
                })
                .collect();
            rows.clear();
            for chunk in chunks {
                rows.extend(chunk?);
            }
        } else {
            let mut kept = 0;
            for index in 0..rows.len() {
                if index % 64 == 0 {
                    check_preview_cancel(cancel)?;
                }
                let row = rows[index];
                if self.keeps(table, row)? {
                    rows[kept] = row;
                    kept += 1;
                }
            }
            rows.truncate(kept);
        }
        Ok(rows)
    }
}

struct Parser<'a> {
    text: &'a str,
    remaining: &'a str,
    table: &'a DataTable,
    samples: &'a [&'a str],
}

impl<'a> Parser<'a> {
    fn error(&self, message: &str) -> String {
        format!(
            "{message} at byte {}",
            self.text.len() - self.remaining.trim_start().len()
        )
    }

    fn take(&mut self, token: &str) -> bool {
        if let Some(rest) = self.remaining.trim_start().strip_prefix(token) {
            self.remaining = rest;
            true
        } else {
            false
        }
    }

    fn require(&mut self, token: &str) -> Result<(), String> {
        self.take(token)
            .then_some(())
            .ok_or_else(|| self.error(&format!("expected {token:?}")))
    }

    fn word(&mut self) -> &'a str {
        let rest = self.remaining.trim_start();
        let end = rest
            .find(|ch: char| {
                !ch.is_ascii_alphanumeric() && !matches!(ch, '_' | '/' | '.' | '-' | '+')
            })
            .unwrap_or(rest.len());
        self.remaining = &rest[end..];
        &rest[..end]
    }

    fn quoted(&mut self) -> Result<String, String> {
        let rest = self.remaining.trim_start();
        if !rest.starts_with('"') {
            return Err(self.error("expected a double-quoted string"));
        }
        let mut escaped = false;
        for (offset, byte) in rest.bytes().enumerate().skip(1) {
            if escaped {
                escaped = false;
            } else if byte == b'\\' {
                escaped = true;
            } else if byte == b'"' {
                let value = serde_json::from_str(&rest[..=offset])
                    .map_err(|_| self.error("invalid string escape"))?;
                self.remaining = &rest[offset + 1..];
                return Ok(value);
            }
        }
        Err(self.error("unterminated string"))
    }

    fn expression(&mut self, depth: usize, in_sample: bool) -> Result<Predicate, String> {
        let first = self.conjunction(depth, in_sample)?;
        if !self.take("||") {
            return Ok(first);
        }
        let mut terms = vec![first];
        loop {
            terms.push(self.conjunction(depth, in_sample)?);
            if !self.take("||") {
                return Ok(Predicate::Or(terms));
            }
        }
    }

    fn conjunction(&mut self, depth: usize, in_sample: bool) -> Result<Predicate, String> {
        let first = self.atom(depth, in_sample)?;
        if !self.take("&&") {
            return Ok(first);
        }
        let (mut seen_allele, mut seen_wildcard) = first.allele_use();
        let mut terms = vec![first];
        loop {
            let next = self.atom(depth, in_sample)?;
            let (allele, wildcard) = next.allele_use();
            if (seen_wildcard && allele) || (seen_allele && wildcard) {
                return Err(self.error(
                    "use the same explicit ALT index for combined allele-array conditions",
                ));
            }
            seen_allele |= allele;
            seen_wildcard |= wildcard;
            terms.push(next);
            if !self.take("&&") {
                return Ok(Predicate::And(terms));
            }
        }
    }

    fn atom(&mut self, depth: usize, in_sample: bool) -> Result<Predicate, String> {
        if depth >= 64 {
            return Err(self.error("VCF expression is nested too deeply"));
        }
        if self.take("!") {
            return Ok(Predicate::Not(Box::new(self.atom(depth + 1, in_sample)?)));
        }
        if self.take("(") {
            let inner = self.expression(depth + 1, in_sample)?;
            self.require(")")?;
            return Ok(inner);
        }
        let word = self.word();
        match word {
            "any_sample" | "sample" => {
                if in_sample {
                    return Err(self.error("sample functions cannot be nested"));
                }
                if self.samples.is_empty() {
                    return Err(self.error("the VCF has no sample columns"));
                }
                self.require("(")?;
                let index = if word == "sample" {
                    let name = self.quoted()?;
                    self.require(",")?;
                    Some(
                        self.samples
                            .iter()
                            .position(|&sample| sample == name)
                            .ok_or_else(|| self.error(&format!("unknown sample {name:?}")))?,
                    )
                } else {
                    None
                };
                let inner = Box::new(self.expression(depth + 1, true)?);
                self.require(")")?;
                Ok(match index {
                    Some(index) => Predicate::Sample(index, inner),
                    None => Predicate::AnySample(inner),
                })
            }
            "is_na" => {
                self.require("(")?;
                let name = self.word();
                let field = self.field(name, in_sample)?;
                self.require(")")?;
                Ok(Predicate::Missing(field))
            }
            "has_filter" => {
                self.require("(")?;
                let label = self.quoted()?;
                self.require(")")?;
                if label.is_empty() || label.contains(';') || label == "." {
                    return Err(self.error("has_filter requires one FILTER label; use FILTER == \".\" for unfiltered records"));
                }
                Ok(Predicate::HasFilter(label))
            }
            _ => {
                let field = self.field(word, in_sample)?;
                if field.kind == Kind::Flag {
                    return Ok(Predicate::Flag(field));
                }
                let operator = [
                    ("==", Compare::Eq),
                    ("!=", Compare::Ne),
                    (">=", Compare::Ge),
                    ("<=", Compare::Le),
                    (">", Compare::Gt),
                    ("<", Compare::Lt),
                ]
                .into_iter()
                .find_map(|(token, op)| self.take(token).then_some(op))
                .ok_or_else(|| self.error("expected ==, !=, >=, <=, > or <"))?;
                let literal = if matches!(field.kind, Kind::Integer | Kind::Float) {
                    let number = self
                        .word()
                        .parse::<f64>()
                        .ok()
                        .filter(|value| value.is_finite())
                        .ok_or_else(|| {
                            self.error(
                                "expected a finite number; use is_na(...) for missing values",
                            )
                        })?;
                    Literal::Number(number)
                } else {
                    if !operator.is_equality() {
                        return Err(self.error("text and genotype values require == or !="));
                    }
                    let text = self.quoted()?;
                    if field.kind == Kind::Genotype
                        && !matches!(text.as_str(), "alt" | "ref" | "het" | "hom" | "missing")
                        && !is_gt_literal(&text)
                    {
                        return Err(
                            self.error("expected a genotype or one of alt, ref, het, hom, missing")
                        );
                    }
                    Literal::Text(text)
                };
                Ok(Predicate::Compare(field, operator, literal))
            }
        }
    }

    fn field(&mut self, label: &str, in_sample: bool) -> Result<Field, String> {
        let (source, kind, width) = if let Some((namespace, key)) = label.split_once('/') {
            let dictionary = self.table.vcf_header_dict();
            let (source, metadata) = match namespace {
                "INFO" => (Source::Info, dictionary.and_then(|dict| dict.info.get(key))),
                "FMT" => {
                    if !in_sample {
                        return Err(self.error("FMT fields require sample(...) or any_sample(...)"));
                    }
                    (
                        Source::Format,
                        dictionary.and_then(|dict| dict.format.get(key)),
                    )
                }
                _ => return Err(self.error("use INFO/ or FMT/ for a VCF tag")),
            };
            let tag =
                metadata.ok_or_else(|| self.error(&format!("undeclared VCF tag {label:?}")))?;
            if tag.conflicting {
                return Err(self.error(&format!(
                    "conflicting Number or Type declarations for {label}"
                )));
            }
            let kind = match (namespace, key, tag.value_type.as_deref()) {
                ("FMT", "GT", Some("String")) => Kind::Genotype,
                (_, _, Some("Integer")) => Kind::Integer,
                (_, _, Some("Float")) => Kind::Float,
                (_, _, Some("String" | "Character")) => Kind::Text,
                ("INFO", _, Some("Flag")) => Kind::Flag,
                _ => return Err(self.error(&format!("unsupported or missing Type for {label}"))),
            };
            let width = match (kind, tag.number.as_deref()) {
                (Kind::Flag, Some("0")) => None,
                (Kind::Flag, _) => return Err(self.error(&format!("invalid Number for {label}"))),
                (_, Some("1")) => None,
                (Kind::Genotype, _) => {
                    return Err(self.error(&format!("invalid Number for {label}")));
                }
                (_, Some("A")) => Some(Width::Alt),
                (_, Some("R")) => Some(Width::RefAlt),
                (_, Some(".")) => Some(Width::Variable),
                (_, Some(number)) if number.parse::<usize>().is_ok_and(|size| size > 1) => {
                    Some(Width::Exact(number.parse().expect("validated Number")))
                }
                _ => return Err(self.error(&format!("unsupported or missing Number for {label}"))),
            };
            (source, kind, width)
        } else {
            match label {
                "CHROM" => (Source::Column(0), Kind::Text, None),
                "POS" => (Source::Column(1), Kind::Integer, None),
                "ID" => (Source::Column(2), Kind::Text, None),
                "REF" => (Source::Column(3), Kind::Text, None),
                "ALT" => (Source::Column(4), Kind::Text, Some(Width::Alt)),
                "QUAL" => (Source::Column(5), Kind::Float, None),
                "FILTER" => (Source::Column(6), Kind::Filter, None),
                _ => {
                    return Err(self.error(&format!(
                        "unknown VCF field {label:?}; use INFO/ or FMT/ for tags"
                    )));
                }
            }
        };
        let element = if self.take("[") {
            if width.is_none() {
                return Err(self.error("cannot index a scalar field"));
            }
            let element = if self.take("*") {
                Element::Any
            } else {
                Element::Index(
                    self.word()
                        .parse()
                        .map_err(|_| self.error("expected a zero-based array index or *"))?,
                )
            };
            self.require("]")?;
            element
        } else {
            if width.is_some() {
                return Err(self.error("use a zero-based array index or [*] for this field"));
            }
            Element::Scalar
        };
        Ok(Field {
            label: label.into(),
            source,
            kind,
            width,
            element,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{BioFormat, LoadOptions};

    const VCF: &str = include_str!("../tests/fixtures/vcf-filter.vcf");

    fn load(input: &str) -> DataTable {
        DataTable::from_reader_with_format(
            input.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::Vcf,
        )
        .unwrap()
    }

    fn ids(table: &DataTable, expression: &str) -> Vec<String> {
        Query::compile(expression, table)
            .unwrap()
            .retain(table, (0..table.num_rows() as u32).collect(), false, None)
            .unwrap()
            .into_iter()
            .map(|row| table.cell(row as usize, 2).into_owned())
            .collect()
    }

    #[test]
    fn edited_breakends_require_a_sequence_and_a_paired_remote_locus() {
        let mut table = load(VCF);
        let mut edit = |alt: &str| {
            table.restore_cell_edits(table.with_cell_edits([(0, 4, alt.to_owned())]));
            effective_record(&table, 0, header_samples(&table).unwrap().len()).map(drop)
        };
        for bad in ["[", "G[chr2:24]", "G[:24[", "G]chr2:x]", "[chr2:33[", "A]chr2:33]T"] {
            assert!(edit(bad).unwrap_err().contains("invalid ALT"), "{bad}");
        }
        for alt in ["G[chr2:24[", "G]chr2:24]", "[chr2:24[G", "]chr2:24]G"] {
            edit(alt).unwrap();
        }
    }

    #[test]
    fn samples_use_one_sample_and_each_records_format_order() {
        let table = load(VCF);
        assert_eq!(
            ids(
                &table,
                "any_sample(FMT/GT == \"alt\" && FMT/DP >= 10 && FMT/GQ >= 20)"
            ),
            ["same-sample"]
        );
        assert_eq!(
            ids(
                &table,
                "any_sample(FMT/DP >= 10) && any_sample(FMT/GQ >= 20)"
            ),
            ["cross-sample", "same-sample", "placeholder",]
        );
        assert_eq!(
            ids(
                &table,
                "sample(\"A\", FMT/AD[1] >= 10 && FMT/GT == \"0|1\")"
            ),
            ["same-sample"]
        );
        assert_eq!(
            ids(&table, "sample(\"A\", FMT/GT == \"missing\")"),
            ["partial-gt"]
        );
        assert_eq!(
            ids(&table, "sample(\"A\", is_na(FMT/GQ))"),
            ["partial-gt", "omitted-gq"]
        );
        assert!(Query::compile("FMT/DP > 10", &table).is_err());
        assert!(Query::compile("sample(\"a\", FMT/DP > 10)", &table).is_err());
    }

    #[test]
    fn missing_and_wildcard_conditions_never_silently_expand_matches() {
        let table = load(VCF);
        assert_eq!(
            ids(&table, "INFO/DP != 25"),
            ["same-sample", "cross-alt", "same-alt", "placeholder"]
        );
        assert_eq!(ids(&table, "!(INFO/DP >= 20)"), ["cross-alt", "same-alt"]);
        assert_eq!(
            ids(&table, "is_na(INFO/DP) || INFO/DB"),
            ["cross-sample", "partial-gt", "omitted-gq"]
        );
        assert_eq!(ids(&table, "FILTER == \".\""), ["partial-gt"]);
        assert_eq!(
            ids(
                &table,
                "FILTER == \"LowQual;LowDP\" && has_filter(\"LowDP\")"
            ),
            ["cross-alt", "same-alt"]
        );
        assert_eq!(
            ids(&table, "INFO/AF[1] >= 0.10 && INFO/AC[1] >= 5"),
            ["same-alt"]
        );
        assert_eq!(
            ids(&table, "INFO/AF[*] >= 0.10"),
            ["cross-sample", "same-sample", "cross-alt", "same-alt"]
        );
        assert!(
            Query::compile(
                "INFO/AF[*] >= 0.10 && (INFO/DP > 5 || INFO/AC[*] >= 5)",
                &table
            )
            .is_err()
        );
        assert!(Query::compile("INFO/AF >= 0.10", &table).is_err());
        assert!(Query::compile("INFO/DP > 5 & QUAL > 10", &table).is_err());
    }

    #[test]
    fn fixed_and_wildcard_allele_combinations_require_resolution() {
        let table = load(VCF);
        assert!(Query::compile("INFO/AF[*] >= 0.10 && INFO/AC[1] >= 5", &table).is_err());
        assert!(Query::compile("!is_na(INFO/AF[*]) && INFO/AC[1] >= 5", &table).is_err());
        assert!(
            Query::compile(
                "(INFO/AF[*] >= 0.10 || (INFO/AF[1] >= 0.10 && INFO/AC[1] >= 5)) && QUAL >= 20",
                &table
            )
            .is_ok()
        );
        assert!(
            Query::compile(
                "INFO/AF[*] >= 0.10 && sample(\"A\", FMT/AD[0] >= 10)",
                &table
            )
            .is_ok()
        );
    }

    #[test]
    fn invalid_numeric_fields_do_not_become_known_via_is_na() {
        let table = load(&VCF.replace("DP=25", "DP=abc"));
        let query = Query::compile("!is_na(INFO/DP)", &table).unwrap();
        assert!(
            query
                .retain(&table, vec![0], false, None)
                .unwrap_err()
                .to_string()
                .contains("invalid numeric value")
        );
        let table = load(&VCF.replace("AF=0.02,0.20", "AF=0.02,"));
        let query = Query::compile("INFO/AF[*] >= 0.01", &table).unwrap();
        assert!(
            query
                .retain(&table, vec![3], false, None)
                .unwrap_err()
                .to_string()
                .contains("empty array element")
        );
        let table = load(VCF);
        assert!(Query::compile("sample(\"A\", FMT/GT == \"0/+1\")", &table).is_err());
    }

    #[test]
    fn inconsistent_header_types_do_not_silently_choose_a_declaration() {
        let original = "##INFO=<ID=DP,Number=1,Type=Integer,Description=\"Read depth\">";
        let conflicting =
            format!("{original}\n##INFO=<ID=DP,Number=1,Type=String,Description=\"Conflicting\">");
        let table = load(&VCF.replace(original, &conflicting));
        let result = Query::compile("INFO/DP == \"25\"", &table);
        assert!(matches!(result, Err(message) if message.contains("conflicting Number or Type")));
    }

    #[test]
    fn malformed_allele_arrays_fail_with_record_and_field() {
        let table = load(&VCF.replace("AF=0.02,0.20;AC=8,2", "AF=0.30;AC=8,2"));
        let result = Query::compile("INFO/AF[*] >= 0.10", &table)
            .unwrap()
            .retain(&table, (0..table.num_rows() as u32).collect(), true, None);
        let error = result.unwrap_err().to_string();
        assert!(
            error.contains("VCF record 4")
                && error.contains("INFO/AF")
                && error.contains("expected 2"),
            "{error}"
        );
    }

    #[test]
    fn validate_edit_handles_missing_gt_pl_empty_filter_desc_spaces_and_leading_slash() {
        let text = "\
##fileformat=VCFv4.3
##FILTER=<ID=LowQual,Description=\"\">
##INFO=<ID=NOTE,Number=1,Type=String,Description=\"Free text\">
##FORMAT=<ID=GT,Number=1,Type=String,Description=\"Genotype\">
##FORMAT=<ID=PL,Number=G,Type=Integer,Description=\"Phred likelihoods\">
#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\tFORMAT\tS1
chr1\t100\t.\tA\tG\t30\tLowQual\tNOTE=ok\tGT:PL\t.:0,0,0
";
        let table = load(text);
        let line = table.vcf_record(0).unwrap();
        let rec = validate_source_record(&line, 1).unwrap();
        // Missing GT "." with 3 diploid PL values and empty-description FILTER must pass.
        validate_edit(&table, &rec).unwrap();
        assert_eq!(
            table.vcf_header_dict().unwrap().describe_filter("LowQual"),
            None
        );

        // Whitespace in INFO string value must be rejected.
        let bad_info = load(&text.replace("NOTE=ok", "NOTE=hello world"));
        let bad_info_line = bad_info.vcf_record(0).unwrap();
        let bad_info_rec = validate_source_record(&bad_info_line, 1).unwrap();
        assert!(validate_edit(&bad_info, &bad_info_rec).is_err());

        // Leading slash in GT must be rejected by both validate_edit and is_gt_literal.
        assert!(!is_gt_literal("/0/1"));
        let bad_gt = load(&text.replace(".:0,0,0", "/0/1:0,0,0"));
        let bad_gt_line = bad_gt.vcf_record(0).unwrap();
        let bad_gt_rec = validate_source_record(&bad_gt_line, 1).unwrap();
        assert!(validate_edit(&bad_gt, &bad_gt_rec).is_err());
    }
}
