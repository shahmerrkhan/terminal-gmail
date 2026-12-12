//! Step 7b: loading a Google Takeout export.
//!
//! Step 7b-0 CHECKS: it reads the mbox as a stream, reads the headers of the
//! same mailbox over IMAP, and counts how many Takeout mails are the same
//! mail by a strict rule. It saves nothing.
//!
//! Step 7b-1 (`--apply`) then saves the bodies of the unique matches, in a
//! second pass over the file (see `apply`). The message ID, UID, flags,
//! labels and date of a saved mail always come from the IMAP side.

pub mod apply;
pub mod clean;
pub mod imap_side;
pub mod matcher;
pub mod mbox;

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufReader};
use std::path::Path;

pub use matcher::{ImapMail, Report, Scan, ThreadVerdict, check, scan};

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

/// What to do after pass 1, before anything is saved.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Gate {
    /// The file held no message at all.
    NoMessages,
    /// Takeout's thread ID differs from Gmail's for some mail found in both.
    ThreadCheckFailed,
    /// No Takeout mail was found over IMAP, and nothing is stored either, so
    /// nothing can be said.
    CannotTell,
    /// Every Takeout mail is already stored: nothing to save, not an error.
    NothingNew,
    /// The check passed. Save the matches (there may be none).
    Go,
}

/// The decision that stops an import before it saves. The same for the check
/// and for `--apply`.
pub fn gate(report: &Report) -> Gate {
    if report.total == 0 {
        return Gate::NoMessages;
    }
    match report.thread_verdict() {
        ThreadVerdict::Pass => Gate::Go,
        ThreadVerdict::Fail => Gate::ThreadCheckFailed,
        ThreadVerdict::NothingToCheck if report.already_stored > 0 => Gate::NothingNew,
        ThreadVerdict::NothingToCheck => Gate::CannotTell,
    }
}

/// Pass 1 over the file at `path`, leaving mail that is already stored alone.
/// `stored_ids` are the cleaned Message-IDs of stored mail.
pub fn scan_file(
    path: &Path,
    imap: Vec<ImapMail>,
    imap_unreadable: u64,
    stored_ids: &HashSet<String>,
) -> io::Result<Scan> {
    let file = File::open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::other("not a regular file"));
    }
    scan(
        BufReader::with_capacity(256 * 1024, file),
        imap,
        imap_unreadable,
        stored_ids,
    )
}

/// What is stored already, in the two forms the import needs: the Gmail
/// message IDs (so their headers are not asked for again) and the cleaned
/// Message-IDs (so a Takeout copy of them is left alone).
pub fn stored_sets(
    store: &crate::store::Store,
    account_id: i64,
) -> Result<(HashSet<u64>, HashSet<String>), crate::store::StoreError> {
    let ids = store.stored_ids(account_id)?.into_keys().collect();
    let headers = store
        .stored_message_id_headers(account_id)?
        .iter()
        .map(|h| clean::clean_id(h))
        .filter(|h| !h.is_empty())
        .collect();
    Ok((ids, headers))
}
