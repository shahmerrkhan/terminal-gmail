//! The one-line status at the bottom of the screen.
//!
//! States and counts only; never mail.

use crate::sync::budget::{WaitReason, format_clock, format_wait};
use crate::sync::runner::SyncStatus;
use crate::sync::{format_count, message_noun};

/// What the status line says. `error` is a problem with reading the list
/// itself and wins over the sync state.
pub fn status_text(status: &SyncStatus, error: Option<&str>) -> String {
    if let Some(error) = error {
        return error.to_string();
    }
    match status {
        SyncStatus::Starting => "Connecting to Gmail...".into(),
        SyncStatus::Offline {
            retry_in: Some(secs),
        } => format!(
            "Offline. Showing saved mail. Trying again {}. Press r to try now.",
            format_wait(i64::try_from(*secs).unwrap_or(i64::MAX))
        ),
        SyncStatus::Offline { retry_in: None } => {
            "Offline. Showing saved mail. Reconnecting...".into()
        }
        SyncStatus::Saving {
            done,
            total,
            skipped,
        } => {
            let mut text = format!(
                "Saved {} of {} {}",
                format_count(*done),
                format_count(*total),
                message_noun(*total)
            );
            if *skipped > 0 {
                text.push_str(&format!(" ({} skipped)", format_count(*skipped)));
            }
            text
        }
        SyncStatus::Waiting(wait) => {
            let why = match wait.reason {
                WaitReason::DailyLimit => "Paused: today's download limit is reached.",
                WaitReason::Throttled => "Paused: Gmail refused the download (daily limit?).",
            };
            format!(
                "{why} {} of {} {} saved. Continuing at {} ({}).",
                format_count(wait.done),
                format_count(wait.total),
                message_noun(wait.total),
                format_clock(wait.until, wait.now),
                format_wait(wait.until - wait.now)
            )
        }
        SyncStatus::UpToDate => "Up to date".into(),
        SyncStatus::Error(text) | SyncStatus::NotSyncing(text) => text.clone(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sync::Wait;

    #[test]
    fn ui_status_lines() {
        assert_eq!(status_text(&SyncStatus::UpToDate, None), "Up to date");
        assert_eq!(
            status_text(&SyncStatus::Starting, None),
            "Connecting to Gmail..."
        );
        assert_eq!(
            status_text(
                &SyncStatus::Saving {
                    done: 4_200,
                    total: 20_000,
                    skipped: 0
                },
                None
            ),
            "Saved 4,200 of 20,000 messages"
        );
        assert_eq!(
            status_text(
                &SyncStatus::Saving {
                    done: 1,
                    total: 1,
                    skipped: 2
                },
                None
            ),
            "Saved 1 of 1 message (2 skipped)"
        );
        let offline = status_text(&SyncStatus::Offline { retry_in: Some(30) }, None);
        assert!(
            offline.starts_with("Offline. Showing saved mail."),
            "{offline}"
        );
        assert!(offline.contains("Press r"));
        assert_eq!(
            status_text(&SyncStatus::Offline { retry_in: None }, None),
            "Offline. Showing saved mail. Reconnecting..."
        );
    }

    #[test]
    fn ui_status_error_wins() {
        assert_eq!(
            status_text(&SyncStatus::UpToDate, Some("Could not read the mail list.")),
            "Could not read the mail list."
        );
        assert_eq!(
            status_text(&SyncStatus::Error("Gmail refused.".into()), None),
            "Gmail refused."
        );
    }

    #[test]
    fn ui_status_wait_has_counts_and_a_time() {
        let now = 86_400 * 20_000 + 9 * 3_600;
        let text = status_text(
            &SyncStatus::Waiting(Wait {
                reason: WaitReason::DailyLimit,
                until: now + 7_200,
                now,
                done: 4_200,
                total: 20_000,
            }),
            None,
        );
        assert!(
            text.starts_with("Paused: today's download limit is reached."),
            "{text}"
        );
        assert!(text.contains("4,200 of 20,000 messages saved"), "{text}");
    }
}
