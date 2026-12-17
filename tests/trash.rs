//! Step 14b: the Trash view and restore. Every test name starts with `trash_`,
//! so `cargo test trash` runs them all (and the migration tests in the library).
//! The server is the fake (its Trash is marked GUESS), the clock is moved by
//! hand, and no real mailbox or database is used.

mod fake_imap;

use std::fs;
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use async_imap::Session;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use fake_imap::{FakePart, GmailOptions, GmailState, connect_again, start_gmail};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use terminal_gmail::imap::ImapError;
use terminal_gmail::imap::connect::{ByteCounter, Counted, login};
use terminal_gmail::secrets::{AppPassword, key_from_passphrase};
use terminal_gmail::store::Store;
use terminal_gmail::store::labels::Label;
use terminal_gmail::store::messages::{NewMessage, body_state, flag};
use terminal_gmail::store::queue::{Change, Done};
use terminal_gmail::store::threads::View;
use terminal_gmail::sync::actions::Worker as Sender;
use terminal_gmail::sync::budget::{Budget, Limits, ManualClock};
use terminal_gmail::sync::runner::{Control, SyncStatus};
use terminal_gmail::sync::trash::{Event as TrashEvent, Worker as Reader};
use terminal_gmail::sync::{Pacing, PassSummary, Reconnect, initial_sync, run_pass};
use terminal_gmail::ui::app::{Action, App, Input, RowSource, StoreSource};
use terminal_gmail::ui::list::{self, Zone};
use terminal_gmail::ui::trash::{MORE, TrashSource};
use tokio::io::DuplexStream;

const ADDRESS: &str = "someone@example.test";
const SECRET: &str = "zqxjvkwpmbtnrhgf";
const START: i64 = 1_796_000_000;

/// The fake's mail: 10 (read, inbox), the conversation of 11 (unread, inbox)
/// and 12 (read, starred, inbox), and 13 (sent, not in the inbox).
const OLD: u64 = 1_000_010;
const ASKED: u64 = 1_000_011;
const REPLY: u64 = 1_000_012;

type TestStream = Counted<DuplexStream>;
type Connecting = Pin<Box<dyn Future<Output = Result<Session<TestStream>, ImapError>> + Send>>;
type Sending = Sender<TestStream, Box<dyn Fn() -> Connecting>>;
type Reading = Reader<TestStream, Box<dyn Fn() -> Connecting>>;

#[derive(Clone, Default)]
struct Net {
    offline: Arc<AtomicBool>,
    logins: Arc<AtomicU32>,
}

struct Env {
    dir: PathBuf,
    state: Arc<Mutex<GmailState>>,
    clock: Arc<ManualClock>,
    control: Control,
    net: Net,
    limits: Limits,
    screen: Store,
    writer: Store,
    account: i64,
    app: App,
    /// Restores the sender says have ended.
    restored: Arc<Mutex<Vec<u64>>>,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn open_store(dir: &std::path::Path) -> Store {
    Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap()
}

fn password() -> AppPassword {
    AppPassword::from_typed(SECRET).unwrap()
}

/// A message as a sync would have saved it, from the fake's.
fn saved(m: &fake_imap::GmailMessage) -> NewMessage {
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
        internal_date: Some(START - 10_000 + (m.msg_id % 1000) as i64),
        subject: format!("Subject {}", m.msg_id),
        from_addr: "Sender <sender@example.test>".into(),
        body_text: format!("Body of {}\n", m.msg_id),
        body_state: body_state::COMPLETE,
        ..NewMessage::default()
    }
}

fn base_env(
    name: &str,
    dir: PathBuf,
    state: Arc<Mutex<GmailState>>,
    writer: Store,
    account: i64,
) -> Env {
    let _ = name;
    let screen =
        Store::open_screen(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap();
    let control = Control::new();
    control.set_writer();
    let mut env = Env {
        dir,
        state,
        clock: Arc::new(ManualClock::new(START)),
        control,
        net: Net::default(),
        limits: Limits::default(),
        screen,
        writer,
        account,
        app: App::new(ADDRESS, true),
        restored: Arc::new(Mutex::new(Vec::new())),
    };
    env.start_screen();
    env
}

fn fresh_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tg-trash-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// The fake's four messages saved in the database, as after a sync.
fn env(name: &str) -> Env {
    let dir = fresh_dir(name);
    let fake = start_gmail(GmailOptions::default());
    drop(fake.stream);
    let writer = open_store(&dir);
    let account = writer.add_account(ADDRESS).unwrap();
    let mails: Vec<NewMessage> = fake
        .state
        .lock()
        .unwrap()
        .messages
        .iter()
        .map(saved)
        .collect();
    writer.save_batch(account, &mails).unwrap();
    base_env(name, dir, fake.state, writer, account)
}

fn pacing<'a>(
    store: &'a Store,
    account: i64,
    limits: &Limits,
    clock: &Arc<ManualClock>,
    counter: &ByteCounter,
) -> Pacing<'a, TestStream> {
    Pacing::new(
        Budget::new(store, account, limits.clone(), clock.clone()),
        counter.clone(),
        |_| {},
        || -> Reconnect<'a, TestStream> { Box::pin(async { None }) },
    )
}

/// The first download and the baseline pass are done by the real sync code.
async fn synced(name: &str) -> Env {
    let dir = fresh_dir(name);
    let writer = open_store(&dir);
    let account = writer.ensure_account(ADDRESS).unwrap();
    let fake = start_gmail(GmailOptions::default());
    let counter = ByteCounter::new();
    let mut session = login(Counted::new(fake.stream, &counter), ADDRESS, &password())
        .await
        .unwrap();
    let clock = Arc::new(ManualClock::new(START));
    let limits = Limits::default();
    {
        let mut p = pacing(&writer, account, &limits, &clock, &counter);
        initial_sync(&mut session, &writer, account, &mut p, &mut |_| {})
            .await
            .unwrap();
        let mut p = pacing(&writer, account, &limits, &clock, &counter);
        run_pass(&mut session, &writer, account, &mut p, true)
            .await
            .unwrap();
    }
    let mut e = base_env(name, dir, fake.state, writer, account);
    e.clock = clock;
    e.start_screen();
    e
}

impl Env {
    fn start_screen(&mut self) {
        self.app = App::new(ADDRESS, true);
        self.app.set_clock(self.clock.clone());
        self.app.set_status(SyncStatus::UpToDate);
        self.app.set_width(120);
        self.with_src(|app, src| {
            app.refresh(src);
            app.resize(30, src);
        });
    }

