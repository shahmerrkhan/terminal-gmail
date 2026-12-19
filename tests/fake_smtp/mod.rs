//! A fake Gmail SMTP server for tests (step 19). It talks over an in-memory
//! pipe, never a network, and keeps only what a test needs to check: the
//! commands it saw, the recipients and the complete bodies it received.
//!
//! It can fail at each step of the conversation: refuse with a chosen reply,
//! drop the connection, read the whole body and then drop without a reply
//! ("accept-then-drop"), or never answer.
//!
//! GUESS (not yet checked against real Gmail output, see M19 checks): the
//! shapes of the replies below follow RFC 5321 and what Gmail is known to say
//! (`235 2.7.0 Accepted`, `250 2.0.0 OK <id> - gsmtp`).
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream, duplex};

/// A point in the conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Step {
    Greeting,
    Ehlo,
    Auth,
    MailFrom,
    RcptTo,
    Data,
    /// While the body is arriving (the connection is cut after some of it).
    Body,
    /// After the whole body and the end marker were read.
    Final,
}

/// What the fake does instead of the normal reply at a step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// This reply instead. `{rcpt}` is replaced by the last recipient (so a
    /// test can make the server echo an address, as real servers do).
    Reply(String),
    /// Close the connection without a word.
    Drop,
    /// Never answer (the client's timeout ends it).
    Stall,
}

#[derive(Default)]
pub struct Seen {
    pub connections: usize,
    pub logins: Vec<String>,
    pub mail_from: Vec<String>,
    pub rcpts: Vec<String>,
    /// Every complete body (after the end marker), un-dot-stuffed.
    pub bodies: Vec<Vec<u8>>,
    /// Bodies that were read in full, whether or not a reply was sent.
    pub complete_bodies: usize,
    /// Command names in order (never arguments).
    pub commands: Vec<String>,
}

struct Inner {
    faults: HashMap<Step, Fault>,
    /// Faults apply to this many more connections (None: always).
    faulty_connections: Option<usize>,
    seen: Seen,
    user: String,
    password: String,
}

#[derive(Clone)]
pub struct FakeSmtp {
    inner: Arc<Mutex<Inner>>,
}

