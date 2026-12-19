//! The first download against the Gmail-like fake. Names contain
//! `initial_sync` so that `cargo test initial_sync` runs them all. No real
//! mailbox is used. What the fake sends for BODYSTRUCTURE, `BODY.PEEK`
//! sections, FLAGS and INTERNALDATE follows RFC 3501 and is NOT yet checked
//! against real Gmail (see the note in tests/fake_imap/mod.rs).

mod fake_imap;

use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;
use std::rc::Rc;
use std::sync::{Arc, Mutex};

use async_imap::Session;
use fake_imap::{FakePart, GmailFake, GmailOptions, GmailState, start_gmail};
use terminal_gmail::imap::connect::{ByteCounter, Counted, login};
use terminal_gmail::secrets::{AppPassword, key_from_passphrase};
use terminal_gmail::store::Store;
use terminal_gmail::store::messages::{body_state, flag};
use terminal_gmail::sync::budget::{Budget, Clock, DAY_SECS, Limits, ManualClock, WaitReason};
use terminal_gmail::sync::{
    FIRST_BATCH, LATER_BATCH, Pacing, Progress, Reconnect, Summary, SyncError, Wait, initial_sync,
};
use tokio::io::DuplexStream;

const ADDRESS: &str = "someone@example.test";
const SECRET: &str = "zqxjvkwpmbtnrhgf";
/// A fixed "now" for the fake clock, aligned to a minute.
const START: i64 = 1_800_000_000;

type TestStream = Counted<DuplexStream>;

/// What the test's reconnect gives when the session died: a second fake with
/// the same mail, plus `extra` messages added the way `setup` adds them.
#[derive(Clone, Copy)]
struct ReconnectPlan {
    extra: u32,
    uid_validity: u32,
}

struct Setup {
    session: Session<TestStream>,
    state: Arc<Mutex<GmailState>>,
    store: Store,
    account: i64,
    dir: PathBuf,
    counter: ByteCounter,
    clock: Arc<ManualClock>,
    limits: Limits,
    /// Every wait, with how many metadata fetches the server had served when
    /// it began.
    waits: Rc<RefCell<Vec<(Wait, usize)>>>,
    /// When a wait begins, Gmail stops refusing downloads.
    recover_on_wait: bool,
    reconnect: Option<ReconnectPlan>,
    /// The fake that a reconnect made.
    reconnected: Rc<RefCell<Option<Arc<Mutex<GmailState>>>>>,
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tg-sync-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A fake with `extra` more plain messages, a logged-in session and an empty
/// database. `name` keeps the temporary folders of parallel tests apart.
async fn setup(name: &str, options: GmailOptions, extra: u32) -> Setup {
    let dir = temp_dir(name);
    let store = open_store(&dir);
    let account = store.ensure_account(ADDRESS).unwrap();
    let (session, state, counter) = connect(start_gmail(options)).await;
    if extra > 0 {
        state.lock().unwrap().add_simple(extra);
    }
    Setup {
        session,
        state,
        store,
        account,
        dir,
        counter,
        clock: Arc::new(ManualClock::new(START)),
        limits: Limits::default(),
        waits: Rc::new(RefCell::new(Vec::new())),
        recover_on_wait: false,
        reconnect: None,
        reconnected: Rc::new(RefCell::new(None)),
    }
}

/// `setup` with other limits and a clock that may get stuck (Ctrl-C).
async fn setup_with(
    name: &str,
    options: GmailOptions,
    extra: u32,
    limits: Limits,
    clock: ManualClock,
) -> Setup {
    let mut s = setup(name, options, extra).await;
    s.limits = limits;
    s.clock = Arc::new(clock);
    s
}

/// The limits that make every batch wait: 1,000 bytes a day is less than one
/// listing.
fn tiny(batch_size: Option<usize>, window_secs: i64) -> Limits {
    Limits {
        daily_bytes: 1_000,
        window_secs,
        batch_size,
    }
}

/// A budget that is never reached and a reconnect that never succeeds, for
/// tests that are not about either.
fn default_pacing<'a>(
    store: &'a Store,
    account: i64,
    counter: &ByteCounter,
) -> Pacing<'a, TestStream> {
    Pacing::new(
        Budget::new(
            store,
            account,
            Limits::default(),
            Arc::new(ManualClock::new(START)),
        ),
        counter.clone(),
        |_| {},
        || -> Reconnect<'a, TestStream> { Box::pin(async { None }) },
    )
}

fn open_store(dir: &std::path::Path) -> Store {
    Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap()
}

