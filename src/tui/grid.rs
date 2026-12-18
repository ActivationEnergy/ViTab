//! Main tabular grid, header, metadata banner, inline numeric bar cache, and semantic cell styling.

use std::collections::HashMap;
use std::sync::Arc;

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::Paragraph;
use unicode_width::UnicodeWidthStr;

use crate::ops::TableView;
use crate::table::{DataTable, is_col_mostly_numeric, parse_f64_or_nan};
use crate::tui::theme::{DiffFocus, Theme};
use crate::tui::widgets::{
    pad_to_width, push_styled_col_label, sanitize_single_line, split_unpack_provenance,
    truncate_to_width, wrap_to_width,
};
use crate::tui::{App, Mode, SearchMatcher, SearchScope, TableFocus, resolve_col_ref_to_phys};

const MIN_COL_WIDTH: usize = 4;
pub(super) const COL_GAP: usize = 3;
const BAR_EIGHTHS: [char; 8] = ['▏', '▎', '▍', '▌', '▋', '▊', '▉', '█'];

// ---------------------------------------------------------------------------
// Main Table Grid Renderer (Normal + Virtual Transpose + Pinned + Wrap)
// ---------------------------------------------------------------------------

pub(crate) struct VisibleColSpec {
    pub(crate) vis_col: usize,
    pub(crate) width: usize,
    pub(crate) is_pinned: bool,
    pub(crate) header: String,
}

#[derive(Clone, Copy)]
enum DisplayColumn {
    Real(usize),
    Missing(usize),
}

