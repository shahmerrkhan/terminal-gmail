//! The search bar's state and words. The bar sits at the top of the list
//! while a search is open. Its results are held in memory (the view
//! `View::Search`), 50 at a time. Nothing here logs, and the typed query is
//! never put in a log, a hint or an error.

use std::sync::{Arc, Mutex, MutexGuard};

use crate::store::threads::{ThreadRow, View};

/// How many results one load brings.
pub const PAGE: usize = crate::search::run::PAGE;

/// What the search machinery answered. The screen loop builds it from the
/// index; a test builds it by hand.
pub enum Reply {
    /// No index here (tests, or it could not be built).
    Off,
    /// The index is still being built, this far along (whole percent).
    Building(u8),
    Rows {
        rows: Vec<ThreadRow>,
        took_ms: u64,
        /// The fixed name of an operator only Gmail can answer, if one was
        /// typed.
        unavailable: Option<&'static str>,
    },
    /// The query could not be read.
    Unreadable,
    /// The store could not be read.
    Failed,
}

/// The result rows, shared by the screen and the source that answers for
/// `View::Search`.
#[derive(Clone, Default)]
pub struct ResultsHandle(Arc<Mutex<Vec<ThreadRow>>>);

impl ResultsHandle {
    fn lock(&self) -> MutexGuard<'_, Vec<ThreadRow>> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn rows(&self) -> Vec<ThreadRow> {
        self.lock().clone()
    }

    pub fn len(&self) -> usize {
        self.lock().len()
    }

    pub fn is_empty(&self) -> bool {
        self.lock().is_empty()
    }

    pub fn set(&self, rows: Vec<ThreadRow>) {
        *self.lock() = rows;
    }

    pub fn extend(&self, rows: Vec<ThreadRow>) {
        self.lock().extend(rows);
    }
}

/// Where the keys go.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    /// Typing into the bar.
    Bar,
    /// On the result rows (the usual list keys).
    List,
}

/// What the last look at the index said, besides rows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Note {
    None,
    Indexing(u8),
    Off,
    Unreadable,
    Failed,
    Unavailable(&'static str),
}

pub struct Bar {
    pub text: String,
    pub focus: Focus,
    /// The view to go back to on Esc.
    pub back: View,
    /// The last page came back full, so there may be more.
    pub more: bool,
    pub took_ms: Option<u64>,
    pub note: Note,
    /// A query was run and answered (so no rows means "No matches").
    pub ran: bool,
}

impl Bar {
    pub fn new(back: View) -> Self {
        Self {
            text: String::new(),
            focus: Focus::Bar,
            back,
            more: false,
            took_ms: None,
            note: Note::None,
            ran: false,
        }
    }
}

/// The line right of the typed text: the count, the time, and the notes.
/// "50+" while a full page came back, the exact number otherwise.
pub fn info(shown: usize, bar: &Bar, partial: bool) -> String {
    let mut parts: Vec<String> = Vec::new();
    if bar.ran && shown > 0 {
        let plus = if bar.more { "+" } else { "" };
        parts.push(format!(
            "{shown}{plus} {}",
            if shown == 1 && !bar.more {
                "result"
            } else {
                "results"
            }
        ));
    }
    if bar.ran
        && let Some(ms) = bar.took_ms
    {
        parts.push(format!("{ms} ms"));
    }
    if partial {
        parts.push("partial".into());
    }
    match bar.note {
        Note::Indexing(percent) => parts.push(format!("indexing {percent}%")),
        Note::Unavailable(name) => parts.push(format!("{name} needs Gmail")),
        _ => {}
    }
    parts.join("  |  ")
}

/// The words in the list when there are no rows.
pub fn empty_words(bar: &Bar) -> &'static str {
    if bar.text.trim().is_empty() {
        return "Type to search. Enter goes to the results, Esc closes.";
    }
    match bar.note {
        Note::Indexing(_) => "Getting your mail ready to search...",
        Note::Off => "Search is not available.",
        Note::Unreadable => "Can't read that search.",
        Note::Failed => "Could not search the saved mail.",
        _ => "No matches",
    }
}

