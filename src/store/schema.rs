//! Database layout and upgrades.
//!
//! `PRAGMA user_version` holds how many upgrades have run. To change the
//! layout, add one entry at the end of `MIGRATIONS`; never edit an old one.
//! Gmail IDs are stored as signed 64-bit numbers, which they fit in.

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
        assert_eq!(current_version(&conn).unwrap(), 2);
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
        assert_eq!(current_version(&conn).unwrap(), 1);
        let tables: i64 = conn
            .query_row(
                "SELECT count(*) FROM sqlite_master WHERE name = 'half'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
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
