//! Staying up to date: IDLE, renewal and reconnect (step 8b).
//!
//! One connection sits in IDLE on All Mail. When Gmail pushes a line (new
//! mail, a changed flag, mail that left) the loop waits a moment for the rest
//! of the burst, leaves IDLE and runs one catch-up pass ([`run_pass_for`]).
//! Pushed lines are only a wake-up call: they carry no labels, so the pass
//! always asks `CHANGEDSINCE`. A timed pass runs anyway every
//! [`IdleConfig::timer`], so a change Gmail did not push, or a push that got
//! lost, is found within that time.
//!
//! * A line can also arrive while no IDLE is waiting for it: during a pass or
//!   while IDLE is starting. The library queues it (or, for a changed flag,
//!   mixes it into the running fetch). Once IDLE is on, either one starts the
//!   next pass at once.
//! * An `EXPUNGE` (or `VANISHED`) in a burst makes the pass start with the full
//!   ID check, so mail that left All Mail is marked at once.
//! * IDLE is renewed before Gmail can drop it ([`IdleConfig::renew`]). A renewal
//!   is not a pass.
//! * A broken connection, a stalled one (no answer in `io_timeout`) or one that
//!   slept (the wall clock moved on much further than the program's clock, which
//!   stops while the computer is suspended) is replaced. The first pass on the
//!   new connection starts with the full ID check, because pushes sent while
//!   the connection was down are gone. Connecting is retried with a growing
//!   pause until it works; a refused login or switched-off IMAP stops the loop.
//!
//! Nothing here reads a message body or logs mail content: counts only.

use std::future::Future;
use std::time::{Duration, Instant, SystemTime};

use async_imap::Session;
use async_imap::extensions::idle::IdleResponse;
use async_imap::types::UnsolicitedResponse;
use tokio::time::{sleep, timeout};

use crate::diagnose_changes::{Shape, shape_of};
use crate::imap::ImapError;
use crate::imap::connect::Secure;
use crate::store::Store;

use super::categories;
use super::incremental::{PassKind, PassSummary, run_pass_for};
use super::initial::SyncError;
use super::pacing::Pacing;

/// Timings. The defaults are for real Gmail; tests shrink them.
#[derive(Debug, Clone)]
pub struct IdleConfig {
    /// A catch-up pass runs at least this often, pushes or not.
    pub timer: Duration,
    /// IDLE is ended and started again after this long without a pass.
    pub renew: Duration,
    /// After the first pushed line, how long it stays quiet before the pass.
    pub debounce: Duration,
    /// The longest a burst may delay the pass.
    pub max_debounce: Duration,
    /// How long IDLE start, IDLE stop and a connection may take.
    pub io_timeout: Duration,
    /// First pause between connection attempts; doubles up to `backoff_max`.
    pub backoff_start: Duration,
    pub backoff_max: Duration,
    /// If the wall clock ran this much longer than the program's own clock
    /// during one IDLE, the computer slept and the connection is dead.
    pub sleep_gap: Duration,
    /// The tabs are asked for again after this long even if nothing changed: a
    /// move between tabs may change nothing else.
    pub categories_every: Duration,
}

impl IdleConfig {
    /// The real-Gmail values, with the given timed-pass interval.
    pub fn with_timer(timer: Duration) -> Self {
        Self {
            timer,
            renew: Duration::from_secs(9 * 60),
            debounce: Duration::from_millis(1500),
            max_debounce: Duration::from_secs(10),
            io_timeout: Duration::from_secs(20),
            backoff_start: Duration::from_secs(2),
            backoff_max: Duration::from_secs(60),
            sleep_gap: Duration::from_secs(60),
            categories_every: Duration::from_secs(10 * 60),
        }
    }
}

/// What woke a pass.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Why {
    /// The first pass of the run.
    Start,
    /// The first pass on a new connection.
    Reconnect,
    /// Gmail pushed new mail or a changed flag.
    Push,
    /// Gmail pushed an EXPUNGE.
    Expunge,
    /// The timed pass.
    Timer,
}

