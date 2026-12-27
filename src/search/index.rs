//! The in-memory word index. Per word it keeps the conversations that hold
//! it, newest first (the same order as the list: `ThreadRow::key()`). Per
//! mail it keeps the word sequence, so phrases can be checked. Every different
//! word has a number, and a mail's sequence is those numbers packed into
//! bytes, one to five a word (see `pack`). A conversation with mail also has a
//! short number: the word lists hold that, and its long ID and date are looked
//! up in one table. Pure data in, IDs out: nothing here reads the store or
//! logs, and no text is printed.

use std::collections::{BTreeMap, BTreeSet, BinaryHeap, HashMap, VecDeque, vec_deque};
use std::iter::Rev;
use std::ops::Bound;

use super::pack;

/// Where a conversation sits in the list. The first two parts are exactly
/// `ThreadRow::key()`; the ID is kept whole so two huge IDs never collide.
type Pos = (i64, i64, u64);

fn pos(thrid: u64, last_date: i64) -> Pos {
    (last_date, i64::try_from(thrid).unwrap_or(0), thrid)
}

/// One conversation in a word's list: 8 bytes.
#[derive(Clone, Copy)]
struct Entry {
    /// The conversation's number: its place in `slots`.
    thread: u32,
    /// How many of its mails hold the word; never 0.
    count: u32,
}

/// What a thread number stands for.
#[derive(Clone, Copy)]
struct Slot {
    thrid: u64,
    /// The same date `dates` holds for the conversation (0 if none). The word
    /// lists are sorted by it, so it changes only once they have been redone.
    date: i64,
}

impl Entry {
    #[inline(always)]
    fn pos(self, slots: &[Slot]) -> Pos {
        let s = slots[self.thread as usize];
        pos(s.thrid, s.date)
    }
}

/// A conversation that holds mail.
struct Thread {
    number: u32,
    mails: BTreeSet<u64>,
}

/// The conversations that hold one word, each once, sorted by `pos` (read
/// from the back for list order). A queue, so that adding or removing at
/// either end moves nothing: new mail lands at one end, downloaded history
/// at the other.
#[derive(Default)]
struct Posting {
    list: VecDeque<Entry>,
}

impl Posting {
    /// Where the conversation with this key is, or where it would go.
    fn find(&self, slots: &[Slot], key: Pos) -> Result<usize, usize> {
        self.list.binary_search_by(|e| e.pos(slots).cmp(&key))
    }

    fn holds(&self, slots: &[Slot], key: Pos) -> bool {
        self.find(slots, key).is_ok()
    }

    /// Insert, growing a full list by about an eighth instead of doubling.
    fn insert(&mut self, at: usize, entry: Entry) {
        let len = self.list.len();
        if len == self.list.capacity() {
            self.list.reserve_exact(len / 8 + 4);
        }
        self.list.insert(at, entry);
    }

    /// Remove, giving back room once more than about a quarter is spare.
    fn remove(&mut self, at: usize) {
        self.list.remove(at);
        let len = self.list.len();
        if self.list.capacity() > len + len / 4 + 8 {
            self.list.shrink_to(len + len / 8 + 4);
        }
    }

    /// The conversation moved from `old` to `date`. It is taken out before
    /// it goes back in, so this never needs more room. `slots` still holds
    /// the old date; the caller writes the new one afterwards.
    #[inline(always)]
    fn move_to(&mut self, slots: &[Slot], old: Pos, date: i64) {
        let Ok(at) = self.find(slots, old) else {
            return;
        };
        let new = pos(old.2, date);
        let after_left = at == 0 || self.list[at - 1].pos(slots) < new;
        let before_right = self.list.get(at + 1).is_none_or(|e| new < e.pos(slots));
        if !(after_left && before_right)
            && let Some(entry) = self.list.remove(at)
        {
            let to = self.find(slots, new).unwrap_or_else(|to| to);
            self.list.insert(to, entry);
        }
    }

