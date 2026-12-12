//! `terminal-gmail diagnose --changes` (step 8-0): looks at how real Gmail
//! answers `CHANGEDSINCE` and `IDLE`, so the fake server for step 8a copies
//! real shapes.
//!
//! Read-only. Nothing is written to Gmail or to the local database, and no
//! message body is fetched, so nothing can be marked read. What is printed is
//! counts, field names and timings, never mail content, label names, flag
//! values, addresses or subjects. Message IDs are never printed.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::pin::pin;
use std::time::{Duration, Instant};

use async_imap::Session;
use async_imap::extensions::idle::IdleResponse;
use async_imap::imap_proto::{AttributeValue, MailboxDatum, Response};
use futures_util::StreamExt;

use crate::diagnose::{DiagnoseError, MAX_CHANGES_MESSAGES, convert};
use crate::imap::connect::Secure;
use crate::sync::initial::{Listed, all_mail_name, list_ids};

/// How long the check listens for changes by default.
pub const DEFAULT_WINDOW: Duration = Duration::from_secs(180);

/// The fields asked for on every changed-since fetch. The same ones step 8a
/// will ask for.
const QUERY_FIELDS: &str = "(UID X-GM-MSGID X-GM-THRID FLAGS X-GM-LABELS)";

/// The kind of one line the server pushed while idling.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Shape {
    Exists,
    Expunge,
    Vanished,
    Recent,
    /// A FETCH line, with the names of the fields in it (never their values).
    Fetch(String),
    Other,
}

impl fmt::Display for Shape {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Exists => f.write_str("EXISTS"),
            Self::Expunge => f.write_str("EXPUNGE"),
            Self::Vanished => f.write_str("VANISHED"),
            Self::Recent => f.write_str("RECENT"),
            Self::Fetch(names) => write!(f, "FETCH ({names})"),
            Self::Other => f.write_str("other"),
        }
    }
}

fn attribute_name(value: &AttributeValue<'_>) -> &'static str {
    match value {
        AttributeValue::Uid(_) => "UID",
        AttributeValue::Flags(_) => "FLAGS",
        AttributeValue::ModSeq(_) => "MODSEQ",
        AttributeValue::GmailLabels(_) => "X-GM-LABELS",
        AttributeValue::GmailMsgId(_) => "X-GM-MSGID",
        AttributeValue::GmailThrId(_) => "X-GM-THRID",
        AttributeValue::InternalDate(_) => "INTERNALDATE",
        AttributeValue::Rfc822Size(_) => "RFC822.SIZE",
        _ => "other",
    }
}

/// What kind of line this is. Looks at the kind and the field names only.
pub fn shape_of(response: &Response<'_>) -> Shape {
    match response {
        Response::MailboxData(MailboxDatum::Exists(_)) => Shape::Exists,
        Response::MailboxData(MailboxDatum::Recent(_)) => Shape::Recent,
        Response::Expunge(_) => Shape::Expunge,
        Response::Vanished { .. } => Shape::Vanished,
        Response::Fetch(_, attributes) => {
            let names: BTreeSet<&str> = attributes.iter().map(attribute_name).collect();
            Shape::Fetch(names.into_iter().collect::<Vec<_>>().join("+"))
        }
        _ => Shape::Other,
    }
}

/// One line pushed by the server during IDLE.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub after_secs: u64,
    pub shape: Shape,
}

/// What one changed-since fetch returned, as counts.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Rows {
    pub total: u32,
    /// Rows for mail we had not listed before the wait.
    pub new_mail: u32,
    /// Rows for mail we had already listed.
    pub old_mail: u32,
    /// Rows for mail that was in the first listing but not in the last
    /// listing. Expected 0: mail that left All Mail cannot be fetched.
    pub for_gone_mail: u32,
    pub with_uid: u32,
    pub with_msgid: u32,
    pub with_thrid: u32,
    pub with_modseq: u32,
    pub with_labels: u32,
    pub with_a_flag: u32,
    pub highest_row_modseq: Option<u64>,
}

