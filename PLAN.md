# Terminal Gmail: plan for the first piece

Status: **approved on 2026-12-11.**

Final decisions at approval:

1. **Scope:** all 17 steps stay (0 to 16). Stop after step 9 so you can try the inbox.
2. **Speed targets:** all three stay (100 ms to inbox, 50 ms tab switch or scroll, 10 s to first mail). We can loosen them after step 4 if real Gmail can't hit them.
3. **async-imap:** keep a small patched copy inside the project with the one addition for conversations. Nothing goes to the original project without your OK.

## What this piece does

Log in with a Gmail app password, save mail on your computer, show a Gmail-like full-screen inbox, read emails, and change them (read, star, archive, trash, spam, labels). It works offline, except the Trash view, which needs internet.

Not in this piece: search, the focus view. (Sending and replying were added in step 19.)

## Your decisions

| Topic | Decision |
|---|---|
| Connection | IMAP with `async-imap`, app password |
| Saved locally | All mail except spam and trash: headers and full text/HTML now, attachments and inline pictures when opened. Trash is fetched only when its view is opened, and is not saved |
| Storage | SQLite for everything, **encrypted** |
| Secrets | System keyring; if there is none, a passphrase at each start |
| Opened attachments | Kept encrypted in the database; temporary plain copy for viewing |
| Server changes | Changes in the app show up on Gmail web and phone |
| Actions | Read/unread, star, archive, trash, restore from Trash, report spam, add/remove labels |
| Reading | Open a message: clean readable text and attachments, understandable by a non-technical person |
| Hard-to-show mail | A key and button that open that email in Gmail in the browser |
| Inbox | Conversations (one row per thread), looks like Gmail: category tabs, rows, left sidebar |
| Controls | Mouse and Gmail's keyboard shortcuts |
| Mistakes | Undo for a few seconds, like Gmail |
| New mail | Appears instantly while the app is open |
| First download | Newest first, full speed with back-off, stop at about 2,000 MB a day, resume by itself |
| Offline conflicts | Your queued actions apply on top; only what you changed is touched; mail trashed elsewhere stays trashed |
| Accounts | One now, database ready for more |
| Platforms | Linux, macOS, Windows |
| Licence | MIT or Apache-2.0 |
| Speed | Start to visible inbox under 100 ms with 20,000 emails |
| Testing | Fake server for automatic tests, throwaway Gmail account by hand |
| Rust libraries | You asked me to choose (below) |

## Libraries I chose

Versions checked on 2026-12-11; recheck when adding them.

| Job | Choice | Why |
|---|---|---|
| Screen | `ratatui` 0.30 + `crossterm` | By far the most used; mouse and all three systems |
| Async | `tokio` 1 | `async-imap` defaults to the discontinued `async-std`, so turn defaults off |
| IMAP | `async-imap` 0.12, features `runtime-tokio`, `compress` | Decided; compression saves download |
| TLS | `tokio-rustls` | No system OpenSSL needed for the connection |
| Database | `rusqlite`, feature `bundled-sqlcipher-vendored-openssl` | Encrypted, full-text search included for later |
| Secrets | `keyring` 4 (or `keyring-core` plus per-system stores) | Native keyring on all three systems |
| Email parsing | `mail-parser`, `html2text` | Handles encodings; readable text from HTML |
| Open browser/files | `open` | Same call on all three systems |

## Calls I made myself (tell me if you disagree)

- Licence is dual "MIT OR Apache-2.0".
- Working name `terminal-gmail`.
- Database lives in the system's normal app-data folder, never in the project folder.
- Settings are few, in a TOML file; no password in it.
- One running copy at a time (lock file).
- Undo window is 5 seconds.
- Dates shown like Gmail: time today, "Dec 3" this year, full date before that.
- Remote pictures are never downloaded.
- Colours follow your terminal's theme.
- Conversation actions copy Gmail: read, archive, trash, spam and labels apply to the whole thread; star marks the newest message; unstar clears all.

## Conflicts and warnings from the docs

