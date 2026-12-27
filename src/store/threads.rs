//! Reading the conversation list (step 9).
//!
//! The list reads only the `threads` table, which database triggers keep up
//! to date (migration 6). Only the rows asked for are read. The text in these
//! rows is mail: never log it.

use std::collections::HashMap;

use rusqlite::types::Value;
use rusqlite::{OptionalExtension, Row, params};

use super::labels::Category;
use super::messages::{gmail_id_from_i64, gmail_id_to_i64};
use super::{Store, StoreError};

/// One conversation as the list shows it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ThreadRow {
    pub gm_thrid: u64,
    /// Seconds since 1970 of the newest message; 0 if unknown.
    pub last_date: i64,
    pub msg_count: u32,
    pub unread_count: u32,
    pub starred: bool,
    pub subject: String,
    /// Up to 5 senders as stored (`Name <address>`), oldest first.
    pub senders: Vec<String>,
    /// Start of the newest message's text, newlines still turned into spaces
    /// only.
    pub preview: String,
    /// Some message is not fully stored yet.
    pub partial: bool,
    /// A change in it has not reached Gmail and will not by itself soon.
    pub marker: bool,
}

impl ThreadRow {
    /// Where the row sits in the list: newest first, ties by ID.
    pub fn key(&self) -> (i64, i64) {
        (self.last_date, i64::try_from(self.gm_thrid).unwrap_or(0))
    }
}

const COLUMNS: &str = "t.gm_thrid, t.last_date, t.msg_count, t.unread_count, t.starred,
                       t.subject, t.senders, t.preview, t.partial,
                       t.marker";

fn count(value: i64) -> u32 {
    u32::try_from(value).unwrap_or(0)
}

fn read_row(row: &Row<'_>) -> rusqlite::Result<Option<ThreadRow>> {
    let Some(gm_thrid) = gmail_id_from_i64(row.get(0)?) else {
        return Ok(None);
    };
    let senders: String = row.get(6)?;
    Ok(Some(ThreadRow {
        gm_thrid,
        last_date: row.get(1)?,
        msg_count: count(row.get(2)?),
        unread_count: count(row.get(3)?),
        starred: row.get::<_, i64>(4)? != 0,
        subject: row.get(5)?,
        senders: senders
            .split('\n')
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect(),
        preview: row.get(7)?,
        partial: row.get::<_, i64>(8)? != 0,
        marker: row.get::<_, i64>(9)? != 0,
    }))
}

/// What the list is showing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum View {
    /// The inbox: one tab, or all of it.
    Inbox(Option<Category>),
    Starred,
    Sent,
    AllMail,
    /// A user label, by its raw name (see `labels.rs`).
    Label(String),
    /// Gmail's Trash, kept in memory only (step 14b). The database has
    /// nothing for it.
    Trash,
    /// Search results, kept in memory only (the screen holds the rows). The
    /// database has nothing for it.
    Search,
    /// The inbox mail that matters by the owner's rules. The screen holds
    /// which conversations those are; the database has nothing for it.
    Focus,
}

/// The SQL for one view: the tables (the conversation row is `t`), the
/// condition (`?1` is the account, `?2` the value) and the table that holds
/// the list's order.
struct Query {
    from: &'static str,
    wanted: &'static str,
    value: Value,
    order: &'static str,
}

impl View {
    fn query(&self) -> Query {
        let plain = |wanted, value| Query {
            from: "threads t",
            wanted,
            value,
            order: "t",
        };
        match self {
            Self::Inbox(None) => plain("t.in_inbox = 1 AND ?2 IS NULL", Value::Null),
            Self::Inbox(Some(c)) => plain(
                "t.in_inbox = 1 AND t.category = ?2",
                Value::Integer(c.number()),
            ),
            Self::Starred => plain("t.starred = 1 AND ?2 IS NULL", Value::Null),
            Self::Sent => plain("t.sent = 1 AND ?2 IS NULL", Value::Null),
            Self::AllMail => plain("?2 IS NULL", Value::Null),
            Self::Trash | Self::Search | Self::Focus => plain("0 = 1 AND ?2 IS NULL", Value::Null),
            Self::Label(name) => Query {
                from: "thread_labels l JOIN threads t
                         ON t.account_id = l.account_id AND t.gm_thrid = l.gm_thrid",
                wanted: "l.account_id = ?1 AND l.label = ?2",
                value: Value::Text(name.clone()),
                order: "l",
            },
        }
    }
}

