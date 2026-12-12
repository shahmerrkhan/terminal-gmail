//! Database layout and upgrades.
//!
//! `PRAGMA user_version` holds how many upgrades have run. To change the
//! layout, add one entry at the end of `MIGRATIONS`; never edit an old one.
//! Gmail IDs are unsigned 64-bit numbers and the column is signed, so every ID
//! goes through `messages::gmail_id_to_i64` (a checked conversion) before it is
//! stored. An ID that does not fit is refused, never wrapped.

use rusqlite::Connection;

use super::StoreError;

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

fn migrate_with(conn: &mut Connection, migrations: &[&str]) -> Result<(), StoreError> {
    let found = current_version(conn)?;
    let known = migrations.len() as u32;
    if found > known {
        return Err(StoreError::NewerSchema { found, known });
    }
    for (index, sql) in migrations.iter().enumerate().skip(found as usize) {
        let tx = conn.transaction()?;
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

    #[test]
    fn store_schema_newer_database_is_refused() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "user_version", 99).unwrap();
        assert!(matches!(
            migrate(&mut conn),
            Err(StoreError::NewerSchema { found: 99, .. })
        ));
    }
}
