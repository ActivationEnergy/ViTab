//! Floating modal views for row inspection (`RowDetail`), file metadata (`MetaDetail`),
//! and side-by-side row comparison (`RowCompare`).

use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Clear, Paragraph, Wrap};
use unicode_width::UnicodeWidthStr;

use crate::table::is_na_str_for_format;
use crate::tui::theme::Theme;
use crate::tui::widgets::{
    centered_rect, effective_list_offset, modal_search_footer_line, pad_to_width,
    push_styled_col_label, sanitize_single_line, split_unpack_provenance, truncate_to_width,
    wrap_to_width,
};
use crate::tui::{App, MetaDetailState, RowCompareState, RowDetailState, SearchMatcher};

pub(super) fn format_json_value(value: &str) -> Option<std::sync::Arc<str>> {
    // Large values remain available as raw text in the horizontal inspector.
    if value.len() > 64 * 1024 {
        return None;
    }
    let value = value.trim();
    if !value.starts_with(['{', '[']) {
        return None;
    }
    let _: &serde_json::value::RawValue = serde_json::from_str(value).ok()?;
    let mut output = String::new();
    let mut depth = 0usize;
    let mut previous = None;
    let mut quoted = false;
    let mut escaped = false;
    for ch in value.chars() {
        if quoted {
            output.push(ch);
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                quoted = false;
                previous = Some(ch);
            }
            continue;
        }
        if ch.is_ascii_whitespace() {
            continue;
        }
        let closing = matches!(ch, '}' | ']');
        if closing {
            depth = depth.saturating_sub(1);
        }
        let after_open = matches!(previous, Some('{' | '['));
        if (closing && !after_open) || (!closing && (after_open || previous == Some(','))) {
            output.push('\n');
            output.extend(std::iter::repeat_n(' ', 2 * depth.min(24)));
        }
        output.push(ch);
        match ch {
            ':' => output.push(' '),
            '"' => quoted = true,
            '{' | '[' => depth += 1,
            _ => {}
        }
        previous = Some(ch);
    }
    Some(output.into())
}

fn is_expanded_sam_flag(
    row: &super::RowDetailDisplayRow,
    bio_format: crate::table::BioFormat,
    is_cur: bool,
    column: Option<usize>,
) -> bool {
    is_cur
        && column.is_none()
        && bio_format == crate::table::BioFormat::Sam
        && row.col_idx == crate::sam::FLAG_COL
        && row.kv_key.is_none()
        && !row.is_kv_header
}

fn detail_lines(
    row: &super::RowDetailDisplayRow,
    bio_format: crate::table::BioFormat,
    is_cur: bool,
    column: Option<usize>,
    width: usize,
) -> Vec<String> {
    if is_expanded_sam_flag(row, bio_format, is_cur, column) {
        return crate::sam::format_flag_detail_lines(&row.value, width);
    }
    if let Some(start) = column
        && let Some(value) = row.value.get(start..)
    {
        let text = sanitize_single_line(value);
        return vec![if start == 0 {
            truncate_to_width(&text, width)
        } else {
            format!("‹{}", truncate_to_width(&text, width.saturating_sub(1)))
        }];
    }
    if let Some(json) = &row.formatted_json {
        json.split('\n').flat_map(|line| wrap_to_width(line, width)).collect()
    } else {
        wrap_to_width(&row.value, width)
    }
}

