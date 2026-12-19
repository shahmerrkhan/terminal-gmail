//! A small text editor for the compose screen (step 19): one line or many,
//! with a cursor counted in characters. Typed text is untrusted too: control
//! characters never get in (a tab is four spaces, a line break only in the
//! body). Drawing wraps long lines by display width and keeps the cursor in
//! view.

use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Modifier, Style};
use unicode_width::UnicodeWidthChar;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Editor {
    text: String,
    /// In characters, from the start of `text`.
    cursor: usize,
    many: bool,
}

impl Editor {
    pub fn line() -> Self {
        Self {
            many: false,
            ..Self::default()
        }
    }

    pub fn lines() -> Self {
        Self {
            many: true,
            ..Self::default()
        }
    }

    pub fn with_text(mut self, text: &str) -> Self {
        self.set(text);
        self.cursor = 0;
        self
    }

    pub fn text(&self) -> &str {
        &self.text
    }

    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
    }

    pub fn set(&mut self, text: &str) {
        self.text = text
            .chars()
            .filter(|c| !c.is_control() || (self.many && matches!(c, '\n' | '\t')))
            .collect();
        self.cursor = self.len();
    }

    fn len(&self) -> usize {
        self.text.chars().count()
    }

    fn byte(&self, chars: usize) -> usize {
        self.text
            .char_indices()
            .nth(chars)
            .map_or(self.text.len(), |(i, _)| i)
    }

    /// Types one character. `true` if the text changed.
    pub fn insert(&mut self, c: char) -> bool {
        let at = self.byte(self.cursor);
        match c {
            '\n' | '\r' if self.many => self.text.insert(at, '\n'),
            '\t' => {
                self.text.insert_str(at, "    ");
                self.cursor += 3;
            }
            c if c.is_control() => return false,
            c => self.text.insert(at, c),
        }
        self.cursor += 1;
        true
    }

    pub fn backspace(&mut self) -> bool {
        if self.cursor == 0 {
            return false;
        }
        let at = self.byte(self.cursor - 1);
        self.text.remove(at);
        self.cursor -= 1;
        true
    }

    pub fn delete(&mut self) -> bool {
        if self.cursor >= self.len() {
            return false;
        }
        let at = self.byte(self.cursor);
        self.text.remove(at);
        true
    }

    pub fn left(&mut self) {
        self.cursor = self.cursor.saturating_sub(1);
    }

    pub fn right(&mut self) {
        self.cursor = (self.cursor + 1).min(self.len());
    }

    /// (line, column) of the cursor, both in characters.
    fn position(&self) -> (usize, usize) {
        let before: Vec<char> = self.text.chars().take(self.cursor).collect();
        let line = before.iter().filter(|c| **c == '\n').count();
        let col = before.iter().rev().take_while(|c| **c != '\n').count();
        (line, col)
    }

    fn line_starts(&self) -> Vec<usize> {
        let mut starts = vec![0];
        for (i, c) in self.text.chars().enumerate() {
            if c == '\n' {
                starts.push(i + 1);
            }
        }
        starts
    }

    fn line_len(&self, line: usize) -> usize {
        let starts = self.line_starts();
        let start = starts[line];
        let end = starts.get(line + 1).map_or(self.len(), |n| n - 1);
        end - start
    }

    pub fn home(&mut self) {
        let (line, _) = self.position();
        self.cursor = self.line_starts()[line];
    }

    pub fn end(&mut self) {
        let (line, _) = self.position();
        self.cursor = self.line_starts()[line] + self.line_len(line);
    }

    pub fn up(&mut self) {
        let (line, col) = self.position();
        if line == 0 {
            self.cursor = 0;
            return;
        }
        let starts = self.line_starts();
        self.cursor = starts[line - 1] + col.min(self.line_len(line - 1));
    }

    pub fn down(&mut self) {
        let (line, col) = self.position();
        let starts = self.line_starts();
        if line + 1 >= starts.len() {
            self.cursor = self.len();
            return;
        }
        self.cursor = starts[line + 1] + col.min(self.line_len(line + 1));
    }

    /// Wraps the text for `cols` columns: for each screen row, the text on
    /// it and the character index where it starts. Also where the cursor is.
    fn wrapped(&self, cols: usize) -> (Vec<(usize, String)>, (usize, usize)) {
        let cols = cols.max(1);
        let mut rows: Vec<(usize, String)> = Vec::new();
        let mut cursor_at = (0, 0);
        let mut index = 0usize;
        for line in self.text.split('\n') {
            let mut row = String::new();
            let mut used = 0;
            let mut start = index;
            for c in line.chars() {
                let w = c.width().unwrap_or(0);
                if used + w > cols && !row.is_empty() {
                    rows.push((start, std::mem::take(&mut row)));
                    used = 0;
                    start = index;
                }
                if index == self.cursor {
                    cursor_at = (rows.len(), used);
                }
                row.push(c);
                used += w;
                index += 1;
            }
            if index == self.cursor {
                // At the end of the line; wrap if the cursor would fall off.
                if used >= cols && !row.is_empty() {
                    rows.push((start, std::mem::take(&mut row)));
                    cursor_at = (rows.len(), 0);
                    start = index;
                } else {
                    cursor_at = (rows.len(), used);
                }
            }
            rows.push((start, row));
            index += 1; // the line break
        }
        (rows, cursor_at)
    }

    /// Draws into `area`, scrolled so the cursor is visible. `scroll` is kept
    /// by the caller between frames.
    pub fn render(&self, area: Rect, buf: &mut Buffer, focused: bool, scroll: &mut usize) {
        if area.width == 0 || area.height == 0 {
            return;
        }
        let (rows, (cursor_row, cursor_col)) = self.wrapped(usize::from(area.width));
        let height = usize::from(area.height);
        if cursor_row < *scroll {
            *scroll = cursor_row;
        } else if cursor_row >= *scroll + height {
            *scroll = cursor_row + 1 - height;
        }
        for (y, (_, text)) in rows.iter().skip(*scroll).take(height).enumerate() {
            buf.set_stringn(
                area.x,
                area.y + y as u16,
                text,
                usize::from(area.width),
                Style::default(),
            );
        }
        if focused && cursor_row >= *scroll && cursor_row < *scroll + height {
            let x = area.x + (cursor_col as u16).min(area.width - 1);
            let y = area.y + (cursor_row - *scroll) as u16;
            let cell = &mut buf[(x, y)];
            cell.set_style(Style::default().add_modifier(Modifier::REVERSED));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn typed(editor: &mut Editor, text: &str) {
        for c in text.chars() {
            editor.insert(c);
        }
    }

    #[test]
    fn edit_typing_moving_and_deleting_work_in_characters() {
        let mut e = Editor::line();
        typed(&mut e, "سلام x");
        assert_eq!(e.text(), "سلام x");
        e.left();
        e.left();
        assert!(e.backspace());
        assert_eq!(e.text(), "سلاx".replace('x', "") + " x");
        assert!(e.delete());
        e.home();
        assert!(!e.backspace());
        e.end();
        assert!(!e.delete());
    }

    #[test]
    fn edit_control_characters_never_get_in_and_a_line_has_no_line_break() {
        let mut e = Editor::line();
        assert!(!e.insert('\u{1b}'));
        assert!(!e.insert('\0'));
        typed(&mut e, "a\nb");
        assert_eq!(e.text(), "ab", "the line break was dropped");
        let mut b = Editor::lines();
        typed(&mut b, "a\nb\u{7}");
        assert_eq!(b.text(), "a\nb");
        b.set("x\u{1b}[0m\ty");
        assert_eq!(b.text(), "x[0m\ty");
    }

    #[test]
    fn edit_a_tab_is_four_spaces() {
        let mut e = Editor::line();
        e.insert('\t');
        assert_eq!(e.text(), "    ");
        e.insert('x');
        assert_eq!(e.text(), "    x");
    }

    #[test]
    fn edit_up_and_down_keep_the_column_and_stop_at_the_ends() {
        let mut e = Editor::lines();
        e.set("abcd\nab\nabcdef");
        e.cursor = 3;
        e.down();
        assert_eq!(e.position(), (1, 2), "short line: column is cut");
        e.down();
        assert_eq!(e.position(), (2, 2));
        e.down();
        assert_eq!(e.cursor, e.len(), "down at the last line goes to the end");
        e.up();
        e.up();
        e.up();
        assert_eq!(e.cursor, 0);
        e.set("one\ntwo");
        e.cursor = 5;
        e.home();
        assert_eq!(e.position(), (1, 0));
        e.end();
        assert_eq!(e.position(), (1, 3));
    }

    #[test]
    fn edit_wrapping_cuts_by_display_width_and_finds_the_cursor() {
        let mut e = Editor::lines();
        e.set("abcdefghij\nxy");
        e.cursor = 4;
        let (rows, cursor) = e.wrapped(4);
        let shown: Vec<&str> = rows.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(shown, ["abcd", "efgh", "ij", "xy"]);
        assert_eq!(cursor, (1, 0));
        // Wide characters take two columns.
        e.set("日本語");
        let (rows, _) = e.wrapped(4);
        assert_eq!(rows.len(), 2);
    }

    #[test]
    fn edit_render_scrolls_to_keep_the_cursor_in_view_and_draws_it() {
        let mut e = Editor::lines();
        e.set(
            &(0..20)
                .map(|i| format!("line{i}"))
                .collect::<Vec<_>>()
                .join("\n"),
        );
        let area = Rect::new(0, 0, 10, 3);
        let mut buf = Buffer::empty(area);
        let mut scroll = 0;
        e.render(area, &mut buf, true, &mut scroll);
        assert_eq!(scroll, 17);
        let shown: String = (0..3)
            .map(|y| {
                (0..6)
                    .map(|x| buf[(x, y)].symbol().to_string())
                    .collect::<String>()
            })
            .collect::<Vec<_>>()
            .join("|");
        assert_eq!(shown, "line17|line18|line19");
    }
}
