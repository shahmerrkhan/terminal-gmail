//! Reading the parts of an email that the first download needs: header lines,
//! the choice of text parts, and decoding of their bytes.
//!
//! Email is untrusted and often broken. Nothing here panics or fails because
//! of what a message contains: it decodes what it can and says when it could
//! not. Attachment names are read only to be shown: they are never used as,
//! or as part of, a path.

use std::borrow::Cow;

use async_imap::imap_proto::{
    BodyContentCommon, BodyContentSinglePart, BodyStructure, ContentEncoding,
};
use encoding_rs::{Encoding, REPLACEMENT, UTF_8};

use crate::store::messages::{clean_body, clean_line};

/// Longest text part the first download fetches (encoded size).
pub const MAX_TEXT_PART_OCTETS: u32 = 1_000_000;

/// The header fields the first download asks for, as an IMAP section.
pub const HEADER_FIELDS: &str =
    "SUBJECT FROM TO CC REPLY-TO DATE MESSAGE-ID IN-REPLY-TO REFERENCES";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Headers {
    pub subject: String,
    pub from: String,
    pub to: String,
    pub cc: String,
    pub reply_to: String,
    pub date: String,
    pub message_id: String,
    pub in_reply_to: String,
    pub references: String,
}

/// Reads header lines. Folded lines are joined, names are matched without
/// regard to case, and encoded words (RFC 2047) are decoded.
pub fn parse_headers(raw: &[u8]) -> Headers {
    let text = String::from_utf8_lossy(raw);
    let mut fields: Vec<(String, String)> = Vec::new();
    for line in text.split('\n') {
        let line = line.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if line.starts_with(' ') || line.starts_with('\t') {
            if let Some((_, value)) = fields.last_mut() {
                value.push(' ');
                value.push_str(line.trim());
            }
        } else if let Some((name, value)) = line.split_once(':') {
            fields.push((name.trim().to_ascii_lowercase(), value.trim().to_string()));
        }
    }
    let get = |name: &str| -> String {
        fields
            .iter()
            .find(|(n, _)| n == name)
            .map(|(_, v)| decode_header_value(v))
            .unwrap_or_default()
    };
    Headers {
        subject: get("subject"),
        from: get("from"),
        to: get("to"),
        cc: get("cc"),
        reply_to: get("reply-to"),
        date: get("date"),
        message_id: get("message-id"),
        in_reply_to: get("in-reply-to"),
        references: get("references"),
    }
}

/// Decodes `=?charset?B?...?=` and `=?charset?Q?...?=` words, then removes
/// control characters. Words that cannot be decoded are left as they are.
pub fn decode_header_value(value: &str) -> String {
    let mut out = String::new();
    let mut rest = value;
    let mut last_was_word = false;
    while let Some(start) = rest.find("=?") {
        let (before, tail) = rest.split_at(start);
        match decode_word(tail) {
            Some((decoded, used)) => {
                // Whitespace between two encoded words is not part of the text.
                if !(last_was_word && before.trim().is_empty()) {
                    out.push_str(before);
                }
                out.push_str(&decoded);
                rest = &tail[used..];
                last_was_word = true;
            }
            None => {
                out.push_str(before);
                out.push_str("=?");
                rest = &tail[2..];
                last_was_word = false;
            }
        }
    }
    out.push_str(rest);
    clean_line(&out)
}

/// One encoded word at the start of `text`: its text, and how many bytes it
/// used.
fn decode_word(text: &str) -> Option<(String, usize)> {
    let body = text.strip_prefix("=?")?;
    let (charset, rest) = body.split_once('?')?;
    let (encoding, rest) = rest.split_once('?')?;
    // The word ends at the first `?=` after the data starts (the data of a Q
    // word can itself begin with `=`).
    let end = rest.find("?=")?;
    let data = &rest[..end];
    if data.contains(' ') {
        return None;
    }
    let bytes = match encoding {
        "B" | "b" => base64_decode(data.as_bytes()),
        "Q" | "q" => quoted_printable_decode(data.replace('_', " ").as_bytes(), true),
        _ => return None,
    };
    let used = 2 + charset.len() + 1 + encoding.len() + 1 + end + 2;
    Some((decode_charset(&bytes, charset).0, used))
}

