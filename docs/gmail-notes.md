# Gmail notes from a real run

Results from one real run against a throwaway Gmail account. Shapes and counts only: no address, no message ID, no mail content.

## Features advertised

| Feature | Advertised |
|---|---|
| CONDSTORE | yes |
| MOVE | yes |
| UIDPLUS | yes |
| COMPRESS=DEFLATE | yes |
| X-GM-EXT-1 | yes |

QRESYNC was not on the list we recorded, which matches the plan's assumption that it is unavailable.

## Folders

- INBOX and All Mail: 2 messages each, 2 unseen each.
- Drafts, Important, Sent, Junk, Flagged, Trash: 0 messages.
- User labels: 0.

Every folder reports the same highestmodseq (1529 before the test). Gmail keeps one change counter for the whole account, not one per folder.

## Label removal test

Run on the newest inbox message.

| Point | Message modseq | All Mail highestmodseq |
|---|---|---|
| Before | 1529 | 1529 |
| After removing the Inbox label | 1535 | 1547 |
| After restoring it | 1580 | 1592 |

- Modseq moved on label removal: yes, for both the message and the folder.
- Inbox label gone after removal: yes.
- Message still in All Mail: yes.
- Label restored: yes.

The numbers jump by more than 1 per change. The counter is account-wide, so other activity moves it too. Treat modseq as "higher means newer", never as a count of changes.

## Quirks found while building step 4

- The library gives the label as `\\Inbox`, with two backslashes.
- `UID SEARCH X-GM-LABELS \Inbox` found nothing on real Gmail. We read labels with FETCH and filter locally.
- The library hides a refused STORE. We verify a change by reading the message back.

## Step 5: thread IDs (real run, throwaway Gmail)

Counts only, no real IDs.

- Gmail returns X-GM-THRID in `UID FETCH 1:* (X-GM-MSGID X-GM-THRID)` on All Mail, and the parser accepts it.
- Real run: 4 messages read, 4 with a thread ID, 3 distinct threads, 3 where thread ID equals message ID, 0 too big for the database column.
- Meaning: a reply shares its thread ID with the original (4 messages, 3 threads). The first message of a thread has a thread ID equal to its own message ID. The reply has its own message ID but the original's thread ID.
- Real IDs fit in i64 in this run. Step 6 must still convert u64 to i64 with a checked conversion.

## Step 6 real run (throwaway Gmail)

Counts and findings only. No addresses, no real IDs.

- All Mail held 4 messages. All 4 were saved, 0 skipped, and the run ended "Complete".
- The second start printed "Up to date" and downloaded nothing.
- The saved password moved from the shared slot to the per-account slot. The log said "moved", then "nothing to move" on the next start, and login kept working.
- Unseen counts (inbox 1, All Mail 1) and the highest change counter (unchanged) were identical before and after, so BODY.PEEK left everything unread on real Gmail.
- Real Gmail's BODYSTRUCTURE, BODY.PEEK section replies, FLAGS and INTERNALDATE were all read correctly: no message ended up "not returned".
- Not tested on real Gmail: Ctrl-C mid-run, the 2,000-message guard, and a refused message (the mailbox only has 4 messages).

## Step 7a real run (throwaway Gmail)

Counts and findings only. No addresses, no real IDs.

