//! The in-memory word index. Per word it keeps the conversations that hold
//! it, newest first (the same order as the list: `ThreadRow::key()`). Per
//! mail it keeps the word sequence, so phrases can be checked. Pure data in,
//! IDs out: nothing here reads the store or logs, and no text is printed.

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
