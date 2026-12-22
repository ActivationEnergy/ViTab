use std::collections::BTreeSet;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::expr::{
    ExprError, format_col_expr_ref, format_named_col_ref, validate_syntax,
};
use crate::ops::{FilterRule, OpsError, SuspendedFilters, TableView};
use crate::summary::{
    ColSummary, FreqFilterKind, FreqItem, GroupAggSpec, GroupSummary, build_drilldown_filter,
    build_exclude_filter, cmp_smart_label, compute_group_summary, initial_col_summary, load_col_frequencies,
};
use crate::table::DataTable;
use crate::tui::{
    App, AppAction, Mode, SearchMatcher, ex, next_char_boundary, prev_char_boundary,
};

/// If `candidate` begins with `query` (case-insensitive, non-empty `query`) and has extra trailing
/// characters, returns `(candidate, trailing_suffix)` for Fish-style dimmed inline ghost rendering.
pub(crate) fn prefix_ghost_suffix(query: &str, candidate: &str) -> Option<(String, String)> {
    if query.is_empty() || candidate.len() <= query.len() {
        return None;
    }
    if let Some(rest) = candidate.strip_prefix(query)
        && !rest.is_empty()
    {
        return Some((candidate.to_string(), rest.to_string()));
    }
    let mut cand_chars = candidate.char_indices();
    for qc in query.chars() {
        let (_, cc) = cand_chars.next()?;
        if !qc.to_lowercase().eq(cc.to_lowercase()) {
            return None;
        }
    }
    let split = cand_chars.next().map(|(i, _)| i)?;
    let rest = &candidate[split..];
    if rest.is_empty() {
        None
    } else {
        Some((candidate.to_string(), rest.to_string()))
    }
}

// ---------------------------------------------------------------------------
// Column Autocomplete
// ---------------------------------------------------------------------------

pub(super) fn literal_search_ghost(query: &str, candidate: &str) -> Option<(String, String)> {
    if candidate.is_empty() || candidate.chars().any(crate::is_unsafe_terminal_char) {
        return None;
    }
    let escaped = regex::escape(candidate);
    if query.is_empty() {
        return Some((escaped.clone(), escaped));
    }
    prefix_ghost_suffix(query, &escaped)
}

/// A single fuzzy-completion candidate for `$` column references or ChipPicker.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutocompleteItem {
    pub phys_col: usize,
    pub insert_text: String,
    pub display_label: String,
    pub sample_preview: String,
}

/// Kind of active autocomplete popup inside [`FilterModalState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AutocompleteKind {
    /// Current table's `$` column completion.
    CurrentCols,
    /// Clause starter completion (columns + `is_na(` / `has_kv(` / `not `) on empty rule or after `&&`/`||`/`(`.
    Starters,
    /// External `@file` path completion.
    AtFilePath,
    /// External Excel `@file#sheet` sheet completion.
    AtFileSheet { path: String },
    /// External `@file:$col` (or `@file#sheet:$col`) column completion with cached column previews.
    AtFileCol {
        path: String,
        sheet: Option<String>,
        cached: Vec<crate::expr::ExternalColPreview>,
    },
    /// Filter operator completion (auto-shown after `$col ` / `$col not `).
    Operators,
    /// RHS column value completion (auto-shown after `$col == `, `!= `, `contains `, `in (`).
    ColValues { phys_col: usize },
    /// KV key/value completion inside `has_kv($col, <key>, <val>)`.
    KvKeys { phys_col: usize, is_value: bool },
    /// Logical combinator completion (`&&`, `||`, `and`, `or`) after a complete predicate.
    Combinators,
}

/// Active live autocomplete popup state inside [`FilterModalState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AutocompleteState {
    pub query_start: usize,
    pub kind: AutocompleteKind,
    pub items: Vec<AutocompleteItem>,
    pub selected: usize,
    /// True when opened automatically (ambient) rather than via explicit `$`/`@`/`#`/`:`/`Tab`.
    /// For ambient popups without explicit `↑`/`↓` navigation, `Tab` accepts while `Enter` still
    /// applies the filter when syntax is valid.
    pub ambient: bool,
    /// True once the user explicitly navigated this popup with `↑`/`↓`/`Ctrl+n`/`Ctrl+p`.
    pub navigated: bool,
}

/// Returns WYSIWYG-aware column completion candidates matching `query`.
///
/// Visible columns appear first with their active `$1..$k` indices (inserting unique `$colname` /
/// `${col}` or positional `$N` for duplicates/headerless columns), followed by hidden columns
/// labeled `hidden #orig` (inserting `$colname` only — never `$N`).
pub fn complete_columns(
    query: &str,
    table: &DataTable,
    view: &TableView,
) -> Vec<AutocompleteItem> {
    complete_columns_impl(query, table, view, true)
}

/// Same as [`complete_columns`], but skips per-column `sample_values` row scans (used by
/// Ex-command `$col` completion and live ghost autosuggestions that only need `insert_text`).
pub fn complete_columns_without_samples(
    query: &str,
    table: &DataTable,
    view: &TableView,
) -> Vec<AutocompleteItem> {
    complete_columns_impl(query, table, view, false)
}

fn complete_columns_impl(
    query: &str,
    table: &DataTable,
    view: &TableView,
    include_samples: bool,
) -> Vec<AutocompleteItem> {
    let q = query.trim_start_matches('$').to_lowercase();
    let mut candidates: Vec<(MatchRank, AutocompleteItem)> = Vec::new();
    let mut seq = 0usize;

    for (vis_idx, &phys_col) in view.col_order.iter().enumerate() {
        let vis_pos = vis_idx + 1;
        let name_opt = table.col_name(phys_col);
        let display_label = match name_opt {
            Some(name) if !name.is_empty() => format!("${vis_pos} {name}"),
            _ => format!("${vis_pos}"),
        };
        if let Some(tier) = score_col_match(&q, &vis_pos.to_string(), name_opt, &display_label) {
            let insert_text = match name_opt {
                Some(name) if is_unique_header(table, name) => format_named_col_ref(name),
                _ => format!("${vis_pos}"),
            };
            let sample_preview = if include_samples {
                let cap = &view.row_indices[..view.row_indices.len().min(2048)];
                table.sample_values(phys_col, cap, 3).join(", ")
            } else {
                String::new()
            };
            candidates.push((
                MatchRank {
                    tier,
                    hidden: 0,
                    seq,
                },
                AutocompleteItem {
                    phys_col,
                    insert_text,
                    display_label,
                    sample_preview,
                },
            ));
        }
        seq += 1;
    }

    for phys_col in 0..table.num_cols() {
        if view.col_order.contains(&phys_col) {
            continue;
        }
        let Some(name) = table.col_name(phys_col) else {
            continue;
        };
        if name.is_empty() {
            continue;
        }
        // Only surface hidden columns that actually resolve via `$colname` (not shadowed by a
        // visible duplicate header).
        if table.resolve_col_by_name(name, &view.col_order) != Some(phys_col) {
            continue;
        }
        let orig_pos = phys_col + 1;
        let display_label = format!("hidden #{orig_pos} {name}");
        if let Some(tier) = score_col_match(&q, &orig_pos.to_string(), Some(name), &display_label) {
            let insert_text = format_named_col_ref(name);
            let sample_preview = if include_samples {
                let cap = &view.row_indices[..view.row_indices.len().min(2048)];
                table.sample_values(phys_col, cap, 3).join(", ")
            } else {
                String::new()
            };
            candidates.push((
                MatchRank {
                    tier,
                    hidden: 1,
                    seq,
                },
                AutocompleteItem {
                    phys_col,
                    insert_text,
                    display_label,
                    sample_preview,
                },
            ));
        }
        seq += 1;
    }

    // Last visible column `$NF` pseudo-column (appears at top for "nf", or near end for empty/"last").
    if let Some(&last_phys) = view.col_order.last() {
        let nf_tier = if q == "nf" {
            Some((0u8, 0u8, 0usize))
        } else if q.is_empty() {
            Some((0u8, 2u8, seq))
        } else if "nf".starts_with(&q) || "last".starts_with(&q) {
            Some((1u8, 2u8, seq))
        } else {
            None
        };
        if let Some((tier, hidden, rank_seq)) = nf_tier {
            let last_name = table
                .col_name(last_phys)
                .filter(|s| !s.is_empty())
                .map(|s| format!("$NF (last: {s})"))
                .unwrap_or_else(|| format!("$NF (last: col {})", view.col_order.len()));
            let sample_preview = if include_samples {
                let mut samples = Vec::new();
                for &r in view.row_indices.iter().take(12) {
                    let cell = table.cell(r as usize, last_phys);
                    let trimmed = cell.trim();
                    if !trimmed.is_empty()
                        && !table.is_na(trimmed)
                        && !samples.iter().any(|s: &String| s == trimmed)
                    {
                        samples.push(trimmed.to_string());
                        if samples.len() >= 2 {
                            break;
                        }
                    }
                }
                samples.join(", ")
            } else {
                String::new()
            };
            candidates.push((
                MatchRank {
                    tier,
                    hidden,
                    seq: rank_seq,
                },
                AutocompleteItem {
                    phys_col: last_phys,
                    insert_text: "$NF".to_string(),
                    display_label: last_name,
                    sample_preview,
                },
            ));
        }
        seq += 1;
    }

    // Whole-row `$0` pseudo-column (appears at top for "0", or at end for empty/"all"/"row").
    let whole_row_tier = if q == "0" {
        Some((0u8, 0u8, 0usize))
    } else if q.is_empty() {
        Some((0u8, 2u8, seq))
    } else if "all".starts_with(&q) || "row".starts_with(&q) || "any".starts_with(&q) {
        Some((1u8, 2u8, seq))
    } else if "$0 (any visible col)".contains(&q) {
        Some((2u8, 2u8, seq))
    } else {
        None
    };
    if let Some((tier, hidden, rank_seq)) = whole_row_tier {
        candidates.push((
            MatchRank {
                tier,
                hidden,
                seq: rank_seq,
            },
            AutocompleteItem {
                phys_col: usize::MAX,
                insert_text: "$0".to_string(),
                display_label: "$0 (any visible col)".to_string(),
                sample_preview: "matches any visible column".to_string(),
            },
        ));
    }

    candidates.sort_by_key(|(rank, _)| *rank);
    candidates.into_iter().map(|(_, item)| item).collect()
}

/// Lightweight physical-column fuzzy matcher without scanning row samples (O(num_cols)).
/// Used on hot render/keystroke paths (`cut_spec_candidates`, `CutModalState::refresh_chip_candidates`).
pub fn complete_all_physical_columns_without_samples(
    query: &str,
    table: &DataTable,
) -> Vec<AutocompleteItem> {
    let q = query
        .trim()
        .trim_start_matches('$')
        .trim_start_matches('#')
        .to_lowercase();
    let mut candidates: Vec<((u8, usize, usize), AutocompleteItem)> = Vec::new();

    for phys_col in 0..table.num_cols() {
        let orig_pos = phys_col + 1;
        let name_opt = table.col_name(phys_col);
        let display_label = match name_opt {
            Some(name) if !name.is_empty() => format!("#{orig_pos} {name}"),
            _ => format!("#{orig_pos}"),
        };
        if let Some(tier) =
            score_col_match(&q, &orig_pos.to_string(), name_opt, &display_label)
        {
            let insert_text = name_opt
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .unwrap_or_else(|| format!("col_{orig_pos}"));
            let name_len = if q.is_empty() {
                0
            } else {
                name_opt.map_or(usize::MAX, str::len)
            };
            candidates.push((
                (tier, name_len, phys_col),
                AutocompleteItem {
                    phys_col,
                    insert_text,
                    display_label,
                    sample_preview: String::new(),
                },
            ));
        }
    }

    candidates.sort_by_key(|(rank, _)| *rank);
    candidates.into_iter().map(|(_, item)| item).collect()
}

/// Fuzzy-filters ALL physical columns (`0..table.num_cols()`) with sample previews.
pub fn complete_all_physical_columns(
    query: &str,
    table: &DataTable,
    view: &TableView,
) -> Vec<AutocompleteItem> {
    let mut items = complete_all_physical_columns_without_samples(query, table);
    let cap = &view.row_indices[..view.row_indices.len().min(2048)];
    for item in &mut items {
        item.sample_preview = table.sample_values(item.phys_col, cap, 3).join(", ");
    }
    items
}

/// Fuzzy column jumper modal state (`gc` in Normal mode).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColJumpState {
    pub query: String,
    pub items: Vec<AutocompleteItem>,
    pub selected: usize,
}

/// Fuzzy-filters ONLY visible columns (`view.col_order`) for the `gc` column jumper.
pub fn complete_visible_columns(
    query: &str,
    table: &DataTable,
    view: &TableView,
) -> Vec<AutocompleteItem> {
    let q = query.trim().trim_start_matches('$').to_lowercase();
    let cap = &view.row_indices[..view.row_indices.len().min(2048)];
    let mut candidates: Vec<((u8, usize, usize), AutocompleteItem)> = Vec::new();

    for (vis_idx, &phys_col) in view.col_order.iter().enumerate() {
        let vis_pos = vis_idx + 1;
        let name_opt = table.col_name(phys_col);
        let display_label = match name_opt {
            Some(name) if !name.is_empty() => format!("${vis_pos} {name}"),
            _ => format!("${vis_pos}"),
        };
        if let Some(tier) =
            score_col_match(&q, &vis_pos.to_string(), name_opt, &display_label)
        {
            let sample_preview = table.sample_values(phys_col, cap, 3).join(", ");
            let name_len = if q.is_empty() {
                0
            } else {
                name_opt.map_or(usize::MAX, str::len)
            };
            candidates.push((
                (tier, name_len, vis_idx),
                AutocompleteItem {
                    phys_col,
                    insert_text: vis_idx.to_string(),
                    display_label,
                    sample_preview,
                },
            ));
        }
    }

    candidates.sort_by_key(|(rank, _)| *rank);
    candidates.into_iter().map(|(_, item)| item).collect()
}

/// Handles keyboard input inside [`Mode::ColJump`].
pub fn handle_col_jump_key(app: &mut App, key: KeyEvent) -> AppAction {
    let Mode::ColJump(mut state) = std::mem::replace(&mut app.mode, Mode::Normal) else {
        return AppAction::Continue;
    };

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let no_ctrl_alt = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

    match key.code {
        KeyCode::Esc => {
            return AppAction::Continue;
        }
        KeyCode::Enter => {
            if let Some(item) = state.items.get(state.selected) {
                let vis_col = item.insert_text.parse::<usize>().ok().or_else(|| {
                    app.view()
                        .col_order
                        .iter()
                        .position(|&p| p == item.phys_col)
                });
                if let Some(col_idx) = vis_col {
                    app.table_focus = super::TableFocus::Data;
                    if app.view().transposed {
                        app.cursor.0 = col_idx;
                    } else {
                        app.cursor.1 = col_idx;
                    }
                    app.clamp_cursor_and_scroll();
                    app.status_msg = None;
                }
                return AppAction::Continue;
            }
            if !state.query.trim().is_empty() {
                app.status_msg = Some(format!(
                    "No column matching '{}' (Esc to cancel)",
                    state.query.trim()
                ));
                app.mode = Mode::ColJump(state);
            }
            return AppAction::Continue;
        }
        KeyCode::Up | KeyCode::BackTab => {
            if !state.items.is_empty() {
                state.selected = if state.selected == 0 {
                    state.items.len() - 1
                } else {
                    state.selected - 1
                };
            }
        }
        KeyCode::Down | KeyCode::Tab => {
            if !state.items.is_empty() {
                state.selected = (state.selected + 1) % state.items.len();
            }
        }
        KeyCode::Char('p' | 'P' | 'k' | 'K') if ctrl => {
            if !state.items.is_empty() {
                state.selected = if state.selected == 0 {
                    state.items.len() - 1
                } else {
                    state.selected - 1
                };
            }
        }
        KeyCode::Char('n' | 'N' | 'j' | 'J') if ctrl => {
            if !state.items.is_empty() {
                state.selected = (state.selected + 1) % state.items.len();
            }
        }
        KeyCode::Right if no_ctrl_alt => {
            if let Some((full, _)) = col_jump_ghost_completion(&state) {
                state.query = full;
                state.items = complete_visible_columns(&state.query, &app.table, app.view());
                state.selected = 0;
            }
        }
        KeyCode::Char('u' | 'U') if ctrl => {
            state.query.clear();
            state.items = complete_visible_columns(&state.query, &app.table, app.view());
            state.selected = 0;
        }
        _ if super::is_delete_prev_word_key(key) => {
            let end = state.query.len();
            let start = prev_word_start(&state.query, end);
            state.query.truncate(start);
            state.items = complete_visible_columns(&state.query, &app.table, app.view());
            state.selected = 0;
        }
        KeyCode::Backspace => {
            state.query.pop();
            state.items = complete_visible_columns(&state.query, &app.table, app.view());
            state.selected = 0;
        }
        KeyCode::Char(c) if no_ctrl_alt => {
            state.query.push(c);
            state.items = complete_visible_columns(&state.query, &app.table, app.view());
            state.selected = 0;
        }
        _ => {}
    }

    app.mode = Mode::ColJump(state);
    AppAction::Continue
}

/// Computes dimmed inline ghost completion for [`ColJumpState`] based on the currently selected column.
pub(crate) fn col_jump_ghost_completion(state: &ColJumpState) -> Option<(String, String)> {
    let q = state.query.trim();
    if q.is_empty() {
        return None;
    }
    let item = state.items.get(state.selected)?;
    // `display_label` is `"$1 gene"` or `"$1"`; extract column name after `"$N "`.
    let col_name = item
        .display_label
        .split_once(' ')
        .map(|(_, rest)| rest)
        .unwrap_or(&item.display_label);
    prefix_ghost_suffix(&state.query, col_name)
}

// ---------------------------------------------------------------------------
// Sheet Picker Modal (gs / :sheet / --pick-sheet)
// ---------------------------------------------------------------------------

/// Interactive fuzzy Excel worksheet picker modal state.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SheetPickerState {
    pub query: String,
    pub sheets: Vec<String>,
    pub filtered: Vec<usize>,
    pub selected: usize,
    pub active_index: usize,
}

impl SheetPickerState {
    /// Opens a sheet picker populated with `sheets` and pre-selecting `active_index`.
    pub fn open(sheets: Vec<String>, active_index: usize) -> Self {
        let filtered: Vec<usize> = (0..sheets.len()).collect();
        let selected = active_index.min(sheets.len().saturating_sub(1));
        Self {
            query: String::new(),
            sheets,
            filtered,
            selected,
            active_index,
        }
    }

    /// Recomputes `filtered` indices matching `self.query`.
    pub fn refresh_filter(&mut self) {
        self.filtered = filter_sheet_indices(&self.sheets, &self.query);
        self.selected = 0;
    }
}

/// Fuzzy-filters worksheet indices matching `query` (exact -> prefix -> substring -> subsequence).
pub fn filter_sheet_indices(sheets: &[String], query: &str) -> Vec<usize> {
    let q = query.trim().to_lowercase();
    if q.is_empty() {
        return (0..sheets.len()).collect();
    }
    let mut scored: Vec<((u8, usize, usize), usize)> = Vec::new();
    for (idx, name) in sheets.iter().enumerate() {
        let lower = name.to_lowercase();
        let idx_str = (idx + 1).to_string();
        let tier = if lower == q || idx_str == q {
            Some(0u8)
        } else if lower.starts_with(&q) || idx_str.starts_with(&q) {
            Some(1u8)
        } else if lower.contains(&q) {
            Some(2u8)
        } else if is_sheet_subsequence(&q, &lower) {
            Some(3u8)
        } else {
            None
        };
        if let Some(t) = tier {
            scored.push(((t, name.len(), idx), idx));
        }
    }
    scored.sort_by_key(|(rank, _)| *rank);
    scored.into_iter().map(|(_, idx)| idx).collect()
}

fn is_sheet_subsequence(needle: &str, haystack: &str) -> bool {
    let mut hay = haystack.chars();
    for nc in needle.chars() {
        if !hay.any(|hc| hc == nc) {
            return false;
        }
    }
    true
}

/// Handles keyboard input inside [`Mode::SheetPicker`].
pub fn handle_sheet_picker_key(app: &mut App, key: KeyEvent) -> AppAction {
    let Mode::SheetPicker(mut state) = std::mem::replace(&mut app.mode, Mode::Normal) else {
        return AppAction::Continue;
    };

    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let no_ctrl_alt = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);

    match key.code {
        KeyCode::Esc => {
            return AppAction::Continue;
        }
        KeyCode::Enter => {
            if let Some(&sheet_idx) = state.filtered.get(state.selected) {
                let selector = crate::excel::SheetSelector::Index(sheet_idx + 1);
                if let Err(err) = app.switch_excel_sheet(&selector) {
                    app.status_msg = Some(err);
                }
                return AppAction::Continue;
            }
            if !state.query.trim().is_empty() {
                app.status_msg = Some(format!(
                    "No entry matching '{}' (Esc to cancel)",
                    state.query.trim()
                ));
                app.mode = Mode::SheetPicker(state);
            }
            return AppAction::Continue;
        }
        KeyCode::Up | KeyCode::BackTab => {
            if !state.filtered.is_empty() {
                state.selected = if state.selected == 0 {
                    state.filtered.len() - 1
                } else {
                    state.selected - 1
                };
            }
        }
        KeyCode::Down | KeyCode::Tab => {
            if !state.filtered.is_empty() {
                state.selected = (state.selected + 1) % state.filtered.len();
            }
        }
        KeyCode::Char('p' | 'P' | 'k' | 'K') if ctrl => {
            if !state.filtered.is_empty() {
                state.selected = if state.selected == 0 {
                    state.filtered.len() - 1
                } else {
                    state.selected - 1
                };
            }
        }
        KeyCode::Char('n' | 'N' | 'j' | 'J') if ctrl => {
            if !state.filtered.is_empty() {
                state.selected = (state.selected + 1) % state.filtered.len();
            }
        }
        KeyCode::Right if no_ctrl_alt => {
            if let Some((full, _)) = sheet_picker_ghost_completion(&state) {
                state.query = full;
                state.refresh_filter();
            }
        }
        KeyCode::Char('u' | 'U') if ctrl => {
            state.query.clear();
            state.refresh_filter();
        }
        _ if super::is_delete_prev_word_key(key) => {
            let end = state.query.len();
            let start = prev_word_start(&state.query, end);
            state.query.truncate(start);
            state.refresh_filter();
        }
        KeyCode::Backspace => {
            state.query.pop();
            state.refresh_filter();
        }
        KeyCode::Char(c) if no_ctrl_alt => {
            state.query.push(c);
            state.refresh_filter();
        }
        _ => {}
    }

    app.mode = Mode::SheetPicker(state);
    AppAction::Continue
}

