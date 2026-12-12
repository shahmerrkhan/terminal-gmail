//! Deciding which Takeout messages are the same mail as one already known
//! over IMAP, and counting the answers.
//!
//! The rule is strict: Message-ID, thread ID, date, sender and subject must
//! all agree with the same single IMAP mail. Anything else means "would
//! download normally over IMAP". Nothing is ever saved by this step: it only
//! counts.

use std::collections::HashMap;
use std::io::{self, BufRead};

use super::clean::{self, Discarded, MailKey};
use super::mbox::MboxReader;

/// One mail as read over IMAP.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImapMail {
    /// `X-GM-MSGID`. Used only for the information line, never for matching.
    pub msg_id: u64,
    pub key: MailKey,
}

/// Which fields of the one candidate differ.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Diff {
    pub thread: bool,
    pub date: bool,
    pub sender: bool,
    pub subject: bool,
}

impl Diff {
    pub fn any(self) -> bool {
        self.thread || self.date || self.sender || self.subject
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// No IMAP mail has this Message-ID.
    NotFound,
    /// More than one IMAP mail has this Message-ID.
    Ambiguous,
    /// Exactly one has it: the index, and which other fields differ.
    One(usize, Diff),
}

/// Two values agree only if both are there and equal.
fn agrees<T: PartialEq>(a: &Option<T>, b: &Option<T>) -> bool {
    a.is_some() && a == b
}

/// The IMAP mails, indexed by Message-ID.
pub struct Matcher {
    mails: Vec<ImapMail>,
    by_id: HashMap<String, Vec<usize>>,
}

impl Matcher {
    pub fn new(mails: Vec<ImapMail>) -> Self {
        let mut by_id: HashMap<String, Vec<usize>> = HashMap::new();
        for (i, mail) in mails.iter().enumerate() {
            if let Some(id) = &mail.key.message_id {
                by_id.entry(id.clone()).or_default().push(i);
            }
        }
        Self { mails, by_id }
    }

    /// A missing value never agrees, not even with another missing value.
    /// Only the subject can be empty on both sides.
    pub fn classify(&self, takeout: &MailKey) -> Outcome {
        let Some(id) = &takeout.message_id else {
            return Outcome::NotFound;
        };
        let candidates = match self.by_id.get(id) {
            None => return Outcome::NotFound,
            Some(c) => c,
        };
        let [index] = candidates.as_slice() else {
            return Outcome::Ambiguous;
        };
        let imap = &self.mails[*index].key;
        Outcome::One(
            *index,
            Diff {
                thread: !agrees(&takeout.thread_id, &imap.thread_id),
                date: !agrees(&takeout.date, &imap.date),
                sender: !agrees(&takeout.sender, &imap.sender),
                subject: takeout.subject != imap.subject,
            },
        )
    }

    pub fn mail(&self, index: usize) -> &ImapMail {
        &self.mails[index]
    }

    pub fn len(&self) -> usize {
        self.mails.len()
    }

    pub fn is_empty(&self) -> bool {
        self.mails.is_empty()
    }
}

/// The counts of one check. Every Takeout message lands in exactly one of
/// `skipped_*`, `matched` or the four "would download" reasons.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Report {
    pub imap_mails: u64,
    /// IMAP mails that could not be read (no IDs or no headers).
    pub imap_unreadable: u64,
    pub total: u64,
    pub skipped_spam: u64,
    pub skipped_trash: u64,
    pub matched: u64,
    /// Damaged data, a header block too big, or no Message-ID.
    pub unreadable: u64,
    /// No IMAP mail has the Message-ID.
    pub not_found: u64,
    /// Two or more mails share a Message-ID, on either side.
    pub ambiguous: u64,
    /// One IMAP mail has the Message-ID but other fields differ.
    pub differs: u64,
    pub differ_thread: u64,
    pub differ_date: u64,
    pub differ_sender: u64,
    pub differ_subject: u64,
    /// Mails (not skipped) whose Message-ID found exactly one IMAP mail.
    pub thread_checked: u64,
    /// Of those, how many have the same thread ID on both sides.
    pub thread_same: u64,
    /// Information only: of the matched mails, how many have the number in
    /// the mbox separator line equal to the IMAP `X-GM-MSGID`.
    pub separator_is_msg_id: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThreadVerdict {
    /// Every mail found on both sides has the same thread ID.
    Pass,
    Fail,
    /// No mail was found on both sides, so nothing can be said.
    NothingToCheck,
}

impl Report {
    pub fn would_download(&self) -> u64 {
        self.unreadable + self.not_found + self.ambiguous + self.differs
    }

    pub fn skipped(&self) -> u64 {
        self.skipped_spam + self.skipped_trash
    }

