//! `terminal-gmail diagnose --labels` (step 10-0): looks at how real Gmail
//! answers the category searches, and what label names look like in `LIST` and
//! in `X-GM-LABELS`, before step 10 is built on them.
//!
//! Read-only. Nothing is written to Gmail or to the local database, and no
//! message body or header is fetched. What is printed is counts and yes/no
//! answers only: never a label name, subject, address or message ID. The only
//! names printed are Gmail's own fixed ones (such as `\Inbox`), and only from
//! the lists in this file.

use std::collections::{BTreeMap, BTreeSet};

use async_imap::Session;
use async_imap::imap_proto::{AttributeValue, MailboxDatum, NameAttribute, Response, Status};

use crate::diagnose::{DiagnoseError, MAX_CHANGES_MESSAGES, convert};
use crate::imap::connect::Secure;
use crate::store::labels::unescape;
use crate::sync::initial::all_mail_name;

/// The searches, with the words shown for each. The first is the whole inbox.
const SEARCHES: [(&str, &str); 6] = [
    ("in:inbox", "Inbox"),
    ("in:inbox category:primary", "Primary"),
    ("in:inbox category:promotions", "Promotions"),
    ("in:inbox category:social", "Social"),
    ("in:inbox category:updates", "Updates"),
    ("in:inbox category:forums", "Forums"),
];

/// Label names Gmail itself uses in `X-GM-LABELS`, printed when seen.
const SYSTEM_LABELS: [&str; 8] = [
    "\\Inbox",
    "\\Sent",
    "\\Important",
    "\\Starred",
    "\\Draft",
    "\\Drafts",
    "\\Trash",
    "\\Spam",
];

/// How the server ended a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    Ok,
    Refused,
    /// The answer had something the parser cannot read. The connection is not
    /// used again after this.
    Unreadable,
}

/// One `LIST` line.
#[derive(Debug, Clone)]
struct Entry {
    /// Fixed words for the markers, `other` for any we do not know.
    markers: Vec<&'static str>,
    slash: bool,
    /// The name as sent. Never printed.
    name: String,
}

impl Entry {
    /// Not a system folder, so the sidebar would show it.
    fn is_user_label(&self) -> bool {
        let system = self.markers.iter().any(|m| {
            matches!(
                *m,
                "\\All"
                    | "\\Drafts"
                    | "\\Flagged"
                    | "\\Junk"
                    | "\\Sent"
                    | "\\Trash"
                    | "\\Important"
            )
        });
        !system && !matches!(self.name.as_str(), "INBOX" | "[Gmail]" | "[Google Mail]")
    }
}

