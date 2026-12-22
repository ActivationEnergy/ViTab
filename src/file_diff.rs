//! Ordered and keyed comparison of two parsed tables.

use std::{
    borrow::Cow,
    collections::HashMap,
    hash::{DefaultHasher, Hash, Hasher},
    io::{self, Write},
    path::Path,
};

use crate::table::{DataTable, LoadOptions, detect_delimiter, detect_file_delimiter};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiffOptions {
    pub keys: Vec<String>,
    pub columns_by_position: bool,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self {
            keys: Vec::new(),
            columns_by_position: true,
        }
    }
}

#[derive(Debug)]
pub struct DiffColumn {
    pub label: String,
    pub left: Option<usize>,
    pub right: Option<usize>,
    pub renamed: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffKind {
    Equal,
    Changed,
    Removed,
    Added,
    Unpaired,
}

impl DiffKind {
    pub fn symbol(self) -> &'static str {
        match self {
            Self::Equal => " ",
            Self::Changed => "~",
            Self::Removed => "-",
            Self::Added => "+",
            Self::Unpaired => "?",
        }
    }

    fn label(self) -> &'static str {
        match self {
            Self::Equal => "equal",
            Self::Changed => "changed",
            Self::Removed => "removed",
            Self::Added => "added",
            Self::Unpaired => "unpaired",
        }
    }
}

#[derive(Debug)]
pub struct DiffRow {
    pub left: Option<usize>,
    pub right: Option<usize>,
    pub kind: DiffKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecordPosition {
    Header,
    Data(usize),
}

#[derive(Debug)]
pub struct HeaderChange {
    pub left: Option<RecordPosition>,
    pub right: Option<RecordPosition>,
    pub kind: DiffKind,
}

#[derive(Debug)]
pub struct FileDiff {
    pub columns: Vec<DiffColumn>,
    pub rows: Vec<DiffRow>,
    pub metadata_changes: Vec<DiffRow>,
    pub header_changes: Vec<HeaderChange>,
    pub column_order_changed: bool,
    pub changed_rows: Vec<usize>,
    pub change_starts: Vec<usize>,
    pub alignment: String,
}

impl FileDiff {
    pub fn schema_changed(&self) -> bool {
        self.columns_changed() || !self.header_changes.is_empty()
    }

    fn columns_changed(&self) -> bool {
        self.column_order_changed
            || self
                .columns
                .iter()
                .any(|c| c.left.is_none() || c.right.is_none() || c.renamed)
    }

