//! Saving downloaded messages.
//!
//! Gmail IDs are unsigned 64-bit numbers; the database column is signed.
//! [`gmail_id_to_i64`] is the only way an ID goes into the database, and it is
//! a checked conversion: an ID that does not fit is refused, never wrapped or
//! cut. Mail text is untrusted, so control characters are removed from every
//! text field here, whoever calls. Never log what is stored: only counts and
//! internal ID numbers.

use crate::mime::Attachment;
use std::collections::HashMap;

use rusqlite::params;

use super::{Store, StoreError};

/// A Gmail ID that does not fit the database's signed 64-bit column.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IdTooBig;

/// The one checked conversion for Gmail IDs (message and conversation).
pub fn gmail_id_to_i64(id: u64) -> Result<i64, IdTooBig> {
    i64::try_from(id).map_err(|_| IdTooBig)
}

/// The way back. A negative number cannot have been stored by this app.
pub fn gmail_id_from_i64(value: i64) -> Option<u64> {
    u64::try_from(value).ok()
}

/// Bits of `messages.flags`.
pub mod flag {
    pub const SEEN: i64 = 1;
    pub const ANSWERED: i64 = 2;
    pub const FLAGGED: i64 = 4;
    pub const DRAFT: i64 = 8;
    pub const DELETED: i64 = 16;
}

/// How much of a message's body is stored.
pub mod body_state {
    pub const NONE: i64 = 0;
    pub const COMPLETE: i64 = 1;
    /// Something could not be read; what could be read is stored.
    pub const PARTLY: i64 = 2;
    /// The text of a Trash message is on its way. Only in memory, never saved.
    pub const LOADING: i64 = 3;
}

/// One message ready to save. Text is cleaned when it is saved.
#[derive(Debug, Clone, Default)]
pub struct NewMessage {
    pub gm_msgid: u64,
    pub gm_thrid: u64,
    /// The UID last seen. `None` when it is not known yet; a later sync
    /// fills it in.
    pub uid: Option<u32>,
    /// One label per line.
    pub labels: String,
    pub flags: i64,
    /// Seconds since 1970 (UTC).
    pub internal_date: Option<i64>,
    pub subject: String,
    pub from_addr: String,
    pub to_addr: String,
    pub cc_addr: String,
    pub reply_to: String,
    pub date_header: String,
    pub message_id_header: String,
    pub in_reply_to: String,
    pub references: String,
    /// A short description of the parts. Never holds attachment names.
    pub structure: String,
    pub body_text: String,
    pub body_html: String,
    pub body_state: i64,
    pub attachment_count: u32,
    /// What each attachment is. Empty when not known (a Takeout import): it
    /// is then asked for when the message is opened.
    pub files: Vec<Attachment>,
}

/// What one saved batch did. Counts only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BatchSaved {
    pub saved: u32,
    /// Messages not stored because an ID did not fit the database.
    pub skipped_too_big: u32,
}

/// What one `insert_if_absent` batch did. Counts only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct InsertedBatch {
    pub inserted: u32,
    pub already_there: u32,
    pub too_big: u32,
}

/// The saved progress of the first download.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncProgress {
    pub uidvalidity: u32,
    pub listed: u32,
    pub saved: u32,
    pub skipped: u32,
    pub complete: bool,
}

/// What the server says about one message in All Mail right now.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerRow {
    pub msgid: u64,
    pub thrid: u64,
    pub uid: u32,
    pub flags: i64,
    /// One label per line, as stored.
    pub labels: String,
}

/// What `apply_server_rows` changed. Counts only.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Applied {
    /// Stored messages whose flags, labels, thread or UID differed.
    pub updated: u32,
    /// Messages that were marked removed and are back in All Mail.
    pub revived: u32,
}

/// The saved state of the catch-up passes.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IncrementalState {
    /// `None` until a pass has stored everything up to the mailbox's number.
    pub highest_modseq: Option<u64>,
    pub uidvalidity: u32,
    /// Unix seconds of the last full ID check that finished. 0: never.
    pub last_full_check: i64,
    /// Listed messages that are skipped on purpose.
    pub skipped: u32,
}

/// Removes control characters (all of them, newlines included).
pub fn clean_line(text: &str) -> String {
    text.chars().filter(|c| !c.is_control()).collect()
}