#[cfg(test)]
mod tests {
    use super::super::app::tests::{Fake, app, ctrl, key, row};
    use super::super::app::{Action, App, Input, RowSource};
    use super::super::trash::TrashSource;
    use super::*;
    use crate::store::StoreError;
    use crate::store::conversation::MessageHead;
    use crate::store::queue::Change;
    use crate::sync::runner::SyncStatus;
    use crossterm::event::KeyCode;
    use std::cell::{Cell, RefCell};
    use std::time::Instant;

    /// The inbox in `Fake`, and a search answered from `found`: the text
    /// "none" finds nothing, "bad" cannot be read, and anything else finds
    /// all of `found`. While `building` holds a percent, the index is still
    /// being built.
    struct World {
        fake: Fake,
        found: Vec<ThreadRow>,
        building: Cell<Option<u8>>,
        queued: RefCell<Vec<Change>>,
    }

    impl World {
        fn new(found: u64) -> Self {
            Self {
                fake: Fake::new(5),
                found: (1..=found).rev().map(|i| row(i, i as i64)).collect(),
                building: Cell::new(None),
                queued: RefCell::new(Vec::new()),
            }
        }

        fn find(&self, text: &str, skip: usize, limit: usize) -> Reply {
            if let Some(percent) = self.building.get() {
                return Reply::Building(percent);
            }
            match text {
                "bad" => Reply::Unreadable,
                "none" => Reply::Rows {
                    rows: Vec::new(),
                    took_ms: 1,
                    unavailable: None,
                },
                _ => Reply::Rows {
                    rows: self.found.iter().skip(skip).take(limit).cloned().collect(),
                    took_ms: 3,
                    unavailable: None,
                },
            }
        }
    }

    impl RowSource for World {
        fn count(&self, view: &View) -> Result<usize, StoreError> {
            self.fake.count(view)
        }
        fn page(&self, v: &View, o: usize, l: usize) -> Result<Vec<ThreadRow>, StoreError> {
            self.fake.page(v, o, l)
        }
        fn thread(&self, v: &View, id: u64) -> Result<Option<ThreadRow>, StoreError> {
            self.fake.thread(v, id)
        }
        fn position(&self, v: &View, key: (i64, i64)) -> Result<usize, StoreError> {
            self.fake.position(v, key)
        }
        fn conversation(&self, _: u64) -> Result<Vec<MessageHead>, StoreError> {
            Ok(vec![MessageHead {
                gm_msgid: 1,
                ..MessageHead::default()
            }])
        }
        fn queue(&self, _: &[u64], change: Change, _: i64, _: bool) -> Result<(), StoreError> {
            self.queued.borrow_mut().push(change);
            Ok(())
        }
    }

    fn press(app: &mut App, src: &dyn RowSource, input: Input) -> Action {
        app.handle(input, Instant::now(), src)
    }

    fn type_text(app: &mut App, src: &dyn RowSource, text: &str) {
        for c in text.chars() {
            press(app, src, key(KeyCode::Char(c)));
        }
    }

    fn bar_info(app: &App) -> String {
        info(app.total(), app.search_bar().unwrap(), app.search_partial())
    }

    fn open(world: &World) -> App {
        app(&world.fake, 20)
    }

    #[test]
    fn search_slash_opens_the_bar() {
        let world = World::new(3);
        let mut app = open(&world);
        let find = |t: &str, s, l| world.find(t, s, l);
        let src = TrashSource::new(&world, app.trash()).with_search(app.results(), &find);
        assert!(app.search_bar().is_none());
        press(&mut app, &src, key(KeyCode::Char('/')));
        let bar = app.search_bar().expect("the bar is open");
        assert_eq!(bar.focus, Focus::Bar);
        // Keys are typed into the bar, not taken as list keys.
        type_text(&mut app, &src, "jq");
        assert_eq!(app.search_bar().unwrap().text, "jq");
        assert_eq!(app.selected(), 0);
    }

