//! The focus view decision, on the examples it was designed from. All made up.

use terminal_gmail::focus::habits::{Action, Tally};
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

/// One email per entry: what was done, and how many days ago.
fn tally(emails: &[(Action, i64)]) -> Tally {
    let mut tally = Tally::default();
    for &(action, days) in emails {
        tally.add_email(&[(action, NOW - days * DAY)], NOW);
    }
    tally
}

/// A sender with earlier mail and these habits.
fn known(emails: &[(Action, i64)]) -> History {
    History {
        sender: tally(emails),
        ..History::default()
    }
}

fn stranger() -> History {
    History {
        first_time: true,
        ..History::default()
    }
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
    let history = known(&[]);
    assert_eq!(decide(&rules, &failed, &history), shown(Reason::Set(0)));
    assert_eq!(
        decide(&rules, &comment, &history),
        hidden(Reason::NothingMatches)
    );
    assert_eq!(
        decide(&rules, &teammate, &history),
        hidden(Reason::NothingMatches)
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
    let ignored = known(&[(Action::Ignored, 1); 10]);
    assert_eq!(
        decide(&rules, &webinar, &ignored),
        shown(Reason::GoldAddress)
    );
}

#[test]
fn focus_linkedin_job_alerts_are_hidden_after_being_passed_over() {
    let mut habits = vec![(Action::PutAway, 5); 3];
    habits.extend([(Action::Ignored, 3); 7]);
    let alert = mail("jobs@linkedin.com", "10 new jobs for you");
    assert_eq!(
        decide(&Rules::default(), &alert, &known(&habits)),
        hidden(Reason::SenderHabit)
    );
}

#[test]
fn focus_a_stranger_shows_only_through_a_set() {
    let rules = rules(vec![set(&[], &["internship"], &[])]);
    // Words from mail that is usually read don't let a stranger in.
    let history = History {
        subject: tally(&[(Action::Opened, 1); 10]),
        ..stranger()
    };
    let other = mail("recruiter@example.com", "A role on our team");
    assert_eq!(
        decide(&rules, &other, &history),
        hidden(Reason::FirstTimeSender)
    );
    let wanted = mail("recruiter@example.com", "Summer internship");
    assert_eq!(decide(&rules, &wanted, &history), shown(Reason::Set(0)));
}

#[test]
fn focus_sams_eight_archived_emails_beat_a_reply_from_spring() {
    let mut habits = vec![(Action::Replied, 240)];
    let sam = mail("sam@example.com", "Checking in");
    let rules = Rules::default();
    assert_eq!(
        decide(&rules, &sam, &known(&habits)),
        shown(Reason::SenderHabit)
    );
    habits.extend([(Action::PutAway, 10); 8]);
    assert_eq!(
        decide(&rules, &sam, &known(&habits)),
        hidden(Reason::SenderHabit)
    );
}

#[test]
fn focus_one_sets_block_does_not_stop_another_set() {
    let blocking = set(&[], &["internship"], &["webinar"]);
    let wanting = set(&[], &["webinar"], &[]);
    let webinar = mail("events@example.com", "Internship webinar");
    let ignored = known(&[(Action::Ignored, 1); 5]);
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
    assert_eq!(decide(&rules, &webinar, &known(&[])), unclear);
    assert_eq!(
        decide(&rules, &webinar, &known(&[(Action::Ignored, 1); 3])),
        hidden(Reason::SenderHabit)
    );
    assert_eq!(
        decide(&rules, &webinar, &known(&[(Action::Opened, 1); 3])),
        shown(Reason::SenderHabit)
    );
}

#[test]
fn focus_a_block_does_nothing_when_its_set_does_not_match() {
    let rules = rules(vec![set(&[], &["internship"], &["webinar"])]);
    let friday = mail("friend@example.com", "Webinar on Friday");
    let replied = known(&[(Action::Replied, 2); 4]);
    assert_eq!(
        decide(&rules, &friday, &replied),
        shown(Reason::SenderHabit)
    );
}

#[test]
fn focus_subject_words_count_only_when_the_sender_is_unclear() {
    let report = mail("team@example.com", "Weekly report");
    let mut history = known(&[(Action::Opened, 1)]);
    history.subject = tally(&[(Action::Opened, 1); 3]);
    let rules = Rules::default();
    assert_eq!(
        decide(&rules, &report, &history),
        shown(Reason::SubjectHabit)
    );
    history.sender = tally(&[(Action::PutAway, 1); 3]);
    assert_eq!(
        decide(&rules, &report, &history),
        hidden(Reason::SenderHabit)
    );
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
    use terminal_gmail::focus::habits::{Action, Did, actions};
    use terminal_gmail::focus::rules::SetText;
    use terminal_gmail::secrets::key_from_passphrase;
    use terminal_gmail::store::Store;
    use terminal_gmail::store::messages::{NewMessage, body_state};
    use terminal_gmail::store::threads::View;
    use terminal_gmail::sync::budget::ManualClock;
    use terminal_gmail::ui::app::{App, Input, StoreSource};
    use terminal_gmail::ui::focus::Worker;
    use terminal_gmail::ui::focus_rules::{FocusRules, Outcome};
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
            if page.handle_key(key, &e.store, e.account) == Outcome::Changed {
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
            all.get(&id).is_some_and(|records| {
                actions(records)
                    .iter()
                    .any(|(action, _)| *action == Action::Ignored)
            })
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
        assert_eq!(d.did(3), (0, 1, 0));
        d.char('z');
        assert_eq!(d.did(3), (0, 0, 0));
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
}