    pub fn differs(&self) -> bool {
        self.schema_changed() || !self.changed_rows.is_empty() || !self.metadata_changes.is_empty()
    }
}

pub fn load_diff_table(
    path: &Path,
    options: LoadOptions,
    explicit_delimiter: bool,
) -> Result<DataTable, String> {
    load_diff_input(path, options, explicit_delimiter).map(|(table, _)| table)
}

pub fn load_diff_input(
    path: &Path,
    options: LoadOptions,
    explicit_delimiter: bool,
) -> Result<(DataTable, Option<crate::excel::ExcelWorkbookMeta>), String> {
    let result = if crate::excel::is_excel_path(path) {
        crate::excel::load_excel_sheet(path, None, options.has_header)
            .map(|(table, meta)| (table, Some(meta)))
            .map_err(|err| err.to_string())
    } else {
        let mut options = options;
        if !explicit_delimiter {
            options.delimiter = detect_delimiter(path);
            options.delimiter = detect_file_delimiter(path, options);
        }
        DataTable::from_path_with_explicit_delimiter(path, options, explicit_delimiter)
        .map(|table| (table, None))
        .map_err(|err| err.to_string())
    };
    result.map_err(|err| format!("{}: {err}", path.display()))
}

pub fn compare(
    left: &DataTable,
    right: &DataTable,
    options: &DiffOptions,
) -> Result<FileDiff, String> {
    let by_position =
        options.columns_by_position || left.headers().is_none() || right.headers().is_none();
    let (mut columns, used_position) = aligned_columns(left, right, by_position);
    let pairs: Vec<_> = columns.iter().filter_map(|c| c.left.zip(c.right)).collect();
    let column_order_changed = pairs.windows(2).any(|p| p[0].1 > p[1].1);
    let (mut rows, header_changes) = if options.keys.is_empty() && by_position {
        compare_record_contents(left, right, &mut columns)
    } else if options.keys.is_empty() {
        (table_alignment(left, right, &pairs).align(), Vec::new())
    } else {
        (align_keys(left, right, &pairs, &options.keys)?, Vec::new())
    };
    let derived = derived_columns(left, right);
    let shared_derived: Vec<_> = derived
        .iter()
        .filter_map(|col| col.left.zip(col.right))
        .collect();
    columns.extend(derived);
    let mut decoded = PairCells::default();
    let left_only: Vec<_> = columns
        .iter()
        .filter(|col| col.right.is_none())
        .filter_map(|col| col.left)
        .collect();
    let right_only: Vec<_> = columns
        .iter()
        .filter(|col| col.left.is_none())
        .filter_map(|col| col.right)
        .collect();
    for row in rows.iter_mut().filter(|row| row.kind == DiffKind::Equal) {
        if row
            .left
            .is_some_and(|i| left_only.iter().any(|&col| !left.cell(i, col).is_empty()))
            || row
                .right
                .is_some_and(|i| right_only.iter().any(|&col| !right.cell(i, col).is_empty()))
            || (!shared_derived.is_empty()
                && row
                    .left
                    .zip(row.right)
                    .is_some_and(|(a, b)| !decoded.equal(left, right, a, b, &shared_derived)))
        {
            row.kind = DiffKind::Changed;
        }
    }
    let changed_rows = (0..rows.len())
        .filter(|&i| rows[i].kind != DiffKind::Equal)
        .collect::<Vec<_>>();
    let change_starts = changed_rows
        .iter()
        .copied()
        .filter(|&i| !options.keys.is_empty() || i == 0 || rows[i - 1].kind == DiffKind::Equal)
        .collect();
    let rows_description = if options.keys.is_empty() {
        "source order".to_string()
    } else {
        format!("key {}", options.keys.join(" + "))
    };
    let columns_description = if by_position {
        "column position"
    } else if used_position {
        "column name + position"
    } else {
        "column name"
    };
    Ok(FileDiff {
        columns,
        rows,
        metadata_changes: metadata_changes(left.meta_lines(), right.meta_lines()),
        header_changes,
        column_order_changed,
        changed_rows,
        change_starts,
        alignment: format!("{rows_description} / {columns_description}"),
    })
}

fn compare_record_contents(
    left: &DataTable,
    right: &DataTable,
    columns: &mut [DiffColumn],
) -> (Vec<DiffRow>, Vec<HeaderChange>) {
    let width = left.base_num_cols().max(right.base_num_cols());
    let fields: Vec<_> = (0..width).map(|column| (column, column)).collect();
    let left_records = TableRecords::with_header(left);
    let right_records = TableRecords::with_header(right);
    let mut data_rows = Vec::new();
    let mut header_changes = Vec::new();
    let mut paired_headers = false;
    for row in ordered_records(left_records, right_records, &fields).align() {
        use RecordPosition::Header;
        let a = row.left.map(|i| left_records.position(i));
        let b = row.right.map(|i| right_records.position(i));
        match (a, b) {
            (Some(Header), Some(Header)) => paired_headers = true,
            (Some(Header), _) | (_, Some(Header)) => {
                if row.kind != DiffKind::Equal {
                    header_changes.push(HeaderChange {
                        left: a,
                        right: b,
                        kind: row.kind,
                    });
                }
            }
            (a, b) => data_rows.push(DiffRow {
                left: a.and_then(data_position),
                right: b.and_then(data_position),
                kind: row.kind,
            }),
        }
    }
    if !paired_headers {
        // Equal content can have different display roles in the two panes.
        for column in columns {
            column.renamed = false;
        }
    }
    (data_rows, header_changes)
}

fn aligned_columns(
    left: &DataTable,
    right: &DataTable,
    by_position: bool,
) -> (Vec<DiffColumn>, bool) {
    if by_position {
        return (
            (0..left.base_num_cols().max(right.base_num_cols()))
                .map(|i| DiffColumn {
                    label: left
                        .declared_base_column_name(i)
                        .or_else(|| right.declared_base_column_name(i))
                        .filter(|name| !name.is_empty())
                        .map_or_else(|| format!("${}", i + 1), str::to_owned),
                    left: (i < left.base_num_cols()).then_some(i),
                    right: (i < right.base_num_cols()).then_some(i),
                    renamed: i < left.base_num_cols()
                        && i < right.base_num_cols()
                        && left.declared_base_column_name(i).unwrap_or("")
                            != right.declared_base_column_name(i).unwrap_or(""),
                })
                .collect(),
            true,
        );
    }
    fn name(table: &DataTable, column: usize) -> Option<&str> {
        table
            .declared_base_column_name(column)
            .filter(|name| !name.trim().is_empty())
    }

    fn unique_names(table: &DataTable) -> HashMap<&str, Option<usize>> {
        let mut names = HashMap::new();
        for i in 0..table.base_num_cols() {
            if let Some(name) = name(table, i) {
                names
                    .entry(name)
                    .and_modify(|index| *index = None)
                    .or_insert(Some(i));
            }
        }
        names
    }

    let left_names = unique_names(left);
    let right_names = unique_names(right);
    let mut used_right = vec![false; right.base_num_cols()];
    let mut columns = (0..left.base_num_cols())
        .map(|i| {
            let name = name(left, i);
            let right = name.and_then(|name| {
                left_names.get(name).copied().flatten()?;
                right_names.get(name).copied().flatten()
            });
            if let Some(j) = right {
                used_right[j] = true;
            }
            DiffColumn {
                label: name.map_or_else(|| format!("${}", i + 1), str::to_owned),
                left: Some(i),
                right,
                renamed: false,
            }
        })
        .collect::<Vec<_>>();

    // Positional evidence is usable only if the known matches confirm the same layout.
    let can_use_position = left.base_num_cols() == right.base_num_cols()
        && columns
            .iter()
            .enumerate()
            .all(|(i, col)| col.right.is_none_or(|j| j == i));
    let has_named_anchor = used_right.iter().any(|&used| used);
    let mut used_position = false;
    if can_use_position {
        for (i, col) in columns.iter_mut().enumerate() {
            if col.right.is_some() || used_right[i] {
                continue;
            }
            let (a, b) = (name(left, i), name(right, i));
            if a != b && (!has_named_anchor || (a.is_some() && b.is_some())) {
                continue;
            }
            col.right = Some(i);
            col.renamed = a != b;
            if a.is_none()
                && let Some(label) = b
            {
                col.label = label.to_owned();
            }
            used_right[i] = true;
            used_position = true;
        }
    }
    columns.extend(
        used_right
            .into_iter()
            .enumerate()
            .filter(|&(_, used)| !used)
            .map(|(i, _)| DiffColumn {
                label: name(right, i).map_or_else(|| format!("${}", i + 1), str::to_owned),
                left: None,
                right: Some(i),
                renamed: false,
            }),
    );
    (columns, used_position)
}

fn derived_columns(left: &DataTable, right: &DataTable) -> Vec<DiffColumn> {
    let range = |table: &DataTable| table.base_num_cols()..table.num_cols();
    let left_by_name: HashMap<_, _> = range(left)
        .filter_map(|i| left.col_name(i).map(|name| (name, i)))
        .collect();
    let right_by_name: HashMap<_, _> = range(right)
        .filter_map(|i| right.col_name(i).map(|name| (name, i)))
        .collect();
    range(left)
        .filter_map(|i| {
            let name = left.col_name(i)?;
            Some(DiffColumn {
                label: name.into(),
                left: Some(i),
                right: right_by_name.get(name).copied(),
                renamed: false,
            })
        })
        .chain(range(right).filter_map(|i| {
            let name = right.col_name(i)?;
            (!left_by_name.contains_key(name)).then(|| DiffColumn {
                label: name.into(),
                left: None,
                right: Some(i),
                renamed: false,
            })
        }))
        .collect()
}

#[derive(Default)]
struct PairCells<'a> {
    left: Vec<Cow<'a, str>>,
    right: Vec<Cow<'a, str>>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum RecordMatch {
    Exact,
    Similar(u32),
    Different,
}

impl<'a> PairCells<'a> {
    fn equal_base(
        &mut self,
        left: &'a DataTable,
        right: &'a DataTable,
        a: usize,
        b: usize,
        pairs: &[(usize, usize)],
    ) -> bool {
        left.base_row_prefix_into(a, left.base_num_cols(), &mut self.left);
        right.base_row_prefix_into(b, right.base_num_cols(), &mut self.right);
        self.equal_fields(pairs)
    }

    fn equal_fields(&self, pairs: &[(usize, usize)]) -> bool {
        pairs
            .iter()
            .all(|&(x, y)| field(&self.left, x) == field(&self.right, y))
    }

