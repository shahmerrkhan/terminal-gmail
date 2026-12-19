//! Outgoing mail (step 19): drafts, the outbox and the files attached to them.
//!
//! One row per message in one table, so a message moves from draft to sent by
//! one `UPDATE` and can never be in two places or none. Times are unix
//! seconds, passed in by the caller (tests never wait on a real clock). Only
//! errors, counts and internal row numbers are ever logged; never an address,
//! a subject or a body.
//!
//! `bcc_list` is the only place Bcc addresses live. `raw` (the finished
//! message) never has a Bcc header.

use rusqlite::{OptionalExtension, Row, params};

use super::{Store, StoreError};

/// How long a sent message can be taken back.
pub const UNDO_SECS: i64 = 10;
/// A queued message older than this at start is held for the person's OK.
pub const STALE_AFTER_SECS: i64 = 3600;
/// Default wait before a "not found in Gmail" answer is trusted.
pub const UNSURE_WAIT_SECS: i64 = 120;
/// A discarded draft can be restored this long.
pub const DISCARD_KEEP_SECS: i64 = 14 * 24 * 3600;
/// A sent row is kept at most this long.
pub const SENT_KEEP_SECS: i64 = 7 * 24 * 3600;
/// The hidden copy stops trying after this long and leaves rows queued.
pub const GIVE_UP_SECS: i64 = 24 * 3600;
/// Largest total of attached files, before encoding.
pub const MAX_FILES_BYTES: usize = 18 * 1024 * 1024;

/// Where a message is in its life.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    Draft,
    Queued,
    Sending,
    /// The outcome of a send is not known; Gmail is asked.
    Unsure,
    /// Gmail shows no copy after the wait; the person decides.
    MaybeSent,
    /// Queued for too long; the person decides.
    Held,
    Sent,
    Failed,
    Discarded,
}

impl State {
    pub fn word(self) -> &'static str {
        match self {
            Self::Draft => "draft",
            Self::Queued => "queued",
            Self::Sending => "sending",
            Self::Unsure => "unsure",
            Self::MaybeSent => "maybe_sent",
            Self::Held => "held",
            Self::Sent => "sent",
            Self::Failed => "failed",
            Self::Discarded => "discarded",
        }
    }

    fn from_word(word: &str) -> Option<Self> {
        Some(match word {
            "draft" => Self::Draft,
            "queued" => Self::Queued,
            "sending" => Self::Sending,
            "unsure" => Self::Unsure,
            "maybe_sent" => Self::MaybeSent,
            "held" => Self::Held,
            "sent" => Self::Sent,
            "failed" => Self::Failed,
            "discarded" => Self::Discarded,
            _ => return None,
        })
    }
}

/// What kind of message it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    New,
    Reply,
    ReplyAll,
    Forward,
}

impl Kind {
    pub fn word(self) -> &'static str {
        match self {
            Self::New => "new",
            Self::Reply => "reply",
            Self::ReplyAll => "reply_all",
            Self::Forward => "forward",
        }
    }

    fn from_word(word: &str) -> Self {
        match word {
            "reply" => Self::Reply,
            "reply_all" => Self::ReplyAll,
            "forward" => Self::Forward,
            _ => Self::New,
        }
    }
}

/// What the person types (and what a reply starts with).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Draft {
    pub kind: Kind,
    pub source_gm_msgid: Option<u64>,
    pub source_gm_thrid: Option<u64>,
    pub to_list: String,
    pub cc_list: String,
    pub bcc_list: String,
    pub subject: String,
    pub body: String,
    pub in_reply_to: String,
    pub references_list: String,
    /// The first To came from a `Reply-To` that differs from the sender.
    pub reply_to_used: bool,
}

impl Draft {
    pub fn blank() -> Self {
        Self {
            kind: Kind::New,
            source_gm_msgid: None,
            source_gm_thrid: None,
            to_list: String::new(),
            cc_list: String::new(),
            bcc_list: String::new(),
            subject: String::new(),
            body: String::new(),
            in_reply_to: String::new(),
            references_list: String::new(),
            reply_to_used: false,
        }
    }
}

/// One row, without its blobs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Row_ {
    pub id: i64,
    pub account_id: i64,
    pub state: State,
    pub revision: i64,
    pub draft: Draft,
    pub message_id: Option<String>,
    pub date_header: Option<String>,
    pub queued_at: Option<i64>,
    pub send_after: Option<i64>,
    pub attempts: u32,
    pub next_try: i64,
    pub unsure_since: Option<i64>,
    pub error_word: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub has_raw: bool,
}

/// What the sender needs for one message, claimed for sending.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToSend {
    pub id: i64,
    pub message_id: String,
    pub raw: Vec<u8>,
    pub to_list: String,
    pub cc_list: String,
    pub bcc_list: String,
    pub attempts: u32,
}

/// One attached file's details (not its bytes).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub id: i64,
    pub name: String,
    pub mime: String,
    pub size: i64,
    pub inline: bool,
    /// False for a forwarded original not fetched yet.
    pub has_data: bool,
    pub from_gm_msgid: Option<u64>,
    pub from_section: Option<String>,
}

/// Counts for the status line and the hidden copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Counts {
    /// Queued, sending or unsure: the sender is working on these.
    pub unsent: u32,
    pub held: u32,
    pub maybe_sent: u32,
    pub failed: u32,
    pub drafts: u32,
}

