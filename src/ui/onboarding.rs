//! The first-run screen: a short guided setup in the terminal.
//!
//! The steps are a plain state machine ([`Wizard`]) that is driven by key
//! presses and by the result of the login check, so tests need no terminal.
//! [`run`] is the thin loop that draws it and reads the keyboard.
//!
//! Nothing typed here is ever logged: the log gets step names only. The
//! address, the app password and the passphrase stay in this struct until
//! the outcome is handed over; nothing is saved before the login works.

use std::io;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::Duration;

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Paragraph, Widget, Wrap};

use crate::imap::ImapError;
use crate::secrets::{AppPassword, Passphrase};
use crate::ui::setup::clean_address;
use crate::ui::terminal::Screen;

/// The product name, in one place so a rename is one line.
pub const PRODUCT: &str = "Terminal Gmail";
/// Where Google makes app passwords.
pub const APP_PASSWORD_URL: &str = "https://myaccount.google.com/apppasswords";
/// The smallest window the screens are laid out for.
pub const MIN_WIDTH: u16 = 80;
pub const MIN_HEIGHT: u16 = 24;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    Welcome,
    Address,
    Guide,
    GuideHelp,
    Password,
    /// "Ask for a passphrase every time?" Yes / Not now.
    LockChoice,
    LockType,
    LockConfirm,
    Check,
    /// The login did not work for a reason other than the password.
    Failed,
    Done,
}

impl Step {
    /// A name for the log. Never anything typed.
    pub fn name(self) -> &'static str {
        match self {
            Self::Welcome => "welcome",
            Self::Address => "address",
            Self::Guide => "guide",
            Self::GuideHelp => "guide-help",
            Self::Password => "password",
            Self::LockChoice => "lock-choice",
            Self::LockType => "lock-type",
            Self::LockConfirm => "lock-confirm",
            Self::Check => "check",
            Self::Failed => "failed",
            Self::Done => "done",
        }
    }

    /// The number shown in the header, out of six.
    fn number(self) -> u8 {
        match self {
            Self::Welcome => 1,
            Self::Address => 2,
            Self::Guide | Self::GuideHelp => 3,
            Self::Password => 4,
            Self::LockChoice | Self::LockType | Self::LockConfirm => 5,
            Self::Check | Self::Failed | Self::Done => 6,
        }
    }
}

/// What the loop must do after a key press.
pub enum Effect {
    None,
    /// The person quit. Nothing was saved.
    Quit,
    /// Try this login now, and report with [`Wizard::on_check`] and `id`.
    Check {
        id: u64,
        address: String,
        password: AppPassword,
    },
}

/// What the wizard collected, once the login worked.
pub struct Outcome {
    pub address: String,
    pub password: AppPassword,
    pub passphrase: Option<Passphrase>,
}

/// One typed line. Hidden fields draw `*`.
#[derive(Default)]
pub(crate) struct Field(pub(crate) String);

impl Field {
    pub(crate) fn push(&mut self, c: char) {
        self.0.push(c);
    }
    pub(crate) fn pop(&mut self) {
        self.0.pop();
    }
    pub(crate) fn clear(&mut self) {
        // Overwrite before dropping, as far as plain Rust can.
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        bytes.fill(0);
        std::hint::black_box(&bytes);
    }
    pub(crate) fn len(&self) -> usize {
        self.0.chars().count()
    }
}

