//! Conversation IDs (X-GM-THRID) against the Gmail-like fake. Names contain
//! `thread_id` so that `cargo test thread_id` runs them all. No real mailbox
//! is used. The fake follows the shape a real Gmail run showed (step 5): the
//! first message of a thread has a thread ID equal to its own message ID, and
//! a reply shares the thread ID of the message it answers.

mod fake_imap;

use std::sync::{Arc, Mutex};

use async_imap::Session;
use fake_imap::{GmailFake, GmailOptions, GmailState, start_gmail};
use futures_util::StreamExt;
use terminal_gmail::diagnose::{MAX_THREAD_MESSAGES, read_only, thread_counts};
use terminal_gmail::imap::connect::login;
use terminal_gmail::secrets::AppPassword;
use tokio::io::DuplexStream;

const ADDRESS: &str = "someone@example.test";
const SECRET: &str = "zqxjvkwpmbtnrhgf";

async fn connect(fake: GmailFake) -> (Session<DuplexStream>, Arc<Mutex<GmailState>>) {
    let password = AppPassword::from_typed(SECRET).unwrap();
    let session = login(fake.stream, ADDRESS, &password).await.unwrap();
    (session, fake.state)
}

/// (UID, message ID, thread ID) of every message the fetch returned.
async fn fetch_ids(
    session: &mut Session<DuplexStream>,
    items: &str,
) -> Vec<(u32, Option<u64>, Option<u64>)> {
    session.examine("[Gmail]/All Mail").await.unwrap();
    let mut stream = session.uid_fetch("1:*", items).await.unwrap();
    let mut rows = Vec::new();
    while let Some(item) = stream.next().await {
        let fetch = item.unwrap();
        rows.push((
            fetch.uid.unwrap(),
            fetch.gmail_msg_id().copied(),
            fetch.gmail_thr_id().copied(),
        ));
    }
    rows
}

#[tokio::test]
async fn thread_id_is_read_from_fetch() {
    let (mut session, state) = connect(start_gmail(GmailOptions::default())).await;
    let rows = fetch_ids(&mut session, "(X-GM-MSGID X-GM-THRID)").await;
    assert_eq!(rows.len(), 4);
    let state = state.lock().unwrap();
    for (_, msg_id, thr_id) in rows {
        let message = state.message(msg_id.unwrap());
        assert_eq!(thr_id, Some(message.thread_id));
    }
}

#[tokio::test]
async fn thread_id_default_shape_matches_the_real_run() {
    // Real run: 4 messages, 4 with a thread ID, 3 threads, 3 where the thread
    // ID equals the message ID. A reply shares its original's thread ID.
    let (mut session, _) = connect(start_gmail(GmailOptions::default())).await;
    let report = read_only(&mut session).await.unwrap();
    let threads = thread_counts(&mut session, &report).await.unwrap();
    assert_eq!(threads.messages_read, 4);
    assert_eq!(threads.with_thread_id, 4);
    assert_eq!(threads.distinct_threads, 3);
    assert_eq!(threads.same_as_message_id, 3);
    assert_eq!(threads.too_big_for_database, 0);
    let rows = fetch_ids(&mut session, "(X-GM-MSGID X-GM-THRID)").await;
    let reply = rows.iter().find(|r| r.1 == Some(1_000_012)).unwrap();
    assert_eq!(
        reply.2,
        Some(1_000_011),
        "the reply shares its original's thread"
    );
}

#[tokio::test]
async fn thread_id_shared_by_messages_in_one_thread() {
    let (mut session, state) = connect(start_gmail(GmailOptions::default())).await;
    {
        let mut st = state.lock().unwrap();
        let shared = st.messages[0].thread_id;
        st.messages[1].thread_id = shared;
    }
    let rows = fetch_ids(&mut session, "(X-GM-MSGID X-GM-THRID)").await;
    let ids: Vec<u64> = rows.iter().map(|r| r.2.unwrap()).collect();
    assert_eq!(ids[0], ids[1]);
    assert_ne!(ids[1], ids[2]);
    assert_ne!(ids[2], ids[3]);
}