    // Give each field the same weight, irrespective of its length. Blank
    // padding is not evidence of identity. Similarity only affects alignment.
    fn compare_fields(&self, pairs: &[(usize, usize)]) -> RecordMatch {
        if self.equal_fields(pairs) {
            return RecordMatch::Exact;
        }
        let mut points = 0;
        let mut fields = 0;
        for &(x, y) in pairs {
            let (a, b) = (field(&self.left, x), field(&self.right, y));
            if a.is_empty() && b.is_empty() {
                continue;
            }
            fields += 1;
            if a == b {
                points += 100;
            } else if !a.is_empty() && !b.is_empty() {
                // Linear in field length even for very long text. A separator
                // change can leave most character positions unchanged.
                let common = a.chars().zip(b.chars()).filter(|(a, b)| a == b).count();
                points += 100 * common / a.chars().count().max(b.chars().count());
            }
        }
        // At least half the content agrees. Prefer a strong correspondence
        // over several borderline matches, such as a shared category alone.
        const MIN_SIMILARITY: usize = 50;
        let percent = points / fields;
        if percent >= MIN_SIMILARITY {
            RecordMatch::Similar((percent - MIN_SIMILARITY + 1) as u32)
        } else {
            RecordMatch::Different
        }
    }

    fn equal(
        &mut self,
        left: &'a DataTable,
        right: &'a DataTable,
        a: usize,
        b: usize,
        pairs: &[(usize, usize)],
    ) -> bool {
        // Ragged and explicitly empty fields follow the normal decoded table convention.
        left.row_cells_into(a, &mut self.left);
        right.row_cells_into(b, &mut self.right);
        self.equal_fields(pairs)
    }
}

#[derive(Clone, Copy)]
struct Fingerprint {
    hash: u64,
    bytes: usize,
}

fn data_position(position: RecordPosition) -> Option<usize> {
    match position {
        RecordPosition::Header => None,
        RecordPosition::Data(index) => Some(index),
    }
}

#[derive(Clone, Copy)]
struct TableRecords<'a> {
    table: &'a DataTable,
    header_rows: usize,
}

impl<'a> TableRecords<'a> {
    fn with_header(table: &'a DataTable) -> Self {
        Self {
            table,
            header_rows: usize::from(table.headers().is_some()),
        }
    }

    fn len(self) -> usize {
        self.table.num_rows() + self.header_rows
    }

    fn position(self, index: usize) -> RecordPosition {
        index
            .checked_sub(self.header_rows)
            .map_or(RecordPosition::Header, RecordPosition::Data)
    }

    fn fields(self, index: usize, cells: &mut Vec<Cow<'a, str>>) {
        match self.position(index) {
            RecordPosition::Header => {
                cells.clear();
                cells.extend(
                    (0..self.table.base_num_cols()).map(|i| {
                        Cow::Borrowed(self.table.declared_base_column_name(i).unwrap_or(""))
                    }),
                );
            }
            RecordPosition::Data(row) => {
                self.table
                    .base_row_prefix_into(row, self.table.base_num_cols(), cells);
            }
        }
    }
}

fn field<'a>(cells: &'a [Cow<'_, str>], index: usize) -> &'a str {
    cells.get(index).map_or("", |value| value.as_ref())
}

fn fingerprints(records: TableRecords<'_>, cols: impl Iterator<Item = usize>) -> Vec<Fingerprint> {
    let columns: Vec<_> = cols.collect();
    let mut cells = Vec::new();
    (0..records.len())
        .map(|i| {
            records.fields(i, &mut cells);
            let mut hasher = DefaultHasher::new();
            for &c in &columns {
                field(&cells, c).hash(&mut hasher);
            }
            Fingerprint {
                hash: hasher.finish(),
                bytes: cells.iter().map(|cell| cell.len()).sum(),
            }
        })
        .collect()
}

fn table_alignment<'a>(
    left: &'a DataTable,
    right: &'a DataTable,
    pairs: &'a [(usize, usize)],
) -> OrderedDiff<impl FnMut(usize, usize) -> RecordMatch + 'a> {
    ordered_records(
        TableRecords {
            table: left,
            header_rows: 0,
        },
        TableRecords {
            table: right,
            header_rows: 0,
        },
        pairs,
    )
}

fn ordered_records<'a>(
    left: TableRecords<'a>,
    right: TableRecords<'a>,
    pairs: &'a [(usize, usize)],
) -> OrderedDiff<impl FnMut(usize, usize) -> RecordMatch + 'a> {
    let mut fields = PairCells::default();
    let mut last_left = None;
    // Name matching may compare just a few columns but still decode wide rows.
    let width = if pairs.is_empty() {
        0
    } else {
        left.table.base_num_cols().max(right.table.base_num_cols())
    };
    OrderedDiff::new(
        fingerprints(left, pairs.iter().map(|pair| pair.0)),
        fingerprints(right, pairs.iter().map(|pair| pair.1)),
        width,
        move |a, b| {
            if last_left != Some(a) {
                left.fields(a, &mut fields.left);
                last_left = Some(a);
            }
            right.fields(b, &mut fields.right);
            fields.compare_fields(pairs)
        },
    )
}

fn metadata_changes(left: &[String], right: &[String]) -> Vec<DiffRow> {
    if left == right {
        return Vec::new();
    }
    let fingerprints = |lines: &[String]| {
        lines
            .iter()
            .map(|line| {
                let mut hasher = DefaultHasher::new();
                line.hash(&mut hasher);
                Fingerprint {
                    hash: hasher.finish(),
                    bytes: line.len(),
                }
            })
            .collect()
    };
    OrderedDiff::new(fingerprints(left), fingerprints(right), 1, |a, b| {
        if left[a] == right[b] { RecordMatch::Exact } else { RecordMatch::Different }
    })
    .align()
    .into_iter()
    .filter(|row| row.kind != DiffKind::Equal)
    .collect()
}

struct OrderedDiff<F> {
    left_hashes: Vec<Fingerprint>,
    right_hashes: Vec<Fingerprint>,
    compared_cols: usize,
    compare_values: F,
    budget: usize,
    byte_budget: usize,
    rows: Vec<DiffRow>,
}

impl<F: FnMut(usize, usize) -> RecordMatch> OrderedDiff<F> {
    fn new(
        left_hashes: Vec<Fingerprint>,
        right_hashes: Vec<Fingerprint>,
        compared_cols: usize,
        compare_values: F,
    ) -> Self {
        Self {
            left_hashes,
            right_hashes,
            compared_cols,
            compare_values,
            budget: 1_000_000,
            byte_budget: 64 * 1024 * 1024,
            rows: Vec::new(),
        }
    }

