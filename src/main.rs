use std::cell::Cell;
use std::io::{IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use terminal_gmail::attachments;
use terminal_gmail::background;
use terminal_gmail::diagnose;
use terminal_gmail::diagnose_changes;
use terminal_gmail::diagnose_labels;
use terminal_gmail::imap::ImapError;
use terminal_gmail::imap::connect::{
    ByteCounter, GmailSession, GmailStream, Secure, connect_gmail, connect_gmail_counted, logout,
};
use terminal_gmail::import;
use terminal_gmail::lock::{LockError, Who, WriterLock};
use terminal_gmail::passlock;
use terminal_gmail::secrets::{
    self, AccountKey, AppPassword, DbKey, KeyStore, LockMode, Passphrase, SecretsError,
    SystemKeyring,
};
use terminal_gmail::store::{Store, StoreError, rekey};
use terminal_gmail::sync::budget::{
    Budget, Limits, Status, SystemClock, WaitReason, format_clock, format_wait,
};
use terminal_gmail::sync::runner::{Control, SyncStatus};
use terminal_gmail::sync::{self, Pacing, Progress, Reconnect, Wait};
use terminal_gmail::ui::onboarding;
use terminal_gmail::window_lock;
use terminal_gmail::{logging, ui, ui::setup};

/// Where the app keeps its files. The variable is for manual tests, so they
/// can use a throwaway folder.
const DATA_DIR_VARIABLE: &str = "TERMINAL_GMAIL_DATA_DIR";

const HELP: &str = "\
tgm - Gmail in your terminal

Usage: tgm [OPTION]
       tgm diagnose [--write | --changes [SECONDS] | --labels]
       tgm import <mbox file> [--apply]
       tgm watch [SECONDS]
       tgm background start|stop|status
       tgm bench generate|startup|inbox|sync|all [N]

Commands:
  diagnose           Check what Gmail supports. Prints no mail content.
  diagnose --write   Also test label removal. Use a throwaway account only.
  diagnose --labels  Count labels and try the category searches. Read-only, counts
                     only.
  diagnose --changes [SECONDS]
                     Read-only look at how Gmail reports changes (CHANGEDSINCE and
                     IDLE). Waits while you change things from your phone (default
                     180 seconds, 30 to 600). Prints counts only. Use a throwaway
                     account.
  import FILE        Compare a Google Takeout mbox file with your Gmail. Prints
                     counts only. Saves no mail. (import-check is the same.)
  import FILE --apply
                     Also save the text of every mail that matches exactly, so
                     it does not have to be downloaded. Everything else is
                     downloaded normally later. Stop any running download first.
  watch [SECONDS]    Keep the saved mail up to date. Waits for Gmail to push a change
                     (IDLE) and checks at once; also checks every SECONDS (default 30,
                     10 to 600). Finds new mail, changed flags and labels, and mail that
                     left All Mail (kept, marked removed). Reconnects by itself. Needs
                     the first download finished. Press Ctrl-C to stop. Prints counts
                     only.

  background start   Keep the first download going with this window closed. A hidden
                     copy of tgm downloads into the same saved mail, with the same
                     daily limit, and ends by itself when the first download is
                     complete. With no system keyring it asks for your passphrase once
                     (hidden) and keeps it in memory until it ends. Close the
                     terminal if you like.
  background status  Say what the background download is doing.
  background stop    End the background download after its current batch. The next
                     start continues. (Closing the terminal does not end it.)

  bench              Speed test with a made-up mailbox in a temporary folder, deleted at
                     the end. Uses its own throwaway key, never yours. Use a release
                     build. See `tgm bench` for the parts.

Options:
  -V, --version  Print the version
  -h, --help     Print this help";

fn main() -> ExitCode {
    started_at();
    let args: Vec<String> = std::env::args().skip(1).collect();
    match args
        .iter()
        .map(String::as_str)
        .collect::<Vec<_>>()
        .as_slice()
    {
        [] => run(Command::App),
        ["diagnose"] => run(Command::Diagnose { write: false }),
        ["diagnose", "--write"] => run(Command::Diagnose { write: true }),
        ["diagnose", "--labels"] => run(Command::DiagnoseLabels),
        ["diagnose", "--changes"] => run(Command::DiagnoseChanges { seconds: None }),
        ["diagnose", "--changes", seconds] => match seconds.parse::<u64>() {
            Ok(n) if (30..=600).contains(&n) => run(Command::DiagnoseChanges { seconds: Some(n) }),
            _ => {
                say_error("SECONDS must be a number from 30 to 600.");
                ExitCode::FAILURE
            }
        },
        ["bench", rest @ ..] => match terminal_gmail::bench::run(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(message) => {
                say_error(&message);
                ExitCode::FAILURE
            }
        },
        ["background", "start"] => run(Command::BackgroundStart),
        ["background", "stop"] => run(Command::BackgroundStop),
        ["background", "status"] => run(Command::BackgroundStatus),
        // Not in `--help`: only `background start` runs it.
        ["background", "run"] => run(Command::BackgroundRun { watch: false }),
        ["background", "run", "watch"] => run(Command::BackgroundRun { watch: true }),
        ["watch"] => run(Command::Watch { seconds: None }),
        ["watch", seconds] => match seconds.parse::<u64>() {
            Ok(n) if (10..=600).contains(&n) => run(Command::Watch { seconds: Some(n) }),
            _ => {
                say_error("SECONDS must be a number from 10 to 600.");
                ExitCode::FAILURE
            }
        },
        ["import-check" | "import", path] => run(Command::Import {
            path: PathBuf::from(path),
            apply: false,
        }),
        ["import", path, "--apply"] | ["import", "--apply", path] => run(Command::Import {
            path: PathBuf::from(path),
            apply: true,
        }),
        ["-V" | "--version"] => {
            println!("tgm {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        ["-h" | "--help"] => {
            println!("{HELP}");
            ExitCode::SUCCESS
        }
        _ => {
            say_error(&format!("Unknown option.\n\n{HELP}"));
            ExitCode::from(2)
        }
    }
}

fn data_dir() -> Option<PathBuf> {
    std::env::var_os(DATA_DIR_VARIABLE)
        .map(PathBuf::from)
        .or_else(logging::default_dir)
}

/// Where the database key came from decides where the app password is kept.
#[derive(Clone, Copy, PartialEq, Eq)]
enum KeyMode {
    Keyring,
    Passphrase,
}

enum Command {
    App,
    Diagnose { write: bool },
    DiagnoseChanges { seconds: Option<u64> },
    DiagnoseLabels,
    Import { path: PathBuf, apply: bool },
    Watch { seconds: Option<u64> },
    BackgroundStart,
    BackgroundStop,
    BackgroundStatus,
    BackgroundRun { watch: bool },
}

/// Prints an error. `eprintln!` would panic if the terminal is gone.
fn say_error(message: &str) {
    let _ = writeln!(std::io::stderr(), "{message}");
}

/// Prints a line where the terminal may be gone (`println!` would panic).
fn say(message: &str) {
    let _ = writeln!(std::io::stdout(), "{message}");
}

fn run(command: Command) -> ExitCode {
    let Some(dir) = data_dir() else {
        say_error("No home folder found.");
        return ExitCode::FAILURE;
    };
    // The full window takes its lock first: before the log, the attachment
    // cleanup, any prompt. A second window touches nothing. Held until exit.
    let _window = if matches!(command, Command::App) {
        match window_lock::WindowLock::acquire(&dir) {
            Ok(lock) => Some(lock),
            Err(window_lock::WindowLockError::Busy) => {
                say_error(window_lock::BUSY_MESSAGE);
                return ExitCode::FAILURE;
            }
            Err(window_lock::WindowLockError::Io(kind)) => {
                say_error(&format!("Could not take the window lock: {kind}."));
                return ExitCode::FAILURE;
            }
        }
    } else {
        None
    };
    // A broken log must not stop the app from starting.
    if let Err(error) = logging::init(&dir) {
        say_error(&format!("Warning: no log file: {error}"));
    }
    log::info!("started, version {}", env!("CARGO_PKG_VERSION"));
    // Plain copies of attachments an earlier run could not remove (killed,
    // power cut). Before anything that can fail.
    let (_, leftovers) = attachments::places(&dir);
    let failed = attachments::clean_leftovers(&leftovers);
    if failed > 0 {
        log::warn!("attachments: {failed} old copies could not be removed");
    }
    let result = match command {
        Command::App => run_app(&dir),
        Command::Diagnose { write } => run_diagnose(&dir, write),
        Command::DiagnoseChanges { seconds } => run_diagnose_changes(&dir, seconds),
        Command::DiagnoseLabels => run_diagnose_labels(&dir),
        Command::Import { path, apply } => run_import(&dir, &path, apply),
        Command::Watch { seconds } => run_watch(&dir, seconds),
        Command::BackgroundStart => run_background_start(&dir),
        Command::BackgroundStop => {
            background::stop(&dir, background::default_stop_wait()).map(|text| println!("{text}"))
        }
        Command::BackgroundStatus => {
            println!("{}", background::status(&dir));
            Ok(())
        }
        Command::BackgroundRun { watch } => match background::run(
            &dir,
            &background::Keyring::from_environment(),
            std::io::stdin(),
            watch,
        ) {
            background::End::Finished | background::End::Stopped => Ok(()),
            background::End::Error(word) => Err(word.explain().to_string()),
        },
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            say_error(&message);
            ExitCode::FAILURE
        }
    }
}

/// A saved login. `fallback` is a second password to try once if Gmail says
/// the first is wrong: it is only set when the account's own slot and the old
/// shared slot held different passwords.
struct SavedLogin {
    address: String,
    password: AppPassword,
    fallback: Option<AppPassword>,
}

/// The opened database, how its key is kept, and the saved login if any.
type Account = (Store, KeyMode, Option<SavedLogin>);

fn open_account(dir: &Path) -> Result<Account, String> {
    open_account_with_key(dir, None).map(|o| (o.store, o.mode, o.saved))
}

/// Like `open_account`, and also gives the database key (the screen opens a
/// second connection and the sync thread a third) and, with a passphrase
/// lock, the passphrase for this session (memory only).
fn open_account_with_key(dir: &Path, given: Option<&Passphrase>) -> Result<Opened, String> {
    let db_path = dir.join("mail.db");
    // A lock change that was interrupted is finished or undone first.
    if let Err(error) = rekey::recover(dir) {
        log::warn!("lock change recovery failed: {error}");
        return Err(
            "A change of the passphrase lock was interrupted and could not be \
                    finished. Nothing was lost: see README, \"Passphrase lock\"."
                .into(),
        );
    }
    // A passphrase from the first-run setup makes the lock: the file says so
    // before the database is made under that key.
    if given.is_some() {
        secrets::write_lock_mode(dir, LockMode::Passphrase).map_err(|e| e.to_string())?;
    }
    let lock = secrets::read_lock_mode(dir).map_err(|e| e.to_string())?;
    let (store, key, mode, passphrase) = match (lock, given) {
        (LockMode::Passphrase, Some(given)) => {
            let key = given.key().map_err(|e| e.to_string())?;
            let store = open_store(&db_path, &key).map_err(|e| e.to_string())?;
            (store, key, KeyMode::Passphrase, Some(given.clone()))
        }
        (LockMode::Passphrase, None) => open_with_lock(&db_path)?,
        (LockMode::Keyring, _) => {
            let (key, mode, passphrase) = open_key(!db_path.exists())?;
            let store = open_store(&db_path, &key).map_err(|e| e.to_string())?;
            (store, key, mode, passphrase)
        }
    };
    // The kept copy from a lock change is no longer needed.
    rekey::finish_after_open(dir);
    let saved = match store.first_account_email().map_err(|e| e.to_string())? {
        None => None,
        Some(address) => {
            load_password(mode, &store, &address)?.map(|(password, fallback)| SavedLogin {
                address,
                password,
                fallback,
            })
        }
    };
    Ok(Opened {
        store,
        mode,
        saved,
        key,
        passphrase,
    })
}

/// `Store::open`, after a running hidden copy of an older build is stopped
/// (it would fail at its next open once the database is upgraded).
fn open_store(db_path: &Path, key: &DbKey) -> Result<Store, StoreError> {
    if let Some(line) = db_path
        .parent()
        .and_then(|dir| background::stop_old_copy_before_upgrade(dir, key))
    {
        say(&line);
    }
    Store::open(db_path, key)
}

/// The database key, and the lock's passphrase if there is one (memory only).
struct Session {
    key: DbKey,
    passphrase: Option<Passphrase>,
    /// The guided setup just ran: the welcome page follows the loading page.
    first_run: bool,
}

/// Everything `open_account_with_key` found.
struct Opened {
    store: Store,
    mode: KeyMode,
    saved: Option<SavedLogin>,
    key: DbKey,
    passphrase: Option<Passphrase>,
}

/// The lock is on: ask for the passphrase (three tries, then stop with no
/// change). Never says which part was wrong beyond "did not open".
fn open_with_lock(db_path: &Path) -> Result<(Store, DbKey, KeyMode, Option<Passphrase>), String> {
    for attempt in 1..=LOCK_TRIES {
        let typed = setup::read_hidden("Passphrase: ")
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Cancelled.".to_string())?;
        let Ok(passphrase) = Passphrase::new(&typed) else {
            println!("That passphrase did not open your saved mail.");
            continue;
        };
        let key = passphrase.key().map_err(|e| e.to_string())?;
        match open_store(db_path, &key) {
            Ok(store) => return Ok((store, key, KeyMode::Passphrase, Some(passphrase))),
            Err(StoreError::WrongKey) => {
                log::info!("lock: wrong passphrase, try {attempt}");
                println!("That passphrase did not open your saved mail.");
            }
            Err(other) => return Err(other.to_string()),
        }
    }
    // Three wrong tries. Nothing was changed. A forgotten passphrase cannot
    // be recovered, but the mail can be downloaded again.
    println!("Three wrong passphrases. Nothing was changed.");
    println!(
        "If you forgot it, the saved mail cannot be opened again, but it can be downloaded \
         again (that counts against Gmail's daily download limit). Starting again deletes \
         only the copy on this computer; nothing in Gmail changes."
    );
    let answer = setup::read_line("Type delete to start again, or press Enter to quit: ")
        .map_err(|e| e.to_string())?;
    if answer.as_deref() == Some("delete") {
        let dir = db_path.parent().unwrap_or(Path::new("."));
        passlock::delete_local_copy(dir).map_err(|e| format!("Could not delete it: {e}"))?;
        log::info!("lock: the local copy was deleted after a forgotten passphrase");
        return Err("The local copy was deleted. Start tgm again to set up.".into());
    }
    Err("Nothing was changed.".into())
}

/// Wrong passphrases allowed at the prompt before the program ends.
const LOCK_TRIES: u32 = 3;

/// The guided first-run setup. `None` means the person quit.
fn run_first_run() -> Result<Option<onboarding::Outcome>, String> {
    // Only reads: nothing is made in the keyring if the setup is cancelled.
    let keyring = !matches!(
        SystemKeyring::database_key().load(),
        Err(SecretsError::KeyringUnavailable)
    );
    let check: onboarding::CheckFn = Arc::new(|address, password| {
        let runtime = new_runtime().map_err(|_| ImapError::Other)?;
        let counter = ByteCounter::new();
        runtime.block_on(async {
            let mut session = connect_gmail_counted(address, password, &counter).await?;
            logout(&mut session).await;
            Ok(())
        })
    });
    onboarding::run(keyring, check).map_err(|e| format!("Could not use the terminal: {e}"))
}

fn new_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Could not start: {e}"))
}