    /// Runs `f` with the source the screen uses: the database, and the Trash
    /// list while Trash is open.
    fn with_src<R>(&mut self, f: impl FnOnce(&mut App, &dyn RowSource) -> R) -> R {
        let trash = self.app.trash();
        let base = StoreSource {
            store: &self.screen,
            account_id: self.account,
        };
        let src = TrashSource::new(&base, trash);
        f(&mut self.app, &src)
    }

    fn connector(&self, counter: &ByteCounter) -> Box<dyn Fn() -> Connecting> {
        let state = self.state.clone();
        let net = self.net.clone();
        let counter = counter.clone();
        Box::new(move || {
            let (state, net, counter) = (state.clone(), net.clone(), counter.clone());
            Box::pin(async move {
                if net.offline.load(Ordering::SeqCst) {
                    return Err(ImapError::NoInternet);
                }
                net.logins.fetch_add(1, Ordering::SeqCst);
                let stream = connect_again(&state, GmailOptions::default());
                login(Counted::new(stream, &counter), ADDRESS, &password()).await
            })
        })
    }

    fn sender(&self) -> Sending {
        let counter = ByteCounter::new();
        let mut sender = Sender::new(
            open_store(&self.dir),
            self.account,
            Limits::default(),
            self.clock.clone(),
            counter.clone(),
            self.control.clone(),
            self.connector(&counter),
        );
        let restored = self.restored.clone();
        sender.report_restored(move |id| restored.lock().unwrap().push(id));
        sender
    }

    fn reader(&self) -> Reading {
        let counter = ByteCounter::new();
        Reader::new(
            open_store(&self.dir),
            self.account,
            self.limits.clone(),
            self.clock.clone(),
            counter.clone(),
            self.connector(&counter),
        )
    }

    fn input(&mut self, input: Input) -> Action {
        self.with_src(|app, src| app.handle(input, Instant::now(), src))
    }

    fn key(&mut self, code: KeyCode) -> Action {
        self.input(Input::Key(KeyEvent::new(code, KeyModifiers::NONE)))
    }

    fn char(&mut self, c: char) -> Action {
        self.key(KeyCode::Char(c))
    }

    fn refresh(&mut self) {
        self.with_src(|app, src| app.refresh(src));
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

    /// The conversations of the list, newest first.
    fn listed(&mut self) -> Vec<u64> {
        let view = self.app.view().clone();
        self.with_src(|_, src| src.page(&view, 0, 100_000))
            .unwrap()
            .iter()
            .map(|r| r.gm_thrid)
            .collect()
    }

    fn waiting(&self) -> u32 {
        self.screen.waiting_changes(self.account).unwrap().0
    }

    fn commands(&self) -> Vec<String> {
        self.state.lock().unwrap().commands.clone()
    }

    /// The moves to the Inbox the server got.
    fn moves_to_inbox(&self) -> usize {
        self.commands()
            .iter()
            .filter(|c| c.starts_with("UID MOVE") && c.ends_with("\"INBOX\""))
            .count()
    }

    fn in_inbox(&self, id: u64) -> bool {
        let st = self.state.lock().unwrap();
        st.messages.iter().any(|m| m.msg_id == id && m.in_inbox)
    }

    /// Adds mail to the fake's Trash.
    fn trashed(&self, id: u64, thread: u64, minutes: u32) {
        self.state.lock().unwrap().add_trashed(id, thread, minutes);
    }

    /// Takes every request the screen has for the Trash thread, answers them
    /// all, and hands the answers back unread.
    async fn answers(&mut self, reader: &mut Reading) -> Vec<TrashEvent> {
        let mut events = Vec::new();
        for request in self.app.take_trash_requests() {
            reader.handle(&request, &mut |e| events.push(e)).await;
        }
        events
    }

    /// The Trash thread and the screen talk until nothing is left to ask.
    async fn pump(&mut self, reader: &mut Reading) {
        loop {
            let events = self.answers(reader).await;
            if events.is_empty() {
                break;
            }
            for event in events {
                self.with_src(|app, src| app.on_trash(event, src));
            }
        }
        self.refresh();
    }

    /// Opens a view from the sidebar.
    fn go_to(&mut self, name: &str) {
        self.char('h');
        self.char('g');
        for _ in 0..self.app.side_entries().len() {
            if self.app.side_entries()[self.app.cursor()].text == name {
                self.key(KeyCode::Enter);
                return;
            }
            self.char('j');
        }
        panic!("there is no {name} in the sidebar");
    }

    /// Opens Trash from the sidebar and waits for it to load.
    async fn open_trash(&mut self, reader: &mut Reading) {
        self.go_to("Trash");
        self.pump(reader).await;
    }

    /// Puts the selection on this conversation.
    fn select(&mut self, thread: u64) {
        self.char('g');
        for _ in 0..self.app.total() {
            if self.app.row(self.app.selected()).unwrap().gm_thrid == thread {
                return;
            }
            self.char('j');
        }
        panic!("conversation {thread} is not listed: {:?}", self.listed());
    }

    /// The sender runs, tells the screen what it restored, the screen reads.
    async fn send(&mut self, sender: &mut Sending) {
        sender.tick().await;
        let ids: Vec<u64> = std::mem::take(&mut *self.restored.lock().unwrap());
        for id in ids {
            self.with_src(|app, src| app.on_restored(id, src));
        }
        self.refresh();
    }

    async fn wait_and_send(&mut self, sender: &mut Sending) {
        self.clock.advance(6);
        self.send(sender).await;
    }

    /// A catch-up pass of the real sync, with a full ID check.
    async fn sync(&mut self) -> PassSummary {
        let stream = connect_again(&self.state, GmailOptions::default());
        let counter = ByteCounter::new();
        let mut session = login(Counted::new(stream, &counter), ADDRESS, &password())
            .await
            .unwrap();
        let done = {
            let mut p = pacing(
                &self.writer,
                self.account,
                &self.limits,
                &self.clock,
                &counter,
            );
            run_pass(&mut session, &self.writer, self.account, &mut p, true)
                .await
                .unwrap()
        };
        self.refresh();
        done
    }

    /// Body sections the server was asked for so far.
    fn sections(&self) -> usize {
        self.state.lock().unwrap().sections_fetched.len()
    }

    /// What is stored about the mail, written out, to show nothing changed.
    fn database(&self, ids: &[u64]) -> String {
        let mut out = String::new();
        for id in ids {
            out.push_str(&format!(
                "{:?} {:?}\n",
                self.writer.stored_message(self.account, *id).unwrap(),
                self.writer.attachments(self.account, *id).unwrap()
            ));
        }
        let mut stored: Vec<_> = self
            .writer
            .stored_ids(self.account)
            .unwrap()
            .into_iter()
            .collect();
        stored.sort();
        out.push_str(&format!("{stored:?}\n"));
        for view in [View::Inbox(None), View::AllMail, View::Starred, View::Sent] {
            out.push_str(&format!(
                "{:?}\n",
                self.writer.view_page(self.account, &view, 0, 1000).unwrap()
            ));
        }
        out
    }

    /// Files in the data folder: nothing from Trash may be written there.
    fn files(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|n| !n.starts_with("mail.db"))
            .collect();
        names.sort();
        names
    }
}

