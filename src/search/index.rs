//! The in-memory word index. Per word it keeps the conversations that hold
//! it, newest first (the same order as the list: `ThreadRow::key()`). Per
//! mail it keeps the word sequence, so phrases can be checked. Every different
//! word has a number, and a mail's sequence is a list of those numbers, four
//! bytes a word. Pure data in, IDs out: nothing here reads the store or logs,
//! and no text is printed.

use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, btree_set};
use std::iter::Rev;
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
    /// Word numbers, in the order of the mail.
    words: Box<[u32]>,
}

/// The index. Mails are known by their Gmail message ID.
#[derive(Default)]
pub struct Index {
    /// Word -> its number. Sorted, so every word that starts with some
    /// letters is one range.
    sorted: BTreeMap<String, u32>,
    /// Word -> its number, for a quick answer to "which number is this word".
    lookup: HashMap<String, u32>,
    /// Number -> word (empty when the number is free).
    names: Vec<String>,
    /// Number -> the conversations that hold the word.
    postings: Vec<Posting>,
    /// Numbers no word uses now.
    free: Vec<u32>,
    mails: HashMap<u64, Mail>,
    /// Conversation -> its mails.
    threads: HashMap<u64, BTreeSet<u64>>,
    /// Conversation -> newest date; absent means 0.
    dates: HashMap<u64, i64>,
    /// Every conversation that holds a mail, in list order (read from the
    /// back), so a search with no word to start from can still walk the list.
    all: BTreeSet<Pos>,
    /// Scratch for finding the different words of a mail: per word number,
    /// the `round` it was last seen in.
    seen: Vec<u32>,
    round: u32,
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

    /// Every mail held: ID, conversation, word numbers in order (for saving;
    /// read the words with `word_text`).
    pub fn mails(&self) -> impl Iterator<Item = (u64, u64, &[u32])> {
        self.mails.iter().map(|(id, m)| (*id, m.thrid, &*m.words))
    }

    /// One more than the biggest word number in use (for saving).
    pub fn word_number_bound(&self) -> usize {
        self.names.len()
    }

