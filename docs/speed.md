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

The numbers in this section are from before the speed fixes. See "Search speed fixes" at the end for what changed and the numbers after each fix.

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

## Search speed fixes

Measured 2026-12-21, same machine, release build, `bench search` at 2,000 / 20,000 / 100,000 mails. Counts, times and sizes only.

### What was measured first (before any change)

At 100,000 mails (96,968 shown): 37.9 million words in all (390 per mail), 14,692 different words, 5.45 million (word, conversation) entries, 10,511 conversations.

- **Slow queries.** Every query asked the index for the whole list of matching conversations, then looked at the first 50 only. A word without another word spent its time on the other side: about 10,000 candidates were pulled from the database in chunks of 100, and almost all were thrown away by the "without" check after the database read. A phrase checked every candidate conversation's mails word by word before showing any. "Either of two words", a word being typed and "no word to start from" each built and sorted a whole new list per search.
- **Memory.** Each saved word of each mail is its own small piece of text in memory (about 56 bytes for a 6-letter word, once per time it is used). 37.9 million of them is about 2.1 GB. The conversation lists are about 0.3 GB. The old note that the index alone was "about 650 MB" was a wrong subtraction.
- **Load, 22.3 s.** Reading the file 0.13 s, decrypting 0.12 s, stretching the key under 0.01 s (keyring key; a passphrase adds the 600,000 rounds), unpacking 19.2 s. Unpacking makes one fresh copy of the text per word use (37.9 million), then adds each mail to the word lists one by one.

### Fix 1: query speed

The index now hands out matches one at a time, newest first, instead of whole lists. The runner starts from the smallest part of the query, drops anything the index alone can rule out (including "without" words) before the database is asked, and stops when it has the 50 rows it wants. The index also keeps the list of all conversations in order, so a search with no word to start from does not sort them every time. No change to the index file.

Search results stay the same: a test (`search::same`) runs the old index and runner (a test-only copy) against the new ones on made-up mail through adds, removes, updates and date changes, over about 1,000 queries of every shape, with skips and limits, and compares matches and order.

Slowest-shape verdict, warm, p95 (target under 2 ms, stretch 1 ms):

| Mails | Before | After |
|---|---|---|
| 2,000 | 2.23 ms, missed (earlier run 1.41 ms) | 1.29 ms, met |
| 20,000 | 8.47 ms, missed | 1.20 ms, met |
| 100,000 | 58.20 ms, missed (95 ms in the step 9 run) | 1.00 ms, met (stretch not met, at the limit) |

Every shape, p95 in ms, before → after:

| Shape | 2,000 | 20,000 | 100,000 |
|---|---|---|---|
| one common word | 0.26 → 0.18 | 0.35 → 0.16 | 0.31 → 0.19 |
| one middling word | 0.20 → 0.13 | 0.41 → 0.17 | 0.24 → 0.17 |
| one rare word | 0.03 → 0.02 | 0.34 → 0.18 | 0.23 → 0.28 |
| a word that is nowhere | 0.00 → 0.00 | 0.00 → 0.00 | 0.00 → 0.00 |
| two words | 0.25 → 0.13 | 0.43 → 0.16 | 1.18 → 0.17 |
| three words | 0.20 → 0.23 | 0.53 → 0.29 | 0.98 → 0.18 |
| a phrase | 0.59 → 0.35 | 5.56 → 0.36 | 18.74 → 0.41 |
| a word being typed (prefix) | 0.31 → 0.13 | 1.07 → 0.16 | 2.21 → 0.34 |
| either of two words | 0.30 → 0.24 | 2.09 → 0.17 | 4.22 → 0.19 |
| a word, without another | 0.58 → 0.02 | 8.47 → 0.14 | 58.20 → 0.60 |
| from: a sender | 0.17 → 0.15 | 0.43 → 0.16 | 0.30 → 0.21 |
| subject: a common word | 0.22 → 0.21 | 0.37 → 0.21 | 0.31 → 0.22 |
| a word, unread only | 0.22 → 0.14 | 1.04 → 0.33 | 0.30 → 0.22 |
| a word, a label and a date | 1.41 → 1.29 | 3.01 → 1.20 | 1.56 → 1.00 |

The remaining slowest shape (a label and a date) spends its time on one database check per candidate conversation, not in the index.

Cold (the very first run of a shape after load) at 100,000 mails: first phrase 2,113 ms → 15 ms, first prefix 22 ms → 0.6 ms. Build, load and memory are unchanged by this fix (build 47 s, load 15 s, peak 2,583 MB in this run; these numbers move by tens of percent from run to run on this machine).