async fn connect(fake: GmailFake) -> (Session<TestStream>, Arc<Mutex<GmailState>>, ByteCounter) {
    let counter = ByteCounter::new();
    let password = AppPassword::from_typed(SECRET).unwrap();
    let stream = Counted::new(fake.stream, &counter);
    let session = login(stream, ADDRESS, &password).await.unwrap();
    (session, fake.state, counter)
}

async fn run(s: &mut Setup) -> (Result<Summary, SyncError>, Vec<Progress>) {
    let mut seen = Vec::new();
    let (waits, state, recover) = (s.waits.clone(), s.state.clone(), s.recover_on_wait);
    let (plan, made, counter) = (s.reconnect, s.reconnected.clone(), s.counter.clone());
    let mut pacing = Pacing::new(
        Budget::new(&s.store, s.account, s.limits.clone(), s.clock.clone()),
        s.counter.clone(),
        move |wait: &Wait| {
            let mut st = state.lock().unwrap();
            waits.borrow_mut().push((*wait, st.meta_fetches));
            if recover {
                st.throttled = false;
            }
        },
        move || -> Reconnect<'_, TestStream> {
            let counter = counter.clone();
            let made = made.clone();
            Box::pin(async move {
                let plan = plan?;
                let options = GmailOptions {
                    uid_validity: plan.uid_validity,
                    ..GmailOptions::default()
                };
                let fake = start_gmail(options);
                fake.state.lock().unwrap().add_simple(plan.extra);
                let password = AppPassword::from_typed(SECRET).unwrap();
                let stream = Counted::new(fake.stream, &counter);
                let session = login(stream, ADDRESS, &password).await.ok()?;
                *made.borrow_mut() = Some(fake.state);
                Some(session)
            })
        },
    );
    let result = initial_sync(&mut s.session, &s.store, s.account, &mut pacing, &mut |p| {
        seen.push(p)
    })
    .await;
    (result, seen)
}

/// Like `run`, but gives up (as Ctrl-C would) once the clock is stuck.
async fn run_until_stuck(s: &mut Setup) -> Option<(Result<Summary, SyncError>, Vec<Progress>)> {
    let clock = s.clock.clone();
    tokio::select! {
        outcome = run(s) => Some(outcome),
        () = async {
            while !clock.stuck() {
                tokio::task::yield_now().await;
            }
        } => None,
    }
}

fn noops(state: &Arc<Mutex<GmailState>>) -> usize {
    state
        .lock()
        .unwrap()
        .commands
        .iter()
        .filter(|c| c.to_ascii_uppercase().starts_with("NOOP"))
        .count()
}

/// The UIDs of every metadata fetch, in the order asked.
fn meta_fetches(state: &Arc<Mutex<GmailState>>) -> Vec<Vec<u32>> {
    state
        .lock()
        .unwrap()
        .commands
        .iter()
        .filter(|c| c.to_ascii_uppercase().contains("BODYSTRUCTURE"))
        .map(|c| {
            c.split_whitespace()
                .nth(2)
                .unwrap()
                .split(',')
                .map(|n| n.parse().unwrap())
                .collect()
        })
        .collect()
}

#[tokio::test]
async fn initial_sync_downloads_newest_first_with_a_small_first_batch() {
    // 4 default messages (UIDs 10..13) plus 120 more (14..133).
    let mut s = setup("order", GmailOptions::default(), 120).await;
    let (result, progress) = run(&mut s).await;
    let summary = result.unwrap();
    assert_eq!(summary.saved, 124);
    assert!(summary.complete());
    assert_eq!(s.store.account_message_count(s.account).unwrap(), 124);

    let batches = meta_fetches(&s.state);
    assert_eq!(batches.len(), 2, "50, then the rest");
    assert_eq!(batches[0].len(), FIRST_BATCH);
    assert_eq!(batches[1].len(), 124 - FIRST_BATCH);
    assert!(batches[1].len() <= LATER_BATCH);
    // Highest UID (newest) first, and the first batch is the newest 50.
    assert_eq!(batches[0][0], 133);
    assert_eq!(*batches[0].last().unwrap(), 84);
    assert!(batches[0].windows(2).all(|w| w[0] > w[1]));
    assert!(batches[1].iter().all(|u| *u < 84));
    assert_eq!(
        progress,
        vec![
            Progress {
                done: 50,
                total: 124,
                skipped: 0
            },
            Progress {
                done: 124,
                total: 124,
                skipped: 0
            },
        ]
    );
}

