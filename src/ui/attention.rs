//! "The background download needs attention": a one-line banner above the
//! list, and a small box with the fix.
//!
//! It only reads the small status file and looks at the lock. The lock is
//! the truth: a status file that says "downloading" while nobody holds the
//! lock is an old file, and is reported as "not running", never as a working
//! download. Counts and words only; never the app password.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Widget, Wrap};

use crate::background::{ErrorWord, State, StatusFile};
use crate::lock::Probe;
use crate::ui::onboarding::{MIN_HEIGHT, MIN_WIDTH, PRODUCT};

/// What went wrong with the background download.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    LoginRefused,
    DiskFull,
    /// It ended, or the file is old, with nobody holding the lock.
    NotRunning,
    /// The passphrase did not reach it.
    NeedsPassphrase,
    /// It stopped because of another error (details are in the log).
    Stopped,
}

impl Kind {
    /// The one line above the list.
    pub fn banner(self) -> &'static str {
        match self {
            Self::LoginRefused => {
                "Gmail refused the saved login. The background download stopped. Press A."
            }
            Self::DiskFull => "Your disk is full. The background download stopped. Press A.",
            Self::NotRunning => "The background download is not running. Press A.",
            Self::NeedsPassphrase => "The background download needs your passphrase. Press A.",
            Self::Stopped => "The background download stopped because of an error. Press A.",
        }
    }

    fn explain(self) -> &'static str {
        match self {
            Self::LoginRefused => {
                "Gmail refused the saved app password, maybe because it was removed on the Google page. Type a new one (it is tested first), and the download starts again where it stopped."
            }
            Self::DiskFull => {
                "There is no room left to save mail. Free some disk space first, then start it again: it continues where it stopped."
            }
            Self::NotRunning => {
                "It ended, or its computer was shut down. Start it again: it continues where it stopped and downloads nothing twice."
            }
            Self::NeedsPassphrase => {
                "It could not open your saved mail because the passphrase did not reach it. Start it again from here."
            }
            Self::Stopped => {
                "Details are in the log file. Start it again: it continues where it stopped."
            }
        }
    }

    /// `p`: type a new app password.
    pub fn offers_new_password(self) -> bool {
        self == Self::LoginRefused
    }

    /// `r`: start it again (not offered while the cause is still there).
    pub fn offers_restart(self) -> bool {
        self != Self::LoginRefused
    }
}

/// Does the status file and the lock call for attention?
pub fn assess(file: Option<&StatusFile>, lock: &Probe) -> Option<Kind> {
    // Someone holds the lock: this window syncing, or the hidden copy
    // running. Nothing is wrong that this page could fix.
    if !matches!(lock, Probe::Free) {
        return None;
    }
    let file = file?;
    match file.state {
        State::Finished | State::Stopped => None,
        // The hidden copy was sending mail (step 19). The window sends what is
        // left itself and the Outbox screen shows it: not a download problem.
        State::Sending => None,
        // Only kept for notifications: nothing waits for it to run.
        State::Watching => None,
        State::Starting | State::Downloading | State::Waiting => Some(Kind::NotRunning),
        State::Error => match file.error.unwrap_or(ErrorWord::Other) {
            ErrorWord::LoginRefused => Some(Kind::LoginRefused),
            ErrorWord::DiskFull => Some(Kind::DiskFull),
            ErrorWord::NoPassphrase => Some(Kind::NeedsPassphrase),
            // Another run held the lock: it is not an error of the download.
            ErrorWord::LockBusy => None,
            // The copy gave up on a message: the Outbox screen says so.
            ErrorWord::SendGaveUp => None,
            ErrorWord::NoKeyringSession | ErrorWord::Other => Some(Kind::Stopped),
        },
    }
}

/// One look at the files: the banner kind, if any.
pub fn look(dir: &std::path::Path) -> Option<Kind> {
    let lock = crate::lock::probe(dir).ok()?;
    assess(crate::background::read_status(dir).as_ref(), &lock)
}

pub fn render_banner(kind: Kind, area: Rect, buf: &mut Buffer) {
    Paragraph::new(Line::from(Span::styled(
        kind.banner(),
        Style::default().add_modifier(Modifier::REVERSED),
    )))
    .render(area, buf);
}

