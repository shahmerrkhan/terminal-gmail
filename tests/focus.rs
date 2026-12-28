//! The focus view decision, on the examples it was designed from. All made up.

use terminal_gmail::focus::common::Lean;
use terminal_gmail::focus::habits::{Outcome, Sender};
use terminal_gmail::focus::rules::{Rules, WordSet};
use terminal_gmail::focus::{Decision, History, Mail, Reason, decide};

const DAY: i64 = 86_400;
const NOW: i64 = 1_800_000_000;
const GITHUB: &str = "notifications@github.com";

fn mail(address: &str, subject: &str) -> Mail {
    Mail::new(address, "", subject, "", "")
}

fn set(addresses: &[&str], items: &[&str], blocked: &[&str]) -> WordSet {
    WordSet::new(addresses, items, blocked).unwrap()
}

fn rules(sets: Vec<WordSet>) -> Rules {
    let mut rules = Rules::default();
    rules.sets = sets;
    rules
}

/// A sender with emails opened and put away, this many days ago.
fn sender(opened: usize, put_away: usize, days: i64) -> Sender {
    let mut sender = Sender::default();
    for (outcome, count) in [(Outcome::Opened, opened), (Outcome::PutAway, put_away)] {
        for _ in 0..count {
            sender.add(outcome, NOW - days * DAY, NOW);
        }
    }
    sender
}

fn history(sender: Sender, words: Lean) -> History {
    History {
        sender,
        words,
        now: NOW,
    }
}

/// A sender with these habits, and words that say nothing.
fn known(opened: usize, put_away: usize) -> History {
    history(sender(opened, put_away, 1), Lean::Unclear)
}

fn stranger() -> History {
    known(0, 0)
}

fn shown(reason: Reason) -> Decision {
    Decision { show: true, reason }
}

fn hidden(reason: Reason) -> Decision {
    Decision {
        show: false,
        reason,
    }
}

#[test]
fn focus_only_the_failed_build_shows_of_the_three_github_emails() {
    let rules = rules(vec![set(&[GITHUB], &["run failed"], &[])]);
    let failed = mail(GITHUB, "Run failed: CI - main");
    let comment = mail(GITHUB, "someone commented on your pull request");
    let teammate = Mail::new(
        "teammate@example.com",
        "Teammate",
        "hey",
        "the run failed again, can you look?",
        "",
    );
    let history = stranger();
    assert_eq!(decide(&rules, &failed, &history), shown(Reason::Set(0)));
    assert_eq!(
        decide(&rules, &comment, &history),
        hidden(Reason::NewSender)
    );
    assert_eq!(
        decide(&rules, &teammate, &history),
        hidden(Reason::NewSender)
    );
}

#[test]
fn focus_a_separate_set_shows_run_failed_from_anyone() {
    let rules = rules(vec![
        set(&[GITHUB], &["run failed"], &[]),
        set(&[], &["run failed"], &[]),
    ]);
    let teammate = mail("teammate@example.com", "the run failed again");
    assert_eq!(
        decide(&rules, &teammate, &stranger()),
        shown(Reason::Set(1))
    );
}

#[test]
fn focus_sarahs_webinar_shows_because_her_address_is_gold() {
    let mut rules = rules(vec![set(&[], &["internship"], &["webinar"])]);
    rules.add_gold("sarah@example.com");
    let webinar = mail("Sarah@Example.com", "Internship webinar");
    // Even when her mail is always ignored.
    let mut always = sender(0, 10, 1);
    always.mark_spam();
    let ignored = history(always, Lean::Hide);
    assert_eq!(
        decide(&rules, &webinar, &ignored),
        shown(Reason::GoldAddress)
    );
}

#[test]
fn focus_spam_hides_the_sender_whatever_else_is_known() {
    let mut spammer = sender(20, 0, 1);
    spammer.add_answer(NOW);
    spammer.mark_spam();
    let offer = mail("offers@example.com", "Summer internship");
    let rules = rules(vec![set(&[], &["internship"], &[])]);
    assert_eq!(
        decide(&rules, &offer, &history(spammer, Lean::Show)),
        hidden(Reason::Spam)
    );
}

#[test]
fn focus_a_set_shows_mail_from_a_sender_that_is_always_put_away() {
    let rules = rules(vec![set(&[], &["internship"], &[])]);
    let wanted = mail("jobs@linkedin.com", "Summer internship");
    let away = history(sender(0, 9, 1), Lean::Hide);
    assert_eq!(decide(&rules, &wanted, &away), shown(Reason::Set(0)));
}

