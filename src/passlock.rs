//! Turning the passphrase lock on, changing it and turning it off.
//!
//! The database is copied under the new key ([`crate::store::rekey`]) and the
//! app password moves between the keyring and the encrypted database: with a
//! lock it lives only inside the database, so someone who has only the
//! computer login cannot read it. Never log a key, a passphrase or a password.
//!
//! The caller closes the window first: no other handle may hold `mail.db`
//! (Windows cannot rename an open file) and nothing may write to it.

use std::path::Path;

use crate::lock::{Probe, Who, WriterLock, probe};
use crate::secrets::{self, AccountKey, AppPassword, DbKey, KeyStore, LockMode, Passphrase};
use crate::store::{Store, rekey};

#[derive(Debug, Clone)]
pub enum LockChange {
    /// Turn the lock on (it was off).
    Set(Passphrase),
    /// A new passphrase (the lock was on).
    Change(Passphrase),
    /// Back to a random key in the keyring.
    Remove,
}

/// What `apply` needs to know.
pub struct Context<'a> {
    pub dir: &'a Path,
    pub address: &'a str,
    pub app_password: &'a AppPassword,
    /// The database key as it is now.
    pub current_key: &'a DbKey,
    /// Where the random database key lives when there is no lock.
    pub database_key_slot: &'a dyn KeyStore,
    /// This account's app password slot in the keyring.
    pub app_password_slot: &'a dyn KeyStore,
}

/// Does the change. On an error nothing was changed (the copy is checked
/// before it replaces the database). The message is plain words.
pub fn apply(ctx: &Context<'_>, change: &LockChange) -> Result<(), String> {
    // The hidden download, or another window, must not write meanwhile.
    let _writer = WriterLock::acquire(ctx.dir, Who::Sync).map_err(|e| e.to_string())?;
    let account = AccountKey::new(ctx.address).map_err(|e| e.to_string())?;
    let db = ctx.dir.join("mail.db");
    let (new_key, new_mode) = match change {
        LockChange::Set(p) | LockChange::Change(p) => {
            (p.key().map_err(|e| e.to_string())?, LockMode::Passphrase)
        }
        LockChange::Remove => (
            secrets::key_from_keyring(ctx.database_key_slot).map_err(|e| e.to_string())?,
            LockMode::Keyring,
        ),
    };
    rekey::change_key(ctx.dir, ctx.current_key, &new_key, new_mode).map_err(|e| e.to_string())?;
    // The copy is in place. Move the app password to where the new mode keeps it.
    let store = Store::open(&db, &new_key).map_err(|e| e.to_string())?;
    match change {
        LockChange::Set(_) => {
            store
                .set_app_password(&account, ctx.app_password.to_storage_string())
                .map_err(|e| e.to_string())?;
            // Only now take it out of the keyring.
            if ctx.app_password_slot.delete().is_err() {
                log::warn!("lock: the old keyring password could not be removed");
            }
        }
        LockChange::Change(_) => {}
        LockChange::Remove => {
            ctx.app_password_slot
                .save(ctx.app_password.to_storage_string())
                .map_err(|e| e.to_string())?;
            let back = ctx.app_password_slot.load().map_err(|e| e.to_string())?;
            if back.as_deref() != Some(ctx.app_password.to_storage_string()) {
                return Err(
                    "The app password could not be saved in the keyring. The lock \
                            was removed, but the saved password is still in the database."
                        .into(),
                );
            }
            store
                .clear_app_password(&account)
                .map_err(|e| e.to_string())?;
        }
    }
    drop(store);
    rekey::finish_after_open(ctx.dir);
    log::info!("lock: changed to {}", new_mode.word());
    Ok(())
}

/// The files that make up the local copy of the mail and how it is locked.
/// "Forgot the passphrase, start again" removes exactly these, and nothing
/// else (not the log, not anything on Gmail).
const LOCAL_COPY: [&str; 8] = [
    "mail.db",
    "mail.db-wal",
    "mail.db-shm",
    "mail.db.new",
    "mail.db.old",
    "key.mode",
    "key.mode.next",
    "onboarding.done",
];