/// The app: the window, opened again as often as a change asks for.
fn run_app(dir: &Path) -> Result<(), String> {
    let mut carry = None;
    loop {
        match start(dir, carry.take())? {
            Next::Done => return Ok(()),
            Next::Restart(passphrase) => carry = passphrase,
        }
    }
}

/// What to do after the window closes.
enum Next {
    Done,
    /// Open the window again (a lock change or a new app password was done).
    /// Carries the passphrase of the session, so it is not asked again.
    Restart(Option<Passphrase>),
}

fn start(dir: &Path, restart_with: Option<Passphrase>) -> Result<Next, String> {
    // The three test-only variables change the download limits. Wrong values
    // stop the start, so a typo cannot silently mean "no limit".
    let limits = Limits::from_environment()?;
    if limits.is_test() {
        println!("{}", limits.notice());
        log::info!("{}", limits.notice());
    }
    // In the background the screen could not use the terminal: the program
    // would be stopped, or fight the shell for it. Say so before the lock.
    if std::io::stdin().is_terminal() && !ui::in_foreground() {
        return Err("tgm must run in the foreground (without `&`).".into());
    }
    // The screen needs a real terminal. Without one (a pipe, a script) the
    // app keeps its old text behaviour.
    let screen = std::io::stdout().is_terminal() && std::io::stdin().is_terminal();
    // The first run on a terminal is the guided setup. It runs before the
    // database is made, so the database is made under the right key.
    let mut early_writer = None;
    let mut fresh: Option<onboarding::Outcome> = None;
    if screen && !dir.join("mail.db").exists() {
        // A hidden copy of an earlier install may hold the lock: say so now,
        // not after the questions.
        background::stop_watcher(dir);
        early_writer = Some(WriterLock::acquire(dir, Who::Sync).map_err(|e| e.to_string())?);
        match run_first_run()? {
            Some(outcome) => fresh = Some(outcome),
            None => {
                println!("Setup cancelled. Nothing was saved.");
                return Ok(Next::Done);
            }
        }
    }
    let given = fresh
        .as_ref()
        .and_then(|o| o.passphrase.clone())
        .or(restart_with);
    if let Some(outcome) = &fresh
        && outcome.passphrase.is_none()
    {
        // A lock file left by an earlier, cancelled setup must not apply.
        let _ = std::fs::remove_file(dir.join(secrets::KEY_MODE_FILE));
    }
    let Opened {
        store,
        mode,
        mut saved,
        key,
        passphrase,
    } = open_account_with_key(dir, given.as_ref())?;
    let first_run = fresh.is_some();
    let mut just_logged_in = None;
    if let Some(outcome) = fresh {
        // The login worked in the wizard: save it now.
        store
            .ensure_account(&outcome.address)
            .map_err(|e| e.to_string())?;
        save_password(mode, &store, &outcome.address, &outcome.password)?;
        just_logged_in = Some((outcome.address, outcome.password));
        saved = None;
    }
    // The check for new mail holds the lock while no window is open. It is
    // stopped only now, so a cancelled passphrase prompt leaves it running.
    background::stop_watcher(dir);
    // One writer at a time: a Takeout import must not run while this does.
    // With a screen, a busy lock only means waiting before syncing.
    let writer = match early_writer {
        Some(lock) => Some(lock),
        None => match WriterLock::acquire(dir, Who::Sync) {
            Ok(lock) => Some(lock),
            Err(LockError::Busy { .. }) if screen && saved.is_some() => None,
            Err(error) => return Err(error.to_string()),
        },
    };
    // A saved login with a second password to try needs the plain-text login
    // once (it repairs the slot); everything else with a saved login opens
    // the screen at once, with or without a network.
    let go_straight = screen && saved.as_ref().is_some_and(|login| login.fallback.is_none());
    let (address, password) = if let Some(login) = just_logged_in {
        login
    } else if go_straight {
        let login = saved.expect("checked above");
        (login.address, login.password)
    } else {
        match text_login(dir, &store, mode, saved, limits.clone(), screen)? {
            Some(login) => login,
            None => return Ok(Next::Done),
        }
    };
    let keys = Session {
        key,
        passphrase,
        first_run,
    };
    open_screen(dir, store, keys, address, password, limits, writer)
}

