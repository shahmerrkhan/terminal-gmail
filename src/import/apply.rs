//! Step 7b-1, pass 2: saving the bodies of the mail that pass 1 matched.
//!
//! Only mail that can be saved COMPLETE is saved. Sync never fetches a stored
//! ID again, so a half-read row would stay half-read for ever. Anything that
//! cannot be read completely (a part over the size cap, a character set the
//! decoder does not know, too much nesting, a cut-off message) is not saved
//! and is left for the normal IMAP download.
//!
//! The file is untrusted and may have changed since pass 1, so every message
//! is read again at its offset, its headers are parsed again and matched
//! again, and it must still be the same IMAP mail. Nothing here keeps or
//! prints mail content, label text or names. Attachment names are never read.

use std::fs::File;
use std::io::{self, BufReader, Seek, SeekFrom};
use std::path::Path;
use std::time::SystemTime;

use mail_parser::{MessageParser, MimeHeaders, PartType};

use super::clean;
use super::matcher::{ImapMail, Outcome, Scan};
use super::mbox::{MAX_MESSAGE_BYTES, MboxReader};
use crate::lock::WriterLock;
use crate::mime::{self, MAX_TEXT_PART_OCTETS, TextPart, Transfer};
use crate::store::Store;
use crate::store::messages::{NewMessage, body_state};

/// The deepest multipart nesting that is read. Deeper: not saved.
pub const MAX_DEPTH: usize = 16;
/// The most parts of one message. More: not saved.
pub const MAX_PARTS: usize = 200;
/// A batch is written when it holds this many messages or this many bytes.
pub const BATCH_MESSAGES: usize = 100;
pub const BATCH_BYTES: usize = 8 * 1024 * 1024;

/// What the file looked like when pass 1 read it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileStamp {
    pub len: u64,
    pub modified: Option<SystemTime>,
}

