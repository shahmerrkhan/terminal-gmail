//! The focus view's list, worked out on a thread of its own so the screen
//! never waits for it. The thread has its own read-only connection. It keeps
//! what the rules say about each email in memory, so only new or changed mail
//! is read again, or everything when the rules change. Habits are counted
//! again at each look, from what the index holds (no mail text).
//!
//! The screen asks for a look ([`FocusHandle::look`]) whenever it reads its
//! list again. A look at a database that did not change costs nothing. Rules
//! and mail are private: nothing here logs them.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::thread::JoinHandle;

use crate::focus::common::{Words, is_stop_word};
use crate::focus::habits::{Did, Outcome, Record, Sender, outcome};
use crate::focus::rules::Match;
use crate::focus::{History, Mail, Reason, settle, stored_address};
use crate::search::words::words;
use crate::store::focus::{HistoryMail, InboxMail, SavedRules};
use crate::store::messages::flag;
use crate::store::{Store, StoreError};

/// How many emails are read from the store at a time.
const CHUNK: usize = 200;

/// The conversations that show, as last worked out.
#[derive(Default)]
struct Found {
    /// Why each one shows: the reason of its newest email that shows.
    reasons: HashMap<u64, Reason>,
    /// The words of each set that [`Reason::Set`] names.
    sets: Vec<String>,
    no_rules: bool,
}

#[derive(Default)]
struct State {
    /// The thread is there and takes requests.
    running: bool,
    quit: bool,
    /// Looks asked for, and the last one answered.
    asked: u64,
    answered: u64,
    /// Emails read and emails to read in the look that is running.
    progress: (usize, usize),
    found: Option<Arc<Found>>,
    failed: bool,
    /// Something new to show since [`FocusHandle::take_news`].
    news: bool,
    /// What the screen lists: date and conversation, newest first.
    order: Vec<(i64, u64)>,
}

/// The shared list: the app, the row source and the thread use the same one.
#[derive(Clone, Default)]
pub struct FocusHandle(Arc<(Mutex<State>, Condvar)>);

impl FocusHandle {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.0
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Asks the thread to look at the database again.
    pub fn look(&self) {
        let mut s = self.lock();
        if s.running {
            s.asked += 1;
            self.0.1.notify_all();
        }
    }

    /// A look was asked for and is not finished.
    pub fn is_busy(&self) -> bool {
        let s = self.lock();
        s.running && s.asked != s.answered
    }

    /// Whether the list changed since the last call.
    pub fn take_news(&self) -> bool {
        std::mem::take(&mut self.lock().news)
    }

    /// Puts the conversations that show in the order of `inbox` (date and
    /// conversation, newest first). What has left the inbox leaves the list
    /// at once, without waiting for the thread.
    pub fn arrange(&self, inbox: &[(i64, u64)]) {
        let mut s = self.lock();
        s.order = match &s.found {
            Some(found) => inbox
                .iter()
                .filter(|(_, thread)| found.reasons.contains_key(thread))
                .copied()
                .collect(),
            None => Vec::new(),
        };
    }

