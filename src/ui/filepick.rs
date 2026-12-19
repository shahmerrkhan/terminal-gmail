//! The folder browser for attaching a file (step 19).
//!
//! It starts in the home folder, lists one folder at a time (so a link that
//! loops can never hang it), follows symlinks for the type check, shows only
//! regular files as pickable, and hides hidden files until asked. Names come
//! from the disk and are untrusted: they are cleaned before drawing and are
//! never used as anything but the path that was listed. On Windows a first
//! step lists the drive letters.

use std::fs;
use std::path::{Path, PathBuf};

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::text::{cut, display_clean};

/// The most entries read from one folder.
const MAX_ENTRIES: usize = 5000;
const BOX: Style = Style::new().bg(Color::Black).fg(Color::White);
const CURSOR: Style = Style::new().bg(Color::Blue).fg(Color::White);
const GREY: Style = Style::new().bg(Color::Black).fg(Color::DarkGray);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Folder,
    File,
    /// A link to nothing, a device, or something that cannot be read: shown
    /// greyed, never picked.
    Other,
    Drive,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// Cleaned for drawing.
    pub shown: String,
    pub path: PathBuf,
    pub kind: Kind,
    pub size: u64,
}

/// What a key did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Nothing,
    Cancel,
    Picked(PathBuf),
}

/// The home folder from an environment lookup. Pure, so both rules are tested
/// on every system.
pub fn home_from(get: &dyn Fn(&str) -> Option<String>, windows: bool) -> Option<PathBuf> {
    let non_empty = |name: &str| get(name).filter(|v| !v.trim().is_empty());
    if windows {
        if let Some(profile) = non_empty("USERPROFILE") {
            return Some(PathBuf::from(profile));
        }
        let (drive, path) = (non_empty("HOMEDRIVE")?, non_empty("HOMEPATH")?);
        Some(PathBuf::from(format!("{drive}{path}")))
    } else {
        non_empty("HOME").map(PathBuf::from)
    }
}

/// The folder the browser starts in, falling back to the current folder.
pub fn start_dir() -> PathBuf {
    home_from(&|name| std::env::var(name).ok(), cfg!(windows))
        .filter(|p| p.is_dir())
        .or_else(|| std::env::current_dir().ok())
        .unwrap_or_else(|| PathBuf::from("."))
}

#[cfg(windows)]
fn flag_hidden(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    // FILE_ATTRIBUTE_HIDDEN | FILE_ATTRIBUTE_SYSTEM
    meta.file_attributes() & 0x6 != 0
}

#[cfg(target_os = "macos")]
fn flag_hidden(meta: &fs::Metadata) -> bool {
    use std::os::macos::fs::MetadataExt;
    // UF_HIDDEN
    meta.st_flags() & 0x8000 != 0
}

#[cfg(not(any(windows, target_os = "macos")))]
fn flag_hidden(_meta: &fs::Metadata) -> bool {
    false
}

/// Is it hidden by the rules of this system?
fn is_hidden(name: &str, meta: Option<&fs::Metadata>) -> bool {
    (cfg!(not(windows)) && name.starts_with('.')) || meta.is_some_and(flag_hidden)
}

pub struct FilePicker {
    /// `None`: the list of drives (Windows only).
    dir: Option<PathBuf>,
    entries: Vec<Entry>,
    cursor: usize,
    top: usize,
    show_hidden: bool,
    notice: Option<&'static str>,
}

impl FilePicker {
    pub fn new(start: PathBuf) -> Self {
        let mut picker = Self {
            dir: Some(start),
            entries: Vec::new(),
            cursor: 0,
            top: 0,
            show_hidden: false,
            notice: None,
        };
        picker.reload();
        picker
    }

    pub fn dir(&self) -> Option<&Path> {
        self.dir.as_deref()
    }

    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    pub fn cursor(&self) -> usize {
        self.cursor
    }

    pub fn shows_hidden(&self) -> bool {
        self.show_hidden
    }

