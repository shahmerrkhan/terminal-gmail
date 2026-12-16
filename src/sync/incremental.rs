//! One catch-up pass: what changed in All Mail since the last pass.
//!
//! A pass reads the mailbox's change number (HIGHESTMODSEQ) and UIDVALIDITY
//! first. It then asks Gmail for every message that changed since the saved
//! number (`CHANGEDSINCE`, matched by X-GM-MSGID). Flags and labels of stored
//! mail are overwritten as they come (writing them twice changes nothing).
//! Mail not stored yet goes through the same download path as the first sync,
//! with the daily budget and its waits.
//!
//! **The change number is saved last.** It is the number read at the start of
//! the pass, never the highest number seen in the rows, and it is written only
//! after every new message found in the pass is stored. A pass that stops
//! early (Ctrl-C, a lost connection, a crash, a budget wait that never ends)
//! leaves the old number, so the next pass asks again and loses nothing. Mail
//! already stored is never fetched again.
//!
//! **Mail that left All Mail** (trash, spam, deleted) cannot be seen through
//! `CHANGEDSINCE`, so a full ID check compares Gmail's list with the stored
//! mail. It runs at the start of a run, after every reconnect, when Gmail
//! pushed an EXPUNGE (step 8b), when the counts disagree, and every 6 hours. Mail that is gone is only
//! MARKED removed (`removed_at`); the copy stays. Mail that comes back is
//! un-marked, without a download. Nothing is
//! marked unless the list is complete: rows plus unreadable rows must equal
//! the folder's size, checked again on a fresh EXAMINE, a few tries.
//!
//! The counts rule: Gmail's size must equal the stored mail that is not
//! removed plus the mail skipped on purpose (too big for the database,
//! unreadable). The skipped count is measured at every full check and kept in
//! `incremental_state`, so skipped mail does not make the counts differ forever.
//!
//! Only `BODY.PEEK` is used (by the download path), so nothing is marked read.
//! Syncing writes server state only. Mail content is never logged: only counts.

use std::collections::{HashMap, HashSet};
use std::pin::pin;

use async_imap::Session;
use futures_util::StreamExt;

use crate::imap::connect::Secure;
use crate::store::Store;
use crate::store::messages::ServerRow;

use super::initial::{
    Listed, Summary, SyncError, classify, count, download_listed, examine_mailbox, flags_of,
    is_pushed_line, labels_of, list_folders,
};
use super::pacing::Pacing;

/// The full ID check runs at least this often (seconds).
pub const FULL_CHECK_EVERY_SECS: i64 = 6 * 60 * 60;
/// A pass gives up on the rest of its downloads after Gmail answered this many
/// batches in a row with nothing (the mail may be gone). A later pass retries.
pub const STALLS_BEFORE_GIVING_UP: u32 = 3;
/// How many times a full list is tried before removals are skipped this pass.
pub const LISTING_TRIES: u32 = 3;

const FIELDS: &str = "(UID X-GM-MSGID X-GM-THRID FLAGS X-GM-LABELS)";

/// Why a full ID check ran.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FullReason {
    /// No change number is saved yet: this pass is the one-time baseline.
    NoBaseline,
    /// The first pass of a run.
    Start,
    /// Gmail's size is not the stored mail plus the skipped mail.
    CountsDiffer,
    /// The last full check is 6 hours old or older.
    SixHours,
    /// The connection was replaced, so anything may have happened while it was
    /// down, and Gmail's pushes for it were lost (step 8b).
    Reconnect,
    /// Gmail pushed an EXPUNGE while idling: mail left All Mail (step 8b).
    Expunge,
    /// A label was renamed or deleted, which may move no change number.
    LabelsChanged,
}

/// Why a pass runs. Decides whether it starts with a full ID check.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassKind {
    /// The first pass after the program starts.
    Start,
    /// The first pass on a new connection.
    Reconnect,
    /// A pass because Gmail pushed an EXPUNGE.
    Expunge,
    /// Any other pass: a timer, or a push that is not an EXPUNGE.
    Normal,
}

impl PassKind {
    fn forced_check(self) -> Option<FullReason> {
        match self {
            Self::Start => Some(FullReason::Start),
            Self::Reconnect => Some(FullReason::Reconnect),
            Self::Expunge => Some(FullReason::Expunge),
            Self::Normal => None,
        }
    }
}

