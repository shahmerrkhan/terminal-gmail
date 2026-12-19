//! Building outgoing mail (step 19): the starting text and headers of a reply,
//! reply all and forward, the checks before a message is queued, and the
//! finished message bytes. Everything here is a pure function of its inputs.
//!
//! Mail text is untrusted: control characters are removed from what is
//! quoted, and file names are cut to their last part. No `Bcc` header is ever
//! written; the Bcc addresses are only used for the SMTP envelope.

use std::str::FromStr;
use std::time::{Duration, UNIX_EPOCH};

use lettre::Message;
use lettre::address::Address;
use lettre::message::header::ContentType;
use lettre::message::{Attachment, Body, Mailbox, MultiPart, SinglePart};

use crate::store::outbox::{Draft, Kind, MAX_FILES_BYTES};

/// The longest a file name may be.
const NAME_CAP: usize = 120;
/// How many `References` ids are kept (the first one is always kept).
const REFERENCES_KEEP: usize = 20;
/// Gmail's limit on the finished message.
pub const GMAIL_MAX_MESSAGE: usize = 25 * 1024 * 1024;

/// A stored message, as far as a reply or forward needs it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Original {
    pub gm_msgid: u64,
    pub gm_thrid: u64,
    pub from: String,
    pub reply_to: String,
    pub to: String,
    pub cc: String,
    pub subject: String,
    pub date: String,
    pub message_id: String,
    pub references: String,
    pub body: String,
}

/// One address, with the name it was shown under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Person {
    pub name: String,
    pub addr: String,
}

impl Person {
    /// `Name <addr>` or just `addr`.
    pub fn show(&self) -> String {
        if self.name.is_empty() {
            self.addr.clone()
        } else if self
            .name
            .chars()
            .all(|c| c.is_alphanumeric() || c == ' ' || c == '.' || c == '-' || c == '\'')
        {
            format!("{} <{}>", self.name, self.addr)
        } else {
            format!(
                "\"{}\" <{}>",
                self.name.replace('\\', "\\\\").replace('"', "\\\""),
                self.addr
            )
        }
    }
}