### Fix 2: memory and index size

Every different word now has a number (14,692 at 100,000 mails), and a mail keeps its words as a list of numbers, four bytes each, instead of one small piece of text per word. In the saved file the most used words come first in the dictionary, and a number is written in one byte (words 0 to 127) or two (up to 16,383) instead of four. The file layout changed, so the format number went from 2 to 3: an old file is not read, the index is rebuilt once. A file with a damaged number, or the same mail twice, is refused and rebuilt.

Search results stay the same: the `search::same` test (old index and runner against the new ones) passes unchanged, and a new test saves an index with gaps in its word numbers (words dropped and new ones taking their numbers) and checks the loaded copy answers the same.

| Mails | Peak memory, before → after | File size, before → after | Load, before → after | Add one mail p95, before → after |
|---|---|---|---|---|
| 2,000 | 71 MB → 32 MB | 3.0 MB → 1.1 MB | 135 ms → 69 ms | 0.23 ms → 0.21 ms |
| 20,000 | 529 MB → 135 MB | 29.4 MB → 10.6 MB | 1,746 ms → 621 ms | 0.39 ms → 0.21 ms |
| 100,000 | 2,583 MB → 599 MB | 147.1 MB → 53.0 MB | 15.0 s → 4.2 s | 17.5 ms → 0.35 ms |

Slowest query shape, warm, p95 after this fix (target under 2 ms): 2,000 mails 1.09 ms, 20,000 mails 1.16 ms, 100,000 mails 1.03 ms (a word, a label and a date, every time). All met; the stretch goal of 1 ms is not met at any size. The other shapes did not move beyond run-to-run noise.

Peak memory is the whole bench process (the made-up mailbox on disk is not held, 20 MB after making it). The 599 MB at 100,000 mails is the index plus the transient copies of the build and the save; the word lists per conversation are the biggest part left (5.45 million entries). Build time is dominated by reading the store and splitting words, and moved by tens of percent between runs (41.7 s here, 78 s in the first run before any fix, 47 s after fix 1), so it is not a result of this fix.

### Fix 3: load and build time

What changed: (1) a saved file is turned into the index in one pass, each
word's lists built from sorted input instead of one insert at a time;
(2) the "different words of a mail" step uses a scratch table instead of a
sort, and word lookup uses a hash map; (3) plain ASCII text skips the
accent-stripping step (a test proves it folds the same as the full path);
(4) a build splits the words of each batch of mail over up to 3 worker
threads (all cores but one), results joined in the original order, so the
index is the same.

| Mails | Build before | Build after | Load before | Load after |
|---|---|---|---|---|
| 2,000 | 0.4 s | 0.31 s | 69 ms | 36 ms |
| 20,000 | 7.2 s | 4.3 s | 621 ms | 244 ms |
| 100,000 | 78 s (first run) | 40 s | 4.2 s | 1.4 s |

Memory (605 MB at 100,000) and file size (53 MB) are unchanged. Add one mail
at 100,000: p95 0.32 ms. Slowest query shape p95: 0.90 / 1.05 / 1.09 ms.

Not met: the first build at 100,000 mails still takes about 40 s (the fake
mailbox spends much of it in the store read, about 2 s per 20,000 mails),
and load is 1.4 s. Neither blocks launch: both run on a background thread
and the app is usable meanwhile (search shows progress until it is ready).
The 1 ms stretch goal for queries is missed at 20,000 and 100,000.

## Date changes and memory (2026-12-25)

Each word list is now one packed sorted queue instead of a hash map plus a tree, and catching up applies all date changes to a list in one go. The last change forces the step that moves one conversation within one list to be inlined.

Memory, build and load are much better. Date changes are mixed: moving a conversation to or from the oldest end and catching up 500 changes are faster than the original, while other single changes, replies and catching up 50 are slower, some by a lot. Single changes still take a few milliseconds at most.

### Date changes and hard searches

100,000 made-up mails, release builds, CPU governor `performance`, same machine as above. Original, last round (without the inline line) and current were run alternately, 5 times each. Median [min-max] in ms. A **miss** means the current median is worse than the original.