/// Why a state change did nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refused {
    /// The row is gone or not in the state this needs.
    WrongState,
    /// Somebody else saved this draft meanwhile.
    Changed,
}

const COLUMNS: &str = "id, account_id, state, revision, kind, source_gm_msgid, source_gm_thrid, \
    to_list, cc_list, bcc_list, subject, body, in_reply_to, references_list, reply_to_used, \
    message_id, date_header, queued_at, send_after, attempts, next_try, unsure_since, \
    error_word, created_at, updated_at, raw IS NOT NULL";

fn read_row(row: &Row<'_>) -> rusqlite::Result<Row_> {
    let id_opt = |i: usize| -> rusqlite::Result<Option<u64>> {
        Ok(row
            .get::<_, Option<i64>>(i)?
            .and_then(super::messages::gmail_id_from_i64))
    };
    let state: String = row.get(2)?;
    let kind: String = row.get(4)?;
    Ok(Row_ {
        id: row.get(0)?,
        account_id: row.get(1)?,
        state: State::from_word(&state).unwrap_or(State::Failed),
        revision: row.get(3)?,
        draft: Draft {
            kind: Kind::from_word(&kind),
            source_gm_msgid: id_opt(5)?,
            source_gm_thrid: id_opt(6)?,
            to_list: row.get(7)?,
            cc_list: row.get(8)?,
            bcc_list: row.get(9)?,
            subject: row.get(10)?,
            body: row.get(11)?,
            in_reply_to: row.get(12)?,
            references_list: row.get(13)?,
            reply_to_used: row.get::<_, i64>(14)? != 0,
        },
        message_id: row.get(15)?,
        date_header: row.get(16)?,
        queued_at: row.get(17)?,
        send_after: row.get(18)?,
        attempts: u32::try_from(row.get::<_, i64>(19)?).unwrap_or(0),
        next_try: row.get(20)?,
        unsure_since: row.get(21)?,
        error_word: row.get(22)?,
        created_at: row.get(23)?,
        updated_at: row.get(24)?,
        has_raw: row.get::<_, i64>(25)? != 0,
    })
}

fn opt_id(id: Option<u64>) -> Result<Option<i64>, StoreError> {
    id.map(|v| super::messages::gmail_id_to_i64(v).map_err(|_| StoreError::IdTooBig))
        .transpose()
}

impl Store {
    /// Starts a draft and returns its number.
    pub fn outbox_create(
        &self,
        account_id: i64,
        draft: &Draft,
        now: i64,
    ) -> Result<i64, StoreError> {
        self.conn.execute(
            "INSERT INTO outbox (account_id, kind, source_gm_msgid, source_gm_thrid, to_list,
                 cc_list, bcc_list, subject, body, in_reply_to, references_list,
                 reply_to_used, state, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'draft', ?13, ?13)",
            params![
                account_id,
                draft.kind.word(),
                opt_id(draft.source_gm_msgid)?,
                opt_id(draft.source_gm_thrid)?,
                draft.to_list,
                draft.cc_list,
                draft.bcc_list,
                draft.subject,
                draft.body,
                draft.in_reply_to,
                draft.references_list,
                draft.reply_to_used,
                now
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// Saves what the person typed. Only a draft can be saved, and only by a
    /// writer that saw the latest revision: a stale window cannot overwrite a
    /// newer one. Returns the new revision.
    pub fn outbox_save(
        &self,
        id: i64,
        revision: i64,
        draft: &Draft,
        now: i64,
    ) -> Result<Result<i64, Refused>, StoreError> {
        let changed = self.conn.execute(
            "UPDATE outbox SET to_list = ?3, cc_list = ?4, bcc_list = ?5, subject = ?6,
                 body = ?7, reply_to_used = ?8, revision = revision + 1, updated_at = ?9
              WHERE id = ?1 AND revision = ?2 AND state = 'draft'",
            params![
                id,
                revision,
                draft.to_list,
                draft.cc_list,
                draft.bcc_list,
                draft.subject,
                draft.body,
                draft.reply_to_used,
                now
            ],
        )?;
        if changed == 1 {
            return Ok(Ok(revision + 1));
        }
        let state = self.outbox_state(id)?;
        Ok(Err(match state {
            Some(State::Draft) => Refused::Changed,
            _ => Refused::WrongState,
        }))
    }

    pub fn outbox_state(&self, id: i64) -> Result<Option<State>, StoreError> {
        let word: Option<String> = self
            .conn
            .query_row("SELECT state FROM outbox WHERE id = ?1", [id], |r| r.get(0))
            .optional()?;
        Ok(word.and_then(|w| State::from_word(&w)))
    }

    pub fn outbox_get(&self, id: i64) -> Result<Option<Row_>, StoreError> {
        Ok(self
            .conn
            .query_row(
                &format!("SELECT {COLUMNS} FROM outbox WHERE id = ?1"),
                [id],
                read_row,
            )
            .optional()?)
    }

    /// Rows in any of these states, oldest first.
    pub fn outbox_list(&self, account_id: i64, states: &[State]) -> Result<Vec<Row_>, StoreError> {
        let words: Vec<String> = states.iter().map(|s| format!("'{}'", s.word())).collect();
        let sql = format!(
            "SELECT {COLUMNS} FROM outbox WHERE account_id = ?1 AND state IN ({})
             ORDER BY updated_at, id",
            words.join(", ")
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let rows = stmt
            .query_map([account_id], read_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn outbox_counts(&self, account_id: i64) -> Result<Counts, StoreError> {
        let mut counts = Counts::default();
        let mut stmt = self
            .conn
            .prepare("SELECT state, count(*) FROM outbox WHERE account_id = ?1 GROUP BY state")?;
        let rows = stmt.query_map([account_id], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?))
        })?;
        for row in rows {
            let (word, n) = row?;
            let n = u32::try_from(n).unwrap_or(0);
            match State::from_word(&word) {
                Some(State::Queued | State::Sending | State::Unsure) => counts.unsent += n,
                Some(State::Held) => counts.held = n,
                Some(State::MaybeSent) => counts.maybe_sent = n,
                Some(State::Failed) => counts.failed = n,
                Some(State::Draft) => counts.drafts = n,
                _ => {}
            }
        }
        Ok(counts)
    }

    /// Draft to queued, in one step: the finished bytes are stored, the
    /// `Message-ID` and `Date` are fixed, and the undo window starts. `raw`
    /// must not hold a Bcc header (the caller builds it without one).
    pub fn outbox_queue(
        &self,
        id: i64,
        message_id: &str,
        date_header: &str,
        raw: &[u8],
        now: i64,
        undo_secs: i64,
    ) -> Result<Result<(), Refused>, StoreError> {
        let changed = self.conn.execute(
            "UPDATE outbox SET state = 'queued', message_id = ?2, date_header = ?3, raw = ?4,
                 queued_at = ?5, send_after = ?5 + ?6, next_try = 0, attempts = 0,
                 error_word = '', unsure_since = NULL, updated_at = ?5
              WHERE id = ?1 AND state = 'draft'",
            params![id, message_id, date_header, raw, now, undo_secs],
        )?;
        Ok(if changed == 1 {
            Ok(())
        } else {
            Err(Refused::WrongState)
        })
    }

    /// Takes a message back, only while it is still queued and its undo
    /// window is open: one `UPDATE`, so a sender that claimed it first wins.
    /// The bytes, `Message-ID` and `Date` are dropped; a new send makes new ones.
    pub fn outbox_undo(&self, id: i64, now: i64) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE outbox SET state = 'draft', raw = NULL, message_id = NULL,
                 date_header = NULL, queued_at = NULL, send_after = NULL,
                 revision = revision + 1, updated_at = ?2
              WHERE id = ?1 AND state = 'queued' AND send_after > ?2",
            params![id, now],
        )?;
        Ok(changed == 1)
    }

