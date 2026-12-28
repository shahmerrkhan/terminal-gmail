//! The speed test (`tgm bench ...`). Release builds only count.
//!
//! It makes an encrypted fake mailbox in a temporary folder, measures the
//! inbox screen's code against it (the real queries, the real key handling
//! and the real drawing code, written to nowhere), prints numbers, and
//! deletes the mailbox and its keyring entry again, also after a failure.
//!
//! The key: the bench has its own keyring entry (`SystemKeyring::
//! bench_database_key`, another service name), so it can never touch the key
//! of the real database. If there is no keyring a fixed throwaway passphrase
//! is used instead. Nothing here reads or writes the real data folder, and no
//! mail is real: it is made up from a fixed seed.

use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseEvent, MouseEventKind};
use ratatui::backend::CrosstermBackend;
use ratatui::layout::Rect;
use ratatui::{Terminal, TerminalOptions, Viewport};

use crate::focus::rules::SetText;
use crate::secrets::{self, DbKey, KeyStore, SecretsError, SystemKeyring};
use crate::store::Store;
use crate::store::labels::Category;
use crate::store::messages::{NewMessage, body_state, flag};
use crate::sync::runner::SyncStatus;
use crate::ui::app::{App, Input, RowSource, StoreSource};
use crate::ui::focus::{FocusHandle, Worker};
use crate::ui::list::{self, Zone};
use crate::ui::trash::TrashSource;

pub const DEFAULT_COUNT: u32 = 20_000;
const SCREEN: (u16, u16) = (120, 40);
const PASSPHRASE: &str = "terminal-gmail-bench-throwaway";
const ADDRESS: &str = "bench@example.test";
/// The first account of a new database.
const ACCOUNT: i64 = 1;

pub const HELP: &str = "\
       tgm bench generate [N]   Make a fake mailbox of N messages (default 20,000)
                                           and time it, with and without the summary triggers.
       tgm bench startup [N]    Start to first screen, 10 runs.
       tgm bench inbox [N]      Open, scroll and refresh, alone and while
                                           mail is being written. Also peak memory.
       tgm bench sync [N]       First sync against the fake server (our own work). The
                                           fake lives in the tests, so this prints the command.
       tgm bench search [N]     Search: build, load, add one mail, 14 query shapes, cold and
                                           warm, at 2,000, 20,000 and 100,000 mails (or just N).
       tgm bench focus [N]      Focus view: work the list out, open it, and scroll it
                                           while it is worked out again. N emails, all in the inbox.
       tgm bench all [N]        generate, startup and inbox, then a verdict against the
                                           targets. Not sync: see `bench sync`.";

/// The first-sync speed test needs the fake Gmail server, which only exists
/// in the tests. So `bench sync` tells you how to run it.
fn sync_howto(total: u32) -> Result<(), String> {
    println!("The first-sync speed test uses the fake Gmail server, which lives in the tests.");
    println!("It is an ignored test; run it in a release build (no real mailbox is used):\n");
    println!(
        "  BENCH_SYNC_COUNT={total} cargo test --release --test bench_sync -- --ignored --nocapture\n"
    );
    println!("It prints emails per second and peak memory. There is no pass/fail target.");
    Ok(())
}

/// A temporary folder that is deleted when this goes out of scope (also when
/// a test fails or panics), and the bench's own keyring entry with it.
struct Work {
    dir: PathBuf,
    used_keyring: Arc<AtomicBool>,
}

impl Work {
    fn new() -> Result<Self, String> {
        let dir = std::env::temp_dir().join(format!("tg-bench-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir)
            .map_err(|e| format!("Could not make {}: {e}", dir.display()))?;
        Ok(Self {
            dir,
            used_keyring: Arc::new(AtomicBool::new(false)),
        })
    }

    fn db(&self) -> PathBuf {
        self.dir.join("bench.db")
    }
}

impl Drop for Work {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
        if self.used_keyring.load(Ordering::SeqCst) {
            let _ = SystemKeyring::bench_database_key().delete();
        }
    }
}

/// Returns when Ctrl-C (or, on Unix, SIGTERM) arrives.
#[cfg(unix)]
async fn wait_for_stop_signal() {
    use tokio::signal::unix::{SignalKind, signal};
    let (Ok(mut int), Ok(mut term)) = (
        signal(SignalKind::interrupt()),
        signal(SignalKind::terminate()),
    ) else {
        return;
    };
    tokio::select! {
        _ = int.recv() => {}
        _ = term.recv() => {}
    }
}

/// Returns when Ctrl-C or the console close event arrives.
#[cfg(windows)]
async fn wait_for_stop_signal() {
    let (Ok(mut int), Ok(mut close)) = (
        tokio::signal::windows::ctrl_c(),
        tokio::signal::windows::ctrl_close(),
    ) else {
        return;
    };
    tokio::select! {
        _ = int.recv() => {}
        _ = close.recv() => {}
    }
}

/// Deletes the work folder if the bench is stopped with Ctrl-C or killed by a
/// signal that can be caught.
fn guard_against_signals(dir: PathBuf, used_keyring: Arc<AtomicBool>) {
    let _ = std::thread::Builder::new()
        .name("signals".into())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(wait_for_stop_signal());
            let _ = std::fs::remove_dir_all(&dir);
            if used_keyring.load(Ordering::SeqCst) {
                let _ = SystemKeyring::bench_database_key().delete();
            }
            std::process::exit(130);
        });
}

/// The key for the bench database: the bench's own keyring entry, or the
/// throwaway passphrase when there is no keyring. `true`: keyring.
fn bench_key(work: &Work) -> Result<(DbKey, bool), String> {
    match secrets::key_from_keyring(&SystemKeyring::bench_database_key()) {
        Ok(key) => {
            work.used_keyring.store(true, Ordering::SeqCst);
            Ok((key, true))
        }
        Err(SecretsError::KeyringUnavailable) => Ok((
            secrets::key_from_passphrase(PASSPHRASE).map_err(|e| e.to_string())?,
            false,
        )),
        Err(error) => Err(error.to_string()),
    }
}

