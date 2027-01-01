//! Top query/inspector bar, bottom breadcrumb status bar, Ex command prompt, search popup,
//! and Ex command palette drawer.

use ratatui::Frame;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph};
use unicode_width::UnicodeWidthStr;

use crate::tui::ex;
use crate::tui::filter_cut_view::horizontal_cursor_window;
use crate::tui::modals::{CutModalMode, FilterEditMode};
use crate::tui::theme::Theme;
use crate::tui::widgets::{pad_to_width, sanitize_single_line, truncate_to_width};
use crate::tui::{App, Mode, SearchScope, TableFocus, resolve_col_ref_to_phys};

// ---------------------------------------------------------------------------
// Cell Inspector Bar, Breadcrumb Status Line & Prompt/Message Line
// ---------------------------------------------------------------------------

fn format_prefix_op_for_trail(op: &crate::ops::PipelineOp) -> Option<String> {
    use crate::ops::PipelineOp;

    match op {
        PipelineOp::Filter(expr) => Some(expr.clone()),
        PipelineOp::Analysis(kind, args) => Some(format!("{}({args})", kind.name())),
        PipelineOp::Unpack { col, keys, keep, sep } => {
            let spec = crate::ops::format_unpack_arg(col.as_ref(), keys.as_deref(), *keep);
            Some(match sep {
                Some((pair, kv)) => format!("unpack(-s {} {spec})", crate::kv::format_sep_pair(*pair, *kv)),
                None => format!("unpack({spec})"),
            })
        }
        PipelineOp::Clean => Some("clean".into()),
        PipelineOp::Head(n) => Some(format!("head({n})")),
        PipelineOp::Tail(n) => Some(format!("tail({n})")),
        PipelineOp::Cut(_) | PipelineOp::Sort(_) | PipelineOp::Transpose => None,
    }
}

fn collect_active_trail_steps(app: &App) -> Vec<String> {
    let view = app.view();
    let mut steps = Vec::new();
    for op in &view.cli_prefix_ops {
        if let Some(label) = format_prefix_op_for_trail(op) {
            steps.push(format!("[fixed] {}", sanitize_single_line(&label)));
        }
    }
    for rule in &view.filter_rules {
        if rule.enabled && !rule.expr.trim().is_empty() {
            steps.push(sanitize_single_line(&rule.expr).into_owned());
        }
    }
    steps
}

/// Returns `true` when the dedicated Query Bar (Line -3) should be visible
/// (active filter/drilldown steps and/or active search highlight).
pub(crate) fn has_query_bar(app: &App) -> bool {
    !collect_active_trail_steps(app).is_empty()
        || app
            .last_search
            .as_ref()
            .is_some_and(|ls| ls.highlight_active)
}

/// Returns the number of vertical chrome rows (1 header + 2 or 3 bottom bars) for a terminal
/// of height `term_h`. On tiny 4-row terminals, the Query Bar is suppressed so 1 data row remains.
pub(crate) fn chrome_rows_for_height(app: &App, term_h: u16) -> u16 {
    let base = if has_query_bar(app) && term_h >= 5 {
        4
    } else {
        3
    };
    let banner = u16::from(app.has_visible_meta_banner_for_height(term_h));
    base + banner
}

pub(crate) fn draw_query_bar(frame: &mut Frame, area: Rect, app: &App, theme: Theme) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let trail_steps = collect_active_trail_steps(app);
    let active_search = app.last_search.as_ref().filter(|ls| ls.highlight_active);
    let avail = area.width as usize;

    // Build optional right-side Search segment strictly bounded to `max_search_w` so long filter
    // trails never push Search off-screen on narrow terminals.
    let search_spans: Option<(Vec<Span<'static>>, usize)> = active_search.map(|ls| {
        let scope_lbl = match ls.scope {
            SearchScope::AllVisibleCols => "all".to_string(),
            SearchScope::WholeRow => "row".to_string(),
            SearchScope::CurrentCol => {
                if app.search_target_unavailable(ls) {
                    "unavailable".to_string()
                } else if let Some(hidden) = app.hidden_search_col_name(ls) {
                    format!("${} hidden", truncate_to_width(&sanitize_single_line(&hidden), 10))
                } else if let Some(phys) = ls.phys_col
                    && let Some(name) = app.table.col_name(phys).filter(|s| !s.is_empty())
                {
                    format!("${}", truncate_to_width(&sanitize_single_line(name), 12))
                } else {
                    "col".to_string()
                }
            }
        };
        let raw_q = sanitize_single_line(&ls.query);
        let max_search_w = if trail_steps.is_empty() {
            avail.saturating_sub(1)
        } else {
            (avail / 2).clamp(10, 32).min(avail.saturating_sub(1))
        };
        let mut scope_part = format!(" ({scope_lbl})");
        if let Some(position) = app.current_search_position() {
            let rank = format!(" [{}/{}]", position.rank, position.total);
            let query_width = UnicodeWidthStr::width(raw_q.as_ref()).max(3);
            if max_search_w >= "Search /".len() + scope_part.len() + rank.len() + query_width {
                scope_part.push_str(&rank);
            }
        }
        let full_fixed_w = "Search /".len() + scope_part.len();
        if max_search_w >= full_fixed_w + 3 {
            let q_budget = max_search_w - full_fixed_w;
            let short_q = truncate_to_width(&raw_q, q_budget);
            let q_part = format!("/{short_q}");
            let total_w = "Search ".len()
                + UnicodeWidthStr::width(q_part.as_str())
                + UnicodeWidthStr::width(scope_part.as_str());
            let spans = vec![
                Span::styled(
                    "Search ".to_string(),
                    Style::default()
                        .fg(theme.accent_yellow)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    q_part,
                    Style::default()
                        .fg(theme.fg_primary)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(scope_part, Style::default().fg(theme.fg_muted)),
            ];
            (spans, total_w)
        } else {
            // Very narrow width: compact `/<q>` strictly within `max_search_w`.
            let q_budget = max_search_w.saturating_sub(1);
            let short_q = truncate_to_width(&raw_q, q_budget);
            let q_part = format!("/{short_q}");
            let total_w = UnicodeWidthStr::width(q_part.as_str());
            let spans = vec![Span::styled(
                q_part,
                Style::default()
                    .fg(theme.accent_yellow)
                    .add_modifier(Modifier::BOLD),
            )];
            (spans, total_w)
        }
    });

    let mut spans: Vec<Span<'static>> = Vec::new();

    if !trail_steps.is_empty() {
        let total = trail_steps.len();
        let prefix = format!(" Filter [{total}]: ");
        let prefix_w = UnicodeWidthStr::width(prefix.as_str());
        let sep_and_search_w = search_spans.as_ref().map_or(0, |(_, sw)| 5 + *sw); // "  │  " (5) + search
        let filter_avail = avail.saturating_sub(sep_and_search_w);

        if filter_avail < prefix_w {
            // Ultra-narrow: emit compact ` F[N]` within `filter_avail` so Search stays completely unclipped.
            let compact = truncate_to_width(&format!(" F[{total}]"), filter_avail);
            if !compact.is_empty() {
                spans.push(Span::styled(
                    compact,
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ));
            }
        } else {
            let budget = filter_avail - prefix_w;
            // Tail-priority breadcrumb window: keep as many latest steps as fit within `budget`.
            let mut selected: Vec<(usize, String)> = Vec::new();
            let mut used = 0usize;
            for (idx, step) in trail_steps.iter().enumerate().rev() {
                let num_label = format!("[{}] ", idx + 1);
                let sep_w = if selected.is_empty() { 0 } else { 3 }; // " › "
                let item_w = UnicodeWidthStr::width(num_label.as_str())
                    + UnicodeWidthStr::width(step.as_str());
                let ellipsis_w = if idx > 0 {
                    UnicodeWidthStr::width(format!("…({idx}) › ").as_str())
                } else {
                    0
                };
                if !selected.is_empty() && used + sep_w + item_w + ellipsis_w > budget {
                    break;
                }
                used += sep_w + item_w;
                selected.push((idx + 1, step.clone()));
            }
            selected.reverse();

            let omitted_count = selected.first().map_or(0, |(num, _)| num.saturating_sub(1));
            let omitted_label = if omitted_count > 0 {
                format!("…({omitted_count}) › ")
            } else {
                String::new()
            };
            let omitted_w = UnicodeWidthStr::width(omitted_label.as_str());

            let latest_num_w = selected
                .last()
                .map_or(0, |(num, _)| UnicodeWidthStr::width(format!("[{num}] ").as_str()));

            // If even the single latest step label doesn't fit cleanly in `budget`, emit compact prefix only.
            if selected.len() == 1 && budget < latest_num_w + 1 {
                let compact_prefix = format!(" Filter [{total}]");
                spans.push(Span::styled(
                    truncate_to_width(&compact_prefix, filter_avail),
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ));
            } else {
                spans.push(Span::styled(
                    prefix,
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ));
                let show_omitted = omitted_count > 0 && omitted_w + latest_num_w < budget;
                let eff_omitted_w = if show_omitted { omitted_w } else { 0 };
                if show_omitted {
                    spans.push(Span::styled(
                        omitted_label,
                        Style::default().fg(theme.fg_muted),
                    ));
                }
                let last_pos = selected.len().saturating_sub(1);
                for (pos, (num, step)) in selected.into_iter().enumerate() {
                    if pos > 0 {
                        spans.push(Span::styled(" › ", Style::default().fg(theme.fg_muted)));
                    }
                    let is_latest = pos == last_pos;
                    let num_label = format!("[{num}] ");
                    let num_w = UnicodeWidthStr::width(num_label.as_str());
                    spans.push(Span::styled(
                        num_label,
                        Style::default()
                            .fg(if is_latest {
                                theme.accent_yellow
                            } else {
                                theme.accent_cyan
                            })
                            .add_modifier(Modifier::BOLD),
                    ));
                    let text = if pos == 0 && last_pos == 0 && used + eff_omitted_w > budget {
                        truncate_to_width(&step, budget.saturating_sub(eff_omitted_w + num_w))
                    } else {
                        step
                    };
                    spans.push(Span::styled(
                        text,
                        Style::default().fg(if is_latest {
                            theme.fg_primary
                        } else {
                            theme.fg_secondary
                        }),
                    ));
                }
            }
        }
        if let Some((s_spans, sw)) = search_spans {
            if !spans.is_empty() {
                spans.push(Span::styled("  │  ", Style::default().fg(theme.fg_muted)));
            } else if avail > sw {
                spans.push(Span::raw(" "));
            }
            spans.extend(s_spans);
        }
    } else if let Some((s_spans, _)) = search_spans {
        spans.push(Span::raw(" "));
        spans.extend(s_spans);
    }

    frame.render_widget(
        Paragraph::new(Line::from(spans)).style(Style::default().bg(theme.bg_bar)),
        area,
    );
}