fn marker(attribute: &NameAttribute<'_>) -> &'static str {
    match attribute {
        NameAttribute::All => "\\All",
        NameAttribute::Drafts => "\\Drafts",
        NameAttribute::Flagged => "\\Flagged",
        NameAttribute::Junk => "\\Junk",
        NameAttribute::Sent => "\\Sent",
        NameAttribute::Trash => "\\Trash",
        NameAttribute::NoSelect => "\\Noselect",
        NameAttribute::Extension(text) => ["\\Important", "\\HasChildren", "\\HasNoChildren"]
            .into_iter()
            .find(|known| known.eq_ignore_ascii_case(text))
            .unwrap_or("other"),
        _ => "other",
    }
}

/// Sends a command and reads its whole answer. The library's own search and
/// list calls treat a refusal as an empty result, so the last line is read
/// here.
async fn ask<S: Secure>(
    session: &mut Session<S>,
    command: &str,
    mut line: impl FnMut(&Response<'_>),
) -> Result<Ended, DiagnoseError> {
    let id = session.run_command(command).await.map_err(convert)?;
    loop {
        let response = match session.read_response().await {
            Ok(Some(response)) => response,
            Ok(None) => return Err(DiagnoseError::Connection),
            Err(error) if error.kind() == std::io::ErrorKind::Other => {
                log::warn!("diagnose labels: an answer could not be read");
                return Ok(Ended::Unreadable);
            }
            Err(_) => return Err(DiagnoseError::Connection),
        };
        match response.parsed() {
            Response::Done { tag, status, .. } if *tag == id => {
                return Ok(if matches!(status, Status::Ok) {
                    Ended::Ok
                } else {
                    Ended::Refused
                });
            }
            other => line(other),
        }
    }
}

/// What the check saw. Holds names, so it is never printed with `Debug`.
pub struct LabelsReport {
    messages: u32,
    highest_modseq: Option<u64>,
    list_ended: Ended,
    list: Vec<Entry>,
    /// One per entry of `SEARCHES`; `None` if refused.
    searches: Vec<Option<BTreeSet<u32>>>,
    fetch_ended: Ended,
    /// Messages whose label list the parser gave up on.
    unread_labels: usize,
    /// The label strings of each message.
    rows: Vec<Vec<String>>,
}

impl LabelsReport {
    pub fn render(&self) -> String {
        let mut out = vec![
            "Labels and categories check. Counts only.".to_string(),
            format!("All Mail messages: {}", self.messages),
            match self.highest_modseq {
                Some(n) => format!("Change number: {n}"),
                None => "Change number: not given".into(),
            },
        ];
        self.render_searches(&mut out);
        self.render_list(&mut out);
        self.render_labels(&mut out);
        out.join("\n") + "\n"
    }

    fn render_searches(&self, out: &mut Vec<String>) {
        out.push(String::new());
        out.push("Category searches (X-GM-RAW):".into());
        for ((_, word), found) in SEARCHES.iter().zip(&self.searches) {
            out.push(match found {
                Some(uids) => format!("  {word}: {}", uids.len()),
                None => format!("  {word}: REFUSED"),
            });
        }
        let all: Option<Vec<&BTreeSet<u32>>> = self.searches.iter().map(Option::as_ref).collect();
        let Some(all) = all else {
            return;
        };
        let (inbox, tabs) = (all[0], &all[1..]);
        let times = |uid: &u32| tabs.iter().filter(|t| t.contains(uid)).count();
        out.push(format!(
            "  Inbox mail in more than one tab: {}",
            inbox.iter().filter(|u| times(u) > 1).count()
        ));
        out.push(format!(
            "  Inbox mail in no tab: {}",
            inbox.iter().filter(|u| times(u) == 0).count()
        ));
        let rest: BTreeSet<u32> = inbox
            .iter()
            .filter(|u| !tabs[1..].iter().any(|t| t.contains(u)))
            .copied()
            .collect();
        out.push(format!(
            "  Primary equals \"not in the other four\": {}",
            if rest == *tabs[0] { "yes" } else { "no" }
        ));
    }

    fn render_list(&self, out: &mut Vec<String>) {
        out.push(String::new());
        out.push(format!("Folder list (LIST): {}", word(self.list_ended)));
        out.push(format!("  Lines: {}", self.list.len()));
        let mut markers: BTreeMap<&str, usize> = BTreeMap::new();
        for entry in &self.list {
            for m in &entry.markers {
                *markers.entry(m).or_default() += 1;
            }
        }
        for (name, n) in markers {
            out.push(format!("  Marker {name}: {n}"));
        }
        let user: Vec<&Entry> = self.list.iter().filter(|e| e.is_user_label()).collect();
        let count = |test: &dyn Fn(&Entry) -> bool| user.iter().filter(|e| test(e)).count();
        out.push(format!("  User labels: {}", user.len()));
        out.push(format!(
            "    that cannot be opened (\\Noselect): {}",
            count(&|e| e.markers.contains(&"\\Noselect"))
        ));
        out.push(format!(
            "    with \"/\" as the separator: {}",
            count(&|e| e.slash)
        ));
        shapes(out, user.iter().map(|e| e.name.as_str()));
    }

    fn render_labels(&self, out: &mut Vec<String>) {
        out.push(String::new());
        out.push(format!(
            "Labels on messages (X-GM-LABELS): {}",
            word(self.fetch_ended)
        ));
        out.push(format!("  Messages read: {}", self.rows.len()));
        out.push(format!(
            "  Messages whose labels could not be read: {}",
            self.unread_labels
        ));
        for system in SYSTEM_LABELS {
            let n = self
                .rows
                .iter()
                .filter(|row| row.iter().any(|l| unescape(l).eq_ignore_ascii_case(system)))
                .count();
            if n > 0 {
                out.push(format!("  Messages with {system}: {n}"));
            }
        }
        let (mut other, mut user) = (BTreeSet::new(), BTreeSet::new());
        for label in self.rows.iter().flatten() {
            let plain = unescape(label);
            if !plain.starts_with('\\') {
                user.insert(label.as_str());
            } else if !SYSTEM_LABELS.iter().any(|s| s.eq_ignore_ascii_case(&plain)) {
                other.insert(label.as_str());
            }
        }
        out.push(format!(
            "  Other different labels starting with a backslash: {}",
            other.len()
        ));
        out.push(format!("  Different user labels: {}", user.len()));
        shapes(out, user.iter().copied());

        let names: Vec<&str> = self
            .list
            .iter()
            .filter(|e| e.is_user_label())
            .map(|e| e.name.as_str())
            .collect();
        let exact = user.iter().filter(|l| names.contains(l)).count();
        let plain: BTreeSet<String> = names.iter().map(|n| unescape(n)).collect();
        let after = user
            .iter()
            .filter(|l| !names.contains(l) && plain.contains(&unescape(l)))
            .count();
        out.push(format!("    same text as a LIST name: {exact}"));
        out.push(format!("    same only after removing quoting: {after}"));
        out.push(format!(
            "    with no LIST name: {}",
            user.len() - exact - after
        ));
    }
}

fn word(ended: Ended) -> &'static str {
    match ended {
        Ended::Ok => "ok",
        Ended::Refused => "REFUSED",
        Ended::Unreadable => "COULD NOT BE READ",
    }
}

/// How many names have each feature that the decoding has to handle.
fn shapes<'a>(out: &mut Vec<String>, names: impl Iterator<Item = &'a str> + Clone) {
    type Test = fn(&str) -> bool;
    let tests: [(&str, Test); 5] = [
        ("with \"&\" (UTF-7)", |n| n.contains('&')),
        ("with non-ASCII bytes", |n| !n.is_ascii()),
        ("with a backslash", |n| n.contains('\\')),
        ("with a quote", |n| n.contains('"')),
        ("with \"/\" (nested)", |n| n.contains('/')),
    ];
    for (words, test) in tests {
        out.push(format!(
            "    {words}: {}",
            names.clone().filter(|n| test(n)).count()
        ));
    }
}

