//! Steps 13 and 14: read, star, archive, trash, spam, labels. Every test name
//! starts with `actions_`, so `cargo test actions` runs them all. The server is the fake,
//! the clock is moved by hand, and no real mailbox or database is used.

mod fake_imap;

use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_imap::Session;
use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use fake_imap::{GmailMessage, GmailOptions, GmailState, connect_again, start_gmail};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use terminal_gmail::imap::ImapError;
use terminal_gmail::imap::connect::{ByteCounter, Counted, login};
use terminal_gmail::secrets::{AppPassword, key_from_passphrase};
use terminal_gmail::store::Store;
use terminal_gmail::store::labels::Label;
use terminal_gmail::store::messages::{NewMessage, ServerRow, body_state, flag};
use terminal_gmail::store::threads::View;
use terminal_gmail::sync::actions::Worker;
use terminal_gmail::sync::budget::{Limits, ManualClock};
use terminal_gmail::sync::runner::{Control, SyncStatus};
use terminal_gmail::ui::app::{App, Input, StoreSource};
use terminal_gmail::ui::list::{self, Zone};
use tokio::io::DuplexStream;

const ADDRESS: &str = "someone@example.test";
const SECRET: &str = "zqxjvkwpmbtnrhgf";
const START: i64 = 1_796_000_000;

/// The fake's mail: 10 (read, inbox), the conversation of 11 (unread, inbox)
/// and 12 (read, starred, inbox), and 13 (sent, not in the inbox). The list
/// shows them as: the conversation, then 10.
const OLD: u64 = 1_000_010;
const ASKED: u64 = 1_000_011;
const REPLY: u64 = 1_000_012;
const SENT: u64 = 1_000_013;

type TestStream = Counted<DuplexStream>;
type Connecting = Pin<Box<dyn Future<Output = Result<Session<TestStream>, ImapError>> + Send>>;
type Sending = Worker<TestStream, Box<dyn Fn() -> Connecting>>;

/// What the connection does next.
#[derive(Clone, Default)]
struct Net {
    offline: Arc<AtomicBool>,
    wrong_password: Arc<AtomicBool>,
    logins: Arc<AtomicU32>,
}