/// The encoding a character set name stands for, or `None` if it is not
/// known. Plain ASCII (and no name at all) is read as UTF-8, which contains it.
/// The Latin-1 names are read as windows-1252, as mail programs do, so curly
/// quotes and dashes survive.
pub fn charset_encoding(charset: &str) -> Option<&'static Encoding> {
    let name = charset.trim().trim_matches('"');
    // RFC 2231 allows a language after a `*`.
    let name = name
        .split('*')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    match name.as_str() {
        "" | "us-ascii" | "ascii" => Some(UTF_8),
        // `replacement` stands for sets nothing should decode: it would turn
        // the whole text into one mark.
        _ => Encoding::for_label(name.as_bytes()).filter(|e| *e != REPLACEMENT),
    }
}

/// Turns bytes into text. An unknown character set is read as UTF-8. The flag
/// says whether anything had to be replaced.
pub fn decode_charset(bytes: &[u8], charset: &str) -> (String, bool) {
    let encoding = charset_encoding(charset).unwrap_or(UTF_8);
    let (text, _, broken) = encoding.decode(bytes);
    (text.into_owned(), broken)
}

/// Decodes base64, skipping anything that is not part of the alphabet. A
/// broken tail is dropped; what came before it is kept.
pub fn base64_decode(input: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len() / 4 * 3);
    let (mut buffer, mut bits) = (0u32, 0u32);
    for &byte in input {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' | b'-' => 62,
            b'/' | b'_' => 63,
            b'=' => break,
            _ => continue,
        };
        buffer = (buffer << 6) | u32::from(value);
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push(u8::try_from((buffer >> bits) & 0xff).unwrap_or(0));
        }
    }
    out
}

/// Decodes quoted-printable. A bad `=` sequence is kept as written.
pub fn quoted_printable_decode(input: &[u8], header: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(input.len());
    let mut i = 0;
    while i < input.len() {
        match input[i] {
            b'=' => {
                if input.get(i + 1) == Some(&b'\r') && input.get(i + 2) == Some(&b'\n') {
                    i += 3; // soft line break
                } else if input.get(i + 1) == Some(&b'\n') {
                    i += 2;
                } else if let (Some(h), Some(l)) = (
                    input.get(i + 1).and_then(|b| hex(*b)),
                    input.get(i + 2).and_then(|b| hex(*b)),
                ) {
                    out.push(h * 16 + l);
                    i += 3;
                } else {
                    out.push(b'=');
                    i += 1;
                }
            }
            b'_' if header => {
                out.push(b' ');
                i += 1;
            }
            other => {
                out.push(other);
                i += 1;
            }
        }
    }
    out
}

fn hex(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Transfer {
    #[default]
    Plain,
    Base64,
    QuotedPrintable,
}

impl Transfer {
    fn from_structure(encoding: &ContentEncoding<'_>) -> Self {
        match encoding {
            ContentEncoding::Base64 => Self::Base64,
            ContentEncoding::QuotedPrintable => Self::QuotedPrintable,
            _ => Self::Plain,
        }
    }
}

/// A text part worth downloading.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextPart {
    /// The part number as IMAP writes it, such as `1` or `2.1`.
    pub section: String,
    pub html: bool,
    pub transfer: Transfer,
    pub charset: String,
    pub octets: u32,
}

/// A part that is not the text of the mail.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Attachment {
    /// The part number as IMAP writes it.
    pub section: String,
    /// The sender's name for it, decoded and without control characters.
    /// Untrusted: for showing only. Empty if there is none.
    pub name: String,
    /// Such as `application/pdf`, in lower case.
    pub mime: String,
    pub transfer: Transfer,
    /// Size as sent (still encoded).
    pub octets: u32,
    /// A picture that belongs inside the text.
    pub inline: bool,
}

