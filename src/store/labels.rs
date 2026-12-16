//! Gmail labels and inbox tabs in the database (step 10).
//!
//! A label is stored under its **raw name**: what Gmail sends, with only
//! IMAP's quoting removed, so `LIST` and `X-GM-LABELS` give the same text.
//! Non-English names stay in IMAP's modified UTF-7 and are decoded only to be
//! shown ([`display_name`]). Label names are mail data: never log them.

use std::collections::HashMap;

use rusqlite::{Connection, Transaction, TransactionBehavior, functions::FunctionFlags, params};

use super::{Store, StoreError};

/// An inbox tab. The number is what is stored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum Category {
    /// Whatever no other tab claims.
    #[default]
    Primary,
    Promotions,
    Social,
    Updates,
    Forums,
}

impl Category {
    /// In the order the tabs are shown.
    pub const ALL: [Category; 5] = [
        Self::Primary,
        Self::Promotions,
        Self::Social,
        Self::Updates,
        Self::Forums,
    ];

    pub(crate) fn number(self) -> i64 {
        match self {
            Self::Primary => 0,
            Self::Promotions => 1,
            Self::Social => 2,
            Self::Updates => 3,
            Self::Forums => 4,
        }
    }

    fn from_number(n: i64) -> Self {
        Self::ALL
            .into_iter()
            .find(|c| c.number() == n)
            .unwrap_or_default()
    }

    pub fn title(self) -> &'static str {
        match self {
            Self::Primary => "Primary",
            Self::Promotions => "Promotions",
            Self::Social => "Social",
            Self::Updates => "Updates",
            Self::Forums => "Forums",
        }
    }
}

/// One user label from `LIST`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Label {
    /// The raw name (see the module notes).
    pub name: String,
    /// What separates the levels of a nested name; empty if none.
    pub delimiter: String,
    /// False for a parent that only holds other labels (`\Noselect`).
    pub selectable: bool,
}

/// Labels Gmail puts on messages for itself. They are not the user's.
const SYSTEM_LABELS: [&str; 8] = [
    "\\Inbox",
    "\\Sent",
    "\\Important",
    "\\Starred",
    "\\Draft",
    "\\Drafts",
    "\\Trash",
    "\\Spam",
];

/// Removes IMAP quoting escapes (`\\` and `\"`). The parser leaves them in.
pub fn unescape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\'
            && let Some(&next @ ('\\' | '"')) = chars.peek()
        {
            out.push(next);
            chars.next();
        } else {
            out.push(c);
        }
    }
    out
}

/// One `&...-` run of modified UTF-7: base64 (with `,` for `/`) of UTF-16.
fn decode_run(run: &str) -> Option<String> {
    let mut units = Vec::new();
    let (mut bits, mut have) = (0u32, 0u32);
    for b in run.bytes() {
        let value = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b',' => 63,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        have += 6;
        if have >= 16 {
            have -= 16;
            units.push((bits >> have) as u16);
            bits &= (1 << have) - 1;
        }
    }
    if units.is_empty() || have >= 6 || bits != 0 {
        return None;
    }
    String::from_utf16(&units).ok()
}

/// IMAP's modified UTF-7 (RFC 3501 5.1.3). Anything that is not valid is kept
/// as it is.
pub fn decode_utf7(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find('&') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let Some(end) = rest.find('-') else {
            out.push('&');
            break;
        };
        let run = &rest[..end];
        match decode_run(run) {
            _ if run.is_empty() => out.push('&'),
            Some(decoded) => out.push_str(&decoded),
            None => {
                out.push('&');
                out.push_str(run);
                out.push('-');
            }
        }
        rest = &rest[end + 1..];
    }
    out.push_str(rest);
    out
}

/// A raw name as it is shown.
pub fn display_name(raw: &str) -> String {
    decode_utf7(raw)
        .chars()
        .filter(|c| !c.is_control())
        .collect()
}

/// The user's labels in a stored label list (one per line), as raw names in a
/// JSON array, for the triggers.
fn user_labels_json(stored: &str) -> String {
    let mut out = String::from("[");
    for line in stored.split('\n') {
        let name = unescape(line);
        if name.is_empty() || SYSTEM_LABELS.iter().any(|s| s.eq_ignore_ascii_case(&name)) {
            continue;
        }
        if out.len() > 1 {
            out.push(',');
        }
        out.push('"');
        for c in name.chars() {
            match c {
                '"' | '\\' => {
                    out.push('\\');
                    out.push(c);
                }
                c if c < ' ' => out.push_str(&format!("\\u{:04x}", u32::from(c))),
                c => out.push(c),
            }
        }
        out.push('"');
    }
    out.push(']');
    out
}