/// The first-run questions and the login check, in plain text. With
/// `to_screen` it ends after a good login and gives the login back; without,
/// it downloads right here, as before, and gives `None`.
fn text_login(
    dir: &Path,
    store: &Store,
    mode: KeyMode,
    saved: Option<SavedLogin>,
    limits: Limits,
    to_screen: bool,
) -> Result<Option<(String, AppPassword)>, String> {
    let _ = dir;
    let runtime = new_runtime()?;

    let mut next = saved;
    if next.is_none() {
        println!("{}", setup::INTRO);
    }
    loop {
        let (address, mut password, mut fallback, from_setup) = match next.take() {
            Some(login) => (login.address, login.password, login.fallback, false),
            None => match setup::ask_credentials().map_err(|e| e.to_string())? {
                Some((address, password)) => (address, password, None, true),
                None => return Err("Setup cancelled. Nothing was saved.".into()),
            },
        };
        println!("Logging in...");
        let mut used_fallback = false;
        loop {
            let counter = ByteCounter::new();
            match runtime.block_on(connect_gmail_counted(&address, &password, &counter)) {
                Ok(mut session) => {
                    let account_id = store.ensure_account(&address).map_err(|e| e.to_string())?;
                    if from_setup {
                        save_password(mode, store, &address, &password)?;
                        println!("Logged in. Your app password is saved.");
                    } else {
                        println!("Logged in.");
                        if used_fallback {
                            repair_password_slot(mode, &address);
                        }
                    }
                    if to_screen {
                        runtime.block_on(logout(&mut session));
                        return Ok(Some((address, password)));
                    }
                    let login = Login {
                        address: &address,
                        password: &password,
                    };
                    download_after_login(
                        &runtime,
                        store,
                        account_id,
                        &mut session,
                        &counter,
                        limits,
                        login,
                    )?;
                    return Ok(None);
                }
                Err(error) => {
                    // The account's own slot and the old shared slot held
                    // different passwords: try the other one once.
                    if error == ImapError::WrongPassword
                        && let Some(other) = fallback.take()
                    {
                        password = other;
                        used_fallback = true;
                        continue;
                    }
                    println!("{error}");
                    if error.is_temporary() && setup::ask_retry().map_err(|e| e.to_string())? {
                        continue;
                    }
                    break;
                }
            }
        }
        if !from_setup {
            println!("Enter your details again.");
        }
    }
}

