//! Download with the window closed (step 17).
//!
//! `tgm background start` checks everything in front of you, then starts a
//! hidden copy of the same program (`tgm background run`) that keeps doing
//! the first download into the same encrypted `mail.db`, with the same daily
//! budget, back-off and resume as the window. There is one database and one
//! budget ledger, so nothing can be downloaded twice or spent twice.
//!
//! The hidden copy talks to the rest through two tiny files next to
//! `writer.lock`: `background.status` (what it is doing) and `background.stop`
//! (a request to end, naming the process). The lock is the only truth about
//! who is running; the files are only labels. Nothing here writes mail,
//! addresses, passwords or passphrases into a file or the log: counts, state
//! words and process numbers only.
//!
//! No screen code lives here. The pure parts (status text, files, back-off,
//! the passphrase pipe) are plain functions so tests can reach them without
//! starting a process.

use std::cell::Cell;
use std::fs::{self, File, OpenOptions};
use std::future::Future;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_imap::Session;

use crate::imap::ImapError;
use crate::imap::connect::{ByteCounter, GmailStream, Secure, connect_gmail_counted, logout};
use crate::lock::{Holder, LockError, Probe, Who, WriterLock, probe};
use crate::notify::{self, Picker, Popup};
use crate::secrets::{self, AccountKey, AppPassword, DbKey, KeyStore, SecretsError, SystemKeyring};
use crate::store::{Store, StoreError};
use crate::sync::budget::{Limits, SystemClock, WaitReason, format_clock, format_wait};
use crate::sync::outbox::{Settings as OutboxSettings, Worker as OutboxWorker};
use crate::sync::runner::Control;
use crate::sync::{
    self, IdleConfig, Pacing, Progress, Reconnect, SyncError, Wait, WatchError, WatchEvent,
};

/// What the hidden copy is doing, for `status`.
pub const STATUS_FILE: &str = "background.status";
/// A request to end, naming the process it is for.
pub const STOP_FILE: &str = "background.stop";

/// How long `start` waits for the hidden copy's first word.
const START_WAIT: Duration = Duration::from_secs(10);
/// How long `stop` waits for the lock to free.
const STOP_WAIT: Duration = Duration::from_secs(30);
/// The passphrase pipe: how long to wait, and the most it may carry.
const PASSPHRASE_WAIT: Duration = Duration::from_secs(15);
const PASSPHRASE_MAX: usize = 4096;
/// How often the copy looks for a stop request. A test build looks faster.
const POLL: Duration = if cfg!(debug_assertions) {
    Duration::from_millis(100)
} else {
    Duration::from_secs(1)
};
/// In watch mode a check runs this often even if Gmail pushes nothing.
const WATCH_TIMER: Duration = Duration::from_secs(30);
/// Longest status or stop file that is read.
const SMALL_FILE_MAX: u64 = 4096;
/// Windows can refuse a rename over a file that is being scanned or read.
const RENAME_TRIES: u32 = 8;

/// Test hooks. Compiled only into debug builds: a release build has none of
/// these names in it and ignores the variables.
#[cfg(debug_assertions)]
pub const TEST_ADDRESS_VARIABLE: &str = "TERMINAL_GMAIL_TEST_IMAP_ADDR";
/// `none`: there is no keyring (so a passphrase is asked for). A folder: the
/// keyring slots are files in that folder. Not set: the real system keyring.
#[cfg(debug_assertions)]
pub const TEST_KEYRING_VARIABLE: &str = "TERMINAL_GMAIL_TEST_KEYRING";
/// A number: the copy ends with `disk-full` after that many saved batches.
#[cfg(debug_assertions)]
pub const TEST_DISK_FULL_VARIABLE: &str = "TERMINAL_GMAIL_TEST_DISK_FULL_AFTER";

// ---------------------------------------------------------------------------
// Words in the status file
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Starting,
    Downloading,
    /// Sending the person's mail (the first download is done).
    Sending,
    Waiting,
    /// Watch mode: connected (or trying to be), for notifications.
    Watching,
    Finished,
    Stopped,
    Error,
}

impl State {
    fn word(self) -> &'static str {
        match self {
            Self::Starting => "starting",
            Self::Downloading => "downloading",
            Self::Sending => "sending",
            Self::Waiting => "waiting",
            Self::Watching => "watching",
            Self::Finished => "finished",
            Self::Stopped => "stopped",
            Self::Error => "error",
        }
    }

    fn from_word(word: &str) -> Option<Self> {
        [
            Self::Starting,
            Self::Downloading,
            Self::Sending,
            Self::Waiting,
            Self::Watching,
            Self::Finished,
            Self::Stopped,
            Self::Error,
        ]
        .into_iter()
        .find(|s| s.word() == word)
    }

    /// The copy is meant to be running in this state.
    fn is_active(self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Downloading | Self::Sending | Self::Waiting | Self::Watching
        )
    }
}

/// Why it is waiting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WaitWhy {
    DailyLimit,
    Throttled,
    /// No connection to Gmail; trying again.
    Offline,
}

impl WaitWhy {
    fn word(self) -> &'static str {
        match self {
            Self::DailyLimit => "daily-limit",
            Self::Throttled => "throttled",
            Self::Offline => "offline",
        }
    }

    fn from_word(word: &str) -> Option<Self> {
        [Self::DailyLimit, Self::Throttled, Self::Offline]
            .into_iter()
            .find(|w| w.word() == word)
    }
}

/// Why a run ended with an error. A small fixed list: the details are in the
/// log, as counts and numbers only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorWord {
    LoginRefused,
    NoPassphrase,
    NoKeyringSession,
    DiskFull,
    LockBusy,
    /// Mail kept failing to leave for a day; it stays queued.
    SendGaveUp,
    Other,
}

impl ErrorWord {
    fn word(self) -> &'static str {
        match self {
            Self::LoginRefused => "login-refused",
            Self::NoPassphrase => "no-passphrase",
            Self::NoKeyringSession => "no-keyring-session",
            Self::DiskFull => "disk-full",
            Self::LockBusy => "lock-busy",
            Self::SendGaveUp => "send-gave-up",
            Self::Other => "other",
        }
    }

    fn from_word(word: &str) -> Option<Self> {
        [
            Self::LoginRefused,
            Self::NoPassphrase,
            Self::NoKeyringSession,
            Self::DiskFull,
            Self::LockBusy,
            Self::SendGaveUp,
            Self::Other,
        ]
        .into_iter()
        .find(|w| w.word() == word)
    }

    /// One plain sentence for the person.
    pub fn explain(self) -> &'static str {
        match self {
            Self::LoginRefused => {
                "Gmail refused the saved login. Run `tgm` and log in again, then start the \
                 background download again."
            }
            Self::NoPassphrase => {
                "The passphrase did not reach the background download. Run `tgm background \
                 start` again."
            }
            Self::NoKeyringSession => {
                "The system keyring could not be opened (after logging out, it may be locked or \
                 gone). Unlock it, then run `tgm background start` again."
            }
            Self::DiskFull => {
                "The disk is full. Free some space, then run `tgm background start`; it \
                 continues where it left off."
            }
            Self::LockBusy => "Another tgm run was using the mailbox.",
            Self::SendGaveUp => {
                "Mail could not be sent for a whole day, so the background copy gave up. The \
                 messages stay queued; open `tgm` to see them (press O)."
            }
            Self::Other => {
                "It stopped because of an error. Details are in the log file. Run `tgm \
                 background start` to try again."
            }
        }
    }
}

// ---------------------------------------------------------------------------
// The status file
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StatusFile {
    pub state: State,
    /// The process that wrote it.
    pub pid: u32,
    pub saved: u32,
    pub total: u32,
    /// Unix seconds when a wait ends.
    pub retry_at: Option<i64>,
    pub why: Option<WaitWhy>,
    pub error: Option<ErrorWord>,
    /// Unix seconds when it was written.
    pub at: i64,
    /// Messages queued, sending or being checked.
    pub unsent: u32,
    /// Messages that wait for the person's answer (held or possibly sent).
    pub held: u32,
}

impl StatusFile {
    pub fn render(&self) -> String {
        format!(
            "state {}\npid {}\nsaved {}\ntotal {}\nretry {}\nwhy {}\nerror {}\nat {}\nunsent {}\nheld {}\n",
            self.state.word(),
            self.pid,
            self.saved,
            self.total,
            self.retry_at.unwrap_or(0),
            self.why.map_or("none", WaitWhy::word),
            self.error.map_or("none", ErrorWord::word),
            self.at,
            self.unsent,
            self.held
        )
    }

    /// `None` if the text is not a status file. Unknown lines are ignored.
    pub fn parse(text: &str) -> Option<Self> {
        let (mut state, mut pid, mut saved, mut total) = (None, None, None, None);
        let (mut retry, mut why, mut error, mut at) = (0i64, None, None, 0i64);
        let (mut unsent, mut held) = (0u32, 0u32);
        for line in text.lines() {
            let Some((key, value)) = line.split_once(' ') else {
                continue;
            };
            match key {
                "state" => state = State::from_word(value),
                "pid" => pid = value.parse::<u32>().ok(),
                "saved" => saved = value.parse::<u32>().ok(),
                "total" => total = value.parse::<u32>().ok(),
                "retry" => retry = value.parse().ok()?,
                "why" => why = WaitWhy::from_word(value),
                "error" => error = ErrorWord::from_word(value),
                "at" => at = value.parse().ok()?,
                "unsent" => unsent = value.parse().unwrap_or(0),
                "held" => held = value.parse().unwrap_or(0),
                _ => {}
            }
        }
        Some(Self {
            state: state?,
            pid: pid?,
            saved: saved?,
            total: total?,
            retry_at: (retry > 0).then_some(retry),
            why,
            error,
            at,
            unsent,
            held,
        })
    }
}

fn unix_now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

