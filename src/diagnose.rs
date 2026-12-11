//! `terminal-gmail diagnose`: asks Gmail what it supports, and with `--write`
//! tries one label removal on a test account to see whether the change
//! number (MODSEQ) moves.
//!
//! What is printed is features, folder markers and counts, never mail content
//! and never the names of the user's own labels. Nothing here downloads a
//! message body, so nothing is marked as read.

use std::fmt;
use std::pin::pin;

use async_imap::Session;
use async_imap::imap_proto::NameAttribute;
use async_imap::types::Name;
use futures_util::StreamExt;

use crate::imap::connect::Secure;

/// `--write` refuses to run when All Mail has more messages than this. A
/// throwaway account is small; a real mailbox is not.
pub const MAX_WRITE_MESSAGES: u32 = 200;

/// Folder markers (RFC 6154 special-use) worth reporting.
const MARKERS: [&str; 7] = [
    "\\All",
    "\\Drafts",
    "\\Sent",
    "\\Junk",
    "\\Trash",
    "\\Flagged",
    "\\Important",
];

/// Why a diagnose run stopped. No server text and no mail content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiagnoseError {
    /// The connection broke.
    Connection,
    /// The server refused a command.
    Refused,
    /// The server answered in a way this tool did not expect.
    Unexpected,
    /// No folder carries the `\All` marker.
    NoAllMail,
    /// All Mail is over [`MAX_WRITE_MESSAGES`].
    TooManyMessages,
    /// The typed address did not match the account.
    NotConfirmed,
    /// The inbox has no message to test with. Nothing was changed.
    InboxEmpty,
    /// The test removed the Inbox label and could not put it back.
    RestoreFailed { message_id: Option<u64> },
}

impl fmt::Display for DiagnoseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connection => f.write_str("The connection to Gmail broke."),
            Self::Refused => f.write_str("Gmail refused a command."),
            Self::Unexpected => f.write_str("Gmail gave an answer this tool does not understand."),
            Self::NoAllMail => f.write_str(
                "No folder has the \\All marker, so All Mail is hidden from IMAP. Check Gmail \
                 settings under Forwarding and POP/IMAP.",
            ),
            Self::TooManyMessages => write!(
                f,
                "Refusing to write: All Mail has more than {MAX_WRITE_MESSAGES} messages, so \
                 this does not look like a throwaway account. Nothing was changed."
            ),
            Self::NotConfirmed => f.write_str(
                "Refusing to write: the address you typed does not match the account. Nothing \
                 was changed.",
            ),
            Self::InboxEmpty => f.write_str(
                "The inbox is empty, so there is no message to test with. Nothing was changed.",
            ),
            Self::RestoreFailed { message_id } => {
                write!(
                    f,
                    "The Inbox label was removed from one message and could not be put back. \
                     Add the Inbox label again by hand in Gmail on the web"
                )?;
                match message_id {
                    Some(id) => write!(f, " (internal message ID {id})."),
                    None => f.write_str("."),
                }
            }
        }
    }
}

impl std::error::Error for DiagnoseError {}

/// Turns a library error into one of ours. The server's words are dropped.
fn convert(error: async_imap::error::Error) -> DiagnoseError {
    use async_imap::error::Error;
    let kind = match error {
        Error::ConnectionLost | Error::Io(_) => DiagnoseError::Connection,
        Error::No(_) | Error::Bad(_) => DiagnoseError::Refused,
        _ => DiagnoseError::Unexpected,
    };
    log::warn!("diagnose failed: {kind:?}");
    kind
}

