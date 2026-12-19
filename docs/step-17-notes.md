# Step 17 note: the background download

A short tour of what changed and why, to read next to the code.

## The problem

A big mailbox takes days to download, because Gmail lets about 2,000 MB through per day. Before this step the download only ran while a `tmail` window was open.

## The idea

`tmail background start` starts a second copy of the same program, hidden, which does the same download as the window into the same encrypted `mail.db`. It uses the same daily budget, the same back-off and the same resume, because it calls the same code (`initial_sync`, `Pacing`, `Budget`). There is still one database and one budget ledger, so nothing is downloaded twice or counted twice. When the first download is complete the copy ends by itself.

## Where things live

- `src/background.rs` is the whole feature. It has no screen code.
  - `start` runs in front of you: it checks the lock, finds the key (the keyring, or asks for a passphrase), opens the database read-only to prove the key, clears old files, starts the copy, and waits for the copy's first word (the login result), so a typo or a refused login is shown to you, not hidden.
  - `run` is the hidden copy (`tmail background run`, not in `--help`). It takes the lock, reads the passphrase from its stdin if there is no keyring, opens `mail.db`, logs in and loops: connect, `initial_sync`, and on trouble wait and connect again.
  - `stop` writes a request file and waits for the lock to free. `status` reads a small file and looks at the lock.
- `src/lock.rs` gained `Who::Background` and `probe`, a way to look at the lock without taking it (so `status` never changes who is named as the holder). The busy message for a background holder says your changes are saved and go out after it ends, and names `tmail background stop`. The window already printed this message, so the screen code did not change.
- `src/platform.rs` gained `spawn_detached`: on Linux and Mac a new session (`setsid`) and SIGHUP ignored, so closing the terminal does not end the copy; on Windows the creation flags for "no console, own process group".
- `src/main.rs` only parses the new commands and calls the module.

## Rules the code follows

- The lock (`writer.lock`) is the only truth about who is running. The two small files (`background.status` and `background.stop`) are labels. A stale file can never fake a running copy, because `start` clears them and the copy only trusts files that name its own process number.
- The passphrase travels once, on the copy's stdin pipe. It is never in a command line, an environment variable, a file or the log. The copy turns it into the key once. A helper thread reads the pipe with a 15 second limit, so an orphaned copy never waits for ever.
- Status and stop files are written to a temporary file and renamed, with mode 0600 from the start, and are never held open (Windows would then refuse to read them).
- Only three things end a run on their own: a refused login (retrying could lock the account), a full disk, and a missing passphrase. A dropped connection or a sleeping laptop reconnects with a wait that doubles from 5 seconds to 5 minutes, and only resets after real progress, so it cannot loop on logins.
- The status file holds words and numbers only: no addresses, subjects or passwords.

## Tests

`tests/background.rs` starts the real `tmail` as the hidden copy and points it at the Gmail-like fake over a local socket. The pointer (and a fake keyring, and a "disk full" switch) are test hooks that exist only in debug builds; a release build has none of them. Each test that starts a copy has a guard that stops it and waits for the lock, even when an assertion fails. The tests wait on the status file saying what they assert on, not on sleeps.

## Things worth knowing

- The "stop" check is polled in a `tokio::select!` next to the download. Dropping the download future throws away the batch in flight and keeps everything saved before it, exactly like Ctrl-C in the window.
- A message is read in two parts (header, then text), so the fake sees each UID twice per download. The tests treat "2" as "once" and "4" as "downloaded again".
- A message that was in flight when a copy is cut off (disk full test) can be asked for again; what was saved never is.
