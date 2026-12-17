//! Interactive summaries, drill-down return positions and mutation previews.
use super::{
    App, AppAction, CommandState, Mode, TableFocus, ex,
    modals::{CutModalState, GroupModalState, GroupSortCol, SummaryModalState},
    theme::Theme,
    widgets::{sanitize_single_line, truncate_to_width},
};
use crate::{
    analysis::{Operation, Report, apply_stage, calculation::ValueExpr, resolve_column},
    expr::format_col_expr_ref,
    ops::PipelineOp,
    summary::{FreqFilterKind, GroupAggSpec, GroupRow, build_drilldown_filter},
    table::ColumnIdentity,
    writer::ExportScope,
};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::{
    Frame,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::{Clear, Paragraph},
};
use std::collections::{BTreeSet, HashSet};
use unicode_width::UnicodeWidthStr;

#[derive(Debug, Clone, PartialEq)]
enum Content {
    Report {
        kind: Operation,
        args: String,
        report: Report,
    },
    Preview {
        changes: Vec<(usize, usize, String)>,
    },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Panel {
    content: Content,
    row: usize,
    col: usize,
    error: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) struct ReturnToReport {
    origin: u64,
    base_width: usize,
    columns: Vec<(usize, ColumnIdentity)>,
    target: ReportTarget,
}

/// Keep only the query and focused keys. The parent view can change while
/// inspecting its records, so both counts and display positions can be stale.
#[derive(Debug, Clone)]
enum ReportTarget {
    Table {
        kind: Operation,
        args: String,
        keys: Vec<usize>,
        axis: Option<usize>,
        aggs: Vec<GroupAggSpec>,
        row: usize,
        col: usize,
        values: Vec<String>,
        category: Option<String>,
    },
    Summary {
        column: usize,
        histogram: bool,
        order: Option<(bool, bool)>,
        header: Option<HeaderPosition>,
        from_cut: bool,
        position: CategoryPosition,
    },
    Group {
        column: usize,
        aggs: Vec<GroupAggSpec>,
        order: Option<(GroupSortCol, bool)>,
        position: CategoryPosition,
    },
}

#[derive(Debug, Clone, Copy)]
struct HeaderPosition {
    visible_col: usize,
    scroll_col: usize,
    rendered_start: usize,
    role_controls: bool,
}

impl HeaderPosition {
    fn restore(self, app: &mut App, column: usize) -> bool {
        let order = &app.view().col_order;
        // A repeated projection may still have the original occurrence in place.
        let visible = if order.get(self.visible_col) == Some(&column) {
            self.visible_col
        } else if let Some(index) = order.iter().position(|&c| c == column) {
            index
        } else {
            app.table_focus = TableFocus::Data;
            return false;
        };
        app.rendered_col_start.set(self.rendered_start.min(order.len()));
        app.scroll_offset = (0, self.scroll_col);
        app.cursor = (0, visible);
        app.table_focus = TableFocus::Header;
        app.clamp_cursor_and_scroll();
        true
    }
}

#[derive(Debug, Clone)]
struct CategoryPosition {
    index: usize,
    focus: FreqFilterKind,
    selected: Vec<FreqFilterKind>,
}

impl CategoryPosition {
    fn from_summary(state: &SummaryModalState) -> Option<Self> {
        let items = state.active_items();
        Some(Self {
            index: state.cursor,
            focus: items.get(state.cursor)?.filter_kind.clone(),
            selected: state.active_selected().iter()
                .filter_map(|&i| items.get(i).map(|item| item.filter_kind.clone())).collect(),
        })
    }

    fn restore_summary(&self, state: &mut SummaryModalState) {
        let (cursor, selected, message) =
            self.restore(state.active_items().iter().map(|it| it.filter_kind.clone()));
        state.cursor = cursor;
        *state.active_selected_mut() = selected;
        state.status_msg = message;
    }

