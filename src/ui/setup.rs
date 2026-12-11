//! The first-run screen: plain words, hidden password input.
//!
//! Hidden input switches the terminal to raw mode, only while the keys are
//! being read. `RawMode` switches it back when it goes out of scope, so an
//! error, a Ctrl-C key press or a panic all leave the terminal as it was.

use std::io::{self, BufRead, Write};

use crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use crossterm::terminal;

use crate::secrets::{AppPassword, SecretsError};

pub const INTRO: &str = "\
Welcome to Terminal Gmail.

To sign in you need an app password. It is a separate 16-letter code that
works only for this app, and you can delete it at any time.

  1. Turn on 2-Step Verification for your Google account, if it is not on.
  2. Open https://myaccount.google.com/apppasswords
  3. Make a new app password. Any name will do, for example terminal-gmail.
  4. Google shows 16 letters in four groups. Type or paste them below.
     Spaces do not matter, and nothing you type is shown on screen.

Your app password is kept in your system keyring, or in the encrypted
database if there is no keyring. It is never written to the log.
";

/// What one key press means while a hidden value is typed.
#[derive(Debug, PartialEq, Eq)]
pub enum KeyAction {
    Insert(char),
    Backspace,
    Submit,
    Cancel,
    Ignore,
}

pub fn key_action(key: KeyEvent) -> KeyAction {
    if key.kind == KeyEventKind::Release {
        return KeyAction::Ignore;
    }
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Enter => KeyAction::Submit,
        KeyCode::Esc => KeyAction::Cancel,
        KeyCode::Char('c' | 'd') if ctrl => KeyAction::Cancel,
        KeyCode::Backspace => KeyAction::Backspace,
        KeyCode::Char(c) if !ctrl && !key.modifiers.contains(KeyModifiers::ALT) => {
            KeyAction::Insert(c)
        }
        _ => KeyAction::Ignore,
    }
}

/// Raw mode, switched off again when this is dropped.
struct RawMode;

impl RawMode {
    fn enter() -> io::Result<Self> {
        terminal::enable_raw_mode()?;
        Ok(Self)
    }
}

impl Drop for RawMode {
    fn drop(&mut self) {
        // Nothing useful can be done if this fails.
        let _ = terminal::disable_raw_mode();
    }
}

/// Reads a value without showing it. `None` means the user cancelled.
pub fn read_hidden(prompt: &str) -> io::Result<Option<String>> {
    let mut out = io::stdout();
    write!(out, "{prompt}")?;
    out.flush()?;
    let mut text = String::new();
    let outcome = {
        let _raw = RawMode::enter()?;
        loop {
            let Event::Key(key) = event::read()? else {
                continue;
            };
            match key_action(key) {
                KeyAction::Insert(c) => text.push(c),
                KeyAction::Backspace => {
                    text.pop();
                }
                KeyAction::Submit => break Some(text),
                KeyAction::Cancel => break None,
                KeyAction::Ignore => {}
            }
        }
    };
    writeln!(out)?;
    Ok(outcome)
}

/// Reads one visible line. `None` means the input ended.
pub fn read_line(prompt: &str) -> io::Result<Option<String>> {
    let mut out = io::stdout();
    write!(out, "{prompt}")?;
    out.flush()?;
    let mut line = String::new();
    if io::stdin().lock().read_line(&mut line)? == 0 {
        return Ok(None);
    }
    Ok(Some(line.trim().to_string()))
}

/// The address with control characters removed. Empty counts as no answer.
pub fn clean_address(text: &str) -> Option<String> {
    let cleaned: String = text.chars().filter(|c| !c.is_control()).collect();
    let cleaned = cleaned.trim().to_string();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Asks for the address and the app password. `None` means the user gave up.
pub fn ask_credentials() -> io::Result<Option<(String, AppPassword)>> {
    loop {
        let Some(line) = read_line("Gmail address: ")? else {
            return Ok(None);
        };
        let Some(address) = clean_address(&line) else {
            println!("Nothing entered. Press Ctrl-C to quit.");
            continue;
        };
        let Some(typed) = read_hidden("App password: ")? else {
            return Ok(None);
        };
        match AppPassword::from_typed(&typed) {
            Ok(password) => return Ok(Some((address, password))),
            Err(SecretsError::EmptyAppPassword) => println!("The app password was empty."),
            Err(other) => println!("{other}"),
        }
    }
}

/// Asks whether to try again. Enter or `y` means yes.
pub fn ask_retry() -> io::Result<bool> {
    let answer = read_line("Press Enter to try again, or type q to quit: ")?;
    Ok(matches!(answer.as_deref(), Some("" | "y" | "Y")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn press(code: KeyCode, modifiers: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, modifiers)
    }

    #[test]
    fn ui_setup_keys_mean_the_right_things() {
        let none = KeyModifiers::NONE;
        assert_eq!(
            key_action(press(KeyCode::Char('a'), none)),
            KeyAction::Insert('a')
        );
        assert_eq!(key_action(press(KeyCode::Enter, none)), KeyAction::Submit);
        assert_eq!(
            key_action(press(KeyCode::Backspace, none)),
            KeyAction::Backspace
        );
        assert_eq!(key_action(press(KeyCode::Esc, none)), KeyAction::Cancel);
        assert_eq!(
            key_action(press(KeyCode::Char('c'), KeyModifiers::CONTROL)),
            KeyAction::Cancel
        );
        assert_eq!(
            key_action(press(KeyCode::Char('x'), KeyModifiers::CONTROL)),
            KeyAction::Ignore
        );
        assert_eq!(key_action(press(KeyCode::Up, none)), KeyAction::Ignore);
    }

    #[test]
    fn ui_setup_key_release_is_ignored() {
        let mut key = press(KeyCode::Char('a'), KeyModifiers::NONE);
        key.kind = KeyEventKind::Release;
        assert_eq!(key_action(key), KeyAction::Ignore);
    }

    #[test]
    fn ui_setup_address_is_cleaned() {
        assert_eq!(
            clean_address(" me@example.test\u{7}\n").as_deref(),
            Some("me@example.test")
        );
        assert_eq!(clean_address("  \t"), None);
    }

    #[test]
    fn ui_setup_intro_explains_the_steps() {
        assert!(INTRO.contains("apppasswords"));
        assert!(INTRO.contains("Spaces do not matter"));
    }
}
