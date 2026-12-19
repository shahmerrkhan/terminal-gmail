//! Step 19: writing, replying and forwarding through the real screen state
//! (`App`) and a real encrypted database in a temp folder. Every test name
//! starts with `compose_`. No network, no real mailbox.

use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use terminal_gmail::secrets::key_from_passphrase;
use terminal_gmail::store::Store;
use terminal_gmail::store::messages::{NewMessage, body_state};
use terminal_gmail::store::outbox::{State, UNDO_SECS};
use terminal_gmail::sync::runner::SyncStatus;
use terminal_gmail::ui::app::{Action, App, Input, StoreSource};
use terminal_gmail::ui::list::{self, Zone};

const ADDRESS: &str = "me@gmail.com";
const START: i64 = 1_796_000_000;

struct Env {
    dir: PathBuf,
    screen: Store,
    account: i64,
    app: App,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn key(code: KeyCode) -> Input {
    Input::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn ctrl(c: char) -> Input {
    Input::Key(KeyEvent::new(KeyCode::Char(c), KeyModifiers::CONTROL))
}

fn env(name: &str) -> Env {
    let dir = std::env::temp_dir().join(format!("tg-compose-ui-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let k = key_from_passphrase("k").unwrap();
    let writer = Store::open(&dir.join("mail.db"), &k).unwrap();
    let account = writer.add_account(ADDRESS).unwrap();
    writer
        .save_batch(
            account,
            &[NewMessage {
                gm_msgid: 11,
                gm_thrid: 110,
                uid: Some(1),
                labels: "\\Inbox".into(),
                internal_date: Some(START - 100),
                subject: "Lunch?".into(),
                from_addr: "Ann Lee <ann@example.test>".into(),
                to_addr: "me@gmail.com".into(),
                date_header: "Mon, 14 Dec 2026 10:00:00 +0000".into(),
                message_id_header: "<m1@example.test>".into(),
                body_text: "Are you free?\n".into(),
                body_state: body_state::COMPLETE,
                ..NewMessage::default()
            }],
        )
        .unwrap();
    drop(writer);
    let screen = Store::open_screen(&dir.join("mail.db"), &k).unwrap();
    let mut app = App::new(ADDRESS, true);
    app.set_status(SyncStatus::UpToDate);
    app.set_width(120);
    let mut env = Env {
        dir,
        screen,
        account,
        app,
    };
    let src = StoreSource {
        store: &env.screen,
        account_id: env.account,
    };
    env.app.refresh(&src);
    env.app.resize(30, &src);
    env
}

impl Env {
    fn input(&mut self, input: Input) -> Action {
        let src = StoreSource {
            store: &self.screen,
            account_id: self.account,
        };
        self.app.handle(input, Instant::now(), &src)
    }

    fn keys(&mut self, code: KeyCode) -> Action {
        self.input(key(code))
    }

    fn type_text(&mut self, text: &str) {
        for c in text.chars() {
            self.keys(KeyCode::Char(c));
        }
    }

    fn draw(&self) -> String {
        let area = Rect::new(0, 0, 120, 30);
        let mut buf = Buffer::empty(area);
        list::render(&self.app, area, &mut buf, START, Zone::Local);
        (0..area.height)
            .map(|y| {
                (0..area.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn rows(&self, states: &[State]) -> Vec<terminal_gmail::store::outbox::Row_> {
        self.screen.outbox_list(self.account, states).unwrap()
    }
}

#[test]
fn compose_a_new_message_is_written_sent_and_taken_back_with_u() {
    let mut e = env("flow");
    e.keys(KeyCode::Char('C'));
    assert!(e.app.compose().is_some());
    assert!(e.draw().contains("New message"));
    e.type_text("you@example.test");
    for _ in 0..3 {
        e.keys(KeyCode::Tab);
    }
    e.type_text("Plans");
    e.keys(KeyCode::Tab);
    e.type_text("See you at noon.");
    let action = e.input(ctrl('s'));
    assert_eq!(action, Action::OutboxWake);
    assert!(e.app.compose().is_none());
    let queued = e.rows(&[State::Queued]);
    assert_eq!(queued.len(), 1);
    assert_eq!(queued[0].draft.subject, "Plans");
    assert!(
        e.draw().contains("Sending in 10 s. Press u to undo."),
        "{}",
        e.draw()
    );
    // u takes it back while the undo window is open.
    e.keys(KeyCode::Char('u'));
    assert!(e.rows(&[State::Queued]).is_empty());
    assert_eq!(e.rows(&[State::Draft]).len(), 1);
}

#[test]
fn compose_u_after_the_window_says_it_is_too_late_and_changes_nothing() {
    let mut e = env("late");
    e.keys(KeyCode::Char('C'));
    e.type_text("you@example.test");
    for _ in 0..3 {
        e.keys(KeyCode::Tab);
    }
    e.type_text("S");
    e.keys(KeyCode::Tab);
    e.type_text("b");
    e.input(ctrl('s'));
    let id = e.rows(&[State::Queued])[0].id;
    // The sender claims it just as the window ends.
    let now = START.max(chrono_now());
    let claimed = e
        .screen
        .outbox_claim_next(e.account, now + UNDO_SECS + 1)
        .unwrap();
    assert!(claimed.is_some());
    e.keys(KeyCode::Char('u'));
    assert!(e.draw().contains("Already sending, too late to undo."));
    assert_eq!(e.screen.outbox_state(id).unwrap(), Some(State::Sending));
}

fn chrono_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs() as i64
}

#[test]
fn compose_reply_starts_with_the_sender_a_re_subject_and_the_quoted_text() {
    let mut e = env("reply");
    e.keys(KeyCode::Char('R'));
    let c = e.app.compose().expect("the compose screen opened");
    use terminal_gmail::ui::compose::Focus;
    assert_eq!(c.field(Focus::To), "Ann Lee <ann@example.test>");
    assert_eq!(c.field(Focus::Subject), "Re: Lunch?");
    assert!(c.field(Focus::Body).contains("wrote:\n> Are you free?"));
    assert_eq!(c.focus(), Focus::Body);
    // Typing goes above the quote, and Esc keeps the draft.
    e.type_text("Yes!");
    e.keys(KeyCode::Esc);
    assert!(e.app.compose().is_none());
    let drafts = e.rows(&[State::Draft]);
    assert_eq!(drafts.len(), 1);
    assert!(drafts[0].draft.body.starts_with("Yes!"));
    assert_eq!(drafts[0].draft.in_reply_to, "<m1@example.test>");
}

#[test]
fn compose_forward_has_no_recipient_and_the_forwarded_header_block() {
    let mut e = env("forward");
    e.keys(KeyCode::Char('F'));
    use terminal_gmail::ui::compose::Focus;
    let c = e.app.compose().unwrap();
    assert_eq!(c.field(Focus::To), "");
    assert_eq!(c.field(Focus::Subject), "Fwd: Lunch?");
    assert!(
        c.field(Focus::Body)
            .contains("---------- Forwarded message ----------")
    );
}

#[test]
fn compose_ctrl_c_quits_and_the_draft_is_already_saved() {
    let mut e = env("ctrlc");
    e.keys(KeyCode::Char('C'));
    e.type_text("half a thought");
    e.keys(KeyCode::Tab);
    assert_eq!(e.input(ctrl('c')), Action::Quit);
    e.app = App::new(ADDRESS, true);
    // A new run: the draft is there with its text.
    let k = key_from_passphrase("k").unwrap();
    let again = Store::open_screen(&e.dir.join("mail.db"), &k).unwrap();
    let drafts = again.outbox_list(e.account, &[State::Draft]).unwrap();
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].draft.to_list, "half a thought");
}

#[test]
fn compose_the_outbox_screen_opens_with_o_lists_a_draft_and_closes_with_esc() {
    let mut e = env("outbox");
    e.keys(KeyCode::Char('C'));
    e.type_text("a@example.test");
    e.keys(KeyCode::Esc);
    e.keys(KeyCode::Char('O'));
    assert!(e.app.outbox_screen().is_some());
    let shown = e.draw();
    assert!(
        shown.contains("Drafts and Outbox") && shown.contains("a@example.test"),
        "{shown}"
    );
    // Enter on the draft opens it again.
    e.keys(KeyCode::Enter);
    assert!(e.app.compose().is_some());
    e.keys(KeyCode::Esc);
    e.keys(KeyCode::Char('O'));
    e.keys(KeyCode::Esc);
    assert!(e.app.outbox_screen().is_none());
}

#[test]
fn compose_the_status_line_counts_unsent_mail() {
    let mut e = env("status");
    e.keys(KeyCode::Char('C'));
    e.type_text("you@example.test");
    for _ in 0..3 {
        e.keys(KeyCode::Tab);
    }
    e.type_text("S");
    e.keys(KeyCode::Tab);
    e.type_text("b");
    e.input(ctrl('s'));
    // The hint hides the status line until the next key; any key shows it.
    e.keys(KeyCode::Down);
    assert!(e.draw().contains("1 unsent (O)"), "{}", e.draw());
}

#[test]
fn compose_keys_typed_into_the_form_do_not_trigger_list_commands() {
    let mut e = env("typing");
    e.keys(KeyCode::Char('C'));
    // 'q' quits the list, 'e' archives: in a field they are letters.
    let action = e.input(key(KeyCode::Char('q')));
    assert_eq!(action, Action::None);
    e.type_text("eRAFO#!sz");
    use terminal_gmail::ui::compose::Focus;
    assert_eq!(e.app.compose().unwrap().field(Focus::To), "qeRAFO#!sz");
}

#[test]
fn compose_forward_copies_saved_attachments_and_waits_for_the_ones_not_saved_yet() {
    use terminal_gmail::mime::{Attachment, Transfer};
    let mut e = env("fwdfiles");
    let file = |section: &str, name: &str| Attachment {
        section: section.into(),
        name: name.into(),
        mime: "application/pdf".into(),
        transfer: Transfer::Base64,
        octets: 8,
        inline: false,
    };
    e.screen
        .save_attachment_list(
            e.account,
            11,
            &[file("2", "saved.pdf"), file("3", "later.pdf")],
        )
        .unwrap();
    e.screen
        .save_attachment_data(e.account, 11, "2", b"PDF-A")
        .unwrap();
    e.keys(KeyCode::Char('F'));
    use terminal_gmail::ui::compose::Focus;
    let c = e.app.compose().unwrap();
    let names: Vec<_> = c
        .files()
        .iter()
        .map(|f| (f.name.clone(), f.has_data))
        .collect();
    assert_eq!(
        names,
        [
            ("saved.pdf".to_string(), true),
            ("later.pdf".to_string(), false)
        ]
    );
    // The one that is not saved is asked for, once.
    assert_eq!(e.app.take_forward_downloads(), [(11, "3".to_string())]);
    e.app.refresh(&StoreSource {
        store: &e.screen,
        account_id: e.account,
    });
    assert!(e.app.take_forward_downloads().is_empty(), "not asked twice");
    // It cannot be sent yet, even with an address.
    e.type_text("to@example.test");
    assert_eq!(e.input(ctrl('s')), Action::None);
    assert!(
        e.draw().contains("Waiting for the forwarded files"),
        "{}",
        e.draw()
    );
    assert_eq!(e.app.compose().unwrap().field(Focus::To), "to@example.test");
    // The download is saved; the next refresh copies it into the draft.
    e.screen
        .save_attachment_data(e.account, 11, "3", b"PDF-B")
        .unwrap();
    e.app.refresh(&StoreSource {
        store: &e.screen,
        account_id: e.account,
    });
    assert!(e.app.compose().unwrap().files().iter().all(|f| f.has_data));
    // Now it asks about the missing subject? No: the forward has one. It queues.
    assert_eq!(e.input(ctrl('s')), Action::OutboxWake);
    let queued = e.rows(&[State::Queued]);
    assert_eq!(queued.len(), 1);
    assert!(queued[0].has_raw);
}