/// Deletes the local copy of the mail. The mail is downloaded again after the
/// next setup (and counts against Gmail's daily limit again). Gmail is not
/// touched. The caller asks first.
pub fn delete_local_copy(dir: &Path) -> std::io::Result<()> {
    // Asked at the passphrase prompt, before any window stopped a hidden copy.
    crate::background::stop_before_lock_change(dir);
    if let Ok(Probe::Busy(Some(holder))) = probe(dir)
        && holder.who.is_hidden_copy()
    {
        return Err(std::io::Error::other(
            "a hidden copy is still using it: run `tgm background stop`, then try again",
        ));
    }
    for name in LOCAL_COPY {
        match std::fs::remove_file(dir.join(name)) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(error),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::fs;
    use std::path::PathBuf;

    use crate::secrets::SecretsError;

    struct Slot(RefCell<Option<String>>);

    impl Slot {
        fn new(value: Option<&str>) -> Self {
            Self(RefCell::new(value.map(str::to_string)))
        }
    }

    impl KeyStore for Slot {
        fn load(&self) -> Result<Option<String>, SecretsError> {
            Ok(self.0.borrow().clone())
        }
        fn save(&self, value: &str) -> Result<(), SecretsError> {
            *self.0.borrow_mut() = Some(value.to_string());
            Ok(())
        }
        fn delete(&self) -> Result<(), SecretsError> {
            *self.0.borrow_mut() = None;
            Ok(())
        }
    }

    const ADDRESS: &str = "a@example.test";
    const PASSWORD: &str = "abcdefghijklmnop";

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tg-passlock-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// A database under a random keyring key, with the password in the
    /// keyring slot (no lock).
    fn keyring_setup(dir: &Path) -> (Slot, Slot, DbKey) {
        let db_slot = Slot::new(None);
        let key = secrets::key_from_keyring(&db_slot).unwrap();
        let store = Store::open(&dir.join("mail.db"), &key).unwrap();
        store.ensure_account(ADDRESS).unwrap();
        (db_slot, Slot::new(Some(PASSWORD)), key)
    }

    fn context<'a>(
        dir: &'a Path,
        password: &'a AppPassword,
        key: &'a DbKey,
        db_slot: &'a Slot,
        app_slot: &'a Slot,
    ) -> Context<'a> {
        Context {
            dir,
            address: ADDRESS,
            app_password: password,
            current_key: key,
            database_key_slot: db_slot,
            app_password_slot: app_slot,
        }
    }

    #[test]
    fn passlock_set_change_and_remove_keep_the_mail_and_move_the_password() {
        let dir = temp_dir("cycle");
        let (db_slot, app_slot, key) = keyring_setup(&dir);
        let password = AppPassword::from_typed(PASSWORD).unwrap();
        let account = AccountKey::new(ADDRESS).unwrap();

        // Set.
        let first = Passphrase::new("first passphrase").unwrap();
        let ctx = context(&dir, &password, &key, &db_slot, &app_slot);
        apply(&ctx, &LockChange::Set(first.clone())).unwrap();
        assert_eq!(secrets::read_lock_mode(&dir).unwrap(), LockMode::Passphrase);
        let store = Store::open(&dir.join("mail.db"), &first.key().unwrap()).unwrap();
        assert_eq!(
            store.app_password(&account).unwrap().as_deref(),
            Some(PASSWORD)
        );
        drop(store);
        assert!(app_slot.load().unwrap().is_none(), "left the keyring");
        assert!(Store::open(&dir.join("mail.db"), &key).is_err());
        assert!(!rekey::leftovers(&dir));

        // Change.
        let second = Passphrase::new("second passphrase").unwrap();
        let first_key = first.key().unwrap();
        let ctx = context(&dir, &password, &first_key, &db_slot, &app_slot);
        apply(&ctx, &LockChange::Change(second.clone())).unwrap();
        assert!(Store::open(&dir.join("mail.db"), &second.key().unwrap()).is_ok());
        assert!(Store::open(&dir.join("mail.db"), &first.key().unwrap()).is_err());

        // Remove: back to the keyring key and the keyring password.
        let second_key = second.key().unwrap();
        let ctx = context(&dir, &password, &second_key, &db_slot, &app_slot);
        apply(&ctx, &LockChange::Remove).unwrap();
        assert_eq!(secrets::read_lock_mode(&dir).unwrap(), LockMode::Keyring);
        let store = Store::open(&dir.join("mail.db"), &key).unwrap();
        assert_eq!(store.app_password(&account).unwrap(), None);
        assert_eq!(app_slot.load().unwrap().as_deref(), Some(PASSWORD));
        assert_eq!(
            store.first_account_email().unwrap().as_deref(),
            Some(ADDRESS)
        );
    }

    #[test]
    fn passlock_is_refused_while_a_background_copy_holds_the_lock() {
        let dir = temp_dir("busy");
        let (db_slot, app_slot, key) = keyring_setup(&dir);
        let password = AppPassword::from_typed(PASSWORD).unwrap();
        let _held = WriterLock::acquire(&dir, Who::Background).unwrap();
        let ctx = context(&dir, &password, &key, &db_slot, &app_slot);
        let error = apply(&ctx, &LockChange::Set(Passphrase::new("x y z").unwrap())).unwrap_err();
        assert!(error.contains("background download"), "{error}");
        // Nothing changed.
        assert!(Store::open(&dir.join("mail.db"), &key).is_ok());
        assert!(!dir.join("key.mode").exists());
        assert_eq!(app_slot.load().unwrap().as_deref(), Some(PASSWORD));
    }

    #[test]
    fn passlock_a_failed_copy_changes_nothing() {
        let dir = temp_dir("fails");
        let (db_slot, app_slot, key) = keyring_setup(&dir);
        let password = AppPassword::from_typed(PASSWORD).unwrap();
        // The caller names the wrong current key.
        let wrong = secrets::key_from_passphrase("not the key").unwrap();
        let ctx = context(&dir, &password, &wrong, &db_slot, &app_slot);
        assert!(apply(&ctx, &LockChange::Set(Passphrase::new("x y z").unwrap())).is_err());
        assert!(Store::open(&dir.join("mail.db"), &key).is_ok());
        assert_eq!(app_slot.load().unwrap().as_deref(), Some(PASSWORD));
        assert!(!rekey::leftovers(&dir));
    }

    #[test]
    fn passlock_forgot_deletes_the_local_copy_and_only_that() {
        let dir = temp_dir("forgot");
        let (_db_slot, _app_slot, _key) = keyring_setup(&dir);
        fs::write(dir.join("key.mode"), "passphrase").unwrap();
        fs::write(dir.join("terminal-gmail.log"), "log").unwrap();
        delete_local_copy(&dir).unwrap();
        assert!(!dir.join("mail.db").exists());
        assert!(!dir.join("key.mode").exists());
        assert!(dir.join("terminal-gmail.log").exists());
        // Nothing there: still fine.
        delete_local_copy(&dir).unwrap();
    }
}
