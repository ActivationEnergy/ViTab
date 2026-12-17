//! Shared TUI helpers for width-aware text, modal layout, and column labels.

use std::borrow::Cow;

use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use crate::tui::theme::Theme;

/// Style only the visible intersection of a diagnostic and an input window.
/// All ranges refer to the original UTF-8 bytes, before terminal sanitization.
pub(super) fn push_input(
    spans: &mut Vec<Span<'_>>,
    input: &str,
    visible: std::ops::Range<usize>,
    error: Option<&std::ops::Range<usize>>,
    style: Style,
    theme: Theme,
) {
    if visible.is_empty() { return; }
    let mut push = |range, style| {
        if let Some(text) = input.get(range).filter(|s: &&str| !s.is_empty()) {
            spans.push(Span::styled(sanitize_single_line(text).into_owned(), style));
        }
    };
    if let Some(error) = error {
        let start = visible.start.max(error.start);
        let end = visible.end.min(error.end);
        if start < end && input.is_char_boundary(start) && input.is_char_boundary(end) {
            push(visible.start..start, style);
            push(start..end, style.fg(theme.accent_red).add_modifier(Modifier::UNDERLINED | Modifier::BOLD));
            push(end..visible.end, style);
            return;
        }
    }
    push(visible, style);
}

/// Splits an unpacked column label into `(base, Option<dimmed_at_suffix>)`:
/// - For a conflict-renamed unpacked column (`type@attributes` or `type@attributes_2`), splits
///   before `@` so the base key stays colored and `@attributes` is rendered muted (`fg_muted`).
/// - For an unprefixed unpacked column (`gene`), appends `@attributes` when `append_provenance`
///   is true (`CutModal`, `RowDetail`) and keeps it bare when false (main-table headers).
pub(crate) fn split_unpack_provenance<'a>(
    name: &'a str,
    unpack_source: Option<&str>,
    append_provenance: bool,
) -> (&'a str, Option<String>) {
    let Some(src) = unpack_source else {
        return (name, None);
    };
    let tag = format!("@{src}");
    if let Some(at_pos) = name.rfind(&tag) {
        let after_tag = &name[at_pos + tag.len()..];
        let is_exact_or_numbered = after_tag.is_empty()
            || (after_tag.starts_with('_')
                && after_tag.len() > 1
                && after_tag[1..].bytes().all(|b| b.is_ascii_digit()));
        if is_exact_or_numbered && at_pos > 0 {
            return (&name[..at_pos], Some(name[at_pos..].to_string()));
        }
    }
    if append_provenance {
        (name, Some(tag))
    } else {
        (name, None)
    }
}

/// Pushes a width-padded column label into `spans`, styling `base` with `primary_style` and any
/// trailing `@source` provenance suffix with `muted_style` (always prioritizing `base` when narrow).
pub(crate) fn push_styled_col_label(
    spans: &mut Vec<Span<'static>>,
    base: &str,
    dimmed_suffix: Option<&str>,
    width: usize,
    primary_style: Style,
    muted_style: Style,
) {
    let clean_base = sanitize_single_line(base);
    let Some(suf) = dimmed_suffix else {
        spans.push(Span::styled(
            pad_to_width(clean_base.as_ref(), width),
            primary_style,
        ));
        return;
    };
    let clean_suf = sanitize_single_line(suf);
    let base_w = clean_base.width();
    if base_w >= width {
        spans.push(Span::styled(
            pad_to_width(clean_base.as_ref(), width),
            primary_style,
        ));
        return;
    }
    spans.push(Span::styled(clean_base.into_owned(), primary_style));
    let rem = width - base_w;
    spans.push(Span::styled(
        pad_to_width(clean_suf.as_ref(), rem),
        muted_style,
    ));
}

#[inline]
pub(crate) fn is_printable_ascii(s: &str) -> bool {
    s.bytes().all(|b| (0x20..=0x7e).contains(&b))
}

/// Sanitizes untrusted cell/title/status text for single-line terminal rendering:
/// collapses `\r`/`\n`/`\t` to spaces and escapes all other C0/DEL/C1 control characters
/// (including ESC `\x1b`, BEL `\x07`, CSI `\x9b`, OSC `\x9d`) and Unicode BiDi/zero-width
/// markers (`U+202A..=U+202E`, `U+2066..=U+2069`, `U+200B`, `U+FEFF`, etc.) as `\xNN`/`\u{...}`
/// to prevent terminal escape-sequence injection and visual column spoofing.
pub(crate) fn sanitize_single_line(s: &str) -> Cow<'_, str> {
    if is_printable_ascii(s) {
        return Cow::Borrowed(s);
    }
    if !s
        .chars()
        .any(|ch| matches!(ch, '\n' | '\r' | '\t') || crate::is_unsafe_terminal_char(ch))
    {
        return Cow::Borrowed(s);
    }
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if chars.peek() == Some(&'\n') {
                    chars.next();
                }
                out.push(' ');
            }
            '\n' | '\t' => out.push(' '),
            c if crate::is_unsafe_terminal_char(c) => {
                let code = c as u32;
                if code <= 0xff {
                    out.push_str(&format!("\\x{code:02x}"));
                } else {
                    out.push_str(&format!("\\u{{{code:x}}}"));
                }
            }
            _ => out.push(ch),
        }
    }
    Cow::Owned(out)
}