    /// The numbers of the words in use, and each word (for saving).
    pub fn dictionary(&self) -> impl Iterator<Item = (u32, &str)> {
        self.sorted.iter().map(|(w, id)| (*id, w.as_str()))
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

    /// The number of a word, given one if it has none. A word given a number
    /// here must go into a mail (`add_mail_numbers`) before anything else
    /// changes the index.
    pub fn word_number(&mut self, word: &str) -> u32 {
        if let Some(id) = self.lookup.get(word) {
            return *id;
        }
        let id = match self.free.pop() {
            Some(id) => {
                self.names[id as usize] = word.to_string();
                id
            }
            None => {
                let id = u32::try_from(self.names.len()).unwrap_or(u32::MAX);
                self.names.push(word.to_string());
                self.postings.push(Posting::default());
                id
            }
        };
        self.sorted.insert(word.to_string(), id);
        self.lookup.insert(word.to_string(), id);
        id
    }

    /// Let go of a word number nothing holds any more.
    fn release(&mut self, id: u32) {
        let name = std::mem::take(&mut self.names[id as usize]);
        self.sorted.remove(&name);
        self.lookup.remove(&name);
        self.postings[id as usize] = Posting::default();
        self.free.push(id);
    }

    /// Add a mail, or replace it if the ID is already there (its words and
    /// conversation may both have changed).
    pub fn add_mail(&mut self, msgid: u64, thrid: u64, words: Vec<String>) {
        self.remove_mail(msgid);
        let numbers = words.iter().map(|w| self.word_number(w)).collect();
        self.add_mail_numbers(msgid, thrid, numbers);
    }

    /// Add a mail whose words are already numbers (from `word_number`). The
    /// ID must not be in the index.
    pub fn add_mail_numbers(&mut self, msgid: u64, thrid: u64, words: Vec<u32>) {
        let date = self.date(thrid);
        for id in self.distinct(&words) {
            let posting = &mut self.postings[id as usize];
            let n = posting.mails.entry(thrid).or_insert(0);
            if *n == 0 {
                posting.order.insert(pos(thrid, date));
            }
            *n += 1;
        }
        let set = self.threads.entry(thrid).or_default();
        if set.is_empty() {
            self.all.insert(pos(thrid, date));
        }
        set.insert(msgid);
        self.mails.insert(
            msgid,
            Mail {
                thrid,
                words: words.into_boxed_slice(),
            },
        );
    }

    /// Add many mails whose words are already numbers, each ID new and none
    /// twice in `mails`. The same index as adding them one by one, made
    /// faster by building each word's lists in one go; it does that only for
    /// an index with no mail yet (a loaded file), else it adds one by one.
    pub fn add_mails_numbers(&mut self, mails: Vec<(u64, u64, Vec<u32>)>) {
        if !self.mails.is_empty() {
            for (msgid, thrid, words) in mails {
                self.add_mail_numbers(msgid, thrid, words);
            }
            return;
        }
        let mut lists: Vec<Vec<u64>> = vec![Vec::new(); self.names.len()];
        for (msgid, thrid, words) in mails {
            for id in self.distinct(&words) {
                lists[id as usize].push(thrid);
            }
            self.threads.entry(thrid).or_default().insert(msgid);
            self.mails.insert(
                msgid,
                Mail {
                    thrid,
                    words: words.into_boxed_slice(),
                },
            );
        }
        let mut all: Vec<Pos> = self
            .threads
            .keys()
            .map(|t| pos(*t, self.date(*t)))
            .collect();
        all.sort_unstable();
        self.all = all.into_iter().collect();
        for (id, mut list) in lists.into_iter().enumerate() {
            list.sort_unstable();
            let mut mails: HashMap<u64, u32> = HashMap::new();
            let mut order: Vec<Pos> = Vec::new();
            for run in list.chunk_by(|a, b| a == b) {
                let thrid = run[0];
                mails.insert(thrid, u32::try_from(run.len()).unwrap_or(u32::MAX));
                order.push(pos(thrid, self.date(thrid)));
            }
            order.sort_unstable();
            self.postings[id] = Posting {
                mails,
                order: order.into_iter().collect(),
            };
        }
    }

    /// Take a mail out. An unknown ID changes nothing.
    pub fn remove_mail(&mut self, msgid: u64) {
        let Some(mail) = self.mails.remove(&msgid) else {
            return;
        };
        let thrid = mail.thrid;
        let date = self.date(thrid);
        for id in self.distinct(&mail.words) {
            let posting = &mut self.postings[id as usize];
            if let Some(n) = posting.mails.get_mut(&thrid) {
                *n -= 1;
                if *n == 0 {
                    posting.mails.remove(&thrid);
                    posting.order.remove(&pos(thrid, date));
                }
            }
            if posting.mails.is_empty() {
                self.release(id);
            }
        }
        if let Some(set) = self.threads.get_mut(&thrid) {
            set.remove(&msgid);
            if set.is_empty() {
                self.threads.remove(&thrid);
                self.all.remove(&pos(thrid, date));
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
        self.all.remove(&pos(thrid, old));
        self.all.insert(pos(thrid, last_date));
        let mut all: Vec<u32> = Vec::new();
        for msgid in mails {
            if let Some(mail) = self.mails.get(msgid) {
                all.extend_from_slice(&mail.words);
            }
        }
        for id in self.distinct(&all) {
            let posting = &mut self.postings[id as usize];
            if posting.order.remove(&pos(thrid, old)) {
                posting.order.insert(pos(thrid, last_date));
            }
        }
    }

    /// Conversations holding the word, newest first.
    pub fn word(&self, word: &str) -> Vec<u64> {
        self.hits_any(&[word]).iter().collect()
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
        self.hits_prefix(prefix).iter().collect()
    }

    /// Conversations holding every word (not necessarily in one mail).
    pub fn all_of(&self, words: &[&str]) -> Vec<u64> {
        self.hits_all(words).iter().collect()
    }

    /// Conversations holding at least one of the words.
    pub fn any_of(&self, words: &[&str]) -> Vec<u64> {
        self.hits_any(words).iter().collect()
    }

    /// Conversations with a mail holding the words next to each other, in
    /// this order.
    pub fn phrase(&self, words: &[&str]) -> Vec<u64> {
        self.hits_phrase(words).iter().collect()
    }

    /// Every conversation known, newest first.
    pub fn all_threads(&self) -> Vec<u64> {
        self.threads_newest_first().collect()
    }

    /// Every conversation known, newest first, one at a time.
    pub fn threads_newest_first(&self) -> impl Iterator<Item = u64> + '_ {
        self.all.iter().rev().map(|k| k.2)
    }

    fn posting(&self, id: u32) -> &Posting {
        &self.postings[id as usize]
    }

    /// Conversations holding at least one of the words, lazily.
    pub fn hits_any(&self, words: &[&str]) -> Hits<'_> {
        let list: Vec<&Posting> = words
            .iter()
            .filter_map(|w| self.sorted.get(*w))
            .map(|id| self.posting(*id))
            .collect();
        Hits::new(self, Kind::Any(list))
    }

    /// Conversations holding a word that starts with `prefix`, lazily.
    pub fn hits_prefix(&self, prefix: &str) -> Hits<'_> {
        let mut list = Vec::new();
        for (word, id) in self
            .sorted
            .range::<str, _>((Bound::Included(prefix), Bound::Unbounded))
        {
            if !word.starts_with(prefix) {
                break;
            }
            list.push(self.posting(*id));
        }
        Hits::new(self, Kind::Any(list))
    }

