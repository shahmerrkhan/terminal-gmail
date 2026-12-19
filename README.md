# tmail

A full-screen Gmail app for the terminal, written in Rust. For checking mail while coding without opening a browser. You start it by typing `tmail`.

> **Early test version (0.1.0).** You can read, write, reply and forward mail, but sending has not been tested on real Gmail yet (the checks are listed in `docs/manual-checks.md`). The first start is a guided setup screen (see "First start" below). Use a throwaway Gmail account while it is this young.

## What works today

- Connects over IMAP with a Gmail app password, with a guided first-run setup
- Optional passphrase lock, and a Settings page
- Keeps mail in an encrypted database on your computer, with the key in your system keyring
- Imports a Google Takeout export
- Keeps up to date (it listens for changes from Gmail)
- Stays within Gmail's daily download limit and carries on later
- Keeps the first download going with the window closed (`tmail background start`)
- Inbox with tabs, a sidebar and labels
- Reads whole conversations, and shows a link's real address before opening it
- Opens attachments in your usual app (only safe file types)
- Reports spam, and has a Trash view where you can restore mail
- Writes new mail, replies, replies to all and forwards (with files), keeps drafts safe, and sends through Gmail with a 10 second undo

## Not built yet

- Instant offline search
- A focus view for coding, with your own rules
- Keeping mail up to date after the first download while the app is closed (the background download ends when the first download is complete)

## 1. Pick the right download

Go to the **Releases** page of this project on GitHub and open the newest release. Download **one** file for your computer, plus `SHA256SUMS.txt`.

| Your computer | Download |
|---|---|
| Linux (64-bit, Intel or AMD) | `tmail-<version>-x86_64-unknown-linux-gnu.tar.gz` |
| Mac with an Intel chip | `tmail-<version>-x86_64-apple-darwin.tar.gz` |
| Mac with an Apple chip (M1, M2, M3 and newer) | `tmail-<version>-aarch64-apple-darwin.tar.gz` |
| Windows (64-bit) | `tmail-<version>-x86_64-pc-windows-msvc.zip` |

Not sure which Mac you have? Apple menu, then **About This Mac**. "Chip: Apple M…" means Apple chip; "Processor: Intel…" means Intel.

Linux note: the program is built to run on fairly old Linux versions, but it is only tested on recent ones. It does not work on 32-bit systems or on Linux with the musl C library (for example Alpine).

## 2. Check the download (recommended)

`SHA256SUMS.txt` lists a fingerprint for every download. If the fingerprint of your file is different, the file is damaged or was changed: do not use it.

- **Linux:** in the folder with both files, run
  `sha256sum --check --ignore-missing SHA256SUMS.txt`
  and look for `OK` next to your file.
- **Mac:** run `shasum -a 256 <your file>` and compare the long code with the line for your file in `SHA256SUMS.txt`.
- **Windows (PowerShell):** run `Get-FileHash <your file> -Algorithm SHA256` and compare the `Hash` with the line for your file in `SHA256SUMS.txt`. Capital or small letters do not matter.

This protects against a broken or tampered download. It does not prove who made the file: the downloads are not signed (see step 4).

## 3. Unpack and install

You will use the **terminal** (Terminal on Mac and Linux, PowerShell or Windows Terminal on Windows).

### Linux and Mac

```bash
tar -xzf tmail-<version>-<system>.tar.gz
cd tmail-<version>-<system>
mkdir -p ~/.local/bin
cp tmail ~/.local/bin/
```

Then open a new terminal window and type `tmail`. If it says "command not found", add `~/.local/bin` to your PATH, or just run it from the unpacked folder with `./tmail`.

### Windows

1. Right-click the `.zip`, choose **Extract All**, and extract it.
2. Open PowerShell in the extracted folder and run `.\tmail.exe`.
3. To type just `tmail` from anywhere, move `tmail.exe` to a folder of your own (for example `C:\Users\<you>\bin`) and add that folder to your PATH: Start menu, search "Edit environment variables for your account", select **Path**, **Edit**, **New**, and paste the folder.

Use **Windows Terminal** if you can. The old console window works, but the mouse may behave differently.

## 4. The first-open warning (the downloads are not signed)

