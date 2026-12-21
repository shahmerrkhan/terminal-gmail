//! The key that unlocks the mail database.
//!
//! Normally a random key lives in the system keyring. Without a keyring, a
//! passphrase typed by the user is used instead. Nothing here logs a key or a
//! passphrase, and a failure never creates a second key: a lost or unreadable
//! key is reported, never replaced.
//!
//! The Gmail app password has one slot per account, named after the account's
//! address, so a second login cannot overwrite the first. The old shared slot
//! is moved by [`move_legacy_password`], which deletes it only after the new
//! slot has been read back and found identical.

use std::fmt;

const SERVICE: &str = "terminal-gmail";
const DB_KEY_USER: &str = "database-key";
/// The old shared slot, and the start of every per-account slot name.
const APP_PASSWORD_USER: &str = "app-password";
/// The start of the name of a per-account password row in the database (used
/// when there is no keyring).
const APP_PASSWORD_ROW: &str = "app_password";
const KEY_BYTES: usize = 32;

#[derive(Debug, PartialEq, Eq)]
pub enum SecretsError {
    /// There is no keyring on this machine, or it cannot be reached.
    KeyringUnavailable,
    /// The keyring exists but is locked, or access was refused.
    KeyringLocked,
    /// The keyring holds something that is not a database key. It is left as is.
    StoredKeyInvalid,
    /// The passphrase is empty or contains a NUL character.
    BadPassphrase,
    /// The system could not provide random numbers.
    NoRandomness,
    /// The app password is empty once spaces and control characters are removed.
    EmptyAppPassword,
    /// The account address is empty or has control characters, so it cannot
    /// name a password slot.
    BadAddress,
    /// `key.mode` cannot be read or written, or holds an unknown word.
    LockModeUnreadable,
}

impl fmt::Display for SecretsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::KeyringUnavailable => "no keyring is available on this machine",
            Self::KeyringLocked => "the keyring is locked; unlock it and start again",
            Self::StoredKeyInvalid => "the keyring holds an invalid database key",
            Self::BadPassphrase => "the passphrase must not be empty or contain NUL",
            Self::NoRandomness => "the system could not provide random numbers",
            Self::EmptyAppPassword => "the app password is empty",
            Self::BadAddress => "the account address cannot be used to name a saved password",
            Self::LockModeUnreadable => "the file key.mode cannot be read or written",
        })
    }
}

impl std::error::Error for SecretsError {}

/// One secret slot in a keyring.
pub trait KeyStore {
    /// `Ok(None)` means the slot is empty.
    fn load(&self) -> Result<Option<String>, SecretsError>;
    fn save(&self, value: &str) -> Result<(), SecretsError>;
    /// Removes the slot. Removing an empty slot is not an error.
    fn delete(&self) -> Result<(), SecretsError>;
}

/// An account address, checked and tidied so it can name a password slot.
/// Case does not matter and spaces around it are dropped. It never prints.
#[derive(Clone, PartialEq, Eq)]
pub struct AccountKey(String);

impl AccountKey {
    pub fn new(address: &str) -> Result<Self, SecretsError> {
        let tidy = address.trim().to_ascii_lowercase();
        if tidy.is_empty() || tidy.chars().any(char::is_control) {
            return Err(SecretsError::BadAddress);
        }
        Ok(Self(tidy))
    }

    /// The user part of this account's keyring entry.
    fn keyring_user(&self) -> String {
        format!("{APP_PASSWORD_USER}:{}", self.0)
    }

    /// The name of this account's password row in the database.
    pub fn row_name(&self) -> String {
        format!("{APP_PASSWORD_ROW}:{}", self.0)
    }
}

impl fmt::Debug for AccountKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AccountKey(..)")
    }
}

/// What [`move_legacy_password`] did. The name is safe to log.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveOutcome {
    /// The old shared slot is empty.
    NothingToMove,
    /// The account's own slot already held the same password; the old slot
    /// was removed.
    AlreadyMoved,
    /// Copied, read back, and the old slot removed.
    Moved,
    /// Copied and read back, but the old slot could not be removed. Nothing
    /// is lost; the next start tries again.
    MovedLegacyKept,
    /// The copy did not work. The old slot is untouched.
    NotMoved(NotMovedReason),
    /// Both slots hold a password and they differ. Nothing was changed.
    BothDiffer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotMovedReason {
    WriteFailed,
    ReadBackFailed,
    ReadBackDiffers,
}

