//! The Trash thread (step 14b), on a connection of its own so that a long
//! download elsewhere cannot hold it up.
//!
//! It only reads: Trash is opened with `EXAMINE` and read with `BODY.PEEK`
//! (see `imap::trash`). What it reads goes to the screen's memory and nowhere
//! else; the database is opened only to count the bytes toward the daily
//! download budget. Every answer carries the load number it belongs to, so the
//! screen can drop what it no longer wants. Nothing here logs a name, a subject
//! or a byte of mail.

use std::future::Future;
use std::sync::Arc;
use std::sync::mpsc::{Sender, channel};
use std::time::Duration;

use async_imap::Session;
use tokio::time::timeout;

use super::budget::{Budget, Clock, Limits, Status as BudgetStatus, SystemClock};
use super::initial::list_folders;
use super::runner::Control;
use crate::imap::ImapError;
use crate::imap::connect::{ByteCounter, Secure, connect_gmail_counted};
use crate::imap::trash::{self as folder, Fault, Listed};
use crate::mime::{Attachment, TextPart};
use crate::secrets::{AppPassword, DbKey};
use crate::store::Store;

/// How long one command may take to answer.
const IO_TIMEOUT: Duration = Duration::from_secs(60);

/// One message of Trash as the list needs it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub uid: u32,
    pub msgid: u64,
    pub thrid: u64,
    pub date: i64,
    pub flags: i64,
    /// One label per line.
    pub labels: String,
    pub subject: String,
    pub from: String,
    pub to: String,
    pub cc: String,
    /// The attachments' names, for showing only.
    pub files: Vec<Attachment>,
    pub attachments: u32,
    /// The text parts to ask for when the message is opened.
    pub parts: Vec<TextPart>,
    /// The headers or the structure could not be read.
    pub partly: bool,
}

/// A message whose text is wanted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BodyItem {
    pub uid: u32,
    pub msgid: u64,
    pub parts: Vec<TextPart>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Request {
    /// Everything in Trash: IDs only.
    List { generation: u64 },
    /// Headers of these messages (`validity` is what `List` answered).
    Headers {
        generation: u64,
        validity: u32,
        uids: Vec<u32>,
    },
    /// The text of these messages.
    Bodies {
        generation: u64,
        validity: u32,
        items: Vec<BodyItem>,
    },
}

impl Request {
    pub fn generation(&self) -> u64 {
        match self {
            Self::List { generation }
            | Self::Headers { generation, .. }
            | Self::Bodies { generation, .. } => *generation,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    Offline,
    /// Gmail refused the login.
    SignIn,
    ConnectionLost,
    /// Another window holds the mailbox: this one cannot count downloads.
    Busy,
    /// The daily limit is used up until this time (unix seconds).
    Budget {
        until: i64,
    },
    /// No `\Trash` folder over IMAP (a Gmail setting).
    NoTrash,
    /// Trash was reset (UIDVALIDITY): the list is stale.
    Changed,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    Listed {
        generation: u64,
        validity: u32,
        entries: Vec<Listed>,
    },
    Headers {
        generation: u64,
        heads: Vec<Head>,
    },
    Body {
        generation: u64,
        msgid: u64,
        text: String,
        html: String,
        partly: bool,
    },
    /// Gmail has no such message in Trash any more.
    Gone {
        generation: u64,
        msgid: u64,
    },
    Failed {
        generation: u64,
        failure: Failure,
    },
}

/// Reads for one account over one connection, kept between requests.
pub struct Worker<S: Secure, C> {
    store: Store,
    account_id: i64,
    limits: Limits,
    clock: Arc<dyn Clock>,
    counter: ByteCounter,
    connect: C,
    session: Option<Session<S>>,
    /// The folder marked `\Trash`, found when the connection was made.
    folder: Option<String>,
    /// Gmail refused the login: no more tries in this run.
    refused: bool,
}

impl<S, C, F> Worker<S, C>
where
    S: Secure,
    C: Fn() -> F,
    F: Future<Output = Result<Session<S>, ImapError>>,
{
    /// `store` must be able to write (for the budget), and `connect` must give
    /// a session that counts its bytes into `counter`.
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
            folder: None,
            refused: false,
        }
    }