impl DisplayColumn {
    fn visible_spec(self, columns: &[VisibleColSpec]) -> Option<&VisibleColSpec> {
        match self {
            Self::Real(index) => columns.get(index),
            Self::Missing(_) => None,
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ColBarStats {
    nums: Arc<Vec<f64>>,
    min: f64,
    max: f64,
}

#[derive(Debug, Default)]
pub(crate) struct BarStatsCache {
    key: (u64, usize, usize),
    cols: HashMap<usize, Option<ColBarStats>>,
    numeric_columns: HashMap<usize, bool>,
}

impl BarStatsCache {
    fn prepare(&mut self, epoch: u64, view: &TableView) {
        let key = (epoch, view.row_indices.as_ptr() as usize, view.row_indices.len());
        if self.key != key {
            self.key = key;
            self.cols.clear();
            self.numeric_columns.clear();
        }
    }

    pub(super) fn missing_columns(&mut self, app: &App) -> Vec<usize> {
        let view = app.view();
        self.prepare(app.view_epoch, view);
        let mut columns = Vec::new();
        for &phys_col in app.rendered_bar_columns.borrow().iter() {
            if !self.cols.contains_key(&phys_col) && !columns.contains(&phys_col) {
                columns.push(phys_col);
            }
        }
        columns
    }

    pub(super) fn store(&mut self, app: &App, stats: Vec<(usize, Option<ColBarStats>)>) {
        self.prepare(app.view_epoch, app.view());
        self.cols.extend(stats);
    }
}

pub(super) fn col_bar_stats(table: &DataTable, view: &TableView, col: usize) -> Option<ColBarStats> {
    let nums = table.numeric_col(col);
    let mut min = f64::INFINITY;
    let mut max = f64::NEG_INFINITY;
    let mut finite = 0;
    let mut non_finite = 0;
    for &row in view.row_indices.iter() {
        let r = row as usize;
        if let Some(&v) = nums.get(r).filter(|v| v.is_finite()) {
            min = min.min(v);
            max = max.max(v);
            finite += 1;
        } else if !table.is_na(table.cell(r, col).trim()) {
            non_finite += 1;
        }
    }
    (finite > 0 && finite >= non_finite).then_some(ColBarStats { nums, min, max })
}

pub(crate) fn compute_gutter_width(app: &App, vis_rows: usize, area_width: u16) -> usize {
    let gutter_width = if app.show_line_numbers {
        let digits = vis_rows.max(1).to_string().len().max(2);
        // "★ 12 │ " -> 1 indicator + 1 space + digits + 3 (" │ ")
        digits + 5
    } else {
        // "★ │ " -> 4 columns (indicator + space + box bar + space)
        4
    };
    if area_width as usize <= gutter_width {
        0
    } else {
        gutter_width
    }
}

fn front_ranges(matcher: &SearchMatcher, raw: &str, width: usize) -> Vec<std::ops::Range<usize>> {
    let mut ranges = matcher.highlight_ranges(raw, width.saturating_mul(4));
    if ranges.is_empty() && let Some(first) = matcher.find(raw) {
        ranges.push(first);
    }
    super::search_highlight::display_ranges(raw, ranges)
}

// Keep long field names and comments legible without changing the column layout.
fn push_front_text(
    spans: &mut Vec<Span<'static>>,
    text: &str,
    ranges: &[std::ops::Range<usize>],
    width: usize,
    focused: bool,
    style: Style,
    theme: Theme,
) {
    let matched = front_hit_style(style, theme);
    if focused && let Some(hit) = ranges.first()
        && (hit.is_empty() || (text.width() > width && text[..hit.end].width() >= width))
    {
        super::search_highlight::push_confirmation(spans, text, hit, width, false, style, matched);
    } else {
        super::search_highlight::push(spans, text, 0, ranges, width, false, style, matched);
    }
}

fn front_hit_style(style: Style, theme: Theme) -> Style {
    if theme.mono {
        style.add_modifier(Modifier::REVERSED | Modifier::BOLD | Modifier::ITALIC)
    } else {
        style.remove_modifier(Modifier::REVERSED)
            .bg(theme.bg_search)
            .fg(if theme.light { Color::Black } else { Color::Yellow })
            .add_modifier(Modifier::BOLD)
    }
}

pub(crate) fn draw_meta_banner(frame: &mut Frame, area: Rect, app: &App, theme: Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let focused = app.table_focus == TableFocus::MetaBanner;
    let in_visual = app.visual_includes_meta();
    let (vis_rows, _) = app.visible_dims();
    let gutter_width = compute_gutter_width(app, vis_rows, area.width);
    let gutter = if gutter_width > 0 {
        if app.show_line_numbers {
            let num_w = gutter_width.saturating_sub(5);
            let lead = if focused { ">" } else { " " };
            format!("{lead} {:>num_w$} │ ", "##")
        } else if focused {
            "> │ ".to_string()
        } else {
            "# │ ".to_string()
        }
    } else if focused {
        "> ".to_string()
    } else {
        String::new()
    };

    if let Some(index) = app.focused_meta_line() {
        let lines = app.table.meta_lines();
        let raw = &lines[index];
        let style = theme.base_style().bg(if in_visual { theme.bg_visual } else { theme.bg_modal_selected });
        let label = format!("{gutter}Meta {}/{}  ", index + 1, lines.len());
        let width = usize::from(area.width);
        let label = if label.width() + 8 <= width { label } else { String::new() };
        let budget = width - label.width();
        let mut spans = vec![Span::styled(label, style.fg(theme.accent_cyan).add_modifier(Modifier::BOLD))];
        let ranges = app.front_matcher().map_or_else(Vec::new, |m| front_ranges(&m, raw, budget));
        push_front_text(&mut spans, &sanitize_single_line(raw), &ranges, budget, true, style, theme);
        frame.render_widget(Paragraph::new(Line::from(spans).style(style)), area);
        return;
    }

    let clean_summary = sanitize_single_line(&app.meta_banner_summary);
    let total_w = area.width as usize;
    let gutter_w = UnicodeWidthStr::width(gutter.as_str());
    let full_hint = if focused {
        " [Enter: view · ↓: header · Esc: row 1]"
    } else {
        " [↑]"
    };
    let hint = if gutter_w + UnicodeWidthStr::width(full_hint) + 6 <= total_w {
        full_hint
    } else if focused && gutter_w + 15 <= total_w {
        " [Enter · ↓]"
    } else {
        ""
    };
    let hint_w = UnicodeWidthStr::width(hint);
    let summary_budget = total_w.saturating_sub(gutter_w + hint_w);
    let shown_summary = truncate_to_width(&clean_summary, summary_budget);
    let used_w = gutter_w + UnicodeWidthStr::width(shown_summary.as_str()) + hint_w;
    let pad = " ".repeat(total_w.saturating_sub(used_w));

    let line = if in_visual {
        let bg = Style::default().bg(theme.bg_visual);
        Line::from(vec![
            Span::styled(gutter, bg.fg(theme.accent_cyan).add_modifier(Modifier::BOLD)),
            Span::styled(
                shown_summary,
                bg.fg(theme.fg_primary).add_modifier(Modifier::BOLD),
            ),
            Span::styled(pad, bg),
            Span::styled(hint, bg.fg(theme.accent_cyan)),
        ])
        .style(bg)
    } else if focused {
        let bg = Style::default().bg(theme.bg_modal_selected);
        Line::from(vec![
            Span::styled(gutter, bg.fg(theme.accent_cyan).add_modifier(Modifier::BOLD)),
            Span::styled(
                shown_summary,
                bg.fg(theme.fg_primary).add_modifier(Modifier::BOLD),
            ),
            Span::styled(pad, bg),
            Span::styled(hint, bg.fg(theme.accent_cyan)),
        ])
        .style(bg)
    } else {
        let dim = theme
            .base_style()
            .fg(theme.fg_muted)
            .add_modifier(Modifier::DIM);
        Line::from(vec![
            Span::styled(gutter, dim),
            Span::styled(shown_summary, dim),
            Span::styled(pad, dim),
            Span::styled(hint, dim),
        ])
        .style(theme.base_style())
    };
    frame.render_widget(Paragraph::new(line), area);
}

pub(super) fn draw_table(
    frame: &mut Frame, area: Rect, app: &App, theme: Theme,
    decoration: Option<&super::file_diff_view::DiffDecoration<'_>>, active: bool,
) -> Option<usize> {
    if area.width == 0 || area.height == 0 {
        return None;
    }

    let comparison = decoration.is_some();
    let mut theme = theme;
    if comparison {
        // Give the active column the stronger neutral shade while keeping the row quiet.
        std::mem::swap(&mut theme.bg_cursorline, &mut theme.bg_cursorcol);
    }
    let marks = decoration.map_or(&[][..], |decoration| decoration.marks());
    let window = decoration.and_then(|decoration| decoration.window);
    let column_window = decoration.and_then(|decoration| decoration.columns.map(|window| (window, decoration.side)));
    let view = app.view();
    let (vis_rows, vis_cols) = app.visible_dims();

    if vis_cols == 0 && window.is_none() && column_window.is_none() {
        let p = Paragraph::new(" (no visible columns — press C to open Cut modal or u to undo)")
            .style(theme.base_style().fg(theme.fg_muted));
        frame.render_widget(p, area);
        return None;
    }

    let body_height = area.height.saturating_sub(1) as usize;
    let draft_slot = match &app.mode {
        Mode::CellEdit(draft) if draft.new_row_fields(body_height).is_some() => {
            draft.insertion_slot(app)
        }
        _ => None,
    };
    // Measure and scroll real records with one line reserved for the editable row.
    let record_height = body_height.saturating_sub(usize::from(draft_slot.is_some()));
    let gutter_width = column_window.map_or_else(
        || compute_gutter_width(app, vis_rows, area.width),
        |(window, _)| window.gutter,
    );
    let grid_width = (area.width as usize).saturating_sub(gutter_width);
    if grid_width == 0 {
        return None;
    }

    let substitute_input = match &app.mode {
        Mode::Command(cmd) if active && !cmd.history_search => {
            super::ex::substitution_command(cmd.input.trim_start())
                .filter(|(_, body)| !body.is_empty()).map(|_| cmd.input.as_str())
        }
        _ => None,
    };
    let substitute = substitute_input.and_then(|input| app.substitute_preview(input).ok().flatten());
    let preview_hit = substitute.as_ref().and_then(|preview| app.substitute_summary(preview))
        .and_then(|summary| summary.first);
    let preview_row = preview_hit.map(|(row, _)| row).filter(|_| window.is_none());
    let preview_col = preview_hit.map(|(_, col)| col).filter(|_| column_window.is_none());
    let display_cursor_row = preview_row.unwrap_or(app.cursor.0);

    let eff_pinned = effective_pinned_cols(app, view, vis_cols);
    let (eff_row_start, est_row_end) = if let Some(window) = window {
        let rows = window.sample_rows();
        (rows.start, rows.end)
    } else {
        let mut start = compute_eff_row_start(app, vis_rows, record_height);
        // Keep the preview match above the command drawer. The actual cursor and scroll stay put.
        if let Some(row) = preview_row
            && (row < start || row >= start + body_height.saturating_sub(4).max(1))
        {
            start = row;
        }
        (start, (start + body_height.max(1)).min(vis_rows))
    };

    let has_hdr = app.table.headers().is_some();
    // On-demand column width cache covering only pinned and visible viewport columns (O(viewport)).
    let mut widths: HashMap<usize, usize> = HashMap::new();
    let mut mctx = GridMeasureCtx {
        app,
        row_start: eff_row_start,
        row_end: est_row_end,
        has_hdr,
        marks,
        widths: &mut widths,
    };

    let (visible_cols, displayed_cols, has_left_overflow, has_right_overflow) = if let Some((window, side)) = column_window {
        let mut real = Vec::new();
        let displayed = window.slots.iter().map(|slot| {
            let Some(vis_col) = slot.positions[side] else {
                return DisplayColumn::Missing(slot.width);
            };
            let index = real.len();
            real.push(VisibleColSpec {
                vis_col,
                width: slot.width,
                is_pinned: false,
                header: header_label(app, vis_col, has_hdr),
            });
            DisplayColumn::Real(index)
        }).collect();
        if !window.previewing && let Some(col) = real.first() {
            app.rendered_col_start.set(col.vis_col);
        }
        (real, displayed, window.left_overflow, window.right_overflow)
    } else {
        let start = compute_eff_col_start(&mut mctx, eff_pinned, vis_cols, grid_width, preview_col);
        let real = select_visible_cols(
            &mut mctx, eff_pinned, start, vis_cols, grid_width, preview_col.unwrap_or(app.cursor.1),
        );
        let right_overflow = real.last().is_some_and(|col| col.vis_col + 1 < vis_cols);
        let displayed: Vec<_> = (0..real.len()).map(DisplayColumn::Real).collect();
        (real, displayed, start > eff_pinned, right_overflow)
    };

    if app.show_bars && !view.transposed && !view.wrap {
        app.rendered_bar_columns.borrow_mut().extend(
            visible_cols.iter()
                .filter(|spec| spec.width >= 8)
                .filter_map(|spec| view.col_order.get(spec.vis_col).copied()),
        );
    }

    let visual_col = if matches!(app.mode, Mode::VisualCol { .. }) {
        app.visual_col_range()
    } else {
        None
    };
    let visual_header_cols = app.visual_includes_header();
    let yank_flash = app.active_yank_flash(std::time::Instant::now()).map(|flash| flash.bounds);

    let header_rect = Rect {
        x: area.x,
        y: area.y,
        width: area.width,
        height: 1,
    };
    let draw_header = |frame: &mut Frame, changed_columns| {
        render_table_header(
            frame,
            header_rect,
            &HeaderRenderCtx {
                app,
                gutter_width,
                visible_cols: &visible_cols,
                displayed_cols: &displayed_cols,
                active,
                comparison,
                marks,
                changed_columns,
                visual_col: visual_header_cols,
                has_left_overflow,
                has_right_overflow,
                theme,
            },
        );
    };
    // Mark columns using the same cells the grid actually paints, including after folds and wraps.
    let mut changed_columns = if comparison && !view.transposed {
        vec![false; visible_cols.len()]
    } else {
        Vec::new()
    };

    let mut cursor_col_rendered_w = visible_cols
        .iter()
        .find(|c| c.vis_col == app.cursor.1)
        .map(|c| c.width);

    if body_height == 0 {
        draw_header(frame, &changed_columns);
        return cursor_col_rendered_w;
    }

    let body_rect = Rect {
        x: area.x,
        y: area.y + 1,
        width: area.width,
        height: body_height as u16,
    };

    if vis_rows == 0 && window.is_none() && draft_slot.is_none() {
        draw_header(frame, &changed_columns);
        let p = Paragraph::new(" (0 matching rows — press F to edit filters or u to undo)")
            .style(theme.base_style().fg(theme.fg_muted));
        frame.render_widget(p, body_rect);
        if let Mode::CellEdit(draft) = &app.mode {
            draft.draw(frame, body_rect, None, app, theme);
        }
        return cursor_col_rendered_w;
    }

    let mut input_rect = None;
    let visual_block = app.visual_block_bounds();
    let visual_line = if matches!(app.mode, Mode::VisualLine { .. }) {
        app.visual_row_range()
    } else {
        None
    };

    let bar_stats: Vec<Option<ColBarStats>> = if app.show_bars && !view.transposed && !view.wrap && !matches!(app.mode, Mode::Substitute(_)) {
        let mut cache = app.bar_stats_cache.borrow_mut();
        cache.prepare(app.view_epoch, view);
        visible_cols
            .iter()
            .map(|spec| {
                if spec.width < 8 {
                    return None;
                }
                let phys_col = view.col_order.get(spec.vis_col).copied()?;
                if let Some(cached) = cache.cols.get(&phys_col) {
                    return cached.clone();
                }
                if app.background_search_preview() {
                    return None;
                }
                let stat = col_bar_stats(&app.table, view, phys_col);
                cache.cols.insert(phys_col, stat.clone());
                stat
            })
            .collect()
    } else {
        vec![None; visible_cols.len()]
    };

    let align_right: Vec<bool> = if app.align_numeric && !view.transposed && !view.wrap {
        let mut cache = app.bar_stats_cache.borrow_mut();
        cache.prepare(app.view_epoch, view);
        visible_cols.iter().map(|spec| {
            let phys_col = view.col_order[spec.vis_col];
            *cache.numeric_columns.entry(phys_col).or_insert_with(|| {
                is_col_mostly_numeric(&app.table, &view.row_indices[..view.row_indices.len().min(200)], phys_col)
            })
        }).collect()
    } else {
        vec![false; visible_cols.len()]
    };

    let mut transposed_search_row = None;
    let (search_matcher, search_target_vis_col, whole_row): (Option<Arc<SearchMatcher>>, Option<usize>, bool) =
        if substitute_input.is_some() || matches!(app.mode, Mode::Substitute(_)) {
            (None, None, false)
        } else if let Mode::Search(ref s) = app.mode
            && !s.query.is_empty()
        {
            let target = match s.scope {
                SearchScope::AllVisibleCols | SearchScope::WholeRow => None,
                SearchScope::CurrentCol => Some(app.cursor.1),
            };
            (Some(app.cached_search_matcher(&s.query, false, s.options)), target, s.scope == SearchScope::WholeRow)
        } else {
            let active_search = app.last_search.as_ref().filter(|s| {
                s.highlight_active
                    && (s.exact_cell || !s.query.is_empty())
                    && !app.search_target_unavailable(s)
                    && app.hidden_search_col_name(s).is_none()
            });
            let matcher = active_search.map(|s| app.cached_search_matcher(&s.query, s.exact_cell, s.options));
            let target = active_search.and_then(|s| match s.scope {
                SearchScope::AllVisibleCols | SearchScope::WholeRow => None,
                SearchScope::CurrentCol => {
                    if view.transposed && let Some(field) = s.phys_col {
                        transposed_search_row = view.col_order.iter().position(|&col| col == field);
                        None
                    } else {
                        s.phys_col
                            .and_then(|p| view.col_order.iter().position(|&c| c == p))
                            .or(Some(app.cursor.1))
                    }
                }
            });
            (matcher, target, active_search.is_some_and(|s| s.scope == SearchScope::WholeRow))
        };
    let mut record_search = super::row_search::RecordSearch::default();
    let row_matcher = search_matcher.as_deref().filter(|_| whole_row);
    // Adjust start row in wrap mode so cursor row is always visible even when earlier rows wrap tall.
    let mut row_start = eff_row_start;
    if view.wrap && display_cursor_row >= row_start {
        while row_start < display_cursor_row {
            let mut used = 0usize;
            let mut cursor_fits = false;
            for r in row_start..=display_cursor_row {
                let h = wrapped_row_height(app, r, &visible_cols, record_height);
                if r == display_cursor_row {
                    cursor_fits = used + h <= record_height || used == 0;
                    break;
                }
                used += h;
                if used >= record_height {
                    break;
                }
            }
            if cursor_fits {
                break;
            }
            row_start += 1;
        }
    }

    let transposed_matches = if let Some(matcher) = row_matcher.filter(|_| view.transposed) {
        let header = usize::from(app.table.headers().is_some());
        let last_field = row_start.saturating_add(body_height).min(vis_rows);
        visible_cols.iter().map(|spec| {
            spec.vis_col.checked_sub(header).map(|record| {
                let limit = spec.width.saturating_mul(body_height).saturating_mul(4);
                let fields = (row_start..last_field).map(|field| (field, limit));
                record_search.highlights(&app.table, view, record, matcher, fields)
            })
        }).collect::<Vec<_>>()
    } else {
        Vec::new()
    };

    let mut filler = None;
    let mut y = 0usize;
    let mut r = row_start;
    let mut draft_y = None;
    while y < record_height {
        if let Some(window) = window {
            let display = window.start + y;
            if display >= window.end {
                break;
            }
            let slot = window.original(display);
            if let Some(count) = window.folded_count(slot) {
                // Cell editing always displays unfolded records.
                let line = Rect::new(body_rect.x, body_rect.y + y as u16, body_rect.width, 1);
                let mut style = theme.base_style().fg(theme.fg_muted);
                if active && app.table_focus == TableFocus::Data && window.slots.get(app.cursor.0) == Some(&slot) {
                    style = theme.diff_focus_style(style, DiffFocus::Row, false, None)
                        .add_modifier(Modifier::ITALIC);
                }
                frame.render_widget(Paragraph::new(format!("  + {count} unchanged rows · zo: open")).style(style), line);
                y += 1;
                continue;
            }
            r += window.slots[r..].partition_point(|&candidate| candidate < slot);
            if window.slots.get(r) != Some(&slot) {
                // A placeholder has no visible row index. It never enters cursor or selection logic.
                // o follows the preceding real row; O stays next to the next real row.
                if draft_y.is_none() && draft_slot.is_some_and(|(at, above)| !above && r >= at) {
                    draft_y = Some(y);
                }
                let offset = usize::from(draft_y.is_some());
                let line = Rect::new(body_rect.x, body_rect.y + (y + offset) as u16, body_rect.width, 1);
                let row = filler.get_or_insert_with(|| {
                    filler_row(app.show_line_numbers, gutter_width, &displayed_cols, &visible_cols, theme)
                });
                frame.render_widget(&*row, line);
                y += 1;
                continue;
            }
        } else if r >= vis_rows {
            break;
        }
        if draft_y.is_none() && draft_slot.is_some_and(|(at, _)| r >= at) {
            draft_y = Some(y);
        }
        let offset = usize::from(draft_y.is_some());
        let row_h = if view.wrap {
            wrapped_row_height(app, r, &visible_cols, record_height - y)
        } else {
            1
        };

        let is_cursor_row = active && draft_slot.is_none() && app.table_focus == TableFocus::Data && r == app.cursor.0;
        let diff_mark = (!view.transposed).then(|| view.row_indices.get(r)).flatten()
            .and_then(|&record| marks.get(record as usize))
            .filter(|&&mark| mark != crate::file_diff::DiffKind::Equal);
        let diff_row_bg = diff_mark.map(|_| theme.bg_diff_row);
        let row_bg = if comparison && is_cursor_row {
            theme.diff_focus_style(Style::default(), DiffFocus::Row, diff_mark.is_some(), None).bg
        } else {
            diff_row_bg.or(is_cursor_row.then_some(theme.bg_cursorline))
        };
        let is_bookmarked = !view.transposed
            && view
                .row_indices
                .get(r)
                .is_some_and(|phys| view.bookmarked_rows.contains(phys));
        let in_visual_line = visual_line.is_some_and(|(r1, r2)| r >= r1 && r <= r2);
        let matched_fields = row_matcher.filter(|_| !view.transposed).map(|matcher| {
            let fields = visible_cols.iter().map(|spec| {
                (spec.vis_col, spec.width.saturating_mul(row_h).saturating_mul(4))
            });
            record_search.highlights(&app.table, view, r, matcher, fields)
        });

        // Pre-wrap cells for this row if wrap is enabled.
        let wrapped_cells: Vec<Vec<String>> = visible_cols
            .iter()
            .map(|spec| {
                let raw = match &app.mode {
                    Mode::CellEdit(draft) => draft.staged(app, r, spec.vis_col)
                        .map(std::borrow::Cow::Borrowed).unwrap_or_else(||app.visible_cell(r, spec.vis_col)),
                    _ => app.visible_cell(r, spec.vis_col),
                };
                if view.wrap {
                    wrap_to_width(&raw, spec.width)
                } else {
                    vec![sanitize_single_line(&raw).into_owned()]
                }
            })
            .collect();

        let highlights = if let Mode::Substitute(session) = &app.mode {
            visible_cols.iter().map(|spec| session.highlight(r, spec.vis_col)).collect()
        } else if let Some(preview) = &substitute {
            let columns = visible_cols.iter().map(|spec| {
                (spec.vis_col, spec.width.saturating_mul(row_h).saturating_mul(4))
            });
            preview.row_highlights(&app.table, view, r, columns)
        } else {
            search_matcher.as_deref().map_or_else(Vec::new, |matcher| visible_cols.iter().enumerate().map(|(idx, spec)| {
            let raw = app.visible_cell(r, spec.vis_col);
            let matches = if whole_row {
                if view.transposed {
                    transposed_matches.get(idx).and_then(Option::as_ref).map_or_else(Vec::new, |m| m.field(r).to_vec())
                } else {
                    matched_fields.as_ref().map_or_else(Vec::new, |m| m.field(spec.vis_col).to_vec())
                }
            } else if search_target_vis_col.is_none_or(|target| target == spec.vis_col)
                && transposed_search_row.is_none_or(|row| row == r
                    && (spec.vis_col > 0 || app.table.headers().is_none()))
            {
                // Search the original value to retain anchors. Bound styling work to the visible portion.
                let visible_bytes = spec.width.saturating_mul(row_h).saturating_mul(4);
                matcher.highlight_ranges(&raw, visible_bytes)
            } else {
                Vec::new()
            };
            super::search_highlight::display_ranges(&raw, matches)
        }).collect::<Vec<_>>())
        };

        let field_changes = decoration.filter(|_| view.transposed
            || diff_mark == Some(&crate::file_diff::DiffKind::Changed))
            .map(|decoration| visible_cols.iter().map(|spec| {
            let vis_col = spec.vis_col;
            let address = if view.transposed {
                vis_col.checked_sub(usize::from(has_hdr))
                    .and_then(|slot| view.row_indices.get(slot))
                    .zip(view.col_order.get(r))
            } else {
                view.row_indices.get(r).zip(view.col_order.get(vis_col))
            };
            address.is_some_and(|(&record, &col)| {
                decoration.marks().get(record as usize) == Some(&crate::file_diff::DiffKind::Changed)
                    && decoration.cell_changed(record as usize, col, &app.visible_cell(r, vis_col))
            })
        }).collect::<Vec<_>>());
        if let Some(fields) = &field_changes {
            for (column, field) in changed_columns.iter_mut().zip(fields) {
                *column |= field;
            }
        }
        for sub_line in 0..row_h {
            if y >= record_height {
                break;
            }
            let mut spans: Vec<Span<'static>> = Vec::with_capacity(visible_cols.len() * 3 + 2);

            // Gutter
            if gutter_width > 0 {
                let gutter_text = if sub_line == 0 {
                    let star = if is_bookmarked {
                        "★"
                    } else if view.marked_parent.is_some() && !view.transposed {
                        "☆"
                    } else {
                        " "
                    };
                    if app.show_line_numbers {
                        let num_w = gutter_width.saturating_sub(5);
                        if let Some(mark) = diff_mark {
                            format!("{}{star}{:>num_w$} ┃ ", mark.symbol(), r + offset + 1)
                        } else {
                            format!("{star} {:>num_w$} │ ", r + offset + 1)
                        }
                    } else if let Some(mark) = diff_mark {
                        format!("{}{star}┃ ", mark.symbol())
                    } else {
                        format!("{star} │ ")
                    }
                } else {
                    format!("{:gutter_width$}", "")
                };
                let mut gutter_style = if is_bookmarked {
                    Style::default()
                        .fg(theme.accent_yellow)
                        .add_modifier(Modifier::BOLD)
                } else if is_cursor_row {
                    Style::default().fg(theme.fg_primary)
                } else {
                    Style::default().fg(theme.fg_muted)
                };
                if diff_mark.is_some() {
                    gutter_style = theme.diff_axis_style(gutter_style);
                } else if let Some(bg) = row_bg {
                    gutter_style = gutter_style.bg(bg);
                }
                if comparison && is_cursor_row {
                    gutter_style = theme.diff_focus_style(
                        gutter_style, DiffFocus::Row, diff_mark.is_some(), None,
                    ).add_modifier(Modifier::BOLD);
                }
                spans.push(Span::styled(pad_to_width(&gutter_text, gutter_width), gutter_style));
            }

            for (display_index, displayed) in displayed_cols.iter().enumerate() {
                let idx = match *displayed {
                    DisplayColumn::Missing(width) => {
                        spans.push(Span::styled(" ".repeat(width), theme.base_style().bg(theme.bg_modal_selected)));
                        if display_index + 1 < displayed_cols.len() {
                            spans.push(col_separator(false, false, None, theme));
                        }
                        continue;
                    }
                    DisplayColumn::Real(index) => index,
                };
                let spec = &visible_cols[idx];
                let mut raw_cell = app.visible_cell(r, spec.vis_col);
                if let Mode::CellEdit(draft) = &app.mode {
                    if let Some(text) = draft.staged(app, r, spec.vis_col) {
                        raw_cell = std::borrow::Cow::Borrowed(text);
                    }
                    if sub_line == 0 && r == app.cursor.0 && spec.vis_col == app.cursor.1 {
                        let offset: usize = spans.iter().map(Span::width).sum();
                        input_rect = Some(Rect::new(
                            body_rect.x + offset as u16, body_rect.y + y as u16,
                            spec.width as u16, 1,
                        ));
                    }
                }
                let trimmed = raw_cell.trim();
                let is_na = app.table.is_na(trimmed);
                let is_cursor_col = active && spec.vis_col == app.cursor.1;
                let is_focused = is_cursor_row && is_cursor_col;
                let diff_record_bg = diff_row_bg.or_else(|| {
                    transposed_record_mark(app, spec.vis_col, marks).map(|_| theme.bg_diff_row)
                });
                let in_visual_block = visual_block.is_some_and(|(r1, r2, c1, c2)| {
                    r >= r1 && r <= r2 && spec.vis_col >= c1 && spec.vis_col <= c2
                });
                let in_visual_col =
                    visual_col.is_some_and(|(c1, c2)| spec.vis_col >= c1 && spec.vis_col <= c2);
                let in_visual = in_visual_block || in_visual_line || in_visual_col;

                let mut fg = if diff_record_bg.is_some() && theme.bg_diff_row != Color::Reset {
                    theme.fg_secondary
                } else if is_na {
                    theme.fg_muted
                } else if view.transposed && spec.vis_col == 0 && has_hdr {
                    theme.col_color(r)
                } else {
                    theme.col_color(spec.vis_col)
                };

                let mut style = Style::default().fg(fg);
                if view.transposed && spec.vis_col == 0 && has_hdr {
                    style = style.add_modifier(Modifier::BOLD);
                } else if !is_na && app.semantic_colors {
                    if trimmed.eq_ignore_ascii_case("TRUE") {
                        fg = theme.accent_green;
                        style = style.fg(fg);
                    } else if trimmed.eq_ignore_ascii_case("FALSE") {
                        fg = theme.fg_muted;
                        style = style.fg(fg);
                    } else if trimmed.eq_ignore_ascii_case("somatic")
                        || trimmed.eq_ignore_ascii_case("pathogenic")
                    {
                        fg = if theme.light {
                            theme.accent_red
                        } else {
                            Color::LightRed
                        };
                        style = style.fg(fg).add_modifier(Modifier::BOLD);
                    } else if trimmed.eq_ignore_ascii_case("PASS") {
                        fg = theme.accent_yellow;
                        style = style.fg(fg).add_modifier(Modifier::BOLD);
                    }
                }

                if let Some(bg) = diff_record_bg {
                    style = style.bg(bg);
                } else if !comparison {
                    style = cursor_background(style, is_cursor_row, is_cursor_col, theme);
                }

                let field_changed = field_changes.as_ref().is_some_and(|fields| fields[idx]);
                if field_changed {
                    style = theme.diff_field_style(style, decoration.is_some_and(|d| d.is_right()));
                }
                let diff_focus = comparison && (is_cursor_row || is_cursor_col);
                if diff_focus && !in_visual {
                    let focus = if is_focused {
                        DiffFocus::Cell
                    } else if is_cursor_row {
                        DiffFocus::Row
                    } else {
                        DiffFocus::Column
                    };
                    style = theme.diff_focus_style(
                        style, focus, diff_record_bg.is_some() || field_changed,
                        field_changed.then(|| decoration.is_some_and(|d| d.is_right())),
                    );
                }
                if in_visual {
                    style = style.bg(theme.bg_visual);
                }
                if is_focused {
                    if is_na && !field_changed && !diff_focus {
                        fg = theme.fg_secondary;
                        style = style.fg(fg);
                    }
                    if !comparison || in_visual {
                        style = focus_cell(style);
                    }
                }
                if yank_flash.is_some_and(|(r1, r2, c1, c2)| {
                    (r1..=r2).contains(&r) && (c1..=c2).contains(&spec.vis_col)
                }) {
                    style = style.add_modifier(Modifier::UNDERLINED | Modifier::BOLD);
                }

                let use_underline = (is_focused || in_visual)
                    && !style.add_modifier.contains(Modifier::UNDERLINED);
                let hit_style = if diff_focus && !in_visual {
                    // Changed fields already use underline. Reverse only the matching
                    // text in color mode so both markers remain visible.
                    let modifier = if style.add_modifier.contains(Modifier::UNDERLINED) {
                        if theme.mono { Modifier::ITALIC } else { Modifier::REVERSED }
                    } else {
                        Modifier::UNDERLINED
                    };
                    style.add_modifier(modifier | Modifier::BOLD)
                } else if use_underline {
                    style.add_modifier(Modifier::UNDERLINED | Modifier::BOLD)
                } else {
                    style.remove_modifier(Modifier::REVERSED)
                        .bg(theme.bg_search)
                        .fg(if theme.light { Color::Black } else { Color::Yellow })
                        .add_modifier(Modifier::BOLD)
                };
                let editing_row = matches!(app.mode, Mode::CellEdit(_)) && is_cursor_row;
                let ranges = if editing_row { &[][..] } else {
                    highlights.get(idx).map_or(&[][..], Vec::as_slice)
                };

                let bar_rendered = if !view.wrap && !editing_row
                    && !is_na
                    && spec.width >= 8
                    && let Some(ref bstat) = bar_stats[idx]
                    && let Some(&phys_row) = view.row_indices.get(r)
                    && let Some(&val) = bstat.nums.get(phys_row as usize)
                    && val.is_finite()
                {
                    let frac = compute_bar_fraction(val, bstat.min, bstat.max);
                    let bar = format_inline_bar(frac, val);
                    let raw_text = &wrapped_cells[idx][0];
                    let bar_style = if is_focused || diff_focus || field_changed || diff_record_bg.is_some() {
                        style
                    } else {
                        style.fg(theme.col_color(spec.vis_col))
                    };
                    if ranges.is_empty() {
                        spans.push(Span::styled(align_cell(raw_text, spec.width - 5, align_right[idx]), style));
                    } else {
                        super::search_highlight::push(&mut spans, raw_text, 0, ranges, spec.width - 5, align_right[idx], style, hit_style);
                    }
                    spans.push(Span::styled(format!(" {bar}"), bar_style));
                    if is_focused {
                        cursor_col_rendered_w = Some(spec.width - 5);
                    }
                    true
                } else {
                    false
                };

                if !bar_rendered {
                    let cell_lines = &wrapped_cells[idx];
                    let text = cell_lines.get(sub_line).map_or("", String::as_str);
                    if !view.wrap && matches!(app.mode, Mode::Substitute(_))
                        && let Some(hit) = ranges.first()
                    {
                        super::search_highlight::push_confirmation(
                            &mut spans, text, hit, spec.width, align_right[idx], style, hit_style,
                        );
                    } else if ranges.is_empty() || text.is_empty() {
                        spans.push(Span::styled(align_cell(text, spec.width, align_right[idx]), style));
                    } else {
                        let offset = cell_lines[..sub_line].iter().map(String::len).sum();
                        super::search_highlight::push(&mut spans, text, offset, ranges, spec.width, align_right[idx], style, hit_style);
                    }
                }

                if let Some(next) = displayed_cols.get(display_index + 1) {
                    let next_spec = next.visible_spec(&visible_cols);
                    let sep_bg = if in_visual_line
                        || visual_block.is_some_and(|(r1, r2, c1, c2)| {
                            r >= r1 && r <= r2 && spec.vis_col >= c1 && next_spec.is_some_and(|next| next.vis_col <= c2)
                        })
                        || visual_col
                            .is_some_and(|(c1, c2)| spec.vis_col >= c1 && next_spec.is_some_and(|next| next.vis_col <= c2))
                    {
                        Some(theme.bg_visual)
                    } else {
                        row_bg
                    };
                    spans.push(col_separator(
                        spec.is_pinned,
                        next_spec.is_some_and(|next| next.is_pinned),
                        sep_bg,
                        theme,
                    ));
                }
            }

            let row_rect = Rect {
                x: body_rect.x,
                y: body_rect.y + (y + offset) as u16,
                width: body_rect.width,
                height: 1,
            };
            frame.render_widget(
                Paragraph::new(Line::from(spans)).style(theme.base_style()),
                row_rect,
            );
            y += 1;
        }
        r += 1;
    }

    let insertion_y = body_rect.y + draft_y.unwrap_or(y) as u16;
    y += usize::from(draft_slot.is_some());
    if theme.light && y < body_height {
        let blank_rect = Rect {
            x: body_rect.x,
            y: body_rect.y + y as u16,
            width: body_rect.width,
            height: (body_height - y) as u16,
        };
        frame.render_widget(Paragraph::new("").style(theme.base_style()), blank_rect);
    }

    draw_header(frame, &changed_columns);
    if let Mode::CellEdit(draft) = &app.mode {
        if let Some((slot, _)) = draft_slot && let Some(fields) = draft.new_row_fields(body_height) {
            let row_y = insertion_y;
            let line = Rect::new(body_rect.x,row_y,body_rect.width,1);
            let style = theme.base_style().bg(theme.bg_cursorline).fg(theme.accent_yellow);
            frame.render_widget(Paragraph::new("").style(style), line);
            if gutter_width > 0 {
                let marker = if app.show_line_numbers {
                    format!("+ {:>width$} │ ", slot + 1, width = gutter_width.saturating_sub(5))
                } else {
                    "+ │ ".into()
                };
                let gutter_rect = Rect::new(body_rect.x, row_y, gutter_width as u16, 1).intersection(line);
                frame.render_widget(
                    Paragraph::new(pad_to_width(&marker, gutter_width)).style(style),
                    gutter_rect,
                );
            }
            let mut x = usize::from(body_rect.x) + gutter_width;
            for (i, displayed) in displayed_cols.iter().enumerate() {
                if i > 0 {
                    let gap = Rect::new((x - COL_GAP) as u16, row_y, COL_GAP as u16, 1);
                    frame.render_widget(Paragraph::new(" │ ").style(style), gap.intersection(line));
                }
                let width = match *displayed {
                    DisplayColumn::Missing(w) => w,
                    DisplayColumn::Real(idx) => {
                        let col = &visible_cols[idx];
                        let rect = Rect::new(x as u16,row_y,col.width as u16,1).intersection(line);
                        if col.vis_col == app.cursor.1 {
                            input_rect = Some(rect);
                        } else if let Some(value) = fields.get(&view.col_order[col.vis_col]) {
                            frame.render_widget(Paragraph::new(sanitize_single_line(value)).style(style),rect);
                        }
                        col.width
                    }
                };
                x += width + COL_GAP;
            }
        }
        draft.draw(frame, body_rect, input_rect, app, theme);
    }
    cursor_col_rendered_w
}

pub(super) fn cursor_background(mut style: Style, row: bool, col: bool, theme: Theme) -> Style {
    if row {
        style = style.bg(theme.bg_cursorline);
    } else if col {
        style = style.bg(theme.bg_cursorcol);
    }
    style
}

pub(super) fn focus_cell(style: Style) -> Style {
    style.add_modifier(Modifier::REVERSED | Modifier::BOLD)
}

pub(super) fn align_cell(text: &str, width: usize, right: bool) -> String {
    if right && text.width() < width {
        format!("{}{}", " ".repeat(width - text.width()), text)
    } else {
        pad_to_width(text, width)
    }
}

fn compute_bar_fraction(val: f64, min: f64, max: f64) -> f64 {
    if min == max {
        return if val == 0.0 { 0.0 } else { 1.0 };
    }
    if min > 0.0 && max / min >= 1000.0 {
        let lo = -max.log10();
        let hi = -min.log10();
        let cur = -val.log10();
        ((cur - lo) / (hi - lo)).clamp(0.0, 1.0)
    } else {
        ((val - min) / (max - min)).clamp(0.0, 1.0)
    }
}

fn format_inline_bar(frac: f64, val: f64) -> String {
    let mut steps = (frac.clamp(0.0, 1.0) * 32.0).round() as usize;
    if steps == 0 && val > 0.0 {
        steps = 1;
    }
    let full = steps / 8;
    let rem = steps % 8;
    let mut out = String::with_capacity(16);
    for _ in 0..full {
        out.push('█');
    }
    if full < 4 {
        if rem > 0 {
            out.push(BAR_EIGHTHS[rem - 1]);
        } else {
            out.push(' ');
        }
        while out.chars().count() < 4 {
            out.push(' ');
        }
    }
    out
}

fn effective_pinned_cols(app: &App, view: &TableView, vis_cols: usize) -> usize {
    let headers = app.table.headers().is_some();
    let anchor = usize::from(view.transposed && headers);
    view.visible_pins(headers).max(anchor).min(vis_cols)
}

fn compute_eff_row_start(app: &App, vis_rows: usize, body_height: usize) -> usize {
    if vis_rows == 0 || body_height == 0 {
        return 0;
    }
    let max_start = vis_rows.saturating_sub(body_height);
    let mut start = app.scroll_offset.0.min(max_start);
    if app.cursor.0 < start {
        start = app.cursor.0;
    }
    if app.cursor.0 >= start + body_height {
        start = app.cursor.0 - body_height + 1;
    }
    start.min(max_start)
}

fn sort_dir_for_phys_col(app: &App, phys_col: usize) -> Option<bool> {
    let view = app.view();
    let keys = view.sort_spec.as_deref()?;
    for key in keys {
        if resolve_col_ref_to_phys(&key.col, &app.table, &view.col_order) == Some(phys_col) {
            return Some(key.reverse);
        }
    }
    None
}

fn header_label(app: &App, vis_col: usize, has_hdr: bool) -> String {
    let view = app.view();
    if view.transposed {
        if has_hdr && vis_col == 0 {
            "column".to_string()
        } else {
            let slot = if has_hdr { vis_col - 1 } else { vis_col };
            format!("row_{}", slot + 1)
        }
    } else if let Some(&phys_col) = view.col_order.get(vis_col) {
        let mut base = app
            .table
            .col_name(phys_col)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("${}", vis_col + 1));
        if let Some(reverse) = sort_dir_for_phys_col(app, phys_col) {
            base.push_str(if reverse { " ▼" } else { " ▲" });
        }
        base
    } else {
        format!("${}", vis_col + 1)
    }
}

fn filler_row(
    show_line_numbers: bool,
    gutter_width: usize,
    displayed: &[DisplayColumn],
    visible: &[VisibleColSpec],
    theme: Theme,
) -> Paragraph<'static> {
    let style = theme.base_style().bg(theme.bg_modal_selected).fg(theme.fg_muted);
    let mut spans = Vec::with_capacity(displayed.len() * 2 + 1);
    if gutter_width > 0 {
        let marker_width = if show_line_numbers {
            gutter_width.saturating_sub(COL_GAP)
        } else {
            1
        };
        let marker = pad_to_width("−", marker_width);
        let gutter = pad_to_width(&format!("{marker} │ "), gutter_width);
        spans.push(Span::styled(gutter, style));
    }
    for (index, &column) in displayed.iter().enumerate() {
        let (width, pinned) = match column {
            DisplayColumn::Real(index) => (visible[index].width, visible[index].is_pinned),
            DisplayColumn::Missing(width) => (width, false),
        };
        let text = if index == 0 && gutter_width == 0 { "−" } else { "" };
        spans.push(Span::styled(pad_to_width(text, width), style));
        if let Some(&next) = displayed.get(index + 1) {
            let pinned_next = next.visible_spec(visible).is_some_and(|spec| spec.is_pinned);
            spans.push(col_separator(pinned, pinned_next, Some(theme.bg_modal_selected), theme));
        }
    }
    if spans.is_empty() {
        spans.push(Span::styled("−", style));
    }
    Paragraph::new(Line::from(spans)).style(style)
}

fn col_separator(
    is_pinned: bool,
    next_is_pinned: bool,
    row_bg: Option<Color>,
    theme: Theme,
) -> Span<'static> {
    let is_boundary = is_pinned && !next_is_pinned;
    let sep = if is_boundary { " ┃ " } else { " │ " };
    let mut style = if is_boundary {
        Style::default()
            .fg(theme.accent_yellow)
            .add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(theme.fg_muted)
    };
    if let Some(bg) = row_bg {
        style = style.bg(bg);
    }
    Span::styled(sep, style)
}

