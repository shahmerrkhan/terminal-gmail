//! The first download.
//!
//! Lists every message ID in All Mail, then works from the newest to the
//! oldest in batches (50 first, so mail shows up quickly, then 200). Each
//! batch is saved, with the progress, in one database transaction. Nothing in
//! a batch is written until the whole batch has been read, so stopping at any
//! moment (Ctrl-C, a lost connection, a crash) loses at most the batch in
//! flight. The next run lists again and skips every ID already stored, so it
//! resumes without downloading anything twice.
//!
//! Only `BODY.PEEK` is used, so nothing is marked read. Attachments are
//! never requested. Mail content is never logged: only counts.
//!
//! The download keeps inside Gmail's daily limit (see `budget.rs` and
//! `pacing.rs`). Before every batch it asks whether it may go on. If the
//! day's budget is spent, or Gmail refused the last batch, it says so, waits,
//! and carries on in the same run. Nothing is refused because of the size of
//! the mailbox.

use std::collections::HashSet;
use std::fmt;
use std::pin::pin;

use async_imap::Session;
use async_imap::error::Error as ImapLibError;
use async_imap::imap_proto::SectionPath;
use async_imap::imap_proto::{MailboxDatum, MailboxListData, NameAttribute, Response, Status};
use async_imap::types::{Fetch, Flag};
use futures_util::StreamExt;

use crate::imap::connect::Secure;
use crate::mime::{self, Headers, Plan};
use crate::store::Store;
use crate::store::labels::{Label, unescape};
use crate::store::messages::{NewMessage, body_state, flag, gmail_id_to_i64};

use super::pacing::Pacing;

/// The first batch is small so that mail appears quickly.
pub const FIRST_BATCH: usize = 50;
/// Later batches. To be tuned in step 15.
pub const LATER_BATCH: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SyncError {
    /// No folder carries the `\All` marker.
    NoAllMail,
    /// The list of IDs did not match the folder's size. Nothing was saved.
    IncompleteListing,
    /// The connection broke.
    Connection,
    /// Gmail answered no message of a whole batch (a download limit, most
    /// likely). Progress is kept. The download loop turns this into a
    /// back-off and a retry, so `initial_sync` does not return it.
    ServerStopped,
    /// After a wait, the session was replaced and All Mail is not the mailbox
    /// it was (its UIDVALIDITY changed). Nothing is trusted from before.
    MailboxReset,
    /// Gmail did not report a change number (HIGHESTMODSEQ) for All Mail, so
    /// changes cannot be followed.
    NoChangeNumber,
    /// The first download has not finished, so there is nothing to catch up
    /// from yet.
    FirstDownloadUnfinished,
    /// The local database failed.
    Store(String),
}

impl fmt::Display for SyncError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoAllMail => f.write_str(
                "Gmail shows no All Mail folder over IMAP, so nothing can be downloaded. Check \
                 Gmail settings under Forwarding and POP/IMAP.",
            ),
            Self::IncompleteListing => f.write_str(
                "Gmail's list of messages was incomplete, so nothing was saved this time. Start \
                 the app again to retry.",
            ),
            Self::Connection => f.write_str(
                "The connection to Gmail broke. What was already saved is kept. Start the app \
                 again to continue.",
            ),
            Self::ServerStopped => f.write_str(
                "Gmail stopped answering download requests. What was already saved is kept. Try \
                 again later: Gmail limits how much mail can be downloaded per day.",
            ),
            Self::MailboxReset => f.write_str(
                "Gmail's mailbox was reset while the app was waiting, so what was saved before \
                 cannot be matched to it. Start the app again to check.",
            ),
            Self::FirstDownloadUnfinished => f.write_str(
                "The first download is not finished yet. Start the app without a command and let \
                 it finish, then try again.",
            ),
            Self::NoChangeNumber => f.write_str(
                "Gmail did not report a change number for All Mail, so changes cannot be \
                 followed.",
            ),
            Self::Store(text) => write!(f, "The local database failed: {text}"),
        }
    }
}

impl std::error::Error for SyncError {}

impl From<crate::store::StoreError> for SyncError {
    fn from(error: crate::store::StoreError) -> Self {
        log::warn!("sync: database error");
        Self::Store(error.to_string())
    }
}