    /// Does one request and reports how it went.
    pub async fn handle(&mut self, request: &Request, report: &mut dyn FnMut(Event)) {
        // A connection that sat unused may be dead: one more try on a fresh one.
        let reused = self.session.is_some();
        let mut result = self.attempt(request, report).await;
        if reused && result == Err(Failure::ConnectionLost) {
            self.session = None;
            result = self.attempt(request, report).await;
        }
        if self.record().is_err() {
            log::warn!("trash: could not count the download");
        }
        if let Err(failure) = result {
            log::info!("trash: request failed: {failure:?}");
            // The state of a connection after a failure is not known.
            self.session = None;
            report(Event::Failed {
                generation: request.generation(),
                failure,
            });
        }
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
    fn check_budget(&self) -> Result<(), Failure> {
        let status = Budget::new(
            &self.store,
            self.account_id,
            self.limits.clone(),
            self.clock.clone(),
        )
        .status()
        .map_err(|_| Failure::Other)?;
        match status {
            BudgetStatus::Wait { until, .. } => Err(Failure::Budget { until }),
            _ => Ok(()),
        }
    }

    async fn session(&mut self) -> Result<Session<S>, Failure> {
        if let Some(session) = self.session.take() {
            return Ok(session);
        }
        if self.refused {
            return Err(Failure::SignIn);
        }
        let mut session = match timeout(IO_TIMEOUT, (self.connect)()).await {
            Ok(Ok(session)) => session,
            Ok(Err(error)) if error.is_temporary() => return Err(Failure::Offline),
            Ok(Err(ImapError::WrongPassword | ImapError::ImapBlocked)) => {
                self.refused = true;
                return Err(Failure::SignIn);
            }
            Ok(Err(_)) => return Err(Failure::Other),
            Err(_) => return Err(Failure::Offline),
        };
        let folders = match timeout(IO_TIMEOUT, list_folders(&mut session)).await {
            Ok(Ok(folders)) => folders,
            _ => return Err(Failure::ConnectionLost),
        };
        self.folder = folders.trash;
        Ok(session)
    }

    async fn attempt(
        &mut self,
        request: &Request,
        report: &mut dyn FnMut(Event),
    ) -> Result<(), Failure> {
        self.check_budget()?;
        let mut session = self.session().await?;
        let name = self.folder.clone().ok_or(Failure::NoTrash)?;
        let done = timeout(IO_TIMEOUT * 4, run(&mut session, &name, request, report))
            .await
            .map_err(|_| Failure::ConnectionLost)?;
        if done.is_ok() {
            self.session = Some(session);
        }
        done
    }
}

fn failure_of(fault: Fault) -> Failure {
    match fault {
        Fault::Lost => Failure::ConnectionLost,
        Fault::Changed => Failure::Changed,
        Fault::Incomplete => Failure::Other,
    }
}

async fn run<S: Secure>(
    session: &mut Session<S>,
    name: &str,
    request: &Request,
    report: &mut dyn FnMut(Event),
) -> Result<(), Failure> {
    let opened = folder::open(session, name).await.map_err(failure_of)?;
    match request {
        Request::List { generation } => {
            let entries = folder::list_all(session, opened)
                .await
                .map_err(failure_of)?;
            report(Event::Listed {
                generation: *generation,
                validity: opened.validity,
                entries,
            });
        }
        Request::Headers {
            generation,
            validity,
            uids,
        } => {
            if opened.validity != *validity {
                return Err(Failure::Changed);
            }
            let metas = folder::headers(session, uids).await.map_err(failure_of)?;
            let mut heads = Vec::new();
            for meta in metas {
                let (Some(msgid), Some(thrid)) = (meta.msgid, meta.thrid) else {
                    continue;
                };
                let partly = meta.headers.is_none() || meta.plan.is_none();
                let headers = meta.headers.unwrap_or_default();
                let plan = meta.plan.unwrap_or_default();
                heads.push(Head {
                    uid: meta.uid,
                    msgid,
                    thrid,
                    date: meta.internal_date.unwrap_or(0),
                    flags: meta.flags,
                    labels: meta.labels,
                    subject: headers.subject,
                    from: headers.from,
                    to: headers.to,
                    cc: headers.cc,
                    files: plan.files,
                    attachments: plan.attachments,
                    parts: plan.wanted,
                    partly: partly || plan.left_out_too_big,
                });
            }
            report(Event::Headers {
                generation: *generation,
                heads,
            });
        }
        Request::Bodies {
            generation,
            validity,
            items,
        } => {
            if opened.validity != *validity {
                return Err(Failure::Changed);
            }
            for item in items {
                let found = folder::text(session, item.uid, item.msgid, &item.parts)
                    .await
                    .map_err(failure_of)?;
                report(match found {
                    Some(text) => Event::Body {
                        generation: *generation,
                        msgid: item.msgid,
                        text: text.text,
                        html: text.html,
                        partly: text.partly,
                    },
                    None => Event::Gone {
                        generation: *generation,
                        msgid: item.msgid,
                    },
                });
            }
        }
    }
    Ok(())
}

/// What the thread needs.
pub struct Spawn {
    pub db_path: std::path::PathBuf,
    pub key: DbKey,
    pub address: String,
    pub password: AppPassword,
    pub account_id: i64,
    pub limits: Limits,
    /// Says whether this run may write the database (and so count downloads).
    pub control: Control,
}

/// Starts the thread. It ends when the sender is dropped.
pub fn spawn(
    args: Spawn,
    mut report: impl FnMut(Event) + Send + 'static,
) -> std::io::Result<Sender<Request>> {
    let (tx, rx) = channel::<Request>();
    std::thread::Builder::new()
        .name("trash".into())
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
                    log::error!("trash: no runtime: {error}");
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
                        Err(error) => log::error!("trash: database: {error}"),
                    }
                }
                match &mut worker {
                    Some(worker) => runtime.block_on(worker.handle(&request, &mut report)),
                    None => report(Event::Failed {
                        generation: request.generation(),
                        failure: if control.has_writer() {
                            Failure::Other
                        } else {
                            Failure::Busy
                        },
                    }),
                }
            }
        })?;
    Ok(tx)
}
