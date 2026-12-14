//! Attachments on this computer: how a name is shown, which types may be
//! handed to the system viewer, and the plain copies that viewer reads.
//!
//! Everything about an attachment is the sender's word and is not trusted:
//!
//! * The name is only ever drawn. A copy is called `attachment.EXT`, where
//!   `EXT` is one of the endings written out in [`safe_ending`].
//! * Only those endings are opened, and only if the first bytes agree.
//! * Copies live in a private folder, one sub-folder for each running app,
//!   which holds a lock on it. The folder is removed when the app ends
//!   ([`TempCopies`] is dropped) and, if it could not be (killed, power cut),
//!   at the next start ([`clean_leftovers`]).
//!
//! Nothing here logs a name, a path or the bytes: only counts and errors.

use std::collections::HashMap;
use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use crate::ui::text::{cut, display_clean, width};

/// The folder for copies inside `$XDG_RUNTIME_DIR`.
const RUNTIME_FOLDER: &str = "terminal-gmail";
/// The folder for copies inside the data folder, when there is no runtime one.
const DATA_FOLDER: &str = "open-tmp";

/// The name as it is shown: safe for the screen, never empty, and cut in the
/// middle to `cols` columns so that its ending can still be seen.
pub fn shown_name(name: &str, cols: usize) -> String {
    let clean = display_clean(name);
    let clean = match clean.trim() {
        "" => "(no name)",
        n => n,
    };
    if width(clean) <= cols {
        return clean.to_string();
    }
    let mut end = String::new();
    for c in clean.chars().rev() {
        if width(&end) >= (cols / 3).clamp(4, 14) {
            break;
        }
        end.insert(0, c);
    }
    format!("{}{end}", cut(clean, cols.saturating_sub(width(&end))))
}

/// The ending a copy gets if this attachment may be opened straight away,
/// or `None` if it is risky. The name's last ending decides; the type is only
/// asked when there is no name at all.
pub fn safe_ending(name: &str, mime: &str) -> Option<&'static str> {
    const SAFE: &[&str] = &[
        "pdf", "png", "jpg", "jpeg", "gif", "webp", "bmp", "tif", "tiff", "heic", "mp3", "m4a",
        "wav", "ogg", "oga", "flac", "opus", "mp4", "m4v", "mov", "webm", "mkv", "avi", "txt",
        "csv", "docx", "xlsx", "pptx", "odt", "ods", "odp",
    ];
    if name.is_empty() {
        let ending = match mime {
            "application/pdf" => "pdf",
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/gif" => "gif",
            "image/webp" => "webp",
            "image/bmp" => "bmp",
            "image/tiff" => "tiff",
            "image/heic" => "heic",
            "audio/mpeg" => "mp3",
            "video/mp4" => "mp4",
            "text/plain" => "txt",
            "text/csv" => "csv",
            _ => return None,
        };
        return Some(ending);
    }
    // Characters that reorder text make a name read as something else.
    if name
        .chars()
        .any(|c| matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'))
    {
        return None;
    }
    let (_, ending) = name.rsplit_once('.')?;
    SAFE.iter()
        .find(|safe| safe.eq_ignore_ascii_case(ending))
        .copied()
}

/// Do the bytes look like what the ending says? Programs, scripts, desktop
/// launchers and Office files with macros never pass.
pub fn content_matches(ending: &str, data: &[u8]) -> bool {
    if looks_like_a_program(data) {
        return false;
    }
    let starts = |magic: &[u8]| data.starts_with(magic);
    let at = |from: usize, magic: &[u8]| data.get(from..from + magic.len()) == Some(magic);
    match ending {
        "pdf" => data[..data.len().min(1024)]
            .windows(5)
            .any(|w| w == b"%PDF-"),
        "png" => starts(b"\x89PNG\r\n\x1a\n"),
        "jpg" | "jpeg" => starts(b"\xff\xd8\xff"),
        "gif" => starts(b"GIF87a") || starts(b"GIF89a"),
        "webp" => starts(b"RIFF") && at(8, b"WEBP"),
        "bmp" => starts(b"BM"),
        "tif" | "tiff" => starts(b"II*\0") || starts(b"MM\0*"),
        "heic" => at(4, b"ftyp"),
        "mp4" | "m4a" | "m4v" | "mov" => [b"ftyp", b"moov", b"mdat", b"wide", b"free"]
            .iter()
            .any(|kind| at(4, *kind)),
        "mp3" => starts(b"ID3") || (data.len() > 2 && data[0] == 0xff && data[1] & 0xe0 == 0xe0),
        "wav" => starts(b"RIFF") && at(8, b"WAVE"),
        "avi" => starts(b"RIFF") && at(8, b"AVI "),
        "ogg" | "oga" | "opus" => starts(b"OggS"),
        "flac" => starts(b"fLaC"),
        "webm" | "mkv" => starts(b"\x1a\x45\xdf\xa3"),
        // UTF-16 starts with a byte order mark; other text has no zero bytes.
        "txt" | "csv" => {
            starts(b"\xff\xfe") || starts(b"\xfe\xff") || !data[..data.len().min(8192)].contains(&0)
        }
        "docx" | "xlsx" | "pptx" => office_without_macros(data, "[Content_Types].xml"),
        "odt" | "ods" | "odp" => office_without_macros(data, "mimetype"),
        _ => false,
    }
}

