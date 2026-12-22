//! Coordinates two ordinary table panes and projects a shared comparison onto them.

use std::{borrow::Cow, cell::Cell, collections::HashSet, ops::Range, sync::Arc};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Block, Borders, Clear, Paragraph},
};
use unicode_width::UnicodeWidthStr;

use super::{
    App, AppAction, Mode, TableFocus, VimScope,
    theme::{Theme, ThemeMode, theme_for_mode},
    widgets::{centered_rect, effective_list_offset, pad_to_width, sanitize_single_line, wrap_to_width},
};
use crate::{
    file_diff::{DiffKind, DiffOptions, FileDiff, RecordPosition, record_values},
    table::DataTable,
};

mod only;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiffPanel {
    Rows,
    Columns,
    Fields,
    Metadata,
}

#[derive(Debug)]
struct Inspection {
    panel: DiffPanel,
    cursor: usize,
    row: Option<usize>,
    top: Cell<usize>,
    value_scroll: Option<usize>,
    value_scroll_limit: Cell<Option<usize>>,
    pending_g: bool,
    label_width: usize,
}

impl Inspection {
    fn list_rows(&self, inner_height: u16) -> usize {
        let heading = self.panel == DiffPanel::Fields;
        (inner_height as usize).saturating_sub(1 + usize::from(heading))
    }
}

fn vertical_motion(key: KeyEvent, page: usize) -> Option<isize> {
    let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let page = page.max(1) as isize;
    let half = (page / 2).max(1);
    Some(match key.code {
        KeyCode::Char('j') | KeyCode::Down if plain => 1,
        KeyCode::Char('k') | KeyCode::Up if plain => -1,
        KeyCode::PageDown => page,
        KeyCode::PageUp => -page,
        KeyCode::Char('d' | 'D') if ctrl => half,
        KeyCode::Char('u' | 'U') if ctrl => -half,
        KeyCode::Char('f' | 'F') if ctrl => page,
        KeyCode::Char('b' | 'B') if ctrl => -page,
        _ => return None,
    })
}

#[derive(Debug, Default)]
struct Projection {
    by_record: [Vec<Option<usize>>; 2],
    positions: [Vec<Option<usize>>; 2],
    marks: [Vec<DiffKind>; 2],
    targets: [Vec<usize>; 2],
    changed: Vec<(usize, DiffKind)>,
    unpaired: [usize; 2],
    alignment: Option<AlignedRows>,
    folds: Vec<Range<usize>>,
}

#[derive(Debug)]
struct AlignedRows {
    // Each entry maps a pane's real visible row to a shared screen slot.
    slots: [Vec<usize>; 2],
    len: usize,
    has_filler: bool,
}

impl AlignedRows {
    fn new(left: &App, right: &App, result: &FileDiff, projection: &Projection) -> Option<Self> {
        let left_rows = &left.view().row_indices;
        let right_len = right.view().row_indices.len();
        let mut slots = [
            Vec::with_capacity(left_rows.len()),
            Vec::with_capacity(right_len),
        ];
        let mut slot = 0;
        let mut has_pair = false;

        for &record in left_rows.iter() {
            let pair = projection.by_record[0][record as usize]
                .and_then(|i| result.rows[i].right)
                .and_then(|peer| projection.positions[1][peer]);

            if let Some(peer_position) = pair {
                if peer_position < slots[1].len() {
                    // The panes were ordered differently; preserve both local orders.
                    return None;
                }
                let intervening = peer_position - slots[1].len();
                slots[1].extend(slot..slot + intervening);
                slot += intervening;
                slots[1].push(slot);
                has_pair = true;
            }
            slots[0].push(slot);
            slot += 1;
        }

        if !has_pair && !left_rows.is_empty() && right_len != 0 {
            return None;
        }
        let tail = right_len - slots[1].len();
        slots[1].extend(slot..slot + tail);
        Some(Self {
            slots,
            len: slot + tail,
            has_filler: projection.changed.iter().any(|&(_, kind)| matches!(kind, DiffKind::Added | DiffKind::Removed)),
        })
    }
}

const DIFF_CONTEXT: usize = 6;

fn unchanged_folds(layout: &AlignedRows, projection: &Projection, result: &FileDiff, left: &App) -> Vec<Range<usize>> {
    let mut folds = Vec::new();
    let mut run = None;
    let mut add_run = |start: usize, end: usize| {
        let from = if start == 0 { start } else { start.saturating_add(DIFF_CONTEXT) };
        let to = if end == layout.len { end } else { end.saturating_sub(DIFF_CONTEXT) };
        if to.saturating_sub(from) > 1 {
            folds.push(from..to);
        }
    };
    for (position, &slot) in layout.slots[0].iter().enumerate() {
        let record = left.view().row_indices[position] as usize;
        let same_slot = projection.by_record[0][record].is_some_and(|pair| {
            let row = &result.rows[pair];
            row.kind == DiffKind::Equal && row.right
                .and_then(|record| projection.positions[1][record])
                .is_some_and(|peer| layout.slots[1][peer] == slot)
        });
        match run.take() {
            Some((start, end)) if same_slot && end == slot => run = Some((start, slot + 1)),
            previous => {
                if let Some((start, end)) = previous {
                    add_run(start, end);
                }
                if same_slot {
                    run = Some((slot, slot + 1));
                }
            }
        }
    }
    if let Some((start, end)) = run {
        add_run(start, end);
    }
    folds
}

#[derive(Debug)]
pub(super) struct FoldDisplay {
    displayed: Vec<usize>,
    hidden: Vec<Range<usize>>,
}

impl FoldDisplay {
    fn new(total: usize, folds: &[Range<usize>], opened: &HashSet<usize>) -> Option<Self> {
        let hidden: Vec<_> = folds.iter().filter(|range| !opened.contains(&range.start)).cloned().collect();
        if hidden.is_empty() {
            return None;
        }
        let mut displayed = Vec::new();
        let mut start = 0;
        for range in &hidden {
            displayed.extend(start..=range.start);
            start = range.end;
        }
        displayed.extend(start..total);
        Some(Self { displayed, hidden })
    }

    fn index(&self, slot: usize) -> usize {
        self.displayed.partition_point(|&candidate| candidate <= slot).saturating_sub(1)
    }

    fn at(&self, slot: usize) -> Option<&Range<usize>> {
        let index = self.hidden.partition_point(|range| range.end <= slot);
        self.hidden.get(index).filter(|range| range.contains(&slot))
    }
}

#[derive(Clone, Copy)]
pub(super) struct AlignedWindow<'a> {
    pub(super) slots: &'a [usize],
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) reserve_meta: bool,
    pub(super) folds: Option<&'a FoldDisplay>,
}

impl AlignedWindow<'_> {
    pub(super) fn original(self, display: usize) -> usize {
        self.folds.map_or(display, |folds| folds.displayed[display])
    }

    pub(super) fn folded_count(self, slot: usize) -> Option<usize> {
        self.folds.and_then(|folds| folds.at(slot)).map(Range::len)
    }

    pub(super) fn sample_rows(self) -> Range<usize> {
        if self.start == self.end {
            return 0..0;
        }
        let first = self.original(self.start);
        let last = self.original(self.end - 1);
        self.slots.partition_point(|&slot| slot < first)..self.slots.partition_point(|&slot| slot <= last)
    }
}

impl Projection {
    fn new(left: &App, right: &App, result: &FileDiff) -> Self {
        let mut projected = Self::default();
        for (side, app) in [left, right].into_iter().enumerate() {
            let len = app.table.num_rows();
            projected.by_record[side].resize(len, None);
            projected.positions[side].resize(len, None);
            projected.marks[side].resize(len, DiffKind::Equal);
            for (i, &record) in app.view().row_indices.iter().enumerate() {
                projected.positions[side][record as usize] = Some(i);
            }
        }

        for (i, aligned) in result.rows.iter().enumerate() {
            let records = [aligned.left, aligned.right];
            let visible = [0, 1].map(|side| {
                records[side].filter(|&record| projected.positions[side][record].is_some())
            });
            let kind = match (visible, aligned.kind) {
                ([None, None], _) => continue,
                (_, DiffKind::Unpaired) => DiffKind::Unpaired,
                ([Some(_), None], _) => DiffKind::Removed,
                ([None, Some(_)], _) => DiffKind::Added,
                (_, kind) => kind,
            };
            for side in [0, 1] {
                if let Some(record) = visible[side] {
                    projected.by_record[side][record] = Some(i);
                    projected.marks[side][record] = kind;
                    if kind == DiffKind::Unpaired {
                        projected.unpaired[side] += 1;
                    }
                }
            }
            if kind != DiffKind::Equal {
                projected.changed.push((i, kind));
            }
        }
        for (side, app) in [left, right].into_iter().enumerate() {
            projected.targets[side] = app
                .view()
                .row_indices
                .iter()
                .enumerate()
                .filter_map(|(i, &record)| {
                    (projected.marks[side][record as usize] != DiffKind::Equal).then_some(i)
                })
                .collect();
        }
        projected.alignment = AlignedRows::new(left, right, result, &projected);
        if let Some(layout) = &projected.alignment {
            projected.folds = unchanged_folds(layout, &projected, result, left);
        }
        projected
    }
}