Signing a program needs a paid developer certificate, and this project does not have one yet. So your system will warn you the first time. This is expected. If you do not trust the file, do not open it, and check it as in step 2 first.

- **Mac:** you may see "tmail cannot be opened because the developer cannot be verified". Do one of these:
  - Open **System Settings, Privacy & Security**, scroll down, and press **Open Anyway** next to the message about `tmail`. Then run `tmail` again.
  - Or, in the terminal, remove the download mark: `xattr -d com.apple.quarantine ~/.local/bin/tmail` (use the place where you put it).
- **Windows:** you may see a blue "Windows protected your PC" box. Press **More info**, then **Run anyway**. You can also right-click the `.zip` before extracting, choose **Properties**, tick **Unblock**, and press OK. Or in PowerShell: `Unblock-File .\tmail.exe`.
- **Linux:** there is no warning. If the file will not start, make sure it can run: `chmod +x tmail`.

## 5. First start

Type `tmail`. The first time, a setup screen guides you. Nothing is saved until the login works, and `Ctrl-C` leaves with "Nothing was saved". Esc goes back a step.

1. **Welcome.**
2. **Your Gmail address.**
3. **Make an app password.** Turn on 2-Step Verification for your Google account if it is not on, open <https://myaccount.google.com/apppasswords>, make a new app password and note the 16 letters. Press `h` on that page if you cannot see "App passwords": it lists the usual reasons (2-Step Verification off, a work or school account whose administrator turned it off, IMAP off in Gmail's settings).
4. **Type the app password.** Nothing you type is shown. Pasting works, spaces do not matter.
5. **Passphrase lock (optional).** Ask for a passphrase every time tmail opens? Recommended on a shared computer. See "Passphrase lock" below.
6. **Login check.** If Gmail refuses the password you are asked for the password again; the address stays filled in.

Then a loading page shows the newest mail being saved. When about 200 conversations are readable, a short welcome page waits for Enter (it never closes by itself) and your inbox opens. **The rest of your mail keeps downloading** after that, and the bottom line shows how far. On the loading page, `b` keeps downloading in the background and closes the window (see "Download with the window closed").

The screen needs a window of at least 80 x 24; if it is smaller the setup says so. Without a terminal (a pipe or a script) the old plain-text questions are used.

An app password works only for this kind of app, and you can delete it any time on the same Google page. **Never put the app password anywhere except this prompt.** Do not send it to anyone, and do not paste it into a chat, an issue or a bug report.

Your mail is kept in an encrypted database on your computer. The first download of a large mailbox takes a while, because Gmail limits how much can be downloaded per day. tmail stops at the limit, tells you when it will carry on, and carries on by itself. It downloads the newest mail first (newest to arrive, so mail that was imported later can appear near the top).

Press `?` inside the app to see the keys. Press `q` to quit. You can also click with the mouse, in terminals that support it.

## Settings

Press `S` (Shift-s) in the inbox.

- **App password:** shown as `************`. `v` shows it for 15 seconds (it is hidden again when you leave the page). With a passphrase lock, it asks for the passphrase first; without one, it shows a line that anyone looking at your screen can read it. `p` types a new one; it is tested with Gmail before it replaces the saved one. It is never copied to the clipboard.
- **Passphrase lock:** turn it on (`l`), change it (`c`) or remove it (`x`). `w` shows the passphrase for this session.
- **Background download:** its status; `s` starts it (this closes the window, because only one program writes to your mail), `t` stops it.
- **Where your data is:** the folder to back up or delete.

If the background download stopped for a reason you can fix, a line above the list says so (for example "Gmail refused the saved login") and `A` opens a small box with the fix: a new app password (tested first) or a restart.

### Passphrase lock

With the lock on, the key to your database is made from your passphrase, so even someone who has your computer login cannot open your mail, and your app password is stored only inside the encrypted database (not in the keyring). tmail asks for the passphrase every time it opens (three tries, then it ends and changes nothing). A small file `key.mode` in your data folder says whether the lock is on; installs from before the lock have no such file and work as they did.

