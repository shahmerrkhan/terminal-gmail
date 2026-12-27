//! The Trash list (step 14b). It lives in memory only: nothing in it is ever
//! written to the database or to disk, and it is dropped when the person
//! leaves Trash. Only a restore request (message and thread IDs) reaches the
//! queue.
//!
//! The list has the same shape as the saved lists, so the usual list and
//! reader draw it: [`TrashSource`] answers as a [`RowSource`] while the Trash
//! view is open and passes everything else on to the real source. It must pass
//! on every method it does not answer itself (the defaults do nothing).
//!
//! A message is hidden while its restore waits, and once the sender has said
//! it was restored (or found nowhere). Any other way a restore leaves the
//! queue (undone, cancelled, replaced by a newer change) shows the message
//! again. A restore that is held, or was refused too often, shows the message
//! with the marker.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard};

use super::app::RowSource;
use super::focus::FocusHandle;
use super::search::{Reply as SearchReply, ResultsHandle};
use crate::imap::trash::Listed;
use crate::store::StoreError;
use crate::store::attachments::StoredAttachment;
use crate::store::conversation::{Body, MessageHead};
use crate::store::labels::{Category, Label};
use crate::store::messages::{body_state, clean_body, clean_line, flag};
use crate::store::queue::{Change, Failed, Undone};
use crate::store::threads::{ThreadRow, View};
use crate::sync::trash::{BodyItem, Event, Failure, Head, Request};

/// The thread number of the "load more" row. No real thread has it.
pub const MORE: u64 = 0;
/// Conversations loaded at a time.
pub const PAGE: usize = 50;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
enum Phase {
    #[default]
    Idle,
    /// Nothing is shown yet.
    Loading,
    Ready,
    Failed(Failure),
}

#[derive(Default)]
struct State {
    active: bool,
    /// The number of the load that is wanted. Older answers are dropped.
    generation: u64,
    phase: Phase,
    validity: u32,
    /// Every message in Trash, from the ID list.
    entries: Vec<Listed>,
    /// Thread IDs, newest first.
    order: Vec<u64>,
    /// How many of `order` have had their headers asked for.
    shown: usize,
    heads: HashMap<u64, Head>,
    loaded: HashSet<u64>,
    bodies: HashMap<u64, (String, String, bool)>,
    asked: HashSet<u64>,
    /// No longer in Trash (answered "gone").
    gone: HashSet<u64>,
    /// Restored, or found nowhere, as the sender reported.
    restored: HashSet<u64>,
}

/// The shared list: the screen and the source it hands out use the same one.
#[derive(Clone, Default)]
pub struct TrashHandle(Arc<Mutex<State>>);

fn newest_first(a: &ThreadRow, b: &ThreadRow) -> std::cmp::Ordering {
    b.key().cmp(&a.key())
}

impl TrashHandle {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn is_active(&self) -> bool {
        self.lock().active
    }

    /// Trash was opened: drops what was there and starts load number
    /// `generation + 1`, which is returned.
    pub fn begin(&self) -> u64 {
        let mut s = self.lock();
        let next = s.generation + 1;
        *s = State {
            active: true,
            generation: next,
            phase: Phase::Loading,
            ..State::default()
        };
        next
    }

    /// Trash was left: everything is dropped, and answers still on their way
    /// are no longer wanted.
    pub fn leave(&self) {
        let mut s = self.lock();
        let next = s.generation + 1;
        *s = State {
            generation: next,
            ..State::default()
        };
    }

    /// The sender says a restore ended for this message.
    pub fn restored(&self, msgid: u64) {
        let mut s = self.lock();
        if s.active {
            s.restored.insert(msgid);
        }
    }

