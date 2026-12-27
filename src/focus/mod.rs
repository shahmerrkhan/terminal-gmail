//! Focus view: which inbox mail matters while coding. This step holds only the
//! decision for one email, from the owner's rules and habits. No screen or
//! database code, and nothing here logs: rules, habits and mail are private.

pub mod habits;
pub mod rules;

use crate::search::words::{body_words, words};
use habits::{Lean, Tally};
use rules::{Match, Rules, clean_address};

/// One email, with its text already split into words.
#[derive(Clone)]
pub struct Mail {
    address: String,
    name: Vec<String>,
    subject: Vec<String>,
    body: Vec<String>,
}

impl Mail {
    /// `address` is the sender's real address, `name` only their display name.
    /// The HTML is read only when there is no plain text.
    pub fn new(address: &str, name: &str, subject: &str, text: &str, html: &str) -> Mail {
        Mail {
            address: clean_address(address),
            name: words(name),
            subject: words(subject),
            body: body_words(text, html),
        }
    }

    /// `from` is a sender as stored: `Name <address>`, or only an address.
    pub fn from_stored(from: &str, subject: &str, text: &str, html: &str) -> Mail {
        let (name, address) = match (from.rfind('<'), from.rfind('>')) {
            (Some(l), Some(r)) if l < r => (&from[..l], &from[l + 1..r]),
            _ => ("", from),
        };
        Mail::new(address, name, subject, text, html)
    }

    /// The words next to each other and in this order, all in one of the
    /// sender's name, the subject or the text.
    fn has(&self, phrase: &[String]) -> bool {
        !phrase.is_empty()
            && [&self.name, &self.subject, &self.body]
                .iter()
                .any(|part| part.windows(phrase.len()).any(|run| run == phrase))
    }
}

/// What is known about the sender and subject from earlier mail.
#[derive(Debug, Clone, Copy, Default)]
pub struct History {
    /// This is the first email from this address.
    pub first_time: bool,
    /// What the owner did with this sender's emails.
    pub sender: Tally,
    /// What the owner did with emails that have the same subject words.
    pub subject: Tally,
}

/// Why an email is shown or hidden.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The sender's address was added on its own.
    GoldAddress,
    /// This set matches (its place in [`Rules::sets`]).
    Set(usize),
    /// What the owner usually does with this sender's mail.
    SenderHabit,
    /// What the owner usually does with mail that has these subject words.
    SubjectHabit,
    /// Only sets that also hit their own blocked word match, and habits say
    /// nothing clear.
    BlockedButUnclear,
    /// No set matches and the sender is new.
    FirstTimeSender,
    /// No set matches and habits say nothing clear.
    NothingMatches,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub show: bool,
    pub reason: Reason,
}

/// Decides one email. The first line that fits wins.
pub fn decide(rules: &Rules, mail: &Mail, history: &History) -> Decision {
    let (unclear_shows, unclear) = match rules.check(mail) {
        Match::Gold => return decision(true, Reason::GoldAddress),
        Match::Set(at) => return decision(true, Reason::Set(at)),
        Match::OnlyBlocked => (true, Reason::BlockedButUnclear),
        Match::Nothing if history.first_time => {
            return decision(false, Reason::FirstTimeSender);
        }
        Match::Nothing => (false, Reason::NothingMatches),
    };
    // The sender first; subject words only when the sender settles nothing.
    for (tally, reason) in [
        (&history.sender, Reason::SenderHabit),
        (&history.subject, Reason::SubjectHabit),
    ] {
        match tally.lean() {
            Lean::Show => return decision(true, reason),
            Lean::Hide => return decision(false, reason),
            Lean::Unclear => {}
        }
    }
    decision(unclear_shows, unclear)
}

fn decision(show: bool, reason: Reason) -> Decision {
    Decision { show, reason }
}
