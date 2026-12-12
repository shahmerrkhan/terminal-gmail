//! `terminal-gmail diagnose`: asks Gmail what it supports, and with `--write`
//! tries one label removal on a test account to see whether the change
//! number (MODSEQ) moves.
//!
//! What is printed is features, folder markers and counts, never mail content
//! and never the names of the user's own labels. Nothing here downloads a
//! message body, so nothing is marked as read.

use std::collections::{BTreeMap, BTreeSet};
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

/// `diagnose --changes` lists every ID twice, so it also wants a small mailbox.
pub const MAX_CHANGES_MESSAGES: u32 = 500;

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

/// System label names that may be printed. Anything else is only counted, so a
/// user's own label name can never reach the screen.
const SYSTEM_LABELS: [&str; 7] = [
    "Inbox",
    "Sent",
    "Draft",
    "Important",
    "Starred",
    "Trash",
    "Spam",
];

/// Why a diagnose run stopped. No server text and no mail content.
#[derive(Debug, Clone, PartialEq, Eq)]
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
    /// All Mail is over [`MAX_CHANGES_MESSAGES`] (`diagnose --changes`).
    TooManyForChanges,
    /// The typed address did not match the account.
    NotConfirmed,
    /// The inbox has no message to test with. Nothing was changed.
    InboxEmpty,
    /// The inbox count says there are messages, but none of the messages in
    /// All Mail carries the Inbox label. Nothing was changed. The clues show
    /// what Gmail sent.
    InboxMessageNotFound(Box<Clues>),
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
            Self::TooManyForChanges => write!(
                f,
                "Refusing to run: All Mail has more than {MAX_CHANGES_MESSAGES} messages, so \
                 this does not look like a throwaway account. Nothing was changed."
            ),
            Self::NotConfirmed => f.write_str(
                "Refusing to write: the address you typed does not match the account. Nothing \
                 was changed.",
            ),
            Self::InboxEmpty => f.write_str(
                "The inbox is empty, so there is no message to test with. Nothing was changed.",
            ),
            Self::InboxMessageNotFound(clues) => {
                f.write_str(
                    "The inbox has messages, but no message in All Mail carries the Inbox \
                     label. Nothing was changed.\n",
                )?;
                clues.fmt(f)
            }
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
pub(crate) fn convert(error: async_imap::error::Error) -> DiagnoseError {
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
    /// The raw folder attribute tokens from LIST, with how often each came.
    /// Kept for the clues; not part of the normal output.
    pub list_tokens: Vec<(String, usize)>,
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

    let mut tokens: BTreeMap<String, usize> = BTreeMap::new();
    for name in &names {
        for attribute in name.attributes() {
            *tokens.entry(attribute_token(attribute)).or_default() += 1;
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
        list_tokens: tokens.into_iter().collect(),
        user_labels,
    })
}

/// The thread check reads only message and thread IDs. It skips All Mail
/// when it holds more messages than this.
pub const MAX_THREAD_MESSAGES: u32 = 2000;

/// What the thread-ID check saw: counts only, never an ID.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadReport {
    /// Set when All Mail was too big and nothing was read.
    pub skipped_messages: Option<u32>,
    pub messages_read: usize,
    pub with_thread_id: usize,
    pub distinct_threads: usize,
    /// How many thread IDs are the same number as their message's own ID.
    pub same_as_message_id: usize,
    /// How many thread IDs are too big for the database column (i64).
    pub too_big_for_database: usize,
}

impl ThreadReport {
    pub fn render(&self) -> String {
        if let Some(count) = self.skipped_messages {
            return format!(
                "Thread IDs: skipped (All Mail has {count} messages, over {MAX_THREAD_MESSAGES})\n"
            );
        }
        format!(
            "Thread IDs:\n  messages read: {}\n  with a thread ID: {}\n  distinct threads: {}\n  \
             thread ID same as message ID: {}\n  too big for the database: {}\n",
            self.messages_read,
            self.with_thread_id,
            self.distinct_threads,
            self.same_as_message_id,
            self.too_big_for_database
        )
    }
}

