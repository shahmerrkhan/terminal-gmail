//! The Drafts and Outbox screen (step 19): every message that has not yet
//! reached Gmail, with its state in plain words and the keys that apply to it.
//! Addresses and subjects are the person's own text but are cleaned before
//! drawing and never logged.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::text::{cut, display_clean};
use crate::smtp::Word;
use crate::store::outbox::{Row_, State};
use crate::store::{Store, StoreError};

const SELECTED: Style = Style::new().add_modifier(Modifier::REVERSED);
const WARN: Style = Style::new().fg(Color::Yellow);
const DIM: Style = Style::new().fg(Color::DarkGray);

const SHOWN: [State; 9] = [
    State::Draft,
    State::Queued,
    State::Sending,
    State::Unsure,
    State::MaybeSent,
    State::Held,
    State::Failed,
    State::Sent,
    State::Discarded,
];

/// What a key did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Nothing,
    Close,
    /// Open this draft in the compose screen.
    Edit(i64),
    /// Something was changed that the sender should look at now.
    Wake,
}

pub struct OutboxScreen {
    rows: Vec<Row_>,
    cursor: usize,
    notice: Option<String>,
    /// A second press is needed (send again may make a duplicate).
    confirm: Option<i64>,
}

/// The state in the person's words.
pub fn state_words(row: &Row_, now: i64) -> String {
    match row.state {
        State::Draft => "Draft".into(),
        State::Queued if row.send_after.is_some_and(|at| at > now) => {
            format!(
                "Sending in {} s (u: undo)",
                row.send_after.unwrap_or(now) - now
            )
        }
        State::Queued if row.error_word == Word::Offline.as_str() => "Waiting for internet".into(),
        State::Queued if row.attempts > 0 => "Will try again soon".into(),
        State::Queued => "Waiting to send".into(),
        State::Sending => "Sending...".into(),
        State::Unsure => "Checking whether Gmail has it...".into(),
        State::MaybeSent => {
            "Possibly sent: check Gmail Sent (s: send again, m: mark as sent, e: edit)".into()
        }
        State::Held => "Held, it waited over an hour (s: send now, x: delete, e: edit)".into(),
        State::Failed => format!(
            "Needs your attention: {} (e: edit)",
            Word::from_word(&row.error_word).map_or("it was not sent", Word::sentence)
        ),
        State::Sent => "Sent".into(),
        State::Discarded => "Deleted (Enter: restore)".into(),
    }
}

impl OutboxScreen {
    pub fn open(store: &Store, account: i64) -> Result<Self, StoreError> {
        let mut screen = Self {
            rows: Vec::new(),
            cursor: 0,
            notice: None,
            confirm: None,
        };
        screen.reload(store, account)?;
        Ok(screen)
    }

    pub fn reload(&mut self, store: &Store, account: i64) -> Result<(), StoreError> {
        let mut rows = store.outbox_list(account, &SHOWN)?;
        rows.reverse(); // newest first
        self.rows = rows;
        self.cursor = self.cursor.min(self.rows.len().saturating_sub(1));
        Ok(())
    }

    pub fn rows(&self) -> &[Row_] {
        &self.rows
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    fn current(&self) -> Option<&Row_> {
        self.rows.get(self.cursor)
    }

    pub fn on_key(&mut self, key: KeyEvent, store: &Store, account: i64, now: i64) -> Outcome {
        if key.kind == KeyEventKind::Release {
            return Outcome::Nothing;
        }
        if key.modifiers.contains(KeyModifiers::CONTROL) {
            return Outcome::Nothing;
        }
        self.notice = None;
        let confirmed = self.confirm.take();
        let outcome = match key.code {
            KeyCode::Esc | KeyCode::Char('q') => return Outcome::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                self.cursor = self.cursor.saturating_sub(1);
                Outcome::Nothing
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.cursor = (self.cursor + 1).min(self.rows.len().saturating_sub(1));
                Outcome::Nothing
            }
            KeyCode::Enter => self.open_current(store, now),
            KeyCode::Char(c) => self.act(c, confirmed, store, now),
            _ => Outcome::Nothing,
        };
        if let Err(error) = self.reload(store, account) {
            log::error!("outbox screen: {error}");
        }
        outcome
    }