/// A stored label list with the waiting changes on top (step 14). `add` and
/// `remove` hold raw names, one per line.
pub(crate) fn shown_labels(stored: &str, add: &str, remove: &str) -> String {
    if add.is_empty() && remove.is_empty() {
        return stored.to_string();
    }
    let mut kept: Vec<String> = stored
        .split('\n')
        .filter(|line| !line.is_empty())
        .filter(|line| !remove.split('\n').any(|name| name == unescape(line)))
        .map(str::to_string)
        .collect();
    for name in add.split('\n').filter(|name| !name.is_empty()) {
        if !kept.iter().any(|line| unescape(line) == name) {
            // Escaped like Gmail's own, so `unescape` gives the name back.
            kept.push(name.replace('\\', "\\\\").replace('"', "\\\""));
        }
    }
    kept.join("\n")
}

/// Registers `tg_labels` and `tg_shown_labels`, which the triggers of
/// migrations 8 and 11 call.
pub(crate) fn register(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "tg_shown_labels",
        3,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_INNOCUOUS,
        |ctx| {
            let text = |n| ctx.get_raw(n).as_str_or_null();
            Ok(shown_labels(
                text(0)?.unwrap_or_default(),
                text(1)?.unwrap_or_default(),
                text(2)?.unwrap_or_default(),
            ))
        },
    )?;
    conn.create_scalar_function(
        "tg_labels",
        1,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_INNOCUOUS,
        |ctx| {
            let stored = ctx.get_raw(0).as_str_or_null()?.unwrap_or_default();
            Ok(user_labels_json(stored))
        },
    )
}