fn strip_controls(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// Splits a header or typed list on commas that are outside quotes and angle
/// brackets, and reads each part as `Name <addr>`, `"Name" <addr>` or `addr`.
/// Parts without an `@` are kept with an empty address so a check can name
/// them; use [`check_address`] on the result.
pub fn parse_list(text: &str) -> Vec<Person> {
    let mut parts = Vec::new();
    let mut current = String::new();
    let (mut quoted, mut angle, mut escaped) = (false, false, false);
    for c in text.chars() {
        if escaped {
            current.push(c);
            escaped = false;
            continue;
        }
        match c {
            '\\' if quoted => {
                escaped = true;
                current.push(c);
            }
            '"' => {
                quoted = !quoted;
                current.push(c);
            }
            '<' if !quoted => {
                angle = true;
                current.push(c);
            }
            '>' if !quoted => {
                angle = false;
                current.push(c);
            }
            ',' | ';' if !quoted && !angle => parts.push(std::mem::take(&mut current)),
            _ => current.push(c),
        }
    }
    parts.push(current);
    parts
        .into_iter()
        .filter_map(|part| {
            let part = strip_controls(part.trim());
            if part.is_empty() {
                return None;
            }
            if let (Some(open), Some(close)) = (part.rfind('<'), part.rfind('>'))
                && open < close
            {
                let name = part[..open].trim().trim_matches('"').replace("\\\"", "\"");
                return Some(Person {
                    name,
                    addr: part[open + 1..close].trim().to_string(),
                });
            }
            Some(Person {
                name: String::new(),
                addr: part,
            })
        })
        .collect()
}

/// An address that SMTP and the header can carry: one `@`, no spaces or
/// control characters, accepted by the mail library.
pub fn check_address(addr: &str) -> bool {
    !addr.is_empty()
        && !addr.chars().any(|c| c.is_control() || c.is_whitespace())
        && addr.matches('@').count() == 1
        && Address::from_str(addr).is_ok()
}

fn list_text(people: &[Person]) -> String {
    people
        .iter()
        .map(Person::show)
        .collect::<Vec<_>>()
        .join(", ")
}

/// The address with case folded, a `+tag` removed, and (for Gmail only) dots
/// removed, so that a person's own address is recognised in its variants.
pub fn canonical(addr: &str) -> String {
    let addr = addr.trim().to_lowercase();
    let Some((local, domain)) = addr.rsplit_once('@') else {
        return addr;
    };
    let local = local.split('+').next().unwrap_or(local);
    if domain == "gmail.com" || domain == "googlemail.com" {
        format!("{}@gmail.com", local.replace('.', ""))
    } else {
        format!("{local}@{domain}")
    }
}

/// `Re: ` or `Fwd: ` once: an existing prefix of any case is replaced.
pub fn subject_with(prefix: &str, subject: &str) -> String {
    let mut rest = strip_controls(subject);
    loop {
        let trimmed = rest.trim_start();
        let lower = trimmed.to_lowercase();
        let cut = ["re:", "fwd:", "fw:"]
            .iter()
            .find(|p| lower.starts_with(**p))
            .map(|p| p.len());
        match cut {
            Some(n) => rest = trimmed[n..].to_string(),
            None => break,
        }
    }
    format!("{prefix}{}", rest.trim())
}

/// `References` for a reply: the original's, then its own id, cut to the last
/// 20 and always keeping the first.
pub fn references_for(references: &str, message_id: &str) -> String {
    let mut ids: Vec<&str> = references.split_whitespace().collect();
    let id = message_id.trim();
    if !id.is_empty() {
        ids.push(id);
    }
    if ids.len() > REFERENCES_KEEP {
        let first = ids[0];
        let tail = &ids[ids.len() - (REFERENCES_KEEP - 1)..];
        let mut kept = vec![first];
        kept.extend_from_slice(tail);
        ids = kept;
    }
    strip_controls(&ids.join(" "))
}

/// The text to quote: the plain part, else the readable form of the HTML.
pub fn readable(text: &str, html: &str) -> String {
    if !text.trim().is_empty() {
        return text.to_string();
    }
    if html.trim().is_empty() {
        return String::new();
    }
    let doc = crate::render::html_to_doc(html);
    doc.paras
        .iter()
        .map(|para| para.iter().map(|p| p.text.as_str()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n")
}

fn quote(text: &str) -> String {
    let mut out = String::new();
    for line in text.lines() {
        let line: String = line
            .chars()
            .filter(|c| !c.is_control() || *c == '\t')
            .collect();
        if line.is_empty() {
            out.push_str(">\n");
        } else {
            out.push_str("> ");
            out.push_str(&line);
            out.push('\n');
        }
    }
    out
}

fn is_me(addr: &str, me: &str) -> bool {
    canonical(addr) == canonical(me)
}

/// The starting draft of a reply or reply all.
pub fn reply(original: &Original, all: bool, me: &str) -> Draft {
    let from = parse_list(&original.from);
    let reply_to = parse_list(&original.reply_to);
    let from_addr = from.first().map(|p| p.addr.clone()).unwrap_or_default();
    let mut reply_to_used = false;
    let mut to: Vec<Person> = if from.first().is_some_and(|p| is_me(&p.addr, me)) {
        // Answering one's own mail: it goes to the people it went to.
        parse_list(&original.to)
    } else if let Some(first) = reply_to.first() {
        reply_to_used =
            !is_me(&first.addr, &from_addr) && canonical(&first.addr) != canonical(&from_addr);
        reply_to.clone()
    } else {
        from.clone()
    };
    let mut cc = Vec::new();
    if all {
        for p in parse_list(&original.to)
            .into_iter()
            .chain(parse_list(&original.cc))
        {
            cc.push(p);
        }
    }
    let mut seen: Vec<String> = Vec::new();
    let mut unique = |list: Vec<Person>, drop_me: bool| -> Vec<Person> {
        let mut out = Vec::new();
        for p in list {
            let key = canonical(&p.addr);
            if (drop_me && is_me(&p.addr, me)) || seen.contains(&key) {
                continue;
            }
            seen.push(key);
            out.push(p);
        }
        out
    };
    // `me` stays in To only when it is the only one there (a note to self).
    let only_me = to.iter().all(|p| is_me(&p.addr, me));
    to = unique(to, !only_me);
    let cc = unique(cc, true);
    let date = strip_controls(&original.date);
    let who = from
        .first()
        .map(|p| {
            if p.name.is_empty() {
                p.addr.clone()
            } else {
                p.name.clone()
            }
        })
        .unwrap_or_default();
    let body = format!(
        "\n\nOn {date}, {} wrote:\n{}",
        strip_controls(&who),
        quote(&original.body)
    );
    Draft {
        kind: if all { Kind::ReplyAll } else { Kind::Reply },
        source_gm_msgid: Some(original.gm_msgid),
        source_gm_thrid: Some(original.gm_thrid),
        to_list: list_text(&to),
        cc_list: list_text(&cc),
        bcc_list: String::new(),
        subject: subject_with("Re: ", &original.subject),
        body,
        in_reply_to: strip_controls(original.message_id.trim()),
        references_list: references_for(&original.references, &original.message_id),
        reply_to_used,
    }
}

/// The starting draft of a forward: no recipients, a new thread.
pub fn forward(original: &Original) -> Draft {
    let body = format!(
        "\n\n---------- Forwarded message ----------\nFrom: {}\nDate: {}\nSubject: {}\nTo: {}\n\n{}",
        strip_controls(&original.from),
        strip_controls(&original.date),
        strip_controls(&original.subject),
        strip_controls(&original.to),
        original
            .body
            .chars()
            .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
            .collect::<String>()
    );
    Draft {
        kind: Kind::Forward,
        source_gm_msgid: Some(original.gm_msgid),
        source_gm_thrid: Some(original.gm_thrid),
        subject: subject_with("Fwd: ", &original.subject),
        body,
        ..Draft::blank()
    }
}

/// Why a message cannot be queued yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Problem {
    NoRecipient,
    BadAddress,
    TooBig,
    /// A forwarded original has not been fetched yet.
    FilesPending,
    BuildFailed,
}

impl Problem {
    pub fn words(self) -> &'static str {
        match self {
            Self::NoRecipient => "Add at least one address in To, Cc or Bcc.",
            Self::BadAddress => "One of the addresses is not valid.",
            Self::TooBig => "The files are too big to send (18 MB in total).",
            Self::FilesPending => "Waiting for the forwarded files to download.",
            Self::BuildFailed => "The message could not be built.",
        }
    }
}

/// Things worth one question before sending.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Ask {
    EmptySubject,
    EmptyBody,
    MissingAttachment,
}

