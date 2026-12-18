# Terminal Gmail

- Never put the app password in code, logs, git or chat. Never ask for it.
- Never log mail content: only errors, counts and internal ID numbers.
- Tests use `tests/fake_imap`, never a real mailbox.
- Keep `async-imap` trace logging off: it can include the login command.
- Fetch with `BODY.PEEK`, or mail gets marked read.
- Sync only the All Mail folder, found by `\All`, not by name.
- Identify mail by X-GM-MSGID and threads by X-GM-THRID, not UID.
- Sync writes server state only. User changes go through the queue.
- Never delete local mail from an incomplete server listing.
- Email content is untrusted: strip control characters; never use attachment names as paths.
- Gmail's daily download cap is real: don't re-download what is stored.
- `vendor/async-imap` is a patched copy (adds `gmail_thr_id`). Nothing goes upstream without the owner's OK.
- Build output goes outside the project folder (`CARGO_TARGET_DIR`).
- `cargo fmt` also rewrites files you did not change: afterwards, restore those from git.
- A fake is trusted only after its replies are checked against real Gmail output (shapes only, never mail content).
- Permission tests (store and log file modes) must run with the default temp folder, not D: D is fuseblk and gives wrong file modes. Do not set TMPDIR to D for `cargo test`.
- Real-Gmail checks, risky ones too, run after the whole app is built: put each in `docs/manual-checks.md`, risky at the top, with the step it affects. Never run anything against the real Gmail or database.
- Every push must pass CI on Linux, macOS and Windows. Never call work done until all three are green. Mac and Windows code can't be compiled locally, so push to a branch and read CI.
