//! The compose screen (step 19): To, Cc, Bcc, Subject, the files, the text.
//!
//! **A draft is never lost.** Every key that changes the text is written to the
//! encrypted database before the next key is read (one small durable write),
//! so Ctrl-C, a closed terminal or a power cut loses at most the key in flight.
//! Esc saves and closes. Only Ctrl-D and then `y` throws a draft away, and
//! even that keeps it for 14 days. Typed text, addresses and file names are
//! never logged: only errors and internal row numbers.

use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::edit::Editor;
use super::filepick::{FilePicker, Outcome as PickOutcome, size_text, start_dir};
use super::text::{cut, display_clean};
use crate::compose::{self, Ask, File, Problem};
use crate::store::outbox::{Draft, FileInfo, Kind, MAX_FILES_BYTES, Refused, State, UNDO_SECS};
use crate::store::{Store, StoreError};

const LABEL: Style = Style::new().fg(Color::DarkGray);
const FOCUS: Style = Style::new().fg(Color::Cyan).add_modifier(Modifier::BOLD);
const WARN: Style = Style::new().fg(Color::Yellow);
const LABEL_WIDTH: u16 = 9;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Focus {
    To,
    Cc,
    Bcc,
    Subject,
    Body,
}

const ORDER: [Focus; 5] = [
    Focus::To,
    Focus::Cc,
    Focus::Bcc,
    Focus::Subject,
    Focus::Body,
];

/// A question waiting for Enter (yes) or Esc (no).
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pending {
    Discard,
    /// What is still to be confirmed before the message is queued.
    Send(Vec<Confirm>),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Confirm {
    ReplyTo,
    Ask(Ask),
}

impl Confirm {
    fn question(self) -> &'static str {
        match self {
            Self::ReplyTo => {
                "The To address came from the sender's Reply-To, not their From. Enter: send anyway   Esc: go back"
            }
            Self::Ask(Ask::EmptySubject) => "Send without a subject? Enter: send   Esc: go back",
            Self::Ask(Ask::EmptyBody) => "Send with no text? Enter: send   Esc: go back",
            Self::Ask(Ask::MissingAttachment) => {
                "The text says \"attached\" but no file is attached. Enter: send anyway   Esc: go back"
            }
        }
    }
}

/// What a key did, for the screen around the compose view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    Nothing,
    /// Saved and closed (Esc). `kept` is false when the draft was empty and so
    /// not kept.
    Closed {
        kept: bool,
    },
    /// Thrown away (kept 14 days in Recently deleted).
    Discarded,
    /// Queued: sending starts after the undo time.
    Queued {
        id: i64,
    },
}

pub struct Compose {
    pub id: i64,
    revision: i64,
    kind: Kind,
    source_msgid: Option<u64>,
    source_thrid: Option<u64>,
    in_reply_to: String,
    references: String,
    reply_to_used: bool,
    to: Editor,
    cc: Editor,
    bcc: Editor,
    subject: Editor,
    body: Editor,
    files: Vec<FileInfo>,
    focus: Focus,
    scroll: [usize; 5],
    picker: Option<FilePicker>,
    pending: Option<Pending>,
    notice: Option<String>,
    /// Another window saved this draft: nothing here can be saved.
    read_only: bool,
}

impl Compose {
    /// Starts a new draft and saves it.
    pub fn start(store: &Store, account: i64, draft: &Draft, now: i64) -> Result<Self, StoreError> {
        let id = store.outbox_create(account, draft, now)?;
        let row = store.outbox_get(id)?.ok_or(StoreError::NeedsUpgrade)?;
        Ok(Self::from_row(
            id,
            row.revision,
            &row.draft,
            store.outbox_files(id)?,
        ))
    }

    /// Opens a saved draft. `None` if it is not a draft (any more).
    pub fn open(store: &Store, id: i64) -> Result<Option<Self>, StoreError> {
        let Some(row) = store.outbox_get(id)? else {
            return Ok(None);
        };
        if row.state != State::Draft {
            return Ok(None);
        }
        Ok(Some(Self::from_row(
            id,
            row.revision,
            &row.draft,
            store.outbox_files(id)?,
        )))
    }

