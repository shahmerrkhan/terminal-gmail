//! Step 7b-0: the Takeout check. Names contain `takeout` so that
//! `cargo test takeout` runs them all.
//!
//! Every mbox and every mail here is made up. No real mailbox, no real file
//! from Takeout, no real address. The IMAP side is the Gmail-like fake.

mod fake_imap;

use std::io::Cursor;

use fake_imap::{GmailOptions, start_gmail};
use terminal_gmail::imap::connect::login;
use terminal_gmail::import::clean::{self, Discarded};
use terminal_gmail::import::imap_side::fetch_imap_mails;
use terminal_gmail::import::matcher::{ImapMail, Report, ThreadVerdict, check};
use terminal_gmail::import::mbox::{MAX_HEADER_BYTES, MAX_LINE, MboxMessage, MboxReader};
use terminal_gmail::secrets::AppPassword;

// ---------------------------------------------------------------------
// Made-up data
// ---------------------------------------------------------------------

/// One made-up Takeout message. Lines end in CRLF, like a real export.
struct Takeout {
    separator: u64,
    thread: Option<u64>,
    labels: &'static str,
    message_id: Option<&'static str>,
    date: &'static str,
    from: &'static str,
    subject: &'static str,
    body: String,
}

impl Takeout {
    fn new(separator: u64, message_id: &'static str, thread: u64) -> Self {
        Self {
            separator,
            thread: Some(thread),
            labels: "Inbox,Unread",
            message_id: Some(message_id),
            date: "Sun, 01 Nov 2026 10:00:00 +0000",
            from: "Sender <sender@example.test>",
            subject: "Hello",
            body: "Body.\r\n".to_string(),
        }
    }

    fn render(&self) -> String {
        let mut text = format!(
            "From {}@xxx Sun Nov 01 10:00:00 +0000 2026\r\n",
            self.separator
        );
        if let Some(thread) = self.thread {
            text.push_str(&format!("X-GM-THRID: {thread}\r\n"));
        }
        text.push_str(&format!("X-Gmail-Labels: {}\r\n", self.labels));
        if let Some(id) = self.message_id {
            text.push_str(&format!("Message-ID: <{id}>\r\n"));
        }
        text.push_str(&format!(
            "Date: {}\r\nFrom: {}\r\nSubject: {}\r\nContent-Type: text/plain\r\n\r\n{}\r\n",
            self.date, self.from, self.subject, self.body
        ));
        text
    }
}

fn mbox(messages: &[Takeout]) -> Cursor<Vec<u8>> {
    Cursor::new(
        messages
            .iter()
            .map(Takeout::render)
            .collect::<String>()
            .into_bytes(),
    )
}

/// A made-up IMAP mail, cleaned by the same code as the real IMAP side.
fn imap_mail(msg_id: u64, message_id: &str, thread: u64) -> ImapMail {
    imap_mail_with(
        msg_id,
        message_id,
        thread,
        "Sun, 01 Nov 2026 10:00:00 +0000",
        "Sender <sender@example.test>",
        "Hello",
    )
}

fn imap_mail_with(
    msg_id: u64,
    message_id: &str,
    thread: u64,
    date: &str,
    from: &str,
    subject: &str,
) -> ImapMail {
    let header = format!(
        "Subject: {subject}\r\nFrom: {from}\r\nDate: {date}\r\nMessage-ID: <{message_id}>\r\n\r\n"
    );
    let mut key = clean::parse_headers(header.as_bytes()).unwrap().key;
    key.thread_id = Some(thread);
    ImapMail {
        msg_id,
        key,
        ..ImapMail::default()
    }
}

fn messages(raw: &str) -> Vec<MboxMessage> {
    MboxReader::new(Cursor::new(raw.as_bytes().to_vec()))
        .collect::<Result<_, _>>()
        .unwrap()
}

// ---------------------------------------------------------------------
// The splitter
// ---------------------------------------------------------------------

#[test]
fn takeout_splitter_cuts_messages_at_separator_lines() {
    let got = messages(&format!(
        "{}{}",
        Takeout::new(11, "a@x.test", 1).render(),
        Takeout::new(22, "b@x.test", 2).render()
    ));
    assert_eq!(got.len(), 2);
    assert_eq!(got[0].separator_number, Some(11));
    assert_eq!(got[1].separator_number, Some(22));
    let header = String::from_utf8(got[0].header.clone()).unwrap();
    assert!(header.starts_with("X-GM-THRID: 1\r\n"), "{header}");
    assert!(
        !header.contains("From 11@xxx"),
        "the separator is not a header"
    );
    assert!(got[0].body_bytes > 0 && !got[0].stray_data && !got[0].header_too_big);
}

#[test]
fn takeout_splitter_does_not_split_on_from_lines_in_a_body() {
    let mut mail = Takeout::new(1, "a@x.test", 1);
    // "From " with no weekday and month, an escaped line, and a weekday line
    // that has no month: none of them is a separator.
    mail.body =
        "From my desk I saw it\r\n>From Mon Jan 01 escaped\r\nFrom x Mon nothing\r\n".into();
    let got = messages(&mail.render());
    assert_eq!(got.len(), 1);
}

#[test]
fn takeout_splitter_handles_a_missing_final_newline_and_lf_only() {
    let raw = "From 5@xxx Sun Nov 01 10:00:00 +0000 2026\nMessage-ID: <a@x.test>\n\nbody";
    let got = messages(raw);
    assert_eq!(got.len(), 1);
    assert_eq!(got[0].header, b"Message-ID: <a@x.test>\n");
    assert_eq!(got[0].body_bytes, 4);
}

#[test]
fn takeout_splitter_reads_a_huge_line_without_keeping_it() {
    let mut mail = Takeout::new(1, "a@x.test", 1);
    mail.body = "x".repeat(MAX_LINE * 5 + 17);
    let text = format!(
        "{}{}",
        mail.render(),
        Takeout::new(2, "b@x.test", 2).render()
    );
    let got = messages(&text);
    assert_eq!(got.len(), 2);
    assert!(got[0].body_bytes as usize >= MAX_LINE * 5 + 17);
    assert!(got[0].header.len() < 1024, "only the header block is kept");
}

#[test]
fn takeout_splitter_caps_a_giant_header_block() {
    let mut raw = String::from("From 1@xxx Sun Nov 01 10:00:00 +0000 2026\r\n");
    let line = format!("X-Junk: {}\r\n", "y".repeat(1000));
    for _ in 0..(MAX_HEADER_BYTES / line.len() + 10) {
        raw.push_str(&line);
    }
    raw.push_str("\r\nbody\r\n");
    let got = messages(&raw);
    assert_eq!(got.len(), 1);
    assert!(got[0].header_too_big);
    assert!(got[0].header.len() <= MAX_HEADER_BYTES);
}

