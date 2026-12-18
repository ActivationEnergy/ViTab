use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::time::{Duration, Instant};

use super::{
    App, Mode, SearchHit, SearchMatcher, SearchMotion, SearchOptions, grep_match_count,
};
use crate::ops::{FilterRule, OpsError, TableView};
use crate::table::DataTable;

const DEBOUNCE: Duration = Duration::from_millis(40);

#[derive(Clone, PartialEq, Eq)]
enum Query {
    Search {
        revision: u64,
        text: String,
        options: SearchOptions,
        motion: SearchMotion,
        dims: (usize, usize),
    },
    Filter { revision: u64, rules: Vec<FilterRule> },
    Grep(String, bool),
    Substitute(Arc<super::substitute::Preview>),
    Bars(Vec<usize>),
}

impl Query {
    fn for_app(app: &App) -> Option<Self> {
        match &app.mode {
            Mode::Search(state) if state.preview_pending => Some(Self::Search {
                revision: state.preview_revision,
                text: state.query.clone(),
                options: state.options,
                motion: state.motion(),
                dims: app.visible_dims(),
            }),
            Mode::FilterModal(state)
                if state.syntax_status.is_ok()
                    && state.preview_match_count.is_none()
                    && state.preview_error.is_none()
                    && app.background_filter_preview(&state.rules) =>
            {
                let rules: Vec<_> = state
                    .rules
                    .iter()
                    .filter(|rule| rule.enabled && !rule.expr.trim().is_empty())
                    .cloned()
                    .collect();
                (!rules.is_empty()).then_some(Self::Filter {
                    revision: state.preview_revision,
                    rules: super::modals::normalized_filter_rules(rules),
                })
            }
            Mode::Command(state) if !state.history_search => {
                if let Ok(Some(preview)) = app.substitute_preview(&state.input) {
                    return Some(Self::Substitute(preview));
                }
                if !app.background_search_preview() {
                    return None;
                }
                let (text, force_ci) = super::ex::preview_grep_pattern(&state.input)?;
                Some(Self::Grep(text.to_owned(), force_ci))
            }
            Mode::Normal
                if app.show_bars
                    && app.background_search_preview()
                    && !app.view().transposed
                    && !app.view().wrap =>
            {
                let columns = app.bar_stats_cache.borrow_mut().missing_columns(app);
                (!columns.is_empty()).then_some(Self::Bars(columns))
            }
            _ => None,
        }
    }
}

struct Job {
    version: u64,
    table: DataTable,
    view: TableView,
    query: Query,
}

enum ResultValue {
    Search(usize, usize, Option<SearchHit>),
    Cancelled,
    Filter(Result<usize, OpsError>),
    Grep(String, usize, bool),
    Substitute(Arc<super::substitute::Preview>, super::substitute::MatchSummary),
    Bars(Vec<(usize, Option<super::grid::ColBarStats>)>),
}

pub(super) struct Worker {
    input: Sender<Job>,
    output: Receiver<(u64, ResultValue)>,
    version: Arc<AtomicU64>,
    current: Option<(u64, Query)>,
    due: Option<Instant>,
    busy: bool,
}

