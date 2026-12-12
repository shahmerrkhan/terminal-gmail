//! Catch-up passes (step 8a) against the Gmail-like fake. Names contain
//! `incremental`, so `cargo test incremental` runs them all. No real mailbox
//! is used. What the fake sends for `CHANGEDSINCE` follows the real shapes seen
//! in the step 8-0 run (a second parenthesised list, every row with UID,
//! X-GM-MSGID, X-GM-THRID, FLAGS, X-GM-LABELS and MODSEQ).

mod fake_imap;

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_imap::Session;
use fake_imap::{GmailOptions, GmailState, connect_again, start_gmail};
use terminal_gmail::imap::connect::{ByteCounter, Counted, login};
use terminal_gmail::secrets::{AppPassword, key_from_passphrase};
use terminal_gmail::store::Store;
use terminal_gmail::store::messages::{NewMessage, body_state, flag};
use terminal_gmail::sync::budget::{Budget, Limits, ManualClock};
use terminal_gmail::sync::incremental::FULL_CHECK_EVERY_SECS;
use terminal_gmail::sync::{
    FullReason, Pacing, PassSummary, Reconnect, SyncError, initial_sync, run_pass,
};
use tokio::io::DuplexStream;

const ADDRESS: &str = "someone@example.test";
const SECRET: &str = "zqxjvkwpmbtnrhgf";
const START: i64 = 1_800_000_000;
/// The four messages of the fake: three in the inbox, one sent.
const INBOX_1: u64 = 1_000_010;
const INBOX_2: u64 = 1_000_011;
const INBOX_3: u64 = 1_000_012;
const SENT: u64 = 1_000_013;

type TestStream = Counted<DuplexStream>;