#[test]
fn takeout_splitter_empty_file_and_non_mbox_file() {
    assert!(messages("").is_empty());
    assert!(messages("\r\n\r\n").is_empty());
    // Text with no separator line is one stray piece, not a message.
    let got = messages("hello\r\nthis is not an mbox\r\n");
    assert_eq!(got.len(), 1);
    assert!(got[0].stray_data);
}

#[test]
fn takeout_splitter_reports_stray_data_before_the_first_message() {
    let got = messages(&format!(
        "junk\r\n{}",
        Takeout::new(1, "a@x.test", 1).render()
    ));
    assert_eq!(got.len(), 2);
    assert!(got[0].stray_data);
    assert_eq!(got[1].separator_number, Some(1));
}

// ---------------------------------------------------------------------
// Clean-up
// ---------------------------------------------------------------------

#[test]
fn takeout_cleaning_makes_the_same_mail_equal_in_different_clothes() {
    let plain = imap_mail_with(
        1,
        "id@x.test",
        9,
        "Sun, 01 Nov 2026 10:00:00 +0000",
        "alice@example.test",
        "Caf\u{e9} plans",
    );
    // Other time zone (same instant), name and capitals around the address,
    // an encoded and folded subject, extra spaces and a control character.
    let other = imap_mail_with(
        1,
        "id@x.test",
        9,
        "Sun, 01 Nov 2026 15:30:00 +0530",
        "\"Alice, A.\" <Alice@Example.TEST>",
        "=?UTF-8?Q?Caf=C3=A9?=\r\n  plans\u{1b}",
    );
    assert_eq!(plain.key, other.key);
}

#[test]
fn takeout_cleaning_keeps_different_mail_different() {
    let a = imap_mail_with(
        1,
        "id@x.test",
        9,
        "Sun, 01 Nov 2026 10:00:00 +0000",
        "a@x.test",
        "S",
    );
    let b = imap_mail_with(
        1,
        "id@x.test",
        9,
        "Sun, 01 Nov 2026 10:00:01 +0000",
        "a@x.test",
        "S",
    );
    assert_ne!(a.key.date, b.key.date);
    let c = imap_mail_with(
        1,
        "id@x.test",
        9,
        "Sun, 01 Nov 2026 10:00:00 +0000",
        "a@x.test",
        "s",
    );
    assert_ne!(
        a.key.subject, c.key.subject,
        "the subject is not case-folded"
    );
}

#[test]
fn takeout_cleaning_reads_thread_id_and_labels_from_the_header() {
    let raw = b"X-GM-THRID: 1234567890123456789\r\nX-Gmail-Labels: Inbox,\"Category updates\",Spam\r\nMessage-ID: <a@x.test>\r\n\r\n";
    let parsed = clean::parse_headers(raw).unwrap();
    assert_eq!(parsed.key.thread_id, Some(1234567890123456789));
    assert_eq!(parsed.labels, ["Inbox", "Category updates", "Spam"]);
    assert_eq!(clean::discarded(&parsed.labels), Some(Discarded::Spam));
    // Not digits: no thread ID.
    let bad = clean::parse_headers(b"X-GM-THRID: 12x\r\nMessage-ID: <a@x.test>\r\n\r\n").unwrap();
    assert_eq!(bad.key.thread_id, None);
}

// ---------------------------------------------------------------------
// The matcher
// ---------------------------------------------------------------------

/// Every kind of mail in one made-up mbox, with the IMAP side that goes with
/// it. The thread ID of `thread@x.test` is wrong on purpose.
fn scenario() -> (Vec<Takeout>, Vec<ImapMail>) {
    let mut takeout = Vec::new();
    let mut imap = Vec::new();

    // 1. Same mail, written differently on the two sides: matched.
    let mut m = Takeout::new(101, "same@x.test", 7001);
    m.date = "Sun, 01 Nov 2026 15:30:00 +0530";
    m.from = "\"Sender\" <SENDER@example.test>";
    m.subject = "=?UTF-8?B?SGVsbG8=?=";
    takeout.push(m);
    imap.push(imap_mail(101, "same@x.test", 7001));

    // 2. One field wrong on each of four mails.
    takeout.push(Takeout::new(102, "thread@x.test", 7999));
    imap.push(imap_mail(102, "thread@x.test", 7002));

    let mut m = Takeout::new(103, "date@x.test", 7003);
    m.date = "Sun, 01 Nov 2026 10:00:01 +0000";
    takeout.push(m);
    imap.push(imap_mail(103, "date@x.test", 7003));

    let mut m = Takeout::new(104, "sender@x.test", 7004);
    m.from = "Other <other@example.test>";
    takeout.push(m);
    imap.push(imap_mail(104, "sender@x.test", 7004));

    let mut m = Takeout::new(105, "subject@x.test", 7005);
    m.subject = "Hello!";
    takeout.push(m);
    imap.push(imap_mail(105, "subject@x.test", 7005));

    // 3. Not on IMAP at all.
    takeout.push(Takeout::new(106, "only-takeout@x.test", 7006));

    // 4. Spam and trash, also known over IMAP: still never matched.
    let mut m = Takeout::new(107, "spam@x.test", 7007);
    m.labels = "Spam,Unread";
    takeout.push(m);
    imap.push(imap_mail(107, "spam@x.test", 7007));
    let mut m = Takeout::new(108, "trash@x.test", 7008);
    m.labels = "Trash";
    takeout.push(m);
    imap.push(imap_mail(108, "trash@x.test", 7008));

    // 5. No Message-ID.
    let mut m = Takeout::new(109, "unused", 7009);
    m.message_id = None;
    takeout.push(m);

    // 6. Two IMAP mails share a Message-ID.
    takeout.push(Takeout::new(110, "dup-imap@x.test", 7010));
    imap.push(imap_mail(110, "dup-imap@x.test", 7010));
    imap.push(imap_mail(1110, "dup-imap@x.test", 7010));

    // 7. Two Takeout mails claim one IMAP mail.
    takeout.push(Takeout::new(111, "dup-takeout@x.test", 7011));
    takeout.push(Takeout::new(112, "dup-takeout@x.test", 7011));
    imap.push(imap_mail(111, "dup-takeout@x.test", 7011));

    // 8. Body that looks like separators and a very long line: still matched.
    let mut m = Takeout::new(113, "tricky@x.test", 7013);
    m.body = format!(
        "From here I go\r\n>From Mon Jan 1\r\n{}\r\n",
        "z".repeat(MAX_LINE * 2)
    );
    takeout.push(m);
    imap.push(imap_mail(113, "tricky@x.test", 7013));

    (takeout, imap)
}

