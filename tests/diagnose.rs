//! `diagnose` against the Gmail-like fake. Names start with `diagnose` so that
//! `cargo test diagnose` runs them all. No real mailbox is used.

mod fake_imap;

use std::fs;
use std::sync::{Arc, Mutex};

use async_imap::Session;
use fake_imap::{GmailFake, GmailOptions, GmailState, start_gmail};
use log::LevelFilter;
use terminal_gmail::diagnose::{DiagnoseError, MAX_WRITE_MESSAGES, read_only, write_test};
use terminal_gmail::imap::connect::login;
use terminal_gmail::logging;
use terminal_gmail::secrets::AppPassword;
use tokio::io::DuplexStream;

const ADDRESS: &str = "someone@example.test";
const SECRET: &str = "zqxjvkwpmbtnrhgf";

/// What the tests keep after the stream moves into the session.
struct Handle {
    state: Arc<Mutex<GmailState>>,
}

async fn connect(fake: GmailFake) -> (Session<DuplexStream>, Handle) {
    let password = AppPassword::from_typed(SECRET).unwrap();
    let session = login(fake.stream, ADDRESS, &password).await.unwrap();
    (session, Handle { state: fake.state })
}

#[tokio::test]
async fn diagnose_reports_features() {
    let (mut session, _) = connect(start_gmail(GmailOptions::default())).await;
    let report = read_only(&mut session).await.unwrap();
    for name in ["CONDSTORE", "MOVE", "UIDPLUS", "COMPRESS=DEFLATE"] {
        assert!(report.feature(name), "{name} should be reported as present");
    }
    assert!(report.render().contains("MOVE: yes"));

    let options = GmailOptions {
        features: "X-GM-EXT-1",
        ..GmailOptions::default()
    };
    let (mut session, _) = connect(start_gmail(options)).await;
    let report = read_only(&mut session).await.unwrap();
    for name in ["CONDSTORE", "MOVE", "UIDPLUS", "COMPRESS=DEFLATE"] {
        assert!(
            !report.feature(name),
            "{name} should be reported as missing"
        );
    }
    assert!(report.render().contains("MOVE: no"));
}

#[tokio::test]
async fn diagnose_finds_all_mail_by_marker() {
    let options = GmailOptions {
        all_mail_name: "[Gmail]/Tous les messages",
        ..GmailOptions::default()
    };
    let (mut session, _) = connect(start_gmail(options)).await;
    let report = read_only(&mut session).await.unwrap();
    assert_eq!(report.all_mail_name(), Some("[Gmail]/Tous les messages"));
    assert_eq!(report.folder("\\All").unwrap().messages, 4);
    assert_eq!(report.folder("INBOX").unwrap().messages, 3);
}

#[tokio::test]
async fn diagnose_counts_only_no_content() {
    let (mut session, fake) = connect(start_gmail(GmailOptions::default())).await;
    let report = read_only(&mut session).await.unwrap();
    let text = report.render();
    // The fake has a user label with a telling name: only a count may show.
    assert!(!text.contains("Secret Project"));
    assert_eq!(report.user_labels, 1);
    // No message was fetched and no body, header or envelope was asked for.
    let commands = fake
        .state
        .lock()
        .unwrap()
        .commands
        .join("\n")
        .to_uppercase();
    for word in ["FETCH", "BODY", "RFC822", "ENVELOPE", "HEADER", "SELECT"] {
        assert!(!commands.contains(word), "read-only run sent {word}");
    }
}

#[tokio::test]
async fn diagnose_write_moves_modseq_and_restores() {
    let (mut session, fake) = connect(start_gmail(GmailOptions::default())).await;
    let report = read_only(&mut session).await.unwrap();
    let written = write_test(&mut session, &report, ADDRESS, ADDRESS)
        .await
        .unwrap();
    assert_eq!(written.message_id, Some(1_000_012), "newest inbox message");
    assert!(written.message_modseq_moved());
    assert!(written.mailbox_modseq_moved());
    assert!(written.left_inbox);
    assert!(written.restored);
    assert!(written.render().contains("message=yes folder=yes"));
    let st = fake.state.lock().unwrap();
    assert!(st.message(12).in_inbox, "the label is back");
    assert!(st.message(11).in_inbox, "other messages are untouched");
    assert_eq!(st.modseq, 202, "one removal and one restore");
}

#[tokio::test]
async fn diagnose_write_reports_when_modseq_does_not_move() {
    let options = GmailOptions {
        modseq_static: true,
        ..GmailOptions::default()
    };
    let (mut session, _) = connect(start_gmail(options)).await;
    let report = read_only(&mut session).await.unwrap();
    let written = write_test(&mut session, &report, ADDRESS, ADDRESS)
        .await
        .unwrap();
    assert!(!written.message_modseq_moved());
    assert!(written.render().contains("WARNING: MODSEQ did not move"));
}

