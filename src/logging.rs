//! Writes the log file.
//!
//! Never log mail content: no subjects, names, addresses or message text, and
//! never the app password. Only errors, counts and internal ID numbers.

use std::fs::{self, File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{SystemTime, UNIX_EPOCH};

use log::{LevelFilter, Log, Metadata, Record};

const FILE_NAME: &str = "terminal-gmail.log";
const MAX_BYTES: u64 = 1024 * 1024;

struct FileLogger {
    file: Mutex<File>,
}

impl Log for FileLogger {
    fn enabled(&self, metadata: &Metadata) -> bool {
        is_own_target(metadata.target())
    }

    fn log(&self, record: &Record) {
        if !self.enabled(record.metadata()) {
            return;
        }
        let seconds = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        if let Ok(mut file) = self.file.lock() {
            // Nothing useful can be done if writing the log fails.
            let _ = writeln!(file, "{seconds} {} {}", record.level(), record.args());
        }
    }

    fn flush(&self) {
        if let Ok(mut file) = self.file.lock() {
            let _ = file.flush();
        }
    }
}

/// Libraries are never logged: their messages can contain mail or the login
/// command, which includes the password.
fn is_own_target(target: &str) -> bool {
    target == "terminal_gmail" || target.starts_with("terminal_gmail::")
}

pub fn default_dir() -> Option<PathBuf> {
    directories::ProjectDirs::from("", "", "terminal-gmail")
        .map(|dirs| dirs.data_local_dir().to_path_buf())
}

pub fn init(dir: &Path) -> io::Result<()> {
    init_with_level(dir, LevelFilter::Info)
}

/// Like `init`, with a chosen level. Tests use `Trace`, the highest, to prove
/// that nothing secret reaches the file even when everything is switched on.
pub fn init_with_level(dir: &Path, level: LevelFilter) -> io::Result<()> {
    let logger = FileLogger {
        file: Mutex::new(open_log_file(dir)?),
    };
    log::set_boxed_logger(Box::new(logger)).map_err(io::Error::other)?;
    log::set_max_level(level);
    Ok(())
}

pub fn log_path(dir: &Path) -> PathBuf {
    dir.join(FILE_NAME)
}

/// Opens the log for appending, readable only by the current user on Unix.
/// A log over `MAX_BYTES` is kept as one `.old` file and started again.
fn open_log_file(dir: &Path) -> io::Result<File> {
    fs::create_dir_all(dir)?;
    let path = dir.join(FILE_NAME);
    if fs::metadata(&path).is_ok_and(|m| m.len() > MAX_BYTES) {
        fs::rename(&path, path.with_extension("log.old"))?;
    }

    let mut options = OpenOptions::new();
    options.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700))?;
        options.mode(0o600);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tg-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn library_messages_are_not_logged() {
        assert!(is_own_target("terminal_gmail"));
        assert!(is_own_target("terminal_gmail::sync"));
        assert!(!is_own_target("async_imap::client"));
        assert!(!is_own_target("terminal_gmail_other"));
    }

    #[cfg(unix)]
    #[test]
    fn log_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("private");
        open_log_file(&dir).unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&dir), 0o700);
        assert_eq!(mode(&dir.join(FILE_NAME)), 0o600);
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn big_log_is_rotated() {
        let dir = temp_dir("rotate");
        // Not through `open_log_file`: its handle only appends, and Windows
        // does not let such a handle change the length.
        fs::create_dir_all(&dir).unwrap();
        let big = fs::File::create(dir.join(FILE_NAME)).unwrap();
        big.set_len(MAX_BYTES + 1).unwrap();
        drop(big);
        let file = open_log_file(&dir).unwrap();
        assert_eq!(file.metadata().unwrap().len(), 0);
        assert!(dir.join("terminal-gmail.log.old").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