| Case | Original | Last round | Current | Against original |
|---|---|---|---|---|
| date: oldest to newest, most words, p50 | 7.744 [7.176-8.618] | 4.256 [2.464-4.634] | 4.054 [2.966-4.343] | -48% |
| date: oldest to newest, most words, p95 | 10.069 [9.661-10.737] | 6.448 [3.444-6.515] | 6.309 [3.824-6.606] | -37% |
| date: middle to newest, p50 | 0.003 [0.003-0.004] | 0.105 [0.098-0.113] | 0.103 [0.094-0.111] | **miss** +3333% |
| date: middle to newest, p95 | 0.004 [0.004-0.006] | 0.217 [0.116-0.236] | 0.229 [0.116-0.248] | **miss** +5625% |
| date: random to newest, p50 | 0.151 [0.147-0.17] | 0.731 [0.557-0.785] | 0.626 [0.519-0.654] | **miss** +315% |
| date: random to newest, p95 | 0.812 [0.738-1.015] | 3.277 [2.356-3.734] | 2.815 [2.126-2.981] | **miss** +247% |
| date: a few places, p50 | 0.148 [0.131-0.155] | 0.519 [0.422-0.544] | 0.467 [0.375-0.523] | **miss** +216% |
| date: a few places, p95 | 1.393 [1.339-1.629] | 2.816 [2.093-3.336] | 2.403 [1.795-2.746] | **miss** +73% |
| date: newest to oldest, p50 | 7.397 [6.424-7.875] | 7.639 [4.516-7.715] | 6.112 [4.267-6.33] | -17% |
| date: newest to oldest, p95 | 9.805 [8.79-10.137] | 9.604 [5.996-9.899] | 8.446 [5.463-8.527] | -14% |
| reply (date + add), p50 | 0.335 [0.311-0.366] | 0.951 [0.785-1.064] | 0.844 [0.687-0.958] | **miss** +152% |
| reply (date + add), p95 | 1.467 [1.423-1.809] | 4.375 [3.195-4.531] | 3.586 [2.793-4.033] | **miss** +144% |
| catch-up of 50 date changes, p50 | 17.622 [15.89-18.642] | 22.796 [17.92-23.778] | 22.63 [18.357-23.993] | **miss** +28% |
| catch-up of 50 date changes, p95 | 25.692 [23.138-30.342] | 26.936 [20.672-33.403] | 27.662 [20.909-41.293] | **miss** +8% |
| catch-up of 500 date changes, p50 | 182.976 [146.784-190.907] | 82.826 [66.152-96.658] | 85.108 [67.058-86.378] | -53% |
| catch-up of 500 date changes, p95 | 211.581 [191.826-367.718] | 94.266 [73.637-101.63] | 93.518 [72.71-100.043] | -56% |
| common without common, p50 | 0.785 [0.636-0.882] | 1.591 [1.394-1.851] | 1.693 [1.465-1.87] | **miss** +116% |
| common without common, p95 | 1.617 [0.878-1.758] | 2.957 [1.678-3.383] | 2.962 [1.638-3.417] | **miss** +83% |
| two words rarely together, p50 | 0.26 [0.22-0.313] | 0.216 [0.203-0.232] | 0.249 [0.202-0.315] | -4% |
| two words rarely together, p95 | 0.692 [0.241-0.807] | 0.529 [0.222-0.572] | 0.655 [0.234-0.774] | -5% |

No case is slower than the last round beyond the spread between runs. The largest rise in a median is two words rarely together (p50 +15%, p95 +24%), with fully overlapping ranges.

### Memory, build and load

These and the next table come from the last round: 3 runs each, without the inline line, not alternated. They were not measured again.

| Measure | Original | Last round |
|---|---|---|
| Build and save | 56.26 s | 28.13 s |
| Load | 1.8575 s | 1.0315 s |
| Live memory after build | 511 MB | 269 MB |
| Peak memory after build | 576 MB | 334 MB |
| Live memory after load | 447 MB | 276 MB |
| Live memory after 10,000 mixed changes | 554 MB | 277 MB |

### Every other miss against the original

Median in ms, from the same last-round logs. Cases in the first table are left out.

| Case | Original | Last round |
|---|---|---|
| first add after load p50 | 0.12 | 0.245 |
| first add after load p95 | 0.12 | 0.245 |
| add (newest) p50 | 0.04 | 0.057 |
| add (newest) p95 | 0.081 | 0.233 |
| update (newest) p50 | 0.048 | 0.08 |
| update (newest) p95 | 0.094 | 0.292 |
| remove (newest) p50 | 0.011 | 0.023 |
| remove (newest) p95 | 0.017 | 0.052 |
| three words cold | 0.78 | 0.79 |
| a word being typed (prefix) cold | 0.37 | 0.4 |
| a word, without another p95 | 1.08 | 1.87 |
| subject: a common word cold | 0.25 | 0.39 |