pub(crate) fn draw_row_detail_modal(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    detail: &RowDetailState,
    theme: Theme,
    modal_rows: &mut usize,
) {
    let modal = centered_rect(86, 84, area);
    frame.render_widget(Clear, modal);

    let (non_na_fields, total_fields) = detail.field_counts();
    let display = detail.display_rows();

    let visible = app.visible_field_mask();
    let shown = visible.iter().filter(|&&v| v).count();
    let projected = app.view().col_order.len();
    let compact = modal.width < 58;
    let title = if shown < total_fields || projected != shown {
        let duplicates = if projected > shown {
            format!(" in {projected} columns")
        } else {
            String::new()
        };
        let na = if detail.hide_na { " · non-NA only" } else { "" };
        if compact && shown < total_fields {
            format!(" Row {} · {shown}/{total_fields} visible · ~ hidden{na} ", detail.row_idx + 1)
        } else {
            format!(
                " Row Detail — {shown}/{total_fields} fields visible{duplicates} · Row {} (phys #{}){na} ",
                detail.row_idx + 1,
                detail.phys_row + 1,
            )
        }
    } else if detail.hide_na {
        format!(
            " Row Detail — Row {} (phys #{}) [Non-NA only: {non_na_fields}/{total_fields} fields | Space/H:toggle NA] ",
            detail.row_idx + 1,
            detail.phys_row + 1,
        )
    } else {
        format!(
            " Row Detail — Row {} (phys #{}, {total_fields} fields, {non_na_fields} non-NA) ",
            detail.row_idx + 1,
            detail.phys_row + 1,
        )
    };
    let block = theme.modal_block(title, theme.accent_cyan);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.height < 2 || inner.width < 10 {
        return;
    }

    let control_rows = detail.row_role_control.map_or(0, |_| inner.height.saturating_sub(2).min(2));
    let chunks = Layout::vertical([Constraint::Length(control_rows), Constraint::Min(1), Constraint::Length(1)]).split(inner);
    if let Some(control) = detail.row_role_control.filter(|_| control_rows > 0) {
        frame.render_widget(
            Paragraph::new(control.lines(theme, inner.width, detail.search_active).to_vec()),
            chunks[0],
        );
    }

    let list_area = chunks[1];
    let footer_area = chunks[2];

    if display.is_empty() {
        frame.render_widget(
            Paragraph::new(" (all fields are NA — press Space or H to show all)")
                .style(Style::default().fg(theme.fg_muted)),
            list_area,
        );
    } else {
        let formatted_labels: Vec<(String, Option<String>)> = display
            .iter()
            .map(|r| {
                let clean_lbl = sanitize_single_line(&r.label);
                if r.kv_key.is_some() {
                    let branch = if r.is_last_kv { "  └─ " } else { "  ├─ " };
                    (format!("{branch}{clean_lbl}"), None)
                } else {
                    let (base, suf) =
                        split_unpack_provenance(clean_lbl.as_ref(), r.unpack_source.as_deref(), true);
                    let label = if visible[r.col_idx] {
                        base.to_string()
                    } else if compact {
                        format!("~ {base}")
                    } else {
                        format!("[hidden] {base}")
                    };
                    (label, suf)
                }
            })
            .collect();
        let max_name_w = formatted_labels
            .iter()
            .map(|(b, s)| b.width() + s.as_deref().map_or(0, UnicodeWidthStr::width))
            .max()
            .unwrap_or(8)
            .clamp(8, (list_area.width as usize / 3).max(8));
        let val_w = (list_area.width as usize).saturating_sub(max_name_w + 5).max(8);

        let vp = list_area.height as usize;
        *modal_rows = vp.max(1);
        let cursor = detail.cursor.min(display.len().saturating_sub(1));
        let mut start = effective_list_offset(cursor, detail.scroll_offset, display.len(), vp);
        while start < cursor {
            let mut used = 0usize;
            let mut cursor_fits = false;
            for (i, row) in display.iter().enumerate().take(cursor + 1).skip(start) {
                let is_cur = i == cursor;
                let horizontal = if is_cur { detail.horizontal_offset } else { None };
                let h = detail_lines(row, detail.bio_format, is_cur, horizontal, val_w)
                    .len()
                    .max(1);
                if i == cursor {
                    cursor_fits = used + h <= vp || used == 0;
                    break;
                }
                used += h;
                if used >= vp {
                    break;
                }
            }
            if cursor_fits {
                break;
            }
            start += 1;
        }

        let mut y = 0usize;
        let mut idx = start;
        while idx < display.len() && y < vp {
            let row = &display[idx];
            let is_cur = idx == detail.cursor;
            let horizontal = if is_cur { detail.horizontal_offset } else { None };
            let flag_expanded = is_expanded_sam_flag(row, detail.bio_format, is_cur, horizontal);
            let wrapped = detail_lines(row, detail.bio_format, is_cur, horizontal, val_w);
            let row_style = if is_cur {
                Style::default().bg(theme.bg_modal_selected)
            } else {
                Style::default()
            };

            let vscroll = if is_cur {
                let max_vs = if wrapped.len() > vp {
                    wrapped.len().saturating_sub(vp.saturating_sub(1).max(1))
                } else {
                    0
                };
                detail.last_max_value_scroll.set(Some(max_vs));
                detail.value_scroll.min(max_vs)
            } else {
                0
            };
            let total_wrapped = wrapped.len();

            for (sub, chunk) in wrapped.iter().enumerate().skip(vscroll) {
                if y >= vp {
                    break;
                }
                let is_first_shown = sub == vscroll;
                let prefix = if is_first_shown && is_cur {
                    if vscroll > 0 { "↑ " } else { "> " }
                } else if is_cur && y + 1 == vp && sub + 1 < total_wrapped {
                    "↓ "
                } else {
                    "  "
                };
                let val_style = if row.is_kv_header
                    || is_na_str_for_format(row.value.trim(), detail.bio_format)
                {
                    Style::default().fg(theme.fg_muted)
                } else {
                    Style::default().fg(theme.fg_primary)
                };

                let mut spans = vec![Span::styled(prefix, row_style.fg(theme.accent_cyan))];
                if is_first_shown && row.kv_key.is_some() {
                    let branch = if row.is_last_kv { "  └─ " } else { "  ├─ " };
                    let branch_w = branch.width();
                    let key_w = max_name_w.saturating_sub(branch_w);
                    spans.push(Span::styled(branch, row_style.fg(theme.fg_muted)));
                    spans.push(Span::styled(
                        pad_to_width(&sanitize_single_line(&row.label), key_w),
                        row_style.fg(theme.accent_cyan),
                    ));
                } else if is_first_shown {
                    let name_style = row_style
                        .fg(theme.col_color(row.col_idx))
                        .add_modifier(Modifier::BOLD);
                    let muted_style = row_style.fg(theme.fg_muted);
                    let (ref base, ref suf) = formatted_labels[idx];
                    push_styled_col_label(
                        &mut spans,
                        base,
                        suf.as_deref(),
                        max_name_w,
                        name_style,
                        muted_style,
                    );
                } else {
                    let name_str = if is_cur && y + 1 == vp && sub + 1 < total_wrapped {
                        let tag = format!("[{}/{} J/K]", sub + 1, total_wrapped);
                        pad_to_width(&tag, max_name_w)
                    } else {
                        " ".repeat(max_name_w)
                    };
                    let name_style = Style::default()
                        .fg(theme.col_color(row.col_idx))
                        .add_modifier(Modifier::BOLD);
                    spans.push(Span::styled(name_str, row_style.patch(name_style)));
                }
                spans.push(Span::styled(" │ ", row_style.fg(theme.fg_muted)));
                spans.push(Span::styled(chunk.clone(), row_style.patch(val_style)));
                if is_first_shown
                    && !flag_expanded
                    && let Some(ref ann) = row.annotation
                    && !ann.is_empty()
                {
                    let used = UnicodeWidthStr::width(chunk.as_str());
                    let rem = val_w.saturating_sub(used);
                    if rem >= 6 {
                        let clean_ann = sanitize_single_line(ann);
                        let shown = truncate_to_width(&clean_ann, rem.saturating_sub(3));
                        if !shown.is_empty() {
                            spans.push(Span::styled(
                                format!(" · {shown}"),
                                row_style.fg(theme.fg_muted).add_modifier(Modifier::DIM),
                            ));
                        }
                    }
                }

                let line = Line::from(spans).style(row_style);
                let r = Rect {
                    x: list_area.x,
                    y: list_area.y + y as u16,
                    width: list_area.width,
                    height: 1,
                };
                frame.render_widget(Paragraph::new(line), r);
                y += 1;
            }
            idx += 1;
        }
    }

    let footer = if detail.search_active {
        let (matches, is_lit) = if detail.search_query.is_empty() {
            (display.len(), false)
        } else {
            let matcher = crate::tui::SearchMatcher::new(&detail.search_query, false);
            let cnt = display
                .iter()
                .filter(|r| matcher.matches(&r.label) || matcher.matches(&r.value))
                .count();
            (cnt, matcher.is_literal_fallback())
        };
        let ghost = crate::tui::detail_search_ghost(&display, detail.cursor, &detail.search_query);
        modal_search_footer_line(
            &detail.search_query,
            ghost.as_ref().map(|(_, s)| s.as_str()),
            matches,
            display.len(),
            is_lit,
            "Tab/→:complete  ↑/↓:match  Enter:jump  Esc:cancel",
            theme,
        )
    } else if detail.pending_g() {
        Line::from(Span::styled(
            "[g] gg:jump to first field  Esc:cancel",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ))
    } else if let Some(ref msg) = detail.status_msg {
        let msg = super::row_roles::role_status(msg, inner.width);
        let fg = if msg.starts_with("Clipboard copy failed") {
            theme.accent_red
        } else if msg.starts_with("Pattern not found")
            || msg.starts_with("Cannot ")
            || msg.starts_with("Column is hidden")
            || msg.starts_with("Metadata includes")
            || msg.starts_with("Meta adds")
        {
            theme.accent_yellow
        } else {
            theme.accent_cyan
        };
        Line::from(Span::styled(
            sanitize_single_line(msg).into_owned(),
            Style::default().fg(fg),
        ))
    } else if detail.hide_na {
        let search_tag = if detail.last_query.is_some() {
            "/:search n/N"
        } else {
            "/:search"
        };
        Line::from(Span::styled(
            format!(
                "j/k · [/]:row · h/l:pan · w:wrap · {search_tag} · e:expand · [Non-NA: {non_na_fields}/{total_fields} Space/H] · y/Y · =/!"
            ),
            Style::default().fg(theme.accent_cyan),
        ))
    } else {
        let search_tag = if detail.last_query.is_some() {
            "/:search n/N"
        } else {
            "/:search"
        };
        Line::from(Span::styled(
            format!(
                "j/k · [/]:row · h/l:pan · w:wrap · {search_tag} · e:expand · Space/H:NA · y/Y · =/!:filter · i/cw/o · Esc"
            ),
            Style::default().fg(theme.fg_muted),
        ))
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

pub(crate) fn draw_meta_detail_modal(
    frame: &mut Frame,
    area: Rect,
    meta: &MetaDetailState,
    theme: Theme,
    modal_rows: &mut usize,
) {
    let modal = centered_rect(86, 84, area);
    frame.render_widget(Clear, modal);

    let n = meta.entries.len();
    let fmt_tag = match meta.bio_format {
        crate::table::BioFormat::Vcf => "VCF",
        crate::table::BioFormat::Sam => "SAM",
        crate::table::BioFormat::Gff => "GFF/GTF",
        crate::table::BioFormat::Bed => "BED",
        crate::table::BioFormat::NarrowPeak => "narrowPeak",
        crate::table::BioFormat::BroadPeak => "broadPeak",
        crate::table::BioFormat::BedGraph => "bedGraph",
        crate::table::BioFormat::Standard => "Table",
    };
    let mode_tag = if meta.raw_mode {
        "RAW · R:Key/Value"
    } else {
        "Key/Value · R:raw"
    };
    let line_word = if n == 1 { "line" } else { "lines" };
    let title = format!(" File metadata — {n} {line_word} ({fmt_tag} · {mode_tag}) ");
    let block = theme.modal_block(title, theme.accent_cyan);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.height < 2 || inner.width < 10 {
        return;
    }

    let control_rows = meta
        .row_role_control
        .map_or(0, |_| inner.height.saturating_sub(2).min(2));
    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([Constraint::Length(control_rows), Constraint::Min(1), Constraint::Length(1)])
        .split(inner);
    if let Some(control) = meta.row_role_control.filter(|_| control_rows > 0) {
        frame.render_widget(
            Paragraph::new(control.lines(theme, inner.width, meta.search_active).to_vec()),
            chunks[0],
        );
    }
    let list_area = chunks[1];
    let footer_area = chunks[2];

    if meta.entries.is_empty() {
        frame.render_widget(
            Paragraph::new(" (no file metadata)")
                .style(Style::default().fg(theme.fg_muted)),
            list_area,
        );
    } else {
        let total_w = list_area.width as usize;
        let max_key_w = if meta.raw_mode {
            let raw_cap = total_w.saturating_sub(6).max(1);
            n.to_string().len().max(2).min(raw_cap)
        } else {
            let max_key_cap = (total_w / 4).max(8).min(total_w.saturating_sub(8).max(1));
            meta.entries
                .iter()
                .map(|e| UnicodeWidthStr::width(sanitize_single_line(&e.key).as_ref()))
                .max()
                .unwrap_or(6)
                .clamp(6.min(max_key_cap), max_key_cap)
        };
        let val_w = total_w.saturating_sub(max_key_w + 5).max(1);

        let vp = list_area.height as usize;
        *modal_rows = vp.max(1);
        let cursor = meta.cursor.min(n.saturating_sub(1));
        let mut start = effective_list_offset(cursor, meta.scroll_offset, n, vp);
        while start < cursor {
            let mut used = 0usize;
            let mut cursor_fits = false;
            for (i, entry) in meta.entries.iter().enumerate().take(cursor + 1).skip(start) {
                let text = if meta.raw_mode {
                    entry.raw.as_str()
                } else {
                    entry.value.as_str()
                };
                let h = wrap_to_width(text, val_w).len().max(1);
                if i == cursor {
                    cursor_fits = used + h <= vp || used == 0;
                    break;
                }
                used += h;
                if used >= vp {
                    break;
                }
            }
            if cursor_fits {
                break;
            }
            start += 1;
        }

        let mut y = 0usize;
        let mut idx = start;
        while idx < n && y < vp {
            let entry = &meta.entries[idx];
            let is_cur = idx == cursor;
            let text = if meta.raw_mode {
                entry.raw.as_str()
            } else {
                entry.value.as_str()
            };
            let wrapped = wrap_to_width(text, val_w);
            let row_style = if is_cur {
                Style::default().bg(theme.bg_modal_selected)
            } else {
                Style::default()
            };

            let vscroll = if is_cur {
                let max_vs = if wrapped.len() > vp {
                    wrapped.len().saturating_sub(vp.saturating_sub(1).max(1))
                } else {
                    0
                };
                meta.last_max_value_scroll.set(Some(max_vs));
                meta.value_scroll.min(max_vs)
            } else {
                0
            };
            let total_wrapped = wrapped.len();

            for (sub, chunk) in wrapped.iter().enumerate().skip(vscroll) {
                if y >= vp {
                    break;
                }
                let is_first_shown = sub == vscroll;
                let prefix = if is_first_shown && is_cur {
                    if vscroll > 0 { "↑ " } else { "> " }
                } else if is_cur && y + 1 == vp && sub + 1 < total_wrapped {
                    "↓ "
                } else {
                    "  "
                };

                let mut spans = vec![Span::styled(prefix, row_style.fg(theme.accent_cyan))];
                if is_first_shown {
                    if meta.raw_mode {
                        let raw_num = format!("{:>max_key_w$}", idx + 1);
                        let num_s = if raw_num.len() > max_key_w {
                            truncate_to_width(&raw_num, max_key_w)
                        } else {
                            raw_num
                        };
                        spans.push(Span::styled(num_s, row_style.fg(theme.fg_muted)));
                    } else {
                        let key_color = match entry.key.to_ascii_uppercase().as_str() {
                            "INFO" => theme.accent_cyan,
                            "FORMAT" => theme.accent_green,
                            "FILTER" => theme.accent_yellow,
                            "CONTIG" => theme.accent_magenta,
                            "ALT" => theme.accent_red,
                            "#" | "##" => theme.fg_muted,
                            _ => theme.fg_primary,
                        };
                        let key_s = pad_to_width(&sanitize_single_line(&entry.key), max_key_w);
                        spans.push(Span::styled(
                            key_s,
                            row_style.fg(key_color).add_modifier(Modifier::BOLD),
                        ));
                    }
                } else {
                    let cont = if is_cur && y + 1 == vp && sub + 1 < total_wrapped {
                        let tag = format!("[{}/{} J/K]", sub + 1, total_wrapped);
                        pad_to_width(&tag, max_key_w)
                    } else {
                        " ".repeat(max_key_w)
                    };
                    spans.push(Span::styled(cont, row_style.fg(theme.fg_muted)));
                }
                spans.push(Span::styled(" │ ", row_style.fg(theme.fg_muted)));
                spans.push(Span::styled(
                    chunk.clone(),
                    row_style.fg(theme.fg_primary),
                ));

                let line = Line::from(spans).style(row_style);
                let r = Rect {
                    x: list_area.x,
                    y: list_area.y + y as u16,
                    width: list_area.width,
                    height: 1,
                };
                frame.render_widget(Paragraph::new(line), r);
                y += 1;
            }
            idx += 1;
        }
    }

    let footer = if let Some(ref edit) = meta.edit {
        let mut cur = edit.cursor.min(edit.text.len());
        while cur > 0 && !edit.text.is_char_boundary(cur) {
            cur -= 1;
        }
        let prefix = match edit.kind {
            crate::tui::MetaLineEditKind::InsertAt(_) => "ADD> ",
            crate::tui::MetaLineEditKind::Replace(_) => "EDIT> ",
        };
        let avail = (footer_area.width as usize).saturating_sub(prefix.len());
        let (win_s, win_e, left_el, right_el) =
            crate::tui::filter_cut_view::horizontal_cursor_window(&edit.text, cur, avail);
        let cur_clamped = cur.clamp(win_s, win_e);
        let mut shown = String::from(prefix);
        if left_el {
            shown.push('‹');
        }
        shown.push_str(&sanitize_single_line(&edit.text[win_s..cur_clamped]));
        shown.push('▎');
        shown.push_str(&sanitize_single_line(&edit.text[cur_clamped..win_e]));
        if right_el {
            shown.push('›');
        }
        let style = Style::default()
            .fg(theme.fg_primary)
            .bg(theme.bg_modal_selected)
            .add_modifier(Modifier::BOLD);
        Line::from(Span::styled(
            pad_to_width(&shown, footer_area.width as usize),
            style,
        ))
    } else if meta.search_active {
        let (matches, is_lit) = if meta.search_query.is_empty() {
            (n, false)
        } else {
            let matcher = SearchMatcher::new(&meta.search_query, false);
            let cnt = meta
                .entries
                .iter()
                .filter(|e| {
                    if meta.raw_mode {
                        matcher.matches(&e.raw)
                    } else {
                        matcher.matches(&e.key)
                            || matcher.matches(&e.value)
                            || matcher.matches(&e.raw)
                    }
                })
                .count();
            (cnt, matcher.is_literal_fallback())
        };
        modal_search_footer_line(
            &meta.search_query,
            crate::tui::meta_search_ghost(meta)
                .as_ref()
                .map(|(_, suffix)| suffix.as_str()),
            matches,
            n,
            is_lit,
            "Tab/→:complete  Enter:jump  Esc:cancel",
            theme,
        )
    } else if meta.pending_g() {
        Line::from(Span::styled(
            "[g] gg:jump to first entry  Esc:cancel",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ))
    } else if let Some(ref msg) = meta.status_msg {
        let fg = if msg.starts_with("Clipboard copy failed") {
            theme.accent_red
        } else if msg.starts_with("Pattern not found") {
            theme.accent_yellow
        } else {
            theme.accent_cyan
        };
        Line::from(Span::styled(
            sanitize_single_line(msg).into_owned(),
            Style::default().fg(fg),
        ))
    } else {
        let search_tag = if meta.last_query.is_some() {
            "/:search n/N"
        } else {
            "/:search"
        };
        Line::from(Span::styled(
            format!("j/k:move · J/K:scroll val · {search_tag} · R:raw · y:copy · Y:copy all · Esc/q:close"),
            Style::default().fg(theme.fg_muted),
        ))
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

pub(crate) fn draw_row_compare_modal(
    frame: &mut Frame,
    area: Rect,
    app: &App,
    cmp: &RowCompareState,
    theme: Theme,
    modal_rows: &mut usize,
) {
    let modal = centered_rect(90, 86, area);
    frame.render_widget(Clear, modal);

    let (visible, diff_count, total_count) = cmp.build_fields(&app.table);

    let title = if cmp.diff_only {
        format!(
            " Row Compare ({} rows) [Diff-only: {diff_count}/{total_count} fields | d/Space:toggle diff] ",
            cmp.phys_rows.len()
        )
    } else {
        format!(
            " Row Compare ({} rows, {diff_count}/{total_count} differing) ",
            cmp.phys_rows.len()
        )
    };
    let block = theme.modal_block(title, theme.accent_cyan);
    let inner = block.inner(modal);
    frame.render_widget(block, modal);

    if inner.height < 3 || inner.width < 16 {
        return;
    }

    let show_preview = inner.height >= 6 && !visible.is_empty();
    let (hdr_area, list_area, preview_area, footer_area) = if show_preview {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(2),
                Constraint::Length(1),
            ])
            .split(inner);
        (chunks[0], chunks[1], Some(chunks[2]), chunks[3])
    } else {
        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .split(inner);
        (chunks[0], chunks[1], None, chunks[2])
    };

    let ncols = cmp.row_labels.len().max(1);
    let inner_w = inner.width as usize;
    let seps_w = 2 + 3 * ncols; // "> " + " │ " * ncols
    let min_val_w = 3usize;
    let max_name_for_vals = inner_w.saturating_sub(seps_w + ncols * min_val_w);
    let name_w = (inner_w / 4)
        .clamp(6, 24)
        .min(max_name_for_vals.max(4));
    let val_w = inner_w
        .saturating_sub(name_w + seps_w)
        .checked_div(ncols)
        .unwrap_or(min_val_w)
        .max(min_val_w);

    let mut hdr_spans = vec![
        Span::raw("  "),
        Span::styled(
            pad_to_width("Field", name_w),
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        ),
    ];
    for (ci, lbl) in cmp.row_labels.iter().enumerate() {
        hdr_spans.push(Span::styled(" │ ", Style::default().fg(theme.fg_muted)));
        hdr_spans.push(Span::styled(
            pad_to_width(&sanitize_single_line(lbl), val_w),
            Style::default()
                .fg(theme.col_color(ci))
                .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        ));
    }
    frame.render_widget(Paragraph::new(Line::from(hdr_spans)), hdr_area);

    if visible.is_empty() {
        frame.render_widget(
            Paragraph::new(" (all fields are identical — press d or Space to show all)")
                .style(Style::default().fg(theme.fg_muted)),
            list_area,
        );
    } else {
        let vp = list_area.height as usize;
        *modal_rows = vp.max(1);
        let start = effective_list_offset(cmp.cursor, cmp.scroll_offset, visible.len(), vp);
        let mut lines = Vec::new();
        for (idx, field) in visible.iter().enumerate().skip(start).take(vp) {
            let is_cur = idx == cmp.cursor;
            let row_bg = if is_cur {
                Style::default().bg(theme.bg_modal_selected)
            } else {
                Style::default()
            };
            let ptr = if is_cur { "> " } else { "  " };
            let name_style = if field.is_diff {
                row_bg
                    .fg(theme.accent_yellow)
                    .add_modifier(Modifier::BOLD)
            } else {
                row_bg.fg(theme.col_color(field.col_idx))
            };
            let mut spans = vec![
                Span::styled(ptr, row_bg.fg(theme.accent_cyan)),
                Span::styled(
                    pad_to_width(&sanitize_single_line(&field.name), name_w),
                    name_style,
                ),
            ];
            for val in &field.values {
                spans.push(Span::styled(" │ ", row_bg.fg(theme.fg_muted)));
                let clean = sanitize_single_line(val);
                let cell_text = pad_to_width(&clean, val_w);
                let val_style = if app.table.is_na(val.trim()) && !field.is_diff {
                    row_bg.fg(theme.fg_muted)
                } else if field.is_diff {
                    row_bg
                        .fg(theme.accent_yellow)
                        .add_modifier(Modifier::BOLD)
                } else {
                    row_bg.fg(theme.fg_primary)
                };
                spans.push(Span::styled(cell_text, val_style));
            }
            lines.push(Line::from(spans).style(row_bg));
        }
        frame.render_widget(Paragraph::new(lines), list_area);
    }

    if let Some(pa) = preview_area
        && let Some(focused) = visible.get(cmp.cursor.min(visible.len().saturating_sub(1)))
    {
        let mut p_spans = vec![Span::styled(
            format!(" {}: ", sanitize_single_line(&focused.name).trim()),
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        )];
        let clean_vals: Vec<String> = focused
            .values
            .iter()
            .map(|v| sanitize_single_line(v).into_owned())
            .collect();
        // When comparing long values with a long shared prefix, jump preview near the first diff (UX10).
        let common_prefix_chars = if clean_vals.len() >= 2
            && clean_vals.iter().any(|v| v != &clean_vals[0])
        {
            let first: Vec<char> = clean_vals[0].chars().collect();
            let mut lcp = first.len();
            for other in &clean_vals[1..] {
                let matched = first
                    .iter()
                    .zip(other.chars())
                    .take_while(|(a, b)| **a == *b)
                    .count();
                lcp = lcp.min(matched);
            }
            if lcp > 24 { lcp.saturating_sub(6) } else { 0 }
        } else {
            0
        };
        for (ci, (lbl, val)) in cmp.row_labels.iter().zip(clean_vals.iter()).enumerate() {
            if ci > 0 {
                p_spans.push(Span::styled(" │ ", Style::default().fg(theme.fg_muted)));
            }
            p_spans.push(Span::styled(
                format!("{}=", sanitize_single_line(lbl)),
                Style::default().fg(theme.col_color(ci)),
            ));
            let shown = if common_prefix_chars > 0 {
                let tail: String = val.chars().skip(common_prefix_chars).collect();
                format!("…{tail}")
            } else {
                val.clone()
            };
            p_spans.push(Span::styled(shown, Style::default().fg(theme.fg_primary)));
        }
        frame.render_widget(
            Paragraph::new(Line::from(p_spans))
                .style(Style::default().bg(theme.bg_modal_selected))
                .wrap(Wrap { trim: false }),
            pa,
        );
    }

    let footer = if cmp.search_active {
        let q = cmp.search_query.as_deref().unwrap_or("");
        let (matches, is_lit) = if q.is_empty() {
            (visible.len(), false)
        } else {
            let matcher = crate::tui::SearchMatcher::new(q, false);
            let cnt = visible
                .iter()
                .filter(|f| {
                    matcher.matches(crate::tui::strip_tree_prefix(&f.name))
                        || f.values.iter().any(|v| matcher.matches(v))
                })
                .count();
            (cnt, matcher.is_literal_fallback())
        };
        let ghost = crate::tui::compare_search_ghost(&visible, cmp.cursor, q);
        modal_search_footer_line(
            q,
            ghost.as_ref().map(|(_, s)| s.as_str()),
            matches,
            visible.len(),
            is_lit,
            "Tab/→:complete  ↑/↓:match  Enter:jump  Esc:cancel",
            theme,
        )
    } else if cmp.pending_g() {
        Line::from(Span::styled(
            "[g] gg:jump to first field  Esc:cancel",
            Style::default()
                .fg(theme.accent_cyan)
                .add_modifier(Modifier::BOLD),
        ))
    } else if let Some(ref msg) = cmp.status_msg {
        let fg = if msg.starts_with("Clipboard copy failed") {
            theme.accent_red
        } else if msg.starts_with("Pattern not found") || msg.starts_with("Cannot ") {
            theme.accent_yellow
        } else {
            theme.accent_cyan
        };
        Line::from(Span::styled(
            sanitize_single_line(msg).into_owned(),
            Style::default().fg(fg),
        ))
    } else if cmp.diff_only {
        let search_tag = if cmp.last_query.is_some() {
            "/:search n/N"
        } else {
            "/:search"
        };
        Line::from(Span::styled(
            format!(
                "j/k · {search_tag} · e KV-expand · [Diff-only: {diff_count}/{total_count} d/Space] · y:TSV · M:MD · =/!"
            ),
            Style::default().fg(theme.accent_cyan),
        ))
    } else {
        let search_tag = if cmp.last_query.is_some() {
            "/:search n/N"
        } else {
            "/:search"
        };
        Line::from(Span::styled(
            format!(
                "j/k · {search_tag} · e KV-expand · d/Space:diff ({diff_count}/{total_count}) · y:TSV · M:MD · =/! · q/Esc"
            ),
            Style::default().fg(theme.fg_muted),
        ))
    };
    frame.render_widget(Paragraph::new(footer), footer_area);
}