    /// Queued rows older than `stale_after` (from `queued_at`) become `held`.
    /// Returns how many.
    pub fn outbox_hold_stale(
        &self,
        account_id: i64,
        now: i64,
        stale_after: i64,
    ) -> Result<u32, StoreError> {
        let changed = self.conn.execute(
            "UPDATE outbox SET state = 'held', updated_at = ?2
              WHERE account_id = ?1 AND state = 'queued' AND queued_at <= ?2 - ?3",
            params![account_id, now, stale_after],
        )?;
        Ok(u32::try_from(changed).unwrap_or(0))
    }

    /// The next due message, claimed with one compare-and-set so an undo or a
    /// second sender cannot also take it. The claim is committed before the
    /// caller connects to the server.
    pub fn outbox_claim_next(
        &self,
        account_id: i64,
        now: i64,
    ) -> Result<Option<ToSend>, StoreError> {
        let candidate: Option<i64> = self
            .conn
            .query_row(
                "SELECT id FROM outbox
                  WHERE account_id = ?1 AND state = 'queued' AND send_after <= ?2
                    AND next_try <= ?2 AND raw IS NOT NULL
                  ORDER BY send_after, id LIMIT 1",
                params![account_id, now],
                |r| r.get(0),
            )
            .optional()?;
        let Some(id) = candidate else {
            return Ok(None);
        };
        let changed = self.conn.execute(
            "UPDATE outbox SET state = 'sending', updated_at = ?2
              WHERE id = ?1 AND state = 'queued' AND send_after <= ?2 AND next_try <= ?2",
            params![id, now],
        )?;
        if changed != 1 {
            return Ok(None);
        }
        Ok(self
            .conn
            .query_row(
                "SELECT id, message_id, raw, to_list, cc_list, bcc_list, attempts
                   FROM outbox WHERE id = ?1",
                [id],
                |r| {
                    Ok(ToSend {
                        id: r.get(0)?,
                        message_id: r.get(1)?,
                        raw: r.get(2)?,
                        to_list: r.get(3)?,
                        cc_list: r.get(4)?,
                        bcc_list: r.get(5)?,
                        attempts: u32::try_from(r.get::<_, i64>(6)?).unwrap_or(0),
                    })
                },
            )
            .optional()?)
    }

    /// When the next queued message will be due, for the sender's sleep.
    pub fn outbox_next_due(&self, account_id: i64) -> Result<Option<i64>, StoreError> {
        Ok(self.conn.query_row(
            "SELECT min(max(send_after, next_try)) FROM outbox
              WHERE account_id = ?1 AND state = 'queued'",
            [account_id],
            |r| r.get(0),
        )?)
    }

