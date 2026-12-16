//! The queue of the person's changes (step 13).
//!
//! One row per message and change, kept until Gmail has accepted it. Sync
//! never writes here, and nothing here changes what Gmail said (`flags`,
//! `labels`, `removed_at`) until Gmail has confirmed it. Times are unix
//! seconds. A row waits [`HOLD_SECS`] before it may be sent; until then it can
//! be undone. Only errors, counts and internal row numbers are ever logged.

use rusqlite::{OptionalExtension, Transaction, TransactionBehavior, params};

use super::messages::{clean_body, gmail_id_from_i64, gmail_id_to_i64};
use super::{Store, StoreError};

/// How long a change waits, so it can be undone.
pub const HOLD_SECS: i64 = 5;
/// From this many refusals on, a change carries the marker. The same number is
/// written out in migration 10.
pub const MARK_AFTER: u32 = 5;

/// What the person asked for, for one message.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Change {
    /// Read (`true`) or unread.
    Read(bool),
    /// Star added (`true`) or removed.
    Star(bool),
    Archive,
    Trash,
}

impl Change {
    fn columns(self) -> (i64, bool) {
        match self {
            Self::Read(on) => (1, on),
            Self::Star(on) => (2, on),
            Self::Archive => (3, true),
            Self::Trash => (4, true),
        }
    }

    fn from_columns(kind: i64, value: bool) -> Option<Self> {
        match kind {
            1 => Some(Self::Read(value)),
            2 => Some(Self::Star(value)),
            3 => Some(Self::Archive),
            4 => Some(Self::Trash),
            _ => None,
        }
    }
}

/// One change that is due to be sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Queued {
    pub id: i64,
    pub msgid: u64,
    /// The UID last seen: only a hint.
    pub uid: Option<u32>,
    pub change: Change,
}

/// How a change ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Done {
    /// Gmail took it; this is the message as read back.
    Accepted {
        flags: i64,
        labels: String,
        uid: u32,
    },
    /// The message is in the Trash (it has left All Mail).
    Trashed,
    /// Gmail no longer has the message.
    Gone,
}

/// What an undo took back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Undone {
    pub gm_thrid: u64,
    pub change: Change,
}

/// How long after the `refusals`th refusal the change is tried again.
pub fn delay_after(refusals: u32) -> i64 {
    match refusals {
        0 | 1 => 5,
        2 => 15,
        3 => 30,
        4 => 60,
        5 => 120,
        6 => 5 * 60,
        7 => 15 * 60,
        _ => 60 * 60,
    }
}

