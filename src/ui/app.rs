//! The state of the inbox screen: what is selected, what is on screen, and
//! what the keys and the mouse do. Nothing here touches the terminal, so all
//! of it can be tested.
//!
//! The list can be 100,000 conversations long, so the screen never holds it
//! all. It holds a window of about three screens of rows around the top row
//! and asks the database for another window when the view moves out of it.
//! The selection is remembered by conversation, not by row number, so new
//! mail arriving above does not move it.

use std::time::{Duration, Instant};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

use crate::store::threads::ThreadRow;
use crate::store::{Store, StoreError};
use crate::sync::runner::SyncStatus;

/// Where the list comes from. The database in the program, a plain list in
/// the tests.
pub trait RowSource {
    fn count(&self) -> Result<usize, StoreError>;
    fn page(&self, offset: usize, limit: usize) -> Result<Vec<ThreadRow>, StoreError>;
    fn thread(&self, gm_thrid: u64) -> Result<Option<ThreadRow>, StoreError>;
    /// How many rows come before this position.
    fn position(&self, key: (i64, i64)) -> Result<usize, StoreError>;
}

/// The inbox of one account in a (read-only) database connection.
pub struct StoreSource<'a> {
    pub store: &'a Store,
    pub account_id: i64,
}

impl RowSource for StoreSource<'_> {
    fn count(&self) -> Result<usize, StoreError> {
        self.store.inbox_count(self.account_id)
    }

    fn page(&self, offset: usize, limit: usize) -> Result<Vec<ThreadRow>, StoreError> {
        self.store.inbox_page(self.account_id, offset, limit)
    }

    fn thread(&self, gm_thrid: u64) -> Result<Option<ThreadRow>, StoreError> {
        self.store.inbox_thread(self.account_id, gm_thrid)
    }

    fn position(&self, key: (i64, i64)) -> Result<usize, StoreError> {
        self.store.inbox_position(self.account_id, key)
    }
}

/// What the person did.
#[derive(Debug, Clone, Copy)]
pub enum Input {
    Key(KeyEvent),
    Mouse(MouseEvent),
}

/// What the program should do about it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    /// Connect to Gmail now.
    Retry,
}

const DOUBLE_CLICK: Duration = Duration::from_millis(400);
const WHEEL_ROWS: usize = 3;
pub const CONNECTING: &str = "Trying to connect...";
const NOT_YET: &str = "Reading mail is not built yet.";

pub struct App {
    pub own_address: String,
    pub status: SyncStatus,
    /// The first download is finished (so an empty list means an empty inbox).
    pub downloaded: bool,
    pub help: bool,
    /// A short message that stays until the next key.
    pub hint: Option<String>,
    /// The list could not be read.
    pub error: Option<String>,
    total: usize,
    window: Vec<ThreadRow>,
    window_start: usize,
    selected: usize,
    top: usize,
    list_height: usize,
    selected_key: Option<(i64, i64)>,
    last_click: Option<(usize, Instant)>,
}

impl App {
    pub fn new(own_address: &str, downloaded: bool) -> Self {
        Self {
            own_address: own_address.to_string(),
            status: SyncStatus::Starting,
            downloaded,
            help: false,
            hint: None,
            error: None,
            total: 0,
            window: Vec::new(),
            window_start: 0,
            selected: 0,
            top: 0,
            list_height: 0,
            selected_key: None,
            last_click: None,
        }
    }

    pub fn total(&self) -> usize {
        self.total
    }

    pub fn selected(&self) -> usize {
        self.selected
    }

    pub fn top(&self) -> usize {
        self.top
    }

    pub fn list_height(&self) -> usize {
        self.list_height
    }

    /// The row at a position in the whole list, if it is in the window.
    pub fn row(&self, index: usize) -> Option<&ThreadRow> {
        index
            .checked_sub(self.window_start)
            .and_then(|i| self.window.get(i))
    }

    /// How many rows are held in memory.
    pub fn held_rows(&self) -> usize {
        self.window.len()
    }

    /// Says that `r` is trying, unless there is a connection already (then
    /// `r` has nothing to do). The next status replaces it.
    pub fn show_retry_hint(&mut self) {
        if matches!(
            self.status,
            SyncStatus::Offline { .. } | SyncStatus::Error(_) | SyncStatus::NotSyncing(_)
        ) {
            self.hint = Some(CONNECTING.into());
        }
    }