impl MoveOutcome {
    pub fn name(self) -> &'static str {
        match self {
            Self::NothingToMove => "nothing to move",
            Self::AlreadyMoved => "already moved",
            Self::Moved => "moved",
            Self::MovedLegacyKept => "moved, old slot kept",
            Self::NotMoved(NotMovedReason::WriteFailed) => "not moved: write failed",
            Self::NotMoved(NotMovedReason::ReadBackFailed) => "not moved: read-back failed",
            Self::NotMoved(NotMovedReason::ReadBackDiffers) => "not moved: read-back differs",
            Self::BothDiffer => "both slots differ",
        }
    }
}

/// Moves the password from the old shared slot to the account's own slot.
///
/// The old slot is deleted only after the new slot has been read back and
/// holds exactly the same text. Every other path leaves the old slot alone,
/// so a failure at any point cannot lose the saved password. A locked or
/// missing keyring is an error, as everywhere else.
pub fn move_legacy_password(
    legacy: &dyn KeyStore,
    current: &dyn KeyStore,
) -> Result<MoveOutcome, SecretsError> {
    let Some(old) = legacy.load()? else {
        return Ok(MoveOutcome::NothingToMove);
    };
    match current.load()? {
        // Verified by this very read: the new slot holds the same text.
        Some(existing) if existing == old => Ok(match legacy.delete() {
            Ok(()) => MoveOutcome::AlreadyMoved,
            Err(_) => MoveOutcome::MovedLegacyKept,
        }),
        Some(_) => Ok(MoveOutcome::BothDiffer),
        None => Ok(copy_verified(legacy, current, &old)),
    }
}

/// For the case where both slots differ and a login proved that the old one
/// is the right password: writes it to the account's own slot, checks it, and
/// only then removes the old slot. What the own slot held before is not kept,
/// because the login just showed it to be wrong.
pub fn replace_with_legacy_password(
    legacy: &dyn KeyStore,
    current: &dyn KeyStore,
) -> Result<MoveOutcome, SecretsError> {
    let Some(old) = legacy.load()? else {
        return Ok(MoveOutcome::NothingToMove);
    };
    Ok(copy_verified(legacy, current, &old))
}

/// Which saved passwords to use after [`move_legacy_password`]: the one to
/// try first, and one to try if Gmail says the first is wrong.
///
/// - Normally the account's own slot holds the password.
/// - If the move did not work, the old slot still holds it, so that is used
///   for this run and the move is tried again at the next start.
/// - If both slots hold different passwords, the own slot is tried first and
///   the old one second.
pub fn passwords_after_move(
    legacy: &dyn KeyStore,
    current: &dyn KeyStore,
    outcome: MoveOutcome,
) -> Result<(Option<String>, Option<String>), SecretsError> {
    match outcome {
        MoveOutcome::NotMoved(_) => {
            let own = current.load().ok().flatten();
            match own {
                Some(own) => Ok((Some(own), None)),
                None => Ok((legacy.load()?, None)),
            }
        }
        MoveOutcome::BothDiffer => Ok((current.load()?, legacy.load()?)),
        _ => Ok((current.load()?, None)),
    }
}

fn copy_verified(legacy: &dyn KeyStore, current: &dyn KeyStore, old: &str) -> MoveOutcome {
    if current.save(old).is_err() {
        return MoveOutcome::NotMoved(NotMovedReason::WriteFailed);
    }
    match current.load() {
        Ok(Some(back)) if back == old => {}
        Ok(_) => {
            let _ = current.delete();
            return MoveOutcome::NotMoved(NotMovedReason::ReadBackDiffers);
        }
        Err(_) => {
            let _ = current.delete();
            return MoveOutcome::NotMoved(NotMovedReason::ReadBackFailed);
        }
    }
    // Only now, with the copy read back and identical, is the old slot removed.
    match legacy.delete() {
        Ok(()) => MoveOutcome::Moved,
        Err(_) => MoveOutcome::MovedLegacyKept,
    }
}

