# Step 18 note: onboarding, passphrase lock, settings

A short tour of what changed and why, to read next to the code.

## The problem

The first start was a few lines of plain text. There was no way to turn on a passphrase when a keyring exists, no place to look at settings, and nothing said when the background download had stopped for a reason you could fix.

## The pieces, in the order they were built

1. **The lock, underneath** (`src/secrets.rs`, `src/store/rekey.rs`, `src/main.rs`). A small file `key.mode` next to the database holds one word, `keyring` or `passphrase`, because the database cannot say how it is locked while it is shut. No file means `keyring`, so every older install is untouched. `Passphrase` is a secret type: memory is overwritten on drop and `Debug` prints nothing. Changing the key copies the whole database under the new key (`sqlcipher_export`), checks the copy (integrity and row counts), writes the target mode to `key.mode.next`, then swaps the files and renames `key.mode.next` to `key.mode`. From the moment `key.mode.next` exists a crash rolls forward; before it, a crash rolls back. `recover` runs at every start. The old file `mail.db.old` stays until the next successful open. `tmail background` honours `key.mode` too.
2. **The setup screen** (`src/ui/onboarding.rs`). A plain state machine fed by key presses and by the login result, so the tests need no terminal. It runs before the database exists, so the database is made under the right key. The login check runs on a helper thread, so Esc and Ctrl-C always work. Nothing typed is ever drawn or logged: the log gets step names only.
3. **Loading and welcome pages** (`src/ui/loading.rs`, `src/ui/mod.rs`). The loading page is only a view of the normal download: same login, same lock, same budget. "Ready" means the inbox's own thread-list query returns about 200 conversations, or the whole download is done, or 1,000 messages are saved. The welcome page waits for Enter and has no timer. `b` ends the window and hands the download to the hidden copy.
4. **Settings** (`src/ui/settings.rs`, `src/passlock.rs`). `S` opens it. Shown secrets hide after 15 seconds and when you leave. Changing the lock closes the window first (the files cannot be swapped while the window has them open), applies the change, and opens the window again. The app password moves between the keyring and the encrypted database with the lock.
5. **Needs attention** (`src/ui/attention.rs`). Every 5 seconds the window reads the small status file and looks at the lock. The lock is the truth: an old file that says "downloading" with nobody holding the lock is shown as "not running". `A` opens the box with the fix.

## Rules the code follows

- Nothing is saved before the login works. Never log mail, an address, a password, a passphrase or a key.
- Both ends of a lock change are checked before anything is replaced; a failure says why and changes nothing.
- A wrong passphrase never reveals or changes anything. Three wrong tries at the prompt end the program with no change.
- No clipboard for any secret.
- "Forgot it, start again" deletes only the local copy (a fixed list of files) after you type `delete`, and never touches Gmail.

## Not checked on this machine

Mac and Windows code, the real keyring, real Gmail, and everything in `docs/manual-checks.md` under step 18.