/// Reads the message ID and thread ID of every message in All Mail and
/// counts them. Opens All Mail with EXAMINE (read-only) and asks for IDs
/// only: no body, no flags, nothing is marked read and nothing is written.
/// Separate from [`read_only`], which selects no folder.
pub async fn thread_counts<S: Secure>(
    session: &mut Session<S>,
    report: &Report,
) -> Result<ThreadReport, DiagnoseError> {
    let all_mail = report.folder("\\All").ok_or(DiagnoseError::NoAllMail)?;
    let mut out = ThreadReport {
        skipped_messages: None,
        messages_read: 0,
        with_thread_id: 0,
        distinct_threads: 0,
        same_as_message_id: 0,
        too_big_for_database: 0,
    };
    if all_mail.messages > MAX_THREAD_MESSAGES {
        out.skipped_messages = Some(all_mail.messages);
        return Ok(out);
    }
    session.examine(&all_mail.name).await.map_err(convert)?;
    if all_mail.messages == 0 {
        return Ok(out);
    }
    let mut threads = BTreeSet::new();
    let mut stream = session
        .uid_fetch("1:*", "(X-GM-MSGID X-GM-THRID)")
        .await
        .map_err(convert)?;
    while let Some(item) = stream.next().await {
        let fetch = item.map_err(convert)?;
        out.messages_read += 1;
        if let Some(&thread) = fetch.gmail_thr_id() {
            out.with_thread_id += 1;
            threads.insert(thread);
            if fetch.gmail_msg_id() == Some(&thread) {
                out.same_as_message_id += 1;
            }
            if i64::try_from(thread).is_err() {
                out.too_big_for_database += 1;
            }
        }
    }
    out.distinct_threads = threads.len();
    Ok(out)
}

/// A folder attribute as Gmail sent it. Attributes are server flags, not user
/// text, but anything that does not look like a flag is hidden anyway.
fn attribute_token(attribute: &NameAttribute<'_>) -> String {
    let known = match attribute {
        NameAttribute::NoInferiors => "\\Noinferiors",
        NameAttribute::NoSelect => "\\Noselect",
        NameAttribute::Marked => "\\Marked",
        NameAttribute::Unmarked => "\\Unmarked",
        NameAttribute::All => "\\All",
        NameAttribute::Archive => "\\Archive",
        NameAttribute::Drafts => "\\Drafts",
        NameAttribute::Flagged => "\\Flagged",
        NameAttribute::Junk => "\\Junk",
        NameAttribute::Sent => "\\Sent",
        NameAttribute::Trash => "\\Trash",
        NameAttribute::Extension(text) => {
            let flag = text.starts_with('\\')
                && text.len() <= 24
                && text.chars().all(|c| c.is_ascii_alphanumeric() || c == '\\');
            return if flag {
                text.to_string()
            } else {
                "(other)".to_string()
            };
        }
        _ => "(other)",
    };
    known.to_string()
}

/// What the "newest inbox message not found" stop shows: counts and system
/// label tokens only. Never a user label name, a subject, a sender or a body.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Clues {
    /// Message count of INBOX, from STATUS.
    pub inbox_count: Option<u32>,
    /// Message count of All Mail, from STATUS.
    pub all_mail_count: Option<u32>,
    /// How many of the messages read carry the Inbox label.
    pub inbox_labelled: usize,
    pub messages_read: usize,
    pub messages_without_labels: usize,
    /// System label tokens as the library gave them, escaped, with counts.
    pub system_tokens: Vec<(String, usize)>,
    /// Tokens that start with a backslash but are not on the system list.
    pub other_backslash_tokens: usize,
    /// Labels that are not system labels. Their names are never kept.
    pub other_labels: usize,
    /// The raw folder attribute tokens from LIST.
    pub list_tokens: Vec<(String, usize)>,
}

enum LabelClass {
    /// A system label, already escaped for printing.
    System(String),
    OtherBackslash,
    Other,
}

