# Speed

## In plain words

With 20,000 made-up emails, the program shows the inbox about 17 ms after it starts (the target is 100 ms). Scrolling and switching tabs each take about 1 to 2 ms (the target is 50 ms). Every target is met by a wide margin, so nothing needed tuning in step 15.

The first download is a different story. Our own work (decode, save, update the summary table) is about 900 emails a second, so 20,000 emails take about 22 s without any network. On real Gmail the network and Gmail's own limits will be much slower than that, so our part is not the bottleneck.

## Targets

| Measure | Target | Result (this machine) |
|---|---|---|
| Start to inbox on screen, median of 10 | under 100 ms | 16.6 ms (whole process: 23.1 ms) |
| Start to inbox on screen, worst of 10 | under 100 ms | 22.9 ms (whole process: 32.7 ms) |
| Open the inbox, p95 | under 100 ms | 3.8 ms |
| Scroll one step, p95 / p99 | under 50 ms | 0.7 ms / 0.9 ms |
| Scroll while mail is being written, p95 / p99 | under 50 ms | 0.7 ms / 1.3 ms |
| Switch tab, p95 | under 50 ms | 1.8 ms |
| Refresh after sync says "changed", p95 (our own target) | under 50 ms | 6.4 ms |
| First sync, our own work | record only | 20,000 emails in 22.3 s, 898 emails/s |
| First sync, real Gmail, time to first mail | under 10 s | not measured yet: see `docs/manual-checks.md` |
| Cold start right after a reboot | record only | not measured yet: see below |

Peak memory: 24 MB for the inbox screen with 20,000 emails (including the generator); 94 MB for the first-sync test (including the fake server and all 20,000 made-up emails it holds).

## Where this was measured

- Date: 2026-12-18. Release builds (`--release`) only.
- Machine: Intel Core i5-1235U (12 threads), 7 GB RAM, Linux 7.0.0-44 (Ubuntu-style), rustc 1.100.1.
- Temporary folder: `/tmp` on the system disk (ext4, NVMe). **Not** the D: drive: D: is fuseblk and would give slower and different numbers. The cargo build output is on D:, which does not affect the timings.
- Keyring: the system keyring, through the bench's own entry (its own service name), removed again at the end. The key lookup took about 10.5 ms of the start-up. Your real key and database were not used.
- Passphrase mode: the bench uses a fixed throwaway passphrase when no keyring exists. Nothing is typed, so the clock never includes typing. For a real passphrase the clock starts after Enter.
- Mail: made up from a fixed seed (`tests/fixtures/generate.rs`), so runs are comparable. About a third of conversations are in the Inbox, 8% of subjects are hostile (emoji, right to left, very long, escape codes), 5% of messages are only partly stored.

## How to run

```
cargo run --release -- bench all            # start-up, inbox, scroll, tabs, verdict
cargo run --release -- bench startup        # only start-up (10 runs)
cargo run --release -- bench inbox          # only open, scroll, tabs, refresh
cargo run --release -- bench generate       # only the cost of making the mailbox
cargo run --release -- bench sync           # prints the command for the sync test:
BENCH_SYNC_COUNT=20000 cargo test --release --test bench_sync -- --ignored --nocapture
```

`bench sync` is an ignored test, because the fake Gmail server lives in `tests/`. It prints counts, times and sizes only, never mail.

## Cold start (by hand)

Right after a reboot the disk cache is empty, so the first start is slower. To record it: reboot, wait for the desktop, run `cargo run --release -- bench startup` once (or `bench all`), and write the first-run line here. Not measured yet.

## What was tuned

Nothing in step 15. No target was missed, so no code in `src/store`, `src/ui` or `src/secrets.rs` changed, and the database stays at version 12.

One thing to know: the summary-table triggers make saving mail about 9 times slower than saving without them (1,661 against 14,894 messages a second on 20,000 emails). That is what keeps scrolling and opening fast, and it is far below what the network allows, so it stays.

## Search (step 9)

Run it with `cargo run --release -- bench search` (all three sizes, about 7 minutes and 2.6 GB of memory at the top size) or `bench search N` for one size. It prints counts, times and sizes only, never mail. Timing is reported and never asserted in the tests.

### In plain words

The target is **not met**. Most searches stay under 2 ms at 2,000 and 20,000 mails, but a few shapes are slow, and at 100,000 mails several are far over. The slowest shape at each size, warm, p95 (target under 2 ms, stretch 1 ms):

| Mails | Slowest shape | p95 | Verdict |
|---|---|---|---|
| 2,000 | a word, a label and a date | 2.23 ms | missed |
| 20,000 | a word, without another word | 6.84 ms | missed |
| 100,000 | a word, without another word | 95.36 ms | missed |

At 100,000 mails the shapes that miss are a word without another (95 ms), a phrase (22 ms), either of two words (9 ms) and a word being typed (5 ms). The plain one-word, two-word, `from:`, `subject:` and `is:unread` searches stay under 2 ms at every size. Nothing was tuned in this step.

### Build, load, memory, add one mail

| Mails | Build + save | Load from file | File size | Peak memory after build | Add one mail p50 / p95 |
|---|---|---|---|---|---|
| 2,000 | 0.86 s | 178 ms | 3.0 MB | 71 MB | 0.14 / 0.32 ms |
| 20,000 | 10.2 s | 2.6 s | 29 MB | 541 MB | 0.21 / 0.53 ms |
| 100,000 | 71 s | 20.8 s | 147 MB | 2,590 MB | 3.8 / 21.9 ms |

- Memory is the peak of the whole bench process, which also holds the made-up mailbox (1,939 MB after making 100,000 mails). The index alone is the difference, about 650 MB at 100,000 mails. The plan guessed about 180 MB.
- The load time includes stretching the passphrase (600,000 rounds) when the key is a passphrase, and is about 2.6 s at 20,000 mails.
- Search while a build runs on another thread: two words, p95 0.5 ms (2,000), 0.6 ms (20,000), 2.0 ms (100,000).
- HTML-only bodies cost about 4.5 to 5.5 times the words of a plain-text body (0.3 to 0.4 ms against 0.07 ms, p50). About a third of the made-up mails are HTML only.
- Cold is the very first run of a shape right after the index is loaded. At 100,000 mails the first phrase search took 2.4 s, the first prefix search 47 ms. Cold start right after a reboot is still by hand: see above.

### How the mailbox is made

`tests/fixtures/generate.rs` has a second generator, `Zipf`: 5,000 made-up three-syllable words, word number n used about 1/(n+1) as often as word 0. Only `bench search` uses it; the first generator and the sync bench are unchanged. In this mode a third of the mails have only an HTML body, and non-inbox mail has one label (`Work`). The fake mailbox has no label list, so the label query is typed as stored (`label:Work`).

The 14 shapes: one common word, one middling word, one rare word, a word that is nowhere, two words, three words, a phrase, a word being typed, either of two words, a word without another, `from:`, `subject:`, a word with `is:unread`, a word with a label and a date. Each runs 20 warm-up and 300 timed times, for the first 50 rows.

Measured 2026-12-20 on the same machine as above, release build, `/tmp` on the system disk.