    /// Sent: the bytes and the file contents are dropped at the same moment.
    pub fn outbox_mark_sent(&self, id: i64, now: i64) -> Result<bool, StoreError> {
        let tx = self.conn.unchecked_transaction()?;
        let changed = tx.execute(
            "UPDATE outbox SET state = 'sent', sent_at = ?2, updated_at = ?2, raw = NULL,
                 error_word = ''
              WHERE id = ?1 AND state IN ('sending', 'unsure', 'maybe_sent')",
            params![id, now],
        )?;
        if changed == 1 {
            tx.execute(
                "UPDATE outbox_files SET data = NULL WHERE outbox_id = ?1",
                [id],
            )?;
        }
        tx.commit()?;
        Ok(changed == 1)
    }

    /// A failure before the body went out: back to queued after a wait.
    pub fn outbox_retry_later(
        &self,
        id: i64,
        now: i64,
        delay: i64,
        word: &str,
    ) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE outbox SET state = 'queued', attempts = attempts + 1, next_try = ?2 + ?3,
                 error_word = ?4, updated_at = ?2
              WHERE id = ?1 AND state = 'sending'",
            params![id, now, delay, word],
        )?;
        Ok(changed == 1)
    }

    /// Gmail refused for good. The row stays so the person can edit it.
    pub fn outbox_fail(&self, id: i64, now: i64, word: &str) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE outbox SET state = 'failed', error_word = ?3, updated_at = ?2
              WHERE id = ?1 AND state IN ('sending', 'unsure')",
            params![id, now, word],
        )?;
        Ok(changed == 1)
    }

    /// The outcome is not known: Gmail is asked before anything is resent.
    pub fn outbox_mark_unsure(&self, id: i64, now: i64) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE outbox SET state = 'unsure', unsure_since = coalesce(unsure_since, ?2),
                 updated_at = ?2
              WHERE id = ?1 AND state = 'sending'",
            params![id, now],
        )?;
        Ok(changed == 1)
    }

    /// Rows left in `sending` by a process that died: they become `unsure`.
    pub fn outbox_recover_sending(&self, account_id: i64, now: i64) -> Result<u32, StoreError> {
        let changed = self.conn.execute(
            "UPDATE outbox SET state = 'unsure', unsure_since = coalesce(unsure_since, ?2),
                 updated_at = ?2
              WHERE account_id = ?1 AND state = 'sending'",
            params![account_id, now],
        )?;
        Ok(u32::try_from(changed).unwrap_or(0))
    }

    /// Unsure rows, for the sender's check.
    pub fn outbox_unsure(&self, account_id: i64) -> Result<Vec<Row_>, StoreError> {
        self.outbox_list(account_id, &[State::Unsure])
    }

    /// A trusted "not found" after the wait: the person decides.
    pub fn outbox_mark_maybe_sent(&self, id: i64, now: i64) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE outbox SET state = 'maybe_sent', updated_at = ?2
              WHERE id = ?1 AND state = 'unsure'",
            params![id, now],
        )?;
        Ok(changed == 1)
    }

    /// "Send again" for a possibly-sent message: the same bytes and the same
    /// `Message-ID`, no undo window (the person just chose it).
    pub fn outbox_send_again(&self, id: i64, now: i64) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE outbox SET state = 'queued', queued_at = ?2, send_after = ?2, next_try = 0,
                 attempts = 0, unsure_since = NULL, error_word = '', updated_at = ?2
              WHERE id = ?1 AND state IN ('maybe_sent', 'held') AND raw IS NOT NULL",
            params![id, now],
        )?;
        Ok(changed == 1)
    }

    /// "Mark as sent" for a possibly-sent message.
    pub fn outbox_mark_sent_by_person(&self, id: i64, now: i64) -> Result<bool, StoreError> {
        self.outbox_mark_sent(id, now)
    }

    /// Failed, held or possibly sent back to a draft (a new `Message-ID` is
    /// made on the next send).
    pub fn outbox_edit_again(&self, id: i64, now: i64) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE outbox SET state = 'draft', raw = NULL, message_id = NULL, date_header = NULL,
                 queued_at = NULL, send_after = NULL, attempts = 0, next_try = 0,
                 unsure_since = NULL, error_word = '', revision = revision + 1, updated_at = ?2
              WHERE id = ?1 AND state IN ('failed', 'held', 'maybe_sent')",
            params![id, now],
        )?;
        Ok(changed == 1)
    }

    /// Throws a message away but keeps it for [`DISCARD_KEEP_SECS`]. The bytes
    /// go at once; the files stay because a restore needs them. A message the
    /// sender has taken (`sending`, `unsure`) cannot be discarded.
    pub fn outbox_discard(&self, id: i64, now: i64) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE outbox SET state = 'discarded', raw = NULL, discarded_at = ?2,
                 updated_at = ?2
              WHERE id = ?1 AND state IN ('draft', 'queued', 'held', 'failed', 'maybe_sent')",
            params![id, now],
        )?;
        Ok(changed == 1)
    }

    /// Removes a draft that has nothing in it (no address, subject, text or
    /// file): empty drafts are not kept. Returns whether it was removed.
    pub fn outbox_delete_if_empty(&self, id: i64) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "DELETE FROM outbox WHERE id = ?1 AND state = 'draft'
                AND trim(to_list || cc_list || bcc_list || subject) = ''
                AND trim(body) = '' AND kind = 'new'
                AND NOT EXISTS (SELECT 1 FROM outbox_files WHERE outbox_id = ?1)",
            [id],
        )?;
        Ok(changed == 1)
    }

    pub fn outbox_restore(&self, id: i64, now: i64) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "UPDATE outbox SET state = 'draft', message_id = NULL, date_header = NULL,
                 queued_at = NULL, send_after = NULL, discarded_at = NULL,
                 revision = revision + 1, updated_at = ?2
              WHERE id = ?1 AND state = 'discarded'",
            params![id, now],
        )?;
        Ok(changed == 1)
    }

    /// Removes what is no longer needed: discarded rows after their time, sent
    /// rows once sync shows their `Message-ID` or after their time. Returns the
    /// number removed.
    pub fn outbox_purge(&self, account_id: i64, now: i64) -> Result<u32, StoreError> {
        let discarded = self.conn.execute(
            "DELETE FROM outbox WHERE account_id = ?1 AND state = 'discarded'
                AND discarded_at <= ?2 - ?3",
            params![account_id, now, DISCARD_KEEP_SECS],
        )?;
        let sent = self.conn.execute(
            "DELETE FROM outbox WHERE account_id = ?1 AND state = 'sent'
                AND (sent_at <= ?2 - ?3
                     OR (message_id IS NOT NULL AND EXISTS (
                           SELECT 1 FROM messages m
                            WHERE m.account_id = outbox.account_id
                              AND lower(m.message_id_header) = lower(outbox.message_id))))",
            params![account_id, now, SENT_KEEP_SECS],
        )?;
        Ok(u32::try_from(discarded + sent).unwrap_or(0))
    }

    /// The stored message a reply or forward starts from. The text is the
    /// plain part, or the readable version of the HTML part.
    pub fn compose_original(
        &self,
        account_id: i64,
        gm_msgid: u64,
    ) -> Result<Option<crate::compose::Original>, StoreError> {
        let id = super::messages::gmail_id_to_i64(gm_msgid).map_err(|_| StoreError::IdTooBig)?;
        let found = self
            .conn
            .query_row(
                "SELECT gm_thrid, from_addr, reply_to, to_addr, cc_addr, subject, date_header,
                        message_id_header, refs, body_text, body_html
                   FROM messages WHERE account_id = ?1 AND gm_msgid = ?2",
                params![account_id, id],
                |r| {
                    Ok((
                        r.get::<_, i64>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, String>(5)?,
                        r.get::<_, String>(6)?,
                        r.get::<_, String>(7)?,
                        r.get::<_, String>(8)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, String>(10)?,
                    ))
                },
            )
            .optional()?;
        Ok(found.map(
            |(thrid, from, reply_to, to, cc, subject, date, message_id, refs, text, html)| {
                crate::compose::Original {
                    gm_msgid,
                    gm_thrid: super::messages::gmail_id_from_i64(thrid).unwrap_or(0),
                    from,
                    reply_to,
                    to,
                    cc,
                    subject,
                    date,
                    message_id,
                    references: refs,
                    body: crate::compose::readable(&text, &html),
                }
            },
        ))
    }

    /// The id of the account with this address, without making it. For code
    /// that must not write (a read-only connection).
    pub fn ensure_account_read_only(&self, email: &str) -> Result<Option<i64>, StoreError> {
        Ok(self
            .conn
            .query_row("SELECT id FROM accounts WHERE email = ?1", [email], |r| {
                r.get(0)
            })
            .optional()?)
    }

    // ---- attached files ----

    /// Adds a file (its bytes copied into the draft). `data` is `None` for a
    /// forwarded original that is not fetched yet.
    #[allow(clippy::too_many_arguments)]
    pub fn outbox_add_file(
        &self,
        outbox_id: i64,
        name: &str,
        mime: &str,
        size: i64,
        inline: bool,
        data: Option<&[u8]>,
        from: Option<(u64, &str)>,
    ) -> Result<i64, StoreError> {
        let from_msgid = from.map(|(m, _)| opt_id(Some(m))).transpose()?.flatten();
        let position: i64 = self.conn.query_row(
            "SELECT coalesce(max(position), 0) + 1 FROM outbox_files WHERE outbox_id = ?1",
            [outbox_id],
            |r| r.get(0),
        )?;
        self.conn.execute(
            "INSERT INTO outbox_files
                 (outbox_id, name, mime, size, inline, data, from_gm_msgid, from_section, position)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                outbox_id,
                name,
                mime,
                size,
                inline,
                data,
                from_msgid,
                from.map(|(_, s)| s),
                position
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    pub fn outbox_files(&self, outbox_id: i64) -> Result<Vec<FileInfo>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT id, name, mime, size, inline, data IS NOT NULL, from_gm_msgid, from_section
               FROM outbox_files WHERE outbox_id = ?1 ORDER BY position, id",
        )?;
        let rows = stmt
            .query_map([outbox_id], |r| {
                Ok(FileInfo {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    mime: r.get(2)?,
                    size: r.get(3)?,
                    inline: r.get::<_, i64>(4)? != 0,
                    has_data: r.get::<_, i64>(5)? != 0,
                    from_gm_msgid: r
                        .get::<_, Option<i64>>(6)?
                        .and_then(super::messages::gmail_id_from_i64),
                    from_section: r.get(7)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    pub fn outbox_file_data(&self, file_id: i64) -> Result<Option<Vec<u8>>, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT data FROM outbox_files WHERE id = ?1",
                [file_id],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    /// Fills a forwarded original once it has been fetched.
    pub fn outbox_set_file_data(&self, file_id: i64, data: &[u8]) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE outbox_files SET data = ?2, size = ?3 WHERE id = ?1",
            params![file_id, data, data.len() as i64],
        )?;
        Ok(())
    }

    pub fn outbox_remove_file(&self, outbox_id: i64, file_id: i64) -> Result<bool, StoreError> {
        let changed = self.conn.execute(
            "DELETE FROM outbox_files WHERE id = ?1 AND outbox_id = ?2
                AND EXISTS (SELECT 1 FROM outbox WHERE id = ?2 AND state = 'draft')",
            params![file_id, outbox_id],
        )?;
        Ok(changed == 1)
    }

    /// Total bytes of the files with data, for the size limit.
    pub fn outbox_files_bytes(&self, outbox_id: i64) -> Result<i64, StoreError> {
        Ok(self.conn.query_row(
            "SELECT coalesce(sum(size), 0) FROM outbox_files WHERE outbox_id = ?1",
            [outbox_id],
            |r| r.get(0),
        )?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rusqlite::Connection;

    fn store() -> (Store, i64) {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        super::super::schema::migrate(&mut conn).unwrap();
        let store = Store { conn };
        let account = store.add_account("me@example.test").unwrap();
        (store, account)
    }

    fn draft(body: &str) -> Draft {
        Draft {
            to_list: "you@example.test".into(),
            subject: "Hello".into(),
            body: body.into(),
            ..Draft::blank()
        }
    }

    fn queued(store: &Store, account: i64, now: i64) -> i64 {
        let id = store.outbox_create(account, &draft("hi"), now).unwrap();
        store
            .outbox_queue(id, "<a@x>", "Date", b"RAW", now, UNDO_SECS)
            .unwrap()
            .unwrap();
        id
    }

    #[test]
    fn outbox_draft_is_saved_and_a_stale_window_cannot_overwrite() {
        let (store, account) = store();
        let id = store.outbox_create(account, &draft("one"), 100).unwrap();
        let row = store.outbox_get(id).unwrap().unwrap();
        assert_eq!((row.state, row.revision), (State::Draft, 0));
        let r1 = store
            .outbox_save(id, 0, &draft("two"), 101)
            .unwrap()
            .unwrap();
        assert_eq!(r1, 1);
        // A second window still holding revision 0.
        assert_eq!(
            store.outbox_save(id, 0, &draft("stale"), 102).unwrap(),
            Err(Refused::Changed)
        );
        assert_eq!(store.outbox_get(id).unwrap().unwrap().draft.body, "two");
    }

    #[test]
    fn outbox_queue_stores_bytes_and_only_a_draft_can_be_queued() {
        let (store, account) = store();
        let id = store.outbox_create(account, &draft("x"), 100).unwrap();
        store
            .outbox_queue(id, "<m@x>", "D", b"BYTES", 100, UNDO_SECS)
            .unwrap()
            .unwrap();
        let row = store.outbox_get(id).unwrap().unwrap();
        assert_eq!(row.state, State::Queued);
        assert_eq!(row.send_after, Some(100 + UNDO_SECS));
        assert!(row.has_raw);
        // A second queue of the same row (a double key press) does nothing.
        assert_eq!(
            store
                .outbox_queue(id, "<other@x>", "D", b"OTHER", 101, UNDO_SECS)
                .unwrap(),
            Err(Refused::WrongState)
        );
        assert_eq!(
            store.outbox_get(id).unwrap().unwrap().message_id.as_deref(),
            Some("<m@x>")
        );
        // A draft cannot be saved once queued.
        assert_eq!(
            store.outbox_save(id, 0, &draft("late"), 102).unwrap(),
            Err(Refused::WrongState)
        );
    }

    #[test]
    fn outbox_undo_works_only_on_a_queued_row_inside_its_window() {
        let (store, account) = store();
        let id = queued(&store, account, 100);
        // Window over: too late.
        assert!(!store.outbox_undo(id, 100 + UNDO_SECS).unwrap());
        assert_eq!(store.outbox_state(id).unwrap(), Some(State::Queued));
        // Inside the window: back to a draft, bytes and ids gone.
        assert!(store.outbox_undo(id, 105).unwrap());
        let row = store.outbox_get(id).unwrap().unwrap();
        assert_eq!(row.state, State::Draft);
        assert!(!row.has_raw && row.message_id.is_none() && row.date_header.is_none());
        // Undo again: not queued any more.
        assert!(!store.outbox_undo(id, 106).unwrap());
    }

    #[test]
    fn outbox_undo_loses_the_race_against_a_claim_and_the_claim_loses_against_an_undo() {
        let (store, account) = store();
        let id = queued(&store, account, 100);
        // The sender claims at the end of the window; undo then finds a
        // sending row and does nothing.
        let claim = store
            .outbox_claim_next(account, 100 + UNDO_SECS)
            .unwrap()
            .unwrap();
        assert_eq!(claim.id, id);
        assert!(!store.outbox_undo(id, 100 + UNDO_SECS - 1).unwrap());
        assert_eq!(store.outbox_state(id).unwrap(), Some(State::Sending));
        // The other order: undo first, nothing left to claim.
        let id2 = queued(&store, account, 200);
        assert!(store.outbox_undo(id2, 201).unwrap());
        assert!(store.outbox_claim_next(account, 300).unwrap().is_none());
    }

    #[test]
    fn outbox_claim_waits_for_the_window_and_the_retry_time() {
        let (store, account) = store();
        let id = queued(&store, account, 100);
        assert!(store.outbox_claim_next(account, 109).unwrap().is_none());
        assert_eq!(store.outbox_next_due(account).unwrap(), Some(110));
        let got = store.outbox_claim_next(account, 110).unwrap().unwrap();
        assert_eq!((got.id, got.raw.as_slice()), (id, &b"RAW"[..]));
        // Nothing else to claim while it is sending.
        assert!(store.outbox_claim_next(account, 500).unwrap().is_none());
        assert!(store.outbox_retry_later(id, 120, 30, "offline").unwrap());
        assert!(store.outbox_claim_next(account, 149).unwrap().is_none());
        let again = store.outbox_claim_next(account, 150).unwrap().unwrap();
        assert_eq!(again.attempts, 1);
        assert_eq!(again.raw, b"RAW");
    }

    #[test]
    fn outbox_sent_drops_the_bytes_and_the_file_contents_together() {
        let (store, account) = store();
        let id = queued(&store, account, 100);
        let file = store
            .outbox_add_file(id, "a.txt", "text/plain", 3, false, Some(b"abc"), None)
            .unwrap();
        store.outbox_claim_next(account, 200).unwrap().unwrap();
        assert!(store.outbox_mark_sent(id, 201).unwrap());
        let row = store.outbox_get(id).unwrap().unwrap();
        assert_eq!(row.state, State::Sent);
        assert!(!row.has_raw);
        assert_eq!(store.outbox_file_data(file).unwrap(), None);
        // A second "sent" does nothing.
        assert!(!store.outbox_mark_sent(id, 202).unwrap());
    }

    #[test]
    fn outbox_discard_keeps_files_until_purge_and_restore_works() {
        let (store, account) = store();
        let id = store.outbox_create(account, &draft("x"), 100).unwrap();
        let file = store
            .outbox_add_file(id, "a.txt", "text/plain", 3, false, Some(b"abc"), None)
            .unwrap();
        assert!(store.outbox_discard(id, 200).unwrap());
        assert_eq!(
            store.outbox_file_data(file).unwrap().as_deref(),
            Some(&b"abc"[..])
        );
        assert_eq!(
            store
                .outbox_purge(account, 200 + DISCARD_KEEP_SECS - 1)
                .unwrap(),
            0
        );
        assert!(store.outbox_restore(id, 300).unwrap());
        assert_eq!(store.outbox_state(id).unwrap(), Some(State::Draft));
        assert!(store.outbox_discard(id, 400).unwrap());
        assert_eq!(
            store
                .outbox_purge(account, 400 + DISCARD_KEEP_SECS)
                .unwrap(),
            1
        );
        assert!(store.outbox_get(id).unwrap().is_none());
        assert_eq!(store.outbox_file_data(file).unwrap(), None, "cascade");
    }

    #[test]
    fn outbox_a_sending_row_cannot_be_discarded() {
        let (store, account) = store();
        let id = queued(&store, account, 100);
        store.outbox_claim_next(account, 200).unwrap().unwrap();
        assert!(!store.outbox_discard(id, 201).unwrap());
    }

    #[test]
    fn outbox_stale_queued_rows_are_held_and_nothing_goes_out_until_the_person_answers() {
        let (store, account) = store();
        let old = queued(&store, account, 100);
        let fresh = queued(&store, account, 100 + STALE_AFTER_SECS);
        let now = 100 + STALE_AFTER_SECS + 5;
        assert_eq!(
            store
                .outbox_hold_stale(account, now, STALE_AFTER_SECS)
                .unwrap(),
            1
        );
        assert_eq!(store.outbox_state(old).unwrap(), Some(State::Held));
        // Only the fresh one can be claimed.
        let got = store.outbox_claim_next(account, now + 20).unwrap().unwrap();
        assert_eq!(got.id, fresh);
        assert!(
            store
                .outbox_claim_next(account, now + 9999)
                .unwrap()
                .is_none()
        );
        // "Send now" returns it with the same bytes.
        assert!(store.outbox_send_again(old, now + 30).unwrap());
        let got = store.outbox_claim_next(account, now + 30).unwrap().unwrap();
        assert_eq!((got.id, got.raw.as_slice()), (old, &b"RAW"[..]));
    }

    #[test]
    fn outbox_a_row_found_sending_after_a_crash_becomes_unsure_and_is_never_requeued() {
        let (store, account) = store();
        let id = queued(&store, account, 100);
        store.outbox_claim_next(account, 200).unwrap().unwrap();
        assert_eq!(store.outbox_recover_sending(account, 300).unwrap(), 1);
        let row = store.outbox_get(id).unwrap().unwrap();
        assert_eq!((row.state, row.unsure_since), (State::Unsure, Some(300)));
        assert!(store.outbox_claim_next(account, 99999).unwrap().is_none());
        // Not found in Gmail after the wait: the person decides.
        assert!(store.outbox_mark_maybe_sent(id, 500).unwrap());
        assert!(store.outbox_claim_next(account, 99999).unwrap().is_none());
        assert!(store.outbox_send_again(id, 600).unwrap());
        let got = store.outbox_claim_next(account, 600).unwrap().unwrap();
        assert_eq!(got.message_id, "<a@x>", "same Message-ID on a send again");
    }

    #[test]
    fn outbox_edit_again_makes_a_draft_with_no_message_id() {
        let (store, account) = store();
        let id = queued(&store, account, 100);
        store.outbox_claim_next(account, 200).unwrap().unwrap();
        assert!(store.outbox_fail(id, 201, "bad-address").unwrap());
        assert!(store.outbox_edit_again(id, 202).unwrap());
        let row = store.outbox_get(id).unwrap().unwrap();
        assert_eq!(row.state, State::Draft);
        assert!(row.message_id.is_none() && !row.has_raw && row.error_word.is_empty());
    }

    #[test]
    fn outbox_counts_say_what_keeps_the_hidden_copy_alive() {
        let (store, account) = store();
        queued(&store, account, 100);
        let held = queued(&store, account, 100);
        let maybe = queued(&store, account, 100);
        store.outbox_create(account, &draft("d"), 100).unwrap();
        store
            .conn
            .execute("UPDATE outbox SET state='held' WHERE id=?1", [held])
            .unwrap();
        store
            .conn
            .execute("UPDATE outbox SET state='maybe_sent' WHERE id=?1", [maybe])
            .unwrap();
        let c = store.outbox_counts(account).unwrap();
        assert_eq!(
            c,
            Counts {
                unsent: 1,
                held: 1,
                maybe_sent: 1,
                failed: 0,
                drafts: 1
            }
        );
    }

    #[test]
    fn outbox_sent_row_goes_when_sync_shows_its_message_id() {
        let (store, account) = store();
        let id = queued(&store, account, 100);
        store.outbox_claim_next(account, 200).unwrap().unwrap();
        store.outbox_mark_sent(id, 201).unwrap();
        assert_eq!(store.outbox_purge(account, 300).unwrap(), 0);
        store.put_message(account, 5, 5, "s").unwrap();
        store
            .conn
            .execute(
                "UPDATE messages SET message_id_header = '<A@X>' WHERE gm_msgid = 5",
                [],
            )
            .unwrap();
        assert_eq!(store.outbox_purge(account, 300).unwrap(), 1);
    }

    #[test]
    fn outbox_files_have_positions_and_can_be_removed_only_from_a_draft() {
        let (store, account) = store();
        let id = store.outbox_create(account, &draft("x"), 100).unwrap();
        let a = store
            .outbox_add_file(id, "a", "text/plain", 1, false, Some(b"a"), None)
            .unwrap();
        let b = store
            .outbox_add_file(id, "b", "text/plain", 0, false, None, Some((77, "1.2")))
            .unwrap();
        let files = store.outbox_files(id).unwrap();
        assert_eq!(files.iter().map(|f| f.id).collect::<Vec<_>>(), [a, b]);
        assert!(files[0].has_data && !files[1].has_data);
        assert_eq!(files[1].from_gm_msgid, Some(77));
        store.outbox_set_file_data(b, b"bbb").unwrap();
        assert_eq!(store.outbox_files_bytes(id).unwrap(), 4);
        assert!(store.outbox_remove_file(id, a).unwrap());
        store
            .outbox_queue(id, "<q@x>", "D", b"R", 100, UNDO_SECS)
            .unwrap()
            .unwrap();
        assert!(!store.outbox_remove_file(id, b).unwrap());
    }

    #[test]
    fn outbox_original_for_a_reply_is_read_from_the_stored_message() {
        let (store, account) = store();
        store.put_message(account, 7, 70, "Hi").unwrap();
        store
            .conn
            .execute(
                "UPDATE messages SET from_addr = 'A <a@x.test>', message_id_header = '<m@x>',
                     body_html = '<p>Hello <b>there</b></p>' WHERE gm_msgid = 7",
                [],
            )
            .unwrap();
        let o = store.compose_original(account, 7).unwrap().unwrap();
        assert_eq!((o.gm_thrid, o.message_id.as_str()), (70, "<m@x>"));
        assert!(
            o.body.contains("Hello") && !o.body.contains("<p>"),
            "{:?}",
            o.body
        );
        assert!(store.compose_original(account, 8).unwrap().is_none());
    }

    #[test]
    fn outbox_an_empty_new_draft_is_not_kept_but_a_reply_or_one_with_text_is() {
        let (store, account) = store();
        let empty = store.outbox_create(account, &Draft::blank(), 100).unwrap();
        let text = store.outbox_create(account, &draft("x"), 100).unwrap();
        let with_file = store.outbox_create(account, &Draft::blank(), 100).unwrap();
        store
            .outbox_add_file(with_file, "a", "text/plain", 1, false, Some(b"a"), None)
            .unwrap();
        let reply = store
            .outbox_create(
                account,
                &Draft {
                    kind: Kind::Reply,
                    ..Draft::blank()
                },
                100,
            )
            .unwrap();
        assert!(store.outbox_delete_if_empty(empty).unwrap());
        assert!(!store.outbox_delete_if_empty(text).unwrap());
        assert!(!store.outbox_delete_if_empty(with_file).unwrap());
        assert!(!store.outbox_delete_if_empty(reply).unwrap());
        assert!(store.outbox_get(empty).unwrap().is_none());
    }
}