fn col_needs_bar_padding(app: &App, vis_col: usize, row_start: usize, row_end: usize) -> bool {
    let view = app.view();
    if !app.show_bars || view.transposed || view.wrap {
        return false;
    }
    let mut finite = 0usize;
    let mut non_finite = 0usize;
    for r in row_start..row_end {
        let cell = app.visible_cell(r, vis_col);
        let trimmed = cell.trim();
        if app.table.is_na(trimmed) {
            continue;
        }
        if parse_f64_or_nan(trimmed).is_finite() {
            finite += 1;
        } else {
            non_finite += 1;
        }
    }
    finite > 0 && finite >= non_finite
}

pub(super) fn comparison_column_width(app: &App, column: usize, rows: std::ops::Range<usize>) -> usize {
    measure_col_raw(app, column, rows.start, rows.end, app.table.headers().is_some(), Some(app.max_col_width.clamp(6, 120)))
}

fn measure_col_raw(
    app: &App,
    vis_col: usize,
    row_start: usize,
    row_end: usize,
    has_hdr: bool,
    cap: Option<usize>,
) -> usize {
    let hdr = header_label(app, vis_col, has_hdr);
    let mut w = sanitize_single_line(&hdr).width().max(MIN_COL_WIDTH);
    for r in row_start..row_end {
        let cell = app.visible_cell(r, vis_col);
        let cw = sanitize_single_line(&cell).width();
        w = w.max(cw);
        if let Some(max_w) = cap
            && w >= max_w
        {
            return max_w;
        }
    }
    if col_needs_bar_padding(app, vis_col, row_start, row_end) {
        w = w.saturating_add(5);
    }
    match cap {
        Some(max_w) => w.min(max_w),
        None => w,
    }
}

