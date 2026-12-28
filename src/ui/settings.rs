//! The Settings page (key `S` in the inbox).
//!
//! A plain state machine, like the setup: key presses in, an [`Effect`] out.
//! A secret that is shown (the app password, the passphrase) is drawn only on
//! the alternate screen, is hidden again after [`REVEAL_FOR`] and when the
//! page is left, and is never copied to the clipboard or written anywhere.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::KeyEvent;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Widget, Wrap};

use crate::passlock::LockChange;
use crate::secrets::{AppPassword, Passphrase};
use crate::ui::onboarding::{Field, K, MIN_HEIGHT, MIN_WIDTH, PRODUCT, classify};

/// How long a shown secret stays on the screen.
pub const REVEAL_FOR: Duration = Duration::from_secs(15);

/// What the screen must do after a key press.
pub enum Effect {
    None,
    /// Back to the inbox.
    Close,
    /// The program quits.
    Quit,
    /// Close the window and change the lock (the files cannot be changed
    /// while the window has them open); the window opens again after.
    Lock(LockChange),
    /// Test this app password with Gmail, and save it if it works.
    Replace(AppPassword),
    /// Close the window and let the background copy take over the download.
    StartBackground,
    StopBackground,
    /// Show the focus rules page.
    FocusRules,
}

