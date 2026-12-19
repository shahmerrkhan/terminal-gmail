//! Step 11: reading an email. Made-up mail goes into a real encrypted
//! database, and the real screen reads it through its read-only connection.
//! Names start with `render`. No real mailbox is used, and nothing here opens
//! a browser: the screen only says which address was asked for.

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::backend::CrosstermBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::{Terminal, TerminalOptions, Viewport};
use terminal_gmail::render::{html_to_doc, quoted_ranges, text_to_doc, vet};
use terminal_gmail::secrets::key_from_passphrase;
use terminal_gmail::store::Store;
use terminal_gmail::store::messages::{NewMessage, body_state, flag};
use terminal_gmail::ui::app::{Action, App, Input, StoreSource};
use terminal_gmail::ui::list::{self, Zone};
use terminal_gmail::ui::reader::web_url;
use unicode_width::UnicodeWidthStr;

const ADDRESS: &str = "me@example.test";
/// 2026-12-11 14:30:00 UTC.
const NOW: i64 = 1_796_999_400;

struct Env {
    dir: PathBuf,
    writer: Store,
    reader: Store,
    account: i64,
    app: App,
    width: u16,
    height: u16,
    clock: Instant,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn mail(id: u64, thread: u64) -> NewMessage {
    NewMessage {
        gm_msgid: id,
        gm_thrid: thread,
        uid: Some(u32::try_from(id).unwrap()),
        labels: "\\\\Inbox".into(),
        internal_date: Some(NOW - 10_000 + i64::try_from(id).unwrap()),
        subject: "Sample subject".into(),
        from_addr: format!("Sender {id} <sender{id}@example.test>"),
        to_addr: ADDRESS.into(),
        body_state: body_state::COMPLETE,
        ..NewMessage::default()
    }
}

fn text(id: u64, body: &str) -> NewMessage {
    NewMessage {
        body_text: body.into(),
        ..mail(id, 100)
    }
}

fn html(id: u64, body: &str) -> NewMessage {
    NewMessage {
        body_html: body.into(),
        ..mail(id, 100)
    }
}

fn env(name: &str, mails: &[NewMessage]) -> Env {
    env_sized(name, mails, 90, 30)
}

fn env_sized(name: &str, mails: &[NewMessage], width: u16, height: u16) -> Env {
    let dir = std::env::temp_dir().join(format!("tg-render-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let key = key_from_passphrase("k").unwrap();
    let path = dir.join("mail.db");
    let writer = Store::open(&path, &key).unwrap();
    let account = writer.ensure_account(ADDRESS).unwrap();
    writer.save_batch(account, mails).unwrap();
    let reader = Store::open_reader(&path, &key).unwrap();
    let mut env = Env {
        dir,
        writer,
        reader,
        account,
        app: App::new(ADDRESS, true),
        width,
        height,
        clock: Instant::now(),
    };
    let src = StoreSource {
        store: &env.reader,
        account_id: account,
    };
    env.app.refresh(&src);
    env.app.set_width(width);
    env.app.resize(height, &src);
    env
}

impl Env {
    fn input(&mut self, input: Input) -> Action {
        let src = StoreSource {
            store: &self.reader,
            account_id: self.account,
        };
        self.app.handle(input, self.clock, &src)
    }

    fn key(&mut self, code: KeyCode) -> Action {
        self.input(Input::Key(KeyEvent::new(code, KeyModifiers::NONE)))
    }

    fn char(&mut self, c: char) -> Action {
        self.key(KeyCode::Char(c))
    }

    fn click(&mut self, column: u16, row: u16) -> Action {
        self.input(Input::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }))
    }

    fn later(&mut self) {
        self.clock += Duration::from_secs(1);
    }

    fn open(&mut self) {
        assert_eq!(self.key(KeyCode::Enter), Action::None);
        assert!(self.app.reader().is_some(), "the conversation did not open");
    }

    fn sync(&mut self, mails: &[NewMessage]) {
        self.writer.save_batch(self.account, mails).unwrap();
        let src = StoreSource {
            store: &self.reader,
            account_id: self.account,
        };
        self.app.refresh(&src);
    }

    fn buffer(&self) -> Buffer {
        let area = Rect::new(0, 0, self.width, self.height);
        let mut buf = Buffer::empty(area);
        let zone = Zone::Fixed(chrono::FixedOffset::east_opt(0).unwrap());
        list::render(&self.app, area, &mut buf, NOW, zone);
        buf
    }

    fn lines(&self) -> Vec<String> {
        let buf = self.buffer();
        (0..self.height)
            .map(|y| {
                let mut line = String::new();
                let mut skip = 0;
                for x in 0..self.width {
                    if skip > 0 {
                        skip -= 1;
                        continue;
                    }
                    let symbol = buf[(x, y)].symbol();
                    skip = UnicodeWidthStr::width(symbol).saturating_sub(1);
                    line.push_str(symbol);
                }
                line.trim_end().to_string()
            })
            .collect()
    }

    fn screen(&self) -> String {
        self.lines().join("\n")
    }

    /// Where `what` starts on the screen, as (column, row).
    fn find(&self, what: &str) -> (u16, u16) {
        for (row, line) in self.lines().iter().enumerate() {
            if let Some(at) = line.find(what) {
                let column = UnicodeWidthStr::width(&line[..at]);
                return (column as u16, row as u16);
            }
        }
        panic!("{what:?} is not on the screen:\n{}", self.screen());
    }

    fn asking(&self) -> Option<String> {
        self.app.reader()?.asking().map(|l| l.url.clone())
    }

    /// Everything stored about the mail, to show that nothing changed.
    fn database(&self, ids: &[u64]) -> String {
        let mut out = String::new();
        for id in ids {
            out.push_str(&format!(
                "{:?}\n",
                self.writer.stored_message(self.account, *id).unwrap()
            ));
        }
        out.push_str(&format!(
            "{:?}",
            self.writer.inbox_page(self.account, 0, 50).unwrap()
        ));
        out
    }
}

const EVIL: &str = "https://paypa1-login.example/verify?user=abc";

fn phishing() -> NewMessage {
    html(
        1,
        &format!("<p>Please <a href=\"{EVIL}\">https://www.paypal.com/login</a> now.</p>"),
    )
}

// ---- opening a link -------------------------------------------------------

#[test]
fn render_a_link_whose_text_differs_shows_its_real_address_first() {
    let mut e = env("differs", &[phishing()]);
    e.open();
    let shown = e.screen();
    // The text is what the mail wrote; the list under it is where it goes.
    assert!(
        shown.contains("https://www.paypal.com/login [1]"),
        "{shown}"
    );
    assert!(shown.contains(&format!("[1] {EVIL}")), "{shown}");
    let (column, row) = e.find("https://www.paypal.com/login");
    assert_eq!(e.click(column, row), Action::None, "a click must only ask");
    let box_text = e.screen();
    assert!(box_text.contains("It goes to:"), "{box_text}");
    assert!(box_text.contains("paypa1-login.example"), "{box_text}");
    assert!(box_text.contains(EVIL), "{box_text}");
    assert!(
        box_text.contains("Enter = open   Esc = cancel"),
        "{box_text}"
    );
    e.later();
    assert_eq!(e.key(KeyCode::Enter), Action::Open(EVIL.into()));
    assert_eq!(e.asking(), None);
}

#[test]
fn render_a_link_never_opens_without_the_confirm() {
    let mut e = env("never", &[phishing()]);
    e.open();
    let (column, row) = e.find("https://www.paypal.com/login");
    let nothing_opens = |action: Action| assert_eq!(action, Action::None);
    // Clicks, however many and however fast, never open.
    for _ in 0..5 {
        e.later();
        nothing_opens(e.click(column, row));
    }
    e.key(KeyCode::Esc);
    // Typing the number asks; the Enter that asked does not also answer.
    nothing_opens(e.char('1'));
    nothing_opens(e.key(KeyCode::Enter));
    assert_eq!(e.asking().as_deref(), Some(EVIL));
    // A second Enter at once (held or pasted) is ignored.
    nothing_opens(e.key(KeyCode::Enter));
    e.later();
    // So is a repeating key, and every other key.
    let mut repeat = KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE);
    repeat.kind = KeyEventKind::Repeat;
    nothing_opens(e.input(Input::Key(repeat)));
    for code in [
        KeyCode::Char(' '),
        KeyCode::Char('o'),
        KeyCode::Char('y'),
        KeyCode::Char('w'),
        KeyCode::Char('1'),
        KeyCode::Char('j'),
        KeyCode::Tab,
        KeyCode::Right,
    ] {
        nothing_opens(e.key(code));
        assert_eq!(e.asking().as_deref(), Some(EVIL), "{code:?}");
    }
    // A click while asking withdraws the question.
    nothing_opens(e.click(column, row));
    assert_eq!(e.asking(), None);
    nothing_opens(e.key(KeyCode::Enter));
    // A number that is not there asks nothing.
    nothing_opens(e.char('9'));
    nothing_opens(e.key(KeyCode::Enter));
    assert_eq!(e.asking(), None);
    assert_eq!(e.app.hint.as_deref(), Some("There is no link 9."));
}