pub fn asks(draft: &Draft, files: usize) -> Vec<Ask> {
    let mut out = Vec::new();
    if draft.subject.trim().is_empty() {
        out.push(Ask::EmptySubject);
    }
    if draft.body.trim().is_empty() && files == 0 {
        out.push(Ask::EmptyBody);
    }
    let lower = draft.body.to_lowercase();
    let own_text: String = lower
        .lines()
        .filter(|l| !l.starts_with('>'))
        .collect::<Vec<_>>()
        .join(" ");
    if files == 0 && (own_text.contains("attached") || own_text.contains("attachment")) {
        out.push(Ask::MissingAttachment);
    }
    out
}

/// All addresses of the message, each once (case-insensitive), To then Cc
/// then Bcc. Err when there is none or one is not valid.
pub fn recipients(draft: &Draft) -> Result<Vec<String>, Problem> {
    let mut out: Vec<String> = Vec::new();
    for list in [&draft.to_list, &draft.cc_list, &draft.bcc_list] {
        for person in parse_list(list) {
            if !check_address(&person.addr) {
                return Err(Problem::BadAddress);
            }
            if !out.iter().any(|a| a.eq_ignore_ascii_case(&person.addr)) {
                out.push(person.addr);
            }
        }
    }
    if out.is_empty() {
        return Err(Problem::NoRecipient);
    }
    Ok(out)
}

