//! Focus view: which inbox mail matters while coding. The decision for one
//! email, from the owner's rules and habits. No screen code, and only
//! [`engine`] reads the database. Nothing here logs: rules, habits and mail are
//! private.

pub mod common;
pub mod engine;
pub mod habits;
pub mod rules;

use crate::search::words::{body_words, words};
use common::Lean;
use habits::{Says, Sender};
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
        let (name, address) = split_sender(from);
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

pub(crate) fn split_sender(from: &str) -> (&str, &str) {
    match (from.rfind('<'), from.rfind('>')) {
        (Some(l), Some(r)) if l < r => (&from[..l], &from[l + 1..r]),
        _ => ("", from),
    }
}

/// The address of a sender as stored, ready to compare.
pub fn stored_address(from: &str) -> String {
    clean_address(split_sender(from).1)
}

/// What is known from earlier mail.
#[derive(Debug, Clone, Copy, Default)]
pub struct History {
    /// What the owner did with this sender's emails.
    pub sender: Sender,
    /// What the words of the subject say.
    pub words: Lean,
    /// Unix seconds.
    pub now: i64,
}

/// Why an email is shown or hidden, strongest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    /// The sender's address was added on its own.
    GoldAddress,
    /// The owner reported this sender's mail as spam.
    Spam,
    /// This set matches (its place in [`Rules::sets`]).
    Set(usize),
    /// The owner replied to this sender, starred their mail, or got an
    /// answer from them.
    Answered,
    /// The sender's mail is archived, deleted or ignored more than opened.
    UsuallyPutAway,
    UsuallyOpened,
    /// No set matches, and the owner never did anything with this sender's
    /// mail but put it away.
    NewSender,
    /// What the owner does with mail that has these subject words.
    Words,
    /// Only sets that also hit their own blocked word match, and habits say
    /// nothing clear.
    BlockedButUnclear,
    /// Habits say nothing clear.
    Unclear,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub show: bool,
    pub reason: Reason,
}

/// Decides one email. The first line that fits wins.
pub fn decide(rules: &Rules, mail: &Mail, history: &History) -> Decision {
    settle(rules.check(mail), history)
}

/// The same, when what the rules say is already known.
pub fn settle(found: Match, history: &History) -> Decision {
    let sender = &history.sender;
    let (show, reason) = match found {
        Match::Gold => (true, Reason::GoldAddress),
        _ if sender.is_spam() => (false, Reason::Spam),
        Match::Set(at) => (true, Reason::Set(at)),
        Match::OnlyBlocked | Match::Nothing => match sender.says(history.now) {
            Says::Answered => (true, Reason::Answered),
            Says::UsuallyPutAway => (false, Reason::UsuallyPutAway),
            Says::UsuallyOpened => (true, Reason::UsuallyOpened),
            // Only a set lets a new sender in, never words.
            Says::Unclear if found == Match::Nothing && sender.is_new() => {
                (false, Reason::NewSender)
            }
            Says::Unclear => match history.words {
                Lean::Show => (true, Reason::Words),
                Lean::Hide => (false, Reason::Words),
                Lean::Unclear if found == Match::OnlyBlocked => (true, Reason::BlockedButUnclear),
                Lean::Unclear => (true, Reason::Unclear),
            },
        },
    };
    Decision { show, reason }
}