/// The scenario plus one damaged message in the middle.
fn scenario_mbox() -> (Cursor<Vec<u8>>, Vec<ImapMail>) {
    let (takeout, imap) = scenario();
    let mut text = String::new();
    for (i, m) in takeout.iter().enumerate() {
        if i == 6 {
            // Looks like a message, has no header at all.
            text.push_str("From 999@xxx Sun Nov 01 10:00:00 +0000 2026\r\n\r\njust a body\r\n");
        }
        text.push_str(&m.render());
    }
    (Cursor::new(text.into_bytes()), imap)
}

#[test]
fn takeout_every_kind_of_mail_is_counted_once() {
    let (reader, imap) = scenario_mbox();
    let r = check(reader, imap, 0).unwrap();
    // 13 made-up mails plus 1 damaged one.
    assert_eq!(r.total, 14);
    assert_eq!(r.matched, 2, "same@ and tricky@: {r:?}");
    assert_eq!((r.skipped_spam, r.skipped_trash), (1, 1));
    assert_eq!(
        r.unreadable, 2,
        "the damaged one and the one with no Message-ID"
    );
    assert_eq!(r.not_found, 1);
    assert_eq!(r.ambiguous, 3, "one IMAP-side duplicate, two Takeout-side");
    assert_eq!(r.differs, 4);
    assert_eq!(
        (
            r.differ_thread,
            r.differ_date,
            r.differ_sender,
            r.differ_subject
        ),
        (1, 1, 1, 1)
    );
    assert_eq!(r.would_download(), 10);
    assert_eq!(
        r.matched + r.skipped() + r.would_download(),
        r.total,
        "every message is counted exactly once"
    );
    // Both matched mails have the separator number of their IMAP message ID.
    assert_eq!(r.separator_is_msg_id, 2);
}

#[test]
fn takeout_a_wrong_thread_id_fails_the_check_and_stops_the_report() {
    let (reader, imap) = scenario_mbox();
    let r = check(reader, imap, 0).unwrap();
    // 8 mails found once over IMAP; the thread ID differs on 1.
    assert_eq!((r.thread_same, r.thread_checked), (7, 8));
    assert_eq!(r.thread_verdict(), ThreadVerdict::Fail);
    let text = r.render();
    assert!(text.starts_with("Thread ID check: 7 of 8"), "{text}");
    assert!(text.contains("FAIL"), "{text}");
    assert!(
        !text.contains("matched"),
        "the report stops at the failure: {text}"
    );
}

#[test]
fn takeout_spam_and_trash_are_never_matched_even_when_imap_has_them() {
    let mut spam = Takeout::new(1, "a@x.test", 1);
    spam.labels = "Inbox,Spam";
    let mut trash = Takeout::new(2, "b@x.test", 2);
    trash.labels = "trash";
    let imap = vec![imap_mail(1, "a@x.test", 1), imap_mail(2, "b@x.test", 2)];
    let r = check(mbox(&[spam, trash]), imap, 0).unwrap();
    assert_eq!((r.matched, r.skipped_spam, r.skipped_trash), (0, 1, 1));
    assert_eq!(r.would_download(), 0);
    assert_eq!(
        r.thread_checked, 0,
        "skipped mail does not take part in the check"
    );
    assert_eq!(r.thread_verdict(), ThreadVerdict::NothingToCheck);
}

#[test]
fn takeout_a_missing_value_never_agrees() {
    let mut no_thread = Takeout::new(1, "a@x.test", 1);
    no_thread.thread = None;
    let mut no_date = Takeout::new(2, "b@x.test", 2);
    no_date.date = "not a date";
    let imap = vec![
        imap_mail(1, "a@x.test", 1),
        imap_mail_with(
            2,
            "b@x.test",
            2,
            "also not a date",
            "Sender <sender@example.test>",
            "Hello",
        ),
    ];
    let r = check(mbox(&[no_thread, no_date]), imap, 0).unwrap();
    assert_eq!(r.matched, 0);
    assert_eq!((r.differs, r.differ_thread, r.differ_date), (2, 1, 1));
}

#[test]
fn takeout_an_empty_subject_on_both_sides_agrees() {
    let mut m = Takeout::new(1, "a@x.test", 1);
    m.subject = "";
    let imap = vec![imap_mail_with(
        1,
        "a@x.test",
        1,
        "Sun, 01 Nov 2026 10:00:00 +0000",
        "Sender <sender@example.test>",
        "",
    )];
    let r = check(mbox(&[m]), imap, 0).unwrap();
    assert_eq!(r.matched, 1);
}

#[test]
fn takeout_pass_report_has_the_expected_counts() {
    let mut a = Takeout::new(101, "a@x.test", 1);
    a.subject = "Hi";
    let b = Takeout::new(202, "b@x.test", 2);
    let c = Takeout::new(303, "c@x.test", 3);
    let mut spam = Takeout::new(404, "d@x.test", 4);
    spam.labels = "Spam";
    let imap = vec![
        imap_mail_with(
            101,
            "a@x.test",
            1,
            "Sun, 01 Nov 2026 10:00:00 +0000",
            "Sender <sender@example.test>",
            "Hi",
        ),
        // The separator number of b is not its IMAP ID: information only.
        imap_mail(999, "b@x.test", 2),
    ];
    let r = check(mbox(&[a, b, c, spam]), imap, 1).unwrap();
    assert_eq!(r.thread_verdict(), ThreadVerdict::Pass);
    let text = r.render();
    println!("{text}");
    assert_eq!(
        text,
        "Thread ID check: 2 of 2 mails found in both places have the same thread ID in Takeout \
         and over IMAP. PASS\n\
         IMAP mails read: 3 (1 unreadable)\n\
         Takeout mails: 4\n  matched: 2\n  would download normally over IMAP: 1\n    \
         not found over IMAP (by Message-ID): 1\n    several mails share the Message-ID: 0\n    \
         found, but a field differs: 0\n      thread ID: 0\n      date: 0\n      sender: 0\n      \
         subject: 0\n    unreadable or no Message-ID: 0\n  skipped (spam or trash, never saved): \
         1 (spam 1, trash 0)\n\
         Information only, not used for matching: 1 of 2 matched mails have the same number in \
         the mbox separator line as the IMAP message ID.\n"
    );
}

