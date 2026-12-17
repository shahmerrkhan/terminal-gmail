//! What the change keys act on, and what the status line says (step 13).
//!
//! The messages are fixed at the moment of the key: one that arrives later is
//! not touched. Only messages not already that way are changed. Words only;
//! never mail.

use super::reader::is_draft;
use crate::store::conversation::{MessageHead, is_inbox};
use crate::store::messages::flag;
use crate::store::queue::Change;

/// A key or button that changes the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Command {
    Archive,
    Trash,
    /// Add a star, or take all of them away.
    Star,
    Read,
    Unread,
    Spam,
    /// Out of Trash, to the Inbox (only in the Trash view).
    Restore,
}

pub const NOTHING_TO_UNDO: &str = "Nothing to undo.";
pub const NOT_IN_INBOX: &str = "Not in the inbox.";
pub const SAVED_FOR_LATER: &str = "Can't send right now, saved for later.";
pub const UNDONE: &str = "Undone.";
pub const CANCELLED: &str = "Change cancelled.";
pub const NOT_QUEUED: &str = "Could not save the change.";
pub const NO_LABELS: &str = "No labels. Make them in Gmail on the web.";
pub const LABELS_CHANGED: &str = "Labels changed. z to undo.";

impl Command {
    pub fn for_key(key: char) -> Option<Self> {
        match key {
            'e' => Some(Self::Archive),
            '#' => Some(Self::Trash),
            's' => Some(Self::Star),
            'I' => Some(Self::Read),
            'U' => Some(Self::Unread),
            '!' => Some(Self::Spam),
            'm' => Some(Self::Restore),
            _ => None,
        }
    }
}

/// The change and the messages it is for, oldest first as `heads` is. The
/// list is empty when there is nothing to do.
pub fn targets(command: Command, heads: &[MessageHead]) -> (Change, Vec<u64>) {
    let pick = |wanted: &dyn Fn(&MessageHead) -> bool| -> Vec<u64> {
        heads
            .iter()
            .filter(|h| wanted(h))
            .map(|h| h.gm_msgid)
            .collect()
    };
    let seen = |h: &MessageHead| h.flags & flag::SEEN != 0;
    let starred = |h: &MessageHead| h.flags & flag::FLAGGED != 0;
    match command {
        Command::Read => (Change::Read(true), pick(&|h| !seen(h) && !is_draft(h))),
        Command::Unread => (Change::Read(false), pick(&|h| seen(h) && !is_draft(h))),
        Command::Trash => (Change::Trash, pick(&|_| true)),
        Command::Spam => (Change::Spam, pick(&|_| true)),
        Command::Restore => (Change::Restore, pick(&|_| true)),
        Command::Archive => (Change::Archive, pick(&|h| h.labels.lines().any(is_inbox))),
        Command::Star if heads.iter().any(starred) => (Change::Star(false), pick(&starred)),
        Command::Star => (
            Change::Star(true),
            heads.last().map(|h| h.gm_msgid).into_iter().collect(),
        ),
    }
}

/// What the status line says after a change.
pub fn done_words(change: &Change) -> &'static str {
    match change {
        Change::Archive => "Archived. z to undo.",
        Change::Trash => "Moved to Trash. z to undo.",
        Change::Star(true) => "Starred. z to undo.",
        Change::Star(false) => "Star removed. z to undo.",
        Change::Read(true) => "Marked read. z to undo.",
        Change::Read(false) => "Marked unread. z to undo.",
        Change::Spam => "Reported as spam. z to undo.",
        Change::Label { on: true, .. } => "Label added. z to undo.",
        Change::Label { on: false, .. } => "Label removed. z to undo.",
        Change::Restore => "Restored to Inbox. z to undo.",
    }
}
