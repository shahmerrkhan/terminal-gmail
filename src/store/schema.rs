//! Database layout and upgrades.
//!
//! `PRAGMA user_version` holds how many upgrades have run. To change the
//! layout, add one entry at the end of `MIGRATIONS`; never edit an old one.
//! Gmail IDs are unsigned 64-bit numbers and the column is signed, so every ID
//! goes through `messages::gmail_id_to_i64` (a checked conversion) before it is
//! stored. An ID that does not fit is refused, never wrapped.

use rusqlite::{Connection, TransactionBehavior};

use super::StoreError;

/// The preview as migration 6 made it: the start of the text as it is.
macro_rules! raw_preview {
    () => {
        "substr(replace(replace(n.body_text, char(10), ' '), char(9), ' '), 1, 300)"
    };
}

/// The preview since migration 7 (see `preview.rs`).
macro_rules! clean_preview {
    () => {
        "tg_preview(n.body_text)"
    };
}

/// The one definition of a conversation's summary row (migration 6). `$driver`
/// is a sub-query that names the conversations to build: one row from the
/// trigger's `NEW` or `OLD`, or every conversation for the backfill. Only
/// messages not marked removed count. `$preview` is the only part that differs
/// between migrations 6 and 7. Never change what an old migration builds.
/// `$columns` and `$values` are what later migrations add (empty before 8).
macro_rules! thread_rows {
    ($driver:expr, $preview:ident) => {
        thread_rows!($driver, $preview, "", "")
    };
    ($driver:expr, $preview:ident, $columns:expr, $values:expr) => {
        concat!(
            "INSERT INTO threads (account_id, gm_thrid, last_date, last_msgid, msg_count,
                 unread_count, starred, in_inbox, subject, senders, preview, partial",
            $columns,
            ")
             SELECT t.account_id, t.gm_thrid,
                 max(coalesce(m.internal_date, 0)),
                 (SELECT n.gm_msgid FROM messages n
                   WHERE n.account_id = t.account_id AND n.gm_thrid = t.gm_thrid
                     AND n.removed_at IS NULL
                   ORDER BY n.internal_date DESC, n.gm_msgid DESC LIMIT 1),
                 count(*),
                 sum(CASE WHEN m.flags & 9 = 0 THEN 1 ELSE 0 END),
                 max(CASE WHEN m.flags & 4 != 0 THEN 1 ELSE 0 END),
                 max(CASE WHEN instr(char(10) || m.labels || char(10), char(10) || '\\\\Inbox' || char(10)) > 0
                            OR instr(char(10) || m.labels || char(10), char(10) || '\\Inbox' || char(10)) > 0
                          THEN 1 ELSE 0 END),
                 coalesce((SELECT substr(n.subject, 1, 300) FROM messages n
                   WHERE n.account_id = t.account_id AND n.gm_thrid = t.gm_thrid
                     AND n.removed_at IS NULL
                   ORDER BY n.internal_date, n.gm_msgid LIMIT 1), ''),
                 coalesce((SELECT substr(group_concat(f, char(10)), 1, 600) FROM
                    (SELECT n.from_addr AS f FROM messages n
                      WHERE n.account_id = t.account_id AND n.gm_thrid = t.gm_thrid
                        AND n.removed_at IS NULL AND n.from_addr != ''
                      GROUP BY n.from_addr
                      ORDER BY min(n.internal_date), min(n.gm_msgid) LIMIT 5)), ''),
                 coalesce((SELECT ",
            $preview!(),
            "
                   FROM messages n
                   WHERE n.account_id = t.account_id AND n.gm_thrid = t.gm_thrid
                     AND n.removed_at IS NULL
                   ORDER BY n.internal_date DESC, n.gm_msgid DESC LIMIT 1), ''),
                 max(CASE WHEN m.body_state != 1 THEN 1 ELSE 0 END)",
            $values,
            "
             FROM (",
            $driver,
            ") t
             JOIN messages m ON m.account_id = t.account_id AND m.gm_thrid = t.gm_thrid
                            AND m.removed_at IS NULL
             GROUP BY t.account_id, t.gm_thrid;"
        )
    };
}

/// Drops a conversation's row and builds it again from its messages.
macro_rules! rebuild_thread {
    ($account:literal, $thread:literal, $preview:ident) => {
        rebuild_thread!($account, $thread, $preview, "", "")
    };
    ($account:literal, $thread:literal, $preview:ident, $columns:expr, $values:expr) => {
        concat!(
            "DELETE FROM threads WHERE account_id = ",
            $account,
            " AND gm_thrid = ",
            $thread,
            ";",
            thread_rows!(
                concat!(
                    "SELECT ",
                    $account,
                    " AS account_id, ",
                    $thread,
                    " AS gm_thrid"
                ),
                $preview,
                $columns,
                $values
            )
        )
    };
}

/// Is `\Inbox` or `\Sent` a whole line of the labels, in either quoting?
macro_rules! has_label {
    ($alias:literal, $name:literal) => {
        concat!(
            "(instr(char(10) || ",
            $alias,
            ".labels || char(10), char(10) || '\\\\",
            $name,
            "' || char(10)) > 0 OR instr(char(10) || ",
            $alias,
            ".labels || char(10), char(10) || '\\",
            $name,
            "' || char(10)) > 0)"
        )
    };
}

/// The tab of a conversation: that of its newest inbox message.
macro_rules! newest_category {
    ($account:literal, $thread:literal) => {
        concat!(
            "coalesce((SELECT n.category FROM messages n INDEXED BY messages_for_threads
                  WHERE n.account_id = ",
            $account,
            " AND n.gm_thrid = ",
            $thread,
            "
                    AND n.removed_at IS NULL AND ",
            has_label!("n", "Inbox"),
            "
                  ORDER BY n.internal_date DESC, n.gm_msgid DESC LIMIT 1), 0)"
        )
    };
}

/// The columns migration 8 adds to a conversation's row: whether mail in it
/// was sent, and its tab, which is that of its newest inbox message. Both are
/// cheap for most conversations, which matters when one holds thousands of
/// messages: the text is only looked at closely if it says `Sent`, and the
/// newest inbox message is only looked for if some message has a tab. That
/// look-up stays on the narrow index: the columns added late sit behind the
/// message text in the table.
macro_rules! new_columns {
    () => {
        ", sent, category"
    };
}

macro_rules! new_values {
    () => {
        concat!(
            ", max(CASE WHEN instr(m.labels, 'Sent') = 0 THEN 0 WHEN ",
            has_label!("m", "Sent"),
            " THEN 1 ELSE 0 END),
              CASE WHEN max(m.category) = 0 THEN 0 ELSE ",
            newest_category!("t.account_id", "t.gm_thrid"),
            " END"
        )
    };
}

/// One row for every user label on a conversation. `$where` names the
/// messages. A conversation's messages mostly carry the same labels, so each
/// different list is read once, not once for every message.
macro_rules! label_rows {
    ($where:expr) => {
        concat!(
            "INSERT INTO thread_labels (account_id, label, last_date, gm_thrid)
             SELECT h.account_id, j.value, h.last_date, h.gm_thrid
               FROM (SELECT DISTINCT account_id, gm_thrid, labels
                       FROM messages INDEXED BY messages_for_threads
                      WHERE removed_at IS NULL AND labels != ''",
            $where,
            ") n
               JOIN threads h ON h.account_id = n.account_id AND h.gm_thrid = n.gm_thrid
               JOIN json_each(tg_labels(n.labels)) j
              GROUP BY h.account_id, j.value, h.gm_thrid;"
        )
    };
}

/// [`rebuild_thread`] plus what migration 8 keeps for the views.
macro_rules! rebuild_views {
    ($account:literal, $thread:literal) => {
        concat!(
            rebuild_thread!(
                $account,
                $thread,
                clean_preview,
                new_columns!(),
                new_values!()
            ),
            " DELETE FROM thread_labels WHERE account_id = ",
            $account,
            " AND gm_thrid = ",
            $thread,
            ";",
            label_rows!(concat!(
                " AND account_id = ",
                $account,
                " AND gm_thrid = ",
                $thread
            ))
        )
    };
}

/// The flags the screen shows: Gmail's, with the changes still waiting to be
/// sent on top (migration 10).
macro_rules! shown_flags {
    ($alias:literal) => {
        concat!(
            "((",
            $alias,
            ".flags | ",
            $alias,
            ".pending_set) & ~",
            $alias,
            ".pending_clear)"
        )
    };
}

/// Is the message shown at all? Not removed, and no trash waiting (migration
/// 10).
macro_rules! shown {
    ($alias:literal) => {
        concat!(
            $alias,
            ".removed_at IS NULL AND ",
            $alias,
            ".pending_trashed = 0"
        )
    };
}

/// Is the message shown in the inbox (migration 10)?
macro_rules! shown_inbox {
    ($alias:literal) => {
        concat!(
            "(",
            $alias,
            ".pending_archived = 0 AND ",
            has_label!($alias, "Inbox"),
            ")"
        )
    };
}

/// [`newest_category`] of what is shown (migration 10).
macro_rules! shown_category {
    ($account:literal, $thread:literal) => {
        concat!(
            "coalesce((SELECT n.category FROM messages n INDEXED BY messages_for_threads
                  WHERE n.account_id = ",
            $account,
            " AND n.gm_thrid = ",
            $thread,
            " AND ",
            shown!("n"),
            " AND ",
            shown_inbox!("n"),
            "
                  ORDER BY n.internal_date DESC, n.gm_msgid DESC LIMIT 1), 0)"
        )
    };
}