/// The inbox screen, with sync on its own thread.
fn open_screen(
    dir: &Path,
    store: Store,
    keys: Session,
    address: String,
    password: AppPassword,
    limits: Limits,
    writer: Option<WriterLock>,
) -> Result<Next, String> {
    let Session {
        key,
        passphrase,
        first_run,
    } = keys;
    let settings_address = address.clone();
    let settings_password = password.clone();
    let replace_address = address.clone();
    let replace_key = key.clone();
    let lock_address = address.clone();
    let lock_password = password.clone();
    let lock_key = key.clone();
    let search_key = key.clone();
    let account_id = store.ensure_account(&address).map_err(|e| e.to_string())?;
    let downloaded = store
        .sync_progress(account_id)
        .map_err(|e| e.to_string())?
        .is_some_and(|p| p.complete);
    let db_path = dir.join("mail.db");
    // The writer connection has done its work (the upgrade); the screen
    // reads and queues changes through its own, the sync thread writes
    // through its own.
    drop(store);
    let reader = Store::open_screen(&db_path, &key).map_err(|e| e.to_string())?;

    let control = Control::new();
    let (to_screen, from_threads) = ui::channel();
    let (sync_tx, sync_rx) = std::sync::mpsc::channel();
    let thread_error = |e: std::io::Error| format!("Could not start: {e}");
    ui::spawn_forwarder(sync_rx, to_screen.clone()).map_err(thread_error)?;
    ui::spawn_input(to_screen.clone()).map_err(thread_error)?;
    ui::spawn_signals(control.clone(), to_screen.clone()).map_err(thread_error)?;
    if writer.is_some() {
        control.set_writer();
    }
    let trash = sync::trash::spawn(
        sync::trash::Spawn {
            db_path: db_path.clone(),
            key: key.clone(),
            address: address.clone(),
            password: password.clone(),
            account_id,
            limits: limits.clone(),
            control: control.clone(),
        },
        {
            let to_screen = to_screen.clone();
            move |event| {
                let _ = to_screen.send(ui::Msg::Trash(event));
            }
        },
    )
    .map_err(thread_error)?;
    let downloads = sync::attachments::spawn(
        sync::attachments::Spawn {
            db_path: db_path.clone(),
            key: key.clone(),
            address: address.clone(),
            password: password.clone(),
            account_id,
            limits: limits.clone(),
            control: control.clone(),
        },
        move |event| {
            let _ = to_screen.send(ui::Msg::Attachment(event));
        },
    )
    .map_err(thread_error)?;
    let copies = attachments::TempCopies::new(attachments::places(dir).0);
    let sent = sync_tx.clone();
    sync::actions::spawn(
        sync::actions::Spawn {
            db_path: db_path.clone(),
            key: key.clone(),
            address: address.clone(),
            password: password.clone(),
            account_id,
            limits: limits.clone(),
            control: control.clone(),
        },
        {
            let sent = sent.clone();
            move || {
                let _ = sent.send(sync::runner::SyncMsg::Changed);
            }
        },
        move |msgid| {
            let _ = sent.send(sync::runner::SyncMsg::Restored(msgid));
        },
    )
    .map_err(thread_error)?;

    sync::outbox::spawn(
        sync::outbox::Spawn {
            db_path: db_path.clone(),
            key: key.clone(),
            address: address.clone(),
            password: password.clone(),
            account_id,
            control: control.clone(),
        },
        {
            let changed = sync_tx.clone();
            move || {
                let _ = changed.send(sync::runner::SyncMsg::Changed);
            }
        },
    )
    .map_err(thread_error)?;

    let handle = sync::runner::spawn(
        sync::runner::Spawn {
            db_path,
            key,
            address: address.clone(),
            password,
            account_id,
            limits,
            interval: std::time::Duration::from_secs(WATCH_INTERVAL_SECS),
            dir: dir.to_path_buf(),
            lock: writer,
        },
        control.clone(),
        sync_tx,
    )
    .map_err(thread_error)?;
    let extras = ui::Extras {
        loading: !downloaded,
        welcome: first_run,
        data_dir: Some(dir.to_path_buf()),
        search: Some(ui::held_index::Setup {
            db_path: dir.join("mail.db"),
            key: search_key,
            file: dir.join("search.idx"),
        }),
        settings: Some(ui::settings::Facts {
            address: settings_address,
            app_password: settings_password,
            passphrase: passphrase.clone(),
            // Only needed to remove a lock: looked up only when there is one.
            keyring: passphrase.is_none()
                || !matches!(
                    SystemKeyring::database_key().load(),
                    Err(SecretsError::KeyringUnavailable)
                ),
            folder: dir.to_path_buf(),
        }),
        replace_password: Some(replace_password(
            dir,
            replace_address,
            replace_key,
            if passphrase.is_some() {
                KeyMode::Passphrase
            } else {
                KeyMode::Keyring
            },
        )),
    };
    let result = ui::run_with(
        ui::ScreenArgs {
            reader,
            account_id,
            address,
            downloaded,
            control: control.clone(),
            status: SyncStatus::Starting,
            started: started_at(),
            downloads,
            copies,
            trash,
        },
        extras,
        &from_threads,
    );
    // Give the sync thread a moment to log out; never wait for a stalled one.
    control.quit();
    let end = std::time::Instant::now() + std::time::Duration::from_secs(3);
    while !handle.is_finished() && std::time::Instant::now() < end {
        std::thread::sleep(std::time::Duration::from_millis(25));
    }
    let exit = match result {
        Ok(exit) => exit,
        // Drawing to a closed terminal can fail before the hang-up is read:
        // that is closing the window.
        #[cfg(unix)]
        Err(_) if ui::terminal_hung_up(libc::STDIN_FILENO) => ui::Exit::Quit,
        Err(error) => return Err(error),
    };
    match exit {
        ui::Exit::Quit => {
            // The window has ended and let go of the writer lock. The hidden
            // copy sends what waits and checks for new mail. Only a real
            // quit: a lock change or a restart must not start a copy that
            // would hold the database.
            let passphrase = passphrase.as_ref().map(Passphrase::expose);
            let after = match background::Settings::from_environment(dir) {
                Ok(mut settings) => background::after_quit(&mut settings, &lock_key, passphrase),
                Err(_) => background::AfterQuit::NotStarted(0),
            };
            match after {
                background::AfterQuit::Watching(waiting) => {
                    if waiting > 0 {
                        say(&format!(
                            "{waiting} still waiting to send; it goes out when you are online."
                        ));
                    }
                    say("tgm keeps checking for new mail. To stop it: tgm background stop");
                }
                background::AfterQuit::NotStarted(0) => {
                    say("Could not start checking for new mail. Details are in the log file.");
                }
                background::AfterQuit::NotStarted(waiting) => say(&format!(
                    "{waiting} still waiting to send; it goes out next time you open tgm."
                )),
            }
            Ok(Next::Done)
        }
        // `b` on the loading page: the window's sync thread has ended and let
        // go of the writer lock, so the hidden copy can take over.
        ui::Exit::Background => {
            hand_over_to_background(dir, passphrase.as_ref())?;
            Ok(Next::Done)
        }
        ui::Exit::Restart => {
            say("The new app password works and is saved.");
            Ok(Next::Restart(passphrase))
        }
        ui::Exit::Lock(change) => {
            // The other parts of the window close their own handles on the
            // database a moment after the screen ends.
            std::thread::sleep(std::time::Duration::from_millis(300));
            if background::stop_before_lock_change(dir) {
                say("Stopped the background copy so the lock can be changed.");
            }
            let database_slot = SystemKeyring::database_key();
            let app_slot = AccountKey::new(&lock_address)
                .map(|account| SystemKeyring::app_password(&account))
                .map_err(|e| e.to_string())?;
            let ctx = passlock::Context {
                dir,
                address: &lock_address,
                app_password: &lock_password,
                current_key: &lock_key,
                database_key_slot: &database_slot,
                app_password_slot: &app_slot,
            };
            match passlock::apply(&ctx, &change) {
                Ok(()) => {
                    let (next, said) = match change {
                        passlock::LockChange::Set(p) => (Some(p), "The passphrase lock is on."),
                        passlock::LockChange::Change(p) => (Some(p), "The passphrase was changed."),
                        passlock::LockChange::Remove => (None, "The passphrase lock is off."),
                    };
                    say(said);
                    Ok(Next::Restart(next))
                }
                Err(message) => {
                    // Nothing was changed. Say why, then go back.
                    say(&message);
                    say("Press Enter to go back.");
                    let _ = setup::read_line("");
                    Ok(Next::Restart(passphrase))
                }
            }
        }
    }
}

/// Tests a new app password with Gmail and, only if it works, saves it where
/// the old one was kept. Never logs the password.
fn replace_password(dir: &Path, address: String, key: DbKey, mode: KeyMode) -> ui::ReplaceFn {
    let db_path = dir.join("mail.db");
    Arc::new(move |password: &AppPassword| {
        let runtime = new_runtime()?;
        let counter = ByteCounter::new();
        runtime
            .block_on(async {
                let mut session = connect_gmail_counted(&address, password, &counter).await?;
                logout(&mut session).await;
                Ok::<(), ImapError>(())
            })
            .map_err(|e| e.to_string())?;
        let store = Store::open(&db_path, &key).map_err(|e| e.to_string())?;
        save_password(mode, &store, &address, password)
    })
}

/// Starts the hidden download with the same checks as `tgm background
/// start`. The passphrase of this session (if there is a lock) goes to it
/// through the pipe, never by command line or environment.
fn hand_over_to_background(dir: &Path, passphrase: Option<&Passphrase>) -> Result<(), String> {
    let mut settings = background::Settings::from_environment(dir)?;
    let mut give = || Ok(passphrase.map(|p| p.expose().to_string()));
    let mut input = background::StartInput {
        has_terminal: true,
        read_passphrase: &mut give,
    };
    say(&background::start_watch(&mut settings, &mut input)?);
    Ok(())
}

