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
    /// GUESS: `UID SEARCH X-GM-RAW` is answered with NO.
    pub refuse_raw_search: bool,
    /// Removing a label is refused.
    pub refuse_removal: bool,
    /// Adding a label with the plain `\Inbox` form is refused (the quoted
    /// form works).
    pub refuse_restore_atom: bool,
    /// Every attempt to add a label is refused.
    pub refuse_restore: bool,
    /// A FETCH that names one of these UIDs is refused as a whole, like a
    /// message the server cannot serve.
    pub fail_uids: Vec<u32>,
    /// The connection is closed, without an answer, when this many metadata
    /// fetches (BODYSTRUCTURE) have already been served.
    pub drop_after_meta_fetches: Option<usize>,
    /// The first metadata fetch silently leaves this UID out of its answer,
    /// as a stream that ends early would.
    pub omit_once_uid: Option<u32>,
    /// The connection is closed, without an answer, at the first NOOP.
    pub drop_on_noop: bool,
    /// The UIDVALIDITY that SELECT and EXAMINE report.
    pub uid_validity: u32,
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
            refuse_raw_search: false,
            refuse_removal: false,
            refuse_restore_atom: false,
            refuse_restore: false,
            fail_uids: Vec::new(),
            drop_after_meta_fetches: None,
            omit_once_uid: None,
            drop_on_noop: false,
            uid_validity: 1,
        }
    }
}

/// The folders the fake can select.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FakeFolder {
    Inbox,
    AllMail,
    /// Step 14b. GUESS: everything about it (see `gmail_reply`).
    Trash,
}

pub struct GmailMessage {
    /// The UID in All Mail.
    pub all_uid: u32,
    /// The UID in INBOX, if the message is in the inbox. A different number
    /// space from `all_uid`.
    pub inbox_uid: Option<u32>,
    /// The UID in Trash while the message is there. A different number space
    /// from `all_uid`.
    pub trash_uid: u32,
    pub msg_id: u64,
    /// The Gmail conversation ID (X-GM-THRID). Confirmed by a real Gmail run
    /// (step 5): FETCH answers `X-GM-THRID n`, a reply shares the thread ID of
    /// the message it answers, and the first message of a thread has a thread
    /// ID equal to its own message ID (3 of 4 real messages).
    pub thread_id: u64,
    pub in_inbox: bool,
    pub modseq: u64,
    /// Other system labels, exactly as Gmail writes them in FETCH.
    pub extra_labels: Vec<&'static str>,
    /// IMAP flags such as `\\Seen`, as written in FETCH.
    pub flags: Vec<&'static str>,
    /// `INTERNALDATE`, in IMAP's `dd-Mon-yyyy hh:mm:ss +zzzz` form.
    pub internal_date: String,
    /// Header lines of the message, name and value.
    pub headers: Vec<(String, String)>,
    /// The parts of the message, in order. One part is a plain message; more
    /// than one is a multipart message. Section numbers are 1, 2, ...
    pub parts: Vec<FakePart>,
    /// The words of the `category:` searches that find this message while it
    /// is in the inbox. GUESS beyond the word itself: the real run showed one
    /// mail can be in two.
    pub categories: Vec<&'static str>,
}

/// One part of a fake message. `body` is stored the way the server holds it,
/// already transfer-encoded (and ASCII or UTF-8, so the fake can print it).
#[derive(Clone, Debug)]
pub struct FakePart {
    pub content_type: &'static str,
    pub charset: &'static str,
    pub encoding: &'static str,
    pub body: String,
    /// Set for an attachment. The fake never needs the name for a path.
    pub attachment_name: Option<String>,
    /// A picture that belongs inside the text (`Content-ID`, inline).
    pub inline: bool,
}

impl FakePart {
    pub fn text(content_type: &'static str, body: &str) -> Self {
        Self {
            content_type,
            charset: "UTF-8",
            encoding: "7BIT",
            body: body.to_string(),
            attachment_name: None,
            inline: false,
        }
    }

    pub fn attachment(name: &str, size: usize) -> Self {
        Self {
            content_type: "application/pdf",
            charset: "",
            encoding: "BASE64",
            body: "QQ==".repeat(size / 4),
            attachment_name: Some(name.to_string()),
            inline: false,
        }
    }
}

