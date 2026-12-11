//! A tiny IMAP server for tests. It lives in memory: `start` returns the
//! client's end of a pipe, and the server runs on the other end. It speaks
//! just enough to greet, take a LOGIN, and say goodbye.
//! No real mailbox and no network are involved.
//!
//! `start_gmail` further down is a richer, Gmail-strict fake.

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
// A fake that behaves like Gmail: capabilities, the full set of special-use
// folders, a selected folder, separate UID numbers for INBOX and All Mail,
// MODSEQ, X-GM-LABELS as Gmail sends them, and strict search and label
// commands. It keeps its mailbox in memory and records every command so
// tests can check what was (not) asked.
//
// Rule of thumb for strictness: a search criterion the fake does not know
// returns an empty answer, like Gmail does, instead of an error.
//
// GUESS, not yet confirmed: `X-GM-LABELS \Inbox` finds nothing in the fake
// unless `label_search_finds_inbox` is set. This is based on ONE real
// observation (`diagnose --write` on a throwaway account, commit 929bfb8:
// 2 messages carried the Inbox label, the search returned 0 hits). The cause
// on the real server is not known. Check it against the next real run.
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
    /// Opt-in, off by default: FETCH leaves the Inbox label out of the list.
    pub hide_inbox_label: bool,
    /// Opt-in, off by default: inbox messages also carry a user label.
    pub user_label_on_inbox: bool,
    /// GUESS (see above): off, so `X-GM-LABELS \Inbox` finds nothing.
    pub label_search_finds_inbox: bool,
    /// Removing a label is refused.
    pub refuse_removal: bool,
    /// Adding a label with the plain `\Inbox` form is refused (the quoted
    /// form works).
    pub refuse_restore_atom: bool,
    /// Every attempt to add a label is refused.
    pub refuse_restore: bool,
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
            hide_inbox_label: false,
            user_label_on_inbox: false,
            label_search_finds_inbox: false,
            refuse_removal: false,
            refuse_restore_atom: false,
            refuse_restore: false,
        }
    }
}

/// The two folders the fake can select.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FakeFolder {
    Inbox,
    AllMail,
}

pub struct GmailMessage {
    /// The UID in All Mail.
    pub all_uid: u32,
    /// The UID in INBOX, if the message is in the inbox. A different number
    /// space from `all_uid`.
    pub inbox_uid: Option<u32>,
    pub msg_id: u64,
    /// The Gmail conversation ID (X-GM-THRID). Gives each message its own
    /// thread unless a test sets two messages to the same number.
    /// GUESS, not yet confirmed: that Gmail answers `X-GM-THRID n` in FETCH
    /// in this shape, and that the first message of a thread has a number
    /// different from its message ID. Check against the next real
    /// `diagnose` run (step 5).
    pub thread_id: u64,
    pub in_inbox: bool,
    pub modseq: u64,
    /// Other system labels, exactly as Gmail writes them in FETCH.
    pub extra_labels: Vec<&'static str>,
}

/// One STORE the client sent.
#[derive(Clone, Debug)]
pub struct StoreCall {
    pub folder: FakeFolder,
    pub uid: u32,
    pub command: String,
}

pub struct GmailState {
    pub messages: Vec<GmailMessage>,
    pub modseq: u64,
    /// Every command line the client sent, tag removed.
    pub commands: Vec<String>,
    pub stores: Vec<StoreCall>,
    /// Commands refused because no folder was selected.
    pub unselected_refusals: u32,
    next_inbox_uid: u32,
}

impl GmailState {
    pub fn message(&self, msg_id: u64) -> &GmailMessage {
        self.messages.iter().find(|m| m.msg_id == msg_id).unwrap()
    }
}

pub struct GmailFake {
    pub stream: DuplexStream,
    pub state: Arc<Mutex<GmailState>>,
}

