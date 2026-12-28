# Manual checks on real Gmail

Run these in one batch after the whole app is built. Use the throwaway account. Risky checks are first: they are guesses about how Gmail behaves, change mail, or upgrade the database. Write results into `gmail-notes.md` (counts and wording only).

## Desktop notifications (real Gmail, real machines)

**None of these has been run.** The automated tests use a fake Gmail and write popups to a file. Write down counts and system wording only, never mail text, a password or a passphrase. Risky ones first; each says which part of the build it checks. Add the sender you use for testing to your Focus addresses first.

### MN-1 (risky: a hidden copy logs in to your real Gmail and stays) Popup on a real mailbox

- [ ] Not run. Open tgm, then quit with `q`. It says it keeps checking. `tgm background status` says it is watching.
- [ ] Not run. From another account, send one mail that lands in Focus. One popup with the sender and subject comes within a minute. A mail that does not land in Focus gives none. *Affects: watch mode, picking new mail.*
- [ ] Not run. Open tgm: the hidden copy is gone (`tgm background status`), the window syncs as usual, and no popup comes while it is open. *Affects: hand-over on open.*
- [ ] Not run. Quit, then `tgm background stop`. No popup for the next mail.

### MN-2 (risky: the passphrase stays in a hidden program for days) Passphrase lock

- [ ] Not run. With the lock on, quit. It starts watching without asking again. `ps -ef` shows no passphrase. *Affects: hand-over on close.*
- [ ] Not run. Linux: `cat /proc/<pid>/environ` of the hidden copy is refused. *Affects: no core dumps.*

### MN-3 (risky: Gmail's daily limit and a real connection for a whole day) Sleep and wifi

- [ ] Not run. Leave it watching. Close the laptop for an hour, get several Focus mails meanwhile, open it: one "N new emails" popup. Repeat with wifi off and on. On Windows note how late it is. *Affects: reconnecting.*
- [ ] Not run. After a day, the log shows no errors in a loop and the download limit is not reached.

### MN-4 (risky: changes the app password) Login refused

- [ ] Not run. While it watches, revoke the app password. One "tgm stopped checking" popup, then `tgm background status` says why. *Affects: the stopped popup.*

### MN-5 Closing the window in every way (each system)

- [ ] Not run. `q`; `b` on the loading page; closing the terminal window. Each leaves a watching copy, and nothing crashes. *Affects: the window's own open and close code, which no automated test runs.*
- [ ] Not run. At the passphrase prompt, cancel: an earlier watcher keeps running.

### MN-6 The popups themselves (each system)

- [ ] Not run. Linux (GNOME, KDE): a subject with `<b>`, `&`, quotes and `$(x)` shows as typed.
- [ ] Not run. Mac: the popup shows (note any permission question from "Script Editor"). A sender starting with `-` shows.
- [ ] Not run. Windows: the toast shows with non-English text intact, and no console window flashes.
- [ ] Not run. Linux without a notification service: no popup, one log line, it keeps running.
- [ ] Not run. Linux: log out and in. Note whether the copy still runs.

## Focus view (real Gmail, real machines)

The focus view upgrades the real database to version 14. **None of these checks has been run.** Use the throwaway account and other addresses of yours that it has never replied to or starred (B, C, D, E and F here). Use each in one check only, or clear the app's data between checks. Write down counts only, never mail text, other people's addresses, a password or a passphrase. Risky ones first; each says which part of the build it checks.

### MF-0 (risky: upgrades your real database to version 14) Back up first

- [ ] Not run. Close every tgm window, run `tgm background stop`, then copy the whole data folder somewhere safe. Do this once, before anything else.
- [ ] Not run. Start the new build. Old mail, labels, drafts, waiting changes and Trash are all still there. If a background copy of the old build was running, the new build says it stopped it.
- [ ] Not run. Start the **old** build on a copy of the upgraded folder: it refuses, names the database version and changes nothing. *Affects: migration 14.*

### MF-1 (risky: archives real mail) Archiving unopened hides a sender

- [ ] **Not run.** From B, send one mail. Open it in tgm.
- [ ] **Not run.** From B, send three more. Do not open them, here or on any other device. Archive each with `e`.
- [ ] **Not run.** From B, send one more. It is in the Inbox and not in Focus. *Affects: recording what you do, and sender habits.*

### MF-2 (risky: reports real mail as spam, which also teaches Gmail) Adding an address brings a sender back after spam

- [ ] **Not run.** From C and from D, send one mail each. Open both. Then make one conversation where both C and D wrote. Both senders' mail is in Focus. Report that conversation with `!` and wait 10 seconds.
- [ ] **Not run.** Send a new mail from C and one from D. If Gmail puts them in Spam, mark them "Not spam" on the Gmail website. Both are in the Inbox and neither is in Focus, because a report hides everyone who wrote there.
- [ ] **Not run.** Press `S`, `f`, `a` and add C's address. C's new mail is back in Focus and says "You added this address". D's is still hidden. *Affects: spam reports and gold addresses.*

### MF-3 Undo takes a count back

- [ ] Not run. From E, send a mail and open it. Report it with `!` and press `z` at once. The next mail from E is still in Focus.

### MF-4 Passing over (takes three days)

- [ ] Not run. From F, send one mail and open it. Send three more and leave them unread. On three different days, have their rows on screen for a few seconds while using tgm. The next mail from F is not in Focus.
- [ ] Not run. Leave tgm open and untouched overnight: that day does not count. *Affects: noticing passed-over mail.*

### MF-5 Read on another device

- [ ] Not run. From an address used in no other check, send three mails. Read them on your phone, let tgm sync, then archive them. The next mail from it is still in Focus.

### MF-6 Rules, speed and privacy

- [ ] Not run. Add an address and a word set, restart tgm: they are still there, and the view follows them.
- [ ] Not run. With a large mailbox, note how long the percentage takes to finish after a start, and that scrolling stays smooth meanwhile.
- [ ] Not run. `terminal-gmail.log` holds no rule, address or mail text.

## One window at a time (each system, no Gmail needed)

### MW-1 A second `tgm` is refused