impl FakeSmtp {
    pub fn new(user: &str, password: &str) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Inner {
                faults: HashMap::new(),
                faulty_connections: None,
                seen: Seen::default(),
                user: user.into(),
                password: password.into(),
            })),
        }
    }

    pub fn fault(&self, step: Step, fault: Fault) -> &Self {
        self.inner.lock().unwrap().faults.insert(step, fault);
        self
    }

    /// Faults apply to the next `n` connections only.
    pub fn faulty_for(&self, n: usize) -> &Self {
        self.inner.lock().unwrap().faulty_connections = Some(n);
        self
    }

    pub fn clear_faults(&self) {
        let mut inner = self.inner.lock().unwrap();
        inner.faults.clear();
        inner.faulty_connections = None;
    }

    pub fn with_seen<T>(&self, f: impl FnOnce(&Seen) -> T) -> T {
        f(&self.inner.lock().unwrap().seen)
    }

    pub fn complete_bodies(&self) -> usize {
        self.with_seen(|s| s.complete_bodies)
    }

    /// A new connection. Must be called inside a tokio runtime.
    pub fn connect(&self) -> DuplexStream {
        let (client, server) = duplex(64 * 1024);
        let faults = {
            let mut inner = self.inner.lock().unwrap();
            inner.seen.connections += 1;
            match &mut inner.faulty_connections {
                Some(0) => HashMap::new(),
                Some(n) => {
                    *n -= 1;
                    inner.faults.clone()
                }
                None => inner.faults.clone(),
            }
        };
        let this = self.clone();
        tokio::spawn(async move { this.serve(server, faults).await });
        client
    }

    async fn serve(&self, mut stream: DuplexStream, faults: HashMap<Step, Fault>) {
        let mut pending: Vec<u8> = Vec::new();
        let mut last_rcpt = String::new();
        // Returns false when the connection must end.
        macro_rules! speak {
            ($step:expr, $ok:expr) => {{
                match faults.get(&$step) {
                    Some(Fault::Drop) => return,
                    Some(Fault::Stall) => {
                        std::future::pending::<()>().await;
                        return;
                    }
                    Some(Fault::Reply(text)) => {
                        let line = format!("{}\r\n", text.replace("{rcpt}", &last_rcpt));
                        let _ = stream.write_all(line.as_bytes()).await;
                    }
                    None => {
                        let _ = stream.write_all($ok.as_bytes()).await;
                    }
                }
            }};
        }
        speak!(Step::Greeting, "220 smtp.gmail.com ESMTP ready\r\n");
        loop {
            let Some(line) = read_line(&mut stream, &mut pending).await else {
                return;
            };
            let text = String::from_utf8_lossy(&line).to_string();
            let upper = text.to_uppercase();
            let name = upper.split([' ', ':']).next().unwrap_or("").to_string();
            self.inner.lock().unwrap().seen.commands.push(name.clone());
            match name.as_str() {
                "EHLO" => {
                    speak!(
                        Step::Ehlo,
                        "250-smtp.gmail.com\r\n250-AUTH PLAIN LOGIN\r\n250 8BITMIME\r\n"
                    )
                }
                "AUTH" => {
                    let ok = {
                        let mut inner = self.inner.lock().unwrap();
                        let parts: Vec<&str> = text.split_whitespace().collect();
                        let decoded = parts.get(2).map(|p| decode64(p)).unwrap_or_default();
                        let fields: Vec<&[u8]> = decoded.split(|b| *b == 0).collect();
                        let user = fields
                            .get(1)
                            .map(|f| String::from_utf8_lossy(f).to_string());
                        let pass = fields
                            .get(2)
                            .map(|f| String::from_utf8_lossy(f).to_string());
                        let ok = user.as_deref() == Some(inner.user.as_str())
                            && pass.as_deref() == Some(inner.password.as_str());
                        if ok {
                            inner.seen.logins.push("ok".into());
                        }
                        ok
                    };
                    if ok {
                        speak!(Step::Auth, "235 2.7.0 Accepted\r\n");
                    } else if faults.contains_key(&Step::Auth) {
                        speak!(Step::Auth, "");
                    } else {
                        let _ = stream
                            .write_all(b"535-5.7.8 Username and Password not accepted\r\n535 5.7.8 go away\r\n")
                            .await;
                    }
                }
                "MAIL" => {
                    let from = between_angles(&text);
                    self.inner.lock().unwrap().seen.mail_from.push(from);
                    speak!(Step::MailFrom, "250 2.1.0 OK\r\n");
                }
                "RCPT" => {
                    last_rcpt = between_angles(&text);
                    self.inner
                        .lock()
                        .unwrap()
                        .seen
                        .rcpts
                        .push(last_rcpt.clone());
                    speak!(Step::RcptTo, "250 2.1.5 OK\r\n");
                }
                "DATA" => {
                    speak!(Step::Data, "354 Go ahead\r\n");
                    if matches!(faults.get(&Step::Data), Some(Fault::Reply(_))) {
                        continue;
                    }
                    // Read the body up to the end marker.
                    let mut body: Vec<u8> = Vec::new();
                    loop {
                        if !pending.is_empty() && faults.get(&Step::Body) == Some(&Fault::Drop) {
                            // Cut off in the middle of the body.
                            return;
                        }
                        if let Some(end) = find(&pending, b"\r\n.\r\n") {
                            body.extend_from_slice(&pending[..end + 2]);
                            pending.drain(..end + 5);
                            break;
                        }
                        let mut chunk = [0u8; 8192];
                        match stream.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(n) => pending.extend_from_slice(&chunk[..n]),
                        }
                    }
                    let body = unstuff(&body);
                    {
                        let mut inner = self.inner.lock().unwrap();
                        inner.seen.complete_bodies += 1;
                        inner.seen.bodies.push(body);
                    }
                    speak!(Step::Final, "250 2.0.0 OK 1700000000 abc-gsmtp\r\n");
                }
                "QUIT" => {
                    let _ = stream.write_all(b"221 2.0.0 closing\r\n").await;
                    return;
                }
                _ => {
                    let _ = stream.write_all(b"502 5.5.1 unrecognized\r\n").await;
                }
            }
        }
    }
}

fn between_angles(text: &str) -> String {
    match (text.find('<'), text.rfind('>')) {
        (Some(a), Some(b)) if a < b => text[a + 1..b].to_string(),
        _ => String::new(),
    }
}

fn find(hay: &[u8], needle: &[u8]) -> Option<usize> {
    hay.windows(needle.len()).position(|w| w == needle)
}

fn unstuff(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut start = true;
    let mut i = 0;
    while i < body.len() {
        if start && body[i] == b'.' && body.get(i + 1) == Some(&b'.') {
            i += 1;
        }
        out.push(body[i]);
        start = body[i] == b'\n';
        i += 1;
    }
    out
}

async fn read_line(stream: &mut DuplexStream, pending: &mut Vec<u8>) -> Option<Vec<u8>> {
    loop {
        if let Some(end) = pending.iter().position(|b| *b == b'\n') {
            let mut line: Vec<u8> = pending.drain(..=end).collect();
            line.pop();
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            return Some(line);
        }
        let mut chunk = [0u8; 4096];
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => pending.extend_from_slice(&chunk[..n]),
        }
    }
}

fn decode64(text: &str) -> Vec<u8> {
    let value = |c: u8| -> Option<u32> {
        match c {
            b'A'..=b'Z' => Some(u32::from(c - b'A')),
            b'a'..=b'z' => Some(u32::from(c - b'a') + 26),
            b'0'..=b'9' => Some(u32::from(c - b'0') + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    };
    let mut out = Vec::new();
    let mut buffer = 0u32;
    let mut bits = 0;
    for c in text.bytes() {
        let Some(v) = value(c) else { continue };
        buffer = (buffer << 6) | v;
        bits += 6;
        if bits >= 8 {
            bits -= 8;
            out.push((buffer >> bits) as u8);
            buffer &= (1 << bits) - 1;
        }
    }
    out
}