/// When the program started (set first thing in `main`).
static STARTED: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();

fn started_at() -> std::time::Instant {
    *STARTED.get_or_init(std::time::Instant::now)
}

/// The login to use again if the connection dies during a long wait.
struct Login<'a> {
    address: &'a str,
    password: &'a AppPassword,
}

/// What to print when the download has to wait. Counts and times only. The
/// counts are for the whole mailbox, so they agree with the progress line and
/// do not start again from zero after a restart. The retry time is in this
/// computer's time zone.
fn wait_message(wait: &Wait) -> String {
    wait_message_with(wait, &format_clock(wait.until, wait.now))
}

fn wait_message_with(wait: &Wait, retry_at: &str) -> String {
    let why = match wait.reason {
        WaitReason::DailyLimit => "Paused: today's download limit is reached.",
        WaitReason::Throttled => {
            "Paused: Gmail refused the download, most likely because of its daily limit (other \
             devices count too)."
        }
    };
    format!(
        "{why} {} of {} {} saved so far. Continuing at {retry_at} ({}). Press Ctrl-C to stop; \
         the next start continues.",
        sync::format_count(wait.done),
        sync::format_count(wait.total),
        sync::message_noun(wait.total),
        format_wait(wait.until - wait.now)
    )
}

/// `is` for one, `are` for any other count: `1 message is saved`.
fn is_are(n: u32) -> &'static str {
    if n == 1 { "is" } else { "are" }
}

/// The first download, started right after a successful login. It prints
/// counts only. When the daily limit is reached it says so, waits, and goes on
/// in the same run. Ctrl-C stops it, also during a wait: the batch in flight
/// is thrown away and everything saved before it stays, so the next start
/// continues.
fn download_after_login(
    runtime: &tokio::runtime::Runtime,
    store: &Store,
    account_id: i64,
    session: &mut GmailSession,
    counter: &ByteCounter,
    limits: Limits,
    login: Login<'_>,
) -> Result<(), String> {
    println!(
        "Downloading your mail, newest first. Press Ctrl-C to stop; the next start continues."
    );
    let on_terminal = std::io::stdout().is_terminal();
    let showed_progress = Cell::new(false);
    let mut progress = |p: Progress| {
        showed_progress.set(true);
        let line = format!(
            "Saved {} of {} {} ({} skipped)",
            sync::format_count(p.done),
            sync::format_count(p.total),
            sync::message_noun(p.total),
            sync::format_count(p.skipped)
        );
        if on_terminal {
            print!("\r{line}   ");
            let _ = std::io::Write::flush(&mut std::io::stdout());
        } else {
            println!("{line}");
        }
    };
    let budget = Budget::new(store, account_id, limits, Arc::new(SystemClock));
    let mut pacing = Pacing::new(
        budget,
        counter.clone(),
        |wait: &Wait| {
            if on_terminal && showed_progress.replace(false) {
                println!();
            }
            println!("{}", wait_message(wait));
        },
        || -> Reconnect<'_, GmailStream> {
            Box::pin(async {
                connect_gmail_counted(login.address, login.password, counter)
                    .await
                    .ok()
            })
        },
    );
    let result = runtime.block_on(async {
        tokio::select! {
            outcome = sync::initial_sync(session, store, account_id, &mut pacing, &mut progress) => Some(outcome),
            _ = tokio::signal::ctrl_c() => None,
        }
    });
    if on_terminal && showed_progress.get() {
        println!();
    }
    match result {
        None => {
            // The session is dropped, not logged out: it was cut in the middle
            // of a command, or asleep in a wait.
            let saved = store.account_message_count(account_id).unwrap_or(0);
            log::info!("sync: stopped by the user, stored messages: {saved}");
            println!(
                "Stopped. {} {} saved. Start the app again to continue.",
                sync::format_messages(saved),
                is_are(saved)
            );
            Ok(())
        }
        Some(Ok(summary)) => {
            runtime.block_on(logout(session));
            println!("{}", describe(&summary));
            Ok(())
        }
        Some(Err(error)) => Err(error.to_string()),
    }
}

fn describe(summary: &sync::Summary) -> String {
    let n = sync::format_count;
    if summary.listed == 0 {
        return "Your All Mail is empty. Nothing to download.".into();
    }
    if summary.saved == 0 && summary.skipped() == 0 && summary.not_returned == 0 {
        return format!(
            "Up to date. {} {} saved.",
            sync::format_messages(summary.already_stored),
            is_are(summary.already_stored)
        );
    }
    let mut text = format!("Done: {} saved", n(summary.saved));
    if summary.already_stored > 0 {
        text.push_str(&format!(
            " ({} already saved before)",
            n(summary.already_stored)
        ));
    }
    if summary.partly_stored > 0 {
        text.push_str(&format!(
            ", {} only partly readable",
            n(summary.partly_stored)
        ));
    }
    text.push('.');
    if summary.complete() {
        if summary.skipped() > 0 {
            text.push_str(&format!(" Complete with {} skipped.", n(summary.skipped())));
        } else {
            text.push_str(" Complete.");
        }
    } else {
        let them = if summary.not_returned == 1 {
            "It"
        } else {
            "They"
        };
        text.push_str(&format!(
            " Not complete: Gmail did not return {}. {them} {} tried again at the next start.",
            sync::format_messages(summary.not_returned),
            if summary.not_returned == 1 {
                "is"
            } else {
                "are"
            }
        ));
    }
    text
}

fn open_key(first_run: bool) -> Result<(DbKey, KeyMode, Option<Passphrase>), String> {
    match secrets::key_from_keyring(&SystemKeyring::database_key()) {
        Ok(key) => Ok((key, KeyMode::Keyring, None)),
        Err(SecretsError::KeyringUnavailable) => {
            println!("No system keyring was found, so a passphrase will protect your mail.");
            let typed = ask_passphrase(first_run)?;
            let passphrase = Passphrase::new(&typed).map_err(|e| e.to_string())?;
            let key = passphrase.key().map_err(|e| e.to_string())?;
            Ok((key, KeyMode::Passphrase, Some(passphrase)))
        }
        Err(error) => Err(error.to_string()),
    }
}

fn ask_passphrase(confirm: bool) -> Result<String, String> {
    let ask = |prompt: &str| -> Result<String, String> {
        setup::read_hidden(prompt)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| "Cancelled.".to_string())
    };
    let first = ask("Passphrase: ")?;
    if confirm {
        println!("If you forget this passphrase, your saved mail cannot be opened again.");
        if ask("Type it again: ")? != first {
            return Err("The two passphrases are different.".into());
        }
    }
    Ok(first)
}

/// The saved password for one account, and a second one to try if the first
/// is wrong (see [`SavedLogin`]). In keyring mode this first moves the password
/// from the old shared slot to the account's own slot, if that has not been
/// done yet. A failed move never blocks the login and never loses the password.
fn load_password(
    mode: KeyMode,
    store: &Store,
    address: &str,
) -> Result<Option<(AppPassword, Option<AppPassword>)>, String> {
    let account = AccountKey::new(address).map_err(|e| e.to_string())?;
    // A stored value that no longer cleans up to anything is treated as missing.
    let clean = |text: Option<String>| text.and_then(|t| AppPassword::from_typed(&t).ok());
    let (first, second) = match mode {
        KeyMode::Keyring => {
            let current = SystemKeyring::app_password(&account);
            let legacy = SystemKeyring::legacy_app_password();
            let outcome =
                secrets::move_legacy_password(&legacy, &current).map_err(|e| e.to_string())?;
            log::info!("saved password move: {}", outcome.name());
            secrets::passwords_after_move(&legacy, &current, outcome).map_err(|e| e.to_string())?
        }
        KeyMode::Passphrase => (
            store.app_password(&account).map_err(|e| e.to_string())?,
            None,
        ),
    };
    Ok(clean(first).map(|password| (password, clean(second))))
}