    fn equal(&mut self, a: usize, b: usize) -> bool {
        self.compared_cols != 0
            && self.left_hashes[a].hash == self.right_hashes[b].hash
            && (self.compare_values)(a, b) == RecordMatch::Exact
    }

    fn align(mut self) -> Vec<DiffRow> {
        let (mut a, mut b) = (0, 0);
        let (mut a_end, mut b_end) = (self.left_hashes.len(), self.right_hashes.len());
        while a < a_end && b < b_end && self.equal(a, b) {
            self.matched(a, b);
            a += 1;
            b += 1;
        }
        while a < a_end && b < b_end && self.equal(a_end - 1, b_end - 1) {
            a_end -= 1;
            b_end -= 1;
        }
        for (x, y) in self.anchors(a..a_end, b..b_end) {
            self.align_gap(a..x, b..y);
            self.matched(x, y);
            a = x + 1;
            b = y + 1;
        }
        self.align_gap(a..a_end, b..b_end);
        for i in 0..self.left_hashes.len() - a_end {
            self.matched(a_end + i, b_end + i);
        }
        self.rows
    }

    fn matched(&mut self, a: usize, b: usize) {
        self.rows.push(DiffRow {
            left: Some(a),
            right: Some(b),
            kind: DiffKind::Equal,
        });
    }

    fn anchors(
        &mut self,
        a: std::ops::Range<usize>,
        b: std::ops::Range<usize>,
    ) -> Vec<(usize, usize)> {
        fn unique(
            hashes: &[Fingerprint],
            indices: std::ops::Range<usize>,
        ) -> HashMap<u64, Option<usize>> {
            let mut seen = HashMap::new();
            for row in indices {
                seen.entry(hashes[row].hash)
                    .and_modify(|i| *i = None)
                    .or_insert(Some(row));
            }
            seen
        }
        if self.compared_cols == 0 || a.is_empty() || b.is_empty() {
            return Vec::new();
        }
        let left = unique(&self.left_hashes, a.clone());
        let right = unique(&self.right_hashes, b);
        let candidates = a
            .filter_map(|i| {
                let hash = self.left_hashes[i].hash;
                let j = right.get(&hash).copied().flatten()?;
                (left.get(&hash) == Some(&Some(i)) && self.equal(i, j)).then_some((i, j))
            })
            .collect::<Vec<_>>();
        // Longest increasing sequence of right positions, with deterministic tie-breaking.
        let mut tails = Vec::<usize>::new();
        let mut previous = vec![None; candidates.len()];
        for (idx, &(_, right)) in candidates.iter().enumerate() {
            let slot = tails.partition_point(|&i| candidates[i].1 < right);
            previous[idx] = slot.checked_sub(1).map(|i| tails[i]);
            if slot == tails.len() {
                tails.push(idx);
            } else {
                tails[slot] = idx;
            }
        }
        let mut result = Vec::with_capacity(tails.len());
        let mut index = tails.last().copied();
        while let Some(i) = index {
            result.push(candidates[i]);
            index = previous[i];
        }
        result.reverse();
        result
    }

    fn align_gap(&mut self, a: std::ops::Range<usize>, b: std::ops::Range<usize>) {
        let m = a.len();
        let n = b.len();
        let work = m
            .saturating_mul(n)
            .saturating_mul(self.compared_cols.max(1));
        if m == 0 || n == 0 || (m == 1 && n == 1) || work > self.budget || self.compared_cols == 0 {
            self.append_gap(a, b);
            return;
        }
        let bytes = |rows: &[Fingerprint]| {
            rows.iter()
                .fold(0usize, |total, row| total.saturating_add(row.bytes))
        };
        let decode_work = bytes(&self.left_hashes[a.clone()])
            .saturating_mul(n)
            .saturating_add(bytes(&self.right_hashes[b.clone()]).saturating_mul(m));
        if decode_work > self.byte_budget {
            self.append_gap(a, b);
            return;
        }
        self.budget -= work;
        self.byte_budget -= decode_work;
        // Maximize exact matches first, then similarity, preserving source
        // order. Only one row of scores and one decision per pair are needed.
        let mut best = vec![(0u32, 0u32); n + 1];
        let mut steps = vec![DiffKind::Removed; m * n];
        for x in (0..m).rev() {
            let mut diagonal = (0, 0);
            for y in (0..n).rev() {
                let below = best[y];
                let (mut score, mut step) = if below >= best[y + 1] {
                    (below, DiffKind::Removed)
                } else {
                    (best[y + 1], DiffKind::Added)
                };
                let candidate = match (self.compare_values)(a.start + x, b.start + y) {
                    RecordMatch::Exact => Some(((diagonal.0 + 1, diagonal.1), DiffKind::Equal)),
                    RecordMatch::Similar(weight) => Some(((diagonal.0, diagonal.1 + weight), DiffKind::Changed)),
                    RecordMatch::Different => None,
                };
                if let Some((paired, kind)) = candidate && paired >= score {
                    score = paired;
                    step = kind;
                }
                steps[x * n + y] = step;
                best[y] = score;
                diagonal = below;
            }
        }
        let (mut x, mut y) = (0, 0);
        let (mut start_a, mut start_b) = (a.start, b.start);
        while x < m && y < n {
            match steps[x * n + y] {
                DiffKind::Removed => x += 1,
                DiffKind::Added => y += 1,
                kind => {
                    self.append_gap(start_a..a.start + x, start_b..b.start + y);
                    self.rows.push(DiffRow { left: Some(a.start + x), right: Some(b.start + y), kind });
                    x += 1;
                    y += 1;
                    start_a = a.start + x;
                    start_b = b.start + y;
                }
            }
        }
        self.append_gap(start_a..a.end, start_b..b.end);
    }

    // Like vimdiff, align replacements in order within a hunk. Check equality
    // even on the linear fallback, where repeated matches may have escaped LCS.
    fn append_gap(&mut self, mut a: std::ops::Range<usize>, mut b: std::ops::Range<usize>) {
        if self.compared_cols != 0 {
            while !a.is_empty() && !b.is_empty() {
                let kind = if self.equal(a.start, b.start) {
                    DiffKind::Equal
                } else {
                    DiffKind::Changed
                };
                self.rows.push(DiffRow { left: a.next(), right: b.next(), kind });
            }
        }
        let left_kind = if b.is_empty() {
            DiffKind::Removed
        } else {
            DiffKind::Unpaired
        };
        let right_kind = if a.is_empty() {
            DiffKind::Added
        } else {
            DiffKind::Unpaired
        };
        self.rows.extend(a.map(|row| DiffRow {
            left: Some(row),
            right: None,
            kind: left_kind,
        }));
        self.rows.extend(b.map(|row| DiffRow {
            left: None,
            right: Some(row),
            kind: right_kind,
        }));
    }
}