/// One folder that can be selected, with its counts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Folder {
    /// A special-use marker such as `\All`, or `INBOX`.
    pub marker: String,
    /// The folder's own name. Only system folders are kept, never user labels.
    pub name: String,
    pub messages: u32,
    pub unseen: Option<u32>,
    pub highest_modseq: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Report {
    pub features: Vec<(&'static str, bool)>,
    pub folders: Vec<Folder>,
    /// How many folders are the user's own labels. Their names are not kept.
    pub user_labels: usize,
}

impl Report {
    pub fn feature(&self, name: &str) -> bool {
        self.features.iter().any(|(n, on)| *n == name && *on)
    }

    pub fn folder(&self, marker: &str) -> Option<&Folder> {
        self.folders.iter().find(|f| f.marker == marker)
    }

    pub fn all_mail_name(&self) -> Option<&str> {
        self.folder("\\All").map(|f| f.name.as_str())
    }

    /// Plain `key: value` lines.
    pub fn render(&self) -> String {
        let mut out = String::from("Features:\n");
        for (name, on) in &self.features {
            out.push_str(&format!("  {name}: {}\n", if *on { "yes" } else { "no" }));
        }
        out.push_str("Folders:\n");
        for f in &self.folders {
            out.push_str(&format!("  {}: messages={}", f.marker, f.messages));
            if let Some(n) = f.unseen {
                out.push_str(&format!(" unseen={n}"));
            }
            if let Some(n) = f.highest_modseq {
                out.push_str(&format!(" highestmodseq={n}"));
            }
            out.push('\n');
        }
        if self.folder("\\All").is_none() {
            out.push_str("  \\All: MISSING (All Mail is hidden from IMAP)\n");
        }
        out.push_str(&format!("  user labels: {}\n", self.user_labels));
        out
    }
}

/// Asks for features, folder markers and counts. Read-only: no folder is
/// selected and no message is fetched.
pub async fn read_only<S: Secure>(session: &mut Session<S>) -> Result<Report, DiagnoseError> {
    let caps = session.capabilities().await.map_err(convert)?;
    let condstore = caps.has_str("CONDSTORE");
    let features = vec![
        ("CONDSTORE", condstore),
        ("MOVE", caps.has_str("MOVE")),
        ("UIDPLUS", caps.has_str("UIDPLUS")),
        ("COMPRESS=DEFLATE", caps.has_str("COMPRESS=DEFLATE")),
        ("X-GM-EXT-1", caps.has_str("X-GM-EXT-1")),
    ];

    let mut names: Vec<Name> = Vec::new();
    {
        let mut stream = pin!(session.list(Some(""), Some("*")).await.map_err(convert)?);
        while let Some(item) = stream.next().await {
            names.push(item.map_err(convert)?);
        }
    }

    let mut folders = Vec::new();
    let mut user_labels = 0;
    for name in &names {
        if name
            .attributes()
            .iter()
            .any(|a| matches!(a, NameAttribute::NoSelect))
        {
            continue;
        }
        let Some(marker) = marker_of(name) else {
            user_labels += 1;
            continue;
        };
        let items = if condstore {
            "(MESSAGES UNSEEN HIGHESTMODSEQ)"
        } else {
            "(MESSAGES UNSEEN)"
        };
        let status = session.status(name.name(), items).await.map_err(convert)?;
        folders.push(Folder {
            marker,
            name: name.name().to_string(),
            messages: status.exists,
            unseen: status.unseen,
            highest_modseq: status.highest_modseq,
        });
    }
    Ok(Report {
        features,
        folders,
        user_labels,
    })
}

fn marker_of(name: &Name) -> Option<String> {
    if name.name().eq_ignore_ascii_case("INBOX") {
        return Some("INBOX".to_string());
    }
    name.attributes().iter().find_map(|a| match a {
        // The library turns the common markers into their own variants.
        NameAttribute::All => Some("\\All".to_string()),
        NameAttribute::Drafts => Some("\\Drafts".to_string()),
        NameAttribute::Sent => Some("\\Sent".to_string()),
        NameAttribute::Junk => Some("\\Junk".to_string()),
        NameAttribute::Trash => Some("\\Trash".to_string()),
        NameAttribute::Flagged => Some("\\Flagged".to_string()),
        // Anything else, such as `\Important`, arrives as plain text.
        NameAttribute::Extension(text) => MARKERS
            .iter()
            .find(|m| m.eq_ignore_ascii_case(text))
            .map(|m| (*m).to_string()),
        _ => None,
    })
}

/// The size check on its own, so the caller can refuse before asking the user
/// to type anything.
pub fn check_size(report: &Report) -> Result<(), DiagnoseError> {
    let all = report.folder("\\All").ok_or(DiagnoseError::NoAllMail)?;
    if all.messages > MAX_WRITE_MESSAGES {
        return Err(DiagnoseError::TooManyMessages);
    }
    Ok(())
}

fn check_write_allowed(report: &Report, account: &str, typed: &str) -> Result<(), DiagnoseError> {
    if !typed.trim().eq_ignore_ascii_case(account.trim()) {
        return Err(DiagnoseError::NotConfirmed);
    }
    check_size(report)
}

/// What the label-removal test saw.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WriteReport {
    /// The internal Gmail ID of the message used.
    pub message_id: Option<u64>,
    pub message_modseq: [Option<u64>; 3],
    pub mailbox_modseq: [Option<u64>; 3],
    pub left_inbox: bool,
    pub still_in_all_mail: bool,
    pub restored: bool,
}

impl WriteReport {
    /// Did the message's own MODSEQ go up when the label was removed?
    pub fn message_modseq_moved(&self) -> bool {
        moved(self.message_modseq[0], self.message_modseq[1])
    }

    pub fn mailbox_modseq_moved(&self) -> bool {
        moved(self.mailbox_modseq[0], self.mailbox_modseq[1])
    }