/// Writes a small file that only this user can read: made with that mode, to
/// a temporary name, then renamed over the real one, so a reader never sees
/// half a file. The file is never held open between writes (Windows would then
/// refuse `status` and `stop` while the copy runs).
pub(crate) fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    let temporary = path.with_file_name(format!("{name}.tmp"));
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    {
        let mut file = options.open(&temporary)?;
        file.write_all(bytes)?;
        file.flush()?;
    }
    for attempt in 1..=RENAME_TRIES {
        match fs::rename(&temporary, path) {
            Ok(()) => return Ok(()),
            // Windows: someone is reading or scanning the target right now.
            Err(error)
                if cfg!(windows)
                    && attempt < RENAME_TRIES
                    && error.kind() == io::ErrorKind::PermissionDenied =>
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => {
                let _ = fs::remove_file(&temporary);
                return Err(error);
            }
        }
    }
    unreachable!("the last attempt returns")
}

/// Reads a small file, a few times if Windows says it is busy. `None` if it
/// is not there or not readable.
fn read_small(path: &Path) -> Option<String> {
    for attempt in 1..=3 {
        match File::open(path) {
            Ok(file) => {
                let mut text = String::new();
                file.take(SMALL_FILE_MAX).read_to_string(&mut text).ok()?;
                return Some(text);
            }
            Err(error)
                if cfg!(windows)
                    && attempt < 3
                    && error.kind() == io::ErrorKind::PermissionDenied =>
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(_) => return None,
        }
    }
    None
}

pub fn read_status(dir: &Path) -> Option<StatusFile> {
    StatusFile::parse(&read_small(&dir.join(STATUS_FILE))?)
}

fn write_status(dir: &Path, status: &StatusFile) {
    if write_private(&dir.join(STATUS_FILE), status.render().as_bytes()).is_err() {
        log::warn!("background: could not write the status file");
    }
}

/// Removes the leftovers of an earlier run (a crash leaves them).
fn clear_files(dir: &Path) {
    let _ = fs::remove_file(dir.join(STATUS_FILE));
    let _ = fs::remove_file(dir.join(STOP_FILE));
}

/// Asks the copy with this process number to end.
fn request_stop(dir: &Path, pid: u32) -> io::Result<()> {
    write_private(&dir.join(STOP_FILE), format!("{pid}\n").as_bytes())
}

/// Has someone asked this process to end? A stop file that names another
/// process is old (only one copy runs at a time and `start` clears the files),
/// so it is ignored and removed.
fn stop_requested(dir: &Path, own_pid: u32) -> bool {
    let path = dir.join(STOP_FILE);
    let Some(text) = read_small(&path) else {
        return false;
    };
    match text.trim().parse::<u32>() {
        Ok(pid) if pid == own_pid => true,
        _ => {
            let _ = fs::remove_file(&path);
            false
        }
    }
}

// ---------------------------------------------------------------------------
// What `status` says
// ---------------------------------------------------------------------------

fn holder_line(holder: Option<Holder>) -> String {
    match holder {
        Some(h) => format!("{} (process {})", h.who.name(), h.pid),
        None => "Another tgm run".to_string(),
    }
}

/// One plain line (or two) about the background download. `now` is unix
/// seconds. The lock decides whether it runs; the file only describes it.
pub fn status_text(file: Option<&StatusFile>, lock: &Probe, now: i64) -> String {
    let n = sync::format_count;
    match lock {
        Probe::Busy(Some(holder)) if holder.who.is_hidden_copy() => {
            let Some(file) = file.filter(|f| f.pid == holder.pid) else {
                return format!("Running (process {}). No details yet.", holder.pid);
            };
            let counts = format!(
                "{} of {} emails",
                n(file.saved),
                n(file.total.max(file.saved))
            );
            let mut mail = String::new();
            if file.unsent > 0 && file.state != State::Sending {
                mail.push_str(&format!(" Sending: {} unsent.", n(file.unsent)));
            }
            if file.held > 0 {
                mail.push_str(&format!(" {} waiting for your OK.", n(file.held)));
            }
            let text = match (file.state, file.retry_at) {
                (State::Starting, _) => format!("Starting (process {}).", holder.pid),
                (State::Sending, _) => format!("Sending: {} unsent.", n(file.unsent)),
                (State::Watching, _) => format!(
                    "Watching for new mail (process {}). Stop it with `tgm background stop`.",
                    holder.pid
                ),
                (State::Waiting, Some(until)) if until > now => {
                    let why = match file.why {
                        Some(WaitWhy::Offline) => "no connection to Gmail",
                        Some(WaitWhy::Throttled) => "Gmail asked us to slow down",
                        _ => "today's download limit is reached",
                    };
                    format!(
                        "Waiting: {why}. {counts} saved. Continues at {} ({}).",
                        format_clock(until, now),
                        format_wait(until - now)
                    )
                }
                _ => format!("Downloading: {counts}. Daily limit not reached."),
            };
            format!("{text}{mail}")
        }
        Probe::Busy(other) => format!(
            "The background download is not running. {} is using the mailbox.",
            holder_line(*other)
        ),
        Probe::Free => match file {
            None => "No background download is running. Start one with `tgm background start`."
                .to_string(),
            Some(file) => {
                let counts = format!(
                    "{} of {} emails",
                    n(file.saved),
                    n(file.total.max(file.saved))
                );
                match file.state {
                    state if state.is_active() => format!(
                        "It stopped unexpectedly after {counts}. Details are in the log file. \
                         Run `tgm background start` to continue."
                    ),
                    State::Finished if file.held > 0 => format!(
                        "Finished. {} waiting for your OK: open `tgm` and press O.",
                        n(file.held)
                    ),
                    State::Finished => format!(
                        "Finished. The first download is complete: {} emails are saved.",
                        n(file.saved)
                    ),
                    State::Stopped => {
                        format!("Stopped. {counts} saved. Run `tgm background start` to continue.")
                    }
                    _ => file.error.unwrap_or(ErrorWord::Other).explain().to_string(),
                }
            }
        },
    }
}

/// `tgm background status`.
pub fn status(dir: &Path) -> String {
    match probe(dir) {
        Ok(lock) => status_text(read_status(dir).as_ref(), &lock, unix_now()),
        Err(error) => error.to_string(),
    }
}

// ---------------------------------------------------------------------------
// Keys and passwords
// ---------------------------------------------------------------------------

/// Where the database key and the app password slots are. Normally the system
/// keyring; a test build can swap it (see the test hooks above) so no test
/// ever touches the real one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Keyring {
    System,
    /// No keyring at all: a passphrase is asked for.
    #[cfg(debug_assertions)]
    Missing,
    /// Slots are files in this folder.
    #[cfg(debug_assertions)]
    Folder(PathBuf),
}

/// A keyring slot that is a file, for tests.
#[cfg(debug_assertions)]
struct FileSlot(PathBuf);

#[cfg(debug_assertions)]
impl KeyStore for FileSlot {
    fn load(&self) -> Result<Option<String>, SecretsError> {
        match fs::read_to_string(&self.0) {
            Ok(text) => Ok(Some(text)),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(_) => Err(SecretsError::KeyringUnavailable),
        }
    }

    fn save(&self, value: &str) -> Result<(), SecretsError> {
        if let Some(parent) = self.0.parent() {
            fs::create_dir_all(parent).map_err(|_| SecretsError::KeyringUnavailable)?;
        }
        fs::write(&self.0, value).map_err(|_| SecretsError::KeyringUnavailable)
    }

    fn delete(&self) -> Result<(), SecretsError> {
        match fs::remove_file(&self.0) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(_) => Err(SecretsError::KeyringUnavailable),
        }
    }
}

/// A slot of a keyring that is not there.
#[cfg(debug_assertions)]
struct MissingSlot;

#[cfg(debug_assertions)]
impl KeyStore for MissingSlot {
    fn load(&self) -> Result<Option<String>, SecretsError> {
        Err(SecretsError::KeyringUnavailable)
    }
    fn save(&self, _: &str) -> Result<(), SecretsError> {
        Err(SecretsError::KeyringUnavailable)
    }
    fn delete(&self) -> Result<(), SecretsError> {
        Err(SecretsError::KeyringUnavailable)
    }
}

impl Keyring {
    /// The keyring this process is told to use. Only a test build reads the
    /// variable.
    pub fn from_environment() -> Self {
        #[cfg(debug_assertions)]
        {
            match std::env::var_os(TEST_KEYRING_VARIABLE) {
                Some(value) if value == "none" => return Self::Missing,
                Some(value) => return Self::Folder(PathBuf::from(value)),
                None => {}
            }
        }
        Self::System
    }

    fn database_key(&self) -> Box<dyn KeyStore> {
        match self {
            Self::System => Box::new(SystemKeyring::database_key()),
            #[cfg(debug_assertions)]
            Self::Missing => Box::new(MissingSlot),
            #[cfg(debug_assertions)]
            Self::Folder(dir) => Box::new(FileSlot(dir.join("database-key"))),
        }
    }

    fn app_password(&self, account: &AccountKey) -> Box<dyn KeyStore> {
        match self {
            Self::System => Box::new(SystemKeyring::app_password(account)),
            #[cfg(debug_assertions)]
            Self::Missing => Box::new(MissingSlot),
            #[cfg(debug_assertions)]
            Self::Folder(dir) => {
                let name: String = account
                    .row_name()
                    .bytes()
                    .map(|b| format!("{b:02x}"))
                    .collect();
                Box::new(FileSlot(dir.join(format!("app-password-{name}"))))
            }
        }
    }

    fn legacy_app_password(&self) -> Box<dyn KeyStore> {
        match self {
            Self::System => Box::new(SystemKeyring::legacy_app_password()),
            #[cfg(debug_assertions)]
            Self::Missing => Box::new(MissingSlot),
            #[cfg(debug_assertions)]
            Self::Folder(dir) => Box::new(FileSlot(dir.join("app-password-legacy"))),
        }
    }

    /// The variable to hand to the hidden copy, so it uses the same keyring.
    #[cfg(debug_assertions)]
    fn test_value(&self) -> Option<std::ffi::OsString> {
        match self {
            Self::System => None,
            Self::Missing => Some("none".into()),
            Self::Folder(dir) => Some(dir.clone().into_os_string()),
        }
    }
}

