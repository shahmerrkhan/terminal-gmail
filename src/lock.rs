//! One writer at a time (step 7b-1).
//!
//! The download and the Takeout import both write mail into the database. A
//! lock file next to the database, held with an operating system file lock,
//! lets only one of them run. The system releases the lock by itself when the
//! program ends, also after a crash or Ctrl-C, so a dead program never blocks
//! the next one. The saved `sync_progress.complete` flag is not used for this:
//! Ctrl-C leaves it at 0.
//!
//! A program that is only suspended (not ended) still holds its lock, so the
//! holder writes its process number and kind into a second file, and the next
//! one can say who it is and how to end it. A second file because Windows
//! locks the whole lock file against reading by anyone else.

use std::fs::{File, OpenOptions, TryLockError};
use std::io::{self, Read, Write};
use std::path::Path;

/// The name of the lock file inside the data folder.
pub const LOCK_FILE: &str = "writer.lock";

/// The note next to the lock file: the holder's process number and kind. Never
/// locked, so every system lets the next run read it. Only read while the lock
/// is busy, so one left by a crash is overwritten by the next holder.
const NOTE_FILE: &str = "writer.lock.who";

/// Who takes the lock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Who {
    /// The app itself: the screen or the first download.
    Sync,
    /// `tgm watch`.
    Watch,
    Import,
    /// `tgm background run`: the hidden copy that downloads with no window.
    Background,
    /// The hidden copy in watch mode, started by closing the window.
    Watcher,
}

impl Who {
    fn word(self) -> &'static str {
        match self {
            Self::Sync => "app",
            Self::Watch => "watch",
            Self::Import => "import",
            Self::Background => "background",
            Self::Watcher => "watcher",
        }
    }

    /// How the holder is named in a message.
    pub fn name(self) -> &'static str {
        match self {
            Self::Sync => "Another tgm window",
            Self::Watch => "`tgm watch`",
            Self::Import => "A Takeout import",
            Self::Background => "The background download",
            Self::Watcher => "tgm's check for new mail",
        }
    }

    /// Is it a hidden copy, which `tgm background stop` ends?
    pub fn is_hidden_copy(self) -> bool {
        matches!(self, Self::Background | Self::Watcher)
    }
}

/// The program that has the lock, as far as it can be told.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Holder {
    pub pid: u32,
    pub who: Who,
    /// Stopped by job control: it will not finish by itself.
    pub suspended: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LockError {
    /// Another run holds the lock. `asker` is the one that was refused.
    Busy { asker: Who, holder: Option<Holder> },
    /// The lock file could not be made or locked.
    Io(io::ErrorKind),
}

impl std::fmt::Display for LockError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let (asker, holder) = match self {
            Self::Busy { asker, holder } => (*asker, *holder),
            Self::Io(kind) => return write!(f, "Could not take the lock file: {kind}."),
        };
        match holder {
            Some(h) if h.suspended => write!(
                f,
                "{} (process {}) is suspended and still holds the mailbox. End it with: \
                 kill {pid}; kill -CONT {pid}",
                h.who.name(),
                h.pid,
                pid = h.pid
            ),
            Some(h) if h.who == Who::Background => write!(
                f,
                "{} (process {}) is using the mailbox. Your changes are saved and go out after \
                 it ends. To end it now, run: tgm background stop",
                h.who.name(),
                h.pid
            ),
            Some(h) if h.who == Who::Watcher => write!(
                f,
                "{} (process {}) is using the mailbox. To stop it, run: tgm background stop",
                h.who.name(),
                h.pid
            ),
            _ => {
                match holder {
                    Some(h) => write!(f, "{} (process {})", h.who.name(), h.pid)?,
                    None => f.write_str("Another tgm run")?,
                }
                f.write_str(" is using the mailbox. ")?;
                f.write_str(if asker == Who::Import {
                    "Stop it or wait for it to finish, then run the import again."
                } else {
                    "Wait for it to finish or close it."
                })
            }
        }
    }
}

impl std::error::Error for LockError {}

/// Reads what the holder wrote. `None` if it wrote nothing usable or that
/// process is gone.
fn read_holder(dir: &Path) -> Option<Holder> {
    let mut text = String::new();
    File::open(dir.join(NOTE_FILE))
        .ok()?
        .take(64)
        .read_to_string(&mut text)
        .ok()?;
    let (pid, word) = text.trim().split_once(' ')?;
    let pid: u32 = pid.parse().ok().filter(|p| *p > 1)?;
    let who = [
        Who::Sync,
        Who::Watch,
        Who::Import,
        Who::Background,
        Who::Watcher,
    ]
    .into_iter()
    .find(|w| w.word() == word)?;
    // `None`: that process is gone (only Linux can tell).
    let suspended = crate::platform::holder_is_stopped(pid)?;
    Some(Holder {
        pid,
        who,
        suspended,
    })
}

fn write_note(dir: &Path, note: &str) -> io::Result<()> {
    let mut options = OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
        .open(dir.join(NOTE_FILE))?
        .write_all(note.as_bytes())
}

/// What a look at the lock found.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Probe {
    Free,
    /// Someone holds it. `None`: the note does not say who.
    Busy(Option<Holder>),
}