/// Removes control characters except newline and tab.
pub fn clean_body(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control() || *c == '\n' || *c == '\t')
        .collect()
}

fn count(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

impl Store {
    /// The Gmail IDs already stored for an account, with the UID last seen.
    pub fn stored_ids(&self, account_id: i64) -> Result<HashMap<u64, Option<u32>>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT gm_msgid, uid FROM messages WHERE account_id = ?1")?;
        let rows = stmt.query_map([account_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Option<i64>>(1)?))
        })?;
        let mut out = HashMap::new();
        for row in rows {
            let (id, uid) = row?;
            if let Some(id) = gmail_id_from_i64(id) {
                out.insert(id, uid.and_then(|u| u32::try_from(u).ok()));
            }
        }
        Ok(out)
    }

    /// Saves one batch and adds it to the saved progress, in one transaction:
    /// either both are written or neither. A message whose ID does not fit
    /// the database is skipped and counted. Saving a message that is already
    /// there updates it, so nothing is stored twice.
    pub fn save_batch(
        &self,
        account_id: i64,
        batch: &[NewMessage],
    ) -> Result<BatchSaved, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let mut result = BatchSaved::default();
        {
            let mut insert = tx.prepare(
                "INSERT INTO messages (account_id, gm_msgid, gm_thrid, uid, labels, flags,
                     internal_date, subject, from_addr, to_addr, cc_addr, reply_to,
                     date_header, message_id_header, in_reply_to, refs, structure,
                     body_text, body_html, body_state, attachment_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                     ?16, ?17, ?18, ?19, ?20, ?21)
                 ON CONFLICT (account_id, gm_msgid) DO UPDATE SET
                     gm_thrid = ?3, uid = ?4, labels = ?5, flags = ?6, internal_date = ?7,
                     subject = ?8, from_addr = ?9, to_addr = ?10, cc_addr = ?11,
                     reply_to = ?12, date_header = ?13, message_id_header = ?14,
                     in_reply_to = ?15, refs = ?16, structure = ?17, body_text = ?18,
                     body_html = ?19, body_state = ?20, attachment_count = ?21",
            )?;
            for m in batch {
                let (Ok(msgid), Ok(thrid)) =
                    (gmail_id_to_i64(m.gm_msgid), gmail_id_to_i64(m.gm_thrid))
                else {
                    result.skipped_too_big += 1;
                    continue;
                };
                insert.execute(params![
                    account_id,
                    msgid,
                    thrid,
                    m.uid.map(i64::from),
                    clean_body(&m.labels),
                    m.flags,
                    m.internal_date,
                    clean_line(&m.subject),
                    clean_line(&m.from_addr),
                    clean_line(&m.to_addr),
                    clean_line(&m.cc_addr),
                    clean_line(&m.reply_to),
                    clean_line(&m.date_header),
                    clean_line(&m.message_id_header),
                    clean_line(&m.in_reply_to),
                    clean_line(&m.references),
                    clean_line(&m.structure),
                    clean_body(&m.body_text),
                    clean_body(&m.body_html),
                    m.body_state,
                    i64::from(m.attachment_count),
                ])?;
                super::attachments::save_list(&tx, account_id, msgid, &m.files)?;
                result.saved += 1;
            }
        }
        tx.execute(
            "UPDATE sync_progress SET saved = saved + ?2, skipped = skipped + ?3
             WHERE account_id = ?1",
            params![
                account_id,
                i64::from(result.saved),
                i64::from(result.skipped_too_big)
            ],
        )?;
        tx.commit()?;
        Ok(result)
    }

    /// The cleaned Message-ID header of every stored message that has one.
    /// Used by the Takeout import to leave stored mail alone.
    pub fn stored_message_id_headers(&self, account_id: i64) -> Result<Vec<String>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT message_id_header FROM messages
             WHERE account_id = ?1 AND message_id_header != ''",
        )?;
        let rows = stmt.query_map([account_id], |row| row.get::<_, String>(0))?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Saves messages that are not stored yet and leaves every stored message
    /// exactly as it is. Used by the Takeout import. One transaction. Returns
    /// how many rows were really added, so the count is true even if a row
    /// appeared in the meantime. Does not touch the saved download progress.
    pub fn insert_if_absent(
        &self,
        account_id: i64,
        batch: &[NewMessage],
    ) -> Result<InsertedBatch, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let mut result = InsertedBatch::default();
        {
            let mut insert = tx.prepare(
                "INSERT INTO messages (account_id, gm_msgid, gm_thrid, uid, labels, flags,
                     internal_date, subject, from_addr, to_addr, cc_addr, reply_to,
                     date_header, message_id_header, in_reply_to, refs, structure,
                     body_text, body_html, body_state, attachment_count)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15,
                     ?16, ?17, ?18, ?19, ?20, ?21)
                 ON CONFLICT (account_id, gm_msgid) DO NOTHING",
            )?;
            for m in batch {
                let (Ok(msgid), Ok(thrid)) =
                    (gmail_id_to_i64(m.gm_msgid), gmail_id_to_i64(m.gm_thrid))
                else {
                    result.too_big += 1;
                    continue;
                };
                let changed = insert.execute(params![
                    account_id,
                    msgid,
                    thrid,
                    m.uid.map(i64::from),
                    clean_body(&m.labels),
                    m.flags,
                    m.internal_date,
                    clean_line(&m.subject),
                    clean_line(&m.from_addr),
                    clean_line(&m.to_addr),
                    clean_line(&m.cc_addr),
                    clean_line(&m.reply_to),
                    clean_line(&m.date_header),
                    clean_line(&m.message_id_header),
                    clean_line(&m.in_reply_to),
                    clean_line(&m.references),
                    clean_line(&m.structure),
                    clean_body(&m.body_text),
                    clean_body(&m.body_html),
                    m.body_state,
                    i64::from(m.attachment_count),
                ])?;
                if changed == 0 {
                    result.already_there += 1;
                } else {
                    result.inserted += 1;
                }
            }
        }
        tx.commit()?;
        Ok(result)
    }

    /// Writes what the server says into stored messages: flags, labels, thread
    /// and UID. A message that was marked removed is back, so the mark is
    /// cleared. Rows for messages that are not stored are ignored. One
    /// transaction; writing the same thing twice changes nothing.
    pub fn apply_server_rows(
        &self,
        account_id: i64,
        rows: &[ServerRow],
    ) -> Result<Applied, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let mut result = Applied::default();
        {
            let mut revive = tx.prepare(
                "UPDATE messages SET removed_at = NULL
                 WHERE account_id = ?1 AND gm_msgid = ?2 AND removed_at IS NOT NULL",
            )?;
            let mut update = tx.prepare(
                "UPDATE messages SET flags = ?3, labels = ?4, gm_thrid = ?5, uid = ?6
                 WHERE account_id = ?1 AND gm_msgid = ?2
                   AND (flags IS NOT ?3 OR labels IS NOT ?4 OR gm_thrid IS NOT ?5
                        OR uid IS NOT ?6)",
            )?;
            for row in rows {
                let (Ok(msgid), Ok(thrid)) =
                    (gmail_id_to_i64(row.msgid), gmail_id_to_i64(row.thrid))
                else {
                    continue;
                };
                result.revived +=
                    u32::try_from(revive.execute(params![account_id, msgid])?).unwrap_or(0);
                result.updated += u32::try_from(update.execute(params![
                    account_id,
                    msgid,
                    row.flags,
                    clean_body(&row.labels),
                    thrid,
                    i64::from(row.uid),
                ])?)
                .unwrap_or(0);
            }
        }
        tx.commit()?;
        Ok(result)
    }

    /// Marks messages as removed from All Mail, at `now` (unix seconds). The
    /// copy is kept. Messages already marked keep their first time. Returns
    /// how many were newly marked.
    pub fn mark_removed(&self, account_id: i64, ids: &[u64], now: i64) -> Result<u32, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let mut marked = 0;
        {
            let mut update = tx.prepare(
                "UPDATE messages SET removed_at = ?3
                 WHERE account_id = ?1 AND gm_msgid = ?2 AND removed_at IS NULL",
            )?;
            for id in ids {
                let Ok(id) = gmail_id_to_i64(*id) else {
                    continue;
                };
                marked += u32::try_from(update.execute(params![account_id, id, now])?).unwrap_or(0);
            }
        }
        tx.commit()?;
        Ok(marked)
    }

    /// The Gmail IDs of stored messages that are not marked removed.
    pub fn active_ids(
        &self,
        account_id: i64,
    ) -> Result<std::collections::HashSet<u64>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT gm_msgid FROM messages WHERE account_id = ?1 AND removed_at IS NULL",
        )?;
        let rows = stmt.query_map([account_id], |row| row.get::<_, i64>(0))?;
        let mut out = std::collections::HashSet::new();
        for row in rows {
            out.extend(gmail_id_from_i64(row?));
        }
        Ok(out)
    }

    /// How many stored messages are not marked removed.
    pub fn active_message_count(&self, account_id: i64) -> Result<u32, StoreError> {
        let n: i64 = self.conn.query_row(
            "SELECT count(*) FROM messages WHERE account_id = ?1 AND removed_at IS NULL",
            [account_id],
            |row| row.get(0),
        )?;
        Ok(count(n))
    }

    /// The saved state of the catch-up passes, if a pass ever saved any.
    pub fn incremental_state(
        &self,
        account_id: i64,
    ) -> Result<Option<IncrementalState>, StoreError> {
        use rusqlite::OptionalExtension;
        Ok(self
            .conn
            .query_row(
                "SELECT highest_modseq, uidvalidity, last_full_check, skipped
                 FROM incremental_state WHERE account_id = ?1",
                [account_id],
                |row| {
                    Ok(IncrementalState {
                        highest_modseq: row
                            .get::<_, Option<i64>>(0)?
                            .and_then(|n| u64::try_from(n).ok()),
                        uidvalidity: count(row.get(1)?),
                        last_full_check: row.get(2)?,
                        skipped: count(row.get(3)?),
                    })
                },
            )
            .optional()?)
    }

    /// Notes that a full ID check finished at `now`, and how many listed
    /// messages are skipped on purpose. Leaves the change number alone.
    pub fn record_full_check(
        &self,
        account_id: i64,
        now: i64,
        skipped: u32,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO incremental_state (account_id, last_full_check, skipped)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (account_id) DO UPDATE SET last_full_check = ?2, skipped = ?3",
            params![account_id, now, i64::from(skipped)],
        )?;
        Ok(())
    }

    /// Saves the change number. Call this only after every new message found
    /// in the pass is stored (see `sync/incremental.rs`).
    pub fn save_highest_modseq(
        &self,
        account_id: i64,
        modseq: u64,
        uidvalidity: u32,
    ) -> Result<(), StoreError> {
        let Ok(modseq) = i64::try_from(modseq) else {
            return Ok(());
        };
        self.conn.execute(
            "INSERT INTO incremental_state (account_id, highest_modseq, uidvalidity)
             VALUES (?1, ?2, ?3)
             ON CONFLICT (account_id) DO UPDATE SET highest_modseq = ?2, uidvalidity = ?3",
            params![account_id, modseq, i64::from(uidvalidity)],
        )?;
        Ok(())
    }

    /// Updates the UID of messages that are already stored (a UID can change;
    /// the Gmail ID is the identity). Returns how many rows changed.
    pub fn refresh_uids(&self, account_id: i64, pairs: &[(u64, u32)]) -> Result<u32, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let mut changed = 0;
        {
            let mut update = tx.prepare(
                "UPDATE messages SET uid = ?3
                 WHERE account_id = ?1 AND gm_msgid = ?2 AND uid IS NOT ?3",
            )?;
            for (id, uid) in pairs {
                let Ok(id) = gmail_id_to_i64(*id) else {
                    continue;
                };
                changed +=
                    u32::try_from(update.execute(params![account_id, id, i64::from(*uid)])?)
                        .unwrap_or(0);
            }
        }
        tx.commit()?;
        Ok(changed)
    }

    /// Notes that a download run starts. Earlier counts are kept, so a run
    /// that was cut off shows what it had saved.
    pub fn start_run(
        &self,
        account_id: i64,
        uidvalidity: u32,
        listed: u32,
        skipped: u32,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO sync_progress (account_id, uidvalidity, listed, saved, skipped, complete)
             VALUES (?1, ?2, ?3, 0, ?4, 0)
             ON CONFLICT (account_id) DO UPDATE SET
                 uidvalidity = ?2, listed = ?3, saved = 0, skipped = ?4, complete = 0",
            params![
                account_id,
                i64::from(uidvalidity),
                i64::from(listed),
                i64::from(skipped)
            ],
        )?;
        Ok(())
    }

    pub fn finish_run(&self, account_id: i64, complete: bool) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE sync_progress SET complete = ?2 WHERE account_id = ?1",
            params![account_id, i64::from(complete)],
        )?;
        Ok(())
    }

    pub fn sync_progress(&self, account_id: i64) -> Result<Option<SyncProgress>, StoreError> {
        use rusqlite::OptionalExtension;
        Ok(self
            .conn
            .query_row(
                "SELECT uidvalidity, listed, saved, skipped, complete
                 FROM sync_progress WHERE account_id = ?1",
                [account_id],
                |row| {
                    Ok(SyncProgress {
                        uidvalidity: count(row.get(0)?),
                        listed: count(row.get(1)?),
                        saved: count(row.get(2)?),
                        skipped: count(row.get(3)?),
                        complete: row.get::<_, i64>(4)? != 0,
                    })
                },
            )
            .optional()?)
    }

    /// The number of messages stored for one account.
    pub fn account_message_count(&self, account_id: i64) -> Result<u32, StoreError> {
        let n: i64 = self.conn.query_row(
            "SELECT count(*) FROM messages WHERE account_id = ?1",
            [account_id],
            |row| row.get(0),
        )?;
        Ok(count(n))
    }

    /// Reads one stored message back, for tests and later screens.
    pub fn stored_message(
        &self,
        account_id: i64,
        gm_msgid: u64,
    ) -> Result<Option<StoredMessage>, StoreError> {
        use rusqlite::OptionalExtension;
        let Ok(id) = gmail_id_to_i64(gm_msgid) else {
            return Ok(None);
        };
        Ok(self
            .conn
            .query_row(
                "SELECT gm_thrid, uid, labels, flags, internal_date, subject, from_addr,
                        structure, body_text, body_html, body_state, attachment_count,
                        removed_at
                 FROM messages WHERE account_id = ?1 AND gm_msgid = ?2",
                params![account_id, id],
                |row| {
                    Ok(StoredMessage {
                        gm_thrid: gmail_id_from_i64(row.get(0)?).unwrap_or(0),
                        uid: row
                            .get::<_, Option<i64>>(1)?
                            .and_then(|u| u32::try_from(u).ok()),
                        labels: row.get(2)?,
                        flags: row.get(3)?,
                        internal_date: row.get(4)?,
                        subject: row.get(5)?,
                        from_addr: row.get(6)?,
                        structure: row.get(7)?,
                        body_text: row.get(8)?,
                        body_html: row.get(9)?,
                        body_state: row.get(10)?,
                        attachment_count: count(row.get(11)?),
                        removed_at: row.get(12)?,
                    })
                },
            )
            .optional()?)
    }
}

