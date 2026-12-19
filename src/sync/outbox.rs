//! Sending the person's mail (step 19), on a thread of its own, next to the
//! thread that sends their changes.
//!
//! Only the run that holds the writer lock sends. The rule that keeps mail
//! from being lost or doubled: **the state is committed before the network
//! step and changed only after an answer, and a row is never deleted on an
//! error.** A message is claimed with one compare-and-set, so undo and a second
//! sender cannot also take it. A failure before the body went out is retried;
//! no answer after the body started makes the row `unsure`, and then Gmail is
//! asked (IMAP, All Mail, by `Message-ID`) whether the message is there:
//! found means sent; not found for [`Settings::unsure_wait`] seconds means
//! "possibly sent", and then the person decides. Nothing is resent blind.
//!
//! A queued message older than [`Settings::stale_after`] is held for the
//! person's OK, at start and on every pass. Time comes from an injected
//! [`Clock`]. Only counts, states and internal row numbers are logged.

use std::future::Future;
use std::time::Duration;

use async_imap::Session;
use async_imap::imap_proto::{MailboxDatum, Response, Status};
use tokio::time::timeout;

use super::budget::Clock;
use super::initial::list_folders;
use super::runner::Control;
use crate::compose;
use crate::imap::ImapError;
use crate::imap::connect::Secure;
use crate::smtp::{Envelope, Outcome, Report};
use crate::store::outbox::{
    Draft, GIVE_UP_SECS, STALE_AFTER_SECS, State, ToSend, UNSURE_WAIT_SECS,
};
use crate::store::queue::delay_after;
use crate::store::{Store, StoreError};

use std::sync::Arc;

/// How long one IMAP command may take to answer.
const IO_TIMEOUT: Duration = Duration::from_secs(60);
/// How often an unsure message is looked for again.
const RECHECK_SECS: i64 = 15;
/// How often old rows are cleaned out.
const PURGE_EVERY_SECS: i64 = 24 * 3600;

/// The limits the sender works by. Tests change them; nothing waits for real
/// time.
#[derive(Debug, Clone, Copy)]
pub struct Settings {
    pub unsure_wait: i64,
    pub stale_after: i64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            unsure_wait: UNSURE_WAIT_SECS,
            stale_after: STALE_AFTER_SECS,
        }
    }
}

/// Did Gmail show the message?
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Seen {
    Yes,
    No,
}

/// Sends one account's mail.
pub struct Worker<S: Secure, C, M> {
    store: Store,
    account_id: i64,
    clock: Arc<dyn Clock>,
    control: Control,
    settings: Settings,
    connect: C,
    send: M,
    started: bool,
    paused_until: i64,
    check_after: i64,
    last_purge: i64,
    _stream: std::marker::PhantomData<fn() -> S>,
}

