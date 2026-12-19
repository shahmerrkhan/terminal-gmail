//! The SMTP client against the fake server (step 19): one test for each row of
//! the phase table, the Bcc envelope, and what the logs and reports can hold.

mod fake_smtp;

use std::time::Duration;

use fake_smtp::{FakeSmtp, Fault, Step};
use terminal_gmail::secrets::AppPassword;
use terminal_gmail::smtp::{Envelope, Outcome, Phase, Report, Timeouts, Word, deliver};

const USER: &str = "me@gmail.com";
const PASSWORD: &str = "abcdefghijklmnop";
const RAW: &[u8] = b"From: me@gmail.com\r\nTo: you@example.test\r\nSubject: Hello\r\n\r\nBody line\r\n.dot line\r\n";

fn envelope() -> Envelope {
    Envelope {
        from: USER.into(),
        to: vec!["you@example.test".into(), "hidden@example.test".into()],
    }
}

/// Long enough for a slow machine; a test that makes the server stall on
/// purpose uses `run_stalled` instead.
fn waits(ms: u64) -> Timeouts {
    Timeouts {
        connect: Duration::from_millis(ms),
        reply: Duration::from_millis(ms),
        body: Duration::from_millis(ms),
    }
}

fn run(fake: &FakeSmtp, password: &str) -> Report {
    run_with(fake, password, waits(3000))
}

fn run_stalled(fake: &FakeSmtp, password: &str) -> Report {
    run_with(fake, password, waits(100))
}

fn run_with(fake: &FakeSmtp, password: &str, timeouts: Timeouts) -> Report {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let stream = fake.connect();
        deliver(
            stream,
            USER,
            &AppPassword::from_typed(password).unwrap(),
            &envelope(),
            RAW,
            timeouts,
        )
        .await
    })
}

fn fake() -> FakeSmtp {
    FakeSmtp::new(USER, PASSWORD)
}

#[test]
fn smtp_an_accepted_message_is_sent_once_with_every_recipient_and_the_same_bytes() {
    let fake = fake();
    let report = run(&fake, PASSWORD);
    assert_eq!(report.outcome, Outcome::Sent);
    assert_eq!(fake.complete_bodies(), 1);
    fake.with_seen(|s| {
        assert_eq!(s.mail_from, [USER]);
        assert_eq!(s.rcpts, ["you@example.test", "hidden@example.test"]);
        assert_eq!(s.bodies[0], RAW, "dot-stuffing is undone by the server");
    });
}

#[test]
fn smtp_phase_connect_greeting_dropped_is_retried() {
    let fake = fake();
    fake.fault(Step::Greeting, Fault::Drop);
    let r = run(&fake, PASSWORD);
    assert_eq!(r.outcome, Outcome::RetryLater(Word::Offline));
    assert_eq!(fake.complete_bodies(), 0);
}

#[test]
fn smtp_phase_login_a_stall_times_out_and_is_retried() {
    let fake = fake();
    fake.fault(Step::Ehlo, Fault::Stall);
    let r = run_stalled(&fake, PASSWORD);
    assert_eq!(
        (r.phase, r.outcome),
        (Phase::Login, Outcome::RetryLater(Word::Offline))
    );
}

#[test]
fn smtp_phase_login_dropped_is_retried_and_refused_is_final() {
    let fake = fake();
    fake.fault(Step::Auth, Fault::Drop);
    let r = run(&fake, PASSWORD);
    assert_eq!(
        (r.phase, r.outcome),
        (Phase::Login, Outcome::RetryLater(Word::Offline))
    );
    let fake = self::fake();
    let r = run(&fake, "wrongwrongwrong");
    assert_eq!(r.outcome, Outcome::Failed(Word::LoginRefused));
    assert_eq!(fake.complete_bodies(), 0);
}

#[test]
fn smtp_phase_mail_from_4xx_and_drop_are_retried() {
    for fault in [Fault::Reply("451 4.3.0 try later".into()), Fault::Drop] {
        let fake = fake();
        fake.fault(Step::MailFrom, fault);
        let r = run(&fake, PASSWORD);
        assert_eq!(
            (r.phase, r.outcome),
            (Phase::MailFrom, Outcome::RetryLater(Word::Offline))
        );
        assert_eq!(fake.complete_bodies(), 0);
    }
}

#[test]
fn smtp_phase_rcpt_to_4xx_and_drop_are_retried_and_5xx_is_a_bad_address() {
    for fault in [Fault::Reply("450 4.2.1 busy".into()), Fault::Drop] {
        let fake = fake();
        fake.fault(Step::RcptTo, fault);
        let r = run(&fake, PASSWORD);
        assert_eq!(
            (r.phase, r.outcome),
            (Phase::RcptTo, Outcome::RetryLater(Word::Offline))
        );
    }
    let fake = fake();
    fake.fault(Step::RcptTo, Fault::Reply("550 5.1.1 no such user".into()));
    let r = run(&fake, PASSWORD);
    assert_eq!(r.outcome, Outcome::Failed(Word::BadAddress));
    assert_eq!(fake.complete_bodies(), 0);
}