pub struct Wizard {
    step: Step,
    /// Is there a system keyring? Without one the passphrase is required.
    keyring: bool,
    address: Field,
    password: Field,
    pass1: Field,
    pass2: Field,
    /// The choice on the lock question: `true` = ask for a passphrase.
    lock_yes: bool,
    error: Option<String>,
    /// The last failed login, for the Failed page.
    failure: Option<ImapError>,
    check_id: u64,
    outcome: Option<Outcome>,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum K {
    Char(char),
    Backspace,
    Enter,
    Esc,
    Quit,
    Left,
    Right,
    Other,
}

pub(crate) fn classify(key: KeyEvent) -> K {
    if key.kind == KeyEventKind::Release {
        return K::Other;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Char('c' | 'd') if ctrl => K::Quit,
        KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => K::Char(c),
        KeyCode::Backspace => K::Backspace,
        KeyCode::Enter => K::Enter,
        KeyCode::Esc => K::Esc,
        KeyCode::Left => K::Left,
        KeyCode::Right => K::Right,
        _ => K::Other,
    }
}

/// Looks like an address: one `@`, something before it, a dot inside the
/// part after it, no spaces. Only a check for typing mistakes.
pub fn looks_like_address(text: &str) -> bool {
    let Some((local, domain)) = text.split_once('@') else {
        return false;
    };
    !local.is_empty()
        && !domain.contains('@')
        && !text.chars().any(char::is_whitespace)
        && domain.contains('.')
        && !domain.starts_with('.')
        && !domain.ends_with('.')
}

/// A hint, not a block: Google Workspace addresses work with Gmail IMAP.
pub fn is_gmail_domain(text: &str) -> bool {
    text.rsplit_once('@').is_some_and(|(_, d)| {
        d.eq_ignore_ascii_case("gmail.com") || d.eq_ignore_ascii_case("googlemail.com")
    })
}

impl Wizard {
    pub fn new(keyring: bool) -> Self {
        Self {
            step: Step::Welcome,
            keyring,
            address: Field::default(),
            password: Field::default(),
            pass1: Field::default(),
            pass2: Field::default(),
            lock_yes: false,
            error: None,
            failure: None,
            check_id: 0,
            outcome: None,
        }
    }

    pub fn step(&self) -> Step {
        self.step
    }

    /// The outcome, once the step is [`Step::Done`]. Gives it out once.
    pub fn take_outcome(&mut self) -> Option<Outcome> {
        self.outcome.take()
    }

    fn go(&mut self, step: Step) {
        self.error = None;
        if step != self.step {
            log::info!("onboarding: step {}", step.name());
        }
        self.step = step;
    }

