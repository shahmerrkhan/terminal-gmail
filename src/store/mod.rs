//! The encrypted local mail database (SQLCipher).
//!
//! Opening never deletes or recreates anything: a wrong key is an error and
//! the file is left exactly as it was. Never log what is stored here: only
//! errors, counts and internal ID numbers.

pub mod attachments;
pub mod budget;
pub mod conversation;
pub mod focus;
pub mod labels;
pub mod messages;
pub mod outbox;
pub mod preview;
pub mod queue;
pub mod rekey;
pub mod schema;
pub mod threads;

use std::fmt;
use std::fs;
use std::io;
use std::path::Path;

use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, params};

use crate::secrets::{AccountKey, DbKey};

#[derive(Debug)]
pub enum StoreError {
    /// The key does not open this file (or it is not one of our databases).
    WrongKey,
    /// The database was made by a newer version of the app.
    NewerSchema {
        found: u32,
        known: u32,
    },
    /// A read-only connection was asked for before the writer upgraded the
    /// database.
    NeedsUpgrade,
    /// A Gmail ID is too big for the database's signed 64-bit column. Nothing
    /// is stored for it.
    IdTooBig,
    Io(io::Error),
    Sqlite(rusqlite::Error),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongKey => f.write_str("the database key is wrong; nothing was changed"),
            Self::NewerSchema { found, known } => write!(
                f,
                "the database is version {found} but this app only knows up to {known}; update tgm"
            ),
            Self::NeedsUpgrade => f.write_str("the database has not been upgraded yet"),
            Self::IdTooBig => f.write_str("a Gmail ID is too big for the database"),
            Self::Io(error) => write!(f, "database file error: {error}"),
            Self::Sqlite(error) => write!(f, "database error: {error}"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error)
    }
}

impl From<io::Error> for StoreError {
    fn from(error: io::Error) -> Self {
        Self::Io(error)
    }
}

pub struct Store {
    conn: Connection,
}

/// What the search index needs to know about one mail, without its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchStamp {
    pub gm_msgid: u64,
    pub gm_thrid: u64,
    pub body_state: i64,
    /// Not removed and not waiting to be trashed.
    pub shown: bool,
    pub body_empty: bool,
}

/// The text of one mail, for the search index. Never log it.
#[derive(Debug, Clone)]
pub struct SearchText {
    pub gm_msgid: u64,
    pub subject: String,
    pub from_addr: String,
    pub to_addr: String,
    pub cc_addr: String,
    pub body_text: String,
    pub body_html: String,
}

impl Store {
    /// Opens the database at `path`, making it if it does not exist yet, and
    /// brings it up to the latest layout.
    pub fn open(path: &Path, key: &DbKey) -> Result<Self, StoreError> {
        create_private_file(path)?;
        let mut conn = Connection::open(path)?;
        conn.execute_batch(&format!("PRAGMA key = {};", key.pragma_literal()))?;
        // The first read is where a wrong key shows up.
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
            .map_err(|error| match error {
                rusqlite::Error::SqliteFailure(e, _) if e.code == ErrorCode::NotADatabase => {
                    StoreError::WrongKey
                }
                other => StoreError::Sqlite(other),
            })?;
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        conn.execute_batch("PRAGMA foreign_keys = ON; PRAGMA synchronous = NORMAL;")?;
        schema::migrate(&mut conn)?;
        Ok(Self { conn })
    }