#[test]
fn smtp_phase_data_command_refused_is_retried_on_4xx_and_final_on_5xx() {
    let fake = fake();
    fake.fault(Step::Data, Fault::Reply("451 4.3.0 later".into()));
    assert_eq!(
        run(&fake, PASSWORD).outcome,
        Outcome::RetryLater(Word::Offline)
    );
    let fake = self::fake();
    fake.fault(Step::Data, Fault::Reply("554 5.0.0 no".into()));
    assert_eq!(run(&fake, PASSWORD).outcome, Outcome::Failed(Word::Refused));
    let fake = self::fake();
    fake.fault(Step::Data, Fault::Drop);
    assert_eq!(
        run(&fake, PASSWORD).outcome,
        Outcome::RetryLater(Word::Offline)
    );
    assert_eq!(fake.complete_bodies(), 0);
}

#[test]
fn smtp_phase_body_a_drop_in_the_middle_is_unsure_never_a_retry() {
    let fake = fake();
    fake.fault(Step::Body, Fault::Drop);
    let r = run(&fake, PASSWORD);
    assert_eq!(
        (r.phase, r.outcome),
        (Phase::AfterBody.min(r.phase), Outcome::Unsure)
    );
    assert!(r.phase >= Phase::Body);
    assert_eq!(fake.complete_bodies(), 0);
}

#[test]
fn smtp_phase_after_the_end_marker_a_drop_or_a_stall_is_unsure() {
    for fault in [Fault::Drop, Fault::Stall] {
        let fake = fake();
        fake.fault(Step::Final, fault);
        let r = run_stalled(&fake, PASSWORD);
        assert_eq!((r.phase, r.outcome), (Phase::AfterBody, Outcome::Unsure));
        // The server did get the whole message: this is exactly the case
        // where a blind retry would send a second copy.
        assert_eq!(fake.complete_bodies(), 1);
    }
}

#[test]
fn smtp_phase_final_reply_is_an_answer_2xx_4xx_5xx() {
    let fake = fake();
    fake.fault(Step::Final, Fault::Reply("451 4.3.0 try later".into()));
    assert_eq!(
        run(&fake, PASSWORD).outcome,
        Outcome::RetryLater(Word::Refused)
    );
    let fake = self::fake();
    fake.fault(Step::Final, Fault::Reply("452 4.5.3 too many".into()));
    assert_eq!(
        run(&fake, PASSWORD).outcome,
        Outcome::RetryLater(Word::Refused)
    );
    let fake = self::fake();
    fake.fault(
        Step::Final,
        Fault::Reply("550 5.4.5 Daily user sending limit exceeded".into()),
    );
    assert_eq!(run(&fake, PASSWORD).outcome, Outcome::Failed(Word::Limit));
    let fake = self::fake();
    fake.fault(Step::Final, Fault::Reply("552 5.3.4 too big".into()));
    assert_eq!(
        run(&fake, PASSWORD).outcome,
        Outcome::Failed(Word::TooLarge)
    );
    let fake = self::fake();
    fake.fault(Step::Final, Fault::Reply("554 5.7.1 no".into()));
    assert_eq!(run(&fake, PASSWORD).outcome, Outcome::Failed(Word::Refused));
}

#[test]
fn smtp_a_garbled_reply_after_the_body_is_unsure_and_before_it_is_retried() {
    let fake = fake();
    fake.fault(Step::Final, Fault::Reply("what is this".into()));
    assert_eq!(run(&fake, PASSWORD).outcome, Outcome::Unsure);
    let fake = self::fake();
    fake.fault(Step::MailFrom, Fault::Reply("???".into()));
    assert_eq!(
        run(&fake, PASSWORD).outcome,
        Outcome::RetryLater(Word::Offline)
    );
}

#[test]
fn smtp_bcc_addresses_are_in_the_envelope_and_not_in_the_data() {
    let fake = fake();
    let r = run(&fake, PASSWORD);
    assert_eq!(r.outcome, Outcome::Sent);
    fake.with_seen(|s| {
        assert!(s.rcpts.contains(&"hidden@example.test".to_string()));
        let data = String::from_utf8_lossy(&s.bodies[0]).to_string();
        assert!(!data.contains("hidden@example.test"));
        assert!(!data.to_lowercase().contains("bcc"));
    });
}

#[test]
fn smtp_nothing_about_the_password_or_the_server_text_appears_in_a_report() {
    // The report holds a phase and an outcome with our own words only.
    let fake = fake();
    fake.fault(
        Step::RcptTo,
        Fault::Reply("550 5.1.1 <{rcpt}> echo me: secret-text".into()),
    );
    let r = run(&fake, PASSWORD);
    let shown = format!("{r:?}");
    assert!(!shown.contains("secret-text") && !shown.contains("example.test"));
    assert!(!shown.contains(PASSWORD));
    assert_eq!(r.outcome, Outcome::Failed(Word::BadAddress));
}

#[test]
fn smtp_an_address_that_would_change_a_command_is_never_sent() {
    let fake = fake();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let r = runtime.block_on(async {
        deliver(
            fake.connect(),
            USER,
            &AppPassword::from_typed(PASSWORD).unwrap(),
            &Envelope {
                from: USER.into(),
                to: vec!["a@b.test>\r\nRCPT TO:<c@d.test".into()],
            },
            RAW,
            waits(3000),
        )
        .await
    });
    assert_eq!(r.outcome, Outcome::Failed(Word::BadAddress));
    assert_eq!(fake.complete_bodies(), 0);
    fake.with_seen(|s| assert!(s.rcpts.is_empty()));
}
