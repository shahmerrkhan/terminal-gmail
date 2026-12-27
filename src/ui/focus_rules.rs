//! The focus rules page (`f` on the Settings page): the gold addresses and
//! the word sets, with add, edit and remove. The rules are private: they are
//! drawn here and kept in the encrypted database, never logged.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, Borders, Widget};

use super::edit::Editor;
use super::onboarding::{PRODUCT, looks_like_address};
use super::text::{cut, display_clean};
use crate::focus::rules::{SetError, SetText, clean_address};
use crate::store::focus::{SavedRules, SavedSet};
use crate::store::{Store, StoreError};

const NOT_SAVED: &str = "Could not save that. Nothing was changed.";
const NOT_AN_ADDRESS: &str = "That is not an email address.";

/// What the screen must do after a key press.
#[derive(Debug, PartialEq, Eq)]
pub enum Outcome {
    Nothing,
    /// The rules changed: the focus list must be worked out again.
    Changed,
    /// Back to the Settings page.
    Close,
}

/// The fields of a set, in the order they are shown.
const FIELDS: [(&str, &str); 3] = [
    (
        "Words",
        "All of them must be in the email. Put a comma between them.",
    ),
    ("Only from", "One address, or empty for anyone."),
    (
        "But not",
        "Words that stop this set, with a comma between them. Can be empty.",
    ),
];

enum Mode {
    List,
    /// Asked whether to remove the rule under the cursor.
    Remove,
    Address {
        /// The address being changed; `None` for a new one.
        old: Option<String>,
        field: Editor,
    },
    Set {
        id: Option<i64>,
        fields: [Editor; 3],
        at: usize,
    },
}

