//! The focus view's rules, as the owner typed them, and what they did with
//! an email (its ID, what and when). Both are private like mail: never log
//! them, only counts and errors.

use std::collections::HashMap;

use rusqlite::{Transaction, TransactionBehavior, params};

use super::conversation::is_inbox;
use super::messages::{flag, gmail_id_from_i64, gmail_id_to_i64};
use super::queue::{HOLD_SECS, MARK_AFTER};
use super::{Store, StoreError};
use crate::focus::habits::{Did, Record};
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

/// One unread email in the inbox, for notifications.
pub struct UnreadMail {
    pub gm_msgid: u64,
    pub date: i64,
    /// As stored: `Name <address>`.
    pub from: String,
    pub subject: String,
    /// Has the Sent label.
    pub sent: bool,
}

/// One stored email, for the habits. Also those archived or deleted since.
pub struct HistoryMail<'a> {
    pub gm_msgid: u64,
    pub gm_thrid: u64,
    pub date: i64,
    /// With the changes that are still queued.
    pub flags: i64,
    pub body_state: i64,
    pub labels: &'a str,
    /// As stored: `Name <address>`.
    pub from: &'a str,
    pub subject: &'a str,
}

/// The headers that say which email answers which.
pub struct AnswerHeaders {
    pub gm_msgid: u64,
    pub message_id: String,
    pub in_reply_to: String,
}

/// The number a [`Did`] is stored as. Never change one: they are on disk.
fn number(did: Did) -> i64 {
    match did {
        Did::Opened => 1,
        Did::PutAway => 2,
        Did::Passed => 3,
        Did::MarkedRead => 4,
        Did::MarkedUnread => 5,
        Did::Spam => 6,
    }
}

fn from_number(kind: i64) -> Option<Did> {
    [
        Did::Opened,
        Did::PutAway,
        Did::Passed,
        Did::MarkedRead,
        Did::MarkedUnread,
        Did::Spam,
    ]
    .into_iter()
    .find(|did| number(*did) == kind)
}

/// A conversation whose row was looked at and not opened.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Pass {
    pub gm_thrid: u64,
    /// The date of the newest email the row stood for: later ones were not
    /// seen.
    pub last_date: i64,
    pub day: i64,
    pub at: i64,
}

/// A queued change that can be taken back, and what it was written down as.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Waiting {
    action: i64,
    gm_msgid: i64,
    did: Did,
    at: i64,
}