impl Why {
    fn kind(self) -> PassKind {
        match self {
            Self::Start => PassKind::Start,
            Self::Reconnect => PassKind::Reconnect,
            Self::Expunge => PassKind::Expunge,
            Self::Push | Self::Timer => PassKind::Normal,
        }
    }
}

/// What the loop tells its caller. Counts and states only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchEvent {
    /// IDLE is on (said once after the start and after each reconnect).
    Idling,
    Pass {
        why: Why,
        summary: PassSummary,
    },
    ConnectionLost,
    /// A connection attempt failed; the next one is after this pause.
    Retrying {
        after: Duration,
    },
    Reconnected,
}

/// Why the loop ended. It only ends on errors; the caller stops it by dropping it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WatchError {
    Sync(SyncError),
    /// Gmail refused the login, or IMAP is switched off. Retrying is no use.
    Login(ImapError),
}

impl std::fmt::Display for WatchError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sync(error) => error.fmt(f),
            Self::Login(error) => error.fmt(f),
        }
    }
}

impl std::error::Error for WatchError {}

/// How an IDLE stretch ended.
enum Wake {
    /// Gmail pushed something; `true` if an EXPUNGE was among it.
    Pushed(bool),
    /// The same, for a line that arrived before IDLE was waiting.
    Missed(bool),
    /// The wait ran out (renewal or the timed pass).
    Deadline,
    /// The connection is gone, stalled or was asleep.
    Lost,
}

/// After this many passes in a row that were started by a missed line and
/// found nothing, the next missed line is not acted on. Real changes always
/// give a pass something; this only stops a server that sends a line with
/// every answer from keeping the loop busy for ever.
const MAX_EMPTY_CATCH_UPS: u32 = 3;

/// Empties the library's queue of lines nobody was waiting for. `Some` if one
/// of them was a change; `true` if an EXPUNGE was among them.
fn take_missed(queue: &async_channel::Receiver<UnsolicitedResponse>) -> Option<bool> {
    let mut missed = None;
    while let Ok(line) = queue.try_recv() {
        let gone = match line {
            UnsolicitedResponse::Exists(_) => false,
            UnsolicitedResponse::Expunge(_) => true,
            UnsolicitedResponse::Other(data) => match shape_of(data.parsed()) {
                Shape::Vanished => true,
                Shape::Fetch(_) => false,
                _ => continue,
            },
            _ => continue,
        };
        missed = Some(missed.unwrap_or(false) || gone);
    }
    missed
}

/// The word for the log. States only.
fn trigger_word(why: Why, missed: bool) -> &'static str {
    match why {
        Why::Start => "start",
        Why::Reconnect => "reconnect",
        Why::Push if missed => "push that arrived while busy",
        Why::Expunge if missed => "expunge that arrived while busy",
        Why::Push => "push",
        Why::Expunge => "expunge",
        Why::Timer => "timer",
    }
}

