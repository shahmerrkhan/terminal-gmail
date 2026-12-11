//! A tiny IMAP server for tests. It lives in memory: `start` returns the
//! client's end of a pipe, and the server runs on the other end. It speaks
//! just enough to greet, take a LOGIN, and say goodbye.
//! No real mailbox and no network are involved.
//!
//! `start_gmail` further down is a richer fake that behaves like Gmail.

#![allow(dead_code)]

use std::sync::{Arc, Mutex};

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

// ---------------------------------------------------------------------
// A fake that behaves like Gmail: capabilities, folders with markers,
// MODSEQ, X-GM-LABELS and label changes. It keeps its mailbox in memory
// and records every command so tests can check what was (not) asked.
// ---------------------------------------------------------------------

pub struct GmailOptions {
    /// Words after `IMAP4rev1` in the CAPABILITY answer.
    pub features: &'static str,
    pub all_mail_name: &'static str,
    /// Messages in All Mail beyond the ones the fake lists.
    pub extra_all_mail: u32,
    pub inbox_empty: bool,
    /// MODSEQ stays the same when labels change.
    pub modseq_static: bool,
    /// FETCH is refused while the Inbox label is removed.
    pub fail_fetch_while_removed: bool,
    /// Opt-in, off by default: the label search finds nothing.
    pub search_finds_nothing: bool,
    /// Opt-in, off by default: inbox messages also carry a user label.
    pub user_label_on_inbox: bool,
}

impl Default for GmailOptions {
    fn default() -> Self {
        Self {
            features: "X-GM-EXT-1 CONDSTORE MOVE UIDPLUS COMPRESS=DEFLATE",
            all_mail_name: "[Gmail]/All Mail",
            extra_all_mail: 0,
            inbox_empty: false,
            modseq_static: false,
            fail_fetch_while_removed: false,
            search_finds_nothing: false,
            user_label_on_inbox: false,
        }
    }
}

pub struct GmailMessage {
    pub uid: u32,
    pub msg_id: u64,
    pub in_inbox: bool,
    pub modseq: u64,
}

pub struct GmailState {
    pub messages: Vec<GmailMessage>,
    pub modseq: u64,
    /// Every command line the client sent, tag removed.
    pub commands: Vec<String>,
}

impl GmailState {
    pub fn message(&self, uid: u32) -> &GmailMessage {
        self.messages.iter().find(|m| m.uid == uid).unwrap()
    }
}

pub struct GmailFake {
    pub stream: DuplexStream,
    pub state: Arc<Mutex<GmailState>>,
}

pub fn start_gmail(options: GmailOptions) -> GmailFake {
    let (client, server) = duplex(64 * 1024);
    let mut messages = Vec::new();
    if !options.inbox_empty {
        for uid in [10, 11, 12] {
            messages.push(GmailMessage {
                uid,
                msg_id: 1_000_000 + u64::from(uid),
                in_inbox: true,
                modseq: 100 + u64::from(uid),
            });
        }
    }
    messages.push(GmailMessage {
        uid: 13,
        msg_id: 1_000_013,
        in_inbox: false,
        modseq: 90,
    });
    let state = Arc::new(Mutex::new(GmailState {
        messages,
        modseq: 200,
        commands: Vec::new(),
    }));
    let shared = Arc::clone(&state);
    tokio::spawn(async move {
        let _ = serve_gmail(server, options, shared).await;
    });
    GmailFake {
        stream: client,
        state,
    }
}

async fn serve_gmail(
    stream: DuplexStream,
    options: GmailOptions,
    state: Arc<Mutex<GmailState>>,
) -> Option<()> {
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = BufReader::new(read).lines();
    write.write_all(b"* OK Fake Gmail ready\r\n").await.ok()?;
    let mut removed = false;
    while let Ok(Some(line)) = lines.next_line().await {
        let mut parts = line.splitn(2, ' ');
        let tag = parts.next()?.to_string();
        let rest = parts.next().unwrap_or("").to_string();
        let upper = rest.to_ascii_uppercase();
        let reply = {
            let mut st = state.lock().unwrap();
            // The password must not be kept, even in a test fake.
            let kept = if upper.starts_with("LOGIN ") {
                "LOGIN".to_string()
            } else {
                rest.clone()
            };
            st.commands.push(kept);
            gmail_reply(&tag, &rest, &upper, &options, &mut st, &mut removed)
        };
        write.write_all(reply.as_bytes()).await.ok()?;
        if upper.starts_with("LOGOUT") {
            break;
        }
    }
    Some(())
}

