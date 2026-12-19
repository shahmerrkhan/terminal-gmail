#![cfg(unix)]

//! Step 12: attachments. Every test name starts with `attachments`, so
//! `cargo test attachments` runs them all. The server is the fake, the system
//! viewer is a fake, and no real mailbox or database is used.

mod fake_imap;

use std::fs;
use std::io::{Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::fs::{PermissionsExt, symlink};
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_imap::Session;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use fake_imap::{FakePart, GmailMessage, GmailOptions, GmailState, connect_again, start_gmail};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use terminal_gmail::attachments::{
    TempCopies, clean_leftovers, content_matches, safe_ending, shown_name,
};
use terminal_gmail::imap::ImapError;
use terminal_gmail::imap::connect::{ByteCounter, Counted, login};
use terminal_gmail::mime::{Attachment, Transfer};
use terminal_gmail::secrets::{AppPassword, key_from_passphrase};
use terminal_gmail::store::Store;
use terminal_gmail::store::budget::Backoff;
use terminal_gmail::store::messages::{NewMessage, body_state};
use terminal_gmail::sync::attachments::{Cancel, Event, Failure, PIECE_BYTES, Request, Worker};
use terminal_gmail::sync::budget::{Budget, Limits, ManualClock};
use terminal_gmail::sync::runner::{Control, SyncStatus};
use terminal_gmail::sync::{Pacing, Reconnect, initial_sync};
use terminal_gmail::ui::app::{Action, App, Input, StoreSource};
use terminal_gmail::ui::list::{self, Zone};
use terminal_gmail::ui::reader::web_url;
use terminal_gmail::ui::{OpenError, ScreenArgs, open_attachment};
use tokio::io::DuplexStream;

const ADDRESS: &str = "someone@example.test";
const SECRET: &str = "zqxjvkwpmbtnrhgf";
const START: i64 = 1_796_000_000;
const MSG: u64 = 2_000_001;
const THREAD: u64 = 2_000_001;

type TestStream = Counted<DuplexStream>;

// ---- helpers --------------------------------------------------------------

/// A folder under the default temp folder (file modes must be real).
struct Dir(PathBuf);

impl Dir {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tg-att-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn open_store(dir: &Path) -> Store {
    Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap()
}

fn base64(data: &[u8]) -> String {
    const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::new();
    for (n, chunk) in data.chunks(3).enumerate() {
        let mut block = [0u8; 3];
        block[..chunk.len()].copy_from_slice(chunk);
        let v = u32::from_be_bytes([0, block[0], block[1], block[2]]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ABC[(v >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
        if n % 19 == 18 {
            out.push_str("\r\n");
        }
    }
    out
}

fn pdf(size: usize) -> Vec<u8> {
    let mut data = b"%PDF-1.4\nZebra-Quartz-attachment\n".to_vec();
    let mut n = 0u32;
    while data.len() < size {
        n = n.wrapping_mul(1_103_515_245).wrapping_add(12_345);
        data.push((n >> 16) as u8);
    }
    data
}

/// A zip with these entry names (empty files).
fn zip(names: &[&str]) -> Vec<u8> {
    let mut out = b"PK\x03\x04".to_vec();
    out.resize(30, 0);
    let start = out.len();
    for name in names {
        let mut entry = b"PK\x01\x02".to_vec();
        entry.resize(46, 0);
        entry[28..30].copy_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend(entry);
        out.extend(name.as_bytes());
    }
    let size = out.len() - start;
    let mut end = b"PK\x05\x06".to_vec();
    end.resize(22, 0);
    end[10..12].copy_from_slice(&(names.len() as u16).to_le_bytes());
    end[12..16].copy_from_slice(&(size as u32).to_le_bytes());
    end[16..20].copy_from_slice(&(start as u32).to_le_bytes());
    out.extend(end);
    out
}

fn part(mime: &'static str, name: &str, data: &[u8]) -> FakePart {
    FakePart {
        content_type: mime,
        charset: "",
        encoding: "BASE64",
        body: base64(data),
        attachment_name: Some(name.to_string()),
        inline: false,
    }
}

/// A fake mailbox with one mail that has these parts after its text.
fn mailbox(files: Vec<FakePart>) -> Arc<Mutex<GmailState>> {
    let fake = start_gmail(GmailOptions::default());
    drop(fake.stream);
    let mut mail = GmailMessage::simple(20, MSG, THREAD);
    mail.flags = Vec::new();
    mail.parts.extend(files);
    fake.state.lock().unwrap().messages.push(mail);
    fake.state
}

async fn session(
    state: &Arc<Mutex<GmailState>>,
    counter: &ByteCounter,
) -> Result<Session<TestStream>, ImapError> {
    let stream = connect_again(state, GmailOptions::default());
    let password = AppPassword::from_typed(SECRET).unwrap();
    login(Counted::new(stream, counter), ADDRESS, &password).await
}

/// The mail saved as a build before step 12 did: a count, no details.
fn save_without_details(store: &Store, account: i64, uid: u32, count: u32) {
    store
        .save_batch(
            account,
            &[NewMessage {
                gm_msgid: MSG,
                gm_thrid: THREAD,
                uid: Some(uid),
                labels: "\\Inbox".into(),
                internal_date: Some(START),
                subject: "With files".into(),
                from_addr: "Sender <sender@example.test>".into(),
                body_text: "See the files.".into(),
                body_state: body_state::COMPLETE,
                attachment_count: count,
                ..NewMessage::default()
            }],
        )
        .unwrap();
}

fn details(name: &str, mime: &str, section: &str, octets: u32) -> Attachment {
    Attachment {
        section: section.into(),
        name: name.into(),
        mime: mime.into(),
        transfer: Transfer::Base64,
        octets,
        inline: false,
    }
}

/// What a worker reported for one request.
async fn run_request<C, F>(worker: &mut Worker<TestStream, C>, request: Request) -> Vec<Event>
where
    C: Fn() -> F,
    F: std::future::Future<Output = Result<Session<TestStream>, ImapError>>,
{
    let mut events = Vec::new();
    worker.handle(&request, &mut |e| events.push(e)).await;
    events
}

fn fetch(section: &str) -> Request {
    Request::Fetch {
        message: MSG,
        section: section.into(),
        cancel: Cancel::default(),
    }
}

macro_rules! worker {
    ($dir:expr, $state:expr, $counter:ident, $connect:ident, $worker:ident) => {
        let $counter = ByteCounter::new();
        let $connect = || session(&$state, &$counter);
        let store = open_store(&$dir.0);
        let account = store.ensure_account(ADDRESS).unwrap();
        let mut $worker = Worker::new(
            store,
            account,
            Limits::default(),
            Arc::new(ManualClock::new(START)),
            $counter.clone(),
            &$connect,
        );
    };
}

/// A saved mail with one listed attachment, ready to be downloaded.
fn listed(dir: &Dir, name: &str, octets: u32) -> (Store, i64) {
    let store = open_store(&dir.0);
    let account = store.ensure_account(ADDRESS).unwrap();
    save_without_details(&store, account, 20, 1);
    store
        .save_attachment_list(
            account,
            MSG,
            &[details(name, "application/pdf", "2", octets)],
        )
        .unwrap();
    (store, account)
}

// ---- names and types ------------------------------------------------------

#[test]
fn attachments_shown_names_are_safe_and_keep_the_ending() {
    let name = shown_name("a\x1b[2J\u{202e}fdp.exe\r\n", 60);
    assert!(
        !name.chars().any(|c| c.is_control() || c == '\u{202e}'),
        "{name:?}"
    );
    assert_eq!(shown_name("", 20), "(no name)");
    let long = format!("{}.pdf", "very long name ".repeat(40));
    let cut = shown_name(&long, 30);
    assert!(cut.ends_with(".pdf") && cut.contains('…'), "{cut}");
    assert!(cut.chars().count() <= 30, "{cut}");
    assert_eq!(shown_name("رپورٹ.pdf", 30), "رپورٹ.pdf");
}

#[test]
fn attachments_only_safe_endings_open_straight_away() {
    for (name, ending) in [
        ("a.pdf", "pdf"),
        ("A.PDF", "pdf"),
        ("photo.JpEg", "jpeg"),
        ("notes.txt", "txt"),
        ("sheet.xlsx", "xlsx"),
        ("رپورٹ.docx", "docx"),
        ("../../.bashrc.pdf", "pdf"),
        ("song.mp3", "mp3"),
    ] {
        assert_eq!(safe_ending(name, "x/y"), Some(ending), "{name}");
    }
    for name in [
        "invoice.sh",
        "setup.exe",
        "invoice.pdf.exe",
        "x.desktop",
        "x.html",
        "x.svg",
        "x.zip",
        "x.eml",
        "x.jar",
        "x.py",
        "x.AppImage",
        "x.deb",
        "old.doc",
        "old.xls",
        "macro.docm",
        "macro.xlsm",
        "noending",
        "evil.exe.",
        "a.pdf ",
        "a.pdf.",
        "a.p\u{200b}df",
        "invoice\u{202e}xcod.pdf",
        "../..",
    ] {
        assert_eq!(safe_ending(name, "application/pdf"), None, "{name:?}");
    }
    // The type only counts when there is no name at all.
    assert_eq!(safe_ending("", "application/pdf"), Some("pdf"));
    assert_eq!(safe_ending("", "application/x-sh"), None);
    assert_eq!(safe_ending("", "message/rfc822"), None);
}

#[test]
fn attachments_content_must_match_the_name() {
    assert!(content_matches("pdf", &pdf(100)));
    assert!(content_matches("png", b"\x89PNG\r\n\x1a\nxxxx"));
    assert!(content_matches("txt", b"plain words"));
    for program in [
        &b"\x7fELF\x02\x01"[..],
        b"MZ\x90\0",
        b"#!/bin/sh\nrm -rf ~\n",
        b"\xef\xbb\xbf#!/bin/sh\n",
        b"# hello\n\n[Desktop Entry]\nExec=evil\n",
    ] {
        for ending in ["pdf", "txt", "csv", "jpg", "mp3"] {
            assert!(!content_matches(ending, program), "{ending}");
        }
    }
    assert!(!content_matches("pdf", b"<html>"));
    assert!(!content_matches("png", &pdf(100)));
    assert!(!content_matches("txt", b"a\0b"));
    let doc = zip(&["[Content_Types].xml", "word/document.xml"]);
    assert!(content_matches("docx", &doc));
    assert!(content_matches("odt", &zip(&["mimetype", "content.xml"])));
    // Macros, a plain zip, and a broken one.
    let macros = zip(&["[Content_Types].xml", "word/vbaProject.bin"]);
    assert!(!content_matches("docx", &macros));
    assert!(!content_matches(
        "odt",
        &zip(&["mimetype", "Basic/Standard/a.xml"])
    ));
    assert!(!content_matches("docx", &zip(&["run.sh"])));
    assert!(!content_matches("docx", &doc[..doc.len() - 4]));
}

// ---- the copies -----------------------------------------------------------

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode() & 0o777
}

#[test]
fn attachments_copies_are_private_read_only_and_removed_on_drop() {
    let dir = Dir::new("copies");
    let place = dir.0.join("open");
    let mut copies = TempCopies::new(place.clone());
    assert!(!place.exists(), "nothing is made before the first copy");
    let path = copies.write(1, "2", "pdf", b"%PDF-x").unwrap();
    assert_eq!(path.file_name().unwrap(), "attachment.pdf");
    assert_eq!(fs::read(&path).unwrap(), b"%PDF-x");
    assert_eq!(mode(&path), 0o400);
    for folder in path.ancestors().skip(1).take(3) {
        assert_eq!(mode(folder), 0o700, "{folder:?}");
    }
    assert_eq!(copies.write(1, "2", "pdf", b"%PDF-x").unwrap(), path);
    let other = copies.write(1, "3", "pdf", b"%PDF-y").unwrap();
    assert_ne!(other, path);
    drop(copies);
    assert_eq!(fs::read_dir(&place).unwrap().count(), 0);
}

#[test]
fn attachments_names_from_the_sender_never_reach_the_disk() {
    let dir = Dir::new("names");
    let store = open_store(&dir.0);
    let account = store.ensure_account(ADDRESS).unwrap();
    save_without_details(&store, account, 20, 3);
    let hostile = [
        "../../../../escape.pdf".to_string(),
        "/etc/passwd.pdf".to_string(),
        format!("{}.pdf", "x".repeat(400)),
    ];
    let files: Vec<Attachment> = hostile
        .iter()
        .enumerate()
        .map(|(n, name)| details(name, "application/pdf", &(n + 2).to_string(), 4))
        .collect();
    store.save_attachment_list(account, MSG, &files).unwrap();
    let place = dir.0.join("open");
    let mut copies = TempCopies::new(place.clone());
    for file in &files {
        store
            .save_attachment_data(account, MSG, &file.section, &pdf(50))
            .unwrap();
        let mut launched = None;
        let path = open_attachment(&store, account, &mut copies, MSG, &file.section, |p| {
            launched = Some(p.to_path_buf());
            Ok(())
        })
        .unwrap();
        assert_eq!(launched.as_deref(), Some(path.as_path()));
        assert!(path.starts_with(&place), "{path:?}");
        assert_eq!(path.file_name().unwrap(), "attachment.pdf");
    }
    assert!(!dir.0.join("escape.pdf").exists());
}

#[test]
fn attachments_risky_and_misnamed_files_are_never_written() {
    let dir = Dir::new("risky");
    let store = open_store(&dir.0);
    let account = store.ensure_account(ADDRESS).unwrap();
    save_without_details(&store, account, 20, 2);
    let files = [
        details("run.sh", "text/x-sh", "2", 4),
        details("notes.pdf", "application/pdf", "3", 4),
    ];
    store.save_attachment_list(account, MSG, &files).unwrap();
    for section in ["2", "3"] {
        store
            .save_attachment_data(account, MSG, section, b"#!/bin/sh\n")
            .unwrap();
    }
    let place = dir.0.join("open");
    let mut copies = TempCopies::new(place.clone());
    let never = |_: &Path| -> std::io::Result<()> { panic!("the viewer was started") };
    assert_eq!(
        open_attachment(&store, account, &mut copies, MSG, "2", never),
        Err(OpenError::Risky)
    );
    assert_eq!(
        open_attachment(&store, account, &mut copies, MSG, "3", never),
        Err(OpenError::NotAsNamed("notes.pdf".into()))
    );
    assert!(!place.exists());
}

#[test]
fn attachments_cleanup_removes_a_dead_runs_copies_and_leaves_a_live_one() {
    let dir = Dir::new("cleanup");
    let place = dir.0.join("open");
    let mut live = TempCopies::new(place.clone());
    let kept = live.write(1, "2", "pdf", b"%PDF-live").unwrap();
    // What a killed run leaves: folder and lock file, nothing holding it.
    let dead = place.join("run-0000000000000001");
    fs::create_dir_all(dead.join("1")).unwrap();
    fs::write(dead.join("1/attachment.pdf"), b"left over").unwrap();
    fs::write(place.join("run-0000000000000001.lock"), b"").unwrap();
    fs::create_dir_all(place.join("run-0000000000000002/1")).unwrap();
    fs::write(place.join("run-0000000000000003.lock"), b"").unwrap();
    assert_eq!(clean_leftovers(std::slice::from_ref(&place)), 0);
    assert!(kept.exists(), "a running app's copy was removed");
    assert_eq!(fs::read_dir(&place).unwrap().count(), 2, "the live run");
    drop(live);
    assert_eq!(fs::read_dir(&place).unwrap().count(), 0);
}

#[test]
fn attachments_links_are_never_followed_and_unsafe_places_are_refused() {
    let dir = Dir::new("links");
    let precious = dir.0.join("precious");
    fs::create_dir_all(precious.join("run-x")).unwrap();
    fs::write(precious.join("run-x/keep.txt"), b"keep").unwrap();
    // A run folder that is a link: the link goes, its target stays.
    let place = dir.0.join("open");
    fs::create_dir_all(&place).unwrap();
    symlink(precious.join("run-x"), place.join("run-link")).unwrap();
    assert_eq!(clean_leftovers(std::slice::from_ref(&place)), 0);
    assert!(fs::symlink_metadata(place.join("run-link")).is_err());
    assert!(precious.join("run-x/keep.txt").exists());
    // The whole place a link: not cleaned, and nothing is written there.
    let linked = dir.0.join("linked");
    symlink(&precious, &linked).unwrap();
    clean_leftovers(std::slice::from_ref(&linked));
    assert!(precious.join("run-x/keep.txt").exists());
    assert!(TempCopies::new(linked).write(1, "2", "pdf", b"x").is_err());
    assert_eq!(fs::read_dir(&precious).unwrap().count(), 1);
}

// ---- downloading ----------------------------------------------------------

#[tokio::test]
async fn attachments_details_are_saved_by_the_first_download() {
    let dir = Dir::new("first");
    let data = pdf(3_000);
    let state = mailbox(vec![part("application/pdf", "report.pdf", &data)]);
    let store = open_store(&dir.0);
    let account = store.ensure_account(ADDRESS).unwrap();
    let counter = ByteCounter::new();
    let mut live = session(&state, &counter).await.unwrap();
    let mut pacing = Pacing::new(
        Budget::new(
            &store,
            account,
            Limits::default(),
            Arc::new(ManualClock::new(START)),
        ),
        counter.clone(),
        |_| {},
        || -> Reconnect<'_, TestStream> { Box::pin(async { None }) },
    );
    initial_sync(&mut live, &store, account, &mut pacing, &mut |_| {})
        .await
        .unwrap();
    let list = store.attachments(account, MSG).unwrap();
    assert_eq!(list.len(), 1);
    assert_eq!(list[0].file.name, "report.pdf");
    assert_eq!(list[0].file.section, "2");
    assert_eq!(list[0].file.mime, "application/pdf");
    assert_eq!(list[0].file.octets as usize, base64(&data).len());
    assert_eq!(list[0].size, None, "the bytes are not downloaded");
    assert_eq!(store.attachment_data(account, MSG, "2").unwrap(), None);
}

#[tokio::test]
async fn attachments_are_downloaded_once_stored_encrypted_and_stay_unread() {
    let dir = Dir::new("once");
    let data = pdf(5_000);
    let state = mailbox(vec![part("application/pdf", "report.pdf", &data)]);
    let (store, account) = listed(&dir, "report.pdf", base64(&data).len() as u32);
    worker!(dir, state, counter, connect, worker);
    let events = run_request(&mut worker, fetch("2")).await;
    assert!(
        matches!(events.last(), Some(Event::Saved { .. })),
        "{events:?}"
    );
    assert_eq!(
        store.attachment_data(account, MSG, "2").unwrap(),
        Some(data.clone())
    );
    assert_eq!(
        store.attachments(account, MSG).unwrap()[0].size,
        Some(data.len() as u64)
    );
    let used = Budget::new(
        &store,
        account,
        Limits::default(),
        Arc::new(ManualClock::new(START)),
    )
    .used()
    .unwrap();
    assert!(used > data.len() as u64, "not counted: {used}");

    let commands = state.lock().unwrap().commands.len();
    let again = run_request(&mut worker, fetch("2")).await;
    assert!(matches!(again[..], [Event::Saved { .. }]), "{again:?}");
    {
        let st = state.lock().unwrap();
        assert_eq!(st.commands.len(), commands, "a second open asked Gmail");
        assert_eq!(st.non_peek_fetches, 0);
        assert!(st.stores.is_empty());
        assert!(
            st.messages
                .iter()
                .any(|m| m.msg_id == MSG && m.flags.is_empty())
        );
        assert!(st.commands.iter().any(|c| c.starts_with("EXAMINE ")));
        assert!(!st.commands.iter().any(|c| c.starts_with("SELECT ")));
    }
    for file in ["mail.db", "mail.db-wal"] {
        if let Ok(bytes) = fs::read(dir.0.join(file)) {
            assert!(!bytes.windows(23).any(|w| w == b"Zebra-Quartz-attachment"));
        }
    }
}

#[tokio::test]
async fn attachments_large_ones_come_in_pieces_with_progress() {
    let dir = Dir::new("pieces");
    let data = pdf(PIECE_BYTES * 2);
    let state = mailbox(vec![part("application/pdf", "big.pdf", &data)]);
    let (store, account) = listed(&dir, "big.pdf", base64(&data).len() as u32);
    worker!(dir, state, counter, connect, worker);
    let events = run_request(&mut worker, fetch("2")).await;
    let progress = events
        .iter()
        .filter(|e| matches!(e, Event::Progress { .. }))
        .count();
    assert_eq!(progress, 3, "{}", events.len());
    assert_eq!(
        store.attachment_data(account, MSG, "2").unwrap(),
        Some(data)
    );
}

#[tokio::test]
async fn attachments_a_moved_uid_is_found_by_the_message_id() {
    let dir = Dir::new("moved");
    let data = pdf(500);
    let state = mailbox(vec![part("application/pdf", "a.pdf", &data)]);
    let store = open_store(&dir.0);
    let account = store.ensure_account(ADDRESS).unwrap();
    // UID 10 is another message now.
    save_without_details(&store, account, 10, 1);
    worker!(dir, state, counter, connect, worker);
    let events = run_request(&mut worker, Request::List { message: MSG }).await;
    assert_eq!(events, [Event::Listed { message: MSG }]);
    let events = run_request(&mut worker, fetch("2")).await;
    assert!(
        matches!(events.last(), Some(Event::Saved { .. })),
        "{events:?}"
    );
    assert_eq!(
        store.attachment_data(account, MSG, "2").unwrap(),
        Some(data)
    );
    let st = state.lock().unwrap();
    assert!(
        st.commands
            .iter()
            .any(|c| c.starts_with("UID SEARCH X-GM-MSGID "))
    );
}

#[tokio::test]
async fn attachments_failures_say_why_and_save_nothing() {
    let data = pdf(PIECE_BYTES);
    let octets = base64(&data).len() as u32;
    let failure = |events: &[Event]| match events.last() {
        Some(Event::Failed { failure, .. }) => *failure,
        other => panic!("{other:?}"),
    };

    // Offline.
    let dir = Dir::new("offline");
    let (store, account) = listed(&dir, "a.pdf", octets);
    let off = || async { Err::<Session<TestStream>, _>(ImapError::NoInternet) };
    let mut worker = Worker::new(
        open_store(&dir.0),
        account,
        Limits::default(),
        Arc::new(ManualClock::new(START)),
        ByteCounter::new(),
        off,
    );
    let events = run_request(&mut worker, fetch("2")).await;
    assert_eq!(failure(&events), Failure::Offline);

    let state = mailbox(vec![part("application/pdf", "a.pdf", &data)]);
    worker!(dir, state, counter, connect, worker);
    // Cancelled before it starts, and after the first piece.
    let cancel = Cancel::default();
    cancel.cancel();
    let request = Request::Fetch {
        message: MSG,
        section: "2".into(),
        cancel,
    };
    let events = run_request(&mut worker, request).await;
    assert_eq!(failure(&events), Failure::Cancelled);
    let cancel = Cancel::default();
    let request = Request::Fetch {
        message: MSG,
        section: "2".into(),
        cancel: cancel.clone(),
    };
    let mut events = Vec::new();
    worker
        .handle(&request, &mut |e| {
            cancel.cancel();
            events.push(e);
        })
        .await;
    assert_eq!(failure(&events), Failure::Cancelled);
    // Refused for a limit.
    state.lock().unwrap().throttled = true;
    let events = run_request(&mut worker, fetch("2")).await;
    assert!(matches!(failure(&events), Failure::Throttled { .. }));
    state.lock().unwrap().throttled = false;
    // And quiet until the back-off is over.
    let events = run_request(&mut worker, fetch("2")).await;
    assert!(matches!(failure(&events), Failure::Budget { .. }));
    store
        .set_backoff(
            account,
            Backoff {
                failures: 0,
                blocked_until: 0,
            },
        )
        .unwrap();
    // Gone from Gmail.
    state.lock().unwrap().messages.retain(|m| m.msg_id != MSG);
    let events = run_request(&mut worker, fetch("2")).await;
    assert_eq!(failure(&events), Failure::Gone);
    assert_eq!(store.attachment_data(account, MSG, "2").unwrap(), None);
}

#[tokio::test]
async fn attachments_too_big_cut_short_or_over_the_budget_are_not_saved() {
    let failure = |events: &[Event]| match events.last() {
        Some(Event::Failed { failure, .. }) => *failure,
        other => panic!("{other:?}"),
    };
    let data = pdf(2_000);
    let state = mailbox(vec![part("application/pdf", "a.pdf", &data)]);

    let dir = Dir::new("toobig");
    listed(&dir, "a.pdf", 80_000_001);
    worker!(dir, state, counter, connect, worker);
    let commands = state.lock().unwrap().commands.len();
    let events = run_request(&mut worker, fetch("2")).await;
    assert_eq!(failure(&events), Failure::TooBig);
    assert_eq!(state.lock().unwrap().commands.len(), commands);

    let dir = Dir::new("short");
    let (store, account) = listed(&dir, "a.pdf", 1_000_000);
    worker!(dir, state, counter, connect, short);
    let events = run_request(&mut short, fetch("2")).await;
    assert_eq!(failure(&events), Failure::Incomplete);
    assert_eq!(store.attachment_data(account, MSG, "2").unwrap(), None);

    Budget::new(
        &store,
        account,
        Limits::default(),
        Arc::new(ManualClock::new(START)),
    )
    .record(3_000_000_000)
    .unwrap();
    let commands = state.lock().unwrap().commands.len();
    let events = run_request(&mut short, fetch("2")).await;
    assert!(matches!(failure(&events), Failure::Budget { .. }));
    assert_eq!(state.lock().unwrap().commands.len(), commands);
}

#[tokio::test]
async fn attachments_a_dead_connection_is_replaced() {
    let dir = Dir::new("dead");
    let data = pdf(500);
    let state = mailbox(vec![part("application/pdf", "a.pdf", &data)]);
    let store = open_store(&dir.0);
    let account = store.ensure_account(ADDRESS).unwrap();
    save_without_details(&store, account, 20, 1);
    worker!(dir, state, counter, connect, worker);
    run_request(&mut worker, Request::List { message: MSG }).await;
    state.lock().unwrap().drop_connections();
    let events = run_request(&mut worker, fetch("2")).await;
    assert!(
        matches!(events.last(), Some(Event::Saved { .. })),
        "{events:?}"
    );
}

#[tokio::test]
async fn attachments_a_refused_login_is_tried_only_once() {
    let dir = Dir::new("refused");
    let (_store, account) = listed(&dir, "a.pdf", 4);
    let tries = std::cell::Cell::new(0);
    let refuse = || {
        tries.set(tries.get() + 1);
        async { Err::<Session<TestStream>, _>(ImapError::WrongPassword) }
    };
    let mut worker = Worker::new(
        open_store(&dir.0),
        account,
        Limits::default(),
        Arc::new(ManualClock::new(START)),
        ByteCounter::new(),
        refuse,
    );
    for request in [fetch("2"), Request::List { message: MSG }, fetch("2")] {
        let events = run_request(&mut worker, request).await;
        assert!(
            matches!(
                events[..],
                [Event::Failed {
                    failure: Failure::SignIn,
                    ..
                }] | [Event::ListFailed {
                    failure: Failure::SignIn,
                    ..
                }]
            ),
            "{events:?}"
        );
    }
    assert_eq!(tries.get(), 1);
}

// ---- the screen -----------------------------------------------------------

struct Screen {
    dir: Dir,
    writer: Store,
    reader: Store,
    account: i64,
    app: App,
    clock: Instant,
}

fn screen(name: &str, files: &[Attachment]) -> Screen {
    let dir = Dir::new(name);
    let writer = open_store(&dir.0);
    let account = writer.ensure_account(ADDRESS).unwrap();
    save_without_details(&writer, account, 20, files.len().max(1) as u32);
    writer.save_attachment_list(account, MSG, files).unwrap();
    let reader =
        Store::open_reader(&dir.0.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap();
    let mut s = Screen {
        dir,
        writer,
        reader,
        account,
        app: App::new(ADDRESS, true),
        clock: Instant::now(),
    };
    let src = StoreSource {
        store: &s.reader,
        account_id: account,
    };
    s.app.set_status(SyncStatus::UpToDate);
    s.app.refresh(&src);
    s.app.set_width(90);
    s.app.resize(30, &src);
    s.key(KeyCode::Enter);
    s
}

impl Screen {
    fn input(&mut self, input: Input) -> Action {
        let src = StoreSource {
            store: &self.reader,
            account_id: self.account,
        };
        self.clock += Duration::from_secs(1);
        self.app.handle(input, self.clock, &src)
    }

    fn key(&mut self, code: KeyCode) -> Action {
        self.input(Input::Key(KeyEvent::new(code, KeyModifiers::NONE)))
    }

    fn pick(&mut self, number: char) -> Action {
        self.key(KeyCode::Char('a'));
        self.key(KeyCode::Char(number));
        self.key(KeyCode::Enter)
    }

    fn event(&mut self, event: Event) -> Action {
        let src = StoreSource {
            store: &self.reader,
            account_id: self.account,
        };
        self.app.on_attachment(event, START, &src)
    }

    fn lines(&self) -> Vec<String> {
        let area = Rect::new(0, 0, 90, 30);
        let mut buf = Buffer::empty(area);
        list::render(&self.app, area, &mut buf, START, Zone::Local);
        (0..area.height)
            .map(|y| (0..area.width).map(|x| buf[(x, y)].symbol()).collect())
            .collect()
    }

    fn text(&self) -> String {
        self.lines().join("\n")
    }
}

#[test]
fn attachments_are_listed_with_name_and_size_and_pictures_folded() {
    let mut picture = details("logo.png", "image/png", "3", 1_000);
    picture.inline = true;
    let mut s = screen(
        "list",
        &[
            details("report.pdf", "application/pdf", "2", 1_560_000),
            picture,
        ],
    );
    let text = s.text();
    assert!(text.contains("1 attachment:"), "{text}");
    assert!(text.contains("[a1] report.pdf  (about 1.1 MB)"), "{text}");
    assert!(text.contains("▸ 1 picture in the text (i)"), "{text}");
    assert!(!text.contains("logo.png"), "{text}");
    s.key(KeyCode::Char('i'));
    assert!(s.text().contains("[a2] logo.png"), "{}", s.text());
    s.writer
        .save_attachment_data(s.account, MSG, "2", &pdf(2_500))
        .unwrap();
    s.event(Event::Saved {
        message: MSG,
        section: "2".into(),
    });
    assert!(s.text().contains("report.pdf  (2 KB)"), "{}", s.text());
}

#[test]
fn attachments_picking_downloads_then_opens_and_opens_at_once_after() {
    let mut s = screen("pick", &[details("a.pdf", "application/pdf", "2", 1_000)]);
    let action = s.pick('1');
    let Action::Download {
        message,
        section,
        cancel,
    } = action
    else {
        panic!("{action:?}");
    };
    assert_eq!((message, section.as_str()), (MSG, "2"));
    s.event(Event::Progress {
        message: MSG,
        section: "2".into(),
        received: 40,
        total: 100,
    });
    assert!(s.text().contains("downloading 40%"), "{}", s.text());
    s.writer
        .save_attachment_data(s.account, MSG, "2", &pdf(50))
        .unwrap();
    let opened = s.event(Event::Saved {
        message: MSG,
        section: "2".into(),
    });
    let open = Action::OpenFile {
        message: MSG,
        section: "2".into(),
    };
    assert_eq!(opened, open);
    assert!(!cancel.is_cancelled());
    assert_eq!(s.pick('1'), open);
    // A click does the same.
    let row = s.lines().iter().position(|l| l.contains("[a1]")).unwrap();
    let column = s.lines()[row].find("[a1]").unwrap();
    let click = Input::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: column as u16,
        row: row as u16,
        modifiers: KeyModifiers::NONE,
    });
    assert_eq!(s.input(click), open);
}

#[test]
fn attachments_a_download_is_cancelled_by_esc_or_leaving() {
    let mut s = screen("cancel", &[details("a.pdf", "application/pdf", "2", 1_000)]);
    let Action::Download { cancel, .. } = s.pick('1') else {
        panic!("no download");
    };
    s.key(KeyCode::Esc);
    assert!(cancel.is_cancelled());
    assert!(s.app.reader().is_some(), "Esc only cancels");
    assert!(s.text().contains("Download cancelled."), "{}", s.text());
    let Action::Download { cancel, .. } = s.pick('1') else {
        panic!("no download");
    };
    s.key(KeyCode::Char('u'));
    assert!(cancel.is_cancelled());
    let late = s.event(Event::Saved {
        message: MSG,
        section: "2".into(),
    });
    assert_eq!(late, Action::None, "it opened after the person left");
}

#[test]
fn attachments_risky_ones_warn_offer_gmail_and_are_not_downloaded() {
    let mut s = screen("warn", &[details("invoice.sh", "text/x-sh", "2", 100)]);
    assert_eq!(s.pick('1'), Action::None);
    assert_eq!(s.app.reader().unwrap().refused(), Some("invoice.sh"));
    let text = s.text();
    assert!(text.contains("could harm your computer"), "{text}");
    assert!(text.contains("Enter = open in Gmail"), "{text}");
    assert_eq!(
        s.key(KeyCode::Enter),
        Action::Open(web_url(ADDRESS, THREAD))
    );
    s.pick('1');
    assert_eq!(s.key(KeyCode::Esc), Action::None);
    assert_eq!(s.app.reader().unwrap().refused(), None);
}

#[test]
fn attachments_offline_and_missing_names_are_said_plainly() {
    let mut s = screen(
        "offline-screen",
        &[details("a.pdf", "application/pdf", "2", 100)],
    );
    s.pick('1');
    s.event(Event::Failed {
        message: MSG,
        section: "2".into(),
        failure: Failure::Offline,
    });
    assert!(
        s.text()
            .contains("Not downloaded yet, and you are offline."),
        "{}",
        s.text()
    );
    // Saved before step 12: the names are asked for, once.
    let mut s = screen("unnamed", &[]);
    assert_eq!(s.app.take_wanted_lists(), [MSG]);
    assert!(s.app.take_wanted_lists().is_empty());
    assert!(
        s.text().contains("1 attachment (getting names...)"),
        "{}",
        s.text()
    );
    s.event(Event::ListFailed {
        message: MSG,
        failure: Failure::Offline,
    });
    assert!(
        s.text().contains("names appear when online"),
        "{}",
        s.text()
    );
    s.writer
        .save_attachment_list(
            s.account,
            MSG,
            &[details("x.pdf", "application/pdf", "2", 9)],
        )
        .unwrap();
    s.event(Event::Listed { message: MSG });
    assert!(s.text().contains("[a1] x.pdf"), "{}", s.text());
    let _ = &s.dir;
}

// ---- the program ending ---------------------------------------------------

/// The child half: the real screen on a terminal of its own, or a run that
/// ends badly. Does nothing unless a test below started it.
#[test]
fn attachments_child() {
    let Ok(how) = std::env::var("TG_ATT_CHILD") else {
        return;
    };
    let dir = PathBuf::from(std::env::var("TG_ATT_DIR").unwrap());
    // The runtime folder itself is there on a real system.
    fs::create_dir_all(dir.join("run")).unwrap();
    let place = dir.join("run/terminal-gmail");
    if how != "screen" {
        let mut copies = TempCopies::new(place);
        let path = copies.write(MSG, "2", "pdf", b"%PDF-child").unwrap();
        fs::write(dir.join("opened"), path.to_str().unwrap()).unwrap();
        if how == "panic" {
            panic!("on purpose");
        }
        std::thread::sleep(Duration::from_secs(30));
        return;
    }
    let reader =
        Store::open_reader(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap();
    let control = Control::new();
    let (to_screen, from_threads) = terminal_gmail::ui::channel();
    let (downloads, _requests) = std::sync::mpsc::channel();
    let (trash, _trash_requests) = std::sync::mpsc::channel();
    terminal_gmail::ui::spawn_input(to_screen.clone()).unwrap();
    terminal_gmail::ui::spawn_signals(control.clone(), to_screen).unwrap();
    fs::write(dir.join("ready"), "1").unwrap();
    terminal_gmail::ui::run(
        ScreenArgs {
            reader,
            account_id: 1,
            address: ADDRESS.into(),
            downloaded: true,
            control,
            status: SyncStatus::UpToDate,
            started: Instant::now(),
            downloads,
            copies: TempCopies::new(place),
            trash,
        },
        &from_threads,
    )
    .unwrap();
}

fn child(how: &str, dir: &Path) -> Command {
    let mut command = Command::new(std::env::current_exe().unwrap());
    command
        .args(["attachments_child", "--exact", "--nocapture"])
        .env("TG_ATT_CHILD", how)
        .env("TG_ATT_DIR", dir);
    command
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// How many entries the folder for copies holds.
fn left(dir: &Path) -> usize {
    fs::read_dir(dir.join("run/terminal-gmail")).map_or(0, Iterator::count)
}

/// The one file named `attachment.*` somewhere under the folder for copies.
#[cfg(target_os = "macos")]
fn find_copy(root: &Path) -> Option<PathBuf> {
    for entry in fs::read_dir(root).ok()?.flatten() {
        let path = entry.path();
        if path.is_dir() {
            if let Some(found) = find_copy(&path) {
                return Some(found);
            }
        } else if path
            .file_name()
            .is_some_and(|n| n.to_string_lossy().starts_with("attachment."))
        {
            return Some(path);
        }
    }
    None
}

/// A terminal for a child: the end the test types into, and the child's end.
fn terminal() -> (fs::File, OwnedFd) {
    let (mut main, mut side) = (0, 0);
    let size = libc::winsize {
        ws_row: 30,
        ws_col: 100,
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    // SAFETY: two valid numbers for the new descriptors, and a valid size.
    let ok = unsafe {
        libc::openpty(
            &mut main,
            &mut side,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::from_ref(&size).cast_mut(),
        )
    };
    assert_eq!(ok, 0, "no terminal");
    // A child must not inherit these, or closing the window never reaches it.
    for fd in [main, side] {
        // SAFETY: setting a flag on a descriptor that was just opened.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
    }
    // SAFETY: both were just opened and belong to nothing else.
    unsafe { (fs::File::from_raw_fd(main), OwnedFd::from_raw_fd(side)) }
}

/// A child that is ended if the test fails, so none is left behind.
struct Running(std::process::Child);

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// Runs the real screen, opens the attachment with the keys, ends the program
/// in one way, and checks that the copy is gone.
fn screen_ends(how: &str) {
    let dir = Dir::new(&format!("end-{how}"));
    {
        let (store, account) = listed(&dir, "report.pdf", 100);
        store
            .save_attachment_data(account, MSG, "2", &pdf(100))
            .unwrap();
        assert_eq!(account, 1);
    }
    // The only "viewer" the child can find writes down what it was given.
    let bin = dir.0.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let opened = dir.0.join("opened");
    let viewer = bin.join("xdg-open");
    fs::write(
        &viewer,
        format!("#!/bin/sh\necho \"$1\" > '{}'\n", opened.display()),
    )
    .unwrap();
    fs::set_permissions(&viewer, fs::Permissions::from_mode(0o700)).unwrap();

    let (mut keys, side) = terminal();
    let mut command = child("screen", &dir.0);
    command
        .env("PATH", &bin)
        .stdin(Stdio::from(side.try_clone().unwrap()))
        .stdout(Stdio::from(side.try_clone().unwrap()))
        .stderr(Stdio::from(side));
    // SAFETY: only async-signal-safe calls between fork and exec.
    unsafe {
        command.pre_exec(|| {
            if libc::setsid() < 0 || libc::ioctl(0, libc::TIOCSCTTY as _, 0) < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }
    let mut run = Running(command.spawn().unwrap());
    // The `Command` holds the child's end open until it is dropped.
    drop(command);
    // What the screen draws has to be read, or the child blocks.
    let mut out = keys.try_clone().unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = stop.clone();
    let drain = std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        while !stopping.load(Ordering::SeqCst) {
            let mut poll = libc::pollfd {
                fd: out.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid `pollfd`.
            if unsafe { libc::poll(&mut poll, 1, 20) } > 0
                && !out.read(&mut buf).is_ok_and(|n| n > 0)
            {
                break;
            }
        }
    });
    wait_for("the screen", || dir.0.join("ready").exists());
    std::thread::sleep(Duration::from_millis(500));
    for key in ["\r", "a", "1", "\r"] {
        keys.write_all(key.as_bytes()).unwrap();
        std::thread::sleep(Duration::from_millis(150));
    }
    // Linux: the fake `xdg-open` above is what the program runs, and says
    // what it was given. The Mac program runs `/usr/bin/open` by its full
    // path, so no fake can stand in: look for the copy itself instead.
    #[cfg(target_os = "macos")]
    let copy = {
        let root = dir.0.join("run/terminal-gmail");
        let whole =
            |path: &PathBuf| fs::metadata(path).is_ok_and(|m| m.len() == pdf(100).len() as u64);
        wait_for("the copy", || find_copy(&root).is_some_and(|p| whole(&p)));
        find_copy(&root).unwrap()
    };
    #[cfg(not(target_os = "macos"))]
    let copy = {
        wait_for("the viewer", || {
            fs::read_to_string(&opened).is_ok_and(|t| t.ends_with('\n'))
        });
        PathBuf::from(fs::read_to_string(&opened).unwrap().trim())
    };
    assert!(copy.starts_with(&dir.0) && copy.exists(), "{copy:?}");
    assert_eq!(fs::read(&copy).unwrap(), pdf(100));

    let pid = i32::try_from(run.0.id()).unwrap();
    let signal = |number| {
        // SAFETY: the child is ours and still running.
        assert_eq!(unsafe { libc::kill(pid, number) }, 0);
    };
    // Closing every handle on our end is what closing the window does.
    let mut window = Some((keys, stop, drain));
    let type_keys = |window: &mut Option<(fs::File, _, _)>, bytes: &[u8]| {
        window.as_mut().unwrap().0.write_all(bytes).unwrap();
    };
    match how {
        "q" => type_keys(&mut window, b"q"),
        "ctrl-c" => type_keys(&mut window, b"\x03"),
        "window" => {
            let (keys, stop, drain) = window.take().unwrap();
            stop.store(true, Ordering::SeqCst);
            drain.join().unwrap();
            drop(keys);
        }
        "term" => signal(libc::SIGTERM),
        "int" => signal(libc::SIGINT),
        "quit" => signal(libc::SIGQUIT),
        "hup" => signal(libc::SIGHUP),
        _ => unreachable!(),
    }
    wait_for("the program to end", || run.0.try_wait().unwrap().is_some());
    // With the terminal gone the last draw can fail: only the copy matters.
    if how != "window" {
        assert!(run.0.wait().unwrap().success(), "{how}");
    }
    assert!(!copy.exists(), "{how}: the copy is still there");
    assert_eq!(left(&dir.0), 0, "{how}");
    if let Some((_, stop, drain)) = window {
        stop.store(true, Ordering::SeqCst);
        drain.join().unwrap();
    }
}

#[test]
fn attachments_copies_are_gone_after_quitting() {
    screen_ends("q");
    screen_ends("ctrl-c");
}

#[test]
fn attachments_copies_are_gone_after_a_signal_or_a_closed_window() {
    for how in ["term", "int", "quit", "hup", "window"] {
        screen_ends(how);
    }
}

#[test]
fn attachments_copies_are_gone_after_a_panic() {
    let dir = Dir::new("panic");
    let status = child("panic", &dir.0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success());
    assert!(dir.0.join("opened").exists(), "no copy was made");
    assert_eq!(left(&dir.0), 0);
}

/// The next start of the real program removes what a killed run left. The
/// command used (`import` of a file that is not there) stops before it looks
/// at any key, database or network.
#[test]
fn attachments_copies_left_by_a_kill_are_removed_at_the_next_start() {
    let dir = Dir::new("kill");
    let mut run = Running(
        child("kill", &dir.0)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
    );
    let opened = dir.0.join("opened");
    wait_for("the copy", || {
        fs::read_to_string(&opened).is_ok_and(|t| !t.is_empty())
    });
    run.0.kill().unwrap();
    run.0.wait().unwrap();
    let copy = PathBuf::from(fs::read_to_string(&opened).unwrap());
    assert!(copy.exists(), "a killed run cannot clean up");

    let status = Command::new(env!("CARGO_BIN_EXE_tmail"))
        .args(["import", "/nonexistent/file.mbox"])
        .env("TERMINAL_GMAIL_DATA_DIR", dir.0.join("data"))
        .env("XDG_RUNTIME_DIR", dir.0.join("run"))
        .env("HOME", &dir.0)
        .env("DBUS_SESSION_BUS_ADDRESS", "unix:path=/nonexistent")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .unwrap();
    assert!(!status.success());
    assert!(!copy.exists(), "the leftover copy is still there");
    assert_eq!(left(&dir.0), 0);
}
