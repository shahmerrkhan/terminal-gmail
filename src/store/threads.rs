//! Reading the conversation list (step 9).
//!
//! The list reads only the `threads` table, which database triggers keep up
//! to date (migration 6). Only the rows asked for are read. The text in these
//! rows is mail: never log it.

use rusqlite::{OptionalExtension, Row, params};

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
}

impl ThreadRow {
    /// Where the row sits in the list: newest first, ties by ID.
    pub fn key(&self) -> (i64, i64) {
        (self.last_date, i64::try_from(self.gm_thrid).unwrap_or(0))
    }
}

const COLUMNS: &str = "gm_thrid, last_date, msg_count, unread_count, starred, subject, senders,
                       preview, partial";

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
    }))
}

impl Store {
    /// How many conversations are in the inbox.
    pub fn inbox_count(&self, account_id: i64) -> Result<usize, StoreError> {
        let n: i64 = self.conn.query_row(
            "SELECT count(*) FROM threads WHERE account_id = ?1 AND in_inbox = 1",
            [account_id],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(n).unwrap_or(0))
    }

    /// `limit` inbox conversations from position `offset` (0 is the newest).
    pub fn inbox_page(
        &self,
        account_id: i64,
        offset: usize,
        limit: usize,
    ) -> Result<Vec<ThreadRow>, StoreError> {
        let mut stmt = self.conn.prepare_cached(&format!(
            "SELECT {COLUMNS} FROM threads WHERE account_id = ?1 AND in_inbox = 1
             ORDER BY last_date DESC, gm_thrid DESC LIMIT ?2 OFFSET ?3"
        ))?;
        let rows = stmt.query_map(
            params![
                account_id,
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

    /// One conversation, if it is in the inbox.
    pub fn inbox_thread(
        &self,
        account_id: i64,
        gm_thrid: u64,
    ) -> Result<Option<ThreadRow>, StoreError> {
        let Ok(thrid) = gmail_id_to_i64(gm_thrid) else {
            return Ok(None);
        };
        let found = self
            .conn
            .query_row(
                &format!(
                    "SELECT {COLUMNS} FROM threads
                     WHERE account_id = ?1 AND gm_thrid = ?2 AND in_inbox = 1"
                ),
                params![account_id, thrid],
                read_row,
            )
            .optional()?;
        Ok(found.flatten())
    }

    /// Only for the speed test's comparison: removes the triggers that keep
    /// `threads` up to date, so inserting without them can be timed. The
    /// database is useless for the list afterwards.
    pub fn drop_summary_triggers_for_bench(&self) -> Result<(), StoreError> {
        self.conn.execute_batch(
            "DROP TRIGGER threads_after_insert; DROP TRIGGER threads_after_update;
             DROP TRIGGER threads_after_move; DROP TRIGGER threads_after_delete;",
        )?;
        Ok(())
    }

    /// How many inbox conversations come before the position `key` (see
    /// [`ThreadRow::key`]). That is the row number the conversation has, or
    /// would have.
    pub fn inbox_position(&self, account_id: i64, key: (i64, i64)) -> Result<usize, StoreError> {
        let n: i64 = self.conn.query_row(
            "SELECT count(*) FROM threads WHERE account_id = ?1 AND in_inbox = 1
               AND (last_date > ?2 OR (last_date = ?2 AND gm_thrid > ?3))",
            params![account_id, key.0, key.1],
            |row| row.get(0),
        )?;
        Ok(usize::try_from(n).unwrap_or(0))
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
        assert_eq!(store.inbox_position(a, page[0].key()).unwrap(), 10);
        // A position that no longer exists still gives its place in the order.
        assert_eq!(store.inbox_position(a, (100, 0)).unwrap(), 0);
        assert_eq!(store.inbox_position(a, (0, 0)).unwrap(), 25);
        assert!(store.inbox_thread(a, 15).unwrap().is_some());
        assert!(store.inbox_thread(a, 999).unwrap().is_none());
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
                m.labels = if next(3) == 0 {
                    "Work".into()
                } else {
                    "\\\\Inbox".into()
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
        }
        let before = dump(&store);
        store
            .conn
            .execute_batch("DELETE FROM threads; UPDATE messages SET removed_at = removed_at;")
            .unwrap();
        assert_eq!(before, dump(&store));
        assert!(!before.is_empty());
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
            .execute_batch(
                "UPDATE threads SET preview = (SELECT body_text FROM messages);
                 PRAGMA user_version = 6;",
            )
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
            .execute_batch(
                "DROP TRIGGER threads_after_insert; DROP TRIGGER threads_after_update;
                 DROP TRIGGER threads_after_move; DROP TRIGGER threads_after_delete;
                 DROP TABLE threads; DROP INDEX messages_for_threads; PRAGMA user_version = 5;",
            )
            .unwrap();
        drop(store);
        let store =
            Store::open(&dir.join("mail.db"), &key_from_passphrase("test").unwrap()).unwrap();
        assert_eq!(dump(&store), expected);
        assert_eq!(expected.len(), 2);
    }
}
