//! The owner's own rules: gold addresses, and sets of words.

use super::Mail;
use crate::search::words::words;
use std::collections::BTreeSet;
use std::fmt;

/// Everything in a set must match one email. Its blocked words apply to this
/// set only.
#[derive(Clone, PartialEq, Eq)]
pub struct WordSet {
    address: Option<String>,
    items: Vec<Vec<String>>,
    blocked: Vec<Vec<String>>,
}

/// A set as the owner typed it. An empty address means anyone.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SetText {
    pub address: String,
    pub words: Vec<String>,
    pub blocked: Vec<String>,
}

impl SetText {
    pub fn compile(&self) -> Result<WordSet, SetError> {
        fn refs(list: &[String]) -> Vec<&str> {
            list.iter().map(String::as_str).collect()
        }
        WordSet::new(&[&self.address], &refs(&self.words), &refs(&self.blocked))
    }
}

/// Why a set can't be made.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SetError {
    /// An address alone belongs in the gold list.
    NoWords,
    /// An item has no letter or digit, so it could never match.
    EmptyItem,
    /// An email has one sender, so two addresses could never both match.
    TwoAddresses,
}

impl fmt::Display for SetError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            SetError::NoWords => "A set needs at least one word.",
            SetError::EmptyItem => "Each word needs at least one letter or digit.",
            SetError::TwoAddresses => "A set can hold only one address.",
        })
    }
}

impl std::error::Error for SetError {}

impl WordSet {
    /// An item or blocked item is a word, or several words in order.
    pub fn new(addresses: &[&str], items: &[&str], blocked: &[&str]) -> Result<WordSet, SetError> {
        let addresses: BTreeSet<String> = addresses
            .iter()
            .map(|a| clean_address(a))
            .filter(|a| !a.is_empty())
            .collect();
        if addresses.len() > 1 {
            return Err(SetError::TwoAddresses);
        }
        if items.is_empty() {
            return Err(SetError::NoWords);
        }
        Ok(WordSet {
            address: addresses.into_iter().next(),
            items: phrases(items)?,
            blocked: phrases(blocked)?,
        })
    }

    fn matches(&self, mail: &Mail) -> bool {
        self.address.as_ref().is_none_or(|a| *a == mail.address)
            && self.items.iter().all(|item| mail.has(item))
    }

    fn blocks(&self, mail: &Mail) -> bool {
        self.blocked.iter().any(|item| mail.has(item))
    }
}

fn phrases(items: &[&str]) -> Result<Vec<Vec<String>>, SetError> {
    items
        .iter()
        .map(|item| {
            let phrase = words(item);
            if phrase.is_empty() {
                Err(SetError::EmptyItem)
            } else {
                Ok(phrase)
            }
        })
        .collect()
}

/// All the owner's rules.
#[derive(Clone, Default)]
pub struct Rules {
    gold: BTreeSet<String>,
    pub sets: Vec<WordSet>,
}

/// What the rules alone say about an email.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Match {
    Gold,
    /// The first matching set that is not blocked.
    Set(usize),
    /// Sets match, but each also hits its own blocked word.
    OnlyBlocked,
    Nothing,
}

impl Rules {
    /// Adds an address on its own. False when it is empty or already there.
    pub fn add_gold(&mut self, address: &str) -> bool {
        let address = clean_address(address);
        !address.is_empty() && self.gold.insert(address)
    }

    /// Whether the words of an email can change what the rules say. Only the
    /// sender's address of `mail` is looked at.
    pub fn needs_words(&self, mail: &Mail) -> bool {
        !self.gold.contains(&mail.address)
            && self
                .sets
                .iter()
                .any(|set| set.address.as_ref().is_none_or(|a| *a == mail.address))
    }

    pub(super) fn check(&self, mail: &Mail) -> Match {
        if self.gold.contains(&mail.address) {
            return Match::Gold;
        }
        let mut found = Match::Nothing;
        for (at, set) in self.sets.iter().enumerate() {
            if set.matches(mail) {
                if !set.blocks(mail) {
                    return Match::Set(at);
                }
                found = Match::OnlyBlocked;
            }
        }
        found
    }
}

/// An address as it is compared: capitals and outer spaces don't matter.
pub(crate) fn clean_address(address: &str) -> String {
    address.trim().to_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mail(subject: &str) -> Mail {
        Mail::new("bot@example.com", "Build Bot", subject, "", "")
    }

    fn set(items: &[&str]) -> WordSet {
        WordSet::new(&[], items, &[]).unwrap()
    }

    #[test]
    fn focus_words_match_whole_in_order_and_ignore_capitals_and_accents() {
        assert!(set(&["run failed"]).matches(&mail("RUN FAILED: ci")));
        assert!(set(&["resume"]).matches(&mail("Your Résumé")));
        assert!(!set(&["fail"]).matches(&mail("run failed")));
        assert!(!set(&["run failed"]).matches(&mail("failed run")));
        assert!(!set(&["run failed"]).matches(&mail("run has failed")));
    }

    #[test]
    fn focus_words_are_found_in_the_name_subject_or_text() {
        let text = Mail::new("a@example.com", "Ann Lee", "hello", "see the invoice", "");
        assert!(set(&["ann", "hello", "invoice"]).matches(&text));
        // The end of one part and the start of the next are not one phrase.
        assert!(!set(&["lee hello"]).matches(&text));
        assert!(!set(&["hello see"]).matches(&text));
        let html = Mail::new("a@example.com", "", "", "", "<p>the <b>invoice</b></p>");
        assert!(set(&["the invoice"]).matches(&html));
    }

    #[test]
    fn focus_every_item_of_a_set_must_match() {
        let both = set(&["run", "main"]);
        assert!(both.matches(&mail("main: run failed")));
        assert!(!both.matches(&mail("run failed")));
    }

    #[test]
    fn focus_sets_that_could_never_match_are_refused() {
        let make = |addresses: &[&str], items: &[&str], blocked: &[&str]| {
            WordSet::new(addresses, items, blocked).err()
        };
        assert_eq!(make(&["a@x.com"], &[], &["no"]), Some(SetError::NoWords));
        assert_eq!(make(&[], &["ok", "!!"], &[]), Some(SetError::EmptyItem));
        assert_eq!(make(&[], &["ok"], &[" "]), Some(SetError::EmptyItem));
        assert_eq!(
            make(&["a@x.com", "b@x.com"], &["ok"], &[]),
            Some(SetError::TwoAddresses)
        );
        // The same address twice is one address.
        assert_eq!(make(&["a@x.com", " A@X.com"], &["ok"], &[]), None);
    }

    #[test]
    fn focus_a_gold_address_is_the_real_address_not_the_name() {
        let mut rules = Rules::default();
        assert!(rules.add_gold(" Sarah@Example.com "));
        assert!(!rules.add_gold("sarah@example.com"));
        assert!(!rules.add_gold("  "));
        let real = Mail::new("SARAH@example.com", "", "hi", "", "");
        let faked = Mail::new("x@evil.example", "sarah@example.com", "hi", "", "");
        assert_eq!(rules.check(&real), Match::Gold);
        assert_eq!(rules.check(&faked), Match::Nothing);
        // Mail with no sender address is never gold.
        assert_eq!(
            rules.check(&Mail::new("", "", "hi", "", "")),
            Match::Nothing
        );
    }
}