#[test]
fn focus_linkedin_job_alerts_are_hidden_after_being_passed_over() {
    let alert = mail("jobs@linkedin.com", "10 new jobs for you");
    assert_eq!(
        decide(&Rules::default(), &alert, &known(1, 10)),
        hidden(Reason::UsuallyPutAway)
    );
}

#[test]
fn focus_a_new_sender_shows_only_through_a_set() {
    let rules = rules(vec![set(&[], &["internship"], &[])]);
    let other = mail("recruiter@example.com", "A role on our team");
    let wanted = mail("recruiter@example.com", "Summer internship");
    // Words from mail that is usually opened don't let one in, and putting
    // mail away does not make somebody known.
    for put_away in [0, 1, 2] {
        let new = history(sender(0, put_away, 1), Lean::Show);
        assert_eq!(decide(&rules, &other, &new), hidden(Reason::NewSender));
        assert_eq!(decide(&rules, &wanted, &new), shown(Reason::Set(0)));
    }
    assert_eq!(
        decide(&rules, &other, &known(1, 0)),
        shown(Reason::Unclear),
        "one was opened"
    );
}

#[test]
fn focus_sams_eight_archived_emails_beat_a_reply_from_spring() {
    let sam = mail("sam@example.com", "Checking in");
    let decided = |put_away, replied_days_ago: i64| {
        let mut habits = sender(0, put_away, 10);
        habits.add_answer(NOW - replied_days_ago * DAY);
        decide(&Rules::default(), &sam, &history(habits, Lean::Hide))
    };
    assert_eq!(decided(0, 240), shown(Reason::Answered));
    assert_eq!(decided(2, 240), shown(Reason::Answered));
    assert_eq!(decided(8, 240), hidden(Reason::UsuallyPutAway));
    // A reply wins for 60 days.
    assert_eq!(decided(8, 60), shown(Reason::Answered));
    assert_eq!(decided(8, 61), hidden(Reason::UsuallyPutAway));
}

#[test]
fn focus_half_opened_of_three_or_more_shows_before_the_words() {
    let report = mail("team@example.com", "Weekly report");
    let decided = |opened, put_away| {
        let history = history(sender(opened, put_away, 1), Lean::Hide);
        decide(&Rules::default(), &report, &history)
    };
    assert_eq!(decided(2, 2), shown(Reason::UsuallyOpened));
    assert_eq!(decided(3, 0), shown(Reason::UsuallyOpened));
    assert_eq!(decided(2, 0), hidden(Reason::Words), "only two emails");
    assert_eq!(decided(1, 2), hidden(Reason::Words), "less than half");
    assert_eq!(decided(1, 3), hidden(Reason::UsuallyPutAway));
}

#[test]
fn focus_one_sets_block_does_not_stop_another_set() {
    let blocking = set(&[], &["internship"], &["webinar"]);
    let wanting = set(&[], &["webinar"], &[]);
    let webinar = mail("events@example.com", "Internship webinar");
    let ignored = known(0, 5);
    for (sets, at) in [
        (vec![blocking.clone(), wanting.clone()], 1),
        (vec![wanting, blocking], 0),
    ] {
        assert_eq!(
            decide(&rules(sets), &webinar, &ignored),
            shown(Reason::Set(at))
        );
    }
}

#[test]
fn focus_a_match_with_its_own_blocked_word_goes_to_the_habits() {
    let rules = rules(vec![set(&[], &["internship"], &["webinar"])]);
    let webinar = mail("events@example.com", "Internship webinar");
    let unclear = shown(Reason::BlockedButUnclear);
    assert_eq!(decide(&rules, &webinar, &stranger()), unclear);
    assert_eq!(decide(&rules, &webinar, &known(1, 1)), unclear);
    assert_eq!(
        decide(&rules, &webinar, &known(0, 3)),
        hidden(Reason::UsuallyPutAway)
    );
    assert_eq!(
        decide(&rules, &webinar, &known(3, 0)),
        shown(Reason::UsuallyOpened)
    );
    assert_eq!(
        decide(&rules, &webinar, &history(Sender::default(), Lean::Hide)),
        hidden(Reason::Words)
    );
}

#[test]
fn focus_a_block_does_nothing_when_its_set_does_not_match() {
    let rules = rules(vec![set(&[], &["internship"], &["webinar"])]);
    let friday = mail("friend@example.com", "Webinar on Friday");
    let mut replied = sender(0, 0, 1);
    replied.add_answer(NOW - 2 * DAY);
    assert_eq!(
        decide(&rules, &friday, &history(replied, Lean::Unclear)),
        shown(Reason::Answered)
    );
}

