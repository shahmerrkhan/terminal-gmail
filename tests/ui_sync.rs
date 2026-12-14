//! The sync thread of the screen (step 9) against the Gmail-like fake, and
//! the screen's second database connection. Names start with `ui_sync`. No
//! real mailbox is used.

mod fake_imap;

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_imap::Session;
use fake_imap::{GmailOptions, GmailState, connect_again, start_gmail};
use terminal_gmail::imap::ImapError;
use terminal_gmail::imap::connect::{ByteCounter, Counted, login};
use terminal_gmail::secrets::{AppPassword, key_from_passphrase};
use terminal_gmail::store::Store;
use terminal_gmail::store::labels::Category;
use terminal_gmail::sync::IdleConfig;
use terminal_gmail::sync::budget::{Limits, ManualClock};
use terminal_gmail::sync::runner::{Control, Ctx, SyncMsg, SyncStatus, run};
use tokio::io::DuplexStream;

const ADDRESS: &str = "someone@example.test";
const SECRET: &str = "zqxjvkwpmbtnrhgf";

type TestStream = Counted<DuplexStream>;

struct Net {
    down: AtomicBool,
    wrong_password: AtomicBool,
    attempts: AtomicUsize,
}

struct Env {
    store: Store,
    account: i64,
    dir: PathBuf,
    state: Arc<Mutex<GmailState>>,
    net: Arc<Net>,
    control: Control,
    rx: Receiver<SyncMsg>,
    tx: std::sync::mpsc::Sender<SyncMsg>,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn env(name: &str) -> Env {
    let dir = std::env::temp_dir().join(format!("tg-uisync-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap();
    let account = store.ensure_account(ADDRESS).unwrap();
    let (tx, rx) = channel();
    Env {
        store,
        account,
        dir,
        state: start_gmail_state(),
        net: Arc::new(Net {
            down: AtomicBool::new(false),
            wrong_password: AtomicBool::new(false),
            attempts: AtomicUsize::new(0),
        }),
        control: Control::new(),
        rx,
        tx,
    }
}

/// The fake's mailbox, without its first connection (every connection the
/// runner makes is a new one).
fn start_gmail_state() -> Arc<Mutex<GmailState>> {
    // `start_gmail` serves one connection for the stream it returns; that
    // stream is simply left unused and dropped.
    let fake = start_gmail(GmailOptions::default());
    drop(fake.stream);
    fake.state
}

fn idle_config() -> IdleConfig {
    IdleConfig {
        timer: Duration::from_secs(60),
        renew: Duration::from_secs(60),
        debounce: Duration::from_millis(40),
        max_debounce: Duration::from_millis(400),
        io_timeout: Duration::from_millis(400),
        backoff_start: Duration::from_millis(10),
        backoff_max: Duration::from_millis(40),
        sleep_gap: Duration::from_secs(60),
        categories_every: Duration::from_secs(600),
    }
}

/// Runs the sync loop while `driver` looks at what it says. When the driver
/// is done the loop is asked to quit, and must end quickly.
async fn drive<F: std::future::Future<Output = ()>>(
    e: &Env,
    backoff: Vec<Duration>,
    driver: impl FnOnce() -> F,
) {
    let counter = ByteCounter::new();
    let ctx = Ctx {
        store: &e.store,
        account_id: e.account,
        limits: Limits::default(),
        clock: Arc::new(ManualClock::new(1_800_000_000)),
        counter: counter.clone(),
        config: idle_config(),
        control: e.control.clone(),
        tx: e.tx.clone(),
        backoff,
    };
    let (state, net, counter2) = (e.state.clone(), e.net.clone(), counter);
    let connect = move || {
        let (state, net, counter) = (state.clone(), net.clone(), counter2.clone());
        async move {
            net.attempts.fetch_add(1, Ordering::SeqCst);
            if net.wrong_password.load(Ordering::SeqCst) {
                return Err(ImapError::WrongPassword);
            }
            if net.down.load(Ordering::SeqCst) {
                return Err(ImapError::NoInternet);
            }
            let stream = connect_again(&state, GmailOptions::default());
            let password = AppPassword::from_typed(SECRET).unwrap();
            let session: Session<TestStream> =
                login(Counted::new(stream, &counter), ADDRESS, &password)
                    .await
                    .unwrap();
            Ok(session)
        }
    };
    let control = e.control.clone();
    let looping = run(&ctx, connect);
    let driving = async {
        tokio::time::timeout(Duration::from_secs(20), driver())
            .await
            .expect("the test driver timed out");
        control.quit();
    };
    let started_quit = std::cell::Cell::new(None::<Instant>);
    let _ = &started_quit;
    let ((), ()) = tokio::join!(
        async {
            tokio::time::timeout(Duration::from_secs(30), looping)
                .await
                .expect("the sync loop did not end after quit");
        },
        driving
    );
}

/// Everything the loop has said so far.
fn drain(e: &Env, into: &mut Vec<SyncMsg>) {
    while let Ok(msg) = e.rx.try_recv() {
        into.push(msg);
    }
}

async fn wait_for_status(
    e: &Env,
    seen: &mut Vec<SyncMsg>,
    what: &str,
    check: impl Fn(&SyncStatus) -> bool,
) {
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        drain(e, seen);
        if seen
            .iter()
            .any(|m| matches!(m, SyncMsg::Status(s) if check(s)))
        {
            return;
        }
        assert!(
            Instant::now() < end,
            "timed out waiting for: {what}; saw {seen:?}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn statuses(seen: &[SyncMsg]) -> Vec<&SyncStatus> {
    seen.iter()
        .filter_map(|m| match m {
            SyncMsg::Status(s) => Some(s),
            _ => None,
        })
        .collect()
}

fn short_backoff() -> Vec<Duration> {
    vec![Duration::from_millis(20), Duration::from_millis(40)]
}

#[tokio::test]
async fn ui_sync_first_download_then_up_to_date_and_the_inbox_is_listed() {
    let e = env("first");
    let mut seen = Vec::new();
    drive(&e, short_backoff(), || async {
        wait_for_status(&e, &mut seen, "up to date", |s| *s == SyncStatus::UpToDate).await;
    })
    .await;
    drain(&e, &mut seen);
    let all = statuses(&seen);
    assert_eq!(all.first(), Some(&&SyncStatus::Starting));
    assert!(
        all.iter().any(|s| matches!(
            s,
            SyncStatus::Saving {
                done: 4,
                total: 4,
                ..
            }
        )),
        "{all:?}"
    );
    assert!(seen.contains(&SyncMsg::Changed));
    assert!(e.store.sync_progress(e.account).unwrap().unwrap().complete);
    // The fake's mail: three Inbox messages in two conversations; the fourth
    // message is in Sent only. This also pins the label text the fake serves.
    assert_eq!(e.store.inbox_count(e.account).unwrap(), 2);
    let rows = e.store.inbox_page(e.account, 0, 10).unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().any(|r| r.msg_count == 2));
}

#[tokio::test]
async fn ui_sync_offline_then_back_when_asked_to_retry() {
    let e = env("offline");
    e.net.down.store(true, Ordering::SeqCst);
    let mut seen = Vec::new();
    drive(&e, vec![Duration::from_secs(300)], || async {
        wait_for_status(&e, &mut seen, "offline", |s| {
            matches!(
                s,
                SyncStatus::Offline {
                    retry_in: Some(300)
                }
            )
        })
        .await;
        // The network is back; the person presses r.
        e.net.down.store(false, Ordering::SeqCst);
        e.control.retry_now();
        wait_for_status(&e, &mut seen, "up to date", |s| *s == SyncStatus::UpToDate).await;
    })
    .await;
    assert_eq!(e.store.inbox_count(e.account).unwrap(), 2);
}

#[tokio::test]
async fn ui_sync_a_wrong_password_stops_after_one_try() {
    let e = env("wrongpw");
    e.net.wrong_password.store(true, Ordering::SeqCst);
    let mut seen = Vec::new();
    drive(&e, short_backoff(), || async {
        wait_for_status(&e, &mut seen, "error", |s| {
            matches!(s, SyncStatus::Error(_))
        })
        .await;
        // Long enough for any retry loop to show itself.
        tokio::time::sleep(Duration::from_millis(400)).await;
    })
    .await;
    assert_eq!(e.net.attempts.load(Ordering::SeqCst), 1, "no retry loop");
    drain(&e, &mut seen);
    let text = statuses(&seen)
        .into_iter()
        .find_map(|s| match s {
            SyncStatus::Error(t) => Some(t.clone()),
            _ => None,
        })
        .unwrap();
    assert!(text.contains("app password"), "{text}");
}

#[tokio::test]
async fn ui_sync_a_wrong_password_can_be_tried_again_by_hand() {
    let e = env("wrongpw2");
    e.net.wrong_password.store(true, Ordering::SeqCst);
    let mut seen = Vec::new();
    drive(&e, short_backoff(), || async {
        wait_for_status(&e, &mut seen, "error", |s| {
            matches!(s, SyncStatus::Error(_))
        })
        .await;
        e.net.wrong_password.store(false, Ordering::SeqCst);
        e.control.retry_now();
        wait_for_status(&e, &mut seen, "up to date", |s| *s == SyncStatus::UpToDate).await;
    })
    .await;
    assert_eq!(e.net.attempts.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn ui_sync_a_lost_connection_is_shown_and_mended() {
    let e = env("lost");
    let mut seen = Vec::new();
    drive(&e, short_backoff(), || async {
        wait_for_status(&e, &mut seen, "up to date", |s| *s == SyncStatus::UpToDate).await;
        let before = seen.len();
        e.state.lock().unwrap().drop_connections();
        // Let the loop notice, then see it come back and idle again.
        let end = Instant::now() + Duration::from_secs(10);
        loop {
            drain(&e, &mut seen);
            let after = &seen[before..];
            let offline = after
                .iter()
                .any(|m| matches!(m, SyncMsg::Status(SyncStatus::Offline { .. })));
            let back = after
                .iter()
                .rposition(|m| matches!(m, SyncMsg::Status(SyncStatus::UpToDate)));
            let off_at = after
                .iter()
                .position(|m| matches!(m, SyncMsg::Status(SyncStatus::Offline { .. })));
            if offline && back.zip(off_at).is_some_and(|(b, o)| b > o) {
                break;
            }
            assert!(Instant::now() < end, "never offline and back: {after:?}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
}

#[tokio::test]
async fn ui_sync_new_mail_tells_the_screen_to_read_again() {
    let e = env("newmail");
    let mut seen = Vec::new();
    drive(&e, short_backoff(), || async {
        wait_for_status(&e, &mut seen, "up to date", |s| *s == SyncStatus::UpToDate).await;
        seen.clear();
        e.state.lock().unwrap().push_new_mail(1);
        let end = Instant::now() + Duration::from_secs(10);
        while !seen.contains(&SyncMsg::Changed) {
            drain(&e, &mut seen);
            assert!(Instant::now() < end, "no Changed after new mail");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert_eq!(e.store.account_message_count(e.account).unwrap(), 5);
}

#[tokio::test]
async fn ui_sync_a_move_between_tabs_alone_tells_the_screen_to_read_again() {
    let e = env("tabmove");
    let mut seen = Vec::new();
    drive(&e, short_backoff(), || async {
        wait_for_status(&e, &mut seen, "up to date", |s| *s == SyncStatus::UpToDate).await;
        drain(&e, &mut seen);
        seen.clear();
        {
            let mut st = e.state.lock().unwrap();
            st.by_uid(10).categories = vec!["social"];
            // A push that changes no flag or label of any mail.
            st.push_flag_change(1_000_010, &["\\Seen"]);
        }
        let end = Instant::now() + Duration::from_secs(10);
        while !seen.contains(&SyncMsg::Changed) {
            drain(&e, &mut seen);
            assert!(Instant::now() < end, "no Changed after a tab move");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    let tabs = e.store.tabs_with_mail(e.account).unwrap();
    assert!(tabs.iter().any(|t| t.0 == Category::Social), "{tabs:?}");
}

#[tokio::test]
async fn ui_sync_quit_ends_the_loop_even_when_the_connection_is_stalled() {
    let e = env("stalled");
    let mut seen = Vec::new();
    let began = std::cell::Cell::new(None::<Instant>);
    drive(&e, short_backoff(), || async {
        wait_for_status(&e, &mut seen, "up to date", |s| *s == SyncStatus::UpToDate).await;
        e.state.lock().unwrap().stall_connections();
        began.set(Some(Instant::now()));
    })
    .await;
    // `drive` already insists on an end within 30 seconds; the log-out has a
    // 2 second limit of its own.
    assert!(began.get().unwrap().elapsed() < Duration::from_secs(6));
}

#[tokio::test]
async fn ui_sync_the_start_is_not_blocked_by_an_unreachable_server() {
    // The screen reads the saved mail on its own connection while the sync
    // loop is still failing to connect.
    let e = env("unreachable");
    e.store
        .save_batch(
            e.account,
            &[terminal_gmail::store::messages::NewMessage {
                gm_msgid: 1,
                gm_thrid: 1,
                labels: "\\\\Inbox".into(),
                internal_date: Some(1_700_000_000),
                subject: "Saved before".into(),
                ..Default::default()
            }],
        )
        .unwrap();
    e.net.down.store(true, Ordering::SeqCst);
    let reader =
        Store::open_reader(&e.dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap();
    let mut seen = Vec::new();
    drive(&e, vec![Duration::from_secs(300)], || async {
        wait_for_status(&e, &mut seen, "offline", |s| {
            matches!(s, SyncStatus::Offline { .. })
        })
        .await;
        let rows = reader.inbox_page(e.account, 0, 10).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].subject, "Saved before");
    })
    .await;
}

#[tokio::test]
async fn ui_sync_reader_sees_the_writers_data_and_cannot_write() {
    let e = env("reader");
    let path = e.dir.join("mail.db");
    let key = key_from_passphrase("k").unwrap();
    let reader = Store::open_reader(&path, &key).unwrap();
    assert_eq!(reader.inbox_count(e.account).unwrap(), 0);
    e.store
        .save_batch(
            e.account,
            &[terminal_gmail::store::messages::NewMessage {
                gm_msgid: 7,
                gm_thrid: 7,
                labels: "\\\\Inbox".into(),
                subject: "hello".into(),
                ..Default::default()
            }],
        )
        .unwrap();
    // The reader is open the whole time and sees the new row.
    assert_eq!(reader.inbox_count(e.account).unwrap(), 1);
    // It cannot change anything.
    assert!(reader.ensure_account("other@example.test").is_err());
    assert!(reader.put_message(e.account, 9, 9, "no").is_err());
}

#[tokio::test]
async fn ui_sync_reader_refuses_a_wrong_key_and_an_unprepared_database() {
    let e = env("readerkeys");
    let path = e.dir.join("mail.db");
    assert!(Store::open_reader(&path, &key_from_passphrase("wrong").unwrap()).is_err());
    // A file that is not there is not made.
    let missing = e.dir.join("nothing.db");
    assert!(Store::open_reader(&missing, &key_from_passphrase("k").unwrap()).is_err());
    assert!(!missing.exists());
}