/// What a run did. Counts only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Summary {
    /// Messages Gmail listed.
    pub listed: u32,
    pub already_stored: u32,
    /// Saved in this run.
    pub saved: u32,
    /// Not saved because an ID does not fit the database.
    pub skipped_too_big: u32,
    /// Not saved because Gmail would not serve them one by one.
    pub skipped_broken: u32,
    /// Saved, but something could not be read exactly.
    pub partly_stored: u32,
    /// Asked for but never answered, even one by one. Retried next run.
    pub not_returned: u32,
    /// Stored messages whose UID changed.
    pub uids_updated: u32,
    /// Gmail pushed a changed message in the middle of a fetch.
    pub pushed: bool,
}

impl Summary {
    pub fn skipped(&self) -> u32 {
        self.skipped_too_big + self.skipped_broken
    }

    /// Every listed message was either saved or skipped and counted.
    pub fn complete(&self) -> bool {
        self.not_returned == 0
    }
}

/// Progress after a batch is saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Progress {
    /// Messages of the whole mailbox that are saved now: those saved by
    /// earlier runs plus those saved in this run.
    pub done: u32,
    /// Messages of the whole mailbox that will be saved when this run ends:
    /// those already saved plus those this run set out to download. Messages
    /// that are skipped are not in it.
    pub total: u32,
    pub skipped: u32,
}

/// `1834` as `1,834`.
pub fn format_count(n: u32) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

/// `message` or `messages`, for a count `n`.
pub fn message_noun(n: u32) -> &'static str {
    if n == 1 { "message" } else { "messages" }
}

/// `1 message`, `1,834 messages`.
pub fn format_messages(n: u32) -> String {
    format!("{} {}", format_count(n), message_noun(n))
}

pub(crate) fn count(len: usize) -> u32 {
    u32::try_from(len).unwrap_or(u32::MAX)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The connection is gone. Stop.
    Fatal,
    /// Gmail refused or sent something unreadable. Try smaller pieces.
    Soft,
}

pub(crate) fn classify(error: &ImapLibError) -> Failure {
    let failure = match error {
        ImapLibError::Io(_) | ImapLibError::ConnectionLost => Failure::Fatal,
        _ => Failure::Soft,
    };
    log::warn!("sync: fetch failed ({failure:?})");
    failure
}

/// What one metadata FETCH returned for one message.
pub(crate) struct Meta {
    pub(crate) uid: u32,
    pub(crate) msgid: Option<u64>,
    pub(crate) thrid: Option<u64>,
    pub(crate) labels: String,
    pub(crate) flags: i64,
    pub(crate) internal_date: Option<i64>,
    pub(crate) headers: Option<Headers>,
    pub(crate) plan: Option<Plan>,
}

/// The bits of `messages.flags` for what the server says. One mapping for the
/// download and the Takeout import.
pub(crate) fn flags_of(fetch: &Fetch) -> i64 {
    let mut flags = 0;
    for f in fetch.flags() {
        flags |= match f {
            Flag::Seen => flag::SEEN,
            Flag::Answered => flag::ANSWERED,
            Flag::Flagged => flag::FLAGGED,
            Flag::Draft => flag::DRAFT,
            Flag::Deleted => flag::DELETED,
            _ => 0,
        };
    }
    flags
}

/// The labels of one message, one per line, the way they are stored.
pub(crate) fn labels_of(fetch: &Fetch) -> String {
    fetch
        .gmail_labels()
        .map(|labels| {
            labels
                .iter()
                .map(|l| l.to_string())
                .collect::<Vec<_>>()
                .join("\n")
        })
        .unwrap_or_default()
}

/// A `FETCH` line Gmail sent on its own about a changed message (UID, FLAGS
/// and MODSEQ only, step 8-0). It arrives inside whatever fetch is running,
/// so the reader of that fetch has to notice it. What was asked for always
/// carries more than this.
pub(crate) fn is_pushed_line(fetch: &Fetch) -> bool {
    fetch.modseq.is_some()
        && fetch.gmail_msg_id().is_none()
        && fetch.gmail_thr_id().is_none()
        && fetch.gmail_labels().is_none()
        && fetch.internal_date().is_none()
        && fetch.bodystructure().is_none()
        && fetch.header().is_none()
        && fetch.body().is_none()
}