/// The facts about one fetch row. Pulled out of the library type so the
/// counting can be tested without a server.
#[derive(Debug, Clone, Default)]
pub struct RowFacts {
    pub uid: bool,
    pub msgid: Option<u64>,
    pub thrid: bool,
    pub modseq: Option<u64>,
    pub labels: bool,
    pub a_flag: bool,
}

impl Rows {
    /// Counts one row. `before` is the IDs listed before the wait; `gone`
    /// the IDs that were listed before but not after.
    pub fn add(&mut self, row: &RowFacts, before: &BTreeSet<u64>, gone: &BTreeSet<u64>) {
        self.total += 1;
        self.with_uid += u32::from(row.uid);
        self.with_msgid += u32::from(row.msgid.is_some());
        self.with_thrid += u32::from(row.thrid);
        self.with_modseq += u32::from(row.modseq.is_some());
        self.with_labels += u32::from(row.labels);
        self.with_a_flag += u32::from(row.a_flag);
        self.highest_row_modseq = self.highest_row_modseq.max(row.modseq);
        if let Some(id) = row.msgid {
            if before.contains(&id) {
                self.old_mail += 1;
            } else {
                self.new_mail += 1;
            }
            if gone.contains(&id) {
                self.for_gone_mail += 1;
            }
        }
    }
}

/// Where the mailbox stood at one moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Moment {
    pub exists: u32,
    pub highest_modseq: Option<u64>,
    pub uid_next: Option<u32>,
    pub uid_validity: Option<u32>,
}

/// Everything the check saw. Counts and names only.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangesReport {
    pub idle_advertised: bool,
    pub condstore_advertised: bool,
    pub start: Moment,
    pub end: Moment,
    /// Rows for `CHANGEDSINCE <current number>` before any change. Expected 0.
    /// `None` means Gmail refused the command.
    pub rows_at_current: Option<u32>,
    pub events: Vec<Event>,
    pub window_secs: u64,
    pub ids_before: u32,
    pub ids_after: u32,
    pub ids_gone: u32,
    pub ids_new: u32,
    /// `None` means Gmail refused `CHANGEDSINCE`.
    pub changed: Option<Rows>,
    /// Rows for `CHANGEDSINCE <number after>`. Expected 0.
    pub rows_after: Option<u32>,
}

impl ChangesReport {
    pub fn render(&self) -> String {
        let yes = |b: bool| if b { "yes" } else { "no" };
        let num = |v: Option<u64>| v.map_or("none".to_string(), |n| n.to_string());
        let mut out = String::from("Change-tracking check (read-only):\n");
        out.push_str(&format!(
            "  advertised: CONDSTORE={} IDLE={}\n",
            yes(self.condstore_advertised),
            yes(self.idle_advertised)
        ));
        out.push_str(&format!(
            "  All Mail: {} -> {} messages, highestmodseq {} -> {}, UIDVALIDITY {}\n",
            self.start.exists,
            self.end.exists,
            num(self.start.highest_modseq),
            num(self.end.highest_modseq),
            if self.start.uid_validity == self.end.uid_validity {
                "unchanged"
            } else {
                "CHANGED"
            },
        ));
        out.push_str(&format!(
            "  UID listing: {} before, {} after: {} new, {} gone\n",
            self.ids_before, self.ids_after, self.ids_new, self.ids_gone
        ));
        match self.rows_at_current {
            Some(n) => out.push_str(&format!(
                "  CHANGEDSINCE at the current number, before any change: {n} rows (expect 0)\n"
            )),
            None => out.push_str("  CHANGEDSINCE at the current number: REFUSED by Gmail\n"),
        }

        out.push_str(&format!(
            "\nIDLE for {} s: {} lines pushed\n",
            self.window_secs,
            self.events.len()
        ));
        let mut kinds: BTreeMap<&Shape, u32> = BTreeMap::new();
        for event in &self.events {
            *kinds.entry(&event.shape).or_default() += 1;
        }
        for (shape, count) in &kinds {
            out.push_str(&format!("  {count} x {shape}\n"));
        }
        for event in &self.events {
            out.push_str(&format!("  +{:>3} s  {}\n", event.after_secs, event.shape));
        }

        out.push_str("\nCHANGEDSINCE after the changes:\n");
        match &self.changed {
            None => out.push_str("  REFUSED by Gmail. Step 8a must not rely on it.\n"),
            Some(rows) => {
                out.push_str(&format!(
                    "  {} rows: {} for new mail, {} for mail already listed, {} for mail that \
                     left All Mail (expect 0)\n",
                    rows.total, rows.new_mail, rows.old_mail, rows.for_gone_mail
                ));
                out.push_str(&format!(
                    "  rows with: UID {}, X-GM-MSGID {}, X-GM-THRID {}, MODSEQ {}, \
                     X-GM-LABELS {}, at least one flag {}\n",
                    rows.with_uid,
                    rows.with_msgid,
                    rows.with_thrid,
                    rows.with_modseq,
                    rows.with_labels,
                    rows.with_a_flag
                ));
                out.push_str(&format!(
                    "  highest MODSEQ in rows: {}; highestmodseq after: {}\n",
                    num(rows.highest_row_modseq),
                    num(self.end.highest_modseq)
                ));
            }
        }
        match self.rows_after {
            Some(n) => out.push_str(&format!(
                "  CHANGEDSINCE at the number after: {n} rows (expect 0)\n"
            )),
            None => out.push_str("  CHANGEDSINCE at the number after: REFUSED by Gmail\n"),
        }
        out.push_str(
            "\nNo message body was fetched, nothing was written, and no ID is printed.\n",
        );
        out
    }
}

