//! Keeping the local copy of the mailbox up to date. Step 6 is the first
//! download; later steps add the daily budget and staying current.

pub mod initial;

pub use initial::{
    FIRST_BATCH, LATER_BATCH, MAX_AUTO_MESSAGES, Progress, Summary, SyncError, format_count,
    initial_sync,
};