    /// The step before the passphrase questions.
    fn before_lock(&self) -> Step {
        if self.keyring {
            Step::LockChoice
        } else {
            Step::Password
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Effect {
        let k = classify(key);
        if k == K::Quit {
            self.wipe();
            return Effect::Quit;
        }
        match self.step {
            Step::Welcome => match k {
                K::Enter => self.go(Step::Address),
                K::Esc => {
                    self.wipe();
                    return Effect::Quit;
                }
                _ => {}
            },
            Step::Address => match k {
                K::Char(c) if !c.is_control() => {
                    self.error = None;
                    self.address.push(c);
                }
                K::Backspace => self.address.pop(),
                K::Esc => self.go(Step::Welcome),
                K::Enter => match clean_address(&self.address.0) {
                    Some(text) if looks_like_address(&text) => {
                        self.address.0 = text;
                        self.go(Step::Guide);
                    }
                    _ => {
                        self.error = Some(
                                "That does not look like an email address. It needs one @ and a dot after it."
                                    .into(),
                            );
                    }
                },
                _ => {}
            },
            Step::Guide => match k {
                K::Enter => self.go(Step::Password),
                K::Char('h' | '?') => self.go(Step::GuideHelp),
                K::Esc => self.go(Step::Address),
                _ => {}
            },
            Step::GuideHelp => {
                if matches!(k, K::Enter | K::Esc) {
                    self.go(Step::Guide);
                }
            }
            Step::Password => match k {
                K::Char(c) if !c.is_control() => {
                    self.error = None;
                    self.password.push(c);
                }
                K::Backspace => self.password.pop(),
                K::Esc => self.go(Step::Guide),
                K::Enter => {
                    if AppPassword::from_typed(&self.password.0).is_err() {
                        self.error = Some("The app password was empty. Type or paste it.".into());
                    } else if self.keyring {
                        self.go(Step::LockChoice);
                    } else {
                        self.go(Step::LockType);
                    }
                }
                _ => {}
            },
            Step::LockChoice => match k {
                K::Left | K::Char('y' | 'Y') => self.lock_yes = true,
                K::Right | K::Char('n' | 'N') => self.lock_yes = false,
                K::Esc => self.go(Step::Password),
                K::Enter => {
                    if self.lock_yes {
                        self.go(Step::LockType);
                    } else {
                        return self.start_check();
                    }
                }
                _ => {}
            },
            Step::LockType => match k {
                K::Char(c) if !c.is_control() => {
                    self.error = None;
                    self.pass1.push(c);
                }
                K::Backspace => self.pass1.pop(),
                K::Esc => {
                    self.pass1.clear();
                    let back = self.before_lock();
                    self.go(back);
                }
                K::Enter => {
                    if Passphrase::new(&self.pass1.0).is_err() {
                        self.error = Some("The passphrase must not be empty.".into());
                    } else {
                        self.go(Step::LockConfirm);
                    }
                }
                _ => {}
            },
            Step::LockConfirm => match k {
                K::Char(c) if !c.is_control() => {
                    self.error = None;
                    self.pass2.push(c);
                }
                K::Backspace => self.pass2.pop(),
                K::Esc => {
                    self.pass2.clear();
                    self.go(Step::LockType);
                }
                K::Enter => {
                    if self.pass1.0 == self.pass2.0 {
                        return self.start_check();
                    }
                    self.pass1.clear();
                    self.pass2.clear();
                    self.go(Step::LockType);
                    self.error = Some("The two passphrases were different. Type it again.".into());
                }
                _ => {}
            },
            Step::Check => {
                // The check cannot be stopped, but its answer can be ignored.
                if k == K::Esc {
                    self.check_id += 1;
                    self.go(Step::Password);
                }
            }
            Step::Failed => match k {
                K::Enter => return self.start_check(),
                K::Esc => self.go(Step::Password),
                _ => {}
            },
            Step::Done => {}
        }
        Effect::None
    }

    fn start_check(&mut self) -> Effect {
        let Some(address) = clean_address(&self.address.0) else {
            self.go(Step::Address);
            return Effect::None;
        };
        let Ok(password) = AppPassword::from_typed(&self.password.0) else {
            self.go(Step::Password);
            return Effect::None;
        };
        self.check_id += 1;
        self.go(Step::Check);
        Effect::Check {
            id: self.check_id,
            address,
            password,
        }
    }

    /// The login check finished. An answer for an older check is ignored.
    pub fn on_check(&mut self, id: u64, result: Result<(), ImapError>) {
        if id != self.check_id || self.step != Step::Check {
            return;
        }
        match result {
            Ok(()) => {
                let (Some(address), Ok(password)) = (
                    clean_address(&self.address.0),
                    AppPassword::from_typed(&self.password.0),
                ) else {
                    self.go(Step::Address);
                    return;
                };
                let passphrase = if self.lock_yes || !self.keyring {
                    Passphrase::new(&self.pass1.0).ok()
                } else {
                    None
                };
                self.outcome = Some(Outcome {
                    address,
                    password,
                    passphrase,
                });
                self.wipe();
                self.go(Step::Done);
            }
            // The address stays; only the password is asked for again.
            Err(ImapError::WrongPassword) => {
                self.password.clear();
                self.go(Step::Password);
                self.error = Some(ImapError::WrongPassword.to_string());
            }
            Err(other) => {
                self.failure = Some(other);
                self.go(Step::Failed);
            }
        }
    }

    /// Overwrites what was typed, once it is no longer needed.
    fn wipe(&mut self) {
        self.password.clear();
        self.pass1.clear();
        self.pass2.clear();
    }

    // ---- drawing -------------------------------------------------------

    fn hidden(field: &Field) -> String {
        "*".repeat(field.len())
    }

    /// The page: a title, lines, and the keys line.
    fn page(&self) -> (String, Vec<Line<'static>>, String) {
        let bold = Style::default().add_modifier(Modifier::BOLD);
        let dim = Style::default().add_modifier(Modifier::DIM);
        let plain = |t: &str| Line::from(t.to_string());
        let mut lines: Vec<Line<'static>> = Vec::new();
        let title = format!("{PRODUCT} setup, step {} of 6", self.step.number());
        let keys = match self.step {
            Step::Welcome => {
                lines.push(Line::from(Span::styled(
                    format!("Welcome to {PRODUCT}."),
                    bold,
                )));
                lines.push(plain(""));
                lines.push(plain(
                    "A Gmail app for the terminal. Your mail is saved on this computer,",
                ));
                lines.push(plain(
                    "encrypted, and nothing is sent anywhere except to Gmail itself.",
                ));
                lines.push(plain(""));
                lines.push(plain("Setup asks for:"));
                lines.push(plain("  1. your Gmail address"));
                lines.push(plain(
                    "  2. an app password (a separate 16-letter code made by Google)",
                ));
                lines.push(plain(
                    "  3. optionally, a passphrase to ask for every time the app opens",
                ));
                lines.push(plain(""));
                lines.push(plain("Nothing is saved until the login works."));
                "Enter: start    Esc or Ctrl-C: quit"
            }
            Step::Address => {
                lines.push(Line::from(Span::styled("Your Gmail address", bold)));
                lines.push(plain(""));
                lines.push(Line::from(format!("  {}_", self.address.0)));
                lines.push(plain(""));
                if !self.address.0.is_empty()
                    && looks_like_address(&self.address.0)
                    && !is_gmail_domain(&self.address.0)
                {
                    lines.push(plain(
                        "Note: this app works with Gmail only (a Google Workspace address on Gmail works too).",
                    ));
                }
                "Enter: next    Esc: back    Ctrl-C: quit"
            }
            Step::Guide => {
                lines.push(Line::from(Span::styled("Make an app password", bold)));
                lines.push(plain(""));
                lines.push(plain(
                    "  1. Turn on 2-Step Verification for your Google account, if it is not on.",
                ));
                lines.push(Line::from(format!("  2. Open {APP_PASSWORD_URL}")));
                lines.push(plain(
                    "  3. Make a new app password. Any name will do, for example terminal-gmail.",
                ));
                lines.push(plain(
                    "  4. Google shows 16 letters in four groups. You type or paste them next.",
                ));
                lines.push(plain("     Spaces do not matter."));
                lines.push(plain(""));
                lines.push(Line::from(Span::styled(
                    "Do not see the App passwords page? Press h.",
                    dim,
                )));
                "Enter: next    h: help    Esc: back    Ctrl-C: quit"
            }
            Step::GuideHelp => {
                lines.push(Line::from(Span::styled(
                    "Why can I not see App passwords?",
                    bold,
                )));
                lines.push(plain(""));
                lines.push(plain(
                    "  - 2-Step Verification must be on. App passwords only appear after it is.",
                ));
                lines.push(plain(
                    "  - A work or school account (Google Workspace) may have app passwords",
                ));
                lines.push(plain(
                    "    switched off by its administrator. Ask them, or use a personal account.",
                ));
                lines.push(plain(
                    "  - IMAP must be on: in Gmail open Settings, then Forwarding and POP/IMAP,",
                ));
                lines.push(plain("    and choose Enable IMAP."));
                lines.push(plain(
                    "  - Google sometimes moves the page. Search your Google account settings",
                ));
                lines.push(plain("    for \"app passwords\"."));
                "Enter or Esc: back to the guide"
            }
            Step::Password => {
                lines.push(Line::from(Span::styled("Type the app password", bold)));
                lines.push(plain(""));
                lines.push(Line::from(format!("  {}_", Self::hidden(&self.password))));
                lines.push(plain(""));
                lines.push(Line::from(Span::styled(
                    "Nothing you type is shown. Pasting works. It is never written to the log.",
                    dim,
                )));
                "Enter: next    Esc: back    Ctrl-C: quit"
            }
            Step::LockChoice => {
                lines.push(Line::from(Span::styled("Passphrase lock (optional)", bold)));
                lines.push(plain(""));
                lines.push(plain("Ask for a passphrase every time the app opens?"));
                lines.push(plain("Recommended on a shared computer."));
                lines.push(plain(""));
                let (yes, no) = if self.lock_yes {
                    ("[x] Yes", "[ ] Not now")
                } else {
                    ("[ ] Yes", "[x] Not now")
                };
                lines.push(plain(&format!("  {yes}     {no}")));
                lines.push(plain(""));
                lines.push(Line::from(Span::styled(
                    "You can turn it on later in Settings (press S in the inbox).",
                    dim,
                )));
                "y or n (or arrows), then Enter    Esc: back"
            }
            Step::LockType | Step::LockConfirm => {
                let first = self.step == Step::LockType;
                lines.push(Line::from(Span::styled(
                    if self.keyring {
                        "Choose a passphrase"
                    } else {
                        "Choose a passphrase (this computer has no keyring, so one is needed)"
                    },
                    bold,
                )));
                lines.push(plain(""));
                lines.push(plain(if first {
                    "Passphrase:"
                } else {
                    "Type it again:"
                }));
                let field = if first { &self.pass1 } else { &self.pass2 };
                lines.push(Line::from(format!("  {}_", Self::hidden(field))));
                lines.push(plain(""));
                if first && !self.pass1.0.is_empty() && self.pass1.len() < 8 {
                    lines.push(plain(
                        "Hint: under 8 characters is easy to guess. A few words is better.",
                    ));
                }
                lines.push(Line::from(Span::styled(
                    "If you forget this passphrase, your saved mail cannot be opened again",
                    bold,
                )));
                lines.push(Line::from(Span::styled(
                    "(it can be downloaded again).",
                    bold,
                )));
                "Enter: next    Esc: back    Ctrl-C: quit"
            }
            Step::Check => {
                lines.push(Line::from(Span::styled("Logging in to Gmail...", bold)));
                lines.push(plain(""));
                lines.push(plain("This takes a few seconds. Nothing is saved yet."));
                "Esc: back    Ctrl-C: quit (nothing is saved)"
            }
            Step::Failed => {
                lines.push(Line::from(Span::styled("Could not log in", bold)));
                lines.push(plain(""));
                if let Some(error) = self.failure {
                    lines.push(plain(&error.to_string()));
                }
                "Enter: try again    Esc: back    Ctrl-C: quit"
            }
            Step::Done => {
                lines.push(plain("Logged in. Saving..."));
                ""
            }
        };
        if let Some(error) = &self.error {
            lines.push(plain(""));
            lines.push(Line::from(Span::styled(
                error.clone(),
                Style::default().add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
            )));
        }
        (title, lines, keys.to_string())
    }

    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
            let message = format!(
                "Please make the window bigger (at least {MIN_WIDTH} x {MIN_HEIGHT}). It is {} x {} now.",
                area.width, area.height
            );
            Paragraph::new(message)
                .wrap(Wrap { trim: true })
                .render(area, buf);
            return;
        }
        let (title, mut lines, keys) = self.page();
        lines.push(Line::from(""));
        lines.push(Line::from(Span::styled(
            keys,
            Style::default().add_modifier(Modifier::DIM),
        )));
        let block = Block::default().borders(Borders::ALL).title(title);
        Paragraph::new(lines)
            .block(block)
            .wrap(Wrap { trim: false })
            .render(area, buf);
    }
}

/// Does one login check. Called on a helper thread.
pub type CheckFn = Arc<dyn Fn(&str, &AppPassword) -> Result<(), ImapError> + Send + Sync>;

/// Draws the setup and reads the keyboard until it is done or quit.
/// `None` means the person quit: nothing was saved.
pub fn run(keyring: bool, check: CheckFn) -> io::Result<Option<Outcome>> {
    let mut wizard = Wizard::new(keyring);
    let mut screen = Screen::enter()?;
    let (tx, rx) = mpsc::channel::<(u64, Result<(), ImapError>)>();
    loop {
        screen.draw(|frame| {
            let area = frame.area();
            wizard.render(area, frame.buffer_mut());
        })?;
        if wizard.step() == Step::Done {
            return Ok(wizard.take_outcome());
        }
        while let Ok((id, result)) = rx.try_recv() {
            wizard.on_check(id, result);
        }
        if !event::poll(Duration::from_millis(100))? {
            continue;
        }
        let Event::Key(key) = event::read()? else {
            continue;
        };
        match wizard.handle_key(key) {
            Effect::None => {}
            Effect::Quit => return Ok(None),
            Effect::Check {
                id,
                address,
                password,
            } => {
                let check = Arc::clone(&check);
                let tx = tx.clone();
                std::thread::Builder::new()
                    .name("login-check".into())
                    .spawn(move || {
                        let _ = tx.send((id, check(&address, &password)));
                    })?;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn type_text(wizard: &mut Wizard, text: &str) {
        for c in text.chars() {
            if c == '\n' {
                wizard.handle_key(key(KeyCode::Enter));
            } else {
                wizard.handle_key(key(KeyCode::Char(c)));
            }
        }
    }

    fn enter(wizard: &mut Wizard) -> Effect {
        wizard.handle_key(key(KeyCode::Enter))
    }

    fn esc(wizard: &mut Wizard) -> Effect {
        wizard.handle_key(key(KeyCode::Esc))
    }

    /// Welcome to the password step, with an address typed.
    fn to_password(wizard: &mut Wizard) {
        enter(wizard);
        type_text(wizard, "me@example.test");
        enter(wizard);
        assert_eq!(wizard.step(), Step::Guide);
        enter(wizard);
        assert_eq!(wizard.step(), Step::Password);
    }

    fn text_of(wizard: &Wizard, width: u16, height: u16) -> String {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        wizard.render(area, &mut buf);
        (0..height)
            .map(|y| {
                (0..width)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn onboarding_happy_path_without_a_lock() {
        let mut w = Wizard::new(true);
        to_password(&mut w);
        // A pasted app password: groups with spaces, then the newline.
        type_text(&mut w, "abcd efgh ijkl mnop\n");
        assert_eq!(w.step(), Step::LockChoice);
        let Effect::Check {
            id,
            address,
            password,
        } = enter(&mut w)
        else {
            panic!("a check was expected");
        };
        assert_eq!(address, "me@example.test");
        assert_eq!(password.to_storage_string(), "abcdefghijklmnop");
        assert_eq!(w.step(), Step::Check);
        w.on_check(id, Ok(()));
        assert_eq!(w.step(), Step::Done);
        let outcome = w.take_outcome().unwrap();
        assert!(outcome.passphrase.is_none());
        assert_eq!(outcome.address, "me@example.test");
    }

    #[test]
    fn onboarding_happy_path_with_a_lock() {
        let mut w = Wizard::new(true);
        to_password(&mut w);
        type_text(&mut w, "abcdefghijklmnop\n");
        w.handle_key(key(KeyCode::Char('y')));
        enter(&mut w);
        assert_eq!(w.step(), Step::LockType);
        type_text(&mut w, "correct horse\n");
        assert_eq!(w.step(), Step::LockConfirm);
        type_text(&mut w, "correct horse");
        let Effect::Check { id, .. } = enter(&mut w) else {
            panic!("a check was expected");
        };
        w.on_check(id, Ok(()));
        let outcome = w.take_outcome().unwrap();
        assert_eq!(outcome.passphrase.unwrap().expose(), "correct horse");
    }

    #[test]
    fn onboarding_two_different_passphrases_ask_again() {
        let mut w = Wizard::new(true);
        to_password(&mut w);
        type_text(&mut w, "abcdefghijklmnop\n");
        w.handle_key(key(KeyCode::Char('y')));
        enter(&mut w);
        type_text(&mut w, "one one one\n");
        type_text(&mut w, "two two two\n");
        assert_eq!(w.step(), Step::LockType);
        assert!(text_of(&w, 80, 24).contains("different"));
    }

    #[test]
    fn onboarding_without_a_keyring_the_passphrase_is_required() {
        let mut w = Wizard::new(false);
        to_password(&mut w);
        type_text(&mut w, "abcdefghijklmnop\n");
        // No yes/no question: straight to the passphrase.
        assert_eq!(w.step(), Step::LockType);
        // Esc goes back to the password, not to a question that is not asked.
        esc(&mut w);
        assert_eq!(w.step(), Step::Password);
        enter(&mut w);
        type_text(&mut w, "a long passphrase\n");
        type_text(&mut w, "a long passphrase");
        let Effect::Check { id, .. } = enter(&mut w) else {
            panic!("a check was expected");
        };
        w.on_check(id, Ok(()));
        assert!(w.take_outcome().unwrap().passphrase.is_some());
    }

    #[test]
    fn onboarding_wrong_password_returns_to_the_password_with_the_address_kept() {
        let mut w = Wizard::new(true);
        to_password(&mut w);
        type_text(&mut w, "wrongwrongwrong\n");
        let Effect::Check { id, .. } = enter(&mut w) else {
            panic!("a check was expected");
        };
        w.on_check(id, Err(ImapError::WrongPassword));
        assert_eq!(w.step(), Step::Password);
        let screen = text_of(&w, 80, 24);
        assert!(screen.contains("did not accept"));
        assert!(!screen.contains("wrongwrong"));
        // The password field is empty again; the address is still there.
        type_text(&mut w, "rightrightright\n");
        let Effect::Check { address, .. } = enter(&mut w) else {
            panic!("a check was expected");
        };
        assert_eq!(address, "me@example.test");
    }

    #[test]
    fn onboarding_a_temporary_error_offers_a_retry() {
        let mut w = Wizard::new(true);
        to_password(&mut w);
        type_text(&mut w, "abcdefghijklmnop\n");
        let Effect::Check { id, .. } = enter(&mut w) else {
            panic!("a check was expected");
        };
        w.on_check(id, Err(ImapError::NoInternet));
        assert_eq!(w.step(), Step::Failed);
        assert!(matches!(enter(&mut w), Effect::Check { .. }));
    }

    #[test]
    fn onboarding_an_old_check_result_is_ignored() {
        let mut w = Wizard::new(true);
        to_password(&mut w);
        type_text(&mut w, "abcdefghijklmnop\n");
        let Effect::Check { id, .. } = enter(&mut w) else {
            panic!("a check was expected");
        };
        esc(&mut w);
        assert_eq!(w.step(), Step::Password);
        w.on_check(id, Ok(()));
        assert_eq!(w.step(), Step::Password);
        assert!(w.take_outcome().is_none());
    }

    #[test]
    fn onboarding_esc_goes_back_and_welcome_quits() {
        let mut w = Wizard::new(true);
        enter(&mut w);
        assert_eq!(w.step(), Step::Address);
        esc(&mut w);
        assert_eq!(w.step(), Step::Welcome);
        assert!(matches!(esc(&mut w), Effect::Quit));
    }

    #[test]
    fn onboarding_ctrl_c_quits_at_every_step_and_saves_nothing() {
        // Walk to each step, then press Ctrl-C.
        for stop in 0..6 {
            let mut w = Wizard::new(true);
            if stop >= 1 {
                enter(&mut w);
            }
            if stop >= 2 {
                type_text(&mut w, "me@example.test\n");
            }
            if stop >= 3 {
                enter(&mut w);
            }
            if stop >= 4 {
                type_text(&mut w, "abcdefghijklmnop\n");
            }
            if stop >= 5 {
                w.handle_key(key(KeyCode::Char('y')));
                enter(&mut w);
            }
            let quit = w.handle_key(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL));
            assert!(matches!(quit, Effect::Quit), "stop {stop}");
            assert!(w.take_outcome().is_none());
        }
    }

    #[test]
    fn onboarding_a_bad_address_is_refused_in_plain_words() {
        let mut w = Wizard::new(true);
        enter(&mut w);
        type_text(&mut w, "not-an-address\n");
        assert_eq!(w.step(), Step::Address);
        assert!(text_of(&w, 80, 24).contains("does not look like an email address"));
        assert!(looks_like_address("a@b.co"));
        assert!(!looks_like_address("a@@b.co"));
        assert!(!looks_like_address("a@b"));
        assert!(!looks_like_address("@b.co"));
        assert!(!looks_like_address("a b@c.co"));
    }

    #[test]
    fn onboarding_a_non_gmail_address_gets_a_hint_not_a_block() {
        let mut w = Wizard::new(true);
        enter(&mut w);
        type_text(&mut w, "me@example.test");
        assert!(text_of(&w, 80, 24).contains("Gmail only"));
        enter(&mut w);
        assert_eq!(w.step(), Step::Guide);
        assert!(is_gmail_domain("Me@GMAIL.com"));
    }

    #[test]
    fn onboarding_the_password_is_never_drawn() {
        let mut w = Wizard::new(true);
        to_password(&mut w);
        type_text(&mut w, "secretsecret");
        let screen = text_of(&w, 80, 24);
        assert!(!screen.contains("secret"));
        assert!(screen.contains("************"));
    }

    #[test]
    fn onboarding_the_help_page_names_the_usual_causes() {
        let mut w = Wizard::new(true);
        enter(&mut w);
        type_text(&mut w, "me@example.test\n");
        w.handle_key(key(KeyCode::Char('h')));
        assert_eq!(w.step(), Step::GuideHelp);
        let screen = text_of(&w, 80, 24);
        assert!(screen.contains("2-Step Verification"));
        assert!(screen.contains("administrator"));
        assert!(screen.contains("IMAP"));
        esc(&mut w);
        assert_eq!(w.step(), Step::Guide);
    }

    #[test]
    fn onboarding_a_small_window_asks_for_a_bigger_one() {
        let w = Wizard::new(true);
        assert!(text_of(&w, 60, 20).contains("make the window bigger"));
        assert!(text_of(&w, 80, 24).contains("Welcome to"));
    }

    #[test]
    fn onboarding_a_short_passphrase_gets_a_hint_not_a_block() {
        let mut w = Wizard::new(true);
        to_password(&mut w);
        type_text(&mut w, "abcdefghijklmnop\n");
        w.handle_key(key(KeyCode::Char('y')));
        enter(&mut w);
        type_text(&mut w, "abc");
        assert!(text_of(&w, 80, 24).contains("under 8"));
        enter(&mut w);
        assert_eq!(w.step(), Step::LockConfirm);
    }

    #[test]
    fn onboarding_the_log_gets_step_names_only() {
        for step in [
            Step::Welcome,
            Step::Address,
            Step::Guide,
            Step::Password,
            Step::LockChoice,
            Step::Check,
            Step::Failed,
        ] {
            assert!(
                step.name()
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c == '-')
            );
        }
    }
}