#[test]
fn takeout_a_file_that_is_not_an_mbox_counts_zero_messages_of_real_kind() {
    let r = check(Cursor::new(b"hello\r\n".to_vec()), Vec::new(), 0).unwrap();
    assert_eq!((r.matched, r.skipped()), (0, 0));
    assert_eq!(r.thread_verdict(), ThreadVerdict::NothingToCheck);
    assert!(r.render().contains("CANNOT TELL"));
}

#[test]
fn takeout_report_text_holds_no_mail_content() {
    let (reader, imap) = scenario_mbox();
    let r = check(reader, imap, 0).unwrap();
    for text in [r.render(), Report::default().render()] {
        for secret in ["example.test", "x.test", "Hello", "Sender", "7001"] {
            assert!(!text.contains(secret), "{secret} in {text}");
        }
    }
}

// ---------------------------------------------------------------------
// The IMAP side, against the Gmail-like fake
// ---------------------------------------------------------------------

#[tokio::test]
async fn takeout_imap_side_reads_headers_and_thread_ids_and_marks_nothing_read() {
    let fake = start_gmail(GmailOptions::default());
    let password = AppPassword::from_typed("zqxjvkwpmbtnrhgf").unwrap();
    let mut session = login(fake.stream, "someone@example.test", &password)
        .await
        .unwrap();
    let (mails, unreadable) = fetch_imap_mails(&mut session).await.unwrap();
    assert_eq!((mails.len(), unreadable), (4, 0));

    let state = fake.state.lock().unwrap();
    assert_eq!(state.non_peek_fetches, 0, "BODY.PEEK only");
    assert!(state.stores.is_empty(), "nothing is written to Gmail");
    // Only the lines the check compares are asked for.
    let fetch = state
        .commands
        .iter()
        .find(|c| c.contains("HEADER.FIELDS"))
        .unwrap();
    assert!(
        fetch.contains("BODY.PEEK[HEADER.FIELDS (SUBJECT FROM DATE MESSAGE-ID)]"),
        "{fetch}"
    );
    for mail in &mails {
        let message = state.message(mail.msg_id);
        assert_eq!(mail.key.thread_id, Some(message.thread_id));
        assert_eq!(
            mail.key.message_id.as_deref(),
            Some(format!("{}@example.test", message.msg_id).as_str())
        );
    }
    assert_eq!(
        mails
            .iter()
            .filter(|m| m.key.thread_id != Some(m.msg_id))
            .count(),
        1,
        "one reply"
    );
}

/// An mbox that holds the fake's own mails, the way Takeout would.
fn mbox_of_the_fake(state: &fake_imap::GmailState) -> String {
    state
        .messages
        .iter()
        .map(|m| {
            let mut text = format!("From {}@xxx Sun Nov 01 10:00:00 +0000 2026\r\n", m.msg_id);
            text.push_str(&format!(
                "X-GM-THRID: {}\r\nX-Gmail-Labels: Inbox\r\n",
                m.thread_id
            ));
            for (name, value) in &m.headers {
                text.push_str(&format!("{name}: {value}\r\n"));
            }
            text.push_str("\r\nbody\r\n\r\n");
            text
        })
        .collect()
}

#[tokio::test]
async fn takeout_check_against_the_fake_matches_every_mail() {
    let fake = start_gmail(GmailOptions::default());
    let password = AppPassword::from_typed("zqxjvkwpmbtnrhgf").unwrap();
    let mut session = login(fake.stream, "someone@example.test", &password)
        .await
        .unwrap();
    let (mails, unreadable) = fetch_imap_mails(&mut session).await.unwrap();
    let raw = mbox_of_the_fake(&fake.state.lock().unwrap());

    let r = check(
        Cursor::new(raw.clone().into_bytes()),
        mails.clone(),
        unreadable,
    )
    .unwrap();
    println!("{}", r.render());
    assert_eq!((r.total, r.matched, r.would_download()), (4, 4, 0));
    assert_eq!(r.thread_verdict(), ThreadVerdict::Pass);
    assert_eq!(r.separator_is_msg_id, 4);

    // The same file through the file path of the command.
    let path = std::env::temp_dir().join(format!("takeout_check_{}.mbox", std::process::id()));
    std::fs::write(&path, raw.as_bytes()).unwrap();
    let from_file = terminal_gmail::import::check_file(&path, mails, unreadable).unwrap();
    std::fs::remove_file(&path).unwrap();
    assert_eq!(from_file, r);
    // A folder is not a file.
    assert!(terminal_gmail::import::check_file(&std::env::temp_dir(), Vec::new(), 0).is_err());
}

#[tokio::test]
async fn takeout_check_against_the_fake_fails_when_thread_ids_differ() {
    let fake = start_gmail(GmailOptions::default());
    let password = AppPassword::from_typed("zqxjvkwpmbtnrhgf").unwrap();
    let mut session = login(fake.stream, "someone@example.test", &password)
        .await
        .unwrap();
    let (mails, _) = fetch_imap_mails(&mut session).await.unwrap();
    let mut raw = mbox_of_the_fake(&fake.state.lock().unwrap());
    raw = raw.replace("X-GM-THRID: ", "X-GM-THRID: 9");
    let r = check(Cursor::new(raw.into_bytes()), mails, 0).unwrap();
    assert_eq!(r.thread_verdict(), ThreadVerdict::Fail);
    assert_eq!((r.thread_same, r.thread_checked), (0, 4));
    assert_eq!(r.matched, 0);
    assert!(r.render().contains("FAIL"));
}

// =====================================================================
// Step 7b-1: `--apply`. Names start with `takeout_apply_`.
//
// Everything is made up. The IMAP side is the Gmail-like fake; the Takeout
// file is built from the fake's own four mails and written to the scratch
// folder (`TMPDIR`). The decision in `main.rs` about WHEN the lock is taken
// (before the login for `--apply`, after `open_account` for a normal start)
// is not tested here: the real run proves it.
// =====================================================================

mod apply_tests {
    use super::fake_imap::{GmailOptions, GmailState, start_gmail};
    use std::path::PathBuf;
    use std::sync::{Arc, Mutex};

    use terminal_gmail::imap::connect::login;
    use terminal_gmail::import::apply::{
        ApplyCounts, ApplyError, FileStamp, MAX_PARTS, apply_matches,
    };
    use terminal_gmail::import::imap_side::fetch_imap_side;
    use terminal_gmail::import::matcher::{Report, Scan};
    use terminal_gmail::import::{self, Gate};
    use terminal_gmail::lock::{LockError, Who, WriterLock};
    use terminal_gmail::secrets::{AppPassword, key_from_passphrase};
    use terminal_gmail::store::Store;
    use terminal_gmail::store::messages::NewMessage;