struct Env {
    dir: PathBuf,
    state: Arc<Mutex<GmailState>>,
    clock: Arc<ManualClock>,
    control: Control,
    net: Net,
    screen: Store,
    account: i64,
    app: App,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn open_store(dir: &std::path::Path) -> Store {
    Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap()
}

/// Saves the fake's mail as a sync would have.
fn save(store: &Store, account: i64, state: &Arc<Mutex<GmailState>>) {
    let state = state.lock().unwrap();
    let mails: Vec<NewMessage> = state
        .messages
        .iter()
        .map(|m| {
            let mut labels: Vec<&str> = m.extra_labels.clone();
            if m.in_inbox {
                labels.insert(0, "\"\\\\Inbox\"");
            }
            let mut flags = 0;
            for f in &m.flags {
                flags |= match *f {
                    "\\Seen" => flag::SEEN,
                    "\\Flagged" => flag::FLAGGED,
                    _ => 0,
                };
            }
            // Newest first: 12, 11, 10, 13.
            let age = match m.msg_id {
                SENT => 0,
                id => id - 1_000_000,
            };
            NewMessage {
                gm_msgid: m.msg_id,
                gm_thrid: m.thread_id,
                uid: Some(m.all_uid),
                labels: labels
                    .iter()
                    .map(|l| l.trim_matches('"'))
                    .collect::<Vec<_>>()
                    .join("\n"),
                flags,
                internal_date: Some(START - 10_000 + age as i64),
                subject: format!("Subject {}", m.msg_id),
                from_addr: "Sender <sender@example.test>".into(),
                body_text: format!("Body of {}\n\nOn Mon, x wrote:\n> old words\n", m.msg_id),
                in_reply_to: "<x@example.test>".into(),
                body_state: body_state::COMPLETE,
                ..NewMessage::default()
            }
        })
        .collect();
    store.save_batch(account, &mails).unwrap();
}

fn env(name: &str) -> Env {
    let dir = std::env::temp_dir().join(format!("tg-act-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let fake = start_gmail(GmailOptions::default());
    drop(fake.stream);
    let writer = open_store(&dir);
    let account = writer.add_account(ADDRESS).unwrap();
    save(&writer, account, &fake.state);
    drop(writer);
    let screen =
        Store::open_screen(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap();
    let clock = Arc::new(ManualClock::new(START));
    let control = Control::new();
    control.set_writer();
    let mut env = Env {
        dir,
        state: fake.state,
        clock,
        control,
        net: Net::default(),
        screen,
        account,
        app: App::new(ADDRESS, true),
    };
    env.start_screen();
    env
}

impl Env {
    /// A new screen on the same database, as after a restart.
    fn start_screen(&mut self) {
        self.app = App::new(ADDRESS, true);
        self.app.set_clock(self.clock.clone());
        self.app.set_status(SyncStatus::UpToDate);
        self.app.set_width(120);
        let src = StoreSource {
            store: &self.screen,
            account_id: self.account,
        };
        self.app.refresh(&src);
        self.app.resize(30, &src);
    }

    fn sender(&self) -> Sending {
        let state = self.state.clone();
        let net = self.net.clone();
        let counter = ByteCounter::new();
        let counting = counter.clone();
        let connect: Box<dyn Fn() -> Connecting> = Box::new(move || {
            let (state, net, counter) = (state.clone(), net.clone(), counting.clone());
            Box::pin(async move {
                if net.offline.load(Ordering::SeqCst) {
                    return Err(ImapError::NoInternet);
                }
                net.logins.fetch_add(1, Ordering::SeqCst);
                if net.wrong_password.load(Ordering::SeqCst) {
                    return Err(ImapError::WrongPassword);
                }
                let stream = connect_again(&state, GmailOptions::default());
                let password = AppPassword::from_typed(SECRET).unwrap();
                login(Counted::new(stream, &counter), ADDRESS, &password).await
            })
        });
        Worker::new(
            open_store(&self.dir),
            self.account,
            Limits::default(),
            self.clock.clone(),
            counter,
            self.control.clone(),
            connect,
        )
    }

    fn input(&mut self, input: Input) {
        let src = StoreSource {
            store: &self.screen,
            account_id: self.account,
        };
        self.app.handle(input, Instant::now(), &src);
    }

    fn key(&mut self, code: KeyCode) {
        self.input(Input::Key(KeyEvent::new(code, KeyModifiers::NONE)));
    }

    fn char(&mut self, c: char) {
        self.key(KeyCode::Char(c));
    }

    fn click(&mut self, column: u16, row: u16) {
        self.input(Input::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }));
    }

    fn refresh(&mut self) {
        let src = StoreSource {
            store: &self.screen,
            account_id: self.account,
        };
        self.app.refresh(&src);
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

    /// Where `text` is on the screen.
    fn find(&self, text: &str) -> (u16, u16) {
        let screen = self.draw();
        for (y, line) in screen.lines().enumerate() {
            if let Some(at) = line.find(text) {
                return (line[..at].chars().count() as u16, y as u16);
            }
        }
        panic!("{text} is not on screen:\n{screen}");
    }

    /// The conversations of the list, newest first.
    fn listed(&self) -> Vec<u64> {
        (0..self.app.total())
            .map(|i| self.app.row(i).unwrap().gm_thrid)
            .collect()
    }

    fn marked(&self, thread: u64) -> bool {
        (0..self.app.total())
            .filter_map(|i| self.app.row(i))
            .any(|r| r.gm_thrid == thread && r.marker)
    }

    fn selected(&self) -> u64 {
        self.app.row(self.app.selected()).unwrap().gm_thrid
    }

    fn waiting(&self) -> u32 {
        self.screen.waiting_changes(self.account).unwrap().0
    }

    /// The changing commands the server got.
    fn changes(&self) -> Vec<String> {
        self.state
            .lock()
            .unwrap()
            .commands
            .iter()
            .filter(|c| c.starts_with("UID STORE") || c.starts_with("UID MOVE"))
            .cloned()
            .collect()
    }

    fn flags(&self, msg: u64) -> Vec<&'static str> {
        self.state.lock().unwrap().message(msg).flags.clone()
    }

    /// Lets the 5 seconds pass.
    fn wait_out(&self) {
        self.clock.advance(6);
    }

    async fn send(&mut self, sender: &mut Sending) {
        sender.tick().await;
        self.refresh();
    }

    async fn wait_and_send(&mut self, sender: &mut Sending) {
        self.wait_out();
        self.send(sender).await;
    }
}

#[tokio::test]
async fn actions_each_key_sends_the_right_command_for_the_right_messages() {
    let mut e = env("keys");
    let mut sender = e.sender();
    // A reply that is on Gmail and not saved here.
    e.state
        .lock()
        .unwrap()
        .messages
        .push(GmailMessage::simple(20, 1_000_020, ASKED));
    assert_eq!(e.listed(), [ASKED, OLD]);

    e.char('I');
    assert_eq!(e.app.hint.as_deref(), Some("Marked read. z to undo."));
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.changes(), ["UID STORE 11 +FLAGS (\\Seen)"]);

    // Some message is starred: all stars go.
    e.char('s');
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.changes()[1], "UID STORE 12 -FLAGS (\\Flagged)");
    // None is: the newest saved one gets it.
    e.char('s');
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.changes()[2], "UID STORE 12 +FLAGS (\\Flagged)");

    e.char('U');
    e.wait_and_send(&mut sender).await;
    assert_eq!(
        e.changes()[3..],
        [
            "UID STORE 11 -FLAGS (\\Seen)",
            "UID STORE 12 -FLAGS (\\Seen)"
        ]
    );

    e.char('e');
    assert_eq!(e.listed(), [OLD], "gone from the inbox at once");
    e.wait_and_send(&mut sender).await;
    assert_eq!(
        e.changes()[5..],
        [
            "UID STORE 11 -X-GM-LABELS (\\Inbox)",
            "UID STORE 12 -X-GM-LABELS (\\Inbox)"
        ]
    );
    assert!(!e.state.lock().unwrap().message(ASKED).in_inbox);
    assert_eq!(e.listed(), [OLD], "and still gone once sent");

    e.char('#');
    assert!(e.listed().is_empty());
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.changes()[7..], ["UID MOVE 10 \"[Gmail]/Bin\""]);
    assert_eq!(e.state.lock().unwrap().trash.len(), 1);
    let kept = open_store(&e.dir)
        .stored_message(e.account, OLD)
        .unwrap()
        .unwrap();
    assert!(kept.removed_at.is_some(), "marked, never deleted");
    assert_eq!(e.waiting(), 0);
    // Only saved messages were touched, over one connection.
    assert!(
        e.state
            .lock()
            .unwrap()
            .message(1_000_020)
            .flags
            .contains(&"\\Seen")
    );
    assert_eq!(e.net.logins.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn actions_archive_outside_the_inbox_and_keys_that_do_nothing() {
    let mut e = env("nothing");
    // The sidebar takes no changes.
    e.char('h');
    e.char('e');
    e.char('#');
    e.char('z');
    assert_eq!(e.waiting(), 0);
    e.char('l');
    // A key held down is one press.
    let mut repeat = KeyEvent::new(KeyCode::Char('#'), KeyModifiers::NONE);
    repeat.kind = KeyEventKind::Repeat;
    e.input(Input::Key(repeat));
    assert_eq!(e.waiting(), 0);
    e.char('z');
    assert_eq!(e.app.hint.as_deref(), Some("Nothing to undo."));
    e.char('e');
    e.char('e');
    e.char('e');
    assert!(e.listed().is_empty());
    assert_eq!(e.waiting(), 3, "the empty list takes no more");

    // All Mail: archiving what is not in the inbox.
    e.char('h');
    e.char('j');
    e.char('j');
    e.char('j');
    e.key(KeyCode::Enter);
    while e.listed().len() > 1 && e.selected() != SENT {
        e.char('j');
    }
    e.char('G');
    assert_eq!(e.selected(), SENT);
    e.char('e');
    assert_eq!(e.app.hint.as_deref(), Some("Not in the inbox."));
}

#[tokio::test]
async fn actions_z_undoes_within_5_seconds_newest_first() {
    let mut e = env("undo");
    let mut sender = e.sender();
    e.char('e');
    e.clock.advance(1);
    e.char('#');
    assert!(e.listed().is_empty());
    e.clock.advance(4);
    e.char('z');
    assert_eq!(e.app.hint.as_deref(), Some("Undone."));
    assert_eq!(e.listed(), [OLD]);
    assert_eq!(e.selected(), OLD, "selected again");
    e.char('z');
    assert_eq!(e.listed(), [ASKED, OLD]);
    assert_eq!(e.selected(), ASKED);
    e.char('z');
    assert_eq!(e.app.hint.as_deref(), Some("Nothing to undo."));
    e.wait_and_send(&mut sender).await;
    assert!(e.changes().is_empty());
    assert_eq!(
        e.net.logins.load(Ordering::SeqCst),
        0,
        "nothing due, no login"
    );

    // After the 5 seconds it cannot be undone.
    e.char('e');
    e.wait_out();
    e.char('z');
    assert_eq!(e.app.hint.as_deref(), Some("Nothing to undo."));
    assert_eq!(e.listed(), [OLD]);

    // The last of star then unstar wins, and z still brings the first back
    // while the second can be undone.
    e.send(&mut sender).await;
    e.char('s');
    e.char('s');
    e.char('z');
    assert!(e.app.row(0).unwrap().starred);
    e.char('z');
    assert!(!e.app.row(0).unwrap().starred);
}

#[tokio::test]
async fn actions_opening_marks_read_and_z_takes_it_back() {
    let mut e = env("open");
    let mut sender = e.sender();
    assert_eq!(e.app.row(0).unwrap().unread_count, 1);
    e.key(KeyCode::Enter);
    assert_eq!(e.app.row(0).unwrap().unread_count, 0);
    assert_eq!(e.app.hint.as_deref(), Some("Marked read. z to undo."));
    e.char('z');
    assert!(e.app.reader().is_some());
    assert_eq!(e.app.row(0).unwrap().unread_count, 1);
    e.char('u');
    e.key(KeyCode::Enter);
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.changes(), ["UID STORE 11 +FLAGS (\\Seen)"]);
    assert!(e.flags(ASKED).contains(&"\\Seen"));

    // A reply that arrives while it is open stays unread until opened again.
    open_store(&e.dir)
        .save_batch(
            e.account,
            &[NewMessage {
                gm_msgid: 1_000_030,
                gm_thrid: ASKED,
                labels: "\\Inbox".into(),
                internal_date: Some(START),
                body_text: "new".into(),
                ..NewMessage::default()
            }],
        )
        .unwrap();
    e.refresh();
    assert_eq!(e.app.row(0).unwrap().unread_count, 1);
    assert_eq!(e.waiting(), 0);
}

