//! The sidebar and the tabs on screen (step 10), over a real database made in
//! a temporary folder. All mail here is made up.

use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::time::Instant;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use terminal_gmail::secrets::key_from_passphrase;
use terminal_gmail::store::Store;
use terminal_gmail::store::labels::{Category, Label};
use terminal_gmail::store::messages::{NewMessage, body_state, flag};
use terminal_gmail::store::threads::View;
use terminal_gmail::ui::app::{App, Input, StoreSource};
use terminal_gmail::ui::list::{Zone, render};

struct Env {
    store: Store,
    account: i64,
    dir: PathBuf,
    app: App,
    width: u16,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

fn mail(id: u64, labels: &[&str]) -> NewMessage {
    NewMessage {
        gm_msgid: id,
        gm_thrid: id,
        uid: Some(id as u32),
        labels: labels.join("\n"),
        flags: flag::SEEN,
        internal_date: Some(id as i64),
        subject: format!("subject {id}"),
        from_addr: "Sender <s@example.test>".into(),
        body_state: body_state::COMPLETE,
        ..NewMessage::default()
    }
}

const INBOX: &str = "\\\\Inbox";
const PRIMARY: View = View::Inbox(Some(Category::Primary));

fn label(name: &str) -> Label {
    Label {
        name: name.into(),
        delimiter: "/".into(),
        selectable: true,
    }
}

/// Mail 1 and 2 in the inbox, 3 archived with the label `Work`.
fn env(name: &str, width: u16, height: u16) -> Env {
    let dir = std::env::temp_dir().join(format!("tg-screen-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap();
    let account = store.ensure_account("me@example.test").unwrap();
    store
        .save_batch(
            account,
            &[mail(1, &[INBOX]), mail(2, &[INBOX]), mail(3, &["Work"])],
        )
        .unwrap();
    store
        .save_label_list(account, &[label("Work"), label("Empty")])
        .unwrap();
    let mut e = Env {
        store,
        account,
        dir,
        app: App::new("me@example.test", true),
        width,
    };
    e.app.set_width(width);
    let src = StoreSource {
        store: &e.store,
        account_id: account,
    };
    e.app.refresh(&src);
    e.app.resize(height, &src);
    e
}

impl Env {
    fn input(&mut self, input: Input) {
        let src = StoreSource {
            store: &self.store,
            account_id: self.account,
        };
        self.app.handle(input, Instant::now(), &src);
    }

    fn keys(&mut self, codes: &[KeyCode]) {
        for code in codes {
            self.input(Input::Key(KeyEvent::new(*code, KeyModifiers::NONE)));
        }
    }

    fn click(&mut self, column: u16, row: u16) {
        self.input(Input::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column,
            row,
            modifiers: KeyModifiers::NONE,
        }));
    }

    fn refresh(&mut self) {
        let src = StoreSource {
            store: &self.store,
            account_id: self.account,
        };
        self.app.refresh(&src);
    }

    fn tabs(&mut self, by_uid: &[(u32, Category)]) {
        let by_uid: HashMap<_, _> = by_uid.iter().copied().collect();
        self.store.save_categories(self.account, &by_uid).unwrap();
        self.refresh();
    }

    fn lines(&self, height: u16) -> Vec<String> {
        let area = Rect::new(0, 0, self.width, height);
        let mut buf = Buffer::empty(area);
        render(&self.app, area, &mut buf, 1_000, Zone::Local);
        (0..height)
            .map(|y| {
                (0..self.width)
                    .map(|x| buf[(x, y)].symbol())
                    .collect::<String>()
                    .trim_end()
                    .to_string()
            })
            .collect()
    }

    /// The conversations on screen, by their subject.
    fn listed(&self) -> Vec<u64> {
        (0..self.app.total())
            .map(|i| self.app.row(i).unwrap().gm_thrid)
            .collect()
    }
}

#[test]
fn categories_tab_line_shows_only_tabs_with_mail_and_switches() {
    let mut e = env("tabs", 80, 10);
    assert!(e.app.tab_line().is_none(), "only Primary has mail");
    assert_eq!(e.listed(), [2, 1]);
    e.tabs(&[(2, Category::Social)]);
    let top = e.lines(10)[0].clone();
    assert!(top.contains("Primary") && top.contains("Social"), "{top}");
    assert!(
        !top.contains("Promotions") && !top.contains("Forums"),
        "{top}"
    );
    assert_eq!(e.app.list_height(), 8);
    assert_eq!(e.listed(), [1]);
    e.keys(&[KeyCode::Tab]);
    assert_eq!(e.listed(), [2]);
    e.keys(&[KeyCode::Tab]);
    assert_eq!(e.listed(), [1]);
    e.keys(&[KeyCode::BackTab]);
    assert_eq!(e.listed(), [2]);
    // A click on the first tab, and one on the first row below the line.
    e.click(22, 0);
    assert_eq!(e.app.view(), &PRIMARY);
    e.click(30, 1);
    assert_eq!((e.app.selected(), e.app.view()), (0, &PRIMARY));
    // The current tab empties: the first one with mail.
    e.tabs(&[(1, Category::Forums), (2, Category::Social)]);
    assert_eq!(e.app.view(), &View::Inbox(Some(Category::Social)));
    assert_eq!(e.listed(), [2]);
}

#[test]
fn labels_keys_and_clicks_open_views_and_an_empty_label_opens_empty() {
    let mut e = env("keys", 80, 12);
    let side: Vec<String> = e.lines(12).iter().map(|l| l[..19].trim().into()).collect();
    assert_eq!(
        side[..8],
        [
            "Inbox", "Focus", "Starred", "Sent", "All Mail", "Trash", "Empty", "Work"
        ]
    );
    // Down to `Work` and open it.
    e.keys(&[KeyCode::Char('h')]);
    assert!(e.app.sidebar_focused());
    e.keys(&[KeyCode::Char('G'), KeyCode::Enter]);
    assert_eq!(e.app.view(), &View::Label("Work".into()));
    assert_eq!(e.listed(), [3]);
    assert!(!e.app.sidebar_focused());
    // `Empty` by clicking it.
    e.click(2, 6);
    assert_eq!(e.app.view(), &View::Label("Empty".into()));
    assert_eq!(e.app.total(), 0);
    assert!(
        e.lines(12)
            .iter()
            .any(|l| l.contains("No conversations with this label."))
    );
    e.click(2, 4);
    assert_eq!(e.listed(), [3, 2, 1]);
    e.keys(&[KeyCode::Esc]);
    assert_eq!(e.app.view(), &PRIMARY);
    e.keys(&[KeyCode::Left, KeyCode::Down, KeyCode::Down, KeyCode::Right]);
    assert_eq!(e.app.view(), &View::Starred);
    assert_eq!(e.app.total(), 0);
}

#[test]
fn labels_selection_stays_on_its_conversation_and_a_deleted_label_goes_to_inbox() {
    let mut e = env("stays", 80, 12);
    let more: Vec<_> = (10..20).map(|i| mail(i, &["Work"])).collect();
    e.store.save_batch(e.account, &more).unwrap();
    e.refresh();
    e.keys(&[KeyCode::Char('h'), KeyCode::End, KeyCode::Enter]);
    e.keys(&[KeyCode::Down, KeyCode::Down]);
    let selected = e.app.row(e.app.selected()).unwrap().gm_thrid;
    e.store
        .save_batch(e.account, &[mail(30, &["Work"]), mail(31, &[INBOX])])
        .unwrap();
    e.refresh();
    assert_eq!(e.app.row(e.app.selected()).unwrap().gm_thrid, selected);
    assert_eq!(e.app.selected(), 3);
    e.store
        .save_label_list(e.account, &[label("Empty")])
        .unwrap();
    e.refresh();
    assert_eq!(e.app.view(), &PRIMARY);
    assert_eq!(e.app.selected(), 0);
}

#[test]
fn labels_narrow_and_tiny_screens_show_the_sidebar_only_when_asked() {
    let mut e = env("narrow", 40, 8);
    assert_eq!(e.app.sidebar_width(), 0);
    assert!(!e.lines(8).iter().any(|l| l.contains("All Mail")));
    e.keys(&[KeyCode::Char('h')]);
    assert!(e.lines(8).iter().any(|l| l.contains("All Mail")));
    e.click(30, 4);
    assert_eq!(e.app.view(), &View::AllMail);
    assert!(!e.app.sidebar_focused());
    // More labels than lines: the sidebar scrolls with its cursor.
    let many: Vec<Label> = (0..30).map(|i| label(&format!("label {i:02}"))).collect();
    e.store.save_label_list(e.account, &many).unwrap();
    e.refresh();
    e.keys(&[KeyCode::Char('h'), KeyCode::End]);
    assert!(e.lines(8).iter().any(|l| l.contains("label 29")));
    for (w, h) in [(0, 0), (1, 1), (19, 9), (20, 3), (59, 3), (60, 3)] {
        e.width = w;
        e.app.set_width(w);
        let src = StoreSource {
            store: &e.store,
            account_id: e.account,
        };
        e.app.resize(h, &src);
        if h > 0 && w > 0 {
            let _ = e.lines(h);
        }
    }
}

#[test]
fn labels_hostile_names_write_no_control_characters_and_stay_in_the_sidebar() {
    let mut e = env("hostile", 80, 12);
    // ESC [ in UTF-7, raw control bytes, a direction override, a very long
    // wide name.
    let names = [
        "&ABsAWw-2J",
        "\x1b]0;title\x07",
        "abc\u{202E}def",
        "日本語日本語日本語日本語日本語日本語",
    ];
    let list: Vec<Label> = names.iter().map(|n| label(n)).collect();
    e.store.save_label_list(e.account, &list).unwrap();
    e.refresh();
    for line in e.lines(12) {
        assert!(
            !line.chars().any(|c| c.is_control() || c == '\u{202E}'),
            "{line:?}"
        );
    }
    let area = Rect::new(0, 0, 80, 12);
    let mut buf = Buffer::empty(area);
    render(&e.app, area, &mut buf, 1_000, Zone::Local);
    for y in 0..11 {
        assert_eq!(buf[(19, y)].symbol(), "|", "row {y}");
    }
}
