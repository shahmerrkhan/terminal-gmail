//! The key that unlocks the mail database.
//!
//! Normally a random key lives in the system keyring. Without a keyring, a
//! passphrase typed by the user is used instead. Nothing here logs a key or a
//! passphrase, and a failure never creates a second key: a lost or unreadable
//! key is reported, never replaced.

use std::fmt;

const SERVICE: &str = "terminal-gmail";
const DB_KEY_USER: &str = "database-key";
const APP_PASSWORD_USER: &str = "app-password";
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
        })
    }
}

impl std::error::Error for SecretsError {}

/// One secret slot in a keyring.
pub trait KeyStore {
    /// `Ok(None)` means the slot is empty.
    fn load(&self) -> Result<Option<String>, SecretsError>;
    fn save(&self, value: &str) -> Result<(), SecretsError>;
}

/// The database key, ready to hand to SQLCipher. Never printed.
pub struct DbKey(String);

impl DbKey {
    /// The SQL text for `PRAGMA key = ...`.
    pub(crate) fn pragma_literal(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for DbKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("DbKey(..)")
    }
}

/// The Gmail app password. It has no `Display`, and `Debug` hides it, so it
/// cannot end up in a log or an error message by accident.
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

fn raw_key(hex: &str) -> DbKey {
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
    user: &'static str,
}

impl SystemKeyring {
    pub fn database_key() -> Self {
        Self { user: DB_KEY_USER }
    }

    /// The slot for the Gmail app password, next to the database key. Used only
    /// in keyring mode; without a keyring it lives in the encrypted database.
    pub fn app_password() -> Self {
        Self {
            user: APP_PASSWORD_USER,
        }
    }

    fn entry(&self) -> Result<keyring::Entry, SecretsError> {
        keyring::Entry::new(SERVICE, self.user).map_err(map_error)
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

    /// A keyring in memory. `fail` makes every call fail like a real problem.
    struct FakeKeyring {
        slot: RefCell<Option<String>>,
        fail: Option<SecretsError>,
    }

    impl FakeKeyring {
        fn new(slot: Option<&str>) -> Self {
            Self {
                slot: RefCell::new(slot.map(String::from)),
                fail: None,
            }
        }
        fn failing(error: SecretsError) -> Self {
            Self {
                slot: RefCell::new(None),
                fail: Some(error),
            }
        }
        fn error(&self) -> Option<SecretsError> {
            match self.fail {
                Some(SecretsError::KeyringLocked) => Some(SecretsError::KeyringLocked),
                Some(_) => Some(SecretsError::KeyringUnavailable),
                None => None,
            }
        }
    }

    impl KeyStore for FakeKeyring {
        fn load(&self) -> Result<Option<String>, SecretsError> {
            self.error()
                .map_or_else(|| Ok(self.slot.borrow().clone()), Err)
        }
        fn save(&self, value: &str) -> Result<(), SecretsError> {
            self.error().map_or_else(
                || {
                    *self.slot.borrow_mut() = Some(value.to_string());
                    Ok(())
                },
                Err,
            )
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
        assert_eq!(keyring.slot.borrow().as_deref(), Some("not a key"));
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
        assert!(locked.slot.borrow().is_none());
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
}