enum Row<'a> {
    Address(&'a str),
    Set(&'a SavedSet),
}

pub struct FocusRules {
    rules: SavedRules,
    /// The rule the keyboard is on: the addresses, then the sets.
    cursor: usize,
    mode: Mode,
    message: Option<String>,
}

fn filled(text: &str) -> Editor {
    let mut field = Editor::line();
    field.set(text);
    field
}

/// The parts between commas, without the empty ones.
fn parts(field: &Editor) -> Vec<String> {
    let parts = field.text().split(',').map(str::trim);
    parts
        .filter(|p| !p.is_empty())
        .map(str::to_string)
        .collect()
}

/// A key for a text field. Keys that are not for text do nothing.
fn type_into(field: &mut Editor, key: KeyEvent) {
    let plain = !key
        .modifiers
        .intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    match key.code {
        KeyCode::Char(c) if plain => {
            field.insert(c);
        }
        KeyCode::Backspace => {
            field.backspace();
        }
        KeyCode::Delete => {
            field.delete();
        }
        KeyCode::Left => field.left(),
        KeyCode::Right => field.right(),
        KeyCode::Home => field.home(),
        KeyCode::End => field.end(),
        _ => {}
    }
}

/// One set on one line.
fn describe(set: &SetText) -> String {
    let mut out = set.words.join(" + ");
    if !set.address.is_empty() {
        out.push_str(&format!("  (only from {})", set.address));
    }
    if !set.blocked.is_empty() {
        out.push_str(&format!("  (but not {})", set.blocked.join(", ")));
    }
    out
}

impl FocusRules {
    pub fn open(store: &Store, account_id: i64) -> Result<Self, StoreError> {
        Ok(Self {
            rules: store.focus_rules(account_id)?,
            cursor: 0,
            mode: Mode::List,
            message: None,
        })
    }

    fn count(&self) -> usize {
        self.rules.addresses.len() + self.rules.sets.len()
    }

    fn row(&self) -> Option<Row<'_>> {
        let addresses = &self.rules.addresses;
        match addresses.get(self.cursor) {
            Some(address) => Some(Row::Address(address)),
            None => self
                .rules
                .sets
                .get(self.cursor.checked_sub(addresses.len())?)
                .map(Row::Set),
        }
    }

    /// Reads the rules again and puts the cursor on the one `is` names.
    fn reload(
        &mut self,
        store: &Store,
        account_id: i64,
        is: impl Fn(&Row<'_>) -> bool,
    ) -> Result<(), StoreError> {
        self.rules = store.focus_rules(account_id)?;
        let addresses = self.rules.addresses.iter().map(|a| Row::Address(a));
        let sets = self.rules.sets.iter().map(Row::Set);
        let found = addresses.chain(sets).position(|row| is(&row));
        self.cursor = found
            .unwrap_or(self.cursor)
            .min(self.count().saturating_sub(1));
        Ok(())
    }

    /// The outcome of a write. A failed one says so and logs no rule.
    fn finish(&mut self, result: Result<(), StoreError>) -> Outcome {
        match result {
            Ok(()) => Outcome::Changed,
            Err(error) => {
                log::error!("focus: could not save the rules: {error}");
                self.message = Some(NOT_SAVED.into());
                Outcome::Nothing
            }
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent, store: &Store, account_id: i64) -> Outcome {
        if key.kind == KeyEventKind::Release {
            return Outcome::Nothing;
        }
        self.message = None;
        // A held key repeating neither saves nor removes.
        let pressed = key.kind == KeyEventKind::Press;
        match &mut self.mode {
            Mode::List => return self.on_list_key(key),
            Mode::Remove => {
                self.mode = Mode::List;
                if pressed && matches!(key.code, KeyCode::Char('d') | KeyCode::Delete) {
                    return self.remove(store, account_id);
                }
                self.message = Some("Kept.".into());
            }
            Mode::Address { .. } | Mode::Set { .. } if key.code == KeyCode::Esc => {
                self.mode = Mode::List;
            }
            Mode::Address { .. } if key.code == KeyCode::Enter => {
                if pressed {
                    return self.save_address(store, account_id);
                }
            }
            Mode::Set { .. } if key.code == KeyCode::Enter => {
                if pressed {
                    return self.save_set(store, account_id);
                }
            }
            Mode::Address { field, .. } => type_into(field, key),
            Mode::Set { fields, at, .. } => match key.code {
                KeyCode::Tab | KeyCode::Down => *at = (*at + 1) % fields.len(),
                KeyCode::BackTab | KeyCode::Up => *at = (*at + fields.len() - 1) % fields.len(),
                _ => type_into(&mut fields[*at], key),
            },
        }
        Outcome::Nothing
    }

    fn on_list_key(&mut self, key: KeyEvent) -> Outcome {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Outcome::Close,
            KeyCode::Char('j') | KeyCode::Down => {
                self.cursor = (self.cursor + 1).min(self.count().saturating_sub(1));
            }
            KeyCode::Char('k') | KeyCode::Up => self.cursor = self.cursor.saturating_sub(1),
            KeyCode::Char('a') => {
                self.mode = Mode::Address {
                    old: None,
                    field: Editor::line(),
                };
            }
            KeyCode::Char('s') => {
                self.mode = Mode::Set {
                    id: None,
                    fields: [Editor::line(), Editor::line(), Editor::line()],
                    at: 0,
                };
            }
            KeyCode::Enter => {
                let mode = match self.row() {
                    Some(Row::Address(address)) => Mode::Address {
                        old: Some(address.to_string()),
                        field: filled(address),
                    },
                    Some(Row::Set(set)) => Mode::Set {
                        id: Some(set.id),
                        fields: [
                            filled(&set.text.words.join(", ")),
                            filled(&set.text.address),
                            filled(&set.text.blocked.join(", ")),
                        ],
                        at: 0,
                    },
                    None => return Outcome::Nothing,
                };
                self.mode = mode;
            }
            KeyCode::Char('d') | KeyCode::Delete if self.row().is_some() => {
                self.mode = Mode::Remove;
            }
            _ => {}
        }
        Outcome::Nothing
    }

    fn remove(&mut self, store: &Store, account_id: i64) -> Outcome {
        let removed = match self.row() {
            Some(Row::Address(address)) => store.focus_remove_address(account_id, address),
            Some(Row::Set(set)) => store.focus_remove_set(account_id, set.id),
            None => return Outcome::Nothing,
        };
        let result = removed.and_then(|()| self.reload(store, account_id, |_| false));
        self.finish(result)
    }

    /// Saves the typed address. What is wrong with it is said, and the text
    /// stays to be put right.
    fn save_address(&mut self, store: &Store, account_id: i64) -> Outcome {
        let Mode::Address { old, field } = &self.mode else {
            return Outcome::Nothing;
        };
        let new = clean_address(field.text());
        if !looks_like_address(&new) {
            self.message = Some(NOT_AN_ADDRESS.into());
            return Outcome::Nothing;
        }
        if old.as_ref() == Some(&new) {
            self.mode = Mode::List;
            return Outcome::Nothing;
        }
        if self.rules.addresses.contains(&new) {
            self.message = Some("That address is already in the list.".into());
            return Outcome::Nothing;
        }
        let saved = match old {
            Some(old) => store.focus_change_address(account_id, old, &new),
            None => store.focus_add_address(account_id, &new).map(|_| ()),
        };
        self.saved(
            saved,
            store,
            account_id,
            |row| matches!(row, Row::Address(a) if **a == *new),
        )
    }

    /// Saves the typed set, or says what is wrong with it.
    fn save_set(&mut self, store: &Store, account_id: i64) -> Outcome {
        let Mode::Set { id, fields, .. } = &self.mode else {
            return Outcome::Nothing;
        };
        let id = *id;
        let text = SetText {
            words: parts(&fields[0]),
            address: clean_address(fields[1].text()),
            blocked: parts(&fields[2]),
        };
        let wrong = if !text.address.is_empty() && !looks_like_address(&text.address) {
            Some(NOT_AN_ADDRESS.to_string())
        } else {
            match text.compile() {
                Ok(_) => None,
                Err(SetError::NoWords) if !text.address.is_empty() => Some(
                    "A set needs at least one word. To always show an address, add it with a."
                        .into(),
                ),
                Err(error) => Some(error.to_string()),
            }
        };
        if wrong.is_some() {
            self.message = wrong;
            return Outcome::Nothing;
        }
        match store.focus_save_set(account_id, id, &text) {
            Ok(Some(id)) => self.saved(
                Ok(()),
                store,
                account_id,
                |row| matches!(row, Row::Set(set) if set.id == id),
            ),
            Ok(None) => {
                let outcome = self.saved(Ok(()), store, account_id, |_| false);
                self.message = Some("That set was removed in another window.".into());
                outcome
            }
            Err(error) => self.finish(Err(error)),
        }
    }

    /// After a write: back to the list, on the saved rule. If the write
    /// failed, the typed text stays.
    fn saved(
        &mut self,
        result: Result<(), StoreError>,
        store: &Store,
        account_id: i64,
        is: impl Fn(&Row<'_>) -> bool,
    ) -> Outcome {
        let result = result.and_then(|()| self.reload(store, account_id, is));
        if result.is_ok() {
            self.mode = Mode::List;
        }
        self.finish(result)
    }

    // ---- drawing -------------------------------------------------------

    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        let block = Block::default()
            .borders(Borders::ALL)
            .title(format!("{PRODUCT}, focus rules"));
        let inside = block.inner(area);
        block.render(area, buf);
        if inside.width < 10 || inside.height < 4 {
            return;
        }
        // The last two lines: a message, and the keys.
        let foot = inside.y + inside.height - 1;
        let body = Rect::new(inside.x, inside.y, inside.width, inside.height - 2);
        let dim = Style::new().add_modifier(Modifier::DIM);
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let keys = match &self.mode {
            Mode::List | Mode::Remove => {
                "a add address  s add set  Enter edit  d remove  Esc back to Settings"
            }
            Mode::Address { .. } => "Enter save  Esc cancel",
            Mode::Set { .. } => "Tab next field  Enter save  Esc cancel",
        };
        line(buf, inside, foot, keys, dim);
        let message = match &self.mode {
            Mode::Remove => Some("Remove this rule? Press d again to remove it, Esc to keep it."),
            _ => self.message.as_deref(),
        };
        if let Some(message) = message {
            line(buf, inside, foot - 1, message, bold);
        }
        match &self.mode {
            Mode::List | Mode::Remove => self.draw_list(body, buf),
            Mode::Address { old, field } => {
                let title = if old.is_some() {
                    "Change the address"
                } else {
                    "New address"
                };
                line(buf, body, body.y, title, bold);
                let help = "Mail from this address always shows in the focus view.";
                line(buf, body, body.y + 1, help, dim);
                draw_field(field, body, body.y + 3, true, buf);
            }
            Mode::Set { id, fields, at } => {
                let title = if id.is_some() {
                    "Change the set"
                } else {
                    "New set"
                };
                line(buf, body, body.y, title, bold);
                // Four lines a field; on a low screen only the current one.
                let all = usize::from(body.height) >= 2 + 4 * FIELDS.len();
                let mut y = body.y + 2;
                for (i, ((name, help), field)) in FIELDS.iter().zip(fields).enumerate() {
                    if !all && i != *at {
                        continue;
                    }
                    let style = if i == *at { bold } else { Style::new() };
                    line(buf, body, y, name, style);
                    line(buf, body, y + 1, &format!("  {help}"), dim);
                    draw_field(field, body, y + 2, i == *at, buf);
                    y += 4;
                }
            }
        }
    }

    fn draw_list(&self, body: Rect, buf: &mut Buffer) {
        let dim = Style::new().add_modifier(Modifier::DIM);
        let bold = Style::new().add_modifier(Modifier::BOLD);
        let selected = Style::new().bg(Color::Blue).fg(Color::White);
        let mut lines: Vec<(String, Style)> = Vec::new();
        let mut cursor_line = 0;
        let mut rule = |lines: &mut Vec<(String, Style)>, at: usize, text: &str| {
            if at == self.cursor {
                cursor_line = lines.len();
            }
            let style = if at == self.cursor {
                selected
            } else {
                Style::new()
            };
            lines.push((format!("  {text}"), style));
        };
        lines.push(("Addresses: their mail always shows".into(), bold));
        for (at, address) in self.rules.addresses.iter().enumerate() {
            rule(&mut lines, at, address);
        }
        if self.rules.addresses.is_empty() {
            lines.push(("  none yet, press a".into(), dim));
        }
        lines.push((String::new(), dim));
        lines.push(("Sets: mail shows when all of one set matches".into(), bold));
        for (at, set) in self.rules.sets.iter().enumerate() {
            let at = at + self.rules.addresses.len();
            rule(&mut lines, at, &describe(&set.text));
        }
        if self.rules.sets.is_empty() {
            lines.push(("  none yet, press s".into(), dim));
        }
        let skip = (cursor_line + 1).saturating_sub(usize::from(body.height));
        for (y, (text, style)) in (body.y..body.y + body.height).zip(lines.iter().skip(skip)) {
            line(buf, body, y, text, *style);
        }
    }
}

/// One line of text, cleaned and cut, if it is inside `area`.
fn line(buf: &mut Buffer, area: Rect, y: u16, text: &str, style: Style) {
    if y < area.y || y >= area.y + area.height {
        return;
    }
    let room = usize::from(area.width).saturating_sub(2);
    let text = cut(&display_clean(text), room);
    buf.set_stringn(area.x + 1, y, text, room, style);
}

fn draw_field(field: &Editor, area: Rect, y: u16, focused: bool, buf: &mut Buffer) {
    if y >= area.y + area.height || area.width < 6 {
        return;
    }
    buf.set_stringn(area.x + 1, y, ">", 1, Style::new());
    let room = Rect::new(area.x + 3, y, area.width - 4, 1);
    field.render(room, buf, focused, &mut 0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::key_from_passphrase;

    struct World {
        store: Store,
        account: i64,
        page: FocusRules,
    }

    fn world(name: &str) -> World {
        let dir = std::env::temp_dir().join(format!("tg-rules-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = key_from_passphrase("test").unwrap();
        let store = Store::open(&dir.join("mail.db"), &key).unwrap();
        let account = store.add_account("me@example.test").unwrap();
        let page = FocusRules::open(&store, account).unwrap();
        World {
            store,
            account,
            page,
        }
    }

    impl World {
        fn press(&mut self, code: KeyCode) -> Outcome {
            let key = KeyEvent::new(code, KeyModifiers::NONE);
            self.page.handle_key(key, &self.store, self.account)
        }

        fn typed(&mut self, text: &str) {
            for c in text.chars() {
                self.press(KeyCode::Char(c));
            }
        }

        fn rules(&self) -> SavedRules {
            self.store.focus_rules(self.account).unwrap()
        }

        fn screen(&self) -> String {
            draw(&self.page, 90, 24)
        }
    }

    fn draw(page: &FocusRules, width: u16, height: u16) -> String {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        page.render(area, &mut buf);
        (0..height)
            .map(|y| (0..width).map(|x| buf[(x, y)].symbol()).collect::<String>())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[test]
    fn focus_rules_an_address_is_added_changed_and_removed() {
        let mut w = world("address");
        assert!(w.screen().contains("none yet, press a"));
        w.press(KeyCode::Char('a'));
        w.typed("Sara@Example.test");
        assert_eq!(w.press(KeyCode::Enter), Outcome::Changed);
        assert_eq!(w.rules().addresses, ["sara@example.test"]);
        assert!(w.screen().contains("sara@example.test"));

        w.press(KeyCode::Enter);
        w.press(KeyCode::Home);
        w.typed("x");
        assert_eq!(w.press(KeyCode::Enter), Outcome::Changed);
        assert_eq!(w.rules().addresses, ["xsara@example.test"]);

        // Removing asks first, and any other key keeps it.
        w.press(KeyCode::Char('d'));
        assert!(w.screen().contains("Remove this rule?"));
        assert_eq!(w.press(KeyCode::Esc), Outcome::Nothing);
        assert_eq!(w.rules().addresses.len(), 1);
        w.press(KeyCode::Char('d'));
        assert_eq!(w.press(KeyCode::Char('d')), Outcome::Changed);
        assert!(w.rules().is_empty());
        assert_eq!(w.press(KeyCode::Char('d')), Outcome::Nothing);
        assert_eq!(w.press(KeyCode::Esc), Outcome::Close);
    }

    #[test]
    fn focus_rules_a_wrong_or_repeated_address_is_refused_and_stays_typed() {
        let mut w = world("wrong");
        w.press(KeyCode::Char('a'));
        w.typed("sara");
        assert_eq!(w.press(KeyCode::Enter), Outcome::Nothing);
        assert!(w.screen().contains(NOT_AN_ADDRESS));
        w.typed("@example.test");
        assert_eq!(w.press(KeyCode::Enter), Outcome::Changed);
        w.press(KeyCode::Char('a'));
        w.typed("SARA@example.test");
        assert_eq!(w.press(KeyCode::Enter), Outcome::Nothing);
        assert!(w.screen().contains("already in the list"));
        assert_eq!(w.rules().addresses.len(), 1);
    }

    #[test]
    fn focus_rules_a_set_is_added_changed_and_removed() {
        let mut w = world("set");
        w.press(KeyCode::Char('s'));
        w.typed("run failed, main,, ");
        w.press(KeyCode::Tab);
        w.typed("bot@example.test");
        w.press(KeyCode::Down);
        w.typed("webinar, big sale");
        assert_eq!(w.press(KeyCode::Enter), Outcome::Changed);
        let set = w.rules().sets.remove(0).text;
        assert_eq!(set.words, ["run failed", "main"]);
        assert_eq!(set.address, "bot@example.test");
        assert_eq!(set.blocked, ["webinar", "big sale"]);
        let shown = "run failed + main  (only from bot@example.test)  (but not webinar, big sale)";
        assert!(w.screen().contains(shown), "{}", w.screen());

        // Editing starts from what was saved. The address goes away.
        w.press(KeyCode::Enter);
        w.typed(", docs");
        w.press(KeyCode::Tab);
        for _ in 0.."bot@example.test".len() {
            w.press(KeyCode::Backspace);
        }
        assert_eq!(w.press(KeyCode::Enter), Outcome::Changed);
        let set = w.rules().sets.remove(0).text;
        assert_eq!(set.words, ["run failed", "main", "docs"]);
        assert!(set.address.is_empty() && set.blocked.len() == 2);

        w.press(KeyCode::Char('d'));
        assert_eq!(w.press(KeyCode::Delete), Outcome::Changed);
        assert!(w.rules().is_empty());
    }

    #[test]
    fn focus_rules_a_set_without_words_says_so_and_saves_nothing() {
        let mut w = world("nowords");
        w.press(KeyCode::Char('s'));
        assert_eq!(w.press(KeyCode::Enter), Outcome::Nothing);
        assert!(w.screen().contains("A set needs at least one word."));
        w.press(KeyCode::Tab);
        w.typed("sara@example.test");
        w.press(KeyCode::Enter);
        assert!(w.screen().contains("To always show an address"));
        w.press(KeyCode::BackTab);
        w.typed("ok, !!");
        w.press(KeyCode::Enter);
        assert!(w.screen().contains("at least one letter or digit"));
        assert!(w.rules().is_empty());
        // Esc leaves the form, not the page.
        assert_eq!(w.press(KeyCode::Esc), Outcome::Nothing);
        assert!(w.screen().contains("none yet, press s"));
    }

    #[test]
    fn focus_rules_a_set_removed_elsewhere_is_said() {
        let mut w = world("gone");
        w.press(KeyCode::Char('s'));
        w.typed("invoice");
        w.press(KeyCode::Enter);
        w.press(KeyCode::Enter);
        let id = w.rules().sets[0].id;
        w.store.focus_remove_set(w.account, id).unwrap();
        w.typed(", more");
        assert_eq!(w.press(KeyCode::Enter), Outcome::Changed);
        assert!(w.screen().contains("removed in another window"));
        assert!(w.rules().is_empty());
    }

    #[test]
    fn focus_rules_the_cursor_stays_on_screen_and_small_screens_do_not_crash() {
        let mut w = world("many");
        for i in 0..40 {
            let set = SetText {
                words: vec![format!("word{i:02}")],
                ..SetText::default()
            };
            w.store.focus_save_set(w.account, None, &set).unwrap();
        }
        w.page = FocusRules::open(&w.store, w.account).unwrap();
        for _ in 0..50 {
            w.press(KeyCode::Down);
        }
        assert!(w.screen().contains("word39"));
        assert!(!w.screen().contains("word00"));
        for form in [KeyCode::Esc, KeyCode::Enter, KeyCode::Tab, KeyCode::Tab] {
            if form != KeyCode::Esc {
                w.press(form);
            }
            for (width, height) in [(0, 0), (1, 1), (5, 5), (12, 6), (40, 10), (200, 60)] {
                draw(&w.page, width, height);
            }
        }
        assert!(
            draw(&w.page, 80, 10).contains("But not"),
            "a low screen shows the field in use"
        );
    }

    #[test]
    fn focus_rules_a_held_key_neither_saves_nor_removes() {
        let mut w = world("held");
        w.press(KeyCode::Char('a'));
        w.typed("sara@example.test");
        let held = |code| KeyEvent::new_with_kind(code, KeyModifiers::NONE, KeyEventKind::Repeat);
        w.page.handle_key(held(KeyCode::Enter), &w.store, w.account);
        assert!(w.rules().is_empty());
        w.press(KeyCode::Enter);
        w.press(KeyCode::Char('d'));
        w.page
            .handle_key(held(KeyCode::Char('d')), &w.store, w.account);
        assert_eq!(w.rules().addresses.len(), 1);
    }
}
