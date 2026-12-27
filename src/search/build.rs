//! Building the index from the store, and keeping a loaded one in step with
//! it. A first build and a reconcile are the same walk: the index starts
//! empty (or as loaded), then every mail it lacks, or holds in an older
//! state, is read from the store in chunks and added. Mail that is removed
//! or waiting to be trashed is dropped. The walk reads local rows only and
//! changes nothing in the store. No mail text is logged or printed.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::JoinHandle;

use super::file::{self, SearchKey};
use super::index::Index;
use super::words::{body_words, words};
use crate::store::{SearchStamp, Store, StoreError};

/// How many mails are read from the store at a time.
const CHUNK: usize = 200;

/// What the index knew about a mail when it was added. If the store now says
/// something else (a body arrived, the conversation changed), the mail is
/// indexed again.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Mark {
    pub thrid: u64,
    pub body_state: u8,
    pub has_body: bool,
}

impl Mark {
    fn of(stamp: &SearchStamp) -> Self {
        Self {
            thrid: stamp.gm_thrid,
            body_state: u8::try_from(stamp.body_state).unwrap_or(u8::MAX),
            has_body: !stamp.body_empty,
        }
    }
}

/// An index and the state each of its mails was indexed in.
#[derive(Default)]
pub struct Built {
    pub index: Index,
    pub(crate) marks: HashMap<u64, Mark>,
}

#[derive(Debug)]
pub enum BuildError {
    Store(StoreError),
    /// Stopped on request (the app is closing).
    Cancelled,
    /// The build thread died.
    Failed,
}

impl From<StoreError> for BuildError {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// How far a build has got, for the label. Counts only.
#[derive(Default)]
pub struct Progress {
    done: AtomicUsize,
    total: AtomicUsize,
    cancel: AtomicBool,
}

impl Progress {
    /// (mails done, mails to do).
    pub fn counts(&self) -> (usize, usize) {
        (
            self.done.load(Ordering::Relaxed),
            self.total.load(Ordering::Relaxed),
        )
    }