impl Store {
    /// The saved label list.
    pub fn label_list(&self, account_id: i64) -> Result<Vec<Label>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT name, delimiter, selectable FROM gmail_labels
             WHERE account_id = ?1 ORDER BY name",
        )?;
        let rows = stmt.query_map([account_id], |row| {
            Ok(Label {
                name: row.get(0)?,
                delimiter: row.get(1)?,
                selectable: row.get::<_, i64>(2)? != 0,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Whether a saved label is not in `new`: deleted or renamed on Gmail.
    pub fn labels_disappeared(&self, account_id: i64, new: &[Label]) -> Result<bool, StoreError> {
        Ok(self
            .label_list(account_id)?
            .iter()
            .any(|old| !new.iter().any(|n| n.name == old.name)))
    }

    /// Replaces the saved list. Only call this with a complete `LIST` answer.
    /// Returns whether anything changed.
    pub fn save_label_list(&self, account_id: i64, new: &[Label]) -> Result<bool, StoreError> {
        let mut sorted = new.to_vec();
        sorted.sort_by(|a, b| a.name.cmp(&b.name));
        sorted.dedup_by(|a, b| a.name == b.name);
        if sorted == self.label_list(account_id)? {
            return Ok(false);
        }
        let tx = self.conn.unchecked_transaction()?;
        tx.execute(
            "DELETE FROM gmail_labels WHERE account_id = ?1",
            [account_id],
        )?;
        for label in &sorted {
            tx.execute(
                "INSERT INTO gmail_labels (account_id, name, delimiter, selectable)
                 VALUES (?1, ?2, ?3, ?4)",
                params![account_id, label.name, label.delimiter, label.selectable],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }

    /// Writes the tab of every message: `by_uid` for those a category search
    /// named, Primary for the rest. Returns how many messages changed.
    pub fn save_categories(
        &self,
        account_id: i64,
        by_uid: &HashMap<u32, Category>,
    ) -> Result<u32, StoreError> {
        // It reads, then writes: take the write lock at once, or a write by
        // someone else in between would fail it.
        let tx = Transaction::new_unchecked(&self.conn, TransactionBehavior::Immediate)?;
        let mut changed = Vec::new();
        {
            let mut stmt = tx.prepare(
                "SELECT gm_msgid, uid, category FROM messages INDEXED BY messages_for_categories
                 WHERE account_id = ?1 AND removed_at IS NULL",
            )?;
            let mut rows = stmt.query([account_id])?;
            while let Some(row) = rows.next()? {
                let uid: Option<u32> = row.get(1)?;
                let new = uid
                    .and_then(|u| by_uid.get(&u))
                    .copied()
                    .unwrap_or_default();
                if Category::from_number(row.get(2)?) != new {
                    changed.push((row.get::<_, i64>(0)?, new));
                }
            }
            let mut update = tx.prepare(
                "UPDATE messages SET category = ?3 WHERE account_id = ?1 AND gm_msgid = ?2",
            )?;
            for (msgid, category) in &changed {
                update.execute(params![account_id, msgid, category.number()])?;
            }
        }
        tx.commit()?;
        Ok(u32::try_from(changed.len()).unwrap_or(u32::MAX))
    }

    /// The tabs that have mail, in tab order, with their conversation counts.
    pub fn tabs_with_mail(&self, account_id: i64) -> Result<Vec<(Category, usize)>, StoreError> {
        let mut stmt = self.conn.prepare_cached(
            "SELECT count(*) FROM threads
             WHERE account_id = ?1 AND in_inbox = 1 AND category = ?2",
        )?;
        let mut out = Vec::new();
        for category in Category::ALL {
            let n: i64 = stmt.query_row(params![account_id, category.number()], |r| r.get(0))?;
            if n > 0 {
                out.push((category, usize::try_from(n).unwrap_or(0)));
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_utf7_decodes_urdu_emoji_ampersand_and_nested_names() {
        assert_eq!(decode_utf7("&BicGMQYvBkg-"), "\u{627}\u{631}\u{62f}\u{648}");
        assert_eq!(decode_utf7("&2D3eAA-"), "\u{1f600}");
        assert_eq!(decode_utf7("Tom &- Jerry"), "Tom & Jerry");
        assert_eq!(decode_utf7("&-"), "&");
        assert_eq!(
            decode_utf7("Work/&BicGMQYvBkg-/a &- b"),
            "Work/\u{627}\u{631}\u{62f}\u{648}/a & b"
        );
        // `,` stands for `/` inside a run, so it never splits a nested name.
        assert_eq!(decode_utf7("&,,0-"), "\u{fffd}");
        assert_eq!(display_name("plain"), "plain");
    }

    #[test]
    fn labels_utf7_bad_input_is_kept_and_never_crashes() {
        for bad in [
            "&",
            "a & b",
            "&abc",
            "&!!!-",
            "&A-",
            "&AAAAA-",
            "&2D0-",
            "&Bic",
            "x&\u{627}-y",
        ] {
            assert_eq!(decode_utf7(bad), bad, "{bad:?}");
        }
        let alphabet = [
            '&',
            '-',
            'A',
            'z',
            '9',
            ',',
            '+',
            ' ',
            '\u{627}',
            '\u{1f600}',
        ];
        let mut seed = 7u64;
        for _ in 0..5_000 {
            let mut text = String::new();
            for _ in 0..(seed % 12) {
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                text.push(alphabet[(seed >> 33) as usize % alphabet.len()]);
            }
            seed = seed.wrapping_mul(6364136223846793005).wrapping_add(3);
            let _ = display_name(&text);
        }
    }

    #[test]
    fn labels_shown_names_have_no_control_characters() {
        // `&ABsAWw-` is ESC [ in UTF-7.
        assert_eq!(display_name("a&ABsAWw-2J\x07b"), "a[2Jb");
    }

    #[test]
    fn labels_quotes_and_backslashes_lose_only_the_quoting() {
        assert_eq!(unescape("\\\\Inbox"), "\\Inbox");
        assert_eq!(unescape("\\Inbox"), "\\Inbox");
        assert_eq!(unescape("Say \\\"hi\\\""), "Say \"hi\"");
        assert_eq!(unescape("a\\\\b"), "a\\b");
        let stored = "\\\\Inbox\n\\Sent\nSay \\\"hi\\\"\na\\\\b\n&BicGMQ-\n";
        assert_eq!(
            user_labels_json(stored),
            r#"["Say \"hi\"","a\\b","&BicGMQ-"]"#
        );
        assert_eq!(user_labels_json(""), "[]");
    }
}