/// How the database key was found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Keyring,
    Passphrase,
}

/// The key from the keyring, or `None` if there is no keyring (a passphrase
/// is needed). Reading it in front of the person, in `start`, is also what
/// lets the Mac Keychain show its permission dialog while someone is looking.
///
/// A passphrase lock (`key.mode`) means the keyring does not hold the key,
/// even if there is a keyring: the answer is then `None` as well.
fn key_from_keyring(dir: &Path, keyring: &Keyring) -> Result<Option<DbKey>, SecretsError> {
    if secrets::read_lock_mode(dir)? == secrets::LockMode::Passphrase {
        return Ok(None);
    }
    match secrets::key_from_keyring(&*keyring.database_key()) {
        Ok(key) => Ok(Some(key)),
        Err(SecretsError::KeyringUnavailable) => Ok(None),
        Err(error) => Err(error),
    }
}

/// The saved app password, and a second one to try if Gmail refuses the first
/// (see `main.rs`). In keyring mode this also moves the password from the old
/// shared slot, as the window does.
fn load_password(
    keyring: &Keyring,
    mode: Mode,
    store: &Store,
    address: &str,
) -> Result<Option<(AppPassword, Option<AppPassword>)>, String> {
    let account = AccountKey::new(address).map_err(|e| e.to_string())?;
    let clean = |text: Option<String>| text.and_then(|t| AppPassword::from_typed(&t).ok());
    let (first, second) = match mode {
        Mode::Keyring => {
            let current = keyring.app_password(&account);
            let legacy = keyring.legacy_app_password();
            let outcome =
                secrets::move_legacy_password(&*legacy, &*current).map_err(|e| e.to_string())?;
            log::info!("saved password move: {}", outcome.name());
            secrets::passwords_after_move(&*legacy, &*current, outcome)
                .map_err(|e| e.to_string())?
        }
        Mode::Passphrase => (
            store.app_password(&account).map_err(|e| e.to_string())?,
            None,
        ),
    };
    Ok(clean(first).map(|password| (password, clean(second))))
}

// ---------------------------------------------------------------------------
// The passphrase pipe
// ---------------------------------------------------------------------------

/// Overwrites a passphrase's memory as far as plain Rust can (best effort: no
/// new crate). Only the key made from it is kept after that.
fn wipe(text: String) {
    let mut bytes = text.into_bytes();
    bytes.fill(0);
    std::hint::black_box(&bytes);
}

/// Why no passphrase came.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PassphraseError {
    /// The pipe ended with nothing in it.
    Empty,
    /// Nothing came in time.
    TimedOut,
    /// Longer than the cap, or not text.
    Invalid,
}

/// Reads the passphrase the starter sent: its text, a newline, then the pipe
/// is closed. Reads on a helper thread, so a starter that died without
/// closing the pipe cannot keep this program waiting for ever. Reads at most
/// [`PASSPHRASE_MAX`] bytes.
pub fn read_passphrase(
    input: impl Read + Send + 'static,
    wait: Duration,
) -> Result<String, PassphraseError> {
    let (tx, rx) = std::sync::mpsc::channel();
    let spawned = std::thread::Builder::new()
        .name("passphrase".into())
        .spawn(move || {
            let mut bytes = Vec::new();
            let result = BufReader::new(input)
                .take(PASSPHRASE_MAX as u64 + 1)
                .read_until(b'\n', &mut bytes)
                .map(|_| bytes);
            let _ = tx.send(result);
        });
    if spawned.is_err() {
        return Err(PassphraseError::Empty);
    }
    let mut bytes = match rx.recv_timeout(wait) {
        Ok(Ok(bytes)) => bytes,
        Ok(Err(_)) => return Err(PassphraseError::Empty),
        Err(_) => return Err(PassphraseError::TimedOut),
    };
    if bytes.last() == Some(&b'\n') {
        bytes.pop();
    }
    let result = if bytes.is_empty() {
        Err(PassphraseError::Empty)
    } else if bytes.len() > PASSPHRASE_MAX {
        Err(PassphraseError::Invalid)
    } else {
        String::from_utf8(bytes.clone()).map_err(|_| PassphraseError::Invalid)
    };
    bytes.fill(0);
    std::hint::black_box(&bytes);
    result
}

/// Writes the passphrase to the hidden copy: the text, a newline. The caller
/// drops the pipe afterwards, which ends the message. A copy that already
/// ended gives a plain error, never a crash.
fn send_passphrase(mut pipe: impl Write, passphrase: &str) -> Result<(), String> {
    let result = pipe
        .write_all(passphrase.as_bytes())
        .and_then(|()| pipe.write_all(b"\n"))
        .and_then(|()| pipe.flush());
    result.map_err(|error| {
        if error.kind() == io::ErrorKind::BrokenPipe {
            "The background download ended before it received the passphrase. Details are in \
             the log file."
                .to_string()
        } else {
            "The passphrase could not be handed to the background download.".to_string()
        }
    })
}

// ---------------------------------------------------------------------------
// start
// ---------------------------------------------------------------------------

/// How `start` asks for the passphrase. Injectable, so tests need no terminal.
pub struct StartInput<'a> {
    /// There is a terminal to type in. Without one a passphrase cannot be
    /// asked for.
    pub has_terminal: bool,
    /// Asks once, hidden. `Ok(None)` is a cancel.
    pub read_passphrase: &'a mut dyn FnMut() -> Result<Option<String>, String>,
}

/// What `start` needs to know.
pub struct Settings {
    pub dir: PathBuf,
    /// The program to start as the hidden copy.
    pub exe: PathBuf,
    pub keyring: Keyring,
    /// Extra environment for the hidden copy (tests: the fake server's
    /// address, the download limits). Never a secret.
    pub env: Vec<(String, String)>,
    /// How long to wait for the copy's first word.
    pub wait: Duration,
    /// Stay after the download and show notifications (a closed window).
    /// `tgm background start` typed by hand does not.
    pub watch: bool,
}

impl Settings {
    pub fn from_environment(dir: &Path) -> Result<Self, String> {
        Ok(Self {
            dir: dir.to_path_buf(),
            exe: std::env::current_exe()
                .map_err(|_| "Could not find the tgm program to start.".to_string())?,
            keyring: Keyring::from_environment(),
            env: Vec::new(),
            wait: START_WAIT,
            watch: false,
        })
    }
}

/// `tgm background start`: checks everything in front of the person, starts
/// the hidden copy, and says one plain line. Returns the line.
pub fn start(settings: &Settings, input: &mut StartInput<'_>) -> Result<String, String> {
    let dir = settings.dir.as_path();
    // 1. The lock first, so nobody types a passphrase and is then told that
    // something is already running.
    match probe(dir).map_err(|e| e.to_string())? {
        Probe::Free => {}
        Probe::Busy(Some(holder)) if holder.who.is_hidden_copy() => {
            return Ok(format!(
                "The background download is already running (process {}).",
                holder.pid
            ));
        }
        Probe::Busy(Some(holder)) if holder.who == Who::Sync => {
            return Err(
                "A tgm window is syncing. Close it, then run `tgm background start`.".to_string(),
            );
        }
        Probe::Busy(holder) => {
            return Err(LockError::Busy {
                asker: Who::Background,
                holder,
            }
            .to_string());
        }
    }
    // 2. There must be a database with a saved login: the account and the app
    // password are set up in the window.
    let db_path = dir.join("mail.db");
    if !db_path.exists() {
        return Err(
            "There is no saved mail yet. Run `tgm` once and log in first; then the download \
             can continue in the background."
                .to_string(),
        );
    }
    // 3. The key. In keyring mode this reads it once, here.
    let (key, typed) =
        match key_from_keyring(&settings.dir, &settings.keyring).map_err(|e| e.to_string())? {
            Some(key) => (key, None),
            None => {
                if !input.has_terminal {
                    return Err(
                    "A passphrase protects your mail (there is no system keyring, or you set a \
                     lock), and this needs a terminal to ask for it. Run it from a terminal."
                        .to_string(),
                );
                }
                let typed = (input.read_passphrase)()?.ok_or("Cancelled.")?;
                match secrets::key_from_passphrase(&typed) {
                    Ok(key) => (key, Some(typed)),
                    Err(error) => {
                        wipe(typed);
                        return Err(error.to_string());
                    }
                }
            }
        };
    let result = check_and_spawn(settings, &key, typed.as_deref(), &db_path);
    if let Some(text) = typed {
        wipe(text);
    }
    result
}