    pub fn len(&self) -> usize {
        self.lock().order.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn has(&self, thread: u64) -> bool {
        self.lock().order.iter().any(|(_, t)| *t == thread)
    }

    /// The conversations at these positions of the list.
    pub fn ids(&self, offset: usize, limit: usize) -> Vec<u64> {
        let s = self.lock();
        let rows = s.order.iter().skip(offset).take(limit);
        rows.map(|(_, thread)| *thread).collect()
    }

    /// How many conversations come before this one.
    pub fn position(&self, key: (i64, i64)) -> usize {
        let before = |row: &(i64, u64)| (row.0, i64::try_from(row.1).unwrap_or(0)) > key;
        self.lock().order.partition_point(before)
    }

    /// Why a conversation is in the list, in words. It can hold the owner's
    /// own rule: show it, never log it.
    pub fn why(&self, thread: u64) -> Option<String> {
        let found = self.lock().found.clone()?;
        Some(match *found.reasons.get(&thread)? {
            Reason::GoldAddress => "You added this address".into(),
            Reason::Set(at) => format!("Set: {}", found.sets.get(at)?),
            Reason::Answered => "You replied to this sender or starred their mail".into(),
            Reason::UsuallyOpened => "You usually open this sender".into(),
            Reason::Words => "You usually open mail like this".into(),
            Reason::BlockedButUnclear => "A set matches, but so does its blocked word".into(),
            Reason::Unclear => "You know this sender, and nothing says to hide them".into(),
            // These hide.
            Reason::Spam | Reason::UsuallyPutAway | Reason::NewSender => return None,
        })
    }

    /// The words in the list when there are no rows.
    pub fn empty_words(&self) -> String {
        let s = self.lock();
        match &s.found {
            Some(found) if found.no_rules => {
                "No focus rules yet. Press S, then f, to add your first one.".into()
            }
            Some(_) => "Nothing in your inbox matches your rules or habits.".into(),
            None if s.failed => "Could not work out the focus list.".into(),
            None => {
                let (done, total) = s.progress;
                let percent = (done * 100).checked_div(total).unwrap_or(0);
                format!("Finding the mail that matters... {percent}%")
            }
        }
    }

    fn update(&self, change: impl FnOnce(&mut State)) {
        change(&mut self.lock());
    }

    /// Waits until there is something to do. `None`: the screen has ended.
    fn next(&self) -> Option<u64> {
        let waiting = |s: &mut State| !s.quit && s.asked == s.answered;
        let s = self
            .0
            .1
            .wait_while(self.lock(), waiting)
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        (!s.quit).then_some(s.asked)
    }
}

/// Why a look ended early.
#[derive(Debug)]
enum Stop {
    Store(StoreError),
    /// The screen has ended.
    Quit,
}

impl From<StoreError> for Stop {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// What the rules say about one email, and what that was made from.
struct Checked {
    mark: (u64, i64, bool),
    found: Match,
}

/// What the habits need of one email. Senders and words are kept as numbers.
struct Known {
    body_state: i64,
    sender: u32,
    /// The different words of the subject that can say something.
    words: Box<[u32]>,
}

/// Gives each text a number of its own.
#[derive(Default)]
struct Numbers(HashMap<String, u32>);

impl Numbers {
    fn of(&mut self, text: String) -> u32 {
        let next = u32::try_from(self.0.len()).unwrap_or(u32::MAX);
        *self.0.entry(text).or_insert(next)
    }
}

/// One email of a conversation, while the habits are counted.
struct Entry {
    id: u64,
    date: i64,
    flags: i64,
    sender: u32,
    own: bool,
}

/// The habits as of one look.
#[derive(Default)]
struct Habits {
    senders: HashMap<u32, Sender>,
    words: Words,
}

/// What the thread remembers between looks.
#[derive(Default)]
struct Engine {
    /// The database's change counter at the last finished look, and the day:
    /// habits fade even when nothing changes.
    seen: Option<(i64, i64)>,
    rules: SavedRules,
    checked: HashMap<u64, Checked>,
    known: HashMap<u64, Known>,
    numbers: Numbers,
    /// For a conversation the owner wrote in: how many emails it had, and
    /// which of them answer one of the owner's.
    answers: HashMap<u64, (usize, Vec<u64>)>,
}

fn is_label(label: &str, name: &str) -> bool {
    label.trim_start_matches('\\') == name && label.starts_with('\\')
}

fn mark(mail: &InboxMail) -> (u64, i64, bool) {
    (mail.gm_thrid, mail.body_state, mail.body_empty)
}

impl Engine {
    /// Works the list out again. `None`: nothing changed since the last look.
    /// `progress` hears how many emails are read, and says `false` to stop.
    fn look(
        &mut self,
        store: &Store,
        account_id: i64,
        now: i64,
        progress: &dyn Fn(usize, usize) -> bool,
    ) -> Result<Option<Found>, Stop> {
        // Read first: what changes during the look is seen at the next one.
        let version = (store.data_version()?, now.div_euclid(86_400));
        if self.seen == Some(version) {
            return Ok(None);
        }
        let saved = store.focus_rules(account_id)?;
        if saved != self.rules {
            self.checked.clear();
            self.rules = saved;
        }
        let (rules, places) = self.rules.compile();
        let inbox = store.focus_inbox(account_id)?;
        let here: HashSet<u64> = inbox.iter().map(|m| m.gm_msgid).collect();
        self.checked.retain(|id, _| here.contains(id));

        let mut to_read: Vec<&InboxMail> = Vec::new();
        for mail in &inbox {
            let known = self.checked.get(&mail.gm_msgid);
            if known.is_some_and(|d| d.mark == mark(mail)) {
                continue;
            }
            let short = Mail::from_stored(&mail.from, "", "", "");
            if rules.needs_words(&short) {
                to_read.push(mail);
                continue;
            }
            let (mark, found) = (mark(mail), rules.check(&short));
            self.checked.insert(mail.gm_msgid, Checked { mark, found });
        }
        for (at, chunk) in to_read.chunks(CHUNK).enumerate() {
            if !progress(at * CHUNK, to_read.len()) {
                return Err(Stop::Quit);
            }
            let ids: Vec<u64> = chunk.iter().map(|m| m.gm_msgid).collect();
            let marks: HashMap<u64, _> = chunk.iter().map(|m| (m.gm_msgid, mark(m))).collect();
            for text in store.search_texts(account_id, &ids)? {
                let mail = Mail::from_stored(
                    &text.from_addr,
                    &text.subject,
                    &text.body_text,
                    &text.body_html,
                );
                if let Some(&mark) = marks.get(&text.gm_msgid) {
                    let found = rules.check(&mail);
                    self.checked.insert(text.gm_msgid, Checked { mark, found });
                }
            }
        }

        let habits = self.learn(store, account_id, now)?;
        let mut reasons = HashMap::new();
        // Oldest first, so the newest email that shows has the last word.
        for mail in inbox.iter().rev() {
            let Some(checked) = self.checked.get(&mail.gm_msgid) else {
                continue;
            };
            let mut history = History {
                now,
                ..History::default()
            };
            if let Some(known) = self.known.get(&mail.gm_msgid) {
                let sender = habits.senders.get(&known.sender);
                history.sender = sender.copied().unwrap_or_default();
                history.words = habits.words.lean(&known.words);
            }
            let decision = settle(checked.found, &history);
            if decision.show {
                reasons.insert(mail.gm_thrid, decision.reason);
            }
        }
        let sets = places
            .iter()
            .map(|&at| self.rules.sets[at].text.words.join(" + "))
            .collect();
        self.seen = Some(version);
        Ok(Some(Found {
            reasons,
            sets,
            no_rules: self.rules.is_empty(),
        }))
    }

