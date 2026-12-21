//! One full window at a time. The real `tgm` program, an empty temporary data
//! folder (the default temp folder, so file modes are real), no mailbox, no
//! keyring, no network. The lock is held by the test itself through the same
//! code the program uses.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};

use terminal_gmail::background;
use terminal_gmail::window_lock::{BUSY_MESSAGE, WindowLock, WindowLockError};

fn temp_dir(name: &str) -> PathBuf {
    static COUNT: AtomicUsize = AtomicUsize::new(0);
    let dir = std::env::temp_dir().join(format!(
        "tgm-window-{name}-{}-{}",
        std::process::id(),
        COUNT.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn tgm(dir: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_tgm"))
        .args(args)
        .env("TERMINAL_GMAIL_DATA_DIR", dir)
        .env(background::TEST_KEYRING_VARIABLE, "none")
        .stdin(Stdio::null())
        .output()
        .unwrap()
}

fn names(dir: &Path) -> Vec<String> {
    let mut found: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    found.sort();
    found
}

#[test]
fn a_second_window_says_so_and_writes_nothing() {
    let dir = temp_dir("busy");
    let _first = WindowLock::acquire(&dir).unwrap();
    let before = names(&dir);
    let out = tgm(&dir, &[]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(
        String::from_utf8_lossy(&out.stderr).trim(),
        BUSY_MESSAGE,
        "one plain line"
    );
    assert!(out.stdout.is_empty());
    assert!(!dir.join("mail.db").exists());
    // Nothing else was made either: no log, no writer lock.
    assert_eq!(names(&dir), before);
    drop(_first);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn a_new_window_starts_once_the_first_has_gone() {
    let dir = temp_dir("free");
    let first = WindowLock::acquire(&dir).unwrap();
    assert!(matches!(
        WindowLock::acquire(&dir),
        Err(WindowLockError::Busy)
    ));
    drop(first);
    let out = tgm(&dir, &[]);
    let said = String::from_utf8_lossy(&out.stdout);
    let errors = String::from_utf8_lossy(&out.stderr);
    // Past the lock: the normal first step of a new install. With a system
    // keyring that is the welcome screen; with none (CI) it is the passphrase
    // question, which cannot be answered with no terminal.
    assert!(
        said.contains("Welcome to Terminal Gmail.")
            || said
                .contains("No system keyring was found, so a passphrase will protect your mail."),
        "{said}"
    );
    assert!(!errors.contains(BUSY_MESSAGE), "{errors}");
    // The window's own lock was freed again when it ended.
    assert!(WindowLock::acquire(&dir).is_ok());
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn the_other_commands_do_not_look_at_the_lock() {
    let dir = temp_dir("others");
    let _window = WindowLock::acquire(&dir).unwrap();
    let status = tgm(&dir, &["background", "status"]);
    assert!(status.status.success());
    assert!(
        String::from_utf8_lossy(&status.stdout).starts_with("No background download is running.")
    );
    let bench = tgm(&dir, &["bench"]);
    assert!(!String::from_utf8_lossy(&bench.stderr).contains(BUSY_MESSAGE));
    for args in [&["--version"][..], &["--help"][..]] {
        let out = tgm(&dir, args);
        assert!(out.status.success(), "{args:?}");
        assert!(!String::from_utf8_lossy(&out.stderr).contains(BUSY_MESSAGE));
    }
    drop(_window);
    let _ = fs::remove_dir_all(&dir);
}