    /// Conversations holding every word, lazily.
    pub fn hits_all(&self, words: &[&str]) -> Hits<'_> {
        match self.numbers_of(words) {
            Some(ids) if !ids.is_empty() => Hits::new(
                self,
                Kind::All(ids.iter().map(|i| self.posting(*i)).collect()),
            ),
            _ => Hits::new(self, Kind::Nothing),
        }
    }

    /// Conversations with a mail holding the words in a row, lazily.
    pub fn hits_phrase(&self, words: &[&str]) -> Hits<'_> {
        match self.numbers_of(words) {
            Some(ids) if !ids.is_empty() => {
                let list = ids.iter().map(|i| self.posting(*i)).collect();
                Hits::new(self, Kind::Phrase(list, ids))
            }
            _ => Hits::new(self, Kind::Nothing),
        }
    }

    /// The numbers of words that must all exist.
    fn numbers_of(&self, words: &[&str]) -> Option<Vec<u32>> {
        words.iter().map(|w| self.sorted.get(*w).copied()).collect()
    }

    /// Whether a conversation has a mail with the words in a row.
    fn has_run(&self, thrid: u64, words: &[u32]) -> bool {
        self.threads.get(&thrid).is_some_and(|mails| {
            mails
                .iter()
                .filter_map(|id| self.mails.get(id))
                .any(|m| contains_run(&m.words, words))
        })
    }

    /// The different word numbers among `words`, each once.
    fn distinct(&mut self, words: &[u32]) -> Vec<u32> {
        if self.seen.len() < self.names.len() {
            self.seen.resize(self.names.len(), 0);
        }
        self.round = self.round.wrapping_add(1);
        if self.round == 0 {
            self.seen.fill(0);
            self.round = 1;
        }
        let mut out = Vec::new();
        for w in words {
            let at = &mut self.seen[*w as usize];
            if *at != self.round {
                *at = self.round;
                out.push(*w);
            }
        }
        out
    }

    /// The text of a word number in use.
    pub fn word_text(&self, id: u32) -> &str {
        self.names.get(id as usize).map_or("", String::as_str)
    }
}