pub(crate) fn pad_to_width(s: &str, target_w: usize) -> String {
    if target_w == 0 {
        return String::new();
    }
    if is_printable_ascii(s) {
        let len = s.len();
        return if len > target_w {
            if target_w == 1 {
                "…".to_string()
            } else {
                let mut out = String::with_capacity(target_w + 2);
                out.push_str(&s[..target_w - 1]);
                out.push('…');
                out
            }
        } else if len < target_w {
            let mut out = String::with_capacity(target_w);
            out.push_str(s);
            for _ in 0..(target_w - len) {
                out.push(' ');
            }
            out
        } else {
            s.to_string()
        };
    }
    let w = s.width();
    if w > target_w {
        let mut trunc = truncate_to_width(s, target_w);
        let tw = trunc.width();
        if tw < target_w {
            trunc.push_str(&" ".repeat(target_w - tw));
        }
        trunc
    } else if w < target_w {
        format!("{s}{}", " ".repeat(target_w - w))
    } else {
        s.to_string()
    }
}

pub(crate) fn truncate_to_width(s: &str, max_w: usize) -> String {
    if max_w == 0 {
        return String::new();
    }
    if is_printable_ascii(s) {
        if s.len() <= max_w {
            return s.to_string();
        }
        if max_w == 1 {
            return "…".to_string();
        }
        let mut out = String::with_capacity(max_w + 2);
        out.push_str(&s[..max_w - 1]);
        out.push('…');
        return out;
    }
    if s.width() <= max_w {
        return s.to_string();
    }
    if max_w == 1 {
        return "…".to_string();
    }
    let limit = max_w - 1;
    let mut out = String::new();
    let mut used = 0usize;
    for ch in s.chars() {
        let cw = ch.width().unwrap_or(0);
        if used + cw > limit {
            break;
        }
        out.push(ch);
        used += cw;
    }
    out.push('…');
    out
}

pub(crate) fn wrap_to_width(s: &str, max_w: usize) -> Vec<String> {
    if max_w == 0 {
        return vec![String::new()];
    }
    let clean = sanitize_single_line(s);
    if clean.is_empty() {
        return vec![String::new()];
    }
    let mut lines = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for ch in clean.chars() {
        let cw = ch.width().unwrap_or(0);
        if cur_w > 0 && cur_w + cw > max_w {
            lines.push(std::mem::take(&mut cur));
            cur_w = 0;
        }
        cur.push(ch);
        cur_w += cw;
    }
    if !cur.is_empty() || lines.is_empty() {
        lines.push(cur);
    }
    lines
}

/// Returns `true` if `needle` is an ordered character subsequence of `haystack` (both already lowercased).
pub(crate) fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut hay = haystack.chars();
    for ch in needle.chars() {
        if !hay.any(|c| c == ch) {
            return false;
        }
    }
    true
}

pub(crate) fn centered_rect(percent_x: u16, percent_y: u16, area: Rect) -> Rect {
    let w = ((area.width as u32 * percent_x as u32) / 100)
        .max(20)
        .min(area.width as u32) as u16;
    let h = ((area.height as u32 * percent_y as u32) / 100)
        .max(8)
        .min(area.height as u32) as u16;
    Rect {
        x: area.x + (area.width.saturating_sub(w)) / 2,
        y: area.y + (area.height.saturating_sub(h)) / 2,
        width: w,
        height: h,
    }
}

pub(crate) fn effective_list_offset(
    cursor: usize,
    stored: usize,
    len: usize,
    visible_rows: usize,
) -> usize {
    if len == 0 || visible_rows == 0 {
        return 0;
    }
    let cur = cursor.min(len - 1);
    let mut offset = stored.min(cur);
    if cur >= offset + visible_rows {
        offset = cur - visible_rows + 1;
    }
    offset
}

pub(crate) fn modal_search_footer_line(
    query: &str,
    ghost: Option<&str>,
    match_count: usize,
    total_count: usize,
    is_literal_fallback: bool,
    hint: &'static str,
    theme: Theme,
) -> Line<'static> {
    let mut spans = vec![
        Span::styled(
            "/",
            Style::default()
                .fg(theme.accent_yellow)
                .add_modifier(Modifier::BOLD),
        ),
        Span::styled(
            sanitize_single_line(query).into_owned(),
            Style::default().fg(theme.fg_primary),
        ),
        Span::styled("█", Style::default().fg(theme.accent_yellow)),
    ];
    if let Some(g) = ghost
        && !g.is_empty()
    {
        spans.push(Span::styled(
            sanitize_single_line(g).into_owned(),
            Style::default()
                .fg(theme.fg_muted)
                .add_modifier(Modifier::DIM),
        ));
    }
    if !query.is_empty() {
        let count_fg = if match_count > 0 {
            theme.accent_green
        } else {
            theme.accent_red
        };
        spans.push(Span::styled(
            format!("  [{match_count}/{total_count}]"),
            Style::default().fg(count_fg).add_modifier(Modifier::BOLD),
        ));
        if is_literal_fallback {
            spans.push(Span::styled(
                " (lit)",
                Style::default().fg(theme.accent_yellow),
            ));
        }
    }
    let hint = if ghost.is_none() {
        hint.strip_prefix("Tab/→:complete  ").unwrap_or(hint)
    } else {
        hint
    };
    spans.push(Span::styled(
        format!("  {hint}"),
        Style::default().fg(theme.fg_muted),
    ));
    Line::from(spans)
}
