//! Logical search order. The banner, header and first record all share grid row
//! zero, so a grid coordinate alone cannot identify the current match.
use super::{
    App, DataTable, SearchMatcher, SearchPreview, SearchScope, SearchState, TableFocus, TableView,
    count_data_matches, row_search, search_rank, search_step, visible_cell_of,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) enum SearchHit {
    Meta(usize),
    Header(usize),
    Cell((usize, usize)),
}

impl SearchHit {
    pub(super) fn at(cursor: (usize, usize), focus: TableFocus, line: Option<usize>) -> Self {
        match focus {
            TableFocus::MetaBanner => Self::Meta(line.unwrap_or(0)),
            TableFocus::Header => Self::Header(cursor.1),
            TableFocus::Data => Self::Cell(cursor),
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct SearchMotion {
    pub(super) scope: SearchScope,
    pub(super) start: (usize, usize),
    pub(super) forward: bool,
    pub(super) from: SearchHit,
}

impl SearchState {
    pub(super) fn motion(&self) -> SearchMotion {
        SearchMotion {
            scope: self.scope,
            start: self.origin,
            forward: self.forward,
            from: SearchHit::at(self.origin, self.origin_focus, self.origin_meta),
        }
    }

    pub(super) fn set_preview(
        &mut self,
        view_epoch: u64,
        count: usize,
        rank: usize,
        hit: Option<SearchHit>,
    ) {
        self.match_count = count;
        self.match_rank = rank;
        self.preview_pending = false;
        self.preview = Some(SearchPreview { view_epoch, hit });
    }
}

impl App {
    pub(super) fn focused_meta_line(&self) -> Option<usize> {
        let (epoch, line) = self.search_meta_line?;
        (self.table_focus == TableFocus::MetaBanner
            && epoch == self.view_epoch
            && line < self.table.meta_lines().len())
        .then_some(line)
    }

    pub(super) fn front_matcher(&self) -> Option<std::sync::Arc<SearchMatcher>> {
        if let super::Mode::Search(s) = &self.mode {
            return (s.scope == SearchScope::AllVisibleCols && !s.query.is_empty())
                .then(|| self.cached_search_matcher(&s.query, false, s.options));
        }
        let s = self.last_search.as_ref()?;
        (s.highlight_active && s.scope == SearchScope::AllVisibleCols && !s.query.is_empty())
            .then(|| self.cached_search_matcher(&s.query, false, s.options))
    }

    pub(super) fn search_hit(&self) -> SearchHit {
        SearchHit::at(self.cursor, self.table_focus, self.focused_meta_line())
    }

    pub(super) fn restore_search_origin(&mut self, state: &SearchState) {
        self.cursor = state.origin;
        self.history.set_current_cursor(self.cursor);
        self.scroll_offset = state.origin_scroll;
        self.table_focus = state.origin_focus;
        self.search_meta_line = state.origin_meta.map(|i| (self.view_epoch, i));
    }

    pub(super) fn land_search_hit(&mut self, hit: SearchHit) {
        self.search_meta_line = None;
        match hit {
            SearchHit::Meta(line) => {
                self.search_meta_line = Some((self.view_epoch, line));
                self.table_focus = TableFocus::MetaBanner;
                self.cursor.0 = 0;
            }
            SearchHit::Header(col) => {
                self.table_focus = TableFocus::Header;
                self.cursor = (0, col);
            }
            SearchHit::Cell(cursor) => {
                self.table_focus = TableFocus::Data;
                self.cursor = cursor;
            }
        }
        self.clamp_cursor_and_scroll();
    }
}

/// Prefix the grid with one slot per inspectable metadata line and one per
/// projected field name. Transpose already shows field names as cells.
struct Front<'a> {
    meta: &'a [String],
    columns: &'a [usize],
    table: &'a DataTable,
}

impl<'a> Front<'a> {
    fn new(table: &'a DataTable, view: &'a TableView) -> Self {
        Self {
            meta: table.meta_lines(),
            columns: if !view.transposed && table.headers().is_some() {
                &view.col_order
            } else {
                &[]
            },
            table,
        }
    }

    fn len(&self) -> usize {
        self.meta.len() + self.columns.len()
    }

    fn index(&self, hit: SearchHit, cols: usize) -> usize {
        match hit {
            SearchHit::Meta(i) => i,
            SearchHit::Header(col) => self.meta.len() + col,
            SearchHit::Cell((row, col)) => self.len() + row * cols + col,
        }
    }

    fn get(&self, index: usize) -> (SearchHit, &str) {
        if let Some(line) = self.meta.get(index) {
            return (SearchHit::Meta(index), line);
        }
        let col = index - self.meta.len();
        (
            SearchHit::Header(col),
            self.table.col_name(self.columns[col]).unwrap_or(""),
        )
    }
}

impl SearchMotion {
    pub(super) fn preview(
        self,
        table: &DataTable,
        view: &TableView,
        dims: (usize, usize),
        matcher: &SearchMatcher,
        stale: impl Fn() -> bool + Sync,
    ) -> (usize, usize, Option<SearchHit>) {
        let mut count =
            count_data_matches(table, view, dims, self.start.1, matcher, self.scope, &stale);
        // A miss must not force a second scan of a large body just to
        // locate a matching field name or comment.
        let hit = if count != 0 {
            self.next(table, view, dims, matcher, &stale)
        } else if self.scope == SearchScope::AllVisibleCols {
            self.next(table, view, (0, dims.1), matcher, &stale)
        } else {
            None
        };
        let mut rank = match hit {
            Some(SearchHit::Cell(cursor)) => {
                search_rank(table, view, dims.1, self.scope, cursor, matcher, &stale)
            }
            _ => 0,
        };
        if self.scope == SearchScope::AllVisibleCols {
            let front = Front::new(table, view);
            for i in 0..front.len() {
                if stale() {
                    break;
                }
                let (pos, text) = front.get(i);
                if matcher.matches(text) {
                    count += 1;
                    rank += usize::from(hit.is_some_and(|target| pos <= target));
                }
            }
        }
        (count, rank, hit)
    }

    pub(super) fn next(
        self,
        table: &DataTable,
        view: &TableView,
        (rows, cols): (usize, usize),
        matcher: &SearchMatcher,
        stale: impl Fn() -> bool,
    ) -> Option<SearchHit> {
        match self.scope {
            SearchScope::WholeRow => {
                return row_search::next(table, view, self, matcher, stale).map(SearchHit::Cell);
            }
            SearchScope::CurrentCol => {
                let col = self.start.1.min(cols.checked_sub(1)?);
                let last = rows.checked_sub(1)?;
                let start = match self.from {
                    SearchHit::Cell(_) => self.start.0.min(last),
                    _ if self.forward => last,
                    _ => 0,
                };
                for offset in 1..=rows {
                    if stale() {
                        return None;
                    }
                    let row = search_step(start, offset, rows, self.forward);
                    if matcher.matches(&visible_cell_of(table, view, row, col)) {
                        return Some(SearchHit::Cell((row, col)));
                    }
                }
                return None;
            }
            SearchScope::AllVisibleCols => {}
        }

        let front = Front::new(table, view);
        let len = front.len() + rows * cols;
        let index = front.index(self.from, cols);
        // A generated $N label is a boundary, not a searchable field.
        // An empty body has no actual cursor, so visit the first/last item.
        let start = if matches!(self.from, SearchHit::Header(_)) && front.columns.is_empty() {
            if self.forward {
                front
                    .meta
                    .len()
                    .checked_sub(1)
                    .unwrap_or_else(|| len.saturating_sub(1))
            } else {
                front.meta.len()
            }
        } else if index < len {
            index
        } else if self.forward {
            len.saturating_sub(1)
        } else {
            0
        };
        let mut cached_row = usize::MAX;
        let mut cells = Vec::new();
        for offset in 1..=len {
            if stale() {
                return None;
            }
            let index = search_step(start, offset, len, self.forward);
            let Some(body) = index.checked_sub(front.len()) else {
                let (hit, text) = front.get(index);
                if matcher.matches(text) {
                    return Some(hit);
                }
                continue;
            };
            let (row, col) = (body / cols, body % cols);
            let matched = if view.transposed || cols == 1 {
                matcher.matches(&visible_cell_of(table, view, row, col))
            } else {
                if row != cached_row {
                    table.row_cells_into(view.row_indices[row] as usize, &mut cells);
                    cached_row = row;
                }
                matcher.matches(cells[view.col_order[col]].as_ref())
            };
            if matched {
                return Some(SearchHit::Cell((row, col)));
            }
        }
        None
    }
}