fn resolve_key(table: &DataTable, key: &str, side: &str) -> Result<usize, String> {
    if let Some(number) = key.strip_prefix('$').and_then(|n| n.parse::<usize>().ok()) {
        return number
            .checked_sub(1)
            .filter(|&n| n < table.base_num_cols())
            .ok_or_else(|| format!("{side} has no key column {key}"));
    }
    let mut candidates =
        (0..table.base_num_cols()).filter(|&i| table.declared_base_column_name(i) == Some(key));
    match (candidates.next(), candidates.next()) {
        (Some(col), None) => Ok(col),
        _ => Err(format!("{side} requires a unique column named `{key}`")),
    }
}

fn key_index(
    table: &DataTable,
    columns: &[usize],
    side: &str,
) -> Result<HashMap<Vec<String>, usize>, String> {
    let mut index = HashMap::with_capacity(table.num_rows());
    for row in 0..table.num_rows() {
        let value = columns
            .iter()
            .map(|&col| table.cell(row, col).into_owned())
            .collect::<Vec<_>>();
        if value.iter().any(String::is_empty) {
            return Err(format!("{side} data row {} has an empty key", row + 1));
        }
        if let Some(other) = index.insert(value, row) {
            return Err(format!(
                "{side} has a duplicate key at data rows {} and {}. Specify another --key column.",
                other + 1,
                row + 1
            ));
        }
    }
    Ok(index)
}

fn align_keys(
    left: &DataTable,
    right: &DataTable,
    pairs: &[(usize, usize)],
    keys: &[String],
) -> Result<Vec<DiffRow>, String> {
    let left_cols = keys
        .iter()
        .map(|k| resolve_key(left, k, "Base table"))
        .collect::<Result<Vec<_>, _>>()?;
    let right_cols = keys
        .iter()
        .map(|k| resolve_key(right, k, "Comparison table"))
        .collect::<Result<Vec<_>, _>>()?;
    let mut left_keys = key_index(left, &left_cols, "Base table")?
        .into_iter()
        .collect::<Vec<_>>();
    left_keys.sort_unstable_by_key(|entry| entry.1);
    let mut right_keys = key_index(right, &right_cols, "Comparison table")?;
    let mut rows = Vec::with_capacity(left.num_rows().max(right.num_rows()));
    let mut fields = PairCells::default();
    for (key, a) in left_keys {
        let b = right_keys.remove(&key);
        let kind = match b {
            Some(b) if fields.equal_base(left, right, a, b, pairs) => DiffKind::Equal,
            Some(_) => DiffKind::Changed,
            None => DiffKind::Removed,
        };
        rows.push(DiffRow {
            left: Some(a),
            right: b,
            kind,
        });
    }
    let mut added_rows = right_keys.into_values().collect::<Vec<_>>();
    added_rows.sort_unstable();
    rows.extend(added_rows.into_iter().map(|row| DiffRow {
        left: None,
        right: Some(row),
        kind: DiffKind::Added,
    }));
    Ok(rows)
}

pub(crate) fn record_values(table: &DataTable, position: RecordPosition) -> Vec<Cow<'_, str>> {
    match position {
        RecordPosition::Header => {
            if table.headers().is_some() {
                (0..table.num_cols())
                    .map(|col| Cow::Borrowed(table.col_name(col).unwrap_or("")))
                    .collect()
            } else {
                Vec::new()
            }
        }
        RecordPosition::Data(row) => table.row_cells(row),
    }
}

/// Emits JSON Lines. Record and column positions are 1-based; absent sides use null.
pub fn write_report(
    mut output: impl Write,
    diff: &FileDiff,
    left: &DataTable,
    right: &DataTable,
) -> io::Result<()> {
    let position = |i: Option<usize>| i.map(|pos| pos + 1);
    if diff.columns_changed() {
        let columns = diff.columns.iter().map(|col| serde_json::json!({
            "name": col.label, "base": position(col.left), "comparison": position(col.right),
                    "base_name": col.left.and_then(|i| left.col_name(i)),
                    "comparison_name": col.right.and_then(|i| right.col_name(i)),
        })).collect::<Vec<_>>();
        writeln!(
            output,
            "{}",
            serde_json::json!({
                "kind": "columns", "reordered": diff.column_order_changed, "columns": columns,
            })
        )?;
    }
    let record = |table: &DataTable, position: Option<RecordPosition>| {
        position.map(|position| {
            serde_json::json!({
                "role": if position == RecordPosition::Header { "header" } else { "data" },
                "row": data_position(position).map(|i| i + 1),
                "values": record_values(table, position),
            })
        })
    };
    for change in &diff.header_changes {
        writeln!(
            output,
            "{}",
            serde_json::json!({
                "kind": "header",
                "change": change.kind.label(),
                "base": record(left, change.left),
                "comparison": record(right, change.right),
            })
        )?;
    }
    for change in &diff.metadata_changes {
        writeln!(
            output,
            "{}",
            serde_json::json!({
                "kind": "metadata",
                "change": change.kind.label(),
                "base_line": position(change.left),
                "comparison_line": position(change.right),
                "base": change.left.and_then(|i| left.meta_lines().get(i)),
                "comparison": change.right.and_then(|i| right.meta_lines().get(i)),
            })
        )?;
    }
    let (mut before_cells, mut after_cells) = (Vec::new(), Vec::new());
    for &i in &diff.changed_rows {
        let row = &diff.rows[i];
        if let Some(r) = row.left {
            left.row_cells_into(r, &mut before_cells);
        } else {
            before_cells.clear();
        }
        if let Some(r) = row.right {
            right.row_cells_into(r, &mut after_cells);
        } else {
            after_cells.clear();
        }
        let cells = diff
            .columns
            .iter()
            .filter_map(|col| {
                let before = col.left.and_then(|c| before_cells.get(c));
                let after = col.right.and_then(|c| after_cells.get(c));
                (before != after).then(|| {
                    serde_json::json!({
                        "column": col.label, "base_col": position(col.left), "comparison_col": position(col.right),
                        "base": before, "comparison": after,
                    })
                })
            })
            .collect::<Vec<_>>();
        writeln!(
            output,
            "{}",
            serde_json::json!({
                "kind": row.kind.label(), "base_row": position(row.left),
                "comparison_row": position(row.right), "cells": cells,
            })
        )?;
    }
    Ok(())
}

pub struct DiffConfig {
    pub options: DiffOptions,
    pub load: LoadOptions,
    pub explicit_delimiter: bool,
    pub stacked: Option<bool>,
    pub tui: Option<bool>,
}

