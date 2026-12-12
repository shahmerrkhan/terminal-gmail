//! Deciding which Takeout messages are the same mail as one already known
//! over IMAP, and counting the answers.
//!
//! The rule is strict: Message-ID, thread ID, date, sender and subject must
//! all agree with the same single IMAP mail. Anything else means "would
//! download normally over IMAP". Nothing is ever saved here: this only counts
//! and remembers where each unique match sits in the file (step 7b-1 saves).

use std::collections::{HashMap, HashSet};
use std::io::{self, BufRead};

use super::clean::{self, Discarded, MailKey};
use super::mbox::MboxReader;

/// One mail as read over IMAP.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ImapMail {
    /// `X-GM-MSGID`. The ID a saved mail gets. Never used for matching.
    pub msg_id: u64,
    pub key: MailKey,
    /// What the server says now (step 7b-1 saves these, not Takeout's).
    pub uid: Option<u32>,
    pub flags: i64,
    /// One label per line, as the IMAP download writes them.
    pub labels: String,
    pub internal_date: Option<i64>,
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
    /// Takeout mails whose Message-ID is already stored (step 7b-1): left
    /// alone.
    pub already_stored: u64,
    /// How many different label texts were not names Gmail uses (user labels
    /// or text never seen). Only the number is kept.
    pub unfamiliar_labels: u64,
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
        if self.thread_verdict() == ThreadVerdict::NothingToCheck && self.already_stored > 0 {
            return format!(
                "Nothing new to check: {} of {} Takeout mails are already stored.\n",
                self.already_stored, self.total
            );
        }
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
        if self.already_stored > 0 {
            out.push_str(&format!(
                "  already stored (left alone): {}\n",
                self.already_stored
            ));
        }
        out.push_str(&format!(
            "Information only, not used for matching: {} of {} matched mails have the same \
             number in the mbox separator line as the IMAP message ID.\n",
            self.separator_is_msg_id, self.matched
        ));
        out
    }
}

/// One unique match: the Takeout message at `offset` is the IMAP mail at
/// `imap_index`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Match {
    pub offset: u64,
    pub imap_index: usize,
}

/// The result of pass 1: the counts, the unique matches (in file order) and
/// the IMAP side, kept for the second look at each match.
pub struct Scan {
    pub report: Report,
    pub matches: Vec<Match>,
    pub matcher: Matcher,
    /// The file's size when it was read, so a change can be noticed.
    pub bytes_read: u64,
}

/// What the Takeout mails that found one IMAP mail by Message-ID say.
#[derive(Default)]
struct Claim {
    /// Every Takeout mail that found this IMAP mail, matching or not.
    total: u64,
    /// Those whose other fields all agree.
    clean: u64,
    offset: u64,
    same_separator: bool,
}

/// Reads the whole mbox as a stream and counts. Writes nothing anywhere.
pub fn check<R: BufRead>(
    reader: R,
    imap: Vec<ImapMail>,
    imap_unreadable: u64,
) -> io::Result<Report> {
    Ok(scan(reader, imap, imap_unreadable, &HashSet::new())?.report)
}

/// Pass 1. `stored_ids` are the cleaned Message-IDs of mail already stored:
/// a Takeout mail with one of them is counted and left alone.
pub fn scan<R: BufRead>(
    reader: R,
    imap: Vec<ImapMail>,
    imap_unreadable: u64,
    stored_ids: &HashSet<String>,
) -> io::Result<Scan> {
    let matcher = Matcher::new(imap);
    let mut report = Report {
        imap_mails: matcher.len() as u64 + imap_unreadable,
        imap_unreadable,
        ..Report::default()
    };
    let mut claims: HashMap<usize, Claim> = HashMap::new();
    let mut unfamiliar: HashSet<String> = HashSet::new();
    let mut reader = MboxReader::new(reader);
    for message in reader.by_ref() {
        let message = message?;
        report.total += 1;
        if message.stray_data || message.header_too_big || message.truncated {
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
        for label in &parsed.labels {
            if !clean::is_familiar_label(label) {
                unfamiliar.insert(label.to_lowercase());
            }
        }
        let Some(id) = &parsed.key.message_id else {
            report.unreadable += 1;
            continue;
        };
        if stored_ids.contains(id) {
            report.already_stored += 1;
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
                let claim = claims.entry(index).or_default();
                claim.total += 1;
                if diff.any() {
                    report.differs += 1;
                    report.differ_thread += u64::from(diff.thread);
                    report.differ_date += u64::from(diff.date);
                    report.differ_sender += u64::from(diff.sender);
                    report.differ_subject += u64::from(diff.subject);
                } else {
                    claim.clean += 1;
                    claim.offset = message.offset;
                    claim.same_separator = message.separator_number
                        == Some(matcher.mail(index).msg_id);
                }
            }
        }
    }
    report.unfamiliar_labels = unfamiliar.len() as u64;
    // Every Takeout mail that found an IMAP mail by Message-ID is a claim on
    // it, also one whose other fields differ. Two claims on one IMAP mail
    // mean none of them is trusted: a resent mail or a list copy must never
    // put the wrong body under a real ID.
    let mut matches = Vec::new();
    for (index, claim) in claims {
        if claim.total > 1 {
            report.ambiguous += claim.clean;
        } else if claim.clean == 1 {
            report.matched += 1;
            report.separator_is_msg_id += u64::from(claim.same_separator);
            matches.push(Match {
                offset: claim.offset,
                imap_index: index,
            });
        }
    }
    matches.sort_by_key(|m| m.offset);
    Ok(Scan {
        report,
        matches,
        matcher,
        bytes_read: reader.bytes_read(),
    })
}
