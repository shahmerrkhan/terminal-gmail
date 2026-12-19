//! Step 19: the sender (undo window, the phase rules, the Gmail check for an
//! unsure message, held and possibly-sent rows). Every test name starts with
//! `outbox_`. The servers are the fakes, the clock is moved by hand, and no
//! real mailbox, network or database is used.

mod fake_imap;
mod fake_smtp;

use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_imap::Session;
use fake_imap::{GmailOptions, GmailState, connect_again, start_gmail};
use fake_smtp::{FakeSmtp, Fault, Step};
use terminal_gmail::compose::{self, File};
use terminal_gmail::imap::ImapError;
use terminal_gmail::imap::connect::{ByteCounter, Counted, login};
use terminal_gmail::secrets::{AppPassword, key_from_passphrase};
use terminal_gmail::smtp::{Envelope, Outcome, Phase, Report, Timeouts, Word, deliver};
use terminal_gmail::store::Store;
use terminal_gmail::store::outbox::{Draft, STALE_AFTER_SECS, State, UNDO_SECS};
use terminal_gmail::sync::budget::ManualClock;
use terminal_gmail::sync::outbox::{Settings, Worker};
use terminal_gmail::sync::runner::Control;
use tokio::io::DuplexStream;

const ADDRESS: &str = "me@gmail.com";
const SECRET: &str = "zqxjvkwpmbtnrhgf";
const START: i64 = 1_796_000_000;

/// Every log line of the whole test process, so a test can look through them.
struct Capture;
static LINES: Mutex<Vec<String>> = Mutex::new(Vec::new());
static CAPTURE: Capture = Capture;

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        LINES
            .lock()
            .unwrap()
            .push(format!("{} {}", record.level(), record.args()));
    }
    fn flush(&self) {}
}

fn capture_logs() {
    let _ = log::set_logger(&CAPTURE);
    log::set_max_level(log::LevelFilter::Debug);
}

thread_local! {
    /// How long the client waits for the fake SMTP server, on this test's thread.
    static REPLY_MS: std::cell::Cell<u64> = const { std::cell::Cell::new(3000) };
}

/// The test makes the server stall: a short wait ends it.
fn stalling_server() {
    REPLY_MS.with(|c| c.set(100));
}

type TestStream = Counted<DuplexStream>;
type Connecting = Pin<Box<dyn Future<Output = Result<Session<TestStream>, ImapError>> + Send>>;
type Sending = Pin<Box<dyn Future<Output = Report>>>;
type Rigged =
    Worker<TestStream, Box<dyn Fn() -> Connecting>, Box<dyn Fn(Envelope, Vec<u8>) -> Sending>>;

struct Rig {
    dir: PathBuf,
    runtime: tokio::runtime::Runtime,
    clock: Arc<ManualClock>,
    control: Control,
    smtp: FakeSmtp,
    gmail: Arc<Mutex<GmailState>>,
    offline: Arc<AtomicBool>,
    store: Store,
    account: i64,
    worker: Rigged,
}