#[test]
fn render_esc_cancels_the_link_and_stays_in_the_mail() {
    let mut e = env("esc", &[phishing()]);
    e.open();
    e.char('1');
    e.key(KeyCode::Enter);
    assert!(e.asking().is_some());
    e.later();
    assert_eq!(e.key(KeyCode::Esc), Action::None);
    assert_eq!(e.asking(), None);
    assert!(e.app.reader().is_some());
    assert!(!e.screen().contains("Esc = cancel"));
    assert_eq!(e.key(KeyCode::Enter), Action::None);
    // Only now does Esc leave the mail.
    e.key(KeyCode::Esc);
    assert!(e.app.reader().is_none());
}

#[test]
fn render_only_web_and_mail_links_can_be_picked_and_lookalikes_show() {
    for bad in [
        "javascript:alert(1)",
        "file:///etc/passwd",
        "data:text/html,x",
        "cid:part1",
        "/relative",
        "#anchor",
        "-option",
        "",
    ] {
        assert_eq!(vet(bad), None, "{bad}");
    }
    // Another alphabet's letters show as what they are.
    let lookalike = vet("https://p\u{0430}ypal.com/x").unwrap();
    assert!(lookalike.site.starts_with("xn--"), "{lookalike:?}");
    assert!(lookalike.url.contains("xn--"));
    // A name before `@` is not the site.
    let user = vet("https://paypal.com@evil.example/x").unwrap();
    assert_eq!(user.site, "evil.example");
    // No control code survives into an address.
    let hostile = vet("https://e.example/\u{1b}[2J\n\u{202e}x").unwrap();
    assert!(
        hostile.url.bytes().all(|b| b > b' ' && b < 0x7f),
        "{hostile:?}"
    );
    assert_eq!(vet("mailto:a@example.test").unwrap().site, "a@example.test");
}