impl Meta {
    fn from_fetch(fetch: &Fetch) -> Option<Self> {
        Some(Self {
            uid: fetch.uid?,
            msgid: fetch.gmail_msg_id().copied(),
            thrid: fetch.gmail_thr_id().copied(),
            labels: labels_of(fetch),
            flags: flags_of(fetch),
            internal_date: fetch.internal_date().map(|d| d.timestamp()),
            headers: fetch.header().map(mime::parse_headers),
            plan: fetch.bodystructure().map(mime::plan_parts),
        })
    }
}

fn uid_set(uids: &[u32]) -> String {
    uids.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

/// Reads what the stream gives. Stops at the first error and says which kind.
pub(crate) async fn fetch_meta<S: Secure>(
    session: &mut Session<S>,
    uids: &[u32],
    pushed: &mut bool,
) -> (Vec<Meta>, Option<Failure>) {
    let query = format!(
        "(UID X-GM-MSGID X-GM-THRID X-GM-LABELS FLAGS INTERNALDATE BODYSTRUCTURE \
         BODY.PEEK[HEADER.FIELDS ({})])",
        mime::HEADER_FIELDS
    );
    let mut rows = Vec::new();
    let stream = match session.uid_fetch(uid_set(uids), query).await {
        Ok(stream) => stream,
        Err(error) => return (rows, Some(classify(&error))),
    };
    let mut stream = pin!(stream);
    while let Some(item) = stream.next().await {
        match item {
            Ok(fetch) if is_pushed_line(&fetch) => *pushed = true,
            Ok(fetch) => rows.extend(Meta::from_fetch(&fetch)),
            Err(error) => return (rows, Some(classify(&error))),
        }
    }
    (rows, None)
}

/// The raw bytes of the wanted text parts of one message, by section.
async fn fetch_sections<S: Secure>(
    session: &mut Session<S>,
    uid: u32,
    sections: &[&str],
    pushed: &mut bool,
) -> Result<Vec<Option<Vec<u8>>>, Failure> {
    let query = format!(
        "({})",
        sections
            .iter()
            .map(|s| format!("BODY.PEEK[{s}]"))
            .collect::<Vec<_>>()
            .join(" ")
    );
    let stream = session
        .uid_fetch(uid.to_string(), query)
        .await
        .map_err(|e| classify(&e))?;
    let mut stream = pin!(stream);
    let mut found: Vec<Option<Vec<u8>>> = vec![None; sections.len()];
    while let Some(item) = stream.next().await {
        let fetch = item.map_err(|e| classify(&e))?;
        let mut answered = false;
        for (slot, section) in found.iter_mut().zip(sections) {
            let path: Vec<u32> = section.split('.').filter_map(|n| n.parse().ok()).collect();
            if let Some(data) = fetch.section(&SectionPath::Part(path, None)) {
                *slot = Some(data.to_vec());
                answered = true;
            }
        }
        *pushed |= !answered && is_pushed_line(&fetch);
    }
    Ok(found)
}

/// What `LIST` says: the All Mail folder and the user's labels.
pub(crate) struct Folders {
    pub all_mail: String,
    /// The folder marked `\Trash`, if Gmail shows it over IMAP.
    pub trash: Option<String>,
    /// The folder marked `\Junk` (Spam), if Gmail shows it over IMAP.
    pub spam: Option<String>,
    pub labels: Vec<Label>,
}

/// Lists every folder. The answer must end with OK: a refused or cut short
/// `LIST` is an error, so it never makes a saved label look deleted. All Mail
/// is the folder marked `\All`, never found by its name.
pub(crate) async fn list_folders<S: Secure>(
    session: &mut Session<S>,
) -> Result<Folders, SyncError> {
    let lost = |e: async_imap::error::Error| {
        classify(&e);
        SyncError::Connection
    };
    let id = session.run_command("LIST \"\" \"*\"").await.map_err(lost)?;
    let (mut all_mail, mut trash, mut labels) = (None, None, Vec::new());
    let mut spam = None;
    loop {
        let Ok(Some(response)) = session.read_response().await else {
            return Err(SyncError::Connection);
        };
        match response.parsed() {
            Response::Done { tag, status, .. } if *tag == id => {
                if !matches!(status, Status::Ok) {
                    log::warn!("sync: the folder list was refused");
                    return Err(SyncError::Connection);
                }
                break;
            }
            Response::MailboxData(MailboxDatum::List(data)) => {
                let marked = |wanted: &NameAttribute<'_>| data.name_attributes.contains(wanted);
                if marked(&NameAttribute::All) {
                    all_mail = Some(data.name.to_string());
                } else if marked(&NameAttribute::Trash) {
                    trash = Some(unescape(&data.name));
                } else if marked(&NameAttribute::Junk) {
                    spam = Some(unescape(&data.name));
                } else if let Some(label) = user_label(data) {
                    labels.push(label);
                }
            }
            _ => {}
        }
    }
    Ok(Folders {
        all_mail: all_mail.ok_or(SyncError::NoAllMail)?,
        trash,
        spam,
        labels,
    })
}

/// A `LIST` line as a label, unless it is one of Gmail's own folders.
fn user_label(data: &MailboxListData<'_>) -> Option<Label> {
    let system = data.name_attributes.iter().any(|a| match a {
        NameAttribute::All
        | NameAttribute::Drafts
        | NameAttribute::Flagged
        | NameAttribute::Junk
        | NameAttribute::Sent
        | NameAttribute::Trash => true,
        NameAttribute::Extension(text) => text.eq_ignore_ascii_case("\\Important"),
        _ => false,
    });
    let name = unescape(&data.name);
    if system || matches!(name.as_str(), "INBOX" | "[Gmail]" | "[Google Mail]") {
        return None;
    }
    Some(Label {
        name,
        delimiter: data.delimiter.as_deref().unwrap_or_default().to_string(),
        selectable: !data.name_attributes.contains(&NameAttribute::NoSelect),
    })
}

/// The name of the folder marked `\All`.
pub(crate) async fn all_mail_name<S: Secure>(
    session: &mut Session<S>,
) -> Result<String, SyncError> {
    Ok(list_folders(session).await?.all_mail)
}

/// What EXAMINE said about All Mail.
struct Listing {
    exists: u32,
    uid_validity: u32,
}

pub(crate) struct Listed {
    pub(crate) uid: u32,
    pub(crate) msgid: u64,
    pub(crate) thrid: u64,
}

impl Listed {
    /// Both IDs must fit the database, or the message cannot be stored.
    pub(crate) fn fits_the_database(&self) -> bool {
        gmail_id_to_i64(self.msgid).is_ok() && gmail_id_to_i64(self.thrid).is_ok()
    }
}

/// Every message of the selected folder: UID, message ID, thread ID. Returns
/// how many rows had to be left out because an ID was missing.
pub(crate) async fn list_ids<S: Secure>(
    session: &mut Session<S>,
) -> Result<(Vec<Listed>, u32), SyncError> {
    let stream = session
        .uid_fetch("1:*", "(X-GM-MSGID X-GM-THRID)")
        .await
        .map_err(|e| {
            classify(&e);
            SyncError::Connection
        })?;
    let mut stream = pin!(stream);
    let (mut rows, mut unreadable) = (Vec::new(), 0);
    while let Some(item) = stream.next().await {
        let fetch = item.map_err(|e| {
            classify(&e);
            SyncError::Connection
        })?;
        match (fetch.uid, fetch.gmail_msg_id(), fetch.gmail_thr_id()) {
            (Some(uid), Some(&msgid), Some(&thrid)) => rows.push(Listed { uid, msgid, thrid }),
            _ => unreadable += 1,
        }
    }
    Ok((rows, unreadable))
}

/// Selects the folder read-only and returns its UIDVALIDITY and size.
pub(crate) async fn examine<S: Secure>(
    session: &mut Session<S>,
    folder: &str,
) -> Result<(u32, u32), SyncError> {
    let mailbox = session.examine(folder).await.map_err(|e| {
        classify(&e);
        SyncError::Connection
    })?;
    Ok((mailbox.uid_validity.unwrap_or(0), mailbox.exists))
}

/// What EXAMINE said about the folder, for the catch-up passes.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Mailbox {
    pub(crate) uid_validity: u32,
    pub(crate) exists: u32,
    pub(crate) uid_next: Option<u32>,
    pub(crate) highest_modseq: Option<u64>,
}