enum Kind<'a> {
    Nothing,
    /// At least one of the postings.
    Any(Vec<&'a Posting>),
    /// All of the postings.
    All(Vec<&'a Posting>),
    /// All of the postings, and the words in a row in one mail.
    Phrase(Vec<&'a Posting>, Vec<u32>),
}

/// The conversations an index question matches, not yet listed: ask for them
/// newest first one at a time (`iter`), whether one is among them (`has`),
/// or about how many there are (`estimate`, an upper bound).
pub struct Hits<'a> {
    index: &'a Index,
    kind: Kind<'a>,
}

type Walk<'a> = Rev<btree_set::Iter<'a, Pos>>;

impl<'a> Hits<'a> {
    fn new(index: &'a Index, kind: Kind<'a>) -> Self {
        Self { index, kind }
    }

    /// An answer with nothing in it.
    pub fn nothing(index: &'a Index) -> Self {
        Self::new(index, Kind::Nothing)
    }

    pub fn estimate(&self) -> usize {
        let len = |p: &&Posting| p.order.len();
        match &self.kind {
            Kind::Nothing => 0,
            Kind::Any(l) => l.iter().map(len).sum(),
            Kind::All(l) | Kind::Phrase(l, _) => l.iter().map(len).min().unwrap_or(0),
        }
    }

    pub fn has(&self, thrid: u64) -> bool {
        match &self.kind {
            Kind::Nothing => false,
            Kind::Any(l) => l.iter().any(|p| p.mails.contains_key(&thrid)),
            Kind::All(l) => l.iter().all(|p| p.mails.contains_key(&thrid)),
            Kind::Phrase(l, words) => {
                l.iter().all(|p| p.mails.contains_key(&thrid)) && self.index.has_run(thrid, words)
            }
        }
    }

    /// The conversations, newest first.
    pub fn iter(&self) -> Box<dyn Iterator<Item = u64> + '_> {
        match &self.kind {
            Kind::Nothing => Box::new(std::iter::empty()),
            Kind::Any(l) => match l.as_slice() {
                [] => Box::new(std::iter::empty()),
                [one] => Box::new(one.order.iter().rev().map(|k| k.2)),
                many => Box::new(Union::new(many)),
            },
            Kind::All(l) | Kind::Phrase(l, _) => {
                let Some(rarest) = l.iter().min_by_key(|p| p.order.len()) else {
                    return Box::new(std::iter::empty());
                };
                let all = rarest
                    .order
                    .iter()
                    .rev()
                    .filter(move |k| l.iter().all(|p| p.mails.contains_key(&k.2)))
                    .map(|k| k.2);
                match &self.kind {
                    Kind::Phrase(_, words) => {
                        Box::new(all.filter(move |t| self.index.has_run(*t, words)))
                    }
                    _ => Box::new(all),
                }
            }
        }
    }
}

/// Several postings read together, newest first, each conversation once.
struct Union<'a> {
    walks: Vec<Walk<'a>>,
    heap: BinaryHeap<(Pos, usize)>,
    last: Option<Pos>,
}

impl<'a> Union<'a> {
    fn new(postings: &[&'a Posting]) -> Self {
        let mut walks: Vec<Walk<'a>> = postings.iter().map(|p| p.order.iter().rev()).collect();
        let mut heap = BinaryHeap::with_capacity(walks.len());
        for (i, walk) in walks.iter_mut().enumerate() {
            if let Some(k) = walk.next() {
                heap.push((*k, i));
            }
        }
        Self {
            walks,
            heap,
            last: None,
        }
    }
}

impl Iterator for Union<'_> {
    type Item = u64;

    fn next(&mut self) -> Option<u64> {
        while let Some((key, i)) = self.heap.pop() {
            if let Some(next) = self.walks[i].next() {
                self.heap.push((*next, i));
            }
            if self.last != Some(key) {
                self.last = Some(key);
                return Some(key.2);
            }
        }
        None
    }
}