pub fn parse_arguments(
    args: impl IntoIterator<Item = String>,
    load: LoadOptions,
) -> Result<(Vec<std::path::PathBuf>, DiffConfig), String> {
    let mut paths = Vec::new();
    let mut config = DiffConfig {
        options: DiffOptions::default(),
        load,
        explicit_delimiter: false,
        stacked: None,
        tui: None,
    };
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--" => {
                paths.extend(args.map(std::path::PathBuf::from));
                break;
            }
            "-o" => config.stacked = Some(true),
            "-O" => config.stacked = Some(false),
            "--no-tui" => config.tui = Some(false),
            "--tui" => config.tui = Some(true),
            "-H" | "--no-header" => config.load.has_header = false,
            "--header" => config.load.has_header = true,
            "--no-quote" => config.load.quote = None,
            "--key" => {
                let key = args
                    .next()
                    .filter(|word| !word.is_empty())
                    .ok_or("--key requires a column name or a position such as $1")?;
                config.options.keys.push(key);
            }
            "--columns" => match args.next().as_deref() {
                Some("position") => config.options.columns_by_position = true,
                Some("name") => config.options.columns_by_position = false,
                _ => return Err("--columns requires name or position".into()),
            },
            "-d" | "--delimiter" => {
                let value = args.next().ok_or("-d requires a delimiter")?;
                config.load.delimiter =
                    crate::cli::parse_delimiter(&arg, &value).map_err(|e| e.to_string())?;
                config.explicit_delimiter = true;
            }
            "--filetype" => {
                return Err("--filetype is not supported with --diff / vitdiff".into());
            }
            _ if arg.starts_with("--filetype=") => {
                return Err("--filetype is not supported with --diff / vitdiff".into());
            }
            _ if arg.starts_with('-') => return Err(format!("Unknown comparison option `{arg}`")),
            _ => paths.push(arg.into()),
        }
    }
    Ok((paths, config))
}

/// Reads quoted paths or key names in the command prompt. Shell arguments arrive already tokenized.
pub(crate) fn parse_ex_arguments(input: &str) -> Result<Vec<String>, String> {
    let (words, _, open) = scan_ex_words(input, None);
    if open {
        return Err("Unterminated quote in comparison arguments".into());
    }
    Ok(words)
}

/// Return preceding arguments and the whole editable word, tolerating an unfinished quote.
pub(crate) fn ex_cursor_word(input: &str, cursor: usize) -> (Vec<String>, usize, usize) {
    let (words, start, _) = scan_ex_words(input, Some(cursor));
    (words, start.0, start.1)
}