/// The summary rows since migration 10: built from Gmail's state and the
/// waiting changes together. A new definition, because what the older
/// migrations build never changes.
macro_rules! shown_rows {
    ($driver:expr) => {
        concat!(
            "INSERT INTO threads (account_id, gm_thrid, last_date, last_msgid, msg_count,
                 unread_count, starred, in_inbox, subject, senders, preview, partial,
                 sent, category, marker)
             SELECT t.account_id, t.gm_thrid,
                 max(coalesce(m.internal_date, 0)),
                 (SELECT n.gm_msgid FROM messages n
                   WHERE n.account_id = t.account_id AND n.gm_thrid = t.gm_thrid AND ",
            shown!("n"),
            "
                   ORDER BY n.internal_date DESC, n.gm_msgid DESC LIMIT 1),
                 count(*),
                 sum(CASE WHEN ",
            shown_flags!("m"),
            " & 9 = 0 THEN 1 ELSE 0 END),
                 max(CASE WHEN ",
            shown_flags!("m"),
            " & 4 != 0 THEN 1 ELSE 0 END),
                 max(CASE WHEN ",
            shown_inbox!("m"),
            " THEN 1 ELSE 0 END),
                 coalesce((SELECT substr(n.subject, 1, 300) FROM messages n
                   WHERE n.account_id = t.account_id AND n.gm_thrid = t.gm_thrid AND ",
            shown!("n"),
            "
                   ORDER BY n.internal_date, n.gm_msgid LIMIT 1), ''),
                 coalesce((SELECT substr(group_concat(f, char(10)), 1, 600) FROM
                    (SELECT n.from_addr AS f FROM messages n
                      WHERE n.account_id = t.account_id AND n.gm_thrid = t.gm_thrid AND ",
            shown!("n"),
            " AND n.from_addr != ''
                      GROUP BY n.from_addr
                      ORDER BY min(n.internal_date), min(n.gm_msgid) LIMIT 5)), ''),
                 coalesce((SELECT ",
            clean_preview!(),
            "
                   FROM messages n
                   WHERE n.account_id = t.account_id AND n.gm_thrid = t.gm_thrid AND ",
            shown!("n"),
            "
                   ORDER BY n.internal_date DESC, n.gm_msgid DESC LIMIT 1), ''),
                 max(CASE WHEN m.body_state != 1 THEN 1 ELSE 0 END),
                 max(CASE WHEN instr(m.labels, 'Sent') = 0 THEN 0 WHEN ",
            has_label!("m", "Sent"),
            " THEN 1 ELSE 0 END),
                 CASE WHEN max(m.category) = 0 THEN 0 ELSE ",
            shown_category!("t.account_id", "t.gm_thrid"),
            " END,
                 max(m.pending_mark)
             FROM (",
            $driver,
            ") t
             JOIN messages m ON m.account_id = t.account_id AND m.gm_thrid = t.gm_thrid
                            AND ",
            shown!("m"),
            "
             GROUP BY t.account_id, t.gm_thrid;"
        )
    };
}

/// [`rebuild_views`] since migration 10.
macro_rules! rebuild_shown {
    ($account:literal, $thread:literal) => {
        concat!(
            "DELETE FROM threads WHERE account_id = ",
            $account,
            " AND gm_thrid = ",
            $thread,
            ";",
            shown_rows!(concat!(
                "SELECT ",
                $account,
                " AS account_id, ",
                $thread,
                " AS gm_thrid"
            )),
            " DELETE FROM thread_labels WHERE account_id = ",
            $account,
            " AND gm_thrid = ",
            $thread,
            ";
             INSERT INTO thread_labels (account_id, label, last_date, gm_thrid)
             SELECT h.account_id, j.value, h.last_date, h.gm_thrid
               FROM (SELECT DISTINCT account_id, gm_thrid, labels
                       FROM messages INDEXED BY messages_for_threads
                      WHERE removed_at IS NULL AND pending_trashed = 0 AND labels != ''
                        AND account_id = ",
            $account,
            " AND gm_thrid = ",
            $thread,
            ") n
               JOIN threads h ON h.account_id = n.account_id AND h.gm_thrid = n.gm_thrid
               JOIN json_each(tg_labels(n.labels)) j
              GROUP BY h.account_id, j.value, h.gm_thrid;"
        )
    };
}

/// The newest waiting change of one kind for a message: what the screen shows.
macro_rules! newest_change {
    ($what:literal, $account:literal, $msg:literal, $kind:literal) => {
        concat!(
            "coalesce((SELECT ",
            $what,
            " FROM actions a WHERE a.account_id = ",
            $account,
            " AND a.gm_msgid = ",
            $msg,
            " AND a.kind = ",
            $kind,
            " ORDER BY a.id DESC LIMIT 1), 0)"
        )
    };
}

/// Fills a message's `pending_*` columns from its rows in `actions`. A change
/// is marked when it is held or was refused 5 times (`queue::MARK_AFTER`); a
/// marked archive or trash no longer hides the mail. Kinds: 1 read, 2 star,
/// 3 archive, 4 trash.
macro_rules! restate {
    ($account:literal, $msg:literal) => {
        concat!(
            "UPDATE messages SET
                 pending_set = ",
            newest_change!("a.value = 1", $account, $msg, "1"),
            " + 4 * ",
            newest_change!("a.value = 1", $account, $msg, "2"),
            ",
                 pending_clear = ",
            newest_change!("a.value = 0", $account, $msg, "1"),
            " + 4 * ",
            newest_change!("a.value = 0", $account, $msg, "2"),
            ",
                 pending_archived = ",
            newest_change!("a.held = 0 AND a.refusals < 5", $account, $msg, "3"),
            ",
                 pending_trashed = ",
            newest_change!("a.held = 0 AND a.refusals < 5", $account, $msg, "4"),
            ",
                 pending_mark = EXISTS (SELECT 1 FROM actions a WHERE a.account_id = ",
            $account,
            " AND a.gm_msgid = ",
            $msg,
            " AND (a.held = 1 OR a.refusals >= 5))
               WHERE account_id = ",
            $account,
            " AND gm_msgid = ",
            $msg,
            ";"
        )
    };
}

/// The label rows since migration 11: from the labels as shown.
macro_rules! rebuild_labelled {
    ($account:literal, $thread:literal) => {
        concat!(
            "DELETE FROM threads WHERE account_id = ",
            $account,
            " AND gm_thrid = ",
            $thread,
            ";",
            shown_rows!(concat!(
                "SELECT ",
                $account,
                " AS account_id, ",
                $thread,
                " AS gm_thrid"
            )),
            " DELETE FROM thread_labels WHERE account_id = ",
            $account,
            " AND gm_thrid = ",
            $thread,
            ";
             INSERT INTO thread_labels (account_id, label, last_date, gm_thrid)
             SELECT h.account_id, j.value, h.last_date, h.gm_thrid
               FROM (SELECT DISTINCT account_id, gm_thrid,
                            tg_shown_labels(labels, pending_label_add,
                                            pending_label_remove) AS labels
                       FROM messages INDEXED BY messages_for_threads
                      WHERE removed_at IS NULL AND pending_trashed = 0
                        AND (labels != '' OR pending_label_add != '')
                        AND account_id = ",
            $account,
            " AND gm_thrid = ",
            $thread,
            ") n
               JOIN threads h ON h.account_id = n.account_id AND h.gm_thrid = n.gm_thrid
               JOIN json_each(tg_labels(n.labels)) j
              GROUP BY h.account_id, j.value, h.gm_thrid;"
        )
    };
}

/// The labels whose newest waiting change for a message is to add (`1`) or
/// remove (`0`) them, one per line. A failed change is not shown.
macro_rules! waiting_labels {
    ($account:literal, $msg:literal, $value:literal) => {
        concat!(
            "coalesce((SELECT group_concat(a.label, char(10)) FROM actions a
               WHERE a.account_id = ",
            $account,
            " AND a.gm_msgid = ",
            $msg,
            " AND a.kind = 6 AND a.failed = 0 AND a.value = ",
            $value,
            " AND a.id = (SELECT max(b.id) FROM actions b
                   WHERE b.account_id = a.account_id AND b.gm_msgid = a.gm_msgid
                     AND b.kind = 6 AND b.label = a.label AND b.failed = 0)), '')"
        )
    };
}

/// [`restate`] since migration 11: spam (kind 5) hides like trash, labels
/// (kind 6) are listed, and a failed change marks nothing.
macro_rules! restate_labelled {
    ($account:literal, $msg:literal) => {
        concat!(
            "UPDATE messages SET
                 pending_set = ",
            newest_change!("a.value = 1", $account, $msg, "1"),
            " + 4 * ",
            newest_change!("a.value = 1", $account, $msg, "2"),
            ",
                 pending_clear = ",
            newest_change!("a.value = 0", $account, $msg, "1"),
            " + 4 * ",
            newest_change!("a.value = 0", $account, $msg, "2"),
            ",
                 pending_archived = ",
            newest_change!("a.held = 0 AND a.refusals < 5", $account, $msg, "3"),
            ",
                 pending_trashed = max(",
            newest_change!("a.held = 0 AND a.refusals < 5", $account, $msg, "4"),
            ", ",
            newest_change!("a.held = 0 AND a.refusals < 5", $account, $msg, "5"),
            "),
                 pending_label_add = ",
            waiting_labels!($account, $msg, "1"),
            ",
                 pending_label_remove = ",
            waiting_labels!($account, $msg, "0"),
            ",
                 pending_mark = EXISTS (SELECT 1 FROM actions a WHERE a.account_id = ",
            $account,
            " AND a.gm_msgid = ",
            $msg,
            " AND a.failed = 0 AND (a.held = 1 OR a.refusals >= 5))
               WHERE account_id = ",
            $account,
            " AND gm_msgid = ",
            $msg,
            ";"
        )
    };
}

const MIGRATIONS: &[&str] = &[
    // 1: accounts, messages, and the slot for the app password.
    "CREATE TABLE accounts (
         id    INTEGER PRIMARY KEY,
         email TEXT NOT NULL UNIQUE
     );
     CREATE TABLE messages (
         account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
         gm_msgid   INTEGER NOT NULL,
         gm_thrid   INTEGER NOT NULL,
         subject    TEXT NOT NULL DEFAULT '',
         flags      INTEGER NOT NULL DEFAULT 0,
         PRIMARY KEY (account_id, gm_msgid)
     ) WITHOUT ROWID;
     CREATE INDEX messages_by_thread ON messages (account_id, gm_thrid);
     CREATE TABLE secrets (
         name  TEXT PRIMARY KEY,
         value TEXT NOT NULL
     ) WITHOUT ROWID;",
    // 2: what the first download saves. `uid` is only a lookup, never the
    // identity. `body_state` is 0 (no body yet), 1 (stored) or 2 (partly
    // stored: something could not be read). `sync_progress` is written in
    // the same transaction as each batch.
    "ALTER TABLE messages ADD COLUMN uid INTEGER;
     ALTER TABLE messages ADD COLUMN labels TEXT NOT NULL DEFAULT '';
     ALTER TABLE messages ADD COLUMN internal_date INTEGER;
     ALTER TABLE messages ADD COLUMN from_addr TEXT NOT NULL DEFAULT '';
     ALTER TABLE messages ADD COLUMN to_addr TEXT NOT NULL DEFAULT '';
     ALTER TABLE messages ADD COLUMN cc_addr TEXT NOT NULL DEFAULT '';
     ALTER TABLE messages ADD COLUMN reply_to TEXT NOT NULL DEFAULT '';
     ALTER TABLE messages ADD COLUMN date_header TEXT NOT NULL DEFAULT '';
     ALTER TABLE messages ADD COLUMN message_id_header TEXT NOT NULL DEFAULT '';
     ALTER TABLE messages ADD COLUMN in_reply_to TEXT NOT NULL DEFAULT '';
     ALTER TABLE messages ADD COLUMN refs TEXT NOT NULL DEFAULT '';
     ALTER TABLE messages ADD COLUMN structure TEXT NOT NULL DEFAULT '';
     ALTER TABLE messages ADD COLUMN body_text TEXT NOT NULL DEFAULT '';
     ALTER TABLE messages ADD COLUMN body_html TEXT NOT NULL DEFAULT '';
     ALTER TABLE messages ADD COLUMN body_state INTEGER NOT NULL DEFAULT 0;
     ALTER TABLE messages ADD COLUMN attachment_count INTEGER NOT NULL DEFAULT 0;
     CREATE INDEX messages_by_uid ON messages (account_id, uid);
     CREATE TABLE sync_progress (
         account_id INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
         uidvalidity INTEGER NOT NULL DEFAULT 0,
         listed     INTEGER NOT NULL DEFAULT 0,
         saved      INTEGER NOT NULL DEFAULT 0,
         skipped    INTEGER NOT NULL DEFAULT 0,
         complete   INTEGER NOT NULL DEFAULT 0
     );",
    // 3: the app password of the first account gets its own row, named after
    // the address, so a second account cannot overwrite it. It is one
    // statement in the migration's transaction: all or nothing. `OR IGNORE`
    // leaves the old row alone if the new name already exists. SQLite's
    // `lower` and `trim` match what `AccountKey` does for ASCII addresses.
    "UPDATE OR IGNORE secrets
        SET name = 'app_password:' ||
            lower(trim((SELECT email FROM accounts ORDER BY id LIMIT 1)))
      WHERE name = 'app_password'
        AND EXISTS (SELECT 1 FROM accounts);",
    // 4: step 7's daily download budget. `download_log` holds bytes read from
    // Gmail, added up per time slot (`at` is unix seconds, rounded down), so
    // the last 24 hours can be added up again after a restart. `backoff_state`
    // remembers how many throttling errors came in a row and until when the
    // app must stay quiet. Numbers only, never mail.
    "CREATE TABLE download_log (
         account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
         at         INTEGER NOT NULL,
         bytes      INTEGER NOT NULL,
         PRIMARY KEY (account_id, at)
     ) WITHOUT ROWID;
     CREATE TABLE backoff_state (
         account_id    INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
         failures      INTEGER NOT NULL,
         blocked_until INTEGER NOT NULL
     );",
    // 5: step 8a, staying up to date. `removed_at` (unix seconds) marks mail
    // that left All Mail; the copy is kept and the mark is cleared if the mail
    // comes back. `incremental_state` holds the change number (HIGHESTMODSEQ,
    // NULL until the first pass has stored everything), the mailbox's
    // UIDVALIDITY it belongs to, when the last full ID check finished, and how
    // many listed messages are skipped on purpose (too big, unreadable), so
    // they do not make the counts differ forever. Numbers only, never mail.
    "ALTER TABLE messages ADD COLUMN removed_at INTEGER;
     CREATE TABLE incremental_state (
         account_id      INTEGER PRIMARY KEY REFERENCES accounts(id) ON DELETE CASCADE,
         highest_modseq  INTEGER,
         uidvalidity     INTEGER NOT NULL DEFAULT 0,
         last_full_check INTEGER NOT NULL DEFAULT 0,
         skipped         INTEGER NOT NULL DEFAULT 0
     );",
    // 6: step 9, the conversation list. One ready-made row per conversation
    // (`threads`), kept by triggers so no write path can forget it. The list
    // reads only this table. Only messages not marked removed count; a
    // conversation with none left has no row. Filled once from the stored
    // messages. Text is capped so drawing a row is always cheap. Numbers and
    // text of mail only inside the encrypted database, never in a log.
    concat!(
        "CREATE TABLE threads (
             account_id   INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
             gm_thrid     INTEGER NOT NULL,
             last_date    INTEGER NOT NULL,
             last_msgid   INTEGER NOT NULL,
             msg_count    INTEGER NOT NULL,
             unread_count INTEGER NOT NULL,
             starred      INTEGER NOT NULL,
             in_inbox     INTEGER NOT NULL,
             subject      TEXT NOT NULL,
             senders      TEXT NOT NULL,
             preview      TEXT NOT NULL,
             partial      INTEGER NOT NULL,
             PRIMARY KEY (account_id, gm_thrid)
         ) WITHOUT ROWID;
         CREATE INDEX threads_inbox_list
             ON threads (account_id, in_inbox, last_date DESC, gm_thrid DESC);
         -- A narrow copy of what a conversation's row needs, so rebuilding a
         -- row never reads the big text columns of its messages (without it,
         -- a conversation of 2,000 messages makes a download of it crawl).
         CREATE INDEX messages_for_threads ON messages
             (account_id, gm_thrid, removed_at, internal_date, gm_msgid, flags, labels,
              from_addr, subject, body_state);",
        thread_rows!(
            "SELECT DISTINCT account_id, gm_thrid FROM messages",
            raw_preview
        ),
        "CREATE TRIGGER threads_after_insert AFTER INSERT ON messages BEGIN ",
        rebuild_thread!("NEW.account_id", "NEW.gm_thrid", raw_preview),
        " END;
         CREATE TRIGGER threads_after_update AFTER UPDATE OF gm_thrid, flags, labels, subject,
             from_addr, internal_date, body_text, body_state, removed_at ON messages BEGIN ",
        rebuild_thread!("NEW.account_id", "NEW.gm_thrid", raw_preview),
        " END;
         CREATE TRIGGER threads_after_move AFTER UPDATE OF gm_thrid ON messages
             WHEN OLD.gm_thrid IS NOT NEW.gm_thrid BEGIN ",
        rebuild_thread!("OLD.account_id", "OLD.gm_thrid", raw_preview),
        " END;
         CREATE TRIGGER threads_after_delete AFTER DELETE ON messages BEGIN ",
        rebuild_thread!("OLD.account_id", "OLD.gm_thrid", raw_preview),
        " END;"
    ),
    // 7: previews without HTML comments and with character references
    // decoded. The triggers are made again with the new preview, and the
    // previews already saved are redone from the stored text.
    concat!(
        "DROP TRIGGER threads_after_insert;
         DROP TRIGGER threads_after_update;
         DROP TRIGGER threads_after_move;
         DROP TRIGGER threads_after_delete;
         UPDATE threads SET preview = coalesce(
             (SELECT tg_preview(n.body_text) FROM messages n
               WHERE n.account_id = threads.account_id AND n.gm_msgid = threads.last_msgid),
             '');
         CREATE TRIGGER threads_after_insert AFTER INSERT ON messages BEGIN ",
        rebuild_thread!("NEW.account_id", "NEW.gm_thrid", clean_preview),
        " END;
         CREATE TRIGGER threads_after_update AFTER UPDATE OF gm_thrid, flags, labels, subject,
             from_addr, internal_date, body_text, body_state, removed_at ON messages BEGIN ",
        rebuild_thread!("NEW.account_id", "NEW.gm_thrid", clean_preview),
        " END;
         CREATE TRIGGER threads_after_move AFTER UPDATE OF gm_thrid ON messages
             WHEN OLD.gm_thrid IS NOT NEW.gm_thrid BEGIN ",
        rebuild_thread!("OLD.account_id", "OLD.gm_thrid", clean_preview),
        " END;
         CREATE TRIGGER threads_after_delete AFTER DELETE ON messages BEGIN ",
        rebuild_thread!("OLD.account_id", "OLD.gm_thrid", clean_preview),
        " END;"
    ),
    // 8: step 10, tabs and the sidebar. A tab per message and conversation,
    // "was sent" per conversation, the label list from `LIST`, and one row per
    // label of a conversation. The triggers are made again to keep them, and
    // they are filled from the stored mail (all of it in Primary until the
    // category searches have run).
    concat!(
        "ALTER TABLE messages ADD COLUMN category INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE threads ADD COLUMN category INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE threads ADD COLUMN sent INTEGER NOT NULL DEFAULT 0;
         CREATE TABLE gmail_labels (
             account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
             name       TEXT NOT NULL,
             delimiter  TEXT NOT NULL,
             selectable INTEGER NOT NULL,
             PRIMARY KEY (account_id, name)
         ) WITHOUT ROWID;
         CREATE TABLE thread_labels (
             account_id INTEGER NOT NULL REFERENCES accounts(id) ON DELETE CASCADE,
             label      TEXT NOT NULL,
             last_date  INTEGER NOT NULL,
             gm_thrid   INTEGER NOT NULL,
             PRIMARY KEY (account_id, label, gm_thrid)
         ) WITHOUT ROWID;
         CREATE INDEX thread_labels_list
             ON thread_labels (account_id, label, last_date DESC, gm_thrid DESC);
         CREATE INDEX thread_labels_by_thread ON thread_labels (account_id, gm_thrid);
         CREATE INDEX threads_tab_list
             ON threads (account_id, in_inbox, category, last_date DESC, gm_thrid DESC);
         CREATE INDEX threads_all_list
             ON threads (account_id, last_date DESC, gm_thrid DESC);
         CREATE INDEX threads_starred_list
             ON threads (account_id, last_date DESC, gm_thrid DESC) WHERE starred = 1;
         CREATE INDEX threads_sent_list
             ON threads (account_id, last_date DESC, gm_thrid DESC) WHERE sent = 1;
         DROP INDEX messages_for_threads;
         CREATE INDEX messages_for_threads ON messages
             (account_id, gm_thrid, removed_at, internal_date, gm_msgid, flags, labels,
              from_addr, subject, body_state, category);
         -- `uid` first on purpose: with `account_id` first, SQLite picks this
         -- index for a conversation's queries and reads the whole mailbox.
         CREATE INDEX messages_for_categories ON messages
             (uid, account_id, removed_at, category);",
        "DELETE FROM threads;",
        thread_rows!(
            "SELECT DISTINCT account_id, gm_thrid FROM messages",
            clean_preview,
            new_columns!(),
            new_values!()
        ),
        label_rows!(""),
        "DROP TRIGGER threads_after_insert;
         DROP TRIGGER threads_after_update;
         DROP TRIGGER threads_after_move;
         DROP TRIGGER threads_after_delete;
         CREATE TRIGGER threads_after_insert AFTER INSERT ON messages BEGIN ",
        rebuild_views!("NEW.account_id", "NEW.gm_thrid"),
        " END;
         CREATE TRIGGER threads_after_update AFTER UPDATE OF gm_thrid, flags, labels, subject,
             from_addr, internal_date, body_text, body_state, removed_at ON messages BEGIN ",
        rebuild_views!("NEW.account_id", "NEW.gm_thrid"),
        " END;
         CREATE TRIGGER threads_after_move AFTER UPDATE OF gm_thrid ON messages
             WHEN OLD.gm_thrid IS NOT NEW.gm_thrid BEGIN ",
        rebuild_views!("OLD.account_id", "OLD.gm_thrid"),
        " END;
         CREATE TRIGGER threads_after_delete AFTER DELETE ON messages BEGIN ",
        rebuild_views!("OLD.account_id", "OLD.gm_thrid"),
        " END;
         -- Moving between tabs changes one column of the row, so the row is
         -- not built again.
         CREATE TRIGGER threads_after_category AFTER UPDATE OF category ON messages BEGIN
             UPDATE threads SET category = ",
        newest_category!("NEW.account_id", "NEW.gm_thrid"),
        " WHERE account_id = NEW.account_id AND gm_thrid = NEW.gm_thrid;
         END;"
    ),
    // 9: step 12, attachments. What each one is (from `BODYSTRUCTURE`) and,
    // once it has been opened, its bytes. The name is the sender's: it is
    // shown and never used as a path. A table of its own, so big files do not
    // sit in the message rows.
    "CREATE TABLE attachments (
         account_id INTEGER NOT NULL,
         gm_msgid   INTEGER NOT NULL,
         section    TEXT NOT NULL,
         position   INTEGER NOT NULL,
         name       TEXT NOT NULL,
         mime       TEXT NOT NULL,
         transfer   INTEGER NOT NULL,
         octets     INTEGER NOT NULL,
         inline     INTEGER NOT NULL,
         size       INTEGER,
         data       BLOB,
         PRIMARY KEY (account_id, gm_msgid, section),
         FOREIGN KEY (account_id, gm_msgid)
             REFERENCES messages (account_id, gm_msgid) ON DELETE CASCADE
     );",
    // 10: step 13, the queue of the person's changes. `actions` holds one row
    // per message and change until Gmail has accepted it. `flags`, `labels`
    // and `removed_at` stay what Gmail said; the `pending_*` columns, filled
    // from the queue by triggers, are laid over them for the screen.
    concat!(
        "CREATE TABLE actions (
             id         INTEGER PRIMARY KEY AUTOINCREMENT,
             account_id INTEGER NOT NULL,
             gm_msgid   INTEGER NOT NULL,
             grp        INTEGER NOT NULL,
             kind       INTEGER NOT NULL,
             value      INTEGER NOT NULL,
             ready_at   INTEGER NOT NULL,
             retry_at   INTEGER NOT NULL DEFAULT 0,
             refusals   INTEGER NOT NULL DEFAULT 0,
             held       INTEGER NOT NULL DEFAULT 0,
             FOREIGN KEY (account_id, gm_msgid)
                 REFERENCES messages (account_id, gm_msgid) ON DELETE CASCADE
         );
         CREATE INDEX actions_by_message ON actions (account_id, gm_msgid, kind, id);
         ALTER TABLE messages ADD COLUMN pending_set INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE messages ADD COLUMN pending_clear INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE messages ADD COLUMN pending_archived INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE messages ADD COLUMN pending_trashed INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE messages ADD COLUMN pending_mark INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE threads ADD COLUMN marker INTEGER NOT NULL DEFAULT 0;
         DROP INDEX messages_for_threads;
         CREATE INDEX messages_for_threads ON messages
             (account_id, gm_thrid, removed_at, internal_date, gm_msgid, flags, labels,
              from_addr, subject, body_state, category, pending_set, pending_clear,
              pending_archived, pending_trashed, pending_mark);
         DROP TRIGGER threads_after_insert;
         DROP TRIGGER threads_after_update;
         DROP TRIGGER threads_after_move;
         DROP TRIGGER threads_after_delete;
         DROP TRIGGER threads_after_category;
         CREATE TRIGGER threads_after_insert AFTER INSERT ON messages BEGIN ",
        rebuild_shown!("NEW.account_id", "NEW.gm_thrid"),
        " END;
         CREATE TRIGGER threads_after_update AFTER UPDATE OF gm_thrid, flags, labels, subject,
             from_addr, internal_date, body_text, body_state, removed_at, pending_set,
             pending_clear, pending_archived, pending_trashed, pending_mark ON messages BEGIN ",
        rebuild_shown!("NEW.account_id", "NEW.gm_thrid"),
        " END;
         CREATE TRIGGER threads_after_move AFTER UPDATE OF gm_thrid ON messages
             WHEN OLD.gm_thrid IS NOT NEW.gm_thrid BEGIN ",
        rebuild_shown!("OLD.account_id", "OLD.gm_thrid"),
        " END;
         CREATE TRIGGER threads_after_delete AFTER DELETE ON messages BEGIN ",
        rebuild_shown!("OLD.account_id", "OLD.gm_thrid"),
        " END;
         CREATE TRIGGER threads_after_category AFTER UPDATE OF category ON messages BEGIN
             UPDATE threads SET category = ",
        shown_category!("NEW.account_id", "NEW.gm_thrid"),
        " WHERE account_id = NEW.account_id AND gm_thrid = NEW.gm_thrid;
         END;
         CREATE TRIGGER actions_after_insert AFTER INSERT ON actions BEGIN ",
        restate!("NEW.account_id", "NEW.gm_msgid"),
        " END;
         CREATE TRIGGER actions_after_update AFTER UPDATE OF refusals, held ON actions BEGIN ",
        restate!("NEW.account_id", "NEW.gm_msgid"),
        " END;
         CREATE TRIGGER actions_after_delete AFTER DELETE ON actions BEGIN ",
        restate!("OLD.account_id", "OLD.gm_msgid"),
        " END;"
    ),
    // 11: step 14, spam and labels. A label change names its label; `failed`
    // is one whose label Gmail no longer has, kept until the person has seen
    // the error. `labels` stays what Gmail said.
    concat!(
        "ALTER TABLE actions ADD COLUMN label TEXT NOT NULL DEFAULT '';
         ALTER TABLE actions ADD COLUMN failed INTEGER NOT NULL DEFAULT 0;
         ALTER TABLE messages ADD COLUMN pending_label_add TEXT NOT NULL DEFAULT '';
         ALTER TABLE messages ADD COLUMN pending_label_remove TEXT NOT NULL DEFAULT '';
         DROP INDEX actions_by_message;
         CREATE INDEX actions_by_message
             ON actions (account_id, gm_msgid, kind, label, id);
         DROP INDEX messages_for_threads;
         CREATE INDEX messages_for_threads ON messages
             (account_id, gm_thrid, removed_at, internal_date, gm_msgid, flags, labels,
              from_addr, subject, body_state, category, pending_set, pending_clear,
              pending_archived, pending_trashed, pending_mark, pending_label_add,
              pending_label_remove);
         DROP TRIGGER threads_after_insert;
         DROP TRIGGER threads_after_update;
         DROP TRIGGER threads_after_move;
         DROP TRIGGER threads_after_delete;
         DROP TRIGGER actions_after_insert;
         DROP TRIGGER actions_after_update;
         DROP TRIGGER actions_after_delete;
         CREATE TRIGGER threads_after_insert AFTER INSERT ON messages BEGIN ",
        rebuild_labelled!("NEW.account_id", "NEW.gm_thrid"),
        " END;
         CREATE TRIGGER threads_after_update AFTER UPDATE OF gm_thrid, flags, labels, subject,
             from_addr, internal_date, body_text, body_state, removed_at, pending_set,
             pending_clear, pending_archived, pending_trashed, pending_mark,
             pending_label_add, pending_label_remove ON messages BEGIN ",
        rebuild_labelled!("NEW.account_id", "NEW.gm_thrid"),
        " END;
         CREATE TRIGGER threads_after_move AFTER UPDATE OF gm_thrid ON messages
             WHEN OLD.gm_thrid IS NOT NEW.gm_thrid BEGIN ",
        rebuild_labelled!("OLD.account_id", "OLD.gm_thrid"),
        " END;
         CREATE TRIGGER threads_after_delete AFTER DELETE ON messages BEGIN ",
        rebuild_labelled!("OLD.account_id", "OLD.gm_thrid"),
        " END;
         CREATE TRIGGER actions_after_insert AFTER INSERT ON actions BEGIN ",
        restate_labelled!("NEW.account_id", "NEW.gm_msgid"),
        " END;
         CREATE TRIGGER actions_after_update AFTER UPDATE OF refusals, held, failed
             ON actions BEGIN ",
        restate_labelled!("NEW.account_id", "NEW.gm_msgid"),
        " END;
         CREATE TRIGGER actions_after_delete AFTER DELETE ON actions BEGIN ",
        restate_labelled!("OLD.account_id", "OLD.gm_msgid"),
        " END;"
    ),
    // 12: step 14b, restoring mail from Trash. A restore may be for a message
    // this computer never stored, so `actions` loses its foreign key to
    // `messages` (SQLite cannot drop one in place: the table is rebuilt) and
    // gains `gm_thrid`, filled for restores only. Kind 7 is a restore. The
    // rows are copied with their numbers, and the number counter is carried
    // over, so an old row number is never used again. The cascade the old
    // key gave is kept for every change except a restore by a trigger.
    concat!(
        "CREATE TABLE actions_new (
             id         INTEGER PRIMARY KEY AUTOINCREMENT,
             account_id INTEGER NOT NULL,
             gm_msgid   INTEGER NOT NULL,
             grp        INTEGER NOT NULL,
             kind       INTEGER NOT NULL,
             value      INTEGER NOT NULL,
             ready_at   INTEGER NOT NULL,
             retry_at   INTEGER NOT NULL DEFAULT 0,
             refusals   INTEGER NOT NULL DEFAULT 0,
             held       INTEGER NOT NULL DEFAULT 0,
             label      TEXT NOT NULL DEFAULT '',
             failed     INTEGER NOT NULL DEFAULT 0,
             gm_thrid   INTEGER,
             FOREIGN KEY (account_id) REFERENCES accounts (id) ON DELETE CASCADE
         );
         INSERT INTO actions_new
             (id, account_id, gm_msgid, grp, kind, value, ready_at, retry_at, refusals,
              held, label, failed)
         SELECT id, account_id, gm_msgid, grp, kind, value, ready_at, retry_at, refusals,
                held, label, failed
           FROM actions ORDER BY id;
         DELETE FROM sqlite_sequence WHERE name = 'actions_new';
         INSERT INTO sqlite_sequence (name, seq)
             SELECT 'actions_new', seq FROM sqlite_sequence WHERE name = 'actions';
         DROP TABLE actions;
         ALTER TABLE actions_new RENAME TO actions;
         CREATE INDEX actions_by_message
             ON actions (account_id, gm_msgid, kind, label, id);
         CREATE TRIGGER actions_after_insert AFTER INSERT ON actions BEGIN ",
        restate_labelled!("NEW.account_id", "NEW.gm_msgid"),
        " END;
         CREATE TRIGGER actions_after_update AFTER UPDATE OF refusals, held, failed
             ON actions BEGIN ",
        restate_labelled!("NEW.account_id", "NEW.gm_msgid"),
        " END;
         CREATE TRIGGER actions_after_delete AFTER DELETE ON actions BEGIN ",
        restate_labelled!("OLD.account_id", "OLD.gm_msgid"),
        " END;
         CREATE TRIGGER actions_after_message_delete AFTER DELETE ON messages BEGIN
             DELETE FROM actions
              WHERE account_id = OLD.account_id AND gm_msgid = OLD.gm_msgid AND kind != 7;
         END;"
    ),
    // 13: outgoing mail (step 19). One row per message, so a message is never
    // copied between tables. `raw` (the finished bytes, never with a Bcc
    // header) is NULL until the message is queued and again once it is sent or
    // discarded. `bcc_list` is the only place Bcc addresses live. Nothing that
    // exists is changed.
    "CREATE TABLE outbox (
         id              INTEGER PRIMARY KEY AUTOINCREMENT,
         account_id      INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
         kind            TEXT NOT NULL DEFAULT 'new',
         source_gm_msgid INTEGER,
         source_gm_thrid INTEGER,
         to_list         TEXT NOT NULL DEFAULT '',
         cc_list         TEXT NOT NULL DEFAULT '',
         bcc_list        TEXT NOT NULL DEFAULT '',
         subject         TEXT NOT NULL DEFAULT '',
         body            TEXT NOT NULL DEFAULT '',
         in_reply_to     TEXT NOT NULL DEFAULT '',
         references_list TEXT NOT NULL DEFAULT '',
         reply_to_used   INTEGER NOT NULL DEFAULT 0,
         message_id      TEXT,
         date_header     TEXT,
         raw             BLOB,
         state           TEXT NOT NULL DEFAULT 'draft',
         revision        INTEGER NOT NULL DEFAULT 0,
         queued_at       INTEGER,
         send_after      INTEGER,
         attempts        INTEGER NOT NULL DEFAULT 0,
         next_try        INTEGER NOT NULL DEFAULT 0,
         unsure_since    INTEGER,
         error_word      TEXT NOT NULL DEFAULT '',
         created_at      INTEGER NOT NULL,
         updated_at      INTEGER NOT NULL,
         sent_at         INTEGER,
         discarded_at    INTEGER
     );
     CREATE INDEX outbox_by_state ON outbox (account_id, state, send_after);
     CREATE INDEX outbox_by_message_id ON outbox (account_id, message_id);
     CREATE TABLE outbox_files (
         id            INTEGER PRIMARY KEY AUTOINCREMENT,
         outbox_id     INTEGER NOT NULL REFERENCES outbox (id) ON DELETE CASCADE,
         name          TEXT NOT NULL,
         mime          TEXT NOT NULL,
         size          INTEGER NOT NULL DEFAULT 0,
         inline        INTEGER NOT NULL DEFAULT 0,
         data          BLOB,
         from_gm_msgid INTEGER,
         from_section  TEXT,
         position      INTEGER NOT NULL DEFAULT 0
     );
     CREATE INDEX outbox_files_by_outbox ON outbox_files (outbox_id, position);",
    // 14: the focus view. The owner's rules, as they typed them, and what they
    // did with an email: its ID, never its sender or words. `kind` is a number
    // from `store/focus.rs`; `day` is the local day, so several looks in one
    // day are one row. Nothing that exists is changed.
    "CREATE TABLE focus_addresses (
         account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
         address    TEXT NOT NULL,
         PRIMARY KEY (account_id, address)
     ) WITHOUT ROWID;
     CREATE TABLE focus_sets (
         id         INTEGER PRIMARY KEY AUTOINCREMENT,
         account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
         address    TEXT
     );
     CREATE INDEX focus_sets_by_account ON focus_sets (account_id, id);
     CREATE TABLE focus_words (
         id      INTEGER PRIMARY KEY AUTOINCREMENT,
         set_id  INTEGER NOT NULL REFERENCES focus_sets (id) ON DELETE CASCADE,
         blocked INTEGER NOT NULL,
         words   TEXT NOT NULL
     );
     CREATE INDEX focus_words_by_set ON focus_words (set_id, id);
     CREATE TABLE focus_actions (
         account_id INTEGER NOT NULL REFERENCES accounts (id) ON DELETE CASCADE,
         gm_msgid   INTEGER NOT NULL,
         kind       INTEGER NOT NULL,
         day        INTEGER NOT NULL,
         at         INTEGER NOT NULL,
         PRIMARY KEY (account_id, gm_msgid, kind, day)
     ) WITHOUT ROWID;",
];

