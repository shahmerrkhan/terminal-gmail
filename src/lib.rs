//! Terminal Gmail. The program in `main.rs` is a thin shell around this.

pub mod attachments;
pub mod background;
pub mod bench;
pub mod compose;
pub mod diagnose;
pub mod diagnose_changes;
pub mod diagnose_labels;
pub mod focus;
pub mod imap;
pub mod import;
pub mod lock;
pub mod logging;
pub mod mime;
pub mod notify;
pub mod passlock;
pub mod platform;
pub mod render;
pub mod search;
pub mod secrets;
pub mod smtp;
pub mod store;
pub mod sync;
pub mod ui;
pub mod window_lock;