/// Runs until an error that retrying cannot fix. `session` is the logged-in
/// session (or `None` to connect first); it is left in place between IDLE
/// stretches so the caller can log out after stopping the loop. Dropping the
/// future stops it: the change number is only ever saved by a finished pass.
pub async fn watch<S, C, F>(
    session: &mut Option<Session<S>>,
    store: &Store,
    account_id: i64,
    pacing: &mut Pacing<'_, S>,
    config: &IdleConfig,
    mut connect: C,
    mut on_event: impl FnMut(WatchEvent),
) -> Result<(), WatchError>
where
    S: Secure,
    C: FnMut() -> F,
    F: Future<Output = Result<Session<S>, ImapError>>,
{
    let mut why = Why::Start;
    // Connection losses in a row, with no good IDLE stretch between.
    let mut losses = 0u32;
    // The pass about to run was started by a line that arrived while busy.
    let mut catching_up = false;
    let mut empty_catch_ups = 0u32;
    // When the tabs were last asked for on this connection.
    let mut categories_at: Option<Instant> = None;
    loop {
        if session.is_none() {
            if losses >= 2 {
                sleep(backoff(config, losses - 2)).await;
            }
            *session = Some(reconnect(&mut connect, config, &mut on_event).await?);
            log::info!("watch: reconnected");
            on_event(WatchEvent::Reconnected);
            why = Why::Reconnect;
            categories_at = None;
        }
        let live = session.as_mut().expect("session was just set");
        log::info!("watch: check started by {}", trigger_word(why, catching_up));
        // The pass reads everything, so older queued lines say nothing new.
        let queue = live.unsolicited_responses.clone();
        take_missed(&queue);
        let pushed_during;
        match run_pass_for(live, store, account_id, pacing, why.kind()).await {
            Ok(mut summary) => {
                let changed = summary.changed_rows > 0
                    || summary.new_found > 0
                    || summary.marked_removed > 0
                    || summary.revived > 0;
                let due = categories_at.is_none_or(|at| at.elapsed() >= config.categories_every);
                let mut lost = false;
                if changed || due {
                    match categories::refresh(live, store, account_id, &mut summary.pushed_during)
                        .await
                    {
                        Ok(moved) => summary.categories_changed = moved.unwrap_or(0),
                        Err(SyncError::Connection) => lost = true,
                        Err(error) => return Err(WatchError::Sync(error)),
                    }
                    categories_at = Some(Instant::now());
                    pacing
                        .record_traffic()
                        .map_err(|e| WatchError::Sync(e.into()))?;
                }
                pushed_during = summary.pushed_during;
                let empty = summary.changed_rows == 0
                    && summary.new_found == 0
                    && summary.marked_removed == 0;
                empty_catch_ups = if catching_up && empty {
                    empty_catch_ups + 1
                } else {
                    0
                };
                on_event(WatchEvent::Pass { why, summary });
                if lost {
                    *session = None;
                    losses += 1;
                    log::warn!("watch: connection lost while reading the tabs");
                    on_event(WatchEvent::ConnectionLost);
                    continue;
                }
            }
            Err(SyncError::Connection) => {
                *session = None;
                losses += 1;
                log::warn!("watch: connection lost during a pass");
                on_event(WatchEvent::ConnectionLost);
                continue;
            }
            Err(error) => return Err(WatchError::Sync(error)),
        }

        // Idle until the next pass is due or Gmail pushes something.
        let next_pass = Instant::now() + config.timer;
        on_event(WatchEvent::Idling);
        // Only the first IDLE after a pass looks for what the pass missed.
        let mut pass_missed = pushed_during.then_some(false);
        catching_up = false;
        loop {
            let left = next_pass.saturating_duration_since(Instant::now());
            if left.is_zero() {
                why = Why::Timer;
                break;
            }
            let taken = session.take().expect("session is in place");
            let listen = empty_catch_ups < MAX_EMPTY_CATCH_UPS;
            let (back, wake) = idle_once(
                taken,
                config,
                left.min(config.renew),
                pass_missed.take(),
                listen,
            )
            .await;
            *session = back;
            match wake {
                Wake::Lost => {
                    losses += 1;
                    log::warn!("watch: connection lost while idling");
                    on_event(WatchEvent::ConnectionLost);
                    break;
                }
                Wake::Pushed(expunge) => {
                    losses = 0;
                    why = if expunge { Why::Expunge } else { Why::Push };
                    break;
                }
                Wake::Missed(expunge) => {
                    losses = 0;
                    catching_up = true;
                    why = if expunge { Why::Expunge } else { Why::Push };
                    break;
                }
                // A renewal goes round again; the timed pass breaks out above.
                Wake::Deadline => losses = 0,
            }
        }
    }
}

/// Pause before connection try number `n` (0 is the first pause).
fn backoff(config: &IdleConfig, n: u32) -> Duration {
    let factor = 2u32.saturating_pow(n.min(16));
    config
        .backoff_start
        .saturating_mul(factor)
        .min(config.backoff_max)
}

