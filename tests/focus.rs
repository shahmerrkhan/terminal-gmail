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