fn label(name: &str) -> Label {
    Label {
        name: name.into(),
        delimiter: "/".into(),
        selectable: true,
    }
}

/// The changes in the queue, oldest first, taken out as a sender would.
fn drain(store: &Store, account: i64, now: i64) -> Vec<(u64, Change)> {
    let mut out = Vec::new();
    while let Some(next) = store.next_change(account, now).unwrap() {
        out.push((next.msgid, next.change.clone()));
        store
            .finish_change(account, &next, &Done::Gone, now)
            .unwrap();
    }
    out
}

// ---- opening, listing, reading ---------------------------------------------

/// T1, T5
#[tokio::test]
async fn trash_sidebar_has_trash_and_opens_it_and_rows_show_sender_subject_and_date() {
    let mut e = env("t1");
    let mut reader = e.reader();
    e.trashed(3_000_001, 3_000_001, 100);
    e.trashed(3_000_002, 3_000_002, 200);
    let entries: Vec<&str> = e
        .app
        .side_entries()
        .iter()
        .map(|s| s.text.as_str())
        .collect();
    assert_eq!(entries[3..5], ["All Mail", "Trash"]);
    e.open_trash(&mut reader).await;
    assert_eq!(e.app.view(), &View::Trash);
    assert_eq!(e.listed(), [3_000_002, 3_000_001], "newest first");
    let screen = e.draw();
    assert!(screen.contains("Subject 3000002"), "{screen}");
    assert!(screen.contains("Sender"), "{screen}");
    // Minute 200 of the fake's month is 03:20 on the 1st, UTC.
    let sent = chrono::NaiveDate::from_ymd_opt(2026, 11, 1)
        .unwrap()
        .and_hms_opt(3, 20, 0)
        .unwrap()
        .and_utc()
        .timestamp();
    let date = list::format_date(sent, START, true, Zone::Local);
    assert!(screen.contains(&date), "the date {date}: {screen}");
    // Leaving drops it.
    e.key(KeyCode::Esc);
    assert_eq!(
        e.app.view(),
        &View::Inbox(Some(terminal_gmail::store::labels::Category::Primary))
    );
    assert!(e.draw().contains("Subject 1000010"));
}

/// T2
#[tokio::test]
async fn trash_folder_is_found_by_its_marker_not_its_name() {
    let mut e = env("t2");
    let mut reader = e.reader();
    e.state.lock().unwrap().trash_name = "[Gmail]/Papierkorb";
    e.trashed(3_000_001, 3_000_001, 100);
    e.open_trash(&mut reader).await;
    assert_eq!(e.listed(), [3_000_001]);
    // Hidden over IMAP: the screen says what to turn on.
    e.state.lock().unwrap().hide_trash = true;
    e.char('r');
    e.pump(&mut reader).await;
    let screen = e.draw();
    assert!(screen.contains("Show in IMAP"), "{screen}");
    assert!(e.listed().is_empty());
}

/// T3
#[tokio::test]
async fn trash_offline_says_so_and_r_tries_again() {
    let mut e = env("t3");
    let mut reader = e.reader();
    e.trashed(3_000_001, 3_000_001, 100);
    e.net.offline.store(true, Ordering::SeqCst);
    e.open_trash(&mut reader).await;
    assert!(e.draw().contains("No connection to Gmail"), "{}", e.draw());
    e.net.offline.store(false, Ordering::SeqCst);
    e.char('r');
    assert!(e.draw().contains("Loading Trash..."));
    e.pump(&mut reader).await;
    assert_eq!(e.listed(), [3_000_001]);
}

/// T4: nothing from Trash reaches the database or the disk.
#[tokio::test]
async fn trash_listing_and_reading_change_nothing_saved() {
    let mut e = env("t4");
    let mut sender = e.sender();
    let mut reader = e.reader();
    // A stored message that is in Trash now, with an attachment and no saved
    // list of it.
    e.state
        .lock()
        .unwrap()
        .messages
        .iter_mut()
        .find(|m| m.msg_id == OLD)
        .unwrap()
        .parts
        .push(FakePart::attachment("report.pdf", 400));
    e.select(OLD);
    e.char('#');
    e.wait_and_send(&mut sender).await;
    assert!(e.state.lock().unwrap().is_trashed(OLD));
    e.trashed(3_000_001, 3_000_001, 100);
    let ids = [OLD, ASKED, REPLY, 1_000_013, 3_000_001];
    let before = e.database(&ids);
    let files = e.files();
    assert!(before.contains("removed_at: Some"), "{before}");
    e.open_trash(&mut reader).await;
    assert_eq!(e.listed().len(), 2);
    for thread in e.listed() {
        e.select(thread);
        e.key(KeyCode::Enter);
        e.pump(&mut reader).await;
        for key in ['o', 'n', 'p', 'a'] {
            e.char(key);
        }
        e.key(KeyCode::Esc);
    }
    e.char('r');
    e.pump(&mut reader).await;
    e.key(KeyCode::Esc);
    assert_eq!(e.database(&ids), before);
    assert_eq!(e.files(), files);
    assert_eq!(e.waiting(), 0);
}

/// T6
#[tokio::test]
async fn trash_reading_uses_examine_and_peek_queues_nothing_and_stays_unread() {
    let mut e = env("t6");
    let mut reader = e.reader();
    e.trashed(3_000_001, 3_000_001, 100);
    e.state.lock().unwrap().trashed(3_000_001).flags = Vec::new();
    e.open_trash(&mut reader).await;
    e.key(KeyCode::Enter);
    e.pump(&mut reader).await;
    assert!(e.draw().contains("Body of 3000001"), "{}", e.draw());
    assert_eq!(e.waiting(), 0, "nothing queued, not even a read");
    let st = e.state.lock().unwrap();
    assert_eq!(st.non_peek_fetches, 0);
    assert!(!st.sections_fetched.is_empty());
    assert!(
        st.trash.iter().all(|m| m.flags.is_empty()),
        "still unread on the server"
    );
    assert!(
        st.commands
            .iter()
            .any(|c| c.starts_with("EXAMINE \"[Gmail]/Bin\""))
    );
    assert!(
        st.commands
            .iter()
            .all(|c| !c.starts_with("SELECT \"[Gmail]/Bin\""))
    );
    assert!(st.trash_writes.is_empty());
}

// ---- restore ------------------------------------------------------------------