fn save_password(
    mode: KeyMode,
    store: &Store,
    address: &str,
    password: &AppPassword,
) -> Result<(), String> {
    let account = AccountKey::new(address).map_err(|e| e.to_string())?;
    match mode {
        KeyMode::Keyring => SystemKeyring::app_password(&account)
            .save(password.to_storage_string())
            .map_err(|e| e.to_string()),
        KeyMode::Passphrase => store
            .set_app_password(&account, password.to_storage_string())
            .map_err(|e| e.to_string()),
    }
}

/// A login with the old shared password just worked while the account's own
/// slot was wrong: copy it over, check it, and only then remove the old slot.
fn repair_password_slot(mode: KeyMode, address: &str) {
    if mode != KeyMode::Keyring {
        return;
    }
    let Ok(account) = AccountKey::new(address) else {
        return;
    };
    let legacy = SystemKeyring::legacy_app_password();
    let current = SystemKeyring::app_password(&account);
    match secrets::replace_with_legacy_password(&legacy, &current) {
        Ok(outcome) => log::info!("saved password repair: {}", outcome.name()),
        Err(error) => log::warn!("saved password repair failed: {error}"),
    }
}

/// `diagnose`: uses the saved login, never asks for a new one.
fn run_diagnose(dir: &Path, write: bool) -> Result<(), String> {
    if write && !std::io::stdin().is_terminal() {
        return Err("--write needs a terminal, so you can confirm it by typing.".into());
    }
    let (_store, _mode, saved) = open_account(dir)?;
    let Some(SavedLogin {
        address, password, ..
    }) = saved
    else {
        return Err("No saved login yet. Run tgm once and log in first.".into());
    };
    let runtime = new_runtime()?;
    runtime.block_on(async {
        println!("Logging in...");
        let mut session = connect_gmail(&address, &password)
            .await
            .map_err(|e| e.to_string())?;
        let result = diagnose_checks(&mut session, &address, write).await;
        logout(&mut session).await;
        result
    })
}

/// `diagnose --labels`: step 10-0. Read-only, counts only. Uses the saved
/// login.
fn run_diagnose_labels(dir: &Path) -> Result<(), String> {
    let (_store, _mode, saved) = open_account(dir)?;
    let Some(SavedLogin {
        address, password, ..
    }) = saved
    else {
        return Err("No saved login yet. Run tgm once and log in first.".into());
    };
    let runtime = new_runtime()?;
    runtime.block_on(async {
        println!("Logging in...");
        let mut session = connect_gmail(&address, &password)
            .await
            .map_err(|e| e.to_string())?;
        let result = diagnose_labels::run(&mut session).await;
        logout(&mut session).await;
        print!("{}", result.map_err(|e| e.to_string())?.render());
        Ok(())
    })
}

/// `diagnose --changes`: step 8-0. Read-only. Needs a terminal so you can
/// press Enter when your phone is ready. Uses the saved login.
fn run_diagnose_changes(dir: &Path, seconds: Option<u64>) -> Result<(), String> {
    if !std::io::stdin().is_terminal() {
        return Err("--changes needs a terminal, so you can press Enter when ready.".into());
    }
    let (_store, _mode, saved) = open_account(dir)?;
    let Some(SavedLogin {
        address, password, ..
    }) = saved
    else {
        return Err("No saved login yet. Run tgm once and log in first.".into());
    };
    let window = seconds.map_or(
        diagnose_changes::DEFAULT_WINDOW,
        std::time::Duration::from_secs,
    );
    let runtime = new_runtime()?;
    runtime.block_on(async {
        println!("Logging in...");
        let session = connect_gmail(&address, &password)
            .await
            .map_err(|e| e.to_string())?;
        let (session, result) =
            diagnose_changes::run(session, window, &mut |line| println!("{line}"), &mut || {
                println!(
                    "Suggested changes on the phone: mark one mail read or unread, star one, \
                     add or remove a label, archive one, move one to Trash, send a new mail \
                     to this account."
                );
                matches!(setup::read_line("Press Enter when ready (or type n to cancel): "),
                    Ok(Some(answer)) if !answer.eq_ignore_ascii_case("n"))
            })
            .await;
        if let Some(mut session) = session {
            logout(&mut session).await;
        }
        match result {
            Ok(report) => {
                print!("{}", report.render());
                Ok(())
            }
            Err(diagnose::DiagnoseError::NotConfirmed) => {
                Err("Cancelled. Nothing was changed.".to_string())
            }
            Err(error) => Err(error.to_string()),
        }
    })
}

/// `background start`: asks for the passphrase if there is no keyring, then
/// starts the hidden copy. All the checks and the start are in
/// `background.rs`.
fn run_background_start(dir: &Path) -> Result<(), String> {
    let settings = background::Settings::from_environment(dir)?;
    let has_terminal = std::io::stdin().is_terminal() && std::io::stdout().is_terminal();
    let mut ask = || setup::read_hidden("Passphrase: ").map_err(|e| e.to_string());
    let mut input = background::StartInput {
        has_terminal,
        read_passphrase: &mut ask,
    };
    println!("{}", background::start(&settings, &mut input)?);
    Ok(())
}

/// Seconds between timed catch-up passes when `watch` is given no number.
/// IDLE wakes a pass sooner when Gmail pushes a change.
const WATCH_INTERVAL_SECS: u64 = 30;

/// `watch [SECONDS]`: steps 8a and 8b. Keeps the saved mail up to date: one
/// connection waits in IDLE and Gmail's pushes start a catch-up pass at once;
/// a timed pass runs every SECONDS anyway. A lost connection, a stalled one or
/// a laptop that slept is replaced, and the first pass on the new connection
/// starts with the full ID check. Holds the writer lock. Uses the saved login.
/// Prints counts only. Ctrl-C stops it (logout when not in the middle of IDLE
/// or a pass). Nothing half-stored is kept either way, and the change number is
/// only saved after a pass stored all its new mail.
fn run_watch(dir: &Path, seconds: Option<u64>) -> Result<(), String> {
    let limits = Limits::from_environment()?;
    if limits.is_test() {
        println!("{}", limits.notice());
        log::info!("{}", limits.notice());
    }
    let (store, _mode, saved) = open_account(dir)?;
    // One writer at a time: not while a download or an import runs.
    let _writer = WriterLock::acquire(dir, Who::Watch).map_err(|e| e.to_string())?;
    let Some(SavedLogin {
        address, password, ..
    }) = saved
    else {
        return Err("No saved login yet. Run tgm once and log in first.".into());
    };
    let account_id = store.ensure_account(&address).map_err(|e| e.to_string())?;
    let runtime = new_runtime()?;
    let counter = ByteCounter::new();
    println!("Logging in...");
    let session = runtime
        .block_on(connect_gmail_counted(&address, &password, &counter))
        .map_err(|e| e.to_string())?;
    let interval = std::time::Duration::from_secs(seconds.unwrap_or(WATCH_INTERVAL_SECS));
    let config = sync::IdleConfig::with_timer(interval);
    let mut pacing = Pacing::new(
        Budget::new(&store, account_id, limits, Arc::new(SystemClock)),
        counter.clone(),
        |wait: &Wait| println!("{}", wait_message(wait)),
        || -> Reconnect<'_, GmailStream> {
            Box::pin(async {
                connect_gmail_counted(&address, &password, &counter)
                    .await
                    .ok()
            })
        },
    );
    let used_before = pacing.budget.used().unwrap_or(0);
    println!(
        "Watching All Mail: Gmail's pushes start a check at once, and a check runs every {} \
         seconds anyway. Press Ctrl-C to stop.",
        interval.as_secs()
    );
    let mut holder = Some(session);
    let mut said_idle = false;
    // `None`: stopped by Ctrl-C.
    let result = runtime.block_on(async {
        tokio::select! {
            outcome = sync::watch(
                &mut holder,
                &store,
                account_id,
                &mut pacing,
                &config,
                || connect_gmail_counted(&address, &password, &counter),
                |event| {
                    if let Some(line) = describe_event(&event, &mut said_idle) {
                        println!("{line}");
                    }
                },
            ) => Some(outcome),
            _ = tokio::signal::ctrl_c() => None,
        }
    });
    // Bytes counted into today's budget by this run (the last pass may be
    // missing if Ctrl-C cut it short).
    let used = pacing
        .budget
        .used()
        .unwrap_or(0)
        .saturating_sub(used_before);
    println!("Counted from Gmail during this run: {} KB.", used / 1024);
    if let Some(mut session) = holder {
        runtime.block_on(logout(&mut session));
    }
    log::info!("watch: ended");
    match result {
        None => {
            println!("Stopped.");
            Ok(())
        }
        Some(Ok(())) => Ok(()),
        Some(Err(error)) => Err(format!(
            "{error} Watching stopped. Start it again to continue."
        )),
    }
}

