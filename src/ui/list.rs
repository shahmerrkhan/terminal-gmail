//! Drawing the conversation list.
//!
//! Every piece of mail text goes through `text::display_clean` and
//! `text::cut` before it is drawn, so no row is ever wider than its column
//! and the date column always ends at the right edge.

use chrono::{Datelike, FixedOffset, Local, TimeZone, Timelike};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};

use super::app::App;
use super::status::status_text;
use super::text::{cut, display_clean, sender_name, squeeze, width};
use super::{sidebar, tabs};
use crate::store::threads::ThreadRow;

/// The smallest screen that gets a list; below it a short notice.
pub const MIN_WIDTH: u16 = 20;
pub const MIN_HEIGHT: u16 = 3;

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// The time zone dates are shown in.
#[derive(Debug, Clone, Copy)]
pub enum Zone {
    Local,
    Fixed(FixedOffset),
}

impl Zone {
    /// Year, month, day, hour, minute of a time.
    fn parts(self, unix: i64) -> Option<(i32, u32, u32, u32, u32)> {
        fn split<Tz: TimeZone>(zone: &Tz, unix: i64) -> Option<(i32, u32, u32, u32, u32)> {
            let t = zone.timestamp_opt(unix, 0).single()?;
            Some((t.year(), t.month(), t.day(), t.hour(), t.minute()))
        }
        match self {
            Self::Local => split(&Local, unix),
            Self::Fixed(offset) => split(&offset, unix),
        }
    }
}

/// `2026-12-11 14:05`. Empty when the date is not known.
pub fn full_date(unix: i64, zone: Zone) -> String {
    match zone.parts(unix) {
        Some((y, mo, d, h, mi)) if unix > 0 => {
            format!("{y:04}-{mo:02}-{d:02} {h:02}:{mi:02}")
        }
        _ => String::new(),
    }
}

/// `14:05` today, `Dec 11` this year, `2024-03-02` before. `short` never
/// shows a year. Empty when the date is not known.
pub fn format_date(unix: i64, now: i64, short: bool, zone: Zone) -> String {
    if unix <= 0 {
        return String::new();
    }
    let (Some((y, mo, d, h, mi)), Some((ny, nmo, nd, ..))) = (zone.parts(unix), zone.parts(now))
    else {
        return String::new();
    };
    if (y, mo, d) == (ny, nmo, nd) {
        format!("{h:02}:{mi:02}")
    } else if short || y == ny {
        format!("{} {d:02}", MONTHS[(mo as usize - 1) % 12])
    } else {
        format!("{y:04}-{mo:02}-{d:02}")
    }
}

/// How wide each column is for a screen of this width.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Columns {
    pub star: usize,
    /// 0: no senders column.
    pub senders: usize,
    pub date: usize,
    pub preview: bool,
    pub short_date: bool,
}

impl Columns {
    pub fn for_width(width: usize) -> Self {
        match width {
            100.. => Self {
                star: 2,
                senders: 24,
                date: 10,
                preview: true,
                short_date: false,
            },
            60..=99 => Self {
                star: 2,
                senders: 18,
                date: 10,
                preview: false,
                short_date: false,
            },
            40..=59 => Self {
                star: 2,
                senders: 0,
                date: 10,
                preview: false,
                short_date: false,
            },
            _ => Self {
                star: 2,
                senders: 0,
                date: 6,
                preview: false,
                short_date: true,
            },
        }
    }

    fn subject(&self, width: usize) -> usize {
        let senders = if self.senders > 0 {
            self.senders + 1
        } else {
            0
        };
        width.saturating_sub(self.star + senders + 1 + self.date)
    }
}

const SELECTED: Style = Style::new().bg(Color::Blue).fg(Color::White);
const STAR: Style = Style::new().fg(Color::Yellow);

