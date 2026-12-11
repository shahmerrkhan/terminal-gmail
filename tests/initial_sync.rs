//! The first download against the Gmail-like fake. Names contain
//! `initial_sync` so that `cargo test initial_sync` runs them all. No real
//! mailbox is used. What the fake sends for BODYSTRUCTURE, `BODY.PEEK`
//! sections, FLAGS and INTERNALDATE follows RFC 3501 and is NOT yet checked
//! against real Gmail (see the note in tests/fake_imap/mod.rs).

mod fake_imap;

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_imap::Session;
use fake_imap::{FakePart, GmailFake, GmailOptions, GmailState, start_gmail};
use terminal_gmail::imap::connect::login;
use terminal_gmail::secrets::{AppPassword, key_from_passphrase};
use terminal_gmail::store::Store;
use terminal_gmail::store::messages::{body_state, flag};
use terminal_gmail::sync::{
    FIRST_BATCH, LATER_BATCH, MAX_AUTO_MESSAGES, Progress, Summary, SyncError, initial_sync,
};
use tokio::io::DuplexStream;

const ADDRESS: &str = "someone@example.test";
const SECRET: &str = "zqxjvkwpmbtnrhgf";

struct Setup {
    session: Session<DuplexStream>,
    state: Arc<Mutex<GmailState>>,
    store: Store,
    account: i64,
    dir: PathBuf,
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
    let (session, state) = connect(start_gmail(options)).await;
    if extra > 0 {
        state.lock().unwrap().add_simple(extra);
    }
    Setup {
        session,
        state,
        store,
        account,
        dir,
    }
}

fn open_store(dir: &std::path::Path) -> Store {
    Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap()
}

async fn connect(fake: GmailFake) -> (Session<DuplexStream>, Arc<Mutex<GmailState>>) {
    let password = AppPassword::from_typed(SECRET).unwrap();
    let session = login(fake.stream, ADDRESS, &password).await.unwrap();
    (session, fake.state)
}

async fn run(s: &mut Setup) -> (Result<Summary, SyncError>, Vec<Progress>) {
    let mut seen = Vec::new();
    let result = initial_sync(&mut s.session, &s.store, s.account, &mut |p| seen.push(p)).await;
    (result, seen)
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
    let (mut session, state) = connect(start_gmail(options)).await;
    state.lock().unwrap().add_simple(120);
    let first = initial_sync(&mut session, &store, account, &mut |_| {}).await;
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
    let (mut session, state) = connect(start_gmail(GmailOptions::default())).await;
    state.lock().unwrap().add_simple(120);
    let summary = initial_sync(&mut session, &store, account, &mut |_| {})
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
    let (mut session, state) = connect(start_gmail(GmailOptions::default())).await;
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
async fn initial_sync_a_server_that_answers_nothing_stops_with_progress_kept() {
    // Everything after the first batch is refused, as a download limit would.
    // 124 messages (UIDs 10..133): the first batch is the newest 50, UIDs 84
    // and up. Every UID below 84 is refused.
    let options = GmailOptions {
        fail_uids: (10..84).collect(),
        ..GmailOptions::default()
    };
    let mut s = setup("limit", options, 120).await;
    let (result, _) = run(&mut s).await;
    assert_eq!(result.unwrap_err(), SyncError::ServerStopped);
    assert_eq!(
        s.store.account_message_count(s.account).unwrap(),
        FIRST_BATCH as u32
    );
    assert!(!s.store.sync_progress(s.account).unwrap().unwrap().complete);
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
async fn initial_sync_refuses_a_big_mailbox_and_downloads_nothing() {
    let options = GmailOptions {
        extra_all_mail: MAX_AUTO_MESSAGES,
        ..GmailOptions::default()
    };
    let mut s = setup("big", options, 0).await;
    let (result, progress) = run(&mut s).await;
    assert_eq!(
        result.unwrap_err(),
        SyncError::TooManyMessages {
            count: MAX_AUTO_MESSAGES + 4
        }
    );
    assert!(progress.is_empty());
    assert_eq!(s.store.account_message_count(s.account).unwrap(), 0);
    let commands = s
        .state
        .lock()
        .unwrap()
        .commands
        .join("\n")
        .to_ascii_uppercase();
    assert!(!commands.contains("FETCH"), "a big mailbox was read");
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
    let (mut session, _) = connect(fake).await;
    let summary = initial_sync(&mut session, &store, account, &mut |_| {})
        .await
        .unwrap();
    assert_eq!(summary.listed, 0);
    assert!(summary.complete());
    assert!(store.sync_progress(account).unwrap().unwrap().complete);
    fs::remove_dir_all(dir).unwrap();
}

#[test]
fn initial_sync_batch_sizes_are_what_the_plan_says() {
    assert_eq!(FIRST_BATCH, 50);
    assert_eq!(LATER_BATCH, 200);
    assert_eq!(MAX_AUTO_MESSAGES, 2000);
}