    fn open_current(&mut self, store: &Store, now: i64) -> Outcome {
        let Some(row) = self.current() else {
            return Outcome::Nothing;
        };
        let id = row.id;
        match row.state {
            State::Draft => Outcome::Edit(id),
            State::Discarded => {
                self.notice = Some(
                    if store.outbox_restore(id, now).unwrap_or(false) {
                        "Restored as a draft."
                    } else {
                        "Could not restore it."
                    }
                    .into(),
                );
                Outcome::Nothing
            }
            State::Failed | State::Held | State::MaybeSent => {
                if store.outbox_edit_again(id, now).unwrap_or(false) {
                    Outcome::Edit(id)
                } else {
                    Outcome::Nothing
                }
            }
            _ => {
                self.notice = Some("Nothing to open: it is on its way.".into());
                Outcome::Nothing
            }
        }
    }

    fn act(&mut self, key: char, confirmed: Option<i64>, store: &Store, now: i64) -> Outcome {
        let Some(row) = self.current() else {
            return Outcome::Nothing;
        };
        let (id, state) = (row.id, row.state);
        match (key, state) {
            ('u', State::Queued) => {
                self.notice = Some(
                    if store.outbox_undo(id, now).unwrap_or(false) {
                        "Taken back. It is a draft again."
                    } else {
                        "Already sending, too late to undo."
                    }
                    .into(),
                );
            }
            ('u', _) => self.notice = Some("Only a message waiting to send can be undone.".into()),
            (
                'x',
                State::Draft | State::Queued | State::Held | State::Failed | State::MaybeSent,
            ) => {
                let done = store.outbox_discard(id, now).unwrap_or(false);
                self.notice = Some(
                    if done {
                        "Deleted. It is kept for 14 days (Enter on it restores it)."
                    } else {
                        "Too late: it is already being sent."
                    }
                    .into(),
                );
            }
            ('R', State::Discarded) => return self.open_current(store, now),
            ('e', State::Failed | State::Held | State::MaybeSent) => {
                return self.open_current(store, now);
            }
            ('s', State::Held) => {
                if store.outbox_send_again(id, now).unwrap_or(false) {
                    self.notice = Some("Sending now.".into());
                    return Outcome::Wake;
                }
            }
            ('s', State::MaybeSent) => {
                if confirmed == Some(id) {
                    if store.outbox_send_again(id, now).unwrap_or(false) {
                        self.notice = Some("Sending again.".into());
                        return Outcome::Wake;
                    }
                } else {
                    self.confirm = Some(id);
                    self.notice = Some(
                        "If Gmail did send it, this makes a duplicate. Press s again to send it again."
                            .into(),
                    );
                }
            }
            ('m', State::MaybeSent)
                if store.outbox_mark_sent_by_person(id, now).unwrap_or(false) =>
            {
                self.notice = Some("Marked as sent.".into());
            }
            _ => {}
        }
        Outcome::Nothing
    }

