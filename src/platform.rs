//! The few places where Linux, macOS and Windows differ. Each function has
//! one code path per system, so the rest of the program does not need `cfg`.
//!
//! * Linux: the runtime folder `/run/user/{uid}`, `/proc` for memory and for
//!   a stopped holder, and owner and mode checks on private folders.
//! * macOS: the same owner and mode checks and the same signals. There is no
//!   `/run/user` and no `/proc`, so copies go in the data folder, the peak
//!   memory comes from `getrusage`, and a holder is never reported stopped.
//! * Detaching a copy of the program (step 17): a new session on Linux and
//!   macOS, no console on Windows.
//! * Windows: no owner or mode checks (it has neither). The per-user local
//!   app data folder is private enough; this is weaker than on the other two.
//!
//! Nothing here logs a name, a path or mail text.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

/// Where the system keeps this user's runtime files, if it has such a place
/// and `XDG_RUNTIME_DIR` does not say. Only Linux has one.
pub fn default_runtime_dir() -> Option<PathBuf> {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: only reads a number from the kernel.
        let user = unsafe { libc::geteuid() };
        Some(PathBuf::from(format!("/run/user/{user}")))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Asks the system not to write this program's memory to a core file (and,
/// on Linux, not to let other programs of this user read it). Only Linux.
pub fn no_core_dump() {
    #[cfg(target_os = "linux")]
    {
        let zero: libc::c_ulong = 0;
        // SAFETY: sets one flag of this process; no pointers are passed.
        let done = unsafe { libc::prctl(libc::PR_SET_DUMPABLE, zero, zero, zero, zero) };
        if done != 0 {
            log::warn!("platform: could not turn core dumps off");
        }
    }
}

/// Is this a folder (not a link) of this user's?
pub fn is_our_folder(path: &Path) -> bool {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        // SAFETY: only reads a number from the kernel.
        meta.is_dir() && meta.uid() == unsafe { libc::geteuid() }
    }
    #[cfg(not(unix))]
    {
        // No owner to compare on Windows; a link is still refused.
        meta.is_dir() && !meta.file_type().is_symlink()
    }
}

/// Makes `path` a folder only this user can use, or fails. A link, another
/// user's folder, or a disk that does not keep file modes is refused (Unix).
/// On Windows the folder is only made: there are no modes to check.
pub fn private_folder(path: &Path) -> io::Result<()> {
    match make_private_dir(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let refused = || io::Error::other("the folder for copies cannot be made private");
    if !is_our_folder(path) {
        return Err(refused());
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        if fs::symlink_metadata(path)?.permissions().mode() & 0o077 != 0 {
            return Err(refused());
        }
    }
    Ok(())
}

/// Creates one folder, readable only by this user where the system allows it.
pub fn make_private_dir(path: &Path) -> io::Result<()> {
    #[cfg_attr(not(unix), allow(unused_mut))]
    let mut builder = DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(path)
}

/// Opens a lock file, private to this user where the system allows it.
pub fn open_lock_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true).write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

/// Opens a new file for a copy of an attachment: read-only for this user
/// where the system allows it (the file is made read-only after writing on
/// Windows). Fails if the file exists.
pub fn create_read_only_file(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o400);
    }
    options.open(path)
}

/// Makes a written copy read-only on systems where the mode could not be
/// given at creation.
pub fn finish_read_only(path: &Path) {
    #[cfg(not(unix))]
    {
        if let Ok(meta) = fs::metadata(path) {
            let mut permissions = meta.permissions();
            permissions.set_readonly(true);
            let _ = fs::set_permissions(path, permissions);
        }
    }
    #[cfg(unix)]
    {
        let _ = path;
    }
}

/// Removes a folder of copies. On Windows, read-only files are made writable
/// first, because Windows refuses to delete them otherwise.
pub fn remove_copies(dir: &Path) -> io::Result<()> {
    #[cfg(not(unix))]
    clear_read_only(dir);
    fs::remove_dir_all(dir)
}

#[cfg(not(unix))]
fn clear_read_only(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        if kind.is_symlink() {
            continue;
        }
        if kind.is_dir() {
            clear_read_only(&entry.path());
        } else if let Ok(meta) = entry.metadata() {
            let mut permissions = meta.permissions();
            if permissions.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                permissions.set_readonly(false);
                let _ = fs::set_permissions(entry.path(), permissions);
            }
        }
    }
}

