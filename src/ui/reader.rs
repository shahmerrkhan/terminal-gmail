//! An open conversation: what is expanded, where the screen is, the numbered
//! links and the question asked before one is opened, and the drawing of it.
//!
//! Nothing here sends anything to Gmail or changes the database, and nothing
//! opens a browser: it only says what the person asked for. All mail
//! text is cleaned before it is drawn.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::actions::Command;
use super::app::RowSource;
use super::list::{Zone, format_date, full_date};
use super::text::{clean_up_to, cut, display_clean, sender_name, squeeze, width};
use crate::attachments::{safe_ending, shown_name};
use crate::mime::Transfer;
use crate::render::{self, Doc, Link, Para, Piece};
use crate::store::StoreError;
use crate::store::attachments::StoredAttachment;
use crate::store::conversation::MessageHead;
use crate::store::labels::unescape;
use crate::store::messages::{body_state, flag};

/// Enter pressed sooner than this after the question appeared is ignored, so
/// a held or pasted Enter cannot open a link nobody saw.
pub const CONFIRM_DELAY: Duration = Duration::from_millis(250);
/// The most messages `;` opens.
const OPEN_ALL: usize = 100;
/// The longest header line looked at, in characters.
const HEADER_CHARS: usize = 2_000;
/// The widest the link question is.
const BOX_WIDTH: u16 = 76;

const BOLD: Style = Style::new().add_modifier(Modifier::BOLD);
const DIM: Style = Style::new().add_modifier(Modifier::DIM);
const LINK: Style = Style::new()
    .fg(Color::Blue)
    .add_modifier(Modifier::UNDERLINED);
const BUTTON: Style = Style::new().add_modifier(Modifier::REVERSED);
const CURRENT: Style = Style::new().bg(Color::Blue).fg(Color::White);

/// What a click on a piece of the screen does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Target {
    /// Index into the shown links.
    Link(usize),
    Message(usize),
    Quote(usize),
    /// Index into the shown attachments.
    File(usize),
    /// The line that folds the pictures of a message.
    Pictures(usize),
    /// A button that changes the conversation.
    Change(Command),
    /// The button that opens the label picker.
    Labels,
    Web,
}

#[derive(Debug, Clone)]
struct Span {
    text: String,
    style: Style,
    target: Option<Target>,
}

#[derive(Debug, Clone, Default)]
struct Line {
    message: Option<usize>,
    /// The line that names a message.
    header: bool,
    spans: Vec<Span>,
    /// Drawn at the right edge.
    date: Option<i64>,
    /// Drawn after the spans, in full.
    full_date: Option<i64>,
}

/// An attachment as the screen numbers it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Shown {
    pub message: u64,
    pub entry: StoredAttachment,
}

/// What the box over the screen is about.
#[derive(Debug, Clone)]
enum Question {
    /// Open this link?
    Link(Link),
    /// This attachment is not opened here. Gmail instead?
    Refused { name: String, why: &'static str },
}

/// Why a risky type is not opened.
const RISKY: &str = "This type of file could harm your computer, so it is not opened here.";
/// Why a file whose bytes do not fit its name is not opened.
const NOT_AS_NAMED: &str = "This file is not what its name says, so it is not opened.";

/// What picking an attachment asks the program to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileChoice {
    /// Already saved: open it.
    Open {
        message: u64,
        section: String,
    },
    Download {
        message: u64,
        section: String,
    },
    /// The warning is on screen.
    Refused,
    TooSmall,
    Missing,
}

/// A size in words: `12 KB`, `1.2 MB`.
fn size_words(bytes: u64) -> String {
    match bytes {
        0..1_000 => format!("{bytes} B"),
        1_000..1_000_000 => format!("{} KB", bytes / 1_000),
        _ => format!("{}.{} MB", bytes / 1_000_000, bytes % 1_000_000 / 100_000),
    }
}

/// The exact size once saved, a guess from the encoded size before.
fn size_of(entry: &StoredAttachment) -> String {
    if let Some(size) = entry.size {
        return size_words(size);
    }
    let octets = u64::from(entry.file.octets);
    // Base64 lines hold 57 bytes in every 78 sent.
    let guess = match entry.file.transfer {
        Transfer::Base64 => octets * 57 / 78,
        _ => octets,
    };
    format!("about {}", size_words(guess))
}

/// The web address of a conversation in Gmail. That this opens the right
/// conversation and account is a guess (see `docs/manual-checks.md`).
pub fn web_url(address: &str, gm_thrid: u64) -> String {
    let mut url = url::Url::parse("https://mail.google.com/mail/").expect("a fixed address");
    url.query_pairs_mut().append_pair("authuser", address);
    url.set_fragment(Some(&format!("all/{gm_thrid:x}")));
    url.to_string()
}

