//! The focus view's rules, as the owner typed them. They are private like
//! mail: never log them, only counts and errors.

use rusqlite::{Transaction, TransactionBehavior, params};

use super::conversation::is_inbox;
use super::messages::gmail_id_from_i64;
use super::{Store, StoreError};
use crate::focus::rules::{Rules, SetText, clean_address};

/// One saved set.
#[derive(Clone, PartialEq, Eq)]
pub struct SavedSet {
    pub id: i64,
    pub text: SetText,
}

/// All of an account's rules. Sets are in the order they were added.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct SavedRules {
    pub addresses: Vec<String>,
    pub sets: Vec<SavedSet>,
}

impl SavedRules {
    pub fn is_empty(&self) -> bool {
        self.addresses.is_empty() && self.sets.is_empty()
    }

    /// The rules ready to decide with, and for each of [`Rules::sets`] its
    /// place in `self.sets`. A set that can't be made matches nothing (the
    /// rules page never saves one).
    pub fn compile(&self) -> (Rules, Vec<usize>) {
        let mut rules = Rules::default();
        for address in &self.addresses {
            rules.add_gold(address);
        }
        let mut places = Vec::new();
        for (at, set) in self.sets.iter().enumerate() {
            if let Ok(made) = set.text.compile() {
                rules.sets.push(made);
                places.push(at);
            }
        }
        (rules, places)
    }
}

/// One email in the inbox, without its text.
#[derive(Clone)]
pub struct InboxMail {
    pub gm_msgid: u64,
    pub gm_thrid: u64,
    pub body_state: i64,
    /// Not fully stored, and nothing of its text is.
    pub body_empty: bool,
    /// As stored: `Name <address>`.
    pub from: String,
}

