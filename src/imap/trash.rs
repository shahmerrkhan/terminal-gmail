//! Reading Gmail's Trash folder (step 14b). The folder is opened with
//! `EXAMINE` and everything is read with `BODY.PEEK`, so nothing is marked
//! read and nothing is changed. No command here ever writes: there is no
//! `STORE`, `EXPUNGE` or `MOVE`. What is read is never saved: it goes to the
//! screen's memory only.
//!
//! A saved UID is only good while UIDVALIDITY is the same, and every answer is
//! checked against the X-GM-MSGID that was asked for. Nothing here logs a name,
//! a subject or a byte of mail.

use std::pin::pin;

use async_imap::Session;
use async_imap::imap_proto::SectionPath;
use futures_util::StreamExt;

use crate::imap::connect::Secure;
use crate::mime::{self, TextPart};
use crate::sync::initial::{Meta, fetch_meta, is_pushed_line};

/// Why a read of Trash did not work.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Fault {
    /// The connection is gone, or Gmail said no.
    Lost,
    /// Trash is not the folder it was: UIDVALIDITY changed.
    Changed,
    /// The list was cut short or had rows without an ID.
    Incomplete,
}

/// What `EXAMINE` said about Trash.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Opened {
    pub validity: u32,
    pub exists: u32,
}

/// One message of Trash: where it is now, and who it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Listed {
    pub uid: u32,
    pub msgid: u64,
    pub thrid: u64,
    /// Seconds since 1970 (Gmail's internal date); 0 if unknown.
    pub date: i64,
}

/// The text of one message.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Text {
    pub text: String,
    pub html: String,
    /// Something could not be read.
    pub partly: bool,
}

/// Opens Trash read-only.
pub async fn open<S: Secure>(session: &mut Session<S>, folder: &str) -> Result<Opened, Fault> {
    let mailbox = session.examine(folder).await.map_err(|_| Fault::Lost)?;
    Ok(Opened {
        validity: mailbox.uid_validity.unwrap_or(0),
        exists: mailbox.exists,
    })
}

/// Every message of Trash: UID, message ID, thread ID and date, no text. The
/// list must be complete, or a restore would leave old messages behind.
pub async fn list_all<S: Secure>(
    session: &mut Session<S>,
    opened: Opened,
) -> Result<Vec<Listed>, Fault> {
    if opened.exists == 0 {
        return Ok(Vec::new());
    }
    let stream = session
        .uid_fetch("1:*", "(X-GM-MSGID X-GM-THRID INTERNALDATE)")
        .await
        .map_err(|_| Fault::Lost)?;
    let mut stream = pin!(stream);
    let (mut rows, mut unreadable) = (Vec::new(), 0u32);
    while let Some(item) = stream.next().await {
        let fetch = item.map_err(|_| Fault::Lost)?;
        if is_pushed_line(&fetch) {
            continue;
        }
        match (fetch.uid, fetch.gmail_msg_id(), fetch.gmail_thr_id()) {
            (Some(uid), Some(&msgid), Some(&thrid)) => rows.push(Listed {
                uid,
                msgid,
                thrid,
                date: fetch.internal_date().map_or(0, |d| d.timestamp()),
            }),
            _ => unreadable += 1,
        }
    }
    if unreadable > 0 || u32::try_from(rows.len()).ok() != Some(opened.exists) {
        return Err(Fault::Incomplete);
    }
    Ok(rows)
}

/// Headers, flags, labels and structure of these messages.
pub(crate) async fn headers<S: Secure>(
    session: &mut Session<S>,
    uids: &[u32],
) -> Result<Vec<Meta>, Fault> {
    let mut pushed = false;
    let (rows, failure) = fetch_meta(session, uids, &mut pushed).await;
    match failure {
        Some(_) => Err(Fault::Lost),
        None => Ok(rows),
    }
}

/// The text parts of one message. `None`: Gmail answered, but not about this
/// message ID (it is gone, or the UID is another message now).
pub async fn text<S: Secure>(
    session: &mut Session<S>,
    uid: u32,
    msgid: u64,
    parts: &[TextPart],
) -> Result<Option<Text>, Fault> {
    let wanted: String = parts
        .iter()
        .map(|p| format!(" BODY.PEEK[{}]", p.section))
        .collect();
    let stream = session
        .uid_fetch(uid.to_string(), format!("(X-GM-MSGID{wanted})"))
        .await
        .map_err(|_| Fault::Lost)?;
    let mut stream = pin!(stream);
    let mut found: Option<Text> = None;
    while let Some(item) = stream.next().await {
        let fetch = item.map_err(|_| Fault::Lost)?;
        if fetch.gmail_msg_id() != Some(&msgid) {
            continue;
        }
        let mut text = Text::default();
        for part in parts {
            let path: Vec<u32> = part
                .section
                .split('.')
                .filter_map(|n| n.parse().ok())
                .collect();
            let Some(raw) = fetch.section(&SectionPath::Part(path, None)) else {
                text.partly = true;
                continue;
            };
            let (decoded, broken) = mime::decode_part(part, raw);
            text.partly |= broken;
            if part.html {
                text.html = decoded;
            } else {
                text.text = decoded;
            }
        }
        found = Some(text);
    }
    Ok(found)
}
