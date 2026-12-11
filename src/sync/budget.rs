//! The daily download budget and the back-off after throttling errors.
//!
//! Gmail limits how much can be downloaded over IMAP per day. This module
//! counts the bytes read in a rolling 24 hours (uncompressed, until we know
//! how Gmail counts), and says when the next download is allowed. It knows
//! nothing about IMAP, the screen or a clock on the wall: time comes from a
//! [`Clock`], and the numbers are kept in the encrypted database, so they
//! survive a restart. That keeps it usable from the app now and from a
//! background program later.
//!
//! Only numbers are stored and logged: bytes, counts and times. No mail.

use std::future::Future;
use std::pin::Pin;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{Local, Offset, TimeZone};

use crate::store::budget::Backoff;
use crate::store::{Store, StoreError};

/// About 2,000 MB (decimal), under Gmail's documented 2,500 MB a day for IMAP
/// downloads. The few hundred MB between the two cover the overshoot of one
/// batch and what other devices download.
pub const DAILY_LIMIT_BYTES: u64 = 2_000_000_000;
/// The rolling window.
pub const DAY_SECS: i64 = 86_400;
/// The first wait after a throttling error. It doubles each time in a row.
pub const BACKOFF_START_SECS: u64 = 30;
/// The longest single wait after throttling errors.
pub const BACKOFF_MAX_SECS: u64 = 3_600;
/// How often a long wait checks that the connection is alive.
pub const KEEPALIVE_SECS: u64 = 300;

/// Test-only settings, read by `main.rs`. They let a mailbox of four messages
/// show what a mailbox of thousands would: waiting, resuming, Ctrl-C.
pub const TEST_LIMIT_VARIABLE: &str = "TERMINAL_GMAIL_TEST_LIMIT_BYTES";
pub const TEST_BATCH_VARIABLE: &str = "TERMINAL_GMAIL_TEST_BATCH_SIZE";
pub const TEST_WINDOW_VARIABLE: &str = "TERMINAL_GMAIL_TEST_WINDOW_SECS";

/// The size of the budget and of the batches.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limits {
    pub daily_bytes: u64,
    pub window_secs: i64,
    /// Replaces both batch sizes when set (test mode).
    pub batch_size: Option<usize>,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            daily_bytes: DAILY_LIMIT_BYTES,
            window_secs: DAY_SECS,
            batch_size: None,
        }
    }
}

fn whole_number<T: std::str::FromStr + PartialOrd + Default>(
    name: &str,
    text: &str,
) -> Result<T, String> {
    match text.trim().parse::<T>() {
        Ok(n) if n > T::default() => Ok(n),
        _ => Err(format!("{name} must be a whole number above 0.")),
    }
}

impl Limits {
    /// The normal limits, changed by the three test-only values if given.
    pub fn from_test_values(
        limit: Option<&str>,
        batch: Option<&str>,
        window: Option<&str>,
    ) -> Result<Self, String> {
        let mut limits = Self::default();
        if let Some(text) = limit {
            limits.daily_bytes = whole_number(TEST_LIMIT_VARIABLE, text)?;
        }
        if let Some(text) = batch {
            limits.batch_size = Some(whole_number(TEST_BATCH_VARIABLE, text)?);
        }
        if let Some(text) = window {
            limits.window_secs = whole_number(TEST_WINDOW_VARIABLE, text)?;
        }
        Ok(limits)
    }

    /// The limits as set by the environment of this process.
    pub fn from_environment() -> Result<Self, String> {
        let read = |name: &str| std::env::var(name).ok();
        Self::from_test_values(
            read(TEST_LIMIT_VARIABLE).as_deref(),
            read(TEST_BATCH_VARIABLE).as_deref(),
            read(TEST_WINDOW_VARIABLE).as_deref(),
        )
    }

    /// True when any test-only value changed the real limits.
    pub fn is_test(&self) -> bool {
        *self != Self::default()
    }

    /// What to print whenever the test-only values are active.
    pub fn notice(&self) -> String {
        let batch = self
            .batch_size
            .map_or("normal".to_string(), |n| n.to_string());
        format!(
            "TEST MODE: download limit {} bytes per {} s, batch size {batch}. The real Gmail \
             limits are not what is being applied.",
            self.daily_bytes, self.window_secs
        )
    }

    /// Bytes are added up in slots of this many seconds: a minute for the
    /// real day, finer for a short test window.
    pub fn slot_secs(&self) -> i64 {
        (self.window_secs / 60).clamp(1, 60)
    }
}