Worst single runs (`max`) are not listed. The query target (under 2 ms, p95) is still met by every search shape in these runs.

## Search memory: before and after (2026-12-26)

Three changes made the search index smaller. This section gives the memory for all three together, and what each one cost in speed. All mail here is synthetic (made up from a fixed seed), not real mail.

In plain words: with 100,000 synthetic emails, the search index needs 112 MB once loaded, down from 447 MB. The most it needs while being built for the first time is 178 MB, down from 576 MB. The price is that some index updates, saving and a few searches got slower, and several of those checks missed our limits. They are listed below.

### Where the data goes

Mail goes into the encrypted database first. The search index is built from the database, never from Gmail directly, and only the open window holds it.

```mermaid
flowchart TD
    gmail["Gmail"]
    takeout["Google Takeout file"]

    subgraph computer["Your computer"]
        sync["Sync<br/>first download, then changes"]
        import["Takeout import"]
        db[("mail.db<br/>encrypted mail, plus your<br/>waiting changes and drafts")]
        send["Senders<br/>changes and new mail"]
        words["Split mail into words"]
        index["Search index in memory"]
        file[("search.idx<br/>encrypted saved index")]
        query["Search<br/>newest matches first"]
        screen["Screen"]
    end

    gmail -->|"IMAP, read only"| sync
    gmail -->|"IMAP, IDs, labels and dates"| import
    takeout -->|"mail text"| import
    sync --> db
    import --> db
    db -->|"inbox and conversations"| screen
    screen -->|"your changes and drafts"| db
    db --> send
    send -->|"IMAP and SMTP"| gmail

    db -->|"new or changed mail"| words
    words --> index
    index -->|"saved after a build or on close"| file
    file -->|"loaded at start"| index
    screen -->|"what you type after /"| query
    index -->|"matching conversations"| query
    db -->|"labels, read, starred, dates"| query
    query -->|"results"| screen
```

### What changed inside the index

The index keeps two big things: for each word, a list of the conversations that hold it, and for each mail, a record of its words in order (needed for phrases).

```mermaid
flowchart LR
    subgraph before["Before"]
        direction TB
        b1["Word list<br/>a hash map plus a sorted tree"]
        b2["Mail record<br/>4 bytes for every word"]
    end

    subgraph after["Now"]
        direction TB
        a1["Word list<br/>one sorted queue, 8 bytes an entry:<br/>thread number and mail count"]
        a2["Thread table<br/>number to Gmail thread ID and date,<br/>once per conversation"]
        a3["Mail record<br/>1 to 5 bytes a word,<br/>common words get the short ones"]
        a1 -->|"looks up"| a2
    end

    b1 -->|"1. merged lists<br/>3. short thread numbers"| a1
    b2 -->|"2. packed records"| a3
```

1. **Merged word lists** (4dc3268). Each word had a hash map and a sorted tree holding the same conversations. Now it has one sorted queue, 20 bytes an entry.
2. **Packed records** (a8bf60a). A word in a mail's record took 4 bytes. Now it takes 1 to 5, and the most used words get the shortest numbers. On the normal set all records together went from 151,772,716 to 53,329,358 bytes.
3. **Short thread numbers** (7eac31f). A list entry held the long thread ID and the date. Now it holds a short number, and the ID and date are in one table, once per conversation instead of once per entry. An entry went from 20 to 8 bytes.

The saved file's format did not change, so no rebuild is needed.

### Memory

Measured on 2026-12-26 with the same small program built against both versions: the commit just before the first change (d2182a1) and `main` with all three (6b45088). Both read identical copies of the same mailboxes. Release builds, same machine as above, 2 runs each. The runs agreed to within 1 MB; the higher one is shown. MB is 1,048,576 bytes.

- **Normal set:** 100,000 synthetic emails, 14,692 different words.
- **Heavy set:** 100,000 synthetic emails with many one-off words, such as order numbers would be: 2,229,052 different words. It shows how the saving shrinks when the words themselves take most of the room.

| Memory | Normal, before | Normal, now | Heavy, before | Heavy, now |
|---|---|---|---|---|
| Peak during the first build and save | 576 MB | 178 MB (-69%) | 2,172 MB | 913 MB (-58%) |
| Held after the first build | 511 MB | 112 MB (-78%) | 1,975 MB | 716 MB (-64%) |
| Peak while loading the saved index | 502 MB | 114 MB (-77%) | 2,119 MB | 750 MB (-65%) |
| Held after loading | 447 MB | 112 MB (-75%) | 1,906 MB | 716 MB (-62%) |

