//! The state of the screen: what is selected, what is on screen, and
//! what the keys and the mouse do. Nothing here touches the terminal, so all
//! of it can be tested.
//!
//! The list can be 100,000 conversations long, so the screen never holds it
//! all. It holds a window of about three screens of rows around the top row
//! and asks the database for another window when the view moves out of it.
//! The selection is remembered by conversation, not by row number, so new
//! mail arriving above does not move it.

use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

use super::actions::{self, Command};
use super::compose::{Compose, Outcome as ComposeOutcome};
use super::focus::FocusHandle;
use super::labels::{Hit, Picker};
use super::list::{MIN_HEIGHT, MIN_WIDTH};
use super::outbox::{OutboxScreen, Outcome as OutboxOutcome};
use super::passes::{self, Passes};
use super::reader::{FileChoice, Reader, Target, trash_url, web_url};
use super::search::{self, Bar, Focus, Note, Reply, ResultsHandle};
use super::trash::{self, TrashHandle};
use super::{sidebar, tabs};
use crate::focus::habits::Did;
use crate::store::attachments::StoredAttachment;
use crate::store::conversation::{Body, MessageHead};
use crate::store::labels::{Category, Label};
use crate::store::outbox::{Counts, Draft, Kind as MailKind};
use crate::store::queue::{Change, Failed, Undone};
use crate::store::threads::{ThreadRow, View};
use crate::store::{Store, StoreError};
use crate::sync::attachments::{Cancel, Event as FileEvent, Failure};
use crate::sync::budget::{Clock, SystemClock, format_clock};
use crate::sync::runner::SyncStatus;
use crate::sync::trash::{Event as TrashEvent, Request as TrashRequest};

/// Where the list comes from. The database in the program, a plain list in
/// the tests.
pub trait RowSource {
    fn count(&self, view: &View) -> Result<usize, StoreError>;
    fn page(&self, view: &View, offset: usize, limit: usize) -> Result<Vec<ThreadRow>, StoreError>;
    fn thread(&self, view: &View, gm_thrid: u64) -> Result<Option<ThreadRow>, StoreError>;
    /// How many rows come before this position.
    fn position(&self, view: &View, key: (i64, i64)) -> Result<usize, StoreError>;
    /// The rows of these conversations, in this order. One that is not
    /// there is left out.
    fn threads(&self, ids: &[u64]) -> Result<Vec<ThreadRow>, StoreError> {
        let mut out = Vec::new();
        for id in ids {
            out.extend(self.thread(&View::AllMail, *id)?);
        }
        Ok(out)
    }
    /// Date and ID of every inbox conversation, newest first.
    fn inbox_order(&self) -> Result<Vec<(i64, u64)>, StoreError> {
        let rows = self.page(&View::Inbox(None), 0, usize::MAX)?;
        Ok(rows.iter().map(|r| (r.last_date, r.gm_thrid)).collect())
    }
    /// The inbox tabs that have mail.
    fn tabs(&self) -> Result<Vec<Category>, StoreError> {
        Ok(Vec::new())
    }
    /// The user's labels.
    fn labels(&self) -> Result<Vec<Label>, StoreError> {
        Ok(Vec::new())
    }
    /// The messages of a conversation, oldest first.
    fn conversation(&self, _gm_thrid: u64) -> Result<Vec<MessageHead>, StoreError> {
        Ok(Vec::new())
    }
    fn body(&self, _gm_msgid: u64) -> Result<Body, StoreError> {
        Ok(Body::default())
    }
    fn attachments(&self, _gm_msgid: u64) -> Result<Vec<StoredAttachment>, StoreError> {
        Ok(Vec::new())
    }
    /// Puts a change into the queue. `held`: this run cannot send now.
    fn queue(
        &self,
        _msgids: &[u64],
        _change: Change,
        _now: i64,
        _held: bool,
    ) -> Result<(), StoreError> {
        Ok(())
    }
    /// Puts several changes into the queue as one step of undo.
    fn queue_all(
        &self,
        changes: &[(Change, Vec<u64>)],
        now: i64,
        held: bool,
    ) -> Result<(), StoreError> {
        for (change, msgids) in changes {
            self.queue(msgids, change.clone(), now, held)?;
        }
        Ok(())
    }
    /// The label changes that could not be made.
    fn failed_changes(&self) -> Result<Vec<Failed>, StoreError> {
        Ok(Vec::new())
    }
    fn dismiss_failed(&self, _seen: &Failed) -> Result<(), StoreError> {
        Ok(())
    }
    /// Takes back the newest change still waiting its 5 seconds.
    fn undo(&self, _now: i64) -> Result<Option<Undone>, StoreError> {
        Ok(None)
    }
    /// Gives up on the marked changes of a conversation.
    fn cancel_stuck(&self, _gm_thrid: u64) -> Result<bool, StoreError> {
        Ok(false)
    }
    /// Asks for these messages (ID, thread ID) to be restored from Trash. They
    /// need not be saved here.
    fn queue_restore(
        &self,
        _items: &[(u64, u64)],
        _now: i64,
        _held: bool,
    ) -> Result<(), StoreError> {
        Ok(())
    }
    /// Gives up on the marked restores of a conversation, and no other change.
    fn cancel_stuck_restores(&self, _gm_thrid: u64) -> Result<bool, StoreError> {
        Ok(false)
    }
    /// The restores that wait, by message ID, and whether each is marked.
    fn waiting_restores(&self) -> Result<Vec<(u64, bool)>, StoreError> {
        Ok(Vec::new())
    }
    /// The Trash list is the one on screen: its mail is in memory only.
    fn is_trash(&self) -> bool {
        false
    }
    /// The database and account that drafts and outgoing mail are kept in.
    fn outbox_store(&self) -> Option<(&Store, i64)> {
        None
    }
    /// Runs a search: `skip` results are passed over and up to `limit` come
    /// back, newest first.
    fn search(&self, _query: &str, _skip: usize, _limit: usize) -> Reply {
        Reply::Off
    }
}

/// One account in the screen's database connection.
pub struct StoreSource<'a> {
    pub store: &'a Store,
    pub account_id: i64,
}

impl RowSource for StoreSource<'_> {
    fn count(&self, view: &View) -> Result<usize, StoreError> {
        self.store.view_count(self.account_id, view)
    }

    fn page(&self, view: &View, offset: usize, limit: usize) -> Result<Vec<ThreadRow>, StoreError> {
        self.store.view_page(self.account_id, view, offset, limit)
    }

    fn thread(&self, view: &View, gm_thrid: u64) -> Result<Option<ThreadRow>, StoreError> {
        self.store.view_thread(self.account_id, view, gm_thrid)
    }

    fn position(&self, view: &View, key: (i64, i64)) -> Result<usize, StoreError> {
        self.store.view_position(self.account_id, view, key)
    }

    fn threads(&self, ids: &[u64]) -> Result<Vec<ThreadRow>, StoreError> {
        self.store.threads_by_id(self.account_id, ids)
    }

    fn inbox_order(&self) -> Result<Vec<(i64, u64)>, StoreError> {
        self.store.inbox_order(self.account_id)
    }

    fn tabs(&self) -> Result<Vec<Category>, StoreError> {
        let found = self.store.tabs_with_mail(self.account_id)?;
        Ok(found.into_iter().map(|(category, _)| category).collect())
    }

    fn labels(&self) -> Result<Vec<Label>, StoreError> {
        self.store.label_list(self.account_id)
    }

    fn conversation(&self, gm_thrid: u64) -> Result<Vec<MessageHead>, StoreError> {
        self.store.conversation(self.account_id, gm_thrid)
    }

    fn body(&self, gm_msgid: u64) -> Result<Body, StoreError> {
        self.store.message_body(self.account_id, gm_msgid)
    }

    fn attachments(&self, gm_msgid: u64) -> Result<Vec<StoredAttachment>, StoreError> {
        self.store.attachments(self.account_id, gm_msgid)
    }

    fn queue(
        &self,
        msgids: &[u64],
        change: Change,
        now: i64,
        held: bool,
    ) -> Result<(), StoreError> {
        self.store
            .queue_change(self.account_id, msgids, change, now, held)
    }

    fn queue_all(
        &self,
        changes: &[(Change, Vec<u64>)],
        now: i64,
        held: bool,
    ) -> Result<(), StoreError> {
        self.store
            .queue_changes(self.account_id, changes, now, held)
    }

    fn failed_changes(&self) -> Result<Vec<Failed>, StoreError> {
        self.store.failed_changes(self.account_id)
    }

    fn dismiss_failed(&self, seen: &Failed) -> Result<(), StoreError> {
        self.store.dismiss_failed(self.account_id, seen)
    }

    fn undo(&self, now: i64) -> Result<Option<Undone>, StoreError> {
        self.store.undo_newest(self.account_id, now)
    }

    fn cancel_stuck(&self, gm_thrid: u64) -> Result<bool, StoreError> {
        self.store.cancel_stuck(self.account_id, gm_thrid)
    }

    fn queue_restore(&self, items: &[(u64, u64)], now: i64, held: bool) -> Result<(), StoreError> {
        self.store.queue_restore(self.account_id, items, now, held)
    }

    fn cancel_stuck_restores(&self, gm_thrid: u64) -> Result<bool, StoreError> {
        self.store.cancel_stuck_restores(self.account_id, gm_thrid)
    }

    fn waiting_restores(&self) -> Result<Vec<(u64, bool)>, StoreError> {
        self.store.waiting_restores(self.account_id)
    }
    fn outbox_store(&self) -> Option<(&Store, i64)> {
        Some((self.store, self.account_id))
    }
}

