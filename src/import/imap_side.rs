//! Reading the other side of the check: the headers of every mail in All
//! Mail, over IMAP.
//!
//! Only `BODY.PEEK` is used, so nothing is marked read, and only the header
//! lines that the check compares are requested. Nothing is written to the
//! database. Mail content is never logged.

use std::collections::HashSet;
use std::fmt;
use std::pin::pin;

use async_imap::Session;
use futures_util::StreamExt;

use super::clean;
use super::matcher::ImapMail;
use crate::imap::connect::Secure;
use crate::sync::initial::{all_mail_name, examine, flags_of, labels_of, list_ids};

/// The header lines the check compares, as an IMAP section.
pub const CHECK_FIELDS: &str = "SUBJECT FROM DATE MESSAGE-ID";

/// Why the IMAP side could not be read. Carries no mail content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImapSideError {
    NoAllMail,
    Connection,
}

impl fmt::Display for ImapSideError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NoAllMail => "Gmail has no All Mail folder for this account.",
            Self::Connection => "The connection to Gmail failed while reading mail headers.",
        })
    }
}

impl std::error::Error for ImapSideError {}

/// How many UIDs go into one FETCH command.
const CHUNK: usize = 300;

/// What was read over IMAP.
#[derive(Debug, Default)]
pub struct ImapSide {
    pub mails: Vec<ImapMail>,
    /// Mails that could not be read (no IDs or no headers).
    pub unreadable: u64,
    /// Mails whose header lines were not asked for because they are stored.
    pub stored_skipped: u64,
}

/// Every mail of All Mail in cleaned-up form, and how many could not be read.
pub async fn fetch_imap_mails<S: Secure>(
    session: &mut Session<S>,
) -> Result<(Vec<ImapMail>, u64), ImapSideError> {
    let side = fetch_imap_side(session, &HashSet::new()).await?;
    Ok((side.mails, side.unreadable))
}

/// Lists the IDs of All Mail, then reads the header lines (and the server's
/// UID, flags, labels and date) of every mail whose message ID is not in
/// `stored`. Stored mail is not asked for again. Only `BODY.PEEK` is used.
pub async fn fetch_imap_side<S: Secure>(
    session: &mut Session<S>,
    stored: &HashSet<u64>,
) -> Result<ImapSide, ImapSideError> {
    let folder = all_mail_name(session).await.map_err(|e| match e {
        crate::sync::SyncError::NoAllMail => ImapSideError::NoAllMail,
        _ => ImapSideError::Connection,
    })?;
    let (_, exists) = examine(session, &folder)
        .await
        .map_err(|_| ImapSideError::Connection)?;
    if exists == 0 {
        return Ok(ImapSide::default());
    }
    let (listing, listing_unreadable) = list_ids(session)
        .await
        .map_err(|_| ImapSideError::Connection)?;
    // A short or damaged listing is not a base for matching.
    if u32::try_from(listing.len()).unwrap_or(u32::MAX) + listing_unreadable != exists {
        log::warn!("import: the listing does not add up to the folder size");
        return Err(ImapSideError::Connection);
    }
    let wanted: Vec<u32> = listing
        .iter()
        .filter(|l| !stored.contains(&l.msgid))
        .map(|l| l.uid)
        .collect();
    let mut side = ImapSide {
        stored_skipped: (listing.len() - wanted.len()) as u64,
        unreadable: u64::from(listing_unreadable),
        ..ImapSide::default()
    };
    for chunk in wanted.chunks(CHUNK) {
        let set = chunk
            .iter()
            .map(u32::to_string)
            .collect::<Vec<_>>()
            .join(",");
        let query = format!(
            "(UID X-GM-MSGID X-GM-THRID X-GM-LABELS FLAGS INTERNALDATE \
             BODY.PEEK[HEADER.FIELDS ({CHECK_FIELDS})])"
        );
        let stream = session.uid_fetch(set, query).await.map_err(|e| {
            log::warn!("import: header fetch failed: {e}");
            ImapSideError::Connection
        })?;
        let mut stream = pin!(stream);
        let mut got = 0usize;
        while let Some(item) = stream.next().await {
            let fetch = item.map_err(|e| {
                log::warn!("import: header stream failed: {e}");
                ImapSideError::Connection
            })?;
            got += 1;
            let parsed = fetch.header().and_then(clean::parse_headers);
            match (fetch.gmail_msg_id(), fetch.gmail_thr_id(), parsed) {
                (Some(&msg_id), Some(&thrid), Some(mut parsed)) => {
                    parsed.key.thread_id = Some(thrid);
                    side.mails.push(ImapMail {
                        msg_id,
                        key: parsed.key,
                        uid: fetch.uid,
                        flags: flags_of(&fetch),
                        labels: labels_of(&fetch),
                        internal_date: fetch.internal_date().map(|d| d.timestamp()),
                    });
                }
                _ => side.unreadable += 1,
            }
        }
        // A stream can end early without an error: do not match on less
        // than was asked for.
        if got < chunk.len() {
            log::warn!("import: a header fetch returned {got} of {}", chunk.len());
            return Err(ImapSideError::Connection);
        }
    }
    Ok(side)
}
