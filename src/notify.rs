//! Desktop popups for new mail in the focus view. Sender and subject are
//! private like all mail: they go to the popup and nowhere else, never to a
//! log.

use std::collections::HashSet;

use crate::focus::engine::{Engine, Stop};
use crate::focus::{split_sender, stored_address};
use crate::store::{Store, StoreError};

/// Characters shown of a sender and of a subject.
const TITLE_CHARS: usize = 80;
const BODY_CHARS: usize = 160;

/// How far Gmail's clock may be behind this computer's.
const CLOCK_SLACK: i64 = 5 * 60;

/// What one popup says. No `Debug`: it holds mail text.
#[derive(Clone, PartialEq, Eq)]
pub struct Popup {
    pub title: String,
    pub body: String,
}

/// Says which mail is new since it started. It remembers IDs in memory only.
pub struct Picker {
    engine: Engine,
    account_id: i64,
    since: i64,
    /// Stored at the start, or already in a popup.
    done: HashSet<u64>,
    /// In the focus view at the last look.
    shown: HashSet<u64>,
}

impl Picker {
    /// Everything stored now is old.
    pub fn start(store: &Store, account_id: i64, now: i64) -> Result<Self, StoreError> {
        Ok(Self {
            engine: Engine::default(),
            account_id,
            since: now - CLOCK_SLACK,
            done: store.stored_ids(account_id)?.into_keys().collect(),
            shown: HashSet::new(),
        })
    }

    /// The popup for what became new since the last call. `store` must be a
    /// connection of its own: the engine only sees what others wrote.
    pub fn pick(&mut self, store: &Store, now: i64) -> Result<Option<Popup>, StoreError> {
        match self.engine.look(store, self.account_id, now, &|_, _| true) {
            Ok(Some(found)) => self.shown = found.shown,
            Ok(None) => return Ok(None),
            Err(Stop::Store(error)) => return Err(error),
            Err(Stop::Quit) => return Ok(None),
        }
        let own = store.focus_own_address(self.account_id)?;
        let mut new = store.focus_unread(self.account_id)?;
        new.retain(|m| {
            m.date >= self.since
                && !m.sent
                && self.shown.contains(&m.gm_msgid)
                && !self.done.contains(&m.gm_msgid)
                && stored_address(&m.from) != own
        });
        self.done.extend(new.iter().map(|m| m.gm_msgid));
        Ok(match new.as_slice() {
            [] => None,
            [one] => {
                let (name, address) = split_sender(&one.from);
                let mut title = plain(name.trim().trim_matches('"'), TITLE_CHARS);
                if title.is_empty() {
                    title = plain(address, TITLE_CHARS);
                }
                Some(Popup {
                    title,
                    body: plain(&one.subject, BODY_CHARS),
                })
            }
            many => Some(Popup {
                title: "tgm".into(),
                body: format!("{} new emails", many.len()),
            }),
        })
    }
}

/// One line without control or direction-changing characters, cut to `max`.
fn plain(text: &str, max: usize) -> String {
    let turns = |c| matches!(c, '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}');
    let spaced: String = text
        .chars()
        .map(|c| if c.is_whitespace() { ' ' } else { c })
        .filter(|&c| !c.is_control() && !turns(c))
        .collect();
    let line = spaced.split_whitespace().collect::<Vec<_>>().join(" ");
    if line.chars().count() <= max {
        return line;
    }
    let mut cut: String = line.chars().take(max - 1).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::key_from_passphrase;
    use crate::store::messages::{NewMessage, flag};

    const NOW: i64 = 1_800_000_000;

    struct World {
        dir: std::path::PathBuf,
        writer: Store,
        reader: Store,
        account: i64,
    }

    impl World {
        fn new(name: &str) -> World {
            let dir = std::env::temp_dir().join(format!("tg-notify-{name}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let key = key_from_passphrase("test").unwrap();
            let writer = Store::open(&dir.join("mail.db"), &key).unwrap();
            let account = writer.add_account("me@example.test").unwrap();
            writer
                .focus_add_address(account, "sara@example.test")
                .unwrap();
            writer
                .focus_add_address(account, "me@example.test")
                .unwrap();
            let reader = Store::open_reader(&dir.join("mail.db"), &key).unwrap();
            World {
                dir,
                writer,
                reader,
                account,
            }
        }

        fn save(&self, mails: &[NewMessage]) {
            self.writer.save_batch(self.account, mails).unwrap();
        }
    }

    impl Drop for World {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn mail(id: u64, from: &str) -> NewMessage {
        NewMessage {
            gm_msgid: id,
            gm_thrid: id,
            labels: "\\\\Inbox".into(),
            subject: format!("subject {id}"),
            from_addr: from.into(),
            internal_date: Some(NOW + 10),
            body_state: crate::store::messages::body_state::COMPLETE,
            ..NewMessage::default()
        }
    }

    const SARA: &str = "Sara <sara@example.test>";

    #[test]
    fn notify_old_read_other_and_own_mail_give_nothing() {
        let w = World::new("nothing");
        w.save(&[mail(1, SARA)]);
        let mut picker = Picker::start(&w.reader, w.account, NOW).unwrap();
        let read = NewMessage {
            flags: flag::SEEN,
            ..mail(2, SARA)
        };
        let downloaded_late = NewMessage {
            internal_date: Some(NOW - 86_400),
            ..mail(3, SARA)
        };
        let other = mail(4, "news@example.test");
        let own = mail(5, "Me <me@example.test>");
        w.save(&[read, downloaded_late, other, own]);
        assert!(picker.pick(&w.reader, NOW + 20).unwrap().is_none());
    }

    #[test]
    fn notify_one_email_gives_one_popup_once() {
        let w = World::new("once");
        let mut picker = Picker::start(&w.reader, w.account, NOW).unwrap();
        w.save(&[mail(1, SARA)]);
        let popup = picker.pick(&w.reader, NOW + 20).unwrap().unwrap();
        assert_eq!(
            (popup.title.as_str(), popup.body.as_str()),
            ("Sara", "subject 1")
        );
        w.save(&[mail(1, SARA)]);
        assert!(picker.pick(&w.reader, NOW + 30).unwrap().is_none());
    }

    #[test]
    fn notify_five_give_one_summary() {
        let w = World::new("five");
        let mut picker = Picker::start(&w.reader, w.account, NOW).unwrap();
        let five: Vec<_> = (1..=5).map(|id| mail(id, SARA)).collect();
        w.save(&five);
        let popup = picker.pick(&w.reader, NOW + 20).unwrap().unwrap();
        assert_eq!(popup.body, "5 new emails");
    }

    #[test]
    fn notify_popup_text_is_one_plain_line() {
        assert_eq!(plain("a\u{1b}[31m\r\nb\u{202e}c", 80), "a[31m bc");
        assert_eq!(plain("abcdef", 4), "abc…");
    }
}