#[derive(Clone, Copy)]
pub(super) struct AlignedColumn {
    pub(super) positions: [Option<usize>; 2],
    pub(super) width: usize,
}

pub(super) struct ColumnWindow {
    pub(super) slots: Vec<AlignedColumn>,
    pub(super) gutter: usize,
    pub(super) left_overflow: bool,
    pub(super) right_overflow: bool,
    pub(super) previewing: bool,
}

pub(super) struct DiffDecoration<'a> {
    diff: &'a DiffView,
    peer: &'a DataTable,
    pub(super) side: usize,
    pub(super) window: Option<AlignedWindow<'a>>,
    pub(super) columns: Option<&'a ColumnWindow>,
}

impl DiffDecoration<'_> {
    pub(super) fn marks(&self) -> &[DiffKind] {
        &self.diff.projection.marks[self.side]
    }

    pub(super) fn cell_changed(&self, record: usize, column: usize, value: &str) -> bool {
        if self.marks().get(record) != Some(&DiffKind::Changed) {
            return false;
        }
        let Some(pair) = self.diff.projection.by_record[self.side]
            .get(record)
            .copied()
            .flatten()
        else {
            return false;
        };
        let Some(peer_row) = self.diff.paired_records(pair)[1 - self.side] else {
            return false;
        };
        match self.diff.peer_columns[self.side]
            .get(column)
            .copied()
            .flatten()
        {
            Some(peer_column) => self.peer.cell(peer_row, peer_column) != value,
            None => !value.is_empty(),
        }
    }

    pub(super) fn is_right(&self) -> bool {
        self.side == 1
    }

    pub(super) fn cursor_on_collapsed_fold(&self, app: &App) -> bool {
        if app.table_focus != TableFocus::Data || app.view().transposed {
            return false;
        }
        let Some(window) = self.window else {
            return false;
        };
        window
            .slots
            .get(app.cursor.0)
            .copied()
            .and_then(|slot| window.folded_count(slot))
            .is_some()
    }

    pub(super) fn enter_opens_diff_fields(&self, app: &App) -> bool {
        if self.diff.error.is_some()
            || app.table_focus != TableFocus::Data
            || app.pending_key.is_some()
        {
            return false;
        }
        app.current_phys_row().is_some_and(|phys| {
            matches!(
                self.marks().get(phys as usize),
                Some(DiffKind::Changed | DiffKind::Added | DiffKind::Removed)
            ) && self.diff.pair_for(self.side, Some(phys)).is_some()
        })
    }
}

#[cfg(test)]
pub(super) fn set_test_diff_error(app: &mut App, err: Option<String>) {
    if let Some(diff) = app.file_diff.as_mut() {
        diff.error = err;
    }
}

fn peer_columns(left: &DataTable, right: &DataTable, result: &FileDiff) -> [Vec<Option<usize>>; 2] {
    let mut columns = [vec![None; left.num_cols()], vec![None; right.num_cols()]];
    for (a, b) in result
        .columns
        .iter()
        .filter_map(|column| column.left.zip(column.right))
    {
        columns[0][a] = Some(b);
        columns[1][b] = Some(a);
    }
    columns
}

#[derive(Debug)]
pub(super) struct DiffView {
    pub(super) right: Box<App>,
    options: DiffOptions,
    result: FileDiff,
    sources: [DataTable; 2],
    visible: [Arc<[u32]>; 2],
    epochs: [u64; 2],
    projection: Projection,
    peer_columns: [Vec<Option<usize>>; 2],
    error: Option<String>,
    stacked: bool,
    pub(super) active_right: bool,
    right_first: bool,
    window_pending: bool,
    terminal_area: Cell<Rect>,
    inspection: Option<Inspection>,
    only: Option<only::ChangesOnly>,
    fold_enabled: bool,
    open_folds: HashSet<usize>,
    fold_display: Option<FoldDisplay>,
    aligned_top: Cell<Option<usize>>,
}

impl App {
    pub fn open_file_diff(
        &mut self,
        other: DataTable,
        name: String,
        options: &DiffOptions,
        stacked: bool,
        standalone: bool,
    ) -> Result<bool, String> {
        let mut pane = App::new(other, None, None);
        pane.source_label = Some(name);
        self.open_comparison(pane, options, stacked, standalone)
    }

    pub fn open_comparison(
        &mut self,
        mut other: App,
        options: &DiffOptions,
        stacked: bool,
        standalone: bool,
    ) -> Result<bool, String> {
        if self.comparison_member {
            return Err("Close the current comparison before opening another".into());
        }
        let result = crate::file_diff::compare(&self.table, &other.table, options)?;
        let differs = result.differs();
        other.grid_yank = self.grid_yank.clone();
        other.background_previews = self.background_previews;
        other.light_theme = self.light_theme;
        other.mono_theme = self.mono_theme;
        other.comparison_member = true;
        self.comparison_member = true;
        let sources = [
            self.table.preview_snapshot(),
            other.table.preview_snapshot(),
        ];
        let visible = [
            Arc::clone(&self.view().row_indices),
            Arc::clone(&other.view().row_indices),
        ];
        let projection = Projection::new(self, &other, &result);
        let peer_columns = peer_columns(&self.table, &other.table, &result);
        let epochs = [self.view_epoch, other.view_epoch];
        let mut diff = DiffView {
            right: Box::new(other),
            options: options.clone(),
            result,
            epochs,
            sources,
            visible,
            projection,
            peer_columns,
            error: None,
            stacked,
            active_right: false,
            right_first: false,
            window_pending: false,
            terminal_area: Cell::new(Rect::new(0, 0, self.last_term_w.get(), self.last_term_h.get())),
            inspection: None,
            only: None,
            fold_enabled: standalone,
            open_folds: HashSet::new(),
            fold_display: None,
            aligned_top: Cell::new(None),
        };
        diff.update_fold_display();
        diff.sync_source_paths(self);
        if standalone {
            if let Some(&(i, _)) = diff.projection.changed.first() {
                diff.goto_pair(self, i);
            }
        } else {
            let current = self.current_phys_row();
            diff.follow(self, 0, current);
        }
        diff.follow_column(self);
        self.file_diff = Some(diff);
        Ok(differs)
    }

    pub(super) fn sync_table_viewports(&mut self, width: u16, height: u16) {
        let (left, right, _) = if let Some(diff) = self.file_diff.as_ref() {
            let area = Rect::new(0, 0, width, height);
            diff.terminal_area.set(area);
            diff.panes(area)
        } else {
            return self.sync_viewport_for_size(width, height);
        };
        self.sync_viewport_for_size(left.width, left.height);
        if let Some(diff) = self.file_diff.as_mut() {
            diff.right.sync_viewport_for_size(right.width, right.height);
        }
    }

    pub(super) fn active_right(&self) -> bool {
        self.file_diff
            .as_ref()
            .is_some_and(|diff| diff.active_right)
    }

    pub(super) fn active_table_mut(&mut self) -> &mut App {
        if self.active_right() {
            &mut self.file_diff.as_mut().expect("right pane is active").right
        } else {
            self
        }
    }

    pub(super) fn handle_file_diff_key(&mut self, key: KeyEvent) -> AppAction {
        // Once detached, both panes can use the same regular input dispatcher.
        let Some(mut diff) = self.file_diff.take() else {
            return AppAction::Continue;
        };
        match diff.handle_key(self, key) {
            WindowAction::Keep => {
                self.file_diff = Some(diff);
                AppAction::Continue
            }
            WindowAction::EditInVim { scope, line } => {
                self.file_diff = Some(diff);
                AppAction::EditInVim { scope, line }
            }
            WindowAction::KeepLeft => {
                self.clear_comparison_context();
                AppAction::Continue
            }
            WindowAction::KeepRight => {
                *self = *diff.right;
                self.clear_comparison_context();
                AppAction::Continue
            }
            WindowAction::Quit => AppAction::Quit,
        }
    }

    pub(super) fn handle_file_diff_paste(&mut self, text: &str) {
        let Some(mut diff) = self.file_diff.take() else {
            return;
        };
        if diff.inspection.is_none() && (diff.only.is_none() || !matches!(diff.active(self).mode, Mode::Normal)) {
            let active = diff.active(self);
            if matches!(active.mode, Mode::Normal) && active.table_focus == TableFocus::Data {
                diff.window_pending = false;
                diff.reveal_current_fold(self);
            }
            diff.active(self).paste_input(text);
            diff.refresh(self);
        } else if matches!(diff.active(self).mode, Mode::Help(_)) {
            diff.active(self).paste_input(text);
        }
        self.file_diff = Some(diff);
    }

    pub(super) fn refresh_file_diff(&mut self) {
        if let Some(mut diff) = self.file_diff.take() {
            diff.refresh(self);
            self.file_diff = Some(diff);
        }
    }

    fn clear_comparison_context(&mut self) {
        self.comparison_member = false;
        self.comparison_peer_path = None;
        self.files.peer_paths.clear();
    }
}

enum WindowAction {
    Keep,
    EditInVim { scope: VimScope, line: Option<std::num::NonZeroU32> },
    KeepLeft,
    KeepRight,
    Quit,
}

impl DiffView {
    fn active<'a>(&'a mut self, left: &'a mut App) -> &'a mut App {
        if self.active_right {
            &mut self.right
        } else {
            left
        }
    }