#[tokio::test]
async fn initial_sync_resumes_after_being_cut_off_with_no_duplicates() {
    let dir = temp_dir("resume");
    let store = open_store(&dir);
    let account = store.ensure_account(ADDRESS).unwrap();

    // First run: the connection dies when the second batch is asked for.
    let options = GmailOptions {
        drop_after_meta_fetches: Some(1),
        ..GmailOptions::default()
    };
    let (mut session, state, counter) = connect(start_gmail(options)).await;
    state.lock().unwrap().add_simple(120);
    let first = initial_sync(
        &mut session,
        &store,
        account,
        &mut default_pacing(&store, account, &counter),
        &mut |_| {},
    )
    .await;
    assert_eq!(first.unwrap_err(), SyncError::Connection);
    // Only the first, finished batch is saved. The batch in flight is gone.
    assert_eq!(
        store.account_message_count(account).unwrap(),
        FIRST_BATCH as u32
    );
    let progress = store.sync_progress(account).unwrap().unwrap();
    assert_eq!(progress.saved, FIRST_BATCH as u32);
    assert!(!progress.complete);

    // Second run, on a new connection to the same mailbox.
    let (mut session, state, counter) = connect(start_gmail(GmailOptions::default())).await;
    state.lock().unwrap().add_simple(120);
    let summary = initial_sync(
        &mut session,
        &store,
        account,
        &mut default_pacing(&store, account, &counter),
        &mut |_| {},
    )
    .await
    .unwrap();
    assert_eq!(summary.already_stored, FIRST_BATCH as u32);
    assert_eq!(summary.saved, 124 - FIRST_BATCH as u32);
    assert_eq!(store.account_message_count(account).unwrap(), 124);
    assert!(store.sync_progress(account).unwrap().unwrap().complete);
    // Nothing that was already stored is asked for again.
    let asked: Vec<u32> = meta_fetches(&state).into_iter().flatten().collect();
    assert!(
        asked.iter().all(|u| *u < 84),
        "re-downloaded a stored message"
    );
    drop(store);
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn initial_sync_a_second_run_downloads_nothing() {
    let mut s = setup("again", GmailOptions::default(), 0).await;
    let first = run(&mut s).await.0.unwrap();
    assert_eq!(first.saved, 4);
    let before = s.state.lock().unwrap().meta_fetches;
    let second = run(&mut s).await.0.unwrap();
    assert_eq!(second.saved, 0);
    assert_eq!(second.already_stored, 4);
    assert_eq!(s.state.lock().unwrap().meta_fetches, before, "no new fetch");
    assert_eq!(s.store.account_message_count(s.account).unwrap(), 4);
}

#[tokio::test]
async fn initial_sync_attachments_are_not_downloaded() {
    let mut s = setup("attach", GmailOptions::default(), 0).await;
    {
        let mut st = s.state.lock().unwrap();
        let m = st.by_uid(10);
        m.parts = vec![
            FakePart::text("text/plain", "plain words\r\n"),
            FakePart::text("text/html", "<p>html words</p>"),
            FakePart::attachment("../../etc/passwd", 4000),
        ];
    }
    run(&mut s).await.0.unwrap();
    let st = s.state.lock().unwrap();
    let for_ten: Vec<&str> = st
        .sections_fetched
        .iter()
        .filter(|(uid, section)| *uid == 10 && section.starts_with(|c: char| c.is_ascii_digit()))
        .map(|(_, section)| section.as_str())
        .collect();
    assert_eq!(for_ten, vec!["1", "2"], "only the two text parts");
    drop(st);
    let stored = s
        .store
        .stored_message(s.account, 1_000_010)
        .unwrap()
        .unwrap();
    assert_eq!(stored.attachment_count, 1);
    assert_eq!(stored.body_text, "plain words\n");
    assert_eq!(stored.body_html, "<p>html words</p>");
    assert_eq!(stored.structure, "text/plain;text/html;application/pdf*");
    assert!(
        !stored.structure.contains("passwd"),
        "no attachment name is stored"
    );
}

#[tokio::test]
async fn initial_sync_nothing_is_marked_read() {
    let mut s = setup("peek", GmailOptions::default(), 0).await;
    let before: Vec<(u32, Vec<&'static str>)> = s
        .state
        .lock()
        .unwrap()
        .messages
        .iter()
        .map(|m| (m.all_uid, m.flags.clone()))
        .collect();
    run(&mut s).await.0.unwrap();
    let st = s.state.lock().unwrap();
    assert_eq!(st.non_peek_fetches, 0);
    let after: Vec<(u32, Vec<&'static str>)> = st
        .messages
        .iter()
        .map(|m| (m.all_uid, m.flags.clone()))
        .collect();
    assert_eq!(before, after, "no flag changed on the server");
    let commands = st.commands.join("\n").to_ascii_uppercase();
    assert!(!commands.contains("BODY["), "a body was read without PEEK");
    assert!(!commands.contains("RFC822"));
    assert!(
        !commands.contains("STORE"),
        "sync writes nothing to the server"
    );
    assert!(commands.contains("EXAMINE") && !commands.contains("SELECT"));
    drop(st);
    // Message 11 was unseen and still is, in the copy too.
    let eleven = s
        .store
        .stored_message(s.account, 1_000_011)
        .unwrap()
        .unwrap();
    assert_eq!(eleven.flags & flag::SEEN, 0);
}

#[tokio::test]
async fn initial_sync_the_fake_notices_a_read_without_peek() {
    // Guards the check above: if the fake could not tell, that test is empty.
    let (mut session, state, _) = connect(start_gmail(GmailOptions::default())).await;
    session.examine("[Gmail]/All Mail").await.unwrap();
    {
        use futures_util::StreamExt;
        let mut stream = session.uid_fetch("11", "(BODY[1])").await.unwrap();
        while stream.next().await.is_some() {}
    }
    let st = state.lock().unwrap();
    assert_eq!(st.non_peek_fetches, 1);
    assert!(st.message(1_000_011).flags.contains(&"\\Seen"));
}

#[tokio::test]
async fn initial_sync_one_message_gmail_will_not_serve_does_not_stop_the_rest() {
    let options = GmailOptions {
        fail_uids: vec![11],
        ..GmailOptions::default()
    };
    let mut s = setup("broken", options, 0).await;
    let summary = run(&mut s).await.0.unwrap();
    assert_eq!(summary.saved, 3);
    // Gmail's refusal arrives as an answer with nothing in it, so the message
    // is reported as "not returned": the run is not complete, and the message
    // is tried again at the next start.
    assert_eq!(summary.not_returned, 1);
    assert!(!summary.complete());
    assert!(!s.store.sync_progress(s.account).unwrap().unwrap().complete);
    assert!(
        s.store
            .stored_message(s.account, 1_000_011)
            .unwrap()
            .is_none()
    );
    assert!(
        s.store
            .stored_message(s.account, 1_000_012)
            .unwrap()
            .is_some()
    );
    assert!(
        s.store
            .stored_message(s.account, 1_000_010)
            .unwrap()
            .is_some()
    );
}

#[tokio::test]
async fn initial_sync_a_message_with_broken_content_is_stored_as_far_as_it_reads() {
    let mut s = setup("garbled", GmailOptions::default(), 0).await;
    {
        let mut st = s.state.lock().unwrap();
        let m = st.by_uid(10);
        m.parts[0].encoding = "BASE64";
        m.parts[0].body = "!!!! not base64 !!!!".to_string();
        let m = st.by_uid(11);
        m.parts[0].body = "caf=E9 soft=\r\nbreak\x1b[31m".to_string();
        m.parts[0].encoding = "QUOTED-PRINTABLE";
        m.parts[0].charset = "ISO-8859-1";
        m.headers[0].1 = "=?UTF-8?B?SGk=?= =?UTF-8?Q?=C3=A9?=\x1b[0m".to_string();
    }
    let summary = run(&mut s).await.0.unwrap();
    assert_eq!(
        summary.saved, 4,
        "the garbled message does not stop the others"
    );
    assert_eq!(summary.partly_stored, 1);
    let ten = s
        .store
        .stored_message(s.account, 1_000_010)
        .unwrap()
        .unwrap();
    assert_eq!(ten.body_state, body_state::PARTLY);
    let eleven = s
        .store
        .stored_message(s.account, 1_000_011)
        .unwrap()
        .unwrap();
    assert_eq!(eleven.body_state, body_state::COMPLETE);
    assert_eq!(eleven.body_text, "café softbreak[31m");
    assert_eq!(eleven.subject, "Hié[0m");
}

#[tokio::test]
async fn initial_sync_a_batch_that_comes_back_short_is_made_up_one_by_one() {
    let options = GmailOptions {
        omit_once_uid: Some(12),
        ..GmailOptions::default()
    };
    let mut s = setup("short", options, 0).await;
    let summary = run(&mut s).await.0.unwrap();
    assert_eq!(
        summary.saved, 4,
        "the silently missing message was fetched again"
    );
    assert_eq!(summary.not_returned, 0);
    assert!(
        s.store
            .stored_message(s.account, 1_000_012)
            .unwrap()
            .is_some()
    );
    let batches = meta_fetches(&s.state);
    assert_eq!(batches.len(), 2);
    assert_eq!(batches[1], vec![12], "asked for the missing one alone");
}

#[tokio::test]
async fn initial_sync_ids_too_big_for_the_database_are_skipped_and_counted() {
    let mut s = setup("toobig", GmailOptions::default(), 0).await;
    {
        let mut st = s.state.lock().unwrap();
        st.by_uid(10).thread_id = u64::MAX; // thread ID too big
        st.by_uid(11).msg_id = u64::MAX; // message ID too big
        st.by_uid(11).thread_id = u64::MAX;
    }
    let (result, progress) = run(&mut s).await;
    let summary = result.unwrap();
    assert_eq!(summary.saved, 2);
    assert_eq!(summary.skipped_too_big, 2);
    assert_eq!(summary.skipped(), 2);
    assert!(summary.complete(), "complete with 2 skipped");
    assert_eq!(s.store.account_message_count(s.account).unwrap(), 2);
    assert!(
        s.store
            .stored_message(s.account, 1_000_010)
            .unwrap()
            .is_none()
    );
    assert!(
        s.store
            .stored_message(s.account, u64::MAX)
            .unwrap()
            .is_none()
    );
    assert_eq!(progress.last().unwrap().skipped, 2);
    assert_eq!(
        s.store.sync_progress(s.account).unwrap().unwrap().skipped,
        2
    );
    // Nothing was downloaded for the two that cannot be stored.
    let asked: Vec<u32> = meta_fetches(&s.state).into_iter().flatten().collect();
    assert!(!asked.contains(&10) && !asked.contains(&11));
    assert!(asked.contains(&12) && asked.contains(&13));
}

#[tokio::test]
async fn initial_sync_the_largest_id_that_fits_is_stored() {
    let mut s = setup("largest", GmailOptions::default(), 0).await;
    let largest = u64::try_from(i64::MAX).unwrap();
    {
        let mut st = s.state.lock().unwrap();
        st.by_uid(10).msg_id = largest;
        st.by_uid(10).thread_id = largest;
    }
    let summary = run(&mut s).await.0.unwrap();
    assert_eq!(summary.saved, 4);
    assert_eq!(summary.skipped_too_big, 0);
    let stored = s.store.stored_message(s.account, largest).unwrap().unwrap();
    assert_eq!(stored.gm_thrid, largest);
}

#[tokio::test]
async fn initial_sync_one_over_the_largest_id_is_refused() {
    let mut s = setup("overlargest", GmailOptions::default(), 0).await;
    let one_over = u64::try_from(i64::MAX).unwrap() + 1;
    s.state.lock().unwrap().by_uid(10).msg_id = one_over;
    let summary = run(&mut s).await.0.unwrap();
    assert_eq!(summary.skipped_too_big, 1);
    assert_eq!(summary.saved, 3);
    assert!(
        s.store
            .stored_message(s.account, one_over)
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn initial_sync_a_listing_that_does_not_match_the_folder_saves_nothing() {
    let options = GmailOptions {
        extra_all_mail: 1,
        ..GmailOptions::default()
    };
    let mut s = setup("incomplete", options, 0).await;
    let (result, _) = run(&mut s).await;
    assert_eq!(result.unwrap_err(), SyncError::IncompleteListing);
    assert_eq!(s.store.account_message_count(s.account).unwrap(), 0);
}

#[tokio::test]
async fn initial_sync_a_changed_uid_is_matched_by_gmail_id_without_a_download() {
    let mut s = setup("uidchange", GmailOptions::default(), 0).await;
    run(&mut s).await.0.unwrap();
    let before = s.state.lock().unwrap().meta_fetches;
    {
        let mut st = s.state.lock().unwrap();
        for m in &mut st.messages {
            m.all_uid += 100;
        }
    }
    let summary = run(&mut s).await.0.unwrap();
    assert_eq!(summary.saved, 0);
    assert_eq!(summary.already_stored, 4);
    assert_eq!(summary.uids_updated, 4);
    assert_eq!(
        s.state.lock().unwrap().meta_fetches,
        before,
        "no re-download"
    );
    let stored = s
        .store
        .stored_message(s.account, 1_000_012)
        .unwrap()
        .unwrap();
    assert_eq!(stored.uid, Some(112));
    assert_eq!(s.store.account_message_count(s.account).unwrap(), 4);
}

#[tokio::test]
async fn initial_sync_stores_what_gmail_says_about_each_message() {
    let mut s = setup("fields", GmailOptions::default(), 0).await;
    run(&mut s).await.0.unwrap();
    let reply = s
        .store
        .stored_message(s.account, 1_000_012)
        .unwrap()
        .unwrap();
    assert_eq!(
        reply.gm_thrid, 1_000_011,
        "a reply shares its original's thread"
    );
    assert_eq!(reply.uid, Some(12));
    assert_eq!(reply.subject, "Subject 1000012");
    assert_eq!(reply.from_addr, "Sender <sender@example.test>");
    assert_eq!(reply.flags, flag::SEEN | flag::FLAGGED);
    assert!(reply.labels.contains("Inbox"));
    assert!(reply.internal_date.is_some());
    assert_eq!(reply.body_text, "Body of 1000012\n");
    assert_eq!(reply.body_state, body_state::COMPLETE);
    assert_eq!(reply.structure, "text/plain");
    assert_eq!(reply.attachment_count, 0);
    let first = s
        .store
        .stored_message(s.account, 1_000_011)
        .unwrap()
        .unwrap();
    assert_eq!(
        first.gm_thrid, 1_000_011,
        "the first message of a thread: ID equals thread ID"
    );
}

#[tokio::test]
async fn initial_sync_an_empty_mailbox_is_complete() {
    let fake = start_gmail(GmailOptions::default());
    fake.state.lock().unwrap().messages.clear();
    let dir = temp_dir("empty");
    let store = open_store(&dir);
    let account = store.ensure_account(ADDRESS).unwrap();
    let (mut session, _, counter) = connect(fake).await;
    let summary = initial_sync(
        &mut session,
        &store,
        account,
        &mut default_pacing(&store, account, &counter),
        &mut |_| {},
    )
    .await
    .unwrap();
    assert_eq!(summary.listed, 0);
    assert!(summary.complete());
    assert!(store.sync_progress(account).unwrap().unwrap().complete);
    drop(store);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn initial_sync_batch_sizes_are_what_the_plan_says() {
    assert_eq!(FIRST_BATCH, 50);
    assert_eq!(LATER_BATCH, 200);
}

// ---- Step 7a: the daily budget, back-off, waiting and resuming. Time is a
// ---- fake clock, and sleeping only moves it. Names contain `budget`, so
// ---- `cargo test budget` runs them. What the fake says when Gmail refuses a
// ---- download is a guess (see tests/fake_imap/mod.rs): these tests show what
// ---- the app does with such a refusal, not what Gmail sends.

#[tokio::test]
async fn initial_sync_budget_counts_exactly_the_bytes_the_server_sent() {
    let mut s = setup("count", GmailOptions::default(), 20).await;
    let (result, _) = run(&mut s).await;
    assert!(result.unwrap().complete());
    let sent = s.state.lock().unwrap().bytes_written;
    let budget = Budget::new(&s.store, s.account, Limits::default(), s.clock.clone());
    assert!(sent > 10_000, "the fake sent {sent} bytes: a real run");
    assert_eq!(budget.used().unwrap(), sent);
    assert!(s.waits.borrow().is_empty(), "far under the limit: no wait");
}

#[tokio::test]
async fn initial_sync_budget_waits_for_the_limit_then_resumes_newest_first() {
    // 124 messages in batches of 30: 5 batches, and each one starts only
    // after the last day's bytes have rolled off.
    let limits = tiny(Some(30), DAY_SECS);
    let mut s = setup_with(
        "wait",
        GmailOptions::default(),
        120,
        limits,
        ManualClock::new(START),
    )
    .await;
    let (result, progress) = run(&mut s).await;
    let summary = result.unwrap();
    assert_eq!(summary.saved, 124);
    assert!(summary.complete());
    assert_eq!(s.store.account_message_count(s.account).unwrap(), 124);

    let waits = s.waits.borrow();
    assert_eq!(waits.len(), 5, "one wait before each batch");
    assert!(
        waits
            .iter()
            .all(|(w, _)| w.reason == WaitReason::DailyLimit)
    );
    // The nth wait began after n-1 batches had been asked for.
    let before: Vec<usize> = waits.iter().map(|(_, fetches)| *fetches).collect();
    assert_eq!(before, [0, 1, 2, 3, 4]);
    // The wait says how far along the run is.
    assert_eq!((waits[0].0.done, waits[0].0.total), (0, 124));
    assert_eq!((waits[2].0.done, waits[2].0.total), (60, 124));
    assert!(s.clock.now() - START >= 5 * DAY_SECS);

    // Newest first, no message asked for twice.
    let asked: Vec<u32> = meta_fetches(&s.state).into_iter().flatten().collect();
    assert_eq!(asked.len(), 124);
    assert!(asked.windows(2).all(|w| w[0] > w[1]));
    assert_eq!(progress.last().unwrap().done, 124);
}

#[tokio::test]
async fn initial_sync_budget_ctrl_c_in_a_wait_keeps_mail_and_a_restart_still_waits() {
    // The clock gets stuck in the second wait, as if Ctrl-C was pressed there:
    // 289 sleeps of five minutes make the first wait, then 3 more.
    let limits = tiny(Some(30), DAY_SECS);
    let clock = ManualClock::new(START).with_max_sleeps(289 + 3);
    let mut s = setup_with("ctrlc", GmailOptions::default(), 120, limits, clock).await;
    assert!(run_until_stuck(&mut s).await.is_none(), "it was stopped");
    assert_eq!(s.waits.borrow().len(), 2);
    assert_eq!(s.store.account_message_count(s.account).unwrap(), 30);
    assert!(!s.store.sync_progress(s.account).unwrap().unwrap().complete);

    // A new start: a new connection, a new clock at the same time of day, the
    // same database. What was spent is still spent, so it waits at once,
    // before any message is asked for.
    let now = s.clock.now();
    let (session, state, counter) = connect(start_gmail(GmailOptions::default())).await;
    state.lock().unwrap().add_simple(120);
    s.session = session;
    s.state = state;
    s.counter = counter;
    s.clock = Arc::new(ManualClock::new(now));
    s.waits.borrow_mut().clear();
    let (result, progress) = run(&mut s).await;
    let summary = result.unwrap();
    assert_eq!(summary.already_stored, 30);
    assert_eq!(summary.saved, 94);
    let waits = s.waits.borrow();
    assert_eq!(waits[0].1, 0, "the first wait came before any download");
    // Counts are for the whole mailbox: the 30 saved before the restart are
    // in them, so the user never sees "0 of 94" for a mailbox of 124.
    assert_eq!((waits[0].0.done, waits[0].0.total), (30, 124));
    assert_eq!((waits[1].0.done, waits[1].0.total), (60, 124));
    assert_eq!(progress.first().unwrap().done, 60);
    assert!(progress.iter().all(|p| p.total == 124));
    assert_eq!(progress.last().unwrap().done, 124);
    assert_eq!(s.store.account_message_count(s.account).unwrap(), 124);
}

#[tokio::test]
async fn initial_sync_budget_a_refusal_backs_off_then_continues() {
    let mut s = setup("recover", GmailOptions::default(), 120).await;
    s.state.lock().unwrap().throttled = true;
    s.recover_on_wait = true;
    let (result, _) = run(&mut s).await;
    let summary = result.unwrap();
    assert_eq!(summary.saved, 124);
    assert!(summary.complete());
    let waits = s.waits.borrow();
    assert_eq!(waits.len(), 1);
    let (wait, _) = waits[0];
    assert_eq!(wait.reason, WaitReason::Throttled);
    assert_eq!(wait.until - wait.now, 30, "the first wait is 30 seconds");
    assert_eq!(s.clock.sleeps(), [30]);
    assert!(
        s.store.backoff(s.account).unwrap().is_none(),
        "a batch that came through ends the back-off"
    );
}

#[tokio::test]
async fn initial_sync_budget_a_permanent_refusal_keeps_trying_with_longer_waits() {
    // From the 51st message on, every batch is refused. The app never gives
    // up: the wait doubles up to an hour. The clock gets stuck in the fifth
    // wait, as Ctrl-C would.
    let options = GmailOptions {
        fail_uids: (10..84).collect(),
        ..GmailOptions::default()
    };
    let clock = ManualClock::new(START).with_max_sleeps(5);
    let mut s = setup_with("forever", options, 120, Limits::default(), clock).await;
    assert!(run_until_stuck(&mut s).await.is_none());
    let lengths: Vec<i64> = s
        .waits
        .borrow()
        .iter()
        .map(|(w, _)| w.until - w.now)
        .collect();
    assert_eq!(lengths, [30, 60, 120, 240, 480]);
    assert!(
        s.waits
            .borrow()
            .iter()
            .all(|(w, _)| w.reason == WaitReason::Throttled)
    );
    // The first batch was saved; nothing was lost by the refusals.
    assert_eq!(
        s.store.account_message_count(s.account).unwrap(),
        FIRST_BATCH as u32
    );
    assert!(!s.store.sync_progress(s.account).unwrap().unwrap().complete);
    // The back-off is saved, so a restart does not start by asking again.
    assert_eq!(s.store.backoff(s.account).unwrap().unwrap().failures, 5);
}

#[tokio::test]
async fn initial_sync_budget_a_wait_checks_the_connection_every_five_minutes() {
    // One batch, an hour's window: the wait is a little over an hour.
    let limits = tiny(Some(130), 3_600);
    let mut s = setup_with(
        "noop",
        GmailOptions::default(),
        120,
        limits,
        ManualClock::new(START),
    )
    .await;
    let (result, _) = run(&mut s).await;
    assert!(result.unwrap().complete());
    assert_eq!(s.waits.borrow().len(), 1);
    assert!(s.clock.sleeps().iter().all(|secs| *secs <= 300));
    let n = noops(&s.state);
    assert!((12..=14).contains(&n), "{n} NOOPs in about 61 minutes");
}

#[tokio::test]
async fn initial_sync_budget_a_session_that_died_in_a_wait_is_replaced() {
    let options = GmailOptions {
        drop_on_noop: true,
        ..GmailOptions::default()
    };
    let limits = tiny(Some(130), 3_600);
    let mut s = setup_with("reconnect", options, 120, limits, ManualClock::new(START)).await;
    s.reconnect = Some(ReconnectPlan {
        extra: 120,
        uid_validity: 1,
    });
    let (result, _) = run(&mut s).await;
    let summary = result.unwrap();
    assert_eq!(summary.saved, 124);
    assert!(summary.complete());
    assert_eq!(
        s.state.lock().unwrap().meta_fetches,
        0,
        "the old session read nothing"
    );
    let second = s
        .reconnected
        .borrow()
        .clone()
        .expect("a new session was made");
    assert!(second.lock().unwrap().meta_fetches >= 1);
    assert_eq!(s.store.account_message_count(s.account).unwrap(), 124);
}

#[tokio::test]
async fn initial_sync_budget_a_session_that_cannot_come_back_ends_the_run() {
    let options = GmailOptions {
        drop_on_noop: true,
        ..GmailOptions::default()
    };
    let limits = tiny(Some(130), 3_600);
    let mut s = setup_with("noreconnect", options, 120, limits, ManualClock::new(START)).await;
    let (result, _) = run(&mut s).await;
    assert_eq!(result.unwrap_err(), SyncError::Connection);
    assert_eq!(s.store.account_message_count(s.account).unwrap(), 0);
    assert!(!s.store.sync_progress(s.account).unwrap().unwrap().complete);
}

#[tokio::test]
async fn initial_sync_budget_a_mailbox_that_was_reset_during_a_wait_is_refused() {
    let options = GmailOptions {
        drop_on_noop: true,
        ..GmailOptions::default()
    };
    let limits = tiny(Some(130), 3_600);
    let mut s = setup_with("reset", options, 120, limits, ManualClock::new(START)).await;
    s.reconnect = Some(ReconnectPlan {
        extra: 120,
        uid_validity: 2,
    });
    let (result, _) = run(&mut s).await;
    assert_eq!(result.unwrap_err(), SyncError::MailboxReset);
    assert_eq!(s.store.account_message_count(s.account).unwrap(), 0);
    let second = s.reconnected.borrow().clone().unwrap();
    assert_eq!(
        second.lock().unwrap().meta_fetches,
        0,
        "nothing was read from it"
    );
}

#[tokio::test]
async fn initial_sync_budget_the_test_batch_size_replaces_both_normal_sizes() {
    let limits = Limits {
        batch_size: Some(1),
        ..Limits::default()
    };
    let mut s = setup_with(
        "batch1",
        GmailOptions::default(),
        0,
        limits,
        ManualClock::new(START),
    )
    .await;
    let (result, progress) = run(&mut s).await;
    assert_eq!(result.unwrap().saved, 4);
    let batches = meta_fetches(&s.state);
    assert_eq!(batches.len(), 4);
    assert!(batches.iter().all(|b| b.len() == 1));
    assert_eq!(progress.len(), 4);
}

#[tokio::test]
async fn initial_sync_budget_a_mailbox_over_the_old_guard_is_downloaded_in_full() {
    // The step 6 guard refused more than 2,000 messages. The budget replaces
    // it: this mailbox is bigger, and a few MB is far under the day's limit.
    let mut s = setup("big", GmailOptions::default(), 2_100).await;
    let (result, _) = run(&mut s).await;
    let summary = result.unwrap();
    assert_eq!(summary.saved, 2_104);
    assert!(summary.complete());
    assert!(s.waits.borrow().is_empty());
}