#[test]
fn render_a_long_site_name_is_never_cut() {
    let host = format!("paypal.com.{}.evil.example", "a".repeat(60));
    let link = format!("https://{host}/{}", "q".repeat(3_000));
    let mut e = env_sized(
        "longsite",
        &[html(1, &format!("<a href=\"{link}\">bank</a>"))],
        60,
        20,
    );
    e.open();
    e.char('1');
    e.key(KeyCode::Enter);
    let joined: String = e
        .lines()
        .iter()
        .map(|l| l.trim().trim_matches('|').trim())
        .collect();
    assert!(joined.contains(&host), "{}", e.screen());
    assert!(joined.contains("Esc = cancel"));
    // A window too small to show the site asks nothing and opens nothing.
    let mut small = env_sized(
        "small",
        &[html(1, &format!("<a href=\"{link}\">bank</a>"))],
        24,
        6,
    );
    small.open();
    small.char('1');
    small.key(KeyCode::Enter);
    assert_eq!(small.asking(), None);
    small.later();
    assert_eq!(small.key(KeyCode::Enter), Action::None);
}

#[test]
fn render_plain_text_addresses_are_links_too() {
    let mut e = env(
        "autolink",
        &[text(
            1,
            "See https://example.test/a, (http://example.test/b). Bye",
        )],
    );
    e.open();
    let shown = e.screen();
    assert!(
        shown.contains("https://example.test/a [1], (http://example.test/b [2]). Bye"),
        "{shown}"
    );
}