    const ADDRESS: &str = "someone@example.test";
    /// The four made-up mails of the fake, in file order.
    const IDS: [u64; 4] = [1_000_010, 1_000_011, 1_000_012, 1_000_013];

    /// One made-up Takeout mail.
    #[derive(Clone)]
    struct TMail {
        sep: u64,
        thread: u64,
        labels: String,
        headers: Vec<(String, String)>,
        content_type: String,
        body: Vec<u8>,
    }

    impl TMail {
        fn render(&self) -> Vec<u8> {
            let mut out = format!(
                "From {}@xxx Sun Nov 01 10:00:00 +0000 2026\r\nX-GM-THRID: {}\r\n\
                 X-Gmail-Labels: {}\r\n",
                self.sep, self.thread, self.labels
            )
            .into_bytes();
            for (name, value) in &self.headers {
                out.extend_from_slice(format!("{name}: {value}\r\n").as_bytes());
            }
            out.extend_from_slice(
                format!("Content-Type: {}\r\n\r\n", self.content_type).as_bytes(),
            );
            out.extend_from_slice(&self.body);
            out.extend_from_slice(b"\r\n");
            out
        }

        fn set_header(&mut self, name: &str, value: &str) {
            for (n, v) in &mut self.headers {
                if n == name {
                    *v = value.to_string();
                }
            }
        }
    }

    fn render(mails: &[TMail]) -> Vec<u8> {
        mails.iter().flat_map(TMail::render).collect()
    }

    fn tmails(state: &GmailState) -> Vec<TMail> {
        state
            .messages
            .iter()
            .map(|m| TMail {
                sep: m.msg_id,
                thread: m.thread_id,
                labels: "Inbox,Unread".to_string(),
                headers: m.headers.clone(),
                content_type: "text/plain; charset=utf-8".to_string(),
                body: "Hello h\u{e9}llo\r\n".as_bytes().to_vec(),
            })
            .collect()
    }

    /// A store in the scratch folder.
    struct Harness {
        dir: PathBuf,
        store: Store,
        account: i64,
    }

    impl Drop for Harness {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// Pass 1 done: the scan, the file stamp and the fake it was read from.
    struct Pass1 {
        scan: Scan,
        stamp: FileStamp,
        state: Arc<Mutex<GmailState>>,
        stored_skipped: u64,
        header_fetches: usize,
    }

    impl Harness {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!("tg-apply-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let store =
                Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap();
            let account = store.ensure_account(ADDRESS).unwrap();
            Self {
                dir,
                store,
                account,
            }
        }

        fn mbox_path(&self) -> PathBuf {
            self.dir.join("takeout.mbox")
        }

        /// Reads a fresh fake over IMAP, writes the file that `build` makes
        /// from the fake's mails, and runs pass 1. Stored mail is left out of
        /// the IMAP read, as `--apply` does.
        async fn pass1(&self, build: impl FnOnce(Vec<TMail>) -> Vec<u8>) -> Pass1 {
            let fake = start_gmail(GmailOptions::default());
            let state = Arc::clone(&fake.state);
            let password = AppPassword::from_typed("zqxjvkwpmbtnrhgf").unwrap();
            let mut session = login(fake.stream, ADDRESS, &password).await.unwrap();
            let (stored_ids, stored_headers) =
                import::stored_sets(&self.store, self.account).unwrap();
            let side = fetch_imap_side(&mut session, &stored_ids).await.unwrap();
            let bytes = build(tmails(&state.lock().unwrap()));
            std::fs::write(self.mbox_path(), bytes).unwrap();
            let stamp = FileStamp::of(&self.mbox_path()).unwrap();
            let stored_skipped = side.stored_skipped;
            let scan = import::scan_file(
                &self.mbox_path(),
                side.mails,
                side.unreadable,
                &stored_headers,
            )
            .unwrap();
            let header_fetches = state
                .lock()
                .unwrap()
                .commands
                .iter()
                .filter(|c| c.contains("HEADER.FIELDS"))
                .count();
            Pass1 {
                scan,
                stamp,
                state,
                stored_skipped,
                header_fetches,
            }
        }

        fn apply(&self, pass: &Pass1) -> Result<ApplyCounts, ApplyError> {
            let lock = WriterLock::acquire(&self.dir, Who::Import).unwrap();
            apply_matches(
                &self.mbox_path(),
                pass.stamp,
                &pass.scan,
                &self.store,
                self.account,
                &lock,
                &mut |_| {},
            )
        }

        fn row(&self, id: u64) -> Option<terminal_gmail::store::messages::StoredMessage> {
            self.store.stored_message(self.account, id).unwrap()
        }

        fn rows(&self) -> u32 {
            self.store.account_message_count(self.account).unwrap()
        }
    }

    fn plain(build: Vec<TMail>) -> Vec<u8> {
        render(&build)
    }

    // ---- the positive control ----

    #[tokio::test]
    async fn takeout_apply_saves_matched_mail_with_server_values() {
        let h = Harness::new("control");
        let pass = h.pass1(plain).await;
        assert_eq!(pass.scan.report.matched, 4);
        let counts = h.apply(&pass).unwrap();
        assert_eq!((counts.saved, counts.left_for_imap()), (4, 0));
        assert_eq!(h.rows(), 4);

        let state = pass.state.lock().unwrap();
        assert_eq!(state.non_peek_fetches, 0, "BODY.PEEK only");
        assert!(state.stores.is_empty(), "nothing is written to Gmail");
        for fake in &state.messages {
            let row = h.row(fake.msg_id).expect("saved");
            assert_eq!(row.gm_thrid, fake.thread_id);
            assert_eq!(row.uid, Some(fake.all_uid), "UID from the server");
            assert!(row.internal_date.is_some());
            assert_eq!(row.body_state, 1);
            assert_eq!(row.structure, "text/plain");
            assert_eq!(row.attachment_count, 0);
            assert_eq!(row.body_text, "Hello h\u{e9}llo\n");
            assert!(!row.labels.contains("Unread"), "labels are the server's");
        }
        // Flags are the server's: 1 seen, 2 none, 3 seen + flagged, 4 seen.
        assert_eq!(h.row(IDS[0]).unwrap().flags, 1);
        assert_eq!(h.row(IDS[1]).unwrap().flags, 0);
        assert_eq!(h.row(IDS[2]).unwrap().flags, 5);
        assert_eq!(h.row(IDS[3]).unwrap().flags, 1);
        assert!(h.row(IDS[1]).unwrap().labels.contains("Important"));
    }