pub fn run(args: &[&str]) -> Result<(), String> {
    if cfg!(debug_assertions) {
        eprintln!("Warning: this is a debug build. The numbers mean nothing; use --release.");
    }
    match args {
        ["__startup-child", db, mode] => startup_child(Path::new(db), *mode == "keyring"),
        ["generate" | "--generate"] => generate_report(DEFAULT_COUNT),
        ["generate" | "--generate", n] => generate_report(parse_count(n)?),
        ["startup"] => startup_report(DEFAULT_COUNT),
        ["startup", n] => startup_report(parse_count(n)?),
        ["inbox"] => inbox_report(DEFAULT_COUNT),
        ["inbox", n] => inbox_report(parse_count(n)?),
        ["sync"] => sync_howto(DEFAULT_COUNT),
        ["sync", n] => sync_howto(parse_count(n)?),
        ["search"] => search_report(&SEARCH_SIZES),
        ["search", n] => search_report(&[parse_count(n)?]),
        ["focus"] => focus_report(DEFAULT_COUNT),
        ["focus", n] => focus_report(parse_count(n)?),
        ["all"] => all(DEFAULT_COUNT),
        ["all", n] => all(parse_count(n)?),
        _ => Err(format!("Usage:\n{HELP}")),
    }
}

fn parse_count(text: &str) -> Result<u32, String> {
    match text.replace(',', "").parse::<u32>() {
        Ok(n) if (100..=2_000_000).contains(&n) => Ok(n),
        _ => Err("N must be a number from 100 to 2,000,000.".into()),
    }
}

// ---- a made-up mailbox ----------------------------------------------------

#[path = "../tests/fixtures/generate.rs"]
mod generate;
use generate::{Rng, SENDERS, WORDS, Zipf, hostile_subject, lorem, thread_size};

/// Fills a database with about `total` messages. Returns the numbers of the
/// messages that were marked removed. About a third of the conversations are
/// in the Inbox, 5% of messages are partly stored, 3% removed, 8% have a
/// hostile subject.
fn fill(store: &Store, account: i64, total: u32, seed: u64, first_id: u64) -> Result<u64, String> {
    fill_with(store, account, total, seed, first_id, None, 3)
}

/// Like `fill`. With a vocabulary, words follow a Zipf-like spread and about
/// a third of the mails have only an HTML body, as real mail does. One
/// conversation in `inbox_one_in` is in the Inbox.
fn fill_with(
    store: &Store,
    account: i64,
    total: u32,
    seed: u64,
    first_id: u64,
    zipf: Option<&Zipf>,
    inbox_one_in: u64,
) -> Result<u64, String> {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ seed);
    let now = 1_796_999_400i64;
    let mut batch: Vec<NewMessage> = Vec::new();
    let mut removed: Vec<u64> = Vec::new();
    let mut id = first_id;
    let mut thread = first_id * 7;
    let mut made = 0u32;
    while made < total {
        thread += 1;
        let size = thread_size(&mut rng).min(total - made);
        let in_inbox = rng.below(inbox_one_in) == 0;
        let start = now - (rng.below(5 * 365 * 86_400) as i64);
        let subject = if rng.below(100) < 8 {
            hostile_subject(&mut rng)
        } else if let Some(z) = zipf {
            format!("{} {} {}", z.pick(&mut rng), z.pick(&mut rng), thread)
        } else {
            format!(
                "{} {} {}",
                WORDS[rng.below(16) as usize],
                WORDS[rng.below(16) as usize],
                thread
            )
        };
        for k in 0..size {
            id += 1;
            made += 1;
            let partly = rng.below(100) < 5;
            let text_len = 300 + rng.below(5_000) as usize;
            let html_only = zipf.is_some() && rng.below(100) < 30;
            let make = |rng: &mut Rng| match zipf {
                Some(z) => z.text(rng, text_len),
                None => lorem(rng, text_len),
            };
            let body_text = if partly || html_only {
                String::new()
            } else {
                make(&mut rng)
            };
            let body_html = if partly {
                String::new()
            } else {
                format!("<html><body>{}</body></html>", make(&mut rng))
            };
            let mut flags = 0;
            if rng.below(100) < 70 {
                flags |= flag::SEEN;
            }
            if rng.below(100) < 3 {
                flags |= flag::FLAGGED;
            }
            if rng.below(100) < 3 {
                removed.push(id);
            }
            batch.push(NewMessage {
                gm_msgid: id,
                gm_thrid: thread,
                uid: Some(u32::try_from(id % 4_000_000_000).unwrap_or(0)),
                labels: if in_inbox && (k + 1 == size || rng.below(2) == 0) {
                    "\\\\Inbox".into()
                } else if zipf.is_some() {
                    // One label per mail, so a `label:` query finds something.
                    "Work".into()
                } else {
                    "Work\nPersonal".into()
                },
                flags,
                internal_date: Some(start + i64::from(k) * 3_600),
                subject: subject.clone(),
                from_addr: SENDERS[rng.below(10) as usize].into(),
                to_addr: ADDRESS.into(),
                body_text,
                body_html,
                body_state: if partly {
                    body_state::PARTLY
                } else {
                    body_state::COMPLETE
                },
                ..NewMessage::default()
            });
            if batch.len() >= 500 {
                store
                    .save_batch(account, &batch)
                    .map_err(|e| e.to_string())?;
                batch.clear();
            }
        }
    }
    if !batch.is_empty() {
        store
            .save_batch(account, &batch)
            .map_err(|e| e.to_string())?;
    }
    store
        .mark_removed(account, &removed, now)
        .map_err(|e| e.to_string())?;
    Ok(id)
}