#[tokio::test]
async fn actions_from_the_reader_go_back_to_the_next_conversation() {
    for key in ['e', '#', 'U'] {
        let mut e = env(&format!("back-{}", key as u32));
        e.key(KeyCode::Enter);
        e.char(key);
        assert!(e.app.reader().is_none(), "{key}");
        assert_eq!(e.selected(), OLD, "{key}");
        if key == 'U' {
            assert_eq!(e.app.row(0).unwrap().unread_count, 2, "the row stays bold");
        }
    }
    // Star and read stay in the reader.
    let mut e = env("stay");
    e.key(KeyCode::Enter);
    e.char('s');
    e.char('I');
    assert!(e.app.reader().is_some());
    // Typing a link number takes no changes.
    let before = e.waiting();
    e.char('1');
    e.char('e');
    assert_eq!(e.waiting(), before);
}

#[tokio::test]
async fn actions_t_shows_quoted_text_and_z_does_not() {
    let mut e = env("quote");
    e.key(KeyCode::Enter);
    assert!(e.draw().contains("▸ quoted text"), "{}", e.draw());
    e.char('z');
    assert!(!e.draw().contains("▾ hide quoted text"));
    e.char('t');
    assert!(e.draw().contains("▾ hide quoted text"), "{}", e.draw());
    e.char('t');
    assert!(!e.draw().contains("▾ hide quoted text"));
    e.char('?');
    let help = e.draw();
    assert!(help.contains("t             show or hide quoted"), "{help}");
    assert!(help.contains("Press any key to close."), "{help}");
}

