//! Login against the fake server. Names start with `login` so that
//! `cargo test login` runs them all.

mod fake_imap;

use std::fs;

use fake_imap::{Behaviour, start};
use log::LevelFilter;
use terminal_gmail::imap::ImapError;
use terminal_gmail::imap::connect::{login, logout};
use terminal_gmail::logging;
use terminal_gmail::secrets::AppPassword;

const ADDRESS: &str = "someone@example.test";
// A distinctive value, so a leak is easy to find.
const SECRET: &str = "zqxjvkwpmbtnrhgf";

fn password() -> AppPassword {
    AppPassword::from_typed(SECRET).unwrap()
}

#[tokio::test]
async fn login_success() {
    let fake = start(Behaviour::Accept);
    let mut session = login(fake.stream, ADDRESS, &password()).await.unwrap();
    logout(&mut session).await;
    drop(session);
    let seen = fake.seen.await.unwrap().unwrap();
    assert_eq!(seen, (ADDRESS.to_string(), SECRET.to_string()));
}

#[tokio::test]
async fn login_spaces_typed_by_the_user_are_not_sent() {
    let fake = start(Behaviour::Accept);
    let typed = AppPassword::from_typed("zqxj vkwp mbtn rhgf").unwrap();
    let mut session = login(fake.stream, ADDRESS, &typed).await.unwrap();
    logout(&mut session).await;
    drop(session);
    assert_eq!(fake.seen.await.unwrap().unwrap().1, SECRET);
}

#[tokio::test]
async fn login_quotes_in_the_password_arrive_unchanged() {
    let fake = start(Behaviour::Accept);
    let odd = AppPassword::from_typed(r#"ab"cd\ef"#).unwrap();
    let mut session = login(fake.stream, ADDRESS, &odd).await.unwrap();
    logout(&mut session).await;
    drop(session);
    assert_eq!(fake.seen.await.unwrap().unwrap().1, r#"ab"cd\ef"#);
}

#[tokio::test]
async fn login_wrong_password() {
    let fake = start(Behaviour::RejectPassword);
    let error = login(fake.stream, ADDRESS, &password()).await.err();
    assert_eq!(error, Some(ImapError::WrongPassword));
}

#[tokio::test]
async fn login_imap_blocked() {
    let fake = start(Behaviour::RejectBlocked);
    let error = login(fake.stream, ADDRESS, &password()).await.err();
    assert_eq!(error, Some(ImapError::ImapBlocked));
}

#[tokio::test]
async fn login_dropped_connection() {
    let fake = start(Behaviour::DropOnLogin);
    let error = login(fake.stream, ADDRESS, &password()).await.err();
    assert_eq!(error, Some(ImapError::ConnectionDropped));
}

/// Logs at the highest level, runs a good and a bad login, and checks that the
/// password is nowhere: not in the log file, not in any error text.
#[tokio::test]
async fn login_password_never_appears_in_logs_or_errors() {
    let dir = std::env::temp_dir().join(format!("tg-leak-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    logging::init_with_level(&dir, LevelFilter::Trace).unwrap();

    let ok = start(Behaviour::Accept);
    let mut session = login(ok.stream, ADDRESS, &password()).await.unwrap();
    logout(&mut session).await;
    drop(session);

    let mut shown = String::new();
    for behaviour in [
        Behaviour::RejectPassword,
        Behaviour::RejectBlocked,
        Behaviour::DropOnLogin,
    ] {
        let error = login(start(behaviour).stream, ADDRESS, &password())
            .await
            .err()
            .unwrap();
        shown.push_str(&format!("{error} {error:?}"));
    }
    shown.push_str(&format!("{:?}", password()));
    log::logger().flush();

    let log = fs::read_to_string(logging::log_path(&dir)).unwrap();
    assert!(!log.is_empty(), "the log should have the login outcomes");
    for needle in [SECRET, ADDRESS] {
        assert!(!log.contains(needle), "the log leaked a secret");
        assert!(!shown.contains(needle), "an error text leaked a secret");
    }
    fs::remove_dir_all(dir).unwrap();
}