    fn sync_source_paths(&mut self, left: &mut App) {
        fn sync_outputs(pane: &mut App, peer: &App) {
            let paths = || peer.protected_output_paths().chain(peer.files.open_paths());
            if !pane.files.peer_paths.iter().map(|p| p.as_path()).eq(paths()) {
                pane.files.peer_paths = paths().map(ToOwned::to_owned).collect();
            }
        }
        sync_outputs(left, &self.right);
        sync_outputs(&mut self.right, left);
        left.comparison_peer_path
            .clone_from(&self.right.source_path);
        self.right
            .comparison_peer_path
            .clone_from(&left.source_path);
    }

    fn refresh(&mut self, left: &mut App) {
        // Saving the active pane can move its checkpoint without changing the table.
        self.sync_source_paths(left);
        let epochs = [left.view_epoch, self.right.view_epoch];
        if epochs == self.epochs {
            return;
        }
        self.epochs = epochs;
        let changed_data = !left.table.same_comparison_data(&self.sources[0])
            || !self.right.table.same_comparison_data(&self.sources[1]);
        if changed_data {
            self.sources = [
                left.table.preview_snapshot(),
                self.right.table.preview_snapshot(),
            ];
            match crate::file_diff::compare(&left.table, &self.right.table, &self.options) {
                Ok(result) => {
                    self.peer_columns = peer_columns(&left.table, &self.right.table, &result);
                    self.result = result;
                    self.error = None;
                }
                Err(error) => {
                    self.error = Some(error);
                    self.projection = Projection::default();
                }
            }
        }
        let visible = [&left.view().row_indices, &self.right.view().row_indices];
        if changed_data
            || visible
                .iter()
                .zip(&self.visible)
                .any(|(a, b)| !Arc::ptr_eq(a, b))
        {
            self.aligned_top.set(None);
            self.visible = visible.map(Arc::clone);
            if self.error.is_none() {
                self.projection = Projection::new(left, &self.right, &self.result);
                self.open_folds.clear();
                self.update_fold_display();
            }
            if let Some(only) = self.only.take() && self.error.is_none() {
                self.only = Some(only::ChangesOnly::new(left, self, only.cursor));
            }
        }
    }

    fn update_fold_display(&mut self) {
        self.fold_display = if self.fold_enabled {
            self.projection.alignment.as_ref().and_then(|layout| {
                FoldDisplay::new(layout.len, &self.projection.folds, &self.open_folds)
            })
        } else {
            None
        };
    }

    fn displayed_folds(&self, left: &App) -> Option<&FoldDisplay> {
        let ordinary_pane = |pane: &App| {
            let previews_replacement = matches!(&pane.mode, Mode::Command(cmd)
                if !cmd.history_search && super::ex::substitution_command(cmd.input.trim_start())
                    .is_some_and(|(_, body)| !body.is_empty()));
            !pane.view().wrap && !pane.view().transposed && !previews_replacement
                && !matches!(pane.mode, Mode::Search(_) | Mode::CellEdit(_) | Mode::HeaderEdit(_)
                    | Mode::VisualLine { .. } | Mode::VisualBlock { .. } | Mode::VisualCol { .. })
        };
        self.fold_display.as_ref().filter(|_| {
            self.error.is_none() && ordinary_pane(left) && ordinary_pane(&self.right)
        })
    }

    fn cursor_slot(&self, left: &App) -> Option<usize> {
        let side = usize::from(self.active_right);
        let pane = if self.active_right { &*self.right } else { left };
        self.projection.alignment.as_ref()?.slots[side].get(pane.cursor.0).copied()
    }

    fn folded_motion(&mut self, left: &mut App, key: KeyEvent) -> bool {
        let Some(folds) = self.displayed_folds(left) else {
            return false;
        };
        let pane = if self.active_right { &*self.right } else { &*left };
        if !matches!(pane.mode, Mode::Normal) || pane.pending_key.is_some()
            || pane.table_focus != TableFocus::Data
        {
            return false;
        }
        let Some(delta) = vertical_motion(key, pane.viewport_rows) else {
            return false;
        };
        let (forward, stride) = (delta > 0, delta.unsigned_abs());
        let Some(slot) = self.cursor_slot(left) else { return false; };
        let index = folds.index(slot);
        let side = usize::from(self.active_right);
        let layout = self.projection.alignment.as_ref().expect("folds have aligned rows");
        let slots = &layout.slots[side];
        let count = pane.count_buf.parse::<usize>().ok().unwrap_or(1).saturating_mul(stride);
        let row = |slot| slots.binary_search(&slot).ok();
        let eligible = if forward {
            folds.displayed[index + 1..].iter().copied().filter_map(row).take(count).last()
        } else {
            folds.displayed[..index].iter().rev().copied().filter_map(row).take(count).last()
        };
        if eligible.is_none() && !forward && stride == 1 && pane.count_buf.is_empty() && pane.cursor.0 == 0 {
            // Preserve Up from the first row into headers and file metadata.
            return false;
        }
        let pane = self.active(left);
        pane.clear_prefixes();
        if let Some(position) = eligible {
            set_record_cursor(pane, position);
            let record = pane.current_phys_row();
            self.follow(left, side, record);
        }
        true
    }

    fn aligned_viewport_jump(&mut self, left: &mut App, motion: char) -> bool {
        let side = usize::from(self.active_right);
        let active = self.active(left);
        if !matches!(active.mode, Mode::Normal) || active.pending_key.is_some()
            || active.table_focus != TableFocus::Data
        {
            return false;
        }
        let count = active.count_buf.parse::<usize>().ok().unwrap_or(1);
        let area = self.terminal_area.get();
        if area.height == u16::MAX {
            return false;
        }
        let (a, b, _) = self.panes(area);
        let Some(windows) = aligned_windows(self, left, a, b) else {
            return false;
        };
        let window = windows[side];
        let offset = count.saturating_sub(1);
        let target = match motion {
            'H' => window.start.saturating_add(offset),
            'M' => window.start + window.end.saturating_sub(window.start).saturating_sub(1) / 2,
            _ => window.end.saturating_sub(1).saturating_sub(offset),
        };
        let nearest = (window.start..window.end)
            .filter_map(|index| window.slots.binary_search(&window.original(index)).ok()
                .map(|position| (index, position)))
            .min_by_key(|&(index, _)| (index.abs_diff(target), if motion == 'L' { index > target } else { index < target }))
            .map(|(_, position)| position);
        let pane = self.active(left);
        pane.clear_prefixes();
        pane.status_msg = None;
        if let Some(position) = nearest {
            set_record_cursor(pane, position);
            let record = pane.current_phys_row();
            self.follow(left, side, record);
        }
        true
    }

    fn change_fold(&mut self, left: &mut App, operation: char) {
        if operation == 'i' {
            self.fold_enabled = !self.fold_enabled;
        } else if let Some(slot) = self.cursor_slot(left)
            && let Some(fold) = self.projection.folds.iter().find(|range| range.contains(&slot))
        {
            let start = fold.start;
            let open = operation == 'o' || (operation == 'a' && !self.open_folds.contains(&start));
            if open {
                self.open_folds.insert(start);
            } else {
                self.fold_enabled = true;
                self.open_folds.remove(&start);
            }
        }
        self.update_fold_display();
        self.move_to_fold_start(left);
    }

    fn move_to_fold_start(&mut self, left: &mut App) {
        let side = usize::from(self.active_right);
        let position = self.cursor_slot(left).and_then(|slot| {
            let start = self.displayed_folds(left)?.at(slot)?.start;
            self.projection.alignment.as_ref()?.slots[side].binary_search(&start).ok()
        });
        if let Some(position) = position {
            let pane = self.active(left);
            if pane.table_focus == TableFocus::Data {
                set_record_cursor(pane, position);
                let record = pane.current_phys_row();
                self.follow(left, side, record);
            }
        }
    }

    fn reveal_current_fold(&mut self, left: &App) {
        if let Some(slot) = self.cursor_slot(left)
            && let Some(fold) = self.displayed_folds(left).and_then(|folds| folds.at(slot))
        {
            self.open_folds.insert(fold.start);
            self.update_fold_display();
        }
    }

