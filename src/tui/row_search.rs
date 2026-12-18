//! Matching across fields of one source record, in the view's field order.

use std::{
    borrow::Cow,
    ops::{Range, RangeInclusive},
};

use super::{SearchMatcher, SearchMotion};
use crate::{ops::TableView, table::DataTable};

#[derive(Default)]
pub(super) struct RecordSearch<'a> {
    cells: Vec<Cow<'a, str>>,
    text: String,
}

impl<'a> RecordSearch<'a> {
    pub(super) fn matches(
        &mut self,
        table: &'a DataTable,
        view: &TableView,
        record: usize,
        matcher: &SearchMatcher,
    ) -> bool {
        self.join(table, view, record);
        matcher.matches(&self.text)
    }

    fn join(&mut self, table: &'a DataTable, view: &TableView, record: usize) {
        table.join_row_fields(
            view.row_indices[record] as usize,
            &view.col_order,
            &mut self.cells,
            &mut self.text,
        );
    }

    /// Project non-overlapping row matches onto the relevant display fields in column order.
    pub(super) fn highlights(
        &mut self,
        table: &'a DataTable,
        view: &TableView,
        record: usize,
        matcher: &SearchMatcher,
        fields: impl Iterator<Item = (usize, usize)>,
    ) -> RecordHighlight {
        self.join(table, view, record);
        let mut wanted = fields.peekable();
        let mut shown = Vec::new();
        let mut start = 0;
        for (column, &physical) in view.col_order.iter().enumerate() {
            let Some(&(wanted_column, limit)) = wanted.peek() else {
                break;
            };
            let end = start + self.cells[physical].len();
            if column == wanted_column {
                wanted.next();
                shown.push(FieldHighlight {
                    column,
                    source: start..end,
                    visible_end: start.saturating_add(limit).min(end),
                    ranges: Vec::new(),
                });
            }
            start = end + 1;
        }

        // Keep only intersections with fields that can be rendered, even for very long records.
        let mut first = 0;
        let limit = shown.last().map_or(0, |field| field.visible_end);
        matcher.for_each_highlight(&self.text, limit, |hit| {
            while first < shown.len() && shown[first].visible_end <= hit.start {
                first += 1;
            }
            for field in shown[first..]
                .iter_mut()
                .take_while(|field| field.source.start < hit.end)
            {
                let start = hit.start.max(field.source.start);
                let end = hit.end.min(field.source.end);
                if start < end && start < field.visible_end {
                    field
                        .ranges
                        .push(start - field.source.start..end - field.source.start);
                }
            }
        });
        RecordHighlight { fields: shown }
    }

    pub(super) fn fields(
        &mut self,
        table: &'a DataTable,
        view: &TableView,
        record: usize,
        matcher: &SearchMatcher,
    ) -> Option<RangeInclusive<usize>> {
        self.join(table, view, record);
        let span = matcher.find(&self.text)?;
        let mut offset = 0;
        let mut first = None;
        let mut last = 0;
        for (i, &field) in view.col_order.iter().enumerate() {
            let end = offset + self.cells[field].len();
            // A separator contributes to the highlighted range of the field before it.
            let end_with_separator = end + usize::from(i + 1 < view.col_order.len());
            if span.start < end_with_separator || (span.start == end && span.is_empty()) {
                first.get_or_insert(i);
            }
            if offset < span.end || (offset == span.end && first == Some(i)) {
                last = i;
            }
            offset = end_with_separator;
        }
        first.map(|start| start..=last.max(start))
    }
}

struct FieldHighlight {
    column: usize,
    source: Range<usize>,
    visible_end: usize,
    ranges: Vec<Range<usize>>,
}

pub(super) struct RecordHighlight {
    fields: Vec<FieldHighlight>,
}

impl RecordHighlight {
    pub(super) fn field(&self, column: usize) -> &[Range<usize>] {
        self.fields
            .binary_search_by_key(&column, |field| field.column)
            .map_or(&[], |index| self.fields[index].ranges.as_slice())
    }
}

pub(super) fn next(
    table: &DataTable,
    view: &TableView,
    motion: SearchMotion,
    matcher: &SearchMatcher,
    stale: impl Fn() -> bool,
) -> Option<(usize, usize)> {
    let len = view.row_indices.len();
    if len == 0 {
        return None;
    }
    let header = usize::from(table.headers().is_some());
    let start = if !matches!(motion.from, super::SearchHit::Cell(_)) {
        None
    } else if view.transposed {
        motion.start.1.checked_sub(header)
    } else {
        Some(motion.start.0)
    };
    let mut scratch = RecordSearch::default();
    for offset in 0..len {
        if stale() {
            return None;
        }
        let record = match (start, motion.forward) {
            (Some(start), true) => (start.min(len - 1) + 1 + offset) % len,
            (Some(start), false) => (start.min(len - 1) + len - 1 - offset) % len,
            (None, true) => offset,
            (None, false) => len - 1 - offset,
        };
        if let Some(fields) = scratch.fields(table, view, record, matcher) {
            let field = *fields.start();
            return Some(if view.transposed {
                (field, record + header)
            } else {
                (record, field)
            });
        }
    }
    None
}

pub(super) fn count(
    table: &DataTable,
    view: &TableView,
    records: usize,
    matcher: &SearchMatcher,
    stale: impl Fn() -> bool,
) -> usize {
    let mut scratch = RecordSearch::default();
    (0..records.min(view.row_indices.len()))
        .take_while(|_| !stale())
        .filter(|&record| scratch.matches(table, view, record, matcher))
        .count()
}
