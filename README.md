# terminal-gmail

A full-screen Gmail client for the terminal, written in Rust. For checking mail while coding without opening a browser.

> Work in progress. You can't send or reply yet, and it hasn't been fully tested on real Gmail.

## What works

- Connects over IMAP with a Gmail app password
- Stores mail in an encrypted local database, with the key in your system keyring
- Imports a Google Takeout export
- Syncs new changes, using IMAP IDLE for live updates
- Stays within a daily download budget and resumes later
- Inbox with tabs, sidebar and labels
- Reads full conversations, and shows a link's real address before opening it

## Planned

- Instant offline search
- Replying and sending, without ever losing a draft
- A focus view for coding, with your own rules
- Trash view with restore

## Build

You need Linux, Rust and a system keyring.

```bash
git clone https://github.com/shahmerrkhan/terminal-gmail
cd terminal-gmail
cargo build --release
```