/// A message as read back from the database.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredMessage {
    pub gm_thrid: u64,
    pub uid: Option<u32>,
    pub labels: String,
    pub flags: i64,
    pub internal_date: Option<i64>,
    pub subject: String,
    pub from_addr: String,
    pub structure: String,
    pub body_text: String,
    pub body_html: String,
    pub body_state: i64,
    pub attachment_count: u32,
    /// Unix seconds when the mail was seen to have left All Mail.
    pub removed_at: Option<i64>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_id_conversion_accepts_the_largest_fitting_value() {
        let largest = u64::try_from(i64::MAX).unwrap();
        assert_eq!(gmail_id_to_i64(largest), Ok(i64::MAX));
        assert_eq!(gmail_id_to_i64(0), Ok(0));
    }

    #[test]
    fn store_id_conversion_refuses_values_that_do_not_fit() {
        let one_too_big = u64::try_from(i64::MAX).unwrap() + 1;
        assert_eq!(gmail_id_to_i64(one_too_big), Err(IdTooBig));
        assert_eq!(gmail_id_to_i64(u64::MAX), Err(IdTooBig));
    }

    #[test]
    fn store_id_conversion_round_trips() {
        let id = 1_278_455_344_230_334_865_u64;
        assert_eq!(gmail_id_from_i64(gmail_id_to_i64(id).unwrap()), Some(id));
        assert_eq!(gmail_id_from_i64(-1), None);
    }

    #[test]
    fn store_text_cleaning_drops_control_characters() {
        assert_eq!(clean_line("a\x1b[0m\r\nb\0"), "a[0mb");
        assert_eq!(clean_body("a\x1b b\r\nc\td\0"), "a b\nc\td");
    }
}
