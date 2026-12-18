//! Speed of our own work in a first sync (step 15). Ignored by default: run
//!
//!     cargo test --release --test bench_sync -- --ignored --nocapture
//!
//! A fake Gmail holds N made-up messages (default 20,000; set
//! `BENCH_SYNC_COUNT` for another number) and the real first-download code
//! saves them into a temporary encrypted database. There is no network, so
//! the time is our own work: parsing, decoding, summary triggers and writes.
//! No real mailbox, keyring or database is touched. Only counts, times and
//! sizes are printed, never mail.

mod fake_imap;
#[path = "fixtures/generate.rs"]
mod generate;

use std::sync::Arc;
use std::time::Instant;

use fake_imap::{FakePart, GmailMessage, GmailOptions, start_gmail};
use generate::{Rng, SENDERS, WORDS, hostile_subject, lorem, thread_size};
use terminal_gmail::imap::connect::{ByteCounter, Counted, login};
use terminal_gmail::secrets::{AppPassword, key_from_passphrase};
use terminal_gmail::store::Store;
use terminal_gmail::sync::budget::{Budget, Limits, ManualClock};
use terminal_gmail::sync::{Pacing, Reconnect, initial_sync};
use tokio::io::DuplexStream;

const ADDRESS: &str = "bench@example.test";
const SECRET: &str = "zqxjvkwpmbtnrhgf";
const START: i64 = 1_800_000_000;

type TestStream = Counted<DuplexStream>;

fn peak_memory_mb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        })
        .map_or(0, |kb| kb / 1024)
}

/// The same kind of mail as the inbox bench: conversations of mixed size, a
/// share of hostile subjects, bodies of 300 to 5,300 characters.
fn made_up_mail(total: u32) -> Vec<GmailMessage> {
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15 ^ 1);
    let mut out = Vec::with_capacity(total as usize);
    let mut uid = 0u32;
    let mut thread = 7_000_000u64;
    while uid < total {
        thread += 1;
        let size = thread_size(&mut rng).min(total - uid);
        let subject = if rng.below(100) < 8 {
            hostile_subject(&mut rng)
        } else {
            format!(
                "{} {} {}",
                WORDS[rng.below(16) as usize],
                WORDS[rng.below(16) as usize],
                thread
            )
        };
        // The fake prints headers on one line each: no line breaks inside.
        let subject: String = subject.chars().filter(|c| !c.is_control()).collect();
        for _ in 0..size {
            uid += 1;
            let id = 2_000_000 + u64::from(uid);
            let mut m = GmailMessage::simple(uid, id, thread);
            m.headers[0].1 = subject.clone();
            m.headers[1].1 = SENDERS[rng.below(10) as usize]
                .chars()
                .filter(|c| c.is_ascii())
                .collect::<String>();
            let len = 300 + rng.below(5_000) as usize;
            let text = lorem(&mut rng, len).replace('\n', "\r\n");
            m.parts = vec![FakePart::text("text/plain", &text)];
            out.push(m);
        }
    }
    out
}

#[tokio::test]
#[ignore = "speed test: run it on purpose, in a release build"]
async fn bench_sync_first_download() {
    if cfg!(debug_assertions) {
        eprintln!("Warning: this is a debug build. The numbers mean nothing; use --release.");
    }
    let total: u32 = std::env::var("BENCH_SYNC_COUNT")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(20_000);

    // Make the fake's mail first, so only the sync is timed.
    let made = Instant::now();
    let mail = made_up_mail(total);
    let fake = start_gmail(GmailOptions::default());
    {
        let mut st = fake.state.lock().unwrap();
        st.messages = mail;
    }
    let make_time = made.elapsed();
    let memory_before = peak_memory_mb();

    let dir = std::env::temp_dir().join(format!("tg-bench-sync-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("mail.db"), &key_from_passphrase("k").unwrap()).unwrap();
    let account = store.ensure_account(ADDRESS).unwrap();

    let counter = ByteCounter::new();
    let password = AppPassword::from_typed(SECRET).unwrap();
    let mut session = login(Counted::new(fake.stream, &counter), ADDRESS, &password)
        .await
        .unwrap();

    // A budget that cannot run out, so the daily limit never cuts the run
    // short: this measures our work, not Gmail's cap.
    let limits = Limits {
        daily_bytes: 1 << 50,
        ..Limits::default()
    };
    let mut pacing = Pacing::new(
        Budget::new(&store, account, limits, Arc::new(ManualClock::new(START))),
        counter.clone(),
        |_| {},
        || -> Reconnect<'_, TestStream> { Box::pin(async { None }) },
    );
    let mut first_screen = None;
    let began = Instant::now();
    let result = initial_sync(&mut session, &store, account, &mut pacing, &mut |_| {
        first_screen.get_or_insert_with(|| began.elapsed());
    })
    .await;
    let took = began.elapsed();
    let summary = result.expect("the first sync must finish");

    let saved = store.account_message_count(account).unwrap();
    let seconds = took.as_secs_f64().max(f64::EPSILON);
    println!("\nFirst sync against the fake, our own work only ({total} messages):");
    println!("  made the fake's mail      {:>9.1} ms", ms(make_time));
    println!(
        "  first progress report     {:>9.1} ms",
        ms(first_screen.unwrap_or(took))
    );
    println!("  finished                  {:>9.1} ms", ms(took));
    println!(
        "  saved                     {saved:>9} messages ({:.0} per second)",
        f64::from(saved) / seconds
    );
    println!(
        "  peak memory               {:>9} MB (before the sync: {memory_before} MB; includes the fake server)",
        peak_memory_mb()
    );
    assert!(summary.complete(), "the sync did not finish");
    assert_eq!(saved, total);
    let _ = std::fs::remove_dir_all(&dir);
}

fn ms(d: std::time::Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}