/// What the structure of a message says.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Plan {
    /// The first text/plain and the first text/html part that are not
    /// attachments and are not too big.
    pub wanted: Vec<TextPart>,
    pub attachments: u32,
    /// One entry for each counted attachment.
    pub files: Vec<Attachment>,
    /// A text part was left out because it is too big.
    pub left_out_too_big: bool,
    /// A short description such as `text/plain;text/html;application/pdf*`.
    /// An `*` marks an attachment. No names.
    pub summary: String,
}

/// Decides which parts to download. Attachments are never chosen.
pub fn plan_parts(structure: &BodyStructure<'_>) -> Plan {
    let mut plan = Plan::default();
    let mut kinds = Vec::new();
    walk(structure, &mut Vec::new(), true, &mut plan, &mut kinds);
    plan.summary = kinds.join(";");
    plan
}

fn walk(
    node: &BodyStructure<'_>,
    path: &mut Vec<u32>,
    top: bool,
    plan: &mut Plan,
    kinds: &mut Vec<String>,
) {
    match node {
        BodyStructure::Multipart { bodies, .. } => {
            for (index, child) in bodies.iter().enumerate() {
                path.push(u32::try_from(index + 1).unwrap_or(u32::MAX));
                walk(child, path, false, plan, kinds);
                path.pop();
            }
        }
        BodyStructure::Text { common, other, .. } => {
            let section = section_name(path, top);
            let attachment = common
                .disposition
                .as_ref()
                .is_some_and(|d| d.ty.eq_ignore_ascii_case("attachment"));
            let subtype = common.ty.subtype.to_ascii_lowercase();
            kinds.push(format!(
                "text/{subtype}{}",
                if attachment { "*" } else { "" }
            ));
            if attachment {
                plan.attachments += 1;
                plan.files.push(attachment_of(common, other, section));
                return;
            }
            let html = subtype == "html";
            if subtype != "plain" && !html {
                return;
            }
            if plan.wanted.iter().any(|p| p.html == html) {
                return;
            }
            if other.octets > MAX_TEXT_PART_OCTETS {
                plan.left_out_too_big = true;
                return;
            }
            let charset = common
                .ty
                .params
                .as_ref()
                .and_then(|params| {
                    params
                        .iter()
                        .find(|(k, _)| k.eq_ignore_ascii_case("charset"))
                        .map(|(_, v)| v.to_string())
                })
                .unwrap_or_default();
            plan.wanted.push(TextPart {
                section,
                html,
                transfer: Transfer::from_structure(&other.transfer_encoding),
                charset,
                octets: other.octets,
            });
        }
        BodyStructure::Basic { common, other, .. }
        | BodyStructure::Message { common, other, .. } => {
            let ty = common.ty.ty.to_ascii_lowercase();
            let subtype = common.ty.subtype.to_ascii_lowercase();
            kinds.push(format!("{ty}/{subtype}*"));
            plan.attachments += 1;
            let section = section_name(path, top);
            plan.files.push(attachment_of(common, other, section));
        }
    }
}

fn section_name(path: &[u32], top: bool) -> String {
    if top || path.is_empty() {
        return "1".to_string();
    }
    path.iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(".")
}

/// The longest attachment name kept, in characters.
const NAME_CHARS: usize = 500;

type Params<'a> = Option<Vec<(Cow<'a, str>, Cow<'a, str>)>>;

fn attachment_of(
    common: &BodyContentCommon<'_>,
    other: &BodyContentSinglePart<'_>,
    section: String,
) -> Attachment {
    let ty = clean_line(&common.ty.ty.to_ascii_lowercase());
    let subtype = clean_line(&common.ty.subtype.to_ascii_lowercase());
    let disposition = common.disposition.as_ref();
    let name = disposition
        .and_then(|d| param_value(&d.params, "filename"))
        .or_else(|| param_value(&common.ty.params, "name"))
        .unwrap_or_default();
    let how = disposition.map(|d| d.ty.to_ascii_lowercase());
    let inline = ty == "image"
        && match how.as_deref() {
            Some("attachment") => false,
            Some("inline") => true,
            _ => other.id.is_some(),
        };
    Attachment {
        section,
        name: name.chars().take(NAME_CHARS).collect(),
        mime: format!("{ty}/{subtype}"),
        transfer: Transfer::from_structure(&other.transfer_encoding),
        octets: other.octets,
        inline,
    }
}

