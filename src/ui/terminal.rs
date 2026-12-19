//! Owning the terminal: raw mode, the alternate screen and the mouse, all
//! given back when the program ends, by quitting, by an error, by a panic or
//! by a signal.
//!
//! A panic message can contain mail (slicing a string in the wrong place
//! prints the whole string), so the panic hook logs only the file and line
//! and never the message.

use std::io::{self, Stdout, Write};

use crossterm::cursor::{Hide, Show};
use crossterm::event::{DisableMouseCapture, EnableMouseCapture};
use crossterm::execute;
use crossterm::terminal::{
    EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode,
};
use ratatui::Frame;
use ratatui::Terminal;
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Size;

/// Writes what gives the terminal back (also used by the tests with a plain
/// buffer). Every step is tried even if an earlier one fails (on Windows the
/// mouse step talks to the console and can fail); the first error is returned.
pub fn leave_sequences<W: Write>(out: &mut W) -> io::Result<()> {
    let show = execute!(out, Show);
    let mouse = execute!(out, DisableMouseCapture);
    let screen = execute!(out, LeaveAlternateScreen);
    show.and(mouse).and(screen)
}

/// Gives the terminal back as well as it can; every step is tried even if
/// an earlier one fails.
pub fn restore() {
    let _ = disable_raw_mode();
    let mut out = io::stdout();
    let _ = leave_sequences(&mut out);
    let _ = out.flush();
}

/// The full-screen terminal. Dropping it gives the terminal back.
pub struct Screen {
    terminal: Terminal<CrosstermBackend<Stdout>>,
}

impl Screen {
    pub fn enter() -> io::Result<Self> {
        install_panic_hook();
        enable_raw_mode()?;
        let mut out = io::stdout();
        if let Err(error) = execute!(out, EnterAlternateScreen, EnableMouseCapture, Hide) {
            restore();
            return Err(error);
        }
        match Terminal::new(CrosstermBackend::new(out)) {
            Ok(terminal) => Ok(Self { terminal }),
            Err(error) => {
                restore();
                Err(error)
            }
        }
    }

    pub fn size(&self) -> io::Result<Size> {
        self.terminal.size()
    }

    pub fn draw(&mut self, f: impl FnOnce(&mut Frame<'_>)) -> io::Result<()> {
        self.terminal.draw(f).map(|_| ())
    }
}

impl Drop for Screen {
    fn drop(&mut self) {
        restore();
    }
}

/// Threads that are not the screen's: a panic there must not wreck the
/// screen, which the program tells about by the thread ending.
fn is_background_thread(name: Option<&str>) -> bool {
    matches!(
        name,
        Some("sync" | "input" | "forward" | "signals" | "render" | "attachments")
    )
}

pub fn install_panic_hook() {
    std::panic::set_hook(Box::new(|info| {
        let place = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_else(|| "unknown place".into());
        let thread = std::thread::current();
        // The message is left out on purpose: it may hold mail text.
        log::error!("panic at {place} in thread {:?}", thread.name());
        if !is_background_thread(thread.name()) {
            restore();
            // Not `eprintln!`: it panics if the terminal is gone.
            let _ = writeln!(
                io::stderr(),
                "tmail crashed at {place}. The log file has the place; it holds no mail text."
            );
        }
    }));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_screen_leave_sequences_give_everything_back() {
        let mut out = Vec::new();
        let result = leave_sequences(&mut out);
        // On Windows crossterm talks to the console for some of these instead
        // of writing codes, and a test run has none: the codes are only
        // checked elsewhere (see docs/manual-checks.md, M16-2).
        #[cfg(not(windows))]
        {
            result.unwrap();
            let text = String::from_utf8(out).unwrap();
            assert!(text.contains("\x1b[?25h"), "cursor shown: {text:?}");
            assert!(
                text.contains("\x1b[?1049l"),
                "alternate screen left: {text:?}"
            );
            assert!(text.contains("\x1b[?1000l"), "mouse capture off: {text:?}");
        }
        #[cfg(windows)]
        let _ = (result, out);
    }

    #[test]
    fn ui_screen_background_threads_are_named_so_their_panics_leave_the_screen_alone() {
        assert!(is_background_thread(Some("sync")));
        assert!(!is_background_thread(Some("main")));
        assert!(!is_background_thread(None));
    }

    /// The child half of the panic test: only does anything when the parent
    /// started it (see `ui_screen_a_panic_restores_the_terminal_and_logs_no_mail`).
    #[test]
    fn ui_screen_panic_child() {
        let Some(dir) = std::env::var_os("TG_PANIC_TEST_DIR") else {
            return;
        };
        crate::logging::init(std::path::Path::new(&dir)).unwrap();
        install_panic_hook();
        let secret = "Zebra-Quartz-9913 secret subject";
        let text = secret.to_string();
        // A bad slice: the message of this panic contains the whole text.
        let at = text.len() + 5;
        let _ = &text[..at];
    }

    #[test]
    fn ui_screen_a_panic_restores_the_terminal_and_logs_no_mail() {
        let dir = std::env::temp_dir().join(format!("tg-panic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "ui::terminal::tests::ui_screen_panic_child",
                "--nocapture",
                "--test-threads=1",
            ])
            .env("TG_PANIC_TEST_DIR", &dir)
            .output()
            .unwrap();
        let shown = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        // The terminal was given back (on Windows crossterm uses the console
        // for this, not codes, so there is nothing to find in a test run).
        #[cfg(not(windows))]
        assert!(shown.contains("\x1b[?1049l"), "no restore: {shown:?}");
        // The place is told; the text is not, anywhere.
        assert!(shown.contains("terminal.rs"), "{shown:?}");
        assert!(
            !shown.contains("Zebra-Quartz-9913"),
            "mail text on the screen: {shown:?}"
        );
        let mut log = String::new();
        for entry in std::fs::read_dir(&dir).unwrap().flatten() {
            if entry.path().is_file() {
                log.push_str(&std::fs::read_to_string(entry.path()).unwrap_or_default());
            }
        }
        assert!(
            log.contains("panic at"),
            "the log has no panic line: {log:?}"
        );
        assert!(
            !log.contains("Zebra-Quartz-9913"),
            "mail text in the log: {log:?}"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