fn contains_run(haystack: &[u32], run: &[u32]) -> bool {
    haystack.windows(run.len()).any(|w| w == run)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::threads::ThreadRow;

    fn w(text: &str) -> Vec<String> {
        text.split_whitespace().map(str::to_string).collect()
    }

    fn row(gm_thrid: u64, last_date: i64) -> ThreadRow {
        ThreadRow {
            gm_thrid,
            last_date,
            msg_count: 1,
            unread_count: 0,
            starred: false,
            subject: String::new(),
            senders: Vec::new(),
            preview: String::new(),
            partial: false,
            marker: false,
        }
    }

    /// The order the list would show these conversations in.
    fn list_order(dates: &[(u64, i64)], keep: &[u64]) -> Vec<u64> {
        let mut rows: Vec<ThreadRow> = dates
            .iter()
            .filter(|(t, _)| keep.contains(t))
            .map(|(t, d)| row(*t, *d))
            .collect();
        rows.sort_by_key(|r| std::cmp::Reverse(r.key()));
        rows.iter().map(|r| r.gm_thrid).collect()
    }

    /// Threads 1..=6, dates with a tie (3 and 4), words overlapping.
    fn sample() -> (Index, Vec<(u64, i64)>) {
        let dates = vec![(1, 50), (2, 10), (3, 30), (4, 30), (5, 0), (6, 90)];
        let texts = [
            "red apple pie",
            "apple tart",
            "red apple",
            "green apple pie",
            "pie red apple",
            "apple red",
        ];
        let mut ix = Index::new();
        for (i, text) in texts.iter().enumerate() {
            let thrid = (i + 1) as u64;
            ix.add_mail(100 + thrid, thrid, w(text));
        }
        for (t, d) in &dates {
            ix.set_thread_date(*t, *d);
        }
        (ix, dates)
    }

    #[test]
    fn every_query_shape_follows_list_order() {
        let (ix, dates) = sample();
        let check = |got: Vec<u64>, keep: &[u64]| {
            assert_eq!(got, list_order(&dates, keep));
        };
        check(ix.word("apple"), &[1, 2, 3, 4, 5, 6]);
        check(ix.word("pie"), &[1, 4, 5]);
        check(ix.all_of(&["red", "apple"]), &[1, 3, 5, 6]);
        check(ix.all_of(&["pie", "red"]), &[1, 5]);
        check(ix.any_of(&["tart", "green"]), &[2, 4]);
        check(ix.any_of(&["pie", "tart", "red"]), &[1, 2, 3, 4, 5, 6]);
        check(ix.phrase(&["red", "apple"]), &[1, 3, 5]);
        check(ix.phrase(&["apple", "pie"]), &[1, 4]);
        check(ix.all_threads(), &[1, 2, 3, 4, 5, 6]);
        assert!(ix.word("missing").is_empty());
        assert!(ix.all_of(&["red", "missing"]).is_empty());
        assert!(ix.phrase(&[]).is_empty());
        assert!(ix.phrase(&["pie", "apple"]).is_empty());
    }

    #[test]
    fn prefix_finds_every_word_starting_with_the_letters_newest_first() {
        let mut ix = Index::new();
        let dates = [(1, 50), (2, 10), (3, 30), (4, 30), (5, 90), (6, 70)];
        let texts = [
            "apple",
            "apply now",
            "application form",
            "ape",
            "snapple apt",
            "banana",
        ];
        for (i, text) in texts.iter().enumerate() {
            ix.add_mail(100 + i as u64, i as u64 + 1, w(text));
        }
        for (t, d) in dates {
            ix.set_thread_date(t, d);
        }
        // "app": apple, apply, application. Not ape, apt, snapple, banana.
        assert_eq!(ix.prefix("app"), list_order(&dates, &[1, 2, 3]));
        assert_eq!(ix.prefix("ap"), list_order(&dates, &[1, 2, 3, 4, 5]));
        assert_eq!(ix.prefix("apple"), list_order(&dates, &[1]));
        assert_eq!(ix.prefix("a"), list_order(&dates, &[1, 2, 3, 4, 5]));
        assert!(ix.prefix("zzz").is_empty());
        // A thread holding two matching words is listed once.
        ix.add_mail(200, 2, w("appetite"));
        assert_eq!(ix.prefix("app"), list_order(&dates, &[1, 2, 3]));
        // A date change moves it; removing the last mail with a word drops it.
        ix.set_thread_date(2, 99);
        assert_eq!(ix.prefix("app")[0], 2);
        ix.remove_mail(100);
        assert_eq!(ix.prefix("apple"), Vec::<u64>::new());
    }

    #[test]
    fn new_mail_moving_a_conversation_reorders_it() {
        let (mut ix, mut dates) = sample();
        assert_eq!(ix.word("tart"), vec![2]);
        // Conversation 2 (oldest dated) gets a new mail and becomes newest.
        ix.add_mail(900, 2, w("fresh news"));
        ix.set_thread_date(2, 200);
        dates[1].1 = 200;
        assert_eq!(ix.word("apple"), list_order(&dates, &[1, 2, 3, 4, 5, 6]));
        assert_eq!(ix.word("apple")[0], 2);
        assert_eq!(ix.word("fresh"), vec![2]);
        // Moving it back down keeps every word list in step.
        ix.set_thread_date(2, 5);
        dates[1].1 = 5;
        assert_eq!(ix.word("apple"), list_order(&dates, &[1, 2, 3, 4, 5, 6]));
        assert_eq!(ix.word("fresh"), vec![2]);
        assert_eq!(ix.word("tart"), vec![2]);
    }

    #[test]
    fn remove_and_update() {
        let (mut ix, _) = sample();
        let before = ix.mail_count();
        ix.remove_mail(102);
        assert_eq!(ix.mail_count(), before - 1);
        assert!(!ix.word("apple").contains(&2));
        assert!(ix.word("tart").is_empty());
        ix.remove_mail(102); // unknown now: no change
        assert_eq!(ix.mail_count(), before - 1);

        ix.update_mail(101, w("banana split"));
        assert_eq!(ix.word("banana"), vec![1]);
        assert!(!ix.word("pie").contains(&1));
        assert!(!ix.word("apple").contains(&1));
        // Unknown mail: update does nothing.
        ix.update_mail(555, w("ghost"));
        assert!(ix.word("ghost").is_empty());
    }

    #[test]
    fn word_stays_until_last_mail_in_thread_goes() {
        let mut ix = Index::new();
        ix.add_mail(1, 7, w("hello world"));
        ix.add_mail(2, 7, w("hello again hello"));
        ix.set_thread_date(7, 10);
        ix.remove_mail(1);
        assert_eq!(ix.word("hello"), vec![7]);
        assert!(ix.word("world").is_empty());
        ix.remove_mail(2);
        assert!(ix.word("hello").is_empty());
        assert_eq!(ix.mail_count(), 0);
        assert!(ix.all_threads().is_empty());
    }

    #[test]
    fn mail_changing_conversation_and_phrase_across_mails() {
        let mut ix = Index::new();
        ix.add_mail(1, 1, w("big red"));
        ix.add_mail(2, 1, w("apple tree"));
        ix.add_mail(3, 2, w("red apple"));
        ix.set_thread_date(1, 20);
        ix.set_thread_date(2, 10);
        // Words in different mails: all_of matches, phrase does not.
        assert_eq!(ix.all_of(&["red", "apple"]), vec![1, 2]);
        assert_eq!(ix.phrase(&["red", "apple"]), vec![2]);
        // Mail 3 joins conversation 1 (re-added under a new thread).
        ix.add_mail(3, 1, w("red apple"));
        assert_eq!(ix.phrase(&["red", "apple"]), vec![1]);
        assert_eq!(ix.all_threads(), vec![1]);
    }

    #[test]
    fn huge_ids_keep_distinct_places() {
        let mut ix = Index::new();
        let a = u64::MAX;
        let b = u64::MAX - 1;
        ix.add_mail(1, a, w("x"));
        ix.add_mail(2, b, w("x"));
        assert_eq!(ix.word("x").len(), 2);
    }
}