/// Sorts a label into system, other backslash token, or user label. Only the
/// first kind ever keeps any text.
fn classify_label(label: &str) -> LabelClass {
    let stem = label.trim_matches(['"', '\\']);
    let prefix = &label[..label.len() - label.trim_start_matches(['"', '\\']).len()];
    let system = SYSTEM_LABELS.iter().any(|s| s.eq_ignore_ascii_case(stem));
    if system && prefix.contains('\\') {
        LabelClass::System(format!("{label:?}"))
    } else if label.starts_with('\\') {
        LabelClass::OtherBackslash
    } else {
        LabelClass::Other
    }
}

/// One All Mail message as read for the write test. The labels stay in
/// memory: they are only compared, never printed or logged.
struct Row {
    uid: u32,
    labels: Vec<String>,
}

/// Reads the labels of every message in the selected All Mail (at most
/// [`MAX_WRITE_MESSAGES`], checked before). Asks for labels only, so nothing
/// is marked read. Gmail's own label search is not used: it found nothing on
/// a real account while the labels read fine.
async fn read_all_mail<S: Secure>(session: &mut Session<S>) -> Result<Vec<Row>, DiagnoseError> {
    let mut stream = session
        .uid_fetch("1:*", "(X-GM-MSGID X-GM-LABELS)")
        .await
        .map_err(convert)?;
    let mut rows = Vec::new();
    while let Some(item) = stream.next().await {
        let fetch = item.map_err(convert)?;
        let labels = fetch
            .gmail_labels()
            .map_or_else(Vec::new, |l| l.iter().map(|x| x.to_string()).collect());
        rows.push(Row {
            uid: fetch.uid.ok_or(DiagnoseError::Unexpected)?,
            labels,
        });
    }
    Ok(rows)
}

/// Counts what was read. Only counts and system label tokens are kept.
fn build_clues(report: &Report, rows: &[Row]) -> Clues {
    let mut clues = Clues {
        inbox_count: report.folder("INBOX").map(|f| f.messages),
        all_mail_count: report.folder("\\All").map(|f| f.messages),
        list_tokens: report.list_tokens.clone(),
        messages_read: rows.len(),
        ..Clues::default()
    };
    let mut system: BTreeMap<String, usize> = BTreeMap::new();
    for row in rows {
        if row.labels.is_empty() {
            clues.messages_without_labels += 1;
        }
        if row.labels.iter().any(|l| is_inbox_label(l)) {
            clues.inbox_labelled += 1;
        }
        for label in &row.labels {
            match classify_label(label) {
                LabelClass::System(token) => *system.entry(token).or_default() += 1,
                LabelClass::OtherBackslash => clues.other_backslash_tokens += 1,
                LabelClass::Other => clues.other_labels += 1,
            }
        }
    }
    clues.system_tokens = system.into_iter().collect();
    log::warn!(
        "diagnose: no inbox-labelled message found (inbox={:?} all={:?} read={})",
        clues.inbox_count,
        clues.all_mail_count,
        clues.messages_read
    );
    clues
}