pub(super) fn source_label(app: &App) -> std::borrow::Cow<'_, str> {
    let root_label = app
        .source_path
        .as_deref()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .or(app.source_label.as_deref())
        .unwrap_or("stdin");

    let member_label = app.member.as_ref().map(|member| format!("{root_label}!/{}", member.name));
    member_label.map_or(std::borrow::Cow::Borrowed(root_label), std::borrow::Cow::Owned)
}

pub(crate) fn draw_status_line(frame: &mut Frame, area: Rect, app: &App, theme: Theme) {
    if matches!(app.mode, Mode::Search(_)) && let Some(message) = app.status_msg.as_deref() {
        frame.render_widget(
            Paragraph::new(sanitize_single_line(message)).style(Style::default().fg(theme.accent_yellow)),
            area,
        );
        return;
    }
    let (mode_label, mode_color) = match &app.mode {
        Mode::Normal => match app.table_focus {
            TableFocus::Data => ("NORMAL", theme.accent_green),
            TableFocus::Header => ("COL HEADER", theme.accent_cyan),
            TableFocus::MetaBanner => ("FILE META", theme.accent_cyan),
        },
        Mode::VisualBlock { .. } => (
            "V-BLOCK",
            if theme.light {
                theme.accent_magenta
            } else {
                Color::Magenta
            },
        ),
        Mode::VisualLine { .. } => (
            "V-LINE",
            if theme.light {
                theme.accent_magenta
            } else {
                Color::Magenta
            },
        ),
        Mode::VisualCol { .. } => (
            "VISUAL COL",
            if theme.light {
                theme.accent_magenta
            } else {
                Color::Magenta
            },
        ),
        Mode::Search(_) => ("SEARCH", theme.accent_yellow),
        Mode::Command(cmd) if cmd.history_search => ("HISTORY", theme.accent_yellow),
        Mode::Command(_) => ("COMMAND", theme.accent_blue),
        Mode::Substitute(_) => ("REPLACE", theme.accent_yellow),
        Mode::ConfirmBed(_) => ("OVERWRITE", theme.accent_yellow),
        Mode::CellEdit(draft) if draft.inserting() => ("NEW ROW", theme.accent_yellow),
        Mode::CellEdit(_) => ("CELL EDIT", theme.accent_yellow),
        Mode::HeaderEdit(_) => ("HEADER EDIT", theme.accent_yellow),
        Mode::RowDetail(_) => ("DETAIL", theme.accent_cyan),
        Mode::RowCompare(_) => ("COMPARE", theme.accent_cyan),
        Mode::MetaDetail(_) => ("HEADER", theme.accent_cyan),
        Mode::FilterModal(_) => ("FILTER", theme.accent_yellow),
        Mode::RestoreColumns(_) => ("RESTORE COLS", theme.accent_cyan),
        Mode::CutModal(_) => (
            "CUT",
            if theme.light {
                theme.accent_green
            } else {
                Color::LightGreen
            },
        ),
        Mode::SummaryModal(_) => ("SUMMARY", theme.accent_magenta),
        Mode::GroupModal(_) => ("GROUP", theme.accent_magenta),
        Mode::Analysis(_) => ("ANALYSIS", theme.accent_magenta),
        Mode::ColJump(_) => ("COL JUMP", theme.accent_cyan),
        Mode::Files(_) => ("FILES", theme.accent_cyan),
        Mode::SheetPicker(_) => ("SHEET", theme.accent_cyan),
        Mode::Help(_) => ("HELP", theme.accent_cyan),
    };

    let label = source_label(app);
    let root_label = label.as_ref();
    let view = app.view();
    let (vis_rows, vis_cols) = app.visible_dims();
    let (orig_rows, orig_cols) = if view.transposed {
        (
            app.table.num_cols(),
            app.table.num_rows() + usize::from(app.table.headers().is_some()),
        )
    } else {
        (app.table.num_rows(), app.table.num_cols())
    };

    let mut flags = Vec::new();
    if let Some(ref meta) = app.excel_meta {
        if meta.sheets.len() > 1 {
            let sname = truncate_to_width(&sanitize_single_line(meta.active_sheet_name()), 18);
            flags.push(format!(
                "Sheet:{sname}({}/{})",
                meta.active_index + 1,
                meta.sheets.len()
            ));
        }
        flags.push("[Original protected]".to_string());
    }
    if let Some(keys) = view.sort_spec.as_deref()
        && let Some(first) = keys.first()
    {
        let col_name = resolve_col_ref_to_phys(&first.col, &app.table, &view.col_order)
            .and_then(|p| app.table.col_name(p))
            .filter(|s| !s.is_empty())
            .map(|s| truncate_to_width(&sanitize_single_line(s), 14))
            .unwrap_or_else(|| match &first.col {
                crate::expr::ColRef::Index(i) => format!("${i}"),
                crate::expr::ColRef::Last => "$NF".to_string(),
                crate::expr::ColRef::Name(n) => truncate_to_width(&sanitize_single_line(n), 14),
                crate::expr::ColRef::WholeRow => "$0".to_string(),
                crate::expr::ColRef::RowText => "$*".to_string(),
            });
        let arrow = if first.reverse { "▼" } else { "▲" };
        flags.push(format!("SORT:{col_name}{arrow}"));
    }
    if view.transposed {
        flags.push(if app.table.headers().is_some() { "T · field names fixed" } else { "T" }.into());
    }
    if view.wrap {
        flags.push("WRAP".to_string());
    }
    if app.show_bars {
        flags.push("BAR".to_string());
    }
    let pins = view.visible_pins(app.table.headers().is_some());
    if pins > 0 {
        flags.push(format!("PIN:{pins}"));
    }
    if view.marked_parent.is_some() {
        let marked = app.cached_visible_bookmark_count();
        flags.push(format!("MARKED ★{marked} ☆{}", view.row_indices.len() - marked));
    } else if !view.bookmarked_rows.is_empty() {
        let counts = app.bookmark_counts();
        flags.push(if counts.visible == counts.total {
            format!("★{}", counts.total)
        } else {
            format!("★{}/{}", counts.visible, counts.total)
        });
    }
    let flags_seg = if flags.is_empty() {
        String::new()
    } else {
        format!(" │ {}", flags.join(" "))
    };

    let row_pos = if vis_rows == 0 {
        0
    } else {
        app.cursor.0 + 1
    };
    let col_pos = if vis_cols == 0 {
        0
    } else {
        app.cursor.1 + 1
    };

    let row_seg = if let Mode::CellEdit(draft) = &app.mode
        && let Some((slot, _)) = draft.insertion_slot(app)
    {
        format!("Row {}/{}", slot + 1, vis_rows + 1)
    } else if let Some(line) = app.focused_meta_line() {
        format!("Meta {}/{}", line + 1, app.table.meta_lines().len())
    } else if matches!(app.mode, Mode::Search(_)) && app.table_focus == TableFocus::Header {
        "Header".into()
    } else if matches!(app.mode, Mode::Normal) && app.table_focus != TableFocus::Data {
        if vis_rows == 0 { "No visible rows".into() } else { "Esc:row 1".into() }
    } else if vis_rows == orig_rows {
        format!("Row {row_pos}/{vis_rows}")
    } else {
        format!("Row {row_pos}/{vis_rows}/{orig_rows}")
    };
    let col_seg = if vis_cols == orig_cols {
        format!("Col {col_pos}/{vis_cols}")
    } else {
        format!("Col {col_pos}/{vis_cols}/{orig_cols}")
    };

    let clean_source = sanitize_single_line(root_label);
    let badge_text = format!(" {mode_label} ");
    let avail = (area.width as usize).saturating_sub(badge_text.width());

    let fmt_tag = crate::filetype::status_format_tag(
        app.table.bio_format(),
        app.table.delimiter(),
        app.excel_meta.is_some(),
        app.member.is_some(),
        app.table.is_synthetic_records(),
    );
    let fmt_badge = format!(" [{fmt_tag}]");
    let is_protected = app.excel_meta.is_some()
        || app.member.is_some()
        || (app.source_path.is_some() && super::bed_save::source_target(app).is_none()
            && (crate::filetype::is_native_protected_format(app.effective_protected_bio_format())
                || crate::filetype::is_native_protected_format(app.table.bio_format())));
    let has_unsaved = app.history.has_unsaved_changes_for_quit();
    let mut priority_badges = String::new();
    if has_unsaved {
        priority_badges.push_str(" [+]");
    }
    if is_protected && app.excel_meta.is_none() {
        priority_badges.push_str(" [Protected]");
    }

    let full_tail = format!("{flags_seg} │ {row_seg}  {col_seg}");
    let protected_tail = if app.excel_meta.is_some() {
        format!(" │ [Original protected]{priority_badges} │ {row_seg}  {col_seg}")
    } else if !priority_badges.is_empty() {
        format!(" │ {} │ {row_seg}  {col_seg}", priority_badges.trim_start())
    } else {
        format!(" │ {row_seg}  {col_seg}")
    };
    let badges_only_tail = if app.excel_meta.is_some() {
        format!(" │ [Original protected]{priority_badges}")
    } else if !priority_badges.is_empty() {
        format!(" │ {}", priority_badges.trim_start())
    } else {
        String::new()
    };
    let compact_protected_tail = if app.excel_meta.is_some() {
        if has_unsaved {
            " │ [+] [Protected]".to_string()
        } else {
            " │ [Protected]".to_string()
        }
    } else {
        String::new()
    };
    let ultra_compact_badges = if has_unsaved && is_protected {
        " │ [+] [RO]".to_string()
    } else if is_protected {
        " │ [RO]".to_string()
    } else if has_unsaved {
        " │ [+]".to_string()
    } else {
        String::new()
    };
    let minimal_tail = format!(" │ {row_seg}  {col_seg}");

    // Tiered narrow-width priority: keep mode + unsaved/protected ahead of row/col, view flags,
    // and filetype badge. Never drop unsaved/protection indicators in favor of Row/Col.
    let (tail, include_fmt_tag) =
        if full_tail.width() + priority_badges.width() + fmt_badge.width() + 7 <= avail {
            let with_prio = if priority_badges.is_empty() {
                full_tail
            } else {
                format!("{priority_badges}{full_tail}")
            };
            (with_prio, true)
        } else if full_tail.width() + priority_badges.width() + 7 <= avail {
            let with_prio = if priority_badges.is_empty() {
                full_tail
            } else {
                format!("{priority_badges}{full_tail}")
            };
            (with_prio, false)
        } else if protected_tail.width() <= avail {
            (protected_tail, false)
        } else if !badges_only_tail.is_empty() && badges_only_tail.width() <= avail {
            (badges_only_tail, false)
        } else if !compact_protected_tail.is_empty() && compact_protected_tail.width() <= avail {
            (compact_protected_tail, false)
        } else if !ultra_compact_badges.is_empty() {
            (ultra_compact_badges, false)
        } else {
            (minimal_tail, false)
        };

    let fmt_suffix = if include_fmt_tag { fmt_badge.as_str() } else { "" };
    let src_budget = avail.saturating_sub(tail.width() + fmt_suffix.width() + 3); // 3 for " │ "
    let info = if src_budget >= 4 {
        let src_shown = if app.member.is_some() {
            super::browser::tail(&clean_source, src_budget)
        } else {
            truncate_to_width(&clean_source, src_budget)
        };
        format!(" │ {src_shown}{fmt_suffix}{tail}")
    } else if !fmt_suffix.is_empty() && avail >= tail.width() + fmt_suffix.width() + 3 {
        format!(" │ {}{tail}", fmt_suffix.trim_start())
    } else {
        tail
    };

    let badge_fg = if theme.light {
        Color::White
    } else {
        Color::Black
    };
    let line = Line::from(vec![
        Span::styled(
            badge_text,
            Style::default()
                .fg(badge_fg)
                .bg(mode_color)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(info, Style::default().fg(theme.fg_primary)),
    ]);

    frame.render_widget(
        Paragraph::new(line).style(Style::default().bg(theme.bg_status)),
        area,
    );
}

pub(crate) struct PromptContext {
    pub(crate) pane_top: u16,
    pub(crate) cursor_col_w: Option<usize>,
    pub(crate) on_collapsed_fold: bool,
    pub(crate) diff_enter_opens_fields: bool,
}

pub(crate) fn draw_prompt_line(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    theme: Theme,
    diagnostic: Option<&ex::diagnostic::Diagnostic>,
    ctx: PromptContext,
) -> Option<ex::GhostSource> {
    let PromptContext {
        pane_top,
        cursor_col_w,
        on_collapsed_fold,
        diff_enter_opens_fields,
    } = ctx;
    let mut visible_ghost = None;
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let row_hint = if matches!(app.mode, Mode::Normal) && app.can_insert_row() {
        " o:add"
    } else {
        ""
    };
    let line = match &app.mode {
        Mode::CellEdit(draft) => {
            if let Some(error) = app.status_msg.as_deref() {
                Line::from(Span::styled(
                    format!(" {} · {}", sanitize_single_line(error), draft.hint(app)),
                    Style::default().fg(theme.accent_yellow),
                ))
            } else {
                Line::raw(format!(" {}", draft.hint(app)))
            }
        }
        Mode::HeaderEdit(edit) => {
            let mut cur = edit.cursor.min(edit.text.len());
            while cur > 0 && !edit.text.is_char_boundary(cur) {
                cur -= 1;
            }
            let preview = format!("{}▎{}", &edit.text[..cur], &edit.text[cur..]);
            if let Some(error) = app.status_msg.as_deref() {
                Line::from(Span::styled(
                    format!(" {} · Rename: {preview} · Enter/Esc:apply  Tab:next col  Ctrl+c:cancel", sanitize_single_line(error)),
                    Style::default().fg(theme.accent_yellow),
                ))
            } else {
                Line::from(Span::styled(
                    format!(" [HEADER EDIT] {preview}  │  Enter/Esc:apply  Tab/S-Tab:next/prev col  Ctrl+c:cancel"),
                    Style::default().fg(theme.accent_yellow),
                ))
            }
        }
        Mode::Search(state) => {
            super::search_prompt::draw_input(frame, area, app, state, theme);
            return None;
        }
        Mode::Command(cmd) => {
            if cmd.history_search {
                let prompt = "(history): ";
                let prompt_w = UnicodeWidthStr::width(prompt);
                let mut cur = cmd.history_query_cursor.min(cmd.history_query.len());
                while cur > 0 && !cmd.history_query.is_char_boundary(cur) {
                    cur -= 1;
                }
                let avail_w = (area.width as usize).saturating_sub(prompt_w);
                let (win_start, win_end, has_left, has_right) =
                    horizontal_cursor_window(&cmd.history_query, cur, avail_w);
                let before =
                    sanitize_single_line(&cmd.history_query[win_start..cur.max(win_start)]);
                let before_w = UnicodeWidthStr::width(before.as_ref());
                let cursor_col =
                    (prompt_w + usize::from(has_left) + before_w).min(u16::MAX as usize);
                let cursor_x = area
                    .x
                    .saturating_add(cursor_col as u16)
                    .min(area.x.saturating_add(area.width.saturating_sub(1)));
                frame.set_cursor_position((cursor_x, area.y));

                let mut spans = vec![Span::styled(
                    prompt,
                    Style::default()
                        .fg(theme.accent_yellow)
                        .add_modifier(Modifier::BOLD),
                )];
                if has_left {
                    spans.push(Span::styled("‹", Style::default().fg(theme.accent_yellow)));
                }
                spans.push(Span::styled(
                    sanitize_single_line(&cmd.history_query[win_start..win_end]).into_owned(),
                    Style::default().fg(theme.fg_primary),
                ));
                if has_right {
                    spans.push(Span::styled("›", Style::default().fg(theme.accent_yellow)));
                }
                Line::from(spans)
            } else {
                let mut cur = cmd.cursor.min(cmd.input.len());
                while cur > 0 && !cmd.input.is_char_boundary(cur) {
                    cur -= 1;
                }
                let avail_w = (area.width as usize).saturating_sub(1);
                let (win_start, win_end, has_left, has_right) =
                    horizontal_cursor_window(&cmd.input, cur, avail_w);
                let before = sanitize_single_line(&cmd.input[win_start..cur.max(win_start)]);
                let before_w = UnicodeWidthStr::width(before.as_ref());
                let cursor_col = (1 + usize::from(has_left) + before_w).min(u16::MAX as usize);
                let cursor_x = area
                    .x
                    .saturating_add(cursor_col as u16)
                    .min(area.x.saturating_add(area.width.saturating_sub(1)));
                frame.set_cursor_position((cursor_x, area.y));

                let mut spans = vec![Span::styled(
                    ":",
                    Style::default()
                        .fg(theme.accent_blue)
                        .add_modifier(Modifier::BOLD),
                )];
                if has_left {
                    spans.push(Span::styled("‹", Style::default().fg(theme.accent_blue)));
                }
                let visible_input = sanitize_single_line(&cmd.input[win_start..win_end]);
                let used_w = 1
                    + usize::from(has_left)
                    + visible_input.width();
                super::widgets::push_input(
                    &mut spans, &cmd.input, win_start..win_end,
                    diagnostic.map(|d| &d.range), Style::default().fg(theme.fg_primary), theme,
                );
                if has_right {
                    spans.push(Span::styled("›", Style::default().fg(theme.accent_blue)));
                } else {
                    // Render Fish-style dimmed inline ghost autosuggestion immediately after cursor.
                    if let Some(ghost) = ex::compute_ghost_suggestion_for_app(app, cmd) {
                        let rem_w = (area.width as usize).saturating_sub(used_w);
                        if rem_w > 0 {
                            let clean_suffix = sanitize_single_line(&ghost.suffix);
                            let shown_ghost = truncate_to_width(&clean_suffix, rem_w);
                            if !shown_ghost.is_empty()
                                && (shown_ghost != "…" || clean_suffix.as_ref() == "…")
                            {
                                if !shown_ghost.trim().is_empty() {
                                    visible_ghost = Some(ghost.source);
                                }
                                spans.push(Span::styled(
                                    shown_ghost,
                                    Style::default()
                                        .fg(theme.fg_muted)
                                        .add_modifier(Modifier::DIM),
                                ));
                            }
                        }
                    }
                }
                Line::from(spans)
            }
        }
        Mode::ConfirmBed(_) => Line::raw("y: overwrite BED  n/Esc: cancel"),
        Mode::Substitute(session) => super::substitute::prompt(app, session, area.width as usize, theme),
        Mode::FilterModal(fm) => {
            if fm.pending_insert_ctrl_r {
                Line::from(Span::styled(
                    " [FILTER ^r] ^w:insert current col  \":paste yanked rule  Esc:cancel",
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else if let Some(pk) = fm.pending_key {
                let pending = match pk {
                    'd' => " [FILTER d] dd:del rule  dw/db/de/d0/d$:del text  dG:del below  Esc:cancel",
                    'c' => " [FILTER c] cc:change rule  cw/cb/ce/c0/c$:change text  Esc:cancel",
                    'y' => " [FILTER y] yy:yank rule  Esc:cancel",
                    'g' => " [FILTER g] gg:first rule  Esc:cancel",
                    'r' => " [FILTER r] <char>:replace char under cursor  Esc:cancel",
                    _ => " [FILTER] Pending operator…  Esc:cancel",
                };
                Line::from(Span::styled(
                    pending,
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else {
                let hint = match fm.edit_mode {
                    FilterEditMode::Insert => match &fm.autocomplete {
                        Some(ac) if ac.items.is_empty() => {
                            " [FILTER INSERT] Esc:close list  Enter/^s:apply  ^w/^u:del"
                        }
                        Some(ac) if ac.ambient && !ac.navigated => {
                            " [FILTER INSERT] Tab:accept  ↑/↓:pick  Enter/^s:apply  Esc:hide list  ^o:new rule"
                        }
                        Some(_) => {
                            " [FILTER INSERT] Enter/Tab:accept  ↑/↓:pick  Esc:close list  ^s:apply"
                        }
                        None => {
                            " [FILTER INSERT] Enter/^s:apply  Esc:Normal  $:col  @:file  ^o:new rule"
                        }
                    },
                    FilterEditMode::Normal => {
                        " [FILTER NORMAL] Enter/^s:apply  Esc/q:close  i/a/o:edit  Space:toggle  dd:del"
                    }
                };
                Line::from(Span::styled(hint, Style::default().fg(theme.fg_muted)))
            }
        }
        Mode::CutModal(cut) => {
            let in_checklist_plain = cut.mode == CutModalMode::Checklist
                && !cut.editing_spec
                && cut.moving.is_none()
                && !cut.cmd_active
                && !cut.search_active;
            if in_checklist_plain && cut.pending_key() == Some('d') {
                Line::from(Span::styled(
                    " [CUT d] dd:cut column to register  Esc:cancel",
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else if in_checklist_plain && cut.pending_g() {
                Line::from(Span::styled(
                    " [CUT g] gg:jump to first column  Esc:cancel",
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else if in_checklist_plain && let Some((r1, r2)) = cut.visual_range() {
                let count = r2 - r1 + 1;
                Line::from(Span::styled(
                    format!(
                        " [CUT VISUAL {count} col{}] Space:toggle  +/-/~:on/off/inv  d:cut  m:move  1/$:top/end  Esc:cancel",
                        if count == 1 { "" } else { "s" }
                    ),
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else {
                let hint = if cut.editing_spec {
                    " [CUT SPEC] Tab/→:complete  ↑/↓:pick  Enter:apply spec  Esc:back  ^u/^w:del"
                } else if cut.moving.is_some() {
                    " [CUT MOVE] ↑/↓/j/k:move  1/$:top/end  Enter/m:drop  Esc/q:cancel"
                } else if cut.cmd_active {
                    " [CUT CMD] Tab/→:complete  ↑/↓:pick  Enter:run (all/none/invert)  Esc:cancel"
                } else if cut.search_active {
                    " [CUT FIND] Tab/→:complete  ↑/↓:match  Enter:jump  ^u/^w:clear  Esc:cancel"
                } else {
                    match cut.mode {
                        CutModalMode::ChipPicker => {
                            if cut.chip_query.is_empty() {
                                " [CUT INPUT] Enter:apply  Esc:list  Tab:toggle  ←→:cur  Shift+←→:reorder  ^z:undo"
                            } else if cut.query_selected {
                                " [CUT MULTI] Enter:apply picked  →:edit  Esc:clear query  ↑↓:move  ^z:undo"
                            } else {
                                " [CUT INPUT] Enter:apply  Esc:clear query  Tab:add/complete  →:complete  ^u:clear  ^z:undo"
                            }
                        }
                        CutModalMode::Checklist => {
                            " [CUT LIST] Enter:apply  Space:toggle  /:find  S:spec  ::cmd  m:move  V:sel  i:input  Esc/q:close"
                        }
                    }
                };
                Line::from(Span::styled(hint, Style::default().fg(theme.fg_muted)))
            }
        }
        Mode::SummaryModal(sum) => {
            if sum.pending_g() {
                Line::from(Span::styled(
                    " [SUMMARY g] gg:jump to first item  Esc:cancel",
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else if sum.search_active {
                Line::from(Span::styled(
                    " [SUMMARY FIND] Tab/→:complete  ↑/↓:match  Enter:jump  ^u/^w:clear  Esc:cancel",
                    Style::default().fg(theme.fg_muted),
                ))
            } else {
                let sort_part = if sum.show_histogram { "" } else { "  s/S:sort" };
                let hist_part = if sum.summary.hist_bins.is_empty() {
                    ""
                } else {
                    "  Tab:hist/freq"
                };
                Line::from(Span::styled(
                    format!(
                        " [SUMMARY] Enter:inspect  =:keep  !:excl  Space:select{sort_part}{hist_part}  /:find  y:TSV  M:MD  Esc/q:close"
                    ),
                    Style::default().fg(theme.fg_muted),
                ))
            }
        }
        Mode::Analysis(panel) => Line::styled(panel.hint(), Style::default().fg(theme.fg_muted)),
        Mode::GroupModal(grp) => {
            if grp.pending_g() {
                Line::from(Span::styled(
                    " [GROUP g] gg:jump to first group  Esc:cancel",
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else {
                let hint = if grp.search_active {
                    " [GROUP FIND] Tab/→:complete  ↑/↓:match  Enter:jump  ^u/^w:clear  Esc:cancel"
                } else {
                    " [GROUP] Enter:inspect  =:keep  !:excl  Space:select  s/S:sort  /:find  y:TSV  M:MD  Esc/q:close"
                };
                Line::from(Span::styled(hint, Style::default().fg(theme.fg_muted)))
            }
        }
        Mode::MetaDetail(meta) => {
            if meta.edit.is_some() {
                let text = if let Some(ref msg) = meta.status_msg {
                    format!(
                        " {} · Enter/Esc:apply  Ctrl+c:cancel",
                        sanitize_single_line(msg)
                    )
                } else {
                    " [META EDIT] Enter/Esc:apply  Ctrl+c:cancel  ^u/^w:clear".to_string()
                };
                Line::from(Span::styled(
                    text,
                    Style::default()
                        .fg(theme.accent_yellow)
                        .add_modifier(Modifier::BOLD),
                ))
            } else if meta.pending_g {
                Line::from(Span::styled(
                    " [META g] gg:jump to first line  Esc:cancel",
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else if meta.pending_d() {
                Line::from(Span::styled(
                    " [META d] dd:delete metadata line  Esc:cancel",
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else if meta.pending_c() {
                Line::from(Span::styled(
                    " [META c] cw:replace metadata line  Esc:cancel",
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else {
                let hint = if meta.search_active {
                    " [META FIND] Tab/→:complete  Enter:jump  ^u/^w:clear  Esc:cancel"
                } else {
                    " [META] Esc/q:close  j/k:line  i/a/cw:edit  o/O:add  dd/x:del  u:undo  R:raw/KV  /:find  y/Y:copy"
                };
                Line::from(Span::styled(hint, Style::default().fg(theme.fg_muted)))
            }
        }
        Mode::RowDetail(detail) => {
            if detail.pending_g() {
                Line::from(Span::styled(
                    " [DETAIL g] gg:jump to first field  Esc:cancel",
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else {
                let hint = if detail.search_active {
                    " [DETAIL FIND] Tab/→:complete  ↑/↓:match  Enter:jump  ^u/^w:clear  Esc:cancel"
                } else {
                    " [DETAIL] i/cw/o:edit  Enter:jump to col  Esc/q:close  J/K:scroll value  Space/H:non-NA  /:find  y/Y:copy"
                };
                Line::from(Span::styled(hint, Style::default().fg(theme.fg_muted)))
            }
        }
        Mode::RowCompare(cmp) => {
            if cmp.pending_g() {
                Line::from(Span::styled(
                    " [COMPARE g] gg:jump to first field  Esc:cancel",
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else {
                let hint = if cmp.search_active {
                    " [COMPARE FIND] Tab/→:complete  ↑/↓:match  Enter:jump  ^u/^w:clear  Esc:cancel"
                } else {
                    " [COMPARE] Esc/q:close  j/k:field  /:find  d:diff-only  e:KV-expand  =/!:filter  y:TSV  M:MD"
                };
                Line::from(Span::styled(hint, Style::default().fg(theme.fg_muted)))
            }
        }
        Mode::ColJump(_) => Line::from(Span::styled(
            " [COL JUMP] Enter:jump  ↑/↓/Tab:select  →:complete  ^u/^w:clear  Esc:cancel",
            Style::default().fg(theme.fg_muted),
        )),
        Mode::Files(_) => Line::from(Span::styled(
            " [FILES] Enter:open  ↑/↓/Tab:select  →:complete  ^u/^w:clear  Esc:close",
            Style::default().fg(theme.fg_muted),
        )),
        Mode::SheetPicker(_) => Line::from(Span::styled(
            " [SHEETS] Enter:open  ↑/↓/Tab:select  →:complete  ^u/^w:clear  Esc:close",
            Style::default().fg(theme.fg_muted),
        )),
        Mode::Help(help) => {
            if app.pending_key() == Some('g') {
                Line::from(Span::styled(
                    " [HELP g] gg:scroll to top  Esc:cancel",
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else {
                let hint = if help.searching {
                    " [HELP FIND] Type:filter  Tab/→:complete  ^u/^w:clear  Enter/Esc:done  F1:close"
                } else if !help.query.is_empty() {
                    " [HELP FILTER] Esc:clear filter  /:edit search  j/k:scroll  q/F1:close"
                } else {
                    " [HELP] Esc/q/F1:close  j/k:scroll  /:search  gg/G:top/bottom"
                };
                Line::from(Span::styled(hint, Style::default().fg(theme.fg_muted)))
            }
        }
        _ => {
            use crate::command::{StatusLevel, StatusMessage};

            let is_visual = app.mode.is_visual();
            let status = app.status_msg.as_deref().map(StatusMessage::from_inferred);
            if matches!(
                app.mode,
                Mode::Normal
                    | Mode::VisualLine { .. }
                    | Mode::VisualCol { .. }
                    | Mode::VisualBlock { .. }
            ) && let Some(p) = app.pending_key()
                && let Some(hint) = pending_key_hint(p, is_visual)
            {
                let hint = match (p, app.count_buf()) {
                    ('d', _) if app.table_focus == TableFocus::MetaBanner =>
                        " [d] dd:delete all metadata (no count)  Esc:cancel".into(),
                    ('d', _) if app.table_focus == TableFocus::Header =>
                        " [d] dd:remove header (no count)  Esc:cancel".into(),
                    ('c', _) if app.table_focus == TableFocus::MetaBanner =>
                        " [c] Esc then Enter to edit metadata lines".into(),
                    ('c', n) if !n.is_empty() => " [c] No count for cw · v then c to change cells".into(),
                    ('c', _) if app.table_focus == TableFocus::Header =>
                        " [c] cw:rename column  Esc:cancel".into(),
                    ('y', n) if !n.is_empty() => format!(" {n}y_  w:copy {n} cells  y:copy {n} rows  Esc:cancel"),
                    ('Y', n) if !n.is_empty() => format!(" {n}Y_  Y:copy {n} columns  Esc:cancel"),
                    _ => hint.to_owned(),
                };
                Line::from(Span::styled(
                    hint,
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else if matches!(
                app.mode,
                Mode::Normal
                    | Mode::VisualLine { .. }
                    | Mode::VisualCol { .. }
                    | Mode::VisualBlock { .. }
            ) && !app.count_buf().is_empty()
            {
                Line::from(Span::styled(
                    format!(
                        " [count: {}]  j/k/h/l:move  G:go to row  Ctrl+d/u:page  Esc:cancel",
                        app.count_buf()
                    ),
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ))
            } else if is_visual
                && !(app.visual_feedback && status.is_some())
                && !status.as_ref().is_some_and(|msg| matches!(msg.level, StatusLevel::Warn | StatusLevel::Error))
            {
                let vim_hint = if super::editor::supports_buffer(app) && !app.view().transposed {
                    "  F2:Vim"
                } else {
                    ""
                };
                let sel = app.current_visual_selection();
                let mut band_tags = String::new();
                if sel.is_some_and(|s| s.include_meta) {
                    band_tags.push_str(" +META");
                }
                if sel.is_some_and(|s| s.include_header) {
                    band_tags.push_str(" +HDR");
                }
                let hint = match &app.mode {
                    mode if app.view().transposed => {
                        let kind = match mode {
                            Mode::VisualLine { .. } => "LINE",
                            Mode::VisualCol { .. } => "COL",
                            _ => "BLK",
                        };
                        format!(" [V-{kind}] hjkl:extend  y:copy  :w:export  Esc:cancel")
                    }
                    Mode::VisualLine { .. } => {
                        let rows = sel.and_then(|s| s.data_rows).map_or(0, |(r1, r2)| r2 - r1 + 1);
                        let count_tag = if rows > 0 || band_tags.is_empty() {
                            format!(" {rows}R")
                        } else {
                            String::new()
                        };
                        if !band_tags.is_empty() {
                            let remove = if app.check_front_matter_editable().is_ok() { "  d/x:remove selection" } else { "" };
                            format!(" [V-LINE{band_tags}{count_tag}] j/k:extend{remove}  y:copy  :w:export  Esc:cancel")
                        } else {
                            let inspect = match rows {
                                1 => "Enter:view",
                                2..=super::MAX_COMPARE_ROWS => "Enter:cmp",
                                _ => "cmp:select 2–6",
                            };
                            format!(" [V-LINE{count_tag}] j/k:extend{vim_hint}  d/x:remove  p:replace  m:mutate  {inspect}  y:copy  Y:+hdr  Space:mark  :w:export  Esc:cancel")
                        }
                    }
                    Mode::VisualCol { .. } => {
                        let cols = app.visual_col_range().map_or(0, |(c1, c2)| c2 - c1 + 1);
                        let actions = if sel.is_some_and(|s| s.include_meta) {
                            "  j:deselect metadata".to_owned()
                        } else if sel.is_some_and(|s| s.include_header) {
                            "  d/x/-:hide cols  o:keep-only".to_owned()
                        } else {
                            format!("{vim_hint}  d/x/-:hide cols  o:keep-only  c:fill  m:mutate")
                        };
                        format!(" [V-COL{band_tags} {cols}C] h/l:extend  k:hdr/meta{actions}  y:copy  Y:+hdr  :w:export  Esc:cancel")
                    }
                    Mode::VisualBlock { .. } => {
                        let rows = sel.and_then(|s| s.data_rows).map_or(0, |(r1, r2)| r2 - r1 + 1);
                        let cols = app.visual_col_range().map_or(0, |(c1, c2)| c2 - c1 + 1);
                        let dim_tag = if rows > 0 || band_tags.is_empty() {
                            format!(" {rows}R×{cols}C")
                        } else {
                            format!(" {cols}C")
                        };
                        if band_tags.is_empty() {
                            format!(" [V-BLK{dim_tag}] hjkl:extend{vim_hint}  y:copy  Y:+hdr  d/x:clear  i:edit  c:fill  ^Y/^E:adj  m:mutate  :w:export  V:rows  Ctrl+v:cols  Esc:cancel")
                        } else {
                            format!(" [V-BLK{band_tags}{dim_tag}] hjkl:extend  y:copy  :w:export  V:rows  Ctrl+v:cols  Esc:cancel")
                        }
                    }
                    _ => unreachable!(),
                };
                Line::from(Span::styled(hint, Style::default().fg(theme.fg_muted)))
            } else if let Some(sm) = status {
                let (icon, style) = theme.status_style(sm.level);
                if sm.level == StatusLevel::Error && sm.text.contains('\n') {
                    // Preserve multi-line diagnostics such as a Vim recovery path.
                    // Grow upward inside this pane only, without changing the viewport.
                    let width = usize::from(area.width);
                    let lines: Vec<_> = format!("{icon}{}", sm.text).lines()
                        .flat_map(|line| super::widgets::wrap_to_width(line, width))
                        .take(usize::from(area.bottom().saturating_sub(pane_top)))
                        .map(Line::raw).collect();
                    let height = lines.len() as u16;
                    let bounds = Rect::new(area.x, area.bottom() - height, area.width, height);
                    frame.render_widget(Clear, bounds);
                    frame.render_widget(Paragraph::new(lines).style(style), bounds);
                    return None;
                }
                Line::from(Span::styled(
                    format!(" {icon}{}", sanitize_single_line(&sm.text)),
                    style,
                ))
            } else if matches!(app.mode, Mode::Normal) && app.table_focus == TableFocus::Header {
                let raw_col = app.visible_col_header_name(app.cursor.1);
                let col = sanitize_single_line(&raw_col);
                let col_short = truncate_to_width(&col, 20);
                let paste_hint = if app.can_paste_first_rows() { " p:paste rows" } else { "" };
                let hint = if app.has_visible_meta_banner() {
                    format!(
                        " [HEADER: {col_short}]{row_hint}{paste_hint}  Enter:summary  i:rename  y:name  Y:row  dd:strip  V/v:select  s/S:sort  -:hide  =:filter  ↑:meta  ↓/Esc:row 1"
                    )
                } else {
                    format!(
                        " [HEADER: {col_short}]{row_hint}{paste_hint}  Enter:summary  i:rename  y:name  Y:row  dd:strip  V/v:select  s/S:sort  -:hide  =:filter  ↓/Esc:row 1"
                    )
                };
                Line::from(Span::styled(hint, Style::default().fg(theme.accent_cyan)))
            } else if matches!(app.mode, Mode::Normal) && app.table_focus == TableFocus::MetaBanner {
                Line::from(Span::styled(
                    " [FILE METADATA]  Enter:inspect/edit lines  y:copy all  dd:delete all  V/v:select  ↓:column header  Esc:row 1",
                    Style::default().fg(theme.accent_cyan),
                ))
            } else if let Some(ref ls) = app.last_search
                && ls.highlight_active
            {
                let can_pop_filter = app.view().filter_rules.iter().any(|r| r.enabled);
                let hint = if app.search_target_unavailable(ls) {
                    " Original search column unavailable · / new search"
                } else if ls.scope == SearchScope::CurrentCol && ls.phys_col.is_none() {
                    " n/N:jump  :transpose then search a field to filter  Esc:clear search"
                } else if can_pop_filter {
                    " n/N:jump  g=:keep  g!:exclude  gF:filter  Esc:clear search  q:pop filter  u:undo"
                } else {
                    " n/N:jump  g=:keep  g!:exclude  gF:filter  Esc:clear search  F1:help"
                };
                Line::from(Span::styled(hint, Style::default().fg(theme.accent_cyan)))
            } else if matches!(app.mode, Mode::Normal)
                && !on_collapsed_fold
                && app.table_focus == TableFocus::Data
                && app.table.bio_format() == crate::table::BioFormat::Sam
                && app.current_phys_col() == Some(crate::sam::FLAG_COL)
                && let Some(phys_row) = app.current_phys_row()
            {
                let raw = app.table.cell(phys_row as usize, crate::sam::FLAG_COL);
                let enter_hint = if diff_enter_opens_fields {
                    "gEnter:explain"
                } else {
                    "Enter:explain"
                };
                let summary =
                    crate::sam::format_flag_status_bar(&raw, usize::from(area.width), enter_hint);
                Line::from(Span::styled(summary, Style::default().fg(theme.accent_cyan)))
            } else if !app.view().transposed
                && (!app.view().bookmarked_rows.is_empty() || app.view().marked_parent.is_some())
            {
                let counts = app.bookmark_counts();
                let (visible, total) = (counts.visible, counts.total);
                let marks = if visible == total {
                    format!("★{total} marked")
                } else {
                    format!("★{visible}/{total} visible marked")
                };
                let compare = match visible {
                    2..=super::MAX_COMPARE_ROWS => ":cmp compare │ ",
                    0 | 1 => "",
                    _ => ":cmp limit 6 │ ",
                };
                let open = if app.view().marked_parent.is_some() {
                    let unmarked = app.view().row_indices.len() - visible;
                    if unmarked == 0 {
                        "gr refresh".to_owned()
                    } else {
                        format!("{unmarked} unmarked · gr refresh")
                    }
                } else if counts.available == 0 {
                    "Space to mark".to_owned()
                } else {
                    format!("gm ({} rows)", counts.available)
                };
                let jump = if visible > 0 { " │ ]m/[m jump │ Space toggle" } else { "" };
                let banner = format!(" {marks}{} — {compare}:mw <file> ({visible} rows) │ {open}{jump}", counts.exclusions());
                Line::from(Span::styled(banner, Style::default().fg(theme.accent_cyan)))
            } else if let Some(cell_preview) =
                truncated_cell_preview_line(app, cursor_col_w, area.width as usize, theme)
            {
                cell_preview
            } else if app.view().filter_rules.iter().any(|r| r.enabled) {
                Line::from(Span::styled(
                    " q/Esc:pop filter  +:allow any value in this column  F:edit filters  _:restore cols  u:undo",
                    Style::default().fg(theme.fg_muted),
                ))
            } else if matches!(app.mode, Mode::Normal)
                && !app.view().transposed
                && let Some(&row) = app.view().row_indices.get(app.cursor.0)
                && let Some(col) = app.current_phys_col()
                && {
                    let cell = app.table.cell(row as usize, col);
                    cell.len() <= 4096 && crate::kv::is_kv_cell(&cell, app.table.col_name(col))
                }
            {
                Line::from(Span::styled(
                    if app.can_edit_current_cell() {
                        " KV cell · i:edit · p:paste · Enter:inspect · :unpack:extract columns · F1:help"
                    } else {
                        " KV cell · Enter:inspect · :unpack:extract columns · F1:help"
                    },
                    Style::default().fg(theme.fg_muted),
                ))
            } else {
                let editor_hint = if matches!(app.mode, Mode::Normal) && super::editor::supports_buffer(app) {
                    " F2:Vim"
                } else {
                    ""
                };
                let cell_hint = if matches!(app.mode, Mode::Normal) && app.can_edit_current_cell() {
                    " i:edit p:paste"
                } else if matches!(app.mode, Mode::Normal) && app.can_paste_first_rows() {
                    " p:paste rows"
                } else {
                    ""
                };
                let expanded = format!(
                    " /:search  F:filter  C:cols  s/S:sort  K:stat  yw/yy/YY:copy{cell_hint}{row_hint} Enter:view{editor_hint} u:undo F1:help"
                );
                let hint = if usize::from(area.width) >= expanded.len() {
                    expanded
                } else {
                    format!(" /:find F:filter C:cols yw:copy{cell_hint} Enter:view{row_hint}{editor_hint} _:restore u:undo :w/:q F1:help")
                };
                Line::from(Span::styled(hint, Style::default().fg(theme.fg_muted)))
            }
        }
    };
    frame.render_widget(Paragraph::new(line).style(theme.base_style()), area);
    visible_ghost
}

fn truncated_cell_preview_line(
    app: &App,
    cursor_col_w: Option<usize>,
    width: usize,
    theme: Theme,
) -> Option<Line<'static>> {
    if app.view().wrap {
        return None;
    }
    let (vis_rows, vis_cols) = app.visible_dims();
    if vis_rows == 0 || vis_cols == 0 {
        return None;
    }
    let val = app.visible_cell(app.cursor.0, app.cursor.1);
    let has_multiline = val.contains('\n') || val.contains('\r');
    let display_val = sanitize_single_line(&val);
    let rendered_w = cursor_col_w.unwrap_or_else(|| app.max_col_width.clamp(6, 120));
    if !has_multiline && UnicodeWidthStr::width(display_val.as_ref()) <= rendered_w {
        return None;
    }
    let col_idx = if app.view().transposed {
        app.cursor.0
    } else {
        app.cursor.1
    };
    let col_num = col_idx + 1;
    let raw_col_name = app
        .current_phys_col()
        .and_then(|p| app.table.col_name(p))
        .filter(|s| !s.is_empty())
        .map(|s| sanitize_single_line(s).into_owned())
        .unwrap_or_else(|| format!("col_{col_num}"));
    let col_name = truncate_to_width(&raw_col_name, (width / 3).clamp(1, 24));
    let prefix = format!(" Cell [${col_num} {col_name}]: ");
    let suffix = "  (Enter:detail)";
    let prefix_w = UnicodeWidthStr::width(prefix.as_str());
    let suffix_w = UnicodeWidthStr::width(suffix);
    let show_suffix = app.current_phys_row().is_some() && width >= prefix_w + suffix_w + 10;
    let val_budget = width.saturating_sub(prefix_w + if show_suffix { suffix_w } else { 0 });
    let shown = truncate_to_width(&display_val, val_budget);
    let mut spans = vec![
        Span::styled(
            prefix,
            Style::default()
                .fg(theme.col_color(col_idx))
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(shown, Style::default().fg(theme.fg_primary)),
    ];
    if show_suffix {
        spans.push(Span::styled(suffix, Style::default().fg(theme.fg_muted)));
    }
    Some(Line::from(spans))
}

fn pending_key_hint(pending: char, is_visual: bool) -> Option<&'static str> {
    match pending {
        'g' if is_visual => Some(" [g]  gg: extend selection to first row"),
        'g' => Some(" [g]  gg: first row │ gc: col │ g Space: pin/unpin │ gs: sheet │ gf: file │ gd: definition │ gm: marks │ gr: refresh │ g/: row │ g=: keep │ g!: excl │ gF: filter"),
        'z' => Some(" [z]  zz: center row  │  zt: top of screen  │  zb: bottom of screen"),
        'd' => Some(" [d]  dd: remove rows from the table  dw: clear cell  do/dp: transfer diff"),
        'c' => Some(" [c]  cw: change cell  Esc: cancel"),
        'y' => Some(" [y]  w: cells  y: rows  0/$: to edge  gg/G: to top/bottom"),
        'Y' => Some(" [Y]  Y: copy columns"),
        'G' => Some(" [yg]  g: copy to first row"),
        'Z' => Some(" [Z]  ZQ: quit without saving  │  ZZ: save changes to :saveas target and close"),
        ']' => Some(" []]  ]m: next bookmark (★)"),
        '[' => Some(" [[]  [m: prev bookmark (★)"),
        _ => None,
    }
}

// ---------------------------------------------------------------------------
// Search Live Hint Popup & `:` Fuzzy Command Palette Overlay
// ---------------------------------------------------------------------------

/// Drop whole, lower-priority hints when the pane is narrow. A clipped
/// shortcut without its action would be ambiguous.
fn shortcut_line(width: usize, theme: Theme, hints: &[(&'static str, &'static str)]) -> Line<'static> {
    let key_style = Style::default().fg(theme.accent_cyan).add_modifier(Modifier::BOLD);
    let action_style = Style::default().fg(theme.fg_primary);
    let mut line = Line::default();
    let mut used = 0;
    for &(key, action) in hints {
        let gap = if used == 0 { 0 } else { 2 };
        let needed = gap + key.width() + 1 + action.width();
        if used + needed > width {
            continue;
        }
        if gap > 0 {
            line.push_span("  ");
        }
        line.push_span(Span::styled(key, key_style));
        line.push_span(" ");
        line.push_span(Span::styled(action, action_style));
        used += needed;
    }
    line
}

fn command_footer(
    width: usize,
    theme: Theme,
    cmd: &super::CommandState,
    tab_action: Option<&'static str>,
    ghost: Option<ex::GhostSource>,
) -> Line<'static> {
    if cmd.palette_navigated {
        return shortcut_line(width, theme, &[
            ("Tab/Enter", "insert"), ("↑↓", "select"), ("Esc", "deselect"),
        ]);
    }
    let mut hints = Vec::with_capacity(7);
    let compact = width < 35;
    if ghost == Some(ex::GhostSource::History) {
        // An actual history suggestion already has priority over Tab completion.
        hints.push(("Tab/^E", if compact { "accept" } else { "accept suggestion" }));
    } else {
        if let Some(action) = tab_action {
            let action = match action {
                "candidate" if compact => "pick",
                "complete" if compact => "fill",
                other => other,
            };
            hints.push(("Tab", action));
        }
        if ghost.is_some() {
            hints.push(("^E", if compact { "accept" } else { "accept suggestion" }));
        }
    }
    if tab_action.is_some() {
        hints.push(("↑↓", "select"));
    }
    if !cmd.input.is_empty() {
        hints.push(("Enter", "run"));
    }
    hints.extend([("^R", "history"), ("Esc", "cancel"), ("^P/^N", "prev/next"), ("F1", "help")]);
    shortcut_line(width, theme, &hints)
}

pub(crate) fn draw_command_palette(
    frame: &mut Frame,
    table_area: Rect,
    app: &App,
    cmd: &super::CommandState,
    theme: Theme,
    diagnostic: Option<&ex::diagnostic::Diagnostic>,
    visible_ghost: Option<ex::GhostSource>,
) {
    if table_area.width < 24 || table_area.height < 4 {
        return;
    }

    if cmd.history_search {
        let matches = ex::match_command_history(&app.command_history, &cmd.history_query);
        let max_items = table_area.height.saturating_sub(3).min(10) as usize;
        let shown = matches.len().min(max_items);
        let body_rows = shown.max(1);
        let height = (body_rows as u16 + 3).min(table_area.height);
        let width = 76u16.min(table_area.width);
        let inner_w = width.saturating_sub(2) as usize;
        let popup = Rect {
            x: table_area.x,
            y: table_area.y + table_area.height.saturating_sub(height),
            width,
            height,
        };

        frame.render_widget(Clear, popup);

        let mut lines = Vec::new();
        if matches.is_empty() {
            let msg = if app.command_history.is_empty() {
                "No command history yet — run any :command to record it."
            } else {
                "No matching history commands."
            };
            lines.push(Line::from(Span::styled(
                truncate_to_width(msg, inner_w),
                Style::default().fg(theme.fg_muted),
            )));
        } else {
            let sel = cmd.history_selected.min(matches.len() - 1);
            let start = sel.saturating_sub(shown.saturating_sub(1));
            for (i, entry) in matches.iter().enumerate().skip(start).take(shown) {
                let is_sel = i == sel;
                let row_style = if is_sel {
                    Style::default().bg(theme.bg_modal_selected)
                } else {
                    Style::default()
                };
                let prefix = if is_sel { "> :" } else { "  :" };
                let clean = sanitize_single_line(entry);
                let text = truncate_to_width(&clean, inner_w.saturating_sub(3));
                lines.push(
                    Line::from(vec![
                        Span::styled(
                            prefix,
                            Style::default()
                                .fg(if is_sel {
                                    theme.accent_yellow
                                } else {
                                    theme.fg_muted
                                })
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(
                            text,
                            Style::default().fg(if is_sel {
                                theme.fg_primary
                            } else {
                                theme.fg_secondary
                            }),
                        ),
                    ])
                    .style(row_style),
                );
            }
        }

        lines.push(shortcut_line(inner_w, theme, if shown > 0 {
            &[("Tab/Enter", "fill"), ("↑↓/^R", "select"), ("Esc", "back")]
        } else {
            &[("Esc", "back")]
        }));

        let title = format!(
            " Command History ({}/{}) ",
            matches.len(),
            app.command_history.len()
        );
        let block = theme.modal_block(title, theme.accent_yellow);
        frame.render_widget(Paragraph::new(lines).block(block), popup);
        return;
    }

    // Contextual Argument Helper & Live Autocomplete Drawer whenever typing Ex command arguments!
    let (arg_seed, arg_seed_cursor) = match cmd.arg_complete_prefix.as_deref() {
        Some(prefix) => (prefix, cmd.arg_complete_cursor.unwrap_or(prefix.len())),
        None => (cmd.input.as_str(), cmd.cursor),
    };
    if let Some(arg_pal) = ex::live_palette(app, arg_seed, arg_seed_cursor) {
        // The candidate list stays anchored to the original prefix while Tab cycles.
        // Do not display a creation/overwrite message for that old draft.
        let cycling = cmd.arg_complete_prefix.is_some() && arg_pal.is_fs_path;
        let hint = if cycling {
            arg_pal
                .candidates
                .get(cmd.arg_complete_idx)
                .map_or("Tab: cycle", |item| match item.badge.as_str() {
                    "dir" => "→: browse directory · Tab: cycle",
                    "exists" => "Existing file · check overwrite policy with → before running",
                    "ext" => "New filename · →: review format and target",
                    _ => "Tab: cycle · →: accept",
                })
        } else {
            &arg_pal.syntax_hint
        };
        let tab_action = if arg_pal.candidates.is_empty() {
            None
        } else if cmd.arg_complete_prefix.is_some() {
            Some("cycle")
        } else if arg_pal.is_fs_path {
            Some("complete")
        } else {
            Some("candidate")
        };
        if table_area.height < 6 {
            let idx = if cmd.arg_complete_prefix.is_some() {
                cmd.arg_complete_idx
            } else {
                cmd.selected
            };
            let row = arg_pal.candidates.get(idx).map(|c| {
                format!(
                    "Tab {}/{} {}",
                    idx + 1,
                    arg_pal.candidates.len(),
                    sanitize_single_line(&c.label)
                )
            });
            let mut lines = vec![if let Some(issue) = diagnostic {
                Line::styled(format!("✗ {}", sanitize_single_line(&issue.message)),
                    Style::default().fg(theme.accent_red).add_modifier(Modifier::BOLD))
            } else {
                Line::raw(sanitize_single_line(hint).into_owned())
            }];
            if let Some(row) = row {
                lines.push(Line::from(row));
            }
            lines.push(command_footer(table_area.width as usize, theme, cmd, tab_action, visible_ghost));
            let area = Rect {
                y: table_area.bottom() - lines.len() as u16,
                height: lines.len() as u16,
                ..table_area
            };
            frame.render_widget(Clear, area);
            frame.render_widget(Paragraph::new(lines), area);
            return;
        }
        let err_rows = usize::from(diagnostic.is_some());
        let syntax_rows = 1usize;
        let max_items = table_area
            .height
            .saturating_sub(3 + (err_rows + syntax_rows) as u16)
            .min(8) as usize;
        let shown = arg_pal.candidates.len().min(max_items);
        let body_rows = err_rows + syntax_rows + shown;
        let height = (body_rows as u16 + 3).min(table_area.height);
        let width = 88u16.min(table_area.width);
        let inner_w = width.saturating_sub(2) as usize;
        let popup = Rect {
            x: table_area.x,
            y: table_area.y + table_area.height.saturating_sub(height),
            width,
            height,
        };

        frame.render_widget(Clear, popup);

        let mut lines = Vec::new();
        if let Some(issue) = diagnostic {
            let clean_err = sanitize_single_line(&issue.message);
            lines.push(Line::from(Span::styled(
                truncate_to_width(&format!("✗ {clean_err}"), inner_w),
                Style::default()
                    .fg(theme.accent_red)
                    .add_modifier(Modifier::BOLD),
            )));
        }

        // Always-visible syntax & contextual tip strip at the top of the drawer.
        lines.push(Line::from(Span::styled(
            truncate_to_width(&sanitize_single_line(hint), inner_w),
            Style::default().fg(theme.accent_cyan),
        )));

        if !arg_pal.candidates.is_empty() && shown > 0 {
            let active_sel = if cmd.palette_navigated {
                Some(cmd.selected.min(arg_pal.candidates.len() - 1))
            } else if cmd.arg_complete_prefix.is_some() {
                Some(cmd.arg_complete_idx.min(arg_pal.candidates.len() - 1))
            } else {
                Some(0)
            };
            let sel = active_sel.unwrap_or(0);
            let start = sel.saturating_sub(shown.saturating_sub(1));
            for (i, cand) in arg_pal.candidates.iter().enumerate().skip(start).take(shown) {
                let is_sel = Some(i) == active_sel;
                let row_style = if is_sel && (cmd.palette_navigated || cmd.arg_complete_prefix.is_some()) {
                    Style::default().bg(theme.bg_modal_selected)
                } else {
                    Style::default()
                };
                let marker = if is_sel && (cmd.palette_navigated || cmd.arg_complete_prefix.is_some()) {
                    "▶ "
                } else if is_sel {
                    "› "
                } else {
                    "  "
                };
                let clean_lbl = sanitize_single_line(&cand.label);
                let label_width = inner_w.saturating_sub(2).min(22);
                let short_label = if UnicodeWidthStr::width(clean_lbl.as_ref()) > label_width {
                    let mut start = clean_lbl.len();
                    for (offset, _) in clean_lbl.char_indices().rev() {
                        if UnicodeWidthStr::width(&clean_lbl[offset..]) >= label_width {
                            break;
                        }
                        start = offset;
                    }
                    format!("…{}", &clean_lbl[start..])
                } else {
                    clean_lbl.into_owned()
                };
                let lbl_col = pad_to_width(&short_label, label_width);
                let mut spans = vec![
                    Span::styled(
                        marker,
                        Style::default()
                            .fg(if is_sel {
                                theme.accent_yellow
                            } else {
                                theme.fg_muted
                            })
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(
                        lbl_col,
                        Style::default()
                            .fg(if is_sel {
                                theme.accent_cyan
                            } else {
                                theme.fg_primary
                            })
                            .add_modifier(Modifier::BOLD),
                    ),
                ];
                let mut used_w = label_width + 2;
                if !cand.badge.is_empty() && used_w + 4 < inner_w {
                    let badge_txt = format!(" [{}]", sanitize_single_line(&cand.badge));
                    let badge_shown = truncate_to_width(&badge_txt, inner_w.saturating_sub(used_w));
                    used_w += UnicodeWidthStr::width(badge_shown.as_str());
                    spans.push(Span::styled(
                        badge_shown,
                        Style::default().fg(theme.accent_yellow),
                    ));
                }
                if !cand.detail.is_empty() && used_w + 3 < inner_w {
                    let rem = inner_w.saturating_sub(used_w + 2);
                    let detail_shown = truncate_to_width(&sanitize_single_line(&cand.detail), rem);
                    spans.push(Span::styled(
                        format!("  {detail_shown}"),
                        Style::default().fg(theme.fg_secondary),
                    ));
                }
                lines.push(Line::from(spans).style(row_style));
            }
        }

        lines.push(command_footer(inner_w, theme, cmd, tab_action, visible_ghost));

        let block = theme.modal_block(
            if cycling {
                " Path completion ".into()
            } else {
                sanitize_single_line(&arg_pal.title).into_owned()
            },
            theme.accent_cyan,
        );
        frame.render_widget(Paragraph::new(lines).block(block), popup);
        return;
    }

    let recent: Vec<&str> = if cmd.input.is_empty() {
        app.recent_command_history(super::RECENT_PALETTE_MAX)
    } else {
        Vec::new()
    };
    let hits = ex::match_commands_for_input(&cmd.input);
    let total_items = recent.len() + hits.len();
    let err_rows = usize::from(diagnostic.is_some());
    let max_items = table_area
        .height
        .saturating_sub(3 + err_rows as u16)
        .min(10) as usize;
    let shown = total_items.min(max_items);
    let body_rows = shown.max(1) + err_rows;
    let height = (body_rows as u16 + 3).min(table_area.height);
    let width = 76u16.min(table_area.width);
    let inner_w = width.saturating_sub(2) as usize;
    let popup = Rect {
        x: table_area.x,
        y: table_area.y + table_area.height.saturating_sub(height),
        width,
        height,
    };

    frame.render_widget(Clear, popup);

    let mut lines = Vec::new();
    if let Some(issue) = diagnostic {
        let clean_err = sanitize_single_line(&issue.message);
        lines.push(Line::from(Span::styled(
            truncate_to_width(&format!("✗ {clean_err}"), inner_w),
            Style::default()
                .fg(theme.accent_red)
                .add_modifier(Modifier::BOLD),
        )));
    }
    if total_items == 0 {
        lines.push(Line::from(Span::styled(
            truncate_to_width(
                "No matching commands",
                inner_w,
            ),
            Style::default().fg(theme.accent_cyan),
        )));
    } else {
        let sel = cmd.selected.min(total_items - 1);
        let start = sel.saturating_sub(shown.saturating_sub(1));
        for i in start..(start + shown) {
            let is_sel = i == sel;
            let row_style = if is_sel {
                Style::default().bg(theme.bg_modal_selected)
            } else {
                Style::default()
            };
            if i < recent.len() {
                let entry = sanitize_single_line(recent[i]);
                let label = truncate_to_width(&format!(":{entry}"), inner_w.saturating_sub(12));
                lines.push(
                    Line::from(vec![
                        Span::styled(
                            "↺ ",
                            Style::default()
                                .fg(theme.accent_cyan)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(label, Style::default().fg(theme.fg_primary)),
                        Span::styled("  (recent)", Style::default().fg(theme.fg_muted)),
                    ])
                    .style(row_style),
                );
            } else {
                let spec = hits[i - recent.len()];
                let aliases = if spec.aliases.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", spec.aliases.join(","))
                };
                let cmd_col = pad_to_width(&format!(":{}{}", spec.name, aliases), 22);
                lines.push(
                    Line::from(vec![
                        Span::styled(
                            cmd_col,
                            Style::default()
                                .fg(theme.accent_blue)
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(spec.desc, Style::default().fg(theme.fg_primary)),
                    ])
                    .style(row_style),
                );
            }
        }
    }

    let tab_action = (total_items > 0).then_some("candidate");
    lines.push(command_footer(inner_w, theme, cmd, tab_action, visible_ghost));

    let block = theme.modal_block(" Ex Command Palette ", theme.accent_blue);
    frame.render_widget(Paragraph::new(lines).block(block), popup);
}