impl<S, C, F, M, G> Worker<S, C, M>
where
    S: Secure,
    C: Fn() -> F,
    F: Future<Output = Result<Session<S>, ImapError>>,
    M: Fn(Envelope, Vec<u8>) -> G,
    G: Future<Output = Report>,
{
    /// `store` must be able to write. `connect` makes an IMAP session (for the
    /// Message-ID check); `send` sends one message by SMTP.
    pub fn new(
        store: Store,
        account_id: i64,
        clock: Arc<dyn Clock>,
        control: Control,
        settings: Settings,
        connect: C,
        send: M,
    ) -> Self {
        Self {
            store,
            account_id,
            clock,
            control,
            settings,
            connect,
            send,
            started: false,
            paused_until: 0,
            check_after: 0,
            last_purge: 0,
            _stream: std::marker::PhantomData,
        }
    }

    /// One pass. `true`: the screen should read the database again.
    pub async fn tick(&mut self) -> bool {
        match self.run().await {
            Ok(changed) => changed,
            Err(error) => {
                log::error!("outbox: database: {error}");
                false
            }
        }
    }

    async fn run(&mut self) -> Result<bool, StoreError> {
        if !self.control.has_writer() {
            return Ok(false);
        }
        let now = self.clock.now();
        let mut changed = false;
        if !self.started {
            // A row left in `sending` by a process that died: its outcome is
            // not known, so it is asked about, never resent.
            let found = self.store.outbox_recover_sending(self.account_id, now)?;
            if found > 0 {
                log::warn!("outbox: {found} message(s) were left sending; checking Gmail");
            }
            changed |= found > 0;
            self.started = true;
        }
        let held = self
            .store
            .outbox_hold_stale(self.account_id, now, self.settings.stale_after)?;
        if held > 0 {
            log::info!("outbox: {held} message(s) held for the person's answer");
        }
        changed |= held > 0;
        if now - self.last_purge >= PURGE_EVERY_SECS {
            changed |= self.store.outbox_purge(self.account_id, now)? > 0;
            self.last_purge = now;
        }
        changed |= self.check_unsure().await?;
        changed |= self.send_due().await?;
        Ok(changed)
    }

    /// Asks Gmail about every unsure message.
    async fn check_unsure(&mut self) -> Result<bool, StoreError> {
        let rows = self.store.outbox_unsure(self.account_id)?;
        if rows.is_empty() || self.clock.now() < self.check_after {
            return Ok(false);
        }
        let mut changed = false;
        let mut session = match timeout(IO_TIMEOUT, (self.connect)()).await {
            Ok(Ok(session)) => session,
            _ => {
                // Offline or refused: the message stays unsure. Never resent blind.
                self.check_after = self.clock.now() + RECHECK_SECS;
                return Ok(false);
            }
        };
        let selected = timeout(IO_TIMEOUT, async {
            let folders = list_folders(&mut session).await.ok()?;
            session.examine(&folders.all_mail).await.ok()
        })
        .await;
        if !matches!(selected, Ok(Some(_))) {
            self.check_after = self.clock.now() + RECHECK_SECS;
            return Ok(false);
        }
        for row in rows {
            let Some(id) = row.message_id.as_deref() else {
                continue;
            };
            let now = self.clock.now();
            match search_message_id(&mut session, id).await {
                Some(Seen::Yes) => {
                    log::info!("outbox: message {} found in Gmail", row.id);
                    changed |= self.store.outbox_mark_sent(row.id, now)?;
                }
                Some(Seen::No) => {
                    let since = row.unsure_since.unwrap_or(now);
                    if now - since >= self.settings.unsure_wait {
                        log::warn!("outbox: message {} not in Gmail; asking the person", row.id);
                        changed |= self.store.outbox_mark_maybe_sent(row.id, now)?;
                    }
                }
                // A failed or cut-short search says nothing.
                None => break,
            }
        }
        self.check_after = self.clock.now() + RECHECK_SECS;
        Ok(changed)
    }

    /// Sends what is due.
    async fn send_due(&mut self) -> Result<bool, StoreError> {
        let mut changed = false;
        while !self.control.is_quit() && self.clock.now() >= self.paused_until {
            let now = self.clock.now();
            let Some(job) = self.store.outbox_claim_next(self.account_id, now)? else {
                break;
            };
            changed = true;
            let envelope = match self.envelope_for(&job) {
                Some(envelope) => envelope,
                None => {
                    self.store.outbox_fail(job.id, now, "bad-address")?;
                    continue;
                }
            };
            let report = (self.send)(envelope, job.raw.clone()).await;
            let now = self.clock.now();
            match report.outcome {
                Outcome::Sent => {
                    log::info!("outbox: message {} sent", job.id);
                    self.store.outbox_mark_sent(job.id, now)?;
                }
                Outcome::RetryLater(word) => {
                    let wait = delay_after(job.attempts.saturating_add(1));
                    log::info!(
                        "outbox: message {} not sent ({}), retry in {wait} s",
                        job.id,
                        word.as_str()
                    );
                    self.store
                        .outbox_retry_later(job.id, now, wait, word.as_str())?;
                    self.paused_until = now + wait.min(60);
                    break;
                }
                Outcome::Failed(word) => {
                    log::warn!("outbox: message {} refused ({})", job.id, word.as_str());
                    self.store.outbox_fail(job.id, now, word.as_str())?;
                }
                Outcome::Unsure => {
                    log::warn!(
                        "outbox: message {} may or may not have gone; will check Gmail",
                        job.id
                    );
                    self.store.outbox_mark_unsure(job.id, now)?;
                    // The check waits a moment, so Gmail can show its copy.
                    self.check_after = now + RECHECK_SECS;
                }
            }
        }
        Ok(changed)
    }

    /// The SMTP envelope, from the stored columns and never from the message
    /// bytes: the sender is the account, the recipients are To, Cc and Bcc.
    fn envelope_for(&self, job: &ToSend) -> Option<Envelope> {
        let draft = Draft {
            to_list: job.to_list.clone(),
            cc_list: job.cc_list.clone(),
            bcc_list: job.bcc_list.clone(),
            ..Draft::blank()
        };
        let to = compose::recipients(&draft).ok()?;
        let from = self.store.first_account_email().ok().flatten()?;
        Some(Envelope { from, to })
    }

    /// Is anything still waiting on this sender (so the hidden copy stays)?
    pub fn unsent(&self) -> u32 {
        self.store
            .outbox_counts(self.account_id)
            .map(|c| c.unsent)
            .unwrap_or(0)
    }

    /// The oldest age (seconds) of a message still queued, for the give-up rule.
    pub fn oldest_wait(&self) -> i64 {
        let now = self.clock.now();
        self.store
            .outbox_list(self.account_id, &[State::Queued, State::Unsure])
            .ok()
            .and_then(|rows| rows.iter().filter_map(|r| r.queued_at).min())
            .map_or(0, |at| now - at)
    }

    /// True once messages have been failing to leave for [`GIVE_UP_SECS`].
    pub fn should_give_up(&self) -> bool {
        self.oldest_wait() >= GIVE_UP_SECS
    }
}