#[test]
fn render_open_in_gmail_has_a_key_and_a_button() {
    let mut e = env("web", &[text(1, "hello")]);
    e.open();
    let want = web_url(ADDRESS, 100);
    assert_eq!(
        want,
        "https://mail.google.com/mail/?authuser=me%40example.test#all/64"
    );
    assert_eq!(e.char('w'), Action::Open(want.clone()));
    let (column, row) = e.find("[ Open in Gmail (w) ]");
    assert_eq!(e.click(column + 2, row), Action::Open(want));
}

// ---- what is shown --------------------------------------------------------

#[test]
fn render_opens_the_newest_message_and_keeps_the_others_as_one_line() {
    let mails = [
        text(1, "first body text"),
        text(2, "second body text"),
        NewMessage {
            cc_addr: "other@example.test".into(),
            attachment_count: 2,
            flags: flag::DRAFT,
            ..text(3, "third body text")
        },
    ];
    let mut e = env("thread", &mails);
    e.open();
    let shown = e.screen();
    assert!(shown.contains("▸ Sender 1  first body text"), "{shown}");
    assert!(shown.contains("▸ Sender 2  second body text"), "{shown}");
    // The open one: name and real address, everyone it went to, the date.
    assert!(
        shown.contains("▾ From: Sender 3 <sender3@example.test>"),
        "{shown}"
    );
    assert!(shown.contains("To: me@example.test"), "{shown}");
    assert!(shown.contains("Cc: other@example.test"), "{shown}");
    assert!(shown.contains("Date: 2026-12-11 11:43"), "{shown}");
    assert!(shown.contains("2 attachments"), "{shown}");
    assert!(shown.contains("Draft"), "{shown}");
    assert!(shown.contains("third body text"), "{shown}");

    // `p` goes up one message and Enter opens it; `;` and `:` do all.
    e.char('p');
    e.key(KeyCode::Enter);
    assert!(e.screen().contains("▾ From: Sender 2"), "{}", e.screen());
    e.char(':');
    assert!(!e.screen().contains("▾ From:"), "{}", e.screen());
    e.char(';');
    assert_eq!(e.screen().matches("▾ From:").count(), 3, "{}", e.screen());
    // A click on a header closes it.
    let (column, row) = e.find("▾ From: Sender 1");
    e.click(column, row);
    assert_eq!(e.screen().matches("▾ From:").count(), 2);
    // `u` goes back to the list.
    e.char('u');
    assert!(e.app.reader().is_none());
}

#[test]
fn render_opening_and_reading_changes_nothing() {
    let unread = NewMessage {
        labels: "\\\\Inbox".into(),
        flags: 0,
        ..text(1, "Read me https://example.test/x\n> old\n> older")
    };
    let mut e = env("unchanged", &[unread, html(2, "<p>two</p>")]);
    let before = e.database(&[1, 2]);
    e.open();
    for code in [';', 't', 'v', 'n', 'p', ':', 'o', 'G', 'g'] {
        e.char(code);
    }
    e.char('w');
    e.char('u');
    assert_eq!(e.database(&[1, 2]), before);
    // Still unread on the screen, and the layout is the one step 10 made.
    assert_eq!(
        e.writer.inbox_page(e.account, 0, 1).unwrap()[0].unread_count,
        2
    );
    assert_eq!(terminal_gmail::store::schema::latest_version(), 13);
}