    /// Why the list is empty, in words, when it is.
    pub fn empty_message(&self) -> &'static str {
        match self.lock().phase {
            Phase::Idle | Phase::Loading => "Loading Trash...",
            Phase::Ready => "Trash is empty.",
            Phase::Failed(failure) => failure_words(failure),
        }
    }

    /// Takes in an answer from the Trash thread. Returns what the screen
    /// should do about it.
    pub fn apply(&self, event: Event) -> Applied {
        let mut s = self.lock();
        let mut out = Applied::default();
        let current = |generation: u64, s: &State| s.active && generation == s.generation;
        match event {
            Event::Listed {
                generation,
                validity,
                entries,
            } if current(generation, &s) => {
                s.validity = validity;
                let mut newest: HashMap<u64, i64> = HashMap::new();
                for e in &entries {
                    let at = newest.entry(e.thrid).or_insert(e.date);
                    *at = (*at).max(e.date);
                }
                let mut order: Vec<u64> = newest.keys().copied().collect();
                order.sort_by_key(|id| std::cmp::Reverse((newest[id], *id)));
                s.entries = entries;
                s.order = order;
                s.shown = PAGE.min(s.order.len());
                s.phase = if s.order.is_empty() {
                    Phase::Ready
                } else {
                    Phase::Loading
                };
                let wanted: Vec<u64> = s.order[..s.shown].to_vec();
                out.requests.extend(s.headers_for(&wanted));
                out.changed = true;
            }
            Event::Headers { generation, heads } if current(generation, &s) => {
                for head in heads {
                    // A UID that is another message now is not believed.
                    let known = s
                        .entries
                        .iter()
                        .any(|e| e.uid == head.uid && e.msgid == head.msgid);
                    if !known {
                        continue;
                    }
                    s.loaded.insert(head.thrid);
                    s.heads.insert(head.msgid, clean_head(head));
                }
                s.phase = Phase::Ready;
                out.changed = true;
            }
            Event::Body {
                generation,
                msgid,
                text,
                html,
                partly,
            } if current(generation, &s) => {
                if s.heads.contains_key(&msgid) {
                    s.bodies
                        .insert(msgid, (clean_body(&text), clean_body(&html), partly));
                    out.changed = true;
                }
            }
            Event::Gone { generation, msgid } if current(generation, &s) => {
                s.gone.insert(msgid);
                out.gone = true;
                out.changed = true;
            }
            Event::Failed {
                generation,
                failure,
            } if current(generation, &s) => {
                if failure == Failure::Changed {
                    out.reload = true;
                } else if s.heads.is_empty() && s.phase == Phase::Loading {
                    s.phase = Phase::Failed(failure);
                } else {
                    // Rows are on screen: say it, and let `r` try again.
                    s.asked.clear();
                    out.failure = Some(failure);
                }
                out.changed = true;
            }
            _ => {}
        }
        out
    }

    /// The next page of conversations, if there is one.
    pub fn more(&self) -> Option<Request> {
        let mut s = self.lock();
        if !s.active || s.shown >= s.order.len() {
            return None;
        }
        let from = s.shown;
        s.shown = (s.shown + PAGE).min(s.order.len());
        let wanted: Vec<u64> = s.order[from..s.shown].to_vec();
        s.headers_for(&wanted)
    }

    /// The text of the messages of one conversation that has not been asked
    /// for yet.
    pub fn bodies_for(&self, thread: u64) -> Option<Request> {
        let mut s = self.lock();
        if !s.active {
            return None;
        }
        let mut items = Vec::new();
        for entry in s.entries.clone() {
            if entry.thrid != thread
                || s.asked.contains(&entry.msgid)
                || s.gone.contains(&entry.msgid)
            {
                continue;
            }
            let Some(head) = s.heads.get(&entry.msgid) else {
                continue;
            };
            items.push(BodyItem {
                uid: entry.uid,
                msgid: entry.msgid,
                parts: head.parts.clone(),
            });
        }
        if items.is_empty() {
            return None;
        }
        for item in &items {
            s.asked.insert(item.msgid);
        }
        Some(Request::Bodies {
            generation: s.generation,
            validity: s.validity,
            items,
        })
    }

    /// Thread of each message, for what a restore needs. Messages that are not
    /// in the list are left out.
    pub fn pairs(&self, msgids: &[u64]) -> Vec<(u64, u64)> {
        let s = self.lock();
        msgids
            .iter()
            .filter_map(|id| s.heads.get(id).map(|h| (*id, h.thrid)))
            .collect()
    }

    fn rows(&self, waiting: &HashMap<u64, bool>) -> Vec<ThreadRow> {
        let s = self.lock();
        let mut rows: Vec<ThreadRow> = s
            .order
            .iter()
            .take(s.shown)
            .filter(|id| s.loaded.contains(id))
            .filter_map(|id| s.row(*id, waiting))
            .collect();
        rows.sort_by(newest_first);
        if s.shown < s.order.len() && s.phase == Phase::Ready {
            rows.push(ThreadRow {
                gm_thrid: MORE,
                last_date: i64::MIN,
                msg_count: 0,
                unread_count: 0,
                starred: false,
                subject: "Load more...".into(),
                senders: Vec::new(),
                preview: String::new(),
                partial: false,
                marker: false,
            });
        }
        rows
    }

    fn conversation(&self, thread: u64, waiting: &HashMap<u64, bool>) -> Vec<MessageHead> {
        let s = self.lock();
        s.visible(thread, waiting)
            .into_iter()
            .map(|h| s.message_head(h, waiting))
            .collect()
    }

    fn body(&self, msgid: u64) -> Body {
        let s = self.lock();
        s.bodies
            .get(&msgid)
            .map(|(text, html, _)| Body {
                text: text.clone(),
                html: html.clone(),
            })
            .unwrap_or_default()
    }

    fn attachments(&self, msgid: u64) -> Vec<StoredAttachment> {
        let s = self.lock();
        s.heads
            .get(&msgid)
            .map(|h| {
                h.files
                    .iter()
                    .map(|file| StoredAttachment {
                        file: file.clone(),
                        size: None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }
}

/// What the screen does after an answer.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Applied {
    /// More to ask the Trash thread.
    pub requests: Vec<Request>,
    /// Read the list again.
    pub changed: bool,
    /// Something could not be fetched while rows are shown.
    pub failure: Option<Failure>,
    /// Trash was reset: load it again from the start.
    pub reload: bool,
    /// A message turned out not to be in Trash any more.
    pub gone: bool,
}

impl State {
    fn headers_for(&self, threads: &[u64]) -> Option<Request> {
        let wanted: HashSet<u64> = threads.iter().copied().collect();
        let uids: Vec<u32> = self
            .entries
            .iter()
            .filter(|e| wanted.contains(&e.thrid))
            .map(|e| e.uid)
            .collect();
        (!uids.is_empty()).then_some(Request::Headers {
            generation: self.generation,
            validity: self.validity,
            uids,
        })
    }

    fn hidden(&self, msgid: u64, waiting: &HashMap<u64, bool>) -> bool {
        self.restored.contains(&msgid)
            || self.gone.contains(&msgid)
            || waiting.get(&msgid) == Some(&false)
    }

    /// The messages of a thread that are shown, oldest first.
    fn visible(&self, thread: u64, waiting: &HashMap<u64, bool>) -> Vec<&Head> {
        let mut out: Vec<&Head> = self
            .heads
            .values()
            .filter(|h| h.thrid == thread && !self.hidden(h.msgid, waiting))
            .collect();
        out.sort_by_key(|h| (h.date, h.msgid));
        out
    }

    fn row(&self, thread: u64, waiting: &HashMap<u64, bool>) -> Option<ThreadRow> {
        let shown = self.visible(thread, waiting);
        let oldest = shown.first()?;
        let mut senders: Vec<String> = Vec::new();
        for h in &shown {
            if !senders.contains(&h.from) && senders.len() < 5 {
                senders.push(h.from.clone());
            }
        }
        Some(ThreadRow {
            gm_thrid: thread,
            last_date: shown.iter().map(|h| h.date).max().unwrap_or(0),
            msg_count: u32::try_from(shown.len()).unwrap_or(u32::MAX),
            unread_count: u32::try_from(shown.iter().filter(|h| h.flags & flag::SEEN == 0).count())
                .unwrap_or(u32::MAX),
            starred: shown.iter().any(|h| h.flags & flag::FLAGGED != 0),
            subject: oldest.subject.clone(),
            senders,
            preview: String::new(),
            partial: false,
            marker: shown.iter().any(|h| waiting.contains_key(&h.msgid)),
        })
    }

    fn message_head(&self, h: &Head, waiting: &HashMap<u64, bool>) -> MessageHead {
        let state = match self.bodies.get(&h.msgid) {
            None => body_state::LOADING,
            Some((_, _, true)) => body_state::PARTLY,
            Some(_) => body_state::COMPLETE,
        };
        MessageHead {
            gm_msgid: h.msgid,
            from: h.from.clone(),
            to: h.to.clone(),
            cc: h.cc.clone(),
            date: h.date,
            flags: h.flags,
            labels: h.labels.clone(),
            attachments: h.attachments,
            body_state: state,
            reply: false,
            preview: String::new(),
            marker: waiting.contains_key(&h.msgid),
        }
    }
}

/// Mail text is untrusted and skips the database, which would clean it.
fn clean_head(mut head: Head) -> Head {
    head.subject = clean_line(&head.subject);
    head.from = clean_line(&head.from);
    head.to = clean_line(&head.to);
    head.cc = clean_line(&head.cc);
    head.labels = clean_body(&head.labels);
    for file in &mut head.files {
        file.name = clean_line(&file.name);
    }
    head
}

/// The words for a failure, when there is nothing else to show.
pub fn failure_words(failure: Failure) -> &'static str {
    match failure {
        Failure::Offline => {
            "No connection to Gmail, so Trash cannot be shown. Press r to try again."
        }
        Failure::SignIn => "Gmail did not accept the login, so Trash cannot be shown.",
        Failure::ConnectionLost => "The connection to Gmail was lost. Press r to try again.",
        Failure::Busy => "Trash works in the window that is syncing. Use that one.",
        Failure::Budget { .. } => {
            "The daily download limit is used up, so Trash cannot be shown until tomorrow."
        }
        Failure::NoTrash => {
            "Gmail does not show Trash over IMAP. In Gmail settings, under Labels, turn on Show in IMAP for Trash."
        }
        Failure::Changed | Failure::Other => "Trash could not be read. Press r to try again.",
    }
}

/// Answers as the list while Trash is open; everything else goes to `base`.
pub struct TrashSource<'a> {
    base: &'a dyn RowSource,
    trash: TrashHandle,
    /// The search results held for `View::Search`, and what runs a search.
    results: Option<ResultsHandle>,
    find: Option<&'a SearchFn<'a>>,
    /// Which conversations the focus view has.
    focus: Option<FocusHandle>,
}

