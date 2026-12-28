//! What the owner usually does with mail. Counted per sender here, and per
//! subject word in `common.rs`. The caller passes the time in, so tests need
//! no real clock.

/// The numbers to change when the focus view shows too much or too little.
pub mod numbers {
    /// This much history is needed before opening a sender's mail, or a
    /// word, says anything.
    pub const ENOUGH_EMAILS: u32 = 3;
    /// This many emails archived, deleted or ignored unopened can hide a
    /// sender.
    pub const PUT_AWAY_HIDES: u32 = 3;
    /// Opening this share of a sender's mail shows it. Below it, the sender's
    /// mail is put away more often than opened.
    pub const OPENED_SHARE: f64 = 0.5;
    /// An email passed over on this many different days counts as ignored.
    pub const IGNORED_AFTER_DAYS: usize = 3;
    /// For this many days a reply or a star beats mail that was put away.
    pub const FRESH_REPLY_DAYS: i64 = 60;
    /// What was done with an email counts half after this many days.
    pub const HALF_LIFE_DAYS: f64 = 60.0;
    /// Subject words opened this often or more show, and this often or less
    /// hide. In between they lean neither way.
    pub const WORDS_SHOW_AT: f64 = 0.6;
    pub const WORDS_HIDE_AT: f64 = 0.4;
    /// A word in this share of all mail or more is dropped, unless it leans.
    pub const COMMON_WORD: f64 = 0.8;
}

use numbers::*;

const DAY_SECS: i64 = 86_400;
/// Room for rounding, so exactly half counts as half.
pub(super) const ROUNDING: f64 = 1e-9;

/// What is written down about one email.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Did {
    Opened,
    /// Archived or deleted.
    PutAway,
    /// It was on screen, and was not opened.
    Passed,
    /// Marked read with a key, without opening it.
    MarkedRead,
    /// Marked unread again.
    MarkedUnread,
    /// Reported as spam.
    Spam,
}

/// One thing written down: at most one of each kind for an email and day.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Record {
    pub did: Did,
    /// The local day, as a running number.
    pub day: i64,
    /// Unix seconds.
    pub at: i64,
}

/// What one email says about its sender and its words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Opened,
    /// Archived, deleted, reported as spam or ignored, and never opened.
    PutAway,
}

/// What an email counts as, and since when. Opening it always wins, whenever
/// it was. `read_since` is the email's date when it is marked read: without
/// one of our own marks it was opened on another device.
pub fn outcome(records: &[Record], read_since: Option<i64>) -> Option<(Outcome, i64)> {
    let last = |did| {
        let times = records.iter().filter(|r| r.did == did).map(|r| r.at);
        times.max()
    };
    if let Some(at) = last(Did::Opened) {
        return Some((Outcome::Opened, at));
    }
    // The key was the last to change the mark (`None` is before any time).
    let by_key = last(Did::MarkedRead) > last(Did::MarkedUnread);
    if let Some(at) = read_since
        && !by_key
    {
        return Some((Outcome::Opened, at));
    }
    last(Did::PutAway)
        .max(last(Did::Spam))
        .or_else(|| ignored_at(records))
        .map(|at| (Outcome::PutAway, at))
}

/// When passing an email over began to count: on the day that makes it
/// [`IGNORED_AFTER_DAYS`] different days. Days without a look are not
/// records, so they add nothing.
fn ignored_at(records: &[Record]) -> Option<i64> {
    let passed = records.iter().filter(|r| r.did == Did::Passed);
    let mut days: Vec<(i64, i64)> = passed.map(|r| (r.day, r.at)).collect();
    days.sort_unstable();
    days.dedup_by_key(|(day, _)| *day);
    days.get(IGNORED_AFTER_DAYS - 1).map(|&(_, at)| at)
}

/// Emails opened and put away: how many, and their weight now.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Tally {
    opened: f64,
    put_away: f64,
    emails: u32,
    emails_put_away: u32,
}

impl Tally {
    pub fn add(&mut self, outcome: Outcome, at: i64, now: i64) {
        // A time in the future (a clock set back) counts as now.
        let days = now.saturating_sub(at).max(0) as f64 / DAY_SECS as f64;
        let weight = 0.5_f64.powf(days / HALF_LIFE_DAYS);
        self.emails += 1;
        match outcome {
            Outcome::Opened => self.opened += weight,
            Outcome::PutAway => {
                self.put_away += weight;
                self.emails_put_away += 1;
            }
        }
    }