/// The database key, ready to hand to SQLCipher. Never printed.
#[derive(Clone)]
pub struct DbKey(String);

impl DbKey {
    /// The SQL text for `PRAGMA key = ...`.
    pub(crate) fn pragma_literal(&self) -> &str {
        &self.0
    }

    /// Is this key a typed passphrase (as opposed to a random keyring key)?
    pub(crate) fn is_passphrase(&self) -> bool {
        self.0.starts_with('\'')
    }
}

impl fmt::Debug for DbKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DbKey(..)")
    }
}

/// The Gmail app password. It has no `Display`, and `Debug` hides it, so it
/// cannot end up in a log or an error message by accident.
#[derive(Clone)]
pub struct AppPassword(String);

impl AppPassword {
    /// From what the user typed. Google shows the code in groups with spaces,
    /// so every whitespace and control character is removed.
    pub fn from_typed(text: &str) -> Result<Self, SecretsError> {
        let cleaned: String = text
            .chars()
            .filter(|c| !c.is_whitespace() && !c.is_control())
            .collect();
        if cleaned.is_empty() {
            return Err(SecretsError::EmptyAppPassword);
        }
        Ok(Self(cleaned))
    }

    /// For the one place that sends it to Gmail.
    pub(crate) fn expose(&self) -> &str {
        &self.0
    }

    /// For storing. Never log the result.
    pub fn to_storage_string(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for AppPassword {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("AppPassword(..)")
    }
}

/// The passphrase of the lock. Kept in memory for the session only (for the
/// Settings page and for the hidden download copy). It has no `Display`,
/// `Debug` hides it, and its memory is overwritten when it is dropped (best
/// effort: plain Rust, no new crate).
#[derive(Clone)]
pub struct Passphrase(String);

impl Passphrase {
    /// Checks the text the same way [`key_from_passphrase`] does.
    pub fn new(text: &str) -> Result<Self, SecretsError> {
        if text.is_empty() || text.contains('\0') {
            return Err(SecretsError::BadPassphrase);
        }
        Ok(Self(text.to_string()))
    }

    pub fn key(&self) -> Result<DbKey, SecretsError> {
        key_from_passphrase(&self.0)
    }

    /// For the one place that shows it on the Settings page, and the pipe to
    /// the hidden copy. Never log the result.
    pub fn expose(&self) -> &str {
        &self.0
    }

    /// Is it shorter than eight characters? Only a hint, never a rule.
    pub fn is_short(&self) -> bool {
        self.0.chars().count() < 8
    }
}

impl Drop for Passphrase {
    fn drop(&mut self) {
        let mut bytes = std::mem::take(&mut self.0).into_bytes();
        bytes.fill(0);
        std::hint::black_box(&bytes);
    }
}

impl fmt::Debug for Passphrase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Passphrase(..)")
    }
}

/// How the database key is kept. The database cannot say it (it is
/// encrypted), so one word sits in the small file `key.mode` next to it.
/// No file means `Keyring`, so every install made before the lock existed
/// keeps working untouched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    Keyring,
    Passphrase,
}

pub const KEY_MODE_FILE: &str = "key.mode";

impl LockMode {
    pub fn word(self) -> &'static str {
        match self {
            Self::Keyring => "keyring",
            Self::Passphrase => "passphrase",
        }
    }

    fn from_word(text: &str) -> Option<Self> {
        match text.trim() {
            "keyring" => Some(Self::Keyring),
            "passphrase" => Some(Self::Passphrase),
            _ => None,
        }
    }
}

/// Reads `key.mode`. A missing file is `Keyring`; a file with an unknown word
/// is an error (a wrong guess could ask for the wrong key and look like
/// data loss).
pub fn read_lock_mode(dir: &std::path::Path) -> Result<LockMode, SecretsError> {
    read_lock_file(&dir.join(KEY_MODE_FILE))
}

pub(crate) fn read_lock_file(path: &std::path::Path) -> Result<LockMode, SecretsError> {
    match std::fs::read_to_string(path) {
        Ok(text) => LockMode::from_word(&text).ok_or(SecretsError::LockModeUnreadable),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(LockMode::Keyring),
        Err(_) => Err(SecretsError::LockModeUnreadable),
    }
}