Open two terminals. Run `tgm` in the first and leave it open. Run `tgm` in the second: it should print "tgm is already running in another window." and return to the prompt, with exit code 1 (`echo $?`; on Windows `echo %ERRORLEVEL%`). `tgm background status` and `tgm --version` should still work in the second one. Quit the first window, then run `tgm` in the second: it should start normally.

## Step 20: search (real Gmail, real machines)

Step 20 adds offline search and a saved index file, `search.idx`, next to `mail.db`. The database stays at version 13. None of these steps is run automatically and nothing in the tests touches real Gmail. Use the throwaway account. Write down counts and times only, never mail text, addresses of other people, a password or a passphrase. Risky ones first; each says which part of the build it checks.

### M20-2 (risky: changes the passphrase on your real database) Passphrase change deletes the index file

- [ ] Search for one word and write down only the number of results. Close tgm, so `search.idx` is saved.
- [ ] Change the passphrase in Settings. `search.idx` is deleted (check the folder: the file is gone or new, never the old one).
- [ ] Start again with the new passphrase. The bar shows `indexing` while the index is built again. The same search gives the same number of results. *Affects: dropping the index when the passphrase changes.*

### M20-0 (risky: first real start of the search build on your real database) First start, then a stale file

- [ ] Start the build with no `search.idx` in the folder. The first build runs in the background and writes `search.idx` when it ends. Write down the file size only.
- [ ] Quit and start again: the index loads from the file, with no `indexing` label for the whole mailbox.
- [ ] Close tgm, receive or download a few more mails with the old copy of the file kept aside, then put the old file back. Start tgm: it catches up (the new mails are found) and nothing is lost. A broken or wrong file is thrown away and rebuilt without an error message. *Affects: build, reconcile, save and load.*

### M20-1 The `indexing` label

- [ ] During the first build the bar shows `indexing N%` and the number goes up. The list and other keys stay usable while it runs.
- [ ] When the build ends, results appear for what you typed. A stalled build shows "paused" and carries on from where it stopped.

### M20-3 The `partial` note

- [ ] While the first download is still running, search for a word that is in a mail you know is only partly stored. It is found and the bar shows `partial`. After the download ends, the note goes away.

### M20-4 New mail

- [ ] With a search open, send a mail to the throwaway account that contains an unusual word. Within one refresh a search for that word finds it, and its conversation is in the right place in the order (newest first, like the inbox).
- [ ] Mail you trash or that Gmail removes is no longer found.

### M20-5 Operators

- [ ] `from:`, `to:`, `cc:`, `subject:`, `label:`, `in:`, `is:unread`, `has:`, `after:`, `before:`, `older_than:` and `newer_than:` each give the results you expect on a mailbox you know. Quotes (a phrase), `OR`, `-word` and `( )` work.
- [ ] `size:`, `larger:`, `smaller:`, `in:trash`, `in:spam`, `has:drive`, Important, Muted and Snoozed say "not available offline".

### M20-6 No matches and a bad search

- [ ] A word that is nowhere shows "No matches".
- [ ] A search the program cannot read shows "Can't read that search." This is a different message from "No matches".

### M20-7 Privacy

- [ ] After a session with many searches, look through `terminal-gmail.log`: no query text and no mail text, only counts, sizes and internal numbers.
- [ ] On Linux and Mac, `search.idx` has mode 0600 (`ls -l`), the same as the other private files. The file is not readable as text (it is encrypted).

### M20-C The search index counts in the log (step 20, packed word records)

- [ ] After the index is built or loaded, `terminal-gmail.log` in the data folder has a line `search index: mails N, distinct words N, word record bytes N`. It holds three numbers only. Write them down. After the very first run, quit, start again and read the newest line: the numbers of words are only settled after one restart. *Affects: how much memory the word records take.*

## Rename: `tmail` to `tgm` (real machine, no Gmail needed except for the lock check)

### MR-1 (risky: two versions on one data folder) Old command removed, old background copy still reachable

- [ ] Run `cargo install --path . --locked --force`, then remove the old file `~/.cargo/bin/tmail` (the old version must not open the same data folder: the database has migrations). `which tmail` should find nothing and `tgm --version` should print `tgm 0.1.0`.
- [ ] If a hidden background copy started by the old `tmail` is still running, `tgm background status` should read its lock and status files, and `tgm background stop` should end it. Check this before any other step here.

## Step 19: send and reply (real Gmail, real machines)

Step 19 sends real mail and upgrades the real database to version 13. None of these steps is run automatically and nothing in the tests touches real Gmail. Use the throwaway account and a second address of yours. Write down counts and times only, never mail text, addresses of other people, a password or a passphrase. Risky ones first; each says which part of the build it checks.

### M19-0 (risky: opens your real database and upgrades it to version 13) Back up first

- [ ] Before the first start of the step 19 build, **back up your data folder**: close every tgm window, run `tgm background stop`, then copy the whole folder (it holds `mail.db`, the lock and status files) somewhere safe. Do this once, before anything else here.
- [ ] Start the new build. If a background copy of the old build was running, the new build stops it and says "Stopped the background copy so the database can be upgraded". Check old mail, labels, the queue of changes and the Trash list are all still there.
- [ ] Start the **old** build once against the upgraded database: it must refuse with a message that says the database is version 13 and changes nothing (copy the folder before and after: same size, same modified time of `mail.db`).
- [ ] `tgm background status` still works on the upgraded folder. *Affects: migration 13.*

### M19-4a (risky: a real Gmail search, read only; run before any real send) Does the Message-ID search work?

- [ ] On a mail that is already in the mailbox, take its `Message-ID` from the saved copy and run the search the sender uses: `UID SEARCH X-GM-RAW "rfc822msgid:<that id without the angle brackets>"` on All Mail (found by `\All`). Write down **only the count** (it should be 1) and the shape of the reply (one `* SEARCH` line, then OK). Also try it with the angle brackets, and write down which forms work.
- [ ] Second half, right after the first real send in M19-1: Gmail kept the exact `Message-ID` that tgm made (count 1 for that id).
- [ ] If either fails, change the unsure check before trusting it. Until then a wrong answer cannot cause a duplicate: "not found" only leads to "Possibly sent", never to a resend. This also checks the shape that `tests/fake_imap` returns for that search. *Affects: the whole unsure check in `src/sync/outbox.rs`.*

