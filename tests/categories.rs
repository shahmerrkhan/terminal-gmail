//! Tabs and labels (step 10) against the Gmail-like fake. No real mailbox is
//! used. The label texts follow what the step 10 probe showed (modified UTF-7,
//! quoting escapes); the names themselves are made up.

mod fake_imap;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use async_imap::Session;
use fake_imap::{GmailOptions, GmailState, connect_again, start_gmail};
use terminal_gmail::imap::connect::{ByteCounter, Counted, login};
use terminal_gmail::secrets::{AppPassword, key_from_passphrase};
use terminal_gmail::store::Store;
use terminal_gmail::store::labels::{Category, display_name};
use terminal_gmail::store::threads::View;
use terminal_gmail::sync::budget::{Budget, Limits, ManualClock};
use terminal_gmail::sync::{
    FullReason, IdleConfig, Pacing, PassSummary, Reconnect, WatchEvent, categories, initial_sync,
    run_pass, watch,
};
use tokio::io::DuplexStream;

const ADDRESS: &str = "someone@example.test";
const SECRET: &str = "zqxjvkwpmbtnrhgf";

/// Raw names, as stored.
const URDU: &str = "&BicGMQYvBkg-";
const QUOTED: &str = "Say \"Zebra\"";
const SLASHED: &str = "Back\\Zebra";
const AMPERSAND: &str = "Zebra &- Quartz";
const NESTED: &str = "Zebra/Old";
const EMPTY: &str = "Zebra Empty";

type TestStream = Counted<DuplexStream>;

/// Keeps every log line, to check that no label name is ever in one.
struct Capture(Mutex<Vec<String>>);
static LOG: Capture = Capture(Mutex::new(Vec::new()));

impl log::Log for Capture {
    fn enabled(&self, m: &log::Metadata<'_>) -> bool {
        m.target().starts_with("terminal_gmail")
    }
    fn log(&self, r: &log::Record<'_>) {
        if self.enabled(r.metadata()) {
            self.0.lock().unwrap().push(r.args().to_string());
        }
    }
    fn flush(&self) {}
}

struct Env {
    session: Option<Session<TestStream>>,
    state: Arc<Mutex<GmailState>>,
    store: Store,
    account: i64,
    dir: PathBuf,
    counter: ByteCounter,
    clock: Arc<ManualClock>,
}

impl Drop for Env {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

async fn log_in(stream: DuplexStream, counter: &ByteCounter) -> Session<TestStream> {
    let password = AppPassword::from_typed(SECRET).unwrap();
    login(Counted::new(stream, counter), ADDRESS, &password)
        .await
        .unwrap()
}

fn pacing<'a>(
    store: &'a Store,
    account: i64,
    clock: &Arc<ManualClock>,
    counter: &ByteCounter,
) -> Pacing<'a, TestStream> {
    Pacing::new(
        Budget::new(store, account, Limits::default(), clock.clone()),
        counter.clone(),
        |_| {},
        || -> Reconnect<'a, TestStream> { Box::pin(async { None }) },
    )
}