    fn restore(&self, items: impl Iterator<Item = FreqFilterKind>) -> (usize, BTreeSet<usize>, Option<String>) {
        let mut focus = None;
        let mut selected = BTreeSet::new();
        let mut last = 0;
        for (index, item) in items.enumerate() {
            if item == self.focus {
                focus = Some(index);
            }
            if self.selected.contains(&item) {
                selected.insert(index);
            }
            last = index;
        }
        let missing = focus.is_none() || selected.len() != self.selected.len();
        (focus.unwrap_or(self.index.min(last)), selected,
            missing.then(|| "A previous category is no longer listed · check selection".into()))
    }
}

fn remember(app: &mut App, target: ReportTarget) {
    let Some(origin) = app.history.drilldown_origin() else { return };
    let (keys, axis, aggs): (&[usize], _, &[GroupAggSpec]) = match &target {
        ReportTarget::Table { keys, axis, aggs, .. } => (keys, *axis, aggs),
        ReportTarget::Group { column, aggs, .. } => (std::slice::from_ref(column), None, aggs),
        ReportTarget::Summary { column, .. } => (std::slice::from_ref(column), None, &[]),
    };
    let columns = keys.iter().copied()
        .chain(axis)
        .chain(aggs.iter().map(|agg| agg.phys_col))
        .map(|column| (column, ColumnIdentity::capture(&app.table, column)))
        .collect();
    app.analysis_returns.push(ReturnToReport {
        origin, base_width: app.table.base_num_cols(), columns, target,
    });
    if app.analysis_returns.len() > 200 {
        app.analysis_returns.remove(0);
    }
}

pub(super) fn refresh_summary(app: &App, state: SummaryModalState) -> SummaryModalState {
    let mut fresh = SummaryModalState::rebuild(
        app, state.summary.phys_col, state.show_histogram, state.frequency_order(),
    );
    if let Some(position) = CategoryPosition::from_summary(&state) {
        position.restore_summary(&mut fresh);
    }
    fresh.row_role_control = state.row_role_control;
    fresh.return_to_cut = state.return_to_cut;
    fresh
}

pub(super) fn remember_summary(app: &mut App, state: &SummaryModalState) {
    let Some(position) = CategoryPosition::from_summary(state) else { return };
    remember(app, ReportTarget::Summary {
        column: state.summary.phys_col,
        histogram: state.show_histogram,
        order: state.frequency_order(),
        header: (app.table_focus == TableFocus::Header && state.return_to_cut.is_none())
            .then_some(HeaderPosition {
                visible_col: app.cursor.1,
                scroll_col: app.scroll_offset.1,
                rendered_start: app.rendered_col_start.get(),
                role_controls: state.row_role_control.is_some(),
            }),
        from_cut: state.return_to_cut.is_some(),
        position,
    });
}

pub(super) fn group_kind(row: &GroupRow) -> FreqFilterKind {
    if row.is_na { FreqFilterKind::IsNa } else { FreqFilterKind::ExactValue(row.key.clone()) }
}

pub(super) fn remember_group(app: &mut App, state: &GroupModalState) {
    let rows = &state.summary.rows;
    let Some(row) = rows.get(state.cursor) else { return };
    remember(app, ReportTarget::Group {
        column: state.summary.group_col,
        aggs: state.aggs.clone(),
        order: state.sorted.then_some((state.sort_col, state.sort_desc)),
        position: CategoryPosition {
            index: state.cursor,
            focus: group_kind(row),
            selected: state.selected_rows.iter().filter_map(|&i| rows.get(i).map(group_kind)).collect(),
        },
    });
}

pub(super) fn execute(
    app: &mut App,
    kind: Operation,
    args: &str,
    include_filtered_parent: bool,
) -> Result<(), String> {
    if app.view().transposed {
        return Err("Return to the original orientation with :transpose first".into());
    }
    if kind.produces_summary() {
        let report = Report::compute(kind, args, &app.table, app.view())?;
        let col = report
            .keys
            .len()
            .min(report.headers.len().saturating_sub(1));
        app.mode = Mode::Analysis(Box::new(Panel {
            content: Content::Report {
                kind,
                args: args.into(),
                report,
            },
            row: 0,
            col,
            error: None,
        }));
    } else {
        let mut view = ex::freeze_view(app);
        let old_rows = view.row_indices.len();
        apply_stage(kind, args, &mut app.table, &mut view, include_filtered_parent)?;
        app.last_table_edit = None;
        let label = if kind == Operation::Dedup {
            let removed = old_rows - view.row_indices.len();
            if removed == 0 {
                app.status_msg = Some("No duplicate keys".into());
                return Ok(());
            }
            format!("Removed {removed} duplicate rows")
        } else {
            ex::note_marked_columns(&mut view);
            format!(
                "Added column {}",
                app.table.col_name(app.table.num_cols() - 1).unwrap_or("")
            )
        };
        view.cli_prefix_ops
            .push(PipelineOp::Analysis(kind, args.to_owned()));
        app.push_view_with_label(view, Some(label.clone()));
        if kind == Operation::AddColumn {
            app.cursor.1 = app.view().col_order.len() - 1;
            app.clamp_cursor_and_scroll();
            app.history.set_current_cursor(app.cursor);
        }
        app.status_msg = Some(format!("{label} · u undo"));
    }
    Ok(())
}

pub(super) fn edit_command(app: &mut App, header: bool) {
    app.clear_prefixes();
    if !header {
        app.open_visual_command("'<,'>mutate ");
        return;
    }
    let input = format!("mutate ${} = ", app.cursor.1 + 1);
    app.mode = Mode::Command(CommandState {
        cursor: input.len(),
        input,
        ..CommandState::default()
    });
}

pub(super) fn parse_mutate_target<'a>(
    args: &'a str,
    table: &crate::table::DataTable,
    view: &crate::ops::TableView,
) -> Result<Option<(usize, &'a str)>, String> {
    let trimmed = args.trim_start();
    let bytes = trimmed.as_bytes();
    let Some(&first) = bytes.first() else {
        return Ok(None);
    };
    if matches!(first, b'"' | b'\'') {
        return Ok(None);
    }
    if first == b'$' {
        let Ok((col_ref, end)) = crate::expr::scan_col_ref(trimmed, 0) else {
            return Ok(None);
        };
        let rest = trimmed[end..].trim_start();
        if let Some(formula) = rest.strip_prefix('=')
            && !formula.starts_with(['=', '~'])
        {
            let col = crate::expr::resolve_col(&col_ref, table, &view.col_order)
                .map_err(|err| err.to_string())?;
            return Ok(Some((col, formula)));
        }
        return Ok(None);
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(b, b'(' | b'"' | b'\'' | b'$' | b'+' | b'*' | b'/' | b'%') {
            return Ok(None);
        }
        if b == b'=' {
            let after = &trimmed[i + 1..];
            if after.starts_with(['=', '~']) {
                return Ok(None);
            }
            let target = trimmed[..i].trim();
            if target.is_empty() {
                return Ok(None);
            }
            let col = resolve_column(target, table, view)?;
            return Ok(Some((col, after)));
        }
    }
    Ok(None)
}
pub(super) fn preview(app: &mut App, args: &str, range: Option<ExportScope>) -> Result<(), String> {
    let view = app.view();
    if view.transposed {
        return Err("Return to the original orientation with :transpose first".into());
    }
    let row_count = view.row_indices.len();
    let col_count = view.col_order.len();
    if row_count == 0 || col_count == 0 {
        return Err("No visible cells to update".into());
    }
    let (r1, r2, c1, c2) = match range {
        Some(ExportScope::RectBlock { r1, r2, c1, c2 }) => (r1, r2, c1, c2),
        Some(ExportScope::RowRange(first, last)) => (first, last, 0, col_count - 1),
        Some(ExportScope::Bookmarked | ExportScope::FrontMatterOnly { .. }) => {
            return Err("Use a visible data selection for :mutate".into());
        }
        _ => (0, row_count - 1, 0, col_count - 1),
    };
    let rows = view
        .row_indices
        .get(r1..=r2)
        .ok_or("Selected records are no longer visible")?;
    let columns = view
        .col_order
        .get(c1..=c2)
        .ok_or("Selected columns are no longer visible")?;
    let (formula, targets) = if let Some((col, formula)) = parse_mutate_target(args, &app.table, view)? {
        if !columns.contains(&col) {
            return Err("Choose a column inside the visible selection".into());
        }
        (formula, vec![col])
    } else if range.is_some() {
        (args, columns.to_vec())
    } else {
        return Err("Use :mutate column = expression, or select cells and press m".into());
    };
    let mut seen = HashSet::new();
    for &col in &targets {
        if !seen.insert(col) {
            return Err("Selection repeats a source column".into());
        }
        app.editable_column(col)?;
    }
    let expr = ValueExpr::parse(formula, &app.table, view, true)?;
    const MAX_MUTATE_BYTES: usize = 256 * 1024 * 1024;
    let byte_limit = MAX_MUTATE_BYTES.min(crate::compress::max_decompress_bytes());
    let mut changes = Vec::new();
    let mut total_bytes: usize = 0;
    for (index, &row) in rows.iter().enumerate() {
        let row = row as usize;
        for &col in &targets {
            let new = expr
                .eval(&app.table, row, Some(col))
                .map_err(|err| format!("Row {}, column {}: {err}", r1 + index + 1, col + 1))?;
            if app.table.cell(row, col) != new {
                total_bytes = total_bytes
                    .checked_add(std::mem::size_of::<(usize, usize, String)>() + new.len())
                    .filter(|&b| b <= byte_limit)
                    .ok_or("Mutate result exceeds size limit")?;
                changes.push((row, col, new));
            }
        }
    }
    if changes.is_empty() {
        app.last_table_edit = None;
        app.status_msg = Some("No values would change".into());
    } else {
        app.mode = Mode::Analysis(Box::new(Panel {
            content: Content::Preview { changes },
            row: 0,
            col: 0,
            error: None,
        }));
    }
    Ok(())
}