/// T7
#[tokio::test]
async fn trash_restore_is_held_five_seconds_then_the_message_is_in_the_inbox() {
    for adds in [true, false] {
        let mut e = env(&format!("t7-{adds}"));
        let mut sender = e.sender();
        let mut reader = e.reader();
        e.state.lock().unwrap().move_adds_inbox = adds;
        e.trashed(3_000_001, 3_000_001, 100);
        e.open_trash(&mut reader).await;
        e.char('m');
        assert_eq!(e.app.hint.as_deref(), Some("Restored to Inbox. z to undo."));
        assert!(e.listed().is_empty(), "gone from the list at once");
        e.clock.advance(4);
        e.send(&mut sender).await;
        assert!(e.state.lock().unwrap().is_trashed(3_000_001), "still held");
        e.clock.advance(2);
        e.send(&mut sender).await;
        assert!(!e.state.lock().unwrap().is_trashed(3_000_001));
        assert!(e.in_inbox(3_000_001), "adds: {adds}");
        assert_eq!(e.waiting(), 0);
        assert!(e.listed().is_empty());
        let commands = e.commands();
        let at = |what: &str| commands.iter().position(|c| c.starts_with(what)).unwrap();
        // Searched by ID in Trash first, then moved, then back in All Mail.
        assert!(at("SELECT \"[Gmail]/Bin\"") < at("UID SEARCH X-GM-MSGID 3000001"));
        assert!(at("UID SEARCH X-GM-MSGID 3000001") < at("UID MOVE"));
        assert!(
            commands
                .iter()
                .skip(at("UID MOVE"))
                .any(|c| c.starts_with("SELECT \"[Gmail]/All Mail\""))
        );
        let stores = commands
            .iter()
            .filter(|c| c.starts_with("UID STORE"))
            .count();
        assert_eq!(
            stores,
            usize::from(!adds),
            "the label is added only when needed"
        );
        assert!(e.state.lock().unwrap().trash_writes.is_empty());
    }
}

/// T8
#[tokio::test]
async fn trash_z_before_sending_brings_the_row_back_and_after_sending_it_stays_gone() {
    let mut e = env("t8");
    let mut sender = e.sender();
    let mut reader = e.reader();
    e.trashed(3_000_001, 3_000_001, 100);
    e.open_trash(&mut reader).await;
    e.char('m');
    assert!(e.listed().is_empty());
    e.char('z');
    assert_eq!(e.app.hint.as_deref(), Some("Undone."));
    assert_eq!(e.listed(), [3_000_001]);
    assert_eq!(e.waiting(), 0);
    e.wait_and_send(&mut sender).await;
    assert!(
        e.state.lock().unwrap().is_trashed(3_000_001),
        "nothing was sent"
    );
    assert_eq!(e.moves_to_inbox(), 0);

    e.char('m');
    e.wait_and_send(&mut sender).await;
    assert!(e.listed().is_empty());
    e.char('z');
    assert_eq!(e.app.hint.as_deref(), Some("Nothing to undo."));
    // And it stays gone when the screen reads the database again.
    e.refresh();
    e.refresh();
    assert!(e.listed().is_empty());
    assert!(e.in_inbox(3_000_001));
}

/// T9: the real sync brings restored mail back.
#[tokio::test]
async fn trash_sync_afterwards_revives_stored_mail_and_downloads_unstored_mail_once() {
    let mut e = synced("t9").await;
    let mut sender = e.sender();
    let mut reader = e.reader();
    // OLD is stored, and goes to Trash from here. 3_000_001 was never here.
    e.select(OLD);
    e.char('#');
    e.wait_and_send(&mut sender).await;
    e.sync().await;
    assert!(
        e.writer
            .stored_message(e.account, OLD)
            .unwrap()
            .unwrap()
            .removed_at
            .is_some()
    );
    e.trashed(3_000_001, 3_000_001, 100);
    e.open_trash(&mut reader).await;
    assert_eq!(e.listed().len(), 2);
    e.select(OLD);
    e.char('m');
    e.select(3_000_001);
    e.char('m');
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.waiting(), 0);
    let asked = e.sections();
    let done = e.sync().await;
    assert_eq!(done.revived, 1, "stored mail is un-marked");
    assert_eq!(done.saved, 1, "unstored mail is downloaded");
    // The headers and the one text part of the new mail, and nothing of the
    // revived one.
    let fetched: Vec<u32> = e.state.lock().unwrap().sections_fetched[asked..]
        .iter()
        .map(|(uid, _)| *uid)
        .collect();
    assert_eq!(fetched.len(), 2, "{fetched:?}");
    assert_eq!(fetched[0], fetched[1], "one message");
    let revived = e.state.lock().unwrap().message(OLD).all_uid;
    assert_ne!(fetched[0], revived);
    assert!(
        e.writer
            .stored_message(e.account, OLD)
            .unwrap()
            .unwrap()
            .removed_at
            .is_none()
    );
    assert!(e.writer.stored_message(e.account, 3_000_001).is_ok());
    let again = e.sync().await;
    assert_eq!((again.saved, again.revived), (0, 0));
}

/// T10
#[tokio::test]
async fn trash_downloads_count_and_a_used_up_budget_blocks_reading_but_not_restoring() {
    let mut e = env("t10");
    e.limits = Limits::from_test_values(Some("1"), None, None).unwrap();
    let mut sender = e.sender();
    let mut reader = e.reader();
    e.trashed(3_000_001, 3_000_001, 100);
    let used = |e: &Env| {
        Budget::new(&e.writer, e.account, e.limits.clone(), e.clock.clone())
            .used()
            .unwrap()
    };
    assert_eq!(used(&e), 0);
    e.open_trash(&mut reader).await;
    assert!(used(&e) > 0, "the list was counted");
    let screen = e.draw();
    assert!(screen.contains("daily download limit"), "{screen}");
    assert!(e.listed().is_empty());
    // A restore asked for before still goes.
    e.screen
        .queue_restore(e.account, &[(3_000_001, 3_000_001)], START, false)
        .unwrap();
    e.wait_and_send(&mut sender).await;
    assert!(e.in_inbox(3_000_001));
}