pub fn start_gmail(options: GmailOptions) -> GmailFake {
    let (client, server) = duplex(64 * 1024);
    let mut messages = Vec::new();
    let mut next_inbox_uid = 1;
    if !options.inbox_empty {
        for all_uid in [10u32, 11, 12] {
            messages.push(GmailMessage {
                all_uid,
                inbox_uid: Some(next_inbox_uid),
                msg_id: 1_000_000 + u64::from(all_uid),
                thread_id: 1_000_000 + u64::from(all_uid) + 5_000_000,
                in_inbox: true,
                modseq: 100 + u64::from(all_uid),
                extra_labels: if all_uid == 11 {
                    vec!["\"\\\\Important\""]
                } else {
                    Vec::new()
                },
            });
            next_inbox_uid += 1;
        }
    }
    messages.push(GmailMessage {
        all_uid: 13,
        inbox_uid: None,
        msg_id: 1_000_013,
        thread_id: 1_000_013 + 5_000_000,
        in_inbox: false,
        modseq: 90,
        extra_labels: vec!["\"\\\\Sent\""],
    });
    let state = Arc::new(Mutex::new(GmailState {
        messages,
        modseq: 200,
        commands: Vec::new(),
        stores: Vec::new(),
        unselected_refusals: 0,
        next_inbox_uid,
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

/// What one connection remembers.
struct Conn {
    /// The Inbox label was removed and not yet put back.
    removed: bool,
    selected: Option<FakeFolder>,
}

async fn serve_gmail(
    stream: DuplexStream,
    options: GmailOptions,
    state: Arc<Mutex<GmailState>>,
) -> Option<()> {
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = BufReader::new(read).lines();
    write.write_all(b"* OK Fake Gmail ready\r\n").await.ok()?;
    let mut conn = Conn {
        removed: false,
        selected: None,
    };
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
            gmail_reply(&tag, &rest, &upper, &options, &mut st, &mut conn)
        };
        write.write_all(reply.as_bytes()).await.ok()?;
        if upper.starts_with("LOGOUT") {
            break;
        }
    }
    Some(())
}

/// The messages visible in a folder with their UID there, lowest UID first.
fn visible(st: &GmailState, folder: FakeFolder) -> Vec<(u32, usize)> {
    let mut out: Vec<(u32, usize)> = st
        .messages
        .iter()
        .enumerate()
        .filter_map(|(i, m)| match folder {
            FakeFolder::AllMail => Some((m.all_uid, i)),
            FakeFolder::Inbox => m.inbox_uid.map(|u| (u, i)),
        })
        .collect();
    out.sort();
    out
}

/// The labels of a message as FETCH writes them.
fn labels_of(m: &GmailMessage, options: &GmailOptions) -> Vec<String> {
    let mut labels = Vec::new();
    if m.in_inbox {
        if !options.hide_inbox_label {
            labels.push("\"\\\\Inbox\"".to_string());
        }
        if options.user_label_on_inbox {
            labels.push("\"Secret Project\"".to_string());
        }
    }
    labels.extend(m.extra_labels.iter().map(|l| (*l).to_string()));
    labels
}

fn number(text: &str, max: u32) -> u32 {
    if text == "*" {
        max
    } else {
        text.parse().unwrap_or(0)
    }
}

/// Is `uid` in an IMAP sequence set such as `5`, `1:*` or `3,7:9`?
fn in_set(set: &str, uid: u32, max: u32) -> bool {
    set.split(',').any(|part| match part.split_once(':') {
        Some((a, b)) => {
            let (a, b) = (number(a, max), number(b, max));
            (a.min(b)..=a.max(b)).contains(&uid)
        }
        None => number(part, max) == uid,
    })
}

fn is_digits(text: &str) -> bool {
    !text.is_empty() && text.chars().all(|c| c.is_ascii_digit())
}

/// Gmail-strict search: one known criterion, written the way Gmail takes it.
/// Anything else matches nothing. Returns UIDs in the selected folder.
fn search(rest: &str, options: &GmailOptions, st: &GmailState, folder: FakeFolder) -> Vec<u32> {
    let criterion = rest.get("UID SEARCH ".len()..).unwrap_or("").trim();
    let (word, arg) = match criterion.split_once(' ') {
        Some((w, a)) => (w.to_ascii_uppercase(), a.trim()),
        None => (criterion.to_ascii_uppercase(), ""),
    };
    let rows = visible(st, folder);
    let max = rows.last().map_or(0, |r| r.0);
    let keep = |test: &dyn Fn(&GmailMessage) -> bool| -> Vec<u32> {
        rows.iter()
            .filter(|(_, i)| test(&st.messages[*i]))
            .map(|(u, _)| *u)
            .collect()
    };
    match word.as_str() {
        "ALL" if arg.is_empty() => keep(&|_| true),
        "X-GM-MSGID" if is_digits(arg) => {
            let id: u64 = arg.parse().unwrap_or(0);
            keep(&|m| m.msg_id == id)
        }
        // Thread IDs: the fake gives each message its own thread.
        "X-GM-THRID" if is_digits(arg) => {
            let id: u64 = arg.parse().unwrap_or(0);
            keep(&|m| m.thread_id == id)
        }
        "UID" if !arg.is_empty() => rows
            .iter()
            .filter(|(u, _)| in_set(arg, *u, max))
            .map(|(u, _)| *u)
            .collect(),
        "X-GM-LABELS" => match arg {
            "\\Inbox" | "\"\\\\Inbox\"" if options.label_search_finds_inbox => {
                keep(&|m| m.in_inbox)
            }
            "\"Secret Project\"" if options.user_label_on_inbox => keep(&|m| m.in_inbox),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// How a label was written in a STORE command.
#[derive(PartialEq, Eq)]
enum LabelForm {
    /// `\Inbox`
    Atom,
    /// `"\\Inbox"`
    Quoted,
    /// Anything else. Not the system Inbox label.
    Other,
}

fn label_form(rest: &str) -> LabelForm {
    let inner = match (rest.find('('), rest.rfind(')')) {
        (Some(a), Some(b)) if a < b => rest[a + 1..b].trim(),
        _ => "",
    };
    match inner {
        "\\Inbox" => LabelForm::Atom,
        "\"\\\\Inbox\"" => LabelForm::Quoted,
        _ => LabelForm::Other,
    }
}

fn gmail_reply(
    tag: &str,
    rest: &str,
    upper: &str,
    options: &GmailOptions,
    st: &mut GmailState,
    conn: &mut Conn,
) -> String {
    let inbox_count = st.messages.iter().filter(|m| m.in_inbox).count() as u32;
    let all_count = st.messages.len() as u32 + options.extra_all_mail;
    let needs_folder = upper.starts_with("UID ");
    let folder = match (needs_folder, conn.selected) {
        (true, None) => {
            st.unselected_refusals += 1;
            return format!("{tag} BAD [CLIENTBUG] Command received in Invalid state.\r\n");
        }
        (_, f) => f.unwrap_or(FakeFolder::AllMail),
    };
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
             * LIST (\\All \\HasNoChildren) \"/\" \"{}\"\r\n\
             * LIST (\\Drafts \\HasNoChildren) \"/\" \"[Gmail]/Drafts\"\r\n\
             * LIST (\\HasNoChildren \\Important) \"/\" \"[Gmail]/Important\"\r\n\
             * LIST (\\HasNoChildren \\Sent) \"/\" \"[Gmail]/Sent Mail\"\r\n\
             * LIST (\\HasNoChildren \\Junk) \"/\" \"[Gmail]/Spam\"\r\n\
             * LIST (\\Flagged \\HasNoChildren) \"/\" \"[Gmail]/Starred\"\r\n\
             * LIST (\\HasNoChildren \\Trash) \"/\" \"[Gmail]/Bin\"\r\n\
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
    } else if upper.starts_with("SELECT ") || upper.starts_with("EXAMINE ") {
        let name = parse_quoted(rest).into_iter().next().unwrap_or_default();
        let (picked, count) = if name == "INBOX" {
            (FakeFolder::Inbox, inbox_count)
        } else if name == options.all_mail_name {
            (FakeFolder::AllMail, all_count)
        } else {
            return format!("{tag} NO [NONEXISTENT] Unknown Mailbox\r\n");
        };
        conn.selected = Some(picked);
        let mode = if upper.starts_with("SELECT ") {
            "READ-WRITE] SELECT"
        } else {
            "READ-ONLY] EXAMINE"
        };
        format!(
            "* {count} EXISTS\r\n* FLAGS (\\Seen)\r\n\
             * OK [UIDVALIDITY 1] ok\r\n* OK [HIGHESTMODSEQ {}] ok\r\n\
             {tag} OK [{mode} completed\r\n",
            st.modseq
        )
    } else if upper.starts_with("UID SEARCH") {
        let uids: Vec<String> = search(rest, options, st, folder)
            .iter()
            .map(u32::to_string)
            .collect();
        if uids.is_empty() {
            format!("* SEARCH\r\n{tag} OK Success\r\n")
        } else {
            format!("* SEARCH {}\r\n{tag} OK Success\r\n", uids.join(" "))
        }
    } else if upper.starts_with("UID FETCH ") {
        if options.fail_fetch_while_removed && conn.removed {
            return format!("{tag} NO [SERVERBUG] try later\r\n");
        }
        let set = rest.split_whitespace().nth(2).unwrap_or("");
        let rows = visible(st, folder);
        let max = rows.last().map_or(0, |r| r.0);
        let mut out = String::new();
        for (seq, (uid, i)) in rows.iter().enumerate() {
            if !in_set(set, *uid, max) {
                continue;
            }
            let m = &st.messages[*i];
            let mut items = format!("UID {uid}");
            if upper.contains("X-GM-MSGID") {
                items.push_str(&format!(" X-GM-MSGID {}", m.msg_id));
            }
            if upper.contains("X-GM-THRID") {
                items.push_str(&format!(" X-GM-THRID {}", m.thread_id));
            }
            if upper.contains("X-GM-LABELS") {
                items.push_str(&format!(
                    " X-GM-LABELS ({})",
                    labels_of(m, options).join(" ")
                ));
            }
            if upper.contains("MODSEQ") {
                items.push_str(&format!(" MODSEQ ({})", m.modseq));
            }
            out.push_str(&format!("* {} FETCH ({items})\r\n", seq + 1));
        }
        format!("{out}{tag} OK Success\r\n")
    } else if upper.starts_with("UID STORE ") {
        let words: Vec<&str> = rest.split_whitespace().collect();
        let uid: u32 = words.get(2).and_then(|n| n.parse().ok()).unwrap_or(0);
        let add = match words.get(3).map(|w| w.to_ascii_uppercase()).as_deref() {
            Some("+X-GM-LABELS") => true,
            Some("-X-GM-LABELS") => false,
            _ => return format!("{tag} BAD [CLIENTBUG] Could not parse command\r\n"),
        };
        let form = label_form(rest);
        st.stores.push(StoreCall {
            folder,
            uid,
            command: rest.to_string(),
        });
        let refused = (!add && options.refuse_removal)
            || add
                && (options.refuse_restore
                    || (options.refuse_restore_atom && form == LabelForm::Atom));
        if refused {
            return format!("{tag} NO [SERVERBUG] try later\r\n");
        }
        let target = visible(st, folder)
            .into_iter()
            .find(|(u, _)| *u == uid)
            .map(|(_, i)| i);
        let mut seq = 0;
        if let (Some(i), true) = (target, form != LabelForm::Other) {
            let bump = if options.modseq_static { 0 } else { 1 };
            st.modseq += bump;
            seq = i + 1;
            let fresh_uid = st.next_inbox_uid;
            let m = &mut st.messages[i];
            m.modseq += bump;
            m.in_inbox = add;
            if add {
                m.inbox_uid = Some(fresh_uid);
            } else {
                m.inbox_uid = None;
            }
            if add {
                st.next_inbox_uid += 1;
            }
            conn.removed = !add;
        }
        let modseq = st.modseq;
        if seq == 0 {
            format!("{tag} OK Success\r\n")
        } else {
            format!("* {seq} FETCH (UID {uid} MODSEQ ({modseq}))\r\n{tag} OK Success\r\n")
        }
    } else if upper.starts_with("LOGOUT") {
        format!("* BYE Fake Gmail signing off\r\n{tag} OK LOGOUT completed\r\n")
    } else {
        format!("{tag} BAD unknown command\r\n")
    }
}
