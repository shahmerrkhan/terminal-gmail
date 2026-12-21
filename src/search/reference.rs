//! The search as it worked before the speed fixes, kept only so a test can
//! prove the new index and runner give the same matches in the same order.
//! Test code only: nothing here is built into the program.
#![allow(dead_code, clippy::all)]

pub mod index {

    use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
    use std::ops::Bound;

    /// Where a conversation sits in the list. The first two parts are exactly
    /// `ThreadRow::key()`; the ID is kept whole so two huge IDs never collide.
    type Pos = (i64, i64, u64);

    fn pos(thrid: u64, last_date: i64) -> Pos {
        (last_date, i64::try_from(thrid).unwrap_or(0), thrid)
    }

    #[derive(Default)]
    struct Posting {
        /// Conversation -> how many of its mails hold the word.
        mails: HashMap<u64, u32>,
        /// The same conversations, in list order (read from the back).
        order: BTreeSet<Pos>,
    }

    struct Mail {
        thrid: u64,
        words: Vec<String>,
    }

    /// The index. Mails are known by their Gmail message ID.
    #[derive(Default)]
    pub struct Index {
        /// Sorted, so every word that starts with some letters is one range.
        words: BTreeMap<String, Posting>,
        mails: HashMap<u64, Mail>,
        /// Conversation -> its mails.
        threads: HashMap<u64, BTreeSet<u64>>,
        /// Conversation -> newest date; absent means 0.
        dates: HashMap<u64, i64>,
    }

    impl Index {
        pub fn new() -> Self {
            Self::default()
        }

        /// Number of mails held.
        pub fn mail_count(&self) -> usize {
            self.mails.len()
        }

        /// Every mail ID held (for saving and reconciling).
        pub fn mail_ids(&self) -> Vec<u64> {
            self.mails.keys().copied().collect()
        }

        /// Every mail held: ID, conversation, words in order (for saving).
        pub fn mails(&self) -> impl Iterator<Item = (u64, u64, &[String])> {
            self.mails
                .iter()
                .map(|(id, m)| (*id, m.thrid, m.words.as_slice()))
        }

        /// Every conversation date held (for saving).
        pub fn dates(&self) -> impl Iterator<Item = (u64, i64)> {
            self.dates.iter().map(|(t, d)| (*t, *d))
        }

        pub fn has_mail(&self, msgid: u64) -> bool {
            self.mails.contains_key(&msgid)
        }

        fn date(&self, thrid: u64) -> i64 {
            self.dates.get(&thrid).copied().unwrap_or(0)
        }

        /// Add a mail, or replace it if the ID is already there (its words and
        /// conversation may both have changed).
        pub fn add_mail(&mut self, msgid: u64, thrid: u64, words: Vec<String>) {
            self.remove_mail(msgid);
            let date = self.date(thrid);
            for word in distinct(&words) {
                let posting = self.words.entry(word.to_string()).or_default();
                let n = posting.mails.entry(thrid).or_insert(0);
                if *n == 0 {
                    posting.order.insert(pos(thrid, date));
                }
                *n += 1;
            }
            self.threads.entry(thrid).or_default().insert(msgid);
            self.mails.insert(msgid, Mail { thrid, words });
        }

        /// Take a mail out. An unknown ID changes nothing.
        pub fn remove_mail(&mut self, msgid: u64) {
            let Some(mail) = self.mails.remove(&msgid) else {
                return;
            };
            let thrid = mail.thrid;
            let date = self.date(thrid);
            for word in distinct(&mail.words) {
                let Some(posting) = self.words.get_mut(word) else {
                    continue;
                };
                if let Some(n) = posting.mails.get_mut(&thrid) {
                    *n -= 1;
                    if *n == 0 {
                        posting.mails.remove(&thrid);
                        posting.order.remove(&pos(thrid, date));
                    }
                }
                if posting.mails.is_empty() {
                    self.words.remove(word);
                }
            }
            if let Some(set) = self.threads.get_mut(&thrid) {
                set.remove(&msgid);
                if set.is_empty() {
                    self.threads.remove(&thrid);
                }
            }
        }

        /// Change the words of a mail that stays in its conversation.
        pub fn update_mail(&mut self, msgid: u64, words: Vec<String>) {
            if let Some(thrid) = self.mails.get(&msgid).map(|m| m.thrid) {
                self.add_mail(msgid, thrid, words);
            }
        }