impl Store {
    /// Every email shown in the inbox, newest first.
    pub fn focus_inbox(&self, account_id: i64) -> Result<Vec<InboxMail>, StoreError> {
        // The conversation row says which conversations have inbox mail; the
        // labels say which of their emails it is. Everything comes from the
        // index, which has no mail text; only an email that is not fully
        // stored is looked up to see if its text has come.
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.gm_msgid, m.gm_thrid, m.body_state,
                    CASE WHEN m.body_state = 1 THEN 0 ELSE
                        (SELECT b.body_text = '' AND b.body_html = '' FROM messages b
                          WHERE b.account_id = m.account_id AND b.gm_msgid = m.gm_msgid) END,
                    m.from_addr, m.labels
               FROM threads t
               JOIN messages m INDEXED BY messages_for_threads
                 ON m.account_id = t.account_id AND m.gm_thrid = t.gm_thrid
              WHERE t.account_id = ?1 AND t.in_inbox = 1 AND m.removed_at IS NULL
                AND m.pending_trashed = 0 AND m.pending_archived = 0
              ORDER BY coalesce(m.internal_date, 0) DESC, m.gm_msgid DESC",
        )?;
        let rows = stmt.query_map([account_id], |row| {
            let labels: String = row.get(5)?;
            let ids = (
                gmail_id_from_i64(row.get(0)?),
                gmail_id_from_i64(row.get(1)?),
            );
            let (Some(gm_msgid), Some(gm_thrid)) = ids else {
                return Ok(None);
            };
            if !labels.lines().any(is_inbox) {
                return Ok(None);
            }
            Ok(Some(InboxMail {
                gm_msgid,
                gm_thrid,
                body_state: row.get(2)?,
                body_empty: row.get(3)?,
                from: row.get(4)?,
            }))
        })?;
        let mails: Result<Vec<_>, _> = rows.filter_map(Result::transpose).collect();
        Ok(mails?)
    }

    /// Date and ID of every inbox conversation, in the order of the list.
    pub fn inbox_order(&self, account_id: i64) -> Result<Vec<(i64, u64)>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT last_date, gm_thrid FROM threads WHERE account_id = ?1 AND in_inbox = 1
              ORDER BY last_date DESC, gm_thrid DESC",
        )?;
        let rows = stmt.query_map([account_id], |row| {
            Ok((row.get(0)?, gmail_id_from_i64(row.get(1)?)))
        })?;
        let mut out = Vec::new();
        for row in rows {
            if let (date, Some(id)) = row? {
                out.push((date, id));
            }
        }
        Ok(out)
    }

    pub fn focus_rules(&self, account_id: i64) -> Result<SavedRules, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT address FROM focus_addresses WHERE account_id = ?1 ORDER BY address",
        )?;
        let addresses = stmt
            .query_map([account_id], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        let mut stmt = self.conn.prepare(
            "SELECT s.id, coalesce(s.address, ''), w.blocked, w.words
               FROM focus_sets s LEFT JOIN focus_words w ON w.set_id = s.id
              WHERE s.account_id = ?1 ORDER BY s.id, w.id",
        )?;
        let rows = stmt.query_map([account_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<bool>>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })?;
        let mut sets: Vec<SavedSet> = Vec::new();
        for row in rows {
            let (id, address, blocked, words) = row?;
            if sets.last().is_none_or(|s| s.id != id) {
                let text = SetText {
                    address,
                    ..SetText::default()
                };
                sets.push(SavedSet { id, text });
            }
            if let (Some(set), Some(blocked), Some(words)) = (sets.last_mut(), blocked, words) {
                if blocked {
                    set.text.blocked.push(words);
                } else {
                    set.text.words.push(words);
                }
            }
        }
        Ok(SavedRules { addresses, sets })
    }

    /// Adds a gold address. False when it is empty or already there.
    pub fn focus_add_address(&self, account_id: i64, address: &str) -> Result<bool, StoreError> {
        let address = clean_address(address);
        if address.is_empty() {
            return Ok(false);
        }
        let added = self.conn.execute(
            "INSERT INTO focus_addresses (account_id, address) VALUES (?1, ?2)
             ON CONFLICT DO NOTHING",
            params![account_id, address],
        )?;
        Ok(added > 0)
    }

    /// Puts `new` in the place of `old`, both or neither.
    pub fn focus_change_address(
        &self,
        account_id: i64,
        old: &str,
        new: &str,
    ) -> Result<(), StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        self.focus_remove_address(account_id, old)?;
        self.focus_add_address(account_id, new)?;
        tx.commit()?;
        Ok(())
    }

    pub fn focus_remove_address(&self, account_id: i64, address: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM focus_addresses WHERE account_id = ?1 AND address = ?2",
            params![account_id, clean_address(address)],
        )?;
        Ok(())
    }

    /// Saves a new set, or a new text for the set `id`. All of it or none.
    /// Gives the set's ID, or `None` when the set to change is gone. The
    /// caller has checked the text with [`SetText::compile`].
    pub fn focus_save_set(
        &self,
        account_id: i64,
        id: Option<i64>,
        text: &SetText,
    ) -> Result<Option<i64>, StoreError> {
        let address = Some(clean_address(&text.address)).filter(|a| !a.is_empty());
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let id = if let Some(id) = id {
            let changed = tx.execute(
                "UPDATE focus_sets SET address = ?3 WHERE account_id = ?1 AND id = ?2",
                params![account_id, id, address],
            )?;
            if changed == 0 {
                return Ok(None);
            }
            tx.execute("DELETE FROM focus_words WHERE set_id = ?1", [id])?;
            id
        } else {
            tx.execute(
                "INSERT INTO focus_sets (account_id, address) VALUES (?1, ?2)",
                params![account_id, address],
            )?;
            tx.last_insert_rowid()
        };
        for (list, blocked) in [(&text.words, false), (&text.blocked, true)] {
            for words in list {
                tx.execute(
                    "INSERT INTO focus_words (set_id, blocked, words) VALUES (?1, ?2, ?3)",
                    params![id, blocked, words],
                )?;
            }
        }
        tx.commit()?;
        Ok(Some(id))
    }

    pub fn focus_remove_set(&self, account_id: i64, id: i64) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM focus_sets WHERE account_id = ?1 AND id = ?2",
            params![account_id, id],
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::key_from_passphrase;
    use std::path::PathBuf;

    fn open(name: &str) -> (Store, i64, PathBuf) {
        let dir = std::env::temp_dir().join(format!("tg-focus-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("mail.db");
        let store = Store::open(&path, &key_from_passphrase("test").unwrap()).unwrap();
        let account = store.ensure_account("me@example.test").unwrap();
        (store, account, path)
    }

    fn text(address: &str, words: &[&str], blocked: &[&str]) -> SetText {
        let list = |l: &[&str]| l.iter().map(ToString::to_string).collect();
        SetText {
            address: address.into(),
            words: list(words),
            blocked: list(blocked),
        }
    }

    #[test]
    fn focus_rules_survive_a_restart_as_they_were_typed() {
        let (store, a, path) = open("restart");
        assert!(store.focus_rules(a).unwrap().is_empty());
        assert!(store.focus_add_address(a, " Sarah@Example.test ").unwrap());
        assert!(!store.focus_add_address(a, "sarah@example.test").unwrap());
        assert!(!store.focus_add_address(a, "  ").unwrap());
        let one = text("", &["Run FAILED", "main"], &["Webinar"]);
        let two = text("bot@example.test", &["deploy"], &[]);
        store.focus_save_set(a, None, &one).unwrap();
        store.focus_save_set(a, None, &two).unwrap();
        drop(store);
        let store = Store::open(&path, &key_from_passphrase("test").unwrap()).unwrap();
        let back = store.focus_rules(a).unwrap();
        assert_eq!(back.addresses, ["sarah@example.test"]);
        assert!(back.sets.len() == 2 && back.sets[0].text == one && back.sets[1].text == two);
        let (rules, places) = back.compile();
        assert_eq!((rules.sets.len(), places), (2, vec![0, 1]));
    }

    #[test]
    fn focus_a_set_is_changed_in_place_and_removed_with_its_words() {
        let (store, a, _path) = open("change");
        let b = store.ensure_account("other@example.test").unwrap();
        let first = store.focus_save_set(a, None, &text("", &["one"], &["no"]));
        let first = first.unwrap().unwrap();
        store
            .focus_save_set(a, None, &text("", &["two"], &[]))
            .unwrap();
        let new = text("x@example.test", &["three", "four"], &[]);
        assert_eq!(
            store.focus_save_set(a, Some(first), &new).unwrap(),
            Some(first)
        );
        // Another account's set is not reachable by its ID.
        assert_eq!(store.focus_save_set(b, Some(first), &new).unwrap(), None);
        store.focus_remove_set(b, first).unwrap();
        let sets = store.focus_rules(a).unwrap().sets;
        assert!(sets.len() == 2 && sets[0].id == first && sets[0].text == new);
        store.focus_remove_set(a, first).unwrap();
        assert_eq!(store.focus_rules(a).unwrap().sets.len(), 1);
        let words: i64 = store
            .conn
            .query_row("SELECT count(*) FROM focus_words", [], |r| r.get(0))
            .unwrap();
        assert_eq!(words, 1, "a removed set leaves no words behind");
    }

    #[test]
    fn focus_an_address_is_changed_and_removed() {
        let (store, a, _path) = open("address");
        store.focus_add_address(a, "a@example.test").unwrap();
        store
            .focus_change_address(a, "a@example.test", "B@example.test")
            .unwrap();
        assert_eq!(store.focus_rules(a).unwrap().addresses, ["b@example.test"]);
        store.focus_remove_address(a, "B@example.test").unwrap();
        assert!(store.focus_rules(a).unwrap().is_empty());
    }
}