#[tokio::test]
async fn diagnose_write_restores_label_after_error() {
    let options = GmailOptions {
        fail_fetch_while_removed: true,
        ..GmailOptions::default()
    };
    let (mut session, fake) = connect(start_gmail(options)).await;
    let report = read_only(&mut session).await.unwrap();
    let error = write_test(&mut session, &report, ADDRESS, ADDRESS)
        .await
        .unwrap_err();
    // The library reports a refused FETCH as an empty answer, so either name fits.
    assert!(matches!(
        error,
        DiagnoseError::Refused | DiagnoseError::Unexpected
    ));
    assert!(
        fake.state.lock().unwrap().message(12).in_inbox,
        "the label must be put back even though a step failed"
    );
}

#[tokio::test]
async fn diagnose_write_refused_on_large_mailbox() {
    let options = GmailOptions {
        extra_all_mail: MAX_WRITE_MESSAGES,
        ..GmailOptions::default()
    };
    let (mut session, fake) = connect(start_gmail(options)).await;
    let report = read_only(&mut session).await.unwrap();
    let error = write_test(&mut session, &report, ADDRESS, ADDRESS)
        .await
        .unwrap_err();
    assert_eq!(error, DiagnoseError::TooManyMessages);
    assert_nothing_written(&fake);
}

#[tokio::test]
async fn diagnose_write_refused_without_confirmation() {
    let (mut session, fake) = connect(start_gmail(GmailOptions::default())).await;
    let report = read_only(&mut session).await.unwrap();
    for typed in ["", "other@example.test", "yes"] {
        let error = write_test(&mut session, &report, ADDRESS, typed)
            .await
            .unwrap_err();
        assert_eq!(error, DiagnoseError::NotConfirmed);
    }
    assert_nothing_written(&fake);
}

#[tokio::test]
async fn diagnose_write_stops_on_empty_inbox() {
    let options = GmailOptions {
        inbox_empty: true,
        ..GmailOptions::default()
    };
    let (mut session, fake) = connect(start_gmail(options)).await;
    let report = read_only(&mut session).await.unwrap();
    let error = write_test(&mut session, &report, ADDRESS, ADDRESS)
        .await
        .unwrap_err();
    assert_eq!(error, DiagnoseError::InboxEmpty);
    assert_nothing_written(&fake);
}

#[tokio::test]
async fn diagnose_does_not_set_seen_flag() {
    let (mut session, fake) = connect(start_gmail(GmailOptions::default())).await;
    let report = read_only(&mut session).await.unwrap();
    write_test(&mut session, &report, ADDRESS, ADDRESS)
        .await
        .unwrap();
    let commands = fake
        .state
        .lock()
        .unwrap()
        .commands
        .join("\n")
        .to_uppercase();
    for word in ["BODY", "RFC822", "\\SEEN", "FLAGS", "ENVELOPE"] {
        // `X-GM-LABELS` stores are the only writes; a flag change or body
        // fetch would show up here.
        assert!(!commands.contains(word), "diagnose sent {word}");
    }
}

/// Logs at the highest level, runs everything, and checks the password, the
/// address and the user's label name appear nowhere.
#[tokio::test]
async fn diagnose_never_leaks_password_or_address() {
    let dir = std::env::temp_dir().join(format!("tg-diag-leak-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    logging::init_with_level(&dir, LevelFilter::Trace).unwrap();

    let (mut session, _) = connect(start_gmail(GmailOptions::default())).await;
    let report = read_only(&mut session).await.unwrap();
    let written = write_test(&mut session, &report, ADDRESS, ADDRESS)
        .await
        .unwrap();
    let mut shown = format!(
        "{}{}{report:?}{written:?}",
        report.render(),
        written.render()
    );
    for error in [
        DiagnoseError::NotConfirmed,
        DiagnoseError::TooManyMessages,
        DiagnoseError::RestoreFailed {
            message_id: Some(1),
        },
    ] {
        shown.push_str(&format!("{error} {error:?}"));
    }
    log::logger().flush();

    let log = fs::read_to_string(logging::log_path(&dir)).unwrap_or_default();
    for needle in [SECRET, ADDRESS, "Secret Project"] {
        assert!(!log.contains(needle), "the log leaked a secret");
        assert!(!shown.contains(needle), "the output leaked a secret");
    }
    fs::remove_dir_all(dir).unwrap();
}

fn assert_nothing_written(fake: &Handle) {
    let commands = fake
        .state
        .lock()
        .unwrap()
        .commands
        .join("\n")
        .to_uppercase();
    assert!(!commands.contains("STORE"), "a write was sent");
    assert!(
        !commands.contains("SELECT"),
        "a folder was opened for writing"
    );
}
