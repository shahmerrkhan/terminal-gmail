//! Keeping the local copy of the mailbox up to date. Step 6 is the first
//! download, step 7a the daily budget; later steps add staying current.

pub mod budget;
pub mod incremental;
pub mod initial;
pub mod pacing;

pub use incremental::{FullReason, PassSummary, run_pass};
pub use initial::{
    FIRST_BATCH, LATER_BATCH, Progress, Summary, SyncError, format_count, format_messages,
    initial_sync, message_noun,
};
pub use pacing::{Pacing, Reconnect, Wait};