/// Computes dimmed inline ghost completion for [`SheetPickerState`] based on the selected sheet.
pub(crate) fn sheet_picker_ghost_completion(state: &SheetPickerState) -> Option<(String, String)> {
    if state.query.trim().is_empty() {
        return None;
    }
    let &sheet_idx = state.filtered.get(state.selected)?;
    let name = state.sheets.get(sheet_idx)?;
    prefix_ghost_suffix(&state.query, name)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
struct MatchRank {
    tier: u8,
    hidden: u8,
    seq: usize,
}

fn score_col_match(
    query_lower: &str,
    index_str: &str,
    name_opt: Option<&str>,
    display_label: &str,
) -> Option<u8> {
    if query_lower.is_empty() {
        return Some(0);
    }
    let name_lower = name_opt.map(str::to_lowercase);
    if index_str == query_lower || name_lower.as_deref() == Some(query_lower) {
        return Some(0);
    }
    if index_str.starts_with(query_lower)
        || name_lower
            .as_deref()
            .is_some_and(|n| n.starts_with(query_lower))
    {
        return Some(1);
    }
    let label_lower = display_label.to_lowercase();
    if label_lower.contains(query_lower) {
        return Some(2);
    }
    if is_subsequence(query_lower, &label_lower) {
        return Some(3);
    }
    None
}

use crate::tui::widgets::is_subsequence;

fn is_unique_header(table: &DataTable, name: &str) -> bool {
    !name.is_empty()
        && (0..table.num_cols())
            .filter(|&c| table.col_name(c) == Some(name))
            .count()
            == 1
}

// ---------------------------------------------------------------------------
// Shared Modal Helpers
// ---------------------------------------------------------------------------

fn no_ctrl_alt(key: KeyEvent) -> bool {
    !key.modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
}

/// Applies shared Vim list motions (`j/k/gg/G/Ctrl+d/Ctrl+u/Ctrl+f/Ctrl+b/Home/End/Page`).
fn apply_list_motion(
    cursor: &mut usize,
    len: usize,
    pending_g: &mut bool,
    key: KeyEvent,
    viewport_rows: usize,
) -> bool {
    let plain = no_ctrl_alt(key);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let max_idx = len.saturating_sub(1);

    if *pending_g {
        *pending_g = false;
        if key.code == KeyCode::Char('g') && plain {
            *cursor = 0;
            return true;
        }
        if key.code == KeyCode::Esc && plain {
            return true;
        }
    }

    match key.code {
        KeyCode::Char('g') if plain => {
            *pending_g = true;
            true
        }
        KeyCode::Char('j') | KeyCode::Down if plain => {
            if len > 0 {
                *cursor = (*cursor + 1).min(max_idx);
            }
            true
        }
        KeyCode::Char('k') | KeyCode::Up if plain => {
            *cursor = cursor.saturating_sub(1);
            true
        }
        KeyCode::Home if plain => {
            *cursor = 0;
            true
        }
        KeyCode::Char('G') | KeyCode::End if plain => {
            *cursor = max_idx;
            true
        }
        KeyCode::Char('d' | 'D') if ctrl => {
            if len > 0 {
                let half = (viewport_rows / 2).max(1);
                *cursor = cursor.saturating_add(half).min(max_idx);
            }
            true
        }
        KeyCode::Char('u' | 'U') if ctrl => {
            let half = (viewport_rows / 2).max(1);
            *cursor = cursor.saturating_sub(half);
            true
        }
        KeyCode::Char('f' | 'F') | KeyCode::PageDown if ctrl || key.code == KeyCode::PageDown => {
            if len > 0 {
                let full = viewport_rows.max(1);
                *cursor = cursor.saturating_add(full).min(max_idx);
            }
            true
        }
        KeyCode::Char('b' | 'B') | KeyCode::PageUp if ctrl || key.code == KeyCode::PageUp => {
            let full = viewport_rows.max(1);
            *cursor = cursor.saturating_sub(full);
            true
        }
        _ => false,
    }
}

fn clamp_list_scroll(cursor: &mut usize, scroll_offset: &mut usize, len: usize, viewport_rows: usize) {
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

fn jump_matching_idx(
    len: usize,
    cursor: &mut usize,
    query: &str,
    forward: bool,
    include_current: bool,
    matches_fn: impl Fn(usize, &SearchMatcher) -> bool,
) -> bool {
    if len == 0 || query.is_empty() {
        return false;
    }
    let matcher = SearchMatcher::new(query, false);
    let start_step = usize::from(!include_current);
    for step in start_step..=len {
        let idx = if forward {
            (*cursor + step) % len
        } else {
            (*cursor + len - (step % len)) % len
        };
        if matches_fn(idx, &matcher) {
            *cursor = idx;
            return true;
        }
    }
    false
}

// ---------------------------------------------------------------------------
// FilterModalState (`F` / `:filter`)
// ---------------------------------------------------------------------------

/// Vim sub-mode inside [`FilterModalState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FilterEditMode {
    #[default]
    Normal,
    Insert,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct FilterSnapshot {
    rules: Vec<FilterRule>,
    suspended: SuspendedFilters,
    cursor: usize,
    text_cursor: usize,
}

/// Pure-Vim multi-rule filter editor modal state (`F` / `:filter`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilterModalState {
    pub initial_draft: Option<String>,
    pub rules: Vec<FilterRule>,
    pub(super) suspended: SuspendedFilters,
    yank_binding: Option<crate::expr::SuspendedFilter>,
    pub cursor: usize,
    pub edit_mode: FilterEditMode,
    pub text_cursor: usize,
    pub yank_buf: Option<FilterRule>,
    pub autocomplete: Option<AutocompleteState>,
    pub syntax_status: Result<(), String>,
    pub error_rule_idx: Option<usize>,
    pub(super) error_span: Option<std::ops::Range<usize>>,
    pub preview_match_count: Option<usize>,
    pub(super) preview_error: Option<String>,
    pub(super) preview_revision: u64,
    pub preview_total_rows: usize,
    pub status_msg: Option<String>,
    pub hint_msg: Option<String>,
    pub pending_key: Option<char>,
    pub pending_insert_ctrl_r: bool,
    dismissed_cursor: Option<usize>,
    dirty_in_insert: bool,
    undo_stack: Vec<FilterSnapshot>,
    redo_stack: Vec<FilterSnapshot>,
}

impl Default for FilterModalState {
    fn default() -> Self {
        Self {
            initial_draft: None,
            rules: Vec::new(),
            suspended: SuspendedFilters::default(),
            yank_binding: None,
            cursor: 0,
            edit_mode: FilterEditMode::Normal,
            text_cursor: 0,
            yank_buf: None,
            autocomplete: None,
            syntax_status: Ok(()),
            error_rule_idx: None,
            error_span: None,
            preview_match_count: None,
            preview_error: None,
            preview_revision: 0,
            preview_total_rows: 0,
            status_msg: None,
            hint_msg: None,
            pending_key: None,
            pending_insert_ctrl_r: false,
            dismissed_cursor: None,
            dirty_in_insert: false,
            undo_stack: Vec::new(),
            redo_stack: Vec::new(),
        }
    }
}

impl FilterModalState {
    /// Initializes [`FilterModalState`] from `app`'s active filter rules and an optional draft.
    pub fn open(app: &App, initial_draft: Option<String>) -> Self {
        let mut rules = app.view().filter_rules.clone();
        let mut cursor = 0usize;
        let mut text_cursor = 0usize;
        let mut edit_mode = FilterEditMode::Normal;
        if let Some(ref draft) = initial_draft
            && !draft.trim().is_empty()
        {
            rules.push(FilterRule {
                expr: draft.clone(),
                enabled: true,
                is_drilldown: false,
            });
            cursor = rules.len() - 1;
            text_cursor = prev_char_boundary(draft, draft.len());
        } else if rules.is_empty() {
            rules.push(FilterRule {
                expr: String::new(),
                enabled: true,
                is_drilldown: false,
            });
            edit_mode = FilterEditMode::Insert;
        } else {
            cursor = rules.len() - 1;
            let expr = &rules[cursor].expr;
            text_cursor = prev_char_boundary(expr, expr.len());
        }
        let mut state = Self {
            initial_draft,
            rules,
            suspended: app.view().suspended_filters.clone(),
            cursor,
            edit_mode,
            text_cursor,
            ..Self::default()
        };
        state.revalidate(app);
        if state.edit_mode == FilterEditMode::Insert {
            sync_live_autocomplete(app, &mut state, false);
        }
        state
    }

    fn snapshot(&self) -> FilterSnapshot {
        FilterSnapshot {
            rules: self.rules.clone(),
            suspended: self.suspended.clone(),
            cursor: self.cursor,
            text_cursor: self.text_cursor,
        }
    }

    fn push_undo(&mut self) {
        self.undo_stack.push(self.snapshot());
        self.redo_stack.clear();
    }

    fn restore_snapshot(&mut self, snap: FilterSnapshot) {
        self.rules = snap.rules;
        self.suspended = snap.suspended;
        self.cursor = snap.cursor;
        self.text_cursor = snap.text_cursor;
        self.clamp_cursors();
    }

    fn clamp_cursors(&mut self) {
        if self.rules.is_empty() {
            self.cursor = 0;
            self.text_cursor = 0;
        } else {
            self.cursor = self.cursor.min(self.rules.len() - 1);
            let expr = &self.rules[self.cursor].expr;
            let len = expr.len();
            let max_pos = if self.edit_mode == FilterEditMode::Normal && len > 0 {
                prev_char_boundary(expr, len)
            } else {
                len
            };
            self.text_cursor = self.text_cursor.min(max_pos);
            while self.text_cursor > 0 && !expr.is_char_boundary(self.text_cursor) {
                self.text_cursor -= 1;
            }
        }
    }

    fn revalidate(&mut self, app: &App) {
        let col_order = &app.view().col_order;
        self.preview_total_rows = app.view().base_row_indices.len();
        self.preview_match_count = None;
        self.preview_error = None;
        let mut has_enabled_blank = false;
        for (idx, rule) in self.rules.iter().enumerate() {
            if !rule.enabled {
                continue;
            }
            if self.suspended.get(idx).is_some() {
                self.error_span = Some(0..rule.expr.len());
                self.syntax_status = Err("Restore the field or use S to replace the rule".into());
                self.error_rule_idx = Some(idx);
                return;
            }
            if rule.expr.trim().is_empty() {
                has_enabled_blank = true;
                continue;
            }
            if let Err(err) = crate::expr::validate_draft(&rule.expr, &app.table, col_order) {
                self.error_span = crate::expr::draft_error_span(&rule.expr, &err);
                self.syntax_status = Err(err.to_string());
                self.error_rule_idx = Some(idx);
                return;
            }
        }
        self.syntax_status = Ok(());
        self.error_rule_idx = None;
        self.error_span = None;

        if !self.rules.iter().any(|r| r.enabled && !r.expr.trim().is_empty()) {
            self.preview_match_count = (!has_enabled_blank).then_some(self.preview_total_rows);
            return;
        }
        if app.background_filter_preview(&self.rules) {
            // The same rule can observe a different external list after the draft is reopened.
            let revision = app.filter_preview_revision.get().wrapping_add(1);
            app.filter_preview_revision.set(revision);
            self.preview_revision = revision;
            return;
        }
        let rules = normalized_filter_rules(self.rules.clone());
        let result = app.view().preview_filter_count(&app.table, &rules, None);
        self.set_preview_result(result);
    }

    pub(super) fn set_preview_result(&mut self, result: Result<usize, OpsError>) {
        match result {
            Ok(count) => {
                self.preview_match_count = Some(count);
                self.preview_error = None;
            }
            Err(error) => {
                self.preview_match_count = None;
                self.preview_error = Some(match error {
                    OpsError::Expr(ExprError::FileRead { path, detail }) => {
                        format!("{detail} (failed to read list file '{path}')")
                    }
                    other => other.to_string(),
                });
            }
        }
    }

    fn ensure_rule_for_insert(&mut self) {
        if self.rules.is_empty() {
            self.push_undo();
            self.rules.push(FilterRule {
                expr: String::new(),
                enabled: true,
                is_drilldown: false,
            });
            self.cursor = 0;
            self.text_cursor = 0;
            self.dirty_in_insert = true;
        }
    }

    fn ensure_insert_undo(&mut self) {
        if !self.dirty_in_insert {
            self.push_undo();
            self.dirty_in_insert = true;
        }
    }
}

fn complete_at_file_items(app: &App, path_prefix: &str) -> Vec<AutocompleteItem> {
    app.cached_fs_path_candidates(path_prefix)
        .into_iter()
        .map(|p| {
            let kind = if p.ends_with('/') { "dir" } else { "file" };
            let insert_text = ex::format_at_file_insert(&p, true);
            AutocompleteItem {
                phys_col: 0,
                insert_text,
                display_label: p,
                sample_preview: kind.to_string(),
            }
        })
        .collect()
}

/// Strips leading `$` FIRST, then `{` or quote wrapper (`"`, `'`), so `@file:$1`, `@file:${Col`,
/// `@file:$"Col`, and `@file:col` all produce the clean query string for external column filtering.
pub(crate) fn extract_external_col_query(raw_prefix: &str) -> String {
    let after_dollar = raw_prefix.strip_prefix('$').unwrap_or(raw_prefix);
    if let Some(braced) = after_dollar.strip_prefix('{') {
        braced.to_string()
    } else {
        ex::unquote_at_file_prefix(after_dollar)
    }
}

fn complete_at_sheet_items(app: &App, path: &str, query: &str) -> Vec<AutocompleteItem> {
    let sheets = app.cached_excel_sheets(path);
    let q = query.to_lowercase();
    sheets
        .into_iter()
        .enumerate()
        .filter(|(idx, name)| {
            q.is_empty()
                || name.to_lowercase().contains(&q)
                || (idx + 1).to_string().starts_with(&q)
        })
        .map(|(idx, name)| {
            let is_numeric = !name.is_empty() && name.bytes().all(|b| b.is_ascii_digit());
            let needs_quotes = is_numeric
                || name.chars().any(char::is_whitespace)
                || name.contains([':', '#', '"', '\'', '(', ')', ',']);
            let insert_text = if needs_quotes {
                format!("\"{}\":$", crate::expr::escape_filter_str(&name))
            } else {
                format!("{name}:$")
            };
            AutocompleteItem {
                phys_col: idx,
                insert_text,
                display_label: format!("#{} {name}", idx + 1),
                sample_preview: "sheet (adds :$)".to_string(),
            }
        })
        .collect()
}

pub(crate) fn complete_filter_operator_items(query: &str) -> Vec<AutocompleteItem> {
    const OPS: &[(&str, &str, &str)] = &[
        ("== (exact equals)", "== ", "exact match (string or number)"),
        ("!= (not equals)", "!= ", "not equal"),
        ("contains (substring)", "contains ", "partial substring match"),
        ("contains @file", "contains @", "cell contains any value in @file:$col"),
        ("in @file", "in @", "exact cell match in @file:$col"),
        ("in (a, b)", "in (", "exact cell match in inline list"),
        ("not contains (substr)", "not contains ", "exclude cells containing substring"),
        ("not contains @file", "not contains @", "exclude cells containing @file:$col"),
        ("not in @file", "not in @", "exclude cells matching @file:$col"),
        ("not in (a, b)", "not in (", "exclude cells in inline list"),
        ("~ /regex/", "~ /", "regex match (add /i for case-insensitive)"),
        ("!~ /regex/", "!~ /", "regex not match"),
        ("> (greater)", "> ", "numeric >"),
        (">= (greater/eq)", ">= ", "numeric >="),
        ("< (less)", "< ", "numeric <"),
        ("<= (less/eq)", "<= ", "numeric <="),
    ];
    let q = query.trim().to_lowercase();
    OPS.iter()
        .filter(|(label, ins, desc)| {
            q.is_empty()
                || ins.to_lowercase().starts_with(&q)
                || label.to_lowercase().contains(&q)
                || desc.to_lowercase().contains(&q)
        })
        .map(|(label, ins, desc)| AutocompleteItem {
            phys_col: 0,
            insert_text: (*ins).to_string(),
            display_label: (*label).to_string(),
            sample_preview: (*desc).to_string(),
        })
        .collect()
}

pub(crate) fn complete_filter_combinator_items(query: &str) -> Vec<AutocompleteItem> {
    const COMBS: &[(&str, &str, &str)] = &[
        ("&& (AND)", "&& ", "both conditions must match"),
        ("|| (OR)", "|| ", "either condition matches"),
        ("and (AND)", "and ", "Python-style logical AND"),
        ("or (OR)", "or ", "Python-style logical OR"),
    ];
    let q = query.trim().to_lowercase();
    COMBS
        .iter()
        .filter(|(label, ins, _)| {
            q.is_empty()
                || ins.trim().starts_with(&q)
                || label.to_lowercase().contains(&q)
        })
        .map(|(label, ins, desc)| AutocompleteItem {
            phys_col: 0,
            insert_text: (*ins).to_string(),
            display_label: (*label).to_string(),
            sample_preview: (*desc).to_string(),
        })
        .collect()
}

pub(crate) fn complete_filter_starter_items(
    query: &str,
    table: &DataTable,
    view: &TableView,
) -> Vec<AutocompleteItem> {
    let mut items = complete_columns(query, table, view);
    let q = query.trim().to_lowercase();
    let funcs = [
        ("is_na($col)", "is_na($", "check whether column is NA / empty"),
        ("has_kv($col, k, v)", "has_kv($", "match structured key=value pair"),
        ("not (negate)", "not ", "negate condition"),
    ];
    for (label, ins, desc) in funcs {
        if q.is_empty()
            || ins.to_lowercase().starts_with(&q)
            || label.to_lowercase().contains(&q)
        {
            items.push(AutocompleteItem {
                phys_col: usize::MAX,
                insert_text: ins.to_string(),
                display_label: label.to_string(),
                sample_preview: desc.to_string(),
            });
        }
    }
    items
}

pub(crate) fn filter_external_col_items(
    cols: &[crate::expr::ExternalColPreview],
    query: &str,
) -> Vec<AutocompleteItem> {
    let q = query.to_lowercase();
    let mut items: Vec<AutocompleteItem> = cols
        .iter()
        .filter(|c| {
            if q.is_empty() {
                return true;
            }
            let idx_str = c.index.to_string();
            idx_str.starts_with(&q)
                || c.header
                    .as_deref()
                    .is_some_and(|h| h.to_lowercase().contains(&q))
        })
        .map(|c| {
            let display_label = match &c.header {
                Some(h) => format!("${} {h}", c.index),
                None => format!("${} (col {})", c.index, c.index),
            };
            let insert_text = crate::expr::format_external_col_selector(c);
            AutocompleteItem {
                phys_col: c.index.saturating_sub(1),
                insert_text,
                display_label,
                sample_preview: c.samples.join(", "),
            }
        })
        .collect();

    if let Some(last) = cols.last()
        && (q.is_empty() || "nf".starts_with(&q) || "last".starts_with(&q))
    {
        let last_label = match &last.header {
            Some(h) => format!("$NF (last: {h})"),
            None => format!("$NF (last: col {})", last.index),
        };
        items.push(AutocompleteItem {
            phys_col: last.index.saturating_sub(1),
            insert_text: "$NF".to_string(),
            display_label: last_label,
            sample_preview: last.samples.join(", "),
        });
    }
    items
}

fn open_external_col_autocomplete(
    app: &App,
    col_start: usize,
    path: String,
    sheet: Option<String>,
    sheet_quoted: bool,
    raw_prefix: &str,
) -> AutocompleteState {
    let cached = app.cached_external_file_cols(&path, sheet.as_deref(), sheet_quoted);
    let query = extract_external_col_query(raw_prefix);
    let items = filter_external_col_items(&cached, &query);
    AutocompleteState {
        query_start: col_start,
        kind: AutocompleteKind::AtFileCol {
            path,
            sheet,
            cached,
        },
        items,
        selected: 0,
        ambient: false,
        navigated: false,
    }
}

/// Values picked from the table use text equality. The separate NA item is a predicate literal.
pub(crate) fn filter_rhs_items(app: &App, context: &FilterRhsValueContext<'_>) -> Vec<AutocompleteItem> {
    let query = context.query.trim_matches(['"', '\'']).to_lowercase();
    let mut items: Vec<_> = app.cached_col_values(context.phys_col, false)
        .into_iter()
        .filter(|(value, _)| query.is_empty() || value.to_lowercase().contains(&query))
        .take(24)
        .map(|(value, count)| AutocompleteItem {
            phys_col: context.phys_col,
            insert_text: format!("\"{}\"", crate::expr::escape_filter_str(&value)),
            display_label: value,
            sample_preview: format!("{count} rows"),
        })
        .collect();
    if context.is_equality && "na".starts_with(&query) {
        items.push(AutocompleteItem {
            phys_col: context.phys_col,
            insert_text: "NA".to_string(),
            display_label: "NA (missing/empty)".to_string(),
            sample_preview: "missing value".to_string(),
        });
    }
    items
}

/// Unified context-driven live autocomplete engine for [`FilterModalState`] Insert mode.
/// Called after edits, deletions, cursor moves, and Normal→Insert transitions so every typing
/// step has real-time autocomplete without hijacking `Enter` on valid ambient expressions.
fn sync_live_autocomplete(app: &App, fm: &mut FilterModalState, force_open: bool) {
    if fm.edit_mode != FilterEditMode::Insert {
        fm.autocomplete = None;
        return;
    }
    let Some(rule) = fm.rules.get(fm.cursor) else {
        fm.autocomplete = None;
        return;
    };
    let end = clamp_char_boundary(&rule.expr, fm.text_cursor);
    if !force_open && fm.dismissed_cursor == Some(end) {
        return;
    }
    if force_open {
        fm.dismissed_cursor = None;
    }
    let expr = rule.expr.as_str();
    let table = &app.table;
    let view = app.view();

    if let Some(body) = expr[..end].trim_start().strip_prefix(crate::vcf_filter::RULE_PREFIX) {
        let (start, items) = super::genomic::vcf_completions(app, body);
        fm.autocomplete = (!items.is_empty()).then_some(AutocompleteState {
            query_start: end - body.len() + start,
            kind: AutocompleteKind::Starters,
            items,
            selected: 0,
            ambient: true,
            navigated: false,
        });
        return;
    }

    // 1. External `@file` / `@file#sheet` / `@file:$col` (highest priority — never leaks current cols!)
    if let Some(ctx) = inspect_at_context(expr, end) {
        match ctx {
            AtContext::Path { at_pos, raw_prefix } => {
                let path_prefix = ex::unquote_at_file_prefix(&raw_prefix);
                let mut items = complete_at_file_items(app, &path_prefix);
                items.retain(|item| {
                    ex::at_file_edit(&item.display_label, &raw_prefix, &expr[end..]).is_some()
                });
                fm.autocomplete = Some(AutocompleteState {
                    query_start: at_pos,
                    kind: AutocompleteKind::AtFilePath,
                    items,
                    selected: 0,
                    ambient: false,
                    navigated: false,
                });
                return;
            }
            AtContext::Sheet {
                sheet_start,
                path,
                raw_prefix,
            } => {
                let query = ex::unquote_at_file_prefix(&raw_prefix);
                let items = complete_at_sheet_items(app, &path, &query);
                fm.autocomplete = (!items.is_empty()).then_some(AutocompleteState {
                    query_start: sheet_start,
                    kind: AutocompleteKind::AtFileSheet { path },
                    items,
                    selected: 0,
                    ambient: false,
                    navigated: false,
                });
                return;
            }
            AtContext::Col {
                col_start,
                path,
                sheet,
                sheet_quoted,
                raw_prefix,
            } => {
                let ext_ac = open_external_col_autocomplete(
                    app,
                    col_start,
                    path,
                    sheet,
                    sheet_quoted,
                    &raw_prefix,
                );
                fm.autocomplete = (!ext_ac.items.is_empty()).then_some(ext_ac);
                return;
            }
        }
    }

    // 2. Active `$col` / `${col` token (explicit `$` trigger)
    if let Some(dollar_pos) = find_active_dollar_token(expr, end) {
        let raw_query = &expr[dollar_pos + 1..end];
        let query = raw_query.strip_prefix(['{', '"']).unwrap_or(raw_query);
        let items = complete_columns(query, table, view);
        fm.autocomplete = Some(AutocompleteState {
            query_start: dollar_pos,
            kind: AutocompleteKind::CurrentCols,
            items,
            selected: 0,
            ambient: false,
            navigated: false,
        });
        return;
    }

    // 3. Inside `has_kv($col, <key>, <val>)` -> live KV keys or sample values!
    if let Some(kv_ctx) = detect_filter_has_kv_context(expr, end, table, &view.col_order) {
        let summaries = app.cached_kv_key_summaries(kv_ctx.phys_col);
        let q_lower = kv_ctx.query.to_lowercase();
        let dialect = app.cached_col_kv_dialect(kv_ctx.phys_col);
        let vcf_dict = table.vcf_header_dict();
        let is_vcf_sample = matches!(
            dialect,
            Some(crate::kv::KvDialect::VcfSampleFormat { .. })
        );
        let is_vcf_info = table.bio_format() == crate::table::BioFormat::Vcf
            && table
                .col_name(kv_ctx.phys_col)
                .is_some_and(|n| n.eq_ignore_ascii_case("INFO"));
        let (items, is_value) = if let Some(ref key_name) = kv_ctx.selected_key {
            let vals: Vec<AutocompleteItem> = summaries
                .into_iter()
                .find(|s| s.key == *key_name)
                .map(|s| s.samples)
                .unwrap_or_default()
                .into_iter()
                .filter(|v| q_lower.is_empty() || v.to_lowercase().contains(&q_lower))
                .map(|v| AutocompleteItem {
                    phys_col: kv_ctx.phys_col,
                    // `has_kv($col, "key", "val")` always expects a quoted string literal (even for "NA").
                    insert_text: format!("\"{}\"", crate::expr::escape_filter_str(&v)),
                    display_label: v,
                    sample_preview: format!("value of {key_name}"),
                })
                .collect();
            (vals, true)
        } else {
            let keys: Vec<AutocompleteItem> = summaries
                .into_iter()
                .filter(|s| q_lower.is_empty() || s.key.to_lowercase().contains(&q_lower))
                .map(|s| {
                    let vcf_desc = vcf_dict.and_then(|d| {
                        if is_vcf_sample {
                            d.describe_format(&s.key)
                        } else if is_vcf_info {
                            d.describe_info(&s.key)
                        } else {
                            None
                        }
                    });
                    let base_preview = if s.samples.is_empty() {
                        format!("{}/{} rows", s.row_count, s.sampled_rows)
                    } else {
                        format!("{} ({}/{})", s.samples.join(", "), s.row_count, s.sampled_rows)
                    };
                    let sample_preview = match vcf_desc {
                        Some(desc) => format!("{desc} · {base_preview}"),
                        None => base_preview,
                    };
                    AutocompleteItem {
                        phys_col: kv_ctx.phys_col,
                        insert_text: format!("\"{}\", ", crate::expr::escape_filter_str(&s.key)),
                        display_label: s.key,
                        sample_preview,
                    }
                })
                .collect();
            (keys, false)
        };
        fm.autocomplete = (!items.is_empty()).then_some(AutocompleteState {
            query_start: kv_ctx.replace_start,
            kind: AutocompleteKind::KvKeys {
                phys_col: kv_ctx.phys_col,
                is_value,
            },
            items,
            selected: 0,
            ambient: !force_open,
            navigated: false,
        });
        return;
    }

    // 4. RHS column values after `$col == `, `!= `, `contains `, `in (`
    if let Some(val_ctx) = detect_filter_rhs_value_context(expr, end, table, &view.col_order) {
        let items = filter_rhs_items(app, &val_ctx);
        fm.autocomplete = (!items.is_empty()).then_some(AutocompleteState {
            query_start: val_ctx.replace_start,
            kind: AutocompleteKind::ColValues {
                phys_col: val_ctx.phys_col,
            },
            items,
            selected: 0,
            ambient: !force_open,
            navigated: false,
        });
        return;
    }

    // 5. Logical combinators (`&&`, `||`, `and`, `or`) after a complete valid predicate + space
    // Checked BEFORE operators so RHS column/external-column refs (`$a == $b `, `$a in @f:$1 `)
    // offer `&&`/`||` instead of comparison operators!
    if let Some((comb_start, comb_q)) =
        detect_filter_combinator_context(expr, end, table, &view.col_order)
    {
        let items = complete_filter_combinator_items(comb_q);
        fm.autocomplete = (!items.is_empty()).then_some(AutocompleteState {
            query_start: comb_start,
            kind: AutocompleteKind::Combinators,
            items,
            selected: 0,
            ambient: !force_open,
            navigated: false,
        });
        return;
    }

    // 6. Comparison operators after valid `$col ` or `$col not ` (including `$0 `)
    if let Some((op_start, op_query)) =
        detect_valid_filter_operator_context(expr, end, table, &view.col_order)
    {
        let items = complete_filter_operator_items(op_query);
        fm.autocomplete = (!items.is_empty()).then_some(AutocompleteState {
            query_start: op_start,
            kind: AutocompleteKind::Operators,
            items,
            selected: 0,
            ambient: !force_open,
            navigated: false,
        });
        return;
    }

    // 7. Clause starter (empty rule, or after `&& `, `|| `, `and `, `or `, `not `, `(`, `is_na(`, `has_kv(`)
    let before = &expr[..end];
    let trimmed_before = before.trim_end();
    let is_starter_pos = trimmed_before.is_empty()
        || before.ends_with("&& ")
        || before.ends_with("|| ")
        || before.ends_with("and ")
        || before.ends_with("or ")
        || before.ends_with("not ")
        || trimmed_before.ends_with('(')
        || trimmed_before.ends_with('!');
    if is_starter_pos {
        let items = complete_filter_starter_items("", table, view);
        fm.autocomplete = (!items.is_empty()).then_some(AutocompleteState {
            query_start: end,
            kind: AutocompleteKind::Starters,
            items,
            selected: 0,
            ambient: !force_open,
            navigated: false,
        });
        return;
    }

    // Partial starter function word (`is`, `has`, `not`) at start of clause
    let ws_start = before
        .rfind(|c: char| c.is_whitespace() || matches!(c, '(' | '!'))
        .map_or(0, |p| p + before[p..].chars().next().map_or(1, char::len_utf8));
    let tail = &before[ws_start..];
    let before_tail = before[..ws_start].trim_end();
    if !tail.is_empty()
        && (before_tail.is_empty()
            || before_tail.ends_with("&&")
            || before_tail.ends_with("||")
            || before_tail.ends_with("and")
            || before_tail.ends_with("or")
            || before_tail.ends_with('(')
            || before_tail.ends_with('!'))
    {
        let tl = tail.to_lowercase();
        if "is_na(".starts_with(&tl) || "has_kv(".starts_with(&tl) || "not".starts_with(&tl) {
            let items = complete_filter_starter_items(tail, table, view)
                .into_iter()
                .filter(|it| it.insert_text.to_lowercase().starts_with(&tl))
                .collect::<Vec<_>>();
            fm.autocomplete = (!items.is_empty()).then_some(AutocompleteState {
                query_start: ws_start,
                kind: AutocompleteKind::Starters,
                items,
                selected: 0,
                ambient: !force_open,
                navigated: false,
            });
            return;
        }
    }

    fm.autocomplete = None;
}

pub(crate) fn handle_filter_modal_key(app: &mut App, key: KeyEvent) -> AppAction {
    let Mode::FilterModal(mut fm) = std::mem::replace(&mut app.mode, Mode::Normal) else {
        return AppAction::Continue;
    };

    let was_normal = fm.edit_mode == FilterEditMode::Normal;
    let close_modal = match fm.edit_mode {
        FilterEditMode::Normal => handle_filter_normal(app, &mut fm, key),
        FilterEditMode::Insert => handle_filter_insert(app, &mut fm, key),
    };

    if !close_modal {
        if was_normal && fm.edit_mode == FilterEditMode::Insert {
            fm.dismissed_cursor = None;
            sync_live_autocomplete(app, &mut fm, false);
        }
        app.mode = Mode::FilterModal(fm);
    }
    AppAction::Continue
}

pub(super) fn normalized_filter_rules(mut rules: Vec<FilterRule>) -> Vec<FilterRule> {
    for rule in &mut rules {
        if let std::borrow::Cow::Owned(expr) = ex::paths::normalize_filter_paths(&rule.expr) {
            rule.expr = expr;
        }
    }
    rules
}

fn apply_filter_modal_rules(app: &mut App, fm: &mut FilterModalState) -> bool {
    fm.autocomplete = None;
    fm.pending_insert_ctrl_r = false;
    fm.dirty_in_insert = false;
    let mut kept = 0;
    fm.rules.retain(|rule| {
        if rule.expr.trim().is_empty() {
            fm.suspended.remove_rule(kept);
            false
        } else {
            kept += 1;
            true
        }
    });
    fm.clamp_cursors();
    fm.revalidate(app);
    if let Err(ref err) = fm.syntax_status {
        fm.status_msg = Some(err.clone());
        return false;
    }
    let mut next_view = app.view().clone();
    next_view.suspended_filters = fm.suspended.clone();
    match next_view.set_filter_rules(&app.table, normalized_filter_rules(fm.rules.clone())) {
        Ok(()) => {
            let count = next_view.row_indices.len();
            app.push_view(next_view);
            app.status_msg = Some(format!("Filtered: {count} rows"));
            true
        }
        Err(err) => {
            let msg = err.to_string();
            fm.set_preview_result(Err(err));
            fm.status_msg = Some(msg);
            false
        }
    }
}

fn handle_filter_normal(app: &mut App, fm: &mut FilterModalState, key: KeyEvent) -> bool {
    let plain = no_ctrl_alt(key);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    fm.status_msg = None;

    if let Some(pending) = fm.pending_key.take() {
        match (pending, key.code) {
            ('g', KeyCode::Char('g')) if plain => {
                fm.cursor = 0;
                fm.clamp_cursors();
                return false;
            }
            ('d', KeyCode::Char('d')) if plain => {
                if !fm.rules.is_empty() {
                    fm.push_undo();
                    let removed = fm.rules.remove(fm.cursor);
                    fm.yank_binding = fm.suspended.remove_rule(fm.cursor);
                    fm.yank_buf = Some(removed);
                    fm.clamp_cursors();
                    fm.revalidate(app);
                }
                return false;
            }
            ('d', KeyCode::Char('G')) if plain => {
                if !fm.rules.is_empty() {
                    fm.push_undo();
                    let idx = fm.cursor.min(fm.rules.len() - 1);
                    let removed: Vec<FilterRule> = fm.rules.drain(idx..).collect();
                    if let Some(first) = removed.into_iter().next() {
                        fm.yank_binding = fm.suspended.get(idx).cloned();
                        fm.suspended.truncate(idx);
                        fm.yank_buf = Some(first);
                    }
                    fm.clamp_cursors();
                    fm.revalidate(app);
                }
                return false;
            }
            ('d', KeyCode::Char('w')) if plain => {
                if !fm.rules.is_empty() {
                    let start = clamp_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
                    let end = next_word_start(&fm.rules[fm.cursor].expr, start);
                    if start < end {
                        fm.push_undo();
                        fm.rules[fm.cursor].expr.drain(start..end);
                        fm.text_cursor = start;
                        fm.clamp_cursors();
                        fm.revalidate(app);
                    }
                }
                return false;
            }
            ('d', KeyCode::Char('b')) if plain => {
                if !fm.rules.is_empty() {
                    let end = clamp_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
                    let start = prev_word_start(&fm.rules[fm.cursor].expr, end);
                    if start < end {
                        fm.push_undo();
                        fm.rules[fm.cursor].expr.drain(start..end);
                        fm.text_cursor = start;
                        fm.clamp_cursors();
                        fm.revalidate(app);
                    }
                }
                return false;
            }
            ('d', KeyCode::Char('e')) if plain => {
                if !fm.rules.is_empty() {
                    let expr = &fm.rules[fm.cursor].expr;
                    let start = clamp_char_boundary(expr, fm.text_cursor);
                    if start < expr.len() {
                        let end_char = next_word_end_char(expr, start);
                        let end = next_char_boundary(expr, end_char);
                        if start < end {
                            fm.push_undo();
                            fm.rules[fm.cursor].expr.drain(start..end);
                            fm.text_cursor = start;
                            fm.clamp_cursors();
                            fm.revalidate(app);
                        }
                    }
                }
                return false;
            }
            ('d', KeyCode::Char('$')) if plain => {
                if !fm.rules.is_empty() {
                    let pos = clamp_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
                    if pos < fm.rules[fm.cursor].expr.len() {
                        fm.push_undo();
                        fm.rules[fm.cursor].expr.truncate(pos);
                        fm.text_cursor = pos;
                        fm.clamp_cursors();
                        fm.revalidate(app);
                    }
                }
                return false;
            }
            ('d', KeyCode::Char('0')) if plain => {
                if !fm.rules.is_empty() {
                    let end = clamp_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
                    if end > 0 {
                        fm.push_undo();
                        fm.rules[fm.cursor].expr.drain(..end);
                        fm.text_cursor = 0;
                        fm.clamp_cursors();
                        fm.revalidate(app);
                    }
                }
                return false;
            }
            ('y', KeyCode::Char('y')) if plain => {
                if let Some(rule) = fm.rules.get(fm.cursor) {
                    fm.yank_binding = fm.suspended.get(fm.cursor).cloned();
                    fm.yank_buf = Some(rule.clone());
                    fm.status_msg = Some("Yanked filter rule".to_string());
                }
                return false;
            }
            ('c', KeyCode::Char('b')) if plain => {
                if fm.rules.is_empty() {
                    fm.ensure_rule_for_insert();
                } else {
                    fm.push_undo();
                    let expr = &mut fm.rules[fm.cursor].expr;
                    let end = clamp_char_boundary(expr, fm.text_cursor);
                    let start = prev_word_start(expr, end);
                    expr.drain(start..end);
                    fm.text_cursor = start;
                    fm.dirty_in_insert = true;
                }
                fm.edit_mode = FilterEditMode::Insert;
                fm.revalidate(app);
                return false;
            }
            ('c', KeyCode::Char('w')) if plain => {
                if fm.rules.is_empty() {
                    fm.ensure_rule_for_insert();
                } else {
                    fm.push_undo();
                    let expr = &mut fm.rules[fm.cursor].expr;
                    let start = clamp_char_boundary(expr, fm.text_cursor);
                    let end = word_change_end(expr, start);
                    expr.drain(start..end);
                    fm.text_cursor = start;
                    fm.dirty_in_insert = true;
                }
                fm.edit_mode = FilterEditMode::Insert;
                fm.revalidate(app);
                return false;
            }
            ('c', KeyCode::Char('e')) if plain => {
                if fm.rules.is_empty() {
                    fm.ensure_rule_for_insert();
                } else {
                    fm.push_undo();
                    let expr = &mut fm.rules[fm.cursor].expr;
                    let start = clamp_char_boundary(expr, fm.text_cursor);
                    if start < expr.len() {
                        let end_char = next_word_end_char(expr, start);
                        let end = next_char_boundary(expr, end_char);
                        expr.drain(start..end);
                    }
                    fm.text_cursor = start;
                    fm.dirty_in_insert = true;
                }
                fm.edit_mode = FilterEditMode::Insert;
                fm.revalidate(app);
                return false;
            }
            ('c', KeyCode::Char('$')) if plain => {
                if fm.rules.is_empty() {
                    fm.ensure_rule_for_insert();
                } else {
                    let pos = clamp_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
                    fm.push_undo();
                    fm.rules[fm.cursor].expr.truncate(pos);
                    fm.text_cursor = pos;
                    fm.dirty_in_insert = true;
                }
                fm.edit_mode = FilterEditMode::Insert;
                fm.revalidate(app);
                return false;
            }
            ('c', KeyCode::Char('0')) if plain => {
                if fm.rules.is_empty() {
                    fm.ensure_rule_for_insert();
                } else {
                    let end = clamp_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
                    fm.push_undo();
                    fm.rules[fm.cursor].expr.drain(..end);
                    fm.text_cursor = 0;
                    fm.dirty_in_insert = true;
                }
                fm.edit_mode = FilterEditMode::Insert;
                fm.revalidate(app);
                return false;
            }
            ('c', KeyCode::Char('c')) if plain => {
                if fm.rules.is_empty() {
                    fm.ensure_rule_for_insert();
                } else {
                    fm.push_undo();
                    fm.suspended.forget(fm.cursor);
                    fm.rules[fm.cursor].expr.clear();
                    fm.text_cursor = 0;
                    fm.dirty_in_insert = true;
                }
                fm.edit_mode = FilterEditMode::Insert;
                fm.revalidate(app);
                return false;
            }
            ('r', KeyCode::Char(ch)) if plain => {
                if !fm.rules.is_empty() {
                    let len = fm.rules[fm.cursor].expr.len();
                    let pos = clamp_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
                    if pos < len {
                        fm.push_undo();
                        let next = next_char_boundary(&fm.rules[fm.cursor].expr, pos);
                        let mut buf = [0u8; 4];
                        let s = ch.encode_utf8(&mut buf);
                        fm.rules[fm.cursor].expr.replace_range(pos..next, s);
                        fm.text_cursor = pos;
                        fm.clamp_cursors();
                        fm.revalidate(app);
                    }
                }
                return false;
            }
            _ => {
                return false;
            }
        }
    }

    match key.code {
        KeyCode::Esc | KeyCode::Char('q') if plain => true,
        KeyCode::Enter if plain => apply_filter_modal_rules(app, fm),
        KeyCode::Char('s' | 'S') if ctrl => apply_filter_modal_rules(app, fm),
        KeyCode::Char('g' | 'd' | 'y' | 'c' | 'r') if plain => {
            fm.pending_key = Some(match key.code {
                KeyCode::Char(ch) => ch,
                _ => unreachable!(),
            });
            false
        }
        KeyCode::Char('j') | KeyCode::Down if plain => {
            if !fm.rules.is_empty() {
                fm.cursor = (fm.cursor + 1).min(fm.rules.len() - 1);
                fm.clamp_cursors();
            }
            false
        }
        KeyCode::Char('k') | KeyCode::Up if plain => {
            fm.cursor = fm.cursor.saturating_sub(1);
            fm.clamp_cursors();
            false
        }
        KeyCode::Char('G') if plain => {
            fm.cursor = fm.rules.len().saturating_sub(1);
            fm.clamp_cursors();
            false
        }
        KeyCode::Char('h') | KeyCode::Left if plain => {
            if let Some(rule) = fm.rules.get(fm.cursor) {
                fm.text_cursor = prev_char_boundary(&rule.expr, fm.text_cursor);
            }
            false
        }
        KeyCode::Char('l') | KeyCode::Right if plain => {
            if let Some(rule) = fm.rules.get(fm.cursor) {
                fm.text_cursor = next_char_boundary(&rule.expr, fm.text_cursor);
                fm.clamp_cursors();
            }
            false
        }
        KeyCode::Char('0') | KeyCode::Home if plain => {
            fm.text_cursor = 0;
            false
        }
        KeyCode::Char('^') if plain => {
            if let Some(rule) = fm.rules.get(fm.cursor) {
                fm.text_cursor = rule
                    .expr
                    .char_indices()
                    .find(|(_, ch)| !ch.is_whitespace())
                    .map_or(0, |(idx, _)| idx);
            }
            false
        }
        KeyCode::Char('$') | KeyCode::End if plain => {
            if let Some(rule) = fm.rules.get(fm.cursor) {
                fm.text_cursor = prev_char_boundary(&rule.expr, rule.expr.len());
            }
            false
        }
        KeyCode::Char('w') if plain => {
            if let Some(rule) = fm.rules.get(fm.cursor) {
                fm.text_cursor = next_word_start(&rule.expr, fm.text_cursor);
                fm.clamp_cursors();
            }
            false
        }
        KeyCode::Char('e') if plain => {
            if let Some(rule) = fm.rules.get(fm.cursor) {
                fm.text_cursor = next_word_end_char(&rule.expr, fm.text_cursor);
                fm.clamp_cursors();
            }
            false
        }
        KeyCode::Char('b') if plain => {
            if let Some(rule) = fm.rules.get(fm.cursor) {
                fm.text_cursor = prev_word_start(&rule.expr, fm.text_cursor);
            }
            false
        }
        KeyCode::Char('x') | KeyCode::Delete if plain => {
            if !fm.rules.is_empty() {
                let len = fm.rules[fm.cursor].expr.len();
                let pos = clamp_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
                if pos < len {
                    fm.push_undo();
                    let next = next_char_boundary(&fm.rules[fm.cursor].expr, pos);
                    fm.rules[fm.cursor].expr.drain(pos..next);
                    fm.text_cursor = pos;
                    fm.clamp_cursors();
                    fm.revalidate(app);
                }
            }
            false
        }
        KeyCode::Char('X') | KeyCode::Backspace if plain => {
            if !fm.rules.is_empty() {
                let pos = clamp_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
                if pos > 0 {
                    fm.push_undo();
                    let prev = prev_char_boundary(&fm.rules[fm.cursor].expr, pos);
                    fm.rules[fm.cursor].expr.drain(prev..pos);
                    fm.text_cursor = prev;
                    fm.clamp_cursors();
                    fm.revalidate(app);
                }
            }
            false
        }
        KeyCode::Char('s') if plain => {
            if fm.rules.is_empty() {
                fm.ensure_rule_for_insert();
            } else {
                let len = fm.rules[fm.cursor].expr.len();
                let pos = clamp_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
                fm.push_undo();
                if pos < len {
                    let next = next_char_boundary(&fm.rules[fm.cursor].expr, pos);
                    fm.rules[fm.cursor].expr.drain(pos..next);
                }
                fm.text_cursor = pos;
                fm.dirty_in_insert = true;
            }
            fm.edit_mode = FilterEditMode::Insert;
            fm.revalidate(app);
            false
        }
        KeyCode::Char('D') if plain => {
            if !fm.rules.is_empty() {
                let pos = clamp_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
                if pos < fm.rules[fm.cursor].expr.len() {
                    fm.push_undo();
                    fm.rules[fm.cursor].expr.truncate(pos);
                    fm.text_cursor = pos;
                    fm.clamp_cursors();
                    fm.revalidate(app);
                }
            }
            false
        }
        KeyCode::Char('C') if plain => {
            if fm.rules.is_empty() {
                fm.ensure_rule_for_insert();
            } else {
                let pos = clamp_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
                fm.push_undo();
                fm.rules[fm.cursor].expr.truncate(pos);
                fm.text_cursor = pos;
                fm.dirty_in_insert = true;
            }
            fm.edit_mode = FilterEditMode::Insert;
            fm.revalidate(app);
            false
        }
        KeyCode::Char('S') if plain => {
            if fm.rules.is_empty() {
                fm.ensure_rule_for_insert();
            } else {
                fm.push_undo();
                fm.suspended.forget(fm.cursor);
                fm.rules[fm.cursor].expr.clear();
                fm.text_cursor = 0;
                fm.dirty_in_insert = true;
            }
            fm.edit_mode = FilterEditMode::Insert;
            fm.revalidate(app);
            false
        }
        KeyCode::Char(' ') if plain => {
            if !fm.rules.is_empty() {
                if fm.suspended.get(fm.cursor).is_some() {
                    fm.status_msg = Some("Field unavailable · restore it or press S to replace this rule".into());
                    return false;
                }
                fm.push_undo();
                fm.rules[fm.cursor].enabled = !fm.rules[fm.cursor].enabled;
                fm.revalidate(app);
            }
            false
        }
        KeyCode::Char('p') if plain => {
            paste_filter_rule(fm, false);
            fm.revalidate(app);
            false
        }
        KeyCode::Char('P') if plain => {
            paste_filter_rule(fm, true);
            fm.revalidate(app);
            false
        }
        KeyCode::Char('u') if plain => {
            if let Some(prev) = fm.undo_stack.pop() {
                fm.redo_stack.push(fm.snapshot());
                fm.restore_snapshot(prev);
                fm.revalidate(app);
            }
            false
        }
        KeyCode::Char('r' | 'R') if ctrl => {
            if let Some(next) = fm.redo_stack.pop() {
                fm.undo_stack.push(fm.snapshot());
                fm.restore_snapshot(next);
                fm.revalidate(app);
            }
            false
        }
        KeyCode::Char('U') if plain => {
            if let Some(next) = fm.redo_stack.pop() {
                fm.undo_stack.push(fm.snapshot());
                fm.restore_snapshot(next);
                fm.revalidate(app);
            }
            false
        }
        KeyCode::Char('i') if plain => {
            let was_empty = fm.rules.is_empty();
            fm.ensure_rule_for_insert();
            fm.clamp_cursors();
            fm.edit_mode = FilterEditMode::Insert;
            if !was_empty {
                fm.dirty_in_insert = false;
            }
            false
        }
        KeyCode::Char('I') if plain => {
            let was_empty = fm.rules.is_empty();
            fm.ensure_rule_for_insert();
            fm.text_cursor = 0;
            fm.edit_mode = FilterEditMode::Insert;
            if !was_empty {
                fm.dirty_in_insert = false;
            }
            false
        }
        KeyCode::Char('a') if plain => {
            let was_empty = fm.rules.is_empty();
            fm.ensure_rule_for_insert();
            if let Some(rule) = fm.rules.get(fm.cursor)
                && fm.text_cursor < rule.expr.len()
            {
                fm.text_cursor = next_char_boundary(&rule.expr, fm.text_cursor);
            }
            fm.edit_mode = FilterEditMode::Insert;
            if !was_empty {
                fm.dirty_in_insert = false;
            }
            false
        }
        KeyCode::Char('A') if plain => {
            let was_empty = fm.rules.is_empty();
            fm.ensure_rule_for_insert();
            if let Some(rule) = fm.rules.get(fm.cursor) {
                fm.text_cursor = rule.expr.len();
            }
            fm.edit_mode = FilterEditMode::Insert;
            if !was_empty {
                fm.dirty_in_insert = false;
            }
            false
        }
        KeyCode::Char('o') if plain => {
            fm.push_undo();
            let insert_at = if fm.rules.is_empty() { 0 } else { fm.cursor + 1 };
            fm.suspended.insert_rule(insert_at, None);
            fm.rules.insert(
                insert_at,
                FilterRule {
                    expr: String::new(),
                    enabled: true,
                    is_drilldown: false,
                },
            );
            fm.cursor = insert_at;
            fm.text_cursor = 0;
            fm.edit_mode = FilterEditMode::Insert;
            fm.dirty_in_insert = true;
            fm.revalidate(app);
            false
        }
        KeyCode::Char('O') if plain => {
            fm.push_undo();
            let insert_at = fm.cursor.min(fm.rules.len());
            fm.suspended.insert_rule(insert_at, None);
            fm.rules.insert(
                insert_at,
                FilterRule {
                    expr: String::new(),
                    enabled: true,
                    is_drilldown: false,
                },
            );
            fm.cursor = insert_at;
            fm.text_cursor = 0;
            fm.edit_mode = FilterEditMode::Insert;
            fm.dirty_in_insert = true;
            fm.revalidate(app);
            false
        }
        _ => false,
    }
}

fn handle_filter_insert(app: &mut App, fm: &mut FilterModalState, key: KeyEvent) -> bool {
    let plain = no_ctrl_alt(key);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    fm.status_msg = None;

    if matches!(key.code, KeyCode::Char('s' | 'S')) && ctrl {
        return apply_filter_modal_rules(app, fm);
    }

    if matches!(key.code, KeyCode::Char('o' | 'O')) && ctrl {
        fm.push_undo();
        let insert_at = if fm.rules.is_empty() {
            0
        } else {
            (fm.cursor + 1).min(fm.rules.len())
        };
        fm.suspended.insert_rule(insert_at, None);
        fm.rules.insert(
            insert_at,
            FilterRule {
                expr: String::new(),
                enabled: true,
                is_drilldown: false,
            },
        );
        fm.cursor = insert_at;
        fm.text_cursor = 0;
        fm.autocomplete = None;
        fm.dismissed_cursor = None;
        fm.pending_insert_ctrl_r = false;
        fm.hint_msg = None;
        fm.dirty_in_insert = false;
        fm.revalidate(app);
        sync_live_autocomplete(app, fm, false);
        return false;
    }

    // Esc cancels pending `Ctrl+r` first, then closes any open autocomplete dropdown (recording
    // `dismissed_cursor` so it stays hidden at this position), and finally exits Insert -> Normal.
    if key.code == KeyCode::Esc {
        if fm.pending_insert_ctrl_r {
            fm.pending_insert_ctrl_r = false;
            sync_live_autocomplete(app, fm, false);
            return false;
        }
        if fm.autocomplete.is_some() {
            fm.autocomplete = None;
            fm.dismissed_cursor = Some(fm.text_cursor);
            return false;
        }
        fm.dismissed_cursor = None;
        fm.pending_insert_ctrl_r = false;
        fm.dirty_in_insert = false;
        fm.edit_mode = FilterEditMode::Normal;
        fm.clamp_cursors();
        return false;
    }

    if fm.pending_insert_ctrl_r {
        fm.pending_insert_ctrl_r = false;
        if key.code == KeyCode::Char('w') && (ctrl || plain) {
            if let Some(phys_col) = app.current_phys_col()
                && let Some(col_ref) =
                    format_col_expr_ref(phys_col, &app.table, &app.view().col_order)
            {
                fm.ensure_insert_undo();
                fm.autocomplete = None;
                fm.dismissed_cursor = None;
                let rule = &mut fm.rules[fm.cursor];
                rule.expr.insert_str(fm.text_cursor, &col_ref);
                fm.text_cursor += col_ref.len();
                fm.revalidate(app);
                sync_live_autocomplete(app, fm, false);
            }
            return false;
        }
        if key.code == KeyCode::Char('"') && plain {
            if fm.yank_binding.is_some() {
                fm.status_msg = Some("Field unavailable · choose a field before copying this expression".into());
                return false;
            }
            if let Some(yanked) = fm.yank_buf.as_ref().map(|r| r.expr.clone()) {
                fm.ensure_insert_undo();
                fm.autocomplete = None;
                fm.dismissed_cursor = None;
                let rule = &mut fm.rules[fm.cursor];
                rule.expr.insert_str(fm.text_cursor, &yanked);
                fm.text_cursor += yanked.len();
                fm.revalidate(app);
                sync_live_autocomplete(app, fm, false);
            }
            return false;
        }
    }

    if key.code == KeyCode::Char('r') && ctrl {
        fm.pending_insert_ctrl_r = true;
        fm.autocomplete = None;
        return false;
    }

    if let Some(ref ac) = fm.autocomplete {
        match key.code {
            KeyCode::Enter if ac.ambient && !ac.navigated => {
                return apply_filter_modal_rules(app, fm);
            }
            KeyCode::Tab | KeyCode::Enter if !ac.items.is_empty() => {
                if let Some(ac) = fm.autocomplete.take()
                    && let Some(chosen) = ac.items.get(ac.selected)
                {
                    let display_label = chosen.display_label.clone();
                    let mut insert_text = chosen.insert_text.clone();
                    fm.ensure_insert_undo();
                    fm.dismissed_cursor = None;
                    let rule = &mut fm.rules[fm.cursor];
                    let mut replace_end = clamp_char_boundary(&rule.expr, fm.text_cursor);
                    if matches!(ac.kind, AutocompleteKind::AtFilePath) {
                        let Some((edited, skip)) = ex::at_file_edit(
                            &display_label,
                            &rule.expr[ac.query_start + 1..replace_end],
                            &rule.expr[replace_end..],
                        ) else {
                            return false;
                        };
                        insert_text = edited;
                        replace_end += skip;
                    } else if matches!(
                        ac.kind,
                        AutocompleteKind::CurrentCols
                            | AutocompleteKind::AtFileCol { .. }
                            | AutocompleteKind::AtFileSheet { .. }
                            | AutocompleteKind::ColValues { .. }
                    ) {
                        replace_end += ex::completion_atom_end(
                            &rule.expr[..replace_end],
                            &rule.expr[replace_end..],
                        );
                    }
                    // Avoid producing `""` or `}}` when accepting a quoted literal, `${Col}`, or KV key mid-line.
                    let dedup_trailing_quote = (insert_text.ends_with('"')
                        || matches!(ac.kind, AutocompleteKind::KvKeys { is_value: false, .. }))
                        && rule.expr[replace_end..].starts_with('"');
                    let dedup_trailing_brace =
                        insert_text.ends_with('}') && rule.expr[replace_end..].starts_with('}');
                    if dedup_trailing_quote || dedup_trailing_brace {
                        replace_end += 1;
                    }
                    // Close `has_kv($col, "key", "val")` when accepting the 3rd-argument value.
                    if matches!(ac.kind, AutocompleteKind::KvKeys { is_value: true, .. })
                        && !rule.expr[replace_end..].trim_start().starts_with(')')
                    {
                        insert_text.push(')');
                    }
                    rule.expr
                        .replace_range(ac.query_start..replace_end, &insert_text);
                    fm.text_cursor = ac.query_start + insert_text.len();
                    match ac.kind {
                        AutocompleteKind::AtFilePath => {
                            if display_label.ends_with('/') {
                                fm.autocomplete = Some(AutocompleteState {
                                    query_start: ac.query_start,
                                    kind: AutocompleteKind::AtFilePath,
                                    items: complete_at_file_items(app, &display_label),
                                    selected: 0,
                                    ambient: false,
                                    navigated: false,
                                });
                            } else if insert_text.ends_with(":$") {
                                let ext_ac = open_external_col_autocomplete(
                                    app,
                                    fm.text_cursor.saturating_sub(1),
                                    display_label,
                                    None,
                                    false,
                                    "$",
                                );
                                if !ext_ac.items.is_empty() {
                                    fm.autocomplete = Some(ext_ac);
                                }
                            }
                        }
                        AutocompleteKind::AtFileSheet { path } => {
                            if insert_text.ends_with(":$") {
                                let sheet_raw = insert_text.trim_end_matches(":$");
                                let sheet_quoted = sheet_raw.starts_with('"');
                                let sheet_name = ex::unquote_at_file_prefix(sheet_raw);
                                let ext_ac = open_external_col_autocomplete(
                                    app,
                                    fm.text_cursor.saturating_sub(1),
                                    path,
                                    Some(sheet_name),
                                    sheet_quoted,
                                    "$",
                                );
                                if !ext_ac.items.is_empty() {
                                    fm.autocomplete = Some(ext_ac);
                                }
                            }
                        }
                        AutocompleteKind::Operators
                        | AutocompleteKind::Combinators
                        | AutocompleteKind::KvKeys { is_value: false, .. } => {
                            sync_live_autocomplete(app, fm, false);
                        }
                        AutocompleteKind::Starters => {
                            if insert_text.ends_with('$') || insert_text.ends_with(' ') {
                                sync_live_autocomplete(app, fm, false);
                            }
                        }
                        AutocompleteKind::CurrentCols
                        | AutocompleteKind::AtFileCol { .. }
                        | AutocompleteKind::ColValues { .. }
                        | AutocompleteKind::KvKeys { is_value: true, .. } => {}
                    }
                    fm.revalidate(app);
                }
                return false;
            }
            KeyCode::Down => {
                step_autocomplete(fm, true);
                return false;
            }
            KeyCode::Char('n') if ctrl => {
                step_autocomplete(fm, true);
                return false;
            }
            KeyCode::BackTab | KeyCode::Up => {
                step_autocomplete(fm, false);
                return false;
            }
            KeyCode::Char('p') if ctrl => {
                step_autocomplete(fm, false);
                return false;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Enter => {
            return apply_filter_modal_rules(app, fm);
        }
        KeyCode::Tab if plain => {
            // Open the same candidates shown by the drawer.
            sync_live_autocomplete(app, fm, true);
        }
        KeyCode::Backspace if alt => {
            delete_prev_word_in_insert(app, fm);
        }
        KeyCode::Backspace => {
            delete_prev_char_in_insert(app, fm);
        }
        KeyCode::Char('h' | 'H') if ctrl => {
            delete_prev_char_in_insert(app, fm);
        }
        KeyCode::Delete => {
            delete_next_char_in_insert(app, fm);
        }
        KeyCode::Char('d' | 'D') if ctrl => {
            delete_next_char_in_insert(app, fm);
        }
        KeyCode::Left if alt || ctrl => {
            fm.dismissed_cursor = None;
            fm.text_cursor = prev_word_start(&fm.rules[fm.cursor].expr, fm.text_cursor);
            sync_live_autocomplete(app, fm, false);
        }
        KeyCode::Right if alt || ctrl => {
            fm.dismissed_cursor = None;
            fm.text_cursor = next_word_start(&fm.rules[fm.cursor].expr, fm.text_cursor);
            sync_live_autocomplete(app, fm, false);
        }
        KeyCode::Char('b' | 'B') if alt => {
            fm.dismissed_cursor = None;
            fm.text_cursor = prev_word_start(&fm.rules[fm.cursor].expr, fm.text_cursor);
            sync_live_autocomplete(app, fm, false);
        }
        KeyCode::Char('f' | 'F') if alt => {
            fm.dismissed_cursor = None;
            fm.text_cursor = next_word_start(&fm.rules[fm.cursor].expr, fm.text_cursor);
            sync_live_autocomplete(app, fm, false);
        }
        KeyCode::Left => {
            fm.dismissed_cursor = None;
            fm.text_cursor = prev_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
            sync_live_autocomplete(app, fm, false);
        }
        KeyCode::Right => {
            fm.dismissed_cursor = None;
            fm.text_cursor = next_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
            sync_live_autocomplete(app, fm, false);
        }
        KeyCode::Up if plain => {
            fm.autocomplete = None;
            fm.dismissed_cursor = None;
            if fm.cursor > 0 {
                fm.cursor -= 1;
                fm.text_cursor = fm.rules[fm.cursor].expr.len();
                fm.dirty_in_insert = false;
                sync_live_autocomplete(app, fm, false);
            }
        }
        KeyCode::Down if plain => {
            fm.autocomplete = None;
            fm.dismissed_cursor = None;
            if fm.cursor + 1 < fm.rules.len() {
                fm.cursor += 1;
                fm.text_cursor = fm.rules[fm.cursor].expr.len();
                fm.dirty_in_insert = false;
                sync_live_autocomplete(app, fm, false);
            } else if fm
                .rules
                .get(fm.cursor)
                .is_some_and(|r| !r.expr.trim().is_empty())
            {
                fm.push_undo();
                let insert_at = fm.rules.len();
                fm.suspended.insert_rule(insert_at, None);
                fm.rules.insert(
                    insert_at,
                    FilterRule {
                        expr: String::new(),
                        enabled: true,
                        is_drilldown: false,
                    },
                );
                fm.cursor = insert_at;
                fm.text_cursor = 0;
                fm.dirty_in_insert = true;
                fm.revalidate(app);
                sync_live_autocomplete(app, fm, false);
            }
        }
        KeyCode::Home => {
            fm.dismissed_cursor = None;
            fm.text_cursor = 0;
            sync_live_autocomplete(app, fm, false);
        }
        KeyCode::End => {
            fm.dismissed_cursor = None;
            fm.text_cursor = fm.rules[fm.cursor].expr.len();
            sync_live_autocomplete(app, fm, false);
        }
        KeyCode::Char('a' | 'A') if ctrl => {
            fm.dismissed_cursor = None;
            fm.text_cursor = 0;
            sync_live_autocomplete(app, fm, false);
        }
        KeyCode::Char('e' | 'E') if ctrl => {
            fm.dismissed_cursor = None;
            fm.text_cursor = fm.rules[fm.cursor].expr.len();
            sync_live_autocomplete(app, fm, false);
        }
        KeyCode::Char('w' | 'W') if ctrl => {
            delete_prev_word_in_insert(app, fm);
        }
        KeyCode::Char('u' | 'U') if ctrl => {
            if fm.text_cursor > 0 {
                fm.ensure_insert_undo();
                fm.dismissed_cursor = None;
                let rule = &mut fm.rules[fm.cursor];
                let end = clamp_char_boundary(&rule.expr, fm.text_cursor);
                rule.expr.drain(..end);
                fm.text_cursor = 0;
                fm.revalidate(app);
                sync_live_autocomplete(app, fm, false);
            }
        }
        KeyCode::Char('k' | 'K') if ctrl => {
            let len = fm.rules[fm.cursor].expr.len();
            let pos = clamp_char_boundary(&fm.rules[fm.cursor].expr, fm.text_cursor);
            if pos < len {
                fm.ensure_insert_undo();
                fm.dismissed_cursor = None;
                fm.rules[fm.cursor].expr.truncate(pos);
                fm.revalidate(app);
                sync_live_autocomplete(app, fm, false);
            }
        }
        KeyCode::Char(c) if plain => {
            fm.ensure_insert_undo();
            fm.dismissed_cursor = None;
            let rule = &mut fm.rules[fm.cursor];
            rule.expr.insert(fm.text_cursor, c);
            fm.text_cursor += c.len_utf8();
            fm.revalidate(app);
            sync_live_autocomplete(app, fm, false);
        }
        _ => {}
    }
    false
}

fn delete_prev_char_in_insert(app: &mut App, fm: &mut FilterModalState) {
    if fm.text_cursor > 0 {
        fm.ensure_insert_undo();
        fm.dismissed_cursor = None;
        let rule = &mut fm.rules[fm.cursor];
        let prev = prev_char_boundary(&rule.expr, fm.text_cursor);
        rule.expr.drain(prev..fm.text_cursor);
        fm.text_cursor = prev;
        fm.revalidate(app);
        sync_live_autocomplete(app, fm, false);
    }
}

fn delete_next_char_in_insert(app: &mut App, fm: &mut FilterModalState) {
    let len = fm.rules[fm.cursor].expr.len();
    if fm.text_cursor < len {
        fm.ensure_insert_undo();
        fm.dismissed_cursor = None;
        let rule = &mut fm.rules[fm.cursor];
        let next = next_char_boundary(&rule.expr, fm.text_cursor);
        rule.expr.drain(fm.text_cursor..next);
        fm.revalidate(app);
        sync_live_autocomplete(app, fm, false);
    }
}

fn delete_prev_word_in_insert(app: &mut App, fm: &mut FilterModalState) {
    if fm.text_cursor > 0 {
        fm.ensure_insert_undo();
        fm.dismissed_cursor = None;
        let rule = &mut fm.rules[fm.cursor];
        let end = clamp_char_boundary(&rule.expr, fm.text_cursor);
        let start = prev_word_start(&rule.expr, end);
        if start < end {
            rule.expr.drain(start..end);
            fm.text_cursor = start;
        }
        fm.revalidate(app);
        sync_live_autocomplete(app, fm, false);
    }
}

/// Returns the byte offset of an unclosed opening `"` in `s` (by tracking unescaped quote parity),
/// or `None` if all double-quoted strings in `s` are closed.
fn find_unclosed_double_quote(s: &str) -> Option<usize> {
    let mut open_pos: Option<usize> = None;
    let mut escaped = false;
    for (i, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && open_pos.is_some() {
            escaped = true;
            continue;
        }
        if ch == '"' {
            open_pos = if open_pos.is_some() { None } else { Some(i) };
        }
    }
    open_pos
}

pub(crate) fn find_active_dollar_token(expr: &str, cursor_end: usize) -> Option<usize> {
    let prefix = &expr[..cursor_end];
    // Allow spaces inside an unclosed `${Col Name` reference (unless preceded by `:` from `@file:`,
    // or inside a double-quoted string literal).
    if let Some(brace_pos) = prefix.rfind("${")
        && !prefix[brace_pos + 2..].contains(['}', '"', '\n', '\r'])
        && (brace_pos == 0 || prefix.as_bytes()[brace_pos - 1] != b':')
        && find_unclosed_double_quote(&prefix[..brace_pos]).is_none()
    {
        return Some(brace_pos);
    }
    let mut dollar_pos = None;
    for (idx, ch) in prefix.char_indices().rev() {
        if ch == '$' {
            if idx == 0 || prefix.as_bytes()[idx - 1] != b':' {
                dollar_pos = Some(idx);
            }
            break;
        }
        if ch == '{' {
            if idx > 0
                && prefix.as_bytes()[idx - 1] == b'$'
                && (idx < 2 || prefix.as_bytes()[idx - 2] != b':')
            {
                dollar_pos = Some(idx - 1);
            }
            break;
        }
        if !(ch.is_alphanumeric() || matches!(ch, '_' | '-' | '.')) {
            break;
        }
    }
    dollar_pos
}

/// Resolves a `$col` / `${Col Name}` / `$"Col Name"` / `$1` / `$NF` token at the end of `s` to a
/// physical column index (excluding `$0`).
fn resolve_trailing_col_token(
    s: &str,
    table: &DataTable,
    col_order: &[usize],
) -> Option<usize> {
    let trimmed = s.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    // `${Col Name}`
    if trimmed.ends_with('}')
        && let Some(open) = trimmed.rfind("${")
        && open + 2 < trimmed.len()
        && !trimmed[open + 2..trimmed.len() - 1].contains('}')
    {
        let name = &trimmed[open + 2..trimmed.len() - 1];
        return table.resolve_col_by_name(name, col_order);
    }
    // `$"Col Name"`
    if trimmed.ends_with('"')
        && let Some(open) = trimmed.rfind("$\"")
        && open + 2 < trimmed.len()
        && !trimmed[open + 2..trimmed.len() - 1].contains('"')
    {
        let name = &trimmed[open + 2..trimmed.len() - 1];
        return table.resolve_col_by_name(name, col_order);
    }
    let tok = trimmed
        .rsplit(char::is_whitespace)
        .next()
        .unwrap_or("")
        .trim_start_matches(['(', '!']);
    let body = tok.strip_prefix('$')?;
    if body.is_empty() || body == "0" {
        return None;
    }
    if body == "NF" {
        return col_order.last().copied();
    }
    if body.bytes().all(|b| b.is_ascii_digit()) {
        let idx = body.parse::<usize>().ok()?;
        return (idx >= 1 && idx <= col_order.len()).then(|| col_order[idx - 1]);
    }
    table.resolve_col_by_name(body, col_order)
}

/// If `s` ends with a standalone `$col` / `${Col Name}` / `$"Col Name"` token, returns the slice
/// strictly preceding that column token (trimmed on the right).
fn strip_trailing_col_token(s: &str) -> Option<&str> {
    let trimmed = s.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.ends_with('}')
        && let Some(open) = trimmed.rfind("${")
        && !trimmed[open + 2..trimmed.len() - 1].contains('}')
        && (open == 0 || trimmed.as_bytes()[open - 1] != b':')
    {
        return Some(trimmed[..open].trim_end());
    }
    if trimmed.ends_with('"')
        && let Some(open) = trimmed.rfind("$\"")
        && open + 2 < trimmed.len()
        && !trimmed[open + 2..trimmed.len() - 1].contains('"')
        && (open == 0 || trimmed.as_bytes()[open - 1] != b':')
    {
        return Some(trimmed[..open].trim_end());
    }
    let tok_start = trimmed
        .rfind(char::is_whitespace)
        .map_or(0, |ws| ws + trimmed[ws..].chars().next().map_or(1, char::len_utf8));
    let raw_tok = &trimmed[tok_start..];
    let prev_tok = raw_tok.trim_start_matches(['(', '!']);
    if prev_tok.starts_with('$') && prev_tok.len() > 1 {
        let prefix_len = raw_tok.len() - prev_tok.len();
        return Some(trimmed[..tok_start + prefix_len].trim_end());
    }
    None
}

fn ends_with_lhs_col_token(s: &str) -> bool {
    let Some(before_col) = strip_trailing_col_token(s) else {
        return false;
    };
    if before_col.is_empty() {
        return true;
    }
    let prev_word = before_col.rsplit(char::is_whitespace).next().unwrap_or("");
    // If preceded by a binary comparison operator, this `$col` is already an RHS operand, not an LHS!
    !matches!(
        prev_word.to_ascii_lowercase().as_str(),
        "==" | "!=" | ">" | ">=" | "<" | "<=" | "contains" | "in" | "~" | "=~" | "!~"
    )
}

/// Detects if cursor at `cursor_end` is positioned right after an LHS `$col ` (or `$col not `)
/// reference, ready for a comparison operator, returning `(query_start, op_query_slice)`.
pub(crate) fn detect_filter_operator_context(expr: &str, cursor_end: usize) -> Option<(usize, &str)> {
    let before = &expr[..cursor_end];
    if before.trim().is_empty() {
        return None;
    }
    let (prev_part, query_start, op_query) = if before.ends_with(char::is_whitespace) {
        (before.trim_end(), cursor_end, "")
    } else {
        let ws = before.rfind(char::is_whitespace)?;
        let q_start = ws + before[ws..].chars().next().map_or(1, char::len_utf8);
        (before[..ws].trim_end(), q_start, &before[q_start..])
    };
    if ends_with_lhs_col_token(prev_part) {
        return Some((query_start, op_query));
    }
    // Support multi-word `$col not ` / `$col not in` / `$col not con`
    let last_word_start = prev_part
        .rfind(char::is_whitespace)
        .map_or(0, |ws| ws + prev_part[ws..].chars().next().map_or(1, char::len_utf8));
    let last_word = &prev_part[last_word_start..];
    if last_word.eq_ignore_ascii_case("not") && ends_with_lhs_col_token(&prev_part[..last_word_start]) {
        return Some((last_word_start, &before[last_word_start..]));
    }
    None
}

/// Like [`detect_filter_operator_context`], but also verifies that the trailing LHS column
/// reference actually resolves in `table` (or is `$0` whole-row), so typos like `$wrongcol `
/// immediately surface the unknown-column error instead of an operator suggestion.
pub(crate) fn detect_valid_filter_operator_context<'a>(
    expr: &'a str,
    cursor_end: usize,
    table: &DataTable,
    col_order: &[usize],
) -> Option<(usize, &'a str)> {
    let (op_start, op_query) = detect_filter_operator_context(expr, cursor_end)?;
    let lhs_part = expr[..op_start].trim_end();
    let is_whole_row = lhs_part
        .rsplit(char::is_whitespace)
        .next()
        .is_some_and(|w| w.trim_start_matches(['(', '!']) == "$0");
    if is_whole_row || resolve_trailing_col_token(lhs_part, table, col_order).is_some() {
        Some((op_start, op_query))
    } else {
        None
    }
}

/// Context for RHS value autocomplete after `$col == `, `$col != `, `$col contains `, `$col in (`, etc.
pub(crate) struct FilterRhsValueContext<'a> {
    pub phys_col: usize,
    pub replace_start: usize,
    pub query: &'a str,
    pub is_equality: bool,
    pub is_in_list: bool,
}

/// Detects when cursor at `cursor_end` is typing a right-hand-side value for `$col ==`, `!=`,
/// `contains`, `not contains`, `in (`, or `not in (`.
pub(crate) fn detect_filter_rhs_value_context<'a>(
    expr: &'a str,
    cursor_end: usize,
    table: &DataTable,
    col_order: &[usize],
) -> Option<FilterRhsValueContext<'a>> {
    let before = &expr[..cursor_end];
    // 1. Inside `$col in (a, b` or `$col not in (a, b`
    if let Some(lparen) = before.rfind('(')
        && !before[lparen + 1..].contains(')')
    {
        let before_paren = before[..lparen].trim_end();
        let col_part = before_paren
            .strip_suffix("not in")
            .or_else(|| before_paren.strip_suffix("in"))
            .filter(|p| p.ends_with(char::is_whitespace))?;
        let phys_col = resolve_trailing_col_token(col_part, table, col_order)?;
        let inside = &before[lparen + 1..];
        let seg_rel = inside.rfind(',').map_or(0, |c| c + 1);
        let seg_raw = &inside[seg_rel..];
        let ws_skip = seg_raw.len() - seg_raw.trim_start().len();
        let replace_start = lparen + 1 + seg_rel + ws_skip;
        let tok = &before[replace_start..];
        // Don't pop while closing quote is already finished
        if tok.len() >= 2 && tok.starts_with('"') && tok.ends_with('"') {
            return None;
        }
        let query = tok.strip_prefix('"').unwrap_or(tok);
        return Some(FilterRhsValueContext {
            phys_col,
            replace_start,
            query,
            is_equality: true,
            is_in_list: true,
        });
    }

    // 2. Binary `$col == val`, `$col != val`, `$col contains val`, `$col not contains val`
    // Use unescaped quote parity to detect genuinely unclosed opening `"` (never hijacking a
    // closed literal ending with a space like `$a == "foo " && $b == `).
    let (lhs_op_part, replace_start, tok) = if let Some(qpos) = find_unclosed_double_quote(before)
        && (qpos == 0 || before.as_bytes()[qpos - 1].is_ascii_whitespace())
    {
        (before[..qpos].trim_end(), qpos, &before[qpos..])
    } else if before.ends_with(char::is_whitespace) {
        (before.trim_end(), cursor_end, "")
    } else {
        let ws = before.rfind(char::is_whitespace)?;
        let start = ws + before[ws..].chars().next().map_or(1, char::len_utf8);
        (before[..ws].trim_end(), start, &before[start..])
    };
    if tok.starts_with('@') || tok.starts_with('$') {
        return None;
    }
    if tok.len() >= 2 && tok.starts_with('"') && tok.ends_with('"') {
        return None;
    }
    let (col_part, is_equality) = if let Some(p) = lhs_op_part.strip_suffix("==") {
        (p, true)
    } else if let Some(p) = lhs_op_part.strip_suffix("!=") {
        (p, true)
    } else if let Some(p) = lhs_op_part.strip_suffix("not contains")
        && p.ends_with(char::is_whitespace)
    {
        (p, false)
    } else if let Some(p) = lhs_op_part.strip_suffix("contains")
        && p.ends_with(char::is_whitespace)
    {
        (p, false)
    } else {
        return None;
    };
    let phys_col = resolve_trailing_col_token(col_part, table, col_order)?;
    let query = tok.strip_prefix('"').unwrap_or(tok);
    Some(FilterRhsValueContext {
        phys_col,
        replace_start,
        query,
        is_equality,
        is_in_list: false,
    })
}

