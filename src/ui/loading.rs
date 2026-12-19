//! The loading page and the welcome page after the first setup.
//!
//! The loading page is only a view of the normal sync thread: it reads the
//! same status messages and the same thread-list query the inbox uses. It
//! starts nothing and downloads nothing. "Ready" means the newest mail is
//! saved and readable; the rest keeps downloading behind the inbox.
//!
//! Never shows mail: counts and states only.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Widget, Wrap};

use crate::sync::runner::SyncStatus;
use crate::sync::{format_count, message_noun};
use crate::ui::onboarding::{MIN_HEIGHT, MIN_WIDTH, PRODUCT};
use crate::ui::status::status_text;

/// The inbox opens once this many conversations are readable.
pub const READY_CONVERSATIONS: usize = 200;
/// Safety cap: with this many messages saved the page is ready anyway, so a
/// few huge conversations cannot keep it waiting for ever.
pub const READY_MESSAGES: u32 = 1_000;

/// Is the newest mail saved and readable? `inbox` is what the inbox's own
/// thread-list query returns now.
pub fn is_ready(status: &SyncStatus, inbox: usize) -> bool {
    if inbox >= READY_CONVERSATIONS {
        return true;
    }
    match status {
        // The whole mailbox is saved: whatever there is, there is all of it.
        SyncStatus::UpToDate => true,
        SyncStatus::Saving { done, total, .. } => done >= total || *done >= READY_MESSAGES,
        SyncStatus::Waiting(wait) => wait.done >= READY_MESSAGES,
        SyncStatus::Starting
        | SyncStatus::Offline { .. }
        | SyncStatus::Error(_)
        | SyncStatus::NotSyncing(_) => false,
    }
}

/// What a key means on the loading page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoadKey {
    /// Keep downloading in the background and close.
    Background,
    Quit,
    Retry,
    None,
}

pub struct Loading {
    status: SyncStatus,
    inbox: usize,
    /// Set once, when the inbox query has returned enough. A later dip does
    /// not take the inbox away.
    ready: bool,
}

impl Loading {
    pub fn new() -> Self {
        Self {
            status: SyncStatus::Starting,
            inbox: 0,
            ready: false,
        }
    }

    pub fn on_status(&mut self, status: SyncStatus) {
        self.status = status;
        self.check();
    }

    /// The thread-list query's answer, read from the database.
    pub fn on_inbox_count(&mut self, inbox: usize) {
        self.inbox = inbox;
        self.check();
    }

    fn check(&mut self) {
        if !self.ready && is_ready(&self.status, self.inbox) {
            self.ready = true;
            log::info!("loading: ready, {} conversations readable", self.inbox);
        }
    }

    pub fn is_ready(&self) -> bool {
        self.ready
    }

    pub fn key(&self, c: char) -> LoadKey {
        match c {
            'b' | 'B' => LoadKey::Background,
            'q' | 'Q' => LoadKey::Quit,
            'r' | 'R' => LoadKey::Retry,
            _ => LoadKey::None,
        }
    }

    /// The four ticks: (text, done).
    fn ticks(&self) -> [(String, bool); 4] {
        let connected = !matches!(
            self.status,
            SyncStatus::Starting | SyncStatus::Offline { .. }
        );
        let (found, saved_line, saved_done) = match &self.status {
            SyncStatus::Saving { done, total, .. } => (
                Some(*total),
                format!(
                    "Saving the newest mail: {} of {} {}",
                    format_count(*done),
                    format_count(*total),
                    message_noun(*total)
                ),
                false,
            ),
            SyncStatus::Waiting(wait) => (
                Some(wait.total),
                format!(
                    "Saving the newest mail: {} of {} {}",
                    format_count(wait.done),
                    format_count(wait.total),
                    message_noun(wait.total)
                ),
                false,
            ),
            SyncStatus::UpToDate => (None, "Saving the newest mail".to_string(), true),
            _ => (None, "Saving the newest mail".to_string(), false),
        };
        let found_line = match found {
            Some(total) => format!(
                "Found {} {} in your mailbox",
                format_count(total),
                message_noun(total)
            ),
            None if connected => "Counting what is in your mailbox (this can take a minute)".into(),
            None => "Counting what is in your mailbox".to_string(),
        };
        [
            ("Connected to Gmail".to_string(), connected),
            (
                found_line,
                found.is_some() || matches!(self.status, SyncStatus::UpToDate),
            ),
            (saved_line, saved_done || self.ready),
            ("Ready".to_string(), self.ready),
        ]
    }

    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
            Paragraph::new(format!(
                "Please make the window bigger (at least {MIN_WIDTH} x {MIN_HEIGHT}). It is {} x {} now.",
                area.width, area.height
            ))
            .wrap(Wrap { trim: true })
            .render(area, buf);
            return;
        }
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = Style::default().add_modifier(Modifier::DIM);
        let mut lines = vec![
            Line::from(Span::styled("Getting your newest mail", bold)),
            Line::from(""),
        ];
        for (text, done) in self.ticks() {
            lines.push(Line::from(format!(
                "  [{}] {text}",
                if done { "x" } else { " " }
            )));
        }
        lines.push(Line::from(""));
        if let SyncStatus::Saving { done, total, .. } = &self.status
            && *total > 0
        {
            let width = 40usize;
            let filled =
                (u64::from(*done).saturating_mul(width as u64) / u64::from(*total)) as usize;
            lines.push(Line::from(format!(
                "  [{}{}] {} of {}",
                "#".repeat(filled.min(width)),
                "-".repeat(width - filled.min(width)),
                format_count(*done),
                format_count(*total)
            )));
            lines.push(Line::from(""));
        }
        // The same words as the bottom line of the inbox: waits, errors and
        // the daily limit are said, not hidden behind a bar that stands still.
        match &self.status {
            SyncStatus::Waiting(_)
            | SyncStatus::Offline { .. }
            | SyncStatus::Error(_)
            | SyncStatus::NotSyncing(_) => {
                lines.push(Line::from(status_text(&self.status, None)));
                lines.push(Line::from(""));
            }
            _ => {}
        }
        lines.push(Line::from(Span::styled(
            "The rest of your mail keeps downloading after the inbox opens.",
            dim,
        )));
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            "b: keep downloading in the background and close    r: try again    q: quit",
            dim,
        )));
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!("{PRODUCT}, loading")),
            )
            .wrap(Wrap { trim: false })
            .render(area, buf);
    }
}

