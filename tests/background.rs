//! Step 17: the background download, with the real `tgm` program started as
//! the hidden copy and the Gmail-like fake behind a local socket. No real
//! mailbox, keyring or database is touched: every test has its own temporary
//! folder (the default one, so file modes are real) and its own keyring
//! (none, or a folder of files).
//!
//! Debug builds only: the test hooks that point the hidden copy at the fake
//! do not exist in a release build.
//!
//! Every test that starts a copy has a guard that always asks it to stop and
//! waits for the lock, even when an assertion fails, so no process is left
//! holding a temporary folder. The copy's output goes nowhere, never to the
//! test harness. Every wait is for the event asserted on (the status file
//! says `waiting`, `finished`, ...), never for a sleep or an earlier write.
#![cfg(debug_assertions)]

mod fake_imap;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use fake_imap::{Behaviour, GmailOptions, GmailState, connect_again, start_gmail};
use terminal_gmail::background::{
    self, ErrorWord, Keyring, Settings, StartInput, State, StatusFile, TEST_ADDRESS_VARIABLE,
    TEST_DISK_FULL_VARIABLE,
};
use terminal_gmail::lock::{Probe, Who, WriterLock, probe};
use terminal_gmail::secrets::{AccountKey, key_from_passphrase};
use terminal_gmail::store::Store;
use terminal_gmail::sync::budget::{
    Budget, Limits, SystemClock, TEST_BATCH_VARIABLE, TEST_LIMIT_VARIABLE, TEST_WINDOW_VARIABLE,
};

use terminal_gmail::window_lock::{WindowLock, WindowLockError};

const ADDRESS: &str = "someone@example.test";
/// The Gmail app password the tests save. Must never show up in a file.
const SECRET: &str = "zqxjvkwpmbtnrhgf";
/// The passphrase of the tests. Must never show up in a file or in `/proc`.
const PASSPHRASE: &str = "correct horse battery staple";

// ---------------------------------------------------------------------------
// The fake server behind a socket
// ---------------------------------------------------------------------------

#[derive(Clone, Copy)]
enum Plan {
    Normal,
    /// The first connection is closed (no answer) after this many metadata
    /// fetches. Later connections are normal.
    DropFirst(usize),
    /// Every login is refused like a wrong app password.
    RefuseLogin,
}

struct Server {
    address: String,
    state: Arc<Mutex<GmailState>>,
    /// How many connections (and so logins) the copy made.
    accepts: Arc<AtomicUsize>,
}

/// A fake Gmail with `extra` plain messages more than its four, listening on
/// a local port. It runs on its own thread, so the test may block.
fn serve(extra: u32, plan: Plan) -> Server {
    let (tx, rx) = std::sync::mpsc::channel();
    let accepts = Arc::new(AtomicUsize::new(0));
    let counted = Arc::clone(&accepts);
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let address = listener.local_addr().unwrap().to_string();
            let first = start_gmail(GmailOptions::default());
            let state = Arc::clone(&first.state);
            drop(first.stream);
            state.lock().unwrap().add_simple(extra);
            tx.send((address, Arc::clone(&state))).unwrap();
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    continue;
                };
                let n = counted.fetch_add(1, Ordering::SeqCst);
                let client = match plan {
                    Plan::RefuseLogin => fake_imap::start(Behaviour::RejectPassword).stream,
                    Plan::DropFirst(after) if n == 0 => connect_again(
                        &state,
                        GmailOptions {
                            drop_after_meta_fetches: Some(after),
                            ..GmailOptions::default()
                        },
                    ),
                    _ => connect_again(&state, GmailOptions::default()),
                };
                tokio::spawn(async move {
                    // Like a network connection: when either side ends, both do.
                    let (mut from_socket, mut to_socket) = socket.into_split();
                    let (mut from_pipe, mut to_pipe) = tokio::io::split(client);
                    tokio::select! {
                        _ = tokio::io::copy(&mut from_socket, &mut to_pipe) => {}
                        _ = tokio::io::copy(&mut from_pipe, &mut to_socket) => {}
                    }
                });
            }
        });
    });
    let (address, state) = rx.recv().unwrap();
    Server {
        address,
        state,
        accepts,
    }
}

impl Server {
    /// Every UID that a body was read for, in order.
    fn fetched_uids(&self) -> Vec<u32> {
        let st = self.state.lock().unwrap();
        st.sections_fetched.iter().map(|(uid, _)| *uid).collect()
    }

    fn mailbox_size(&self) -> u32 {
        self.state.lock().unwrap().all_mail_count()
    }

    fn accepted(&self) -> usize {
        self.accepts.load(Ordering::SeqCst)
    }
}