    fn panes(&self, area: Rect) -> (Rect, Rect, Option<Rect>) {
        let outer = Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).split(area);
        let [mut first, second] = Layout::default()
            .direction(if self.stacked {
                Direction::Vertical
            } else {
                Direction::Horizontal
            })
            .constraints([Constraint::Percentage(50), Constraint::Percentage(50)])
            .areas(outer[1]);
        let divider = if self.stacked && first.height > 1 && second.height > 0 {
            first.height -= 1;
            Some(Rect::new(first.x, first.bottom(), first.width, 1))
        } else if !self.stacked && first.width > 1 && second.width > 0 {
            first.width -= 1;
            Some(Rect::new(first.right(), first.y, 1, first.height))
        } else {
            None
        };
        if self.right_first {
            (second, first, divider)
        } else {
            (first, second, divider)
        }
    }

    fn position_record(&self, app: &mut App, side: usize, record: usize) {
        if let Some(i) = self.projection.positions[side]
            .get(record)
            .copied()
            .flatten()
        {
            if app.view().transposed {
                app.cursor.1 = i + usize::from(app.table.headers().is_some());
            } else {
                app.cursor.0 = i;
            }
            app.table_focus = TableFocus::Data;
            app.clamp_cursor_and_scroll();
        }
    }

    fn pair_for(&self, side: usize, record: Option<u32>) -> Option<usize> {
        self.projection.by_record[side]
            .get(record? as usize)
            .copied()
            .flatten()
    }

    fn paired_records(&self, i: usize) -> [Option<usize>; 2] {
        let row = &self.result.rows[i];
        [0, 1].map(|side| {
            let record = if side == 0 { row.left } else { row.right };
            record.filter(|&index| {
                self.projection.positions[side]
                    .get(index)
                    .is_some_and(Option::is_some)
            })
        })
    }

    fn goto_pair(&mut self, left: &mut App, i: usize) {
        let [a, b] = self.paired_records(i);
        if let Some(index) = a {
            self.position_record(left, 0, index);
        }
        if let Some(index) = b
            && let Some(position) = self.projection.positions[1][index]
        {
            set_record_cursor(&mut self.right, position);
        }
        if [a, b][usize::from(self.active_right)].is_none() {
            self.active_right = b.is_some();
        }
    }

    fn jump_to_pair(&mut self, left: &mut App, i: usize, field: Option<usize>) {
        let before = [left.jump_position(), self.right.jump_position()];
        self.goto_pair(left, i);
        if let Some(field) = field {
            self.focus_list_field(left, i, field);
        }
        let [a, b] = before;
        let origin = if self.active_right { b } else { a };
        self.active(left).record_jump(origin);
    }

    fn follow(&mut self, left: &mut App, side: usize, record: Option<u32>) {
        let Some(index) = self.pair_for(side, record) else {
            return;
        };
        if side == 0 {
            if let Some(index) = self.result.rows[index].right
                && let Some(position) = self.projection.positions[1][index]
            {
                set_record_cursor(&mut self.right, position);
            }
        } else if let Some(index) = self.result.rows[index].left {
            self.position_record(left, 0, index);
        }
    }

    fn follow_column(&mut self, left: &mut App) {
        let side = usize::from(self.active_right);
        let (active, peer): (&App, &mut App) = if self.active_right {
            (&self.right, left)
        } else {
            (left, &mut self.right)
        };
        if self.error.is_some() || active.view().transposed || peer.view().transposed {
            return;
        }
        let Some(column) = active.current_phys_col()
            .and_then(|column| self.peer_columns[side].get(column).copied().flatten())
        else {
            return;
        };
        let order = &peer.view().col_order;
        // Prefer the same visible occurrence when both panes show a column more than once.
        let position = if order.get(active.cursor.1) == Some(&column) {
            Some(active.cursor.1)
        } else {
            order.iter().position(|&candidate| candidate == column)
        };
        if let Some(position) = position {
            peer.cursor.1 = position;
            peer.clamp_cursor_and_scroll();
        }
    }

    fn jump(&mut self, left: &mut App, forward: bool, count: usize) {
        if self.error.is_some() {
            self.active(left).status_msg = Some("Differences unavailable".into());
            return;
        }
        let side = usize::from(self.active_right);
        let cols = &self.projection.targets[side];
        let active = if self.active_right {
            &*self.right
        } else {
            &*left
        };
        let in_data = active.table_focus == TableFocus::Data;
        let position = in_data
            .then(|| active.current_phys_row())
            .flatten()
            .and_then(|i| self.projection.positions[side][i as usize]);
        let start = position.map_or(0, |p| {
            cols.partition_point(|&i| if forward { i <= p } else { i < p })
        });
        let next = if forward {
            start.checked_add(count - 1)
        } else if position.is_none() && in_data {
            cols.len().checked_sub(count)
        } else {
            start.checked_sub(count)
        };
        if let Some(&target) = next.and_then(|i| cols.get(i)) {
            let record = active.view().row_indices[target];
            if let Some(pair) = self.pair_for(side, Some(record)) {
                self.jump_to_pair(left, pair, None);
                return;
            }
        }

        if cols.is_empty() {
            let other_targets = &self.projection.targets[1 - side];
            let peer_index = if forward {
                Some(count - 1)
            } else {
                other_targets.len().checked_sub(count)
            };
            if let Some(&target) = peer_index.and_then(|i| other_targets.get(i)) {
                let record = self.other(left).view().row_indices[target];
                if let Some(pair) = self.pair_for(1 - side, Some(record)) {
                    self.jump_to_pair(left, pair, None);
                    return;
                }
            }
        }
        self.active(left).status_msg = Some(
            if forward {
                "No later difference"
            } else {
                "No earlier difference"
            }
            .into(),
        );
    }

    /// Transfer one value using actual record and column pairs, never display offsets.
    fn transfer(&mut self, left: &mut App, push: bool) -> Result<(), String> {
        if self.error.is_some() || left.view().transposed || self.right.view().transposed {
            return Err("Return to an aligned comparison to transfer values".into());
        }
        let side = usize::from(self.active_right);
        let active = if self.active_right { &*self.right } else { &*left };
        let (pair, columns) = if let Some(only) = &self.only {
            let (pair, field) = only.selection(self).ok_or("No changed field here")?;
            let col = &self.result.columns[field];
            (pair, [col.left, col.right])
        } else if let Some(panel) = &self.inspection {
            let col = self.result.columns.get(panel.cursor).ok_or("No field here")?;
            (panel.row.ok_or("No paired records")?, [col.left, col.right])
        } else {
            let i = self.pair_for(side, active.current_phys_row()).ok_or("No paired records")?;
            let col = active.current_phys_col().ok_or("Choose a data column")?;
            let mut cols = [None; 2];
            cols[side] = Some(col);
            cols[1 - side] = self.peer_columns[side].get(col).copied().flatten();
            (i, cols)
        };
        let [Some(a), Some(b)] = self.paired_records(pair) else {
            return Err("Cannot transfer an unpaired record".into());
        };
        let [Some(c), Some(d)] = columns else {
            return Err("Cannot transfer an unmatched field".into());
        };
        if !left.view().col_order.contains(&c) || !self.right.view().col_order.contains(&d) {
            return Err("Reveal both fields before transferring a value".into());
        }
        let (target, row, column, value) = if self.active_right ^ push {
            (&mut *self.right, b, d, left.table.cell(a, c).into_owned())
        } else {
            (&mut *left, a, c, self.right.table.cell(b, d).into_owned())
        };
        target.editable_column(column)?;
        if target.table.cell(row, column) == value {
            return Err("Fields already match".into());
        }
        let hidden = target.commit_cell_changes(
            vec![(row, column, value)], target.cursor, "Take paired field".into(),
        )?;
        target.report_grid_edit("Updated", 1, hidden);
        if push {
            self.active(left).status_msg = Some("Pushed field · undo in the other pane".into());
        }
        self.refresh(left);
        self.reveal_current_fold(left);
        Ok(())
    }

    fn handle_key(&mut self, left: &mut App, key: KeyEvent) -> WindowAction {
        let plain_key = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let in_fields = self.inspection.as_ref().is_some_and(|p| p.panel == DiffPanel::Fields);
        let in_grid = self.inspection.is_none() && !self.window_pending;
        let active = self.active(left);
        if active.review.is_some() {
            active.handle_key(key);
            self.refresh(left);
            return WindowAction::Keep;
        }
        if matches!(active.mode, Mode::Normal) && let Some(only) = &mut self.only {
            if self.window_pending {
                self.window_pending = false;
                return self.window_key(left, key, plain_key);
            }
            let table_command = (plain_key && matches!(key.code, KeyCode::Char(':' | 'u')))
                || (key.modifiers.contains(KeyModifiers::CONTROL) && key.code == KeyCode::Char('r'));
            if table_command {
                only.clear_prefix();
            } else {
                self.only_key(left, key);
                return WindowAction::Keep;
            }
        }
        let active = self.active(left);
        if in_grid && plain_key && matches!(active.mode, Mode::Normal)
            && active.table_focus == TableFocus::Data
            && matches!((active.pending_key, key.code),
                (Some('d'), KeyCode::Char('w' | 'o' | 'p')) | (None, KeyCode::Char('.')))
            && let Some(slot) = self.cursor_slot(left)
            && self.displayed_folds(left).is_some_and(|folds| folds.at(slot).is_some())
        {
            self.active(left).reject_table_edit("Expand the folded records with zo first");
            return WindowAction::Keep;
        }
        let active = self.active(left);
        if plain_key && matches!(active.mode, Mode::Normal) {
            if in_fields && key.code == KeyCode::Char('d') {
                active.pending_key = Some('d');
                return WindowAction::Keep;
            }
            if (in_fields || in_grid)
                && active.pending_key == Some('d')
                && matches!(key.code, KeyCode::Char('o' | 'p'))
            {
                if in_grid && active.table_focus != TableFocus::Data {
                    active.reject_table_edit("Move to a data row before transferring a field with do/dp");
                    return WindowAction::Keep;
                }
                active.clear_prefixes();
                // The request consumes repeat here. A successful commit also
                // clears the target, but a refused push must leave the peer alone.
                active.last_table_edit = None;
                match self.transfer(left, key.code == KeyCode::Char('p')) {
                    Ok(()) => self.inspection = None,
                    Err(error) => {
                        self.inspection = None;
                        self.active(left).status_msg = Some(error);
                    }
                }
                return WindowAction::Keep;
            }
            if in_fields {
                active.clear_prefixes();
            }
        } else if in_fields && matches!(active.mode, Mode::Normal) {
            active.clear_prefixes();
        }
        if let Some(panel) = &self.inspection {
            let topic = match panel.panel {
                DiffPanel::Rows => "diffonly",
                DiffPanel::Fields => "diffdetail",
                DiffPanel::Columns => "diffcolumns",
                DiffPanel::Metadata => "diffmeta",
            };
            let active = self.active(left);
            if active.help_return.is_some() {
                active.handle_key(key);
                return WindowAction::Keep;
            }
            if key.code == KeyCode::F(1) {
                active.open_context_help(topic);
                return WindowAction::Keep;
            }
            self.inspect_key(left, key);
            return WindowAction::Keep;
        }
        let plain = !key
            .modifiers
            .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        if self.window_pending {
            self.window_pending = false;
            return self.window_key(left, key, plain);
        }
        let active = self.active(left);
        if matches!(active.mode, Mode::Normal)
            && (matches!(key.code, KeyCode::PageUp | KeyCode::PageDown)
                || (key.modifiers.contains(KeyModifiers::CONTROL)
                    && matches!(key.code, KeyCode::Char('f' | 'F' | 'b' | 'B' | 'd' | 'D' | 'u' | 'U')))
                || (plain && active.pending_key == Some('z')
                    && matches!(key.code, KeyCode::Char('z' | 't' | 'b'))))
        {
            self.aligned_top.set(None);
        }

        if self.folded_motion(left, key) {
            return WindowAction::Keep;
        }
        if plain && let KeyCode::Char(motion @ ('H' | 'M' | 'L')) = key.code
            && self.aligned_viewport_jump(left, motion)
        {
            return WindowAction::Keep;
        }
        let active = self.active(left);
        if matches!(active.mode, Mode::Normal) && active.pending_key == Some('z') && plain
            && let KeyCode::Char(operation @ ('i' | 'o' | 'c' | 'a')) = key.code
        {
            active.clear_prefixes();
            self.change_fold(left, operation);
            return WindowAction::Keep;
        }
        let normal_record = matches!(active.mode, Mode::Normal) && active.table_focus == TableFocus::Data;
        let count = active.count_buf.parse::<usize>().ok();
        let delete_count = if normal_record && plain {
            match (active.pending_key, key.code, active.last_table_edit.as_ref()) {
                (Some('d'), KeyCode::Char('d'), _) => count.unwrap_or(1),
                (None, KeyCode::Char('.'), Some(super::TableEdit::RemoveRows(previous))) => count.unwrap_or(*previous),
                _ => 0,
            }
        } else { 0 };
        let first = active.cursor.0;
        let targets_record = normal_record && !matches!(active.pending_key, Some('[' | ']')) &&
            (matches!(key.code, KeyCode::F(2)) || (plain && matches!(key.code,
                KeyCode::Enter | KeyCode::Char('.' | 'y' | 'Y' | 'i' | 'I' | 'a' | 'c' | 'o' | 'O' | 'v' | 'V' | 'p' | 'P' | ' ' | 'K' | '*' | '#' | '=' | '!' | '<' | '>')
            )));
        let deletes_range = delete_count > 1 && self.displayed_folds(left).is_some();
        if delete_count > 0 && let Some(folds) = self.displayed_folds(left)
            && let Some(layout) = &self.projection.alignment
            && layout.slots[usize::from(self.active_right)].iter().skip(first).take(delete_count)
                .any(|&slot| folds.at(slot).is_some())
        {
            let active = self.active(left);
            active.reject_table_edit("Selection crosses a fold · zi to expand before removing rows");
            return WindowAction::Keep;
        }
        if targets_record {
            // Edits and row inspectors operate on a real, revealed record.
            self.reveal_current_fold(left);
        }
        let side = usize::from(self.active_right);
        if targets_record && key.code == KeyCode::Enter && self.error.is_none() {
            let active = self.active(left);
            if active.pending_key.is_none()
                && let Some(record) = active.current_phys_row()
                && matches!(self.projection.marks[side].get(record as usize),
                    Some(DiffKind::Changed | DiffKind::Added | DiffKind::Removed))
                && let Some(row) = self.pair_for(side, Some(record))
            {
                let first_change = (0..self.result.columns.len()).position(|col| {
                    let [a, b] = values(left, self, row, col);
                    a != b
                }).unwrap_or(0);
                let active = self.active(left);
                active.clear_prefixes();
                active.last_interrupt = None;
                self.open_inspection(DiffPanel::Fields, Some(row), first_change);
                return WindowAction::Keep;
            }
        }
        let active = self.active(left);
        if matches!(active.mode, Mode::Normal) {
            if plain
                && key.code == KeyCode::Char('c')
                && let Some(prefix @ ('[' | ']')) = active.pending_key
            {
                let count = active.take_count().unwrap_or(1);
                active.clear_prefixes();
                self.jump(left, prefix == ']', count);
                return WindowAction::Keep;
            }
            if active.pending_key.is_none()
                && key.modifiers.contains(KeyModifiers::CONTROL)
                && matches!(key.code, KeyCode::Char('w' | 'W'))
            {
                // Following the peer may change this pane's focus and row.
                // Never carry the old pane's edit count across a window command.
                active.clear_prefixes();
                self.window_pending = true;
                return WindowAction::Keep;
            }
        }
        let active = self.active(left);
        let before = active.current_phys_row();
        let before_focus = active.table_focus;
        let before_column = active.current_phys_col();
        let searching = matches!(active.mode, Mode::Search(_));
        let in_editor = matches!(active.mode, Mode::CellEdit(_) | Mode::HeaderEdit(_));
        let editing = in_editor || matches!(active.mode, Mode::VisualBlock { .. })
            || (plain && (active.pending_key == Some('d') && matches!(key.code, KeyCode::Char('d' | 'w'))
                || matches!(key.code, KeyCode::Char('p' | 'P' | '.'))));
        let goes_to_start = plain && key.code == KeyCode::Char('g')
            && active.pending_key == Some('g')
            && (active.count_buf.is_empty() || active.count_buf == "1");
        let follows_history = matches!(active.mode, Mode::Normal)
            && active.pending_key.is_none() && super::jump_list::history_direction(key).is_some();
        let epoch = active.view_epoch;
        let action = active.handle_key(key);
        let after = active.current_phys_row();
        let after_column = active.current_phys_col();
        self.refresh(left);
        if deletes_range && self.active(left).view_epoch != epoch {
            self.fold_enabled = false;
            self.update_fold_display();
        }
        match action {
            AppAction::Quit => return self.close_active(),
            AppAction::EditInVim { scope, line } => return WindowAction::EditInVim { scope, line },
            AppAction::QuitAll { force } => {
                if force
                    || (!left.history.has_unsaved_changes_for_quit() && !left.files.has_unsaved()
                        && !self.right.history.has_unsaved_changes_for_quit() && !self.right.files.has_unsaved())
                {
                    return WindowAction::Quit;
                }
                self.active(left).status_msg =
                    Some("Unsaved changes in a pane. Save them or use :qa! to discard.".into());
            }
            AppAction::InspectDiff(DiffPanel::Rows) => {
                if self.error.is_some() {
                    self.active(left).status_msg = Some("Differences unavailable".into());
                } else if self.only.take().is_none() {
                    self.only = Some(only::ChangesOnly::new(left, self, 0));
                }
            }
            AppAction::InspectDiff(panel) => {
                let selected = self.only.take().and_then(|only| only.selection(self));
                let row = selected.map(|(pair, _)| pair).or_else(|| self.pair_for(side, after));
                if self.error.is_some() || (panel == DiffPanel::Fields && row.is_none()) {
                    self.active(left).status_msg =
                        Some("No comparison fields for this record".into());
                } else {
                    let field = selected.filter(|_| panel == DiffPanel::Fields).map_or(0, |(_, col)| col);
                    self.open_inspection(panel, row, field);
                }
            }
            AppAction::Continue => {
                // Header and comment matches share coordinates with row 1.
                // Follow a record only when the search actually lands on one.
                let moved = self.active(left).table_focus == TableFocus::Data && if searching {
                    key.code == KeyCode::Enter
                } else {
                    before != after || before_focus != TableFocus::Data
                };
                if matches!(self.active(left).mode, Mode::Normal) {
                    let at_fold_marker = follows_history && self.cursor_slot(left).is_some_and(|slot| {
                        self.displayed_folds(left).and_then(|folds| folds.at(slot))
                            .is_some_and(|fold| fold.start == slot)
                    });
                    let committed = editing && self.active(left).view_epoch != epoch;
                    if committed || (moved && !goes_to_start && !at_fold_marker && self.active(left).view_epoch == epoch) {
                        // A jump to a record inside a closed fold reveals that record.
                        self.reveal_current_fold(left);
                    } else if self.active(left).view_epoch != epoch {
                        self.move_to_fold_start(left);
                    }
                    if moved {
                        let record = self.active(left).current_phys_row();
                        self.follow(left, side, record);
                    }
                    // Tab may have moved inside a draft. On exit, follow the
                    // final field using the mapping refreshed after any commit.
                    if in_editor || (self.active(left).view_epoch == epoch
                        && (before_column != after_column || (searching && key.code == KeyCode::Enter)))
                    {
                        self.follow_column(left);
                    }
                }
            }
        }
        WindowAction::Keep
    }

    fn open_inspection(&mut self, panel: DiffPanel, row: Option<usize>, cursor: usize) {
        let label_width = if panel == DiffPanel::Fields {
            self.result.columns.iter()
                .map(|col| sanitize_single_line(&col.label).width())
                .max().unwrap_or(0).clamp(8, 18)
        } else {
            0
        };
        let inspection = Inspection {
            panel,
            cursor,
            row,
            top: Cell::new(0),
            value_scroll: None,
            value_scroll_limit: Cell::new(None),
            pending_g: false,
            label_width,
        };
        let height = inspection_inner_height(panel, self.terminal_area.get().height);
        inspection.top.set(cursor.saturating_sub(inspection.list_rows(height) / 2));
        self.inspection = Some(inspection);
    }

    fn close_active(&self) -> WindowAction {
        if self.active_right {
            WindowAction::KeepLeft
        } else {
            WindowAction::KeepRight
        }
    }

    fn other<'a>(&'a self, left: &'a App) -> &'a App {
        if self.active_right { left } else { &self.right }
    }

    fn window_key(&mut self, left: &mut App, key: KeyEvent, plain: bool) -> WindowAction {
        match key.code {
            KeyCode::Char('w' | 'W') if plain || key.modifiers.contains(KeyModifiers::CONTROL) => {
                self.active_right = !self.active_right
            }
            KeyCode::Char(direction @ ('h' | 'l' | 'j' | 'k')) if plain => {
                if self.stacked == matches!(direction, 'j' | 'k') {
                    self.active_right = if matches!(direction, 'h' | 'k') {
                        self.right_first
                    } else {
                        !self.right_first
                    };
                }
            }
            KeyCode::Char(direction @ ('H' | 'J' | 'K' | 'L')) if plain => {
                self.stacked = matches!(direction, 'J' | 'K');
                self.right_first = if matches!(direction, 'H' | 'K') {
                    self.active_right
                } else {
                    !self.active_right
                };
            }
            KeyCode::Char('c' | 'q') if plain => {
                if self.active(left).history.has_unsaved_changes_for_quit() || self.active(left).files.has_unsaved() {
                    self.active(left).status_msg = Some("Save this pane before closing it".into());
                } else {
                    return self.close_active();
                }
            }
            _ => {}
        }
        WindowAction::Keep
    }

    fn inspect_key(&mut self, left: &mut App, key: KeyEvent) {
        let plain = !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
        let close = key.code == KeyCode::Esc || (plain && key.code == KeyCode::Char('q'))
            || (key.code == KeyCode::Char('c') && key.modifiers.contains(KeyModifiers::CONTROL));
        let Some(panel) = self.inspection.as_mut() else {
            return;
        };
        if close {
            panel.pending_g = false;
            if panel.value_scroll.take().is_none() {
                self.inspection = None;
                self.active(left).clear_prefixes();
            }
            return;
        }
        let was_pending_g = std::mem::take(&mut panel.pending_g);
        if plain && key.code == KeyCode::Char('g') && !was_pending_g {
            panel.pending_g = true;
            return;
        }
        let first = plain && (key.code == KeyCode::Home
            || (key.code == KeyCode::Char('g') && was_pending_g));
        let last = plain && matches!(key.code, KeyCode::Char('G') | KeyCode::End);
        let inner_height = inspection_inner_height(panel.panel, self.terminal_area.get().height);
        if let Some(offset) = panel.value_scroll.as_mut() {
            let limit = panel.value_scroll_limit.get().unwrap_or(usize::MAX);
            let expanded_page = ((inner_height / 2) as usize).saturating_sub(2);
            if first {
                *offset = 0;
            } else if last {
                *offset = limit;
            } else if let Some(delta) = vertical_motion(key, expanded_page) {
                *offset = (*offset).min(limit).saturating_add_signed(delta).min(limit);
            }
            return;
        }
        let page = panel.list_rows(inner_height).max(1);
        let len = inspection_len(&self.result, panel.panel);
        if first {
            panel.cursor = 0;
            panel.top.set(0);
            return;
        }
        if last {
            panel.cursor = len.saturating_sub(1);
            panel.top.set(len.saturating_sub(page));
            return;
        }
        if let Some(delta) = vertical_motion(key, page) {
            panel.cursor = panel.cursor.saturating_add_signed(delta).min(len.saturating_sub(1));
            if delta.unsigned_abs() > 1 {
                panel.top.set(panel.top.get().saturating_add_signed(delta).min(len.saturating_sub(page)));
            }
            return;
        }
        if key.code == KeyCode::Enter && len > 0 {
            panel.value_scroll = Some(0);
            panel.value_scroll_limit.set(None);
        }
    }
}