fn check_and_spawn(
    settings: &Settings,
    key: &DbKey,
    passphrase: Option<&str>,
    db_path: &Path,
) -> Result<String, String> {
    let dir = settings.dir.as_path();
    // 4. Open the database read-only to prove the key, in front of the person.
    {
        let store = Store::open_reader(db_path, key).map_err(|e| match e {
            StoreError::WrongKey if passphrase.is_some() => {
                "That passphrase did not open your saved mail.".to_string()
            }
            StoreError::WrongKey => "The saved key did not open your saved mail.".to_string(),
            StoreError::NeedsUpgrade => {
                "Run `tgm` once first, so it can bring the saved mail up to date.".to_string()
            }
            other => other.to_string(),
        })?;
        let Some(address) = store.first_account_email().map_err(|e| e.to_string())? else {
            return Err("No saved login yet. Run `tgm` once and log in first.".to_string());
        };
        let _ = address;
    }
    // 5. Old files from a crashed run must not pass for this one.
    clear_files(dir);
    // 6. The hidden copy.
    let mut command = Command::new(&settings.exe);
    command
        .args(["background", "run"])
        .args(settings.watch.then_some("watch"))
        .env("TERMINAL_GMAIL_DATA_DIR", dir)
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    #[cfg(debug_assertions)]
    {
        match settings.keyring.test_value() {
            Some(value) => command.env(TEST_KEYRING_VARIABLE, value),
            None => command.env_remove(TEST_KEYRING_VARIABLE),
        };
    }
    for (name, value) in &settings.env {
        command.env(name, value);
    }
    command.stdin(if passphrase.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    let mut child = crate::platform::spawn_detached(&mut command)
        .map_err(|_| "Could not start the background download.".to_string())?;
    // 7. The passphrase, once, then the pipe is closed.
    if let Some(text) = passphrase {
        let sent = match child.stdin.take() {
            Some(pipe) => send_passphrase(pipe, text),
            None => Err("The passphrase could not be handed to the background download.".into()),
        };
        if let Err(message) = sent {
            let _ = child.try_wait();
            return Err(message);
        }
    }
    // 8. Wait for its first word, carrying its own process number.
    let pid = child.id();
    let began = Instant::now();
    loop {
        // Its own number, and past "starting": the login has been tried.
        if let Some(file) = read_status(dir).filter(|f| f.pid == pid && f.state != State::Starting)
        {
            return match (file.state, file.error) {
                (State::Error, error) => Err(error.unwrap_or(ErrorWord::Other).explain().into()),
                _ => Ok(format!(
                    "Background download started (process {pid}). You can close this window."
                )),
            };
        }
        if matches!(child.try_wait(), Ok(Some(_))) {
            // It ended without a word. The lock says why, if anyone has it.
            return Err(match probe(dir) {
                Ok(Probe::Busy(Some(h))) if h.who.is_hidden_copy() => format!(
                    "The background download is already running (process {}).",
                    h.pid
                ),
                Ok(Probe::Busy(holder)) => LockError::Busy {
                    asker: Who::Background,
                    holder,
                }
                .to_string(),
                _ => "The background download did not start. Details are in the log file."
                    .to_string(),
            });
        }
        if began.elapsed() >= settings.wait {
            // Still alive, only slow (a login can take long). It is running.
            return Ok(format!(
                "Background download started (process {pid}). It has not finished logging in \
                 yet: check `tgm background status` in a moment."
            ));
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

// ---------------------------------------------------------------------------
// Outgoing mail and the upgrade (step 19)
// ---------------------------------------------------------------------------

/// Before the database is upgraded to a layout that a running hidden copy of
/// an older build does not know, that copy is stopped (it would otherwise fail
/// at its next open). `Some(line)` when one was stopped. Nothing is written
/// to the database here.
pub fn stop_old_copy_before_upgrade(dir: &Path, key: &DbKey) -> Option<String> {
    let db = dir.join("mail.db");
    if !db.exists() {
        return None;
    }
    if !matches!(Store::open_reader(&db, key), Err(StoreError::NeedsUpgrade)) {
        return None;
    }
    match probe(dir) {
        Ok(Probe::Busy(Some(holder))) if holder.who.is_hidden_copy() => {
            match stop(dir, default_stop_wait()) {
                Ok(_) => {
                    Some("Stopped the background copy so the database can be upgraded.".into())
                }
                Err(_) => None,
            }
        }
        _ => None,
    }
}

/// Before the passphrase lock is changed (the database is copied under a new
/// key), a running hidden copy is stopped: it holds the writer lock and has
/// the old key. Mail waiting in the outbox goes with the database and is sent
/// by the window that opens next. `true` when one was stopped.
pub fn stop_before_lock_change(dir: &Path) -> bool {
    match probe(dir) {
        Ok(Probe::Busy(Some(holder))) if holder.who.is_hidden_copy() => {
            stop(dir, default_stop_wait()).is_ok()
        }
        _ => false,
    }
}

/// How many messages are queued, sending or being checked, read without
/// writing anything. `None`: the database could not be read.
pub fn unsent_count(dir: &Path, key: &DbKey) -> Option<u32> {
    let store = Store::open_reader(&dir.join("mail.db"), key).ok()?;
    let address = store.first_account_email().ok().flatten()?;
    let account = store.ensure_account_read_only(&address).ok().flatten()?;
    store.outbox_counts(account).ok().map(|c| c.unsent)
}

/// What happened when the window was closed. The number is the mail still
/// waiting to be sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AfterQuit {
    /// The hidden copy is checking for new mail, and sends what waits.
    Watching(u32),
    /// It could not be started; mail goes out next time tgm opens.
    NotStarted(u32),
}

/// `start` in watch mode. A plain download (typed by hand) is ended first:
/// the watcher goes on with it and then stays.
pub fn start_watch(settings: &mut Settings, input: &mut StartInput<'_>) -> Result<String, String> {
    settings.watch = true;
    if let Ok(Probe::Busy(Some(holder))) = probe(&settings.dir)
        && holder.who == Who::Background
    {
        stop(&settings.dir, default_stop_wait())?;
    }
    start(settings, input)
}

/// Called after the window has ended and let go of the writer lock: starts
/// the hidden copy in watch mode. `passphrase` is the one of this session, if
/// there is a lock; it goes to the copy through a pipe.
pub fn after_quit(settings: &mut Settings, key: &DbKey, passphrase: Option<&str>) -> AfterQuit {
    let dir = settings.dir.clone();
    let waiting = unsent_count(&dir, key).unwrap_or(0);
    let mut give = || Ok(passphrase.map(str::to_string));
    // The window's sync thread may take a moment to let the lock go.
    for _ in 0..10 {
        let mut input = StartInput {
            has_terminal: passphrase.is_some(),
            read_passphrase: &mut give,
        };
        match start_watch(settings, &mut input) {
            Ok(_) => return AfterQuit::Watching(waiting),
            Err(_) if matches!(probe(&dir), Ok(Probe::Busy(Some(h))) if h.who == Who::Sync) => {
                std::thread::sleep(Duration::from_millis(300));
            }
            Err(_) => break,
        }
    }
    AfterQuit::NotStarted(waiting)
}

/// Called when the window opens: ends a watcher, which holds the writer lock.
/// A download typed by hand is left to finish. If the watcher is slow to end,
/// the window waits for the lock as it does for any other run.
pub fn stop_watcher(dir: &Path) {
    if let Ok(Probe::Busy(Some(holder))) = probe(dir)
        && holder.who == Who::Watcher
        && stop(dir, default_stop_wait()).is_err()
    {
        log::warn!("background: could not stop the watcher");
    }
}

// ---------------------------------------------------------------------------
// stop
// ---------------------------------------------------------------------------

/// `tgm background stop`. Writes the stop request and waits for the lock to
/// free (at most `wait`).
pub fn stop(dir: &Path, wait: Duration) -> Result<String, String> {
    match probe(dir).map_err(|e| e.to_string())? {
        Probe::Free => {
            let _ = fs::remove_file(dir.join(STOP_FILE));
            Ok("No background download is running.".to_string())
        }
        Probe::Busy(Some(holder)) if holder.who.is_hidden_copy() => {
            request_stop(dir, holder.pid)
                .map_err(|_| "Could not write the stop request.".to_string())?;
            let began = Instant::now();
            while began.elapsed() < wait {
                if matches!(probe(dir), Ok(Probe::Free)) {
                    return Ok(status(dir));
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            Ok(format!(
                "Stop requested. It is finishing a batch and ends right after (process {}).",
                holder.pid
            ))
        }
        Probe::Busy(holder) => Err(format!(
            "The background download is not running. {} is using the mailbox.",
            holder_line(holder)
        )),
    }
}

/// `STOP_WAIT` for `main`.
pub const fn default_stop_wait() -> Duration {
    STOP_WAIT
}

// ---------------------------------------------------------------------------
// The hidden copy
// ---------------------------------------------------------------------------

/// How the hidden copy ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    Finished,
    Stopped,
    Error(ErrorWord),
}

/// Waits between tries when Gmail cannot be reached: a few seconds at first,
/// doubling, never more than a few minutes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    next: u64,
}

impl Backoff {
    const FIRST: u64 = 5;
    const MOST: u64 = 300;

    pub fn new() -> Self {
        Self { next: Self::FIRST }
    }

    /// Seconds to wait now; the next wait is longer.
    pub fn next_wait(&mut self) -> u64 {
        let now = self.next;
        self.next = (self.next * 2).min(Self::MOST);
        now
    }

    /// Something worked: start from the short wait again.
    pub fn reset(&mut self) {
        self.next = Self::FIRST;
    }
}

impl Default for Backoff {
    fn default() -> Self {
        Self::new()
    }
}

/// The word for a failed run, from what the library said.
pub fn error_word_for(error: &SyncError) -> ErrorWord {
    match error {
        SyncError::Store(text) if is_disk_full(text) => ErrorWord::DiskFull,
        _ => ErrorWord::Other,
    }
}

/// SQLite says "database or disk is full"; the operating system says "No
/// space left on device" (Linux, macOS) or "There is not enough space on the
/// disk" (Windows).
fn is_disk_full(text: &str) -> bool {
    let text = text.to_ascii_lowercase();
    text.contains("disk is full")
        || text.contains("no space left")
        || text.contains("not enough space")
        || text.contains("disk full")
}

/// Writes what the copy is doing, as numbers and words.
struct Reporter<'a> {
    dir: &'a Path,
    pid: u32,
    saved: Cell<u32>,
    total: Cell<u32>,
    unsent: Cell<u32>,
    held: Cell<u32>,
    /// Watch mode, past the first download.
    watching: Cell<bool>,
}

impl Reporter<'_> {
    fn write(
        &self,
        state: State,
        why: Option<WaitWhy>,
        retry_at: Option<i64>,
        error: Option<ErrorWord>,
    ) {
        write_status(
            self.dir,
            &StatusFile {
                state,
                pid: self.pid,
                saved: self.saved.get(),
                total: self.total.get(),
                retry_at,
                why,
                error,
                at: unix_now(),
                unsent: self.unsent.get(),
                held: self.held.get(),
            },
        );
    }

    fn progress(&self, p: Progress) {
        self.saved.set(p.done);
        self.total.set(p.total);
        self.write(State::Downloading, None, None, None);
    }

    fn waiting(&self, wait: &Wait) {
        self.saved.set(wait.done);
        self.total.set(wait.total);
        let why = match wait.reason {
            WaitReason::DailyLimit => WaitWhy::DailyLimit,
            WaitReason::Throttled => WaitWhy::Throttled,
        };
        self.write(State::Waiting, Some(why), Some(wait.until), None);
    }

    /// What is waiting to be sent. Written alone only when the download is
    /// done; otherwise the numbers go out with the next download word.
    fn sending(&self, unsent: u32, held: u32, alone: bool) {
        let changed = self.unsent.get() != unsent || self.held.get() != held;
        self.unsent.set(unsent);
        self.held.set(held);
        if self.watching.get() && changed {
            self.write(State::Watching, None, None, None);
        } else if alone && changed {
            self.write(State::Sending, None, None, None);
        }
    }

    fn offline(&self, seconds: u64) {
        let retry = unix_now() + i64::try_from(seconds).unwrap_or(0);
        self.write(State::Waiting, Some(WaitWhy::Offline), Some(retry), None);
    }

    fn end(&self, end: End) {
        match end {
            End::Finished => self.write(State::Finished, None, None, None),
            End::Stopped => self.write(State::Stopped, None, None, None),
            End::Error(word) => self.write(State::Error, None, None, Some(word)),
        }
    }
}

/// A connection to Gmail that nobody has looked at yet.
type Connecting<S> = Pin<Box<dyn Future<Output = Result<Session<S>, ImapError>>>>;

/// What interrupted the download.
enum Interrupt {
    Stop,
    #[cfg(debug_assertions)]
    InjectedDiskFull,
}

/// Returns when someone asks this process to end (or, in a test build, when
/// the test asks for a disk-full end).
async fn interrupted(dir: &Path, pid: u32, injected: &Cell<bool>) -> Interrupt {
    loop {
        if stop_requested(dir, pid) {
            return Interrupt::Stop;
        }
        #[cfg(debug_assertions)]
        if injected.get() {
            return Interrupt::InjectedDiskFull;
        }
        let _ = injected;
        tokio::time::sleep(POLL).await;
    }
}

/// Sleeps `seconds`, looking for a stop request. `true`: stopped.
async fn pause(dir: &Path, pid: u32, seconds: u64) -> bool {
    let end = Instant::now() + Duration::from_secs(seconds);
    while Instant::now() < end {
        if stop_requested(dir, pid) {
            return true;
        }
        tokio::time::sleep(POLL).await;
    }
    false
}

/// The download loop. `connect` makes a logged-in session that counts its
/// bytes into the given counter.
async fn drive<S: Secure>(
    dir: &Path,
    store: &Store,
    account_id: i64,
    limits: Limits,
    report: &Reporter<'_>,
    connect: impl Fn(ByteCounter) -> Connecting<S> + Clone + 'static,
) -> End {
    let pid = report.pid;
    let mut backoff = Backoff::new();
    let injected = Cell::new(false);
    #[cfg(debug_assertions)]
    let batches_left = Cell::new(
        std::env::var(TEST_DISK_FULL_VARIABLE)
            .ok()
            .and_then(|v| v.parse::<u32>().ok()),
    );
    loop {
        if stop_requested(dir, pid) {
            return End::Stopped;
        }
        let counter = ByteCounter::new();
        let connecting = connect(counter.clone());
        let connected = tokio::select! {
            result = connecting => result,
            _ = interrupted(dir, pid, &injected) => return End::Stopped,
        };
        let mut session = match connected {
            Ok(session) => session,
            Err(ImapError::WrongPassword | ImapError::ImapBlocked) => {
                log::warn!("background: login refused, ending");
                return End::Error(ErrorWord::LoginRefused);
            }
            Err(error) => {
                let seconds = backoff.next_wait();
                log::warn!("background: cannot connect ({error:?}), trying again in {seconds} s");
                report.offline(seconds);
                if pause(dir, pid, seconds).await {
                    return End::Stopped;
                }
                continue;
            }
        };
        // Logged in: the first word `start` waits for.
        report.write(State::Downloading, None, None, None);
        let progressed = Cell::new(false);
        let budget =
            sync::budget::Budget::new(store, account_id, limits.clone(), Arc::new(SystemClock));
        let again = connect.clone();
        let counted = counter.clone();
        let mut pacing = Pacing::new(
            budget,
            counter.clone(),
            |wait: &Wait| report.waiting(wait),
            move || -> Reconnect<'_, S> {
                let fresh = again(counted.clone());
                Box::pin(async move { fresh.await.ok() })
            },
        );
        let mut on_progress = |p: Progress| {
            progressed.set(true);
            report.progress(p);
            #[cfg(debug_assertions)]
            if let Some(left) = batches_left.get() {
                if left <= 1 {
                    injected.set(true);
                    // Let the stop watcher's timer run out, so the end comes
                    // before the next batch rather than after the last.
                    std::thread::sleep(POLL * 2);
                }
                batches_left.set(Some(left.saturating_sub(1)));
            }
        };
        let outcome = tokio::select! {
            result = sync::initial_sync(&mut session, store, account_id, &mut pacing, &mut on_progress) => Ok(result),
            why = interrupted(dir, pid, &injected) => Err(why),
        };
        match outcome {
            Err(Interrupt::Stop) => {
                log::info!("background: stop requested, ended");
                return End::Stopped;
            }
            #[cfg(debug_assertions)]
            Err(Interrupt::InjectedDiskFull) => return End::Error(ErrorWord::DiskFull),
            Ok(Ok(summary)) => {
                logout(&mut session).await;
                log::info!(
                    "background: first download done, {} saved, {} not returned",
                    summary.saved,
                    summary.not_returned
                );
                return End::Finished;
            }
            Ok(Err(error)) => {
                let word = error_word_for(&error);
                log::warn!("background: sync ended with {word:?}");
                match error {
                    SyncError::Store(_)
                    | SyncError::NoAllMail
                    | SyncError::NoChangeNumber
                    | SyncError::FirstDownloadUnfinished => return End::Error(word),
                    // The connection, the listing or the mailbox went wrong:
                    // log in again after a wait. Work that was saved stays.
                    SyncError::Connection
                    | SyncError::IncompleteListing
                    | SyncError::ServerStopped
                    | SyncError::MailboxReset => {
                        if progressed.get() {
                            backoff.reset();
                        }
                        let seconds = backoff.next_wait();
                        report.offline(seconds);
                        if pause(dir, pid, seconds).await {
                            return End::Stopped;
                        }
                    }
                }
            }
        }
    }
}

