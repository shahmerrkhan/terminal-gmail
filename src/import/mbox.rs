//! A streaming reader for mbox files (the format of a Google Takeout export).
//!
//! The file is read in small pieces and never held in memory: one message at
//! a time is cut out, and only its header block is kept. The body is counted
//! and thrown away, because the step 7b-0 check only compares headers.
//!
//! The file is untrusted. A line is read in pieces of at most [`MAX_LINE`]
//! bytes, so one endless line cannot fill the memory, and a header block is
//! cut off at [`MAX_HEADER_BYTES`]. Nothing here panics on odd input.

use std::io::{self, BufRead};

/// The most bytes read as one piece of a line.
pub const MAX_LINE: usize = 64 * 1024;

/// The most header bytes kept for one message. A larger header block is
/// marked [`MboxMessage::header_too_big`] and counted as unreadable.
pub const MAX_HEADER_BYTES: usize = 1024 * 1024;

/// The most bytes kept for one whole message when its body is wanted (step
/// 7b-1). A larger message is marked [`MboxMessage::raw_too_big`] and is not
/// saved from the file.
pub const MAX_MESSAGE_BYTES: usize = 50 * 1024 * 1024;

/// One message cut out of the file.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct MboxMessage {
    /// The header block, without the `From ` separator line and without the
    /// blank line that ends it. Cut off at [`MAX_HEADER_BYTES`].
    pub header: Vec<u8>,
    pub header_too_big: bool,
    /// The number in the separator line (`From 123...@xxx Mon Jan ...`), if
    /// it has one. Takeout writes a 19-digit number there.
    pub separator_number: Option<u64>,
    /// Bytes after the header block. Counted, never kept.
    pub body_bytes: u64,
    /// True for bytes found before the first separator line: not a message.
    pub stray_data: bool,
    /// Where this message's separator line starts, in bytes from the start of
    /// the file. Step 7b-1 reads the message again from here.
    pub offset: u64,
    /// The file ended inside this message: the last line has no line end, or
    /// the header block was never closed by a blank line. Such a message is
    /// never saved from the file.
    pub truncated: bool,
    /// The whole message after the separator line (header block, blank line,
    /// body). Only kept when the reader was made with [`MboxReader::keeping`].
    pub raw: Vec<u8>,
    /// The message is bigger than the cap given to `keeping`; `raw` is empty.
    pub raw_too_big: bool,
}

/// Reads the messages of an mbox one by one.
pub struct MboxReader<R: BufRead> {
    reader: R,
    chunk: Vec<u8>,
    /// The separator line that opens the next message, once it has been read.
    next_separator: Option<Option<u64>>,
    started: bool,
    finished: bool,
    /// Bytes read from the file so far.
    position: u64,
    /// Where the separator line that opens the next message starts.
    next_offset: u64,
    /// The most bytes of one message to keep whole. `None`: keep nothing but
    /// the header block.
    keep_cap: Option<usize>,
}

impl<R: BufRead> MboxReader<R> {
    pub fn new(reader: R) -> Self {
        Self {
            reader,
            chunk: Vec::new(),
            next_separator: None,
            started: false,
            finished: false,
            position: 0,
            next_offset: 0,
            keep_cap: None,
        }
    }

    /// How many bytes of the file have been read so far.
    pub fn bytes_read(&self) -> u64 {
        self.position
    }

    /// A reader that also keeps each message whole, up to `cap` bytes. For
    /// reading one message again at a known offset.
    pub fn keeping(reader: R, cap: usize) -> Self {
        let mut me = Self::new(reader);
        me.keep_cap = Some(cap);
        me
    }

    /// Reads up to one line (at most [`MAX_LINE`] bytes) into `self.chunk`.
    /// Returns whether the chunk ends a line. An empty chunk means the end of
    /// the file.
    fn read_chunk(&mut self) -> io::Result<bool> {
        self.chunk.clear();
        loop {
            let available = self.reader.fill_buf()?;
            if available.is_empty() {
                return Ok(false);
            }
            let room = MAX_LINE - self.chunk.len();
            let window = &available[..available.len().min(room)];
            if let Some(i) = window.iter().position(|&b| b == b'\n') {
                self.chunk.extend_from_slice(&window[..=i]);
                self.reader.consume(i + 1);
                self.position += (i + 1) as u64;
                return Ok(true);
            }
            let used = window.len();
            self.chunk.extend_from_slice(window);
            self.reader.consume(used);
            self.position += used as u64;
            if self.chunk.len() >= MAX_LINE {
                return Ok(false);
            }
        }
    }