fn set_record_cursor(app: &mut App, position: usize) {
    if app.view().transposed {
        app.cursor.1 = position + usize::from(app.table.headers().is_some());
    } else {
        app.cursor.0 = position;
    }
    app.table_focus = TableFocus::Data;
    app.clamp_cursor_and_scroll();
}

fn aligned_windows<'a>(
    diff: &'a DiffView,
    left: &App,
    a: Rect,
    b: Rect,
) -> Option<[AlignedWindow<'a>; 2]> {
    let right = &*diff.right;
    if [left, right]
        .iter()
        .any(|app| app.view().wrap || app.view().transposed)
    {
        return None;
    }
    let layout = diff.projection.alignment.as_ref()?;
    let folds = diff.displayed_folds(left);
    // Unfolded panes preserve the existing scrolling model when no filler is needed.
    if folds.is_none() && !layout.has_filler {
        return None;
    }
    let len = folds.map_or(layout.len, |folds| folds.displayed.len());
    let display_slot = |slot| folds.map_or(slot, |folds| folds.index(slot));
    let heights = [a.height, b.height];
    let apps = [left, right];
    let banners = [0, 1].map(|side| apps[side].has_visible_meta_banner_for_height(heights[side]));
    let reserve_meta = banners[0] || banners[1];
    let side = usize::from(diff.active_right);
    let active = apps[side];
    let bodies = [0, 1].map(|side| {
        let chrome = super::render::chrome_rows_for_height(apps[side], heights[side]);
        heights[side].saturating_sub(chrome + u16::from(reserve_meta && !banners[side]))
            as usize
    });
    let mut body = bodies[0].min(bodies[1]);
    let active_has_inline_draft = matches!(
        &active.mode,
        Mode::CellEdit(draft) if draft.new_row_fields(bodies[side]).is_some()
    );
    if active_has_inline_draft {
        body = body.saturating_sub(1);
    }
    if body == 0 {
        return None;
    }
    let slots = &layout.slots[side];
    let remember_top = matches!(active.mode, Mode::Normal);
    let projected_top = || {
        if active.scroll_offset.0 == 0 {
            0
        } else {
            slots.get(active.scroll_offset.0).copied().unwrap_or(0)
        }
    };
    // Keep the top in alignment coordinates even when a fold's display height changes.
    let mut start = display_slot(if remember_top {
        diff.aligned_top.get().unwrap_or_else(projected_top)
    } else {
        projected_top()
    });
    if let Some(&cursor) = slots.get(active.cursor.0) {
        let cursor = display_slot(cursor);
        let margin = super::SCROLLOFF_ROWS.min((body - 1) / 2);
        start = start.clamp((cursor + margin + 1).saturating_sub(body), cursor.saturating_sub(margin));
    }
    start = start.min(len.saturating_sub(body));
    if remember_top && len > 0 {
        diff.aligned_top.set(Some(folds.map_or(start, |folds| folds.displayed[start])));
    }
    Some([0, 1].map(|side| AlignedWindow {
        slots: &layout.slots[side],
        start,
        end: (start + body).min(len),
        reserve_meta,
        folds,
    }))
}