/// Context inside `has_kv($col, <key>, <val>)` for live KV key / value autocomplete.
pub(crate) struct FilterHasKvContext<'a> {
    pub phys_col: usize,
    pub replace_start: usize,
    pub query: &'a str,
    /// `None` = completing 2nd arg (KV key); `Some(key)` = completing 3rd arg (KV value).
    pub selected_key: Option<String>,
}

pub(crate) fn detect_filter_has_kv_context<'a>(
    expr: &'a str,
    cursor_end: usize,
    table: &DataTable,
    col_order: &[usize],
) -> Option<FilterHasKvContext<'a>> {
    let before = &expr[..cursor_end];
    let call_start = before.rfind("has_kv(")?;
    let args_str = &before[call_start + "has_kv(".len()..];
    if args_str.contains(')') {
        return None;
    }
    let commas: Vec<usize> = args_str.match_indices(',').map(|(i, _)| i).collect();
    if commas.is_empty() {
        return None;
    }
    let col_part = args_str[..commas[0]].trim();
    let phys_col = resolve_trailing_col_token(col_part, table, col_order)?;
    if commas.len() == 1 {
        let raw_arg = &args_str[commas[0] + 1..];
        let ws = raw_arg.len() - raw_arg.trim_start().len();
        let replace_start = call_start + "has_kv(".len() + commas[0] + 1 + ws;
        let tok = &before[replace_start..];
        let query = tok.strip_prefix('"').unwrap_or(tok);
        Some(FilterHasKvContext {
            phys_col,
            replace_start,
            query,
            selected_key: None,
        })
    } else {
        let key_raw = args_str[commas[0] + 1..commas[1]].trim();
        let key = key_raw
            .trim_matches('"')
            .trim_matches('\'')
            .to_string();
        let raw_arg = &args_str[commas[1] + 1..];
        let ws = raw_arg.len() - raw_arg.trim_start().len();
        let replace_start = call_start + "has_kv(".len() + commas[1] + 1 + ws;
        let tok = &before[replace_start..];
        let query = tok.strip_prefix('"').unwrap_or(tok);
        Some(FilterHasKvContext {
            phys_col,
            replace_start,
            query,
            selected_key: Some(key),
        })
    }
}

/// Detects when cursor is after a completed valid filter expression + space (or partial `&&`/`||`/`and`/`or`)
/// and returns `(replace_start, query_slice)` for logical combinator completion.
pub(crate) fn detect_filter_combinator_context<'a>(
    expr: &'a str,
    cursor_end: usize,
    table: &DataTable,
    col_order: &[usize],
) -> Option<(usize, &'a str)> {
    let before = &expr[..cursor_end];
    if before.trim().is_empty() {
        return None;
    }
    let (lhs, replace_start, query) = if before.ends_with(char::is_whitespace) {
        (before.trim_end(), cursor_end, "")
    } else {
        let ws = before.rfind(char::is_whitespace)?;
        let start = ws + before[ws..].chars().next().map_or(1, char::len_utf8);
        let q = &before[start..];
        let q_lower = q.to_lowercase();
        if !matches!(q_lower.as_str(), "&" | "&&" | "|" | "||" | "a" | "an" | "and" | "o" | "or") {
            return None;
        }
        (before[..ws].trim_end(), start, q)
    };
    if lhs.is_empty() {
        return None;
    }
    validate_syntax(lhs, table, col_order).ok()?;
    Some((replace_start, query))
}

pub(crate) enum AtContext {
    Path {
        at_pos: usize,
        raw_prefix: String,
    },
    Sheet {
        sheet_start: usize,
        path: String,
        raw_prefix: String,
    },
    Col {
        col_start: usize,
        path: String,
        sheet: Option<String>,
        sheet_quoted: bool,
        raw_prefix: String,
    },
}

fn is_at_bare_stop_byte(b: u8) -> bool {
    b.is_ascii_whitespace()
        || matches!(
            b,
            b'(' | b')'
                | b','
                | b';'
                | b'='
                | b'<'
                | b'>'
                | b'!'
                | b'~'
                | b'&'
                | b'|'
                | b'{'
                | b'}'
                | b'"'
                | b'\''
        )
}

pub(super) fn scan_quoted_end(bytes: &[u8], open_pos: usize) -> Option<usize> {
    let q = bytes[open_pos];
    let mut i = open_pos + 1;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        if bytes[i] == q {
            return Some(i);
        }
        i += 1;
    }
    None
}

/// Inspects whether `cursor_end` inside `expr` currently lies within an `@file` path,
/// `@file#sheet` selector, or `@file:$col` selector.
pub(crate) fn inspect_at_context(expr: &str, cursor_end: usize) -> Option<AtContext> {
    let prefix = &expr[..cursor_end];
    let bytes = prefix.as_bytes();
    let len = bytes.len();
    let mut i = 0usize;

    while i < len {
        // Skip normal string literals outside `@...`
        if matches!(bytes[i], b'"' | b'\'') {
            let end_q = scan_quoted_end(bytes, i)?;
            i = end_q + 1;
            continue;
        }
        if bytes[i] == b'/' && prefix[..i].trim_end().ends_with('~') {
            i = scan_quoted_end(bytes, i)? + 1;
            continue;
        }
        // Skip `${...}` braced column references so headers containing `@` (e.g. `${type@attributes}`)
        // never falsely trigger `@file` path completion!
        if bytes[i] == b'$' && i + 1 < len && bytes[i + 1] == b'{' {
            let mut j = i + 2;
            let mut closed = None;
            while j < len {
                if bytes[j] == b'\\' && j + 1 < len {
                    j += 2;
                    continue;
                }
                if bytes[j] == b'}' {
                    closed = Some(j);
                    break;
                }
                j += 1;
            }
            let end_b = closed?;
            i = end_b + 1;
            continue;
        }
        if bytes[i] != b'@' {
            i += 1;
            continue;
        }

        let at_pos = i;
        let mut pos = at_pos + 1;
        if pos == len {
            return Some(AtContext::Path {
                at_pos,
                raw_prefix: String::new(),
            });
        }

        // 1. Parse path segment
        let path: String;
        let mut sheet: Option<String> = None;
        let mut sheet_quoted = false;

        if matches!(bytes[pos], b'"' | b'\'') {
            match scan_quoted_end(bytes, pos) {
                None => {
                    return Some(AtContext::Path {
                        at_pos,
                        raw_prefix: prefix[pos..len].to_string(),
                    });
                }
                Some(end_q) => {
                    path = ex::unquote_at_file_prefix(&prefix[pos..=end_q]);
                    pos = end_q + 1;
                }
            }
        } else {
            let p_start = pos;
            let mut colon_pos: Option<usize> = None;
            let mut excel_hash_pos: Option<usize> = None;
            while pos < len && !is_at_bare_stop_byte(bytes[pos]) && bytes[pos] != b'$' {
                if bytes[pos] == b':' {
                    let is_win_drive = pos == p_start + 1
                        && matches!(bytes.get(pos + 1), Some(b'/' | b'\\'));
                    if !is_win_drive {
                        colon_pos = Some(pos);
                        break;
                    }
                } else if bytes[pos] == b'#'
                    && excel_hash_pos.is_none()
                    && crate::excel::is_excel_path(std::path::Path::new(&prefix[p_start..pos]))
                {
                    excel_hash_pos = Some(pos);
                    break;
                }
                pos += 1;
            }
            if let Some(hp) = excel_hash_pos {
                path = prefix[p_start..hp].to_string();
                pos = hp;
            } else if let Some(cp) = colon_pos {
                path = prefix[p_start..cp].to_string();
                pos = cp;
            } else if pos == len {
                return Some(AtContext::Path {
                    at_pos,
                    raw_prefix: prefix[p_start..len].to_string(),
                });
            } else {
                // Hit delimiter or whitespace before `len` without `:` / `#`: token ended.
                i = pos;
                continue;
            }
        }

        if pos == len {
            // Right after closing quote of `@"..."` — still let path/next token settle
            return None;
        }

        // 2. Optional `#sheet` segment (Excel)
        if bytes[pos] == b'#' {
            let sheet_start = pos + 1;
            if sheet_start == len {
                return Some(AtContext::Sheet {
                    sheet_start,
                    path,
                    raw_prefix: String::new(),
                });
            }
            if matches!(bytes[sheet_start], b'"' | b'\'') {
                match scan_quoted_end(bytes, sheet_start) {
                    None => {
                        return Some(AtContext::Sheet {
                            sheet_start,
                            path,
                            raw_prefix: prefix[sheet_start..len].to_string(),
                        });
                    }
                    Some(end_q) => {
                        sheet = Some(ex::unquote_at_file_prefix(&prefix[sheet_start..=end_q]));
                        sheet_quoted = true;
                        pos = end_q + 1;
                    }
                }
            } else {
                let mut sp = sheet_start;
                while sp < len && !is_at_bare_stop_byte(bytes[sp]) && bytes[sp] != b':' {
                    sp += 1;
                }
                if sp == len {
                    return Some(AtContext::Sheet {
                        sheet_start,
                        path,
                        raw_prefix: prefix[sheet_start..len].to_string(),
                    });
                }
                if bytes[sp] == b':' {
                    sheet = Some(prefix[sheet_start..sp].to_string());
                    pos = sp;
                } else {
                    i = sp;
                    continue;
                }
            }
        }

        if pos >= len {
            return None;
        }

        // 3. `:col` segment
        if bytes[pos] == b':' {
            let col_start = pos + 1;
            if col_start == len {
                return Some(AtContext::Col {
                    col_start,
                    path,
                    sheet,
                    sheet_quoted,
                    raw_prefix: String::new(),
                });
            }
            if bytes[col_start] == b'$' && bytes.get(col_start + 1) == Some(&b'{') {
                // Braced external column name: `@file:${Col Name}`
                let mut cp = col_start + 2;
                let mut closed = false;
                while cp < len {
                    if bytes[cp] == b'\\' && cp + 1 < len {
                        cp += 2;
                        continue;
                    }
                    if bytes[cp] == b'}' {
                        closed = true;
                        cp += 1;
                        break;
                    }
                    cp += 1;
                }
                if !closed {
                    return Some(AtContext::Col {
                        col_start,
                        path,
                        sheet,
                        sheet_quoted,
                        raw_prefix: prefix[col_start..len].to_string(),
                    });
                }
                i = cp;
                continue;
            } else if bytes[col_start] == b'$'
                && matches!(bytes.get(col_start + 1), Some(b'"' | b'\''))
            {
                match scan_quoted_end(bytes, col_start + 1) {
                    None => {
                        return Some(AtContext::Col {
                            col_start,
                            path,
                            sheet,
                            sheet_quoted,
                            raw_prefix: prefix[col_start..len].to_string(),
                        });
                    }
                    Some(end_q) => {
                        i = end_q + 1;
                        continue;
                    }
                }
            } else {
                let mut cp = col_start;
                while cp < len && !is_at_bare_stop_byte(bytes[cp]) {
                    cp += 1;
                }
                if cp == len {
                    return Some(AtContext::Col {
                        col_start,
                        path,
                        sheet,
                        sheet_quoted,
                        raw_prefix: prefix[col_start..len].to_string(),
                    });
                }
                i = cp;
                continue;
            }
        }

        i = pos;
    }
    None
}