impl Worker {
    pub(super) fn start() -> std::io::Result<Self> {
        let (input, requests) = mpsc::channel::<Job>();
        let (results, output) = mpsc::channel();
        let version = Arc::new(AtomicU64::new(0));
        let latest = Arc::clone(&version);
        std::thread::Builder::new()
            .name("vitab-preview".into())
            .spawn(move || {
                while let Ok(Job {
                    version,
                    table,
                    view,
                    query,
                }) = requests.recv()
                {
                    let stale = || latest.load(Ordering::Relaxed) != version;
                    let value = match query {
                        Query::Search {
                            revision: _,
                            text,
                            options,
                            motion,
                            dims,
                        } => {
                            let matcher = SearchMatcher::with_options(&text, false, options);
                            let (count, rank, hit) = motion.preview(&table, &view, dims, &matcher, stale);
                            ResultValue::Search(count, rank, hit)
                        }
                        Query::Filter { rules, .. } => {
                            match view.preview_filter_count(&table, &rules, Some(&stale)) {
                                Err(OpsError::Expr(crate::expr::ExprError::PreviewCancelled)) => {
                                    ResultValue::Cancelled
                                }
                                result => ResultValue::Filter(result),
                            }
                        }
                        Query::Grep(text, force_ci) => {
                            let (count, literal) =
                                grep_match_count(&table, &view, &text, force_ci, stale);
                            ResultValue::Grep(format!("{force_ci}:{text}"), count, literal)
                        }
                        Query::Substitute(query) => match query.summarize(&table, &view, stale) {
                            Some(summary) => ResultValue::Substitute(query, summary),
                            None => ResultValue::Cancelled,
                        },
                        Query::Bars(columns) => ResultValue::Bars(
                            columns
                                .into_iter()
                                .take_while(|_| !stale())
                                .map(|col| (col, super::grid::col_bar_stats(&table, &view, col)))
                                .collect(),
                        ),
                    };
                    if results.send((version, value)).is_err() {
                        break;
                    }
                }
            })?;
        Ok(Self {
            input,
            output,
            version,
            current: None,
            due: None,
            busy: false,
        })
    }

    pub(super) fn invalidate(&mut self) {
        self.version.fetch_add(1, Ordering::Relaxed);
        self.current = None;
        self.due = None;
    }

    pub(super) fn tick(&mut self, app: &mut App) -> bool {
        if !app.background_previews {
            return false;
        }
        let current = Query::for_app(app).map(|query| (app.view_epoch, query));
        if current != self.current {
            self.version.fetch_add(1, Ordering::Relaxed);
            self.due = current.as_ref().map(|_| Instant::now() + DEBOUNCE);
            self.current = current;
        }

        let mut changed = false;
        let result = match self.output.try_recv() {
            Ok(message) => Some(message),
            Err(mpsc::TryRecvError::Empty) => None,
            Err(mpsc::TryRecvError::Disconnected) => return self.disable(app),
        };
        if let Some((version, result)) = result {
            self.busy = false;
            if version == self.version.load(Ordering::Relaxed) {
                match (result, &mut app.mode) {
                    (ResultValue::Search(count, rank, hit), Mode::Search(state)) => {
                        state.set_preview(app.view_epoch, count, rank, hit);
                        // Scheduling a preview already restored the origin.
                        if let Some(hit) = hit {
                            app.land_search_hit(hit);
                        }
                        changed = true;
                    }
                    (ResultValue::Filter(result), Mode::FilterModal(state)) => {
                        state.set_preview_result(result);
                        changed = true;
                    }
                    (ResultValue::Grep(key, count, literal), Mode::Command(_)) => {
                        app.ex_live_caches.borrow_mut().grep_preview =
                            Some((app.view_epoch, key, count, literal));
                        changed = true;
                    }
                    (ResultValue::Substitute(query, summary), Mode::Command(_)) => {
                        app.ex_live_caches.borrow_mut().substitute_result =
                            Some((app.view_epoch, query, summary));
                        changed = true;
                    }
                    (ResultValue::Bars(stats), Mode::Normal) => {
                        app.bar_stats_cache.borrow_mut().store(app, stats);
                        changed = true;
                    }
                    _ => {}
                }
            }
        }

        if !self.busy
            && self.due.is_some_and(|due| due <= Instant::now())
            && let Some((_, query)) = &self.current
        {
            self.due = None;
            self.busy = self
                .input
                .send(Job {
                    version: self.version.load(Ordering::Relaxed),
                    table: app.table.preview_snapshot(),
                    view: app.view().clone(),
                    query: query.clone(),
                })
                .is_ok();
            if !self.busy {
                return self.disable(app);
            }
        }
        changed
    }