/// Joins a socket to an in-memory pipe the way a network connection behaves:
/// when either side ends, both are closed at once, so the other end sees the
/// end and its next write fails (a half-closed join would hide a dropped
/// connection from the library).
#[cfg(debug_assertions)]
async fn join_ends(socket: tokio::net::TcpStream, pipe: tokio::io::DuplexStream) {
    let (mut from_socket, mut to_socket) = socket.into_split();
    let (mut from_pipe, mut to_pipe) = tokio::io::split(pipe);
    tokio::select! {
        _ = tokio::io::copy(&mut from_socket, &mut to_pipe) => {}
        _ = tokio::io::copy(&mut from_pipe, &mut to_socket) => {}
    }
}

/// Logs in on a plain TCP address, for tests. The sealed `Secure` trait means
/// a plain socket cannot be used as a stream, so the socket is joined to an
/// in-memory pipe and the pipe is used. Loopback addresses only.
#[cfg(debug_assertions)]
fn test_connector(
    address: String,
    to: String,
    password: AppPassword,
    fallback: Option<AppPassword>,
) -> impl Fn(ByteCounter) -> Connecting<crate::imap::connect::Counted<tokio::io::DuplexStream>> + Clone
{
    use crate::imap::connect::{Counted, login};
    move |counter: ByteCounter| {
        let (address, to, password, fallback) = (
            address.clone(),
            to.clone(),
            password.clone(),
            fallback.clone(),
        );
        Box::pin(async move {
            let attempt = |password: AppPassword| {
                let (address, to, counter) = (address.clone(), to.clone(), counter.clone());
                async move {
                    let socket = tokio::net::TcpStream::connect(&address)
                        .await
                        .map_err(|_| ImapError::NoInternet)?;
                    let (client, server) = tokio::io::duplex(64 * 1024);
                    tokio::spawn(join_ends(socket, server));
                    login(Counted::new(client, &counter), &to, &password).await
                }
            };
            match attempt(password).await {
                Err(ImapError::WrongPassword) if fallback.is_some() => {
                    attempt(fallback.expect("checked")).await
                }
                other => other,
            }
        })
    }
}

/// The real connection to Gmail.
fn gmail_connector(
    address: String,
    password: AppPassword,
    fallback: Option<AppPassword>,
) -> impl Fn(ByteCounter) -> Connecting<GmailStream> + Clone {
    move |counter: ByteCounter| {
        let (address, password, fallback) = (address.clone(), password.clone(), fallback.clone());
        Box::pin(async move {
            match connect_gmail_counted(&address, &password, &counter).await {
                Err(ImapError::WrongPassword) if fallback.is_some() => {
                    connect_gmail_counted(&address, &fallback.expect("checked"), &counter).await
                }
                other => other,
            }
        })
    }
}

/// `tgm background run`: the hidden copy. Takes the lock, opens the real
/// database, downloads until the first download is complete, a stop is asked
/// for, or something ends it. Writes its status as it goes and its last word
/// before it lets go of the lock. With `watch` it does not end after the
/// download: it keeps checking and shows notifications.
///
/// `stdin` is where a passphrase arrives, in passphrase mode only.
pub fn run(dir: &Path, keyring: &Keyring, stdin: impl Read + Send + 'static, watch: bool) -> End {
    // A copy that can live for days must not leave its memory in a file.
    if watch {
        crate::platform::no_core_dump();
    }
    let pid = std::process::id();
    // The lock is the only truth. A copy that finds it taken says nothing in
    // the status file: that file belongs to the copy that holds it.
    let who = if watch { Who::Watcher } else { Who::Background };
    let lock = match WriterLock::acquire(dir, who) {
        Ok(lock) => lock,
        Err(_) => {
            log::warn!("background: the mailbox is in use, not starting");
            return End::Error(ErrorWord::LockBusy);
        }
    };
    let report = Reporter {
        dir,
        pid,
        saved: Cell::new(0),
        total: Cell::new(0),
        unsent: Cell::new(0),
        held: Cell::new(0),
        watching: Cell::new(false),
    };
    report.write(State::Starting, None, None, None);
    log::info!("background: started, process {pid}");
    let mut lock = Some(lock);
    let end = run_locked(dir, keyring, stdin, &report, &mut lock, watch);
    // The last word goes in before the lock is let go, so whoever sees the
    // lock free also sees how it ended.
    report.end(end);
    let _ = fs::remove_file(dir.join(STOP_FILE));
    log::info!("background: ended ({end:?})");
    drop(lock);
    end
}