/// Selects All Mail read-only and reads where it stands.
async fn look<S: Secure>(session: &mut Session<S>, folder: &str) -> Result<Moment, DiagnoseError> {
    let mailbox = session.examine(folder).await.map_err(convert)?;
    Ok(Moment {
        exists: mailbox.exists,
        highest_modseq: mailbox.highest_modseq,
        uid_next: mailbox.uid_next,
        uid_validity: mailbox.uid_validity,
    })
}

async fn ids<S: Secure>(
    session: &mut Session<S>,
    exists: u32,
) -> Result<BTreeSet<u64>, DiagnoseError> {
    if exists == 0 {
        return Ok(BTreeSet::new());
    }
    let (rows, _unreadable): (Vec<Listed>, u32) = list_ids(session)
        .await
        .map_err(|_| DiagnoseError::Connection)?;
    Ok(rows.into_iter().map(|l| l.msgid).collect())
}

/// `UID FETCH 1:* (fields) (CHANGEDSINCE n)`. `Ok(None)` when Gmail refuses.
async fn changed_since<S: Secure>(
    session: &mut Session<S>,
    since: u64,
    before: &BTreeSet<u64>,
    gone: &BTreeSet<u64>,
) -> Result<Option<Rows>, DiagnoseError> {
    let query = format!("{QUERY_FIELDS} (CHANGEDSINCE {since})");
    let stream = match session.uid_fetch("1:*", query).await {
        Ok(stream) => stream,
        Err(error) => return refusal(error),
    };
    let mut stream = pin!(stream);
    let mut rows = Rows::default();
    while let Some(item) = stream.next().await {
        let fetch = match item {
            Ok(fetch) => fetch,
            Err(error) => return refusal(error),
        };
        let facts = RowFacts {
            uid: fetch.uid.is_some(),
            msgid: fetch.gmail_msg_id().copied(),
            thrid: fetch.gmail_thr_id().is_some(),
            modseq: fetch.modseq,
            labels: fetch.gmail_labels().is_some(),
            a_flag: fetch.flags().next().is_some(),
        };
        rows.add(&facts, before, gone);
    }
    Ok(Some(rows))
}

/// A refused command is an answer worth reporting. A broken connection is not.
fn refusal(error: async_imap::error::Error) -> Result<Option<Rows>, DiagnoseError> {
    use async_imap::error::Error;
    match error {
        Error::No(_) | Error::Bad(_) => {
            log::warn!("diagnose changes: CHANGEDSINCE refused");
            Ok(None)
        }
        other => Err(convert(other)),
    }
}

