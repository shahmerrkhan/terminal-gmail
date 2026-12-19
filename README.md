# tmail

A full-screen Gmail app for the terminal, written in Rust. For checking mail while coding without opening a browser. You start it by typing `tmail`.

> **Early test version (0.1.0).** You can read mail, but you cannot send or reply yet, and it has not been fully tested on real Gmail. The guided way to connect your Gmail account is a later piece of work: for now the first start asks for a Gmail app password in a few plain steps (see "First start" below). Use a throwaway Gmail account while it is this young.

## What works today

- Connects over IMAP with a Gmail app password
- Keeps mail in an encrypted database on your computer, with the key in your system keyring
- Imports a Google Takeout export
- Keeps up to date (it listens for changes from Gmail)
- Stays within Gmail's daily download limit and carries on later
- Inbox with tabs, a sidebar and labels
- Reads whole conversations, and shows a link's real address before opening it
- Opens attachments in your usual app (only safe file types)
- Reports spam, and has a Trash view where you can restore mail

## Not built yet

- Sending and replying
- Instant offline search
- A guided way to connect Gmail
- A focus view for coding, with your own rules
- Keeping mail up to date while the app is closed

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

Type `tmail`. The first time, it shows a short guide:

1. Turn on 2-Step Verification for your Google account, if it is not on.
2. Open <https://myaccount.google.com/apppasswords> and make a new app password. Google shows 16 letters.
3. Type or paste them into tmail. Nothing you type is shown.

An app password works only for this kind of app, and you can delete it any time on the same Google page. **Never put the app password anywhere except this prompt.** Do not send it to anyone, and do not paste it into a chat, an issue or a bug report.

Your mail is then downloaded and kept in an encrypted database on your computer. The first download of a large mailbox takes a while, because Gmail limits how much can be downloaded per day. tmail stops at the limit, tells you when it will carry on, and carries on by itself.

Press `?` inside the app to see the keys. Press `q` to quit. You can also click with the mouse, in terminals that support it.

### The system keyring

tmail keeps the key to your database (and your app password) in your system's keyring:

- **Mac:** the Keychain. Because the program is not signed, macOS may ask for permission again after you install a new version. Choose to allow it.
- **Windows:** Credential Manager. No prompt.
- **Linux:** the Secret Service (GNOME Keyring or KWallet). If there is none running, for example on a bare server, tmail says so and asks for a **passphrase** each time it starts. If you forget that passphrase, the saved mail cannot be opened again (it can be downloaded again).

## Where your files are

| | Place |
|---|---|
| Linux | `~/.local/share/terminal-gmail/` |
| Mac | `~/Library/Application Support/terminal-gmail/` |
| Windows | `%LOCALAPPDATA%\terminal-gmail\data\` |

There you find the encrypted database and a log file (`terminal-gmail.log`). The log holds errors, counts and internal numbers, never the text of your mail. If you ask for help, send only the log, and look through it first.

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