/// Draws the whole screen: the list, the status line and, if asked, the help.
pub fn render(app: &App, area: Rect, buf: &mut Buffer, now: i64, zone: Zone) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    if area.width < MIN_WIDTH || area.height < MIN_HEIGHT {
        buf.set_stringn(
            area.x,
            area.y,
            cut("Terminal too small", usize::from(area.width)),
            usize::from(area.width),
            Style::default(),
        );
        return;
    }
    let list_height = area.height - 1;
    if let Some(compose) = app.compose() {
        compose.render(Rect::new(area.x, area.y, area.width, list_height), buf);
        draw_status(
            app,
            Rect::new(area.x, area.y + list_height, area.width, 1),
            buf,
        );
        return;
    }
    if let Some(screen) = app.outbox_screen() {
        screen.render(Rect::new(area.x, area.y, area.width, list_height), buf, now);
        draw_status(
            app,
            Rect::new(area.x, area.y + list_height, area.width, 1),
            buf,
        );
        return;
    }
    let beside = app.sidebar_width().min(area.width);
    let body = Rect::new(area.x, area.y, area.width, list_height);
    if beside == 0 && app.sidebar_focused() {
        // A narrow screen: the sidebar is over the list while in use.
        sidebar::render(app, body, buf, false);
    } else {
        if beside > 0 {
            sidebar::render(
                app,
                Rect::new(area.x, area.y, beside, list_height),
                buf,
                true,
            );
        }
        let list = Rect::new(area.x + beside, area.y, area.width - beside, list_height);
        match app.reader() {
            Some(reader) => {
                reader.render(list, buf, now, zone);
                reader.render_question(list, buf);
            }
            None => draw_list(app, list, buf, now, zone),
        }
    }
    if app.help {
        let help: &[&str] = if app.reader().is_some() {
            &READER_HELP
        } else {
            &HELP
        };
        draw_help(help, area, list_height, buf);
    }
    if let Some(picker) = app.picker() {
        picker.render(area, list_height, buf);
    }
    if let Some(failed) = app.failed() {
        super::labels::render_failed(failed, area, list_height, buf);
    }
    draw_status(
        app,
        Rect::new(area.x, area.y + list_height, area.width, 1),
        buf,
    );
}

/// The tab line, the rows, or why there are none.
fn draw_list(app: &App, area: Rect, buf: &mut Buffer, now: i64, zone: Zone) {
    let mut top = area.y;
    if let Some((shown, current)) = app.tab_line() {
        tabs::render(shown, current, Rect::new(area.x, top, area.width, 1), buf);
        top += 1;
    }
    if let Some(bar) = app.search_bar() {
        draw_search_bar(app, bar, Rect::new(area.x, top, area.width, 1), buf);
        top += 1;
    }
    let cols = Columns::for_width(usize::from(area.width));
    for (y, index) in (top..area.y + area.height).zip(app.top()..app.total()) {
        let line = Rect::new(area.x, y, area.width, 1);
        draw_row(app, index, line, buf, cols, now, zone);
    }
    if let Some(message) = app.empty_message() {
        let room = usize::from(area.width).saturating_sub(4);
        buf.set_stringn(
            area.x + 2,
            top + 1,
            cut(&message, room),
            room,
            Style::new().add_modifier(Modifier::DIM),
        );
    }
}

/// The search bar: what is typed, and at the right the count, the time and
/// the notes.
fn draw_search_bar(app: &App, bar: &super::search::Bar, line: Rect, buf: &mut Buffer) {
    let width = usize::from(line.width);
    let info = super::search::info(app.total(), bar, app.search_partial());
    let info_width = info.chars().count().min(width / 2);
    let typed = format!(
        "/ {}{}",
        display_clean(&bar.text),
        if bar.focus == super::search::Focus::Bar {
            "_"
        } else {
            ""
        }
    );
    let room = width.saturating_sub(info_width + 3);
    // A long query shows its end, where the typing is.
    let skip = typed.chars().count().saturating_sub(room);
    let typed: String = typed.chars().skip(skip).collect();
    buf.set_stringn(
        line.x + 1,
        line.y,
        &typed,
        room,
        Style::new().add_modifier(Modifier::BOLD),
    );
    if info_width > 0 {
        let x = line.x + line.width - u16::try_from(info_width).unwrap_or(0) - 1;
        buf.set_stringn(
            x,
            line.y,
            cut(&info, info_width),
            info_width,
            Style::new().add_modifier(Modifier::DIM),
        );
    }
}