/// The address of a conversation in Gmail's Trash on the web.
pub fn trash_url(address: &str, gm_thrid: u64) -> String {
    let mut url = url::Url::parse("https://mail.google.com/mail/").expect("a fixed address");
    url.query_pairs_mut().append_pair("authuser", address);
    url.set_fragment(Some(&format!("trash/{gm_thrid:x}")));
    url.to_string()
}

pub struct Reader {
    pub gm_thrid: u64,
    /// The mail is from Trash: it is in memory only, and only a restore can
    /// be asked for.
    trash: bool,
    subject: String,
    own_address: String,
    heads: Vec<MessageHead>,
    open: HashSet<u64>,
    plain: HashSet<u64>,
    unfolded: HashSet<u64>,
    docs: HashMap<(u64, bool), Rc<Doc>>,
    lines: Vec<Line>,
    links: Vec<Link>,
    /// The message `o`, `v` and `t` act on.
    current: usize,
    scroll: usize,
    width: usize,
    height: usize,
    /// The link or attachment number being typed.
    typed: String,
    /// The number is of an attachment (`a` was pressed).
    typing_file: bool,
    confirm: Option<(Question, Instant)>,
    files: Vec<Shown>,
    /// Messages whose pictures in the text are listed.
    pictures: HashSet<u64>,
    /// Messages whose attachment names were asked for, and those to ask for.
    asked: HashSet<u64>,
    wanted: Vec<u64>,
    no_names: HashSet<u64>,
    /// Gmail was asked and has answered.
    listed: HashSet<u64>,
    /// The download under way: message, part, percent.
    progress: Option<(u64, String, u64)>,
}

impl Reader {
    /// Opens a conversation with its newest message expanded. `None` when it
    /// has no saved mail.
    pub fn open(
        gm_thrid: u64,
        subject: &str,
        own_address: &str,
        size: (usize, usize),
        src: &dyn RowSource,
    ) -> Result<Option<Self>, StoreError> {
        let heads = src.conversation(gm_thrid)?;
        let Some(newest) = heads.last().map(|h| h.gm_msgid) else {
            return Ok(None);
        };
        let mut reader = Self {
            gm_thrid,
            trash: src.is_trash(),
            subject: subject.to_string(),
            own_address: own_address.to_string(),
            current: heads.len() - 1,
            heads,
            open: HashSet::from([newest]),
            plain: HashSet::new(),
            unfolded: HashSet::new(),
            docs: HashMap::new(),
            lines: Vec::new(),
            links: Vec::new(),
            scroll: 0,
            width: size.0,
            height: size.1,
            typed: String::new(),
            typing_file: false,
            confirm: None,
            files: Vec::new(),
            pictures: HashSet::new(),
            asked: HashSet::new(),
            wanted: Vec::new(),
            no_names: HashSet::new(),
            listed: HashSet::new(),
            progress: None,
        };
        reader.lay_out(src)?;
        let header = reader.header_line(reader.current);
        if header >= reader.height / 2 {
            reader.scroll = header.saturating_sub(1);
            reader.clamp();
        }
        Ok(Some(reader))
    }

    /// The messages that opening this conversation reads: the unread ones and
    /// the newest.
    pub(super) fn opened(&self) -> Vec<u64> {
        let mail: Vec<&MessageHead> = self.heads.iter().filter(|h| !is_draft(h)).collect();
        let newest = mail.last().map(|h| h.gm_msgid);
        mail.iter()
            .filter(|h| h.flags & flag::SEEN == 0 || Some(h.gm_msgid) == newest)
            .map(|h| h.gm_msgid)
            .collect()
    }

    pub fn resize(&mut self, size: (usize, usize), src: &dyn RowSource) -> Result<(), StoreError> {
        if size != (self.width, self.height) {
            let anchor = self.anchor();
            (self.width, self.height) = size;
            self.lay_out(src)?;
            self.go_back_to(anchor);
            // A question that no longer fits is withdrawn.
            if self.confirm.as_ref().is_some_and(|(q, _)| !self.fits(q)) {
                self.confirm = None;
            }
        }
        Ok(())
    }

    /// Reads the conversation again after sync changed the database, keeping
    /// what is open and where the screen is. `false`: nothing is left of it.
    pub fn reload(&mut self, src: &dyn RowSource) -> Result<bool, StoreError> {
        let heads = src.conversation(self.gm_thrid)?;
        if heads.is_empty() {
            return Ok(false);
        }
        let anchor = self.anchor();
        let current = self.heads.get(self.current).map(|h| h.gm_msgid);
        for new in &heads {
            let old = self.heads.iter().find(|h| h.gm_msgid == new.gm_msgid);
            if old.is_some_and(|o| o.body_state != new.body_state) {
                self.docs.retain(|(id, _), _| *id != new.gm_msgid);
            }
        }
        self.heads = heads;
        self.current = current
            .and_then(|id| self.heads.iter().position(|h| h.gm_msgid == id))
            .unwrap_or(self.current.min(self.heads.len() - 1));
        self.lay_out(src)?;
        self.go_back_to(anchor);
        Ok(true)
    }