/// Makes the bench database and returns how long the inserts took.
fn make_database(work: &Work, key: &DbKey, total: u32) -> Result<(Store, i64, Duration), String> {
    let store = Store::open(&work.db(), key).map_err(|e| e.to_string())?;
    let account = store.ensure_account(ADDRESS).map_err(|e| e.to_string())?;
    let began = Instant::now();
    fill(&store, account, total, 1, 0)?;
    Ok((store, account, began.elapsed()))
}

fn generate_report(total: u32) -> Result<(), String> {
    let work = Work::new()?;
    guard_against_signals(work.dir.clone(), work.used_keyring.clone());
    let (key, via_keyring) = bench_key(&work)?;
    println!(
        "Temporary folder: {} (deleted at the end)",
        work.dir.display()
    );
    println!(
        "Key: {}",
        if via_keyring {
            "the bench's own keyring entry"
        } else {
            "throwaway passphrase (no keyring)"
        }
    );
    let (store, account, with_triggers) = make_database(&work, &key, total)?;
    let threads = store.inbox_count(account).map_err(|e| e.to_string())?;
    let size = std::fs::metadata(work.db()).map(|m| m.len()).unwrap_or(0);
    let rate = |d: Duration| f64::from(total) / d.as_secs_f64();
    println!(
        "Made {total} messages: {} inbox conversations, file {} MB",
        threads,
        size / 1_048_576
    );
    println!(
        "Inserting with the summary triggers: {:.1} s, {:.0} messages/s",
        with_triggers.as_secs_f64(),
        rate(with_triggers)
    );
    // The same inserts into a database whose triggers are dropped.
    let plain_dir = work.dir.join("plain");
    std::fs::create_dir_all(&plain_dir).map_err(|e| e.to_string())?;
    let plain = Store::open(&plain_dir.join("plain.db"), &key).map_err(|e| e.to_string())?;
    plain
        .drop_summary_triggers_for_bench()
        .map_err(|e| e.to_string())?;
    let plain_account = plain.ensure_account(ADDRESS).map_err(|e| e.to_string())?;
    let began = Instant::now();
    fill(&plain, plain_account, total, 1, 0)?;
    let without = began.elapsed();
    println!(
        "Inserting without the triggers:      {:.1} s, {:.0} messages/s",
        without.as_secs_f64(),
        rate(without)
    );
    println!(
        "The triggers make the first download {:.0}% slower in our own work (the network is usually far slower).",
        (with_triggers.as_secs_f64() / without.as_secs_f64() - 1.0) * 100.0
    );
    Ok(())
}

// ---- measuring --------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct Stats {
    p50: f64,
    p95: f64,
    p99: f64,
    max: f64,
}

fn stats(mut samples: Vec<Duration>) -> Stats {
    samples.sort();
    let at = |q: f64| -> f64 {
        if samples.is_empty() {
            return 0.0;
        }
        let i = ((samples.len() as f64 - 1.0) * q).round() as usize;
        samples[i].as_secs_f64() * 1000.0
    };
    Stats {
        p50: at(0.5),
        p95: at(0.95),
        p99: at(0.99),
        max: samples.last().map_or(0.0, |d| d.as_secs_f64() * 1000.0),
    }
}

fn show(name: &str, s: Stats) {
    println!(
        "  {name:<34} p50 {:>7.2} ms  p95 {:>7.2} ms  p99 {:>7.2} ms  worst {:>7.2} ms",
        s.p50, s.p95, s.p99, s.max
    );
}

/// A terminal that writes to nowhere: the real drawing code, the real
/// difference and byte writing, no screen.
fn sink_terminal() -> Terminal<CrosstermBackend<std::io::Sink>> {
    Terminal::with_options(
        CrosstermBackend::new(std::io::sink()),
        TerminalOptions {
            viewport: Viewport::Fixed(Rect::new(0, 0, SCREEN.0, SCREEN.1)),
        },
    )
    .expect("a fixed viewport needs no terminal")
}

fn draw(terminal: &mut Terminal<CrosstermBackend<std::io::Sink>>, app: &App, now: i64) {
    let _ = terminal.draw(|f| list::render(app, f.area(), f.buffer_mut(), now, Zone::Local));
}

/// Opens everything the way the program does, up to the first drawn screen.
/// Returns the app and the time of each step.
struct Opened {
    app: App,
    reader: Store,
    account: i64,
    steps: [Duration; 4],
}

fn open_like_the_program(
    db: &Path,
    key: &DbKey,
    terminal: &mut Terminal<CrosstermBackend<std::io::Sink>>,
) -> Result<Opened, String> {
    let t = Instant::now();
    let reader = Store::open_reader(db, key).map_err(|e| e.to_string())?;
    let account = ACCOUNT;
    let open = t.elapsed();
    let t = Instant::now();
    let mut app = App::new(ADDRESS, true);
    app.set_status(SyncStatus::UpToDate);
    {
        let src = StoreSource {
            store: &reader,
            account_id: account,
        };
        app.refresh(&src);
        app.set_width(SCREEN.0);
        app.resize(SCREEN.1, &src);
    }
    let query = t.elapsed();
    let t = Instant::now();
    let now = chrono::Local::now().timestamp();
    draw(terminal, &app, now);
    let first_draw = t.elapsed();
    Ok(Opened {
        app,
        reader,
        account,
        steps: [open, query, first_draw, open + query + first_draw],
    })
}

fn key_event(code: KeyCode) -> Input {
    Input::Key(KeyEvent::new(code, KeyModifiers::NONE))
}

fn wheel(down: bool) -> Input {
    Input::Mouse(MouseEvent {
        kind: if down {
            MouseEventKind::ScrollDown
        } else {
            MouseEventKind::ScrollUp
        },
        column: 5,
        row: 5,
        modifiers: KeyModifiers::NONE,
    })
}

/// The scroll script: 1,000 `j`, 200 PageDown, 20 jumps to the end and back,
/// 200 wheel steps. Every step is: handle the key (this reads the database
/// when the view leaves the window) and draw the screen.
struct Run {
    handle: Vec<Duration>,
    draw: Vec<Duration>,
    total: Vec<Duration>,
    refresh: Vec<Duration>,
}

