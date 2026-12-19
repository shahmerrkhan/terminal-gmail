//! Sending the person's changes to Gmail (steps 13 and 14), on a thread and a
//! connection of its own.
//!
//! Only the run that holds the writer lock sends. It looks at the queue every
//! second (so it also finds another window's changes) and connects only when
//! something is due. All Mail is found by `\All` and Trash by `\Trash`. A
//! message is found by X-GM-MSGID: the saved UID is only a hint and every
//! answer is checked.
//!
//! A restore (step 14b) is the one change made outside All Mail: it selects
//! Trash, moves the message to the Inbox, selects All Mail again and checks the
//! Inbox label. A connection that failed anywhere in that is dropped, so a later
//! change can never be made in Trash. Nothing here ever expunges or deletes.
//!
//! The library hides a refused STORE, so the tagged reply is read here and the
//! message is then read back. Every command is safe to repeat: a lost reply or
//! a crash just sends it again. A refusal (Gmail said no, or OK but nothing
//! changed) is counted and tried again later; being offline, a lost connection
//! or a limit is not. Nothing is ever dropped unless Gmail answers that the
//! message is gone. Only counts, kinds and internal row numbers are logged.
//!
//! A label change is sent only if a fresh, complete `LIST` names the label:
//! storing an unknown name would likely make it again. Otherwise the change is
//! kept as failed for the screen to show.

use std::future::Future;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use async_imap::Session;
use async_imap::imap_proto::{MailboxDatum, Response, Status};
use futures_util::StreamExt;
use tokio::time::timeout;

use super::budget::{Budget, Clock, Limits, SystemClock};
use super::initial::{Folders, flags_of, labels_of, list_folders};
use super::runner::Control;
use crate::imap::ImapError;
use crate::imap::connect::{ByteCounter, Secure, connect_gmail_counted};
use crate::secrets::{AppPassword, DbKey};
use crate::store::conversation::is_inbox;
use crate::store::labels::unescape;
use crate::store::messages::flag;
use crate::store::queue::{Change, Done, Queued};
use crate::store::{Store, StoreError};

/// How long one command may take to answer.
const IO_TIMEOUT: Duration = Duration::from_secs(60);
/// Pauses (seconds) after a failed connection, then the last one.
const PAUSES: [i64; 4] = [5, 15, 30, 60];

/// Why a change could not be sent this time.
enum Trouble {
    /// Gmail answered no, or nothing changed.
    Refused,
    /// No connection, a lost one, or a limit. Not counted.
    Later,
    /// Gmail refused the login.
    SignIn,
    Store(StoreError),
}

impl From<StoreError> for Trouble {
    fn from(error: StoreError) -> Self {
        Self::Store(error)
    }
}

/// The selected All Mail folder, and the Trash and Spam folders' names.
struct Live<S: Secure> {
    session: Session<S>,
    all_mail: String,
    trash: Option<String>,
    spam: Option<String>,
}

/// Sends one account's changes over one connection, kept between them.
pub struct Worker<S: Secure, C> {
    store: Store,
    account_id: i64,
    limits: Limits,
    clock: Arc<dyn Clock>,
    counter: ByteCounter,
    control: Control,
    connect: C,
    live: Option<Live<S>>,
    /// Gmail refused the login: no more tries until the person asks.
    refused: bool,
    failures: usize,
    paused_until: i64,
    /// The queue as last seen: how many, and the newest number.
    seen: (u32, i64),
    /// Told the Gmail ID of each message a restore ended for (restored, or
    /// found nowhere), before its row leaves the queue.
    on_restored: Box<dyn FnMut(u64) + Send>,
}