    /// The message at the top of the screen and how far into it.
    fn anchor(&self) -> (Option<u64>, usize) {
        match self.lines.get(self.scroll).and_then(|l| l.message) {
            Some(i) => (
                Some(self.heads[i].gm_msgid),
                self.scroll - self.header_line(i).min(self.scroll),
            ),
            None => (None, self.scroll),
        }
    }

    fn go_back_to(&mut self, (message, offset): (Option<u64>, usize)) {
        let at = message.and_then(|id| self.heads.iter().position(|h| h.gm_msgid == id));
        self.scroll = match at {
            Some(i) => self.header_line(i) + offset,
            None => offset,
        };
        self.clamp();
    }

    fn header_line(&self, message: usize) -> usize {
        self.lines
            .iter()
            .position(|l| l.header && l.message == Some(message))
            .unwrap_or(0)
    }

    fn clamp(&mut self) {
        self.scroll = self
            .scroll
            .min(self.lines.len().saturating_sub(self.height.max(1)));
    }

    fn document(&mut self, message: usize, src: &dyn RowSource) -> Result<Rc<Doc>, StoreError> {
        let id = self.heads[message].gm_msgid;
        let plain = self.plain.contains(&id);
        if let Some(doc) = self.docs.get(&(id, plain)) {
            return Ok(doc.clone());
        }
        let body = src.body(id)?;
        let text = !body.text.trim().is_empty();
        let html = !body.html.trim().is_empty();
        let doc = Rc::new(if html && (!plain || !text) {
            render::html_to_doc(&body.html)
        } else if !plain && render::looks_like_html(&body.text) {
            render::html_to_doc(&body.text)
        } else {
            render::text_to_doc(&body.text)
        });
        self.docs.insert((id, plain), doc.clone());
        Ok(doc)
    }

    fn lay_out(&mut self, src: &dyn RowSource) -> Result<(), StoreError> {
        let cols = self.width.saturating_sub(1).max(4);
        let mut lines = Vec::new();
        let mut links = Vec::new();

        let subject = display_clean(&self.subject);
        let subject = match subject.trim() {
            "" => "(no subject)",
            s => s,
        };
        let marked = self.heads.iter().any(|h| h.marker);
        let subject = if marked {
            format!("! {subject}")
        } else {
            subject.to_string()
        };
        let mut files = Vec::new();
        text_lines(&mut lines, &subject, BOLD, cols, None, "");
        button_lines(&mut lines, cols, self.trash);
        lines.push(Line::default());

        for i in 0..self.heads.len() {
            if !self.open.contains(&self.heads[i].gm_msgid) {
                lines.push(self.closed_line(i, cols));
                continue;
            }
            let doc = self.document(i, src)?;
            let (id, count) = (self.heads[i].gm_msgid, self.heads[i].attachments);
            let list = if count > 0 {
                src.attachments(id)?
            } else {
                Vec::new()
            };
            // Mail from Trash is never looked up in the database.
            if count > 0 && list.is_empty() && !self.trash && self.asked.insert(id) {
                self.wanted.push(id);
            }
            self.open_lines(i, &doc, &list, cols, &mut lines, &mut links, &mut files);
        }
        self.files = files;
        self.lines = lines;
        if self.links != links {
            self.typed.clear();
        }
        self.links = links;
        self.clamp();
        Ok(())
    }

    fn closed_line(&self, i: usize, cols: usize) -> Line {
        let head = &self.heads[i];
        let sender = cut(&sender_name(&head.from, &self.own_address), 20);
        let mut text = format!("▸ {sender}");
        if is_draft(head) {
            text.push_str(" (Draft)");
        }
        // Room is left for the date at the right edge.
        let room = cols.saturating_sub(11);
        let preview = squeeze(&display_clean(&head.preview));
        let mut spans = vec![Span {
            text: cut(&text, room),
            style: Style::default(),
            target: Some(Target::Message(i)),
        }];
        let left = room.saturating_sub(width(&text) + 2);
        if left > 4 && !preview.is_empty() {
            spans.push(Span {
                text: format!("  {}", cut(&preview, left)),
                style: DIM,
                target: Some(Target::Message(i)),
            });
        }
        Line {
            message: Some(i),
            header: true,
            spans,
            date: Some(head.date),
            full_date: None,
        }
    }