#[test]
fn render_the_list_is_where_it_was_and_j_k_walk_conversations() {
    let mails: Vec<NewMessage> = (1..=5)
        .map(|i| NewMessage {
            subject: format!("subject {i}"),
            body_text: format!("body {i}"),
            ..mail(i, 100 + i)
        })
        .collect();
    let mut e = env("walk", &mails);
    e.char('j');
    e.char('j');
    e.open();
    assert!(e.screen().contains("body 3"), "{}", e.screen());
    e.char('j');
    assert!(e.screen().contains("body 2"), "{}", e.screen());
    e.char('k');
    e.char('k');
    assert!(e.screen().contains("body 4"), "{}", e.screen());
    e.key(KeyCode::Esc);
    assert!(e.app.reader().is_none());
    assert_eq!(e.app.selected(), 1);
    // A double click opens too.
    e.click(30, 3);
    e.click(30, 3);
    assert!(e.screen().contains("body 2"), "{}", e.screen());
}

#[test]
fn render_new_mail_does_not_move_your_place() {
    let body: String = (1..=80).map(|i| format!("line number {i}\n")).collect();
    let mut e = env("place", &[text(1, &body)]);
    e.open();
    for _ in 0..20 {
        e.key(KeyCode::Down);
    }
    let before = e.lines()[..29].to_vec();
    e.sync(&[text(2, "a new reply")]);
    assert_eq!(e.lines()[..29].to_vec(), before);
    // The new one is there, closed, at the end.
    e.char('G');
    assert!(
        e.screen().contains("▸ Sender 2  a new reply"),
        "{}",
        e.screen()
    );
}

#[test]
fn render_quoted_history_folds_and_unfolds() {
    let body = "Thanks, agreed.\n\nOn Mon, someone wrote:\n> the old words\n> more old words\n";
    let mail = NewMessage {
        in_reply_to: "<x@example.test>".into(),
        ..text(1, &format!("{body}\n-- \nSig Name\n"))
    };
    let mut e = env("quote", &[mail]);
    e.open();
    let shown = e.screen();
    assert!(shown.contains("Thanks, agreed."), "{shown}");
    assert!(shown.contains("▸ quoted text (3 lines)"), "{shown}");
    assert!(!shown.contains("old words"), "{shown}");
    assert!(!shown.contains("Sig Name"), "{shown}");
    e.char('t');
    assert!(e.screen().contains("> the old words"), "{}", e.screen());
    let (column, row) = e.find("▾ hide quoted text");
    e.click(column, row);
    assert!(!e.screen().contains("old words"));
    // A message that is all quote is not hidden.
    let doc = text_to_doc("> one\n> two\n> three");
    assert!(quoted_ranges(&doc, true).is_empty());
}

#[test]
fn render_html_is_tidy_and_hidden_text_stays_hidden() {
    let page = "<html><head><style>.gone{display:none}</style></head><body>
        <div style=\"display:none\">secret preheader</div>
        <span class=\"gone\">also hidden</span>
        <table><tr><td>Left cell</td><td>Right cell</td></tr></table>
        <h2>Title</h2><ul><li>first</li><li>second</li></ul>
        <img src=\"https://t.example/pixel.gif\">
        <img src=\"cid:x\" alt=\"Company logo\">
        <blockquote>quoted line</blockquote></body></html>";
    let mut e = env("html", &[html(1, page)]);
    e.open();
    let shown = e.screen();
    for want in [
        "Left cell",
        "Right cell",
        "Title",
        "first",
        "[image: Company logo]",
        "> quoted line",
    ] {
        assert!(shown.contains(want), "{want}: {shown}");
    }
    for unwanted in ["secret preheader", "also hidden", "pixel", "<td>", "│"] {
        assert!(!shown.contains(unwanted), "{unwanted}: {shown}");
    }
}

