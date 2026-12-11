use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use terminal_gmail::diagnose;
use terminal_gmail::imap::ImapError;
use terminal_gmail::imap::connect::{Secure, connect_gmail, logout};
use terminal_gmail::secrets::{
    self, AccountKey, AppPassword, DbKey, KeyStore, SecretsError, SystemKeyring,
};
use terminal_gmail::store::Store;
use terminal_gmail::sync::{self, Progress, SyncError};
use terminal_gmail::{logging, ui::setup};

/// Where the app keeps its files. The variable is for manual tests, so they
/// can use a throwaway folder.
const DATA_DIR_VARIABLE: &str = "TERMINAL_GMAIL_DATA_DIR";

const HELP: &str = "\
terminal-gmail - Gmail in your terminal

Usage: terminal-gmail [OPTION]
       terminal-gmail diagnose [--write]

Commands:
  diagnose           Check what Gmail supports. Prints no mail content.
  diagnose --write   Also test label removal. Use a throwaway account only.

Options:
  -V, --version  Print the version
  -h, --help     Print this help";

fn main() -> ExitCode {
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
        ["-V" | "--version"] => {
            println!("terminal-gmail {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        ["-h" | "--help"] => {
            println!("{HELP}");
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("Unknown option.\n\n{HELP}");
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

#[derive(Clone, Copy)]
enum Command {
    App,
    Diagnose { write: bool },
}

fn run(command: Command) -> ExitCode {
    let Some(dir) = data_dir() else {
        eprintln!("No home folder found.");
        return ExitCode::FAILURE;
    };
    // A broken log must not stop the app from starting.
    if let Err(error) = logging::init(&dir) {
        eprintln!("Warning: no log file: {error}");
    }
    log::info!("started, version {}", env!("CARGO_PKG_VERSION"));
    let result = match command {
        Command::App => start(&dir),
        Command::Diagnose { write } => run_diagnose(&dir, write),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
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
    let db_path = dir.join("mail.db");
    let (key, mode) = open_key(!db_path.exists())?;
    let store = Store::open(&db_path, &key).map_err(|e| e.to_string())?;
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
    Ok((store, mode, saved))
}

fn new_runtime() -> Result<tokio::runtime::Runtime, String> {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|e| format!("Could not start: {e}"))
}

fn start(dir: &Path) -> Result<(), String> {
    let (store, mode, saved) = open_account(dir)?;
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
            match runtime.block_on(connect_gmail(&address, &password)) {
                Ok(mut session) => {
                    let account_id = store.ensure_account(&address).map_err(|e| e.to_string())?;
                    if from_setup {
                        save_password(mode, &store, &address, &password)?;
                        println!("Logged in. Your app password is saved.");
                    } else {
                        println!("Logged in.");
                        if used_fallback {
                            repair_password_slot(mode, &address);
                        }
                    }
                    return download_after_login(&runtime, &store, account_id, &mut session);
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

/// The first download, started right after a successful login. It prints
/// counts only. Ctrl-C stops it: the batch in flight is thrown away and
/// everything saved before it stays, so the next start continues.
fn download_after_login<S: Secure>(
    runtime: &tokio::runtime::Runtime,
    store: &Store,
    account_id: i64,
    session: &mut async_imap::Session<S>,
) -> Result<(), String> {
    println!(
        "Downloading your mail, newest first. Press Ctrl-C to stop; the next start continues."
    );
    let on_terminal = std::io::stdout().is_terminal();
    let mut showed_progress = false;
    let mut progress = |p: Progress| {
        showed_progress = true;
        let line = format!(
            "Saved {} of {} ({} skipped)",
            sync::format_count(p.done),
            sync::format_count(p.total),
            sync::format_count(p.skipped)
        );
        if on_terminal {
            print!("\r{line}   ");
            let _ = std::io::Write::flush(&mut std::io::stdout());
        } else {
            println!("{line}");
        }
    };
    let result = runtime.block_on(async {
        tokio::select! {
            outcome = sync::initial_sync(session, store, account_id, &mut progress) => Some(outcome),
            _ = tokio::signal::ctrl_c() => None,
        }
    });
    if on_terminal && showed_progress {
        println!();
    }
    match result {
        None => {
            // The session is dropped, not logged out: it was cut in the middle
            // of a command.
            let saved = store.account_message_count(account_id).unwrap_or(0);
            log::info!("sync: stopped by the user, {saved} messages stored");
            println!(
                "Stopped. {} messages are saved. Start the app again to continue.",
                sync::format_count(saved)
            );
            Ok(())
        }
        Some(Ok(summary)) => {
            runtime.block_on(logout(session));
            println!("{}", describe(&summary));
            Ok(())
        }
        Some(Err(error @ SyncError::TooManyMessages { .. })) => {
            runtime.block_on(logout(session));
            println!("{error}");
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
            "Up to date. {} messages are saved.",
            n(summary.already_stored)
        );
    }
    let mut text = format!("Done: {} saved", n(summary.saved));
    if summary.already_stored > 0 {
        text.push_str(&format!(
            " ({} were already saved)",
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
        text.push_str(&format!(
            " Not complete: Gmail did not return {} messages. They are tried again at the next start.",
            n(summary.not_returned)
        ));
    }
    text
}

fn open_key(first_run: bool) -> Result<(DbKey, KeyMode), String> {
    match secrets::key_from_keyring(&SystemKeyring::database_key()) {
        Ok(key) => Ok((key, KeyMode::Keyring)),
        Err(SecretsError::KeyringUnavailable) => {
            println!("No system keyring was found, so a passphrase will protect your mail.");
            let passphrase = ask_passphrase(first_run)?;
            let key = secrets::key_from_passphrase(&passphrase).map_err(|e| e.to_string())?;
            Ok((key, KeyMode::Passphrase))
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
        return Err("No saved login yet. Run terminal-gmail once and log in first.".into());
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