        /// The conversation's newest date changed (a new mail, a removed mail).
        pub fn set_thread_date(&mut self, thrid: u64, last_date: i64) {
            let old = self.date(thrid);
            if old == last_date {
                return;
            }
            if last_date == 0 {
                self.dates.remove(&thrid);
            } else {
                self.dates.insert(thrid, last_date);
            }
            let Some(mails) = self.threads.get(&thrid) else {
                return;
            };
            let mut seen: HashSet<&str> = HashSet::new();
            for msgid in mails {
                if let Some(mail) = self.mails.get(msgid) {
                    seen.extend(mail.words.iter().map(String::as_str));
                }
            }
            for word in seen {
                if let Some(posting) = self.words.get_mut(word)
                    && posting.order.remove(&pos(thrid, old))
                {
                    posting.order.insert(pos(thrid, last_date));
                }
            }
        }

        /// Conversations holding the word, newest first.
        pub fn word(&self, word: &str) -> Vec<u64> {
            match self.words.get(word) {
                Some(p) => p.order.iter().rev().map(|k| k.2).collect(),
                None => Vec::new(),
            }
        }

        /// Where a conversation sits in the list, as `ThreadRow::key()` gives it
        /// (0 for a date not known).
        pub fn list_key(&self, thrid: u64) -> (i64, i64) {
            let p = pos(thrid, self.date(thrid));
            (p.0, p.1)
        }

        /// Conversations holding a word that starts with `prefix` (the word
        /// itself counts), newest first.
        pub fn prefix(&self, prefix: &str) -> Vec<u64> {
            let mut merged: BTreeSet<Pos> = BTreeSet::new();
            for (word, posting) in self
                .words
                .range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
            {
                if !word.starts_with(prefix) {
                    break;
                }
                merged.extend(posting.order.iter().copied());
            }
            merged.iter().rev().map(|k| k.2).collect()
        }

        /// Conversations holding every word (not necessarily in one mail).
        pub fn all_of(&self, words: &[&str]) -> Vec<u64> {
            let mut postings = Vec::new();
            for w in words {
                match self.words.get(*w) {
                    Some(p) => postings.push(p),
                    None => return Vec::new(),
                }
            }
            let Some(rarest) = postings.iter().min_by_key(|p| p.order.len()) else {
                return Vec::new();
            };
            rarest
                .order
                .iter()
                .rev()
                .filter(|k| postings.iter().all(|p| p.mails.contains_key(&k.2)))
                .map(|k| k.2)
                .collect()
        }

        /// Conversations holding at least one of the words.
        pub fn any_of(&self, words: &[&str]) -> Vec<u64> {
            let merged: BTreeSet<Pos> = words
                .iter()
                .filter_map(|w| self.words.get(*w))
                .flat_map(|p| p.order.iter().copied())
                .collect();
            merged.iter().rev().map(|k| k.2).collect()
        }

        /// Conversations with a mail holding the words next to each other, in
        /// this order.
        pub fn phrase(&self, words: &[&str]) -> Vec<u64> {
            if words.is_empty() {
                return Vec::new();
            }
            self.all_of(words)
                .into_iter()
                .filter(|thrid| {
                    self.threads.get(thrid).is_some_and(|mails| {
                        mails
                            .iter()
                            .filter_map(|id| self.mails.get(id))
                            .any(|m| contains_run(&m.words, words))
                    })
                })
                .collect()
        }

        /// Every conversation known, newest first.
        pub fn all_threads(&self) -> Vec<u64> {
            let ordered: BTreeMap<Pos, ()> = self
                .threads
                .keys()
                .map(|t| (pos(*t, self.date(*t)), ()))
                .collect();
            ordered.keys().rev().map(|k| k.2).collect()
        }
    }

    fn distinct(words: &[String]) -> impl Iterator<Item = &str> {
        let mut seen = HashSet::new();
        words
            .iter()
            .map(String::as_str)
            .filter(move |w| seen.insert(*w))
    }

    fn contains_run(haystack: &[String], run: &[&str]) -> bool {
        haystack
            .windows(run.len())
            .any(|w| w.iter().map(String::as_str).eq(run.iter().copied()))
    }
}

pub mod run {

    use std::cell::OnceCell;
    use std::collections::HashSet;

    use super::index::Index;
    use crate::search::query::{Date, Expr, Flag, Folder, Query, Span, SpanUnit, Term, Text};
    use crate::search::words::words;
    use crate::store::threads::{ThreadRow, View};
    use crate::store::{Store, StoreError};