impl Store {
    /// How many conversations a view has.
    pub fn view_count(&self, account_id: i64, view: &View) -> Result<usize, StoreError> {
        let q = view.query();
        let n: i64 = self.conn.query_row(
            &format!(
                "SELECT count(*) FROM {} WHERE t.account_id = ?1 AND {}",
                q.from, q.wanted
            ),
            params![account_id, q.value],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// `limit` conversations of a view from position `offset` (0 is the newest).
    pub fn view_page(
        &self,
        account_id: i64,
        view: &View,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<ThreadRow>, StoreError> {
        let q = view.query();
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM {from} WHERE t.account_id = ?1 AND {wanted}
             ORDER BY {o}.last_date DESC, {o}.gm_thrid DESC LIMIT ?3 OFFSET ?4",
            from = q.from,
            wanted = q.wanted,
            o = q.order
        ))?;
        let rows = stmt.query_map(
            params![
                account_id,
                q.value,
                i64::try_from(limit).unwrap_or(i64::MAX),
                i64::try_from(offset).unwrap_or(i64::MAX)
            ],
            read_row,
        )?;
        let mut out = Vec::new();
        for row in rows {
            out.extend(row?);
        }
        Ok(out)
    }

    /// One conversation, if the view has it.
    pub fn view_thread(
        &self,
        account_id: i64,
        view: &View,
        gm_thrid: u64,
    ) -> Result<Option<ThreadRow>, StoreError> {
        let Ok(thrid) = gmail_id_to_i64(gm_thrid) else {
            return Ok(None);
        };
        let q = view.query();
        let found = self
            .conn
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM {} WHERE t.account_id = ?1 AND {}
                       AND {}.gm_thrid = ?3",
                    q.from, q.wanted, q.order
                ),
                params![account_id, q.value, thrid],
                read_row,
            )
            .optional()?;
        Ok(found.flatten())
    }

    /// The rows of these conversations, in the order of `ids`. An ID the
    /// store does not have (or cannot hold) is left out.
    pub fn threads_by_id(
        &self,
        account_id: i64,
        ids: &[u64],
    ) -> Result<Vec<ThreadRow>, StoreError> {
        // Well under SQLite's limit on `?` parameters.
        const CHUNK: usize = 500;
        let mut found: HashMap<u64, ThreadRow> = HashMap::new();
        for chunk in ids.chunks(CHUNK) {
            let numbers: Vec<i64> = chunk
                .iter()
                .filter_map(|id| gmail_id_to_i64(*id).ok())
                .collect();
            if numbers.is_empty() {
                continue;
            }
            let marks = vec!["?"; numbers.len()].join(",");
            let mut stmt = self.conn.prepare(&format!(
                "SELECT {COLUMNS} FROM threads t
                  WHERE t.account_id = ?1 AND t.gm_thrid IN ({marks})"
            ))?;
            let args = std::iter::once(account_id).chain(numbers);
            let rows = stmt.query_map(rusqlite::params_from_iter(args), read_row)?;
            for row in rows {
                if let Some(row) = row? {
                    found.insert(row.gm_thrid, row);
                }
            }
        }
        Ok(ids.iter().filter_map(|id| found.remove(id)).collect())
    }

    /// Whether any message of the conversation has an attachment.
    pub fn thread_has_attachment(
        &self,
        account_id: i64,
        gm_thrid: u64,
    ) -> Result<bool, StoreError> {
        let Ok(thrid) = gmail_id_to_i64(gm_thrid) else {
            return Ok(false);
        };
        Ok(self.conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM messages
                             WHERE account_id = ?1 AND gm_thrid = ?2 AND attachment_count > 0)",
            params![account_id, thrid],
            |row| row.get::<_, i64>(0),
        )? != 0)
    }

    /// How many conversations of the view come before the position `key` (see
    /// [`ThreadRow::key`]). That is the row number the conversation has, or
    /// would have.
    pub fn view_position(
        &self,
        account_id: i64,
        view: &View,
        key: (i64, i64),
    ) -> Result<usize, StoreError> {
        let q = view.query();
        let n: i64 = self.conn.query_row(
            &format!(
                "SELECT count(*) FROM {from} WHERE t.account_id = ?1 AND {wanted}
                   AND ({o}.last_date > ?3 OR ({o}.last_date = ?3 AND {o}.gm_thrid > ?4))",
                from = q.from,
                wanted = q.wanted,
                o = q.order
            ),
            params![account_id, q.value, key.0, key.1],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// How many conversations are in the inbox.
    pub fn inbox_count(&self, account_id: i64) -> Result<usize, StoreError> {
        self.view_count(account_id, &View::Inbox(None))
    }

    /// [`Store::view_page`] of the whole inbox.
    pub fn inbox_page(
        &self,
        account_id: i64,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<ThreadRow>, StoreError> {
        self.view_page(account_id, &View::Inbox(None), offset, limit)
    }

    /// Only for the speed test's comparison: removes the triggers that keep
    /// `threads` up to date, so inserting without them can be timed. The
    /// database is useless for the list afterwards.
    pub fn drop_summary_triggers_for_bench(&self) -> Result<(), StoreError> {
        self.conn.execute_batch(
            "DROP TRIGGER threads_after_insert; DROP TRIGGER threads_after_update;
             DROP TRIGGER threads_after_move; DROP TRIGGER threads_after_delete;
             DROP TRIGGER IF EXISTS threads_after_category;",
        )?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::key_from_passphrase;
    use crate::store::messages::{NewMessage, ServerRow, body_state, flag};

    fn open(name: &str) -> (Store, i64, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("tg-threads-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store =
            Store::open(&dir.join("mail.db"), &key_from_passphrase("test").unwrap()).unwrap();
        let account = store.add_account("me@example.test").unwrap();
        (store, account, dir)
    }

    fn msg(id: u64, thread: u64, date: i64) -> NewMessage {
        NewMessage {
            gm_msgid: id,
            gm_thrid: thread,
            labels: "\\\\Inbox".into(),
            flags: flag::SEEN,
            internal_date: Some(date),
            subject: format!("subject {id}"),
            from_addr: format!("Person {id} <p{id}@example.test>"),
            body_text: format!("body of {id}"),
            body_state: body_state::COMPLETE,
            ..NewMessage::default()
        }
    }

    /// Takes away what migration 8 added, except the triggers, which the
    /// older migrations make again. (`messages_for_threads` is dropped by the
    /// test of migration 6 itself.)
    const UNDO_8: &str = "
        DROP TABLE focus_words; DROP TABLE focus_sets;
        DROP TABLE focus_addresses; DROP TABLE focus_actions;
        DROP TABLE outbox_files; DROP TABLE outbox;
        DROP TRIGGER threads_after_insert; DROP TRIGGER threads_after_update;
        DROP TRIGGER threads_after_move; DROP TRIGGER threads_after_delete;
        DROP TABLE attachments; DROP TRIGGER threads_after_category; DROP TABLE gmail_labels; DROP TABLE thread_labels;
        DROP INDEX threads_tab_list; DROP INDEX threads_all_list;
        DROP INDEX threads_starred_list; DROP INDEX threads_sent_list;
        DROP INDEX messages_for_categories; DROP INDEX messages_for_threads;
        ALTER TABLE messages DROP COLUMN category;
        ALTER TABLE threads DROP COLUMN category; ALTER TABLE threads DROP COLUMN sent;
        CREATE INDEX messages_for_threads ON messages (account_id, gm_thrid);
        CREATE TRIGGER threads_after_insert AFTER INSERT ON messages BEGIN SELECT 1; END;
        CREATE TRIGGER threads_after_update AFTER UPDATE ON messages BEGIN SELECT 1; END;
        CREATE TRIGGER threads_after_move AFTER UPDATE ON messages BEGIN SELECT 1; END;
        CREATE TRIGGER threads_after_delete AFTER DELETE ON messages BEGIN SELECT 1; END;
        DROP TRIGGER actions_after_message_delete;
        DROP TABLE actions;
        ALTER TABLE messages DROP COLUMN pending_set;
        ALTER TABLE messages DROP COLUMN pending_clear;
        ALTER TABLE messages DROP COLUMN pending_archived;
        ALTER TABLE messages DROP COLUMN pending_trashed;
        ALTER TABLE messages DROP COLUMN pending_mark;
        ALTER TABLE messages DROP COLUMN pending_label_add;
        ALTER TABLE messages DROP COLUMN pending_label_remove;
        ALTER TABLE threads DROP COLUMN marker;";

    fn rows(store: &Store, account: i64) -> Vec<ThreadRow> {
        store.inbox_page(account, 0, 1000).unwrap()
    }

    #[test]
    fn store_threads_one_row_per_conversation_newest_first() {
        let (store, a, _d) = open("order");
        store
            .save_batch(a, &[msg(1, 10, 100), msg(2, 10, 300), msg(3, 11, 200)])
            .unwrap();
        let r = rows(&store, a);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0].gm_thrid, 10);
        assert_eq!(r[0].msg_count, 2);
        assert_eq!(r[0].last_date, 300);
        assert_eq!(r[1].gm_thrid, 11);
        assert_eq!(store.inbox_count(a).unwrap(), 2);
    }

    #[test]
    fn store_threads_by_id_keeps_the_given_order_and_skips_unknown() {
        let (store, a, _d) = open("by-id");
        let b = store.add_account("other@example.test").unwrap();
        let mut with_file = msg(3, 12, 50);
        with_file.attachment_count = 1;
        store
            .save_batch(a, &[msg(1, 10, 100), msg(2, 11, 200), with_file])
            .unwrap();
        store.save_batch(b, &[msg(9, 10, 5)]).unwrap();
        let got = store.threads_by_id(a, &[11, 99, 10, 12, 11]).unwrap();
        let ids: Vec<u64> = got.iter().map(|r| r.gm_thrid).collect();
        assert_eq!(ids, vec![11, 10, 12]);
        assert_eq!(got[1].last_date, 100);
        assert_eq!(store.threads_by_id(b, &[10, 11]).unwrap().len(), 1);
        assert!(store.threads_by_id(a, &[]).unwrap().is_empty());
        let many: Vec<u64> = (0..1200).collect();
        assert_eq!(store.threads_by_id(a, &many).unwrap().len(), 2 + 1);
        assert!(!store.thread_has_attachment(a, 10).unwrap());
        assert!(store.thread_has_attachment(a, 12).unwrap());
        assert!(!store.thread_has_attachment(b, 12).unwrap());
    }

    #[test]
    fn store_threads_subject_is_the_oldest_and_preview_the_newest() {
        let (store, a, _d) = open("subject");
        store
            .save_batch(a, &[msg(2, 10, 300), msg(1, 10, 100)])
            .unwrap();
        let r = &rows(&store, a)[0];
        assert_eq!(r.subject, "subject 1");
        assert_eq!(r.preview, "body of 2");
        assert_eq!(
            r.senders,
            vec![
                "Person 1 <p1@example.test>".to_string(),
                "Person 2 <p2@example.test>".to_string()
            ]
        );
    }

    #[test]
    fn store_threads_senders_are_distinct_and_capped_at_five() {
        let (store, a, _d) = open("senders");
        let mut batch = Vec::new();
        for i in 1..=8u64 {
            let mut m = msg(i, 10, i as i64);
            m.from_addr = format!("Sender {} <s{}@example.test>", i % 7, i % 7);
            batch.push(m);
        }
        store.save_batch(a, &batch).unwrap();
        let r = &rows(&store, a)[0];
        assert_eq!(r.senders.len(), 5);
        let mut unique = r.senders.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), 5);
        assert_eq!(r.msg_count, 8);
    }

    #[test]
    fn store_threads_unread_and_star_follow_the_flags() {
        let (store, a, _d) = open("flags");
        let mut unread = msg(1, 10, 100);
        unread.flags = 0;
        let mut starred = msg(2, 10, 200);
        starred.flags = flag::SEEN | flag::FLAGGED;
        let mut draft = msg(3, 10, 300);
        draft.flags = flag::DRAFT;
        store.save_batch(a, &[unread, starred, draft]).unwrap();
        let r = &rows(&store, a)[0];
        assert_eq!(r.unread_count, 1, "a draft is not unread");
        assert!(r.starred);
        // The server says the unread one was read and the star is gone.
        store
            .apply_server_rows(
                a,
                &[
                    ServerRow {
                        msgid: 1,
                        thrid: 10,
                        uid: 1,
                        flags: flag::SEEN,
                        labels: "\\\\Inbox".into(),
                    },
                    ServerRow {
                        msgid: 2,
                        thrid: 10,
                        uid: 2,
                        flags: flag::SEEN,
                        labels: "\\\\Inbox".into(),
                    },
                ],
            )
            .unwrap();
        let r = &rows(&store, a)[0];
        assert_eq!(r.unread_count, 0);
        assert!(!r.starred);
    }

    #[test]
    fn store_threads_inbox_means_a_whole_label_line() {
        let (store, a, _d) = open("inbox");
        let mut archived = msg(1, 10, 100);
        archived.labels = "Work".into();
        let mut lookalike = msg(2, 11, 100);
        lookalike.labels = "My \\\\Inbox stuff\nInbox2".into();
        let mut one_slash = msg(3, 12, 100);
        one_slash.labels = "Work\n\\Inbox".into();
        let two_slashes = msg(4, 13, 100);
        store
            .save_batch(a, &[archived, lookalike, one_slash, two_slashes])
            .unwrap();
        let ids: Vec<u64> = rows(&store, a).iter().map(|r| r.gm_thrid).collect();
        assert_eq!(ids.len(), 2);
        assert!(ids.contains(&12) && ids.contains(&13));
    }

    #[test]
    fn store_threads_one_inbox_message_puts_the_whole_conversation_in() {
        let (store, a, _d) = open("anyinbox");
        let mut old = msg(1, 10, 100);
        old.labels = "Work".into();
        store.save_batch(a, &[old, msg(2, 10, 200)]).unwrap();
        assert_eq!(rows(&store, a)[0].msg_count, 2);
        // Archived everywhere: the row leaves the list.
        let gone = |id| ServerRow {
            msgid: id,
            thrid: 10,
            uid: id as u32,
            flags: flag::SEEN,
            labels: "Work".into(),
        };
        store.apply_server_rows(a, &[gone(1), gone(2)]).unwrap();
        assert!(rows(&store, a).is_empty());
        assert_eq!(store.inbox_count(a).unwrap(), 0);
    }

    #[test]
    fn store_threads_removed_mail_leaves_and_comes_back() {
        let (store, a, _d) = open("removed");
        store
            .save_batch(a, &[msg(1, 10, 100), msg(2, 10, 200), msg(3, 11, 50)])
            .unwrap();
        store.mark_removed(a, &[2], 1_000).unwrap();
        let r = rows(&store, a);
        assert_eq!(r[0].gm_thrid, 10);
        assert_eq!(r[0].msg_count, 1);
        assert_eq!(r[0].last_date, 100);
        store.mark_removed(a, &[1, 3], 1_000).unwrap();
        assert!(rows(&store, a).is_empty());
        store
            .apply_server_rows(
                a,
                &[ServerRow {
                    msgid: 3,
                    thrid: 11,
                    uid: 3,
                    flags: flag::SEEN,
                    labels: "\\\\Inbox".into(),
                }],
            )
            .unwrap();
        let r = rows(&store, a);
        assert_eq!(r.len(), 1);
        assert_eq!(r[0].gm_thrid, 11);
    }

    #[test]
    fn store_threads_a_message_that_changes_conversation_updates_both() {
        let (store, a, _d) = open("move");
        store
            .save_batch(a, &[msg(1, 10, 100), msg(2, 10, 200)])
            .unwrap();
        store
            .apply_server_rows(
                a,
                &[ServerRow {
                    msgid: 2,
                    thrid: 11,
                    uid: 2,
                    flags: flag::SEEN,
                    labels: "\\\\Inbox".into(),
                }],
            )
            .unwrap();
        let r = rows(&store, a);
        assert_eq!(r.len(), 2);
        assert!(r.iter().all(|t| t.msg_count == 1));
    }

    #[test]
    fn store_threads_rows_without_headers_or_dates_are_listed_last() {
        let (store, a, _d) = open("bare");
        // `put_message` is the oldest, bare write path: a subject only.
        store.put_message(a, 5, 50, "").unwrap();
        let mut bare = msg(6, 60, 0);
        bare.internal_date = None;
        bare.subject = String::new();
        bare.from_addr = String::new();
        bare.body_text = String::new();
        bare.body_state = body_state::NONE;
        store.save_batch(a, &[bare, msg(7, 70, 500)]).unwrap();
        let all = store.inbox_page(a, 0, 10).unwrap();
        // Message 5 has no labels, so it is not in the inbox.
        assert_eq!(all.len(), 2);
        assert_eq!(all[0].gm_thrid, 70);
        assert_eq!(all[1].gm_thrid, 60);
        assert_eq!(all[1].last_date, 0);
        assert_eq!(all[1].subject, "");
        assert!(all[1].senders.is_empty());
        assert!(all[1].partial);
        assert!(!all[0].partial);
    }

    #[test]
    fn store_threads_text_is_capped() {
        let (store, a, _d) = open("caps");
        let mut long = msg(1, 10, 100);
        long.subject = "s".repeat(10_000);
        long.body_text = "b".repeat(100_000);
        long.from_addr = "f".repeat(5_000);
        store.save_batch(a, &[long]).unwrap();
        let r = &rows(&store, a)[0];
        assert_eq!(r.subject.chars().count(), 300);
        assert_eq!(r.preview.chars().count(), 300);
        assert!(r.senders.iter().map(|s| s.len()).sum::<usize>() <= 600);
    }

    #[test]
    fn store_threads_pages_offsets_and_positions() {
        let (store, a, _d) = open("pages");
        let batch: Vec<_> = (1..=25u64).map(|i| msg(i, i, i as i64)).collect();
        store.save_batch(a, &batch).unwrap();
        let page = store.inbox_page(a, 10, 5).unwrap();
        assert_eq!(
            page.iter().map(|r| r.gm_thrid).collect::<Vec<_>>(),
            vec![15, 14, 13, 12, 11]
        );
        assert!(store.inbox_page(a, 25, 5).unwrap().is_empty());
        assert_eq!(store.inbox_page(a, 20, 50).unwrap().len(), 5);
        let inbox = View::Inbox(None);
        let position = |key| store.view_position(a, &inbox, key).unwrap();
        assert_eq!(position(page[0].key()), 10);
        // A position that no longer exists still gives its place in the order.
        assert_eq!(position((100, 0)), 0);
        assert_eq!(position((0, 0)), 25);
        assert!(store.view_thread(a, &inbox, 15).unwrap().is_some());
        assert!(store.view_thread(a, &inbox, 999).unwrap().is_none());
    }

    #[test]
    fn store_threads_equal_dates_keep_a_fixed_order() {
        let (store, a, _d) = open("ties");
        let batch: Vec<_> = (1..=6u64).map(|i| msg(i, i, 100)).collect();
        store.save_batch(a, &batch).unwrap();
        let ids: Vec<u64> = rows(&store, a).iter().map(|r| r.gm_thrid).collect();
        assert_eq!(ids, vec![6, 5, 4, 3, 2, 1]);
    }

    #[test]
    fn store_threads_empty_database_gives_nothing() {
        let (store, a, _d) = open("empty");
        assert!(rows(&store, a).is_empty());
        assert_eq!(store.inbox_count(a).unwrap(), 0);
    }

    #[test]
    fn store_threads_a_second_account_is_kept_apart() {
        let (store, a, _d) = open("accounts");
        let b = store.add_account("other@example.test").unwrap();
        store.save_batch(a, &[msg(1, 10, 100)]).unwrap();
        store
            .save_batch(b, &[msg(1, 10, 100), msg(2, 11, 50)])
            .unwrap();
        assert_eq!(store.inbox_count(a).unwrap(), 1);
        assert_eq!(store.inbox_count(b).unwrap(), 2);
    }

    /// The table must equal a from-scratch build after any mix of writes.
    #[test]
    fn store_threads_always_equal_a_rebuild_from_the_messages() {
        let (store, a, _d) = open("rebuild");
        let mut seed = 12345u64;
        let mut next = move |n: u64| {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            (seed >> 33) % n
        };
        for round in 0..40 {
            let mut batch = Vec::new();
            for _ in 0..6 {
                let id = 1 + next(60);
                let mut m = msg(id, 1 + next(12), next(1000) as i64);
                m.flags = next(16) as i64;
                m.labels = match next(5) {
                    0 => "Work".into(),
                    1 => "\\\\Sent\nSay \\\"hi\\\"\nWork".into(),
                    2 => "\\\\Inbox\n&BicGMQ-".into(),
                    _ => "\\\\Inbox".into(),
                };
                m.body_state = next(3) as i64;
                batch.push(m);
            }
            store.save_batch(a, &batch).unwrap();
            if round % 3 == 0 {
                store
                    .mark_removed(a, &[1 + next(60), 1 + next(60)], 5)
                    .unwrap();
            }
            if round % 4 == 0 {
                let id = 1 + next(60);
                store
                    .apply_server_rows(
                        a,
                        &[ServerRow {
                            msgid: id,
                            thrid: 1 + next(12),
                            uid: 1,
                            flags: next(16) as i64,
                            labels: "\\\\Inbox".into(),
                        }],
                    )
                    .unwrap();
            }
            if round % 5 == 0 {
                let by_uid = std::collections::HashMap::from([(1, Category::Social)]);
                store.save_categories(a, &by_uid).unwrap();
            }
        }
        let before = dump_all(&store);
        store
            .conn
            .execute_batch(
                "DELETE FROM threads; DELETE FROM thread_labels;
                 UPDATE messages SET removed_at = removed_at;",
            )
            .unwrap();
        assert_eq!(before, dump_all(&store));
        assert!(before.iter().any(|row| row.starts_with("label|")));
        assert!(!before.is_empty());
    }

    /// `dump`, plus what migration 8 keeps.
    fn dump_all(store: &Store) -> Vec<String> {
        let mut stmt = store
            .conn
            .prepare(
                "SELECT 'label|' || account_id || '|' || label || '|' || gm_thrid || '|' || last_date
                   FROM thread_labels
                 UNION ALL
                 SELECT 'extra|' || account_id || '|' || gm_thrid || '|' || sent || '|' || category
                   FROM threads
                 ORDER BY 1",
            )
            .unwrap();
        let extras = stmt.query_map([], |r| r.get::<_, String>(0)).unwrap();
        let mut out = dump(store);
        out.extend(extras.map(Result::unwrap));
        out
    }

    fn dump(store: &Store) -> Vec<String> {
        let mut stmt = store
            .conn
            .prepare(
                "SELECT account_id || '|' || gm_thrid || '|' || last_date || '|' || last_msgid
                   || '|' || msg_count || '|' || unread_count || '|' || starred || '|' || in_inbox
                   || '|' || subject || '|' || senders || '|' || preview || '|' || partial
                 FROM threads ORDER BY account_id, gm_thrid",
            )
            .unwrap();
        stmt.query_map([], |r| r.get::<_, String>(0))
            .unwrap()
            .map(Result::unwrap)
            .collect()
    }

    #[test]
    fn labels_views_page_in_order_and_drop_removed_mail() {
        let (store, a, _d) = open("views");
        let b = store.add_account("other@example.test").unwrap();
        let batch: Vec<_> = (1..=12u64)
            .map(|i| {
                let mut m = msg(i, i, i as i64);
                m.labels = "\\\\Inbox\n\\\\Sent\nWork".into();
                m.flags = flag::SEEN | flag::FLAGGED;
                m
            })
            .collect();
        store.save_batch(a, &batch).unwrap();
        store.save_batch(b, &batch[..1]).unwrap();
        let views = [
            View::Inbox(Some(Category::Primary)),
            View::Starred,
            View::Sent,
            View::AllMail,
            View::Label("Work".into()),
        ];
        let ids = |view: &View, offset, limit| -> Vec<u64> {
            let page = store.view_page(a, view, offset, limit).unwrap();
            page.iter().map(|r| r.gm_thrid).collect()
        };
        for view in &views {
            assert_eq!(store.view_count(a, view).unwrap(), 12, "{view:?}");
            assert_eq!(store.view_count(b, view).unwrap(), 1, "{view:?}");
            assert_eq!(ids(view, 3, 3), [9, 8, 7], "{view:?}");
            let row = store.view_thread(a, view, 9).unwrap().unwrap();
            assert_eq!(store.view_position(a, view, row.key()).unwrap(), 3);
        }
        store.mark_removed(a, &[9], 1).unwrap();
        for view in &views {
            assert_eq!(store.view_count(a, view).unwrap(), 11, "{view:?}");
            assert!(store.view_thread(a, view, 9).unwrap().is_none(), "{view:?}");
        }
        assert_eq!(
            store.view_count(a, &View::Label("No such".into())).unwrap(),
            0
        );
    }

    #[test]
    fn store_threads_preview_is_cleaned_for_new_mail() {
        let (store, a, _d) = open("clean-new");
        let mut m = msg(1, 10, 100);
        m.body_text = "<!--[if !mso]><!--> We&#39;ve <!--[if false]>no--> moved".into();
        store.save_batch(a, &[m]).unwrap();
        assert!(
            dump(&store)[0].contains("|We've moved|"),
            "{:?}",
            dump(&store)
        );
    }

    /// Mail saved by the step 9 build (version 6) gets clean previews too.
    #[test]
    fn store_threads_upgrade_from_version_6_cleans_saved_previews() {
        let (store, a, dir) = open("clean-saved");
        let mut m = msg(1, 10, 100);
        m.body_text = "<!--[if !mso]><!--> We&#39;ve moved".into();
        store.save_batch(a, &[m.clone()]).unwrap();
        // Back to version 6: the raw preview and no migration 7.
        store
            .conn
            .execute_batch(&format!(
                "{UNDO_8} UPDATE threads SET preview = (SELECT body_text FROM messages);
                     PRAGMA user_version = 6;"
            ))
            .unwrap();
        assert!(dump(&store)[0].contains("&#39;"));
        drop(store);
        let store =
            Store::open(&dir.join("mail.db"), &key_from_passphrase("test").unwrap()).unwrap();
        assert!(
            dump(&store)[0].contains("|We've moved|"),
            "{:?}",
            dump(&store)
        );
    }

    /// A database from before migration 6, with mail in it, gets its rows.
    #[test]
    fn store_threads_backfill_builds_rows_for_stored_mail() {
        let (store, a, dir) = open("backfill");
        store
            .save_batch(a, &[msg(1, 10, 100), msg(2, 10, 200), msg(3, 11, 50)])
            .unwrap();
        let expected = dump(&store);
        store
            .conn
            .execute_batch(&format!(
                "{UNDO_8} DROP TRIGGER threads_after_insert; DROP TRIGGER threads_after_update;
                 DROP TRIGGER threads_after_move; DROP TRIGGER threads_after_delete;
                 DROP TABLE threads; DROP INDEX messages_for_threads; PRAGMA user_version = 5;"
            ))
            .unwrap();
        drop(store);
        let store =
            Store::open(&dir.join("mail.db"), &key_from_passphrase("test").unwrap()).unwrap();
        assert_eq!(dump(&store), expected);
        assert_eq!(expected.len(), 2);
    }
}