// ---------------------------------------------------------------------------
// A data folder with an encrypted database
// ---------------------------------------------------------------------------

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("tg-bgtest-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

/// A data folder in passphrase mode: `mail.db` is encrypted with the test
/// passphrase and holds the app password.
fn passphrase_folder(name: &str) -> Folder {
    let dir = temp_dir(name);
    let key = key_from_passphrase(PASSPHRASE).unwrap();
    let store = Store::open(&dir.join("mail.db"), &key).unwrap();
    store.ensure_account(ADDRESS).unwrap();
    store
        .set_app_password(&AccountKey::new(ADDRESS).unwrap(), SECRET)
        .unwrap();
    drop(store);
    Folder {
        dir,
        keyring: Keyring::Missing,
    }
}

/// A data folder in keyring mode, with the keyring a folder of files.
fn keyring_folder(name: &str) -> Folder {
    let dir = temp_dir(name);
    let slots = temp_dir(&format!("{name}-slots"));
    let hex = "0123456789abcdef".repeat(4);
    fs::write(slots.join("database-key"), &hex).unwrap();
    let account = AccountKey::new(ADDRESS).unwrap();
    let slot: String = account
        .row_name()
        .bytes()
        .map(|b| format!("{b:02x}"))
        .collect();
    fs::write(slots.join(format!("app-password-{slot}")), SECRET).unwrap();
    struct FileSlot(PathBuf);
    impl terminal_gmail::secrets::KeyStore for FileSlot {
        fn load(&self) -> Result<Option<String>, terminal_gmail::secrets::SecretsError> {
            Ok(fs::read_to_string(&self.0).ok())
        }
        fn save(&self, _: &str) -> Result<(), terminal_gmail::secrets::SecretsError> {
            unreachable!()
        }
        fn delete(&self) -> Result<(), terminal_gmail::secrets::SecretsError> {
            unreachable!()
        }
    }
    let key =
        terminal_gmail::secrets::key_from_keyring(&FileSlot(slots.join("database-key"))).unwrap();
    let store = Store::open(&dir.join("mail.db"), &key).unwrap();
    store.ensure_account(ADDRESS).unwrap();
    drop(store);
    Folder {
        dir,
        keyring: Keyring::Folder(slots),
    }
}

struct Folder {
    dir: PathBuf,
    keyring: Keyring,
}

/// Always asks a running copy to stop and waits for it, then deletes the
/// folder (only when the lock is free, so Windows is not left with an open
/// file).
impl Drop for Folder {
    fn drop(&mut self) {
        let _ = background::stop(&self.dir, Duration::from_secs(30));
        if matches!(probe(&self.dir), Ok(Probe::Free)) {
            let _ = fs::remove_dir_all(&self.dir);
            if let Keyring::Folder(slots) = &self.keyring {
                let _ = fs::remove_dir_all(slots);
            }
        }
    }
}

impl Folder {
    fn settings(&self, server: &Server, limits: &[(&str, &str)]) -> Settings {
        let mut env = vec![(TEST_ADDRESS_VARIABLE.to_string(), server.address.clone())];
        env.extend(limits.iter().map(|(k, v)| (k.to_string(), v.to_string())));
        Settings {
            dir: self.dir.clone(),
            exe: PathBuf::from(env!("CARGO_BIN_EXE_tgm")),
            keyring: self.keyring.clone(),
            env,
            wait: Duration::from_secs(30),
            watch: false,
        }
    }

    /// Starts the copy the way `tgm background start` does, typing the test
    /// passphrase if one is asked for.
    fn start(&self, server: &Server, limits: &[(&str, &str)]) -> Result<String, String> {
        let mut ask = || Ok(Some(PASSPHRASE.to_string()));
        let mut input = StartInput {
            has_terminal: true,
            read_passphrase: &mut ask,
        };
        background::start(&self.settings(server, limits), &mut input)
    }

    fn status(&self) -> Option<StatusFile> {
        background::read_status(&self.dir)
    }

    /// Waits until the status file says something that `wanted` accepts.
    fn wait_for(&self, what: &str, wanted: impl Fn(&StatusFile) -> bool) -> StatusFile {
        let began = Instant::now();
        loop {
            if let Some(file) = self.status().filter(&wanted) {
                return file;
            }
            assert!(
                began.elapsed() < Duration::from_secs(90),
                "timed out waiting for: {what}. Status: {}",
                background::status(&self.dir)
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    fn wait_for_state(&self, state: State) -> StatusFile {
        self.wait_for(&format!("{state:?}"), |f| f.state == state)
    }

    fn wait_until_free(&self) {
        let began = Instant::now();
        while !matches!(probe(&self.dir), Ok(Probe::Free)) {
            assert!(
                began.elapsed() < Duration::from_secs(60),
                "lock never freed"
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    /// How many messages are saved. Only while no copy runs.
    fn saved(&self, key: &terminal_gmail::secrets::DbKey) -> u32 {
        let store = Store::open(&self.dir.join("mail.db"), key).unwrap();
        let account = store.ensure_account(ADDRESS).unwrap();
        store.account_message_count(account).unwrap()
    }

    /// The UIDs of the saved messages. Only while no copy runs.
    fn stored_uids(&self, key: &terminal_gmail::secrets::DbKey) -> HashSet<u32> {
        let store = Store::open(&self.dir.join("mail.db"), key).unwrap();
        let account = store.ensure_account(ADDRESS).unwrap();
        store
            .stored_ids(account)
            .unwrap()
            .values()
            .flatten()
            .copied()
            .collect()
    }

    /// Everything in the folder that is not the database, as bytes.
    fn side_files(&self) -> Vec<(String, Vec<u8>)> {
        let mut found = Vec::new();
        for entry in fs::read_dir(&self.dir).unwrap().flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            if name.starts_with("mail.db") {
                continue;
            }
            if let Ok(bytes) = fs::read(entry.path()) {
                found.push((name, bytes));
            }
        }
        found
    }
}

/// Small download limits that make the copy wait after a first batch: the
/// day's few kilobytes are spent, and the day is an hour long.
const SLOW: &[(&str, &str)] = &[
    (TEST_LIMIT_VARIABLE, "4000"),
    (TEST_WINDOW_VARIABLE, "3600"),
    (TEST_BATCH_VARIABLE, "3"),
];

/// Nothing is held back.
const FREE: &[(&str, &str)] = &[(TEST_BATCH_VARIABLE, "4")];

fn key() -> terminal_gmail::secrets::DbKey {
    key_from_passphrase(PASSPHRASE).unwrap()
}

fn assert_no_secrets_in_files(folder: &Folder) {
    let needles = [
        PASSPHRASE,
        SECRET,
        "Subject 100",
        "Body of 100",
        "example.test",
    ];
    for (name, bytes) in folder.side_files() {
        let text = String::from_utf8_lossy(&bytes);
        for needle in needles {
            assert!(!text.contains(needle), "{name} contains {needle:?}");
        }
    }
}

/// A message is read in two parts (its header and its text), so every UID is
/// fetched twice by one download. A message that was downloaded again would
/// show four times.
fn no_repeats(uids: &[u32]) {
    let mut counts = std::collections::HashMap::new();
    for uid in uids {
        *counts.entry(uid).or_insert(0) += 1;
    }
    for (uid, n) in counts {
        assert_eq!(
            n, 2,
            "UID {uid} was fetched {n} times in all (2 parts = once)"
        );
    }
}

// ---------------------------------------------------------------------------
// One copy at a time
// ---------------------------------------------------------------------------

#[test]
fn background_a_second_start_says_it_is_already_running() {
    let server = serve(40, Plan::Normal);
    let folder = passphrase_folder("twice");
    let said = folder.start(&server, SLOW).unwrap();
    assert!(
        said.starts_with("Background download started (process "),
        "{said}"
    );
    folder.wait_for_state(State::Waiting);
    let again = folder.start(&server, SLOW).unwrap();
    assert!(again.contains("already running"), "{again}");
    // One login in all.
    assert_eq!(server.accepted(), 1);
}

/// The hidden copy is started while a window holds the window lock, as after
/// quit. When the window ends, a new window must start at once: the copy must
/// not have inherited the lock.
#[test]
fn background_the_hidden_copy_does_not_keep_the_window_lock() {
    let server = serve(40, Plan::Normal);
    let folder = passphrase_folder("window-lock");
    let window = WindowLock::acquire(&folder.dir).unwrap();
    folder.start(&server, SLOW).unwrap();
    folder.wait_for_state(State::Waiting);
    drop(window);
    // The copy is still alive (it holds the writer lock) and the window lock
    // is free.
    assert!(matches!(probe(&folder.dir), Ok(Probe::Busy(_))));
    let again = WindowLock::acquire(&folder.dir);
    assert!(
        !matches!(again, Err(WindowLockError::Busy)),
        "the hidden copy kept the window lock"
    );
}

#[test]
fn background_start_while_the_window_holds_the_lock_names_the_window_at_once() {
    let server = serve(5, Plan::Normal);
    let folder = passphrase_folder("window");
    let _window = WriterLock::acquire(&folder.dir, Who::Sync).unwrap();
    let began = Instant::now();
    let said = folder.start(&server, FREE).unwrap_err();
    assert!(said.contains("A tgm window is syncing"), "{said}");
    assert!(said.contains("tgm background start"), "{said}");
    assert!(began.elapsed() < Duration::from_secs(5), "it waited");
    assert_eq!(server.accepted(), 0);
    assert!(folder.status().is_none());
}

#[test]
fn background_the_window_is_told_the_download_runs_and_how_to_stop_it() {
    let server = serve(40, Plan::Normal);
    let folder = passphrase_folder("windowtext");
    folder.start(&server, SLOW).unwrap();
    folder.wait_for_state(State::Waiting);
    let (tx, rx) = std::sync::mpsc::channel();
    let control = terminal_gmail::sync::runner::Control::new();
    let waiter = {
        let (dir, control) = (folder.dir.clone(), control.clone());
        std::thread::spawn(move || {
            terminal_gmail::sync::runner::wait_for_lock(
                &dir,
                &control,
                &tx,
                Duration::from_millis(20),
            )
        })
    };
    let said = rx.recv_timeout(Duration::from_secs(10)).unwrap();
    let terminal_gmail::sync::runner::SyncMsg::Status(
        terminal_gmail::sync::runner::SyncStatus::NotSyncing(text),
    ) = said
    else {
        panic!("{said:?}");
    };
    assert!(text.contains("The background download (process "), "{text}");
    assert!(
        text.contains("changes are saved and go out after"),
        "{text}"
    );
    assert!(text.contains("tgm background stop"), "{text}");
    control.quit();
    assert!(waiter.join().unwrap().is_none());
}

// ---------------------------------------------------------------------------
// Stop, resume, crash
// ---------------------------------------------------------------------------

#[test]
fn background_stop_ends_the_copy_and_a_later_start_resumes_without_repeats() {
    let server = serve(40, Plan::Normal);
    let folder = passphrase_folder("stop");
    folder.start(&server, SLOW).unwrap();
    folder.wait_for_state(State::Waiting);
    let said = background::stop(&folder.dir, Duration::from_secs(30)).unwrap();
    assert!(said.starts_with("Stopped. "), "{said}");
    assert!(matches!(probe(&folder.dir), Ok(Probe::Free)));
    assert_eq!(folder.status().unwrap().state, State::Stopped);
    assert!(!folder.dir.join(background::STOP_FILE).exists());
    let first = server.fetched_uids();
    assert!(!first.is_empty());
    let saved_before = folder.saved(&key());
    assert!(saved_before > 0 && saved_before < server.mailbox_size());

    folder.start(&server, FREE).unwrap();
    folder.wait_for_state(State::Finished);
    folder.wait_until_free();
    let all = server.fetched_uids();
    // Every message was fetched once in all: the stored ones were not asked
    // for again, and the rest were.
    no_repeats(&all);
    assert_eq!(all.len() as u32, 2 * server.mailbox_size());
    assert_eq!(folder.saved(&key()), server.mailbox_size());
    assert_no_secrets_in_files(&folder);
}

#[test]
fn background_stop_with_nothing_running_says_so() {
    let folder = passphrase_folder("stopnone");
    let said = background::stop(&folder.dir, Duration::from_secs(1)).unwrap();
    assert_eq!(said, "No background download is running.");
}

#[test]
fn background_old_files_do_not_stop_or_fake_a_new_copy() {
    let server = serve(5, Plan::Normal);
    let folder = passphrase_folder("stale");
    // What a killed copy leaves: a stop request for a dead process and a
    // status that says it is downloading.
    fs::write(folder.dir.join(background::STOP_FILE), "999999\n").unwrap();
    let old = StatusFile {
        state: State::Downloading,
        pid: 1,
        saved: 1,
        total: 9,
        retry_at: None,
        why: None,
        error: None,
        at: 1,
        unsent: 0,
        held: 0,
    };
    fs::write(folder.dir.join(background::STATUS_FILE), old.render()).unwrap();
    let said = folder.start(&server, FREE).unwrap();
    // The first word came from the new copy, not the old file.
    let pid: u32 = said
        .split("process ")
        .nth(1)
        .and_then(|rest| rest.split(')').next())
        .and_then(|n| n.parse().ok())
        .unwrap_or_else(|| panic!("{said}"));
    assert_ne!(pid, 1);
    let done = folder.wait_for_state(State::Finished);
    assert_eq!(done.pid, pid);
    assert_eq!(folder.saved(&key()), server.mailbox_size());
}

#[cfg(unix)]
#[test]
fn background_a_killed_copy_is_reported_and_the_next_start_resumes() {
    let server = serve(40, Plan::Normal);
    let folder = passphrase_folder("killed");
    folder.start(&server, SLOW).unwrap();
    let running = folder.wait_for_state(State::Waiting);
    // SAFETY: ends the copy this test started.
    unsafe { libc::kill(running.pid as i32, libc::SIGKILL) };
    folder.wait_until_free();
    let said = background::status(&folder.dir);
    assert!(said.contains("stopped unexpectedly"), "{said}");
    assert!(said.contains("log file"), "{said}");
    let budget_used = {
        let store = Store::open(&folder.dir.join("mail.db"), &key()).unwrap();
        let account = store.ensure_account(ADDRESS).unwrap();
        Budget::new(&store, account, Limits::default(), Arc::new(SystemClock))
            .used()
            .unwrap()
    };
    assert!(budget_used > 0, "the bytes read were counted");

    let said = folder.start(&server, FREE).unwrap();
    assert!(said.starts_with("Background download started"), "{said}");
    folder.wait_for_state(State::Finished);
    folder.wait_until_free();
    // No message twice, and none missing.
    no_repeats(&server.fetched_uids());
    assert_eq!(folder.saved(&key()), server.mailbox_size());
}

// ---------------------------------------------------------------------------
// The budget, a refused login, a dropped connection, a full disk
// ---------------------------------------------------------------------------

#[test]
fn background_the_daily_limit_makes_it_wait_and_a_restart_keeps_the_count() {
    let server = serve(40, Plan::Normal);
    let folder = passphrase_folder("budget");
    folder.start(&server, SLOW).unwrap();
    let waiting = folder.wait_for_state(State::Waiting);
    assert!(waiting.retry_at.is_some());
    let said = background::status(&folder.dir);
    assert!(
        said.starts_with("Waiting: today's download limit is reached."),
        "{said}"
    );
    assert!(said.contains("Continues at "), "{said}");
    background::stop(&folder.dir, Duration::from_secs(30)).unwrap();
    let used = |folder: &Folder| {
        let store = Store::open(&folder.dir.join("mail.db"), &key()).unwrap();
        let account = store.ensure_account(ADDRESS).unwrap();
        Budget::new(
            &store,
            account,
            Limits {
                daily_bytes: 4000,
                window_secs: 3600,
                batch_size: Some(3),
            },
            Arc::new(SystemClock),
        )
        .used()
        .unwrap()
    };
    let before = used(&folder);
    let fetched = server.fetched_uids().len();
    // Same limit again: the day's bytes are still spent, so it waits at once
    // and fetches nothing.
    folder.start(&server, SLOW).unwrap();
    folder.wait_for_state(State::Waiting);
    assert_eq!(server.fetched_uids().len(), fetched);
    background::stop(&folder.dir, Duration::from_secs(30)).unwrap();
    assert!(used(&folder) >= before);
}

#[test]
fn background_a_refused_login_ends_it_at_once_and_nothing_retries() {
    let server = serve(5, Plan::RefuseLogin);
    let folder = passphrase_folder("refused");
    let said = folder.start(&server, FREE).unwrap_err();
    assert_eq!(said, ErrorWord::LoginRefused.explain());
    folder.wait_until_free();
    assert_eq!(
        background::status(&folder.dir),
        ErrorWord::LoginRefused.explain()
    );
    // One login, and no more after a moment.
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(server.accepted(), 1);
    assert_no_secrets_in_files(&folder);
}

#[test]
fn background_a_dropped_connection_is_replaced_and_it_finishes() {
    let server = serve(12, Plan::DropFirst(1));
    let folder = passphrase_folder("drop");
    folder.start(&server, FREE).unwrap();
    folder.wait_for_state(State::Finished);
    folder.wait_until_free();
    // One login for the first connection, one for the reconnect, no loop.
    assert_eq!(server.accepted(), 2);
    assert_eq!(folder.saved(&key()), server.mailbox_size());
    no_repeats(&server.fetched_uids());
}

#[test]
fn background_a_full_disk_ends_with_a_word_and_a_restart_resumes() {
    let server = serve(20, Plan::Normal);
    let folder = passphrase_folder("diskfull");
    let limits = [(TEST_BATCH_VARIABLE, "3"), (TEST_DISK_FULL_VARIABLE, "1")];
    folder.start(&server, &limits).unwrap();
    let ended = folder.wait_for_state(State::Error);
    assert_eq!(ended.error, Some(ErrorWord::DiskFull));
    folder.wait_until_free();
    assert_eq!(
        background::status(&folder.dir),
        ErrorWord::DiskFull.explain()
    );
    // It did not loop: one login.
    assert_eq!(server.accepted(), 1);
    let saved = folder.saved(&key());
    assert!(saved > 0 && saved < server.mailbox_size());
    let stored = folder.stored_uids(&key());
    let fetched_before = server.fetched_uids().len();

    folder.start(&server, FREE).unwrap();
    folder.wait_for_state(State::Finished);
    folder.wait_until_free();
    // The batch that was cut off may be asked for again; what was saved is not.
    let after = server.fetched_uids();
    for uid in &after[fetched_before..] {
        assert!(
            !stored.contains(uid),
            "UID {uid} was saved and fetched again"
        );
    }
    assert_eq!(folder.saved(&key()), server.mailbox_size());
}

// ---------------------------------------------------------------------------
// Passphrase and keyring
// ---------------------------------------------------------------------------

#[test]
fn background_a_wrong_passphrase_is_caught_before_anything_starts() {
    let server = serve(5, Plan::Normal);
    let folder = passphrase_folder("wrongpass");
    let mut ask = || Ok(Some("not the passphrase".to_string()));
    let mut input = StartInput {
        has_terminal: true,
        read_passphrase: &mut ask,
    };
    let said = background::start(&folder.settings(&server, FREE), &mut input).unwrap_err();
    assert!(said.contains("did not open your saved mail"), "{said}");
    assert_eq!(server.accepted(), 0);
    assert!(folder.status().is_none());
    assert!(matches!(probe(&folder.dir), Ok(Probe::Free)));
    assert_no_secrets_in_files(&folder);
}

#[test]
fn background_without_a_keyring_or_a_terminal_it_refuses() {
    let server = serve(5, Plan::Normal);
    let folder = passphrase_folder("noterminal");
    let mut ask = || -> Result<Option<String>, String> { panic!("asked without a terminal") };
    let mut input = StartInput {
        has_terminal: false,
        read_passphrase: &mut ask,
    };
    let said = background::start(&folder.settings(&server, FREE), &mut input).unwrap_err();
    assert!(said.contains("needs a terminal"), "{said}");
    assert_eq!(server.accepted(), 0);
}

#[test]
fn background_a_cancelled_prompt_starts_nothing() {
    let server = serve(5, Plan::Normal);
    let folder = passphrase_folder("cancel");
    let mut ask = || Ok(None);
    let mut input = StartInput {
        has_terminal: true,
        read_passphrase: &mut ask,
    };
    let said = background::start(&folder.settings(&server, FREE), &mut input).unwrap_err();
    assert_eq!(said, "Cancelled.");
    assert_eq!(server.accepted(), 0);
}

#[test]
fn background_a_copy_that_gets_no_passphrase_ends_with_a_word() {
    let folder = passphrase_folder("nopass");
    let end = background::run(&folder.dir, &Keyring::Missing, std::io::empty(), false);
    assert_eq!(end, background::End::Error(ErrorWord::NoPassphrase));
    let file = folder.status().unwrap();
    assert_eq!(file.state, State::Error);
    assert_eq!(file.error, Some(ErrorWord::NoPassphrase));
    // The lock is free again.
    assert!(matches!(probe(&folder.dir), Ok(Probe::Free)));
}

#[test]
fn background_passphrase_mode_saves_into_the_encrypted_database_and_nowhere_else() {
    let server = serve(10, Plan::Normal);
    let folder = passphrase_folder("encrypted");
    folder.start(&server, FREE).unwrap();
    folder.wait_for_state(State::Finished);
    folder.wait_until_free();
    assert_eq!(folder.saved(&key()), server.mailbox_size());
    // The wrong key opens nothing.
    let wrong = key_from_passphrase("another passphrase").unwrap();
    assert!(Store::open(&folder.dir.join("mail.db"), &wrong).is_err());
    // No file in the folder is a plain SQLite database.
    for entry in fs::read_dir(&folder.dir).unwrap().flatten() {
        if let Ok(bytes) = fs::read(entry.path()) {
            assert!(
                !bytes.starts_with(b"SQLite format 3\0"),
                "{:?} is a plain database",
                entry.file_name()
            );
        }
    }
    // The only extra files are the known small ones.
    let known = [
        "writer.lock",
        "writer.lock.who",
        background::STATUS_FILE,
        "terminal-gmail.log",
    ];
    for (name, _) in folder.side_files() {
        assert!(known.contains(&name.as_str()), "unexpected file {name}");
    }
    assert_no_secrets_in_files(&folder);
}

#[test]
fn background_keyring_mode_asks_for_nothing_and_saves_the_mail() {
    let server = serve(10, Plan::Normal);
    let folder = keyring_folder("keyring");
    let mut ask = || -> Result<Option<String>, String> { panic!("asked in keyring mode") };
    let mut input = StartInput {
        has_terminal: false,
        read_passphrase: &mut ask,
    };
    let said = background::start(&folder.settings(&server, FREE), &mut input).unwrap();
    assert!(said.starts_with("Background download started"), "{said}");
    folder.wait_for_state(State::Finished);
    folder.wait_until_free();
    let hex = "0123456789abcdef".repeat(4);
    struct Fixed(String);
    impl terminal_gmail::secrets::KeyStore for Fixed {
        fn load(&self) -> Result<Option<String>, terminal_gmail::secrets::SecretsError> {
            Ok(Some(self.0.clone()))
        }
        fn save(&self, _: &str) -> Result<(), terminal_gmail::secrets::SecretsError> {
            unreachable!()
        }
        fn delete(&self) -> Result<(), terminal_gmail::secrets::SecretsError> {
            unreachable!()
        }
    }
    let key = terminal_gmail::secrets::key_from_keyring(&Fixed(hex)).unwrap();
    assert_eq!(folder.saved(&key), server.mailbox_size());
    assert_no_secrets_in_files(&folder);
}

#[cfg(target_os = "linux")]
#[test]
fn background_the_passphrase_is_not_in_the_command_line_or_the_environment() {
    let server = serve(40, Plan::Normal);
    let folder = passphrase_folder("proc");
    folder.start(&server, SLOW).unwrap();
    let running = folder.wait_for_state(State::Waiting);
    for name in ["cmdline", "environ"] {
        let bytes = fs::read(format!("/proc/{}/{name}", running.pid)).unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains(PASSPHRASE), "{name} has the passphrase");
        assert!(
            !text.contains("battery"),
            "{name} has part of the passphrase"
        );
        assert!(!text.contains(SECRET), "{name} has the app password");
    }
}

// ---------------------------------------------------------------------------
// Unix: a new session, no hang-up, private files
// ---------------------------------------------------------------------------

#[cfg(unix)]
#[test]
fn background_the_copy_is_in_its_own_session_and_ignores_a_hangup() {
    use std::os::unix::fs::PermissionsExt;
    let server = serve(40, Plan::Normal);
    let folder = passphrase_folder("session");
    folder.start(&server, SLOW).unwrap();
    let running = folder.wait_for_state(State::Waiting);
    let pid = running.pid as i32;
    // SAFETY: only reads the session number of the copy this test started.
    assert_eq!(
        unsafe { libc::getsid(pid) },
        pid,
        "not its own session leader"
    );
    // SAFETY: sends a hang-up to the copy this test started.
    unsafe { libc::kill(pid, libc::SIGHUP) };
    std::thread::sleep(Duration::from_millis(400));
    assert!(matches!(probe(&folder.dir), Ok(Probe::Busy(Some(h))) if h.who == Who::Background));
    // The files the copy made are private, the log too.
    for name in [
        background::STATUS_FILE,
        "terminal-gmail.log",
        "writer.lock",
        "writer.lock.who",
    ] {
        let mode = fs::metadata(folder.dir.join(name))
            .unwrap_or_else(|_| panic!("{name} missing"))
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600, "{name}");
    }
}

// ---------------------------------------------------------------------------
// The commands, as typed
// ---------------------------------------------------------------------------

fn tgm(dir: &Path, args: &[&str]) -> std::process::Output {
    std::process::Command::new(env!("CARGO_BIN_EXE_tgm"))
        .args(args)
        .env("TERMINAL_GMAIL_DATA_DIR", dir)
        .env(background::TEST_KEYRING_VARIABLE, "none")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap()
}

#[test]
fn background_the_commands_print_plain_lines() {
    let folder = passphrase_folder("cli");
    let out = tgm(&folder.dir, &["background", "status"]);
    assert!(out.status.success());
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        text.starts_with("No background download is running."),
        "{text}"
    );
    let out = tgm(&folder.dir, &["background", "stop"]);
    assert!(out.status.success());
    // No keyring and no terminal: `start` refuses and says why.
    let out = tgm(&folder.dir, &["background", "start"]);
    assert!(!out.status.success());
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("needs a terminal"), "{text}");
    // No saved mail yet.
    let empty = temp_dir("cli-empty");
    let out = tgm(&empty, &["background", "start"]);
    let text = String::from_utf8_lossy(&out.stderr);
    assert!(text.contains("There is no saved mail yet"), "{text}");
    let _ = fs::remove_dir_all(&empty);
}

#[test]
fn background_the_help_names_the_commands_and_hides_the_hidden_one() {
    let folder = passphrase_folder("help");
    let out = tgm(&folder.dir, &["--help"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(text.contains("tgm background start|stop|status"), "{text}");
    assert!(text.contains("background start"), "{text}");
    assert!(!text.contains("background run"), "{text}");
}

// ---------------------------------------------------------------------------
// Watch mode (notifications)
// ---------------------------------------------------------------------------

/// A keyring folder whose focus view shows the fake's sender, and a place for
/// the popups that is not inside it.
fn watched_folder(name: &str) -> (Folder, PathBuf) {
    let folder = keyring_folder(name);
    let Keyring::Folder(slots) = &folder.keyring else {
        unreachable!()
    };
    let hex = fs::read_to_string(slots.join("database-key")).unwrap();
    struct Hex(String);
    impl terminal_gmail::secrets::KeyStore for Hex {
        fn load(&self) -> Result<Option<String>, terminal_gmail::secrets::SecretsError> {
            Ok(Some(self.0.clone()))
        }
        fn save(&self, _: &str) -> Result<(), terminal_gmail::secrets::SecretsError> {
            unreachable!()
        }
        fn delete(&self) -> Result<(), terminal_gmail::secrets::SecretsError> {
            unreachable!()
        }
    }
    let key = terminal_gmail::secrets::key_from_keyring(&Hex(hex)).unwrap();
    let store = Store::open(&folder.dir.join("mail.db"), &key).unwrap();
    let account = store.ensure_account(ADDRESS).unwrap();
    store
        .focus_add_address(account, "sender@example.test")
        .unwrap();
    drop(store);
    let popups = temp_dir(&format!("{name}-popups")).join("popups");
    (folder, popups)
}

fn start_watching(folder: &Folder, server: &Server, popups: &Path) -> Result<String, String> {
    let mut settings = folder.settings(server, FREE);
    settings.watch = true;
    let file = popups.to_str().unwrap().to_string();
    settings
        .env
        .push((terminal_gmail::notify::TEST_FILE_VAR.to_string(), file));
    let mut ask = || Err("nothing to ask".to_string());
    let mut input = StartInput {
        has_terminal: false,
        read_passphrase: &mut ask,
    };
    background::start(&settings, &mut input)
}

/// Waits until `count` popups are written, and gives their lines.
fn wait_for_popups(popups: &Path, count: usize) -> Vec<String> {
    let began = Instant::now();
    loop {
        let text = fs::read_to_string(popups).unwrap_or_default();
        if text.matches('\n').count() >= count {
            return text.lines().map(str::to_string).collect();
        }
        assert!(
            began.elapsed() < Duration::from_secs(90),
            "timed out waiting for {count} popups"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// One unread email arrives in the inbox, dated now.
fn new_in_inbox(state: &mut GmailState) -> u64 {
    let id = state.arrive(1)[0];
    let mail = state.messages.iter_mut().find(|m| m.msg_id == id).unwrap();
    mail.in_inbox = true;
    mail.internal_date = chrono::Utc::now()
        .format("%d-%b-%Y %H:%M:%S +0000")
        .to_string();
    id
}

#[test]
fn background_watching_shows_one_popup_per_new_mail_also_after_a_cut_line() {
    let (folder, popups) = watched_folder("watch");
    let server = serve(0, Plan::Normal);
    start_watching(&folder, &server, &popups).unwrap();
    folder.wait_for_state(State::Watching);

    let first = {
        let mut state = server.state.lock().unwrap();
        let id = new_in_inbox(&mut state);
        let count = state.all_mail_count();
        state.push_line(&format!("* {count} EXISTS"));
        id
    };
    assert_eq!(
        wait_for_popups(&popups, 1),
        [format!("Sender\tSubject {first}")]
    );

    let second = {
        let mut state = server.state.lock().unwrap();
        state.drop_connections();
        new_in_inbox(&mut state)
    };
    assert_eq!(
        wait_for_popups(&popups, 2),
        [
            format!("Sender\tSubject {first}"),
            format!("Sender\tSubject {second}")
        ]
    );
    // It stays: the download being done does not end it.
    folder.wait_for_state(State::Watching);
    assert!(background::status(&folder.dir).starts_with("Watching for new mail"));

    let began = Instant::now();
    background::stop(&folder.dir, Duration::from_secs(30)).unwrap();
    assert!(matches!(probe(&folder.dir), Ok(Probe::Free)));
    assert!(began.elapsed() < Duration::from_secs(10));
    assert_eq!(folder.status().unwrap().state, State::Stopped);
    for (name, bytes) in folder.side_files() {
        let text = String::from_utf8_lossy(&bytes);
        assert!(!text.contains("Subject "), "mail text in {name}");
        assert!(!text.contains("sender@example.test"), "a sender in {name}");
    }
}

#[test]
fn background_watching_says_once_that_it_stopped_when_the_login_is_refused() {
    let (folder, popups) = watched_folder("watchrefused");
    let server = serve(0, Plan::RefuseLogin);
    // `start` may or may not hear of it before it returns.
    let _ = start_watching(&folder, &server, &popups);
    let file = folder.wait_for_state(State::Error);
    folder.wait_until_free();
    assert_eq!(file.error, Some(ErrorWord::LoginRefused));
    let lines = wait_for_popups(&popups, 1);
    assert_eq!(lines.len(), 1);
    assert!(lines[0].starts_with("tgm stopped checking for mail\t"));
}

// ---------------------------------------------------------------------------
// Handing over between the window and the watcher
// ---------------------------------------------------------------------------

fn holder(dir: &Path) -> Option<Who> {
    match probe(dir) {
        Ok(Probe::Busy(Some(holder))) => Some(holder.who),
        _ => None,
    }
}

fn quit_window(
    folder: &Folder,
    server: &Server,
    key: &terminal_gmail::secrets::DbKey,
    passphrase: Option<&str>,
) -> background::AfterQuit {
    let mut settings = folder.settings(server, FREE);
    background::after_quit(&mut settings, key, passphrase)
}

#[test]
fn background_quit_starts_the_watcher_and_opening_stops_it() {
    let folder = keyring_folder("handover");
    let Keyring::Folder(slots) = folder.keyring.clone() else {
        unreachable!()
    };
    let server = serve(0, Plan::Normal);
    // The key of `keyring_folder`, read the way the window reads it.
    let hex = fs::read_to_string(slots.join("database-key")).unwrap();
    struct Hex(String);
    impl terminal_gmail::secrets::KeyStore for Hex {
        fn load(&self) -> Result<Option<String>, terminal_gmail::secrets::SecretsError> {
            Ok(Some(self.0.clone()))
        }
        fn save(&self, _: &str) -> Result<(), terminal_gmail::secrets::SecretsError> {
            unreachable!()
        }
        fn delete(&self) -> Result<(), terminal_gmail::secrets::SecretsError> {
            unreachable!()
        }
    }
    let key = terminal_gmail::secrets::key_from_keyring(&Hex(hex)).unwrap();
    assert_eq!(
        quit_window(&folder, &server, &key, None),
        background::AfterQuit::Watching(0)
    );
    folder.wait_for_state(State::Watching);
    assert_eq!(holder(&folder.dir), Some(Who::Watcher));

    background::stop_watcher(&folder.dir);
    let _window = WriterLock::acquire(&folder.dir, Who::Sync).unwrap();
}

#[test]
fn background_quit_hands_the_passphrase_to_the_watcher_by_pipe_only() {
    let folder = passphrase_folder("handoverpass");
    let server = serve(0, Plan::Normal);
    assert_eq!(
        quit_window(&folder, &server, &key(), Some(PASSPHRASE)),
        background::AfterQuit::Watching(0)
    );
    let file = folder.wait_for_state(State::Watching);
    #[cfg(target_os = "linux")]
    {
        let line = fs::read(format!("/proc/{}/cmdline", file.pid)).unwrap();
        assert!(!String::from_utf8_lossy(&line).contains(PASSPHRASE));
        // Refused to others since core dumps are off; checked if not.
        if let Ok(env) = fs::read(format!("/proc/{}/environ", file.pid)) {
            assert!(!String::from_utf8_lossy(&env).contains(PASSPHRASE));
        }
    }
    let _ = file;
    background::stop(&folder.dir, Duration::from_secs(30)).unwrap();
    assert_no_secrets_in_files(&folder);
}

#[test]
fn background_a_download_typed_by_hand_is_left_alone_until_quit_replaces_it() {
    let folder = passphrase_folder("handoverplain");
    let server = serve(40, Plan::Normal);
    folder.start(&server, SLOW).unwrap();
    folder.wait_for_state(State::Waiting);
    background::stop_watcher(&folder.dir);
    assert_eq!(holder(&folder.dir), Some(Who::Background));

    assert_eq!(
        quit_window(&folder, &server, &key(), Some(PASSPHRASE)),
        background::AfterQuit::Watching(0)
    );
    assert_eq!(holder(&folder.dir), Some(Who::Watcher));
}

#[test]
fn background_a_lock_change_stops_the_watcher() {
    let folder = passphrase_folder("watchlock");
    let server = serve(0, Plan::Normal);
    quit_window(&folder, &server, &key(), Some(PASSPHRASE));
    assert_eq!(holder(&folder.dir), Some(Who::Watcher));
    assert!(background::stop_before_lock_change(&folder.dir));
    let _window = WriterLock::acquire(&folder.dir, Who::Sync).unwrap();
}

#[test]
fn background_deleting_the_local_copy_stops_the_watcher_first() {
    let folder = passphrase_folder("watchdelete");
    let server = serve(0, Plan::Normal);
    quit_window(&folder, &server, &key(), Some(PASSPHRASE));
    assert_eq!(holder(&folder.dir), Some(Who::Watcher));
    terminal_gmail::passlock::delete_local_copy(&folder.dir).unwrap();
    assert_eq!(holder(&folder.dir), None);
    assert!(matches!(probe(&folder.dir), Ok(Probe::Free)));
    assert!(!folder.dir.join("mail.db").exists());
}