/// Like `examine`, with the rest of what the answer says.
pub(crate) async fn examine_mailbox<S: Secure>(
    session: &mut Session<S>,
    folder: &str,
) -> Result<Mailbox, SyncError> {
    let mailbox = session.examine(folder).await.map_err(|e| {
        classify(&e);
        SyncError::Connection
    })?;
    Ok(Mailbox {
        uid_validity: mailbox.uid_validity.unwrap_or(0),
        exists: mailbox.exists,
        uid_next: mailbox.uid_next,
        highest_modseq: mailbox.highest_modseq,
    })
}

/// Runs the first download for one account. Calls `on_progress` after every
/// saved batch. If the future is dropped (Ctrl-C, also during a wait), the
/// batch in flight is discarded and everything saved before it stays.
pub async fn initial_sync<S: Secure>(
    session: &mut Session<S>,
    store: &Store,
    account_id: i64,
    pacing: &mut Pacing<'_, S>,
    on_progress: &mut dyn FnMut(Progress),
) -> Result<Summary, SyncError> {
    let folders = list_folders(session).await?;
    // The sidebar fills while the first download is still running.
    store.save_label_list(account_id, &folders.labels)?;
    let folder = folders.all_mail;
    let (uid_validity, exists) = examine(session, &folder).await?;
    let mailbox = Listing {
        exists,
        uid_validity,
    };
    let mut summary = Summary::default();
    let (listing, unreadable) = if mailbox.exists == 0 {
        (Vec::new(), 0)
    } else {
        list_ids(session).await?
    };
    pacing.record_traffic()?;
    if count(listing.len()) + unreadable != mailbox.exists {
        log::warn!(
            "sync: listing has {} rows (+{unreadable} unreadable) but the folder has {}",
            listing.len(),
            mailbox.exists
        );
        return Err(SyncError::IncompleteListing);
    }
    summary.listed = count(listing.len());
    summary.skipped_broken = unreadable;

    // Match by Gmail ID: a stored message is never fetched again, and a
    // changed UID is only written down.
    let stored = store.stored_ids(account_id)?;
    let changed: Vec<(u64, u32)> = listing
        .iter()
        .filter(|l| stored.get(&l.msgid).is_some_and(|uid| *uid != Some(l.uid)))
        .map(|l| (l.msgid, l.uid))
        .collect();
    if !changed.is_empty() {
        summary.uids_updated = store.refresh_uids(account_id, &changed)?;
    }
    let not_stored: Vec<&Listed> = listing
        .iter()
        .filter(|l| !stored.contains_key(&l.msgid))
        .collect();
    summary.already_stored = summary.listed - count(not_stored.len());
    // An ID that does not fit the database is skipped and counted before
    // anything is downloaded for it. It is never wrapped or cut.
    let (mut todo, too_big): (Vec<&Listed>, Vec<&Listed>) =
        not_stored.into_iter().partition(|l| l.fits_the_database());
    summary.skipped_too_big = count(too_big.len());
    // UIDs in All Mail grow with arrival, so the highest UID is the newest.
    todo.sort_by_key(|l| std::cmp::Reverse(l.uid));
    let to_download = count(todo.len());
    // Counts shown to the user are for the whole mailbox, so after a restart
    // they do not start again from zero.
    let total = summary.already_stored + to_download;
    store.start_run(
        account_id,
        mailbox.uid_validity,
        summary.listed,
        summary.skipped_too_big,
    )?;
    log::info!(
        "sync: {} listed, {} stored, {} too big for the database, {to_download} to download",
        summary.listed,
        summary.already_stored,
        summary.skipped_too_big
    );

    download_listed(
        session,
        store,
        account_id,
        pacing,
        &folder,
        mailbox.uid_validity,
        &todo,
        summary.already_stored,
        total,
        &mut summary,
        on_progress,
        None,
    )
    .await?;
    store.finish_run(account_id, summary.complete())?;
    log::info!(
        "sync: done, {} saved, {} skipped, {} partly stored, {} not returned",
        summary.saved,
        summary.skipped(),
        summary.partly_stored,
        summary.not_returned
    );
    Ok(summary)
}