impl Default for Loading {
    fn default() -> Self {
        Self::new()
    }
}

/// The welcome page. It waits for Enter: there is no timer.
pub fn render_welcome(area: Rect, buf: &mut Buffer) {
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        Paragraph::new("Please make the window bigger.")
            .wrap(Wrap { trim: true })
            .render(area, buf);
        return;
    }
    let bold = Style::default().add_modifier(Modifier::BOLD);
    let lines = vec![
        Line::from(Span::styled(format!("Welcome to {PRODUCT}"), bold)),
        Line::from(""),
        Line::from("Your newest mail is ready."),
        Line::from(""),
        Line::from("  j / k      move up and down the list"),
        Line::from("  Enter      open a conversation"),
        Line::from("  ?          show all keys"),
        Line::from("  S          settings (app password, passphrase lock, background download)"),
        Line::from(""),
        Line::from("The rest of your mail keeps downloading. The bottom line shows how far."),
        Line::from(""),
        Line::from(Span::styled("Press Enter to open your inbox.", bold)),
    ];
    Paragraph::new(lines)
        .block(Block::default().borders(Borders::ALL).title(PRODUCT))
        .wrap(Wrap { trim: false })
        .render(area, buf);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::Wait;
    use crate::sync::budget::WaitReason;

    fn saving(done: u32, total: u32) -> SyncStatus {
        SyncStatus::Saving {
            done,
            total,
            skipped: 0,
        }
    }

    fn text(f: impl FnOnce(Rect, &mut Buffer)) -> String {
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        f(area, &mut buf);
        (0..24)
            .map(|y| {
                (0..80)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn loading_is_ready_only_when_enough_conversations_are_readable() {
        // 500 conversations: ready after the first batches, sync goes on.
        assert!(!is_ready(&saving(250, 5_000), 120));
        assert!(is_ready(&saving(250, 5_000), 200));
        // A small mailbox is ready only at the end.
        assert!(!is_ready(&saving(10, 30), 10));
        assert!(is_ready(&saving(30, 30), 30));
        assert!(is_ready(&SyncStatus::UpToDate, 0));
    }

    #[test]
    fn loading_a_few_huge_conversations_end_at_the_message_cap() {
        assert!(!is_ready(&saving(999, 50_000), 40));
        assert!(is_ready(&saving(1_000, 50_000), 40));
    }

    #[test]
    fn loading_mail_already_stored_is_ready_at_once() {
        // A restart: nothing connected yet, but the list is readable.
        assert!(is_ready(&SyncStatus::Starting, 350));
        assert!(!is_ready(&SyncStatus::Starting, 0));
    }

    #[test]
    fn loading_is_not_ready_while_offline_or_failed() {
        assert!(!is_ready(&SyncStatus::Offline { retry_in: Some(5) }, 3));
        assert!(!is_ready(&SyncStatus::Error("x".into()), 3));
    }

    #[test]
    fn loading_ready_is_reported_after_the_query_answers_and_stays() {
        let mut page = Loading::new();
        page.on_status(saving(300, 9_000));
        // The sync thread has saved 300 messages, but the list query has not
        // answered yet: not ready.
        assert!(!page.is_ready());
        page.on_inbox_count(210);
        assert!(page.is_ready());
        // A later dip does not take the inbox away.
        page.on_inbox_count(0);
        assert!(page.is_ready());
    }

    #[test]
    fn loading_the_daily_limit_is_said_not_hidden() {
        let mut page = Loading::new();
        page.on_status(SyncStatus::Waiting(Wait {
            reason: WaitReason::DailyLimit,
            done: 400,
            total: 9_000,
            until: 2_000_000_000,
            now: 1_999_990_000,
        }));
        let screen = text(|a, b| page.render(a, b));
        assert!(screen.contains("download limit"), "{screen}");
        assert!(!page.is_ready());
    }

    #[test]
    fn loading_shows_the_ticks_and_the_bar() {
        let mut page = Loading::new();
        page.on_status(saving(250, 1_000));
        let screen = text(|a, b| page.render(a, b));
        assert!(screen.contains("[x] Connected to Gmail"));
        assert!(screen.contains("Found 1,000 messages"));
        assert!(screen.contains("250 of 1,000"));
        assert!(screen.contains("[ ] Ready"));
        page.on_inbox_count(250);
        let screen = text(|a, b| page.render(a, b));
        assert!(screen.contains("[x] Ready"));
    }

    #[test]
    fn loading_keys() {
        let page = Loading::new();
        assert_eq!(page.key('b'), LoadKey::Background);
        assert_eq!(page.key('q'), LoadKey::Quit);
        assert_eq!(page.key('r'), LoadKey::Retry);
        assert_eq!(page.key('x'), LoadKey::None);
    }

    #[test]
    fn loading_welcome_page_names_the_keys_and_waits_for_enter() {
        let screen = text(render_welcome);
        assert!(screen.contains("Press Enter"));
        assert!(screen.contains("S "));
        assert!(!screen.contains("seconds"));
    }
}