    pub fn emails(&self) -> u32 {
        self.emails
    }

    /// Adds the weights and counts of another one.
    pub fn join(&mut self, other: &Tally) {
        self.opened += other.opened;
        self.put_away += other.put_away;
        self.emails += other.emails;
        self.emails_put_away += other.emails_put_away;
    }

    /// The share that was opened, recent mail counting more. `None`: nothing
    /// to go by.
    pub fn opened_share(&self) -> Option<f64> {
        let total = self.opened + self.put_away;
        (total > 0.0).then_some(self.opened / total)
    }
}

/// What is known about one sender.
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct Sender {
    tally: Tally,
    /// The newest reply or star.
    answered: Option<i64>,
    spam: bool,
}

/// What a sender's habits say.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Says {
    Answered,
    UsuallyPutAway,
    UsuallyOpened,
    Unclear,
}

impl Sender {
    /// One email of theirs that something was done with.
    pub fn add(&mut self, outcome: Outcome, at: i64, now: i64) {
        self.tally.add(outcome, at, now);
    }

    /// The owner replied to them or starred their mail, or they answered an
    /// email of the owner's.
    pub fn add_answer(&mut self, at: i64) {
        self.answered = self.answered.max(Some(at));
    }

    pub fn mark_spam(&mut self) {
        self.spam = true;
    }

    pub fn is_spam(&self) -> bool {
        self.spam
    }

    /// Nothing of theirs was ever opened, replied to or starred, however
    /// much they sent. Putting mail away unopened does not change that.
    pub fn is_new(&self) -> bool {
        self.answered.is_none() && self.tally.emails == self.tally.emails_put_away
    }

