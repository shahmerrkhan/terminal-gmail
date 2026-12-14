//! IDLE, renewal and reconnect (step 8b) against the Gmail-like fake. Names
//! contain `incremental_idle`, so `cargo test incremental` runs them with the
//! step 8a tests. No real mailbox is used. The pushed lines (`EXISTS`,
//! `EXPUNGE`, `FETCH (UID FLAGS MODSEQ)`) follow the shapes seen in the step 8-0
//! real run; the words of the IDLE continuation and its OK are a guess.

mod fake_imap;

use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_imap::Session;
use fake_imap::{GmailOptions, GmailState, connect_again, start_gmail, wait_for};
use terminal_gmail::imap::ImapError;
use terminal_gmail::imap::connect::{ByteCounter, Counted, login};
use terminal_gmail::secrets::{AppPassword, key_from_passphrase};
use terminal_gmail::store::Store;
use terminal_gmail::store::messages::flag;
use terminal_gmail::sync::budget::{Budget, Limits, ManualClock};
use terminal_gmail::sync::{
    FullReason, IdleConfig, Pacing, PassSummary, Reconnect, SyncError, WatchError, WatchEvent, Why,
    initial_sync, run_pass, watch,
};
use tokio::io::DuplexStream;

const ADDRESS: &str = "someone@example.test";
const SECRET: &str = "zqxjvkwpmbtnrhgf";
const START: i64 = 1_800_000_000;
const INBOX_1: u64 = 1_000_010;
const INBOX_2: u64 = 1_000_011;
const INBOX_3: u64 = 1_000_012;
/// The first mail that arrives after the four of the fake (UID 14).
const NEW_1: u64 = 3_000_014;

type TestStream = Counted<DuplexStream>;
type Log = Arc<Mutex<Vec<WatchEvent>>>;