fn measure_col(
    app: &App,
    vis_col: usize,
    row_start: usize,
    row_end: usize,
    has_hdr: bool,
    widths: &mut HashMap<usize, usize>,
) -> usize {
    if let Some(&w) = widths.get(&vis_col) {
        return w;
    }
    let max_w = app.max_col_width.clamp(6, 120);
    let clamped = measure_col_raw(app, vis_col, row_start, row_end, has_hdr, Some(max_w));
    widths.insert(vis_col, clamped);
    clamped
}

pub(crate) struct GridMeasureCtx<'a> {
    pub(crate) app: &'a App,
    pub(crate) row_start: usize,
    pub(crate) row_end: usize,
    pub(crate) has_hdr: bool,
    pub(crate) marks: &'a [crate::file_diff::DiffKind],
    pub(crate) widths: &'a mut HashMap<usize, usize>,
}

impl GridMeasureCtx<'_> {
    fn measure_col(&mut self, vis_col: usize) -> usize {
        let width = measure_col(
            self.app,
            vis_col,
            self.row_start,
            self.row_end,
            self.has_hdr,
            self.widths,
        );
        if transposed_record_mark(self.app, vis_col, self.marks).is_some() {
            width.max(header_label(self.app, vis_col, self.has_hdr).width() + 2)
                .min(self.app.max_col_width.clamp(6, 120))
        } else {
            width
        }
    }

    fn measure_col_uncapped(&self, vis_col: usize) -> usize {
        measure_col_raw(
            self.app,
            vis_col,
            self.row_start,
            self.row_end,
            self.has_hdr,
            None,
        )
    }
}