/// `UID SEARCH X-GM-RAW "rfc822msgid:<id>"`. `None` when the answer was not a
/// complete, successful one: it then says nothing about the message.
async fn search_message_id<S: Secure>(session: &mut Session<S>, message_id: &str) -> Option<Seen> {
    let bare = message_id
        .trim()
        .trim_start_matches('<')
        .trim_end_matches('>');
    if bare.is_empty()
        || !bare
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '@' | '-' | '_' | '+' | '='))
    {
        return None;
    }
    let id = timeout(
        IO_TIMEOUT,
        session.run_command(&format!("UID SEARCH X-GM-RAW \"rfc822msgid:{bare}\"")),
    )
    .await
    .ok()?
    .ok()?;
    let mut found = false;
    let mut answered = false;
    loop {
        let response = timeout(IO_TIMEOUT, session.read_response())
            .await
            .ok()?
            .ok()??;
        match response.parsed() {
            Response::Done { tag, status, .. } if *tag == id => {
                if !matches!(status, Status::Ok) {
                    return None;
                }
                break;
            }
            Response::MailboxData(MailboxDatum::Search(uids)) => {
                answered = true;
                found |= !uids.is_empty();
            }
            _ => {}
        }
    }
    // An OK with no search line at all says nothing.
    answered.then_some(if found { Seen::Yes } else { Seen::No })
}

/// What the thread needs.
pub struct Spawn {
    pub db_path: std::path::PathBuf,
    pub key: crate::secrets::DbKey,
    pub address: String,
    pub password: crate::secrets::AppPassword,
    pub account_id: i64,
    pub control: Control,
}

/// Starts the thread. It ends when the screen asks to quit. `changed` is
/// called when the screen should read the database again.
pub fn spawn(args: Spawn, mut changed: impl FnMut() + Send + 'static) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("outbox".into())
        .spawn(move || {
            let Spawn {
                db_path,
                key,
                address,
                password,
                account_id,
                control,
            } = args;
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    log::error!("outbox: no runtime: {error}");
                    return;
                }
            };
            let counter = crate::imap::connect::ByteCounter::new();
            let connect =
                || crate::imap::connect::connect_gmail_counted(&address, &password, &counter);
            let send = |envelope: Envelope, raw: Vec<u8>| {
                let (address, password) = (address.clone(), password.clone());
                async move {
                    crate::smtp::send_to_gmail(
                        &address,
                        &password,
                        &envelope,
                        &raw,
                        crate::smtp::Timeouts::default(),
                    )
                    .await
                }
            };
            let mut worker = None;
            while !control.is_quit() {
                if worker.is_none() && control.has_writer() {
                    match Store::open(&db_path, &key) {
                        Ok(store) => {
                            worker = Some(Worker::new(
                                store,
                                account_id,
                                Arc::new(super::budget::SystemClock),
                                control.clone(),
                                Settings::default(),
                                &connect,
                                &send,
                            ));
                        }
                        Err(error) => log::error!("outbox: database: {error}"),
                    }
                }
                if let Some(worker) = &mut worker
                    && runtime.block_on(worker.tick())
                {
                    changed();
                }
                // Wake early when the screen has just queued something.
                for _ in 0..20 {
                    if control.is_quit() || control.take_outbox_wake() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        })
        .map(|_| ())
}