struct Env {
    session: Option<Session<TestStream>>,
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

async fn log_in(stream: DuplexStream, counter: &ByteCounter) -> Session<TestStream> {
    let password = AppPassword::from_typed(SECRET).unwrap();
    login(Counted::new(stream, counter), ADDRESS, &password)
        .await
        .unwrap()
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

/// A fake with the first download done and the baseline pass taken, so the
/// next passes are normal ones.
async fn baselined(name: &str) -> Env {
    let dir = std::env::temp_dir().join(format!("tg-idle-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap();
    let account = store.ensure_account(ADDRESS).unwrap();
    let fake = start_gmail(GmailOptions::default());
    let counter = ByteCounter::new();
    let session = log_in(fake.stream, &counter).await;
    let mut e = Env {
        session: Some(session),
        state: fake.state,
        store,
        account,
        dir,
        counter,
        clock: Arc::new(ManualClock::new(START)),
        limits: Limits::default(),
    };
    let mut p = pacing(&e.store, e.account, &e.limits, &e.clock, &e.counter);
    let live = e.session.as_mut().unwrap();
    initial_sync(live, &e.store, e.account, &mut p, &mut |_| {})
        .await
        .unwrap();
    let done = run_pass(live, &e.store, e.account, &mut p, true)
        .await
        .unwrap();
    assert_eq!(done.full_check, Some(FullReason::NoBaseline));
    drop(p);
    e
}

/// Short timings so tests run in a moment. The timer is long, so only a push
/// can wake a pass unless a test shortens it.
fn config() -> IdleConfig {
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

/// What the network does when the loop (re)connects.
#[derive(Clone, Default)]
struct Net {
    /// Connecting fails like a lost internet connection.
    down: Arc<AtomicBool>,
    wrong_password: Arc<AtomicBool>,
    /// The UIDVALIDITY the next connections report (0: the default, 1).
    uid_validity: Arc<AtomicU32>,
}

/// Runs `watch` and `driver` together. `Some(result)` if `watch` ended first,
/// `None` if the driver finished (the loop is then dropped, like Ctrl-C).
async fn drive(
    e: &mut Env,
    config: IdleConfig,
    net: &Net,
    log: &Log,
    driver: impl Future<Output = ()>,
) -> Option<Result<(), WatchError>> {
    let mut p = pacing(&e.store, e.account, &e.limits, &e.clock, &e.counter);
    let (state, counter, net) = (e.state.clone(), e.counter.clone(), net.clone());
    let connect = move || {
        let (state, counter, net) = (state.clone(), counter.clone(), net.clone());
        async move {
            if net.wrong_password.load(Ordering::SeqCst) {
                return Err(ImapError::WrongPassword);
            }
            if net.down.load(Ordering::SeqCst) {
                return Err(ImapError::NoInternet);
            }
            let mut options = GmailOptions::default();
            let validity = net.uid_validity.load(Ordering::SeqCst);
            if validity != 0 {
                options.uid_validity = validity;
            }
            Ok(log_in(connect_again(&state, options), &counter).await)
        }
    };
    let events = log.clone();
    let looping = watch(
        &mut e.session,
        &e.store,
        e.account,
        &mut p,
        &config,
        connect,
        move |event| events.lock().unwrap().push(event),
    );
    let guarded = async {
        tokio::time::timeout(Duration::from_secs(20), driver)
            .await
            .expect("the test driver timed out");
    };
    tokio::select! {
        result = looping => Some(result),
        () = guarded => None,
    }
}

fn new_log() -> Log {
    Arc::new(Mutex::new(Vec::new()))
}

/// Waits until `check` is true of the events seen so far.
async fn wait_log(log: &Log, what: &str, check: impl Fn(&[WatchEvent]) -> bool) {
    let end = std::time::Instant::now() + Duration::from_secs(10);
    while !check(&log.lock().unwrap()) {
        assert!(
            std::time::Instant::now() < end,
            "timed out waiting for: {what}"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn passes(events: &[WatchEvent]) -> Vec<(Why, PassSummary)> {
    events
        .iter()
        .filter_map(|e| match e {
            WatchEvent::Pass { why, summary } => Some((*why, *summary)),
            _ => None,
        })
        .collect()
}

fn count_why(events: &[WatchEvent], why: Why) -> usize {
    passes(events).iter().filter(|(w, _)| *w == why).count()
}

fn first_pass(log: &Log, why: Why) -> PassSummary {
    passes(&log.lock().unwrap())
        .into_iter()
        .find(|(w, _)| *w == why)
        .unwrap_or_else(|| panic!("no pass for {why:?}"))
        .1
}

fn count_events(events: &[WatchEvent], test: impl Fn(&WatchEvent) -> bool) -> usize {
    events.iter().filter(|e| test(e)).count()
}

fn bodies_fetched(state: &Arc<Mutex<GmailState>>) -> usize {
    state.lock().unwrap().sections_fetched.len()
}

fn full_listings(state: &Arc<Mutex<GmailState>>) -> usize {
    state
        .lock()
        .unwrap()
        .commands
        .iter()
        .map(|c| c.to_ascii_uppercase())
        .filter(|c| {
            c.starts_with("UID FETCH 1:*")
                && c.contains("X-GM-LABELS")
                && !c.contains("CHANGEDSINCE")
        })
        .count()
}

fn idle_commands(state: &Arc<Mutex<GmailState>>) -> usize {
    state
        .lock()
        .unwrap()
        .commands
        .iter()
        .filter(|c| c.as_str() == "IDLE")
        .count()
}

fn stored(e: &Env, id: u64) -> terminal_gmail::store::messages::StoredMessage {
    e.store.stored_message(e.account, id).unwrap().unwrap()
}

async fn idling(state: &Arc<Mutex<GmailState>>) {
    wait_for(state, 10, "the connection to be idling", |s| s.idling >= 1).await;
}

#[tokio::test]
async fn incremental_idle_pushed_new_mail_wakes_a_pass_at_once() {
    let mut e = baselined("push-mail").await;
    let (state, log) = (e.state.clone(), new_log());
    let before = full_listings(&state);
    let driver = {
        let (state, log) = (state.clone(), log.clone());
        async move {
            idling(&state).await;
            state.lock().unwrap().push_new_mail(1);
            wait_log(&log, "a pass woken by the push", |l| {
                count_why(l, Why::Push) >= 1
            })
            .await;
        }
    };
    assert!(
        drive(&mut e, config(), &Net::default(), &log, driver)
            .await
            .is_none()
    );
    let events = log.lock().unwrap().clone();
    assert_eq!(count_why(&events, Why::Start), 1);
    assert_eq!(
        count_why(&events, Why::Timer),
        0,
        "the 60 s timer did not run"
    );
    let pass = first_pass(&log, Why::Push);
    assert_eq!((pass.new_found, pass.saved), (1, 1));
    assert_eq!(pass.full_check, None, "an arrival alone needs no full list");
    assert!(stored(&e, NEW_1).body_text.starts_with("Body of"));
    assert_eq!(stored(&e, NEW_1).flags & flag::SEEN, 0, "still unread");
    assert_eq!(
        full_listings(&state),
        before + 1,
        "only the start pass listed"
    );
    assert_eq!(state.lock().unwrap().non_peek_fetches, 0);
}

/// The 60 s timer and the 60 s renewal are far off, so only the line that
/// arrived while the loop was busy can start the second pushed pass. The
/// first pass of a run lists everything, so the mail arrives during a later,
/// ordinary one.
#[tokio::test]
async fn incremental_idle_mail_pushed_during_a_check_starts_another() {
    let mut e = baselined("during-check").await;
    let (state, log) = (e.state.clone(), new_log());
    let driver = {
        let (state, log) = (state.clone(), log.clone());
        async move {
            idling(&state).await;
            {
                let mut st = state.lock().unwrap();
                st.mail_during_check = 1;
                st.push_flag_change(INBOX_2, &["\\Seen"]);
            }
            wait_log(&log, "a pass for the mail that arrived mid-check", |l| {
                count_why(l, Why::Push) >= 2
            })
            .await;
        }
    };
    assert!(
        drive(&mut e, config(), &Net::default(), &log, driver)
            .await
            .is_none()
    );
    let events = log.lock().unwrap().clone();
    let pushed: Vec<PassSummary> = passes(&events)
        .into_iter()
        .filter_map(|(why, pass)| (why == Why::Push).then_some(pass))
        .collect();
    assert_eq!((pushed[0].saved, pushed[1].saved), (0, 1));
    assert_eq!(count_why(&events, Why::Timer), 0);
}

#[tokio::test]
async fn incremental_idle_mail_pushed_while_idle_starts_starts_a_check() {
    let mut e = baselined("idle-start").await;
    let (state, log) = (e.state.clone(), new_log());
    state.lock().unwrap().mail_at_idle_start = 1;
    let driver = {
        let log = log.clone();
        async move {
            wait_log(&log, "a pass for the mail that arrived at IDLE", |l| {
                count_why(l, Why::Push) >= 1
            })
            .await;
        }
    };
    assert!(
        drive(&mut e, config(), &Net::default(), &log, driver)
            .await
            .is_none()
    );
    assert_eq!(first_pass(&log, Why::Push).saved, 1);
    assert_eq!(count_why(&log.lock().unwrap(), Why::Timer), 0);
}

#[tokio::test]
async fn incremental_idle_a_flag_change_pushed_during_a_check_starts_another() {
    let mut e = baselined("flag-during-check").await;
    let (state, log) = (e.state.clone(), new_log());
    let driver = {
        let (state, log) = (state.clone(), log.clone());
        async move {
            idling(&state).await;
            {
                let mut st = state.lock().unwrap();
                st.flags_during_check = Some((INBOX_1, vec!["\\Flagged"]));
                st.push_flag_change(INBOX_2, &["\\Seen"]);
            }
            wait_log(&log, "a pass for the flag changed mid-check", |l| {
                count_why(l, Why::Push) >= 2
            })
            .await;
        }
    };
    assert!(
        drive(&mut e, config(), &Net::default(), &log, driver)
            .await
            .is_none()
    );
    assert_ne!(stored(&e, INBOX_1).flags & flag::FLAGGED, 0);
}

#[tokio::test]
async fn incremental_idle_a_noisy_server_cannot_keep_the_loop_busy() {
    let mut e = baselined("noisy").await;
    let (state, log) = (e.state.clone(), new_log());
    state.lock().unwrap().exists_on_every_check = true;
    let driver = {
        let log = log.clone();
        async move {
            wait_log(&log, "a few catch-up passes", |l| {
                count_why(l, Why::Push) >= 3
            })
            .await;
            // Long enough for many more, if nothing stopped them.
            tokio::time::sleep(Duration::from_millis(600)).await;
        }
    };
    assert!(
        drive(&mut e, config(), &Net::default(), &log, driver)
            .await
            .is_none()
    );
    let pushes = count_why(&log.lock().unwrap(), Why::Push);
    assert!(pushes <= 4, "{pushes} passes");
}

#[tokio::test]
async fn incremental_idle_a_pushed_flag_change_is_written() {
    let mut e = baselined("push-flag").await;
    let (state, log) = (e.state.clone(), new_log());
    let driver = {
        let (state, log) = (state.clone(), log.clone());
        async move {
            idling(&state).await;
            state
                .lock()
                .unwrap()
                .push_flag_change(INBOX_1, &["\\Seen", "\\Flagged"]);
            wait_log(&log, "a pass woken by the push", |l| {
                count_why(l, Why::Push) >= 1
            })
            .await;
        }
    };
    let bodies = bodies_fetched(&state);
    assert!(
        drive(&mut e, config(), &Net::default(), &log, driver)
            .await
            .is_none()
    );
    let pass = first_pass(&log, Why::Push);
    assert_eq!((pass.updated, pass.new_found), (1, 0));
    assert_eq!(stored(&e, INBOX_1).flags, flag::SEEN | flag::FLAGGED);
    assert_eq!(bodies_fetched(&state), bodies, "no body for a flag change");
}

#[tokio::test]
async fn incremental_idle_a_burst_of_pushes_gives_one_pass() {
    let mut e = baselined("burst").await;
    let (state, log) = (e.state.clone(), new_log());
    let driver = {
        let (state, log) = (state.clone(), log.clone());
        async move {
            idling(&state).await;
            {
                // All written together, like the bursts seen in the 8-0 run.
                let mut st = state.lock().unwrap();
                st.push_new_mail(1);
                st.push_flag_change(INBOX_2, &["\\Seen"]);
                st.push_flag_change(INBOX_3, &["\\Flagged"]);
            }
            wait_log(&log, "a pass woken by the push", |l| {
                count_why(l, Why::Push) >= 1
            })
            .await;
            // Room for a second pass, if there were going to be one.
            tokio::time::sleep(Duration::from_millis(400)).await;
        }
    };
    assert!(
        drive(&mut e, config(), &Net::default(), &log, driver)
            .await
            .is_none()
    );
    let events = log.lock().unwrap().clone();
    assert_eq!(count_why(&events, Why::Push), 1);
    let pass = first_pass(&log, Why::Push);
    assert_eq!((pass.saved, pass.updated), (1, 2));
}

#[tokio::test]
async fn incremental_idle_a_pushed_expunge_runs_the_full_check_and_untrash_revives() {
    let mut e = baselined("expunge").await;
    let (state, log) = (e.state.clone(), new_log());
    let lists_before = full_listings(&state);
    let driver = {
        let (state, log) = (state.clone(), log.clone());
        async move {
            idling(&state).await;
            state.lock().unwrap().push_trash(INBOX_3);
            wait_log(&log, "a pass woken by the EXPUNGE", |l| {
                count_why(l, Why::Expunge) >= 1
            })
            .await;
            idling(&state).await;
            state.lock().unwrap().push_untrash(INBOX_3);
            wait_log(&log, "a pass woken by the return", |l| {
                count_why(l, Why::Push) >= 1
            })
            .await;
        }
    };
    let bodies = bodies_fetched(&state);
    assert!(
        drive(&mut e, config(), &Net::default(), &log, driver)
            .await
            .is_none()
    );
    let gone = first_pass(&log, Why::Expunge);
    assert_eq!(gone.full_check, Some(FullReason::Expunge));
    assert_eq!(gone.marked_removed, 1);
    let back = first_pass(&log, Why::Push);
    assert_eq!((back.revived, back.new_found), (1, 0));
    assert_eq!(back.full_check, None);
    assert_eq!(stored(&e, INBOX_3).removed_at, None);
    assert!(stored(&e, INBOX_3).body_text.starts_with("Body of"));
    assert_eq!(
        bodies_fetched(&state),
        bodies,
        "no download for returning mail"
    );
    // The start pass and the expunge pass listed. The return did not.
    assert_eq!(full_listings(&state), lists_before + 2);
}

#[tokio::test]
async fn incremental_idle_renewing_idle_is_not_a_pass() {
    let mut e = baselined("renew").await;
    let (state, log) = (e.state.clone(), new_log());
    let mut cfg = config();
    cfg.renew = Duration::from_millis(100);
    let driver = {
        let state = state.clone();
        async move {
            idling(&state).await;
            tokio::time::sleep(Duration::from_millis(550)).await;
        }
    };
    assert!(
        drive(&mut e, cfg, &Net::default(), &log, driver)
            .await
            .is_none()
    );
    assert!(
        idle_commands(&state) >= 4,
        "IDLE was started again after each renewal, got {}",
        idle_commands(&state)
    );
    let events = log.lock().unwrap().clone();
    assert_eq!(passes(&events).len(), 1, "only the start pass ran");
    assert_eq!(
        state.lock().unwrap().connections,
        1,
        "one connection throughout"
    );
}

#[tokio::test]
async fn incremental_idle_the_timed_pass_runs_without_a_full_list() {
    let mut e = baselined("timer").await;
    let (state, log) = (e.state.clone(), new_log());
    let lists_before = full_listings(&state);
    let mut cfg = config();
    cfg.timer = Duration::from_millis(80);
    let driver = {
        let log = log.clone();
        async move {
            wait_log(&log, "two timed passes", |l| count_why(l, Why::Timer) >= 2).await;
        }
    };
    assert!(
        drive(&mut e, cfg, &Net::default(), &log, driver)
            .await
            .is_none()
    );
    let events = log.lock().unwrap().clone();
    for (why, summary) in passes(&events) {
        if why == Why::Timer {
            assert_eq!(summary.full_check, None);
            assert_eq!(summary.changed_rows, 0);
        }
    }
    assert_eq!(
        full_listings(&state),
        lists_before + 1,
        "only the start pass listed"
    );
}

#[tokio::test]
async fn incremental_idle_timed_pass_finds_a_change_that_was_never_pushed() {
    let mut e = baselined("unpushed").await;
    let (state, log) = (e.state.clone(), new_log());
    let mut cfg = config();
    cfg.timer = Duration::from_millis(150);
    let driver = {
        let (state, log) = (state.clone(), log.clone());
        async move {
            idling(&state).await;
            // Changed with no pushed line, as a label change may be.
            state.lock().unwrap().set_labels(INBOX_1, &["\"Receipts\""]);
            wait_log(&log, "a timed pass", |l| count_why(l, Why::Timer) >= 1).await;
        }
    };
    assert!(
        drive(&mut e, cfg, &Net::default(), &log, driver)
            .await
            .is_none()
    );
    assert_eq!(first_pass(&log, Why::Timer).updated, 1);
    assert!(stored(&e, INBOX_1).labels.contains("Receipts"));
}

#[tokio::test]
async fn incremental_idle_after_a_dropped_connection_the_full_check_marks_removed_and_downloads_new()
 {
    let mut e = baselined("dropped").await;
    let (state, log, net) = (e.state.clone(), new_log(), Net::default());
    let driver = {
        let (state, log, net) = (state.clone(), log.clone(), net.clone());
        async move {
            idling(&state).await;
            // The connection goes down, and stays unreachable for a while.
            net.down.store(true, Ordering::SeqCst);
            state.lock().unwrap().drop_connections();
            wait_log(&log, "two failed connection attempts", |l| {
                count_events(l, |e| matches!(e, WatchEvent::Retrying { .. })) >= 2
            })
            .await;
            // While it is down: one mail is removed, one arrives. Nothing is
            // pushed, because nobody is listening.
            {
                let mut st = state.lock().unwrap();
                st.trash_message(INBOX_1);
                st.arrive(1);
            }
            net.down.store(false, Ordering::SeqCst);
            wait_log(&log, "the pass after the reconnect", |l| {
                count_why(l, Why::Reconnect) >= 1
            })
            .await;
        }
    };
    assert!(drive(&mut e, config(), &net, &log, driver).await.is_none());
    let events = log.lock().unwrap().clone();
    assert!(count_events(&events, |e| *e == WatchEvent::ConnectionLost) >= 1);
    assert!(count_events(&events, |e| *e == WatchEvent::Reconnected) >= 1);
    assert_eq!(state.lock().unwrap().connections, 2);
    let pass = first_pass(&log, Why::Reconnect);
    assert_eq!(pass.full_check, Some(FullReason::Reconnect));
    assert_eq!(
        pass.marked_removed, 1,
        "the removed mail is marked right away"
    );
    assert_eq!(
        (pass.new_found, pass.saved),
        (1, 1),
        "the new mail is downloaded"
    );
    assert!(pass.number_saved);
    // The removed mail is kept, marked. The new mail is stored.
    let gone = stored(&e, INBOX_1);
    assert!(gone.removed_at.is_some());
    assert!(gone.body_text.starts_with("Body of"));
    assert!(stored(&e, NEW_1).body_text.starts_with("Body of"));
    assert_eq!(e.store.active_message_count(e.account).unwrap(), 4);
    // The new mail was fetched once, and nothing was marked read.
    let st = state.lock().unwrap();
    let mut sections: Vec<_> = st
        .sections_fetched
        .iter()
        .filter(|(uid, _)| *uid == 14)
        .collect();
    let all = sections.len();
    sections.sort();
    sections.dedup();
    assert!(all > 0);
    assert_eq!(sections.len(), all, "no section was downloaded twice");
    assert_eq!(st.non_peek_fetches, 0);
}

#[tokio::test]
async fn incremental_idle_connect_retries_back_off_then_recover() {
    let mut e = baselined("retries").await;
    let (state, log, net) = (e.state.clone(), new_log(), Net::default());
    let driver = {
        let (state, log, net) = (state.clone(), log.clone(), net.clone());
        async move {
            idling(&state).await;
            net.down.store(true, Ordering::SeqCst);
            state.lock().unwrap().drop_connections();
            wait_log(&log, "five failed attempts", |l| {
                count_events(l, |e| matches!(e, WatchEvent::Retrying { .. })) >= 5
            })
            .await;
            net.down.store(false, Ordering::SeqCst);
            wait_log(&log, "the pass after the reconnect", |l| {
                count_why(l, Why::Reconnect) >= 1
            })
            .await;
        }
    };
    assert!(drive(&mut e, config(), &net, &log, driver).await.is_none());
    let pauses: Vec<Duration> = log
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            WatchEvent::Retrying { after } => Some(*after),
            _ => None,
        })
        .collect();
    assert!(pauses.windows(2).all(|w| w[0] <= w[1]), "{pauses:?}");
    assert_eq!(pauses[0], Duration::from_millis(10));
    assert_eq!(pauses[1], Duration::from_millis(20));
    assert!(pauses.iter().all(|p| *p <= Duration::from_millis(40)));
    assert_eq!(*pauses.last().unwrap(), Duration::from_millis(40));
}

#[tokio::test]
async fn incremental_idle_a_stalled_connection_is_replaced() {
    let mut e = baselined("stall").await;
    let (state, log) = (e.state.clone(), new_log());
    let mut cfg = config();
    cfg.timer = Duration::from_millis(150);
    cfg.io_timeout = Duration::from_millis(150);
    let driver = {
        let (state, log) = (state.clone(), log.clone());
        async move {
            idling(&state).await;
            // Silent from now on: no answer to DONE, as after a long sleep.
            state.lock().unwrap().stall_connections();
            wait_log(&log, "the pass on the new connection", |l| {
                count_why(l, Why::Reconnect) >= 1
            })
            .await;
        }
    };
    assert!(
        drive(&mut e, cfg, &Net::default(), &log, driver)
            .await
            .is_none()
    );
    let events = log.lock().unwrap().clone();
    assert!(count_events(&events, |e| *e == WatchEvent::ConnectionLost) >= 1);
    assert_eq!(state.lock().unwrap().connections, 2);
    assert_eq!(
        first_pass(&log, Why::Reconnect).full_check,
        Some(FullReason::Reconnect)
    );
}

#[tokio::test]
async fn incremental_idle_a_refused_login_stops_the_loop() {
    let mut e = baselined("login").await;
    let (state, log, net) = (e.state.clone(), new_log(), Net::default());
    let driver = {
        let (state, net) = (state.clone(), net.clone());
        async move {
            idling(&state).await;
            net.wrong_password.store(true, Ordering::SeqCst);
            state.lock().unwrap().drop_connections();
            std::future::pending::<()>().await;
        }
    };
    let result = drive(&mut e, config(), &net, &log, driver).await;
    assert_eq!(
        result,
        Some(Err(WatchError::Login(ImapError::WrongPassword)))
    );
    assert_eq!(
        count_events(&log.lock().unwrap(), |e| matches!(
            e,
            WatchEvent::Retrying { .. }
        )),
        0,
        "a wrong password is not retried"
    );
}

#[tokio::test]
async fn incremental_idle_a_changed_uidvalidity_stops_the_loop() {
    let mut e = baselined("validity").await;
    let (state, log, net) = (e.state.clone(), new_log(), Net::default());
    let driver = {
        let (state, net) = (state.clone(), net.clone());
        async move {
            idling(&state).await;
            net.uid_validity.store(2, Ordering::SeqCst);
            state.lock().unwrap().drop_connections();
            std::future::pending::<()>().await;
        }
    };
    let result = drive(&mut e, config(), &net, &log, driver).await;
    assert_eq!(result, Some(Err(WatchError::Sync(SyncError::MailboxReset))));
    // Nothing was marked or changed on the way.
    assert_eq!(e.store.active_message_count(e.account).unwrap(), 4);
}