struct HeaderRenderCtx<'a> {
    app: &'a App,
    gutter_width: usize,
    visible_cols: &'a [VisibleColSpec],
    displayed_cols: &'a [DisplayColumn],
    active: bool,
    comparison: bool,
    marks: &'a [crate::file_diff::DiffKind],
    changed_columns: &'a [bool],
    visual_col: Option<(usize, usize)>,
    has_left_overflow: bool,
    has_right_overflow: bool,
    theme: Theme,
}

fn compute_eff_col_start(
    mctx: &mut GridMeasureCtx<'_>,
    eff_pinned: usize,
    vis_cols: usize,
    grid_width: usize,
    preview_col: Option<usize>,
) -> usize {
    if eff_pinned >= vis_cols {
        if preview_col.is_none() {
            mctx.app.rendered_col_start.set(vis_cols);
        }
        return vis_cols;
    }
    let mut pinned_used = 0usize;
    for c in 0..eff_pinned {
        pinned_used += mctx.measure_col(c) + COL_GAP;
        if pinned_used >= grid_width {
            break;
        }
    }
    let avail_scroll = grid_width.saturating_sub(pinned_used);

    let cursor_col = preview_col.unwrap_or(mctx.app.cursor.1).min(vis_cols - 1);
    let cur_start = mctx
        .app
        .rendered_col_start
        .get()
        .max(eff_pinned)
        .min(vis_cols - 1);

    let eff_col_start = if cursor_col < eff_pinned {
        cur_start
    } else if cursor_col <= cur_start && cur_start > eff_pinned {
        let prev = cursor_col.saturating_sub(1).max(eff_pinned);
        if prev < cursor_col {
            let prev_w = mctx.measure_col(prev);
            let cursor_w = mctx.measure_col(cursor_col);
            if prev_w + COL_GAP + cursor_w.min(MIN_COL_WIDTH) <= avail_scroll {
                prev
            } else {
                cursor_col
            }
        } else {
            cursor_col
        }
    } else {
        let mut used = mctx.measure_col(cur_start);
        let mut right_edge = cur_start;
        while right_edge + 1 < vis_cols {
            let next_c = right_edge + 1;
            let add = COL_GAP + mctx.measure_col(next_c);
            if used + add > avail_scroll {
                break;
            }
            used += add;
            right_edge = next_c;
        }

        if cursor_col >= cur_start
            && cursor_col <= right_edge
            && (cursor_col < right_edge || cursor_col + 1 == vis_cols || right_edge == cur_start)
        {
            cur_start
        } else {
            let cursor_w = mctx.measure_col(cursor_col);
            let mut col_start = cursor_col;
            let mut back_used = cursor_w;
            let next_c = cursor_col + 1;
            if next_c < vis_cols {
                let next_w = mctx.measure_col(next_c);
                if back_used + COL_GAP + next_w <= avail_scroll {
                    back_used += COL_GAP + next_w;
                }
            }
            while col_start > eff_pinned {
                let prev = col_start - 1;
                let add = mctx.measure_col(prev) + COL_GAP;
                if back_used + add > avail_scroll {
                    break;
                }
                back_used += add;
                col_start = prev;
            }
            col_start
        }
    };

    if preview_col.is_none() {
        mctx.app.rendered_col_start.set(eff_col_start);
    }
    eff_col_start
}