fn paste_filter_rule(fm: &mut FilterModalState, before: bool) {
    let Some(yanked) = fm.yank_buf.clone() else {
        return;
    };
    fm.push_undo();
    let insert_at = if before {
        fm.cursor.min(fm.rules.len())
    } else if fm.rules.is_empty() {
        0
    } else {
        fm.cursor + 1
    };
    fm.suspended.insert_rule(insert_at, fm.yank_binding.clone());
    fm.rules.insert(insert_at, yanked);
    fm.cursor = insert_at;
    fm.clamp_cursors();
}

fn step_autocomplete(fm: &mut FilterModalState, forward: bool) {
    let Some(ref mut ac) = fm.autocomplete else {
        return;
    };
    if ac.items.is_empty() {
        return;
    }
    ac.navigated = true;
    ac.selected = if forward {
        (ac.selected + 1) % ac.items.len()
    } else if ac.selected == 0 {
        ac.items.len() - 1
    } else {
        ac.selected - 1
    };
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ExprCharClass {
    Space,
    Word,
    Punct,
}

fn expr_char_class(ch: char) -> ExprCharClass {
    if ch.is_whitespace() {
        ExprCharClass::Space
    } else if ch.is_alphanumeric() || ch == '_' || ch == '$' {
        ExprCharClass::Word
    } else {
        ExprCharClass::Punct
    }
}

pub(crate) fn clamp_char_boundary(s: &str, idx: usize) -> usize {
    let mut i = idx.min(s.len());
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_word_start(s: &str, start: usize) -> usize {
    let pos = clamp_char_boundary(s, start);
    if pos >= s.len() {
        return s.len();
    }
    let mut iter = s[pos..].char_indices().peekable();
    let Some((_, first)) = iter.next() else {
        return s.len();
    };
    let cls = expr_char_class(first);
    if cls != ExprCharClass::Space {
        while let Some(&(_, ch)) = iter.peek() {
            if expr_char_class(ch) != cls {
                break;
            }
            iter.next();
        }
    }
    while let Some(&(_, ch)) = iter.peek() {
        if expr_char_class(ch) != ExprCharClass::Space {
            break;
        }
        iter.next();
    }
    iter.peek().map_or(s.len(), |&(rel, _)| pos + rel)
}

fn next_word_end_char(s: &str, start: usize) -> usize {
    if s.is_empty() {
        return 0;
    }
    let pos = clamp_char_boundary(s, start);
    let next_pos = next_char_boundary(s, pos);
    if next_pos >= s.len() {
        return prev_char_boundary(s, s.len());
    }
    let mut iter = s[next_pos..].char_indices().peekable();
    while let Some(&(_, ch)) = iter.peek() {
        if expr_char_class(ch) != ExprCharClass::Space {
            break;
        }
        iter.next();
    }
    let Some((first_rel, first_ch)) = iter.next() else {
        return prev_char_boundary(s, s.len());
    };
    let cls = expr_char_class(first_ch);
    let mut last_rel = first_rel;
    for (rel, ch) in iter {
        if expr_char_class(ch) != cls {
            break;
        }
        last_rel = rel;
    }
    next_pos + last_rel
}

fn prev_word_start(s: &str, start: usize) -> usize {
    let pos = clamp_char_boundary(s, start);
    if pos == 0 {
        return 0;
    }
    let mut rev = s[..pos].char_indices().rev().peekable();
    while let Some(&(_, ch)) = rev.peek() {
        if expr_char_class(ch) != ExprCharClass::Space {
            break;
        }
        rev.next();
    }
    let Some((mut word_start, first_ch)) = rev.next() else {
        return 0;
    };
    let cls = expr_char_class(first_ch);
    for (idx, ch) in rev {
        if expr_char_class(ch) != cls {
            break;
        }
        word_start = idx;
    }
    word_start
}

fn word_change_end(s: &str, start: usize) -> usize {
    let pos = clamp_char_boundary(s, start);
    if pos >= s.len() {
        return s.len();
    }
    let mut iter = s[pos..].char_indices().peekable();
    let Some((_, first)) = iter.next() else {
        return s.len();
    };
    let cls = expr_char_class(first);
    while let Some(&(_, ch)) = iter.peek() {
        if expr_char_class(ch) != cls {
            break;
        }
        iter.next();
    }
    iter.peek().map_or(s.len(), |&(rel, _)| pos + rel)
}

// ---------------------------------------------------------------------------
// CutModalState (`C` / `:cut`)
// ---------------------------------------------------------------------------

/// Interaction focus pane inside [`CutModalState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CutModalMode {
    /// Top `[INPUT]` pane: fuzzy filter + Chips editor (default focus on `C`).
    #[default]
    ChipPicker,
    /// Bottom `[LIST / REORDER]` pane: `[x]`/`[ ]` toggle, multi-select (`V`/`Shift+↑↓`), and reorder (`1`/`$`/`m`).
    Checklist,
}

/// Active Grab-and-Move (`m`) state inside the Bottom `[LIST / REORDER]` pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutMoveState {
    pub range: (usize, usize),
    pub pre_move_items: Vec<CutColumnItem>,
    pub pre_move_cut_register: Vec<CutColumnItem>,
    pub pre_move_cursor: usize,
    pub pre_move_chips: Vec<usize>,
    pub pre_move_chip_cursor: usize,
    pub pre_move_checklist_dirty: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct CutUndoSnapshot {
    from_mode: CutModalMode,
    items: Vec<CutColumnItem>,
    cut_register: Vec<CutColumnItem>,
    chips: Vec<usize>,
    chip_cursor: usize,
    candidate: Option<usize>,
    cursor: usize,
    checklist_dirty: bool,
}

/// Returns `true` when `trimmed` looks like an explicit cut specification (`-f`, `-v`,
/// `--complement`, comma list, `-N`, numeric range `N-M` / `N-`, or `-colname` when no actual
/// column name starts with `trimmed` such as GWAS `-log10p`).
pub(crate) fn looks_like_explicit_cut_spec_for_items(
    trimmed: &str,
    items: &[CutColumnItem],
) -> bool {
    if trimmed.is_empty() {
        return false;
    }
    let (f_prefix, _, _) = ex::split_cut_flags_prefix(trimmed);
    if !f_prefix.is_empty()
        || trimmed.contains(',')
        || (trimmed.starts_with('-')
            && trimmed.as_bytes().get(1).is_some_and(u8::is_ascii_digit))
    {
        return true;
    }
    // Numeric range like `1-5` or `2-` (digits, '-', optional digits).
    if let Some((lhs, rhs)) = trimmed.split_once('-')
        && !lhs.is_empty()
        && lhs.bytes().all(|b| b.is_ascii_digit())
        && rhs.bytes().all(|b| b.is_ascii_digit())
    {
        return true;
    }
    if trimmed.starts_with('-') {
        let q_lower = trimmed.to_lowercase();
        let matches_dash_col = items
            .iter()
            .any(|it| it.name.to_lowercase().starts_with(&q_lower));
        return !matches_dash_col;
    }
    false
}

/// A column entry inside [`CutModalState`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CutColumnItem {
    pub phys_col: usize,
    pub visible: bool,
    pub orig_idx_1based: usize,
    pub name: String,
    pub unpack_source: Option<String>,
    pub sample_preview: String,
}

/// Pure-Vim column selection and reorder modal state (`C` / `:cut`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CutModalState {
    pub mode: CutModalMode,
    pub chips: Vec<usize>,
    pub chip_cursor: usize,
    pub chip_query: String,
    /// Tab has selected the query text. Keep filtering until the next edit.
    pub(super) query_selected: bool,
    pub chip_candidates: Vec<AutocompleteItem>,
    pub chip_selected: usize,
    pub items: Vec<CutColumnItem>,
    pub cursor: usize,
    pub scroll_offset: usize,
    pub visual_anchor: Option<usize>,
    pub visual_from_shift: bool,
    pub moving: Option<CutMoveState>,
    pub cut_register: Vec<CutColumnItem>,
    undo_stack: Vec<CutUndoSnapshot>,
    /// Tracks whether Checklist mode itself has modified `items` since the last sync from `chips` (F12).
    checklist_dirty: bool,
    pub spec_input: String,
    pub spec_cursor: usize,
    pub spec_selected: usize,
    pub editing_spec: bool,
    pub search_active: bool,
    pub search_query: String,
    pub last_query: Option<String>,
    pre_search_cursor: Option<usize>,
    pub cmd_active: bool,
    pub cmd_input: String,
    pub status_msg: Option<String>,
    pending_key: Option<char>,
    pending_g: bool,
}

impl CutModalState {
    /// Match the checklist's Enter action, including untouched duplicate chips.
    fn has_unapplied_columns(&self, current: &[usize]) -> bool {
        // Ctrl+l switches panes without discarding an unfinished chip query.
        // Cutting a hidden field also leaves the visible order unchanged.
        if !self.spec_input.trim().is_empty() || !self.chip_query.trim().is_empty()
            || !self.cut_register.is_empty()
        {
            return true;
        }
        if self.checklist_dirty {
            self.items.iter().filter(|item| item.visible)
                .map(|item| item.phys_col).ne(current.iter().copied())
        } else {
            self.chips != current
        }
    }

    pub(super) fn checklist_for_column(app: &App, column: usize) -> Self {
        let mut cut = Self::open(app);
        cut.mode = CutModalMode::Checklist;
        if let Some(index) = cut.items.iter().position(|item| item.phys_col == column) {
            cut.cursor = index;
            clamp_list_scroll(&mut cut.cursor, &mut cut.scroll_offset, cut.items.len(), app.list_viewport_rows());
        }
        cut
    }

    /// Initializes [`CutModalState`] with Top `[INPUT]` pane focused and current visible columns pre-populated.
    pub fn open(app: &App) -> Self {
        let view = app.view();
        let mut items = Vec::with_capacity(app.table.num_cols());
        for &phys_col in &view.col_order {
            if !items.iter().any(|it: &CutColumnItem| it.phys_col == phys_col) {
                items.push(make_cut_item(&app.table, &view.row_indices, phys_col, true));
            }
        }
        for phys_col in 0..app.table.num_cols() {
            if !view.col_order.contains(&phys_col) {
                items.push(make_cut_item(&app.table, &view.row_indices, phys_col, false));
            }
        }
        let initial_cursor = app
            .current_phys_col()
            .and_then(|phys| items.iter().position(|it| it.phys_col == phys))
            .unwrap_or(0);
        // Preserve exact column order including any duplicate columns from `:cut -f 1,1,2`.
        let chips: Vec<usize> = view.col_order.clone();
        let chip_cursor = chips.len();
        let mut state = Self {
            mode: CutModalMode::ChipPicker,
            chips,
            chip_cursor,
            items,
            cursor: initial_cursor,
            ..Self::default()
        };
        state.refresh_chip_candidates(app);
        clamp_list_scroll(
            &mut state.cursor,
            &mut state.scroll_offset,
            state.items.len(),
            app.list_viewport_rows(),
        );
        state
    }

    /// Initializes [`CutModalState`] with an optional pre-filled `Spec:` draft in edit mode.
    pub fn open_with_draft(app: &App, initial_draft: Option<String>) -> Self {
        let mut state = Self::open(app);
        if let Some(draft) = initial_draft {
            let trimmed = draft.trim().to_string();
            if !trimmed.is_empty() {
                state.mode = CutModalMode::Checklist;
                state.spec_cursor = trimmed.len();
                state.spec_input = trimmed;
                state.editing_spec = true;
            }
        }
        state
    }

    /// Returns the display label for a physical column chip.
    pub fn chip_label(&self, phys_col: usize) -> String {
        self.items
            .iter()
            .find(|it| it.phys_col == phys_col)
            .map(|it| it.name.clone())
            .unwrap_or_else(|| format!("col_{}", phys_col + 1))
    }

    pub fn pending_key(&self) -> Option<char> {
        self.pending_key
    }

    pub fn pending_g(&self) -> bool {
        self.pending_g
    }

    /// Computes Fish-style dimmed inline ghost completion `(full_query, suffix)` for ChipPicker input.
    pub fn chip_ghost(&self) -> Option<(String, String)> {
        if self.chip_query.is_empty() || self.query_selected {
            return None;
        }
        let trimmed = self.chip_query.trim();
        let cand = self.chip_candidates.get(self.chip_selected)?;
        if looks_like_explicit_cut_spec_for_items(trimmed, &self.items) {
            let ws_lead = &self.chip_query[..self.chip_query.len() - self.chip_query.trim_start().len()];
            let (f_prefix, _, body) = ex::split_cut_flags_prefix(self.chip_query.trim_start());
            let (list_prefix, raw_last) = match body.rfind(',') {
                Some(pos) => (&body[..=pos], &body[pos + 1..]),
                None => ("", body),
            };
            let ws_len = raw_last.len() - raw_last.trim_start().len();
            let seg_ws = &raw_last[..ws_len];
            let last_seg = &raw_last[ws_len..];
            let (seg_prefix, query) = if let Some(rest) = last_seg.strip_prefix("-$") {
                ("-$", rest)
            } else if let Some(rest) = last_seg.strip_prefix('-') {
                ("-", rest)
            } else if let Some(rest) = last_seg.strip_prefix('$') {
                ("$", rest)
            } else {
                ("", last_seg)
            };
            let (matched, suffix) = prefix_ghost_suffix(query, &cand.insert_text)?;
            let full = format!("{ws_lead}{f_prefix}{list_prefix}{seg_ws}{seg_prefix}{matched}");
            Some((full, suffix))
        } else {
            let trimmed_start = self.chip_query.trim_start();
            let ws_lead = &self.chip_query[..self.chip_query.len() - trimmed_start.len()];
            let (matched, suffix) = prefix_ghost_suffix(trimmed_start, &cand.insert_text)?;
            Some((format!("{ws_lead}{matched}"), suffix))
        }
    }

    fn refresh_chip_candidates(&mut self, app: &App) {
        if self.chip_query.is_empty() {
            self.query_selected = false;
        }
        let trimmed = self.chip_query.trim();
        let query_for_cols = if looks_like_explicit_cut_spec_for_items(trimmed, &self.items) {
            let (_, _, body) = ex::split_cut_flags_prefix(trimmed);
            let raw_last = match body.rfind(',') {
                Some(pos) => &body[pos + 1..],
                None => body,
            };
            let s = raw_last.trim_start();
            s.strip_prefix("-$")
                .or_else(|| s.strip_prefix('-'))
                .or_else(|| s.strip_prefix('$'))
                .unwrap_or(s)
        } else {
            &self.chip_query
        };
        let mut cands = complete_all_physical_columns_without_samples(query_for_cols, &app.table);
        let sample_by_col: std::collections::HashMap<usize, &str> = self
            .items
            .iter()
            .map(|it| (it.phys_col, it.sample_preview.as_str()))
            .collect();
        for c in &mut cands {
            if let Some(&sample) = sample_by_col.get(&c.phys_col) {
                c.sample_preview = sample.to_string();
            }
        }
        if self.chip_query.trim().is_empty() {
            // Keep Bottom list aligned with Top Chips: selected columns first in chip order,
            // then unselected columns in original physical order.
            let mut rank: std::collections::HashMap<usize, usize> =
                std::collections::HashMap::with_capacity(self.chips.len());
            for (idx, &phys) in self.chips.iter().enumerate() {
                rank.entry(phys).or_insert(idx);
            }
            cands.sort_by_key(|c| (rank.get(&c.phys_col).copied().unwrap_or(usize::MAX), c.phys_col));
        }
        self.chip_candidates = cands;
        self.chip_selected = self
            .chip_selected
            .min(self.chip_candidates.len().saturating_sub(1));
    }

    fn pick_candidate(&mut self, app: &App, toggle: bool) {
        let Some(phys) = self.chip_candidates.get(self.chip_selected).map(|c| c.phys_col) else {
            return;
        };
        if let Some(index) = self.chips.iter().position(|&col| col == phys) {
            if toggle {
                self.push_undo();
                self.chips.remove(index);
                if self.chip_cursor > index {
                    self.chip_cursor -= 1;
                }
            }
        } else {
            self.push_undo();
            let slot = self.chip_cursor.min(self.chips.len());
            self.chips.insert(slot, phys);
            self.chip_cursor = slot + 1;
        }
        if self.chip_query.is_empty() {
            // With no filter the list follows the order of the chips.
            self.refresh_chip_candidates(app);
        } else if !toggle {
            self.query_selected = true;
            let picked: std::collections::HashSet<_> = self.chips.iter().copied().collect();
            let len = self.chip_candidates.len();
            if let Some(next) = (1..len).map(|n| (self.chip_selected + n) % len)
                .find(|&i| !picked.contains(&self.chip_candidates[i].phys_col))
            {
                self.chip_selected = next;
            }
        }
    }

    fn push_undo(&mut self) {
        const MAX_UNDO: usize = 50;
        if self.undo_stack.len() >= MAX_UNDO {
            self.undo_stack.remove(0);
        }
        self.undo_stack.push(CutUndoSnapshot {
            from_mode: self.mode,
            items: self.items.clone(),
            cut_register: self.cut_register.clone(),
            chips: self.chips.clone(),
            chip_cursor: self.chip_cursor,
            candidate: self.chip_candidates.get(self.chip_selected).map(|c| c.phys_col),
            cursor: self.cursor,
            checklist_dirty: self.checklist_dirty,
        });
        if self.mode == CutModalMode::Checklist {
            self.checklist_dirty = true;
        }
    }

    fn pop_undo(&mut self, app: &App) -> bool {
        let Some(snap) = self.undo_stack.pop() else {
            self.status_msg = Some("Nothing to undo".to_string());
            return false;
        };
        self.items = snap.items;
        self.cut_register = snap.cut_register;
        self.checklist_dirty = snap.checklist_dirty;
        self.visual_anchor = None;
        self.visual_from_shift = false;
        self.moving = None;

        match snap.from_mode {
            CutModalMode::ChipPicker => {
                self.chips = snap.chips;
                self.chip_cursor = snap.chip_cursor.min(self.chips.len());
                // Re-derive items from chips so Checklist stays 100% consistent even across panes.
                self.sync_chips_to_items(app.list_viewport_rows());
            }
            CutModalMode::Checklist => {
                self.cursor = snap.cursor.min(self.items.len().saturating_sub(1));
                if self.mode == CutModalMode::ChipPicker && !self.cut_register.is_empty() {
                    for mut leftover in self.cut_register.drain(..) {
                        leftover.visible = false;
                        self.items.push(leftover);
                    }
                }
                if !self.checklist_dirty {
                    // Restoring back to an unedited Checklist state preserves exact duplicate `chips` (I3).
                    self.chips = snap.chips;
                    self.chip_cursor = snap.chip_cursor.min(self.chips.len());
                } else {
                    self.chips = self
                        .items
                        .iter()
                        .filter(|it| it.visible)
                        .map(|it| it.phys_col)
                        .collect();
                    self.chip_cursor = self.chips.len();
                }
                clamp_list_scroll(
                    &mut self.cursor,
                    &mut self.scroll_offset,
                    self.items.len(),
                    app.list_viewport_rows(),
                );
            }
        }
        self.refresh_chip_candidates(app);
        if self.query_selected && snap.from_mode == CutModalMode::ChipPicker
            && let Some(phys) = snap.candidate
        {
            self.chip_selected = self.chip_candidates.iter().position(|c| c.phys_col == phys).unwrap_or(0);
        }
        self.status_msg = Some("Undid column change".to_string());
        true
    }

    /// Moves inclusive block `r1..=r2` to `dest` (index in remaining items after extraction),
    /// auto-checking all moved items as visible, and returns the new `(new_r1, new_r2)`.
    /// When `focus_end` is `true`, cursor and scroll track the bottom edge `new_r2`; otherwise `new_r1`.
    fn move_block_to(
        &mut self,
        r1: usize,
        r2: usize,
        dest: usize,
        focus_end: bool,
        viewport_rows: usize,
    ) -> (usize, usize) {
        if self.items.is_empty() || r1 > r2 || r2 >= self.items.len() {
            return (0, 0);
        }
        let mut block: Vec<CutColumnItem> = self.items.drain(r1..=r2).collect();
        for it in &mut block {
            it.visible = true;
        }
        let block_len = block.len();
        let insert_at = dest.min(self.items.len());
        self.items.splice(insert_at..insert_at, block);
        let new_r2 = insert_at + block_len - 1;
        self.cursor = if focus_end { new_r2 } else { insert_at };
        clamp_list_scroll(
            &mut self.cursor,
            &mut self.scroll_offset,
            self.items.len(),
            viewport_rows,
        );
        (insert_at, new_r2)
    }

    /// Returns the post-drain insertion index immediately after the LAST currently visible (`[x]`)
    /// item outside `r1..=r2` (works even when visible items are non-contiguous after in-place Space toggles).
    fn visible_end_dest_for_block(&self, r1: usize, r2: usize) -> usize {
        let block_len = r2.saturating_sub(r1) + 1;
        self.items
            .iter()
            .enumerate()
            .rev()
            .find(|&(idx, it)| (idx < r1 || idx > r2) && it.visible)
            .map_or(0, |(idx, _)| {
                let rem_idx = if idx > r2 { idx - block_len } else { idx };
                rem_idx + 1
            })
    }

    /// Returns the WYSIWYG index label (`"$1"..="$k"`) for visible columns or `"--"` for hidden.
    pub fn wysiwyg_label(&self, row_idx: usize) -> String {
        let Some(item) = self.items.get(row_idx) else {
            return "--".to_string();
        };
        if !item.visible {
            return "--".to_string();
        }
        let vis_pos = self.items[..=row_idx]
            .iter()
            .filter(|it| it.visible)
            .count();
        format!("${vis_pos}")
    }

    /// Returns the sorted inclusive row range when Visual Line mode (`V`) is active.
    pub fn visual_range(&self) -> Option<(usize, usize)> {
        if self.items.is_empty() {
            return None;
        }
        let max_row = self.items.len() - 1;
        self.visual_anchor.map(|anchor| {
            let r1 = anchor.min(self.cursor).min(max_row);
            let r2 = anchor.max(self.cursor).min(max_row);
            (r1, r2)
        })
    }

    fn stash_cut_items(&mut self, mut newly_cut: Vec<CutColumnItem>) {
        if !self.cut_register.is_empty() {
            // Keep unpasted columns from an earlier cut as hidden at the end so `:all` never loses
            // any physical column.
            for mut leftover in self.cut_register.drain(..) {
                leftover.visible = false;
                self.items.push(leftover);
            }
        }
        self.cut_register.append(&mut newly_cut);
    }

    fn sync_items_to_chips(&mut self, app: &App) {
        for mut leftover in self.cut_register.drain(..) {
            leftover.visible = false;
            self.items.push(leftover);
        }
        self.chips = self
            .items
            .iter()
            .filter(|it| it.visible)
            .map(|it| it.phys_col)
            .collect();
        self.chip_cursor = self.chips.len();
        self.chip_query.clear();
        self.checklist_dirty = false;
        self.refresh_chip_candidates(app);
    }

    fn sync_chips_to_items(&mut self, viewport_rows: usize) {
        self.checklist_dirty = false;
        for mut leftover in self.cut_register.drain(..) {
            leftover.visible = false;
            self.items.push(leftover);
        }
        let mut by_phys: std::collections::HashMap<usize, CutColumnItem> = self
            .items
            .drain(..)
            .map(|it| (it.phys_col, it))
            .collect();
        let mut reordered = Vec::with_capacity(by_phys.len());
        let mut seen = std::collections::HashSet::new();
        for &phys in &self.chips {
            if seen.insert(phys)
                && let Some(mut item) = by_phys.remove(&phys)
            {
                item.visible = true;
                reordered.push(item);
            }
        }
        let mut rest: Vec<CutColumnItem> = by_phys.into_values().collect();
        rest.sort_by_key(|it| it.orig_idx_1based);
        for mut item in rest {
            item.visible = false;
            reordered.push(item);
        }
        self.items = reordered;
        self.visual_anchor = None;
        self.visual_from_shift = false;
        clamp_list_scroll(&mut self.cursor, &mut self.scroll_offset, self.items.len(), viewport_rows);
    }
}

fn make_cut_item(
    table: &DataTable,
    row_indices: &[u32],
    phys_col: usize,
    visible: bool,
) -> CutColumnItem {
    let orig_idx_1based = phys_col + 1;
    let name = table
        .col_name(phys_col)
        .filter(|s| !s.is_empty())
        .map(str::to_string)
        .unwrap_or_else(|| format!("col_{orig_idx_1based}"));
    let cap = &row_indices[..row_indices.len().min(2048)];
    let sample_preview = table.sample_values(phys_col, cap, 3).join(", ");
    CutColumnItem {
        phys_col,
        visible,
        orig_idx_1based,
        name,
        unpack_source: table.unpack_source_name(phys_col),
        sample_preview,
    }
}