    fn from_row(id: i64, revision: i64, draft: &Draft, files: Vec<FileInfo>) -> Self {
        let line = |text: &str| Editor::line().with_text(text);
        let mut compose = Self {
            id,
            revision,
            kind: draft.kind,
            source_msgid: draft.source_gm_msgid,
            source_thrid: draft.source_gm_thrid,
            in_reply_to: draft.in_reply_to.clone(),
            references: draft.references_list.clone(),
            reply_to_used: draft.reply_to_used,
            to: line(&draft.to_list),
            cc: line(&draft.cc_list),
            bcc: line(&draft.bcc_list),
            subject: line(&draft.subject),
            body: Editor::lines().with_text(&draft.body),
            files,
            focus: Focus::To,
            scroll: [0; 5],
            picker: None,
            pending: None,
            notice: None,
            read_only: false,
        };
        // A reply starts where the person types: above the quoted text.
        compose.focus = match draft.kind {
            Kind::New | Kind::Forward => Focus::To,
            Kind::Reply | Kind::ReplyAll => Focus::Body,
        };
        compose
    }

    fn editor(&mut self) -> &mut Editor {
        match self.focus {
            Focus::To => &mut self.to,
            Focus::Cc => &mut self.cc,
            Focus::Bcc => &mut self.bcc,
            Focus::Subject => &mut self.subject,
            Focus::Body => &mut self.body,
        }
    }

    pub fn files(&self) -> &[FileInfo] {
        &self.files
    }

    pub fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub fn is_asking(&self) -> bool {
        self.pending.is_some()
    }

    pub fn picking(&self) -> bool {
        self.picker.is_some()
    }

    pub fn focus(&self) -> Focus {
        self.focus
    }

    /// The text of one field (for tests and the status line).
    pub fn field(&self, focus: Focus) -> &str {
        match focus {
            Focus::To => self.to.text(),
            Focus::Cc => self.cc.text(),
            Focus::Bcc => self.bcc.text(),
            Focus::Subject => self.subject.text(),
            Focus::Body => self.body.text(),
        }
    }

    fn draft(&self) -> Draft {
        Draft {
            kind: self.kind,
            source_gm_msgid: self.source_msgid,
            source_gm_thrid: self.source_thrid,
            to_list: self.to.text().to_string(),
            cc_list: self.cc.text().to_string(),
            bcc_list: self.bcc.text().to_string(),
            subject: self.subject.text().to_string(),
            body: self.body.text().to_string(),
            in_reply_to: self.in_reply_to.clone(),
            references_list: self.references.clone(),
            reply_to_used: self.reply_to_used,
        }
    }

    /// Writes the draft now. After a refusal the screen is read-only.
    pub fn save(&mut self, store: &Store, now: i64) {
        if self.read_only {
            return;
        }
        match store.outbox_save(self.id, self.revision, &self.draft(), now) {
            Ok(Ok(revision)) => self.revision = revision,
            Ok(Err(Refused::Changed)) => {
                self.read_only = true;
                self.notice = Some(
                    "This draft was changed in another window. Close this and open it again."
                        .into(),
                );
            }
            Ok(Err(Refused::WrongState)) => {
                self.read_only = true;
                self.notice = Some("This message is no longer a draft.".into());
            }
            Err(error) => {
                log::error!("compose: could not save draft {}: {error}", self.id);
                self.notice = Some("Could not save the draft.".into());
            }
        }
    }

    /// Copies the data of forwarded originals that have been saved since.
    /// Returns the (message, section) pairs still to be downloaded.
    pub fn fill_pending(&mut self, store: &Store, account: i64) -> Vec<(u64, String)> {
        let mut wanted = Vec::new();
        let mut changed = false;
        for file in self.files.clone() {
            if file.has_data {
                continue;
            }
            let (Some(message), Some(section)) = (file.from_gm_msgid, file.from_section.clone())
            else {
                continue;
            };
            match store.attachment_data(account, message, &section) {
                Ok(Some(data)) => {
                    if store.outbox_set_file_data(file.id, &data).is_ok() {
                        changed = true;
                    }
                }
                Ok(None) => wanted.push((message, section)),
                Err(error) => log::error!("compose: could not read a saved file: {error}"),
            }
        }
        if changed {
            self.files = store.outbox_files(self.id).unwrap_or_default();
        }
        wanted
    }

