//! Floating modal views for interactive filtering (`FilterModal`) and column selection (`CutModal`).

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::tui::ex;
use crate::tui::modals::{CutModalMode, CutModalState, FilterEditMode, FilterModalState};
use crate::tui::theme::Theme;
use crate::tui::widgets::{
    centered_rect, effective_list_offset, modal_search_footer_line, pad_to_width,
    push_styled_col_label, sanitize_single_line, split_unpack_provenance, truncate_to_width,
};
use crate::tui::{App, next_char_boundary};

pub(crate) fn draw_filter_modal(frame: &mut Frame, area: Rect, fm: &FilterModalState, theme: Theme) {
    let modal = centered_rect(84, 78, area);
    frame.render_widget(Clear, modal);

    let mode_tag = match fm.edit_mode {
        FilterEditMode::Normal => "NORMAL",
        FilterEditMode::Insert => "INSERT",
    };
    let title = format!(" Filter Rules [{mode_tag}] ");
    let block = theme.modal_block(title, theme.accent_yellow);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.height < 5 || inner.width < 12 {
        return;
    }

    let max_ac_h = inner.height.saturating_sub(6);
    let ac_height = fm
        .autocomplete
        .as_ref()
        .map_or(0, |ac| ((ac.items.len().min(6) as u16) + 2).min(max_ac_h));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Min(2),
            Constraint::Length(ac_height),
            Constraint::Length(1),
            Constraint::Length(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let rules_area = chunks[0];
    let ac_area = chunks[1];
    let ops_area = chunks[2];
    let syntax_area = chunks[3];
    let footer_area = chunks[4];

    if fm.rules.is_empty() {
        let p = Paragraph::new(" (no filter rules — press i or o to add one, Enter to apply)")
            .style(Style::default().fg(theme.fg_muted));
        frame.render_widget(p, rules_area);
    } else {
        let vp = rules_area.height as usize;
        let start = effective_list_offset(fm.cursor, 0, fm.rules.len(), vp);
        let mut enabled_seen_before = fm.rules.iter().take(start).filter(|r| r.enabled).count();
        let mut lines = Vec::new();
        for (idx, rule) in fm.rules.iter().enumerate().skip(start).take(vp) {
            let is_cur = idx == fm.cursor;
            let chk = if fm.suspended.get(idx).is_some() { "[!]" } else if rule.enabled { "[x]" } else { "[ ]" };
            let dd = if rule.is_drilldown { "[D] " } else { "" };
            let show_and = rule.enabled && enabled_seen_before > 0;
            if rule.enabled {
                enabled_seen_before += 1;
            }
            let prefix = format!("{} {chk} {dd}", if is_cur { ">" } else { " " });
            let and_str = if show_and { "AND " } else { "" };
            let prefix_w =
                UnicodeWidthStr::width(prefix.as_str()) + UnicodeWidthStr::width(and_str);
            let row_bg = if is_cur {
                Style::default().bg(theme.bg_modal_selected)
            } else {
                Style::default()
            };

            let mut spans = vec![Span::styled(
                prefix,
                row_bg.fg(if rule.enabled {
                    theme.accent_green
                } else {
                    theme.fg_muted
                }),
            )];
            if show_and {
                spans.push(Span::styled(
                    and_str,
                    row_bg.fg(theme.accent_yellow).add_modifier(Modifier::DIM),
                ));
            }

            let expr_fg = if rule.enabled {
                theme.fg_primary
            } else {
                theme.fg_muted
            };
            let avail_w = (rules_area.width as usize).saturating_sub(prefix_w);
            let error = fm.error_span.as_ref().filter(|_| fm.error_rule_idx == Some(idx));
            let push_source = |spans: &mut Vec<Span<'_>>, range, style| {
                super::widgets::push_input(spans, &rule.expr, range, error, style, theme);
            };

            if is_cur && fm.edit_mode == FilterEditMode::Insert {
                let mut tc = fm.text_cursor.min(rule.expr.len());
                while tc > 0 && !rule.expr.is_char_boundary(tc) {
                    tc -= 1;
                }
                let (win_start, win_end, has_left, has_right) =
                    horizontal_cursor_window(&rule.expr, tc, avail_w);
                if has_left {
                    spans.push(Span::styled("‹", row_bg.fg(theme.accent_yellow)));
                }
                let before = sanitize_single_line(&rule.expr[win_start..tc.max(win_start)]);
                push_source(&mut spans, win_start..tc.max(win_start), row_bg.fg(expr_fg));
                if tc < win_end {
                    let next = next_char_boundary(&rule.expr, tc);
                    push_source(&mut spans, tc..next, row_bg.fg(expr_fg).add_modifier(Modifier::UNDERLINED));
                    push_source(&mut spans, next..win_end, row_bg.fg(expr_fg));
                }
                if has_right {
                    spans.push(Span::styled("›", row_bg.fg(theme.accent_yellow)));
                }
                let row_y = rules_area.y.saturating_add((idx - start) as u16);
                let cursor_col = (prefix_w
                    + usize::from(has_left)
                    + UnicodeWidthStr::width(before.as_ref()))
                .min(u16::MAX as usize);
                if rules_area.width > 0 && rules_area.height > 0 {
                    let cursor_x = rules_area
                        .x
                        .saturating_add(cursor_col as u16)
                        .min(rules_area.x.saturating_add(rules_area.width.saturating_sub(1)));
                    frame.set_cursor_position((cursor_x, row_y));
                }
            } else if is_cur {
                let mut tc = fm.text_cursor.min(rule.expr.len());
                while tc > 0 && !rule.expr.is_char_boundary(tc) {
                    tc -= 1;
                }
                let (win_start, win_end, has_left, has_right) =
                    horizontal_cursor_window(&rule.expr, tc, avail_w);
                if has_left {
                    spans.push(Span::styled("‹", row_bg.fg(theme.accent_yellow)));
                }
                push_source(&mut spans, win_start..tc.max(win_start), row_bg.fg(expr_fg));
                if tc < rule.expr.len() {
                    let next = next_char_boundary(&rule.expr, tc);
                    push_source(&mut spans, tc..next, row_bg.fg(expr_fg).add_modifier(Modifier::REVERSED | Modifier::BOLD));
                    push_source(&mut spans, next.min(win_end)..win_end, row_bg.fg(expr_fg));
                } else {
                    spans.push(Span::styled(
                        " ",
                        row_bg
                            .fg(expr_fg)
                            .add_modifier(Modifier::REVERSED | Modifier::BOLD),
                    ));
                }
                if has_right {
                    spans.push(Span::styled("›", row_bg.fg(theme.accent_yellow)));
                }
            } else {
                spans.push(Span::styled(
                    truncate_to_width(&sanitize_single_line(&rule.expr), avail_w),
                    row_bg.fg(expr_fg),
                ));
            }

            lines.push(Line::from(spans).style(row_bg));
        }
        if lines.len() < vp {
            let rule_hint = match &fm.autocomplete {
                Some(ac) if ac.items.is_empty() => {
                    "      +  No matching candidates  ·  Esc: close list  ·  Enter: apply"
                }
                Some(ac) if ac.ambient && !ac.navigated => {
                    "      +  Tab: accept top suggestion  ·  ↑/↓: select  ·  Enter: apply  ·  Esc: hide"
                }
                Some(_) => {
                    "      +  Tab/Enter: accept candidate  ·  ↑/↓: select  ·  Esc: close list  ·  ^s: apply"
                }
                None => {
                    "      +  ↓ / Ctrl+o / Esc→o: add another AND rule  ·  Enter: apply"
                }
            };
            lines.push(Line::from(Span::styled(
                rule_hint,
                Style::default().fg(theme.fg_muted),
            )));
        }
        frame.render_widget(Paragraph::new(lines), rules_area);
    }

    if let Some(ref ac) = fm.autocomplete
        && ac_height > 0
    {
        use crate::tui::modals::AutocompleteKind;
        let accept_hint = if ac.items.is_empty() {
            "[Esc:close]"
        } else if ac.ambient && !ac.navigated {
            "[Tab:accept ↑/↓:select Enter:apply Esc:hide]"
        } else {
            "[Tab/Enter:accept ↑/↓:select Esc:close]"
        };
        let (ac_title, empty_msg, is_badge_preview, is_plain_desc) = match &ac.kind {
            AutocompleteKind::CurrentCols => (
                format!(" Columns ($ autocomplete) {accept_hint} "),
                " (no matching columns)",
                false,
                false,
            ),
            AutocompleteKind::AtFilePath => (
                format!(" Files (@ autocomplete) {accept_hint} "),
                " (no matching files)",
                true,
                false,
            ),
            AutocompleteKind::AtFileSheet { .. } => (
                format!(" External Sheets (@file#sheet) {accept_hint} "),
                " (no matching sheets)",
                true,
                false,
            ),
            AutocompleteKind::AtFileCol { .. } => (
                format!(" External File Columns (@file:$col) {accept_hint} "),
                " (no matching external columns)",
                false,
                false,
            ),
            AutocompleteKind::Operators => (
                format!(" Filter Operators {accept_hint} "),
                " (no matching operators)",
                false,
                true,
            ),
            AutocompleteKind::Starters => (
                format!(" Filter Columns & Helpers {accept_hint} "),
                " (no matching columns or functions)",
                false,
                true,
            ),
            AutocompleteKind::ColValues { .. } => (
                format!(" Column Values {accept_hint} "),
                " (no matching values — or type @file:$col)",
                true,
                false,
            ),
            AutocompleteKind::KvKeys { is_value: false, .. } => (
                format!(" KV Keys (has_kv) {accept_hint} "),
                " (no matching KV keys)",
                false,
                true,
            ),
            AutocompleteKind::KvKeys { is_value: true, .. } => (
                format!(" KV Values (has_kv) {accept_hint} "),
                " (no matching KV values)",
                true,
                false,
            ),
            AutocompleteKind::Combinators => (
                format!(" Combine Conditions {accept_hint} "),
                " (no matching combinators)",
                false,
                true,
            ),
        };
        let ac_block = theme.modal_block(ac_title, theme.accent_cyan);
        let ac_inner = ac_block.inner(ac_area);
        frame.render_widget(ac_block, ac_area);

        if ac.items.is_empty() {
            frame.render_widget(
                Paragraph::new(empty_msg).style(Style::default().fg(theme.fg_muted)),
                ac_inner,
            );
        } else {
            let max_show = ac_inner.height as usize;
            let start = effective_list_offset(ac.selected, 0, ac.items.len(), max_show);
            let mut lines = Vec::new();
            for (i, item) in ac.items.iter().enumerate().skip(start).take(max_show) {
                let is_sel = i == ac.selected;
                let bg = if is_sel {
                    Style::default().bg(theme.bg_visual)
                } else {
                    Style::default()
                };
                let label = pad_to_width(&sanitize_single_line(&item.display_label), 24);
                let ins = pad_to_width(&sanitize_single_line(&item.insert_text), 18);
                let sample = sanitize_single_line(&item.sample_preview);
                let preview = if sample.is_empty() {
                    String::new()
                } else if is_badge_preview {
                    format!(" [{sample}]")
                } else if is_plain_desc {
                    format!(" {sample}")
                } else {
                    format!(" e.g. {sample}")
                };
                lines.push(
                    Line::from(vec![
                        Span::styled(
                            label,
                            bg.fg(theme.accent_cyan).add_modifier(Modifier::BOLD),
                        ),
                        Span::styled(ins, bg.fg(theme.accent_yellow)),
                        Span::styled(preview, bg.fg(theme.fg_secondary)),
                    ])
                    .style(bg),
                );
            }
            frame.render_widget(Paragraph::new(lines), ac_inner);
        }
    }

    let ops_line = Line::from(Span::styled(
        "Ops: == != > >= < <= ~ /re/ contains is_na() has_kv() in (a,b) @file:$col/$NF | and or not ()",
        Style::default().fg(theme.fg_secondary),
    ));
    frame.render_widget(Paragraph::new(ops_line), ops_area);

    let cur_rule_blank = fm
        .rules
        .get(fm.cursor)
        .is_some_and(|r| r.enabled && r.expr.trim().is_empty());
    let live_input_hint: Option<&'static str> = if fm.edit_mode == FilterEditMode::Insert {
        fm.rules.get(fm.cursor).and_then(|rule| {
            let mut end = fm.text_cursor.min(rule.expr.len());
            while end > 0 && !rule.expr.is_char_boundary(end) {
                end -= 1;
            }
            if let Some(ctx) = crate::tui::modals::inspect_at_context(&rule.expr, end) {
                match ctx {
                    crate::tui::modals::AtContext::Path { .. } => {
                        Some("Hint: pick external file — Tab/↑↓ to select (adds :$ for column)")
                    }
                    crate::tui::modals::AtContext::Sheet { .. } => {
                        Some("Hint: pick Excel sheet after '#' — Tab/↑↓ to select")
                    }
                    crate::tui::modals::AtContext::Col { raw_prefix, .. } => {
                        // Never mask explicit syntax errors like `@file:1` (missing leading `$`),
                        // `@file:$0`, or a finished `@file:$1` paired with an invalid operator (`>`).
                        let still_selecting = fm.autocomplete.is_some()
                            || raw_prefix.is_empty()
                            || matches!(raw_prefix.as_str(), "$" | "${" | "$\"");
                        if still_selecting
                            && (raw_prefix.is_empty() || raw_prefix.starts_with('$'))
                            && raw_prefix != "$0"
                        {
                            Some("Hint: select external column ($1, $NF, $colname, ${Col Name}) — Tab/↑↓")
                        } else {
                            None
                        }
                    }
                }
            } else if let Some(ref ac) = fm.autocomplete {
                use crate::tui::modals::AutocompleteKind;
                match ac.kind {
                    AutocompleteKind::Operators if !ac.items.is_empty() => {
                        Some("Hint: pick operator (==, !=, contains, in @file:$1, ~ /re/, >, <) — Tab/↑↓")
                    }
                    AutocompleteKind::CurrentCols if !ac.items.is_empty() => {
                        Some("Hint: pick column — Tab/↑↓ to select")
                    }
                    AutocompleteKind::Starters if !ac.items.is_empty() => {
                        Some("Hint: pick column or function (is_na, has_kv) — Tab/↑↓ to select")
                    }
                    AutocompleteKind::ColValues { .. } => {
                        Some("Hint: pick column value — Tab/↑↓, or type @file:$col for external file")
                    }
                    AutocompleteKind::KvKeys { is_value: false, .. } => {
                        Some("Hint: pick KV key for has_kv($col, \"key\", \"val\") — Tab/↑↓")
                    }
                    AutocompleteKind::KvKeys { is_value: true, .. } => {
                        Some("Hint: pick KV value for has_kv($col, \"key\", \"val\") — Tab/↑↓")
                    }
                    AutocompleteKind::Combinators => {
                        Some("Hint: press Enter to apply, or pick && / || to combine conditions")
                    }
                    _ => None,
                }
            } else {
                None
            }
        })
    } else {
        None
    };

    let syntax_line = match &fm.syntax_status {
        Ok(()) if let Some(err) = &fm.preview_error => Line::from(Span::styled(
            format!("Preview unavailable: {}", sanitize_single_line(err)),
            Style::default().fg(theme.accent_red),
        )),
        Ok(()) if cur_rule_blank && fm.preview_match_count.is_none() => Line::from(Span::styled(
            "Type expression (e.g. $maf > 0.05) — $ for cols, @ for file, Tab for suggestions",
            Style::default().fg(theme.fg_muted),
        )),
        Ok(()) => {
            let mut spans = vec![Span::styled(
                "Syntax: OK",
                Style::default().fg(theme.accent_green),
            )];
            if let Some(matched) = fm.preview_match_count {
                spans.push(Span::styled(
                    format!(" │ Preview: {matched} / {} rows", fm.preview_total_rows),
                    Style::default()
                        .fg(theme.accent_cyan)
                        .add_modifier(Modifier::BOLD),
                ));
            }
            if cur_rule_blank {
                spans.push(Span::styled(
                    " │ Type expression — $ for cols, @ for file",
                    Style::default().fg(theme.fg_muted),
                ));
            }
            Line::from(spans)
        }
        Err(_) if let Some(hint) = live_input_hint && fm.error_rule_idx == Some(fm.cursor) && fm.error_span.is_none() => {
            Line::from(Span::styled(hint, Style::default().fg(theme.accent_cyan)))
        }
        Err(_) if fm.error_span.is_none() && fm.edit_mode == FilterEditMode::Insert
            && fm.error_rule_idx == Some(fm.cursor) && fm.status_msg.is_none() => {
            Line::styled("Continue typing the expression…", Style::default().fg(theme.fg_muted))
        }
        Err(err) => {
            let column = fm.error_rule_idx.and_then(|idx| fm.rules.get(idx))
                .and_then(|rule| rule.expr.get(..fm.error_span.as_ref()?.start))
                .map(|prefix| {
                    let column = sanitize_single_line(prefix).width() + 1;
                    match fm.error_rule_idx {
                        Some(idx) if idx != fm.cursor => format!(" in rule {} at col {column}", idx + 1),
                        _ => format!(" at col {column}"),
                    }
                })
                .unwrap_or_default();
            Line::from(Span::styled(
                format!("Syntax Error{column}: {}", sanitize_single_line(err)),
                Style::default().fg(theme.accent_red).add_modifier(Modifier::BOLD),
            ))
        }
    };
    frame.render_widget(Paragraph::new(syntax_line), syntax_area);

    let footer_text = if let Some(ref msg) = fm.status_msg {
        Span::styled(
            sanitize_single_line(msg).into_owned(),
            Style::default().fg(theme.accent_red),
        )
    } else if fm.suspended.get(fm.cursor).is_some() && fm.edit_mode == FilterEditMode::Normal {
        Span::styled("[!] Restore the field or press S to replace this rule", Style::default().fg(theme.accent_yellow))
    } else if fm.pending_insert_ctrl_r {
        Span::styled(
            "[^r] Press Ctrl+w:insert current col  or  \":paste yanked rule",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else if let Some(pk) = fm.pending_key {
        let pending_txt = match pk {
            'd' => "[d] dd:del rule  dw/db/de/d0/d$:del text  dG:del all below",
            'c' => "[c] cc:change rule  cw/cb/ce/c0/c$:change text",
            'y' => "[y] yy:yank rule",
            'g' => "[g] gg:jump to first rule",
            'r' => "[r] <char>:replace char under cursor (Esc:cancel)",
            _ => "Pending operator… (Esc to cancel)",
        };
        Span::styled(
            pending_txt,
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        )
    } else if let Some(ref hint) = fm.hint_msg {
        Span::styled(
            sanitize_single_line(hint).into_owned(),
            Style::default().fg(theme.accent_cyan),
        )
    } else if fm.edit_mode == FilterEditMode::Insert {
        match &fm.autocomplete {
            Some(ac) if ac.items.is_empty() => Span::styled(
                "Esc:close list  Enter/^s:apply  ^w/^u:del  ^o:newRule",
                Style::default().fg(theme.accent_cyan),
            ),
            Some(ac) if ac.ambient && !ac.navigated => Span::styled(
                "Tab:accept  ↑/↓:pick  Enter/^s:apply  Esc:hide list  ^o:newRule",
                Style::default().fg(theme.accent_cyan),
            ),
            Some(_) => Span::styled(
                "Enter/Tab:accept  ↑/↓:pick  Esc:close list  ^s:apply",
                Style::default().fg(theme.accent_cyan),
            ),
            None => Span::styled(
                "Enter/^s:apply Esc:Normal | $:col @:file Tab:complete ^o:newRule ↑/↓:rule ^w/^u:del",
                Style::default().fg(theme.accent_cyan),
            ),
        }
    } else {
        Span::styled(
            "i/a/A/s/c:edit x/BS/D:del Space:toggle o:new dd:delRule ^s/Enter:apply q/Esc:cancel",
            Style::default().fg(theme.fg_muted),
        )
    };
    frame.render_widget(Paragraph::new(Line::from(footer_text)), footer_area);
}

fn display_char_width(ch: char) -> usize {
    if matches!(ch, '\t' | '\n' | '\r') {
        1
    } else if ch.is_control() {
        let code = ch as u32;
        if code <= 0xff {
            4 // `\xNN`
        } else {
            format!("\\u{{{code:x}}}").len()
        }
    } else {
        UnicodeWidthChar::width(ch).unwrap_or(0)
    }
}

fn display_str_width(s: &str) -> usize {
    s.chars().map(display_char_width).sum()
}

/// Computes a horizontal byte-slice window `(start, end, has_left, has_right)` for `s`
/// so that `cursor` (guaranteed a valid UTF-8 char boundary in `0..=s.len()`) stays visible
/// within `avail_w` display columns (reserving space for the cursor glyph and `‹`/`›` markers).
pub(crate) fn horizontal_cursor_window(s: &str, cursor: usize, avail_w: usize) -> (usize, usize, bool, bool) {
    let mut cur = cursor.min(s.len());
    while cur > 0 && !s.is_char_boundary(cur) {
        cur -= 1;
    }
    if avail_w == 0 {
        return (cur, cur, false, false);
    }

    let total_w = display_str_width(s);
    let budget = avail_w.saturating_sub(1); // reserve 1 col for Insert cursor or EOL block
    if total_w <= budget {
        return (0, s.len(), false, false);
    }

    let use_markers = avail_w > 2;
    let max_before_no_left = budget;
    let max_before_with_left = budget.saturating_sub(usize::from(use_markers));
    let inner_budget = if use_markers {
        budget.saturating_sub(2)
    } else {
        budget
    };

    let left_w = display_str_width(&s[..cur]);
    let preferred_before = if cur == s.len() {
        max_before_with_left
    } else {
        (inner_budget * 2 / 3).min(max_before_with_left)
    };

    let win_start = if left_w <= max_before_no_left && (cur == s.len() || left_w <= preferred_before) {
        0
    } else {
        let mut start = cur;
        let mut before_w = 0usize;
        for (idx, ch) in s[..cur].char_indices().rev() {
            let cw = display_char_width(ch);
            let cap = if idx == 0 {
                max_before_no_left
            } else {
                preferred_before
            };
            if before_w + cw > cap {
                break;
            }
            before_w += cw;
            start = idx;
        }
        if start > 0 {
            while start < cur {
                let Some(ch) = s[start..cur].chars().next() else {
                    break;
                };
                if display_char_width(ch) == 0 {
                    start += ch.len_utf8();
                } else {
                    break;
                }
            }
        }
        start
    };

    let has_left = use_markers && win_start > 0;
    let rem_budget = budget.saturating_sub(usize::from(has_left));

    let mut win_end = cur;
    let mut used = display_str_width(&s[win_start..cur]);
    let mut has_right = false;
    for (rel, ch) in s[cur..].char_indices() {
        let cw = display_char_width(ch);
        let abs = cur + rel;
        let ch_end = abs + ch.len_utf8();
        let need_right_marker = use_markers && ch_end < s.len();
        let limit = rem_budget.saturating_sub(usize::from(need_right_marker));
        if used + cw > limit && (abs > cur || cw > rem_budget) {
            has_right = use_markers;
            break;
        }
        used += cw;
        win_end = ch_end;
    }
    if use_markers && win_end < s.len() {
        has_right = true;
    }

    (win_start, win_end, has_left, has_right)
}

pub(crate) fn draw_cut_modal(frame: &mut Frame, area: Rect, app: &App, cut: &CutModalState, theme: Theme, modal_rows: &mut usize) {
    let modal = centered_rect(84, 82, area);
    frame.render_widget(Clear, modal);

    match cut.mode {
        CutModalMode::ChipPicker => draw_cut_chip_picker(frame, modal, app, cut, theme),
        CutModalMode::Checklist => draw_cut_checklist(frame, modal, app, cut, theme, modal_rows),
    }
}

fn estimate_word_wrapped_lines(line: &Line<'_>, width: usize) -> usize {
    if width == 0 {
        return 1;
    }
    let full: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
    let mut lines = 1usize;
    let mut cur_w = 0usize;
    for piece in full.split_inclusive(' ') {
        let pw = UnicodeWidthStr::width(piece);
        if pw == 0 {
            continue;
        }
        if cur_w > 0 && cur_w + pw > width {
            lines += 1;
            if pw > width {
                lines += (pw - 1) / width;
                cur_w = ((pw - 1) % width) + 1;
            } else {
                cur_w = pw;
            }
        } else {
            cur_w += pw;
            if cur_w > width {
                lines += (cur_w - 1) / width;
                cur_w = ((cur_w - 1) % width) + 1;
            }
        }
    }
    lines
}

fn draw_cut_chip_picker(
    frame: &mut Frame,
    modal: Rect,
    app: &App,
    cut: &CutModalState,
    theme: Theme,
) {
    let focus = if cut.query_selected { "MULTI" } else { "INPUT" };
    let title = format!(
        " Cut & Reorder Columns [{focus}] ({}/{} picked) ",
        cut.chips.len(),
        cut.items.len().max(cut.chip_candidates.len())
    );
    let border_fg = if theme.light {
        theme.accent_green
    } else {
        Color::LightGreen
    };
    let block = theme.modal_block(title, border_fg);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.height < 4 || inner.width < 12 {
        return;
    }

    let iw = inner.width.max(1) as usize;
    let trimmed_q = cut.chip_query.trim();
    let is_spec_q = crate::tui::modals::looks_like_explicit_cut_spec_for_items(trimmed_q, &cut.items);

    let prefix_str = if is_spec_q {
        "▶ Selected [Spec]: "
    } else {
        "▶ Selected: "
    };
    // Bound both rendered chip labels and query tail so long column names or long queries never
    // push the insertion cursor `█` out of the 3-line input area (UX11).
    let max_chip_w = (iw / 3).clamp(8, 22);
    let max_query_w = (iw / 2).clamp(10, 36);
    let clean_query = sanitize_single_line(&cut.chip_query);
    let display_query: String = if UnicodeWidthStr::width(clean_query.as_ref()) > max_query_w {
        let mut tail_chars: Vec<char> = Vec::new();
        let mut w = 1usize; // leading "‹"
        for ch in clean_query.chars().rev() {
            let cw = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(0);
            if w + cw > max_query_w {
                break;
            }
            w += cw;
            tail_chars.push(ch);
        }
        tail_chars.reverse();
        format!("‹{}", tail_chars.into_iter().collect::<String>())
    } else {
        clean_query.into_owned()
    };
    let cursor_str_w = 2 + UnicodeWidthStr::width(display_query.as_str()) + 2; // "│ " + query + "█ "

    // Cursor-centered sliding window so `chip_cursor` and its neighbor chips are ALWAYS visible
    // even on 138-column tables, with generous wrap slack so word-wrapping never clips the cursor.
    let chip_labels: Vec<String> = cut
        .chips
        .iter()
        .map(|&phys| {
            let lbl = cut.chip_label(phys);
            let raw = sanitize_single_line(&lbl);
            format!("[{}]", truncate_to_width(&raw, max_chip_w))
        })
        .collect();
    let max_budget = iw
        .saturating_mul(2)
        .saturating_sub(UnicodeWidthStr::width(prefix_str) + cursor_str_w + 26);
    let n = chip_labels.len();
    let cur = cut.chip_cursor.min(n);
    let (mut win_l, mut win_r) = (cur, cur);
    let mut used = 0usize;
    loop {
        let mut expanded = false;
        if win_l > 0 {
            let w = UnicodeWidthStr::width(chip_labels[win_l - 1].as_str()) + 1;
            if used + w <= max_budget || win_l == win_r {
                win_l -= 1;
                used += w;
                expanded = true;
            }
        }
        if win_r < n {
            let w = UnicodeWidthStr::width(chip_labels[win_r].as_str()) + 1;
            if used + w <= max_budget || win_l == win_r {
                win_r += 1;
                used += w;
                expanded = true;
            }
        }
        if !expanded {
            break;
        }
    }

    let mut chip_spans = vec![Span::styled(
        prefix_str,
        Style::default()
            .fg(if is_spec_q {
                theme.accent_yellow
            } else {
                theme.accent_cyan
            })
            .add_modifier(Modifier::BOLD),
    )];
    if win_l > 0 {
        chip_spans.push(Span::styled(
            format!("‹(+{win_l}) "),
            Style::default().fg(theme.fg_muted),
        ));
    }

    for slot in win_l..=win_r {
        if slot == cur {
            chip_spans.push(Span::styled(
                "│ ",
                Style::default()
                    .fg(theme.accent_yellow)
                    .add_modifier(Modifier::BOLD),
            ));
            if !display_query.is_empty() {
                let mut style = Style::default().fg(theme.fg_primary);
                if cut.query_selected {
                    style = style.add_modifier(Modifier::REVERSED | Modifier::BOLD);
                }
                chip_spans.push(Span::styled(
                    display_query.clone(),
                    style,
                ));
            }
            if !cut.query_selected {
                chip_spans.push(Span::styled("█", Style::default().fg(theme.accent_yellow)));
            }
            if let Some((_, ghost_suffix)) = cut.chip_ghost() {
                chip_spans.push(Span::styled(
                    format!("{} ", sanitize_single_line(&ghost_suffix)),
                    Style::default()
                        .fg(theme.fg_muted)
                        .add_modifier(Modifier::DIM),
                ));
            } else {
                chip_spans.push(Span::raw(" "));
            }
            if display_query.is_empty() && cut.chips.is_empty() {
                chip_spans.push(Span::styled(
                    "type column name or spec (e.g. -f 1,3 / -v col)… ",
                    Style::default()
                        .fg(theme.fg_muted)
                        .add_modifier(Modifier::DIM),
                ));
            } else if is_spec_q {
                let preview = match ex::preview_cut_spec_col_count(app, trimmed_q) {
                    Ok(ncols) => Span::styled(
                        format!("→ {ncols} cols "),
                        Style::default()
                            .fg(theme.accent_green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Err(_) => Span::styled(
                        "Tab:complete col ",
                        Style::default().fg(theme.accent_cyan),
                    ),
                };
                chip_spans.push(preview);
            }
        }
        if slot < win_r {
            let phys_col = cut.chips[slot];
            chip_spans.push(Span::styled(
                chip_labels[slot].clone(),
                Style::default()
                    .fg(theme.col_color(phys_col))
                    .bg(theme.bg_visual)
                    .add_modifier(Modifier::BOLD),
            ));
            chip_spans.push(Span::raw(" "));
        }
    }

    let right_hidden = n.saturating_sub(win_r);
    if right_hidden > 0 {
        chip_spans.push(Span::styled(
            format!("(+{right_hidden})›"),
            Style::default().fg(theme.fg_muted),
        ));
    }

    let chip_line = Line::from(chip_spans);
    let est_wrapped = estimate_word_wrapped_lines(&chip_line, iw);
    let chip_h = (est_wrapped.clamp(1, 3) as u16)
        .min(inner.height.saturating_sub(3).max(1));

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(chip_h),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

    frame.render_widget(
        Paragraph::new(chip_line).wrap(Wrap { trim: false }),
        chunks[0],
    );
    frame.render_widget(
        Paragraph::new(Line::from(Span::styled(
            "  Sel  #Orig  Column                    Samples",
            Style::default()
                .fg(theme.fg_muted)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        ))),
        chunks[1],
    );

    let list_area = chunks[2];
    if cut.chip_candidates.is_empty() {
        frame.render_widget(
            Paragraph::new(" (no matching columns — Backspace to widen query or Enter for cut spec)")
                .style(Style::default().fg(theme.fg_muted)),
            list_area,
        );
    } else {
        let vp = list_area.height as usize;
        let start = effective_list_offset(cut.chip_selected, 0, cut.chip_candidates.len(), vp);
        let mut lines = Vec::new();
        for (idx, cand) in cut
            .chip_candidates
            .iter()
            .enumerate()
            .skip(start)
            .take(vp)
        {
            let is_cur = idx == cut.chip_selected;
            let is_picked = cut.chips.contains(&cand.phys_col);
            let row_bg = if is_cur {
                Style::default().bg(theme.bg_modal_selected)
            } else {
                Style::default()
            };
            let ptr = if is_cur { ">" } else { " " };
            let chk = if is_picked { "[x]" } else { "[ ]" };
            let orig = pad_to_width(&format!("#{}", cand.phys_col + 1), 6);
            let clean_name = sanitize_single_line(&cand.insert_text);
            let unpack_src = app.table.unpack_source_name(cand.phys_col);
            let (base_name, dimmed_at) =
                split_unpack_provenance(clean_name.as_ref(), unpack_src.as_deref(), true);
            let sample = sanitize_single_line(&cand.sample_preview);
            let mut row_spans = vec![
                Span::styled(
                    format!("{ptr} {chk}  "),
                    row_bg.fg(if is_picked {
                        theme.accent_green
                    } else {
                        theme.fg_muted
                    }),
                ),
                Span::styled(format!("{orig} "), row_bg.fg(theme.fg_muted)),
            ];
            push_styled_col_label(
                &mut row_spans,
                base_name,
                dimmed_at.as_deref(),
                24,
                row_bg
                    .fg(theme.col_color(cand.phys_col))
                    .add_modifier(Modifier::BOLD),
                row_bg.fg(theme.fg_muted),
            );
            row_spans.push(Span::styled("  ", row_bg));
            row_spans.push(Span::styled(
                sample.into_owned(),
                row_bg.fg(theme.fg_secondary),
            ));
            lines.push(Line::from(row_spans).style(row_bg));
        }
        frame.render_widget(Paragraph::new(lines), list_area);
    }

    let footer = if let Some(ref msg) = cut.status_msg {
        Line::from(Span::styled(
            sanitize_single_line(msg).into_owned(),
            Style::default().fg(theme.accent_red),
        ))
    } else if cut.chip_query.is_empty() {
        Line::from(Span::styled(
            "Enter:apply  Esc:list  Tab/Space:toggle  ^u:clear  ^w/BS:del  ←→:cur  Shift+←→:reorder  ^z:undo",
            Style::default().fg(theme.fg_muted),
        ))
    } else if cut.query_selected {
        Line::from(Span::styled(
            "Tab:add next  Space:toggle  Type:new search  Enter:apply picked  →:edit  Esc:clear query",
            Style::default().fg(theme.accent_cyan),
        ))
    } else if is_spec_q {
        Line::from(Span::styled(
            "Enter:apply spec  Tab/→:complete col  ↑/↓:pick  Esc:clear  ^u:clear  ^w/BS:del",
            Style::default().fg(theme.accent_cyan),
        ))
    } else {
        Line::from(Span::styled(
            "Tab:add & keep search  Enter:add & apply  →:complete  ↑/↓:pick  Esc:clear query  ^z:undo",
            Style::default().fg(theme.fg_muted),
        ))
    };
    frame.render_widget(Paragraph::new(footer), chunks[3]);
}

fn draw_cut_checklist(
    frame: &mut Frame,
    modal: Rect,
    app: &App,
    cut: &CutModalState,
    theme: Theme,
    modal_rows: &mut usize,
) {
    let vis_count = cut.items.iter().filter(|it| it.visible).count();
    let title = format!(
        " Cut & Reorder Columns ({vis_count}/{} visible) ",
        cut.items.len()
    );
    let border_fg = if cut.editing_spec {
        theme.accent_yellow
    } else if theme.light {
        theme.accent_green
    } else {
        Color::LightGreen
    };
    let block = theme.modal_block(title, border_fg);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.height < 4 || inner.width < 12 {
        return;
    }

    let iw = inner.width.max(1) as usize;
    let cur_phys = cut.items.get(cut.cursor).map(|it| it.phys_col);
    let (top_h, chip_preview_line) = if cut.editing_spec {
        // Reserve 2 rows when editing spec: line 1 = Spec [INSERT] with ghost, line 2 = live candidates + resolved count!
        let h = if inner.height >= 6 { 2u16 } else { 1u16 };
        (h, None)
    } else {
        let mut chip_spans = vec![Span::styled(
            "Selected: ",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        )];
        let visible_items: Vec<&crate::tui::modals::CutColumnItem> =
            cut.items.iter().filter(|it| it.visible).collect();
        if visible_items.is_empty() {
            chip_spans.push(Span::styled(
                "(none — Space/+ to toggle, Tab to type-pick, A for all)",
                Style::default().fg(theme.fg_muted),
            ));
        } else {
            let max_chars = iw.saturating_mul(2).saturating_sub(14).max(20);
            let mut used = "Selected: ".len();
            let mut shown = 0usize;
            for item in &visible_items {
                let clean = sanitize_single_line(&item.name);
                let chip_txt = format!("[{clean}]");
                let w = UnicodeWidthStr::width(chip_txt.as_str()) + 1;
                if shown > 0 && used + w > max_chars {
                    break;
                }
                let is_hovered = cur_phys == Some(item.phys_col);
                let style = if is_hovered {
                    Style::default()
                        .fg(theme.col_color(item.phys_col))
                        .bg(theme.bg_visual)
                        .add_modifier(Modifier::BOLD | Modifier::UNDERLINED)
                } else {
                    Style::default()
                        .fg(theme.col_color(item.phys_col))
                        .bg(theme.bg_modal_selected)
                        .add_modifier(Modifier::BOLD)
                };
                chip_spans.push(Span::styled(chip_txt, style));
                chip_spans.push(Span::raw(" "));
                used += w;
                shown += 1;
            }
            let remaining = visible_items.len().saturating_sub(shown);
            if remaining > 0 {
                chip_spans.push(Span::styled(
                    format!("(+{remaining} more)"),
                    Style::default().fg(theme.fg_muted),
                ));
            }
        }
        let line = Line::from(chip_spans);
        let h = (estimate_word_wrapped_lines(&line, iw).clamp(1, 3) as u16)
            .min(inner.height.saturating_sub(3).max(1));
        (h, Some(line))
    };

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(top_h),
            Constraint::Length(1),
            Constraint::Min(1),
            Constraint::Length(1),
        ])
        .split(inner);

    let spec_area = chunks[0];
    let hdr_area = chunks[1];
    let list_area = chunks[2];
    let footer_area = chunks[3];

    if cut.editing_spec {
        let mut sc = cut.spec_cursor.min(cut.spec_input.len());
        while sc > 0 && !cut.spec_input.is_char_boundary(sc) {
            sc -= 1;
        }
        let spec_cands =
            crate::tui::modals::cut_spec_candidates(&cut.spec_input, sc, &app.table, app.view());
        let sel_idx = cut.spec_selected.min(spec_cands.len().saturating_sub(1));
        let spec_ghost = if sc == cut.spec_input.len() && !cut.spec_input.is_empty() {
            spec_cands.get(sel_idx).and_then(|(_, full, _)| {
                crate::tui::modals::prefix_ghost_suffix(&cut.spec_input, full).map(|(_, s)| s)
            })
        } else {
            None
        };

        let spec_prefix = "Spec [INSERT]: ";
        let prefix_w = UnicodeWidthStr::width(spec_prefix);
        let avail_w = (spec_area.width as usize).saturating_sub(prefix_w);
        let (win_start, win_end, has_left, has_right) =
            horizontal_cursor_window(&cut.spec_input, sc, avail_w);
        let spec_bg = Style::default().bg(theme.bg_modal_selected);
        let before = sanitize_single_line(&cut.spec_input[win_start..sc.max(win_start)]);
        let cursor_col = (prefix_w
            + usize::from(has_left)
            + UnicodeWidthStr::width(before.as_ref()))
        .min(u16::MAX as usize);
        if spec_area.width > 0 && spec_area.height > 0 {
            let cursor_x = spec_area
                .x
                .saturating_add(cursor_col as u16)
                .min(spec_area.x.saturating_add(spec_area.width.saturating_sub(1)));
            frame.set_cursor_position((cursor_x, spec_area.y));
        }
        let mut spans = vec![Span::styled(
            spec_prefix,
            spec_bg
                .fg(theme.accent_yellow)
                .add_modifier(Modifier::BOLD),
        )];
        if has_left {
            spans.push(Span::styled("‹", spec_bg.fg(theme.accent_yellow)));
        }
        let visible_spec = sanitize_single_line(&cut.spec_input[win_start..win_end]).into_owned();
        let used_w = prefix_w + usize::from(has_left) + UnicodeWidthStr::width(visible_spec.as_str());
        let preview = ex::diagnostic::cut_preview(app, cut.spec_input.trim());
        let input_style = if preview.is_err() {
            spec_bg.fg(theme.accent_red).add_modifier(Modifier::UNDERLINED | Modifier::BOLD)
        } else { spec_bg.fg(theme.fg_primary) };
        spans.push(Span::styled(visible_spec, input_style));
        if has_right {
            spans.push(Span::styled("›", spec_bg.fg(theme.accent_yellow)));
        } else if let Some(ref g) = spec_ghost {
            let rem_w = (spec_area.width as usize).saturating_sub(used_w);
            if rem_w > 0 {
                spans.push(Span::styled(
                    truncate_to_width(&sanitize_single_line(g), rem_w),
                    spec_bg.fg(theme.fg_muted).add_modifier(Modifier::DIM),
                ));
            }
        } else if cut.spec_input.is_empty() {
            let rem_w = (spec_area.width as usize).saturating_sub(used_w);
            if rem_w > 8 {
                spans.push(Span::styled(
                    truncate_to_width("e.g. -f 1,3,5-  or  -v col1,col2  (Tab:complete)", rem_w),
                    spec_bg.fg(theme.fg_muted).add_modifier(Modifier::DIM),
                ));
            }
        }

        let mut spec_lines = vec![Line::from(spans).style(spec_bg)];
        if spec_area.height >= 2 {
            let mut strip_spans: Vec<Span<'static>> = Vec::new();
            let trimmed = cut.spec_input.trim();
            if let Err(error) = &preview {
                strip_spans.push(Span::styled(
                    format!("✗ {}  ", sanitize_single_line(error)),
                    Style::default().fg(theme.accent_red),
                ));
            } else if !trimmed.is_empty() {
                match preview {
                    Ok(Some(ncols)) => {
                        strip_spans.push(Span::styled(
                            format!(" → {ncols} cols "),
                            Style::default()
                                .fg(theme.accent_green)
                                .add_modifier(Modifier::BOLD),
                        ));
                        strip_spans.push(Span::styled("│ ", Style::default().fg(theme.fg_muted)));
                    }
                    _ => {
                        strip_spans.push(Span::styled(
                            " … │ ",
                            Style::default().fg(theme.fg_muted),
                        ));
                    }
                }
            }
            if spec_cands.is_empty() {
                strip_spans.push(Span::styled(
                    "(no matching columns)",
                    Style::default().fg(theme.fg_muted),
                ));
            } else {
                strip_spans.push(Span::styled("Tab/↑↓: ", Style::default().fg(theme.fg_muted)));
                let mut used = strip_spans
                    .iter()
                    .map(|s| UnicodeWidthStr::width(s.content.as_ref()))
                    .sum::<usize>();
                let start_c = sel_idx.saturating_sub(2);
                for (ci, (lbl, _, _)) in spec_cands.iter().enumerate().skip(start_c).take(6) {
                    let chip = format!(" {} ", sanitize_single_line(lbl));
                    let cw = UnicodeWidthStr::width(chip.as_str()) + 1;
                    if used + cw > iw && ci > start_c {
                        break;
                    }
                    let style = if ci == sel_idx {
                        Style::default()
                            .fg(theme.accent_cyan)
                            .bg(theme.bg_visual)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(theme.fg_secondary)
                    };
                    strip_spans.push(Span::styled(chip, style));
                    strip_spans.push(Span::raw(" "));
                    used += cw;
                }
            }
            spec_lines.push(Line::from(strip_spans));
        }
        frame.render_widget(Paragraph::new(spec_lines), spec_area);
    } else if let Some(chip_line) = chip_preview_line {
        frame.render_widget(
            Paragraph::new(chip_line).wrap(Wrap { trim: false }),
            spec_area,
        );
    }

    let hdr_line = Line::from(Span::styled(
        "  Sel  $Idx   Orig   Column                    Samples",
        Style::default()
            .fg(theme.fg_muted)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
    ));
    frame.render_widget(Paragraph::new(hdr_line), hdr_area);

    let vp = list_area.height as usize;
    *modal_rows = vp.max(1);
    let start = effective_list_offset(cut.cursor, cut.scroll_offset, cut.items.len(), vp);
    let vis_range = cut.visual_range();
    let move_range = cut.moving.as_ref().map(|m| m.range);

    let mut lines = Vec::new();
    for (idx, item) in cut.items.iter().enumerate().skip(start).take(vp) {
        let is_cur = idx == cut.cursor;
        let in_move = move_range.is_some_and(|(r1, r2)| idx >= r1 && idx <= r2);
        let in_vis = vis_range.is_some_and(|(r1, r2)| idx >= r1 && idx <= r2);
        let row_bg = if in_move {
            Style::default().bg(theme.bg_visual).add_modifier(Modifier::BOLD)
        } else if in_vis {
            Style::default().bg(theme.bg_visual)
        } else if is_cur {
            Style::default().bg(theme.bg_modal_selected)
        } else {
            Style::default()
        };

        let ptr = if in_move {
            "↕"
        } else if is_cur {
            ">"
        } else {
            " "
        };
        let chk = if item.visible { "[x]" } else { "[ ]" };
        let wysiwyg = pad_to_width(&cut.wysiwyg_label(idx), 5);
        let orig = pad_to_width(&format!("(#{})", item.orig_idx_1based), 6);
        let clean_name = sanitize_single_line(&item.name);
        let (base_name, dimmed_at) =
            split_unpack_provenance(clean_name.as_ref(), item.unpack_source.as_deref(), true);
        let sample = sanitize_single_line(&item.sample_preview);
        let name_color = if item.visible {
            theme.col_color(item.phys_col)
        } else {
            theme.fg_muted
        };

        let mut row_spans = vec![
            Span::styled(
                format!("{ptr} {chk}  "),
                row_bg.fg(if item.visible {
                    theme.accent_green
                } else {
                    theme.fg_muted
                }),
            ),
            Span::styled(format!("{wysiwyg}  "), row_bg.fg(theme.accent_yellow)),
            Span::styled(format!("{orig} "), row_bg.fg(theme.fg_muted)),
        ];
        push_styled_col_label(
            &mut row_spans,
            base_name,
            dimmed_at.as_deref(),
            24,
            row_bg.fg(name_color).add_modifier(Modifier::BOLD),
            row_bg.fg(theme.fg_muted),
        );
        row_spans.push(Span::styled("  ", row_bg));
        row_spans.push(Span::styled(
            sample.into_owned(),
            row_bg.fg(theme.fg_secondary),
        ));
        lines.push(Line::from(row_spans).style(row_bg));
    }
    frame.render_widget(Paragraph::new(lines), list_area);

    let footer = if cut.cmd_active {
        let cmd_matches = crate::tui::modals::cut_cmd_matches(&cut.cmd_input);
        let ghost = cmd_matches
            .first()
            .and_then(|m| crate::tui::modals::prefix_ghost_suffix(&cut.cmd_input, m))
            .map(|(_, s)| s);
        let opts_hint = if cmd_matches.is_empty() {
            "no match (all | none | invert)".to_string()
        } else {
            format!("({})  Tab/↑↓:pick  Enter:run", cmd_matches.join(" | "))
        };
        let mut spans = vec![
            Span::styled(":", Style::default().fg(theme.accent_green)),
            Span::styled(
                sanitize_single_line(&cut.cmd_input).into_owned(),
                Style::default().fg(theme.fg_primary),
            ),
            Span::styled("█", Style::default().fg(theme.accent_green)),
        ];
        if let Some(g) = ghost {
            spans.push(Span::styled(
                g,
                Style::default()
                    .fg(theme.fg_muted)
                    .add_modifier(Modifier::DIM),
            ));
        }
        spans.push(Span::styled(
            format!("  {opts_hint}"),
            Style::default().fg(theme.fg_muted),
        ));
        Line::from(spans)
    } else if cut.search_active {
        let (matches, is_lit) = if cut.search_query.is_empty() {
            (cut.items.len(), false)
        } else {
            let matcher = crate::tui::SearchMatcher::new(&cut.search_query, false);
            let cnt = cut
                .items
                .iter()
                .filter(|it| matcher.matches(&it.name) || matcher.matches(&it.sample_preview))
                .count();
            (cnt, matcher.is_literal_fallback())
        };
        let ghost = crate::tui::modals::cut_search_ghost(cut);
        modal_search_footer_line(
            &cut.search_query,
            ghost.as_ref().map(|(_, s)| s.as_str()),
            matches,
            cut.items.len(),
            is_lit,
            "Tab/→:complete  ↑/↓:match  Enter:jump  Esc:cancel",
            theme,
        )
    } else if let Some(ref mv) = cut.moving {
        let count = mv.range.1 - mv.range.0 + 1;
        Line::from(Span::styled(
            format!(
                "↕ MOVING {count} col{}: ↑↓/jk:move  1:top  $:end  Enter/m:drop  Esc:cancel",
                if count == 1 { "" } else { "s" }
            ),
            Style::default()
                .fg(theme.accent_yellow)
                .add_modifier(Modifier::BOLD),
        ))
    } else if cut.pending_key() == Some('d') {
        Line::from(Span::styled(
            "[d] dd:cut column to register  Esc:cancel",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ))
    } else if cut.pending_g() {
        Line::from(Span::styled(
            "[g] gg:jump to first column  Esc:cancel",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ))
    } else if let Some(ref msg) = cut.status_msg {
        Line::from(Span::styled(
            sanitize_single_line(msg).into_owned(),
            Style::default().fg(theme.accent_red),
        ))
    } else if cut.editing_spec {
        Line::from(Span::styled(
            "Tab/→:complete  ↑/↓:pick col  Enter:apply spec  ^u/^w:del  Esc:back",
            Style::default().fg(theme.fg_muted),
        ))
    } else if let Some((r1, r2)) = vis_range {
        let count = r2 - r1 + 1;
        Line::from(Span::styled(
            format!(
                "[VISUAL {count} col{}] Space:toggle  +/-/~:on/off/inv  d:cut  m:move  1/$:top/end  Esc:cancel",
                if count == 1 { "" } else { "s" }
            ),
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ))
    } else {
        let find_tag = if cut.last_query.is_some() {
            "/:find n/N"
        } else {
            "/:find"
        };
        Line::from(Span::styled(
            if cut.cut_register.is_empty() {
                format!(
                    "Space:toggle  {find_tag}  S:spec  ::cmd  m:move  1/$:top/end  V:sel  u:undo  i:input  Enter:apply"
                )
            } else {
                format!(
                    "Space:toggle  {find_tag}  S:spec  p/P:paste({})  1/$:top/end  m:move  u:undo  i:input  Enter:apply",
                    cut.cut_register.len()
                )
            },
            Style::default().fg(theme.fg_muted),
        ))
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

pub(crate) fn format_stat_f64(v: f64) -> String {
    if !v.is_finite() {
        return format!("{v}");
    }
    let normalized = if v == 0.0 { 0.0 } else { v };
    let abs = normalized.abs();
    if abs > 0.0 && !(1e-3..1e6).contains(&abs) {
        format!("{normalized:.4e}")
    } else {
        format!("{normalized:.4}")
    }
}