/// Writes `key.mode` (private, temp file then rename, never held open).
pub fn write_lock_mode(dir: &std::path::Path, mode: LockMode) -> Result<(), SecretsError> {
    crate::background::write_private(&dir.join(KEY_MODE_FILE), mode.word().as_bytes())
        .map_err(|_| SecretsError::LockModeUnreadable)
}

/// Reads the key from the keyring, or makes and saves a new random one if the
/// slot is empty. A key that is present but invalid is an error, not replaced.
pub fn key_from_keyring(store: &dyn KeyStore) -> Result<DbKey, SecretsError> {
    match store.load()? {
        Some(hex) if is_valid_hex_key(&hex) => Ok(raw_key(&hex)),
        Some(_) => Err(SecretsError::StoredKeyInvalid),
        None => {
            let mut bytes = [0u8; KEY_BYTES];
            getrandom::fill(&mut bytes).map_err(|_| SecretsError::NoRandomness)?;
            let hex = to_hex(&bytes);
            store.save(&hex)?;
            Ok(raw_key(&hex))
        }
    }
}

/// Makes a key from a typed passphrase. SQLCipher stretches it itself.
pub fn key_from_passphrase(passphrase: &str) -> Result<DbKey, SecretsError> {
    if passphrase.is_empty() || passphrase.contains('\0') {
        return Err(SecretsError::BadPassphrase);
    }
    Ok(DbKey(format!("'{}'", passphrase.replace('\'', "''"))))
}

pub(crate) fn raw_key(hex: &str) -> DbKey {
    DbKey(format!("\"x'{hex}'\""))
}

fn is_valid_hex_key(text: &str) -> bool {
    text.len() == KEY_BYTES * 2 && text.bytes().all(|b| b.is_ascii_hexdigit())
}

fn to_hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// The real system keyring.
pub struct SystemKeyring {
    service: &'static str,
    user: String,
}

/// Where the speed test keeps its own throwaway key: another service name, so
/// it can never read, replace or delete the key of the real database.
const BENCH_SERVICE: &str = "terminal-gmail-bench";

impl SystemKeyring {
    pub fn database_key() -> Self {
        Self {
            service: SERVICE,
            user: DB_KEY_USER.to_string(),
        }
    }

    /// The throwaway key of the speed test (`bench`). Never the real one.
    pub fn bench_database_key() -> Self {
        Self {
            service: BENCH_SERVICE,
            user: "bench-database-key".to_string(),
        }
    }

    /// The slot for one account's Gmail app password, next to the database
    /// key. Used only in keyring mode; without a keyring it lives in the
    /// encrypted database.
    pub fn app_password(account: &AccountKey) -> Self {
        Self {
            service: SERVICE,
            user: account.keyring_user(),
        }
    }

    /// The old slot that every account used to share. It is only read to move
    /// its password to the account's own slot.
    pub fn legacy_app_password() -> Self {
        Self {
            service: SERVICE,
            user: APP_PASSWORD_USER.to_string(),
        }
    }

    fn entry(&self) -> Result<keyring::Entry, SecretsError> {
        keyring::Entry::new(self.service, &self.user).map_err(map_error)
    }
}

impl KeyStore for SystemKeyring {
    fn load(&self) -> Result<Option<String>, SecretsError> {
        match self.entry()?.get_password() {
            Ok(value) => Ok(Some(value)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(error) => Err(map_error(error)),
        }
    }

    fn save(&self, value: &str) -> Result<(), SecretsError> {
        self.entry()?.set_password(value).map_err(map_error)
    }

    fn delete(&self) -> Result<(), SecretsError> {
        match self.entry()?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(error) => Err(map_error(error)),
        }
    }
}