fn shrink_pinned_cols(
    pinned_desired: &mut [(usize, usize)],
    budget: usize,
    mctx: &mut GridMeasureCtx<'_>,
) {
    if pinned_desired.is_empty() {
        return;
    }
    let gaps = COL_GAP * pinned_desired.len().saturating_sub(1);
    let w_budget = budget.saturating_sub(gaps);
    let total_w: usize = pinned_desired.iter().map(|(_, w)| *w).sum();
    if total_w > w_budget && total_w > 0 {
        let n = pinned_desired.len();
        if n == 1 {
            pinned_desired[0].1 = w_budget.max(1);
            return;
        }
        let extra_budget = w_budget.saturating_sub(n * MIN_COL_WIDTH);
        let extra_total: usize = pinned_desired
            .iter()
            .map(|(_, w)| w.saturating_sub(MIN_COL_WIDTH))
            .sum();
        let mut assigned_sum = 0usize;
        for (_, w) in pinned_desired.iter_mut() {
            let extra = (w.saturating_sub(MIN_COL_WIDTH) * extra_budget)
                .checked_div(extra_total)
                .unwrap_or(0);
            *w = MIN_COL_WIDTH + extra;
            assigned_sum += *w;
        }
        // Distribute any rounding remainder up to each col's desired width.
        let mut leftover = w_budget.saturating_sub(assigned_sum);
        for (c, w) in pinned_desired.iter_mut() {
            if leftover == 0 {
                break;
            }
            let desired = mctx.measure_col(*c);
            if *w < desired {
                let add = (desired - *w).min(leftover);
                *w += add;
                leftover -= add;
            }
        }
    }
}