pub fn render_dialog(kind: Kind, area: Rect, buf: &mut Buffer) {
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        Paragraph::new("Please make the window bigger.")
            .wrap(Wrap { trim: true })
            .render(area, buf);
        return;
    }
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let mut keys = Vec::new();
    if kind.offers_new_password() {
        keys.push("p: type a new app password, then start the download again");
    }
    if kind.offers_restart() {
        keys.push("r: start the download again (closes this window)");
    }
    keys.push("Esc: back to the inbox");
    let mut lines = vec![
        Line::from(Span::styled(kind.banner().replace(" Press A.", ""), bold)),
        Line::from(""),
        Line::from(kind.explain()),
        Line::from(""),
    ];
    lines.extend(keys.into_iter().map(|k| Line::from(format!("  {k}"))));
    Paragraph::new(lines)
        .block(
            Block::default()
                .borders(Borders::ALL)
                .title(format!("{PRODUCT}, background download")),
        )
        .wrap(Wrap { trim: false })
        .render(area, buf);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lock::{Holder, Who};

    fn file(state: State, error: Option<ErrorWord>) -> StatusFile {
        StatusFile {
            state,
            pid: 4242,
            saved: 10,
            total: 100,
            retry_at: None,
            why: None,
            error,
            at: 1,
            held: 0,
            unsent: 0,
        }
    }

    fn held_by(who: Who) -> Probe {
        Probe::Busy(Some(Holder {
            pid: 4242,
            who,
            suspended: false,
        }))
    }

    #[test]
    fn attention_each_error_word_gives_its_banner() {
        let free = Probe::Free;
        let of = |word| assess(Some(&file(State::Error, Some(word))), &free);
        assert_eq!(of(ErrorWord::LoginRefused), Some(Kind::LoginRefused));
        assert_eq!(of(ErrorWord::DiskFull), Some(Kind::DiskFull));
        assert_eq!(of(ErrorWord::NoPassphrase), Some(Kind::NeedsPassphrase));
        assert_eq!(of(ErrorWord::NoKeyringSession), Some(Kind::Stopped));
        assert_eq!(of(ErrorWord::Other), Some(Kind::Stopped));
        // Another run using the mailbox is not a fault of the download.
        assert_eq!(of(ErrorWord::LockBusy), None);
    }

    #[test]
    fn attention_a_finished_or_stopped_download_needs_nothing() {
        let free = Probe::Free;
        assert_eq!(assess(Some(&file(State::Finished, None)), &free), None);
        assert_eq!(assess(Some(&file(State::Stopped, None)), &free), None);
        assert_eq!(assess(None, &free), None);
    }

    #[test]
    fn attention_a_stale_file_never_fakes_a_running_download() {
        // The file says "downloading" but nobody holds the lock.
        for state in [State::Starting, State::Downloading, State::Waiting] {
            assert_eq!(
                assess(Some(&file(state, None)), &Probe::Free),
                Some(Kind::NotRunning)
            );
        }
        // While a copy really holds the lock, there is no banner.
        assert_eq!(
            assess(
                Some(&file(State::Downloading, None)),
                &held_by(Who::Background)
            ),
            None
        );
        // And an old error does not show while this window is syncing.
        assert_eq!(
            assess(
                Some(&file(State::Error, Some(ErrorWord::LoginRefused))),
                &held_by(Who::Sync)
            ),
            None
        );
    }

    #[test]
    fn attention_the_fix_keys_fit_the_cause() {
        assert!(Kind::LoginRefused.offers_new_password());
        assert!(!Kind::LoginRefused.offers_restart());
        for kind in [
            Kind::DiskFull,
            Kind::NotRunning,
            Kind::NeedsPassphrase,
            Kind::Stopped,
        ] {
            assert!(kind.offers_restart());
            assert!(!kind.offers_new_password());
        }
    }

    #[test]
    fn attention_the_texts_say_what_happened_in_plain_words() {
        assert!(
            Kind::LoginRefused
                .banner()
                .contains("refused the saved login")
        );
        assert!(Kind::DiskFull.banner().contains("disk is full"));
        assert!(Kind::NotRunning.banner().contains("not running"));
        assert!(Kind::NeedsPassphrase.banner().contains("passphrase"));
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        render_dialog(Kind::LoginRefused, area, &mut buf);
        let screen: String = (0..24)
            .map(|y| {
                (0..80)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect();
        assert!(screen.contains("type a new app password"));
        assert!(!screen.contains("start the download again (closes"));
    }
}
