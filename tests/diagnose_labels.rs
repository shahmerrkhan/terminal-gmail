//! `diagnose --labels` against the fake server.

mod fake_imap;

use async_imap::Session;
use fake_imap::{GmailOptions, GmailState, start_gmail};
use std::sync::{Arc, Mutex};
use terminal_gmail::diagnose_labels;
use terminal_gmail::imap::connect::login;
use terminal_gmail::secrets::AppPassword;
use tokio::io::DuplexStream;

async fn connect(options: GmailOptions) -> (Session<DuplexStream>, Arc<Mutex<GmailState>>) {
    let fake = start_gmail(options);
    let password = AppPassword::from_typed("zqxjvkwpmbtnrhgf").unwrap();
    let session = login(fake.stream, "someone@example.test", &password)
        .await
        .unwrap();
    (session, fake.state)
}

#[tokio::test]
async fn labels_probe_reads_only_and_prints_no_names() {
    let (mut session, state) = connect(GmailOptions {
        user_label_on_inbox: true,
        ..GmailOptions::default()
    })
    .await;
    let text = diagnose_labels::run(&mut session).await.unwrap().render();

    assert!(text.contains("User labels: 1"), "{text}");
    assert!(text.contains("Different user labels: 1"), "{text}");
    assert!(text.contains("same text as a LIST name: 1"), "{text}");
    for secret in ["Secret", "Project", "someone@", "1000"] {
        assert!(!text.contains(secret), "{secret} printed:\n{text}");
    }
    let state = state.lock().unwrap();
    assert!(state.stores.is_empty());
    assert_eq!(state.non_peek_fetches, 0);
    for command in &state.commands {
        let upper = command.to_ascii_uppercase();
        assert!(!upper.contains("SELECT "), "{command}");
        assert!(!upper.contains("STORE "), "{command}");
        assert!(!upper.contains("BODY"), "{command}");
    }
}

#[tokio::test]
async fn labels_probe_says_when_gmail_refuses_the_search() {
    let (mut session, _state) = connect(GmailOptions {
        refuse_raw_search: true,
        ..GmailOptions::default()
    })
    .await;
    let text = diagnose_labels::run(&mut session).await.unwrap().render();
    assert!(text.contains("  Inbox: REFUSED"), "{text}");
    assert!(text.contains("  Forums: REFUSED"), "{text}");
    // The rest of the check still ran.
    assert!(text.contains("Messages read: 4"), "{text}");
}

#[tokio::test]
async fn labels_probe_counts_a_label_it_cannot_read_without_printing_it() {
    let (mut session, state) = connect(GmailOptions::default()).await;
    // A label sent as an IMAP literal: the parser gives no labels and no error.
    state.lock().unwrap().messages[0].extra_labels = vec!["{6}\r\nHidden"];
    let text = diagnose_labels::run(&mut session).await.unwrap().render();
    assert!(text.contains("labels could not be read: 1"), "{text}");
    assert!(text.contains("Messages read: 3"), "{text}");
    assert!(!text.contains("Hidden"), "{text}");
}
