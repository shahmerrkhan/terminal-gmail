//! What the daily download budget remembers: bytes read from Gmail, and the
//! back-off after throttling errors. Numbers only: no mail, no addresses.

use rusqlite::{OptionalExtension, params};

use super::{Store, StoreError};

/// The saved back-off: how many throttling errors came in a row, and the unix
/// second until which the app stays quiet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Backoff {
    pub failures: u32,
    pub blocked_until: i64,
}

fn to_i64(bytes: u64) -> i64 {
    i64::try_from(bytes).unwrap_or(i64::MAX)
}

impl Store {
    /// Adds `bytes` to the slot that starts at `at` (unix seconds, already
    /// rounded down by the caller).
    pub fn add_download_bytes(
        &self,
        account_id: i64,
        at: i64,
        bytes: u64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO download_log (account_id, at, bytes) VALUES (?1, ?2, ?3)
             ON CONFLICT (account_id, at) DO UPDATE SET bytes = bytes + ?3",
            params![account_id, at, to_i64(bytes)],
        )?;
        Ok(())
    }

    /// Every slot that starts after `since`, oldest first: (start, bytes).
    pub fn download_slots(
        &self,
        account_id: i64,
        since: i64,
    ) -> Result<Vec<(i64, u64)>, StoreError> {
        let mut statement = self.conn.prepare(
            "SELECT at, bytes FROM download_log
             WHERE account_id = ?1 AND at > ?2 ORDER BY at",
        )?;
        let rows = statement.query_map(params![account_id, since], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut slots = Vec::new();
        for row in rows {
            let (at, bytes) = row?;
            slots.push((at, u64::try_from(bytes).unwrap_or(0)));
        }
        Ok(slots)
    }

    /// Moves every slot that starts after `after` into the slot that starts at
    /// `to`. Used when the clock went back: bytes written with a later time
    /// than "now" are given the time it is now, so they leave the window with
    /// the rest.
    pub fn move_later_downloads(
        &self,
        account_id: i64,
        after: i64,
        to: i64,
    ) -> Result<(), StoreError> {
        // Takes the write lock before reading: the attachment downloader is a
        // second writer.
        let tx = rusqlite::Transaction::new_unchecked(
            &self.conn,
            rusqlite::TransactionBehavior::Immediate,
        )?;
        let total: i64 = tx.query_row(
            "SELECT COALESCE(SUM(bytes), 0) FROM download_log WHERE account_id = ?1 AND at > ?2",
            params![account_id, after],
            |row| row.get(0),
        )?;
        let moved = tx.execute(
            "DELETE FROM download_log WHERE account_id = ?1 AND at > ?2",
            params![account_id, after],
        )?;
        if moved > 0 {
            tx.execute(
                "INSERT INTO download_log (account_id, at, bytes) VALUES (?1, ?2, ?3)
                 ON CONFLICT (account_id, at) DO UPDATE SET bytes = bytes + ?3",
                params![account_id, to, total],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Forgets slots that start at or before `before`.
    pub fn prune_download_log(&self, account_id: i64, before: i64) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM download_log WHERE account_id = ?1 AND at <= ?2",
            params![account_id, before],
        )?;
        Ok(())
    }

    pub fn backoff(&self, account_id: i64) -> Result<Option<Backoff>, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT failures, blocked_until FROM backoff_state WHERE account_id = ?1",
                [account_id],
                |row| {
                    Ok(Backoff {
                        failures: u32::try_from(row.get::<_, i64>(0)?).unwrap_or(u32::MAX),
                        blocked_until: row.get(1)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn set_backoff(&self, account_id: i64, backoff: Backoff) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO backoff_state (account_id, failures, blocked_until) VALUES (?1, ?2, ?3)
             ON CONFLICT (account_id) DO UPDATE SET failures = ?2, blocked_until = ?3",
            params![
                account_id,
                i64::from(backoff.failures),
                backoff.blocked_until
            ],
        )?;
        Ok(())
    }

    pub fn clear_backoff(&self, account_id: i64) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM backoff_state WHERE account_id = ?1",
            [account_id],
        )?;
        Ok(())
    }
}