fn draw_status(app: &App, line: Rect, buf: &mut Buffer) {
    let style = Style::new().add_modifier(Modifier::REVERSED);
    buf.set_style(line, style);
    let text = match &app.hint {
        Some(hint) => hint.clone(),
        None => {
            let mut text = status_text(&app.status, app.error.as_deref());
            if let Some(reason) = app.focus_reason() {
                text = format!("{reason}  |  {text}");
            }
            let counts = app.unsent();
            if counts.unsent > 0 {
                text.push_str(&format!("  |  {} unsent (O)", counts.unsent));
            }
            if counts.held + counts.maybe_sent + counts.failed > 0 {
                text.push_str(&format!(
                    "  |  {} need your answer (O)",
                    counts.held + counts.maybe_sent + counts.failed
                ));
            }
            text
        }
    };
    let w = usize::from(line.width).saturating_sub(2);
    buf.set_stringn(line.x + 1, line.y, cut(&display_clean(&text), w), w, style);
}

fn draw_row(
    app: &App,
    index: usize,
    line: Rect,
    buf: &mut Buffer,
    cols: Columns,
    now: i64,
    zone: Zone,
) {
    let base = if index == app.selected() {
        SELECTED
    } else {
        Style::default()
    };
    buf.set_style(line, base);
    let Some(row) = app.row(index) else {
        return; // Not read yet: a blank line, never a wrong one.
    };
    let bold = if row.unread_count > 0 {
        Modifier::BOLD
    } else {
        Modifier::empty()
    };
    let text_style = base.add_modifier(bold);
    let total = usize::from(line.width);
    let mut x = usize::from(line.x);
    let y = line.y;

    if row.starred {
        buf.set_stringn(line.x, y, "*", 1, base.patch(STAR));
    }
    if row.marker {
        buf.set_stringn(line.x + 1, y, "!", 1, text_style);
    }
    x += cols.star;

    if cols.senders > 0 {
        let cell = senders_cell(row, &app.own_address, cols.senders);
        buf.set_stringn(to_u16(x), y, &cell, cols.senders, text_style);
        x += cols.senders + 1;
    }

    let room = cols.subject(total);
    let subject = display_clean(&row.subject);
    let subject = subject.trim();
    let subject = if subject.is_empty() {
        "(no subject)"
    } else {
        subject
    };
    let subject = cut(subject, room);
    let used = width(&subject);
    buf.set_stringn(to_u16(x), y, &subject, room, text_style);
    if cols.preview && room >= used + 6 {
        let preview = squeeze(&display_clean(&row.preview));
        if !preview.is_empty() {
            let left = room - used;
            let dim = base.add_modifier(Modifier::DIM);
            buf.set_stringn(to_u16(x + used), y, " - ", 3, dim);
            let shown = cut(&preview, left - 3);
            buf.set_stringn(to_u16(x + used + 3), y, &shown, left - 3, dim);
        }
    }

    let date = format_date(row.last_date, now, cols.short_date, zone);
    let date = cut(&date, cols.date);
    let date_x = usize::from(line.x) + total - width(&date);
    buf.set_stringn(to_u16(date_x), y, &date, cols.date, text_style);
}

fn senders_cell(row: &ThreadRow, own: &str, cell: usize) -> String {
    let mut names: Vec<String> = Vec::new();
    for raw in &row.senders {
        let name = sender_name(raw, own);
        if !names.iter().any(|n| n.eq_ignore_ascii_case(&name)) {
            names.push(name);
        }
    }
    if names.is_empty() {
        names.push("(unknown sender)".into());
    }
    let more = names.len() > 4;
    names.truncate(4);
    if more {
        names.push("…".into());
    }
    let joined = names.join(", ");
    let suffix = if row.msg_count > 1 {
        format!(" ({})", row.msg_count)
    } else {
        String::new()
    };
    if width(&suffix) + 4 > cell {
        return cut(&joined, cell);
    }
    let names = cut(&joined, cell - width(&suffix));
    format!("{names}{suffix}")
}