struct Env {
    session: Session<TestStream>,
    state: Arc<Mutex<GmailState>>,
    store: Store,
    account: i64,
    dir: PathBuf,
    counter: ByteCounter,
    clock: Arc<ManualClock>,
    limits: Limits,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn open_store(dir: &std::path::Path) -> Store {
    Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap()
}

async fn log_in(stream: DuplexStream, counter: &ByteCounter) -> Session<TestStream> {
    let password = AppPassword::from_typed(SECRET).unwrap();
    login(Counted::new(stream, counter), ADDRESS, &password)
        .await
        .unwrap()
}

/// A logged-in session to a fake, an empty database, no download yet.
async fn bare(name: &str, options: GmailOptions) -> Env {
    let dir = std::env::temp_dir().join(format!("tg-incr-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let store = open_store(&dir);
    let account = store.ensure_account(ADDRESS).unwrap();
    let fake = start_gmail(options);
    let counter = ByteCounter::new();
    let session = log_in(fake.stream, &counter).await;
    Env {
        session,
        state: fake.state,
        store,
        account,
        dir,
        counter,
        clock: Arc::new(ManualClock::new(START)),
        limits: Limits::default(),
    }
}

fn pacing<'a>(
    store: &'a Store,
    account: i64,
    limits: &Limits,
    clock: &Arc<ManualClock>,
    counter: &ByteCounter,
) -> Pacing<'a, TestStream> {
    Pacing::new(
        Budget::new(store, account, limits.clone(), clock.clone()),
        counter.clone(),
        |_| {},
        || -> Reconnect<'a, TestStream> { Box::pin(async { None }) },
    )
}

async fn first_download(e: &mut Env) {
    let mut p = pacing(&e.store, e.account, &e.limits, &e.clock, &e.counter);
    initial_sync(&mut e.session, &e.store, e.account, &mut p, &mut |_| {})
        .await
        .unwrap();
}

/// A fake whose first download is done: four messages stored.
async fn env(name: &str) -> Env {
    let mut e = bare(name, GmailOptions::default()).await;
    first_download(&mut e).await;
    e
}

async fn pass(e: &mut Env, first_in_run: bool) -> Result<PassSummary, SyncError> {
    let mut p = pacing(&e.store, e.account, &e.limits, &e.clock, &e.counter);
    run_pass(&mut e.session, &e.store, e.account, &mut p, first_in_run).await
}

/// `env` and the baseline pass, so the next passes are normal ones.
async fn baselined(name: &str) -> Env {
    let mut e = env(name).await;
    let done = pass(&mut e, true).await.unwrap();
    assert_eq!(done.full_check, Some(FullReason::NoBaseline));
    e
}

fn number(e: &Env) -> Option<u64> {
    e.store
        .incremental_state(e.account)
        .unwrap()
        .and_then(|s| s.highest_modseq)
}

/// Full ID lists the client asked for: `1:*` without `CHANGEDSINCE`.
fn full_listings(state: &Arc<Mutex<GmailState>>) -> usize {
    state
        .lock()
        .unwrap()
        .commands
        .iter()
        .map(|c| c.to_ascii_uppercase())
        // The first download's own list has no labels in it.
        .filter(|c| {
            c.starts_with("UID FETCH 1:*")
                && c.contains("X-GM-LABELS")
                && !c.contains("CHANGEDSINCE")
        })
        .count()
}

fn changedsince_asks(state: &Arc<Mutex<GmailState>>) -> usize {
    state
        .lock()
        .unwrap()
        .commands
        .iter()
        .filter(|c| c.to_ascii_uppercase().contains("CHANGEDSINCE"))
        .count()
}

fn bodies_fetched(state: &Arc<Mutex<GmailState>>) -> usize {
    state.lock().unwrap().sections_fetched.len()
}

fn stored(e: &Env, id: u64) -> terminal_gmail::store::messages::StoredMessage {
    e.store.stored_message(e.account, id).unwrap().unwrap()
}

#[tokio::test]
async fn incremental_first_pass_is_the_baseline_and_saves_the_mailbox_number() {
    let mut e = env("baseline").await;
    assert_eq!(number(&e), None, "no number before the first pass");
    let done = pass(&mut e, true).await.unwrap();
    assert_eq!(done.full_check, Some(FullReason::NoBaseline));
    assert!(done.number_saved);
    assert_eq!(number(&e), Some(e.state.lock().unwrap().modseq));
    assert_eq!(
        full_listings(&e.state),
        1,
        "one list: baseline and start together"
    );
    assert_eq!(changedsince_asks(&e.state), 0, "no number yet to ask from");
    assert_eq!(done.saved, 0, "everything is stored already");
}

#[tokio::test]
async fn incremental_baseline_refreshes_old_mail_and_fills_a_missing_uid() {
    // A database from before step 8, with one mail that came from a Takeout
    // import (no UID) and a wrong flag, and only part of the mailbox.
    let mut e = bare("takeout", GmailOptions::default()).await;
    e.store.start_run(e.account, 1, 4, 0).unwrap();
    e.store.finish_run(e.account, true).unwrap();
    let old = NewMessage {
        gm_msgid: INBOX_2,
        gm_thrid: INBOX_2,
        uid: None,
        flags: flag::SEEN,
        labels: String::new(),
        subject: "imported".into(),
        body_text: "kept body".into(),
        body_state: body_state::COMPLETE,
        ..NewMessage::default()
    };
    e.store.save_batch(e.account, &[old]).unwrap();
    let done = pass(&mut e, true).await.unwrap();
    assert_eq!(done.new_found, 3, "the other three are downloaded");
    let m = stored(&e, INBOX_2);
    assert_eq!(m.uid, Some(11), "the baseline fills the UID");
    assert_eq!(m.flags, 0, "the server says unread");
    assert!(m.labels.contains("Inbox") && m.labels.contains("Important"));
    assert_eq!(
        m.body_text, "kept body",
        "the imported body is not downloaded again"
    );
    assert_eq!(e.store.account_message_count(e.account).unwrap(), 4);
    assert!(done.number_saved);
}

#[tokio::test]
async fn incremental_new_mail_is_saved_once() {
    let mut e = baselined("newmail").await;
    let ids = e.state.lock().unwrap().arrive(2);
    let before = bodies_fetched(&e.state);
    let done = pass(&mut e, false).await.unwrap();
    assert_eq!((done.new_found, done.saved, done.skipped), (2, 2, 0));
    assert_eq!(
        done.full_check, None,
        "arrivals alone do not need a full list"
    );
    assert_eq!(e.store.account_message_count(e.account).unwrap(), 6);
    for id in ids {
        let m = stored(&e, id);
        assert!(m.body_text.starts_with("Body of"));
        assert_eq!(m.flags & flag::SEEN, 0, "arrived unread, still unread");
    }
    let after = bodies_fetched(&e.state);
    assert!(after > before);
    // Nothing is new now: nothing is fetched again.
    let again = pass(&mut e, false).await.unwrap();
    assert_eq!(
        (again.changed_rows, again.new_found, again.saved),
        (0, 0, 0)
    );
    assert_eq!(bodies_fetched(&e.state), after);
    assert_eq!(number(&e), Some(e.state.lock().unwrap().modseq));
}

#[tokio::test]
async fn incremental_changed_flags_and_labels_are_written() {
    let mut e = baselined("changes").await;
    {
        let mut st = e.state.lock().unwrap();
        st.set_flags(INBOX_1, &["\\Seen", "\\Flagged"]);
        st.set_labels(SENT, &["\"\\\\Sent\"", "\"Receipts\""]);
        st.archive(INBOX_2);
    }
    let before = bodies_fetched(&e.state);
    let done = pass(&mut e, false).await.unwrap();
    assert_eq!(done.changed_rows, 3);
    assert_eq!(done.updated, 3);
    assert_eq!(done.new_found, 0);
    assert_eq!(
        bodies_fetched(&e.state),
        before,
        "no body is downloaded for a change"
    );
    assert_eq!(stored(&e, INBOX_1).flags, flag::SEEN | flag::FLAGGED);
    assert!(stored(&e, SENT).labels.contains("Receipts"));
    assert!(!stored(&e, INBOX_2).labels.contains("Inbox"), "archived");
    assert_eq!(done.full_check, None);
    // The same changes again change nothing.
    let again = pass(&mut e, false).await.unwrap();
    assert_eq!((again.changed_rows, again.updated), (0, 0));
}

#[tokio::test]
async fn incremental_mail_gone_from_all_mail_is_marked_removed_and_kept() {
    let mut e = baselined("trash").await;
    e.state.lock().unwrap().trash_message(INBOX_3);
    let done = pass(&mut e, false).await.unwrap();
    assert_eq!(done.full_check, Some(FullReason::CountsDiffer));
    assert_eq!(done.marked_removed, 1);
    let m = stored(&e, INBOX_3);
    assert!(m.removed_at.is_some());
    assert!(m.body_text.starts_with("Body of"), "the local copy is kept");
    assert_eq!(e.store.account_message_count(e.account).unwrap(), 4);
    assert_eq!(e.store.active_message_count(e.account).unwrap(), 3);
    // Quiet again: the removed mail does not keep the counts apart.
    let quiet = pass(&mut e, false).await.unwrap();
    assert_eq!(quiet.full_check, None);

    // Back from the bin: new UID, no download, mark cleared.
    let lists = full_listings(&e.state);
    let before = bodies_fetched(&e.state);
    e.state.lock().unwrap().untrash(INBOX_3);
    let back = pass(&mut e, false).await.unwrap();
    assert_eq!(back.revived, 1);
    assert_eq!(back.new_found, 0);
    assert_eq!(
        bodies_fetched(&e.state),
        before,
        "no download for mail that returns"
    );
    let m = stored(&e, INBOX_3);
    assert_eq!(m.removed_at, None);
    assert_eq!(m.uid, Some(14), "the new UID is written down");
    assert_eq!(e.store.active_message_count(e.account).unwrap(), 4);
    assert_eq!(full_listings(&e.state), lists, "no full list was needed");
}

#[tokio::test]
async fn incremental_the_number_is_the_one_read_at_the_start_not_a_row_number() {
    let mut e = baselined("startnumber").await;
    e.state.lock().unwrap().arrive(1);
    // The mailbox moves without any row carrying the new number, and moves
    // again while the pass is asking for changes.
    let at_start = {
        let mut st = e.state.lock().unwrap();
        st.move_mailbox_number(10);
        st.bump_after_changedsince = 7;
        st.modseq
    };
    let highest_row = e
        .state
        .lock()
        .unwrap()
        .messages
        .iter()
        .map(|m| m.modseq)
        .max()
        .unwrap();
    assert!(highest_row < at_start);
    pass(&mut e, false).await.unwrap();
    assert_eq!(number(&e), Some(at_start));
    assert!(e.state.lock().unwrap().modseq > at_start);
}

#[tokio::test]
async fn incremental_the_number_waits_until_all_new_mail_is_stored() {
    // The connection is cut at the second batch of new mail.
    let options = GmailOptions {
        drop_after_meta_fetches: Some(2),
        ..GmailOptions::default()
    };
    let mut e = bare("cutoff", options).await;
    first_download(&mut e).await;
    e.limits.batch_size = Some(2);
    pass(&mut e, true).await.unwrap();
    let old_number = number(&e);
    e.state.lock().unwrap().arrive(5);
    let result = pass(&mut e, false).await;
    assert_eq!(result.unwrap_err(), SyncError::Connection);
    assert_eq!(number(&e), old_number, "the old number stays");
    assert_eq!(
        e.store.account_message_count(e.account).unwrap(),
        6,
        "one batch was saved"
    );

    // Restart on a new connection to the same mailbox. The mailbox number
    // moves a bit more without any row changing.
    e.state.lock().unwrap().move_mailbox_number(3);
    let stream = connect_again(&e.state, GmailOptions::default());
    e.session = log_in(stream, &e.counter).await;
    let done = pass(&mut e, true).await.unwrap();
    assert_eq!(done.saved, 3, "only what was missing");
    assert_eq!(e.store.account_message_count(e.account).unwrap(), 9);
    assert_eq!(number(&e), Some(e.state.lock().unwrap().modseq));
    let fetched = e.state.lock().unwrap().sections_fetched.clone();
    let mut unique = fetched.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(fetched.len(), unique.len(), "nothing was downloaded twice");
}

#[tokio::test]
async fn incremental_the_number_waits_when_gmail_does_not_return_new_mail() {
    // Gmail leaves one new message out of every answer, even one by one.
    let mut e = baselined("notreturned").await;
    let ids = e.state.lock().unwrap().arrive(2);
    let old = number(&e);
    e.state.lock().unwrap().fail_to_return(ids[1]);
    let done = pass(&mut e, false).await.unwrap();
    assert_eq!(done.not_returned, 1);
    assert!(!done.number_saved);
    assert_eq!(number(&e), old);
    // Gmail recovers: the next pass gets the missing one, not the stored one.
    e.state.lock().unwrap().return_again();
    let before = e.state.lock().unwrap().sections_fetched.len();
    let done = pass(&mut e, false).await.unwrap();
    assert_eq!((done.new_found, done.saved), (1, 1));
    assert!(done.number_saved);
    assert!(e.state.lock().unwrap().sections_fetched.len() > before);
    assert_eq!(e.store.account_message_count(e.account).unwrap(), 6);
}

#[tokio::test]
async fn incremental_skipped_mail_does_not_cause_a_full_list_every_pass() {
    let mut e = bare("skipped", GmailOptions::default()).await;
    {
        // One message has IDs the database cannot hold: skipped on purpose.
        let mut st = e.state.lock().unwrap();
        st.by_uid(13).msg_id = u64::MAX;
        st.by_uid(13).thread_id = u64::MAX;
    }
    first_download(&mut e).await;
    assert_eq!(e.store.account_message_count(e.account).unwrap(), 3);
    let first = pass(&mut e, true).await.unwrap();
    assert_eq!(first.full_check, Some(FullReason::NoBaseline));
    assert_eq!(
        e.store
            .incremental_state(e.account)
            .unwrap()
            .unwrap()
            .skipped,
        1
    );
    assert_eq!(full_listings(&e.state), 1);
    for _ in 0..3 {
        let quiet = pass(&mut e, false).await.unwrap();
        assert_eq!(quiet.full_check, None);
    }
    // New mail does not change that either.
    e.state.lock().unwrap().arrive(1);
    let more = pass(&mut e, false).await.unwrap();
    assert_eq!((more.saved, more.full_check), (1, None));
    // Touching the skipped mail does not either.
    e.state.lock().unwrap().touch_by_uid(13);
    let touched = pass(&mut e, false).await.unwrap();
    assert_eq!(
        (touched.new_found, touched.skipped, touched.full_check),
        (0, 1, None)
    );
    assert_eq!(
        full_listings(&e.state),
        1,
        "still the one list of the baseline"
    );
}

#[tokio::test]
async fn incremental_the_full_id_check_runs_at_start_when_counts_differ_and_every_6_hours() {
    let mut e = baselined("triggers").await;
    assert_eq!(full_listings(&e.state), 1);
    // A quiet pass needs no list.
    let quiet = pass(&mut e, false).await.unwrap();
    assert_eq!(quiet.full_check, None);
    // At the start of a run there is always one.
    let start = pass(&mut e, true).await.unwrap();
    assert_eq!(start.full_check, Some(FullReason::Start));
    assert_eq!(full_listings(&e.state), 2);
    // Counts differ: mail left All Mail.
    e.state.lock().unwrap().trash_message(SENT);
    let differ = pass(&mut e, false).await.unwrap();
    assert_eq!(differ.full_check, Some(FullReason::CountsDiffer));
    assert_eq!(full_listings(&e.state), 3);
    // Not yet 6 hours after the last check.
    e.clock.advance(FULL_CHECK_EVERY_SECS - 1);
    assert_eq!(pass(&mut e, false).await.unwrap().full_check, None);
    assert_eq!(full_listings(&e.state), 3);
    // 6 hours.
    e.clock.advance(1);
    let late = pass(&mut e, false).await.unwrap();
    assert_eq!(late.full_check, Some(FullReason::SixHours));
    assert_eq!(full_listings(&e.state), 4);
    // And the timer starts again from that check.
    assert_eq!(pass(&mut e, false).await.unwrap().full_check, None);
}

#[tokio::test]
async fn incremental_a_short_list_marks_nothing() {
    let mut e = baselined("short").await;
    {
        let mut st = e.state.lock().unwrap();
        st.trash_message(INBOX_3);
        st.phantom_exists = 2; // Gmail says 5 but lists 3
    }
    let lists = full_listings(&e.state);
    let done = pass(&mut e, false).await.unwrap();
    assert!(done.removals_skipped);
    assert_eq!(done.marked_removed, 0);
    assert_eq!(full_listings(&e.state), lists + 3, "tried three times");
    assert_eq!(e.store.active_message_count(e.account).unwrap(), 4);
    assert_eq!(stored(&e, INBOX_3).removed_at, None);
    // The listing is whole again: now it is applied.
    e.state.lock().unwrap().phantom_exists = 0;
    let done = pass(&mut e, false).await.unwrap();
    assert_eq!((done.removals_skipped, done.marked_removed), (false, 1));
}

#[tokio::test]
async fn incremental_syncing_never_marks_mail_as_read() {
    let mut e = baselined("noread").await;
    let ids = e.state.lock().unwrap().arrive(3);
    {
        let mut st = e.state.lock().unwrap();
        st.set_flags(INBOX_2, &[]);
        st.trash_message(SENT);
    }
    pass(&mut e, false).await.unwrap();
    e.state.lock().unwrap().untrash(SENT);
    pass(&mut e, false).await.unwrap();
    pass(&mut e, true).await.unwrap();
    let st = e.state.lock().unwrap();
    assert_eq!(
        st.non_peek_fetches, 0,
        "every body was asked for with BODY.PEEK"
    );
    assert!(st.stores.is_empty(), "sync sent no STORE");
    for id in &ids {
        assert!(
            !st.message(*id).flags.contains(&"\\Seen"),
            "still unread on the server"
        );
    }
    drop(st);
    for id in ids {
        assert_eq!(stored(&e, id).flags & flag::SEEN, 0);
    }
}

#[tokio::test]
async fn incremental_a_changed_uidvalidity_stops_the_pass() {
    let mut e = baselined("validity").await;
    let before = e.store.account_message_count(e.account).unwrap();
    let options = GmailOptions {
        uid_validity: 2,
        ..GmailOptions::default()
    };
    e.session = log_in(connect_again(&e.state, options), &e.counter).await;
    e.state.lock().unwrap().trash_message(SENT);
    assert_eq!(
        pass(&mut e, true).await.unwrap_err(),
        SyncError::MailboxReset
    );
    assert_eq!(e.store.account_message_count(e.account).unwrap(), before);
    assert_eq!(
        e.store.active_message_count(e.account).unwrap(),
        before,
        "nothing marked"
    );
}

#[tokio::test]
async fn incremental_needs_the_first_download_to_be_complete() {
    let mut e = bare("unfinished", GmailOptions::default()).await;
    assert_eq!(
        pass(&mut e, true).await.unwrap_err(),
        SyncError::FirstDownloadUnfinished
    );
    e.store.start_run(e.account, 1, 4, 0).unwrap(); // started, not finished
    assert_eq!(
        pass(&mut e, true).await.unwrap_err(),
        SyncError::FirstDownloadUnfinished
    );
    assert_eq!(number(&e), None);
}