    /// The attachments of one message: the files, then one folded line for
    /// the pictures that belong inside its text.
    fn file_lines(
        &self,
        i: usize,
        list: &[StoredAttachment],
        cols: usize,
        lines: &mut Vec<Line>,
        files: &mut Vec<Shown>,
    ) {
        let message = self.heads[i].gm_msgid;
        let count = self.heads[i].attachments;
        let noun = |n: usize, one: &str| format!("{n} {one}{}", if n == 1 { "" } else { "s" });
        if list.is_empty() {
            if count > 0 {
                let why = if self.listed.contains(&message) || self.trash {
                    "see them in Gmail, w"
                } else if self.no_names.contains(&message) {
                    "names appear when online"
                } else {
                    "getting names..."
                };
                let text = format!("  {} ({why})", noun(count as usize, "attachment"));
                text_lines(lines, &text, DIM, cols, None, "  ");
            }
            return;
        }
        if self.trash {
            // Only the names: nothing in Trash is opened or saved.
            let text = format!("  {}:", noun(list.len(), "attachment"));
            text_lines(lines, &text, DIM, cols, None, "  ");
            for entry in list {
                let line = format!(
                    "    {} ({})",
                    shown_name(&entry.file.name, cols.saturating_sub(24).max(8)),
                    size_of(entry)
                );
                text_lines(lines, &line, DIM, cols, None, "      ");
            }
            return;
        }
        let (inline, real): (Vec<_>, Vec<_>) = list.iter().partition(|e| e.file.inline);
        let mut entry_line = |entry: &StoredAttachment, lines: &mut Vec<Line>| {
            let number = files.len();
            let label = format!("  [a{}] ", number + 1);
            let mut note = size_of(entry);
            if let Some((id, section, percent)) = &self.progress
                && *id == message
                && *section == entry.file.section
            {
                note = format!("downloading {percent}%");
            }
            let note = format!("  ({note})");
            let room = cols.saturating_sub(width(&label) + width(&note)).max(8);
            let text = format!("{label}{}{note}", shown_name(&entry.file.name, room));
            text_lines(
                lines,
                &text,
                LINK,
                cols,
                Some(Target::File(number)),
                "       ",
            );
            files.push(Shown {
                message,
                entry: entry.clone(),
            });
        };
        if !real.is_empty() {
            let text = format!("  {}:", noun(real.len(), "attachment"));
            text_lines(lines, &text, DIM, cols, None, "  ");
            for entry in real {
                entry_line(entry, lines);
            }
        }
        if !inline.is_empty() {
            let open = self.pictures.contains(&message);
            let mark = if open { "▾" } else { "▸" };
            let text = format!("  {mark} {} in the text (i)", noun(inline.len(), "picture"));
            text_lines(lines, &text, DIM, cols, Some(Target::Pictures(i)), "  ");
            if open {
                for entry in inline {
                    entry_line(entry, lines);
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn open_lines(
        &self,
        i: usize,
        doc: &Doc,
        list: &[StoredAttachment],
        cols: usize,
        lines: &mut Vec<Line>,
        links: &mut Vec<Link>,
        files: &mut Vec<Shown>,
    ) {
        let head = &self.heads[i];
        let toggle = Some(Target::Message(i));
        let start = lines.len();
        // The name and the real address, both, wrapped and never cut.
        let from = clean_up_to(&head.from, HEADER_CHARS);
        let from = match from.trim() {
            "" => "(unknown sender)",
            f => f,
        };
        text_lines(lines, &format!("▾ From: {from}"), BOLD, cols, toggle, "  ");
        for (name, value) in [("To", &head.to), ("Cc", &head.cc)] {
            let value = clean_up_to(value, HEADER_CHARS);
            if !value.trim().is_empty() {
                let text = format!("  {name}: {}", value.trim());
                text_lines(lines, &text, Style::default(), cols, None, "  ");
            }
        }
        if head.date > 0 {
            lines.push(Line {
                spans: vec![plain_span("  Date: ", DIM)],
                full_date: Some(head.date),
                ..Line::default()
            });
        }
        if is_draft(head) {
            text_lines(lines, "  Draft (not sent)", DIM, cols, None, "  ");
        }
        self.file_lines(i, list, cols, lines, files);
        let notice = if head.body_state == body_state::LOADING {
            Some("Loading this message...")
        } else if head.body_state == body_state::NONE {
            Some("The text of this message is not saved.")
        } else if head.body_state == body_state::PARTLY {
            Some("Some of this message could not be read.")
        } else if doc.cut {
            Some("This message is too big or too complex to show in full.")
        } else {
            None
        };
        if let Some(notice) = notice {
            text_lines(lines, notice, BOLD, cols, None, "");
            if head.body_state != body_state::LOADING {
                text_lines(
                    lines,
                    "[ Open in Gmail (w) ]",
                    BUTTON,
                    cols,
                    Some(Target::Web),
                    "",
                );
            }
        }
        lines.push(Line::default());

        // The numbers of this message's links, by their index in the doc.
        let mut numbers: HashMap<usize, usize> = HashMap::new();
        let unfolded = self.unfolded.contains(&head.gm_msgid);
        let ranges = render::quoted_ranges(doc, head.reply);
        let mut at = 0;
        while at < doc.paras.len() {
            let folded = ranges.iter().find(|r| r.start == at);
            if let Some(range) = folded {
                let text = if unfolded {
                    "▾ hide quoted text".to_string()
                } else {
                    format!("▸ quoted text ({} lines)", range.len())
                };
                text_lines(lines, &text, DIM, cols, Some(Target::Quote(i)), "");
                if !unfolded {
                    at = range.end;
                    continue;
                }
            }
            let para = numbered(&doc.paras[at], doc, &mut numbers, links);
            for wrapped in render::wrap(&para, cols) {
                lines.push(Line {
                    spans: wrapped
                        .into_iter()
                        .map(|p| Span {
                            style: if p.link.is_some() {
                                LINK
                            } else {
                                Style::default()
                            },
                            target: p.link.map(Target::Link),
                            text: p.text,
                        })
                        .collect(),
                    ..Line::default()
                });
            }
            at += 1;
        }
        if doc.paras.is_empty() && head.body_state != body_state::NONE {
            text_lines(lines, "(no text)", DIM, cols, None, "");
        }

        let mut listed: Vec<usize> = numbers.values().copied().collect();
        listed.sort_unstable();
        if !listed.is_empty() {
            lines.push(Line::default());
        }
        for n in listed {
            let link = &links[n];
            let room = cols.saturating_sub(6).max(width(&link.site) + 9);
            let text = format!("[{}] {}", n + 1, render::short_url(link, room));
            text_lines(lines, &text, LINK, cols, Some(Target::Link(n)), "    ");
        }
        lines.push(Line::default());

        for line in &mut lines[start..] {
            line.message = Some(i);
        }
        lines[start].header = true;
    }

    // ---- what the keys and the mouse do ---------------------------------

    pub fn lines_shown(&self) -> usize {
        self.lines.len()
    }

    pub fn scroll(&self) -> usize {
        self.scroll
    }

    pub fn current(&self) -> usize {
        self.current
    }

    pub fn links(&self) -> &[Link] {
        &self.links
    }

    pub fn typed(&self) -> &str {
        &self.typed
    }

    /// The link being asked about.
    pub fn asking(&self) -> Option<&Link> {
        match &self.confirm {
            Some((Question::Link(link), _)) => Some(link),
            _ => None,
        }
    }

    /// Is any question on screen?
    pub fn is_asking(&self) -> bool {
        self.confirm.is_some()
    }

    /// The name in the warning about an attachment that is not opened.
    pub fn refused(&self) -> Option<&str> {
        match &self.confirm {
            Some((Question::Refused { name, .. }, _)) => Some(name),
            _ => None,
        }
    }

    pub fn files(&self) -> &[Shown] {
        &self.files
    }

    pub fn typing_file(&self) -> bool {
        self.typing_file
    }

    /// `a`: the number that follows is an attachment's.
    pub fn start_file(&mut self) {
        self.typed.clear();
        self.typing_file = true;
    }

    /// The messages whose attachment names have to be asked for.
    pub fn take_wanted(&mut self) -> Vec<u64> {
        std::mem::take(&mut self.wanted)
    }

    /// Draws again after attachments were listed or saved.
    pub fn files_changed(&mut self, src: &dyn RowSource) -> Result<(), StoreError> {
        self.relay(self.current, src)
    }

    /// The answer to the question about names is saved (it may be empty).
    pub fn names_listed(&mut self, message: u64, src: &dyn RowSource) -> Result<(), StoreError> {
        self.listed.insert(message);
        self.files_changed(src)
    }

    pub fn names_unavailable(
        &mut self,
        message: u64,
        src: &dyn RowSource,
    ) -> Result<(), StoreError> {
        self.no_names.insert(message);
        self.files_changed(src)
    }

    pub fn set_progress(
        &mut self,
        progress: Option<(u64, String, u64)>,
        src: &dyn RowSource,
    ) -> Result<(), StoreError> {
        if progress == self.progress {
            return Ok(());
        }
        self.progress = progress;
        self.files_changed(src)
    }

    pub fn toggle_pictures(
        &mut self,
        message: usize,
        src: &dyn RowSource,
    ) -> Result<(), StoreError> {
        let Some(id) = self.heads.get(message).map(|h| h.gm_msgid) else {
            return Ok(());
        };
        if !self.pictures.remove(&id) {
            self.pictures.insert(id);
        }
        self.current = message;
        self.relay(message, src)
    }

    /// Picks attachment `number`. A risky type gets the warning and is never
    /// downloaded.
    pub fn pick_file(&mut self, number: usize, now: Instant) -> FileChoice {
        self.typed.clear();
        self.typing_file = false;
        let Some(shown) = self.files.get(number) else {
            return FileChoice::Missing;
        };
        let file = &shown.entry.file;
        if safe_ending(&file.name, &file.mime).is_none() {
            let name = file.name.clone();
            return if self.warn(Question::Refused { name, why: RISKY }, now) {
                FileChoice::Refused
            } else {
                FileChoice::TooSmall
            };
        }
        let (message, section) = (shown.message, file.section.clone());
        if shown.entry.size.is_some() {
            FileChoice::Open { message, section }
        } else {
            FileChoice::Download { message, section }
        }
    }

    /// The warning for a saved file whose bytes do not fit its name.
    pub fn refuse_content(&mut self, name: &str, now: Instant) -> bool {
        let question = Question::Refused {
            name: name.to_string(),
            why: NOT_AS_NAMED,
        };
        self.warn(question, now)
    }

    fn warn(&mut self, question: Question, now: Instant) -> bool {
        let fits = self.fits(&question);
        if fits {
            self.confirm = Some((question, now));
        }
        fits
    }

    pub fn scroll_by(&mut self, delta: isize) {
        self.scroll = self.scroll.saturating_add_signed(delta);
        self.clamp();
        // The current message follows the screen once it has left it.
        let end = (self.scroll + self.height.max(1)).min(self.lines.len());
        let seen = &self.lines[self.scroll.min(end)..end];
        if !seen.iter().any(|l| l.message == Some(self.current))
            && let Some(first) = seen.iter().find_map(|l| l.message)
        {
            self.current = first;
        }
    }

    /// To the next (or previous) message, at the top of the screen.
    pub fn step(&mut self, forward: bool) {
        let next = if forward {
            (self.current + 1).min(self.heads.len() - 1)
        } else {
            self.current.saturating_sub(1)
        };
        self.current = next;
        self.scroll = self.header_line(next);
        self.clamp();
    }

    /// Keeps a message's header where it is while the layout around changes.
    fn relay(&mut self, message: usize, src: &dyn RowSource) -> Result<(), StoreError> {
        let before = self.header_line(message);
        let row = before.saturating_sub(self.scroll);
        self.lay_out(src)?;
        let after = self.header_line(message);
        self.scroll = after.saturating_sub(row);
        self.clamp();
        Ok(())
    }

    pub fn toggle(&mut self, message: usize, src: &dyn RowSource) -> Result<(), StoreError> {
        let Some(id) = self.heads.get(message).map(|h| h.gm_msgid) else {
            return Ok(());
        };
        if !self.open.remove(&id) {
            self.open.insert(id);
        }
        self.current = message;
        self.relay(message, src)
    }

    /// Opens the newest messages, or closes every one.
    pub fn open_all(&mut self, open: bool, src: &dyn RowSource) -> Result<bool, StoreError> {
        self.open.clear();
        if open {
            let newest = self.heads.iter().rev().take(OPEN_ALL);
            self.open = newest.map(|h| h.gm_msgid).collect();
        }
        self.relay(self.current, src)?;
        Ok(!open || self.heads.len() <= OPEN_ALL)
    }

    pub fn toggle_quote(&mut self, message: usize, src: &dyn RowSource) -> Result<(), StoreError> {
        let Some(id) = self.heads.get(message).map(|h| h.gm_msgid) else {
            return Ok(());
        };
        if !self.unfolded.remove(&id) {
            self.unfolded.insert(id);
        }
        self.current = message;
        self.relay(message, src)
    }

    /// Switches the current message between its HTML and plain versions.
    /// `false`: it has only one.
    pub fn switch_version(&mut self, src: &dyn RowSource) -> Result<bool, StoreError> {
        let Some(id) = self.heads.get(self.current).map(|h| h.gm_msgid) else {
            return Ok(false);
        };
        if !self.open.contains(&id) {
            return Ok(false);
        }
        let body = src.body(id)?;
        if body.text.trim().is_empty()
            || (body.html.trim().is_empty() && !render::looks_like_html(&body.text))
        {
            return Ok(false);
        }
        if !self.plain.remove(&id) {
            self.plain.insert(id);
        }
        self.relay(self.current, src)?;
        Ok(true)
    }

    pub fn type_digit(&mut self, digit: char) {
        if self.typed.len() < 5 {
            self.typed.push(digit);
        }
    }

    pub fn erase_digit(&mut self) {
        self.typed.pop();
    }

    /// The typed link number, forgetting it.
    pub fn take_typed(&mut self) -> Option<usize> {
        let typed = std::mem::take(&mut self.typed);
        self.typing_file = false;
        typed.parse().ok()
    }

    /// The question's text: what must be seen, then what may be cut (the
    /// link's whole address).
    fn question(question: &Question, cols: usize) -> (Vec<String>, Vec<String>) {
        let split = |text: &str| -> Vec<String> {
            let para = vec![Piece {
                text: text.to_string(),
                link: None,
            }];
            render::wrap(&para, cols)
                .into_iter()
                .map(|l| l.into_iter().map(|p| p.text).collect())
                .collect()
        };
        match question {
            Question::Link(link) => {
                let mut site = split("Open this link? It goes to:");
                site.extend(split(&link.site));
                (site, split(&link.url))
            }
            Question::Refused { name, why } => {
                // The name is cut so the ending shows.
                let mut text = split(&shown_name(name, cols.saturating_mul(2)));
                text.extend(split(why));
                (text, Vec::new())
            }
        }
    }

    /// Is there room to show all that must be seen?
    fn fits(&self, question: &Question) -> bool {
        let cols = self.width.min(usize::from(BOX_WIDTH)).saturating_sub(4);
        cols >= 16 && Self::question(question, cols).0.len() + 4 <= self.height
    }

    /// Asks before opening a link. `false`: the window is too small to show
    /// where it goes, so nothing is asked and nothing can be opened.
    pub fn ask(&mut self, number: usize, now: Instant) -> bool {
        self.typed.clear();
        let Some(link) = self.links.get(number).cloned() else {
            return false;
        };
        self.warn(Question::Link(link), now)
    }

    /// Enter on the question: the address to open, unless it is too soon.
    pub fn confirmed(&mut self, now: Instant) -> Option<String> {
        let (_, asked) = self.confirm.as_ref()?;
        if now.saturating_duration_since(*asked) < CONFIRM_DELAY {
            return None;
        }
        self.confirm.take().map(|(question, _)| match question {
            Question::Link(link) => link.url,
            Question::Refused { .. } => web_url(&self.own_address, self.gm_thrid),
        })
    }

    pub fn cancel(&mut self) {
        self.confirm = None;
        self.typed.clear();
        self.typing_file = false;
    }

    /// What is under a click, `column` and `row` counted from the corner.
    pub fn target_at(&self, column: usize, row: usize) -> Option<Target> {
        if row >= self.height {
            return None;
        }
        let line = self.lines.get(self.scroll + row)?;
        let mut x = 0;
        for span in &line.spans {
            x += width(&span.text);
            if column < x {
                return span.target;
            }
        }
        // The rest of a message's header line opens and closes it too.
        line.header
            .then(|| line.message.map(Target::Message))
            .flatten()
    }

    // ---- drawing --------------------------------------------------------

    pub fn render(&self, area: Rect, buf: &mut Buffer, now: i64, zone: Zone) {
        let right = usize::from(area.x) + usize::from(area.width);
        let shown = self.lines.iter().skip(self.scroll);
        for (y, line) in (area.y..area.y + area.height).zip(shown) {
            let base = if line.header && line.message == Some(self.current) {
                buf.set_style(Rect::new(area.x, y, area.width, 1), CURRENT);
                CURRENT
            } else {
                Style::default()
            };
            let mut x = usize::from(area.x);
            let mut draw = |x: &mut usize, text: &str, style: Style| {
                let room = right.saturating_sub(*x);
                if room > 0 {
                    buf.set_stringn(to_u16(*x), y, text, room, style);
                    *x += width(text);
                }
            };
            for span in &line.spans {
                let style = if base == CURRENT {
                    span.style.patch(CURRENT)
                } else {
                    span.style
                };
                draw(&mut x, &span.text, style);
            }
            if let Some(date) = line.full_date {
                draw(&mut x, &full_date(date, zone), DIM);
            }
            if let Some(date) = line.date {
                let date = format_date(date, now, false, zone);
                let mut at = right.saturating_sub(width(&date));
                if at >= x {
                    draw(&mut at, &date, base);
                }
            }
        }
    }

    /// The question about a link, over the screen.
    pub fn render_question(&self, area: Rect, buf: &mut Buffer) {
        let Some((question, _)) = &self.confirm else {
            return;
        };
        let w = area.width.min(BOX_WIDTH);
        let inner = usize::from(w.saturating_sub(4));
        let (mut text, mut url) = Self::question(question, inner);
        let answer = match question {
            Question::Link(_) => "Enter = open   Esc = cancel",
            Question::Refused { .. } => "Enter = open in Gmail   Esc = close",
        };
        // Two blank lines, the answer line and two edges go with the text.
        let room = usize::from(area.height).saturating_sub(text.len() + 5);
        if url.len() > room {
            url.truncate(room);
            if let Some(last) = url.last_mut() {
                *last = format!("{}…", cut(last, inner.saturating_sub(1)));
            }
        }
        if !url.is_empty() {
            text.push(String::new());
            text.extend(url);
        }
        text.push(String::new());
        text.push(answer.to_string());
        let h = to_u16(text.len() + 2).min(area.height);
        let x = area.x + (area.width - w) / 2;
        let y = area.y + (area.height - h) / 2;
        let style = Style::new().bg(Color::Black).fg(Color::White);
        for row in 0..h {
            buf.set_style(Rect::new(x, y + row, w, 1), style);
            let edge = row == 0 || row == h - 1;
            let fill = if edge { "-" } else { " " };
            let full = usize::from(w);
            buf.set_stringn(x, y + row, fill.repeat(full), full, style);
            let corner = if edge { "+" } else { "|" };
            buf.set_stringn(x, y + row, corner, 1, style);
            buf.set_stringn(x + w.saturating_sub(1), y + row, corner, 1, style);
            if !edge && let Some(line) = text.get(usize::from(row) - 1) {
                buf.set_stringn(x + 2, y + row, line, inner, style);
            }
        }
    }
}

pub(super) fn is_draft(head: &MessageHead) -> bool {
    head.flags & flag::DRAFT != 0
        || head
            .labels
            .lines()
            .any(|l| unescape(l.trim_matches('"')) == "\\Draft")
}

fn plain_span(text: &str, style: Style) -> Span {
    Span {
        text: text.to_string(),
        style,
        target: None,
    }
}

/// The buttons under the subject, on as many lines as they need.
fn button_lines(lines: &mut Vec<Line>, cols: usize, trash: bool) {
    let buttons = if trash {
        vec![
            ("[ Restore (m) ]", Target::Change(Command::Restore)),
            ("[ Open in Gmail (w) ]", Target::Web),
        ]
    } else {
        vec![
            ("[ Open in Gmail (w) ]", Target::Web),
            ("[ Archive (e) ]", Target::Change(Command::Archive)),
            ("[ Trash (#) ]", Target::Change(Command::Trash)),
            ("[ Unread (Shift+U) ]", Target::Change(Command::Unread)),
            ("[ Spam (!) ]", Target::Change(Command::Spam)),
            ("[ Labels (l) ]", Target::Labels),
        ]
    };
    let mut line = Line::default();
    let mut used = 0;
    for (text, target) in buttons {
        if used > 0 && used + 2 + width(text) > cols {
            lines.push(std::mem::take(&mut line));
            used = 0;
        }
        if used > 0 {
            line.spans.push(plain_span("  ", Style::default()));
            used += 2;
        }
        used += width(text);
        line.spans.push(Span {
            text: text.into(),
            style: BUTTON,
            target: Some(target),
        });
    }
    lines.push(line);
}

/// Adds `text`, wrapped, with every line after the first indented.
fn text_lines(
    lines: &mut Vec<Line>,
    text: &str,
    style: Style,
    cols: usize,
    target: Option<Target>,
    indent: &str,
) {
    let para = vec![Piece {
        text: text.to_string(),
        link: None,
    }];
    let room = cols.saturating_sub(indent.len()).max(4);
    for (n, wrapped) in render::wrap(&para, room).into_iter().enumerate() {
        let mut text: String = wrapped.into_iter().map(|p| p.text).collect();
        if n > 0 {
            text = format!("{indent}{}", text.trim_start());
        }
        lines.push(Line {
            spans: vec![Span {
                text,
                style,
                target,
            }],
            ..Line::default()
        });
    }
}

/// The line with ` [n]` after each link, and its pieces pointing at the
/// shown list of links.
fn numbered(
    para: &[Piece],
    doc: &Doc,
    numbers: &mut HashMap<usize, usize>,
    links: &mut Vec<Link>,
) -> Para {
    let mut out = Para::new();
    for (i, piece) in para.iter().enumerate() {
        let Some(in_doc) = piece.link else {
            out.push(piece.clone());
            continue;
        };
        let n = *numbers.entry(in_doc).or_insert_with(|| {
            links.push(doc.links[in_doc].clone());
            links.len() - 1
        });
        out.push(Piece {
            text: piece.text.clone(),
            link: Some(n),
        });
        if para.get(i + 1).and_then(|next| next.link) != piece.link {
            out.push(Piece {
                text: format!(" [{}]", n + 1),
                link: Some(n),
            });
        }
    }
    out
}

fn to_u16(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}