/// What a pass did. Counts only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PassSummary {
    /// Rows `CHANGEDSINCE` returned.
    pub changed_rows: u32,
    /// Stored messages whose flags, labels or UID were rewritten.
    pub updated: u32,
    /// Messages that were marked removed and are back.
    pub revived: u32,
    /// Messages not stored yet that the pass set out to download.
    pub new_found: u32,
    pub saved: u32,
    /// New messages skipped on purpose (too big, unreadable by Gmail).
    pub skipped: u32,
    /// Asked for but never answered. Retried next pass; the number waits.
    pub not_returned: u32,
    /// Messages newly marked as removed from All Mail.
    pub marked_removed: u32,
    pub full_check: Option<FullReason>,
    /// A full check was due but Gmail's list never matched the folder's size,
    /// so nothing was marked or revived by it.
    pub removals_skipped: bool,
    /// The change number was written.
    pub number_saved: bool,
    /// Gmail pushed a changed message while the pass was fetching. It may not
    /// be in what the pass read, so another pass is due.
    pub pushed_during: bool,
    /// The saved label list changed.
    pub labels_changed: bool,
    /// Messages that moved to another tab. Set by `watch`, not by the pass.
    pub categories_changed: u32,
}

/// Runs one catch-up pass. `first_in_run` is true for the first pass after the
/// program starts, which always does the full ID check. If the future is
/// dropped, everything stored so far stays and the change number is unchanged.
pub async fn run_pass<S: Secure>(
    session: &mut Session<S>,
    store: &Store,
    account_id: i64,
    pacing: &mut Pacing<'_, S>,
    first_in_run: bool,
) -> Result<PassSummary, SyncError> {
    let kind = if first_in_run {
        PassKind::Start
    } else {
        PassKind::Normal
    };
    run_pass_for(session, store, account_id, pacing, kind).await
}

