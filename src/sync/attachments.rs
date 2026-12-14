//! Downloading attachments, on a thread of its own so that it also works
//! while the first download or the watcher is busy.
//!
//! All Mail is opened with `EXAMINE` and read with `BODY.PEEK`, so nothing
//! changes in the mailbox. A message is found by X-GM-MSGID: the saved UID is
//! only a hint and every answer is checked. An attachment comes in pieces (so
//! there is progress and it can be cancelled), is saved only when all of it
//! arrived, and counts toward the daily download budget.
//!
//! Replies are read line by line: the library's fetch stream ends without
//! saying whether the server refused. Nothing here logs a name or a byte.

use std::future::Future;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use async_imap::Session;
use async_imap::imap_proto::{AttributeValue, MailboxDatum, Response, Status};
use tokio::time::timeout;

use super::budget::{Budget, Clock, Limits, Status as BudgetStatus, SystemClock};
use super::initial::{all_mail_name, examine};
use super::runner::Control;
use crate::imap::ImapError;
use crate::imap::connect::{ByteCounter, Secure, connect_gmail_counted};
use crate::mime;
use crate::secrets::{AppPassword, DbKey};
use crate::store::Store;

/// The size of one piece.
pub const PIECE_BYTES: usize = 1024 * 1024;
/// The largest attachment downloaded, as sent. Gmail takes in about 50 MB.
pub const MAX_ENCODED_BYTES: usize = 80_000_000;
/// How long one command may take to answer.
const IO_TIMEOUT: Duration = Duration::from_secs(60);

