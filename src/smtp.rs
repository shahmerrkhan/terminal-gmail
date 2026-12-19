//! Sending a finished message to Gmail over SMTP (step 19).
//!
//! The conversation is small and is written out here, rather than hidden
//! inside a library, because the one rule that matters needs to know exactly
//! how far it got: **a failure before the message body went out may be tried
//! again; a failure after it started is never retried by itself** (the message
//! may have arrived), so the caller checks Gmail first. Every failure is
//! classified by the phase it happened in ([`classify`]) and turned into our
//! own words ([`Word`]) here, at the boundary. The text of a server reply is
//! read only for its number and never kept, logged or shown, because a server
//! can echo an address. The app password is only sent as the login and has
//! no `Display`.

use std::fmt;
use std::io;
use std::time::Duration;

use base64_lite::encode as base64;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;

use crate::imap::connect::{Secure, tls_config};
use crate::secrets::AppPassword;

pub const HOST: &str = "smtp.gmail.com";
pub const PORT: u16 = 465;
/// The longest reply line that is read.
const LINE_CAP: usize = 4096;
/// The most lines in one reply.
const REPLY_LINES: usize = 100;

/// A tiny standard Base64 encoder (the login needs it; no new dependency).
mod base64_lite {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

    pub fn encode(data: &[u8]) -> String {
        let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
        for chunk in data.chunks(3) {
            let b = [
                chunk[0],
                chunk.get(1).copied().unwrap_or(0),
                chunk.get(2).copied().unwrap_or(0),
            ];
            let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
            out.push(TABLE[(n >> 18) as usize & 63] as char);
            out.push(TABLE[(n >> 12) as usize & 63] as char);
            out.push(if chunk.len() > 1 {
                TABLE[(n >> 6) as usize & 63] as char
            } else {
                '='
            });
            out.push(if chunk.len() > 2 {
                TABLE[n as usize & 63] as char
            } else {
                '='
            });
        }
        out
    }
}

/// How far the conversation got. The order matters: everything up to `Data`
/// is before the body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Phase {
    Connect,
    Tls,
    /// Greeting, `EHLO` and `AUTH`.
    Login,
    MailFrom,
    RcptTo,
    /// The `DATA` command, until the server says to go ahead.
    Data,
    /// The body and the end marker are being written.
    Body,
    /// Everything is written; the final reply is awaited.
    AfterBody,
}

impl Phase {
    pub fn word(self) -> &'static str {
        match self {
            Self::Connect => "connect",
            Self::Tls => "tls",
            Self::Login => "login",
            Self::MailFrom => "mail-from",
            Self::RcptTo => "rcpt-to",
            Self::Data => "data",
            Self::Body => "body",
            Self::AfterBody => "after-body",
        }
    }
}

/// What went wrong, with nothing from the server but a number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The connection dropped, timed out, or had a read or write error.
    Network,
    /// A complete reply with this number. `limit` is set when it carried the
    /// sending-limit code 5.4.5.
    Reply { code: u16, limit: bool },
    /// A reply that could not be read as one.
    Garbled,
}

/// Our own words for why a message is not out. Never the server's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Word {
    Offline,
    LoginRefused,
    BadAddress,
    Refused,
    TooLarge,
    Limit,
}

impl Word {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Offline => "offline",
            Self::LoginRefused => "login-refused",
            Self::BadAddress => "bad-address",
            Self::Refused => "refused",
            Self::TooLarge => "too-large",
            Self::Limit => "limit",
        }
    }

    pub fn from_word(word: &str) -> Option<Self> {
        [
            Self::Offline,
            Self::LoginRefused,
            Self::BadAddress,
            Self::Refused,
            Self::TooLarge,
            Self::Limit,
        ]
        .into_iter()
        .find(|w| w.as_str() == word)
    }

    /// A sentence for the screen.
    pub fn sentence(self) -> &'static str {
        match self {
            Self::Offline => "no internet connection",
            Self::LoginRefused => "Gmail refused the login (check the app password)",
            Self::BadAddress => "Gmail refused one of the addresses",
            Self::Refused => "Gmail refused the message",
            Self::TooLarge => "the message is too large for Gmail",
            Self::Limit => "Gmail's sending limit is reached",
        }
    }
}