/// Do these two handles name the same file? Used to see that a lock file was
/// not swapped between opening and locking. Always `true` where the system
/// gives no file number cheaply (Windows keeps an open file from being
/// replaced anyway).
pub fn same_file(path: &Path, file: &File) -> Option<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(fs::metadata(path).ok()?.ino() == file.metadata().ok()?.ino())
    }
    #[cfg(not(unix))]
    {
        let _ = (path, file);
        Some(true)
    }
}

/// What can be told about another process that holds the writer lock.
/// `None`: it is gone, or it cannot be told. Only Linux can read it.
pub fn holder_is_stopped(pid: u32) -> Option<bool> {
    #[cfg(target_os = "linux")]
    {
        let stat = fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        Some(stat_is_stopped(&stat))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = pid;
        Some(false)
    }
}

/// Is the process stopped (state `T`) by this line of `/proc/PID/stat`?
/// Unknown counts as no.
pub fn stat_is_stopped(stat: &str) -> bool {
    // "pid (name) state ..."; the name may hold anything, so look after the
    // last bracket.
    stat.rsplit_once(") ")
        .is_some_and(|(_, rest)| rest.starts_with(['T', 't']))
}

/// The most memory this process has used, in MB. `None` where it cannot be
/// read (Windows).
pub fn peak_memory_mb() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let text = fs::read_to_string("/proc/self/status").ok()?;
        let kb = text
            .lines()
            .find(|l| l.starts_with("VmHWM:"))
            .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())?;
        Some(kb / 1024)
    }
    #[cfg(target_os = "macos")]
    {
        // SAFETY: fills one struct that `getrusage` owns the layout of.
        let mut usage = unsafe { std::mem::zeroed::<libc::rusage>() };
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage) } != 0 {
            return None;
        }
        // macOS counts bytes here (Linux counts kilobytes).
        Some(u64::try_from(usage.ru_maxrss).ok()? / (1024 * 1024))
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        None
    }
}

/// Windows process creation flags. `std` has no names for them, and no new
/// crate is added for three numbers.
#[cfg(windows)]
mod creation {
    /// No console at all for the new program.
    pub const DETACHED_PROCESS: u32 = 0x0000_0008;
    /// Ctrl-C and Ctrl-Break in the old console do not reach it.
    pub const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
    /// No console window appears.
    pub const CREATE_NO_WINDOW: u32 = 0x0800_0000;
}

/// Starts `command` so that it outlives this program and the terminal it was
/// started from (step 17). The caller sets stdin, stdout and stderr.
///
/// * Linux and macOS: a new session (`setsid`), so closing the terminal sends
///   it no hang-up, and SIGHUP is ignored as well. Ignored signals survive the
///   exec of the new program.
/// * Windows: no console and its own process group. A launcher that put this
///   program in a job object (some terminals, ssh) can still end it, because
///   breaking away from a job is not guaranteed.
pub fn spawn_detached(command: &mut std::process::Command) -> io::Result<std::process::Child> {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: between fork and exec only `setsid` and `signal` run. Both
        // are safe to call there and neither allocates.
        unsafe {
            command.pre_exec(|| {
                if libc::setsid() == -1 {
                    return Err(io::Error::last_os_error());
                }
                libc::signal(libc::SIGHUP, libc::SIG_IGN);
                Ok(())
            });
        }
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(
            creation::DETACHED_PROCESS
                | creation::CREATE_NEW_PROCESS_GROUP
                | creation::CREATE_NO_WINDOW,
        );
    }
    command.spawn()
}

/// Free bytes on the disk that holds `path`, or `None` if this system cannot
/// say (Windows: not checked; the caller then goes on and relies on the
/// write error).
pub fn free_space(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        let c_path = std::ffi::CString::new(path.as_os_str().as_bytes()).ok()?;
        // SAFETY: `c_path` is a valid C string and `stats` is a plain struct
        // the call fills in.
        let mut stats: libc::statvfs = unsafe { std::mem::zeroed() };
        let rc = unsafe { libc::statvfs(c_path.as_ptr(), &mut stats as *mut libc::statvfs) };
        if rc != 0 {
            return None;
        }
        // The field types differ between Linux and macOS.
        #[allow(clippy::unnecessary_cast)]
        Some((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}
