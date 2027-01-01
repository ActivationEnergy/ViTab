//! Floating modal views for column statistics (`SummaryModal`), group-by aggregations (`GroupModal`),
//! column jump (`ColJump`), Excel sheet picker (`SheetPicker`), and searchable help (`Help`).

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};

use crate::tui::filter_cut_view::format_stat_f64;
use crate::tui::modals::{
    ColJumpState, GroupModalState, GroupSortCol, SheetPickerState, SummaryModalState,
};
use crate::tui::theme::Theme;
use crate::tui::widgets::{
    centered_rect, effective_list_offset, modal_search_footer_line, pad_to_width,
    sanitize_single_line, truncate_to_width, wrap_to_width,
};
use crate::tui::HelpState;

pub(crate) fn draw_summary_modal(frame: &mut Frame, area: Rect, sum: &SummaryModalState, theme: Theme, modal_rows: &mut usize) {
    let modal = centered_rect(86, 84, area);
    frame.render_widget(Clear, modal);

    let sel_cnt = sum.active_selected().len();
    let title = if sel_cnt > 0 {
        format!(
            " Summary: {} [{sel_cnt} selected] ",
            sanitize_single_line(&sum.summary.col_label)
        )
    } else {
        format!(" Summary: {} ", sanitize_single_line(&sum.summary.col_label))
    };
    let block = theme.modal_block(title, theme.accent_magenta);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.height < 5 || inner.width < 16 {
        return;
    }

    let s = &sum.summary;
    let mut totals = vec![
        Span::styled("Rows: ", Style::default().fg(theme.fg_muted)),
        Span::styled(format!("{}  ", s.total_rows), Style::default().fg(theme.fg_primary)),
        Span::styled("Non-NA: ", Style::default().fg(theme.fg_muted)),
        Span::styled(
            format!("{}  ", s.non_na),
            Style::default().fg(theme.accent_green),
        ),
        Span::styled("NA: ", Style::default().fg(theme.fg_muted)),
        Span::styled(
            format!("{}  ", s.na_count),
            Style::default().fg(theme.accent_yellow),
        ),
    ];
    if !sum.frequencies_pending {
        totals.push(Span::styled("Unique: ", Style::default().fg(theme.fg_muted)));
        totals.push(Span::styled(
            s.unique_count.to_string(),
            Style::default().fg(theme.accent_cyan),
        ));
    }
    let mut stat_lines = Vec::new();
    if let Some(control) = sum.row_role_control {
        stat_lines.extend(control.lines(theme, inner.width, sum.search_active));
    }
    stat_lines.push(Line::from(totals));

    if let Some(ref n) = s.numeric {
        stat_lines.push(Line::from(Span::styled(
            format!(
                "Min: {}  P25: {}  Median: {}  Mean: {}  SD: {}  P75: {}  Max: {}",
                format_stat_f64(n.min),
                format_stat_f64(n.p25),
                format_stat_f64(n.median),
                format_stat_f64(n.mean),
                format_stat_f64(n.sd),
                format_stat_f64(n.p75),
                format_stat_f64(n.max),
            ),
            Style::default().fg(theme.fg_primary),
        )));
    }

    let sort_arrow = if sum.freq_sort_desc { "▼" } else { "▲" };
    let sort_field = if sum.freq_sort_by_label { "Label" } else { "Count" };
    let freq_label = if sum.frequencies_pending {
        "Frequency".to_string()
    } else if s.truncated_freq {
        format!("Frequency (top 500 of {}, {sort_arrow}{sort_field})", s.unique_count)
    } else {
        format!("Frequency Top-500 ({sort_arrow}{sort_field})")
    };
    let chart_key = if sum.row_role_control.is_some() { "t" } else { "Tab" };
    let view_tab = if s.hist_bins.is_empty() {
        format!("[{freq_label}]")
    } else if sum.show_histogram {
        format!("[Histogram (10 bins)]   {freq_label}   ({chart_key} to switch)")
    } else {
        format!(" Histogram   [{freq_label}]   ({chart_key} to switch)")
    };
    stat_lines.push(Line::from(Span::styled(
        view_tab,
        Style::default()
            .fg(theme.accent_magenta)
            .add_modifier(Modifier::BOLD),
    )));

    let iw = inner.width.max(1) as usize;
    let stats_lines_count: u16 = stat_lines
        .iter()
        .map(|l| l.width().div_ceil(iw).max(1) as u16)
        .sum::<u16>()
        .min(inner.height.saturating_sub(2));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(stats_lines_count),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let stats_area = chunks[0];
    let list_area = chunks[1];
    let footer_area = chunks[2];

    frame.render_widget(Paragraph::new(stat_lines).wrap(Wrap { trim: false }), stats_area);

    let items = sum.active_items();
    let selected = sum.active_selected();
    if items.is_empty() {
        frame.render_widget(
            Paragraph::new(" (no items to display)").style(Style::default().fg(theme.fg_muted)),
            list_area,
        );
    } else {
        let vp = list_area.height as usize;
        *modal_rows = vp.max(1);
        let start = effective_list_offset(sum.cursor, sum.scroll_offset, items.len(), vp);
        let max_count = items.iter().map(|it| it.count).max().unwrap_or(1).max(1);
        let label_w = 28usize.min((list_area.width as usize / 2).max(10));
        let bar_max_w = (list_area.width as usize)
            .saturating_sub(label_w + 26)
            .clamp(4, 24);

        let mut lines = Vec::new();
        for (idx, item) in items.iter().enumerate().skip(start).take(vp) {
            let is_cur = idx == sum.cursor;
            let is_sel = selected.contains(&idx);
            let row_bg = if is_cur {
                Style::default().bg(theme.bg_modal_selected)
            } else {
                Style::default()
            };
            let ptr = if is_cur { ">" } else { " " };
            let chk = if is_sel { "[x]" } else { "[ ]" };
            let label = pad_to_width(&sanitize_single_line(&item.label), label_w);
            let bar_len = ((item.count * bar_max_w) / max_count).max(usize::from(item.count > 0));
            let bar = "█".repeat(bar_len);

            lines.push(
                Line::from(vec![
                    Span::styled(
                        format!("{ptr} {chk} "),
                        row_bg.fg(if is_sel {
                            theme.accent_green
                        } else {
                            theme.fg_muted
                        }),
                    ),
                    Span::styled(format!("{label} "), row_bg.fg(theme.fg_primary)),
                    Span::styled(
                        format!("{:>7} ({:>5.1}%) ", item.count, item.pct),
                        row_bg.fg(theme.accent_cyan),
                    ),
                    Span::styled(bar, row_bg.fg(theme.accent_magenta)),
                ])
                .style(row_bg),
            );
        }
        frame.render_widget(Paragraph::new(lines), list_area);
    }

    let footer = if sum.search_active {
        let (matches, is_lit) = if sum.search_query.is_empty() {
            (items.len(), false)
        } else {
            let matcher = crate::tui::SearchMatcher::new(&sum.search_query, false);
            let cnt = items.iter().filter(|it| matcher.matches(&it.label)).count();
            (cnt, matcher.is_literal_fallback())
        };
        let ghost = crate::tui::modals::summary_search_ghost(sum);
        modal_search_footer_line(
            &sum.search_query,
            ghost.as_ref().map(|(_, s)| s.as_str()),
            matches,
            items.len(),
            is_lit,
            "Tab/→:complete  ↑/↓:match  Enter:jump  Esc:cancel",
            theme,
        )
    } else if sum.pending_g() {
        Line::from(Span::styled(
            "[g] gg:jump to first item  Esc:cancel",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ))
    } else if let Some(ref msg) = sum.status_msg {
        let msg = super::row_roles::role_status(msg, inner.width);
        let fg = if msg.starts_with("Metadata includes") || msg.starts_with("Meta adds") {
            theme.accent_yellow
        } else if msg.starts_with("Copied ")
            || msg.starts_with("Sent via terminal OSC52")
            || msg.starts_with("Updated ")
        {
            theme.accent_cyan
        } else {
            theme.accent_red
        };
        Line::from(Span::styled(
            sanitize_single_line(msg).into_owned(),
            Style::default().fg(fg),
        ))
    } else {
        let search_tag = if sum.last_query.is_some() {
            "/:search n/N"
        } else {
            "/:search"
        };
        let sort_tag = if sum.show_histogram { "" } else { " · c:change · s/S:sort" };
        let hist_tag = if sum.summary.hist_bins.is_empty() {
            String::new()
        } else {
            format!(" · {chart_key}:hist/freq")
        };
        Line::from(Span::styled(
            format!(
                "Space:select · Enter:inspect · = keep · ! excl{sort_tag} · y:TSV · M:MD{hist_tag} · {search_tag} · q/Esc"
            ),
            Style::default().fg(theme.fg_muted),
        ))
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

pub(crate) fn draw_group_modal(frame: &mut Frame, area: Rect, grp: &GroupModalState, theme: Theme, modal_rows: &mut usize) {
    let modal = centered_rect(88, 84, area);
    frame.render_widget(Clear, modal);

    let s = &grp.summary;
    let groups_desc = if s.total_groups > s.rows.len() {
        format!("top {} of {} groups", s.rows.len(), s.total_groups)
    } else {
        format!("{} groups", s.rows.len())
    };
    let sel_badge = if grp.selected_rows.is_empty() {
        String::new()
    } else {
        format!(" [{} selected]", grp.selected_rows.len())
    };
    let arrow = if grp.sort_desc { "▼" } else { "▲" };
    let sort_label = match grp.sort_col {
        GroupSortCol::Group => "Group".to_string(),
        GroupSortCol::Count => "Count".to_string(),
        GroupSortCol::Agg(ai) => s
            .agg_headers
            .get(ai)
            .map(|h| sanitize_single_line(h).into_owned())
            .unwrap_or_else(|| format!("Agg{}", ai + 1)),
    };
    let group_lbl_short =
        truncate_to_width(&sanitize_single_line(&s.group_label), 14);
    let title = format!(
        " Group By: {group_lbl_short} · Sort:{sort_label}{arrow} ({groups_desc}, {} rows){sel_badge} ",
        s.total_rows
    );
    let block = theme.modal_block(title, theme.accent_magenta);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.height < 4 || inner.width < 16 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let hdr_area = chunks[0];
    let list_area = chunks[1];
    let footer_area = chunks[2];

    let inner_w = inner.width as usize;
    let agg_col_w = 12usize;
    let key_w = (inner_w / 4).clamp(8, 24);
    let base_w = 6 + key_w + 1 + 17; // "> [x] " + key + " " + "  count ( pct%) "
    let avail_for_aggs_and_bar = inner_w.saturating_sub(base_w);
    let max_vis_aggs = if s.agg_headers.is_empty() {
        0
    } else {
        (avail_for_aggs_and_bar / (agg_col_w + 1))
            .max(1)
            .min(s.agg_headers.len())
    };
    // Horizontal window over aggregation columns so the actively sorted agg column is ALWAYS visible (UX12).
    let active_agg_idx = match grp.sort_col {
        GroupSortCol::Agg(ai) if ai < s.agg_headers.len() => ai,
        _ => 0,
    };
    let agg_start = if max_vis_aggs == 0 {
        0
    } else if active_agg_idx >= max_vis_aggs {
        active_agg_idx + 1 - max_vis_aggs
    } else {
        0
    };
    let agg_end = (agg_start + max_vis_aggs).min(s.agg_headers.len());
    let aggs_shown_w = (agg_end - agg_start) * (agg_col_w + 1);
    let remaining_for_bar = avail_for_aggs_and_bar.saturating_sub(aggs_shown_w);
    let bar_max_w = if remaining_for_bar >= 4 {
        remaining_for_bar.min(20)
    } else {
        0
    };

    let group_hdr = if grp.sort_col == GroupSortCol::Group {
        format!("Group {arrow}")
    } else {
        "Group".to_string()
    };
    let count_hdr = if grp.sort_col == GroupSortCol::Count {
        format!("Count{arrow}")
    } else {
        "Count".to_string()
    };

    let mut hdr_spans = vec![
        Span::raw("      "),
        Span::styled(
            pad_to_width(&group_hdr, key_w),
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        ),
        Span::raw(" "),
        Span::styled(
            format!("{:>7} {:>7} ", count_hdr, "Pct"),
            Style::default()
                .fg(if grp.sort_col == GroupSortCol::Count {
                    theme.accent_cyan
                } else {
                    theme.fg_muted
                })
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        ),
    ];
    if agg_start > 0 {
        hdr_spans.push(Span::styled("‹", Style::default().fg(theme.accent_yellow)));
    }
    for (ai, hdr) in s
        .agg_headers
        .iter()
        .enumerate()
        .skip(agg_start)
        .take(agg_end - agg_start)
    {
        let text = if grp.sort_col == GroupSortCol::Agg(ai) {
            let base = truncate_to_width(&sanitize_single_line(hdr), agg_col_w.saturating_sub(1));
            pad_to_width(&format!("{base}{arrow}"), agg_col_w)
        } else {
            pad_to_width(&sanitize_single_line(hdr), agg_col_w)
        };
        hdr_spans.push(Span::styled(
            format!("{text} "),
            Style::default()
                .fg(if grp.sort_col == GroupSortCol::Agg(ai) {
                    theme.accent_cyan
                } else {
                    theme.accent_yellow
                })
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        ));
    }
    if agg_end < s.agg_headers.len() {
        hdr_spans.push(Span::styled("›", Style::default().fg(theme.accent_yellow)));
    }
    frame.render_widget(Paragraph::new(Line::from(hdr_spans)), hdr_area);

    if s.rows.is_empty() {
        frame.render_widget(
            Paragraph::new(" (no rows to group)").style(Style::default().fg(theme.fg_muted)),
            list_area,
        );
    } else {
        let vp = list_area.height as usize;
        *modal_rows = vp.max(1);
        let start = effective_list_offset(grp.cursor, grp.scroll_offset, s.rows.len(), vp);
        let max_count = s.rows.iter().map(|r| r.count).max().unwrap_or(1).max(1);
        let mut lines = Vec::new();
        for (idx, row) in s.rows.iter().enumerate().skip(start).take(vp) {
            let is_cur = idx == grp.cursor;
            let is_sel = grp.selected_rows.contains(&idx);
            let row_bg = if is_cur {
                Style::default().bg(theme.bg_modal_selected)
            } else {
                Style::default()
            };
            let ptr = if is_cur { ">" } else { " " };
            let chk = if is_sel { "[x]" } else { "[ ]" };
            let key_label = pad_to_width(&sanitize_single_line(&row.key), key_w);
            let key_fg = if row.is_na {
                theme.fg_muted
            } else {
                theme.fg_primary
            };
            let mut spans = vec![
                Span::styled(
                    format!("{ptr} {chk} "),
                    row_bg.fg(if is_sel {
                        theme.accent_green
                    } else {
                        theme.fg_muted
                    }),
                ),
                Span::styled(
                    format!("{key_label} "),
                    row_bg.fg(key_fg).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{:>7} ({:>5.1}%) ", row.count, row.pct),
                    row_bg.fg(theme.accent_cyan),
                ),
            ];
            if agg_start > 0 {
                spans.push(Span::styled("‹", row_bg.fg(theme.fg_muted)));
            }
            for agg_val in row.aggs.iter().skip(agg_start).take(agg_end - agg_start) {
                let formatted = match agg_val {
                    Some(v) => format_stat_f64(*v),
                    None => "NA".to_string(),
                };
                let cell = pad_to_width(&formatted, agg_col_w);
                let fg = if agg_val.is_some() {
                    theme.fg_primary
                } else {
                    theme.fg_muted
                };
                spans.push(Span::styled(format!("{cell} "), row_bg.fg(fg)));
            }
            if agg_end < s.agg_headers.len() {
                spans.push(Span::styled("›", row_bg.fg(theme.fg_muted)));
            }
            if bar_max_w > 0 {
                let bar_len =
                    ((row.count * bar_max_w) / max_count).max(usize::from(row.count > 0));
                spans.push(Span::styled(
                    "█".repeat(bar_len),
                    row_bg.fg(theme.accent_magenta),
                ));
            }
            lines.push(Line::from(spans).style(row_bg));
        }
        frame.render_widget(Paragraph::new(lines), list_area);
    }

    let footer = if grp.search_active {
        let (matches, is_lit) = if grp.search_query.is_empty() {
            (s.rows.len(), false)
        } else {
            let matcher = crate::tui::SearchMatcher::new(&grp.search_query, false);
            let cnt = s.rows.iter().filter(|r| matcher.matches(&r.key)).count();
            (cnt, matcher.is_literal_fallback())
        };
        let ghost = crate::tui::modals::group_search_ghost(grp);
        modal_search_footer_line(
            &grp.search_query,
            ghost.as_ref().map(|(_, s)| s.as_str()),
            matches,
            s.rows.len(),
            is_lit,
            "Tab/→:complete  ↑/↓:match  Enter:jump  Esc:cancel",
            theme,
        )
    } else if grp.pending_g() {
        Line::from(Span::styled(
            "[g] gg:jump to first group  Esc:cancel",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ))
    } else if let Some(ref msg) = grp.status_msg {
        let fg = if msg.starts_with("Copied ")
            || msg.starts_with("Sent via terminal OSC52")
            || msg.starts_with("Updated ")
        {
            theme.accent_cyan
        } else {
            theme.accent_red
        };
        Line::from(Span::styled(
            sanitize_single_line(msg).into_owned(),
            Style::default().fg(fg),
        ))
    } else {
        let search_tag = if grp.last_query.is_some() {
            "/:search n/N"
        } else {
            "/:search"
        };
        Line::from(Span::styled(
            format!(
                "Space:select · Enter:inspect · = keep · ! excl · s/S:sort · y:TSV · M:MD · {search_tag} · q/Esc"
            ),
            Style::default().fg(theme.fg_muted),
        ))
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

enum HelpEntry {
    Section(&'static str),
    Item(&'static str, &'static str),
    Blank,
}

const HELP_ENTRIES: &[HelpEntry] = &[
    HelpEntry::Section("Navigation & Scrolling"),
    HelpEntry::Item("h / j / k / l, Arrows", "Move cursor (supports numeric count prefix, e.g. 10j)"),
    HelpEntry::Item("w / e / b / ^ / 0 / $", "Next/end/prev non-NA cell, first non-NA, first, last col"),
    HelpEntry::Item("gg / G / <N>G / :<N>", "Jump to first row, last row, or 1-based row N"),
    HelpEntry::Item("Ctrl+o / Ctrl+i or Tab", "Go back or forward in the current pane's jump history"),
    HelpEntry::Item("gc  and  <N>|", "Fuzzy column jumper popup / jump to 1-based visible col N"),
    HelpEntry::Item("]m / [m", "Jump to next / previous bookmarked row (★, wraps around)"),
    HelpEntry::Item("Ctrl+d / u / f / b", "Scroll half-page down/up or full-page down/up"),
    HelpEntry::Item("H / M / L", "Move cursor to top / middle / bottom of viewport"),
    HelpEntry::Item("zz / zt / zb", "Center / top / bottom cursor row in viewport"),
    HelpEntry::Blank,
    HelpEntry::Section("Search, Sort, Copy & Visual Selection"),
    HelpEntry::Item("/ / ?  and  g/ / g?", "/: cells, header, metadata. g/: row. ↑:scope Tab:complete"),
    HelpEntry::Item("Ctrl+s / Ctrl+x (in /)", "Filter (keep / exclude) rows directly from live search"),
    HelpEntry::Item("g= / g!  (Normal)", "Keep / exclude matches. A field search stays on its original field through transpose."),
    HelpEntry::Item("* / #  and  n / N", "Exact cell / repeat. Esc or :noh clears highlights"),
    HelpEntry::Item("Ctrl+f (in / or :)", "Escalate active search or :command into Filter/Cut modal"),
    HelpEntry::Item("s / S  (Normal)", "Smart sort current col asc (▲) / desc (▼); press again to clear"),
    HelpEntry::Item("yw / yy / YY", "Copy cells, rows or columns. Prefix a count, e.g. 4yw"),
    HelpEntry::Item("i / p · Cell edit", "i/I/a edit, cw replaces, p/P pastes. Esc applies, Enter moves down, Shift+Enter or Ctrl+k up."),
    HelpEntry::Item("o / O · Cell edit", "Draft a new row below / above. In VCF use :saveas copy.tsv then o to edit the copy."),
    HelpEntry::Item("Tab · Cell edit", "Accept suggestion or next field. Esc dismisses suggestions first. ^G/F3 switches form."),
    HelpEntry::Item("Ctrl+y/e · Cell edit", "Character from above/below. ^N/P options. ^X ^F paths. ^V then Tab/Enter inserts a literal."),
    HelpEntry::Item("v · d/x · i · c · m", "Clear, enter, fill (^Y/^E adjacent) or mutate selection. u restores the previous operation."),
    HelpEntry::Item(":Ex / :e PATH", "Browse files and ZIPs or open a path. j/k move, h parent, / find, Enter open, . hidden, F5 refresh."),
    HelpEntry::Item("gf / gd / gm / gr / F5", "Open path, follow field source, review bookmarks or refresh."),
    HelpEntry::Item(":unpack +attributes:*", "Expand all keys found in visible records and keep the source."),
    HelpEntry::Item(":diffself [opened]", "Review saved or initial values. ]c/[c jump, do restore, u undo."),
    HelpEntry::Item("Terminal Paste · Cell edit", "TSV/CSV grows to fit. In a cell, tabs and newlines stay inside."),
    HelpEntry::Item("Enter", "Row Detail (e:KV/JSON, h/l:pan, w:wrap, H:hide NA, y:copy)"),
    HelpEntry::Item("V+Enter / :cmp", "Compare 2-6 rows side-by-side (d:diff-only, e:KV-expand)"),
    HelpEntry::Item("Space / v / V / Ctrl+v", "Bookmark row (★) / Visual block / line / column"),
    HelpEntry::Item("Shift+Space / g Space", "Pin through cursor. Repeat at the boundary to unpin all."),
    HelpEntry::Item("v / V / Ctrl+v + y / Y", "Copy selection (k at top includes header/meta; Y adds header)"),
    HelpEntry::Item("Header / Meta edit", "Header: i/cw rename, Y copy header, dd remove header. Metadata: dd delete all, Enter then dd delete one line."),
    HelpEntry::Item("V d/x / Ctrl+v d/x/-", "Remove selected records, header or metadata / hide selected columns. Ctrl+v o keeps only selected columns."),
    HelpEntry::Item("dd / dw / -", "Remove records, clear one cell or hide one column. _ restores hidden columns"),
    HelpEntry::Item(".  (Normal)", "Repeat last edit at cursor (count overrides). A new edit attempt clears repeat."),
    HelpEntry::Blank,
    HelpEntry::Section("Modals, Layer Popping & Undo"),
    HelpEntry::Item("F / C / K", "Filter modal / Cut ChipPicker (Ctrl+l:checklist) / Summary"),
    HelpEntry::Item("= / !  (Normal/Modals)", "Keep (==) or exclude (!=) in Normal, Summary, Group, RowDetail"),
    HelpEntry::Item("> / <  (Normal)", "Open Filter modal pre-filled with $col >= / <= cell"),
    HelpEntry::Item("+  (Normal)", "Allow any value in this column. Keep filters on other columns."),
    HelpEntry::Item("_  (Normal)", "Choose which hidden columns to restore."),
    HelpEntry::Item("C · Tab to pick more", "Space toggles. Type to replace the query. Enter applies picks."),
    HelpEntry::Item("F1 in an editor", "Show related help. F1 returns to your draft."),
    HelpEntry::Item(":diffsplit FILE --key COL", "Tab completes paths, base columns and --columns name/position. Repeat --key for composite keys."),
    HelpEntry::Item(":w PATH · Tab", "Complete a path or suffix, including .txt. Use ↑↓ then Enter to insert. Enter again runs."),
    HelpEntry::Item("Metadata / Restore", "During search, Tab or → completes the current match."),
    HelpEntry::Item("Summary (K)", "Tab switches frequency/histogram, / searches, c bulk-edits selected categories, F5 refreshes."),
    HelpEntry::Item("Summary / Group", "Enter opens records. q returns to the refreshed report. With = or !, q only removes the filter."),
    HelpEntry::Item(":group a,b / :crosstab a b", "Inspect counts. Enter drills down, q returns and refreshes."),
    HelpEntry::Item(":addcol / :dedup", "Add a computed column or keep first visible row per key."),
    HelpEntry::Item("m / :mutate", "Select cells or focus the header. Preview with Enter, then Enter applies and Esc cancels."),
    HelpEntry::Item("Column jumper (gc)", "Type a name or position. Tab selects the next match. Enter jumps."),
    HelpEntry::Item("Worksheet picker (gs / :sheet)", "Type a name or number. Tab selects the next sheet. Enter opens it."),
    HelpEntry::Item(":diffsplit FILE", "Compare using ordinary panes (Ctrl+w w: switch, ]c/[c: changes)"),
    HelpEntry::Item("do / dp · Compare panes", "Take or send the matching field. Undo in the target pane."),
    HelpEntry::Item("Enter / g Enter", "On a confirmed difference, compare fields / open ordinary row details"),
    HelpEntry::Item(":diffonly / :diffdetail", "Toggle changes in both panes / inspect a pair. Enter jumps."),
    HelpEntry::Item("Ctrl+f/b · Ctrl+d/u · gg/G", "Page, half-page, or jump to the first/last item in difference lists"),
    HelpEntry::Item("zo / zc / za / zi", "In file comparisons, open, close or toggle a fold, or toggle all folding"),
    HelpEntry::Item(":diffcolumns / :diffmeta", "Inspect column or file metadata differences"),
    HelpEntry::Item("F2 / :vi / :vim", "Edit visible data. --view replaces the table, --all includes hidden data. --cell/--insert start Vim input."),
    HelpEntry::Item("Row roles / :diffself", "Inspect header, metadata and data changes. Save new rows before moving them into a header or metadata."),
    HelpEntry::Item("BED · :w / :w!", "Save native BED fields. For a subset or merged result use :w! then y, or :saveas new.bed. Use .tsv for visible columns."),
    HelpEntry::Item("SAM FLAG / pipes", "Focus FLAG for live bit summary; Enter expands 12 bits ([ / ] cycles rows). Pipes: samtools view [-h] | vitab [--filetype sam] (ViTab -H is no-header)."),
    HelpEntry::Item("Structure / :wq", "Save all changed fields and records as TSV or CSV. A data-only export can leave changes unsaved."),
    HelpEntry::Item("Hidden edits / :wq", "Use :clear for filters and _ for hidden columns. :w exports the chosen view. :wq requires all edits to be saved."),
    HelpEntry::Item("Esc / q", "Pop one drill-down or filter layer (Esc clears count first)"),
    HelpEntry::Item("ZQ / ZZ", "Discard and close / close without rewriting if unchanged, else save to :saveas target and close"),
    HelpEntry::Item("u / Ctrl+r", "Undo / Redo view state (filters, sorts, cuts; Space bookmarks stay off stack)"),
    HelpEntry::Item("F1 / :help / :h", "Open or close this cheat-sheet modal"),
    HelpEntry::Blank,
    HelpEntry::Section("Filter Modal Vim Editing (F)"),
    HelpEntry::Item("Insert: live autocomplete", "Auto-suggests $col, operators, values, KV keys, @file:$col, &&/||"),
    HelpEntry::Item("Insert: $ / @ / Tab / ^r^w", "Complete col / external file / top suggestion / current table col"),
    HelpEntry::Item("Insert: Ctrl+a/e/w/u / s", "Line nav / delete word / clear / Ctrl+s:apply immediately"),
    HelpEntry::Item("Normal: i I a A o O", "Enter Insert mode (or add rule below/above)"),
    HelpEntry::Item("Normal: h l w e b ^ 0 $", "Move character or word cursor inside rule expression"),
    HelpEntry::Item("Normal: x X D C S", "Delete char / before / to end / change to end / clear line"),
    HelpEntry::Item("Normal: dw db cw cc", "Delete or change word / change entire rule expression"),
    HelpEntry::Item("Normal: dd dG yy p P", "Delete rule / clear to end / yank / paste; Space toggles"),
    HelpEntry::Item("Normal: u Ctrl+r Enter", "Undo / Redo modal edits; Enter / Ctrl+s applies rules"),
    HelpEntry::Blank,
    HelpEntry::Section("Ex Commands (:) — Live Drawer & Ghost Completion"),
    HelpEntry::Item("Red underline", "Check the marked command, column or expression. The message clears as you correct it."),
    HelpEntry::Item("Tab / ↑↓", "Complete or cycle candidates. After ↑↓, Tab or Enter inserts the selection."),
    HelpEntry::Item("Ctrl+E / →", "At the end of a :command, accept the complete inline suggestion without running it."),
    HelpEntry::Item("Alt+F / Alt+→", "Complete one word of the inline suggestion."),
    HelpEntry::Item("Ctrl+R / Ctrl+P / Ctrl+N", "Search command history or recall the previous/next matching command."),
    HelpEntry::Item("[!] in F", "Restore the original fields or use S to replace the disabled rule, then Space to enable."),
    HelpEntry::Item(":filter <expr>  (:f)", "Append filter rule (e.g. :f $maf >= 0.05 && !is_na($gene))"),
    HelpEntry::Item(":[range]s/from/to/gc", "Vim patterns in visible original cells. Preview highlights as you type. % = visible rows, g = all, c = confirm"),
    HelpEntry::Item(":%s//to/gn", "Reuse the last cell search or replacement pattern. n counts matches, cells and rows. In Vim patterns use \\(...\\), \\|, \\+ or \\V for literal text"),
    HelpEntry::Item("y/n/a/l/q (replace)", "y updates the grid, n skips, a accepts all, l accepts and stops, q/Esc keeps accepted edits. Ctrl+C cancels. u undoes the batch"),
    HelpEntry::Item(":g/pat/  and  :v/pat/", "Keep (:g) or exclude (:v) rows matching regex (live count preview)"),
    HelpEntry::Item(":$expr  (e.g. :$maf > 0.05)", "Shorthand for :filter $expr (bare :$ jumps to last row)"),
    HelpEntry::Item("~ /re/i, $0, and $NF", "Regex literal (/pat/i), whole visible row ($0), last col ($NF)"),
    HelpEntry::Item(":in / :notin <list|@f:$c>", "Filter current col in / not in list or @file:$col/$1/$NF"),
    HelpEntry::Item(":clear (:nf/:nofilter)", "Clear editable filters. Fixed pipeline steps stay in effect. u undoes the change."),
    HelpEntry::Item(":cut [-v] <spec>  (:c)", "Select/exclude cols, e.g. :cut -f 3,5,2,7- or :cut -v -f 1,2"),
    HelpEntry::Item(":clean  (:signal)", "Hide all-empty/NA columns and report hidden cols (u to undo)"),
    HelpEntry::Item(
        ":header  (:meta) / ↑↑@row1",
        "Focus column header (↑ from row 1: Enter:summary, y:name, s/S:sort, -:hide) → file header (↑ again)",
    ),
    HelpEntry::Item(":unpack / :kv [-s pk] [+col:keys]", "Unpack KV col (+col:k1,k2 keeps source; -s ,: custom sep)"),
    HelpEntry::Item(":group [col] [c:fn,...]", "Group-by counts + mean/median/min/max/sum (Enter drills down)"),
    HelpEntry::Item(":cmp  (:compare)", "Compare Space-bookmarked rows side-by-side (d:diff-only)"),
    HelpEntry::Item(":sort[!] [spec]", "Sort rows (e.g. :sort maf:nr,pos:n; no args = current col)"),
    HelpEntry::Item(":transpose  (:T)", "Swap rows and columns. Separate pins count the field-name column when present."),
    HelpEntry::Item(":pin [N] / :unpin [N]", "Pin N or through cursor. Unpin N from the right or all."),
    HelpEntry::Item(":set <opts>", "ft? | ft=auto|sam|tsv|csv | wrap | nu | cw=N | bar | theme"),
    HelpEntry::Item(":tomd [range] [file]", "Copy visible/selected table as Markdown (or write to file)"),
    HelpEntry::Item(":w[!] / :saveas / :mw", "Export visible table / range ('<,'>w) / bookmarked rows"),
    HelpEntry::Item(":sheet [s]  and  gs", "Switch Excel worksheet by picker, name or 1-based index. :sheet! <sheet> discards view changes"),
    HelpEntry::Item(":cli / :wq / :q[!]", "Copy equivalent vitab CLI command / write & quit / quit"),
];

fn filtered_help_entries(query: &str) -> Vec<&'static HelpEntry> {
    if query.is_empty() {
        return HELP_ENTRIES.iter().collect();
    }
    let q = query.to_lowercase();
    let mut out = Vec::new();
    let mut pending_section: Option<&'static HelpEntry> = None;

    for entry in HELP_ENTRIES {
        match entry {
            HelpEntry::Section(_) => {
                pending_section = Some(entry);
            }
            HelpEntry::Item(keys, desc) => {
                if keys.to_lowercase().contains(&q) || desc.to_lowercase().contains(&q) {
                    if let Some(sec) = pending_section.take() {
                        out.push(sec);
                    }
                    out.push(entry);
                }
            }
            HelpEntry::Blank => {}
        }
    }
    out
}

pub(crate) fn filtered_help_wrapped_line_count(query: &str, term_w: usize) -> usize {
    let entries = filtered_help_entries(query);
    if entries.is_empty() {
        return 1;
    }
    let modal_w = ((term_w * 86) / 100).max(20).min(term_w);
    let inner_w = modal_w.saturating_sub(2);
    let key_w = 26usize.min((inner_w / 2).max(12));
    let desc_w = inner_w.saturating_sub(key_w + 3).max(8);
    entries
        .iter()
        .map(|entry| match entry {
            HelpEntry::Item(_, desc) => wrap_to_width(desc, desc_w).len(),
            HelpEntry::Section(_) | HelpEntry::Blank => 1,
        })
        .sum()
}

/// Computes Fish-style dimmed inline ghost completion `(full, suffix)` for `HelpModal` `/` search.
pub(crate) fn help_search_ghost(query: &str) -> Option<(String, String)> {
    for entry in HELP_ENTRIES {
        if let HelpEntry::Item(keys, _) = entry {
            for tok in keys.split(|c: char| c.is_whitespace() || matches!(c, '/' | ',' | '(' | ')'))
            {
                let t = tok.trim();
                if query.is_empty() && !t.is_empty() {
                    return Some((t.to_owned(), t.to_owned()));
                }
                if let Some(res) = crate::tui::modals::prefix_ghost_suffix(query, t) {
                    return Some(res);
                }
            }
        }
    }
    None
}

pub(crate) fn draw_col_jump_modal(frame: &mut Frame, area: Rect, state: &ColJumpState, theme: Theme) {
    let modal_w = 68u16.min(area.width.saturating_sub(4)).max(24.min(area.width));
    let modal_h = 16u16.min(area.height.saturating_sub(4)).max(6.min(area.height));
    let modal = Rect {
        x: area.x + area.width.saturating_sub(modal_w) / 2,
        y: area.y + area.height.saturating_sub(modal_h) / 2,
        width: modal_w,
        height: modal_h,
    };
    frame.render_widget(Clear, modal);

    let block = theme.modal_block(" Jump to Column (gc) ", theme.accent_cyan);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.height < 3 || inner.width < 10 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let input_area = chunks[0];
    let list_area = chunks[1];
    let footer_area = chunks[2];

    let mut input_spans = vec![
        Span::styled(
            " > ",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            sanitize_single_line(&state.query).into_owned(),
            Style::default().fg(theme.fg_primary),
        ),
        Span::styled("█", Style::default().fg(theme.accent_cyan)),
    ];
    if let Some((_, suffix)) = crate::tui::modals::col_jump_ghost_completion(state) {
        input_spans.push(Span::styled(
            sanitize_single_line(&suffix).into_owned(),
            Style::default()
                .fg(theme.fg_muted)
                .add_modifier(Modifier::DIM),
        ));
    } else if state.query.is_empty() {
        input_spans.push(Span::styled(
            " type column name or #index…",
            Style::default()
                .fg(theme.fg_muted)
                .add_modifier(Modifier::DIM),
        ));
    }
    input_spans.push(Span::styled(
        format!("  ({} cols)", state.items.len()),
        Style::default().fg(theme.fg_muted),
    ));
    frame.render_widget(Paragraph::new(Line::from(input_spans)), input_area);

    let vp = list_area.height as usize;
    let total = state.items.len();
    let sel = state.selected.min(total.saturating_sub(1));
    let start = if sel >= vp { sel + 1 - vp } else { 0 };
    let end = (start + vp).min(total);
    let label_w = 24usize.min((list_area.width as usize / 2).max(10));
    let preview_w = (list_area.width as usize).saturating_sub(label_w + 4);

    let mut lines = Vec::with_capacity(vp);
    if total == 0 {
        lines.push(Line::from(Span::styled(
            "   (no matching visible columns)",
            Style::default().fg(theme.fg_muted),
        )));
    } else {
        for (idx, item) in state.items[start..end].iter().enumerate() {
            let abs_idx = start + idx;
            let is_sel = abs_idx == sel;
            let marker = if is_sel { "▸ " } else { "  " };
            let label = pad_to_width(&sanitize_single_line(&item.display_label), label_w);
            let preview = truncate_to_width(&sanitize_single_line(&item.sample_preview), preview_w);
            let (marker_style, label_style, preview_style) = if is_sel {
                (
                    Style::default()
                        .fg(theme.accent_cyan)
                        .bg(theme.bg_modal_selected)
                        .add_modifier(Modifier::BOLD),
                    Style::default()
                        .fg(theme.fg_primary)
                        .bg(theme.bg_modal_selected)
                        .add_modifier(Modifier::BOLD),
                    Style::default()
                        .fg(theme.fg_muted)
                        .bg(theme.bg_modal_selected),
                )
            } else {
                (
                    Style::default().fg(theme.fg_muted),
                    Style::default().fg(theme.fg_primary),
                    Style::default().fg(theme.fg_muted),
                )
            };
            lines.push(Line::from(vec![
                Span::styled(marker, marker_style),
                Span::styled(label, label_style),
                Span::styled(format!("  {preview}"), preview_style),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(lines), list_area);

    frame.render_widget(
        Paragraph::new(Span::styled(
            " ↑/↓/Tab:select  →:complete  Enter:jump  ^u/^w:clear  Esc:cancel",
            Style::default().fg(theme.fg_muted),
        )),
        footer_area,
    );
}

pub(crate) fn draw_sheet_picker_modal(
    frame: &mut Frame,
    area: Rect,
    state: &SheetPickerState,
    theme: Theme,
) {
    let modal_w = 64u16.min(area.width.saturating_sub(4)).max(24.min(area.width));
    let modal_h = 16u16.min(area.height.saturating_sub(4)).max(6.min(area.height));
    let modal = Rect {
        x: area.x + area.width.saturating_sub(modal_w) / 2,
        y: area.y + area.height.saturating_sub(modal_h) / 2,
        width: modal_w,
        height: modal_h,
    };
    frame.render_widget(Clear, modal);

    let title = " Switch Excel Sheet (gs) ";
    let block = theme.modal_block(title, theme.accent_cyan);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.height < 3 || inner.width < 10 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let input_area = chunks[0];
    let list_area = chunks[1];
    let footer_area = chunks[2];

    let mut input_spans = vec![
        Span::styled(
            " > ",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            sanitize_single_line(&state.query).into_owned(),
            Style::default().fg(theme.fg_primary),
        ),
        Span::styled("█", Style::default().fg(theme.accent_cyan)),
    ];
    if let Some((_, suffix)) = crate::tui::modals::sheet_picker_ghost_completion(state) {
        input_spans.push(Span::styled(
            sanitize_single_line(&suffix).into_owned(),
            Style::default()
                .fg(theme.fg_muted)
                .add_modifier(Modifier::DIM),
        ));
    } else if state.query.is_empty() {
        input_spans.push(Span::styled(
            " type sheet name or #index…",
            Style::default()
                .fg(theme.fg_muted)
                .add_modifier(Modifier::DIM),
        ));
    }
    input_spans.push(Span::styled(
        format!("  ({}/{} {})", state.filtered.len(), state.sheets.len(), "sheets"),
        Style::default().fg(theme.fg_muted),
    ));
    frame.render_widget(Paragraph::new(Line::from(input_spans)), input_area);

    let vp = list_area.height as usize;
    let total = state.filtered.len();
    let sel = state.selected.min(total.saturating_sub(1));
    let start = if sel >= vp { sel + 1 - vp } else { 0 };
    let end = (start + vp).min(total);
    let max_name_w = (list_area.width as usize).saturating_sub(16);

    let mut lines = Vec::with_capacity(vp);
    if total == 0 {
        lines.push(Line::from(Span::styled(
            "   (no matching sheets)",
            Style::default().fg(theme.fg_muted),
        )));
    } else {
        for (idx, &sheet_idx) in state.filtered[start..end].iter().enumerate() {
            let abs_idx = start + idx;
            let is_sel = abs_idx == sel;
            let is_active = sheet_idx == state.active_index;
            let marker = if is_sel { "▸ " } else { "  " };
            let raw_name = state.sheets.get(sheet_idx).map(String::as_str).unwrap_or("");
            let display_name = truncate_to_width(&sanitize_single_line(raw_name), max_name_w);
            let active_badge = if is_active { " [active]" } else { "" };

            let (marker_style, num_style, name_style, badge_style) = if is_sel {
                (
                    Style::default()
                        .fg(theme.accent_cyan)
                        .bg(theme.bg_modal_selected)
                        .add_modifier(Modifier::BOLD),
                    Style::default()
                        .fg(theme.fg_muted)
                        .bg(theme.bg_modal_selected),
                    Style::default()
                        .fg(theme.fg_primary)
                        .bg(theme.bg_modal_selected)
                        .add_modifier(Modifier::BOLD),
                    Style::default()
                        .fg(theme.accent_green)
                        .bg(theme.bg_modal_selected)
                        .add_modifier(Modifier::BOLD),
                )
            } else {
                (
                    Style::default().fg(theme.fg_muted),
                    Style::default().fg(theme.fg_muted),
                    Style::default().fg(theme.fg_primary),
                    Style::default().fg(theme.accent_green),
                )
            };

            lines.push(Line::from(vec![
                Span::styled(marker, marker_style),
                Span::styled(format!("{:>2}. ", sheet_idx + 1), num_style),
                Span::styled(display_name, name_style),
                Span::styled(active_badge, badge_style),
            ]));
        }
    }
    frame.render_widget(Paragraph::new(lines), list_area);

    frame.render_widget(
        Paragraph::new(Span::styled(
            " ↑/↓/Tab:select  →:complete  Enter:open  ^u/^w:clear  Esc:cancel",
            Style::default().fg(theme.fg_muted),
        )),
        footer_area,
    );
}

pub(crate) fn draw_help_modal(
    frame: &mut Frame,
    area: Rect,
    help: &HelpState,
    pending_g: bool,
    theme: Theme,
    modal_rows: &mut usize,
) {
    let modal = centered_rect(86, 84, area);
    frame.render_widget(Clear, modal);

    let block = theme.modal_block(" ViTab Help & Cheat-Sheet (F1 / :help) ", theme.accent_cyan);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.height < 3 || inner.width < 12 {
        return;
    }

    let show_search = help.searching || !help.query.is_empty();
    let (search_area, list_area, footer_area) = if show_search && inner.height >= 4 {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .split(inner);
        (Some(chunks[0]), chunks[1], chunks[2])
    } else {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(1), Constraint::Length(1)])
            .split(inner);
        (None, chunks[0], chunks[1])
    };

    let entries = filtered_help_entries(&help.query);
    if let Some(sa) = search_area {
        let match_count = entries
            .iter()
            .filter(|e| matches!(e, HelpEntry::Item(_, _)))
            .count();
        let total_items = HELP_ENTRIES
            .iter()
            .filter(|e| matches!(e, HelpEntry::Item(_, _)))
            .count();
        let mut spans = vec![
            Span::styled(
                " /",
                Style::default()
                    .fg(theme.accent_yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                sanitize_single_line(&help.query).into_owned(),
                Style::default().fg(theme.fg_primary),
            ),
        ];
        if help.searching {
            spans.push(Span::styled("█", Style::default().fg(theme.accent_yellow)));
            if let Some((_, suffix)) = help_search_ghost(&help.query) {
                spans.push(Span::styled(
                    sanitize_single_line(&suffix).into_owned(),
                    Style::default()
                        .fg(theme.fg_muted)
                        .add_modifier(Modifier::DIM),
                ));
            } else if help.query.is_empty() {
                spans.push(Span::styled(
                    " type keyword (e.g. :unpack, $NF, Ctrl+f)…",
                    Style::default()
                        .fg(theme.fg_muted)
                        .add_modifier(Modifier::DIM),
                ));
            }
        }
        spans.push(Span::styled(
            format!("  ({match_count} matches [{match_count}/{total_items}])"),
            Style::default().fg(if match_count > 0 {
                theme.accent_green
            } else {
                theme.accent_red
            }),
        ));
        frame.render_widget(Paragraph::new(Line::from(spans)), sa);
    }

    let vp = list_area.height as usize;
    *modal_rows = vp.max(1);
    let key_w = 26usize.min((list_area.width as usize / 2).max(12));
    let desc_w = (list_area.width as usize).saturating_sub(key_w + 3).max(8);

    let mut all_lines: Vec<Line<'static>> = Vec::new();
    if entries.is_empty() {
        all_lines.push(Line::from(Span::styled(
            format!(
                "  No help entries match \"{}\"",
                sanitize_single_line(&help.query)
            ),
            Style::default().fg(theme.fg_muted),
        )));
    } else {
        let indent = " ".repeat(key_w + 3);
        for entry in &entries {
            match entry {
                HelpEntry::Section(title) => {
                    all_lines.push(Line::from(Span::styled(
                        format!(" {title}"),
                        Style::default()
                            .fg(theme.accent_yellow)
                            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
                    )));
                }
                HelpEntry::Item(keys, desc) => {
                    let wrapped = wrap_to_width(desc, desc_w);
                    for (wi, chunk) in wrapped.into_iter().enumerate() {
                        if wi == 0 {
                            all_lines.push(Line::from(vec![
                                Span::styled(
                                    format!("  {} ", pad_to_width(keys, key_w)),
                                    Style::default()
                                        .fg(theme.accent_cyan)
                                        .add_modifier(Modifier::BOLD),
                                ),
                                Span::styled(chunk, Style::default().fg(theme.fg_primary)),
                            ]));
                        } else {
                            all_lines.push(Line::from(vec![
                                Span::raw(indent.clone()),
                                Span::styled(chunk, Style::default().fg(theme.fg_primary)),
                            ]));
                        }
                    }
                }
                HelpEntry::Blank => all_lines.push(Line::from("")),
            }
        }
    }

    let max_scroll = all_lines.len().saturating_sub(vp);
    let start = help.scroll.min(max_scroll);
    let visible_lines: Vec<Line<'static>> = all_lines.into_iter().skip(start).take(vp).collect();
    frame.render_widget(Paragraph::new(visible_lines), list_area);

    let footer = if pending_g {
        Line::from(Span::styled(
            "[g] gg:scroll to top  Esc:cancel",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ))
    } else {
        let footer_text = if help.searching {
            format!(
                "Type:filter  Tab/→:complete  ^w:del  ^u:clear  Enter/Esc:keep  F1:close  [{}/{}]",
                start + 1,
                max_scroll + 1
            )
        } else if !help.query.is_empty() {
            format!(
                "/:search  j/k:scroll  Esc:clear filter  q/F1:close  [{}/{}]",
                start + 1,
                max_scroll + 1
            )
        } else {
            format!(
                "/:search  j/k:scroll  gg/G:top/end  Ctrl+d/u:page  q/Esc/F1:close  [{}/{}]",
                start + 1,
                max_scroll + 1
            )
        };
        Line::from(Span::styled(footer_text, Style::default().fg(theme.fg_muted)))
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