    pub fn set_status(&mut self, status: SyncStatus) {
        if self.hint.as_deref() == Some(CONNECTING) {
            self.hint = None;
        }
        if status == SyncStatus::UpToDate {
            self.downloaded = true;
        }
        self.status = status;
    }

    /// The screen has a new size. `height` counts the status line too.
    pub fn resize(&mut self, height: u16, src: &dyn RowSource) {
        self.list_height = usize::from(height).saturating_sub(1);
        self.keep_in_range();
        self.load(src);
    }

    /// Message for an empty list, when it is.
    pub fn empty_message(&self) -> Option<&'static str> {
        if self.total > 0 {
            return None;
        }
        Some(if self.downloaded {
            "Your inbox is empty."
        } else if matches!(self.status, SyncStatus::Offline { .. }) {
            "Offline. Nothing is saved yet."
        } else {
            "Downloading your mail..."
        })
    }

    fn max_top(&self) -> usize {
        self.total.saturating_sub(self.list_height)
    }

    fn keep_in_range(&mut self) {
        if self.total == 0 {
            self.selected = 0;
            self.top = 0;
            return;
        }
        self.selected = self.selected.min(self.total - 1);
        self.top = self.top.min(self.max_top());
        self.scroll_into_view();
    }

    fn scroll_into_view(&mut self) {
        let h = self.list_height.max(1);
        if self.selected < self.top {
            self.top = self.selected;
        } else if self.selected >= self.top + h {
            self.top = self.selected + 1 - h;
        }
        self.top = self.top.min(self.max_top());
    }

    /// Makes sure the window holds the rows on screen.
    fn load(&mut self, src: &dyn RowSource) {
        if self.total == 0 {
            self.window.clear();
            self.window_start = 0;
            self.selected_key = None;
            return;
        }
        let h = self.list_height.max(1);
        let need_end = (self.top + h).min(self.total);
        let covered =
            self.window_start <= self.top && self.window_start + self.window.len() >= need_end;
        if !covered {
            let start = self.top.saturating_sub(h);
            match src.page(start, h * 3) {
                Ok(rows) => {
                    self.window = rows;
                    self.window_start = start;
                    self.error = None;
                }
                Err(error) => {
                    log::error!("ui: could not read the list: {error}");
                    self.error = Some("Could not read the mail list.".into());
                }
            }
        }
        if let Some(row) = self.row(self.selected) {
            self.selected_key = Some(row.key());
        }
    }

    /// Reads the count and the rows again after sync changed the database.
    /// What was selected stays selected; at the very top, the view stays at
    /// the top so new mail shows.
    pub fn refresh(&mut self, src: &dyn RowSource) {
        let total = match src.count() {
            Ok(total) => total,
            Err(error) => {
                log::error!("ui: could not count the list: {error}");
                self.error = Some("Could not read the mail list.".into());
                return;
            }
        };
        self.error = None;
        let following_top = self.selected == 0 && self.top == 0;
        let key = self.selected_key;
        let relative = self.selected.saturating_sub(self.top);
        self.window.clear();
        self.total = total;
        if total == 0 {
            self.keep_in_range();
            self.load(src);
            return;
        }
        if !following_top && let Some(key) = key {
            let found = match u64::try_from(key.1).ok().map(|id| src.thread(id)) {
                Some(Ok(Some(row))) => src.position(row.key()),
                // Gone from the inbox: the next row takes its place.
                _ => src.position(key),
            };
            if let Ok(position) = found {
                self.selected = position;
                self.top = position.saturating_sub(relative);
            }
        }
        self.keep_in_range();
        self.load(src);
    }

    pub fn handle(&mut self, input: Input, now: Instant, src: &dyn RowSource) -> Action {
        self.hint = None;
        let action = match input {
            Input::Key(key) => self.on_key(key, src),
            Input::Mouse(mouse) => self.on_mouse(mouse, now, src),
        };
        self.load(src);
        action
    }

    fn on_key(&mut self, key: KeyEvent, src: &dyn RowSource) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        if self.help {
            // Any key closes the help; q still quits.
            self.help = false;
            return if key.code == KeyCode::Char('q') {
                Action::Quit
            } else {
                Action::None
            };
        }
        let page = self.list_height.max(1);
        match key.code {
            KeyCode::Char('q') if !ctrl => return Action::Quit,
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('r') if !ctrl => return Action::Retry,
            KeyCode::Char('j') | KeyCode::Down if !ctrl => self.move_by(1, src),
            KeyCode::Char('k') | KeyCode::Up if !ctrl => self.move_by(-1, src),
            KeyCode::PageDown => self.move_by(to_isize(page), src),
            KeyCode::PageUp => self.move_by(-to_isize(page), src),
            KeyCode::Char('d') if ctrl => self.move_by(to_isize(page / 2).max(1), src),
            KeyCode::Char('u') if ctrl => self.move_by(-to_isize(page / 2).max(1), src),
            KeyCode::Home | KeyCode::Char('g') => self.select(0),
            KeyCode::End | KeyCode::Char('G') => self.select(self.total.saturating_sub(1)),
            KeyCode::Enter => self.open_selected(),
            _ => {}
        }
        Action::None
    }

    fn on_mouse(&mut self, mouse: MouseEvent, now: Instant, _src: &dyn RowSource) -> Action {
        if self.help {
            if matches!(mouse.kind, MouseEventKind::Down(_)) {
                self.help = false;
            }
            return Action::None;
        }
        match mouse.kind {
            MouseEventKind::ScrollDown => self.scroll_view(to_isize(WHEEL_ROWS)),
            MouseEventKind::ScrollUp => self.scroll_view(-to_isize(WHEEL_ROWS)),
            MouseEventKind::Down(MouseButton::Left) => {
                let row = usize::from(mouse.row);
                let index = self.top + row;
                if row < self.list_height && index < self.total {
                    self.select(index);
                    let double = self.last_click.is_some_and(|(at, when)| {
                        at == index && now.duration_since(when) < DOUBLE_CLICK
                    });
                    self.last_click = if double { None } else { Some((index, now)) };
                    if double {
                        self.open_selected();
                    }
                }
            }
            _ => {}
        }
        Action::None
    }

    fn open_selected(&mut self) {
        if self.total > 0 {
            self.hint = Some(NOT_YET.into());
        }
    }

    fn move_by(&mut self, delta: isize, _src: &dyn RowSource) {
        if self.total == 0 {
            return;
        }
        let target = self
            .selected
            .saturating_add_signed(delta)
            .min(self.total - 1);
        self.select(target);
    }

    fn select(&mut self, index: usize) {
        if self.total == 0 {
            return;
        }
        self.selected = index.min(self.total - 1);
        self.scroll_into_view();
    }

    /// The wheel moves the view, and the selection with it if it would leave.
    fn scroll_view(&mut self, delta: isize) {
        if self.total == 0 {
            return;
        }
        self.top = self.top.saturating_add_signed(delta).min(self.max_top());
        let last = (self.top + self.list_height.max(1) - 1).min(self.total - 1);
        self.selected = self.selected.clamp(self.top, last);
    }
}

