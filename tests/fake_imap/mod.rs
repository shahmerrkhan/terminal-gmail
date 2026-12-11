//! A tiny IMAP server for tests. It lives in memory: `start` returns the
//! client's end of a pipe, and the server runs on the other end. It speaks
//! just enough to greet, take a LOGIN, and say goodbye.
//! No real mailbox and no network are involved.

use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, DuplexStream, duplex};
use tokio::sync::oneshot;

#[derive(Clone, Copy)]
pub enum Behaviour {
    /// Accept any login.
    Accept,
    /// Refuse the login the way Gmail does for a wrong password.
    RejectPassword,
    /// Refuse the login because IMAP is switched off.
    RejectBlocked,
    /// Greet, then close the connection as soon as a command arrives.
    DropOnLogin,
}

/// The client's end of the pipe, and what the server saw (user, password).
pub struct Fake {
    pub stream: DuplexStream,
    pub seen: oneshot::Receiver<Option<(String, String)>>,
}

pub fn start(behaviour: Behaviour) -> Fake {
    let (client, server) = duplex(16 * 1024);
    let (tx, rx) = oneshot::channel();
    tokio::spawn(async move {
        let seen = serve(server, behaviour).await;
        let _ = tx.send(seen);
    });
    Fake {
        stream: client,
        seen: rx,
    }
}

async fn serve(stream: DuplexStream, behaviour: Behaviour) -> Option<(String, String)> {
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = BufReader::new(read).lines();
    write.write_all(b"* OK Fake IMAP ready\r\n").await.ok()?;
    let mut seen = None;
    while let Ok(Some(line)) = lines.next_line().await {
        let mut parts = line.splitn(2, ' ');
        let tag = parts.next()?.to_string();
        let rest = parts.next().unwrap_or("");
        let upper = rest.to_ascii_uppercase();
        if upper.starts_with("LOGIN ") {
            let args = parse_quoted(&rest[6..]);
            let creds = (args.first()?.clone(), args.get(1)?.clone());
            let reply = match behaviour {
                Behaviour::Accept => {
                    seen = Some(creds);
                    format!("{tag} OK LOGIN completed\r\n")
                }
                Behaviour::RejectPassword => {
                    seen = Some(creds);
                    format!("{tag} NO [AUTHENTICATIONFAILED] Invalid credentials (Failure)\r\n")
                }
                Behaviour::RejectBlocked => {
                    seen = Some(creds);
                    format!("{tag} NO IMAP access is disabled for this account\r\n")
                }
                Behaviour::DropOnLogin => return None,
            };
            write.write_all(reply.as_bytes()).await.ok()?;
        } else if upper.starts_with("LOGOUT") {
            let reply = format!("* BYE Fake IMAP signing off\r\n{tag} OK LOGOUT completed\r\n");
            write.write_all(reply.as_bytes()).await.ok()?;
            break;
        } else {
            write
                .write_all(format!("{tag} BAD unknown command\r\n").as_bytes())
                .await
                .ok()?;
        }
    }
    seen
}

/// Reads IMAP quoted strings, with `\"` and `\\` escapes.
fn parse_quoted(text: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut chars = text.chars();
    while let Some(c) = chars.next() {
        if c != '"' {
            continue;
        }
        let mut item = String::new();
        while let Some(c) = chars.next() {
            match c {
                '\\' => item.extend(chars.next()),
                '"' => break,
                other => item.push(other),
            }
        }
        out.push(item);
    }
    out
}