    /// Several conversations changed date at once. Their entries are taken
    /// out, sorted by where they go now and merged back in, so the others
    /// move once, not once per change. The length does not change. `slots`
    /// still holds the old dates, as for `move_to`.
    fn move_many(&mut self, slots: &[Slot], old: &[Pos], date_of: impl Fn(u64) -> i64) {
        let mut at: Vec<(usize, u64)> = old
            .iter()
            .filter_map(|key| Some((self.find(slots, *key).ok()?, key.2)))
            .collect();
        if at.is_empty() {
            return;
        }
        at.sort_unstable();
        let list = self.list.make_contiguous();

        // Close the gaps: each run between two taken entries shifts down once.
        let mut moved = Vec::with_capacity(at.len());
        let mut end = at[0].0;
        for (n, &(from, thrid)) in at.iter().enumerate() {
            moved.push((pos(thrid, date_of(thrid)), list[from]));
            let next = at.get(n + 1).map_or(list.len(), |a| a.0);
            list.copy_within(from + 1..next, end);
            end += next - from - 1;
        }

        // Merge from the back: everything above where an entry goes shifts
        // up past the entries still to be placed.
        moved.sort_unstable_by_key(|m| m.0);
        for (n, &(key, entry)) in moved.iter().enumerate().rev() {
            let to = list[..end].partition_point(|e| e.pos(slots) < key);
            list.copy_within(to..end, to + n + 1);
            list[to + n] = entry;
            end = to;
        }
    }
}

struct Mail {
    thrid: u64,
    /// Word numbers, in the order of the mail, packed.
    words: Box<[u8]>,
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
    /// Conversation with mail -> its number and mails.
    threads: HashMap<u64, Thread>,
    /// Thread number -> long ID and date.
    slots: Vec<Slot>,
    /// Thread numbers no conversation uses now.
    free_slots: Vec<u32>,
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
    pub fn mails(&self) -> impl Iterator<Item = (u64, u64, impl Iterator<Item = u32> + Clone)> {
        self.mails
            .iter()
            .map(|(id, m)| (*id, m.thrid, pack::numbers(&m.words)))
    }

    /// Number of different words held.
    pub fn word_count(&self) -> usize {
        self.lookup.len()
    }

    /// The thread number of a conversation, given one (with no mail yet) if
    /// it has none.
    fn number_thread(&mut self, thrid: u64, date: i64) -> u32 {
        if let Some(t) = self.threads.get(&thrid) {
            return t.number;
        }
        let slot = Slot { thrid, date };
        let number = match self.free_slots.pop() {
            Some(n) => {
                self.slots[n as usize] = slot;
                n
            }
            None => {
                self.slots.push(slot);
                u32::try_from(self.slots.len() - 1).unwrap_or(u32::MAX)
            }
        };
        self.threads.insert(
            thrid,
            Thread {
                number,
                mails: BTreeSet::new(),
            },
        );
        number
    }

    /// Bytes all the mails' word records take.
    pub fn record_bytes(&self) -> usize {
        self.mails.values().map(|m| m.words.len()).sum()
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
        self.add_packed(msgid, thrid, pack::record(&words));
    }

    fn add_packed(&mut self, msgid: u64, thrid: u64, words: Box<[u8]>) {
        let date = self.date(thrid);
        let key = pos(thrid, date);
        let found = distinct(
            &mut self.seen,
            &mut self.round,
            self.names.len(),
            pack::numbers(&words),
        );
        let thread = self.number_thread(thrid, date);
        for id in found {
            let posting = &mut self.postings[id as usize];
            match posting.find(&self.slots, key) {
                Ok(at) => posting.list[at].count += 1,
                Err(at) => posting.insert(at, Entry { thread, count: 1 }),
            }
        }
        if let Some(t) = self.threads.get_mut(&thrid) {
            if t.mails.is_empty() {
                self.all.insert(pos(thrid, date));
            }
            t.mails.insert(msgid);
        }
        self.mails.insert(msgid, Mail { thrid, words });
    }

    /// Add many mails whose words are already numbers, each ID new and none
    /// twice in `mails`. The same index as adding them one by one, made
    /// faster by building each word's lists in one go; it does that only for
    /// an index with no mail yet (a loaded file), else it adds one by one.
    pub fn add_mails_numbers(&mut self, mails: Vec<(u64, u64, Vec<u32>)>) {
        let packed = mails
            .into_iter()
            .map(|(msgid, thrid, words)| (msgid, thrid, pack::record(&words)))
            .collect();
        self.add_mails_packed(packed);
    }