/// T11
#[tokio::test]
async fn trash_a_conversation_partly_in_trash_lists_and_moves_only_the_trashed_messages() {
    let mut e = env("t11");
    let mut sender = e.sender();
    let mut reader = e.reader();
    // 60 newer conversations, and one whose newest message is the newest of
    // all but whose oldest is very old. A third message is still in All Mail.
    for i in 0..60 {
        e.trashed(3_100_000 + i, 3_100_000 + i, 1000 + i as u32);
    }
    let thread = 3_000_000;
    e.trashed(3_000_001, thread, 1);
    e.trashed(3_000_002, thread, 5000);
    {
        let mut st = e.state.lock().unwrap();
        let mut stays = fake_imap::GmailMessage::simple(30, 3_000_003, thread);
        stays.in_inbox = false;
        st.messages.push(stays);
    }
    e.open_trash(&mut reader).await;
    assert_eq!(e.listed()[0], thread, "newest first");
    assert_eq!(e.app.row(0).unwrap().msg_count, 2);
    e.select(thread);
    e.key(KeyCode::Enter);
    e.pump(&mut reader).await;
    let screen = e.draw();
    assert!(
        screen.contains("3000002") || screen.contains("Body of 3000002"),
        "{screen}"
    );
    e.char('m');
    e.wait_and_send(&mut sender).await;
    assert!(
        e.in_inbox(3_000_001) && e.in_inbox(3_000_002),
        "old one included"
    );
    assert!(
        !e.in_inbox(3_000_003),
        "the one in All Mail was not touched"
    );
    assert_eq!(e.moves_to_inbox(), 2);
}

/// T12
#[tokio::test]
async fn trash_pages_of_fifty_with_load_more_and_no_duplicates() {
    let mut e = env("t12");
    let mut reader = e.reader();
    for i in 0..120u64 {
        e.trashed(3_200_000 + i, 3_200_000 + i, i as u32);
    }
    e.open_trash(&mut reader).await;
    assert_eq!(e.app.total(), 51, "50 and the load more row");
    assert_eq!(*e.listed().last().unwrap(), MORE);
    for expected in [101, 120] {
        e.char('G');
        e.key(KeyCode::Enter);
        e.pump(&mut reader).await;
        assert_eq!(e.app.total(), expected);
    }
    let listed = e.listed();
    assert!(!listed.contains(&MORE), "nothing left to load");
    let mut unique = listed.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 120);
    assert_eq!(listed[0], 3_200_119, "newest first");
}

/// T13
#[tokio::test]
async fn trash_attachments_are_listed_and_nothing_opens_or_is_asked_for() {
    let mut e = env("t13");
    let mut reader = e.reader();
    e.trashed(3_000_001, 3_000_001, 100);
    e.state
        .lock()
        .unwrap()
        .trashed(3_000_001)
        .parts
        .push(FakePart::attachment("report.pdf", 400));
    e.open_trash(&mut reader).await;
    e.key(KeyCode::Enter);
    e.pump(&mut reader).await;
    let screen = e.draw();
    assert!(screen.contains("report.pdf"), "{screen}");
    assert!(screen.contains("[ Restore (m) ]"), "{screen}");
    assert!(!screen.contains("[ Archive (e) ]"), "{screen}");
    assert!(!screen.contains("[a1]"), "no number to pick: {screen}");
    for action in [e.char('a'), e.char('1'), e.key(KeyCode::Enter)] {
        assert_eq!(action, Action::None);
    }
    let (x, y) = (0..30u16)
        .find_map(|y| {
            screen
                .lines()
                .nth(usize::from(y))?
                .find("report.pdf")
                .map(|x| (x as u16, y))
        })
        .unwrap();
    let clicked = e.input(Input::Mouse(crossterm::event::MouseEvent {
        kind: crossterm::event::MouseEventKind::Down(crossterm::event::MouseButton::Left),
        column: x,
        row: y,
        modifiers: KeyModifiers::NONE,
    }));
    assert_eq!(clicked, Action::None);
    assert!(
        e.app.take_wanted_lists().is_empty(),
        "no attachment request"
    );
    assert!(e.app.take_trash_requests().is_empty());
    assert_eq!(e.writer.attachments(e.account, 3_000_001).unwrap().len(), 0);
}

/// T14
#[tokio::test]
async fn trash_a_restore_stays_queued_when_the_connection_drops_and_survives_a_restart() {
    let mut e = env("t14");
    let mut sender = e.sender();
    let mut reader = e.reader();
    e.trashed(3_000_001, 3_000_001, 100);
    e.open_trash(&mut reader).await;
    e.char('m');
    e.net.offline.store(true, Ordering::SeqCst);
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.waiting(), 1);
    assert!(e.state.lock().unwrap().is_trashed(3_000_001));
    assert!(
        e.screen.failed_changes(e.account).unwrap().is_empty(),
        "no error for being offline"
    );
    // The program is closed and started again.
    drop(sender);
    e.start_screen();
    let mut sender = e.sender();
    e.net.offline.store(false, Ordering::SeqCst);
    e.clock.advance(120);
    e.send(&mut sender).await;
    assert_eq!(e.waiting(), 0);
    assert!(e.in_inbox(3_000_001));
    assert_eq!(e.moves_to_inbox(), 1);
}

/// T15
#[tokio::test]
async fn trash_nothing_is_ever_deleted_and_change_keys_do_nothing_there() {
    let mut e = env("t15");
    let mut sender = e.sender();
    let mut reader = e.reader();
    e.trashed(3_000_001, 3_000_001, 100);
    e.trashed(3_000_002, 3_000_002, 200);
    e.open_trash(&mut reader).await;
    for key in ['e', '#', '!', 's', 'I', 'U', 'l'] {
        e.char(key);
        assert!(e.app.picker().is_none());
    }
    assert_eq!(e.waiting(), 0, "no change key queues anything in Trash");
    e.key(KeyCode::Enter);
    e.pump(&mut reader).await;
    for key in ['e', '#', '!', 's', 'I', 'U', 'l'] {
        e.char(key);
    }
    assert_eq!(e.waiting(), 0);
    e.key(KeyCode::Esc);
    e.char('m');
    e.char('z');
    e.char('m');
    e.wait_and_send(&mut sender).await;
    let st = e.state.lock().unwrap();
    for c in &st.commands {
        let upper = c.to_ascii_uppercase();
        assert!(
            !upper.contains("EXPUNGE")
                && !upper.starts_with("CLOSE")
                && !upper.contains("\\DELETED")
                && !upper.contains("DELETE"),
            "{c}"
        );
    }
    assert!(st.trash_writes.is_empty());
    drop(st);
    assert!(!e.state.lock().unwrap().is_trashed(3_000_002) && e.in_inbox(3_000_002));
}

// ---- the actions connection, repeats, other devices ----------------------------