/// Runs the whole check. Refuses a mailbox too big to be a throwaway one.
pub async fn run<S: Secure>(session: &mut Session<S>) -> Result<LabelsReport, DiagnoseError> {
    let folder = all_mail_name(session)
        .await
        .map_err(|_| DiagnoseError::NoAllMail)?;
    let mailbox = session.examine(&folder).await.map_err(convert)?;
    if mailbox.exists > MAX_CHANGES_MESSAGES {
        return Err(DiagnoseError::TooManyForChanges);
    }

    let mut list = Vec::new();
    let list_ended = ask(session, "LIST \"\" \"*\"", |response| {
        if let Response::MailboxData(MailboxDatum::List(data)) = response {
            list.push(Entry {
                markers: data.name_attributes.iter().map(marker).collect(),
                slash: data.delimiter.as_deref() == Some("/"),
                name: data.name.to_string(),
            });
        }
    })
    .await?;

    let mut searches = Vec::new();
    for (query, _) in SEARCHES {
        let mut found = BTreeSet::new();
        let ended = ask(
            session,
            &format!("UID SEARCH X-GM-RAW \"{query}\""),
            |response| {
                if let Response::MailboxData(MailboxDatum::Search(uids)) = response {
                    found.extend(uids.iter().copied());
                }
            },
        )
        .await?;
        if ended == Ended::Unreadable {
            return Err(DiagnoseError::Unexpected);
        }
        searches.push((ended == Ended::Ok).then_some(found));
    }

    // Last, because an unreadable answer ends the use of the connection.
    let mut rows = Vec::new();
    let mut unread_labels = 0;
    let fetch_ended = if mailbox.exists == 0 {
        Ended::Ok
    } else {
        ask(session, "UID FETCH 1:* (UID X-GM-LABELS)", |response| {
            if let Response::Fetch(_, attributes) = response {
                // The parser gives no error for a list it cannot read (a
                // label sent as a literal): the field is just `Unknown`.
                let labels = attributes.iter().find_map(|a| match a {
                    AttributeValue::GmailLabels(labels) => Some(labels),
                    _ => None,
                });
                match labels {
                    Some(labels) => rows.push(labels.iter().map(ToString::to_string).collect()),
                    None if attributes.contains(&AttributeValue::Unknown) => unread_labels += 1,
                    None => {}
                }
            }
        })
        .await?
    };

    Ok(LabelsReport {
        messages: mailbox.exists,
        highest_modseq: mailbox.highest_modseq,
        list_ended,
        list,
        searches,
        fetch_ended,
        unread_labels,
        rows,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(markers: &[&'static str], name: &str) -> Entry {
        Entry {
            markers: markers.to_vec(),
            slash: true,
            name: name.into(),
        }
    }

    fn sample() -> LabelsReport {
        let set = |uids: &[u32]| Some(uids.iter().copied().collect());
        LabelsReport {
            messages: 3,
            highest_modseq: Some(42),
            list_ended: Ended::Ok,
            list: vec![
                entry(&["\\HasNoChildren"], "INBOX"),
                entry(&["\\Noselect"], "[Gmail]"),
                entry(&["\\All"], "[Gmail]/All Mail"),
                entry(&[], "Zebra/Stripes"),
                entry(&[], "Qu\\\"oted"),
                entry(&[], "&BiMGMQ-"),
            ],
            searches: vec![
                set(&[1, 2, 3]),
                set(&[1]),
                set(&[2, 3]),
                set(&[3]),
                set(&[]),
                set(&[]),
            ],
            fetch_ended: Ended::Ok,
            unread_labels: 0,
            rows: vec![
                vec!["\\\\Inbox".into(), "Zebra/Stripes".into()],
                vec!["\\Inbox".into(), "Qu\"oted".into()],
                vec!["\\\\Sent".into(), "Orphan".into(), "\\\\Mystery".into()],
            ],
        }
    }

    #[test]
    fn labels_probe_report_counts_without_names() {
        let text = sample().render();
        for expected in [
            "  Inbox: 3",
            "  Primary: 1",
            "Inbox mail in more than one tab: 1",
            "Inbox mail in no tab: 0",
            "Primary equals \"not in the other four\": yes",
            "  User labels: 3",
            "Messages with \\Inbox: 2",
            "Messages with \\Sent: 1",
            "Other different labels starting with a backslash: 1",
            "Different user labels: 3",
            "same text as a LIST name: 1",
            "same only after removing quoting: 1",
            "with no LIST name: 1",
        ] {
            assert!(text.contains(expected), "missing {expected:?} in\n{text}");
        }
        for secret in ["Zebra", "Stripes", "oted", "BiMG", "Orphan", "Mystery"] {
            assert!(!text.contains(secret), "{secret} printed:\n{text}");
        }
    }

    #[test]
    fn labels_probe_a_refused_search_is_not_an_empty_one() {
        let mut report = sample();
        report.searches[2] = None;
        let text = report.render();
        assert!(text.contains("  Promotions: REFUSED"), "{text}");
        assert!(!text.contains("in no tab"), "{text}");
    }
}