    /// A second, read-only connection for the screen. It never makes the
    /// file and never upgrades it, so it cannot race the writer: the writer
    /// (`open`) must have run first. An older layout is refused.
    pub fn open_reader(path: &Path, key: &DbKey) -> Result<Self, StoreError> {
        let conn = Connection::open_with_flags(
            path,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.execute_batch(&format!("PRAGMA key = {};", key.pragma_literal()))?;
        conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
            .map_err(|error| match error {
                rusqlite::Error::SqliteFailure(e, _) if e.code == ErrorCode::NotADatabase => {
                    StoreError::WrongKey
                }
                other => StoreError::Sqlite(other),
            })?;
        conn.execute_batch("PRAGMA query_only = ON;")?;
        let found = schema::current_version(&conn)?;
        if found != schema::latest_version() {
            return Err(if found > schema::latest_version() {
                StoreError::NewerSchema {
                    found,
                    known: schema::latest_version(),
                }
            } else {
                StoreError::NeedsUpgrade
            });
        }
        Ok(Self { conn })
    }

    /// The screen's connection: it reads, and it writes the person's changes
    /// to the queue, durably. Like [`Store::open_reader`] it never makes or
    /// upgrades the file.
    pub fn open_screen(path: &Path, key: &DbKey) -> Result<Self, StoreError> {
        let store = Self::open_reader(path, key)?;
        // The triggers that a queue write sets off call these.
        preview::register(&store.conn)?;
        labels::register(&store.conn)?;
        store.conn.execute_batch(
            "PRAGMA query_only = OFF; PRAGMA foreign_keys = ON; PRAGMA synchronous = FULL;",
        )?;
        Ok(store)
    }

    /// One cheap pass over all mail of an account for the search index: no
    /// text, only IDs and states. `shown` is false for mail that is removed
    /// or waiting to be trashed.
    pub fn search_stamps(&self, account_id: i64) -> Result<Vec<SearchStamp>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT gm_msgid, gm_thrid, body_state, removed_at IS NULL AND pending_trashed = 0,
                    body_text = '' AND body_html = ''
             FROM messages WHERE account_id = ?1",
        )?;
        let rows = stmt.query_map([account_id], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, bool>(3)?,
                row.get::<_, bool>(4)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, thrid, body_state, shown, body_empty) = row?;
            let (Some(gm_msgid), Some(gm_thrid)) = (
                messages::gmail_id_from_i64(id),
                messages::gmail_id_from_i64(thrid),
            ) else {
                continue;
            };
            out.push(SearchStamp {
                gm_msgid,
                gm_thrid,
                body_state,
                shown,
                body_empty,
            });
        }
        Ok(out)
    }

    /// The text of some mails, for indexing. Never log it.
    pub fn search_texts(
        &self,
        account_id: i64,
        ids: &[u64],
    ) -> Result<Vec<SearchText>, StoreError> {
        let ids: Vec<i64> = ids
            .iter()
            .filter_map(|id| messages::gmail_id_to_i64(*id).ok())
            .collect();
        if ids.is_empty() {
            return Ok(Vec::new());
        }
        let marks = vec!["?"; ids.len()].join(",");
        let mut stmt = self.conn.prepare(&format!(
            "SELECT gm_msgid, subject, from_addr, to_addr, cc_addr, body_text, body_html
             FROM messages WHERE account_id = ? AND gm_msgid IN ({marks})"
        ))?;
        let mut args: Vec<i64> = vec![account_id];
        args.extend(ids);
        let rows = stmt.query_map(rusqlite::params_from_iter(args), |row| {
            Ok((
                row.get::<_, i64>(0)?,
                SearchText {
                    gm_msgid: 0,
                    subject: row.get(1)?,
                    from_addr: row.get(2)?,
                    to_addr: row.get(3)?,
                    cc_addr: row.get(4)?,
                    body_text: row.get(5)?,
                    body_html: row.get(6)?,
                },
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, mut text) = row?;
            if let Some(id) = messages::gmail_id_from_i64(id) {
                text.gm_msgid = id;
                out.push(text);
            }
        }
        Ok(out)
    }

    /// The newest date of every conversation, as the list keeps it.
    pub fn thread_dates(&self, account_id: i64) -> Result<Vec<(u64, i64)>, StoreError> {
        let mut stmt = self
            .conn
            .prepare("SELECT gm_thrid, last_date FROM threads WHERE account_id = ?1")?;
        let rows = stmt.query_map([account_id], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, date) = row?;
            if let Some(id) = messages::gmail_id_from_i64(id) {
                out.push((id, date));
            }
        }
        Ok(out)
    }

    pub fn schema_version(&self) -> Result<u32, StoreError> {
        schema::current_version(&self.conn)
    }

    pub fn add_account(&self, email: &str) -> Result<i64, StoreError> {
        self.conn
            .execute("INSERT INTO accounts (email) VALUES (?1)", [email])?;
        Ok(self.conn.last_insert_rowid())
    }

    /// The id of the account with this address, made if it is not there yet.
    pub fn ensure_account(&self, email: &str) -> Result<i64, StoreError> {
        self.conn.execute(
            "INSERT INTO accounts (email) VALUES (?1) ON CONFLICT (email) DO NOTHING",
            [email],
        )?;
        Ok(self
            .conn
            .query_row("SELECT id FROM accounts WHERE email = ?1", [email], |row| {
                row.get(0)
            })?)
    }

    /// The address of the first account, if one has been set up.
    pub fn first_account_email(&self) -> Result<Option<String>, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT email FROM accounts ORDER BY id LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()?)
    }

    /// Adds or updates one message. Mail text is untrusted, so control
    /// characters are removed from the subject.
    pub fn put_message(
        &self,
        account_id: i64,
        gm_msgid: u64,
        gm_thrid: u64,
        subject: &str,
    ) -> Result<(), StoreError> {
        let gm_msgid = messages::gmail_id_to_i64(gm_msgid).map_err(|_| StoreError::IdTooBig)?;
        let gm_thrid = messages::gmail_id_to_i64(gm_thrid).map_err(|_| StoreError::IdTooBig)?;
        let subject: String = subject.chars().filter(|c| !c.is_control()).collect();
        self.conn.execute(
            "INSERT INTO messages (account_id, gm_msgid, gm_thrid, subject)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT (account_id, gm_msgid)
             DO UPDATE SET gm_thrid = ?3, subject = ?4",
            params![account_id, gm_msgid, gm_thrid, subject],
        )?;
        Ok(())
    }

    pub fn message_subject(
        &self,
        account_id: i64,
        gm_msgid: u64,
    ) -> Result<Option<String>, StoreError> {
        // An ID that does not fit was never stored.
        let Ok(gm_msgid) = messages::gmail_id_to_i64(gm_msgid) else {
            return Ok(None);
        };
        Ok(self
            .conn
            .query_row(
                "SELECT subject FROM messages WHERE account_id = ?1 AND gm_msgid = ?2",
                params![account_id, gm_msgid],
                |row| row.get(0),
            )
            .optional()?)
    }

    pub fn message_count(&self) -> Result<u64, StoreError> {
        let count: i64 = self
            .conn
            .query_row("SELECT count(*) FROM messages", [], |row| row.get(0))?;
        Ok(count.unsigned_abs())
    }

    /// Only used when there is no keyring: the app password lives in the
    /// encrypted database instead, one row per account.
    pub fn set_app_password(&self, account: &AccountKey, password: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO secrets (name, value) VALUES (?1, ?2)
             ON CONFLICT (name) DO UPDATE SET value = ?2",
            params![account.row_name(), password],
        )?;
        Ok(())
    }

    /// Removes the row again (the lock was turned off and the password went
    /// back to the keyring).
    pub fn clear_app_password(&self, account: &AccountKey) -> Result<(), StoreError> {
        self.conn.execute(
            "DELETE FROM secrets WHERE name = ?1",
            params![account.row_name()],
        )?;
        Ok(())
    }

    pub fn app_password(&self, account: &AccountKey) -> Result<Option<String>, StoreError> {
        Ok(self
            .conn
            .query_row(
                "SELECT value FROM secrets WHERE name = ?1",
                [account.row_name()],
                |row| row.get(0),
            )
            .optional()?)
    }
}