    /// Counts what was done with all stored mail, old mail too: replies,
    /// stars and read marks come from the mail, the rest was written down.
    fn learn(&mut self, store: &Store, account_id: i64, now: i64) -> Result<Habits, StoreError> {
        let own_address = store.focus_own_address(account_id)?;
        let records = store.focus_records(account_id)?;
        let mut threads: Vec<(u64, Vec<Entry>)> = Vec::new();
        store.focus_history(account_id, |mail| {
            let draft = mail.labels.lines().any(|l| is_label(l, "Draft"));
            if draft || mail.flags & flag::DRAFT != 0 {
                return;
            }
            let sender = self.know(&mail);
            let own_label = mail.labels.lines().any(|l| is_label(l, "Sent"));
            let entry = Entry {
                id: mail.gm_msgid,
                date: mail.date,
                flags: mail.flags,
                sender,
                own: own_label || stored_address(mail.from) == own_address,
            };
            match threads.last_mut() {
                Some((thread, entries)) if *thread == mail.gm_thrid => entries.push(entry),
                _ => threads.push((mail.gm_thrid, vec![entry])),
            }
        })?;

        let mut habits = Habits::default();
        for (thread, entries) in &mut threads {
            entries.sort_unstable_by_key(|e| (e.date, e.id));
            // Whom the owner replied to: the last to write before them.
            let mut before = None;
            for entry in entries.iter() {
                if !entry.own {
                    before = Some(entry.sender);
                    let records = records.get(&entry.id).map_or(&[][..], Vec::as_slice);
                    self.count(entry, records, now, &mut habits);
                } else if let Some(sender) = before {
                    let sender = habits.senders.entry(sender).or_default();
                    sender.add_answer(entry.date);
                }
            }
            // Who answered an email of the owner's.
            let mixed = before.is_some() && entries.iter().any(|e| e.own);
            if !mixed {
                continue;
            }
            let answers = match self.answers.get(thread) {
                Some((count, answers)) if *count == entries.len() => answers,
                _ => {
                    let found = answers_in(store, account_id, *thread, entries)?;
                    self.answers.insert(*thread, (entries.len(), found));
                    &self.answers[thread].1
                }
            };
            for entry in entries.iter().filter(|e| answers.contains(&e.id)) {
                let sender = habits.senders.entry(entry.sender).or_default();
                sender.add_answer(entry.date);
            }
        }
        Ok(habits)
    }

