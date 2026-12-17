//! Talking to Gmail over IMAP.

pub mod connect;
pub mod trash;

use std::fmt;

/// Why a login or connection failed. It carries no text from the server and
/// none of what the user typed, so it is always safe to log or show.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImapError {
    /// Gmail refused the address or app password.
    WrongPassword,
    /// The server could not be reached.
    NoInternet,
    /// Gmail answered, but says IMAP is switched off for this account.
    ImapBlocked,
    /// The connection ended before the answer arrived.
    ConnectionDropped,
    /// The secure connection could not be set up.
    SecureConnectionFailed,
    /// Anything else.
    Other,
}

impl ImapError {
    /// Worth trying again with the same address and password.
    pub fn is_temporary(self) -> bool {
        matches!(
            self,
            Self::NoInternet | Self::ConnectionDropped | Self::SecureConnectionFailed
        )
    }
}

impl fmt::Display for ImapError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::WrongPassword => {
                "Gmail did not accept that address and app password. Check both, and use an \
                 app password, not your normal Google password."
            }
            Self::NoInternet => "Could not reach Gmail. Check your internet connection.",
            Self::ImapBlocked => {
                "Gmail says IMAP access is switched off for this account. Turn it on in Gmail \
                 settings under Forwarding and POP/IMAP, or ask your administrator."
            }
            Self::ConnectionDropped => "The connection to Gmail was cut off. Try again.",
            Self::SecureConnectionFailed => {
                "Could not set up a secure connection to Gmail. Check your system clock and \
                 any network filter."
            }
            Self::Other => "Gmail gave an answer this app does not understand.",
        })
    }
}

impl std::error::Error for ImapError {}