    /// `add_mails_numbers` for records already packed.
    pub(crate) fn add_mails_packed(&mut self, mails: Vec<(u64, u64, Box<[u8]>)>) {
        if !self.mails.is_empty() {
            for (msgid, thrid, words) in mails {
                self.add_packed(msgid, thrid, words);
            }
            return;
        }
        for (msgid, thrid, words) in mails {
            let new = || Thread {
                number: 0,
                mails: BTreeSet::new(),
            };
            self.threads
                .entry(thrid)
                .or_insert_with(new)
                .mails
                .insert(msgid);
            self.mails.insert(msgid, Mail { thrid, words });
        }
        let mut all: Vec<Pos> = self
            .threads
            .keys()
            .map(|t| pos(*t, self.date(*t)))
            .collect();
        all.sort_unstable();

        // Number the conversations afresh, oldest first, so neighbours in a
        // list are neighbours in the table. No list holds a number yet.
        self.slots = Vec::with_capacity(all.len() + all.len() / 8 + 4);
        self.free_slots.clear();
        for &(date, _, thrid) in &all {
            if let Some(t) = self.threads.get_mut(&thrid) {
                t.number = u32::try_from(self.slots.len()).unwrap_or(u32::MAX);
                self.slots.push(Slot { thrid, date });
            }
        }

        // How long each word's list will be, so each is made once, with a
        // little room for new mail. `last` marks the conversation (or below,
        // the mail) a word was last counted for.
        let mut lengths = vec![0usize; self.names.len()];
        let mut last = vec![0usize; self.names.len()];
        for (n, key) in all.iter().enumerate() {
            for mail in self.threads[&key.2].mails.iter().map(|id| &self.mails[id]) {
                for word in pack::numbers(&mail.words).map(|w| w as usize) {
                    if last[word] != n + 1 {
                        last[word] = n + 1;
                        lengths[word] += 1;
                    }
                }
            }
        }
        for (posting, len) in self.postings.iter_mut().zip(lengths) {
            if len > 0 {
                posting.list = VecDeque::with_capacity(len + len / 8 + 4);
            }
        }

        // Oldest conversation first, so every entry goes on the end.
        last.fill(0);
        let mut n = 0;
        for &(_, _, thrid) in &all {
            let thread = self.threads[&thrid].number;
            for mail in self.threads[&thrid].mails.iter().map(|id| &self.mails[id]) {
                n += 1;
                for word in pack::numbers(&mail.words).map(|w| w as usize) {
                    if last[word] == n {
                        continue;
                    }
                    last[word] = n;
                    let list = &mut self.postings[word].list;
                    match list.back_mut() {
                        Some(entry) if entry.thread == thread => entry.count += 1,
                        _ => list.push_back(Entry { thread, count: 1 }),
                    }
                }
            }
        }
        self.all = all.into_iter().collect();
    }

