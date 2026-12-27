//! Changing the key of the database (the passphrase lock): the whole file is
//! copied under the new key, checked, and swapped in. A crash at any point
//! leaves one database that opens; the next start finishes or undoes the
//! swap ([`recover`]).
//!
//! Files in the data folder while this runs:
//!
//! * `mail.db`            the current database
//! * `mail.db.new`        the copy under the new key (being made or checked)
//! * `key.mode.next`      written once the copy is checked: from here the
//!   swap is rolled forward, never back
//! * `mail.db.old`        the database under the old key, kept until the next
//!   successful open ([`finish_after_open`])
//! * `search.idx`         the saved search index, locked with a key made from
//!   the passphrase. It is deleted once a swap is committed (and when one is
//!   undone), so a file under the old key is never left beside the new one;
//!   the next start builds it again.
//! * `search.idx.new`     a search save that was cut short
//!
//! The caller must hold the writer lock and have closed every other handle
//! to `mail.db` (Windows cannot rename an open file). Never log the keys.

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::Connection;

use crate::secrets::{self, DbKey, KEY_MODE_FILE, LockMode};

const DB: &str = "mail.db";
const NEW: &str = "mail.db.new";
const OLD: &str = "mail.db.old";
const NEXT: &str = "key.mode.next";
const INDEX: &str = "search.idx";
const INDEX_NEW: &str = "search.idx.new";
const RENAME_TRIES: u32 = 8;

/// Tables whose row counts are compared after the copy.
const COUNTED: [&str; 9] = [
    "accounts",
    "messages",
    "threads",
    "actions",
    "secrets",
    "focus_addresses",
    "focus_sets",
    "focus_words",
    "focus_actions",
];

#[derive(Debug)]
pub enum RekeyError {
    /// The old key does not open the database. Nothing was changed.
    WrongKey,
    /// Not enough room for a second copy. Nothing was changed.
    NotEnoughSpace { needed: u64, free: u64 },
    /// The copy did not match the original. Nothing was changed.
    CheckFailed,
    /// A file or database step failed before the swap. Nothing was changed.
    Failed(String),
}

impl fmt::Display for RekeyError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongKey => f.write_str("The current key does not open the saved mail."),
            Self::NotEnoughSpace { needed, free } => write!(
                f,
                "Not enough free disk space: about {} MB is needed for a second copy, {} MB is free. Nothing was changed.",
                needed / 1_000_000 + 1,
                free / 1_000_000
            ),
            Self::CheckFailed => {
                f.write_str("The new copy did not match the saved mail. Nothing was changed.")
            }
            Self::Failed(why) => {
                write!(f, "Could not change the lock: {why}. Nothing was changed.")
            }
        }
    }
}

impl std::error::Error for RekeyError {}

fn failed(error: impl fmt::Display) -> RekeyError {
    RekeyError::Failed(error.to_string())
}

fn path(dir: &Path, name: &str) -> PathBuf {
    dir.join(name)
}

fn sidecars(dir: &Path) {
    for name in ["mail.db-wal", "mail.db-shm"] {
        let _ = fs::remove_file(path(dir, name));
    }
}