    pub fn render(&self) -> String {
        let yes = |b: bool| if b { "yes" } else { "no" };
        let show = |v: Option<u64>| v.map_or("none".to_string(), |n| n.to_string());
        let mut out = String::from("Label removal test:\n");
        if let Some(id) = self.message_id {
            out.push_str(&format!("  message id: {id}\n"));
        }
        out.push_str(&format!(
            "  message modseq: before={} after removal={} after restore={}\n",
            show(self.message_modseq[0]),
            show(self.message_modseq[1]),
            show(self.message_modseq[2]),
        ));
        out.push_str(&format!(
            "  All Mail highestmodseq: before={} after removal={} after restore={}\n",
            show(self.mailbox_modseq[0]),
            show(self.mailbox_modseq[1]),
            show(self.mailbox_modseq[2]),
        ));
        out.push_str(&format!(
            "  modseq moved on label removal: message={} folder={}\n",
            yes(self.message_modseq_moved()),
            yes(self.mailbox_modseq_moved()),
        ));
        out.push_str(&format!(
            "  Inbox label gone after removal: {}\n  still in All Mail: {}\n  label restored: {}\n",
            yes(self.left_inbox),
            yes(self.still_in_all_mail),
            yes(self.restored),
        ));
        if !self.message_modseq_moved() || !self.mailbox_modseq_moved() {
            out.push_str("  WARNING: MODSEQ did not move on label removal. Do not rely on it.\n");
        }
        out
    }
}

fn moved(before: Option<u64>, after: Option<u64>) -> bool {
    matches!((before, after), (Some(b), Some(a)) if a > b)
}

struct Seen {
    message_id: Option<u64>,
    modseq: Option<u64>,
    in_inbox: bool,
}

async fn message_state<S: Secure>(
    session: &mut Session<S>,
    uid: u32,
) -> Result<Seen, DiagnoseError> {
    let mut stream = session
        .uid_fetch(uid.to_string(), "(X-GM-MSGID X-GM-LABELS MODSEQ)")
        .await
        .map_err(convert)?;
    let mut seen = None;
    while let Some(item) = stream.next().await {
        let fetch = item.map_err(convert)?;
        seen = Some(Seen {
            message_id: fetch.gmail_msg_id().copied(),
            modseq: fetch.modseq,
            in_inbox: fetch
                .gmail_labels()
                .is_some_and(|l| l.iter().any(|x| is_inbox_label(x))),
        });
    }
    seen.ok_or(DiagnoseError::Unexpected)
}

async fn mailbox_modseq<S: Secure>(
    session: &mut Session<S>,
    all_mail: &str,
) -> Result<Option<u64>, DiagnoseError> {
    Ok(session
        .select(all_mail)
        .await
        .map_err(convert)?
        .highest_modseq)
}

async fn store<S: Secure>(
    session: &mut Session<S>,
    uid: u32,
    query: &str,
) -> Result<(), DiagnoseError> {
    let mut stream = pin!(
        session
            .uid_store(uid.to_string(), query)
            .await
            .map_err(convert)?
    );
    while let Some(item) = stream.next().await {
        item.map_err(convert)?;
    }
    Ok(())
}

/// Removes the Inbox label from the newest inbox message, records MODSEQ, and
/// puts the label back. Refuses unless the typed address matches the account
/// and All Mail is small. The label is restored even when a later step fails.
pub async fn write_test<S: Secure>(
    session: &mut Session<S>,
    report: &Report,
    account: &str,
    typed: &str,
) -> Result<WriteReport, DiagnoseError> {
    check_write_allowed(report, account, typed)?;
    let all_mail = report.all_mail_name().ok_or(DiagnoseError::NoAllMail)?;
    if report.folder("INBOX").is_none_or(|f| f.messages == 0) {
        return Err(DiagnoseError::InboxEmpty);
    }

    let before_box = mailbox_modseq(session, all_mail).await?;
    let uid = session
        .uid_search("X-GM-LABELS \\Inbox")
        .await
        .map_err(convert)?
        .into_iter()
        .max()
        .ok_or(DiagnoseError::InboxEmpty)?;
    let before = message_state(session, uid).await?;
    let message_id = before.message_id;

    store(session, uid, "-X-GM-LABELS (\\Inbox)").await?;
    // From here on the label is gone: always try to put it back.
    let observed = observe(session, all_mail, uid).await;
    let restore = store(session, uid, "+X-GM-LABELS (\\Inbox)").await;
    if restore.is_err() {
        log::error!("diagnose: label restore failed");
        return Err(DiagnoseError::RestoreFailed { message_id });
    }
    let (after, after_box) = observed?;
    let (final_seen, final_box) = observe(session, all_mail, uid).await?;

    Ok(WriteReport {
        message_id,
        message_modseq: [before.modseq, after.modseq, final_seen.modseq],
        mailbox_modseq: [before_box, after_box, final_box],
        left_inbox: !after.in_inbox,
        still_in_all_mail: true,
        restored: final_seen.in_inbox,
    })
}

async fn observe<S: Secure>(
    session: &mut Session<S>,
    all_mail: &str,
    uid: u32,
) -> Result<(Seen, Option<u64>), DiagnoseError> {
    let seen = message_state(session, uid).await?;
    let mailbox = mailbox_modseq(session, all_mail).await?;
    Ok((seen, mailbox))
}

/// Gmail sends the system label as `"\\Inbox"`, and the library keeps the
/// doubled backslash. Compare without any backslashes so both forms match.
fn is_inbox_label(label: &str) -> bool {
    label.trim_start_matches('\\').eq_ignore_ascii_case("Inbox")
}