impl GmailMessage {
    /// A message that is only in All Mail, with a plain text body.
    pub fn simple(all_uid: u32, msg_id: u64, thread_id: u64) -> Self {
        Self {
            all_uid,
            inbox_uid: None,
            trash_uid: 0,
            msg_id,
            thread_id,
            in_inbox: false,
            modseq: 50,
            extra_labels: Vec::new(),
            categories: Vec::new(),
            flags: vec!["\\Seen"],
            internal_date: format!("{:02}-Nov-2026 10:00:00 +0000", 1 + all_uid % 28),
            headers: vec![
                ("Subject".to_string(), format!("Subject {msg_id}")),
                (
                    "From".to_string(),
                    "Sender <sender@example.test>".to_string(),
                ),
                ("To".to_string(), "someone@example.test".to_string()),
                (
                    "Date".to_string(),
                    "Sun, 01 Nov 2026 10:00:00 +0000".to_string(),
                ),
                ("Message-ID".to_string(), format!("<{msg_id}@example.test>")),
            ],
            parts: vec![FakePart::text(
                "text/plain",
                &format!("Body of {msg_id}\r\n"),
            )],
        }
    }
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
    /// The user's folders in `LIST`: attributes, and the name as written
    /// between the quotes (UTF-7 and IMAP escapes included).
    pub labels: Vec<(&'static str, &'static str)>,
    /// `LIST` sends its lines and then answers NO.
    pub refuse_list: bool,
    /// Step 14: `LIST` shows no `\Junk` folder.
    pub hide_junk: bool,
    /// The search for this category is answered with NO.
    pub refuse_category: Option<&'static str>,
    /// Every command line the client sent, tag removed.
    pub commands: Vec<String>,
    pub stores: Vec<StoreCall>,
    /// Commands refused because no folder was selected.
    pub unselected_refusals: u32,
    /// FETCH commands that read a body section without PEEK, which marks the
    /// message read on a real server.
    pub non_peek_fetches: u32,
    /// Every body section the client asked for: (UID, section as sent).
    pub sections_fetched: Vec<(u32, String)>,
    /// How many metadata fetches (BODYSTRUCTURE) were served.
    pub meta_fetches: usize,
    omitted_once: bool,
    next_inbox_uid: u32,
    /// While set, every FETCH that reads messages is refused as a download
    /// limit would be. GUESS: the words of the refusal are made up, because
    /// the real throttling answer has never been seen (see docs/gmail-notes.md,
    /// step 7a). Tests may switch it off to say "Gmail has recovered".
    pub throttled: bool,
    /// Every byte the server wrote, greeting included. What a client that
    /// counts what it reads should arrive at.
    pub bytes_written: u64,
    /// Mail that left All Mail (trash), kept so `untrash` can bring it back.
    pub trash: Vec<GmailMessage>,
    /// Added to the size EXAMINE reports, without any message to list: a
    /// listing that comes up short.
    pub phantom_exists: u32,
    /// After a `CHANGEDSINCE` fetch is answered, the mailbox number moves by
    /// this much: something changed while the client was working.
    pub bump_after_changedsince: u64,
    never_returned: Option<u64>,
    /// Lines waiting to be written to a connection that is in IDLE (step 8b).
    /// Dropped when any other command arrives.
    pub pushes: Vec<String>,
    /// Mail that arrives while the next `CHANGEDSINCE` fetch is answered: the
    /// answer does not hold it, and `EXISTS` is sent inside the answer.
    pub mail_during_check: u32,
    /// A flag change in the same window, sent as a `FETCH` line.
    pub flags_during_check: Option<(u64, Vec<&'static str>)>,
    /// Mail that arrives as `IDLE` starts: `EXISTS` is sent before the
    /// continuation line.
    pub mail_at_idle_start: u32,
    /// Sends an `EXISTS` with every `CHANGEDSINCE` answer (a noisy server).
    pub exists_on_every_check: bool,
    /// Connections in IDLE right now.
    pub idling: u32,
    /// Connections served so far, the first one included.
    pub connections: u32,
    /// Step 13: flag STOREs, label STOREs and MOVEs for these messages are
    /// answered NO. GUESS: a real refusal has never been seen.
    pub refuse_changes: Vec<u64>,
    /// The same commands are answered OK and do nothing.
    pub ignore_changes: Vec<u64>,
    /// This many changes are made and then the connection ends with no answer.
    pub lose_replies: u32,
    /// Step 14b, all GUESS. The name of the folder marked `\Trash`.
    pub trash_name: &'static str,
    /// `LIST` shows no `\Trash` folder and it cannot be selected.
    pub hide_trash: bool,
    /// The UIDVALIDITY that Trash reports.
    pub trash_validity: u32,
    /// A move out of Trash to the Inbox adds the Inbox label. GUESS: on.
    pub move_adds_inbox: bool,
    /// Adding the Inbox label with STORE is refused (other changes are not).
    pub refuse_inbox_label: bool,
    /// Every command that could write while Trash was selected, other than the
    /// move to the Inbox: there should never be one.
    pub trash_writes: Vec<String>,
    next_trash_uid: u32,
    epoch: u64,
    dead_before: u64,
    silent_before: u64,
}

impl GmailState {
    /// The size EXAMINE reports for All Mail.
    pub fn all_mail_count(&self) -> u32 {
        self.messages.len() as u32 + self.phantom_exists
    }

    /// The position of a message in All Mail (1 is the lowest UID).
    fn seq_of(&self, msg_id: u64) -> usize {
        let mut uids: Vec<(u32, u64)> = self
            .messages
            .iter()
            .map(|m| (m.all_uid, m.msg_id))
            .collect();
        uids.sort();
        uids.iter().position(|(_, id)| *id == msg_id).unwrap() + 1
    }

    /// Queues a line for a connection in IDLE. Shapes follow the 8-0 real run:
    /// `EXISTS`, `EXPUNGE`, and `FETCH (UID FLAGS MODSEQ)` with no labels. The
    /// wording of the IDLE continuation and its OK is a GUESS, to be checked in
    /// the step 8b real run.
    pub fn push_line(&mut self, line: &str) {
        self.pushes.push(format!("{line}\r\n"));
    }

    /// What happens while a `CHANGEDSINCE` answer is on its way: the lines go
    /// in front of the tagged end of the answer.
    fn add_lines_during_check(&mut self, reply: &mut String) {
        let mut lines = String::new();
        let arriving = std::mem::take(&mut self.mail_during_check);
        if arriving > 0 {
            self.arrive(arriving);
        }
        if arriving > 0 || self.exists_on_every_check {
            lines.push_str(&format!("* {} EXISTS\r\n", self.all_mail_count()));
        }
        if let Some((msg_id, flags)) = self.flags_during_check.take() {
            self.push_flag_change(msg_id, &flags);
            lines.push_str(&self.pushes.pop().expect("just pushed"));
        }
        let end = reply.trim_end().rfind("\r\n").map_or(0, |at| at + 2);
        reply.insert_str(end, &lines);
    }

    /// Mail arrives and Gmail pushes the new size.
    pub fn push_new_mail(&mut self, count: u32) -> Vec<u64> {
        let ids = self.arrive(count);
        let n = self.all_mail_count();
        self.push_line(&format!("* {n} EXISTS"));
        ids
    }