/// Deletes the saved search index and its half-written copy. Missing files
/// are fine; the index is rebuilt from the database.
fn drop_index(dir: &Path) -> io::Result<()> {
    for name in [INDEX, INDEX_NEW] {
        match fs::remove_file(path(dir, name)) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

fn rename_retry(from: &Path, to: &Path) -> io::Result<()> {
    for attempt in 1..=RENAME_TRIES {
        match fs::rename(from, to) {
            Ok(()) => return Ok(()),
            // Windows: someone is scanning the file right now.
            Err(error)
                if cfg!(windows)
                    && attempt < RENAME_TRIES
                    && error.kind() == io::ErrorKind::PermissionDenied =>
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            Err(error) => return Err(error),
        }
    }
    unreachable!("the last attempt returns")
}

fn open_keyed(file: &Path, key: &DbKey) -> Result<Connection, RekeyError> {
    let conn = Connection::open(file).map_err(failed)?;
    conn.execute_batch(&format!("PRAGMA key = {};", key.pragma_literal()))
        .map_err(failed)?;
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |_| Ok(()))
        .map_err(|_| RekeyError::WrongKey)?;
    Ok(conn)
}

fn counts(conn: &Connection) -> Result<Vec<i64>, RekeyError> {
    COUNTED
        .iter()
        .map(|table| {
            conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .map_err(failed)
        })
        .collect()
}

/// Copies `mail.db` under `new_key` and swaps it in. `new_mode` is written to
/// `key.mode` last. Needs free space about the size of `mail.db`.
pub fn change_key(
    dir: &Path,
    old_key: &DbKey,
    new_key: &DbKey,
    new_mode: LockMode,
) -> Result<(), RekeyError> {
    let db = path(dir, DB);
    let new = path(dir, NEW);
    // Leftovers of an earlier try are undone first.
    recover(dir).map_err(failed)?;
    let size = fs::metadata(&db).map_err(failed)?.len();
    if let Some(free) = crate::platform::free_space(dir)
        && free < size.saturating_add(size / 10)
    {
        return Err(RekeyError::NotEnoughSpace { needed: size, free });
    }

    // Everything that can fail happens before the swap starts.
    let old_counts = {
        let conn = open_keyed(&db, old_key)?;
        // Move the write-ahead log into the file, so the copy has it all.
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
            .map_err(failed)?;
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .map_err(failed)?;
        let counts = counts(&conn)?;
        let _ = fs::remove_file(&new);
        let attach = format!(
            "ATTACH DATABASE '{}' AS fresh KEY {};",
            new.to_string_lossy().replace('\'', "''"),
            new_key.pragma_literal()
        );
        let made = conn
            .execute_batch(&attach)
            .and_then(|()| conn.query_row("SELECT sqlcipher_export('fresh')", [], |_| Ok(())))
            .and_then(|()| conn.execute_batch(&format!("PRAGMA fresh.user_version = {version};")))
            .and_then(|()| conn.execute_batch("DETACH DATABASE fresh;"));
        if let Err(error) = made {
            let _ = fs::remove_file(&new);
            return Err(failed(error));
        }
        counts
    };
    // The copy must open under the new key and match.
    let checked = (|| {
        let conn = open_keyed(&new, new_key)?;
        let verdict: String = conn
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .map_err(failed)?;
        if verdict != "ok" || counts(&conn)? != old_counts {
            return Err(RekeyError::CheckFailed);
        }
        Ok(())
    })();
    if let Err(error) = checked {
        let _ = fs::remove_file(&new);
        return Err(match error {
            RekeyError::WrongKey => RekeyError::CheckFailed,
            other => other,
        });
    }

    // The swap. From the marker on, a crash rolls forward.
    crate::background::write_private(&path(dir, NEXT), new_mode.word().as_bytes())
        .map_err(failed)?;
    // The index no longer matches the key. Done before the swap finishes, so
    // a crash from here on is finished (and the delete repeated) by `recover`.
    drop_index(dir).map_err(failed)?;
    roll_forward(dir).map_err(failed)
}

/// The steps after the marker is written. Safe to run again after a crash at
/// any point: each step looks at what is on disk.
fn roll_forward(dir: &Path) -> io::Result<()> {
    let (db, new, old) = (path(dir, DB), path(dir, NEW), path(dir, OLD));
    if new.exists() {
        if db.exists() {
            let _ = fs::remove_file(&old);
            rename_retry(&db, &old)?;
        }
        sidecars(dir);
        rename_retry(&new, &db)?;
    }
    rename_retry(&path(dir, NEXT), &path(dir, KEY_MODE_FILE))
}

/// Run at every start, before the key is chosen: finishes a swap that was
/// interrupted after the copy was checked, and undoes one interrupted before.
pub fn recover(dir: &Path) -> io::Result<()> {
    let (db, new, old) = (path(dir, DB), path(dir, NEW), path(dir, OLD));
    if path(dir, NEXT).exists() {
        drop_index(dir)?;
        return roll_forward(dir);
    }
    // No marker: the copy was never confirmed. Throw it away.
    let undone = new.exists();
    let _ = fs::remove_file(&new);
    // The old file with nothing in its place (cannot happen without a marker,
    // but never leave the person without a database).
    let put_back = old.exists() && !db.exists();
    if put_back {
        rename_retry(&old, &db)?;
    }
    // A swap was undone: the index is dropped too. A start with nothing
    // pending leaves it alone.
    if undone || put_back {
        drop_index(dir)?;
    }
    Ok(())
}

/// Call after the database opened with the key that `key.mode` names: the
/// kept old copy is no longer needed.
pub fn finish_after_open(dir: &Path) {
    let _ = fs::remove_file(path(dir, OLD));
}

/// What a start should check: is a swap (or a cut-short search save) waiting?
/// (For tests and messages.) Only looks; deletes nothing.
pub fn leftovers(dir: &Path) -> bool {
    [NEW, OLD, NEXT, INDEX_NEW]
        .iter()
        .any(|name| path(dir, name).exists())
}

/// The key a database was last locked with is not stored anywhere; this only
/// gives the mode word for messages.
pub fn mode_of(dir: &Path) -> LockMode {
    secrets::read_lock_mode(dir).unwrap_or(LockMode::Keyring)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::{AccountKey, key_from_passphrase};
    use crate::store::{Store, StoreError};

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tg-rekey-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn raw_key() -> DbKey {
        let hex = "ab".repeat(32);
        // The keyring path makes the same kind of key.
        secrets_key(&hex)
    }

    fn secrets_key(hex: &str) -> DbKey {
        struct One(String);
        impl secrets::KeyStore for One {
            fn load(&self) -> Result<Option<String>, secrets::SecretsError> {
                Ok(Some(self.0.clone()))
            }
            fn save(&self, _: &str) -> Result<(), secrets::SecretsError> {
                Ok(())
            }
            fn delete(&self) -> Result<(), secrets::SecretsError> {
                Ok(())
            }
        }
        secrets::key_from_keyring(&One(hex.to_string())).unwrap()
    }

    /// A database with one account and one saved password under `key`.
    fn make(dir: &Path, key: &DbKey) {
        let store = Store::open(&dir.join(DB), key).unwrap();
        store.ensure_account("a@example.com").unwrap();
        let account = AccountKey::new("a@example.com").unwrap();
        store.set_app_password(&account, "secretsecret").unwrap();
    }

    fn opens(dir: &Path, key: &DbKey) -> bool {
        Store::open(&dir.join(DB), key).is_ok()
    }

    #[test]
    fn rekey_moves_the_database_to_the_new_key_and_writes_the_mode_last() {
        let dir = temp_dir("move");
        let (old, new) = (raw_key(), key_from_passphrase("correct horse").unwrap());
        make(&dir, &old);
        change_key(&dir, &old, &new, LockMode::Passphrase).unwrap();
        assert!(opens(&dir, &new));
        assert!(matches!(
            Store::open(&dir.join(DB), &old),
            Err(StoreError::WrongKey)
        ));
        assert_eq!(secrets::read_lock_mode(&dir).unwrap(), LockMode::Passphrase);
        // The saved rows came along.
        let store = Store::open(&dir.join(DB), &new).unwrap();
        let account = AccountKey::new("a@example.com").unwrap();
        assert_eq!(
            store.app_password(&account).unwrap().as_deref(),
            Some("secretsecret")
        );
        assert!(dir.join(OLD).exists(), "kept until the next open");
        drop(store);
        finish_after_open(&dir);
        assert!(!leftovers(&dir));
        // And back again.
        change_key(&dir, &new, &old, LockMode::Keyring).unwrap();
        assert!(opens(&dir, &old));
        assert_eq!(secrets::read_lock_mode(&dir).unwrap(), LockMode::Keyring);
    }

    #[test]
    fn rekey_with_the_wrong_old_key_changes_nothing() {
        let dir = temp_dir("wrongold");
        let (old, other) = (raw_key(), key_from_passphrase("nope").unwrap());
        make(&dir, &old);
        let error = change_key(&dir, &other, &other, LockMode::Passphrase).unwrap_err();
        assert!(matches!(error, RekeyError::WrongKey));
        assert!(opens(&dir, &old));
        assert!(!leftovers(&dir));
        assert!(!dir.join(KEY_MODE_FILE).exists());
    }

    #[test]
    fn rekey_missing_key_mode_means_keyring() {
        let dir = temp_dir("nomode");
        assert_eq!(secrets::read_lock_mode(&dir).unwrap(), LockMode::Keyring);
        fs::write(dir.join(KEY_MODE_FILE), "banana").unwrap();
        assert!(secrets::read_lock_mode(&dir).is_err());
    }

    /// Stops the swap after `steps` of its file moves, like a crash.
    fn crash_after(dir: &Path, steps: u32, new_mode: LockMode) {
        let (db, new, old) = (path(dir, DB), path(dir, NEW), path(dir, OLD));
        crate::background::write_private(&path(dir, NEXT), new_mode.word().as_bytes()).unwrap();
        if steps >= 1 {
            fs::rename(&db, &old).unwrap();
        }
        if steps >= 2 {
            sidecars(dir);
            fs::rename(&new, &db).unwrap();
        }
    }

    /// Makes `mail.db.new` the way `change_key` does, without swapping.
    fn prepare_copy(dir: &Path, old: &DbKey, new: &DbKey) {
        let conn = open_keyed(&path(dir, DB), old).unwrap();
        conn.execute_batch(&format!(
            "ATTACH DATABASE '{}' AS fresh KEY {};",
            path(dir, NEW).to_string_lossy(),
            new.pragma_literal()
        ))
        .unwrap();
        conn.query_row("SELECT sqlcipher_export('fresh')", [], |_| Ok(()))
            .unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        conn.execute_batch(&format!("PRAGMA fresh.user_version = {version};"))
            .unwrap();
        conn.execute_batch("DETACH DATABASE fresh;").unwrap();
    }

    #[test]
    fn rekey_a_crash_at_every_step_leaves_one_database_that_opens() {
        let (old, new) = (raw_key(), key_from_passphrase("correct horse").unwrap());
        // Crash before the marker: the copy is thrown away, old key stays.
        let dir = temp_dir("crash-a");
        make(&dir, &old);
        prepare_copy(&dir, &old, &new);
        recover(&dir).unwrap();
        assert!(opens(&dir, &old));
        assert!(!leftovers(&dir));
        assert_eq!(secrets::read_lock_mode(&dir).unwrap(), LockMode::Keyring);
        // Crash after each file move: the swap is finished, new key opens.
        for steps in 0..=2 {
            let dir = temp_dir(&format!("crash-{steps}"));
            make(&dir, &old);
            prepare_copy(&dir, &old, &new);
            crash_after(&dir, steps, LockMode::Passphrase);
            recover(&dir).unwrap();
            assert!(opens(&dir, &new), "after {steps} moves");
            assert_eq!(secrets::read_lock_mode(&dir).unwrap(), LockMode::Passphrase);
            // Running recovery again changes nothing.
            recover(&dir).unwrap();
            assert!(opens(&dir, &new));
        }
    }

    fn put_index_files(dir: &Path) {
        fs::write(dir.join(INDEX), b"index").unwrap();
        fs::write(dir.join(INDEX_NEW), b"half").unwrap();
    }

    #[test]
    fn rekey_passphrase_change_removes_the_search_index() {
        let dir = temp_dir("index-gone");
        let (old, new) = (raw_key(), key_from_passphrase("correct horse").unwrap());
        make(&dir, &old);
        put_index_files(&dir);
        change_key(&dir, &old, &new, LockMode::Passphrase).unwrap();
        assert!(!dir.join(INDEX).exists());
        assert!(!dir.join(INDEX_NEW).exists());
        assert!(opens(&dir, &new));
    }

    #[test]
    fn rekey_a_refused_change_keeps_the_search_index() {
        let dir = temp_dir("index-kept");
        let (old, other) = (raw_key(), key_from_passphrase("nope").unwrap());
        make(&dir, &old);
        fs::write(dir.join(INDEX), b"index").unwrap();
        let error = change_key(&dir, &other, &other, LockMode::Passphrase).unwrap_err();
        assert!(matches!(error, RekeyError::WrongKey));
        assert_eq!(fs::read(dir.join(INDEX)).unwrap(), b"index");
    }

    #[test]
    fn rekey_leftovers_reports_the_search_temp_file_and_deletes_nothing() {
        let dir = temp_dir("index-temp");
        put_index_files(&dir);
        assert!(leftovers(&dir));
        assert!(dir.join(INDEX).exists());
        assert!(dir.join(INDEX_NEW).exists());
        fs::remove_file(dir.join(INDEX_NEW)).unwrap();
        assert!(
            !leftovers(&dir),
            "the finished index alone is not a leftover"
        );
        assert!(dir.join(INDEX).exists());
    }

    #[test]
    fn rekey_recover_removes_both_index_files_when_rolling_forward_or_undoing() {
        let (old, new) = (raw_key(), key_from_passphrase("correct horse").unwrap());
        // Rolled forward (crash after the marker).
        let dir = temp_dir("index-forward");
        make(&dir, &old);
        prepare_copy(&dir, &old, &new);
        put_index_files(&dir);
        crash_after(&dir, 0, LockMode::Passphrase);
        recover(&dir).unwrap();
        assert!(!dir.join(INDEX).exists());
        assert!(!dir.join(INDEX_NEW).exists());
        assert!(opens(&dir, &new));
        // Undone (crash before the marker).
        let dir = temp_dir("index-undone");
        make(&dir, &old);
        prepare_copy(&dir, &old, &new);
        put_index_files(&dir);
        recover(&dir).unwrap();
        assert!(!dir.join(INDEX).exists());
        assert!(!dir.join(INDEX_NEW).exists());
        assert!(opens(&dir, &old));
        // Nothing pending: an ordinary start keeps the index.
        let dir = temp_dir("index-calm");
        make(&dir, &old);
        fs::write(dir.join(INDEX), b"index").unwrap();
        recover(&dir).unwrap();
        assert!(dir.join(INDEX).exists());
    }

    #[test]
    fn rekey_an_old_file_with_no_database_is_put_back() {
        let dir = temp_dir("putback");
        let old = raw_key();
        make(&dir, &old);
        fs::rename(dir.join(DB), dir.join(OLD)).unwrap();
        recover(&dir).unwrap();
        assert!(opens(&dir, &old));
    }

    #[test]
    fn rekey_keeps_the_user_version() {
        let dir = temp_dir("version");
        let (old, new) = (raw_key(), key_from_passphrase("correct horse").unwrap());
        make(&dir, &old);
        let before = {
            let c = open_keyed(&dir.join(DB), &old).unwrap();
            c.query_row("PRAGMA user_version", [], |r| r.get::<_, i64>(0))
                .unwrap()
        };
        assert!(before > 0);
        change_key(&dir, &old, &new, LockMode::Passphrase).unwrap();
        let c = open_keyed(&dir.join(DB), &new).unwrap();
        let after: i64 = c
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn rekey_after_the_upgrade_from_12_to_13_keeps_the_outbox() {
        use crate::store::outbox::{Draft, State};
        let dir = temp_dir("v12-v13");
        let (old, new) = (raw_key(), key_from_passphrase("correct horse").unwrap());
        // A database as step 18 left it: version 12, no outbox tables.
        {
            let mut conn = open_keyed(&dir.join(DB), &old).unwrap();
            crate::store::schema::migrate_up_to(&mut conn, 12).unwrap();
            let version: i64 = conn
                .query_row("PRAGMA user_version", [], |r| r.get(0))
                .unwrap();
            assert_eq!(version, 12);
        }
        // Step 19 opens it: version 13, then mail waits in the outbox.
        let account = {
            let store = Store::open(&dir.join(DB), &old).unwrap();
            let account = store.ensure_account("a@example.com").unwrap();
            for n in 0..2 {
                let mut draft = Draft::blank();
                draft.to_list = "b@example.com".into();
                draft.body = format!("waiting {n}");
                store.outbox_create(account, &draft, 100 + n).unwrap();
            }
            account
        };
        change_key(&dir, &old, &new, LockMode::Passphrase).unwrap();
        let store = Store::open(&dir.join(DB), &new).unwrap();
        let conn = open_keyed(&dir.join(DB), &new).unwrap();
        let version: i64 = conn
            .query_row("PRAGMA user_version", [], |r| r.get(0))
            .unwrap();
        assert_eq!(version, i64::from(crate::store::schema::latest_version()));
        let rows = store.outbox_list(account, &[State::Draft]).unwrap();
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().any(|r| r.draft.body == "waiting 0"));
        assert!(rows.iter().any(|r| r.draft.body == "waiting 1"));
    }

    #[test]
    fn rekey_keeps_the_focus_rules() {
        use crate::focus::rules::SetText;
        let dir = temp_dir("focus");
        let (old, new) = (raw_key(), key_from_passphrase("correct horse").unwrap());
        make(&dir, &old);
        let (account, before) = {
            let store = Store::open(&dir.join(DB), &old).unwrap();
            let account = store.ensure_account("a@example.com").unwrap();
            store.focus_add_address(account, "b@example.com").unwrap();
            let set = SetText {
                address: "c@example.com".into(),
                words: vec!["run failed".into()],
                blocked: vec!["webinar".into()],
            };
            store.focus_save_set(account, None, &set).unwrap();
            (account, store.focus_rules(account).unwrap())
        };
        change_key(&dir, &old, &new, LockMode::Passphrase).unwrap();
        let store = Store::open(&dir.join(DB), &new).unwrap();
        let after = store.focus_rules(account).unwrap();
        assert!(!after.is_empty() && after == before);
    }

    #[cfg(unix)]
    #[test]
    fn rekey_key_mode_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("mode-perm");
        secrets::write_lock_mode(&dir, LockMode::Passphrase).unwrap();
        let mode = fs::metadata(dir.join(KEY_MODE_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn rekey_passphrase_is_never_printed() {
        let secret = crate::secrets::Passphrase::new("hunter2-hunter2").unwrap();
        assert!(!format!("{secret:?}").contains("hunter2"));
        assert!(crate::secrets::Passphrase::new("").is_err());
        assert!(crate::secrets::Passphrase::new("a\0b").is_err());
        assert!(crate::secrets::Passphrase::new("short").unwrap().is_short());
    }
}