    pub fn cancel(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    fn cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }
}

/// The words of one stored mail: subject, people and body.
fn mail_words(text: &crate::store::SearchText) -> Vec<String> {
    let mut out = words(&text.subject);
    out.extend(words(&text.from_addr));
    out.extend(words(&text.to_addr));
    out.extend(words(&text.cc_addr));
    out.extend(body_words(&text.body_text, &text.body_html));
    out
}

/// Bring `built` in step with the store. Returns whether anything changed.
/// Everything is read before anything is dropped, so a failed read leaves
/// the index as it was; nothing is dropped from a listing that did not
/// finish.
pub fn reconcile(
    store: &Store,
    account_id: i64,
    built: &mut Built,
    progress: &Progress,
) -> Result<bool, BuildError> {
    reconcile_with(store, account_id, built, progress, workers())
}

/// How many threads split the words of mail in a build: all cores but one,
/// at most 3, at least 1 (which means no extra thread at all).
fn workers() -> usize {
    std::thread::available_parallelism()
        .map_or(1, std::num::NonZero::get)
        .saturating_sub(1)
        .clamp(1, 3)
}

/// The words of every mail in `texts`, in order, split over `workers` threads.
fn words_of_all(texts: &[crate::store::SearchText], workers: usize) -> Vec<Vec<String>> {
    if workers <= 1 || texts.len() < 2 * workers {
        return texts.iter().map(mail_words).collect();
    }
    let per = texts.len().div_ceil(workers);
    std::thread::scope(|scope| {
        let parts: Vec<_> = texts
            .chunks(per)
            .map(|part| scope.spawn(|| part.iter().map(mail_words).collect::<Vec<_>>()))
            .collect();
        parts
            .into_iter()
            .flat_map(|p| p.join().unwrap_or_default())
            .collect()
    })
}

fn reconcile_with(
    store: &Store,
    account_id: i64,
    built: &mut Built,
    progress: &Progress,
    workers: usize,
) -> Result<bool, BuildError> {
    let stamps = store.search_stamps(account_id)?;
    let dates = store.thread_dates(account_id)?;

    let shown: HashMap<u64, &SearchStamp> = stamps
        .iter()
        .filter(|s| s.shown)
        .map(|s| (s.gm_msgid, s))
        .collect();
    let drops: Vec<u64> = built
        .index
        .mail_ids()
        .into_iter()
        .filter(|id| !shown.contains_key(id))
        .collect();
    let mut todo: Vec<u64> = shown
        .values()
        .filter(|s| built.marks.get(&s.gm_msgid) != Some(&Mark::of(s)))
        .map(|s| s.gm_msgid)
        .collect();
    let mut changed = !drops.is_empty() || !todo.is_empty();

    progress.done.store(0, Ordering::Relaxed);
    progress.total.store(todo.len(), Ordering::Relaxed);

    for id in &drops {
        built.index.remove_mail(*id);
        built.marks.remove(id);
    }

    // Dates first, so new mail goes straight to its place in the list.
    let old: HashMap<u64, i64> = built.index.dates().collect();
    let known: HashSet<u64> = dates.iter().map(|(t, _)| *t).collect();
    let mut moved: Vec<(u64, i64)> = dates
        .iter()
        .filter(|(thrid, date)| old.get(thrid).copied().unwrap_or(0) != *date)
        .copied()
        .collect();
    let gone = old.keys().filter(|t| !known.contains(t));
    moved.extend(gone.map(|thrid| (*thrid, 0)));
    changed |= !moved.is_empty();
    built.index.set_thread_dates(&moved);

    // Oldest conversation first, so each new entry goes on the end of its
    // word lists.
    todo.sort_by_cached_key(|id| {
        let thrid = shown[id].gm_thrid;
        (built.index.list_key(thrid), thrid)
    });

    for chunk in todo.chunks(CHUNK) {
        if progress.cancelled() {
            return Err(BuildError::Cancelled);
        }
        let mut texts = store.search_texts(account_id, chunk)?;
        // The store gives rows in its own order.
        let place: HashMap<u64, usize> = chunk.iter().copied().zip(0..).collect();
        texts.sort_by_key(|t| place.get(&t.gm_msgid).copied());
        let all_words = words_of_all(&texts, workers);
        for (text, words) in texts.iter().zip(all_words) {
            let Some(stamp) = shown.get(&text.gm_msgid) else {
                continue;
            };
            built.index.add_mail(text.gm_msgid, stamp.gm_thrid, words);
            built.marks.insert(text.gm_msgid, Mark::of(stamp));
        }
        progress.done.fetch_add(chunk.len(), Ordering::Relaxed);
    }
    Ok(changed)
}

/// Load the saved index if it is good, reconcile it with the store, and save
/// it again if it changed (or was not there). A file that cannot be used
/// means a silent rebuild. A save that fails is logged (no text) and the
/// index still works.
pub fn load_or_build(
    store: &Store,
    account_id: i64,
    saved: Option<(&std::path::Path, &SearchKey)>,
    progress: &Progress,
) -> Result<Built, BuildError> {
    let loaded = saved.and_then(|(path, key)| file::load(path, key, account_id));
    let fresh = loaded.is_none();
    let mut built = loaded.unwrap_or_default();
    let changed = reconcile(store, account_id, &mut built, progress)?;
    if fresh && !file::repack(account_id, &mut built) {
        reconcile(store, account_id, &mut built, progress)?;
    }
    // Counts only: no words, nothing from any mail.
    log::info!(
        "search index: mails {}, distinct words {}, word record bytes {}",
        built.index.mail_count(),
        built.index.word_count(),
        built.index.record_bytes()
    );
    if let Some((path, key)) = saved
        && (fresh || changed)
        && let Err(error) = file::save(path, key, account_id, &built)
    {
        log::warn!("search index not saved: {}", error.kind());
    }
    Ok(built)
}

/// A build running on its own thread.
pub struct Job {
    progress: Arc<Progress>,
    thread: JoinHandle<Result<Built, BuildError>>,
}

impl Job {
    pub fn progress(&self) -> &Progress {
        &self.progress
    }

    pub fn is_finished(&self) -> bool {
        self.thread.is_finished()
    }

    /// Wait for the end and take the result.
    pub fn finish(self) -> Result<Built, BuildError> {
        self.thread.join().unwrap_or(Err(BuildError::Failed))
    }
}

/// Start loading or building on a background thread. The store is opened on
/// that thread by `open`, so the screen's own connection is never shared.
pub fn start(
    open: impl FnOnce() -> Result<Store, StoreError> + Send + 'static,
    account_id: i64,
    saved: Option<(PathBuf, SearchKey)>,
) -> Job {
    let progress = Arc::new(Progress::default());
    let seen = Arc::clone(&progress);
    let thread = std::thread::spawn(move || {
        let store = open()?;
        let file = saved.as_ref().map(|(p, k)| (p.as_path(), k));
        load_or_build(&store, account_id, file, &seen)
    });
    Job { progress, thread }
}

#[cfg(test)]
mod tests {
    use super::file::new_path;
    use super::*;
    use crate::secrets::key_from_passphrase;
    use crate::store::messages::{NewMessage, body_state};

    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    struct Fixture {
        store: Store,
        account: i64,
        dir: PathBuf,
        key: SearchKey,
    }