#[tokio::test]
async fn actions_a_click_stars_and_the_buttons_work() {
    let mut e = env("mouse");
    // The conversation is starred: a click on its star removes it.
    e.click(sidebar_width(), 0);
    assert!(!e.app.row(0).unwrap().starred);
    assert!(e.app.reader().is_none());
    e.click(sidebar_width(), 0);
    assert!(e.app.row(0).unwrap().starred);

    e.key(KeyCode::Enter);
    let (column, row) = e.find("[ Unread (Shift+U) ]");
    e.click(column, row);
    assert!(e.app.reader().is_none());
    assert_eq!(e.app.row(0).unwrap().unread_count, 2);

    e.char('g');
    e.key(KeyCode::Enter);
    let (column, row) = e.find("[ Archive (e) ]");
    e.click(column, row);
    assert_eq!(e.listed(), [OLD]);
    e.key(KeyCode::Enter);
    let (column, row) = e.find("[ Trash (#) ]");
    e.click(column, row);
    assert!(e.listed().is_empty());
}

fn sidebar_width() -> u16 {
    terminal_gmail::ui::sidebar::COLUMNS
}

#[tokio::test]
async fn actions_offline_then_reconnect_sends_all_in_order() {
    let mut e = env("offline");
    let mut sender = e.sender();
    e.net.offline.store(true, Ordering::SeqCst);
    e.char('I');
    e.char('e');
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.listed(), [OLD], "hidden while offline");
    assert!(!e.marked(OLD));
    assert_eq!(e.waiting(), 3);
    // Offline is not a refusal, however long.
    for _ in 0..10 {
        e.clock.advance(120);
        e.send(&mut sender).await;
    }
    assert_eq!(e.waiting(), 3);
    e.net.offline.store(false, Ordering::SeqCst);
    e.clock.advance(120);
    e.send(&mut sender).await;
    assert_eq!(
        e.changes(),
        [
            "UID STORE 11 +FLAGS (\\Seen)",
            "UID STORE 11 -X-GM-LABELS (\\Inbox)",
            "UID STORE 12 -X-GM-LABELS (\\Inbox)"
        ]
    );
    assert_eq!(e.waiting(), 0);
}

#[tokio::test]
async fn actions_survive_a_restart_and_are_sent_once() {
    let mut e = env("restart");
    e.char('e');
    // Quit inside the 5 seconds: the sender never ran.
    e.start_screen();
    assert_eq!(e.listed(), [OLD]);
    let mut sender = e.sender();
    e.wait_and_send(&mut sender).await;
    drop(sender);
    let mut again = e.sender();
    e.send(&mut again).await;
    assert_eq!(e.changes().len(), 2);
    assert_eq!(e.waiting(), 0);
}