1. **Daily cap.** Gmail allows about 2,500 MB of IMAP download a day ([Google](https://knowledge.workspace.google.com/admin/gmail/gmail-bandwidth-limits?hl=en)). A big mailbox takes several days to save fully.
2. **App passwords** need 2-Step Verification, are missing on some work, school and Advanced Protection accounts, and Google discourages them ([Google](https://support.google.com/mail/answer/185833?hl=en)). Some users will not be able to log in. Keep the login code separate so OAuth can be added.
3. **Gmail settings can hide mail.** "Folder size limits" or hiding All Mail from IMAP means incomplete data. A missing All Mail folder is detectable; a size limit can only be guessed (count is exactly 1000, 2000, 5000 or 10000), so the setup screen mentions both.
4. **`async-imap` has no accessor for Gmail's conversation ID** (`X-GM-THRID`), although its parser reads it. Needs a small patch (step 5).
5. **`async-imap` has no QRESYNC support**, so removed mail is found by comparing ID lists (step 8).
6. **Encrypted database builds** need a C compiler and Perl, which is extra work on Windows.
7. **Sessions** last about 24 hours ([Google](https://developers.google.com/workspace/gmail/imap/imap-smtp)); reconnect is required. I found no official figure for the connection limit (often quoted as 15); we use 3.
8. **Your machine:** I found no `cargo` or `rustc` on the PATH, and the project folder is on a `fuseblk` drive (probably NTFS).

## Design in brief

- **One source folder.** Sync only the All Mail folder (found by its `\All` marker, since its name is translated). It already excludes spam and trash. The Trash view is the exception: it reads the Trash folder when opened and saves nothing. "Inbox", "Starred", "Sent" and labels are read from each message's Gmail labels and flags.
- **IDs.** A message is `(account, X-GM-MSGID)`, a conversation `(account, X-GM-THRID)`. IMAP UIDs are only a lookup, because they can be reset.
- **Server state and your changes are kept apart.** Sync writes what Gmail says. Your actions go into a queue. The screen shows both combined, so a sync never overwrites a pending change.
- **Conversation summary table.** One ready-made row per thread, updated on every write, so the list never has to compute anything over 20,000 emails.
- **Connections:** waiting for new mail (IDLE) and background download share one; attachments have one; your actions have their own (3 in all).
- **Nothing waits for the network.** The screen is drawn from the database first. The Trash view is the exception: it needs internet.
- **Ready for later:** the queue can hold outgoing mail (durable writes, never dropped without telling you); full headers (`Message-ID`, `References`, `Reply-To`) are saved for replies; body text is saved as plain text for full-text search; sender, labels and headers are columns for focus rules.

## Steps

Each step ends with all earlier tests still passing. Commands are what you run yourself.

### Step 0. Install Rust (you)

- **Files:** none.
- **Change:** install Rust with rustup from rustup.rs (1.88 or newer), plus a C compiler and Perl. Set `CARGO_TARGET_DIR` to a folder in your home directory, off the `fuseblk` drive.
- **Could break:** old distro Rust shadowing rustup.
- **Check:** `cargo --version`, `cc --version`, `perl --version`, `echo $CARGO_TARGET_DIR`.

### Step 1. Project skeleton

- **Files:** `Cargo.toml`, `src/main.rs`, `.gitignore`, `LICENSE-MIT`, `LICENSE-APACHE`, `README.md`.
- **Change:** `git init`, empty app, logging to a file.
- **Could break:** committing secrets or databases (ignored from the start).
- **Check:** `cargo run -- --version` prints a version; `git status` shows no build output.

### Step 2. Encrypted database and secrets

- **Files:** `src/store/{mod,schema}.rs`, `src/secrets.rs`.
- **Change:** SQLCipher database with versioned schema, write-ahead log. A random key is kept in the keyring. Without a keyring, your passphrase unlocks the database, and the app password is stored inside it.
- **Could break:** OpenSSL build failure; locked or missing keyring; lost key (recovery: delete and download again, after warning about unsent changes).
- **Check:** `cargo test store secrets` (uses a fake keyring): reopens with the right key, fails with a wrong one, and a stored test subject cannot be found in the raw file bytes.

### Step 3. Login and fake server

- **Files:** `src/imap/{mod,connect}.rs`, `src/ui/setup.rs`, `tests/fake_imap/`, `tests/login.rs`.
- **Change:** first-run screen in plain words: how to create an app password, hidden input, spaces removed. TLS to `imap.gmail.com:993`. A small fake IMAP server in the tests, connected in memory. Clear messages for wrong password, no internet, IMAP blocked.
- **Could break:** the password leaking into logs (`async-imap` trace logging must stay off); plain-text connections must be impossible in the real app.
- **Check:** `cargo test login`: success, wrong password, dropped connection, and a test that logs at the highest level and asserts the password never appears.

### Step 4. Check real Gmail behaviour (throwaway account)

- **Files:** `src/diagnose.rs`, `docs/gmail-notes.md`.
- **Change:** `terminal-gmail diagnose` prints server features (CONDSTORE, MOVE, UIDPLUS, COMPRESS), folder markers and message counts, and no mail content. With a `--write` flag, on a test account only, it tries label removal and shows whether the change number (MODSEQ) moves.
- **Could break:** assumptions below proving false; if so we revise steps 8, 10 and 13 before building them.
- **Check:** run `cargo run -- diagnose --write` on the throwaway account and compare with Gmail web.

### Step 5. Conversation ID patch

- **Files:** a patched copy in `vendor/async-imap/`, `Cargo.toml`.
- **Change:** add a `gmail_thr_id()` accessor to the copy. Nothing goes to the original project without your OK.
- **Could break:** the copy falling behind upstream fixes.
- **Check:** `cargo test thread_id` reads the ID from the fake server.

### Step 6. First download

- **Files:** `src/sync/{mod,initial}.rs`, `src/mime.rs`, `src/store/messages.rs`.
- **Change:** list all IDs, work from newest to oldest. First batch is small (about 50) so mail appears quickly. Per batch: IDs, labels, flags, date, headers, structure, then only the text/HTML parts. Always use `BODY.PEEK` so nothing gets marked read. Save progress after each batch.
- **Could break:** odd encodings or broken emails (store what we can, never stop the sync); large-response parsing bugs (`async-imap` issue #71); changed UIDs (match by Gmail ID, no re-download); errors silently ending a fetch stream (issue #151: verify counts per batch).
- **Check:** `cargo test initial_sync`: newest first, resumes after being cut off, no duplicates, attachments not downloaded, nothing marked read, one broken message does not stop it.

### Step 7a. Daily budget, back-off, wait and resume

- **Files:** `src/sync/budget.rs`, `src/sync/pacing.rs`, `src/imap/connect.rs` (byte counter).
- **Change:** count downloaded bytes over a rolling 24 hours, stop download at about 2,000 MB, say plainly that the limit is reached and when it retries, then wait and resume in the same run. Replaces step 6's temporary 2,000-message guard. Wait longer after each throttling error. Opening an attachment and new mail still work. Count uncompressed bytes until we know how Gmail counts. The budget and back-off logic must not depend on the screen, so a background program can use it later (step 17).
- **Could break:** other devices using up the cap; clock changes; the connection dying during a long wait.
- **Check:** `cargo test budget` with a fake clock and a tiny limit: stops, survives restart, resumes.

### Step 7b. Takeout import

- **Files:** `src/import/`, `tests/takeout_import.rs`, `src/main.rs`.
- **Change:** load a Google Takeout mbox export into the same database, so a very large mailbox does not have to come through the daily IMAP limit. Mail is stored only when it can be matched to its real Gmail ID; the rest is downloaded normally. Needs the Takeout facts checked on the throwaway account first.
- **Could break:** untrusted mbox parsing (control characters, attachment names); wrong matches; files of tens of GB.
- **Check:** `cargo test takeout` with a small generated mbox; a real Takeout of the throwaway account matches all its messages with nothing downloaded twice.

### Step 8. Staying up to date

- **Files:** `src/sync/{incremental,idle}.rs`.
- **Change:** IDLE for instant new mail, renewed regularly. Every few minutes, and on reconnect: fetch only what changed (`CHANGEDSINCE`, sent in the fetch query) and compare ID lists to find mail moved to trash or spam or deleted. Reconnect by itself after sleep, network loss and session expiry.
- **Could break:** missed changes if label edits don't move MODSEQ (see step 4; fallback is re-reading labels periodically); a half-finished ID list must never cause local deletion.
- **Check:** `cargo test incremental`: new mail, flag and label changes, removal, dropped connection, cut-off ID list deletes nothing. Manual: send mail to the test account and watch it appear.

### Step 9. Inbox screen

- **Files:** `src/ui/{app,list,status}.rs`, `src/store/threads.rs`.
- **Change:** full-screen conversation list, newest first: star, senders, count, subject, preview, date; unread in bold. Only visible rows are read. Status line for offline, progress ("saved 4,200 of 20,000") and errors. Mouse and keys (j/k, Enter, `?` help). Strip control characters from all email text.
- **Could break:** emoji and Arabic or Urdu text misaligning columns; tiny terminals; terminal not restored after a crash; hostile subjects.
- **Check:** `cargo test ui` compares rendered screens (wide, narrow, offline, escape codes in a subject). Manual: disconnect the network and start the app.

### Step 10. Tabs and sidebar

- **Files:** `src/ui/{sidebar,tabs}.rs`, `src/sync/categories.rs`, `src/store/{schema,threads}.rs`.
- **Change:** sidebar with Inbox, Starred, Sent, All Mail and your labels. Tabs Primary, Promotions, Social, Updates, Forums, filled with Gmail's own search (`category:...`), which returns IDs only. Empty tabs are hidden. Choosing a label in the sidebar shows its conversations from saved mail, so it works offline. No creating, renaming or deleting labels.
- **Could break:** tabs differing from the web, especially if you turned them off there; non-English label names (decode IMAP's UTF-7). Slow label lists: the conversation table records Inbox and starred but not other labels, so it likely needs a database upgrade. Lists are incomplete until the first download finishes.
- **Check:** `cargo test categories labels`. Manual: compare tab contents with Gmail web on the test account. With the network off, open a label; later compare it with Gmail web.

### Step 11. Reading an email

- **Files:** `src/ui/reader.rs`, `src/render.rs`.
- **Change:** open a conversation, newest message expanded, older ones collapsed. Plain text, or HTML turned into tidy text; long links shortened but clickable or selectable; quoted history folded. Opening marks it read (queued, step 13). "Open in Gmail" button and key.
- **Could break:** messy newsletter HTML; the browser link format or choosing the right Google account.
- **Check:** `cargo test render` on made-up sample emails. Manual: the browser button opens the same conversation.

### Step 12. Attachments

- **Files:** `src/attachments.rs`, `src/ui/reader.rs`.
- **Change:** list name and size; download on open, store encrypted, write a temporary plain copy, open it with the system viewer. Delete copies on exit and any leftovers on next start.
- **Could break:** dangerous file names (never use them as paths); programs and scripts (warn, do not open directly); Windows keeping a file locked; offline and not yet downloaded (say so).
- **Check:** `cargo test attachments`: name with `../`, second open needs no download, temp folder empty after exit.

### Step 13. Changes: read, star, archive, trash

Status: **done** (real-Gmail checks are still to run, see `docs/manual-checks.md`).

- **Files:** `src/store/queue.rs`, `src/sync/actions.rs`, `src/ui/actions.rs`.
- **Change:** each action shows at once and goes into the saved queue, held 5 seconds for undo (`z`). Then sent in order. Read and star change flags; archive removes the Inbox label; trash moves to the Trash folder. Items already gone from Gmail are dropped.
- **Could break:** acting twice after a lost reply (all actions must be safe to repeat); quitting during the undo window (sent on next start); an action that keeps failing (show it, do not block the others).
- **Check:** `cargo test actions`: offline then reconnect, undo, kill and restart, conflict cases, mail trashed elsewhere stays trashed. Manual: do each action and confirm on your phone.

### Step 14. Spam and labels

Status: **done** (real-Gmail checks are still to run, see `docs/manual-checks.md`).

- **Files:** `src/ui/labels.rs`, `src/sync/actions.rs`.
- **Change:** report spam (move to Spam, remove locally); label picker to add or remove existing labels. Same queue and undo.
- **Could break:** label names with spaces, quotes or non-English characters; a label deleted on the web while queued.
- **Check:** `cargo test -- spam labels`. Manual: confirm on Gmail web.

### Step 14b. Trash view

Status: **done** (real-Gmail checks are still to run, see `docs/manual-checks.md`).

- **Files:** `src/ui/trash.rs`, `src/imap/trash.rs`, `src/sync/actions.rs`, `src/store/queue.rs`, `tests/fake_imap/mod.rs`, `docs/gmail-notes.md`.
- **Change:** a Trash entry in the sidebar. Opening it fetches the list from Gmail's Trash folder (found by `\Trash`, not by name); without internet it says so. Nothing from Trash is saved locally or synced. You can list, read and restore. Restore goes through the queue with undo, and sync brings the mail back. Downloads count towards the daily budget. Fetches use `BODY.PEEK`.
  - Restored mail goes to the Inbox.
  - Restore acts on all trashed messages in the conversation.
  - The newest 50 conversations load, with "load more".
  - Attachments in Trash are not opened in this step.
  - If the connection drops after you press restore, it stays queued and sends later.
- **Could break:** reading marking mail read; a conversation partly in Trash; mail purged or restored elsewhere while the view is open; restore repeated after a lost reply; labels not surviving trash and restore; a slow or large Trash freezing the screen.
- **Check:** `cargo test trash`: offline message, nothing written to the mail tables, restore, undo, repeat, already gone. Manual: first check on the throwaway account how Trash and restore really behave, then make the fake match; confirm a restore on your phone.

### Step 15. Speed

- **Files:** `src/bench.rs`, `tests/fixtures/generate.rs`, `docs/speed.md`.
- **Change:** generator for a 20,000-email fake mailbox, timing output, tuning.
- **Could break:** 100 ms is tight: keyring lookup and encryption both cost time. If missed, we measure which and discuss; we do not quietly raise the target.
- **Check:** see below.

### Step 16. Three systems and release

Status: **built on branch `step-16`, not pushed.** Linux `cargo fmt --check`, `clippy -D warnings` and `cargo test` pass. Not yet done: CI green on all three systems (needs the push), a tagged draft release, and the real-machine checks in `docs/manual-checks.md` (M16-0 to M16-5). The Windows compile could not be checked locally (no MSVC tools or Perl for Windows on this Linux machine; the `windows-gnu` target fails inside the `socket2` 0.6.6 crate itself).

- **Files:** `src/platform.rs` (new), `src/attachments.rs`, `src/lock.rs`, `src/bench.rs`, `src/ui/mod.rs`, `src/main.rs`, `Cargo.toml`, `tests/attachments.rs`, `tests/ui_signals.rs`, `.github/workflows/ci.yml`, `.github/workflows/release.yml`, `README.md`, `docs/manual-checks.md`.
- **Change:** the code builds on macOS and Windows (one path per system in `src/platform.rs`); the command is `tmail` (package, keyring name and data folder keep `terminal-gmail`); CI builds and tests on Linux (stable and 1.89), macOS and Windows; pushing a tag `vX.Y.Z` builds four downloads and `SHA256SUMS.txt` and makes a **draft pre-release**; the README is a setup guide for non-technical users.
- **Decisions:** draft release, the owner pushes the tag, no signing (README has open-anyway steps), `ubuntu-22.04` glibc build, `.tar.gz` for Linux and Mac and `.zip` for Windows, version stays 0.1.0 as a pre-release.
- **Could break:** Windows OpenSSL build; macOS Intel cross-build; keyring differences; terminal mouse support; unsigned downloads warn on first open.
- **Check:** CI green on all three (needs a push); a tagged build gives the four downloads and checksums on a draft; fresh install following only the README on each system (`docs/manual-checks.md`).

### Step 17. Background program

Status: **built on branch `step-17`, not pushed.** Linux `cargo fmt --check`, `clippy -D warnings` and `cargo test` pass, and a release build has none of the new test hooks in it. Not yet done: CI green on all three systems (needs the push) and the real-machine checks in `docs/manual-checks.md` (M17-0 to M17-7). The Mac and Windows code could not be compiled locally.

- **Files:** `src/background.rs` (new, the whole feature, no screen code), `tests/background.rs` (new), `src/main.rs` (the `background start | stop | status` commands and the hidden `background run`), `src/lock.rs` (`Who::Background`, `probe`, the stop hint in the busy message), `src/platform.rs` (`spawn_detached`), `src/lib.rs`, `README.md`, `docs/manual-checks.md`, `docs/step-17-notes.md`. No new crate. No database change (still version 12). `vendor/async-imap`, `src/imap/*`, `src/store/*` and `src/sync/*` are untouched: the hidden copy reuses `initial_sync`, `Pacing` and `Budget` as they are.
- **Change:** `tmail background start` checks everything in front of you (the lock, the key or passphrase, a saved login), then starts a hidden copy of the same program that keeps doing the first download into the same encrypted `mail.db`, with the same daily budget, back-off and resume as the window. It ends by itself when the first download is complete. `status` says what it is doing; `stop` ends it after the current batch. One database and one budget ledger, so nothing is downloaded or counted twice.
- **Decisions:** keyring mode needs nothing from you (the copy reads the saved key itself). With no keyring, `start` asks for the passphrase once, checks it by opening the database, and hands it to the copy once through the copy's stdin pipe: never in a command line, environment variable, file or log, and kept only in the copy's memory. No keyring and no terminal: `start` refuses. The stop request and the status are two small private files next to `writer.lock`; the lock is the only truth about who runs. Only an authentication refusal, a full disk or a missing passphrase ends a run on its own; a dropped connection reconnects with a growing wait.
- **Could break:** two programs downloading at once (the lock and the single ledger prevent it); the database key without a terminal (keyring mode reads it itself, passphrase mode gets it over the pipe); a launcher's job object killing the copy on Windows; the Mac Keychain dialog (shown at `start`, in front of you); the Linux Secret Service going away at logout.
- **Check:** `tests/background.rs` runs the real `tmail` as the hidden copy against the Gmail-like fake (start twice, window holds the lock, stop and resume, stale files, a killed copy, the daily limit, a refused login, a dropped connection, a full disk, passphrase and keyring modes, `/proc` and files free of secrets, a new session that ignores SIGHUP, private file modes). CI on all three systems (needs a push). The real-machine checks M17-0 to M17-7.

### Step 18. Onboarding

Status: **built on branch `step-18`, not pushed.** Linux `cargo fmt --check`, `clippy -D warnings` and `cargo test` pass. Not yet done: CI green on all three systems (needs the push) and the real-machine checks in `docs/manual-checks.md` (M18-0 to M18-15). The Mac and Windows code could not be compiled locally.

- **Files:** `src/ui/onboarding.rs`, `src/ui/loading.rs`, `src/ui/settings.rs`, `src/ui/attention.rs`, `src/passlock.rs`, `src/store/rekey.rs` (all new), `src/secrets.rs` (`Passphrase`, `key.mode`), `src/main.rs`, `src/ui/mod.rs`, `src/ui/app.rs`, `src/ui/list.rs`, `src/background.rs` (honours `key.mode`), `src/platform.rs` (`free_space`), `src/store/mod.rs`, `README.md`, `docs/manual-checks.md`, `docs/step-18-notes.md`. No new crate. No database change (still the same `user_version`).
- **Change:** a guided first-run screen, an optional passphrase lock that really encrypts the database under the passphrase, a loading page and a welcome page, a Settings page, and a banner for a background download that needs attention.
- **Decisions:** see `docs/step-18-notes.md`. The lock lives in `key.mode` (no schema change). Existing installs are untouched.
- **Could break:** a lock change losing the database (copy, check, swap, keep the old file, crash recovery); the passphrase leaking (memory only, never a file, argument, environment variable or log); the Windows renames.
- **Check:** unit tests for the setup, loading, settings and attention state machines and for the lock change with a crash at every step (`cargo test`); CI on all three systems (needs a push); the real-machine checks M18-0 to M18-15.

### Step 19. Send and reply

Status: **built on branch `step-19`, not pushed.** Linux `cargo fmt --check`, `clippy -D warnings` and `cargo test` pass. Not yet done: CI green on all three systems (needs the push) and the real-machine checks M19-0 to M19-12 in `docs/manual-checks.md`. The Mac and Windows code could not be compiled locally.

- **Files:** `src/store/outbox.rs`, `src/compose.rs`, `src/smtp.rs`, `src/sync/outbox.rs`, `src/ui/compose.rs`, `src/ui/edit.rs`, `src/ui/filepick.rs`, `src/ui/outbox.rs` (new); `src/store/schema.rs` (migration 13), `src/background.rs`, `src/ui/app.rs`, `src/ui/list.rs`, `src/ui/mod.rs`, `src/main.rs` (changed); `tests/fake_smtp`, `tests/smtp.rs`, `tests/outbox.rs`, `tests/compose.rs` (new). One new crate, `lettre` (message building only; rustls with `ring`, no OpenSSL, no `aws-lc-rs`). `docs/step-19-notes.md`.
- **Change:** write, reply, reply all and forward (with files); drafts in the encrypted database, saved on every key; a 10 second undo; sending through `smtp.gmail.com:465` with the app password; the hidden copy of step 17 also sends and ends only when nothing is left to send. Database version 13 (tables `outbox` and `outbox_files`, nothing existing changed).
- **Decisions:** plain text messages only; drafts stay local (never in Gmail's Drafts, so sync still reads only All Mail); the SMTP conversation is written out in `src/smtp.rs` so a failure can be classified by the phase it happened in (no retry once the body started; no answer then means "unsure", and Gmail is asked by `Message-ID` before anything is resent; a "not found" becomes "possibly sent" and waits for you); mail queued for over an hour is held for your answer; Bcc addresses live only in the database column and the SMTP envelope.
- **Could break:** a duplicate send (only after your own "send again"); the Bcc header leaking (tested at the bytes); the database upgrade (back up first, M19-0); the sender and the hidden copy both thinking the outbox is empty (the copy recounts after letting go of the lock); Gmail's search by `Message-ID` behaving differently from the fake (M19-4a); Windows and Mac file browser details.
- **Check:** `tests/smtp.rs` (each phase of the conversation), `tests/outbox.rs` (undo, retry, unsure, held, possibly sent, two senders, logs, 50 crash points), `tests/compose.rs` (the screen), unit tests in the new modules and `src/background.rs`; CI on three systems; the real-machine checks.

## Measuring speed

Always release builds. `cargo run --release -- bench --generate 20000` creates an encrypted fake mailbox in a temporary folder, using the real keyring.

| Measure | Command | Target |
|---|---|---|
| Start to inbox on screen | `bench startup` (10 runs, median and worst) | under 100 ms |
| Open inbox, switch tab, scroll (20,000 emails) | `bench inbox` | under 100 ms to open; I propose under 50 ms to switch or scroll |
| First sync, our own work | `bench sync` against the fake server | record emails/second and peak memory |
| First sync, real | test account: time to first screen and to finished, MB downloaded | I propose under 10 s to first mail |

In passphrase mode the clock starts after you press Enter. "Cold" start right after a reboot is recorded separately.

## Open questions

1. Do Gmail label changes move MODSEQ, and does removing the Inbox label archive as expected? (step 4)
2. Does Gmail count compressed or uncompressed bytes? Until known, we count uncompressed.
3. Does the browser link open the right account when you are signed into several? (step 11)
4. Is a name containing "Gmail" acceptable for a public project, given it is Google's trademark? Decide before release.
5. Creating, renaming or deleting labels, a Drafts view, and an Important view are not included. Want any later?
