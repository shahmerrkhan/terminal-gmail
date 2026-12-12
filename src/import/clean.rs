//! Cleaning of the five values that decide whether a Takeout message is the
//! same mail as one fetched over IMAP.
//!
//! Both sides go through the same code, starting from raw header bytes, so a
//! difference in the result is a real difference in the mail and not in how
//! it was read. Mail is untrusted: control characters are removed and no
//! value is ever used as a path.

use mail_parser::MessageParser;

/// The values compared for one message, in cleaned-up form.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MailKey {
    /// Without the angle brackets. `None` when the message has none.
    pub message_id: Option<String>,
    /// Gmail's conversation ID. From `X-GM-THRID` for Takeout, from FETCH for
    /// IMAP.
    pub thread_id: Option<u64>,
    /// The `Date` header as seconds since 1970 (UTC), so the same instant in
    /// two time zones is equal. `None` when missing or not a real date.
    pub date: Option<i64>,
    /// The address of the first sender, in lower case, without the name.
    pub sender: Option<String>,
    /// Decoded, with control characters removed and white space collapsed.
    /// An empty subject is a value like any other.
    pub subject: String,
}

/// What one header block says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHeaders {
    pub key: MailKey,
    /// The names in `X-Gmail-Labels` (Takeout only). Empty if absent.
    pub labels: Vec<String>,
}

/// Reads one header block. `None` when it holds no header at all.
pub fn parse_headers(raw: &[u8]) -> Option<ParsedHeaders> {
    let message = MessageParser::default().parse_headers(raw)?;
    let message_id = message
        .message_id()
        .map(clean_id)
        .filter(|id| !id.is_empty());
    let date = message
        .date()
        .filter(|d| d.is_valid())
        .map(|d| d.to_timestamp());
    let sender = message
        .from()
        .and_then(|a| a.first())
        .and_then(|a| a.address())
        .map(|a| clean_text(a).to_lowercase().replace(' ', ""))
        .filter(|a| !a.is_empty());
    let subject = message.subject().map(clean_text).unwrap_or_default();
    let thread_id = message.header_raw("X-GM-THRID").and_then(parse_digits);
    let labels = message
        .header_raw("X-Gmail-Labels")
        .map(split_labels)
        .unwrap_or_default();
    Some(ParsedHeaders {
        key: MailKey {
            message_id,
            thread_id,
            date,
            sender,
            subject,
        },
        labels,
    })
}

/// A Message-ID without control characters, white space and one pair of
/// angle brackets.
pub fn clean_id(text: &str) -> String {
    let text: String = text
        .chars()
        .filter(|c| !c.is_control() && !c.is_whitespace())
        .collect();
    let text = text.strip_prefix('<').unwrap_or(&text);
    text.strip_suffix('>').unwrap_or(text).to_string()
}

/// Removes control characters and collapses every run of white space to one
/// space.
pub fn clean_text(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut gap = false;
    for c in text.chars() {
        if c.is_whitespace() {
            gap = true;
        } else if !c.is_control() {
            if gap && !out.is_empty() {
                out.push(' ');
            }
            gap = false;
            out.push(c);
        }
    }
    out
}

/// A number made only of digits, or `None`.
fn parse_digits(text: &str) -> Option<u64> {
    let text = text.trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse().ok()
}

/// Splits the label line at commas that are not inside double quotes, so a
/// label such as `"Work, Home"` stays one label.
fn split_labels(text: &str) -> Vec<String> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for c in text.chars() {
        match c {
            '"' => {
                quoted = !quoted;
                current.push(c);
            }
            ',' if !quoted => parts.push(std::mem::take(&mut current)),
            _ => current.push(c),
        }
    }
    parts.push(current);
    parts
        .iter()
        .map(|l| clean_text(l).trim_matches('"').trim().to_string())
        .filter(|l| !l.is_empty())
        .collect()
}

/// Whether a Takeout label is one of the names Gmail itself uses (or a
/// category). Anything else is a user label or text we have never seen. Only
/// used to COUNT unfamiliar labels: they are saved nowhere.
pub fn is_familiar_label(label: &str) -> bool {
    const KNOWN: [&str; 14] = [
        "inbox",
        "sent",
        "drafts",
        "starred",
        "important",
        "chat",
        "spam",
        "trash",
        "unread",
        "opened",
        "archived",
        "scheduled",
        "snoozed",
        "muted",
    ];
    let lower = label.to_lowercase();
    KNOWN.contains(&lower.as_str()) || lower.starts_with("category ")
}

/// The kind of mail that is never saved locally.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Discarded {
    Spam,
    Trash,
}

/// Whether the labels say spam or trash. Trash wins if both are there.
///
/// The exact label text is NOT yet confirmed on a real Takeout file (the
/// first throwaway export had no spam or trash). `Spam` and `Trash` are what
/// Gmail's own labels are called; the match ignores case.
pub fn discarded(labels: &[String]) -> Option<Discarded> {
    let has = |name: &str| labels.iter().any(|l| l.eq_ignore_ascii_case(name));
    if has("Trash") {
        Some(Discarded::Trash)
    } else if has("Spam") {
        Some(Discarded::Spam)
    } else {
        None
    }
}