    // ---- 1: a cut-off last message ----

    #[tokio::test]
    async fn takeout_apply_truncated_last_message_is_not_saved() {
        let h = Harness::new("truncated");
        let pass = h
            .pass1(|mails| {
                let mut bytes = render(&mails);
                bytes.truncate(bytes.len() - 4);
                bytes
            })
            .await;
        let r = &pass.scan.report;
        assert_eq!((r.total, r.matched, r.unreadable), (4, 3, 1));
        let counts = h.apply(&pass).unwrap();
        assert_eq!(counts.saved, 3);
        assert!(h.row(IDS[3]).is_none(), "the cut-off mail is left for IMAP");
        assert!(h.row(IDS[0]).is_some());
    }

    // ---- 2: the file changes ----

    #[tokio::test]
    async fn takeout_apply_file_changed_between_passes_stops_the_run() {
        let h = Harness::new("changed");
        let pass = h.pass1(plain).await;
        let mut bytes = std::fs::read(h.mbox_path()).unwrap();
        bytes.extend_from_slice(b"\r\n");
        std::fs::write(h.mbox_path(), bytes).unwrap();
        assert_eq!(h.apply(&pass), Err(ApplyError::FileChanged));
        assert_eq!(h.rows(), 0, "nothing was saved");
    }

    #[tokio::test]
    async fn takeout_apply_same_size_edit_is_skipped_per_mail() {
        let h = Harness::new("edited");
        let pass = h.pass1(plain).await;
        let path = h.mbox_path();
        let before = std::fs::metadata(&path).unwrap().modified().unwrap();
        let mut bytes = std::fs::read(&path).unwrap();
        let old = b"Subject 1000011";
        let at = bytes.windows(old.len()).position(|w| w == old).unwrap();
        bytes[at..at + old.len()].copy_from_slice(b"Subject 1000099");
        std::fs::write(&path, &bytes).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(before)
            .unwrap();
        let counts = h.apply(&pass).unwrap();
        assert_eq!((counts.saved, counts.changed), (3, 1));
        assert!(h.row(IDS[1]).is_none(), "the edited mail is not saved");
        assert!(h.row(IDS[0]).is_some() && h.row(IDS[2]).is_some());
    }

    // ---- 3: duplicate Message-ID ----

    #[tokio::test]
    async fn takeout_apply_duplicate_message_id_with_one_differing_copy_saves_none() {
        let h = Harness::new("dup-differ");
        let pass = h
            .pass1(|mut mails| {
                let mut copy = mails[0].clone();
                copy.sep = 77;
                copy.set_header("Subject", "A different subject");
                mails.push(copy);
                render(&mails)
            })
            .await;
        let r = &pass.scan.report;
        assert_eq!((r.total, r.matched, r.ambiguous, r.differs), (5, 3, 1, 1));
        assert_eq!(h.apply(&pass).unwrap().saved, 3);
        assert!(h.row(IDS[0]).is_none(), "no copy of the shared ID is saved");
    }

    #[tokio::test]
    async fn takeout_apply_two_clean_copies_save_none() {
        let h = Harness::new("dup-clean");
        let pass = h
            .pass1(|mut mails| {
                let mut copy = mails[0].clone();
                copy.sep = 77;
                mails.push(copy);
                render(&mails)
            })
            .await;
        let r = &pass.scan.report;
        assert_eq!((r.matched, r.ambiguous), (3, 2));
        assert_eq!(h.apply(&pass).unwrap().saved, 3);
        assert!(h.row(IDS[0]).is_none());
    }

    // ---- 4: character sets ----

    #[tokio::test]
    async fn takeout_apply_unknown_charset_is_left_for_imap() {
        let h = Harness::new("charset");
        let pass = h
            .pass1(|mut mails| {
                mails[0].content_type = "text/plain; charset=klingon".into();
                mails[0].body = vec![0xC1, 0xC2, b'\r', b'\n'];
                // Half a Japanese character: it cannot be read without loss.
                mails[1].content_type = "text/plain; charset=shift_jis".into();
                mails[1].body = vec![b'a', 0x93];
                mails[2].content_type = "text/plain; charset=windows-1252".into();
                mails[2].body = vec![b'a', 0x93, b'b', b'\r', b'\n'];
                mails[3].content_type = "text/plain; charset=iso-8859-1".into();
                mails[3].body = vec![b'c', 0xE9, b'\r', b'\n'];
                render(&mails)
            })
            .await;
        assert_eq!(pass.scan.report.matched, 4);
        let counts = h.apply(&pass).unwrap();
        assert_eq!((counts.saved, counts.incomplete), (2, 2));
        for id in &IDS[..2] {
            assert!(h.row(*id).is_none());
        }
        assert_eq!(h.row(IDS[2]).unwrap().body_text, "a\u{201c}b\n");
        assert_eq!(
            h.row(IDS[3]).unwrap().body_text,
            "c\u{e9}\n",
            "Latin-1 is read"
        );
    }

    // ---- 5: nesting ----

    fn nested(depth: usize) -> (String, Vec<u8>) {
        let mut body = String::new();
        for level in 0..depth {
            body.push_str(&format!(
                "--b{level}\r\nContent-Type: multipart/mixed; boundary=\"b{}\"\r\n\r\n",
                level + 1
            ));
        }
        body.push_str(&format!(
            "--b{depth}\r\nContent-Type: text/plain\r\n\r\ndeep\r\n--b{depth}--\r\n"
        ));
        for level in (0..depth).rev() {
            body.push_str(&format!("--b{level}--\r\n"));
        }
        (
            "multipart/mixed; boundary=\"b0\"".to_string(),
            body.into_bytes(),
        )
    }

    #[tokio::test]
    async fn takeout_apply_deep_nesting_is_not_saved_and_does_not_crash() {
        let h = Harness::new("nesting");
        let pass = h
            .pass1(|mut mails| {
                let (ct, body) = nested(100);
                mails[0].content_type = ct;
                mails[0].body = body;
                mails[1].content_type = "multipart/mixed; boundary=\"m\"".into();
                let mut many = String::new();
                for _ in 0..(MAX_PARTS + 50) {
                    many.push_str("--m\r\nContent-Type: text/plain\r\n\r\nx\r\n");
                }
                many.push_str("--m--\r\n");
                mails[1].body = many.into_bytes();
                render(&mails)
            })
            .await;
        let counts = h.apply(&pass).unwrap();
        assert_eq!((counts.saved, counts.incomplete), (2, 2));
        assert!(h.row(IDS[0]).is_none() && h.row(IDS[1]).is_none());
    }