pub fn latest_version() -> u32 {
    MIGRATIONS.len() as u32
}

pub fn current_version(conn: &Connection) -> Result<u32, StoreError> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

/// Runs the missing upgrades, each in its own transaction. A database from a
/// newer version of the app is refused and left alone.
pub fn migrate(conn: &mut Connection) -> Result<(), StoreError> {
    migrate_with(conn, MIGRATIONS)
}

/// A database as an older build left it (tests only).
#[cfg(test)]
pub(crate) fn migrate_up_to(conn: &mut Connection, version: usize) -> Result<(), StoreError> {
    migrate_with(conn, &MIGRATIONS[..version])
}

fn migrate_with(conn: &mut Connection, migrations: &[&str]) -> Result<(), StoreError> {
    // The triggers call it, so it must be there before any write.
    super::preview::register(conn)?;
    super::labels::register(conn)?;
    let found = current_version(conn)?;
    let known = migrations.len() as u32;
    if found > known {
        return Err(StoreError::NewerSchema { found, known });
    }
    apply_from(conn, migrations, found)
}

/// Runs the upgrades after number `found`. Each one starts by taking the
/// write lock and reading the version again: another copy of the app may have
/// done this step since `found` was read (the database is opened before the
/// writer lock is taken), and a rebuild must not run twice.
fn apply_from(conn: &mut Connection, migrations: &[&str], found: u32) -> Result<(), StoreError> {
    let known = migrations.len() as u32;
    for (index, sql) in migrations.iter().enumerate().skip(found as usize) {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let now = current_version(&tx)?;
        if now > known {
            return Err(StoreError::NewerSchema { found: now, known });
        }
        if now as usize > index {
            continue;
        }
        tx.execute_batch(sql)?;
        tx.pragma_update(None, "user_version", index as u32 + 1)?;
        tx.commit()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn store_schema_new_database_gets_latest_version() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn).unwrap();
        assert_eq!(current_version(&conn).unwrap(), latest_version());
    }

    #[test]
    fn store_schema_later_upgrade_keeps_data() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn).unwrap();
        conn.execute("INSERT INTO accounts (email) VALUES ('a@example.test')", [])
            .unwrap();
        let mut more = MIGRATIONS.to_vec();
        more.push("CREATE TABLE extra (id INTEGER PRIMARY KEY);");
        migrate_with(&mut conn, &more).unwrap();
        assert_eq!(current_version(&conn).unwrap(), latest_version() + 1);
        let count: i64 = conn
            .query_row("SELECT count(*) FROM accounts", [], |r| r.get(0))
            .unwrap();
        assert_eq!(count, 1);
    }

    #[test]
    fn store_schema_failed_upgrade_changes_nothing() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate(&mut conn).unwrap();
        let mut bad = MIGRATIONS.to_vec();
        bad.push("CREATE TABLE half (id INTEGER); THIS IS NOT SQL;");
        assert!(migrate_with(&mut conn, &bad).is_err());
        assert_eq!(current_version(&conn).unwrap(), latest_version());
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'half'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
    }

    /// A database as it was after migration 1, with one account and the old
    /// shared password row.
    fn old_database(with_account: bool) -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate_with(&mut conn, &MIGRATIONS[..1]).unwrap();
        if with_account {
            conn.execute(
                "INSERT INTO accounts (email) VALUES ('Me@Example.test')",
                [],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO secrets (name, value) VALUES ('app_password', 'the-old-value')",
            [],
        )
        .unwrap();
        conn
    }

    fn secret_names(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM secrets ORDER BY name")
            .unwrap();
        stmt.query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn store_schema_3_renames_the_password_row_after_the_account() {
        let mut conn = old_database(true);
        migrate(&mut conn).unwrap();
        assert_eq!(secret_names(&conn), vec!["app_password:me@example.test"]);
        let value: String = conn
            .query_row("SELECT value FROM secrets", [], |r| r.get(0))
            .unwrap();
        assert_eq!(value, "the-old-value");
    }

    #[test]
    fn store_schema_3_matches_the_name_the_code_uses() {
        let mut conn = old_database(true);
        migrate(&mut conn).unwrap();
        let key = crate::secrets::AccountKey::new("Me@Example.test").unwrap();
        assert_eq!(secret_names(&conn), vec![key.row_name()]);
    }

    #[test]
    fn store_schema_3_keeps_the_old_row_when_the_new_name_exists() {
        let mut conn = old_database(true);
        conn.execute(
            "INSERT INTO secrets (name, value) VALUES ('app_password:me@example.test', 'newer')",
            [],
        )
        .unwrap();
        migrate(&mut conn).unwrap();
        assert_eq!(
            secret_names(&conn),
            vec!["app_password", "app_password:me@example.test"]
        );
        assert_eq!(current_version(&conn).unwrap(), latest_version());
    }

    #[test]
    fn store_schema_3_leaves_a_database_without_an_account_alone() {
        let mut conn = old_database(false);
        migrate(&mut conn).unwrap();
        assert_eq!(secret_names(&conn), vec!["app_password"]);
    }

    /// Every row of a query, each column written out.
    fn dump(conn: &Connection, sql: &str) -> Vec<String> {
        let mut stmt = conn.prepare(sql).unwrap();
        let n = stmt.column_count();
        stmt.query_map([], |row| {
            Ok((0..n)
                .map(|i| format!("{:?}", row.get_ref(i).unwrap()))
                .collect::<Vec<_>>()
                .join("|"))
        })
        .unwrap()
        .map(Result::unwrap)
        .collect()
    }

    const OLD_ACTIONS: &str = "SELECT id, account_id, gm_msgid, grp, kind, value, ready_at, \
        retry_at, refusals, held, label, failed FROM actions ORDER BY id";
    const PENDING: &str = "SELECT gm_msgid, pending_set, pending_clear, pending_archived, \
        pending_trashed, pending_mark, pending_label_add, pending_label_remove \
        FROM messages ORDER BY gm_msgid";
    const SHOWN: &str = "SELECT gm_thrid, subject, msg_count, unread_count, in_inbox, marker \
        FROM threads ORDER BY gm_thrid";

    /// A version 11 database with unsent changes of every kind: held, refused,
    /// waiting to retry and failed ones, several groups, and a highest row
    /// number that was used and then deleted.
    fn version_11_with_changes() -> Connection {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.execute_batch("PRAGMA foreign_keys = ON;").unwrap();
        migrate_with(&mut conn, &MIGRATIONS[..11]).unwrap();
        conn.execute_batch(
            r#"INSERT INTO accounts (email) VALUES ('a@example.test');
               INSERT INTO messages (account_id, gm_msgid, gm_thrid, subject, labels, flags)
               VALUES (1, 1, 10, 'one', '\\Inbox' || char(10) || 'Work', 0),
                      (1, 2, 20, 'two', '\\Inbox', 1),
                      (1, 3, 30, 'three', 'Work', 0);
               INSERT INTO actions
                   (id, account_id, gm_msgid, grp, kind, value, ready_at, retry_at,
                    refusals, held, label, failed)
               VALUES (1, 1, 1, 1, 1, 1, 100, 0, 0, 0, '', 0),
                      (2, 1, 1, 1, 2, 1, 100, 0, 0, 0, '', 0),
                      (3, 1, 2, 2, 3, 1, 100, 0, 0, 0, '', 0),
                      (4, 1, 2, 3, 4, 1, 100, 0, 5, 0, '', 0),
                      (5, 1, 3, 4, 5, 1, 100, 0, 0, 1, '', 0),
                      (6, 1, 3, 5, 6, 1, 100, 0, 0, 0, 'New', 0),
                      (7, 1, 1, 5, 6, 0, 100, 0, 0, 0, 'Work', 0),
                      (8, 1, 2, 6, 6, 1, 100, 900, 2, 0, 'Gone', 1),
                      (9, 1, 3, 7, 1, 0, 100, 0, 0, 0, '', 0);
               DELETE FROM actions WHERE id = 9;"#,
        )
        .unwrap();
        conn
    }

    #[test]
    fn trash_migration_12_keeps_every_unsent_change_and_what_the_screen_shows() {
        let mut conn = version_11_with_changes();
        let (actions, pending, shown) = (
            dump(&conn, OLD_ACTIONS),
            dump(&conn, PENDING),
            dump(&conn, SHOWN),
        );
        assert_eq!(actions.len(), 8);
        let next = |conn: &Connection| -> i64 {
            conn.query_row(
                "SELECT id FROM actions WHERE failed = 0 AND ready_at < 200 AND retry_at <= 200
                 ORDER BY id LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        let first = next(&conn);
        migrate_with(&mut conn, &MIGRATIONS[..12]).unwrap();
        assert_eq!(current_version(&conn).unwrap(), 12);
        assert_eq!(dump(&conn, OLD_ACTIONS), actions);
        assert_eq!(dump(&conn, PENDING), pending);
        assert_eq!(dump(&conn, SHOWN), shown);
        assert_eq!(next(&conn), first);
        let thread_ids: i64 = conn
            .query_row("SELECT count(gm_thrid) FROM actions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(thread_ids, 0, "NULL on every old row");
        assert!(dump(&conn, "PRAGMA foreign_key_check").is_empty());
        // The row number that was used and deleted is not used again.
        conn.execute(
            "INSERT INTO actions (account_id, gm_msgid, grp, kind, value, ready_at)
             VALUES (1, 3, 8, 1, 1, 100)",
            [],
        )
        .unwrap();
        assert_eq!(conn.last_insert_rowid(), 10);
        // The triggers still lay changes over the message.
        let state = |conn: &Connection| -> (i64, i64) {
            conn.query_row(
                "SELECT pending_set, pending_mark FROM messages WHERE gm_msgid = 3",
                [],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
        };
        assert_eq!(state(&conn), (1, 1), "the new read, and the held spam");
        conn.execute("DELETE FROM actions WHERE id = 5", [])
            .unwrap();
        assert_eq!(state(&conn), (1, 0));
        conn.execute("UPDATE actions SET refusals = 5 WHERE id = 10", [])
            .unwrap();
        assert_eq!(state(&conn), (1, 1));
        conn.execute("DELETE FROM actions WHERE id IN (6, 10)", [])
            .unwrap();
        assert_eq!(state(&conn), (0, 0));
    }

    #[test]
    fn trash_migration_12_a_restore_may_name_mail_that_is_not_stored_and_the_cascade_stays() {
        let mut conn = version_11_with_changes();
        migrate_with(&mut conn, &MIGRATIONS[..12]).unwrap();
        conn.execute(
            "INSERT INTO actions (account_id, gm_msgid, gm_thrid, grp, kind, value, ready_at)
             VALUES (1, 777, 700, 9, 7, 1, 100), (1, 1, 10, 9, 7, 1, 100)",
            [],
        )
        .unwrap();
        // Deleting a message takes its other changes with it, not a restore.
        conn.execute("DELETE FROM messages WHERE gm_msgid = 1", [])
            .unwrap();
        let left = dump(&conn, "SELECT gm_msgid, kind FROM actions ORDER BY id");
        assert!(left.iter().all(|l| !l.starts_with("Integer(1)|Integer(1)")));
        assert!(
            left.contains(&"Integer(1)|Integer(7)".to_string()),
            "{left:?}"
        );
        assert!(left.contains(&"Integer(777)|Integer(7)".to_string()));
        assert_eq!(
            left.iter().filter(|l| l.starts_with("Integer(1)|")).count(),
            1
        );
        // A deleted account takes its changes with it.
        conn.execute("DELETE FROM accounts WHERE id = 1", [])
            .unwrap();
        assert!(dump(&conn, "SELECT id FROM actions").is_empty());
    }

    #[test]
    fn trash_migration_12_a_broken_upgrade_leaves_version_11_and_every_row() {
        let mut conn = version_11_with_changes();
        let before = (
            dump(&conn, OLD_ACTIONS),
            dump(&conn, PENDING),
            dump(&conn, "SELECT name FROM sqlite_master ORDER BY type, name"),
        );
        // Bad SQL inside migration 12 itself, after its drop and rename.
        let broken = format!("{} THIS IS NOT SQL;", MIGRATIONS[11]);
        let mut bad = MIGRATIONS.to_vec();
        bad[11] = &broken;
        assert!(migrate_with(&mut conn, &bad).is_err());
        assert_eq!(current_version(&conn).unwrap(), 11);
        let after = (
            dump(&conn, OLD_ACTIONS),
            dump(&conn, PENDING),
            dump(&conn, "SELECT name FROM sqlite_master ORDER BY type, name"),
        );
        assert_eq!(after, before, "rows, index, triggers and tables");
        // And the good migration still runs afterwards.
        migrate_with(&mut conn, &MIGRATIONS[..12]).unwrap();
        assert_eq!(current_version(&conn).unwrap(), 12);
        assert_eq!(dump(&conn, OLD_ACTIONS), before.0);
    }

    #[test]
    fn trash_migration_12_runs_once_even_if_another_copy_did_it_meanwhile() {
        let mut conn = version_11_with_changes();
        migrate_with(&mut conn, &MIGRATIONS[..12]).unwrap();
        conn.execute(
            "INSERT INTO actions (account_id, gm_msgid, gm_thrid, grp, kind, value, ready_at)
             VALUES (1, 777, 700, 9, 7, 1, 100)",
            [],
        )
        .unwrap();
        // A copy that read version 11 before the first one finished.
        apply_from(&mut conn, &MIGRATIONS[..12], 11).unwrap();
        assert_eq!(current_version(&conn).unwrap(), 12);
        let thread: i64 = conn
            .query_row("SELECT gm_thrid FROM actions WHERE kind = 7", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(thread, 700, "a second rebuild would have blanked it");
    }

    #[test]
    fn trash_migration_12_two_copies_starting_together_both_succeed() {
        let path = std::env::temp_dir().join(format!("tg-mig12-{}.db", std::process::id()));
        let _ = std::fs::remove_file(&path);
        {
            let mut conn = Connection::open(&path).unwrap();
            migrate_with(&mut conn, &MIGRATIONS[..11]).unwrap();
            conn.execute_batch(
                "INSERT INTO accounts (email) VALUES ('a@example.test');
                 INSERT INTO messages (account_id, gm_msgid, gm_thrid) VALUES (1, 1, 10);
                 INSERT INTO actions (account_id, gm_msgid, grp, kind, value, ready_at)
                 VALUES (1, 1, 1, 1, 1, 0);",
            )
            .unwrap();
        }
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(2));
        let handles: Vec<_> = (0..2)
            .map(|_| {
                let (path, barrier) = (path.clone(), barrier.clone());
                std::thread::spawn(move || {
                    let mut conn = Connection::open(&path).unwrap();
                    barrier.wait();
                    migrate_with(&mut conn, &MIGRATIONS[..12])
                })
            })
            .collect();
        for handle in handles {
            handle.join().unwrap().unwrap();
        }
        let conn = Connection::open(&path).unwrap();
        assert_eq!(current_version(&conn).unwrap(), 12);
        assert_eq!(
            dump(&conn, "SELECT id, kind FROM actions"),
            ["Integer(1)|Integer(1)"]
        );
        let _ = std::fs::remove_file(&path);
    }

    const ALL_OLD_ROWS: &str = "SELECT 'a', id, email FROM accounts \
        UNION ALL SELECT 'm', gm_msgid, subject FROM messages \
        UNION ALL SELECT 'q', id, kind FROM actions ORDER BY 1, 2";

    #[test]
    fn outbox_migration_13_keeps_every_old_row_and_adds_the_tables() {
        let mut conn = version_11_with_changes();
        migrate_with(&mut conn, &MIGRATIONS[..12]).unwrap();
        let before = dump(&conn, ALL_OLD_ROWS);
        assert!(!before.is_empty());
        let tables = |conn: &Connection| -> Vec<String> {
            let mut stmt = conn
                .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
                .unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        let tables_before = tables(&conn);
        migrate_with(&mut conn, &MIGRATIONS[..13]).unwrap();
        assert_eq!(current_version(&conn).unwrap(), 13);
        assert_eq!(dump(&conn, ALL_OLD_ROWS), before);
        let added: Vec<String> = tables(&conn)
            .into_iter()
            .filter(|t| !tables_before.contains(t))
            .collect();
        assert_eq!(added, ["outbox", "outbox_files"]);
    }

    #[test]
    fn outbox_migration_13_a_broken_upgrade_leaves_version_12_and_every_row() {
        let mut conn = version_11_with_changes();
        migrate_with(&mut conn, &MIGRATIONS[..12]).unwrap();
        let before = (
            dump(&conn, ALL_OLD_ROWS),
            dump(
                &conn,
                "SELECT type, name FROM sqlite_master ORDER BY type, name",
            ),
        );
        let broken = format!("{} THIS IS NOT SQL;", MIGRATIONS[12]);
        let mut bad = MIGRATIONS.to_vec();
        bad[12] = &broken;
        assert!(migrate_with(&mut conn, &bad).is_err());
        assert_eq!(current_version(&conn).unwrap(), 12);
        let after = (
            dump(&conn, ALL_OLD_ROWS),
            dump(
                &conn,
                "SELECT type, name FROM sqlite_master ORDER BY type, name",
            ),
        );
        assert_eq!(after, before, "no half-made outbox table is left");
        migrate_with(&mut conn, &MIGRATIONS[..13]).unwrap();
        assert_eq!(current_version(&conn).unwrap(), 13);
        assert_eq!(dump(&conn, ALL_OLD_ROWS), before.0);
    }

    #[test]
    fn outbox_migration_13_older_code_refuses_the_database_and_changes_nothing() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate_with(&mut conn, &MIGRATIONS[..13]).unwrap();
        assert_eq!(current_version(&conn).unwrap(), 13);
        conn.execute("INSERT INTO accounts (email) VALUES ('a@example.test')", [])
            .unwrap();
        let before = dump(
            &conn,
            "SELECT type, name, sql FROM sqlite_master ORDER BY name",
        );
        // A build that knows only the first twelve migrations is "older code".
        let result = migrate_with(&mut conn, &MIGRATIONS[..12]);
        assert!(matches!(
            result,
            Err(StoreError::NewerSchema {
                found: 13,
                known: 12
            })
        ));
        assert_eq!(current_version(&conn).unwrap(), 13);
        assert_eq!(
            dump(
                &conn,
                "SELECT type, name, sql FROM sqlite_master ORDER BY name"
            ),
            before
        );
        let message = result.unwrap_err().to_string();
        assert!(message.contains("update tgm"), "{message}");
    }

    /// Every row of every table, with the table's name.
    fn every_row(conn: &Connection) -> Vec<String> {
        let mut stmt = conn
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap();
        let names: Vec<String> = stmt
            .query_map([], |r| r.get(0))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        names
            .iter()
            .flat_map(|name| {
                dump(conn, &format!("SELECT * FROM {name}"))
                    .into_iter()
                    .map(move |row| format!("{name}: {row}"))
            })
            .collect()
    }

    /// Everything that was there before version 14, made the same way.
    const OLD_LAYOUT: &str = "SELECT type, name, sql FROM sqlite_master \
        WHERE tbl_name NOT LIKE 'focus_%' ORDER BY type, name";

    fn version_13_with_mail() -> Connection {
        let mut conn = version_11_with_changes();
        migrate_with(&mut conn, &MIGRATIONS[..13]).unwrap();
        conn.execute_batch(
            "INSERT INTO outbox (account_id, subject, created_at, updated_at)
             VALUES (1, 'waiting', 5, 5);",
        )
        .unwrap();
        conn
    }

    #[test]
    fn focus_migration_14_keeps_every_old_row_and_adds_empty_tables() {
        let mut conn = version_13_with_mail();
        let before = (every_row(&conn), dump(&conn, OLD_LAYOUT));
        assert!(before.0.iter().any(|r| r.starts_with("messages: ")));
        assert!(before.0.iter().any(|r| r.starts_with("outbox: ")));
        migrate(&mut conn).unwrap();
        assert_eq!(current_version(&conn).unwrap(), 14);
        // The new tables are empty, so they add no row here.
        assert_eq!((every_row(&conn), dump(&conn, OLD_LAYOUT)), before);
        let added = "SELECT name FROM sqlite_master \
            WHERE type = 'table' AND name LIKE 'focus_%'";
        assert_eq!(dump(&conn, added).len(), 4);
    }

    #[test]
    fn focus_migration_14_a_broken_upgrade_leaves_version_13_and_every_row() {
        let mut conn = version_13_with_mail();
        let layout = "SELECT type, name, sql FROM sqlite_master ORDER BY type, name";
        let before = (every_row(&conn), dump(&conn, layout));
        let broken = format!("{} THIS IS NOT SQL;", MIGRATIONS[13]);
        let mut bad = MIGRATIONS.to_vec();
        bad[13] = &broken;
        assert!(migrate_with(&mut conn, &bad).is_err());
        assert_eq!(current_version(&conn).unwrap(), 13);
        assert_eq!((every_row(&conn), dump(&conn, layout)), before);
        migrate(&mut conn).unwrap();
        assert_eq!(current_version(&conn).unwrap(), 14);
    }

    #[test]
    fn store_schema_newer_database_is_refused() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
        assert!(matches!(
            migrate(&mut conn),
            Err(StoreError::NewerSchema { found: 99, .. })
        ));
    }

    #[test]
    fn attachments_upgrade_from_version_8_keeps_the_mail() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate_with(&mut conn, &MIGRATIONS[..8]).unwrap();
        conn.execute_batch(
            r#"INSERT INTO accounts (email) VALUES ('a@example.test');
               INSERT INTO messages (account_id, gm_msgid, gm_thrid, subject, attachment_count)
               VALUES (1, 1, 10, 'kept', 2);"#,
        )
        .unwrap();
        migrate(&mut conn).unwrap();
        assert_eq!(current_version(&conn).unwrap(), latest_version());
        let kept: (String, i64, i64) = conn
            .query_row(
                "SELECT subject, attachment_count, (SELECT count(*) FROM attachments)
                   FROM messages",
                [],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(kept, ("kept".to_string(), 2, 0));
    }

    /// The database of the step 9 build, with mail in it, gets its views.
    #[test]
    fn labels_upgrade_from_version_7_fills_the_views_and_keeps_the_rows() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate_with(&mut conn, &MIGRATIONS[..7]).unwrap();
        conn.execute_batch(
            r#"INSERT INTO accounts (email) VALUES ('a@example.test');
               INSERT INTO messages (account_id, gm_msgid, gm_thrid, labels, subject, internal_date)
               VALUES (1, 1, 10, '\\Inbox' || char(10) || 'Work', 'kept', 100),
                      (1, 2, 10, '\\Sent' || char(10) || 'Say \"hi\"', 'x', 200),
                      (1, 3, 11, 'Work', 'y', 300);"#,
        )
        .unwrap();
        migrate(&mut conn).unwrap();
        assert_eq!(current_version(&conn).unwrap(), latest_version());
        let rows = |sql: &str| -> Vec<String> {
            let mut stmt = conn.prepare(sql).unwrap();
            stmt.query_map([], |r| r.get(0))
                .unwrap()
                .map(Result::unwrap)
                .collect()
        };
        assert_eq!(
            rows(
                "SELECT gm_thrid || ' ' || in_inbox || sent || category || ' ' || msg_count
                   FROM threads ORDER BY gm_thrid"
            ),
            ["10 110 2", "11 000 1"]
        );
        assert_eq!(
            rows(
                "SELECT label || ' ' || gm_thrid || ' ' || last_date FROM thread_labels
                  ORDER BY label, gm_thrid"
            ),
            ["Say \"hi\" 10 200", "Work 10 200", "Work 11 300"]
        );
        assert_eq!(
            rows("SELECT subject FROM messages WHERE gm_msgid = 1"),
            ["kept"]
        );
    }

    #[test]
    fn actions_upgrade_from_version_9_keeps_mail_and_attachments() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate_with(&mut conn, &MIGRATIONS[..9]).unwrap();
        conn.execute_batch(
            r#"INSERT INTO accounts (email) VALUES ('a@example.test');
               INSERT INTO messages (account_id, gm_msgid, gm_thrid, subject, labels, flags)
               VALUES (1, 1, 10, 'kept', '\\Inbox' || char(10) || 'Work', 0);
               INSERT INTO attachments (account_id, gm_msgid, section, position, name, mime,
                   transfer, octets, inline, size, data)
               VALUES (1, 1, '2', 0, 'a.pdf', 'application/pdf', 1, 4, 0, 3, x'010203');"#,
        )
        .unwrap();
        let summary = |conn: &Connection| -> String {
            conn.query_row(
                "SELECT subject || ' ' || msg_count || unread_count || in_inbox
                   || (SELECT count(*) FROM thread_labels) || (SELECT count(*) FROM attachments)
                   FROM threads",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        let before = summary(&conn);
        migrate(&mut conn).unwrap();
        assert_eq!(current_version(&conn).unwrap(), latest_version());
        assert_eq!(summary(&conn), before);
        // The new triggers work on the old mail.
        conn.execute(
            "INSERT INTO actions (account_id, gm_msgid, grp, kind, value, ready_at)
             VALUES (1, 1, 1, 1, 1, 0)",
            [],
        )
        .unwrap();
        assert_eq!(summary(&conn), "kept 10111");
        assert_eq!(before, "kept 11111");
    }

    #[test]
    fn labels_upgrade_from_version_10_keeps_mail_and_queued_changes() {
        let mut conn = Connection::open_in_memory().unwrap();
        migrate_with(&mut conn, &MIGRATIONS[..10]).unwrap();
        conn.execute_batch(
            r#"INSERT INTO accounts (email) VALUES ('a@example.test');
               INSERT INTO messages (account_id, gm_msgid, gm_thrid, subject, labels, flags)
               VALUES (1, 1, 10, 'kept', '\\Inbox' || char(10) || 'Work', 0);
               INSERT INTO actions (account_id, gm_msgid, grp, kind, value, ready_at)
               VALUES (1, 1, 1, 1, 1, 0);"#,
        )
        .unwrap();
        migrate(&mut conn).unwrap();
        assert_eq!(current_version(&conn).unwrap(), latest_version());
        let row = |conn: &Connection| -> String {
            conn.query_row(
                "SELECT subject || ' ' || unread_count || ' '
                   || (SELECT group_concat(label) FROM thread_labels) || ' '
                   || (SELECT count(*) FROM actions) FROM threads",
                [],
                |r| r.get(0),
            )
            .unwrap()
        };
        assert_eq!(row(&conn), "kept 0 Work 1");
        // The new triggers work on the old mail.
        conn.execute(
            "INSERT INTO actions (account_id, gm_msgid, grp, kind, value, ready_at, label)
             VALUES (1, 1, 2, 6, 0, 0, 'Work'), (1, 1, 2, 6, 1, 0, 'New')",
            [],
        )
        .unwrap();
        assert_eq!(row(&conn), "kept 0 New 3");
        // A message with no labels at all can be given one.
        conn.execute_batch(
            "INSERT INTO messages (account_id, gm_msgid, gm_thrid) VALUES (1, 2, 20);
             INSERT INTO actions (account_id, gm_msgid, grp, kind, value, ready_at, label)
             VALUES (1, 2, 3, 6, 1, 0, 'Bare');",
        )
        .unwrap();
        let bare: i64 = conn
            .query_row(
                "SELECT gm_thrid FROM thread_labels WHERE label = 'Bare'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(bare, 20);
    }
}
