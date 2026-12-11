//! Keeping a download inside the daily budget: what to count, when to wait,
//! and how to stay connected while waiting.
//!
//! A wait can last hours. Every few minutes it sends NOOP, which keeps Gmail
//! from closing the session and shows if it is already closed. A dead session
//! is replaced through the `reconnect` the caller gave. The caller decides what
//! to show: [`Pacing`] only reports each wait through `on_wait`, with numbers
//! and no mail. Nothing here knows about a screen, so the same code can run
//! inside the app or in a background program.

use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use async_imap::Session;

use super::budget::{Budget, KEEPALIVE_SECS, Status, WaitReason};
use super::initial::SyncError;
use crate::imap::connect::{ByteCounter, Secure};
use crate::store::StoreError;

/// How long a keep-alive NOOP may take before the session counts as dead.
const NOOP_TIMEOUT: Duration = Duration::from_secs(20);

/// What a wait looks like from outside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Wait {
    pub reason: WaitReason,
    /// Unix seconds when the download tries again.
    pub until: i64,
    /// Unix seconds when the wait began.
    pub now: i64,
    /// Messages of the whole mailbox saved so far, and how many there will be
    /// when this run ends (see `Progress`).
    pub done: u32,
    pub total: u32,
}

/// A new, logged-in session, or `None` if there was none to be had.
pub type Reconnect<'a, S> = Pin<Box<dyn Future<Output = Option<Session<S>>> + 'a>>;

pub struct Pacing<'a, S: Secure> {
    pub budget: Budget<'a>,
    /// Counts the bytes the session reads. The session's stream must have been
    /// made with this counter.
    pub counter: ByteCounter,
    /// Called once at the start of every wait.
    pub on_wait: Box<dyn FnMut(&Wait) + 'a>,
    /// Called when the session died during a wait. The session it gives must
    /// count into the same `counter`.
    pub reconnect: Box<dyn FnMut() -> Reconnect<'a, S> + 'a>,
}

impl<'a, S: Secure> Pacing<'a, S> {
    pub fn new(
        budget: Budget<'a>,
        counter: ByteCounter,
        on_wait: impl FnMut(&Wait) + 'a,
        reconnect: impl FnMut() -> Reconnect<'a, S> + 'a,
    ) -> Self {
        Self {
            budget,
            counter,
            on_wait: Box::new(on_wait),
            reconnect: Box::new(reconnect),
        }
    }

    /// Adds the bytes read since the last call to the budget.
    pub fn record_traffic(&self) -> Result<(), StoreError> {
        self.budget.record(self.counter.take())
    }

    /// The batch size to use instead of the normal one, if any.
    pub fn batch_size(&self) -> Option<usize> {
        self.budget.limits().batch_size
    }

    /// Returns when a download may start. If the budget is spent or Gmail
    /// asked us to slow down, waits first, in pieces of at most
    /// [`KEEPALIVE_SECS`]. Returns `true` if the session was replaced, so the
    /// caller must select its folder again.
    pub async fn wait_until_ready(
        &mut self,
        session: &mut Session<S>,
        done: u32,
        total: u32,
    ) -> Result<bool, SyncError> {
        let first = self.budget.status()?;
        let Status::Wait { until, reason } = first else {
            return Ok(false);
        };
        let began = self.budget.clock().now();
        log::info!(
            "sync: waiting {} s ({reason:?}), {done} of {total} saved",
            until - began
        );
        (self.on_wait)(&Wait {
            reason,
            until,
            now: began,
            done,
            total,
        });
        let (mut alive, mut replaced) = (true, false);
        loop {
            let left = until - self.budget.clock().now();
            if left <= 0 {
                break;
            }
            let piece = u64::try_from(left).unwrap_or(1).min(KEEPALIVE_SECS);
            self.budget.clock().sleep(piece).await;
            if self.budget.clock().now() >= until {
                break;
            }
            self.keep_alive(session, &mut alive, &mut replaced).await;
        }
        // The last piece may have ended long after the last NOOP.
        self.keep_alive(session, &mut alive, &mut replaced).await;
        if !alive {
            log::warn!("sync: the session did not come back after a wait");
            return Err(SyncError::Connection);
        }
        self.record_traffic()?;
        Ok(replaced)
    }

    /// One NOOP. If it fails, tries to get a new session.
    async fn keep_alive(
        &mut self,
        session: &mut Session<S>,
        alive: &mut bool,
        replaced: &mut bool,
    ) {
        if *alive {
            let answer = tokio::time::timeout(NOOP_TIMEOUT, session.noop()).await;
            if !matches!(answer, Ok(Ok(()))) {
                log::info!("sync: the session died during a wait");
                *alive = false;
            }
        }
        if !*alive && let Some(fresh) = (self.reconnect)().await {
            log::info!("sync: reconnected after a wait");
            *session = fresh;
            *alive = true;
            *replaced = true;
        }
    }
}