#[tokio::test]
async fn actions_lost_reply_is_repeated_safely() {
    let mut e = env("lost");
    let mut sender = e.sender();
    e.state.lock().unwrap().lose_replies = 1;
    e.char('s');
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.waiting(), 1);
    e.clock.advance(60);
    e.send(&mut sender).await;
    assert_eq!(e.waiting(), 0);
    assert_eq!(e.changes().len(), 2);
    assert!(!e.flags(REPLY).contains(&"\\Flagged"));

    // A MOVE that happened and was not answered counts as done.
    e.state.lock().unwrap().lose_replies = 1;
    e.char('j');
    e.char('#');
    e.wait_and_send(&mut sender).await;
    e.clock.advance(60);
    e.send(&mut sender).await;
    assert_eq!(e.waiting(), 0);
    assert_eq!(e.listed(), [ASKED]);
    assert_eq!(e.state.lock().unwrap().trash.len(), 1);
}

#[tokio::test]
async fn actions_refused_changes_retry_get_the_marker_and_clear_on_accept() {
    for silent in [false, true] {
        let mut e = env(&format!("refused-{silent}"));
        let mut sender = e.sender();
        {
            let mut state = e.state.lock().unwrap();
            if silent {
                state.ignore_changes = vec![ASKED, REPLY];
            } else {
                state.refuse_changes = vec![ASKED, REPLY];
            }
        }
        // Two changes that are refused, and one that is not.
        e.char('e');
        e.char('s');
        e.wait_and_send(&mut sender).await;
        assert_eq!(e.listed(), [OLD], "{silent}");
        assert!(e.flags(OLD).contains(&"\\Flagged"), "others are still sent");
        assert_eq!(e.waiting(), 2);

        // Tried again after 5, 15, 30 and 60 seconds, not before.
        for (refusal, pause) in [(2, 5), (3, 15), (4, 30), (5, 60)] {
            assert!(!e.marked(ASKED));
            let tries = e.changes().len();
            e.clock.advance(pause - 1);
            e.send(&mut sender).await;
            assert_eq!(e.changes().len(), tries, "too soon before {refusal}");
            e.clock.advance(1);
            e.send(&mut sender).await;
            assert_eq!(e.changes().len(), tries + 2, "refusal {refusal}");
        }
        // The 5th refusal: back in the list, with the marker.
        assert_eq!(e.listed(), [ASKED, OLD]);
        assert!(e.marked(ASKED));
        assert!(e.draw().contains("!Sender"), "{}", e.draw());
        // A restart keeps the count, and it is never dropped.
        sender = e.sender();
        for _ in 0..5 {
            e.clock.advance(3_600);
            e.send(&mut sender).await;
        }
        assert_eq!(e.waiting(), 2);
        assert!(e.marked(ASKED));

        // `r` tries now; once Gmail takes it the marker goes.
        {
            let mut state = e.state.lock().unwrap();
            state.refuse_changes.clear();
            state.ignore_changes.clear();
        }
        e.control.retry_now();
        e.send(&mut sender).await;
        assert_eq!(e.waiting(), 0);
        assert_eq!(e.listed(), [OLD], "archived now");
        assert!(!e.state.lock().unwrap().message(ASKED).in_inbox);
    }
}

#[tokio::test]
async fn actions_z_gives_up_on_a_marked_change() {
    let mut e = env("giveup");
    let mut sender = e.sender();
    e.state.lock().unwrap().refuse_changes = vec![ASKED];
    e.char('I');
    e.wait_and_send(&mut sender).await;
    for _ in 0..4 {
        e.clock.advance(120);
        e.send(&mut sender).await;
    }
    // A stuck read shows the change and the marker.
    assert_eq!(e.app.row(0).unwrap().unread_count, 0);
    assert!(e.marked(ASKED));
    e.key(KeyCode::Enter);
    assert!(e.draw().contains("! Subject"), "{}", e.draw());
    e.char('z');
    assert_eq!(e.app.hint.as_deref(), Some("Change cancelled."));
    assert_eq!(e.waiting(), 0);
    assert_eq!(e.app.row(0).unwrap().unread_count, 1);
    assert!(!e.marked(ASKED));
}

#[tokio::test]
async fn actions_mail_trashed_or_deleted_elsewhere() {
    let mut e = env("elsewhere");
    let mut sender = e.sender();
    // Trashed elsewhere: it stays trashed. Deleted: the change is dropped.
    e.state.lock().unwrap().trash_message(OLD);
    e.char('j');
    e.char('#');
    e.wait_and_send(&mut sender).await;
    assert!(e.changes().is_empty());
    assert_eq!(e.waiting(), 0);
    assert_eq!(e.listed(), [ASKED]);
    e.state
        .lock()
        .unwrap()
        .messages
        .retain(|m| m.msg_id != REPLY);
    e.char('s');
    e.wait_and_send(&mut sender).await;
    assert!(e.changes().is_empty());
    assert_eq!(e.waiting(), 0);

    // A saved UID that is stale is looked up by the Gmail ID.
    e.state.lock().unwrap().by_uid(11).all_uid = 40;
    e.char('I');
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.changes(), ["UID STORE 40 +FLAGS (\\Seen)"]);
}

