//! Sending mail over SMTP (step 19). This first piece only proves that the
//! `lettre` dependency builds on every system; the real sender comes later.

use lettre::{AsyncSmtpTransport, Tokio1Executor};

/// The transport type the sender will use (compile-only for now).
pub type Transport = AsyncSmtpTransport<Tokio1Executor>;

#[cfg(test)]
mod tests {
    #[test]
    fn transport_type_is_nameable() {
        let size = std::mem::size_of::<super::Transport>();
        assert!(size > 0);
    }
}