/// What `watch` shows for one event, if anything. Quiet timed passes show
/// nothing. Counts only.
fn describe_event(event: &sync::WatchEvent, said_idle: &mut bool) -> Option<String> {
    use sync::WatchEvent as E;
    match event {
        E::Idling => {
            if *said_idle {
                return None;
            }
            *said_idle = true;
            Some("Waiting for changes from Gmail (IDLE)...".to_string())
        }
        E::Pass { why, summary } => {
            let nothing = summary.saved == 0
                && summary.updated == 0
                && summary.marked_removed == 0
                && summary.revived == 0
                && summary.skipped == 0
                && summary.not_returned == 0
                && summary.full_check.is_none();
            if nothing {
                return None;
            }
            Some(format!("{} [{}]", describe_pass(summary), why_word(*why)))
        }
        E::ConnectionLost => {
            *said_idle = false;
            Some("Connection to Gmail lost. Reconnecting...".to_string())
        }
        E::Retrying { after } => Some(format!(
            "Could not connect. Trying again in {} seconds.",
            after.as_secs()
        )),
        E::Reconnected => {
            *said_idle = false;
            Some("Reconnected. Checking everything that may have changed...".to_string())
        }
    }
}

/// What woke a pass, for the line.
fn why_word(why: sync::Why) -> &'static str {
    match why {
        sync::Why::Start => "start",
        sync::Why::Reconnect => "after reconnect",
        sync::Why::Push => "pushed by Gmail",
        sync::Why::Expunge => "pushed by Gmail: mail left",
        sync::Why::Timer => "timed check",
    }
}

/// One line for one pass. Counts only.
fn describe_pass(pass: &sync::PassSummary) -> String {
    let n = sync::format_count;
    let mut line = format!(
        "Checked: {} new, {} changed, {} removed from All Mail, {} back",
        n(pass.saved),
        n(pass.updated),
        n(pass.marked_removed),
        n(pass.revived)
    );
    if pass.skipped > 0 {
        line.push_str(&format!(", {} skipped", n(pass.skipped)));
    }
    if pass.not_returned > 0 {
        line.push_str(&format!(
            ", {} not returned by Gmail (asked again next time)",
            n(pass.not_returned)
        ));
    }
    match pass.full_check {
        None => {}
        Some(reason) => {
            let why = match reason {
                sync::FullReason::NoBaseline => "first pass",
                sync::FullReason::Start => "start",
                sync::FullReason::CountsDiffer => "counts differ",
                sync::FullReason::SixHours => "every 6 hours",
                sync::FullReason::Reconnect => "after reconnect",
                sync::FullReason::Expunge => "mail left All Mail",
                sync::FullReason::LabelsChanged => "a label was renamed or deleted",
            };
            line.push_str(&format!(". Full check ({why})"));
            if pass.removals_skipped {
                line.push_str(" incomplete: nothing marked this time");
            }
        }
    }
    line
}

/// `import FILE [--apply]`: compares a Takeout mbox with the mail in Gmail.
/// Uses the saved login. Reads header lines only (`BODY.PEEK`) and prints
/// counts only. Without `--apply` it saves no mail. With `--apply` it then
/// saves the text of every mail that matched exactly.
fn run_import(dir: &Path, path: &Path, apply: bool) -> Result<(), String> {
    // Fail before logging in if the file cannot be used.
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => return Err("That path is not a file.".into()),
        Err(error) => return Err(format!("Cannot open that file: {}.", error.kind())),
    }
    let limits = Limits::from_environment()?;
    let (store, _mode, saved) = open_account(dir)?;
    // One writer at a time: not while a download runs.
    let lock = if apply {
        Some(WriterLock::acquire(dir, Who::Import).map_err(|e| e.to_string())?)
    } else {
        None
    };
    let Some(SavedLogin {
        address, password, ..
    }) = saved
    else {
        return Err("No saved login yet. Run tgm once and log in first.".into());
    };
    let account_id = store.ensure_account(&address).map_err(|e| e.to_string())?;
    // Reading the headers counts against the daily download limit.
    let budget = Budget::new(&store, account_id, limits, Arc::new(SystemClock));
    if let Status::Wait { until, .. } = budget.status().map_err(|e| e.to_string())? {
        let now = budget.clock().now();
        return Err(format!(
            "Not now: today's download limit is reached, or Gmail asked us to wait. Try again \
             at {} ({}).",
            format_clock(until, now),
            format_wait(until - now)
        ));
    }
    let (stored_msg_ids, stored_headers) = if apply {
        import::stored_sets(&store, account_id).map_err(|e| e.to_string())?
    } else {
        Default::default()
    };
    let runtime = new_runtime()?;
    let counter = ByteCounter::new();
    let side = runtime.block_on(async {
        println!("Logging in...");
        let mut session = connect_gmail_counted(&address, &password, &counter)
            .await
            .map_err(|e| e.to_string())?;
        println!("Reading mail headers from Gmail (header lines only, nothing is marked read)...");
        let result = import::imap_side::fetch_imap_side(&mut session, &stored_msg_ids).await;
        logout(&mut session).await;
        result.map_err(|e| e.to_string())
    });
    let bytes = counter.take();
    budget.record(bytes).map_err(|e| e.to_string())?;
    let side = side?;
    println!(
        "Read {} mails over IMAP (about {} KB downloaded{}). Reading the Takeout file...",
        sync::format_count(u32::try_from(side.mails.len()).unwrap_or(u32::MAX)),
        bytes / 1_000,
        if side.stored_skipped > 0 {
            format!(
                "; {} already stored, not asked for again",
                sync::format_count(u32::try_from(side.stored_skipped).unwrap_or(u32::MAX))
            )
        } else {
            String::new()
        }
    );
    let stamp = import::apply::FileStamp::of(path)
        .map_err(|e| format!("Could not read the Takeout file: {}.", e.kind()))?;
    let scan = import::scan_file(path, side.mails, side.unreadable, &stored_headers)
        .map_err(|e| format!("Could not read the Takeout file: {}.", e.kind()))?;
    let report = &scan.report;
    log::info!(
        "import: takeout {}, matched {}, would download {}, skipped {}, already stored {}, \
         thread ids same {} of {}",
        report.total,
        report.matched,
        report.would_download(),
        report.skipped(),
        report.already_stored,
        report.thread_same,
        report.thread_checked
    );
    print!("{}", report.render());
    match import::gate(report) {
        import::Gate::NoMessages => {
            return Err("No messages found. This does not look like a Takeout mbox file.".into());
        }
        import::Gate::ThreadCheckFailed | import::Gate::CannotTell => {
            return Err("Stopped: the thread ID check did not pass. Nothing was saved.".into());
        }
        import::Gate::NothingNew | import::Gate::Go => {}
    }
    let (Some(lock), true) = (lock.as_ref(), apply) else {
        return Ok(());
    };
    let on_terminal = std::io::stdout().is_terminal();
    let mut shown = false;
    let counts = import::apply::apply_matches(
        path,
        stamp,
        &scan,
        &store,
        account_id,
        lock,
        &mut |c: &import::apply::ApplyCounts| {
            let line = format!("Saved {} of {} matched mails", c.saved, c.total);
            if on_terminal {
                print!("\r{line}   ");
                let _ = std::io::Write::flush(&mut std::io::stdout());
                shown = true;
            } else {
                println!("{line}");
            }
        },
    )
    .map_err(|e| e.to_string());
    if on_terminal && shown {
        println!();
    }
    let counts = counts?;
    let report = &scan.report;
    log::info!(
        "import: saved {}, already there {}, left for imap {}",
        counts.saved,
        counts.already_there,
        counts.left_for_imap()
    );
    println!(
        "Saved {}. Already stored, left alone: {}. Will download normally over IMAP: {}. \
         Skipped (spam or trash, never saved): {}. Different labels not recognised: {}.",
        counts.saved,
        report.already_stored + counts.already_there,
        report.would_download() + counts.left_for_imap(),
        report.skipped(),
        report.unfamiliar_labels
    );
    if report.would_download() + counts.left_for_imap() > 0 {
        println!("Start the app to download the rest over IMAP.");
    }
    Ok(())
}