pub(crate) fn select_visible_cols(
    mctx: &mut GridMeasureCtx<'_>,
    eff_pinned: usize,
    eff_col_start: usize,
    vis_cols: usize,
    grid_width: usize,
    cursor_col: usize,
) -> Vec<VisibleColSpec> {
    let mut out = Vec::new();
    let mut remaining = grid_width;
    let need_scroll_cursor = cursor_col >= eff_pinned && eff_col_start < vis_cols;

    if eff_pinned > 0 {
        // Choose the interval before measuring: a transposed prefix can be
        // much larger than the viewport. Reserve the active scroll column or
        // slide the pinned interval just enough to keep the cursor visible.
        let budget = if need_scroll_cursor {
            grid_width.saturating_sub(COL_GAP + MIN_COL_WIDTH)
        } else {
            grid_width
        };
        let slots = ((budget + COL_GAP) / (MIN_COL_WIDTH + COL_GAP))
            .max(usize::from(budget > 0))
            .min(eff_pinned);
        let start = if cursor_col < eff_pinned {
            (cursor_col + 1).saturating_sub(slots)
        } else {
            0
        };
        let keep_labels = mctx.app.view().transposed && mctx.has_hdr && slots >= 2;
        let mut pinned_desired: Vec<_> = (start..start + slots)
            .map(|index| {
                let c = if keep_labels && index == start { 0 } else { index };
                (c, mctx.measure_col(c))
            })
            .collect();
        shrink_pinned_cols(&mut pinned_desired, budget, mctx);

        for (c, desired_w) in pinned_desired {
            if remaining == 0 {
                break;
            }
            let w = desired_w.min(remaining.max(1));
            out.push(VisibleColSpec {
                vis_col: c,
                width: w,
                is_pinned: true,
                header: header_label(mctx.app, c, mctx.has_hdr),
            });
            remaining = remaining.saturating_sub(w + COL_GAP);
        }
    }

    for c in eff_col_start..vis_cols {
        if remaining == 0 && !out.is_empty() {
            break;
        }
        let desired = mctx.measure_col(c);
        if desired <= remaining || out.is_empty() || c == cursor_col {
            let w = desired.min(remaining.max(1));
            out.push(VisibleColSpec {
                vis_col: c,
                width: w,
                is_pinned: false,
                header: header_label(mctx.app, c, mctx.has_hdr),
            });
            remaining = remaining.saturating_sub(w + COL_GAP);
            if remaining == 0 {
                break;
            }
        } else {
            break;
        }
    }

    // Smart remaining-width expansion: when all columns fit with spare space on the right,
    // expand truncated columns (e.g. GFF attributes / VCF INFO) up to their uncapped content width.
    let max_w = mctx.app.max_col_width.clamp(6, 120);
    if out.last().is_some_and(|c| c.vis_col + 1 == vis_cols) {
        let used_width = out.iter().map(|c| c.width).sum::<usize>()
            + COL_GAP * out.len().saturating_sub(1);
        let mut spare = grid_width.saturating_sub(used_width);
        if spare > 0 {
            let mut needs: Vec<(usize, usize)> = out
                .iter()
                .enumerate()
                .filter_map(|(i, spec)| {
                    if spec.width == max_w {
                        let full_w = mctx.measure_col_uncapped(spec.vis_col);
                        let need = full_w.saturating_sub(spec.width);
                        (need > 0).then_some((i, need))
                    } else {
                        None
                    }
                })
                .collect();
            while spare > 0 && !needs.is_empty() {
                let mut progressed = false;
                for (idx, need) in &mut needs {
                    if spare == 0 {
                        break;
                    }
                    if *need > 0 {
                        out[*idx].width += 1;
                        *need -= 1;
                        spare -= 1;
                        progressed = true;
                    }
                }
                if !progressed {
                    break;
                }
            }
        }
    }

    out
}

fn transposed_record_mark(app: &App, vis_col: usize, marks: &[crate::file_diff::DiffKind]) -> Option<crate::file_diff::DiffKind> {
    if !app.view().transposed || marks.is_empty() {
        return None;
    }
    let position = vis_col.checked_sub(usize::from(app.table.headers().is_some()))?;
    let record = *app.view().row_indices.get(position)? as usize;
    marks.get(record).copied().filter(|kind| *kind != crate::file_diff::DiffKind::Equal)
}