fn to_u16(n: usize) -> u16 {
    u16::try_from(n).unwrap_or(u16::MAX)
}

const HELP: [&str; 17] = [
    "Keys",
    "  j, Down       next conversation",
    "  k, Up         previous conversation",
    "  PgDn, PgUp    next, previous page",
    "  g, G          first, last conversation",
    "  Enter         open the conversation",
    "  e # ! s l  archive trash spam star label",
    "  I, U (Shift)  read, unread",
    "  z, m          undo, restore (Trash)",
    "  C R A F O  write, reply, reply all, forward, outbox",
    "  Tab, S-Tab    next, previous tab",
    "  f, h, l       focus view, sidebar, back",
    "  Esc, S        back to the Inbox, Settings (S: Shift)",
    "  /, r, ?, q    search, connect now, help, quit",
    "Mouse: the wheel scrolls, a click selects.",
    "Hold Shift to select text with the mouse.",
    "Press any key to close.",
];

const READER_HELP: [&str; 22] = [
    "Keys, reading",
    "  u, Esc        back to the list",
    "  j, k          older, newer conversation",
    "  n, p          next, previous message",
    "  o, Enter      open or close a message",
    "  ;, :          open all, close all",
    "  e # ! s l  archive trash spam star label",
    "  I, U, z, m  read, unread, undo, restore",
    "  R A F C O  reply, reply all, forward, write, outbox",
    "  Up, Down      scroll",
    "  Space, PgUp   next, previous screen",
    "  g, G          top, bottom",
    "  1-9, Enter    pick a link (asks first)",
    "  a, number     open an attachment",
    "  i             pictures in the text",
    "  t             show or hide quoted text",
    "  v             plain or formatted text",
    "  w             open in Gmail",
    "  /, r, ?, q    search, connect now, help, quit",
    "Mouse: the wheel scrolls, a click picks.",
    "Hold Shift to select text with the mouse.",
    "Press any key to close.",
];