/// Builds shared display slots without adding entries to either pane's column order.
fn comparison_columns(
    left: &App,
    right: &App,
    peers: &[Vec<Option<usize>>; 2],
) -> Option<Vec<[Option<usize>; 2]>> {
    let left_cols = &left.view().col_order;
    let right_cols = &right.view().col_order;
    if left_cols.len() == right_cols.len()
        && left_cols
            .iter()
            .zip(right_cols)
            .all(|(&a, &b)| peers[0][a] == Some(b))
    {
        return (!left_cols.is_empty()).then(|| {
            (0..left_cols.len()).map(|i| [Some(i), Some(i)]).collect()
        });
    }
    let mut right_positions = vec![None; right.table.num_cols()];
    for (position, &col) in right_cols.iter().enumerate() {
        if right_positions[col].replace(position).is_some() {
            return None;
        }
    }

    let mut slots = Vec::with_capacity(left_cols.len().max(right_cols.len()));
    let mut right_start = 0;
    let mut has_pair = false;
    let mut seen_left = std::collections::HashSet::new();
    for (position, &col) in left_cols.iter().enumerate() {
        if !seen_left.insert(col) {
            return None;
        }
        let right_position = peers[0][col].and_then(|peer| right_positions[peer]);
        if let Some(other) = right_position {
            if other < right_start {
                return None;
            }
            slots.extend((right_start..other).map(|i| [None, Some(i)]));
            right_start = other + 1;
            has_pair = true;
        }
        slots.push([Some(position), right_position]);
    }
    slots.extend((right_start..right_cols.len()).map(|i| [None, Some(i)]));
    (has_pair || left_cols.is_empty() || right_cols.is_empty()).then_some(slots)
}