#[test]
fn focus_subject_words_count_only_when_the_sender_is_unclear() {
    let report = mail("team@example.com", "Weekly report");
    let decided = |opened, put_away, words| {
        let history = history(sender(opened, put_away, 1), words);
        decide(&Rules::default(), &report, &history)
    };
    assert_eq!(decided(1, 0, Lean::Show), shown(Reason::Words));
    assert_eq!(decided(1, 0, Lean::Hide), hidden(Reason::Words));
    assert_eq!(decided(1, 0, Lean::Unclear), shown(Reason::Unclear));
    assert_eq!(decided(0, 3, Lean::Show), hidden(Reason::UsuallyPutAway));
}

// ---- the view on screen ----------------------------------------------------

mod screen {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
    use ratatui::buffer::Buffer;
    use ratatui::layout::Rect;
    use terminal_gmail::focus::habits::{Did, Outcome, outcome};
    use terminal_gmail::focus::rules::SetText;
    use terminal_gmail::secrets::key_from_passphrase;
    use terminal_gmail::store::Store;
    use terminal_gmail::store::messages::{NewMessage, body_state};
    use terminal_gmail::store::threads::View;
    use terminal_gmail::sync::budget::ManualClock;
    use terminal_gmail::ui::app::{App, Input, StoreSource};
    use terminal_gmail::ui::focus::Worker;
    use terminal_gmail::ui::focus_rules::{FocusRules, Outcome as PageOutcome};
    use terminal_gmail::ui::list::{Zone, render};
    use terminal_gmail::ui::trash::TrashSource;

    const NOW: i64 = 1_800_000_000;
    const SIZE: (u16, u16) = (100, 12);

    struct Env {
        app: App,
        /// Writes, like the sync thread.
        writer: Store,
        /// The screen's own connection.
        store: Store,
        account: i64,
        _worker: Worker,
        dir: PathBuf,
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn mail(id: u64, from: &str, subject: &str) -> NewMessage {
        NewMessage {
            gm_msgid: id,
            gm_thrid: id,
            uid: Some(u32::try_from(id).unwrap()),
            labels: "\\\\Inbox".into(),
            internal_date: Some(NOW - 10_000 + i64::try_from(id).unwrap()),
            subject: subject.into(),
            from_addr: from.into(),
            body_state: body_state::COMPLETE,
            ..NewMessage::default()
        }
    }