/// Where "now" comes from, and how to wait.
pub trait Clock {
    /// Unix seconds.
    fn now(&self) -> i64;
    fn sleep(&self, secs: u64) -> Pin<Box<dyn Future<Output = ()> + '_>>;
}

pub struct SystemClock;

impl Clock for SystemClock {
    fn now(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
    }

    fn sleep(&self, secs: u64) -> Pin<Box<dyn Future<Output = ()> + '_>> {
        Box::pin(tokio::time::sleep(Duration::from_secs(secs)))
    }
}

/// A clock for tests: it only moves when told to, and sleeping moves it by
/// the time slept, at once. After `max_sleeps` sleeps, a sleep never ends,
/// which is how a test stands in for Ctrl-C.
pub struct ManualClock {
    now: AtomicI64,
    sleeps: Mutex<Vec<u64>>,
    max_sleeps: Option<usize>,
    stuck: AtomicBool,
}

impl ManualClock {
    pub fn new(start: i64) -> Self {
        Self {
            now: AtomicI64::new(start),
            sleeps: Mutex::new(Vec::new()),
            max_sleeps: None,
            stuck: AtomicBool::new(false),
        }
    }

    pub fn with_max_sleeps(mut self, max: usize) -> Self {
        self.max_sleeps = Some(max);
        self
    }

    pub fn set(&self, now: i64) {
        self.now.store(now, Ordering::SeqCst);
    }

    /// The clock's time, without needing the `Clock` trait in scope.
    pub fn now_for_test(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }

    pub fn advance(&self, secs: i64) {
        self.now.fetch_add(secs, Ordering::SeqCst);
    }

    /// True once a sleep was asked for after `max_sleeps`: the sleeper is
    /// now stuck for good, as if the user had pressed Ctrl-C.
    pub fn stuck(&self) -> bool {
        self.stuck.load(Ordering::SeqCst)
    }

    /// Every sleep so far, in seconds.
    pub fn sleeps(&self) -> Vec<u64> {
        self.sleeps.lock().unwrap().clone()
    }
}

impl Clock for ManualClock {
    fn now(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }

    fn sleep(&self, secs: u64) -> Pin<Box<dyn Future<Output = ()> + '_>> {
        let mut sleeps = self.sleeps.lock().unwrap();
        if self.max_sleeps.is_some_and(|max| sleeps.len() >= max) {
            self.stuck.store(true, Ordering::SeqCst);
            return Box::pin(std::future::pending());
        }
        sleeps.push(secs);
        self.advance(i64::try_from(secs).unwrap_or(i64::MAX));
        Box::pin(std::future::ready(()))
    }
}

/// Why the next download has to wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitReason {
    /// The last 24 hours already used the daily limit.
    DailyLimit,
    /// Gmail refused us recently, so we stay quiet for a while.
    Throttled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Status {
    Ready,
    /// Not before `until` (unix seconds).
    Wait {
        until: i64,
        reason: WaitReason,
    },
}

/// The wait after the `failures`-th throttling error in a row: 30 s, 1 min,
/// 2 min, and so on, never more than an hour.
pub fn backoff_secs(failures: u32) -> u64 {
    let doublings = failures.saturating_sub(1).min(16);
    (BACKOFF_START_SECS << doublings).min(BACKOFF_MAX_SECS)
}

/// When the next download may start. `slots` are (end of slot, bytes).
fn ready_at(slots: &[(i64, u64)], limit: u64, window: i64, now: i64) -> i64 {
    let mut live: Vec<(i64, u64)> = slots
        .iter()
        .copied()
        .filter(|(end, _)| *end > now - window)
        .collect();
    live.sort_unstable();
    let mut used: u64 = live.iter().fold(0, |sum, (_, b)| sum.saturating_add(*b));
    if used < limit {
        return now;
    }
    for (end, bytes) in live {
        used = used.saturating_sub(bytes);
        if used < limit {
            return end + window;
        }
    }
    now + window
}

/// One account's budget. It borrows the store and keeps nothing itself, so
/// two of them over the same store agree.
pub struct Budget<'a> {
    store: &'a Store,
    account: i64,
    limits: Limits,
    clock: std::sync::Arc<dyn Clock>,
}

