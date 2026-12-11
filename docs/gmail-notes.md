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

## What this means for the plan's assumptions

- **Open question 1 is answered.** Label changes do move MODSEQ, and removing the Inbox label archives the message as expected (it stays in All Mail).
- **Step 8 (finding removed mail by comparing ID lists, no QRESYNC):** still the right approach. CONDSTORE is available, so modseq can tell sync which messages changed. Removals still need the ID-list comparison. Because modseq is one counter for the whole account, one saved value is enough, not one per folder.
- **Step 10:** MOVE and UIDPLUS are advertised, so they can be used. A label change is visible in modseq, so sync can notice changes made elsewhere. Writes must be verified by reading back, since a refused STORE is hidden by the library.
- **Step 13:** COMPRESS=DEFLATE is available. Open question 2 (does Gmail count compressed or uncompressed bytes) is not answered by this run, so we keep counting uncompressed.
- No result contradicts the plan lines read for this note.
- Not answered: open questions 2 to 5.