    fn fixture(name: &str) -> Fixture {
        let dir = std::env::temp_dir().join(format!(
            "tg-build-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let db = key_from_passphrase("test").unwrap();
        let store = Store::open(&dir.join("mail.db"), &db).unwrap();
        let account = store.add_account("me@example.test").unwrap();
        Fixture {
            store,
            account,
            dir,
            key: SearchKey::derive(&db, file::TEST_ROUNDS),
        }
    }

    impl Fixture {
        fn idx(&self) -> PathBuf {
            self.dir.join("search.idx")
        }

        fn put(&self, id: u64, thrid: u64, subject: &str, body: &str, state: i64) {
            self.store
                .save_batch(
                    self.account,
                    &[NewMessage {
                        gm_msgid: id,
                        gm_thrid: thrid,
                        labels: "\\\\Inbox".into(),
                        internal_date: Some(1_600_000_000 + id as i64),
                        subject: subject.into(),
                        from_addr: "Ann <ann@example.test>".into(),
                        body_text: body.into(),
                        body_state: state,
                        ..NewMessage::default()
                    }],
                )
                .unwrap();
        }

        fn run(&self) -> Built {
            let saved = Some((
                self.idx(),
                SearchKey::derive(&key_from_passphrase("test").unwrap(), file::TEST_ROUNDS),
            ));
            let file = saved.as_ref().map(|(p, k)| (p.as_path(), k));
            load_or_build(&self.store, self.account, file, &Progress::default()).unwrap()
        }
    }

    fn found(built: &Built, word: &str) -> Vec<u64> {
        built.index.word(word)
    }

    #[test]
    fn first_build_indexes_everything_and_saves() {
        let f = fixture("first");
        f.put(10, 1, "Zebra plan", "quartz numbers", body_state::COMPLETE);
        f.put(20, 2, "Other", "nothing here", body_state::COMPLETE);
        let built = f.run();
        assert_eq!(built.index.mail_count(), 2);
        assert_eq!(found(&built, "quartz"), vec![1]);
        assert_eq!(found(&built, "ann"), vec![2, 1]);
        assert!(f.idx().exists());
        assert!(!new_path(&f.idx()).exists());
    }

    /// What a build and a catch-up give, against the old index fed straight
    /// from the store.
    #[test]
    fn a_reconcile_gives_the_same_results_as_the_old_index() {
        let f = fixture("reference");
        let vocab = ["pear", "plum", "fig", "date", "lime"];
        let put = |i: u64| {
            let body = format!(
                "{} {} {}",
                vocab[i as usize % 5],
                vocab[i as usize % 3],
                vocab[i as usize / 7 % 5]
            );
            f.put(i, 1 + i * 13 % 40, "s", &body, body_state::COMPLETE);
        };
        let compare = |built: &Built, ids: &[u64]| {
            let mut old = crate::search::reference::index::Index::new();
            let stamps = f.store.search_stamps(f.account).unwrap();
            for text in f.store.search_texts(f.account, ids).unwrap() {
                let stamp = stamps.iter().find(|s| s.gm_msgid == text.gm_msgid);
                old.add_mail(text.gm_msgid, stamp.unwrap().gm_thrid, mail_words(&text));
            }
            for (thrid, date) in f.store.thread_dates(f.account).unwrap() {
                old.set_thread_date(thrid, date);
            }
            assert_eq!(built.index.all_threads(), old.all_threads());
            for a in vocab {
                assert_eq!(built.index.word(a), old.word(a));
                for b in vocab {
                    assert_eq!(built.index.all_of(&[a, b]), old.all_of(&[a, b]));
                    assert_eq!(built.index.phrase(&[a, b]), old.phrase(&[a, b]));
                }
            }
        };
        // More than one chunk.
        let mut ids: Vec<u64> = (1..=450).collect();
        ids.iter().for_each(|i| put(*i));
        let mut built = Built::default();
        reconcile(&f.store, f.account, &mut built, &Progress::default()).unwrap();
        compare(&built, &ids);

        (451..=500).for_each(put);
        f.store.mark_removed(f.account, &[3, 44, 450], 5).unwrap();
        ids.extend(451..=500);
        ids.retain(|i| ![3, 44, 450].contains(i));
        reconcile(&f.store, f.account, &mut built, &Progress::default()).unwrap();
        compare(&built, &ids);
    }

    #[test]
    fn progress_counts_the_mails_to_do() {
        let f = fixture("progress");
        for i in 1..=5u64 {
            f.put(i * 10, i, "s", "b", body_state::COMPLETE);
        }
        let progress = Progress::default();
        let mut built = Built::default();
        reconcile(&f.store, f.account, &mut built, &progress).unwrap();
        assert_eq!(progress.counts(), (5, 5));
    }

    #[test]
    fn a_fresh_build_is_renumbered_and_still_up_to_date() {
        let f = fixture("repack");
        f.put(
            1,
            1,
            "rare words",
            "often often often",
            body_state::COMPLETE,
        );
        f.put(2, 2, "other", &"often ".repeat(20), body_state::COMPLETE);
        let mut built = f.run();
        // The most used word has the first number.
        assert_eq!(built.index.word_text(0), "often");
        assert_eq!(built.index.phrase(&["rare", "words"]), vec![1]);
        let again = reconcile(&f.store, f.account, &mut built, &Progress::default());
        assert!(!again.unwrap());
    }

    #[test]
    fn a_cancelled_build_gives_nothing() {
        let f = fixture("cancel");
        f.put(10, 1, "s", "b", body_state::COMPLETE);
        let progress = Progress::default();
        progress.cancel();
        let mut built = Built::default();
        let r = reconcile(&f.store, f.account, &mut built, &progress);
        assert!(matches!(r, Err(BuildError::Cancelled)));
    }

    #[test]
    fn a_background_build_finishes() {
        let f = fixture("job");
        f.put(10, 1, "Zebra", "b", body_state::COMPLETE);
        let path = f.dir.join("mail.db");
        let job = start(
            move || Store::open_reader(&path, &key_from_passphrase("test").unwrap()),
            f.account,
            Some((
                f.idx(),
                SearchKey::derive(&key_from_passphrase("test").unwrap(), file::TEST_ROUNDS),
            )),
        );
        let built = job.finish().unwrap();
        assert_eq!(found(&built, "zebra"), vec![1]);
        assert!(f.idx().exists());
    }

    #[test]
    fn a_file_one_mail_behind_is_caught_up_on_load() {
        let f = fixture("behind");
        f.put(10, 1, "Zebra", "b", body_state::COMPLETE);
        f.run();
        f.put(20, 2, "Giraffe", "b", body_state::COMPLETE);
        let built = f.run();
        assert_eq!(found(&built, "giraffe"), vec![2]);
        assert_eq!(built.index.mail_count(), 2);
        // And the new state was saved.
        let again = file::load(&f.idx(), &f.key, f.account).unwrap();
        assert_eq!(again.index.mail_count(), 2);
    }

    #[test]
    fn a_body_that_arrived_is_indexed_again() {
        let f = fixture("body");
        f.put(10, 1, "Zebra", "", body_state::NONE);
        let built = f.run();
        assert!(found(&built, "marmalade").is_empty());
        f.put(10, 1, "Zebra", "marmalade jar", body_state::COMPLETE);
        let built = f.run();
        assert_eq!(found(&built, "marmalade"), vec![1]);
    }

    #[test]
    fn removed_and_trashed_mail_is_dropped() {
        let f = fixture("drop");
        f.put(10, 1, "Zebra", "b", body_state::COMPLETE);
        f.put(20, 2, "Giraffe", "b", body_state::COMPLETE);
        f.run();
        f.store.mark_removed(f.account, &[10], 5).unwrap();
        let built = f.run();
        assert!(found(&built, "zebra").is_empty());
        assert_eq!(found(&built, "giraffe"), vec![2]);
        assert!(!built.marks.contains_key(&10));
    }

    #[test]
    fn a_truncated_file_is_rebuilt_silently() {
        let f = fixture("trunc");
        f.put(10, 1, "Zebra", "b", body_state::COMPLETE);
        f.run();
        let bytes = std::fs::read(f.idx()).unwrap();
        std::fs::write(f.idx(), &bytes[..bytes.len() / 2]).unwrap();
        assert!(file::load(&f.idx(), &f.key, f.account).is_none());
        std::fs::write(f.idx(), &bytes[..10]).unwrap();
        assert!(file::load(&f.idx(), &f.key, f.account).is_none());
        std::fs::write(f.idx(), b"").unwrap();
        assert!(file::load(&f.idx(), &f.key, f.account).is_none());
        let built = f.run();
        assert_eq!(found(&built, "zebra"), vec![1]);
        assert!(file::load(&f.idx(), &f.key, f.account).is_some());
    }

    #[test]
    fn a_damaged_or_foreign_file_is_not_used() {
        let f = fixture("damaged");
        f.put(10, 1, "Zebra", "b", body_state::COMPLETE);
        f.run();
        let mut bytes = std::fs::read(f.idx()).unwrap();
        let last = bytes.len() - 20;
        bytes[last] ^= 0xFF;
        std::fs::write(f.idx(), &bytes).unwrap();
        assert!(file::load(&f.idx(), &f.key, f.account).is_none());
        // Other format number.
        f.run();
        let mut bytes = std::fs::read(f.idx()).unwrap();
        bytes[8] = 99;
        std::fs::write(f.idx(), &bytes).unwrap();
        assert!(file::load(&f.idx(), &f.key, f.account).is_none());
        // Other account.
        f.run();
        assert!(file::load(&f.idx(), &f.key, f.account + 1).is_none());
    }

    #[test]
    fn a_wrong_key_means_a_rebuild() {
        let f = fixture("wrongkey");
        f.put(10, 1, "Zebra", "b", body_state::COMPLETE);
        f.run();
        let wrong = SearchKey::derive(&key_from_passphrase("other").unwrap(), file::TEST_ROUNDS);
        assert!(file::load(&f.idx(), &wrong, f.account).is_none());
        let built = load_or_build(
            &f.store,
            f.account,
            Some((&f.idx(), &wrong)),
            &Progress::default(),
        )
        .unwrap();
        assert_eq!(found(&built, "zebra"), vec![1]);
        // The file now belongs to the new key.
        assert!(file::load(&f.idx(), &wrong, f.account).is_some());
        assert!(file::load(&f.idx(), &f.key, f.account).is_none());
    }

    #[test]
    fn a_crash_between_write_and_rename_keeps_the_old_file() {
        let f = fixture("crash");
        f.put(10, 1, "Zebra", "b", body_state::COMPLETE);
        f.run();
        f.put(20, 2, "Giraffe", "b", body_state::COMPLETE);
        let mut next = Built::default();
        reconcile(&f.store, f.account, &mut next, &Progress::default()).unwrap();
        // Written, then the app died before the rename.
        let temp = file::write_new(&f.idx(), &f.key, f.account, &next).unwrap();
        assert!(temp.exists());
        let old = file::load(&f.idx(), &f.key, f.account).unwrap();
        assert_eq!(old.index.mail_count(), 1);
        // The next start finds the old file, catches up, and clears the leftover.
        let built = f.run();
        assert_eq!(built.index.mail_count(), 2);
        assert!(!new_path(&f.idx()).exists());
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let f = fixture("mode");
        f.put(10, 1, "Zebra", "b", body_state::COMPLETE);
        f.run();
        let mode = std::fs::metadata(f.idx()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn the_file_holds_no_readable_words() {
        let f = fixture("opaque");
        f.put(
            10,
            1,
            "Zebraquartzsubject",
            "marmaladebody",
            body_state::COMPLETE,
        );
        f.run();
        let bytes = std::fs::read(f.idx()).unwrap();
        let has = |needle: &[u8]| bytes.windows(needle.len()).any(|w| w == needle);
        assert!(!has(b"zebraquartzsubject"));
        assert!(!has(b"marmaladebody"));
    }

    #[test]
    fn dates_survive_a_save_and_load() {
        let f = fixture("dates");
        f.put(10, 1, "Zebra", "b", body_state::COMPLETE);
        f.put(20, 2, "Zebra", "b", body_state::COMPLETE);
        let built = f.run();
        let loaded = file::load(&f.idx(), &f.key, f.account).unwrap();
        assert_eq!(found(&loaded, "zebra"), found(&built, "zebra"));
        assert_eq!(loaded.index.list_key(2), built.index.list_key(2));
    }
}