fn render_table_header(frame: &mut Frame, area: Rect, ctx: &HeaderRenderCtx<'_>) {
    let HeaderRenderCtx {
        app,
        gutter_width,
        visible_cols,
        displayed_cols,
        active,
        comparison,
        marks,
        changed_columns,
        visual_col,
        has_left_overflow,
        has_right_overflow,
        theme,
    } = *ctx;
    let header_focused = active && app.table_focus == TableFocus::Header;
    let matcher = app.has_selectable_header().then(|| app.front_matcher()).flatten();
    let any_pinned = visible_cols.iter().any(|c| c.is_pinned);
    let mut spans = Vec::with_capacity(visible_cols.len() * 2 + 2);
    if gutter_width > 0 {
        let lead = if header_focused { ">" } else { " " };
        let gutter_base = if app.show_line_numbers {
            let num_w = gutter_width.saturating_sub(5);
            format!("{lead} {:>num_w$} │", "#")
        } else {
            format!("{lead} │")
        };
        let gutter_style = if header_focused {
            Style::default()
                .fg(theme.accent_cyan)
                .bg(theme.bg_cursorline)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default()
                .fg(theme.fg_muted)
                .add_modifier(Modifier::BOLD)
        };
        spans.push(Span::styled(pad_to_width(&gutter_base, gutter_width.saturating_sub(1)), gutter_style));
        if has_left_overflow && !any_pinned {
            let mut overflow_style = Style::default()
                .fg(theme.accent_yellow)
                .add_modifier(Modifier::BOLD);
            if header_focused {
                overflow_style = overflow_style.bg(theme.bg_cursorline);
            }
            spans.push(Span::styled("‹", overflow_style));
        } else {
            spans.push(Span::styled(" ", gutter_style));
        }
    }

    for (display_index, displayed) in displayed_cols.iter().enumerate() {
        let Some(spec) = displayed.visible_spec(visible_cols) else {
            if let DisplayColumn::Missing(width) = *displayed {
                let style = theme.diff_axis_style(theme.base_style());
                spans.push(Span::styled(pad_to_width("−", width), style));
                if display_index + 1 < displayed_cols.len() {
                    spans.push(col_separator(false, false, None, theme));
                }
            }
            continue;
        };
        let record_marker = transposed_record_mark(app, spec.vis_col, marks);
        let changed = matches!(*displayed, DisplayColumn::Real(index)
            if changed_columns.get(index) == Some(&true));
        let in_visual = visual_col.is_some_and(|(c1, c2)| spec.vis_col >= c1 && spec.vis_col <= c2);
        let is_focused_hdr = header_focused && spec.vis_col == app.cursor.1;
        let mut style = Style::default()
            .fg(theme.col_color(spec.vis_col))
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
        if is_focused_hdr {
            style = style.bg(if in_visual {
                theme.bg_visual
            } else if comparison {
                theme.bg_cursorcol
            } else {
                theme.bg_cursorline
            });
            if !comparison {
                style = style.add_modifier(Modifier::REVERSED);
            }
        } else if in_visual {
            style = style.bg(theme.bg_visual);
        } else if header_focused {
            style = style.bg(theme.bg_cursorline);
        } else if spec.vis_col == app.cursor.1 && !comparison {
            style = style.bg(theme.bg_cursorcol);
        }
        if changed || record_marker.is_some() {
            style = theme.diff_axis_style(style);
            if in_visual {
                style = style.bg(theme.bg_visual);
            } else if theme.bg_diff_row == Color::Reset {
                style = style.add_modifier(Modifier::REVERSED);
            }
        }
        if comparison && active && spec.vis_col == app.cursor.1 && !in_visual {
            let focus = if is_focused_hdr { DiffFocus::Cell } else { DiffFocus::Column };
            style = theme.diff_focus_style(style, focus, changed || record_marker.is_some(), None);
        }
        let unpack_src = if !app.view().transposed {
            app.view()
                .col_order
                .get(spec.vis_col)
                .and_then(|&p| app.table.unpack_source_name(p))
        } else {
            None
        };
        let marked_name = record_marker.map(|mark| format!("{} {}", mark.symbol(), spec.header));
        let clean_hdr = sanitize_single_line(marked_name.as_deref().unwrap_or(&spec.header));
        let (hdr_core, sort_arrow) = if let Some(core) = clean_hdr.strip_suffix(" ▲") {
            (core, " ▲")
        } else if let Some(core) = clean_hdr.strip_suffix(" ▼") {
            (core, " ▼")
        } else {
            (clean_hdr.as_ref(), "")
        };
        let (base, dimmed_at) = split_unpack_provenance(hdr_core, unpack_src.as_deref(), false);
        let header_edit = match &app.mode {
            Mode::HeaderEdit(edit) if active && spec.vis_col == edit.vis_col => Some(edit),
            _ => None,
        };
        if let Some(edit) = header_edit {
            let edit_style = Style::default()
                .fg(theme.fg_primary)
                .bg(theme.bg_modal_selected)
                .add_modifier(Modifier::BOLD);
            let mut cur = edit.cursor.min(edit.text.len());
            while cur > 0 && !edit.text.is_char_boundary(cur) {
                cur -= 1;
            }
            let (win_s, win_e, left_el, right_el) =
                super::filter_cut_view::horizontal_cursor_window(&edit.text, cur, spec.width);
            let cur_clamped = cur.clamp(win_s, win_e);
            let mut shown = String::new();
            if left_el {
                shown.push('‹');
            }
            shown.push_str(&edit.text[win_s..cur_clamped]);
            shown.push('▎');
            shown.push_str(&edit.text[cur_clamped..win_e]);
            if right_el {
                shown.push('›');
            }
            let label = pad_to_width(&sanitize_single_line(&shown), spec.width);
            spans.push(Span::styled(label, edit_style));
        } else if let Some(matcher) = &matcher
            && let Some(raw) = app.table.col_name(app.view().col_order[spec.vis_col])
            && let ranges = front_ranges(matcher, raw, spec.width)
            && !ranges.is_empty()
        {
            push_front_text(&mut spans, &clean_hdr, &ranges, spec.width, is_focused_hdr, style, theme);
        } else if let Some(at_suf) = dimmed_at {
            let muted_style = if is_focused_hdr {
                style.remove_modifier(Modifier::BOLD)
            } else {
                style.fg(theme.fg_muted).remove_modifier(Modifier::BOLD)
            };
            let arrow_w = sort_arrow.width();
            let text_budget = spec.width.saturating_sub(arrow_w);
            push_styled_col_label(
                &mut spans,
                base,
                Some(&at_suf),
                text_budget,
                style,
                muted_style,
            );
            if !sort_arrow.is_empty() && arrow_w <= spec.width {
                spans.push(Span::styled(sort_arrow.to_string(), style));
            }
        } else {
            let label = pad_to_width(clean_hdr.as_ref(), spec.width);
            spans.push(Span::styled(label, style));
        }

        if let Some(next) = displayed_cols.get(display_index + 1) {
            let next_spec = next.visible_spec(visible_cols);
            let next_is_pinned = next_spec.is_some_and(|next| next.is_pinned);
            let sep_bg = if visual_col
                .is_some_and(|(c1, c2)| spec.vis_col >= c1 && next_spec.is_some_and(|next| next.vis_col <= c2))
            {
                Some(theme.bg_visual)
            } else if header_focused {
                Some(theme.bg_cursorline)
            } else {
                None
            };
            if spec.is_pinned && !next_is_pinned && has_left_overflow {
                let mut boundary_style = Style::default()
                    .fg(theme.accent_yellow)
                    .add_modifier(Modifier::BOLD);
                if let Some(bg) = sep_bg {
                    boundary_style = boundary_style.bg(bg);
                }
                spans.push(Span::styled(" ┃‹", boundary_style));
            } else {
                spans.push(col_separator(
                    spec.is_pinned,
                    next_is_pinned,
                    sep_bg,
                    theme,
                ));
            }
        }
    }

    let row_bg = if header_focused {
        theme.base_style().bg(theme.bg_cursorline)
    } else {
        theme.base_style()
    };
    frame.render_widget(Paragraph::new(Line::from(spans)).style(row_bg), area);

    if has_right_overflow && area.width > 0 {
        let right_marker = Rect {
            x: area.x + area.width - 1,
            y: area.y,
            width: 1,
            height: 1,
        };
        let mut marker_style = Style::default()
            .fg(theme.accent_yellow)
            .add_modifier(Modifier::BOLD);
        if header_focused {
            marker_style = marker_style.bg(theme.bg_cursorline);
        }
        frame.render_widget(
            Paragraph::new(Span::styled("›", marker_style)).style(row_bg),
            right_marker,
        );
    }
}

fn wrapped_row_height(
    app: &App,
    vis_row: usize,
    visible_cols: &[VisibleColSpec],
    max_h: usize,
) -> usize {
    let mut h = 1usize;
    for spec in visible_cols {
        let cell = app.visible_cell(vis_row, spec.vis_col);
        let lines = wrap_to_width(&cell, spec.width).len();
        h = h.max(lines);
    }
    h.min(max_h.max(1))
}