fn scroll_script(o: &mut Opened, refresh_every: Option<Duration>) -> Run {
    let src = StoreSource {
        store: &o.reader,
        account_id: o.account,
    };
    scroll_script_in(&mut o.app, &src, refresh_every)
}

fn scroll_script_in(app: &mut App, src: &dyn RowSource, refresh_every: Option<Duration>) -> Run {
    let mut terminal = sink_terminal();
    let now = chrono::Local::now().timestamp();
    let mut script: Vec<Input> = Vec::new();
    script.extend((0..1_000).map(|_| key_event(KeyCode::Char('j'))));
    script.extend((0..200).map(|_| key_event(KeyCode::PageDown)));
    for _ in 0..20 {
        script.push(key_event(KeyCode::End));
        script.push(key_event(KeyCode::Home));
    }
    script.extend((0..200).map(|i| wheel(i % 7 != 0)));
    let mut run = Run {
        handle: Vec::new(),
        draw: Vec::new(),
        total: Vec::new(),
        refresh: Vec::new(),
    };
    let mut last_refresh = Instant::now();
    // A few rounds, so there are enough samples for the high percentiles.
    for _ in 0..3 {
        for input in &script {
            let began = Instant::now();
            app.handle(*input, began, src);
            let handled = began.elapsed();
            let t = Instant::now();
            draw(&mut terminal, app, now);
            let drawn = t.elapsed();
            run.handle.push(handled);
            run.draw.push(drawn);
            run.total.push(began.elapsed());
            if let Some(every) = refresh_every
                && last_refresh.elapsed() >= every
            {
                // What the screen does when sync says "changed".
                let t = Instant::now();
                app.refresh(src);
                draw(&mut terminal, app, now);
                run.refresh.push(t.elapsed());
                last_refresh = Instant::now();
            }
        }
    }
    run
}

/// Spreads the mail over the five tabs, then times Tab: the key, the queries
/// and the drawing.
fn switch_tabs(o: &mut Opened, store: &Store, total: u32) -> Result<Stats, String> {
    let by_uid = (1..=total)
        .filter_map(|uid| {
            let tab = Category::ALL[uid as usize % Category::ALL.len()];
            (tab != Category::Primary).then_some((uid, tab))
        })
        .collect();
    let began = Instant::now();
    store
        .save_categories(ACCOUNT, &by_uid)
        .map_err(|e| e.to_string())?;
    println!(
        "Moving mail into tabs: {:.1} s",
        began.elapsed().as_secs_f64()
    );
    let mut terminal = sink_terminal();
    let now = chrono::Local::now().timestamp();
    let src = StoreSource {
        store: &o.reader,
        account_id: o.account,
    };
    o.app.refresh(&src);
    let mut times = Vec::new();
    for _ in 0..100 {
        let began = Instant::now();
        o.app.handle(key_event(KeyCode::Tab), began, &src);
        draw(&mut terminal, &o.app, now);
        times.push(began.elapsed());
    }
    let switch = stats(times);
    show("switch tab + draw", switch);
    Ok(switch)
}

struct InboxNumbers {
    open: Stats,
    scroll: Stats,
    scroll_busy: Stats,
    refresh_busy: Stats,
    memory_mb: Option<u64>,
    written_per_second: f64,
    tabs: Stats,
}

fn inbox_numbers(work: &Work, key: &DbKey, total: u32) -> Result<InboxNumbers, String> {
    let (store, account, took) = make_database(work, key, total)?;
    println!(
        "Made {total} messages in {:.1} s. Inbox conversations: {}.",
        took.as_secs_f64(),
        store.inbox_count(account).map_err(|e| e.to_string())?
    );
    let db = work.db();
    // Open: 20 times, a new reader each time.
    let mut opens = Vec::new();
    let mut terminal = sink_terminal();
    for _ in 0..20 {
        opens.push(open_like_the_program(&db, key, &mut terminal)?.steps[3]);
    }
    let open = stats(opens);
    // Scroll, alone.
    let mut o = open_like_the_program(&db, key, &mut terminal)?;
    let alone = scroll_script(&mut o, None);
    println!(
        "Screen {}x{}, {} steps per script round.",
        SCREEN.0,
        SCREEN.1,
        alone.total.len() / 3
    );
    show("open (reader, query, first draw)", open);
    show("scroll step, total", stats(alone.total.clone()));
    show(
        "  of which reading the database",
        stats(alone.handle.clone()),
    );
    show("  of which drawing", stats(alone.draw.clone()));
    let tabs = switch_tabs(&mut o, &store, total)?;
    // Scroll again while a second connection writes as fast as it can.
    let stop = Arc::new(AtomicBool::new(false));
    let written = Arc::new(AtomicU64::new(0));
    let writer = {
        let (stop, written, db, hex) = (stop.clone(), written.clone(), db.clone(), key.clone());
        std::thread::Builder::new()
            .name("bench-writer".into())
            .spawn(move || -> Result<(), String> {
                let store = Store::open(&db, &hex).map_err(|e| e.to_string())?;
                let mut next = 10_000_000u64;
                while !stop.load(Ordering::SeqCst) {
                    let before = next;
                    next = fill(&store, ACCOUNT, 40, next, next)?;
                    written.fetch_add(next - before, Ordering::SeqCst);
                }
                Ok(())
            })
            .map_err(|e| e.to_string())?
    };
    let began = Instant::now();
    let busy = scroll_script(&mut o, Some(Duration::from_millis(100)));
    let seconds = began.elapsed().as_secs_f64();
    stop.store(true, Ordering::SeqCst);
    writer
        .join()
        .map_err(|_| "the bench writer crashed".to_string())??;
    let per_second = written.load(Ordering::SeqCst) as f64 / seconds;
    println!(
        "While a second connection writes ({per_second:.0} messages/s) and the screen refreshes every 100 ms:"
    );
    let busy_total = stats(busy.total.clone());
    show("scroll step, total", busy_total);
    show(
        "  of which reading the database",
        stats(busy.handle.clone()),
    );
    show("  of which drawing", stats(busy.draw.clone()));
    let refresh_busy = stats(busy.refresh.clone());
    show("refresh after 'changed' + draw", refresh_busy);
    let memory = crate::platform::peak_memory_mb();
    println!(
        "Peak memory of this process (including the generator): {} MB. Rows held by the screen: {}.",
        memory.map_or_else(|| "n/a".to_string(), |mb| mb.to_string()),
        o.app.held_rows()
    );
    Ok(InboxNumbers {
        open,
        scroll: stats(alone.total),
        scroll_busy: busy_total,
        refresh_busy,
        memory_mb: memory,
        written_per_second: per_second,
        tabs,
    })
}