### M19-1 (risky: sends real mail) First send

- [ ] Write a new message with `C` to your own second address, with a Urdu subject and body. It says "Sending in 10 s. Press u to undo." and arrives once. One copy in Sent, no extra copy in All Mail made by tgm. `From` is the account.
- [ ] Compare the real SMTP replies with what `tests/fake_smtp` says (the shapes: the greeting, `235` after login, `250` after the end marker). Write the shapes into `gmail-notes.md`, never text with addresses.
- [ ] Wrong app password (throwaway account): the message goes to "Needs your attention: Gmail refused the login" and is not retried.

### M19-2 (risky: sends real mail) Reply, reply all, forward

- [ ] `R` on a message from another address: the reply lands in the same conversation in Gmail on the web, `In-Reply-To` and `References` are right, the quoted text is there. `A`: you are not in Cc.
- [ ] A message that has a different `Reply-To`: the compose screen shows the line "(To is the sender's Reply-To address, not their From address)" and send asks once more.
- [ ] `F` on a mail whose attachment was never opened: the file is fetched once (look at Gmail's download count before and after), then sent, and the receiver gets the file. *Affects: reply and forward text, pending attachments.*

### M19-3 (risky: the duplicate-send window) Kill during sending

- [ ] Press send, then at once pull the power or kill the process during sending, 5 times. After the restart each message either arrives once and is marked sent, or shows "Possibly sent" and nothing is resent until you choose. Write down how often each happened and whether a duplicate came from your own "send again". Include a kill during the body (use a large attachment) and a kill just after it. *Affects: the phase rule, the unsure check.*

### M19-4 (risky) Bcc

- [ ] Send to yourself with a second address in Bcc. The Bcc address receives it. On the To address the received headers show no Bcc line and no Bcc address anywhere. Counts and header presence only.
- [ ] A message with only Bcc arrives with `To: undisclosed-recipients:;`.

### M19-5 (risky) A message that waited more than an hour

- [ ] Wi-Fi off, send, leave it for over an hour (or run a build with a shorter test constant), Wi-Fi on, open tgm: the message is "Held, it waited over an hour" and nothing went out. `s` sends it, `x` deletes it, `e` makes it a draft.

### M19-6 Quit with mail waiting (the hidden copy sends)

- [ ] Wi-Fi off, write a reply, send, quit tgm. The quit line says a background copy will send it. `tgm background status` shows "N unsent". Wi-Fi on **within the hour**: the mail goes out without opening tgm, and the hidden copy then ends (the process is gone).
- [ ] A held or "possibly sent" message does not keep the copy alive: `status` says "N waiting for your OK" and the copy ends.
- [ ] `tgm background stop` while a message waits: the message stays queued and goes out the next time tgm runs (if it is still under an hour old).
- [ ] The same with the window left open while Wi-Fi comes back: the window sends it.

### M19-7 Draft safety

- [ ] Type half a reply, then press Ctrl-C; type another and close the terminal window; type another and `kill` the process. On each restart the draft is in the Outbox screen (`O`) with its text.

### M19-8 Undo

- [ ] `u` within 10 seconds takes the message back as a draft; after 10 seconds it says "Already sending, too late to undo".

### M19-9 Attach and the folder browser (each system)

- [ ] Linux, Mac and Windows: Ctrl-O opens the folder browser in your home folder; arrows, Enter, Backspace work; `.` shows hidden files; on Windows the drive letters are listed above the top folder.
- [ ] A file over 18 MB in total is refused with a plain message before it is read. A file whose name has odd characters is shown safely and arrives with a safe name.

### M19-10 (risky: Gmail's sending limit, not tested for real)

- [ ] Nothing to run. If Gmail ever answers with its sending limit, the message waits and the word "limit" shows; note it in `gmail-notes.md` if it happens.

### M19-11 Passphrase mode

- [ ] With the step 18 passphrase lock: send, quit, and see "Will send next time you open tgm". Reopen with the passphrase and it goes out.
- [ ] With the lock off and mail waiting in the outbox, turn the passphrase lock on (Settings, `l`). The window restarts, the outbox is still there, and the mail goes out. Nothing sends from a hidden copy while the lock changes.

### M19-12 Small windows

- [ ] A narrow window (under 60 columns) and a resize while writing: nothing is lost and nothing panics.

## Step 18: onboarding, passphrase lock, settings (real machines)

Use the throwaway account and a copy of its data folder. Never write mail text, an address, a password, a passphrase or a key anywhere: counts and wording only. Risky ones first. A "clean user" means an empty data folder (set `TERMINAL_GMAIL_DATA_DIR` to a new folder, and for the keyring a new user or `tgm`'s test keyring variable on a debug build).

### M18-0 (risky: re-encrypts a database) Set, change and remove the passphrase lock

Affects: the lock (`src/store/rekey.rs`, `src/passlock.rs`). Back up the throwaway data folder first (copy it while no tgm runs).

- [ ] In Settings (`S`) press `l`, type a passphrase twice. The window closes and reopens. Expected: "The passphrase lock is on."; `key.mode` now says `passphrase`; `mail.db.old` is gone after the reopen (the next open succeeded); the app password is no longer in the keyring (check with the system's keyring viewer: the account slot is empty).
- [ ] Quit and start `tgm`: it asks for the passphrase; the inbox is the same.
- [ ] Press `c`, type the old and then a new passphrase twice: same checks, the old passphrase no longer opens it.
- [ ] Press `x`, type the passphrase: "The passphrase lock is off.", `key.mode` says `keyring`, the app password is back in the keyring, the inbox is the same.
- [ ] With a background download running (`tgm background start` first, then `S` is read-only for it): the change is refused with the stop hint and nothing changed.
- [ ] Fill a small test partition so that free space is under the size of `mail.db`: it says how much is needed and changes nothing. Write down the message.

### M18-1 (risky: sends real login attempts) Wrong app password three times, then the right one

Affects: setup step 6.

- [ ] Type a wrong app password three times. Expected: a plain message each time, the address stays filled in, no lockout. Stop after three: Google throttles repeated logins. Then the right one works.

### M18-2 Fresh first run without a lock

- [ ] Clean user, follow only the wizard: address, guide, app password, "Not now", loading, welcome, inbox. Note every place where the words of the guide do not match Google's current page ("App passwords" wording, the 2-Step Verification step).
- [ ] The log (`terminal-gmail.log`) has step names and counts only: no address, no password.

### M18-3 Fresh first run with a lock

- [ ] Choose the lock, quit, reopen: it asks for the passphrase. Three wrong ones end the program cleanly with "Nothing was changed". The right one opens.
- [ ] After three wrong ones, type `delete` at "start again": only the local copy goes (check the folder: the log stays), Gmail is untouched, the next start is the setup again.

### M18-4 Account where "App passwords" is missing

- [ ] With 2-Step Verification off, press `h` on the guide page: its words match what Google shows.

### M18-5 IMAP turned off in the account

- [ ] The message after the login check is understandable and offers a retry or back.

### M18-6 Loading screen with a big mailbox

- [ ] Time from the password to "Ready" (about 200 conversations readable, or 1,000 messages saved). Compare the top of the inbox with the web: it may differ, because the download order is by arrival. Press `b`: the window closes and `tgm background status` agrees. Write counts and times only into `docs/speed.md`.
- [ ] The daily-limit wait message shows on the loading page (use the test limit variables), not a bar that stands still.

### M18-7 Mac

- [ ] First run with and without the lock, in Terminal.app and iTerm2: does the Keychain ask? With the lock it should not ask for the database key.

### M18-8 Windows

- [ ] First run in Windows Terminal and in the old console: hidden typing works, the window fits. Set, change and remove the lock: the renames succeed (no "file in use"; if one is seen, write the message).

### M18-9 A shown secret is not left behind

- [ ] Show the app password and the passphrase in Settings, quit. On Linux, Mac and Windows: nothing in the terminal's scrollback; nothing in `terminal-gmail.log` (open and read it).

### M18-10 Needs attention (login refused)

- [ ] Revoke the app password on the Google page while a background download runs. Open `tgm`: the banner says Gmail refused the saved login. `A`, then `p`: type a new one, it is tested, the download resumes without re-downloading stored mail (the budget ledger does not grow for stored mail).

### M18-11 Disk full banner

- [ ] Linux, with a tiny test partition: the banner says the disk is full; `A` then `r` restarts after space was freed. On Mac and Windows, read the code path (`src/ui/attention.rs`).

### M18-12 Existing user upgrade

- [ ] Open an install made by step 17 with the step 18 build: no setup, no welcome page, same inbox. (If its first download was not finished, the loading page shows until the newest mail is readable.)

### M18-13 No keyring (bare VM)

- [ ] The setup goes straight to a required passphrase, with no yes/no question and no second question after.

### M18-14 Close the window during loading

- [ ] Press Ctrl-C on the loading page, start again: it resumes, nothing is downloaded twice (compare the MB figure), and nothing was saved if the login had not worked.

### M18-15 Welcome page waits

- [ ] Leave the welcome page for two minutes: it is still there until Enter.

## Step 17: background download (real machines)

The hidden copy opens your real encrypted database and downloads in the background. None of these steps is run automatically. Use the throwaway account and counts only in notes; never write mail text, a password, a passphrase or a key anywhere. Risky ones first. The commands are `tgm background start | status | stop` (the hidden `tgm background run` is not typed by hand).

### M17-0 (risky: opens your real database in the background) Start, status, window refusal, stop, resume

Step 17 code first runs against the real database here. Back up the data folder first (copy it while no tgm runs). Keyring mode, a small mailbox that is not downloaded yet.

- [ ] `tgm background start` prints "Background download started (process N)". Close the terminal.
- [ ] From a new terminal, `tgm background status` shows `Downloading: X of Y emails`. The number grows when you ask again.
- [ ] Open `tgm`. It shows the saved mail, says the background download is using the mailbox, says your changes are saved and go out after it ends, and names `tgm background stop`. It does not sync.
- [ ] `tgm background stop` ends it within about 30 seconds ("Stopped. X of Y emails saved").
- [ ] `tgm background start` again, then compare the megabytes counted in Gmail's download limit before and after: stored mail was not downloaded twice (write down the MB figure and the number of emails).
- [ ] When it finishes, `tgm background status` says "Finished", the process is gone (`ps`), and `tgm` opens normally and carries on.

### M17-1 (risky: Gmail's download limit) Past the daily limit, and a closed laptop

Use the test limit variables from step 7a (a few MB, a short window) so it does not take days.

- [ ] Leave it running past the limit: `status` says "Waiting: today's download limit is reached. Continues at ..." and it carries on by itself at that time (no second `start`).
- [ ] Close the laptop lid in the middle of a download and open it again: `status` shows it reconnecting ("no connection to Gmail" while it waits), then downloading again. Count the logins in the log (`login ok` lines): one per reconnect, not a tight loop.

### M17-2 (risky: the passphrase sits in a hidden program's memory) Linux without a Secret Service

On a machine or session with no Secret Service (a bare VM, or a desktop where the keyring is stopped).

- [ ] `tgm background start`: it asks for the passphrase once (hidden). A wrong one is refused in front of you ("did not open your saved mail") and nothing is started.
- [ ] Type the right one. Close the terminal. From another terminal `tgm background status` shows it still runs.
- [ ] `ps eww -p <pid>` and `tr '\0' ' ' < /proc/<pid>/cmdline; tr '\0' ' ' < /proc/<pid>/environ` show no passphrase and no app password.
- [ ] Search the data folder and the log for the passphrase: `grep -r "<a word of it>" <data folder>` finds nothing outside the encrypted `mail.db`.
- [ ] Open `tgm` while it runs (needs the passphrase, as always): the polite message. `tgm background stop`, then open `tgm`: the saved mail is there.

### M17-3 Mac

- [ ] `tgm background start` in Terminal: any Keychain dialog appears in front of you, right at `start`, not later with nobody looking. Allow it.
- [ ] Closing Terminal does not end the copy (`ps -ax | grep "tgm background run"`, or `status`).

### M17-4 Windows

- [ ] No console window appears when it starts, and none flashes later. Task Manager shows exactly one `tgm.exe` for it (and one more only while a window is open).
- [ ] Closing the console it was started from does not end it.
- [ ] Also start it from Windows Terminal, and over ssh, then close that window or session: if the copy dies, the launcher put it in a job object (expected on some launchers; write down which ones).
- [ ] `tgm background stop` works (the copy ends and `status` says Stopped). `status` and `stop` still work while the copy is writing its status file.
- [ ] Credential Manager is read without a prompt.
- [ ] After `stop`, the data folder can be deleted/moved (no file stays open).

### M17-5 Linux: logging out

- [ ] Start it, log out of the desktop session and back in: the copy is gone (not promised to survive); `tgm background status` says "stopped unexpectedly"; `start` carries on. (In keyring mode the copy may also report that the keyring could not be opened: write down which.)

### M17-6 Status text and the window message, on each system

- [ ] `tgm background status` when never started, running, waiting, stopped, finished: the sentences make sense and carry no mail text.
- [ ] The window's message while the copy runs reads well (what is happening, what happens to your changes, what to type).

### M17-7 (risky: disk) Nearly full disk

- [ ] On a throwaway disk or partition that is almost full, `start`: the copy ends with state `error`, `status` says "The disk is full", and the mail already saved opens normally (nothing half-written).
- [ ] Free some space, `start` again: it carries on without downloading stored mail again.

## Step 16: three systems and release (real machines)

The command is now `tgm` (the program file used to be `terminal-gmail`). The package, keyring name and data folder keep the old name. **After step 16, every command below that says `terminal-gmail` as a program means `tgm`**; the old build in the step 14b section is still called `terminal-gmail`. Counts and wording only in notes; never write mail text, a password or a key anywhere.

### M16-0 (risky: opens your real database under the new name) The rename lost nothing

Do this on your Linux machine before anything else in step 16, with the build from this step, after the step 14b backup (M0) exists.

- [ ] Build with `cargo build --release` and check the file `release/tgm` exists (and `release/terminal-gmail` does not).
- [ ] Run `tgm --version`: it prints `tgm 0.1.0`. `tgm --help` shows `tgm` in every example.
- [ ] Run `tgm`: it opens the app straight away, with no new login and no passphrase prompt that you did not have before. Same keyring entry (`terminal-gmail`), same data folder, same mail.
- [ ] Time to the first screen is still within the step 15 target (`tgm bench startup`, release build).

### M16-1 Fresh install from the download, following only the README

On each system, on a clean user (or a virtual machine), use only the README, from the draft release's files. Use the throwaway Gmail account.

- [ ] Linux: download, check with `sha256sum`, unpack, copy to `~/.local/bin`, run `tgm`. Note the Linux version used (the file is built on Ubuntu 22.04).
- [ ] Mac, Apple chip: same, including the "Open Anyway" steps. Did the program start at all (an Apple chip needs at least an ad-hoc signature)? Did every README step match what you saw?
- [ ] Mac, Intel chip (or a Mac that can run it): same. CI only built this one, it did not run it.
- [ ] Windows: same, including the SmartScreen "Run anyway" steps and the `Unblock-File` command.
- [ ] Every README step matched what you saw on screen. Write each place where it did not into `docs/gmail-notes.md` (wording only) and fix the README.
- [ ] `SHA256SUMS.txt` on the release page matches each downloaded file, and each download starts.

### M16-2 Terminal mouse on each system

- [ ] Linux terminal: click a mail, a tab and a sidebar label; scroll the list with the wheel.
- [ ] Mac Terminal and iTerm2: the same.
- [ ] Windows Terminal: the same. Also the old console window (`cmd.exe` outside Windows Terminal): note what works. The keyboard must work in all.
- [ ] Windows, both Windows Terminal and the old console window: quit with `q`, then end tgm with Ctrl-C on a second run. Each time the cursor is back, the normal screen is back (no leftover tgm screen), and clicking in the window does not type junk. CI cannot check this: it has no real console, so the escape-code asserts in `ui::terminal` tests are skipped on Windows.

### M16-3 Keyring

- [ ] Mac: after installing a second build over the first, does the Keychain ask for permission? (Expected: it may, because the program is not signed.) Is the README's note true?
- [ ] Windows: the key shows in Credential Manager as `terminal-gmail`; no prompt.
- [ ] Linux without a Secret Service (for example a bare VM): `tgm` says so and asks for a passphrase; the passphrase works on the next start.

### M16-4 Windows attachments

- [ ] Open an attachment (a small PDF in the throwaway account). The viewer opens it, and the copy is under `%LOCALAPPDATA%\terminal-gmail\data\open-tmp\`.
- [ ] Quit tgm with the viewer still open on the copy. tgm must not crash. Close the viewer, start tgm again: the copy is gone.
- [ ] Quit tgm normally: the folder of copies is gone.
- [ ] Press Ctrl-C and close the console window while tgm runs: the copies are gone at the next start at the latest, and a second tgm starts normally (no stuck lock).

### M16-5 Mac attachments and files

- [ ] Open an attachment: the copy is under `~/Library/Application Support/terminal-gmail/open-tmp/` and is removed on quit.
- [ ] The folder of copies and the data folder are only readable by you (`ls -ld` shows `drwx------` for the copies folder).
- [ ] Close the Terminal window while tgm runs: the lock is freed (start `tgm` again).
- [ ] macOS: end a running `tgm watch` from outside with `kill -STOP <pid>`, then start `tgm` again. Only the plain "busy" message shows (the "suspended" hint with the `kill -CONT` line is Linux only: macOS cannot read another process's state). Then `kill -CONT <pid>` and `kill <pid>`. Also checks the hang-up watch: close the Terminal window with the red button and confirm no `tgm` process is left spinning (`ps`, `top`).

## Before the first real run of the step 14b build

Throwaway account only. This build upgrades the database to version 12, and older builds then refuse it. M0 comes first and is the riskiest: do it before the new build opens the real database in any way.

### M0 (step 14b, risky) Back up before the upgrade to version 12

**Any** command of the new build that opens the database upgrades it (the app, `watch`, `import`, `diagnose`, `bench` on your data), so do all of this first. If your database is still older than version 11, do the step 14 backup and check before this.

1. Make an old build to go back to (the new build overwrites the usual one). It was made once when step 14b was built, at `/media/geekrar/D/terminal-gmail-target-old/release/terminal-gmail`; if that file is there, skip to step 2. Otherwise:
   ```sh
   cd /media/geekrar/D/terminal-gmail
   git worktree add /media/geekrar/D/terminal-gmail-old 5a06a58   # skip if the folder exists
   cd /media/geekrar/D/terminal-gmail-old
   CARGO_TARGET_DIR=/media/geekrar/D/terminal-gmail-target-old cargo build --release
   ```
   then, in both cases: `old=/media/geekrar/D/terminal-gmail-target-old/release/terminal-gmail`
2. Run `"$old"` online for at least 3 minutes, until no mail shows `!` and there is no error box. A refused change only gets its `!` after about 2 minutes. Then close every window.
3. Back up:
   ```sh
   pgrep -a terminal-gmail          # must print nothing
   d="$HOME/.local/share/terminal-gmail"   # or your TERMINAL_GMAIL_DATA_DIR
   b="$d/backup-before-12"
   mkdir -m 700 "$b" && cp -a "$d"/mail.db* "$b"/ &&
     for f in "$d"/mail.db*; do cmp "$f" "$b/${f##*/}" && echo "OK ${f##*/}"; done
   ```
   One `OK` per file. If `mkdir` says the folder exists, stop and pick a new name.
4. Only now run the new build.

- [ ] (step 14b, M0) Backup made and checked.
- [ ] (step 14b, M0) The new build opens the upgraded database with no database error, and the inbox and labels are as before.

To go back (only if needed): close every window, then
```sh
rm -f "$d"/mail.db*
cp -a "$b"/mail.db* "$d"/
"$old"
```
Before you do: any change that was waiting at backup time is waiting again and **will be sent again**, even if you have since changed that mail. The day's download count also goes back, so go easy on downloads that day.

### Trash and restore (step 14b, risky: these move mail on Gmail)

Do each in the app, wait 10 seconds, then look at the web and the phone.

- [ ] (step 14b, M1) The fake server's Trash answers (`EXAMINE`, `UID FETCH`, `UID SEARCH X-GM-MSGID`, `UID MOVE` to `INBOX`, the `EXPUNGE` line after it, and a refusal) have the same shapes as Gmail's. Shapes only, never content. Write the results in `gmail-notes.md` (the list "Step 14b, not yet confirmed"). Until this passes, the fake is not trusted for step 14b.
- [ ] (step 14b, M2) Trash is found by its marker, also with Gmail in another language if possible. Hide Trash from IMAP in Gmail settings: the app says to turn on Show in IMAP, and a restore pressed before that comes back with `!` instead of being dropped.
- [ ] (step 14b, M3) Restore: the mail is in the Inbox on the web and the phone, its labels are kept, and it is gone from Trash. Also a conversation with a sent reply and a draft. Check whether the move already adds the Inbox label (write it down).
- [ ] (step 14b, M4) Reading in the app's Trash leaves the mail unread on the web.
- [ ] (step 14b, M5) A conversation partly in Trash: only the trashed part moves.
- [ ] (step 14b, M6) `m` then `z` within 5 seconds: it stays in Trash on the web.
- [ ] (step 14b, M7) Delete forever on the web while the app's Trash is open, then restore it in the app: the app says it could not.
- [ ] (step 14b, M8) Wi-Fi off: opening Trash says so. Restore with the list open and Wi-Fi off, then on: it arrives once.
- [ ] (step 14b, M9) More than 50 conversations in Trash: paging, keys, mouse, narrow window. Also `w` in Trash opens the right conversation (the `#trash/` address is a guess).
- [ ] (step 14b, M10) Restore several and note the download bytes, and whether the next sync lists the whole mailbox again.
- [ ] (step 14b) Restore a conversation on the phone first, then archive it there, with Wi-Fi off in the app and a restore waiting. With Wi-Fi on, the app adds the Inbox label again. This is a known limit; write down what you see.

## Before the first real run of the step 14 build

Use the throwaway account. The step 13 checks below still apply; do its backup and these together.

### Back up the database (step 14, upgrade to version 11)

This build upgrades the database again, and older builds then refuse it. Follow the step 10 commands below with `b="$d/backup-before-11"`, with every `terminal-gmail` window closed.

- [ ] (step 14) Backup made and checked.
- [ ] (step 14) The new build opens the upgraded database with no database error, and the inbox and labels are as before.

### Spam and labels (step 14, risky: these change mail on Gmail)

Do each in the app, wait 10 seconds, then look at the web.

- [ ] (step 14, D1) Add and remove labels named with a space, a quote, `&`, Urdu letters and a nested name. Each matches the web, and no new label appears.
- [ ] (step 14, D2) The fake server's answers to a label `STORE`, `LIST` and `UID MOVE` to Spam have the same shape as Gmail's. Shapes only, never content. Until this passes, the fake is not trusted for step 14.
- [ ] (step 14, D3) Wi-Fi off, add a label, delete that label on the web, Wi-Fi on: the error box names it, and the label stays deleted.
- [ ] (step 14, D4) Report spam on a conversation that holds your own reply. Compare which messages the app and the web move. Gmail deletes spam after 30 days.
- [ ] (step 14, D5) `!` in your terminal, `z` within 5 seconds, then `!` again and wait: it is in Spam on the web.

Other (step 14):

- [ ] (step 14) The label picker with keys and mouse in your terminal, also in a narrow window.
- [ ] (step 14) `bench inbox` timing is about the same as before the upgrade.

## Before the first real run of the step 13 build

**This is the first build that changes mail.** Use the throwaway account.

### Back up the database (step 13, upgrade to version 10)

This build upgrades the database again, and older builds then refuse it. Follow the step 10 commands below with `b="$d/backup-before-10"`, with every `terminal-gmail` window closed.

- [ ] (step 13) Backup made and checked.
- [ ] (step 13) The new build opens the upgraded database with no database error, and the inbox has the same conversations as before.

### Changes to mail (step 13, risky: these change mail on Gmail)

Do each in the app, wait 10 seconds, then look at the web and the phone.

- [ ] (step 13, C1) Read, unread, star, unstar: each matches the web and the phone. Opening a conversation marks all of it read.
- [ ] (step 13, C2) Archive: it leaves the Inbox, is still in All Mail and keeps its other labels.
- [ ] (step 13, C3) Trash: it lands in Trash. Try a whole conversation with a sent reply and a draft.
- [ ] (step 13, C4) `UID SEARCH X-GM-MSGID` finds a message, also one whose saved UID is stale (trash it on the web, restore it, then act on it in the app before it syncs: go offline, restore, act, come back). A wrong "gone" answer shows as the change quietly not happening.
- [ ] (step 13, C5) The fake server's answers to flag `STORE`, `UID MOVE` and `UID SEARCH X-GM-MSGID`, and to a refusal, have the same shape as Gmail's. Shapes only, never content. Until this passes, the fake is not trusted for step 13.
- [ ] (step 13, C6) Wi-Fi off in the app, archive the mail on the web first, then act on it in the app (star it). Wi-Fi on: only your change is applied, and it stays archived.
- [ ] (step 13, C7) Hide Trash from IMAP in Gmail settings (if it can be), press `#`: after about 2 minutes the mail comes back with `!`. Show it again and press `r`.

## Before the first real run of the step 10 build

### Back up the database (step 10, upgrade to version 8)

The new build upgrades the database the first time it opens it, and older builds then refuse it. Close every `terminal-gmail` window first. If you set `TERMINAL_GMAIL_DATA_DIR`, use that folder for `d`.

```sh
pgrep -a terminal-gmail          # must print nothing
d="$HOME/.local/share/terminal-gmail"
b="$d/backup-before-8"
mkdir -m 700 "$b" && cp -a "$d"/mail.db* "$b"/
for f in "$d"/mail.db*; do cmp "$f" "$b/${f##*/}" && echo "OK ${f##*/}"; done
```

Check: one `OK` line for `mail.db` (and for `mail.db-wal` and `mail.db-shm` if they exist), and no error. Only then run the new build.

To go back: close the app, then

```sh
rm -f "$d"/mail.db*
cp -a "$b"/mail.db* "$d"/
```

and run the old build.

- [ ] (step 10) Backup made and checked.
- [ ] (step 10) The new build opens the upgraded database with no database error, and the inbox has the same conversations as before.

## Before the first real run of the step 12 build

### Back up the database (step 12, upgrade to version 9)

This build upgrades the database again, and older builds then refuse it. Follow the step 10 commands above with `b="$d/backup-before-9"`, with every `terminal-gmail` window closed.

- [ ] (step 12) Backup made and checked.
- [ ] (step 12) The new build opens the upgraded database with no database error, and the inbox has the same conversations as before.

## Risky

### Step 12, attachments (guesses about Gmail)

Use mail you send to the throwaway account: a PDF, a photo, a `.docx`, a `.zip`, a file over 3 MB, a file with a long Urdu name, a mail with a picture pasted into the text, and a forwarded mail that has an attachment.

- [ ] (step 12, A1) **Names and part numbers.** Each mail lists the same files, with the same names and about the same sizes, as the web. Try the Urdu name, the long name and the forwarded mail (one `.eml` entry, which is not opened).
- [ ] (step 12, A2) **Same bytes.** Open the file over 3 MB and compare it with the web download: `sha256sum` of the web file and of the copy under `$XDG_RUNTIME_DIR/terminal-gmail/`, while the app is still open. This checks the piece-by-piece `BODY.PEEK[n]<from.count>` answer and that Gmail's part size is not larger than what it sends (if it were, the app would say the download was incomplete).
- [ ] (step 12, A3) **Downloading marks nothing.** Since step 13, opening marks read: open an unread mail, press `z` within 5 seconds, then download. It is still unread on the web.
- [ ] (step 12, A4) **Mail saved earlier.** For a mail saved before this build, the names appear a moment after opening it (asked for by X-GM-MSGID).
- [ ] (step 12, A5) The fake server's new answers (`BODY[n]<from>`, inline disposition, `Content-ID`) have the same shape as Gmail's. Shapes only, never content.
- [ ] (step 12, A6) Pictures pasted into the text, and signature logos, are under "pictures in the text"; photos attached as files are not.

### Before step 12

### Step 11, reading an email (guesses about Gmail)

Mail saved before step 11 keeps its old text: nothing is downloaded again. It can still show deleted curly quotes and dashes (“don’t” as “dont”), or `�` marks for older encodings. Only mail saved by the step 11 build or later is read correctly, so use mail that arrives after it to check this.

- [ ] (step 11, G4) **This one changes mail.** Mark a conversation unread on the web and, without opening it in the app, open it in Gmail: the app should follow within about a minute. (Since step 13, opening it in the app marks it read, so `w` can no longer be tried on unread mail from the reader.)
- [ ] (step 11, G1) `w` opens that exact conversation in Gmail (the link is `https://mail.google.com/mail/?authuser=ADDRESS#all/THREAD-ID-IN-HEX`). Try a one-message conversation, a long one and an archived one, with `w` and with the button.
- [ ] (step 11, G2) With two accounts signed in to the browser, the throwaway one second, `w` opens the right account. (The address is then in the browser history.)
- [ ] (step 11, G3) Save a reply draft on the web. It shows in the conversation in the app, marked `Draft`.
- [ ] (step 11, G5) An open conversation holds the same messages in the same order as the web. Try one with a trashed reply: it is left out.
- [ ] (step 11, G6) Real mail reads well: a newsletter, a receipt, a long reply chain, an Outlook mail, an Urdu mail. Compare with the web, and try `v` and `t` (quoted text; `t` since step 13).
- [ ] (step 11, G7) Three links, one of them a tracking link: the address shown before opening is the one the web would open.

### Earlier steps

- [ ] (step 10) **Label removal.** With the app open, take a custom label off a mail on the web. It leaves that label's view within about a minute. Only adding a label has been confirmed.
- [ ] (step 10) **`\Sent` in All Mail.** `diagnose --labels` should show `Messages with \Sent` above 0 after you send a mail, and the Sent view should match the web.
- [ ] (step 10) **Label names match.** `diagnose --labels` should show `with no LIST name: 0`. Anything else means some labels open empty.
- [ ] (step 10) **Label rename and delete.** With the app open, rename one label and delete another. Sidebar and views follow within about a minute.
- [ ] (step 10) **Move between tabs.** Move a mail from Primary to Promotions on the web. It follows within 10 minutes; restarting makes it immediate.
- [ ] (step 10) **Two categories.** For a mail that is in two categories, note which tab the web shows. Ours takes the first of Promotions, Social, Updates, Forums.
- [ ] (step 10) **Conversations across tabs.** For a conversation whose mails are in different categories, compare its tab with the web. Ours follows the newest inbox mail.
- [ ] (step 10) **Tabs switched off.** Turn tabs off in Gmail settings and see whether the app's tabs still fill.
- [ ] (step 10) **A label with "Show in IMAP" off** is expected to be missing from the sidebar.
- [ ] (step 8b) Trash and restore while the app is open, with IDLE.
- [ ] (step 8b) Wi-Fi off and on again: it reconnects and catches up.
- [ ] (step 8b) Laptop suspend and resume.
- [ ] (step 8b) Leave it idle past the 9-minute IDLE renewal.
- [ ] (step 7a) A wait of hours at the download limit: it resumes by itself.
- [ ] (step 7a) Gmail's real reply when it throttles (needs about 2.5 GB downloaded).
- [ ] (step 7b) The Takeout label text for spam and trash.
- [ ] (step 7b) A Takeout mail that does not match on a real mailbox.
- [ ] (step 8a) Delete a mail for good: it leaves the app.

## Other

### Step 13, changes (app behaviour)

- [ ] Wi-Fi off, archive and star, Wi-Fi on: both arrive, with no `!` in between.
- [ ] Press `e`, quit within 5 seconds, start again: it is sent once.
- [ ] `z` within 5 seconds puts the mail back and Gmail is never changed. After 5 seconds it says nothing to undo.
- [ ] Two windows: a change in the second says it is saved for later and shows `!`; the first sends it and the `!` goes. Also with `terminal-gmail watch` running instead of the first window: it stays until a window syncs.
- [ ] A click on a row's star, and the Archive, Trash and Unread buttons.
- [ ] `#`, `Shift+I` and `Shift+U` work in your terminal. Holding `#` down: note whether it trashes row after row.
- [ ] Trash several mails in a row and note the download bytes: each makes Gmail push `EXPUNGE`, so sync lists the whole mailbox again.

### Step 12, attachments (terminal and desktop)

- [ ] PDF, photo and `.docx` open in the system viewer. A `.zip` and a `.sh` show the warning; Enter opens Gmail, and nothing is written under `$XDG_RUNTIME_DIR/terminal-gmail/`.
- [ ] Open one, quit the app, open it again with Wi-Fi off: it opens. One never opened says it is not downloaded and you are offline.
- [ ] Esc during the large download cancels it.
- [ ] The folder `$XDG_RUNTIME_DIR/terminal-gmail/` is empty after `q`, after closing the window, and at the next start after `kill -9`.
- [ ] Two windows: closing the second leaves the first one's open file in place.
- [ ] See what the viewers keep: recent files, thumbnails. The app does not remove these.

### Step 11, reading an email (terminal and desktop)

- [ ] Picking a link (click, or its number and Enter) shows the address first. Enter opens the browser, Esc cancels, and nothing is printed over the screen.
- [ ] A `mailto:` link opens the mail program after the same question.
- [ ] Shift-drag selects and copies text.
- [ ] Mail from an old Arabic or Japanese system reads correctly.

### Step 10, tabs and sidebar

Set up on the web first: all five tabs on; one mail each in Promotions and Social; labels `Taxes` (empty), `Work/Old` (nested), one with an Urdu name, one with a quote, one with `&`; two labelled mails, one of them archived; one starred, one sent.

- [ ] Each tab holds the same mail as the web. Primary may differ: ours is everything the other four do not claim.
- [ ] Empty tabs are hidden.
- [ ] Each sidebar entry holds the same mail as the web.
- [ ] **Nested labels:** `Old` sits indented under `Work` and both open.
- [ ] **Empty labels:** `Taxes` is listed and opens empty.
- [ ] Urdu, quote and `&` names are shown as on the web.
- [ ] Wi-Fi off, restart the app (after one run online): labels open with saved mail.
- [ ] Mail you did not open is still unread.
- [ ] Tab, Shift-Tab, `h`, `l`, Esc and mouse clicks work, in a wide window and in one under 60 columns.

### Earlier steps

- [ ] (step 6) Ctrl-C in the middle of a download, then start again.
- [ ] (step 6) The 2,000-message guard of `diagnose`.
- [ ] (step 6) A message Gmail refuses to send.
- [ ] (step 7b) Character sets other than UTF-8 and Latin-1 in an import.
- [ ] (step 7b) Stop an import in the middle of a long run.
- [ ] (step 8a) The full check that runs every 6 hours.
- [ ] (step 8b) The byte count in the Ctrl-C summary of `watch`.
- [ ] (step 8b) Unread count from `diagnose` after a `watch` run.
- [ ] (step 9) Hostile and Urdu subjects.
- [ ] (step 9) Resizing the window.
- [ ] (step 9) Ctrl-C from the inbox screen.

## Speed on real Gmail (step 15)

- [ ] (step 15) First sync, real: on the throwaway account, record time to the first screen, time to finished, and MB downloaded. Target for the first screen: under 10 s. Write counts and times only into `docs/speed.md`.
- [ ] (step 15) Cold start: after a reboot, run `bench startup` once and write the first result into the "Cold start" section of `docs/speed.md`.