- Turning it on, changing it and removing it copy the database under the new key, check the copy, and only then swap it in. The old file is kept until the next successful open. It needs free disk space about the size of your database, and it stops with a message if a background download is running (`tmail background stop` first).
- **If you forget the passphrase, your saved mail cannot be opened again (it can be downloaded again).** After three wrong tries tmail offers "start again": type `delete` and it deletes only the copy on this computer (nothing in Gmail changes). Downloading again counts against Gmail's daily limit.
- On a computer with no keyring, a passphrase is required and the lock cannot be removed.
- **On Windows**, file permissions are not enforced as on Linux and Mac, so `key.mode` (which holds one word, `keyring` or `passphrase`, never a secret) relies on your Windows account's own protection of your user folder.

### The system keyring

tmail keeps the key to your database (and your app password) in your system's keyring (unless you turned on the passphrase lock, which replaces the keyring for both):

- **Mac:** the Keychain. Because the program is not signed, macOS may ask for permission again after you install a new version. Choose to allow it.
- **Windows:** Credential Manager. No prompt.
- **Linux:** the Secret Service (GNOME Keyring or KWallet). If there is none running, for example on a bare server, tmail says so and asks for a **passphrase** each time it starts. If you forget that passphrase, the saved mail cannot be opened again (it can be downloaded again).

## Writing mail