/// Downloads the listed messages in batches, newest first as given, and saves
/// each batch with the progress. Before every batch it asks the budget whether
/// it may go on, and waits if not. `already` and `total` are for the progress
/// shown. Used by the first download and by the catch-up passes. When Gmail
/// answers nothing for a whole batch it backs off and asks again; with
/// `max_stalls` set it gives up after that many answers in a row, and counts
/// the rest as not returned. The first download passes `None` and never gives
/// up.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn download_listed<S: Secure>(
    session: &mut Session<S>,
    store: &Store,
    account_id: i64,
    pacing: &mut Pacing<'_, S>,
    folder: &str,
    uid_validity: u32,
    todo: &[&Listed],
    already: u32,
    total: u32,
    summary: &mut Summary,
    on_progress: &mut dyn FnMut(Progress),
    max_stalls: Option<u32>,
) -> Result<(), SyncError> {
    let mut stalls = 0u32;
    let mut done = already;
    let mut first = true;
    let mut rest: &[&Listed] = todo;
    while !rest.is_empty() {
        // May a batch start now? If not, this waits, then comes back.
        if pacing.wait_until_ready(session, done, total).await? {
            let (again, _) = examine(session, folder).await?;
            if again != uid_validity {
                log::warn!("sync: UIDVALIDITY changed during a wait");
                return Err(SyncError::MailboxReset);
            }
        }
        let size = pacing
            .batch_size()
            .unwrap_or(if first { FIRST_BATCH } else { LATER_BATCH });
        let (chunk, tail) = rest.split_at(size.min(rest.len()));
        let uids: Vec<u32> = chunk.iter().map(|l| l.uid).collect();
        let outcome = run_batch(session, store, account_id, &uids, summary).await;
        pacing.record_traffic()?;
        let outcome = match outcome {
            Ok(outcome) => outcome,
            Err(SyncError::ServerStopped) => {
                // Gmail answered nothing for the whole batch: most likely a
                // limit. Stay quiet for a while, then ask for the same batch.
                pacing.budget.note_throttled()?;
                stalls += 1;
                if max_stalls.is_some_and(|max| stalls >= max) {
                    // A catch-up pass must not wait for ever for mail that
                    // may be gone: the rest counts as not returned and is
                    // asked for again by a later pass.
                    summary.not_returned += count(rest.len());
                    break;
                }
                continue;
            }
            Err(other) => return Err(other),
        };
        pacing.budget.note_success()?;
        stalls = 0;
        first = false;
        rest = tail;
        done += count(chunk.len()) - outcome.not_returned;
        summary.not_returned += outcome.not_returned;
        on_progress(Progress {
            done,
            total,
            skipped: summary.skipped(),
        });
    }
    Ok(())
}