fn map_error(error: keyring::Error) -> SecretsError {
    match error {
        keyring::Error::NoStorageAccess(_) => SecretsError::KeyringLocked,
        _ => SecretsError::KeyringUnavailable,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// A keyring slot in memory. `fail` makes every call fail like a real
    /// problem. The other switches break one step. Every call is written to a
    /// log that can be shared between slots, to check the order of calls.
    struct FakeKeyring {
        name: &'static str,
        slot: RefCell<Option<String>>,
        fail: Option<SecretsError>,
        fail_save: bool,
        fail_delete: bool,
        fail_load_after_save: bool,
        /// After a save, loads answer with this instead of what was saved.
        wrong_read_back: Option<&'static str>,
        saved_once: RefCell<bool>,
        log: Rc<RefCell<Vec<String>>>,
    }

    impl FakeKeyring {
        fn new(slot: Option<&str>) -> Self {
            Self::named("slot", slot, Rc::default())
        }
        fn named(name: &'static str, slot: Option<&str>, log: Rc<RefCell<Vec<String>>>) -> Self {
            Self {
                name,
                slot: RefCell::new(slot.map(String::from)),
                fail: None,
                fail_save: false,
                fail_delete: false,
                fail_load_after_save: false,
                wrong_read_back: None,
                saved_once: RefCell::new(false),
                log,
            }
        }
        fn failing(error: SecretsError) -> Self {
            let mut keyring = Self::new(None);
            keyring.fail = Some(error);
            keyring
        }
        fn error(&self) -> Option<SecretsError> {
            match self.fail {
                Some(SecretsError::KeyringLocked) => Some(SecretsError::KeyringLocked),
                Some(_) => Some(SecretsError::KeyringUnavailable),
                None => None,
            }
        }
        fn note(&self, what: &str) {
            self.log.borrow_mut().push(format!("{}:{what}", self.name));
        }
        fn value(&self) -> Option<String> {
            self.slot.borrow().clone()
        }
    }

    impl KeyStore for FakeKeyring {
        fn load(&self) -> Result<Option<String>, SecretsError> {
            self.note("load");
            if let Some(error) = self.error() {
                return Err(error);
            }
            if *self.saved_once.borrow() {
                if self.fail_load_after_save {
                    return Err(SecretsError::KeyringUnavailable);
                }
                if let Some(wrong) = self.wrong_read_back {
                    return Ok(Some(wrong.to_string()));
                }
            }
            Ok(self.slot.borrow().clone())
        }
        fn save(&self, value: &str) -> Result<(), SecretsError> {
            self.note("save");
            if let Some(error) = self.error() {
                return Err(error);
            }
            if self.fail_save {
                return Err(SecretsError::KeyringUnavailable);
            }
            *self.slot.borrow_mut() = Some(value.to_string());
            *self.saved_once.borrow_mut() = true;
            Ok(())
        }
        fn delete(&self) -> Result<(), SecretsError> {
            self.note("delete");
            if let Some(error) = self.error() {
                return Err(error);
            }
            if self.fail_delete {
                return Err(SecretsError::KeyringUnavailable);
            }
            *self.slot.borrow_mut() = None;
            Ok(())
        }
    }

    #[test]
    fn secrets_first_run_makes_and_saves_a_key() {
        let keyring = FakeKeyring::new(None);
        let key = key_from_keyring(&keyring).unwrap();
        let saved = keyring.slot.borrow().clone().unwrap();
        assert!(is_valid_hex_key(&saved));
        assert_eq!(key.pragma_literal(), format!("\"x'{saved}'\""));
    }

    #[test]
    fn secrets_second_run_reuses_the_saved_key() {
        let keyring = FakeKeyring::new(None);
        let first = key_from_keyring(&keyring).unwrap();
        let second = key_from_keyring(&keyring).unwrap();
        assert_eq!(first.pragma_literal(), second.pragma_literal());
    }

    #[test]
    fn secrets_keys_are_random() {
        let a = key_from_keyring(&FakeKeyring::new(None)).unwrap();
        let b = key_from_keyring(&FakeKeyring::new(None)).unwrap();
        assert_ne!(a.pragma_literal(), b.pragma_literal());
    }

    #[test]
    fn secrets_invalid_stored_key_is_kept_not_replaced() {
        let keyring = FakeKeyring::new(Some("not a key"));
        assert_eq!(
            key_from_keyring(&keyring).unwrap_err(),
            SecretsError::StoredKeyInvalid
        );
        assert_eq!(keyring.value().as_deref(), Some("not a key"));
    }

    #[test]
    fn secrets_locked_and_missing_keyrings_are_told_apart() {
        let locked = FakeKeyring::failing(SecretsError::KeyringLocked);
        let missing = FakeKeyring::failing(SecretsError::KeyringUnavailable);
        assert_eq!(
            key_from_keyring(&locked).unwrap_err(),
            SecretsError::KeyringLocked
        );
        assert_eq!(
            key_from_keyring(&missing).unwrap_err(),
            SecretsError::KeyringUnavailable
        );
        assert!(locked.value().is_none());
    }

    #[test]
    fn secrets_passphrase_is_quoted_and_checked() {
        let key = key_from_passphrase("it's a pass").unwrap();
        assert_eq!(key.pragma_literal(), "'it''s a pass'");
        assert_eq!(
            key_from_passphrase("").unwrap_err(),
            SecretsError::BadPassphrase
        );
        assert_eq!(
            key_from_passphrase("a\0b").unwrap_err(),
            SecretsError::BadPassphrase
        );
    }

    #[test]
    fn secrets_app_password_drops_spaces_and_control_characters() {
        let password = AppPassword::from_typed(" abcd efgh\tijkl\u{7}mnop\n").unwrap();
        assert_eq!(password.expose(), "abcdefghijklmnop");
        assert_eq!(
            AppPassword::from_typed(" \t\n").unwrap_err(),
            SecretsError::EmptyAppPassword
        );
    }

    #[test]
    fn secrets_app_password_is_never_printed() {
        let password = AppPassword::from_typed("hunter2hunter2").unwrap();
        assert!(!format!("{password:?}").contains("hunter2"));
    }

    #[test]
    fn secrets_key_is_never_printed() {
        let key = key_from_passphrase("hunter2").unwrap();
        assert!(!format!("{key:?}").contains("hunter2"));
    }

    // ---- one password slot per account, and the move from the old slot ----

    const OLD: &str = "oldpasswordvalue";

    /// A legacy and a current slot sharing one call log.
    fn pair(
        legacy: Option<&str>,
        current: Option<&str>,
    ) -> (FakeKeyring, FakeKeyring, Rc<RefCell<Vec<String>>>) {
        let log: Rc<RefCell<Vec<String>>> = Rc::default();
        (
            FakeKeyring::named("legacy", legacy, Rc::clone(&log)),
            FakeKeyring::named("current", current, Rc::clone(&log)),
            log,
        )
    }

    fn position(log: &Rc<RefCell<Vec<String>>>, call: &str) -> Option<usize> {
        log.borrow().iter().position(|c| c == call)
    }

    #[test]
    fn secrets_account_slots_differ_per_address_and_ignore_case() {
        let a = AccountKey::new("A@example.test").unwrap();
        let a_again = AccountKey::new("  a@EXAMPLE.test ").unwrap();
        let b = AccountKey::new("b@example.test").unwrap();
        assert_eq!(a, a_again);
        assert_ne!(a.keyring_user(), b.keyring_user());
        assert_ne!(a.row_name(), b.row_name());
        assert_ne!(
            a.keyring_user(),
            APP_PASSWORD_USER,
            "not the old shared slot"
        );
    }

    #[test]
    fn secrets_bad_addresses_cannot_name_a_slot() {
        for bad in [
            "",
            "   ",
            "a\0b@example.test",
            "a\n@example.test",
            "a\u{7}@x",
        ] {
            assert_eq!(AccountKey::new(bad).unwrap_err(), SecretsError::BadAddress);
        }
    }

    #[test]
    fn secrets_saving_for_one_account_leaves_the_other_alone() {
        let a = FakeKeyring::new(Some("password-of-a"));
        let b = FakeKeyring::new(None);
        b.save("password-of-b").unwrap();
        assert_eq!(a.value().as_deref(), Some("password-of-a"));
        assert_eq!(b.value().as_deref(), Some("password-of-b"));
    }

    #[test]
    fn secrets_account_key_is_never_printed() {
        let key = AccountKey::new("someone@example.test").unwrap();
        assert!(!format!("{key:?}").contains("someone"));
    }

    #[test]
    fn secrets_move_nothing_to_move_when_the_old_slot_is_empty() {
        let (legacy, current, _) = pair(None, None);
        assert_eq!(
            move_legacy_password(&legacy, &current).unwrap(),
            MoveOutcome::NothingToMove
        );
        assert!(current.value().is_none());
    }

    #[test]
    fn secrets_move_copies_checks_then_removes_the_old_slot() {
        let (legacy, current, log) = pair(Some(OLD), None);
        assert_eq!(
            move_legacy_password(&legacy, &current).unwrap(),
            MoveOutcome::Moved
        );
        assert_eq!(current.value().as_deref(), Some(OLD));
        assert!(legacy.value().is_none());
        // The order of calls: the old slot is deleted only after the new slot
        // was saved and then read back.
        let saved = position(&log, "current:save").unwrap();
        let read_back = log
            .borrow()
            .iter()
            .rposition(|c| c == "current:load")
            .unwrap();
        let deleted = position(&log, "legacy:delete").unwrap();
        assert!(saved < read_back, "read back after the save");
        assert!(read_back < deleted, "old slot deleted after the read-back");
        assert_eq!(log.borrow().last().unwrap(), "legacy:delete");
    }

    #[test]
    fn secrets_move_already_done_finishes_the_removal() {
        let (legacy, current, log) = pair(Some(OLD), Some(OLD));
        assert_eq!(
            move_legacy_password(&legacy, &current).unwrap(),
            MoveOutcome::AlreadyMoved
        );
        assert!(legacy.value().is_none());
        assert!(position(&log, "current:load").unwrap() < position(&log, "legacy:delete").unwrap());
        assert!(
            position(&log, "current:save").is_none(),
            "nothing rewritten"
        );
    }

    #[test]
    fn secrets_move_both_differ_changes_nothing() {
        let (legacy, current, log) = pair(Some(OLD), Some("newerpassword"));
        assert_eq!(
            move_legacy_password(&legacy, &current).unwrap(),
            MoveOutcome::BothDiffer
        );
        assert_eq!(legacy.value().as_deref(), Some(OLD));
        assert_eq!(current.value().as_deref(), Some("newerpassword"));
        assert!(position(&log, "legacy:delete").is_none());
        assert!(position(&log, "current:save").is_none());
    }

    #[test]
    fn secrets_move_write_failure_keeps_the_old_slot() {
        let (legacy, mut current, log) = pair(Some(OLD), None);
        current.fail_save = true;
        assert_eq!(
            move_legacy_password(&legacy, &current).unwrap(),
            MoveOutcome::NotMoved(NotMovedReason::WriteFailed)
        );
        assert_eq!(legacy.value().as_deref(), Some(OLD));
        assert!(position(&log, "legacy:delete").is_none());
    }

    #[test]
    fn secrets_move_read_back_that_differs_keeps_the_old_slot() {
        let (legacy, mut current, log) = pair(Some(OLD), None);
        current.wrong_read_back = Some("garbage");
        assert_eq!(
            move_legacy_password(&legacy, &current).unwrap(),
            MoveOutcome::NotMoved(NotMovedReason::ReadBackDiffers)
        );
        assert_eq!(legacy.value().as_deref(), Some(OLD));
        assert!(position(&log, "legacy:delete").is_none());
        assert!(current.value().is_none(), "the bad copy is cleaned up");
    }

    #[test]
    fn secrets_move_read_back_that_fails_keeps_the_old_slot() {
        let (legacy, mut current, log) = pair(Some(OLD), None);
        current.fail_load_after_save = true;
        assert_eq!(
            move_legacy_password(&legacy, &current).unwrap(),
            MoveOutcome::NotMoved(NotMovedReason::ReadBackFailed)
        );
        assert_eq!(legacy.value().as_deref(), Some(OLD));
        assert!(position(&log, "legacy:delete").is_none());
    }

    #[test]
    fn secrets_move_failed_removal_of_the_old_slot_loses_nothing() {
        let (mut legacy, current, _) = pair(Some(OLD), None);
        legacy.fail_delete = true;
        assert_eq!(
            move_legacy_password(&legacy, &current).unwrap(),
            MoveOutcome::MovedLegacyKept
        );
        assert_eq!(legacy.value().as_deref(), Some(OLD));
        assert_eq!(current.value().as_deref(), Some(OLD));
        // The next start finishes the job.
        legacy.fail_delete = false;
        assert_eq!(
            move_legacy_password(&legacy, &current).unwrap(),
            MoveOutcome::AlreadyMoved
        );
        assert!(legacy.value().is_none());
    }

    #[test]
    fn secrets_move_locked_keyring_is_an_error_and_changes_nothing() {
        let (_, current, _) = pair(None, None);
        let locked = FakeKeyring::failing(SecretsError::KeyringLocked);
        assert_eq!(
            move_legacy_password(&locked, &current).unwrap_err(),
            SecretsError::KeyringLocked
        );
        let (legacy, mut locked_current, _) = pair(Some(OLD), None);
        locked_current.fail = Some(SecretsError::KeyringLocked);
        assert_eq!(
            move_legacy_password(&legacy, &locked_current).unwrap_err(),
            SecretsError::KeyringLocked
        );
        assert_eq!(legacy.value().as_deref(), Some(OLD));
    }

    #[test]
    fn secrets_replace_after_a_working_login_writes_checks_then_removes() {
        let (legacy, current, log) = pair(Some(OLD), Some("wrong-one"));
        assert_eq!(
            replace_with_legacy_password(&legacy, &current).unwrap(),
            MoveOutcome::Moved
        );
        assert_eq!(current.value().as_deref(), Some(OLD));
        assert!(legacy.value().is_none());
        let read_back = log
            .borrow()
            .iter()
            .rposition(|c| c == "current:load")
            .unwrap();
        assert!(read_back < position(&log, "legacy:delete").unwrap());
    }

    #[test]
    fn secrets_replace_that_fails_keeps_the_old_slot() {
        let (legacy, mut current, log) = pair(Some(OLD), Some("wrong-one"));
        current.fail_save = true;
        assert_eq!(
            replace_with_legacy_password(&legacy, &current).unwrap(),
            MoveOutcome::NotMoved(NotMovedReason::WriteFailed)
        );
        assert_eq!(legacy.value().as_deref(), Some(OLD));
        assert!(position(&log, "legacy:delete").is_none());
    }

    #[test]
    fn secrets_after_a_move_the_own_slot_is_used() {
        let (legacy, current, _) = pair(Some(OLD), None);
        let outcome = move_legacy_password(&legacy, &current).unwrap();
        assert_eq!(
            passwords_after_move(&legacy, &current, outcome).unwrap(),
            (Some(OLD.to_string()), None)
        );
    }

    #[test]
    fn secrets_after_a_failed_move_the_old_slot_still_logs_in() {
        let (legacy, mut current, _) = pair(Some(OLD), None);
        current.fail_save = true;
        let outcome = move_legacy_password(&legacy, &current).unwrap();
        assert_eq!(
            passwords_after_move(&legacy, &current, outcome).unwrap(),
            (Some(OLD.to_string()), None)
        );
    }

    #[test]
    fn secrets_when_both_slots_differ_both_are_offered() {
        let (legacy, current, _) = pair(Some(OLD), Some("newerpassword"));
        let outcome = move_legacy_password(&legacy, &current).unwrap();
        assert_eq!(
            passwords_after_move(&legacy, &current, outcome).unwrap(),
            (Some("newerpassword".to_string()), Some(OLD.to_string()))
        );
    }

    #[test]
    fn secrets_with_nothing_saved_nothing_is_offered() {
        let (legacy, current, _) = pair(None, None);
        let outcome = move_legacy_password(&legacy, &current).unwrap();
        assert_eq!(
            passwords_after_move(&legacy, &current, outcome).unwrap(),
            (None, None)
        );
    }

    #[test]
    fn secrets_move_outcomes_never_contain_the_password() {
        for outcome in [
            MoveOutcome::NothingToMove,
            MoveOutcome::AlreadyMoved,
            MoveOutcome::Moved,
            MoveOutcome::MovedLegacyKept,
            MoveOutcome::NotMoved(NotMovedReason::WriteFailed),
            MoveOutcome::BothDiffer,
        ] {
            assert!(!outcome.name().contains(OLD));
            assert!(!format!("{outcome:?}").contains(OLD));
        }
    }
}