/// A parameter such as `filename`, in any of the ways mail writes it: as it
/// is, with encoded words (RFC 2047), or in numbered and percent-encoded
/// pieces (RFC 2231).
fn param_value(params: &Params<'_>, key: &str) -> Option<String> {
    let params = params.as_ref()?;
    let find = |wanted: &str| {
        params
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(wanted))
            .map(|(_, v)| unquote(v))
    };
    // Pieces: `key*0`, `key*1*`, and so on. A `*` marks percent-encoding.
    let mut pieces = Vec::new();
    let mut encoded = false;
    for n in 0..100 {
        if let Some(value) = find(&format!("{key}*{n}*")) {
            encoded = true;
            pieces.push((value, true));
        } else if let Some(value) = find(&format!("{key}*{n}")) {
            pieces.push((value, false));
        } else {
            break;
        }
    }
    if pieces.is_empty()
        && let Some(value) = find(&format!("{key}*"))
    {
        encoded = true;
        pieces.push((value, true));
    }
    if pieces.is_empty() {
        return find(key)
            .map(|v| decode_header_value(&v))
            .filter(|v| !v.is_empty());
    }
    let mut charset = String::new();
    let mut bytes = Vec::new();
    for (index, (value, percent)) in pieces.iter().enumerate() {
        let mut text = value.as_str();
        // The first encoded piece starts with `charset'language'`.
        if index == 0 && encoded {
            let mut split = text.splitn(3, '\'');
            if let (Some(set), Some(_), Some(rest)) = (split.next(), split.next(), split.next()) {
                charset = set.to_string();
                text = rest;
            }
        }
        if *percent {
            percent_decode(text.as_bytes(), &mut bytes);
        } else {
            bytes.extend_from_slice(text.as_bytes());
        }
    }
    let name = clean_line(&decode_charset(&bytes, &charset).0);
    (!name.is_empty()).then_some(name)
}

/// A quoted string still has its `\"` and `\\` escapes.
fn unquote(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        match c {
            '\\' => out.extend(chars.next()),
            c => out.push(c),
        }
    }
    out
}

fn percent_decode(input: &[u8], out: &mut Vec<u8>) {
    let mut i = 0;
    while i < input.len() {
        let pair = (input[i] == b'%')
            .then(|| Some((hex(*input.get(i + 1)?)?, hex(*input.get(i + 2)?)?)))
            .flatten();
        match pair {
            Some((h, l)) => {
                out.push(h * 16 + l);
                i += 3;
            }
            None => {
                out.push(input[i]);
                i += 1;
            }
        }
    }
}

/// The bytes of a downloaded attachment, out of their transfer encoding.
pub fn decode_attachment(transfer: Transfer, raw: Vec<u8>) -> Vec<u8> {
    match transfer {
        Transfer::Plain => raw,
        Transfer::Base64 => base64_decode(&raw),
        Transfer::QuotedPrintable => quoted_printable_decode(&raw, false),
    }
}