fn draw_help(help: &[&str], area: Rect, list_height: u16, buf: &mut Buffer) {
    let w = area.width.min(46);
    let h = list_height.min(u16::try_from(help.len() + 2).unwrap_or(u16::MAX));
    if w < 6 || h < 3 {
        return;
    }
    let x = area.x + (area.width - w) / 2;
    let y = area.y + (list_height - h) / 2;
    let style = Style::new().bg(Color::Black).fg(Color::White);
    let inner = usize::from(w) - 4;
    for row in 0..h {
        let line = Rect::new(x, y + row, w, 1);
        buf.set_style(line, style);
        let edge = row == 0 || row == h - 1;
        let fill = if edge { "-" } else { " " };
        buf.set_stringn(
            x,
            y + row,
            fill.repeat(usize::from(w)),
            usize::from(w),
            style,
        );
        let corner = if edge { "+" } else { "|" };
        buf.set_stringn(x, y + row, corner, 1, style);
        buf.set_stringn(x + w - 1, y + row, corner, 1, style);
        if !edge && let Some(text) = help.get(usize::from(row) - 1) {
            buf.set_stringn(x + 2, y + row, cut(text, inner), inner, style);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::runner::SyncStatus;
    use crate::ui::app::tests::{Fake, app, key, row};
    use crossterm::event::KeyCode;
    use unicode_width::UnicodeWidthStr;

    /// 2026-12-11 14:30:00 UTC.
    const NOW: i64 = 1_796_999_400;
    const UTC: Zone = Zone::Fixed(FixedOffset::east_opt(0).unwrap());

    pub fn screen(buf: &Buffer) -> Vec<String> {
        let area = buf.area;
        (0..area.height)
            .map(|y| {
                let mut line = String::new();
                let mut skip = 0;
                for x in 0..area.width {
                    if skip > 0 {
                        skip -= 1;
                        continue;
                    }
                    let symbol = buf[(x, y)].symbol();
                    skip = UnicodeWidthStr::width(symbol).saturating_sub(1);
                    line.push_str(symbol);
                }
                line.trim_end().to_string()
            })
            .collect()
    }

    fn draw(app: &App, width: u16, height: u16) -> Buffer {
        let area = Rect::new(0, 0, width, height);
        let mut buf = Buffer::empty(area);
        render(app, area, &mut buf, NOW, UTC);
        buf
    }

    fn rows_app(rows: Vec<ThreadRow>, height: u16) -> (App, Fake) {
        let src = Fake::new(0);
        *src.rows.borrow_mut() = rows;
        let mut app = App::new("me@example.test", true);
        app.set_status(SyncStatus::UpToDate);
        app.refresh(&src);
        app.resize(height, &src);
        (app, src)
    }

    fn sample(id: u64, date: i64, subject: &str, from: &str) -> ThreadRow {
        ThreadRow {
            subject: subject.into(),
            senders: vec![from.into()],
            ..row(id, date)
        }
    }

    #[test]
    fn ui_date_formats() {
        let at = |h: u32, d: u32, mo: u32, y: i32| {
            chrono::Utc
                .with_ymd_and_hms(y, mo, d, h, 5, 0)
                .unwrap()
                .timestamp()
        };
        assert_eq!(format_date(at(9, 11, 12, 2026), NOW, false, UTC), "09:05");
        assert_eq!(format_date(at(9, 2, 3, 2026), NOW, false, UTC), "Mar 02");
        assert_eq!(
            format_date(at(9, 2, 3, 2024), NOW, false, UTC),
            "2024-03-02"
        );
        assert_eq!(format_date(at(9, 2, 3, 2024), NOW, true, UTC), "Mar 02");
        assert_eq!(format_date(0, NOW, false, UTC), "");
        assert_eq!(format_date(-5, NOW, false, UTC), "");
        let east = Zone::Fixed(FixedOffset::east_opt(5 * 3600).unwrap());
        assert_eq!(format_date(at(22, 10, 12, 2026), NOW, false, east), "03:05");
    }

    #[test]
    fn ui_render_wide_screen_shows_every_column() {
        let mut first = sample(
            1,
            NOW - 600,
            "Quarterly numbers",
            "Ayesha Khan <a@example.test>",
        );
        first.unread_count = 1;
        first.preview = "Please find the attached   figures".into();
        first.msg_count = 3;
        first.senders.push("Bilal <b@example.test>".into());
        let mut second = sample(2, 1_700_000_000, "Old thread", "me@example.test");
        second.starred = true;
        let (app, _src) = rows_app(vec![first, second], 6);
        let lines = screen(&draw(&app, 100, 6));
        assert_eq!(lines.len(), 6);
        let expected = [
            "  Ayesha Khan, Bilal (3)   Quarterly numbers - Please find the attached figures                14:20",
            "* me                       Old thread                                                     2023-11-14",
        ];
        assert_eq!(lines[0], expected[0]);
        assert_eq!(lines[1], expected[1]);
        assert_eq!(lines[5], " Up to date");
    }

    #[test]
    fn ui_render_normal_screen_drops_the_preview() {
        let mut first = sample(
            1,
            NOW - 600,
            "Quarterly numbers",
            "Ayesha Khan <a@example.test>",
        );
        first.preview = "hidden".into();
        let (app, _src) = rows_app(vec![first], 5);
        let lines = screen(&draw(&app, 80, 5));
        assert_eq!(
            lines[0],
            "  Ayesha Khan        Quarterly numbers                                     14:20"
        );
        assert!(!lines.iter().any(|l| l.contains("hidden")));
    }

    #[test]
    fn ui_render_narrow_screens_drop_columns() {
        let first = sample(
            1,
            NOW - 600,
            "Quarterly numbers for the whole year",
            "Ayesha <a@example.test>",
        );
        let (app, _src) = rows_app(vec![first], 4);
        let lines = screen(&draw(&app, 50, 4));
        assert_eq!(
            lines[0],
            "  Quarterly numbers for the whole year       14:20"
        );
        let lines = screen(&draw(&app, 30, 4));
        assert_eq!(lines[0], "  Quarterly numbers fo…  14:20");
        assert_eq!(lines[0].chars().count(), 30);
    }

    #[test]
    fn ui_render_too_small_never_panics() {
        let first = sample(1, NOW, "Hello", "A <a@example.test>");
        let (app, _src) = rows_app(vec![first], 10);
        for (w, h) in [
            (0, 0),
            (1, 1),
            (0, 10),
            (10, 0),
            (19, 24),
            (20, 2),
            (20, 3),
            (5, 5),
        ] {
            let buf = draw(&app, w, h);
            if w > 0 && h > 0 && (w < MIN_WIDTH || h < MIN_HEIGHT) {
                let first_line = &screen(&buf)[0];
                assert!(
                    first_line.starts_with("Term") || first_line == "…",
                    "{w}x{h}: {first_line}"
                );
            }
        }
        let lines = screen(&draw(&app, 20, 3));
        assert_eq!(lines.len(), 3);
        assert!(lines[0].contains("Hello"));
    }

    #[test]
    fn ui_render_status_lines() {
        let (mut app, _src) = rows_app(vec![sample(1, NOW, "Hello", "A <a@example.test>")], 5);
        app.set_status(SyncStatus::Offline { retry_in: Some(30) });
        let lines = screen(&draw(&app, 80, 5));
        assert!(
            lines[4].starts_with(" Offline. Showing saved mail. Trying again"),
            "{}",
            lines[4]
        );
        app.set_status(SyncStatus::Saving {
            done: 4_200,
            total: 20_000,
            skipped: 0,
        });
        assert_eq!(
            screen(&draw(&app, 80, 5))[4],
            " Saved 4,200 of 20,000 messages"
        );
        app.set_status(SyncStatus::Error(
            "Gmail did not accept that address and app password.".into(),
        ));
        assert_eq!(
            screen(&draw(&app, 80, 5))[4],
            " Gmail did not accept that address and app password."
        );
        app.error = Some("Could not read the mail list.".into());
        assert_eq!(
            screen(&draw(&app, 80, 5))[4],
            " Could not read the mail list."
        );
        app.error = None;
        app.hint = Some("Opening in your browser...".into());
        assert_eq!(screen(&draw(&app, 80, 5))[4], " Opening in your browser...");
    }

    #[test]
    fn ui_render_the_bar_leaves_trying_to_connect_once_connected() {
        let src = Fake::new(3);
        let mut app = app(&src, 10);
        let line = |app: &App| screen(&draw(app, 80, 10))[9].trim().to_string();
        app.set_status(SyncStatus::Offline { retry_in: Some(60) });
        app.show_retry_hint();
        assert_eq!(line(&app), "Trying to connect...");
        app.set_status(SyncStatus::Starting);
        assert_eq!(line(&app), "Connecting to Gmail...");
        app.show_retry_hint();
        app.set_status(SyncStatus::UpToDate);
        assert_eq!(line(&app), "Up to date");
        // Pressing r while connected changes nothing.
        app.show_retry_hint();
        assert_eq!(line(&app), "Up to date");
    }

    #[test]
    fn ui_render_a_long_status_is_cut_to_the_width() {
        let (mut app, _src) = rows_app(vec![], 5);
        app.set_status(SyncStatus::Error("x".repeat(500)));
        let lines = screen(&draw(&app, 40, 5));
        assert_eq!(lines[4].chars().count(), 39);
        assert!(lines[4].ends_with('…'));
    }

    #[test]
    fn ui_render_empty_screens() {
        let (mut app, _src) = rows_app(vec![], 5);
        assert_eq!(screen(&draw(&app, 60, 5))[1], "  Your inbox is empty.");
        app.downloaded = false;
        app.set_status(SyncStatus::Starting);
        assert_eq!(screen(&draw(&app, 60, 5))[1], "  Downloading your mail...");
        app.set_status(SyncStatus::Offline { retry_in: None });
        assert_eq!(
            screen(&draw(&app, 60, 5))[1],
            "  Offline. Nothing is saved yet."
        );
    }

    #[test]
    fn ui_render_help_overlay() {
        let (mut app, src) = rows_app(vec![sample(1, NOW, "Hello", "A <a@example.test>")], 20);
        app.handle(key(KeyCode::Char('?')), std::time::Instant::now(), &src);
        let lines = screen(&draw(&app, 60, 20));
        assert!(lines.iter().any(|l| l.contains("j, Down")));
        assert!(lines.iter().any(|l| l.contains("Press any key to close.")));
        // On a small screen the help is cut, not crashed.
        let (mut small, src) = rows_app(vec![], 4);
        small.handle(key(KeyCode::Char('?')), std::time::Instant::now(), &src);
        let _ = draw(&small, 20, 4);
    }

    #[test]
    fn ui_render_unread_is_bold_and_the_selection_is_highlighted() {
        let mut unread = sample(2, NOW - 100, "Unread one", "A <a@example.test>");
        unread.unread_count = 1;
        let read = sample(1, NOW - 200, "Read one", "B <b@example.test>");
        let (app, _src) = rows_app(vec![unread, read], 5);
        let buf = draw(&app, 80, 5);
        let cell = |x: u16, y: u16| buf[(x, y)].style();
        // Row 0: selected and unread. Row 1: neither.
        assert!(cell(25, 0).add_modifier.contains(Modifier::BOLD));
        assert_eq!(cell(25, 0).bg, Some(Color::Blue));
        assert!(!cell(25, 1).add_modifier.contains(Modifier::BOLD));
        assert_ne!(cell(25, 1).bg, Some(Color::Blue));
        // The date of the unread row is bold too.
        assert!(cell(79, 0).add_modifier.contains(Modifier::BOLD));
    }

    #[test]
    fn ui_render_rows_without_subject_sender_or_date() {
        let bare = ThreadRow {
            subject: String::new(),
            senders: vec![],
            last_date: 0,
            partial: true,
            ..row(1, 0)
        };
        let (app, _src) = rows_app(vec![bare], 4);
        let lines = screen(&draw(&app, 80, 4));
        assert_eq!(lines[0], "  (unknown sender)   (no subject)");
    }

    #[test]
    fn ui_render_only_the_visible_rows_are_drawn_from_the_window() {
        let src = Fake::new(10_000);
        let mut a = app(&src, 6);
        for _ in 0..7 {
            a.handle(key(KeyCode::Char('j')), std::time::Instant::now(), &src);
        }
        let lines = screen(&draw(&a, 80, 6));
        assert!(lines[0].contains("subject 9997"), "{}", lines[0]);
        assert!(lines[4].contains("subject 9993"), "{}", lines[4]);
    }

    // ---- hostile and wide text -------------------------------------------

    fn hostile_subjects() -> Vec<String> {
        vec![
            "\x1b[2J\x1b[H pwned \x1b]0;title\x07 \u{9b}31m".into(),
            "invoice\u{202E}fdp.exe \u{2066}x\u{2069} \u{200B}\u{200F}\u{FEFF}".into(),
            "日本語のとても長い件名がここに入ります、列を壊してはいけません".into(),
            "😀😀😀 \u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}\u{200D}\u{1F466} \u{1F1F5}\u{1F1F0} \u{1F44B}\u{1F3FD}".into(),
            "Z\u{0301}\u{0302}\u{0303}\u{0304}\u{0305}\u{0306}\u{0307}a\u{0300}\u{0301}\u{0302}\u{0303}lgo".into(),
            "السلام عليكم، آپ کا اکاؤنٹ تصدیق کریں".into(),
            "abc \u{0627}\u{0633}\u{0644}\u{0627}\u{0645} def \u{05E9}\u{05DC}\u{05D5}\u{05DD} ghi".into(),
            "x".repeat(1_000_000),
            String::new(),
            "   \u{200B}  ".into(),
            "\u{3000}\u{3000}全角スペース".into(),
        ]
    }

    #[test]
    fn ui_text_every_row_stays_inside_its_columns_for_hostile_text() {
        for width_cols in [20u16, 33, 40, 59, 60, 80, 99, 100, 140] {
            for subject in hostile_subjects() {
                let mut r = sample(
                    1,
                    NOW - 100,
                    &subject,
                    &format!("{subject} <x@example.test>"),
                );
                r.preview = subject.clone();
                r.msg_count = 12;
                r.senders.push(format!("\"{subject}\" <y@example.test>"));
                let (app, _src) = rows_app(vec![r], 4);
                let buf = draw(&app, width_cols, 4);
                let lines = screen(&buf);
                for line in &lines {
                    assert!(
                        width(line) <= usize::from(width_cols),
                        "width {width_cols}: {line:?}"
                    );
                }
                // The date is where it always is: the right edge.
                let date = "14:28";
                let row0 = &lines[0];
                assert!(
                    row0.ends_with(date),
                    "width {width_cols}, subject {subject:.30?}: {row0:?}"
                );
                assert_eq!(
                    width(row0),
                    usize::from(width_cols),
                    "the date column must end at the right edge: {row0:?}"
                );
                // No control or direction character reaches the screen.
                for line in &lines {
                    assert!(
                        !line.chars().any(|c| c.is_control()
                            || matches!(c, '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}'
                                | '\u{200B}'..='\u{200F}' | '\u{FEFF}' | '\u{061C}')),
                        "{line:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn ui_text_the_date_column_is_aligned_on_every_row() {
        let rows: Vec<ThreadRow> = hostile_subjects()
            .into_iter()
            .enumerate()
            .map(|(i, s)| {
                sample(
                    i as u64 + 1,
                    NOW - 100 * (i as i64 + 1),
                    &s,
                    &format!("{s} <a@example.test>"),
                )
            })
            .collect();
        let (app, _src) = rows_app(rows, 14);
        for w in [40u16, 80, 120] {
            let lines = screen(&draw(&app, w, 14));
            for line in &lines[..11] {
                assert_eq!(width(line), usize::from(w), "{line:?}");
            }
        }
    }

    #[test]
    fn ui_text_a_hostile_row_writes_no_control_bytes_to_the_terminal() {
        use ratatui::backend::CrosstermBackend;
        use ratatui::{Terminal, TerminalOptions, Viewport};

        let mut subject = String::new();
        for s in hostile_subjects().iter().take(7) {
            subject.push_str(s);
        }
        let mut r = sample(
            1,
            NOW - 100,
            &subject,
            &format!("{subject} <x@example.test>"),
        );
        r.preview = subject.clone();
        let (app, _src) = rows_app(vec![r], 6);
        let mut out: Vec<u8> = Vec::new();
        {
            // A fixed area: a test has no real terminal to ask for its size.
            let mut terminal = Terminal::with_options(
                CrosstermBackend::new(&mut out),
                TerminalOptions {
                    viewport: Viewport::Fixed(Rect::new(0, 0, 80, 6)),
                },
            )
            .unwrap();
            terminal
                .draw(|f| render(&app, f.area(), f.buffer_mut(), NOW, UTC))
                .unwrap();
        }
        let text = String::from_utf8_lossy(&out);
        // Every escape sequence in the output is one our own drawing makes
        // (cursor moves and colours: ESC [ ...). None of the mail's escapes
        // (clear screen, window title, 8-bit CSI, bell) is there.
        assert!(!text.contains("\x1b]"), "an OSC sequence got through");
        assert!(!text.contains('\x07'));
        assert!(!text.contains('\u{9b}'));
        assert!(!text.contains("\x1b[2J"));
        assert!(text.contains("pwned"), "the drawing really happened");
    }
}