#[tokio::test]
async fn thread_id_absent_when_not_requested() {
    let (mut session, _) = connect(start_gmail(GmailOptions::default())).await;
    let rows = fetch_ids(&mut session, "(X-GM-MSGID)").await;
    assert_eq!(rows.len(), 4);
    assert!(rows.iter().all(|r| r.1.is_some() && r.2.is_none()));
}

#[tokio::test]
async fn thread_id_fetch_does_not_mark_read() {
    let (mut session, state) = connect(start_gmail(GmailOptions::default())).await;
    let report = read_only(&mut session).await.unwrap();
    thread_counts(&mut session, &report).await.unwrap();
    let commands = state.lock().unwrap().commands.join("\n").to_uppercase();
    assert!(commands.contains("UID FETCH 1:* (X-GM-MSGID X-GM-THRID)"));
    for word in ["BODY", "RFC822", "STORE", "SELECT", "FLAGS"] {
        // EXAMINE is read-only; SELECT would not be. FLAGS covers STORE data.
        assert!(!commands.contains(word), "thread check sent {word}");
    }
    assert!(commands.contains("EXAMINE"));
}

#[tokio::test]
async fn thread_id_diagnose_counts_threads() {
    let (mut session, state) = connect(start_gmail(GmailOptions::default())).await;
    {
        let mut st = state.lock().unwrap();
        let shared = st.messages[0].thread_id;
        st.messages[1].thread_id = shared;
    }
    let report = read_only(&mut session).await.unwrap();
    let threads = thread_counts(&mut session, &report).await.unwrap();
    assert_eq!(threads.messages_read, 4);
    assert_eq!(threads.with_thread_id, 4);
    // Messages 10 and 11 now share a thread; 12 still answers 11's old thread.
    assert_eq!(threads.distinct_threads, 3);
    assert_eq!(threads.same_as_message_id, 2);
    assert_eq!(threads.too_big_for_database, 0);
    let text = threads.render();
    assert!(text.contains("distinct threads: 3"));
    // Counts only: no ID number may appear in the output.
    assert!(!text.contains("1000"));
}

#[tokio::test]
async fn thread_id_diagnose_counts_ids_too_big_for_the_database() {
    let (mut session, state) = connect(start_gmail(GmailOptions::default())).await;
    state.lock().unwrap().messages[0].thread_id = u64::MAX;
    let report = read_only(&mut session).await.unwrap();
    let threads = thread_counts(&mut session, &report).await.unwrap();
    assert_eq!(threads.too_big_for_database, 1);
}

#[tokio::test]
async fn thread_id_diagnose_skips_a_big_mailbox() {
    let options = GmailOptions {
        extra_all_mail: MAX_THREAD_MESSAGES,
        ..GmailOptions::default()
    };
    let (mut session, state) = connect(start_gmail(options)).await;
    let report = read_only(&mut session).await.unwrap();
    let threads = thread_counts(&mut session, &report).await.unwrap();
    assert!(threads.skipped_messages.is_some());
    assert_eq!(threads.messages_read, 0);
    let commands = state.lock().unwrap().commands.join("\n").to_uppercase();
    assert!(!commands.contains("FETCH"), "a big mailbox was read");
}

#[test]
fn thread_id_converts_to_the_database_integer() {
    // The store's column is a signed 64-bit integer (`put_message` takes an
    // i64); Gmail's IDs are unsigned. A real-looking ID (the size of the one
    // in imap-proto's own tests) must convert without loss, and one that is
    // too big must be refused, not wrapped.
    let thread: u64 = 1_278_455_344_230_334_865;
    let column = i64::try_from(thread).unwrap();
    assert_eq!(u64::try_from(column).unwrap(), thread);
    assert!(i64::try_from(u64::MAX).is_err());
}
