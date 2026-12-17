//! The label picker and the box that says a label change could not be made
//! (step 14). The messages are fixed when the picker opens. Label names are
//! untrusted text and mail data: cleaned before showing, never logged.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::text::{cut, display_clean};
use crate::store::conversation::MessageHead;
use crate::store::labels::{Label, display_name, unescape};
use crate::store::queue::{Change, Failed};

const BOX: Style = Style::new().bg(Color::Black).fg(Color::White);
const CURSOR: Style = Style::new().bg(Color::Blue).fg(Color::White);
const APPLY: &str = "[ Apply ]";
const CANCEL: &str = "[ Cancel ]";

/// How many of the conversation's messages have a label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mark {
    All,
    Some,
    None,
}

#[derive(Debug, Clone)]
struct Item {
    name: String,
    shown: String,
    had: Mark,
    /// What the person ticked (`true`) or cleared; `None`: leave as it is.
    want: Option<bool>,
}

fn has(head: &MessageHead, name: &str) -> bool {
    head.labels.lines().any(|line| unescape(line) == name)
}

/// What a click in the picker hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Hit {
    /// Handled here, or nothing.
    Nothing,
    Apply,
    Cancel,
}

pub struct Picker {
    pub gm_thrid: u64,
    heads: Vec<MessageHead>,
    items: Vec<Item>,
    filter: String,
    /// A position among the filtered items.
    cursor: usize,
}

impl Picker {
    /// `None`: there is no label that can be given.
    pub fn new(gm_thrid: u64, heads: Vec<MessageHead>, labels: &[Label]) -> Option<Self> {
        let mut items: Vec<Item> = labels
            .iter()
            .filter(|l| l.selectable)
            .map(|l| {
                let with = heads.iter().filter(|h| has(h, &l.name)).count();
                let had = match with {
                    0 => Mark::None,
                    n if n == heads.len() => Mark::All,
                    _ => Mark::Some,
                };
                Item {
                    name: l.name.clone(),
                    shown: display_clean(&display_name(&l.name)).to_string(),
                    had,
                    want: None,
                }
            })
            .collect();
        items.sort_by_cached_key(|i| (i.shown.to_lowercase(), i.name.clone()));
        (!items.is_empty()).then(|| Self {
            gm_thrid,
            heads,
            items,
            filter: String::new(),
            cursor: 0,
        })
    }

    fn found(&self) -> Vec<usize> {
        let wanted = self.filter.to_lowercase();
        (0..self.items.len())
            .filter(|&i| self.items[i].shown.to_lowercase().contains(&wanted))
            .collect()
    }

    pub fn type_char(&mut self, c: char) {
        if !c.is_control() {
            self.filter.push(c);
            self.cursor = 0;
        }
    }

    pub fn erase(&mut self) {
        self.filter.pop();
        self.cursor = 0;
    }

    pub fn step(&mut self, down: bool) {
        let last = self.found().len().saturating_sub(1);
        self.cursor = if down {
            (self.cursor + 1).min(last)
        } else {
            self.cursor.saturating_sub(1)
        };
    }

    /// Ticks or clears the label under the cursor, and in the end leaves it
    /// as it was.
    pub fn toggle(&mut self) {
        let Some(&at) = self.found().get(self.cursor) else {
            return;
        };
        let item = &mut self.items[at];
        item.want = match (item.had, item.want) {
            (Mark::All, None) => Some(false),
            (Mark::None | Mark::Some, None) => Some(true),
            (Mark::Some, Some(true)) => Some(false),
            _ => None,
        };
    }

    /// Adds go to the messages without the label, removals to those with it.
    pub fn changes(&self) -> Vec<(Change, Vec<u64>)> {
        self.items
            .iter()
            .filter_map(|item| {
                let on = item.want?;
                let messages: Vec<u64> = self
                    .heads
                    .iter()
                    .filter(|h| has(h, &item.name) != on)
                    .map(|h| h.gm_msgid)
                    .collect();
                let name = item.name.clone();
                (!messages.is_empty()).then_some((Change::Label { name, on }, messages))
            })
            .collect()
    }

    /// The box, within the space above the status line.
    fn area(&self, width: u16, height: u16) -> Rect {
        let w = width.min(50);
        let wanted = u16::try_from(self.items.len() + 4).unwrap_or(u16::MAX);
        let h = wanted.min(height);
        Rect::new((width - w) / 2, (height - h) / 2, w, h)
    }

    /// The first filtered item on screen.
    fn top(&self, rows: usize) -> usize {
        (self.cursor + 1).saturating_sub(rows.max(1))
    }

