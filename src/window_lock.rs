//! One full window at a time.
//!
//! Plain `tgm` takes an operating system lock on `window.lock` in the data
//! folder, before it asks for anything. A second plain `tgm` finds it taken and
//! stops. The system frees the lock when the program ends, also after a crash,
//! so no lock is ever stale. The file is never read or written: Windows locks
//! the whole file against other readers.
//!
//! Separate from `writer.lock` on purpose: the first download and the hidden
//! copy take that one next to a window.

use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::path::Path;

/// The name of the lock file inside the data folder.
pub const WINDOW_LOCK_FILE: &str = "window.lock";

/// What a second window says.
pub const BUSY_MESSAGE: &str = "tgm is already running in another window.";

/// Why the lock was not taken.
#[derive(Debug)]
pub enum WindowLockError {
    /// Another window holds it.
    Busy,
    Io(io::ErrorKind),
}

/// Held while the window runs. Dropping it frees the lock.
#[derive(Debug)]
pub struct WindowLock {
    _file: File,
}

impl WindowLock {
    /// Takes the lock, or says it is busy. Never waits.
    pub fn acquire(dir: &Path) -> Result<Self, WindowLockError> {
        // Only the folder is made on the way, and only when it is missing,
        // which means no window can be running.
        std::fs::create_dir_all(dir).map_err(|e| WindowLockError::Io(e.kind()))?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = options
            .open(dir.join(WINDOW_LOCK_FILE))
            .map_err(|e| WindowLockError::Io(e.kind()))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(WindowLockError::Busy),
            Err(TryLockError::Error(e)) => Err(WindowLockError::Io(e.kind())),
        }
    }
}
