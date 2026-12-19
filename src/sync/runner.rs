//! Sync in the background, for the screen (step 9).
//!
//! The screen and the sync run on two threads with two database connections.
//! This thread owns the writing one: it connects, finishes the first download
//! if it is not finished, then watches for changes (steps 6 to 8). It tells
//! the screen what is going on through a channel. Messages carry states and
//! counts only, never mail. It never gives up on its own after losing the
//! network, but it stops at once when Gmail refuses the login (a wrong
//! password tried again and again can lock the account).

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::Sender;
use std::time::Duration;

use async_imap::Session;
use tokio::time::sleep;

use super::budget::{Budget, Clock, Limits};
use super::idle::{IdleConfig, WatchError, WatchEvent, watch};
use super::initial::{Progress, SyncError, initial_sync};
use super::pacing::{Pacing, Reconnect, Wait};
use crate::imap::ImapError;
use crate::imap::connect::{ByteCounter, Secure};
use crate::lock::{LockError, Who, WriterLock};
use crate::store::Store;

/// What the screen shows about the sync.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncStatus {
    /// Connecting to Gmail.
    Starting,
    /// No connection. Saved mail is still shown. `retry_in` is in seconds.
    Offline { retry_in: Option<u64> },
    /// The first download is running.
    Saving { done: u32, total: u32, skipped: u32 },
    /// The first download waits for the daily limit.
    Waiting(Wait),
    /// Everything is saved and the app watches for changes.
    UpToDate,
    /// Something that retrying will not fix. Plain words, no mail.
    Error(String),
    /// Not syncing on purpose (another program writes the database).
    NotSyncing(String),
}

/// What the sync thread sends to the screen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncMsg {
    Status(SyncStatus),
    /// Mail was saved or changed: read the list again.
    Changed,
    /// The thread has ended (also after a crash).
    Ended,
    /// A restore from Trash has ended for this message (restored, or found
    /// nowhere). Sent before the change leaves the queue.
    Restored(u64),
}

/// Flags the screen sets and the sync thread reads.
#[derive(Debug, Clone, Default)]
pub struct Control {
    quit: Arc<AtomicBool>,
    retry: Arc<AtomicBool>,
    writer: Arc<AtomicBool>,
    /// Gmail refused the login.
    refused: Arc<AtomicBool>,
    /// `r` for the thread that sends changes.
    actions_retry: Arc<AtomicBool>,
    /// The screen queued mail: the thread that sends it should look now.
    outbox_wake: Arc<AtomicBool>,
}

impl Control {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn quit(&self) {
        self.quit.store(true, Ordering::SeqCst);
    }

    pub fn is_quit(&self) -> bool {
        self.quit.load(Ordering::SeqCst)
    }

    /// Says that this run holds the writer lock.
    pub fn set_writer(&self) {
        self.writer.store(true, Ordering::SeqCst);
    }

    pub fn has_writer(&self) -> bool {
        self.writer.load(Ordering::SeqCst)
    }

    /// Asks for a new connection attempt now.
    pub fn retry_now(&self) {
        self.retry.store(true, Ordering::SeqCst);
        self.actions_retry.store(true, Ordering::SeqCst);
    }

    /// Says whether Gmail refused the login, so nothing can be sent.
    pub fn set_refused(&self, refused: bool) {
        self.refused.store(refused, Ordering::SeqCst);
    }

    pub fn is_refused(&self) -> bool {
        self.refused.load(Ordering::SeqCst)
    }

    /// Asks the outbox sender to look now.
    pub fn wake_outbox(&self) {
        self.outbox_wake.store(true, Ordering::SeqCst);
    }

    pub(crate) fn take_outbox_wake(&self) -> bool {
        self.outbox_wake.swap(false, Ordering::SeqCst)
    }

    pub(crate) fn take_actions_retry(&self) -> bool {
        self.actions_retry.swap(false, Ordering::SeqCst)
    }

    fn take_retry(&self) -> bool {
        self.retry.swap(false, Ordering::SeqCst)
    }
}

/// Pauses between connection attempts, then the last one for ever.
pub fn default_backoff() -> Vec<Duration> {
    [5, 15, 60, 300].map(Duration::from_secs).to_vec()
}