impl<S, C, F> Worker<S, C>
where
    S: Secure,
    C: Fn() -> F,
    F: Future<Output = Result<Session<S>, ImapError>>,
{
    /// `store` must be able to write, and `connect` must give a session that
    /// counts its bytes into `counter`.
    pub fn new(
        store: Store,
        account_id: i64,
        limits: Limits,
        clock: Arc<dyn Clock>,
        counter: ByteCounter,
        control: Control,
        connect: C,
    ) -> Self {
        Self {
            store,
            account_id,
            limits,
            clock,
            counter,
            control,
            connect,
            live: None,
            refused: false,
            failures: 0,
            paused_until: 0,
            seen: (0, 0),
            on_restored: Box::new(|_| {}),
        }
    }

    /// Sets who is told when a restore has ended for a message. It is called
    /// before the change leaves the queue, so the screen never sees the row
    /// vanish without having been told why.
    pub fn report_restored(&mut self, report: impl FnMut(u64) + Send + 'static) {
        self.on_restored = Box::new(report);
    }

    /// Sends what is due. `true`: the screen should read the database again.
    pub async fn tick(&mut self) -> bool {
        match self.run_queue().await {
            Ok(changed) => changed,
            Err(error) => {
                log::error!("actions: database: {error}");
                false
            }
        }
    }

    async fn run_queue(&mut self) -> Result<bool, StoreError> {
        if !self.control.has_writer() {
            return Ok(false);
        }
        if self.control.take_actions_retry() {
            self.refused = false;
            self.control.set_refused(false);
            self.failures = 0;
            self.paused_until = 0;
            self.store.retry_changes(self.account_id)?;
        }
        let waiting = self.store.waiting_changes(self.account_id)?;
        let mut changed = waiting != self.seen;
        self.seen = waiting;
        if waiting.0 == 0 {
            return Ok(changed);
        }
        if self.refused || self.control.is_refused() {
            return Ok(self.store.hold_changes(self.account_id)? || changed);
        }
        while !self.control.is_quit() && self.clock.now() >= self.paused_until {
            let Some(queued) = self.store.next_change(self.account_id, self.clock.now())? else {
                break;
            };
            let result = self.send(&queued).await;
            self.record();
            match result {
                Ok(done) => {
                    self.failures = 0;
                    if matches!(done, Done::Restored | Done::NotRestorable) {
                        (self.on_restored)(queued.msgid);
                    }
                    self.store
                        .finish_change(self.account_id, &queued, &done, self.clock.now())?;
                }
                Err(Trouble::Refused) => {
                    log::warn!("actions: change {} was refused", queued.id);
                    self.failures = 0;
                    self.store.refuse_change(queued.id, self.clock.now())?;
                }
                Err(Trouble::Later) => {
                    self.live = None;
                    let pause = PAUSES[self.failures.min(PAUSES.len() - 1)];
                    self.failures += 1;
                    self.paused_until = self.clock.now() + pause;
                    log::info!("actions: could not send, trying again in {pause} s");
                    break;
                }
                Err(Trouble::SignIn) => {
                    log::warn!("actions: login refused");
                    self.live = None;
                    self.refused = true;
                    // So the screen marks what is pressed from now on.
                    self.control.set_refused(true);
                    self.store.hold_changes(self.account_id)?;
                    changed = true;
                    break;
                }
                Err(Trouble::Store(error)) => return Err(error),
            }
            changed = true;
        }
        self.seen = self.store.waiting_changes(self.account_id)?;
        Ok(changed)
    }

    /// Counts what was read. Changes are sent even when the day's download
    /// budget is used up.
    fn record(&self) {
        let budget = Budget::new(
            &self.store,
            self.account_id,
            self.limits.clone(),
            self.clock.clone(),
        );
        if budget.record(self.counter.take()).is_err() {
            log::warn!("actions: could not count the download");
        }
    }

    async fn open(&mut self) -> Result<Live<S>, Trouble> {
        let mut session = match timeout(IO_TIMEOUT, (self.connect)()).await {
            Ok(Ok(session)) => session,
            Ok(Err(ImapError::WrongPassword | ImapError::ImapBlocked)) => {
                return Err(Trouble::SignIn);
            }
            _ => return Err(Trouble::Later),
        };
        let selected = async {
            let folders = list_folders(&mut session)
                .await
                .map_err(|_| Trouble::Later)?;
            // SELECT, not EXAMINE: this connection is here to change things.
            session
                .select(&folders.all_mail)
                .await
                .map_err(|_| Trouble::Later)?;
            Ok::<_, Trouble>(folders)
        };
        let Folders {
            all_mail,
            trash,
            spam,
            ..
        } = timeout(IO_TIMEOUT, selected)
            .await
            .map_err(|_| Trouble::Later)??;
        Ok(Live {
            session,
            all_mail,
            trash,
            spam,
        })
    }

    async fn send(&mut self, queued: &Queued) -> Result<Done, Trouble> {
        // A connection that sat unused may be dead, or not know of new mail:
        // "gone" and a failure are believed only from a fresh one.
        if let Some(mut live) = self.live.take() {
            match apply(&mut live, queued).await {
                Ok(Done::Gone) | Err(Trouble::Later) => {}
                other => {
                    // A restore that failed may have left the connection in
                    // Trash: it is never kept.
                    if !(restores(&queued.change) && other.is_err()) {
                        self.live = Some(live);
                    }
                    return other;
                }
            }
        }
        let mut live = self.open().await?;
        let result = apply(&mut live, queued).await;
        let unusable =
            matches!(result, Err(Trouble::Later)) || (restores(&queued.change) && result.is_err());
        if !unusable {
            self.live = Some(live);
        }
        // A message to be moved that has left All Mail is where it should be.
        // A message to be restored that is in neither folder cannot be.
        match result {
            Ok(Done::Gone) if moves(&queued.change) => Ok(Done::Trashed),
            Ok(Done::Gone) if restores(&queued.change) => Ok(Done::NotRestorable),
            other => other,
        }
    }
}