    /// Reads up to the first separator line. Returns whether anything other
    /// than blank lines came before it.
    fn skip_to_first_separator(&mut self) -> io::Result<bool> {
        let mut stray = false;
        let mut at_start = true;
        loop {
            let line_start = self.position;
            let ends_line = self.read_chunk()?;
            if self.chunk.is_empty() {
                self.finished = true;
                return Ok(stray);
            }
            if at_start
                && ends_line
                && let Some(number) = separator(&self.chunk)
            {
                self.next_separator = Some(number);
                self.next_offset = line_start;
                return Ok(stray);
            }
            if !self.chunk.iter().all(u8::is_ascii_whitespace) {
                stray = true;
            }
            at_start = ends_line;
        }
    }

    fn next_message(&mut self) -> io::Result<Option<MboxMessage>> {
        if !self.started {
            self.started = true;
            if self.skip_to_first_separator()? {
                return Ok(Some(MboxMessage {
                    stray_data: true,
                    ..MboxMessage::default()
                }));
            }
        }
        let Some(number) = self.next_separator.take() else {
            return Ok(None);
        };
        let mut message = MboxMessage {
            separator_number: number,
            offset: self.next_offset,
            ..MboxMessage::default()
        };
        let mut in_header = true;
        let mut at_start = true;
        let mut last_ended_line = true;
        loop {
            let line_start = self.position;
            let ends_line = self.read_chunk()?;
            if self.chunk.is_empty() {
                self.finished = true;
                // The file ended inside the message.
                message.truncated = in_header || !last_ended_line;
                if !message.truncated {
                    drop_separator_break(&mut message.raw);
                }
                return Ok(Some(message));
            }
            if at_start
                && ends_line
                && let Some(number) = separator(&self.chunk)
            {
                self.next_separator = Some(number);
                self.next_offset = line_start;
                drop_separator_break(&mut message.raw);
                return Ok(Some(message));
            }
            last_ended_line = ends_line;
            if let Some(cap) = self.keep_cap
                && !message.raw_too_big
            {
                if message.raw.len() + self.chunk.len() > cap {
                    message.raw_too_big = true;
                    message.raw = Vec::new();
                } else {
                    message.raw.extend_from_slice(&self.chunk);
                }
            }
            if in_header {
                if at_start && ends_line && is_blank(&self.chunk) {
                    in_header = false;
                } else if message.header.len() + self.chunk.len() <= MAX_HEADER_BYTES {
                    message.header.extend_from_slice(&self.chunk);
                } else {
                    message.header_too_big = true;
                }
            } else {
                message.body_bytes += self.chunk.len() as u64;
            }
            at_start = ends_line;
        }
    }
}

impl<R: BufRead> Iterator for MboxReader<R> {
    type Item = io::Result<MboxMessage>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.finished && self.next_separator.is_none() {
            return None;
        }
        match self.next_message() {
            Ok(Some(message)) => Some(Ok(message)),
            Ok(None) => None,
            Err(error) => {
                self.finished = true;
                self.next_separator = None;
                Some(Err(error))
            }
        }
    }
}

/// The blank line before the next `From ` line (or at the end of the file)
/// separates messages; it is not part of the mail. Drops exactly one line
/// break, CRLF or LF, from the end of a kept message.
fn drop_separator_break(raw: &mut Vec<u8>) {
    if raw.ends_with(b"\r\n") {
        raw.truncate(raw.len() - 2);
    } else if raw.ends_with(b"\n") {
        raw.truncate(raw.len() - 1);
    }
}

fn is_blank(line: &[u8]) -> bool {
    matches!(line, b"\n" | b"\r\n")
}

const WEEKDAYS: [&[u8]; 7] = [b"Mon", b"Tue", b"Wed", b"Thu", b"Fri", b"Sat", b"Sun"];
const MONTHS: [&[u8]; 12] = [
    b"Jan", b"Feb", b"Mar", b"Apr", b"May", b"Jun", b"Jul", b"Aug", b"Sep", b"Oct", b"Nov", b"Dec",
];

/// If `line` is a separator line, the number in it (if it has one).
///
/// A separator is `From <word> <weekday> <month> ...` and a complete line.
/// The weekday and month are required so that a body line that merely starts
/// with "From " does not split a message.
fn separator(line: &[u8]) -> Option<Option<u64>> {
    let rest = line.strip_prefix(b"From ")?;
    let space = rest.iter().position(|&b| b == b' ')?;
    let (word, after) = rest.split_at(space);
    if word.is_empty() {
        return None;
    }
    let after = &after[1..];
    let weekday = after.get(..3)?;
    let month = after.get(4..7)?;
    if !WEEKDAYS.contains(&weekday) || after.get(3) != Some(&b' ') || !MONTHS.contains(&month) {
        return None;
    }
    let digits: &[u8] = word.split(|&b| b == b'@').next().unwrap_or(&[]);
    let number = if !digits.is_empty() && digits.iter().all(u8::is_ascii_digit) {
        std::str::from_utf8(digits)
            .ok()
            .and_then(|d| d.parse().ok())
    } else {
        None
    };
    Some(number)
}