/// Decodes the bytes of a downloaded part into clean text. The flag says that
/// something could not be read exactly (the text is still the best reading).
pub fn decode_part(part: &TextPart, raw: &[u8]) -> (String, bool) {
    let bytes = match part.transfer {
        Transfer::Plain => raw.to_vec(),
        Transfer::Base64 => base64_decode(raw),
        Transfer::QuotedPrintable => quoted_printable_decode(raw, false),
    };
    let (text, lossy) = decode_charset(&bytes, &part.charset);
    let broken =
        lossy || (part.transfer == Transfer::Base64 && bytes.is_empty() && !raw.is_empty());
    (
        clean_body(&text.replace("\r\n", "\n").replace('\r', "\n")),
        broken,
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use async_imap::imap_proto::{ContentDisposition, ContentType};

    fn text_part<'a>(
        subtype: &'a str,
        encoding: ContentEncoding<'a>,
        octets: u32,
    ) -> BodyStructure<'a> {
        BodyStructure::Text {
            common: BodyContentCommon {
                ty: ContentType {
                    ty: Cow::Borrowed("TEXT"),
                    subtype: Cow::Borrowed(subtype),
                    params: Some(vec![(Cow::Borrowed("CHARSET"), Cow::Borrowed("UTF-8"))]),
                },
                disposition: None,
                language: None,
                location: None,
            },
            other: BodyContentSinglePart {
                id: None,
                md5: None,
                description: None,
                transfer_encoding: encoding,
                octets,
            },
            lines: 1,
            extension: None,
        }
    }

    fn pdf<'a>() -> BodyStructure<'a> {
        BodyStructure::Basic {
            common: BodyContentCommon {
                ty: ContentType {
                    ty: Cow::Borrowed("APPLICATION"),
                    subtype: Cow::Borrowed("PDF"),
                    params: Some(vec![(
                        Cow::Borrowed("NAME"),
                        Cow::Borrowed("../../etc/passwd"),
                    )]),
                },
                disposition: Some(ContentDisposition {
                    ty: Cow::Borrowed("ATTACHMENT"),
                    params: None,
                }),
                language: None,
                location: None,
            },
            other: BodyContentSinglePart {
                id: None,
                md5: None,
                description: None,
                transfer_encoding: ContentEncoding::Base64,
                octets: 99_999,
            },
            extension: None,
        }
    }

    fn multipart<'a>(bodies: Vec<BodyStructure<'a>>) -> BodyStructure<'a> {
        BodyStructure::Multipart {
            common: BodyContentCommon {
                ty: ContentType {
                    ty: Cow::Borrowed("MULTIPART"),
                    subtype: Cow::Borrowed("MIXED"),
                    params: None,
                },
                disposition: None,
                language: None,
                location: None,
            },
            bodies,
            extension: None,
        }
    }

    #[test]
    fn mime_single_text_part_is_section_one() {
        let plan = plan_parts(&text_part("PLAIN", ContentEncoding::SevenBit, 10));
        assert_eq!(plan.wanted.len(), 1);
        assert_eq!(plan.wanted[0].section, "1");
        assert!(!plan.wanted[0].html);
    }

    #[test]
    fn mime_attachments_are_never_chosen_and_names_are_never_kept() {
        let tree = multipart(vec![
            text_part("PLAIN", ContentEncoding::SevenBit, 10),
            text_part("HTML", ContentEncoding::QuotedPrintable, 20),
            pdf(),
        ]);
        let plan = plan_parts(&tree);
        let sections: Vec<&str> = plan.wanted.iter().map(|p| p.section.as_str()).collect();
        assert_eq!(sections, vec!["1", "2"]);
        assert_eq!(plan.attachments, 1);
        assert_eq!(plan.summary, "text/plain;text/html;application/pdf*");
        assert!(!plan.summary.contains("passwd"));
    }

    #[test]
    fn mime_attachments_are_listed_with_part_number_name_and_size() {
        let tree = multipart(vec![
            multipart(vec![text_part("PLAIN", ContentEncoding::SevenBit, 1)]),
            pdf(),
        ]);
        let files = plan_parts(&tree).files;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].section, "2");
        assert_eq!(files[0].name, "../../etc/passwd");
        assert_eq!(files[0].mime, "application/pdf");
        assert_eq!(files[0].octets, 99_999);
        assert!(!files[0].inline);
        assert_eq!(plan_parts(&pdf()).files[0].section, "1");
    }

    #[test]
    fn mime_attachments_names_in_every_encoding_are_decoded() {
        let name = |pairs: &[(&'static str, &'static str)]| {
            let params = Some(
                pairs
                    .iter()
                    .map(|(k, v)| (Cow::Borrowed(*k), Cow::Borrowed(*v)))
                    .collect(),
            );
            param_value(&params, "filename").unwrap_or_default()
        };
        assert_eq!(name(&[("FILENAME", "a \\\"b\\\".pdf")]), "a \"b\".pdf");
        assert_eq!(name(&[("filename", "=?UTF-8?B?w7YucGRm?=")]), "ö.pdf");
        assert_eq!(
            name(&[("filename*", "UTF-8''%D8%AE%D8%B7.pdf")]),
            "\u{62e}\u{637}.pdf"
        );
        assert_eq!(
            name(&[
                ("filename*0*", "utf-8''long%20"),
                ("filename*1", "name%20"),
                ("filename*2*", "%C3%B6.txt"),
            ]),
            "long name%20ö.txt"
        );
        assert_eq!(name(&[("filename*", "UTF-8''a%1b%0d%zz.sh")]), "a%zz.sh");
    }

    #[test]
    fn mime_a_text_part_that_is_too_big_is_left_out() {
        let plan = plan_parts(&text_part(
            "PLAIN",
            ContentEncoding::SevenBit,
            MAX_TEXT_PART_OCTETS + 1,
        ));
        assert!(plan.wanted.is_empty());
        assert!(plan.left_out_too_big);
    }

    #[test]
    fn mime_only_the_first_part_of_each_kind_is_wanted() {
        let tree = multipart(vec![
            text_part("PLAIN", ContentEncoding::SevenBit, 1),
            text_part("PLAIN", ContentEncoding::SevenBit, 1),
        ]);
        assert_eq!(plan_parts(&tree).wanted.len(), 1);
    }

    #[test]
    fn mime_nested_parts_get_dotted_section_numbers() {
        let tree = multipart(vec![
            multipart(vec![
                text_part("PLAIN", ContentEncoding::SevenBit, 1),
                text_part("HTML", ContentEncoding::SevenBit, 1),
            ]),
            pdf(),
        ]);
        let sections: Vec<String> = plan_parts(&tree)
            .wanted
            .into_iter()
            .map(|p| p.section)
            .collect();
        assert_eq!(sections, vec!["1.1", "1.2"]);
    }

    #[test]
    fn mime_headers_are_unfolded_and_decoded() {
        let raw = b"Subject: =?UTF-8?B?SGVsbG8gdw==?=\r\n =?UTF-8?Q?=C3=B6rld?=\r\nFrom: A <a@x.test>\r\nTo: b@x.test,\r\n c@x.test\r\n\r\n";
        let h = parse_headers(raw);
        assert_eq!(h.subject, "Hello wörld");
        assert_eq!(h.from, "A <a@x.test>");
        assert_eq!(h.to, "b@x.test, c@x.test");
    }

    #[test]
    fn mime_header_control_characters_are_removed() {
        let h = parse_headers(b"Subject: Hi\x1b[31m there\x07\r\n\r\n");
        assert_eq!(h.subject, "Hi[31m there");
    }

    #[test]
    fn mime_broken_encoded_words_are_kept_as_written() {
        assert_eq!(
            decode_header_value("=?UTF-8?X?abc?= and =?broken"),
            "=?UTF-8?X?abc?= and =?broken"
        );
    }

    fn part(charset: &str, transfer: Transfer) -> TextPart {
        TextPart {
            section: "1".into(),
            html: false,
            transfer,
            charset: charset.into(),
            octets: 0,
        }
    }

    #[test]
    fn mime_curly_quotes_and_dashes_survive() {
        // windows-1252 bytes, also under the Latin-1 name that mail often
        // gives them.
        for name in ["windows-1252", "Windows-1252", "cp1252", "iso-8859-1"] {
            let raw = b"don\x92t \x93stop\x94 \x96 now\x97\x85";
            let (text, broken) = decode_part(&part(name, Transfer::Plain), raw);
            assert_eq!(
                text,
                "don\u{2019}t \u{201c}stop\u{201d} \u{2013} now\u{2014}\u{2026}"
            );
            assert!(!broken, "{name}");
        }
        assert_eq!(
            decode_header_value("=?windows-1252?Q?It=92s_here?="),
            "It\u{2019}s here"
        );
    }

    #[test]
    fn mime_older_arabic_and_japanese_encodings() {
        for (name, raw, want) in [
            ("windows-1256", &b"\xe3\xd1\xcd\xc8\xc7"[..], "مرحبا"),
            ("iso-8859-6", &b"\xe5\xd1\xcd\xc8\xc7"[..], "مرحبا"),
            ("shift_jis", &b"\x93\xfa\x96\x7b\x8c\xea"[..], "日本語"),
            ("euc-jp", &b"\xc6\xfc\xcb\xdc\xb8\xec"[..], "日本語"),
            ("iso-2022-jp", &b"\x1b$BF|K\\8l\x1b(B"[..], "日本語"),
        ] {
            let (text, broken) = decode_part(&part(name, Transfer::Plain), raw);
            assert_eq!(text, want, "{name}");
            assert!(!broken, "{name}");
        }
        assert_eq!(
            decode_header_value("=?ISO-2022-JP?B?GyRCRnxLXDhsGyhC?="),
            "日本語"
        );
    }

    #[test]
    fn mime_bad_bytes_and_unknown_character_sets_never_crash() {
        let every: Vec<u8> = (0..=255u8).chain((0..=255u8).rev()).collect();
        for name in [
            "utf-8",
            "utf-16",
            "utf-16be",
            "shift_jis",
            "euc-jp",
            "iso-2022-jp",
            "gbk",
            "big5",
            "euc-kr",
            "windows-1256",
            "koi8-r",
            "iso-2022-kr",
            "klingon",
            "",
            "*",
        ] {
            for transfer in [Transfer::Plain, Transfer::Base64, Transfer::QuotedPrintable] {
                let (text, _) = decode_part(&part(name, transfer), &every);
                assert!(
                    !text
                        .chars()
                        .any(|c| c.is_control() && c != '\n' && c != '\t'),
                    "{name}"
                );
            }
        }
        // Half a character, and a set nobody knows: the rest is still read.
        assert!(decode_part(&part("shift_jis", Transfer::Plain), b"ok \x93").1);
        let (text, broken) = decode_part(&part("klingon", Transfer::Plain), b"ok \xff");
        assert_eq!((text.as_str(), broken), ("ok \u{fffd}", true));
        assert_eq!(
            decode_part(&part("iso-2022-kr", Transfer::Plain), b"hello").0,
            "hello"
        );
    }

    #[test]
    fn mime_decoded_mail_has_no_terminal_control_codes() {
        let raw = b"a\x1b[2J\x1b]0;x\x07b\x9bc\x00d";
        for name in ["utf-8", "windows-1252", "shift_jis", "iso-8859-6"] {
            let (text, _) = decode_part(&part(name, Transfer::Plain), raw);
            assert!(!text.chars().any(char::is_control), "{name}: {text:?}");
        }
    }

    #[test]
    fn mime_latin1_quoted_printable_body() {
        let part = TextPart {
            section: "1".into(),
            html: false,
            transfer: Transfer::QuotedPrintable,
            charset: "ISO-8859-1".into(),
            octets: 0,
        };
        let (text, broken) = decode_part(&part, b"caf=E9 soft=\r\nbreak\r\n");
        assert_eq!(text, "café softbreak\n");
        assert!(!broken);
    }

    #[test]
    fn mime_base64_body_and_broken_base64() {
        let part = TextPart {
            section: "1".into(),
            html: false,
            transfer: Transfer::Base64,
            charset: "UTF-8".into(),
            octets: 0,
        };
        assert_eq!(decode_part(&part, b"aGVsbG8=\r\n").0, "hello");
        let (text, broken) = decode_part(&part, b"!!!!");
        assert_eq!(text, "");
        assert!(broken, "text that decodes to nothing is reported as broken");
    }

    #[test]
    fn mime_body_control_characters_are_removed_but_newlines_stay() {
        let part = TextPart {
            section: "1".into(),
            html: false,
            transfer: Transfer::Plain,
            charset: "UTF-8".into(),
            octets: 0,
        };
        assert_eq!(decode_part(&part, b"a\x1b[2Jb\r\nc\x00d").0, "a[2Jb\ncd");
    }

    #[test]
    fn mime_invalid_utf8_is_replaced_and_reported() {
        let part = TextPart {
            section: "1".into(),
            html: false,
            transfer: Transfer::Plain,
            charset: "UTF-8".into(),
            octets: 0,
        };
        let (text, broken) = decode_part(&part, b"ok \xff\xfe end");
        assert!(text.contains("ok"));
        assert!(broken);
    }
}