/// T17
#[tokio::test]
async fn trash_after_a_restore_the_actions_connection_is_back_in_all_mail() {
    for refused in [false, true] {
        let mut e = env(&format!("t17-{refused}"));
        let mut sender = e.sender();
        let mut reader = e.reader();
        e.trashed(3_000_001, 3_000_001, 100);
        e.open_trash(&mut reader).await;
        let logins = e.net.logins.load(Ordering::SeqCst);
        e.char('m');
        if refused {
            e.state.lock().unwrap().refuse_changes.push(3_000_001);
        }
        e.wait_and_send(&mut sender).await;
        assert_eq!(e.waiting(), usize::from(refused) as u32);
        // Another change goes through the same sender: unstar the reply.
        e.screen
            .queue_change(
                e.account,
                &[REPLY],
                Change::Star(false),
                e.clock.now_for_test(),
                false,
            )
            .unwrap();
        e.wait_and_send(&mut sender).await;
        let commands = e.commands();
        let star = commands
            .iter()
            .position(|c| c == "UID STORE 12 -FLAGS (\\Flagged)")
            .expect("the star was sent");
        let folder = commands[..star]
            .iter()
            .rev()
            .find(|c| c.starts_with("SELECT") || c.starts_with("EXAMINE"))
            .unwrap();
        assert_eq!(folder, "SELECT \"[Gmail]/All Mail\"", "refused: {refused}");
        // A failure drops the connection: the refused restore (tried again
        // before the star, and refused again) and the star each get a new one.
        let by_sender = e.net.logins.load(Ordering::SeqCst) - logins;
        assert_eq!(by_sender, if refused { 3 } else { 1 });
        // A message trashed on the phone: no change is ever made in Trash.
        e.state.lock().unwrap().trash_message(ASKED);
        e.screen
            .queue_change(
                e.account,
                &[ASKED],
                Change::Star(true),
                e.clock.now_for_test(),
                false,
            )
            .unwrap();
        e.wait_and_send(&mut sender).await;
        let st = e.state.lock().unwrap();
        assert!(st.trash_writes.is_empty(), "{:?}", st.trash_writes);
        assert!(st.trash.iter().all(|m| !m.flags.contains(&"\\Flagged")));
    }
}

/// T18
#[tokio::test]
async fn trash_mail_purged_or_restored_elsewhere_while_the_view_is_open() {
    // Purged before it is opened.
    let mut e = env("t18-a");
    let mut reader = e.reader();
    e.trashed(3_000_001, 3_000_001, 100);
    e.trashed(3_000_002, 3_000_002, 200);
    e.open_trash(&mut reader).await;
    e.state.lock().unwrap().purge(3_000_002);
    e.select(3_000_002);
    e.key(KeyCode::Enter);
    e.pump(&mut reader).await;
    assert_eq!(
        e.app.hint.as_deref(),
        Some("This message is no longer in Trash.")
    );
    assert_eq!(e.listed(), [3_000_001], "the row is dropped");

    // Purged before the restore is sent, and never stored here.
    let mut e = env("t18-b");
    let mut sender = e.sender();
    let mut reader = e.reader();
    e.trashed(3_000_001, 3_000_001, 100);
    e.open_trash(&mut reader).await;
    e.char('m');
    e.state.lock().unwrap().purge(3_000_001);
    e.wait_and_send(&mut sender).await;
    let failed = e.app.failed().expect("an error box").clone();
    assert!(failed.restore);
    let screen = e.draw();
    assert!(
        screen.contains("Could not restore 1 conversation"),
        "{screen}"
    );
    e.key(KeyCode::Enter);
    assert!(e.app.failed().is_none());
    assert_eq!(e.waiting(), 0);
    assert!(e.listed().is_empty(), "it is not listed again");

    // Restored on another device meanwhile: nothing to do, and no error.
    let mut e = env("t18-c");
    let mut sender = e.sender();
    let mut reader = e.reader();
    e.trashed(3_000_001, 3_000_001, 100);
    e.open_trash(&mut reader).await;
    e.char('m');
    e.state.lock().unwrap().untrash(3_000_001);
    e.wait_and_send(&mut sender).await;
    assert!(e.app.failed().is_none());
    assert_eq!(e.waiting(), 0);
    assert!(e.in_inbox(3_000_001), "the Inbox label is confirmed");
}

/// T19
#[tokio::test]
async fn trash_a_reply_lost_after_the_move_is_repeated_and_ends_once() {
    for adds in [true, false] {
        let mut e = env(&format!("t19-{adds}"));
        let mut sender = e.sender();
        let mut reader = e.reader();
        e.state.lock().unwrap().move_adds_inbox = adds;
        e.trashed(3_000_001, 3_000_001, 100);
        e.open_trash(&mut reader).await;
        e.char('m');
        e.state.lock().unwrap().lose_replies = 1;
        e.wait_and_send(&mut sender).await;
        assert_eq!(e.waiting(), 1, "not known to have worked");
        assert!(!e.state.lock().unwrap().is_trashed(3_000_001), "but it did");
        e.clock.advance(120);
        e.send(&mut sender).await;
        assert_eq!(e.waiting(), 0);
        assert!(e.app.failed().is_none());
        assert!(e.in_inbox(3_000_001), "move adds the label: {adds}");
        assert_eq!(e.moves_to_inbox(), 1);
    }
}

/// T20
#[tokio::test]
async fn trash_an_answer_that_arrives_after_leaving_is_ignored_also_after_coming_back() {
    let mut e = env("t20");
    let mut reader = e.reader();
    e.trashed(3_000_001, 3_000_001, 100);
    e.go_to("Trash");
    let late = e.answers(&mut reader).await;
    assert_eq!(late.len(), 1);
    e.key(KeyCode::Esc);
    for event in late.clone() {
        e.with_src(|app, src| app.on_trash(event, src));
    }
    assert!(
        e.app.take_trash_requests().is_empty(),
        "nothing is asked for"
    );
    assert_ne!(e.app.view(), &View::Trash);

    // Away, and back before the first answer came.
    e.go_to("Trash");
    for event in late {
        e.with_src(|app, src| app.on_trash(event, src));
    }
    assert_eq!(e.app.total(), 0);
    assert!(e.draw().contains("Loading Trash..."));
    e.pump(&mut reader).await;
    assert_eq!(
        e.listed(),
        [3_000_001],
        "only the answer to this load counts"
    );
}