fn gmail_reply(
    tag: &str,
    rest: &str,
    upper: &str,
    options: &GmailOptions,
    st: &mut GmailState,
    removed: &mut bool,
) -> String {
    let inbox_count = st.messages.iter().filter(|m| m.in_inbox).count() as u32;
    let all_count = st.messages.len() as u32 + options.extra_all_mail;
    if upper.starts_with("LOGIN ") {
        format!("{tag} OK LOGIN completed\r\n")
    } else if upper.starts_with("CAPABILITY") {
        format!(
            "* CAPABILITY IMAP4rev1 {}\r\n{tag} OK Success\r\n",
            options.features
        )
    } else if upper.starts_with("LIST ") {
        format!(
            "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n\
             * LIST (\\Noselect \\HasChildren) \"/\" \"[Gmail]\"\r\n\
             * LIST (\\HasNoChildren \\All) \"/\" \"{}\"\r\n\
             * LIST (\\HasNoChildren \\Sent) \"/\" \"[Gmail]/Sent Mail\"\r\n\
             * LIST (\\HasNoChildren) \"/\" \"Secret Project\"\r\n\
             {tag} OK Success\r\n",
            options.all_mail_name
        )
    } else if upper.starts_with("STATUS ") {
        let name = parse_quoted(rest).into_iter().next().unwrap_or_default();
        let messages = if name == "INBOX" {
            inbox_count
        } else if name == options.all_mail_name {
            all_count
        } else {
            2
        };
        format!(
            "* STATUS \"{name}\" (MESSAGES {messages} UNSEEN 1 HIGHESTMODSEQ {})\r\n\
             {tag} OK Success\r\n",
            st.modseq
        )
    } else if upper.starts_with("SELECT ") {
        format!(
            "* {all_count} EXISTS\r\n* FLAGS (\\Seen)\r\n\
             * OK [UIDVALIDITY 1] ok\r\n* OK [HIGHESTMODSEQ {}] ok\r\n\
             {tag} OK [READ-WRITE] SELECT completed\r\n",
            st.modseq
        )
    } else if upper.starts_with("UID SEARCH") {
        let uids: Vec<String> = st
            .messages
            .iter()
            .filter(|m| m.in_inbox && !options.search_finds_nothing)
            .map(|m| m.uid.to_string())
            .collect();
        format!("* SEARCH {}\r\n{tag} OK Success\r\n", uids.join(" "))
    } else if upper.starts_with("UID FETCH ") {
        if options.fail_fetch_while_removed && *removed {
            return format!("{tag} NO [SERVERBUG] try later\r\n");
        }
        if rest.contains(" 1:* ") {
            // Labels of every message, as the clue gathering asks for them.
            let mut out = String::new();
            for (i, m) in st.messages.iter().enumerate() {
                let mut labels: Vec<&str> = Vec::new();
                if m.in_inbox {
                    labels.push("\"\\\\Inbox\"");
                    if options.user_label_on_inbox {
                        labels.push("\"Secret Project\"");
                    }
                }
                out.push_str(&format!(
                    "* {} FETCH (UID {} X-GM-LABELS ({}))\r\n",
                    i + 1,
                    m.uid,
                    labels.join(" ")
                ));
            }
            return format!("{out}{tag} OK Success\r\n");
        }
        let uid = uid_arg(rest);
        match st.messages.iter().find(|m| m.uid == uid) {
            Some(m) => {
                let labels = if m.in_inbox { "(\"\\\\Inbox\")" } else { "()" };
                format!(
                    "* 1 FETCH (UID {} X-GM-MSGID {} X-GM-LABELS {labels} MODSEQ ({}))\r\n\
                     {tag} OK Success\r\n",
                    m.uid, m.msg_id, m.modseq
                )
            }
            None => format!("{tag} OK Success\r\n"),
        }
    } else if upper.starts_with("UID STORE ") {
        let uid = uid_arg(rest);
        let add = upper.contains(" +X-GM-LABELS");
        let bump = if options.modseq_static { 0 } else { 1 };
        st.modseq += bump;
        let modseq = st.modseq;
        if let Some(m) = st.messages.iter_mut().find(|m| m.uid == uid) {
            m.in_inbox = add;
            m.modseq += bump;
        }
        *removed = !add;
        format!("* 1 FETCH (UID {uid} MODSEQ ({modseq}))\r\n{tag} OK Success\r\n")
    } else if upper.starts_with("LOGOUT") {
        format!("* BYE Fake Gmail signing off\r\n{tag} OK LOGOUT completed\r\n")
    } else {
        format!("{tag} BAD unknown command\r\n")
    }
}

/// The UID in `UID FETCH 12 (...)` or `UID STORE 12 ...`.
fn uid_arg(rest: &str) -> u32 {
    rest.split_whitespace()
        .nth(2)
        .and_then(|n| n.parse().ok())
        .unwrap_or(0)
}