This counts what the program asked for, not what the system shows for the process, which is somewhat higher (normal set after loading: 464 MB before, 123 MB now). About 97,000 of the 100,000 emails are in the index; the rest are marked removed. Real mail has not been measured.

### What it cost in speed

Each change was timed against the version just before it, old and new in turn, on the same machine. The three were **not** timed together from start to finish, so do not add the percentages up. Times also differ between days on this machine: compare only within a row.

The limit was 10% slower for every check, on the median of the runs' p50 (packed records: 3 runs, short thread numbers: 5 runs, but 3 for the build). Search results were identical in every comparison.

**Merged word lists.** Several checks were slower than the original, some by a lot. They are in "Date changes and memory (2026-12-25)" above.

**Packed records** missed the limit in these checks:

| Set | Check | Before | After | |
|---|---|---|---|---|
| normal | save the index | 560 ms | 687 ms | +23% |
| normal | load, as read before the other checks | 0.772 s | 0.860 s | +11% |
| normal | first add after load | 0.169 ms | 0.196 ms | +16% |
| normal | remove a mail, newest conversation | 0.017 ms | 0.020 ms | +18% |
| normal | remove a mail, oldest conversation | 0.009 ms | 0.011 ms | +22% |
| normal | date: newest to oldest | 3.968 ms | 5.578 ms | +41% |
| normal | date: oldest to newest, most words (allowed to miss) | 3.271 ms | 3.611 ms | +10.4% |
| heavy | first build and save | 33.07 s | 36.97 s | +12% |
| heavy | first add after load | 1.022 ms | 2.774 ms | +171% |
| heavy | add a mail, new conversation | 0.049 ms | 0.055 ms | +12% |
| heavy | add a mail, newest conversation | 0.049 ms | 0.054 ms | +10.2% |

- Load was read three times per run on the normal set: +7%, +11% and +11%.
- A 12-round rerun of some of these checks agreed on save (+18%), removing mail (+16% and +26%) and the heavy build (4 rounds, +11%). It did not repeat the normal set's "first add after load" miss (-1%). It also put adding a mail to a new conversation, normal set, at +11%.
- Phrase search got faster: the three common-word phrases take 56 to 79% less time in the index.

**Short thread numbers** missed the limit in these checks:

| Set | Check | Before | After | |
|---|---|---|---|---|
| normal | remove a mail, oldest conversation | 0.011 ms | 0.014 ms | +27% |
| normal | search: the most common word then a rare one, as a phrase | 0.017 ms | 0.021 ms | +24% |
| normal | search: a common word without another | 1.338 ms | 1.588 ms | +19% |
| heavy | search: a common word without another | 1.525 ms | 1.696 ms | +11% |

- "A common word without another" had its own limit, under 2 ms, and meets it: the p95 is 1.74 ms (normal) and 1.84 ms (heavy).
- Most date changes got faster. On the normal set, a middle conversation moving to newest went from 0.104 to 0.037 ms, a reply from 0.604 to 0.302 ms, and catching up 50 changes from 17.7 to 11.8 ms.

**Slow runs (p95).** The limit was not judged on p95, but these p95 medians also rose by more than 10% where the p50 did not: with packed records, a common word without another (normal, 1.553 to 2.390 ms), a rare phrase search (normal, 0.180 to 0.268 ms), adding a mail to a new conversation (normal, 0.067 to 0.074 ms) and an update with new words (heavy, 0.114 to 0.147 ms); with short thread numbers, removing a mail from the newest conversation (heavy, 0.023 to 0.026 ms).

## Focus view (2026-12-27)

Measured with `tgm bench focus 20000`: 20,000 made-up emails, 10,826 of them in the inbox, one gold address and three word sets that need the full text of every email (the worst case). Same machine as above, throwaway passphrase, one run.

| Measure | Target | Result |
|---|---|---|
| Open the focus view once it is ready, p95 | under 100 ms | 1.3 ms |
| Scroll one step while the list is worked out again, p95 / p99 | under 50 ms | 1.2 ms / 2.1 ms |
| Work the list out from nothing (every start, and when a rule changes) | record only | 1.14 s, in the background |
| After one new email | record only | 0.11 s, in the background |

A start takes about a second in the background, so what was decided for each email is not saved in the database.
