//! What the owner usually does with mail, counted so that recent habits beat
//! old ones. The caller passes the time in, so tests need no real clock.

/// Points lose half their weight every this many days.
const HALF_LIFE_DAYS: f64 = 60.0;
/// This share of "for" points or more shows, and [`HIDE_AT`] or less hides.
const SHOW_AT: f64 = 0.6;
const HIDE_AT: f64 = 0.4;
/// Enough history, when there is no reply or star.
const ENOUGH_EMAILS: u32 = 3;
/// An email passed over on this many different days counts as ignored.
pub const IGNORED_AFTER_DAYS: usize = 3;
/// Room for rounding, so exactly 60% counts as 60%.
const ROUNDING: f64 = 1e-9;

/// Something the owner did with one email.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    Replied,
    Starred,
    Opened,
    /// Archived, deleted or marked as spam.
    PutAway,
    /// Seen on enough different days without being opened.
    Ignored,
}

impl Action {
    /// Points: above zero is for the sender, below is against.
    fn points(self) -> i32 {
        match self {
            Action::Replied | Action::Starred => 3,
            Action::Opened => 1,
            Action::PutAway | Action::Ignored => -1,
        }
    }
}

/// What is written down about one email.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Did {
    Opened,
    /// Archived, deleted or marked as spam.
    PutAway,
    /// It was on screen, and was not opened.
    Passed,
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

/// What the records of one email count as, for [`Tally::add_email`]. Passing
/// it over counts only from the day that makes it [`IGNORED_AFTER_DAYS`]
/// different days. Days without a look are not records, so they add nothing.
pub fn actions(records: &[Record]) -> Vec<(Action, i64)> {
    let mut out = Vec::new();
    let mut passed: Vec<(i64, i64)> = Vec::new();
    for record in records {
        match record.did {
            Did::Opened => out.push((Action::Opened, record.at)),
            Did::PutAway => out.push((Action::PutAway, record.at)),
            Did::Passed => passed.push((record.day, record.at)),
        }
    }
    passed.sort_unstable();
    passed.dedup_by_key(|(day, _)| *day);
    if let Some(&(_, at)) = passed.get(IGNORED_AFTER_DAYS - 1) {
        out.push((Action::Ignored, at));
    }
    out
}

/// Counted habits, for one sender or for a subject's words.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tally {
    shown: f64,
    hidden: f64,
    emails: u32,
    replied_or_starred: bool,
}

/// What a tally says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lean {
    Show,
    Hide,
    /// In between, or too little history.
    Unclear,
}

impl Tally {
    /// Counts one email, once, by the strongest thing done with it. Opening
    /// beats putting away, so archiving an email after reading it is not
    /// against its sender. Times are in seconds, like `now`.
    pub fn add_email(&mut self, actions: &[(Action, i64)], now: i64) {
        let Some(&(action, at)) = actions
            .iter()
            .max_by_key(|(action, at)| (action.points(), *at))
        else {
            return;
        };
        // A time in the future (a clock set back) counts as now.
        let days = now.saturating_sub(at).max(0) as f64 / 86_400.0;
        let points = f64::from(action.points()) * 0.5_f64.powf(days / HALF_LIFE_DAYS);
        if points > 0.0 {
            self.shown += points;
        } else {
            self.hidden -= points;
        }
        self.emails += 1;
        self.replied_or_starred |= matches!(action, Action::Replied | Action::Starred);
    }

    pub fn lean(&self) -> Lean {
        let total = self.shown + self.hidden;
        let enough = self.replied_or_starred || self.emails >= ENOUGH_EMAILS;
        if !enough || total <= 0.0 {
            return Lean::Unclear;
        }
        let share = self.shown / total;
        if share >= SHOW_AT - ROUNDING {
            Lean::Show
        } else if share <= HIDE_AT + ROUNDING {
            Lean::Hide
        } else {
            Lean::Unclear
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: i64 = 86_400;
    const NOW: i64 = 1_800_000_000;

    /// One email per entry: what was done, and how many days ago.
    fn tally(emails: &[(Action, i64)]) -> Tally {
        let mut tally = Tally::default();
        for &(action, days) in emails {
            tally.add_email(&[(action, NOW - days * DAY)], NOW);
        }
        tally
    }

    #[test]
    fn focus_too_little_history_is_unclear() {
        use Action::*;
        assert_eq!(tally(&[]).lean(), Lean::Unclear);
        assert_eq!(tally(&[(Opened, 0); 2]).lean(), Lean::Unclear);
        assert_eq!(tally(&[(Opened, 0); 3]).lean(), Lean::Show);
        assert_eq!(tally(&[(Ignored, 0); 2]).lean(), Lean::Unclear);
        assert_eq!(tally(&[(Ignored, 0); 3]).lean(), Lean::Hide);
        assert_eq!(tally(&[(Replied, 0)]).lean(), Lean::Show);
        assert_eq!(tally(&[(Starred, 0)]).lean(), Lean::Show);
    }

    #[test]
    fn focus_sixty_percent_shows_and_forty_hides() {
        use Action::*;
        let opened_of_five = |n: usize, days: i64| {
            let mut emails = vec![(Opened, days); n];
            emails.resize(5, (PutAway, days));
            tally(&emails).lean()
        };
        // Any age: fading must not round 60% down or 40% up.
        for days in 0..400 {
            assert_eq!(opened_of_five(3, days), Lean::Show);
            assert_eq!(opened_of_five(2, days), Lean::Hide);
        }
        let half = [(Opened, 0), (Opened, 0), (PutAway, 0), (PutAway, 0)];
        assert_eq!(tally(&half).lean(), Lean::Unclear);
    }

    #[test]
    fn focus_points_halve_every_sixty_days() {
        let close = |days: i64, want: f64| {
            let got = tally(&[(Action::Replied, days)]).shown;
            assert!((got - want).abs() < 1e-9, "{days} days gave {got}");
        };
        close(0, 3.0);
        close(60, 1.5);
        close(120, 0.75);
        // A time in the future counts as now.
        close(-10, 3.0);
    }

    #[test]
    fn focus_one_email_counts_once_by_the_strongest_action() {
        use Action::*;
        let mut tally = Tally::default();
        tally.add_email(&[(PutAway, NOW), (Opened, NOW - DAY), (Ignored, NOW)], NOW);
        assert_eq!(tally.emails, 1);
        assert_eq!(tally.hidden, 0.0);
        assert!(tally.shown > 0.9 && tally.shown < 1.0);
        // An email nothing was done with is not history.
        tally.add_email(&[], NOW);
        assert_eq!(tally.emails, 1);
    }

    #[test]
    fn focus_passing_over_counts_on_the_third_different_day() {
        let passed = |days: &[i64]| -> Vec<Record> {
            let one = |&day: &i64| Record {
                did: Did::Passed,
                day,
                at: day * DAY,
            };
            days.iter().map(one).collect()
        };
        assert_eq!(actions(&passed(&[1, 2])), []);
        assert_eq!(actions(&passed(&[1, 1, 1])), [], "one day, three looks");
        // A week away between the looks adds nothing.
        assert_eq!(actions(&passed(&[1, 9])), []);
        let ignored = [(Action::Ignored, 9 * DAY)];
        assert_eq!(actions(&passed(&[9, 1, 2])), ignored);
        assert_eq!(actions(&passed(&[1, 2, 9, 10])), ignored);
    }

    #[test]
    fn focus_very_old_habits_do_not_break_the_sum() {
        let mut tally = Tally::default();
        tally.add_email(&[(Action::Replied, i64::MIN)], i64::MAX);
        assert_eq!(tally.lean(), Lean::Unclear);
    }
}
