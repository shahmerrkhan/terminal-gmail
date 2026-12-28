//! Which mail was looked at and passed over. A conversation counts as looked
//! at once its row was on screen for [`LOOK`] while somebody was at the
//! keyboard or the mouse, so a screen left open counts nothing. Once a day is
//! enough. No database code: the caller saves what [`Passes::take`] gives, in
//! small groups, never on every key.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use chrono::{Datelike, Local, TimeZone};

use crate::store::focus::Pass;

/// A row must be on screen this long.
const LOOK: Duration = Duration::from_secs(2);
/// Somebody is there for this long after a key or the mouse.
const PRESENT: Duration = Duration::from_secs(60);
/// Looks are saved together, at the latest this long after the first.
const SAVE_AFTER: Duration = Duration::from_secs(10);

/// The local day of a unix time, as a running number.
pub fn local_day(unix: i64) -> i64 {
    match Local.timestamp_opt(unix, 0).earliest() {
        Some(time) => i64::from(time.num_days_from_ce()),
        None => unix.div_euclid(86_400),
    }
}

/// A row: the date of its newest email, and its conversation. New mail in it
/// makes it another row.
pub type Row = (i64, u64);

#[derive(Default)]
pub struct Passes {
    /// The rows on screen, and since when.
    on_screen: HashMap<Row, Instant>,
    last_input: Option<Instant>,
    /// Since when somebody has been there without a break.
    present_since: Option<Instant>,
    /// The day it is, and when it began here (not known for the first).
    day: Option<i64>,
    day_began: Option<Instant>,
    /// The rows counted on this day.
    counted: HashSet<Row>,
    to_save: Vec<Pass>,
    save_at: Option<Instant>,
}

impl Passes {
    /// A key or the mouse was used.
    pub fn input(&mut self, now: Instant) {
        let away = self
            .last_input
            .is_none_or(|last| now.saturating_duration_since(last) > PRESENT);
        if away {
            self.present_since = Some(now);
        }
        self.last_input = Some(now);
    }

    /// When a row on screen since `since` has been looked at long enough.
    /// `None`: not before the next key.
    fn looked_at(&self, since: Instant) -> Option<Instant> {
        let mut began = since.max(self.present_since?);
        // Yesterday's look is not one of today.
        if let Some(day) = self.day_began {
            began = began.max(day);
        }
        let at = began + LOOK;
        (at <= self.last_input? + PRESENT).then_some(at)
    }

    /// Counts the rows that were looked at long enough by now. Call it before
    /// the rows change or a key is taken in.
    pub fn count(&mut self, now: Instant, unix: i64) {
        let day = local_day(unix);
        if self.day != Some(day) {
            self.day_began = self.day.map(|_| now);
            self.day = Some(day);
            self.counted.clear();
        }
        for (&row, &since) in &self.on_screen {
            if self.looked_at(since).is_some_and(|at| at <= now) && self.counted.insert(row) {
                self.to_save.push(Pass {
                    gm_thrid: row.1,
                    last_date: row.0,
                    day,
                    at: unix,
                });
            }
        }
        if !self.to_save.is_empty() && self.save_at.is_none() {
            self.save_at = Some(now + SAVE_AFTER);
        }
    }

    /// The rows that are on screen from now on.
    pub fn show(&mut self, rows: &[Row], now: Instant) {
        let old = std::mem::take(&mut self.on_screen);
        self.on_screen = rows
            .iter()
            .map(|row| (*row, old.get(row).copied().unwrap_or(now)))
            .collect();
    }

    /// It is time to save.
    pub fn is_due(&self, now: Instant) -> bool {
        self.save_at.is_some_and(|at| at <= now)
    }

    /// How long until there is something to count or to save.
    pub fn wait(&self, now: Instant) -> Option<Duration> {
        let next = self
            .on_screen
            .iter()
            .filter(|(row, _)| !self.counted.contains(row))
            .filter_map(|(_, since)| self.looked_at(*since))
            .chain(self.save_at)
            .min()?;
        Some(next.saturating_duration_since(now))
    }

