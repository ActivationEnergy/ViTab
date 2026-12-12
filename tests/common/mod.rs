#![allow(dead_code)]

use std::fmt::Debug;

use vitab::table::{DataTable, LoadOptions};

/// Deterministic, zero-dependency XorShift64* PRNG for reproducible property-based tests.
#[derive(Debug, Clone)]
pub struct Rng {
    state: u64,
}

impl Rng {
    pub fn from_seed(seed: u64) -> Self {
        Self {
            state: if seed == 0 { 0x9e37_79b9_7f4a_7c15 } else { seed },
        }
    }

    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        x.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    pub fn next_u8(&mut self) -> u8 {
        (self.next_u64() >> 56) as u8
    }

    pub fn next_usize(&mut self, upper_exclusive: usize) -> usize {
        if upper_exclusive <= 1 {
            0
        } else {
            (self.next_u64() as usize) % upper_exclusive
        }
    }

    pub fn range_usize(&mut self, lo: usize, hi_inclusive: usize) -> usize {
        if hi_inclusive <= lo {
            lo
        } else {
            lo + self.next_usize(hi_inclusive - lo + 1)
        }
    }

    pub fn gen_bool(&mut self, num: u64, den: u64) -> bool {
        (self.next_u64() % den) < num
    }

    pub fn choose<'a, T>(&mut self, items: &'a [T]) -> &'a T {
        &items[self.next_usize(items.len())]
    }
}

/// Returns the configured case count for property tests (`PROPTEST_CASES` / `VITAB_PROP_CASES`).
pub fn prop_cases(default_cases: usize) -> usize {
    for var in ["PROPTEST_CASES", "VITAB_PROP_CASES"] {
        if let Ok(val) = std::env::var(var)
            && let Ok(n) = val.trim().parse::<usize>()
            && n > 0
        {
            return n;
        }
    }
    default_cases
}

/// Returns base seed (`VITAB_PROP_SEED` or stable deterministic default).
pub fn base_seed(suite_salt: u64) -> u64 {
    if let Ok(val) = std::env::var("VITAB_PROP_SEED")
        && let Ok(s) = val.trim().parse::<u64>()
    {
        return s ^ suite_salt;
    }
    0x5649_5441_4250_524f ^ suite_salt
}

/// Runs `cases` randomized property iterations; on failure reports exact seed and case index.
pub fn run_prop<T: Debug>(
    name: &str,
    suite_salt: u64,
    default_cases: usize,
    mut generator: impl FnMut(&mut Rng) -> T,
    mut check: impl FnMut(&T) -> Result<(), String>,
) {
    let cases = prop_cases(default_cases);
    let seed0 = base_seed(suite_salt);
    for case_idx in 0..cases {
        let case_seed = seed0.wrapping_add((case_idx as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15));
        let mut rng = Rng::from_seed(case_seed);
        let input = generator(&mut rng);
        if let Err(err) = check(&input) {
            panic!(
                "property '{name}' failed on case {case_idx}/{cases} (seed={case_seed:#x}):\n  error: {err}\n  input: {input:?}"
            );
        }
    }
}