fn looks_like_a_program(data: &[u8]) -> bool {
    const MAGIC: &[&[u8]] = &[
        b"\x7fELF",
        b"MZ",
        b"#!",
        b"\xfe\xed\xfa\xce",
        b"\xfe\xed\xfa\xcf",
        b"\xce\xfa\xed\xfe",
        b"\xcf\xfa\xed\xfe",
        b"\xca\xfe\xba\xbe",
    ];
    let data = data.strip_prefix(b"\xef\xbb\xbf").unwrap_or(data);
    if MAGIC.iter().any(|m| data.starts_with(m)) {
        return true;
    }
    // A desktop launcher may start with comments and blank lines.
    let head = String::from_utf8_lossy(&data[..data.len().min(4096)]);
    head.lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))
        .is_some_and(|l| l.starts_with("[Desktop Entry]"))
}

/// The names of the files inside a zip, from its central directory. `None`
/// if it cannot be read for certain.
fn zip_names(data: &[u8]) -> Option<Vec<String>> {
    let number = |at: usize, len: usize| -> Option<usize> {
        let bytes = data.get(at..at.checked_add(len)?)?;
        Some(
            bytes
                .iter()
                .rev()
                .fold(0usize, |n, b| (n << 8) | usize::from(*b)),
        )
    };
    // The end record is at most 22 bytes plus a 64 KiB comment from the end.
    let last = data.len().checked_sub(22)?;
    let end = (last.saturating_sub(0xffff)..=last)
        .rev()
        .find(|&at| data[at..].starts_with(b"PK\x05\x06"))?;
    let count = number(end + 10, 2)?;
    let mut at = number(end + 16, 4)?;
    if count == 0xffff {
        return None;
    }
    let mut names = Vec::with_capacity(count.min(4096));
    for _ in 0..count {
        if data.get(at..at.checked_add(4)?)? != b"PK\x01\x02" {
            return None;
        }
        let name = number(at + 28, 2)?;
        let extra = number(at + 30, 2)?;
        let comment = number(at + 32, 2)?;
        let bytes = data.get(at + 46..at + 46 + name)?;
        names.push(String::from_utf8_lossy(bytes).into_owned());
        at += 46 + name + extra + comment;
    }
    Some(names)
}

fn office_without_macros(data: &[u8], required: &str) -> bool {
    if !data.starts_with(b"PK\x03\x04") {
        return false;
    }
    let Some(names) = zip_names(data) else {
        return false;
    };
    names.iter().any(|n| n == required)
        && !names.iter().any(|n| {
            let n = n.to_ascii_lowercase();
            n.ends_with("vbaproject.bin") || n.starts_with("basic/") || n.starts_with("scripts/")
        })
}

fn runtime_dir() -> Option<PathBuf> {
    std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
}

/// Where this run puts its copies.
pub fn copy_place(data_dir: &Path, runtime: Option<&Path>) -> PathBuf {
    match runtime {
        Some(dir) => dir.join(RUNTIME_FOLDER),
        None => data_dir.join(DATA_FOLDER),
    }
}

/// Every place an earlier run may have left copies in.
pub fn leftover_places(data_dir: &Path, runtime: Option<&Path>) -> Vec<PathBuf> {
    // SAFETY: only reads a number from the kernel.
    let user = unsafe { libc::geteuid() };
    let runtime = runtime.map_or_else(
        || PathBuf::from(format!("/run/user/{user}")),
        Path::to_path_buf,
    );
    vec![runtime.join(RUNTIME_FOLDER), data_dir.join(DATA_FOLDER)]
}

/// The two, as this process sees its environment.
pub fn places(data_dir: &Path) -> (PathBuf, Vec<PathBuf>) {
    let runtime = runtime_dir();
    (
        copy_place(data_dir, runtime.as_deref()),
        leftover_places(data_dir, runtime.as_deref()),
    )
}

/// Is this a folder (not a link) of ours?
fn is_our_folder(path: &Path) -> bool {
    // SAFETY: only reads a number from the kernel.
    let user = unsafe { libc::geteuid() };
    fs::symlink_metadata(path).is_ok_and(|m| m.is_dir() && m.uid() == user)
}

