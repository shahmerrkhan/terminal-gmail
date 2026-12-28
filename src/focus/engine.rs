//! Works out which inbox mail shows in the focus view, from the database.
//! It keeps what the rules say about each email in memory, so only new or
//! changed mail is read again, or everything when the rules change. Habits are
//! counted again at each look, from what the index holds (no mail text).
//! Rules and mail are private: nothing here logs them.

use std::collections::{HashMap, HashSet};

use super::common::{Words, is_stop_word};
use super::habits::{Did, Outcome, Record, Sender, outcome};
use super::rules::Match;
use super::{History, Mail, Reason, settle, stored_address};
use crate::search::words::words;
use crate::store::focus::{HistoryMail, InboxMail, SavedRules};
use crate::store::messages::flag;
use crate::store::{Store, StoreError};

/// How many emails are read from the store at a time.
const CHUNK: usize = 200;

/// The conversations that show, as last worked out.
#[derive(Default)]
pub struct Found {
    /// Why each one shows: the reason of its newest email that shows.
    pub reasons: HashMap<u64, Reason>,
    /// The inbox emails that show.
    pub shown: HashSet<u64>,
    /// The words of each set that [`Reason::Set`] names.
    pub sets: Vec<String>,
    pub no_rules: bool,
}

/// Why a look ended early.
#[derive(Debug)]
pub enum Stop {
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

/// What is remembered between looks.
#[derive(Default)]
pub struct Engine {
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
    pub fn look(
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
        let mut shown = HashSet::new();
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
                shown.insert(mail.gm_msgid);
            }
        }
        let sets = places
            .iter()
            .map(|&at| self.rules.sets[at].text.words.join(" + "))
            .collect();
        self.seen = Some(version);
        Ok(Some(Found {
            reasons,
            shown,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::focus::rules::SetText;
    use crate::secrets::key_from_passphrase;
    use crate::store::messages::{NewMessage, body_state};

    #[test]
    fn focus_the_engine_names_the_emails_that_show() {
        let dir = std::env::temp_dir().join(format!("tg-engine-shown-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = key_from_passphrase("test").unwrap();
        let store = Store::open(&dir.join("mail.db"), &key).unwrap();
        let account = store.add_account("me@example.test").unwrap();
        let text = SetText {
            address: String::new(),
            words: vec!["invoice".into()],
            blocked: Vec::new(),
        };
        store.focus_save_set(account, None, &text).unwrap();
        // One conversation: only its older email matches.
        let mail = |gm_msgid, subject: &str| NewMessage {
            gm_msgid,
            gm_thrid: 10,
            labels: "\\\\Inbox".into(),
            subject: subject.into(),
            from_addr: "a@example.test".into(),
            body_state: body_state::COMPLETE,
            ..NewMessage::default()
        };
        store
            .save_batch(account, &[mail(1, "invoice"), mail(2, "thanks")])
            .unwrap();

        let found = Engine::default().look(&store, account, 1_800_000_000, &|_, _| true);
        let found = found.unwrap().unwrap();
        assert_eq!(found.shown, HashSet::from([1]));
        assert_eq!(found.reasons.len(), 1);
        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