    #[test]
    fn search_typing_shows_results() {
        let world = World::new(3);
        let mut app = open(&world);
        let find = |t: &str, s, l| world.find(t, s, l);
        let src = TrashSource::new(&world, app.trash()).with_search(app.results(), &find);
        press(&mut app, &src, key(KeyCode::Char('/')));
        assert_eq!(app.total(), 0);
        type_text(&mut app, &src, "a");
        assert_eq!(app.total(), 3);
        assert_eq!(app.row(0).map(|r| r.gm_thrid), Some(3));
        let line = bar_info(&app);
        assert!(line.contains("3 results"), "{line}");
        assert!(line.contains("3 ms"), "{line}");
        // Backspace and Ctrl-U search again.
        press(&mut app, &src, key(KeyCode::Backspace));
        assert_eq!(app.total(), 0);
        type_text(&mut app, &src, "ab");
        press(&mut app, &src, ctrl('u'));
        assert_eq!(app.search_bar().unwrap().text, "");
        assert_eq!(app.total(), 0);
    }

    #[test]
    fn search_enter_moves_to_the_list() {
        let world = World::new(3);
        let mut app = open(&world);
        let find = |t: &str, s, l| world.find(t, s, l);
        let src = TrashSource::new(&world, app.trash()).with_search(app.results(), &find);
        press(&mut app, &src, key(KeyCode::Char('/')));
        type_text(&mut app, &src, "a");
        press(&mut app, &src, key(KeyCode::Enter));
        assert_eq!(app.search_bar().unwrap().focus, Focus::List);
        press(&mut app, &src, key(KeyCode::Char('j')));
        assert_eq!(app.selected(), 1);
        // "/" goes back to typing, with the text kept.
        press(&mut app, &src, key(KeyCode::Char('/')));
        assert_eq!(app.search_bar().unwrap().focus, Focus::Bar);
        assert_eq!(app.search_bar().unwrap().text, "a");
    }

    #[test]
    fn search_esc_closes_the_bar() {
        let world = World::new(3);
        let mut app = open(&world);
        let find = |t: &str, s, l| world.find(t, s, l);
        let src = TrashSource::new(&world, app.trash()).with_search(app.results(), &find);
        let before = app.total();
        press(&mut app, &src, key(KeyCode::Char('/')));
        type_text(&mut app, &src, "a");
        press(&mut app, &src, key(KeyCode::Esc));
        assert!(app.search_bar().is_none());
        assert_eq!(app.total(), before);
        // From the results too.
        press(&mut app, &src, key(KeyCode::Char('/')));
        type_text(&mut app, &src, "a");
        press(&mut app, &src, key(KeyCode::Enter));
        press(&mut app, &src, key(KeyCode::Esc));
        assert!(app.search_bar().is_none());
        assert_eq!(app.total(), before);
    }

    #[test]
    fn search_count_is_fifty_plus_then_exact() {
        let world = World::new(120);
        let mut app = open(&world);
        let find = |t: &str, s, l| world.find(t, s, l);
        let src = TrashSource::new(&world, app.trash()).with_search(app.results(), &find);
        press(&mut app, &src, key(KeyCode::Char('/')));
        type_text(&mut app, &src, "a");
        assert_eq!(app.total(), 50);
        assert!(
            bar_info(&app).starts_with("50+ results"),
            "{}",
            bar_info(&app)
        );
        press(&mut app, &src, key(KeyCode::Enter));
        press(&mut app, &src, key(KeyCode::Char('G')));
        assert_eq!(app.total(), 100);
        assert!(
            bar_info(&app).starts_with("100+ results"),
            "{}",
            bar_info(&app)
        );
        press(&mut app, &src, key(KeyCode::Char('G')));
        assert_eq!(app.total(), 120);
        assert!(
            bar_info(&app).starts_with("120 results"),
            "{}",
            bar_info(&app)
        );
        // Nothing more is asked for once the end is known.
        press(&mut app, &src, key(KeyCode::Char('G')));
        assert_eq!(app.total(), 120);
    }