    pub fn thread_verdict(&self) -> ThreadVerdict {
        if self.thread_checked == 0 {
            ThreadVerdict::NothingToCheck
        } else if self.thread_same == self.thread_checked {
            ThreadVerdict::Pass
        } else {
            ThreadVerdict::Fail
        }
    }

    /// The text to print. Counts only. If the thread IDs do not agree it
    /// says so and stops there: the rule is not loosened.
    pub fn render(&self) -> String {
        let thread = format!(
            "Thread ID check: {} of {} mails found in both places have the same thread ID in \
             Takeout and over IMAP.",
            self.thread_same, self.thread_checked
        );
        match self.thread_verdict() {
            ThreadVerdict::Pass => {}
            ThreadVerdict::Fail => {
                return format!(
                    "{thread}\nFAIL: Takeout's thread ID is not the same as Gmail's over IMAP. \
                     Stopping here. The matching rule was not changed.\n"
                );
            }
            ThreadVerdict::NothingToCheck => {
                return format!(
                    "{thread}\nCANNOT TELL: no Takeout mail was found over IMAP by Message-ID \
                     (IMAP mails read: {}). Stopping here.\n",
                    self.imap_mails
                );
            }
        }
        let mut out = format!("{thread} PASS\n");
        out.push_str(&format!("IMAP mails read: {}", self.imap_mails));
        if self.imap_unreadable > 0 {
            out.push_str(&format!(" ({} unreadable)", self.imap_unreadable));
        }
        out.push_str(&format!(
            "\nTakeout mails: {}\n  matched: {}\n  would download normally over IMAP: {}\n    \
             not found over IMAP (by Message-ID): {}\n    several mails share the Message-ID: \
             {}\n    found, but a field differs: {}\n      thread ID: {}\n      date: {}\n      \
             sender: {}\n      subject: {}\n    unreadable or no Message-ID: {}\n  skipped \
             (spam or trash, never saved): {} (spam {}, trash {})\n",
            self.total,
            self.matched,
            self.would_download(),
            self.not_found,
            self.ambiguous,
            self.differs,
            self.differ_thread,
            self.differ_date,
            self.differ_sender,
            self.differ_subject,
            self.unreadable,
            self.skipped(),
            self.skipped_spam,
            self.skipped_trash,
        ));
        out.push_str(&format!(
            "Information only, not used for matching: {} of {} matched mails have the same \
             number in the mbox separator line as the IMAP message ID.\n",
            self.separator_is_msg_id, self.matched
        ));
        out
    }
}

/// Reads the whole mbox as a stream and counts. Writes nothing anywhere.
pub fn check<R: BufRead>(
    reader: R,
    imap: Vec<ImapMail>,
    imap_unreadable: u64,
) -> io::Result<Report> {
    let matcher = Matcher::new(imap);
    let mut report = Report {
        imap_mails: matcher.len() as u64 + imap_unreadable,
        imap_unreadable,
        ..Report::default()
    };
    // IMAP mail index -> (how many Takeout mails claim it, separator number
    // equals the IMAP message ID).
    let mut claims: HashMap<usize, (u64, bool)> = HashMap::new();
    for message in MboxReader::new(reader) {
        let message = message?;
        report.total += 1;
        if message.stray_data || message.header_too_big {
            report.unreadable += 1;
            continue;
        }
        let Some(parsed) = clean::parse_headers(&message.header) else {
            report.unreadable += 1;
            continue;
        };
        match clean::discarded(&parsed.labels) {
            Some(Discarded::Spam) => {
                report.skipped_spam += 1;
                continue;
            }
            Some(Discarded::Trash) => {
                report.skipped_trash += 1;
                continue;
            }
            None => {}
        }
        if parsed.key.message_id.is_none() {
            report.unreadable += 1;
            continue;
        }
        match matcher.classify(&parsed.key) {
            Outcome::NotFound => report.not_found += 1,
            Outcome::Ambiguous => report.ambiguous += 1,
            Outcome::One(index, diff) => {
                report.thread_checked += 1;
                if !diff.thread {
                    report.thread_same += 1;
                }
                if diff.any() {
                    report.differs += 1;
                    report.differ_thread += u64::from(diff.thread);
                    report.differ_date += u64::from(diff.date);
                    report.differ_sender += u64::from(diff.sender);
                    report.differ_subject += u64::from(diff.subject);
                } else {
                    let same = message.separator_number == Some(matcher.mail(index).msg_id);
                    let claim = claims.entry(index).or_insert((0, same));
                    claim.0 += 1;
                }
            }
        }
    }
    // Two Takeout mails claiming one IMAP mail are both ambiguous.
    for (count, same) in claims.into_values() {
        if count == 1 {
            report.matched += 1;
            report.separator_is_msg_id += u64::from(same);
        } else {
            report.ambiguous += count;
        }
    }
    Ok(report)
}