pub struct Ctx<'a> {
    pub store: &'a Store,
    pub account_id: i64,
    pub limits: Limits,
    pub clock: Arc<dyn Clock>,
    pub counter: ByteCounter,
    pub config: IdleConfig,
    pub control: Control,
    pub tx: Sender<SyncMsg>,
    pub backoff: Vec<Duration>,
}

impl Ctx<'_> {
    fn send(&self, msg: SyncMsg) {
        // The screen may be gone already.
        let _ = self.tx.send(msg);
    }

    fn status(&self, status: SyncStatus) {
        self.send(SyncMsg::Status(status));
    }
}

/// Resolves when the screen asks to quit.
async fn quit_asked(control: &Control) {
    while !control.is_quit() {
        sleep(Duration::from_millis(50)).await;
    }
}

/// Sleeps `pause`, or less if the screen asks to retry or quit. `false`: quit.
async fn pause_or_wake(control: &Control, pause: Duration) -> bool {
    let end = tokio::time::Instant::now() + pause;
    while tokio::time::Instant::now() < end {
        if control.is_quit() {
            return false;
        }
        if control.take_retry() {
            return true;
        }
        sleep(Duration::from_millis(50)).await;
    }
    !control.is_quit()
}

/// After an error that retrying will not fix: waits for a manual retry (`true`)
/// or for quit (`false`). Never connects by itself.
async fn park(control: &Control) -> bool {
    loop {
        if control.is_quit() {
            return false;
        }
        if control.take_retry() {
            return true;
        }
        sleep(Duration::from_millis(50)).await;
    }
}

fn is_final(error: ImapError) -> bool {
    matches!(error, ImapError::WrongPassword | ImapError::ImapBlocked)
}