/// What the person did.
#[derive(Debug, Clone, Copy)]
pub enum Input {
    Key(KeyEvent),
    Mouse(MouseEvent),
}

/// What the program should do about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    None,
    Quit,
    /// Connect to Gmail now.
    Retry,
    /// Open this address in the browser. Only given when the person asked
    /// for Gmail, or said yes to a link's address.
    Open(String),
    /// Download one attachment (the person picked it).
    Download {
        message: u64,
        section: String,
        cancel: Cancel,
    },
    /// Open a saved attachment (the person picked it).
    OpenFile {
        message: u64,
        section: String,
    },
    /// Mail was queued or changed in the outbox: the sender should look now.
    OutboxWake,
    /// Download one attachment of a message that is being forwarded.
    FetchForForward {
        message: u64,
        section: String,
    },
}

const DOUBLE_CLICK: Duration = Duration::from_millis(400);
const WHEEL_ROWS: usize = 3;
/// The columns at the left of a row where a click stars it.
const STAR_COLUMNS: u16 = 2;
pub const CONNECTING: &str = "Trying to connect...";
const NOT_SAVED: &str = "Nothing of this conversation is saved.";
const NOT_READ: &str = "Could not read this conversation.";
const GONE: &str = "This conversation is no longer here.";
const TOO_SMALL: &str = "Make the window bigger to see where this link goes.";
const SMALL_FOR_WARNING: &str = "Not opened: this type of file is risky. Use w for Gmail.";
const START_VIEW: View = View::Inbox(Some(Category::Primary));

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
    view: View,
    /// The screen's size. A width of 0 (never set) has no sidebar.
    width: u16,
    height: u16,
    tabs: Vec<Category>,
    side: Vec<sidebar::Entry>,
    side_focus: bool,
    cursor: usize,
    side_top: usize,
    /// The open conversation, drawn in place of the list.
    reader: Option<Reader>,
    /// What a click asked for.
    clicked: Option<Action>,
    /// The download the person is waiting for: conversation, message, part.
    downloading: Option<(u64, u64, String, Cancel)>,
    /// For the time a change is queued at.
    clock: Arc<dyn Clock>,
    /// This run sends changes; `false` marks them from the start.
    can_send: bool,
    /// The change button a click hit.
    button: Option<Command>,
    /// A click hit the labels button.
    labels_button: bool,
    picker: Option<Picker>,
    /// The error on screen; it takes every key until dismissed.
    failed: Option<Failed>,
    /// The Trash list, in memory only (see `trash.rs`).
    trash: TrashHandle,
    /// What the Trash thread is to be asked.
    trash_requests: Vec<TrashRequest>,
    /// The compose screen, drawn in place of the list while it is open.
    compose: Option<Compose>,
    /// The Drafts and Outbox screen.
    outbox: Option<OutboxScreen>,
    /// The message just sent, and the time its undo window ends.
    undo_send: Option<(i64, i64)>,
    /// What is waiting in the outbox, for the status line.
    unsent: Counts,
    /// Forwarded files already asked for, so each is asked for once.
    forward_asked: Vec<(u64, String)>,
    forward_wanted: Vec<(u64, String)>,
    /// The search bar, while a search is open.
    search: Option<Bar>,
    /// The search results, in memory.
    results: ResultsHandle,
    /// The focus list, worked out on its own thread.
    focus: FocusHandle,
    /// The rows looked at and passed over, for the focus view's habits.
    passes: Passes,
    /// The height the list is drawn in, while it is what the screen shows.
    drawn: Option<u16>,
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
            view: START_VIEW,
            width: 0,
            height: 0,
            tabs: Vec::new(),
            side: sidebar::entries(&[]),
            side_focus: false,
            cursor: 0,
            side_top: 0,
            reader: None,
            clicked: None,
            downloading: None,
            clock: Arc::new(SystemClock),
            can_send: true,
            button: None,
            labels_button: false,
            picker: None,
            failed: None,
            trash: TrashHandle::default(),
            trash_requests: Vec::new(),
            compose: None,
            outbox: None,
            undo_send: None,
            unsent: Counts::default(),
            forward_asked: Vec::new(),
            forward_wanted: Vec::new(),
            search: None,
            results: ResultsHandle::default(),
            focus: FocusHandle::default(),
            passes: Passes::default(),
            drawn: None,
        }
    }

    /// The focus list, for the thread that works it out and the source that
    /// answers for it.
    pub fn focus(&self) -> FocusHandle {
        self.focus.clone()
    }

    /// Opens the focus view.
    pub fn open_focus(&mut self, src: &dyn RowSource) {
        self.open_view(View::Focus, src);
    }

    /// Shows what the focus thread worked out since the last call.
    pub fn tick_focus(&mut self, src: &dyn RowSource) {
        if self.focus.take_news() && self.view == View::Focus {
            self.refresh(src);
        }
    }

    /// The unread rows on screen, to know what is passed over. Trash is not
    /// saved mail, so it has none.
    fn rows_on_screen(&self) -> Vec<passes::Row> {
        let Some(drawn) = self.drawn else {
            return Vec::new();
        };
        let sidebar_over_list = self.side_focus && self.sidebar_width() == 0;
        if !self.is_plain_list()
            || self.in_trash()
            || sidebar_over_list
            || self.width < MIN_WIDTH
            || drawn < MIN_HEIGHT
        {
            return Vec::new();
        }
        // A banner above the list takes away its last rows.
        let cut = usize::from(self.height.saturating_sub(drawn));
        let end = self.top + self.list_height.saturating_sub(cut);
        (self.top..end.min(self.total))
            .filter_map(|i| self.row(i))
            .filter(|row| row.unread_count > 0)
            .map(|row| (row.last_date, row.gm_thrid))
            .collect()
    }

    /// Call it after each draw. `drawn` is the height the inbox screen was
    /// drawn in, `None` while another page is shown. Notes what was looked at
    /// and saves it now and then.
    pub fn tick_habits(&mut self, now: Instant, drawn: Option<u16>, src: &dyn RowSource) {
        self.passes.count(now, self.clock.now());
        let left = drawn.is_none() && self.drawn.is_some();
        self.drawn = drawn;
        self.passes.show(&self.rows_on_screen(), now);
        if left || self.passes.is_due(now) {
            self.save_passes(now, src);
        }
    }

    /// When [`App::tick_habits`] next has something to do.
    pub fn habits_wait(&self, now: Instant) -> Option<Duration> {
        self.passes.wait(now)
    }

    /// Saves what was passed over. Also called before the program ends.
    pub fn save_passes(&mut self, now: Instant, src: &dyn RowSource) {
        let passes = self.passes.take();
        if passes.is_empty() {
            return;
        }
        if let Some((store, account)) = src.outbox_store()
            && let Err(error) = store.focus_record_passes(account, &passes)
        {
            log::error!("focus: could not save what was passed over: {error}");
            self.passes.put_back(passes, now);
        }
    }

    /// Writes down what was done with these emails, for the focus view's
    /// habits. A failure is only logged: the change itself is made.
    fn record(did: Did, msgids: &[u64], at: i64, src: &dyn RowSource) {
        if let Some((store, account)) = src.outbox_store()
            && let Err(error) = store.focus_record(account, did, msgids, passes::local_day(at), at)
        {
            log::error!("focus: could not save what was done: {error}");
        }
    }

    /// The search results, to build the source that answers for them.
    pub fn results(&self) -> ResultsHandle {
        self.results.clone()
    }

    /// The search bar, while a search is open.
    pub fn search_bar(&self) -> Option<&Bar> {
        self.search.as_ref()
    }

    /// The results may be missing mail that is not downloaded yet.
    pub fn search_partial(&self) -> bool {
        !self.downloaded
            || matches!(
                self.status,
                SyncStatus::Saving { .. } | SyncStatus::Waiting(_)
            )
    }

    /// Looks again at an index that was still being built.
    pub fn tick_search(&mut self, src: &dyn RowSource) {
        if self
            .search
            .as_ref()
            .is_some_and(|b| matches!(b.note, Note::Indexing(_)))
        {
            self.refresh(src);
        }
    }

    fn open_search(&mut self, src: &dyn RowSource) {
        if let Some(bar) = &mut self.search {
            bar.focus = Focus::Bar;
            return;
        }
        self.search = Some(Bar::new(self.view.clone()));
        self.results.set(Vec::new());
        self.set_view(View::Search);
        self.refresh(src);
    }

    fn close_search(&mut self, src: &dyn RowSource) {
        let Some(bar) = self.search.take() else {
            return;
        };
        self.results.set(Vec::new());
        self.open_view(bar.back, src);
    }

    /// Asks the index for rows `skip..skip + limit` and keeps them (from 0
    /// they replace the rows held, later they follow them).
    fn run_search(&mut self, src: &dyn RowSource, skip: usize, limit: usize) {
        let Some(bar) = &mut self.search else {
            return;
        };
        if bar.text.trim().is_empty() {
            self.results.set(Vec::new());
            (bar.ran, bar.more, bar.took_ms, bar.note) = (false, false, None, Note::None);
            return;
        }
        match src.search(&bar.text, skip, limit) {
            Reply::Rows {
                rows,
                took_ms,
                unavailable,
            } => {
                bar.more = rows.len() >= limit;
                bar.took_ms = Some(took_ms);
                bar.note = unavailable.map_or(Note::None, Note::Unavailable);
                bar.ran = true;
                if skip == 0 {
                    self.results.set(rows);
                } else {
                    self.results.extend(rows);
                }
            }
            other => {
                bar.more = false;
                bar.took_ms = None;
                bar.ran = false;
                bar.note = match other {
                    Reply::Building(percent) => Note::Indexing(percent),
                    Reply::Unreadable => Note::Unreadable,
                    Reply::Failed => Note::Failed,
                    _ => Note::Off,
                };
                if skip == 0 {
                    self.results.set(Vec::new());
                }
            }
        }
    }

    /// The bar's text changed: start the results again from the top.
    fn search_changed(&mut self, src: &dyn RowSource) {
        self.results.set(Vec::new());
        self.selected = 0;
        self.top = 0;
        self.selected_key = None;
        self.refresh(src);
    }

    fn on_search_key(&mut self, key: KeyEvent, ctrl: bool, src: &dyn RowSource) {
        let Some(bar) = &mut self.search else {
            return;
        };
        match key.code {
            KeyCode::Esc => self.close_search(src),
            KeyCode::Enter => bar.focus = Focus::List,
            KeyCode::Backspace => {
                if bar.text.pop().is_some() {
                    self.search_changed(src);
                }
            }
            KeyCode::Char('u') if ctrl => {
                bar.text.clear();
                self.search_changed(src);
            }
            KeyCode::Char(c)
                if !ctrl
                    && !c.is_control()
                    && bar.text.chars().count() < crate::search::query::MAX_CHARS =>
            {
                bar.text.push(c);
                self.search_changed(src);
            }
            _ => {}
        }
    }

    /// Scrolling to the last row loads the next page of results.
    fn more_results(&mut self, src: &dyn RowSource) {
        if self.view != View::Search
            || self.total == 0
            || self.selected + 1 < self.total
            || !self.search.as_ref().is_some_and(|b| b.more)
        {
            return;
        }
        let held = self.results.len();
        self.run_search(src, held, search::PAGE);
        self.total = self.results.len();
        self.window.clear();
    }

    /// The Trash list, to build the source that answers for it.
    pub fn trash(&self) -> TrashHandle {
        self.trash.clone()
    }

    /// What the Trash thread is to be asked now.
    pub fn take_trash_requests(&mut self) -> Vec<TrashRequest> {
        std::mem::take(&mut self.trash_requests)
    }

    fn in_trash(&self) -> bool {
        self.view == View::Trash
    }

    /// Starts loading Trash from the beginning.
    fn begin_trash(&mut self) {
        let generation = self.trash.begin();
        self.trash_requests.push(TrashRequest::List { generation });
    }

    /// News from the Trash thread.
    pub fn on_trash(&mut self, event: TrashEvent, src: &dyn RowSource) {
        let applied = self.trash.apply(event);
        self.trash_requests.extend(applied.requests);
        if applied.reload {
            self.begin_trash();
        }
        if !self.in_trash() {
            return;
        }
        if applied.changed || applied.reload {
            self.refresh(src);
        }
        if applied.gone {
            self.hint = Some("This message is no longer in Trash.".into());
        }
        if let Some(failure) = applied.failure {
            self.hint = Some(trash::failure_words(failure).into());
        }
    }

    /// The sender says a restore ended for this message.
    pub fn on_restored(&mut self, msgid: u64, src: &dyn RowSource) {
        self.trash.restored(msgid);
        if self.in_trash() {
            self.refresh(src);
        }
    }

    pub fn set_clock(&mut self, clock: Arc<dyn Clock>) {
        self.clock = clock;
    }

    /// Says whether this run can send changes to Gmail now.
    pub fn set_can_send(&mut self, can_send: bool) {
        self.can_send = can_send;
    }

    pub fn compose(&self) -> Option<&Compose> {
        self.compose.as_ref()
    }

    pub fn outbox_screen(&self) -> Option<&OutboxScreen> {
        self.outbox.as_ref()
    }

    /// What is waiting in the outbox, for the status line.
    pub fn unsent(&self) -> Counts {
        self.unsent
    }

    /// The files of a forwarded message that still have to be downloaded.
    pub fn take_forward_downloads(&mut self) -> Vec<(u64, String)> {
        std::mem::take(&mut self.forward_wanted)
    }

    pub fn picker(&self) -> Option<&Picker> {
        self.picker.as_ref()
    }

    pub fn failed(&self) -> Option<&Failed> {
        self.failed.as_ref()
    }

    pub fn reader(&self) -> Option<&Reader> {
        self.reader.as_ref()
    }

    fn reader_size(&self) -> (usize, usize) {
        let width = self.width.saturating_sub(self.sidebar_width());
        let height = self.height.saturating_sub(1);
        (usize::from(width), usize::from(height))
    }

    pub fn view(&self) -> &View {
        &self.view
    }

    pub fn side_entries(&self) -> &[sidebar::Entry] {
        &self.side
    }

    pub fn sidebar_focused(&self) -> bool {
        self.side_focus
    }

    /// The sidebar line the keyboard is on.
    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn side_top(&self) -> usize {
        self.side_top
    }

    /// Columns the sidebar takes beside the list.
    pub fn sidebar_width(&self) -> u16 {
        if self.width >= sidebar::MIN_SCREEN {
            sidebar::COLUMNS
        } else {
            0
        }
    }

    /// The tabs to draw and the current one. `None`: no tab line (not in the
    /// inbox, or only Primary has mail).
    pub fn tab_line(&self) -> Option<(&[Category], Category)> {
        match self.view {
            View::Inbox(Some(current)) if self.tabs.iter().any(|c| *c != Category::Primary) => {
                Some((&self.tabs, current))
            }
            _ => None,
        }
    }

    pub fn set_width(&mut self, width: u16) {
        self.width = width;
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
        self.height = height;
        self.lay_out();
        self.keep_in_range();
        self.scroll_side();
        self.load(src);
        let size = self.reader_size();
        if let Some(reader) = &mut self.reader
            && let Err(error) = reader.resize(size, src)
        {
            self.fail_reader(&error);
        }
    }

    fn fail_reader(&mut self, error: &StoreError) {
        log::error!("ui: could not read a conversation: {error}");
        self.reader = None;
        self.hint = Some(NOT_READ.into());
    }

    fn reload_reader(&mut self, src: &dyn RowSource) {
        let Some(reader) = &mut self.reader else {
            return;
        };
        match reader.reload(src) {
            Ok(true) => {}
            Ok(false) => {
                self.reader = None;
                self.hint = Some(GONE.into());
            }
            Err(error) => self.fail_reader(&error),
        }
    }

    /// Why the selected conversation is in the focus view, while its list is
    /// what is on screen.
    pub fn focus_reason(&self) -> Option<String> {
        if self.view != View::Focus || !self.is_plain_list() {
            return None;
        }
        self.focus.why(self.row(self.selected)?.gm_thrid)
    }

    /// Message for an empty list, when it is.
    pub fn empty_message(&self) -> Option<Cow<'static, str>> {
        if self.total == 0 && self.view == View::Focus {
            return Some(self.focus.empty_words().into());
        }
        self.empty_words().map(Cow::Borrowed)
    }

    fn empty_words(&self) -> Option<&'static str> {
        if self.total > 0 {
            return None;
        }
        if let Some(bar) = &self.search {
            return Some(search::empty_words(bar));
        }
        if self.in_trash() {
            return Some(self.trash.empty_message());
        }
        Some(if self.downloaded {
            match self.view {
                View::Inbox(_) => "Your inbox is empty.",
                View::Starred => "No starred mail.",
                View::Sent => "No sent mail.",
                View::AllMail => "No mail.",
                View::Label(_) => "No conversations with this label.",
                View::Trash => "Trash is empty.",
                View::Search => "No matches",
                View::Focus => "Nothing here.",
            }
        } else if matches!(self.status, SyncStatus::Offline { .. }) {
            "Offline. Nothing is saved yet."
        } else {
            "Downloading your mail..."
        })
    }

    fn lay_out(&mut self) {
        let lines = 1 + usize::from(self.tab_line().is_some()) + usize::from(self.search.is_some());
        self.list_height = usize::from(self.height).saturating_sub(lines);
    }

    /// Keeps the sidebar's cursor on screen.
    fn scroll_side(&mut self) {
        let h = usize::from(self.height).saturating_sub(1).max(1);
        self.cursor = self.cursor.min(self.side.len().saturating_sub(1));
        if self.cursor < self.side_top {
            self.side_top = self.cursor;
        } else if self.cursor >= self.side_top + h {
            self.side_top = self.cursor + 1 - h;
        }
        self.side_top = self.side_top.min(self.side.len().saturating_sub(h));
    }

    /// The sidebar line of the current view.
    fn view_line(&self) -> usize {
        self.side
            .iter()
            .position(|e| match (&e.view, &self.view) {
                (Some(View::Inbox(_)), View::Inbox(_)) => true,
                (Some(view), now) => view == now,
                (None, _) => false,
            })
            .unwrap_or(0)
    }

    /// Changes what the list shows, from its top. Call `refresh` after it.
    fn set_view(&mut self, view: View) {
        let was_trash = self.in_trash();
        self.view = view;
        self.selected = 0;
        self.top = 0;
        self.selected_key = None;
        self.window.clear();
        self.last_click = None;
        if was_trash {
            self.trash.leave();
        }
        if self.in_trash() {
            self.begin_trash();
        }
    }

    fn open_view(&mut self, view: View, src: &dyn RowSource) {
        self.side_focus = false;
        self.reader = None;
        self.stop_download();
        if view != View::Search && self.search.take().is_some() {
            self.results.set(Vec::new());
        }
        if view != self.view {
            self.set_view(view);
        } else if self.in_trash() {
            // Opening Trash again from the sidebar loads it again.
            self.begin_trash();
        }
        self.refresh(src);
    }

    /// Reads the label list and which tabs have mail, and leaves a view or a
    /// tab that is gone.
    fn refresh_outbox(&mut self, src: &dyn RowSource) {
        let Some((store, account)) = src.outbox_store() else {
            return;
        };
        match store.outbox_counts(account) {
            Ok(counts) => self.unsent = counts,
            Err(error) => log::error!("ui: could not count the outbox: {error}"),
        }
        if let Some(screen) = &mut self.outbox
            && let Err(error) = screen.reload(store, account)
        {
            log::error!("ui: could not read the outbox: {error}");
        }
        let wanted = self
            .compose
            .as_mut()
            .map(|c| c.fill_pending(store, account))
            .unwrap_or_default();
        self.want_forwarded(wanted);
        if self
            .undo_send
            .is_some_and(|(_, until)| self.clock.now() > until)
        {
            self.undo_send = None;
        }
    }

    fn refresh_places(&mut self, src: &dyn RowSource) -> Result<(), StoreError> {
        // The cursor stays on its entry when labels come and go.
        let under_cursor = self.side.get(self.cursor).and_then(|e| e.view.clone());
        self.side = sidebar::entries(&src.labels()?);
        self.tabs = src.tabs()?;
        if matches!(self.view, View::Label(_))
            && !self
                .side
                .iter()
                .any(|e| e.view.as_ref() == Some(&self.view))
        {
            self.set_view(START_VIEW);
        }
        if let View::Inbox(Some(current)) = self.view
            && let Some(&first) = self.tabs.first()
            && !self.tabs.contains(&current)
        {
            self.set_view(View::Inbox(Some(first)));
        }
        self.cursor = self
            .side
            .iter()
            .position(|e| self.side_focus && e.view.is_some() && e.view == under_cursor)
            .unwrap_or_else(|| {
                if self.side_focus {
                    self.cursor
                } else {
                    self.view_line()
                }
            });
        self.lay_out();
        self.scroll_side();
        Ok(())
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
            match src.page(&self.view, start, h * 3) {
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
        self.refresh_outbox(src);
        match src.failed_changes() {
            Ok(failed) => self.failed = failed.into_iter().next(),
            Err(error) => log::error!("ui: could not read the errors: {error}"),
        }
        self.reload_reader(src);
        self.drop_stale_download();
        if self.view == View::Search {
            let held = self.results.len();
            self.run_search(src, 0, held.max(search::PAGE));
        }
        self.focus.look();
        let total = match self
            .refresh_places(src)
            .and_then(|()| self.arrange_focus(src))
            .and_then(|()| src.count(&self.view))
        {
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
            let found = match u64::try_from(key.1)
                .ok()
                .map(|id| src.thread(&self.view, id))
            {
                Some(Ok(Some(row))) => src.position(&self.view, row.key()),
                // Gone from the view: the next row takes its place.
                _ => src.position(&self.view, key),
            };
            if let Ok(position) = found {
                self.selected = position;
                self.top = position.saturating_sub(relative);
            }
        }
        self.keep_in_range();
        self.load(src);
    }

    /// Puts the focus list in the inbox's order as it is now.
    fn arrange_focus(&mut self, src: &dyn RowSource) -> Result<(), StoreError> {
        if self.view == View::Focus {
            self.focus.arrange(&src.inbox_order()?);
        }
        Ok(())
    }

    pub fn handle(&mut self, input: Input, now: Instant, src: &dyn RowSource) -> Action {
        self.passes.count(now, self.clock.now());
        self.passes.input(now);
        self.hint = None;
        let action = match input {
            Input::Key(key) => self.on_key(key, now, src),
            Input::Mouse(mouse) => self.on_mouse(mouse, now, src),
        };
        self.more_results(src);
        self.load(src);
        self.passes.show(&self.rows_on_screen(), now);
        if action == Action::Quit {
            self.save_passes(now, src);
        }
        action
    }

    fn on_key(&mut self, key: KeyEvent, now: Instant, src: &dyn RowSource) -> Action {
        if key.kind == KeyEventKind::Release {
            return Action::None;
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl && key.code == KeyCode::Char('c') {
            return Action::Quit;
        }
        if self.failed.is_some() {
            match key.code {
                KeyCode::Char('q') if !ctrl => return Action::Quit,
                KeyCode::Esc => self.dismiss(src),
                // A held key repeating has not read it.
                KeyCode::Enter if key.kind == KeyEventKind::Press => self.dismiss(src),
                _ => {}
            }
            return Action::None;
        }
        if self.compose.is_some() {
            return self.on_compose_key(key, src);
        }
        if self.outbox.is_some() {
            return self.on_outbox_key(key, src);
        }
        if self.picker.is_some() {
            self.on_picker_key(key, ctrl, src);
            return Action::None;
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
        if self.reader.is_none() && self.search.as_ref().is_some_and(|b| b.focus == Focus::Bar) {
            self.on_search_key(key, ctrl, src);
            return Action::None;
        }
        if self.reader.as_ref().is_some_and(|r| r.is_asking()) {
            // Only Enter opens and only Esc cancels; other keys wait.
            return match key.code {
                KeyCode::Char('q') if !ctrl => Action::Quit,
                _ => self.answer(key, now),
            };
        }
        match key.code {
            KeyCode::Char('q') if !ctrl => return Action::Quit,
            KeyCode::Char('?') => self.help = true,
            KeyCode::Char('/') if !ctrl && self.reader.is_none() && !self.side_focus => {
                if key.kind == KeyEventKind::Press {
                    self.open_search(src);
                }
            }
            KeyCode::Char('r') if !ctrl => {
                if self.in_trash() {
                    self.begin_trash();
                    self.refresh(src);
                }
                return Action::Retry;
            }
            KeyCode::Char(c @ ('C' | 'R' | 'A' | 'F' | 'O'))
                if !ctrl && (self.reader.is_some() || !self.side_focus) =>
            {
                if key.kind == KeyEventKind::Press && !self.typing() {
                    return self.begin_message(c, src);
                }
            }
            KeyCode::Char('u') if !ctrl && self.reader.is_none() && self.undo_send.is_some() => {
                if key.kind == KeyEventKind::Press {
                    self.undo_send(src);
                }
            }
            KeyCode::Char(c) if !ctrl && (c == 'z' || Command::for_key(c).is_some()) => {
                // A held key repeating is one press; the sidebar and a number
                // being typed take no changes.
                let busy = self.typing() || (self.reader.is_none() && self.side_focus);
                if key.kind == KeyEventKind::Press && !busy {
                    match Command::for_key(c) {
                        Some(command) => self.change(command, src),
                        None => self.undo(src),
                    }
                }
            }
            KeyCode::Char('l')
                if !ctrl && !self.in_trash() && (self.reader.is_some() || !self.side_focus) =>
            {
                if key.kind == KeyEventKind::Press && !self.typing() {
                    self.open_picker(src);
                }
            }
            _ if self.reader.is_some() => {
                let action = self.on_reader_key(key.code, ctrl, now, src);
                self.drop_stale_download();
                return action;
            }
            KeyCode::Esc if self.search.is_some() && !self.side_focus => self.close_search(src),
            KeyCode::Esc => self.open_view(START_VIEW, src),
            _ if self.side_focus => self.on_side_key(key.code, ctrl, src),
            _ => self.on_list_key(key.code, ctrl, src),
        }
        Action::None
    }

    /// `C`, `R`, `A`, `F` start a message; `O` opens Drafts and Outbox.
    fn begin_message(&mut self, key: char, src: &dyn RowSource) -> Action {
        let Some((store, account)) = src.outbox_store() else {
            self.hint = Some("Writing mail is not available here.".into());
            return Action::None;
        };
        if key == 'O' {
            match OutboxScreen::open(store, account) {
                Ok(screen) => self.outbox = Some(screen),
                Err(error) => {
                    log::error!("ui: could not read the outbox: {error}");
                    self.hint = Some("Could not read the outbox.".into());
                }
            }
            return Action::None;
        }
        let now = self.clock.now();
        let kind = match key {
            'R' => MailKind::Reply,
            'A' => MailKind::ReplyAll,
            'F' => MailKind::Forward,
            _ => MailKind::New,
        };
        let mut forwarded = None;
        let draft = if kind == MailKind::New {
            Draft::blank()
        } else {
            let Some(thread) = self.target_thread() else {
                return Action::None;
            };
            let newest = src
                .conversation(thread)
                .ok()
                .and_then(|heads| heads.last().map(|h| h.gm_msgid));
            let original = newest.and_then(|id| store.compose_original(account, id).ok().flatten());
            let Some(original) = original else {
                self.hint = Some("That message is not saved here yet.".into());
                return Action::None;
            };
            match kind {
                MailKind::Forward => {
                    forwarded = Some(original.gm_msgid);
                    crate::compose::forward(&original)
                }
                MailKind::ReplyAll => crate::compose::reply(&original, true, &self.own_address),
                _ => crate::compose::reply(&original, false, &self.own_address),
            }
        };
        match Compose::start(store, account, &draft, now) {
            Ok(mut compose) => {
                if let Some(message) = forwarded {
                    compose.add_forwarded(store, account, message);
                    self.want_forwarded(compose.fill_pending(store, account));
                }
                self.compose = Some(compose);
            }
            Err(error) => {
                log::error!("ui: could not start a draft: {error}");
                self.hint = Some("Could not start a draft.".into());
            }
        }
        Action::None
    }

    /// Remembers which forwarded files still need downloading, once each.
    fn want_forwarded(&mut self, wanted: Vec<(u64, String)>) {
        for item in wanted {
            if !self.forward_asked.contains(&item) {
                self.forward_asked.push(item.clone());
                self.forward_wanted.push(item);
            }
        }
    }

    fn on_compose_key(&mut self, key: KeyEvent, src: &dyn RowSource) -> Action {
        let (Some((store, account)), Some(compose)) = (src.outbox_store(), self.compose.as_mut())
        else {
            self.compose = None;
            return Action::None;
        };
        let now = self.clock.now();
        match compose.on_key(key, store, account, now) {
            ComposeOutcome::Nothing => Action::None,
            ComposeOutcome::Closed { kept } => {
                self.compose = None;
                if kept {
                    self.hint = Some("Saved as a draft. Press O for Drafts and Outbox.".into());
                }
                self.refresh(src);
                Action::None
            }
            ComposeOutcome::Discarded => {
                self.compose = None;
                self.hint = Some("Draft deleted. It is kept for 14 days under O.".into());
                self.refresh(src);
                Action::None
            }
            ComposeOutcome::Queued { id } => {
                self.compose = None;
                self.undo_send = Some((id, now + crate::store::outbox::UNDO_SECS));
                self.hint = Some(if self.reader.is_some() {
                    "Sending in 10 s. Press O, then u, to undo.".into()
                } else {
                    "Sending in 10 s. Press u to undo.".into()
                });
                self.refresh(src);
                Action::OutboxWake
            }
        }
    }

    fn on_outbox_key(&mut self, key: KeyEvent, src: &dyn RowSource) -> Action {
        let (Some((store, account)), Some(screen)) = (src.outbox_store(), self.outbox.as_mut())
        else {
            self.outbox = None;
            return Action::None;
        };
        let now = self.clock.now();
        match screen.on_key(key, store, account, now) {
            OutboxOutcome::Nothing => Action::None,
            OutboxOutcome::Close => {
                self.outbox = None;
                self.refresh(src);
                Action::None
            }
            OutboxOutcome::Wake => {
                self.refresh(src);
                Action::OutboxWake
            }
            OutboxOutcome::Edit(id) => {
                match Compose::open(store, id) {
                    Ok(Some(mut compose)) => {
                        self.want_forwarded(compose.fill_pending(store, account));
                        self.outbox = None;
                        self.compose = Some(compose);
                    }
                    _ => self.hint = Some("That draft cannot be opened.".into()),
                }
                Action::None
            }
        }
    }

    /// `u` right after sending: takes the message back if it is still queued.
    fn undo_send(&mut self, src: &dyn RowSource) {
        let Some((id, _)) = self.undo_send.take() else {
            return;
        };
        let Some((store, _)) = src.outbox_store() else {
            return;
        };
        let now = self.clock.now();
        self.hint = Some(match store.outbox_undo(id, now) {
            Ok(true) => "Taken back. It is a draft again (press O).".into(),
            Ok(false) => "Already sending, too late to undo.".into(),
            Err(error) => {
                log::error!("ui: undo of a send failed: {error}");
                "Could not undo.".into()
            }
        });
        self.refresh(src);
    }

    /// Nothing is open on top of the list: no reader, picker, help or
    /// failure box, compose or Outbox screen. Only then do the keys of the pages before the inbox
    /// (like `S`) apply.
    pub fn is_plain_list(&self) -> bool {
        self.failed.is_none()
            && self.picker.is_none()
            && !self.help
            && self.reader.is_none()
            && self.compose.is_none()
            && self.outbox.is_none()
    }

    /// A link or attachment number is being typed.
    fn typing(&self) -> bool {
        self.reader
            .as_ref()
            .is_some_and(|r| !r.typed().is_empty() || r.typing_file())
    }

    fn dismiss(&mut self, src: &dyn RowSource) {
        let Some(seen) = self.failed.take() else {
            return;
        };
        if let Err(error) = src.dismiss_failed(&seen) {
            log::error!("ui: could not dismiss an error: {error}");
        }
        // Shows the next one, if any.
        self.refresh(src);
    }

    fn open_picker(&mut self, src: &dyn RowSource) {
        let Some(thread) = self.target_thread() else {
            return;
        };
        match src
            .conversation(thread)
            .and_then(|heads| Ok((heads, src.labels()?)))
        {
            Ok((heads, _)) if heads.is_empty() => {}
            Ok((heads, labels)) => {
                self.picker = Picker::new(thread, heads, &labels);
                if self.picker.is_none() {
                    self.hint = Some(actions::NO_LABELS.into());
                }
            }
            Err(error) => {
                log::error!("ui: could not open the labels: {error}");
                self.hint = Some(NOT_READ.into());
            }
        }
    }

    fn on_picker_key(&mut self, key: KeyEvent, ctrl: bool, src: &dyn RowSource) {
        let Some(picker) = &mut self.picker else {
            return;
        };
        let pressed = key.kind == KeyEventKind::Press;
        match key.code {
            KeyCode::Esc => self.picker = None,
            KeyCode::Enter if pressed => self.apply_labels(src),
            KeyCode::Char(' ') if pressed => picker.toggle(),
            KeyCode::Char(' ') => {}
            KeyCode::Char(c) if !ctrl => picker.type_char(c),
            KeyCode::Backspace => picker.erase(),
            KeyCode::Down => picker.step(true),
            KeyCode::Up => picker.step(false),
            _ => {}
        }
    }

    fn apply_labels(&mut self, src: &dyn RowSource) {
        let Some(picker) = self.picker.take() else {
            return;
        };
        let changes = picker.changes();
        let Some((first, _)) = changes.first() else {
            return;
        };
        let words = match (self.can_send, changes.len()) {
            (false, _) => actions::SAVED_FOR_LATER,
            (true, 1) => actions::done_words(first),
            (true, _) => actions::LABELS_CHANGED,
        };
        match src.queue_all(&changes, self.clock.now(), !self.can_send) {
            Ok(()) => {
                self.hint = Some(words.into());
                self.refresh(src);
            }
            Err(error) => {
                log::error!("ui: could not queue a change: {error}");
                self.hint = Some(actions::NOT_QUEUED.into());
            }
        }
    }

    /// A key while a link's address is being asked about.
    fn answer(&mut self, key: KeyEvent, now: Instant) -> Action {
        let Some(reader) = &mut self.reader else {
            return Action::None;
        };
        match key.code {
            KeyCode::Esc => reader.cancel(),
            // A held key repeating is not an answer.
            KeyCode::Enter if key.kind == KeyEventKind::Press => {
                if let Some(url) = reader.confirmed(now) {
                    return Action::Open(url);
                }
            }
            _ => {}
        }
        Action::None
    }

    fn on_reader_key(
        &mut self,
        code: KeyCode,
        ctrl: bool,
        now: Instant,
        src: &dyn RowSource,
    ) -> Action {
        let own = self.own_address.clone();
        let in_trash = self.in_trash();
        let Some(reader) = &mut self.reader else {
            return Action::None;
        };
        let page = to_isize(reader_page(self.height));
        let mut done = Ok(());
        match code {
            KeyCode::Esc if !reader.typed().is_empty() || reader.typing_file() => reader.cancel(),
            KeyCode::Esc if self.downloading.is_some() => {
                self.stop_download();
                if let Some(reader) = &mut self.reader
                    && let Err(error) = reader.set_progress(None, src)
                {
                    self.fail_reader(&error);
                }
                self.hint = Some(failure_words(Failure::Cancelled, 0));
            }
            KeyCode::Esc => self.reader = None,
            KeyCode::Char('u') if !ctrl => self.reader = None,
            KeyCode::Char(c) if c.is_ascii_digit() && !ctrl => {
                reader.type_digit(c);
                let what = if reader.typing_file() {
                    "Attachment"
                } else {
                    "Link"
                };
                self.hint = Some(format!("{what} {}: press Enter", reader.typed()));
            }
            KeyCode::Backspace => reader.erase_digit(),
            KeyCode::Char('a') if !ctrl => {
                reader.start_file();
                self.hint = Some("Attachment: type its number, then Enter".into());
            }
            KeyCode::Char('i') if !ctrl => done = reader.toggle_pictures(reader.current(), src),
            KeyCode::Enter if reader.typing_file() => {
                let number = reader.take_typed().unwrap_or(0);
                return self.pick_file(number.wrapping_sub(1), now);
            }
            KeyCode::Enter if !reader.typed().is_empty() => {
                let number = reader.take_typed().unwrap_or(0);
                if number == 0 || number > reader.links().len() {
                    self.hint = Some(format!("There is no link {number}."));
                } else if !reader.ask(number - 1, now) {
                    self.hint = Some(TOO_SMALL.into());
                }
            }
            KeyCode::Enter => done = reader.toggle(reader.current(), src),
            KeyCode::Char('o') if !ctrl => done = reader.toggle(reader.current(), src),
            KeyCode::Char('j') if !ctrl => self.open_neighbour(true, src),
            KeyCode::Char('k') if !ctrl => self.open_neighbour(false, src),
            KeyCode::Char('n') if !ctrl => reader.step(true),
            KeyCode::Char('p') if !ctrl => reader.step(false),
            KeyCode::Char(';') => match reader.open_all(true, src) {
                Ok(true) => {}
                Ok(false) => self.hint = Some("Opened the newest 100 messages.".into()),
                Err(error) => done = Err(error),
            },
            KeyCode::Char(':') => done = reader.open_all(false, src).map(|_| ()),
            KeyCode::Down => reader.scroll_by(1),
            KeyCode::Up => reader.scroll_by(-1),
            KeyCode::PageDown | KeyCode::Char(' ') => reader.scroll_by(page),
            KeyCode::PageUp => reader.scroll_by(-page),
            KeyCode::Char('d') if ctrl => reader.scroll_by((page / 2).max(1)),
            KeyCode::Char('u') if ctrl => reader.scroll_by(-(page / 2).max(1)),
            KeyCode::Home | KeyCode::Char('g') => reader.scroll_by(isize::MIN),
            KeyCode::End | KeyCode::Char('G') => reader.scroll_by(isize::MAX),
            KeyCode::Char('w') if !ctrl => {
                let url = if in_trash {
                    trash_url(&own, reader.gm_thrid)
                } else {
                    web_url(&own, reader.gm_thrid)
                };
                return Action::Open(url);
            }
            KeyCode::Char('v') if !ctrl => match reader.switch_version(src) {
                Ok(true) => {}
                Ok(false) => self.hint = Some("This message has only one version.".into()),
                Err(error) => done = Err(error),
            },
            KeyCode::Char('t') if !ctrl => done = reader.toggle_quote(reader.current(), src),
            _ => {}
        }
        if let Err(error) = done {
            self.fail_reader(&error);
        }
        Action::None
    }

    /// The open conversation, or the selected one.
    fn target_thread(&self) -> Option<u64> {
        match &self.reader {
            Some(reader) => Some(reader.gm_thrid),
            None => self.row(self.selected).map(|r| r.gm_thrid),
        }
    }

    /// Queues what a key or button asks for, and gives the messages it is
    /// for. `None`: nothing to change.
    fn queue_change(
        &mut self,
        thread: u64,
        command: Command,
        now: i64,
        src: &dyn RowSource,
    ) -> Option<Vec<u64>> {
        let result = src.conversation(thread).and_then(|heads| {
            let (change, messages) = actions::targets(command, &heads);
            if messages.is_empty() {
                return Ok(None);
            }
            src.queue(&messages, change.clone(), now, !self.can_send)?;
            Ok(Some((change, messages)))
        });
        match result {
            Ok(Some((change, messages))) => {
                self.hint = Some(if self.can_send {
                    actions::done_words(&change).into()
                } else {
                    actions::SAVED_FOR_LATER.into()
                });
                Some(messages)
            }
            Ok(None) => {
                if command == Command::Archive {
                    self.hint = Some(actions::NOT_IN_INBOX.into());
                }
                None
            }
            Err(error) => {
                log::error!("ui: could not queue a change: {error}");
                self.hint = Some(actions::NOT_QUEUED.into());
                None
            }
        }
    }

    fn change(&mut self, command: Command, src: &dyn RowSource) {
        // In Trash only a restore can be asked for, and nowhere else.
        if (command == Command::Restore) != self.in_trash() {
            return;
        }
        let Some(thread) = self.target_thread() else {
            return;
        };
        let now = self.clock.now();
        let Some(messages) = self.queue_change(thread, command, now, src) else {
            return;
        };
        let did = match command {
            Command::Archive | Command::Trash => Some(Did::PutAway),
            Command::Spam => Some(Did::Spam),
            // So it is not taken for a read on another device.
            Command::Read => Some(Did::MarkedRead),
            Command::Unread => Some(Did::MarkedUnread),
            Command::Star | Command::Restore => None,
        };
        if let Some(did) = did {
            // The same time as the queued change, so an undo finds it.
            Self::record(did, &messages, now, src);
        }
        // Back to the list, on the next conversation.
        let leaves = self.reader.is_some()
            && matches!(
                command,
                Command::Archive
                    | Command::Trash
                    | Command::Unread
                    | Command::Spam
                    | Command::Restore
            );
        if leaves {
            self.reader = None;
            self.stop_download();
        }
        self.refresh(src);
        if leaves
            && self
                .row(self.selected)
                .is_some_and(|r| r.gm_thrid == thread)
        {
            self.move_by(1, src);
        }
    }

    /// `z`: the newest change still waiting; if none, the marked change of
    /// this conversation.
    fn undo(&mut self, src: &dyn RowSource) {
        let now = self.clock.now();
        // What was written down for a change goes with the change.
        let waiting = src.outbox_store().and_then(|(store, account)| {
            let found = store.focus_waiting(account, now);
            found
                .inspect_err(|error| log::error!("focus: could not read the queue: {error}"))
                .ok()
                .filter(|changes| !changes.is_empty())
                .map(|changes| (store, account, changes))
        });
        let result = src.undo(now).and_then(|undone| match undone {
            Some(undone) => Ok((Some(undone.gm_thrid), actions::UNDONE)),
            None => Ok(match self.target_thread() {
                Some(thread) if src.cancel_stuck(thread)? => (None, actions::CANCELLED),
                _ => (None, actions::NOTHING_TO_UNDO),
            }),
        });
        if let Some((store, account, changes)) = waiting
            && let Err(error) = store.focus_take_back(account, &changes)
        {
            log::error!("focus: could not take a count back: {error}");
        }
        match result {
            Ok((restored, words)) => {
                self.hint = Some(words.into());
                self.refresh(src);
                // An open conversation keeps its place in the list.
                if let Some(thread) = restored
                    && self.reader.as_ref().is_none_or(|r| r.gm_thrid == thread)
                {
                    self.select_thread(thread, src);
                }
            }
            Err(error) => {
                log::error!("ui: could not undo: {error}");
                self.hint = Some(actions::NOT_QUEUED.into());
            }
        }
    }

    fn select_thread(&mut self, thread: u64, src: &dyn RowSource) {
        if let Ok(Some(row)) = src.thread(&self.view, thread)
            && let Ok(position) = src.position(&self.view, row.key())
        {
            self.select(position);
            self.load(src);
        }
    }

    fn pick_file(&mut self, number: usize, now: Instant) -> Action {
        let Some(reader) = &mut self.reader else {
            return Action::None;
        };
        let thread = reader.gm_thrid;
        match reader.pick_file(number, now) {
            FileChoice::Open { message, section } => {
                self.hint = None;
                return Action::OpenFile { message, section };
            }
            FileChoice::Download { message, section } => {
                if self
                    .downloading
                    .as_ref()
                    .is_some_and(|(_, m, s, _)| *m == message && *s == section)
                {
                    self.hint = Some("Already downloading. Esc cancels.".into());
                    return Action::None;
                }
                self.stop_download();
                let cancel = Cancel::default();
                self.downloading = Some((thread, message, section.clone(), cancel.clone()));
                self.hint = Some("Downloading... (Esc cancels)".into());
                return Action::Download {
                    message,
                    section,
                    cancel,
                };
            }
            FileChoice::Refused => self.hint = None,
            FileChoice::TooSmall => self.hint = Some(SMALL_FOR_WARNING.into()),
            FileChoice::Missing => self.hint = Some("There is no such attachment.".into()),
        }
        Action::None
    }

    fn stop_download(&mut self) {
        if let Some((_, _, _, cancel)) = self.downloading.take() {
            cancel.cancel();
        }
    }

    /// A download is only waited for while its conversation is open.
    fn drop_stale_download(&mut self) {
        let open = self.reader.as_ref().map(|r| r.gm_thrid);
        if self
            .downloading
            .as_ref()
            .is_some_and(|(thread, ..)| Some(*thread) != open)
        {
            self.stop_download();
        }
    }

    /// The messages whose attachment names should be asked for now.
    pub fn take_wanted_lists(&mut self) -> Vec<u64> {
        self.reader
            .as_mut()
            .map_or_else(Vec::new, Reader::take_wanted)
    }

    /// A saved file turned out not to be what its name says.
    pub fn refuse_file(&mut self, name: &str, now: Instant) {
        if let Some(reader) = &mut self.reader
            && !reader.refuse_content(name, now)
        {
            self.hint = Some(SMALL_FOR_WARNING.into());
        }
    }

    /// News from the download thread. `now` is a unix time, for the words.
    pub fn on_attachment(&mut self, event: FileEvent, now: i64, src: &dyn RowSource) -> Action {
        self.drop_stale_download();
        let waited = |downloading: &Option<(u64, u64, String, Cancel)>, m: u64, s: &str| {
            downloading
                .as_ref()
                .is_some_and(|(_, message, section, _)| *message == m && section == s)
        };
        let Some(reader) = &mut self.reader else {
            return Action::None;
        };
        let mut action = Action::None;
        let done = match event {
            FileEvent::Listed { message } => reader.names_listed(message, src),
            FileEvent::ListFailed { message, .. } => reader.names_unavailable(message, src),
            FileEvent::Progress {
                message,
                section,
                received,
                total,
            } => {
                if waited(&self.downloading, message, &section) {
                    let percent = (received * 100 / total.max(1)).min(100);
                    self.hint = Some(format!("Downloading {percent}% (Esc cancels)"));
                    reader.set_progress(Some((message, section, percent)), src)
                } else {
                    Ok(())
                }
            }
            FileEvent::Saved { message, section } => {
                if waited(&self.downloading, message, &section) {
                    self.downloading = None;
                    self.hint = None;
                    action = Action::OpenFile { message, section };
                }
                reader
                    .set_progress(None, src)
                    .and_then(|()| reader.files_changed(src))
            }
            FileEvent::Failed {
                message,
                section,
                failure,
            } => {
                if failure != Failure::Cancelled && waited(&self.downloading, message, &section) {
                    self.downloading = None;
                    self.hint = Some(failure_words(failure, now));
                    reader.set_progress(None, src)
                } else {
                    Ok(())
                }
            }
        };
        if let Err(error) = done {
            self.fail_reader(&error);
        }
        action
    }

    /// The older (`true`) or newer conversation of the list.
    fn open_neighbour(&mut self, older: bool, src: &dyn RowSource) {
        let Some(open) = self.reader.as_ref().map(|r| r.gm_thrid) else {
            return;
        };
        // If the open one has left the list, the selected row is already its
        // neighbour.
        let here = self.row(self.selected).is_some_and(|r| r.gm_thrid == open);
        let before = self.selected;
        if here || !older {
            self.move_by(if older { 1 } else { -1 }, src);
            if self.selected == before {
                self.hint = Some("There are no more conversations.".into());
                return;
            }
        }
        self.load(src);
        self.open_selected(src);
    }

    fn on_side_key(&mut self, code: KeyCode, ctrl: bool, src: &dyn RowSource) {
        match code {
            KeyCode::Char('j') | KeyCode::Down if !ctrl => self.move_cursor(true),
            KeyCode::Char('k') | KeyCode::Up if !ctrl => self.move_cursor(false),
            KeyCode::Home | KeyCode::Char('g') => {
                self.cursor = 0;
                self.scroll_side();
            }
            KeyCode::End | KeyCode::Char('G') => {
                let last = self.side.iter().rposition(|e| e.view.is_some());
                self.cursor = last.unwrap_or(0);
                self.scroll_side();
            }
            KeyCode::Enter | KeyCode::Right => self.open_entry(self.cursor, src),
            KeyCode::Char('l') if !ctrl => self.open_entry(self.cursor, src),
            _ => {}
        }
    }

    /// To the next line that can be opened, if there is one.
    fn move_cursor(&mut self, down: bool) {
        let opens = |i: &usize| self.side[*i].view.is_some();
        let next = if down {
            (self.cursor + 1..self.side.len()).find(opens)
        } else {
            (0..self.cursor).rev().find(opens)
        };
        if let Some(next) = next {
            self.cursor = next;
            self.scroll_side();
        }
    }

    fn open_entry(&mut self, index: usize, src: &dyn RowSource) {
        if let Some(view) = self.side.get(index).and_then(|e| e.view.clone()) {
            // Inbox again keeps the tab.
            let same_inbox = matches!(view, View::Inbox(_)) && matches!(self.view, View::Inbox(_));
            self.open_view(if same_inbox { self.view.clone() } else { view }, src);
        }
    }

    fn change_tab(&mut self, forward: bool, src: &dyn RowSource) {
        let Some((shown, current)) = self.tab_line() else {
            return;
        };
        let at = shown.iter().position(|c| *c == current).unwrap_or(0);
        let step = if forward { 1 } else { shown.len() - 1 };
        let next = shown[(at + step) % shown.len()];
        self.open_view(View::Inbox(Some(next)), src);
    }

    fn on_list_key(&mut self, code: KeyCode, ctrl: bool, src: &dyn RowSource) {
        let page = self.list_height.max(1);
        match code {
            KeyCode::Tab => self.change_tab(true, src),
            KeyCode::BackTab => self.change_tab(false, src),
            KeyCode::Left => self.focus_sidebar(),
            KeyCode::Char('h') if !ctrl => self.focus_sidebar(),
            KeyCode::Char('j') | KeyCode::Down if !ctrl => self.move_by(1, src),
            KeyCode::Char('k') | KeyCode::Up if !ctrl => self.move_by(-1, src),
            KeyCode::PageDown => self.move_by(to_isize(page), src),
            KeyCode::PageUp => self.move_by(-to_isize(page), src),
            KeyCode::Char('d') if ctrl => self.move_by(to_isize(page / 2).max(1), src),
            KeyCode::Char('u') if ctrl => self.move_by(-to_isize(page / 2).max(1), src),
            KeyCode::Home | KeyCode::Char('g') => self.select(0),
            KeyCode::End | KeyCode::Char('G') => self.select(self.total.saturating_sub(1)),
            KeyCode::Enter => self.open_selected(src),
            KeyCode::Char('f') if !ctrl => self.open_focus(src),
            _ => {}
        }
    }

    fn focus_sidebar(&mut self) {
        self.side_focus = true;
        self.cursor = self.view_line();
        self.scroll_side();
    }

    fn on_mouse(&mut self, mouse: MouseEvent, now: Instant, src: &dyn RowSource) -> Action {
        let left = matches!(mouse.kind, MouseEventKind::Down(MouseButton::Left));
        if left && let Some(bar) = &mut self.search {
            bar.focus = Focus::List;
        }
        if self.failed.is_some() {
            if left {
                self.dismiss(src);
            }
            return Action::None;
        }
        if let Some(picker) = &mut self.picker {
            let height = self.height.saturating_sub(1);
            match mouse.kind {
                MouseEventKind::ScrollDown => picker.step(true),
                MouseEventKind::ScrollUp => picker.step(false),
                _ if left => match picker.click(mouse.column, mouse.row, self.width, height) {
                    Hit::Apply => self.apply_labels(src),
                    Hit::Cancel => self.picker = None,
                    Hit::Nothing => {}
                },
                _ => {}
            }
            return Action::None;
        }
        if self.help {
            if matches!(mouse.kind, MouseEventKind::Down(_)) {
                self.help = false;
            }
            return Action::None;
        }
        let beside = self.sidebar_width();
        let in_sidebar = if beside > 0 {
            mouse.column < beside
        } else {
            self.side_focus
        };
        let row = usize::from(mouse.row);
        if self.reader.is_some() && !in_sidebar {
            self.on_reader_mouse(mouse, mouse.column.saturating_sub(beside), now, src);
            if let Some(command) = self.button.take() {
                self.change(command, src);
            }
            if std::mem::take(&mut self.labels_button) {
                self.open_picker(src);
            }
            self.drop_stale_download();
            return self.clicked.take().unwrap_or(Action::None);
        }
        match mouse.kind {
            MouseEventKind::ScrollDown if in_sidebar => self.move_cursor(true),
            MouseEventKind::ScrollUp if in_sidebar => self.move_cursor(false),
            MouseEventKind::ScrollDown => self.scroll_view(to_isize(WHEEL_ROWS)),
            MouseEventKind::ScrollUp => self.scroll_view(-to_isize(WHEEL_ROWS)),
            MouseEventKind::Down(MouseButton::Left) if in_sidebar => {
                if row + 1 < usize::from(self.height) {
                    self.open_entry(self.side_top + row, src);
                }
            }
            MouseEventKind::Down(MouseButton::Left) => {
                self.side_focus = false;
                self.click_list(mouse.column.saturating_sub(beside), row, now, src);
            }
            _ => {}
        }
        Action::None
    }

    /// The wheel and clicks on an open conversation. No click opens a link:
    /// it only asks.
    fn on_reader_mouse(
        &mut self,
        mouse: MouseEvent,
        column: u16,
        now: Instant,
        src: &dyn RowSource,
    ) {
        let own = self.own_address.clone();
        let in_trash = self.in_trash();
        let Some(reader) = &mut self.reader else {
            return;
        };
        let asking = reader.is_asking();
        let done = match mouse.kind {
            MouseEventKind::ScrollDown if !asking => {
                reader.scroll_by(to_isize(WHEEL_ROWS));
                Ok(())
            }
            MouseEventKind::ScrollUp if !asking => {
                reader.scroll_by(-to_isize(WHEEL_ROWS));
                Ok(())
            }
            MouseEventKind::Down(MouseButton::Left) if asking => {
                reader.cancel();
                Ok(())
            }
            MouseEventKind::Down(MouseButton::Left) => {
                match reader.target_at(usize::from(column), usize::from(mouse.row)) {
                    Some(Target::Link(n)) => {
                        if !reader.ask(n, now) {
                            self.hint = Some(TOO_SMALL.into());
                        }
                        Ok(())
                    }
                    Some(Target::Message(i)) => reader.toggle(i, src),
                    Some(Target::Quote(i)) => reader.toggle_quote(i, src),
                    Some(Target::Pictures(i)) => reader.toggle_pictures(i, src),
                    Some(Target::File(n)) => {
                        let action = self.pick_file(n, now);
                        self.clicked = Some(action);
                        Ok(())
                    }
                    Some(Target::Change(command)) => {
                        // Handled by the caller.
                        self.button = Some(command);
                        Ok(())
                    }
                    Some(Target::Labels) => {
                        // Handled by the caller.
                        self.labels_button = true;
                        Ok(())
                    }
                    Some(Target::Web) => {
                        // Handled by the caller, as `w` is.
                        let url = if in_trash {
                            trash_url(&own, reader.gm_thrid)
                        } else {
                            web_url(&own, reader.gm_thrid)
                        };
                        self.clicked = Some(Action::Open(url));
                        Ok(())
                    }
                    None => Ok(()),
                }
            }
            _ => Ok(()),
        };
        if let Err(error) = done {
            self.fail_reader(&error);
        }
    }

    /// A click right of the sidebar, `column` counted from the list's edge.
    fn click_list(&mut self, column: u16, row: usize, now: Instant, src: &dyn RowSource) {
        let mut row = row;
        if let Some((shown, current)) = self.tab_line() {
            let Some(below) = row.checked_sub(1) else {
                let columns = usize::from(self.width.saturating_sub(self.sidebar_width()));
                let column = usize::from(column);
                let hit = tabs::spans(shown, current, columns)
                    .into_iter()
                    .find(|(_, x, text)| (*x..*x + super::text::width(text)).contains(&column));
                if let Some((category, ..)) = hit {
                    self.open_view(View::Inbox(Some(category)), src);
                }
                return;
            };
            row = below;
        }
        let index = self.top + row;
        if row < self.list_height && index < self.total {
            self.select(index);
            // The star column.
            if column < STAR_COLUMNS {
                self.last_click = None;
                self.load(src);
                self.change(Command::Star, src);
                return;
            }
            let double = self
                .last_click
                .is_some_and(|(at, when)| at == index && now.duration_since(when) < DOUBLE_CLICK);
            self.last_click = if double { None } else { Some((index, now)) };
            if double {
                self.open_selected(src);
            }
        }
    }

    fn open_selected(&mut self, src: &dyn RowSource) {
        self.load(src);
        let Some(row) = self.row(self.selected) else {
            return;
        };
        let (id, subject) = (row.gm_thrid, row.subject.clone());
        if self.in_trash() && id == trash::MORE {
            self.trash_requests.extend(self.trash.more());
            return;
        }
        match Reader::open(id, &subject, &self.own_address, self.reader_size(), src) {
            Ok(Some(reader)) => {
                let (opened, now) = (reader.opened(), self.clock.now());
                self.reader = Some(reader);
                if self.in_trash() {
                    // Reading in Trash marks nothing read, and the text is
                    // fetched now.
                    self.trash_requests.extend(self.trash.bodies_for(id));
                } else {
                    Self::record(Did::Opened, &opened, now, src);
                    // Opening marks the whole conversation read.
                    if self.queue_change(id, Command::Read, now, src).is_some() {
                        self.refresh(src);
                    }
                }
            }
            Ok(None) => self.hint = Some(NOT_SAVED.into()),
            Err(error) => self.fail_reader(&error),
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

/// One screen of the reader, less a line of overlap.
fn failure_words(failure: Failure, now: i64) -> String {
    match failure {
        Failure::Offline => "Not downloaded yet, and you are offline.".into(),
        Failure::SignIn => "Gmail refused the login, so nothing can be downloaded.".into(),
        Failure::ConnectionLost => "The connection was lost. Nothing was saved.".into(),
        Failure::Busy => "Another tgm run is using the mailbox. Try later.".into(),
        Failure::Budget { until } => format!(
            "Today's download limit is reached. Try again after {}.",
            format_clock(until, now)
        ),
        Failure::Throttled { until } => format!(
            "Gmail asks to slow down. Try again after {}.",
            format_clock(until, now)
        ),
        Failure::TooBig => "This attachment is too big to download here.".into(),
        Failure::Gone => "Gmail no longer has this attachment.".into(),
        Failure::Incomplete => "The download was incomplete. Nothing was saved.".into(),
        Failure::Cancelled => "Download cancelled.".into(),
        Failure::Other => "Could not download the attachment.".into(),
    }
}

fn reader_page(height: u16) -> usize {
    usize::from(height.saturating_sub(2)).max(1)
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
            marker: false,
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
        fn count(&self, _: &View) -> Result<usize, StoreError> {
            Ok(self.rows.borrow().len())
        }

        fn page(
            &self,
            _: &View,
            offset: usize,
            limit: usize,
        ) -> Result<Vec<ThreadRow>, StoreError> {
            let rows = self.rows.borrow();
            let page: Vec<_> = rows.iter().skip(offset).take(limit).cloned().collect();
            self.read.set(self.read.get() + page.len());
            self.pages.set(self.pages.get() + 1);
            Ok(page)
        }

        fn thread(&self, _: &View, id: u64) -> Result<Option<ThreadRow>, StoreError> {
            Ok(self
                .rows
                .borrow()
                .iter()
                .find(|r| r.gm_thrid == id)
                .cloned())
        }

        fn position(&self, _: &View, key: (i64, i64)) -> Result<usize, StoreError> {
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
    fn ui_app_is_not_a_plain_list_while_compose_or_the_outbox_is_open() {
        let dir = std::env::temp_dir().join(format!("tg-plain-list-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = crate::secrets::key_from_passphrase("k").unwrap();
        let store = Store::open(&dir.join("mail.db"), &key).unwrap();
        let account = store.add_account("me@gmail.com").unwrap();
        let src = Fake::new(3);
        let mut app = app(&src, 11);
        assert!(app.is_plain_list());
        app.outbox = Some(OutboxScreen::open(&store, account).unwrap());
        assert!(!app.is_plain_list());
        app.outbox = None;
        let id = store.outbox_create(account, &Draft::blank(), 100).unwrap();
        app.compose = Compose::open(&store, id).unwrap();
        assert!(app.compose.is_some());
        assert!(!app.is_plain_list());
        app.compose = None;
        assert!(app.is_plain_list());
        let _ = std::fs::remove_dir_all(&dir);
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
        assert_eq!(
            empty.empty_message().as_deref(),
            Some("Downloading your mail...")
        );
        empty.set_status(SyncStatus::Offline { retry_in: None });
        assert_eq!(
            empty.empty_message().as_deref(),
            Some("Offline. Nothing is saved yet.")
        );
        empty.set_status(SyncStatus::UpToDate);
        assert_eq!(
            empty.empty_message().as_deref(),
            Some("Your inbox is empty.")
        );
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
        assert_eq!(app.hint.as_deref(), Some(NOT_SAVED));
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
        assert_eq!(app.hint.as_deref(), Some(NOT_SAVED));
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