/// Runs a search: the query text, rows to skip, rows wanted.
pub type SearchFn<'a> = dyn Fn(&str, usize, usize) -> SearchReply + 'a;

impl<'a> TrashSource<'a> {
    pub fn new(base: &'a dyn RowSource, trash: TrashHandle) -> Self {
        Self {
            base,
            trash,
            results: None,
            find: None,
            focus: None,
        }
    }

    /// Also answers for the search view from `results`, and runs searches
    /// with `find`.
    pub fn with_search(mut self, results: ResultsHandle, find: &'a SearchFn<'a>) -> Self {
        self.results = Some(results);
        self.find = Some(find);
        self
    }

    /// Also answers for the focus view: which rows, from `focus`; what is in
    /// them, from the database.
    pub fn with_focus(mut self, focus: FocusHandle) -> Self {
        self.focus = Some(focus);
        self
    }

    fn focused(&self, view: &View) -> Option<&FocusHandle> {
        self.focus.as_ref().filter(|_| *view == View::Focus)
    }

    fn found(&self, view: &View) -> Option<Vec<ThreadRow>> {
        match (&self.results, view) {
            (Some(results), View::Search) => Some(results.rows()),
            _ => None,
        }
    }

    fn waiting(&self) -> Result<HashMap<u64, bool>, StoreError> {
        Ok(self.base.waiting_restores()?.into_iter().collect())
    }