/// Does the change take the message out of All Mail?
fn moves(change: &Change) -> bool {
    matches!(change, Change::Trash | Change::Spam)
}

/// Is the change a restore from Trash?
fn restores(change: &Change) -> bool {
    matches!(change, Change::Restore)
}

/// A name as an IMAP quoted string. Control characters are refused.
fn quoted(name: &str) -> Result<String, Trouble> {
    if name.chars().any(char::is_control) {
        return Err(Trouble::Refused);
    }
    Ok(format!(
        "\"{}\"",
        name.replace('\\', "\\\\").replace('"', "\\\"")
    ))
}

/// Finds the message, sends the change and reads the message back.
async fn apply<S: Secure>(live: &mut Live<S>, queued: &Queued) -> Result<Done, Trouble> {
    if restores(&queued.change) {
        return restore(live, queued).await;
    }
    let session = &mut live.session;
    let Some(uid) = find(session, queued).await? else {
        return Ok(Done::Gone);
    };
    if let Change::Label { name, .. } = &queued.change {
        // A refused or cut short LIST says nothing about the label.
        let folders = timeout(IO_TIMEOUT, list_folders(session))
            .await
            .map_err(|_| Trouble::Later)?
            .map_err(|_| Trouble::Later)?;
        if !folders
            .labels
            .iter()
            .any(|l| l.selectable && l.name == *name)
        {
            return Ok(Done::NoLabel);
        }
    }
    let text = match &queued.change {
        Change::Read(true) => format!("UID STORE {uid} +FLAGS (\\Seen)"),
        Change::Read(false) => format!("UID STORE {uid} -FLAGS (\\Seen)"),
        Change::Star(true) => format!("UID STORE {uid} +FLAGS (\\Flagged)"),
        Change::Star(false) => format!("UID STORE {uid} -FLAGS (\\Flagged)"),
        Change::Archive => format!("UID STORE {uid} -X-GM-LABELS (\\Inbox)"),
        Change::Label { name, on } => {
            let sign = if *on { '+' } else { '-' };
            format!("UID STORE {uid} {sign}X-GM-LABELS ({})", quoted(name)?)
        }
        Change::Restore => return Err(Trouble::Refused),
        Change::Trash | Change::Spam => {
            let folder = match queued.change {
                Change::Spam => &live.spam,
                _ => &live.trash,
            };
            // No such folder over IMAP (a Gmail setting): it cannot be done.
            let folder = folder.as_deref().ok_or(Trouble::Refused)?;
            format!("UID MOVE {uid} {}", quoted(folder)?)
        }
    };
    command(session, &text, |_| {}).await?;
    if moves(&queued.change) {
        return match search(session, queued.msgid).await? {
            None => Ok(Done::Trashed),
            Some(_) => Err(Trouble::Refused),
        };
    }

    let (flags, labels) = read_back(session, uid, queued.msgid).await?;
    let changed = match &queued.change {
        Change::Read(on) => (flags & flag::SEEN != 0) == *on,
        Change::Star(on) => (flags & flag::FLAGGED != 0) == *on,
        Change::Archive => !labels.lines().any(is_inbox),
        Change::Label { name, on } => labels.lines().any(|l| unescape(l) == *name) == *on,
        Change::Trash | Change::Spam | Change::Restore => false,
    };
    if changed {
        Ok(Done::Accepted { flags, labels, uid })
    } else {
        Err(Trouble::Refused)
    }
}