/// Runs until the screen asks to quit. `connect` makes a logged-in session
/// that counts its bytes into `ctx.counter`.
pub async fn run<S, C, F>(ctx: &Ctx<'_>, connect: C)
where
    S: Secure,
    C: Fn() -> F,
    F: Future<Output = Result<Session<S>, ImapError>>,
{
    let mut failures = 0usize;
    loop {
        if ctx.control.is_quit() {
            return;
        }
        ctx.status(SyncStatus::Starting);
        let attempt = tokio::select! {
            result = connect() => result,
            () = quit_asked(&ctx.control) => return,
        };
        let session = match attempt {
            Ok(session) => {
                ctx.control.set_refused(false);
                failures = 0;
                session
            }
            Err(error) if is_final(error) => {
                log::warn!("ui sync: login refused");
                ctx.control.set_refused(true);
                ctx.status(SyncStatus::Error(error.to_string()));
                if park(&ctx.control).await {
                    continue;
                }
                return;
            }
            Err(error) => {
                log::warn!("ui sync: connect failed: {error:?}");
                let pause = ctx
                    .backoff
                    .get(failures)
                    .or(ctx.backoff.last())
                    .copied()
                    .unwrap_or(Duration::from_secs(300));
                failures += 1;
                ctx.status(SyncStatus::Offline {
                    retry_in: Some(pause.as_secs()),
                });
                if !pause_or_wake(&ctx.control, pause).await {
                    return;
                }
                continue;
            }
        };
        match connected(ctx, session, &connect).await {
            End::Quit => return,
            End::Reconnect => {
                ctx.status(SyncStatus::Offline { retry_in: None });
                let short = ctx
                    .backoff
                    .first()
                    .copied()
                    .unwrap_or(Duration::from_secs(1));
                if !pause_or_wake(&ctx.control, Duration::from_secs(1).min(short)).await {
                    return;
                }
            }
            End::Stopped => {
                if !park(&ctx.control).await {
                    return;
                }
            }
        }
    }
}

enum End {
    Quit,
    /// The connection broke: connect again.
    Reconnect,
    /// An error was shown that retrying alone will not fix.
    Stopped,
}

async fn connected<S, C, F>(ctx: &Ctx<'_>, session: Session<S>, connect: &C) -> End
where
    S: Secure,
    C: Fn() -> F,
    F: Future<Output = Result<Session<S>, ImapError>>,
{
    let mut pacing = Pacing::new(
        Budget::new(
            ctx.store,
            ctx.account_id,
            ctx.limits.clone(),
            ctx.clock.clone(),
        ),
        ctx.counter.clone(),
        |wait: &Wait| ctx.status(SyncStatus::Waiting(*wait)),
        || -> Reconnect<'_, S> { Box::pin(async { connect().await.ok() }) },
    );
    let mut holder = Some(session);
    let complete = ctx
        .store
        .sync_progress(ctx.account_id)
        .ok()
        .flatten()
        .is_some_and(|p| p.complete);
    if !complete {
        let live = holder.as_mut().expect("just set");
        let mut on_progress = |p: Progress| {
            ctx.status(SyncStatus::Saving {
                done: p.done,
                total: p.total,
                skipped: p.skipped,
            });
            ctx.send(SyncMsg::Changed);
        };
        let outcome = tokio::select! {
            outcome = initial_sync(live, ctx.store, ctx.account_id, &mut pacing, &mut on_progress) => Some(outcome),
            () = quit_asked(&ctx.control) => None,
        };
        match outcome {
            None => {
                logout_quietly(&mut holder).await;
                return End::Quit;
            }
            Some(Ok(_)) => ctx.send(SyncMsg::Changed),
            Some(Err(SyncError::Connection)) => return End::Reconnect,
            Some(Err(error)) => {
                log::warn!("ui sync: first download stopped: {error}");
                ctx.status(SyncStatus::Error(format!(
                    "Downloading stopped: {error} Press r to try again."
                )));
                return End::Stopped;
            }
        }
    }
    let outcome = tokio::select! {
        outcome = watch(
            &mut holder,
            ctx.store,
            ctx.account_id,
            &mut pacing,
            &ctx.config,
            connect,
            |event| on_watch_event(ctx, &event),
        ) => Some(outcome),
        () = quit_asked(&ctx.control) => None,
    };
    drop(pacing);
    match outcome {
        None => {
            logout_quietly(&mut holder).await;
            End::Quit
        }
        Some(Ok(())) => End::Reconnect,
        Some(Err(error)) => {
            log::warn!("ui sync: watching stopped: {error}");
            let text = match error {
                WatchError::Login(error) => {
                    ctx.control.set_refused(true);
                    error.to_string()
                }
                WatchError::Sync(error) => {
                    format!("Watching stopped: {error} Press r to try again.")
                }
            };
            ctx.status(SyncStatus::Error(text));
            End::Stopped
        }
    }
}

fn on_watch_event(ctx: &Ctx<'_>, event: &WatchEvent) {
    match event {
        WatchEvent::Idling => ctx.status(SyncStatus::UpToDate),
        WatchEvent::Pass { summary, .. } => {
            let mail = summary.saved + summary.updated + summary.revived + summary.marked_removed;
            if mail + summary.categories_changed > 0 || summary.labels_changed {
                ctx.send(SyncMsg::Changed);
            }
        }
        WatchEvent::ConnectionLost => ctx.status(SyncStatus::Offline { retry_in: None }),
        WatchEvent::Retrying { after } => ctx.status(SyncStatus::Offline {
            retry_in: Some(after.as_secs()),
        }),
        WatchEvent::Reconnected => ctx.status(SyncStatus::Starting),
    }
}

/// Ends the session politely, but never waits long for a stalled network.
async fn logout_quietly<S: Secure>(holder: &mut Option<Session<S>>) {
    if let Some(mut session) = holder.take() {
        let _ = tokio::time::timeout(Duration::from_secs(2), session.logout()).await;
    }
}

/// Everything the sync thread needs that cannot be shared with the screen.
pub struct Spawn {
    pub db_path: std::path::PathBuf,
    pub key: crate::secrets::DbKey,
    pub address: String,
    pub password: crate::secrets::AppPassword,
    pub account_id: i64,
    pub limits: Limits,
    pub interval: Duration,
    /// The data folder, where the writer lock is.
    pub dir: std::path::PathBuf,
    /// Held until the thread ends: one writer at a time. `None`: another run
    /// has it, so the thread waits for it first.
    pub lock: Option<crate::lock::WriterLock>,
}

/// Tells the screen the thread is over, also when it panics.
struct EndGuard(Sender<SyncMsg>);

impl Drop for EndGuard {
    fn drop(&mut self) {
        let _ = self.0.send(SyncMsg::Ended);
    }
}

/// Waits for another run to give up the writer lock, telling the screen who
/// has it. `r` looks again at once. `None`: the screen quit, or the lock
/// cannot be used at all.
pub fn wait_for_lock(
    dir: &std::path::Path,
    control: &Control,
    tx: &Sender<SyncMsg>,
    every: Duration,
) -> Option<WriterLock> {
    let mut said = None;
    loop {
        if control.is_quit() {
            return None;
        }
        let (text, give_up) = match WriterLock::acquire(dir, Who::Sync) {
            Ok(lock) => return Some(lock),
            Err(error @ LockError::Busy { .. }) => {
                (format!("{error} Syncing starts when it is free."), false)
            }
            Err(error) => (error.to_string(), true),
        };
        if said.as_ref() != Some(&text) {
            let _ = tx.send(SyncMsg::Status(SyncStatus::NotSyncing(text.clone())));
            said = Some(text);
        }
        if give_up {
            return None;
        }
        let end = std::time::Instant::now() + every;
        while std::time::Instant::now() < end && !control.is_quit() && !control.take_retry() {
            std::thread::sleep(Duration::from_millis(50));
        }
    }
}

/// Starts the sync thread. It owns its own database connection and its own
/// runtime.
pub fn spawn(
    args: Spawn,
    control: Control,
    tx: Sender<SyncMsg>,
) -> std::io::Result<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("sync".into())
        .spawn(move || {
            let _end = EndGuard(tx.clone());
            let Spawn {
                db_path,
                key,
                address,
                password,
                account_id,
                limits,
                interval,
                dir,
                lock,
            } = args;
            let _lock = match lock {
                Some(lock) => lock,
                None => match wait_for_lock(&dir, &control, &tx, Duration::from_secs(2)) {
                    Some(lock) => lock,
                    None => {
                        // Stay until quit, so the screen keeps the reason.
                        while !control.is_quit() {
                            std::thread::sleep(Duration::from_millis(50));
                        }
                        return;
                    }
                },
            };
            control.set_writer();
            let store = match Store::open(&db_path, &key) {
                Ok(store) => store,
                Err(error) => {
                    log::error!("ui sync: could not open the database: {error}");
                    let _ = tx.send(SyncMsg::Status(SyncStatus::Error(
                        "The sync could not open the database.".into(),
                    )));
                    return;
                }
            };
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    log::error!("ui sync: no runtime: {error}");
                    return;
                }
            };
            let counter = ByteCounter::new();
            let ctx = Ctx {
                store: &store,
                account_id,
                limits,
                clock: Arc::new(super::budget::SystemClock),
                counter: counter.clone(),
                config: IdleConfig::with_timer(interval),
                control,
                tx: tx.clone(),
                backoff: default_backoff(),
            };
            runtime.block_on(run(&ctx, || {
                crate::imap::connect::connect_gmail_counted(&address, &password, &counter)
            }));
            log::info!("ui sync: ended");
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_sync_starts_once_the_lock_is_free() {
        let dir = std::env::temp_dir().join(format!("tg-wait-lock-{}", std::process::id()));
        let held = WriterLock::acquire(&dir, Who::Watch).unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = {
            let dir = dir.clone();
            std::thread::spawn(move || {
                wait_for_lock(&dir, &Control::new(), &tx, Duration::from_millis(20))
            })
        };
        let said = rx.recv_timeout(Duration::from_secs(5)).unwrap();
        let SyncMsg::Status(SyncStatus::NotSyncing(text)) = said else {
            panic!("{said:?}");
        };
        assert!(text.contains("`tmail watch` (process "), "{text}");
        assert!(text.ends_with("Syncing starts when it is free."), "{text}");
        drop(held);
        assert!(waiter.join().unwrap().is_some());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
