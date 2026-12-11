//! The daily download budget and the back-off, with a fake clock and a tiny
//! limit. No IMAP server is involved except in the byte-counter test, which
//! uses an in-memory pipe. Names contain `budget`, so `cargo test budget`
//! runs them all.

use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use terminal_gmail::imap::connect::{ByteCounter, Counted};
use terminal_gmail::secrets::key_from_passphrase;
use terminal_gmail::store::Store;
use terminal_gmail::sync::budget::{
    BACKOFF_MAX_SECS, Budget, DAILY_LIMIT_BYTES, DAY_SECS, Limits, ManualClock, Status, WaitReason,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

const START: i64 = 1_800_000_000;

struct Env {
    dir: PathBuf,
    store: Store,
    account: i64,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn open(dir: &std::path::Path) -> Store {
    Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap()
}

fn env(name: &str) -> Env {
    let dir = std::env::temp_dir().join(format!("tg-budget-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let store = open(&dir);
    let account = store.ensure_account("someone@example.test").unwrap();
    Env {
        dir,
        store,
        account,
    }
}

fn limits(bytes: u64) -> Limits {
    Limits {
        daily_bytes: bytes,
        ..Limits::default()
    }
}

fn budget<'a>(e: &'a Env, bytes: u64, clock: &Arc<ManualClock>) -> Budget<'a> {
    Budget::new(&e.store, e.account, limits(bytes), clock.clone())
}

#[test]
fn budget_the_daily_limit_is_about_two_thousand_megabytes() {
    assert_eq!(DAILY_LIMIT_BYTES, 2_000_000_000);
    const { assert!(DAILY_LIMIT_BYTES < 2_500_000_000) } // under Gmail's 2,500 MB
    assert_eq!(DAY_SECS, 24 * 3_600);
    assert_eq!(Limits::default().daily_bytes, DAILY_LIMIT_BYTES);
    assert!(!Limits::default().is_test());
}

#[test]
fn budget_stops_at_the_limit_and_not_before() {
    let e = env("stops");
    let clock = Arc::new(ManualClock::new(START));
    let b = budget(&e, 1_000, &clock);
    assert_eq!(b.status().unwrap(), Status::Ready);
    b.record(999).unwrap();
    assert_eq!(b.status().unwrap(), Status::Ready, "999 of 1,000 is under");
    b.record(1).unwrap();
    let Status::Wait { until, reason } = b.status().unwrap() else {
        panic!("1,000 of 1,000 must wait");
    };
    assert_eq!(reason, WaitReason::DailyLimit);
    assert!(until > START + DAY_SECS - 1 && until <= START + DAY_SECS + 60);
    assert_eq!(b.used().unwrap(), 1_000);
}

#[test]
fn budget_resumes_when_the_bytes_roll_out_of_the_window() {
    let e = env("resumes");
    let clock = Arc::new(ManualClock::new(START));
    let b = budget(&e, 1_000, &clock);
    b.record(1_000).unwrap();
    let Status::Wait { until, .. } = b.status().unwrap() else {
        panic!("must wait");
    };
    clock.set(until - 1);
    assert!(matches!(b.status().unwrap(), Status::Wait { .. }));
    clock.set(until);
    assert_eq!(b.status().unwrap(), Status::Ready);
    assert_eq!(b.used().unwrap(), 0);
}

#[test]
fn budget_only_the_oldest_bytes_have_to_roll_off() {
    let e = env("partial");
    let clock = Arc::new(ManualClock::new(START));
    let b = budget(&e, 1_000, &clock);
    b.record(600).unwrap();
    clock.advance(3 * 3_600);
    b.record(600).unwrap();
    let Status::Wait { until, .. } = b.status().unwrap() else {
        panic!("1,200 of 1,000 must wait");
    };
    // The first 600 leaves after a day, which is enough: not another day.
    assert!(until <= START + DAY_SECS + 60);
    clock.set(until);
    assert_eq!(b.used().unwrap(), 600);
    assert_eq!(b.status().unwrap(), Status::Ready);
}

#[test]
fn budget_survives_a_restart() {
    let e = env("restart");
    let clock = Arc::new(ManualClock::new(START));
    budget(&e, 1_000, &clock).record(1_000).unwrap();
    let id = e.account;
    let dir = e.dir.clone();
    // Open the same database file again, as a new start of the app would.
    let again = open(&dir);
    let b = Budget::new(&again, id, limits(1_000), clock.clone());
    assert_eq!(b.used().unwrap(), 1_000);
    assert!(matches!(b.status().unwrap(), Status::Wait { .. }));
}

#[test]
fn budget_is_kept_apart_for_each_account() {
    let e = env("accounts");
    let other = e.store.ensure_account("other@example.test").unwrap();
    let clock = Arc::new(ManualClock::new(START));
    budget(&e, 1_000, &clock).record(1_000).unwrap();
    let b = Budget::new(&e.store, other, limits(1_000), clock.clone());
    assert_eq!(b.status().unwrap(), Status::Ready);
}

#[test]
fn budget_bytes_exactly_a_day_old_no_longer_count() {
    let e = env("edge");
    let clock = Arc::new(ManualClock::new(START));
    let b = budget(&e, 1_000, &clock);
    b.record(1_000).unwrap();
    clock.set(START + DAY_SECS - 1);
    assert!(matches!(b.status().unwrap(), Status::Wait { .. }));
    clock.set(START + DAY_SECS + 60);
    assert_eq!(b.status().unwrap(), Status::Ready);
}

#[test]
fn budget_a_clock_that_goes_back_neither_frees_nor_freezes_it() {
    let e = env("clockback");
    let clock = Arc::new(ManualClock::new(START));
    let b = budget(&e, 1_000, &clock);
    b.record(1_000).unwrap();
    // The clock jumps back a week. The bytes still count (not freed)...
    clock.set(START - 7 * DAY_SECS);
    let Status::Wait { until, .. } = b.status().unwrap() else {
        panic!("still spent after the clock went back");
    };
    // ...but they leave one window after the new "now", not a week later.
    assert!(until <= clock.now_for_test() + DAY_SECS + 60);
    clock.set(until);
    assert_eq!(b.status().unwrap(), Status::Ready);
}

#[test]
fn budget_a_clock_that_jumps_forward_frees_it() {
    // Nothing can tell this from a long wait. Gmail's own refusal, and the
    // back-off that follows, are the safety net.
    let e = env("clockfwd");
    let clock = Arc::new(ManualClock::new(START));
    let b = budget(&e, 1_000, &clock);
    b.record(1_000).unwrap();
    clock.set(START + 30 * DAY_SECS);
    assert_eq!(b.status().unwrap(), Status::Ready);
}

#[test]
fn budget_backoff_doubles_and_stops_at_an_hour_then_resets() {
    let e = env("backoff");
    let clock = Arc::new(ManualClock::new(START));
    let b = budget(&e, DAILY_LIMIT_BYTES, &clock);
    let mut lengths = Vec::new();
    for _ in 0..9 {
        let until = b.note_throttled().unwrap();
        lengths.push(until - clock.now_for_test());
        assert!(matches!(
            b.status().unwrap(),
            Status::Wait {
                reason: WaitReason::Throttled,
                ..
            }
        ));
    }
    assert_eq!(lengths, [30, 60, 120, 240, 480, 960, 1_920, 3_600, 3_600]);
    assert_eq!(BACKOFF_MAX_SECS, 3_600);
    b.note_success().unwrap();
    assert_eq!(b.status().unwrap(), Status::Ready);
    assert_eq!(b.note_throttled().unwrap() - clock.now_for_test(), 30);
}

#[test]
fn budget_backoff_survives_a_restart() {
    let e = env("backoffrestart");
    let clock = Arc::new(ManualClock::new(START));
    let b = budget(&e, DAILY_LIMIT_BYTES, &clock);
    b.note_throttled().unwrap();
    b.note_throttled().unwrap();
    let again = open(&e.dir);
    let b = Budget::new(&again, e.account, limits(DAILY_LIMIT_BYTES), clock.clone());
    let Status::Wait { until, reason } = b.status().unwrap() else {
        panic!("the back-off was lost");
    };
    assert_eq!(reason, WaitReason::Throttled);
    assert_eq!(until - START, 60);
    // The next failure continues from the saved count: 120, not 30.
    assert_eq!(b.note_throttled().unwrap() - START, 120);
}

#[test]
fn budget_a_backoff_saved_by_a_wrong_clock_is_cut_to_an_hour() {
    let e = env("backoffclock");
    let clock = Arc::new(ManualClock::new(START));
    let b = budget(&e, DAILY_LIMIT_BYTES, &clock);
    for _ in 0..8 {
        b.note_throttled().unwrap();
    }
    clock.set(START - 30 * DAY_SECS);
    let Status::Wait { until, .. } = b.status().unwrap() else {
        panic!("must wait");
    };
    assert!(until - clock.now_for_test() <= 3_600);
}

#[test]
fn budget_the_slower_of_the_limit_and_the_backoff_decides() {
    let e = env("both");
    let clock = Arc::new(ManualClock::new(START));
    let b = budget(&e, 1_000, &clock);
    b.record(1_000).unwrap();
    b.note_throttled().unwrap();
    let Status::Wait { until, reason } = b.status().unwrap() else {
        panic!("must wait");
    };
    assert_eq!(reason, WaitReason::DailyLimit, "a day is longer than 30 s");
    assert!(until >= START + DAY_SECS);
}

#[test]
fn budget_old_log_rows_are_forgotten() {
    let e = env("prune");
    let clock = Arc::new(ManualClock::new(START));
    let b = budget(&e, 1_000_000, &clock);
    b.record(5).unwrap();
    clock.advance(3 * DAY_SECS);
    b.record(7).unwrap();
    assert_eq!(e.store.download_slots(e.account, 0).unwrap().len(), 1);
    assert_eq!(b.used().unwrap(), 7);
}

#[test]
fn budget_test_variables_change_the_limits_and_bad_values_are_refused() {
    let normal = Limits::from_test_values(None, None, None).unwrap();
    assert_eq!(normal, Limits::default());
    let test = Limits::from_test_values(Some("3000"), Some(" 1 "), Some("60")).unwrap();
    assert_eq!(
        test,
        Limits {
            daily_bytes: 3_000,
            window_secs: 60,
            batch_size: Some(1)
        }
    );
    assert!(test.is_test());
    assert!(test.notice().contains("TEST MODE"));
    assert!(test.notice().contains("3000"));
    for bad in ["0", "-5", "abc", "", "1.5"] {
        assert!(
            Limits::from_test_values(Some(bad), None, None).is_err(),
            "{bad}"
        );
        assert!(
            Limits::from_test_values(None, Some(bad), None).is_err(),
            "{bad}"
        );
        assert!(
            Limits::from_test_values(None, None, Some(bad)).is_err(),
            "{bad}"
        );
    }
    let error = Limits::from_test_values(Some("x"), None, None).unwrap_err();
    assert!(error.contains("TERMINAL_GMAIL_TEST_LIMIT_BYTES"));
    // A short window is added up in short slots.
    assert_eq!(test.slot_secs(), 1);
    assert_eq!(Limits::default().slot_secs(), 60);
}

#[test]
fn budget_a_short_test_window_resumes_after_that_many_seconds() {
    let e = env("shortwindow");
    let clock = Arc::new(ManualClock::new(START));
    let short = Limits::from_test_values(Some("3000"), None, Some("60")).unwrap();
    let b = Budget::new(&e.store, e.account, short, clock.clone());
    b.record(3_000).unwrap();
    let Status::Wait { until, .. } = b.status().unwrap() else {
        panic!("must wait");
    };
    assert!(
        (START + 60..=START + 62).contains(&until),
        "{}",
        until - START
    );
}

#[tokio::test]
async fn budget_the_counter_counts_bytes_read_and_not_bytes_written() {
    let counter = ByteCounter::new();
    let (near, mut far) = duplex(1024);
    let mut stream = Counted::new(near, &counter);
    far.write_all(&[7u8; 300]).await.unwrap();
    let mut got = [0u8; 300];
    stream.read_exact(&mut got).await.unwrap();
    stream.write_all(&[1u8; 50]).await.unwrap();
    stream.flush().await.unwrap();
    assert_eq!(counter.take(), 300, "50 written bytes are not counted");
    assert_eq!(counter.take(), 0, "taking starts the count again");
    far.write_all(&[7u8; 5]).await.unwrap();
    let mut few = [0u8; 5];
    stream.read_exact(&mut few).await.unwrap();
    // A second handle on the same counter (a reconnect) adds to one total.
    let (near2, mut far2) = duplex(1024);
    let mut stream2 = Counted::new(near2, &counter.clone());
    far2.write_all(&[7u8; 7]).await.unwrap();
    let mut seven = [0u8; 7];
    stream2.read_exact(&mut seven).await.unwrap();
    assert_eq!(counter.take(), 12);
}
