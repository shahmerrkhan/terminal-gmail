//! One conversation, read for the reader. Only reads; removed mail is left
//! out, and changes still waiting to be sent are shown as done. Mail text stays in memory: nothing here logs it.

use rusqlite::{OptionalExtension, params};

use super::labels::shown_labels;
use super::messages::{gmail_id_from_i64, gmail_id_to_i64};
use super::preview::preview_text;
use super::{Store, StoreError};

/// What a message shows before it is opened, and in its header when it is.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MessageHead {
    pub gm_msgid: u64,
    pub from: String,
    pub to: String,
    pub cc: String,
    /// Seconds since 1970; 0 when not known.
    pub date: i64,
    pub flags: i64,
    /// One label per line.
    pub labels: String,
    pub attachments: u32,
    pub body_state: i64,
    pub reply: bool,
    pub preview: String,
    /// A change to it has not reached Gmail and will not by itself soon.
    pub marker: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Body {
    pub text: String,
    pub html: String,
}

/// Is one line of a label list the Inbox label, in either quoting?
pub fn is_inbox(label: &str) -> bool {
    matches!(label, "\\Inbox" | "\\\\Inbox")
}

fn without_inbox(labels: &str) -> String {
    let kept: Vec<&str> = labels.lines().filter(|l| !is_inbox(l)).collect();
    kept.join("\n")
}

impl Store {
    /// The messages of a conversation, oldest first, without their bodies.
    pub fn conversation(
        &self,
        account_id: i64,
        gm_thrid: u64,
    ) -> Result<Vec<MessageHead>, StoreError> {
        let Ok(thread) = gmail_id_to_i64(gm_thrid) else {
            return Ok(Vec::new());
        };
        let mut query = self.conn.prepare_cached(
            "SELECT gm_msgid, from_addr, to_addr, cc_addr, coalesce(internal_date, 0),
                    (flags | pending_set) & ~pending_clear,
                    labels, attachment_count, body_state, in_reply_to != '',
                    substr(body_text, 1, 2000), pending_archived, pending_mark,
                    pending_label_add, pending_label_remove
               FROM messages
              WHERE account_id = ?1 AND gm_thrid = ?2 AND removed_at IS NULL
                AND pending_trashed = 0
              ORDER BY internal_date, gm_msgid",
        )?;
        let rows = query.query_map(params![account_id, thread], |row| {
            Ok(MessageHead {
                gm_msgid: gmail_id_from_i64(row.get(0)?).unwrap_or(0),
                from: row.get(1)?,
                to: row.get(2)?,
                cc: row.get(3)?,
                date: row.get(4)?,
                flags: row.get(5)?,
                labels: {
                    let labels = shown_labels(
                        &row.get::<_, String>(6)?,
                        &row.get::<_, String>(13)?,
                        &row.get::<_, String>(14)?,
                    );
                    if row.get(11)? {
                        without_inbox(&labels)
                    } else {
                        labels
                    }
                },
                attachments: u32::try_from(row.get::<_, i64>(7)?).unwrap_or(0),
                body_state: row.get(8)?,
                reply: row.get(9)?,
                preview: preview_text(&row.get::<_, String>(10)?),
                marker: row.get(12)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    pub fn message_body(&self, account_id: i64, gm_msgid: u64) -> Result<Body, StoreError> {
        let Ok(id) = gmail_id_to_i64(gm_msgid) else {
            return Ok(Body::default());
        };
        let body = self
            .conn
            .query_row(
                "SELECT body_text, body_html FROM messages
                  WHERE account_id = ?1 AND gm_msgid = ?2",
                params![account_id, id],
                |row| {
                    Ok(Body {
                        text: row.get(0)?,
                        html: row.get(1)?,
                    })
                },
            )
            .optional()?;
        Ok(body.unwrap_or_default())
    }
}