/// [`run_pass`] with the reason for the pass. `Start`, `Reconnect` and
/// `Expunge` always begin with a full ID check.
pub async fn run_pass_for<S: Secure>(
    session: &mut Session<S>,
    store: &Store,
    account_id: i64,
    pacing: &mut Pacing<'_, S>,
    kind: PassKind,
) -> Result<PassSummary, SyncError> {
    let progress = match store.sync_progress(account_id)? {
        Some(p) if p.complete => p,
        _ => return Err(SyncError::FirstDownloadUnfinished),
    };
    let folders = list_folders(session).await?;
    let label_gone = store.labels_disappeared(account_id, &folders.labels)?;
    let folder = folders.all_mail;
    let mailbox = examine_mailbox(session, &folder).await?;
    // Read once, now. This is the number that is saved at the end.
    let start_number = mailbox.highest_modseq.ok_or(SyncError::NoChangeNumber)?;
    let state = store.incremental_state(account_id)?.unwrap_or_default();
    let known_validity = if state.highest_modseq.is_some() {
        state.uidvalidity
    } else {
        progress.uidvalidity
    };
    if known_validity != 0 && known_validity != mailbox.uid_validity {
        log::warn!("sync: UIDVALIDITY changed, stopping");
        return Err(SyncError::MailboxReset);
    }
    let mut out = PassSummary::default();
    // Mail this pass already asked for, so a second look does not ask again.
    let mut tried: HashSet<u64> = HashSet::new();

    // 1. What changed since the saved number. No saved number: the full check
    //    below is the baseline.
    let mut late_saved = 0u32;
    if let Some(since) = state.highest_modseq {
        let (rows, unreadable) =
            fetch_rows(session, "1:*", Some(since), &mut out.pushed_during).await?;
        pacing.record_traffic()?;
        if unreadable > 0 {
            log::warn!(
                "sync: {unreadable} changed rows had no ID; the next full check repairs them"
            );
        }
        out.changed_rows = count(rows.len());
        let applied = store.apply_server_rows(account_id, &rows)?;
        out.updated += applied.updated;
        out.revived += applied.revived;
        let stored = store.stored_ids(account_id)?;
        let (listed, too_big) = unknown_rows(&rows, &stored, &tried);
        tried.extend(listed.iter().map(|l| l.msgid));
        out.skipped += too_big;
        out.new_found += count(listed.len());
        // Mail that arrived after EXAMINE is not in the size we compare to.
        let late: Vec<u64> = listed
            .iter()
            .filter(|l| mailbox.uid_next.is_some_and(|next| l.uid >= next))
            .map(|l| l.msgid)
            .collect();
        download_new(
            session,
            store,
            account_id,
            pacing,
            &folder,
            mailbox.uid_validity,
            &listed,
            &mut out,
        )
        .await?;
        if !late.is_empty() {
            let stored = store.stored_ids(account_id)?;
            late_saved = count(late.iter().filter(|id| stored.contains_key(id)).count());
        }
    }

    // 2. Is a full ID check due?
    let now = pacing.budget.clock().now();
    let reason = if state.highest_modseq.is_none() {
        Some(FullReason::NoBaseline)
    } else if let Some(forced) = kind.forced_check() {
        Some(forced)
    } else if label_gone {
        Some(FullReason::LabelsChanged)
    } else if now - state.last_full_check >= FULL_CHECK_EVERY_SECS {
        Some(FullReason::SixHours)
    } else {
        let expected = store
            .active_message_count(account_id)?
            .saturating_sub(late_saved)
            + state.skipped;
        (mailbox.exists != expected).then_some(FullReason::CountsDiffer)
    };
    out.full_check = reason;
    // The baseline needs its full check to finish; without it no number is
    // saved and the next pass tries again.
    let mut baseline_ok = reason != Some(FullReason::NoBaseline);
    if reason.is_some() {
        let finished = full_check(
            session,
            store,
            account_id,
            pacing,
            &folder,
            mailbox.uid_validity,
            &tried,
            &mut out,
        )
        .await?;
        out.removals_skipped = !finished;
        baseline_ok |= finished;
    }

    // The new label list is saved only once the mail has been read again for
    // a label that is gone; otherwise the next pass still sees the difference.
    if !(label_gone && out.removals_skipped) {
        out.labels_changed = store.save_label_list(account_id, &folders.labels)?;
    }

    // 3. The number, last. Everything new is stored, or nothing moves.
    if out.not_returned == 0 && baseline_ok {
        store.save_highest_modseq(account_id, start_number, mailbox.uid_validity)?;
        out.number_saved = true;
    }
    log::info!(
        "sync: pass done, {} changed rows, {} updated, {} new, {} saved, {} removed, {} back",
        out.changed_rows,
        out.updated,
        out.new_found,
        out.saved,
        out.marked_removed,
        out.revived
    );
    Ok(out)
}

/// The full ID check. Returns false if Gmail's list never matched the folder's
/// size: then nothing was marked, revived or updated by it.
#[allow(clippy::too_many_arguments)]
async fn full_check<S: Secure>(
    session: &mut Session<S>,
    store: &Store,
    account_id: i64,
    pacing: &mut Pacing<'_, S>,
    folder: &str,
    uid_validity: u32,
    tried: &HashSet<u64>,
    out: &mut PassSummary,
) -> Result<bool, SyncError> {
    let mut found = None;
    for attempt in 1..=LISTING_TRIES {
        // A fresh EXAMINE each time: the size may have moved.
        let mailbox = examine_mailbox(session, folder).await?;
        if mailbox.uid_validity != uid_validity {
            log::warn!("sync: UIDVALIDITY changed during a full check");
            return Err(SyncError::MailboxReset);
        }
        let (rows, unreadable) = if mailbox.exists == 0 {
            (Vec::new(), 0)
        } else {
            fetch_rows(session, "1:*", None, &mut out.pushed_during).await?
        };
        pacing.record_traffic()?;
        if count(rows.len()) + unreadable == mailbox.exists {
            found = Some((rows, unreadable));
            break;
        }
        log::warn!(
            "sync: full list has {} rows (+{unreadable} unreadable) but the folder has {} (try {attempt})",
            rows.len(),
            mailbox.exists
        );
    }
    let Some((rows, unreadable)) = found else {
        return Ok(false);
    };

    // Flags, labels and UIDs first; this also brings back removed mail.
    let applied = store.apply_server_rows(account_id, &rows)?;
    out.updated += applied.updated;
    out.revived += applied.revived;
    // Stored mail that Gmail no longer lists is marked, never deleted.
    let listed_ids: HashSet<u64> = rows.iter().map(|r| r.msgid).collect();
    let gone: Vec<u64> = store
        .active_ids(account_id)?
        .into_iter()
        .filter(|id| !listed_ids.contains(id))
        .collect();
    let now = pacing.budget.clock().now();
    out.marked_removed += store.mark_removed(account_id, &gone, now)?;
    // Mail that was never stored (missed, or skipped before) gets another try.
    let stored = store.stored_ids(account_id)?;
    let (listed, too_big) = unknown_rows(&rows, &stored, tried);
    out.skipped += too_big;
    out.new_found += count(listed.len());
    download_new(
        session,
        store,
        account_id,
        pacing,
        folder,
        uid_validity,
        &listed,
        out,
    )
    .await?;
    // What is still not stored is skipped on purpose; measure it, so the
    // counts rule can allow for it.
    let stored = store.stored_ids(account_id)?;
    let matched = count(
        rows.iter()
            .filter(|r| stored.contains_key(&r.msgid))
            .count(),
    );
    let skipped = (count(rows.len()) + unreadable).saturating_sub(matched);
    store.record_full_check(account_id, now, skipped)?;
    Ok(true)
}