    fn env(name: &str, mails: &[NewMessage]) -> Env {
        let dir =
            std::env::temp_dir().join(format!("tg-focus-screen-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let (path, key) = (dir.join("mail.db"), key_from_passphrase("k").unwrap());
        let writer = Store::open(&path, &key).unwrap();
        let account = writer.ensure_account("me@example.test").unwrap();
        writer.save_batch(account, mails).unwrap();
        let store = Store::open_screen(&path, &key).unwrap();
        let mut app = App::new("me@example.test", true);
        app.set_width(SIZE.0);
        let worker = Worker::start(&app.focus(), account, move || {
            Store::open_reader(&path, &key)
        });
        let mut e = Env {
            app,
            writer,
            store,
            account,
            _worker: worker,
            dir,
        };
        e.with(|app, src| {
            app.refresh(src);
            app.resize(SIZE.1, src);
        });
        e.settle();
        e
    }

    impl Env {
        fn with(&mut self, act: impl FnOnce(&mut App, &TrashSource<'_>)) {
            let base = StoreSource {
                store: &self.store,
                account_id: self.account,
            };
            let src = TrashSource::new(&base, self.app.trash()).with_focus(self.app.focus());
            act(&mut self.app, &src);
        }

        /// What the screen loop does until the focus thread rests.
        fn settle(&mut self) {
            let began = Instant::now();
            while self.app.focus().is_busy() {
                assert!(began.elapsed() < Duration::from_secs(60), "never finished");
                std::thread::sleep(Duration::from_millis(2));
                self.with(|app, src| app.tick_focus(src));
            }
            self.with(|app, src| app.tick_focus(src));
        }

        fn key(&mut self, code: KeyCode) {
            let key = Input::Key(KeyEvent::new(code, KeyModifiers::NONE));
            self.with(|app, src| {
                app.handle(key, Instant::now(), src);
            });
        }

        fn char(&mut self, c: char) {
            self.key(KeyCode::Char(c));
        }

        /// Something changed in the database.
        fn changed(&mut self) {
            self.with(|app, src| app.refresh(src));
            self.settle();
        }

        fn add_set(&mut self, words: &[&str]) {
            let set = SetText {
                words: words.iter().map(ToString::to_string).collect(),
                ..SetText::default()
            };
            self.store.focus_save_set(self.account, None, &set).unwrap();
            self.changed();
        }

        fn listed(&self) -> Vec<u64> {
            (0..self.app.total())
                .map(|i| self.app.row(i).unwrap().gm_thrid)
                .collect()
        }

        fn lines(&self) -> Vec<String> {
            let area = Rect::new(0, 0, SIZE.0, SIZE.1);
            let mut buf = Buffer::empty(area);
            render(&self.app, area, &mut buf, NOW, Zone::Local);
            (0..SIZE.1)
                .map(|y| (0..SIZE.0).map(|x| buf[(x, y)].symbol()).collect())
                .collect()
        }

        fn screen(&self) -> String {
            self.lines().join("\n")
        }

        fn status(&self) -> String {
            self.lines()[usize::from(SIZE.1) - 1].clone()
        }
    }

    fn inbox() -> Vec<NewMessage> {
        vec![
            mail(1, "Bot <bot@example.test>", "Run failed: main"),
            mail(2, "Shop <shop@example.test>", "Big sale"),
            mail(3, "Sara <sara@example.test>", "Lunch"),
            mail(4, "Bot <bot@example.test>", "Run failed: docs"),
        ]
    }

    #[test]
    fn focus_view_shows_what_matters_and_the_status_line_says_why() {
        let mut e = env("why", &inbox());
        e.store
            .focus_add_address(e.account, "sara@example.test")
            .unwrap();
        e.add_set(&["run failed"]);
        e.char('f');
        assert_eq!(e.app.view(), &View::Focus);
        assert_eq!(e.listed(), [4, 3, 1]);
        assert!(!e.screen().contains("Big sale"), "{}", e.screen());
        assert!(e.status().contains("Set: run failed"), "{}", e.status());
        e.char('j');
        assert!(
            e.status().contains("You added this address"),
            "{}",
            e.status()
        );
        // The reader shows its own things, and Esc comes back here.
        e.key(KeyCode::Enter);
        assert!(e.app.reader().is_some());
        assert!(!e.status().contains("You added"), "{}", e.status());
        e.key(KeyCode::Esc);
        assert_eq!(e.app.view(), &View::Focus);
        e.key(KeyCode::Esc);
        assert!(matches!(e.app.view(), View::Inbox(_)));
        assert!(!e.status().contains("Set:"), "{}", e.status());
    }

    #[test]
    fn focus_view_opens_from_the_sidebar_under_the_inbox() {
        let mut e = env("side", &inbox());
        e.add_set(&["sale"]);
        assert_eq!(e.app.side_entries()[1].text, "Focus");
        e.char('h');
        e.char('j');
        e.key(KeyCode::Enter);
        assert_eq!(e.app.view(), &View::Focus);
        assert_eq!(e.listed(), [2]);
        // `f` typed in the search bar is a letter.
        e.char('/');
        e.char('f');
        assert_eq!(e.app.search_bar().unwrap().text, "f");
        e.key(KeyCode::Esc);
        assert_eq!(e.app.view(), &View::Focus);
        assert_eq!(e.listed(), [2]);
    }

    #[test]
    fn focus_view_that_is_empty_says_what_to_do() {
        let mut e = env("empty", &inbox());
        e.char('f');
        assert!(e.screen().contains("No focus rules yet."), "{}", e.screen());
        e.add_set(&["nothing like this"]);
        assert!(
            e.screen().contains("Nothing in your inbox matches"),
            "{}",
            e.screen()
        );
    }

    #[test]
    fn focus_view_archived_mail_leaves_and_undo_brings_it_back() {
        let mut e = env("archive", &inbox());
        e.add_set(&["run failed"]);
        e.char('f');
        assert_eq!(e.listed(), [4, 1]);
        e.char('e');
        assert_eq!(e.listed(), [1], "at once");
        e.settle();
        assert_eq!(e.listed(), [1]);
        e.char('z');
        e.settle();
        assert_eq!(e.listed(), [4, 1]);
    }

    #[test]
    fn focus_view_keeps_the_place_when_new_mail_arrives() {
        let mut e = env("arrive", &inbox());
        e.add_set(&["run failed"]);
        e.char('f');
        e.char('j');
        assert_eq!(e.app.selected(), 1);
        let new = [
            mail(5, "Bot <bot@example.test>", "Run failed: again"),
            mail(6, "Shop <shop@example.test>", "Bigger sale"),
        ];
        e.writer.save_batch(e.account, &new).unwrap();
        e.changed();
        assert_eq!(e.listed(), [5, 4, 1]);
        assert_eq!(e.app.selected(), 2, "still on the same conversation");
    }

    #[test]
    fn focus_view_follows_the_rules_page() {
        let mut e = env("page", &inbox());
        e.char('f');
        let mut page = FocusRules::open(&e.store, e.account).unwrap();
        let mut press = |e: &mut Env, code| {
            let key = KeyEvent::new(code, KeyModifiers::NONE);
            if page.handle_key(key, &e.store, e.account) == PageOutcome::Changed {
                e.changed();
            }
        };
        press(&mut e, KeyCode::Char('s'));
        for c in "run failed".chars() {
            press(&mut e, KeyCode::Char(c));
        }
        press(&mut e, KeyCode::Enter);
        assert_eq!(e.listed(), [4, 1]);
        press(&mut e, KeyCode::Enter);
        for c in ", docs".chars() {
            press(&mut e, KeyCode::Char(c));
        }
        press(&mut e, KeyCode::Enter);
        assert_eq!(e.listed(), [4]);
        assert!(
            e.status().contains("Set: run failed + docs"),
            "{}",
            e.status()
        );
        press(&mut e, KeyCode::Char('d'));
        press(&mut e, KeyCode::Char('d'));
        assert!(e.screen().contains("No focus rules yet."), "{}", e.screen());
    }

    #[test]
    fn focus_reason_with_odd_characters_stays_one_clean_line() {
        let mut e = env("odd", &inbox());
        e.add_set(&["run\u{1b}[31m failed\u{202e}"]);
        e.add_set(&["\u{1b} sale \u{202e}"]);
        e.char('f');
        assert_eq!(e.listed(), [2]);
        assert!(e.status().contains("Set:"), "{}", e.status());
        assert!(!e.status().contains(['\u{1b}', '\u{202e}']));
    }

    /// The screen with a clock that only moves when told to.
    struct Days {
        e: Env,
        clock: Arc<ManualClock>,
        at: Instant,
    }

    const HOUR: u64 = 3_600;
    const DAY: u64 = 24 * HOUR;

    impl Days {
        fn new(name: &str, mails: &[NewMessage]) -> Self {
            let mut e = env(name, mails);
            let clock = Arc::new(ManualClock::new(NOW));
            e.app.set_clock(clock.clone());
            let mut days = Self {
                e,
                clock,
                at: Instant::now(),
            };
            days.tick(true);
            days
        }

        fn tick(&mut self, listed: bool) {
            let (at, drawn) = (self.at, listed.then_some(SIZE.1));
            self.e.with(|app, src| app.tick_habits(at, drawn, src));
        }

        fn pass_time(&mut self, secs: u64) {
            self.at += Duration::from_secs(secs);
            self.clock.advance(i64::try_from(secs).unwrap());
            self.tick(true);
        }

        fn key(&mut self, code: KeyCode) {
            let (at, key) = (self.at, KeyEvent::new(code, KeyModifiers::NONE));
            self.e.with(|app, src| {
                app.handle(Input::Key(key), at, src);
            });
            self.tick(true);
        }

        fn char(&mut self, c: char) {
            self.key(KeyCode::Char(c));
        }

        /// A key, a few seconds on the list, and time to save.
        fn look(&mut self) {
            self.key(KeyCode::Down);
            self.pass_time(3);
            self.pass_time(10);
        }

        fn wrote(&self, id: u64, did: Did) -> bool {
            let all = self.e.store.focus_records(self.e.account).unwrap();
            all.get(&id)
                .is_some_and(|records| records.iter().any(|r| r.did == did))
        }

        /// What the focus view has now.
        fn focus(&mut self) -> Vec<u64> {
            self.e.changed();
            if self.e.app.view() != &View::Focus {
                self.char('f');
                self.e.settle();
            }
            let listed = self.e.listed();
            self.key(KeyCode::Esc);
            listed
        }

        /// How often each kind was written down for an email.
        fn did(&self, id: u64) -> (usize, usize, usize) {
            let all = self.e.store.focus_records(self.e.account).unwrap();
            let count = |did| {
                all.get(&id)
                    .map_or(0, |r| r.iter().filter(|r| r.did == did).count())
            };
            (count(Did::Opened), count(Did::PutAway), count(Did::Passed))
        }

        fn ignored(&self, id: u64) -> bool {
            let all = self.e.store.focus_records(self.e.account).unwrap();
            let done = all.get(&id).and_then(|records| outcome(records, None));
            done.is_some_and(|(outcome, _)| outcome == Outcome::PutAway)
        }
    }

    #[test]
    fn focus_habits_three_days_of_passing_over_count() {
        let mut d = Days::new("three-days", &inbox());
        for day in 1..=3 {
            assert!(!d.ignored(2), "before day {day}");
            d.look();
            assert_eq!(d.did(2), (0, 0, day));
            d.pass_time(DAY - 13);
        }
        assert!(d.ignored(2));
    }

    #[test]
    fn focus_habits_three_looks_in_one_day_count_once() {
        let mut d = Days::new("one-day", &inbox());
        for _ in 0..3 {
            d.look();
            d.pass_time(120);
        }
        assert_eq!(d.did(2), (0, 0, 1));
        assert!(!d.ignored(2));
    }

    #[test]
    fn focus_habits_a_week_away_counts_nothing() {
        let mut d = Days::new("week", &inbox());
        d.look();
        // The screen stays open and wakes up by itself.
        for _ in 0..7 * 24 {
            d.pass_time(HOUR);
        }
        assert_eq!(d.did(2), (0, 0, 1));
        d.look();
        assert_eq!(d.did(2), (0, 0, 2));
        assert!(!d.ignored(2));
    }

    #[test]
    fn focus_habits_only_unread_inbox_mail_on_screen_is_passed_over() {
        let mut mails: Vec<_> = (1..=30)
            .map(|id| mail(id, "Bot <bot@example.test>", "Run"))
            .collect();
        mails[28].flags = 1;
        // Same conversation as the newest: one archived, one in the inbox.
        mails[0].gm_thrid = 30;
        mails[0].labels = String::new();
        mails[1].gm_thrid = 30;
        let mut d = Days::new("which", &mails);
        d.look();
        assert_eq!(d.did(30), (0, 0, 1));
        assert_eq!(d.did(29), (0, 0, 0), "read");
        assert_eq!(d.did(28), (0, 0, 1));
        assert_eq!(d.did(1), (0, 0, 0), "not in the inbox");
        assert_eq!(d.did(2), (0, 0, 1));
        assert_eq!(d.did(3), (0, 0, 0), "not scrolled to");
    }

    #[test]
    fn focus_habits_a_covered_list_is_not_looked_at() {
        let mut d = Days::new("covered", &inbox());
        d.char('?');
        d.pass_time(30);
        assert_eq!(d.did(2), (0, 0, 0), "under the help");
        // Another page, such as the settings.
        d.key(KeyCode::Esc);
        d.tick(false);
        d.at += Duration::from_secs(30);
        d.tick(false);
        assert_eq!(d.did(2), (0, 0, 0));
        // Leaving the list saves at once.
        d.tick(true);
        d.key(KeyCode::Down);
        d.pass_time(3);
        assert_eq!(d.did(2), (0, 0, 0), "not yet");
        d.tick(false);
        assert_eq!(d.did(2), (0, 0, 1));
    }

    #[test]
    fn focus_habits_passes_are_saved_when_quitting() {
        let mut d = Days::new("quit", &inbox());
        d.key(KeyCode::Down);
        d.pass_time(3);
        assert_eq!(d.did(2), (0, 0, 0));
        d.char('q');
        assert_eq!(d.did(2), (0, 0, 1));
    }

    #[test]
    fn focus_habits_opening_counts_and_undo_takes_it_back() {
        let mut mails = inbox();
        mails[0].gm_thrid = 4;
        mails[0].flags = 1;
        let mut d = Days::new("open", &mails);
        d.key(KeyCode::Enter);
        assert_eq!(d.did(4), (1, 0, 0));
        assert_eq!(d.did(1), (0, 0, 0), "it was read before");
        d.pass_time(30);
        assert_eq!(d.did(2), (0, 0, 0), "the list is not on screen");
        d.char('j');
        assert_eq!(d.did(3), (1, 0, 0));
        d.char('z');
        assert_eq!(d.did(3), (0, 0, 0));
        assert_eq!(d.did(4), (1, 0, 0), "too late to undo");
        // Marking read without opening is not opening.
        d.key(KeyCode::Esc);
        d.char('I');
        assert_eq!(d.did(3), (0, 0, 0));
    }

    #[test]
    fn focus_habits_archive_and_delete_count_and_undo_takes_them_back() {
        let mut d = Days::new("away", &inbox());
        d.char('e');
        assert_eq!(d.did(4), (0, 1, 0));
        d.char('z');
        assert_eq!(d.did(4), (0, 0, 0));
        d.char('#');
        assert_eq!(d.did(4), (0, 1, 0));
        d.pass_time(6);
        d.char('!');
        assert!(d.wrote(3, Did::Spam));
        assert_eq!(d.did(3), (0, 0, 0), "not an archive");
        d.char('z');
        assert!(!d.wrote(3, Did::Spam));
        assert_eq!(d.did(4), (0, 1, 0), "too late to undo");
        d.char('s');
        assert_eq!(d.did(3), (0, 0, 0), "a star is read from the mail");
    }

    #[test]
    fn focus_habits_undo_keeps_what_was_done_before() {
        let mut d = Days::new("before", &inbox());
        d.key(KeyCode::Enter);
        d.key(KeyCode::Esc);
        d.pass_time(20);
        d.char('e');
        assert_eq!(d.did(4), (1, 1, 0));
        d.char('z');
        assert_eq!(d.did(4), (1, 0, 0));
    }

    #[test]
    fn focus_habits_cancelling_a_stuck_archive_takes_it_back() {
        let mut d = Days::new("stuck", &inbox());
        d.e.app.set_can_send(false);
        d.char('e');
        assert_eq!(d.did(4), (0, 1, 0));
        d.pass_time(60);
        // It could not be sent, so it is still in the list, marked.
        assert_eq!(d.e.app.selected(), 0);
        d.char('z');
        assert_eq!(d.did(4), (0, 0, 0));
    }

    // ---- the habits, on screen ----------------------------------------------

    const SHOP: &str = "Shop <shop@example.test>";
    const SEEN: i64 = 1;
    const STARRED: i64 = 4;

    /// A new sender's emails have words of their own, so words say nothing.
    fn shop(count: u64) -> Vec<NewMessage> {
        (1..=count)
            .map(|id| mail(id, SHOP, &format!("word{id}")))
            .collect()
    }

    fn read(mut mail: NewMessage) -> NewMessage {
        mail.flags |= SEEN;
        mail
    }

    #[test]
    fn focus_a_new_senders_second_email_stays_hidden_until_one_is_opened() {
        let mut d = Days::new("new-sender", &shop(1));
        assert_eq!(d.focus(), []);
        d.e.writer
            .save_batch(d.e.account, &[mail(2, SHOP, "word2")])
            .unwrap();
        assert_eq!(d.focus(), [], "how many they send does not matter");
        // Archiving unopened is not getting to know somebody.
        d.char('e');
        assert!(d.wrote(2, Did::PutAway));
        assert_eq!(d.focus(), []);
        d.char('z');
        d.key(KeyCode::Enter);
        d.key(KeyCode::Esc);
        assert_eq!(d.focus(), [2, 1]);
    }

    #[test]
    fn focus_the_mark_read_key_is_nothing_and_a_phone_read_is_an_open() {
        let mut d = Days::new("mark-read", &shop(2));
        d.char('I');
        assert!(d.wrote(2, Did::MarkedRead) && !d.wrote(2, Did::Opened));
        assert_eq!(d.focus(), [], "still a new sender");
        // Sync brings the same read mark back from Gmail.
        d.e.writer
            .save_batch(d.e.account, &[read(mail(2, SHOP, "word2"))])
            .unwrap();
        assert_eq!(d.focus(), []);
        // The other one is read on the phone.
        d.e.writer
            .save_batch(d.e.account, &[read(mail(1, SHOP, "word1"))])
            .unwrap();
        assert_eq!(d.focus(), [2, 1]);
    }

    #[test]
    fn focus_opening_after_the_mark_read_key_counts() {
        let mut d = Days::new("mark-open", &shop(2));
        d.char('I');
        d.pass_time(20);
        assert_eq!(d.focus(), []);
        d.key(KeyCode::Enter);
        d.key(KeyCode::Esc);
        assert_eq!(d.did(2), (1, 0, 0));
        assert_eq!(d.focus(), [2, 1]);
    }

    #[test]
    fn focus_undo_and_mark_unread_take_the_mark_read_key_back() {
        let mut d = Days::new("mark-undo", &shop(2));
        d.char('I');
        d.char('z');
        assert!(!d.wrote(2, Did::MarkedRead));
        d.char('I');
        d.pass_time(20);
        d.char('U');
        assert!(d.wrote(2, Did::MarkedUnread));
        d.char('z');
        assert!(!d.wrote(2, Did::MarkedUnread) && d.wrote(2, Did::MarkedRead));
        assert_eq!(d.focus(), [], "read by the key, as before");
        d.pass_time(20);
        d.char('U');
        assert_eq!(d.focus(), []);
    }

    #[test]
    fn focus_one_spam_report_hides_the_sender_and_undo_brings_them_back() {
        let mails: Vec<_> = shop(5).into_iter().map(read).collect();
        let mut d = Days::new("spam", &mails);
        assert_eq!(d.focus(), [5, 4, 3, 2, 1]);
        d.char('!');
        assert_eq!(d.focus(), []);
        d.char('z');
        assert_eq!(d.focus(), [5, 4, 3, 2, 1]);
    }

    #[test]
    fn focus_three_ignored_emails_hide_a_sender() {
        // One of theirs was read before, so they are not new.
        let mut mails = shop(4);
        mails[0].flags = SEEN;
        let mut d = Days::new("ignored", &mails);
        for day in 1..=3 {
            assert_eq!(d.focus(), [4, 3, 2, 1], "before day {day}");
            d.look();
            d.pass_time(DAY - 13);
        }
        assert_eq!(d.focus(), []);
    }

    #[test]
    fn focus_old_replies_stars_and_read_mail_count_from_the_start() {
        let in_thread = |id, thread, from: &str, inbox: bool| {
            let mut m = mail(id, from, &format!("word{id}"));
            m.gm_thrid = thread;
            m.message_id_header = format!("<{id}@example.test>");
            if !inbox {
                m.labels = "Work".into();
            }
            m
        };
        let me = "Me <ME@example.test>";
        let mut answer = in_thread(4, 30, "cold@example.test", true);
        answer.in_reply_to = "<3@example.test>".into();
        let mut starred = in_thread(6, 60, "star@example.test", false);
        starred.flags = STARRED;
        let mut draft = in_thread(11, 90, me, false);
        draft.labels = "\\\\Draft".into();
        let mails = [
            // Replied to, and a new email from them.
            in_thread(1, 10, "ann@example.test", false),
            in_thread(2, 10, me, false),
            in_thread(20, 20, "Ann <Ann@Example.test>", true),
            // The owner wrote first. A third person writes there too.
            in_thread(3, 30, me, false),
            answer,
            in_thread(5, 30, "other@example.test", false),
            in_thread(21, 21, "other@example.test", true),
            // Starred, then archived.
            starred,
            in_thread(22, 22, "star@example.test", true),
            // Read long ago.
            read(in_thread(7, 70, "read@example.test", false)),
            in_thread(23, 23, "read@example.test", true),
            // Only a draft was written to them.
            in_thread(10, 90, "drafted@example.test", true),
            draft,
        ];
        let mut d = Days::new("old", &mails);
        assert_eq!(d.focus(), [23, 22, 20, 30]);
    }

    #[test]
    fn focus_words_of_the_subject_decide_for_a_sender_known_a_little() {
        let mut mails = Vec::new();
        // Three senders whose sales were archived, three whose reports were
        // opened. "Weekly" is in all of it.
        for id in 1..=6 {
            let topic = if id <= 3 { "sale" } else { "report" };
            let from = format!("s{id}@example.test");
            let mut m = mail(id, &from, &format!("Your weekly {topic}"));
            m.labels = "Work".into();
            if id > 3 {
                m.flags = SEEN;
            }
            mails.push(m);
        }
        let mut known = read(mail(10, "team@example.test", "hello"));
        known.labels = "Work".into();
        mails.push(known);
        mails.push(mail(11, "team@example.test", "Weekly sale"));
        mails.push(mail(12, "team@example.test", "Weekly report"));
        let mut d = Days::new("words", &mails);
        d.e.store
            .focus_record(d.e.account, Did::PutAway, &[1, 2, 3], 1, NOW)
            .unwrap();
        assert_eq!(d.focus(), [12]);
        d.char('f');
        d.e.settle();
        let status = d.e.status();
        assert!(
            status.contains("You usually open mail like this"),
            "{status}"
        );
    }
}