fn condition(app: &App, column: usize, value: &str) -> Result<String, String> {
    let selector = format_col_expr_ref(column, &app.table, &app.view().col_order)
        .ok_or("No unambiguous column reference for drill-down")?;
    let kind = if app.table.is_na(value) {
        FreqFilterKind::IsNa
    } else {
        FreqFilterKind::ExactValue(value.to_owned())
    };
    Ok(build_drilldown_filter(&selector, &[&kind]))
}

impl Panel {
    pub(super) fn hint(&self) -> &'static str {
        match self.content {
            Content::Report { .. } => " h/l column  j/k row  Enter inspect records  q return",
            Content::Preview { .. } => " j/k inspect changes  Enter apply  Esc cancel",
        }
    }

    fn confirm(&mut self, app: &mut App) -> Result<(), String> {
        match &mut self.content {
            Content::Preview { changes } => {
                let count = changes.len();
                let outside =
                    app.commit_cell_changes(changes.clone(), app.cursor, "Mutate cells".into())?;
                app.report_grid_edit("Updated", count, outside);
            }
            Content::Report { kind, args, report } => {
                let values = report.rows.get(self.row).ok_or("No rows to inspect")?;
                let mut conditions = Vec::new();
                for (&col, value) in report.keys.iter().zip(values) {
                    conditions.push(condition(app, col, value)?);
                }
                if let Some(axis) = report.axis
                    && self.col >= report.keys.len()
                {
                    let category = &report.labels[(self.col - report.keys.len()) / report.stride];
                    conditions.push(condition(app, axis, category)?);
                }
                let mut next = app.view().clone();
                next.push_drilldown(&app.table, conditions.join(" && "))
                    .map_err(|err| err.to_string())?;
                if next.row_indices.is_empty() {
                    return Err("No records in this combination".into());
                }
                let count = next.row_indices.len();
                app.push_view(next);
                app.table_focus = TableFocus::Data;
                remember(app, ReportTarget::Table {
                    kind: *kind,
                    args: args.clone(),
                    keys: report.keys.clone(),
                    axis: report.axis,
                    aggs: report.aggs.clone(),
                    row: self.row,
                    col: self.col,
                    values: values[..report.keys.len()].to_vec(),
                    category: report.axis.filter(|_| self.col >= report.keys.len())
                        .map(|_| report.labels[(self.col - report.keys.len()) / report.stride].clone()),
                });
                app.status_msg = Some(format!(
                    "Drilled into {count} records · q return to summary"
                ));
            }
        }
        Ok(())
    }

    pub(super) fn draw(&self, frame: &mut Frame, area: Rect, app: &App, theme: Theme) {
        if area.width < 5 || area.height < 3 {
            return;
        }
        let (name, count) = match &self.content {
            Content::Preview { changes } => ("Mutate · changed cells", changes.len()),
            Content::Report { kind, report, .. } => (kind.name(), report.rows.len()),
        };
        let title = format!(" {name} · {count} ");
        let block = theme.modal_block(title, theme.accent_cyan);
        let inner = block.inner(area);
        frame.render_widget(Clear, area);
        frame.render_widget(block, area);
        let height =
            usize::from(inner.height).saturating_sub(1 + usize::from(self.error.is_some()));
        let start = (self.row + 1).saturating_sub(height);
        let active = Style::default().add_modifier(Modifier::REVERSED);
        let header = Style::default()
            .fg(theme.accent_cyan)
            .add_modifier(Modifier::BOLD);
        let mut lines = Vec::new();
        match &self.content {
            Content::Preview { changes } => {
                lines.push(Line::styled("Source row · column · old → new", header));
                for (i, (r, c, value)) in changes.iter().enumerate().skip(start).take(height) {
                    let col = app.table.col_name(*c).unwrap_or("");
                    let text = format!(
                        "{} · {} · {:?} → {:?}",
                        r + 1,
                        col,
                        app.table.cell(*r, *c),
                        value
                    );
                    lines.push(Line::styled(
                        sanitize_single_line(&text).into_owned(),
                        if i == self.row {
                            active
                        } else {
                            Style::default()
                        },
                    ));
                }
            }
            Content::Report { report, .. } => {
                let width = usize::from(inner.width);
                let page = (width / 16).max(1).min(report.headers.len());
                let first = (self.col + 1).saturating_sub(page);
                let col_width = (width / page).saturating_sub(1);
                let row_line = |row: &[String], style: Style, highlight: bool| {
                    let cells = row
                        .iter()
                        .enumerate()
                        .skip(first)
                        .take(page)
                        .map(|(j, v)| {
                            let text = truncate_to_width(&sanitize_single_line(v), col_width);
                            let pad = " ".repeat(col_width.saturating_sub(text.width()) + 1);
                            Span::styled(
                                format!("{text}{pad}"),
                                if highlight && j == self.col {
                                    active
                                } else {
                                    style
                                },
                            )
                        })
                        .collect::<Vec<_>>();
                    Line::from(cells)
                };
                lines.push(row_line(&report.headers, header, false));
                for (i, row) in report.rows.iter().enumerate().skip(start).take(height) {
                    lines.push(row_line(row, Style::default(), i == self.row));
                }
            }
        }
        if let Some(err) = &self.error {
            lines.push(Line::styled(
                sanitize_single_line(err).into_owned(),
                Style::default().fg(theme.accent_red),
            ));
        }
        frame.render_widget(Paragraph::new(lines), inner);
    }
}

pub(super) fn handle(app: &mut App, key: KeyEvent) -> AppAction {
    let Mode::Analysis(mut panel) = std::mem::replace(&mut app.mode, Mode::Normal) else {
        unreachable!()
    };
    let (rows, cols) = match &panel.content {
        Content::Preview { changes } => (changes.len(), 1),
        Content::Report { report, .. } => (report.rows.len(), report.headers.len()),
    };
    panel.error = None;
    if !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT)
    {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return AppAction::Continue,
            KeyCode::Enter => match panel.confirm(app) {
                Ok(()) => return AppAction::Continue,
                Err(err) => panel.error = Some(err),
            },
            KeyCode::Down | KeyCode::Char('j') => {
                panel.row = (panel.row + 1).min(rows.saturating_sub(1))
            }
            KeyCode::Up | KeyCode::Char('k') => panel.row = panel.row.saturating_sub(1),
            KeyCode::Left | KeyCode::Char('h') => panel.col = panel.col.saturating_sub(1),
            KeyCode::Right | KeyCode::Char('l') => {
                panel.col = (panel.col + 1).min(cols.saturating_sub(1))
            }
            KeyCode::Home => panel.row = 0,
            KeyCode::End | KeyCode::Char('G') => panel.row = rows.saturating_sub(1),
            _ => {}
        }
    }
    app.mode = Mode::Analysis(panel);
    AppAction::Continue
}