    pub fn click(&mut self, column: u16, row: u16, width: u16, height: u16) -> Hit {
        let area = self.area(width, height);
        if area.height < 5 || column < area.x || column >= area.right() {
            return Hit::Nothing;
        }
        let Some(line) = row.checked_sub(area.y) else {
            return Hit::Nothing;
        };
        let rows = usize::from(area.height - 4);
        if line == area.height - 2 {
            let at = usize::from(column - area.x);
            if (2..2 + APPLY.len()).contains(&at) {
                return Hit::Apply;
            }
            let cancel = 2 + APPLY.len() + 2;
            if (cancel..cancel + CANCEL.len()).contains(&at) {
                return Hit::Cancel;
            }
        } else if line >= 2 && line < area.height - 2 {
            let at = self.top(rows) + usize::from(line - 2);
            if at < self.found().len() {
                self.cursor = at;
                self.toggle();
            }
        }
        Hit::Nothing
    }

    pub fn render(&self, screen: Rect, height: u16, buf: &mut Buffer) {
        let mut area = self.area(screen.width, height);
        if area.height < 5 || area.width < 20 {
            return;
        }
        area.x += screen.x;
        area.y += screen.y;
        frame(area, buf);
        put(area, 0, " Labels ", BOX, buf);
        put(area, 1, &format!("Find: {}", self.filter), BOX, buf);
        let found = self.found();
        let rows = usize::from(area.height - 4);
        let top = self.top(rows);
        for (line, (at, &i)) in (2u16..).zip(found.iter().enumerate().skip(top).take(rows)) {
            let item = &self.items[i];
            let tick = match (item.want, item.had) {
                (Some(true), _) | (None, Mark::All) => "[x]",
                (Some(false), _) | (None, Mark::None) => "[ ]",
                (None, Mark::Some) => "[-]",
            };
            let style = if at == self.cursor { CURSOR } else { BOX };
            put(area, line, &format!("{tick} {}", item.shown), style, buf);
        }
        if found.is_empty() {
            put(area, 2, "No label matches.", BOX, buf);
        }
        let buttons = format!("{APPLY}  {CANCEL}");
        put(
            area,
            area.height - 2,
            &buttons,
            BOX.add_modifier(Modifier::BOLD),
            buf,
        );
    }
}

fn frame(area: Rect, buf: &mut Buffer) {
    let w = usize::from(area.width);
    for row in 0..area.height {
        let y = area.y + row;
        buf.set_style(Rect::new(area.x, y, area.width, 1), BOX);
        let edge = row == 0 || row == area.height - 1;
        let fill = if edge { "-" } else { " " };
        buf.set_stringn(area.x, y, fill.repeat(w), w, BOX);
        let corner = if edge { "+" } else { "|" };
        buf.set_stringn(area.x, y, corner, 1, BOX);
        buf.set_stringn(area.right() - 1, y, corner, 1, BOX);
    }
}

fn put(area: Rect, line: u16, text: &str, style: Style, buf: &mut Buffer) {
    let inner = usize::from(area.width).saturating_sub(4);
    buf.set_stringn(area.x + 2, area.y + line, cut(text, inner), inner, style);
}

/// The error box for one label. It names the label.
pub fn render_failed(failed: &Failed, screen: Rect, height: u16, buf: &mut Buffer) {
    let n = failed.conversations;
    let s = if n == 1 { "" } else { "s" };
    let (title, lines) = if failed.restore {
        (
            " Restore error ",
            [
                format!("Could not restore {n} conversation{s}."),
                "Gmail no longer has the mail in Trash.".to_string(),
                "It may have been deleted for good.".to_string(),
                "Press Enter or Esc.".to_string(),
            ],
        )
    } else {
        let what = if failed.on {
            "added to"
        } else {
            "removed from"
        };
        (
            " Label error ",
            [
                format!("Not {what} {n} conversation{s}:"),
                format!("  {}", display_clean(&display_name(&failed.label))),
                "Gmail has no label of this name any more.".to_string(),
                "Press Enter or Esc.".to_string(),
            ],
        )
    };
    let w = screen.width.min(50);
    let h = height.min(6);
    if w < 6 || h < 3 {
        return;
    }
    let area = Rect::new(
        screen.x + (screen.width - w) / 2,
        screen.y + (height - h) / 2,
        w,
        h,
    );
    frame(area, buf);
    put(area, 0, title, BOX, buf);
    for (row, line) in (1..h - 1).zip(&lines) {
        put(area, row, line, BOX, buf);
    }
}