impl<'a> Budget<'a> {
    pub fn new(
        store: &'a Store,
        account: i64,
        limits: Limits,
        clock: std::sync::Arc<dyn Clock>,
    ) -> Self {
        Self {
            store,
            account,
            limits,
            clock,
        }
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    pub fn clock(&self) -> &dyn Clock {
        &*self.clock
    }

    /// Writes down bytes just downloaded.
    pub fn record(&self, bytes: u64) -> Result<(), StoreError> {
        if bytes == 0 {
            return Ok(());
        }
        let now = self.clock.now();
        let slot = self.limits.slot_secs();
        self.store
            .add_download_bytes(self.account, now.div_euclid(slot) * slot, bytes)?;
        self.store
            .prune_download_log(self.account, now - 2 * self.limits.window_secs)
    }

    /// Bytes counted in the last window.
    pub fn used(&self) -> Result<u64, StoreError> {
        let now = self.clock.now();
        Ok(self
            .slots(now)?
            .iter()
            .filter(|(end, _)| *end > now - self.limits.window_secs)
            .fold(0, |sum, (_, b)| sum.saturating_add(*b)))
    }

    /// The saved slots as (end of slot, bytes).
    ///
    /// A slot that starts after `now` was written while the clock was ahead of
    /// where it is now (the clock went back). Those bytes are given the time
    /// it is now, once and for good, so they count for one more window and
    /// not until the old clock time comes round again.
    fn slots(&self, now: i64) -> Result<Vec<(i64, u64)>, StoreError> {
        let slot = self.limits.slot_secs();
        self.store
            .move_later_downloads(self.account, now, now.div_euclid(slot) * slot)?;
        Ok(self
            .store
            .download_slots(self.account, now - self.limits.window_secs - slot)?
            .into_iter()
            .map(|(at, bytes)| (at + slot, bytes))
            .collect())
    }

    /// May a download start now, or when?
    pub fn status(&self) -> Result<Status, StoreError> {
        let now = self.clock.now();
        let by_limit = ready_at(
            &self.slots(now)?,
            self.limits.daily_bytes,
            self.limits.window_secs,
            now,
        );
        // A saved wait from a wrong clock is cut to the longest real wait.
        let by_backoff = self
            .store
            .backoff(self.account)?
            .map_or(0, |b| b.blocked_until)
            .min(now + BACKOFF_MAX_SECS as i64);
        let until = by_limit.max(by_backoff);
        if until <= now {
            return Ok(Status::Ready);
        }
        let reason = if by_backoff >= by_limit {
            WaitReason::Throttled
        } else {
            WaitReason::DailyLimit
        };
        Ok(Status::Wait { until, reason })
    }

    /// Gmail refused us. Returns the time before which to stay quiet.
    pub fn note_throttled(&self) -> Result<i64, StoreError> {
        let failures = self
            .store
            .backoff(self.account)?
            .map_or(0, |b| b.failures)
            .saturating_add(1);
        let secs = backoff_secs(failures);
        let blocked_until = self.clock.now() + secs as i64;
        self.store.set_backoff(
            self.account,
            Backoff {
                failures,
                blocked_until,
            },
        )?;
        log::info!("sync: throttled {failures} in a row, quiet for {secs} s");
        Ok(blocked_until)
    }

    /// A batch came through: the back-off starts over.
    pub fn note_success(&self) -> Result<(), StoreError> {
        self.store.clear_backoff(self.account)
    }
}

/// How long a wait is, as a phrase that stands alone: `in under a minute`,
/// `in about 12 min`, `in about 5 h 20 min`.
pub fn format_wait(secs: i64) -> String {
    if secs < 60 {
        return "in under a minute".into();
    }
    let minutes = (secs + 30) / 60;
    match (minutes / 60, minutes % 60) {
        (0, m) => format!("in about {m} min"),
        (h, 0) => format!("in about {h} h"),
        (h, m) => format!("in about {h} h {m} min"),
    }
}

/// The time of day of `unix` in this computer's time zone: `14:20`, or
/// `tomorrow 02:15` when it is on the next local day. `now` is the current
/// time, to tell which day is which.
pub fn format_clock(unix: i64, now: i64) -> String {
    format_clock_in(unix, now, &Local)
}

/// [`format_clock`] for any time zone. Tests use fixed offsets. A time that
/// cannot be converted, or a zone at UTC+0 (which is also what the system
/// reports when it has no time zone data at all), is written with `UTC` after
/// it, so it is never mistaken for local time.
pub fn format_clock_in<Tz: TimeZone>(unix: i64, now: i64, zone: &Tz) -> String {
    let (Some(at), Some(today)) = (
        zone.timestamp_opt(unix, 0).single(),
        zone.timestamp_opt(now, 0).single(),
    ) else {
        return format_utc(unix);
    };
    let (at_local, today_local) = (at.naive_local(), today.naive_local());
    let clock = match at_local
        .date()
        .signed_duration_since(today_local.date())
        .num_days()
    {
        0 => at_local.format("%H:%M").to_string(),
        1 => at_local.format("tomorrow %H:%M").to_string(),
        _ => at_local.format("%a %H:%M").to_string(),
    };
    if at.offset().fix().local_minus_utc() == 0 {
        format!("{clock} UTC")
    } else {
        clock
    }
}

fn format_utc(unix: i64) -> String {
    let secs = unix.rem_euclid(86_400);
    format!("{:02}:{:02} UTC", secs / 3_600, (secs % 3_600) / 60)
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;

    #[test]
    fn budget_backoff_doubles_and_stops_at_an_hour() {
        let waits: Vec<u64> = (1..=9).map(backoff_secs).collect();
        assert_eq!(waits, [30, 60, 120, 240, 480, 960, 1_920, 3_600, 3_600]);
        assert_eq!(backoff_secs(u32::MAX), 3_600);
        assert_eq!(backoff_secs(0), 30);
    }

    #[test]
    fn budget_ready_when_under_the_limit() {
        assert_eq!(ready_at(&[(1_000, 99)], 100, 86_400, 2_000), 2_000);
        assert_eq!(ready_at(&[], 100, 86_400, 2_000), 2_000);
    }

    #[test]
    fn budget_ready_when_enough_old_bytes_roll_off() {
        // 60 + 60 used of 100: the older slot must go first, and that is
        // enough to be under the limit again.
        let slots = [(1_000, 60), (5_000, 60)];
        assert_eq!(ready_at(&slots, 100, 86_400, 6_000), 1_000 + 86_400);
        // Three slots: two must roll off.
        let slots = [(1_000, 60), (2_000, 60), (3_000, 60)];
        assert_eq!(ready_at(&slots, 100, 86_400, 6_000), 2_000 + 86_400);
    }

    #[test]
    fn budget_wait_text_stands_alone() {
        assert_eq!(format_wait(0), "in under a minute");
        assert_eq!(format_wait(59), "in under a minute");
        assert_eq!(format_wait(60), "in about 1 min");
        assert_eq!(format_wait(61), "in about 1 min");
        assert_eq!(format_wait(95), "in about 2 min");
        assert_eq!(format_wait(3_600), "in about 1 h");
        assert_eq!(format_wait(5 * 3_600 + 20 * 60), "in about 5 h 20 min");
    }

    fn at(hours: i64, minutes: i64) -> i64 {
        86_400 * 20_000 + hours * 3_600 + minutes * 60
    }

    #[test]
    fn budget_clock_is_written_in_the_given_zone_with_a_tomorrow_prefix() {
        let plus5 = FixedOffset::east_opt(5 * 3_600).unwrap();
        let minus8 = FixedOffset::west_opt(8 * 3_600).unwrap();
        // 09:20 UTC is 14:20 at +5. Same local day: just the time.
        assert_eq!(format_clock_in(at(9, 20), at(9, 0), &plus5), "14:20");
        // 21:15 UTC is 02:15 the next day at +5, while "now" (08:00 UTC) is
        // still the same local day at 13:00: tomorrow.
        assert_eq!(
            format_clock_in(at(21, 15), at(8, 0), &plus5),
            "tomorrow 02:15"
        );
        // The day is the local day, not the UTC day: 03:00 UTC is 19:00 the
        // evening before at -8, and "now" is that same evening.
        assert_eq!(format_clock_in(at(3, 0), at(2, 0), &minus8), "19:00");
        // A wait of 24 hours always lands on the next local day.
        assert_eq!(
            format_clock_in(at(9, 20) + 86_400, at(9, 20), &plus5),
            "tomorrow 14:20"
        );
    }

    #[test]
    fn budget_clock_at_utc_says_so_and_a_failed_lookup_falls_back_to_utc() {
        let utc = FixedOffset::east_opt(0).unwrap();
        assert_eq!(format_clock_in(at(14, 20), at(9, 0), &utc), "14:20 UTC");
        assert_eq!(format_utc(at(14, 20)), "14:20 UTC");
        assert_eq!(format_utc(-60), "23:59 UTC");
        // A time chrono cannot represent falls back to UTC text.
        let plus5 = FixedOffset::east_opt(5 * 3_600).unwrap();
        assert!(format_clock_in(i64::MAX, 0, &plus5).ends_with(" UTC"));
    }
}