    fn disable(&mut self, app: &mut App) -> bool {
        self.busy = false;
        self.due = None;
        self.current = None;
        app.background_previews = false;
        match &mut app.mode {
            Mode::Search(state) => state.preview_pending = false,
            Mode::FilterModal(state) => {
                state.preview_error = Some("Background preview stopped. Apply to evaluate the current rules.".into());
            }
            _ => {}
        }
        app.status_msg = Some("Background preview stopped. Commands are still available.".into());
        true
    }

    pub(super) fn pending(&self) -> bool {
        self.busy || self.due.is_some()
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.version.fetch_add(1, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::{Terminal, backend::TestBackend};

    #[test]
    fn switching_to_whole_row_rejects_late_per_cell_preview() {
        let (input, requests) = mpsc::channel();
        let (results, output) = mpsc::channel();
        let mut worker = Worker {
            input, output, version: Arc::new(AtomicU64::new(0)), current: None,
            due: None, busy: false,
        };
        let table = DataTable::from_owned(
            Some(vec!["kind".into(), "event".into()]),
            (0..4000).map(|i| if i == 100 {
                vec!["somatic".into(), "homozygous".into()]
            } else { vec!["other".into(), "other".into()] }).collect(), b'\t', None,
        );
        let mut app = App::new(table, None, None);
        app.background_previews = true;
        let key = |code| KeyEvent::new(code, KeyModifiers::NONE);
        for ch in "/soma.*homo".chars() {
            app.handle_key(key(KeyCode::Char(ch)));
        }
        worker.tick(&mut app);
        worker.due = Some(Instant::now());
        worker.tick(&mut app);
        let original = requests.try_recv().unwrap();

        app.handle_key(key(KeyCode::Up));
        app.handle_key(key(KeyCode::Right));
        app.handle_key(key(KeyCode::Enter));
        results.send((original.version, ResultValue::Search(0, 0, None))).unwrap();
        assert!(!worker.tick(&mut app));
        assert!(matches!(&app.mode, Mode::Search(s) if s.scope == super::super::SearchScope::WholeRow && s.preview_pending));
        app.handle_key(key(KeyCode::Enter));
        assert_eq!(app.cursor, (100, 0));
    }

    #[test]
    fn disconnected_worker_releases_pending_search_for_normal_confirmation() {
        let (input, _requests) = mpsc::channel();
        let (results, output) = mpsc::channel();
        let mut worker = Worker {
            input, output, version: Arc::new(AtomicU64::new(0)), current: None,
            due: None, busy: true,
        };
        let table = DataTable::from_owned(
            Some(vec!["name".into()]), (0..4_000).map(|i| vec![if i == 3999 { "last" } else { "first" }.into()]).collect(),
            b'\t', None,
        );
        let mut app = App::new(table, None, None);
        app.background_previews = true;
        for ch in "/last".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        assert!(matches!(&app.mode, Mode::Search(state) if state.preview_pending));
        drop(results);
        assert!(worker.tick(&mut app));
        assert!(!worker.pending());
        assert!(!app.background_previews);
        app.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(app.cursor, (3999, 0));
    }

    #[test]
    fn a_late_substitution_count_cannot_reveal_an_old_match() {
        let (input, requests) = mpsc::channel();
        let (results, output) = mpsc::channel();
        let mut worker = Worker {
            input, output, version: Arc::new(AtomicU64::new(0)), current: None,
            due: None, busy: false,
        };
        let table = DataTable::from_owned(
            Some(vec!["name".into()]), vec![vec!["A".into()], vec!["AX".into()]], b'\t', None,
        );
        let mut app = App::new(table, None, None);
        app.background_previews = true;
        for ch in ":%s/A".chars() {
            app.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        worker.tick(&mut app);
        worker.due = Some(Instant::now());
        worker.tick(&mut app);
        let original = requests.try_recv().unwrap();
        let Query::Substitute(query) = original.query else { panic!("substitution job"); };
        let summary = query.summarize(&original.table, &original.view, || false).unwrap();

        app.handle_key(KeyEvent::new(KeyCode::Char('X'), KeyModifiers::NONE));
        results.send((original.version, ResultValue::Substitute(query, summary))).unwrap();
        assert!(!worker.tick(&mut app));
        assert!(app.ex_live_caches.borrow().substitute_result.is_none());
        assert_eq!(app.cursor, (0, 0));
    }

    #[test]
    fn bar_preview_uses_columns_from_the_current_render() {
        let table = DataTable::from_owned(
            Some(vec!["first_value".into(), "second_value".into()]),
            (0..8_000).map(|_| vec!["1".into(), "2".into()]).collect(),
            b'\t',
            None,
        );
        let mut app = App::new(table, None, None);
        app.show_bars = true;
        app.background_previews = true;
        let mut wide = Terminal::new(TestBackend::new(80, 12)).unwrap();
        wide.draw(|frame| super::super::render::draw(frame, &app)).unwrap();
        assert!(matches!(Query::for_app(&app), Some(Query::Bars(cols)) if cols == [0, 1]));

        let mut narrow = Terminal::new(TestBackend::new(7, 12)).unwrap();
        narrow.draw(|frame| super::super::render::draw(frame, &app)).unwrap();
        assert!(Query::for_app(&app).is_none());
    }

    #[test]
    fn reopening_the_same_filter_draft_rejects_its_previous_preview() {
        let (input, requests) = mpsc::channel();
        let (results, output) = mpsc::channel();
        let mut worker = Worker {
            input,
            output,
            version: Arc::new(AtomicU64::new(0)),
            current: None,
            due: None,
            busy: false,
        };
        let table = DataTable::from_owned(Some(vec!["name".into()]), vec![vec!["a".into()]], b'\t', None);
        let mut app = App::new(table, None, None);
        app.background_previews = true;
        let draft = "$name in @\"list.tsv\":$name";
        app.open_filter_modal(Some(draft.into()));
        worker.tick(&mut app);
        worker.due = Some(Instant::now());
        worker.tick(&mut app);
        let first = requests.try_recv().unwrap();

        app.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
        app.open_filter_modal(Some(draft.into()));
        results.send((first.version, ResultValue::Filter(Ok(1)))).unwrap();
        assert!(!worker.tick(&mut app));
        assert!(matches!(&app.mode, Mode::FilterModal(state) if state.preview_match_count.is_none()));

        worker.due = Some(Instant::now());
        worker.tick(&mut app);
        let second = requests.try_recv().unwrap();
        assert_ne!(first.version, second.version);
        results.send((second.version, ResultValue::Filter(Ok(0)))).unwrap();
        assert!(worker.tick(&mut app));
        assert!(matches!(&app.mode, Mode::FilterModal(state) if state.preview_match_count == Some(0)));
    }

    #[test]
    fn missing_filter_list_reports_the_error_and_apply_can_retry() {
        let dir = std::env::temp_dir().join(format!("vitab-preview-list-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let list = dir.join("names.tsv");
        let table = DataTable::from_owned(Some(vec!["name".into()]), vec![vec!["a".into()]], b'\t', None);
        let mut app = App::new(table, None, None);
        app.background_previews = true;
        let mut worker = Worker::start().unwrap();
        app.open_filter_modal(Some(format!("$name in @\"{}\":$name", list.display())));
        worker.tick(&mut app);
        worker.due = Some(Instant::now());

        let deadline = Instant::now() + Duration::from_secs(3);
        let message = loop {
            worker.tick(&mut app);
            if let Mode::FilterModal(state) = &app.mode
                && let Some(error) = &state.preview_error
            {
                assert!(state.syntax_status.is_ok());
                assert_eq!(state.preview_match_count, None);
                break error.clone();
            }
            assert!(Instant::now() < deadline, "missing list error was not displayed");
            std::thread::sleep(Duration::from_millis(5));
        };
        assert!(message.contains("failed to read list file"), "{message}");
        assert!(message.contains("names.tsv"), "{message}");
        assert!(Query::for_app(&app).is_none());

        let enter = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
        app.handle_key(enter);
        assert!(matches!(&app.mode, Mode::FilterModal(state) if state.syntax_status.is_ok()
            && state.preview_error.is_some()));
        assert!(app.view().filter_rules.is_empty());
        std::fs::write(&list, "name\na\n").unwrap();
        app.handle_key(enter);
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(matches!(app.mode, Mode::Normal));
        assert_eq!(app.view().row_indices.as_ref(), &[0]);
        assert_eq!(app.view().file_list_snapshots.len(), 1);
    }

    #[test]
    fn background_and_immediate_search_agree_on_front_matter() {
        use super::super::TableFocus;
        let source = format!("## test\n## needle in a note\nid\tneedle\n{}", "1\tother\n".repeat(2500));
        let table = DataTable::from_reader(source.as_bytes(), false, Default::default()).unwrap();
        for immediate in [true, false] {
            let mut app = App::new(table.preview_snapshot(), None, None);
            app.background_previews = true;
            let mut worker = Worker::start().unwrap();
            let plain = |code| KeyEvent::new(code, KeyModifiers::NONE);
            for ch in "?needle".chars() { app.handle_key(plain(KeyCode::Char(ch))); }
            if !immediate {
                let deadline = Instant::now() + Duration::from_secs(3);
                while matches!(&app.mode, Mode::Search(s) if s.preview_pending) {
                    worker.tick(&mut app);
                    assert!(Instant::now() < deadline);
                    std::thread::sleep(Duration::from_millis(5));
                }
                assert!(matches!(&app.mode, Mode::Search(s) if (s.match_rank, s.match_count) == (2, 2)));
                assert_eq!(app.table_focus, TableFocus::Header);
            }
            app.handle_key(plain(KeyCode::Enter));
            assert_eq!((app.table_focus, app.cursor), (TableFocus::Header, (0, 1)));
            app.handle_key(plain(KeyCode::Char('n')));
            assert_eq!(app.focused_meta_line(), Some(1));
        }
    }

    #[test]
    fn cancelled_preview_cannot_update_a_new_search() {
        let table = DataTable::from_owned(
            Some(vec!["value".into()]),
            (0..8_000)
                .map(|i| vec![if i == 0 { "needle" } else { "other" }.into()])
                .collect(),
            b'\t',
            None,
        );
        let mut app = App::new(table, None, None);
        app.background_previews = true;
        let mut worker = Worker::start().unwrap();
        let plain = |key| KeyEvent::new(key, KeyModifiers::NONE);
        app.handle_key(plain(KeyCode::Char('/')));
        app.handle_key(plain(KeyCode::Char('o')));
        assert!(!worker.tick(&mut app));
        worker.due = Some(Instant::now());
        assert!(!worker.tick(&mut app));
        assert!(worker.busy);

        let interrupt = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
        assert_eq!(app.handle_key(interrupt), super::super::AppAction::Continue);
        assert!(matches!(app.mode, Mode::Normal));
        app.handle_key(plain(KeyCode::Char('/')));
        app.handle_key(plain(KeyCode::Char('n')));

        let deadline = Instant::now() + Duration::from_secs(3);
        loop {
            worker.tick(&mut app);
            if matches!(&app.mode, Mode::Search(state) if !state.preview_pending) {
                break;
            }
            assert!(Instant::now() < deadline, "preview did not complete");
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(matches!(&app.mode, Mode::Search(state) if state.match_count == 1));
        assert_eq!(app.handle_key(interrupt), super::super::AppAction::Continue);
        assert_eq!(app.handle_key(interrupt), super::super::AppAction::Continue);
        assert_eq!(app.handle_key(interrupt), super::super::AppAction::Quit);
    }
}