#[tokio::test]
async fn actions_a_sync_before_the_send_does_not_undo_the_screen() {
    let mut e = env("sync");
    e.char('e');
    e.char('s');
    // What Gmail still says.
    let row = |msg: u64, uid: u32, flags: i64| ServerRow {
        msgid: msg,
        thrid: ASKED,
        uid,
        flags,
        labels: "\\Inbox".into(),
    };
    open_store(&e.dir)
        .apply_server_rows(
            e.account,
            &[
                row(ASKED, 11, flag::ANSWERED),
                row(REPLY, 12, flag::SEEN | flag::FLAGGED),
            ],
        )
        .unwrap();
    e.refresh();
    assert_eq!(e.listed(), [OLD]);
    assert!(e.app.row(0).unwrap().starred);
}

#[tokio::test]
async fn actions_second_window_holds_and_the_writer_sends() {
    let mut e = env("second");
    e.app.set_can_send(false);
    e.char('e');
    assert_eq!(
        e.app.hint.as_deref(),
        Some("Can't send right now, saved for later.")
    );
    assert_eq!(e.listed(), [ASKED, OLD], "stays listed");
    assert!(e.marked(ASKED));
    // It holds no writer lock, so it sends nothing.
    e.control = Control::new();
    let mut idle = e.sender();
    e.wait_and_send(&mut idle).await;
    assert!(e.changes().is_empty());

    let seen = e.screen.data_version().unwrap();
    e.control.set_writer();
    let mut writer = e.sender();
    e.send(&mut writer).await;
    assert_ne!(e.screen.data_version().unwrap(), seen, "the screen notices");
    assert_eq!(e.changes().len(), 2);
    assert!(!e.marked(ASKED));
    assert_eq!(e.listed(), [OLD]);
}

#[tokio::test]
async fn actions_refused_password_brings_mail_back_and_stops_logging_in() {
    let mut e = env("password");
    let mut sender = e.sender();
    e.net.wrong_password.store(true, Ordering::SeqCst);
    e.char('e');
    assert_eq!(e.listed(), [OLD]);
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.listed(), [ASKED, OLD]);
    assert!(e.marked(ASKED));
    for _ in 0..5 {
        e.clock.advance(3_600);
        e.send(&mut sender).await;
    }
    assert_eq!(e.net.logins.load(Ordering::SeqCst), 1);
}

/// Names as `LIST` writes them, and as they are stored.
const LABELS: [(&str, &str); 6] = [
    ("Two words", "Two words"),
    ("Say \\\"hi\\\"", "Say \"hi\""),
    ("back\\\\slash", "back\\slash"),
    ("Tom &- Jerry", "Tom &- Jerry"),
    ("&BicGMQYvBkg-", "&BicGMQYvBkg-"),
    ("Work/Old", "Work/Old"),
];

/// Puts the labels on the server and in the saved list.
fn add_labels(e: &mut Env) {
    e.state.lock().unwrap().labels = LABELS
        .iter()
        .map(|(listed, _)| ("\\HasNoChildren", *listed))
        .collect();
    let saved: Vec<Label> = LABELS
        .iter()
        .map(|(_, name)| Label {
            name: (*name).into(),
            delimiter: "/".into(),
            selectable: true,
        })
        .collect();
    let writer = open_store(&e.dir);
    writer.save_label_list(e.account, &saved).unwrap();
    drop(writer);
    e.refresh();
}

/// Opens the picker, filters, ticks the first match and applies.
fn tick(e: &mut Env, filter: &str) {
    e.char('l');
    filter.chars().for_each(|c| e.char(c));
    e.char(' ');
    e.key(KeyCode::Enter);
}

fn in_label(e: &Env, name: &str) -> usize {
    e.screen
        .view_count(e.account, &View::Label(name.into()))
        .unwrap()
}

#[tokio::test]
async fn actions_spam_moves_the_whole_conversation_and_z_takes_it_back() {
    let mut e = env("spam");
    let mut sender = e.sender();
    e.char('!');
    assert_eq!(e.listed(), [OLD]);
    assert_eq!(e.app.hint.as_deref(), Some("Reported as spam. z to undo."));
    e.char('z');
    assert_eq!(e.listed(), [ASKED, OLD]);
    e.wait_and_send(&mut sender).await;
    assert!(e.changes().is_empty());

    // From the reader: back to the list, on the next conversation.
    e.key(KeyCode::Enter);
    e.char('!');
    assert!(e.app.reader().is_none());
    assert_eq!(e.selected(), OLD);
    e.wait_and_send(&mut sender).await;
    let moves: Vec<String> = e
        .changes()
        .into_iter()
        .filter(|c| c.starts_with("UID MOVE"))
        .collect();
    assert_eq!(
        moves,
        [
            "UID MOVE 11 \"[Gmail]/Spam\"",
            "UID MOVE 12 \"[Gmail]/Spam\""
        ]
    );
    assert_eq!(e.waiting(), 0);
    assert_eq!(e.listed(), [OLD]);
}

