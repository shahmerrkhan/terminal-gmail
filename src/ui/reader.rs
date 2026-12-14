//! An open conversation: what is expanded, where the screen is, the numbered
//! links and the question asked before one is opened, and the drawing of it.
//!
//! Nothing here sends anything to Gmail or changes the database, and nothing
//! opens a browser: it only says which address the person asked for. All mail
//! text is cleaned before it is drawn.

use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::app::RowSource;
use super::list::{Zone, format_date, full_date};
use super::text::{clean_up_to, cut, display_clean, sender_name, squeeze, width};
use crate::render::{self, Doc, Link, Para, Piece};
use crate::store::StoreError;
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

/// The web address of a conversation in Gmail. That this opens the right
/// conversation and account is a guess (see `docs/manual-checks.md`).
pub fn web_url(address: &str, gm_thrid: u64) -> String {
    let mut url = url::Url::parse("https://mail.google.com/mail/").expect("a fixed address");
    url.query_pairs_mut().append_pair("authuser", address);
    url.set_fragment(Some(&format!("all/{gm_thrid:x}")));
    url.to_string()
}

pub struct Reader {
    pub gm_thrid: u64,
    subject: String,
    own_address: String,
    heads: Vec<MessageHead>,
    open: HashSet<u64>,
    plain: HashSet<u64>,
    unfolded: HashSet<u64>,
    docs: HashMap<(u64, bool), Rc<Doc>>,
    lines: Vec<Line>,
    links: Vec<Link>,
    /// The message `o`, `v` and `z` act on.
    current: usize,
    scroll: usize,
    width: usize,
    height: usize,
    /// The link number being typed.
    typed: String,
    confirm: Option<(Link, Instant)>,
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
            confirm: None,
        };
        reader.lay_out(src)?;
        let header = reader.header_line(reader.current);
        if header >= reader.height / 2 {
            reader.scroll = header.saturating_sub(1);
            reader.clamp();
        }
        Ok(Some(reader))
    }

    pub fn resize(&mut self, size: (usize, usize), src: &dyn RowSource) -> Result<(), StoreError> {
        if size != (self.width, self.height) {
            let anchor = self.anchor();
            (self.width, self.height) = size;
            self.lay_out(src)?;
            self.go_back_to(anchor);
            // A question that no longer fits is withdrawn.
            if self.confirm.as_ref().is_some_and(|(l, _)| !self.fits(l)) {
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
        text_lines(&mut lines, subject, BOLD, cols, None, "");
        lines.push(Line {
            spans: vec![Span {
                text: "[ Open in Gmail (w) ]".into(),
                style: BUTTON,
                target: Some(Target::Web),
            }],
            ..Line::default()
        });
        lines.push(Line::default());

        for i in 0..self.heads.len() {
            if !self.open.contains(&self.heads[i].gm_msgid) {
                lines.push(self.closed_line(i, cols));
                continue;
            }
            let doc = self.document(i, src)?;
            self.open_lines(i, &doc, cols, &mut lines, &mut links);
        }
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

    fn open_lines(
        &self,
        i: usize,
        doc: &Doc,
        cols: usize,
        lines: &mut Vec<Line>,
        links: &mut Vec<Link>,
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
        if head.attachments > 0 {
            let noun = if head.attachments == 1 {
                "attachment"
            } else {
                "attachments"
            };
            let text = format!("  {} {noun}", head.attachments);
            text_lines(lines, &text, DIM, cols, None, "  ");
        }
        let notice = if head.body_state == body_state::NONE {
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
            text_lines(
                lines,
                "[ Open in Gmail (w) ]",
                BUTTON,
                cols,
                Some(Target::Web),
                "",
            );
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
        self.confirm.as_ref().map(|(link, _)| link)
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
        typed.parse().ok()
    }

    /// The question's text: where the link goes, then the whole address.
    fn question(link: &Link, cols: usize) -> (Vec<String>, Vec<String>) {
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
        let mut site = split("Open this link? It goes to:");
        site.extend(split(&link.site));
        (site, split(&link.url))
    }

    /// Is there room to show all of where a link goes?
    fn fits(&self, link: &Link) -> bool {
        let cols = self.width.min(usize::from(BOX_WIDTH)).saturating_sub(4);
        cols >= 16 && Self::question(link, cols).0.len() + 4 <= self.height
    }

    /// Asks before opening a link. `false`: the window is too small to show
    /// where it goes, so nothing is asked and nothing can be opened.
    pub fn ask(&mut self, number: usize, now: Instant) -> bool {
        self.typed.clear();
        let Some(link) = self.links.get(number).cloned() else {
            return false;
        };
        if !self.fits(&link) {
            return false;
        }
        self.confirm = Some((link, now));
        true
    }

    /// Enter on the question: the address to open, unless it is too soon.
    pub fn confirmed(&mut self, now: Instant) -> Option<String> {
        let (_, asked) = self.confirm.as_ref()?;
        if now.saturating_duration_since(*asked) < CONFIRM_DELAY {
            return None;
        }
        self.confirm.take().map(|(link, _)| link.url)
    }

    pub fn cancel(&mut self) {
        self.confirm = None;
        self.typed.clear();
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
        let Some((link, _)) = &self.confirm else {
            return;
        };
        let w = area.width.min(BOX_WIDTH);
        let inner = usize::from(w.saturating_sub(4));
        let (mut text, mut url) = Self::question(link, inner);
        let answer = "Enter = open   Esc = cancel";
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

fn is_draft(head: &MessageHead) -> bool {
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