/// Connects until it works. Gives up only when Gmail refuses the login.
async fn reconnect<S, C, F>(
    connect: &mut C,
    config: &IdleConfig,
    on_event: &mut impl FnMut(WatchEvent),
) -> Result<Session<S>, WatchError>
where
    S: Secure,
    C: FnMut() -> F,
    F: Future<Output = Result<Session<S>, ImapError>>,
{
    let mut attempt = 0;
    loop {
        match connect().await {
            Ok(session) => return Ok(session),
            Err(error @ (ImapError::WrongPassword | ImapError::ImapBlocked)) => {
                log::warn!("watch: login refused, stopping");
                return Err(WatchError::Login(error));
            }
            Err(_) => {
                let after = backoff(config, attempt);
                attempt += 1;
                log::info!("watch: connect failed, retrying in {} s", after.as_secs());
                on_event(WatchEvent::Retrying { after });
                sleep(after).await;
            }
        }
    }
}

/// Is this pushed line a reason to look at what changed?
fn is_change(shape: &Shape) -> bool {
    matches!(
        shape,
        Shape::Exists | Shape::Expunge | Shape::Vanished | Shape::Fetch(_)
    )
}

/// One IDLE stretch of at most `until`. Returns the session if it is still
/// usable. A burst of pushed lines ends the stretch `debounce` after the last
/// line (but never later than `max_debounce` after the first).
async fn idle_once<S: Secure>(
    session: Session<S>,
    config: &IdleConfig,
    until: Duration,
    pass_missed: Option<bool>,
    listen: bool,
) -> (Option<Session<S>>, Wake) {
    let queue = session.unsolicited_responses.clone();
    let mut handle = session.idle();
    match timeout(config.io_timeout, handle.init()).await {
        Ok(Ok(())) => {}
        _ => return (None, Wake::Lost),
    }
    let started = Instant::now();
    let wall_started = SystemTime::now();
    let deadline = started + until;
    // Lines that arrived during the pass or while IDLE was starting.
    let queued = take_missed(&queue);
    let missed = match (pass_missed, queued) {
        (None, None) => None,
        (a, b) => Some(a.unwrap_or(false) || b.unwrap_or(false)),
    }
    .filter(|_| listen);
    // `Some((first line at, quiet until, EXPUNGE seen))` once Gmail pushes.
    let mut burst: Option<(Instant, Instant, bool)> =
        missed.map(|gone| (started, started + config.debounce, gone));
    loop {
        let stop_at = match burst {
            Some((first, quiet, _)) => quiet.min(first + config.max_debounce),
            None => deadline,
        };
        let left = stop_at.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        // The stop source must stay alive while waiting, or the wait ends.
        let (waiting, stop) = handle.wait_with_timeout(left);
        let outcome = waiting.await;
        drop(stop);
        match outcome {
            Ok(IdleResponse::NewData(data)) => {
                let shape = shape_of(data.parsed());
                if is_change(&shape) {
                    let now = Instant::now();
                    let gone = matches!(shape, Shape::Expunge | Shape::Vanished);
                    burst = Some(match burst {
                        Some((first, _, seen)) => (first, now + config.debounce, seen || gone),
                        None => (now, now + config.debounce, gone),
                    });
                }
            }
            Ok(IdleResponse::Timeout | IdleResponse::ManualInterrupt) => break,
            Err(_) => return (None, Wake::Lost),
        }
    }
    // The program's clock stops while the computer sleeps, the wall clock does
    // not. A big difference means the connection did not survive.
    let wall = wall_started.elapsed().unwrap_or_default();
    if wall > started.elapsed() + config.sleep_gap {
        log::warn!("watch: the computer seems to have slept");
        return (None, Wake::Lost);
    }
    let wake = match burst {
        Some((_, _, expunge)) if missed.is_some() => Wake::Missed(expunge),
        Some((_, _, expunge)) => Wake::Pushed(expunge),
        None => Wake::Deadline,
    };
    match timeout(config.io_timeout, handle.done()).await {
        Ok(Ok(session)) => (Some(session), wake),
        _ => (None, Wake::Lost),
    }
}