fn inbox_report(total: u32) -> Result<(), String> {
    let work = Work::new()?;
    guard_against_signals(work.dir.clone(), work.used_keyring.clone());
    let (key, _) = bench_key(&work)?;
    let numbers = inbox_numbers(&work, &key, total)?;
    verdict(Some(&numbers), None);
    Ok(())
}

// ---- the focus view ----------------------------------------------------------

/// Waits until the focus thread has answered.
fn focus_settled(focus: &FocusHandle) -> Result<(), String> {
    let began = Instant::now();
    while focus.is_busy() {
        if began.elapsed() > Duration::from_secs(120) {
            return Err("the focus list was not worked out in 2 minutes".into());
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    Ok(())
}

/// Times the focus view with every email in the inbox and three sets that
/// need the full text of each one (the worst case). A start of the program
/// works the list out from nothing, so the first number is the cost of one.
fn focus_report(total: u32) -> Result<(), String> {
    let work = Work::new()?;
    guard_against_signals(work.dir.clone(), work.used_keyring.clone());
    let (key, _) = bench_key(&work)?;
    let text = |e: crate::store::StoreError| e.to_string();
    let store = Store::open(&work.db(), &key).map_err(text)?;
    let account = store.ensure_account(ADDRESS).map_err(text)?;
    fill_with(&store, account, total, 1, 0, None, 1)?;
    let set = |words: &[&str], blocked: &[&str]| SetText {
        address: String::new(),
        words: words.iter().map(ToString::to_string).collect(),
        blocked: blocked.iter().map(ToString::to_string).collect(),
    };
    store
        .focus_add_address(account, "sana@example.test")
        .map_err(text)?;
    for rule in [
        set(&[&format!("{} {}", WORDS[0], WORDS[1])], &[WORDS[2]]),
        set(&[WORDS[3], WORDS[4]], &[WORDS[5], WORDS[6]]),
        set(&["not in any mail"], &[]),
    ] {
        store.focus_save_set(account, None, &rule).map_err(text)?;
    }
    let mails = store.focus_inbox(account).map_err(text)?.len();
    println!("{total} emails, {mails} of them in the inbox.");

    let mut terminal = sink_terminal();
    let mut o = open_like_the_program(&work.db(), &key, &mut terminal)?;
    let focus = o.app.focus();
    let base = StoreSource {
        store: &o.reader,
        account_id: o.account,
    };
    let src = TrashSource::new(&base, o.app.trash()).with_focus(focus.clone());
    let ms = |t: Instant| t.elapsed().as_secs_f64() * 1000.0;

    let t = Instant::now();
    let (db, db_key) = (work.db(), key.clone());
    let _worker = Worker::start(&focus, account, move || Store::open_reader(&db, &db_key));
    focus_settled(&focus)?;
    println!("  work out the list from nothing      {:>8.1} ms", ms(t));

    fill_with(&store, account, 1, 2, 50_000_000, None, 1)?;
    let t = Instant::now();
    focus.look();
    focus_settled(&focus)?;
    println!("  after one new email                 {:>8.1} ms", ms(t));

    // Open it 20 times from the inbox: read the rows and draw them.
    let now = chrono::Local::now().timestamp();
    let mut opens = Vec::new();
    for _ in 0..20 {
        o.app.handle(key_event(KeyCode::Esc), Instant::now(), &src);
        focus_settled(&focus)?;
        let t = Instant::now();
        o.app.open_focus(&src);
        draw(&mut terminal, &o.app, now);
        opens.push(t.elapsed());
    }
    println!("  conversations in the focus view: {}", o.app.total());
    if o.app.total() == 0 {
        return Err("the made-up rules match nothing".into());
    }
    let open = stats(opens);
    show("open the focus view", open);

    // Scroll while the rules keep changing, so the thread never rests.
    let stop = AtomicBool::new(false);
    let rounds = AtomicU64::new(0);
    let run = std::thread::scope(|scope| {
        let (stop, rounds, focus) = (&stop, &rounds, &focus);
        scope.spawn(move || {
            while !stop.load(Ordering::SeqCst) {
                let round = rounds.fetch_add(1, Ordering::SeqCst);
                let extra = set(&[&format!("round {round}")], &[]);
                if let Err(error) = store.focus_save_set(account, Some(3), &extra) {
                    eprintln!("could not change a rule: {error}");
                    return;
                }
                focus.look();
                let _ = focus_settled(focus);
            }
        });
        let run = scroll_script_in(&mut o.app, &src, Some(Duration::from_millis(100)));
        stop.store(true, Ordering::SeqCst);
        run
    });
    println!(
        "While the list is worked out again and again ({} times):",
        rounds.load(Ordering::SeqCst)
    );
    let scroll = stats(run.total);
    show("scroll step, total", scroll);
    show("refresh + draw", stats(run.refresh));
    let word = |ok: bool| if ok { "met" } else { "MISSED" };
    println!(
        "Targets: open under 100 ms: {}. Scroll under 50 ms: {}.",
        word(open.p95 < 100.0),
        word(scroll.p99 < 50.0)
    );
    Ok(())
}

// ---- start to first screen ---------------------------------------------------

/// The child process: what the program does from `main` to its first frame.
fn startup_child(db: &Path, via_keyring: bool) -> Result<(), String> {
    let began = Instant::now();
    let key = if via_keyring {
        secrets::key_from_keyring(&SystemKeyring::bench_database_key())
            .map_err(|e| e.to_string())?
    } else {
        secrets::key_from_passphrase(PASSPHRASE).map_err(|e| e.to_string())?
    };
    let key_time = began.elapsed();
    let mut terminal = sink_terminal();
    let o = open_like_the_program(db, &key, &mut terminal)?;
    let total = began.elapsed();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    println!(
        "{:.3} {:.3} {:.3} {:.3} {:.3} {}",
        ms(key_time),
        ms(o.steps[0]),
        ms(o.steps[1]),
        ms(o.steps[2]),
        ms(total),
        o.app.total()
    );
    std::io::stdout().flush().map_err(|e| e.to_string())
}

struct StartupNumbers {
    total_median: f64,
    total_worst: f64,
    wall_median: f64,
    wall_worst: f64,
}

fn startup_numbers(
    work: &Work,
    key: &DbKey,
    via_keyring: bool,
    total: u32,
) -> Result<StartupNumbers, String> {
    let (store, _, took) = make_database(work, key, total)?;
    println!("Made {total} messages in {:.1} s.", took.as_secs_f64());
    drop(store);
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let mode = if via_keyring { "keyring" } else { "passphrase" };
    let mut totals = Vec::new();
    let mut walls = Vec::new();
    let mut parts: Vec<[f64; 5]> = Vec::new();
    for _ in 0..10 {
        let began = Instant::now();
        let output = Command::new(&exe)
            .args(["bench", "__startup-child"])
            .arg(work.db())
            .arg(mode)
            .output()
            .map_err(|e| e.to_string())?;
        let wall = began.elapsed();
        if !output.status.success() {
            return Err("a startup run failed".into());
        }
        let line = String::from_utf8_lossy(&output.stdout);
        let nums: Vec<f64> = line
            .split_whitespace()
            .filter_map(|w| w.parse().ok())
            .collect();
        if nums.len() < 5 {
            return Err("a startup run printed nothing usable".into());
        }
        parts.push([nums[0], nums[1], nums[2], nums[3], nums[4]]);
        totals.push(Duration::from_secs_f64(nums[4] / 1000.0));
        walls.push(wall);
    }
    let med = |f: &dyn Fn(&[f64; 5]) -> f64| -> f64 {
        let mut v: Vec<f64> = parts.iter().map(f).collect();
        v.sort_by(|a, b| a.total_cmp(b));
        v[v.len() / 2]
    };
    println!("Start to first screen, 10 runs (the program's own steps, median):");
    println!(
        "  key from {}:   {:>7.2} ms",
        if via_keyring {
            "the keyring"
        } else {
            "the passphrase"
        },
        med(&|p| p[0])
    );
    println!("  open the reader:        {:>7.2} ms", med(&|p| p[1]));
    println!("  first query:            {:>7.2} ms", med(&|p| p[2]));
    println!("  first draw:             {:>7.2} ms", med(&|p| p[3]));
    let t = stats(totals);
    let w = stats(walls);
    show("main to first screen", t);
    show("whole process (spawn to exit)", w);
    Ok(StartupNumbers {
        total_median: t.p50,
        total_worst: t.max,
        wall_median: w.p50,
        wall_worst: w.max,
    })
}

fn startup_report(total: u32) -> Result<(), String> {
    let work = Work::new()?;
    guard_against_signals(work.dir.clone(), work.used_keyring.clone());
    let (key, via_keyring) = bench_key(&work)?;
    let numbers = startup_numbers(&work, &key, via_keyring, total)?;
    verdict(None, Some(&numbers));
    Ok(())
}

fn all(total: u32) -> Result<(), String> {
    generate_report(total)?;
    println!();
    let work = Work::new()?;
    guard_against_signals(work.dir.clone(), work.used_keyring.clone());
    let (key, via_keyring) = bench_key(&work)?;
    let startup = startup_numbers(&work, &key, via_keyring, total)?;
    let _ = std::fs::remove_file(work.db());
    println!();
    let inbox = inbox_numbers(&work, &key, total)?;
    println!();
    verdict(Some(&inbox), Some(&startup));
    Ok(())
}

fn verdict(inbox: Option<&InboxNumbers>, startup: Option<&StartupNumbers>) {
    println!("\nAgainst the speed targets (20,000 emails, release build):");
    println!("  note    a cold start right after a reboot is measured by hand: see docs/speed.md");
    let line = |what: &str, value: f64, target: f64| {
        let word = if value < target { "met" } else { "MISSED" };
        println!("  {word:<7} {what:<44} {value:>8.2} ms  (target under {target:.0} ms)");
    };
    if let Some(s) = startup {
        line(
            "start to inbox, median of 10 (main to frame)",
            s.total_median,
            100.0,
        );
        line(
            "start to inbox, worst of 10 (main to frame)",
            s.total_worst,
            100.0,
        );
        line(
            "start to inbox, median, whole process",
            s.wall_median,
            100.0,
        );
        line("start to inbox, worst, whole process", s.wall_worst, 100.0);
    }
    if let Some(n) = inbox {
        line("open the inbox, p95", n.open.p95, 100.0);
        line("scroll one step, p95", n.scroll.p95, 50.0);
        line("scroll one step, p99", n.scroll.p99, 50.0);
        line(
            "scroll one step while writing, p95",
            n.scroll_busy.p95,
            50.0,
        );
        line(
            "scroll one step while writing, p99",
            n.scroll_busy.p99,
            50.0,
        );
        line("switch tab, p95", n.tabs.p95, 50.0);
        line(
            "refresh after sync said changed, p95 (own target)",
            n.refresh_busy.p95,
            50.0,
        );
        println!(
            "  info    peak memory {} MB; writer made {:.0} messages/s during the busy run",
            n.memory_mb
                .map_or_else(|| "n/a".to_string(), |mb| mb.to_string()),
            n.written_per_second
        );
    }
}

// ---- search ------------------------------------------------------------------

/// The mailbox sizes `bench search` covers when no number is given.
const SEARCH_SIZES: [u32; 3] = [2_000, 20_000, 100_000];
const WARM_UP: usize = 20;
const TIMED: usize = 300;
/// The search verdict: p95 under this, and the stretch goal.
const SEARCH_TARGET_MS: f64 = 2.0;
const SEARCH_STRETCH_MS: f64 = 1.0;

/// The query shapes, as typed in the bar. Words come from the made-up
/// vocabulary: 0 is the most common, higher numbers are rarer.
fn query_shapes(z: &Zipf) -> Vec<(&'static str, String)> {
    let w = |n: usize| z.word(n).to_string();
    vec![
        ("one common word", format!("{} ", w(0))),
        ("one middling word", format!("{} ", w(100))),
        ("one rare word", format!("{} ", w(4_000))),
        ("a word that is nowhere", "zzzzqqqq ".to_string()),
        ("two words", format!("{} {} ", w(0), w(10))),
        ("three words", format!("{} {} {} ", w(0), w(10), w(100))),
        ("a phrase", format!("\"{} {}\" ", w(0), w(1))),
        ("a word being typed (prefix)", w(2)[..3].to_string()),
        ("either of two words", format!("{} OR {} ", w(20), w(200))),
        ("a word, without another", format!("{} -{} ", w(0), w(1))),
        ("from: a sender", "from:ayesha ".to_string()),
        ("subject: a common word", format!("subject:{} ", w(0))),
        ("a word, unread only", format!("{} is:unread ", w(5))),
        (
            "a word, a label and a date",
            // The fake mailbox has no label list, so the name is typed as stored.
            format!("{} label:Work after:2024-01-01 ", w(5)),
        ),
    ]
}

/// What one size of `bench search` found.
struct SearchNumbers {
    total: u32,
    worst_warm_p95: f64,
    worst_shape: &'static str,
}

fn mb(bytes: u64) -> f64 {
    bytes as f64 / 1_048_576.0
}

fn mem(memory: Option<u64>) -> String {
    memory.map_or_else(|| "n/a".to_string(), |m| format!("{m} MB"))
}

fn search_numbers(total: u32) -> Result<SearchNumbers, String> {
    use crate::search::build::{self, Built, Progress};
    use crate::search::file::{self, STRETCH_ROUNDS, SearchKey};
    use crate::search::{index::Index, run, words};

    let work = Work::new()?;
    guard_against_signals(work.dir.clone(), work.used_keyring.clone());
    let (key, _) = bench_key(&work)?;
    let zipf = Zipf::new();
    let store = Store::open(&work.db(), &key).map_err(|e| e.to_string())?;
    let account = store.ensure_account(ADDRESS).map_err(|e| e.to_string())?;
    let began = Instant::now();
    fill_with(&store, account, total, 1, 0, Some(&zipf), 3)?;
    println!(
        "\n== {total} mails (made in {:.1} s, file {:.0} MB) ==",
        began.elapsed().as_secs_f64(),
        mb(std::fs::metadata(work.db()).map(|m| m.len()).unwrap_or(0))
    );
    let after_fill = crate::platform::peak_memory_mb();

    // Build from the store, then save, then load.
    let search_key = SearchKey::derive(&key, STRETCH_ROUNDS);
    let saved = work.dir.join("search.idx");
    let progress = Progress::default();
    let began = Instant::now();
    let built = build::load_or_build(&store, account, Some((&saved, &search_key)), &progress)
        .map_err(|e| format!("build failed: {e:?}"))?;
    let build_time = began.elapsed();
    let after_build = crate::platform::peak_memory_mb();
    let began = Instant::now();
    let loaded = file::load(&saved, &search_key, account).ok_or("the saved index did not load")?;
    let load_time = began.elapsed();
    let began = Instant::now();
    let mut again = Built::default();
    let _ = build::reconcile(&store, account, &mut again, &Progress::default());
    let reconcile_time = began.elapsed();
    println!(
        "Build from the store (and save): {:.2} s, {} mails, file {:.1} MB",
        build_time.as_secs_f64(),
        built.index.mail_count(),
        mb(std::fs::metadata(&saved).map(|m| m.len()).unwrap_or(0))
    );
    println!(
        "Load from the saved file: {:.0} ms ({} mails){}",
        load_time.as_secs_f64() * 1000.0,
        loaded.index.mail_count(),
        if search_key_is_stretched(&key) {
            " - includes the passphrase stretch"
        } else {
            ""
        }
    );
    println!(
        "Second full build, no file: {:.2} s",
        reconcile_time.as_secs_f64()
    );
    println!(
        "Memory (peak of this process, includes the made-up mailbox): {} after making it, {} after the build",
        mem(after_fill),
        mem(after_build)
    );
    drop(again);

    // Add one mail to a loaded index.
    let mut index: Index = loaded.index;
    let mut rng = Rng(0xABCD_EF01);
    let mut adds = Vec::with_capacity(TIMED);
    for i in 0..TIMED {
        let text = zipf.text(&mut rng, 3_000);
        let id = 900_000_000 + i as u64;
        let began = Instant::now();
        let list = words::body_words(&text, "");
        index.add_mail(id, id, list);
        adds.push(began.elapsed());
        index.remove_mail(id);
    }
    show("add one mail (words + index)", stats(adds));

    // HTML conversion: the same kind of body as text and as HTML.
    let mut plain = Vec::with_capacity(TIMED);
    let mut html = Vec::with_capacity(TIMED);
    for _ in 0..TIMED {
        let len = 300 + rng.below(5_000) as usize;
        let text = zipf.text(&mut rng, len);
        let page = format!("<html><body>{text}</body></html>");
        let began = Instant::now();
        let _ = words::body_words(&text, "");
        plain.push(began.elapsed());
        let began = Instant::now();
        let _ = words::body_words("", &page);
        html.push(began.elapsed());
    }
    let (plain, html) = (stats(plain), stats(html));
    show("words of a plain-text body", plain);
    show("words of an HTML-only body", html);
    println!(
        "  HTML costs {:.1}x the plain text (p50); about a third of the made-up mails are HTML only",
        html.p50 / plain.p50.max(0.000_001)
    );

    // The query shapes: first run (cold), then warm.
    println!(
        "Queries (first {PAGE} rows, {WARM_UP} warm-up and {TIMED} timed runs; cold = the very first run after loading):",
        PAGE = run::PAGE
    );
    println!(
        "  {:<32} {:>5} {:>9} {:>9} {:>9} {:>9}",
        "shape", "rows", "cold ms", "p50 ms", "p95 ms", "p99 ms"
    );
    let now = 1_796_999_400i64;
    let mut worst = (0.0f64, "");
    for (name, text) in query_shapes(&zipf) {
        let query = crate::search::parse(&text).map_err(|e| e.to_string())?;
        let once = || run::run(&index, &store, account, &query, now, 0, run::PAGE);
        let began = Instant::now();
        let rows = once().map_err(|e| e.to_string())?.len();
        let cold = began.elapsed().as_secs_f64() * 1000.0;
        for _ in 0..WARM_UP {
            once().map_err(|e| e.to_string())?;
        }
        let mut samples = Vec::with_capacity(TIMED);
        for _ in 0..TIMED {
            let began = Instant::now();
            once().map_err(|e| e.to_string())?;
            samples.push(began.elapsed());
        }
        let s = stats(samples);
        println!(
            "  {name:<32} {rows:>5} {cold:>9.2} {:>9.2} {:>9.2} {:>9.2}",
            s.p50, s.p95, s.p99
        );
        if s.p95 > worst.0 {
            worst = (s.p95, name);
        }
    }

    // Search while a build runs on another thread.
    let (db, hex) = (work.db(), key.clone());
    let job = build::start(move || Store::open(&db, &hex), account, None);
    let query = crate::search::parse(&query_shapes(&zipf)[4].1).map_err(|e| e.to_string())?;
    let mut during = Vec::new();
    while !job.is_finished() && during.len() < 10 * TIMED {
        let began = Instant::now();
        run::run(&index, &store, account, &query, now, 0, run::PAGE).map_err(|e| e.to_string())?;
        during.push(began.elapsed());
    }
    let runs = during.len();
    job.finish().map_err(|e| format!("build failed: {e:?}"))?;
    if runs > 0 {
        show("two words, while a build runs", stats(during));
        println!("  ({runs} searches fitted in the build)");
    } else {
        println!("  the build finished before one search could run");
    }
    Ok(SearchNumbers {
        total,
        worst_warm_p95: worst.0,
        worst_shape: worst.1,
    })
}

/// Whether the search key for this database key is stretched (a passphrase).
fn search_key_is_stretched(key: &DbKey) -> bool {
    key.is_passphrase()
}

fn search_report(sizes: &[u32]) -> Result<(), String> {
    println!("Search speed. Timing is reported here and never asserted in the tests.");
    let mut all_numbers = Vec::new();
    for size in sizes {
        all_numbers.push(search_numbers(*size)?);
    }
    println!("\nAgainst the search target (slowest query shape, warm, p95; release build):");
    for n in &all_numbers {
        let word = if n.worst_warm_p95 < SEARCH_TARGET_MS {
            "met"
        } else {
            "MISSED"
        };
        let stretch = if n.worst_warm_p95 < SEARCH_STRETCH_MS {
            ", stretch goal met"
        } else {
            ""
        };
        println!(
            "  {word:<7} {:>7} mails: {:.2} ms ({}) (target under {SEARCH_TARGET_MS:.0} ms, stretch {SEARCH_STRETCH_MS:.0} ms){stretch}",
            n.total, n.worst_warm_p95, n.worst_shape
        );
    }
    Ok(())
}

#[cfg(test)]
mod search_tests {
    use super::*;

    #[test]
    fn bench_search_zipf_words_are_unique_and_skewed() {
        let z = Zipf::new();
        let mut seen = std::collections::HashSet::new();
        for n in 0..Zipf::SIZE {
            assert!(seen.insert(z.word(n).to_string()), "word {n} repeats");
        }
        let mut rng = Rng(7);
        let (mut first, mut last) = (0, 0);
        for _ in 0..50_000 {
            let w = z.pick(&mut rng);
            if w == z.word(0) {
                first += 1;
            }
            if w == z.word(Zipf::SIZE - 1) {
                last += 1;
            }
        }
        assert!(first > 100 * last.max(1), "{first} against {last}");
    }

    #[test]
    fn bench_search_has_14_shapes_that_all_parse() {
        let shapes = query_shapes(&Zipf::new());
        assert_eq!(shapes.len(), 14);
        for (name, text) in shapes {
            let query = crate::search::parse(&text).unwrap();
            assert!(query.expr.is_some(), "{name}");
        }
    }

    #[test]
    fn bench_search_small_run_finds_mail() {
        // A small fake mailbox through the same fill, build and run code.
        let dir = std::env::temp_dir().join(format!("tg-bench-search-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let key = secrets::key_from_passphrase(PASSPHRASE).unwrap();
        let store = Store::open(&dir.join("t.db"), &key).unwrap();
        let account = store.ensure_account(ADDRESS).unwrap();
        let z = Zipf::new();
        fill_with(&store, account, 300, 1, 0, Some(&z), 3).unwrap();
        let built = crate::search::build::load_or_build(
            &store,
            account,
            None,
            &crate::search::build::Progress::default(),
        )
        .unwrap();
        let query = crate::search::parse(&format!("{} ", z.word(0))).unwrap();
        let rows =
            crate::search::run::run(&built.index, &store, account, &query, 1_796_999_400, 0, 50)
                .unwrap();
        assert!(!rows.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