impl Drop for Rig {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn open_store(dir: &std::path::Path) -> Store {
    Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap()
}

fn rig(name: &str) -> Rig {
    capture_logs();
    let dir = std::env::temp_dir().join(format!("tg-outbox-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let fake = {
        let _inside = runtime.enter();
        start_gmail(GmailOptions::default())
    };
    drop(fake.stream);
    let store = open_store(&dir);
    let account = store.add_account(ADDRESS).unwrap();
    let clock = Arc::new(ManualClock::new(START));
    let control = Control::new();
    control.set_writer();
    let smtp = FakeSmtp::new(ADDRESS, SECRET);
    let offline = Arc::new(AtomicBool::new(false));
    let worker = worker_on(
        &dir,
        account,
        &clock,
        &control,
        &smtp,
        &fake.state,
        &offline,
    );
    Rig {
        dir,
        runtime,
        clock,
        control,
        smtp,
        gmail: fake.state,
        offline,
        store,
        account,
        worker,
    }
}

fn worker_on(
    dir: &std::path::Path,
    account: i64,
    clock: &Arc<ManualClock>,
    control: &Control,
    smtp: &FakeSmtp,
    gmail: &Arc<Mutex<GmailState>>,
    offline: &Arc<AtomicBool>,
) -> Rigged {
    let (state, off) = (gmail.clone(), offline.clone());
    let counter = ByteCounter::new();
    let connect: Box<dyn Fn() -> Connecting> = Box::new(move || {
        let (state, off, counter) = (state.clone(), off.clone(), counter.clone());
        Box::pin(async move {
            if off.load(Ordering::SeqCst) {
                return Err(ImapError::NoInternet);
            }
            let stream = connect_again(&state, GmailOptions::default());
            let password = AppPassword::from_typed(SECRET).unwrap();
            login(Counted::new(stream, &counter), ADDRESS, &password).await
        })
    });
    let (smtp, off) = (smtp.clone(), offline.clone());
    let send: Box<dyn Fn(Envelope, Vec<u8>) -> Sending> = Box::new(move |envelope, raw| {
        let (smtp, off) = (smtp.clone(), off.clone());
        Box::pin(async move {
            if off.load(Ordering::SeqCst) {
                // The network is down: the connection never comes up.
                return Report {
                    outcome: Outcome::RetryLater(Word::Offline),
                    phase: Phase::Connect,
                };
            }
            // Long enough for a slow machine, short only when a test makes the
            // server stall on purpose.
            let wait = Duration::from_millis(REPLY_MS.with(std::cell::Cell::get));
            let quick = Timeouts {
                connect: wait,
                reply: wait,
                body: wait,
            };
            let stream = smtp.connect();
            deliver(
                stream,
                ADDRESS,
                &AppPassword::from_typed(SECRET).unwrap(),
                &envelope,
                &raw,
                quick,
            )
            .await
        })
    });
    Worker::new(
        open_store(dir),
        account,
        clock.clone(),
        control.clone(),
        Settings {
            unsure_wait: 120,
            stale_after: STALE_AFTER_SECS,
        },
        connect,
        send,
    )
}

impl Rig {
    fn tick(&mut self) -> bool {
        self.runtime.block_on(self.worker.tick())
    }

    /// Moves the clock and runs one pass.
    fn after(&mut self, secs: i64) -> bool {
        self.clock.advance(secs);
        self.tick()
    }

    fn now(&self) -> i64 {
        self.clock.now_for_test()
    }

    /// A queued message (undo window open) to you, with a Bcc.
    fn queue(&self, body: &str) -> (i64, String) {
        let draft = Draft {
            to_list: "you@example.test".into(),
            cc_list: "cc@example.test".into(),
            bcc_list: "hidden@example.test".into(),
            subject: "Hello".into(),
            body: body.into(),
            ..Draft::blank()
        };
        let id = self
            .store
            .outbox_create(self.account, &draft, self.now())
            .unwrap();
        let message_id = compose::new_message_id(ADDRESS, [id as u8; 16]);
        let built =
            compose::build(ADDRESS, &draft, &[] as &[File], &message_id, self.now()).unwrap();
        self.store
            .outbox_queue(
                id,
                &message_id,
                &built.date_header,
                &built.raw,
                self.now(),
                UNDO_SECS,
            )
            .unwrap()
            .unwrap();
        (id, message_id)
    }

    fn state(&self, id: i64) -> State {
        self.store.outbox_state(id).unwrap().unwrap()
    }
}

#[test]
fn outbox_nothing_goes_out_inside_the_undo_window_and_then_it_is_sent_once() {
    let mut rig = rig("window");
    let (id, _) = rig.queue("hi");
    assert!(!rig.after(UNDO_SECS - 1));
    assert_eq!(rig.smtp.complete_bodies(), 0);
    assert_eq!(rig.state(id), State::Queued);
    assert!(rig.after(1));
    assert_eq!(rig.state(id), State::Sent);
    assert_eq!(rig.smtp.complete_bodies(), 1);
    // Another pass does not send it again.
    rig.after(100);
    assert_eq!(rig.smtp.complete_bodies(), 1);
    let row = rig.store.outbox_get(id).unwrap().unwrap();
    assert!(!row.has_raw, "the bytes are dropped once sent");
}

#[test]
fn outbox_bcc_is_in_the_envelope_and_never_in_the_bytes_that_were_stored_or_sent() {
    let mut rig = rig("bcc");
    let (id, _) = rig.queue("hi");
    // The stored bytes, before sending.
    let claim_bytes = rig
        .store
        .outbox_get(id)
        .unwrap()
        .map(|r| (r.has_raw, r.draft.bcc_list))
        .unwrap();
    assert_eq!(claim_bytes, (true, "hidden@example.test".to_string()));
    rig.after(UNDO_SECS);
    rig.smtp.with_seen(|s| {
        assert_eq!(
            s.rcpts,
            ["you@example.test", "cc@example.test", "hidden@example.test"]
        );
        let data = String::from_utf8_lossy(&s.bodies[0]).to_lowercase();
        assert!(!data.contains("hidden@example.test") && !data.contains("bcc"));
        assert_eq!(s.mail_from, [ADDRESS]);
    });
}

#[test]
fn outbox_undo_inside_the_window_sends_nothing_and_after_it_is_too_late() {
    let mut rig = rig("undo");
    let (id, _) = rig.queue("hi");
    rig.after(5);
    assert!(rig.store.outbox_undo(id, rig.now()).unwrap());
    rig.after(100);
    assert_eq!(rig.smtp.complete_bodies(), 0);
    assert_eq!(rig.state(id), State::Draft);
    // Queue again, let it go, then try to undo.
    let (id2, _) = rig.queue("again");
    rig.after(UNDO_SECS);
    assert_eq!(rig.state(id2), State::Sent);
    assert!(!rig.store.outbox_undo(id2, rig.now()).unwrap());
    assert_eq!(rig.smtp.complete_bodies(), 1);
}

#[test]
fn outbox_a_failure_before_the_body_is_retried_and_the_message_goes_out_once() {
    let mut rig = rig("retry");
    rig.smtp
        .fault(Step::RcptTo, Fault::Reply("451 4.3.0 try later".into()));
    rig.smtp.faulty_for(2);
    let (id, _) = rig.queue("hi");
    rig.after(UNDO_SECS);
    assert_eq!(rig.state(id), State::Queued);
    assert_eq!(rig.smtp.complete_bodies(), 0);
    let row = rig.store.outbox_get(id).unwrap().unwrap();
    assert_eq!((row.attempts, row.error_word.as_str()), (1, "offline"));
    // Not before the wait is over.
    rig.after(1);
    assert_eq!(rig.state(id), State::Queued);
    for _ in 0..10 {
        rig.after(60);
    }
    assert_eq!(rig.state(id), State::Sent);
    assert_eq!(rig.smtp.complete_bodies(), 1);
}

#[test]
fn outbox_gmail_says_no_for_good_the_row_fails_and_is_not_retried() {
    let mut rig = rig("refused");
    rig.smtp
        .fault(Step::RcptTo, Fault::Reply("550 5.1.1 no such user".into()));
    let (id, _) = rig.queue("hi");
    rig.after(UNDO_SECS);
    assert_eq!(rig.state(id), State::Failed);
    let row = rig.store.outbox_get(id).unwrap().unwrap();
    assert_eq!(row.error_word, "bad-address");
    rig.smtp.clear_faults();
    rig.after(500);
    assert_eq!(rig.smtp.complete_bodies(), 0, "no silent second try");
    // Editing makes it a draft again with a new Message-ID on the next send.
    assert!(rig.store.outbox_edit_again(id, rig.now()).unwrap());
    assert_eq!(rig.state(id), State::Draft);
}

#[test]
fn outbox_no_retry_after_the_body_is_sent_even_when_gmail_never_shows_it() {
    let mut rig = rig("noretry");
    // The server reads the whole message and then the line drops.
    rig.smtp.fault(Step::Final, Fault::Drop);
    let (id, _) = rig.queue("hi");
    rig.after(UNDO_SECS);
    assert_eq!(rig.state(id), State::Unsure);
    assert_eq!(rig.smtp.complete_bodies(), 1);
    rig.smtp.clear_faults();
    // Within the wait: it waits and looks again, and sends nothing.
    for _ in 0..4 {
        rig.after(15);
    }
    assert_eq!(rig.state(id), State::Unsure);
    // After the wait, with no copy in Gmail: the person is asked.
    for _ in 0..10 {
        rig.after(15);
    }
    assert_eq!(rig.state(id), State::MaybeSent);
    rig.after(10_000);
    rig.after(10_000);
    assert_eq!(
        rig.smtp.complete_bodies(),
        1,
        "never sent a second time by itself"
    );
}

#[test]
fn outbox_an_unsure_message_found_in_gmail_is_marked_sent_without_a_second_send() {
    let mut rig = rig("found");
    rig.smtp.fault(Step::Final, Fault::Drop);
    let (id, message_id) = rig.queue("hi");
    rig.after(UNDO_SECS);
    assert_eq!(rig.state(id), State::Unsure);
    rig.smtp.clear_faults();
    // Gmail's own copy shows up in All Mail.
    rig.gmail.lock().unwrap().add_sent_copy(&message_id);
    rig.after(15);
    assert_eq!(rig.state(id), State::Sent);
    assert_eq!(rig.smtp.complete_bodies(), 1);
    assert!(!rig.store.outbox_get(id).unwrap().unwrap().has_raw);
}

#[test]
fn outbox_an_unsure_message_while_offline_stays_unsure_and_is_never_resent_blind() {
    let mut rig = rig("offline");
    stalling_server();
    rig.smtp.fault(Step::Final, Fault::Stall);
    let (id, message_id) = rig.queue("hi");
    rig.after(UNDO_SECS);
    assert_eq!(rig.state(id), State::Unsure);
    rig.smtp.clear_faults();
    rig.offline.store(true, Ordering::SeqCst);
    for _ in 0..50 {
        rig.after(60);
    }
    assert_eq!(
        rig.state(id),
        State::Unsure,
        "no answer from Gmail is not 'not found'"
    );
    assert_eq!(rig.smtp.complete_bodies(), 1);
    // Back online: the copy is there.
    rig.offline.store(false, Ordering::SeqCst);
    rig.gmail.lock().unwrap().add_sent_copy(&message_id);
    rig.after(15);
    assert_eq!(rig.state(id), State::Sent);
}

#[test]
fn outbox_possibly_sent_waits_for_the_person_and_send_again_keeps_the_message_id() {
    let mut rig = rig("maybe");
    rig.smtp.fault(Step::Final, Fault::Drop);
    let (id, message_id) = rig.queue("hi");
    rig.after(UNDO_SECS);
    rig.smtp.clear_faults();
    for _ in 0..12 {
        rig.after(15);
    }
    assert_eq!(rig.state(id), State::MaybeSent);
    assert!(rig.store.outbox_send_again(id, rig.now()).unwrap());
    rig.after(1);
    assert_eq!(rig.state(id), State::Sent);
    assert_eq!(
        rig.smtp.complete_bodies(),
        2,
        "only after the person chose it"
    );
    rig.smtp.with_seen(|s| {
        let both: Vec<String> = s
            .bodies
            .iter()
            .map(|b| compose::header_value(b, "message-id").unwrap())
            .collect();
        assert_eq!(both[0], message_id);
        assert_eq!(both[1], message_id);
        assert_eq!(s.bodies[0], s.bodies[1], "the same bytes");
    });
}

#[test]
fn outbox_a_message_queued_too_long_is_held_not_sent_and_send_now_sends_it() {
    let mut rig = rig("stale");
    rig.offline.store(true, Ordering::SeqCst);
    // Offline for more than an hour with the message queued.
    let (id, _) = rig.queue("monday");
    rig.smtp.fault(Step::Greeting, Fault::Drop);
    rig.after(UNDO_SECS);
    rig.after(STALE_AFTER_SECS);
    assert_eq!(rig.state(id), State::Held);
    rig.smtp.clear_faults();
    rig.offline.store(false, Ordering::SeqCst);
    rig.after(100);
    assert_eq!(
        rig.smtp.complete_bodies(),
        0,
        "nothing goes out until the person answers"
    );
    assert!(rig.store.outbox_send_again(id, rig.now()).unwrap());
    rig.after(1);
    assert_eq!(rig.state(id), State::Sent);
    assert_eq!(rig.smtp.complete_bodies(), 1);
}

#[test]
fn outbox_a_message_just_inside_the_limit_is_not_held() {
    let mut rig = rig("fresh");
    let (id, _) = rig.queue("hi");
    rig.after(STALE_AFTER_SECS - 1);
    assert_eq!(rig.state(id), State::Sent);
}

#[test]
fn outbox_a_row_found_sending_at_start_is_checked_not_resent() {
    let mut rig = rig("crash");
    let (id, message_id) = rig.queue("hi");
    // The process died after claiming the row and after the server took it.
    rig.clock.advance(UNDO_SECS);
    let claimed = rig.store.outbox_claim_next(rig.account, rig.now()).unwrap();
    assert!(claimed.is_some());
    assert_eq!(rig.state(id), State::Sending);
    rig.gmail.lock().unwrap().add_sent_copy(&message_id);
    // A new sender starts on the same database.
    rig.worker = worker_on(
        &rig.dir,
        rig.account,
        &rig.clock,
        &rig.control,
        &rig.smtp,
        &rig.gmail,
        &rig.offline,
    );
    rig.after(1);
    assert_eq!(rig.state(id), State::Sent);
    assert_eq!(rig.smtp.complete_bodies(), 0);
}

#[test]
fn outbox_two_senders_on_one_database_send_a_message_once() {
    let mut rig = rig("race");
    let mut second = worker_on(
        &rig.dir,
        rig.account,
        &rig.clock,
        &rig.control,
        &rig.smtp,
        &rig.gmail,
        &rig.offline,
    );
    let (id, _) = rig.queue("hi");
    rig.clock.advance(UNDO_SECS);
    rig.runtime.block_on(async {
        let (_, _) = tokio::join!(rig.worker.tick(), second.tick());
    });
    assert_eq!(rig.state(id), State::Sent);
    assert_eq!(rig.smtp.complete_bodies(), 1);
}

#[test]
fn outbox_only_the_run_that_holds_the_writer_lock_sends() {
    let dir = std::env::temp_dir().join(format!("tg-outbox-nolock-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let mut rig = rig("nolock");
    let control = Control::new(); // never set_writer
    rig.worker = worker_on(
        &rig.dir,
        rig.account,
        &rig.clock,
        &control,
        &rig.smtp,
        &rig.gmail,
        &rig.offline,
    );
    let (id, _) = rig.queue("hi");
    rig.after(UNDO_SECS + 100);
    assert_eq!(rig.state(id), State::Queued);
    assert_eq!(rig.smtp.complete_bodies(), 0);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn outbox_a_bad_app_password_fails_the_message_with_our_own_words() {
    let mut rig = rig("login");
    let (id, _) = rig.queue("hi");
    // The fake server knows another password.
    rig.smtp = FakeSmtp::new(ADDRESS, "another-password");
    rig.worker = worker_on(
        &rig.dir,
        rig.account,
        &rig.clock,
        &rig.control,
        &rig.smtp,
        &rig.gmail,
        &rig.offline,
    );
    rig.after(UNDO_SECS);
    assert_eq!(rig.state(id), State::Failed);
    let row = rig.store.outbox_get(id).unwrap().unwrap();
    assert_eq!(row.error_word, "login-refused");
    assert!(!format!("{row:?}").contains(SECRET));
}

#[test]
fn outbox_logs_hold_no_password_address_subject_or_body_even_over_failed_sends() {
    let mut rig = rig("logs");
    let draft = Draft {
        to_list: "echo-me@example.test".into(),
        cc_list: "cc-me@example.test".into(),
        bcc_list: "bcc-me@example.test".into(),
        subject: "Zebra-Quartz-7731 plans".into(),
        body: "Papaya-Mango-4402 secret words".into(),
        ..Draft::blank()
    };
    let send = |rig: &mut Rig, fault: Option<(Step, Fault)>, wait: i64| {
        rig.smtp.clear_faults();
        if let Some((step, fault)) = fault {
            rig.smtp.fault(step, fault);
        }
        let id = rig
            .store
            .outbox_create(rig.account, &draft, rig.now())
            .unwrap();
        let message_id = compose::new_message_id(ADDRESS, [id as u8; 16]);
        let built =
            compose::build(ADDRESS, &draft, &[] as &[File], &message_id, rig.now()).unwrap();
        rig.store
            .outbox_queue(
                id,
                &message_id,
                &built.date_header,
                &built.raw,
                rig.now(),
                UNDO_SECS,
            )
            .unwrap()
            .unwrap();
        rig.after(UNDO_SECS);
        for _ in 0..wait {
            rig.after(15);
        }
        id
    };
    // A good send, a refusal that echoes the address, a refused login, a drop
    // in the middle of the body, a drop after it, and an unsure check.
    send(&mut rig, None, 0);
    send(
        &mut rig,
        Some((
            Step::RcptTo,
            Fault::Reply("550 5.1.1 <{rcpt}> no such user Zebra-Quartz-7731".into()),
        )),
        0,
    );
    send(
        &mut rig,
        Some((
            Step::Auth,
            Fault::Reply("535 5.7.8 bad echo-me@example.test".into()),
        )),
        0,
    );
    send(&mut rig, Some((Step::Body, Fault::Drop)), 0);
    send(&mut rig, Some((Step::Final, Fault::Drop)), 12);
    rig.offline.store(true, Ordering::SeqCst);
    send(&mut rig, None, 3);
    let log = LINES.lock().unwrap().join("\n");
    assert!(log.contains("outbox:"), "the test looked at real log lines");
    for secret in [
        SECRET,
        "example.test",
        "Zebra-Quartz",
        "Papaya-Mango",
        "gmail.com",
        "echo-me",
        "bcc-me",
    ] {
        assert!(!log.contains(secret), "the log holds {secret:?}");
    }
    // The rows hold only our own words.
    for row in rig
        .store
        .outbox_list(
            rig.account,
            &[
                State::Failed,
                State::Queued,
                State::MaybeSent,
                State::Unsure,
            ],
        )
        .unwrap()
    {
        assert!(
            row.error_word.len() < 20 && !row.error_word.contains(' '),
            "{}",
            row.error_word
        );
    }
}

#[test]
fn outbox_mail_unsure_for_a_day_makes_the_copy_give_up_and_stays_queued() {
    let mut rig = rig("giveup");
    stalling_server();
    rig.smtp.fault(Step::Final, Fault::Stall);
    let (id, _) = rig.queue("hi");
    rig.after(UNDO_SECS);
    assert_eq!(rig.state(id), State::Unsure);
    rig.offline.store(true, Ordering::SeqCst);
    assert!(!rig.worker.should_give_up());
    rig.after(24 * 3600 + 1);
    assert!(rig.worker.should_give_up());
    assert_eq!(rig.state(id), State::Unsure, "nothing is thrown away");
}

/// A small seeded generator (xorshift), so a failing point can be replayed.
struct Seeded(u64);

impl Seeded {
    fn next(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }
}

#[test]
fn outbox_fifty_crash_points_never_lose_or_double_a_message() {
    const SEED: u64 = 0x5eed_1234_abcd_0001;
    let mut random = Seeded(SEED);
    let steps = [
        Step::Greeting,
        Step::Ehlo,
        Step::Auth,
        Step::MailFrom,
        Step::RcptTo,
        Step::Data,
        Step::Body,
        Step::Final,
    ];
    for point in 0..50 {
        let mut rig = rig(&format!("crash{point}"));
        let step = steps[random.next(8) as usize];
        let fault = match random.next(4) {
            0 => Fault::Drop,
            1 => Fault::Stall,
            2 => Fault::Reply("451 4.3.0 later".into()),
            _ => Fault::Reply("550 5.1.1 no".into()),
        };
        let bad_connections = random.next(3) as usize + 1;
        REPLY_MS.with(|c| c.set(if fault == Fault::Stall { 100 } else { 3000 }));
        rig.smtp.fault(step, fault.clone());
        rig.smtp.faulty_for(bad_connections);
        let gmail_shows_it = random.next(2) == 0;
        let crash_at = random.next(6);
        let die_after_claim = random.next(3) == 0;
        let (id, message_id) = rig.queue("hi");
        let mut shown = false;
        for pass in 0..40 {
            rig.after(if pass < 3 { 5 } else { 20 });
            if gmail_shows_it && !shown && rig.smtp.complete_bodies() >= 1 {
                rig.gmail.lock().unwrap().add_sent_copy(&message_id);
                shown = true;
            }
            if pass == crash_at {
                if die_after_claim && rig.state(id) == State::Queued {
                    // The process dies right after it took the message.
                    let _ = rig.store.outbox_claim_next(rig.account, rig.now());
                }
                // The sender is gone; a new one starts on the same database.
                rig.worker = worker_on(
                    &rig.dir,
                    rig.account,
                    &rig.clock,
                    &rig.control,
                    &rig.smtp,
                    &rig.gmail,
                    &rig.offline,
                );
            }
        }
        let note = format!("point {point}, seed {SEED:#x}, step {step:?}, fault {fault:?}");
        let state = rig.state(id);
        let bodies = rig.smtp.complete_bodies();
        let final_4xx =
            step == Step::Final && matches!(&fault, Fault::Reply(r) if r.starts_with('4'));
        let most = if final_4xx { bad_connections + 1 } else { 1 };
        assert!(bodies <= most, "a message went out {bodies} times: {note}");
        assert!(
            matches!(state, State::Sent | State::MaybeSent | State::Failed),
            "stuck in {state:?}: {note}"
        );
        if state == State::Sent {
            assert!(
                bodies >= 1,
                "marked sent but never reached the server: {note}"
            );
        }
        assert!(rig.store.outbox_get(id).unwrap().is_some(), "lost: {note}");
        if state == State::Sent {
            assert!(
                !rig.store.outbox_get(id).unwrap().unwrap().has_raw,
                "{note}"
            );
        }
    }
}
