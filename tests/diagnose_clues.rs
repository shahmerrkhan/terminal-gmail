//! The "newest inbox message not found" stop and its clues. This file has its
//! own test process, so it can switch the log to the highest level without
//! clashing with `tests/diagnose.rs`.

mod fake_imap;

use std::fs;

use async_imap::Session;
use fake_imap::{GmailFake, GmailOptions, start_gmail};
use log::LevelFilter;
use terminal_gmail::diagnose::{DiagnoseError, read_only, write_test};
use terminal_gmail::imap::connect::login;
use terminal_gmail::logging;
use terminal_gmail::secrets::AppPassword;
use tokio::io::DuplexStream;

const ADDRESS: &str = "someone@example.test";
const SECRET: &str = "zqxjvkwpmbtnrhgf";

async fn connect(fake: GmailFake) -> (Session<DuplexStream>, GmailFake) {
    let password = AppPassword::from_typed(SECRET).unwrap();
    let GmailFake { stream, state } = fake;
    let session = login(stream, ADDRESS, &password).await.unwrap();
    // The stream moved into the session; keep the state for the checks.
    (
        session,
        GmailFake {
            stream: tokio::io::duplex(1).0,
            state,
        },
    )
}

fn label_hidden() -> GmailOptions {
    GmailOptions {
        hide_inbox_label: true,
        user_label_on_inbox: true,
        ..GmailOptions::default()
    }
}

async fn run(options: GmailOptions) -> (DiagnoseError, GmailFake) {
    let (mut session, fake) = connect(start_gmail(options)).await;
    let report = read_only(&mut session).await.unwrap();
    let error = write_test(&mut session, &report, ADDRESS, ADDRESS)
        .await
        .unwrap_err();
    (error, fake)
}

#[tokio::test]
async fn diagnose_clues_replace_the_inbox_empty_message() {
    let (error, fake) = run(label_hidden()).await;
    assert!(
        matches!(error, DiagnoseError::InboxMessageNotFound(_)),
        "got {error:?}"
    );
    let text = error.to_string();
    assert!(!text.contains("inbox is empty"), "{text}");
    for expected in [
        "INBOX messages (STATUS): 3",
        "All Mail messages (STATUS): 4",
        "Messages with the Inbox label found: 0",
        "All Mail messages read: 4 (without any label: 0)",
        "Sent\" x1",
        "Other labels (names not shown): 3",
        "\\All x1",
        "\\HasNoChildren x",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in:\n{text}");
    }
    // Nothing was written, and no body, flag or header was asked for.
    let commands = fake
        .state
        .lock()
        .unwrap()
        .commands
        .join("\n")
        .to_uppercase();
    assert!(commands.contains("UID FETCH 1:* (X-GM-MSGID X-GM-LABELS)"));
    for word in ["STORE", "BODY", "RFC822", "\\SEEN", "FLAGS", "ENVELOPE"] {
        assert!(!commands.contains(word), "clue run sent {word}");
    }
}

#[tokio::test]
async fn diagnose_clues_show_no_label_names_and_log_stays_clean() {
    let dir = std::env::temp_dir().join(format!("tg-diag-clues-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    logging::init_with_level(&dir, LevelFilter::Trace).unwrap();

    let (error, _) = run(label_hidden()).await;
    let shown = format!("{error}\n{error:?}");
    log::logger().flush();
    let log = fs::read_to_string(logging::log_path(&dir)).unwrap_or_default();
    assert!(
        log.contains("no inbox-labelled message found"),
        "the log has the count line"
    );
    for needle in ["Secret Project", SECRET, ADDRESS] {
        assert!(!shown.contains(needle), "the output leaked {needle}");
        assert!(!log.contains(needle), "the log leaked {needle}");
    }
    fs::remove_dir_all(dir).unwrap();
}

#[tokio::test]
async fn diagnose_empty_inbox_keeps_its_own_message() {
    let (error, _) = run(GmailOptions {
        inbox_empty: true,
        ..GmailOptions::default()
    })
    .await;
    assert_eq!(error, DiagnoseError::InboxEmpty);
    assert!(error.to_string().contains("inbox is empty"));
}