/// What the page knows about this installation.
#[derive(Clone)]
pub struct Facts {
    pub address: String,
    pub app_password: AppPassword,
    /// The passphrase of this session, if there is a lock.
    pub passphrase: Option<Passphrase>,
    /// Is there a system keyring? Without one the lock cannot be removed.
    pub keyring: bool,
    pub folder: PathBuf,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum What {
    AppPassword,
    Passphrase,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Purpose {
    RevealApp,
    Change,
    Remove,
}

enum Mode {
    Browse,
    /// "Anyone looking at your screen can read it."
    Confirm(What),
    /// Type the current passphrase first.
    Ask(Purpose, Field),
    /// A new passphrase, typed twice. `current` is `true` for a change.
    NewPassphrase {
        change: bool,
        first: Field,
        second: Field,
        stage: u8,
    },
    NewPassword(Field),
    Checking,
}

pub struct Settings {
    facts: Facts,
    mode: Mode,
    message: Option<String>,
    revealed: Option<(What, Instant)>,
    /// The line about the background download (set by the caller).
    background: String,
    /// After a good password replace, the caller starts the background copy.
    pub then_background: bool,
}

impl Settings {
    pub fn new(facts: Facts, background: String) -> Self {
        Self {
            facts,
            mode: Mode::Browse,
            message: None,
            revealed: None,
            background,
            then_background: false,
        }
    }

    /// Opens straight at "type a new app password" (from the attention box).
    pub fn replace_password_first(facts: Facts, background: String) -> Self {
        let mut page = Self::new(facts, background);
        page.mode = Mode::NewPassword(Field::default());
        page.then_background = true;
        page
    }

    pub fn set_background_line(&mut self, line: String) {
        self.background = line;
    }

    fn lock_on(&self) -> bool {
        self.facts.passphrase.is_some()
    }

    /// Hides a shown secret once its time is up. Call often.
    pub fn tick(&mut self, now: Instant) {
        if let Some((_, since)) = self.revealed
            && now.duration_since(since) >= REVEAL_FOR
        {
            self.revealed = None;
        }
    }

    pub fn is_revealing(&self) -> bool {
        self.revealed.is_some()
    }

    pub fn is_busy(&self) -> bool {
        matches!(self.mode, Mode::Checking)
    }

    pub fn shown(&self) -> Option<What> {
        self.revealed.map(|(what, _)| what)
    }

    /// The answer of the Gmail test for a new app password. `Ok` means it
    /// was tested and saved.
    pub fn on_replaced(&mut self, result: Result<(), String>) {
        match result {
            Ok(()) => {
                self.mode = Mode::Browse;
                self.message = Some("The new app password works and is saved.".into());
            }
            Err(text) => {
                self.mode = Mode::NewPassword(Field::default());
                self.message = Some(text);
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, now: Instant) -> Effect {
        let k = classify(key);
        if k == K::Quit {
            return Effect::Quit;
        }
        self.tick(now);
        let mode = std::mem::replace(&mut self.mode, Mode::Browse);
        match mode {
            Mode::Browse => self.browse(k, now),
            Mode::Confirm(what) => {
                match k {
                    K::Enter => self.revealed = Some((what, now)),
                    K::Esc => {}
                    _ => self.mode = Mode::Confirm(what),
                }
                Effect::None
            }
            Mode::Ask(purpose, mut field) => {
                match k {
                    K::Char(c) if !c.is_control() => {
                        field.push(c);
                        self.mode = Mode::Ask(purpose, field);
                    }
                    K::Backspace => {
                        field.pop();
                        self.mode = Mode::Ask(purpose, field);
                    }
                    K::Esc => {
                        field.clear();
                    }
                    K::Enter => return self.answer(purpose, field, now),
                    _ => self.mode = Mode::Ask(purpose, field),
                }
                Effect::None
            }
            Mode::NewPassphrase {
                change,
                mut first,
                mut second,
                stage,
            } => {
                let field = if stage == 1 { &mut first } else { &mut second };
                match k {
                    K::Char(c) if !c.is_control() => field.push(c),
                    K::Backspace => field.pop(),
                    K::Esc => {
                        first.clear();
                        second.clear();
                        return Effect::None;
                    }
                    K::Enter if stage == 1 => {
                        if Passphrase::new(&first.0).is_err() {
                            self.message = Some("The passphrase must not be empty.".into());
                        } else {
                            self.mode = Mode::NewPassphrase {
                                change,
                                first,
                                second,
                                stage: 2,
                            };
                            return Effect::None;
                        }
                    }
                    K::Enter => {
                        if first.0 == second.0
                            && let Ok(new) = Passphrase::new(&first.0)
                        {
                            first.clear();
                            second.clear();
                            return Effect::Lock(if change {
                                LockChange::Change(new)
                            } else {
                                LockChange::Set(new)
                            });
                        }
                        first.clear();
                        second.clear();
                        self.message = Some("The two passphrases were different.".into());
                        self.mode = Mode::NewPassphrase {
                            change,
                            first: Field::default(),
                            second: Field::default(),
                            stage: 1,
                        };
                        return Effect::None;
                    }
                    _ => {}
                }
                self.mode = Mode::NewPassphrase {
                    change,
                    first,
                    second,
                    stage,
                };
                Effect::None
            }
            Mode::NewPassword(mut field) => {
                match k {
                    K::Char(c) if !c.is_control() => {
                        field.push(c);
                        self.mode = Mode::NewPassword(field);
                    }
                    K::Backspace => {
                        field.pop();
                        self.mode = Mode::NewPassword(field);
                    }
                    K::Esc => {
                        field.clear();
                        if self.then_background {
                            return Effect::Close;
                        }
                    }
                    K::Enter => match AppPassword::from_typed(&field.0) {
                        Ok(password) => {
                            field.clear();
                            self.mode = Mode::Checking;
                            self.message = None;
                            return Effect::Replace(password);
                        }
                        Err(_) => {
                            self.message = Some("The app password was empty.".into());
                            self.mode = Mode::NewPassword(field);
                        }
                    },
                    _ => self.mode = Mode::NewPassword(field),
                }
                Effect::None
            }
            Mode::Checking => {
                self.mode = Mode::Checking;
                Effect::None
            }
        }
    }

    fn answer(&mut self, purpose: Purpose, mut field: Field, now: Instant) -> Effect {
        let right = self
            .facts
            .passphrase
            .as_ref()
            .is_some_and(|p| p.expose() == field.0);
        field.clear();
        if !right {
            // A wrong passphrase never reveals or changes anything.
            self.message = Some("That passphrase is not right.".into());
            return Effect::None;
        }
        match purpose {
            Purpose::RevealApp => self.revealed = Some((What::AppPassword, now)),
            Purpose::Change => {
                self.mode = Mode::NewPassphrase {
                    change: true,
                    first: Field::default(),
                    second: Field::default(),
                    stage: 1,
                };
            }
            Purpose::Remove => return Effect::Lock(LockChange::Remove),
        }
        Effect::None
    }

    fn browse(&mut self, k: K, now: Instant) -> Effect {
        self.message = None;
        match k {
            K::Esc | K::Char('q') => {
                self.revealed = None;
                return Effect::Close;
            }
            K::Char('v') => {
                if self.revealed.is_some() {
                    self.revealed = None;
                } else if self.lock_on() {
                    self.mode = Mode::Ask(Purpose::RevealApp, Field::default());
                } else {
                    self.mode = Mode::Confirm(What::AppPassword);
                }
            }
            K::Char('w') if self.lock_on() => {
                if matches!(self.revealed, Some((What::Passphrase, _))) {
                    self.revealed = None;
                } else {
                    self.mode = Mode::Confirm(What::Passphrase);
                }
            }
            K::Char('p') => self.mode = Mode::NewPassword(Field::default()),
            K::Char('l') if !self.lock_on() => {
                self.mode = Mode::NewPassphrase {
                    change: false,
                    first: Field::default(),
                    second: Field::default(),
                    stage: 1,
                };
            }
            K::Char('c') if self.lock_on() => {
                self.mode = Mode::Ask(Purpose::Change, Field::default());
            }
            K::Char('x') if self.lock_on() => {
                if self.facts.keyring {
                    self.mode = Mode::Ask(Purpose::Remove, Field::default());
                } else {
                    self.message =
                        Some("This computer has no keyring, so the lock cannot be removed.".into());
                }
            }
            K::Char('s') => return Effect::StartBackground,
            K::Char('t') => return Effect::StopBackground,
            K::Char('f') => {
                self.revealed = None;
                return Effect::FocusRules;
            }
            _ => {}
        }
        let _ = now;
        Effect::None
    }

    // ---- drawing -------------------------------------------------------

    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
            Paragraph::new("Please make the window bigger.")
                .wrap(Wrap { trim: true })
                .render(area, buf);
            return;
        }
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = Style::default().add_modifier(Modifier::DIM);
        let mut lines: Vec<Line<'static>> = Vec::new();
        let row = |label: &str, value: String| Line::from(format!("  {label:<22}{value}"));
        lines.push(row("Account", self.facts.address.clone()));
        lines.push(Line::from(""));
        let shown_app = matches!(self.revealed, Some((What::AppPassword, _)));
        lines.push(row(
            "App password",
            if shown_app {
                self.facts.app_password.to_storage_string().to_string()
            } else {
                "************".to_string()
            },
        ));
        lines.push(Line::from(Span::styled(
            "                      v show or hide    p type a new one (tested first)",
            dim,
        )));
        lines.push(Line::from(""));
        let lock = match &self.facts.passphrase {
            None => "off".to_string(),
            Some(p) if matches!(self.revealed, Some((What::Passphrase, _))) => {
                p.expose().to_string()
            }
            Some(_) => "********".to_string(),
        };
        lines.push(row("Passphrase lock", lock));
        lines.push(Line::from(Span::styled(
            if self.lock_on() {
                "                      w show or hide    c change    x remove"
            } else {
                "                      l turn on (asks for it every time tgm opens)"
            },
            dim,
        )));
        lines.push(Line::from(""));
        lines.push(row("Background download", self.background.clone()));
        lines.push(Line::from(Span::styled(
            "                      s start (closes this window)    t stop",
            dim,
        )));
        lines.push(Line::from(""));
        lines.push(row("Focus view", "f choose the mail that shows".into()));
        lines.push(row(
            "Your data is in",
            self.facts.folder.display().to_string(),
        ));
        lines.push(Line::from(""));
        if self.revealed.is_some() {
            lines.push(Line::from(Span::styled(
                "Shown for 15 seconds. It is not copied anywhere.",
                dim,
            )));
            lines.push(Line::from(""));
        }
        let hidden = |f: &Field| "*".repeat(f.len());
        match &self.mode {
            Mode::Browse => {}
            Mode::Confirm(_) => {
                lines.push(Line::from(Span::styled(
                    "Anyone looking at your screen can read it. Enter: show    Esc: cancel",
                    bold,
                )));
            }
            Mode::Ask(purpose, field) => {
                lines.push(Line::from(Span::styled(
                    match purpose {
                        Purpose::RevealApp => "Type your passphrase to show the app password:",
                        Purpose::Change => "Type your current passphrase:",
                        Purpose::Remove => "Type your passphrase to remove the lock:",
                    },
                    bold,
                )));
                lines.push(Line::from(format!("  {}_", hidden(field))));
            }
            Mode::NewPassphrase {
                first,
                second,
                stage,
                ..
            } => {
                lines.push(Line::from(Span::styled(
                    if *stage == 1 {
                        "Type the new passphrase:"
                    } else {
                        "Type it again:"
                    },
                    bold,
                )));
                lines.push(Line::from(format!(
                    "  {}_",
                    hidden(if *stage == 1 { first } else { second })
                )));
                lines.push(Line::from(Span::styled(
                    "If you forget it, your saved mail cannot be opened again (it can be downloaded again).",
                    dim,
                )));
            }
            Mode::NewPassword(field) => {
                lines.push(Line::from(Span::styled("Type the new app password:", bold)));
                lines.push(Line::from(format!("  {}_", hidden(field))));
            }
            Mode::Checking => {
                lines.push(Line::from(Span::styled("Logging in to Gmail...", bold)));
            }
        }
        if let Some(message) = &self.message {
            lines.push(Line::from(""));
            lines.push(Line::from(Span::styled(
                message.clone(),
                Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            )));
        }
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled("Esc or q: back to the inbox", dim)));
        Paragraph::new(lines)
            .block(
                Block::default()
                    .borders(Borders::ALL)
                    .title(format!("{PRODUCT}, settings")),
            )
            .wrap(Wrap { trim: false })
            .render(area, buf);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyModifiers};

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn press(page: &mut Settings, code: KeyCode, now: Instant) -> Effect {
        page.handle_key(key(code), now)
    }