    fn reload(&mut self) {
        self.entries.clear();
        self.cursor = 0;
        self.top = 0;
        self.notice = None;
        let Some(dir) = self.dir.clone() else {
            self.entries = drives();
            return;
        };
        let read = match fs::read_dir(&dir) {
            Ok(read) => read,
            Err(_) => {
                self.notice = Some("This folder cannot be read.");
                return;
            }
        };
        let mut found = Vec::new();
        for item in read.flatten().take(MAX_ENTRIES) {
            let name = item.file_name().to_string_lossy().to_string();
            let path = item.path();
            // `metadata` follows links: a broken one is an error.
            let meta = fs::metadata(&path).ok();
            if !self.show_hidden && is_hidden(&name, meta.as_ref()) {
                continue;
            }
            let (kind, size) = match &meta {
                Some(m) if m.is_dir() => (Kind::Folder, 0),
                Some(m) if m.is_file() => (Kind::File, m.len()),
                _ => (Kind::Other, 0),
            };
            found.push(Entry {
                shown: display_clean(&name),
                path,
                kind,
                size,
            });
        }
        found.sort_by(|a, b| {
            (a.kind != Kind::Folder, a.shown.to_lowercase())
                .cmp(&(b.kind != Kind::Folder, b.shown.to_lowercase()))
        });
        self.entries = found;
    }

    fn go_up(&mut self) {
        let Some(dir) = &self.dir else {
            return;
        };
        match dir.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => self.dir = Some(parent.to_path_buf()),
            // Above a Windows drive: the list of drives. Elsewhere, stay.
            _ if cfg!(windows) => self.dir = None,
            _ => return,
        }
        self.reload();
    }

    fn move_by(&mut self, delta: isize) {
        let last = self.entries.len().saturating_sub(1);
        self.cursor = self.cursor.saturating_add_signed(delta).min(last);
    }

    pub fn on_key(&mut self, key: KeyEvent) -> Outcome {
        if key.kind == KeyEventKind::Release {
            return Outcome::Nothing;
        }
        self.notice = None;
        match key.code {
            KeyCode::Esc => return Outcome::Cancel,
            KeyCode::Up | KeyCode::Char('k') => self.move_by(-1),
            KeyCode::Down | KeyCode::Char('j') => self.move_by(1),
            KeyCode::PageUp => self.move_by(-10),
            KeyCode::PageDown => self.move_by(10),
            KeyCode::Home => self.cursor = 0,
            KeyCode::End => self.cursor = self.entries.len().saturating_sub(1),
            KeyCode::Backspace | KeyCode::Left => self.go_up(),
            KeyCode::Char('.') => {
                self.show_hidden = !self.show_hidden;
                self.reload();
            }
            KeyCode::Enter | KeyCode::Right => {
                let Some(entry) = self.entries.get(self.cursor).cloned() else {
                    return Outcome::Nothing;
                };
                match entry.kind {
                    Kind::Folder | Kind::Drive => {
                        self.dir = Some(entry.path);
                        self.reload();
                    }
                    Kind::File if key.code == KeyCode::Enter => {
                        return Outcome::Picked(entry.path);
                    }
                    Kind::File => {}
                    Kind::Other => self.notice = Some("That is not a regular file."),
                }
            }
            _ => {}
        }
        Outcome::Nothing
    }

    pub fn render(&self, area: Rect, list_height: u16, buf: &mut Buffer) {
        let width = area.width.saturating_sub(4).clamp(20, 80);
        let height = list_height.saturating_sub(2).clamp(5, 30);
        let x = area.x + area.width.saturating_sub(width) / 2;
        let y = area.y + list_height.saturating_sub(height) / 2;
        let rect = Rect::new(x, y, width.min(area.width), height.min(list_height));
        for row in 0..rect.height {
            buf.set_stringn(
                rect.x,
                rect.y + row,
                " ".repeat(usize::from(rect.width)),
                usize::from(rect.width),
                BOX,
            );
        }
        let title = match &self.dir {
            Some(dir) => format!(" Attach a file: {}", display_clean(&dir.to_string_lossy())),
            None => " Attach a file: drives".to_string(),
        };
        buf.set_stringn(
            rect.x,
            rect.y,
            cut(&title, usize::from(rect.width)),
            usize::from(rect.width),
            BOX.add_modifier(Modifier::BOLD),
        );
        let rows = usize::from(rect.height.saturating_sub(3));
        let top = if self.cursor >= rows {
            self.cursor + 1 - rows
        } else {
            0
        };
        for (i, entry) in self.entries.iter().skip(top).take(rows).enumerate() {
            let mark = match entry.kind {
                Kind::Folder | Kind::Drive => "/",
                _ => "",
            };
            let size = if entry.kind == Kind::File {
                format!("  {}", size_text(entry.size))
            } else {
                String::new()
            };
            let line = format!(" {}{mark}{size}", entry.shown);
            let style = if top + i == self.cursor {
                CURSOR
            } else if entry.kind == Kind::Other {
                GREY
            } else {
                BOX
            };
            buf.set_stringn(
                rect.x,
                rect.y + 1 + i as u16,
                format!(
                    "{:<w$}",
                    cut(&line, usize::from(rect.width)),
                    w = usize::from(rect.width)
                ),
                usize::from(rect.width),
                style,
            );
        }
        if self.entries.is_empty() {
            buf.set_stringn(
                rect.x,
                rect.y + 1,
                " (nothing here)",
                usize::from(rect.width),
                GREY,
            );
        }
        let help = self
            .notice
            .unwrap_or(" Enter: open or attach   Backspace: up   .: hidden files   Esc: cancel");
        buf.set_stringn(
            rect.x,
            rect.y + rect.height - 1,
            cut(help, usize::from(rect.width)),
            usize::from(rect.width),
            BOX,
        );
    }
}