/// Shrinks a failing sequence of steps via greedy delta-debugging to minimal failing prefix/subsequence.
pub fn shrink_seq<T: Clone + Debug>(
    failing: Vec<T>,
    mut still_fails: impl FnMut(&[T]) -> bool,
) -> Vec<T> {
    let mut best = failing;
    // 1. Binary shrink prefix
    let mut lo = 1usize;
    let mut hi = best.len();
    while lo < hi {
        let mid = lo + (hi - lo) / 2;
        if still_fails(&best[..mid]) {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    best.truncate(hi);
    // 2. Drop individual redundant elements
    let mut i = 0;
    while i < best.len() && best.len() > 1 {
        let mut candidate = best.clone();
        candidate.remove(i);
        if still_fails(&candidate) {
            best = candidate;
        } else {
            i += 1;
        }
    }
    best
}

/// Generates adversarial raw bytes weighted toward UTF-8 BOM, `#`, `"`, delimiters, CRLF, and invalid UTF-8.
pub fn gen_adversarial_bytes(rng: &mut Rng, max_len: usize) -> Vec<u8> {
    let len = rng.range_usize(0, max_len);
    let mut out = Vec::with_capacity(len + 3);
    if rng.gen_bool(1, 5) {
        out.extend_from_slice(b"\xEF\xBB\xBF");
    }
    let specials: &[u8] = b"#\"'\t,;=: \r\n\\a1.0-\x00\x1b\x80\xfe\xff";
    for _ in 0..len {
        if rng.gen_bool(3, 4) {
            out.push(*rng.choose(specials));
        } else {
            out.push(rng.next_u8());
        }
    }
    out
}

/// Generates adversarial column header names covering every historical bug class.
pub fn gen_adversarial_col_name(rng: &mut Rng) -> String {
    const POOL: &[&str] = &[
        "gene",
        "score",
        "maf",
        "NF",
        "0",
        "12",
        "col_1",
        "-log10p",
        "gene-id",
        "chr:pos",
        "a,b",
        "a}b",
        "a\"b",
        "a\\b",
        "Gene Name",
        "基因名",
        "attributes",
        "INFO",
        "$raw",
        "+plus",
    ];
    if rng.gen_bool(4, 5) {
        (*rng.choose(POOL)).to_string()
    } else {
        format!("c_{}", rng.range_usize(0, 99))
    }
}

/// Generates adversarial cell values (numeric edge cases, NA variants, quotes, Unicode, BiDi/ESC).
pub fn gen_adversarial_cell(rng: &mut Rng, include_newlines: bool) -> String {
    const POOL: &[&str] = &[
        "",
        "NA",
        "NaN",
        "NAN",
        " NA ",
        "   ",
        ".",
        "0",
        "-0.0",
        "1",
        "1.0",
        "42",
        "-3.5",
        "1e-5",
        "1e-400",
        "9007199254740992",
        "9007199254740993",
        "00123",
        "123",
        "inf",
        "-inf",
        "Infinity",
        "EGFR",
        "TP53",
        "#ff0000",
        "\"quoted\"",
        "\"5\"-UTR",
        "a,b;c=d",
        "a|b",
        "a\\|b",
        "基因EGFR",
        "e\u{0301}",
        "ID=g1;Name=EGFR;Note=5\" overhang",
        "DP=42;AF=0.1;1000G",
    ];
    let mut s = (*rng.choose(POOL)).to_string();
    if include_newlines && rng.gen_bool(1, 10) {
        s.push_str("\nline2");
    }
    if rng.gen_bool(1, 20) {
        s.push_str("\x1b]52;c;YQ==\x07\u{202e}");
    }
    s
}

/// Generates a random valid `DataTable` with adversarial headers and cells (including optional duplicate headers).
pub fn gen_table(rng: &mut Rng, max_cols: usize, max_rows: usize, allow_dup_headers: bool) -> DataTable {
    let ncols = rng.range_usize(1, max_cols.max(1));
    let nrows = rng.range_usize(0, max_rows);
    let mut headers = Vec::with_capacity(ncols);
    for c in 0..ncols {
        let mut name = gen_adversarial_col_name(rng);
        if !allow_dup_headers && headers.contains(&name) {
            name = format!("col_{c}");
        }
        headers.push(name);
    }
    let mut rows = Vec::with_capacity(nrows);
    for _ in 0..nrows {
        let mut row = Vec::with_capacity(ncols);
        for _ in 0..ncols {
            row.push(gen_adversarial_cell(rng, false));
        }
        rows.push(row);
    }
    DataTable::from_owned(Some(headers), rows, b'\t', Some(b'"'))
}

/// Builds an Arena-backed TSV raw string for repeatable table construction.
pub fn gen_arena_tsv_raw(rng: &mut Rng, min_cols: usize, max_cols: usize, max_rows: usize) -> String {
    let ncols = rng.range_usize(min_cols.max(1), max_cols.max(min_cols.max(1)));
    let nrows = rng.range_usize(1, max_rows.max(1));
    let mut buf = String::new();
    for c in 0..ncols {
        if c > 0 {
            buf.push('\t');
        }
        let h = match c {
            0 => "chrom",
            1 => "pos",
            2 => "gene",
            3 => "score",
            4 => "attributes",
            _ => "val",
        };
        if c >= 5 {
            buf.push_str(&format!("{h}_{c}"));
        } else {
            buf.push_str(h);
        }
    }
    buf.push('\n');
    const CHROMS: &[&str] = &["chr1", "chr2", "chr7", "chrX", "chr10"];
    const GENES: &[&str] = &["EGFR", "TP53", "KRAS", "BRCA1", "NA", ""];
    const SCORES: &[&str] = &["0", "0.05", "1.5", "-2.5", "100", "NA", "inf", "00123", "123"];
    const ATTRS: &[&str] = &[
        "ID=g1;gene=EGFR;biotype=coding",
        "ID=g2;gene=TP53;biotype=coding",
        "ID=g3;gene=KRAS;biotype=lncRNA",
        "ID=g4;gene=BRCA1",
    ];
    for r in 0..nrows {
        for c in 0..ncols {
            if c > 0 {
                buf.push('\t');
            }
            match c {
                0 => buf.push_str(rng.choose(CHROMS)),
                1 => buf.push_str(&((r + 1) * 100).to_string()),
                2 => buf.push_str(rng.choose(GENES)),
                3 => buf.push_str(rng.choose(SCORES)),
                4 => buf.push_str(rng.choose(ATTRS)),
                _ => buf.push_str(&format!("v{}", rng.range_usize(0, 5))),
            }
        }
        buf.push('\n');
    }
    buf
}

/// Builds an Arena-backed TSV `DataTable` for testing arena fast-paths.
pub fn gen_arena_tsv_table(rng: &mut Rng, min_cols: usize, max_cols: usize, max_rows: usize) -> DataTable {
    let buf = gen_arena_tsv_raw(rng, min_cols, max_cols, max_rows);
    DataTable::from_reader(buf.as_bytes(), false, LoadOptions::default()).unwrap()
}

/// Generates terminal dimensions heavily weighted toward tiny/edge sizes `(1..10, 1..10)`.
pub fn gen_term_size(rng: &mut Rng) -> (u16, u16) {
    match rng.next_usize(10) {
        0..=3 => (rng.range_usize(1, 10) as u16, rng.range_usize(1, 10) as u16),
        4..=6 => (rng.range_usize(10, 60) as u16, rng.range_usize(10, 22) as u16),
        _ => (rng.range_usize(60, 160) as u16, rng.range_usize(20, 48) as u16),
    }
}