    // ---- 6: sizes ----

    fn lines(total: usize) -> Vec<u8> {
        let line = [vec![b'a'; 998], b"\r\n".to_vec()].concat();
        let mut out = Vec::with_capacity(total + 1000);
        while out.len() < total {
            out.extend_from_slice(&line);
        }
        out
    }

    #[tokio::test]
    async fn takeout_apply_message_over_the_byte_cap_is_not_saved() {
        let h = Harness::new("bytecap");
        let pass = h
            .pass1(|mut mails| {
                mails[0].body = lines(51 * 1024 * 1024);
                render(&mails)
            })
            .await;
        let counts = h.apply(&pass).unwrap();
        assert_eq!((counts.saved, counts.incomplete), (3, 1));
        assert!(h.row(IDS[0]).is_none());
    }

    #[tokio::test]
    async fn takeout_apply_text_part_over_one_mb_is_not_saved() {
        let h = Harness::new("partcap");
        let pass = h
            .pass1(|mut mails| {
                mails[0].body = lines(1_000_100);
                mails[1].body = lines(900_000);
                render(&mails)
            })
            .await;
        let counts = h.apply(&pass).unwrap();
        assert_eq!((counts.saved, counts.incomplete), (3, 1));
        assert!(h.row(IDS[0]).is_none());
        assert_eq!(h.row(IDS[1]).unwrap().body_state, 1);
    }

    #[test]
    fn takeout_mbox_keeping_reader_marks_raw_too_big() {
        use terminal_gmail::import::mbox::MboxReader;
        let mails = [
            TMail {
                sep: 1,
                thread: 1,
                labels: "Inbox".into(),
                headers: vec![("Subject".into(), "s".into())],
                content_type: "text/plain".into(),
                body: b"small\r\n".to_vec(),
            },
            TMail {
                sep: 2,
                thread: 2,
                labels: "Inbox".into(),
                headers: vec![("Subject".into(), "s".into())],
                content_type: "text/plain".into(),
                body: lines(5_000),
            },
        ];
        let bytes = render(&mails);
        let got: Vec<_> = MboxReader::keeping(std::io::Cursor::new(bytes), 1_000)
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(!got[0].raw_too_big && !got[0].raw.is_empty());
        assert!(got[1].raw_too_big && got[1].raw.is_empty());
    }

    #[test]
    fn takeout_mbox_raw_drops_exactly_one_separator_line_break() {
        use terminal_gmail::import::mbox::MboxReader;
        let read = |bytes: &[u8]| -> Vec<_> {
            MboxReader::keeping(std::io::Cursor::new(bytes.to_vec()), 1 << 20)
                .collect::<Result<_, _>>()
                .unwrap()
        };
        let first = "From 1@xxx Sun Nov 01 10:00:00 +0000 2026";
        let second = "From 2@xxx Sun Nov 01 10:00:00 +0000 2026";
        // CRLF: the blank line before the next From line is a separator.
        let crlf = format!(
            "{first}\r\nSubject: a\r\n\r\nbody\r\n\r\n{second}\r\nSubject: b\r\n\r\nend\r\n\r\n"
        );
        let got = read(crlf.as_bytes());
        assert_eq!(got[0].raw, b"Subject: a\r\n\r\nbody\r\n");
        assert_eq!(got[1].raw, b"Subject: b\r\n\r\nend\r\n", "also at the end");
        assert!(!got[0].truncated && !got[1].truncated);
        // LF only.
        let lf = format!("{first}\nSubject: a\n\nbody\n\n{second}\nSubject: b\n\nend\n\n");
        let got = read(lf.as_bytes());
        assert_eq!(got[0].raw, b"Subject: a\n\nbody\n");
        assert_eq!(got[1].raw, b"Subject: b\n\nend\n");
        // A body that ends in a blank line of its own keeps one of them.
        let two = format!(
            "{first}\r\nSubject: a\r\n\r\nbody\r\n\r\n\r\n{second}\r\nSubject: b\r\n\r\nx\r\n"
        );
        assert_eq!(
            read(two.as_bytes())[0].raw,
            b"Subject: a\r\n\r\nbody\r\n\r\n"
        );
        // A last message with no line end is still truncated, and untouched.
        let cut = format!("{first}\r\nSubject: a\r\n\r\nbo");
        let got = read(cut.as_bytes());
        assert!(got[0].truncated);
        assert_eq!(got[0].raw, b"Subject: a\r\n\r\nbo");
    }

    #[tokio::test]
    async fn takeout_mbox_offsets_point_at_separator_lines() {
        use terminal_gmail::import::mbox::MboxReader;
        let h = Harness::new("offsets");
        let fake = start_gmail(GmailOptions::default());
        let mails = tmails(&fake.state.lock().unwrap());
        drop(h);
        let bytes = render(&mails);
        let got: Vec<_> = MboxReader::new(std::io::Cursor::new(bytes.clone()))
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(got.len(), 4);
        assert_eq!(got[0].offset, 0);
        for (message, mail) in got.iter().zip(&mails) {
            let at = message.offset as usize;
            let want = format!("From {}@xxx ", mail.sep);
            assert!(bytes[at..].starts_with(want.as_bytes()));
            // Reading again from the offset gives the same message.
            let again = MboxReader::keeping(std::io::Cursor::new(bytes[at..].to_vec()), 1 << 20)
                .next()
                .unwrap()
                .unwrap();
            assert_eq!(again.separator_number, message.separator_number);
            assert_eq!(again.header, message.header);
            assert!(!again.truncated);
        }
    }

    // ---- 7: the lock ----