impl Store {
    /// The write lock is taken at the start, so another writer in between
    /// cannot make the transaction fail half way.
    fn writing(&self) -> Result<Transaction<'_>, StoreError> {
        Ok(Transaction::new_unchecked(
            &self.conn,
            TransactionBehavior::Immediate,
        )?)
    }

    /// Adds one change for these messages, as one step of undo. `held`: this
    /// run cannot send now, so the change is marked from the start.
    pub fn queue_change(
        &self,
        account_id: i64,
        msgids: &[u64],
        change: Change,
        now: i64,
        held: bool,
    ) -> Result<(), StoreError> {
        let (kind, value) = change.columns();
        let tx = self.writing()?;
        let group: i64 =
            tx.query_row("SELECT coalesce(max(grp), 0) + 1 FROM actions", [], |row| {
                row.get(0)
            })?;
        {
            let mut insert = tx.prepare(
                "INSERT INTO actions (account_id, gm_msgid, grp, kind, value, ready_at, held)
                 SELECT account_id, gm_msgid, ?3, ?4, ?5, ?6, ?7 FROM messages
                  WHERE account_id = ?1 AND gm_msgid = ?2",
            )?;
            for id in msgids {
                let Ok(id) = gmail_id_to_i64(*id) else {
                    continue;
                };
                insert.execute(params![
                    account_id,
                    id,
                    group,
                    kind,
                    value,
                    now + HOLD_SECS,
                    held
                ])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Takes back the newest change that is still waiting its 5 seconds.
    pub fn undo_newest(&self, account_id: i64, now: i64) -> Result<Option<Undone>, StoreError> {
        let tx = self.writing()?;
        let found = tx
            .query_row(
                "SELECT a.grp, m.gm_thrid, a.kind, a.value FROM actions a
                   JOIN messages m ON m.account_id = a.account_id AND m.gm_msgid = a.gm_msgid
                  WHERE a.account_id = ?1 AND a.ready_at >= ?2
                  ORDER BY a.grp DESC LIMIT 1",
                params![account_id, now],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                },
            )
            .optional()?;
        let Some((group, thread, kind, value)) = found else {
            return Ok(None);
        };
        tx.execute(
            "DELETE FROM actions WHERE account_id = ?1 AND grp = ?2",
            params![account_id, group],
        )?;
        tx.commit()?;
        Ok(gmail_id_from_i64(thread)
            .zip(Change::from_columns(kind, value))
            .map(|(gm_thrid, change)| Undone { gm_thrid, change }))
    }

    /// Gives up on the marked changes of a conversation. An older change of
    /// the same kind goes with them, or it would come back.
    pub fn cancel_stuck(&self, account_id: i64, gm_thrid: u64) -> Result<bool, StoreError> {
        let Ok(thread) = gmail_id_to_i64(gm_thrid) else {
            return Ok(false);
        };
        let tx = self.writing()?;
        let dropped = tx.execute(
            "DELETE FROM actions WHERE account_id = ?1 AND (gm_msgid, kind) IN
                 (SELECT a.gm_msgid, a.kind FROM messages m
                    JOIN actions a ON a.account_id = m.account_id AND a.gm_msgid = m.gm_msgid
                   WHERE m.account_id = ?1 AND m.gm_thrid = ?2
                     AND (a.held = 1 OR a.refusals >= ?3))",
            params![account_id, thread, MARK_AFTER],
        )?;
        tx.commit()?;
        Ok(dropped > 0)
    }

    /// The oldest change to send now. A change that a newer one of the same
    /// kind has replaced (its 5 seconds over) is dropped first.
    pub fn next_change(&self, account_id: i64, now: i64) -> Result<Option<Queued>, StoreError> {
        let tx = self.writing()?;
        tx.execute(
            "DELETE FROM actions WHERE account_id = ?1 AND EXISTS
                 (SELECT 1 FROM actions b
                   WHERE b.account_id = actions.account_id AND b.gm_msgid = actions.gm_msgid
                     AND b.kind = actions.kind AND b.id > actions.id AND b.ready_at < ?2)",
            params![account_id, now],
        )?;
        let found = tx
            .query_row(
                "SELECT a.id, a.gm_msgid, m.uid, a.kind, a.value FROM actions a
                   JOIN messages m ON m.account_id = a.account_id AND m.gm_msgid = a.gm_msgid
                  WHERE a.account_id = ?1 AND a.ready_at < ?2 AND a.retry_at <= ?2
                  ORDER BY a.id LIMIT 1",
                params![account_id, now],
                |row| {
                    Ok((
                        row.get::<_, i64>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, Option<i64>>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, bool>(4)?,
                    ))
                },
            )
            .optional()?;
        tx.commit()?;
        Ok(found.and_then(|(id, msgid, uid, kind, value)| {
            Some(Queued {
                id,
                msgid: gmail_id_from_i64(msgid)?,
                uid: uid.and_then(|u| u32::try_from(u).ok()),
                change: Change::from_columns(kind, value)?,
            })
        }))
    }

    /// Gmail said no: count it and set when to try again.
    pub fn refuse_change(&self, id: i64, now: i64) -> Result<(), StoreError> {
        let tx = self.writing()?;
        let refusals: Option<u32> = tx
            .query_row("SELECT refusals FROM actions WHERE id = ?1", [id], |row| {
                row.get(0)
            })
            .optional()?;
        if let Some(refusals) = refusals {
            let refusals = refusals.saturating_add(1);
            tx.execute(
                "UPDATE actions SET refusals = ?2, retry_at = ?3 WHERE id = ?1",
                params![id, refusals, now + delay_after(refusals)],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Saves how Gmail now has the message and takes the change off the queue,
    /// in one transaction, so the screen never shows the old state in between.
    pub fn finish_change(
        &self,
        account_id: i64,
        queued: &Queued,
        done: &Done,
        now: i64,
    ) -> Result<(), StoreError> {
        let Ok(msgid) = gmail_id_to_i64(queued.msgid) else {
            return Ok(());
        };
        let tx = self.writing()?;
        match done {
            Done::Accepted { flags, labels, uid } => {
                tx.execute(
                    "UPDATE messages SET flags = ?3, labels = ?4, uid = ?5
                      WHERE account_id = ?1 AND gm_msgid = ?2",
                    params![
                        account_id,
                        msgid,
                        flags,
                        clean_body(labels),
                        i64::from(*uid)
                    ],
                )?;
            }
            Done::Trashed => {
                tx.execute(
                    "UPDATE messages SET removed_at = coalesce(removed_at, ?3)
                      WHERE account_id = ?1 AND gm_msgid = ?2",
                    params![account_id, msgid, now],
                )?;
            }
            Done::Gone => {}
        }
        // Older ones of the same kind must not be sent after this one.
        tx.execute(
            "DELETE FROM actions WHERE account_id = ?1 AND gm_msgid = ?2 AND kind = ?3
                AND id <= ?4",
            params![account_id, msgid, queued.change.columns().0, queued.id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Marks every waiting change: nothing can be sent. `true`: some were not
    /// marked before.
    pub fn hold_changes(&self, account_id: i64) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE actions SET held = 1 WHERE account_id = ?1 AND held = 0",
            [account_id],
        )?;
        Ok(changed > 0)
    }

    /// Lets the refused ones be tried now. Their counts stay.
    pub fn retry_changes(&self, account_id: i64) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE actions SET retry_at = 0 WHERE account_id = ?1 AND retry_at != 0",
            [account_id],
        )?;
        Ok(())
    }

    /// How many changes wait, and the newest one's number.
    pub fn waiting_changes(&self, account_id: i64) -> Result<(u32, i64), StoreError> {
        Ok(self.conn.query_row(
            "SELECT count(*), coalesce(max(id), 0) FROM actions WHERE account_id = ?1",
            [account_id],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?)
    }

    /// A number that changes when another connection writes the database.
    pub fn data_version(&self) -> Result<i64, StoreError> {
        Ok(self
            .conn
            .query_row("PRAGMA data_version", [], |row| row.get(0))?)
    }
}