struct BatchOutcome {
    not_returned: u32,
}

/// Fetches, decodes and saves one batch.
async fn run_batch<S: Secure>(
    session: &mut Session<S>,
    store: &Store,
    account_id: i64,
    uids: &[u32],
    summary: &mut Summary,
) -> Result<BatchOutcome, SyncError> {
    // 1. Metadata for the whole batch. The count is checked: a stream can end
    //    early without an error.
    let (mut metas, failure) = fetch_meta(session, uids, &mut summary.pushed).await;
    if failure == Some(Failure::Fatal) {
        return Err(SyncError::Connection);
    }
    let have: HashSet<u32> = metas.iter().map(|m| m.uid).collect();
    let missing: Vec<u32> = uids.iter().copied().filter(|u| !have.contains(u)).collect();
    if !missing.is_empty() {
        log::warn!(
            "sync: batch of {} returned {}, fetching {} one by one",
            uids.len(),
            metas.len(),
            missing.len()
        );
    }
    // 2. What is missing is asked for one by one, so one message Gmail will
    //    not serve cannot stop the rest.
    let (mut broken, mut not_returned) = (0u32, 0u32);
    for uid in missing {
        let (rows, failure) = fetch_meta(session, &[uid], &mut summary.pushed).await;
        match (rows.is_empty(), failure) {
            (_, Some(Failure::Fatal)) => return Err(SyncError::Connection),
            (false, _) => metas.extend(rows),
            (true, Some(Failure::Soft)) => broken += 1,
            (true, None) => not_returned += 1,
        }
    }
    if metas.is_empty() {
        // Not one message of the batch could be read: a limit or an outage.
        return Err(SyncError::ServerStopped);
    }

    // 3. The text parts, one message at a time. A failure here leaves that
    //    message partly stored; it never stops the batch.
    let mut batch = Vec::with_capacity(metas.len());
    for meta in metas {
        let (Some(msgid), Some(thrid)) = (meta.msgid, meta.thrid) else {
            broken += 1;
            continue;
        };
        let headers = meta.headers.clone().unwrap_or_default();
        let plan = meta.plan.clone().unwrap_or_default();
        let mut message = NewMessage {
            gm_msgid: msgid,
            gm_thrid: thrid,
            uid: Some(meta.uid),
            labels: meta.labels.clone(),
            flags: meta.flags,
            internal_date: meta.internal_date,
            subject: headers.subject,
            from_addr: headers.from,
            to_addr: headers.to,
            cc_addr: headers.cc,
            reply_to: headers.reply_to,
            date_header: headers.date,
            message_id_header: headers.message_id,
            in_reply_to: headers.in_reply_to,
            references: headers.references,
            structure: plan.summary.clone(),
            attachment_count: plan.attachments,
            files: plan.files.clone(),
            ..NewMessage::default()
        };
        let mut partly = meta.headers.is_none() || meta.plan.is_none() || plan.left_out_too_big;
        if !plan.wanted.is_empty() {
            let sections: Vec<&str> = plan.wanted.iter().map(|p| p.section.as_str()).collect();
            match fetch_sections(session, meta.uid, &sections, &mut summary.pushed).await {
                Ok(parts) => {
                    for (part, raw) in plan.wanted.iter().zip(parts) {
                        let Some(raw) = raw else {
                            partly = true;
                            continue;
                        };
                        let (text, broken_text) = mime::decode_part(part, &raw);
                        partly |= broken_text;
                        if part.html {
                            message.body_html = text;
                        } else {
                            message.body_text = text;
                        }
                    }
                }
                Err(Failure::Fatal) => return Err(SyncError::Connection),
                Err(Failure::Soft) => partly = true,
            }
        }
        message.body_state = if partly {
            body_state::PARTLY
        } else {
            body_state::COMPLETE
        };
        batch.push(message);
    }

    // 4. One transaction: the batch and the progress together.
    let saved = store.save_batch(account_id, &batch)?;
    summary.saved += saved.saved;
    // `save_batch` checks the IDs again; the sync already left out any that
    // do not fit, so this is normally 0.
    summary.skipped_too_big += saved.skipped_too_big;
    summary.skipped_broken += broken;
    summary.partly_stored += count(
        batch
            .iter()
            .filter(|m| m.body_state == body_state::PARTLY)
            .count(),
    );
    Ok(BatchOutcome { not_returned })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sync_counts_are_written_with_thousands_separators() {
        assert_eq!(format_count(0), "0");
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1000), "1,000");
        assert_eq!(format_count(1_834), "1,834");
        assert_eq!(format_count(1_234_567), "1,234,567");
    }

    #[test]
    fn sync_message_counts_use_the_singular_for_one() {
        assert_eq!(format_messages(0), "0 messages");
        assert_eq!(format_messages(1), "1 message");
        assert_eq!(format_messages(2), "2 messages");
        assert_eq!(format_messages(1_834), "1,834 messages");
        assert_eq!(message_noun(1), "message");
        assert_eq!(message_noun(11), "messages");
    }

    #[test]
    fn sync_error_text_has_no_room_for_mail_or_secrets() {
        for error in [
            SyncError::NoAllMail,
            SyncError::MailboxReset,
            SyncError::IncompleteListing,
            SyncError::Connection,
            SyncError::ServerStopped,
            SyncError::NoChangeNumber,
            SyncError::FirstDownloadUnfinished,
        ] {
            assert!(!error.to_string().is_empty());
        }
    }
}