/// What to do with a message after a send attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    Sent,
    /// Back to the queue, after a wait.
    RetryLater(Word),
    /// For good. The person must edit and send again.
    Failed(Word),
    /// Maybe it arrived: Gmail is asked before anything is resent.
    Unsure,
}

/// The one place that decides whether a failure may be retried. A complete
/// reply from Gmail is an answer, whatever it is. No answer after the body
/// started is never retried. Anything not known before the body defaults to a
/// retry; anything not known after it defaults to unsure.
pub fn classify(phase: Phase, failure: Failure) -> Outcome {
    let after_body = phase >= Phase::Body;
    match failure {
        Failure::Network | Failure::Garbled => {
            if after_body {
                Outcome::Unsure
            } else {
                Outcome::RetryLater(Word::Offline)
            }
        }
        Failure::Reply { code, limit } => match phase {
            Phase::Body => Outcome::Unsure,
            Phase::AfterBody => match code {
                200..=299 => Outcome::Sent,
                400..=499 => Outcome::RetryLater(if limit { Word::Limit } else { Word::Refused }),
                552 => Outcome::Failed(Word::TooLarge),
                500..=599 if limit => Outcome::Failed(Word::Limit),
                500..=599 => Outcome::Failed(Word::Refused),
                _ => Outcome::Unsure,
            },
            _ => match code {
                400..=499 => Outcome::RetryLater(Word::Offline),
                500..=599 => Outcome::Failed(match phase {
                    Phase::Login => Word::LoginRefused,
                    Phase::RcptTo => Word::BadAddress,
                    _ => Word::Refused,
                }),
                // A 2xx where something else was expected, or a number that
                // is not a reply: nothing was sent yet, so trying again is safe.
                _ => Outcome::RetryLater(Word::Offline),
            },
        },
    }
}

/// How long each kind of wait may take. Tests shorten these.
#[derive(Debug, Clone, Copy)]
pub struct Timeouts {
    pub connect: Duration,
    pub reply: Duration,
    pub body: Duration,
}

impl Default for Timeouts {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(20),
            reply: Duration::from_secs(60),
            body: Duration::from_secs(180),
        }
    }
}

/// The sender and the recipients for `MAIL FROM` and `RCPT TO`. Built from
/// the stored columns, never read back from the message bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct Envelope {
    pub from: String,
    pub to: Vec<String>,
}

impl fmt::Debug for Envelope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Envelope({} recipients)", self.to.len())
    }
}

/// An address that can be put in an SMTP command without changing the command.
fn safe_for_command(addr: &str) -> bool {
    !addr.is_empty()
        && !addr
            .chars()
            .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '<' | '>'))
}

/// The result of one send attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Report {
    pub outcome: Outcome,
    /// Where it ended (the phase of the failure, or `AfterBody` when sent).
    pub phase: Phase,
}

fn report(phase: Phase, failure: Failure) -> Report {
    let outcome = classify(phase, failure);
    log::info!("smtp: {} -> {}", phase.word(), outcome_word(outcome));
    Report { outcome, phase }
}

pub fn outcome_word(outcome: Outcome) -> &'static str {
    match outcome {
        Outcome::Sent => "sent",
        Outcome::RetryLater(_) => "retry",
        Outcome::Failed(_) => "failed",
        Outcome::Unsure => "unsure",
    }
}

struct Reply {
    code: u16,
    limit: bool,
}

/// Reads one complete reply (possibly several lines). The text is looked at
/// only for the number and for `5.4.5`; it is dropped at once.
async fn read_reply<S: Secure>(
    stream: &mut S,
    pending: &mut Vec<u8>,
    wait: Duration,
) -> Result<Reply, Failure> {
    let mut limit = false;
    for _ in 0..REPLY_LINES {
        let line = timeout(wait, read_line(stream, pending))
            .await
            .map_err(|_| Failure::Network)??;
        if line.len() < 3 || !line[..3].iter().all(u8::is_ascii_digit) {
            return Err(Failure::Garbled);
        }
        let code = u16::from(line[0] - b'0') * 100
            + u16::from(line[1] - b'0') * 10
            + u16::from(line[2] - b'0');
        if line.windows(5).any(|w| w == b"5.4.5") {
            limit = true;
        }
        match line.get(3) {
            Some(b'-') => continue,
            None | Some(b' ') => return Ok(Reply { code, limit }),
            Some(_) => return Err(Failure::Garbled),
        }
    }
    Err(Failure::Garbled)
}

