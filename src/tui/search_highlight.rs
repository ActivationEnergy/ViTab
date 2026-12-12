//! Project matched source bytes onto the text actually rendered by the table.

use std::{borrow::Cow, ops::Range};

use ratatui::{style::Style, text::Span};
use unicode_width::UnicodeWidthStr;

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