/// Makes the file, readable only by the current user on Unix, if it is not
/// there yet. SQLite gives its `-wal` file the same permissions.
fn create_private_file(path: &Path) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    match options.open(path) {
        Ok(_) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::key_from_passphrase;
    use std::path::PathBuf;

    const SUBJECT: &str = "Zebra-Quartz-7731 quarterly numbers";

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tg-store-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn contains(haystack: &[u8], needle: &str) -> bool {
        haystack
            .windows(needle.len())
            .any(|window| window == needle.as_bytes())
    }

    fn key(text: &str) -> DbKey {
        key_from_passphrase(text).unwrap()
    }

    fn account_key(address: &str) -> AccountKey {
        AccountKey::new(address).unwrap()
    }

    #[test]
    fn store_reopens_with_the_right_key() {
        let dir = temp_dir("reopen");
        let path = dir.join("mail.db");
        {
            let store = Store::open(&path, &key("right")).unwrap();
            let account = store.add_account("me@example.test").unwrap();
            store
                .put_message(account, 1_700_000_000_000_000_001, 5, SUBJECT)
                .unwrap();
        }
        let store = Store::open(&path, &key("right")).unwrap();
        assert_eq!(store.schema_version().unwrap(), schema::latest_version());
        assert_eq!(
            store
                .message_subject(1, 1_700_000_000_000_000_001)
                .unwrap()
                .as_deref(),
            Some(SUBJECT)
        );
        // Windows cannot delete a folder with an open file in it.
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn store_wrong_key_fails_and_deletes_nothing() {
        let dir = temp_dir("wrong");
        let path = dir.join("mail.db");
        {
            let store = Store::open(&path, &key("right")).unwrap();
            let account = store.add_account("me@example.test").unwrap();
            store.put_message(account, 1, 1, SUBJECT).unwrap();
        }
        let wal = dir.join("mail.db-wal");
        let before: Vec<_> = [&path, &wal].iter().map(|p| fs::read(p).ok()).collect();

        let error = Store::open(&path, &key("wrong")).err().unwrap();
        assert!(matches!(error, StoreError::WrongKey));

        let after: Vec<_> = [&path, &wal].iter().map(|p| fs::read(p).ok()).collect();
        assert_eq!(before, after, "a failed open must not touch any file");
        assert!(path.exists());
        // The right key still works afterwards.
        let store = Store::open(&path, &key("right")).unwrap();
        assert_eq!(store.message_count().unwrap(), 1);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn store_subject_is_not_in_the_raw_files() {
        let dir = temp_dir("raw");
        let path = dir.join("mail.db");
        let wal = dir.join("mail.db-wal");
        let store = Store::open(&path, &key("right")).unwrap();
        let account = store.add_account("me@example.test").unwrap();
        store.put_message(account, 1, 1, SUBJECT).unwrap();
        store
            .set_app_password(&account_key("me@example.test"), "test-app-password-0000")
            .unwrap();

        // While open, recent writes sit in the -wal file: check it is real.
        let wal_bytes = fs::read(&wal).unwrap();
        assert!(!wal_bytes.is_empty());
        let db_bytes = fs::read(&path).unwrap();
        for bytes in [&wal_bytes, &db_bytes] {
            assert!(!contains(bytes, "Zebra-Quartz-7731"));
            assert!(!contains(bytes, "test-app-password"));
            assert!(!contains(bytes, "SQLite format 3"));
        }
        drop(store);
        for file in [&path, &wal] {
            if let Ok(bytes) = fs::read(file) {
                assert!(!contains(&bytes, "Zebra-Quartz-7731"));
            }
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn store_search_method_finds_text_in_an_unencrypted_file() {
        // Control: proves the byte search above can find text when it is there.
        let dir = temp_dir("control");
        let path = dir.join("plain.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("CREATE TABLE t (s TEXT);").unwrap();
        conn.execute("INSERT INTO t VALUES (?1)", [SUBJECT])
            .unwrap();
        conn.close().unwrap();
        assert!(contains(&fs::read(&path).unwrap(), "Zebra-Quartz-7731"));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn store_uses_write_ahead_log() {
        let dir = temp_dir("wal");
        let store = Store::open(&dir.join("mail.db"), &key("k")).unwrap();
        let mode: String = store
            .conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn store_app_password_round_trips() {
        let dir = temp_dir("password");
        let store = Store::open(&dir.join("mail.db"), &key("k")).unwrap();
        let me = account_key("me@example.test");
        assert_eq!(store.app_password(&me).unwrap(), None);
        store.set_app_password(&me, "first").unwrap();
        store.set_app_password(&me, "second").unwrap();
        assert_eq!(store.app_password(&me).unwrap().as_deref(), Some("second"));
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn store_app_password_second_account_does_not_overwrite_the_first() {
        let dir = temp_dir("two-passwords");
        let store = Store::open(&dir.join("mail.db"), &key("k")).unwrap();
        let (a, b) = (account_key("a@example.test"), account_key("b@example.test"));
        store.set_app_password(&a, "password-of-a").unwrap();
        store.set_app_password(&b, "password-of-b").unwrap();
        assert_eq!(
            store.app_password(&a).unwrap().as_deref(),
            Some("password-of-a")
        );
        assert_eq!(
            store.app_password(&b).unwrap().as_deref(),
            Some("password-of-b")
        );
        // Same address in another case is the same account.
        assert_eq!(
            store
                .app_password(&account_key("A@Example.test"))
                .unwrap()
                .as_deref(),
            Some("password-of-a")
        );
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn store_id_too_big_for_the_database_is_refused_not_wrapped() {
        let dir = temp_dir("id-too-big");
        let store = Store::open(&dir.join("mail.db"), &key("k")).unwrap();
        let account = store.add_account("me@example.test").unwrap();
        for big in [u64::MAX, u64::try_from(i64::MAX).unwrap() + 1] {
            assert!(matches!(
                store.put_message(account, big, 1, "x"),
                Err(StoreError::IdTooBig)
            ));
            assert!(matches!(
                store.put_message(account, 1, big, "x"),
                Err(StoreError::IdTooBig)
            ));
        }
        assert_eq!(store.message_count().unwrap(), 0);
        assert_eq!(store.message_subject(account, u64::MAX).unwrap(), None);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn store_ensure_account_is_idempotent() {
        let dir = temp_dir("account");
        let store = Store::open(&dir.join("mail.db"), &key("k")).unwrap();
        assert_eq!(store.first_account_email().unwrap(), None);
        let first = store.ensure_account("a@example.test").unwrap();
        let again = store.ensure_account("a@example.test").unwrap();
        assert_eq!(first, again);
        assert_eq!(
            store.first_account_email().unwrap().as_deref(),
            Some("a@example.test")
        );
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn store_control_characters_are_removed_from_subjects() {
        let dir = temp_dir("control-chars");
        let store = Store::open(&dir.join("mail.db"), &key("k")).unwrap();
        let account = store.add_account("me@example.test").unwrap();
        store
            .put_message(account, 2, 2, "Hi\x1b[31m there\r\n\0")
            .unwrap();
        assert_eq!(
            store.message_subject(account, 2).unwrap().as_deref(),
            Some("Hi[31m there")
        );
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn store_files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("private");
        let path = dir.join("mail.db");
        let store = Store::open(&path, &key("k")).unwrap();
        store.add_account("me@example.test").unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(&dir.join("mail.db-wal")), 0o600);
        drop(store);
        fs::remove_dir_all(dir).unwrap();
    }
}