fn to_isize(n: usize) -> isize {
    isize::try_from(n).unwrap_or(isize::MAX)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use std::cell::Cell;

    pub fn row(id: u64, date: i64) -> ThreadRow {
        ThreadRow {
            gm_thrid: id,
            last_date: date,
            msg_count: 1,
            unread_count: 0,
            starred: false,
            subject: format!("subject {id}"),
            senders: vec![format!("Person {id} <p{id}@example.test>")],
            preview: String::new(),
            partial: false,
        }
    }

    /// A list in memory, newest first, that counts the rows it hands out.
    pub struct Fake {
        pub rows: std::cell::RefCell<Vec<ThreadRow>>,
        pub read: Cell<usize>,
        pub pages: Cell<usize>,
    }

    impl Fake {
        /// `n` rows, ids and dates `n` down to 1.
        pub fn new(n: u64) -> Self {
            Self {
                rows: std::cell::RefCell::new((1..=n).rev().map(|i| row(i, i as i64)).collect()),
                read: Cell::new(0),
                pages: Cell::new(0),
            }
        }

        pub fn add_newest(&self, id: u64) {
            self.rows.borrow_mut().insert(0, row(id, id as i64));
        }

        pub fn remove(&self, id: u64) {
            self.rows.borrow_mut().retain(|r| r.gm_thrid != id);
        }
    }

    impl RowSource for Fake {
        fn count(&self) -> Result<usize, StoreError> {
            Ok(self.rows.borrow().len())
        }

        fn page(&self, offset: usize, limit: usize) -> Result<Vec<ThreadRow>, StoreError> {
            let rows = self.rows.borrow();
            let page: Vec<_> = rows.iter().skip(offset).take(limit).cloned().collect();
            self.read.set(self.read.get() + page.len());
            self.pages.set(self.pages.get() + 1);
            Ok(page)
        }

        fn thread(&self, id: u64) -> Result<Option<ThreadRow>, StoreError> {
            Ok(self
                .rows
                .borrow()
                .iter()
                .find(|r| r.gm_thrid == id)
                .cloned())
        }

        fn position(&self, key: (i64, i64)) -> Result<usize, StoreError> {
            Ok(self.rows.borrow().iter().filter(|r| r.key() > key).count())
        }
    }

    pub fn key(code: KeyCode) -> Input {
        Input::Key(KeyEvent::new(code, KeyModifiers::NONE))
    }

    pub fn ctrl(c: char) -> Input {
        Input::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
    }

    fn mouse(kind: MouseEventKind, row: u16) -> Input {
        Input::Mouse(MouseEvent {
            kind,
            column: 3,
            row,
            modifiers: KeyModifiers::NONE,
        })
    }

    /// An app on a screen of `height` lines (one of them the status line).
    pub fn app(src: &Fake, height: u16) -> App {
        let mut app = App::new("me@example.test", true);
        app.refresh(src);
        app.resize(height, src);
        app
    }

    fn press(app: &mut App, src: &Fake, input: Input) -> Action {
        app.handle(input, Instant::now(), src)
    }

    #[test]
    fn ui_app_starts_on_the_newest_row() {
        let src = Fake::new(100);
        let app = app(&src, 11);
        assert_eq!(app.total(), 100);
        assert_eq!(app.selected(), 0);
        assert_eq!(app.row(0).unwrap().gm_thrid, 100);
        assert_eq!(app.list_height(), 10);
    }

    #[test]
    fn ui_app_j_and_k_move_and_scroll_at_the_edges() {
        let src = Fake::new(100);
        let mut app = app(&src, 6); // 5 rows
        for _ in 0..5 {
            press(&mut app, &src, key(KeyCode::Char('j')));
        }
        assert_eq!(app.selected(), 5);
        assert_eq!(
            app.top(),
            1,
            "scrolled by one to keep the selection in view"
        );
        press(&mut app, &src, key(KeyCode::Char('k')));
        assert_eq!(app.selected(), 4);
        assert_eq!(app.top(), 1);
        for _ in 0..10 {
            press(&mut app, &src, key(KeyCode::Up));
        }
        assert_eq!((app.selected(), app.top()), (0, 0));
    }

    #[test]
    fn ui_app_cannot_move_past_either_end() {
        let src = Fake::new(3);
        let mut app = app(&src, 11);
        press(&mut app, &src, key(KeyCode::Up));
        assert_eq!(app.selected(), 0);
        for _ in 0..10 {
            press(&mut app, &src, key(KeyCode::Down));
        }
        assert_eq!(app.selected(), 2);
        assert_eq!(app.top(), 0);
    }

    #[test]
    fn ui_app_pages_and_jumps() {
        let src = Fake::new(1_000);
        let mut app = app(&src, 11); // 10 rows
        press(&mut app, &src, key(KeyCode::PageDown));
        assert_eq!(app.selected(), 10);
        press(&mut app, &src, ctrl('d'));
        assert_eq!(app.selected(), 15);
        press(&mut app, &src, ctrl('u'));
        assert_eq!(app.selected(), 10);
        press(&mut app, &src, key(KeyCode::PageUp));
        assert_eq!(app.selected(), 0);
        press(&mut app, &src, key(KeyCode::End));
        assert_eq!(app.selected(), 999);
        assert_eq!(app.top(), 990);
        assert_eq!(app.row(999).unwrap().gm_thrid, 1);
        press(&mut app, &src, key(KeyCode::Char('g')));
        assert_eq!((app.selected(), app.top()), (0, 0));
        press(&mut app, &src, key(KeyCode::Char('G')));
        assert_eq!(app.selected(), 999);
        press(&mut app, &src, key(KeyCode::Home));
        assert_eq!(app.selected(), 0);
    }

    #[test]
    fn ui_app_a_long_list_reads_only_what_is_near_the_screen() {
        let src = Fake::new(100_000);
        let mut app = app(&src, 31); // 30 rows
        for _ in 0..2_000 {
            press(&mut app, &src, key(KeyCode::Char('j')));
        }
        press(&mut app, &src, key(KeyCode::End));
        press(&mut app, &src, key(KeyCode::Home));
        assert!(app.held_rows() <= 90, "held {}", app.held_rows());
        // Moving one row at a time costs one page per screen of movement, not
        // one per key.
        assert!(src.pages.get() < 100, "pages read: {}", src.pages.get());
        assert!(src.read.get() < 100 * 90, "rows read: {}", src.read.get());
    }

    #[test]
    fn ui_app_selection_stays_on_its_conversation_when_mail_arrives_above() {
        let src = Fake::new(50);
        let mut app = app(&src, 11);
        for _ in 0..5 {
            press(&mut app, &src, key(KeyCode::Char('j')));
        }
        let selected_id = app.row(app.selected()).unwrap().gm_thrid;
        src.add_newest(51);
        src.add_newest(52);
        app.refresh(&src);
        assert_eq!(app.total(), 52);
        assert_eq!(app.row(app.selected()).unwrap().gm_thrid, selected_id);
        assert_eq!(app.selected(), 7);
    }

    #[test]
    fn ui_app_at_the_top_new_mail_shows_and_the_view_stays_at_the_top() {
        let src = Fake::new(50);
        let mut app = app(&src, 11);
        src.add_newest(51);
        app.refresh(&src);
        assert_eq!((app.selected(), app.top()), (0, 0));
        assert_eq!(app.row(0).unwrap().gm_thrid, 51);
    }

    #[test]
    fn ui_app_when_the_selected_conversation_leaves_the_next_one_is_selected() {
        let src = Fake::new(20);
        let mut app = app(&src, 11);
        for _ in 0..3 {
            press(&mut app, &src, key(KeyCode::Char('j')));
        }
        assert_eq!(app.row(3).unwrap().gm_thrid, 17);
        src.remove(17);
        app.refresh(&src);
        assert_eq!(app.total(), 19);
        assert_eq!(app.selected(), 3);
        assert_eq!(app.row(3).unwrap().gm_thrid, 16);
    }

    #[test]
    fn ui_app_when_the_last_conversation_leaves_the_new_last_is_selected() {
        let src = Fake::new(5);
        let mut app = app(&src, 11);
        press(&mut app, &src, key(KeyCode::End));
        src.remove(1);
        app.refresh(&src);
        assert_eq!(app.selected(), 3);
        assert_eq!(app.row(3).unwrap().gm_thrid, 2);
    }

    #[test]
    fn ui_app_everything_leaving_gives_an_empty_list() {
        let src = Fake::new(2);
        let mut app = app(&src, 11);
        src.remove(1);
        src.remove(2);
        app.refresh(&src);
        assert_eq!(app.total(), 0);
        assert!(app.empty_message().is_some());
        press(&mut app, &src, key(KeyCode::Char('j')));
        press(&mut app, &src, key(KeyCode::End));
        press(&mut app, &src, key(KeyCode::Enter));
        assert_eq!(app.selected(), 0);
        assert!(app.hint.is_none());
    }

    #[test]
    fn ui_app_one_row_and_empty_lists_are_fine() {
        let src = Fake::new(1);
        let mut app = app(&src, 11);
        press(&mut app, &src, key(KeyCode::Down));
        press(&mut app, &src, key(KeyCode::PageDown));
        assert_eq!(app.selected(), 0);
        let none = Fake::new(0);
        let mut empty = App::new("me@example.test", false);
        empty.refresh(&none);
        empty.resize(24, &none);
        assert_eq!(empty.empty_message(), Some("Downloading your mail..."));
        empty.set_status(SyncStatus::Offline { retry_in: None });
        assert_eq!(
            empty.empty_message(),
            Some("Offline. Nothing is saved yet.")
        );
        empty.set_status(SyncStatus::UpToDate);
        assert_eq!(empty.empty_message(), Some("Your inbox is empty."));
    }

    #[test]
    fn ui_app_resize_keeps_the_selection_visible() {
        let src = Fake::new(100);
        let mut app = app(&src, 21);
        press(&mut app, &src, key(KeyCode::PageDown));
        press(&mut app, &src, key(KeyCode::PageDown));
        assert_eq!(app.selected(), 40);
        app.resize(6, &src);
        assert!(app.top() <= app.selected() && app.selected() < app.top() + 5);
        app.resize(0, &src);
        assert_eq!(app.list_height(), 0);
        app.resize(1, &src);
        app.resize(60, &src);
        assert!(app.row(app.selected()).is_some());
    }

    #[test]
    fn ui_app_keys_for_quit_help_retry_and_enter() {
        let src = Fake::new(5);
        let mut app = app(&src, 11);
        assert_eq!(press(&mut app, &src, key(KeyCode::Char('q'))), Action::Quit);
        assert_eq!(press(&mut app, &src, ctrl('c')), Action::Quit);
        assert_eq!(
            press(&mut app, &src, key(KeyCode::Char('r'))),
            Action::Retry
        );
        press(&mut app, &src, key(KeyCode::Char('?')));
        assert!(app.help);
        // A key closes the help and does nothing else.
        press(&mut app, &src, key(KeyCode::Char('j')));
        assert!(!app.help);
        assert_eq!(app.selected(), 0);
        press(&mut app, &src, key(KeyCode::Char('?')));
        assert_eq!(press(&mut app, &src, key(KeyCode::Char('q'))), Action::Quit);
        press(&mut app, &src, key(KeyCode::Enter));
        assert_eq!(app.hint.as_deref(), Some(NOT_YET));
        press(&mut app, &src, key(KeyCode::Char('j')));
        assert!(app.hint.is_none());
        // Key releases do nothing.
        let mut release = KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE);
        release.kind = KeyEventKind::Release;
        press(&mut app, &src, Input::Key(release));
        assert_eq!(app.selected(), 1);
    }

    #[test]
    fn ui_app_mouse_wheel_click_and_double_click() {
        let src = Fake::new(100);
        let mut app = app(&src, 11);
        press(&mut app, &src, mouse(MouseEventKind::ScrollDown, 2));
        assert_eq!(app.top(), 3);
        assert_eq!(app.selected(), 3, "the selection follows the view");
        press(&mut app, &src, mouse(MouseEventKind::ScrollUp, 2));
        press(&mut app, &src, mouse(MouseEventKind::ScrollUp, 2));
        assert_eq!(app.top(), 0);
        let t0 = Instant::now();
        app.handle(mouse(MouseEventKind::Down(MouseButton::Left), 4), t0, &src);
        assert_eq!(app.selected(), 4);
        assert!(app.hint.is_none());
        app.handle(
            mouse(MouseEventKind::Down(MouseButton::Left), 4),
            t0 + Duration::from_millis(100),
            &src,
        );
        assert_eq!(app.hint.as_deref(), Some(NOT_YET));
        // Two slow clicks are not a double click.
        app.handle(mouse(MouseEventKind::Down(MouseButton::Left), 6), t0, &src);
        app.handle(
            mouse(MouseEventKind::Down(MouseButton::Left), 6),
            t0 + Duration::from_secs(2),
            &src,
        );
        assert!(app.hint.is_none());
        // A click on the status line or below the last row does nothing.
        app.handle(mouse(MouseEventKind::Down(MouseButton::Left), 10), t0, &src);
        assert_eq!(app.selected(), 6);
    }

    #[test]
    fn ui_app_wheel_stops_at_the_ends() {
        let src = Fake::new(12);
        let mut app = app(&src, 11); // 10 rows, 12 conversations
        for _ in 0..5 {
            press(&mut app, &src, mouse(MouseEventKind::ScrollDown, 1));
        }
        assert_eq!(app.top(), 2);
        for _ in 0..5 {
            press(&mut app, &src, mouse(MouseEventKind::ScrollUp, 1));
        }
        assert_eq!(app.top(), 0);
    }
}