    /// Keeps the sender and the words of an email. Gives the sender.
    fn know(&mut self, mail: &HistoryMail<'_>) -> u32 {
        if let Some(known) = self.known.get(&mail.gm_msgid)
            && known.body_state == mail.body_state
        {
            return known.sender;
        }
        let sender = self.numbers.of(stored_address(mail.from));
        let mut subject: Vec<u32> = words(mail.subject)
            .into_iter()
            .filter(|word| !is_stop_word(word))
            .map(|word| self.numbers.of(word))
            .collect();
        subject.sort_unstable();
        subject.dedup();
        let known = Known {
            body_state: mail.body_state,
            sender,
            words: subject.into(),
        };
        self.known.insert(mail.gm_msgid, known);
        sender
    }

    /// Counts one received email for its sender and its words.
    fn count(&self, entry: &Entry, records: &[Record], now: i64, habits: &mut Habits) {
        let read = (entry.flags & flag::SEEN != 0).then_some(entry.date);
        let done: Option<(Outcome, i64)> = outcome(records, read);
        if let Some(known) = self.known.get(&entry.id) {
            habits.words.add(&known.words, done, now);
        }
        let sender = habits.senders.entry(entry.sender).or_default();
        if let Some((outcome, at)) = done {
            sender.add(outcome, at, now);
        }
        if entry.flags & flag::FLAGGED != 0 {
            sender.add_answer(entry.date);
        }
        if records.iter().any(|r| r.did == Did::Spam) {
            sender.mark_spam();
        }
    }
}

/// The received emails that answer one of the owner's.
fn answers_in(
    store: &Store,
    account_id: i64,
    thread: u64,
    entries: &[Entry],
) -> Result<Vec<u64>, StoreError> {
    let own: HashSet<u64> = entries.iter().filter(|e| e.own).map(|e| e.id).collect();
    let headers = store.focus_answer_headers(account_id, thread)?;
    let sent: HashSet<&str> = headers
        .iter()
        .filter(|h| own.contains(&h.gm_msgid))
        .map(|h| h.message_id.trim())
        .filter(|id| !id.is_empty())
        .collect();
    Ok(headers
        .iter()
        .filter(|h| !own.contains(&h.gm_msgid))
        .filter(|h| h.in_reply_to.split_whitespace().any(|id| sent.contains(id)))
        .map(|h| h.gm_msgid)
        .collect())
}

/// The thread. Dropping it ends the thread and waits for it, so its database
/// connection is closed (a change of the passphrase needs that).
pub struct Worker {
    handle: FocusHandle,
    thread: Option<JoinHandle<()>>,
}

/// Says that the thread has ended, however it ended.
struct Ended(FocusHandle);

impl Drop for Ended {
    fn drop(&mut self) {
        self.0.update(|s| {
            s.running = false;
            s.failed = true;
            s.news = true;
        });
    }
}

impl Worker {
    /// `open` makes the thread's own connection.
    pub fn start(
        handle: &FocusHandle,
        account_id: i64,
        open: impl FnOnce() -> Result<Store, StoreError> + Send + 'static,
    ) -> Self {
        handle.update(|s| s.running = true);
        let shared = handle.clone();
        let ended = Ended(handle.clone());
        let thread = std::thread::Builder::new()
            .name("focus".into())
            .spawn(move || {
                let ended = ended;
                match open() {
                    Ok(store) => work(&shared, &store, account_id),
                    Err(error) => log::error!("focus: could not open the database: {error}"),
                }
                drop(ended);
            });
        let thread = thread
            .inspect_err(|error| log::error!("focus: no thread: {:?}", error.kind()))
            .ok();
        handle.look();
        Self {
            handle: handle.clone(),
            thread,
        }
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        self.handle.update(|s| s.quit = true);
        self.handle.0.1.notify_all();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

fn work(shared: &FocusHandle, store: &Store, account_id: i64) {
    let mut engine = Engine::default();
    while let Some(asked) = shared.next() {
        let progress = |done, total| {
            let mut s = shared.lock();
            s.progress = (done, total);
            !s.quit
        };
        let now = chrono::Utc::now().timestamp();
        let result = engine.look(store, account_id, now, &progress);
        let mut s = shared.lock();
        match result {
            Ok(Some(found)) => {
                s.found = Some(Arc::new(found));
                s.failed = false;
                s.news = true;
            }
            Ok(None) => {}
            Err(Stop::Quit) => return,
            Err(Stop::Store(error)) => {
                log::error!("focus: could not work out the list: {error}");
                s.failed = true;
                s.news = true;
            }
        }
        s.progress = (0, 0);
        s.answered = asked;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::focus::rules::SetText;
    use crate::secrets::{DbKey, key_from_passphrase};
    use crate::store::messages::{NewMessage, body_state};
    use crate::store::queue::Change;
    use std::cell::Cell;
    use std::path::PathBuf;
    use std::time::{Duration, Instant};

    const NOW: i64 = 1_800_000_000;
    const INBOX: &str = "\\\\Inbox";

    struct World {
        writer: Store,
        reader: Store,
        account: i64,
        path: PathBuf,
        key: DbKey,
    }

    fn world(name: &str) -> World {
        let dir = std::env::temp_dir().join(format!("tg-uifocus-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let (path, key) = (dir.join("mail.db"), key_from_passphrase("test").unwrap());
        let writer = Store::open(&path, &key).unwrap();
        let account = writer.add_account("me@example.test").unwrap();
        let reader = Store::open_reader(&path, &key).unwrap();
        World {
            writer,
            reader,
            account,
            path,
            key,
        }
    }

    fn mail(id: u64, thread: u64, from: &str, subject: &str, body: &str) -> NewMessage {
        NewMessage {
            gm_msgid: id,
            gm_thrid: thread,
            labels: INBOX.into(),
            internal_date: Some(1_600_000_000 + id as i64),
            subject: subject.into(),
            from_addr: from.into(),
            body_text: body.into(),
            body_state: body_state::COMPLETE,
            ..NewMessage::default()
        }
    }

    impl World {
        fn save(&self, mails: &[NewMessage]) {
            self.writer.save_batch(self.account, mails).unwrap();
        }

        fn add_set(&self, words: &[&str], blocked: &[&str]) -> i64 {
            let list = |l: &[&str]| l.iter().map(ToString::to_string).collect();
            let text = SetText {
                address: String::new(),
                words: list(words),
                blocked: list(blocked),
            };
            let id = self.writer.focus_save_set(self.account, None, &text);
            id.unwrap().unwrap()
        }

        /// One look: the conversations that show, and how many emails had
        /// their text read. `None`: nothing had changed.
        fn look(&self, engine: &mut Engine) -> Option<(Vec<u64>, usize)> {
            let read = Cell::new(0);
            let progress = |_, total| {
                read.set(total);
                true
            };
            let found = engine
                .look(&self.reader, self.account, NOW, &progress)
                .unwrap()?;
            let mut shown: Vec<u64> = found.reasons.into_keys().collect();
            shown.sort_unstable();
            Some((shown, read.get()))
        }
    }

    /// Waits for the thread to answer everything that was asked.
    fn settle(handle: &FocusHandle) {
        let began = Instant::now();
        while handle.is_busy() {
            assert!(began.elapsed() < Duration::from_secs(60), "never finished");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn focus_list_has_the_inbox_mail_the_rules_let_in() {
        let w = world("rules");
        w.writer
            .focus_add_address(w.account, "sara@example.test")
            .unwrap();
        w.add_set(&["run failed"], &["webinar"]);
        let mut archived = mail(5, 50, "x@example.test", "run failed", "");
        archived.labels = "Work".into();
        // Only the archived email of this conversation matches.
        let mut half = mail(6, 60, "x@example.test", "run failed", "");
        half.labels = "Work".into();
        w.save(&[
            mail(1, 10, "Sara <SARA@example.test>", "webinar", ""),
            mail(2, 20, "sara@example.test <x@example.test>", "hello", ""),
            mail(
                3,
                30,
                "Bot <bot@example.test>",
                "ci",
                "main: the run failed",
            ),
            mail(4, 40, "Bot <bot@example.test>", "run", "failed"),
            archived,
            half,
            mail(7, 60, "x@example.test", "hello", ""),
            // The older email matches; the newer one does not.
            mail(8, 80, "x@example.test", "Run failed", ""),
            mail(9, 80, "x@example.test", "thanks", ""),
        ]);
        let mut engine = Engine::default();
        let (shown, read) = w.look(&mut engine).unwrap();
        assert_eq!(shown, [10, 30, 80]);
        assert_eq!(read, 6, "a gold address needs no words read");
    }

    #[test]
    fn focus_only_new_and_changed_mail_is_read_again() {
        let w = world("again");
        w.add_set(&["invoice"], &[]);
        let mut late = mail(1, 10, "a@example.test", "hello", "");
        late.body_state = body_state::PARTLY;
        w.save(&[late, mail(2, 20, "a@example.test", "invoice", "")]);
        let mut engine = Engine::default();
        assert_eq!(w.look(&mut engine), Some((vec![20], 2)));
        assert_eq!(w.look(&mut engine), None, "nothing changed");
        // One new email.
        w.save(&[mail(3, 30, "a@example.test", "Invoice 3", "")]);
        assert_eq!(w.look(&mut engine), Some((vec![20, 30], 1)));
        // The missing text arrives.
        w.save(&[mail(1, 10, "a@example.test", "hello", "the invoice")]);
        assert_eq!(w.look(&mut engine), Some((vec![10, 20, 30], 1)));
        // Other rules: everything again.
        w.add_set(&["hello"], &[]);
        assert_eq!(w.look(&mut engine), Some((vec![10, 20, 30], 3)));
        // Removed mail leaves.
        w.writer.mark_removed(w.account, &[2], 5).unwrap();
        assert_eq!(w.look(&mut engine), Some((vec![10, 30], 0)));
    }

    #[test]
    fn focus_without_rules_nothing_is_read_and_the_words_say_what_to_do() {
        let w = world("none");
        w.save(&[mail(1, 10, "a@example.test", "hello", "")]);
        assert_eq!(w.look(&mut Engine::default()), Some((vec![], 0)));
    }

    #[test]
    fn focus_a_new_day_is_worked_out_again() {
        let w = world("day");
        // Answered 60 days before `NOW`, and put away three times since.
        let mut mails = vec![mail(1, 10, "sam@example.test", "one", "")];
        mails[0].internal_date = Some(NOW - 60 * 86_400);
        mails[0].flags = flag::FLAGGED;
        mails.extend((2..=4).map(|id| mail(id, id, "sam@example.test", "two", "")));
        w.save(&mails);
        w.writer
            .focus_record(w.account, Did::PutAway, &[2, 3, 4], 1, NOW)
            .unwrap();
        let mut engine = Engine::default();
        let mut shown = |now| {
            let found = engine.look(&w.reader, w.account, now, &|_, _| true);
            found.unwrap().map(|found| found.reasons.len())
        };
        assert_eq!(shown(NOW), Some(4));
        assert_eq!(shown(NOW), None);
        assert_eq!(shown(NOW + 86_400), Some(0));
    }

    #[test]
    fn focus_a_look_stops_when_the_screen_ends() {
        let w = world("stop");
        w.add_set(&["invoice"], &[]);
        w.save(&[mail(1, 10, "a@example.test", "invoice", "")]);
        let mut engine = Engine::default();
        let stopped = engine.look(&w.reader, w.account, NOW, &|_, _| false);
        assert!(matches!(stopped, Err(Stop::Quit)));
        // A look that was cut short is done again.
        assert_eq!(w.look(&mut engine), Some((vec![10], 1)));
    }

    #[test]
    fn focus_the_thread_follows_the_database_and_archived_mail_leaves_at_once() {
        let w = world("thread");
        w.add_set(&["invoice"], &[]);
        w.save(&[
            mail(1, 10, "a@example.test", "invoice", ""),
            mail(2, 20, "a@example.test", "invoice", ""),
            mail(3, 30, "a@example.test", "hello", ""),
        ]);
        let handle = FocusHandle::default();
        assert!(!handle.is_busy(), "without a thread nothing is waited for");
        let (path, key) = (w.path.clone(), w.key.clone());
        let worker = Worker::start(&handle, w.account, move || Store::open_reader(&path, &key));
        settle(&handle);
        assert!(handle.take_news() && !handle.take_news());
        let arrange = || handle.arrange(&w.writer.inbox_order(w.account).unwrap());
        arrange();
        assert_eq!(handle.ids(0, 10), [20, 10]);
        assert_eq!(handle.ids(1, 1), [10]);
        assert_eq!(handle.position((1_600_000_001, 10)), 1);
        assert!(handle.has(10) && !handle.has(30));
        assert_eq!(handle.why(10).as_deref(), Some("Set: invoice"));
        assert_eq!(handle.why(30), None);

        w.writer
            .queue_change(w.account, &[2], Change::Archive, 5, false)
            .unwrap();
        arrange();
        assert_eq!(handle.ids(0, 10), [10], "before the thread has looked");
        handle.look();
        settle(&handle);
        assert!(handle.take_news());

        // A look with nothing new brings no news.
        handle.look();
        settle(&handle);
        assert!(!handle.take_news());
        drop(worker);
        handle.look();
        assert!(!handle.is_busy(), "the thread is gone, so nothing waits");
    }

    #[test]
    fn focus_a_database_that_cannot_be_opened_is_said() {
        let handle = FocusHandle::default();
        let worker = Worker::start(&handle, 1, || Err(StoreError::WrongKey));
        settle(&handle);
        assert_eq!(handle.empty_words(), "Could not work out the focus list.");
        drop(worker);
    }
}
