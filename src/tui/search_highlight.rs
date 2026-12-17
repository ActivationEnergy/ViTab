//! Project matched source bytes onto the text actually rendered by the table.

use std::{borrow::Cow, ops::Range};

use ratatui::{style::Style, text::Span};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::widgets::{pad_to_width, sanitize_single_line, truncate_to_width};

/// Convert sorted, non-overlapping source ranges to offsets in the sanitized cell.
pub(super) fn display_ranges(raw: &str, ranges: Vec<Range<usize>>) -> Vec<Range<usize>> {
    if ranges.is_empty() || matches!(sanitize_single_line(raw), Cow::Borrowed(_)) {
        return ranges;
    }
    let mut source = 0;
    let mut displayed = 0;
    let mut offset = |end| {
        if end > source {
            let bytes = raw.as_bytes();
            // A CRLF split by a range boundary still occupies just one display byte.
            let skip_lf = source > 0 && bytes[source - 1] == b'\r' && bytes[source] == b'\n';
            displayed += sanitize_single_line(&raw[source..end]).len() - usize::from(skip_lf);
            source = end;
        }
        displayed
    };
    ranges
        .into_iter()
        .map(|range| offset(range.start)..offset(range.end))
        .collect()
}

#[cfg(test)]
#[test]
fn display_offsets_preserve_crlf_and_escaped_controls() {
    assert_eq!(
        display_ranges("a\r\nb\tc\x1bd", vec![1..2, 2..3, 3..4, 6..7, 7..8]),
        vec![1..2, 2..2, 2..3, 5..9, 9..10]
    );
}

/// Reveal the current substitution inside a clipped cell. The byte range
/// already refers to the sanitized, partially replaced text.
pub(super) fn push_confirmation(
    spans: &mut Vec<Span<'static>>,
    text: &str,
    hit: &Range<usize>,
    width: usize,
    right: bool,
    style: Style,
    matched: Style,
) {
    let mut marker;
    let (text, hit) = if hit.is_empty() {
        marker = text.to_owned();
        marker.insert(hit.start, '▏');
        (marker.as_str(), hit.start..hit.start + '▏'.len_utf8())
    } else {
        (text, hit.clone())
    };
    let mut start = 0;
    if text.width() > width && text[..hit.end].width() >= width {
        let mut budget = width.saturating_sub(2 + text[hit.clone()].width().min(width / 2));
        start = hit.start;
        for (i, ch) in text[..start].char_indices().rev() {
            let Some(left) = budget.checked_sub(ch.width().unwrap_or(0)) else { break };
            budget = left;
            start = i;
        }
    }
    let clipped = start != 0 && width > 2;
    if clipped {
        spans.push(Span::styled("…", style));
    }
    push(spans, &text[start..], start, std::slice::from_ref(&hit),
         width - usize::from(clipped), right && !clipped, style, matched);
}

#[allow(clippy::too_many_arguments)]
pub(super) fn push(
    spans: &mut Vec<Span<'static>>,
    line: &str,
    origin: usize,
    ranges: &[Range<usize>],
    width: usize,
    right: bool,
    style: Style,
    matched: Style,
) {
    let line_width = line.width();
    let shortened = truncate_to_width(line, width);
    let clipped = line_width > width;
    let text = if clipped {
        shortened.strip_suffix('…').unwrap_or(&shortened)
    } else {
        &shortened
    };
    let leading = if right {
        width.saturating_sub(line_width)
    } else {
        0
    };
    let end = origin + text.len();
    let mut previous = 0;
    if leading != 0 {
        spans.push(Span::styled(" ".repeat(leading), style));
    }
    for range in ranges {
        let start = range.start.max(origin);
        let stop = range.end.min(end);
        if start >= stop {
            continue;
        }
        let (start, stop) = (start - origin, stop - origin);
        if previous < start {
            spans.push(Span::styled(text[previous..start].to_owned(), style));
        }
        spans.push(Span::styled(text[start..stop].to_owned(), matched));
        previous = stop;
    }
    if previous < text.len() {
        spans.push(Span::styled(text[previous..].to_owned(), style));
    }
    if clipped && width > 0 {
        // The ellipsis can signal that the actual match is in the clipped portion.
        let style = if ranges
            .iter()
            .any(|range| range.start < origin + line.len() && range.end > end)
        {
            matched
        } else {
            style
        };
        spans.push(Span::styled("…", style));
    }
    let body_width = if clipped {
        shortened.width()
    } else {
        line_width
    };
    let trailing = width.saturating_sub(leading + body_width);
    if trailing != 0 {
        spans.push(Span::styled(pad_to_width("", trailing), style));
    }
}