pub(super) fn return_to_report(app: &mut App, origin: u64) {
    let Some(ret) = app
        .analysis_returns
        .iter()
        .rev()
        .find(|ret| ret.origin == origin)
        .cloned()
    else {
        return;
    };
    if app.view().transposed {
        app.status_msg = Some("Unable to refresh summary: Return to the original orientation with :transpose first".into());
        return;
    }
    if ret.base_width != app.table.base_num_cols()
        || ret.columns.iter().any(|(column, identity)| !identity.matches(&app.table, *column))
    {
        app.status_msg = Some("Unable to refresh summary: Summary columns changed".into());
        return;
    }
    if let Err(error) = restore_report(app, ret.target) {
        app.status_msg = Some(format!("Unable to refresh summary: {error}"));
    }
}

fn restore_report(app: &mut App, target: ReportTarget) -> Result<(), String> {
    match target {
        ReportTarget::Table { kind, args, keys, axis, aggs, row, col, values, category } => {
            let report = Report::compute_resolved(keys, axis, aggs, &app.table, app.view())?;
            let found_row = report.rows.iter().position(|r| r.starts_with(&values));
            let found_col = if let Some(category) = category {
                let start = report.keys.len();
                let metric = (col - start) % report.stride;
                report.labels.iter().position(|label| label == &category)
                    .map(|index| start + index * report.stride + metric)
            } else {
                Some(col)
            };
            let missing = found_row.is_none() || found_col.is_none();
            app.mode = Mode::Analysis(Box::new(Panel {
                row: found_row.unwrap_or_else(|| row.min(report.rows.len().saturating_sub(1))),
                col: found_col.unwrap_or_else(|| col.min(report.headers.len().saturating_sub(1))),
                content: Content::Report { kind, args, report },
                error: missing.then(|| "Previous group or category is no longer listed".into()),
            }));
        }
        ReportTarget::Summary { column, histogram, order, header, from_cut, position } => {
            let hidden = header.is_some_and(|origin| !origin.restore(app, column));
            let mut state = SummaryModalState::rebuild(app, column, histogram, order);
            // Unapplied drafts cannot drill down. Rebuild a clean checklist from
            // the current projection, without caching its samples in history.
            if from_cut {
                state.return_to_cut = Some(Box::new(CutModalState::checklist_for_column(app, column)));
            }
            if !hidden && header.is_some_and(|origin| origin.role_controls)
                && app.offers_row_roles() && app.table.headers().is_some()
            {
                state.row_role_control = Some(super::row_roles::RowRoleControl::new(super::row_roles::RowRole::Header));
            }
            position.restore_summary(&mut state);
            if hidden {
                let hint = "Original column hidden · close and press _ to restore";
                state.status_msg = Some(state.status_msg.take()
                    .map_or_else(|| hint.into(), |warning| format!("{hint} · {warning}")));
            }
            app.mode = Mode::SummaryModal(state);
        }
        ReportTarget::Group { column, aggs, order, position } => {
            crate::analysis::check_agg_integer_precision(&aggs, &app.table, app.view())?;
            let mut state = GroupModalState::open(app, column, &aggs);
            if let Some((sort, descending)) = order {
                state.sort_col = sort;
                state.sort_desc = descending;
                state.sort_rows();
            }
            let (cursor, selected, message) = position.restore(state.summary.rows.iter().map(group_kind));
            state.cursor = cursor;
            state.selected_rows = selected;
            state.status_msg = message;
            app.mode = Mode::GroupModal(state);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        cli::{format_cli_command, parse_args},
        ops::run_pipeline,
        table::{DataTable, LoadOptions},
    };
    use ex::execute_ex_command;

    fn table() -> DataTable {
        DataTable::from_reader(
            b"id\tgroup\tstatus\tscore\n01\tA\topen\t10\n02\tA\tdone\t20\n03\tA\topen\t30\n04\tB\topen\t50\n".as_slice(),
            false,LoadOptions::default()
        ).unwrap()
    }

    fn key(app: &mut App, code: KeyCode) {
        app.handle_key(KeyEvent::new(code, KeyModifiers::NONE));
    }

    fn keys(app: &mut App, input: &str) {
        for c in input.chars() {
            key(app, KeyCode::Char(c));
        }
    }

    fn report_keys(app: &App) -> &[usize] {
        let Mode::Analysis(panel) = &app.mode else {
            panic!("expected report, got {:?}: {:?}", app.mode, app.status_msg)
        };
        let Content::Report { report, .. } = &panel.content else {
            panic!("expected report")
        };
        &report.keys
    }

    #[test]
    fn duplicate_named_header_keeps_report_through_positional_rewrite() {
        for nested in [false, true] {
            let t = DataTable::from_reader(
                b"a\ta\tb\n1\t9\t2\n2\t1\t1\n".as_slice(), false, LoadOptions::default(),
            ).unwrap();
            let mut app = App::new(t, None, None);
            keys(&mut app, "lk");
            key(&mut app, KeyCode::Enter);
            key(&mut app, KeyCode::Enter);
            if nested { keys(&mut app, "l="); }
            execute_ex_command(&mut app, "cut 2,1,3").unwrap();
            if nested { keys(&mut app, "q"); }
            keys(&mut app, "q");
            assert!(matches!(&app.mode, Mode::SummaryModal(s) if s.summary.phys_col == 1));
            assert_eq!(app.cursor, (0, 0));
            assert_eq!(app.table_focus, TableFocus::Header);
            assert!(app.history.has_unsaved_export());
        }
    }

    #[test]
    fn header_summary_returns_to_the_physical_field_after_reordering() {
        for opener in [KeyCode::Enter, KeyCode::Char('K')] {
            let mut app = App::new(table(), None, None);
            app.viewport_rows = 1;
            keys(&mut app, "lk");
            key(&mut app, opener);
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.table_focus, TableFocus::Data);
            keys(&mut app, "j ");
            assert_eq!(app.scroll_offset.0, 1);
            execute_ex_command(&mut app, "cut group,id").unwrap();
            keys(&mut app, "q");
            let Mode::SummaryModal(s) = &app.mode else { panic!("missing refreshed summary") };
            assert_eq!(s.row_role_control.is_some(), opener == KeyCode::Enter);
            assert_eq!(s.summary.phys_col, 1);
            assert_eq!(app.view().col_order, [1, 0]);
            assert!(app.view().bookmarked_rows.contains(&1));
            assert_eq!(app.history.drilldown_depth(), 0);
            key(&mut app, KeyCode::Esc);
            assert_eq!(app.table_focus, TableFocus::Header);
            assert_eq!(app.cursor, (0, 0));
            assert_eq!(app.scroll_offset.0, 0);
            assert_eq!(app.history.current_cursor(), app.cursor);
            app.traverse_history(false);
            assert_eq!(app.history.drilldown_depth(), 1);
            app.traverse_history(true);
            assert_eq!(app.cursor, (0, 0));
        }
    }

    #[test]
    fn header_summary_restores_tab_behavior_only_after_its_own_drilldown() {
        for opener in [KeyCode::Enter, KeyCode::Char('K')] {
            let mut app = App::new(table(), None, None);
            keys(&mut app, "$k");
            key(&mut app, opener);
            key(&mut app, KeyCode::Enter);
            execute_ex_command(&mut app, "filter $score > 0").unwrap();
            keys(&mut app, "q");
            assert_eq!(app.mode, Mode::Normal);
            assert_eq!(app.table_focus, TableFocus::Data);
            assert_eq!(app.history.drilldown_depth(), 1);
            keys(&mut app, "q");
            assert_eq!(app.table_focus, TableFocus::Header);
            assert!(matches!(&app.mode, Mode::SummaryModal(s) if !s.show_histogram));
            key(&mut app, KeyCode::Tab);
            let Mode::SummaryModal(s) = &app.mode else { panic!("missing summary") };
            assert_eq!(s.show_histogram, opener == KeyCode::Char('K'));
            assert_eq!(s.row_role_control.is_some(), opener == KeyCode::Enter);
        }
    }

    #[test]
    fn header_summary_preserves_duplicate_occurrence_and_horizontal_view() {
        let mut app = App::new(table(), None, None);
        execute_ex_command(&mut app, "cut 1,2,2,3").unwrap();
        keys(&mut app, "llk");
        app.scroll_offset.1 = 1;
        app.rendered_col_start.set(1);
        keys(&mut app, "K");
        key(&mut app, KeyCode::Enter);
        keys(&mut app, "0");
        app.rendered_col_start.set(0);
        execute_ex_command(&mut app, "cut 4,2,3,1").unwrap();
        keys(&mut app, "q");
        let Mode::SummaryModal(s) = &app.mode else { panic!("missing refreshed summary") };
        assert!(s.summary.col_label.starts_with("$3 "), "{}", s.summary.col_label);
        assert_eq!(app.cursor, (0, 2));
        assert_eq!(app.scroll_offset, (0, 1));
        assert_eq!(app.rendered_col_start.get(), 1);
    }

    #[test]
    fn hidden_header_summary_never_focuses_an_unrelated_title() {
        let mut app = App::new(table(), None, None);
        keys(&mut app, "lk");
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Enter);
        execute_ex_command(&mut app, "cut id,status").unwrap();
        keys(&mut app, "q");
        let Mode::SummaryModal(s) = &app.mode else { panic!("missing refreshed summary") };
        assert_eq!(s.summary.phys_col, 1);
        assert!(s.status_msg.as_deref().unwrap().contains("hidden"));
        assert!(s.row_role_control.is_none());
        key(&mut app, KeyCode::Esc);
        assert_eq!(app.table_focus, TableFocus::Data);
        assert_eq!(app.view().col_order, [0, 2]);
    }

    #[test]
    fn native_and_renamed_headers_return_without_role_controls() {
        let vcf = DataTable::from_reader_with_format(
            include_bytes!("../../examples/synthetic-variants.example.vcf").as_slice(),
            false, LoadOptions::default(), crate::table::BioFormat::Vcf,
        ).unwrap();
        let mut renamed = App::new(table(), None, None);
        renamed.commit_header_rename(1, "category".into()).unwrap();
        keys(&mut renamed, "l");
        for mut app in [renamed, App::new(vcf, None, None)] {
            let column = app.current_phys_col().unwrap();
            keys(&mut app, "k");
            key(&mut app, KeyCode::Enter);
            key(&mut app, KeyCode::Enter);
            keys(&mut app, "j q");
            assert!(matches!(&app.mode, Mode::SummaryModal(s) if s.row_role_control.is_none()));
            key(&mut app, KeyCode::Esc);
            assert_eq!(app.table_focus, TableFocus::Header);
            assert_eq!(app.cursor.0, 0);
            assert_eq!(app.current_phys_col(), Some(column));
        }
    }

    #[test]
    fn report_return_follows_group_and_metric_when_deleted_row_reorders_both_axes() {
        for command in ["group group,status", "crosstab group status score:mean score:max"] {
            let mut app = App::new(table(), None, None);
            execute_ex_command(&mut app, command).unwrap();
            if command.starts_with("crosstab") {
                keys(&mut app, "l"); // open:max
            }
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.view().row_indices.as_ref(), &[0, 2]);
            keys(&mut app, "ddq");
            let Mode::Analysis(panel) = &app.mode else { panic!("missing refreshed report") };
            if command.starts_with("crosstab") {
                assert_eq!(panel.col, 4, "done now precedes open");
            } else {
                assert_eq!(panel.row, 1, "A/done now precedes A/open");
            }
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.view().row_indices.as_ref(), &[2]);
        }
    }

    #[test]
    fn report_return_preserves_single_column_sort_and_exact_category() {
        for command in ["stat status", "group status score:mean"] {
            let mut app = App::new(table(), None, None);
            execute_ex_command(&mut app, command).unwrap();
            keys(&mut app, "sj"); // alphabetical order, open
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.view().row_indices.as_ref(), &[0, 2, 3]);
            keys(&mut app, "ddq");
            match &app.mode {
                Mode::SummaryModal(s) => assert!(s.freq_sort_by_label && s.cursor == 1),
                Mode::GroupModal(g) => {
                    assert_eq!(g.sort_col, GroupSortCol::Group);
                    assert_eq!(g.cursor, 1);
                    assert_eq!(g.summary.rows[1].aggs, [Some(40.0)]);
                }
                _ => panic!("expected refreshed summary"),
            }
            key(&mut app, KeyCode::Enter);
            assert_eq!(app.view().row_indices.as_ref(), &[2, 3]);
        }
    }

    #[test]
    fn report_return_warns_if_key_disappears_and_skips_explicit_filters() {
        for command in ["stat status", "group status", "group group,status"] {
            let mut app = App::new(table(), None, None);
            execute_ex_command(&mut app, command).unwrap();
            key(&mut app, KeyCode::Enter);
            let count = app.view().row_indices.len();
            keys(&mut app, &format!("{count}ddq"));
            let warning = match &app.mode {
                Mode::SummaryModal(s) => &s.status_msg,
                Mode::GroupModal(g) => &g.status_msg,
                Mode::Analysis(p) => &p.error,
                _ => panic!("missing refreshed report"),
            };
            assert!(warning.as_ref().is_some_and(|s| s.contains("no longer listed")));
        }
        for command in ["stat status", "group status"] {
            for filter in ["=q", "!q"] {
                let mut app = App::new(table(), None, None);
                execute_ex_command(&mut app, command).unwrap();
                keys(&mut app, filter);
                assert!(matches!(app.mode, Mode::Normal));
                assert_eq!(app.view().row_indices.len(), 4);
            }
        }
    }

    #[test]
    fn removing_outer_drilldown_in_filter_editor_does_not_reopen_its_report() {
        let mut app = App::new(table(), None, None);
        keys(&mut app, " gm");
        for command in ["crosstab group status", "crosstab id status"] {
            execute_ex_command(&mut app, command).unwrap();
            key(&mut app, KeyCode::Enter);
        }
        assert_eq!(app.history.drilldown_depth(), 2);
        keys(&mut app, "Fkdd");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.history.drilldown_depth(), 1);
        keys(&mut app, "q");
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.history.drilldown_depth(), 0);
        assert!(app.view().marked_parent.is_some());
    }

    #[test]
    fn marked_drilldown_returns_to_this_visit_after_edit_and_cache_eviction() {
        let mut app = App::new(table(), None, None);
        execute_ex_command(&mut app, "crosstab group status").unwrap();
        key(&mut app, KeyCode::Enter);
        keys(&mut app, " j ");
        for edits in [0, 18] {
            keys(&mut app, "gm");
            assert!(app.view().marked_parent.is_some());
            execute_ex_command(&mut app, "crosstab id status").unwrap();
            key(&mut app, KeyCode::Enter);
            app.cursor = (0, 0);
            keys(&mut app, "=");
            assert_eq!(app.history.drilldown_depth(), 2);
            for n in 0..edits {
                app.cursor = (0, 3);
                app.paste_input(&(100 + n).to_string());
            }
            keys(&mut app, "q");
            assert_eq!(app.history.drilldown_depth(), 1);
            keys(&mut app, "q");
            assert_eq!(report_keys(&app), &[0]);
            assert!(app.view().marked_parent.is_some());
            keys(&mut app, "qq");
            assert!(app.view().marked_parent.is_none());
        }
        assert_eq!(app.table.cell(0, 3), "117");
        keys(&mut app, "q");
        assert_eq!(report_keys(&app), &[1]);
    }

    #[test]
    fn evicted_marked_parent_cannot_reopen_a_different_report() {
        let mut app = App::new(table(), None, None);
        execute_ex_command(&mut app, "crosstab group status").unwrap();
        key(&mut app, KeyCode::Enter);
        keys(&mut app, " gm");
        execute_ex_command(&mut app, "crosstab id status").unwrap();
        key(&mut app, KeyCode::Enter);
        app.cursor = (0, 0);
        keys(&mut app, "=");
        assert_eq!(app.history.drilldown_depth(), 2);
        for n in 0..205 {
            app.cursor = (0, 3);
            app.paste_input(&(100 + n).to_string());
        }
        // Fork after eviction. Only the marked rows themselves are reliable
        // once the intervening report frame has dropped out of the stack.
        keys(&mut app, "uqq");
        assert!(matches!(app.mode, Mode::Normal));
        assert!(app.view().marked_parent.is_some());
        assert_eq!(app.history.drilldown_depth(), 0);
        assert_eq!(app.table.cell(0, 3), "303");
        keys(&mut app, "qq");
        assert_eq!(report_keys(&app), &[1]);
    }

    #[test]
    fn marked_addcol_requires_explicit_expansion_preserves_parent_and_fails_atomically() {
        let mut app = App::new(table(), None, None);
        assert!(execute_ex_command(&mut app, "addcol! dbl = $score * 2").is_err());
        execute_ex_command(&mut app, "filter $group == \"A\"").unwrap();
        keys(&mut app, " gm");
        let before = app.view().clone();
        let error = execute_ex_command(&mut app, "addcol dbl = $score * 2").unwrap_err();
        assert!(error.contains("1 additional") && error.contains(":addcol!"), "{error}");
        let error = execute_ex_command(&mut app, "addcol! dbl = 1 / ($score - 50)").unwrap_err();
        assert!(error.contains("Parent record 4"), "{error}");
        assert!(execute_ex_command(&mut app, "addcol! score = 1").is_err());
        assert_eq!(*app.view(), before);
        assert_eq!(app.table.num_cols(), 4);
        execute_ex_command(&mut app, "addcol! dbl = $score * 2").unwrap();
        keys(&mut app, "u");
        assert_eq!(app.table.num_cols(), 4);
        assert_eq!(*app.view(), before);
        execute_ex_command(&mut app, "addcol! dbl = $score * 2").unwrap();
        keys(&mut app, "q");
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1, 2]);
        execute_ex_command(&mut app, "clear").unwrap();
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1, 2, 3]);
        assert_eq!(app.table.cell(3, 4), "100");
        assert!(execute_ex_command(&mut app, "cli").unwrap_err().contains("marked rows"));
    }

    #[test]
    fn marked_addcol_guards_only_dynamic_parent_references() {
        for command in ["filter $NF >= 10", "filter $0 ~ /A/", "sort $NF:nr"] {
            let mut app = App::new(table(), None, None);
            execute_ex_command(&mut app, command).unwrap();
            keys(&mut app, " gm");
            let error = execute_ex_command(&mut app, "addcol! label = 1").unwrap_err();
            assert!(error.contains("fixed column"), "{command}: {error}");
            assert_eq!(app.table.num_cols(), 4);
        }
        let mut app = App::new(table(), None, None);
        execute_ex_command(&mut app, "filter $id != \"$NF\" && $4 >= 10").unwrap();
        keys(&mut app, " gm");
        execute_ex_command(&mut app, "addcol label = 1").unwrap();
        keys(&mut app, "q");
        assert_eq!(app.view().row_indices.len(), 4);
    }

    #[test]
    fn marked_addcol_computes_inserted_rows_and_keeps_drilldown_origin() {
        let mut app = App::new(table(), None, None);
        execute_ex_command(&mut app, "crosstab group status").unwrap();
        key(&mut app, KeyCode::Enter);
        keys(&mut app, " gm");
        app.cursor = (0, 0);
        keys(&mut app, "o05");
        key(&mut app, KeyCode::Tab);
        keys(&mut app, "A");
        key(&mut app, KeyCode::Tab);
        keys(&mut app, "open");
        key(&mut app, KeyCode::Tab);
        keys(&mut app, "40");
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.table.num_rows(), 5);
        execute_ex_command(&mut app, "addcol! dbl = $score * 2").unwrap();
        keys(&mut app, "q");
        assert_eq!(app.view().row_indices.len(), 3);
        assert_eq!(app.table.cell(1, 4), "80");
        keys(&mut app, "q");
        assert_eq!(report_keys(&app), &[1]);
    }

    #[test]
    fn summary_refresh_rechecks_metric_precision_and_column_identity() {
        for (edit, expected) in [
            ("9007199254740993", "integer too large"),
            ("10\textra", "Summary columns changed"),
        ] {
            let mut app = App::new(table(), None, None);
            execute_ex_command(&mut app, "crosstab group status score:min").unwrap();
            key(&mut app, KeyCode::Enter);
            app.cursor = (0, 3);
            app.paste_input(edit);
            keys(&mut app, "q");
            assert!(matches!(app.mode, Mode::Normal));
            assert!(app.status_msg.as_deref().unwrap().contains(expected), "{:?}", app.status_msg);
            keys(&mut app, "uuq");
            assert_eq!(report_keys(&app), &[1]);
        }
    }

    #[test]
    fn row_paste_requires_the_same_calculated_snapshot_and_survives_row_inserts() {
        let mut app = App::new(table(), None, None);
        execute_ex_command(&mut app, "addcol level = 10").unwrap();
        keys(&mut app, "yyu");
        execute_ex_command(&mut app, "addcol level = 20").unwrap();
        keys(&mut app, "p");
        assert_eq!(app.table.num_rows(), 4);
        assert!(app.status_msg.as_deref().unwrap().contains("original or unpacked"));
        execute_ex_command(&mut app, "cut -status").unwrap();
        keys(&mut app, "yy");
        execute_ex_command(&mut app, "cut level,score,id,group").unwrap();
        keys(&mut app, "pp");
        assert_eq!(app.table.num_rows(), 6);
        for row in [1, 2] {
            assert_eq!(app.table.cell(row, 2), "open");
            assert_eq!(app.table.cell(row, 4), "20");
        }
    }

    #[test]
    fn headerless_reports_keep_metric_labels_and_recreated_columns_stay_read_only() {
        let table = DataTable::from_reader(
            b"A\topen\t10\nA\tdone\t20\n".as_slice(),
            false,
            LoadOptions { has_header: false, ..Default::default() },
        ).unwrap();
        let mut app = App::new(table, None, None);
        execute_ex_command(&mut app, "crosstab $1 $2 $3:sum").unwrap();
        key(&mut app, KeyCode::Enter);
        app.cursor = (0, 2);
        app.paste_input("12");
        keys(&mut app, "q");
        let Mode::Analysis(panel) = &app.mode else { panic!("expected report") };
        let Content::Report { report, .. } = &panel.content else { panic!("expected report") };
        assert_eq!(report.headers[1], "open:$3:sum");
        assert_eq!(report.rows[0][1], "12");
        keys(&mut app, "q");
        execute_ex_command(&mut app, "addcol level = $3 + 1").unwrap();
        keys(&mut app, "yyu");
        execute_ex_command(&mut app, "addcol level = $3 + 2").unwrap();
        keys(&mut app, "p");
        assert_eq!(app.table.num_rows(), 2);
        assert_eq!(app.table.cell(0, 3), "14");
        assert!(app.status_msg.as_deref().unwrap().contains("original or unpacked"));
    }

    #[test]
    fn analysis_ordered_pipeline_computes_without_overwriting_hidden_columns() {
        let args = parse_args(
            [
                "vitab",
                "--filter",
                "$score >= 20",
                "--dedup",
                "group,status",
                "--addcol",
                "grade = if($score >= 50, \"top\", concat(upper($status),\"!\"))",
                "--addcol=rate = round($score / 100, 2)",
                "--sort",
                "score:nr",
            ]
            .map(str::to_owned),
        )
        .unwrap();
        let (result, view, _) = run_pipeline(table(), &args.ops).unwrap();
        assert_eq!(view.row_indices.as_ref(), &[3, 2, 1]);
        assert_eq!(result.cell(3, 4), "top");
        assert_eq!(result.cell(2, 4), "OPEN!");
        assert_eq!(result.cell(1, 5), "0.20");
        let mut app = App::new(table(), None, None);
        execute_ex_command(&mut app, "cut -score").unwrap();
        let before = app.view().clone();
        assert!(execute_ex_command(&mut app, "addcol score = 1").is_err());
        assert!(execute_ex_command(&mut app, "addcol bad = 1 / ($score - 30)").is_err());
        assert_eq!(*app.view(), before);
        assert_eq!(app.table.num_cols(), 4);
    }

    #[test]
    fn unchanged_dedup_does_not_replay_a_previous_delete() {
        let mut app = App::new(table(), None, None);
        keys(&mut app, "dd");
        let before = app.view().row_indices.clone();
        execute_ex_command(&mut app, "dedup id").unwrap();
        assert_eq!(app.status_msg.as_deref(), Some("No duplicate keys"));
        keys(&mut app, ".");
        assert_eq!(app.view().row_indices, before);
    }

    #[test]
    fn analysis_dedup_replays_order_and_undo_restores_original() {
        let mut app = App::new(table(), None, None);
        execute_ex_command(&mut app, "sort score:nr").unwrap();
        execute_ex_command(&mut app, "dedup group,status").unwrap();
        assert_eq!(app.view().row_indices.as_ref(), &[3, 2, 1]);
        let cmd = format_cli_command(Some("input.tsv"), &app.table, app.view());
        assert!(cmd.contains("--dedup group,status"), "{cmd}");
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.view().row_indices.as_ref(), &[3, 2, 1, 0]);
    }

    #[test]
    fn analysis_mutation_preview_respects_selection_and_is_atomic() {
        let mut app = App::new(table(), None, None);
        app.cursor = (0, 3);
        for c in "vjm".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        for c in "value() + 5".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        key(&mut app, KeyCode::Enter);
        assert!(matches!(app.mode, Mode::Analysis(_)), "{:?}", app.mode);
        assert_eq!(app.table.cell(0, 3), "10");
        key(&mut app, KeyCode::Esc);
        assert!(!app.history.can_undo());
        execute_ex_command(&mut app, "1,2mutate score = value() + 5").unwrap();
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.table.cell(0, 3), "15");
        assert_eq!(app.table.cell(1, 3), "25");
        assert_eq!(app.table.cell(2, 3), "30");
        key(&mut app, KeyCode::Char('u'));
        assert_eq!(app.table.cell(1, 3), "20");
        assert!(execute_ex_command(&mut app, "mutate score = 1 / ($score - 30)").is_err());
        assert_eq!(app.table.cell(0, 3), "10");
    }

    #[test]
    fn replay_rejects_snapshots_after_restoring_inputs_or_leaving_marked_rows() {
        let mut app = App::new(table(), None, None);
        app.paste_input("edited");
        execute_ex_command(&mut app, "addcol copy = $id").unwrap();
        app.cursor = (0, 0);
        app.paste_input("01");
        assert!(!app.table.has_cell_edits());
        assert_eq!(app.table.cell(0, 4), "edited");
        assert!(execute_ex_command(&mut app, "cli").unwrap_err().contains("edited values"));

        let mut app = App::new(table(), None, None);
        for c in " gm".chars() {
            key(&mut app, KeyCode::Char(c));
        }
        execute_ex_command(&mut app, "addcol copy = $id").unwrap();
        key(&mut app, KeyCode::Char('q'));
        assert!(app.view().marked_parent.is_none());
        assert!(execute_ex_command(&mut app, "cli").unwrap_err().contains("marked rows"));
    }

    #[test]
    fn group_distinguishes_braced_keys_from_implicit_aggregations() {
        let table = DataTable::from_reader(
            b"a:b\tstatus\tscore\nA\topen\t10\nA\topen\t20\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let mut app = App::new(table, None, None);
        execute_ex_command(&mut app, "group ${a:b},status score:mean").unwrap();
        let Mode::Analysis(panel) = &app.mode else {
            panic!("missing grouped report")
        };
        let Content::Report { report, .. } = &panel.content else {
            panic!("expected report")
        };
        assert_eq!(report.rows[0], ["A", "open", "2", "15"]);
        key(&mut app, KeyCode::Esc);
        execute_ex_command(&mut app, "group score:max,score:min").unwrap();
        assert!(matches!(app.mode, Mode::GroupModal(_)));
    }

    #[test]
    fn analysis_crosstab_drills_to_both_keys_then_returns_to_refreshed_report() {
        let mut app = App::new(table(), None, None);
        execute_ex_command(&mut app, "crosstab group status").unwrap();
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.view().row_indices.as_ref(), &[0, 2]);
        execute_ex_command(&mut app, "mutate status = \"done\"").unwrap();
        key(&mut app, KeyCode::Enter);
        key(&mut app, KeyCode::Char('q'));
        let Mode::Analysis(panel) = &app.mode else {
            panic!("missing refreshed report")
        };
        let Content::Report { report, .. } = &panel.content else {
            panic!("missing report")
        };
        assert_eq!(report.rows[0], ["A", "3", "0"]);
        key(&mut app, KeyCode::Char('q'));
        assert_eq!(app.view().row_indices.len(), 4);
        execute_ex_command(&mut app, "group group,status score:mean").unwrap();
        key(&mut app, KeyCode::Enter);
        assert_eq!(app.view().row_indices.as_ref(), &[0, 1, 2]);
    }

    #[test]
    fn adversarial_calculation_mutate_and_gm_drilldown_regressions() {
        // 1. Anchored regexes & comma/paren inside if(...) predicate.
        let mut app = App::new(table(), None, None);
        execute_ex_command(&mut app, "addcol hit = if($status ~ /^open$/, \"yes\", \"no\")")
            .unwrap();
        assert_eq!(app.table.cell(0, 4), "yes");
        assert_eq!(app.table.cell(1, 4), "no");
        execute_ex_command(&mut app, "addcol q = if($id ~ /0{1,2}/, \"m\", \"n\")").unwrap();
        assert_eq!(app.table.cell(0, 5), "m");

        // 2. Nested replace() bounded against exponential OOM.
        let bomb = "addcol oom = replace(replace(replace(replace(replace(replace(replace(replace(\"a\",\"a\",\"aaaaaaaaaa\"),\"a\",\"aaaaaaaaaa\"),\"a\",\"aaaaaaaaaa\"),\"a\",\"aaaaaaaaaa\"),\"a\",\"aaaaaaaaaa\"),\"a\",\"aaaaaaaaaa\"),\"a\",\"aaaaaaaaaa\"),\"a\",\"aaaaaaaaaa\")";
        assert!(execute_ex_command(&mut app, bomb).is_err());

        // 3. :addcol requires '='.
        assert!(execute_ex_command(&mut app, "addcol upper($status)").is_err());

        // 4. Signed zero normalization & consistent round-half-away-from-zero + precision.
        let nums = DataTable::from_reader(
            b"x\n-0.1\n0.1\n2.5\n1000000000000000.25\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let mut num_app = App::new(nums, None, None);
        execute_ex_command(&mut num_app, "addcol r0 = round($x)").unwrap();
        execute_ex_command(&mut num_app, "addcol r1 = round($x, 1)").unwrap();
        execute_ex_command(&mut num_app, "addcol r2 = round($x, 0)").unwrap();
        assert_eq!(num_app.table.cell(0, 1), "0");
        assert_eq!(num_app.table.cell(1, 1), "0");
        assert_eq!(num_app.table.cell(2, 1), "3");
        assert_eq!(num_app.table.cell(2, 3), "3");
        assert_eq!(num_app.table.cell(3, 2), "1000000000000000.3");

        // 5. :mutate with '=' literal in selection and columns with '(' or spaces.
        let special = DataTable::from_reader(
            b"Length (bp)\tGene Name\tflag\n10\tTP53\t-\n20\tBRCA1\t-\n".as_slice(),
            false,
            LoadOptions::default(),
        )
        .unwrap();
        let mut sp = App::new(special, None, None);
        execute_ex_command(&mut sp, "mutate ${Length (bp)} = value() * 2").unwrap();
        key(&mut sp, KeyCode::Enter);
        assert_eq!(sp.table.cell(0, 0), "20");
        execute_ex_command(&mut sp, "mutate Gene Name = lower(value())").unwrap();
        key(&mut sp, KeyCode::Enter);
        assert_eq!(sp.table.cell(0, 1), "tp53");
        sp.cursor = (0, 2);
        key(&mut sp, KeyCode::Char('v'));
        key(&mut sp, KeyCode::Char('j'));
        execute_ex_command(&mut sp, "'<,'>mutate \"tag=pass\"").unwrap();
        key(&mut sp, KeyCode::Enter);
        assert_eq!(sp.table.cell(0, 2), "tag=pass");
        assert_eq!(sp.table.cell(1, 2), "tag=pass");

        // 6. :addcol inside gm evaluates parent visible rows and stays visible on q.
        let mut gm_app = App::new(table(), None, None);
        key(&mut gm_app, KeyCode::Char(' ')); // bookmark row 0
        key(&mut gm_app, KeyCode::Char('g'));
        key(&mut gm_app, KeyCode::Char('m'));
        execute_ex_command(&mut gm_app, "addcol dbl = $score * 2").unwrap();
        key(&mut gm_app, KeyCode::Char('q'));
        assert_eq!(gm_app.view().col_order.len(), 5);
        assert_eq!(gm_app.table.cell(0, 4), "20");
        assert_eq!(gm_app.table.cell(1, 4), "40");
        assert_eq!(gm_app.table.cell(3, 4), "100");

        // 7. gm inside :crosstab drill-down exits cleanly without infinite loop and returns to report.
        let mut drill = App::new(table(), None, None);
        execute_ex_command(&mut drill, "crosstab group status").unwrap();
        key(&mut drill, KeyCode::Enter); // drills into A/open (rows 0, 2)
        key(&mut drill, KeyCode::Char(' '));
        key(&mut drill, KeyCode::Char('j'));
        key(&mut drill, KeyCode::Char(' '));
        key(&mut drill, KeyCode::Char('g'));
        key(&mut drill, KeyCode::Char('m'));
        assert!(drill.view().marked_parent.is_some());
        key(&mut drill, KeyCode::Char('q')); // leave gm -> back to drilldown
        assert!(drill.view().marked_parent.is_none());
        key(&mut drill, KeyCode::Char('q')); // pop drilldown -> returns to refreshed crosstab!
        assert!(matches!(drill.mode, Mode::Analysis(_)));
    }
}