    /// How many results the first screen holds.
    pub const PAGE: usize = 50;

    /// How many candidates are loaded from the store at a time.
    const CHUNK: usize = 100;

    /// A list of conversations from the index, newest first.
    struct Look {
        list: Vec<u64>,
        set: OnceCell<HashSet<u64>>,
    }

    impl Look {
        fn new(list: Vec<u64>) -> Self {
            Self {
                list,
                set: OnceCell::new(),
            }
        }

        fn has(&self, thrid: u64) -> bool {
            self.set
                .get_or_init(|| self.list.iter().copied().collect())
                .contains(&thrid)
        }
    }

    /// The query with the index already asked.
    enum Node {
        /// Words, a phrase or a prefix: answered by the index.
        Look(Look),
        /// `label:`, resolved to a view.
        Label(View),
        /// Read live from the store.
        Live(Term),
        And(Vec<Node>),
        Or(Vec<Node>),
        Not(Box<Node>),
    }

    /// Whether the index alone decides the node.
    fn exact(node: &Node) -> bool {
        match node {
            Node::Look(_) => true,
            Node::And(c) | Node::Or(c) => c.iter().all(exact),
            _ => false,
        }
    }

    struct Runner<'a> {
        index: &'a Index,
        store: &'a Store,
        account_id: i64,
        now: i64,
        labels: Vec<crate::store::labels::Label>,
    }

    /// Rows `skip..skip + limit` of the results, newest first. A query with
    /// nothing searchable in it gives nothing.
    pub fn run(
        index: &Index,
        store: &Store,
        account_id: i64,
        query: &Query,
        now: i64,
        skip: usize,
        limit: usize,
    ) -> Result<Vec<ThreadRow>, StoreError> {
        let Some(expr) = &query.expr else {
            return Ok(Vec::new());
        };
        let runner = Runner {
            index,
            store,
            account_id,
            now,
            labels: store.label_list(account_id)?,
        };
        let root = runner.compile(expr);
        let want = skip.saturating_add(limit);
        let (candidates, guaranteed) = match runner.candidates(&root) {
            Some(list) => (list, true),
            None => (index.all_threads(), false),
        };
        let mut hits: Vec<ThreadRow> = Vec::new();
        // Keeps pulling candidates until enough rows pass the live checks.
        for chunk in candidates.chunks(CHUNK) {
            if hits.len() >= want {
                break;
            }
            for row in store.threads_by_id(account_id, chunk)? {
                if hits.len() >= want {
                    break;
                }
                if runner.holds(&root, &row, guaranteed)? {
                    hits.push(row);
                }
            }
        }
        Ok(hits.into_iter().skip(skip).collect())
    }

    impl Runner<'_> {
        fn compile(&self, expr: &Expr) -> Node {
            match expr {
                Expr::Term(Term::Text(t) | Term::In(_, t)) => Node::Look(Look::new(self.look(t))),
                Expr::Term(Term::Label(name)) => Node::Label(self.label_view(name)),
                Expr::Term(term) => Node::Live(term.clone()),
                Expr::And(c) => Node::And(c.iter().map(|e| self.compile(e)).collect()),
                Expr::Or(c) => Node::Or(c.iter().map(|e| self.compile(e)).collect()),
                Expr::Not(e) => Node::Not(Box::new(self.compile(e))),
            }
        }

        /// The typed name against the account's labels, ignoring case; a name
        /// not in the list is tried as typed.
        fn label_view(&self, typed: &str) -> View {
            let same = |name: &str| name.to_lowercase() == typed.to_lowercase();
            let raw = self
                .labels
                .iter()
                .find(|l| same(&l.name) || same(&crate::store::labels::display_name(&l.name)))
                .map_or_else(|| typed.to_string(), |l| l.name.clone());
            View::Label(raw)
        }

        fn look(&self, text: &Text) -> Vec<u64> {
            let (typed, prefix) = match text {
                Text::Word { text, prefix } => (text, *prefix),
                Text::Phrase(text) => (text, false),
            };
            let ws = words(typed);
            match ws.as_slice() {
                [] => Vec::new(),
                [one] if prefix => self.index.prefix(one),
                [one] => self.index.word(one),
                many => {
                    let refs: Vec<&str> = many.iter().map(String::as_str).collect();
                    self.index.phrase(&refs)
                }
            }
        }

        /// Conversations that can match, newest first, if the index can narrow
        /// them down: a superset of the matches (the live checks still run).
        fn candidates(&self, node: &Node) -> Option<Vec<u64>> {
            match node {
                Node::Look(l) => Some(l.list.clone()),
                Node::And(children) => {
                    let mut lists: Vec<Vec<u64>> =
                        children.iter().filter_map(|c| self.candidates(c)).collect();
                    if lists.is_empty() {
                        return None;
                    }
                    lists.sort_by_key(Vec::len);
                    let mut out = lists.remove(0);
                    for other in lists {
                        let set: HashSet<u64> = other.into_iter().collect();
                        out.retain(|t| set.contains(t));
                    }
                    Some(out)
                }
                Node::Or(children) => {
                    let mut all: HashSet<u64> = HashSet::new();
                    for c in children {
                        all.extend(self.candidates(c)?);
                    }
                    let mut out: Vec<u64> = all.into_iter().collect();
                    out.sort_by_key(|t| std::cmp::Reverse(self.index.list_key(*t)));
                    Some(out)
                }
                _ => None,
            }
        }

        /// Whether the conversation matches. `guaranteed` says the candidate
        /// list already holds only conversations that pass the index parts.
        fn holds(
            &self,
            node: &Node,
            row: &ThreadRow,
            guaranteed: bool,
        ) -> Result<bool, StoreError> {
            match node {
                Node::Look(l) => Ok(guaranteed || l.has(row.gm_thrid)),
                Node::Label(view) => Ok(self
                    .store
                    .view_thread(self.account_id, view, row.gm_thrid)?
                    .is_some()),
                Node::Live(term) => self.live(term, row),
                Node::And(c) => {
                    for child in c {
                        if !self.holds(child, row, guaranteed)? {
                            return Ok(false);
                        }
                    }
                    Ok(true)
                }
                Node::Or(c) => {
                    if guaranteed && exact(node) {
                        return Ok(true);
                    }
                    for child in c {
                        if self.holds(child, row, false)? {
                            return Ok(true);
                        }
                    }
                    Ok(false)
                }
                Node::Not(inner) => Ok(!self.holds(inner, row, false)?),
            }
        }

        fn live(&self, term: &Term, row: &ThreadRow) -> Result<bool, StoreError> {
            let in_view = |view: View| -> Result<bool, StoreError> {
                Ok(self
                    .store
                    .view_thread(self.account_id, &view, row.gm_thrid)?
                    .is_some())
            };
            Ok(match term {
                Term::Is(Flag::Unread) => row.unread_count > 0,
                Term::Is(Flag::Read) => row.unread_count == 0,
                Term::Is(Flag::Starred) => row.starred,
                Term::Folder(Folder::Anywhere) => true,
                Term::Folder(Folder::Starred) => row.starred,
                Term::Folder(Folder::Inbox) => in_view(View::Inbox(None))?,
                Term::Folder(Folder::Sent) => in_view(View::Sent)?,
                Term::HasAttachment => self
                    .store
                    .thread_has_attachment(self.account_id, row.gm_thrid)?,
                Term::After(d) => row.last_date >= start_of(*d),
                Term::Before(d) => row.last_date < start_of(*d),
                Term::OlderThan(s) => row.last_date < self.now.saturating_sub(seconds(*s)),
                Term::NewerThan(s) => row.last_date >= self.now.saturating_sub(seconds(*s)),
                // Words and labels are compiled to other nodes.
                Term::Text(_) | Term::In(..) | Term::Label(_) => false,
            })
        }
    }

    /// Seconds since 1970 of the start of a day (UTC), or the number given.
    fn start_of(date: Date) -> i64 {
        match date {
            Date::Epoch(n) => n,
            Date::Ymd(y, m, d) => {
                days_from_civil(i64::from(y), i64::from(m), i64::from(d)) * 86_400
            }
        }
    }

    /// Days since 1970-01-01 of a calendar day.
    fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
        let y = if m <= 2 { y - 1 } else { y };
        let era = y.div_euclid(400);
        let yoe = y - era * 400;
        let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
        let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
        era * 146_097 + doe - 719_468
    }

    /// A span in seconds. A month is 30 days and a year 365.
    fn seconds(span: Span) -> i64 {
        let day = 86_400_i64;
        let unit = match span.unit {
            SpanUnit::Day => day,
            SpanUnit::Week => 7 * day,
            SpanUnit::Month => 30 * day,
            SpanUnit::Year => 365 * day,
        };
        i64::from(span.count).saturating_mul(unit)
    }
}
