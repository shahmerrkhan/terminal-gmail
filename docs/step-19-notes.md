# Step 19 note: send and reply

A short tour of what changed and why, to read next to the code.

## The rule

A draft or an unsent message is never lost, and a message is never sent twice by tmail on its own. So the state is saved **before** the network step and changed only **after** an answer, and a row is never deleted because of an error.

## Where things live

- `src/store/outbox.rs`: one table row per message (`outbox`) and its files (`outbox_files`). Draft, queued, sending, unsure, possibly sent, held, sent, failed and deleted are values of one column, so a message is never copied between tables. `raw` (the finished bytes) is empty until queued and empty again once sent or deleted. Bcc addresses live only in `bcc_list`.
- `src/compose.rs`: pure functions. Reply, reply all and forward text and headers; the checks before queueing; `build`, which makes the message bytes with `lettre` and writes **no Bcc header** (with no To and no Cc it writes `To: undisclosed-recipients:;`). The envelope is built by hand from the stored columns.
- `src/smtp.rs`: the SMTP conversation, written out (about 200 lines) so the phase a failure happened in is known. `classify(phase, failure)` is the one place that decides: before the body, a failure is retried; once the body has started, no answer is "unsure" and is never retried. A complete reply from Gmail is an answer. Server text is read only for its number and never kept.
- `src/sync/outbox.rs`: the sender. Claims a due message with one compare-and-set, sends, and records the outcome. An unsure message is looked for in Gmail by `Message-ID`; found means sent; not found after two minutes means "possibly sent" and the person decides. A message that was queued more than an hour ago is held.
- `src/ui/compose.rs`, `edit.rs`, `filepick.rs`, `outbox.rs`: the writing screen (saved on every key), the text editor, the folder browser and the Drafts and Outbox screen.
- `src/background.rs`: the hidden copy also runs the sender and ends only when nothing is left to send. Before it lets go of the writer lock it counts, and after it counts again: a message queued in between is not stranded.

## Undo

Undo is one `UPDATE ... WHERE state = 'queued' AND send_after > now`. The sender's claim is the matching `UPDATE ... WHERE state = 'queued' AND send_after <= now`. For one row only one of the two can change it.

## Database size

When a message is sent, `raw` and the file contents are emptied in the same transaction. A deleted draft keeps its files for 14 days (restore needs them), then is purged. No full `VACUUM` is run behind your back: freed pages are reused by later drafts, so the file stops growing without shrinking.

## Small decisions taken while building (added to the plan's S1 to S30)

- S31 The SMTP client is written out in `src/smtp.rs` instead of using `lettre`'s sender, because `lettre` reports one error for a whole send and cannot say whether a drop was before or after the body (you chose this when asked). `lettre` builds the message bytes only.
- S32 A draft is saved on every key, not after a pause. A stale second window is stopped by a `revision` number on the row: its save is refused and it becomes read-only.
- S33 A queued message older than an hour is held on every pass of the sender, not only at start, so mail that waited offline is never sent by surprise.
- S34 Keys: `C` write, `R` reply, `A` reply all, `F` forward, `O` Drafts and Outbox, `u` undo right after sending. In the writing screen: `Ctrl-S` send, `Esc` save and close, `Ctrl-O` attach, `Ctrl-U` remove the last file, `Ctrl-D` delete.
- S35 Replying to a message you sent yourself goes to the people it went to.
- S36 The hidden copy is started after the window has ended (so the writer lock is free), only in keyring mode; with a passphrase the quit line says it will go out next time tmail opens.
- S37 A login refusal by Gmail makes that message "needs your attention" (not retried), as the plan's table says.
- S38 The 24 hour give-up counts queued and unsure messages; since queued mail is held after an hour, in practice it applies to unsure ones.

## Not tested here

Real Gmail (all of `docs/manual-checks.md` M19), the Mac and Windows builds (CI), and a real terminal session.