/// An attached file as the builder needs it.
#[derive(Debug, Clone)]
pub struct File {
    pub name: String,
    pub mime: String,
    pub data: Vec<u8>,
}

/// A file name that is safe to put in a header and never a path: the last
/// part only, no control characters, cut to a length.
pub fn safe_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or(name);
    let cleaned: String = last.chars().filter(|c| !c.is_control()).collect();
    let cleaned: String = cleaned.trim().chars().take(NAME_CAP).collect();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        "attachment".to_string()
    } else {
        cleaned
    }
}

/// A type from the extension, never from the contents.
pub fn mime_for(name: &str) -> &'static str {
    let ext = name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    match ext.as_str() {
        "txt" | "log" => "text/plain",
        "md" => "text/markdown",
        "csv" => "text/csv",
        "html" | "htm" => "text/html",
        "pdf" => "application/pdf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "gif" => "image/gif",
        "webp" => "image/webp",
        "zip" => "application/zip",
        "json" => "application/json",
        "doc" => "application/msword",
        "docx" => "application/vnd.openxmlformats-officedocument.wordprocessingml.document",
        "xls" => "application/vnd.ms-excel",
        "xlsx" => "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        _ => "application/octet-stream",
    }
}

/// What [`build`] makes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Built {
    pub message_id: String,
    pub date_header: String,
    pub raw: Vec<u8>,
}

/// A new `Message-ID` for this account, from random bytes.
pub fn new_message_id(account: &str, random: [u8; 16]) -> String {
    let domain = account
        .rsplit_once('@')
        .map(|(_, d)| d)
        .filter(|d| {
            !d.is_empty()
                && d.chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        })
        .unwrap_or("localhost");
    let hex: String = random.iter().map(|b| format!("{b:02x}")).collect();
    format!("<{hex}@{domain}>")
}

fn mailbox(person: &Person) -> Result<Mailbox, Problem> {
    let addr = Address::from_str(&person.addr).map_err(|_| Problem::BadAddress)?;
    let name = if person.name.is_empty() {
        None
    } else {
        Some(person.name.clone())
    };
    Ok(Mailbox::new(name, addr))
}

/// The SMTP envelope: the account as sender, every address once as recipient.
pub fn envelope(from: &str, recipients: &[String]) -> Result<lettre::address::Envelope, Problem> {
    let from = Address::from_str(from).map_err(|_| Problem::BadAddress)?;
    let to = recipients
        .iter()
        .map(|a| Address::from_str(a).map_err(|_| Problem::BadAddress))
        .collect::<Result<Vec<_>, _>>()?;
    lettre::address::Envelope::new(Some(from), to).map_err(|_| Problem::BadAddress)
}

