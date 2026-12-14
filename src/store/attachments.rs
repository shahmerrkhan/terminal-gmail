//! The attachments of stored mail: what each one is, and its bytes once it
//! has been downloaded. Names and bytes stay inside the encrypted database
//! and are never logged.

use rusqlite::{Connection, OptionalExtension, params};

use super::messages::gmail_id_to_i64;
use super::{Store, StoreError};
use crate::mime::{Attachment, Transfer};

/// One attachment as saved.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoredAttachment {
    pub file: Attachment,
    /// The exact size, once the bytes are saved.
    pub size: Option<u64>,
}

fn transfer_to_i64(transfer: Transfer) -> i64 {
    match transfer {
        Transfer::Plain => 0,
        Transfer::Base64 => 1,
        Transfer::QuotedPrintable => 2,
    }
}

fn transfer_from_i64(value: i64) -> Transfer {
    match value {
        1 => Transfer::Base64,
        2 => Transfer::QuotedPrintable,
        _ => Transfer::Plain,
    }
}

/// Adds or updates the list of one message. Bytes already saved stay.
pub(super) fn save_list(
    conn: &Connection,
    account_id: i64,
    msgid: i64,
    files: &[Attachment],
) -> Result<(), StoreError> {
    if files.is_empty() {
        return Ok(());
    }
    let mut insert = conn.prepare_cached(
        "INSERT INTO attachments (account_id, gm_msgid, section, position, name, mime,
             transfer, octets, inline)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT (account_id, gm_msgid, section) DO UPDATE SET
             position = ?4, name = ?5, mime = ?6, transfer = ?7, octets = ?8, inline = ?9",
    )?;
    for (position, file) in files.iter().enumerate() {
        insert.execute(params![
            account_id,
            msgid,
            file.section,
            i64::try_from(position).unwrap_or(i64::MAX),
            file.name,
            file.mime,
            transfer_to_i64(file.transfer),
            i64::from(file.octets),
            file.inline,
        ])?;
    }
    Ok(())
}

impl Store {
    /// The attachments of a message, in the order of the mail.
    pub fn attachments(
        &self,
        account_id: i64,
        gm_msgid: u64,
    ) -> Result<Vec<StoredAttachment>, StoreError> {
        let Ok(id) = gmail_id_to_i64(gm_msgid) else {
            return Ok(Vec::new());
        };
        let mut query = self.conn.prepare_cached(
            "SELECT section, name, mime, transfer, octets, inline, size FROM attachments
              WHERE account_id = ?1 AND gm_msgid = ?2 ORDER BY position",
        )?;
        let rows = query.query_map(params![account_id, id], |row| {
            Ok(StoredAttachment {
                file: Attachment {
                    section: row.get(0)?,
                    name: row.get(1)?,
                    mime: row.get(2)?,
                    transfer: transfer_from_i64(row.get(3)?),
                    octets: u32::try_from(row.get::<_, i64>(4)?).unwrap_or(0),
                    inline: row.get(5)?,
                },
                size: row
                    .get::<_, Option<i64>>(6)?
                    .and_then(|n| u64::try_from(n).ok()),
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn save_attachment_list(
        &self,
        account_id: i64,
        gm_msgid: u64,
        files: &[Attachment],
    ) -> Result<(), StoreError> {
        let id = gmail_id_to_i64(gm_msgid).map_err(|_| StoreError::IdTooBig)?;
        let tx = self.conn.unchecked_transaction()?;
        save_list(&tx, account_id, id, files)?;
        tx.commit()?;
        Ok(())
    }

    /// Saves the decoded bytes of an attachment that is in the list.
    pub fn save_attachment_data(
        &self,
        account_id: i64,
        gm_msgid: u64,
        section: &str,
        data: &[u8],
    ) -> Result<(), StoreError> {
        let id = gmail_id_to_i64(gm_msgid).map_err(|_| StoreError::IdTooBig)?;
        self.conn.execute(
            "UPDATE attachments SET data = ?4, size = ?5
              WHERE account_id = ?1 AND gm_msgid = ?2 AND section = ?3",
            params![
                account_id,
                id,
                section,
                data,
                i64::try_from(data.len()).unwrap_or(i64::MAX)
            ],
        )?;
        Ok(())
    }

    /// The saved bytes, or `None` if it was never downloaded.
    pub fn attachment_data(
        &self,
        account_id: i64,
        gm_msgid: u64,
        section: &str,
    ) -> Result<Option<Vec<u8>>, StoreError> {
        let Ok(id) = gmail_id_to_i64(gm_msgid) else {
            return Ok(None);
        };
        Ok(self
            .conn
            .query_row(
                "SELECT data FROM attachments
                  WHERE account_id = ?1 AND gm_msgid = ?2 AND section = ?3",
                params![account_id, id, section],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    /// The UID last seen for a message. Only a hint: the answer must be
    /// checked against the message ID.
    pub fn message_uid(&self, account_id: i64, gm_msgid: u64) -> Result<Option<u32>, StoreError> {
        let Ok(id) = gmail_id_to_i64(gm_msgid) else {
            return Ok(None);
        };
        Ok(self
            .conn
            .query_row(
                "SELECT uid FROM messages WHERE account_id = ?1 AND gm_msgid = ?2",
                params![account_id, id],
                |row| row.get::<_, Option<i64>>(0),
            )
            .optional()?
            .flatten()
            .and_then(|uid| u32::try_from(uid).ok()))
    }
}