fn run_locked(
    dir: &Path,
    keyring: &Keyring,
    stdin: impl Read + Send + 'static,
    report: &Reporter<'_>,
    lock: &mut Option<WriterLock>,
    watch: bool,
) -> End {
    let limits = match Limits::from_environment() {
        Ok(limits) => limits,
        Err(_) => {
            log::warn!("background: a test limit variable is wrong");
            return End::Error(ErrorWord::Other);
        }
    };
    let (key, mode) = match key_from_keyring(dir, keyring) {
        Ok(Some(key)) => (key, Mode::Keyring),
        Ok(None) => match read_passphrase(stdin, PASSPHRASE_WAIT) {
            Ok(mut text) => {
                let key = secrets::key_from_passphrase(&text);
                text.clear();
                wipe(text);
                match key {
                    Ok(key) => (key, Mode::Passphrase),
                    Err(_) => return End::Error(ErrorWord::NoPassphrase),
                }
            }
            Err(error) => {
                log::warn!("background: no passphrase arrived ({error:?})");
                return End::Error(ErrorWord::NoPassphrase);
            }
        },
        Err(error) => {
            log::warn!("background: no key from the keyring ({error:?})");
            return End::Error(match error {
                SecretsError::KeyringLocked => ErrorWord::NoKeyringSession,
                _ => ErrorWord::Other,
            });
        }
    };
    let store = match Store::open(&dir.join("mail.db"), &key) {
        Ok(store) => store,
        Err(error) => {
            log::warn!("background: could not open the database");
            return End::Error(if is_disk_full(&error.to_string()) {
                ErrorWord::DiskFull
            } else {
                ErrorWord::Other
            });
        }
    };
    let address = match store.first_account_email() {
        Ok(Some(address)) => address,
        _ => {
            log::warn!("background: no saved account");
            return End::Error(ErrorWord::Other);
        }
    };
    let (password, fallback) = match load_password(keyring, mode, &store, &address) {
        Ok(Some(found)) => found,
        Ok(None) => {
            log::warn!("background: no saved app password");
            return End::Error(ErrorWord::Other);
        }
        Err(_) => {
            log::warn!("background: could not read the saved app password");
            return End::Error(match mode {
                Mode::Keyring => ErrorWord::NoKeyringSession,
                Mode::Passphrase => ErrorWord::Other,
            });
        }
    };
    let Ok(account_id) = store.ensure_account(&address) else {
        return End::Error(ErrorWord::Other);
    };
    if let Ok(saved) = store.account_message_count(account_id) {
        report.saved.set(saved);
    }
    let download_done = store
        .sync_progress(account_id)
        .ok()
        .flatten()
        .is_some_and(|p| p.complete);
    let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    else {
        return End::Error(ErrorWord::Other);
    };
    #[cfg(debug_assertions)]
    if let Some(to) = std::env::var(TEST_ADDRESS_VARIABLE)
        .ok()
        .filter(|a| a.starts_with("127.0.0.1:"))
    {
        let login = (address.clone(), password.clone());
        let connect = test_connector(to, address, password, fallback);
        return runtime.block_on(work(
            dir,
            &store,
            &key,
            account_id,
            limits,
            report,
            connect,
            login,
            download_done,
            lock,
            watch,
        ));
    }
    let login = (address.clone(), password.clone());
    let connect = gmail_connector(address, password, fallback);
    runtime.block_on(work(
        dir,
        &store,
        &key,
        account_id,
        limits,
        report,
        connect,
        login,
        download_done,
        lock,
        watch,
    ))
}

/// After the writer lock is let go once the outbox is empty, mail may have
/// been queued by a window that saw the lock still held. So: count; if
/// anything is unsent, carry on. If not, say how the copy ended, let go of the
/// lock, and count again. A row that appeared in between is sent by taking
/// the lock back; if a window already took it, that window sends. `true`: the
/// copy may end. `finish` writes the last status word; `between` is called
/// after the lock is let go (tests queue a row there).
fn may_exit(
    dir: &Path,
    store: &Store,
    account_id: i64,
    lock: &mut Option<WriterLock>,
    finish: &dyn Fn(),
    between: &dyn Fn(),
) -> bool {
    let busy = || {
        store
            .outbox_counts(account_id)
            .map_or(true, |counts| counts.unsent > 0)
    };
    if busy() {
        return false;
    }
    finish();
    drop(lock.take());
    between();
    if !busy() {
        return true;
    }
    match WriterLock::acquire(dir, Who::Background) {
        Ok(again) => {
            *lock = Some(again);
            false
        }
        // A window took it, and sends.
        Err(_) => true,
    }
}

/// The first download (unless it is done) and the sending of the person's
/// mail, side by side. The copy ends when the download has finished and
/// nothing is left to send, when it is stopped, or after a day of mail that
/// keeps failing (which stays queued). With `watch` it stays until it is
/// stopped or cannot go on.
#[allow(clippy::too_many_arguments)]
async fn work<S: Secure>(
    dir: &Path,
    store: &Store,
    key: &DbKey,
    account_id: i64,
    limits: Limits,
    report: &Reporter<'_>,
    connect: impl Fn(ByteCounter) -> Connecting<S> + Clone + 'static,
    login: (String, AppPassword),
    download_done: bool,
    lock: &mut Option<WriterLock>,
    watch: bool,
) -> End {
    let pid = report.pid;
    // Started before anything is fetched: what is stored now is old.
    let notices = if watch {
        let reader = Store::open_reader(&dir.join("mail.db"), key);
        let picker = reader.and_then(|reader| {
            let picker = Picker::start(&reader, account_id, unix_now())?;
            Ok((reader, picker))
        });
        match picker {
            Ok(found) => Some(found),
            Err(_) => return End::Error(ErrorWord::Other),
        }
    } else {
        None
    };
    let sender_store = match Store::open(&dir.join("mail.db"), key) {
        Ok(store) => store,
        Err(_) => return End::Error(ErrorWord::Other),
    };
    let control = Control::new();
    control.set_writer();
    let again = connect.clone();
    let (address, password) = login;
    let mut worker = OutboxWorker::new(
        sender_store,
        account_id,
        Arc::new(SystemClock),
        control,
        OutboxSettings::default(),
        move || again(ByteCounter::new()),
        move |envelope, raw| {
            let (address, password) = (address.clone(), password.clone());
            async move {
                crate::smtp::send_to_gmail(
                    &address,
                    &password,
                    &envelope,
                    &raw,
                    crate::smtp::Timeouts::default(),
                )
                .await
            }
        },
    );
    let sending = async {
        loop {
            if stop_requested(dir, pid) {
                return End::Stopped;
            }
            worker.tick().await;
            let counts = store.outbox_counts(account_id).unwrap_or_default();
            report.sending(
                counts.unsent,
                counts.held + counts.maybe_sent,
                download_done,
            );
            if !watch && worker.should_give_up() {
                log::warn!("background: mail kept failing for a day, giving up");
                return End::Error(ErrorWord::SendGaveUp);
            }
            tokio::time::sleep(Duration::from_secs(1)).await;
        }
    };
    let finishing = async {
        if let Some((reader, picker)) = notices {
            let end = keep_watching(
                dir,
                store,
                &reader,
                picker,
                account_id,
                limits,
                report,
                connect,
                download_done,
            )
            .await;
            if end == End::Error(ErrorWord::LoginRefused) {
                notify::show(&Popup {
                    title: "tgm stopped checking for mail".into(),
                    body: "Gmail refused the login. Open tgm to log in again.".into(),
                });
            }
            return end;
        }
        let end = if download_done {
            End::Finished
        } else {
            drive(dir, store, account_id, limits, report, connect).await
        };
        if end != End::Finished {
            return end;
        }
        loop {
            if stop_requested(dir, pid) {
                return End::Stopped;
            }
            let done = may_exit(
                dir,
                store,
                account_id,
                lock,
                &|| report.end(End::Finished),
                &|| {},
            );
            if done {
                return End::Finished;
            }
            tokio::time::sleep(POLL).await;
        }
    };
    tokio::select! {
        end = finishing => end,
        end = sending => end,
    }
}