/// Builds the finished message. There is no `Bcc` header of any kind: with no
/// To and no Cc, `To: undisclosed-recipients:;` stands in. `now` and
/// `message_id` are fixed by the caller, once, so every retry sends the same
/// bytes.
pub fn build(
    from: &str,
    draft: &Draft,
    files: &[File],
    message_id: &str,
    now: i64,
) -> Result<Built, Problem> {
    let everyone = recipients(draft)?;
    let total: usize = files.iter().map(|f| f.data.len()).sum();
    if total > MAX_FILES_BYTES {
        return Err(Problem::TooBig);
    }
    let from_addr = Address::from_str(from).map_err(|_| Problem::BadAddress)?;
    let when = UNIX_EPOCH + Duration::from_secs(u64::try_from(now).unwrap_or(0));
    let mut builder = Message::builder()
        .from(Mailbox::new(None, from_addr))
        .subject(strip_controls(&draft.subject))
        .message_id(Some(message_id.to_string()))
        .date(when)
        .envelope(envelope(from, &everyone)?);
    let to = parse_list(&draft.to_list);
    let cc = parse_list(&draft.cc_list);
    for person in &to {
        builder = builder.to(mailbox(person)?);
    }
    for person in &cc {
        builder = builder.cc(mailbox(person)?);
    }
    if !draft.in_reply_to.trim().is_empty() {
        builder = builder.in_reply_to(strip_controls(draft.in_reply_to.trim()));
    }
    if !draft.references_list.trim().is_empty() {
        builder = builder.references(strip_controls(draft.references_list.trim()));
    }
    let text: String = draft
        .body
        .chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect::<String>()
        .replace("\r\n", "\n")
        .replace('\n', "\r\n");
    let text_part = SinglePart::builder()
        .header(ContentType::parse("text/plain; charset=utf-8").map_err(|_| Problem::BuildFailed)?)
        .body(text);
    let message = if files.is_empty() {
        builder.singlepart(text_part)
    } else {
        let mut multi = MultiPart::mixed().singlepart(text_part);
        for file in files {
            let kind = ContentType::parse(&file.mime)
                .or_else(|_| ContentType::parse("application/octet-stream"))
                .map_err(|_| Problem::BuildFailed)?;
            multi = multi.singlepart(
                Attachment::new(safe_name(&file.name)).body(Body::new(file.data.clone()), kind),
            );
        }
        builder.multipart(multi)
    }
    .map_err(|_| Problem::BuildFailed)?;
    let mut raw = message.formatted();
    if to.is_empty() && cc.is_empty() {
        let mut with = b"To: undisclosed-recipients:;\r\n".to_vec();
        with.extend_from_slice(&raw);
        raw = with;
    }
    if raw.len() > GMAIL_MAX_MESSAGE {
        return Err(Problem::TooBig);
    }
    let date_header = header_value(&raw, "date").unwrap_or_default();
    Ok(Built {
        message_id: message_id.to_string(),
        date_header,
        raw,
    })
}

/// The value of one header of a finished message (first one, unfolded).
pub fn header_value(raw: &[u8], name: &str) -> Option<String> {
    let end = raw
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(raw.len());
    let head = String::from_utf8_lossy(&raw[..end]);
    let mut found: Option<String> = None;
    for line in head.split("\r\n") {
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some(value) = found.as_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
        } else if found.is_some() {
            break;
        } else if let Some((n, v)) = line.split_once(':')
            && n.eq_ignore_ascii_case(name)
        {
            found = Some(v.trim().to_string());
        }
    }
    found
}

#[cfg(test)]
mod tests {
    use super::*;

    const ME: &str = "me@gmail.com";

    fn original() -> Original {
        Original {
            gm_msgid: 11,
            gm_thrid: 22,
            from: "Ann Lee <ann@example.test>".into(),
            reply_to: String::new(),
            to: "me@gmail.com, Bob <bob@example.test>".into(),
            cc: "carol@example.test".into(),
            subject: "Lunch?".into(),
            date: "Mon, 14 Dec 2026 10:00:00 +0000".into(),
            message_id: "<m1@example.test>".into(),
            references: "<m0@example.test>".into(),
            body: "Are you free?\n\nAnn".into(),
        }
    }

    #[test]
    fn compose_reply_goes_to_the_sender_with_quoted_text_and_threading() {
        let d = reply(&original(), false, ME);
        assert_eq!(d.to_list, "Ann Lee <ann@example.test>");
        assert_eq!(d.cc_list, "");
        assert_eq!(d.subject, "Re: Lunch?");
        assert_eq!(d.in_reply_to, "<m1@example.test>");
        assert_eq!(d.references_list, "<m0@example.test> <m1@example.test>");
        assert!(d.body.starts_with(
            "\n\nOn Mon, 14 Dec 2026 10:00:00 +0000, Ann Lee wrote:\n> Are you free?\n>\n> Ann\n"
        ));
        assert!(!d.reply_to_used);
        assert_eq!(d.kind, Kind::Reply);
    }

