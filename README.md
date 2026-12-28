# tgm

`tgm` is the command for the `terminal-gmail` package. A full-screen Gmail app for the terminal, written in Rust. It is for checking mail while you code, without opening a browser. You start it by typing `tgm`.

https://github.com/user-attachments/assets/e5499f3b-7ae2-42a0-9477-337ad12b8f2b

<sub>Music: "Floating Cities" by Kevin MacLeod (incompetech.com), <a href="http://creativecommons.org/licenses/by/4.0/">CC BY 4.0</a></sub>

> **Early software (0.1.0).** It has only been tried on a throwaway Gmail account, and sending has not been checked on a real one. Desktop notifications have not been checked on real Gmail or real machines either. Use a throwaway or test account first, not your main mail. Nothing is sent anywhere except to Gmail. Real-account checks are listed in `docs/manual-checks.md`.

## What works today

- Connects over IMAP with a Gmail app password, with a guided first-run setup
- Keeps your mail on your computer in an encrypted database, so you can read it offline
- Optional passphrase lock, and a Settings page
- Inbox with tabs, a sidebar and labels
- Reads whole conversations, and shows a link's real address before opening it
- Opens attachments in your usual app (only safe file types)
- Mark read or unread, star, archive, trash, report spam and change labels, each with undo
- A Trash view where you can restore mail
- A focus view that shows only the inbox mail that matters, from your own rules and habits (see "Focus view")
- Writes new mail, replies, replies to all and forwards (with files). Drafts are saved on every key. Sending goes through Gmail with a 10 second undo.
- Keeps up to date (it listens for changes from Gmail)
- Stays within Gmail's daily download limit and carries on later
- Keeps the first download going with the window closed (`tgm background start`)
- Shows a desktop popup for new mail in the focus view while tgm is closed (see "Notifications")
- Imports a Google Takeout export, so mail you already have does not need downloading again (see "Import a Google Takeout export")
- Searches your stored mail offline: press `/` and type. It looks in subject, people and the full text, and understands `from:`, `to:`, `subject:`, `label:`, `is:`, `has:`, `after:`, `before:` and quotes, `OR` and `-`. Searches that need Gmail itself (`size:`, `larger:`, `smaller:`, `in:trash`, `in:spam`, `has:drive`, Important, Muted, Snoozed) say "not available offline". The first start builds a search index in the background (the bar shows `indexing`), and results marked `partial` come from mail that is still downloading. The index is a separate encrypted file, `search.idx`, next to the database; it is rebuilt if it is missing or stale. With 100,000 synthetic emails, the latest tests of each kind of search meet the 2 ms goal (p95), but the first search of a kind after the index loads can be slower; the measured numbers are in `docs/speed.md`.
- Fast: with 20,000 made-up emails the inbox shows in about 17 ms and scrolling takes 1 to 2 ms. These numbers are from `docs/speed.md`. They were measured on made-up mail, not yet on a real account.
- Search uses less memory than it did: with 100,000 synthetic (made-up) emails, the index holds 112 MB once loaded, down from 447 MB, and peaks at 178 MB during the first build, down from 576 MB. Some index updates and searches got slower in exchange.
  [`docs/speed.md`](docs/speed.md#search-memory-before-and-after-2026-12-26) has the full numbers, the missed speed limits and a [diagram of how data moves through the app](docs/speed.md#where-the-data-goes).

## Not there yet

- There is no release to download yet: you build it from source.
- It does not start at login, so notifications only run after you have opened and closed tgm once since the computer started.

## Install

There is no release yet, so you build tgm from source. Prebuilt downloads for Linux, Mac and Windows will come with the first release.

You need Rust 1.89 or newer (from <https://rustup.rs>). Linux also needs a C compiler and Perl. On Windows you need the Visual Studio C++ build tools and Perl (Strawberry Perl works), because the database library builds its own OpenSSL.

```bash
git clone https://github.com/shahmerrkhan/terminal-gmail
cd terminal-gmail
cargo install --path . --locked
```

This puts `tgm` in `~/.cargo/bin` (on Windows, `%USERPROFILE%\.cargo\bin`). The Rust installer normally adds that folder to your PATH. Open a new terminal and type `tgm`.

The package, the keyring name and the data folder keep the name `terminal-gmail`. Only the command is `tgm`.

The name `tgm` is also used by an unrelated crate on crates.io (a template-repository tool). This project is not published there, so nothing clashes, but if you already have that tool installed, `cargo install` will refuse to overwrite `~/.cargo/bin/tgm` unless you add `--force`.

Use **Windows Terminal** if you can. The old console window works, but the mouse may behave differently.

## Get a Gmail app password

tgm logs in with an app password, not your normal Gmail password. An app password is a 16 letter code that works for one app only, and you can delete it at any time.

1. Turn on 2-Step Verification for your Google account if it is not on yet: <https://myaccount.google.com/security>.
2. Open <https://myaccount.google.com/apppasswords>, give the app a name such as "tgm" and press Create.
3. Google shows 16 letters. Copy them. You will not see them again.
4. Make sure IMAP is on in Gmail's settings (Settings, See all settings, Forwarding and POP/IMAP).

If you do not see "App passwords", the usual reasons are that 2-Step Verification is off, or that your account is a work or school account whose administrator turned it off. The setup screen explains this too (press `h`).

## First start

Type `tgm`. The first time, a setup screen guides you. Nothing is saved until the login works, and `Ctrl-C` leaves with "Nothing was saved". Esc goes back a step.

1. **Welcome.**
2. **Your Gmail address.**
3. **Make an app password.** See "Get a Gmail app password" above. Press `h` on that page if you cannot see "App passwords".
4. **Type the app password.** Nothing you type is shown. Pasting works, spaces do not matter.
5. **Passphrase lock (optional).** Ask for a passphrase every time tgm opens? Recommended on a shared computer. See "Passphrase lock" below.
6. **Login check.** If Gmail refuses the password you are asked for the password again; the address stays filled in.

Then a loading page shows the newest mail being saved. When about 200 conversations are readable, a short welcome page waits for Enter (it never closes by itself) and your inbox opens. **The rest of your mail keeps downloading** after that, and the bottom line shows how far. On the loading page, `b` keeps downloading in the background and closes the window (see "Download with the window closed").

The screen needs a window of at least 80 x 24; if it is smaller the setup says so. Without a terminal (a pipe or a script) the old plain-text questions are used.

An app password works only for this kind of app, and you can delete it any time on the same Google page. **Never put the app password anywhere except this prompt.** Do not send it to anyone, and do not paste it into a chat, an issue or a bug report.

Your mail is kept in an encrypted database on your computer. The first download of a large mailbox takes a while, because Gmail limits how much can be downloaded per day. tgm stops at the limit, tells you when it will carry on, and carries on by itself. It downloads the newest mail first (newest to arrive, so mail that was imported later can appear near the top).

Press `?` inside the app to see the keys. Press `q` to quit. You can also click with the mouse, in terminals that support it.

## Keys

Press `?` in the app for the full list. The main ones:

| Where | Key | What it does |
|---|---|---|
| List | `j` `k` | Next, previous conversation |
| List | `Enter` | Open the conversation |
| List | `/` | Search (`Enter` goes to the results, `Esc` closes) |
| List | `Tab`, `Shift-Tab` | Next, previous tab |
| List | `h` | Go to the sidebar (`l` there goes back) |
| List | `f` | Focus view (`Esc` goes back to the Inbox) |
| List or conversation | `e` `#` `!` | Archive, trash, report spam |
| List or conversation | `s` `l` | Star, change labels |
| List or conversation | `I` `U` | Mark read, unread (Shift) |
| List or conversation | `z` `m` | Undo, restore from Trash |
| List or conversation | `C` `R` `A` `F` `O` | Write, reply, reply all, forward, Drafts and Outbox |
| Conversation | `n` `p` | Next, previous message |
| Conversation | `o` | Open or close a message |
| Conversation | `a` and a number | Open an attachment |
| Conversation | `w` | Open in Gmail |
| Conversation | `u` or `Esc` | Back to the list |
| Anywhere | `S` | Settings (Shift-s) |
| Anywhere | `r`, `?`, `q` | Connect now, help, quit |

## Settings

Press `S` (Shift-s) in the inbox.

- **App password:** shown as `************`. `v` shows it for 15 seconds (it is hidden again when you leave the page). With a passphrase lock, it asks for the passphrase first; without one, it shows a line that anyone looking at your screen can read it. `p` types a new one; it is tested with Gmail before it replaces the saved one. It is never copied to the clipboard.
- **Passphrase lock:** turn it on (`l`), change it (`c`) or remove it (`x`). `w` shows the passphrase for this session.
- **Background download:** its status; `s` starts it (this closes the window, because only one program writes to your mail), `t` stops it.
- **Where your data is:** the folder to back up or delete.
- **Focus view:** `f` opens your focus rules.

If the background download stopped for a reason you can fix, a line above the list says so (for example "Gmail refused the saved login") and `A` opens a small box with the fix: a new app password (tested first) or a restart.

### Passphrase lock

With the lock on, the key to your database is made from your passphrase, so even someone who has your computer login cannot open your mail, and your app password is stored only inside the encrypted database (not in the keyring). tgm asks for the passphrase every time it opens (three tries, then it ends and changes nothing). A small file `key.mode` in your data folder says whether the lock is on; installs from before the lock have no such file and work as they did.

- Turning it on, changing it and removing it copy the database under the new key, check the copy, and only then swap it in. The old file is kept until the next successful open. It needs free disk space about the size of your database, and it stops with a message if a background download is running (`tgm background stop` first).
- **If you forget the passphrase, your saved mail cannot be opened again (it can be downloaded again).** After three wrong tries tgm offers "start again": type `delete` and it deletes only the copy on this computer (nothing in Gmail changes). Downloading again counts against Gmail's daily limit.
- On a computer with no keyring, a passphrase is required and the lock cannot be removed.
- **On Windows**, file permissions are not enforced as on Linux and Mac, so `key.mode` (which holds one word, `keyring` or `passphrase`, never a secret) relies on your Windows account's own protection of your user folder.

### The system keyring

tgm keeps the key to your database (and your app password) in your system's keyring (unless you turned on the passphrase lock, which replaces the keyring for both):

- **Mac:** the Keychain. Because the program is not signed, macOS may ask for permission again after you install a new version. Choose to allow it.
- **Windows:** Credential Manager. No prompt.
- **Linux:** the Secret Service (GNOME Keyring or KWallet). If there is none running, for example on a bare server, tgm says so and asks for a **passphrase** each time it starts. If you forget that passphrase, the saved mail cannot be opened again (it can be downloaded again).

## Focus view

The focus view shows only the inbox mail that matters while you code, newest first. Press `f` on the list, or pick **Focus** under Inbox in the sidebar. When you select a conversation, the bottom line says why it is there. There is no AI model, and nothing about your rules or habits leaves your computer.

It looks at inbox mail from every tab. A conversation shows if any of its inbox emails shows. Archived mail leaves the view. Right after tgm starts, the view may show a percentage while it reads your mail.

### Your rules

Press `S`, then `f`.

| Key | What it does |
|---|---|
| `a` | Add an address |
| `s` | Add a word set |
| `Enter` | Edit the selected rule, or save what you typed |
| `d` or `Delete` | Remove the selected rule (press it again to confirm) |
| `j` `k` | Next, previous rule |
| `Tab`, `Shift-Tab` | Next, previous field of a set |
| `Esc` | Cancel, or go back to Settings |

- **Address:** mail from it always shows, whatever your habits or blocked words say.
- **Word set:** all of its words must be in the same email, and any one matching set is enough. **Words** and **But not** take a comma between items. **Only from** limits the set to one address. **But not** stops only its own set. If a set's words and its **But not** word are both in an email, that set does not count and your habits decide. If they say nothing, the mail shows.

A word matches a whole word in the subject, the sender's name or the text. Capitals, accents and punctuation do not matter. An item with several words, such as `run failed`, must appear in that order. Addresses are compared with the real sender address, not the display name. A forged sender would pass too.

### What tgm learns

Your rules come first. For other mail, tgm looks at what you did with mail from that sender. The first line that fits wins:

- You replied to them, they answered an email of yours, or you starred their mail: it shows. After 60 days, mail you put away unopened can outweigh this.
- At least 3 of their emails were put away unopened, and you opened less than half: it is hidden.
- You opened at least half, out of 3 or more: it shows.
- You never opened, answered or starred anything of theirs: it is hidden. This does not apply if all the words of one of your sets are in the email.
- Still not clear: the words in the subject decide. If they do not, it shows.

"Put away" means you archived or deleted it in tgm, or you saw it unread in a list on 3 different days and never opened it. A look counts after the row is on screen for 2 seconds while you are using the keyboard or mouse. An email you open once counts as opened. So does mail you read on another device. Marking it read with `I` does not. Archiving or deleting on your phone is not counted. Recent mail counts for more than old mail. Replies, stars and read mail you already have count from the start.

A word set that matches beats these habits. It does not beat a spam report.

### Spam

**Reporting spam (`!`) hides everyone who wrote in that conversation, not only the spammer.** This is on purpose. It applies even when a word set matches, and it does not wear off. To bring someone back, add their address with `a`. `z` also takes a report back, but only right away, before it is sent to Gmail. Marking a mail as not spam on the Gmail website does not undo it here.

**Upgrading:** the first start with the focus view upgrades your database. Older versions of tgm cannot open it afterwards, so back up your data folder first.

## Writing mail

Keys on the list or in a conversation: `C` writes a new message, `R` replies, `A` replies to everyone, `F` forwards (the original's files go along). `O` opens **Drafts and Outbox**.

In the writing screen: `Tab` moves between the fields, `Ctrl-S` sends, `Esc` saves and closes, `Ctrl-O` attaches a file (a small folder browser; `.` shows hidden files), `Ctrl-U` removes the last file, `Ctrl-D` deletes the draft.

- **A draft is never lost.** Every key you type is saved in the encrypted database before the next one is read. Closing the terminal, `Ctrl-C` or a power cut loses at most the key you were pressing. A deleted draft is kept for 14 days under `O`.
- **Undo.** After you send, tgm waits 10 seconds. Press `u` (or `O`, then `u`) to take it back as a draft.
- **Offline.** Sending without internet just waits. If you quit with mail waiting, a hidden copy of tgm sends it when you are online and then stops (not with a passphrase: then it goes out next time you open tgm).
- **Old mail is not sent by surprise.** A message that has waited more than an hour is **held**: nothing goes out until you press `s` for "send now", `x` to delete it or `e` to edit it.
- **If tgm cannot tell whether a message went out** (the connection dropped while it was being sent), it asks Gmail by the message's own number. If Gmail does not show it, tgm says "Possibly sent": check Gmail's Sent folder, then choose "mark as sent", "send again" (this may make a duplicate) or "edit". It never sends it again by itself.
- **Plain text only.** Messages are sent as plain text.
- **Bcc** addresses are only used to deliver the message; they are never written into the message itself.
- Drafts stay on your computer. They are not saved to Gmail's Drafts folder and do not show on your phone.

## Notifications

When you close tgm (with `q`, with `b` on the loading page, or by closing the terminal), a hidden copy of it stays and checks for new mail. New mail that lands in the [Focus view](#focus-view) shows as a desktop popup with the sender and the subject. Several at once, for example after the computer slept, show as one "N new emails" popup. Other mail shows nothing.

- Popups only come while tgm is closed. Opening tgm stops the hidden copy first.
- `tgm background stop` turns it off until you next open and close tgm. `tgm background status` says what it is doing.
- It does not start at login. After a restart, nothing checks until you have opened and closed tgm once.
- Mail that was already saved when you closed tgm gets no popup.
- With a passphrase lock, the passphrase is handed to the hidden copy through a private pipe. The copy can then run for days: another program running as you could read its memory on Mac and Windows. On Linux it is closed to other programs and writes no core dump.
- It downloads new mail all day, within the same daily limit as the window.
- If Gmail refuses the login, you get one "stopped checking" popup and it ends.
- While it runs, `tgm watch` and `tgm import --apply` are refused. Stop it first.
- **Linux** needs a notification service (every common desktop has one; a bare window manager may not).
- **Mac:** popups come from "Script Editor", which may need permission in System Settings, Notifications. Sender and subject are visible in the process list for the moment the popup is sent.
- **Windows:** popups come from "Windows PowerShell". Some terminals end the hidden copy when they close. Stop it before replacing `tgm.exe` with a newer one.

## Download with the window closed

A big mailbox takes days to download, because Gmail only lets about 2,000 MB through per day. You do not have to keep a tgm window open for that. Run:

```
tgm background start
```

A hidden copy of tgm keeps downloading into the same encrypted mail, with the same daily limit and the same rules as the window: it waits when the limit is reached, carries on by itself, and ends by itself when the first download is complete. You can close the terminal.

| Command | What it does |
|---|---|
| `tgm background start` | Starts it. It tells you if something is wrong (for example the app password) before you close the window. |
| `tgm background status` | Says what it is doing: how many emails are saved, or when it carries on. |
| `tgm background stop` | Ends it after its current batch. The next `start` carries on where it left off. |

Good to know:

- **Closing the terminal does not end it. `tgm background stop` does.** Logging out, shutting down or restarting the computer does end it (it does not start by itself again): run `start` again and it carries on.
- **Open `tgm` while it runs** and the window says so: it shows what is saved so far, and your changes (read, archive, trash) are saved and go out after the download ends. Only one program writes to your mail at a time. To use the window fully, run `tgm background stop` first.
- **With a system keyring** (Mac, Windows, most Linux desktops) it needs nothing from you. **Without one** (for example a bare Linux server), `start` asks for your passphrase once, hidden, and hands it to the hidden copy through a private pipe. The passphrase never goes in the command line, an environment variable, a file or the log. It stays in the memory of the hidden copy until that copy ends, which can be days: the same as an open window today. It is never kept on disk. After it ends, the next `start` asks again.
- It is not a service: it is not started after a login or a restart. A copy started by `start` shows no popups and ends when the download is complete. Closing the window replaces it with the one that does (see "Notifications").
- If Gmail refuses the saved login, or the disk is full, it ends and `tgm background status` says why. It does not try again by itself in those cases. If the connection drops or the computer sleeps, it reconnects by itself, waiting a little longer each time.
- **On Windows**, file permissions are not enforced the way they are on Linux and Mac: the small status files and the log rely on your Windows account's own protection of your user folder (the same as the attachment copies below). Also, some terminals and remote logins (Windows Terminal, ssh) can end the hidden copy when they close; if so, run `start` again.

## Import a Google Takeout export

If you already have an export of your mail from <https://takeout.google.com> (an `.mbox` file), tgm can load the mail from that file instead of downloading it. Run tgm once and log in first.

```bash
tgm import path/to/mail.mbox           # compare with your Gmail: prints counts, saves no mail
tgm import path/to/mail.mbox --apply   # also save the mail that matches exactly
```

Both read header lines from Gmail, which counts against the daily limit, and neither marks anything read. Before `--apply`, stop any running download (`tgm background stop`) and close the tgm window. Mail that does not match is downloaded normally later.

## Where your files are

| | Place |
|---|---|
| Linux | `~/.local/share/terminal-gmail/` |
| Mac | `~/Library/Application Support/terminal-gmail/` |
| Windows | `%LOCALAPPDATA%\terminal-gmail\data\` |

There you find the encrypted database, a log file (`terminal-gmail.log`) and, once a hidden copy has run, two tiny status files (`background.status`, `background.stop`) that hold only a word, a process number and counts. The log holds errors, counts and internal numbers, never the text of your mail. If you ask for help, send only the log, and look through it first.

When you open an attachment, a plain copy is written to a private folder so your other app can read it. It is removed when you quit tgm (and cleaned at the next start if tgm was killed). On Linux the folder is in your runtime folder (`/run/user/<number>/terminal-gmail`) when there is one; otherwise, and on Mac and Windows, it is a folder called `open-tmp` inside the folder above.

**On Windows this protection is weaker than on Linux and Mac.** Linux and Mac can limit a folder to your own user and tgm checks that. Windows has no such setting that tgm can check, so it relies on your Windows account's own protection of your user folder. Anyone who can use your Windows account can read an opened attachment while it is open. Also, if another app still has an opened copy open when tgm quits, Windows may refuse to delete it. tgm does not crash: it writes a note to the log (no names) and tries again at the next start.

## Remove everything

1. Run `tgm background stop`, so no hidden copy is left checking for mail. Then delete the `tgm` program: `cargo uninstall terminal-gmail` (or delete the file yourself).
2. Delete the data folder from the table above.
3. Delete the keyring entry named `terminal-gmail`: Keychain Access on Mac, Credential Manager on Windows, "Passwords and Keys" or KWallet on Linux.
4. Delete the app password on <https://myaccount.google.com/apppasswords>.

## When something goes wrong

- **"command not found" or "not recognized":** the program is not on your PATH. Add `~/.cargo/bin` (Windows: `%USERPROFILE%\.cargo\bin`) to your PATH, or run it by its full path.
- **"must run in the foreground":** start `tgm` in its own terminal window, not with `&` or in the background.
- **A message that another tgm is using the mailbox:** only one tgm writes to your mail at a time. Close the other window, or wait.
- **The screen looks broken or the mouse does nothing:** try a newer terminal (Windows Terminal, iTerm2, or your Linux desktop's own terminal). The keyboard always works.
- **The terminal is left in a strange state after a crash:** type `reset` and press Enter (Mac and Linux), or close the window.
- **The log file:** see "Where your files are". It holds no mail text.
- **Wrong password or Gmail refuses to log in:** make a new app password (see "Get a Gmail app password"). IMAP must be allowed on your account.

## Feedback and contributing

Feedback and contributions are welcome. To report a problem or ask for something, open an issue: <https://github.com/shahmerrkhan/terminal-gmail/issues>. Say what you did, what you expected and what happened. If you attach the log file, read it first (see "Where your files are"). **Never paste your app password, and never paste the text of your mail, into an issue.**

Pull requests are welcome. For a big change, open an issue first so we can talk about it.

Tests use a fake mail server and never touch a real mailbox:

```bash
cargo test
```

Some tests (the attachment and signal tests) run on Linux and Mac only.

## Licence

MIT or Apache-2.0, at your choice. See `LICENSE-MIT` and `LICENSE-APACHE`.