/// T21
#[tokio::test]
async fn trash_control_characters_in_mail_are_stripped() {
    let mut e = env("t21");
    let mut reader = e.reader();
    e.trashed(3_000_001, 3_000_001, 100);
    {
        let mut st = e.state.lock().unwrap();
        let m = st.trashed(3_000_001);
        m.headers.retain(|(n, _)| n != "Subject" && n != "From");
        m.headers
            .push(("Subject".into(), "Hi\u{1b}[31m red\u{7}".into()));
        m.headers
            .push(("From".into(), "Evil\u{7}\u{1b}[2J <e@x.test>".into()));
        m.parts = vec![FakePart::text(
            "text/plain",
            "line\u{1b}[2Jtext\u{7} end\r\n",
        )];
    }
    e.open_trash(&mut reader).await;
    e.key(KeyCode::Enter);
    e.pump(&mut reader).await;
    let (rows, heads, body) = e.with_src(|_, src| {
        (
            src.page(&View::Trash, 0, 10).unwrap(),
            src.conversation(3_000_001).unwrap(),
            src.body(3_000_001).unwrap(),
        )
    });
    let clean = |text: &str| {
        !text
            .chars()
            .any(|c| c.is_control() && !"\n\t\r".contains(c))
    };
    assert!(
        clean(&rows[0].subject) && rows[0].subject.contains("Hi"),
        "{:?}",
        rows[0].subject
    );
    assert!(rows[0].senders.iter().all(|s| clean(s)));
    assert!(heads.iter().all(|h| clean(&h.from)));
    assert!(
        clean(&body.text) && body.text.contains("text"),
        "{:?}",
        body.text
    );
    assert!(!e.draw().contains('\u{1b}'));
}

// ---- newest action wins -------------------------------------------------------------

/// T22: a newer `#` or `!` beats a restore that is still waiting.
#[tokio::test]
async fn trash_a_newer_trash_or_spam_beats_a_waiting_restore() {
    for key in ['#', '!'] {
        let mut e = env(&format!("t22-{key}"));
        let mut sender = e.sender();
        let mut reader = e.reader();
        let id = 3_000_001;
        {
            // The move works but adds no Inbox label, and adding it is refused:
            // the restore waits.
            let mut st = e.state.lock().unwrap();
            st.move_adds_inbox = false;
            st.refuse_inbox_label = true;
        }
        e.trashed(id, id, 100);
        e.open_trash(&mut reader).await;
        e.char('m');
        e.wait_and_send(&mut sender).await;
        assert_eq!(e.waiting(), 1, "the restore waits");
        assert_eq!(e.moves_to_inbox(), 1);
        // Sync shows the mail in All Mail.
        let mail = saved(e.state.lock().unwrap().message(id));
        e.writer.save_batch(e.account, &[mail]).unwrap();
        e.go_to("All Mail");
        e.select(id);
        e.char(key);
        assert!(
            e.screen.waiting_restores(e.account).unwrap().is_empty(),
            "the restore is dropped"
        );
        assert_eq!(e.waiting(), 1, "only the newer change waits");
        // Gmail takes the label again, and plenty of time passes.
        e.state.lock().unwrap().refuse_inbox_label = false;
        e.wait_and_send(&mut sender).await;
        for _ in 0..3 {
            e.clock.advance(3_600);
            e.send(&mut sender).await;
        }
        assert!(
            e.state.lock().unwrap().is_trashed(id),
            "key {key}: it stays where it was put"
        );
        assert_eq!(e.moves_to_inbox(), 1, "the restore was not tried again");
        assert_eq!(e.waiting(), 0);
    }
}

/// T23: a newer restore beats a `#` or `e` that is stuck.
#[tokio::test]
async fn trash_a_newer_restore_beats_a_stuck_trash_or_archive() {
    for key in ['#', 'e'] {
        let mut e = env(&format!("t23-{key}"));
        let mut sender = e.sender();
        let mut reader = e.reader();
        e.state.lock().unwrap().refuse_changes.push(OLD);
        e.select(OLD);
        e.char(key);
        e.wait_and_send(&mut sender).await;
        for pause in [5, 15, 30, 60] {
            e.clock.advance(pause);
            e.send(&mut sender).await;
        }
        assert_eq!(e.waiting(), 1, "stuck, and marked");
        assert!(e.listed().contains(&OLD));
        // The mail is trashed on the phone, and Gmail accepts changes again.
        {
            let mut st = e.state.lock().unwrap();
            st.trash_message(OLD);
            st.refuse_changes.clear();
        }
        e.open_trash(&mut reader).await;
        e.select(OLD);
        e.char('m');
        assert_eq!(
            e.waiting(),
            1,
            "the stuck change is gone, the restore waits"
        );
        assert_eq!(e.screen.waiting_restores(e.account).unwrap().len(), 1);
        e.wait_and_send(&mut sender).await;
        assert!(e.in_inbox(OLD));
        let before = e.commands().len();
        // Long after the stuck change would have been tried again.
        for _ in 0..3 {
            e.clock.advance(3_600);
            e.send(&mut sender).await;
        }
        assert_eq!(
            e.commands().len(),
            before,
            "key {key}: nothing more is sent"
        );
        assert!(e.in_inbox(OLD) && !e.state.lock().unwrap().is_trashed(OLD));
        assert_eq!(e.waiting(), 0);
    }
}

/// T24
#[tokio::test]
async fn trash_the_queue_keeps_only_the_newest_of_a_restore_and_archive_trash_spam() {
    let e = env("t24");
    let store = &e.screen;
    let a = e.account;
    let later = START + 100;
    // A restore replaces waiting archive, trash and spam of the same message,
    // and nothing else.
    for change in [
        Change::Archive,
        Change::Trash,
        Change::Spam,
        Change::Read(true),
        Change::Star(true),
    ] {
        store.queue_change(a, &[OLD], change, START, false).unwrap();
    }
    store
        .queue_change(a, &[ASKED], Change::Trash, START, false)
        .unwrap();
    store.queue_restore(a, &[(OLD, OLD)], START, false).unwrap();
    assert_eq!(
        drain(store, a, later),
        [
            (OLD, Change::Read(true)),
            (OLD, Change::Star(true)),
            (ASKED, Change::Trash),
            (OLD, Change::Restore),
        ]
    );
    // And the other way round.
    store
        .queue_restore(a, &[(OLD, OLD), (ASKED, ASKED)], START, false)
        .unwrap();
    store
        .queue_change(a, &[OLD], Change::Archive, START, false)
        .unwrap();
    assert_eq!(
        drain(store, a, later),
        [(ASKED, Change::Restore), (OLD, Change::Archive)]
    );
    // A failed restore is the error box: a newer change does not remove it.
    store.queue_restore(a, &[(OLD, OLD)], START, false).unwrap();
    let next = store.next_change(a, later).unwrap().unwrap();
    store
        .finish_change(a, &next, &Done::NotRestorable, later)
        .unwrap();
    store
        .queue_change(a, &[OLD], Change::Trash, START, false)
        .unwrap();
    let failed = store.failed_changes(a).unwrap();
    assert_eq!(failed.len(), 1);
    assert!(failed[0].restore);
    store.dismiss_failed(a, &failed[0]).unwrap();
    drain(store, a, later);
    // A change being sent when a newer one comes: the sender finishes cleanly
    // and the newer one is sent after it.
    store.queue_restore(a, &[(OLD, OLD)], START, false).unwrap();
    let sending = store.next_change(a, later).unwrap().unwrap();
    assert_eq!(sending.change, Change::Restore);
    store
        .queue_change(a, &[OLD], Change::Trash, START, false)
        .unwrap();
    store
        .finish_change(a, &sending, &Done::Restored, later)
        .unwrap();
    assert_eq!(drain(store, a, later), [(OLD, Change::Trash)]);
}

