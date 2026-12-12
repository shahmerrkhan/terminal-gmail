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
    ImapMail { msg_id, key }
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