- Test values (the three test-only variables): limit 3,000 bytes, batch size 1, window 60 s. All Mail held 4 messages.
- 1 message was saved, the limit was hit, and the app printed that the limit was reached with a retry time. It waited, resumed by itself, and reached 4 of 4. The run ended "Complete".
- Ctrl-C during the wait stopped cleanly: the messages saved so far were kept and the prompt came back.
- A restart remembered the spent budget: the saved bytes still counted, so it waited again before downloading, and what was already saved was not downloaded again.
- Unseen counts (inbox 1, All Mail 1) matched the step 6 run, so nothing was marked read.
- Wording problems the run showed, fixed in the next commit: "1 messages" (wrong singular), "in about less than a minute", a confusing "0 of 3 saved" after a restart (the count was for that run only, so it is now for the whole mailbox), and a retry time in UTC (it is now in the computer's local time).
- Not tested on real Gmail: Gmail's real reply when it throttles (reaching the daily cap takes about 2.5 GB), Ctrl-C in the middle of a batch, and a wait of hours (the keep-alive and reconnect during a wait were only tested against the fake).

## Takeout export facts (throwaway Gmail, read-only look)

Counts and header names only. No addresses, no IDs, no mail content.

- The mbox held 5 messages (about 129 KB), CRLF line endings, no NUL bytes. Each starts with a `From <number>@xxx <weekday> <month> ...` line. The number is 19 digits.
- Every message had `Message-ID` (angle brackets, all different), `Date`, `From`, `Subject`, `X-GM-THRID` (digits only, 4 distinct values for 5 messages) and `X-Gmail-Labels` (one comma-separated line).
- There is no `X-GM-MSGID` header.
- Labels seen: Inbox, Unread, Opened, Sent, Drafts, Category updates. No user labels. There was no spam and no trash, so the label text for them is NOT confirmed here.
- Spam and trash were 0 in the real export, so the label text Takeout uses for them is still unconfirmed. The code assumes `Spam` and `Trash` (case ignored), which only synthetic tests have checked.

### Step 7b-0 real run (`terminal-gmail import-check`, throwaway Gmail)

Counts only. No addresses, no real IDs, no mail content.

- Thread ID check: 5 of 5 mails found in both places have the same thread ID in Takeout and over IMAP. PASS. Takeout's `X-GM-THRID` equals the IMAP one.
- IMAP mails read: 6. Takeout mails: 5.
- Matched: 5. Would download normally over IMAP: 0. Skipped as spam or trash: 0.
- Information only, not used for matching: 5 of 5 matched mails have the same number in the mbox separator line as the IMAP message ID.
- Not confirmed: spam and trash label text (none in this export), and a mismatch on a real mailbox (every mail matched).

## What this means for the plan's assumptions

- **Open question 1 is answered.** Label changes do move MODSEQ, and removing the Inbox label archives the message as expected (it stays in All Mail).
- **Step 8 (finding removed mail by comparing ID lists, no QRESYNC):** still the right approach. CONDSTORE is available, so modseq can tell sync which messages changed. Removals still need the ID-list comparison. Because modseq is one counter for the whole account, one saved value is enough, not one per folder.
- **Step 10:** MOVE and UIDPLUS are advertised, so they can be used. A label change is visible in modseq, so sync can notice changes made elsewhere. Writes must be verified by reading back, since a refused STORE is hidden by the library.
- **Step 13:** COMPRESS=DEFLATE is available. Open question 2 (does Gmail count compressed or uncompressed bytes) is not answered by this run, so we keep counting uncompressed.
- No result contradicts the plan lines read for this note.
- Not answered: open questions 2 to 5.

## Step 7b-1 notes (before the real run)

- The lock timing in `main.rs` (taken before the login for `--apply`, after `open_account` for a normal start) is proven by the real run, not by a test. The tests prove only that the lock refuses in both directions and frees itself when dropped.

### Step 7b-1 real run (`terminal-gmail import`, throwaway Gmail)

Counts and wording only. No addresses, no real IDs, no subjects, no mail content.

- `import FILE` (no `--apply`): Gmail 6 mails, Takeout 5. Thread ID check 5 of 5 PASS. Matched 5, would download normally 0, skipped as spam or trash 0.
- `import FILE --apply`: 4 already stored, 1 saved, 0 left to download over IMAP, 0 unrecognised labels.
- `import FILE --apply` again: nothing new. 5 already stored, saved 0.
- Normal start afterwards: downloaded 1 (the mail that was not in the Takeout file), 5 already saved, run complete.
- `diagnose` before and after: unseen counts and change counter identical, so nothing was marked read.
- First time the new IMAP fields (UID, FLAGS, X-GM-LABELS, INTERNALDATE in the header fetch) met real Gmail: they worked.
- Not tested on real Gmail: the real Takeout label text for spam and trash, character sets beyond UTF-8 and Latin-1, and a stop in the middle of a long run.

## Step 8-0 real run (`terminal-gmail diagnose --changes 300`, throwaway Gmail)

Counts and reply shapes only. No addresses, no real IDs, no mail content. The phone changes were not made in the planned order, so no line below is tied to a particular change.

- `CHANGEDSINCE` is accepted by Gmail, sent as a second parenthesised list after the fetch fields. At the current number, before any change, it returned 0 rows.
- IDLE works. Lines pushed in the 300 s window: `FETCH (FLAGS+MODSEQ+UID)` x3, `EXPUNGE` x2, `EXISTS` x2. They came in bursts: one FETCH at +29 s; two EXPUNGE, one EXISTS and two FETCH together at +59 s; one EXISTS at +120 s.
- A pushed FETCH line carried only UID, FLAGS and MODSEQ, never X-GM-LABELS.
- `CHANGEDSINCE` after the changes returned 4 rows: 1 for new mail, 3 for mail already listed, 0 for mail that had left All Mail. All 4 rows had UID, X-GM-MSGID, X-GM-THRID, MODSEQ, X-GM-LABELS and at least one flag.
- The highest MODSEQ in the rows (2747) was lower than the mailbox's highestmodseq afterwards (2763). So the saved number must be the mailbox's HIGHESTMODSEQ read at the start of a pass, never the highest MODSEQ seen in rows.
- `CHANGEDSINCE` at the new number returned 0 rows.
- No body was fetched, so nothing could be marked read.

Not proven:
- Which phone change produced which pushed line, including whether a label change is pushed at all and whether trash shows as `EXPUNGE`. The pushed FETCH line had no X-GM-LABELS, so a label change may be visible only through `CHANGEDSINCE`.
- Untrash (mail coming back to All Mail).
- A removal found by comparing ID lists. The report counted mail that left All Mail only among the `CHANGEDSINCE` rows (0), as expected.
- `VANISHED` never appeared, but the library may not show it. Gmail does not advertise QRESYNC, so it is not expected.
- IDLE renewal, a keep-alive over a long idle, a dropped connection, and sleep.

## Step 8a real run (`terminal-gmail watch`, throwaway Gmail)

Counts and wording only. No addresses, no real IDs, no subjects, no mail content.

- First pass: 3 changed, 2 removed (catching up on earlier changes), full check (first pass).
- New mail: 1 new.
- Trash: 1 changed, 1 removed, full check (counts differ).
- Restore: 2 changed, 2 back, 0 new, no full check.
- Restart: full check (start), then quiet.
- Mail I did not open stayed unread.

Not confirmed:
- Which line came from a read/unread change and which from a label change.
- Permanent delete. One mail may have been deleted for good; this is not sure.

Not tested on real Gmail: the 6 hour full check.

## Step 8b real run (`terminal-gmail watch`, throwaway Gmail)

Counts and wording only. No addresses, no real IDs, no subjects, no mail content.

Seen on real Gmail:
- The full check at start worked.
- New mail was caught by the 30 s timed check (twice).
- In a `watch 600` run, new mail, marking unread and marking read were each pushed by Gmail. Some pushes took longer than 30 s to arrive.
- Adding a custom label was not pushed in about 2 minutes. The run was stopped before the next timed check, so whether the timed check catches a label change is not confirmed.

Not tested on real Gmail yet (to do later):
- A label change caught by the timed check.
- Trash and restore under `watch` with IDLE.
- Reconnect after Wi-Fi off.
- Laptop suspend and resume.
- The Ctrl-C summary line (bytes counted during the run).
- `diagnose` unread count after the run.
- The 9-minute IDLE renewal.

## Step 9 real run (inbox screen, throwaway Gmail)

Counts and wording only. No addresses, no real IDs, no subjects, no mail content.

Passed on real Gmail:
- Previews showed no raw HTML entities or comments.
- 4 mails sent seconds apart all appeared. The logged checks were `start` and the 30 s `timer` only; no push-triggered check was seen.
- With Wi-Fi off the screen showed `Offline`, `r` retried, and with Wi-Fi on it ended `Up to date`.
- A second window named the first process and started syncing once the first quit.
- `kill -TSTP` quit cleanly.
- After `kill -STOP`, `watch 30` reported the suspended holder and gave the two `kill` commands.
- Closing the terminal window left no process.

Not tested on real Gmail:
- Hostile and Urdu subjects.
- Resize.
- Ctrl-C from the inbox screen.

## Step 10-0 real run (`diagnose --labels` and `watch 30`, throwaway Gmail)

As reported by the owner. Counts and findings only.

- 19 mails, all labels read, including ones with a quote or a backslash.
- A non-English (Urdu) label name comes back in IMAP's modified UTF-7.
- 2 mails matched two category searches.
- The Primary search is not the same as "not in the other four".
- A custom label added on the web was caught by the 30 s timed check.
- Not checked: nested and empty labels, label removal, `\Sent` on All Mail rows, whether every label on a mail matches a `LIST` name. See `manual-checks.md`.

## Step 14b, not yet confirmed

The fake server's Trash (tests/fake_imap/mod.rs) is built on guesses. Nothing here has been seen on real Gmail. Check each in the manual checks M1 to M10 and write the answer here (shapes and counts only, never mail).

- `EXAMINE` and `SELECT` of the folder marked `\Trash` answer like any other folder: `EXISTS`, `UIDVALIDITY`, `HIGHESTMODSEQ`.
- `UID FETCH 1:* (X-GM-MSGID X-GM-THRID INTERNALDATE)` works in Trash and lists every message.
- Trash has its own UIDs and UIDVALIDITY, not those of All Mail.
- `UID SEARCH X-GM-MSGID n` finds a message in Trash, and finds nothing for a message that is not there (it answers `* SEARCH` with no numbers).
- `UID MOVE uid "INBOX"` out of Trash works, and is answered with an `EXPUNGE` line for Trash.
- Whether that move adds the Inbox label. If not, `+X-GM-LABELS (\Inbox)` afterwards does (the plain form first, the quoted form `"\\Inbox"` if still missing).
- A moved message shows up in All Mail with a new UID, a higher change number, and the Inbox label.
- Whether a message that was trashed and restored keeps its other labels.
- Whether a restore moves Gmail's change number, or only All Mail's size, so the next catch-up pass finds it (the pass checks the size and does a full ID check when it differs).
- The open web address for a conversation in Trash is `#trash/<thread id in hex>`.
- A purged message is simply gone from Trash (not marked `\Deleted`).
- The quoted word `INBOX` is the right name for the Inbox folder in `UID MOVE`.

## Sending (step 19, GUESSES until the manual checks are run)

Nothing here has been seen on real Gmail yet. Write the real shapes next to each line after M19-1 and M19-4a (shapes only, never addresses or text).

- SMTP: `smtp.gmail.com`, port 465, TLS from the first byte, login with `AUTH PLAIN` and the app password. GUESS: greeting `220`, `EHLO` lists `AUTH` , login `235 2.7.0 Accepted`, `250` after each address, `354` after `DATA`, `250 2.0.0 OK <number> - gsmtp` after the end marker. A refused login is a `535` or `534`.
- GUESS: Gmail saves its own copy in Sent when a message is sent over SMTP, so tmail uploads nothing by IMAP. The copy reaches All Mail through normal sync.
- GUESS: Gmail keeps the client's own `Message-ID` header, so `UID SEARCH X-GM-RAW "rfc822msgid:<id>"` on All Mail (found by `\All`) finds the message. Checked by M19-4a. Until then a "not found" only leads to "possibly sent" and a question, never a resend.
- GUESS: the daily sending limit shows as a reply carrying `5.4.5`; tmail then shows the word "limit".
