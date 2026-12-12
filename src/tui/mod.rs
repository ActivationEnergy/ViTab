pub(crate) mod chrome;
mod editor;
pub mod ex;
mod clipboard;
pub(crate) mod filter_cut_view;
mod genomic;
pub(crate) mod grid;
pub(crate) mod inspect_view;
pub mod modals;
pub mod render;
mod preview;
mod row_search;
mod search_prompt;
mod search_highlight;
mod row_roles;
mod column_actions;
mod file_diff_view;
mod history_file;
mod jump_list;
pub(crate) mod stats_help_view;
mod substitute;
mod substitute_pattern;
mod table_edit;
pub mod theme;
pub(crate) mod widgets;

pub use modals::{
    AutocompleteItem, ColJumpState, CutModalMode, CutModalState, FilterModalState, GroupModalState,
    GroupSortCol, SheetPickerState, SummaryModalState, complete_columns,
};

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::io::{self, IsTerminal as _};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use regex::{Regex, RegexBuilder};

use crate::expr::{ColRef, escape_filter_str, format_col_expr_ref};
use crate::kv::{build_kv_filter_expr, is_kv_cell};
use crate::ops::{FilterRule, HistoryStack, SortKey, TableView};
use crate::table::{BioFormat, DataTable, LoadOptions, is_na_str, is_na_str_for_format};
use crate::writer::ExportScope;
use table_edit::TableEdit;

const DEFAULT_VIEWPORT_ROWS: usize = 24;
const DEFAULT_VIEWPORT_COLS: usize = 80;
const BACKGROUND_SEARCH_THRESHOLD: usize = 2000;
const DEFAULT_MAX_COL_WIDTH: usize = 24;
const SCROLLOFF_ROWS: usize = 3;

pub use editor::VimScope;
pub use file_diff_view::DiffPanel;

/// High-level action returned by [`App::handle_key`] to the terminal event loop.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AppAction {
    Continue,
    Quit,
    QuitAll { force: bool },
    InspectDiff(DiffPanel),
    EditInVim { scope: VimScope, line: Option<std::num::NonZeroU32> },
}

/// Scope for live `/` / `?` / `g/` search and `n` / `N` navigation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SearchScope {
    CurrentCol,
    AllVisibleCols,
    WholeRow,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum SearchCase {
    #[default]
    Smart,
    Sensitive,
    Insensitive,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct SearchOptions {
    literal: bool,
    case: SearchCase,
}

impl SearchOptions {
    fn ignore_case(self, query: &str) -> bool {
        match self.case {
            SearchCase::Smart => !query.chars().any(char::is_uppercase),
            SearchCase::Sensitive => false,
            SearchCase::Insensitive => true,
        }
    }

    fn label(self) -> &'static str {
        match self.case {
            SearchCase::Smart => "smart case",
            SearchCase::Sensitive => "case sensitive",
            SearchCase::Insensitive => "ignore case",
        }
    }

    fn filter_expr(self, query: &str, col: &str, exact: bool, exclude: bool) -> String {
        if exact || (self == Self::default() && col != "$*") {
            return build_search_filter_expr(query, col, exact, exclude);
        }
        let pattern = if self.literal || Regex::new(query).is_err() {
            Cow::Owned(regex::escape(query))
        } else {
            Cow::Borrowed(query)
        };
        let flag = if self.ignore_case(query) { "i" } else { "" };
        let op = if exclude { "!~" } else { "~" };
        format!("{col} {op} /{}/{flag}", escape_slash_regex(&pattern))
    }
}

/// Active live-search prompt state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchState {
    pub forward: bool,
    pub scope: SearchScope,
    pub query: String,
    pub cursor: usize,
    pub match_count: usize,
    pub(crate) match_rank: usize,
    pub(crate) preview_pending: bool,
    preview_revision: u64,
    preview: Option<SearchPreview>,
    pub(crate) options: SearchOptions,
    origin: (usize, usize),
    origin_scroll: (usize, usize),
    pub history: Vec<String>,
    focus: search_prompt::Focus,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct SearchPreview {
    view_epoch: u64,
    hit: Option<(usize, usize)>,
}

#[derive(Debug, Clone, Copy)]
struct SearchPosition {
    view_epoch: u64,
    cursor: (usize, usize),
    rank: usize,
    total: usize,
}

#[derive(Debug)]
struct YankFlash {
    epoch: u64,
    bounds: (usize, usize, usize, usize),
    until: Instant,
}

/// Last committed search parameters used by `n` / `N`, `*` / `#`, `g=` / `g!`, and live highlighting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LastSearch {
    pub query: String,
    pub forward: bool,
    pub scope: SearchScope,
    pub exact_cell: bool,
    pub phys_col: Option<usize>,
    pub highlight_active: bool,
    pub(crate) options: SearchOptions,
}

/// Maximum number of persisted `:` Ex commands retained in history.
pub const MAX_COMMAND_HISTORY: usize = 500;
/// Maximum number of recent commands surfaced at the top of the empty `:` command palette.
pub(crate) const RECENT_PALETTE_MAX: usize = 4;

/// Active `:` Ex-command prompt state (expanded in Task 8).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CommandState {
    pub input: String,
    pub cursor: usize,
    pub selected: usize,
    pub palette_navigated: bool,
    pub arg_complete_prefix: Option<String>,
    pub arg_complete_cursor: Option<usize>,
    pub arg_complete_idx: usize,
    /// `Ctrl+p` / `Ctrl+n` prefix-filtered history navigation cursor (`None` = editing live draft).
    pub history_cursor: Option<usize>,
    /// Saved live draft before starting `Ctrl+p` / `Ctrl+n` history browsing.
    pub history_draft: String,
    /// Prefix used to filter `Ctrl+p` / `Ctrl+n` history browsing.
    pub history_prefix: String,
    /// Interactive `Ctrl+r` reverse history search mode.
    pub history_search: bool,
    /// Query typed inside `Ctrl+r` history search.
    pub history_query: String,
    /// Cursor byte offset inside `history_query`.
    pub history_query_cursor: usize,
    /// Selected index in the `Ctrl+r` filtered history list (0 = newest match).
    pub history_selected: usize,
    /// Saved `(input, cursor)` from normal `:` mode before entering `Ctrl+r` (restored on `Esc`).
    pub saved_before_history_search: Option<(String, usize)>,
    /// Last execution error when a `:` command fails so the user can edit the draft in place.
    pub last_error: Option<String>,
}

impl CommandState {
    /// Resets any active argument `Tab`/`BackTab` cycling session.
    pub fn clear_arg_complete(&mut self) {
        self.arg_complete_prefix = None;
        self.arg_complete_cursor = None;
        self.arg_complete_idx = 0;
    }

    /// Resets any active `Ctrl+p`/`Ctrl+n` history navigation session.
    pub fn clear_history_nav(&mut self) {
        self.history_cursor = None;
        self.history_draft.clear();
        self.history_prefix.clear();
    }
}

/// A single column-value pair inside [`RowDetailState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowDetailField {
    pub col_idx: usize,
    pub name: String,
    pub unpack_source: Option<String>,
    pub kv_dialect: Option<crate::kv::KvDialect>,
    /// Pre-parsed KV pairs for cross-column dialects (e.g. VCF sample columns keyed by `FORMAT`).
    pub kv_pairs: Option<Vec<crate::kv::KvPair>>,
    /// Optional subtle dim annotation (e.g. VCF `##FILTER` / unpacked `##INFO` description).
    pub annotation: Option<String>,
    pub value: String,
    formatted_json: Option<Arc<str>>,
}

/// A single rendered row inside [`RowDetailState`] (either a normal field, a KV parent header,
/// or an expanded KV sub-row).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowDetailDisplayRow {
    pub col_idx: usize,
    pub label: String,
    pub unpack_source: Option<String>,
    pub value: String,
    formatted_json: Option<Arc<str>>,
    /// Optional subtle dim inline annotation (e.g. VCF `##INFO`/`##FORMAT`/`##FILTER` description).
    pub annotation: Option<String>,
    pub is_kv_header: bool,
    pub kv_key: Option<String>,
    pub is_last_kv: bool,
}

/// Single-row vertical transposed inspector state (`Enter` on main table).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowDetailState {
    row_role_control: Option<row_roles::RowRoleControl>,
    pub row_idx: usize,
    pub phys_row: u32,
    pub fields: Vec<RowDetailField>,
    pub bio_format: BioFormat,
    pub vcf_dict: Option<Arc<crate::meta::VcfHeaderDict>>,
    pub hide_na: bool,
    pub expand_kv: bool,
    pub cursor: usize,
    pub scroll_offset: usize,
    /// Line scroll offset within the currently focused field when its wrapped text exceeds the viewport.
    pub value_scroll: usize,
    horizontal_offset: Option<usize>,
    /// Maximum valid `value_scroll` for the focused field as last rendered (`None` before first draw).
    pub last_max_value_scroll: std::cell::Cell<Option<usize>>,
    pub search_active: bool,
    pub search_query: String,
    pub last_query: Option<String>,
    pre_search_cursor: Option<usize>,
    pub status_msg: Option<String>,
    pending_g: bool,
}

impl RowDetailState {
    pub fn pending_g(&self) -> bool {
        self.pending_g
    }

    /// Returns the fields currently displayed (all fields, or only non-NA fields when `hide_na` is true).
    pub fn visible_fields(&self) -> Vec<&RowDetailField> {
        self.fields
            .iter()
            .filter(|f| !self.hide_na || !is_na_str_for_format(f.value.trim(), self.bio_format))
            .collect()
    }

    /// Builds the flattened display rows for `RowDetail`, automatically expanding KV cells
    /// into a header row plus indented key-value sub-rows when `expand_kv` is enabled.
    pub fn display_rows(&self) -> Vec<RowDetailDisplayRow> {
        let vis = self.visible_fields();
        let mut out = Vec::with_capacity(vis.len());
        for f in vis {
            let allow_bare_flags =
                self.bio_format == BioFormat::Vcf && f.name.eq_ignore_ascii_case("INFO");
            let effective_dialect = f.kv_dialect.or_else(|| {
                if is_kv_cell(&f.value, Some(&f.name))
                    || (allow_bare_flags
                        && !crate::kv::parse_kv_pairs_with_flags(&f.value, true).is_empty())
                {
                    Some(crate::kv::KvDialect::Standard { allow_bare_flags })
                } else {
                    None
                }
            });
            let pairs = if self.expand_kv && f.formatted_json.is_none() {
                if let Some(ref pre) = f.kv_pairs {
                    pre.clone()
                } else if let Some(dialect) = effective_dialect {
                    crate::kv::parse_kv_pairs_with_dialect(&f.value, dialect)
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            let is_vcf_sample = matches!(
                effective_dialect,
                Some(crate::kv::KvDialect::VcfSampleFormat { .. })
            );
            if !pairs.is_empty() {
                let key_word = if pairs.len() == 1 { "key" } else { "keys" };
                let header_badge = match effective_dialect.and_then(|d| d.badge_label()) {
                    Some(badge) => format!("[{} {key_word} · {badge}]", pairs.len()),
                    None => format!("[{} {key_word}]", pairs.len()),
                };
                out.push(RowDetailDisplayRow {
                    col_idx: f.col_idx,
                    label: f.name.clone(),
                    unpack_source: f.unpack_source.clone(),
                    value: header_badge,
                    formatted_json: None,
                    annotation: None,
                    is_kv_header: true,
                    kv_key: None,
                    is_last_kv: false,
                });
                let total = pairs.len();
                for (i, pair) in pairs.into_iter().enumerate() {
                    let sub_ann = self.vcf_dict.as_deref().and_then(|d| {
                        if is_vcf_sample {
                            d.describe_format(&pair.key)
                        } else if allow_bare_flags {
                            d.describe_info(&pair.key)
                        } else {
                            None
                        }
                    });
                    out.push(RowDetailDisplayRow {
                        col_idx: f.col_idx,
                        label: pair.key.clone(),
                        unpack_source: None,
                        value: pair.value,
                        formatted_json: None,
                        annotation: sub_ann,
                        is_kv_header: false,
                        kv_key: Some(pair.key),
                        is_last_kv: i + 1 == total,
                    });
                }
            } else {
                out.push(RowDetailDisplayRow {
                    col_idx: f.col_idx,
                    label: f.name.clone(),
                    unpack_source: f.unpack_source.clone(),
                    value: f.value.clone(),
                    formatted_json: if self.expand_kv { f.formatted_json.clone() } else { None },
                    annotation: f.annotation.clone(),
                    is_kv_header: false,
                    kv_key: None,
                    is_last_kv: false,
                });
            }
        }
        out
    }

    /// Returns `(non_na_count, total_count)` across all fields in this row.
    pub fn field_counts(&self) -> (usize, usize) {
        let non_na = self
            .fields
            .iter()
            .filter(|f| !is_na_str_for_format(f.value.trim(), self.bio_format))
            .count();
        (non_na, self.fields.len())
    }
}

/// A single column row inside [`RowCompareState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowCompareField {
    pub col_idx: usize,
    pub name: String,
    pub values: Vec<String>,
    pub is_diff: bool,
    /// Unmerged raw KV values from the reference row (`phys_rows[0]`) for KV sub-rows, so `=`/`!`
    /// distinguishes duplicate keys (`Tag=a;Tag=b`) from a single value containing a comma (`Tag=a,b`).
    pub kv_first_raw_vals: Option<Vec<String>>,
}

/// Multi-row side-by-side diff modal state (`Space` bookmark 2+ rows + `Enter`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RowCompareState {
    pub phys_rows: Vec<usize>,
    pub row_labels: Vec<String>,
    /// Per-column KV dialects inferred once from the active view when opening RowCompare
    /// (matching `RowDetail` and `has_kv()`, avoiding per-frame rescans).
    pub col_dialects: Vec<Option<crate::kv::KvDialect>>,
    pub cursor: usize,
    pub scroll_offset: usize,
    pub diff_only: bool,
    pub expand_kv: bool,
    pub search_query: Option<String>,
    pub last_query: Option<String>,
    pub search_active: bool,
    pre_search_cursor: Option<usize>,
    pub status_msg: Option<String>,
    pending_g: bool,
}

impl RowCompareState {
    pub fn pending_g(&self) -> bool {
        self.pending_g
    }

    /// Builds field comparison rows and returns `(visible_fields, diff_count, total_count)`.
    pub fn build_fields(&self, table: &DataTable) -> (Vec<RowCompareField>, usize, usize) {
        let num_cols = table.num_cols();
        let mut all = Vec::with_capacity(num_cols);
        let mut diff_count = 0usize;
        for c in 0..num_cols {
            let name = table
                .col_name(c)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("col_{}", c + 1));
            let values: Vec<String> = self
                .phys_rows
                .iter()
                .map(|&r| table.cell(r, c).into_owned())
                .collect();

            let col_dialect = if self.expand_kv {
                self.col_dialects.get(c).copied().flatten()
            } else {
                None
            };
            if let Some(dialect) = col_dialect
                && self
                    .phys_rows
                    .iter()
                    .any(|&r| !crate::kv::parse_kv_pairs_for_row(table, r, c, dialect).is_empty())
            {
                let mut row_maps: Vec<HashMap<String, String>> =
                    Vec::with_capacity(values.len());
                let mut first_raw_map: HashMap<String, Vec<String>> = HashMap::new();
                let mut union_keys: Vec<String> = Vec::new();
                let mut seen_keys: HashSet<String> = HashSet::new();
                let mut header_vals: Vec<String> = Vec::with_capacity(values.len());

                for (vi, &phys_r) in self.phys_rows.iter().enumerate() {
                    let raw_pairs = crate::kv::parse_kv_pairs_for_row(table, phys_r, c, dialect);
                    if vi == 0 {
                        for pair in &raw_pairs {
                            first_raw_map
                                .entry(pair.key.clone())
                                .or_default()
                                .push(pair.value.clone());
                        }
                    }
                    let merged = crate::kv::parse_kv_merged_for_row(table, phys_r, c, dialect);
                    let key_word = if merged.len() == 1 { "key" } else { "keys" };
                    let badge = match dialect.badge_label() {
                        Some(b) => format!("[{} {key_word} · {b}]", merged.len()),
                        None => format!("[{} {key_word}]", merged.len()),
                    };
                    header_vals.push(badge);
                    let mut map = HashMap::with_capacity(merged.len());
                    for pair in merged {
                        if seen_keys.insert(pair.key.clone()) {
                            union_keys.push(pair.key.clone());
                        }
                        map.insert(pair.key, pair.value);
                    }
                    row_maps.push(map);
                }

                let mut sub_rows = Vec::with_capacity(union_keys.len());
                let mut any_sub_diff = false;
                let total_keys = union_keys.len();
                for (ki, key) in union_keys.into_iter().enumerate() {
                    let sub_vals: Vec<String> = row_maps
                        .iter()
                        .map(|m| m.get(&key).cloned().unwrap_or_default())
                        .collect();
                    let sub_diff = sub_vals.windows(2).any(|w| w[0] != w[1]);
                    if sub_diff {
                        any_sub_diff = true;
                        diff_count += 1;
                    }
                    let branch = if ki + 1 == total_keys {
                        "  └─ "
                    } else {
                        "  ├─ "
                    };
                    let first_raw = first_raw_map.remove(&key).unwrap_or_default();
                    sub_rows.push(RowCompareField {
                        col_idx: c,
                        name: format!("{branch}{key}"),
                        values: sub_vals,
                        is_diff: sub_diff,
                        kv_first_raw_vals: Some(first_raw),
                    });
                }

                all.push(RowCompareField {
                    col_idx: c,
                    name,
                    values: header_vals,
                    is_diff: any_sub_diff,
                    kv_first_raw_vals: None,
                });
                all.extend(sub_rows);
            } else {
                let is_diff = values.windows(2).any(|w| w[0] != w[1]);
                if is_diff {
                    diff_count += 1;
                }
                all.push(RowCompareField {
                    col_idx: c,
                    name,
                    values,
                    is_diff,
                    kv_first_raw_vals: None,
                });
            }
        }
        let total = all.len();
        if self.diff_only {
            all.retain(|f| f.is_diff);
            // Reassign tree connectors on remaining KV children so `├─` never dangles at the end.
            let len = all.len();
            for i in 0..len {
                let rest = if let Some(r) = all[i].name.strip_prefix("  ├─ ") {
                    Some(r.to_string())
                } else {
                    all[i].name.strip_prefix("  └─ ").map(str::to_string)
                };
                if let Some(key) = rest {
                    let has_next_sibling = i + 1 < len
                        && all[i + 1].col_idx == all[i].col_idx
                        && (all[i + 1].name.starts_with("  ├─ ")
                            || all[i + 1].name.starts_with("  └─ "));
                    let branch = if has_next_sibling {
                        "  ├─ "
                    } else {
                        "  └─ "
                    };
                    all[i].name = format!("{branch}{key}");
                }
            }
        }
        (all, diff_count, total)
    }
}

/// Unified two-column Key / Value inspector modal for leading file header/comment lines
/// (VCF `##...`, GFF/GTF `#...`, BED `browser`/`track`/`#...`, or TSV/CSV comment preambles).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MetaDetailState {
    row_role_control: Option<row_roles::RowRoleControl>,
    pub entries: Vec<crate::meta::MetaEntry>,
    pub bio_format: BioFormat,
    pub raw_mode: bool,
    pub cursor: usize,
    pub scroll_offset: usize,
    pub value_scroll: usize,
    pub last_max_value_scroll: std::cell::Cell<Option<usize>>,
    pub search_active: bool,
    pub search_query: String,
    pub last_query: Option<String>,
    pre_search_cursor: Option<usize>,
    pub status_msg: Option<String>,
    pending_g: bool,
}

impl MetaDetailState {
    pub fn pending_g(&self) -> bool {
        self.pending_g
    }
}

/// Scrollable, searchable keybinding & Ex-command cheat-sheet modal state (`F1` / `:help`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HelpState {
    pub scroll: usize,
    pub query: String,
    pub searching: bool,
}

/// Current TUI interaction mode.
#[derive(Debug, Clone, PartialEq)]
pub enum Mode {
    Normal,
    VisualBlock { anchor: (usize, usize) },
    VisualLine { anchor_row: usize },
    VisualCol { anchor_col: usize },
    Search(SearchState),
    Command(CommandState),
    Substitute(Box<substitute::Confirmation>),
    RowDetail(RowDetailState),
    RowCompare(RowCompareState),
    MetaDetail(MetaDetailState),
    FilterModal(FilterModalState),
    CutModal(CutModalState),
    RestoreColumns(column_actions::RestoreColumns),
    SummaryModal(SummaryModalState),
    GroupModal(GroupModalState),
    ColJump(ColJumpState),
    SheetPicker(SheetPickerState),
    Help(HelpState),
}

type ColTopValuesCache = (u64, usize, Vec<(String, usize)>);
type ColValuesCache = ((u64, usize, bool), Vec<(String, usize)>);
type ExtFileColsCache = (
    String,
    Option<String>,
    bool,
    Vec<crate::expr::ExternalColPreview>,
);

/// Lightweight per-session caches powering live `:` Ex argument drawers and ghost suggestions
/// without re-scanning KV columns or re-reading external files on every keystroke/frame.
type KvKeyCacheMap = HashMap<(usize, Option<(u8, u8)>), Vec<crate::kv::KvKeySummary>>;

type CachedSearchMatcher = ((String, bool, SearchOptions), Arc<SearchMatcher>);
type SubstituteDraft = (u64, String, Result<Option<Arc<substitute::Preview>>, String>);
type SubstituteResult = (u64, Arc<substitute::Preview>, substitute::MatchSummary);


#[derive(Debug, Default)]
pub(crate) struct ExLiveCaches {
    pub kv_keys: Option<(u64, KvKeyCacheMap)>,
    pub kv_cols: Option<(u64, HashMap<usize, usize>)>,
    pub kv_dialects: Option<(u64, HashMap<usize, Option<crate::kv::KvDialect>>)>,
    col_top_values: Option<ColValuesCache>,
    pub transposed_col_top_values: Option<ColTopValuesCache>,
    pub ext_file_cols: Option<ExtFileColsCache>,
    pub ext_excel_sheets: Option<(String, Vec<String>)>,
    pub fs_dir: Option<(String, Vec<String>)>,
    pub grep_preview: Option<(u64, String, usize, bool)>,
    substitute_draft: Option<SubstituteDraft>,
    substitute_result: Option<SubstituteResult>,
    pub vis_bookmark_count: Option<(u64, usize, usize)>,
    search_matcher: [Option<CachedSearchMatcher>; 2],
}

impl ExLiveCaches {
    pub fn clear_io_caches(&mut self) {
        self.ext_file_cols = None;
        self.ext_excel_sheets = None;
        self.fs_dir = None;
        self.substitute_draft = None;
        self.substitute_result = None;
    }
}

/// Vertical focus level in Normal mode on the main table grid.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum TableFocus {
    /// Normal data cell focus at `(cursor.0, cursor.1)`.
    #[default]
    Data,
    /// Column header focus at column `cursor.1` (reached via `k`/`↑` from Row 1).
    Header,
    /// Dim file-header comment banner above the table header (reached via `k`/`↑` from Header).
    MetaBanner,
}

/// Pure headless TUI state machine for ViTab.
#[derive(Debug)]
pub struct App {
    file_diff: Option<file_diff_view::DiffView>,
    comparison_member: bool,
    comparison_peer_path: Option<PathBuf>,
    pub table: DataTable,
    pub load_opts: LoadOptions,
    /// True when the user explicitly passed `-d` / `--delimiter` on CLI (needed so `:cli`
    /// preserves `-d '\t'` for stdin rather than falling back to stdin auto-detection; F07).
    pub explicit_delimiter: bool,
    pub source_path: Option<PathBuf>,
    source_label: Option<String>,
    pub source_bio_format: crate::table::BioFormat,
    /// Pre-formatted single-line summary of file metadata headers (`##...`), computed once on load.
    pub(crate) meta_banner_summary: String,
    pub save_target: Option<PathBuf>,
    pub(super) save_target_delimiter: Option<u8>,
    pub excel_meta: Option<crate::excel::ExcelWorkbookMeta>,
    pub history: HistoryStack,
    pub cursor: (usize, usize),
    pub scroll_offset: (usize, usize),
    pub viewport_rows: usize,
    pub viewport_cols: usize,
    pub mode: Mode,
    pub status_msg: Option<String>,
    pub show_line_numbers: bool,
    pub max_col_width: usize,
    pub show_bars: bool,
    pub semantic_colors: bool,
    pub light_theme: bool,
    pub mono_theme: bool,
    pub align_numeric: bool,
    pub detail_hide_na: bool,
    /// Vertical focus level on the main table grid (`Data` ↔ `Header` ↔ `MetaBanner`).
    pub table_focus: TableFocus,
    /// Last known terminal height (`u16::MAX` when running headless without `draw`/`sync_viewport`).
    pub(crate) last_term_h: std::cell::Cell<u16>,
    last_term_w: std::cell::Cell<u16>,
    rendered_search_ghost: std::cell::RefCell<Option<search_prompt::RenderedGhost>>,
    pub rendered_col_start: std::cell::Cell<usize>,
    pub(crate) view_epoch: u64,
    pub(crate) bar_stats_cache: std::cell::RefCell<render::BarStatsCache>,
    pub(crate) ex_live_caches: std::cell::RefCell<ExLiveCaches>,
    pub(crate) rendered_bar_columns: std::cell::RefCell<Vec<usize>>,
    /// Real list height of the active modal as last rendered (0 = not yet rendered).
    pub(crate) modal_list_rows: std::cell::Cell<usize>,
    pub last_search: Option<LastSearch>,
    last_substitute_pattern: Option<substitute_pattern::Pattern>,
    last_table_edit: Option<TableEdit>,
    search_position: Option<SearchPosition>,
    pub search_history: Vec<String>,
    pub command_history: Vec<String>,
    command_history_path: Option<PathBuf>,
    search_history_path: Option<PathBuf>,
    pub last_yanked: Option<String>,
    yank_flash: Option<YankFlash>,
    last_visual_scope: Option<(u64, ExportScope)>,
    count_buf: String,
    pending_key: Option<char>,
    jump_list: jump_list::JumpList,
    background_previews: bool,
    filter_preview_revision: std::cell::Cell<u64>,
    search_preview_revision: u64,
    last_interrupt: Option<Instant>,
}

impl App {
    /// Creates a new headless TUI application state around `table`.
    pub fn new(
        table: DataTable,
        source_path: Option<PathBuf>,
        initial_view: Option<TableView>,
    ) -> Self {
        let load_opts = LoadOptions {
            delimiter: table.delimiter(),
            has_header: table.headers().is_some(),
            quote: table.quote(),
        };
        let source_bio_format = table.bio_format();
        let meta_banner_summary = if table.has_meta_lines() {
            crate::meta::format_meta_banner_summary(table.meta_lines(), source_bio_format)
        } else {
            String::new()
        };
        let view = initial_view.unwrap_or_else(|| TableView::initial(&table));
        let history = HistoryStack::new_with_extra(view, (0, 0), table.snapshot_extra_columns());
        let history_dir = if cfg!(test) { None } else { history_file::default_dir() };
        let command_history_path = history_dir.as_ref().map(|dir| dir.join("cmd_history"));
        let search_history_path = history_dir.as_ref().map(|dir| dir.join("search_history"));
        let command_history = command_history_path.as_deref()
            .map(|path| history_file::load(path, history_file::Kind::Command))
            .unwrap_or_default();
        let search_history = search_history_path.as_deref()
            .map(|path| history_file::load(path, history_file::Kind::Search))
            .unwrap_or_default();
        Self {
            file_diff: None,
            comparison_member: false,
            comparison_peer_path: None,
            table,
            load_opts,
            explicit_delimiter: false,
            source_path,
            source_label: None,
            source_bio_format,
            meta_banner_summary,
            save_target: None,
            save_target_delimiter: None,
            excel_meta: None,
            history,
            cursor: (0, 0),
            scroll_offset: (0, 0),
            viewport_rows: DEFAULT_VIEWPORT_ROWS,
            viewport_cols: DEFAULT_VIEWPORT_COLS,
            mode: Mode::Normal,
            status_msg: None,
            show_line_numbers: true,
            max_col_width: DEFAULT_MAX_COL_WIDTH,
            show_bars: false,
            semantic_colors: true,
            light_theme: false,
            mono_theme: !cfg!(test) && theme::detect_no_color_env(),
            align_numeric: true,
            detail_hide_na: false,
            table_focus: TableFocus::Data,
            last_term_h: std::cell::Cell::new(u16::MAX),
            last_term_w: std::cell::Cell::new(u16::MAX),
            rendered_search_ghost: std::cell::RefCell::new(None),
            rendered_col_start: std::cell::Cell::new(0),
            view_epoch: 0,
            bar_stats_cache: std::cell::RefCell::new(render::BarStatsCache::default()),
            ex_live_caches: std::cell::RefCell::new(ExLiveCaches::default()),
            rendered_bar_columns: std::cell::RefCell::new(Vec::new()),
            modal_list_rows: std::cell::Cell::new(0),
            last_search: None,
            last_substitute_pattern: None,
            last_table_edit: None,
            search_position: None,
            search_history,
            search_history_path,
            command_history,
            command_history_path,
            last_yanked: None,
            yank_flash: None,
            last_visual_scope: None,
            count_buf: String::new(),
            pending_key: None,
            jump_list: jump_list::JumpList::default(),
            background_previews: false,
            filter_preview_revision: std::cell::Cell::new(0),
            search_preview_revision: 0,
            last_interrupt: None,
        }
    }

    /// Returns the active [`TableView`].
    pub fn view(&self) -> &TableView {
        self.history.current_view()
    }

    pub(crate) fn save_last_visual_scope(&mut self) {
        self.last_visual_scope = self
            .current_visual_export_scope()
            .map(|scope| (self.view_epoch, scope));
    }

    pub(crate) fn last_visual_export_scope(&self) -> Option<ExportScope> {
        self.last_visual_scope
            .and_then(|(epoch, scope)| (epoch == self.view_epoch).then_some(scope))
    }

    /// A content-only edit invalidates search caches while keeping compatible visual coordinates.
    fn advance_edit_epoch(&mut self, visual: Option<ExportScope>) {
        self.view_epoch = self.view_epoch.wrapping_add(1);
        if let Some(scope) = visual {
            self.last_visual_scope = Some((self.view_epoch, scope));
        }
    }

    fn same_visible_mapping(&self, other: &TableView) -> bool {
        let view = self.view();
        view.transposed == other.transposed
            && view.col_order == other.col_order
            && (std::sync::Arc::ptr_eq(&view.row_indices, &other.row_indices)
                || view.row_indices == other.row_indices)
    }

    fn substitute_preview(&self, input: &str) -> Result<Option<Arc<substitute::Preview>>, String> {
        if let Some((epoch, draft, result)) = &self.ex_live_caches.borrow().substitute_draft
            && *epoch == self.view_epoch && draft == input
        {
            return result.clone();
        }
        let compiled = ex::substitute_preview(self, input).map(|preview| preview.map(Arc::new));
        self.ex_live_caches.borrow_mut().substitute_draft =
            Some((self.view_epoch, input.to_owned(), compiled.clone()));
        compiled
    }

    fn substitute_summary(&self, preview: &Arc<substitute::Preview>) -> Option<substitute::MatchSummary> {
        if let Some((epoch, query, result)) = &self.ex_live_caches.borrow().substitute_result
            && *epoch == self.view_epoch && query == preview
        {
            return Some(*result);
        }
        if self.background_previews {
            return None;
        }
        let result = preview.summarize(&self.table, self.view(), || false)?;
        self.ex_live_caches.borrow_mut().substitute_result =
            Some((self.view_epoch, Arc::clone(preview), result));
        Some(result)
    }

    /// Returns the active Normal/Visual pending prefix key (`'g'`, `'z'`, `'d'`, or `'Z'`), if any.
    pub fn pending_key(&self) -> Option<char> {
        self.pending_key
    }

    /// Pending Vim-style numeric repeat prefix (e.g. `"5"` before `j`/`k`/`G`).
    pub fn count_buf(&self) -> &str {
        &self.count_buf
    }

    /// Returns the cached count of currently visible bookmarked rows, avoiding per-frame O(N) scans.
    pub(crate) fn cached_visible_bookmark_count(&self) -> usize {
        let view = self.view();
        let total_bm = view.bookmarked_rows.len();
        if total_bm == 0 {
            return 0;
        }
        if view.row_indices.len() == self.table.num_rows() {
            return total_bm;
        }
        {
            let caches = self.ex_live_caches.borrow();
            if let Some((epoch, cached_total, vis_bm)) = caches.vis_bookmark_count
                && epoch == self.view_epoch
                && cached_total == total_bm
            {
                return vis_bm;
            }
        }
        let vis_bm = view
            .row_indices
            .iter()
            .filter(|r| view.bookmarked_rows.contains(r))
            .count();
        self.ex_live_caches.borrow_mut().vis_bookmark_count =
            Some((self.view_epoch, total_bm, vis_bm));
        vis_bm
    }

    /// Visible list rows of the active modal (as last rendered), falling back to the main viewport.
    pub(crate) fn list_viewport_rows(&self) -> usize {
        match self.modal_list_rows.get() {
            0 => self.viewport_rows,
            rows => rows,
        }
    }

    /// Returns up to `limit` most recent `:` Ex commands (newest first).
    pub fn recent_command_history(&self, limit: usize) -> Vec<&str> {
        self.command_history
            .iter()
            .rev()
            .take(limit)
            .map(String::as_str)
            .collect()
    }

    /// Returns cached smart column-level [`crate::kv::KvDialect`] for `phys_col`.
    pub(crate) fn cached_col_kv_dialect(&self, phys_col: usize) -> Option<crate::kv::KvDialect> {
        {
            let caches = self.ex_live_caches.borrow();
            if let Some((epoch, ref map)) = caches.kv_dialects
                && epoch == self.view_epoch
                && let Some(&dialect) = map.get(&phys_col)
            {
                return dialect;
            }
        }
        let dialect = crate::kv::infer_kv_dialect(&self.table, &self.view().row_indices, phys_col);
        let mut caches = self.ex_live_caches.borrow_mut();
        match caches.kv_dialects {
            Some((epoch, ref mut map)) if epoch == self.view_epoch => {
                map.insert(phys_col, dialect);
            }
            _ => {
                let mut map = HashMap::new();
                map.insert(phys_col, dialect);
                caches.kv_dialects = Some((self.view_epoch, map));
            }
        }
        dialect
    }

    /// Returns cached KV key summaries (up to 200 sampled visible rows) for `phys_col`.
    pub(crate) fn cached_kv_key_summaries(&self, phys_col: usize) -> Vec<crate::kv::KvKeySummary> {
        self.cached_kv_key_summaries_with_sep(phys_col, None)
    }

    /// Returns cached KV key summaries (up to 200 sampled visible rows) for `phys_col`,
    /// optionally using an explicit `(pair_sep, kv_sep)` delimiter override.
    pub(crate) fn cached_kv_key_summaries_with_sep(
        &self,
        phys_col: usize,
        explicit_sep: Option<(u8, u8)>,
    ) -> Vec<crate::kv::KvKeySummary> {
        {
            let caches = self.ex_live_caches.borrow();
            if let Some((epoch, ref map)) = caches.kv_keys
                && epoch == self.view_epoch
                && let Some(summaries) = map.get(&(phys_col, explicit_sep))
            {
                return summaries.clone();
            }
        }
        let summaries = match explicit_sep {
            Some((pair_sep, kv_sep)) => crate::kv::discover_kv_key_summaries_with_dialect(
                &self.table,
                &self.view().row_indices,
                phys_col,
                Some(200),
                crate::kv::KvDialect::Delimited { pair_sep, kv_sep },
            ),
            None => match self.cached_col_kv_dialect(phys_col) {
                Some(dialect) => crate::kv::discover_kv_key_summaries_with_dialect(
                    &self.table,
                    &self.view().row_indices,
                    phys_col,
                    Some(200),
                    dialect,
                ),
                None => Vec::new(),
            },
        };
        let mut caches = self.ex_live_caches.borrow_mut();
        let map = match caches.kv_keys {
            Some((epoch, ref mut m)) if epoch == self.view_epoch => m,
            _ => &mut caches.kv_keys.insert((self.view_epoch, HashMap::new())).1,
        };
        map.insert((phys_col, explicit_sep), summaries.clone());
        summaries
    }

    /// Returns a map of `phys_col -> sample_kv_key_count` for columns containing structured KV cells.
    pub(crate) fn cached_kv_cols(&self) -> HashMap<usize, usize> {
        {
            let caches = self.ex_live_caches.borrow();
            if let Some((epoch, ref map)) = caches.kv_cols
                && epoch == self.view_epoch
            {
                return map.clone();
            }
        }
        let view = self.view();
        let mut map = HashMap::new();
        for phys in 0..self.table.num_cols() {
            let keys = crate::kv::discover_kv_key_summaries(
                &self.table,
                &view.row_indices,
                phys,
                Some(16),
            );
            if !keys.is_empty() {
                map.insert(phys, keys.len());
            }
        }
        self.ex_live_caches.borrow_mut().kv_cols = Some((self.view_epoch, map.clone()));
        map
    }

    /// Returns cached top distinct non-empty values `(value, count)` for `phys_col` (up to 500 sampled rows).
    pub(crate) fn cached_col_top_values(&self, phys_col: usize) -> Vec<(String, usize)> {
        self.cached_col_values(phys_col, true)
    }

    pub(super) fn cached_col_values(&self, phys_col: usize, trim: bool) -> Vec<(String, usize)> {
        if phys_col >= self.table.num_cols() {
            return Vec::new();
        }
        {
            let caches = self.ex_live_caches.borrow();
            if let Some((key, ref vals)) = caches.col_top_values
                && key == (self.view_epoch, phys_col, trim)
            {
                return vals.clone();
            }
        }
        let rows = &self.view().row_indices;
        let sample = &rows[..rows.len().min(500)];
        let mut counts: HashMap<String, usize> = HashMap::new();
        for &r in sample {
            let cell = self.table.cell(r as usize, phys_col);
            let val = if trim { cell.trim() } else { cell.as_ref() };
            if !self.table.is_na(val) {
                *counts.entry(val.to_string()).or_insert(0) += 1;
            }
        }
        let mut out: Vec<(String, usize)> = counts.into_iter().collect();
        out.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
        out.truncate(40);
        self.ex_live_caches.borrow_mut().col_top_values =
            Some(((self.view_epoch, phys_col, trim), out.clone()));
        out
    }

    /// Returns cached external `@file` column previews for `(path, sheet, sheet_quoted)`.
    pub(crate) fn cached_external_file_cols(
        &self,
        path: &str,
        sheet: Option<&str>,
        sheet_quoted: bool,
    ) -> Vec<crate::expr::ExternalColPreview> {
        {
            let caches = self.ex_live_caches.borrow();
            if let Some((ref p, ref s, sq, ref cols)) = caches.ext_file_cols
                && p == path
                && s.as_deref() == sheet
                && sq == sheet_quoted
            {
                return cols.clone();
            }
        }
        let cols = crate::expr::peek_external_file_columns(path, sheet, sheet_quoted);
        self.ex_live_caches.borrow_mut().ext_file_cols = Some((
            path.to_string(),
            sheet.map(str::to_string),
            sheet_quoted,
            cols.clone(),
        ));
        cols
    }

    /// Returns cached filesystem entries matching `prefix` (caching the directory listing per `dir_part`).
    pub(crate) fn cached_fs_path_candidates(&self, prefix: &str) -> Vec<String> {
        let (dir_part, file_prefix) = match prefix.rfind('/') {
            Some(pos) => (&prefix[..=pos], &prefix[pos + 1..]),
            None => ("", prefix),
        };
        let all_entries: Vec<String> = {
            let mut caches = self.ex_live_caches.borrow_mut();
            if let Some((ref cached_dir, ref entries)) = caches.fs_dir
                && cached_dir == dir_part
            {
                entries.clone()
            } else {
                let fresh = ex::list_fs_path_candidates(dir_part);
                caches.fs_dir = Some((dir_part.to_string(), fresh.clone()));
                fresh
            }
        };
        let needle = format!("{dir_part}{file_prefix}");
        all_entries
            .into_iter()
            .filter(|entry| entry.starts_with(&needle))
            .collect()
    }

    /// Returns cached Excel sheet names for an external `@file` path (avoids re-parsing zip XML per frame).
    pub(crate) fn cached_excel_sheets(&self, path: &str) -> Vec<String> {
        #[cfg(feature = "excel")]
        {
            {
                let caches = self.ex_live_caches.borrow();
                if let Some((ref p, ref sheets)) = caches.ext_excel_sheets
                    && p == path
                {
                    return sheets.clone();
                }
            }
            let sheets = crate::excel::list_sheets(std::path::Path::new(path)).unwrap_or_default();
            self.ex_live_caches.borrow_mut().ext_excel_sheets =
                Some((path.to_string(), sheets.clone()));
            sheets
        }
        #[cfg(not(feature = "excel"))]
        {
            let _ = path;
            Vec::new()
        }
    }

    /// Returns the cached grep preview, or schedules its calculation through the event loop.
    pub(crate) fn cached_grep_match_count(&self, raw_pattern: &str, force_ci: bool) -> Option<(usize, bool)> {
        let cache_key = format!("{force_ci}:{raw_pattern}");
        if let Some((epoch, ref key, count, literal)) = self.ex_live_caches.borrow().grep_preview
            && epoch == self.view_epoch && key == &cache_key
        {
            return Some((count, literal));
        }
        if self.background_search_preview() { return None; }
        let (count, literal) = grep_match_count(&self.table, self.view(), raw_pattern, force_ci, || false);
        self.ex_live_caches.borrow_mut().grep_preview =
            Some((self.view_epoch, cache_key, count, literal));
        Some((count, literal))
    }

    /// Returns a cached compiled [`SearchMatcher`] for `(query, exact_cell)` so render frames
    /// never recompile regexes on every redraw.
    pub(crate) fn cached_search_matcher(
        &self,
        query: &str,
        exact_cell: bool,
        options: SearchOptions,
    ) -> Arc<SearchMatcher> {
        let mut caches = self.ex_live_caches.borrow_mut();
        for ((cached_query, exact, cached_options), matcher) in caches.search_matcher.iter().flatten() {
            if cached_query == query && *exact == exact_cell && *cached_options == options {
                return Arc::clone(matcher);
            }
        }
        let compiled = Arc::new(SearchMatcher::with_options(query, exact_cell, options));
        caches.search_matcher[1] = caches.search_matcher[0].take();
        caches.search_matcher[0] = Some(((query.to_string(), exact_cell, options), Arc::clone(&compiled)));
        compiled
    }

    /// Records an executed `:` Ex command into deduplicated session history and persists it
    /// to disk when a history path is configured.
    pub fn record_command_history(&mut self, raw: &str) {
        let input = ex::history_input(raw);
        let trimmed = input.trim().trim_start_matches(':').trim();
        if trimmed.is_empty() {
            return;
        }
        // Normalize any embedded newlines into single spaces so the line-oriented file stays clean.
        let cleaned: String = trimmed
            .chars()
            .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
            .collect();
        let cleaned = cleaned.trim();
        if cleaned.is_empty() {
            return;
        }
        // Exclude pure exit commands so they don't crowd out real analytical commands.
        if matches!(
            cleaned.to_ascii_lowercase().as_str(),
            "q" | "q!" | "qa" | "qa!" | "quit" | "quit!"
        ) {
            return;
        }
        history_file::remember(&mut self.command_history, cleaned);
        if let Some(ref path) = self.command_history_path {
            match history_file::save(path, history_file::Kind::Command, cleaned) {
                Ok(saved) => self.command_history = saved,
                Err(err) => self.status_msg = Some(format!("Could not save command history: {err}")),
            }
        }
    }

    fn record_search_history(&mut self, query: &str) {
        history_file::remember(&mut self.search_history, query);
        if let Some(ref path) = self.search_history_path {
            match history_file::save(path, history_file::Kind::Search, query) {
                Ok(saved) => self.search_history = saved,
                Err(err) => self.status_msg = Some(format!("Could not save search history: {err}")),
            }
        }
    }

    /// Configures a custom command history persistence path and loads existing entries (used by tests).
    #[cfg(test)]
    pub(crate) fn set_command_history_path(&mut self, path: Option<PathBuf>) {
        self.command_history = path
            .as_deref()
            .map(|path| history_file::load(path, history_file::Kind::Command))
            .unwrap_or_default();
        self.command_history_path = path;
    }

    /// Appends a non-drilldown filter expression, recomputing and recording a history snapshot.
    pub fn apply_filter_expr(&mut self, expr: String) -> Result<(), String> {
        let mut next_view = self.view().clone();
        let mut rules = next_view.filter_rules.clone();
        let preserves_existing_snaps = !expr.contains('@');
        rules.push(FilterRule {
            expr,
            enabled: true,
            is_drilldown: false,
        });
        let res = if preserves_existing_snaps {
            next_view.set_filter_rules_preserving_snapshots(&self.table, rules)
        } else {
            next_view.set_filter_rules(&self.table, rules)
        };
        res.map_err(|e| e.to_string())?;
        self.push_view(next_view);
        Ok(())
    }

    /// Pushes a modified [`TableView`] onto `history` and clamps cursor/scroll to new bounds.
    pub fn push_view(&mut self, next_view: TableView) {
        self.push_view_with_label(next_view, None);
    }

    fn push_view_with_label(&mut self, next_view: TableView, label: Option<String>) {
        self.history.set_current_cursor(self.cursor);
        let extra_cols = self.table.snapshot_extra_columns();
        if let Some(label) = label {
            self.history
                .push_with_extra_labeled(next_view, self.cursor, extra_cols, label);
        } else {
            self.history
                .push_with_extra(next_view, self.cursor, extra_cols);
        }
        self.view_epoch = self.view_epoch.wrapping_add(1);
        self.clamp_cursor_and_scroll();
        self.history.set_current_cursor(self.cursor);
    }

    fn replace_genomic_table(&mut self, table: DataTable, label: String) {
        self.history.set_current_cursor(self.cursor);
        self.history.push_replacement_buffer(
            TableView::initial(&table), (0, 0), &self.table, &table, label,
        );
        self.table = table;
        self.refresh_file_metadata();
        self.table_focus = TableFocus::Data;
        self.cursor = (0, 0);
        self.view_epoch = self.view_epoch.wrapping_add(1);
        self.clamp_cursor_and_scroll();
    }

    /// Records the command-line view as the starting checkpoint. The undo baseline
    /// predates the pipeline's derived columns.
    pub fn push_startup_view(&mut self, view: TableView) {
        self.history = HistoryStack::new(self.view().clone(), self.cursor);
        self.push_view(view);
        self.history.mark_export_saved();
    }

    /// Returns `(visible_rows, visible_cols)` accounting for virtual `:transpose`.
    pub fn visible_dims(&self) -> (usize, usize) {
        let view = self.view();
        if view.transposed {
            let has_hdr = usize::from(self.table.headers().is_some());
            (view.col_order.len(), has_hdr + view.row_indices.len())
        } else {
            (view.row_indices.len(), view.col_order.len())
        }
    }

    /// Returns the cell text at visible `(vis_row, vis_col)` coordinates, or `""` if out of range.
    pub fn visible_cell(&self, vis_row: usize, vis_col: usize) -> Cow<'_, str> {
        visible_cell_of(&self.table, self.view(), vis_row, vis_col)
    }

    /// Returns the physical row index under the cursor (if pointing at a data row).
    pub fn current_phys_row(&self) -> Option<u32> {
        let view = self.view();
        if view.transposed {
            let has_hdr = self.table.headers().is_some();
            if has_hdr {
                self.cursor
                    .1
                    .checked_sub(1)
                    .and_then(|idx| view.row_indices.get(idx).copied())
            } else {
                view.row_indices.get(self.cursor.1).copied()
            }
        } else {
            view.row_indices.get(self.cursor.0).copied()
        }
    }

    /// Returns the physical column index under the cursor (if any).
    pub fn current_phys_col(&self) -> Option<usize> {
        let view = self.view();
        if view.transposed {
            view.col_order.get(self.cursor.0).copied()
        } else {
            view.col_order.get(self.cursor.1).copied()
        }
    }

    /// Returns sorted inclusive visible row range `(r1, r2)` when in a visual selection mode.
    pub fn visual_row_range(&self) -> Option<(usize, usize)> {
        let (vis_rows, _) = self.visible_dims();
        if vis_rows == 0 {
            return None;
        }
        let max_row = vis_rows - 1;
        match self.mode {
            Mode::VisualBlock { anchor } => {
                let r1 = anchor.0.min(self.cursor.0).min(max_row);
                let r2 = anchor.0.max(self.cursor.0).min(max_row);
                Some((r1, r2))
            }
            Mode::VisualLine { anchor_row } => {
                let r1 = anchor_row.min(self.cursor.0).min(max_row);
                let r2 = anchor_row.max(self.cursor.0).min(max_row);
                Some((r1, r2))
            }
            _ => None,
        }
    }

    /// Returns sorted inclusive `(r1, r2, c1, c2)` when in `Mode::VisualBlock`.
    pub fn visual_block_bounds(&self) -> Option<(usize, usize, usize, usize)> {
        let (vis_rows, vis_cols) = self.visible_dims();
        if vis_rows == 0 || vis_cols == 0 {
            return None;
        }
        let Mode::VisualBlock { anchor } = self.mode else {
            return None;
        };
        let r1 = anchor.0.min(self.cursor.0).min(vis_rows - 1);
        let r2 = anchor.0.max(self.cursor.0).min(vis_rows - 1);
        let c1 = anchor.1.min(self.cursor.1).min(vis_cols - 1);
        let c2 = anchor.1.max(self.cursor.1).min(vis_cols - 1);
        Some((r1, r2, c1, c2))
    }

    /// Returns sorted inclusive visible column range `(c1, c2)` when in `Mode::VisualCol` or `Mode::VisualBlock`.
    pub fn visual_col_range(&self) -> Option<(usize, usize)> {
        let (_, vis_cols) = self.visible_dims();
        if vis_cols == 0 {
            return None;
        }
        let max_col = vis_cols - 1;
        match self.mode {
            Mode::VisualCol { anchor_col } => {
                let c1 = anchor_col.min(self.cursor.1).min(max_col);
                let c2 = anchor_col.max(self.cursor.1).min(max_col);
                Some((c1, c2))
            }
            Mode::VisualBlock { anchor } => {
                let c1 = anchor.1.min(self.cursor.1).min(max_col);
                let c2 = anchor.1.max(self.cursor.1).min(max_col);
                Some((c1, c2))
            }
            _ => None,
        }
    }

    pub(crate) fn current_visual_export_scope(&self) -> Option<ExportScope> {
        match self.mode {
            Mode::VisualBlock { .. } => self
                .visual_block_bounds()
                .map(|(r1, r2, c1, c2)| ExportScope::RectBlock { r1, r2, c1, c2 }),
            Mode::VisualLine { .. } => self
                .visual_row_range()
                .map(|(r1, r2)| ExportScope::RowRange(r1, r2)),
            Mode::VisualCol { .. } => {
                let (vis_rows, _) = self.visible_dims();
                self.visual_col_range()
                    .map(|(c1, c2)| ExportScope::RectBlock {
                        r1: 0,
                        r2: vis_rows.saturating_sub(1),
                        c1,
                        c2,
                    })
            }
            _ => None,
        }
    }

    /// Opens the `F` Filter floating modal with an optional draft expression.
    pub fn open_filter_modal(&mut self, initial_draft: Option<String>) {
        self.mode = Mode::FilterModal(FilterModalState::open(self, initial_draft));
    }

    /// Opens the `F` Filter floating modal pre-filled with `draft` directly in Insert mode.
    pub fn open_filter_modal_insert(&mut self, draft: String) {
        let mut fm = FilterModalState::open(self, Some(draft));
        fm.edit_mode = modals::FilterEditMode::Insert;
        if let Some(rule) = fm.rules.get(fm.cursor) {
            fm.text_cursor = rule.expr.len();
        }
        self.mode = Mode::FilterModal(fm);
    }

    /// Opens the `C` Cut/Reorder floating modal.
    pub fn open_cut_modal(&mut self) {
        self.mode = Mode::CutModal(CutModalState::open(self));
    }

    /// Opens the `C` Cut/Reorder floating modal with an optional draft `Spec:` expression.
    pub fn open_cut_modal_with_draft(&mut self, initial_draft: Option<String>) {
        self.mode = Mode::CutModal(CutModalState::open_with_draft(self, initial_draft));
    }

    /// Opens the `K` Summary drill-down floating modal for the active column under cursor.
    pub fn open_summary_modal(&mut self) {
        if let Some(summary) = SummaryModalState::open(self) {
            self.mode = Mode::SummaryModal(summary);
        } else {
            self.status_msg = Some("No column under cursor".to_string());
        }
    }

    /// Opens the Summary drill-down floating modal for a specific physical column (`:stat <col>`).
    pub fn open_summary_modal_for_col(&mut self, phys_col: usize) {
        self.clear_prefixes();
        let summary = SummaryModalState::open_for_phys_col(self, phys_col);
        self.mode = Mode::SummaryModal(summary);
    }

    /// Opens the `:group` aggregation & drill-down floating modal.
    pub fn open_group_modal(&mut self, group_col: usize, aggs: &[crate::summary::GroupAggSpec]) {
        self.clear_prefixes();
        self.mode = Mode::GroupModal(GroupModalState::open(self, group_col, aggs));
    }

    /// Opens the `F1` / `:help` cheat-sheet floating modal.
    pub fn open_help_modal(&mut self) {
        self.clear_prefixes();
        self.mode = Mode::Help(HelpState::default());
    }

    /// Opens the `gs` / `:sheet` interactive Excel worksheet picker modal.
    pub fn open_sheet_picker_modal(&mut self) {
        self.clear_prefixes();
        if let Some(ref meta) = self.excel_meta {
            self.mode = Mode::SheetPicker(SheetPickerState::open(
                meta.sheets.clone(),
                meta.active_index,
            ));
        } else {
            self.status_msg = Some("Not an Excel workbook".to_string());
        }
    }

    /// Reloads the active Excel workbook to the worksheet identified by `selector`,
    /// resetting `HistoryStack`, cursor, and scroll offsets.
    pub fn switch_excel_sheet(
        &mut self,
        selector: &crate::excel::SheetSelector,
    ) -> Result<(), String> {
        self.switch_excel_sheet_with_policy(selector, false)
    }

    pub(super) fn switch_excel_sheet_with_policy(
        &mut self,
        selector: &crate::excel::SheetSelector,
        discard_unsaved: bool,
    ) -> Result<(), String> {
        let Some(meta) = self.excel_meta.as_ref() else {
            return Err("Not an Excel workbook".to_string());
        };
        if !discard_unsaved && self.history.has_unsaved_export() {
            return Err("Unsaved view changes. Use :w <file> to export or :sheet! <name or index> to discard.".into());
        }
        let path = meta.path.clone();
        let has_header = meta.has_header;
        let (new_table, new_meta) =
            crate::excel::load_excel_sheet(&path, Some(selector), has_header)
                .map_err(|e| e.to_string())?;
        let initial_view = TableView::initial(&new_table);
        self.meta_banner_summary = if new_table.has_meta_lines() {
            crate::meta::format_meta_banner_summary(new_table.meta_lines(), new_table.bio_format())
        } else {
            String::new()
        };
        self.table = new_table;
        self.history = HistoryStack::new(initial_view, (0, 0));
        self.save_target = None;
        self.save_target_delimiter = None;
        self.cursor = (0, 0);
        self.scroll_offset = (0, 0);
        self.table_focus = TableFocus::Data;
        self.rendered_col_start.set(0);
        self.view_epoch = self.view_epoch.wrapping_add(1);
        self.last_search = None;
        self.last_substitute_pattern = None;
        self.last_table_edit = None;
        self.last_visual_scope = None;
        self.clear_prefixes();
        let sheet_name = new_meta.active_sheet_name().to_string();
        let idx1 = new_meta.active_index + 1;
        let total = new_meta.sheets.len();
        self.excel_meta = Some(new_meta);
        self.status_msg = Some(format!("Switched to sheet '{sheet_name}' ({idx1}/{total})"));
        Ok(())
    }

    /// Pops the most recently added active filter or drill-down layer strictly in LIFO order
    /// (undoable with `u`).
    pub fn pop_filter_or_drilldown(&mut self) -> bool {
        let Some(pos) = self.view().filter_rules.iter().rposition(|r| r.enabled) else {
            let has_fixed_prefix = self
                .view()
                .cli_prefix_ops
                .iter()
                .any(|op| !matches!(op, crate::ops::PipelineOp::Transpose));
            self.status_msg = Some(if has_fixed_prefix {
                "No editable filters to pop (fixed prefix steps still active; press u to undo)"
                    .to_string()
            } else {
                "At root view (use :q to quit)".to_string()
            });
            return false;
        };
        let last_is_drilldown = self.view().filter_rules[pos].is_drilldown;
        if last_is_drilldown
            && self.history.can_cleanly_pop_drilldown()
            && self.history.pop_drilldown_with_table(&mut self.table)
        {
            self.view_epoch = self.view_epoch.wrapping_add(1);
            self.cursor = self.history.current_cursor();
            self.clamp_cursor_and_scroll();
            self.status_msg = Some("Returned to parent view (u to undo)".to_string());
            return true;
        }
        let mut next_view = self.view().clone();
        let mut rules = next_view.filter_rules.clone();
        rules.remove(pos);
        match next_view.set_filter_rules_preserving_snapshots(&self.table, rules) {
            Ok(()) => {
                self.push_view(next_view);
                self.status_msg = Some("Popped filter layer (u to undo)".to_string());
                true
            }
            Err(err) => {
                self.status_msg = Some(err.to_string());
                false
            }
        }
    }

    /// Processes a single key event cleanly without requiring a TTY.
    pub fn handle_key(&mut self, key: KeyEvent) -> AppAction {
        if key.kind == KeyEventKind::Release {
            return AppAction::Continue;
        }

        if self.file_diff.is_some() {
            return self.handle_file_diff_key(key);
        }

        if key.modifiers.contains(KeyModifiers::CONTROL)
            && matches!(key.code, KeyCode::Char('c' | 'C'))
        {
            if key.kind != KeyEventKind::Press {
                return AppAction::Continue;
            }
            if matches!(self.mode, Mode::Substitute(_)) {
                if let Mode::Substitute(session) = std::mem::replace(&mut self.mode, Mode::Normal) {
                    session.restore_position(self);
                }
                self.status_msg = Some("Replacement cancelled".into());
                return AppAction::Continue;
            }
            if matches!(self.mode, Mode::Normal)
                && self.table_focus == TableFocus::Data
                && self.pending_key.is_none()
                && self.count_buf.is_empty()
            {
                let now = Instant::now();
                if self.last_interrupt.replace(now)
                    .is_some_and(|last| now.duration_since(last) <= Duration::from_millis(1_500))
                {
                    return AppAction::Quit;
                }
                self.status_msg = Some(if self.history.has_unsaved_export() {
                    "Press Ctrl+C again to discard view changes and quit".into()
                } else {
                    "Press Ctrl+C again to quit".into()
                });
            } else {
                if let Mode::Search(state) = &self.mode {
                    self.cursor = state.origin;
                    self.scroll_offset = state.origin_scroll;
                }
                self.mode = Mode::Normal;
                self.table_focus = TableFocus::Data;
                self.modal_list_rows.set(0);
                self.last_interrupt = None;
                self.status_msg = Some("Cancelled".into());
            }
            self.clear_prefixes();
            return AppAction::Continue;
        }
        self.last_interrupt = None;

        let jump_origin = self.jump_origin_for_key(key);
        let jump_epoch = self.view_epoch;
        let prev_mode = std::mem::discriminant(&self.mode);
        let action = match self.mode {
            Mode::Normal => self.handle_normal_key(key),
            Mode::VisualBlock { .. } | Mode::VisualLine { .. } | Mode::VisualCol { .. } => {
                self.handle_visual_key(key)
            }
            Mode::Search(_) => self.handle_search_key(key),
            Mode::Command(_) => self.handle_command_key(key),
            Mode::Substitute(_) => substitute::handle(self, key),
            Mode::RowDetail(_) => self.handle_row_detail_key(key),
            Mode::RowCompare(_) => self.handle_row_compare_key(key),
            Mode::MetaDetail(_) => self.handle_meta_detail_key(key),
            Mode::FilterModal(_) => modals::handle_filter_modal_key(self, key),
            Mode::CutModal(_) => modals::handle_cut_modal_key(self, key),
            Mode::RestoreColumns(_) => self.handle_restore_columns(key),
            Mode::SummaryModal(_) => modals::handle_summary_modal_key(self, key),
            Mode::GroupModal(_) => modals::handle_group_modal_key(self, key),
            Mode::ColJump(_) => modals::handle_col_jump_key(self, key),
            Mode::SheetPicker(_) => modals::handle_sheet_picker_key(self, key),
            Mode::Help(_) => self.handle_help_key(key),
        };
        if std::mem::discriminant(&self.mode) != prev_mode {
            self.modal_list_rows.set(0);
        }
        if self.view_epoch == jump_epoch && matches!(self.mode, Mode::Normal) {
            self.record_jump(jump_origin);
        }
        action
    }

    fn handle_meta_banner_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Char('d' | '.' | 'x' | '-') if no_ctrl_alt => {
                self.clear_prefixes();
                self.status_msg = Some("Move to the table to edit".into());
                Some(AppAction::Continue)
            }
            KeyCode::Enter | KeyCode::Char(' ') if no_ctrl_alt => {
                self.clear_prefixes();
                self.open_meta_detail();
                Some(AppAction::Continue)
            }
            KeyCode::Char('j') | KeyCode::Down if no_ctrl_alt => {
                self.clear_prefixes();
                self.table_focus = if self.has_focusable_header() {
                    TableFocus::Header
                } else {
                    TableFocus::Data
                };
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Esc | KeyCode::Char('q') if no_ctrl_alt => {
                self.clear_prefixes();
                self.table_focus = TableFocus::Data;
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('y' | 'Y') if no_ctrl_alt => {
                self.clear_prefixes();
                self.yank_file_meta_lines();
                Some(AppAction::Continue)
            }
            KeyCode::Char('k') | KeyCode::Up if no_ctrl_alt => {
                self.clear_prefixes();
                Some(AppAction::Continue)
            }
            _ => {
                self.table_focus = TableFocus::Data;
                None
            }
        }
    }

    fn handle_header_focus_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match key.code {
            KeyCode::Char(c @ '1'..='9') if no_ctrl_alt => {
                if self.count_buf.len() < 9 {
                    self.count_buf.push(c);
                }
                Some(AppAction::Continue)
            }
            KeyCode::Char('0') if no_ctrl_alt && !self.count_buf.is_empty() => {
                if self.count_buf.len() < 9 {
                    self.count_buf.push('0');
                }
                Some(AppAction::Continue)
            }
            KeyCode::Char('k') | KeyCode::Up if no_ctrl_alt => {
                let raw_count = self.take_count();
                self.clear_prefixes();
                if raw_count.is_none() && self.has_visible_meta_banner() {
                    self.table_focus = TableFocus::MetaBanner;
                }
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('j') | KeyCode::Down if no_ctrl_alt => {
                let raw_count = self.take_count();
                self.clear_prefixes();
                self.table_focus = TableFocus::Data;
                self.cursor.0 = raw_count.map_or(0, |n| n.saturating_sub(1));
                self.clamp_cursor_and_scroll();
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Esc if no_ctrl_alt => {
                if !self.count_buf.is_empty() || self.pending_key.is_some() {
                    self.clear_prefixes();
                } else {
                    self.table_focus = TableFocus::Data;
                    self.status_msg = None;
                }
                Some(AppAction::Continue)
            }
            KeyCode::Char('q') if no_ctrl_alt => {
                self.clear_prefixes();
                self.table_focus = TableFocus::Data;
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('h') | KeyCode::Left if no_ctrl_alt => {
                let count = self.take_count().unwrap_or(1);
                self.cursor.1 = self.cursor.1.saturating_sub(count);
                self.clamp_cursor_and_scroll();
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('l') | KeyCode::Right if no_ctrl_alt => {
                let count = self.take_count().unwrap_or(1);
                self.cursor.1 = self.cursor.1.saturating_add(count);
                self.clamp_cursor_and_scroll();
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('0') | KeyCode::Home if no_ctrl_alt => {
                self.count_buf.clear();
                self.cursor.1 = 0;
                self.clamp_cursor_and_scroll();
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('$') | KeyCode::End if no_ctrl_alt => {
                self.count_buf.clear();
                let (_, vis_cols) = self.visible_dims();
                self.cursor.1 = vis_cols.saturating_sub(1);
                self.clamp_cursor_and_scroll();
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('|') if no_ctrl_alt => {
                let count = self.take_count().unwrap_or(1);
                let (_, vis_cols) = self.visible_dims();
                if vis_cols > 0 {
                    self.cursor.1 = count.saturating_sub(1).min(vis_cols - 1);
                    self.clamp_cursor_and_scroll();
                }
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Enter | KeyCode::Char('K') if no_ctrl_alt => {
                self.clear_prefixes();
                self.open_summary_modal();
                if key.code == KeyCode::Enter && self.offers_row_roles()
                    && self.table.headers().is_some()
                    && let Mode::SummaryModal(ref mut summary) = self.mode
                {
                    summary.row_role_control = Some(row_roles::RowRoleControl::new(row_roles::RowRole::Header));
                }
                Some(AppAction::Continue)
            }
            KeyCode::Char('y' | 'Y') if no_ctrl_alt => {
                self.clear_prefixes();
                self.yank_current_col_header();
                Some(AppAction::Continue)
            }
            KeyCode::Char('s') if no_ctrl_alt => {
                self.clear_prefixes();
                self.toggle_smart_sort_cursor_col(false);
                Some(AppAction::Continue)
            }
            KeyCode::Char('S') if no_ctrl_alt => {
                self.clear_prefixes();
                self.toggle_smart_sort_cursor_col(true);
                Some(AppAction::Continue)
            }
            KeyCode::Char('-' | 'x') if no_ctrl_alt => {
                let count = self.take_count().unwrap_or(1);
                self.clear_prefixes();
                self.apply_table_edit(TableEdit::RemoveColumns(count), self.cursor.1);
                Some(AppAction::Continue)
            }
            KeyCode::Char('d' | '.') if no_ctrl_alt => {
                self.clear_prefixes();
                self.status_msg = Some("Move to a data row for dd or .".into());
                Some(AppAction::Continue)
            }
            KeyCode::Char('=' | 'F') if no_ctrl_alt => {
                self.clear_prefixes();
                self.table_focus = TableFocus::Data;
                if let Some(phys) = self.current_phys_col()
                    && let Some(col_ref) =
                        format_col_expr_ref(phys, &self.table, &self.view().col_order)
                {
                    self.open_filter_modal_insert(format!("{col_ref} "));
                } else {
                    self.open_filter_modal(None);
                }
                Some(AppAction::Continue)
            }
            KeyCode::Char('u') if no_ctrl_alt => {
                self.traverse_history(false);
                Some(AppAction::Continue)
            }
            KeyCode::Char('U') if no_ctrl_alt => {
                self.traverse_history(true);
                Some(AppAction::Continue)
            }
            KeyCode::Char('r' | 'R') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.traverse_history(true);
                Some(AppAction::Continue)
            }
            _ => {
                self.table_focus = TableFocus::Data;
                None
            }
        }
    }

    fn traverse_history(&mut self, redo: bool) {
        self.clear_prefixes();
        let label = if redo { self.history.redo_label().unwrap_or("change") } else {
            self.history.current_label()
        }.to_owned();
        let old_layout = self.table.row_layout();
        let visual = self.last_visual_export_scope().map(|scope| (scope, self.view().clone()));
        let old_storage = self.table.row_storage();
        let restored = if redo { self.history.redo(&mut self.table) } else {
            self.history.undo(&mut self.table)
        };
        if restored {
            if old_layout != self.table.row_layout() || old_storage != self.table.row_storage() {
                self.refresh_file_metadata();
                self.table_focus = TableFocus::Data;
            }
            let visual = visual.and_then(|(scope, view)| {
                (old_layout == self.table.row_layout()
                    && old_storage == self.table.row_storage()
                    && self.same_visible_mapping(&view)).then_some(scope)
            });
            self.advance_edit_epoch(visual);
            self.cursor = self.history.current_cursor();
            self.clamp_cursor_and_scroll();
            let (step, total) = self.history.step_position();
            let action = if redo { "Redone" } else { "Undone" };
            let hint = if redo { "u to undo" } else { "Ctrl+r to redo" };
            self.status_msg = Some(format!("{action}: {label} [step {step}/{total}] ({hint})"));
        } else {
            let end = if redo { "newest" } else { "oldest" };
            self.status_msg = Some(format!("Already at {end} change"));
        }
    }

    fn handle_normal_key(&mut self, key: KeyEvent) -> AppAction {
        if key.code == KeyCode::F(2) && key.modifiers.is_empty() {
            self.clear_prefixes();
            if key.kind == KeyEventKind::Press {
                match editor::check_buffer(self) {
                    Ok(()) => return AppAction::EditInVim { scope: VimScope::View, line: None },
                    Err(err) => self.status_msg = Some(err),
                }
            }
            return AppAction::Continue;
        }
        if let Some(pending) = self.pending_key.take() {
            self.table_focus = TableFocus::Data;
            return self.handle_pending_key(pending, key);
        }
        if let Some(forward) = jump_list::history_direction(key) {
            self.go_to_jump(forward);
            return AppAction::Continue;
        }

        match self.table_focus {
            TableFocus::MetaBanner => {
                if let Some(action) = self.handle_meta_banner_key(key) {
                    return action;
                }
            }
            TableFocus::Header => {
                if let Some(action) = self.handle_header_focus_key(key) {
                    return action;
                }
            }
            TableFocus::Data => {}
        }

        if let Some(action) = self.try_handle_motion_key(key) {
            return action;
        }

        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let ctrl_only = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT);

        match key.code {
            KeyCode::Char('r' | 'R') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.traverse_history(true);
            }
            KeyCode::Char('U') if no_ctrl_alt => {
                self.traverse_history(true);
            }
            KeyCode::Char('u') if no_ctrl_alt => {
                self.traverse_history(false);
            }
            KeyCode::Char('v' | 'V') if ctrl_only => {
                self.clear_prefixes();
                self.status_msg = None;
                self.mode = Mode::VisualCol {
                    anchor_col: self.cursor.1,
                };
            }
            KeyCode::Char('v') if no_ctrl_alt => {
                self.clear_prefixes();
                self.status_msg = None;
                self.mode = Mode::VisualBlock {
                    anchor: self.cursor,
                };
            }
            KeyCode::Char('V') if no_ctrl_alt => {
                self.clear_prefixes();
                self.status_msg = None;
                self.mode = Mode::VisualLine {
                    anchor_row: self.cursor.0,
                };
            }
            KeyCode::Char('-' | 'x') if no_ctrl_alt => {
                let count = self.take_count().unwrap_or(1);
                self.clear_prefixes();
                self.apply_table_edit(TableEdit::RemoveColumns(count), self.cursor.1);
            }
            KeyCode::Char('.') if no_ctrl_alt => {
                self.repeat_last_table_edit();
            }
            KeyCode::Char(' ') if no_ctrl_alt => {
                self.clear_prefixes();
                self.toggle_current_row_bookmark();
            }
            KeyCode::Enter if no_ctrl_alt => {
                self.clear_prefixes();
                self.open_row_detail();
            }
            KeyCode::Char('q') if no_ctrl_alt => {
                self.clear_prefixes();
                self.pop_filter_or_drilldown();
            }
            KeyCode::F(1) => {
                self.open_help_modal();
            }
            KeyCode::Char('/') if no_ctrl_alt => {
                self.clear_prefixes();
                self.enter_search(true, SearchScope::AllVisibleCols);
            }
            KeyCode::Char('?') if no_ctrl_alt => {
                self.clear_prefixes();
                self.enter_search(false, SearchScope::AllVisibleCols);
            }
            KeyCode::Char('*') if no_ctrl_alt => {
                self.clear_prefixes();
                self.search_current_cell(true);
            }
            KeyCode::Char('#') if no_ctrl_alt => {
                self.clear_prefixes();
                self.search_current_cell(false);
            }
            KeyCode::Char('n') if no_ctrl_alt => {
                self.clear_prefixes();
                self.repeat_last_search(false);
            }
            KeyCode::Char('N') if no_ctrl_alt => {
                self.clear_prefixes();
                self.repeat_last_search(true);
            }
            KeyCode::Char(':') if no_ctrl_alt => {
                self.clear_prefixes();
                self.ex_live_caches.borrow_mut().clear_io_caches();
                self.mode = Mode::Command(CommandState::default());
            }
            KeyCode::Char('F') if no_ctrl_alt => {
                self.clear_prefixes();
                self.open_filter_modal(None);
            }
            KeyCode::Char('C') if no_ctrl_alt => {
                self.clear_prefixes();
                self.open_cut_modal();
            }
            KeyCode::Char('K') if no_ctrl_alt => {
                self.clear_prefixes();
                self.open_summary_modal();
            }
            KeyCode::Char('+') if no_ctrl_alt => {
                self.clear_prefixes();
                self.clear_current_column_filters();
            }
            KeyCode::Char('_') if no_ctrl_alt => {
                self.clear_prefixes();
                self.open_hidden_columns();
            }
            KeyCode::Char('=') if no_ctrl_alt => {
                self.clear_prefixes();
                self.apply_cursor_eq_filter(false);
            }
            KeyCode::Char('!') if no_ctrl_alt => {
                self.clear_prefixes();
                self.apply_cursor_eq_filter(true);
            }
            KeyCode::Char('>') if no_ctrl_alt => {
                self.clear_prefixes();
                self.open_cursor_cmp_filter(">=");
            }
            KeyCode::Char('<') if no_ctrl_alt => {
                self.clear_prefixes();
                self.open_cursor_cmp_filter("<=");
            }
            KeyCode::Char('Z') if no_ctrl_alt => {
                self.clear_prefixes();
                self.pending_key = Some('Z');
            }
            KeyCode::Char('s') if no_ctrl_alt => {
                self.clear_prefixes();
                self.toggle_smart_sort_cursor_col(false);
            }
            KeyCode::Char('S') if no_ctrl_alt => {
                self.clear_prefixes();
                self.toggle_smart_sort_cursor_col(true);
            }
            KeyCode::Char('y') if no_ctrl_alt => {
                self.clear_prefixes();
                self.yank_current_cell();
            }
            KeyCode::Char('Y') if no_ctrl_alt => {
                self.clear_prefixes();
                self.yank_current_row();
            }
            KeyCode::Char(prefix @ ('[' | ']')) if no_ctrl_alt => {
                self.pending_key = Some(prefix);
            }
            KeyCode::Char('d') if no_ctrl_alt => {
                self.pending_key = Some('d');
            }
            KeyCode::Esc => {
                if !self.count_buf.is_empty() || self.pending_key.is_some() {
                    self.clear_prefixes();
                } else if self.clear_search_highlight() {
                    self.status_msg = None;
                } else {
                    self.pop_filter_or_drilldown();
                }
            }
            _ => {
                self.clear_prefixes();
            }
        }

        AppAction::Continue
    }

    fn handle_visual_key(&mut self, key: KeyEvent) -> AppAction {
        if key.code == KeyCode::F(2) && key.modifiers.is_empty() {
            self.clear_prefixes();
            if key.kind == KeyEventKind::Press {
                match editor::check_buffer(self).and_then(|()| {
                    self.current_visual_export_scope().ok_or_else(|| "Select cells to edit".into())
                }) {
                    Ok(scope) => return AppAction::EditInVim {
                        scope: VimScope::Selection(scope),
                        line: None,
                    },
                    Err(err) => self.status_msg = Some(format!("Cannot edit Vim selection: {err}")),
                }
            }
            return AppAction::Continue;
        }
        if let Some(pending) = self.pending_key.take() {
            return self.handle_pending_key(pending, key);
        }

        if let Some(action) = self.try_handle_motion_key(key) {
            return action;
        }

        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let ctrl_only = key.modifiers.contains(KeyModifiers::CONTROL)
            && !key.modifiers.contains(KeyModifiers::ALT);

        match key.code {
            KeyCode::Esc if no_ctrl_alt && !self.count_buf.is_empty() => {
                self.count_buf.clear();
            }
            KeyCode::Esc | KeyCode::Char('q') if no_ctrl_alt => {
                self.clear_prefixes();
                self.save_last_visual_scope();
                self.mode = Mode::Normal;
            }
            KeyCode::Char('v' | 'V') if ctrl_only => {
                self.clear_prefixes();
                self.mode = match self.mode {
                    Mode::VisualCol { .. } => {
                        self.save_last_visual_scope();
                        Mode::Normal
                    }
                    Mode::VisualBlock { anchor } => Mode::VisualCol {
                        anchor_col: anchor.1,
                    },
                    Mode::VisualLine { .. } => Mode::VisualCol {
                        anchor_col: self.cursor.1,
                    },
                    _ => Mode::Normal,
                };
            }
            KeyCode::Char('v') if no_ctrl_alt => {
                self.clear_prefixes();
                self.mode = match self.mode {
                    Mode::VisualBlock { .. } => {
                        self.save_last_visual_scope();
                        Mode::Normal
                    }
                    Mode::VisualLine { anchor_row } => Mode::VisualBlock {
                        anchor: (anchor_row, self.cursor.1),
                    },
                    Mode::VisualCol { anchor_col } => Mode::VisualBlock {
                        anchor: (self.cursor.0, anchor_col),
                    },
                    _ => Mode::Normal,
                };
            }
            KeyCode::Char('V') if no_ctrl_alt => {
                self.clear_prefixes();
                self.mode = match self.mode {
                    Mode::VisualLine { .. } => {
                        self.save_last_visual_scope();
                        Mode::Normal
                    }
                    Mode::VisualBlock { anchor } => Mode::VisualLine {
                        anchor_row: anchor.0,
                    },
                    Mode::VisualCol { .. } => Mode::VisualLine {
                        anchor_row: self.cursor.0,
                    },
                    _ => Mode::Normal,
                };
            }
            KeyCode::Char(c @ ('d' | 'x' | '-')) if no_ctrl_alt => {
                self.remove_visual_selection(c);
            }
            KeyCode::Char(' ') if no_ctrl_alt => {
                self.clear_prefixes();
                self.save_last_visual_scope();
                self.toggle_visual_bookmarks();
                self.mode = Mode::Normal;
            }
            KeyCode::Char('y') if no_ctrl_alt => {
                self.clear_prefixes();
                self.save_last_visual_scope();
                self.yank_visual_selection(false);
                self.mode = Mode::Normal;
            }
            KeyCode::Char('Y') if no_ctrl_alt => {
                self.clear_prefixes();
                self.save_last_visual_scope();
                self.yank_visual_selection(true);
                self.mode = Mode::Normal;
            }
            KeyCode::Char('o') if no_ctrl_alt && matches!(self.mode, Mode::VisualCol { .. }) => {
                self.clear_prefixes();
                self.save_last_visual_scope();
                self.keep_only_visual_cols();
                self.mode = Mode::Normal;
            }
            KeyCode::Enter if no_ctrl_alt => {
                self.clear_prefixes();
                self.save_last_visual_scope();
                if matches!(self.mode, Mode::VisualLine { .. }) {
                    if self.view().transposed {
                        self.mode = Mode::Normal;
                        self.open_row_detail();
                    } else if let Some((r1, r2)) = self.visual_row_range() {
                        let selected: Vec<(usize, u32)> = (r1..=r2)
                            .filter_map(|vis_idx| {
                                self.view()
                                    .row_indices
                                    .get(vis_idx)
                                    .copied()
                                    .map(|phys| (vis_idx, phys))
                            })
                            .take(6)
                            .collect();
                        if selected.len() >= 2 {
                            self.open_row_compare_for(selected);
                        } else {
                            self.mode = Mode::Normal;
                            self.open_row_detail();
                        }
                    } else {
                        self.mode = Mode::Normal;
                    }
                } else {
                    self.mode = Mode::Normal;
                    self.open_row_detail();
                }
            }
            KeyCode::Char(':') if no_ctrl_alt => {
                self.clear_prefixes();
                self.ex_live_caches.borrow_mut().clear_io_caches();
                self.save_last_visual_scope();
                let prefix = "'<,'>".to_string();
                let len = prefix.len();
                self.mode = Mode::Command(CommandState {
                    input: prefix,
                    cursor: len,
                    ..CommandState::default()
                });
            }
            _ => {
                self.clear_prefixes();
            }
        }

        AppAction::Continue
    }

    fn handle_pending_key(&mut self, pending: char, key: KeyEvent) -> AppAction {
        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        match (pending, key.code) {
            ('g', KeyCode::Char('g')) if no_ctrl_alt => {
                let count = self.take_count();
                let (vis_rows, _) = self.visible_dims();
                if vis_rows > 0 {
                    let target = count.map_or(0, |n| n.saturating_sub(1)).min(vis_rows - 1);
                    self.cursor.0 = target;
                    self.clamp_cursor_and_scroll();
                }
                self.status_msg = None;
            }
            ('g', KeyCode::Enter) if no_ctrl_alt && self.comparison_member
                && matches!(self.mode, Mode::Normal) && self.table_focus == TableFocus::Data =>
            {
                self.clear_prefixes();
                self.open_row_detail();
            }
            ('g', KeyCode::Char('c')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.count_buf.clear();
                self.open_col_jump_modal();
            }
            ('g', KeyCode::Char('s')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.count_buf.clear();
                self.open_sheet_picker_modal();
            }
            ('g', KeyCode::Char('/')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.count_buf.clear();
                self.enter_search(true, SearchScope::WholeRow);
            }
            ('g', KeyCode::Char('?')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.count_buf.clear();
                self.enter_search(false, SearchScope::WholeRow);
            }
            ('g', KeyCode::Char('=')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.count_buf.clear();
                self.apply_last_search_filter(false);
            }
            ('g', KeyCode::Char('!')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.count_buf.clear();
                self.apply_last_search_filter(true);
            }
            ('g', KeyCode::Char('F' | 'f')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.count_buf.clear();
                self.escalate_last_search_to_filter();
            }
            ('z', KeyCode::Char('z')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.count_buf.clear();
                self.scroll_cursor_vertical(VerticalAlign::Center);
                self.status_msg = None;
            }
            ('z', KeyCode::Char('t')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.count_buf.clear();
                self.scroll_cursor_vertical(VerticalAlign::Top);
                self.status_msg = None;
            }
            ('z', KeyCode::Char('b')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.count_buf.clear();
                self.scroll_cursor_vertical(VerticalAlign::Bottom);
                self.status_msg = None;
            }
            (']', KeyCode::Char('m')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.count_buf.clear();
                self.jump_bookmark(true);
            }
            ('[', KeyCode::Char('m')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.count_buf.clear();
                self.jump_bookmark(false);
            }
            ('d', KeyCode::Char('d')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                let count = self.take_count().unwrap_or(1);
                self.apply_table_edit(TableEdit::RemoveRows(count), self.cursor.0);
            }
            ('Z', KeyCode::Char('Q')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.count_buf.clear();
                return AppAction::Quit;
            }
            ('Z', KeyCode::Char('Z')) if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.count_buf.clear();
                if let Some(target) = self.save_target.clone() {
                    match ex::write_target_with_policy(
                        self,
                        &target,
                        ExportScope::AllVisible,
                        false,
                        "wq",
                        None,
                    ) {
                        Ok(msg) => {
                            self.status_msg = Some(msg);
                            return AppAction::Quit;
                        }
                        Err(err) => {
                            self.status_msg = Some(err);
                        }
                    }
                } else {
                    if !self.history.has_unsaved_export() {
                        return AppAction::Quit;
                    }
                    self.status_msg = Some(
                        "Unsaved changes: refusing to overwrite source — use :saveas <file>, :w! to overwrite, or ZQ to quit"
                            .to_string(),
                    );
                }
            }
            _ => {
                self.count_buf.clear();
            }
        }
        AppAction::Continue
    }

    /// Handles count prefixes and pure-Vim motions shared across Normal and Visual modes.
    fn try_handle_motion_key(&mut self, key: KeyEvent) -> Option<AppAction> {
        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        match key.code {
            KeyCode::Char(c @ '1'..='9') if no_ctrl_alt => {
                if self.count_buf.len() < 9 {
                    self.count_buf.push(c);
                }
                Some(AppAction::Continue)
            }
            KeyCode::Char('0') if no_ctrl_alt && !self.count_buf.is_empty() => {
                if self.count_buf.len() < 9 {
                    self.count_buf.push('0');
                }
                Some(AppAction::Continue)
            }
            KeyCode::Char('g') if no_ctrl_alt => {
                self.pending_key = Some('g');
                Some(AppAction::Continue)
            }
            KeyCode::Char('z') if no_ctrl_alt && matches!(self.mode, Mode::Normal) => {
                self.pending_key = Some('z');
                Some(AppAction::Continue)
            }
            KeyCode::Char('h') | KeyCode::Left if no_ctrl_alt => {
                let count = self.take_count().unwrap_or(1);
                self.cursor.1 = self.cursor.1.saturating_sub(count);
                self.clamp_cursor_and_scroll();
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('l') | KeyCode::Right if no_ctrl_alt => {
                let count = self.take_count().unwrap_or(1);
                self.cursor.1 = self.cursor.1.saturating_add(count);
                self.clamp_cursor_and_scroll();
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('k') | KeyCode::Up if no_ctrl_alt => {
                let raw_count = self.take_count();
                if matches!(self.mode, Mode::Normal)
                    && raw_count.is_none()
                    && self.cursor.0 == 0
                    && self.scroll_offset.0 == 0
                {
                    let focus = if self.has_focusable_header() {
                        Some(TableFocus::Header)
                    } else if self.has_visible_meta_banner() {
                        Some(TableFocus::MetaBanner)
                    } else {
                        None
                    };
                    if let Some(focus) = focus {
                        self.table_focus = focus;
                        self.status_msg = None;
                        return Some(AppAction::Continue);
                    }
                }
                let count = raw_count.unwrap_or(1);
                self.cursor.0 = self.cursor.0.saturating_sub(count);
                self.clamp_cursor_and_scroll();
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('j') | KeyCode::Down if no_ctrl_alt => {
                let count = self.take_count().unwrap_or(1);
                self.cursor.0 = self.cursor.0.saturating_add(count);
                self.clamp_cursor_and_scroll();
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('0') | KeyCode::Home if no_ctrl_alt => {
                self.count_buf.clear();
                self.cursor.1 = 0;
                self.clamp_cursor_and_scroll();
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('|') if no_ctrl_alt => {
                let count = self.take_count().unwrap_or(1);
                let (_, vis_cols) = self.visible_dims();
                if vis_cols > 0 {
                    self.cursor.1 = count.saturating_sub(1).min(vis_cols - 1);
                    self.clamp_cursor_and_scroll();
                }
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('^') if no_ctrl_alt => {
                self.count_buf.clear();
                self.move_to_first_non_na_col();
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('$') | KeyCode::End if no_ctrl_alt => {
                self.count_buf.clear();
                let (_, vis_cols) = self.visible_dims();
                self.cursor.1 = vis_cols.saturating_sub(1);
                self.clamp_cursor_and_scroll();
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('G') if no_ctrl_alt => {
                let count = self.take_count();
                let (vis_rows, _) = self.visible_dims();
                if vis_rows > 0 {
                    let max_row = vis_rows - 1;
                    self.cursor.0 = count.map_or(max_row, |n| n.saturating_sub(1).min(max_row));
                    self.clamp_cursor_and_scroll();
                }
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('w' | 'e') if no_ctrl_alt => {
                let count = self.take_count().unwrap_or(1);
                self.move_word_forward(count);
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('b') if no_ctrl_alt => {
                let count = self.take_count().unwrap_or(1);
                self.move_word_backward(count);
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('d' | 'D') if ctrl => {
                let count = self.take_count().unwrap_or(1);
                let step = (self.viewport_rows / 2).max(1).saturating_mul(count);
                self.page_down(step);
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                let count = self.take_count().unwrap_or(1);
                let step = (self.viewport_rows / 2).max(1).saturating_mul(count);
                self.page_up(step);
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('f' | 'F') | KeyCode::PageDown if ctrl || key.code == KeyCode::PageDown => {
                let count = self.take_count().unwrap_or(1);
                let step = self.viewport_rows.max(1).saturating_mul(count);
                self.page_down(step);
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('b' | 'B') | KeyCode::PageUp if ctrl || key.code == KeyCode::PageUp => {
                let count = self.take_count().unwrap_or(1);
                let step = self.viewport_rows.max(1).saturating_mul(count);
                self.page_up(step);
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('H') if no_ctrl_alt => {
                let count = self.take_count().unwrap_or(1);
                if let Some((top, bottom)) = self.viewport_row_bounds() {
                    self.cursor.0 = top.saturating_add(count.saturating_sub(1)).min(bottom);
                    self.clamp_cursor_and_scroll();
                }
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('M') if no_ctrl_alt => {
                self.count_buf.clear();
                if let Some((top, bottom)) = self.viewport_row_bounds() {
                    self.cursor.0 = top + (bottom - top) / 2;
                    self.clamp_cursor_and_scroll();
                }
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            KeyCode::Char('L') if no_ctrl_alt => {
                let count = self.take_count().unwrap_or(1);
                if let Some((top, bottom)) = self.viewport_row_bounds() {
                    self.cursor.0 = bottom.saturating_sub(count.saturating_sub(1)).max(top);
                    self.clamp_cursor_and_scroll();
                }
                self.status_msg = None;
                Some(AppAction::Continue)
            }
            _ => None,
        }
    }

    fn viewport_row_bounds(&self) -> Option<(usize, usize)> {
        let (vis_rows, _) = self.visible_dims();
        if vis_rows == 0 {
            return None;
        }
        let max_row = vis_rows - 1;
        let top = self.scroll_offset.0.min(max_row);
        let bottom = top
            .saturating_add(self.viewport_rows.saturating_sub(1))
            .min(max_row);
        Some((top, bottom))
    }

    fn handle_search_key(&mut self, key: KeyEvent) -> AppAction {
        let Mode::Search(mut state) = std::mem::replace(&mut self.mode, Mode::Normal) else {
            return AppAction::Continue;
        };
        if self.handle_search_focus(&mut state, key) {
            self.mode = Mode::Search(state);
            return AppAction::Continue;
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && matches!(key.code, KeyCode::Char('f' | 'F')) {
            self.cursor = state.origin;
            self.scroll_offset = state.origin_scroll;
            if state.query.is_empty() {
                self.open_filter_modal(None);
            } else {
                let col_ref = self.resolve_search_col_ref(state.scope, None);
                let draft = state.options.filter_expr(&state.query, &col_ref, false, false);
                self.open_filter_modal_insert(draft);
            }
            return AppAction::Continue;
        }
        if ctrl && matches!(key.code, KeyCode::Char('s' | 'S' | 'x' | 'X')) {
            if state.query.is_empty() {
                self.mode = Mode::Search(state);
                return AppAction::Continue;
            }
            self.cursor = state.origin;
            self.scroll_offset = state.origin_scroll;
            let exclude = matches!(key.code, KeyCode::Char('x' | 'X'));
            self.record_search_history(&state.query);
            let col_ref = self.resolve_search_col_ref(state.scope, None);
            let expr = state.options.filter_expr(&state.query, &col_ref, false, exclude);
            match self.apply_filter_expr(expr.clone()) {
                Ok(()) => {
                    if let Some(ref mut ls) = self.last_search {
                        ls.highlight_active = false;
                    }
                    let verb = if exclude { "Excluded" } else { "Filtered" };
                    self.status_msg = Some(format!(
                        "{verb}: {expr} ({} rows, Esc/q to pop)",
                        self.view().row_indices.len()
                    ));
                }
                Err(err) => {
                    self.status_msg = Some(err);
                }
            }
            return AppAction::Continue;
        }

        match key.code {
            KeyCode::Char('r' | 'R') if key.modifiers.contains(KeyModifiers::ALT) => {
                state.options.literal = !state.options.literal;
                self.update_search_preview(&mut state);
                self.mode = Mode::Search(state);
            }
            KeyCode::Char('c' | 'C') if key.modifiers.contains(KeyModifiers::ALT) => {
                state.options.case = match state.options.case {
                    SearchCase::Smart => SearchCase::Sensitive,
                    SearchCase::Sensitive => SearchCase::Insensitive,
                    SearchCase::Insensitive => SearchCase::Smart,
                };
                self.update_search_preview(&mut state);
                self.mode = Mode::Search(state);
            }
            KeyCode::Esc => {
                self.cursor = state.origin;
                self.scroll_offset = state.origin_scroll;
            }
            KeyCode::Left => {
                state.cursor = prev_char_boundary(&state.query, state.cursor);
                self.mode = Mode::Search(state);
            }
            KeyCode::Right => {
                state.cursor = next_char_boundary(&state.query, state.cursor);
                self.mode = Mode::Search(state);
            }
            KeyCode::Home => {
                state.cursor = 0;
                self.mode = Mode::Search(state);
            }
            KeyCode::End => {
                state.cursor = state.query.len();
                self.mode = Mode::Search(state);
            }
            KeyCode::Char('a' | 'A') if ctrl => {
                state.cursor = 0;
                self.mode = Mode::Search(state);
            }
            KeyCode::Char('e' | 'E') if ctrl => {
                state.cursor = state.query.len();
                self.mode = Mode::Search(state);
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                if state.cursor > 0 {
                    let cur = state.cursor.min(state.query.len());
                    state.query.drain(..cur);
                    state.cursor = 0;
                    self.update_search_preview(&mut state);
                }
                self.mode = Mode::Search(state);
            }
            _ if is_delete_prev_word_key(key) => {
                if state.cursor > 0 {
                    let cur = state.cursor.min(state.query.len());
                    let start = prev_word_boundary(&state.query, cur);
                    state.query.drain(start..cur);
                    state.cursor = start;
                    self.update_search_preview(&mut state);
                }
                self.mode = Mode::Search(state);
            }
            KeyCode::Backspace => {
                if state.cursor > 0 {
                    let cur = state.cursor.min(state.query.len());
                    let prev = prev_char_boundary(&state.query, cur);
                    state.query.drain(prev..cur);
                    state.cursor = prev;
                    self.update_search_preview(&mut state);
                }
                self.mode = Mode::Search(state);
            }
            KeyCode::Delete => {
                let cur = state.cursor.min(state.query.len());
                if cur < state.query.len() {
                    let next = next_char_boundary(&state.query, cur);
                    state.query.drain(cur..next);
                    self.update_search_preview(&mut state);
                }
                self.mode = Mode::Search(state);
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                let cur = state.cursor.min(state.query.len());
                state.query.insert(cur, c);
                state.cursor = cur + c.len_utf8();
                self.update_search_preview(&mut state);
                self.mode = Mode::Search(state);
            }
            KeyCode::Enter => {
                let preview_cursor = self.cursor;
                self.cursor = state.origin;
                self.scroll_offset = state.origin_scroll;
                if !state.query.is_empty() {
                    self.record_search_history(&state.query);
                    let phys_col = if state.scope == SearchScope::CurrentCol {
                        self.current_phys_col()
                    } else {
                        None
                    };
                    let last = LastSearch {
                        query: state.query,
                        forward: state.forward,
                        scope: state.scope,
                        exact_cell: false,
                        phys_col,
                        highlight_active: true,
                        options: state.options,
                    };
                    let preview = state.preview.filter(|p| p.view_epoch == self.view_epoch);
                    if let Some(preview) = preview {
                        let hit = preview.hit.map(|(row, col)| (row, self.search_display_col(&last, col)));
                        self.commit_search_hit(&last, last.forward, hit);
                    } else {
                        self.execute_search(&last, last.forward);
                    }
                    self.search_position = (preview.is_some() && state.match_rank > 0 && self.cursor == preview_cursor)
                        .then_some(SearchPosition {
                            view_epoch: self.view_epoch,
                            cursor: self.cursor,
                            rank: state.match_rank,
                            total: state.match_count,
                        });
                    self.last_search = Some(last);
                    self.last_substitute_pattern = None;
                }
            }
            _ => {
                self.mode = Mode::Search(state);
            }
        }

        AppAction::Continue
    }

    fn handle_command_key(&mut self, key: KeyEvent) -> AppAction {
        let Mode::Command(mut cmd) = std::mem::replace(&mut self.mode, Mode::Normal) else {
            return AppAction::Continue;
        };

        if cmd.history_search {
            return self.handle_command_history_search_key(cmd, key);
        }

        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let alt = key.modifiers.contains(KeyModifiers::ALT);

        if key.code == KeyCode::Char('f') && ctrl {
            if ex::should_open_cut_modal(&cmd.input) {
                let initial_draft = ex::extract_cut_draft(&cmd.input);
                self.open_cut_modal_with_draft(initial_draft);
            } else {
                let initial_draft = ex::extract_filter_draft(&cmd.input);
                self.open_filter_modal(initial_draft);
            }
            return AppAction::Continue;
        }

        // Ctrl+r enters interactive reverse history search (preserving current draft for Esc).
        if matches!(key.code, KeyCode::Char('r' | 'R')) && ctrl {
            cmd.clear_arg_complete();
            cmd.clear_history_nav();
            cmd.saved_before_history_search = Some((cmd.input.clone(), cmd.cursor));
            cmd.history_search = true;
            cmd.history_query.clear();
            cmd.history_query_cursor = 0;
            cmd.history_selected = 0;
            self.mode = Mode::Command(cmd);
            return AppAction::Continue;
        }

        // Ctrl+p / Ctrl+n: prefix-filtered command history navigation (zero conflict with ↑/↓ palette).
        if matches!(key.code, KeyCode::Char('p' | 'P')) && ctrl {
            self.step_command_history_nav(&mut cmd, true);
            self.mode = Mode::Command(cmd);
            return AppAction::Continue;
        }
        if matches!(key.code, KeyCode::Char('n' | 'N')) && ctrl {
            self.step_command_history_nav(&mut cmd, false);
            self.mode = Mode::Command(cmd);
            return AppAction::Continue;
        }

        // Alt+Right / Alt+f: word-wise accept of Fish-style ghost suggestion at end of line.
        if alt
            && !ctrl
            && matches!(key.code, KeyCode::Right | KeyCode::Char('f' | 'F'))
            && cmd.cursor == cmd.input.len()
        {
            if let Some(ghost) = ex::compute_ghost_suggestion_for_app(self, &cmd) {
                cmd.input = ex::accept_ghost_next_word(&ghost.full, &ghost.suffix);
                cmd.cursor = cmd.input.len();
                cmd.selected = 0;
                cmd.palette_navigated = false;
                cmd.last_error = None;
                cmd.clear_arg_complete();
                cmd.clear_history_nav();
            }
            self.mode = Mode::Command(cmd);
            return AppAction::Continue;
        }

        let recent_count = if cmd.input.is_empty() {
            self.recent_command_history(RECENT_PALETTE_MAX).len()
        } else {
            0
        };

        match key.code {
            KeyCode::Esc => {
                // Stay in Normal
            }
            KeyCode::Enter => {
                // If user navigated to a Recent history entry in the empty palette, fill it into
                // the command line first (never immediately execute — user presses Enter again to run).
                if recent_count > 0 && cmd.palette_navigated && cmd.selected < recent_count {
                    let chosen = self.recent_command_history(RECENT_PALETTE_MAX)[cmd.selected]
                        .to_string();
                    cmd.input = chosen;
                    cmd.cursor = cmd.input.len();
                    cmd.selected = 0;
                    cmd.palette_navigated = false;
                    cmd.last_error = None;
                    cmd.clear_arg_complete();
                    cmd.clear_history_nav();
                    self.mode = Mode::Command(cmd);
                    return AppAction::Continue;
                }

                // If user explicitly navigated the live Argument Drawer with ↑/↓, insert that candidate
                // into the command bar (Enter once more executes).
                if cmd.palette_navigated
                    && let Some(arg_pal) = ex::build_ex_arg_palette(self, &cmd.input, cmd.cursor)
                    && !arg_pal.candidates.is_empty()
                {
                    let idx = cmd.selected.min(arg_pal.candidates.len() - 1);
                    cmd.input = arg_pal.candidates[idx].full_input.clone();
                    cmd.cursor = arg_pal.candidates[idx].cursor_pos;
                    cmd.selected = 0;
                    cmd.palette_navigated = false;
                    cmd.last_error = None;
                    cmd.clear_arg_complete();
                    cmd.clear_history_nav();
                    self.mode = Mode::Command(cmd);
                    return AppAction::Continue;
                }

                let hits = ex::match_commands_for_input(&cmd.input);
                let (range_prefix, after_range) = ex::split_input_range_prefix(&cmd.input);
                let is_unique_strict_prefix = !after_range.is_empty()
                    && !after_range.contains(char::is_whitespace)
                    && !after_range.chars().all(|c| c.is_ascii_digit())
                    && hits.len() == 1
                    && hits[0].name != after_range
                    && !hits[0].aliases.contains(&after_range)
                    && hits[0]
                        .name
                        .to_lowercase()
                        .starts_with(&after_range.to_lowercase());
                if !hits.is_empty() && (cmd.palette_navigated || is_unique_strict_prefix) {
                    let hit_idx = if cmd.palette_navigated {
                        cmd.selected.saturating_sub(recent_count).min(hits.len() - 1)
                    } else {
                        0
                    };
                    let chosen = hits[hit_idx];
                    if ex::is_zero_arg_command(chosen.name) {
                        let full = format!("{range_prefix}{}", chosen.name);
                        match ex::execute_ex_command(self, &full) {
                            Ok(action) => {
                                self.record_command_history(&full);
                                return action;
                            }
                            Err(err) => {
                                cmd.last_error = Some(err.clone());
                                self.status_msg = Some(err);
                                self.mode = Mode::Command(cmd);
                            }
                        }
                        return AppAction::Continue;
                    }
                    let inserted = ex::format_palette_command_insert(chosen.name);
                    cmd.input = format!("{range_prefix}{inserted}");
                    cmd.cursor = cmd.input.len();
                    cmd.selected = 0;
                    cmd.palette_navigated = false;
                    cmd.last_error = None;
                    cmd.clear_arg_complete();
                    cmd.clear_history_nav();
                    self.mode = Mode::Command(cmd);
                    return AppAction::Continue;
                }
                let raw_cmd = cmd.input.clone();
                match ex::execute_ex_command(self, &raw_cmd) {
                    Ok(action) => {
                        self.record_command_history(&raw_cmd);
                        return action;
                    }
                    Err(err) => {
                        cmd.last_error = Some(err.clone());
                        self.status_msg = Some(err);
                        self.mode = Mode::Command(cmd);
                    }
                }
            }
            KeyCode::Tab | KeyCode::BackTab => {
                // Recent item highlighted in empty palette (including default row 0): Tab fills it.
                if recent_count > 0 && cmd.selected < recent_count {
                    let chosen = self.recent_command_history(RECENT_PALETTE_MAX)[cmd.selected]
                        .to_string();
                    cmd.input = chosen;
                    cmd.cursor = cmd.input.len();
                    cmd.selected = 0;
                    cmd.palette_navigated = false;
                    cmd.last_error = None;
                    cmd.clear_arg_complete();
                    cmd.clear_history_nav();
                    self.mode = Mode::Command(cmd);
                    return AppAction::Continue;
                }

                // Forward Tab accepts a Fish-style History ghost suggestion cleanly in one stroke.
                if key.code == KeyCode::Tab
                    && let Some(ghost) = ex::compute_ghost_suggestion_for_app(self, &cmd)
                    && ghost.source == ex::GhostSource::History
                {
                    cmd.input = ghost.full;
                    cmd.cursor = cmd.input.len();
                    cmd.selected = 0;
                    cmd.palette_navigated = false;
                    cmd.last_error = None;
                    cmd.clear_arg_complete();
                    cmd.clear_history_nav();
                    self.mode = Mode::Command(cmd);
                    return AppAction::Continue;
                }

                // Adjust palette selection index past Recent items when completing from empty palette.
                if recent_count > 0 && cmd.selected >= recent_count {
                    cmd.selected -= recent_count;
                }
                ex::complete_command_input_for_app(self, &mut cmd, key.code == KeyCode::BackTab);
                cmd.palette_navigated = false;
                cmd.last_error = None;
                cmd.clear_history_nav();
                self.mode = Mode::Command(cmd);
            }
            KeyCode::Up => {
                cmd.clear_arg_complete();
                if let Some(arg_pal) = ex::build_ex_arg_palette(self, &cmd.input, cmd.cursor) {
                    let total = arg_pal.candidates.len();
                    if total > 0 {
                        cmd.selected = if !cmd.palette_navigated || cmd.selected == 0 {
                            total - 1
                        } else {
                            cmd.selected - 1
                        };
                        cmd.palette_navigated = true;
                    }
                } else {
                    let hits = ex::match_commands_for_input(&cmd.input);
                    let total = recent_count + hits.len();
                    if total > 0 {
                        cmd.selected = if cmd.selected == 0 {
                            total - 1
                        } else {
                            cmd.selected - 1
                        };
                        cmd.palette_navigated = true;
                    }
                }
                self.mode = Mode::Command(cmd);
            }
            KeyCode::Down => {
                cmd.clear_arg_complete();
                if let Some(arg_pal) = ex::build_ex_arg_palette(self, &cmd.input, cmd.cursor) {
                    let total = arg_pal.candidates.len();
                    if total > 0 {
                        cmd.selected = if !cmd.palette_navigated {
                            0
                        } else {
                            (cmd.selected + 1) % total
                        };
                        cmd.palette_navigated = true;
                    }
                } else {
                    let hits = ex::match_commands_for_input(&cmd.input);
                    let total = recent_count + hits.len();
                    if total > 0 {
                        cmd.selected = (cmd.selected + 1) % total;
                        cmd.palette_navigated = true;
                    }
                }
                self.mode = Mode::Command(cmd);
            }
            _ if is_delete_prev_word_key(key) => {
                cmd.clear_arg_complete();
                cmd.clear_history_nav();
                cmd.palette_navigated = false;
                cmd.last_error = None;
                if cmd.cursor > 0 {
                    let cur = cmd.cursor.min(cmd.input.len());
                    let start = prev_word_boundary(&cmd.input, cur);
                    cmd.input.drain(start..cur);
                    cmd.cursor = start;
                    cmd.selected = 0;
                }
                self.mode = Mode::Command(cmd);
            }
            KeyCode::Backspace => {
                cmd.clear_arg_complete();
                cmd.clear_history_nav();
                cmd.palette_navigated = false;
                cmd.last_error = None;
                if cmd.input.is_empty() {
                    return AppAction::Continue;
                }
                if cmd.cursor > 0 {
                    let prev = prev_char_boundary(&cmd.input, cmd.cursor);
                    cmd.input.drain(prev..cmd.cursor);
                    cmd.cursor = prev;
                    cmd.selected = 0;
                }
                self.mode = Mode::Command(cmd);
            }
            KeyCode::Delete => {
                cmd.clear_arg_complete();
                cmd.clear_history_nav();
                cmd.palette_navigated = false;
                cmd.last_error = None;
                if cmd.cursor < cmd.input.len() {
                    let next = next_char_boundary(&cmd.input, cmd.cursor);
                    cmd.input.drain(cmd.cursor..next);
                    cmd.selected = 0;
                }
                self.mode = Mode::Command(cmd);
            }
            KeyCode::Home => {
                cmd.clear_arg_complete();
                cmd.palette_navigated = false;
                cmd.selected = 0;
                cmd.cursor = 0;
                self.mode = Mode::Command(cmd);
            }
            KeyCode::End => {
                cmd.clear_arg_complete();
                cmd.palette_navigated = false;
                cmd.selected = 0;
                cmd.cursor = cmd.input.len();
                self.mode = Mode::Command(cmd);
            }
            KeyCode::Char('a' | 'A') if ctrl => {
                cmd.clear_arg_complete();
                cmd.palette_navigated = false;
                cmd.selected = 0;
                cmd.cursor = 0;
                self.mode = Mode::Command(cmd);
            }
            KeyCode::Char('e' | 'E') if ctrl => {
                if cmd.cursor == cmd.input.len()
                    && let Some(ghost) = ex::compute_ghost_suggestion_for_app(self, &cmd)
                {
                    cmd.input = ghost.full;
                    cmd.cursor = cmd.input.len();
                    cmd.selected = 0;
                    cmd.palette_navigated = false;
                    cmd.last_error = None;
                    cmd.clear_arg_complete();
                    cmd.clear_history_nav();
                    self.mode = Mode::Command(cmd);
                    return AppAction::Continue;
                }
                cmd.clear_arg_complete();
                cmd.palette_navigated = false;
                cmd.selected = 0;
                cmd.cursor = cmd.input.len();
                self.mode = Mode::Command(cmd);
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                cmd.clear_arg_complete();
                cmd.clear_history_nav();
                cmd.palette_navigated = false;
                cmd.last_error = None;
                if cmd.cursor > 0 {
                    let cur = cmd.cursor.min(cmd.input.len());
                    cmd.input.drain(..cur);
                    cmd.cursor = 0;
                    cmd.selected = 0;
                }
                self.mode = Mode::Command(cmd);
            }
            KeyCode::Left => {
                cmd.clear_arg_complete();
                cmd.palette_navigated = false;
                cmd.selected = 0;
                cmd.cursor = prev_char_boundary(&cmd.input, cmd.cursor);
                self.mode = Mode::Command(cmd);
            }
            KeyCode::Right => {
                if cmd.cursor == cmd.input.len()
                    && let Some(ghost) = ex::compute_ghost_suggestion_for_app(self, &cmd)
                {
                    cmd.input = ghost.full;
                    cmd.cursor = cmd.input.len();
                    cmd.selected = 0;
                    cmd.palette_navigated = false;
                    cmd.last_error = None;
                    cmd.clear_arg_complete();
                    cmd.clear_history_nav();
                    self.mode = Mode::Command(cmd);
                    return AppAction::Continue;
                }
                cmd.clear_arg_complete();
                cmd.palette_navigated = false;
                cmd.selected = 0;
                cmd.cursor = next_char_boundary(&cmd.input, cmd.cursor);
                self.mode = Mode::Command(cmd);
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                cmd.clear_arg_complete();
                cmd.clear_history_nav();
                cmd.palette_navigated = false;
                cmd.last_error = None;
                cmd.input.insert(cmd.cursor, c);
                cmd.cursor += c.len_utf8();
                cmd.selected = 0;
                self.mode = Mode::Command(cmd);
            }
            _ => {
                self.mode = Mode::Command(cmd);
            }
        }

        AppAction::Continue
    }

    /// Prefix-filtered `Ctrl+p` (older) / `Ctrl+n` (newer) history cycling in `:` mode.
    fn step_command_history_nav(&self, cmd: &mut CommandState, older: bool) {
        if self.command_history.is_empty() {
            return;
        }
        if cmd.history_cursor.is_none() {
            if !older {
                return;
            }
            cmd.history_draft = cmd.input.clone();
            cmd.history_prefix = cmd.input.clone();
        }
        let prefix_lower = cmd.history_prefix.to_lowercase();
        let matching: Vec<&str> = self
            .command_history
            .iter()
            .rev()
            .map(String::as_str)
            .filter(|entry| {
                prefix_lower.is_empty() || entry.to_lowercase().starts_with(&prefix_lower)
            })
            .collect();
        if matching.is_empty() {
            cmd.clear_history_nav();
            return;
        }

        let next_pos = match cmd.history_cursor {
            None => Some(0),
            Some(pos) if older => Some((pos + 1).min(matching.len() - 1)),
            Some(0) => None,
            Some(pos) => Some(pos - 1),
        };

        cmd.clear_arg_complete();
        cmd.palette_navigated = false;
        cmd.last_error = None;
        cmd.selected = 0;
        match next_pos {
            Some(idx) => {
                cmd.history_cursor = Some(idx);
                cmd.input = matching[idx].to_string();
                cmd.cursor = cmd.input.len();
            }
            None => {
                cmd.input = std::mem::take(&mut cmd.history_draft);
                cmd.cursor = cmd.input.len();
                cmd.history_cursor = None;
                cmd.history_prefix.clear();
            }
        }
    }

    /// Handles keys while inside `Ctrl+r` interactive reverse history search.
    ///
    /// Both `Tab` and `Enter` fill the chosen command into the `:` input bar (never executing
    /// immediately), so the user can inspect/edit and press `Enter` once more to run.
    fn handle_command_history_search_key(
        &mut self,
        mut cmd: CommandState,
        key: KeyEvent,
    ) -> AppAction {
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let matches = ex::match_command_history(&self.command_history, &cmd.history_query);

        let fill_and_exit = |cmd: &mut CommandState, chosen: Option<&str>| {
            if let Some(entry) = chosen {
                cmd.input = entry.to_string();
                cmd.cursor = cmd.input.len();
            } else if let Some((orig, orig_cur)) = cmd.saved_before_history_search.take() {
                cmd.input = orig;
                cmd.cursor = modals::clamp_char_boundary(&cmd.input, orig_cur);
            }
            cmd.history_search = false;
            cmd.history_query.clear();
            cmd.history_query_cursor = 0;
            cmd.history_selected = 0;
            cmd.saved_before_history_search = None;
            cmd.selected = 0;
            cmd.palette_navigated = false;
            cmd.last_error = None;
            cmd.clear_arg_complete();
            cmd.clear_history_nav();
        };

        match key.code {
            KeyCode::Esc | KeyCode::Char('g' | 'G') if key.code == KeyCode::Esc || ctrl => {
                if let Some((orig, orig_cur)) = cmd.saved_before_history_search.take() {
                    cmd.input = orig;
                    cmd.cursor = modals::clamp_char_boundary(&cmd.input, orig_cur);
                }
                cmd.history_search = false;
                cmd.history_query.clear();
                cmd.history_query_cursor = 0;
                cmd.history_selected = 0;
            }
            KeyCode::Tab | KeyCode::Enter => {
                let chosen = matches
                    .get(cmd.history_selected.min(matches.len().saturating_sub(1)))
                    .copied();
                fill_and_exit(&mut cmd, chosen);
            }
            KeyCode::Right
                if !ctrl
                    && !matches.is_empty()
                    && cmd.history_query_cursor == cmd.history_query.len() => {
                let chosen = matches
                    .get(cmd.history_selected.min(matches.len().saturating_sub(1)))
                    .copied();
                fill_and_exit(&mut cmd, chosen);
            }
            KeyCode::Down
            | KeyCode::Char('r' | 'R' | 'n' | 'N')
                if key.code == KeyCode::Down || ctrl =>
            {
                if !matches.is_empty() {
                    cmd.history_selected = (cmd.history_selected + 1) % matches.len();
                }
            }
            KeyCode::Up | KeyCode::Char('p' | 'P') if key.code == KeyCode::Up || ctrl => {
                if !matches.is_empty() {
                    cmd.history_selected = if cmd.history_selected == 0 {
                        matches.len() - 1
                    } else {
                        cmd.history_selected - 1
                    };
                }
            }
            _ if is_delete_prev_word_key(key) => {
                if cmd.history_query_cursor > 0 {
                    let cur = cmd.history_query_cursor.min(cmd.history_query.len());
                    let start = prev_word_boundary(&cmd.history_query, cur);
                    cmd.history_query.drain(start..cur);
                    cmd.history_query_cursor = start;
                    cmd.history_selected = 0;
                }
            }
            KeyCode::Backspace => {
                if cmd.history_query_cursor > 0 {
                    let prev = prev_char_boundary(&cmd.history_query, cmd.history_query_cursor);
                    cmd.history_query.drain(prev..cmd.history_query_cursor);
                    cmd.history_query_cursor = prev;
                    cmd.history_selected = 0;
                }
            }
            KeyCode::Delete => {
                if cmd.history_query_cursor < cmd.history_query.len() {
                    let next = next_char_boundary(&cmd.history_query, cmd.history_query_cursor);
                    cmd.history_query.drain(cmd.history_query_cursor..next);
                    cmd.history_selected = 0;
                }
            }
            KeyCode::Home => {
                cmd.history_query_cursor = 0;
            }
            KeyCode::End => {
                cmd.history_query_cursor = cmd.history_query.len();
            }
            KeyCode::Char('a' | 'A') if ctrl => {
                cmd.history_query_cursor = 0;
            }
            KeyCode::Char('e' | 'E') if ctrl => {
                cmd.history_query_cursor = cmd.history_query.len();
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                if cmd.history_query_cursor > 0 {
                    let cur = cmd.history_query_cursor.min(cmd.history_query.len());
                    cmd.history_query.drain(..cur);
                    cmd.history_query_cursor = 0;
                    cmd.history_selected = 0;
                }
            }
            KeyCode::Left => {
                cmd.history_query_cursor =
                    prev_char_boundary(&cmd.history_query, cmd.history_query_cursor);
            }
            KeyCode::Right => {
                cmd.history_query_cursor =
                    next_char_boundary(&cmd.history_query, cmd.history_query_cursor);
            }
            KeyCode::Char(c)
                if !key
                    .modifiers
                    .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT) =>
            {
                cmd.history_query.insert(cmd.history_query_cursor, c);
                cmd.history_query_cursor += c.len_utf8();
                cmd.history_selected = 0;
            }
            _ => {}
        }

        self.mode = Mode::Command(cmd);
        AppAction::Continue
    }

    fn handle_row_detail_key(&mut self, key: KeyEvent) -> AppAction {
        let Mode::RowDetail(mut detail) = std::mem::replace(&mut self.mode, Mode::Normal) else {
            return AppAction::Continue;
        };

        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        detail.status_msg = None;
        let record = self.table.row_layout().data_start + detail.phys_row as usize;
        if no_ctrl_alt && !detail.search_active
            && let Some(control) = detail.row_role_control.as_mut()
            && let Some(applied) = control.handle(key, &mut detail.status_msg, |role| {
                self.apply_row_role(record, role)
            })
        {
            if !applied {
                self.mode = Mode::RowDetail(detail);
            }
            return AppAction::Continue;
        }

        if detail.search_active {
            let prev_cursor = detail.cursor;
            match key.code {
                KeyCode::Esc => {
                    detail.search_active = false;
                    if let Some(saved) = detail.pre_search_cursor.take() {
                        let len = detail.display_rows().len();
                        detail.cursor = saved.min(len.saturating_sub(1));
                    }
                }
                KeyCode::Enter => {
                    detail.search_active = false;
                    detail.pre_search_cursor = None;
                    if !detail.search_query.is_empty() {
                        detail.last_query = Some(detail.search_query.clone());
                        let rows = detail.display_rows();
                        let mut cur = detail.cursor;
                        if !jump_detail_row(&rows, &mut cur, &detail.search_query, true, true) {
                            detail.status_msg = Some("Pattern not found".to_string());
                        }
                        detail.cursor = cur;
                    }
                }
                KeyCode::Tab | KeyCode::Right if !ctrl => {
                    let rows = detail.display_rows();
                    if let Some((full, _)) = detail_search_ghost(&rows, detail.cursor, &detail.search_query) {
                        detail.search_query = full;
                        let mut cur = detail.cursor;
                        jump_detail_row(&rows, &mut cur, &detail.search_query, true, true);
                        detail.cursor = cur;
                    }
                }
                KeyCode::Down | KeyCode::Char('n' | 'N') if key.code == KeyCode::Down || ctrl => {
                    if !detail.search_query.is_empty() {
                        let rows = detail.display_rows();
                        let mut cur = detail.cursor;
                        jump_detail_row(&rows, &mut cur, &detail.search_query, true, false);
                        detail.cursor = cur;
                    }
                }
                KeyCode::Up | KeyCode::Char('p' | 'P') if key.code == KeyCode::Up || ctrl => {
                    if !detail.search_query.is_empty() {
                        let rows = detail.display_rows();
                        let mut cur = detail.cursor;
                        jump_detail_row(&rows, &mut cur, &detail.search_query, false, false);
                        detail.cursor = cur;
                    }
                }
                KeyCode::Char('u' | 'U') if ctrl => {
                    detail.search_query.clear();
                }
                _ if is_delete_prev_word_key(key) => {
                    let cur = detail.search_query.len();
                    let start = prev_word_boundary(&detail.search_query, cur);
                    detail.search_query.truncate(start);
                    if !detail.search_query.is_empty() {
                        let rows = detail.display_rows();
                        let mut cur_idx = detail.cursor;
                        jump_detail_row(&rows, &mut cur_idx, &detail.search_query, true, true);
                        detail.cursor = cur_idx;
                    }
                }
                KeyCode::Backspace => {
                    detail.search_query.pop();
                    if !detail.search_query.is_empty() {
                        let rows = detail.display_rows();
                        let mut cur = detail.cursor;
                        jump_detail_row(&rows, &mut cur, &detail.search_query, true, true);
                        detail.cursor = cur;
                    }
                }
                KeyCode::Char(c) if no_ctrl_alt => {
                    detail.search_query.push(c);
                    let rows = detail.display_rows();
                    let mut cur = detail.cursor;
                    jump_detail_row(&rows, &mut cur, &detail.search_query, true, true);
                    detail.cursor = cur;
                }
                _ => {}
            }
            if detail.cursor != prev_cursor {
                detail.value_scroll = 0;
                detail.horizontal_offset = None;
                detail.last_max_value_scroll.set(None);
            }
            clamp_detail_scroll(&mut detail, self.list_viewport_rows());
            self.mode = Mode::RowDetail(detail);
            return AppAction::Continue;
        }

        let display_rows = detail.display_rows();
        let max_idx = display_rows.len().saturating_sub(1);
        if detail.pending_g {
            detail.pending_g = false;
            if key.code == KeyCode::Char('g') && no_ctrl_alt {
                detail.cursor = 0;
                detail.value_scroll = 0;
                detail.horizontal_offset = None;
                detail.last_max_value_scroll.set(None);
                clamp_detail_scroll(&mut detail, self.list_viewport_rows());
                self.mode = Mode::RowDetail(detail);
                return AppAction::Continue;
            }
            if key.code == KeyCode::Esc && no_ctrl_alt {
                self.mode = Mode::RowDetail(detail);
                return AppAction::Continue;
            }
        }

        let prev_cursor = detail.cursor;
        let prev_row_idx = detail.row_idx;
        let prev_expand_kv = detail.expand_kv;
        let prev_hide_na = detail.hide_na;

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc if no_ctrl_alt => {
                // Close RowDetail without touching HistoryStack.
                return AppAction::Continue;
            }
            KeyCode::Enter if no_ctrl_alt => {
                if let Some(row) = display_rows.get(detail.cursor) {
                    if self.view().transposed {
                        if let Some(pos) =
                            self.view().col_order.iter().position(|&c| c == row.col_idx)
                        {
                            self.cursor.0 = pos;
                            self.clamp_cursor_and_scroll();
                            return AppAction::Continue;
                        }
                        detail.status_msg = Some("Column is hidden in table view".to_string());
                    } else if let Some(vis_col) =
                        self.view().col_order.iter().position(|&c| c == row.col_idx)
                    {
                        self.cursor.1 = vis_col;
                        self.clamp_cursor_and_scroll();
                        return AppAction::Continue;
                    } else {
                        detail.status_msg = Some("Column is hidden in table view".to_string());
                    }
                } else {
                    return AppAction::Continue;
                }
            }
            KeyCode::Char(']') | KeyCode::Right if no_ctrl_alt => {
                self.step_row_detail(&mut detail, 1);
            }
            KeyCode::Char('[') | KeyCode::Left if no_ctrl_alt => {
                self.step_row_detail(&mut detail, -1);
            }
            KeyCode::Char('j') | KeyCode::Down if no_ctrl_alt => {
                detail.cursor = (detail.cursor + 1).min(max_idx);
                detail.value_scroll = 0;
            }
            KeyCode::Char('k') | KeyCode::Up if no_ctrl_alt => {
                detail.cursor = detail.cursor.saturating_sub(1);
                detail.value_scroll = 0;
            }
            KeyCode::Char('h' | 'l') if no_ctrl_alt => {
                if let Some(row) = display_rows.get(detail.cursor) {
                    let mut offset = detail.horizontal_offset.unwrap_or(0);
                    for _ in 0..12 {
                        offset = if key.code == KeyCode::Char('l') {
                            next_char_boundary(&row.value, offset)
                                .min(prev_char_boundary(&row.value, row.value.len()))
                        } else {
                            prev_char_boundary(&row.value, offset)
                        };
                    }
                    detail.horizontal_offset = Some(offset);
                    detail.value_scroll = 0;
                }
            }
            KeyCode::Char('w') if no_ctrl_alt => {
                detail.horizontal_offset = None;
                detail.value_scroll = 0;
            }
            KeyCode::Char('J') if no_ctrl_alt => {
                if let Some(cap) = detail.last_max_value_scroll.get() {
                    detail.value_scroll = detail.value_scroll.saturating_add(3).min(cap);
                } else {
                    // Before first draw (e.g. headless test), estimate upper bound conservatively.
                    let est_lines = display_rows
                        .get(detail.cursor)
                        .map(|r| r.value.chars().count() / 24 + 1)
                        .unwrap_or(0);
                    detail.value_scroll = detail
                        .value_scroll
                        .saturating_add(3)
                        .min(est_lines.saturating_sub(1));
                }
            }
            KeyCode::Char('K') if no_ctrl_alt => {
                if let Some(cap) = detail.last_max_value_scroll.get()
                    && detail.value_scroll > cap
                {
                    detail.value_scroll = cap;
                }
                detail.value_scroll = detail.value_scroll.saturating_sub(3);
            }
            KeyCode::Char('g') if no_ctrl_alt => {
                detail.pending_g = true;
            }
            KeyCode::Home if no_ctrl_alt => {
                detail.cursor = 0;
                detail.value_scroll = 0;
            }
            KeyCode::Char('G') | KeyCode::End if no_ctrl_alt => {
                detail.cursor = max_idx;
                detail.value_scroll = 0;
            }
            KeyCode::Char('d' | 'D') if ctrl => {
                let half = (self.list_viewport_rows() / 2).max(1);
                detail.cursor = detail.cursor.saturating_add(half).min(max_idx);
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                let half = (self.list_viewport_rows() / 2).max(1);
                detail.cursor = detail.cursor.saturating_sub(half);
            }
            KeyCode::Char('f' | 'F') | KeyCode::PageDown if ctrl || key.code == KeyCode::PageDown => {
                let full = self.list_viewport_rows().max(1);
                detail.cursor = detail.cursor.saturating_add(full).min(max_idx);
            }
            KeyCode::Char('b' | 'B') | KeyCode::PageUp if ctrl || key.code == KeyCode::PageUp => {
                let full = self.list_viewport_rows().max(1);
                detail.cursor = detail.cursor.saturating_sub(full);
            }
            KeyCode::Char('/') if no_ctrl_alt => {
                detail.search_active = true;
                detail.pre_search_cursor = Some(detail.cursor);
                detail.search_query.clear();
            }
            KeyCode::Char('e') if no_ctrl_alt => {
                let selected_col = display_rows.get(detail.cursor).map(|r| r.col_idx);
                detail.expand_kv = !detail.expand_kv;
                let next_rows = detail.display_rows();
                if let Some(col_idx) = selected_col
                    && let Some(pos) = next_rows.iter().position(|r| r.col_idx == col_idx)
                {
                    detail.cursor = pos;
                } else {
                    detail.cursor = detail.cursor.min(next_rows.len().saturating_sub(1));
                }
                detail.scroll_offset = 0;
                let msg = if detail.expand_kv {
                    "KV expand: ON".to_string()
                } else {
                    "KV expand: OFF".to_string()
                };
                detail.status_msg = Some(msg.clone());
                self.status_msg = Some(msg);
            }
            KeyCode::Char(' ' | 'H') if no_ctrl_alt => {
                toggle_detail_hide_na(&mut detail);
                self.detail_hide_na = detail.hide_na;
            }
            KeyCode::Char('n') if no_ctrl_alt => {
                if let Some(ref q) = detail.last_query {
                    let mut cur = detail.cursor;
                    if !jump_detail_row(&display_rows, &mut cur, q, true, false) {
                        detail.status_msg = Some("Pattern not found".to_string());
                    }
                    detail.cursor = cur;
                }
            }
            KeyCode::Char('N') if no_ctrl_alt => {
                if let Some(ref q) = detail.last_query {
                    let mut cur = detail.cursor;
                    if !jump_detail_row(&display_rows, &mut cur, q, false, false) {
                        detail.status_msg = Some("Pattern not found".to_string());
                    }
                    detail.cursor = cur;
                }
            }
            KeyCode::Char('y') if no_ctrl_alt => {
                if let Some(row) = display_rows.get(detail.cursor) {
                    let val = if row.is_kv_header {
                        detail
                            .fields
                            .iter()
                            .find(|f| f.col_idx == row.col_idx)
                            .map(|f| f.value.clone())
                            .unwrap_or_else(|| row.value.clone())
                    } else {
                        row.value.clone()
                    };
                    let clip_res = ex::copy_to_clipboard(&val);
                    self.last_yanked = Some(val);
                    let msg = ex::format_clipboard_status(clip_res, &row.label);
                    detail.status_msg = Some(msg.clone());
                    self.status_msg = Some(msg);
                }
            }
            KeyCode::Char('Y') if no_ctrl_alt => {
                if let Some(row) = display_rows.get(detail.cursor) {
                    let kv_str = if let Some(ref k) = row.kv_key {
                        format!("{k}={}", row.value)
                    } else {
                        let raw_val = detail
                            .fields
                            .iter()
                            .find(|f| f.col_idx == row.col_idx)
                            .map(|f| f.value.as_str())
                            .unwrap_or(row.value.as_str());
                        format!("{}={raw_val}", row.label)
                    };
                    let clip_res = ex::copy_to_clipboard(&kv_str);
                    self.last_yanked = Some(kv_str);
                    let msg =
                        ex::format_clipboard_status(clip_res, format!("{}=...", row.label));
                    detail.status_msg = Some(msg.clone());
                    self.status_msg = Some(msg);
                }
            }
            KeyCode::Char('=' | '!') if no_ctrl_alt => {
                let exclude = key.code == KeyCode::Char('!');
                if let Some(row) = display_rows.get(detail.cursor) {
                    let Some(col_expr_ref) =
                        format_col_expr_ref(row.col_idx, &self.table, &self.view().col_order)
                    else {
                        let msg =
                            "Cannot filter on hidden column without unique header".to_string();
                        detail.status_msg = Some(msg.clone());
                        self.status_msg = Some(msg);
                        self.mode = Mode::RowDetail(detail);
                        return AppAction::Continue;
                    };

                    let expr = if let Some(ref kv_key) = row.kv_key {
                        build_kv_filter_expr(&col_expr_ref, kv_key, &row.value, exclude)
                    } else {
                        let raw_val = detail
                            .fields
                            .iter()
                            .find(|f| f.col_idx == row.col_idx)
                            .map(|f| f.value.as_str())
                            .unwrap_or(row.value.as_str());
                        if self.table.is_na(raw_val) {
                            if exclude {
                                format!("!is_na({col_expr_ref})")
                            } else {
                                format!("is_na({col_expr_ref})")
                            }
                        } else {
                            let op = if exclude { "!=" } else { "==" };
                            format!("{col_expr_ref} {op} \"{}\"", escape_filter_str(raw_val))
                        }
                    };

                    let mut next = self.view().clone();
                    match next.push_drilldown(&self.table, expr.clone()) {
                        Ok(()) => {
                            let rows_cnt = next.row_indices.len();
                            self.push_view(next);
                            let verb = if exclude { "Excluded" } else { "Filtered" };
                            self.status_msg =
                                Some(format!("{verb}: {expr} ({rows_cnt} rows, Esc/q to pop)"));
                            return AppAction::Continue;
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            detail.status_msg = Some(msg.clone());
                            self.status_msg = Some(msg);
                        }
                    }
                }
            }
            _ => {}
        }

        if detail.cursor != prev_cursor
            || detail.row_idx != prev_row_idx
            || detail.expand_kv != prev_expand_kv
            || detail.hide_na != prev_hide_na
        {
            detail.value_scroll = 0;
            detail.horizontal_offset = None;
            detail.last_max_value_scroll.set(None);
        }
        clamp_detail_scroll(&mut detail, self.list_viewport_rows());
        self.mode = Mode::RowDetail(detail);
        AppAction::Continue
    }

    fn handle_row_compare_key(&mut self, key: KeyEvent) -> AppAction {
        let Mode::RowCompare(mut cmp) = std::mem::replace(&mut self.mode, Mode::Normal) else {
            return AppAction::Continue;
        };

        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        cmp.status_msg = None;

        if cmp.search_active {
            match key.code {
                KeyCode::Esc => {
                    cmp.search_active = false;
                    if let Some(saved) = cmp.pre_search_cursor.take() {
                        let (fields, _, _) = cmp.build_fields(&self.table);
                        cmp.cursor = saved.min(fields.len().saturating_sub(1));
                    }
                    // Preserve previous committed query for `n`/`N`.
                    cmp.search_query = cmp.last_query.clone();
                }
                KeyCode::Enter => {
                    cmp.search_active = false;
                    cmp.pre_search_cursor = None;
                    if let Some(ref q) = cmp.search_query
                        && !q.is_empty()
                    {
                        cmp.last_query = Some(q.clone());
                        let (fields, _, _) = cmp.build_fields(&self.table);
                        if !jump_compare_field(&fields, &mut cmp.cursor, q, true, true) {
                            cmp.status_msg = Some("Pattern not found".to_string());
                        }
                    }
                }
                KeyCode::Tab | KeyCode::Right if !ctrl => {
                    let q_str = cmp.search_query.as_deref().unwrap_or("");
                    let (fields, _, _) = cmp.build_fields(&self.table);
                    if let Some((full, _)) = compare_search_ghost(&fields, cmp.cursor, q_str) {
                        cmp.search_query = Some(full.clone());
                        jump_compare_field(&fields, &mut cmp.cursor, &full, true, true);
                    }
                }
                KeyCode::Down | KeyCode::Char('n' | 'N') if key.code == KeyCode::Down || ctrl => {
                    if let Some(ref q) = cmp.search_query
                        && !q.is_empty()
                    {
                        let (fields, _, _) = cmp.build_fields(&self.table);
                        jump_compare_field(&fields, &mut cmp.cursor, q, true, false);
                    }
                }
                KeyCode::Up | KeyCode::Char('p' | 'P') if key.code == KeyCode::Up || ctrl => {
                    if let Some(ref q) = cmp.search_query
                        && !q.is_empty()
                    {
                        let (fields, _, _) = cmp.build_fields(&self.table);
                        jump_compare_field(&fields, &mut cmp.cursor, q, false, false);
                    }
                }
                KeyCode::Char('u' | 'U') if ctrl => {
                    cmp.search_query = Some(String::new());
                }
                _ if is_delete_prev_word_key(key) => {
                    if let Some(ref mut q) = cmp.search_query {
                        let cur = q.len();
                        let start = prev_word_boundary(q, cur);
                        q.truncate(start);
                        if !q.is_empty() {
                            let query = q.clone();
                            let (fields, _, _) = cmp.build_fields(&self.table);
                            jump_compare_field(&fields, &mut cmp.cursor, &query, true, true);
                        }
                    }
                }
                KeyCode::Backspace => {
                    if let Some(ref mut q) = cmp.search_query {
                        q.pop();
                        if !q.is_empty() {
                            let query = q.clone();
                            let (fields, _, _) = cmp.build_fields(&self.table);
                            jump_compare_field(&fields, &mut cmp.cursor, &query, true, true);
                        }
                    }
                }
                KeyCode::Char(c) if no_ctrl_alt => {
                    let q = cmp.search_query.get_or_insert_with(String::new);
                    q.push(c);
                    let query = q.clone();
                    let (fields, _, _) = cmp.build_fields(&self.table);
                    jump_compare_field(&fields, &mut cmp.cursor, &query, true, true);
                }
                _ => {}
            }
            let (fields, _, _) = cmp.build_fields(&self.table);
            clamp_cursor_scroll(&mut cmp.cursor, &mut cmp.scroll_offset, fields.len(), self.list_viewport_rows());
            self.mode = Mode::RowCompare(cmp);
            return AppAction::Continue;
        }

        let (fields, _, _) = cmp.build_fields(&self.table);
        let max_idx = fields.len().saturating_sub(1);
        if cmp.pending_g {
            cmp.pending_g = false;
            if key.code == KeyCode::Char('g') && no_ctrl_alt {
                cmp.cursor = 0;
                clamp_cursor_scroll(&mut cmp.cursor, &mut cmp.scroll_offset, fields.len(), self.list_viewport_rows());
                self.mode = Mode::RowCompare(cmp);
                return AppAction::Continue;
            }
            if key.code == KeyCode::Esc && no_ctrl_alt {
                self.mode = Mode::RowCompare(cmp);
                return AppAction::Continue;
            }
        }

        match key.code {
            KeyCode::Char('q') | KeyCode::Esc if no_ctrl_alt => {
                // Close RowCompare without touching HistoryStack.
                return AppAction::Continue;
            }
            KeyCode::Char('j') | KeyCode::Down if no_ctrl_alt => {
                cmp.cursor = (cmp.cursor + 1).min(max_idx);
            }
            KeyCode::Char('k') | KeyCode::Up if no_ctrl_alt => {
                cmp.cursor = cmp.cursor.saturating_sub(1);
            }
            KeyCode::Char('g') if no_ctrl_alt => {
                cmp.pending_g = true;
            }
            KeyCode::Home if no_ctrl_alt => {
                cmp.cursor = 0;
            }
            KeyCode::Char('G') | KeyCode::End if no_ctrl_alt => {
                cmp.cursor = max_idx;
            }
            KeyCode::Char('d' | 'D') if ctrl => {
                let half = (self.list_viewport_rows() / 2).max(1);
                cmp.cursor = cmp.cursor.saturating_add(half).min(max_idx);
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                let half = (self.list_viewport_rows() / 2).max(1);
                cmp.cursor = cmp.cursor.saturating_sub(half);
            }
            KeyCode::Char('f' | 'F') | KeyCode::PageDown if ctrl || key.code == KeyCode::PageDown => {
                let full = self.list_viewport_rows().max(1);
                cmp.cursor = cmp.cursor.saturating_add(full).min(max_idx);
            }
            KeyCode::Char('b' | 'B') | KeyCode::PageUp if ctrl || key.code == KeyCode::PageUp => {
                let full = self.list_viewport_rows().max(1);
                cmp.cursor = cmp.cursor.saturating_sub(full);
            }
            KeyCode::Char('/') if no_ctrl_alt => {
                cmp.search_active = true;
                cmp.pre_search_cursor = Some(cmp.cursor);
                cmp.search_query = Some(String::new());
            }
            KeyCode::Char('n') if no_ctrl_alt => {
                if let Some(q) = cmp.last_query.as_deref().or(cmp.search_query.as_deref())
                    && !q.is_empty()
                    && !jump_compare_field(&fields, &mut cmp.cursor, q, true, false)
                {
                    cmp.status_msg = Some("Pattern not found".to_string());
                }
            }
            KeyCode::Char('N') if no_ctrl_alt => {
                if let Some(q) = cmp.last_query.as_deref().or(cmp.search_query.as_deref())
                    && !q.is_empty()
                    && !jump_compare_field(&fields, &mut cmp.cursor, q, false, false)
                {
                    cmp.status_msg = Some("Pattern not found".to_string());
                }
            }
            KeyCode::Char('y') if no_ctrl_alt => {
                if let Some(field) = fields.get(cmp.cursor) {
                    let clean_name = field
                        .name
                        .strip_prefix("  ├─ ")
                        .or_else(|| field.name.strip_prefix("  └─ "))
                        .unwrap_or(&field.name);
                    let mut tsv = crate::sanitize_tsv_clipboard_cell(clean_name);
                    for v in &field.values {
                        tsv.push('\t');
                        tsv.push_str(&crate::sanitize_tsv_clipboard_cell(v));
                    }
                    let clip_res = ex::copy_to_clipboard(&tsv);
                    self.last_yanked = Some(tsv);
                    let msg =
                        ex::format_clipboard_status(clip_res, format!("{clean_name} (TSV)"));
                    cmp.status_msg = Some(msg.clone());
                    self.status_msg = Some(msg);
                }
            }
            KeyCode::Char('M') if no_ctrl_alt => {
                let mut md = String::from("| Field");
                for lbl in &cmp.row_labels {
                    md.push_str(" | ");
                    md.push_str(&crate::sanitize_md_cell(lbl));
                }
                md.push_str(" |\n| ---");
                for _ in &cmp.row_labels {
                    md.push_str(" | ---");
                }
                md.push_str(" |\n");
                for f in &fields {
                    md.push_str("| ");
                    md.push_str(&crate::sanitize_md_cell(&f.name));
                    for v in &f.values {
                        md.push_str(" | ");
                        md.push_str(&crate::sanitize_md_cell(v));
                    }
                    md.push_str(" |\n");
                }
                let clip_res = ex::copy_to_clipboard(&md);
                self.last_yanked = Some(md);
                let msg = ex::format_clipboard_status(
                    clip_res,
                    format!("{} fields (Markdown)", fields.len()),
                );
                cmp.status_msg = Some(msg.clone());
                self.status_msg = Some(msg);
            }
            KeyCode::Char('=' | '!') if no_ctrl_alt => {
                let exclude = key.code == KeyCode::Char('!');
                if let Some(field) = fields.get(cmp.cursor) {
                    let Some(col_expr_ref) =
                        format_col_expr_ref(field.col_idx, &self.table, &self.view().col_order)
                    else {
                        let msg =
                            "Cannot filter on hidden column without unique header".to_string();
                        cmp.status_msg = Some(msg.clone());
                        self.status_msg = Some(msg);
                        self.mode = Mode::RowCompare(cmp);
                        return AppAction::Continue;
                    };
                    let kv_key = field
                        .name
                        .strip_prefix("  ├─ ")
                        .or_else(|| field.name.strip_prefix("  └─ "));
                    let expr = if let (Some(k), Some(raw_vals)) =
                        (kv_key, field.kv_first_raw_vals.as_deref())
                    {
                        let mut unique_vals: Vec<&str> = Vec::new();
                        for v in raw_vals {
                            if !unique_vals.contains(&v.as_str()) {
                                unique_vals.push(v.as_str());
                            }
                        }
                        if unique_vals.is_empty() {
                            let msg = format!(
                                "Reference row has no '{k}' key — cannot quick-filter on missing KV key"
                            );
                            cmp.status_msg = Some(msg.clone());
                            self.status_msg = Some(msg);
                            self.mode = Mode::RowCompare(cmp);
                            return AppAction::Continue;
                        } else if unique_vals.len() > 1 {
                            let clauses: Vec<String> = unique_vals
                                .iter()
                                .map(|v| build_kv_filter_expr(&col_expr_ref, k, v, false))
                                .collect();
                            let joined = clauses.join(" && ");
                            if exclude {
                                format!("!({joined})")
                            } else {
                                format!("({joined})")
                            }
                        } else {
                            let single = unique_vals[0];
                            build_kv_filter_expr(&col_expr_ref, k, single, exclude)
                        }
                    } else {
                        let raw_val = cmp
                            .phys_rows
                            .first()
                            .map(|&r| self.table.cell(r, field.col_idx).into_owned())
                            .unwrap_or_default();
                        if self.table.is_na(&raw_val) {
                            if exclude {
                                format!("!is_na({col_expr_ref})")
                            } else {
                                format!("is_na({col_expr_ref})")
                            }
                        } else {
                            let op = if exclude { "!=" } else { "==" };
                            format!("{col_expr_ref} {op} \"{}\"", escape_filter_str(&raw_val))
                        }
                    };
                    let mut next = self.view().clone();
                    match next.push_drilldown(&self.table, expr.clone()) {
                        Ok(()) => {
                            let rows_cnt = next.row_indices.len();
                            self.push_view(next);
                            let verb = if exclude { "Excluded" } else { "Filtered" };
                            self.status_msg =
                                Some(format!("{verb}: {expr} ({rows_cnt} rows, Esc/q to pop)"));
                            return AppAction::Continue;
                        }
                        Err(err) => {
                            let msg = err.to_string();
                            cmp.status_msg = Some(msg.clone());
                            self.status_msg = Some(msg);
                        }
                    }
                }
            }
            KeyCode::Char('d' | ' ') if no_ctrl_alt => {
                let selected_col = fields.get(cmp.cursor).map(|f| f.col_idx);
                cmp.diff_only = !cmp.diff_only;
                let (next_fields, _, _) = cmp.build_fields(&self.table);
                if let Some(col_idx) = selected_col
                    && let Some(pos) = next_fields.iter().position(|f| f.col_idx == col_idx)
                {
                    cmp.cursor = pos;
                } else {
                    cmp.cursor = cmp.cursor.min(next_fields.len().saturating_sub(1));
                }
                cmp.scroll_offset = 0;
                clamp_cursor_scroll(
                    &mut cmp.cursor,
                    &mut cmp.scroll_offset,
                    next_fields.len(),
                    self.list_viewport_rows(),
                );
                self.mode = Mode::RowCompare(cmp);
                return AppAction::Continue;
            }
            KeyCode::Char('e') if no_ctrl_alt => {
                let selected_col = fields.get(cmp.cursor).map(|f| f.col_idx);
                cmp.expand_kv = !cmp.expand_kv;
                let (next_fields, _, _) = cmp.build_fields(&self.table);
                if let Some(col_idx) = selected_col
                    && let Some(pos) = next_fields.iter().position(|f| f.col_idx == col_idx)
                {
                    cmp.cursor = pos;
                } else {
                    cmp.cursor = cmp.cursor.min(next_fields.len().saturating_sub(1));
                }
                cmp.scroll_offset = 0;
                clamp_cursor_scroll(
                    &mut cmp.cursor,
                    &mut cmp.scroll_offset,
                    next_fields.len(),
                    self.list_viewport_rows(),
                );
                let msg = if cmp.expand_kv {
                    "KV expand: ON".to_string()
                } else {
                    "KV expand: OFF".to_string()
                };
                cmp.status_msg = Some(msg.clone());
                self.status_msg = Some(msg);
                self.mode = Mode::RowCompare(cmp);
                return AppAction::Continue;
            }
            _ => {}
        }

        clamp_cursor_scroll(
            &mut cmp.cursor,
            &mut cmp.scroll_offset,
            fields.len(),
            self.list_viewport_rows(),
        );
        self.mode = Mode::RowCompare(cmp);
        AppAction::Continue
    }

    fn handle_help_key(&mut self, key: KeyEvent) -> AppAction {
        let Mode::Help(mut help) = std::mem::replace(&mut self.mode, Mode::Normal) else {
            return AppAction::Continue;
        };

        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        if help.searching {
            self.pending_key = None;
            match key.code {
                KeyCode::F(1) => return AppAction::Continue,
                KeyCode::Esc => {
                    help.searching = false;
                }
                KeyCode::Enter => {
                    help.searching = false;
                }
                KeyCode::Tab | KeyCode::Right if !ctrl => {
                    if let Some((full, _)) = render::help_search_ghost(&help.query) {
                        help.query = full;
                        help.scroll = 0;
                    }
                }
                _ if is_delete_prev_word_key(key) => {
                    let cur = help.query.len();
                    let start = prev_word_boundary(&help.query, cur);
                    help.query.truncate(start);
                    help.scroll = 0;
                }
                KeyCode::Backspace => {
                    help.query.pop();
                    help.scroll = 0;
                }
                KeyCode::Char('u' | 'U') if ctrl => {
                    help.query.clear();
                    help.scroll = 0;
                }
                KeyCode::Char(c) if no_ctrl_alt => {
                    help.query.push(c);
                    help.scroll = 0;
                }
                _ => {}
            }
            self.mode = Mode::Help(help);
            return AppAction::Continue;
        }

        if self.pending_key.take() == Some('g') {
            if key.code == KeyCode::Char('g') && no_ctrl_alt {
                help.scroll = 0;
                self.mode = Mode::Help(help);
                return AppAction::Continue;
            }
            if key.code == KeyCode::Esc && no_ctrl_alt {
                self.mode = Mode::Help(help);
                return AppAction::Continue;
            }
        }

        let total = render::filtered_help_wrapped_line_count(&help.query, self.viewport_cols);
        let modal_vp = match self.modal_list_rows.get() {
            rows if rows > 0 => rows,
            _ => {
                let chrome_rows = if render::has_query_bar(self) { 4 } else { 3 };
                let term_h = self.viewport_rows + chrome_rows;
                let has_search_bar = usize::from(help.searching || !help.query.is_empty());
                ((term_h * 84) / 100)
                    .max(8)
                    .min(term_h)
                    .saturating_sub(3 + has_search_bar)
                    .max(1)
            }
        };
        let max_scroll = total.saturating_sub(modal_vp);

        match key.code {
            KeyCode::Char('/') if no_ctrl_alt => {
                self.pending_key = None;
                help.searching = true;
            }
            KeyCode::Esc if no_ctrl_alt => {
                self.pending_key = None;
                if !help.query.is_empty() {
                    help.query.clear();
                    help.scroll = 0;
                } else {
                    return AppAction::Continue;
                }
            }
            KeyCode::Char('q') if no_ctrl_alt => {
                self.pending_key = None;
                return AppAction::Continue;
            }
            KeyCode::F(1) => {
                self.pending_key = None;
                return AppAction::Continue;
            }
            KeyCode::Char('j') | KeyCode::Down if no_ctrl_alt => {
                help.scroll = (help.scroll + 1).min(max_scroll);
            }
            KeyCode::Char('k') | KeyCode::Up if no_ctrl_alt => {
                help.scroll = help.scroll.saturating_sub(1);
            }
            KeyCode::Char('g') if no_ctrl_alt => {
                self.pending_key = Some('g');
            }
            KeyCode::Home if no_ctrl_alt => {
                help.scroll = 0;
            }
            KeyCode::Char('G') | KeyCode::End if no_ctrl_alt => {
                help.scroll = max_scroll;
            }
            KeyCode::Char('d' | 'D') if ctrl => {
                let half = (modal_vp / 2).max(1);
                help.scroll = help.scroll.saturating_add(half).min(max_scroll);
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                let half = (modal_vp / 2).max(1);
                help.scroll = help.scroll.saturating_sub(half);
            }
            KeyCode::Char('f' | 'F') | KeyCode::PageDown if ctrl || key.code == KeyCode::PageDown => {
                help.scroll = help.scroll.saturating_add(modal_vp).min(max_scroll);
            }
            KeyCode::Char('b' | 'B') | KeyCode::PageUp if ctrl || key.code == KeyCode::PageUp => {
                help.scroll = help.scroll.saturating_sub(modal_vp);
            }
            _ => {}
        }

        self.mode = Mode::Help(help);
        AppAction::Continue
    }

    fn clear_prefixes(&mut self) {
        self.count_buf.clear();
        self.pending_key = None;
    }

    fn take_count(&mut self) -> Option<usize> {
        if self.count_buf.is_empty() {
            return None;
        }
        let n = self.count_buf.parse::<usize>().unwrap_or(usize::MAX).max(1);
        self.count_buf.clear();
        Some(n)
    }

    fn scroll_cursor_vertical(&mut self, align: VerticalAlign) {
        let (vis_rows, _) = self.visible_dims();
        if vis_rows == 0 {
            self.scroll_offset.0 = 0;
            return;
        }
        let vp = self.viewport_rows.max(1);
        let scrolloff = SCROLLOFF_ROWS.min(vp.saturating_sub(1) / 2);
        let max_scroll = vis_rows.saturating_sub(vp);
        let cur_row = self.cursor.0.min(vis_rows - 1);
        self.scroll_offset.0 = match align {
            VerticalAlign::Center => cur_row.saturating_sub(vp / 2).min(max_scroll),
            VerticalAlign::Top => cur_row.saturating_sub(scrolloff).min(max_scroll),
            VerticalAlign::Bottom => cur_row
                .saturating_add(scrolloff + 1)
                .saturating_sub(vp)
                .min(max_scroll),
        };
        self.clamp_cursor_and_scroll();
    }

    fn clamp_cursor_and_scroll(&mut self) {
        let (vis_rows, vis_cols) = self.visible_dims();
        self.cursor.0 = if vis_rows == 0 {
            0
        } else {
            self.cursor.0.min(vis_rows - 1)
        };
        self.cursor.1 = if vis_cols == 0 {
            0
        } else {
            self.cursor.1.min(vis_cols - 1)
        };

        if vis_rows == 0 {
            self.scroll_offset.0 = 0;
        } else {
            let vp = self.viewport_rows.max(1);
            let scrolloff = SCROLLOFF_ROWS.min(vp.saturating_sub(1) / 2);
            let max_scroll = vis_rows.saturating_sub(vp);
            let min_start = self
                .cursor
                .0
                .saturating_add(scrolloff + 1)
                .saturating_sub(vp);
            let max_start = self.cursor.0.saturating_sub(scrolloff);

            if self.scroll_offset.0 < min_start {
                self.scroll_offset.0 = min_start;
            }
            if self.scroll_offset.0 > max_start {
                self.scroll_offset.0 = max_start;
            }
            self.scroll_offset.0 = self.scroll_offset.0.min(max_scroll);
        }

        match self.table_focus {
            TableFocus::MetaBanner if self.cursor.0 != 0 || !self.has_visible_meta_banner() => {
                self.table_focus = TableFocus::Data;
            }
            TableFocus::Header if !self.has_focusable_header() => {
                self.table_focus = TableFocus::Data;
            }
            _ => {}
        }
        if vis_cols == 0 {
            self.scroll_offset.1 = 0;
        } else if self.cursor.1 < self.scroll_offset.1 {
            self.scroll_offset.1 = self.cursor.1;
        }

        self.history.set_current_cursor(self.cursor);
    }

    fn move_to_first_non_na_col(&mut self) {
        let (vis_rows, vis_cols) = self.visible_dims();
        if vis_rows == 0 || vis_cols == 0 {
            self.cursor = (0, 0);
            self.clamp_cursor_and_scroll();
            return;
        }
        let r = self.cursor.0.min(vis_rows - 1);
        if let Some(c) = (0..vis_cols).find(|&c| !self.table.is_na(self.visible_cell(r, c).trim())) {
            self.cursor.1 = c;
        } else {
            self.cursor.1 = 0;
        }
        self.clamp_cursor_and_scroll();
    }

    fn move_word_forward(&mut self, count: usize) {
        let (vis_rows, vis_cols) = self.visible_dims();
        if vis_rows == 0 || vis_cols == 0 {
            return;
        }
        let r = self.cursor.0.min(vis_rows - 1);
        let mut col = self.cursor.1.min(vis_cols - 1);
        for _ in 0..count {
            if let Some(next_col) =
                ((col + 1)..vis_cols).find(|&c| !self.table.is_na(self.visible_cell(r, c).trim()))
            {
                col = next_col;
            } else {
                break;
            }
        }
        self.cursor.1 = col;
        self.clamp_cursor_and_scroll();
    }

    fn move_word_backward(&mut self, count: usize) {
        let (vis_rows, vis_cols) = self.visible_dims();
        if vis_rows == 0 || vis_cols == 0 {
            return;
        }
        let r = self.cursor.0.min(vis_rows - 1);
        let mut col = self.cursor.1.min(vis_cols - 1);
        for _ in 0..count {
            if let Some(prev_col) =
                (0..col).rev().find(|&c| !self.table.is_na(self.visible_cell(r, c).trim()))
            {
                col = prev_col;
            } else {
                break;
            }
        }
        self.cursor.1 = col;
        self.clamp_cursor_and_scroll();
    }

    fn page_down(&mut self, step: usize) {
        let (vis_rows, _) = self.visible_dims();
        if vis_rows == 0 {
            self.cursor.0 = 0;
            self.scroll_offset.0 = 0;
            return;
        }
        let max_row = vis_rows - 1;
        self.cursor.0 = self.cursor.0.saturating_add(step).min(max_row);
        self.scroll_offset.0 = self.scroll_offset.0.saturating_add(step).min(max_row);
        self.clamp_cursor_and_scroll();
    }

    fn page_up(&mut self, step: usize) {
        self.cursor.0 = self.cursor.0.saturating_sub(step);
        self.scroll_offset.0 = self.scroll_offset.0.saturating_sub(step);
        self.clamp_cursor_and_scroll();
    }

    fn toggle_current_row_bookmark(&mut self) {
        let Some(phys_row) = self.current_phys_row() else {
            return;
        };
        self.history.update_bookmarks(|bm| {
            if !bm.remove(&phys_row) {
                bm.insert(phys_row);
            }
        });
        self.ex_live_caches.borrow_mut().vis_bookmark_count = None;
    }

    fn toggle_visual_bookmarks(&mut self) {
        let Some((r1, r2)) = self.visual_row_range() else {
            return;
        };
        let view = self.view();
        if view.transposed {
            return;
        }
        let target_rows: Vec<u32> = (r1..=r2)
            .filter_map(|r| view.row_indices.get(r).copied())
            .collect();
        if target_rows.is_empty() {
            return;
        }
        let all_bookmarked = target_rows
            .iter()
            .all(|r| view.bookmarked_rows.contains(r));
        self.history.update_bookmarks(|bm| {
            if all_bookmarked {
                for r in target_rows {
                    bm.remove(&r);
                }
            } else {
                for r in target_rows {
                    bm.insert(r);
                }
            }
        });
        self.ex_live_caches.borrow_mut().vis_bookmark_count = None;
    }

    fn jump_bookmark(&mut self, forward: bool) {
        let view = self.view();
        if view.transposed || view.row_indices.is_empty() {
            self.status_msg = Some("No bookmarked rows".to_string());
            return;
        }
        if view.bookmarked_rows.is_empty() {
            self.status_msg = Some("No bookmarked rows (Space to mark)".to_string());
            return;
        }
        let n = view.row_indices.len();
        let cur = self.cursor.0.min(n - 1);
        let found = if forward {
            (cur + 1..n)
                .chain(0..=cur)
                .find(|&idx| view.bookmarked_rows.contains(&view.row_indices[idx]))
        } else {
            (0..cur)
                .rev()
                .chain((cur..n).rev())
                .find(|&idx| view.bookmarked_rows.contains(&view.row_indices[idx]))
        };
        if let Some(target_vis) = found {
            self.cursor.0 = target_vis;
            self.clamp_cursor_and_scroll();
            self.status_msg = None;
        } else {
            self.status_msg = Some("No bookmarked rows in current view".to_string());
        }
    }

    fn toggle_smart_sort_cursor_col(&mut self, reverse: bool) {
        let col_count = self.view().col_order.len();
        if col_count == 0 {
            self.status_msg = Some("No visible columns to sort".to_string());
            return;
        }
        let vis_col = if self.view().transposed {
            self.cursor.0.min(col_count - 1)
        } else {
            self.cursor.1.min(col_count - 1)
        };
        let phys_col = self.view().col_order[vis_col];

        let already_same = self.view().sort_spec.as_ref().is_some_and(|keys| {
            keys.len() == 1
                && keys[0].reverse == reverse
                && resolve_col_ref_to_phys(&keys[0].col, &self.table, &self.view().col_order)
                    == Some(phys_col)
        });

        let mut next = self.view().clone();
        if already_same {
            match next.set_sort(&self.table, None) {
                Ok(()) => {
                    self.push_view(next);
                    self.status_msg = Some("Cleared sort".to_string());
                }
                Err(err) => {
                    self.status_msg = Some(err.to_string());
                }
            }
            return;
        }

        let numeric = is_col_mostly_numeric(&self.table, &self.view().row_indices, phys_col);
        let keys = vec![SortKey {
            col: ColRef::Index(vis_col + 1),
            numeric,
            reverse,
        }];
        match next.set_sort(&self.table, Some(keys)) {
            Ok(()) => {
                let col_label = self
                    .table
                    .col_name(phys_col)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("${}", vis_col + 1));
                let dir = if reverse { "desc ▼" } else { "asc ▲" };
                let kind = if numeric { "numeric" } else { "lex" };
                self.push_view(next);
                self.status_msg = Some(format!("Sorted by {col_label} ({kind} {dir})"));
            }
            Err(err) => {
                self.status_msg = Some(err.to_string());
            }
        }
    }

    pub(crate) fn visible_col_header_name(&self, vis_col: usize) -> String {
        let view = self.view();
        if view.transposed {
            let has_hdr = self.table.headers().is_some();
            if has_hdr && vis_col == 0 {
                "column".to_string()
            } else {
                let slot = if has_hdr { vis_col - 1 } else { vis_col };
                format!("row_{}", slot + 1)
            }
        } else if let Some(&phys) = view.col_order.get(vis_col) {
            self.table
                .col_name(phys)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("${}", vis_col + 1))
        } else {
            format!("${}", vis_col + 1)
        }
    }

    fn yank_current_col_header(&mut self) {
        let (_, vis_cols) = self.visible_dims();
        if vis_cols == 0 {
            return;
        }
        let c = self.cursor.1.min(vis_cols - 1);
        let name = self.visible_col_header_name(c);
        let clip_res = ex::copy_to_clipboard(&name);
        self.last_yanked = Some(name.clone());
        self.status_msg = Some(ex::format_clipboard_status(
            clip_res,
            format!("column name: {name}"),
        ));
    }

    fn yank_file_meta_lines(&mut self) {
        let lines = self.table.meta_lines();
        if lines.is_empty() {
            return;
        }
        let joined = lines.join("\n");
        let clip_res = ex::copy_to_clipboard(&joined);
        self.last_yanked = Some(joined);
        self.status_msg = Some(ex::format_clipboard_status(
            clip_res,
            format!("{} metadata line(s)", lines.len()),
        ));
    }

    fn yank_current_cell(&mut self) {
        let (vis_rows, vis_cols) = self.visible_dims();
        if vis_rows == 0 || vis_cols == 0 {
            return;
        }
        let r = self.cursor.0.min(vis_rows - 1);
        let c = self.cursor.1.min(vis_cols - 1);
        let val = self.visible_cell(r, c).into_owned();
        let col_label = self.visible_col_header_name(c);
        let clip_res = ex::copy_to_clipboard(&val);
        self.flash_yank(clip_res, (r, r, c, c));
        self.last_yanked = Some(val.clone());
        let clean = val.replace(['\r', '\n', '\t'], " ");
        let preview = if clean.chars().count() > 40 {
            let mut s: String = clean.chars().take(39).collect();
            s.push('…');
            s
        } else {
            clean
        };
        self.status_msg = Some(ex::format_clipboard_status(
            clip_res,
            format!("cell ({col_label}): {preview}"),
        ));
    }

    fn yank_current_row(&mut self) {
        let (vis_rows, vis_cols) = self.visible_dims();
        if vis_rows == 0 || vis_cols == 0 {
            return;
        }
        let r = self.cursor.0.min(vis_rows - 1);
        let mut out = String::new();
        for c in 0..vis_cols {
            if c > 0 {
                out.push('\t');
            }
            out.push_str(&self.visible_cell(r, c));
        }
        let clip_res = ex::copy_to_clipboard(&out);
        self.flash_yank(clip_res, (r, r, 0, vis_cols - 1));
        self.last_yanked = Some(out);
        self.status_msg = Some(ex::format_clipboard_status(
            clip_res,
            format!("row #{} ({vis_cols} cols)", r + 1),
        ));
    }

    fn yank_visual_selection(&mut self, include_headers: bool) {
        let (vis_rows, vis_cols) = self.visible_dims();
        if vis_rows == 0 || vis_cols == 0 {
            return;
        }
        let (r1, r2, c1, c2) = match self.mode {
            Mode::VisualBlock { .. } => self.visual_block_bounds().unwrap(),
            Mode::VisualLine { .. } => {
                let (r1, r2) = self.visual_row_range().unwrap();
                (r1, r2, 0, vis_cols - 1)
            }
            Mode::VisualCol { .. } => {
                let (c1, c2) = self.visual_col_range().unwrap();
                (0, vis_rows - 1, c1, c2)
            }
            _ => return,
        };
        let mut out = String::new();
        if include_headers {
            for c in c1..=c2 {
                if c > c1 {
                    out.push('\t');
                }
                out.push_str(&self.visible_col_header_name(c));
            }
            out.push('\n');
        }
        for r in r1..=r2 {
            if r > r1 {
                out.push('\n');
            }
            for c in c1..=c2 {
                if c > c1 {
                    out.push('\t');
                }
                out.push_str(&self.visible_cell(r, c));
            }
        }
        let row_count = r2 - r1 + 1;
        let clip_res = ex::copy_to_clipboard(&out);
        self.flash_yank(clip_res, (r1, r2, c1, c2));
        self.last_yanked = Some(out);
        let hdr_suffix = if include_headers { " (+header)" } else { "" };
        let desc = format!(
            "{} row{}{}",
            row_count,
            if row_count == 1 { "" } else { "s" },
            hdr_suffix
        );
        self.status_msg = Some(match clip_res {
            ex::ClipboardResult::NativeCopied => format!("Yanked {desc}"),
            _ => ex::format_clipboard_status(clip_res, desc),
        });
    }

    fn flash_yank(&mut self, result: ex::ClipboardResult, bounds: (usize, usize, usize, usize)) {
        self.yank_flash = (result != ex::ClipboardResult::Failed).then(|| YankFlash {
            epoch: self.view_epoch,
            bounds,
            until: Instant::now() + Duration::from_millis(150),
        });
    }

    fn active_yank_flash(&self, now: Instant) -> Option<&YankFlash> {
        self.yank_flash.as_ref().filter(|flash| flash.epoch == self.view_epoch && now < flash.until)
    }

    fn keep_only_visual_cols(&mut self) {
        let view = self.view();
        if view.transposed {
            self.status_msg = Some("Cannot keep columns in transposed view".to_string());
            return;
        }
        let Some((c1, c2)) = self.visual_col_range() else {
            return;
        };
        let n_cols = view.col_order.len();
        if n_cols == 0 || c1 >= n_cols {
            return;
        }
        let c2 = c2.min(n_cols - 1);
        if c1 > c2 {
            return;
        }
        let kept_count = c2 - c1 + 1;
        if kept_count == n_cols {
            self.status_msg = Some("All columns already selected".to_string());
            return;
        }
        let new_col_order = view.col_order[c1..=c2].to_vec();
        let mut next_view = view.clone();
        match next_view.apply_col_order(&self.table, new_col_order) {
            Ok(()) => {
                self.push_view(next_view);
                self.cursor.1 = 0;
                self.clamp_cursor_and_scroll();
                self.status_msg = Some(format!("Kept {kept_count} column(s) (u to undo)"));
            }
            Err(err) => {
                self.status_msg = Some(err.to_string());
            }
        }
    }

    fn open_col_jump_modal(&mut self) {
        if self.view().col_order.is_empty() {
            self.status_msg = Some("No visible columns".to_string());
            return;
        }
        let items = modals::complete_visible_columns("", &self.table, self.view());
        self.mode = Mode::ColJump(ColJumpState {
            query: String::new(),
            items,
            selected: 0,
        });
    }

    pub(crate) fn open_compare_bookmarked(&mut self) -> Result<(), String> {
        let view = self.view();
        if view.transposed {
            return Err("Row compare unavailable in transposed view".to_string());
        }
        let selected: Vec<(usize, u32)> = view
            .row_indices
            .iter()
            .enumerate()
            .filter(|(_, phys)| view.bookmarked_rows.contains(phys))
            .map(|(vis_idx, &phys)| (vis_idx, phys))
            .take(6)
            .collect();
        if selected.len() < 2 {
            let total_bm = view.bookmarked_rows.len();
            if total_bm >= 2 {
                return Err(format!(
                    "Only {} of {total_bm} bookmarked rows visible under current filter — need 2–6 visible rows to compare",
                    selected.len()
                ));
            }
            return Err("Bookmark 2-6 rows with Space first (or use V+Enter)".to_string());
        }
        self.open_row_compare_for(selected);
        Ok(())
    }

    fn open_row_compare_for(&mut self, selected: Vec<(usize, u32)>) {
        let num_cols = self.table.num_cols();
        if num_cols == 0 {
            return;
        }
        let phys_rows: Vec<usize> = selected.iter().map(|&(_, phys)| phys as usize).collect();
        let first_vis_col = self.view().col_order.first().copied().unwrap_or(0);
        let row_labels: Vec<String> = selected
            .iter()
            .map(|&(vis_idx, phys)| {
                let raw = self.table.cell(phys as usize, first_vis_col);
                let trimmed = raw.trim();
                if !trimmed.is_empty()
                    && !self.table.is_na(trimmed)
                    && !trimmed.chars().all(|c| c.is_ascii_digit())
                {
                    let short: String = if trimmed.chars().count() > 12 {
                        let mut s: String = trimmed.chars().take(11).collect();
                        s.push('…');
                        s
                    } else {
                        trimmed.to_string()
                    };
                    format!("Row #{} ({short})", vis_idx + 1)
                } else {
                    format!("Row #{}", vis_idx + 1)
                }
            })
            .collect();
        let initial_col = self
            .current_phys_col()
            .unwrap_or(0)
            .min(num_cols.saturating_sub(1));
        let col_dialects: Vec<Option<crate::kv::KvDialect>> = (0..num_cols)
            .map(|c| self.cached_col_kv_dialect(c))
            .collect();
        let mut cmp = RowCompareState {
            phys_rows,
            row_labels,
            col_dialects,
            cursor: 0,
            scroll_offset: 0,
            diff_only: false,
            expand_kv: true,
            search_query: None,
            last_query: None,
            search_active: false,
            pre_search_cursor: None,
            status_msg: None,
            pending_g: false,
        };
        let (fields, _, _) = cmp.build_fields(&self.table);
        if let Some(pos) = fields.iter().position(|f| f.col_idx == initial_col) {
            cmp.cursor = pos;
        }
        clamp_cursor_scroll(
            &mut cmp.cursor,
            &mut cmp.scroll_offset,
            fields.len(),
            self.list_viewport_rows(),
        );
        self.mode = Mode::RowCompare(cmp);
    }

    fn build_row_detail_fields(&self, phys_row: u32) -> Vec<RowDetailField> {
        let num_cols = self.table.num_cols();
        let cells = self.table.row_cells(phys_row as usize);
        let vcf_dict = self.table.vcf_header_dict();
        (0..num_cols)
            .map(|c| {
                let name = self
                    .table
                    .col_name(c)
                    .map(str::to_string)
                    .unwrap_or_else(|| format!("col_{}", c + 1));
                let kv_dialect = self.cached_col_kv_dialect(c);
                let kv_pairs = match kv_dialect {
                    Some(d @ crate::kv::KvDialect::VcfSampleFormat { .. }) => Some(
                        crate::kv::parse_kv_pairs_for_row(&self.table, phys_row as usize, c, d),
                    ),
                    _ => None,
                };
                let value = cells.get(c).map(|v| v.to_string()).unwrap_or_default();
                let annotation = vcf_dict.and_then(|dict| {
                    if name.eq_ignore_ascii_case("FILTER") {
                        dict.describe_filter(&value)
                    } else if let Some(origin) = self.table.unpack_origin(c) {
                        match origin.dialect {
                            crate::kv::KvDialect::VcfSampleFormat { .. } => {
                                dict.describe_format(&origin.kv_key)
                            }
                            _ if self
                                .table
                                .col_name(origin.source_phys_col)
                                .is_some_and(|n| n.eq_ignore_ascii_case("INFO")) =>
                            {
                                dict.describe_info(&origin.kv_key)
                            }
                            _ => None,
                        }
                    } else {
                        None
                    }
                });
                let annotation = if self.table.bio_format() == crate::table::BioFormat::Sam {
                    match (name.as_str(), value.as_str()) {
                        ("FLAG", _) => value.parse::<u16>().ok().map(crate::sam::flag_description),
                        ("MAPQ", "255") => Some("Mapping quality unavailable".into()),
                        _ => annotation,
                    }
                } else {
                    annotation
                };
                RowDetailField {
                    col_idx: c,
                    name,
                    unpack_source: self.table.unpack_source_name(c),
                    kv_dialect,
                    kv_pairs,
                    annotation,
                    formatted_json: inspect_view::format_json_value(&value),
                    value,
                }
            })
            .collect()
    }

    fn step_row_detail(&mut self, detail: &mut RowDetailState, delta: isize) {
        let vis_rows = self.view().row_indices.len();
        if vis_rows == 0 {
            return;
        }
        let target_idx = detail.row_idx as isize + delta;
        if target_idx < 0 {
            detail.status_msg = Some("Already at first row".to_string());
            return;
        }
        let target_idx = target_idx as usize;
        if target_idx >= vis_rows {
            detail.status_msg = Some("Already at last row".to_string());
            return;
        }
        let active_col = detail
            .display_rows()
            .get(detail.cursor)
            .map(|r| r.col_idx);

        if self.view().transposed {
            let has_hdr = usize::from(self.table.headers().is_some());
            self.cursor.1 = target_idx + has_hdr;
        } else {
            self.cursor.0 = target_idx;
        }
        self.clamp_cursor_and_scroll();

        let phys_row = self.view().row_indices[target_idx];
        detail.row_idx = target_idx;
        detail.phys_row = phys_row;
        detail.row_role_control = self.offers_row_roles().then(|| {
            row_roles::RowRoleControl::new(row_roles::RowRole::Data)
        });
        detail.fields = self.build_row_detail_fields(phys_row);

        let rows = detail.display_rows();
        if let Some(col_idx) = active_col
            && let Some(pos) = rows.iter().position(|r| r.col_idx == col_idx)
        {
            detail.cursor = pos;
        } else {
            detail.cursor = detail.cursor.min(rows.len().saturating_sub(1));
        }
        detail.scroll_offset = 0;
    }

    /// Returns `true` when the column header row can receive vertical cursor focus (`↑`/`k` from row 1).
    pub fn has_focusable_header(&self) -> bool {
        !self.view().transposed
            && !self.view().col_order.is_empty()
            && self.scroll_offset.0 == 0
            && self.cursor.0 == 0
    }

    /// Synchronizes viewport dimensions and scroll clamping for `(term_w, term_h)`.
    /// Runs two passes so any `scroll_offset.0` transition that shows/hides the 1-line meta banner
    /// immediately settles to its exact fixed-point `viewport_rows` before drawing.
    pub fn sync_viewport_for_size(&mut self, term_w: u16, term_h: u16) {
        self.last_term_h.set(term_h);
        self.last_term_w.set(term_w);
        self.fit_search_focus();
        self.viewport_cols = term_w.max(1) as usize;
        for _ in 0..2 {
            let chrome_rows = render::chrome_rows_for_height(self, term_h);
            self.viewport_rows = term_h.saturating_sub(chrome_rows).max(1) as usize;
            self.clamp_cursor_and_scroll();
        }
    }

    /// Returns `true` when the 1-line dim file-header comment banner should be displayed above
    /// the table header for terminal height `term_h` (`u16::MAX` when headless).
    ///
    /// Enforces both the minimum height gate (`term_h >= base_chrome + 2`) and a stateless
    /// fixed-point check at the exact boundary `vis_rows == vp_without_banner` so `sync_viewport`
    /// can never oscillate between showing and hiding the banner.
    pub(crate) fn has_visible_meta_banner_for_height(&self, term_h: u16) -> bool {
        if !self.table.has_meta_lines() || self.view().transposed || self.scroll_offset.0 != 0 {
            return false;
        }
        if term_h == u16::MAX {
            return true;
        }
        let base: u16 = if render::has_query_bar(self) && term_h >= 5 {
            4
        } else {
            3
        };
        if term_h < base + 2 {
            return false;
        }
        let vp_with = term_h.saturating_sub(base + 1).max(1) as usize;
        let vp_without = term_h.saturating_sub(base).max(1) as usize;
        let (vis_rows, _) = self.visible_dims();
        if vp_with < vis_rows && vis_rows <= vp_without {
            let scrolloff = SCROLLOFF_ROWS.min(vp_with.saturating_sub(1) / 2);
            if self.cursor.0.saturating_add(scrolloff + 1) > vp_with {
                return false;
            }
        }
        true
    }

    /// Returns `true` when the 1-line dim file-header comment banner should be displayed above
    /// the table header (at top scroll position `scroll_offset.0 == 0` in non-transposed mode).
    pub fn has_visible_meta_banner(&self) -> bool {
        self.has_visible_meta_banner_for_height(self.last_term_h.get())
    }

    /// Opens the unified two-column Key / Value file-header inspector modal (`MetaDetail`).
    pub fn open_meta_detail(&mut self) -> bool {
        if !self.table.has_meta_lines() {
            self.status_msg = Some("No file metadata".to_string());
            return false;
        }
        let entries =
            crate::meta::parse_meta_entries(self.table.meta_lines(), self.table.bio_format());
        let state = MetaDetailState {
            row_role_control: self.offers_row_roles().then(|| {
                row_roles::RowRoleControl::new(row_roles::RowRole::Metadata)
            }),
            entries,
            bio_format: self.table.bio_format(),
            raw_mode: false,
            cursor: 0,
            scroll_offset: 0,
            value_scroll: 0,
            last_max_value_scroll: std::cell::Cell::new(None),
            search_active: false,
            search_query: String::new(),
            last_query: None,
            pre_search_cursor: None,
            status_msg: None,
            pending_g: false,
        };
        self.mode = Mode::MetaDetail(state);
        true
    }

    fn handle_meta_detail_key(&mut self, key: KeyEvent) -> AppAction {
        let Mode::MetaDetail(mut meta) = std::mem::replace(&mut self.mode, Mode::Normal) else {
            return AppAction::Continue;
        };
        let prev_cursor = meta.cursor;
        let prev_raw_mode = meta.raw_mode;
        let n = meta.entries.len();
        let max_idx = n.saturating_sub(1);
        let no_ctrl_alt = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

        if no_ctrl_alt && !meta.search_active && !meta.pending_g
            && let Some(control) = meta.row_role_control.as_mut()
        {
            let cursor = meta.cursor;
            meta.status_msg = None;
            if let Some(applied) = control.handle(key, &mut meta.status_msg, |role| {
                let record = self.table.meta_source_record(cursor)
                    .ok_or("That source record is no longer available")?;
                self.apply_row_role(record, role)
            }) {
                if !applied {
                    self.mode = Mode::MetaDetail(meta);
                }
                return AppAction::Continue;
            }
        }

        if meta.search_active {
            match key.code {
                KeyCode::Esc => {
                    meta.search_active = false;
                    meta.search_query.clear();
                    if let Some(prev) = meta.pre_search_cursor.take() {
                        meta.cursor = prev.min(max_idx);
                    }
                    meta.value_scroll = 0;
                    clamp_cursor_scroll(
                        &mut meta.cursor,
                        &mut meta.scroll_offset,
                        n,
                        self.list_viewport_rows(),
                    );
                }
                KeyCode::Enter => {
                    meta.search_active = false;
                    meta.pre_search_cursor = None;
                    let q = meta.search_query.clone();
                    if !q.is_empty() {
                        meta.last_query = Some(q.clone());
                        if let Some(hit) = find_meta_match(&meta, &q, meta.cursor, true) {
                            meta.cursor = hit;
                            meta.value_scroll = 0;
                            meta.status_msg = None;
                        } else {
                            meta.status_msg = Some(format!("Pattern not found: {q}"));
                        }
                    }
                    clamp_cursor_scroll(
                        &mut meta.cursor,
                        &mut meta.scroll_offset,
                        n,
                        self.list_viewport_rows(),
                    );
                }
                _ if is_delete_prev_word_key(key) => {
                    let cur = meta.search_query.len();
                    let start = prev_word_boundary(&meta.search_query, cur);
                    meta.search_query.truncate(start);
                    if meta.search_query.is_empty() {
                        if let Some(prev) = meta.pre_search_cursor {
                            meta.cursor = prev.min(max_idx);
                        }
                        meta.value_scroll = 0;
                    } else if let Some(hit) = find_meta_match(
                        &meta,
                        &meta.search_query,
                        meta.pre_search_cursor.unwrap_or(0),
                        true,
                    ) {
                        meta.cursor = hit;
                        meta.value_scroll = 0;
                    }
                    clamp_cursor_scroll(
                        &mut meta.cursor,
                        &mut meta.scroll_offset,
                        n,
                        self.list_viewport_rows(),
                    );
                }
                KeyCode::Backspace => {
                    meta.search_query.pop();
                    if meta.search_query.is_empty() {
                        if let Some(prev) = meta.pre_search_cursor {
                            meta.cursor = prev.min(max_idx);
                        }
                        meta.value_scroll = 0;
                    } else if let Some(hit) = find_meta_match(
                        &meta,
                        &meta.search_query,
                        meta.pre_search_cursor.unwrap_or(0),
                        true,
                    ) {
                        meta.cursor = hit;
                        meta.value_scroll = 0;
                    }
                    clamp_cursor_scroll(
                        &mut meta.cursor,
                        &mut meta.scroll_offset,
                        n,
                        self.list_viewport_rows(),
                    );
                }
                KeyCode::Char('u' | 'U') if ctrl => {
                    meta.search_query.clear();
                    if let Some(prev) = meta.pre_search_cursor {
                        meta.cursor = prev.min(max_idx);
                    }
                    meta.value_scroll = 0;
                    clamp_cursor_scroll(
                        &mut meta.cursor,
                        &mut meta.scroll_offset,
                        n,
                        self.list_viewport_rows(),
                    );
                }
                KeyCode::Char(c) if no_ctrl_alt => {
                    meta.search_query.push(c);
                    if let Some(hit) = find_meta_match(
                        &meta,
                        &meta.search_query,
                        meta.pre_search_cursor.unwrap_or(0),
                        true,
                    ) {
                        meta.cursor = hit;
                        meta.value_scroll = 0;
                    }
                    clamp_cursor_scroll(
                        &mut meta.cursor,
                        &mut meta.scroll_offset,
                        n,
                        self.list_viewport_rows(),
                    );
                }
                _ => {}
            }
            if meta.cursor != prev_cursor || meta.raw_mode != prev_raw_mode {
                meta.last_max_value_scroll.set(None);
            }
            self.mode = Mode::MetaDetail(meta);
            return AppAction::Continue;
        }

        if meta.pending_g {
            meta.pending_g = false;
            if key.code == KeyCode::Char('g') && no_ctrl_alt {
                meta.cursor = 0;
                meta.value_scroll = 0;
                if meta.cursor != prev_cursor {
                    meta.last_max_value_scroll.set(None);
                }
                clamp_cursor_scroll(
                    &mut meta.cursor,
                    &mut meta.scroll_offset,
                    n,
                    self.list_viewport_rows(),
                );
                self.mode = Mode::MetaDetail(meta);
                return AppAction::Continue;
            }
            if key.code == KeyCode::Esc && no_ctrl_alt {
                self.mode = Mode::MetaDetail(meta);
                return AppAction::Continue;
            }
        }

        meta.status_msg = None;
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') if no_ctrl_alt => {
                return AppAction::Continue;
            }
            KeyCode::Char('j') | KeyCode::Down if no_ctrl_alt => {
                meta.cursor = (meta.cursor + 1).min(max_idx);
                meta.value_scroll = 0;
            }
            KeyCode::Char('k') | KeyCode::Up if no_ctrl_alt => {
                meta.cursor = meta.cursor.saturating_sub(1);
                meta.value_scroll = 0;
            }
            KeyCode::Char('J') if no_ctrl_alt => {
                if let Some(cap) = meta.last_max_value_scroll.get() {
                    meta.value_scroll = meta.value_scroll.saturating_add(3).min(cap);
                } else {
                    let est_lines = meta
                        .entries
                        .get(meta.cursor)
                        .map(|e| {
                            let s = if meta.raw_mode {
                                e.raw.as_str()
                            } else {
                                e.value.as_str()
                            };
                            s.chars().count() / 24 + 1
                        })
                        .unwrap_or(0);
                    meta.value_scroll = meta
                        .value_scroll
                        .saturating_add(3)
                        .min(est_lines.saturating_sub(1));
                }
            }
            KeyCode::Char('K') if no_ctrl_alt => {
                if let Some(cap) = meta.last_max_value_scroll.get()
                    && meta.value_scroll > cap
                {
                    meta.value_scroll = cap;
                }
                meta.value_scroll = meta.value_scroll.saturating_sub(3);
            }
            KeyCode::Char('g') if no_ctrl_alt => {
                meta.pending_g = true;
            }
            KeyCode::Home if no_ctrl_alt => {
                meta.cursor = 0;
                meta.value_scroll = 0;
            }
            KeyCode::Char('G') | KeyCode::End if no_ctrl_alt => {
                meta.cursor = max_idx;
                meta.value_scroll = 0;
            }
            KeyCode::Char('d' | 'D') if ctrl => {
                let half = (self.list_viewport_rows() / 2).max(1);
                meta.cursor = meta.cursor.saturating_add(half).min(max_idx);
                meta.value_scroll = 0;
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                let half = (self.list_viewport_rows() / 2).max(1);
                meta.cursor = meta.cursor.saturating_sub(half);
                meta.value_scroll = 0;
            }
            KeyCode::Char('f' | 'F') | KeyCode::PageDown
                if ctrl || key.code == KeyCode::PageDown =>
            {
                let full = self.list_viewport_rows().max(1);
                meta.cursor = meta.cursor.saturating_add(full).min(max_idx);
                meta.value_scroll = 0;
            }
            KeyCode::Char('b' | 'B') | KeyCode::PageUp if ctrl || key.code == KeyCode::PageUp => {
                let full = self.list_viewport_rows().max(1);
                meta.cursor = meta.cursor.saturating_sub(full);
                meta.value_scroll = 0;
            }
            KeyCode::Char('R') | KeyCode::Char('r') if no_ctrl_alt => {
                meta.raw_mode = !meta.raw_mode;
                meta.value_scroll = 0;
                meta.status_msg = Some(if meta.raw_mode {
                    "Showing raw metadata (R for Key/Value)".to_string()
                } else {
                    "Showing Key/Value view (R for raw)".to_string()
                });
            }
            KeyCode::Char('/') if no_ctrl_alt => {
                meta.search_active = true;
                meta.pre_search_cursor = Some(meta.cursor);
                meta.search_query.clear();
            }
            KeyCode::Char('n') if no_ctrl_alt => {
                if let Some(ref q) = meta.last_query.clone() {
                    let start = (meta.cursor + 1) % n.max(1);
                    if let Some(hit) = find_meta_match(&meta, q, start, true) {
                        meta.cursor = hit;
                        meta.value_scroll = 0;
                    } else {
                        meta.status_msg = Some(format!("Pattern not found: {q}"));
                    }
                }
            }
            KeyCode::Char('N') if no_ctrl_alt => {
                if let Some(ref q) = meta.last_query.clone() {
                    let start = if meta.cursor == 0 {
                        max_idx
                    } else {
                        meta.cursor - 1
                    };
                    if let Some(hit) = find_meta_match(&meta, q, start, false) {
                        meta.cursor = hit;
                        meta.value_scroll = 0;
                    } else {
                        meta.status_msg = Some(format!("Pattern not found: {q}"));
                    }
                }
            }
            KeyCode::Char('y') if no_ctrl_alt => {
                if let Some(entry) = meta.entries.get(meta.cursor) {
                    let text = if meta.raw_mode {
                        entry.raw.clone()
                    } else if entry.value.is_empty() {
                        entry.key.clone()
                    } else {
                        entry.value.clone()
                    };
                    let clip_res = ex::copy_to_clipboard(&text);
                    self.last_yanked = Some(text);
                    let msg = ex::format_clipboard_status(clip_res, &entry.key);
                    meta.status_msg = Some(msg.clone());
                    self.status_msg = Some(msg);
                }
            }
            KeyCode::Char('Y') if no_ctrl_alt => {
                let all_raw = self.table.meta_lines().join("\n");
                let clip_res = ex::copy_to_clipboard(&all_raw);
                self.last_yanked = Some(all_raw);
                let msg = ex::format_clipboard_status(clip_res, format!("{n} metadata lines"));
                meta.status_msg = Some(msg.clone());
                self.status_msg = Some(msg);
            }
            _ => {}
        }

        if meta.cursor != prev_cursor || meta.raw_mode != prev_raw_mode {
            meta.last_max_value_scroll.set(None);
            if let Some(control) = meta.row_role_control.as_mut() {
                control.clear_focus();
            }
        }
        clamp_cursor_scroll(
            &mut meta.cursor,
            &mut meta.scroll_offset,
            n,
            self.list_viewport_rows(),
        );
        self.mode = Mode::MetaDetail(meta);
        AppAction::Continue
    }

    fn open_row_detail(&mut self) {
        let Some(phys_row) = self.current_phys_row() else {
            return;
        };
        let num_cols = self.table.num_cols();
        if num_cols == 0 {
            return;
        }
        let fields = self.build_row_detail_fields(phys_row);
        let initial_col = self
            .current_phys_col()
            .unwrap_or(0)
            .min(fields.len().saturating_sub(1));
        let row_idx = if self.view().transposed {
            let has_hdr = usize::from(self.table.headers().is_some());
            self.cursor.1.saturating_sub(has_hdr)
        } else {
            self.cursor.0
        };
        let mut detail = RowDetailState {
            row_role_control: self.offers_row_roles().then(|| {
                row_roles::RowRoleControl::new(row_roles::RowRole::Data)
            }),
            row_idx,
            phys_row,
            fields,
            bio_format: self.table.bio_format(),
            vcf_dict: self.table.vcf_header_dict().map(|d| Arc::new(d.clone())),
            hide_na: self.detail_hide_na,
            expand_kv: true,
            cursor: 0,
            scroll_offset: 0,
            value_scroll: 0,
            horizontal_offset: None,
            last_max_value_scroll: std::cell::Cell::new(None),
            search_active: false,
            search_query: String::new(),
            last_query: None,
            pre_search_cursor: None,
            status_msg: None,
            pending_g: false,
        };
        let rows = detail.display_rows();
        if let Some(pos) = rows.iter().position(|r| r.col_idx == initial_col) {
            detail.cursor = pos;
        }
        clamp_detail_scroll(&mut detail, self.list_viewport_rows());
        self.mode = Mode::RowDetail(detail);
    }

    fn cursor_filter_context(&mut self) -> Option<(String, String)> {
        if self.view().transposed {
            self.status_msg = Some("Cursor filter unavailable in transposed view".to_string());
            return None;
        }
        let (vis_rows, vis_cols) = self.visible_dims();
        if vis_rows == 0 || vis_cols == 0 {
            self.status_msg = Some("No cell under cursor".to_string());
            return None;
        }
        let Some(phys_col) = self.current_phys_col() else {
            self.status_msg = Some("No column under cursor".to_string());
            return None;
        };
        let Some(col_ref) = format_col_expr_ref(phys_col, &self.table, &self.view().col_order)
        else {
            self.status_msg = Some("No column under cursor".to_string());
            return None;
        };
        let cell = self.visible_cell(self.cursor.0, self.cursor.1).into_owned();
        Some((col_ref, cell))
    }

    fn apply_cursor_eq_filter(&mut self, negate: bool) {
        let Some((col_ref, cell)) = self.cursor_filter_context() else {
            return;
        };
        let expr = if self.table.is_na(&cell) {
            if negate {
                format!("!is_na({col_ref})")
            } else {
                format!("is_na({col_ref})")
            }
        } else {
            let escaped = escape_filter_str(&cell);
            if negate {
                format!("{col_ref} != \"{escaped}\"")
            } else {
                format!("{col_ref} == \"{escaped}\"")
            }
        };
        let mut next = self.view().clone();
        match next.push_drilldown(&self.table, expr.clone()) {
            Ok(()) => {
                let rows = next.row_indices.len();
                self.push_view(next);
                let verb = if negate { "Excluded" } else { "Filtered" };
                self.status_msg = Some(format!("{verb}: {expr} ({rows} rows, Esc/q to pop)"));
            }
            Err(err) => {
                self.status_msg = Some(err.to_string());
            }
        }
    }

    fn open_cursor_cmp_filter(&mut self, op: &str) {
        let Some((col_ref, cell)) = self.cursor_filter_context() else {
            return;
        };
        let draft = format!("{col_ref} {op} ");
        self.open_filter_modal_insert(draft);
        if let Mode::FilterModal(ref mut fm) = self.mode {
            let trimmed = cell.trim();
            let val_disp = if trimmed.is_empty() { "NA" } else { trimmed };
            fm.hint_msg = Some(format!(
                "Current cell: {val_disp} — type threshold and press Enter"
            ));
        }
    }

    /// If `search` targets a specific non-transposed column that has since been hidden,
    /// returns that column's display name so navigation (`n`/`N`) and filter escalation (`g=`/`g!`)
    /// stay strictly consistent instead of silently diverging.
    pub(crate) fn hidden_search_col_name(&self, search: &LastSearch) -> Option<String> {
        if search.scope != SearchScope::CurrentCol || self.view().transposed {
            return None;
        }
        let phys = search.phys_col?;
        if self.view().col_order.contains(&phys) {
            return None;
        }
        Some(
            self.table
                .col_name(phys)
                .filter(|s| !s.is_empty())
                .map(String::from)
                .unwrap_or_else(|| format!("#{}", phys + 1)),
        )
    }

    fn resolve_search_col_ref(&self, scope: SearchScope, phys_col: Option<usize>) -> String {
        if scope == SearchScope::WholeRow {
            return "$*".to_string();
        }
        if scope == SearchScope::AllVisibleCols || self.view().transposed {
            return "$0".to_string();
        }
        phys_col
            .or_else(|| self.current_phys_col())
            .and_then(|p| format_col_expr_ref(p, &self.table, &self.view().col_order))
            .unwrap_or_else(|| "$0".to_string())
    }

    fn apply_last_search_filter(&mut self, exclude: bool) {
        let Some(last) = self.last_search.clone() else {
            self.status_msg = Some("No previous search".to_string());
            return;
        };
        if !last.exact_cell && last.query.is_empty() {
            self.status_msg = Some("No previous search".to_string());
            return;
        }
        if let Some(hidden_name) = self.hidden_search_col_name(&last) {
            self.status_msg = Some(format!(
                "Search column '{hidden_name}' is hidden — press '/' to re-search or 'u' to unhide"
            ));
            return;
        }
        let col_ref = self.resolve_search_col_ref(last.scope, last.phys_col);
        let expr = last.options.filter_expr(&last.query, &col_ref, last.exact_cell, exclude);
        match self.apply_filter_expr(expr.clone()) {
            Ok(()) => {
                if let Some(ref mut ls) = self.last_search {
                    ls.highlight_active = false;
                }
                let verb = if exclude { "Excluded" } else { "Filtered" };
                self.status_msg = Some(format!(
                    "{verb}: {expr} ({} rows, Esc/q to pop)",
                    self.view().row_indices.len()
                ));
            }
            Err(err) => {
                self.status_msg = Some(err);
            }
        }
    }

    fn escalate_last_search_to_filter(&mut self) {
        let Some(last) = self.last_search.clone() else {
            self.status_msg = Some("No previous search".to_string());
            return;
        };
        if !last.exact_cell && last.query.is_empty() {
            self.status_msg = Some("No previous search".to_string());
            return;
        }
        let col_ref = self.resolve_search_col_ref(last.scope, last.phys_col);
        let expr = last.options.filter_expr(&last.query, &col_ref, last.exact_cell, false);
        if let Some(ref mut ls) = self.last_search {
            ls.highlight_active = false;
        }
        self.open_filter_modal_insert(expr);
    }

    fn enter_search(&mut self, forward: bool, scope: SearchScope) {
        self.mode = Mode::Search(SearchState {
            forward,
            scope,
            query: String::new(),
            cursor: 0,
            match_count: 0,
            match_rank: 0,
            preview_pending: false,
            preview_revision: self.search_preview_revision,
            preview: None,
            options: SearchOptions::default(),
            origin: self.cursor,
            origin_scroll: self.scroll_offset,
            history: self.search_history.clone(),
            focus: search_prompt::Focus::Input,
        });
    }

    fn search_current_cell(&mut self, forward: bool) {
        let (vis_rows, vis_cols) = self.visible_dims();
        if vis_rows == 0 || vis_cols == 0 {
            return;
        }
        let needle = self.visible_cell(self.cursor.0, self.cursor.1).into_owned();
        let search = LastSearch {
            query: needle,
            forward,
            scope: SearchScope::CurrentCol,
            exact_cell: true,
            phys_col: self.current_phys_col(),
            highlight_active: true,
            options: SearchOptions::default(),
        };
        self.search_position = None;
        self.execute_search(&search, forward);
        self.last_search = Some(search);
        self.last_substitute_pattern = None;
    }

    pub(crate) fn clear_search_highlight(&mut self) -> bool {
        self.last_search
            .as_mut()
            .is_some_and(|search| std::mem::take(&mut search.highlight_active))
    }

    fn repeat_last_search(&mut self, reverse: bool) {
        let Some(mut last) = self.last_search.clone() else {
            self.status_msg = Some("No previous search".to_string());
            return;
        };
        last.highlight_active = true;
        let forward = if reverse { !last.forward } else { last.forward };
        let position = self.current_search_position();
        self.execute_search(&last, forward);
        self.search_position = position.map(|position| {
            let rank = if forward {
                position.rank % position.total + 1
            } else {
                (position.rank + position.total - 2) % position.total + 1
            };
            SearchPosition { rank, cursor: self.cursor, ..position }
        });
        self.last_search = Some(last);
    }

    fn current_search_position(&self) -> Option<SearchPosition> {
        self.search_position.filter(|position| {
            position.view_epoch == self.view_epoch && position.cursor == self.cursor
        })
    }

    fn execute_search(&mut self, search: &LastSearch, forward: bool) {
        if let Some(hidden_name) = self.hidden_search_col_name(search) {
            self.status_msg = Some(format!(
                "Search column '{hidden_name}' is hidden — press '/' to re-search or 'u' to unhide"
            ));
            return;
        }
        let hit = self.find_next_match(search, forward, self.cursor);
        self.commit_search_hit(search, forward, hit);
    }

    fn commit_search_hit(
        &mut self,
        search: &LastSearch,
        forward: bool,
        hit: Option<(usize, usize)>,
    ) {
        if let Some(pos) = hit {
            let wrapped = if search.scope == SearchScope::WholeRow {
                let axis = |position: (usize, usize)| if self.view().transposed { position.1 } else { position.0 };
                if forward { axis(pos) <= axis(self.cursor) } else { axis(pos) >= axis(self.cursor) }
            } else if forward {
                pos < self.cursor
            } else {
                pos > self.cursor
            };
            self.cursor = pos;
            self.clamp_cursor_and_scroll();
            self.status_msg = wrapped.then(|| {
                if forward { "Search wrapped to the top" } else { "Search wrapped to the bottom" }.into()
            });
        } else {
            self.status_msg = Some(format!("Pattern not found: {}", search.query));
        }
    }

    fn update_search_preview(&mut self, state: &mut SearchState) {
        self.search_preview_revision = self.search_preview_revision.wrapping_add(1);
        state.preview_revision = self.search_preview_revision;
        state.preview = None;
        state.preview_pending = !state.query.is_empty() && self.background_search_preview();
        state.match_count = 0;
        state.match_rank = 0;
        if !state.preview_pending {
            let dims = self.visible_dims();
            let matcher = SearchMatcher::with_options(&state.query, false, state.options);
            let count = if state.query.is_empty() { 0 } else {
                count_search_matches(&self.table, self.view(), dims, state.origin.1, &matcher, state.scope, || false)
            };
            let hit = (count > 0).then(|| {
                next_match(
                    &self.table, self.view(), dims,
                    SearchMotion { scope: state.scope, start: state.origin, forward: state.forward },
                    &matcher, || false,
                )
            }).flatten();
            self.cursor = hit.unwrap_or(state.origin);
            if hit.is_none() {
                self.scroll_offset = state.origin_scroll;
            }
            self.clamp_cursor_and_scroll();
            state.match_count = count;
            if !state.query.is_empty() {
                state.preview = Some(SearchPreview { view_epoch: self.view_epoch, hit });
            }
            if let Some(hit) = hit {
                state.match_rank = search_rank(&self.table, self.view(), dims.1, state.scope, hit, &matcher, || false);
            }
        }
    }

    #[cfg(test)]
    fn count_search_matches(&self, query: &str, scope: SearchScope) -> usize {
        count_search_matches(
            &self.table, self.view(), self.visible_dims(), self.cursor.1,
            &SearchMatcher::new(query, false), scope, || false,
        )
    }

    fn background_search_preview(&self) -> bool {
        self.background_previews
            && self.visible_dims().0.max(self.view().row_indices.len()) >= BACKGROUND_SEARCH_THRESHOLD
    }

    fn background_filter_preview(&self, rules: &[FilterRule]) -> bool {
        self.background_previews && (self.view().base_row_indices.len() >= BACKGROUND_SEARCH_THRESHOLD
            || rules.iter().any(|r| r.enabled && (r.expr.contains('@') || crate::vcf_filter::rule_body(&r.expr).is_some())))
    }

    fn find_next_match(
        &self,
        search: &LastSearch,
        forward: bool,
        start: (usize, usize),
    ) -> Option<(usize, usize)> {
        if (!search.exact_cell && search.query.is_empty()) || self.hidden_search_col_name(search).is_some() {
            return None;
        }
        let start = (start.0, self.search_display_col(search, start.1));
        next_match(
            &self.table, self.view(), self.visible_dims(),
            SearchMotion { scope: search.scope, start, forward },
            &SearchMatcher::with_options(&search.query, search.exact_cell, search.options), || false,
        )
    }
    fn search_display_col(&self, search: &LastSearch, fallback: usize) -> usize {
        if search.scope == SearchScope::CurrentCol
            && !self.view().transposed
            && let Some(phys_col) = search.phys_col
            && let Some(col) = self.view().col_order.iter().position(|&c| c == phys_col)
        {
            return col;
        }
        fallback
    }

}

struct SearchMotion {
    scope: SearchScope,
    start: (usize, usize),
    forward: bool,
}

fn next_match(
    table: &DataTable,
    view: &TableView,
    (rows, cols): (usize, usize),
    SearchMotion { scope, start, forward }: SearchMotion,
    matcher: &SearchMatcher,
    stale: impl Fn() -> bool,
) -> Option<(usize, usize)> {
    if rows == 0 || cols == 0 {
        return None;
    }
    if scope == SearchScope::WholeRow {
        return row_search::next(table, view, SearchMotion { scope, start, forward }, matcher, stale);
    }
    let start_row = start.0.min(rows - 1);
    let start_col = start.1.min(cols - 1);
    let step = |start: usize, offset: usize, len: usize| {
        if forward { (start + offset) % len } else { (start + len - offset % len) % len }
    };
    if scope == SearchScope::CurrentCol || cols == 1 {
        for offset in 1..=rows {
            if stale() {
                return None;
            }
            let row = step(start_row, offset, rows);
            if matcher.matches(&visible_cell_of(table, view, row, start_col)) {
                return Some((row, start_col));
            }
        }
        return None;
    }

    let len = rows * cols;
    let start_index = start_row * cols + start_col;
    let mut cached_row = usize::MAX;
    let mut cells = Vec::new();
    for offset in 1..=len {
        if stale() {
            return None;
        }
        let idx = step(start_index, offset, len);
        let (row, col) = (idx / cols, idx % cols);
        let matched = if view.transposed {
            matcher.matches(&visible_cell_of(table, view, row, col))
        } else {
            if row != cached_row {
                table.row_cells_into(view.row_indices[row] as usize, &mut cells);
                cached_row = row;
            }
            matcher.matches(cells[view.col_order[col]].as_ref())
        };
        if matched {
            return Some((row, col));
        }
    }
    None
}

/// Translates a live search query (smart-case regex or exact cell) into a valid filter expression.
pub fn build_search_filter_expr(
    query: &str,
    col_ref: &str,
    exact_cell: bool,
    exclude: bool,
) -> String {
    if exact_cell {
        if is_na_str(query) {
            if col_ref == "$0" {
                let op = if exclude { "!=" } else { "==" };
                return format!("{col_ref} {op} \"{}\"", escape_filter_str(query));
            }
            return if exclude {
                format!("!is_na({col_ref})")
            } else {
                format!("is_na({col_ref})")
            };
        }
        let op = if exclude { "!=" } else { "==" };
        return format!("{col_ref} {op} \"{}\"", escape_filter_str(query));
    }

    let has_upper = query.chars().any(char::is_uppercase);
    let has_regex_meta = query.chars().any(|c| {
        matches!(
            c,
            '.' | '*' | '+' | '?' | '^' | '$' | '[' | ']' | '(' | ')' | '{' | '}' | '|' | '\\'
        )
    });

    if has_upper && !has_regex_meta {
        let op = if exclude { "not in" } else { "in" };
        return format!("\"{}\" {op} {col_ref}", escape_filter_str(query));
    }

    let op = if exclude { "!~" } else { "~" };
    if Regex::new(query).is_ok() {
        let slash_escaped = escape_slash_regex(query);
        let flag = if has_upper { "" } else { "i" };
        format!("{col_ref} {op} /{slash_escaped}/{flag}")
    } else if has_upper {
        let op_in = if exclude { "not in" } else { "in" };
        format!("\"{}\" {op_in} {col_ref}", escape_filter_str(query))
    } else {
        let escaped = escape_slash_regex(&regex::escape(query));
        format!("{col_ref} {op} /{escaped}/i")
    }
}

pub(crate) fn escape_slash_regex(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut backslashes = 0usize;
    for ch in s.chars() {
        if ch == '\\' {
            backslashes += 1;
            out.push(ch);
        } else if ch == '/' {
            if backslashes.is_multiple_of(2) {
                out.push('\\');
            }
            out.push('/');
            backslashes = 0;
        } else {
            backslashes = 0;
            out.push(ch);
        }
    }
    out
}

fn grep_match_count(
    table: &DataTable,
    view: &TableView,
    pattern: &str,
    force_ci: bool,
    stale: impl Fn() -> bool + Sync,
) -> (usize, bool) {
    let matcher = SearchMatcher::new_with_force_ci(pattern, false, force_ci);
    let mut row_buf = Vec::new();
    let mut count = 0;
    for &row in view.row_indices.iter() {
        if stale() {
            break;
        }
        table.row_cells_into(row as usize, &mut row_buf);
        if view.col_order.iter().any(|&col| row_buf.get(col).is_some_and(|v| matcher.matches(v))) {
            count += 1;
        }
    }
    (count, matcher.is_literal_fallback())
}

fn count_search_matches(
    table: &DataTable,
    view: &TableView,
    (vis_rows, vis_cols): (usize, usize),
    column: usize,
    matcher: &SearchMatcher,
    scope: SearchScope,
    stale: impl Fn() -> bool + Sync,
) -> usize {
    if vis_rows == 0 || vis_cols == 0 {
        return 0;
    }
    match scope {
        SearchScope::WholeRow => {
            let records = if view.transposed {
                vis_cols.saturating_sub(usize::from(table.headers().is_some()))
            } else {
                vis_rows
            };
            row_search::count(table, view, records, matcher, stale)
        }
        SearchScope::CurrentCol => {
            let c = column.min(vis_cols - 1);
            (0..vis_rows)
                .take_while(|_| !stale())
                .filter(|&r| matcher.matches(&visible_cell_of(table, view, r, c)))
                .count()
        }
        SearchScope::AllVisibleCols if !view.transposed && view.col_order.len() > 1 => {
            let mut row_buf = Vec::new();
            let mut total = 0;
            for &phys_row in &view.row_indices[..vis_rows] {
                if stale() {
                    break;
                }
                table.row_cells_into(phys_row as usize, &mut row_buf);
                total += view.col_order.iter().filter(|&&phys_col| {
                    let val = row_buf.get(phys_col).map(|s| s.as_ref()).unwrap_or("");
                    matcher.matches(val)
                }).count();
            }
            total
        }
        SearchScope::AllVisibleCols => (0..vis_rows)
            .take_while(|_| !stale())
            .map(|r| (0..vis_cols).filter(|&c| matcher.matches(&visible_cell_of(table, view, r, c))).count())
            .sum(),
    }
}

fn search_rank(
    table: &DataTable,
    view: &TableView,
    cols: usize,
    scope: SearchScope,
    (row, col): (usize, usize),
    matcher: &SearchMatcher,
    stale: impl Fn() -> bool + Sync,
) -> usize {
    if scope == SearchScope::WholeRow && view.transposed {
        return row_search::count(table, view, col.saturating_sub(usize::from(table.headers().is_some())), matcher, stale) + 1;
    }
    let above = count_search_matches(table, view, (row, cols), col, matcher, scope, stale);
    let same_row = if scope == SearchScope::AllVisibleCols {
        (0..col).filter(|&c| matcher.matches(&visible_cell_of(table, view, row, c))).count()
    } else {
        0
    };
    above + same_row + 1
}

fn visible_cell_of<'a>(
    table: &'a DataTable,
    view: &TableView,
    vis_row: usize,
    vis_col: usize,
) -> Cow<'a, str> {
    if view.transposed {
        let Some(&phys_col) = view.col_order.get(vis_row) else {
            return Cow::Borrowed("");
        };
        let has_hdr = table.headers().is_some();
        if has_hdr && vis_col == 0 {
            return Cow::Borrowed(table.col_name(phys_col).unwrap_or(""));
        }
        let row_slot = if has_hdr { vis_col - 1 } else { vis_col };
        let Some(&phys_row) = view.row_indices.get(row_slot) else {
            return Cow::Borrowed("");
        };
        table.cell(phys_row as usize, phys_col)
    } else {
        let Some(&phys_row) = view.row_indices.get(vis_row) else {
            return Cow::Borrowed("");
        };
        let Some(&phys_col) = view.col_order.get(vis_col) else {
            return Cow::Borrowed("");
        };
        table.cell(phys_row as usize, phys_col)
    }
}

#[derive(Debug, Clone, Copy)]
enum VerticalAlign {
    Center,
    Top,
    Bottom,
}

#[derive(Debug)]
pub(crate) enum SearchMatcher {
    Exact(String),
    Regex(Regex),
    /// Invalid-regex fallback compiled via `regex::escape(query)` with case-insensitivity,
    /// avoiding per-cell `text.to_lowercase()` heap allocation.
    LiteralCIRegex(Regex),
    LiteralCIAlloc(String),
    LiteralCS(String),
}

impl SearchMatcher {
    pub(crate) fn new(query: &str, exact_cell: bool) -> Self {
        Self::new_with_force_ci(query, exact_cell, false)
    }

    pub(crate) fn new_with_force_ci(query: &str, exact_cell: bool, force_ci: bool) -> Self {
        Self::with_options(query, exact_cell, SearchOptions {
            literal: false,
            case: if force_ci { SearchCase::Insensitive } else { SearchCase::Smart },
        })
    }

    fn with_options(query: &str, exact_cell: bool, options: SearchOptions) -> Self {
        if exact_cell {
            return Self::Exact(query.to_string());
        }
        let case_insensitive = options.ignore_case(query);
        if !options.literal
            && let Ok(re) = RegexBuilder::new(query).case_insensitive(case_insensitive).build()
        {
            return Self::Regex(re);
        }
        if case_insensitive {
            match RegexBuilder::new(&regex::escape(query)).case_insensitive(true).build() {
                Ok(re) => Self::LiteralCIRegex(re),
                Err(_) => Self::LiteralCIAlloc(query.to_lowercase()),
            }
        } else {
            Self::LiteralCS(query.to_string())
        }
    }

    pub(crate) fn is_literal_fallback(&self) -> bool {
        matches!(
            self,
            Self::LiteralCIRegex(_) | Self::LiteralCIAlloc(_) | Self::LiteralCS(_)
        )
    }

    pub(super) fn find(&self, text: &str) -> Option<std::ops::Range<usize>> {
        match self {
            Self::Exact(query) => (text == query).then_some(0..text.len()),
            Self::Regex(re) | Self::LiteralCIRegex(re) => re.find(text).map(|m| m.range()),
            Self::LiteralCS(query) => text.find(query).map(|start| start..start + query.len()),
            // This fallback is used when even an escaped literal cannot be compiled.
            Self::LiteralCIAlloc(_) => self.matches(text).then_some(0..0),
        }
    }

    pub(super) fn for_each_highlight(
        &self,
        text: &str,
        visible_bytes: usize,
        mut visit: impl FnMut(std::ops::Range<usize>),
    ) {
        if visible_bytes == 0 {
            return;
        }
        match self {
            Self::Regex(re) | Self::LiteralCIRegex(re) => {
                for hit in re.find_iter(text).take_while(|hit| hit.start() < visible_bytes) {
                    if !hit.is_empty() {
                        visit(hit.range());
                    }
                }
            }
            Self::LiteralCS(query) if !query.is_empty() => {
                for (start, matched) in text
                    .match_indices(query)
                    .take_while(|(start, _)| *start < visible_bytes)
                {
                    visit(start..start + matched.len());
                }
            }
            Self::Exact(query) if text == query && !text.is_empty() => visit(0..text.len()),
            // The lowercase fallback has no reliable byte offsets into the original text.
            _ => {}
        }
    }

    fn highlight_ranges(&self, text: &str, visible_bytes: usize) -> Vec<std::ops::Range<usize>> {
        let mut ranges = Vec::new();
        self.for_each_highlight(text, visible_bytes, |range| ranges.push(range));
        ranges
    }

    pub(crate) fn matches(&self, text: &str) -> bool {
        match self {
            Self::Exact(q) => text == q,
            Self::Regex(re) | Self::LiteralCIRegex(re) => re.is_match(text),
            Self::LiteralCIAlloc(q) => text.to_lowercase().contains(q),
            Self::LiteralCS(q) => text.contains(q),
        }
    }
}

fn toggle_detail_hide_na(detail: &mut RowDetailState) {
    let selected_col = detail
        .display_rows()
        .get(detail.cursor)
        .map(|r| r.col_idx);
    detail.hide_na = !detail.hide_na;
    let rows = detail.display_rows();
    if let Some(col_idx) = selected_col
        && let Some(pos) = rows.iter().position(|r| r.col_idx == col_idx)
    {
        detail.cursor = pos;
    } else {
        detail.cursor = detail.cursor.min(rows.len().saturating_sub(1));
    }
    detail.scroll_offset = 0;
}

#[inline]
pub(crate) fn is_delete_prev_word_key(key: KeyEvent) -> bool {
    (matches!(key.code, KeyCode::Char('w' | 'W'))
        && key.modifiers.contains(KeyModifiers::CONTROL)
        && !key.modifiers.contains(KeyModifiers::ALT))
        || (key.code == KeyCode::Backspace
            && key.modifiers.contains(KeyModifiers::ALT)
            && !key.modifiers.contains(KeyModifiers::CONTROL))
}

/// Returns the byte offset of the previous Vim-style word boundary before `cursor` using
/// 3 character classes (`Space` / `Word` = alphanumeric, `_`, `$` / `Punct`).
///
/// Matches Vim's `c_CTRL-W` and ViTab's modal inputs (`prev_word_start`): skips trailing
/// whitespace, then deletes one contiguous run of either word characters or punctuation.
fn prev_word_boundary(s: &str, cursor: usize) -> usize {
    let mut pos = cursor.min(s.len());
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    if pos == 0 {
        return 0;
    }
    #[derive(PartialEq, Eq)]
    enum Class {
        Space,
        Word,
        Punct,
    }
    let classify = |ch: char| -> Class {
        if ch.is_whitespace() {
            Class::Space
        } else if ch.is_alphanumeric() || ch == '_' || ch == '$' {
            Class::Word
        } else {
            Class::Punct
        }
    };
    let mut chars = s[..pos].char_indices().rev().peekable();
    while let Some(&(_, ch)) = chars.peek() {
        if classify(ch) != Class::Space {
            break;
        }
        chars.next();
    }
    let Some((mut start, first_ch)) = chars.next() else {
        return 0;
    };
    let cls = classify(first_ch);
    for (idx, ch) in chars {
        if classify(ch) != cls {
            break;
        }
        start = idx;
    }
    start
}

/// Strips indented KV tree connectors (`"  ├─ "` / `"  └─ "`) from a `RowCompareField` name.
pub(crate) fn strip_tree_prefix(name: &str) -> &str {
    name.strip_prefix("  ├─ ")
        .or_else(|| name.strip_prefix("  └─ "))
        .unwrap_or(name)
}

/// Computes dimmed inline ghost completion `(full, suffix)` for `RowDetail` `/` search.
pub(crate) fn detail_search_ghost(
    rows: &[RowDetailDisplayRow],
    cursor: usize,
    query: &str,
) -> Option<(String, String)> {
    if query.is_empty() || rows.is_empty() {
        return None;
    }
    let n = rows.len();
    for step in 0..n {
        let r = &rows[(cursor + step) % n];
        if let Some(res) = modals::prefix_ghost_suffix(query, &r.label) {
            return Some(res);
        }
        if let Some(res) = modals::prefix_ghost_suffix(query, &r.value) {
            return Some(res);
        }
    }
    None
}

/// Computes dimmed inline ghost completion `(full, suffix)` for `RowCompare` `/` search.
pub(crate) fn compare_search_ghost(
    fields: &[RowCompareField],
    cursor: usize,
    query: &str,
) -> Option<(String, String)> {
    if query.is_empty() || fields.is_empty() {
        return None;
    }
    let n = fields.len();
    for step in 0..n {
        let f = &fields[(cursor + step) % n];
        if let Some(res) = modals::prefix_ghost_suffix(query, strip_tree_prefix(&f.name)) {
            return Some(res);
        }
        for v in &f.values {
            if let Some(res) = modals::prefix_ghost_suffix(query, v) {
                return Some(res);
            }
        }
    }
    None
}

fn jump_detail_row(
    rows: &[RowDetailDisplayRow],
    cursor: &mut usize,
    query: &str,
    forward: bool,
    include_current: bool,
) -> bool {
    jump_matching_field(
        rows.len(),
        cursor,
        query,
        forward,
        include_current,
        |idx, matcher| {
            let r = &rows[idx];
            matcher.matches(&r.label) || matcher.matches(&r.value)
        },
    )
}

fn find_meta_match(
    meta: &MetaDetailState,
    query: &str,
    start: usize,
    forward: bool,
) -> Option<usize> {
    let n = meta.entries.len();
    if n == 0 || query.is_empty() {
        return None;
    }
    let matcher = SearchMatcher::new(query, false);
    for step in 0..n {
        let idx = if forward {
            (start + step) % n
        } else {
            (start + n - (step % n)) % n
        };
        let e = &meta.entries[idx];
        let matched = if meta.raw_mode {
            matcher.matches(&e.raw)
        } else {
            matcher.matches(&e.key) || matcher.matches(&e.value) || matcher.matches(&e.raw)
        };
        if matched {
            return Some(idx);
        }
    }
    None
}

fn jump_compare_field(
    fields: &[RowCompareField],
    cursor: &mut usize,
    query: &str,
    forward: bool,
    include_current: bool,
) -> bool {
    jump_matching_field(
        fields.len(),
        cursor,
        query,
        forward,
        include_current,
        |idx, matcher| {
            let f = &fields[idx];
            matcher.matches(strip_tree_prefix(&f.name))
                || f.values.iter().any(|v| matcher.matches(v))
        },
    )
}

fn jump_matching_field(
    n: usize,
    cursor: &mut usize,
    query: &str,
    forward: bool,
    include_current: bool,
    matches_fn: impl Fn(usize, &SearchMatcher) -> bool,
) -> bool {
    if n == 0 || query.is_empty() {
        return false;
    }
    let matcher = SearchMatcher::new(query, false);
    let cur = (*cursor).min(n - 1);
    let start_step = if include_current { 0 } else { 1 };
    let end_step = if include_current { n - 1 } else { n };
    for step in start_step..=end_step {
        let idx = if forward {
            (cur + step) % n
        } else {
            (cur + n - (step % n)) % n
        };
        if matches_fn(idx, &matcher) {
            *cursor = idx;
            return true;
        }
    }
    false
}

fn clamp_detail_scroll(detail: &mut RowDetailState, viewport_rows: usize) {
    let n = detail.display_rows().len();
    clamp_cursor_scroll(&mut detail.cursor, &mut detail.scroll_offset, n, viewport_rows);
}

fn clamp_cursor_scroll(
    cursor: &mut usize,
    scroll_offset: &mut usize,
    len: usize,
    viewport_rows: usize,
) {
    if len == 0 {
        *cursor = 0;
        *scroll_offset = 0;
        return;
    }
    *cursor = (*cursor).min(len - 1);
    if *cursor < *scroll_offset {
        *scroll_offset = *cursor;
    }
    let vp = viewport_rows.max(1);
    if *cursor >= *scroll_offset + vp {
        *scroll_offset = *cursor - vp + 1;
    }
}

pub(crate) fn prev_char_boundary(s: &str, idx: usize) -> usize {
    if idx == 0 || s.is_empty() {
        return 0;
    }
    let mut i = idx.min(s.len()) - 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

pub(crate) fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

enum TtyOutput {
    Stdout(io::Stdout),
    #[cfg(unix)]
    DevTty(std::fs::File),
}

impl TtyOutput {
    fn open() -> io::Result<Self> {
        if io::stdout().is_terminal() {
            return Ok(Self::Stdout(io::stdout()));
        }
        #[cfg(unix)]
        {
            let tty = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open("/dev/tty")?;
            Ok(Self::DevTty(tty))
        }
        #[cfg(not(unix))]
        {
            Ok(Self::Stdout(io::stdout()))
        }
    }
}

impl io::Write for TtyOutput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Self::Stdout(out) => out.write(buf),
            #[cfg(unix)]
            Self::DevTty(file) => file.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Self::Stdout(out) => out.flush(),
            #[cfg(unix)]
            Self::DevTty(file) => file.flush(),
        }
    }
}

struct TerminalOutput {
    tty: TtyOutput,
    basic_palette: Option<(Vec<u8>, Vec<u8>)>,
}

impl io::Write for TerminalOutput {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if let Some((pending, _)) = &mut self.basic_palette {
            pending.extend_from_slice(buf);
            Ok(buf.len())
        } else {
            self.tty.write(buf)
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        if let Some((pending, encoded)) = &mut self.basic_palette {
            theme::encode_basic_palette(pending, encoded);
            pending.clear();
            self.tty.write_all(encoded)?;
        }
        self.tty.flush()
    }
}

struct TerminalSession {
    terminal: Terminal<CrosstermBackend<TerminalOutput>>,
}

thread_local! {
    static TUI_OWNS_TERMINAL: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

impl TerminalSession {
    fn enter() -> io::Result<Self> {
        let out = TtyOutput::open()?;
        // When stdin was piped (and already read to EOF by main), reattach fd 0 to the
        // controlling PTY on Unix so crossterm's raw mode and mio/kqueue event reader receive
        // keyboard input. Prefer duplicating an already-open readable TTY fd (stdout/stderr)
        // because macOS kqueue rejects EVFILT_READ on `/dev/tty` with EINVAL, whereas the
        // actual PTY slave fd (`/dev/ttysXXX`) works identically to normal interactive launch.
        #[cfg(unix)]
        if !io::stdin().is_terminal() {
            use std::os::fd::AsRawFd;
            let is_readable_fd = |fd: libc::c_int| -> bool {
                // SAFETY: `F_GETFL` takes no extra arguments and safely queries fd flags.
                let flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
                flags >= 0
                    && matches!(
                        flags & libc::O_ACCMODE,
                        libc::O_RDONLY | libc::O_RDWR
                    )
            };
            let source_fd = if io::stdout().is_terminal() && is_readable_fd(libc::STDOUT_FILENO) {
                Some((libc::STDOUT_FILENO, None))
            } else if io::stderr().is_terminal() && is_readable_fd(libc::STDERR_FILENO) {
                Some((libc::STDERR_FILENO, None))
            } else {
                let tty = std::fs::OpenOptions::new().read(true).open("/dev/tty")?;
                let fd = tty.as_raw_fd();
                Some((fd, Some(tty)))
            };
            if let Some((fd, keep_alive)) = source_fd {
                if fd == libc::STDIN_FILENO {
                    // Process was launched with fd 0 closed (`0<&-`) so opening `/dev/tty`
                    // directly assigned fd 0; do NOT drop `keep_alive` or fd 0 would close (M4).
                    std::mem::forget(keep_alive);
                } else {
                    loop {
                        // SAFETY: `fd` is a valid open TTY descriptor and `STDIN_FILENO` has
                        // already been drained to EOF before entering the interactive TUI.
                        let rc = unsafe { libc::dup2(fd, libc::STDIN_FILENO) };
                        if rc >= 0 {
                            break;
                        }
                        let err = io::Error::last_os_error();
                        if err.kind() != io::ErrorKind::Interrupted {
                            return Err(err);
                        }
                    }
                }
            }
        }
        enable_raw_mode()?;
        TUI_OWNS_TERMINAL.set(true);
        let backend = CrosstermBackend::new(TerminalOutput {
            tty: out,
            basic_palette: theme::is_basic_16color_term().then(|| (Vec::new(), Vec::new())),
        });
        let terminal = match Terminal::new(backend) {
            Ok(t) => t,
            Err(err) => {
                let _ = disable_raw_mode();
                TUI_OWNS_TERMINAL.set(false);
                return Err(err);
            }
        };
        let mut session = Self { terminal };
        crossterm::execute!(session.terminal.backend_mut(), EnterAlternateScreen)?;
        Ok(session)
    }
}

impl Drop for TerminalSession {
    fn drop(&mut self) {
        let _ = disable_raw_mode();
        let _ = crossterm::execute!(
            self.terminal.backend_mut(),
            LeaveAlternateScreen,
            crossterm::cursor::Show
        );
        let _ = self.terminal.show_cursor();
        TUI_OWNS_TERMINAL.set(false);
    }
}

/// Runs the interactive Ratatui event loop until the user quits (`:q`, `:wq`, etc.).
///
/// Uses `/dev/tty` automatically when stdin was piped so `cmd | vitab` remains interactive, and
/// restores raw mode and the alternate screen via an RAII drop guard even on panic.
/// Detects whether the terminal prefers a light color theme from `VITAB_THEME` or `COLORFGBG`.
pub fn detect_light_theme_from_env() -> bool {
    if let Ok(val) = std::env::var("VITAB_THEME") {
        match val.trim().to_ascii_lowercase().as_str() {
            "light" => return true,
            "dark" => return false,
            _ => {}
        }
    }
    if let Ok(fgbg) = std::env::var("COLORFGBG")
        && let Some(bg_str) = fgbg.rsplit(';').next()
        && let Ok(bg) = bg_str.trim().parse::<u8>()
    {
        // Standard ANSI/Solarized COLORFGBG: 7 (white) and 9..=15 (bright colors/white) are light.
        return bg == 7 || (9..=15).contains(&bg);
    }
    false
}

fn install_tui_panic_hook() {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(|| {
        let prev = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            // Only the UI thread owns the active terminal. A failed background
            // preview must not change raw mode or close its alternate screen.
            if TUI_OWNS_TERMINAL.try_with(std::cell::Cell::get).unwrap_or(false) {
                let _ = disable_raw_mode();
                if let Ok(mut tty) = TtyOutput::open() {
                    let _ = crossterm::execute!(tty, LeaveAlternateScreen, crossterm::cursor::Show);
                }
            }
            prev(info);
        }));
    });
}

pub fn run_tui(mut app: App) -> io::Result<()> {
    install_tui_panic_hook();
    let mut session = TerminalSession::enter()?;
    session.terminal.hide_cursor()?;
    session.terminal.clear()?;

    let sync_viewport = |app: &mut App, term_w: u16, term_h: u16| {
        app.sync_table_viewports(term_w, term_h);
    };

    let mut worker = match preview::Worker::start() {
        Ok(worker) => Some(worker),
        Err(error) => {
            app.status_msg = Some(format!("Could not start background preview: {error}"));
            None
        }
    };
    app.background_previews = worker.is_some();
    if let Some(diff) = app.file_diff.as_mut() {
        diff.right.background_previews = worker.is_some();
    }
    let mut redraw = true;
    let mut preview_right = false;
    let mut preview_comparison = false;
    loop {
        let active = app.active_table_mut();
        if active.yank_flash.is_some() && active.active_yank_flash(Instant::now()).is_none() {
            active.yank_flash = None;
            redraw = true;
        }
        let size = session.terminal.size()?;
        let mut term_w = size.width;
        let mut term_h = size.height;
        sync_viewport(&mut app, term_w, term_h);

        if redraw {
            session.terminal.draw(|frame| render::draw(frame, &app))?;
            app.active_table_mut().search_frame_drawn();
        }
        let right = app.active_right();
        let comparing = app.file_diff.is_some();
        if right != preview_right || comparing != preview_comparison {
            if let Some(worker) = worker.as_mut() {
                worker.invalidate();
            }
            preview_right = right;
            preview_comparison = comparing;
        }
        if worker.as_mut().is_some_and(|worker| worker.tick(app.active_table_mut())) {
            redraw = true;
            continue;
        }
        let now = Instant::now();
        let flash_wait = app.active_table_mut().yank_flash.as_ref().map(|flash| flash.until.saturating_duration_since(now));
        let poll_for = if worker.as_ref().is_some_and(preview::Worker::pending) {
            Some(flash_wait.map_or(Duration::from_millis(16), |wait| wait.min(Duration::from_millis(16))))
        } else {
            flash_wait
        };
        if let Some(timeout) = poll_for && !event::poll(timeout)? {
            redraw = false;
            continue;
        }

        redraw = true;
        match event::read()? {
            Event::Key(key) => {
                let mut action = app.handle_key(key);
                sync_viewport(&mut app, term_w, term_h);
                // Drain a small batch of immediately queued key events for snappy rapid scrolling.
                for _ in 0..16 {
                    if action != AppAction::Continue || !event::poll(Duration::ZERO)? {
                        break;
                    }
                    match event::read()? {
                        Event::Key(next_key) => {
                            action = app.handle_key(next_key);
                            sync_viewport(&mut app, term_w, term_h);
                        }
                        Event::Resize(w, h) => {
                            term_w = w;
                            term_h = h;
                            sync_viewport(&mut app, term_w, term_h);
                        }
                        _ => {}
                    }
                }
                match action {
                    AppAction::Quit => break,
                    AppAction::EditInVim { scope, line } => {
                        if let Some(worker) = worker.as_mut() {
                            worker.invalidate();
                        }
                        editor::edit_in_vim(&mut app, &mut session, scope, line)?;
                    }
                    _ => {}
                }
            }
            Event::Resize(w, h) => {
                term_w = w;
                term_h = h;
                sync_viewport(&mut app, term_w, term_h);
            }
            _ => {}
        }
    }

    Ok(())
}

pub use crate::table::is_col_mostly_numeric;

/// Resolves a [`ColRef`] to its physical column index in `table` given the active `col_order`.
pub(crate) fn resolve_col_ref_to_phys(
    col: &ColRef,
    table: &DataTable,
    col_order: &[usize],
) -> Option<usize> {
    match col {
        ColRef::Index(idx) => idx.checked_sub(1).and_then(|i| col_order.get(i).copied()),
        ColRef::Last => col_order.last().copied(),
        ColRef::Name(name) => table.resolve_col_by_name(name, col_order),
        ColRef::WholeRow | ColRef::RowText => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{DataTable, LoadOptions};
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn key(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::NONE)
    }

    fn ctrl(c: char) -> KeyEvent {
        KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL)
    }

    fn enter() -> KeyEvent {
        KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)
    }

    fn esc() -> KeyEvent {
        KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)
    }

    fn tab() -> KeyEvent {
        KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE)
    }

    fn make_table(tsv: &[u8]) -> DataTable {
        DataTable::from_reader(
            tsv,
            false,
            LoadOptions {
                delimiter: b'\t',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap()
    }

    #[test]
    fn vim_motions_count_prefix_and_empty_table_safety() {
        let t = make_table(b"a\tb\tc\n1\tNA\t3\n4\t5\t6\n");
        let mut app = App::new(t, None, None);
        app.handle_key(key('w')); // skips NA at col 1, lands on col 2
        assert_eq!(app.cursor, (0, 2));
        app.handle_key(key('0'));
        assert_eq!(app.cursor, (0, 0));
        app.handle_key(key('G'));
        assert_eq!(app.cursor.0, 1);

        // Empty table safety: must not panic
        let empty = make_table(b"a\tb\n");
        let mut eapp = App::new(empty, None, None);
        for k in [key('j'), key('k'), key('G'), key('w'), enter()] {
            eapp.handle_key(k);
        }
        assert_eq!(eapp.cursor, (0, 0));

        for k in [
            key('b'),
            key('e'),
            key('^'),
            key('$'),
            key('H'),
            key('M'),
            key('L'),
            key('v'),
            esc(),
            key('V'),
            esc(),
            key(' '),
            key('*'),
            key('#'),
            key('n'),
            key('N'),
            key('0'),
        ] {
            eapp.handle_key(k);
        }
        assert_eq!(eapp.cursor, (0, 0));
    }

    #[test]
    fn numeric_counts_paging_screen_anchors_and_word_motions() {
        let mut tsv = String::from("c1\tc2\tc3\tc4\n");
        for i in 0..30 {
            tsv.push_str(&format!("r{i}\tNA\tv{i}\tx{i}\n"));
        }
        let t = make_table(tsv.as_bytes());
        let mut app = App::new(t, None, None);
        app.viewport_rows = 10;

        // Count prefix motions
        app.handle_key(key('2'));
        app.handle_key(key('l'));
        assert_eq!(app.cursor, (0, 2));
        app.handle_key(key('b'));
        assert_eq!(app.cursor, (0, 0));
        app.handle_key(key('2'));
        app.handle_key(key('w'));
        assert_eq!(app.cursor, (0, 3));
        app.handle_key(key('b'));
        assert_eq!(app.cursor, (0, 2));

        // ^ and $
        app.handle_key(key('$'));
        assert_eq!(app.cursor.1, 3);
        app.handle_key(key('^'));
        assert_eq!(app.cursor.1, 0);

        // 15G, gg, 5gg
        app.handle_key(key('1'));
        app.handle_key(key('5'));
        app.handle_key(key('G'));
        assert_eq!(app.cursor.0, 14);
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        assert_eq!(app.cursor.0, 0);
        app.handle_key(key('5'));
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        assert_eq!(app.cursor.0, 4);

        // Ctrl+d / Ctrl+u / Ctrl+f / Ctrl+b
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        app.handle_key(ctrl('d'));
        assert_eq!(app.cursor.0, 5);
        app.handle_key(ctrl('f'));
        assert_eq!(app.cursor.0, 15);
        app.handle_key(ctrl('u'));
        assert_eq!(app.cursor.0, 10);
        app.handle_key(ctrl('b'));
        assert_eq!(app.cursor.0, 0);

        // H / M / L within viewport with scrolloff = 3
        app.handle_key(key('L'));
        assert_eq!(app.cursor.0, 9);
        assert_eq!(app.scroll_offset.0, 3);
        app.handle_key(key('M'));
        assert_eq!(app.cursor.0, 7);
        app.handle_key(key('H'));
        assert_eq!(app.cursor.0, 3);
        assert_eq!(app.scroll_offset.0, 0);
        app.handle_key(key('H'));
        assert_eq!(app.cursor.0, 0);
    }

    #[test]
    fn enter_on_main_row_opens_transposed_detail_and_q_closes_or_pops_drilldown() {
        let t = make_table(b"gene\tcall\nMTOR\tsomatic\nMTOR\tgermline\nTP73\tgermline\n");
        let mut app = App::new(t, None, None);
        // Main table Enter -> opens single-row transposed detail view
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::RowDetail(_)));
        assert_eq!(app.handle_key(key('q')), AppAction::Continue); // closes RowDetail
        assert!(matches!(app.mode, Mode::Normal));
        assert!(!app.history.can_undo()); // Closing RowDetail did not push onto HistoryStack
        // Root table q stays open (quit requires :q)
        assert_eq!(app.handle_key(key('q')), AppAction::Continue);
    }

    #[test]
    fn row_detail_navigation_search_and_copy() {
        let t = make_table(b"gene\tchrom\tmaf\tnote\nMTOR\t1\t0.42\tmissense\n");
        let mut app = App::new(t, None, None);
        app.handle_key(key('l')); // focus chrom (col 1)
        app.handle_key(enter());
        if let Mode::RowDetail(ref d) = app.mode {
            assert_eq!(d.cursor, 1);
            assert_eq!(d.fields.len(), 4);
        } else {
            panic!("expected RowDetail");
        }

        // Navigate and search field inside RowDetail
        app.handle_key(key('/'));
        for c in "miss".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        if let Mode::RowDetail(ref d) = app.mode {
            assert_eq!(d.cursor, 3);
            assert!(!d.search_active);
        } else {
            panic!("expected RowDetail");
        }

        // Copy field value with y
        app.handle_key(key('y'));
        assert_eq!(app.last_yanked.as_deref(), Some("missense"));

        // Esc closes without pushing history
        app.handle_key(esc());
        assert!(matches!(app.mode, Mode::Normal));
        assert!(!app.history.can_undo());
    }

    #[test]
    fn drilldown_q_pops_even_past_16_frame_cache_and_root_q_is_noop() {
        let mut tsv = String::from("k\tv\n");
        for i in 0..25 {
            tsv.push_str(&format!("{i}\ta\n"));
        }
        let t = make_table(tsv.as_bytes());
        let mut app = App::new(t, None, None);

        // Push a drill-down layer, then push 18 unrelated edits so parent exceeds 16-frame cache
        let mut dd = app.view().clone();
        dd.push_drilldown(&app.table, "$k == \"5\"".to_string())
            .unwrap();
        app.push_view(dd);
        assert_eq!(app.view().row_indices.len(), 1);

        for i in 0..18 {
            let mut next = app.view().clone();
            next.wrap = i % 2 == 0;
            app.push_view(next);
        }
        assert_eq!(app.history.drilldown_depth(), 1);

        // q pops drill-down using pop_drilldown_with_table -> recomputes evicted parent!
        assert_eq!(app.handle_key(key('q')), AppAction::Continue);
        assert_eq!(app.history.drilldown_depth(), 0);
        assert_eq!(app.view().row_indices.len(), 25);

        // Undo / Ctrl+r still work cleanly
        app.handle_key(key('u'));
        assert_eq!(app.view().row_indices.len(), 1);
        app.handle_key(ctrl('r'));
        assert_eq!(app.view().row_indices.len(), 25);

        // Root q does not quit
        assert_eq!(app.handle_key(key('q')), AppAction::Continue);
    }

    #[test]
    fn search_enter_reuses_only_a_current_completed_preview() {
        for stale in [false, true] {
            let mut app = App::new(make_table(b"value\nother\nhit\n"), None, None);
            app.enter_search(true, SearchScope::CurrentCol);
            let Mode::Search(state) = &mut app.mode else {
                panic!("expected search mode");
            };
            state.query = "hit".into();
            // A synthetic completed miss distinguishes result reuse from rescanning the table.
            state.preview = Some(SearchPreview {
                view_epoch: app.view_epoch.wrapping_add(u64::from(stale)),
                hit: None,
            });

            app.handle_key(enter());
            if stale {
                assert_eq!(app.cursor, (1, 0));
            } else {
                assert_eq!(app.cursor, (0, 0));
                assert_eq!(app.status_msg.as_deref(), Some("Pattern not found: hit"));
            }
        }
    }

    #[test]
    fn editing_search_invalidates_completed_hit_before_enter() {
        let mut input = String::from("value\nfirst\n");
        input.push_str(&"other\n".repeat(BACKGROUND_SEARCH_THRESHOLD));
        input.push_str("hit\n");
        let mut app = App::new(make_table(input.as_bytes()), None, None);
        app.background_previews = true;
        app.enter_search(true, SearchScope::CurrentCol);
        let Mode::Search(state) = &mut app.mode else {
            panic!("expected search mode");
        };
        state.query = "hi".into();
        state.cursor = state.query.len();
        state.preview = Some(SearchPreview {
            view_epoch: app.view_epoch,
            hit: Some((0, 0)),
        });

        app.handle_key(key('t'));
        app.handle_key(enter());
        assert_eq!(app.cursor, (BACKGROUND_SEARCH_THRESHOLD + 1, 0));
    }

    #[test]
    fn keyboard_search_wrap_and_history_navigation_report_the_result() {
        let mut app = App::new(make_table(b"value\nhit\nother\nhit\n"), None, None);
        app.handle_key(key('G'));
        app.handle_key(key('/'));
        for ch in "hit".chars() {
            app.handle_key(key(ch));
        }
        app.handle_key(enter());
        assert_eq!(app.cursor, (0, 0));
        assert_eq!(app.status_msg.as_deref(), Some("Search wrapped to the top"));

        app.apply_filter_expr("$value == hit".into()).unwrap();
        let label = app.history.current_label().to_owned();
        assert!(label.contains("filter"), "{label}");
        app.handle_key(key('u'));
        assert_eq!(app.view().row_indices.len(), 3);
        assert_eq!(
            app.status_msg.as_deref(),
            Some(format!("Undone: {label} [step 0/1] (Ctrl+r to redo)").as_str()),
        );
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(app.view().row_indices.len(), 2);
        assert_eq!(
            app.status_msg.as_deref(),
            Some(format!("Redone: {label} [step 1/1] (u to undo)").as_str()),
        );
    }

    #[test]
    fn search_preview_modes_and_cancel_restore_the_origin() {
        let table = make_table(b"value\nfooX\nfoo.\nFOO.\n");
        let mut app = App::new(table, None, None);
        app.handle_key(key('/'));
        for c in "foo.".chars() {
            app.handle_key(key(c));
        }
        assert!(matches!(&app.mode, Mode::Search(state) if state.match_count == 3));
        assert_eq!(app.cursor, (1, 0));
        assert!(matches!(&app.mode, Mode::Search(state) if state.match_rank == 2));
        let alt = |code| KeyEvent::new(KeyCode::Char(code), KeyModifiers::ALT);
        app.handle_key(alt('r'));
        assert!(matches!(&app.mode, Mode::Search(state) if state.match_count == 2));
        app.handle_key(alt('c'));
        assert!(matches!(&app.mode, Mode::Search(state) if state.match_count == 1));
        app.handle_key(alt('c'));
        assert!(matches!(&app.mode, Mode::Search(state) if state.match_count == 2));
        app.handle_key(esc());
        assert_eq!(app.cursor, (0, 0));
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn search_scope_selection_updates_counts_only_on_confirmation() {
        let table = make_table(b"a\tb\nfoo\tfoo\nbar\tfoo\n");
        let mut app = App::new(table, None, None);
        let arrow = |code| KeyEvent::new(code, KeyModifiers::NONE);
        for ch in "/foo".chars() {
            app.handle_key(key(ch));
        }
        assert!(matches!(&app.mode, Mode::Search(s) if s.scope == SearchScope::AllVisibleCols && s.match_count == 3));
        app.handle_key(arrow(KeyCode::Up));
        app.handle_key(arrow(KeyCode::Right));
        assert!(matches!(&app.mode, Mode::Search(s) if s.scope == SearchScope::AllVisibleCols && s.match_count == 3));
        app.handle_key(enter());
        assert!(matches!(&app.mode, Mode::Search(s) if s.scope == SearchScope::WholeRow && s.match_count == 2));
        app.handle_key(arrow(KeyCode::Up));
        app.handle_key(arrow(KeyCode::Left));
        app.handle_key(arrow(KeyCode::Left));
        app.handle_key(arrow(KeyCode::Down));
        assert!(matches!(&app.mode, Mode::Search(s) if s.scope == SearchScope::CurrentCol && s.match_count == 1));
    }

    #[test]
    fn search_history_picker_leaves_the_draft_in_place_until_confirmation() {
        use search_prompt::Focus;

        let mut app = App::new(make_table(b"a\nfirst\nlast\n"), None, None);
        app.search_history = vec!["first".into(), "last".into()];
        for ch in "/草稿".chars() {
            app.handle_key(key(ch));
        }
        let arrow = |code| KeyEvent::new(code, KeyModifiers::NONE);
        app.handle_key(arrow(KeyCode::Left));
        app.handle_key(arrow(KeyCode::Down));
        assert!(matches!(&app.mode, Mode::Search(s) if s.focus == Focus::Recent(0)
            && s.query == "草稿" && s.cursor == "草".len()));
        app.handle_key(arrow(KeyCode::Down));
        app.handle_key(esc());
        assert!(matches!(&app.mode, Mode::Search(s) if s.focus == Focus::Input
            && s.query == "草稿" && s.cursor == "草".len()));

        app.handle_key(arrow(KeyCode::Down));
        app.handle_key(enter());
        assert!(matches!(&app.mode, Mode::Search(s) if s.focus == Focus::Input && s.query == "last"));
        assert!(app.last_search.is_none());
    }

    #[test]
    fn search_completion_uses_origin_column_and_inserts_literal_values() {
        use search_prompt::Focus;

        let mut app = App::new(make_table(b"a\tb\noff\tneedle-other\nneedle.1\tx\nneedleX1\ty\n"), None, None);
        for ch in "/needle".chars() {
            app.handle_key(key(ch));
        }
        assert_eq!(app.cursor, (0, 1));
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(matches!(&app.mode, Mode::Search(s) if s.query == "needle"));
        app.handle_key(tab());
        assert!(matches!(&app.mode, Mode::Search(s) if matches!(s.focus, Focus::Completion { .. })));
        app.handle_key(enter());
        assert!(matches!(&app.mode, Mode::Search(s) if s.query == r"needle\.1" && s.match_count == 1));
        assert_eq!(app.cursor, (1, 0));
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn right_arrow_does_not_accept_a_ghost_from_a_previous_rendered_draft() {
        let mut app = App::new(make_table(b"a\nalpha\n"), None, None);
        for ch in "/a".chars() {
            app.handle_key(key(ch));
        }
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(80, 20)).unwrap();
        terminal.draw(|frame| render::draw(frame, &app)).unwrap();
        app.handle_key(key('l'));
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(matches!(&app.mode, Mode::Search(s) if s.query == "al"));

        terminal.draw(|frame| render::draw(frame, &app)).unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(matches!(&app.mode, Mode::Search(s) if s.query == "alpha"));
    }

    #[test]
    fn resizing_hides_picker_without_executing_its_pending_selection() {
        use search_prompt::Focus;

        let mut app = App::new(make_table(b"a\tb\nsomatoform\thomozygous\n"), None, None);
        for ch in "/soma.*homo".chars() {
            app.handle_key(key(ch));
        }
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        app.sync_viewport_for_size(18, 6);
        app.handle_key(enter());
        assert!(matches!(&app.mode, Mode::Search(s) if s.focus == Focus::Input
            && s.scope == SearchScope::AllVisibleCols && s.query == "soma.*homo"));
        assert!(app.last_search.is_none());

        app.sync_viewport_for_size(80, 24);
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        app.sync_viewport_for_size(18, 6);
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(18, 6)).unwrap();
        terminal.draw(|frame| render::draw(frame, &app)).unwrap();
        app.search_frame_drawn();
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.last_search.as_ref().unwrap().scope, SearchScope::AllVisibleCols);
    }

    #[test]
    fn restoring_columns_uses_old_positions_until_the_visible_order_changes() {
        let mut app = App::new(make_table(b"a\tb\tc\td\n1\t2\t3\t4\n"), None, None);
        app.cursor.1 = 1;
        app.handle_key(key('-'));
        assert_eq!(app.view().col_order, [0, 2, 3]);
        // Other view edits can evict the hide operation from bounded undo history.
        for _ in 0..205 {
            app.push_view(app.view().clone());
        }
        app.handle_key(key('_'));
        app.handle_key(enter());
        assert_eq!(app.view().col_order, [0, 1, 2, 3]);
        assert_eq!(app.cursor.1, 1);

        app.handle_key(key('-'));
        let mut reordered = app.view().clone();
        reordered.apply_col_order(&app.table, vec![3, 0, 2]).unwrap();
        app.push_view(reordered);
        app.handle_key(key('_'));
        app.handle_key(enter());
        assert_eq!(app.view().col_order, [3, 0, 2, 1]);
        app.handle_key(key('u'));
        app.handle_key(key('u'));
        app.handle_key(key('_'));
        app.handle_key(enter());
        assert_eq!(app.view().col_order, [0, 1, 2, 3]);
    }

    #[test]
    fn cli_explains_unreplayable_restoration_after_a_fixed_positional_cut() {
        let raw = DataTable::from_owned(None, vec![vec!["a".into(), "b".into()]], b'\t', None);
        let ops = [
            crate::ops::PipelineOp::Cut(crate::ops::parse_cut_spec("1").unwrap()),
            crate::ops::PipelineOp::Head(1),
        ];
        let (table, view, _) = crate::ops::run_pipeline(raw, &ops).unwrap();
        let mut app = App::new(table, None, None);
        app.push_startup_view(view);
        app.handle_key(key('_'));
        app.handle_key(enter());
        assert_eq!(app.view().col_order, [0, 1]);
        assert!(ex::execute_ex_command(&mut app, "cli").unwrap_err().contains("restored columns"));
    }

    #[test]
    fn plus_clears_only_current_column_and_underscore_restores_a_choice() {
        let mut app = App::new(
            make_table(b"kind\tgroup\tx\ty\na\tone\tp\tq\nb\tone\tr\ts\nc\ttwo\tt\tu\n"),
            None, None,
        );
        app.handle_key(key('='));
        app.apply_filter_expr("$group == one".into()).unwrap();
        app.apply_filter_expr("$kind != c || $group == two".into()).unwrap();
        assert_eq!(&*app.view().row_indices, &[0]);
        app.handle_key(key('+'));
        assert_eq!(&*app.view().row_indices, &[0, 1]);
        assert_eq!(app.view().filter_rules.len(), 2);
        assert!(app.status_msg.as_ref().unwrap().contains("shared filters"));
        app.handle_key(key('u'));
        assert_eq!(&*app.view().row_indices, &[0]);
        app.handle_key(key('+'));

        app.cursor.1 = 2;
        app.handle_key(key('-'));
        app.handle_key(key('-'));
        assert_eq!(app.view().col_order, [0, 1]);
        app.handle_key(key('_'));
        assert!(matches!(app.mode, Mode::RestoreColumns(_)));
        app.handle_key(key(' '));
        app.handle_key(key('j'));
        app.handle_key(key(' '));
        app.handle_key(enter());
        assert_eq!(app.view().col_order, [0, 1, 2, 3]);
        assert_eq!(&*app.view().row_indices, &[0, 1]);
        app.handle_key(key('u'));
        assert_eq!(app.view().col_order, [0, 1]);
    }

    #[test]
    fn auto_parsed_terminal_output_does_not_expose_synthetic_rows_as_source_records() {
        let table = DataTable::from_stdin_auto(
            b"total 0\n-rw-r--r-- 1 user staff 0 Dec 9 08:30 file.txt\n".as_slice(),
            false,
            LoadOptions::default(),
            false,
        ).unwrap();
        assert_eq!(table.col_name(0), Some("PERMS"));
        let mut app = App::new(table, None, None);
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::RowDetail(ref detail) if detail.row_role_control.is_none()));
    }

    #[test]
    fn row_details_change_header_and_restore_source_roles_and_history() {
        let mut app = App::new(
            make_table(b"## report\n\ninitial\tamount\ngene\tscore\nB\t2\nA\t1\n"),
            None, None,
        );
        app.apply_filter_expr("$amount != 3".into()).unwrap();
        app.handle_key(enter());
        app.handle_key(tab());
        app.handle_key(enter());
        assert_eq!(app.table.col_name(0), Some("gene"));
        assert_eq!(app.table.meta_lines(), ["## report", "initial\tamount"]);
        assert_eq!(app.table.num_rows(), 2);
        assert!(app.history.has_unsaved_export());
        assert!(app.view().filter_rules[0].expr.contains("$score"));
        // Promote the earlier metadata record and recover the old headers as ordinary data.
        assert!(app.open_meta_detail());
        app.handle_key(tab());
        app.handle_key(enter());
        assert_eq!(app.table.col_name(0), Some("## report"));
        assert!(app.table.meta_lines().is_empty());
        assert_eq!(app.table.cell(1, 0), "initial");
        assert_eq!(app.table.cell(2, 0), "gene");

        // Enter on the current header opens statistics and exposes the demotion.
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::SummaryModal(_)));
        app.handle_key(tab());
        app.handle_key(enter());
        assert!(app.table.headers().is_none());
        assert_eq!(app.table.cell(0, 0), "## report");

        app.handle_key(key('u'));
        assert_eq!(app.table.col_name(0), Some("## report"));
        app.handle_key(key('u'));
        assert_eq!(app.table.col_name(0), Some("gene"));
        assert_eq!(app.table.meta_lines(), ["## report", "initial\tamount"]);
        app.handle_key(key('u'));
        assert_eq!(app.table.col_name(0), Some("initial"));
        assert_eq!(app.table.meta_lines(), ["## report"]);

        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert_eq!(app.table.col_name(0), Some("gene"));
    }

    #[test]
    fn misdetected_header_can_become_metadata_then_the_real_header_can_be_selected() {
        let mut app = App::new(
            make_table(b"No of Samples = 239\t\nStudy_ID\tLabel\nC2321014\tvalue\n"),
            None,
            None,
        );
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        app.handle_key(up);
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::SummaryModal(_)));
        app.handle_key(tab());
        app.handle_key(tab());
        app.handle_key(enter());

        assert!(app.table.headers().is_none());
        assert_eq!(app.table.meta_lines(), ["No of Samples = 239\t"]);
        assert_eq!(app.table.cell(0, 0), "Study_ID");
        assert_eq!(app.table_focus, TableFocus::Data);
        app.handle_key(enter());
        app.handle_key(tab());
        app.handle_key(enter());
        assert_eq!(app.table.col_name(0), Some("Study_ID"));
        assert_eq!(app.table.meta_lines(), ["No of Samples = 239\t"]);
        assert_eq!(app.table.cell(0, 0), "C2321014");

        app.handle_key(key('u'));
        app.handle_key(key('u'));
        assert_eq!(app.table.col_name(0), Some("No of Samples = 239"));
        assert!(app.table.meta_lines().is_empty());
    }

    #[test]
    fn metadata_and_data_can_be_reclassified_even_with_no_table_rows_left() {
        let mut app = App::new(
            make_table(b"## report\n## notes\nid\tscore\nA\t1\nB\t2\n"),
            None,
            None,
        );
        let up = KeyEvent::new(KeyCode::Up, KeyModifiers::NONE);
        let right = KeyEvent::new(KeyCode::Right, KeyModifiers::NONE);
        assert!(app.open_meta_detail());
        app.handle_key(key('j'));
        app.handle_key(tab());
        app.handle_key(tab());
        app.handle_key(enter());
        assert_eq!(app.table.meta_lines(), ["## report"]);
        assert!(app.table.headers().is_none());
        assert_eq!(app.table.cell(0, 0), "## notes");
        assert_eq!(app.table.cell(1, 0), "id");
        app.handle_key(key('u'));
        assert_eq!(app.table.col_name(0), Some("id"));

        app.handle_key(enter());
        app.handle_key(tab()); // Arm a role on A, then browse to B with Right.
        app.handle_key(right);
        assert!(matches!(app.mode, Mode::RowDetail(ref detail) if detail.phys_row == 1));
        app.handle_key(tab());
        app.handle_key(tab());
        app.handle_key(enter());
        assert_eq!(
            app.table.meta_lines(),
            ["## report", "## notes", "id\tscore", "A\t1", "B\t2"]
        );
        assert!(app.table.headers().is_none());
        assert_eq!(app.visible_dims(), (0, 0));

        app.handle_key(up);
        assert_eq!(app.table_focus, TableFocus::MetaBanner);
        app.handle_key(enter());
        app.handle_key(key('G'));
        app.handle_key(tab());
        app.handle_key(tab());
        app.handle_key(enter());
        assert_eq!(app.table.meta_lines(), ["## report", "## notes", "id\tscore", "A\t1"]);
        assert_eq!(app.visible_dims(), (1, 2));
        assert_eq!(app.table.cell(0, 0), "B");
    }

    #[test]
    fn header_summary_keeps_its_chart_switch_when_tab_selects_a_role() {
        let mut app = App::new(make_table(b"score\n1\n2\n3\n"), None, None);
        app.handle_key(key('k'));
        app.handle_key(enter());
        let Mode::SummaryModal(ref initial) = app.mode else {
            panic!("expected header summary");
        };
        assert!(!initial.summary.hist_bins.is_empty());
        let show_histogram = initial.show_histogram;
        app.handle_key(tab());
        assert!(matches!(app.mode, Mode::SummaryModal(ref sum) if sum.show_histogram == show_histogram));
        app.handle_key(key('t'));
        assert!(matches!(app.mode, Mode::SummaryModal(ref sum) if sum.show_histogram != show_histogram));
    }

    #[test]
    fn whole_row_wrap_reports_a_single_matching_record_in_another_column() {
        let mut app = App::new(make_table(b"id\tannotation\nA\ttarget\n"), None, None);
        for c in "g/target".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert_eq!(app.cursor, (0, 1));
        assert_eq!(app.status_msg.as_deref(), Some("Search wrapped to the top"));
    }

    #[test]
    fn whole_row_search_jumps_and_filters_the_same_records() {
        let mut app = App::new(
            make_table(b"kind\tspacer\tvalue\tevent\nother\t\t0\thomo\nsomatic\t\t1.0\thomozygous_deletion\nsomatic\t\t4\tx\nsoma\t\t2\tHOMO\n"),
            None,
            None,
        );
        for c in "g/soma.*homo".chars() {
            app.handle_key(key(c));
        }
        assert!(matches!(&app.mode, Mode::Search(s) if s.scope == SearchScope::WholeRow && s.match_count == 2));
        app.handle_key(enter());
        assert_eq!(app.cursor, (1, 0));
        app.handle_key(key('n'));
        assert_eq!(app.cursor, (3, 0));
        app.handle_key(key('N'));
        assert_eq!(app.cursor, (1, 0));
        app.handle_key(key('g'));
        app.handle_key(key('='));
        assert_eq!(&*app.view().row_indices, &[1, 3]);
        assert!(app.view().filter_rules[0].expr.starts_with("$* ~ "));
        let mut projected = app.view().clone();
        projected.apply_col_order(&app.table, vec![3, 0]).unwrap();
        assert!(projected.row_indices.is_empty());

        let mut transposed = app.view().clone();
        transposed.transposed = true;
        app.push_view(transposed);
        app.cursor = (0, 0);
        app.handle_key(key('n'));
        assert_eq!(app.cursor, (0, 1));
        app.handle_key(key('n'));
        assert_eq!(app.cursor, (0, 2));
    }

    #[test]
    fn search_history_g_slash_star_hash_n_and_ctrl_f_escalation() {
        let t = make_table(b"a\tb\nalpha\tbeta\ngamma\talpha\nbeta\talpha\n");
        let mut app = App::new(t, None, None);

        // g/ starts WholeRow search
        app.handle_key(key('g'));
        app.handle_key(key('/'));
        for c in "alpha".chars() {
            app.handle_key(key(c));
        }
        if let Mode::Search(ref s) = app.mode {
            assert_eq!(s.scope, SearchScope::WholeRow);
            assert_eq!(s.match_count, 3);
        } else {
            panic!("expected Search");
        }
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.cursor, (1, 1)); // next match after (0,0)

        app.handle_key(key('n'));
        assert_eq!(app.cursor, (2, 1));
        app.handle_key(key('N'));
        assert_eq!(app.cursor, (1, 1));

        // Recall a history result without leaving the search prompt.
        app.handle_key(key('/'));
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(enter());
        if let Mode::Search(ref s) = app.mode {
            assert_eq!(s.query, "alpha");
        } else {
            panic!("expected Search");
        }
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app.handle_key(enter());
        // Ctrl+f escalates to FilterModal in Insert mode with translated filter expression
        app.handle_key(ctrl('f'));
        match app.mode {
            Mode::FilterModal(ref fm) => {
                assert_eq!(fm.edit_mode, modals::FilterEditMode::Insert);
                assert_eq!(fm.rules[fm.cursor].expr, "$b ~ /alpha/i");
            }
            _ => panic!("expected FilterModal"),
        }
        app.handle_key(esc()); // Insert -> Normal
        app.handle_key(esc()); // Close FilterModal

        // * and # exact cell search in CurrentCol
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        app.handle_key(key('0')); // back to (0, 0) = "alpha"
        app.handle_key(key('*'));
        assert_eq!(app.cursor, (0, 0)); // only "alpha" in col 0
        app.handle_key(key('l')); // (0, 1) = "beta"
        app.handle_key(key('j')); // (1, 1) = "alpha"
        app.handle_key(key('#')); // prev exact "alpha" in col 1 wraps to (2, 1)
        assert_eq!(app.cursor, (2, 1));
    }

    #[test]
    fn visual_block_visual_line_and_space_bookmarks() {
        let t = make_table(b"a\tb\n1\t2\n3\t4\n5\t6\n");
        let mut app = App::new(t, None, None);

        // Space toggles bookmark
        app.handle_key(key(' '));
        assert!(app.view().bookmarked_rows.contains(&0));
        app.handle_key(key(' '));
        assert!(!app.view().bookmarked_rows.contains(&0));

        // Visual block yank
        app.handle_key(key('v'));
        app.handle_key(key('j'));
        app.handle_key(key('l'));
        assert_eq!(app.visual_block_bounds(), Some((0, 1, 0, 1)));
        app.handle_key(key('y'));
        assert_eq!(app.last_yanked.as_deref(), Some("1\t2\n3\t4"));
        assert!(matches!(app.mode, Mode::Normal));

        // Visual line Space bookmarks range
        app.handle_key(key('V'));
        app.handle_key(key('k')); // back to row 0 -> selects 0..=1
        app.handle_key(key(' '));
        assert!(app.view().bookmarked_rows.contains(&0));
        assert!(app.view().bookmarked_rows.contains(&1));
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn scrolloff_3_tiny_terminal_and_zz_zt_zb() {
        let mut tsv = String::from("id\n");
        for i in 0..40 {
            tsv.push_str(&format!("{i}\n"));
        }
        let t = make_table(tsv.as_bytes());
        let mut app = App::new(t, None, None);
        app.viewport_rows = 10;

        // Moving down keeps 3 context rows below once cursor reaches row 7 (index 7 -> offset 1)
        for _ in 0..7 {
            app.handle_key(key('j'));
        }
        assert_eq!(app.cursor.0, 7);
        assert_eq!(app.scroll_offset.0, 1);

        // At last row (39), scroll_offset stops at vis_rows - vp = 30 (no blank padding)
        app.handle_key(key('G'));
        assert_eq!(app.cursor.0, 39);
        assert_eq!(app.scroll_offset.0, 30);

        // Moving up keeps 3 context rows above when leaving bottom
        for _ in 0..7 {
            app.handle_key(key('k'));
        }
        assert_eq!(app.cursor.0, 32);
        assert_eq!(app.scroll_offset.0, 29);

        // zz centers, zt aligns top (+scrolloff), zb aligns bottom (-scrolloff)
        app.cursor.0 = 20;
        app.clamp_cursor_and_scroll();
        app.handle_key(key('z'));
        app.handle_key(key('z'));
        assert_eq!(app.scroll_offset.0, 15);
        app.handle_key(key('z'));
        app.handle_key(key('t'));
        assert_eq!(app.scroll_offset.0, 17);
        app.handle_key(key('z'));
        app.handle_key(key('b'));
        assert_eq!(app.scroll_offset.0, 14);

        // Tiny terminal vp = 4 clamps scrolloff to (4-1)/2 = 1
        app.viewport_rows = 4;
        app.cursor.0 = 10;
        app.scroll_offset.0 = 0;
        app.clamp_cursor_and_scroll();
        assert_eq!(app.scroll_offset.0, 8); // rows 8,9,10,11 -> 1 row context below
    }

    #[test]
    fn esc_and_q_pop_filter_layers_and_esc_clears_prefixes_first() {
        let t = make_table(b"gene\tmaf\nMTOR\t0.8\nTP53\t0.5\nBRAF\t0.1\n");
        let mut app = App::new(t, None, None);

        app.apply_filter_expr("$maf >= 0.3".into()).unwrap();
        app.apply_filter_expr("$gene == \"MTOR\"".into()).unwrap();
        assert_eq!(app.view().row_indices.len(), 1);
        assert_eq!(app.view().filter_rules.len(), 2);

        // Typing a count prefix + Esc clears prefix WITHOUT popping a filter layer
        app.handle_key(key('5'));
        app.handle_key(esc());
        assert_eq!(app.view().filter_rules.len(), 2);
        assert_eq!(app.view().row_indices.len(), 1);

        // Typing pending 'g' or 'z' + Esc clears prefix WITHOUT popping a filter layer
        app.handle_key(key('g'));
        app.handle_key(esc());
        assert_eq!(app.view().filter_rules.len(), 2);

        // Plain Esc pops one filter layer
        app.handle_key(esc());
        assert_eq!(app.view().filter_rules.len(), 1);
        assert_eq!(app.view().row_indices.len(), 2);
        assert!(
            app.status_msg
                .as_deref()
                .is_some_and(|m| m.contains("Popped filter layer"))
        );

        // Plain q pops the remaining filter layer
        app.handle_key(key('q'));
        assert_eq!(app.view().filter_rules.len(), 0);
        assert_eq!(app.view().row_indices.len(), 3);

        // Undo restores popped layer
        app.handle_key(key('u'));
        assert_eq!(app.view().filter_rules.len(), 1);
        app.handle_key(key('q'));

        // At root view, Esc and q report root hint without quitting
        assert_eq!(app.handle_key(esc()), AppAction::Continue);
        assert_eq!(
            app.status_msg.as_deref(),
            Some("At root view (use :q to quit)")
        );
        assert_eq!(app.handle_key(key('q')), AppAction::Continue);
        assert_eq!(
            app.status_msg.as_deref(),
            Some("At root view (use :q to quit)")
        );
    }

    #[test]
    fn help_modal_f1_scroll_and_close_without_history() {
        let t = make_table(b"a\tb\n1\t2\n");
        let mut app = App::new(t, None, None);
        app.viewport_rows = 12;

        app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Help(_)));

        app.handle_key(key('j'));
        app.handle_key(ctrl('d'));
        if let Mode::Help(ref h) = app.mode {
            assert!(h.scroll > 1);
        } else {
            panic!("expected Help mode");
        }

        app.handle_key(key('k'));
        app.handle_key(key('G'));
        if let Mode::Help(ref h) = app.mode {
            assert!(h.scroll > 0);
        }
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        if let Mode::Help(ref h) = app.mode {
            assert_eq!(h.scroll, 0);
        }

        // F1 / q / Esc close without touching HistoryStack
        app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal));
        assert!(!app.history.can_undo());

        app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        app.handle_key(key('q'));
        assert!(matches!(app.mode, Mode::Normal));
        assert!(!app.history.can_undo());
    }

    #[test]
    fn visual_col_mode_motions_yank_export_and_hide_undo() {
        let t = make_table(b"c0\tc1\tc2\tc3\na0\ta1\ta2\ta3\nb0\tb1\tb2\tb3\n");
        let mut app = App::new(t, Some("in.tsv".into()), None);

        // Ctrl+v enters VisualCol, horizontal + vertical motions extend col range
        app.handle_key(key('l')); // cursor -> (0, 1)
        app.handle_key(ctrl('v'));
        assert_eq!(app.mode, Mode::VisualCol { anchor_col: 1 });
        app.handle_key(key('l')); // cursor -> (0, 2)
        app.handle_key(key('j')); // cursor -> (1, 2)
        assert_eq!(app.visual_col_range(), Some((1, 2)));

        // Ctrl+v again returns to Normal; re-enter and yank all rows of selected cols
        app.handle_key(ctrl('v'));
        assert!(matches!(app.mode, Mode::Normal));
        app.cursor = (1, 1);
        app.handle_key(ctrl('v'));
        app.handle_key(key('l'));
        app.handle_key(key('y'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.last_yanked.as_deref(), Some("a1\ta2\nb1\tb2"));

        // Ctrl+v + :'<,'>w out.tsv exports ONLY selected columns
        app.cursor = (0, 1);
        app.handle_key(ctrl('v'));
        app.handle_key(key('l'));
        app.handle_key(key(':'));
        assert!(matches!(app.mode, Mode::Command(_)));
        let tmp = std::env::temp_dir().join("vitab_visual_col_export_test.tsv");
        let _ = std::fs::remove_file(&tmp);
        for c in format!("w {}", tmp.display()).chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert_eq!(
            std::fs::read_to_string(&tmp).unwrap(),
            "c1\tc2\na1\ta2\nb1\tb2\n"
        );
        let _ = std::fs::remove_file(&tmp);

        // Ctrl+v + l + d hides 2 columns and u restores them
        app.cursor = (0, 1);
        app.handle_key(ctrl('v'));
        app.handle_key(key('l'));
        app.handle_key(key('d'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![0, 3]);
        assert_eq!(
            app.status_msg.as_deref(),
            Some("Removed 2 columns · u undo · . repeat")
        );

        app.handle_key(key('u'));
        assert_eq!(app.view().col_order, vec![0, 1, 2, 3]);

        // Ctrl+v + - also hides selected columns; rejecting hiding referenced duplicate col
        let dup_t = make_table(b"dup\tdup\tkeep\n1\t2\t3\n4\t5\t6\n");
        let mut dup_app = App::new(dup_t, None, None);
        dup_app.apply_filter_expr("$2 == 2".into()).unwrap();
        dup_app.cursor = (0, 1);
        dup_app.handle_key(ctrl('v'));
        dup_app.handle_key(key('d'));
        assert!(matches!(dup_app.mode, Mode::VisualCol { .. }));
        assert_eq!(dup_app.view().col_order, vec![0, 1, 2]);
        assert!(
            dup_app
                .status_msg
                .as_deref()
                .is_some_and(|m| !m.starts_with("Removed"))
        );
    }

    #[test]
    fn visual_line_d_hides_rows_and_undo_restores() {
        let t = make_table(b"gene\tval\nMTOR\t10\nTP53\t20\nBRAF\t30\nEGFR\t40\n");
        let mut app = App::new(t, None, None);
        app.apply_filter_expr("$val >= 20".into()).unwrap();
        // Visible rows: TP53 (phys 1), BRAF (phys 2), EGFR (phys 3)
        assert_eq!(app.view().row_indices.as_ref(), &[1, 2, 3]);

        app.cursor = (0, 0);
        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.handle_key(key('d'));

        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[3]);
        assert_eq!(app.status_msg.as_deref(), Some("Removed 2 rows · u undo · . repeat"));

        app.handle_key(key('u'));
        assert_eq!(app.view().row_indices.as_ref(), &[1, 2, 3]);
    }

    #[test]
    fn visual_block_removal_keys_keep_the_selection_and_direct_to_whole_rows_or_columns() {
        let t = make_table(b"a\tb\tc\td\n1\t2\t3\t4\n5\t6\t7\t8\n");
        let mut app = App::new(t, None, None);

        app.cursor = (0, 1);
        app.handle_key(key('v'));
        app.handle_key(key('l'));
        for key_code in ['d', 'x', '-'] {
            app.handle_key(key(key_code));
            assert_eq!(app.visual_block_bounds(), Some((0, 0, 1, 2)));
            assert_eq!(app.view().col_order, vec![0, 1, 2, 3]);
            assert_eq!(app.history.step_position(), (0, 0));
            assert!(app.status_msg.as_deref().unwrap().contains("Ctrl+v"));
        }

        app.handle_key(ctrl('v'));
        app.handle_key(key('d'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![0, 3]);
    }

    #[test]
    fn normal_dash_and_count_dash_hide_columns_and_refuse_hiding_all() {
        let t = make_table(b"a\tb\tc\td\n1\t2\t3\t4\n");
        let mut app = App::new(t, None, None);

        // Normal '-' hides 1 column at cursor
        app.cursor = (0, 1);
        app.handle_key(key('-'));
        assert_eq!(app.view().col_order, vec![0, 2, 3]);
        assert_eq!(
            app.status_msg.as_deref(),
            Some("Removed 1 column · u undo · . repeat")
        );

        // Normal '2-' hides 2 columns starting at cursor (leaves col 0)
        app.cursor = (0, 1);
        app.handle_key(key('2'));
        app.handle_key(key('-'));
        assert_eq!(app.view().col_order, vec![0]);
        assert_eq!(app.cursor, (0, 0));
        assert_eq!(
            app.status_msg.as_deref(),
            Some("Removed 2 columns · u undo · . repeat")
        );

        // Refusing to hide the last remaining column
        app.handle_key(key('-'));
        assert_eq!(app.view().col_order, vec![0]);
        assert_eq!(app.status_msg.as_deref(), Some("Cannot remove all columns"));

        // Undo restores 2- and then -
        app.handle_key(key('u'));
        assert_eq!(app.view().col_order, vec![0, 2, 3]);
        app.handle_key(key('u'));
        assert_eq!(app.view().col_order, vec![0, 1, 2, 3]);

        // Refusing when count >= total cols
        app.cursor = (0, 0);
        app.handle_key(key('4'));
        app.handle_key(key('-'));
        assert_eq!(app.view().col_order, vec![0, 1, 2, 3]);
        assert_eq!(app.status_msg.as_deref(), Some("Cannot remove all columns"));
    }

    #[test]
    fn x_in_visual_and_normal_modes_hides_and_undo_restores() {
        let t = make_table(b"c0\tc1\tc2\tc3\na0\ta1\ta2\ta3\nb0\tb1\tb2\tb3\nc0\tc1\tc2\tc3\n");
        let mut app = App::new(t, None, None);

        // VisualCol + x hides selected columns; u restores
        app.cursor = (0, 1);
        app.handle_key(ctrl('v'));
        app.handle_key(key('l'));
        app.handle_key(key('x'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![0, 3]);
        app.handle_key(key('u'));
        assert_eq!(app.view().col_order, vec![0, 1, 2, 3]);

        // VisualLine + x hides selected rows; u restores
        app.cursor = (0, 0);
        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.handle_key(key('x'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[2]);
        app.handle_key(key('u'));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1, 2]);

        // Normal 2x hides 2 columns starting at cursor; u restores
        app.cursor = (0, 1);
        app.handle_key(key('2'));
        app.handle_key(key('x'));
        assert_eq!(app.view().col_order, vec![0, 3]);
        assert_eq!(
            app.status_msg.as_deref(),
            Some("Removed 2 columns · u undo · . repeat")
        );
        app.handle_key(key('u'));
        assert_eq!(app.view().col_order, vec![0, 1, 2, 3]);
    }

    #[test]
    fn zq_and_zz_quit_and_save_target_behavior() {
        let orig = std::env::temp_dir().join("vitab_zq_zz_orig.tsv");
        let saved = std::env::temp_dir().join("vitab_zq_zz_saved.tsv");
        let _ = std::fs::remove_file(&orig);
        let _ = std::fs::remove_file(&saved);
        std::fs::write(&orig, "gene\tmaf\nMTOR\t0.5\nTP53\t0.1\n").unwrap();

        let t = make_table(b"gene\tmaf\nMTOR\t0.5\nTP53\t0.1\n");
        let mut app = App::new(t, Some(orig.clone()), None);
        app.apply_filter_expr("$gene == \"MTOR\"".into()).unwrap();

        // ZQ quits immediately without touching original file
        assert_eq!(app.handle_key(key('Z')), AppAction::Continue);
        assert_eq!(app.handle_key(key('Q')), AppAction::Quit);
        assert_eq!(
            std::fs::read_to_string(&orig).unwrap(),
            "gene\tmaf\nMTOR\t0.5\nTP53\t0.1\n"
        );

        // ZZ on unmodified table without save_target quits cleanly without touching original file
        let t_clean = make_table(b"gene\tmaf\nMTOR\t0.5\nTP53\t0.1\n");
        let mut clean_app = App::new(t_clean, Some(orig.clone()), None);
        assert_eq!(clean_app.handle_key(key('Z')), AppAction::Continue);
        assert_eq!(clean_app.handle_key(key('Z')), AppAction::Quit);
        assert_eq!(
            std::fs::read_to_string(&orig).unwrap(),
            "gene\tmaf\nMTOR\t0.5\nTP53\t0.1\n"
        );

        // ZZ on modified table without save_target refuses to discard or overwrite source
        assert_eq!(app.handle_key(key('Z')), AppAction::Continue);
        assert_eq!(app.handle_key(key('Z')), AppAction::Continue);
        assert!(
            app.status_msg
                .as_deref()
                .is_some_and(|m| m.contains("Unsaved changes") && m.contains(":saveas"))
        );
        assert_eq!(
            std::fs::read_to_string(&orig).unwrap(),
            "gene\tmaf\nMTOR\t0.5\nTP53\t0.1\n"
        );

        // ZZ with save_target writes visible view to save_target and quits
        app.save_target = Some(saved.clone());
        assert_eq!(app.handle_key(key('Z')), AppAction::Continue);
        assert_eq!(app.handle_key(key('Z')), AppAction::Quit);
        assert_eq!(
            std::fs::read_to_string(&saved).unwrap(),
            "gene\tmaf\nMTOR\t0.5\n"
        );

        let _ = std::fs::remove_file(&orig);
        let _ = std::fs::remove_file(&saved);
    }

    #[test]
    fn normal_cursor_filters_eq_bang_gt_lt_and_na_pop_undo() {
        let t = make_table(
            b"gene\tmaf\ttag\n\
              MTOR\t0.5\tCNV\n\
              TP53\t0.1\tNA\n\
              MTOR\t0.8\t\n\
              BRAF\t0.3\tSNV\n",
        );
        let mut app = App::new(t, None, None);

        // '=' on MTOR keeps 2 MTOR rows, pushes drilldown, status matches, Esc pops back
        app.cursor = (0, 0);
        app.handle_key(key('='));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 2]);
        assert_eq!(
            app.status_msg.as_deref(),
            Some("Filtered: $gene == \"MTOR\" (2 rows, Esc/q to pop)")
        );
        app.handle_key(esc());
        assert_eq!(app.view().row_indices.len(), 4);

        // '=' on NA cell uses is_na($tag) -> keeps both "NA" and "" rows
        app.cursor = (1, 2);
        app.handle_key(key('='));
        assert_eq!(app.view().row_indices.as_ref(), &[1, 2]);
        assert_eq!(
            app.status_msg.as_deref(),
            Some("Filtered: is_na($tag) (2 rows, Esc/q to pop)")
        );
        app.handle_key(key('q'));
        assert_eq!(app.view().row_indices.len(), 4);
        assert_eq!(app.cursor, (1, 2)); // drilldown pop restores cursor position!

        // '!' on NA cell uses !is_na($tag) -> excludes both "NA" and "" rows; u undoes
        app.handle_key(key('!'));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 3]);
        assert_eq!(
            app.status_msg.as_deref(),
            Some("Excluded: !is_na($tag) (2 rows, Esc/q to pop)")
        );
        app.handle_key(key('u'));
        assert_eq!(app.view().row_indices.len(), 4);

        // '!' on non-NA cell excludes matching rows; q pops
        app.cursor = (0, 0);
        app.handle_key(key('!'));
        assert_eq!(app.view().row_indices.as_ref(), &[1, 3]);
        assert_eq!(
            app.status_msg.as_deref(),
            Some("Excluded: $gene != \"MTOR\" (2 rows, Esc/q to pop)")
        );
        app.handle_key(key('q'));
        assert_eq!(app.view().row_indices.len(), 4);

        // '>' opens FilterModal pre-filled with "$maf >= " (empty threshold, current cell in hint) in Insert mode
        app.cursor = (0, 1);
        app.handle_key(key('>'));
        match app.mode {
            Mode::FilterModal(ref fm) => {
                assert_eq!(fm.edit_mode, modals::FilterEditMode::Insert);
                assert_eq!(fm.rules.last().unwrap().expr, "$maf >= ");
                assert_eq!(fm.text_cursor, "$maf >= ".len());
                assert!(
                    fm.hint_msg
                        .as_deref()
                        .is_some_and(|h| h.contains("0.5")),
                    "expected current cell hint, got {:?}",
                    fm.hint_msg
                );
            }
            _ => panic!("expected FilterModal"),
        }
        // Type threshold "0.4" directly with zero Backspaces and apply immediately with Enter
        for c in "0.4".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter()); // Apply rules directly from Insert mode
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 2]);
        app.handle_key(key('q')); // Pop filter back to 4 rows

        // '<' opens FilterModal pre-filled with "$maf <= " in Insert mode at end
        app.cursor = (0, 1);
        app.handle_key(key('<'));
        match app.mode {
            Mode::FilterModal(ref fm) => {
                assert_eq!(fm.edit_mode, modals::FilterEditMode::Insert);
                assert_eq!(fm.rules.last().unwrap().expr, "$maf <= ");
                assert_eq!(fm.text_cursor, "$maf <= ".len());
            }
            _ => panic!("expected FilterModal"),
        }
    }

    #[test]
    fn row_detail_n_and_space_toggle_non_na_fields() {
        let t = make_table(b"gene\taa_change\tmaf\tnote\nMTOR\tNA\t0.42\t\n");
        let mut app = App::new(t, None, None);

        app.handle_key(enter());
        match app.mode {
            Mode::RowDetail(ref d) => {
                assert!(!d.hide_na);
                assert_eq!(d.field_counts(), (2, 4));
                assert_eq!(d.visible_fields().len(), 4);
            }
            _ => panic!("expected RowDetail"),
        }

        // 'H' toggles hide_na = true (persisted on app), filtering to only gene & maf
        app.handle_key(key('H'));
        assert!(app.detail_hide_na);
        match app.mode {
            Mode::RowDetail(ref d) => {
                assert!(d.hide_na);
                let vis = d.visible_fields();
                assert_eq!(vis.len(), 2);
                assert_eq!(vis[0].name, "gene");
                assert_eq!(vis[1].name, "maf");
            }
            _ => panic!("expected RowDetail"),
        }

        // 'j' navigates within visible non-NA fields and 'y' copies "0.42"
        app.handle_key(key('j'));
        app.handle_key(key('y'));
        assert_eq!(app.last_yanked.as_deref(), Some("0.42"));

        // Space toggles hide_na back to false, keeping cursor aligned on maf (idx 2)
        app.handle_key(key(' '));
        assert!(!app.detail_hide_na);
        match app.mode {
            Mode::RowDetail(ref d) => {
                assert!(!d.hide_na);
                assert_eq!(d.visible_fields().len(), 4);
                assert_eq!(d.cursor, 2);
            }
            _ => panic!("expected RowDetail"),
        }

        // '/' search + 'n' jumps forward to next match, 'N' jumps back
        app.handle_key(key('/'));
        app.handle_key(key('m'));
        app.handle_key(enter());
        let first_match = match app.mode {
            Mode::RowDetail(ref d) => d.cursor,
            _ => panic!("expected RowDetail"),
        };
        app.handle_key(key('n'));
        let second_match = match app.mode {
            Mode::RowDetail(ref d) => d.cursor,
            _ => panic!("expected RowDetail"),
        };
        assert_ne!(first_match, second_match);
        app.handle_key(key('N'));
        assert!(matches!(app.mode, Mode::RowDetail(ref d) if d.cursor == first_match));

        // All-NA row handles hide_na = true without panicking
        let na_t = make_table(b"a\tb\nNA\t\n");
        let mut na_app = App::new(na_t, None, None);
        na_app.handle_key(enter());
        na_app.handle_key(key('H'));
        na_app.handle_key(key('j'));
        na_app.handle_key(key('G'));
        na_app.handle_key(key('y'));
        assert!(matches!(na_app.mode, Mode::RowDetail(ref d) if d.hide_na && d.visible_fields().is_empty()));
    }

    #[test]
    fn row_compare_visual_line_diff_only_search_and_normal_enter_safety() {
        let mut raw = String::from("chrom\tpos\tgene\tmaf\n");
        for i in 0..8 {
            raw.push_str(&format!(
                "chr1\t{}\t{}\t0.0{}\n",
                100 + i * 10,
                if i < 2 { "MTOR" } else { "TP53" },
                i + 1
            ));
        }
        let t = make_table(raw.as_bytes());
        let mut app = App::new(t, None, None);

        // Normal-mode Enter ALWAYS opens RowDetail even when 2+ rows are bookmarked with Space.
        app.handle_key(key(' '));
        app.handle_key(key('j'));
        app.handle_key(key(' '));
        assert_eq!(app.view().bookmarked_rows.len(), 2);
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::RowDetail(_)));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal));

        // VisualLine with 1 row selected -> Enter opens single-row RowDetail
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        app.handle_key(key('V'));
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::RowDetail(_)));
        app.handle_key(key('q'));

        // VisualLine with 8 rows selected -> Enter opens RowCompare capped at 6 rows
        app.handle_key(key('V'));
        app.handle_key(key('G'));
        app.handle_key(enter());
        match app.mode {
            Mode::RowCompare(ref cmp) => {
                assert_eq!(cmp.phys_rows, vec![0, 1, 2, 3, 4, 5]);
                assert_eq!(cmp.row_labels[0], "Row #1 (chr1)");
                assert_eq!(cmp.row_labels[5], "Row #6 (chr1)");
                let (fields, diff_cnt, total_cnt) = cmp.build_fields(&app.table);
                assert_eq!(total_cnt, 4);
                assert_eq!(diff_cnt, 3); // chrom identical ("chr1"), pos/gene/maf differ
                assert_eq!(fields.len(), 4);
            }
            _ => panic!("expected RowCompare"),
        }

        // Toggle diff_only with 'd', then search for "maf", navigate 'j'/'k'/'gg'/'G', toggle back with Space
        app.handle_key(key('d'));
        match app.mode {
            Mode::RowCompare(ref cmp) => {
                assert!(cmp.diff_only);
                let (fields, diff_cnt, total_cnt) = cmp.build_fields(&app.table);
                assert_eq!(diff_cnt, 3);
                assert_eq!(total_cnt, 4);
                assert_eq!(fields.len(), 3);
                assert_eq!(fields[0].name, "pos");
            }
            _ => panic!("expected RowCompare"),
        }
        app.handle_key(key('/'));
        for c in "maf".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        if let Mode::RowCompare(ref cmp) = app.mode {
            let (fields, _, _) = cmp.build_fields(&app.table);
            assert_eq!(fields[cmp.cursor].name, "maf");
        }
        app.handle_key(key(' '));
        assert!(matches!(app.mode, Mode::RowCompare(ref cmp) if !cmp.diff_only));

        // q closes without touching HistoryStack
        let hist_before = app.history.can_undo();
        app.handle_key(key('q'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.history.can_undo(), hist_before);
    }

    #[test]
    fn normal_dd_and_count_dd_hide_rows_and_undo_restores() {
        let t = make_table(b"gene\tmaf\nA\t0.1\nB\t0.2\nC\t0.3\nD\t0.4\n");
        let mut app = App::new(t, None, None);

        // Press 'd' once -> pending_key == Some('d')
        app.handle_key(key('d'));
        assert_eq!(app.pending_key(), Some('d'));
        // Second 'd' hides row 0 ("A")
        app.handle_key(key('d'));
        assert_eq!(app.pending_key(), None);
        assert_eq!(app.view().row_indices.as_ref(), &[1, 2, 3]);
        assert_eq!(app.status_msg.as_deref(), Some("Removed 1 row · u undo · . repeat"));

        // 2dd hides rows at cursor ("B", "C")
        app.handle_key(key('2'));
        app.handle_key(key('d'));
        assert_eq!(app.pending_key(), Some('d'));
        app.handle_key(key('d'));
        assert_eq!(app.view().row_indices.as_ref(), &[3]);
        assert_eq!(app.status_msg.as_deref(), Some("Removed 2 rows · u undo · . repeat"));

        // u undoes 2dd then dd
        app.handle_key(key('u'));
        assert_eq!(app.view().row_indices.as_ref(), &[1, 2, 3]);
        app.handle_key(key('u'));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1, 2, 3]);
    }

    #[test]
    fn dot_repeat_uses_current_visible_records_and_exports_only_survivors() {
        let t = make_table(b"id\tscore\tkind\nA\t3\tkeep\nB\t1\tkeep\nC\t2\tskip\nD\t4\tkeep\nE\t0\tkeep\n");
        let mut app = App::new(t, None, None);
        ex::execute_ex_command(&mut app, "sort score:n").unwrap();
        app.apply_filter_expr("$kind == keep".into()).unwrap();
        for c in "ddj.".chars() {
            app.handle_key(key(c));
        }
        assert_eq!(app.view().row_indices.as_ref(), &[1, 3]);
        assert_eq!(app.history.current_label(), "remove 1 row");
        app.handle_key(key('u'));
        assert_eq!(app.view().row_indices.as_ref(), &[1, 0, 3]);
        app.handle_key(ctrl('r'));
        assert_eq!(app.view().row_indices.as_ref(), &[1, 3]);
        ex::execute_ex_command(&mut app, "clear").unwrap();
        assert_eq!(app.view().row_indices.as_ref(), &[1, 2, 3]);

        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("survivors.tsv");
        ex::execute_ex_command(&mut app, &format!("w \"{}\"", output.display())).unwrap();
        assert_eq!(
            std::fs::read_to_string(output).unwrap(), "id\tscore\tkind\nB\t1\tkeep\nC\t2\tskip\nD\t4\tkeep\n"
        );
    }

    #[test]
    fn dot_repeat_remembers_last_successful_edit_kind_and_count() {
        let t = make_table(b"a\tb\tc\td\te\tf\tg\n0\t0\t0\t0\t0\t0\t0\n1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n");
        let mut app = App::new(t, None, None);
        app.handle_key(key('.'));
        assert_eq!(app.history.step_position(), (0, 0));
        assert!(app.status_msg.as_deref().unwrap().starts_with("No edit to repeat"));
        for c in "3dd2..".chars() {
            app.handle_key(key(c));
        }
        assert_eq!(app.view().row_indices.as_ref(), &[7, 8, 9, 10, 11]);
        app.handle_key(ctrl('v'));
        for c in "ld9..".chars() {
            app.handle_key(key(c));
        }
        // Two visible columns selected, invalid 9. rejected, then two more removed.
        assert_eq!(app.view().col_order, vec![4, 5, 6]);
        assert_eq!(app.view().row_indices.as_ref(), &[7, 8, 9, 10, 11]);
        app.handle_key(key('u'));
        assert_eq!(app.view().col_order, vec![2, 3, 4, 5, 6]);
        // Undo does not replace the last edit.
        app.handle_key(key('.'));
        assert_eq!(app.view().col_order, vec![4, 5, 6]);
    }

    #[test]
    fn dot_repeat_and_dd_respect_table_focus_and_layout() {
        let t = make_table(b"a\tb\tc\n1\t2\t3\n4\t5\t6\n7\t8\t9\n");
        let mut app = App::new(t, None, None);
        app.handle_key(key('x'));
        app.handle_key(key('k'));
        assert_eq!(app.table_focus, TableFocus::Header);
        for c in ".dd".chars() {
            app.handle_key(key(c));
            assert_eq!(app.table_focus, TableFocus::Header);
            assert_eq!(app.history.step_position(), (1, 1));
        }
        app.handle_key(key('j'));
        app.handle_key(key('/'));
        app.handle_key(key('.'));
        assert!(matches!(&app.mode, Mode::Search(state) if state.query == "."));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        ex::execute_ex_command(&mut app, "transpose").unwrap();
        app.handle_key(key('.'));
        assert_eq!(app.view().col_order, vec![1, 2]);
        assert_eq!(app.history.step_position(), (2, 2));
        ex::execute_ex_command(&mut app, "transpose").unwrap();
        app.handle_key(key('.'));
        assert_eq!(app.view().col_order, vec![2]);
    }

    #[test]
    fn dot_repeat_does_not_add_an_undo_step_for_an_empty_table() {
        let t = make_table(b"a\nvalue\n");
        let mut app = App::new(t, None, None);
        for c in "Vd.".chars() {
            app.handle_key(key(c));
        }
        assert!(app.view().row_indices.is_empty());
        assert_eq!(app.history.step_position(), (1, 1));
        assert_eq!(app.status_msg.as_deref(), Some("No visible rows to remove"));

        app.handle_key(key('V'));
        app.handle_key(key('d'));
        assert!(matches!(app.mode, Mode::VisualLine { .. }));
        assert_eq!(app.status_msg.as_deref(), Some("No rows or columns selected"));
        assert_eq!(app.history.step_position(), (1, 1));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(key('u'));
        app.handle_key(key('.'));
        assert!(app.view().row_indices.is_empty());
        assert_eq!(app.history.step_position(), (1, 1));
    }

    #[test]
    fn help_modal_slash_live_search_enter_and_esc_behavior() {
        let t = make_table(b"a\tb\n1\t2\n");
        let mut app = App::new(t, None, None);

        app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        app.handle_key(key('/'));
        match &app.mode {
            Mode::Help(h) => assert!(h.searching && h.query.is_empty()),
            _ => panic!("expected Help mode"),
        }

        for c in "cut".chars() {
            app.handle_key(key(c));
        }
        match &app.mode {
            Mode::Help(h) => {
                assert!(h.searching);
                assert_eq!(h.query, "cut");
            }
            _ => panic!("expected Help mode"),
        }

        // Enter exits typing while keeping filter
        app.handle_key(enter());
        match &app.mode {
            Mode::Help(h) => {
                assert!(!h.searching);
                assert_eq!(h.query, "cut");
            }
            _ => panic!("expected Help mode"),
        }

        // Esc clears filter while staying in Help
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        match &app.mode {
            Mode::Help(h) => {
                assert!(!h.searching);
                assert!(h.query.is_empty());
            }
            _ => panic!("expected Help mode"),
        }

        // Esc again closes Help
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn row_detail_auto_kv_expand_toggle_copy_and_eq_bang_filter() {
        let t = make_table(
            b"seqid\tattributes\n\
              chr1\tID=g1;Name=TP53;gbkey=Gene\n\
              chr1\tID=g2;Name=EGFR;gbkey=Gene\n\
              chr2\tID=g3;Name=TP53;gbkey=Exon\n",
        );
        let mut app = App::new(t, None, None);
        app.cursor = (0, 0);

        // Enter opens RowDetail with auto-KV expansion ON by default
        app.handle_key(enter());
        match &app.mode {
            Mode::RowDetail(d) => {
                assert!(d.expand_kv);
                let rows = d.display_rows();
                // seqid, attributes [3 keys], ID, Name, gbkey -> 5 display rows
                assert_eq!(rows.len(), 5);
                assert!(rows[1].is_kv_header);
                assert_eq!(rows[1].value, "[3 keys]");
                assert_eq!(rows[3].kv_key.as_deref(), Some("Name"));
                assert_eq!(rows[3].value, "TP53");
                assert!(rows[4].is_last_kv);
            }
            _ => panic!("expected RowDetail"),
        }

        // Move down to `Name` sub-row (index 3), test `y` and `Y`
        app.handle_key(key('j'));
        app.handle_key(key('j'));
        app.handle_key(key('j'));
        app.handle_key(key('y'));
        assert_eq!(app.last_yanked.as_deref(), Some("TP53"));
        app.handle_key(key('Y'));
        assert_eq!(app.last_yanked.as_deref(), Some("Name=TP53"));

        // Press `e` to collapse KV -> back to 2 rows; press `e` again to re-expand
        app.handle_key(key('e'));
        if let Mode::RowDetail(ref d) = app.mode {
            assert!(!d.expand_kv);
            assert_eq!(d.display_rows().len(), 2);
        } else {
            panic!("expected RowDetail");
        }
        app.handle_key(key('e'));
        if let Mode::RowDetail(ref d) = app.mode {
            assert!(d.expand_kv);
            assert_eq!(d.display_rows().len(), 5);
        } else {
            panic!("expected RowDetail");
        }

        // Move to `Name=TP53` sub-row and press `=` -> filters main table to rows 0 and 2 and closes modal
        app.handle_key(key('j'));
        app.handle_key(key('j'));
        app.handle_key(key('='));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 2]);
        assert!(app.history.can_undo());

        // Undo restores all 3 rows; reopen RowDetail and press `!` on `Name=TP53` -> leaves only row 1 (EGFR)
        app.handle_key(key('u'));
        assert_eq!(app.view().row_indices.len(), 3);
        app.cursor = (0, 0);
        app.handle_key(enter());
        app.handle_key(key('j'));
        app.handle_key(key('j'));
        app.handle_key(key('j'));
        app.handle_key(key('!'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[1]);
    }

    #[test]
    fn row_compare_auto_kv_expand_diff_detection_and_e_toggle() {
        let t = make_table(
            b"seqid\tattributes\n\
              chr1\tID=g1;Name=TP53;gbkey=Gene\n\
              chr1\tID=g2;Name=TP53;Extra=yes\n",
        );
        let mut app = App::new(t, None, None);

        // VisualLine select both rows and press Enter -> RowCompare
        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.handle_key(enter());

        match &app.mode {
            Mode::RowCompare(cmp) => {
                assert!(cmp.expand_kv);
                let (fields, diff_cnt, _total) = cmp.build_fields(&app.table);
                // seqid (same), attributes header (diff), ID (diff), Name (same), gbkey (diff), Extra (diff)
                assert_eq!(fields.len(), 6);
                assert!(!fields[0].is_diff);
                assert!(fields[1].is_diff);
                assert!(fields[2].name.contains("ID") && fields[2].is_diff);
                assert!(fields[3].name.contains("Name") && !fields[3].is_diff);
                assert!(fields[4].name.contains("gbkey") && fields[4].is_diff);
                assert!(fields[5].name.contains("Extra") && fields[5].is_diff);
                assert_eq!(fields[5].values, vec!["", "yes"]);
                assert_eq!(diff_cnt, 3);
            }
            _ => panic!("expected RowCompare"),
        }

        // Toggle diff-only (`d`) and verify KV tree connectors are reassigned cleanly
        app.handle_key(key('d'));
        if let Mode::RowCompare(ref cmp) = app.mode {
            assert!(cmp.diff_only);
            let (fields, diff_cnt, _) = cmp.build_fields(&app.table);
            assert_eq!(diff_cnt, 3);
            // attributes header + ID (├─) + gbkey (├─) + Extra (└─)
            assert_eq!(fields.len(), 4);
            assert!(fields[1].name.starts_with("  ├─ "));
            assert!(fields[2].name.starts_with("  ├─ "));
            assert!(fields[3].name.starts_with("  └─ "));
        } else {
            panic!("expected RowCompare");
        }
        app.handle_key(key('d'));

        // Toggle `e` collapses KV back to 2 rows
        app.handle_key(key('e'));
        if let Mode::RowCompare(ref cmp) = app.mode {
            assert!(!cmp.expand_kv);
            let (fields, _, _) = cmp.build_fields(&app.table);
            assert_eq!(fields.len(), 2);
        } else {
            panic!("expected RowCompare");
        }
    }

    #[test]
    fn help_modal_short_terminal_does_not_panic() {
        let t = make_table(b"a\tb\n1\t2\n");
        let mut app = App::new(t, None, None);
        // viewport_rows = 2 => term_h = 6 (< 8), which previously panicked in clamp(8, term_h)
        app.viewport_rows = 2;
        app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Help(_)));
        app.handle_key(key('j'));
        app.handle_key(key('G'));
        app.handle_key(key('k'));
        app.handle_key(key('q'));
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[test]
    fn row_detail_duplicate_kv_keys_expand_separately_and_filter_accurately() {
        let t = make_table(
            b"id\tattributes\n1\tTag=a;ID=1;Tag=b\n2\tTag=b;ID=2\n3\tTag=c;ID=3\n",
        );
        let mut app = App::new(t, None, None);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        let rows = match &app.mode {
            Mode::RowDetail(d) => d.display_rows(),
            _ => panic!("expected RowDetail"),
        };
        // id + attributes header + Tag=a + ID=1 + Tag=b => 5 rows
        assert_eq!(rows.len(), 5);
        assert_eq!(rows[2].kv_key.as_deref(), Some("Tag"));
        assert_eq!(rows[2].value, "a");
        assert_eq!(rows[4].kv_key.as_deref(), Some("Tag"));
        assert_eq!(rows[4].value, "b");

        // Move to `Tag=b` (index 4), copy with `y`, and filter with `=`
        for _ in 0..4 {
            app.handle_key(key('j'));
        }
        app.handle_key(key('y'));
        assert_eq!(app.last_yanked.as_deref(), Some("b"));

        app.handle_key(key('='));
        // Rows 0 and 1 both have Tag=b
        assert_eq!(&*app.view().row_indices, &[0, 1]);

        // Undo and test exclude `!` on `Tag=a` (index 2)
        app.handle_key(key('u'));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_key(key('j'));
        app.handle_key(key('j'));
        app.handle_key(key('!'));
        assert_eq!(&*app.view().row_indices, &[1, 2]);
    }

    #[test]
    fn search_to_filter_ctrl_s_ctrl_x_ctrl_f_g_eq_g_bang_and_esc_highlight() {
        let t = make_table(
            b"gene\tstatus\tscore\n\
              EGFR\tPASS\t10\n\
              TP53\tFAIL\t20\n\
              egfr_dup\tPASS\t30\n\
              BRAF\tPASS\t40\n",
        );
        let mut app = App::new(t, None, None);

        // 1. Live `/` Ctrl+s on lowercase "egfr" -> keep filter `$gene ~ /egfr/i`
        app.handle_key(key('/'));
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        for c in "egfr".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(ctrl('s'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(&*app.view().row_indices, &[0, 2]);
        assert_eq!(app.view().filter_rules.last().unwrap().expr, "$gene ~ /egfr/i");

        // Pop filter with Esc
        app.handle_key(esc());
        assert_eq!(&*app.view().row_indices, &[0, 1, 2, 3]);

        // 2. Live `/` Ctrl+x on uppercase "PASS" -> exclude filter `"PASS" not in $0`
        app.handle_key(key('/'));
        for c in "PASS".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(ctrl('x'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(&*app.view().row_indices, &[1]);
        assert_eq!(
            app.view().filter_rules.last().unwrap().expr,
            "\"PASS\" not in $0"
        );
        app.handle_key(esc());
        assert_eq!(&*app.view().row_indices, &[0, 1, 2, 3]);

        // 3. Live `/` Ctrl+f on "EGFR" -> FilterModal in Insert mode with `"EGFR" in $0`
        app.handle_key(key('/'));
        for c in "EGFR".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(ctrl('f'));
        match app.mode {
            Mode::FilterModal(ref fm) => {
                assert_eq!(fm.edit_mode, modals::FilterEditMode::Insert);
                assert_eq!(fm.rules[fm.cursor].expr, "\"EGFR\" in $0");
                assert_eq!(fm.text_cursor, "\"EGFR\" in $0".len());
            }
            _ => panic!("expected FilterModal"),
        }
        app.handle_key(esc());
        app.handle_key(esc());

        // 4. Enter search sets highlight_active=true & pins phys_col; peeking right doesn't drift g= or n
        app.cursor = (0, 0); // gene column
        app.handle_key(key('/'));
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        for c in "egfr".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert!(app.last_search.as_ref().unwrap().highlight_active);
        assert_eq!(app.last_search.as_ref().unwrap().phys_col, Some(0));

        // Peek right to status column, then press `n` -> jumps back to gene column (col 0)!
        app.handle_key(key('l'));
        assert_eq!(app.cursor.1, 1);
        app.handle_key(key('n'));
        assert_eq!(app.cursor.1, 0);

        // Peek right again, press `g=` -> filters on $gene (pinned phys_col=0), clears highlight_active
        app.handle_key(key('l'));
        app.handle_key(key('g'));
        app.handle_key(key('='));
        assert_eq!(&*app.view().row_indices, &[0, 2]);
        assert!(!app.last_search.as_ref().unwrap().highlight_active);

        // Press `n` -> re-enables highlight_active; first Esc clears highlight without popping filter;
        // second Esc pops the filter!
        app.handle_key(key('n'));
        assert!(app.last_search.as_ref().unwrap().highlight_active);
        app.handle_key(esc());
        assert!(!app.last_search.as_ref().unwrap().highlight_active);
        assert_eq!(app.view().filter_rules.len(), 1);
        app.handle_key(esc());
        assert!(app.view().filter_rules.is_empty());

        // 5. `g!` excludes matching rows
        app.handle_key(key('g'));
        app.handle_key(key('!'));
        assert_eq!(&*app.view().row_indices, &[1, 3]);
    }

    #[test]
    fn lifo_esc_pops_filter_added_after_drilldown_without_losing_drilldown_or_sort() {
        let t = make_table(
            b"chrom\tgene\tscore\n\
              chr1\tTP53\t10\n\
              chr1\tEGFR\t50\n\
              chr1\tBRAF\t30\n\
              chr2\tKRAS\t90\n",
        );
        let mut app = App::new(t, None, None);

        // Step 1: Drilldown `=` on chr1 (rows 0, 1, 2)
        app.handle_key(key('='));
        assert_eq!(&*app.view().row_indices, &[0, 1, 2]);
        assert_eq!(app.view().filter_rules.len(), 1);
        assert!(app.view().filter_rules[0].is_drilldown);

        // Step 2: Add `:sort score:nr`
        ex::execute_ex_command(&mut app, "sort score:nr").unwrap();
        assert_eq!(&*app.view().row_indices, &[1, 2, 0]);

        // Step 3: Add `:filter $score >= 30` (non-drilldown rule after drilldown)
        ex::execute_ex_command(&mut app, "filter $score >= 30").unwrap();
        assert_eq!(&*app.view().row_indices, &[1, 2]);
        assert_eq!(app.view().filter_rules.len(), 2);

        // First Esc pops ONLY `:filter $score >= 30`, keeping `=` drilldown AND `:sort score:nr`!
        app.handle_key(esc());
        assert_eq!(app.view().filter_rules.len(), 1);
        assert!(app.view().filter_rules[0].is_drilldown);
        assert_eq!(&*app.view().row_indices, &[1, 2, 0]);
        assert!(app.view().sort_spec.is_some());

        // Second Esc pops `=` drilldown while STILL preserving `:sort score:nr`!
        app.handle_key(esc());
        assert!(app.view().filter_rules.is_empty());
        assert!(app.view().sort_spec.is_some());
        assert_eq!(&*app.view().row_indices, &[3, 1, 2, 0]);
    }

    #[test]
    fn gff_dot_treated_as_na_in_clean_and_row_detail_hide_na() {
        let gff = "##gff-version 3\n\
                   chr1\thavana\tgene\t100\t200\t.\t+\t.\tID=g1\n\
                   chr1\thavana\texon\t150\t200\t.\t+\t.\tID=e1\n";
        let t = DataTable::from_reader_with_format(
            gff.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::Gff,
        )
        .unwrap();
        let mut app = App::new(t, None, None);

        // RowDetail hide_na hides "." fields (score & phase) on GFF
        app.handle_key(enter());
        match &app.mode {
            Mode::RowDetail(d) => {
                assert_eq!(d.field_counts(), (7, 9));
            }
            _ => panic!("expected RowDetail"),
        }
        app.handle_key(key('H')); // toggle hide_na
        match &app.mode {
            Mode::RowDetail(d) => {
                assert_eq!(d.visible_fields().len(), 7);
            }
            _ => panic!("expected RowDetail"),
        }
        app.handle_key(esc());

        // `:clean` recognizes all-"." columns (score, phase) as all-NA and preserves constant cols
        let outcome = crate::ops::clean_empty_columns(&app.table, app.view());
        assert_eq!(outcome.hidden_col_names, vec!["score", "phase"]);
    }

    #[test]
    fn status_msg_auto_clears_on_motions_and_visual_entry() {
        let t = make_table(b"a\tb\n1\t2\n3\t4\n");
        let mut app = App::new(t, None, None);

        app.status_msg = Some("stale message".into());
        app.handle_key(key('j'));
        assert!(app.status_msg.is_none());

        app.status_msg = Some("stale message 2".into());
        app.handle_key(key('l'));
        assert!(app.status_msg.is_none());

        app.status_msg = Some("stale before visual".into());
        app.handle_key(key('V'));
        assert!(matches!(app.mode, Mode::VisualLine { .. }));
        assert!(app.status_msg.is_none());
        app.handle_key(esc());
    }

    #[test]
    fn normal_smart_sort_s_and_upper_s_numeric_and_toggle_clear() {
        let t = make_table(b"gene\tpos\nA\t100\nB\t2\nC\t10\nD\tNA\n");
        let mut app = App::new(t, None, None);

        // Move to numeric `pos` column
        app.handle_key(key('l'));
        assert_eq!(app.cursor.1, 1);

        // `s` sorts ascending numerically (2, 10, 100, NA)
        app.handle_key(key('s'));
        assert_eq!(app.visible_cell(0, 1), "2");
        assert_eq!(app.visible_cell(1, 1), "10");
        assert_eq!(app.visible_cell(2, 1), "100");
        assert_eq!(app.visible_cell(3, 1), "NA");
        assert!(app.view().sort_spec.as_ref().unwrap()[0].numeric);
        assert!(!app.view().sort_spec.as_ref().unwrap()[0].reverse);

        // Pressing `s` again on same column toggles sort off
        app.handle_key(key('s'));
        assert!(app.view().sort_spec.is_none());
        assert_eq!(app.status_msg.as_deref(), Some("Cleared sort"));
        assert_eq!(app.visible_cell(0, 1), "100");

        // `S` sorts descending numerically (100, 10, 2, NA)
        app.handle_key(key('S'));
        assert_eq!(app.visible_cell(0, 1), "100");
        assert_eq!(app.visible_cell(1, 1), "10");
        assert_eq!(app.visible_cell(2, 1), "2");
        assert!(app.view().sort_spec.as_ref().unwrap()[0].reverse);

        // Pressing `S` again clears sort
        app.handle_key(key('S'));
        assert!(app.view().sort_spec.is_none());
        assert_eq!(app.status_msg.as_deref(), Some("Cleared sort"));
    }

    #[test]
    fn normal_y_upper_y_visual_upper_y_headers_and_visual_col_o_keep_only() {
        let t = make_table(b"c1\tc2\tc3\tc4\na1\tb1\tc1v\td1\na2\tb2\tc2v\td2\n");
        let mut app = App::new(t, None, None);

        // Normal `y` copies current cell
        app.handle_key(key('l')); // (0, 1) = "b1"
        app.handle_key(key('y'));
        assert_eq!(app.last_yanked.as_deref(), Some("b1"));
        assert!(app.status_msg.as_deref().unwrap().contains("Copied cell (c2): b1"));

        // Normal `Y` copies full visible row as TSV
        app.handle_key(key('Y'));
        assert_eq!(app.last_yanked.as_deref(), Some("a1\tb1\tc1v\td1"));
        assert_eq!(app.status_msg.as_deref(), Some("Copied row #1 (4 cols)"));

        // VisualLine `Y` copies with header row prepended
        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.handle_key(key('Y'));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(
            app.last_yanked.as_deref(),
            Some("c1\tc2\tc3\tc4\na1\tb1\tc1v\td1\na2\tb2\tc2v\td2")
        );

        // VisualCol `o` keeps ONLY selected columns (c2..=c3) and is undoable with `u`
        app.handle_key(key('0'));
        app.handle_key(key('l')); // col 1 (c2)
        app.handle_key(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::CONTROL));
        app.handle_key(key('l')); // col 2 (c3)
        app.handle_key(key('o'));
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.view().col_order, vec![1, 2]);
        assert_eq!(app.status_msg.as_deref(), Some("Kept 2 column(s) (u to undo)"));

        // Undo restores all 4 columns
        app.handle_key(key('u'));
        assert_eq!(app.view().col_order, vec![0, 1, 2, 3]);
    }

    #[test]
    fn gc_fuzzy_col_jump_and_pipe_column_motion() {
        let t = make_table(
            b"chrom\tpos\tref\talt\tgene_symbol\tmaf\n\
              1\t100\tA\tG\tTP53\t0.1\n",
        );
        let mut app = App::new(t, None, None);

        // Hide `ref` (col 2) to verify `gc` only lists visible columns
        app.handle_key(key('2'));
        app.handle_key(key('l'));
        app.handle_key(key('x'));
        assert_eq!(app.view().col_order.len(), 5);
        app.handle_key(key('0'));

        // Open `gc` fuzzy column jumper
        app.handle_key(key('g'));
        app.handle_key(key('c'));
        match &app.mode {
            Mode::ColJump(cj) => {
                assert_eq!(cj.items.len(), 5);
                assert!(cj.items.iter().all(|it| !it.display_label.contains("ref")));
            }
            _ => panic!("expected Mode::ColJump"),
        }

        // Type "gene" and press Enter -> jumps cursor to `gene_symbol` (visible col 3) without hiding any cols
        for ch in "gene".chars() {
            app.handle_key(key(ch));
        }
        app.handle_key(enter());
        assert_eq!(app.mode, Mode::Normal);
        assert_eq!(app.cursor.1, 3);
        assert_eq!(app.visible_cell(0, app.cursor.1), "TP53");
        assert_eq!(app.view().col_order.len(), 5);

        // `<N>|` jumps to 1-based visible col N, clamped to vis_cols - 1
        app.handle_key(key('2'));
        app.handle_key(key('|'));
        assert_eq!(app.cursor.1, 1); // 1-based 2 -> index 1 (`pos`)

        app.handle_key(key('1'));
        app.handle_key(key('5'));
        app.handle_key(key('|'));
        assert_eq!(app.cursor.1, 4); // clamped to last visible col (`maf`)
    }

    #[test]
    fn space_bookmarks_stay_off_history_stack_and_bracket_m_jumps_wraparound() {
        let t = make_table(b"id\tval\nr0\t10\nr1\t20\nr2\t30\nr3\t40\nr4\t50\n");
        let mut app = App::new(t, None, None);

        // Bookmark rows 1 and 3 with Space — must NOT push onto HistoryStack!
        app.handle_key(key('j')); // row 1
        app.handle_key(key(' '));
        app.handle_key(key('2'));
        app.handle_key(key('j')); // row 3
        app.handle_key(key(' '));
        assert_eq!(app.view().bookmarked_rows.len(), 2);
        assert!(!app.history.can_undo());

        // Jump with ]m (wraps from row 3 -> row 1 -> row 3)
        app.handle_key(key(']'));
        app.handle_key(key('m'));
        assert_eq!(app.cursor.0, 1);
        app.handle_key(key(']'));
        app.handle_key(key('m'));
        assert_eq!(app.cursor.0, 3);

        // Jump with [m (wraps from row 1 -> row 3)
        app.handle_key(key('['));
        app.handle_key(key('m'));
        assert_eq!(app.cursor.0, 1);
        app.handle_key(key('['));
        app.handle_key(key('m'));
        assert_eq!(app.cursor.0, 3);
    }

    #[test]
    fn wave_g_row_detail_stepping_persistent_hide_na_enter_jump_and_footer_status() {
        let t = make_table(b"gene\tnote\tmaf\nMTOR\tNA\t0.42\nTP53\tok\t0.15\nBRAF\tNA\t0.88\n");
        let mut app = App::new(t, None, None);

        // Open RowDetail on row 0, toggle hide_na with H, move to maf (col_idx 2)
        app.handle_key(enter());
        app.handle_key(key('H'));
        app.handle_key(key('j')); // maf
        app.handle_key(key('y'));
        match app.mode {
            Mode::RowDetail(ref d) => {
                assert!(d.hide_na);
                assert_eq!(d.row_idx, 0);
                assert_eq!(d.status_msg.as_deref(), Some("Copied maf"));
            }
            _ => panic!("expected RowDetail"),
        }

        // Step to next row via ']' — preserves hide_na and stays on maf (col_idx 2)
        app.handle_key(key(']'));
        assert_eq!(app.cursor.0, 1);
        match app.mode {
            Mode::RowDetail(ref d) => {
                assert!(d.hide_na);
                assert_eq!(d.row_idx, 1);
                let rows = d.display_rows();
                assert_eq!(rows[d.cursor].label, "maf");
                assert_eq!(rows[d.cursor].value, "0.15");
            }
            _ => panic!("expected RowDetail"),
        }

        // Unmatched search reports "Pattern not found" in detail.status_msg
        app.handle_key(key('/'));
        for c in "zzzzz".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert!(matches!(
            app.mode,
            Mode::RowDetail(ref d) if d.status_msg.as_deref() == Some("Pattern not found")
        ));

        // Step back with Left arrow -> row 0
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        assert_eq!(app.cursor.0, 0);

        // Enter jumps main grid cursor.1 to maf (col 2) and closes RowDetail
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.cursor.1, 2);

        // Reopening RowDetail remembers persistent detail_hide_na == true
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::RowDetail(ref d) if d.hide_na));
    }

    #[test]
    fn wave_g_row_compare_id_labels_copy_and_eq_bang_filter() {
        let t = make_table(b"gene\tmaf\tstatus\nTP53\t0.10\tpass\nMTOR\t0.50\tfail\nTP53\t0.90\tpass\n");
        let mut app = App::new(t, None, None);

        // Select rows 0 and 1 via VisualLine -> Enter
        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.handle_key(enter());
        match app.mode {
            Mode::RowCompare(ref cmp) => {
                assert_eq!(cmp.row_labels, vec!["Row #1 (TP53)", "Row #2 (MTOR)"]);
            }
            _ => panic!("expected RowCompare"),
        }

        // 'y' copies focused field comparison row as TSV and sets cmp.status_msg
        app.handle_key(key('y'));
        assert_eq!(app.last_yanked.as_deref(), Some("gene\tTP53\tMTOR"));
        assert!(matches!(
            app.mode,
            Mode::RowCompare(ref cmp) if cmp.status_msg.as_deref() == Some("Copied gene (TSV)")
        ));

        // 'M' copies full visible comparison table as Markdown
        app.handle_key(key('M'));
        let md = app.last_yanked.as_deref().unwrap_or("");
        assert!(md.contains("| Field | Row #1 (TP53) | Row #2 (MTOR) |"));
        assert!(md.contains("| gene | TP53 | MTOR |"));

        // '=' keeps rows matching first compared row's value for focused field (gene == "TP53")
        app.handle_key(key('='));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 2]);
        app.handle_key(key('q')); // pop filter back to 3 rows

        // '!' excludes rows matching first compared row's value (gene != "TP53")
        app.cursor = (0, 0);
        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.handle_key(enter());
        app.handle_key(key('!'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[1]);
    }

    #[test]
    fn wave_g_command_palette_enter_range_filtering_and_unified_line_editing() {
        let t = make_table(b"gene\tconst_col\tmaf\nTP53\tsame\t0.1\nMTOR\tsame\t0.5\n");
        let mut app = App::new(t, None, None);

        // Command palette: type "sav" (unique strict prefix of arg-taking "saveas") + Enter -> populates "saveas "
        app.handle_key(key(':'));
        for c in "sav".chars() {
            app.handle_key(key(c));
        }
        // Note: "sav" is an alias of "saveas", so navigate palette with Down + Enter
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(enter());
        match app.mode {
            Mode::Command(ref cmd) => {
                assert_eq!(cmd.input, "saveas ");
                assert_eq!(cmd.cursor, "saveas ".len());
            }
            _ => panic!("expected Command mode with 'saveas ' populated"),
        }

        // Unified line-editing in Command: Vim 3-class Ctrl+w / Alt+Backspace, Ctrl+u
        for c in "out.tsv".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert!(matches!(app.mode, Mode::Command(ref c) if c.input == "saveas out."));
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
        assert!(matches!(app.mode, Mode::Command(ref c) if c.input == "saveas out"));
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert!(matches!(app.mode, Mode::Command(ref c) if c.input == "saveas "));
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(matches!(app.mode, Mode::Command(ref c) if c.input.is_empty()));

        // Zero-arg command via palette strict prefix: "transp" + Enter executes transpose directly!
        for c in "transp".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.view().transposed);

        // Unified line-editing in Search (/): Left, insert, Home, Delete, Ctrl+w, Ctrl+u
        app.handle_key(key('/'));
        for c in "ab cd".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app.handle_key(key('X'));
        assert!(matches!(app.mode, Mode::Search(ref s) if s.query == "ab cXd" && s.cursor == 5));
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert!(matches!(app.mode, Mode::Search(ref s) if s.query == "ab d" && s.cursor == 3));
        app.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Search(ref s) if s.query == "b d" && s.cursor == 0));
        app.handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::CONTROL));
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        assert!(matches!(app.mode, Mode::Search(ref s) if s.query.is_empty() && s.cursor == 0));
    }

    #[test]
    fn wave_g_help_three_stage_esc() {
        let t = make_table(b"a\n1\n");
        let mut app = App::new(t, None, None);

        app.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        app.handle_key(key('/'));
        for c in "sort".chars() {
            app.handle_key(key(c));
        }
        assert!(matches!(app.mode, Mode::Help(ref h) if h.searching && h.query == "sort"));

        // 1st Esc: exits search-typing, KEEPING filtered query
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Help(ref h) if !h.searching && h.query == "sort"));

        // 2nd Esc: clears query, stays in Help
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Help(ref h) if !h.searching && h.query.is_empty()));

        // 3rd Esc: closes Help
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal));
    }

    #[cfg(feature = "excel")]
    #[test]
    fn gs_sheet_picker_fuzzy_filter_switch_and_render() {
        use ratatui::Terminal;
        use ratatui::backend::TestBackend;
        use rust_xlsxwriter::Workbook;

        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "vitab_gs_picker_{}_{nanos}.xlsx",
            std::process::id()
        ));

        let mut wb = Workbook::new();
        let ws1 = wb.add_worksheet();
        ws1.set_name("Patients").unwrap();
        ws1.write_string(0, 0, "id").unwrap();
        ws1.write_string(1, 0, "P1").unwrap();

        let ws2 = wb.add_worksheet();
        ws2.set_name("LabResults").unwrap();
        ws2.write_string(0, 0, "gene").unwrap();
        ws2.write_string(1, 0, "BRAF").unwrap();

        let ws3 = wb.add_worksheet();
        ws3.set_name("Summary").unwrap();
        ws3.write_string(0, 0, "metric").unwrap();
        ws3.write_string(1, 0, "count").unwrap();
        wb.save(&path).unwrap();

        let (table, meta) = crate::excel::load_excel_sheet(&path, None, true).unwrap();
        let mut app = App::new(table, Some(path.clone()), None);
        app.excel_meta = Some(meta);
        // Undo restores the sheet while keeping the edit available for repeat.
        for c in "ddu".chars() {
            app.handle_key(key(c));
        }
        assert!(app.last_table_edit.is_some());
        assert!(!app.history.has_unsaved_export());

        // Status bar shows `Sheet:Patients(1/3)` and `[RO]`
        let backend = TestBackend::new(100, 20);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| render::draw(f, &app))
            .unwrap();
        let rendered_normal: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered_normal.contains("Sheet:Patients(1/3)"));
        assert!(rendered_normal.contains("[RO]"));

        // Press `gs` to open SheetPicker
        app.handle_key(key('g'));
        app.handle_key(key('s'));
        assert!(matches!(app.mode, Mode::SheetPicker(_)));

        // Render SheetPicker modal smoke test
        terminal
            .draw(|f| render::draw(f, &app))
            .unwrap();
        let rendered_modal: String = terminal
            .backend()
            .buffer()
            .content()
            .iter()
            .map(|c| c.symbol())
            .collect();
        assert!(rendered_modal.contains("Switch Excel Sheet"));
        assert!(rendered_modal.contains("[active]"));

        // Fuzzy filter "lab" -> narrows to LabResults, Enter switches sheet
        for c in "lab".chars() {
            app.handle_key(key(c));
        }
        assert!(matches!(
            app.mode,
            Mode::SheetPicker(ref sp) if sp.filtered == vec![1]
        ));
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.excel_meta.as_ref().unwrap().active_index, 1);
        assert_eq!(app.table.cell(0, 0), "BRAF");
        assert!(
            app.status_msg
                .as_deref()
                .unwrap()
                .contains("Switched to sheet 'LabResults' (2/3)")
        );
        app.handle_key(key('.'));
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
        assert!(app.status_msg.as_deref().unwrap().starts_with("No edit to repeat"));

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn all_visible_cols_search_handles_quoted_reordered_duplicate_ragged_and_extra_cols() {
        let csv = "a,b,c\n\"x,1\",target,\"hello,world\"\n\"y,2\"\n\"z,3\",other,\"target\"\n";
        let mut table = DataTable::from_reader(
            csv.as_bytes(),
            false,
            LoadOptions {
                delimiter: b',',
                has_header: true,
                quote: Some(b'"'),
            },
        )
        .unwrap();
        let extra =
            table.append_column("extra".into(), vec!["e0".into(), "target".into(), "e2".into()]);
        let mut view = TableView::initial(&table);
        // Reordered + duplicate (col 2 appears twice) + extra col
        view.col_order = vec![extra, 2, 0, 2, 1];
        let app = App::new(table, None, Some(view));

        // Matches:
        // row 0: vis_col 4 (phys 1 = "target")
        // row 1: vis_col 0 (phys extra = "target")
        // row 2: vis_col 1 (phys 2 = "target") and vis_col 3 (phys 2 = "target")
        assert_eq!(
            app.count_search_matches("target", SearchScope::AllVisibleCols),
            4
        );

        let search = LastSearch {
            query: "target".to_string(),
            forward: true,
            scope: SearchScope::AllVisibleCols,
            exact_cell: false,
            phys_col: None,
            highlight_active: true,
            options: SearchOptions::default(),
        };

        // Forward traversal with wrap-around from (0, 0)
        assert_eq!(app.find_next_match(&search, true, (0, 0)), Some((0, 4)));
        assert_eq!(app.find_next_match(&search, true, (0, 4)), Some((1, 0)));
        assert_eq!(app.find_next_match(&search, true, (1, 0)), Some((2, 1)));
        assert_eq!(app.find_next_match(&search, true, (2, 1)), Some((2, 3)));
        assert_eq!(app.find_next_match(&search, true, (2, 3)), Some((0, 4)));

        // Backward traversal with wrap-around from (2, 3)
        assert_eq!(app.find_next_match(&search, false, (2, 3)), Some((2, 1)));
        assert_eq!(app.find_next_match(&search, false, (2, 1)), Some((1, 0)));
        assert_eq!(app.find_next_match(&search, false, (1, 0)), Some((0, 4)));
        assert_eq!(app.find_next_match(&search, false, (0, 4)), Some((2, 3)));
    }

    #[test]
    fn row_compare_duplicate_kv_keys_filter_distinguishes_comma_value() {
        let t = make_table(b"attributes\nTag=a;Tag=b\nTag=c\nTag=a,b\n");
        let mut app = App::new(t, None, None);

        // V -> j -> Enter compares rows 0 (Tag=a;Tag=b) and 1 (Tag=c)
        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::RowCompare(_)));

        // Move to `  └─ Tag` sub-row and press '='
        app.handle_key(key('j'));
        app.handle_key(key('='));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(
            app.view().filter_rules[0].expr,
            "(has_kv($attributes, \"Tag\", \"a\") && has_kv($attributes, \"Tag\", \"b\"))"
        );
        // Must select reference row 0 ONLY, NOT row 2 (single literal value "a,b")!
        assert_eq!(app.view().row_indices.as_ref(), &[0]);

        // Undo, return to row 0, reopen RowCompare (rows 0 & 1), and press '!' to exclude reference row 0
        app.handle_key(key('u'));
        app.handle_key(key('k'));
        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        app.handle_key(key('j'));
        app.handle_key(key('!'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[1, 2]);
    }

    #[test]
    fn row_compare_missing_kv_key_in_reference_row_refuses_quick_filter() {
        // Row 0 has no NOTE key; Row 1 has explicit NOTE=; Row 2 has NOTE=ok
        let t = make_table(b"info\nDP=10\nDP=20;NOTE=\nDP=30;NOTE=ok\n");
        let mut app = App::new(t, None, None);

        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::RowCompare(_)));

        // Row 0 = info header, Row 1 = DP, Row 2 = NOTE (missing in reference row 0)
        app.handle_key(key('j'));
        app.handle_key(key('j'));
        app.handle_key(key('='));
        // Must stay in RowCompare with error message, without changing view or history!
        assert!(matches!(
            app.mode,
            Mode::RowCompare(ref cmp) if cmp.status_msg.as_deref().is_some_and(|m| m.contains("NOTE"))
        ));
        assert_eq!(app.view().row_indices.len(), 3);
        assert!(!app.history.can_undo());

        // '!' on missing key must also be refused cleanly
        app.handle_key(key('!'));
        assert!(matches!(app.mode, Mode::RowCompare(_)));
        assert_eq!(app.view().row_indices.len(), 3);
        assert!(!app.history.can_undo());
    }

    #[test]
    fn command_history_ghost_autosuggestion_ctrl_r_ctrl_p_n_and_persistence() {
        let t = make_table(b"gene\tmaf\tscore\nTP53\t0.01\t10\nEGFR\t0.20\t20\nALK\t0.05\t30\n");
        let mut app = App::new(t, None, None);

        // 1. Cross-session persistence via temp file.
        let tmp_dir = std::env::temp_dir().join(format!(
            "vitab_cmd_hist_test_{}_{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let hist_path = tmp_dir.join("cmd_history");
        app.set_command_history_path(Some(hist_path.clone()));

        let run_cmd = |app: &mut App, s: &str| {
            app.handle_key(key(':'));
            for c in s.chars() {
                app.handle_key(key(c));
            }
            app.handle_key(enter());
        };
        run_cmd(&mut app, "filter $gene == \"TP53\"");
        assert_eq!(app.view().row_indices.len(), 1);
        run_cmd(&mut app, "clear");
        assert_eq!(app.view().row_indices.len(), 3);
        run_cmd(&mut app, "sort -k maf:n");
        // Duplicate command moves to newest without duplicating.
        run_cmd(&mut app, "filter $gene == \"TP53\"");
        assert_eq!(
            app.command_history,
            vec![
                "clear".to_string(),
                "sort -k maf:n".to_string(),
                "filter $gene == \"TP53\"".to_string(),
            ]
        );
        // Pure exit command :q is not recorded.
        app.record_command_history("q");
        app.record_command_history("q!");
        assert_eq!(app.command_history.len(), 3);

        // Reload in a brand-new App instance -> history restored from disk!
        let mut app2 = App::new(
            make_table(b"gene\tmaf\tscore\nTP53\t0.01\t10\nEGFR\t0.20\t20\nALK\t0.05\t30\n"),
            None,
            None,
        );
        app2.set_command_history_path(Some(hist_path.clone()));
        assert_eq!(app2.command_history, app.command_history);

        // 2. Fish-style inline ghost autosuggestion: Tab accepts, Enter runs!
        app2.handle_key(key(':'));
        for c in "fil".chars() {
            app2.handle_key(key(c));
        }
        // Tab accepts the History ghost suggestion into solid input (does NOT execute yet).
        app2.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(
            app2.mode,
            Mode::Command(ref c) if c.input == "filter $gene == \"TP53\"" && c.cursor == c.input.len()
        ));
        assert_eq!(app2.view().row_indices.len(), 3);
        // Now Enter executes it!
        app2.handle_key(enter());
        assert!(matches!(app2.mode, Mode::Normal));
        assert_eq!(app2.view().row_indices.len(), 1);

        // Reset filter to test Right / Alt+Right ghost acceptance & contextual completion ghost.
        run_cmd(&mut app2, "clear");
        app2.handle_key(key(':'));
        for c in "sort ".chars() {
            app2.handle_key(key(c));
        }
        // Alt+Right accepts next word chunk "-k " from "sort -k maf:n".
        app2.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT));
        assert!(matches!(
            app2.mode,
            Mode::Command(ref c) if c.input == "sort -k "
        ));
        // Right at end of line accepts the rest of the ghost suggestion.
        app2.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(matches!(
            app2.mode,
            Mode::Command(ref c) if c.input == "sort -k maf:n"
        ));
        app2.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // Contextual completion ghost (when no history matches): ":set l" + Right -> "set light".
        app2.handle_key(key(':'));
        for c in "set l".chars() {
            app2.handle_key(key(c));
        }
        app2.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(matches!(
            app2.mode,
            Mode::Command(ref c) if c.input == "set light"
        ));
        app2.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // Exact canonical command ':w' must NEVER ghost-escalate to force-overwrite ':w!' on Right.
        app2.handle_key(key(':'));
        app2.handle_key(key('w'));
        app2.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(matches!(
            app2.mode,
            Mode::Command(ref c) if c.input == "w"
        ));
        app2.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 3. Ctrl+r interactive reverse history search: BOTH Tab and Enter fill (never execute!),
        //    and Esc restores the pre-Ctrl+r draft.
        app2.handle_key(key(':'));
        for c in "draft".chars() {
            app2.handle_key(key(c));
        }
        app2.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        assert!(matches!(app2.mode, Mode::Command(ref c) if c.history_search));
        // Esc cancels and restores "draft".
        app2.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(
            app2.mode,
            Mode::Command(ref c) if !c.history_search && c.input == "draft"
        ));

        // Re-enter Ctrl+r, search "tp53", press Enter -> fills into : bar WITHOUT executing!
        app2.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        for c in "tp53".chars() {
            app2.handle_key(key(c));
        }
        app2.handle_key(enter());
        assert!(matches!(
            app2.mode,
            Mode::Command(ref c) if !c.history_search && c.input == "filter $gene == \"TP53\""
        ));
        assert_eq!(app2.view().row_indices.len(), 3, "first Enter in Ctrl+r must fill, not execute");
        // Second Enter executes!
        app2.handle_key(enter());
        assert!(matches!(app2.mode, Mode::Normal));
        assert_eq!(app2.view().row_indices.len(), 1);

        // 4. Ctrl+p / Ctrl+n prefix-filtered history navigation + draft restoration.
        app2.handle_key(key(':'));
        for c in "sort".chars() {
            app2.handle_key(key(c));
        }
        app2.handle_key(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
        assert!(matches!(
            app2.mode,
            Mode::Command(ref c) if c.input == "sort -k maf:n"
        ));
        app2.handle_key(KeyEvent::new(KeyCode::Char('n'), KeyModifiers::CONTROL));
        assert!(matches!(
            app2.mode,
            Mode::Command(ref c) if c.input == "sort"
        ));
        app2.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 5. Empty ':' palette Recent section:
        //    (a) Immediate Tab (without Down) fills highlighted Recent row 0.
        app2.handle_key(key(':'));
        app2.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(
            app2.mode,
            Mode::Command(ref c) if c.input == "filter $gene == \"TP53\""
        ));
        app2.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        //    (b) Case-insensitive Alt+Right normalizes prefix casing ("FIL" + Alt+Right -> "filter ").
        app2.handle_key(key(':'));
        for c in "FIL".chars() {
            app2.handle_key(key(c));
        }
        app2.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::ALT));
        assert!(matches!(
            app2.mode,
            Mode::Command(ref c) if c.input == "filter "
        ));
        app2.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        //    (c) Ctrl+r with 0 matches + Right stays in history_search without discarding query.
        app2.handle_key(key(':'));
        app2.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        for c in "no_such_cmd_xyz".chars() {
            app2.handle_key(key(c));
        }
        app2.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(matches!(
            app2.mode,
            Mode::Command(ref c) if c.history_search && c.history_query == "no_such_cmd_xyz"
        ));
        app2.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app2.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        //    (d) Empty ':' + Down + Enter fills Recent row 1 (does NOT execute).
        app2.handle_key(key(':'));
        // selected starts at 0 (most recent = "filter $gene == \"TP53\""), Down -> 1 ("clear")
        app2.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app2.handle_key(enter());
        assert!(matches!(
            app2.mode,
            Mode::Command(ref c) if c.input == "clear"
        ));
        assert_eq!(app2.view().row_indices.len(), 1, "Enter on Recent fills first");
        app2.handle_key(enter());
        assert_eq!(app2.view().row_indices.len(), 3, "second Enter executes filled Recent");

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn r1_tomd_zz_q_snapshot_cut_undo_at_space_completion_row_detail_and_help_scroll() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let tmp_dir =
            std::env::temp_dir().join(format!("vitab_r1_tui_{}_{nanos}", std::process::id()));
        std::fs::create_dir_all(&tmp_dir).unwrap();

        // 1. `:tomd` & `ZZ` unified write policy:
        //    - `:tomd` refuses save_target without `!`, refuses `.xlsx`, and hints `:tomd!` on collision
        //    - `ZZ` refuses `.xlsx` / `.zst`
        let tsv_path = tmp_dir.join("input.tsv");
        let saved_tsv = tmp_dir.join("saved.tsv");
        std::fs::write(&tsv_path, "gene\tINFO\nTP53\t1000G;DP=42\nEGFR\tDP=10\nKRAS\tDP=5\n")
            .unwrap();
        std::fs::write(&saved_tsv, "KEEP_TSV").unwrap();

        let table = DataTable::from_path(&tsv_path, LoadOptions::default()).unwrap();
        let mut app = App::new(table, Some(tsv_path.clone()), None);
        app.save_target = Some(saved_tsv.clone());

        let err_tomd_save_target = ex::execute_ex_command(
            &mut app,
            &format!("tomd {}", saved_tsv.display()),
        )
        .unwrap_err();
        assert!(
            err_tomd_save_target.contains(":tomd!"),
            "tomd collision must hint :tomd!: {err_tomd_save_target}"
        );
        assert_eq!(std::fs::read_to_string(&saved_tsv).unwrap(), "KEEP_TSV");

        let xlsx_out = tmp_dir.join("out.xlsx");
        let err_tomd_xlsx = ex::execute_ex_command(
            &mut app,
            &format!("tomd! {}", xlsx_out.display()),
        )
        .unwrap_err();
        assert!(
            err_tomd_xlsx.to_lowercase().contains("excel") || err_tomd_xlsx.contains(".xlsx"),
            "tomd! must refuse .xlsx: {err_tomd_xlsx}"
        );
        assert!(!xlsx_out.exists());

        let zst_out = tmp_dir.join("out.tsv.zst");
        app.save_target = Some(zst_out.clone());
        app.handle_key(key('Z'));
        let zz_action = app.handle_key(key('Z'));
        assert_eq!(zz_action, AppAction::Continue, "ZZ to .zst must not quit");
        assert!(!zst_out.exists());

        // 2. `q` popping top filter layer preserves earlier `@file` frozen snapshot!
        let list_path = tmp_dir.join("my genes.tsv");
        std::fs::write(&list_path, "sym\nTP53\nEGFR\n").unwrap();
        app.apply_filter_expr(format!("$gene in @\"{}\":$sym", list_path.display()))
            .unwrap();
        assert_eq!(app.view().row_indices.len(), 2);
        app.apply_filter_expr("$gene == \"TP53\"".to_string())
            .unwrap();
        assert_eq!(app.view().row_indices.len(), 1);
        // Mutate the external file on disk before popping the top filter layer with `q`
        std::fs::write(&list_path, "sym\nKRAS\n").unwrap();
        let pop_action = app.handle_key(key('q'));
        assert_eq!(pop_action, AppAction::Continue);
        assert_eq!(
            app.view().row_indices.len(),
            2,
            "popping top filter layer must keep frozen @file snapshot (TP53 + EGFR)"
        );

        // 3. `CutModal` Checklist `u` undo restores original duplicate columns!
        let mut app_cut = App::new(
            DataTable::from_owned(
                Some(vec!["a".into(), "b".into(), "c".into()]),
                vec![vec!["1".into(), "2".into(), "3".into()]],
                b'\t',
                None,
            ),
            None,
            None,
        );
        let mut dup_view = app_cut.view().clone();
        dup_view.apply_col_order(&app_cut.table, vec![0, 0, 1]).unwrap();
        app_cut.push_view(dup_view);
        app_cut.handle_key(key('C')); // open CutModal in Checklist mode
        app_cut.handle_key(key(' ')); // toggle first column -> triggers checklist_dirty
        app_cut.handle_key(key('u')); // undo inside CutModal
        app_cut.handle_key(enter()); // apply
        assert_eq!(
            app_cut.view().col_order,
            vec![0, 0, 1],
            "CutModal Checklist undo must preserve original duplicate columns"
        );

        // 4. `FilterModal` `@` space-path completion quotes path and appends `:`
        let mut app_fm = App::new(
            DataTable::from_owned(
                Some(vec!["gene".into()]),
                vec![vec!["TP53".into()]],
                b'\t',
                None,
            ),
            None,
            None,
        );
        app_fm.handle_key(key('F'));
        let prefix = format!("$gene in @{}", tmp_dir.join("my").display());
        for c in prefix.chars() {
            app_fm.handle_key(key(c));
        }
        app_fm.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let Mode::FilterModal(ref fm) = app_fm.mode else {
            panic!("expected FilterModal");
        };
        let rule_expr = &fm.rules[0].expr;
        assert!(
            rule_expr.contains("@\"") && rule_expr.ends_with("\":$"),
            "spaced @file completion must quote path and append ':$': {rule_expr:?}"
        );
        app_fm.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app_fm.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 5. RowDetail VCF `1000G;DP=42` expansion + `last_max_value_scroll == Some(0)` guard
        let vcf_raw = "##fileformat=VCFv4.2\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n1\t100\t.\tA\tG\t50\tPASS\t1000G;DP=42\n";
        let vcf_table = DataTable::from_reader_with_format(
            vcf_raw.as_bytes(),
            false,
            LoadOptions::default(),
            BioFormat::Vcf,
        )
        .unwrap();
        let mut app_vcf = App::new(vcf_table, None, None);
        app_vcf.handle_key(enter()); // open RowDetail
        if let Mode::RowDetail(ref rd) = app_vcf.mode {
            let rows = rd.display_rows();
            assert!(
                rows.iter().any(|r| r.label.contains("1000G")),
                "VCF RowDetail must expand 1000G bare flag: {rows:?}"
            );
            rd.last_max_value_scroll.set(Some(0));
        } else {
            panic!("expected RowDetail");
        }
        app_vcf.handle_key(key('J'));
        if let Mode::RowDetail(ref rd) = app_vcf.mode {
            assert_eq!(
                rd.value_scroll, 0,
                "J must not increment value_scroll when last_max_value_scroll is Some(0)"
            );
        }

        // 6. HelpModal wrapped scroll cap reaches the bottom at narrow 60x16 viewport
        app_vcf.viewport_cols = 60;
        app_vcf.viewport_rows = 16;
        app_vcf.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app_vcf.handle_key(KeyEvent::new(KeyCode::F(1), KeyModifiers::NONE));
        app_vcf.handle_key(key('G'));
        let Mode::Help(ref help) = app_vcf.mode else {
            panic!("expected Help");
        };
        assert!(
            help.scroll > 50,
            "HelpModal G at 60x16 should scroll past raw line count to wrapped bottom, got {}",
            help.scroll
        );

        // 7. Terminal control-character sanitization escapes ESC/BEL/C1 cleanly
        let sanitized = widgets::sanitize_single_line("bad\x1b]0;INJECTED\x07\u{009b}31m");
        assert!(
            !sanitized.chars().any(char::is_control),
            "sanitized output must contain zero control chars: {sanitized:?}"
        );
        assert!(sanitized.contains("\\x1b"));
        assert!(sanitized.contains("\\x07"));

        // 8. R2-C1..C11 regression checks:
        //    - `:set wrap\u{3000}b` completion does not panic on non-ASCII whitespace
        let mut cmd_set = CommandState {
            input: "set wrap\u{3000}b".to_string(),
            cursor: "set wrap\u{3000}b".len(),
            ..CommandState::default()
        };
        ex::complete_command_input_for_app(&app, &mut cmd_set, false);
        assert!(cmd_set.input.contains("bar"));

        //    - `:tomd out.md.gz` and `:tomd! out.md.gz` rejected cleanly
        let gz_md = tmp_dir.join("out.md.gz");
        assert!(
            ex::execute_ex_command(&mut app, &format!("tomd! {}", gz_md.display())).is_err()
        );
        assert!(!gz_md.exists());

        //    - `:'<,'>tomd!` matches in range-capable command palette
        let range_hits = ex::match_commands_for_input("'<,'>tomd!");
        assert!(range_hits.iter().any(|s| s.name == "tomd!"));

        //    - `:sheet` completion quotes numeric sheet names like `"2026"`
        let mut app_sh = App::new(
            DataTable::from_owned(Some(vec!["a".into()]), vec![vec!["1".into()]], b'\t', None),
            None,
            None,
        );
        app_sh.excel_meta = Some(crate::excel::ExcelWorkbookMeta {
            path: std::path::PathBuf::from("book.xlsx"),
            sheets: vec!["Summary".to_string(), "2026".to_string()],
            active_index: 0,
            has_header: true,
        });
        let mut cmd_sh = CommandState {
            input: "sheet 20".to_string(),
            cursor: 8,
            ..CommandState::default()
        };
        ex::complete_command_input_for_app(&app_sh, &mut cmd_sh, false);
        assert_eq!(cmd_sh.input, "sheet \"2026\"");

        //    - `@file` LCP does not append `:` to partial prefix; FilterModal lists both files;
        //      spaced dir `Tab` re-open works; `{}` gets quoted.
        let sub_dir = tmp_dir.join("my dir");
        std::fs::create_dir_all(&sub_dir).unwrap();
        std::fs::write(sub_dir.join("gene_a.tsv"), "g\nTP53\n").unwrap();
        std::fs::write(sub_dir.join("gene_b.tsv"), "g\nEGFR\n").unwrap();
        let mut cmd_in = CommandState {
            input: format!("in @\"{}/g", sub_dir.display()),
            cursor: format!("in @\"{}/g", sub_dir.display()).len(),
            ..CommandState::default()
        };
        ex::complete_command_input_for_app(&app, &mut cmd_in, false);
        assert!(
            cmd_in.input.ends_with("gene_") && !cmd_in.input.ends_with(':'),
            "LCP expansion must not append ':': {:?}",
            cmd_in.input
        );
        assert_eq!(
            ex::format_at_file_insert("panel_{v1}.tsv", true),
            "@\"panel_{v1}.tsv\":$"
        );

        let mut app_fm2 = App::new(
            DataTable::from_owned(Some(vec!["gene".into()]), vec![vec!["TP53".into()]], b'\t', None),
            None,
            None,
        );
        app_fm2.handle_key(key('F'));
        let quoted_dir_prefix = format!("$gene in @\"{}/g", sub_dir.display());
        for c in quoted_dir_prefix.chars() {
            app_fm2.handle_key(key(c));
        }
        // Close dropdown, then press Tab to test quote-aware Tab re-open
        app_fm2.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app_fm2.handle_key(key('a')); // back into Insert if needed? No, Esc closed dropdown only
        let Mode::FilterModal(ref fm2_chk) = app_fm2.mode else {
            panic!("expected FilterModal");
        };
        if fm2_chk.edit_mode != modals::FilterEditMode::Insert {
            app_fm2.handle_key(key('i'));
        }
        // Delete the extra 'a' if inserted, then press Tab
        if let Mode::FilterModal(ref mut fm2_fix) = app_fm2.mode {
            fm2_fix.rules[0].expr = quoted_dir_prefix.clone();
            fm2_fix.text_cursor = quoted_dir_prefix.len();
            fm2_fix.autocomplete = None;
        }
        app_fm2.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        let Mode::FilterModal(ref fm2) = app_fm2.mode else {
            panic!("expected FilterModal");
        };
        let ac_items = &fm2.autocomplete.as_ref().expect("Tab must reopen @ autocomplete").items;
        assert_eq!(
            ac_items.len(),
            2,
            "FilterModal must list both gene_a.tsv and gene_b.tsv without LCP collapse: {ac_items:?}"
        );

        //    - Appending an unrelated filter preserves frozen `@file` snapshot even after file deletion
        let _ = std::fs::remove_file(&list_path);
        app.apply_filter_expr("$gene == \"TP53\"".to_string()).unwrap();
        assert_eq!(app.view().row_indices.len(), 1);

        // 9. Smart `@file:col` autocomplete: typing `$` after `@file:` must NEVER leak current
        //    table's columns (`seqid`, `source`, ...), and must instead show external file's cols!
        let ext_list = tmp_dir.join("ext_genes.txt");
        std::fs::write(&ext_list, "EGFR\nALK\nRET\nROS1\n").unwrap();
        let mut app_ext = App::new(
            DataTable::from_owned(
                Some(vec!["seqid".into(), "source".into(), "attributes".into()]),
                vec![vec!["chr1".into(), "RefSeq".into(), "gene=EGFR".into()]],
                b'\t',
                None,
            ),
            None,
            None,
        );
        app_ext.handle_key(key('F'));
        let typed = format!("$NF contains @{}:$1", ext_list.display());
        for c in typed.chars() {
            app_ext.handle_key(key(c));
        }
        if let Mode::FilterModal(ref fm_ext) = app_ext.mode {
            let ac = fm_ext
                .autocomplete
                .as_ref()
                .expect("typing :$1 after @file should show external file cols");
            assert!(
                matches!(ac.kind, modals::AutocompleteKind::AtFileCol { .. }),
                "must be AtFileCol, never CurrentCols: {:?}",
                ac.kind
            );
            assert!(
                ac.items.iter().all(|it| !it.display_label.contains("seqid")),
                "must never leak current file columns: {:?}",
                ac.items
            );
            assert_eq!(ac.items[0].insert_text, "$1");
            assert!(ac.items[0].sample_preview.contains("EGFR"));
        } else {
            panic!("expected FilterModal");
        }
        // Accepting completes `$1`, then ` && $` re-enables current table's `$` autocomplete
        app_ext.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        for c in " && $".chars() {
            app_ext.handle_key(key(c));
        }
        if let Mode::FilterModal(ref fm_ext) = app_ext.mode {
            assert!(fm_ext.rules[0].expr.contains(":$1 && $"));
            let ac = fm_ext.autocomplete.as_ref().expect("after space, $ opens CurrentCols");
            assert!(matches!(ac.kind, modals::AutocompleteKind::CurrentCols));
            assert!(ac.items.iter().any(|it| it.display_label.contains("seqid")));
        }

        let _ = std::fs::remove_dir_all(&tmp_dir);
    }

    #[test]
    fn universal_search_ghost_and_detail_compare_include_current_esc_restore() {
        let t = DataTable::from_owned(
            Some(vec!["gene".into(), "gene_alt".into(), "score".into()]),
            vec![
                vec!["EGFR".into(), "ERBB1".into(), "10".into()],
                vec!["TP53".into(), "P53".into(), "20".into()],
            ],
            b'\t',
            None,
        );
        let mut app = App::new(t, None, None);

        // 1. Live `/` search ghost completion from column values (`Right` at EOL accepts)
        app.handle_key(key('/'));
        app.handle_key(key('E'));
        app.handle_key(key('G'));
        let mut terminal = Terminal::new(ratatui::backend::TestBackend::new(90, 24)).unwrap();
        terminal.draw(|frame| render::draw(frame, &app)).unwrap();
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(matches!(
            app.mode,
            Mode::Search(ref s) if s.query == "EGFR"
        ));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 2. RowDetail `/` search `include_current = true` stays on field 0 (`gene`) on typing & Enter,
        //    `Down` steps to field 1 (`gene_alt`), and `Esc` restores pre-search cursor!
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::RowDetail(ref d) if d.cursor == 0));
        app.handle_key(key('/'));
        for c in "gen".chars() {
            app.handle_key(key(c));
        }
        assert!(matches!(app.mode, Mode::RowDetail(ref d) if d.cursor == 0));
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::RowDetail(ref d) if d.cursor == 1));
        app.handle_key(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert!(matches!(
            app.mode,
            Mode::RowDetail(ref d) if d.search_query == "gene_alt"
        ));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::RowDetail(ref d) if d.cursor == 0));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

        // 3. RowCompare `/` search `include_current = true` + `Esc` preserves `last_query` for `n`/`N`!
        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::RowCompare(ref c) if c.cursor == 0));
        app.handle_key(key('/'));
        for c in "gene".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(
            app.mode,
            Mode::RowCompare(ref c) if c.cursor == 0 && c.last_query.as_deref() == Some("gene")
        ));
        // Start another search and press Esc -> cursor restores to 0 and last_query stays `"gene"`!
        app.handle_key(key('/'));
        for c in "sco".chars() {
            app.handle_key(key(c));
        }
        assert!(matches!(app.mode, Mode::RowCompare(ref c) if c.cursor == 2));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert!(matches!(
            app.mode,
            Mode::RowCompare(ref c) if c.cursor == 0 && c.last_query.as_deref() == Some("gene")
        ));
        // Pressing `n` still jumps to `gene_alt` (field 1) using preserved `last_query`!
        app.handle_key(key('n'));
        assert!(matches!(app.mode, Mode::RowCompare(ref c) if c.cursor == 1));
    }

    #[test]
    fn vcf_meta_banner_clean_preserves_format_and_sample_unpack_and_annotations() {
        let vcf = DataTable::from_path(
            std::path::Path::new("examples/synthetic-variants.example.vcf"),
            LoadOptions::default(),
        )
        .unwrap();
        let mut app = App::new(vcf, Some(PathBuf::from("synthetic-variants.example.vcf")), None);

        // 1. 3-level focus ladder: Data Row 1 -> `k` -> Header -> `k` -> MetaBanner -> `Enter` -> MetaDetail!
        assert!(app.has_visible_meta_banner());
        assert_eq!(app.table_focus, TableFocus::Data);
        app.handle_key(key('k'));
        assert_eq!(app.table_focus, TableFocus::Header);
        app.handle_key(key('k'));
        assert_eq!(app.table_focus, TableFocus::MetaBanner);
        app.handle_key(enter());
        match &app.mode {
            Mode::MetaDetail(meta) => {
                assert_eq!(meta.entries.len(), 9);
                assert_eq!(meta.entries[0].key, "fileformat");
                assert_eq!(meta.entries[0].value, "VCFv4.3");
                assert!(!meta.raw_mode);
            }
            other => panic!("expected MetaDetail, got {other:?}"),
        }
        // `R` toggles raw mode, `/` searches, `Esc` closes cleanly back to table.
        app.handle_key(key('R'));
        assert!(matches!(app.mode, Mode::MetaDetail(ref m) if m.raw_mode));
        app.handle_key(key('/'));
        for c in "LowQual".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::MetaDetail(ref m) if m.entries[m.cursor].raw.contains("LowQual")));
        app.handle_key(esc());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.table_focus, TableFocus::MetaBanner);
        app.handle_key(esc());
        assert_eq!(app.table_focus, TableFocus::Data);

        // 2. `:clean` keeps constant `FORMAT` ('GT') column and reports 0 empty/NA cols!
        let cols_before = app.view().col_order.len();
        ex::execute_ex_command(&mut app, "clean").unwrap();
        assert_eq!(app.view().col_order.len(), cols_before);
        assert!(
            app.table
                .resolve_col_by_name("FORMAT", &app.view().col_order)
                .is_some(),
            "FORMAT column must NOT be hidden by :clean"
        );
        assert!(
            app.status_msg
                .as_deref()
                .is_some_and(|s| s.contains("0 empty/NA")),
            "got status: {:?}",
            app.status_msg
        );

        // 3. `Enter` RowDetail expands VCF `INFO` AND `FORMAT`-keyed sample column `DEMO_A`
        //    with ambient VCF header descriptions!
        app.cursor = (1, 0); // row 1 has FILTER=LowQual, DEMO_A=0/1
        app.handle_key(enter());
        let Mode::RowDetail(ref detail) = app.mode else {
            panic!("expected RowDetail");
        };
        let drows = detail.display_rows();
        assert!(
            drows.iter().any(|r| {
                r.label == "DP"
                    && r.kv_key.as_deref() == Some("DP")
                    && r.annotation
                        .as_deref()
                        .is_some_and(|a| a.contains("Synthetic read depth"))
            }),
            "INFO DP should have header description"
        );
        assert!(
            drows.iter().any(|r| {
                r.label == "FILTER"
                    && r.annotation
                        .as_deref()
                        .is_some_and(|a| a.contains("Low quality"))
            }),
            "FILTER should have header description"
        );
        assert!(
            drows.iter().any(|r| {
                r.is_kv_header && r.label == "DEMO_A" && r.value.contains("FORMAT")
            }),
            "VCF sample column DEMO_A should expand via FORMAT"
        );
        assert!(
            drows.iter().any(|r| {
                r.label == "GT"
                    && r.value == "0/1"
                    && r.annotation
                        .as_deref()
                        .is_some_and(|a| a.contains("Genotype"))
            }),
            "DEMO_A GT subfield should show Genotype description"
        );
        app.handle_key(esc());

        // 4. Generic `:unpack +DEMO_A:GT` and `has_kv($DEMO_A, "GT", "1/1")` work seamlessly!
        ex::execute_ex_command(&mut app, "unpack +DEMO_A:GT").unwrap();
        let gt_col = app
            .table
            .resolve_col_by_name("GT", &app.view().col_order)
            .expect("unpacked GT column");
        assert_eq!(app.table.cell(0, gt_col), "0/1");
        assert_eq!(app.table.cell(3, gt_col), "1/1");

        ex::execute_ex_command(&mut app, "filter has_kv($DEMO_A, \"GT\", \"1/1\")").unwrap();
        assert_eq!(&*app.view().row_indices, &[3]);
    }

    #[test]
    fn three_level_vertical_focus_ladder_anti_overshoot_and_header_actions() {
        let vcf = DataTable::from_path(
            std::path::Path::new("examples/synthetic-variants.example.vcf"),
            LoadOptions::default(),
        )
        .unwrap();
        let mut app = App::new(vcf, Some(PathBuf::from("synthetic-variants.example.vcf")), None);

        // Anti-overshoot: `j` down to row 3, then `10k` and `gg` MUST stop on Data Row 1!
        app.handle_key(key('3'));
        app.handle_key(key('j'));
        assert_eq!(app.cursor.0, 3);
        app.handle_key(key('1'));
        app.handle_key(key('0'));
        app.handle_key(key('k'));
        assert_eq!(app.cursor.0, 0);
        assert_eq!(app.table_focus, TableFocus::Data);
        app.handle_key(key('j'));
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        assert_eq!(app.cursor.0, 0);
        assert_eq!(app.table_focus, TableFocus::Data);

        // Step up smoothly: Data -> Header -> MetaBanner -> j -> Header -> j -> Data.
        app.handle_key(key('k'));
        assert_eq!(app.table_focus, TableFocus::Header);
        app.handle_key(key('k'));
        assert_eq!(app.table_focus, TableFocus::MetaBanner);
        // `y` on MetaBanner copies all raw file header lines while staying on MetaBanner.
        app.handle_key(key('y'));
        assert_eq!(app.table_focus, TableFocus::MetaBanner);
        assert!(
            app.last_yanked
                .as_deref()
                .is_some_and(|s| s.contains("##fileformat=VCFv4.3") && s.lines().count() == 9)
        );
        // `j` steps down 1 level to Header; `Esc` from MetaBanner jumps straight to Data.
        app.handle_key(key('j'));
        assert_eq!(app.table_focus, TableFocus::Header);
        app.handle_key(key('k'));
        assert_eq!(app.table_focus, TableFocus::MetaBanner);
        app.handle_key(esc());
        assert_eq!(app.table_focus, TableFocus::Data);
        assert_eq!(app.cursor.0, 0);

        // Header horizontal motion + direct column actions:
        app.handle_key(key('k')); // Data -> Header
        assert_eq!(app.table_focus, TableFocus::Header);
        app.handle_key(key('5'));
        app.handle_key(key('l')); // jump to col 5 (QUAL)
        assert_eq!(app.table_focus, TableFocus::Header);
        assert_eq!(app.visible_col_header_name(app.cursor.1), "QUAL");

        // `y` copies column header name while staying on Header!
        app.handle_key(key('y'));
        assert_eq!(app.table_focus, TableFocus::Header);
        assert_eq!(app.last_yanked.as_deref(), Some("QUAL"));

        // `s` / `S` sorts column ascending/descending while staying on Header!
        app.handle_key(key('s'));
        assert_eq!(app.table_focus, TableFocus::Header);
        assert!(app.view().sort_spec.is_some());
        let first_asc = app.visible_cell(0, app.cursor.1).into_owned();
        app.handle_key(key('S'));
        assert_eq!(app.table_focus, TableFocus::Header);
        let first_desc = app.visible_cell(0, app.cursor.1).into_owned();
        assert_ne!(first_asc, first_desc);

        // `Enter` on Header opens SummaryModal for QUAL; `Esc` returns right to Header!
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::SummaryModal(_)));
        app.handle_key(esc());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.table_focus, TableFocus::Header);

        // `x` hides QUAL while staying on Header, and `u` undoes while staying on Header!
        let cols_before = app.view().col_order.len();
        app.handle_key(key('x'));
        assert_eq!(app.table_focus, TableFocus::Header);
        assert_eq!(app.view().col_order.len(), cols_before - 1);
        app.handle_key(key('u'));
        assert_eq!(app.table_focus, TableFocus::Header);
        assert_eq!(app.view().col_order.len(), cols_before);

        // `=` on Header opens FilterModal in Insert mode pre-filled with `$QUAL ` and drops focus to Data!
        app.handle_key(key('='));
        assert_eq!(app.table_focus, TableFocus::Data);
        match &app.mode {
            Mode::FilterModal(fm) => {
                assert_eq!(fm.edit_mode, modals::FilterEditMode::Insert);
                assert_eq!(fm.rules[fm.cursor].expr, "$QUAL ");
            }
            other => panic!("expected FilterModal in Insert mode, got {other:?}"),
        }
        app.handle_key(esc()); // exit Insert
        app.handle_key(esc()); // close modal

        // Plain TSV without file header comments: `k` on Row 1 focuses Header; another `k` stays on Header.
        let plain = DataTable::from_reader(
            std::io::Cursor::new(b"a\tb\n1\t2\n3\t4\n".as_slice()),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let mut papp = App::new(plain, None, None);
        assert!(!papp.has_visible_meta_banner());
        papp.handle_key(key('k'));
        assert_eq!(papp.table_focus, TableFocus::Header);
        papp.handle_key(key('k'));
        assert_eq!(papp.table_focus, TableFocus::Header);
        papp.handle_key(esc());
        assert_eq!(papp.table_focus, TableFocus::Data);
    }

    #[test]
    fn r1b_meta_banner_idempotent_viewport_undo_header_and_meta_detail_edge_cases() {
        // 1. R1-B HIGH-1: Brute-force check across ALL (term_h, vis_rows, cursor) combinations
        //    that `sync_viewport` is strictly idempotent with zero 2-cycle oscillation!
        let mut vcf_lines = String::from(
            "##fileformat=VCFv4.3\n#CHROM\tPOS\tID\tREF\tALT\tQUAL\tFILTER\tINFO\n",
        );
        for i in 1..=32 {
            vcf_lines.push_str(&format!("chr1\t{i}\t.\tA\tG\t50\tPASS\tDP={i}\n"));
        }
        for n_rows in [1usize, 5, 6, 7, 20, 21, 22] {
            let full_vcf =
                DataTable::from_reader(vcf_lines.as_bytes(), false, LoadOptions::default())
                    .unwrap();
            let mut app = App::new(full_vcf, None, None);
            let mut view = app.view().clone();
            view.base_row_indices = Arc::from((0..n_rows as u32).collect::<Vec<_>>());
            view.recompute(&app.table).unwrap();
            app.push_view(view);

            for term_h in 4u16..=26 {
                for cur in 0..n_rows {
                    app.cursor = (cur, 0);
                    app.scroll_offset = (0, 0);
                    app.sync_viewport_for_size(80, term_h);
                    let snap1 = (
                        app.has_visible_meta_banner(),
                        app.viewport_rows,
                        app.scroll_offset.0,
                    );
                    app.sync_viewport_for_size(80, term_h);
                    let snap2 = (
                        app.has_visible_meta_banner(),
                        app.viewport_rows,
                        app.scroll_offset.0,
                    );
                    assert_eq!(
                        snap1, snap2,
                        "2-cycle oscillation at n_rows={n_rows} term_h={term_h} cursor={cur}: {snap1:?} vs {snap2:?}"
                    );
                }
            }
        }

        // 2. R1-B HIGH-2: Undoing from Header to a snapshot with cursor.0 > 0 drops to Data!
        let vcf = DataTable::from_path(
            std::path::Path::new("examples/synthetic-variants.example.vcf"),
            LoadOptions::default(),
        )
        .unwrap();
        let mut app = App::new(vcf, Some(PathBuf::from("synthetic-variants.example.vcf")), None);
        app.handle_key(key('3'));
        app.handle_key(key('j'));
        assert_eq!(app.cursor.0, 3);
        app.handle_key(key('s')); // snapshot 0 saved cursor=(3, 0)
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        app.handle_key(key('k')); // Data -> Header
        assert_eq!(app.table_focus, TableFocus::Header);
        app.handle_key(key('u'));
        assert_eq!(app.cursor.0, 3);
        assert_eq!(app.table_focus, TableFocus::Data);

        // 3. R1-B MEDIUM-4: Tiny terminal (`term_h = 4`) suppresses MetaBanner focus!
        app.cursor = (0, 0);
        app.scroll_offset = (0, 0);
        app.last_term_h.set(4);
        assert!(!app.has_visible_meta_banner());
        app.handle_key(key('k'));
        assert_eq!(app.table_focus, TableFocus::Header);
        app.handle_key(key('k'));
        assert_eq!(app.table_focus, TableFocus::Header);

        // 4. R1-B LOW-7 & LOW-8: MetaDetail search Ctrl+u restores cursor, Alt+char ignored,
        //    pending_g falls through on non-'g', and cursor change invalidates last_max_value_scroll.
        app.last_term_h.set(24);
        app.open_meta_detail();
        if let Mode::MetaDetail(ref m) = app.mode {
            m.last_max_value_scroll.set(Some(0));
        }
        app.handle_key(key('j'));
        if let Mode::MetaDetail(ref m) = app.mode {
            assert_eq!(m.cursor, 1);
            assert_eq!(m.last_max_value_scroll.get(), None);
        }
        app.handle_key(key('/'));
        app.handle_key(KeyEvent::new(KeyCode::Char('x'), KeyModifiers::ALT));
        if let Mode::MetaDetail(ref m) = app.mode {
            assert!(m.search_query.is_empty(), "Alt+char must not type into search");
        }
        for c in "LowQual".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('u'), KeyModifiers::CONTROL));
        if let Mode::MetaDetail(ref m) = app.mode {
            assert!(m.search_query.is_empty());
            assert_eq!(m.cursor, 1, "Ctrl+u should restore pre_search_cursor");
        }
        app.handle_key(esc()); // exit search
        app.handle_key(key('g'));
        app.handle_key(key('j')); // non-'g' should fall through and move down to 2!
        if let Mode::MetaDetail(ref m) = app.mode {
            assert!(!m.pending_g);
            assert_eq!(m.cursor, 2);
        }
        app.handle_key(esc());

        // 5. R1-A MEDIUM-4: `:header` is a zero-arg command with live arg palette!
        assert!(ex::is_zero_arg_command("header"));
        assert!(ex::is_zero_arg_command("meta"));
        let pal = ex::build_ex_arg_palette(&app, "header ", 7).expect(":header palette");
        assert!(pal.syntax_hint.contains("9 metadata lines"));
    }

    #[test]
    fn vim_three_class_ctrl_w_and_alt_backspace_across_inputs() {
        // Direct boundary checks: paths, comma lists, unpack, expressions, Unicode
        let mut s = "open examples/data-1.vcf".to_string();
        for expected in [
            "open examples/data-1.",
            "open examples/data-1",
            "open examples/data-",
            "open examples/data",
            "open examples/",
            "open examples",
            "open ",
            "",
        ] {
            let start = prev_word_boundary(&s, s.len());
            s.truncate(start);
            assert_eq!(s, expected);
        }

        let mut cut = "cut CHROM,POS,FILTER".to_string();
        for expected in ["cut CHROM,POS,", "cut CHROM,POS", "cut CHROM,", "cut CHROM"] {
            let start = prev_word_boundary(&cut, cut.len());
            cut.truncate(start);
            assert_eq!(cut, expected);
        }

        let mut expr = "filter $QUAL >= 30".to_string();
        for expected in ["filter $QUAL >= ", "filter $QUAL ", "filter "] {
            let start = prev_word_boundary(&expr, expr.len());
            expr.truncate(start);
            assert_eq!(expr, expected);
        }

        let mut cjk = "cut gene_中文,名称".to_string();
        let start1 = prev_word_boundary(&cjk, cjk.len());
        cjk.truncate(start1);
        assert_eq!(cjk, "cut gene_中文,");

        // Live MetaDetail search supports Ctrl+w & Alt+Backspace cleanly and restores cursor when empty.
        let vcf = DataTable::from_path(
            std::path::Path::new("examples/synthetic-variants.example.vcf"),
            LoadOptions::default(),
        )
        .unwrap();
        let mut app = App::new(vcf, None, None);
        app.open_meta_detail();
        app.handle_key(key('j')); // cursor = 1
        app.handle_key(key('/'));
        for c in "ID=LowQual".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert!(matches!(app.mode, Mode::MetaDetail(ref m) if m.search_query == "ID="));
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
        assert!(matches!(app.mode, Mode::MetaDetail(ref m) if m.search_query == "ID"));
        app.handle_key(KeyEvent::new(KeyCode::Char('w'), KeyModifiers::CONTROL));
        assert!(matches!(
            app.mode,
            Mode::MetaDetail(ref m) if m.search_query.is_empty() && m.cursor == 1
        ));
    }
}