    #[test]
    fn compose_reply_prefix_is_added_once() {
        assert_eq!(subject_with("Re: ", "Re: Re: hi"), "Re: hi");
        assert_eq!(subject_with("Re: ", "RE: hi"), "Re: hi");
        assert_eq!(subject_with("Fwd: ", "Fwd: Re: hi"), "Fwd: hi");
        assert_eq!(subject_with("Fwd: ", "FW: hi"), "Fwd: hi");
        assert_eq!(subject_with("Re: ", "hi\u{1b}[0m"), "Re: hi[0m");
    }

    #[test]
    fn compose_reply_all_drops_me_in_every_form_and_duplicates() {
        let mut o = original();
        o.to = "Me <Me.Self+news@googlemail.com>, bob@example.test, ann@example.test".into();
        o.cc = "BOB@example.test, carol@example.test".into();
        let d = reply(&o, true, "me.self@gmail.com");
        assert_eq!(d.to_list, "Ann Lee <ann@example.test>");
        assert_eq!(d.cc_list, "bob@example.test, carol@example.test");
        assert_eq!(d.kind, Kind::ReplyAll);
    }

    #[test]
    fn compose_reply_to_header_is_used_and_marked_when_it_differs() {
        let mut o = original();
        o.reply_to = "Lists <list@other.test>".into();
        let d = reply(&o, false, ME);
        assert_eq!(d.to_list, "Lists <list@other.test>");
        assert!(d.reply_to_used);
        // The same address as From is not marked.
        o.reply_to = "ANN@example.test".into();
        assert!(!reply(&o, false, ME).reply_to_used);
    }

    #[test]
    fn compose_reply_to_my_own_mail_goes_to_the_people_it_went_to() {
        let mut o = original();
        o.from = "me@gmail.com".into();
        o.to = "bob@example.test".into();
        let d = reply(&o, false, ME);
        assert_eq!(d.to_list, "bob@example.test");
    }

    #[test]
    fn compose_references_keep_the_first_and_the_last_nineteen() {
        let refs: Vec<String> = (0..30).map(|i| format!("<r{i}@x>")).collect();
        let out = references_for(&refs.join(" "), "<new@x>");
        let ids: Vec<&str> = out.split(' ').collect();
        assert_eq!(ids.len(), 20);
        assert_eq!(ids[0], "<r0@x>");
        assert_eq!(ids[19], "<new@x>");
        assert_eq!(ids[1], "<r12@x>");
    }

    #[test]
    fn compose_forward_has_no_recipients_and_a_header_block_and_a_new_thread() {
        let d = forward(&original());
        assert_eq!(d.to_list, "");
        assert_eq!(d.subject, "Fwd: Lunch?");
        assert!(d.in_reply_to.is_empty() && d.references_list.is_empty());
        assert!(d.body.contains("---------- Forwarded message ----------\nFrom: Ann Lee <ann@example.test>\nDate: Mon, 14 Dec 2026 10:00:00 +0000\nSubject: Lunch?\nTo: "));
        assert!(d.body.ends_with("Are you free?\n\nAnn"));
        assert_eq!(d.kind, Kind::Forward);
    }

    #[test]
    fn compose_quoted_text_has_control_characters_removed() {
        let mut o = original();
        o.body = "hi\u{1b}[31m red\u{0}\nnext".into();
        let d = reply(&o, false, ME);
        assert!(d.body.contains("> hi[31m red\n> next\n"));
        assert!(!d.body.contains('\u{1b}'));
    }