    pub fn render(&self, area: Rect, buf: &mut Buffer, now: i64) {
        let w = usize::from(area.width);
        if area.height < 3 {
            return;
        }
        buf.set_stringn(
            area.x,
            area.y,
            cut(" Drafts and Outbox", w),
            w,
            Style::default().add_modifier(Modifier::BOLD),
        );
        let rows = usize::from(area.height - 2);
        let top = if self.cursor >= rows {
            self.cursor + 1 - rows
        } else {
            0
        };
        if self.rows.is_empty() {
            buf.set_stringn(area.x, area.y + 1, " Nothing here.", w, DIM);
        }
        for (i, row) in self.rows.iter().skip(top).take(rows).enumerate() {
            let to = display_clean(row.draft.to_list.trim());
            let subject = display_clean(row.draft.subject.trim());
            let who = if to.is_empty() { "(no recipient)" } else { &to };
            let what = if subject.is_empty() {
                "(no subject)"
            } else {
                &subject
            };
            let line = format!(" {} | {} | {}", state_words(row, now), who, what);
            let style = if top + i == self.cursor {
                SELECTED
            } else if matches!(row.state, State::Failed | State::Held | State::MaybeSent) {
                WARN
            } else if matches!(row.state, State::Sent | State::Discarded) {
                DIM
            } else {
                Style::default()
            };
            buf.set_style(
                Rect::new(area.x, area.y + 1 + i as u16, area.width, 1),
                style,
            );
            buf.set_stringn(area.x, area.y + 1 + i as u16, cut(&line, w), w, style);
        }
        let help = self.notice.clone().unwrap_or_else(|| {
            "Enter: open  u: undo  x: delete  s: send now/again  m: mark sent  e: edit  Esc: back"
                .to_string()
        });
        buf.set_stringn(
            area.x,
            area.y + area.height - 1,
            cut(&format!(" {help}"), w),
            w,
            DIM,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::key_from_passphrase;
    use crate::store::outbox::{Draft, UNDO_SECS};
    use std::path::PathBuf;

    struct Env {
        dir: PathBuf,
        store: Store,
        account: i64,
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn env(name: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("tg-outboxui-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap();
        let account = store.add_account("me@gmail.com").unwrap();
        Env {
            dir,
            store,
            account,
        }
    }

    fn key(screen: &mut OutboxScreen, e: &Env, c: KeyCode, now: i64) -> Outcome {
        screen.on_key(
            KeyEvent::new(c, KeyModifiers::NONE),
            &e.store,
            e.account,
            now,
        )
    }

    fn queued(e: &Env, now: i64) -> i64 {
        let id = e
            .store
            .outbox_create(
                e.account,
                &Draft {
                    to_list: "a@example.test".into(),
                    subject: "S".into(),
                    ..Draft::blank()
                },
                now,
            )
            .unwrap();
        e.store
            .outbox_queue(id, "<a@x>", "D", b"RAW", now, UNDO_SECS)
            .unwrap()
            .unwrap();
        id
    }

    #[test]
    fn outbox_screen_undo_works_on_a_queued_row_and_says_when_it_is_too_late() {
        let e = env("undo");
        let id = queued(&e, 1000);
        let mut s = OutboxScreen::open(&e.store, e.account).unwrap();
        assert!(state_words(&s.rows()[0], 1003).starts_with("Sending in 7 s"));
        key(&mut s, &e, KeyCode::Char('u'), 1003);
        assert_eq!(s.notice(), Some("Taken back. It is a draft again."));
        assert_eq!(e.store.outbox_state(id).unwrap(), Some(State::Draft));
        // Queue again and press u after the window: too late.
        let id2 = queued(&e, 2000);
        let mut s = OutboxScreen::open(&e.store, e.account).unwrap();
        key(&mut s, &e, KeyCode::Char('u'), 2000 + UNDO_SECS);
        assert_eq!(s.notice(), Some("Already sending, too late to undo."));
        assert_eq!(e.store.outbox_state(id2).unwrap(), Some(State::Queued));
    }

    #[test]
    fn outbox_screen_a_held_message_can_be_sent_now_deleted_or_edited() {
        let e = env("held");
        let id = queued(&e, 1000);
        e.store
            .outbox_hold_stale(e.account, 1000 + 5000, 3600)
            .unwrap();
        let mut s = OutboxScreen::open(&e.store, e.account).unwrap();
        assert!(state_words(&s.rows()[0], 6000).starts_with("Held"));
        assert_eq!(key(&mut s, &e, KeyCode::Char('s'), 6000), Outcome::Wake);
        assert_eq!(e.store.outbox_state(id).unwrap(), Some(State::Queued));
        // Edit another held one.
        let id2 = queued(&e, 7000);
        e.store
            .outbox_hold_stale(e.account, 7000 + 5000, 3600)
            .unwrap();
        let mut s = OutboxScreen::open(&e.store, e.account).unwrap();
        assert_eq!(
            key(&mut s, &e, KeyCode::Char('e'), 12000),
            Outcome::Edit(id2)
        );
        assert_eq!(e.store.outbox_state(id2).unwrap(), Some(State::Draft));
    }

    #[test]
    fn outbox_screen_possibly_sent_needs_a_second_press_to_send_again() {
        let e = env("maybe");
        let id = queued(&e, 1000);
        e.store.outbox_claim_next(e.account, 1100).unwrap().unwrap();
        e.store.outbox_mark_unsure(id, 1101).unwrap();
        e.store.outbox_mark_maybe_sent(id, 1300).unwrap();
        let mut s = OutboxScreen::open(&e.store, e.account).unwrap();
        assert!(state_words(&s.rows()[0], 1400).starts_with("Possibly sent"));
        assert_eq!(key(&mut s, &e, KeyCode::Char('s'), 1400), Outcome::Nothing);
        assert!(s.notice().unwrap().contains("duplicate"));
        assert_eq!(e.store.outbox_state(id).unwrap(), Some(State::MaybeSent));
        // Any other key in between cancels the confirmation.
        key(&mut s, &e, KeyCode::Down, 1400);
        assert_eq!(key(&mut s, &e, KeyCode::Char('s'), 1400), Outcome::Nothing);
        assert_eq!(key(&mut s, &e, KeyCode::Char('s'), 1400), Outcome::Wake);
        assert_eq!(e.store.outbox_state(id).unwrap(), Some(State::Queued));
        // "Mark as sent" is its own key.
        e.store.outbox_claim_next(e.account, 1500).unwrap().unwrap();
        e.store.outbox_mark_sent(id, 1501).unwrap();
        let id2 = queued(&e, 2000);
        e.store.outbox_claim_next(e.account, 2100).unwrap().unwrap();
        e.store.outbox_mark_unsure(id2, 2101).unwrap();
        e.store.outbox_mark_maybe_sent(id2, 2300).unwrap();
        let mut s = OutboxScreen::open(&e.store, e.account).unwrap();
        key(&mut s, &e, KeyCode::Char('m'), 2400);
        assert_eq!(e.store.outbox_state(id2).unwrap(), Some(State::Sent));
    }

    #[test]
    fn outbox_screen_a_deleted_draft_can_be_restored_and_a_draft_opens() {
        let e = env("restore");
        let id = e
            .store
            .outbox_create(e.account, &Draft::blank(), 1000)
            .unwrap();
        let mut s = OutboxScreen::open(&e.store, e.account).unwrap();
        key(&mut s, &e, KeyCode::Char('x'), 1001);
        assert_eq!(e.store.outbox_state(id).unwrap(), Some(State::Discarded));
        assert_eq!(key(&mut s, &e, KeyCode::Enter, 1002), Outcome::Nothing);
        assert_eq!(e.store.outbox_state(id).unwrap(), Some(State::Draft));
        assert_eq!(key(&mut s, &e, KeyCode::Enter, 1003), Outcome::Edit(id));
        assert_eq!(key(&mut s, &e, KeyCode::Esc, 1004), Outcome::Close);
    }

    #[test]
    fn outbox_screen_failed_rows_say_why_in_our_words_and_drawing_does_not_panic() {
        let e = env("failed");
        let id = queued(&e, 1000);
        e.store.outbox_claim_next(e.account, 1100).unwrap().unwrap();
        e.store.outbox_fail(id, 1101, "bad-address").unwrap();
        let s = OutboxScreen::open(&e.store, e.account).unwrap();
        let words = state_words(&s.rows()[0], 1200);
        assert!(
            words.contains("Gmail refused one of the addresses"),
            "{words}"
        );
        for (w, h) in [(10, 2), (40, 5), (120, 30)] {
            let area = Rect::new(0, 0, w, h);
            let mut buf = Buffer::empty(area);
            s.render(area, &mut buf, 1200);
        }
    }
}