fn scan_ex_words(input: &str, cursor: Option<usize>) -> (Vec<String>, (usize, usize), bool) {
    let mut words = Vec::new();
    let mut word = String::new();
    let mut quote = None;
    let mut start = 0;
    for (idx, ch) in input.char_indices() {
        if let Some(delimiter) = quote {
            if ch == delimiter {
                quote = None;
            } else {
                word.push(ch);
            }
        } else if matches!(ch, '\'' | '"') && word.is_empty() {
            quote = Some(ch);
        } else if ch.is_whitespace() {
            if cursor.is_some_and(|c| idx >= c) {
                return (words, (start, idx), false);
            }
            start = idx + ch.len_utf8();
            if !word.is_empty() {
                words.push(std::mem::take(&mut word));
            }
        } else {
            word.push(ch);
        }
    }
    if cursor.is_none() && !word.is_empty() {
        words.push(word);
    }
    (words, (start, input.len()), quote.is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn table(text: &str) -> DataTable {
        DataTable::from_reader(text.as_bytes(), false, LoadOptions::default()).unwrap()
    }

    #[test]
    fn default_comparison_matches_header_content_even_when_only_one_side_has_a_header() {
        let left = table("id\tlabel\n1\tx\n2\ty\n");
        let raw = |text: &str| {
            DataTable::from_reader(
                text.as_bytes(),
                false,
                LoadOptions {
                    has_header: false,
                    ..Default::default()
                },
            )
            .unwrap()
        };
        let right = raw("id\tlabel\n1\tx\n2\ty\n");
        let diff = compare(&left, &right, &DiffOptions::default()).unwrap();
        assert!(!diff.differs());
        assert_eq!(diff.rows.len(), 2);
        assert_eq!((diff.rows[0].left, diff.rows[0].right), (Some(0), Some(1)));

        let changed = raw("id\tcolor\n1\tx\n2\ty\n");
        let diff = compare(&left, &changed, &DiffOptions::default()).unwrap();
        assert_eq!(diff.header_changes.len(), 1);
        assert_eq!(diff.header_changes[0].left, Some(RecordPosition::Header));
        assert_eq!(diff.header_changes[0].right, Some(RecordPosition::Data(0)));
        assert!(diff.changed_rows.is_empty());
        let mut report = Vec::new();
        write_report(&mut report, &diff, &left, &changed).unwrap();
        let entry: serde_json::Value = serde_json::from_slice(&report).unwrap();
        assert_eq!(entry["kind"], "header");
        assert_eq!(entry["base"]["values"][1], "label");
        assert_eq!(entry["comparison"]["values"][1], "color");
    }

    #[test]
    fn default_row_identity_uses_fields_in_physical_order_and_includes_unpaired_columns() {
        let left = table("id\tscore\nA\t100\nB\t200\n");
        let reordered = table("score\tid\n100\tA\n200\tB\n");
        let diff = compare(&left, &reordered, &DiffOptions::default()).unwrap();
        assert_eq!(diff.columns[0].right, Some(0));
        assert!(!diff.changed_rows.is_empty());
        let by_name = compare(
            &left,
            &reordered,
            &DiffOptions {
                columns_by_position: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(by_name.columns[0].right, Some(1));
        assert!(by_name.changed_rows.is_empty());

        let extra = table("id\tscore\textra\nA\t100\tnew\nB\t200\tnew\n");
        let diff = compare(&left, &extra, &DiffOptions::default()).unwrap();
        assert!(diff.rows.iter().all(|row| row.kind != DiffKind::Equal));
    }

    #[test]
    fn unnamed_and_repeated_columns_compare_without_guessing_across_reordering() {
        let left = table("a\t\talias\talias\tb\n1\tx\ty\tz\t2\n");
        let right = table("a\t\talias\talias\tb\n1\tZ\ty\tz\t2\n");
        let diff = compare(&left, &right, &DiffOptions::default()).unwrap();
        assert_eq!(diff.columns.len(), 5);
        assert_eq!(diff.columns[1].right, Some(1));
        assert_eq!(diff.columns[2].right, Some(2));
        assert_eq!(diff.changed_rows, [0]);

        let same = compare(&left, &left, &DiffOptions::default()).unwrap();
        assert!(!same.differs());
        let swapped = table("b\t\talias\talias\ta\n2\tx\ty\tz\t1\n");
        let diff = compare(
            &left,
            &swapped,
            &DiffOptions {
                columns_by_position: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(diff.column_order_changed);
        assert_eq!(diff.columns[0].right, Some(4));
        assert!(diff.columns[1..4].iter().all(|col| col.right.is_none()));
        assert_eq!(
            diff.columns.iter().filter(|col| col.left.is_none()).count(),
            3
        );
        assert!(
            compare(
                &left,
                &swapped,
                &DiffOptions {
                    keys: vec!["alias".into()],
                    ..Default::default()
                }
            )
            .unwrap_err()
            .contains("unique column")
        );
    }

    #[test]
    fn unanchored_missing_labels_do_not_pair_with_different_named_columns() {
        let left = table("id\t\n1\talpha\n");
        let right = table("\tscore\nalpha\t1\n");
        let diff = compare(
            &left,
            &right,
            &DiffOptions {
                columns_by_position: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            diff.columns
                .iter()
                .all(|col| col.left.is_none() || col.right.is_none())
        );
        assert_eq!(diff.columns.len(), 4);
    }

    #[test]
    fn wider_records_compare_missing_header_fields_by_position() {
        let left = table("id\tvalue\n1\tx\tleft\n");
        let right = table("id\tvalue\n1\tx\tright\n");
        let diff = compare(&left, &right, &DiffOptions::default()).unwrap();
        assert_eq!(diff.columns[2].label, "$3");
        assert_eq!(
            (diff.columns[2].left, diff.columns[2].right),
            (Some(2), Some(2))
        );
        assert_eq!(diff.changed_rows, [0]);
    }

    #[test]
    fn metadata_only_differences_are_aligned_and_reported() {
        let left = table("## source=a\n## shared\nid\tvalue\n1\tx\n");
        let right = table("## source=b\n## shared\n## inserted\nid\tvalue\n1\tx\n");
        let diff = compare(&left, &right, &DiffOptions::default()).unwrap();
        assert!(diff.differs());
        assert!(diff.changed_rows.is_empty());
        assert_eq!(diff.metadata_changes.len(), 2);
        assert_eq!(diff.metadata_changes[0].kind, DiffKind::Changed);
        assert_eq!(diff.metadata_changes[1].kind, DiffKind::Added);
        let mut output = Vec::new();
        write_report(&mut output, &diff, &left, &right).unwrap();
        let records: Vec<serde_json::Value> = std::str::from_utf8(&output)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(records[0]["kind"], "metadata");
        assert_eq!(records[0]["base"], "## source=a");
        assert_eq!(records[0]["comparison"], "## source=b");
        assert!(records[1]["base_line"].is_null());
        assert_eq!(records[1]["comparison_line"], 3);
    }

    #[test]
    fn similar_rows_align_across_insertions_and_deletions_inside_a_changed_block() {
        let left = table("id\tgroup\tregion\tdate\nP1\ta\teast\t2026/12/10\nP2\tb\twest\t2026/12/14\nP3\tc\tsouth\t2026/12/15\n");
        let right = table("id\tgroup\tregion\tdate\nP1\ta\teast\t2026-12-10\nP9\tx\tnorth\t2026-12-19\nP2\tb\twest\t2026-12-14\nP3\tc\tsouth\t2026-12-15\n");
        for (a, b, extra) in [(&left, &right, DiffKind::Added), (&right, &left, DiffKind::Removed)] {
            let diff = compare(a, b, &DiffOptions::default()).unwrap();
            assert_eq!(diff.rows.len(), 4);
            assert_eq!(diff.rows[1].kind, extra);
            let mut output = Vec::new();
            write_report(&mut output, &diff, a, b).unwrap();
            let changes: Vec<serde_json::Value> = std::str::from_utf8(&output).unwrap()
                .lines().map(|s| serde_json::from_str(s).unwrap()).collect();
            for i in [0, 2, 3] {
                let entry = &changes[i];
                assert_eq!(entry["kind"], "changed");
                assert_eq!(entry["cells"].as_array().unwrap().len(), 1);
                assert_eq!(entry["cells"][0]["column"], "date");
            }
        }
    }

    #[test]
    fn similar_rows_preserve_order_with_equal_length_shifts_and_repeated_empty_fields() {
        let left = table("id\tvalue\tpad\tpad\nA\told\t\t\nB\told\t\t\nC\told\t\t\n");
        let right = table("id\tvalue\tpad\tpad\nB\tnew\t\t\nC\tnew\t\t\nX\tnew\t\t\n");
        let diff = compare(&left, &right, &DiffOptions::default()).unwrap();
        let pairs: Vec<_> = diff.rows.iter().map(|r| (r.left, r.right)).collect();
        assert_eq!(pairs, [(Some(0), None), (Some(1), Some(0)), (Some(2), Some(1)), (None, Some(2))]);
    }

    #[test]
    fn ordered_replacements_pair_from_the_start_of_each_gap_and_keep_surplus_rows() {
        let left = table("id\tvalue\nA\told\nB\told\nC\told\nK\tsame\nD\told\n");
        let right = table("id\tvalue\nX\tnew\nY\tnew\nK\tsame\nZ\tnew\nW\tnew\n");
        let diff = compare(&left, &right, &DiffOptions::default()).unwrap();
        use DiffKind::*;
        let pairs: Vec<_> = diff.rows.iter().map(|r| (r.left, r.right, r.kind)).collect();
        assert_eq!(pairs, [
            (Some(0), Some(0), Changed),
            (Some(1), Some(1), Changed),
            (Some(2), None, Removed),
            (Some(3), Some(2), Equal),
            (Some(4), Some(3), Changed),
            (None, Some(4), Added),
        ]);
    }

    #[test]
    fn changed_dates_match_by_content_even_without_an_unchanged_field() {
        let left = table("date\n2026/12/16\n2026/12/20\n");
        let right = table("date\n2026-12-16\nother\n2026-12-20\n");
        let diff = compare(&left, &right, &DiffOptions::default()).unwrap();
        assert_eq!(diff.rows[1].kind, DiffKind::Added);
        assert_eq!(diff.rows[2].kind, DiffKind::Changed);
        assert_eq!((diff.rows[2].left, diff.rows[2].right), (Some(1), Some(2)));
    }

    #[test]
    fn ordered_fallback_rechecks_repeated_rows_when_alignment_exceeds_budget() {
        let left = table("id\nA\nK\nK\nB\n");
        let right = table("id\nC\nK\nK\nD\n");
        for (work, bytes) in [(0, usize::MAX), (usize::MAX, 0)] {
            let mut diff = table_alignment(&left, &right, &[(0, 0)]);
            diff.budget = work;
            diff.byte_budget = bytes;
            let rows = diff.align();
            assert_eq!(rows.iter().map(|row| row.kind).collect::<Vec<_>>(),
                [DiffKind::Changed, DiffKind::Equal, DiffKind::Equal, DiffKind::Changed]);
        }
    }

    #[test]
    fn ordered_insertion_does_not_shift_following_records() {
        let left = table("id\tscore\na\t1\nb\t2\nc\t3\n");
        let right = table("id\tscore\na\t1\nx\t4\nb\t2\nc\t3\n");
        let diff = compare(&left, &right, &DiffOptions::default()).unwrap();
        assert_eq!(diff.changed_rows, [1]);
        assert_eq!(diff.rows[1].kind, DiffKind::Added);
        assert_eq!((diff.rows[3].left, diff.rows[3].right), (Some(2), Some(3)));
    }

    #[test]
    fn keyed_reordering_uses_identity_and_rejects_ambiguous_keys() {
        let left = table("id\tscore\na\t1\nb\t2\n");
        let right = table("id\tscore\nb\t2\na\t9\n");
        let options = DiffOptions {
            keys: vec!["id".into()],
            ..Default::default()
        };
        let diff = compare(&left, &right, &options).unwrap();
        assert_eq!(diff.changed_rows, [0]);
        assert_eq!((diff.rows[0].left, diff.rows[0].right), (Some(0), Some(1)));
        let duplicates = table("id\tscore\na\t1\na\t2\n");
        assert!(
            compare(&left, &duplicates, &options)
                .unwrap_err()
                .contains("duplicate key")
        );
    }

    #[test]
    fn name_mode_reports_added_column_values_without_disturbing_row_alignment() {
        let left = table("id\na\nb\n");
        let right = table("id\textra\na\tx\nb\t\n");
        let opts = DiffOptions {
            columns_by_position: false,
            ..Default::default()
        };
        let diff = compare(&left, &right, &opts).unwrap();
        assert!(diff.schema_changed());
        assert_eq!(diff.changed_rows, [0]);
        assert_eq!((diff.rows[0].left, diff.rows[0].right), (Some(0), Some(0)));
        assert_eq!(diff.rows[0].kind, DiffKind::Changed);
        assert_eq!(diff.rows[1].kind, DiffKind::Equal);
    }

    #[test]
    fn derived_values_classify_pairs_without_changing_identity_or_pairing_with_base_columns() {
        let mut a = table("id\tleft\tright\n1\tx\tz\n2\ty\tw\n");
        let mut b = table("id\tleft\tright\n1\tx\tz\n2\ty\tw\n");
        a.append_column("k".into(), vec!["x".into(), "y".into()]);
        b.append_column("k".into(), vec!["z".into(), "w".into()]);
        let comparison = compare(&a, &b, &DiffOptions::default()).unwrap();
        assert_eq!(comparison.changed_rows, [0, 1]);
        assert!(
            comparison
                .rows
                .iter()
                .all(|row| row.left == row.right && row.kind == DiffKind::Changed)
        );

        let b = table("id\tleft\tright\tk\n1\tx\tz\tx\n2\ty\tw\ty\n");
        let comparison = compare(
            &a,
            &b,
            &DiffOptions {
                columns_by_position: true,
                ..DiffOptions::default()
            },
        )
        .unwrap();
        assert_eq!(comparison.columns[3].left, None);
        assert_eq!(comparison.columns[3].right, Some(3));
        assert_eq!(comparison.columns[4].left, Some(3));
        assert_eq!(comparison.columns[4].right, None);
    }

    #[test]
    fn derived_values_do_not_spend_the_row_alignment_byte_budget() {
        let mut left = table("id\nA\nK\nK\nB\n");
        let right = table("id\nC\nK\nK\nD\n");
        left.append_column("derived".into(), vec!["x".repeat(128); 4]);
        let mut ordered = table_alignment(&left, &right, &[(0, 0)]);
        ordered.byte_budget = 64;
        let rows = ordered.align();
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[1].kind, DiffKind::Equal);
        assert_eq!((rows[1].left, rows[1].right), (Some(1), Some(1)));
    }

    #[test]
    fn positional_json_keeps_the_index_of_a_repeated_column_name() {
        let left = table("id\tscore\tscore\na\t1\t1\n");
        let right = table("id\tscore\tscore\na\t1\t2\n");
        let diff = compare(
            &left,
            &right,
            &DiffOptions {
                columns_by_position: true,
                ..Default::default()
            },
        )
        .unwrap();
        let mut report = Vec::new();
        write_report(&mut report, &diff, &left, &right).unwrap();
        let change: serde_json::Value = serde_json::from_slice(&report).unwrap();
        assert_eq!(change["cells"][0]["column"], "score");
        assert_eq!(change["cells"][0]["base_col"], 3);
        assert_eq!(change["cells"][0]["comparison_col"], 3);
    }

    #[test]
    fn positional_alignment_reports_header_renames() {
        let left = table("old\n1\n");
        let right = table("new\n1\n");
        let diff = compare(
            &left,
            &right,
            &DiffOptions {
                columns_by_position: true,
                ..DiffOptions::default()
            },
        )
        .unwrap();
        assert!(diff.differs());
        assert!(diff.changed_rows.is_empty());
        let mut report = Vec::new();
        write_report(&mut report, &diff, &left, &right).unwrap();
        let entry: serde_json::Value = serde_json::from_slice(&report).unwrap();
        assert_eq!(entry["columns"][0]["base_name"], "old");
        assert_eq!(entry["columns"][0]["comparison_name"], "new");
    }

    #[test]
    fn column_changes_count_even_in_empty_tables() {
        let left = table("id\tvalue\n");
        let right = table("value\tid\textra\n");
        let diff = compare(
            &left,
            &right,
            &DiffOptions {
                columns_by_position: false,
                ..Default::default()
            },
        )
        .unwrap();
        assert!(diff.differs());
        assert!(diff.column_order_changed);
        assert!(diff.rows.is_empty());
        let mut report = Vec::new();
        write_report(&mut report, &diff, &left, &right).unwrap();
        let entry: serde_json::Value = serde_json::from_slice(&report).unwrap();
        assert_eq!(entry["kind"], "columns");
        assert_eq!(entry["columns"][2]["comparison"], 3);
    }
}