impl FileStamp {
    pub fn of(path: &Path) -> io::Result<Self> {
        let meta = std::fs::metadata(path)?;
        if !meta.is_file() {
            return Err(io::Error::other("not a regular file"));
        }
        Ok(Self {
            len: meta.len(),
            modified: meta.modified().ok(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ApplyError {
    Io(io::ErrorKind),
    Store(String),
    /// The file is not the file pass 1 read.
    FileChanged,
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(kind) => write!(f, "Could not read the Takeout file: {kind}."),
            Self::Store(text) => write!(f, "Could not save: {text}"),
            Self::FileChanged => write!(
                f,
                "The Takeout file changed while it was being imported. What was saved before \
                 stays. Run the import again."
            ),
        }
    }
}

impl std::error::Error for ApplyError {}

/// What pass 2 did. Counts only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ApplyCounts {
    /// Matches to go through.
    pub total: u64,
    /// Matches gone through so far.
    pub done: u64,
    /// Rows really added.
    pub saved: u64,
    /// Not added because the row appeared in the meantime.
    pub already_there: u64,
    /// Could not be read completely: left for the normal IMAP download.
    pub incomplete: u64,
    /// Was not the same mail when read again: left for the IMAP download.
    pub changed: u64,
    /// An ID that does not fit the database.
    pub id_too_big: u64,
}

impl ApplyCounts {
    /// Matched mail that pass 2 did not save and sync will download.
    pub fn left_for_imap(&self) -> u64 {
        self.incomplete + self.changed + self.id_too_big
    }
}

/// Saves every unique match of `scan`. Holding the lock is required.
pub fn apply_matches(
    path: &Path,
    stamp: FileStamp,
    scan: &Scan,
    store: &Store,
    account_id: i64,
    _lock: &WriterLock,
    on_progress: &mut dyn FnMut(&ApplyCounts),
) -> Result<ApplyCounts, ApplyError> {
    let io = |e: io::Error| ApplyError::Io(e.kind());
    let check_file = || -> Result<(), ApplyError> {
        if FileStamp::of(path).map_err(io)? != stamp || scan.bytes_read != stamp.len {
            return Err(ApplyError::FileChanged);
        }
        Ok(())
    };
    check_file()?;
    let mut file = File::open(path).map_err(io)?;
    let mut counts = ApplyCounts {
        total: scan.matches.len() as u64,
        ..ApplyCounts::default()
    };
    let mut batch: Vec<NewMessage> = Vec::new();
    let mut batch_bytes = 0usize;
    for found in &scan.matches {
        counts.done += 1;
        file.seek(SeekFrom::Start(found.offset)).map_err(io)?;
        let reader = BufReader::with_capacity(256 * 1024, &mut file);
        let Some(message) = MboxReader::keeping(reader, MAX_MESSAGE_BYTES)
            .next()
            .transpose()
            .map_err(io)?
        else {
            counts.changed += 1;
            continue;
        };
        // Read again, parsed again, matched again: it must be the same mail.
        let imap = scan.matcher.mail(found.imap_index);
        if message.stray_data || message.header_too_big {
            counts.changed += 1;
            continue;
        }
        let same = clean::parse_headers(&message.header).is_some_and(|parsed| {
            clean::discarded(&parsed.labels).is_none()
                && matches!(
                    scan.matcher.classify(&parsed.key),
                    Outcome::One(index, diff) if index == found.imap_index && !diff.any()
                )
        });
        if !same {
            counts.changed += 1;
            continue;
        }
        if message.truncated || message.raw_too_big {
            counts.incomplete += 1;
            continue;
        }
        match build_message(&message.raw, &message.header, imap) {
            Some(new) => {
                batch_bytes += new.body_text.len() + new.body_html.len();
                batch.push(new);
            }
            None => counts.incomplete += 1,
        }
        if batch.len() >= BATCH_MESSAGES || batch_bytes >= BATCH_BYTES {
            flush(store, account_id, &mut batch, &mut counts)?;
            batch_bytes = 0;
            check_file()?;
            on_progress(&counts);
        }
    }
    flush(store, account_id, &mut batch, &mut counts)?;
    check_file()?;
    on_progress(&counts);
    Ok(counts)
}

fn flush(
    store: &Store,
    account_id: i64,
    batch: &mut Vec<NewMessage>,
    counts: &mut ApplyCounts,
) -> Result<(), ApplyError> {
    if batch.is_empty() {
        return Ok(());
    }
    let done = store
        .insert_if_absent(account_id, batch)
        .map_err(|e| ApplyError::Store(e.to_string()))?;
    counts.saved += u64::from(done.inserted);
    counts.already_there += u64::from(done.already_there);
    counts.id_too_big += u64::from(done.too_big);
    batch.clear();
    Ok(())
}

/// Builds the row for one message from the raw bytes after the separator
/// line (`raw`) and its header block. `None` when it cannot be saved
/// complete. The ID, UID, flags, labels and date come from the server's side
/// (`imap`), never from the file.
pub fn build_message(raw: &[u8], header: &[u8], imap: &ImapMail) -> Option<NewMessage> {
    let thread = imap.key.thread_id?;
    let parsed = MessageParser::default().parse(raw)?;
    if parsed.parts.len() > MAX_PARTS {
        return None;
    }
    let mut found = Found::default();
    walk(&parsed, raw, 0, 0, &mut found).ok()?;
    let headers = mime::parse_headers(header);
    Some(NewMessage {
        gm_msgid: imap.msg_id,
        gm_thrid: thread,
        uid: imap.uid,
        labels: imap.labels.clone(),
        flags: imap.flags,
        internal_date: imap.internal_date,
        subject: headers.subject,
        from_addr: headers.from,
        to_addr: headers.to,
        cc_addr: headers.cc,
        reply_to: headers.reply_to,
        date_header: headers.date,
        message_id_header: headers.message_id,
        in_reply_to: headers.in_reply_to,
        references: headers.references,
        structure: found.kinds.join(";"),
        body_text: found.text.unwrap_or_default(),
        body_html: found.html.unwrap_or_default(),
        body_state: body_state::COMPLETE,
        attachment_count: found.attachments,
    })
}

#[derive(Default)]
struct Found {
    kinds: Vec<String>,
    attachments: u32,
    text: Option<String>,
    html: Option<String>,
}

/// Follows the same rules as `mime::plan_parts` (the first text/plain and the
/// first text/html part that are not attachments; everything else that is not
/// text counts as an attachment) so both ways of getting a mail agree.
/// `Err` means the mail cannot be saved complete.
fn walk(
    message: &mail_parser::Message<'_>,
    raw: &[u8],
    index: usize,
    depth: usize,
    found: &mut Found,
) -> Result<(), ()> {
    if depth > MAX_DEPTH {
        return Err(());
    }
    let part = message.parts.get(index).ok_or(())?;
    let kind = |part: &mail_parser::MessagePart<'_>| -> (String, String) {
        part.content_type().map_or_else(
            || ("text".to_string(), "plain".to_string()),
            |t| {
                (
                    t.ctype().to_ascii_lowercase(),
                    t.subtype().unwrap_or("plain").to_ascii_lowercase(),
                )
            },
        )
    };
    match &part.body {
        PartType::Multipart(children) => {
            for child in children {
                walk(message, raw, *child as usize, depth + 1, found)?;
            }
            Ok(())
        }
        PartType::Text(_) | PartType::Html(_) => {
            let (_, subtype) = kind(part);
            let attachment = part
                .content_disposition()
                .is_some_and(|d| d.ctype().eq_ignore_ascii_case("attachment"));
            found
                .kinds
                .push(format!("text/{subtype}{}", if attachment { "*" } else { "" }));
            if attachment {
                found.attachments += 1;
                return Ok(());
            }
            let html = subtype == "html";
            if subtype != "plain" && !html {
                return Ok(());
            }
            if (html && found.html.is_some()) || (!html && found.text.is_some()) {
                return Ok(());
            }
            let (start, end) = (part.offset_body as usize, part.offset_end as usize);
            let slice = raw.get(start..end).ok_or(())?;
            if slice.len() > MAX_TEXT_PART_OCTETS as usize {
                return Err(());
            }
            let transfer = match part
                .content_transfer_encoding()
                .map(str::to_ascii_lowercase)
                .as_deref()
            {
                Some("base64") => Transfer::Base64,
                Some("quoted-printable") => Transfer::QuotedPrintable,
                _ => Transfer::Plain,
            };
            let charset = part
                .content_type()
                .and_then(|t| t.attribute("charset"))
                .unwrap_or_default()
                .to_string();
            let decoded_bytes = match transfer {
                Transfer::Plain => slice.to_vec(),
                Transfer::Base64 => mime::base64_decode(slice),
                Transfer::QuotedPrintable => mime::quoted_printable_decode(slice, false),
            };
            if !charset_is_safe(&charset, &decoded_bytes) {
                return Err(());
            }
            let text_part = TextPart {
                section: String::new(),
                html,
                transfer,
                charset,
                octets: u32::try_from(slice.len()).unwrap_or(u32::MAX),
            };
            let (text, broken) = mime::decode_part(&text_part, slice);
            if broken {
                return Err(());
            }
            if html {
                found.html = Some(text);
            } else {
                found.text = Some(text);
            }
            Ok(())
        }
        PartType::Binary(_) | PartType::InlineBinary(_) | PartType::Message(_) => {
            let (ty, subtype) = kind(part);
            found.kinds.push(format!("{ty}/{subtype}*"));
            found.attachments += 1;
            Ok(())
        }
    }
}

/// Whether the decoder reads these bytes in this character set without loss.
/// `mime::decode_charset` knows UTF-8 and the Latin-1 family only, and reads
/// windows-1252 as Latin-1, which would drop smart quotes. Anything else with
/// a non-ASCII byte is left for the IMAP download (a parked item).
fn charset_is_safe(charset: &str, bytes: &[u8]) -> bool {
    let name = charset.trim().trim_matches('"').to_ascii_lowercase();
    if name.starts_with("utf-16") || name.starts_with("utf-32") || name.starts_with("ucs") {
        return false;
    }
    if bytes.is_ascii() {
        return true;
    }
    match name.as_str() {
        "" | "us-ascii" | "ascii" | "utf-8" | "utf8" => true,
        "iso-8859-1" | "latin1" | "iso8859-1" | "iso-8859-15" => true,
        "windows-1252" | "cp1252" => !bytes.iter().any(|b| (0x80..=0x9f).contains(b)),
        _ => false,
    }
}
