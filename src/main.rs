use std::io::IsTerminal;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use terminal_gmail::diagnose;
use terminal_gmail::imap::connect::{Secure, connect_gmail, logout};
use terminal_gmail::secrets::{self, AppPassword, DbKey, KeyStore, SecretsError, SystemKeyring};
use terminal_gmail::store::Store;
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

/// The opened database, how its key is kept, and the saved login if any.
type Account = (Store, KeyMode, Option<(String, AppPassword)>);

fn open_account(dir: &Path) -> Result<Account, String> {
    let db_path = dir.join("mail.db");
    let (key, mode) = open_key(!db_path.exists())?;
    let store = Store::open(&db_path, &key).map_err(|e| e.to_string())?;
    let saved = match (
        store.first_account_email().map_err(|e| e.to_string())?,
        load_password(mode, &store)?,
    ) {
        (Some(address), Some(password)) => Some((address, password)),
        _ => None,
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
        let (address, password, from_setup) = match next.take() {
            Some((address, password)) => (address, password, false),
            None => match setup::ask_credentials().map_err(|e| e.to_string())? {
                Some((address, password)) => (address, password, true),
                None => return Err("Setup cancelled. Nothing was saved.".into()),
            },
        };
        println!("Logging in...");
        loop {
            match runtime.block_on(connect_gmail(&address, &password)) {
                Ok(mut session) => {
                    runtime.block_on(logout(&mut session));
                    if from_setup {
                        store.ensure_account(&address).map_err(|e| e.to_string())?;
                        save_password(mode, &store, &password)?;
                        println!("Logged in. Your app password is saved.");
                    } else {
                        println!("Logged in.");
                    }
                    println!("There is nothing more to show yet.");
                    return Ok(());
                }
                Err(error) => {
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

/// The database key from the keyring, or from a passphrase when there is no
/// keyring. A locked keyring is an error, never a reason to switch.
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

fn load_password(mode: KeyMode, store: &Store) -> Result<Option<AppPassword>, String> {
    let stored = match mode {
        KeyMode::Keyring => SystemKeyring::app_password()
            .load()
            .map_err(|e| e.to_string())?,
        KeyMode::Passphrase => store.app_password().map_err(|e| e.to_string())?,
    };
    // A stored value that no longer cleans up to anything is treated as missing.
    Ok(stored.and_then(|text| AppPassword::from_typed(&text).ok()))
}

fn save_password(mode: KeyMode, store: &Store, password: &AppPassword) -> Result<(), String> {
    match mode {
        KeyMode::Keyring => SystemKeyring::app_password()
            .save(password.to_storage_string())
            .map_err(|e| e.to_string()),
        KeyMode::Passphrase => store
            .set_app_password(password.to_storage_string())
            .map_err(|e| e.to_string()),
    }
}

/// `diagnose`: uses the saved login, never asks for a new one.
fn run_diagnose(dir: &Path, write: bool) -> Result<(), String> {
    if write && !std::io::stdin().is_terminal() {
        return Err("--write needs a terminal, so you can confirm it by typing.".into());
    }
    let (_store, _mode, saved) = open_account(dir)?;
    let Some((address, password)) = saved else {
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