    fn type_text(page: &mut Settings, text: &str, now: Instant) {
        for c in text.chars() {
            press(page, KeyCode::Char(c), now);
        }
    }

    fn facts(passphrase: Option<&str>, keyring: bool) -> Facts {
        Facts {
            address: "me@example.test".into(),
            app_password: AppPassword::from_typed("abcdefghijklmnop").unwrap(),
            passphrase: passphrase.map(|p| Passphrase::new(p).unwrap()),
            keyring,
            folder: PathBuf::from("/data/terminal-gmail"),
        }
    }

    fn text(page: &Settings) -> String {
        let area = Rect::new(0, 0, 100, 30);
        let mut buf = Buffer::empty(area);
        page.render(area, &mut buf);
        (0..30)
            .map(|y| {
                (0..100)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn settings_the_app_password_is_hidden_until_asked_for() {
        let now = Instant::now();
        let mut page = Settings::new(facts(None, true), "none".into());
        assert!(text(&page).contains("************"));
        assert!(!text(&page).contains("abcdefghijklmnop"));
        // Without a lock: one key, then a warning line to confirm.
        press(&mut page, KeyCode::Char('v'), now);
        assert!(text(&page).contains("Anyone looking at your screen"));
        assert!(!text(&page).contains("abcdefghijklmnop"));
        press(&mut page, KeyCode::Enter, now);
        assert!(text(&page).contains("abcdefghijklmnop"));
    }

    #[test]
    fn settings_a_shown_secret_hides_on_a_timer_and_on_leaving() {
        let now = Instant::now();
        let mut page = Settings::new(facts(None, true), "none".into());
        press(&mut page, KeyCode::Char('v'), now);
        press(&mut page, KeyCode::Enter, now);
        assert!(page.is_revealing());
        page.tick(now + Duration::from_secs(14));
        assert!(page.is_revealing());
        page.tick(now + Duration::from_secs(15));
        assert!(!page.is_revealing());
        assert!(!text(&page).contains("abcdefghijklmnop"));
        // Leaving the page hides it too.
        press(&mut page, KeyCode::Char('v'), now);
        press(&mut page, KeyCode::Enter, now);
        assert!(matches!(press(&mut page, KeyCode::Esc, now), Effect::Close));
        assert!(!page.is_revealing());
    }

    #[test]
    fn settings_with_a_lock_the_passphrase_is_asked_first() {
        let now = Instant::now();
        let mut page = Settings::new(facts(Some("correct horse"), true), "none".into());
        press(&mut page, KeyCode::Char('v'), now);
        // A wrong passphrase never reveals.
        type_text(&mut page, "wrong", now);
        press(&mut page, KeyCode::Enter, now);
        assert!(!page.is_revealing());
        assert!(text(&page).contains("not right"));
        assert!(!text(&page).contains("abcdefghijklmnop"));
        // The right one does.
        press(&mut page, KeyCode::Char('v'), now);
        type_text(&mut page, "correct horse", now);
        press(&mut page, KeyCode::Enter, now);
        assert_eq!(page.shown(), Some(What::AppPassword));
    }

    #[test]
    fn settings_the_session_passphrase_shows_as_stars_until_asked() {
        let now = Instant::now();
        let mut page = Settings::new(facts(Some("correct horse"), true), "none".into());
        assert!(text(&page).contains("********"));
        assert!(!text(&page).contains("correct horse"));
        press(&mut page, KeyCode::Char('w'), now);
        press(&mut page, KeyCode::Enter, now);
        assert!(text(&page).contains("correct horse"));
    }

    #[test]
    fn settings_turning_the_lock_on_needs_the_same_passphrase_twice() {
        let now = Instant::now();
        let mut page = Settings::new(facts(None, true), "none".into());
        press(&mut page, KeyCode::Char('l'), now);
        type_text(&mut page, "one two three", now);
        press(&mut page, KeyCode::Enter, now);
        type_text(&mut page, "one two four", now);
        assert!(matches!(
            press(&mut page, KeyCode::Enter, now),
            Effect::None
        ));
        assert!(text(&page).contains("were different"));
        // Again, correctly.
        type_text(&mut page, "one two three", now);
        press(&mut page, KeyCode::Enter, now);
        type_text(&mut page, "one two three", now);
        let Effect::Lock(LockChange::Set(p)) = press(&mut page, KeyCode::Enter, now) else {
            panic!("a lock change was expected");
        };
        assert_eq!(p.expose(), "one two three");
    }

    #[test]
    fn settings_changing_the_lock_asks_for_the_current_one_first() {
        let now = Instant::now();
        let mut page = Settings::new(facts(Some("old old old"), true), "none".into());
        press(&mut page, KeyCode::Char('c'), now);
        type_text(&mut page, "nope", now);
        press(&mut page, KeyCode::Enter, now);
        assert!(text(&page).contains("not right"));
        press(&mut page, KeyCode::Char('c'), now);
        type_text(&mut page, "old old old", now);
        press(&mut page, KeyCode::Enter, now);
        type_text(&mut page, "new new new", now);
        press(&mut page, KeyCode::Enter, now);
        type_text(&mut page, "new new new", now);
        let Effect::Lock(LockChange::Change(p)) = press(&mut page, KeyCode::Enter, now) else {
            panic!("a lock change was expected");
        };
        assert_eq!(p.expose(), "new new new");
    }

    #[test]
    fn settings_removing_the_lock_asks_first_and_needs_a_keyring() {
        let now = Instant::now();
        let mut page = Settings::new(facts(Some("old old old"), true), "none".into());
        press(&mut page, KeyCode::Char('x'), now);
        type_text(&mut page, "old old old", now);
        assert!(matches!(
            press(&mut page, KeyCode::Enter, now),
            Effect::Lock(LockChange::Remove)
        ));
        // No keyring: it says so and does nothing.
        let mut bare = Settings::new(facts(Some("old old old"), false), "none".into());
        press(&mut bare, KeyCode::Char('x'), now);
        assert!(text(&bare).contains("no keyring"));
    }

    #[test]
    fn settings_a_new_app_password_is_tested_before_it_replaces_the_old() {
        let now = Instant::now();
        let mut page = Settings::new(facts(None, true), "none".into());
        press(&mut page, KeyCode::Char('p'), now);
        type_text(&mut page, "wxyz wxyz wxyz wxyz", now);
        let Effect::Replace(password) = press(&mut page, KeyCode::Enter, now) else {
            panic!("a test login was expected");
        };
        assert_eq!(password.to_storage_string(), "wxyzwxyzwxyzwxyz");
        assert!(page.is_busy());
        page.on_replaced(Err("Gmail did not accept that.".into()));
        assert!(text(&page).contains("did not accept"));
        assert!(!page.is_busy());
        // The screen never showed what was typed.
        assert!(!text(&page).contains("wxyz"));
    }

    #[test]
    fn settings_f_opens_the_focus_rules_but_is_a_letter_in_a_field() {
        let now = Instant::now();
        let mut page = Settings::new(facts(None, true), "none".into());
        assert!(text(&page).contains("Focus view"));
        press(&mut page, KeyCode::Char('l'), now);
        assert!(matches!(
            press(&mut page, KeyCode::Char('f'), now),
            Effect::None
        ));
        press(&mut page, KeyCode::Esc, now);
        press(&mut page, KeyCode::Char('v'), now);
        press(&mut page, KeyCode::Enter, now);
        assert!(matches!(
            press(&mut page, KeyCode::Char('f'), now),
            Effect::FocusRules
        ));
        assert!(!page.is_revealing(), "a shown secret is hidden first");
    }

    #[test]
    fn settings_ctrl_c_quits_and_q_goes_back() {
        let now = Instant::now();
        let mut page = Settings::new(facts(None, true), "none".into());
        let quit = page.handle_key(
            KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL),
            now,
        );
        assert!(matches!(quit, Effect::Quit));
        assert!(matches!(
            press(&mut page, KeyCode::Char('q'), now),
            Effect::Close
        ));
    }

    #[test]
    fn settings_shows_where_the_data_is_and_the_background_line() {
        let page = Settings::new(facts(None, true), "Downloading: 5 of 9 emails.".into());
        let screen = text(&page);
        assert!(screen.contains("/data/terminal-gmail"));
        assert!(screen.contains("Downloading: 5 of 9 emails."));
        assert!(screen.contains("me@example.test"));
    }
}