/// Reads the flags and labels of the message at `uid`, checking its ID. No
/// answer about it: it may have just left, and the next try finds out.
async fn read_back<S: Secure>(
    session: &mut Session<S>,
    uid: u32,
    msgid: u64,
) -> Result<(i64, String), Trouble> {
    let mut seen = None;
    {
        let read = session.uid_fetch(uid.to_string(), "(X-GM-MSGID FLAGS X-GM-LABELS)");
        let stream = timeout(IO_TIMEOUT, read)
            .await
            .map_err(|_| Trouble::Later)?
            .map_err(|_| Trouble::Later)?;
        let mut stream = pin!(stream);
        while let Some(item) = timeout(IO_TIMEOUT, stream.next())
            .await
            .map_err(|_| Trouble::Later)?
        {
            let fetch = item.map_err(|_| Trouble::Later)?;
            if fetch.gmail_msg_id() == Some(&msgid) {
                seen = Some((flags_of(&fetch), labels_of(&fetch)));
            }
        }
    }
    seen.ok_or(Trouble::Later)
}

/// Selects a folder to change things in. Gmail saying no is a refusal; a
/// lost connection or a timeout is not.
async fn select<S: Secure>(session: &mut Session<S>, name: &str) -> Result<(), Trouble> {
    match timeout(IO_TIMEOUT, session.select(name)).await {
        Err(_) => Err(Trouble::Later),
        Ok(Ok(_)) => Ok(()),
        Ok(Err(async_imap::error::Error::No(_))) => Err(Trouble::Refused),
        Ok(Err(_)) => Err(Trouble::Later),
    }
}

/// Moves the message out of Trash to the Inbox (step 14b) and checks that it
/// has the Inbox label in All Mail. Every step is safe to repeat: a message
/// not in Trash is looked for in All Mail. `Done::Gone`: in neither.
async fn restore<S: Secure>(live: &mut Live<S>, queued: &Queued) -> Result<Done, Trouble> {
    // No Trash folder over IMAP (a Gmail setting): kept and tried again.
    let trash = live.trash.clone().ok_or(Trouble::Refused)?;
    let all_mail = live.all_mail.clone();
    let session = &mut live.session;
    select(session, &trash).await?;
    // The saved UID belongs to All Mail: the message is searched by its ID.
    let in_trash = search(session, queued.msgid).await?;
    if let Some(uid) = in_trash {
        command(session, &format!("UID MOVE {uid} \"INBOX\""), |_| {}).await?;
    }
    select(session, &all_mail).await?;
    let Some(uid) = search(session, queued.msgid).await? else {
        return if in_trash.is_some() {
            Err(Trouble::Refused)
        } else {
            Ok(Done::Gone)
        };
    };
    let (_, labels) = read_back(session, uid, queued.msgid).await?;
    if labels.lines().any(is_inbox) {
        return Ok(Done::Restored);
    }
    // The plain form first; if the label is still missing, the quoted form
    // (how Gmail writes it) once. That is how the Inbox label was put back in
    // the real run of step 4.
    for query in [
        format!("UID STORE {uid} +X-GM-LABELS (\\Inbox)"),
        format!("UID STORE {uid} +X-GM-LABELS (\"\\\\Inbox\")"),
    ] {
        command(session, &query, |_| {}).await?;
        let (_, labels) = read_back(session, uid, queued.msgid).await?;
        if labels.lines().any(is_inbox) {
            return Ok(Done::Restored);
        }
    }
    Err(Trouble::Refused)
}

