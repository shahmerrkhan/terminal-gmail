//! What the owner does with mail that has certain words in its subject, and
//! which words are too common to say anything.

use std::collections::HashMap;

use super::habits::numbers::*;
use super::habits::{Outcome, ROUNDING, Tally};

/// Words that say nothing about an email, as `search::words` splits them (so
/// "don't" is "don" and "t"). Only plain words: a word that can name a kind
/// of mail, such as "invoice" or "failed", is left to the counting.
const STOP_WORDS: &[&str] = &[
    "a", "about", "after", "all", "also", "am", "an", "and", "any", "are", "as", "at", "be",
    "been", "before", "but", "by", "can", "d", "did", "do", "does", "don", "for", "from", "fw",
    "fwd", "had", "has", "have", "he", "her", "here", "his", "how", "i", "if", "in", "into", "is",
    "it", "its", "just", "ll", "m", "me", "more", "my", "no", "not", "now", "of", "on", "or",
    "our", "out", "re", "s", "she", "so", "t", "than", "that", "the", "their", "them", "then",
    "there", "these", "they", "this", "to", "up", "us", "ve", "was", "we", "were", "what", "when",
    "which", "who", "why", "will", "with", "you", "your",
];

pub fn is_stop_word(word: &str) -> bool {
    STOP_WORDS.binary_search(&word).is_ok()
}

/// What a subject's words say.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Lean {
    Show,
    Hide,
    /// In between, or too little to learn from.
    #[default]
    Unclear,
}

fn lean(tally: &Tally) -> Lean {
    match tally.opened_share() {
        Some(share) if share >= WORDS_SHOW_AT - ROUNDING => Lean::Show,
        Some(share) if share <= WORDS_HIDE_AT + ROUNDING => Lean::Hide,
        _ => Lean::Unclear,
    }
}

#[derive(Default)]
struct Word {
    /// Emails that have it, whether or not anything was done with them.
    mails: u32,
    tally: Tally,
}

/// The habits of every subject word. A word is a number the caller gives it.
#[derive(Default)]
pub struct Words {
    mails: u32,
    words: HashMap<u32, Word>,
}

impl Words {
    /// One received email: the different words of its subject, and what was
    /// done with it.
    pub fn add(&mut self, words: &[u32], done: Option<(Outcome, i64)>, now: i64) {
        self.mails += 1;
        for word in words {
            let word = self.words.entry(*word).or_default();
            word.mails += 1;
            if let Some((outcome, at)) = done {
                word.tally.add(outcome, at, now);
            }
        }
    }

    /// What these different words say together.
    pub fn lean(&self, words: &[u32]) -> Lean {
        let common = f64::from(self.mails) * COMMON_WORD - ROUNDING;
        let mut sum = Tally::default();
        for word in words.iter().filter_map(|word| self.words.get(word)) {
            let dropped = f64::from(word.mails) >= common && lean(&word.tally) == Lean::Unclear;
            if word.tally.emails() >= ENOUGH_EMAILS && !dropped {
                sum.join(&word.tally);
            }
        }
        lean(&sum)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: i64 = 1_800_000_000;
    /// The word under test, and one that every tested subject has too.
    const COMMON: u32 = 1;
    const TOPIC: u32 = 2;

    fn add(words: &mut Words, ids: &[u32], opened: usize, put_away: usize, untouched: usize) {
        for (outcome, count) in [
            (Some((Outcome::Opened, NOW)), opened),
            (Some((Outcome::PutAway, NOW)), put_away),
            (None, untouched),
        ] {
            for _ in 0..count {
                words.add(ids, outcome, NOW);
            }
        }
    }

    #[test]
    fn focus_stop_words_are_sorted_and_as_the_splitter_makes_them() {
        assert!(STOP_WORDS.is_sorted());
        for word in STOP_WORDS {
            assert_eq!(crate::search::words::words(word), [*word]);
        }
        assert!(is_stop_word("your") && is_stop_word("re"));
        assert!(!is_stop_word("invoice") && !is_stop_word("failed"));
    }

    #[test]
    fn focus_words_need_three_emails() {
        let mut words = Words::default();
        add(&mut words, &[TOPIC], 2, 0, 10);
        assert_eq!(words.lean(&[TOPIC]), Lean::Unclear);
        add(&mut words, &[TOPIC], 1, 0, 0);
        assert_eq!(words.lean(&[TOPIC]), Lean::Show);
        assert_eq!(words.lean(&[]), Lean::Unclear);
        assert_eq!(words.lean(&[99]), Lean::Unclear);
    }

    #[test]
    fn focus_words_show_from_sixty_percent_and_hide_to_forty() {
        for (opened, want) in [(3, Lean::Show), (2, Lean::Hide)] {
            let mut words = Words::default();
            add(&mut words, &[TOPIC], opened, 5 - opened, 0);
            assert_eq!(words.lean(&[TOPIC]), want);
        }
        let mut words = Words::default();
        add(&mut words, &[TOPIC], 2, 2, 0);
        assert_eq!(words.lean(&[TOPIC]), Lean::Unclear);
    }

    /// A topic that is always opened (4 emails), and a common word that is
    /// in `common` of 100 emails: `put_away` of them put away, the topic's 4
    /// and `opened` more opened.
    fn with_common(common: usize, opened: usize, put_away: usize) -> Words {
        let mut words = Words::default();
        add(&mut words, &[COMMON, TOPIC], 4, 0, 0);
        let untouched = common - 4 - opened - put_away;
        add(&mut words, &[COMMON], opened, put_away, untouched);
        add(&mut words, &[], 0, 0, 100 - common);
        words
    }

    #[test]
    fn focus_a_word_in_eighty_percent_of_mail_is_dropped_unless_it_leans() {
        let both = [COMMON, TOPIC];
        // Half of its 40 were opened. It would pull the topic to 24 of 44.
        assert_eq!(with_common(79, 16, 20).lean(&both), Lean::Unclear);
        assert_eq!(with_common(80, 16, 20).lean(&both), Lean::Show);
        assert_eq!(with_common(80, 16, 20).lean(&[COMMON]), Lean::Unclear);
        // It leans to put away (4 of 40), so it stays and counts.
        assert_eq!(with_common(80, 0, 36).lean(&both), Lean::Hide);
        assert_eq!(with_common(100, 0, 36).lean(&both), Lean::Hide);
    }
}
