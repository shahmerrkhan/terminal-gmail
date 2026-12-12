//! One writer at a time (step 7b-1).
//!
//! The download and the Takeout import both write mail into the database. A
//! lock file next to the database, held with an operating system file lock,
//! lets only one of them run. The system releases the lock by itself when the
//! program ends, also after a crash or Ctrl-C, so a dead program never blocks
//! the next one. The saved `sync_progress.complete` flag is not used for this:
//! Ctrl-C leaves it at 0.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;

/// The name of the lock file inside the data folder.
pub const LOCK_FILE: &str = "writer.lock";

/// Who is asking for the lock. Only used to say the right thing when it is
/// taken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    Sync,
    Import,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockError {
    /// Another run holds the lock.
    Busy(Who),
    /// The lock file could not be made or locked.
    Io(io::ErrorKind),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Busy(Who::Import) => write!(
                f,
                "A download is running (this or another window). Stop it or wait for it to \
                 finish, then run the import again."
            ),
            Self::Busy(Who::Sync) => write!(
                f,
                "A Takeout import is running. Wait for it to finish, then start again."
            ),
            Self::Io(kind) => write!(f, "Could not take the lock file: {kind}."),
        }
    }
}

impl std::error::Error for LockError {}

/// Held while this program writes mail. Dropping it frees the lock.
#[derive(Debug)]
pub struct WriterLock {
    _file: File,
}

impl WriterLock {
    /// Takes the lock, or says it is busy. Never waits.
    pub fn acquire(dir: &Path, who: Who) -> Result<Self, LockError> {
        std::fs::create_dir_all(dir).map_err(|e| LockError::Io(e.kind()))?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(dir.join(LOCK_FILE))
            .map_err(|e| LockError::Io(e.kind()))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(LockError::Busy(who)),
            Err(TryLockError::Error(e)) => Err(LockError::Io(e.kind())),
        }
    }
}