    /// What is to be saved now.
    pub fn take(&mut self) -> Vec<Pass> {
        self.save_at = None;
        std::mem::take(&mut self.to_save)
    }

    /// These could not be saved: they are tried again later.
    pub fn put_back(&mut self, mut passes: Vec<Pass>, now: Instant) {
        passes.append(&mut self.to_save);
        self.to_save = passes;
        self.save_at = Some(now + SAVE_AFTER);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOON: i64 = 1_800_000_000;
    const ROW: Row = (100, 7);

    fn secs(n: u64) -> Duration {
        Duration::from_secs(n)
    }

    #[test]
    fn focus_a_look_takes_two_seconds() {
        let start = Instant::now();
        let mut p = Passes::default();
        p.input(start);
        p.show(&[ROW], start);
        assert_eq!(p.wait(start), Some(LOOK));
        p.count(start + secs(1), NOON);
        assert!(p.take().is_empty());
        // Scrolled away and back: the time starts again.
        p.show(&[], start + secs(1));
        p.show(&[ROW], start + secs(2));
        p.count(start + secs(3), NOON);
        assert!(p.take().is_empty());
        p.count(start + secs(4), NOON);
        assert_eq!(p.take().len(), 1);
        // Once a day.
        p.count(start + secs(9), NOON + 5);
        assert!(p.take().is_empty());
        assert_eq!(p.wait(start + secs(9)), None);
    }

    #[test]
    fn focus_a_screen_left_open_counts_nothing() {
        let start = Instant::now();
        let mut p = Passes::default();
        p.show(&[ROW], start);
        p.count(start + secs(50), NOON);
        assert!(p.take().is_empty(), "no key was ever pressed");
        p.input(start + secs(50));
        p.count(start + secs(53), NOON);
        assert_eq!(p.take().len(), 1);
        // Mail that comes while nobody is there.
        let (new, night) = ((200, 8), start + secs(5_000));
        p.show(&[new], night);
        p.count(night + secs(20_000), NOON + 86_400);
        assert!(p.take().is_empty());
        assert_eq!(p.wait(night), None);
        // The first key does not count the hours before it.
        let morning = night + secs(20_000);
        p.input(morning);
        p.count(morning, NOON + 86_400);
        assert!(p.take().is_empty());
        p.count(morning + secs(2), NOON + 86_400);
        assert_eq!(p.take().len(), 1);
    }

    #[test]
    fn focus_a_new_day_needs_a_new_look() {
        let start = Instant::now();
        let mut p = Passes::default();
        p.input(start);
        p.show(&[ROW], start);
        p.count(start + secs(2), NOON);
        assert_eq!(p.take().len(), 1);
        // Midnight passes with nobody there.
        let next = start + secs(43_200);
        p.count(next, NOON + 86_400);
        p.count(next + secs(60), NOON + 86_460);
        assert!(p.take().is_empty());
        p.input(next + secs(100));
        p.count(next + secs(102), NOON + 86_502);
        assert_eq!(p.take().len(), 1);
    }

    #[test]
    fn focus_looks_are_saved_together_and_again_after_a_failure() {
        let start = Instant::now();
        let mut p = Passes::default();
        p.input(start);
        p.show(&[ROW, (90, 6)], start);
        p.count(start + secs(2), NOON);
        assert!(!p.is_due(start + secs(11)));
        assert!(p.is_due(start + secs(12)));
        let taken = p.take();
        assert_eq!(taken.len(), 2);
        assert!(!p.is_due(start + secs(60)));
        p.put_back(taken, start + secs(12));
        assert!(!p.is_due(start + secs(21)));
        assert!(p.is_due(start + secs(22)));
        assert_eq!(p.take().len(), 2);
    }
}