pub(crate) fn handle_cut_modal_key(app: &mut App, key: KeyEvent) -> AppAction {
    let Mode::CutModal(mut cut) = std::mem::replace(&mut app.mode, Mode::Normal) else {
        return AppAction::Continue;
    };

    let plain = no_ctrl_alt(key);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    cut.status_msg = None;

    if cut.mode == CutModalMode::ChipPicker {
        if matches!(key.code, KeyCode::Char('l' | 'L' | 'j' | 'J')) && ctrl {
            cut.sync_chips_to_items(app.list_viewport_rows());
            cut.mode = CutModalMode::Checklist;
            app.mode = Mode::CutModal(cut);
            return AppAction::Continue;
        }
        if key.code == KeyCode::Esc {
            if !cut.chip_query.is_empty() {
                cut.chip_query.clear();
                cut.refresh_chip_candidates(app);
            } else {
                // Vim Insert -> Normal: Esc drops focus from Top [INPUT] to Bottom [LIST / REORDER].
                cut.sync_chips_to_items(app.list_viewport_rows());
                cut.mode = CutModalMode::Checklist;
            }
            app.mode = Mode::CutModal(cut);
            return AppAction::Continue;
        }
        if !handle_cut_chip_picker(app, &mut cut, key) {
            app.mode = Mode::CutModal(cut);
        }
        return AppAction::Continue;
    }

    if cut.editing_spec {
        if !handle_cut_spec_edit(app, &mut cut, key) {
            app.mode = Mode::CutModal(cut);
        }
        return AppAction::Continue;
    }

    // Grab-and-Move (`m`) active in Bottom [LIST / REORDER]: ↑/↓/j/k/1/$/G drag block,
    // Enter/m drops, Esc/q cancels and rolls back pre-move order.
    if let Some(mut mv) = cut.moving.take() {
        let (r1, r2) = mv.range;
        let len = r2 - r1 + 1;
        match key.code {
            KeyCode::Up | KeyCode::Char('k') if plain => {
                if r1 > 0 {
                    mv.range = cut.move_block_to(r1, r2, r1 - 1, false, app.list_viewport_rows());
                }
                cut.moving = Some(mv);
            }
            KeyCode::Down | KeyCode::Char('j') if plain => {
                if r2 + 1 < cut.items.len() {
                    mv.range = cut.move_block_to(r1, r2, r1 + 1, true, app.list_viewport_rows());
                }
                cut.moving = Some(mv);
            }
            KeyCode::Char('1' | 'g') if plain => {
                mv.range = cut.move_block_to(r1, r2, 0, false, app.list_viewport_rows());
                cut.moving = Some(mv);
            }
            KeyCode::Char('$' | 'G') if plain => {
                let dest = cut.visible_end_dest_for_block(r1, r2);
                mv.range = cut.move_block_to(r1, r2, dest, true, app.list_viewport_rows());
                cut.moving = Some(mv);
            }
            KeyCode::Enter | KeyCode::Char('m') if plain => {
                // Confirm drop: push pre-move snapshot onto undo stack only when order/visibility changed.
                if cut.items != mv.pre_move_items {
                    if cut.undo_stack.len() >= 50 {
                        cut.undo_stack.remove(0);
                    }
                    cut.undo_stack.push(CutUndoSnapshot {
                        from_mode: CutModalMode::Checklist,
                        items: mv.pre_move_items,
                        cut_register: mv.pre_move_cut_register,
                        chips: mv.pre_move_chips,
                        chip_cursor: mv.pre_move_chip_cursor,
                        candidate: None,
                        cursor: mv.pre_move_cursor,
                        checklist_dirty: mv.pre_move_checklist_dirty,
                    });
                    cut.checklist_dirty = true;
                    cut.status_msg = Some(format!(
                        "Moved {len} col{} to position #{}",
                        if len == 1 { "" } else { "s" },
                        r1 + 1
                    ));
                }
            }
            KeyCode::Esc | KeyCode::Char('q') if plain => {
                // Cancel drag and restore pre-move order.
                cut.items = mv.pre_move_items;
                cut.cut_register = mv.pre_move_cut_register;
                cut.cursor = mv.pre_move_cursor.min(cut.items.len().saturating_sub(1));
                clamp_list_scroll(
                    &mut cut.cursor,
                    &mut cut.scroll_offset,
                    cut.items.len(),
                    app.list_viewport_rows(),
                );
                cut.status_msg = Some("Cancelled move".to_string());
            }
            _ => {
                cut.moving = Some(mv);
            }
        }
        app.mode = Mode::CutModal(cut);
        return AppAction::Continue;
    }

    if !cut.cmd_active
        && !cut.search_active
        && ((matches!(key.code, KeyCode::Char('l' | 'L')) && ctrl)
            || (matches!(key.code, KeyCode::Tab | KeyCode::Char('i')) && plain))
    {
        // Only overwrite chips from deduplicated checklist items when Checklist itself was edited;
        // pure pane-switching or ChipPicker-only edits (`C -> BS -> Esc -> i -> Enter`) must preserve duplicates (UX03/F12).
        if cut.checklist_dirty {
            cut.sync_items_to_chips(app);
        }
        cut.pending_key = None;
        cut.pending_g = false;
        cut.mode = CutModalMode::ChipPicker;
        app.mode = Mode::CutModal(cut);
        return AppAction::Continue;
    }

    if cut.cmd_active {
        let matches = cut_cmd_matches(&cut.cmd_input);
        match key.code {
            KeyCode::Esc => {
                cut.cmd_active = false;
                cut.cmd_input.clear();
            }
            KeyCode::Tab | KeyCode::Right if !ctrl => {
                if let Some(&first) = matches.first() {
                    cut.cmd_input = first.to_string();
                }
            }
            KeyCode::Down | KeyCode::Char('n' | 'N') if key.code == KeyCode::Down || ctrl => {
                if !matches.is_empty() {
                    let cur_idx = matches.iter().position(|&m| m == cut.cmd_input.trim());
                    let next = cur_idx.map_or(0, |i| (i + 1) % matches.len());
                    cut.cmd_input = matches[next].to_string();
                }
            }
            KeyCode::Up | KeyCode::Char('p' | 'P') if key.code == KeyCode::Up || ctrl => {
                if !matches.is_empty() {
                    let cur_idx = matches.iter().position(|&m| m == cut.cmd_input.trim());
                    let prev = match cur_idx {
                        None | Some(0) => matches.len() - 1,
                        Some(i) => i - 1,
                    };
                    cut.cmd_input = matches[prev].to_string();
                }
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                cut.cmd_input.clear();
            }
            _ if super::is_delete_prev_word_key(key) => {
                let end = cut.cmd_input.len();
                let start = prev_word_start(&cut.cmd_input, end);
                cut.cmd_input.truncate(start);
            }
            KeyCode::Enter => {
                let cmd = cut.cmd_input.trim().to_string();
                cut.cmd_active = false;
                cut.cmd_input.clear();
                match cmd.as_str() {
                    "all" | "none" | "invert" => {
                        cut.push_undo();
                        for mut leftover in cut.cut_register.drain(..) {
                            leftover.visible = false;
                            cut.items.push(leftover);
                        }
                        match cmd.as_str() {
                            "all" => {
                                for it in &mut cut.items {
                                    it.visible = true;
                                }
                            }
                            "none" => {
                                for it in &mut cut.items {
                                    it.visible = false;
                                }
                            }
                            "invert" => {
                                for it in &mut cut.items {
                                    it.visible = !it.visible;
                                }
                            }
                            _ => unreachable!(),
                        }
                    }
                    other => {
                        let valid = ["all", "none", "invert"];
                        let msg = if let Some(sugg) = crate::did_you_mean(other, valid) {
                            format!("Unknown cut command: :{other} — did you mean ':{sugg}'? (valid: :all, :none, :invert)")
                        } else {
                            format!("Unknown cut command: :{other} (valid: :all, :none, :invert)")
                        };
                        cut.status_msg = Some(msg);
                    }
                }
            }
            KeyCode::Backspace => {
                cut.cmd_input.pop();
            }
            KeyCode::Char(c) if plain => {
                cut.cmd_input.push(c);
            }
            _ => {}
        }
        app.mode = Mode::CutModal(cut);
        return AppAction::Continue;
    }

    if cut.search_active {
        match key.code {
            KeyCode::Esc => {
                cut.search_active = false;
                if let Some(prev) = cut.pre_search_cursor.take() {
                    cut.cursor = prev.min(cut.items.len().saturating_sub(1));
                }
            }
            KeyCode::Enter => {
                cut.search_active = false;
                cut.pre_search_cursor = None;
                if !cut.search_query.is_empty() {
                    let q = cut.search_query.clone();
                    cut.last_query = Some(q.clone());
                    if !jump_cut_match(&mut cut, &q, true, true) {
                        cut.status_msg = Some("Pattern not found".to_string());
                    }
                }
            }
            KeyCode::Tab | KeyCode::Right if !ctrl => {
                if let Some((full, _)) = cut_search_ghost(&cut) {
                    cut.search_query = full;
                    let q = cut.search_query.clone();
                    jump_cut_match(&mut cut, &q, true, true);
                }
            }
            KeyCode::Down | KeyCode::Char('n' | 'N') if key.code == KeyCode::Down || ctrl => {
                if !cut.search_query.is_empty() {
                    let q = cut.search_query.clone();
                    jump_cut_match(&mut cut, &q, true, false);
                }
            }
            KeyCode::Up | KeyCode::Char('p' | 'P') if key.code == KeyCode::Up || ctrl => {
                if !cut.search_query.is_empty() {
                    let q = cut.search_query.clone();
                    jump_cut_match(&mut cut, &q, false, false);
                }
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                cut.search_query.clear();
            }
            _ if super::is_delete_prev_word_key(key) => {
                let end = cut.search_query.len();
                let start = prev_word_start(&cut.search_query, end);
                cut.search_query.truncate(start);
                if !cut.search_query.is_empty() {
                    let q = cut.search_query.clone();
                    jump_cut_match(&mut cut, &q, true, true);
                }
            }
            KeyCode::Backspace => {
                cut.search_query.pop();
                if !cut.search_query.is_empty() {
                    let q = cut.search_query.clone();
                    jump_cut_match(&mut cut, &q, true, true);
                }
            }
            KeyCode::Char(c) if plain => {
                cut.search_query.push(c);
                let q = cut.search_query.clone();
                jump_cut_match(&mut cut, &q, true, true);
            }
            _ => {}
        }
        clamp_list_scroll(
            &mut cut.cursor,
            &mut cut.scroll_offset,
            cut.items.len(),
            app.list_viewport_rows(),
        );
        app.mode = Mode::CutModal(cut);
        return AppAction::Continue;
    }

    if let Some(pending) = cut.pending_key.take() {
        if pending == 'd' && key.code == KeyCode::Char('d') && plain {
            if !cut.items.is_empty() {
                cut.push_undo();
                let removed = cut.items.remove(cut.cursor);
                cut.stash_cut_items(vec![removed]);
                clamp_list_scroll(
                    &mut cut.cursor,
                    &mut cut.scroll_offset,
                    cut.items.len(),
                    app.list_viewport_rows(),
                );
            }
            app.mode = Mode::CutModal(cut);
            return AppAction::Continue;
        }
        if key.code == KeyCode::Esc && plain {
            app.mode = Mode::CutModal(cut);
            return AppAction::Continue;
        }
    }

    let alt = key.modifiers.contains(KeyModifiers::ALT);
    let shift = key.modifiers.contains(KeyModifiers::SHIFT);
    if (alt && matches!(key.code, KeyCode::Char('j' | 'J') | KeyCode::Down))
        || (shift && !ctrl && !alt && key.code == KeyCode::Right)
    {
        let (r1, r2) = cut.visual_range().unwrap_or((cut.cursor, cut.cursor));
        if r2 + 1 < cut.items.len() {
            cut.push_undo();
            let had_vis = cut.visual_anchor.is_some();
            let (nr1, nr2) = cut.move_block_to(r1, r2, r1 + 1, true, app.list_viewport_rows());
            if had_vis {
                cut.visual_anchor = Some(nr1);
                cut.cursor = nr2;
            }
        }
        app.mode = Mode::CutModal(cut);
        return AppAction::Continue;
    }
    if (alt && matches!(key.code, KeyCode::Char('k' | 'K') | KeyCode::Up))
        || (shift && !ctrl && !alt && key.code == KeyCode::Left)
    {
        let (r1, r2) = cut.visual_range().unwrap_or((cut.cursor, cut.cursor));
        if r1 > 0 && r2 < cut.items.len() {
            cut.push_undo();
            let had_vis = cut.visual_anchor.is_some();
            let (nr1, nr2) = cut.move_block_to(r1, r2, r1 - 1, false, app.list_viewport_rows());
            if had_vis {
                cut.visual_anchor = Some(nr2);
                cut.cursor = nr1;
            }
        }
        app.mode = Mode::CutModal(cut);
        return AppAction::Continue;
    }

    // Shift+Up / Shift+Down: contiguous range selection in Checklist mode.
    if shift && !ctrl && !alt && matches!(key.code, KeyCode::Up | KeyCode::Down) {
        if !cut.items.is_empty() {
            if cut.visual_anchor.is_none() {
                cut.visual_anchor = Some(cut.cursor);
                cut.visual_from_shift = true;
            }
            if key.code == KeyCode::Down {
                if cut.cursor + 1 < cut.items.len() {
                    cut.cursor += 1;
                }
            } else {
                cut.cursor = cut.cursor.saturating_sub(1);
            }
            clamp_list_scroll(
                &mut cut.cursor,
                &mut cut.scroll_offset,
                cut.items.len(),
                app.list_viewport_rows(),
            );
        }
        app.mode = Mode::CutModal(cut);
        return AppAction::Continue;
    }

    if apply_list_motion(
        &mut cut.cursor,
        cut.items.len(),
        &mut cut.pending_g,
        key,
        app.list_viewport_rows(),
    ) {
        if cut.visual_from_shift {
            cut.visual_anchor = None;
            cut.visual_from_shift = false;
        }
        clamp_list_scroll(
            &mut cut.cursor,
            &mut cut.scroll_offset,
            cut.items.len(),
            app.list_viewport_rows(),
        );
        app.mode = Mode::CutModal(cut);
        return AppAction::Continue;
    }

    match key.code {
        KeyCode::Esc | KeyCode::Char('q') if plain => {
            if cut.visual_anchor.is_some() {
                cut.visual_anchor = None;
                cut.visual_from_shift = false;
                app.mode = Mode::CutModal(cut);
            }
            // Otherwise leave app.mode as Normal without modifying HistoryStack.
        }
        KeyCode::Char('V') if plain => {
            if cut.visual_anchor.is_some() {
                cut.visual_anchor = None;
                cut.visual_from_shift = false;
            } else {
                cut.visual_anchor = Some(cut.cursor);
                cut.visual_from_shift = false;
            }
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char(' ') if plain => {
            cut.push_undo();
            if let Some((r1, r2)) = cut.visual_range() {
                let all_visible = cut.items[r1..=r2].iter().all(|it| it.visible);
                for it in &mut cut.items[r1..=r2] {
                    it.visible = !all_visible;
                }
                cut.visual_anchor = None;
                cut.visual_from_shift = false;
            } else if let Some(item) = cut.items.get_mut(cut.cursor) {
                item.visible = !item.visible;
            }
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('+') if plain => {
            cut.push_undo();
            if let Some((r1, r2)) = cut.visual_range() {
                for it in &mut cut.items[r1..=r2] {
                    it.visible = true;
                }
                cut.visual_anchor = None;
                cut.visual_from_shift = false;
            } else if let Some(item) = cut.items.get_mut(cut.cursor) {
                item.visible = true;
            }
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('-') if plain => {
            cut.push_undo();
            if let Some((r1, r2)) = cut.visual_range() {
                for it in &mut cut.items[r1..=r2] {
                    it.visible = false;
                }
                cut.visual_anchor = None;
                cut.visual_from_shift = false;
            } else if let Some(item) = cut.items.get_mut(cut.cursor) {
                item.visible = false;
            }
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('~') if plain => {
            cut.push_undo();
            if let Some((r1, r2)) = cut.visual_range() {
                for it in &mut cut.items[r1..=r2] {
                    it.visible = !it.visible;
                }
                cut.visual_anchor = None;
                cut.visual_from_shift = false;
            } else {
                for mut leftover in cut.cut_register.drain(..) {
                    leftover.visible = false;
                    cut.items.push(leftover);
                }
                for it in &mut cut.items {
                    it.visible = !it.visible;
                }
            }
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('c') if plain => {
            cut.push_undo();
            for mut leftover in cut.cut_register.drain(..) {
                leftover.visible = false;
                cut.items.push(leftover);
            }
            for it in &mut cut.items {
                it.visible = false;
            }
            cut.visual_anchor = None;
            cut.visual_from_shift = false;
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('A') if plain => {
            cut.push_undo();
            for mut leftover in cut.cut_register.drain(..) {
                leftover.visible = true;
                cut.items.push(leftover);
            }
            for it in &mut cut.items {
                it.visible = true;
            }
            cut.visual_anchor = None;
            cut.visual_from_shift = false;
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('1') if plain => {
            if !cut.items.is_empty() {
                cut.push_undo();
                let (r1, r2) = cut.visual_range().unwrap_or((cut.cursor, cut.cursor));
                let len = r2 - r1 + 1;
                cut.move_block_to(r1, r2, 0, false, app.list_viewport_rows());
                cut.visual_anchor = None;
                cut.visual_from_shift = false;
                cut.status_msg = Some(format!(
                    "Moved {len} col{} to #1",
                    if len == 1 { "" } else { "s" }
                ));
            }
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('$') if plain => {
            if !cut.items.is_empty() {
                cut.push_undo();
                let (r1, r2) = cut.visual_range().unwrap_or((cut.cursor, cut.cursor));
                let len = r2 - r1 + 1;
                let dest = cut.visible_end_dest_for_block(r1, r2);
                cut.move_block_to(r1, r2, dest, true, app.list_viewport_rows());
                cut.visual_anchor = None;
                cut.visual_from_shift = false;
                cut.status_msg = Some(format!(
                    "Moved {len} col{} to end of selected",
                    if len == 1 { "" } else { "s" }
                ));
            }
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('m') if plain => {
            if !cut.items.is_empty() {
                let (r1, r2) = cut.visual_range().unwrap_or((cut.cursor, cut.cursor));
                let pre_move_items = cut.items.clone();
                let pre_move_cut_register = cut.cut_register.clone();
                let pre_move_cursor = cut.cursor;
                for it in &mut cut.items[r1..=r2] {
                    it.visible = true;
                }
                cut.visual_anchor = None;
                cut.visual_from_shift = false;
                cut.moving = Some(CutMoveState {
                    range: (r1, r2),
                    pre_move_items,
                    pre_move_cut_register,
                    pre_move_cursor,
                    pre_move_chips: cut.chips.clone(),
                    pre_move_chip_cursor: cut.chip_cursor,
                    pre_move_checklist_dirty: cut.checklist_dirty,
                });
            }
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('u') if plain => {
            cut.pop_undo(app);
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('z' | 'Z') if ctrl => {
            cut.pop_undo(app);
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('d') if plain => {
            if let Some((r1, r2)) = cut.visual_range() {
                cut.push_undo();
                let drained: Vec<CutColumnItem> = cut.items.drain(r1..=r2).collect();
                cut.stash_cut_items(drained);
                cut.visual_anchor = None;
                cut.cursor = r1;
                clamp_list_scroll(
                    &mut cut.cursor,
                    &mut cut.scroll_offset,
                    cut.items.len(),
                    app.list_viewport_rows(),
                );
            } else {
                cut.pending_key = Some('d');
            }
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('p') if plain => {
            paste_cut_items(&mut cut, false, app.list_viewport_rows());
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('P') if plain => {
            paste_cut_items(&mut cut, true, app.list_viewport_rows());
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('/') if plain => {
            cut.search_active = true;
            cut.pre_search_cursor = Some(cut.cursor);
            cut.search_query.clear();
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('n') if plain => {
            if let Some(q) = cut.last_query.clone() {
                if !jump_cut_match(&mut cut, &q, true, false) {
                    cut.status_msg = Some("Pattern not found".to_string());
                }
                clamp_list_scroll(
                    &mut cut.cursor,
                    &mut cut.scroll_offset,
                    cut.items.len(),
                    app.list_viewport_rows(),
                );
            }
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('N') if plain => {
            if let Some(q) = cut.last_query.clone() {
                if !jump_cut_match(&mut cut, &q, false, false) {
                    cut.status_msg = Some("Pattern not found".to_string());
                }
                clamp_list_scroll(
                    &mut cut.cursor,
                    &mut cut.scroll_offset,
                    cut.items.len(),
                    app.list_viewport_rows(),
                );
            }
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('S' | 'a') if plain => {
            cut.editing_spec = true;
            cut.spec_cursor = cut.spec_input.len();
            cut.visual_anchor = None;
            cut.pending_key = None;
            cut.pending_g = false;
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char(':') if plain => {
            cut.cmd_active = true;
            cut.cmd_input.clear();
            app.mode = Mode::CutModal(cut);
        }
        KeyCode::Char('K') if plain => {
            if let Some(item) = cut.items.get(cut.cursor) {
                let phys_col = item.phys_col;
                let label = format!("{} {} (#{})", cut.wysiwyg_label(cut.cursor), item.name, item.orig_idx_1based);
                let col_expr_ref = format_col_expr_ref(phys_col, &app.table, &app.view().col_order);
                let summary = SummaryModalState::open_for_col(
                    app,
                    phys_col,
                    label,
                    col_expr_ref,
                    Some(Box::new(cut)),
                );
                app.mode = Mode::SummaryModal(summary);
            } else {
                app.mode = Mode::CutModal(cut);
            }
        }
        KeyCode::Enter if plain => {
            let new_order: Vec<usize> = cut
                .items
                .iter()
                .filter(|it| it.visible)
                .map(|it| it.phys_col)
                .collect();
            if new_order.is_empty() {
                cut.status_msg = Some("Select at least one visible column".to_string());
                app.mode = Mode::CutModal(cut);
                return AppAction::Continue;
            }
            // If Checklist itself was not edited, apply the ChipPicker draft (`cut.chips`) directly
            // so neither original duplicates nor ChipPicker-edited duplicates are silently deduplicated (UX03/F12).
            let effective_order = if !cut.checklist_dirty {
                if cut.chips == app.view().col_order {
                    return AppAction::Continue;
                }
                cut.chips.clone()
            } else {
                new_order
            };
            if !apply_chip_order(app, &mut cut, effective_order) {
                app.mode = Mode::CutModal(cut);
            }
        }
        _ => {
            app.mode = Mode::CutModal(cut);
        }
    }

    AppAction::Continue
}

fn apply_chip_order(app: &mut App, cut: &mut CutModalState, new_order: Vec<usize>) -> bool {
    if new_order == app.view().col_order {
        return true;
    }
    let mut next = app.view().clone();
    match next.apply_col_order(&app.table, new_order) {
        Ok(()) => {
            let ncols = next.col_order.len();
            app.push_view(next);
            app.status_msg = Some(format!("Cut: {ncols} cols"));
            true
        }
        Err(err) => {
            let msg = err.to_string();
            cut.status_msg = Some(msg.clone());
            app.status_msg = Some(msg);
            false
        }
    }
}

fn handle_cut_chip_picker(app: &mut App, cut: &mut CutModalState, key: KeyEvent) -> bool {
    let plain = no_ctrl_alt(key);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    if cut.query_selected {
        match key.code {
            KeyCode::Right if plain && !key.modifiers.contains(KeyModifiers::SHIFT) => {
                cut.query_selected = false;
                return false;
            }
            KeyCode::Backspace | KeyCode::Delete => {
                cut.chip_query.clear();
                cut.refresh_chip_candidates(app);
                return false;
            }
            KeyCode::Left | KeyCode::Right if plain => {
                // Keep chip movement and reordering available immediately after Tab.
                cut.chip_query.clear();
                cut.refresh_chip_candidates(app);
            }
            _ if super::is_delete_prev_word_key(key) => {
                cut.chip_query.clear();
                cut.refresh_chip_candidates(app);
                return false;
            }
            _ => {}
        }
    }

    match key.code {
        KeyCode::Esc => true,
        KeyCode::Down => {
            if !cut.chip_candidates.is_empty() {
                cut.chip_selected = (cut.chip_selected + 1) % cut.chip_candidates.len();
            }
            false
        }
        KeyCode::Char('n' | 'N') if ctrl => {
            if !cut.chip_candidates.is_empty() {
                cut.chip_selected = (cut.chip_selected + 1) % cut.chip_candidates.len();
            }
            false
        }
        KeyCode::Up => {
            if !cut.chip_candidates.is_empty() {
                cut.chip_selected = if cut.chip_selected == 0 {
                    cut.chip_candidates.len() - 1
                } else {
                    cut.chip_selected - 1
                };
            }
            false
        }
        KeyCode::Char('p' | 'P') if ctrl => {
            if !cut.chip_candidates.is_empty() {
                cut.chip_selected = if cut.chip_selected == 0 {
                    cut.chip_candidates.len() - 1
                } else {
                    cut.chip_selected - 1
                };
            }
            false
        }
        KeyCode::Tab => {
            let trimmed = cut.chip_query.trim().to_string();
            if looks_like_explicit_cut_spec_for_items(&trimmed, &cut.items) {
                // In explicit cut spec mode (e.g. `-v -f ge` or `gene,ma`), Tab completes the trailing segment!
                let chosen_name = cut
                    .chip_candidates
                    .get(cut.chip_selected)
                    .map(|c| c.insert_text.clone());
                let lead_ws_len = cut.chip_query.len() - cut.chip_query.trim_start().len();
                let lead_ws = &cut.chip_query[..lead_ws_len];
                let trimmed_start = &cut.chip_query[lead_ws_len..];
                let (f_prefix, _, body) = ex::split_cut_flags_prefix(trimmed_start);
                if !f_prefix.is_empty() && body.is_empty() && !f_prefix.ends_with(char::is_whitespace)
                {
                    cut.chip_query = format!("{lead_ws}{f_prefix} ");
                } else if let Some(name) = chosen_name {
                    let (list_prefix, raw_last) = match body.rfind(',') {
                        Some(pos) => (&body[..=pos], &body[pos + 1..]),
                        None => ("", body),
                    };
                    let ws_len = raw_last.len() - raw_last.trim_start().len();
                    let seg_ws = &raw_last[..ws_len];
                    let last_seg = &raw_last[ws_len..];
                    let seg_prefix = if last_seg.starts_with("-$") {
                        "-$"
                    } else if last_seg.starts_with('-') {
                        "-"
                    } else if last_seg.starts_with('$') {
                        "$"
                    } else {
                        ""
                    };
                    cut.chip_query =
                        format!("{lead_ws}{f_prefix}{list_prefix}{seg_ws}{seg_prefix}{name}");
                }
                cut.refresh_chip_candidates(app);
            } else {
                cut.pick_candidate(app, cut.chip_query.is_empty());
            }
            false
        }
        _ if super::is_delete_prev_word_key(key) => {
            if !cut.chip_query.is_empty() {
                let end = cut.chip_query.len();
                let start = prev_word_start(&cut.chip_query, end);
                cut.chip_query.truncate(start);
                cut.refresh_chip_candidates(app);
            } else if cut.chip_cursor > 0 && !cut.chips.is_empty() {
                cut.push_undo();
                let remove_idx = (cut.chip_cursor - 1).min(cut.chips.len() - 1);
                cut.chips.remove(remove_idx);
                cut.chip_cursor = remove_idx;
                cut.refresh_chip_candidates(app);
            }
            false
        }
        KeyCode::Backspace => {
            if !cut.chip_query.is_empty() {
                cut.chip_query.pop();
                cut.refresh_chip_candidates(app);
            } else if cut.chip_cursor > 0 && !cut.chips.is_empty() {
                cut.push_undo();
                let remove_idx = (cut.chip_cursor - 1).min(cut.chips.len() - 1);
                cut.chips.remove(remove_idx);
                cut.chip_cursor = remove_idx;
                cut.refresh_chip_candidates(app);
            }
            false
        }
        KeyCode::Delete => {
            if cut.chip_query.is_empty() && cut.chip_cursor < cut.chips.len() {
                cut.push_undo();
                cut.chips.remove(cut.chip_cursor);
                cut.refresh_chip_candidates(app);
            }
            false
        }
        KeyCode::Left if key.modifiers.contains(KeyModifiers::SHIFT) => {
            if cut.chip_query.is_empty() && cut.chips.len() >= 2 {
                let idx = cut.chip_cursor.min(cut.chips.len() - 1);
                if idx > 0 {
                    cut.push_undo();
                    cut.chips.swap(idx, idx - 1);
                    cut.chip_cursor = idx - 1;
                    cut.refresh_chip_candidates(app);
                }
            }
            false
        }
        KeyCode::Right if key.modifiers.contains(KeyModifiers::SHIFT) => {
            if cut.chip_query.is_empty() && cut.chips.len() >= 2 {
                let idx = cut.chip_cursor.min(cut.chips.len() - 1);
                if idx + 1 < cut.chips.len() {
                    cut.push_undo();
                    cut.chips.swap(idx, idx + 1);
                    cut.chip_cursor = idx + 1;
                    cut.refresh_chip_candidates(app);
                }
            }
            false
        }
        KeyCode::Left => {
            if cut.chip_query.is_empty() {
                cut.chip_cursor = cut.chip_cursor.saturating_sub(1);
            }
            false
        }
        KeyCode::Right => {
            if cut.chip_query.is_empty() {
                cut.chip_cursor = (cut.chip_cursor + 1).min(cut.chips.len());
            } else if let Some((full, _)) = cut.chip_ghost() {
                cut.chip_query = full;
                cut.refresh_chip_candidates(app);
            } else {
                let trimmed = cut.chip_query.trim();
                let chosen_name = cut
                    .chip_candidates
                    .get(cut.chip_selected)
                    .map(|c| c.insert_text.clone());
                if looks_like_explicit_cut_spec_for_items(trimmed, &cut.items) {
                    let lead_ws_len = cut.chip_query.len() - cut.chip_query.trim_start().len();
                    let lead_ws = &cut.chip_query[..lead_ws_len];
                    let (f_prefix, _, body) = ex::split_cut_flags_prefix(cut.chip_query.trim_start());
                    if !f_prefix.is_empty()
                        && body.is_empty()
                        && !f_prefix.ends_with(char::is_whitespace)
                    {
                        cut.chip_query = format!("{lead_ws}{f_prefix} ");
                    } else if let Some(name) = chosen_name {
                        let (list_prefix, raw_last) = match body.rfind(',') {
                            Some(pos) => (&body[..=pos], &body[pos + 1..]),
                            None => ("", body),
                        };
                        let ws_len = raw_last.len() - raw_last.trim_start().len();
                        let seg_ws = &raw_last[..ws_len];
                        let last_seg = &raw_last[ws_len..];
                        let seg_prefix = if last_seg.starts_with("-$") {
                            "-$"
                        } else if last_seg.starts_with('-') {
                            "-"
                        } else if last_seg.starts_with('$') {
                            "$"
                        } else {
                            ""
                        };
                        cut.chip_query =
                            format!("{lead_ws}{f_prefix}{list_prefix}{seg_ws}{seg_prefix}{name}");
                    }
                    cut.refresh_chip_candidates(app);
                } else if let Some(name) = chosen_name {
                    cut.chip_query = name;
                    cut.refresh_chip_candidates(app);
                }
            }
            false
        }
        KeyCode::Char('u' | 'U') if ctrl => {
            if !cut.chip_query.is_empty() {
                cut.chip_query.clear();
                cut.refresh_chip_candidates(app);
            } else if !cut.chips.is_empty() {
                cut.push_undo();
                cut.chips.clear();
                cut.chip_cursor = 0;
                cut.refresh_chip_candidates(app);
            }
            false
        }
        KeyCode::Char('x' | 'X') if ctrl => {
            if !cut.chips.is_empty() {
                cut.push_undo();
            }
            cut.chips.clear();
            cut.chip_cursor = 0;
            if !cut.chip_query.is_empty() {
                cut.chip_query.clear();
            }
            cut.refresh_chip_candidates(app);
            false
        }
        KeyCode::Char('z' | 'Z') if ctrl => {
            cut.pop_undo(app);
            false
        }
        KeyCode::Char(' ') if plain && (cut.chip_query.is_empty() || cut.query_selected) => {
            cut.pick_candidate(app, true);
            false
        }
        KeyCode::Enter if plain => {
            // The next candidate is highlighted for another Tab, not implicitly picked.
            let trimmed = if cut.query_selected { "" } else { cut.chip_query.trim() };
            let looks_like_explicit_spec =
                looks_like_explicit_cut_spec_for_items(trimmed, &cut.items);
            if !trimmed.is_empty()
                && (looks_like_explicit_spec || (cut.chips.is_empty() && trimmed.contains('-')))
            {
                match ex::apply_cut_spec_input(app, &cut.chip_query) {
                    Ok(()) => true,
                    Err(err) => {
                        if !looks_like_explicit_spec
                            && let Some(cand) = cut.chip_candidates.get(cut.chip_selected)
                        {
                            apply_chip_order(app, cut, vec![cand.phys_col])
                        } else {
                            cut.status_msg = Some(err);
                            false
                        }
                    }
                }
            } else if !trimmed.is_empty() && cut.chip_candidates.is_empty() {
                cut.status_msg = Some(format!(
                    "No column matching '{trimmed}' (Backspace to edit, Esc to clear)"
                ));
                false
            } else if !cut.chips.is_empty() {
                let mut order = cut.chips.clone();
                if !trimmed.is_empty()
                    && let Some(cand) = cut.chip_candidates.get(cut.chip_selected)
                    && !order.contains(&cand.phys_col)
                {
                    let insert_at = cut.chip_cursor.min(order.len());
                    order.insert(insert_at, cand.phys_col);
                }
                apply_chip_order(app, cut, order)
            } else if !trimmed.is_empty()
                && let Some(cand) = cut.chip_candidates.get(cut.chip_selected)
            {
                apply_chip_order(app, cut, vec![cand.phys_col])
            } else {
                cut.status_msg = Some("Select at least one column (Tab to pick chip)".to_string());
                false
            }
        }
        KeyCode::Char(c) if plain => {
            if cut.query_selected {
                cut.chip_query.clear();
                cut.query_selected = false;
            }
            cut.chip_selected = 0;
            cut.chip_query.push(c);
            cut.refresh_chip_candidates(app);
            false
        }
        _ => false,
    }
}

/// Returns matching Checklist `:` sub-commands (`all`, `none`, `invert`) for `input`.
pub(crate) fn cut_cmd_matches(input: &str) -> Vec<&'static str> {
    const CMDS: &[&str] = &["all", "none", "invert"];
    let q = input.trim().to_lowercase();
    if q.is_empty() {
        return CMDS.to_vec();
    }
    let mut out: Vec<&'static str> = CMDS
        .iter()
        .copied()
        .filter(|c| c.starts_with(&q))
        .collect();
    for &c in CMDS {
        if !out.contains(&c) && c.contains(&q) {
            out.push(c);
        }
    }
    out
}

/// Computes live column/flag completion candidates `(label, full_spec, new_cursor)` for `CutModal`
/// `Spec [INSERT]` editing at byte offset `cursor`.
pub(crate) fn cut_spec_candidates(
    spec: &str,
    cursor: usize,
    table: &DataTable,
    view: &TableView,
) -> Vec<(String, String, usize)> {
    let cur = clamp_char_boundary(spec, cursor);
    let before = &spec[..cur];
    let tail = &spec[cur..];
    let after = &tail[ex::completion_atom_end(before, tail)..];
    let trimmed = before.trim_start();
    let leading_ws = &before[..before.len() - trimmed.len()];
    let (f_prefix, _, body) = ex::split_cut_flags_prefix(trimmed);
    let need_space = !f_prefix.is_empty() && body.is_empty() && !f_prefix.ends_with(char::is_whitespace);
    let flag_sep = if need_space { " " } else { "" };

    let (list_prefix, raw_last) = match body.rfind(',') {
        Some(pos) => (&body[..=pos], &body[pos + 1..]),
        None => ("", body),
    };
    let ws_len = raw_last.len() - raw_last.trim_start().len();
    let seg_ws = &raw_last[..ws_len];
    let last_seg = &raw_last[ws_len..];
    let (seg_prefix, query) = if let Some(rest) = last_seg.strip_prefix("-$") {
        ("-$", rest)
    } else if let Some(rest) = last_seg.strip_prefix('-') {
        ("-", rest)
    } else if let Some(rest) = last_seg.strip_prefix('$') {
        ("$", rest)
    } else {
        ("", last_seg)
    };

    let _ = view;
    let all_cols = complete_all_physical_columns_without_samples(query, table);
    all_cols
        .into_iter()
        .map(|item| {
            let label = format!("{seg_prefix}{}", item.insert_text);
            let new_before = format!("{leading_ws}{f_prefix}{flag_sep}{list_prefix}{seg_ws}{label}");
            let new_cur = new_before.len();
            let full = format!("{new_before}{after}");
            (label, full, new_cur)
        })
        .collect()
}

/// Computes dimmed inline ghost completion for `CutModal` Checklist `/` search.
pub(crate) fn cut_search_ghost(cut: &CutModalState) -> Option<(String, String)> {
    if cut.items.is_empty() {
        return None;
    }
    let n = cut.items.len();
    for step in 0..n {
        let idx = (cut.cursor + step) % n;
        if let Some(res) = literal_search_ghost(&cut.search_query, &cut.items[idx].name) {
            return Some(res);
        }
    }
    None
}

fn handle_cut_spec_edit(app: &mut App, cut: &mut CutModalState, key: KeyEvent) -> bool {
    let plain = no_ctrl_alt(key);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);

    match key.code {
        KeyCode::Esc => {
            cut.editing_spec = false;
            cut.spec_selected = 0;
            false
        }
        KeyCode::Enter => match ex::apply_cut_spec_input(app, &cut.spec_input) {
            Ok(()) => true,
            Err(err) => {
                cut.status_msg = Some(err);
                false
            }
        },
        KeyCode::Down | KeyCode::Char('n' | 'N') if key.code == KeyCode::Down || ctrl => {
            let cands = cut_spec_candidates(&cut.spec_input, cut.spec_cursor, &app.table, app.view());
            if !cands.is_empty() {
                cut.spec_selected = (cut.spec_selected + 1) % cands.len();
            }
            false
        }
        KeyCode::Up | KeyCode::Char('p' | 'P') if key.code == KeyCode::Up || ctrl => {
            let cands = cut_spec_candidates(&cut.spec_input, cut.spec_cursor, &app.table, app.view());
            if !cands.is_empty() {
                cut.spec_selected = if cut.spec_selected == 0 {
                    cands.len() - 1
                } else {
                    cut.spec_selected - 1
                };
            }
            false
        }
        KeyCode::Tab | KeyCode::BackTab => {
            let cands = cut_spec_candidates(&cut.spec_input, cut.spec_cursor, &app.table, app.view());
            if !cands.is_empty() {
                let idx = cut.spec_selected.min(cands.len() - 1);
                let (_, full, new_cur) = &cands[idx];
                cut.spec_input = full.clone();
                cut.spec_cursor = *new_cur;
                cut.spec_selected = 0;
            } else {
                ex::complete_cut_spec_input(
                    &mut cut.spec_input,
                    &mut cut.spec_cursor,
                    &app.table,
                    app.view(),
                );
            }
            false
        }
        _ if super::is_delete_prev_word_key(key) => {
            let end = clamp_char_boundary(&cut.spec_input, cut.spec_cursor);
            if end > 0 {
                let start = prev_word_start(&cut.spec_input, end);
                if start < end {
                    cut.spec_input.drain(start..end);
                    cut.spec_cursor = start;
                    cut.spec_selected = 0;
                }
            }
            false
        }
        KeyCode::Backspace => {
            let cur = clamp_char_boundary(&cut.spec_input, cut.spec_cursor);
            if cur > 0 {
                let prev = prev_char_boundary(&cut.spec_input, cur);
                cut.spec_input.drain(prev..cur);
                cut.spec_cursor = prev;
                cut.spec_selected = 0;
            }
            false
        }
        KeyCode::Delete => {
            let cur = clamp_char_boundary(&cut.spec_input, cut.spec_cursor);
            if cur < cut.spec_input.len() {
                let next = next_char_boundary(&cut.spec_input, cur);
                cut.spec_input.drain(cur..next);
                cut.spec_cursor = cur;
                cut.spec_selected = 0;
            }
            false
        }
        KeyCode::Left => {
            let cur = clamp_char_boundary(&cut.spec_input, cut.spec_cursor);
            cut.spec_cursor = prev_char_boundary(&cut.spec_input, cur);
            cut.spec_selected = 0;
            false
        }
        KeyCode::Right => {
            let cur = clamp_char_boundary(&cut.spec_input, cut.spec_cursor);
            if cur == cut.spec_input.len() {
                let cands = cut_spec_candidates(&cut.spec_input, cur, &app.table, app.view());
                if let Some((_, full, new_cur)) =
                    cands.get(cut.spec_selected.min(cands.len().saturating_sub(1)))
                {
                    cut.spec_input = full.clone();
                    cut.spec_cursor = *new_cur;
                    cut.spec_selected = 0;
                    return false;
                }
            }
            cut.spec_cursor = next_char_boundary(&cut.spec_input, cur);
            cut.spec_selected = 0;
            false
        }
        KeyCode::Home => {
            cut.spec_cursor = 0;
            cut.spec_selected = 0;
            false
        }
        KeyCode::End => {
            cut.spec_cursor = cut.spec_input.len();
            cut.spec_selected = 0;
            false
        }
        KeyCode::Char('a' | 'A') if ctrl => {
            cut.spec_cursor = 0;
            cut.spec_selected = 0;
            false
        }
        KeyCode::Char('e' | 'E') if ctrl => {
            cut.spec_cursor = cut.spec_input.len();
            cut.spec_selected = 0;
            false
        }
        KeyCode::Char('u' | 'U') if ctrl => {
            let cur = clamp_char_boundary(&cut.spec_input, cut.spec_cursor);
            if cur > 0 {
                cut.spec_input.drain(..cur);
                cut.spec_cursor = 0;
                cut.spec_selected = 0;
            }
            false
        }
        KeyCode::Char(c) if plain => {
            let cur = clamp_char_boundary(&cut.spec_input, cut.spec_cursor);
            cut.spec_input.insert(cur, c);
            cut.spec_cursor = cur + c.len_utf8();
            cut.spec_selected = 0;
            false
        }
        _ => false,
    }
}

fn paste_cut_items(cut: &mut CutModalState, before: bool, viewport_rows: usize) {
    if cut.cut_register.is_empty() {
        return;
    }
    cut.push_undo();
    let paste_at = if before {
        cut.cursor.min(cut.items.len())
    } else if cut.items.is_empty() {
        0
    } else {
        (cut.cursor + 1).min(cut.items.len())
    };
    let pasted = std::mem::take(&mut cut.cut_register);
    cut.items.splice(paste_at..paste_at, pasted);
    cut.cursor = paste_at;
    clamp_list_scroll(
        &mut cut.cursor,
        &mut cut.scroll_offset,
        cut.items.len(),
        viewport_rows,
    );
}

fn jump_cut_match(
    cut: &mut CutModalState,
    query: &str,
    forward: bool,
    include_current: bool,
) -> bool {
    let items = &cut.items;
    jump_matching_idx(
        items.len(),
        &mut cut.cursor,
        query,
        forward,
        include_current,
        |idx, matcher| {
            let it = &items[idx];
            matcher.matches(&it.name) || matcher.matches(&it.sample_preview)
        },
    )
}

// ---------------------------------------------------------------------------
// SummaryModalState (`K` / `:stat`)
// ---------------------------------------------------------------------------

/// Pure-Vim column summary & drill-down modal state (`K` / `:stat`).
#[derive(Debug, Clone, PartialEq)]
pub struct SummaryModalState {
    pub(super) row_role_control: Option<super::row_roles::RowRoleControl>,
    pub summary: ColSummary,
    pub col_expr_ref: Option<String>,
    pub show_histogram: bool,
    pub(crate) frequencies_pending: bool,
    pub freq_sort_by_label: bool,
    pub freq_sort_desc: bool,
    // The initial frequency table and a user sort by count break ties differently.
    pub(super) freq_sorted: bool,
    pub cursor: usize,
    pub scroll_offset: usize,
    pub selected_freq: BTreeSet<usize>,
    pub selected_hist: BTreeSet<usize>,
    pub search_active: bool,
    pub search_query: String,
    pub last_query: Option<String>,
    pre_search_cursor: Option<usize>,
    pub status_msg: Option<String>,
    pub return_to_cut: Option<Box<CutModalState>>,
    pending_g: bool,
}

impl SummaryModalState {
    pub(super) fn frequency_order(&self) -> Option<(bool, bool)> {
        self.freq_sorted.then_some((self.freq_sort_by_label, self.freq_sort_desc))
    }

    /// Restore an explicit sort only. The default count order has its own tie breaker.
    pub(super) fn rebuild(
        app: &App, column: usize, histogram: bool, order: Option<(bool, bool)>,
    ) -> Self {
        let mut state = Self::open_for_phys_col(app, column);
        if let Some((by_label, descending)) = order {
            state.freq_sort_by_label = by_label;
            state.freq_sort_desc = descending;
            state.freq_sorted = true;
        }
        if histogram && !state.summary.hist_bins.is_empty() {
            state.show_histogram = true;
        } else {
            state.show_frequencies(app);
            if state.freq_sorted {
                state.sort_freq();
            }
        }
        state
    }

    pub(super) fn show_frequencies(&mut self, app: &App) {
        if self.frequencies_pending {
            load_col_frequencies(&app.table, &app.view().row_indices, &mut self.summary);
            self.frequencies_pending = false;
        }
        self.show_histogram = false;
    }

    fn change_frequencies(&self, app: &mut App) -> Result<(), String> {
        if self.show_histogram {
            return Err("Switch to frequencies before changing exact values".into());
        }
        if app.view().transposed || self.return_to_cut.is_some() {
            return Err("Open K on a visible table column to change values".into());
        }
        let col = self.summary.phys_col;
        let visible_col = if app.view().col_order.get(app.cursor.1) == Some(&col) {
            app.cursor.1
        } else {
            app.view().col_order.iter().position(|&c| c == col)
                .ok_or("Restore this column before changing its values")?
        };
        app.editable_column(col)?;
        let mut values = std::collections::HashSet::new();
        let mut include_na = false;
        for (index, item) in self.summary.freq_top.iter().enumerate() {
            let selected = if self.selected_freq.is_empty() {
                index == self.cursor
            } else {
                self.selected_freq.contains(&index)
            };
            if selected {
                match &item.filter_kind {
                    FreqFilterKind::ExactValue(text) => { values.insert(text.as_str()); }
                    FreqFilterKind::IsNa => include_na = true,
                    FreqFilterKind::NumericBin { .. } => return Err("Choose exact values".into()),
                }
            }
        }
        let cells = app.view().row_indices.iter().filter_map(|&id| {
            let row = id as usize;
            let value = app.table.cell(row, col);
            (values.contains(value.as_ref()) || (include_na && app.table.is_na(&value)))
                .then_some((row, col))
        }).collect::<Vec<_>>();
        if cells.is_empty() {
            return Err("No visible records with the selected values".into());
        }
        let origin = app.table_focus;
        app.cursor.1 = visible_col;
        app.table_focus = super::TableFocus::Data;
        app.clamp_cursor_and_scroll();
        app.start_bulk_edit(cells, "Change categories".into());
        if let Mode::CellEdit(draft) = &mut app.mode {
            draft.return_to_summary(self.clone(), origin);
        }
        Ok(())
    }

    pub fn pending_g(&self) -> bool {
        self.pending_g
    }

    /// Opens [`SummaryModalState`] on `app`'s active cursor column.
    pub fn open(app: &App) -> Option<Self> {
        let phys_col = app.current_phys_col()?;
        Some(Self::open_for_phys_col(app, phys_col))
    }

    /// Opens [`SummaryModalState`] on a specific physical column (used by `:stat <col>`).
    pub fn open_for_phys_col(app: &App, phys_col: usize) -> Self {
        let view = app.view();
        let vis_pos = if app.table_focus == super::TableFocus::Header
            && view.col_order.get(app.cursor.1) == Some(&phys_col)
        {
            Some(app.cursor.1 + 1)
        } else {
            view.col_order.iter().position(|&c| c == phys_col).map(|p| p + 1)
        };
        let col_name = app
            .table
            .col_name(phys_col)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let col_label = match (vis_pos, col_name) {
            (Some(pos), Some(name)) => format!("${pos} {name}"),
            (Some(pos), None) => format!("${pos}"),
            (None, Some(name)) => format!("hidden #{} {name}", phys_col + 1),
            (None, None) => format!("hidden #{}", phys_col + 1),
        };
        let col_expr_ref = format_col_expr_ref(phys_col, &app.table, &view.col_order);
        Self::open_for_col(app, phys_col, col_label, col_expr_ref, None)
    }

    fn open_for_col(
        app: &App,
        phys_col: usize,
        col_label: String,
        col_expr_ref: Option<String>,
        return_to_cut: Option<Box<CutModalState>>,
    ) -> Self {
        let (summary, frequencies_pending) =
            initial_col_summary(&app.table, &app.view().row_indices, phys_col, col_label);
        let show_histogram = !summary.hist_bins.is_empty() && !summary.prefer_frequency;
        Self {
            row_role_control: None,
            summary,
            col_expr_ref,
            show_histogram,
            frequencies_pending,
            freq_sort_by_label: false,
            freq_sort_desc: true,
            freq_sorted: false,
            cursor: 0,
            scroll_offset: 0,
            selected_freq: BTreeSet::new(),
            selected_hist: BTreeSet::new(),
            search_active: false,
            search_query: String::new(),
            last_query: None,
            pre_search_cursor: None,
            status_msg: None,
            return_to_cut,
            pending_g: false,
        }
    }

    pub(super) fn sort_freq(&mut self) {
        self.freq_sorted = true;
        let selected_keys: std::collections::HashSet<(String, bool)> = self
            .selected_freq
            .iter()
            .filter_map(|&idx| {
                self.summary
                    .freq_top
                    .get(idx)
                    .map(|it| (it.label.clone(), matches!(it.filter_kind, FreqFilterKind::IsNa)))
            })
            .collect();
        let focused_key = self
            .summary
            .freq_top
            .get(self.cursor)
            .map(|it| (it.label.clone(), matches!(it.filter_kind, FreqFilterKind::IsNa)));

        let by_label = self.freq_sort_by_label;
        let desc = self.freq_sort_desc;
        let is_chrom = self.summary.is_chrom_col;
        self.summary.freq_top.sort_by(|a, b| {
            if by_label {
                let na_a = matches!(a.filter_kind, FreqFilterKind::IsNa);
                let na_b = matches!(b.filter_kind, FreqFilterKind::IsNa);
                match (na_a, na_b) {
                    (true, false) => return std::cmp::Ordering::Greater,
                    (false, true) => return std::cmp::Ordering::Less,
                    _ => {}
                }
                let ord = cmp_smart_label(&a.label, &b.label, is_chrom)
                    .then_with(|| b.count.cmp(&a.count));
                if desc { ord.reverse() } else { ord }
            } else {
                let ord = a
                    .count
                    .cmp(&b.count)
                    .then_with(|| cmp_smart_label(&b.label, &a.label, is_chrom));
                if desc { ord.reverse() } else { ord }
            }
        });

        self.selected_freq.clear();
        for (i, it) in self.summary.freq_top.iter().enumerate() {
            let key = (it.label.clone(), matches!(it.filter_kind, FreqFilterKind::IsNa));
            if selected_keys.contains(&key) {
                self.selected_freq.insert(i);
            }
        }
        if let Some(ref fk) = focused_key
            && let Some(pos) = self.summary.freq_top.iter().position(|it| {
                it.label == fk.0 && matches!(it.filter_kind, FreqFilterKind::IsNa) == fk.1
            })
        {
            self.cursor = pos;
        } else {
            self.cursor = self.cursor.min(self.summary.freq_top.len().saturating_sub(1));
        }
    }

    /// Returns the currently displayed slice of items (`hist_bins` or `freq_top`).
    pub fn active_items(&self) -> &[FreqItem] {
        if self.show_histogram {
            &self.summary.hist_bins
        } else {
            &self.summary.freq_top
        }
    }

    /// Returns the active multi-selection set corresponding to [`Self::active_items`].
    pub fn active_selected(&self) -> &BTreeSet<usize> {
        if self.show_histogram {
            &self.selected_hist
        } else {
            &self.selected_freq
        }
    }

    pub(super) fn active_selected_mut(&mut self) -> &mut BTreeSet<usize> {
        if self.show_histogram {
            &mut self.selected_hist
        } else {
            &mut self.selected_freq
        }
    }
}

/// Computes dimmed inline ghost completion for [`SummaryModalState`] `/` search.
pub(crate) fn summary_search_ghost(sum: &SummaryModalState) -> Option<(String, String)> {
    let items = sum.active_items();
    if items.is_empty() {
        return None;
    }
    let n = items.len();
    for step in 0..n {
        let idx = (sum.cursor + step) % n;
        if let Some(res) = literal_search_ghost(&sum.search_query, &items[idx].label) {
            return Some(res);
        }
    }
    None
}

pub(crate) fn handle_summary_modal_key(app: &mut App, key: KeyEvent) -> AppAction {
    let Mode::SummaryModal(mut sum) = std::mem::replace(&mut app.mode, Mode::Normal) else {
        return AppAction::Continue;
    };

    let plain = no_ctrl_alt(key);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    sum.status_msg = None;
    if plain && !sum.search_active
        && let Some(control) = sum.row_role_control.as_mut()
        && let Some(applied) =
            control.handle_record(key, &mut sum.status_msg, app, app.table.row_layout().metadata_count())
    {
        if !applied {
            app.mode = Mode::SummaryModal(sum);
        }
        return AppAction::Continue;
    }

    if sum.search_active {
        match key.code {
            KeyCode::Esc => {
                sum.search_active = false;
                if let Some(prev) = sum.pre_search_cursor.take() {
                    sum.cursor = prev.min(sum.active_items().len().saturating_sub(1));
                }
            }
            KeyCode::Enter => {
                sum.search_active = false;
                sum.pre_search_cursor = None;
                if !sum.search_query.is_empty() {
                    let q = sum.search_query.clone();
                    sum.last_query = Some(q.clone());
                    if !jump_summary_match(&mut sum, &q, true, true) {
                        sum.status_msg = Some("Pattern not found".to_string());
                    }
                }
            }
            KeyCode::Tab | KeyCode::Right if !ctrl => {
                if let Some((full, _)) = summary_search_ghost(&sum) {
                    sum.search_query = full;
                    let q = sum.search_query.clone();
                    jump_summary_match(&mut sum, &q, true, true);
                }
            }
            KeyCode::Down | KeyCode::Char('n' | 'N') if key.code == KeyCode::Down || ctrl => {
                if !sum.search_query.is_empty() {
                    let q = sum.search_query.clone();
                    jump_summary_match(&mut sum, &q, true, false);
                }
            }
            KeyCode::Up | KeyCode::Char('p' | 'P') if key.code == KeyCode::Up || ctrl => {
                if !sum.search_query.is_empty() {
                    let q = sum.search_query.clone();
                    jump_summary_match(&mut sum, &q, false, false);
                }
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                sum.search_query.clear();
            }
            _ if super::is_delete_prev_word_key(key) => {
                let end = sum.search_query.len();
                let start = prev_word_start(&sum.search_query, end);
                sum.search_query.truncate(start);
                if !sum.search_query.is_empty() {
                    let q = sum.search_query.clone();
                    jump_summary_match(&mut sum, &q, true, true);
                }
            }
            KeyCode::Backspace => {
                sum.search_query.pop();
                if !sum.search_query.is_empty() {
                    let q = sum.search_query.clone();
                    jump_summary_match(&mut sum, &q, true, true);
                }
            }
            KeyCode::Char(c) if plain => {
                sum.search_query.push(c);
                let q = sum.search_query.clone();
                jump_summary_match(&mut sum, &q, true, true);
            }
            _ => {}
        }
        let len = sum.active_items().len();
        clamp_list_scroll(&mut sum.cursor, &mut sum.scroll_offset, len, app.list_viewport_rows());
        app.mode = Mode::SummaryModal(sum);
        return AppAction::Continue;
    }

    let len = sum.active_items().len();
    if apply_list_motion(
        &mut sum.cursor,
        len,
        &mut sum.pending_g,
        key,
        app.list_viewport_rows(),
    ) {
        clamp_list_scroll(&mut sum.cursor, &mut sum.scroll_offset, len, app.list_viewport_rows());
        app.mode = Mode::SummaryModal(sum);
        return AppAction::Continue;
    }

    match key.code {
        KeyCode::F(5) if plain => {
            app.mode = Mode::SummaryModal(super::analysis::refresh_summary(app, sum));
        }
        KeyCode::Char('c') if plain => {
            app.last_table_edit = None;
            if let Err(error) = sum.change_frequencies(app) {
                sum.status_msg = Some(error);
                app.mode = Mode::SummaryModal(sum);
            }
        }
        KeyCode::Char('q') | KeyCode::Esc if plain => {
            if let Some(cut) = sum.return_to_cut {
                app.mode = Mode::CutModal(*cut);
            }
            // Otherwise return to Normal without touching HistoryStack.
        }
        KeyCode::Tab | KeyCode::BackTab | KeyCode::Char('t')
            if key.code != KeyCode::Char('t') || (plain && sum.row_role_control.is_some()) =>
        {
            if !sum.summary.hist_bins.is_empty() {
                if sum.show_histogram {
                    sum.show_frequencies(app);
                    if sum.freq_sorted {
                        sum.sort_freq();
                    }
                } else {
                    sum.show_histogram = true;
                }
                sum.cursor = 0;
                sum.scroll_offset = 0;
            }
            app.mode = Mode::SummaryModal(sum);
        }
        KeyCode::Char(' ') if plain => {
            let len = sum.active_items().len();
            if sum.cursor < len {
                let idx = sum.cursor;
                let set = sum.active_selected_mut();
                if !set.remove(&idx) {
                    set.insert(idx);
                }
            }
            app.mode = Mode::SummaryModal(sum);
        }
        KeyCode::Char('/') if plain => {
            sum.search_active = true;
            sum.pre_search_cursor = Some(sum.cursor);
            sum.search_query.clear();
            app.mode = Mode::SummaryModal(sum);
        }
        KeyCode::Char('n') if plain => {
            if let Some(q) = sum.last_query.clone() {
                if !jump_summary_match(&mut sum, &q, true, false) {
                    sum.status_msg = Some("Pattern not found".to_string());
                }
                let len = sum.active_items().len();
                clamp_list_scroll(&mut sum.cursor, &mut sum.scroll_offset, len, app.list_viewport_rows());
            }
            app.mode = Mode::SummaryModal(sum);
        }
        KeyCode::Char('N') if plain => {
            if let Some(q) = sum.last_query.clone() {
                if !jump_summary_match(&mut sum, &q, false, false) {
                    sum.status_msg = Some("Pattern not found".to_string());
                }
                let len = sum.active_items().len();
                clamp_list_scroll(&mut sum.cursor, &mut sum.scroll_offset, len, app.list_viewport_rows());
            }
            app.mode = Mode::SummaryModal(sum);
        }
        KeyCode::Char('s') if plain => {
            if !sum.show_histogram {
                sum.freq_sort_by_label = !sum.freq_sort_by_label;
                sum.freq_sort_desc = !sum.freq_sort_by_label;
                sum.sort_freq();
                let len = sum.active_items().len();
                clamp_list_scroll(&mut sum.cursor, &mut sum.scroll_offset, len, app.list_viewport_rows());
            }
            app.mode = Mode::SummaryModal(sum);
        }
        KeyCode::Char('S') if plain => {
            if !sum.show_histogram {
                sum.freq_sort_desc = !sum.freq_sort_desc;
                sum.sort_freq();
                let len = sum.active_items().len();
                clamp_list_scroll(&mut sum.cursor, &mut sum.scroll_offset, len, app.list_viewport_rows());
            }
            app.mode = Mode::SummaryModal(sum);
        }
        KeyCode::Char('y') if plain => {
            let items = sum.active_items();
            let mut out = String::from("Label\tCount\tPct\n");
            for it in items {
                let lbl = crate::sanitize_tsv_clipboard_cell(&it.label);
                out.push_str(&format!("{lbl}\t{}\t{:.1}%\n", it.count, it.pct));
            }
            let clip_res = app.copy_text_only(out);
            sum.status_msg = Some(ex::format_clipboard_status(
                clip_res,
                format!("{} items (TSV)", items.len()),
            ));
            app.mode = Mode::SummaryModal(sum);
        }
        KeyCode::Char('M') if plain => {
            let items = sum.active_items();
            let mut out = String::from("| Label | Count | Pct |\n| --- | ---: | ---: |\n");
            for it in items {
                let lbl = crate::sanitize_md_cell(&it.label);
                out.push_str(&format!("| {lbl} | {} | {:.1}% |\n", it.count, it.pct));
            }
            let clip_res = app.copy_text_only(out);
            sum.status_msg = Some(ex::format_clipboard_status(
                clip_res,
                format!("{} items (Markdown)", items.len()),
            ));
            app.mode = Mode::SummaryModal(sum);
        }
        KeyCode::Enter | KeyCode::Char('=' | '!') if plain => {
            if sum.return_to_cut.as_ref().is_some_and(|cut| cut.has_unapplied_columns(&app.view().col_order)) {
                sum.status_msg = Some("Unapplied columns · q to return to Cut, then apply or discard first".into());
                app.mode = Mode::SummaryModal(sum);
                return AppAction::Continue;
            }
            let exclude = key.code == KeyCode::Char('!');
            let items = sum.active_items();
            let selected = sum.active_selected();
            let kinds: Vec<&FreqFilterKind> = if !selected.is_empty() {
                selected
                    .iter()
                    .filter_map(|&idx| items.get(idx).map(|it| &it.filter_kind))
                    .collect()
            } else if let Some(item) = items.get(sum.cursor) {
                vec![&item.filter_kind]
            } else {
                Vec::new()
            };

            if kinds.is_empty() {
                app.mode = Mode::SummaryModal(sum);
                return AppAction::Continue;
            }

            let Some(ref col_expr_ref) = sum.col_expr_ref else {
                sum.status_msg = Some(
                    "Cannot drill down on hidden column without unique header".to_string(),
                );
                app.mode = Mode::SummaryModal(sum);
                return AppAction::Continue;
            };

            let expr = if exclude {
                build_exclude_filter(col_expr_ref, &kinds)
            } else {
                build_drilldown_filter(col_expr_ref, &kinds)
            };
            let mut next = app.view().clone();
            match next.push_drilldown(&app.table, expr) {
                Ok(()) => {
                    let rows = next.row_indices.len();
                    app.push_view(next);
                    if key.code == KeyCode::Enter {
                        // K and native headers have no role picker. Preserve the
                        // actual origin before handing focus to the data.
                        super::analysis::remember_summary(app, &sum);
                    }
                    app.table_focus = crate::tui::TableFocus::Data;
                    show_drilldown_status(app, key.code, rows);
                }
                Err(err) => {
                    sum.status_msg = Some(err.to_string());
                    app.mode = Mode::SummaryModal(sum);
                }
            }
        }
        _ => {
            app.mode = Mode::SummaryModal(sum);
        }
    }

    AppAction::Continue
}

fn jump_summary_match(
    sum: &mut SummaryModalState,
    query: &str,
    forward: bool,
    include_current: bool,
) -> bool {
    let items = if sum.show_histogram {
        &sum.summary.hist_bins
    } else {
        &sum.summary.freq_top
    };
    jump_matching_idx(
        items.len(),
        &mut sum.cursor,
        query,
        forward,
        include_current,
        |idx, matcher| matcher.matches(&items[idx].label),
    )
}

// ---------------------------------------------------------------------------
// GroupModalState (`:group`)
// ---------------------------------------------------------------------------

/// Active sort column inside [`GroupModalState`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GroupSortCol {
    Count,
    Group,
    Agg(usize),
}

/// Group-by aggregation modal state (`:group <col> [agg_col:fn,...]`).
#[derive(Debug, Clone, PartialEq)]
pub struct GroupModalState {
    pub summary: GroupSummary,
    pub(super) aggs: Vec<GroupAggSpec>,
    pub col_expr_ref: Option<String>,
    pub cursor: usize,
    pub scroll_offset: usize,
    pub selected_rows: BTreeSet<usize>,
    pub sort_col: GroupSortCol,
    pub sort_desc: bool,
    pub(super) sorted: bool,
    pub search_active: bool,
    pub search_query: String,
    pub last_query: Option<String>,
    pre_search_cursor: Option<usize>,
    pub status_msg: Option<String>,
    pending_g: bool,
}

impl GroupModalState {
    pub fn pending_g(&self) -> bool {
        self.pending_g
    }

    /// Computes group-by summary on `group_col` with optional `aggs` over `app.view().row_indices`.
    pub fn open(app: &App, group_col: usize, aggs: &[GroupAggSpec]) -> Self {
        let view = app.view();
        let vis_pos = view
            .col_order
            .iter()
            .position(|&c| c == group_col)
            .map(|p| p + 1);
        let col_name = app
            .table
            .col_name(group_col)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let group_label = match (vis_pos, col_name) {
            (Some(pos), Some(name)) => format!("${pos} {name}"),
            (Some(pos), None) => format!("${pos}"),
            (None, Some(name)) => format!("hidden #{} {name}", group_col + 1),
            (None, None) => format!("hidden #{}", group_col + 1),
        };
        let col_expr_ref = format_col_expr_ref(group_col, &app.table, &view.col_order);
        let summary =
            compute_group_summary(&app.table, &view.row_indices, group_col, group_label, aggs);
        Self {
            summary,
            aggs: aggs.to_vec(),
            col_expr_ref,
            cursor: 0,
            scroll_offset: 0,
            selected_rows: BTreeSet::new(),
            sort_col: GroupSortCol::Count,
            sort_desc: true,
            sorted: false,
            search_active: false,
            search_query: String::new(),
            last_query: None,
            pre_search_cursor: None,
            status_msg: None,
            pending_g: false,
        }
    }

    pub(super) fn sort_rows(&mut self) {
        self.sorted = true;
        let selected_keys: std::collections::HashSet<(bool, String)> = self
            .selected_rows
            .iter()
            .filter_map(|&idx| {
                self.summary
                    .rows
                    .get(idx)
                    .map(|r| (r.is_na, r.key.clone()))
            })
            .collect();
        let focused_key = self
            .summary
            .rows
            .get(self.cursor)
            .map(|r| (r.is_na, r.key.clone()));

        let col = self.sort_col;
        let desc = self.sort_desc;
        let is_chrom = self.summary.is_chrom_col;
        self.summary.rows.sort_by(|a, b| match col {
            GroupSortCol::Count => {
                let ord = a
                    .count
                    .cmp(&b.count)
                    .then_with(|| cmp_smart_label(&b.key, &a.key, is_chrom));
                if desc { ord.reverse() } else { ord }
            }
            GroupSortCol::Group => {
                match (a.is_na, b.is_na) {
                    (true, false) => return std::cmp::Ordering::Greater,
                    (false, true) => return std::cmp::Ordering::Less,
                    _ => {}
                }
                let ord = cmp_smart_label(&a.key, &b.key, is_chrom)
                    .then_with(|| b.count.cmp(&a.count));
                if desc { ord.reverse() } else { ord }
            }
            GroupSortCol::Agg(agg_idx) => {
                let av = a.aggs.get(agg_idx).copied().flatten();
                let bv = b.aggs.get(agg_idx).copied().flatten();
                match (av, bv) {
                    (Some(x), Some(y)) => {
                        let ord = x.total_cmp(&y).then_with(|| b.count.cmp(&a.count));
                        if desc { ord.reverse() } else { ord }
                    }
                    // Always place NA at the bottom regardless of asc/desc.
                    (Some(_), None) => std::cmp::Ordering::Less,
                    (None, Some(_)) => std::cmp::Ordering::Greater,
                    (None, None) => cmp_smart_label(&a.key, &b.key, is_chrom),
                }
            }
        });

        self.selected_rows.clear();
        for (i, r) in self.summary.rows.iter().enumerate() {
            if selected_keys.contains(&(r.is_na, r.key.clone())) {
                self.selected_rows.insert(i);
            }
        }
        if let Some(ref fk) = focused_key
            && let Some(pos) = self
                .summary
                .rows
                .iter()
                .position(|r| r.is_na == fk.0 && r.key == fk.1)
        {
            self.cursor = pos;
        } else {
            self.cursor = self.cursor.min(self.summary.rows.len().saturating_sub(1));
        }
    }
}

/// Computes dimmed inline ghost completion for [`GroupModalState`] `/` search.
pub(crate) fn group_search_ghost(grp: &GroupModalState) -> Option<(String, String)> {
    let rows = &grp.summary.rows;
    if rows.is_empty() {
        return None;
    }
    let n = rows.len();
    for step in 0..n {
        let idx = (grp.cursor + step) % n;
        if let Some(res) = literal_search_ghost(&grp.search_query, &rows[idx].key) {
            return Some(res);
        }
    }
    None
}

pub(crate) fn handle_group_modal_key(app: &mut App, key: KeyEvent) -> AppAction {
    let Mode::GroupModal(mut grp) = std::mem::replace(&mut app.mode, Mode::Normal) else {
        return AppAction::Continue;
    };

    let plain = no_ctrl_alt(key);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    grp.status_msg = None;

    if grp.search_active {
        match key.code {
            KeyCode::Esc => {
                grp.search_active = false;
                if let Some(prev) = grp.pre_search_cursor.take() {
                    grp.cursor = prev.min(grp.summary.rows.len().saturating_sub(1));
                }
            }
            KeyCode::Enter => {
                grp.search_active = false;
                grp.pre_search_cursor = None;
                if !grp.search_query.is_empty() {
                    let q = grp.search_query.clone();
                    grp.last_query = Some(q.clone());
                    if !jump_group_match(&mut grp, &q, true, true) {
                        grp.status_msg = Some("Pattern not found".to_string());
                    }
                }
            }
            KeyCode::Tab | KeyCode::Right if !ctrl => {
                if let Some((full, _)) = group_search_ghost(&grp) {
                    grp.search_query = full;
                    let q = grp.search_query.clone();
                    jump_group_match(&mut grp, &q, true, true);
                }
            }
            KeyCode::Down | KeyCode::Char('n' | 'N') if key.code == KeyCode::Down || ctrl => {
                if !grp.search_query.is_empty() {
                    let q = grp.search_query.clone();
                    jump_group_match(&mut grp, &q, true, false);
                }
            }
            KeyCode::Up | KeyCode::Char('p' | 'P') if key.code == KeyCode::Up || ctrl => {
                if !grp.search_query.is_empty() {
                    let q = grp.search_query.clone();
                    jump_group_match(&mut grp, &q, false, false);
                }
            }
            KeyCode::Char('u' | 'U') if ctrl => {
                grp.search_query.clear();
            }
            _ if super::is_delete_prev_word_key(key) => {
                let end = grp.search_query.len();
                let start = prev_word_start(&grp.search_query, end);
                grp.search_query.truncate(start);
                if !grp.search_query.is_empty() {
                    let q = grp.search_query.clone();
                    jump_group_match(&mut grp, &q, true, true);
                }
            }
            KeyCode::Backspace => {
                grp.search_query.pop();
                if !grp.search_query.is_empty() {
                    let q = grp.search_query.clone();
                    jump_group_match(&mut grp, &q, true, true);
                }
            }
            KeyCode::Char(c) if plain => {
                grp.search_query.push(c);
                let q = grp.search_query.clone();
                jump_group_match(&mut grp, &q, true, true);
            }
            _ => {}
        }
        let len = grp.summary.rows.len();
        clamp_list_scroll(&mut grp.cursor, &mut grp.scroll_offset, len, app.list_viewport_rows());
        app.mode = Mode::GroupModal(grp);
        return AppAction::Continue;
    }

    let len = grp.summary.rows.len();
    if apply_list_motion(
        &mut grp.cursor,
        len,
        &mut grp.pending_g,
        key,
        app.list_viewport_rows(),
    ) {
        clamp_list_scroll(&mut grp.cursor, &mut grp.scroll_offset, len, app.list_viewport_rows());
        app.mode = Mode::GroupModal(grp);
        return AppAction::Continue;
    }

    match key.code {
        KeyCode::Char('q') | KeyCode::Esc if plain => {
            // Return to Normal without modifying HistoryStack.
        }
        KeyCode::Char(' ') if plain => {
            if grp.cursor < len {
                let idx = grp.cursor;
                if !grp.selected_rows.remove(&idx) {
                    grp.selected_rows.insert(idx);
                }
            }
            app.mode = Mode::GroupModal(grp);
        }
        KeyCode::Char('s') if plain => {
            let n_aggs = grp.summary.agg_headers.len();
            grp.sort_col = match grp.sort_col {
                GroupSortCol::Count => {
                    grp.sort_desc = false;
                    GroupSortCol::Group
                }
                GroupSortCol::Group => {
                    grp.sort_desc = true;
                    if n_aggs > 0 {
                        GroupSortCol::Agg(0)
                    } else {
                        GroupSortCol::Count
                    }
                }
                GroupSortCol::Agg(i) => {
                    grp.sort_desc = true;
                    if i + 1 < n_aggs {
                        GroupSortCol::Agg(i + 1)
                    } else {
                        GroupSortCol::Count
                    }
                }
            };
            grp.sort_rows();
            clamp_list_scroll(&mut grp.cursor, &mut grp.scroll_offset, len, app.list_viewport_rows());
            app.mode = Mode::GroupModal(grp);
        }
        KeyCode::Char('S') if plain => {
            grp.sort_desc = !grp.sort_desc;
            grp.sort_rows();
            clamp_list_scroll(&mut grp.cursor, &mut grp.scroll_offset, len, app.list_viewport_rows());
            app.mode = Mode::GroupModal(grp);
        }
        KeyCode::Char('y') if plain => {
            let s = &grp.summary;
            let mut out = String::from("Group\tCount\tPct");
            for hdr in &s.agg_headers {
                out.push('\t');
                out.push_str(&crate::sanitize_tsv_clipboard_cell(hdr));
            }
            out.push('\n');
            for r in &s.rows {
                let key = crate::sanitize_tsv_clipboard_cell(&r.key);
                out.push_str(&format!("{key}\t{}\t{:.1}%", r.count, r.pct));
                for agg in &r.aggs {
                    out.push('\t');
                    match agg {
                        Some(v) => out.push_str(&format!("{v:.4}")),
                        None => out.push_str("NA"),
                    }
                }
                out.push('\n');
            }
            let clip_res = app.copy_text_only(out);
            grp.status_msg = Some(ex::format_clipboard_status(
                clip_res,
                format!("{} groups (TSV)", s.rows.len()),
            ));
            app.mode = Mode::GroupModal(grp);
        }
        KeyCode::Char('M') if plain => {
            let s = &grp.summary;
            let mut out = String::from("| Group | Count | Pct");
            for hdr in &s.agg_headers {
                out.push_str(" | ");
                out.push_str(&crate::sanitize_md_cell(hdr));
            }
            out.push_str(" |\n| --- | ---: | ---:");
            for _ in &s.agg_headers {
                out.push_str(" | ---:");
            }
            out.push_str(" |\n");
            for r in &s.rows {
                let k = crate::sanitize_md_cell(&r.key);
                out.push_str(&format!("| {k} | {} | {:.1}%", r.count, r.pct));
                for agg in &r.aggs {
                    out.push_str(" | ");
                    match agg {
                        Some(v) => out.push_str(&format!("{v:.4}")),
                        None => out.push_str("NA"),
                    }
                }
                out.push_str(" |\n");
            }
            let clip_res = app.copy_text_only(out);
            grp.status_msg = Some(ex::format_clipboard_status(
                clip_res,
                format!("{} groups (Markdown)", s.rows.len()),
            ));
            app.mode = Mode::GroupModal(grp);
        }
        KeyCode::Char('/') if plain => {
            grp.search_active = true;
            grp.pre_search_cursor = Some(grp.cursor);
            grp.search_query.clear();
            app.mode = Mode::GroupModal(grp);
        }
        KeyCode::Char('n') if plain => {
            if let Some(q) = grp.last_query.clone() {
                if !jump_group_match(&mut grp, &q, true, false) {
                    grp.status_msg = Some("Pattern not found".to_string());
                }
                clamp_list_scroll(&mut grp.cursor, &mut grp.scroll_offset, len, app.list_viewport_rows());
            }
            app.mode = Mode::GroupModal(grp);
        }
        KeyCode::Char('N') if plain => {
            if let Some(q) = grp.last_query.clone() {
                if !jump_group_match(&mut grp, &q, false, false) {
                    grp.status_msg = Some("Pattern not found".to_string());
                }
                clamp_list_scroll(&mut grp.cursor, &mut grp.scroll_offset, len, app.list_viewport_rows());
            }
            app.mode = Mode::GroupModal(grp);
        }
        KeyCode::Enter | KeyCode::Char('=' | '!') if plain => {
            let exclude = key.code == KeyCode::Char('!');
            let owned_kinds: Vec<FreqFilterKind> = if !grp.selected_rows.is_empty() {
                grp.selected_rows
                    .iter()
                    .filter_map(|&idx| grp.summary.rows.get(idx))
                    .map(super::analysis::group_kind)
                    .collect()
            } else if let Some(row) = grp.summary.rows.get(grp.cursor) {
                vec![super::analysis::group_kind(row)]
            } else {
                Vec::new()
            };
            if owned_kinds.is_empty() {
                app.mode = Mode::GroupModal(grp);
                return AppAction::Continue;
            }
            let Some(ref col_expr_ref) = grp.col_expr_ref else {
                grp.status_msg = Some(
                    "Cannot drill down on hidden column without unique header".to_string(),
                );
                app.mode = Mode::GroupModal(grp);
                return AppAction::Continue;
            };
            let kind_refs: Vec<&FreqFilterKind> = owned_kinds.iter().collect();
            let expr = if exclude {
                build_exclude_filter(col_expr_ref, &kind_refs)
            } else {
                build_drilldown_filter(col_expr_ref, &kind_refs)
            };
            let mut next = app.view().clone();
            match next.push_drilldown(&app.table, expr) {
                Ok(()) => {
                    let rows = next.row_indices.len();
                    app.push_view(next);
                    app.table_focus = crate::tui::TableFocus::Data;
                    if key.code == KeyCode::Enter {
                        super::analysis::remember_group(app, &grp);
                    }
                    show_drilldown_status(app, key.code, rows);
                }
                Err(err) => {
                    grp.status_msg = Some(err.to_string());
                    app.mode = Mode::GroupModal(grp);
                }
            }
        }
        _ => {
            app.mode = Mode::GroupModal(grp);
        }
    }

    AppAction::Continue
}

fn show_drilldown_status(app: &mut App, key: KeyCode, rows: usize) {
    let verb = if key == KeyCode::Char('!') { "Excluded" } else { "Drill-down" };
    let hint = if key == KeyCode::Enter { " · q return to summary" } else { "" };
    app.status_msg = Some(format!("{verb} depth {}: {rows} rows{hint}", app.history.drilldown_depth()));
}

fn jump_group_match(
    grp: &mut GroupModalState,
    query: &str,
    forward: bool,
    include_current: bool,
) -> bool {
    let rows = &grp.summary.rows;
    jump_matching_idx(
        rows.len(),
        &mut grp.cursor,
        query,
        forward,
        include_current,
        |idx, matcher| matcher.matches(&rows[idx].key),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::table::{DataTable, LoadOptions};
    use crate::tui::{App, Mode};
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
    fn disabled_filter_tracks_renamed_column_even_when_name_is_reused() {
        let mut app = App::new(make_table(b"a\tb\n1\t9\n2\t1\n"), None, None);
        app.apply_filter_expr("$a == 1".into()).unwrap();
        for event in [key('F'), key(' '), enter()] { app.handle_key(event); }
        app.commit_header_rename(0, "old".into()).unwrap();
        app.commit_header_rename(1, "a".into()).unwrap();
        assert!(!app.view().filter_rules[0].enabled);
        for event in [key('F'), key(' '), enter()] { app.handle_key(event); }
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
        assert_eq!(app.view().filter_rules[0].expr, "$old == 1");
    }

    fn duplicate_filter_with_hidden_target() -> App {
        let mut app = App::new(make_table(b"a\ta\tb\n1\t9\t2\n2\t1\t1\n"), None, None);
        app.apply_filter_expr("$1 == 1".into()).unwrap();
        for event in [key('F'), key(' '), enter()] {
            app.handle_key(event);
        }
        ex::execute_ex_command(&mut app, "cut b").unwrap();
        app
    }

    #[test]
    fn suspended_rule_tracks_filter_clipboard_undo_and_explicit_replacement() {
        let mut app = duplicate_filter_with_hidden_target();
        for ch in "Fyyp".chars() { app.handle_key(key(ch)); }
        let Mode::FilterModal(fm) = &app.mode else { panic!() };
        assert!(fm.suspended.get(0).is_some() && fm.suspended.get(1).is_some());
        // Replace only the copy using exactly the original text, now targeting b.
        for ch in "S$1 == 1".chars() { app.handle_key(key(ch)); }
        if matches!(&app.mode, Mode::FilterModal(fm) if fm.autocomplete.is_some()) {
            app.handle_key(esc());
        }
        app.handle_key(esc());
        app.handle_key(key('u'));
        let Mode::FilterModal(fm) = &app.mode else { panic!() };
        assert!(fm.suspended.get(1).is_some());
        app.handle_key(ctrl('r'));
        app.handle_key(key(' '));
        let Mode::FilterModal(fm) = &app.mode else { panic!() };
        assert!(fm.suspended.get(0).is_some() && fm.suspended.get(1).is_none());
        assert_eq!(fm.rules[0].expr, fm.rules[1].expr);
        assert!(fm.rules[1].enabled && !fm.rules[0].enabled);
        assert_eq!(fm.preview_match_count, Some(1));
        app.handle_key(ctrl('s'));
        assert_eq!(app.view().row_indices.as_ref(), &[1]);
        app.handle_key(key('+'));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1]);
        assert_eq!(app.view().filter_rules.len(), 1);
        assert!(app.view().suspended_filters.get(0).is_some());
    }

    #[test]
    fn suspended_rule_cannot_run_after_more_cuts_or_history_eviction() {
        let mut app = duplicate_filter_with_hidden_target();
        for i in 0..20 {
            ex::execute_ex_command(&mut app, if i % 2 == 0 { "pin 1" } else { "unpin" }).unwrap();
        }
        for _ in 0..20 { app.handle_key(key('u')); }
        ex::execute_ex_command(&mut app, "cut b,b").unwrap();
        app.handle_key(key('F'));
        app.handle_key(key(' '));
        let Mode::FilterModal(fm) = &app.mode else { panic!() };
        assert!(!fm.rules[0].enabled);
        assert_eq!(fm.rules[0].expr, "$1 == 1");
        assert_eq!(fm.preview_match_count, Some(2));
        app.handle_key(ctrl('s'));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1]);
        assert_eq!(app.view().filter_rules[0].expr, "$1 == 1");
        // The original field has returned at visible position 2.
        ex::execute_ex_command(&mut app, "cut b,a").unwrap();
        assert!(app.view().suspended_filters.get(0).is_none());
        app.handle_key(key('u'));
        assert!(app.view().suspended_filters.get(0).is_some());
        app.handle_key(ctrl('r'));
        for event in [key('F'), key(' '), enter()] { app.handle_key(event); }
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
    }

    #[test]
    fn disabled_filter_references_survive_header_stripping_and_new_roles() {
        use crate::tui::row_roles::RowRole;
        for strip in [false, true] {
            let mut app = App::new(make_table(b"a\tb\nb\ta\n1\t9\n2\t1\n"), None, None);
            app.apply_filter_expr("$a == 1".into()).unwrap();
            for event in [key('F'), key(' '), enter()] { app.handle_key(event); }
            if strip {
                app.delete_front_matter_and_rows(false, true, None);
            } else {
                app.apply_row_role(1, RowRole::Header).unwrap();
                app.handle_key(key('j'));
            }
            for event in [key('F'), key(' '), enter()] { app.handle_key(event); }
            assert_eq!(app.view().row_indices.len(), 1);
            assert_eq!(app.table.cell(app.view().row_indices[0] as usize, 0), "1");
        }
    }

    #[test]
    fn suspended_filter_does_not_accept_a_reused_slot_after_role_change() {
        use crate::tui::row_roles::RowRole;
        for expr in ["$3 == 1", "$NF == 1", "$0 == 1", "$1 == 1 && $0 == 1", "$* ~ /1/"] {
            let mut app = App::new(make_table(b"a\tb\told\nH1\tH2\n1\t2\n2\t3\n"), None, None);
            app.apply_filter_expr(expr.into()).unwrap();
            for event in [key('F'), key(' '), enter()] { app.handle_key(event); }
            app.apply_row_role(1, RowRole::Header).unwrap();
            app.handle_key(key('j'));
            app.handle_key(key(' '));
            app.open_marked_rows().unwrap();
            ex::execute_ex_command(&mut app, "addcol replacement = 1").unwrap();
            assert!(app.pop_filter_or_drilldown());
            ex::execute_ex_command(&mut app, "cut 2,1,3").unwrap();
            ex::execute_ex_command(&mut app, "cut 2,1,3").unwrap();
            for event in [key('F'), key(' '), enter()] { app.handle_key(event); }
            assert!(!app.view().filter_rules[0].enabled);
            assert_eq!(app.view().filter_rules[0].expr, expr);
            assert_eq!(app.view().row_indices.as_ref(), &[0, 1]);
        }
    }

    #[test]
    fn suspended_last_field_only_needs_the_same_last_field() {
        let mut app = App::new(make_table(b"id\tattr\nA\tk=1\nB\tk=2\n"), None, None);
        app.apply_filter_expr("$NF ~ /k=1/".into()).unwrap();
        for event in [key('F'), key(' '), enter(), key(' ')] { app.handle_key(event); }
        app.open_marked_rows().unwrap();
        ex::execute_ex_command(&mut app, "unpack +attr:k").unwrap();
        assert!(app.pop_filter_or_drilldown());
        assert!(app.view().suspended_filters.get(0).is_some());
        ex::execute_ex_command(&mut app, "cut attr").unwrap();
        for event in [key('F'), key(' '), enter()] { app.handle_key(event); }
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
        assert_eq!(app.view().filter_rules[0].expr, "$NF ~ /k=1/");
    }

    #[test]
    fn suspended_mixed_scope_recovers_on_full_projection_restore() {
        let mut app = App::new(make_table(b"a\ta\tb\n1\t9\t2\n2\t1\t1\n"), None, None);
        app.apply_filter_expr("$1 == 1 && $0 == 2".into()).unwrap();
        for event in [key('F'), key(' '), enter()] { app.handle_key(event); }
        ex::execute_ex_command(&mut app, "cut b").unwrap();
        assert!(app.view().suspended_filters.get(0).is_some());
        for event in [key('_'), key(' '), key('j'), key(' '), enter()] { app.handle_key(event); }
        assert_eq!(app.view().col_order, [0, 1, 2]);
        for event in [key('F'), key(' '), enter()] { app.handle_key(event); }
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
    }

    #[test]
    fn marked_append_cannot_shadow_an_existing_name_with_generated_padding() {
        for cmd in ["unpack +attr:k", "addcol! added = 1"] {
            let mut app = App::new(make_table(b"col_3\tattr\nA\tk=1\tB\nB\tk=2\tA\n"), None, None);
            ex::execute_ex_command(&mut app, "cut 3,1,2").unwrap();
            app.apply_filter_expr("$col_3 == A".into()).unwrap();
            assert_eq!(app.view().row_indices.as_ref(), &[0]);
            app.handle_key(key(' '));
            app.open_marked_rows().unwrap();
            ex::execute_ex_command(&mut app, cmd).unwrap();
            assert!(app.pop_filter_or_drilldown());
            assert_eq!(app.view().row_indices.as_ref(), &[0], "{cmd}");
            app.handle_key(key('u'));
            app.handle_key(ctrl('r'));
            app.refresh_view().unwrap();
            assert_eq!(app.view().row_indices.as_ref(), &[0], "{cmd}");
        }
    }

    #[test]
    fn disabled_duplicate_filter_waits_for_its_own_column() {
        let mut app = duplicate_filter_with_hidden_target();
        app.handle_key(key('F'));
        app.handle_key(key(' '));
        let Mode::FilterModal(fm) = &app.mode else { panic!() };
        assert!(!fm.rules[0].enabled);
        assert!(fm.status_msg.is_some());
        app.handle_key(esc());
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1]);
        ex::execute_ex_command(&mut app, "cut b,a").unwrap();
        for event in [key('F'), key(' '), enter()] { app.handle_key(event); }
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
    }

    #[test]
    fn cut_modal_dd_p_reorders_columns_and_rewrites_existing_filter() {
        let t = make_table(b"chrom\tpos\tmaf\n1\t10\t0.5\n2\t20\t0.1\n");
        let mut app = App::new(t, None, None);
        app.apply_filter_expr("$3 > 0.2".into()).unwrap(); // $3 is maf
        app.handle_key(key('C')); // open CutModal (Top [INPUT] default)
        app.handle_key(esc()); // drop to Bottom [LIST / REORDER]
        app.handle_key(key('j'));
        app.handle_key(key('j')); // cursor on maf (row 2)
        app.handle_key(key('d'));
        app.handle_key(key('d')); // cut maf
        app.handle_key(key('g'));
        app.handle_key(key('g')); // top
        app.handle_key(key('P')); // paste before chrom -> [maf, chrom, pos]
        app.handle_key(enter());
        assert_eq!(app.view().col_order, vec![2, 0, 1]);
        assert_eq!(app.view().filter_rules[0].expr, "$maf > 0.2"); // auto-rewritten!
    }

    #[test]
    fn summary_modal_k_drills_down_in_layers_and_q_pops_back() {
        let t = make_table(b"gene\tcall\nMTOR\tsomatic\nMTOR\tgermline\nTP73\tgermline\n");
        let mut app = App::new(t, None, None);
        app.handle_key(key('K')); // open SummaryModal on gene
        app.handle_key(enter()); // layer 1: MTOR (2 rows)
        assert_eq!(app.view().row_indices.len(), 2);
        app.handle_key(key('l')); // move to call col
        app.handle_key(key('K')); // open SummaryModal on call
        app.handle_key(enter()); // layer 2: top call (1 row)
        assert_eq!(app.view().row_indices.len(), 1);
        app.handle_key(key('q')); // pop layer 2 -> 2 rows
        assert_eq!(app.view().row_indices.len(), 2);
        assert!(matches!(&app.mode, Mode::SummaryModal(s) if s.summary.phys_col == 1));
        app.handle_key(key('q')); // close the refreshed call summary
        app.handle_key(key('u')); // undo accidental q -> back to layer 2 (1 row)
        assert_eq!(app.view().row_indices.len(), 1);
        app.handle_key(ctrl('r')); // Ctrl+r re-pops -> 2 rows
        assert_eq!(app.view().row_indices.len(), 2);
        app.handle_key(key('q')); // pop layer 1 -> 3 rows
        assert_eq!(app.view().row_indices.len(), 3);
        assert!(matches!(&app.mode, Mode::SummaryModal(s) if s.summary.phys_col == 0));
    }

    #[test]
    fn complete_columns_shows_wysiwyg_indices_hidden_cols_and_samples() {
        let t = make_table(
            b"gene\tdup\tmy-col\tdup\thidden_score\nMTOR\t1\ta\t2\t0.9\nTP53\tNA\tb\t3\t0.8\nMTOR\t4\tc\t5\t0.7\nBRAF\t6\td\t7\t0.6\n",
        );
        let mut view = TableView::initial(&t);
        // Reorder to [my-col (2), dup (3), gene (0)], hiding dup (1) and hidden_score (4)
        view.apply_col_order(&t, vec![2, 3, 0]).unwrap();

        let all = complete_columns("", &t, &view);
        assert_eq!(all.len(), 6);
        assert_eq!(all[0].insert_text, "${my-col}");
        assert!(all[0].display_label.starts_with("$1 "));
        assert_eq!(all[0].sample_preview, "a, b, c");

        // Duplicate header visible at $2 must insert positional $2
        assert_eq!(all[1].insert_text, "$2");
        assert!(all[1].display_label.starts_with("$2 "));

        // Unique simple header at $3 inserts $gene
        assert_eq!(all[2].insert_text, "$gene");
        assert!(all[2].display_label.starts_with("$3 "));
        assert_eq!(all[2].sample_preview, "MTOR, TP53, BRAF");

        // Hidden unique column shows hidden #5 and inserts $hidden_score (never $N)
        assert_eq!(all[3].insert_text, "$hidden_score");
        assert!(all[3].display_label.contains("hidden #5"));
        assert_eq!(all[3].sample_preview, "0.9, 0.8, 0.7");

        // Last-col $NF and whole-row $0 appear at the end when query is empty, and at the top when queried
        assert_eq!(all[4].insert_text, "$NF");
        assert!(all[4].display_label.starts_with("$NF (last:"));
        assert_eq!(all[5].insert_text, "$0");
        assert_eq!(all[5].display_label, "$0 (any visible col)");
        let zero_hits = complete_columns("0", &t, &view);
        assert_eq!(zero_hits[0].insert_text, "$0");

        // Filtered query
        let hits = complete_columns("score", &t, &view);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].insert_text, "$hidden_score");
    }

    #[test]
    fn filter_modal_normal_insert_autocomplete_ctrl_rw_undo_and_esc() {
        let t = make_table(b"gene\tmaf\nMTOR\t0.5\nTP53\t0.1\nBRAF\t0.3\n");
        let mut app = App::new(t, None, None);

        // Move cursor to maf column (col 1)
        app.handle_key(key('l'));
        app.handle_key(key('F'));
        match app.mode {
            Mode::FilterModal(ref fm) => {
                assert_eq!(fm.edit_mode, FilterEditMode::Insert);
                assert_eq!(fm.rules.len(), 1);
            }
            _ => panic!("expected FilterModal"),
        }

        // First Esc hides the ambient Starters popup (staying in Insert), second Esc switches
        // Insert -> Normal, third Esc closes modal without touching history!
        app.handle_key(esc());
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm) if fm.edit_mode == FilterEditMode::Insert && fm.autocomplete.is_none()
        ));
        app.handle_key(esc());
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm) if fm.edit_mode == FilterEditMode::Normal
        ));
        app.handle_key(esc());
        assert!(matches!(app.mode, Mode::Normal));
        assert!(!app.history.can_undo());

        // Re-open FilterModal (already starts in Insert mode on empty rule)
        app.handle_key(key('F'));
        // Type '$' to trigger autocomplete, then 'g', Tab to accept $gene
        app.handle_key(key('$'));
        app.handle_key(key('g'));
        app.handle_key(tab()); // accepts $gene from autocomplete (stays in Insert)
        for c in " == \"MTOR\"".chars() {
            app.handle_key(key(c));
        }

        // Esc in Insert mode MUST return to modal Normal mode, NOT close modal!
        app.handle_key(esc());
        match app.mode {
            Mode::FilterModal(ref fm) => {
                assert_eq!(fm.edit_mode, FilterEditMode::Normal);
                assert_eq!(fm.syntax_status, Ok(()));
            }
            _ => panic!("Esc in Insert mode must stay in FilterModal Normal mode"),
        }

        // Duplicate with yy + p, then toggle disabled with Space, then delete with dd
        app.handle_key(key('y'));
        app.handle_key(key('y'));
        app.handle_key(key('p'));
        app.handle_key(key(' ')); // disable rule 1
        app.handle_key(key('d'));
        app.handle_key(key('d')); // delete rule 1

        // Add a second rule using Ctrl+r Ctrl+w (active main-table cursor col = $maf)
        app.handle_key(key('o'));
        app.handle_key(ctrl('r'));
        app.handle_key(ctrl('w'));
        for c in " > 0.2".chars() {
            app.handle_key(key(c));
        }
        // Invalid syntax check while trailing operator present
        app.handle_key(key(' '));
        app.handle_key(key('&'));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert!(fm.syntax_status.is_err());
        }
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        app.handle_key(esc()); // back to modal Normal mode

        // Buffer undo/redo check: dd then u restores
        app.handle_key(key('d'));
        app.handle_key(key('d'));
        app.handle_key(key('u'));

        // Enter in Normal mode applies both rules ($gene == "MTOR" && $maf > 0.2)
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.len(), 1);
        assert!(app.history.can_undo());
    }

    #[test]
    fn cut_modal_visual_commands_k_summary_and_ambiguous_hide_guard() {
        let t = make_table(b"dup\tpos\tdup\n1\t10\t2\n3\t20\t4\n");
        let mut app = App::new(t, None, None);
        app.apply_filter_expr("$1 == \"1\"".into()).unwrap();

        // Open CutModal -> Esc to Bottom [LIST] and try hiding $1 (duplicate header 'dup') -> rejected cleanly!
        app.handle_key(key('C'));
        app.handle_key(esc());
        app.handle_key(key(' ')); // uncheck row 0 (dup #1)
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::CutModal(_)));
        assert_eq!(app.view().col_order, vec![0, 1, 2]); // unchanged

        // :all re-checks all; :invert unchecks all; :all restores
        app.handle_key(key(':'));
        for c in "all".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        app.handle_key(key(':'));
        for c in "invert".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        app.handle_key(key(':'));
        for c in "all".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());

        // Search '/pos' + Enter moves cursor to row 1 (pos)
        app.handle_key(key('/'));
        for c in "pos".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());

        // Press K inside CutModal -> opens SummaryModal on pos, q returns to CutModal
        app.handle_key(key('K'));
        assert!(matches!(app.mode, Mode::SummaryModal(_)));
        app.handle_key(key('q'));
        assert!(matches!(app.mode, Mode::CutModal(_)));

        // Visual Line V + Space unchecks pos cleanly and Enter applies (rewriting $1 -> $1)
        app.handle_key(key('V'));
        app.handle_key(key(' '));
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![0, 2]);
    }

    #[test]
    fn cut_summary_keeps_spec_chip_and_hidden_column_drafts() {
        for action in [enter(), key('='), key('!')] {
            for draft in ["spec", "chip", "register"] {
                let mut app = App::new(make_table(b"id\tgroup\tattr\n1\tA\tx\n2\tB\ty\n"), None, None);
                ex::execute_ex_command(&mut app, "cut 1,2").unwrap();
                app.handle_key(key('C'));
                if draft == "register" {
                    for event in [esc(), key('G'), key('d'), key('d')] {
                        app.handle_key(event);
                    }
                } else {
                    if draft == "spec" {
                        app.handle_key(esc());
                        app.handle_key(key('S'));
                    }
                    for ch in "id,attr".chars() { app.handle_key(key(ch)); }
                    app.handle_key(if draft == "spec" { esc() } else { ctrl('l') });
                }
                let before = app.mode.clone();
                let history = app.history.step_position();
                app.handle_key(key('K'));
                app.handle_key(action);
                assert!(matches!(&app.mode, Mode::SummaryModal(s)
                    if s.status_msg.as_deref().is_some_and(|msg| msg.contains("Unapplied"))), "{draft}");
                app.handle_key(key('q'));
                assert_eq!(app.mode, before);
                assert_eq!(app.history.step_position(), history);
            }
        }
    }

    #[test]
    fn clean_cut_drilldown_returns_to_the_field_in_the_current_projection() {
        let mut app = App::new(make_table(b"id\tgroup\tattr\n1\tA\tx\n2\tB\ty\n3\tA\tz\n"), None, None);
        for event in [key('C'), esc(), key('j'), key('K'), enter()] {
            app.handle_key(event);
        }
        assert_eq!(app.view().row_indices.as_ref(), &[0, 2]);
        ex::execute_ex_command(&mut app, "cut group,id,id").unwrap();
        app.handle_key(key('q'));
        app.handle_key(key('c'));
        assert!(matches!(&app.mode, Mode::SummaryModal(s) if s.return_to_cut.is_some()));
        app.handle_key(esc());
        let Mode::CutModal(cut) = &app.mode else { panic!("missing checklist") };
        assert_eq!(cut.mode, CutModalMode::Checklist);
        assert_eq!(cut.items[cut.cursor].phys_col, 1);
        assert_eq!(cut.chips, [1, 0, 0]);
        let before = app.history.step_position();
        app.handle_key(enter());
        assert_eq!(app.history.step_position(), before);
        assert_eq!(app.view().col_order, [1, 0, 0]);
    }

    #[test]
    fn frequency_edit_and_refresh_keep_explicit_sort_and_follow_the_replacement() {
        let mut app = App::new(make_table(b"group\nB\nA\nB\nC\n"), None, None);
        for event in [key('K'), key('s'), key('c'), key('Z'), enter()] {
            app.handle_key(event);
        }
        for step in [None, Some(KeyCode::F(5)), Some(KeyCode::Enter)] {
            if let Some(code) = step {
                app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
                if code == KeyCode::Enter {
                    assert_eq!(app.view().row_indices.as_ref(), &[0, 2]);
                    app.handle_key(key('q'));
                }
            }
            let Mode::SummaryModal(s) = &app.mode else { panic!("expected summary") };
            assert_eq!(s.active_items().iter().map(|i| i.label.as_str()).collect::<Vec<_>>(), ["A", "C", "Z"]);
            assert_eq!(s.active_items()[s.cursor].label, "Z");
            assert!(s.freq_sorted && s.freq_sort_by_label);
        }
    }

    #[test]
    fn frequency_edit_preserves_header_origin_on_commit_unchanged_and_cancel() {
        for opener in [enter(), key('K')] {
            for (value, finish) in [('Z', enter()), ('A', enter()), ('Z', esc())] {
                let mut app = App::new(make_table(b"id\tgroup\n1\tA\n2\tB\n3\tA\n"), None, None);
                ex::execute_ex_command(&mut app, "cut id,group,group").unwrap();
                for event in [key('l'), key('l'), key('k'), opener, key('c'), key(value), finish] {
                    app.handle_key(event);
                }
                assert_eq!(app.table_focus, super::super::TableFocus::Header);
                assert_eq!(app.cursor, (0, 2));
                app.handle_key(enter());
                assert_eq!(app.history.drilldown_depth(), 1);
                assert_eq!(app.view().row_indices.as_ref(), &[0, 2]);
                app.handle_key(key('q'));
                let Mode::SummaryModal(summary) = &app.mode else { panic!("expected summary") };
                assert_eq!(summary.row_role_control.is_some(), opener == enter());
                assert_eq!(app.table_focus, super::super::TableFocus::Header);
                assert_eq!(app.cursor, (0, 2));
            }
        }
    }

    #[test]
    fn frequency_edit_warns_if_new_value_is_outside_top_500() {
        let mut data = String::from("group\n");
        for i in 0..501 {
            data.push_str(&format!("k{i:03}\n"));
        }
        let mut app = App::new(make_table(data.as_bytes()), None, None);
        for event in [key('K'), key('j'), key('j'), key('c'), key('z'), enter()] {
            app.handle_key(event);
        }
        let Mode::SummaryModal(summary) = &app.mode else { panic!("expected summary") };
        assert_eq!(summary.cursor, 2);
        assert!(summary.status_msg.as_deref().unwrap().contains("New value not listed"));
        assert_eq!(app.table.cell(2, 0), "z");
    }

    #[test]
    fn frequency_edit_warns_about_records_that_left_the_filter() {
        let mut app = App::new(make_table(b"group\nB\nA\nB\nC\n"), None, None);
        app.apply_filter_expr("$group != Z".into()).unwrap();
        for event in [key('K'), key('s'), key('c'), key('Z'), enter()] {
            app.handle_key(event);
        }
        let Mode::SummaryModal(s) = &app.mode else { panic!("expected summary") };
        assert!(s.status_msg.as_deref().unwrap().contains("2 edited rows outside"));
        assert!(s.status_msg.as_deref().unwrap().contains("New value not listed"));
        assert_eq!(s.cursor, 1);
        assert_eq!(app.view().row_indices.as_ref(), &[1, 3]);
        app.handle_key(key('q'));
        app.handle_key(key('u'));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1, 2, 3]);
    }

    #[test]
    fn cut_summary_requires_resolving_unapplied_columns_before_drilling_down() {
        for action in [enter(), key('='), key('!')] {
            let mut app = App::new(make_table(b"id\tgroup\n1\tA\n2\tB\n"), None, None);
            for event in [key('C'), esc(), key(' '), key('j'), key('K'), action] {
                app.handle_key(event);
            }
            assert!(matches!(&app.mode, Mode::SummaryModal(s)
                if s.status_msg.as_deref().is_some_and(|msg| msg.contains("Unapplied"))));
            assert_eq!(app.history.drilldown_depth(), 0);
            app.handle_key(key('q'));
            assert!(matches!(&app.mode, Mode::CutModal(c) if !c.items[0].visible));
            app.handle_key(enter());
            assert_eq!(app.view().col_order, [1]);
        }
        let mut app = App::new(make_table(b"id\tgroup\n1\tA\n2\tB\n"), None, None);
        for event in [key('C'), esc(), key('j'), key('K'), enter()] {
            app.handle_key(event);
        }
        assert_eq!(app.history.drilldown_depth(), 1);
        assert_eq!(app.view().row_indices.len(), 1);
    }

    #[test]
    fn summary_and_group_preserve_initial_and_explicit_count_tie_order() {
        for command in ["stat group", "group group"] {
            for manual in [false, true] {
                let t = make_table(b"id\tgroup\n1\texon2\n2\texon10\n3\texon2\n4\texon10\n");
                let mut app = App::new(t, None, None);
                ex::execute_ex_command(&mut app, command).unwrap();
                if manual {
                    app.handle_key(key('s'));
                    app.handle_key(key('s'));
                }
                let labels = |app: &App| -> Vec<String> {
                    match &app.mode {
                        Mode::SummaryModal(s) => s.active_items().iter().map(|i| i.label.clone()).collect(),
                        Mode::GroupModal(g) => g.summary.rows.iter().map(|r| r.key.clone()).collect(),
                        _ => panic!("expected report"),
                    }
                };
                let before = labels(&app);
                app.handle_key(enter());
                app.handle_key(key('q'));
                assert_eq!(labels(&app), before, "{command}, manual={manual}");
            }
        }
    }

    #[test]
    fn summary_modal_histogram_tab_toggle_and_multiselect_drilldown() {
        let mut tsv = String::from("val\n");
        for i in 0..20 {
            tsv.push_str(&format!("{}.5\n", i));
        }
        tsv.push_str("NA\n");
        let t = make_table(tsv.as_bytes());
        let mut app = App::new(t, None, None);

        app.handle_key(key('K'));
        // Default on continuous numeric column is histogram bins; Tab switches to freq_top and back
        if let Mode::SummaryModal(ref s) = app.mode {
            assert!(s.show_histogram);
            assert!(s.frequencies_pending);
            assert!(s.summary.freq_top.is_empty());
        }
        app.handle_key(tab());
        if let Mode::SummaryModal(ref s) = app.mode {
            assert!(!s.show_histogram);
            assert!(!s.frequencies_pending);
            assert_eq!(s.summary.unique_count, 20);
            assert_eq!(s.summary.freq_top.len(), 21);
        }
        app.handle_key(key('s'));
        let Mode::SummaryModal(s) = &app.mode else { panic!("expected frequencies") };
        let sorted_items = s.summary.freq_top.clone();
        app.handle_key(tab());
        if let Mode::SummaryModal(ref s) = app.mode {
            assert!(s.show_histogram);
        }

        // Select first bin [0.5, 2.4) (2 rows) and last bin [17.6, 19.5] (2 rows)
        app.handle_key(key(' '));
        app.handle_key(key('G'));
        app.handle_key(key(' '));
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.len(), 4);

        // Return to the same bins, Tab to freq_top and drill down on <NA>
        app.handle_key(key('q'));
        assert_eq!(app.view().row_indices.len(), 21);
        let Mode::SummaryModal(summary) = &app.mode else { panic!("expected histogram") };
        assert!(summary.show_histogram);
        assert_eq!(summary.selected_hist.len(), 2);
        assert!(summary.selected_hist.contains(&summary.cursor));
        app.handle_key(tab()); // switch to freq_top, then search '/<NA>' and drill down
        assert!(matches!(&app.mode, Mode::SummaryModal(s) if s.summary.freq_top == sorted_items));
        app.handle_key(key('/'));
        for c in "<NA>".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter()); // commit search -> cursor on <NA>
        app.handle_key(enter()); // drill down -> is_na($val)
        assert_eq!(app.view().row_indices.len(), 1);
        assert_eq!(app.view().filter_rules[0].expr, "is_na($val)");

        // Discrete integer column (e.g. chrom 1..22 + X) defaults to Frequency Top-500,
        // and Tab switches to clean integer-edge histogram bins.
        let mut chrom_tsv = String::from("chrom\n");
        for i in 1..=22 {
            chrom_tsv.push_str(&format!("{i}\n"));
        }
        chrom_tsv.push_str("X\n");
        let mut chrom_app = App::new(make_table(chrom_tsv.as_bytes()), None, None);
        chrom_app.handle_key(key('K'));
        if let Mode::SummaryModal(ref s) = chrom_app.mode {
            assert!(!s.show_histogram);
            assert!(s.summary.prefer_frequency);
            assert!(s.summary.hist_bins.iter().all(|b| !b.label.contains('.')));
        } else {
            panic!("expected SummaryModal");
        }
        chrom_app.handle_key(tab());
        if let Mode::SummaryModal(ref s) = chrom_app.mode {
            assert!(s.show_histogram);
        }
        chrom_app.handle_key(enter()); // drill down on first integer bin [1, 3]
        assert!(matches!(chrom_app.mode, Mode::Normal));
        assert_eq!(chrom_app.view().row_indices.len(), 3);
    }

    #[test]
    fn autocomplete_cycles_with_tab_and_ctrl_np_and_cut_visual_delete_pastes() {
        let t = make_table(b"alpha\tbeta\tgamma\n1\t2\t3\n");
        let mut app = App::new(t, None, None);

        // Filter autocomplete: $, Ctrl+n selects beta, Ctrl+p back to alpha, Down to beta, Tab accepts $beta, Enter applies immediately
        app.handle_key(key('F'));
        app.handle_key(key('$'));
        app.handle_key(ctrl('n'));
        app.handle_key(ctrl('p'));
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        app.handle_key(tab());
        for c in " == \"2\"".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert_eq!(app.view().row_indices.len(), 1);
        assert_eq!(app.view().filter_rules[0].expr, "$beta == \"2\"");

        // CutModal (Esc -> Bottom [LIST]) V + j + d cuts [alpha, beta], then p pastes after gamma -> [gamma, alpha, beta]
        app.handle_key(key('C'));
        app.handle_key(esc());
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        app.handle_key(key('V'));
        app.handle_key(key('j'));
        app.handle_key(key('d'));
        app.handle_key(key('p'));
        app.handle_key(enter());
        assert_eq!(app.view().col_order, vec![2, 0, 1]);
    }

    #[test]
    fn filter_modal_open_placement_vim_normal_and_insert_editing() {
        let t = make_table(b"gene\tmaf\nMTOR\t0.5\nTP53\t0.1\n");
        let mut app = App::new(t, None, None);

        // Apply two rules, then reopen FilterModal -> Normal mode at last rule's last char
        app.apply_filter_expr("$gene == \"MTOR\"".into()).unwrap();
        app.apply_filter_expr("  $maf >= 0.3".into()).unwrap();
        app.handle_key(key('F'));
        match app.mode {
            Mode::FilterModal(ref fm) => {
                assert_eq!(fm.edit_mode, FilterEditMode::Normal);
                assert_eq!(fm.cursor, 1);
                assert_eq!(fm.text_cursor, "  $maf >= 0.3".len() - 1);
            }
            _ => panic!("expected FilterModal"),
        }

        // ^ moves to first non-whitespace ('$'), w moves to '>=' then '0', e to end of word, b back, Backspace left
        app.handle_key(key('^'));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.text_cursor, 2); // '$' in "  $maf >= 0.3"
        }
        app.handle_key(key('e'));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.text_cursor, 5); // 'f' in "$maf"
        }
        app.handle_key(key('w'));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.text_cursor, 7); // '>'
        }
        app.handle_key(key('b'));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.text_cursor, 2); // '$'
        }
        app.handle_key(key('l'));
        app.handle_key(key('h'));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.text_cursor, 2);
        }

        // x, Delete, X, dw, db, D, C, S, cc, u
        app.handle_key(key('0'));
        app.handle_key(key('x')); // removes leading space -> " $maf >= 0.3"
        app.handle_key(KeyEvent::new(KeyCode::Delete, KeyModifiers::NONE)); // removes space -> "$maf >= 0.3"
        app.handle_key(key('w')); // on '>='
        app.handle_key(key('X')); // removes space before '>=' -> "$maf>= 0.3"
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.rules[1].expr, "$maf>= 0.3");
        }
        app.handle_key(key('0'));
        app.handle_key(key('d'));
        app.handle_key(key('w')); // deletes "$maf" -> ">= 0.3"
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.rules[1].expr, ">= 0.3");
        }
        app.handle_key(key('u')); // back to "$maf>= 0.3"
        app.handle_key(key('$'));
        app.handle_key(key('d'));
        app.handle_key(key('b')); // deletes '.' before '3' -> "$maf>= 03"
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.rules[1].expr, "$maf>= 03");
        }
        app.handle_key(key('D')); // deletes '3' at cursor -> "$maf>= 0"
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.rules[1].expr, "$maf>= 0");
        }
        app.handle_key(key('0'));
        app.handle_key(key('w')); // on '>='
        app.handle_key(key('C')); // truncates from '>=' and enters Insert
        for c in " > 0.2".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(esc());
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.rules[1].expr, "$maf > 0.2");
        }

        // S and cc clear rule and enter Insert; Insert Ctrl+a/e/w/u
        app.handle_key(key('S'));
        for c in "foo bar baz".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(ctrl('w')); // deletes "baz" -> "foo bar "
        app.handle_key(ctrl('a')); // cursor at 0
        app.handle_key(key('!')); // "!foo bar "
        app.handle_key(ctrl('e')); // cursor at end
        app.handle_key(key('x')); // "!foo bar x"
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.rules[1].expr, "!foo bar x");
        }
        app.handle_key(ctrl('u')); // clears before cursor -> ""
        app.handle_key(esc());
        app.handle_key(key('c'));
        app.handle_key(key('c'));
        for c in "$maf > 0.1".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(esc());

        // dG from rule 0 clears all rules; u restores
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        app.handle_key(key('d'));
        app.handle_key(key('G'));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert!(fm.rules.is_empty());
        }
        app.handle_key(key('u'));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.rules.len(), 2);
        }
    }

    #[test]
    fn cut_modal_spec_bar_edit_tab_autocomplete_esc_and_apply() {
        let t = make_table(b"gene\tchrom\tpos\tmaf\nMTOR\t1\t100\t0.5\n");
        let mut app = App::new(t, None, None);

        app.handle_key(key('C'));
        app.handle_key(esc());
        match app.mode {
            Mode::CutModal(ref cut) => {
                assert_eq!(cut.mode, CutModalMode::Checklist);
                assert!(!cut.editing_spec);
                assert!(cut.spec_input.is_empty());
            }
            _ => panic!("expected CutModal"),
        }

        // Press S -> enters editing_spec; type "-f ge" + Tab -> completes to "-f gene"
        app.handle_key(key('S'));
        for c in "-f ge".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(tab());
        match app.mode {
            Mode::CutModal(ref cut) => {
                assert!(cut.editing_spec);
                assert_eq!(cut.spec_input, "-f gene");
                assert_eq!(cut.spec_cursor, "-f gene".len());
            }
            _ => panic!("expected CutModal"),
        }

        // Esc exits spec bar back to checklist WITHOUT closing CutModal
        app.handle_key(esc());
        match app.mode {
            Mode::CutModal(ref cut) => {
                assert!(!cut.editing_spec);
                assert_eq!(cut.spec_input, "-f gene");
            }
            _ => panic!("expected CutModal still open after Esc from spec bar"),
        }

        // Press a to resume editing, test invalid spec Enter shows status_msg without closing
        app.handle_key(key('a'));
        for c in ",no_such_col".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        match app.mode {
            Mode::CutModal(ref cut) => {
                assert!(cut.editing_spec);
                assert!(cut.status_msg.is_some());
            }
            _ => panic!("expected CutModal to remain open on invalid spec"),
        }

        // Clear with Ctrl+u, type "-f 3,1,2-", and Enter applies new col_order + history
        app.handle_key(ctrl('u'));
        for c in "-f 3,1,2-".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![2, 0, 1, 2, 3]);
        assert!(app.history.can_undo());

        // Undo restores original order, and open_with_draft via :cut -f ma + Ctrl+f works with Tab
        app.handle_key(key('u'));
        assert_eq!(app.view().col_order, vec![0, 1, 2, 3]);

        app.handle_key(key(':'));
        for c in "cut -f ma".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(ctrl('f'));
        match app.mode {
            Mode::CutModal(ref cut) => {
                assert!(cut.editing_spec);
                assert_eq!(cut.spec_input, "-f ma");
            }
            _ => panic!("expected CutModal"),
        }
        app.handle_key(tab());
        for c in ",gene".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![3, 0]);
    }

    #[test]
    fn cut_tab_keeps_matches_and_applies_only_explicit_picks() {
        let source = b"id\tReceived_date\tBloodcoll_date\tReported_date\nA\t1\t2\t3\n";
        for (keys, want) in [
            (vec![tab()], vec![1]),
            (vec![tab(), KeyEvent::new(KeyCode::Down, KeyModifiers::NONE), tab()], vec![1, 2]),
            (vec![tab(), tab(), tab(), tab()], vec![1, 3, 2]),
            (vec![tab(), key(' ')], vec![1, 3]),
            (vec![tab(), tab(), ctrl('z')], vec![1]),
            (vec![tab(), key('i'), key('d'), tab()], vec![1, 0]),
        ] {
            let mut app = App::new(make_table(source), None, None);
            app.handle_key(key('C'));
            app.handle_key(ctrl('u'));
            for ch in "date".chars() { app.handle_key(key(ch)); }
            for event in keys { app.handle_key(event); }
            app.handle_key(enter());
            assert_eq!(app.view().col_order, want);
            app.handle_key(key('u'));
            assert_eq!(app.view().col_order, [0, 1, 2, 3]);
        }
    }

    #[test]
    fn cut_retained_query_allows_editing_undo_and_paste() {
        let mut app = App::new(make_table(b"sample id\tsample type\tgene\nA\tB\tC\n"), None, None);
        app.handle_key(key('C'));
        app.handle_key(ctrl('u'));
        for ch in "sample".chars() { app.handle_key(key(ch)); }
        app.handle_key(tab());
        app.handle_key(tab());
        app.handle_key(ctrl('z'));
        assert!(matches!(&app.mode, Mode::CutModal(cut) if cut.chip_query == "sample"
            && cut.chip_candidates[cut.chip_selected].phys_col == 1 && cut.chips == [0]));
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        for ch in " type".chars() { app.handle_key(key(ch)); }
        assert!(matches!(&app.mode, Mode::CutModal(cut) if cut.chip_query == "sample type"));
        app.handle_key(tab());
        app.paste_input("  gene");
        assert!(matches!(&app.mode, Mode::CutModal(cut) if cut.chip_query == "gene" && cut.chips == [0, 1]));
        app.handle_key(tab());
        app.handle_key(esc());
        assert!(matches!(&app.mode, Mode::CutModal(cut) if cut.chip_query.is_empty() && cut.chips == [0, 1, 2]));
    }

    #[test]
    fn cut_modal_repeated_typed_selection_keeps_the_existing_chip() {
        let table = make_table(b"chrom\tpos\tgene\n1\t100\tMTOR\n");
        let mut app = App::new(table, None, None);
        app.handle_key(key('C'));
        app.handle_key(ctrl('u'));

        for name in ["gene", "pos", "gene"] {
            for ch in name.chars() {
                app.handle_key(key(ch));
            }
            app.handle_key(tab());
        }
        assert!(matches!(app.mode, Mode::CutModal(ref cut)
            if cut.chips == [2, 1] && cut.chip_cursor == 2 && cut.chip_query == "gene"));

        app.handle_key(ctrl('z'));
        assert!(matches!(app.mode, Mode::CutModal(ref cut) if cut.chips == [2]));
        app.handle_key(enter());
        assert_eq!(app.view().col_order, [2]);

        app.handle_key(key('C'));
        app.handle_key(tab());
        assert!(matches!(app.mode, Mode::CutModal(ref cut) if cut.chips.is_empty()));
    }

    #[test]
    fn cut_modal_chip_picker_tab_backspace_nav_spec_ctrl_l_and_apply() {
        let t = make_table(b"chrom\tpos\tgene\tmaf\tmax_som_maf\n1\t100\tMTOR\t0.5\t0.8\n2\t200\tTP53\t0.1\t0.2\n");
        let mut app = App::new(t, None, None);

        // C opens CutModal in Top [INPUT] pre-populated with all 5 cols; Ctrl+u clears all
        app.handle_key(key('C'));
        app.handle_key(ctrl('u'));
        match app.mode {
            Mode::CutModal(ref cut) => {
                assert_eq!(cut.mode, CutModalMode::ChipPicker);
                assert!(cut.chips.is_empty());
                assert_eq!(cut.chip_cursor, 0);
                assert_eq!(cut.chip_candidates.len(), 5);
                assert_eq!(cut.chip_candidates[0].phys_col, 0);
            }
            _ => panic!("expected CutModal"),
        }

        // Typing 'ma' puts exact/shortest match 'maf' (col 3) at index 0; Down/Ctrl+n moves to max_som_maf
        app.handle_key(key('m'));
        app.handle_key(key('a'));
        match app.mode {
            Mode::CutModal(ref cut) => {
                assert_eq!(cut.chip_candidates[0].phys_col, 3);
                assert_eq!(cut.chip_candidates[1].phys_col, 4);
                assert_eq!(cut.chip_candidates[0].sample_preview, "0.5, 0.1");
            }
            _ => panic!("expected CutModal"),
        }
        // Tab adds maf and advances within the same filtered candidates.
        app.handle_key(tab());
        match app.mode {
            Mode::CutModal(ref cut) => {
                assert_eq!(cut.chips, vec![3]);
                assert_eq!(cut.chip_cursor, 1);
                assert_eq!(cut.chip_query, "ma");
                assert_eq!(cut.chip_candidates[cut.chip_selected].phys_col, 4);
            }
            _ => panic!("expected CutModal"),
        }

        // Navigate with Ctrl+n to pos (idx 2, after selected maf at idx 0 and chrom at idx 1)
        // or type 'po' + Tab -> chips = [3, 1]
        app.handle_key(key('p'));
        app.handle_key(key('o'));
        app.handle_key(tab());
        // Add gene (phys 2) via 'ge' + Tab -> chips = [3, 1, 2]
        app.handle_key(key('g'));
        app.handle_key(key('e'));
        app.handle_key(tab());
        if let Mode::CutModal(ref cut) = app.mode {
            assert_eq!(cut.chips, vec![3, 1, 2]);
            assert_eq!(cut.chip_cursor, 3);
        }

        // Left moves chip_cursor between chips; Backspace removes previous chip (pos);
        // type 'chr' + Tab inserts chrom (0) at slot 1 -> chips = [3, 0, 2], cursor = 2
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE)); // cursor = 2 (before gene)
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)); // removes pos -> chips = [3, 2], cursor = 1
        if let Mode::CutModal(ref cut) = app.mode {
            assert_eq!(cut.chips, vec![3, 2]);
            assert_eq!(cut.chip_cursor, 1);
        }
        app.handle_key(key('c'));
        app.handle_key(key('h'));
        app.handle_key(key('r'));
        app.handle_key(tab()); // inserts chrom (phys 0) at slot 1 -> chips = [3, 0, 2], cursor = 2
        if let Mode::CutModal(ref cut) = app.mode {
            assert_eq!(cut.chips, vec![3, 0, 2]);
            assert_eq!(cut.chip_cursor, 2);
        }

        // Ctrl+l toggles ChipPicker <-> Checklist cleanly
        app.handle_key(ctrl('l'));
        assert!(matches!(app.mode, Mode::CutModal(ref cut) if cut.mode == CutModalMode::Checklist));
        app.handle_key(ctrl('l'));
        assert!(matches!(app.mode, Mode::CutModal(ref cut) if cut.mode == CutModalMode::ChipPicker));

        // Enter applies exact chip order [3, 0, 2] -> [maf, chrom, gene]
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![3, 0, 2]);
        assert!(app.history.can_undo());
        app.handle_key(key('u'));
        assert_eq!(app.view().col_order, vec![0, 1, 2, 3, 4]);

        // Direct spec in Top [INPUT] (e.g. "-f 3,1" + Enter works even without clearing!)
        app.handle_key(key('C'));
        for c in "-f 3,1".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![2, 0]);

        // Esc in Top [INPUT] drops to Bottom [LIST]; second Esc cancels without pushing history
        app.handle_key(key('u'));
        app.handle_key(key('C'));
        app.handle_key(esc());
        assert!(matches!(app.mode, Mode::CutModal(ref cut) if cut.mode == CutModalMode::Checklist));
        app.handle_key(esc());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![0, 1, 2, 3, 4]);

        // Ctrl+u clear + single query + Enter applies highlighted candidate
        app.handle_key(key('C'));
        app.handle_key(ctrl('u'));
        app.handle_key(key('g'));
        app.handle_key(key('e'));
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![2]);
    }

    #[test]
    fn filter_modal_live_preview_match_count_and_ctrl_s_immediate_apply() {
        let t = make_table(b"gene\tmaf\nMTOR\t0.5\nTP53\t0.1\nBRAF\t0.3\nEGFR\t0.8\n");
        let mut app = App::new(t, None, None);

        app.handle_key(key('F'));
        // Empty rule starts neutral (not a red syntax error) with preview_match_count None
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.preview_total_rows, 4);
            assert_eq!(fm.syntax_status, Ok(()));
            assert_eq!(fm.preview_match_count, None);
        }

        // Type "$maf >= 0.3" -> live preview updates to Some(3) / 4
        for c in "$maf >= 0.3".chars() {
            app.handle_key(key(c));
        }
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.syntax_status, Ok(()));
            assert_eq!(fm.preview_match_count, Some(3));
            assert_eq!(fm.preview_total_rows, 4);
        }

        // Ctrl+s directly in Insert mode validates & applies immediately!
        app.handle_key(ctrl('s'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.len(), 3);

        // Reopen in Normal mode, disable rule with Space -> preview shows 4, re-enable -> 3, Ctrl+s applies
        app.handle_key(key('F'));
        app.handle_key(key(' '));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.edit_mode, FilterEditMode::Normal);
            assert_eq!(fm.preview_match_count, Some(4));
        }
        app.handle_key(ctrl('s'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.len(), 4);
    }

    #[test]
    fn summary_and_group_modals_support_eq_keep_and_bang_exclude() {
        let t = make_table(b"gene\tmaf\nTP53\t0.1\nTP53\t0.2\nEGFR\t0.5\nNA\t0.9\n");
        let mut app = App::new(t, None, None);

        // SummaryModal: cursor on top item ("TP53", count 2), press `!` to exclude TP53
        app.handle_key(key('K'));
        assert!(matches!(app.mode, Mode::SummaryModal(_)));
        app.handle_key(key('!'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[2, 3]); // EGFR and NA remain

        // Esc pops drill-down back to 4 rows
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.view().row_indices.len(), 4);

        // SummaryModal: press `=` to keep TP53
        app.handle_key(key('K'));
        app.handle_key(key('='));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1]);

        // Pop back and test GroupModal `=` and `!`
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        assert_eq!(app.view().row_indices.len(), 4);

        crate::tui::ex::execute_ex_command(&mut app, "group gene").unwrap();
        assert!(matches!(app.mode, Mode::GroupModal(_)));
        // First group is TP53 (count 2); press `!` to exclude TP53
        app.handle_key(key('!'));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[2, 3]);

        // Pop and test `=` in GroupModal
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        crate::tui::ex::execute_ex_command(&mut app, "group gene").unwrap();
        app.handle_key(key('='));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1]);
    }

    #[test]
    fn filter_modal_normal_and_insert_full_editing_and_arrow_keys() {
        let t = make_table(b"gene\tmaf\nMTOR\t0.5\nTP53\t0.1\n");
        let mut app = App::new(t, None, None);
        app.apply_filter_expr("$gene == \"MTOR\"".into()).unwrap();
        app.apply_filter_expr("$maf > 0.2".into()).unwrap();

        // Reopen FilterModal -> Normal mode on rule 1, cursor on last char ('2')
        app.handle_key(key('F'));
        // Normal Backspace deletes char before cursor ('.') -> "$maf > 02"
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.rules[1].expr, "$maf > 02");
        }
        // Normal x deletes char under cursor ('2') -> "$maf > 0"
        app.handle_key(key('x'));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.rules[1].expr, "$maf > 0");
        }
        // Normal r replaces char under cursor ('0' -> '1') -> "$maf > 1"
        app.handle_key(key('r'));
        app.handle_key(key('1'));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.rules[1].expr, "$maf > 1");
        }
        // Home/End move within current rule expression (not jumping rules)
        app.handle_key(KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.cursor, 1);
            assert_eq!(fm.text_cursor, 0);
        }
        app.handle_key(KeyEvent::new(KeyCode::End, KeyModifiers::NONE));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.cursor, 1);
            assert_eq!(fm.text_cursor, "$maf > 1".len() - 1);
        }

        // Enter Insert mode at EOL via 'A', type ".5", then Esc -> cursor MUST step onto '5' so 'x' works immediately!
        app.handle_key(key('A'));
        app.handle_key(key('.'));
        app.handle_key(key('5'));
        app.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
        app.handle_key(key('x'));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.edit_mode, FilterEditMode::Normal);
            assert_eq!(fm.rules[1].expr, "$maf > 1.");
        }

        // Insert mode: Ctrl+h (backspace), Ctrl+d (delete), Ctrl+k (kill to EOL), Alt+Left, Up/Down switch rules
        app.handle_key(key('A'));
        app.handle_key(KeyEvent::new(KeyCode::Char('h'), KeyModifiers::CONTROL)); // deletes '.' -> "$maf > 1"
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::ALT)); // jump before '1'
        app.handle_key(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::CONTROL)); // deletes '1' -> "$maf > "
        app.handle_key(key('0'));
        app.handle_key(key('.'));
        app.handle_key(key('3'));
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL)); // kills '3' -> "$maf > 0."
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.rules[1].expr, "$maf > 0.");
        }
        // Up arrow in Insert mode (no autocomplete) switches to rule 0 at EOL
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.cursor, 0);
            assert_eq!(fm.text_cursor, fm.rules[0].expr.len());
        }
        // Down arrow switches back to rule 1
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.cursor, 1);
        }
    }

    #[test]
    fn filter_modal_ctrl_f_normal_cursor_and_insert_cursor() {
        let t = make_table(b"gene\tmaf\nTP53\t0.1\n");
        let mut app = App::new(t, None, None);

        // Normal-mode open with initial_draft clamps text_cursor to prev_char_boundary
        app.open_filter_modal(Some("$maf > 0.5".to_string()));
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.edit_mode, FilterEditMode::Normal);
            assert_eq!(fm.text_cursor, "$maf > 0.".len());
        } else {
            panic!("expected FilterModal");
        }

        // open_filter_modal_insert puts text_cursor at expr.len()
        app.open_filter_modal_insert("$maf >= 0.1".to_string());
        if let Mode::FilterModal(ref fm) = app.mode {
            assert_eq!(fm.edit_mode, FilterEditMode::Insert);
            assert_eq!(fm.text_cursor, "$maf >= 0.1".len());
        } else {
            panic!("expected FilterModal");
        }
    }

    #[test]
    fn cut_chip_picker_hyphenated_query_falls_back_to_candidate() {
        let t = make_table(b"chrom\tmy-col\tscore\nchr1\tval1\t10\n");
        let mut app = App::new(t, None, None);
        app.open_cut_modal();
        app.handle_key(ctrl('u'));
        for c in "my-".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![1]);
    }

    #[test]
    fn complete_columns_skips_hidden_empty_header() {
        let t = make_table(b"chrom\t\tscore\nchr1\tval\t10\n");
        let mut view = TableView::initial(&t);
        view.apply_col_order(&t, vec![0, 2]).unwrap();
        let items = complete_columns("", &t, &view);
        assert_eq!(items.len(), 4);
        assert!(
            items.iter().all(|item| item.phys_col != 1),
            "hidden empty header col 1 must be skipped: {items:?}"
        );
        assert_eq!(items[2].insert_text, "$NF");
        assert_eq!(items[3].insert_text, "$0");
    }

    #[test]
    fn wave_g_filter_modal_autocomplete_enter_esc_ctrl_o_prune_and_at_file() {
        let t = make_table(b"gene\tmaf\nMTOR\t0.5\nTP53\t0.1\nBRAF\t0.8\n");
        let mut app = App::new(t, None, None);

        app.handle_key(key('F'));
        // Type '$' -> autocomplete opens; Esc closes ONLY autocomplete and stays in Insert mode
        app.handle_key(key('$'));
        assert!(matches!(app.mode, Mode::FilterModal(ref fm) if fm.autocomplete.is_some()));
        app.handle_key(esc());
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm)
                if fm.autocomplete.is_none() && fm.edit_mode == FilterEditMode::Insert
        ));

        // Tab re-opens autocomplete on `$`, type 'm', Enter accepts `$maf` and stays in Insert mode!
        app.handle_key(tab());
        app.handle_key(key('m'));
        app.handle_key(enter());
        match app.mode {
            Mode::FilterModal(ref fm) => {
                assert_eq!(fm.edit_mode, FilterEditMode::Insert);
                assert!(fm.autocomplete.is_none());
                assert_eq!(fm.rules[0].expr, "$maf");
            }
            _ => panic!("expected FilterModal in Insert mode"),
        }
        for c in " >= 0.5".chars() {
            app.handle_key(key(c));
        }

        // Ctrl+o appends a new blank rule below cursor in Insert mode
        app.handle_key(ctrl('o'));
        match app.mode {
            Mode::FilterModal(ref fm) => {
                assert_eq!(fm.edit_mode, FilterEditMode::Insert);
                assert_eq!(fm.rules.len(), 2);
                assert_eq!(fm.cursor, 1);
                assert!(fm.rules[1].expr.is_empty());
                assert_eq!(fm.syntax_status, Ok(()));
                assert_eq!(fm.preview_match_count, Some(2));
            }
            _ => panic!("expected FilterModal"),
        }

        // Pressing Enter with a blank sibling rule prunes the blank rule and applies the valid one!
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[0, 2]);
        assert_eq!(app.view().filter_rules.len(), 1);

        // `@file` Tab completion in FilterModal Insert mode completes Cargo.toml
        app.handle_key(key('F'));
        app.handle_key(key('o'));
        for c in "$gene in @Cargo.t".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(tab());
        match app.mode {
            Mode::FilterModal(ref fm) => {
                assert_eq!(fm.rules[fm.cursor].expr, "$gene in @Cargo.toml:$");
            }
            _ => panic!("expected FilterModal"),
        }
    }

    #[test]
    fn wave_g_cut_modal_chip_enter_auto_include_shift_reorder_and_checklist_alt_move() {
        let t = make_table(b"chrom\tpos\tgene\tmaf\nchr1\t10\tTP53\t0.1\n");
        let mut app = App::new(t, None, None);

        // Top [INPUT] (Ctrl+u clear): pick `chrom` (Tab), pick `gene` (Tab), then Shift+Left swaps them to [gene, chrom]
        app.handle_key(key('C'));
        app.handle_key(ctrl('u'));
        app.handle_key(tab()); // chrom (col 0)
        for c in "gen".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(tab()); // gene (col 2), chip_cursor == 2
        app.handle_key(KeyEvent::new(KeyCode::Left, KeyModifiers::SHIFT));
        match app.mode {
            Mode::CutModal(ref cut) => {
                assert_eq!(cut.chips, vec![2, 0]);
                assert_eq!(cut.chip_cursor, 0);
            }
            _ => panic!("expected CutModal"),
        }
        // Move cursor to end, type "maf", press Enter -> auto-includes maf without silent drop!
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        for c in "maf".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![2, 0, 3]);

        // Bottom [LIST] (Esc): Alt+j moves item 0 down to index 1, Alt+k moves it back to index 0
        app.handle_key(key('C'));
        app.handle_key(esc());
        app.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::ALT));
        assert!(matches!(
            app.mode,
            Mode::CutModal(ref cut) if cut.cursor == 1 && cut.items[1].phys_col == 2
        ));
        app.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::ALT));
        assert!(matches!(
            app.mode,
            Mode::CutModal(ref cut) if cut.cursor == 0 && cut.items[0].phys_col == 2
        ));

        // Checklist '/' search with 0 matches sets "Pattern not found"
        app.handle_key(key('/'));
        for c in "zzzz".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert!(matches!(
            app.mode,
            Mode::CutModal(ref cut) if cut.status_msg.as_deref() == Some("Pattern not found")
        ));
    }

    #[test]
    fn wave_g_summary_and_group_multiselect_sort_copy_and_pattern_not_found() {
        let t = make_table(
            b"gene\tmaf\nTP53\t0.1\nTP53\t0.3\nMTOR\t0.9\nBRAF\t0.5\nBRAF\t0.5\nBRAF\t0.5\n",
        );
        let mut app = App::new(t, None, None);

        // SummaryModal: sort by label with 's', copy TSV/MD, pattern-not-found
        app.handle_key(key('K'));
        app.handle_key(key('s')); // Label asc -> BRAF, MTOR, TP53
        match app.mode {
            Mode::SummaryModal(ref sum) => {
                let labels: Vec<&str> = sum.active_items().iter().map(|i| i.label.as_str()).collect();
                assert_eq!(labels, vec!["BRAF", "MTOR", "TP53"]);
            }
            _ => panic!("expected SummaryModal"),
        }
        app.handle_key(key('y'));
        assert!(app.last_yanked.as_deref().unwrap_or("").starts_with("Label\tCount\tPct\n"));
        app.handle_key(key('M'));
        assert!(app.last_yanked.as_deref().unwrap_or("").starts_with("| Label | Count | Pct |"));
        app.handle_key(key('/'));
        for c in "nope".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert!(matches!(
            app.mode,
            Mode::SummaryModal(ref sum) if sum.status_msg.as_deref() == Some("Pattern not found")
        ));
        app.handle_key(esc());

        // GroupModal: open via :group gene maf:mean
        ex::execute_ex_command(&mut app, "group gene maf:mean").unwrap();
        // Default sort: Count desc -> BRAF (3), TP53 (2), MTOR (1)
        // Press 's' -> Group asc -> BRAF, MTOR, TP53
        app.handle_key(key('s'));
        assert!(matches!(
            app.mode,
            Mode::GroupModal(ref grp)
                if grp.sort_col == GroupSortCol::Group
                    && grp.summary.rows[0].key == "BRAF"
                    && grp.summary.rows[1].key == "MTOR"
        ));
        // Press 's' again -> Agg(0) (maf:mean) desc -> MTOR (0.9), BRAF (0.5), TP53 (0.2)
        app.handle_key(key('s'));
        assert!(matches!(
            app.mode,
            Mode::GroupModal(ref grp)
                if grp.sort_col == GroupSortCol::Agg(0)
                    && grp.summary.rows[0].key == "MTOR"
                    && grp.summary.rows[2].key == "TP53"
        ));
        // Press 'S' -> toggles to Agg(0) asc -> TP53 (0.2) first
        app.handle_key(key('S'));
        assert!(matches!(
            app.mode,
            Mode::GroupModal(ref grp) if !grp.sort_desc && grp.summary.rows[0].key == "TP53"
        ));

        // Copy TSV ('y') and Markdown ('M')
        app.handle_key(key('y'));
        assert!(app.last_yanked.as_deref().unwrap_or("").contains("Group\tCount\tPct\tmaf:mean"));
        app.handle_key(key('M'));
        assert!(app.last_yanked.as_deref().unwrap_or("").contains("| Group | Count | Pct | maf:mean |"));

        // Space multi-select rows 0 (TP53) and 1 (BRAF) -> Enter keeps 5 rows (excludes MTOR)
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        app.handle_key(key(' '));
        app.handle_key(key('j'));
        app.handle_key(key(' '));
        assert!(matches!(
            app.mode,
            Mode::GroupModal(ref grp) if grp.selected_rows.len() == 2
        ));
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.len(), 5);
    }

    #[test]
    fn cut_modal_shift_range_plus_minus_tilde_toggle() {
        let t = make_table(b"c1\tc2\tc3\tc4\tc5\n1\t2\t3\t4\t5\n");
        let mut app = App::new(t, None, None);

        app.handle_key(key('C'));
        app.handle_key(esc()); // drop to Bottom [LIST / REORDER]
        // Shift+Down twice selects rows 0..=2, then '-' disables all three
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
        if let Mode::CutModal(ref cut) = app.mode {
            assert_eq!(cut.visual_range(), Some((0, 2)));
        } else {
            panic!("expected CutModal");
        }
        app.handle_key(key('-'));
        if let Mode::CutModal(ref cut) = app.mode {
            let vis: Vec<bool> = cut.items.iter().map(|it| it.visible).collect();
            assert_eq!(vis, vec![false, false, false, true, true]);
            assert_eq!(cut.visual_anchor, None);
        }

        // '~' with no selection inverts ALL columns
        app.handle_key(key('~'));
        if let Mode::CutModal(ref cut) = app.mode {
            let vis: Vec<bool> = cut.items.iter().map(|it| it.visible).collect();
            assert_eq!(vis, vec![true, true, true, false, false]);
        }

        // Shift+Down from row 2 to row 4, then '+' enables rows 2..=4
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
        app.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::SHIFT));
        app.handle_key(key('+'));
        if let Mode::CutModal(ref cut) = app.mode {
            let vis: Vec<bool> = cut.items.iter().map(|it| it.visible).collect();
            assert_eq!(vis, vec![true, true, true, true, true]);
        }

        // Shift+Up selects rows 3..=4, then Space toggles both off
        app.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::SHIFT));
        app.handle_key(key(' '));
        if let Mode::CutModal(ref cut) = app.mode {
            let vis: Vec<bool> = cut.items.iter().map(|it| it.visible).collect();
            assert_eq!(vis, vec![true, true, true, false, false]);
        }

        // Enter applies [c1, c2, c3]
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![0, 1, 2]);
    }

    #[test]
    fn summary_modal_chrom_and_natural_label_sort() {
        let t = make_table(
            b"chrom\texon\n\
              10\texon10\n\
              2\texon2\n\
              X\texon1\n\
              1\texon3\n\
              MT\tNA\n\
              Y\texon20\n\
              22\texon2\n",
        );
        let mut app = App::new(t, None, None);

        // Open SummaryModal on chrom (defaults to Frequency), press 's' to sort by Label ascending
        app.handle_key(key('K'));
        app.handle_key(key('s'));
        if let Mode::SummaryModal(ref s) = app.mode {
            let labels: Vec<&str> = s.summary.freq_top.iter().map(|it| it.label.as_str()).collect();
            assert_eq!(labels, vec!["1", "2", "10", "22", "X", "Y", "MT"]);
        } else {
            panic!("expected SummaryModal");
        }
        app.handle_key(esc());

        // Move to exon column and sort by Label ascending -> natural order + <NA> at bottom
        app.handle_key(key('l'));
        app.handle_key(key('K'));
        app.handle_key(key('s'));
        if let Mode::SummaryModal(ref s) = app.mode {
            let labels: Vec<&str> = s.summary.freq_top.iter().map(|it| it.label.as_str()).collect();
            assert_eq!(labels, vec!["exon1", "exon2", "exon3", "exon10", "exon20", "<NA>"]);
        } else {
            panic!("expected SummaryModal");
        }
    }

    #[test]
    fn cut_modal_v3_two_zone_ctrl_u_w_z_tab_toggle_1_dollar_and_m_grab_move() {
        let t = make_table(b"chrom\tpos\tgene\tmaf\tcall_class\n1\t10\tTP53\t0.1\tsomatic\n");
        let mut app = App::new(t, None, None);

        // 1. Open C -> Top [INPUT] pre-populated with all 5 cols
        app.handle_key(key('C'));
        if let Mode::CutModal(ref cut) = app.mode {
            assert_eq!(cut.mode, CutModalMode::ChipPicker);
            assert_eq!(cut.chips, vec![0, 1, 2, 3, 4]);
        } else {
            panic!("expected CutModal");
        }

        // 2. Ctrl+w removes previous chip (call_class -> 4), Ctrl+u clears all, Ctrl+z undoes clear!
        app.handle_key(ctrl('w'));
        if let Mode::CutModal(ref cut) = app.mode {
            assert_eq!(cut.chips, vec![0, 1, 2, 3]);
        }
        app.handle_key(ctrl('u'));
        if let Mode::CutModal(ref cut) = app.mode {
            assert!(cut.chips.is_empty());
        }
        app.handle_key(ctrl('z'));
        if let Mode::CutModal(ref cut) = app.mode {
            assert_eq!(cut.chips, vec![0, 1, 2, 3]);
        }

        // 3. With an empty query, Tab toggles the highlighted chrom column.
        app.handle_key(tab());
        if let Mode::CutModal(ref cut) = app.mode {
            assert_eq!(cut.chips, vec![1, 2, 3]);
        }

        // 4. Esc with query clears query ONLY; second Esc drops to Bottom [LIST / REORDER]
        app.handle_key(key('g'));
        app.handle_key(esc());
        if let Mode::CutModal(ref cut) = app.mode {
            assert_eq!(cut.mode, CutModalMode::ChipPicker);
            assert!(cut.chip_query.is_empty());
        }
        app.handle_key(esc());
        if let Mode::CutModal(ref cut) = app.mode {
            assert_eq!(cut.mode, CutModalMode::Checklist);
            // Selected [1, 2, 3] first, then unselected [0, 4]
            let phys: Vec<usize> = cut.items.iter().map(|it| it.phys_col).collect();
            assert_eq!(phys, vec![1, 2, 3, 0, 4]);
        }

        // 5. V + j selects [gene (2), maf (3)] (rows 1..=2), press '1' -> moves block to #1 ([2, 3, 1, 0, 4])
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        app.handle_key(key('j')); // row 1 (gene)
        app.handle_key(key('V'));
        app.handle_key(key('j')); // rows 1..=2 (gene, maf)
        app.handle_key(key('1'));
        if let Mode::CutModal(ref cut) = app.mode {
            let phys: Vec<usize> = cut.items.iter().map(|it| it.phys_col).collect();
            assert_eq!(phys, vec![2, 3, 1, 0, 4]);
            assert_eq!(cut.cursor, 0);
        }

        // 6. Press 'm' (Grab-and-Move) on row 0 (gene), move down with 'j', then Esc cancels & rolls back!
        app.handle_key(key('m'));
        app.handle_key(key('j'));
        if let Mode::CutModal(ref cut) = app.mode {
            assert!(cut.moving.is_some());
            assert_eq!(cut.items[1].phys_col, 2);
        }
        app.handle_key(esc()); // cancel move -> rolls back to [2, 3, 1, 0, 4]
        if let Mode::CutModal(ref cut) = app.mode {
            assert!(cut.moving.is_none());
            assert_eq!(cut.items[0].phys_col, 2);
        }

        // 7. Press 'm' on unselected row 3 (chrom, phys 0) -> auto-checks visible, press '1' -> moves to top, Enter drops!
        app.handle_key(key('j'));
        app.handle_key(key('j'));
        app.handle_key(key('j')); // row 3 = chrom (phys 0, hidden)
        app.handle_key(key('m'));
        app.handle_key(key('1'));
        app.handle_key(enter()); // drop!
        if let Mode::CutModal(ref cut) = app.mode {
            assert!(cut.moving.is_none());
            assert_eq!(cut.items[0].phys_col, 0);
            assert!(cut.items[0].visible);
        }

        // 8. Press '$' on row 0 (chrom) -> moves chrom to end of selected [x] items ([2, 3, 1, 0, 4])
        app.handle_key(key('$'));
        if let Mode::CutModal(ref cut) = app.mode {
            let vis: Vec<usize> = cut
                .items
                .iter()
                .filter(|it| it.visible)
                .map(|it| it.phys_col)
                .collect();
            assert_eq!(vis, vec![2, 3, 1, 0]);
        }

        // 9. 'u' undoes '$' back to [0, 2, 3, 1], then Enter applies!
        app.handle_key(key('u'));
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![0, 2, 3, 1]);
    }

    #[test]
    fn cut_modal_round1_adversarial_regressions() {
        let t = make_table(b"A\tB\tC\tD\tE\n1\t2\t3\t4\t5\n");
        let mut app = App::new(t, None, None);

        // 1. Cross-pane undo consistency: remove E then D in ChipPicker -> Esc to Checklist -> 'u' restores D ONLY (not both D and E!)
        app.handle_key(key('C'));
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)); // [A, B, C, D]
        app.handle_key(KeyEvent::new(KeyCode::Backspace, KeyModifiers::NONE)); // [A, B, C]
        app.handle_key(esc()); // -> Checklist: [A(x), B(x), C(x), D( ), E( )]
        app.handle_key(key('u')); // undo removing D -> [A(x), B(x), C(x), D(x), E( )]
        if let Mode::CutModal(ref cut) = app.mode {
            let vis: Vec<usize> = cut.items.iter().filter(|it| it.visible).map(|it| it.phys_col).collect();
            assert_eq!(vis, vec![0, 1, 2, 3]);
            assert_eq!(cut.chips, vec![0, 1, 2, 3]);
        }

        // 2. dd + c + u must NOT lose physical column A (cut_register preserved in undo!)
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        app.handle_key(key('d'));
        app.handle_key(key('d')); // cuts A into cut_register
        app.handle_key(key('c')); // clears all & drains cut_register
        app.handle_key(key('u')); // undoes 'c' -> cut_register still has A!
        app.handle_key(key('u')); // undoes 'dd' -> A is back in items!
        if let Mode::CutModal(ref cut) = app.mode {
            assert_eq!(cut.items.len(), 5);
            assert_eq!(cut.items[0].phys_col, 0);
        }

        // 3. '$' on non-contiguous visible items [A(x), B( ), C( ), D( ), E(x)] moves A AFTER E!
        app.handle_key(key('c')); // all hidden
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        app.handle_key(key(' ')); // A(x) at row 0
        app.handle_key(key('G'));
        app.handle_key(key(' ')); // E(x) at row 4
        app.handle_key(key('g'));
        app.handle_key(key('g'));
        app.handle_key(key('$')); // move A to end of selected -> A must now be AFTER E!
        if let Mode::CutModal(ref cut) = app.mode {
            let vis: Vec<usize> = cut.items.iter().filter(|it| it.visible).map(|it| it.phys_col).collect();
            assert_eq!(vis, vec![4, 0]);
        }
        app.handle_key(esc());

        // 4. Top [INPUT] range spec `2-4` works even when chips is non-empty, and typo `zzzz` is rejected!
        app.handle_key(key('C'));
        for c in "zzzz".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert!(matches!(
            app.mode,
            Mode::CutModal(ref cut) if cut.status_msg.as_deref().is_some_and(|m| m.contains("zzzz"))
        ));
        app.handle_key(esc()); // clears "zzzz"
        for c in "2-4".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().col_order, vec![1, 2, 3]);
    }

    #[test]
    fn universal_modals_always_on_autocomplete_cut_spec_and_coljump_ghost() {
        let t = make_table(
            b"chrom\tgene\tmaf\tattributes\n\
              chr7\tEGFR\t0.1\tID=g1;gene=EGFR\n\
              chr17\tTP53\t0.5\tID=g2;gene=TP53\n",
        );
        let mut app = App::new(t, None, None);

        // 1. FilterModal always-on ambient autocomplete: Starters -> Operators -> ColValues -> Combinators -> Enter applies!
        app.handle_key(key('F'));
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm)
                if fm.autocomplete.as_ref().is_some_and(|ac| ac.ambient && matches!(ac.kind, AutocompleteKind::Starters))
        ));
        for c in "$gene ".chars() {
            app.handle_key(key(c));
        }
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm)
                if fm.autocomplete.as_ref().is_some_and(|ac| matches!(ac.kind, AutocompleteKind::Operators))
        ));
        // Tab accepts top operator `== `, which immediately transitions to `ColValues`!
        app.handle_key(tab());
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm)
                if fm.rules[0].expr == "$gene == "
                    && fm.autocomplete.as_ref().is_some_and(|ac| matches!(ac.kind, AutocompleteKind::ColValues { .. }))
        ));
        // Tab accepts top value, then typing space transitions to `Combinators` (ambient); Enter applies!
        app.handle_key(tab());
        app.handle_key(key(' '));
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm)
                if fm.autocomplete.as_ref().is_some_and(|ac| ac.ambient && !ac.navigated && matches!(ac.kind, AutocompleteKind::Combinators))
        ));
        app.handle_key(enter());
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.len(), 1);
        app.handle_key(key('u'));

        // 2. CutModal ChipPicker explicit spec Tab completion + Checklist `:` Tab completion + `/` ghost & Esc restore
        app.handle_key(key('C'));
        for c in "-v -f ge".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(tab());
        assert!(matches!(
            app.mode,
            Mode::CutModal(ref cut) if cut.chip_query == "-v -f gene"
        ));
        app.handle_key(esc()); // clear query
        app.handle_key(esc()); // drop to Checklist
        app.handle_key(key(':'));
        app.handle_key(key('i'));
        app.handle_key(tab());
        assert!(matches!(
            app.mode,
            Mode::CutModal(ref cut) if cut.cmd_input == "invert"
        ));
        app.handle_key(esc()); // cancel :
        app.handle_key(key('/'));
        app.handle_key(key('a'));
        app.handle_key(tab()); // completes `attributes` and jumps to row 3
        assert!(matches!(
            app.mode,
            Mode::CutModal(ref cut) if cut.search_query == "attributes" && cut.cursor == 3
        ));
        app.handle_key(esc()); // Esc restores pre-search cursor (0)
        assert!(matches!(app.mode, Mode::CutModal(ref cut) if cut.cursor == 0));
        app.handle_key(esc()); // close CutModal

        // 3. ColJump `Right` accepts dimmed prefix ghost completion
        app.handle_key(key('g'));
        app.handle_key(key('c'));
        for c in "att".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(matches!(
            app.mode,
            Mode::ColJump(ref cj) if cj.query == "attributes"
        ));
    }

    #[test]
    fn r1_modals_ambient_esc_ctrl_r_quote_cb_combinator_priority_and_cut_pending_esc() {
        let t = make_table(
            b"gene\tother\tattributes\nEGFR\tEGFR\tgene=EGFR;biotype=coding\nTP53\tBRAF\tgene=TP53;biotype=coding\nfoo bar\tBaz\tgene=FOO\n",
        );
        let mut app = App::new(t, None, None);

        // 1. `$gene == $other ` must offer Combinators (`&&`/`||`), NOT comparison Operators (`==`)!
        app.handle_key(key('F'));
        for c in "$gene == $other ".chars() {
            app.handle_key(key(c));
        }
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm)
                if fm.autocomplete.as_ref().is_some_and(|ac| matches!(ac.kind, AutocompleteKind::Combinators))
        ));

        // 2. First Esc hides ambient Combinators popup (stays Insert), second Esc -> Normal
        app.handle_key(esc());
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm)
                if fm.edit_mode == FilterEditMode::Insert && fm.autocomplete.is_none()
        ));
        app.handle_key(esc());
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm) if fm.edit_mode == FilterEditMode::Normal
        ));

        // 3. `yy` yank rule, `o` new rule, `Ctrl+r "` pastes yanked expr!
        app.handle_key(key('y'));
        app.handle_key(key('y'));
        app.handle_key(key('o'));
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        app.handle_key(key('"'));
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm) if fm.rules[1].expr == "$gene == $other "
        ));

        // 4. `cb` in Normal mode changes previous word (`$other`, before cursor on trailing space) and enters Insert
        app.handle_key(esc()); // hide popup
        app.handle_key(esc()); // Normal
        app.handle_key(key('c'));
        app.handle_key(key('b'));
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm) if fm.edit_mode == FilterEditMode::Insert && fm.rules[1].expr == "$gene ==  "
        ));

        // 5. Open quote with trailing space `$gene == "foo ` still detects ColValues!
        app.handle_key(esc()); // hide popup
        app.handle_key(esc()); // Normal
        app.handle_key(key('c'));
        app.handle_key(key('c'));
        for c in "$gene == \"foo ".chars() {
            app.handle_key(key(c));
        }
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm)
                if fm.autocomplete.as_ref().is_some_and(|ac| {
                    matches!(ac.kind, AutocompleteKind::ColValues { .. })
                        && ac.items.iter().any(|it| it.display_label == "foo bar")
                })
        ));
        // Close FilterModal
        app.handle_key(esc());
        app.handle_key(esc());
        app.handle_key(key('q'));

        // 6. CutModal: ChipPicker `→` accepts ghost; Checklist `d` then `Esc` cancels `d` without closing!
        app.handle_key(key('C'));
        for c in "att".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(matches!(
            app.mode,
            Mode::CutModal(ref cut) if cut.chip_query == "attributes"
        ));
        app.handle_key(esc()); // clear query
        app.handle_key(esc()); // switch to Checklist
        app.handle_key(key('d'));
        assert!(matches!(
            app.mode,
            Mode::CutModal(ref cut) if cut.pending_key() == Some('d')
        ));
        app.handle_key(esc()); // MUST cancel `d`, NOT close CutModal!
        assert!(matches!(
            app.mode,
            Mode::CutModal(ref cut) if cut.pending_key().is_none()
        ));

        // 7. R2 fixes:
        //    (a) CutModal `d` then `i` clears `pending_key` on Checklist -> ChipPicker switch!
        app.handle_key(key('d'));
        app.handle_key(key('i'));
        assert!(matches!(
            app.mode,
            Mode::CutModal(ref cut) if cut.mode == CutModalMode::ChipPicker && cut.pending_key().is_none()
        ));
        //    (b) ChipPicker `Right` completes `-f ` empty segment and substring `tri`!
        for c in "-f ".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(KeyEvent::new(KeyCode::Right, KeyModifiers::NONE));
        assert!(matches!(
            app.mode,
            Mode::CutModal(ref cut) if cut.chip_query.starts_with("-f ") && cut.chip_query.len() > 3
        ));
        app.handle_key(esc()); // clear query
        app.handle_key(esc()); // Checklist
        app.handle_key(esc()); // close CutModal

        //    (c) FilterModal `Ctrl+r` then `Esc` cancels `^r` and stays in Insert mode!
        app.handle_key(key('F'));
        app.handle_key(KeyEvent::new(KeyCode::Char('r'), KeyModifiers::CONTROL));
        app.handle_key(esc());
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm) if fm.edit_mode == FilterEditMode::Insert && !fm.pending_insert_ctrl_r
        ));

        //    (d) Un-navigated ambient popup + invalid syntax: `Enter` attempts apply (does NOT mutate rule)!
        for c in "$gene ".chars() {
            app.handle_key(key(c));
        }
        app.handle_key(enter());
        assert!(matches!(
            app.mode,
            Mode::FilterModal(ref fm) if fm.rules[0].expr == "$gene " && fm.status_msg.is_some()
        ));

        //    (e) `$gene == "foo " && $other == ` still detects ColValues (closed trailing-space quote),
        //        and `$gene == $badcol ` does NOT misfire Operators!
        assert!(
            detect_filter_rhs_value_context(
                "$gene == \"foo \" && $other == ",
                "$gene == \"foo \" && $other == ".len(),
                &app.table,
                &app.view().col_order,
            )
            .is_some()
        );
        assert!(
            detect_filter_operator_context("$gene == $badcol ", "$gene == $badcol ".len()).is_none()
        );
        assert_eq!(
            find_active_dollar_token("$gene == \"${foo\" && $ge", "$gene == \"${foo\" && $ge".len()),
            Some("$gene == \"${foo\" && ".len())
        );

        //    (f) `${type@attributes}` / `${type@attributes` must NOT falsely trigger `@file` completion!
        assert!(inspect_at_context("${type@attributes} == \"tx\"", "${type@attributes} == \"tx\"".len()).is_none());
        assert!(inspect_at_context("${type@attr", "${type@attr".len()).is_none());
    }
}