    /// The first line that fits wins.
    pub fn says(&self, now: i64) -> Says {
        let fresh = |at| now.saturating_sub(at) <= FRESH_REPLY_DAYS * DAY_SECS;
        let share = self.tally.opened_share();
        let half = share.is_some_and(|share| share >= OPENED_SHARE - ROUNDING);
        if self.answered.is_some_and(fresh) {
            Says::Answered
        } else if self.tally.emails_put_away >= PUT_AWAY_HIDES && share.is_some() && !half {
            Says::UsuallyPutAway
        } else if self.answered.is_some() {
            Says::Answered
        } else if self.tally.emails >= ENOUGH_EMAILS && half {
            Says::UsuallyOpened
        } else {
            Says::Unclear
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = DAY_SECS;
    const NOW: i64 = 1_800_000_000;

    fn record(did: Did, at: i64) -> Record {
        Record {
            did,
            day: at.div_euclid(DAY),
            at,
        }
    }

    /// Emails opened and put away, all this many days ago.
    fn sender(opened: usize, put_away: usize, days: i64) -> Sender {
        let mut sender = Sender::default();
        let at = NOW - days * DAY;
        for _ in 0..opened {
            sender.add(Outcome::Opened, at, NOW);
        }
        for _ in 0..put_away {
            sender.add(Outcome::PutAway, at, NOW);
        }
        sender
    }

    #[test]
    fn focus_three_emails_are_needed_and_half_opened_shows() {
        for days in 0..400 {
            let says = |opened, away| sender(opened, away, days).says(NOW);
            assert_eq!(says(2, 0), Says::Unclear);
            assert_eq!(says(3, 0), Says::UsuallyOpened);
            assert_eq!(says(0, 2), Says::Unclear);
            assert_eq!(says(0, 3), Says::UsuallyPutAway);
            // Exactly half is not "more often put away", at any age.
            assert_eq!(says(3, 3), Says::UsuallyOpened);
            assert_eq!(says(3, 4), Says::UsuallyPutAway);
            // Less than half, but not put away three times.
            assert_eq!(says(1, 2), Says::Unclear);
        }
    }

    #[test]
    fn focus_recent_habits_beat_old_ones() {
        let mut shop = sender(20, 0, 240);
        for _ in 0..5 {
            shop.add(Outcome::PutAway, NOW, NOW);
        }
        assert_eq!(shop.says(NOW), Says::UsuallyPutAway);
    }

    #[test]
    fn focus_a_reply_wins_for_sixty_days() {
        let mut sam = sender(0, 8, 1);
        sam.add_answer(NOW - 60 * DAY);
        assert_eq!(sam.says(NOW), Says::Answered);
        assert_eq!(sam.says(NOW + 1), Says::UsuallyPutAway);
        // Alone, an old reply still shows.
        let mut old = sender(0, 2, 1);
        old.add_answer(NOW - 900 * DAY);
        assert_eq!(old.says(NOW), Says::Answered);
        // The newest one counts.
        sam.add_answer(NOW);
        sam.add_answer(NOW - 90 * DAY);
        assert_eq!(sam.says(NOW + 1), Says::Answered);
    }

    #[test]
    fn focus_a_sender_is_new_until_something_is_opened_or_answered() {
        assert!(Sender::default().is_new());
        assert!(sender(0, 9, 1).is_new());
        assert!(!sender(1, 9, 1).is_new());
        let mut answered = sender(0, 1, 1);
        answered.add_answer(NOW);
        assert!(!answered.is_new());
    }

    #[test]
    fn focus_opening_wins_over_everything_else_done_with_an_email() {
        use Did::*;
        let all = [
            record(PutAway, NOW),
            record(Opened, NOW - DAY),
            record(MarkedRead, NOW),
            record(Spam, NOW),
        ];
        assert_eq!(outcome(&all, None), Some((Outcome::Opened, NOW - DAY)));
        assert_eq!(outcome(&[], None), None);
        let away = Some((Outcome::PutAway, NOW));
        assert_eq!(outcome(&all[..1], None), away);
        assert_eq!(outcome(&all[3..], None), away);
    }

    #[test]
    fn focus_a_read_elsewhere_is_an_open_and_the_key_is_nothing() {
        use Did::*;
        let sent = Some(NOW - 5 * DAY);
        let phone = Some((Outcome::Opened, NOW - 5 * DAY));
        assert_eq!(outcome(&[], sent), phone);
        // Archived here, then read on the phone.
        assert_eq!(outcome(&[record(PutAway, NOW)], sent), phone);
        let key = record(MarkedRead, NOW);
        assert_eq!(outcome(&[key], sent), None);
        // Opened after the key.
        let opened = Some((Outcome::Opened, NOW + 9));
        assert_eq!(outcome(&[key, record(Opened, NOW + 9)], sent), opened);
        // Put away after the key, never opened.
        let away = Some((Outcome::PutAway, NOW + 9));
        assert_eq!(outcome(&[key, record(PutAway, NOW + 9)], sent), away);
        // Marked unread again: a read after that is one on the phone.
        let unread = record(MarkedUnread, NOW + 1);
        assert_eq!(outcome(&[key, unread], sent), phone);
        assert_eq!(outcome(&[key, unread], None), None);
        let again = record(MarkedRead, NOW + 2);
        assert_eq!(outcome(&[key, unread, again], sent), None);
    }

    #[test]
    fn focus_passing_over_counts_on_the_third_different_day() {
        let passed = |days: &[i64]| {
            let records: Vec<Record> = days
                .iter()
                .map(|day| record(Did::Passed, day * DAY))
                .collect();
            outcome(&records, None)
        };
        assert_eq!(passed(&[1, 2]), None);
        assert_eq!(passed(&[1, 1, 1]), None, "one day, three looks");
        // A week away between the looks adds nothing.
        assert_eq!(passed(&[1, 9]), None);
        let ignored = Some((Outcome::PutAway, 9 * DAY));
        assert_eq!(passed(&[9, 1, 2]), ignored);
        assert_eq!(passed(&[1, 2, 9, 10]), ignored);
    }

    #[test]
    fn focus_odd_times_do_not_break_the_sums() {
        let mut old = Sender::default();
        for _ in 0..3 {
            old.add(Outcome::PutAway, i64::MIN, i64::MAX);
        }
        assert_eq!(old.says(i64::MAX), Says::Unclear);
        let mut ahead = Tally::default();
        ahead.add(Outcome::Opened, NOW + 10 * DAY, NOW);
        assert_eq!(ahead.opened, 1.0, "a time in the future counts as now");
    }
}