    #[test]
    fn compose_address_lists_handle_quotes_commas_and_semicolons() {
        let p =
            parse_list("\"Lee, Ann\" <ann@example.test>, bob@example.test; Carol <c@example.test>");
        assert_eq!(p.len(), 3);
        assert_eq!(p[0].name, "Lee, Ann");
        assert_eq!(p[0].addr, "ann@example.test");
        assert_eq!(p[1].addr, "bob@example.test");
        assert_eq!(p[2].name, "Carol");
        assert_eq!(p[0].show(), "\"Lee, Ann\" <ann@example.test>");
    }

    #[test]
    fn compose_addresses_with_spaces_two_ats_or_line_breaks_are_refused() {
        assert!(check_address("a@example.test"));
        for bad in [
            "a b@example.test",
            "a@@example.test",
            "a@b@c.test",
            "",
            "plain",
            "a@example.test\r\nBcc: x@y.test",
        ] {
            assert!(!check_address(bad), "{bad:?}");
        }
        let mut d = Draft::blank();
        d.to_list = "a@example.test".into();
        d.cc_list = "nobody".into();
        assert_eq!(recipients(&d), Err(Problem::BadAddress));
        assert_eq!(recipients(&Draft::blank()), Err(Problem::NoRecipient));
    }

    #[test]
    fn compose_recipients_list_each_address_once_including_bcc() {
        let mut d = Draft::blank();
        d.to_list = "A@example.test".into();
        d.cc_list = "a@example.test, b@example.test".into();
        d.bcc_list = "c@example.test, B@example.test".into();
        assert_eq!(
            recipients(&d).unwrap(),
            ["A@example.test", "b@example.test", "c@example.test"]
        );
    }

    #[test]
    fn compose_file_names_are_cut_to_the_last_part_and_cleaned() {
        assert_eq!(safe_name("../../etc/passwd"), "passwd");
        assert_eq!(safe_name("C:\\Users\\x\\a.txt"), "a.txt");
        assert_eq!(safe_name("a\u{1b}b\r\n.txt"), "ab.txt");
        assert_eq!(safe_name(".."), "attachment");
        assert_eq!(safe_name(""), "attachment");
        assert_eq!(safe_name(&"x".repeat(500)).chars().count(), NAME_CAP);
        assert_eq!(mime_for("a.PDF"), "application/pdf");
        assert_eq!(mime_for("noext"), "application/octet-stream");
    }

    #[test]
    fn compose_asks_for_an_empty_subject_and_a_missing_attachment() {
        let mut d = Draft::blank();
        d.body = "see attached".into();
        assert_eq!(asks(&d, 0), [Ask::EmptySubject, Ask::MissingAttachment]);
        assert_eq!(asks(&d, 1), [Ask::EmptySubject]);
        d.subject = "s".into();
        d.body = "> the attached thing\nok".into();
        assert_eq!(asks(&d, 0), []);
        d.body = String::new();
        assert_eq!(asks(&d, 0), [Ask::EmptyBody]);
    }

    fn built(draft: &Draft, files: &[File]) -> Built {
        build(
            "me@gmail.com",
            draft,
            files,
            "<fixed@gmail.com>",
            1_800_000_000,
        )
        .unwrap()
    }

    #[test]
    fn compose_bcc_is_never_in_the_message_bytes() {
        let mut d = Draft::blank();
        d.to_list = "to@example.test".into();
        d.cc_list = "cc@example.test".into();
        d.bcc_list = "Secret <hidden@example.test>".into();
        d.subject = "s".into();
        d.body = "hello".into();
        let b = built(&d, &[]);
        let text = String::from_utf8_lossy(&b.raw).to_lowercase();
        assert!(!text.contains("bcc"));
        assert!(!text.contains("hidden@example.test"));
        assert!(!text.contains("secret"));
        assert!(text.contains("to@example.test") && text.contains("cc@example.test"));
        assert!(header_value(&b.raw, "bcc").is_none());
    }