/// The UID of the message in All Mail. `None` only when Gmail answered that it
/// has none.
async fn find<S: Secure>(
    session: &mut Session<S>,
    queued: &Queued,
) -> Result<Option<u32>, Trouble> {
    if let Some(uid) = queued.uid {
        let mut right = false;
        command(
            session,
            &format!("UID FETCH {uid} (X-GM-MSGID)"),
            |response| {
                if let Response::Fetch(_, attributes) = response {
                    right |= attributes.iter().any(|a| {
                        matches!(a, async_imap::imap_proto::AttributeValue::GmailMsgId(id)
                        if *id == queued.msgid)
                    });
                }
            },
        )
        .await?;
        if right {
            return Ok(Some(uid));
        }
    }
    search(session, queued.msgid).await
}

async fn search<S: Secure>(session: &mut Session<S>, msgid: u64) -> Result<Option<u32>, Trouble> {
    let mut found = None;
    let mut answered = false;
    command(
        session,
        &format!("UID SEARCH X-GM-MSGID {msgid}"),
        |response| {
            if let Response::MailboxData(MailboxDatum::Search(uids)) = response {
                answered = true;
                found = found.or(uids.first().copied());
            }
        },
    )
    .await?;
    // An OK with no search line at all says nothing about the message.
    if answered {
        Ok(found)
    } else {
        Err(Trouble::Later)
    }
}

/// Sends one command and hands every line to `each` until the tagged answer.
async fn command<S: Secure>(
    session: &mut Session<S>,
    text: &str,
    mut each: impl FnMut(&Response<'_>),
) -> Result<(), Trouble> {
    let id = timeout(IO_TIMEOUT, session.run_command(text))
        .await
        .map_err(|_| Trouble::Later)?
        .map_err(|_| Trouble::Later)?;
    loop {
        let response = timeout(IO_TIMEOUT, session.read_response())
            .await
            .map_err(|_| Trouble::Later)?
            .map_err(|_| Trouble::Later)?
            .ok_or(Trouble::Later)?;
        match response.parsed() {
            Response::Done {
                tag,
                status,
                outcome,
            } if *tag == id => {
                if matches!(status, Status::Ok) {
                    return Ok(());
                }
                let words = outcome
                    .information
                    .as_deref()
                    .unwrap_or_default()
                    .to_ascii_lowercase();
                return Err(if words.contains("limit") || words.contains("throttl") {
                    Trouble::Later
                } else {
                    Trouble::Refused
                });
            }
            other => each(other),
        }
    }
}

/// What the thread needs.
pub struct Spawn {
    pub db_path: std::path::PathBuf,
    pub key: DbKey,
    pub address: String,
    pub password: AppPassword,
    pub account_id: i64,
    pub limits: Limits,
    pub control: Control,
}

/// Starts the thread. It ends when the screen asks to quit. `changed` is
/// called when the screen should read the database again.
pub fn spawn(
    args: Spawn,
    mut changed: impl FnMut() + Send + 'static,
    restored: impl FnMut(u64) + Send + Clone + 'static,
) -> std::io::Result<()> {
    std::thread::Builder::new()
        .name("actions".into())
        .spawn(move || {
            let Spawn {
                db_path,
                key,
                address,
                password,
                account_id,
                limits,
                control,
            } = args;
            let runtime = match tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            {
                Ok(runtime) => runtime,
                Err(error) => {
                    log::error!("actions: no runtime: {error}");
                    return;
                }
            };
            let counter = ByteCounter::new();
            let connect = || connect_gmail_counted(&address, &password, &counter);
            let mut worker = None;
            while !control.is_quit() {
                if worker.is_none() && control.has_writer() {
                    match Store::open(&db_path, &key) {
                        Ok(store) => {
                            let mut new = Worker::new(
                                store,
                                account_id,
                                limits.clone(),
                                Arc::new(SystemClock),
                                counter.clone(),
                                control.clone(),
                                &connect,
                            );
                            new.report_restored(restored.clone());
                            worker = Some(new);
                        }
                        Err(error) => log::error!("actions: database: {error}"),
                    }
                }
                if let Some(worker) = &mut worker
                    && runtime.block_on(worker.tick())
                {
                    changed();
                }
                for _ in 0..20 {
                    if control.is_quit() {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
            }
        })
        .map(|_| ())
}