/// Rows not stored yet and not asked for yet in this pass, newest first, and
/// how many of them cannot be stored because an ID does not fit the database.
fn unknown_rows(
    rows: &[ServerRow],
    stored: &HashMap<u64, Option<u32>>,
    tried: &HashSet<u64>,
) -> (Vec<Listed>, u32) {
    let mut listed: Vec<Listed> = rows
        .iter()
        .filter(|r| !stored.contains_key(&r.msgid) && !tried.contains(&r.msgid))
        .map(|r| Listed {
            uid: r.uid,
            msgid: r.msgid,
            thrid: r.thrid,
        })
        .collect();
    let before = listed.len();
    listed.retain(Listed::fits_the_database);
    let too_big = count(before - listed.len());
    // UIDs grow with arrival, so the highest UID is the newest.
    listed.sort_by_key(|l| std::cmp::Reverse(l.uid));
    (listed, too_big)
}

#[allow(clippy::too_many_arguments)]
async fn download_new<S: Secure>(
    session: &mut Session<S>,
    store: &Store,
    account_id: i64,
    pacing: &mut Pacing<'_, S>,
    folder: &str,
    uid_validity: u32,
    listed: &[Listed],
    out: &mut PassSummary,
) -> Result<(), SyncError> {
    if listed.is_empty() {
        return Ok(());
    }
    let todo: Vec<&Listed> = listed.iter().collect();
    let mut summary = Summary::default();
    let result = download_listed(
        session,
        store,
        account_id,
        pacing,
        folder,
        uid_validity,
        &todo,
        0,
        count(listed.len()),
        &mut summary,
        &mut |_| {},
        Some(STALLS_BEFORE_GIVING_UP),
    )
    .await;
    pacing.record_traffic()?;
    result?;
    out.pushed_during |= summary.pushed;
    out.saved += summary.saved;
    out.skipped += summary.skipped();
    out.not_returned += summary.not_returned;
    Ok(())
}

/// `UID FETCH set (UID X-GM-MSGID X-GM-THRID FLAGS X-GM-LABELS)`, with
/// `(CHANGEDSINCE n)` as a second list when `since` is given. Returns the rows
/// and how many had no UID or Gmail ID.
async fn fetch_rows<S: Secure>(
    session: &mut Session<S>,
    set: &str,
    since: Option<u64>,
    pushed: &mut bool,
) -> Result<(Vec<ServerRow>, u32), SyncError> {
    let query = match since {
        Some(n) => format!("{FIELDS} (CHANGEDSINCE {n})"),
        None => FIELDS.to_string(),
    };
    let stream = session.uid_fetch(set, query).await.map_err(|e| {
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
        if is_pushed_line(&fetch) {
            *pushed = true;
            continue;
        }
        match (fetch.uid, fetch.gmail_msg_id(), fetch.gmail_thr_id()) {
            (Some(uid), Some(&msgid), Some(&thrid)) => rows.push(ServerRow {
                msgid,
                thrid,
                uid,
                flags: flags_of(&fetch),
                labels: labels_of(&fetch),
            }),
            _ => unreadable += 1,
        }
    }
    Ok((rows, unreadable))
}
