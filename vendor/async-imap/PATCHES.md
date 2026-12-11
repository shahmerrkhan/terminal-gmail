# Patches to async-imap

This is a copy of `async-imap` 0.12.0 from crates.io, with the changes below.
Nothing here has been sent to the upstream project. Do that only with the
owner's OK.

Not copied: `README.md`, `Cargo.toml.orig`, `Cargo.lock`, `rustfmt.toml`.
`Cargo.toml` and everything under `src/` are as published, apart from the
patch below. Do not reformat these files, so the diff stays small.

## 1. `Fetch::gmail_thr_id()`

File: `src/types/fetch.rs`, added right after `gmail_msg_id()`.

```rust
pub fn gmail_thr_id(&self) -> Option<&u64>
```

Returns the `X-GM-THRID` value (Gmail's conversation ID) of a FETCH response.
It is written the same way as `gmail_msg_id()`. The parser underneath
(`imap-proto` 0.17) already reads `X-GM-THRID` into
`AttributeValue::GmailThrId`; only the accessor was missing.

## How to see the full diff

Download the published 0.12.0 and compare `src/` with this folder.

## Falling behind upstream

When a newer `async-imap` is wanted, copy it again and re-apply patch 1.