    #[test]
    fn compose_a_bcc_only_message_says_undisclosed_recipients() {
        let mut d = Draft::blank();
        d.bcc_list = "hidden@example.test".into();
        d.subject = "s".into();
        d.body = "hello".into();
        let b = built(&d, &[]);
        let text = String::from_utf8_lossy(&b.raw).to_lowercase();
        assert!(text.starts_with("to: undisclosed-recipients:;\r\n"));
        assert!(!text.contains("hidden@example.test"));
    }

    #[test]
    fn compose_built_message_has_the_fixed_ids_date_and_threading() {
        let mut d = reply(&original(), false, ME);
        d.body = "Yes!\n".into();
        let b = built(&d, &[]);
        assert_eq!(
            header_value(&b.raw, "message-id").as_deref(),
            Some("<fixed@gmail.com>")
        );
        assert_eq!(
            header_value(&b.raw, "in-reply-to").as_deref(),
            Some("<m1@example.test>")
        );
        assert_eq!(
            header_value(&b.raw, "references").as_deref(),
            Some("<m0@example.test> <m1@example.test>")
        );
        assert_eq!(
            header_value(&b.raw, "from").as_deref(),
            Some("me@gmail.com")
        );
        assert_eq!(
            header_value(&b.raw, "subject").as_deref(),
            Some("Re: Lunch?")
        );
        assert_eq!(b.date_header, header_value(&b.raw, "date").unwrap());
        assert!(b.date_header.contains("2027") || b.date_header.contains("2026"));
        // The same inputs give the same bytes: a retry sends what was stored.
        assert_eq!(built(&d, &[]).raw, b.raw);
    }

    #[test]
    fn compose_urdu_text_long_lines_and_hostile_subject_survive_building() {
        let mut d = Draft::blank();
        d.to_list = "to@example.test".into();
        d.subject = "سلام\r\nBcc: evil@example.test".into();
        d.body = format!("آپ کیسے ہیں؟\n{}\n", "ن".repeat(2000));
        let b = built(&d, &[]);
        let head_end = b.raw.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
        let head = String::from_utf8_lossy(&b.raw[..head_end]).to_lowercase();
        assert!(!head.contains("\r\nbcc:"), "no injected header");
        assert!(
            !String::from_utf8_lossy(&b.raw)
                .to_lowercase()
                .contains("evil@example.test")
                || head.contains("subject")
        );
        for line in b.raw.split(|b| *b == b'\n') {
            assert!(line.len() <= 1000, "a line longer than SMTP allows");
        }
        // Round trip through the same reader the app uses.
        let headers = crate::mime::parse_headers(&b.raw[..head_end]);
        assert!(headers.subject.starts_with("سلام"));
    }

    #[test]
    fn compose_attachments_are_added_with_clean_names_and_the_size_is_limited() {
        let mut d = Draft::blank();
        d.to_list = "to@example.test".into();
        d.subject = "s".into();
        d.body = "b".into();
        let files = [File {
            name: "../../evil\u{1b}.txt".into(),
            mime: "text/plain".into(),
            data: b"abc".to_vec(),
        }];
        let b = built(&d, &files);
        let text = String::from_utf8_lossy(&b.raw);
        assert!(text.contains("multipart/mixed"));
        assert!(text.contains("filename=\"evil.txt\""), "{text}");
        assert!(!text.contains(".."));
        let big = [File {
            name: "big.bin".into(),
            mime: "application/octet-stream".into(),
            data: vec![0; MAX_FILES_BYTES + 1],
        }];
        assert_eq!(
            build("me@gmail.com", &d, &big, "<a@b>", 1).unwrap_err(),
            Problem::TooBig
        );
    }

    #[test]
    fn compose_message_ids_are_the_account_domain_and_look_right() {
        let id = new_message_id("me@gmail.com", [0xab; 16]);
        assert_eq!(id, format!("<{}@gmail.com>", "ab".repeat(16)));
        assert!(new_message_id("weird", [0; 16]).ends_with("@localhost>"));
        assert!(new_message_id("a@b c", [0; 16]).ends_with("@localhost>"));
    }
}