    /// Lists the original's saved attachments in a forward. Data that is
    /// already saved is copied now; the rest is marked pending.
    pub fn add_forwarded(&mut self, store: &Store, account: i64, message: u64) {
        let Ok(list) = store.attachments(account, message) else {
            return;
        };
        for item in list {
            let file = &item.file;
            let name = compose::safe_name(&file.name);
            let _ = store.outbox_add_file(
                self.id,
                &name,
                &file.mime,
                i64::try_from(item.size.unwrap_or(0)).unwrap_or(0),
                file.inline,
                None,
                Some((message, &file.section)),
            );
        }
        self.files = store.outbox_files(self.id).unwrap_or_default();
        self.fill_pending(store, account);
    }

    pub fn on_key(&mut self, key: KeyEvent, store: &Store, account: i64, now: i64) -> Outcome {
        if key.kind == KeyEventKind::Release {
            return Outcome::Nothing;
        }
        if let Some(picker) = &mut self.picker {
            match picker.on_key(key) {
                PickOutcome::Nothing => {}
                PickOutcome::Cancel => self.picker = None,
                PickOutcome::Picked(path) => {
                    self.picker = None;
                    self.attach(store, &path);
                }
            }
            return Outcome::Nothing;
        }
        if let Some(pending) = self.pending.clone() {
            return self.answer(pending, key, store, account, now);
        }
        self.notice = None;
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        if ctrl {
            return match key.code {
                KeyCode::Char('s') => self.try_send(store, account, now),
                KeyCode::Char('o') => {
                    if self.read_only {
                        return Outcome::Nothing;
                    }
                    self.picker = Some(FilePicker::new(start_dir()));
                    Outcome::Nothing
                }
                KeyCode::Char('u') => {
                    self.remove_last_file(store);
                    Outcome::Nothing
                }
                KeyCode::Char('d') => {
                    self.pending = Some(Pending::Discard);
                    Outcome::Nothing
                }
                _ => Outcome::Nothing,
            };
        }
        if key.code == KeyCode::Esc {
            return self.close(store, now);
        }
        if self.read_only {
            self.notice = Some("Read only: this draft was changed in another window.".into());
            return Outcome::Nothing;
        }
        let one_line = self.focus != Focus::Body;
        let mut changed = false;
        match key.code {
            KeyCode::Tab => self.move_focus(1),
            KeyCode::BackTab => self.move_focus(-1),
            KeyCode::Enter if one_line => self.move_focus(1),
            KeyCode::Down if one_line => self.move_focus(1),
            KeyCode::Up if one_line => self.move_focus(-1),
            KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::ALT) => {
                changed = self.editor().insert(c);
            }
            KeyCode::Enter => changed = self.editor().insert('\n'),
            KeyCode::Backspace => changed = self.editor().backspace(),
            KeyCode::Delete => changed = self.editor().delete(),
            KeyCode::Left => self.editor().left(),
            KeyCode::Right => self.editor().right(),
            KeyCode::Home => self.editor().home(),
            KeyCode::End => self.editor().end(),
            KeyCode::Up => self.editor().up(),
            KeyCode::Down => self.editor().down(),
            _ => {}
        }
        if changed {
            if self.focus == Focus::To {
                // The person has looked at the address they are changing.
                self.reply_to_used = false;
            }
            self.save(store, now);
        }
        Outcome::Nothing
    }

    fn move_focus(&mut self, by: isize) {
        let at = ORDER.iter().position(|f| *f == self.focus).unwrap_or(0) as isize;
        let next = (at + by).rem_euclid(ORDER.len() as isize) as usize;
        self.focus = ORDER[next];
    }

    fn close(&mut self, store: &Store, now: i64) -> Outcome {
        self.save(store, now);
        // An empty new draft is not kept.
        let kept = !store.outbox_delete_if_empty(self.id).unwrap_or(false);
        Outcome::Closed { kept }
    }

    fn answer(
        &mut self,
        pending: Pending,
        key: KeyEvent,
        store: &Store,
        account: i64,
        now: i64,
    ) -> Outcome {
        match (pending, key.code) {
            (_, KeyCode::Esc | KeyCode::Char('n')) => {
                self.pending = None;
                Outcome::Nothing
            }
            (Pending::Discard, KeyCode::Char('y') | KeyCode::Enter) => {
                self.pending = None;
                self.save(store, now);
                if store.outbox_discard(self.id, now).unwrap_or(false) {
                    Outcome::Discarded
                } else {
                    self.notice = Some("Could not discard the draft.".into());
                    Outcome::Nothing
                }
            }
            (Pending::Send(mut rest), KeyCode::Enter) if key.kind == KeyEventKind::Press => {
                let first = rest.remove(0);
                if first == Confirm::ReplyTo {
                    self.reply_to_used = false;
                    self.save(store, now);
                }
                if rest.is_empty() {
                    self.pending = None;
                    self.queue(store, account, now)
                } else {
                    self.pending = Some(Pending::Send(rest));
                    Outcome::Nothing
                }
            }
            _ => Outcome::Nothing,
        }
    }

    /// Checks the message; asks what needs asking; then queues it.
    fn try_send(&mut self, store: &Store, account: i64, now: i64) -> Outcome {
        if self.read_only {
            self.notice = Some("Read only: this draft was changed in another window.".into());
            return Outcome::Nothing;
        }
        self.save(store, now);
        if self.read_only {
            return Outcome::Nothing;
        }
        let draft = self.draft();
        if let Err(problem) = compose::recipients(&draft) {
            self.notice = Some(problem.words().into());
            self.focus = Focus::To;
            return Outcome::Nothing;
        }
        self.files = store.outbox_files(self.id).unwrap_or_default();
        if self.files.iter().any(|f| !f.has_data) {
            self.notice = Some(Problem::FilesPending.words().into());
            return Outcome::Nothing;
        }
        let mut confirms = Vec::new();
        if self.reply_to_used {
            confirms.push(Confirm::ReplyTo);
        }
        confirms.extend(
            compose::asks(&draft, self.files.len())
                .into_iter()
                .map(Confirm::Ask),
        );
        if confirms.is_empty() {
            return self.queue(store, account, now);
        }
        self.pending = Some(Pending::Send(confirms));
        Outcome::Nothing
    }

    fn queue(&mut self, store: &Store, account: i64, now: i64) -> Outcome {
        let draft = self.draft();
        let Ok(Some(address)) = store.first_account_email() else {
            self.notice = Some("The account address is not known yet.".into());
            return Outcome::Nothing;
        };
        let _ = account;
        let mut files = Vec::new();
        for info in &self.files {
            match store.outbox_file_data(info.id) {
                Ok(Some(data)) => files.push(File {
                    name: info.name.clone(),
                    mime: info.mime.clone(),
                    data,
                }),
                _ => {
                    self.notice = Some(Problem::FilesPending.words().into());
                    return Outcome::Nothing;
                }
            }
        }
        let mut random = [0u8; 16];
        if getrandom::fill(&mut random).is_err() {
            self.notice = Some("Could not make a message number.".into());
            return Outcome::Nothing;
        }
        let message_id = compose::new_message_id(&address, random);
        let built = match compose::build(&address, &draft, &files, &message_id, now) {
            Ok(built) => built,
            Err(problem) => {
                self.notice = Some(problem.words().into());
                return Outcome::Nothing;
            }
        };
        match store.outbox_queue(
            self.id,
            &built.message_id,
            &built.date_header,
            &built.raw,
            now,
            UNDO_SECS,
        ) {
            Ok(Ok(())) => Outcome::Queued { id: self.id },
            Ok(Err(_)) => {
                self.notice = Some("This message is no longer a draft.".into());
                Outcome::Nothing
            }
            Err(error) => {
                log::error!("compose: could not queue {}: {error}", self.id);
                self.notice = Some("Could not queue the message. It is still a draft.".into());
                Outcome::Nothing
            }
        }
    }

    /// Reads a picked file once into the draft. The size is checked before
    /// the file is read.
    fn attach(&mut self, store: &Store, path: &std::path::Path) {
        let used = store.outbox_files_bytes(self.id).unwrap_or(0).max(0) as u64;
        let limit = MAX_FILES_BYTES as u64;
        let size = match std::fs::metadata(path) {
            Ok(meta) if meta.is_file() => meta.len(),
            _ => {
                self.notice = Some("That is not a regular file.".into());
                return;
            }
        };
        if used + size > limit {
            self.notice = Some("That file is too big: 18 MB in total can be attached.".into());
            return;
        }
        let Ok(data) = std::fs::read(path) else {
            self.notice = Some("Could not read that file.".into());
            return;
        };
        if data.len() as u64 + used > limit {
            self.notice = Some("That file is too big: 18 MB in total can be attached.".into());
            return;
        }
        let name = compose::safe_name(&path.file_name().map_or_else(
            || "attachment".to_string(),
            |n| n.to_string_lossy().to_string(),
        ));
        let mime = compose::mime_for(&name);
        match store.outbox_add_file(
            self.id,
            &name,
            mime,
            data.len() as i64,
            false,
            Some(&data),
            None,
        ) {
            Ok(_) => {
                self.files = store.outbox_files(self.id).unwrap_or_default();
                self.notice = Some(format!("Attached {}.", display_clean(&name)));
            }
            Err(error) => {
                log::error!("compose: could not attach to {}: {error}", self.id);
                self.notice = Some("Could not attach the file.".into());
            }
        }
    }

    fn remove_last_file(&mut self, store: &Store) {
        if self.read_only {
            return;
        }
        if let Some(last) = self.files.last() {
            if store.outbox_remove_file(self.id, last.id).unwrap_or(false) {
                self.notice = Some("Removed the last file.".into());
            }
            self.files = store.outbox_files(self.id).unwrap_or_default();
        }
    }

    pub fn render(&mut self, area: Rect, buf: &mut Buffer) {
        if area.width < 20 || area.height < 8 {
            buf.set_stringn(
                area.x,
                area.y,
                "Window too small",
                usize::from(area.width),
                Style::default(),
            );
            return;
        }
        let w = usize::from(area.width);
        let title = match self.kind {
            Kind::New => "New message",
            Kind::Reply => "Reply",
            Kind::ReplyAll => "Reply to all",
            Kind::Forward => "Forward",
        };
        buf.set_stringn(
            area.x,
            area.y,
            cut(&format!(" {title}"), w),
            w,
            Style::default().add_modifier(Modifier::BOLD),
        );
        let fields = [
            (Focus::To, "To:", &self.to),
            (Focus::Cc, "Cc:", &self.cc),
            (Focus::Bcc, "Bcc:", &self.bcc),
            (Focus::Subject, "Subject:", &self.subject),
        ];
        let mut y = area.y + 1;
        let mut scrolls = self.scroll;
        for (i, (focus, label, editor)) in fields.iter().enumerate() {
            let style = if self.focus == *focus { FOCUS } else { LABEL };
            buf.set_stringn(
                area.x,
                y,
                format!(" {label}"),
                usize::from(LABEL_WIDTH),
                style,
            );
            let rect = Rect::new(area.x + LABEL_WIDTH, y, area.width - LABEL_WIDTH, 1);
            editor.render(rect, buf, self.focus == *focus, &mut scrolls[i]);
            y += 1;
        }
        if self.reply_to_used {
            buf.set_stringn(
                area.x + LABEL_WIDTH,
                y,
                cut(
                    "(To is the sender's Reply-To address, not their From address)",
                    w - usize::from(LABEL_WIDTH),
                ),
                w - usize::from(LABEL_WIDTH),
                WARN,
            );
            y += 1;
        }
        let files = if self.files.is_empty() {
            "none (Ctrl-O attaches one)".to_string()
        } else {
            self.files
                .iter()
                .map(|f| {
                    let size = if f.has_data {
                        size_text(f.size.max(0) as u64)
                    } else {
                        "downloading".to_string()
                    };
                    format!("{} ({size})", display_clean(&f.name))
                })
                .collect::<Vec<_>>()
                .join(", ")
        };
        buf.set_stringn(area.x, y, " Files:", usize::from(LABEL_WIDTH), LABEL);
        buf.set_stringn(
            area.x + LABEL_WIDTH,
            y,
            cut(&files, w - usize::from(LABEL_WIDTH)),
            w - usize::from(LABEL_WIDTH),
            Style::default(),
        );
        y += 1;
        buf.set_stringn(area.x, y, "-".repeat(w), w, LABEL);
        y += 1;
        let bottom = area.y + area.height - 1;
        let body = Rect::new(area.x + 1, y, area.width - 2, bottom.saturating_sub(y));
        let mut scroll = self.scroll[4];
        self.body
            .render(body, buf, self.focus == Focus::Body, &mut scroll);
        self.scroll = scrolls;
        self.scroll[4] = scroll;
        let (line, style) = match (&self.pending, &self.notice) {
            (Some(Pending::Discard), _) => (
                "Delete this draft? (kept for 14 days)  Enter or y: delete   Esc: keep".to_string(),
                WARN,
            ),
            (Some(Pending::Send(rest)), _) => (rest[0].question().to_string(), WARN),
            (None, Some(notice)) => (notice.clone(), WARN),
            (None, None) => (
                "Ctrl-S send  Esc save and close  Ctrl-O attach  Ctrl-U remove last file  Ctrl-D delete  Tab next field".to_string(),
                LABEL,
            ),
        };
        buf.set_stringn(area.x, bottom, cut(&format!(" {line}"), w), w, style);
        if let Some(picker) = &self.picker {
            picker.render(area, area.height - 1, buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::key_from_passphrase;
    use crate::store::outbox::State;
    use std::path::PathBuf;

    struct Env {
        dir: PathBuf,
        store: Store,
        account: i64,
    }

    impl Drop for Env {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn env(name: &str) -> Env {
        let dir = std::env::temp_dir().join(format!("tg-compose-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store = Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap();
        let account = store.add_account("me@gmail.com").unwrap();
        Env {
            dir,
            store,
            account,
        }
    }

    fn press(c: &mut Compose, e: &Env, code: KeyCode) -> Outcome {
        c.on_key(
            KeyEvent::new(code, KeyModifiers::NONE),
            &e.store,
            e.account,
            1000,
        )
    }

    fn ctrl(c: &mut Compose, e: &Env, ch: char) -> Outcome {
        c.on_key(
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL),
            &e.store,
            e.account,
            1000,
        )
    }

    fn type_text(c: &mut Compose, e: &Env, text: &str) {
        for ch in text.chars() {
            press(c, e, KeyCode::Char(ch));
        }
    }

    fn fresh(e: &Env) -> Compose {
        Compose::start(&e.store, e.account, &Draft::blank(), 1000).unwrap()
    }

    #[test]
    fn compose_every_typed_key_is_already_in_the_database() {
        let e = env("autosave");
        let mut c = fresh(&e);
        type_text(&mut c, &e, "you@example.test");
        press(&mut c, &e, KeyCode::Tab);
        press(&mut c, &e, KeyCode::Tab);
        press(&mut c, &e, KeyCode::Tab);
        type_text(&mut c, &e, "Hi");
        press(&mut c, &e, KeyCode::Tab);
        type_text(&mut c, &e, "Line one");
        press(&mut c, &e, KeyCode::Enter);
        type_text(&mut c, &e, "سلام");
        // Nothing was "saved" by the person: the row already holds it all.
        let row = e.store.outbox_get(c.id).unwrap().unwrap();
        assert_eq!(row.draft.to_list, "you@example.test");
        assert_eq!(row.draft.subject, "Hi");
        assert_eq!(row.draft.body, "Line one\nسلام");
        // A new run opens it with everything back.
        let again = Compose::open(&e.store, c.id).unwrap().unwrap();
        assert_eq!(again.field(Focus::Body), "Line one\nسلام");
    }

    #[test]
    fn compose_escape_saves_and_closes_and_an_empty_draft_is_not_kept() {
        let e = env("close");
        let mut empty = fresh(&e);
        assert_eq!(
            press(&mut empty, &e, KeyCode::Esc),
            Outcome::Closed { kept: false }
        );
        assert!(e.store.outbox_get(empty.id).unwrap().is_none());
        let mut some = fresh(&e);
        type_text(&mut some, &e, "a@example.test");
        assert_eq!(
            press(&mut some, &e, KeyCode::Esc),
            Outcome::Closed { kept: true }
        );
        assert_eq!(e.store.outbox_state(some.id).unwrap(), Some(State::Draft));
    }

    #[test]
    fn compose_discard_asks_first_and_keeps_the_row_for_14_days() {
        let e = env("discard");
        let mut c = fresh(&e);
        type_text(&mut c, &e, "a@example.test");
        assert_eq!(ctrl(&mut c, &e, 'd'), Outcome::Nothing);
        assert!(c.is_asking());
        assert_eq!(press(&mut c, &e, KeyCode::Esc), Outcome::Nothing);
        assert_eq!(e.store.outbox_state(c.id).unwrap(), Some(State::Draft));
        ctrl(&mut c, &e, 'd');
        assert_eq!(press(&mut c, &e, KeyCode::Char('y')), Outcome::Discarded);
        assert_eq!(e.store.outbox_state(c.id).unwrap(), Some(State::Discarded));
    }

    #[test]
    fn compose_send_needs_a_valid_recipient_and_says_so_in_words() {
        let e = env("norecipient");
        let mut c = fresh(&e);
        type_text(&mut c, &e, "nobody");
        assert_eq!(ctrl(&mut c, &e, 's'), Outcome::Nothing);
        assert_eq!(c.notice(), Some(Problem::BadAddress.words()));
        let mut empty = fresh(&e);
        ctrl(&mut empty, &e, 's');
        assert_eq!(empty.notice(), Some(Problem::NoRecipient.words()));
        assert_eq!(e.store.outbox_state(c.id).unwrap(), Some(State::Draft));
    }

    #[test]
    fn compose_send_asks_about_an_empty_subject_once_then_queues_with_the_undo_time() {
        let e = env("send");
        let mut c = fresh(&e);
        type_text(&mut c, &e, "you@example.test");
        for _ in 0..4 {
            press(&mut c, &e, KeyCode::Tab);
        }
        type_text(&mut c, &e, "hello there");
        assert_eq!(ctrl(&mut c, &e, 's'), Outcome::Nothing);
        assert!(c.is_asking());
        assert_eq!(press(&mut c, &e, KeyCode::Esc), Outcome::Nothing);
        assert!(!c.is_asking());
        ctrl(&mut c, &e, 's');
        let out = press(&mut c, &e, KeyCode::Enter);
        assert_eq!(out, Outcome::Queued { id: c.id });
        let row = e.store.outbox_get(c.id).unwrap().unwrap();
        assert_eq!(
            (row.state, row.send_after),
            (State::Queued, Some(1000 + UNDO_SECS))
        );
        assert!(row.message_id.unwrap().ends_with("@gmail.com>"));
        assert!(row.has_raw);
    }

    #[test]
    fn compose_a_reply_to_address_needs_one_more_confirmation_and_editing_it_clears_that() {
        let e = env("replyto");
        let draft = Draft {
            kind: Kind::Reply,
            to_list: "list@other.test".into(),
            subject: "Re: x".into(),
            body: "ok".into(),
            reply_to_used: true,
            ..Draft::blank()
        };
        let mut c = Compose::start(&e.store, e.account, &draft, 1000).unwrap();
        assert_eq!(
            c.focus(),
            Focus::Body,
            "a reply starts above the quoted text"
        );
        ctrl(&mut c, &e, 's');
        assert!(c.is_asking());
        assert_eq!(
            press(&mut c, &e, KeyCode::Enter),
            Outcome::Queued { id: c.id }
        );
        // Editing the To line counts as having looked at it.
        let mut d = Compose::start(&e.store, e.account, &draft, 1000).unwrap();
        d.focus = Focus::To;
        type_text(&mut d, &e, "x");
        assert!(matches!(ctrl(&mut d, &e, 's'), Outcome::Queued { .. }));
    }

    #[test]
    fn compose_attached_files_are_copied_into_the_draft_and_the_limit_is_checked_first() {
        let e = env("attach");
        let mut c = fresh(&e);
        let file = e.dir.join("a.txt");
        std::fs::write(&file, b"hello").unwrap();
        c.attach(&e.store, &file);
        assert_eq!(c.files().len(), 1);
        assert_eq!(c.files()[0].name, "a.txt");
        // Changing or deleting the original does not change the draft.
        std::fs::remove_file(&file).unwrap();
        let id = c.files()[0].id;
        assert_eq!(e.store.outbox_file_data(id).unwrap().unwrap(), b"hello");
        // A folder or a missing file is refused with a word.
        c.attach(&e.store, &e.dir);
        assert_eq!(c.notice(), Some("That is not a regular file."));
        // Too big is refused before it is read: a sparse file is enough.
        let big = e.dir.join("big.bin");
        let f = std::fs::File::create(&big).unwrap();
        f.set_len(MAX_FILES_BYTES as u64 + 1).unwrap();
        c.attach(&e.store, &big);
        assert!(c.notice().unwrap().contains("too big"));
        assert_eq!(c.files().len(), 1);
        // Ctrl-U removes the last file.
        ctrl(&mut c, &e, 'u');
        assert!(c.files().is_empty());
    }

    #[test]
    fn compose_a_forward_with_files_not_yet_saved_cannot_be_sent_until_they_are() {
        let e = env("forward");
        e.store.put_message(e.account, 7, 70, "s").unwrap();
        let mut c = Compose::start(
            &e.store,
            e.account,
            &Draft {
                kind: Kind::Forward,
                to_list: "to@example.test".into(),
                subject: "Fwd: s".into(),
                body: "see below".into(),
                ..Draft::blank()
            },
            1000,
        )
        .unwrap();
        e.store
            .outbox_add_file(
                c.id,
                "doc.pdf",
                "application/pdf",
                0,
                false,
                None,
                Some((7, "2")),
            )
            .unwrap();
        c.files = e.store.outbox_files(c.id).unwrap();
        assert_eq!(c.fill_pending(&e.store, e.account), [(7, "2".to_string())]);
        ctrl(&mut c, &e, 's');
        assert_eq!(c.notice(), Some(Problem::FilesPending.words()));
        assert_eq!(e.store.outbox_state(c.id).unwrap(), Some(State::Draft));
    }

    #[test]
    fn compose_a_second_window_that_saved_first_makes_this_one_read_only() {
        let e = env("stale");
        let mut a = fresh(&e);
        let mut b = Compose::open(&e.store, a.id).unwrap().unwrap();
        type_text(&mut a, &e, "first@example.test");
        type_text(&mut b, &e, "second@example.test");
        assert!(b.notice().unwrap().contains("another window"));
        let row = e.store.outbox_get(a.id).unwrap().unwrap();
        assert_eq!(
            row.draft.to_list, "first@example.test",
            "the stale window did not overwrite"
        );
        // Further keys do nothing but say so.
        type_text(&mut b, &e, "more");
        assert_eq!(
            e.store.outbox_get(a.id).unwrap().unwrap().draft.to_list,
            "first@example.test"
        );
    }

    #[test]
    fn compose_draws_without_panicking_on_small_and_normal_sizes() {
        let e = env("draw");
        let mut c = fresh(&e);
        type_text(&mut c, &e, "a@example.test");
        for (w, h) in [(10, 3), (20, 8), (80, 24), (200, 60)] {
            let area = Rect::new(0, 0, w, h);
            let mut buf = Buffer::empty(area);
            c.render(area, &mut buf);
        }
        ctrl(&mut c, &e, 'o');
        assert!(c.picking());
        let area = Rect::new(0, 0, 80, 24);
        let mut buf = Buffer::empty(area);
        c.render(area, &mut buf);
        press(&mut c, &e, KeyCode::Esc);
        assert!(!c.picking());
    }
}
