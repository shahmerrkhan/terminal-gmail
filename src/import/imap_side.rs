//! Reading the other side of the check: the headers of every mail in All
//! Mail, over IMAP.
//!
//! Only `BODY.PEEK` is used, so nothing is marked read, and only the header
//! lines that the check compares are requested. Nothing is written to the
//! database. Mail content is never logged.

use std::fmt;
use std::pin::pin;

use async_imap::Session;
use futures_util::StreamExt;

use super::clean;
use super::matcher::ImapMail;
use crate::imap::connect::Secure;
use crate::sync::initial::{all_mail_name, examine};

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

/// Every mail of All Mail in cleaned-up form, and how many could not be read.
pub async fn fetch_imap_mails<S: Secure>(
    session: &mut Session<S>,
) -> Result<(Vec<ImapMail>, u64), ImapSideError> {
    let folder = all_mail_name(session).await.map_err(|e| match e {
        crate::sync::SyncError::NoAllMail => ImapSideError::NoAllMail,
        _ => ImapSideError::Connection,
    })?;
    let (_, exists) = examine(session, &folder)
        .await
        .map_err(|_| ImapSideError::Connection)?;
    if exists == 0 {
        return Ok((Vec::new(), 0));
    }
    let query = format!("(UID X-GM-MSGID X-GM-THRID BODY.PEEK[HEADER.FIELDS ({CHECK_FIELDS})])");
    let stream = session.uid_fetch("1:*", query).await.map_err(|e| {
        log::warn!("import check: header fetch failed: {e}");
        ImapSideError::Connection
    })?;
    let mut stream = pin!(stream);
    let (mut mails, mut unreadable) = (Vec::new(), 0u64);
    while let Some(item) = stream.next().await {
        let fetch = item.map_err(|e| {
            log::warn!("import check: header stream failed: {e}");
            ImapSideError::Connection
        })?;
        let parsed = fetch.header().and_then(clean::parse_headers);
        match (fetch.gmail_msg_id(), fetch.gmail_thr_id(), parsed) {
            (Some(&msg_id), Some(&thrid), Some(mut parsed)) => {
                parsed.key.thread_id = Some(thrid);
                mails.push(ImapMail {
                    msg_id,
                    key: parsed.key,
                });
            }
            _ => unreadable += 1,
        }
    }
    Ok((mails, unreadable))
}
