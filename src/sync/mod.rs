//! Keeping the local copy of the mailbox up to date. Step 6 is the first
//! download, step 7a the daily budget; later steps add staying current.

pub mod actions;
pub mod attachments;
pub mod budget;
pub mod categories;
pub mod idle;
pub mod incremental;
pub mod initial;
pub mod outbox;
pub mod pacing;
pub mod runner;
pub mod trash;

pub use idle::{IdleConfig, WatchError, WatchEvent, Why, watch};
pub use incremental::{FullReason, PassKind, PassSummary, run_pass, run_pass_for};
pub use initial::{
    FIRST_BATCH, LATER_BATCH, Progress, Summary, SyncError, format_count, format_messages,
    initial_sync, message_noun,
};
pub use pacing::{Pacing, Reconnect, Wait};