fn aligned_columns(
    diff: &DiffView,
    left: &App,
    areas: [Rect; 2],
    rows: Option<[AlignedWindow<'_>; 2]>,
) -> Option<ColumnWindow> {
    let apps = [left, &diff.right];
    if diff.error.is_some()
        || apps
            .iter()
            .any(|app| app.view().transposed || app.view().pinned_cols != 0)
    {
        return None;
    }
    let slots = comparison_columns(left, &diff.right, &diff.peer_columns)?;
    let pane_width = areas[0].width.min(areas[1].width);
    let gutter = apps
        .iter()
        .map(|app| super::grid::compute_gutter_width(app, app.view().row_indices.len(), pane_width))
        .max()
        .unwrap_or(0);
    let budget = usize::from(pane_width).saturating_sub(gutter);
    if budget == 0 {
        return None;
    }
    let overflow_width = |index| usize::from(index + 1 < slots.len() && budget > 1);

    let samples: [std::ops::Range<usize>; 2] = [0, 1].map(|side| {
        if let Some(rows) = rows {
            return rows[side].sample_rows();
        }
        let app = apps[side];
        let count = app.view().row_indices.len();
        let start = app.scroll_offset.0.min(count);
        start
            ..start
                .saturating_add(usize::from(areas[side].height))
                .min(count)
    });
    let column_width = |index: usize| {
        slots[index]
            .iter()
            .enumerate()
            .filter_map(|(side, column)| {
                column.map(|column| {
                    super::grid::comparison_column_width(apps[side], column, samples[side].clone())
                })
            })
            .max()
            .unwrap_or(1)
            .min(budget)
    };
    let side = usize::from(diff.active_right);
    let active = apps[side];
    let preview = if let Mode::Command(cmd) = &active.mode
        && !cmd.history_search
        && let Ok(Some(query)) = active.substitute_preview(&cmd.input)
    {
        active.substitute_summary(&query).and_then(|summary| summary.first.map(|(_, column)| column))
    } else {
        None
    };
    let focus = preview.unwrap_or(active.cursor.1);
    let cursor = slots
        .iter()
        .position(|position| position[side] == Some(focus))
        .unwrap_or(0);
    let saved = active.rendered_col_start.get();
    let preferred_start = if saved == 0 {
        0
    } else {
        slots
            .iter()
            .position(|position| position[side] == Some(saved))
            .unwrap_or(0)
    };
    let mut start = cursor;
    let cursor_budget = budget - overflow_width(cursor);
    let cursor_width = column_width(cursor).min(cursor_budget);
    let mut used = cursor_width;
    while start > preferred_start {
        let width = column_width(start - 1) + super::grid::COL_GAP;
        if used + width > cursor_budget {
            break;
        }
        used += width;
        start -= 1;
    }

    let mut visible = Vec::new();
    let mut remaining = budget;
    for (index, &positions) in slots.iter().enumerate().skip(start) {
        let width = if index == cursor {
            cursor_width
        } else {
            column_width(index)
        };
        if width > remaining.saturating_sub(overflow_width(index)) {
            break;
        }
        visible.push(AlignedColumn { positions, width });
        remaining = remaining.saturating_sub(width + super::grid::COL_GAP);
        if remaining == 0 {
            break;
        }
    }
    let right_overflow = start + visible.len() < slots.len();
    Some(ColumnWindow {
        slots: visible,
        gutter,
        left_overflow: start != 0,
        right_overflow,
        previewing: preview.is_some(),
    })
}

fn draw_comparison_panes(frame: &mut Frame, [a, b]: [Rect; 2], left: &App, diff: &DiffView) {
    let windows = aligned_windows(diff, left, a, b);
    let columns = aligned_columns(diff, left, [a, b], windows);
    let left_decoration = DiffDecoration {
        diff,
        peer: &diff.right.table,
        side: 0,
        window: windows.map(|panes| panes[0]),
        columns: columns.as_ref(),
    };
    let right_decoration = DiffDecoration {
        diff,
        peer: &left.table,
        side: 1,
        window: windows.map(|panes| panes[1]),
        columns: columns.as_ref(),
    };
    super::render::draw_pane(frame, a, left, Some(&left_decoration), !diff.active_right);
    super::render::draw_pane(
        frame,
        b,
        &diff.right,
        Some(&right_decoration),
        diff.active_right,
    );
}

pub(super) fn draw(frame: &mut Frame, area: Rect, left: &App, diff: &DiffView) {
    diff.terminal_area.set(area);
    let active = if diff.active_right { &*diff.right } else { left };
    let theme = theme_for_mode(if active.mono_theme {
        ThemeMode::Mono
    } else if active.light_theme {
        ThemeMode::Light
    } else {
        ThemeMode::Dark
    });
    let (a, b, divider) = diff.panes(area);
    let only = diff.only.as_ref().filter(|_| matches!(active.mode, Mode::Normal) && active.review.is_none());
    if let Some(only) = only {
        only.draw(frame, [a, b], left, diff, theme);
    } else {
        draw_comparison_panes(frame, [a, b], left, diff);
    }
    let tag = if diff.active_right { "Right" } else { "Left" };
    let summary = if diff.window_pending {
        "Ctrl+w w Switch · h/j/k/l Focus · H/K Layout · c/q Close pane".into()
    } else if let Some(only) = only {
        only.summary(diff, tag)
    } else if let Some(error) = &diff.error {
        format!("Differences unavailable: {}", sanitize_single_line(error))
    } else {
        // Keep the result ahead of alignment details, which can fill a narrow terminal.
        let [left_count, right_count] = diff.projection.unpaired;
        let unpaired = left_count + right_count;
        let confirmed = diff.projection.changed.len() - unpaired;
        let mut changes = Vec::new();
        if unpaired > 0 {
            changes.push(format!("? {unpaired} unpaired ({left_count} left, {right_count} right)"));
        }
        if confirmed > 0 {
            let unit = if confirmed == 1 { "row" } else { "rows" };
            changes.push(format!("{confirmed} differing {unit}"));
        }
        if diff.result.schema_changed() {
            changes.push("Column changes".into());
        }
        let metadata = diff.result.metadata_changes.len();
        if metadata > 0 {
            changes.push(format!("{metadata} metadata changes (:diffmeta)"));
        }
        let counts = if changes.is_empty() {
            "No differences in view".into()
        } else {
            format!("Differences in view · {}", changes.join(" · "))
        };
        let folds = if diff.displayed_folds(left).is_some() {
            " · zi show all"
        } else if diff.projection.folds.is_empty() {
            ""
        } else {
            " · zi collapse"
        };
        format!(
            "{tag} active · {counts}{folds} · :diffonly · {}",
            sanitize_single_line(&diff.result.alignment)
        )
    };
    if let Some(divider) = divider {
        let border = if diff.stacked { Borders::TOP } else { Borders::LEFT };
        frame.render_widget(
            Block::default().borders(border).border_style(Style::default().fg(theme.fg_muted)),
            divider,
        );
    }
    frame.render_widget(
        Paragraph::new(summary).style(Style::default().fg(theme.fg_secondary)),
        Rect::new(area.x, area.y, area.width, area.height.min(1)),
    );
    if let Some(panel) = diff.inspection.as_ref() {
        if active.help_return.is_some()
            && let Mode::Help(help) = &active.mode
        {
            let mut rows = 0;
            super::stats_help_view::draw_help_modal(
                frame,
                area,
                help,
                active.pending_key == Some('g'),
                theme,
                &mut rows,
            );
            active.modal_list_rows.set(rows);
        } else {
            draw_inspection(frame, area, left, diff, panel, theme);
        }
    }
}

fn shown_value(value: Option<Cow<'_, str>>) -> String {
    match value.as_deref() {
        None => "(absent)".into(),
        Some("") => "\"\"".into(),
        Some(text) => sanitize_single_line(
            &text
                .replace('\\', "\\\\")
                .replace('\t', "\\t")
                .replace('\n', "\\n")
                .replace('\r', "\\r"),
        )
        .into_owned(),
    }
}

fn values<'a>(
    left: &'a App,
    diff: &'a DiffView,
    row: usize,
    col: usize,
) -> [Option<Cow<'a, str>>; 2] {
    let [a, b] = diff.paired_records(row);
    let col = &diff.result.columns[col];
    [
        a.zip(col.left).map(|(r, c)| left.table.cell(r, c)),
        b.zip(col.right).map(|(r, c)| diff.right.table.cell(r, c)),
    ]
}

fn inspection_len(result: &FileDiff, panel: DiffPanel) -> usize {
    match panel {
        DiffPanel::Rows => unreachable!("diffonly uses the comparison panes"),
        DiffPanel::Metadata => result.metadata_changes.len(),
        DiffPanel::Columns => result.header_changes.len() + result.columns.len(),
        DiffPanel::Fields => result.columns.len(),
    }
}

