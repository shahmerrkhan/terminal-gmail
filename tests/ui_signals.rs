#![cfg(unix)]

//! Bug 3 (step 9): a suspended or closed program must not keep the writer
//! lock. Each test starts this test binary again as a child that holds the
//! lock and catches signals the way the screen does, then sends it a signal.
//! A real window close stays a manual check.

use std::io::{BufRead, BufReader};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

#[cfg(target_os = "linux")]
use terminal_gmail::lock::LockError;
use terminal_gmail::lock::{Who, WriterLock};
use terminal_gmail::sync::runner::Control;
use terminal_gmail::ui;

const CHILD_DIR: &str = "TG_SIGNAL_TEST_DIR";

/// Only does something when a test below started it.
#[test]
fn ui_signals_child() {
    let Some(dir) = std::env::var_os(CHILD_DIR) else {
        return;
    };
    let _lock = WriterLock::acquire(Path::new(&dir), Who::Sync).unwrap();
    let (tx, rx) = ui::channel();
    ui::spawn_signals(Control::new(), tx).unwrap();
    // Ignored, so it must change nothing.
    // SAFETY: raises a signal in this process.
    unsafe { libc::raise(libc::SIGTTOU) };
    println!("\nready");
    while !matches!(rx.recv().unwrap(), ui::Msg::Quit) {}
}

/// The child, killed when the test ends however it ends.
struct Holding {
    child: Child,
    dir: PathBuf,
}

impl Drop for Holding {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Holding {
    fn start(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!("tg-signal-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "ui_signals_child", "--nocapture"])
            .env(CHILD_DIR, &dir)
            // Not a terminal, so the hang-up watch has nothing to see.
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = BufReader::new(child.stdout.take().unwrap());
        let mut lines = out.lines();
        assert!(
            lines.any(|l| l.unwrap() == "ready"),
            "the child did not get ready"
        );
        // Keep the pipe open, so the child's last lines do not fail.
        std::thread::spawn(move || lines.for_each(drop));
        Self { child, dir }
    }

    fn signal(&self, signal: i32) {
        // SAFETY: the process is our own child.
        let sent = unsafe { libc::kill(self.child.id() as i32, signal) };
        assert_eq!(sent, 0);
    }

    fn wait(&mut self) -> Option<ExitStatus> {
        let end = Instant::now() + Duration::from_secs(10);
        while Instant::now() < end {
            if let Some(status) = self.child.try_wait().unwrap() {
                return Some(status);
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        None
    }
}

#[test]
fn ui_signals_suspend_and_close_end_the_program_and_free_the_lock() {
    for (name, signal) in [
        ("tstp", libc::SIGTSTP),
        ("ttin", libc::SIGTTIN),
        ("hup", libc::SIGHUP),
        ("term", libc::SIGTERM),
    ] {
        let mut held = Holding::start(name);
        assert!(WriterLock::acquire(&held.dir, Who::Watch).is_err());
        held.signal(signal);
        let status = held.wait().unwrap_or_else(|| panic!("{name}: still there"));
        assert!(status.success(), "{name}: {status}");
        WriterLock::acquire(&held.dir, Who::Watch).unwrap();
    }
}

/// SIGSTOP cannot be caught: the message has to say what is going on.
/// Linux only: other systems cannot read the state of another process, so
/// they show the plain "busy" message (see docs/manual-checks.md).
#[cfg(target_os = "linux")]
#[test]
fn ui_signals_a_stopped_holder_is_named_as_suspended() {
    let held = Holding::start("stop");
    held.signal(libc::SIGSTOP);
    let pid = held.child.id();
    let end = Instant::now() + Duration::from_secs(10);
    loop {
        let refused = WriterLock::acquire(&held.dir, Who::Watch).unwrap_err();
        let LockError::Busy { holder, .. } = refused else {
            panic!("{refused:?}");
        };
        if holder.is_some_and(|h| h.suspended) {
            let text = refused.to_string();
            assert!(
                text.contains(&format!("kill {pid}; kill -CONT {pid}")),
                "{text}"
            );
            break;
        }
        assert!(Instant::now() < end, "never seen as suspended");
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A fake terminal: its two ends (the window's end, the program's end).
fn terminal() -> (OwnedFd, OwnedFd) {
    let (mut main, mut side) = (0, 0);
    // SAFETY: two valid places for the two descriptors; no name, no settings.
    let opened = unsafe {
        libc::openpty(
            &mut main,
            &mut side,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
        )
    };
    assert_eq!(opened, 0, "no terminal");
    // A child started by another test must not inherit these, or closing the
    // window would not reach the other end until that child is gone.
    for fd in [main, side] {
        // SAFETY: setting a flag on a descriptor that was just opened.
        assert_eq!(
            unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) },
            0
        );
    }
    // SAFETY: both descriptors were just opened and are owned here.
    unsafe { (OwnedFd::from_raw_fd(main), OwnedFd::from_raw_fd(side)) }
}

/// A window that went away without any signal is still noticed.
#[test]
fn ui_signals_a_hung_up_terminal_is_noticed() {
    let (main, side) = terminal();
    assert!(!ui::terminal_hung_up(side.as_raw_fd()));
    drop(main);
    // Wait for the hang-up to be reported rather than looking once.
    let end = Instant::now() + Duration::from_secs(5);
    while !ui::terminal_hung_up(side.as_raw_fd()) {
        assert!(Instant::now() < end, "the hang-up was never reported");
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Printing the final error to a terminal that is gone must not crash.
#[test]
fn ui_signals_an_error_with_nowhere_to_print_it_does_not_panic() {
    let dir = std::env::temp_dir().join(format!("tg-signal-print-{}", std::process::id()));
    // A folder that cannot be made: the start fails with an error to print.
    std::fs::create_dir_all(&dir).unwrap();
    let in_the_way = dir.join("file");
    std::fs::write(&in_the_way, b"").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_tmail"))
        .args(["import-check", "/no/such/file"])
        .env("TERMINAL_GMAIL_DATA_DIR", in_the_way.join("data"))
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Closed before the program writes to it.
    drop(child.stderr.take());
    let status = child.wait().unwrap();
    let _ = std::fs::remove_dir_all(&dir);
    assert_eq!(status.code(), Some(1), "101 would be a panic");
}