async fn read_line<S: Secure>(stream: &mut S, pending: &mut Vec<u8>) -> Result<Vec<u8>, Failure> {
    loop {
        if let Some(end) = pending.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = pending.drain(..=end).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Ok(line);
        }
        if pending.len() > LINE_CAP {
            return Err(Failure::Garbled);
        }
        let mut chunk = [0u8; 1024];
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return Err(Failure::Network),
            Ok(n) => pending.extend_from_slice(&chunk[..n]),
        }
    }
}

async fn write_all<S: Secure>(stream: &mut S, data: &[u8], wait: Duration) -> Result<(), Failure> {
    match timeout(wait, async {
        stream.write_all(data).await?;
        stream.flush().await
    })
    .await
    {
        Ok(Ok(())) => Ok(()),
        Ok(Err(_)) | Err(_) => Err(Failure::Network),
    }
}

/// Dot-stuffs the message (a line that starts with a dot gets another one),
/// makes sure every line ends in CRLF, and ends it with the end marker.
fn data_block(raw: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(raw.len() + 16);
    let mut line_start = true;
    let mut previous = 0u8;
    for &byte in raw {
        if byte == b'\n' && previous != b'\r' {
            out.push(b'\r');
        }
        if line_start && byte == b'.' {
            out.push(b'.');
        }
        out.push(byte);
        line_start = byte == b'\n';
        previous = byte;
    }
    if !out.ends_with(b"\r\n") {
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b".\r\n");
    out
}

/// Sends one message on a stream that is already secure. Never returns an
/// error value: every failure is already a [`Report`].
pub async fn deliver<S: Secure>(
    mut stream: S,
    login: &str,
    password: &AppPassword,
    envelope: &Envelope,
    raw: &[u8],
    timeouts: Timeouts,
) -> Report {
    let mut pending = Vec::new();
    if !safe_for_command(&envelope.from) || !envelope.to.iter().all(|a| safe_for_command(a)) {
        // Never put such an address in a command. Nothing was sent.
        return Report {
            outcome: Outcome::Failed(Word::BadAddress),
            phase: Phase::MailFrom,
        };
    }
    let s = &mut stream;
    let t = timeouts;

    // Greeting, EHLO, AUTH.
    let login_phase = Phase::Login;
    match read_reply(s, &mut pending, t.reply).await {
        Ok(Reply { code: 220, .. }) => {}
        Ok(Reply { code, limit }) => return report(login_phase, Failure::Reply { code, limit }),
        Err(f) => return report(login_phase, f),
    }
    if let Err(f) = write_all(s, b"EHLO tmail.invalid\r\n", t.reply).await {
        return report(login_phase, f);
    }
    match read_reply(s, &mut pending, t.reply).await {
        Ok(Reply { code: 250, .. }) => {}
        Ok(Reply { code, limit }) => return report(login_phase, Failure::Reply { code, limit }),
        Err(f) => return report(login_phase, f),
    }
    let mut credentials = Vec::new();
    credentials.push(0);
    credentials.extend_from_slice(login.as_bytes());
    credentials.push(0);
    credentials.extend_from_slice(password.expose().as_bytes());
    let auth = format!("AUTH PLAIN {}\r\n", base64(&credentials));
    credentials.fill(0);
    let sent = write_all(s, auth.as_bytes(), t.reply).await;
    drop(auth);
    if let Err(f) = sent {
        return report(login_phase, f);
    }
    match read_reply(s, &mut pending, t.reply).await {
        Ok(Reply { code: 235, .. }) => {}
        Ok(Reply { code, limit }) => return report(login_phase, Failure::Reply { code, limit }),
        Err(f) => return report(login_phase, f),
    }

    // MAIL FROM, RCPT TO.
    let command = format!("MAIL FROM:<{}>\r\n", envelope.from);
    if let Err(f) = write_all(s, command.as_bytes(), t.reply).await {
        return report(Phase::MailFrom, f);
    }
    match read_reply(s, &mut pending, t.reply).await {
        Ok(Reply { code: 250, .. }) => {}
        Ok(Reply { code, limit }) => {
            return report(Phase::MailFrom, Failure::Reply { code, limit });
        }
        Err(f) => return report(Phase::MailFrom, f),
    }
    for to in &envelope.to {
        let command = format!("RCPT TO:<{to}>\r\n");
        if let Err(f) = write_all(s, command.as_bytes(), t.reply).await {
            return report(Phase::RcptTo, f);
        }
        match read_reply(s, &mut pending, t.reply).await {
            Ok(Reply {
                code: 250 | 251, ..
            }) => {}
            Ok(Reply { code, limit }) => {
                return report(Phase::RcptTo, Failure::Reply { code, limit });
            }
            Err(f) => return report(Phase::RcptTo, f),
        }
    }

    // DATA: the server says to go ahead (354), then the body goes out.
    if let Err(f) = write_all(s, b"DATA\r\n", t.reply).await {
        return report(Phase::Data, f);
    }
    match read_reply(s, &mut pending, t.reply).await {
        Ok(Reply { code: 354, .. }) => {}
        Ok(Reply { code, limit }) => return report(Phase::Data, Failure::Reply { code, limit }),
        Err(f) => return report(Phase::Data, f),
    }
    // From here on a failure is never retried by itself.
    if let Err(f) = write_all(s, &data_block(raw), t.body).await {
        return report(Phase::Body, f);
    }
    let result = match read_reply(s, &mut pending, t.reply).await {
        Ok(Reply { code, limit }) => report(Phase::AfterBody, Failure::Reply { code, limit }),
        Err(f) => report(Phase::AfterBody, f),
    };
    if result.outcome == Outcome::Sent {
        // Polite and best effort; the message is already accepted.
        let _ = timeout(Duration::from_secs(2), s.write_all(b"QUIT\r\n")).await;
    }
    result
}