/// Makes `path` a folder only this user can use, or fails. A link, another
/// user's folder, or a disk that does not keep file modes is refused.
fn private_folder(path: &Path) -> io::Result<()> {
    match DirBuilder::new().mode(0o700).create(path) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(error),
    }
    let refused = || io::Error::other("the folder for copies cannot be made private");
    if !is_our_folder(path) {
        return Err(refused());
    }
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    if fs::symlink_metadata(path)?.permissions().mode() & 0o077 != 0 {
        return Err(refused());
    }
    Ok(())
}

fn lock_path(run: &Path) -> PathBuf {
    let mut name = run.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// Opens and locks a lock file. `None`: a running app holds it.
fn lock_file(path: &Path) -> Option<File> {
    let file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(path)
        .ok()?;
    file.try_lock().ok()?;
    // Someone may have removed the file between opening and locking it.
    let same = fs::metadata(path).ok()?.ino() == file.metadata().ok()?.ino();
    same.then_some(file)
}

/// Removes the copies of runs that are over. Folders a running app holds are
/// left alone, and links are never followed. Returns how many could not be
/// removed; they are tried again at the next start.
pub fn clean_leftovers(places: &[PathBuf]) -> usize {
    let mut failed = 0;
    for place in places {
        if !is_our_folder(place) {
            continue;
        }
        let Ok(entries) = fs::read_dir(place) else {
            failed += 1;
            continue;
        };
        let names: Vec<String> = entries
            .filter_map(|e| e.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with("run-"))
            .collect();
        for name in &names {
            let run = place.join(name.strip_suffix(".lock").unwrap_or(name));
            // Gone already, with its folder or its lock file.
            if fs::symlink_metadata(place.join(name)).is_err() {
                continue;
            }
            let lock = lock_path(&run);
            let Some(_held) = lock_file(&lock) else {
                continue;
            };
            let removed = match fs::symlink_metadata(&run) {
                Ok(meta) if meta.is_dir() => fs::remove_dir_all(&run),
                Ok(_) => fs::remove_file(&run),
                Err(_) => Ok(()),
            };
            // The lock file only goes when the folder did.
            if removed.is_err() || fs::remove_file(&lock).is_err() {
                failed += 1;
            }
        }
    }
    failed
}

struct Run {
    dir: PathBuf,
    _lock: File,
}

/// The plain copies of this run. Nothing is made until the first copy;
/// dropping it removes them all.
pub struct TempCopies {
    place: PathBuf,
    run: Option<Run>,
    written: HashMap<(u64, String), PathBuf>,
}

impl TempCopies {
    pub fn new(place: PathBuf) -> Self {
        Self {
            place,
            run: None,
            written: HashMap::new(),
        }
    }

    fn run_dir(&mut self) -> io::Result<PathBuf> {
        if let Some(run) = &self.run {
            return Ok(run.dir.clone());
        }
        private_folder(&self.place)?;
        for _ in 0..8 {
            let mut random = [0u8; 8];
            getrandom::fill(&mut random).map_err(|_| io::Error::other("no random numbers"))?;
            let dir = self
                .place
                .join(format!("run-{:016x}", u64::from_le_bytes(random)));
            // The lock comes first, so a cleaner never sees an unlocked run.
            let Some(lock) = lock_file(&lock_path(&dir)) else {
                continue;
            };
            DirBuilder::new().mode(0o700).create(&dir)?;
            self.run = Some(Run {
                dir: dir.clone(),
                _lock: lock,
            });
            return Ok(dir);
        }
        Err(io::Error::other("no folder for copies"))
    }

    /// Writes (or finds again) the read-only copy of one attachment. `ending`
    /// must come from [`safe_ending`].
    pub fn write(
        &mut self,
        message: u64,
        section: &str,
        ending: &'static str,
        data: &[u8],
    ) -> io::Result<PathBuf> {
        let key = (message, section.to_string());
        if let Some(path) = self.written.get(&key)
            && fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() == data.len() as u64)
        {
            return Ok(path.clone());
        }
        let run = self.run_dir()?;
        // A folder of its own for each, so the name can stay the same.
        let mut number = self.written.len() + 1;
        let folder = loop {
            let folder = run.join(number.to_string());
            match DirBuilder::new().mode(0o700).create(&folder) {
                Ok(()) => break folder,
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => number += 1,
                Err(e) => return Err(e),
            }
        };
        let path = folder.join(format!("attachment.{ending}"));
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o400)
            .open(&path)?;
        if let Err(error) = file.write_all(data) {
            let _ = fs::remove_file(&path);
            return Err(error);
        }
        self.written.insert(key, path.clone());
        Ok(path)
    }
}

impl Drop for TempCopies {
    fn drop(&mut self) {
        let Some(run) = self.run.take() else {
            return;
        };
        if let Err(error) = fs::remove_dir_all(&run.dir) {
            log::warn!("attachments: copies not removed: {:?}", error.kind());
            return;
        }
        let _ = fs::remove_file(lock_path(&run.dir));
    }
}