/// The fake with labels and categories on it, not downloaded yet. Inbox
/// conversations: 1000010 (one mail, in two categories) and 1000011 (two
/// mails; the older is in Updates, the newest in none).
async fn fresh(name: &str) -> Env {
    let _ = log::set_logger(&LOG);
    log::set_max_level(log::LevelFilter::Debug);
    let dir = std::env::temp_dir().join(format!("tg-cat-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap();
    let account = store.ensure_account(ADDRESS).unwrap();
    let fake = start_gmail(GmailOptions::default());
    {
        let mut st = fake.state.lock().unwrap();
        st.labels = vec![
            ("\\HasNoChildren", "&BicGMQYvBkg-"),
            ("\\HasNoChildren", "Say \\\"Zebra\\\""),
            ("\\HasNoChildren", "Back\\\\Zebra"),
            ("\\HasNoChildren", "Zebra &- Quartz"),
            ("\\Noselect \\HasChildren", "Zebra"),
            ("\\HasNoChildren", "Zebra/Old"),
            ("\\HasNoChildren", "Zebra Empty"),
        ];
        let m = st.by_uid(10);
        m.categories = vec!["social", "promotions"];
        m.extra_labels = vec![
            "\"&BicGMQYvBkg-\"",
            "\"Say \\\"Zebra\\\"\"",
            "\"Back\\\\Zebra\"",
        ];
        st.by_uid(11).categories = vec!["updates"];
        st.by_uid(13).extra_labels = vec!["\"\\\\Sent\"", "\"Zebra/Old\"", "\"Zebra &- Quartz\""];
    }
    let counter = ByteCounter::new();
    let session = log_in(fake.stream, &counter).await;
    Env {
        session: Some(session),
        state: fake.state,
        store,
        account,
        dir,
        counter,
        clock: Arc::new(ManualClock::new(1_800_000_000)),
    }
}

async fn downloaded(name: &str) -> Env {
    let mut e = fresh(name).await;
    let mut p = pacing(&e.store, e.account, &e.clock, &e.counter);
    let live = e.session.as_mut().unwrap();
    initial_sync(live, &e.store, e.account, &mut p, &mut |_| {})
        .await
        .unwrap();
    run_pass(live, &e.store, e.account, &mut p, true)
        .await
        .unwrap();
    drop(p);
    e
}

fn threads(store: &Store, account: i64, view: &View) -> Vec<u64> {
    let mut ids: Vec<u64> = store
        .view_page(account, view, 0, 100)
        .unwrap()
        .iter()
        .map(|r| r.gm_thrid)
        .collect();
    assert_eq!(ids.len(), store.view_count(account, view).unwrap());
    ids.sort();
    ids
}

fn tab(store: &Store, account: i64, category: Category) -> Vec<u64> {
    threads(store, account, &View::Inbox(Some(category)))
}

fn label(store: &Store, account: i64, name: &str) -> Vec<u64> {
    threads(store, account, &View::Label(name.into()))
}

/// Every inbox conversation is in exactly one tab.
fn check_tabs_add_up(store: &Store, account: i64) {
    let mut all = Vec::new();
    for category in Category::ALL {
        all.extend(tab(store, account, category));
    }
    let unique: HashSet<u64> = all.iter().copied().collect();
    assert_eq!(all.len(), unique.len(), "a conversation is in two tabs");
    assert_eq!(all.len(), store.inbox_count(account).unwrap());
    let counted: usize = store
        .tabs_with_mail(account)
        .unwrap()
        .iter()
        .map(|t| t.1)
        .sum();
    assert_eq!(counted, all.len());
}

/// Runs `watch` with short timings until `driver` is done.
async fn watching(e: &mut Env, driver: impl AsyncFnOnce(&Env2) -> ()) {
    let config = IdleConfig {
        timer: Duration::from_millis(60),
        renew: Duration::from_secs(60),
        debounce: Duration::from_millis(20),
        max_debounce: Duration::from_millis(100),
        io_timeout: Duration::from_millis(500),
        backoff_start: Duration::from_millis(10),
        backoff_max: Duration::from_millis(40),
        sleep_gap: Duration::from_secs(60),
        categories_every: Duration::from_millis(120),
    };
    let passes = Arc::new(Mutex::new(Vec::new()));
    let looked = Env2 {
        passes: passes.clone(),
        state: e.state.clone(),
        db: e.dir.join("mail.db"),
    };
    let mut p = pacing(&e.store, e.account, &e.clock, &e.counter);
    let (state, counter) = (e.state.clone(), e.counter.clone());
    let connect = move || {
        let (state, counter) = (state.clone(), counter.clone());
        async move { Ok(log_in(connect_again(&state, GmailOptions::default()), &counter).await) }
    };
    let looping = watch(
        &mut e.session,
        &e.store,
        e.account,
        &mut p,
        &config,
        connect,
        move |event| {
            if let WatchEvent::Pass { summary, .. } = event {
                passes.lock().unwrap().push(summary);
            }
        },
    );
    tokio::select! {
        result = looping => panic!("watch ended: {result:?}"),
        done = tokio::time::timeout(Duration::from_secs(20), driver(&looked)) => {
            done.expect("the test driver timed out");
        }
    }
}

/// What the driver of `watching` may look at.
struct Env2 {
    passes: Arc<Mutex<Vec<PassSummary>>>,
    state: Arc<Mutex<GmailState>>,
    db: PathBuf,
}

impl Env2 {
    /// The screen's own connection.
    fn reader(&self) -> Store {
        Store::open_reader(&self.db, &key_from_passphrase("k").unwrap()).unwrap()
    }

    async fn until(&self, what: &str, check: impl Fn(&Store, &[PassSummary]) -> bool) {
        let end = Instant::now() + Duration::from_secs(10);
        let reader = self.reader();
        while !check(&reader, &self.passes.lock().unwrap()) {
            assert!(Instant::now() < end, "timed out waiting for: {what}");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    }
}

#[tokio::test]
async fn labels_and_categories_follow_the_server_without_changing_mail() {
    let mut e = downloaded("flow").await;
    let a = e.account;
    let flags_before: Vec<_> = e
        .state
        .lock()
        .unwrap()
        .messages
        .iter()
        .map(|m| (m.msg_id, m.flags.clone(), m.extra_labels.clone()))
        .collect();

    // Before the searches: all of the inbox is in Primary.
    assert_eq!(tab(&e.store, a, Category::Primary), [1_000_010, 1_000_011]);

    let names: HashSet<String> = e
        .store
        .label_list(a)
        .unwrap()
        .into_iter()
        .map(|l| l.name)
        .collect();
    let expected = [URDU, QUOTED, SLASHED, AMPERSAND, "Zebra", NESTED, EMPTY];
    // No INBOX and none of the [Gmail] folders.
    assert_eq!(names, expected.map(String::from).into_iter().collect());
    assert_eq!(display_name(URDU), "\u{627}\u{631}\u{62f}\u{648}");
    for name in [URDU, QUOTED, SLASHED] {
        assert_eq!(label(&e.store, a, name), [1_000_010], "{name}");
    }
    assert_eq!(label(&e.store, a, AMPERSAND), [1_000_013]);
    assert_eq!(label(&e.store, a, NESTED), [1_000_013]);
    assert!(label(&e.store, a, EMPTY).is_empty());
    assert_eq!(threads(&e.store, a, &View::Sent), [1_000_013]);
    assert_eq!(threads(&e.store, a, &View::Starred), [1_000_011]);
    assert_eq!(
        threads(&e.store, a, &View::AllMail),
        [1_000_010, 1_000_011, 1_000_013]
    );

    watching(&mut e, async |w| {
        w.until("the tabs", |s, _| {
            tab(s, a, Category::Promotions) == [1_000_010]
        })
        .await;
        let reader = w.reader();
        // Two categories: one tab, by priority. The newest inbox mail has none.
        assert!(tab(&reader, a, Category::Social).is_empty());
        assert!(tab(&reader, a, Category::Updates).is_empty());
        assert_eq!(tab(&reader, a, Category::Primary), [1_000_011]);
        check_tabs_add_up(&reader, a);

        // A label put on a mail, with nothing pushed.
        w.state
            .lock()
            .unwrap()
            .set_labels(1_000_013, &["\"\\\\Sent\"", "\"Zebra Empty\""]);
        w.until("the label added", |s, _| label(s, a, EMPTY) == [1_000_013])
            .await;
        assert!(label(&w.reader(), a, NESTED).is_empty());

        // A renamed label, without any change number moving.
        {
            let mut st = w.state.lock().unwrap();
            st.labels.retain(|l| l.1 != "Zebra Empty");
            st.labels.push(("\\HasNoChildren", "Zebra Full"));
            st.by_uid(13).extra_labels = vec!["\"\\\\Sent\"", "\"Zebra Full\""];
        }
        w.until("the rename", |s, _| {
            label(s, a, "Zebra Full") == [1_000_013]
        })
        .await;
        assert!(label(&w.reader(), a, EMPTY).is_empty());
        // The store is written before the pass is reported: wait for the pass.
        w.until("the rename reported", |_, passes| {
            passes
                .iter()
                .any(|p| p.full_check == Some(FullReason::LabelsChanged) && p.labels_changed)
        })
        .await;

        // A move between tabs, without any change number moving.
        w.state.lock().unwrap().by_uid(12).categories = vec!["forums"];
        w.until("the move between tabs", |s, _| {
            tab(s, a, Category::Forums) == [1_000_011]
        })
        .await;
        check_tabs_add_up(&w.reader(), a);
        w.until("the move reported", |_, passes| {
            passes.iter().any(|p| p.categories_changed > 0)
        })
        .await;
    })
    .await;

    let st = e.state.lock().unwrap();
    assert!(st.stores.is_empty(), "something was written to Gmail");
    assert_eq!(st.non_peek_fetches, 0);
    for (id, flags, _) in &flags_before {
        assert_eq!(&st.message(*id).flags, flags, "flags of {id} changed");
    }
    for command in &st.commands {
        let upper = command.to_ascii_uppercase();
        for verb in [
            "SELECT", "STORE", "COPY", "MOVE", "EXPUNGE", "CREATE", "DELETE", "RENAME",
        ] {
            assert!(
                !upper.starts_with(verb) && !upper.starts_with(&format!("UID {verb}")),
                "{command}"
            );
        }
    }
    let lines = LOG.0.lock().unwrap().join("\n");
    assert!(!lines.is_empty());
    for secret in ["Zebra", "BicGMQ", "Quartz", "Secret Project"] {
        assert!(!lines.contains(secret), "a label name reached the log");
    }
}

#[tokio::test]
async fn categories_one_refused_search_keeps_the_old_tabs() {
    let mut e = downloaded("refused").await;
    let a = e.account;
    // A UID that no stored message has changes nothing.
    let unknown = HashMap::from([(9_999, Category::Social)]);
    assert_eq!(e.store.save_categories(a, &unknown).unwrap(), 0);
    let live = e.session.as_mut().unwrap();
    let mut pushed = false;
    let moved = categories::refresh(live, &e.store, a, &mut pushed)
        .await
        .unwrap();
    assert_eq!(moved, Some(2)); // messages, not conversations
    {
        let mut st = e.state.lock().unwrap();
        st.by_uid(10).categories = vec!["forums"];
        // The third of the four: the first two have answered by then.
        st.refuse_category = Some("updates");
    }
    let moved = categories::refresh(live, &e.store, a, &mut pushed)
        .await
        .unwrap();
    assert_eq!(moved, None);
    assert_eq!(tab(&e.store, a, Category::Promotions), [1_000_010]);
    e.state.lock().unwrap().refuse_category = None;
    categories::refresh(live, &e.store, a, &mut pushed)
        .await
        .unwrap();
    assert_eq!(tab(&e.store, a, Category::Forums), [1_000_010]);
    check_tabs_add_up(&e.store, a);
}

#[tokio::test]
async fn labels_a_refused_list_deletes_nothing() {
    let mut e = downloaded("list").await;
    let a = e.account;
    let before = e.store.label_list(a).unwrap();
    {
        let mut st = e.state.lock().unwrap();
        st.labels.clear();
        st.refuse_list = true;
    }
    let mut p = pacing(&e.store, a, &e.clock, &e.counter);
    let live = e.session.as_mut().unwrap();
    assert!(run_pass(live, &e.store, a, &mut p, false).await.is_err());
    assert_eq!(e.store.label_list(a).unwrap(), before);
    assert_eq!(label(&e.store, a, URDU), [1_000_010]);
}

#[tokio::test]
async fn labels_the_sidebar_list_is_saved_before_the_first_download_ends() {
    let mut e = fresh("early").await;
    let a = e.account;
    let mut p = pacing(&e.store, a, &e.clock, &e.counter);
    let live = e.session.as_mut().unwrap();
    let mut seen = Vec::new();
    initial_sync(live, &e.store, a, &mut p, &mut |_| {
        seen.push(e.store.label_list(a).unwrap().len());
    })
    .await
    .unwrap();
    assert_eq!(seen.first(), Some(&7));
}