Keys on the list or in a conversation: `C` writes a new message, `R` replies, `A` replies to everyone, `F` forwards (the original's files go along). `O` opens **Drafts and Outbox**.

In the writing screen: `Tab` moves between the fields, `Ctrl-S` sends, `Esc` saves and closes, `Ctrl-O` attaches a file (a small folder browser; `.` shows hidden files), `Ctrl-U` removes the last file, `Ctrl-D` deletes the draft.

- **A draft is never lost.** Every key you type is saved in the encrypted database before the next one is read. Closing the terminal, `Ctrl-C` or a power cut loses at most the key you were pressing. A deleted draft is kept for 14 days under `O`.
- **Undo.** After you send, tmail waits 10 seconds. Press `u` (or `O`, then `u`) to take it back as a draft.
- **Offline.** Sending without internet just waits. If you quit with mail waiting, a hidden copy of tmail sends it when you are online and then stops (not with a passphrase: then it goes out next time you open tmail).
- **Old mail is not sent by surprise.** A message that has waited more than an hour is **held**: nothing goes out until you press `s` for "send now", `x` to delete it or `e` to edit it.
- **If tmail cannot tell whether a message went out** (the connection dropped while it was being sent), it asks Gmail by the message's own number. If Gmail does not show it, tmail says "Possibly sent": check Gmail's Sent folder, then choose "mark as sent", "send again" (this may make a duplicate) or "edit". It never sends it again by itself.
- **Bcc** addresses are only used to deliver the message; they are never written into the message itself.
- Drafts stay on your computer. They are not saved to Gmail's Drafts folder and do not show on your phone.

## Download with the window closed

A big mailbox takes days to download, because Gmail only lets about 2,000 MB through per day. You do not have to keep a tmail window open for that. Run:

```
tmail background start
```

A hidden copy of tmail keeps downloading into the same encrypted mail, with the same daily limit and the same rules as the window: it waits when the limit is reached, carries on by itself, and ends by itself when the first download is complete. You can close the terminal.

| Command | What it does |
|---|---|
| `tmail background start` | Starts it. It tells you if something is wrong (for example the app password) before you close the window. |
| `tmail background status` | Says what it is doing: how many emails are saved, or when it carries on. |
| `tmail background stop` | Ends it after its current batch. The next `start` carries on where it left off. |

Good to know:

- **Closing the terminal does not end it. `tmail background stop` does.** Logging out, shutting down or restarting the computer does end it (it does not start by itself again): run `start` again and it carries on.
- **Open `tmail` while it runs** and the window says so: it shows what is saved so far, and your changes (read, archive, trash) are saved and go out after the download ends. Only one program writes to your mail at a time. To use the window fully, run `tmail background stop` first.
- **With a system keyring** (Mac, Windows, most Linux desktops) it needs nothing from you. **Without one** (for example a bare Linux server), `start` asks for your passphrase once, hidden, and hands it to the hidden copy through a private pipe. The passphrase never goes in the command line, an environment variable, a file or the log. It stays in the memory of the hidden copy until that copy ends, which can be days: the same as an open window today. It is never kept on disk. After it ends, the next `start` asks again.
- It is not a service: it is not started after a login or a restart, and it is not the live watcher for new mail. Use the window or `tmail watch` for that.
- If Gmail refuses the saved login, or the disk is full, it ends and `tmail background status` says why. It does not try again by itself in those cases. If the connection drops or the computer sleeps, it reconnects by itself, waiting a little longer each time.
- **On Windows**, file permissions are not enforced the way they are on Linux and Mac: the small status files and the log rely on your Windows account's own protection of your user folder (the same as the attachment copies below). Also, some terminals and remote logins (Windows Terminal, ssh) can end the hidden copy when they close; if so, run `start` again.

## Where your files are

| | Place |
|---|---|
| Linux | `~/.local/share/terminal-gmail/` |
| Mac | `~/Library/Application Support/terminal-gmail/` |
| Windows | `%LOCALAPPDATA%\terminal-gmail\data\` |

There you find the encrypted database, a log file (`terminal-gmail.log`) and, while a background download exists, two tiny status files (`background.status`, `background.stop`) that hold only a word, a process number and counts. The log holds errors, counts and internal numbers, never the text of your mail. If you ask for help, send only the log, and look through it first.

When you open an attachment, a plain copy is written to a private folder so your other app can read it. It is removed when you quit tmail (and cleaned at the next start if tmail was killed). On Linux the folder is in your runtime folder (`/run/user/<number>/terminal-gmail`) when there is one; otherwise, and on Mac and Windows, it is a folder called `open-tmp` inside the folder above.

**On Windows this protection is weaker than on Linux and Mac.** Linux and Mac can limit a folder to your own user and tmail checks that. Windows has no such setting that tmail can check, so it relies on your Windows account's own protection of your user folder. Anyone who can use your Windows account can read an opened attachment while it is open. Also, if another app still has an opened copy open when tmail quits, Windows may refuse to delete it. tmail does not crash: it writes a note to the log (no names) and tries again at the next start.

## Remove everything

1. Delete the `tmail` program (and `tmail.exe`, or the unpacked folder).
2. Delete the data folder from the table above.
3. Delete the keyring entry named `terminal-gmail`: Keychain Access on Mac, Credential Manager on Windows, "Passwords and Keys" or KWallet on Linux.
4. Delete the app password on <https://myaccount.google.com/apppasswords>.

## When something goes wrong

- **"command not found" or "not recognized":** the program is not on your PATH. Run it from the folder where you unpacked it (`./tmail` or `.\tmail.exe`), or see step 3.
- **A warning when opening the file:** see step 4.
- **"must run in the foreground":** start `tmail` in its own terminal window, not with `&` or in the background.
- **A message that another tmail is using the mailbox:** only one tmail writes to your mail at a time. Close the other window, or wait.
- **The screen looks broken or the mouse does nothing:** try a newer terminal (Windows Terminal, iTerm2, or your Linux desktop's own terminal). The keyboard always works.
- **The terminal is left in a strange state after a crash:** type `reset` and press Enter (Mac and Linux), or close the window.
- **The log file:** see "Where your files are". It holds no mail text.
- **Wrong password or Gmail refuses to log in:** make a new app password (step 5). IMAP must be allowed on your account.

## Build from source (for developers)

You need Rust 1.89 or newer. On Windows you also need the Visual Studio C++ build tools and Perl (Strawberry Perl works), because the database library builds its own OpenSSL. Linux also needs a C compiler and Perl.

```bash
git clone https://github.com/shahmerrkhan/terminal-gmail
cd terminal-gmail
cargo build --release
```

The program is `target/release/tmail`. The package, the keyring name and the data folder keep the name `terminal-gmail`; only the command is `tmail`.

Tests use a fake mail server and never touch a real mailbox:

```bash
cargo test
```

Some tests (the attachment and signal tests) run on Linux and Mac only.

## Licence

MIT or Apache-2.0, at your choice. See `LICENSE-MIT` and `LICENSE-APACHE`.