    #[test]
    fn search_no_matches() {
        let world = World::new(3);
        let mut app = open(&world);
        let find = |t: &str, s, l| world.find(t, s, l);
        let src = TrashSource::new(&world, app.trash()).with_search(app.results(), &find);
        press(&mut app, &src, key(KeyCode::Char('/')));
        assert_ne!(app.empty_message().as_deref(), Some("No matches"));
        type_text(&mut app, &src, "none");
        assert_eq!(app.total(), 0);
        assert_eq!(app.empty_message().as_deref(), Some("No matches"));
        // Not the same as a query that cannot be read.
        press(&mut app, &src, ctrl('u'));
        type_text(&mut app, &src, "bad");
        assert_eq!(
            app.empty_message().as_deref(),
            Some("Can't read that search.")
        );
    }

    #[test]
    fn search_partial_note_while_downloading() {
        let world = World::new(3);
        let mut app = open(&world);
        let find = |t: &str, s, l| world.find(t, s, l);
        let src = TrashSource::new(&world, app.trash()).with_search(app.results(), &find);
        press(&mut app, &src, key(KeyCode::Char('/')));
        type_text(&mut app, &src, "a");
        assert!(!bar_info(&app).contains("partial"));
        app.set_status(SyncStatus::Saving {
            done: 5,
            total: 50,
            skipped: 0,
        });
        assert!(bar_info(&app).contains("partial"), "{}", bar_info(&app));
        app.set_status(SyncStatus::UpToDate);
        assert!(!bar_info(&app).contains("partial"));
        app.downloaded = false;
        assert!(bar_info(&app).contains("partial"));
    }

    #[test]
    fn search_indexing_label() {
        let world = World::new(3);
        let mut app = open(&world);
        let find = |t: &str, s, l| world.find(t, s, l);
        let src = TrashSource::new(&world, app.trash()).with_search(app.results(), &find);
        world.building.set(Some(62));
        press(&mut app, &src, key(KeyCode::Char('/')));
        type_text(&mut app, &src, "a");
        assert_eq!(app.total(), 0);
        assert!(
            bar_info(&app).contains("indexing 62%"),
            "{}",
            bar_info(&app)
        );
        world.building.set(Some(80));
        app.tick_search(&src);
        assert!(
            bar_info(&app).contains("indexing 80%"),
            "{}",
            bar_info(&app)
        );
        // The build ends: the same query now shows its rows, no label.
        world.building.set(None);
        app.tick_search(&src);
        assert_eq!(app.total(), 3);
        assert!(!bar_info(&app).contains("indexing"), "{}", bar_info(&app));
    }

    #[test]
    fn search_existing_keys_work_on_result_rows() {
        let world = World::new(3);
        let mut app = open(&world);
        let find = |t: &str, s, l| world.find(t, s, l);
        let src = TrashSource::new(&world, app.trash()).with_search(app.results(), &find);
        press(&mut app, &src, key(KeyCode::Char('/')));
        type_text(&mut app, &src, "a");
        press(&mut app, &src, key(KeyCode::Enter));
        press(&mut app, &src, key(KeyCode::Char('j')));
        press(&mut app, &src, key(KeyCode::Char('s')));
        assert_eq!(*world.queued.borrow(), vec![Change::Star(true)]);
        assert_eq!(app.hint.as_deref(), Some("Starred. z to undo."));
        // The search is still open on the same rows.
        assert_eq!(app.total(), 3);
        press(&mut app, &src, key(KeyCode::Char('g')));
        assert_eq!(app.selected(), 0);
        press(&mut app, &src, key(KeyCode::Char('G')));
        assert_eq!(app.selected(), 2);
        press(&mut app, &src, key(KeyCode::Char('q')));
    }
}