/// Watch mode: the first download if it is not done, then one connection in
/// IDLE, with a popup for new mail in the focus view after each check.
#[allow(clippy::too_many_arguments)]
async fn keep_watching<S: Secure>(
    dir: &Path,
    store: &Store,
    reader: &Store,
    mut picker: Picker,
    account_id: i64,
    limits: Limits,
    report: &Reporter<'_>,
    connect: impl Fn(ByteCounter) -> Connecting<S> + Clone + 'static,
    mut download_done: bool,
) -> End {
    let pid = report.pid;
    let mut backoff = Backoff::new();
    let never = Cell::new(false);
    let config = IdleConfig::with_timer(WATCH_TIMER);
    loop {
        if !download_done {
            let again = connect.clone();
            let end = drive(dir, store, account_id, limits.clone(), report, again).await;
            if end != End::Finished {
                return end;
            }
            download_done = true;
        }
        report.watching.set(true);
        report.write(State::Watching, None, None, None);
        let counter = ByteCounter::new();
        let budget =
            sync::budget::Budget::new(store, account_id, limits.clone(), Arc::new(SystemClock));
        let again = connect.clone();
        let counted = counter.clone();
        let mut pacing = Pacing::new(
            budget,
            counter.clone(),
            |wait: &Wait| report.waiting(wait),
            move || -> Reconnect<'_, S> {
                let fresh = again(counted.clone());
                Box::pin(async move { fresh.await.ok() })
            },
        );
        let fresh = connect.clone();
        let counted = counter.clone();
        let passed = Cell::new(false);
        let on_event = |event| match event {
            WatchEvent::Pass { .. } => {
                passed.set(true);
                report.write(State::Watching, None, None, None);
                match picker.pick(reader, unix_now()) {
                    // On a thread of its own: a slow notification service
                    // must not hold up the connection.
                    Ok(Some(popup)) => drop(std::thread::spawn(move || notify::show(&popup))),
                    Ok(None) => {}
                    Err(_) => log::warn!("notify: could not look for new mail"),
                }
            }
            WatchEvent::Idling => report.write(State::Watching, None, None, None),
            WatchEvent::Retrying { after } => report.offline(after.as_secs()),
            WatchEvent::ConnectionLost | WatchEvent::Reconnected => {}
        };
        let mut session = None;
        let ended = tokio::select! {
            result = sync::watch(
                &mut session,
                store,
                account_id,
                &mut pacing,
                &config,
                move || fresh(counted.clone()),
                on_event,
            ) => result,
            _ = interrupted(dir, pid, &never) => return End::Stopped,
        };
        let error = match ended {
            Ok(()) => return End::Error(ErrorWord::Other),
            Err(WatchError::Login(_)) => return End::Error(ErrorWord::LoginRefused),
            Err(WatchError::Sync(error)) => error,
        };
        let word = error_word_for(&error);
        log::warn!("background: watching ended with {word:?}");
        match error {
            SyncError::Store(_) | SyncError::NoAllMail | SyncError::NoChangeNumber => {
                return End::Error(word);
            }
            SyncError::FirstDownloadUnfinished => download_done = false,
            SyncError::Connection
            | SyncError::IncompleteListing
            | SyncError::ServerStopped
            | SyncError::MailboxReset => {}
        }
        if passed.get() {
            backoff.reset();
        }
        let seconds = backoff.next_wait();
        report.offline(seconds);
        if pause(dir, pid, seconds).await {
            return End::Stopped;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tg-bg-{}-{name}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn background_a_passphrase_lock_means_the_keyring_does_not_hold_the_key() {
        let dir = temp("lockmode");
        let keyring = Keyring::Folder(dir.join("keys"));
        // No key.mode: the keyring gives a key (and makes one).
        assert!(key_from_keyring(&dir, &keyring).unwrap().is_some());
        // With the lock on, even a working keyring is not asked: the
        // passphrase is needed.
        secrets::write_lock_mode(&dir, secrets::LockMode::Passphrase).unwrap();
        assert!(key_from_keyring(&dir, &keyring).unwrap().is_none());
    }

    fn file(state: State) -> StatusFile {
        StatusFile {
            state,
            pid: 4821,
            saved: 31_200,
            total: 180_400,
            retry_at: None,
            why: None,
            error: None,
            at: 1_000,
            unsent: 0,
            held: 0,
        }
    }

    fn holder(who: Who) -> Probe {
        Probe::Busy(Some(Holder {
            pid: 4821,
            who,
            suspended: false,
        }))
    }

    #[test]
    fn background_status_file_round_trips_and_ignores_unknown_lines() {
        let waiting = StatusFile {
            retry_at: Some(5_000),
            why: Some(WaitWhy::Throttled),
            ..file(State::Waiting)
        };
        assert_eq!(StatusFile::parse(&waiting.render()), Some(waiting));
        let failed = StatusFile {
            error: Some(ErrorWord::DiskFull),
            ..file(State::Error)
        };
        assert_eq!(StatusFile::parse(&failed.render()), Some(failed));
        let text = format!(
            "future thing\n{}more words here\n",
            file(State::Finished).render()
        );
        assert_eq!(StatusFile::parse(&text), Some(file(State::Finished)));
        assert_eq!(StatusFile::parse(""), None);
        assert_eq!(StatusFile::parse("state downloading\n"), None);
        assert_eq!(
            StatusFile::parse("state flying\npid 1\nsaved 1\ntotal 1\n"),
            None
        );
    }

    #[test]
    fn background_status_file_holds_only_words_and_numbers() {
        let text = file(State::Downloading).render();
        for line in text.lines() {
            let (key, value) = line.split_once(' ').unwrap();
            assert!(key.chars().all(|c| c.is_ascii_lowercase()), "{line}");
            assert!(
                value.chars().all(|c| c.is_ascii_alphanumeric() || c == '-'),
                "{line}"
            );
        }
    }

    #[test]
    fn background_status_text_says_what_is_going_on() {
        let now = 10_000;
        let running = status_text(
            Some(&file(State::Downloading)),
            &holder(Who::Background),
            now,
        );
        assert_eq!(
            running,
            "Downloading: 31,200 of 180,400 emails. Daily limit not reached."
        );
        let waiting = StatusFile {
            retry_at: Some(now + 3_600),
            why: Some(WaitWhy::DailyLimit),
            ..file(State::Waiting)
        };
        let text = status_text(Some(&waiting), &holder(Who::Background), now);
        assert!(
            text.starts_with("Waiting: today's download limit is reached."),
            "{text}"
        );
        assert!(text.contains("Continues at "), "{text}");
        // The clock went forward past the retry time: it is working again.
        let later = status_text(Some(&waiting), &holder(Who::Background), now + 7_200);
        assert!(later.starts_with("Downloading: "), "{later}");
        // A status written by another process is not trusted.
        let other = StatusFile {
            pid: 7,
            ..file(State::Downloading)
        };
        let text = status_text(Some(&other), &holder(Who::Background), now);
        assert_eq!(text, "Running (process 4821). No details yet.");
        let text = status_text(None, &holder(Who::Sync), now);
        assert!(
            text.starts_with("The background download is not running."),
            "{text}"
        );
        assert!(text.contains("Another tgm window"), "{text}");
    }

    #[test]
    fn background_status_text_after_it_ended() {
        let now = 10_000;
        let say = |f: Option<&StatusFile>| status_text(f, &Probe::Free, now);
        assert!(say(None).contains("tgm background start"));
        // Still marked as working but nobody holds the lock: it was killed.
        let text = say(Some(&file(State::Downloading)));
        assert!(
            text.starts_with("It stopped unexpectedly after 31,200 of 180,400"),
            "{text}"
        );
        assert!(text.contains("log file"), "{text}");
        let text = say(Some(&file(State::Stopped)));
        assert!(
            text.starts_with("Stopped. 31,200 of 180,400 emails saved."),
            "{text}"
        );
        let text = say(Some(&file(State::Finished)));
        assert!(text.starts_with("Finished."), "{text}");
        let failed = StatusFile {
            error: Some(ErrorWord::LoginRefused),
            ..file(State::Error)
        };
        assert_eq!(say(Some(&failed)), ErrorWord::LoginRefused.explain());
        // The saved count can pass the total (a total only counts this run).
        let more = StatusFile {
            saved: 5,
            total: 2,
            ..file(State::Stopped)
        };
        assert!(say(Some(&more)).contains("5 of 5 emails"));
    }

    #[test]
    fn background_every_error_word_reads_as_a_sentence_and_round_trips() {
        for word in [
            ErrorWord::LoginRefused,
            ErrorWord::NoPassphrase,
            ErrorWord::NoKeyringSession,
            ErrorWord::DiskFull,
            ErrorWord::LockBusy,
            ErrorWord::Other,
        ] {
            assert_eq!(ErrorWord::from_word(word.word()), Some(word));
            assert!(word.explain().ends_with('.'));
        }
    }

    #[test]
    fn background_stop_request_is_for_one_process_only() {
        let dir = temp("stop");
        assert!(!stop_requested(&dir, 10));
        request_stop(&dir, 10).unwrap();
        assert!(stop_requested(&dir, 10));
        // Someone else's request is old: ignored and removed.
        assert!(!stop_requested(&dir, 11));
        assert!(!dir.join(STOP_FILE).exists());
        fs::write(dir.join(STOP_FILE), "not a number").unwrap();
        assert!(!stop_requested(&dir, 10));
        assert!(!dir.join(STOP_FILE).exists());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_files_are_replaced_whole_and_leave_no_temporary_file() {
        let dir = temp("write");
        write_status(&dir, &file(State::Downloading));
        write_status(&dir, &file(State::Stopped));
        assert_eq!(read_status(&dir).unwrap().state, State::Stopped);
        let names: Vec<_> = fs::read_dir(&dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![STATUS_FILE.to_string()]);
        clear_files(&dir);
        assert!(read_status(&dir).is_none());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn background_files_are_private_from_the_start() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp("mode");
        write_status(&dir, &file(State::Downloading));
        request_stop(&dir, 1).unwrap();
        for name in [STATUS_FILE, STOP_FILE] {
            let mode = fs::metadata(dir.join(name)).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600, "{name}");
        }
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn background_wait_between_tries_grows_and_stops_growing() {
        let mut backoff = Backoff::new();
        let waits: Vec<u64> = (0..9).map(|_| backoff.next_wait()).collect();
        assert_eq!(waits, [5, 10, 20, 40, 80, 160, 300, 300, 300]);
        backoff.reset();
        assert_eq!(backoff.next_wait(), 5);
    }

    #[test]
    fn background_disk_full_is_told_from_other_database_errors() {
        let store = |text: &str| SyncError::Store(text.to_string());
        for text in [
            "database error: database or disk is full",
            "database file error: No space left on device (os error 28)",
            "database file error: There is not enough space on the disk. (os error 112)",
        ] {
            assert_eq!(error_word_for(&store(text)), ErrorWord::DiskFull, "{text}");
        }
        assert_eq!(
            error_word_for(&store("database error: locked")),
            ErrorWord::Other
        );
        assert_eq!(error_word_for(&SyncError::NoAllMail), ErrorWord::Other);
    }

    /// A reader that gives its bytes and then waits for ever, like a pipe
    /// whose other end is still open.
    struct Never(std::io::Cursor<Vec<u8>>, std::sync::mpsc::Receiver<()>);

    impl Read for Never {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.0.read(buf)?;
            if n == 0 {
                let _ = self.1.recv();
            }
            Ok(n)
        }
    }

    #[test]
    fn background_passphrase_pipe_gives_the_text_before_the_newline() {
        let wait = Duration::from_secs(5);
        assert_eq!(
            read_passphrase(&b"open sesame\n"[..], wait).unwrap(),
            "open sesame"
        );
        // Spaces, quotes and non-ASCII are part of it.
        assert_eq!(
            read_passphrase("  it's é \n".as_bytes(), wait).unwrap(),
            "  it's é "
        );
        // The pipe may close without the newline.
        assert_eq!(read_passphrase(&b"abc"[..], wait).unwrap(), "abc");
        // Only the first line counts.
        assert_eq!(read_passphrase(&b"one\ntwo\n"[..], wait).unwrap(), "one");
    }

    #[test]
    fn background_passphrase_pipe_refuses_nothing_too_long_and_not_text() {
        let wait = Duration::from_secs(5);
        assert_eq!(
            read_passphrase(std::io::empty(), wait),
            Err(PassphraseError::Empty)
        );
        assert_eq!(
            read_passphrase(&b"\n"[..], wait),
            Err(PassphraseError::Empty)
        );
        let long = vec![b'a'; PASSPHRASE_MAX + 50];
        assert_eq!(
            read_passphrase(std::io::Cursor::new(long), wait),
            Err(PassphraseError::Invalid)
        );
        assert_eq!(
            read_passphrase(&[0xff, 0xfe, b'\n'][..], wait),
            Err(PassphraseError::Invalid)
        );
    }

    #[test]
    fn background_passphrase_pipe_never_waits_for_ever() {
        // The starter died with the pipe still open: nothing ever comes.
        let (_hold, rx) = std::sync::mpsc::channel();
        let reader = Never(std::io::Cursor::new(Vec::new()), rx);
        let began = Instant::now();
        assert_eq!(
            read_passphrase(reader, Duration::from_millis(100)),
            Err(PassphraseError::TimedOut)
        );
        assert!(began.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn background_passphrase_write_to_a_dead_copy_is_a_plain_error() {
        struct Dead;
        impl Write for Dead {
            fn write(&mut self, _: &[u8]) -> io::Result<usize> {
                Err(io::ErrorKind::BrokenPipe.into())
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let message = send_passphrase(Dead, "secret words").unwrap_err();
        assert!(
            message.contains("ended before it received the passphrase"),
            "{message}"
        );
        assert!(!message.contains("secret"), "{message}");
        let mut sent = Vec::new();
        send_passphrase(&mut sent, "abc").unwrap();
        assert_eq!(sent, b"abc\n");
    }

    fn exit_env(name: &str) -> (PathBuf, Store, i64) {
        let dir = temp(name);
        let store = Store::open(
            &dir.join("mail.db"),
            &secrets::key_from_passphrase("k").unwrap(),
        )
        .unwrap();
        let account = store.add_account("me@gmail.com").unwrap();
        (dir, store, account)
    }

    fn queue_one(store: &Store, account: i64) {
        use crate::store::outbox::{Draft, UNDO_SECS};
        let id = store
            .outbox_create(
                account,
                &Draft {
                    to_list: "a@example.test".into(),
                    ..Draft::blank()
                },
                1000,
            )
            .unwrap();
        store
            .outbox_queue(id, "<a@x>", "D", b"RAW", 1000, UNDO_SECS)
            .unwrap()
            .unwrap();
    }

    #[test]
    fn background_exit_an_empty_outbox_ends_the_copy_after_the_last_word_and_the_lock_is_let_go() {
        let (dir, store, account) = exit_env("exit-empty");
        let mut lock = Some(WriterLock::acquire(&dir, Who::Background).unwrap());
        let said = Cell::new(0);
        let done = may_exit(
            &dir,
            &store,
            account,
            &mut lock,
            &|| said.set(said.get() + 1),
            &|| {},
        );
        assert!(done);
        assert!(lock.is_none(), "the lock was let go");
        assert_eq!(said.get(), 1, "the last word was written first");
        assert!(matches!(probe(&dir), Ok(Probe::Free)));
    }

    #[test]
    fn background_exit_unsent_mail_keeps_the_copy_and_the_lock() {
        let (dir, store, account) = exit_env("exit-busy");
        queue_one(&store, account);
        let mut lock = Some(WriterLock::acquire(&dir, Who::Background).unwrap());
        let said = Cell::new(0);
        assert!(!may_exit(
            &dir,
            &store,
            account,
            &mut lock,
            &|| said.set(1),
            &|| {}
        ));
        assert!(lock.is_some());
        assert_eq!(said.get(), 0);
    }

    #[test]
    fn background_exit_a_message_queued_after_the_lock_was_let_go_is_not_stranded() {
        let (dir, store, account) = exit_env("exit-race");
        let mut lock = Some(WriterLock::acquire(&dir, Who::Background).unwrap());
        // A window queues a message after the copy's first count and after
        // its lock release, and has not yet started its own sender.
        let done = may_exit(&dir, &store, account, &mut lock, &|| {}, &|| {
            queue_one(&store, account)
        });
        assert!(!done, "the copy takes the lock back and sends it");
        assert!(lock.is_some());
        assert!(matches!(
            probe(&dir),
            Ok(Probe::Busy(Some(Holder {
                who: Who::Background,
                ..
            })))
        ));
    }

    #[test]
    fn background_exit_a_window_that_took_the_lock_does_the_sending() {
        let (dir, store, account) = exit_env("exit-window");
        let mut lock = Some(WriterLock::acquire(&dir, Who::Background).unwrap());
        let window = Cell::new(None);
        let done = may_exit(&dir, &store, account, &mut lock, &|| {}, &|| {
            queue_one(&store, account);
            window.set(Some(WriterLock::acquire(&dir, Who::Sync).unwrap()));
        });
        assert!(done, "the window holds the lock and sends");
        assert!(lock.is_none());
        assert!(window.take().is_some());
    }

    #[test]
    fn background_status_shows_unsent_and_waiting_counts_and_old_files_still_parse() {
        let sending = StatusFile {
            unsent: 2,
            held: 1,
            ..file(State::Sending)
        };
        assert_eq!(StatusFile::parse(&sending.render()), Some(sending.clone()));
        let text = status_text(Some(&sending), &holder(Who::Background), 1_100);
        assert_eq!(text, "Sending: 2 unsent. 1 waiting for your OK.");
        let downloading = StatusFile {
            unsent: 3,
            ..file(State::Downloading)
        };
        let text = status_text(Some(&downloading), &holder(Who::Background), 1_100);
        assert!(text.contains("Sending: 3 unsent."), "{text}");
        // A status file from before step 19 has no such lines.
        let old =
            "state downloading\npid 4821\nsaved 1\ntotal 2\nretry 0\nwhy none\nerror none\nat 5\n";
        let parsed = StatusFile::parse(old).unwrap();
        assert_eq!((parsed.unsent, parsed.held), (0, 0));
    }

    #[test]
    fn background_upgrade_a_running_old_copy_is_stopped_before_the_database_is_upgraded() {
        let dir = temp("upgrade-stop");
        let key = secrets::key_from_passphrase("k").unwrap();
        drop(Store::open(&dir.join("mail.db"), &key).unwrap());
        // Nothing to do while the database is current.
        assert_eq!(stop_old_copy_before_upgrade(&dir, &key), None);
        // Make the database look like version 12, with an old copy running.
        {
            let conn = rusqlite::Connection::open(dir.join("mail.db")).unwrap();
            conn.execute_batch(&format!("PRAGMA key = {};", key.pragma_literal()))
                .unwrap();
            conn.pragma_update(None, "user_version", 12).unwrap();
        }
        for who in [Who::Background, Who::Watcher] {
            an_old_copy_is_stopped(&dir, &key, who);
        }
    }

    fn an_old_copy_is_stopped(dir: &Path, key: &DbKey, who: Who) {
        let lock = WriterLock::acquire(dir, who).unwrap();
        let _ = fs::remove_file(dir.join(STOP_FILE));
        let watcher_dir = dir.to_path_buf();
        let watcher = std::thread::spawn(move || {
            // The "old copy": it ends when a stop request names its process.
            let pid = std::process::id();
            for _ in 0..400 {
                if stop_requested(&watcher_dir, pid) {
                    drop(lock);
                    return true;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            false
        });
        let said = stop_old_copy_before_upgrade(dir, key);
        assert_eq!(
            said.as_deref(),
            Some("Stopped the background copy so the database can be upgraded.")
        );
        assert!(watcher.join().unwrap());
        // `status` and `stop` work from the files and never open the database.
        assert!(!status(dir).is_empty());
    }

    #[test]
    fn background_upgrade_nothing_is_stopped_when_no_copy_runs_or_the_database_is_current() {
        let dir = temp("upgrade-none");
        let key = secrets::key_from_passphrase("k").unwrap();
        assert_eq!(
            stop_old_copy_before_upgrade(&dir, &key),
            None,
            "no database yet"
        );
        drop(Store::open(&dir.join("mail.db"), &key).unwrap());
        let _lock = WriterLock::acquire(&dir, Who::Background).unwrap();
        assert_eq!(
            stop_old_copy_before_upgrade(&dir, &key),
            None,
            "already version 13"
        );
    }

    #[test]
    fn background_unsent_mail_is_counted_without_writing() {
        let (dir, store, account) = exit_env("unsent");
        let key = secrets::key_from_passphrase("k").unwrap();
        drop(store);
        assert_eq!(unsent_count(&dir, &key), Some(0));
        let store = Store::open(&dir.join("mail.db"), &key).unwrap();
        queue_one(&store, account);
        assert_eq!(unsent_count(&dir, &key), Some(1));
    }
}
