//! Step 7b: loading a Google Takeout export.
//!
//! Step 7b-0 (this version) only CHECKS. It reads the mbox as a stream,
//! reads the headers of the same mailbox over IMAP, and counts how many
//! Takeout mails are the same mail by a strict rule. It saves nothing and
//! writes nothing to the database. Saving matched bodies is step 7b-1.

pub mod clean;
pub mod imap_side;
pub mod matcher;
pub mod mbox;

use std::fs::File;
use std::io::{self, BufReader};
use std::path::Path;

pub use matcher::{ImapMail, Report, ThreadVerdict, check};

/// Reads the mbox file at `path` as a stream and counts against `imap`.
pub fn check_file(path: &Path, imap: Vec<ImapMail>, imap_unreadable: u64) -> io::Result<Report> {
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    check(
        BufReader::with_capacity(256 * 1024, file),
        imap,
        imap_unreadable,
    )
}