/// Looks at the lock without keeping it and without writing the note, so a
/// look never changes who is named as the holder. For a moment the lock is
/// held by this look itself, so a second look at the same time can read
/// `Busy`; callers that need the truth take the lock with `acquire`.
pub fn probe(dir: &Path) -> Result<Probe, LockError> {
    let file = match OpenOptions::new()
        .read(true)
        .write(true)
        .create(false)
        .open(dir.join(LOCK_FILE))
    {
        Ok(file) => file,
        // No lock file yet: nobody has ever held it.
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Probe::Free),
        Err(e) => return Err(LockError::Io(e.kind())),
    };
    match file.try_lock() {
        Ok(()) => Ok(Probe::Free),
        Err(TryLockError::WouldBlock) => Ok(Probe::Busy(read_holder(dir))),
        Err(TryLockError::Error(e)) => Err(LockError::Io(e.kind())),
    }
}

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
            Ok(()) => {
                // Only to name the holder; the lock works without it.
                let note = format!("{} {}\n", std::process::id(), who.word());
                if write_note(dir, &note).is_err() {
                    log::warn!("lock: could not note the holder");
                }
                Ok(Self { _file: file })
            }
            Err(TryLockError::WouldBlock) => Err(LockError::Busy {
                asker: who,
                holder: read_holder(dir),
            }),
            Err(TryLockError::Error(e)) => Err(LockError::Io(e.kind())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn busy(asker: Who, who: Who, suspended: bool) -> String {
        LockError::Busy {
            asker,
            holder: Some(Holder {
                pid: 4321,
                who,
                suspended,
            }),
        }
        .to_string()
    }

    #[test]
    fn lock_the_watcher_says_how_to_stop_it() {
        for asker in [Who::Import, Who::Watch, Who::Sync] {
            let text = busy(asker, Who::Watcher, false);
            assert!(
                text.ends_with("To stop it, run: tgm background stop"),
                "{text}"
            );
        }
    }

    #[test]
    fn lock_message_names_the_holder_not_the_asker() {
        let text = busy(Who::Sync, Who::Watch, false);
        assert!(text.starts_with("`tgm watch` (process 4321)"), "{text}");
        assert!(!text.contains("Takeout"), "{text}");
        let text = busy(Who::Watch, Who::Import, false);
        assert!(
            text.starts_with("A Takeout import (process 4321)"),
            "{text}"
        );
        let text = busy(Who::Watch, Who::Sync, true);
        assert!(text.contains("suspended"), "{text}");
        assert!(text.contains("kill 4321; kill -CONT 4321"), "{text}");
    }

    #[test]
    fn lock_busy_reads_who_holds_it() {
        let dir = std::env::temp_dir().join(format!("tg-lock-{}", std::process::id()));
        let held = WriterLock::acquire(&dir, Who::Import).unwrap();
        let refused = WriterLock::acquire(&dir, Who::Sync).unwrap_err();
        assert_eq!(
            refused,
            LockError::Busy {
                asker: Who::Sync,
                holder: Some(Holder {
                    pid: std::process::id(),
                    who: Who::Import,
                    suspended: false
                })
            }
        );
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_message_for_the_background_download_says_how_to_stop_it() {
        for asker in [Who::Sync, Who::Watch, Who::Import] {
            let text = busy(asker, Who::Background, false);
            assert!(
                text.starts_with("The background download (process 4321)"),
                "{text}"
            );
            assert!(text.contains("tgm background stop"), "{text}");
            assert!(
                text.contains("changes are saved and go out after"),
                "{text}"
            );
        }
    }

    #[test]
    fn lock_background_holder_is_read_back_from_the_note() {
        let dir = std::env::temp_dir().join(format!("tg-lock-bg-{}", std::process::id()));
        let held = WriterLock::acquire(&dir, Who::Background).unwrap();
        let refused = WriterLock::acquire(&dir, Who::Sync).unwrap_err();
        let LockError::Busy { holder, .. } = refused else {
            panic!("{refused:?}");
        };
        assert_eq!(holder.unwrap().who, Who::Background);
        assert_eq!(probe(&dir).unwrap(), Probe::Busy(holder));
        drop(held);
        assert_eq!(probe(&dir).unwrap(), Probe::Free);
        // A look never makes the lock file or changes the note.
        let empty = std::env::temp_dir().join(format!("tg-lock-none-{}", std::process::id()));
        assert_eq!(probe(&empty).unwrap(), Probe::Free);
        assert!(!empty.join(LOCK_FILE).exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn lock_note_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("tg-note-{}", std::process::id()));
        let held = WriterLock::acquire(&dir, Who::Watch).unwrap();
        let mode = std::fs::metadata(dir.join(NOTE_FILE))
            .unwrap()
            .permissions()
            .mode();
        assert_eq!(mode & 0o777, 0o600);
        drop(held);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_process_state_is_read_after_the_name() {
        assert!(crate::platform::stat_is_stopped("12 (a) b) T 1 12"));
        assert!(!crate::platform::stat_is_stopped("12 (T) T) S 1 12"));
        assert!(!crate::platform::stat_is_stopped(""));
    }
}