#[tokio::test]
async fn actions_spam_lost_reply_no_folder_and_mail_gone() {
    let mut e = env("spam-trouble");
    let mut sender = e.sender();
    e.state.lock().unwrap().hide_junk = true;
    e.char('!');
    for _ in 0..6 {
        e.wait_and_send(&mut sender).await;
        e.clock.advance(3_600);
    }
    assert!(e.changes().is_empty());
    assert_eq!(e.listed(), [ASKED, OLD], "back, with the marker");
    assert!(e.marked(ASKED));

    e.state.lock().unwrap().hide_junk = false;
    e.state.lock().unwrap().lose_replies = 1;
    e.control.retry_now();
    let mut sender = e.sender();
    e.send(&mut sender).await;
    e.clock.advance(120);
    e.send(&mut sender).await;
    assert_eq!(e.waiting(), 0);
    assert_eq!(e.listed(), [OLD]);

    // A refused move is kept and tried again.
    e.state.lock().unwrap().refuse_changes = vec![OLD];
    e.char('!');
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.waiting(), 1);
    e.state.lock().unwrap().refuse_changes.clear();
    e.char('z');
    assert_eq!(e.waiting(), 1, "too late to undo, not marked yet");

    // Already gone from All Mail: nothing to send.
    let sent = e.changes().len();
    e.state.lock().unwrap().trash_message(OLD);
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.changes().len(), sent);
    assert_eq!(e.waiting(), 0);
}

#[tokio::test]
async fn actions_labels_with_awkward_names_are_added_and_removed() {
    let mut e = env("names");
    add_labels(&mut e);
    let mut sender = e.sender();
    for (listed, name) in LABELS {
        let filter: String = terminal_gmail::store::labels::display_name(name)
            .chars()
            .take_while(|c| *c != ' ')
            .collect();
        tick(&mut e, &filter);
        assert_eq!(e.app.hint.as_deref(), Some("Label added. z to undo."));
        assert_eq!(in_label(&e, name), 1, "shown before it is sent: {name}");
        e.wait_and_send(&mut sender).await;
        assert_eq!(e.waiting(), 0, "{name}");
        let quoted = format!("\"{listed}\"");
        assert_eq!(
            e.changes().last().unwrap(),
            &format!("UID STORE 12 +X-GM-LABELS ({quoted})")
        );
        assert_eq!(in_label(&e, name), 1, "{name}");

        tick(&mut e, &filter);
        assert_eq!(e.app.hint.as_deref(), Some("Label removed. z to undo."));
        assert_eq!(in_label(&e, name), 0, "{name}");
        e.wait_and_send(&mut sender).await;
        assert_eq!(e.waiting(), 0, "{name}");
        for msg in [ASKED, REPLY] {
            let state = e.state.lock().unwrap();
            assert!(!state.message(msg).extra_labels.contains(&quoted.as_str()));
        }
    }
}

#[tokio::test]
async fn actions_labels_undo_takes_one_step_and_keeps_other_labels() {
    let mut e = env("undo-labels");
    add_labels(&mut e);
    let mut sender = e.sender();
    // Two steps; the second is undone, the first stays.
    tick(&mut e, "Two");
    tick(&mut e, "Work");
    e.char('z');
    assert_eq!(
        (in_label(&e, "Two words"), in_label(&e, "Work/Old")),
        (1, 0)
    );
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.changes().len(), 2, "Two words, on two messages");

    // Two labels ticked together are one step.
    e.char('l');
    "Work".chars().for_each(|c| e.char(c));
    e.char(' ');
    for _ in 0..4 {
        e.key(KeyCode::Backspace);
    }
    "Tom".chars().for_each(|c| e.char(c));
    e.char(' ');
    e.key(KeyCode::Enter);
    assert_eq!(e.app.hint.as_deref(), Some("Labels changed. z to undo."));
    assert_eq!(e.waiting(), 4);
    e.char('z');
    assert_eq!(e.waiting(), 0);
    assert_eq!(in_label(&e, "Two words"), 1);

    // Esc and an unchanged tick send nothing.
    e.char('l');
    e.char(' ');
    e.key(KeyCode::Esc);
    e.char('l');
    e.char(' ');
    e.char(' ');
    e.key(KeyCode::Enter);
    assert_eq!(e.waiting(), 0);
}