    #[test]
    fn takeout_apply_lock_held_by_sync_refuses_import_and_the_reverse() {
        let dir = std::env::temp_dir().join(format!("tg-apply-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();

        let sync = WriterLock::acquire(&dir, Who::Sync).unwrap();
        let refused = WriterLock::acquire(&dir, Who::Import).unwrap_err();
        assert!(matches!(
            refused,
            LockError::Busy {
                asker: Who::Import,
                ..
            }
        ));
        assert!(refused.to_string().contains("window (process "));
        drop(sync);

        let import = WriterLock::acquire(&dir, Who::Import).unwrap();
        let refused = WriterLock::acquire(&dir, Who::Sync).unwrap_err();
        assert!(matches!(
            refused,
            LockError::Busy {
                asker: Who::Sync,
                ..
            }
        ));
        assert!(refused.to_string().contains("A Takeout import (process "));
        drop(import);

        // Freed when dropped: a dead run never blocks the next one.
        drop(WriterLock::acquire(&dir, Who::Sync).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- 8: a second run ----

    #[tokio::test]
    async fn takeout_apply_second_run_saves_zero() {
        let h = Harness::new("second");
        let first = h.pass1(plain).await;
        assert_eq!(h.apply(&first).unwrap().saved, 4);
        let before: Vec<_> = IDS.iter().map(|id| h.row(*id).unwrap()).collect();

        let second = h.pass1(plain).await;
        assert_eq!(
            second.stored_skipped, 4,
            "stored mail is not asked for again"
        );
        assert_eq!(second.header_fetches, 0, "no header fetch at all");
        let r = &second.scan.report;
        assert_eq!((r.already_stored, r.matched), (4, 0));
        assert_eq!(import::gate(r), Gate::NothingNew);
        let counts = h.apply(&second).unwrap();
        assert_eq!((counts.saved, counts.total), (0, 0));
        assert_eq!(h.rows(), 4);
        let after: Vec<_> = IDS.iter().map(|id| h.row(*id).unwrap()).collect();
        assert_eq!(before, after, "nothing was rewritten");
    }

    #[tokio::test]
    async fn takeout_apply_stored_mail_is_left_alone() {
        let h = Harness::new("leftalone");
        h.store
            .insert_if_absent(
                h.account,
                &[NewMessage {
                    gm_msgid: IDS[0],
                    gm_thrid: IDS[0],
                    uid: Some(10),
                    message_id_header: "<1000010@example.test>".into(),
                    body_text: "original".into(),
                    body_state: 2,
                    ..NewMessage::default()
                }],
            )
            .unwrap();
        let pass = h.pass1(plain).await;
        assert_eq!(pass.scan.report.already_stored, 1);
        let counts = h.apply(&pass).unwrap();
        assert_eq!(counts.saved, 3);
        let kept = h.row(IDS[0]).unwrap();
        assert_eq!((kept.body_text.as_str(), kept.body_state), ("original", 2));
        // A direct second insert of the same ID adds nothing.
        let again = h
            .store
            .insert_if_absent(
                h.account,
                &[NewMessage {
                    gm_msgid: IDS[0],
                    gm_thrid: IDS[0],
                    ..NewMessage::default()
                }],
            )
            .unwrap();
        assert_eq!((again.inserted, again.already_there), (0, 1));
    }

    // ---- 9: the gate ----

    fn report(total: u64, checked: u64, same: u64, stored: u64) -> Report {
        Report {
            total,
            thread_checked: checked,
            thread_same: same,
            already_stored: stored,
            ..Report::default()
        }
    }

    #[test]
    fn takeout_apply_gate_decides_before_anything_is_saved() {
        assert_eq!(import::gate(&report(0, 0, 0, 0)), Gate::NoMessages);
        assert_eq!(import::gate(&report(5, 5, 4, 0)), Gate::ThreadCheckFailed);
        assert_eq!(import::gate(&report(3, 0, 0, 0)), Gate::CannotTell);
        assert_eq!(import::gate(&report(3, 0, 0, 3)), Gate::NothingNew);
        // A passing check with nothing matched is not stopped: there is
        // simply nothing to save (see the test below).
        assert_eq!(import::gate(&report(5, 5, 5, 0)), Gate::Go);
    }

    #[tokio::test]
    async fn takeout_apply_wrong_thread_ids_stop_before_saving() {
        let h = Harness::new("gate-thread");
        let pass = h
            .pass1(|mut mails| {
                for m in &mut mails {
                    m.thread += 9_000_000;
                }
                render(&mails)
            })
            .await;
        assert_eq!(import::gate(&pass.scan.report), Gate::ThreadCheckFailed);
        assert_eq!(h.rows(), 0, "nothing is saved before the gate is passed");
    }

    #[tokio::test]
    async fn takeout_apply_nothing_matched_saves_zero() {
        let h = Harness::new("gate-nomatch");
        let pass = h
            .pass1(|mut mails| {
                for m in &mut mails {
                    m.set_header("Subject", "Another subject");
                }
                render(&mails)
            })
            .await;
        let r = &pass.scan.report;
        assert_eq!((r.matched, r.differs), (0, 4));
        assert_eq!(import::gate(r), Gate::Go);
        let counts = h.apply(&pass).unwrap();
        assert_eq!((counts.saved, counts.total), (0, 0));
        assert_eq!(h.rows(), 0);
    }

    // ---- 10: labels ----

    #[tokio::test]
    async fn takeout_apply_spam_and_trash_are_skipped() {
        let h = Harness::new("spam");
        let pass = h
            .pass1(|mut mails| {
                mails[0].labels = "Inbox,Spam".into();
                mails[1].labels = "Trash".into();
                render(&mails)
            })
            .await;
        let r = &pass.scan.report;
        assert_eq!((r.skipped_spam, r.skipped_trash, r.matched), (1, 1, 2));
        assert_eq!(h.apply(&pass).unwrap().saved, 2);
        assert!(h.row(IDS[0]).is_none() && h.row(IDS[1]).is_none());
        assert!(h.row(IDS[2]).is_some() && h.row(IDS[3]).is_some());
    }

    #[tokio::test]
    async fn takeout_apply_unfamiliar_labels_are_saved_as_plain_and_counted() {
        let h = Harness::new("labels");
        let pass = h
            .pass1(|mut mails| {
                mails[0].labels = "Inbox,Bin,Receipts".into();
                mails[1].labels = "Inbox,receipts".into();
                mails[2].labels = "Inbox,\"Work, Home\"".into();
                render(&mails)
            })
            .await;
        // Bin, receipts (case ignored) and "Work, Home": three, as a number.
        assert_eq!(pass.scan.report.unfamiliar_labels, 3);
        assert_eq!(
            h.apply(&pass).unwrap().saved,
            4,
            "unknown labels do not stop a mail"
        );
        for id in IDS {
            let labels = h.row(id).unwrap().labels;
            for text in ["Bin", "eceipts", "Work", "Home"] {
                assert!(!labels.contains(text), "Takeout label text is never stored");
            }
        }
        let rendered = pass.scan.report.render();
        assert!(!rendered.contains("Receipts") && !rendered.contains("Work"));
    }

    #[test]
    fn takeout_labels_with_a_quoted_comma_stay_one_label() {
        use terminal_gmail::import::clean::parse_headers;
        let raw = b"Message-ID: <a@x.test>\r\nX-Gmail-Labels: \"Work, Home\",Inbox\r\n\r\n";
        let labels = parse_headers(raw).unwrap().labels;
        assert_eq!(labels, vec!["Work, Home".to_string(), "Inbox".to_string()]);
    }
}