async fn diagnose_checks<S: Secure>(
    session: &mut async_imap::Session<S>,
    address: &str,
    write: bool,
) -> Result<(), String> {
    let report = diagnose::read_only(session)
        .await
        .map_err(|e| e.to_string())?;
    print!("{}", report.render());
    match diagnose::thread_counts(session, &report).await {
        Ok(threads) => print!("{}", threads.render()),
        Err(error) => println!("Thread IDs: not read. {error}"),
    }
    if !write {
        return Ok(());
    }
    // Refuse a big mailbox before asking the user to type anything.
    diagnose::check_size(&report).map_err(|e| e.to_string())?;
    println!(
        "\nThis removes the Inbox label from your newest inbox message and puts it back.\n\
         Only do this on a throwaway test account."
    );
    let typed = setup::read_line("Type the account address to continue: ")
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "Cancelled. Nothing was changed.".to_string())?;
    let written = diagnose::write_test(session, &report, address, &typed)
        .await
        .map_err(|e| e.to_string())?;
    print!("{}", written.render());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::FixedOffset;
    use terminal_gmail::sync::budget::{Clock, format_clock_in};
    use terminal_gmail::sync::{Summary, Wait};

    fn wait(reason: WaitReason, done: u32, total: u32, secs: i64) -> Wait {
        // 09:00 UTC on a day number that is a multiple of 20,000.
        let now = 86_400 * 20_000 + 9 * 3_600;
        Wait {
            reason,
            until: now + secs,
            now,
            done,
            total,
        }
    }

    fn message_in(zone_hours: i32, w: &Wait) -> String {
        let zone = FixedOffset::east_opt(zone_hours * 3_600).unwrap();
        wait_message_with(w, &format_clock_in(w.until, w.now, &zone))
    }

    #[test]
    fn wait_line_for_the_daily_limit_shows_local_time_and_whole_mailbox_counts() {
        let w = wait(WaitReason::DailyLimit, 1, 4, 61);
        assert_eq!(
            message_in(5, &w),
            "Paused: today's download limit is reached. 1 of 4 messages saved so far. \
             Continuing at 14:01 (in about 1 min). Press Ctrl-C to stop; the next start \
             continues."
        );
    }

    #[test]
    fn wait_line_example_uses_this_computers_zone() {
        // Prints with `-- --nocapture`. The time follows the TZ setting of
        // whoever runs it, so only the shape is checked.
        let now = SystemClock.now();
        let w = Wait {
            reason: WaitReason::DailyLimit,
            until: now + 3_600 + 1_200,
            now,
            done: 1,
            total: 4,
        };
        let text = wait_message(&w);
        println!("{text}");
        assert!(text.contains("Continuing at "), "{text}");
        assert!(text.contains("(in about 1 h 20 min)"), "{text}");
    }

    #[test]
    fn wait_line_after_a_restart_counts_what_was_saved_before() {
        // 3 messages were saved by an earlier run, this run has 1 more to get.
        let w = wait(WaitReason::DailyLimit, 3, 4, 30);
        let text = message_in(5, &w);
        assert!(text.contains("3 of 4 messages saved so far"), "{text}");
        assert!(text.contains("(in under a minute)"), "{text}");
    }

    #[test]
    fn wait_line_says_tomorrow_when_the_retry_is_on_the_next_local_day() {
        let w = wait(WaitReason::DailyLimit, 9_000, 30_000, 24 * 3_600);
        let text = message_in(5, &w);
        assert!(
            text.contains("Continuing at tomorrow 14:00 (in about 24 h)"),
            "{text}"
        );
        assert!(
            text.contains("9,000 of 30,000 messages saved so far"),
            "{text}"
        );
    }

    #[test]
    fn wait_line_for_a_refusal_says_what_probably_happened() {
        let w = wait(WaitReason::Throttled, 0, 1, 30);
        let text = message_in(0, &w);
        assert!(
            text.starts_with("Paused: Gmail refused the download"),
            "{text}"
        );
        assert!(text.contains("0 of 1 message saved so far"), "{text}");
        assert!(text.contains("09:00 UTC"), "UTC says so: {text}");
    }

    #[test]
    fn wait_lines_read_well_for_every_count_and_length() {
        for reason in [WaitReason::DailyLimit, WaitReason::Throttled] {
            for secs in [5, 60, 3_600, 90_000] {
                for (done, total) in [(0, 1), (1, 1), (1, 4), (0, 3)] {
                    let text = message_in(5, &wait(reason, done, total, secs));
                    // The noun agrees with the total: "of 1 message", "of 4 messages".
                    let noun = if total == 1 { "message" } else { "messages" };
                    assert!(
                        text.contains(&format!("of {total} {noun} saved so far")),
                        "{text}"
                    );
                    // The wait is one whole phrase in brackets, with no "about"
                    // in front of "under a minute".
                    let phrase = text
                        .split(" (in ")
                        .nth(1)
                        .unwrap()
                        .split(')')
                        .next()
                        .unwrap();
                    assert!(
                        phrase == "under a minute" || phrase.starts_with("about "),
                        "{text}"
                    );
                }
            }
        }
    }

    #[test]
    fn watch_pass_line_has_counts_only() {
        let quiet = sync::PassSummary::default();
        assert_eq!(
            describe_pass(&quiet),
            "Checked: 0 new, 0 changed, 0 removed from All Mail, 0 back"
        );
        let busy = sync::PassSummary {
            saved: 1_200,
            updated: 2,
            marked_removed: 1,
            full_check: Some(sync::FullReason::CountsDiffer),
            removals_skipped: true,
            ..sync::PassSummary::default()
        };
        assert_eq!(
            describe_pass(&busy),
            "Checked: 1,200 new, 2 changed, 1 removed from All Mail, 0 back. \
             Full check (counts differ) incomplete: nothing marked this time"
        );
    }

    #[test]
    fn summary_lines_use_the_singular_for_one_message() {
        let up_to_date = Summary {
            listed: 1,
            already_stored: 1,
            ..Summary::default()
        };
        assert_eq!(describe(&up_to_date), "Up to date. 1 message is saved.");
        let many = Summary {
            listed: 3,
            already_stored: 3,
            ..Summary::default()
        };
        assert_eq!(describe(&many), "Up to date. 3 messages are saved.");
        let missing = Summary {
            listed: 2,
            saved: 1,
            not_returned: 1,
            ..Summary::default()
        };
        let text = describe(&missing);
        assert!(
            text.contains("Gmail did not return 1 message. It is tried again"),
            "{text}"
        );
        let two = Summary {
            not_returned: 2,
            ..missing
        };
        assert!(describe(&two).contains("did not return 2 messages. They are tried again"));
        let done = Summary {
            listed: 5,
            saved: 4,
            already_stored: 1,
            ..Summary::default()
        };
        assert_eq!(
            describe(&done),
            "Done: 4 saved (1 already saved before). Complete."
        );
    }
}