    /// Take a mail out. An unknown ID changes nothing.
    pub fn remove_mail(&mut self, msgid: u64) {
        let Some(mail) = self.mails.remove(&msgid) else {
            return;
        };
        let thrid = mail.thrid;
        let date = self.date(thrid);
        let key = pos(thrid, date);
        let found = distinct(
            &mut self.seen,
            &mut self.round,
            self.names.len(),
            pack::numbers(&mail.words),
        );
        for id in found {
            let posting = &mut self.postings[id as usize];
            if let Ok(at) = posting.find(&self.slots, key) {
                posting.list[at].count -= 1;
                if posting.list[at].count == 0 {
                    posting.remove(at);
                }
            }
            if posting.list.is_empty() {
                self.release(id);
            }
        }
        if let Some(t) = self.threads.get_mut(&thrid) {
            t.mails.remove(&msgid);
            if t.mails.is_empty() {
                let number = t.number;
                self.free_slots.push(number);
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
        self.write_date(thrid, last_date);
        if !self.threads.contains_key(&thrid) {
            return;
        }
        self.all.remove(&pos(thrid, old));
        self.all.insert(pos(thrid, last_date));
        for id in self.thread_words(thrid) {
            self.postings[id as usize].move_to(&self.slots, pos(thrid, old), last_date);
        }
        self.write_slot(thrid, last_date);
    }

    /// Many dates changed at once (catching up): the same index as calling
    /// `set_thread_date` for each in turn, with each word list redone once.
    pub fn set_thread_dates(&mut self, changes: &[(u64, i64)]) {
        if let [(thrid, date)] = changes {
            self.set_thread_date(*thrid, *date);
            return;
        }
        // Conversation -> the date its entries are still filed under.
        let mut old: HashMap<u64, i64> = HashMap::new();
        for &(thrid, date) in changes {
            old.entry(thrid).or_insert_with(|| self.date(thrid));
            self.write_date(thrid, date);
        }
        // Word -> the keys of its entries that have to move.
        let mut words: HashMap<u32, Vec<Pos>> = HashMap::new();
        let mut changed = Vec::new();
        for (thrid, was) in old {
            let date = self.date(thrid);
            if was == date || !self.threads.contains_key(&thrid) {
                continue;
            }
            self.all.remove(&pos(thrid, was));
            self.all.insert(pos(thrid, date));
            changed.push((thrid, date));
            for id in self.thread_words(thrid) {
                words.entry(id).or_default().push(pos(thrid, was));
            }
        }
        let dates = &self.dates;
        let date_of = |thrid| dates.get(&thrid).copied().unwrap_or(0);
        for (id, keys) in words {
            let posting = &mut self.postings[id as usize];
            match keys.as_slice() {
                [one] => posting.move_to(&self.slots, *one, date_of(one.2)),
                many => posting.move_many(&self.slots, many, date_of),
            }
        }
        for (thrid, date) in changed {
            self.write_slot(thrid, date);
        }
    }

    fn write_slot(&mut self, thrid: u64, date: i64) {
        if let Some(t) = self.threads.get(&thrid) {
            self.slots[t.number as usize].date = date;
        }
    }

    fn write_date(&mut self, thrid: u64, date: i64) {
        if date == 0 {
            self.dates.remove(&thrid);
        } else {
            self.dates.insert(thrid, date);
        }
    }

    /// The different words of a conversation's mails.
    fn thread_words(&mut self, thrid: u64) -> Vec<u32> {
        let mails = &self.mails;
        let words = self
            .threads
            .get(&thrid)
            .into_iter()
            .flat_map(|t| &t.mails)
            .filter_map(|msgid| mails.get(msgid))
            .flat_map(|mail| pack::numbers(&mail.words));
        distinct(&mut self.seen, &mut self.round, self.names.len(), words)
    }

    /// Let go of the numbers not marked in `used`: words of a loaded file
    /// that no mail holds.
    pub(crate) fn release_unused(&mut self, used: &[bool]) {
        for (id, used) in (0u32..).zip(used) {
            if !used {
                self.release(id);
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
                Hits::new(self, Kind::Phrase(list, Box::new(pack::Phrase::new(&ids))))
            }
            _ => Hits::new(self, Kind::Nothing),
        }
    }

    /// The numbers of words that must all exist.
    fn numbers_of(&self, words: &[&str]) -> Option<Vec<u32>> {
        words.iter().map(|w| self.sorted.get(*w).copied()).collect()
    }

    /// Whether a conversation has a mail with the words in a row.
    fn has_run(&self, thrid: u64, phrase: &pack::Phrase) -> bool {
        self.threads.get(&thrid).is_some_and(|mails| {
            mails
                .mails
                .iter()
                .filter_map(|id| self.mails.get(id))
                .any(|m| phrase.is_in(&m.words))
        })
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
    Phrase(Vec<&'a Posting>, Box<pack::Phrase>),
}

/// The conversations an index question matches, not yet listed: ask for them
/// newest first one at a time (`iter`), whether one is among them (`has`),
/// or about how many there are (`estimate`, an upper bound).
pub struct Hits<'a> {
    index: &'a Index,
    kind: Kind<'a>,
}

type Walk<'a> = Rev<vec_deque::Iter<'a, Entry>>;

impl<'a> Hits<'a> {
    fn new(index: &'a Index, kind: Kind<'a>) -> Self {
        Self { index, kind }
    }

    /// An answer with nothing in it.
    pub fn nothing(index: &'a Index) -> Self {
        Self::new(index, Kind::Nothing)
    }

    pub fn estimate(&self) -> usize {
        let len = |p: &&Posting| p.list.len();
        match &self.kind {
            Kind::Nothing => 0,
            Kind::Any(l) => l.iter().map(len).sum(),
            Kind::All(l) | Kind::Phrase(l, _) => l.iter().map(len).min().unwrap_or(0),
        }
    }

    pub fn has(&self, thrid: u64) -> bool {
        let key = pos(thrid, self.index.date(thrid));
        match &self.kind {
            Kind::Nothing => false,
            Kind::Any(l) => l.iter().any(|p| p.holds(&self.index.slots, key)),
            Kind::All(l) => l.iter().all(|p| p.holds(&self.index.slots, key)),
            Kind::Phrase(l, phrase) => {
                l.iter().all(|p| p.holds(&self.index.slots, key))
                    && self.index.has_run(thrid, phrase)
            }
        }
    }

    /// The conversations, newest first.
    pub fn iter(&self) -> Box<dyn Iterator<Item = u64> + '_> {
        match &self.kind {
            Kind::Nothing => Box::new(std::iter::empty()),
            Kind::Any(l) => match l.as_slice() {
                [] => Box::new(std::iter::empty()),
                [one] => Box::new(
                    one.list
                        .iter()
                        .rev()
                        .map(|e| self.index.slots[e.thread as usize].thrid),
                ),
                many => Box::new(Union::new(&self.index.slots, many)),
            },
            Kind::All(l) | Kind::Phrase(l, _) => {
                let Some(&rarest) = l.iter().min_by_key(|p| p.list.len()) else {
                    return Box::new(std::iter::empty());
                };
                let all = rarest
                    .list
                    .iter()
                    .rev()
                    .filter(move |e| {
                        let key = e.pos(&self.index.slots);
                        l.iter()
                            .all(|p| std::ptr::eq(*p, rarest) || p.holds(&self.index.slots, key))
                    })
                    .map(|e| self.index.slots[e.thread as usize].thrid);
                match &self.kind {
                    Kind::Phrase(_, phrase) => {
                        Box::new(all.filter(move |t| self.index.has_run(*t, phrase)))
                    }
                    _ => Box::new(all),
                }
            }
        }
    }
}

/// Several postings read together, newest first, each conversation once.
struct Union<'a> {
    slots: &'a [Slot],
    walks: Vec<Walk<'a>>,
    heap: BinaryHeap<(Pos, usize)>,
    last: Option<Pos>,
}

impl<'a> Union<'a> {
    fn new(slots: &'a [Slot], postings: &[&'a Posting]) -> Self {
        let mut walks: Vec<Walk<'a>> = postings.iter().map(|p| p.list.iter().rev()).collect();
        let mut heap = BinaryHeap::with_capacity(walks.len());
        for (i, walk) in walks.iter_mut().enumerate() {
            if let Some(e) = walk.next() {
                heap.push((e.pos(slots), i));
            }
        }
        Self {
            slots,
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
                self.heap.push((next.pos(self.slots), i));
            }
            if self.last != Some(key) {
                self.last = Some(key);
                return Some(key.2);
            }
        }
        None
    }
}