/// The drives that exist (Windows only; elsewhere nothing).
fn drives() -> Vec<Entry> {
    if !cfg!(windows) {
        return Vec::new();
    }
    ('A'..='Z')
        .filter_map(|letter| {
            let path = PathBuf::from(format!("{letter}:\\"));
            path.exists().then(|| Entry {
                shown: format!("{letter}:"),
                path,
                kind: Kind::Drive,
                size: 0,
            })
        })
        .collect()
}

/// `1.2 MB` and the like.
pub fn size_text(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    let b = bytes as f64;
    if b < KB {
        format!("{bytes} B")
    } else if b < KB * KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{:.1} MB", b / (KB * KB))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::KeyModifiers;

    fn key(code: KeyCode) -> KeyEvent {
        KeyEvent::new(code, KeyModifiers::NONE)
    }

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tg-pick-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn filepick_home_is_found_by_the_rule_of_each_system() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |name: &str| {
                pairs
                    .iter()
                    .find(|(k, _)| *k == name)
                    .map(|(_, v)| (*v).to_string())
            }
        };
        let unix = env(&[("HOME", "/home/a"), ("USERPROFILE", "C:\\Users\\a")]);
        assert_eq!(home_from(&unix, false), Some(PathBuf::from("/home/a")));
        assert_eq!(home_from(&unix, true), Some(PathBuf::from("C:\\Users\\a")));
        let split = env(&[("HOMEDRIVE", "D:"), ("HOMEPATH", "\\Me")]);
        assert_eq!(home_from(&split, true), Some(PathBuf::from("D:\\Me")));
        assert_eq!(home_from(&split, false), None);
        assert_eq!(home_from(&env(&[("HOME", "  ")]), false), None);
    }

    #[test]
    fn filepick_lists_folders_first_hides_dot_files_and_picks_only_regular_files() {
        let dir = temp("list");
        fs::create_dir(dir.join("zdir")).unwrap();
        fs::write(dir.join("b.txt"), b"bb").unwrap();
        fs::write(dir.join("A.txt"), b"a").unwrap();
        fs::write(dir.join(".hidden"), b"h").unwrap();
        let mut picker = FilePicker::new(dir.clone());
        let names: Vec<_> = picker.entries().iter().map(|e| e.shown.clone()).collect();
        if cfg!(windows) {
            assert!(
                names.contains(&".hidden".to_string()),
                "a dot is not hidden on Windows"
            );
        } else {
            assert_eq!(names, ["zdir", "A.txt", "b.txt"]);
            picker.on_key(key(KeyCode::Char('.')));
            assert!(picker.entries().iter().any(|e| e.shown == ".hidden"));
            assert!(picker.shows_hidden());
        }
        // Enter on a folder goes in; Backspace comes back out.
        picker.on_key(key(KeyCode::Home));
        let in_folder = picker.on_key(key(KeyCode::Enter));
        assert_eq!(in_folder, Outcome::Nothing);
        assert_eq!(picker.dir(), Some(dir.join("zdir").as_path()));
        picker.on_key(key(KeyCode::Backspace));
        assert_eq!(picker.dir(), Some(dir.as_path()));
        // Enter on a file picks it.
        let at = picker
            .entries()
            .iter()
            .position(|e| e.shown == "b.txt")
            .unwrap();
        picker.on_key(key(KeyCode::Home));
        for _ in 0..at {
            picker.on_key(key(KeyCode::Down));
        }
        assert_eq!(
            picker.on_key(key(KeyCode::Enter)),
            Outcome::Picked(dir.join("b.txt"))
        );
        assert_eq!(picker.on_key(key(KeyCode::Esc)), Outcome::Cancel);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filepick_names_with_control_characters_are_cleaned_for_drawing_only() {
        let dir = temp("names");
        // Not every system allows such a name; skip quietly where it does not.
        if fs::write(dir.join("a\u{1b}[31mb.txt"), b"x").is_err() {
            return;
        }
        let picker = FilePicker::new(dir.clone());
        let entry = &picker.entries()[0];
        assert!(!entry.shown.contains('\u{1b}'));
        assert!(
            entry
                .path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .contains('\u{1b}')
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filepick_an_unreadable_folder_says_so_and_an_empty_one_is_fine() {
        let picker = FilePicker::new(PathBuf::from("/this/does/not/exist/at/all"));
        assert!(picker.entries().is_empty());
        let dir = temp("empty");
        let picker = FilePicker::new(dir.clone());
        assert!(picker.entries().is_empty());
        let _ = fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn filepick_a_symlink_loop_and_a_broken_link_do_not_hang_or_get_picked() {
        use std::os::unix::fs::symlink;
        let dir = temp("loop");
        symlink(&dir, dir.join("loop")).unwrap();
        symlink(dir.join("nothing"), dir.join("broken")).unwrap();
        fs::write(dir.join("real.txt"), b"x").unwrap();
        let mut picker = FilePicker::new(dir.clone());
        let by_name =
            |p: &FilePicker, n: &str| p.entries().iter().find(|e| e.shown == n).unwrap().kind;
        assert_eq!(by_name(&picker, "loop"), Kind::Folder);
        assert_eq!(by_name(&picker, "broken"), Kind::Other);
        // Going in and in again never recurses: one folder at a time.
        for _ in 0..5 {
            let at = picker
                .entries()
                .iter()
                .position(|e| e.shown == "loop")
                .unwrap();
            picker.on_key(key(KeyCode::Home));
            for _ in 0..at {
                picker.on_key(key(KeyCode::Down));
            }
            picker.on_key(key(KeyCode::Enter));
        }
        // The broken one cannot be picked.
        let mut picker = FilePicker::new(dir.clone());
        let at = picker
            .entries()
            .iter()
            .position(|e| e.shown == "broken")
            .unwrap();
        for _ in 0..at {
            picker.on_key(key(KeyCode::Down));
        }
        assert_eq!(picker.on_key(key(KeyCode::Enter)), Outcome::Nothing);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn filepick_sizes_read_in_plain_units() {
        assert_eq!(size_text(10), "10 B");
        assert_eq!(size_text(2048), "2 KB");
        assert_eq!(size_text(3 * 1024 * 1024 + 1024 * 512), "3.5 MB");
    }
}