fn column_values<'a>(left: &App, diff: &DiffView, index: usize) -> [Option<Cow<'a, str>>; 2] {
    if let Some(change) = diff.result.header_changes.get(index) {
        let text = |table, position: Option<RecordPosition>| {
            position.map(|position| Cow::Owned(record_values(table, position).join("\t")))
        };
        return [text(&left.table, change.left), text(&diff.right.table, change.right)];
    }
    let col = &diff.result.columns[index - diff.result.header_changes.len()];
    let text = |table: &DataTable, position: Option<usize>| {
        position.map(|n| Cow::Owned(format!("{} {}", n + 1, table.col_name(n).unwrap_or(""))))
    };
    [text(&left.table, col.left), text(&diff.right.table, col.right)]
}

fn metadata_values<'a>(left: &'a App, diff: &'a DiffView, index: usize) -> [Option<Cow<'a, str>>; 2] {
    let change = &diff.result.metadata_changes[index];
    [
        change.left.and_then(|i| left.table.meta_lines().get(i)).map(|text| Cow::Borrowed(text.as_str())),
        change.right.and_then(|i| diff.right.table.meta_lines().get(i)).map(|text| Cow::Borrowed(text.as_str())),
    ]
}

fn field_line(
    widths: [usize; 3],
    marker: &'static str,
    cells: [(&str, Style); 3],
    row_style: Style,
    theme: Theme,
) -> Line<'static> {
    let divider = || Span::styled(" │ ", row_style.fg(theme.fg_muted));
    let [field, left, right] = cells;
    let cell = |(text, style): (&str, Style), width| Span::styled(pad_to_width(text, width), style);
    Line::from(vec![
        Span::styled(marker, row_style.fg(theme.accent_yellow).add_modifier(Modifier::BOLD)),
        Span::styled(" ", row_style),
        cell(field, widths[0]),
        divider(),
        cell(left, widths[1]),
        divider(),
        cell(right, widths[2]),
    ])
}

fn inspection_rect(panel: DiffPanel, area: Rect) -> Rect {
    let mut modal = centered_rect(88, 78, area);
    if panel == DiffPanel::Fields && modal.width > 80 {
        modal.x += (modal.width - 80) / 2;
        modal.width = 80;
    }
    modal
}

fn inspection_inner_height(panel: DiffPanel, terminal_height: u16) -> u16 {
    inspection_rect(panel, Rect::new(0, 0, 0, terminal_height))
        .height.saturating_sub(2)
}

fn draw_inspection(
    frame: &mut Frame,
    area: Rect,
    left: &App,
    diff: &DiffView,
    panel: &Inspection,
    theme: Theme,
) {
    let is_fields = panel.panel == DiffPanel::Fields;
    let modal = inspection_rect(panel.panel, area);
    frame.render_widget(Clear, modal);
    let title = match panel.panel {
        DiffPanel::Rows => " Differences ",
        DiffPanel::Columns => " Column and header differences ",
        DiffPanel::Fields => " Row differences ",
        DiffPanel::Metadata => " File metadata differences (Enter for full line) ",
    };
    let block = theme.modal_block(title, theme.accent_cyan);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);
    let len = inspection_len(&diff.result, panel.panel);
    let expanded = panel.value_scroll.and_then(|offset| {
        let values = match panel.panel {
            DiffPanel::Fields if panel.cursor < diff.result.columns.len() =>
                values(left, diff, panel.row?, panel.cursor),
            DiffPanel::Metadata if panel.cursor < diff.result.metadata_changes.len() =>
                metadata_values(left, diff, panel.cursor),
            DiffPanel::Columns if panel.cursor < len =>
                column_values(left, diff, panel.cursor),
            _ => return None,
        };
        Some((offset, values))
    });
    if let Some((offset, expanded)) = expanded {
        let content = Rect { height: inner.height.saturating_sub(1), ..inner };
        let halves =
            Layout::vertical([Constraint::Percentage(50), Constraint::Percentage(50)]).split(content);
        let mut max_offset = 0;
        for (side, (bounds, value)) in halves.iter().zip(expanded).enumerate() {
            let block = theme.modal_block(
                if side == 0 { " Left " } else { " Right " },
                theme.accent_cyan,
            );
            let content = block.inner(*bounds);
            frame.render_widget(block, *bounds);
            let height = content.height as usize;
            let lines = wrap_to_width(&shown_value(value), content.width as usize);
            let limit = lines.len().saturating_sub(height);
            max_offset = max_offset.max(limit);
            let lines = lines.into_iter().skip(offset.min(limit)).take(height).map(Line::raw);
            frame.render_widget(
                Paragraph::new(lines.collect::<Vec<_>>()),
                content,
            );
        }
        panel.value_scroll_limit.set(Some(max_offset));
        if inner.height > 0 {
            frame.render_widget(
                Paragraph::new("↑/↓ Scroll · Esc Back · F1 Help"),
                Rect {
                    y: inner.bottom() - 1,
                    height: 1,
                    ..inner
                },
            );
        }
        return;
    }
    let height = panel.list_rows(inner.height);
    let start = effective_list_offset(panel.cursor, panel.top.get(), len, height)
        .min(len.saturating_sub(height));
    panel.top.set(start);
    let mut lines = Vec::new();
    let mut field_widths = [0; 3];
    if is_fields {
        // The marker and two column dividers use eight terminal cells.
        let available = (inner.width as usize).saturating_sub(8);
        if available < 14 {
            frame.render_widget(Paragraph::new("Widen to view fields"), inner);
            return;
        }
        let label = panel.label_width.min((available / 3).max(5));
        let value = (available - label) / 2;
        field_widths = [label, value, available - label - value];
        let heading = theme.base_style().bg(theme.bg_cursorline).add_modifier(Modifier::BOLD);
        lines.push(field_line(
            field_widths,
            " ",
            [("Field", heading), ("Left", heading), ("Right", heading)],
            heading,
            theme,
        ));
    }
    let position = |n: Option<usize>| n.map_or_else(|| "—".to_string(), |i| (i + 1).to_string());
    let pair_width = (inner.width as usize).saturating_sub(3);
    let left_width = pair_width / 2;
    for i in start..(start + height).min(len) {
        let style = if panel.cursor == i {
            Style::default().add_modifier(Modifier::REVERSED)
        } else {
            Style::default()
        };
        let text = match panel.panel {
            DiffPanel::Rows => unreachable!("diffonly uses the comparison panes"),
            DiffPanel::Columns => {
                let cells = column_values(left, diff, i);
                let [a, b] = if let Some(change) = diff.result.header_changes.get(i) {
                    let label = |position| match position {
                        Some(RecordPosition::Header) => "header".into(),
                        Some(RecordPosition::Data(row)) => format!("data row {}", row + 1),
                        None => "—".into(),
                    };
                    let [a, b] = cells.map(shown_value);
                    [
                        format!("{} {} {a}", change.kind.symbol(), label(change.left)),
                        format!("{} {b}", label(change.right)),
                    ]
                } else {
                    cells.map(|value| value.map_or_else(|| "—".into(), Cow::into_owned))
                };
                lines.push(Line::from(vec![
                    Span::raw(pad_to_width(&sanitize_single_line(&a), left_width)),
                    Span::raw(" │ "),
                    Span::raw(pad_to_width(&sanitize_single_line(&b), pair_width - left_width)),
                ]).style(style));
                continue;
            }
            DiffPanel::Metadata => {
                let change = &diff.result.metadata_changes[i];
                let [a, b] = metadata_values(left, diff, i).map(shown_value);
                format!("{}  {} {a}  │  {} {b}", change.kind.symbol(), position(change.left), position(change.right))
            }
            DiffPanel::Fields => {
                let [a, b] = values(left, diff, panel.row.expect("field panel has a row"), i);
                let marker = match (&a, &b) {
                    (None, Some(_)) => DiffKind::Added,
                    (Some(_), None) => DiffKind::Removed,
                    _ if a != b => DiffKind::Changed,
                    _ => DiffKind::Equal,
                };
                let row_style = if panel.cursor == i {
                    theme.base_style()
                        .bg(theme.bg_modal_selected)
                        .add_modifier(if theme.mono { Modifier::REVERSED } else { Modifier::BOLD })
                } else {
                    theme.base_style()
                };
                let value_style = |absent, right| {
                    if absent {
                        row_style.fg(theme.fg_muted)
                    } else if marker != DiffKind::Equal {
                        theme.diff_field_style(row_style.remove_modifier(Modifier::REVERSED), right)
                    } else {
                        row_style
                    }
                };
                let styles = [value_style(a.is_none(), false), value_style(b.is_none(), true)];
                let [a, b] = [a, b].map(shown_value);
                let label = sanitize_single_line(&diff.result.columns[i].label);
                lines.push(field_line(
                    field_widths,
                    marker.symbol(),
                    [(&label, row_style.fg(theme.col_color(i))), (&a, styles[0]), (&b, styles[1])],
                    row_style,
                    theme,
                ));
                continue;
            }
        };
        lines.push(Line::styled(
            sanitize_single_line(&text).into_owned(),
            style,
        ));
    }
    if len == 0 {
        let hint = match panel.panel {
            DiffPanel::Metadata => "No file metadata differences",
            _ => "No differences",
        };
        lines.push(Line::raw(hint));
    }
    lines.push(Line::raw("↑/↓ Move · Enter Full · Esc Back · F1 Help"));
    frame.render_widget(Paragraph::new(lines), inner);
}

#[cfg(test)]
mod tests;