/// The different word numbers among `words`, each once. `seen` holds per
/// number the `round` it was last taken in; `count` is how many numbers there
/// are.
fn distinct(
    seen: &mut Vec<u32>,
    round: &mut u32,
    count: usize,
    words: impl Iterator<Item = u32>,
) -> Vec<u32> {
    if seen.len() < count {
        seen.resize(count, 0);
    }
    *round = round.wrapping_add(1);
    if *round == 0 {
        seen.fill(0);
        *round = 1;
    }
    let mut out = Vec::new();
    words.for_each(|w| {
        let at = &mut seen[w as usize];
        if *at != *round {
            *at = *round;
            out.push(w);
        }
    });
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::reference::index as reference;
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

    /// Every list holds exactly the conversations its mails say, in order,
    /// with the right date and count, and not much spare room.
    fn check_lists(ix: &Index) {
        assert_eq!(std::mem::size_of::<Entry>(), 8);
        let mut want: HashMap<(u32, u64), u32> = HashMap::new();
        for (_, thrid, words) in ix.mails() {
            for word in words.collect::<BTreeSet<u32>>() {
                *want.entry((word, thrid)).or_default() += 1;
            }
        }
        // Every number is either one conversation's or free.
        assert_eq!(ix.slots.len(), ix.threads.len() + ix.free_slots.len());
        let mut numbers: BTreeSet<u32> = ix.free_slots.iter().copied().collect();
        assert_eq!(numbers.len(), ix.free_slots.len(), "freed twice");
        for (thrid, t) in &ix.threads {
            assert!(numbers.insert(t.number), "number used twice");
            let slot = ix.slots[t.number as usize];
            assert_eq!((slot.thrid, slot.date), (*thrid, ix.date(*thrid)));
        }
        let mut got = HashMap::new();
        for (word, posting) in ix.postings.iter().enumerate() {
            let len = posting.list.len();
            assert!(posting.list.capacity() <= len + len / 4 + 8, "spare room");
            let keys: Vec<Pos> = posting.list.iter().map(|e| e.pos(&ix.slots)).collect();
            assert!(keys.windows(2).all(|w| w[0] < w[1]), "order");
            for e in &posting.list {
                assert!(!ix.free_slots.contains(&e.thread), "freed number held");
                let thrid = ix.slots[e.thread as usize].thrid;
                let count = e.count;
                assert!(count > 0);
                got.insert((word as u32, thrid), count);
            }
        }
        assert_eq!(got, want);
    }

    fn check_answers(ix: &Index, old: &reference::Index, words: &[&str]) {
        assert_eq!(ix.all_threads(), old.all_threads());
        for a in words {
            assert_eq!(ix.word(a), old.word(a));
            assert_eq!(ix.prefix(&a[..1]), old.prefix(&a[..1]));
            for b in words {
                assert_eq!(ix.all_of(&[a, b]), old.all_of(&[a, b]));
                assert_eq!(ix.any_of(&[a, b]), old.any_of(&[a, b]));
                assert_eq!(ix.phrase(&[a, b]), old.phrase(&[a, b]));
                let hits = ix.hits_all(&[a, b]);
                let found = old.all_of(&[a, b]);
                for t in ix.all_threads() {
                    assert_eq!(hits.has(t), found.contains(&t));
                }
            }
        }
    }

    #[test]
    fn random_changes_keep_the_lists_right() {
        let words = [
            "aa", "ab", "ba", "bb", "ca", "cb", "da", "db", "ea", "eb", "fa", "fb",
        ];
        let threads: Vec<u64> = (1..=70).chain([u64::MAX, u64::MAX - 1, 1 << 63]).collect();
        let dates = [
            0,
            0,
            -50,
            -1,
            1,
            10,
            10,
            20,
            30,
            40,
            1_000,
            i64::MAX,
            i64::MIN,
        ];
        let mut state = 5u64;
        let mut below = move |n: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) % n as u64) as usize
        };
        let (mut ix, mut old) = (Index::new(), reference::Index::new());
        for step in 0..6_000 {
            // Grow for a while, then mostly empty, then grow again.
            let adds = if (2_000..3_500).contains(&step) { 1 } else { 5 };
            let id = below(250) as u64;
            let thrid = threads[below(threads.len())];
            let text: Vec<String> = (0..1 + below(6))
                .map(|_| words[below(words.len())].to_string())
                .collect();
            match below(12) {
                n if n < adds => {
                    ix.add_mail(id, thrid, text.clone());
                    old.add_mail(id, thrid, text);
                }
                n if n < 7 => {
                    ix.remove_mail(id);
                    old.remove_mail(id);
                }
                7 => {
                    ix.update_mail(id, text.clone());
                    old.update_mail(id, text);
                }
                _ => {
                    let date = dates[below(dates.len())];
                    ix.set_thread_date(thrid, date);
                    old.set_thread_date(thrid, date);
                }
            }
            check_lists(&ix);
            if step % 200 == 0 {
                check_answers(&ix, &old, &words);
            }
        }
        check_answers(&ix, &old, &words);
    }

    fn entries(ix: &Index) -> Vec<Vec<(i64, u64, u32)>> {
        let list = |p: &Posting| {
            let one = |e: &Entry| {
                let s = ix.slots[e.thread as usize];
                (s.date, s.thrid, e.count)
            };
            p.list.iter().map(one).collect()
        };
        ix.postings.iter().map(list).collect()
    }

    #[test]
    fn a_batch_of_date_changes_is_the_same_as_one_at_a_time() {
        let words = ["aa", "ab", "ba", "bb", "ca", "cb", "da", "db"];
        let threads: Vec<u64> = (1..=60).chain([u64::MAX, 1 << 63, 900]).collect();
        let mut state = 11u64;
        let mut below = move |n: usize| {
            state = state
                .wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407);
            ((state >> 33) % n as u64) as usize
        };
        let (mut one, mut batched) = (Index::new(), Index::new());
        // 900 stays without mail: only its date is kept.
        for id in 0..300 {
            let thrid = threads[below(threads.len() - 1)];
            let text: Vec<String> = (0..1 + below(5))
                .map(|_| words[below(words.len())].to_string())
                .collect();
            one.add_mail(id, thrid, text.clone());
            batched.add_mail(id, thrid, text);
        }
        for round in 0..600 {
            // Both directions, ties, no date, and one conversation twice.
            let size = below(if round % 2 == 0 { 4 } else { 80 });
            let changes: Vec<(u64, i64)> = (0..size)
                .map(|_| {
                    let date = below(40) as i64 - 10;
                    (threads[below(threads.len())], date)
                })
                .collect();
            for &(thrid, date) in &changes {
                one.set_thread_date(thrid, date);
            }
            batched.set_thread_dates(&changes);
            assert_eq!(entries(&batched), entries(&one), "round {round}");
            assert_eq!(batched.all, one.all);
            assert_eq!(batched.dates, one.dates);
            check_lists(&batched);
            // Mail coming and going wraps the queues round.
            let id = below(300) as u64;
            let thrid = threads[below(threads.len() - 1)];
            one.add_mail(id, thrid, vec!["aa".into(), "db".into()]);
            batched.add_mail(id, thrid, vec!["aa".into(), "db".into()]);
        }
    }

    #[test]
    fn a_date_change_moves_to_the_front_the_end_or_nowhere() {
        let mut ix = Index::new();
        ix.add_mail(9, 9, w("alone"));
        ix.set_thread_date(9, 5);
        check_lists(&ix);
        // A list of one.
        ix.set_thread_date(9, -5);
        assert_eq!(ix.word("alone"), [9]);
        check_lists(&ix);
        for t in 1..=5 {
            ix.set_thread_date(t, t as i64 * 10);
            ix.add_mail(t, t, w("x"));
        }
        for (thrid, date, want) in [
            (3, 99, [3, 5, 4, 2, 1]),
            (3, 1, [5, 4, 2, 1, 3]),
            (4, 41, [5, 4, 2, 1, 3]),
            (1, 30, [5, 4, 1, 2, 3]),
        ] {
            ix.set_thread_date(thrid, date);
            assert_eq!(ix.word("x"), want);
            check_lists(&ix);
        }
    }

    #[test]
    fn a_deleted_conversation_leaves_nothing_for_the_next_one() {
        let mut ix = Index::new();
        ix.add_mail(1, 10, w("march invoice"));
        ix.add_mail(2, 10, w("invoice again"));
        ix.add_mail(3, 20, w("lunch plan"));
        ix.set_thread_date(10, 100);
        ix.set_thread_date(20, 50);
        // One of two mails goes: the conversation stays.
        ix.remove_mail(1);
        assert_eq!(ix.word("invoice"), [10]);
        ix.remove_mail(2);
        ix.set_thread_date(10, 0);
        ix.add_mail(4, 30, w("flight booking"));
        ix.set_thread_date(30, 75);
        assert!(ix.word("invoice").is_empty());
        assert!(ix.word("march").is_empty());
        assert_eq!(ix.word("flight"), [30]);
        assert_eq!(ix.all_threads(), [30, 20]);
        check_lists(&ix);
    }

    #[test]
    fn a_bulk_add_into_an_emptied_index_keeps_conversations_apart() {
        let mut ix = Index::new();
        for t in 1..=4 {
            ix.add_mail(t, t, w("old"));
        }
        for t in 1..=4 {
            ix.remove_mail(t);
        }
        let apple = ix.word_number("apple");
        let pear = ix.word_number("pear");
        ix.add_mails_numbers(vec![(11, 101, vec![apple]), (12, 102, vec![pear])]);
        for t in 103..=108 {
            ix.add_mail(t, t, w("plum"));
        }
        assert_eq!(ix.word("apple"), [101]);
        assert_eq!(ix.word("pear"), [102]);
        assert_eq!(ix.word("plum"), [108, 107, 106, 105, 104, 103]);
        check_lists(&ix);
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