    fn open(&self) -> bool {
        self.trash.is_active()
    }
}

impl RowSource for TrashSource<'_> {
    fn count(&self, view: &View) -> Result<usize, StoreError> {
        if let Some(focus) = self.focused(view) {
            return Ok(focus.len());
        }
        if let Some(rows) = self.found(view) {
            return Ok(rows.len());
        }
        if *view == View::Trash {
            return Ok(self.trash.rows(&self.waiting()?).len());
        }
        self.base.count(view)
    }

    fn page(&self, view: &View, offset: usize, limit: usize) -> Result<Vec<ThreadRow>, StoreError> {
        if let Some(focus) = self.focused(view) {
            return self.base.threads(&focus.ids(offset, limit));
        }
        if let Some(rows) = self.found(view) {
            return Ok(rows.into_iter().skip(offset).take(limit).collect());
        }
        if *view == View::Trash {
            let rows = self.trash.rows(&self.waiting()?);
            return Ok(rows.into_iter().skip(offset).take(limit).collect());
        }
        self.base.page(view, offset, limit)
    }

    fn thread(&self, view: &View, gm_thrid: u64) -> Result<Option<ThreadRow>, StoreError> {
        if let Some(focus) = self.focused(view) {
            if !focus.has(gm_thrid) {
                return Ok(None);
            }
            return Ok(self.base.threads(&[gm_thrid])?.pop());
        }
        if let Some(rows) = self.found(view) {
            return Ok(rows.into_iter().find(|r| r.gm_thrid == gm_thrid));
        }
        if *view == View::Trash {
            let rows = self.trash.rows(&self.waiting()?);
            return Ok(rows.into_iter().find(|r| r.gm_thrid == gm_thrid));
        }
        self.base.thread(view, gm_thrid)
    }

    fn position(&self, view: &View, key: (i64, i64)) -> Result<usize, StoreError> {
        if let Some(focus) = self.focused(view) {
            return Ok(focus.position(key));
        }
        if let Some(rows) = self.found(view) {
            return Ok(rows.iter().filter(|r| r.key() > key).count());
        }
        if *view == View::Trash {
            let rows = self.trash.rows(&self.waiting()?);
            return Ok(rows.iter().filter(|r| r.key() > key).count());
        }
        self.base.position(view, key)
    }

    fn threads(&self, ids: &[u64]) -> Result<Vec<ThreadRow>, StoreError> {
        self.base.threads(ids)
    }

    fn inbox_order(&self) -> Result<Vec<(i64, u64)>, StoreError> {
        self.base.inbox_order()
    }

    fn search(&self, query: &str, skip: usize, limit: usize) -> SearchReply {
        match self.find {
            Some(find) => find(query, skip, limit),
            None => self.base.search(query, skip, limit),
        }
    }

    fn tabs(&self) -> Result<Vec<Category>, StoreError> {
        self.base.tabs()
    }

    fn labels(&self) -> Result<Vec<Label>, StoreError> {
        self.base.labels()
    }

    fn conversation(&self, gm_thrid: u64) -> Result<Vec<MessageHead>, StoreError> {
        if self.open() {
            return Ok(self.trash.conversation(gm_thrid, &self.waiting()?));
        }
        self.base.conversation(gm_thrid)
    }

    fn body(&self, gm_msgid: u64) -> Result<Body, StoreError> {
        if self.open() {
            return Ok(self.trash.body(gm_msgid));
        }
        self.base.body(gm_msgid)
    }

    fn attachments(&self, gm_msgid: u64) -> Result<Vec<StoredAttachment>, StoreError> {
        if self.open() {
            return Ok(self.trash.attachments(gm_msgid));
        }
        self.base.attachments(gm_msgid)
    }

    fn queue(
        &self,
        msgids: &[u64],
        change: Change,
        now: i64,
        held: bool,
    ) -> Result<(), StoreError> {
        if change == Change::Restore {
            let items = self.trash.pairs(msgids);
            return self.base.queue_restore(&items, now, held);
        }
        self.base.queue(msgids, change, now, held)
    }

    fn queue_all(
        &self,
        changes: &[(Change, Vec<u64>)],
        now: i64,
        held: bool,
    ) -> Result<(), StoreError> {
        self.base.queue_all(changes, now, held)
    }

    fn queue_restore(&self, items: &[(u64, u64)], now: i64, held: bool) -> Result<(), StoreError> {
        self.base.queue_restore(items, now, held)
    }

    fn failed_changes(&self) -> Result<Vec<Failed>, StoreError> {
        self.base.failed_changes()
    }

    fn dismiss_failed(&self, seen: &Failed) -> Result<(), StoreError> {
        self.base.dismiss_failed(seen)
    }

    fn undo(&self, now: i64) -> Result<Option<Undone>, StoreError> {
        self.base.undo(now)
    }

    fn cancel_stuck(&self, gm_thrid: u64) -> Result<bool, StoreError> {
        if self.open() {
            return self.base.cancel_stuck_restores(gm_thrid);
        }
        self.base.cancel_stuck(gm_thrid)
    }

    fn cancel_stuck_restores(&self, gm_thrid: u64) -> Result<bool, StoreError> {
        self.base.cancel_stuck_restores(gm_thrid)
    }

    fn waiting_restores(&self) -> Result<Vec<(u64, bool)>, StoreError> {
        self.base.waiting_restores()
    }

    fn is_trash(&self) -> bool {
        self.open()
    }
    fn outbox_store(&self) -> Option<(&crate::store::Store, i64)> {
        self.base.outbox_store()
    }
}