impl fmt::Display for Clues {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let show = |v: Option<u32>| v.map_or("unknown".to_string(), |n| n.to_string());
        writeln!(
            f,
            "Clues (counts and system label tokens only, never label names or mail):"
        )?;
        writeln!(f, "  INBOX messages (STATUS): {}", show(self.inbox_count))?;
        writeln!(
            f,
            "  All Mail messages (STATUS): {}",
            show(self.all_mail_count)
        )?;
        writeln!(
            f,
            "  Messages with the Inbox label found: {}",
            self.inbox_labelled
        )?;
        writeln!(
            f,
            "  All Mail messages read: {} (without any label: {})",
            self.messages_read, self.messages_without_labels
        )?;
        writeln!(f, "  System label tokens, escaped as Rust prints them:")?;
        if self.system_tokens.is_empty() {
            writeln!(f, "    none")?;
        }
        for (token, count) in &self.system_tokens {
            writeln!(f, "    {token} x{count}")?;
        }
        writeln!(
            f,
            "  Other tokens starting with a backslash: {}",
            self.other_backslash_tokens
        )?;
        writeln!(f, "  Other labels (names not shown): {}", self.other_labels)?;
        writeln!(f, "  LIST attribute tokens:")?;
        for (token, count) in &self.list_tokens {
            writeln!(f, "    {token} x{count}")?;
        }
        Ok(())
    }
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
    /// All labels, sorted. Kept in memory to compare before and after.
    labels: Vec<String>,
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
        let mut labels: Vec<String> = fetch
            .gmail_labels()
            .map_or_else(Vec::new, |l| l.iter().map(|x| x.to_string()).collect());
        labels.sort();
        seen = Some(Seen {
            message_id: fetch.gmail_msg_id().copied(),
            modseq: fetch.modseq,
            in_inbox: labels.iter().any(|x| is_inbox_label(x)),
            labels,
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

    // Selects All Mail. Every UID below is an All Mail UID.
    let before_box = mailbox_modseq(session, all_mail).await?;
    // Gmail's own label search found nothing on a real account, so the
    // newest inbox message is picked from the labels instead.
    let rows = read_all_mail(session).await?;
    let newest = rows
        .iter()
        .filter(|r| r.labels.iter().any(|l| is_inbox_label(l)))
        .map(|r| r.uid)
        .max();
    let Some(uid) = newest else {
        let clues = build_clues(report, &rows);
        return Err(DiagnoseError::InboxMessageNotFound(Box::new(clues)));
    };
    let before = message_state(session, uid).await?;
    let message_id = before.message_id;

    // The plain form Google documents.
    store(session, uid, "-X-GM-LABELS (\\Inbox)").await?;
    // From here on the label may be gone: always try to put it back.
    let observed = observe(session, all_mail, uid).await;
    // The library drops the server's OK/NO answer to a STORE, so a refusal
    // shows only as an unchanged message. Nothing was changed: stop.
    if matches!(&observed, Ok((after, _)) if after.in_inbox) {
        log::warn!("diagnose: label removal had no effect");
        return Err(DiagnoseError::Refused);
    }
    if !restore_label(session, uid).await {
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
        // Back means: same message, Inbox label present, and no other label
        // gained or lost.
        restored: final_seen.in_inbox
            && final_seen.message_id == before.message_id
            && final_seen.labels == before.labels,
    })
}

/// Puts the Inbox label back and checks by reading the message. The plain
/// form comes first; if the label is still missing, the quoted form (how Gmail
/// writes it) is tried once.
async fn restore_label<S: Secure>(session: &mut Session<S>, uid: u32) -> bool {
    for query in ["+X-GM-LABELS (\\Inbox)", "+X-GM-LABELS (\"\\\\Inbox\")"] {
        if store(session, uid, query).await.is_err() {
            continue;
        }
        if matches!(message_state(session, uid).await, Ok(seen) if seen.in_inbox) {
            return true;
        }
    }
    false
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

#[cfg(test)]
mod tests {
    use super::*;

    fn system(label: &str) -> Option<String> {
        match classify_label(label) {
            LabelClass::System(token) => Some(token),
            _ => None,
        }
    }

    #[test]
    fn system_labels_keep_their_escaped_form() {
        assert_eq!(system("\\Inbox").as_deref(), Some("\"\\\\Inbox\""));
        assert_eq!(system("\\\\Inbox").as_deref(), Some("\"\\\\\\\\Inbox\""));
        assert!(system("\"\\Inbox\"").is_some());
        assert!(system("\\sent").is_some());
    }

    #[test]
    fn other_labels_are_only_counted() {
        assert!(matches!(
            classify_label("Secret Project"),
            LabelClass::Other
        ));
        // A plain label that happens to be named like a system label.
        assert!(matches!(classify_label("Inbox"), LabelClass::Other));
        assert!(matches!(
            classify_label("\\Secret"),
            LabelClass::OtherBackslash
        ));
    }

    #[test]
    fn odd_attribute_text_is_hidden() {
        let odd = NameAttribute::Extension("Secret Project".into());
        assert_eq!(attribute_token(&odd), "(other)");
        let flag = NameAttribute::Extension("\\HasNoChildren".into());
        assert_eq!(attribute_token(&flag), "\\HasNoChildren");
    }
}