#[tokio::test]
async fn actions_labels_offline_and_restart_send_once() {
    let mut e = env("labels-offline");
    add_labels(&mut e);
    let mut sender = e.sender();
    e.net.offline.store(true, Ordering::SeqCst);
    tick(&mut e, "Work");
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.waiting(), 2);
    e.start_screen();
    assert_eq!(in_label(&e, "Work/Old"), 1);
    e.net.offline.store(false, Ordering::SeqCst);
    let mut again = e.sender();
    e.send(&mut again).await;
    e.send(&mut again).await;
    assert_eq!(e.changes().len(), 2);
    assert_eq!(e.waiting(), 0);
}

#[tokio::test]
async fn actions_labels_deleted_or_renamed_show_an_error_and_send_nothing() {
    let mut e = env("deleted");
    add_labels(&mut e);
    let mut sender = e.sender();
    tick(&mut e, "Work");
    e.state.lock().unwrap().labels = vec![("\\HasNoChildren", "Work/New")];
    e.wait_and_send(&mut sender).await;
    assert!(e.changes().is_empty());
    assert_eq!(in_label(&e, "Work/Old"), 0);
    assert!(!e.marked(ASKED));
    let screen = e.draw();
    assert!(screen.contains("Label error"), "{screen}");
    assert!(screen.contains("Work/Old"), "{screen}");
    assert!(screen.contains("1 conversation:"), "{screen}");

    // It survives a restart, and takes the keys until dismissed.
    e.start_screen();
    assert!(e.draw().contains("Label error"));
    e.char('e');
    e.char('z');
    assert_eq!(e.listed(), [ASKED, OLD]);
    assert!(e.draw().contains("Label error"));
    e.key(KeyCode::Enter);
    assert!(!e.draw().contains("Label error"));
    assert_eq!(e.waiting(), 0);

    // Taking away a label that has been deleted says so too.
    add_labels(&mut e);
    tick(&mut e, "Work");
    let mut sender = e.sender();
    e.wait_and_send(&mut sender).await;
    let sent = e.changes().len();
    tick(&mut e, "Work");
    e.state.lock().unwrap().labels.clear();
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.changes().len(), sent);
    assert!(e.draw().contains("Not removed from 1"), "{}", e.draw());
    assert_eq!(in_label(&e, "Work/Old"), 1, "as Gmail had it");
    let (x, y) = e.find("Press Enter or Esc.");
    e.click(x, y);
    assert!(e.app.failed().is_none());
}

#[tokio::test]
async fn actions_labels_wait_when_the_list_is_refused() {
    let mut e = env("list-refused");
    add_labels(&mut e);
    let mut sender = e.sender();
    tick(&mut e, "Work");
    e.state.lock().unwrap().refuse_list = true;
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.waiting(), 2);
    assert!(e.app.failed().is_none());
    e.state.lock().unwrap().refuse_list = false;
    e.clock.advance(120);
    e.send(&mut sender).await;
    assert_eq!(e.waiting(), 0);
    assert_eq!(e.changes().len(), 2);
}

#[tokio::test]
async fn actions_labels_picker_and_buttons_work_with_the_mouse() {
    let mut e = env("mouse-labels");
    add_labels(&mut e);
    e.key(KeyCode::Enter);
    let (x, y) = e.find("[ Labels (l) ]");
    e.click(x + 2, y);
    assert!(e.app.picker().is_some(), "{}", e.draw());
    // Letters filter, `q` too.
    e.char('q');
    assert!(e.draw().contains("No label matches."), "{}", e.draw());
    e.key(KeyCode::Backspace);
    let (x, y) = e.find("[ ] Work/Old");
    e.click(x + 1, y);
    assert!(e.draw().contains("[x] Work/Old"), "{}", e.draw());
    let (x, y) = e.find("[ Apply ]");
    e.click(x + 2, y);
    assert!(e.app.picker().is_none());
    assert!(e.app.reader().is_some(), "labelling stays in the reader");
    assert_eq!(in_label(&e, "Work/Old"), 1);

    // Some messages with it: a dash, and a tick adds only to the others.
    e.char('l');
    assert!(e.draw().contains("[x] Work/Old"));
    let (x, y) = e.find("[ Cancel ]");
    e.click(x + 2, y);
    assert!(e.app.picker().is_none());

    // A small screen is cut, not crashed.
    e.char('l');
    for (width, height) in [(40, 10), (20, 5), (12, 3), (1, 1)] {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        e.app.set_width(width);
        list::render(&e.app, area, &mut buf, START, Zone::Local);
    }
    e.app.set_width(120);
    e.key(KeyCode::Esc);

    let (x, y) = e.find("[ Spam (!) ]");
    e.click(x + 2, y);
    assert_eq!(e.listed(), [OLD]);
}

#[tokio::test]
async fn actions_labels_none_to_give() {
    let mut e = env("no-labels");
    e.char('l');
    assert!(e.app.picker().is_none());
    assert_eq!(
        e.app.hint.as_deref(),
        Some("No labels. Make them in Gmail on the web.")
    );
}