#[test]
fn render_v_switches_between_formatted_and_plain() {
    let both = NewMessage {
        body_text: "the plain version".into(),
        body_html: "<p>the formatted version</p>".into(),
        ..mail(1, 100)
    };
    let mut e = env("versions", &[both]);
    e.open();
    assert!(e.screen().contains("the formatted version"));
    e.char('v');
    assert!(e.screen().contains("the plain version"), "{}", e.screen());
    e.char('v');
    assert!(e.screen().contains("the formatted version"));
}

#[test]
fn render_html_inside_a_plain_part_is_read() {
    let mut e = env(
        "plainhtml",
        &[
            text(1, "<div>Hello <b>there</b></div>"),
            NewMessage {
                gm_thrid: 200,
                ..text(2, "It&#39;s <!-- a note -->fine &amp; good")
            },
        ],
    );
    e.open();
    assert!(e.screen().contains("It's fine & good"), "{}", e.screen());
    e.char('j');
    assert!(e.screen().contains("Hello there"), "{}", e.screen());
}

#[test]
fn render_missing_or_partial_text_says_so_and_offers_gmail() {
    let partly = NewMessage {
        body_state: body_state::PARTLY,
        ..text(1, "what could be read")
    };
    let mut e = env("partly", &[partly]);
    e.open();
    let shown = e.screen();
    assert!(
        shown.contains("Some of this message could not be read."),
        "{shown}"
    );
    assert_eq!(shown.matches("[ Open in Gmail (w) ]").count(), 2, "{shown}");
    let none = NewMessage {
        body_state: body_state::NONE,
        ..mail(1, 100)
    };
    let mut e = env("none", &[none]);
    e.open();
    assert!(
        e.screen()
            .contains("The text of this message is not saved.")
    );
}

// ---- hostile mail ---------------------------------------------------------

/// Decodes bytes as the download does.
fn decoded(charset: &str, raw: &[u8]) -> String {
    use terminal_gmail::mime::{TextPart, Transfer, decode_part};
    let part = TextPart {
        section: "1".into(),
        html: false,
        transfer: Transfer::Plain,
        charset: charset.into(),
        octets: 0,
    };
    decode_part(&part, raw).0
}

#[test]
fn render_curly_quotes_arabic_and_japanese_reach_the_screen() {
    let body = [
        decoded("windows-1252", b"don\x92t \x93stop\x94 \x96 ok"),
        decoded("windows-1256", b"\xe3\xd1\xcd\xc8\xc7"),
        decoded("shift_jis", b"\x93\xfa\x96\x7b\x8c\xea"),
        decoded("iso-2022-jp", b"\x1b$BF|K\\8l\x1b(B"),
    ]
    .join("\n");
    let mut e = env("encodings", &[text(1, &body)]);
    e.open();
    // The screen holds a wide character in two cells, which `lines` skips.
    let shown = e.screen();
    assert!(shown.contains("don’t “stop” – ok"), "{shown}");
    assert_eq!(shown.matches("日本語").count(), 2, "{shown}");
    // Arabic letters are placed one to a cell.
    assert!(shown.contains("مرحبا"), "{shown}");
}