/// Connects to Gmail over TLS (port 465) and sends. Certificates are checked
/// against the bundled roots.
pub async fn send_to_gmail(
    login: &str,
    password: &AppPassword,
    envelope: &Envelope,
    raw: &[u8],
    timeouts: Timeouts,
) -> Report {
    let tcp = match timeout(timeouts.connect, TcpStream::connect((HOST, PORT))).await {
        Ok(Ok(tcp)) => tcp,
        Ok(Err(error)) => {
            log::warn!("smtp: connect failed: {:?}", error.kind());
            return report(Phase::Connect, Failure::Network);
        }
        Err(_) => return report(Phase::Connect, Failure::Network),
    };
    let Ok(name) = rustls::pki_types::ServerName::try_from(HOST) else {
        return report(Phase::Tls, Failure::Garbled);
    };
    let tls = match timeout(
        timeouts.connect,
        TlsConnector::from(tls_config()).connect(name, tcp),
    )
    .await
    {
        Ok(Ok(tls)) => tls,
        Ok(Err(error)) => {
            log::warn!("smtp: tls failed: {:?}", io_kind(&error));
            return report(Phase::Tls, Failure::Network);
        }
        Err(_) => return report(Phase::Tls, Failure::Network),
    };
    deliver(
        crate::imap::connect::Counted::new(tls, &crate::imap::connect::ByteCounter::new()),
        login,
        password,
        envelope,
        raw,
        timeouts,
    )
    .await
}

fn io_kind(error: &io::Error) -> io::ErrorKind {
    error.kind()
}

#[cfg(test)]
mod tests {
    use super::*;

    const BEFORE: [Phase; 6] = [
        Phase::Connect,
        Phase::Tls,
        Phase::Login,
        Phase::MailFrom,
        Phase::RcptTo,
        Phase::Data,
    ];

    fn reply(code: u16) -> Failure {
        Failure::Reply { code, limit: false }
    }

    #[test]
    fn smtp_classify_a_drop_before_the_body_is_retried_and_after_it_is_unsure() {
        for phase in BEFORE {
            assert_eq!(
                classify(phase, Failure::Network),
                Outcome::RetryLater(Word::Offline),
                "{phase:?}"
            );
            assert_eq!(
                classify(phase, Failure::Garbled),
                Outcome::RetryLater(Word::Offline)
            );
        }
        for phase in [Phase::Body, Phase::AfterBody] {
            assert_eq!(classify(phase, Failure::Network), Outcome::Unsure);
            assert_eq!(classify(phase, Failure::Garbled), Outcome::Unsure);
        }
    }