impl Store {
    /// Writes down what was done with these emails. The first time of a day
    /// is kept, but the last one of marking read or unread.
    pub fn focus_record(
        &self,
        account_id: i64,
        did: Did,
        msgids: &[u64],
        day: i64,
        at: i64,
    ) -> Result<(), StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        for id in msgids {
            if let Ok(id) = gmail_id_to_i64(*id) {
                insert_action(&tx, account_id, id, did, day, at)?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Writes down that these conversations were passed over: every email of
    /// theirs that is in the inbox and still unread.
    pub fn focus_record_passes(&self, account_id: i64, passes: &[Pass]) -> Result<(), StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        {
            let mut unread = tx.prepare_cached(
                "SELECT gm_msgid, labels FROM messages
                  WHERE account_id = ?1 AND gm_thrid = ?2 AND removed_at IS NULL
                    AND pending_trashed = 0 AND pending_archived = 0
                    AND ((flags | pending_set) & ~pending_clear) & ?3 = 0
                    AND coalesce(internal_date, 0) <= ?4",
            )?;
            for pass in passes {
                let Ok(thread) = gmail_id_to_i64(pass.gm_thrid) else {
                    continue;
                };
                let not = flag::SEEN | flag::DRAFT;
                let mut rows = unread.query(params![account_id, thread, not, pass.last_date])?;
                while let Some(row) = rows.next()? {
                    if row.get::<_, String>(1)?.lines().any(is_inbox) {
                        let id = row.get(0)?;
                        insert_action(&tx, account_id, id, Did::Passed, pass.day, pass.at)?;
                    }
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// The queued changes that `z` could take back now. Read it before the
    /// undo, for [`Store::focus_take_back`] after it.
    pub fn focus_waiting(&self, account_id: i64, now: i64) -> Result<Vec<Waiting>, StoreError> {
        // Kinds: 1 read or unread, 3 archive, 4 trash, 5 spam. Marking read
        // is queued by opening and by the key, so either is looked for.
        let mut stmt = self.conn.prepare_cached(
            "SELECT id, gm_msgid, kind, ready_at, value FROM actions
              WHERE account_id = ?1 AND failed = 0
                AND kind IN (1, 3, 4, 5)
                AND (ready_at >= ?2 OR held = 1 OR refusals >= ?3)",
        )?;
        let mut rows = stmt.query(params![account_id, now, MARK_AFTER])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let dids: &[Did] = match (row.get::<_, i64>(2)?, row.get::<_, i64>(4)?) {
                (1, 1) => &[Did::Opened, Did::MarkedRead],
                (1, _) => &[Did::MarkedUnread],
                (5, _) => &[Did::Spam],
                _ => &[Did::PutAway],
            };
            for &did in dids {
                out.push(Waiting {
                    action: row.get(0)?,
                    gm_msgid: row.get(1)?,
                    did,
                    at: row.get::<_, i64>(3)? - HOLD_SECS,
                });
            }
        }
        Ok(out)
    }

    /// Removes what was written down for the changes of `before` that are no
    /// longer queued. The time tells which record belongs to a change, so an
    /// earlier one of the same email stays.
    pub fn focus_take_back(&self, account_id: i64, before: &[Waiting]) -> Result<(), StoreError> {
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        for change in before {
            tx.execute(
                "DELETE FROM focus_actions
                  WHERE account_id = ?1 AND gm_msgid = ?2 AND kind = ?3 AND at = ?4
                    AND NOT EXISTS (SELECT 1 FROM actions WHERE id = ?5)",
                params![
                    account_id,
                    change.gm_msgid,
                    number(change.did),
                    change.at,
                    change.action
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Everything written down, by email.
    pub fn focus_records(&self, account_id: i64) -> Result<HashMap<u64, Vec<Record>>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT gm_msgid, kind, day, at FROM focus_actions WHERE account_id = ?1
              ORDER BY gm_msgid, kind, day",
        )?;
        let mut rows = stmt.query([account_id])?;
        let mut out: HashMap<u64, Vec<Record>> = HashMap::new();
        while let Some(row) = rows.next()? {
            if let (Some(id), Some(did)) =
                (gmail_id_from_i64(row.get(0)?), from_number(row.get(1)?))
            {
                let (day, at) = (row.get(2)?, row.get(3)?);
                out.entry(id).or_default().push(Record { did, day, at });
            }
        }
        Ok(out)
    }

    /// Gives every stored email to `each`, one conversation after another.
    pub fn focus_history(
        &self,
        account_id: i64,
        mut each: impl FnMut(HistoryMail<'_>),
    ) -> Result<(), StoreError> {
        // All of it is in the index, so no mail text is read.
        let mut stmt = self.conn.prepare_cached(
            "SELECT gm_msgid, gm_thrid, coalesce(internal_date, 0),
                    (flags | pending_set) & ~pending_clear, body_state,
                    labels, from_addr, subject
               FROM messages INDEXED BY messages_for_threads
              WHERE account_id = ?1 ORDER BY gm_thrid",
        )?;
        let mut rows = stmt.query([account_id])?;
        while let Some(row) = rows.next()? {
            let ids = (
                gmail_id_from_i64(row.get(0)?),
                gmail_id_from_i64(row.get(1)?),
            );
            let (Some(gm_msgid), Some(gm_thrid)) = ids else {
                continue;
            };
            let text = |at| row.get_ref(at)?.as_str().map_err(rusqlite::Error::from);
            each(HistoryMail {
                gm_msgid,
                gm_thrid,
                date: row.get(2)?,
                flags: row.get(3)?,
                body_state: row.get(4)?,
                labels: text(5)?,
                from: text(6)?,
                subject: text(7)?,
            });
        }
        Ok(())
    }

    /// The headers of a conversation that say which email answers which.
    pub fn focus_answer_headers(
        &self,
        account_id: i64,
        gm_thrid: u64,
    ) -> Result<Vec<AnswerHeaders>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT gm_msgid, message_id_header, in_reply_to FROM messages
              WHERE account_id = ?1 AND gm_thrid = ?2",
        )?;
        let mut out = Vec::new();
        let Ok(thread) = gmail_id_to_i64(gm_thrid) else {
            return Ok(out);
        };
        let mut rows = stmt.query(params![account_id, thread])?;
        while let Some(row) = rows.next()? {
            if let Some(gm_msgid) = gmail_id_from_i64(row.get(0)?) {
                out.push(AnswerHeaders {
                    gm_msgid,
                    message_id: row.get(1)?,
                    in_reply_to: row.get(2)?,
                });
            }
        }
        Ok(out)
    }

    /// The account's own address.
    pub fn focus_own_address(&self, account_id: i64) -> Result<String, StoreError> {
        let mut stmt = self
            .conn
            .prepare_cached("SELECT email FROM accounts WHERE id = ?1")?;
        let email: String = stmt.query_row([account_id], |row| row.get(0))?;
        Ok(clean_address(&email))
    }

    /// The unread emails in the inbox that are not drafts, with the changes
    /// that are still queued. For notifications; it only reads.
    pub fn focus_unread(&self, account_id: i64) -> Result<Vec<UnreadMail>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT m.gm_msgid, coalesce(m.internal_date, 0), m.from_addr, m.subject,
                    m.labels
               FROM threads t
               JOIN messages m INDEXED BY messages_for_threads
                 ON m.account_id = t.account_id AND m.gm_thrid = t.gm_thrid
              WHERE t.account_id = ?1 AND t.in_inbox = 1 AND m.removed_at IS NULL
                AND m.pending_trashed = 0 AND m.pending_archived = 0
                AND ((m.flags | m.pending_set) & ~m.pending_clear) & ?2 = 0",
        )?;
        let not = flag::SEEN | flag::DRAFT;
        let mut rows = stmt.query(params![account_id, not])?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            let labels: String = row.get(4)?;
            let Some(gm_msgid) = gmail_id_from_i64(row.get(0)?) else {
                continue;
            };
            if labels.lines().any(is_inbox) {
                out.push(UnreadMail {
                    gm_msgid,
                    date: row.get(1)?,
                    from: row.get(2)?,
                    subject: row.get(3)?,
                    sent: labels.lines().any(|l| l.trim_start_matches('\\') == "Sent"),
                });
            }
        }
        Ok(out)
    }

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

fn insert_action(
    tx: &Transaction<'_>,
    account_id: i64,
    gm_msgid: i64,
    did: Did,
    day: i64,
    at: i64,
) -> Result<(), StoreError> {
    // Which of the two marks was last decides, so they keep the last time.
    let sql = if matches!(did, Did::MarkedRead | Did::MarkedUnread) {
        "INSERT INTO focus_actions (account_id, gm_msgid, kind, day, at)
         VALUES (?1, ?2, ?3, ?4, ?5)
         ON CONFLICT (account_id, gm_msgid, kind, day) DO UPDATE SET at = max(at, excluded.at)"
    } else {
        "INSERT OR IGNORE INTO focus_actions (account_id, gm_msgid, kind, day, at)
         VALUES (?1, ?2, ?3, ?4, ?5)"
    };
    tx.prepare_cached(sql)?
        .execute(params![account_id, gm_msgid, number(did), day, at])?;
    Ok(())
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