/// Runs the check. Takes the session by value because IDLE needs it, and
/// gives it back (if still usable) so the caller can log out.
///
/// `say` prints a line. `ready` waits for the user and returns false to
/// cancel. Nothing is changed in Gmail before `ready` returns.
pub async fn run<S: Secure>(
    mut session: Session<S>,
    window: Duration,
    say: &mut dyn FnMut(&str),
    ready: &mut dyn FnMut() -> bool,
) -> (Option<Session<S>>, Result<ChangesReport, DiagnoseError>) {
    macro_rules! step {
        ($expr:expr) => {
            match $expr {
                Ok(value) => value,
                Err(error) => return (Some(session), Err(error)),
            }
        };
    }

    let folder = match all_mail_name(&mut session).await {
        Ok(name) => name,
        Err(_) => return (Some(session), Err(DiagnoseError::NoAllMail)),
    };
    let caps = step!(session.capabilities().await.map_err(convert));
    let condstore = caps.has_str("CONDSTORE");
    let idle = caps.has_str("IDLE");

    let start = step!(look(&mut session, &folder).await);
    if start.exists > MAX_CHANGES_MESSAGES {
        return (Some(session), Err(DiagnoseError::TooManyForChanges));
    }
    let Some(number) = start.highest_modseq else {
        return (Some(session), Err(DiagnoseError::Unexpected));
    };
    let before = step!(ids(&mut session, start.exists).await);
    let empty = BTreeSet::new();
    let rows_at_current = step!(changed_since(&mut session, number, &before, &empty).await)
        .map(|rows| rows.total);

    say(&format!(
        "Baseline taken: {} messages in All Mail. IDLE is {}.",
        start.exists,
        if idle { "advertised" } else { "NOT advertised" }
    ));
    if !idle {
        return (Some(session), Err(DiagnoseError::Unexpected));
    }
    say(&format!(
        "\nNow make changes from your phone. After you press Enter this listens for {} seconds.",
        window.as_secs()
    ));
    if !ready() {
        return (Some(session), Err(DiagnoseError::NotConfirmed));
    }
    say("Listening. Make your changes now...");

    // IDLE. The session goes into the handle and comes back with `done`.
    let mut handle = session.idle();
    if handle.init().await.is_err() {
        log::warn!("diagnose changes: IDLE refused");
        return (None, Err(DiagnoseError::Refused));
    }
    let began = Instant::now();
    let deadline = began + window;
    let mut events = Vec::new();
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        // The stop source must stay alive while waiting, or the wait ends.
        let (waiting, stop) = handle.wait_with_timeout(left);
        let outcome = waiting.await;
        drop(stop);
        match outcome {
            Ok(IdleResponse::NewData(data)) => {
                let event = Event {
                    after_secs: began.elapsed().as_secs(),
                    shape: shape_of(data.parsed()),
                };
                say(&format!("  +{} s  {}", event.after_secs, event.shape));
                events.push(event);
            }
            Ok(IdleResponse::Timeout) | Ok(IdleResponse::ManualInterrupt) => break,
            Err(_) => {
                log::warn!("diagnose changes: connection lost while idling");
                return (None, Err(DiagnoseError::Connection));
            }
        }
    }
    let mut session = match handle.done().await {
        Ok(session) => session,
        Err(_) => return (None, Err(DiagnoseError::Connection)),
    };

    // Now the same questions again.
    macro_rules! step_after {
        ($expr:expr) => {
            match $expr {
                Ok(value) => value,
                Err(error) => return (Some(session), Err(error)),
            }
        };
    }
    let end = step_after!(look(&mut session, &folder).await);
    let after_ids = step_after!(ids(&mut session, end.exists).await);
    let gone: BTreeSet<u64> = before.difference(&after_ids).copied().collect();
    let new = after_ids.difference(&before).count();
    let changed = step_after!(changed_since(&mut session, number, &before, &gone).await);
    let rows_after = match end.highest_modseq {
        Some(after) => step_after!(changed_since(&mut session, after, &after_ids, &empty).await)
            .map(|rows| rows.total),
        None => None,
    };
    let report = ChangesReport {
        idle_advertised: idle,
        condstore_advertised: condstore,
        start,
        end,
        rows_at_current,
        events,
        window_secs: window.as_secs(),
        ids_before: before.len() as u32,
        ids_after: after_ids.len() as u32,
        ids_gone: gone.len() as u32,
        ids_new: new as u32,
        changed,
        rows_after,
    };
    (Some(session), Ok(report))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(line: &str) -> Shape {
        let (_, response) = Response::parse(line.as_bytes()).expect("parses");
        shape_of(&response)
    }

    #[test]
    fn push_lines_are_sorted_into_kinds() {
        assert_eq!(shape("* 5 EXISTS\r\n"), Shape::Exists);
        assert_eq!(shape("* 2 EXPUNGE\r\n"), Shape::Expunge);
        assert_eq!(shape("* 1 RECENT\r\n"), Shape::Recent);
        assert_eq!(shape("* VANISHED 4:6\r\n"), Shape::Vanished);
        assert_eq!(shape("* OK still here\r\n"), Shape::Other);
    }

    #[test]
    fn a_fetch_line_shows_field_names_never_values() {
        let got = shape("* 3 FETCH (UID 9 FLAGS (\\Seen secretflag) MODSEQ (77))\r\n");
        let text = got.to_string();
        assert_eq!(text, "FETCH (FLAGS+MODSEQ+UID)");
        assert!(!text.contains("secretflag"));
    }

    fn row(msgid: Option<u64>, modseq: Option<u64>) -> RowFacts {
        RowFacts {
            uid: true,
            msgid,
            thrid: true,
            modseq,
            labels: true,
            a_flag: false,
        }
    }

    #[test]
    fn rows_are_counted_by_kind() {
        let before: BTreeSet<u64> = [1, 2, 3].into();
        let gone: BTreeSet<u64> = [3].into();
        let mut rows = Rows::default();
        rows.add(&row(Some(1), Some(10)), &before, &gone);
        rows.add(&row(Some(9), Some(12)), &before, &gone);
        rows.add(&row(None, None), &before, &gone);
        rows.add(&row(Some(3), Some(11)), &before, &gone);
        assert_eq!(rows.total, 4);
        assert_eq!(rows.old_mail, 2);
        assert_eq!(rows.new_mail, 1);
        assert_eq!(rows.for_gone_mail, 1);
        assert_eq!(rows.with_modseq, 3);
        assert_eq!(rows.with_msgid, 3);
        assert_eq!(rows.highest_row_modseq, Some(12));
    }

    fn sample() -> ChangesReport {
        let moment = |exists, modseq| Moment {
            exists,
            highest_modseq: Some(modseq),
            uid_next: Some(10),
            uid_validity: Some(1),
        };
        ChangesReport {
            idle_advertised: true,
            condstore_advertised: true,
            start: moment(4, 100),
            end: moment(4, 130),
            rows_at_current: Some(0),
            events: vec![
                Event {
                    after_secs: 12,
                    shape: Shape::Exists,
                },
                Event {
                    after_secs: 20,
                    shape: Shape::Fetch("FLAGS+MODSEQ+UID".into()),
                },
            ],
            window_secs: 180,
            ids_before: 4,
            ids_after: 4,
            ids_gone: 1,
            ids_new: 1,
            changed: Some(Rows {
                total: 3,
                new_mail: 1,
                old_mail: 2,
                ..Rows::default()
            }),
            rows_after: Some(0),
        }
    }

    #[test]
    fn the_report_has_counts_and_no_ids() {
        let text = sample().render();
        assert!(text.contains("2 lines pushed"));
        assert!(text.contains("1 x EXISTS"));
        assert!(text.contains("FETCH (FLAGS+MODSEQ+UID)"));
        assert!(text.contains("3 rows: 1 for new mail, 2 for mail already listed"));
        assert!(text.contains("UIDVALIDITY unchanged"));
        assert!(text.contains("no ID is printed"));
    }

    #[test]
    fn a_refusal_is_reported_as_an_answer() {
        let mut report = sample();
        report.changed = None;
        report.rows_after = None;
        let text = report.render();
        assert!(text.contains("REFUSED by Gmail. Step 8a must not rely on it."));
    }
}