    #[test]
    fn smtp_classify_a_complete_reply_is_an_answer_whatever_it_is() {
        assert_eq!(
            classify(Phase::Login, reply(535)),
            Outcome::Failed(Word::LoginRefused)
        );
        assert_eq!(
            classify(Phase::Login, reply(421)),
            Outcome::RetryLater(Word::Offline)
        );
        assert_eq!(
            classify(Phase::MailFrom, reply(451)),
            Outcome::RetryLater(Word::Offline)
        );
        assert_eq!(
            classify(Phase::RcptTo, reply(450)),
            Outcome::RetryLater(Word::Offline)
        );
        assert_eq!(
            classify(Phase::RcptTo, reply(550)),
            Outcome::Failed(Word::BadAddress)
        );
        assert_eq!(
            classify(Phase::Data, reply(451)),
            Outcome::RetryLater(Word::Offline)
        );
        assert_eq!(
            classify(Phase::Data, reply(554)),
            Outcome::Failed(Word::Refused)
        );
        assert_eq!(classify(Phase::AfterBody, reply(250)), Outcome::Sent);
        assert_eq!(
            classify(Phase::AfterBody, reply(451)),
            Outcome::RetryLater(Word::Refused)
        );
        assert_eq!(
            classify(
                Phase::AfterBody,
                Failure::Reply {
                    code: 452,
                    limit: true
                }
            ),
            Outcome::RetryLater(Word::Limit)
        );
        assert_eq!(
            classify(Phase::AfterBody, reply(552)),
            Outcome::Failed(Word::TooLarge)
        );
        assert_eq!(
            classify(Phase::AfterBody, reply(554)),
            Outcome::Failed(Word::Refused)
        );
        // An odd number after the body is not a retry.
        assert_eq!(classify(Phase::AfterBody, reply(199)), Outcome::Unsure);
        // A reply while the body is being written is not an answer to it.
        assert_eq!(classify(Phase::Body, reply(250)), Outcome::Unsure);
    }

    #[test]
    fn smtp_classify_nothing_after_the_body_started_is_ever_a_retry() {
        for phase in [Phase::Body, Phase::AfterBody] {
            for code in 0..=999u16 {
                for limit in [false, true] {
                    let outcome = classify(phase, Failure::Reply { code, limit });
                    // A 4xx after the body is Gmail saying "not accepted":
                    // that is an answer, and the only retry allowed.
                    if matches!(outcome, Outcome::RetryLater(_)) {
                        assert!(phase == Phase::AfterBody && (400..=499).contains(&code));
                    }
                }
            }
        }
    }

    #[test]
    fn smtp_data_block_is_dot_stuffed_and_ends_with_the_marker() {
        assert_eq!(
            data_block(b"a\n.b\r\n..c\nlast"),
            b"a\r\n..b\r\n...c\r\nlast\r\n.\r\n".to_vec()
        );
        assert_eq!(data_block(b"x\r\n"), b"x\r\n.\r\n".to_vec());
    }

    #[test]
    fn smtp_base64_matches_the_standard_examples() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn smtp_words_round_trip_and_hold_no_server_text() {
        for word in [
            Word::Offline,
            Word::LoginRefused,
            Word::BadAddress,
            Word::Refused,
            Word::TooLarge,
            Word::Limit,
        ] {
            assert_eq!(Word::from_word(word.as_str()), Some(word));
            assert!(!word.sentence().is_empty());
        }
        assert_eq!(Word::from_word("550 no such user a@b.test"), None);
    }

    #[test]
    fn smtp_an_address_that_would_change_a_command_is_refused_before_connecting() {
        assert!(safe_for_command("a@example.test"));
        for bad in [
            "a@b.test>\r\nRCPT TO:<c@d.test",
            "a b@c.test",
            "<a@b.test>",
            "",
        ] {
            assert!(!safe_for_command(bad), "{bad:?}");
        }
    }
}