/// Set by the screen to stop one download.
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    pub fn cancel(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl PartialEq for Cancel {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for Cancel {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// What the attachments of a message are (for mail saved without that).
    List { message: u64 },
    Fetch {
        message: u64,
        section: String,
        cancel: Cancel,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Offline,
    /// Gmail refused the login.
    SignIn,
    ConnectionLost,
    /// Another run holds the mailbox, so nothing can be saved.
    Busy,
    /// The daily limit is used up until this time (unix seconds).
    Budget {
        until: i64,
    },
    /// Gmail refused because of a limit; try after this time.
    Throttled {
        until: i64,
    },
    TooBig,
    /// Gmail no longer has the message or the part.
    Gone,
    /// Less arrived than the message says there is.
    Incomplete,
    Cancelled,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Listed {
        message: u64,
    },
    ListFailed {
        message: u64,
        failure: Failure,
    },
    Progress {
        message: u64,
        section: String,
        received: u64,
        total: u64,
    },
    Saved {
        message: u64,
        section: String,
    },
    Failed {
        message: u64,
        section: String,
        failure: Failure,
    },
}

/// How one command went wrong, before it is put in the person's words.
enum Trouble {
    Is(Failure),
    /// The server said no because of a limit.
    Limit,
}

impl From<Failure> for Trouble {
    fn from(failure: Failure) -> Self {
        Self::Is(failure)
    }
}

/// Downloads for one account over one connection, kept between requests.
pub struct Worker<S: Secure, C> {
    store: Store,
    account_id: i64,
    limits: Limits,
    clock: Arc<dyn Clock>,
    counter: ByteCounter,
    connect: C,
    session: Option<Session<S>>,
    /// Gmail refused the login: no more tries in this run, because a wrong
    /// password tried again and again can lock the account.
    refused: bool,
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
        connect: C,
    ) -> Self {
        Self {
            store,
            account_id,
            limits,
            clock,
            counter,
            connect,
            session: None,
            refused: false,
        }
    }

    /// Does one request and reports how it went.
    pub async fn handle(&mut self, request: &Request, report: &mut dyn FnMut(Event)) {
        // A connection that sat unused may be dead, or not know of new mail:
        // one more try on a fresh one.
        let reused = self.session.is_some();
        let mut result = self.attempt(request, report).await;
        if reused
            && matches!(
                result,
                Err(Trouble::Is(Failure::ConnectionLost | Failure::Gone))
            )
        {
            self.session = None;
            result = self.attempt(request, report).await;
        }
        if self.record().is_err() {
            log::warn!("attachments: could not count the download");
        }
        let failure = match result {
            Ok(()) => return,
            Err(Trouble::Limit) => {
                match Budget::new(
                    &self.store,
                    self.account_id,
                    self.limits.clone(),
                    self.clock.clone(),
                )
                .note_throttled()
                {
                    Ok(until) => Failure::Throttled { until },
                    Err(_) => Failure::Other,
                }
            }
            Err(Trouble::Is(failure)) => failure,
        };
        log::info!("attachments: request failed: {failure:?}");
        // The state of a connection after a failure is not known.
        self.session = None;
        report(match request {
            Request::List { message } => Event::ListFailed {
                message: *message,
                failure,
            },
            Request::Fetch {
                message, section, ..
            } => Event::Failed {
                message: *message,
                section: section.clone(),
                failure,
            },
        });
    }

    fn record(&self) -> Result<(), crate::store::StoreError> {
        Budget::new(
            &self.store,
            self.account_id,
            self.limits.clone(),
            self.clock.clone(),
        )
        .record(self.counter.take())
    }

    /// May anything be downloaded now?
    fn check_budget(&self) -> Result<(), Trouble> {
        let status = Budget::new(
            &self.store,
            self.account_id,
            self.limits.clone(),
            self.clock.clone(),
        )
        .status()
        .map_err(|_| Failure::Other)?;
        match status {
            BudgetStatus::Wait { until, .. } => Err(Failure::Budget { until }.into()),
            _ => Ok(()),
        }
    }

    async fn session(&mut self) -> Result<Session<S>, Trouble> {
        if let Some(session) = self.session.take() {
            return Ok(session);
        }
        if self.refused {
            return Err(Failure::SignIn.into());
        }
        let mut session = match timeout(IO_TIMEOUT, (self.connect)()).await {
            Ok(Ok(session)) => session,
            Ok(Err(error)) if error.is_temporary() => return Err(Failure::Offline.into()),
            Ok(Err(ImapError::WrongPassword | ImapError::ImapBlocked)) => {
                self.refused = true;
                return Err(Failure::SignIn.into());
            }
            Ok(Err(_)) => return Err(Failure::Other.into()),
            Err(_) => return Err(Failure::Offline.into()),
        };
        let selected = async {
            let folder = all_mail_name(&mut session).await?;
            examine(&mut session, &folder).await
        };
        match timeout(IO_TIMEOUT, selected).await {
            Ok(Ok(_)) => Ok(session),
            _ => Err(Failure::ConnectionLost.into()),
        }
    }

    async fn attempt(
        &mut self,
        request: &Request,
        report: &mut dyn FnMut(Event),
    ) -> Result<(), Trouble> {
        match request {
            Request::List { message } => self.list(*message, report).await,
            Request::Fetch {
                message,
                section,
                cancel,
            } => self.fetch(*message, section, cancel, report).await,
        }
    }

    async fn list(&mut self, message: u64, report: &mut dyn FnMut(Event)) -> Result<(), Trouble> {
        self.check_budget()?;
        let mut session = self.session().await?;
        let uid = self.find(&mut session, message).await?;
        let mut files = None;
        let query = format!("UID FETCH {uid} (X-GM-MSGID BODYSTRUCTURE)");
        command(&mut session, &query, |response| {
            if let Some(attributes) = answer_for(response, message) {
                for attribute in attributes {
                    if let AttributeValue::BodyStructure(structure) = attribute {
                        files = Some(mime::plan_parts(structure).files);
                    }
                }
            }
        })
        .await?;
        let files = files.ok_or(Failure::Gone)?;
        self.store
            .save_attachment_list(self.account_id, message, &files)
            .map_err(|error| store_failed(&error))?;
        self.session = Some(session);
        report(Event::Listed { message });
        Ok(())
    }

    async fn fetch(
        &mut self,
        message: u64,
        section: &str,
        cancel: &Cancel,
        report: &mut dyn FnMut(Event),
    ) -> Result<(), Trouble> {
        if cancel.is_cancelled() {
            return Err(Failure::Cancelled.into());
        }
        let saved = Event::Saved {
            message,
            section: section.to_string(),
        };
        let list = self
            .store
            .attachments(self.account_id, message)
            .map_err(|error| store_failed(&error))?;
        let entry = list
            .iter()
            .find(|a| a.file.section == section)
            .ok_or(Failure::Gone)?;
        // Never downloaded twice.
        if entry.size.is_some() {
            report(saved);
            return Ok(());
        }
        // The section goes into a command: digits and dots only.
        if !section.bytes().all(|b| b.is_ascii_digit() || b == b'.') {
            return Err(Failure::Other.into());
        }
        let file = entry.file.clone();
        let total = file.octets as usize;
        if total > MAX_ENCODED_BYTES {
            return Err(Failure::TooBig.into());
        }
        self.check_budget()?;
        let mut session = self.session().await?;
        let uid = self.find(&mut session, message).await?;
        let mut raw = Vec::with_capacity(total);
        loop {
            if cancel.is_cancelled() {
                return Err(Failure::Cancelled.into());
            }
            let query = format!(
                "UID FETCH {uid} (X-GM-MSGID BODY.PEEK[{section}]<{}.{PIECE_BYTES}>)",
                raw.len()
            );
            let before = raw.len();
            let mut answered = false;
            command(&mut session, &query, |response| {
                for attribute in answer_for(response, message).into_iter().flatten() {
                    if let AttributeValue::BodySection { data, .. } = attribute {
                        answered = true;
                        raw.extend_from_slice(data.as_deref().unwrap_or_default());
                    }
                }
            })
            .await?;
            if !answered {
                return Err(Failure::Gone.into());
            }
            if self.record().is_err() {
                return Err(Failure::Other.into());
            }
            if raw.len() > MAX_ENCODED_BYTES {
                return Err(Failure::TooBig.into());
            }
            report(Event::Progress {
                message,
                section: section.to_string(),
                received: raw.len() as u64,
                total: total.max(raw.len()) as u64,
            });
            if raw.len() - before < PIECE_BYTES {
                break;
            }
        }
        if raw.len() < total {
            return Err(Failure::Incomplete.into());
        }
        if cancel.is_cancelled() {
            return Err(Failure::Cancelled.into());
        }
        let data = mime::decode_attachment(file.transfer, raw);
        self.store
            .save_attachment_data(self.account_id, message, section, &data)
            .map_err(|error| store_failed(&error))?;
        if Budget::new(
            &self.store,
            self.account_id,
            self.limits.clone(),
            self.clock.clone(),
        )
        .note_success()
        .is_err()
        {
            log::warn!("attachments: could not clear the back-off");
        }
        self.session = Some(session);
        report(saved);
        Ok(())
    }

    /// The UID of a message in All Mail.
    async fn find(&self, session: &mut Session<S>, message: u64) -> Result<u32, Trouble> {
        let hint = self
            .store
            .message_uid(self.account_id, message)
            .map_err(|error| store_failed(&error))?;
        if let Some(uid) = hint {
            let mut right = false;
            let query = format!("UID FETCH {uid} (X-GM-MSGID)");
            command(session, &query, |response| {
                right |= answer_for(response, message).is_some();
            })
            .await?;
            if right {
                return Ok(uid);
            }
        }
        let mut found = None;
        let query = format!("UID SEARCH X-GM-MSGID {message}");
        command(session, &query, |response| {
            if let Response::MailboxData(MailboxDatum::Search(uids)) = response {
                found = found.or(uids.first().copied());
            }
        })
        .await?;
        found.ok_or(Failure::Gone.into())
    }
}

fn store_failed(error: &crate::store::StoreError) -> Trouble {
    log::error!("attachments: database: {error}");
    Failure::Other.into()
}

/// The attributes of a `FETCH` line about this message, and no other.
fn answer_for<'a, 'b>(
    response: &'b Response<'a>,
    message: u64,
) -> Option<&'b [AttributeValue<'a>]> {
    let Response::Fetch(_, attributes) = response else {
        return None;
    };
    attributes
        .iter()
        .any(|a| matches!(a, AttributeValue::GmailMsgId(id) if *id == message))
        .then_some(attributes.as_slice())
}

/// Sends one command and hands every line to `each` until the tagged answer.
async fn command<S: Secure>(
    session: &mut Session<S>,
    text: &str,
    mut each: impl FnMut(&Response<'_>),
) -> Result<(), Trouble> {
    let lost = || Trouble::Is(Failure::ConnectionLost);
    let id = timeout(IO_TIMEOUT, session.run_command(text))
        .await
        .map_err(|_| lost())?
        .map_err(|_| lost())?;
    loop {
        let response = timeout(IO_TIMEOUT, session.read_response())
            .await
            .map_err(|_| lost())?
            .map_err(|_| lost())?
            .ok_or_else(lost)?;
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
                    Trouble::Limit
                } else {
                    Failure::Other.into()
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
    /// Says whether this run may write the database.
    pub control: Control,
}

/// Starts the thread. It ends when the sender is dropped.
pub fn spawn(
    args: Spawn,
    mut report: impl FnMut(Event) + Send + 'static,
) -> std::io::Result<Sender<Request>> {
    let (tx, rx) = channel::<Request>();
    std::thread::Builder::new()
        .name("attachments".into())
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
                    log::error!("attachments: no runtime: {error}");
                    return;
                }
            };
            let counter = ByteCounter::new();
            let connect = || connect_gmail_counted(&address, &password, &counter);
            let mut worker = None;
            for request in rx {
                if worker.is_none() && control.has_writer() {
                    match Store::open(&db_path, &key) {
                        Ok(store) => {
                            worker = Some(Worker::new(
                                store,
                                account_id,
                                limits.clone(),
                                Arc::new(SystemClock),
                                counter.clone(),
                                &connect,
                            ));
                        }
                        Err(error) => log::error!("attachments: database: {error}"),
                    }
                }
                match &mut worker {
                    Some(worker) => runtime.block_on(worker.handle(&request, &mut report)),
                    None => {
                        let failure = if control.has_writer() {
                            Failure::Other
                        } else {
                            Failure::Busy
                        };
                        report(match request {
                            Request::List { message } => Event::ListFailed { message, failure },
                            Request::Fetch {
                                message, section, ..
                            } => Event::Failed {
                                message,
                                section,
                                failure,
                            },
                        });
                    }
                }
            }
        })?;
    Ok(tx)
}