// ---- the screen -----------------------------------------------------------------------

/// T25
#[tokio::test]
async fn trash_z_the_error_box_and_the_sidebar_work_in_trash() {
    let mut e = env("t25");
    let mut sender = e.sender();
    let mut reader = e.reader();
    e.writer
        .save_label_list(e.account, &[label("Secret Project")])
        .unwrap();
    e.refresh();
    e.trashed(3_000_001, 3_000_001, 100);
    e.open_trash(&mut reader).await;
    assert!(
        e.draw().contains("Secret Project"),
        "labels stay in the sidebar"
    );
    e.char('m');
    e.char('z');
    assert_eq!(e.app.hint.as_deref(), Some("Undone."));
    assert_eq!(e.listed(), [3_000_001]);
    e.char('m');
    e.state.lock().unwrap().purge(3_000_001);
    e.wait_and_send(&mut sender).await;
    assert!(e.draw().contains("Restore error"), "{}", e.draw());
    e.key(KeyCode::Enter);
    assert!(e.app.failed().is_none());
    assert!(e.draw().contains("Secret Project"));
}

/// T26
#[tokio::test]
async fn trash_a_restore_that_works_for_some_messages_shows_only_the_rest() {
    let mut e = env("t26");
    let mut sender = e.sender();
    let mut reader = e.reader();
    let thread = 3_000_000;
    for (i, id) in [3_000_001, 3_000_002, 3_000_003].into_iter().enumerate() {
        e.trashed(id, thread, 100 + i as u32);
    }
    e.state.lock().unwrap().refuse_changes.push(3_000_002);
    e.open_trash(&mut reader).await;
    assert_eq!(e.app.row(0).unwrap().msg_count, 3);
    e.char('m');
    e.wait_and_send(&mut sender).await;
    assert!(e.in_inbox(3_000_001) && e.in_inbox(3_000_003));
    assert!(e.listed().is_empty(), "the refused one waits, hidden");
    for pause in [5, 15, 30, 60] {
        e.clock.advance(pause);
        e.send(&mut sender).await;
    }
    assert_eq!(e.listed(), [thread], "back with the marker");
    let row = e.app.row(0).unwrap();
    assert_eq!(row.msg_count, 1, "only the one that is still in Trash");
    assert!(row.marker);
    // Asking again queues only that one.
    e.state.lock().unwrap().refuse_changes.clear();
    e.char('m');
    e.wait_and_send(&mut sender).await;
    assert!(e.in_inbox(3_000_002));
    assert_eq!(
        e.moves_to_inbox(),
        2 + 6,
        "two at first, then the refused one six times"
    );
    assert!(e.listed().is_empty());
}

/// T28
#[tokio::test]
async fn trash_after_a_reconnect_with_other_uids_no_other_mail_is_shown() {
    for reset in [false, true] {
        let mut e = env(&format!("t28-{reset}"));
        let mut reader = e.reader();
        e.trashed(3_000_001, 3_000_001, 100);
        e.trashed(3_000_002, 3_000_002, 200);
        e.open_trash(&mut reader).await;
        {
            // The two messages swap UIDs, as after a reset.
            let mut st = e.state.lock().unwrap();
            let a = st.trashed(3_000_001).trash_uid;
            let b = st.trashed(3_000_002).trash_uid;
            st.trashed(3_000_001).trash_uid = b;
            st.trashed(3_000_002).trash_uid = a;
            if reset {
                st.trash_validity += 1;
            }
        }
        e.select(3_000_001);
        e.key(KeyCode::Enter);
        e.pump(&mut reader).await;
        let screen = e.draw();
        assert!(
            !screen.contains("Body of 3000002"),
            "reset {reset}: {screen}"
        );
        if !reset {
            assert_eq!(
                e.app.hint.as_deref(),
                Some("This message is no longer in Trash.")
            );
        } else {
            // Trash was loaded again from the start.
            assert_eq!(e.listed().len(), 2);
            e.select(3_000_001);
            e.key(KeyCode::Enter);
            e.pump(&mut reader).await;
            assert!(e.draw().contains("Body of 3000001"), "{}", e.draw());
        }
    }
}

/// T29
#[tokio::test]
async fn trash_z_in_trash_does_not_cancel_a_stuck_change_to_the_rest_of_the_conversation() {
    let mut e = env("t29");
    let mut sender = e.sender();
    let mut reader = e.reader();
    // A read of the unread message stays stuck.
    e.state.lock().unwrap().refuse_changes.push(ASKED);
    e.select(ASKED);
    e.char('I');
    e.wait_and_send(&mut sender).await;
    for pause in [5, 15, 30, 60] {
        e.clock.advance(pause);
        e.send(&mut sender).await;
    }
    assert_eq!(e.waiting(), 1);
    // The reply of that conversation is trashed on the phone.
    e.state.lock().unwrap().trash_message(REPLY);
    e.state.lock().unwrap().refuse_changes.clear();
    e.open_trash(&mut reader).await;
    assert_eq!(e.listed(), [ASKED]);
    e.char('z');
    assert_eq!(e.app.hint.as_deref(), Some("Nothing to undo."));
    assert_eq!(e.waiting(), 1, "the stuck read is still queued");
    // In the Inbox, z does give it up.
    e.go_to("Inbox");
    e.select(ASKED);
    e.char('z');
    assert_eq!(e.app.hint.as_deref(), Some("Change cancelled."));
    assert_eq!(e.waiting(), 0);
}

/// T30
#[tokio::test]
async fn trash_hidden_after_m_keeps_the_restore_as_refused_and_sends_it_later() {
    let mut e = env("t30");
    let mut sender = e.sender();
    let mut reader = e.reader();
    e.trashed(3_000_001, 3_000_001, 100);
    e.open_trash(&mut reader).await;
    e.char('m');
    e.state.lock().unwrap().hide_trash = true;
    e.wait_and_send(&mut sender).await;
    assert_eq!(e.waiting(), 1);
    assert!(
        e.screen.failed_changes(e.account).unwrap().is_empty(),
        "not reported as gone"
    );
    assert!(e.app.failed().is_none());
    assert!(e.state.lock().unwrap().is_trashed(3_000_001));
    e.state.lock().unwrap().hide_trash = false;
    e.clock.advance(60);
    e.send(&mut sender).await;
    assert_eq!(e.waiting(), 0);
    assert!(e.in_inbox(3_000_001));
}