    /// Flags change and Gmail pushes a FETCH with UID, FLAGS and MODSEQ only.
    pub fn push_flag_change(&mut self, msg_id: u64, flags: &[&'static str]) {
        self.set_flags(msg_id, flags);
        let seq = self.seq_of(msg_id);
        let m = self.message(msg_id);
        let line = format!(
            "* {seq} FETCH (UID {} FLAGS ({}) MODSEQ ({}))",
            m.all_uid,
            m.flags.join(" "),
            m.modseq
        );
        self.push_line(&line);
    }

    /// Mail leaves All Mail; Gmail pushes EXPUNGE and the new size.
    pub fn push_trash(&mut self, msg_id: u64) {
        let seq = self.seq_of(msg_id);
        self.trash_message(msg_id);
        self.push_line(&format!("* {seq} EXPUNGE"));
        let n = self.all_mail_count();
        self.push_line(&format!("* {n} EXISTS"));
    }

    /// Mail comes back to All Mail; Gmail pushes the new size.
    pub fn push_untrash(&mut self, msg_id: u64) {
        self.untrash(msg_id);
        let n = self.all_mail_count();
        self.push_line(&format!("* {n} EXISTS"));
    }

    /// Every connection open now is closed by the server, with no goodbye.
    /// Connections made afterwards work.
    pub fn drop_connections(&mut self) {
        self.epoch += 1;
        self.dead_before = self.epoch;
    }

    /// Every connection open now goes silent: it reads and never answers or
    /// pushes, like a link that died while the computer slept.
    pub fn stall_connections(&mut self) {
        self.epoch += 1;
        self.silent_before = self.epoch;
    }

    /// Moves the mailbox number without changing any message.
    pub fn move_mailbox_number(&mut self, by: u64) {
        self.modseq += by;
    }

    /// Mail arrives: unread, in All Mail only, with a number above every
    /// number the client has seen. Returns the Gmail IDs.
    pub fn arrive(&mut self, count: u32) -> Vec<u64> {
        let top = self
            .messages
            .iter()
            .chain(&self.trash)
            .map(|m| m.all_uid)
            .max()
            .unwrap_or(0);
        let mut ids = Vec::new();
        for uid in top + 1..=top + count {
            let id = 3_000_000 + u64::from(uid);
            let mut m = GmailMessage::simple(uid, id, id);
            m.flags = Vec::new();
            self.modseq += 1;
            m.modseq = self.modseq;
            self.messages.push(m);
            ids.push(id);
        }
        ids
    }

    /// A change to one message: the mailbox number and the message's number
    /// both move.
    fn touch(&mut self, msg_id: u64) -> &mut GmailMessage {
        self.modseq += 1;
        let modseq = self.modseq;
        let m = self
            .messages
            .iter_mut()
            .find(|m| m.msg_id == msg_id)
            .unwrap();
        m.modseq = modseq;
        m
    }

    /// A change to the message with this UID, nothing else.
    pub fn touch_by_uid(&mut self, uid: u32) {
        let id = self.by_uid(uid).msg_id;
        self.touch(id);
    }

    /// From now on every metadata FETCH leaves this message out, even when it
    /// is asked for alone, until `return_again`.
    pub fn fail_to_return(&mut self, msg_id: u64) {
        self.never_returned = Some(msg_id);
    }

    pub fn return_again(&mut self) {
        self.never_returned = None;
    }

    pub fn set_flags(&mut self, msg_id: u64, flags: &[&'static str]) {
        self.touch(msg_id).flags = flags.to_vec();
    }

    /// Replaces the extra labels, written the way FETCH writes them.
    pub fn set_labels(&mut self, msg_id: u64, labels: &[&'static str]) {
        self.touch(msg_id).extra_labels = labels.to_vec();
    }

    /// The Inbox label goes away (archive).
    pub fn archive(&mut self, msg_id: u64) {
        let m = self.touch(msg_id);
        m.in_inbox = false;
        m.inbox_uid = None;
    }

    /// The message leaves All Mail.
    pub fn trash_message(&mut self, msg_id: u64) {
        self.modseq += 1;
        let at = self
            .messages
            .iter()
            .position(|m| m.msg_id == msg_id)
            .unwrap();
        let mut m = self.messages.remove(at);
        m.in_inbox = false;
        m.inbox_uid = None;
        m.trash_uid = self.next_trash_uid;
        self.next_trash_uid += 1;
        self.trash.push(m);
    }

    /// A message that is in Trash and was never in All Mail here. `minutes`
    /// decides its date: a higher number is newer.
    pub fn add_trashed(&mut self, msg_id: u64, thread_id: u64, minutes: u32) {
        let mut m = GmailMessage::simple(0, msg_id, thread_id);
        m.internal_date = format!(
            "{:02}-Nov-2026 {:02}:{:02}:00 +0000",
            1 + (minutes / 1440) % 28,
            (minutes / 60) % 24,
            minutes % 60
        );
        m.trash_uid = self.next_trash_uid;
        self.next_trash_uid += 1;
        self.trash.push(m);
    }

    /// The message in Trash with this ID.
    pub fn trashed(&mut self, msg_id: u64) -> &mut GmailMessage {
        self.trash.iter_mut().find(|m| m.msg_id == msg_id).unwrap()
    }

    /// Gmail purges the message from Trash for good.
    pub fn purge(&mut self, msg_id: u64) {
        self.trash.retain(|m| m.msg_id != msg_id);
    }

    /// Trash is reset: every UID in it changes and UIDVALIDITY moves.
    pub fn renumber_trash(&mut self) {
        self.trash_validity += 1;
        for m in &mut self.trash {
            m.trash_uid = self.next_trash_uid;
            self.next_trash_uid += 1;
        }
    }

    /// Does a message with this ID sit in Trash?
    pub fn is_trashed(&self, msg_id: u64) -> bool {
        self.trash.iter().any(|m| m.msg_id == msg_id)
    }

    /// The message is back in All Mail, with a new UID.
    pub fn untrash(&mut self, msg_id: u64) {
        let at = self.trash.iter().position(|m| m.msg_id == msg_id).unwrap();
        let mut m = self.trash.remove(at);
        let top = self
            .messages
            .iter()
            .chain(&self.trash)
            .map(|x| x.all_uid)
            .max()
            .unwrap_or(0)
            .max(m.all_uid);
        m.all_uid = top + 1;
        self.modseq += 1;
        m.modseq = self.modseq;
        self.messages.push(m);
    }

    pub fn message(&self, msg_id: u64) -> &GmailMessage {
        self.messages.iter().find(|m| m.msg_id == msg_id).unwrap()
    }

    /// Adds `count` plain messages to All Mail with UIDs after the highest one.
    /// Each is the first message of its own thread.
    pub fn add_simple(&mut self, count: u32) {
        let top = self.messages.iter().map(|m| m.all_uid).max().unwrap_or(0);
        for uid in top + 1..=top + count {
            let id = 2_000_000 + u64::from(uid);
            self.messages.push(GmailMessage::simple(uid, id, id));
        }
    }

    /// Gmail's own copy of a sent message arriving in All Mail (step 19).
    pub fn add_sent_copy(&mut self, message_id: &str) {
        let top = self.messages.iter().map(|m| m.all_uid).max().unwrap_or(0) + 1;
        let id = 3_000_000 + u64::from(top);
        let mut m = GmailMessage::simple(top, id, id);
        for (name, value) in &mut m.headers {
            if name == "Message-ID" {
                *value = message_id.to_string();
            }
        }
        self.messages.push(m);
    }

    /// The message with this UID in All Mail.
    pub fn by_uid(&mut self, uid: u32) -> &mut GmailMessage {
        self.messages.iter_mut().find(|m| m.all_uid == uid).unwrap()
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
            let msg_id = 1_000_000 + u64::from(all_uid);
            // Real Gmail shape: the first message of a thread has a thread ID
            // equal to its message ID, and a reply shares the thread ID of the
            // message it answers. Message 12 answers message 11.
            let thread_id = if all_uid == 12 { 1_000_011 } else { msg_id };
            let mut message = GmailMessage::simple(all_uid, msg_id, thread_id);
            message.inbox_uid = Some(next_inbox_uid);
            message.in_inbox = true;
            message.modseq = 100 + u64::from(all_uid);
            if all_uid == 11 {
                message.extra_labels = vec!["\"\\\\Important\""];
                message.flags = Vec::new();
            }
            if all_uid == 12 {
                message.flags = vec!["\\Seen", "\\Flagged"];
            }
            messages.push(message);
            next_inbox_uid += 1;
        }
    }
    let mut sent = GmailMessage::simple(13, 1_000_013, 1_000_013);
    sent.modseq = 90;
    sent.extra_labels = vec!["\"\\\\Sent\""];
    messages.push(sent);
    let state = Arc::new(Mutex::new(GmailState {
        messages,
        modseq: 200,
        labels: vec![("\\HasNoChildren", "Secret Project")],
        refuse_list: false,
        hide_junk: false,
        refuse_category: None,
        commands: Vec::new(),
        stores: Vec::new(),
        unselected_refusals: 0,
        non_peek_fetches: 0,
        sections_fetched: Vec::new(),
        meta_fetches: 0,
        omitted_once: false,
        next_inbox_uid,
        throttled: false,
        bytes_written: 0,
        trash: Vec::new(),
        phantom_exists: 0,
        bump_after_changedsince: 0,
        never_returned: None,
        pushes: Vec::new(),
        mail_during_check: 0,
        flags_during_check: None,
        mail_at_idle_start: 0,
        exists_on_every_check: false,
        idling: 0,
        connections: 0,
        refuse_changes: Vec::new(),
        ignore_changes: Vec::new(),
        lose_replies: 0,
        trash_name: "[Gmail]/Bin",
        hide_trash: false,
        trash_validity: 7,
        move_adds_inbox: true,
        refuse_inbox_label: false,
        trash_writes: Vec::new(),
        next_trash_uid: 700,
        epoch: 0,
        dead_before: 0,
        silent_before: 0,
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

/// A second connection to a mailbox that already exists, as after a restart:
/// the mail, the numbers and the recorded commands are those of `state`.
pub fn connect_again(state: &Arc<Mutex<GmailState>>, options: GmailOptions) -> DuplexStream {
    let (client, server) = duplex(64 * 1024);
    let shared = Arc::clone(state);
    tokio::spawn(async move {
        let _ = serve_gmail(server, options, shared).await;
    });
    client
}

/// What one connection remembers.
struct Conn {
    /// The Inbox label was removed and not yet put back.
    removed: bool,
    selected: Option<FakeFolder>,
    /// The tag of the IDLE command this connection is in, if any.
    idle_tag: Option<String>,
}

async fn serve_gmail(
    stream: DuplexStream,
    options: GmailOptions,
    state: Arc<Mutex<GmailState>>,
) -> Option<()> {
    let (read, mut write) = tokio::io::split(stream);
    let mut lines = BufReader::new(read).lines();
    let greeting = b"* OK Fake Gmail ready\r\n";
    let epoch = {
        let mut st = state.lock().unwrap();
        st.bytes_written += greeting.len() as u64;
        st.connections += 1;
        st.epoch
    };
    write.write_all(greeting).await.ok()?;
    let mut conn = Conn {
        removed: false,
        selected: None,
        idle_tag: None,
    };
    let result = serve_loop(&mut lines, &mut write, &options, &state, &mut conn, epoch).await;
    if conn.idle_tag.is_some() {
        state.lock().unwrap().idling -= 1;
    }
    result
}

async fn serve_loop(
    lines: &mut tokio::io::Lines<BufReader<tokio::io::ReadHalf<DuplexStream>>>,
    write: &mut tokio::io::WriteHalf<DuplexStream>,
    options: &GmailOptions,
    state: &Arc<Mutex<GmailState>>,
    conn: &mut Conn,
    epoch: u64,
) -> Option<()> {
    loop {
        // Closed or silenced from outside? Anything to push while idling?
        let (dead, silent, pushes) = {
            let mut st = state.lock().unwrap();
            let dead = epoch < st.dead_before;
            let silent = epoch < st.silent_before;
            let pushes = if conn.idle_tag.is_some() && !silent {
                std::mem::take(&mut st.pushes)
            } else {
                Vec::new()
            };
            let bytes: usize = pushes.iter().map(String::len).sum();
            st.bytes_written += bytes as u64;
            (dead, silent, pushes)
        };
        if dead {
            return Some(());
        }
        for line in pushes {
            write.write_all(line.as_bytes()).await.ok()?;
        }
        // Wake up now and then to look again; reading is cancel safe.
        let line = tokio::select! {
            read = lines.next_line() => match read {
                Ok(Some(line)) => line,
                _ => return Some(()),
            },
            () = tokio::time::sleep(std::time::Duration::from_millis(10)) => continue,
        };
        if silent {
            continue;
        }
        // The end of IDLE has no tag.
        if line.eq_ignore_ascii_case("DONE") {
            let reply = {
                let mut st = state.lock().unwrap();
                st.commands.push("DONE".to_string());
                conn.idle_tag.take().map(|tag| {
                    st.idling -= 1;
                    let reply = format!("{tag} OK IDLE terminated\r\n");
                    st.bytes_written += reply.len() as u64;
                    reply
                })
            };
            if let Some(reply) = reply {
                write.write_all(reply.as_bytes()).await.ok()?;
            }
            continue;
        }
        let mut parts = line.splitn(2, ' ');
        let tag = parts.next()?.to_string();
        let rest = parts.next().unwrap_or("").to_string();
        let upper = rest.to_ascii_uppercase();
        if upper == "IDLE" {
            let early = {
                let mut st = state.lock().unwrap();
                st.commands.push(rest.clone());
                st.idling += 1;
                let mut early = String::new();
                let arriving = std::mem::take(&mut st.mail_at_idle_start);
                if arriving > 0 {
                    st.arrive(arriving);
                    early = format!("* {} EXISTS\r\n", st.all_mail_count());
                }
                early.push_str("+ idling\r\n");
                st.bytes_written += early.len() as u64;
                early
            };
            conn.idle_tag = Some(tag);
            write.write_all(early.as_bytes()).await.ok()?;
            continue;
        }
        let reply = {
            let mut st = state.lock().unwrap();
            // Pushes that nobody was idle for are not repeated later.
            st.pushes.clear();
            // The password must not be kept, even in a test fake.
            let kept = if upper.starts_with("LOGIN ") {
                "LOGIN".to_string()
            } else {
                rest.clone()
            };
            st.commands.push(kept);
            let is_meta = upper.starts_with("UID FETCH ") && upper.contains("BODYSTRUCTURE");
            if is_meta
                && options
                    .drop_after_meta_fetches
                    .is_some_and(|limit| st.meta_fetches >= limit)
            {
                // The connection ends with no answer.
                return Some(());
            }
            if upper.starts_with("NOOP") && options.drop_on_noop {
                return Some(());
            }
            if is_meta {
                st.meta_fetches += 1;
            }
            let mut reply = gmail_reply(&tag, &rest, &upper, options, &mut st, conn);
            if upper.contains("CHANGEDSINCE") {
                st.add_lines_during_check(&mut reply);
            }
            st.bytes_written += reply.len() as u64;
            if is_change(&upper) && st.lose_replies > 0 {
                st.lose_replies -= 1;
                return Some(());
            }
            reply
        };
        write.write_all(reply.as_bytes()).await.ok()?;
        if upper.starts_with("LOGOUT") {
            return Some(());
        }
    }
}

/// Waits until `check` is true of the state, or panics after `secs` seconds.
pub async fn wait_for(
    state: &Arc<Mutex<GmailState>>,
    secs: u64,
    what: &str,
    check: impl Fn(&GmailState) -> bool,
) {
    let end = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while !check(&state.lock().unwrap()) {
        assert!(
            std::time::Instant::now() < end,
            "timed out waiting for: {what}"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// The messages visible in a folder with their UID there, lowest UID first.
fn visible(st: &GmailState, folder: FakeFolder) -> Vec<(u32, usize)> {
    let mut out: Vec<(u32, usize)> = st
        .messages
        .iter()
        .enumerate()
        .filter_map(|(i, m)| match folder {
            FakeFolder::AllMail | FakeFolder::Trash => Some((m.all_uid, i)),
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
        // Thread IDs: messages of one thread share the number.
        "X-GM-THRID" if is_digits(arg) => {
            let id: u64 = arg.parse().unwrap_or(0);
            keep(&|m| m.thread_id == id)
        }
        "UID" if !arg.is_empty() => rows
            .iter()
            .filter(|(u, _)| in_set(arg, *u, max))
            .map(|(u, _)| *u)
            .collect(),
        // GUESS (step 19, checked by M19-4a): `rfc822msgid:` finds a message by
        // its Message-ID header, with or without the angle brackets.
        "X-GM-RAW" if arg.trim_matches('"').starts_with("rfc822msgid:") => {
            let wanted = arg
                .trim_matches('"')
                .trim_start_matches("rfc822msgid:")
                .trim_matches(|c| c == '<' || c == '>')
                .to_string();
            keep(&|m| {
                m.headers.iter().any(|(n, v)| {
                    n.eq_ignore_ascii_case("message-id")
                        && v.trim().trim_matches(|c| c == '<' || c == '>') == wanted
                })
            })
        }
        "X-GM-RAW" => {
            let word = arg
                .trim_matches('"')
                .strip_prefix("in:inbox category:")
                .unwrap_or("");
            keep(&|m| m.in_inbox && m.categories.contains(&word))
        }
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

/// The body sections a FETCH asks for: (was PEEK used, section text). The
/// section is upper case, as Gmail writes it back.
fn body_sections(upper: &str) -> Vec<(bool, String)> {
    let bytes = upper.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < bytes.len() {
        let (peek, skip) = if bytes[i..].starts_with(b"BODY.PEEK[") {
            (true, 10)
        } else if bytes[i..].starts_with(b"BODY[") {
            (false, 5)
        } else {
            i += 1;
            continue;
        };
        let Some(end) = upper[i + skip..].find(']') else {
            break;
        };
        out.push((peek, upper[i + skip..i + skip + end].to_string()));
        i += skip + end + 1;
    }
    out
}

/// The `<from.count>` after `BODY.PEEK[section]`, if there is one.
fn partial_range(upper: &str, section: &str) -> Option<(usize, usize)> {
    let at = upper.find(&format!("[{section}]<"))? + section.len() + 3;
    let (from, rest) = upper[at..].split_once('.')?;
    let (count, _) = rest.split_once('>')?;
    Some((from.parse().ok()?, count.parse().ok()?))
}

/// The bytes of one section: `HEADER`, `HEADER.FIELDS (...)`, or a part
/// number such as `1` or `2`.
fn section_data(m: &GmailMessage, section: &str) -> Option<String> {
    if let Some(list) = section.strip_prefix("HEADER.FIELDS (") {
        let wanted: Vec<&str> = list.trim_end_matches(')').split_whitespace().collect();
        let mut text = String::new();
        for (name, value) in &m.headers {
            if wanted.iter().any(|w| w.eq_ignore_ascii_case(name)) {
                text.push_str(&format!("{name}: {value}\r\n"));
            }
        }
        text.push_str("\r\n");
        return Some(text);
    }
    if section == "HEADER" {
        let mut text = String::new();
        for (name, value) in &m.headers {
            text.push_str(&format!("{name}: {value}\r\n"));
        }
        text.push_str("\r\n");
        return Some(text);
    }
    let number: usize = section.parse().ok()?;
    m.parts.get(number.checked_sub(1)?).map(|p| p.body.clone())
}

/// BODYSTRUCTURE in the shape RFC 3501 describes. NOT yet checked against
/// real Gmail output: the first real run must compare it.
fn bodystructure(m: &GmailMessage) -> String {
    let one = |p: &FakePart| -> String {
        let (ty, sub) = p.content_type.split_once('/').unwrap_or(("TEXT", "PLAIN"));
        let (ty, sub) = (ty.to_ascii_uppercase(), sub.to_ascii_uppercase());
        let params = if ty == "TEXT" {
            format!("(\"CHARSET\" \"{}\")", p.charset)
        } else if let Some(name) = &p.attachment_name {
            format!("(\"NAME\" \"{name}\")")
        } else {
            "NIL".to_string()
        };
        let disposition = match &p.attachment_name {
            Some(name) if p.inline => format!("(\"INLINE\" (\"FILENAME\" \"{name}\"))"),
            Some(name) => format!("(\"ATTACHMENT\" (\"FILENAME\" \"{name}\"))"),
            None => "NIL".to_string(),
        };
        let size = p.body.len();
        if ty == "TEXT" {
            let lines = p.body.matches('\n').count();
            format!(
                "(\"{ty}\" \"{sub}\" {params} NIL NIL \"{}\" {size} {lines} NIL {disposition} NIL NIL)",
                p.encoding
            )
        } else {
            let id = if p.inline { "\"<pic@x.test>\"" } else { "NIL" };
            format!(
                "(\"{ty}\" \"{sub}\" {params} {id} NIL \"{}\" {size} NIL {disposition} NIL NIL)",
                p.encoding
            )
        }
    };
    if m.parts.len() == 1 {
        return one(&m.parts[0]);
    }
    let all_text = m.parts.iter().all(|p| p.attachment_name.is_none());
    let kind = if all_text { "ALTERNATIVE" } else { "MIXED" };
    let joined: String = m.parts.iter().map(one).collect();
    format!("({joined} \"{kind}\" (\"BOUNDARY\" \"b1\") NIL NIL NIL)")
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

/// Does this command change the mailbox?
fn is_change(upper: &str) -> bool {
    upper.starts_with("UID STORE ") || upper.starts_with("UID MOVE ")
}

/// Refusals for any change, flag STOREs, and `UID MOVE` to Trash (step 13).
/// `None`: not one of these. GUESS: the shapes follow RFC 3501 and 6851 and
/// have not been compared with real Gmail.
fn change_reply(
    tag: &str,
    rest: &str,
    upper: &str,
    st: &mut GmailState,
    folder: FakeFolder,
) -> Option<String> {
    if !is_change(upper) {
        return None;
    }
    let words: Vec<&str> = rest.split_whitespace().collect();
    let uid: u32 = words.get(2).and_then(|n| n.parse().ok()).unwrap_or(0);
    let found = visible(st, folder)
        .into_iter()
        .find(|(u, _)| *u == uid)
        .map(|(_, i)| (i, st.messages[i].msg_id));
    if let Some((_, id)) = found {
        if st.refuse_changes.contains(&id) {
            return Some(format!("{tag} NO [CANNOT] refused\r\n"));
        }
        if st.ignore_changes.contains(&id) {
            return Some(format!("{tag} OK Success\r\n"));
        }
    }
    let ok = format!("{tag} OK Success\r\n");
    if upper.starts_with("UID MOVE ") {
        let folder_name = parse_quoted(rest);
        if !matches!(folder_name.first().map(String::as_str), Some(name)
            if name == st.trash_name || name == "[Gmail]/Spam")
        {
            return Some(format!("{tag} NO [TRYCREATE] No folder\r\n"));
        }
        let Some((i, id)) = found else {
            return Some(ok);
        };
        st.trash_message(id);
        return Some(format!("* {} EXPUNGE\r\n{ok}", i + 1));
    }
    // Step 14: a user label, always sent as a quoted string. GUESS, like the
    // rest: the name is kept as it was written.
    let word = words.get(3).map(|w| w.to_ascii_uppercase());
    if let Some(sign @ ("+X-GM-LABELS" | "-X-GM-LABELS")) = word.as_deref()
        && let (Some(from), Some(to)) = (rest.find("(\""), rest.rfind("\")"))
        && !rest.contains("\\Inbox")
    {
        let label = &rest[from + 1..=to];
        if let Some((_, id)) = found {
            let labels = &mut st.touch(id).extra_labels;
            labels.retain(|l| *l != label);
            if sign.starts_with('+') {
                labels.push(Box::leak(label.to_string().into_boxed_str()));
            }
        }
        return Some(ok);
    }
    let add = match words.get(3).map(|w| w.to_ascii_uppercase()).as_deref() {
        Some("+FLAGS") => true,
        Some("-FLAGS") => false,
        _ => return None,
    };
    let flag = match words.get(4).map(|w| w.to_ascii_uppercase()).as_deref() {
        Some("(\\SEEN)") => "\\Seen",
        Some("(\\FLAGGED)") => "\\Flagged",
        _ => return Some(format!("{tag} BAD [CLIENTBUG] Could not parse command\r\n")),
    };
    st.stores.push(StoreCall {
        folder,
        uid,
        command: rest.to_string(),
    });
    let Some((i, id)) = found else {
        return Some(ok);
    };
    let mut flags = st.messages[i].flags.clone();
    flags.retain(|f| *f != flag);
    if add {
        flags.push(flag);
    }
    st.set_flags(id, &flags);
    Some(format!(
        "* {} FETCH (UID {uid} FLAGS ({}))\r\n{ok}",
        i + 1,
        flags.join(" ")
    ))
}

/// Step 14b. While Trash is selected, its mail is swapped in as the folder's
/// mail (with its own UIDs) and the usual FETCH, SEARCH and so on answer for
/// it. Nothing may write there but a move to the Inbox; anything else that
/// could is recorded in `trash_writes` and not done. GUESS: all of this.
fn gmail_reply(
    tag: &str,
    rest: &str,
    upper: &str,
    options: &GmailOptions,
    st: &mut GmailState,
    conn: &mut Conn,
) -> String {
    if conn.selected != Some(FakeFolder::Trash) || !upper.starts_with("UID ") {
        let is_write = ["EXPUNGE", "CLOSE", "DELETE"]
            .iter()
            .any(|word| upper.starts_with(word));
        if conn.selected == Some(FakeFolder::Trash) && is_write {
            st.trash_writes.push(rest.to_string());
        }
        return gmail_reply_in(tag, rest, upper, options, st, conn);
    }
    if upper.starts_with("UID MOVE ") {
        let words: Vec<&str> = rest.split_whitespace().collect();
        let uid: u32 = words.get(2).and_then(|n| n.parse().ok()).unwrap_or(0);
        let ok = format!("{tag} OK Success\r\n");
        if parse_quoted(rest).first().map(String::as_str) != Some("INBOX") {
            st.trash_writes.push(rest.to_string());
            return format!("{tag} NO [TRYCREATE] No folder\r\n");
        }
        let Some(at) = st.trash.iter().position(|m| m.trash_uid == uid) else {
            return ok;
        };
        let id = st.trash[at].msg_id;
        if st.refuse_changes.contains(&id) {
            return format!("{tag} NO [CANNOT] refused\r\n");
        }
        if st.ignore_changes.contains(&id) {
            return ok;
        }
        let mut m = st.trash.remove(at);
        let top = st
            .messages
            .iter()
            .chain(&st.trash)
            .map(|x| x.all_uid)
            .max()
            .unwrap_or(0);
        m.all_uid = top + 1;
        m.trash_uid = 0;
        st.modseq += 1;
        m.modseq = st.modseq;
        if st.move_adds_inbox {
            m.in_inbox = true;
            m.inbox_uid = Some(st.next_inbox_uid);
            st.next_inbox_uid += 1;
        }
        st.messages.push(m);
        return format!("* {} EXPUNGE\r\n{ok}", at + 1);
    }
    if upper.starts_with("UID STORE ")
        || upper.starts_with("UID COPY ")
        || upper.starts_with("UID EXPUNGE")
    {
        st.trash_writes.push(rest.to_string());
        return format!("{tag} NO [CANNOT] not in the test fake's Trash\r\n");
    }
    // Reads: the Trash mail takes the place of All Mail, UIDs included.
    std::mem::swap(&mut st.messages, &mut st.trash);
    for m in &mut st.messages {
        std::mem::swap(&mut m.all_uid, &mut m.trash_uid);
    }
    conn.selected = Some(FakeFolder::AllMail);
    let reply = gmail_reply_in(tag, rest, upper, options, st, conn);
    conn.selected = Some(FakeFolder::Trash);
    for m in &mut st.messages {
        std::mem::swap(&mut m.all_uid, &mut m.trash_uid);
    }
    std::mem::swap(&mut st.messages, &mut st.trash);
    reply
}

fn gmail_reply_in(
    tag: &str,
    rest: &str,
    upper: &str,
    options: &GmailOptions,
    st: &mut GmailState,
    conn: &mut Conn,
) -> String {
    let inbox_count = st.messages.iter().filter(|m| m.in_inbox).count() as u32;
    let all_count = st.messages.len() as u32 + options.extra_all_mail + st.phantom_exists;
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
        let user: String = st
            .labels
            .iter()
            .map(|(marks, name)| format!("* LIST ({marks}) \"/\" \"{name}\"\r\n"))
            .collect();
        let end = if st.refuse_list { "NO" } else { "OK" };
        let junk = if st.hide_junk {
            ""
        } else {
            "* LIST (\\HasNoChildren \\Junk) \"/\" \"[Gmail]/Spam\"\r\n"
        };
        let bin = if st.hide_trash {
            String::new()
        } else {
            format!(
                "* LIST (\\HasNoChildren \\Trash) \"/\" \"{}\"\r\n",
                st.trash_name
            )
        };
        format!(
            "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n\
             * LIST (\\Noselect \\HasChildren) \"/\" \"[Gmail]\"\r\n\
             * LIST (\\All \\HasNoChildren) \"/\" \"{}\"\r\n\
             * LIST (\\Drafts \\HasNoChildren) \"/\" \"[Gmail]/Drafts\"\r\n\
             * LIST (\\HasNoChildren \\Important) \"/\" \"[Gmail]/Important\"\r\n\
             * LIST (\\HasNoChildren \\Sent) \"/\" \"[Gmail]/Sent Mail\"\r\n\
             {junk}\
             * LIST (\\Flagged \\HasNoChildren) \"/\" \"[Gmail]/Starred\"\r\n\
             {bin}{user}{tag} {end} Success\r\n",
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
        } else if name == st.trash_name && !st.hide_trash {
            (FakeFolder::Trash, st.trash.len() as u32)
        } else {
            return format!("{tag} NO [NONEXISTENT] Unknown Mailbox\r\n");
        };
        let validity = if picked == FakeFolder::Trash {
            st.trash_validity
        } else {
            options.uid_validity
        };
        conn.selected = Some(picked);
        let mode = if upper.starts_with("SELECT ") {
            "READ-WRITE] SELECT"
        } else {
            "READ-ONLY] EXAMINE"
        };
        format!(
            "* {count} EXISTS\r\n* FLAGS (\\Seen)\r\n\
             * OK [UIDVALIDITY {}] ok\r\n* OK [HIGHESTMODSEQ {}] ok\r\n\
             {tag} OK [{mode} completed\r\n",
            validity, st.modseq
        )
    } else if (options.refuse_raw_search && upper.starts_with("UID SEARCH X-GM-RAW"))
        || st.refuse_category.is_some_and(|word| {
            upper.ends_with(&format!("CATEGORY:{}\"", word.to_ascii_uppercase()))
        })
    {
        format!("{tag} NO [CANNOT] search refused\r\n")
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
        // `(CHANGEDSINCE n)`: only messages whose number is above n, and every
        // row carries MODSEQ, as Gmail does.
        let changed_since: Option<u64> = upper.find("(CHANGEDSINCE ").and_then(|at| {
            upper[at + "(CHANGEDSINCE ".len()..]
                .split(')')
                .next()?
                .trim()
                .parse()
                .ok()
        });
        let rows = visible(st, folder);
        let max = rows.last().map_or(0, |r| r.0);
        let sections = body_sections(upper);
        // Only fetches that read a message are refused, not the ID listing.
        let reads_messages = upper.contains("BODYSTRUCTURE") || !sections.is_empty();
        if reads_messages && st.throttled {
            return format!(
                "{tag} NO [ALERT] Download limit reached (test fake, wording guessed)\r\n"
            );
        }
        if reads_messages && options.fail_uids.iter().any(|u| in_set(set, *u, max)) {
            return format!("{tag} NO [SERVERBUG] Temporary error, try later\r\n");
        }
        let non_peek = upper.contains("RFC822") || sections.iter().any(|(peek, _)| !peek);
        let is_meta = upper.contains("BODYSTRUCTURE");
        let mut out = String::new();
        let mut marked_read = Vec::new();
        let mut asked = Vec::new();
        let mut omitted = false;
        for (seq, (uid, i)) in rows.iter().enumerate() {
            if !in_set(set, *uid, max) {
                continue;
            }
            if is_meta && options.omit_once_uid == Some(*uid) && !st.omitted_once {
                omitted = true;
                continue;
            }
            let m = &st.messages[*i];
            if changed_since.is_some_and(|n| m.modseq <= n) {
                continue;
            }
            if is_meta && st.never_returned == Some(m.msg_id) {
                continue;
            }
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
            if upper.contains("MODSEQ") || changed_since.is_some() {
                items.push_str(&format!(" MODSEQ ({})", m.modseq));
            }
            if upper.contains(" FLAGS") || upper.contains("(FLAGS") {
                items.push_str(&format!(" FLAGS ({})", m.flags.join(" ")));
            }
            if upper.contains("INTERNALDATE") {
                items.push_str(&format!(" INTERNALDATE \"{}\"", m.internal_date));
            }
            if is_meta {
                items.push_str(&format!(" BODYSTRUCTURE {}", bodystructure(m)));
            }
            for (_, section) in &sections {
                asked.push((*uid, section.clone()));
                // `<from.count>`: the answer names where it starts.
                let range = partial_range(upper, section);
                match section_data(m, section) {
                    Some(data) if range.is_some() => {
                        let (from, count) = range.unwrap_or_default();
                        let from_end = data.len().min(from);
                        let piece = &data[from_end..data.len().min(from.saturating_add(count))];
                        items.push_str(&format!(
                            " BODY[{section}]<{from}> {{{}}}\r\n{piece}",
                            piece.len()
                        ));
                    }
                    Some(data) => {
                        items.push_str(&format!(" BODY[{section}] {{{}}}\r\n{data}", data.len()))
                    }
                    None => items.push_str(&format!(" BODY[{section}] NIL")),
                }
            }
            if non_peek {
                marked_read.push(*i);
            }
            out.push_str(&format!("* {} FETCH ({items})\r\n", seq + 1));
        }
        st.sections_fetched.extend(asked);
        if changed_since.is_some() {
            st.modseq += st.bump_after_changedsince;
        }
        if omitted {
            st.omitted_once = true;
        }
        if non_peek {
            st.non_peek_fetches += 1;
            for i in marked_read {
                if !st.messages[i].flags.contains(&"\\Seen") {
                    st.messages[i].flags.push("\\Seen");
                }
            }
        }
        format!("{out}{tag} OK Success\r\n")
    } else if let Some(reply) = change_reply(tag, rest, upper, st, folder) {
        reply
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
                    || st.refuse_inbox_label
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
    } else if upper.starts_with("NOOP") {
        format!("{tag} OK Success\r\n")
    } else if upper.starts_with("LOGOUT") {
        format!("* BYE Fake Gmail signing off\r\n{tag} OK LOGOUT completed\r\n")
    } else {
        format!("{tag} BAD unknown command\r\n")
    }
}