#[test]
fn render_hidden_terminal_control_codes_are_stripped() {
    let codes = "&#27;[2J &#x1b;]0;pwned&#7; &#155;31m &#x202E;gnp.exe &#8203;";
    let raw = "a \x1b[2J \x1b]0;pwned\x07 \u{9b}31m \u{202e}b";
    let mails = [
        html(
            1,
            &format!(
                "<p>{codes} {raw}</p><a href=\"https://e.example/\x1b]0;x\x07\">{codes}</a>\
                 <img alt=\"{codes}\" src=\"x\"><pre>{raw}</pre>"
            ),
        ),
        text(2, &format!("{codes}\n{raw}")),
        NewMessage {
            from_addr: format!("{raw} <x@example.test>"),
            to_addr: raw.into(),
            subject: raw.into(),
            ..text(3, raw)
        },
    ];
    let mut e = env("codes", &mails);
    e.open();
    e.char(';');
    for _ in 0..3 {
        let buf = e.buffer();
        for cell in buf.content() {
            assert!(
                !cell
                    .symbol()
                    .chars()
                    .any(|c| c.is_control() || matches!(c, '\u{202A}'..='\u{202E}' | '\u{200B}')),
                "{:?}",
                cell.symbol()
            );
        }
        // And nothing of it reaches the terminal as a sequence.
        let mut out: Vec<u8> = Vec::new();
        {
            let mut terminal = Terminal::with_options(
                CrosstermBackend::new(&mut out),
                TerminalOptions {
                    viewport: Viewport::Fixed(Rect::new(0, 0, e.width, e.height)),
                },
            )
            .unwrap();
            let zone = Zone::Fixed(chrono::FixedOffset::east_opt(0).unwrap());
            terminal
                .draw(|f| list::render(&e.app, f.area(), f.buffer_mut(), NOW, zone))
                .unwrap();
        }
        let sent = String::from_utf8_lossy(&out);
        assert!(!sent.contains("\x1b]") && !sent.contains("\x1b[2J"));
        assert!(!sent.contains('\x07') && !sent.contains('\u{9b}'));
        e.key(KeyCode::PageDown);
    }
}

#[test]
fn render_broken_huge_and_deep_html_never_crashes_or_hangs() {
    let start = Instant::now();
    let deep = format!("{}bottom", "<div>".repeat(50_000));
    let doc = html_to_doc(&deep);
    assert!(doc.cut);
    assert!(
        doc.paras
            .iter()
            .any(|p| p.iter().any(|x| x.text.contains("bottom")))
    );
    let tables = format!(
        "{}cell{}",
        "<table><tr><td>".repeat(30),
        "</td></tr></table>".repeat(30)
    );
    html_to_doc(&tables);
    html_to_doc(&"<a href=\"https://e.example/\">x</a><br>".repeat(20_000));
    html_to_doc(&"<b><i><font>".repeat(5_000));
    html_to_doc(&"word ".repeat(400_000));
    text_to_doc(&"http://x".repeat(100_000));
    for broken in [
        "<",
        "<<<>>>",
        "<a href=",
        "<table><td><div></table>",
        "<!--",
        "&#x110000;",
        "<style>{{{{</style>",
        "\u{0}\u{fffd}<p",
    ] {
        html_to_doc(broken);
        text_to_doc(broken);
    }
    let long = text_to_doc(&"line\n".repeat(100_000));
    assert!(long.cut);
    assert!(
        start.elapsed() < Duration::from_secs(60),
        "{:?}",
        start.elapsed()
    );
}

#[test]
fn render_narrow_and_tiny_windows_stay_inside_the_screen() {
    let body = "A long unbroken address https://example.test/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa \
                and 日本語の長い文章です日本語の長い文章です";
    for (w, h) in [(20, 3), (21, 5), (33, 10), (59, 12), (61, 20), (140, 40)] {
        let mut e = env_sized(&format!("size{w}"), &[text(1, body)], w, h);
        e.open();
        e.char(';');
        for code in [
            KeyCode::Down,
            KeyCode::PageDown,
            KeyCode::End,
            KeyCode::Home,
        ] {
            e.key(code);
            for line in e.lines() {
                assert!(UnicodeWidthStr::width(line.as_str()) <= usize::from(w) + 8);
            }
        }
        e.char('1');
        e.key(KeyCode::Enter);
        e.screen();
    }
}
