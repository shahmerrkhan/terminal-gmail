//! Making mail text safe and the right width for the screen.
//!
//! Mail text is untrusted. Storage already removes control characters; this
//! is the second layer, applied again at draw time, and it also removes what
//! storage leaves in: characters that change the direction of text
//! (U+202A to U+202E, U+2066 to U+2069, marks U+200E, U+200F, U+061C), zero-width
//! characters, separators, tag characters and variation selectors. It keeps
//! one wide character from changing the width of everything after it:
//! emoji joined by U+200D shrink to the first emoji, skin tones are dropped,
//! flags become two letters, and a letter may carry at most two combining marks.
//! Nothing here logs or stores anything.

use unicode_segmentation::UnicodeSegmentation;
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

/// The longest text this module looks at, so a megabyte-long subject costs
/// no more than a short one.
const LOOK_AT: usize = 1_000;

/// At most this many combining marks stay on one character.
const MAX_MARKS: usize = 2;

/// Characters that show nothing or change how text around them is shown.
pub(crate) fn is_invisible(c: char) -> bool {
    matches!(c as u32,
        0x00AD
        | 0x034F
        | 0x061C
        | 0x115F | 0x1160
        | 0x17B4 | 0x17B5
        | 0x180B..=0x180F
        | 0x200B..=0x200F
        | 0x2028..=0x202E
        | 0x2060..=0x206F
        | 0x3164
        | 0xFE00..=0xFE0F
        | 0xFEFF
        | 0xFFA0
        | 0xFFF9..=0xFFFC
        | 0x1F3FB..=0x1F3FF
        | 0xE0000..=0xE007F
        | 0xE0100..=0xE01EF)
}

/// Symbols that follow a joiner in an emoji sequence (family, couple, ...).
fn is_emoji_like(c: char) -> bool {
    matches!(c as u32,
        0x2190..=0x2BFF | 0x1F000..=0x1FAFF)
}

/// A regional indicator (half of a flag) as the ASCII letter it stands for.
fn flag_letter(c: char) -> Option<char> {
    let n = c as u32;
    (0x1F1E6..=0x1F1FF)
        .contains(&n)
        .then(|| char::from_u32(u32::from(b'A') + (n - 0x1F1E6)).unwrap_or('?'))
}

/// The text with everything unsafe or disturbing for the screen removed.
/// Only the start of a very long text is looked at.
pub fn display_clean(text: &str) -> String {
    clean_up_to(text, LOOK_AT)
}

/// [`display_clean`] of the first `limit` characters, for the reader, whose
/// lines can be longer than a list row.
pub fn clean_up_to(text: &str, limit: usize) -> String {
    let mut out = String::with_capacity(text.len().min(LOOK_AT * 4));
    let mut marks = 0usize;
    let mut chars = text.chars().take(limit).peekable();
    while let Some(c) = chars.next() {
        if c == '\u{200D}' {
            // A joiner between emoji: the symbol after it is left out. Between
            // letters (Persian, Indic scripts) it only shapes them: dropped.
            if chars.peek().is_some_and(|n| is_emoji_like(*n)) {
                chars.next();
            }
            continue;
        }
        if c.is_control() || is_invisible(c) {
            continue;
        }
        let c = flag_letter(c).unwrap_or(c);
        match c.width() {
            Some(0) => {
                // Combining mark: kept only a couple of times per character.
                if marks < MAX_MARKS && !out.is_empty() {
                    out.push(c);
                    marks += 1;
                }
            }
            Some(_) => {
                marks = 0;
                out.push(c);
            }
            None => {}
        }
    }
    out
}

/// How many terminal columns the text takes. It adds up the width of each
/// character cluster, the way the screen library places them. (The width of a
/// whole string can be smaller: the Arabic lam-alef pair counts as one there.
/// The screen library gives each letter its own cell, so this does too.)
pub fn width(text: &str) -> usize {
    text.graphemes(true).map(UnicodeWidthStr::width).sum()
}

/// The text cut to at most `cols` columns, with `…` where it was cut. A wide
/// character, or a letter with its marks, is never split.
pub fn cut(text: &str, cols: usize) -> String {
    if cols == 0 {
        return String::new();
    }
    // Looking at `cols * 4 + 8` characters is enough to know if it fits.
    let limit = cols.saturating_mul(4).saturating_add(8);
    let head: String = text.chars().take(limit).collect();
    let cut_short = text.chars().nth(limit).is_some();
    if !cut_short && width(&head) <= cols {
        return head;
    }
    let mut out = String::new();
    let mut used = 0;
    for cluster in head.graphemes(true) {
        let w = UnicodeWidthStr::width(cluster);
        if used + w > cols - 1 {
            break;
        }
        out.push_str(cluster);
        used += w;
    }
    out.push('…');
    out
}

/// Runs of white space become one space; the ends are trimmed.
pub fn squeeze(text: &str) -> String {
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// What the list shows for a sender: the name, or the address if there is no
/// name, or `me` for the account's own address. A name that looks like a
/// different address (`paypal@bank.example`) is replaced by the real address.
pub fn sender_name(raw: &str, own_address: &str) -> String {
    let raw = display_clean(raw);
    let raw = raw.trim();
    if raw.is_empty() {
        return "(unknown sender)".into();
    }
    let (name, address) = match (raw.rfind('<'), raw.rfind('>')) {
        (Some(l), Some(r)) if l < r => (raw[..l].trim(), raw[l + 1..r].trim()),
        _ if raw.contains('@') => ("", raw),
        _ => (raw, ""),
    };
    let name = name
        .trim_matches(|c| c == '"' || c == '\'' || c == '\\')
        .trim();
    if !own_address.is_empty() && address.eq_ignore_ascii_case(own_address.trim()) {
        return "me".into();
    }
    let lies = name.contains('@') && !name.eq_ignore_ascii_case(address) && !address.is_empty();
    if !name.is_empty() && !lies {
        name.to_string()
    } else if !address.is_empty() {
        address.to_string()
    } else {
        "(unknown sender)".into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ui_text_removes_control_characters_and_escape_sequences() {
        assert_eq!(
            display_clean("a\x1b[2Jb\x07c\u{9b}d\r\ne\tf\0"),
            "a[2Jbcdef"
        );
        assert_eq!(display_clean("\x1b]0;pwned\x07hi"), "]0;pwnedhi");
    }

    #[test]
    fn ui_text_removes_direction_and_zero_width_characters() {
        for c in [
            '\u{202A}',
            '\u{202B}',
            '\u{202C}',
            '\u{202D}',
            '\u{202E}',
            '\u{2066}',
            '\u{2067}',
            '\u{2068}',
            '\u{2069}',
            '\u{200E}',
            '\u{200F}',
            '\u{061C}',
            '\u{200B}',
            '\u{200C}',
            '\u{200D}',
            '\u{2060}',
            '\u{FEFF}',
            '\u{2028}',
            '\u{2029}',
            '\u{00AD}',
            '\u{E0041}',
        ] {
            let text = format!("ab{c}cd");
            assert_eq!(display_clean(&text), "abcd", "U+{:04X}", c as u32);
        }
    }

    #[test]
    fn ui_text_a_reversing_subject_stays_in_order() {
        // "invoice" then a right-to-left override then "fdp.exe": shown in
        // reading order, with the override gone.
        let shown = display_clean("invoice\u{202E}fdp.exe");
        assert_eq!(shown, "invoicefdp.exe");
    }

    #[test]
    fn ui_text_joined_emoji_become_the_first_emoji() {
        let family = "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467}";
        assert_eq!(display_clean(family), "\u{1F468}");
        assert_eq!(width(&display_clean(family)), 2);
        assert_eq!(display_clean("\u{1F44B}\u{1F3FD}"), "\u{1F44B}");
        assert_eq!(display_clean("\u{2764}\u{FE0F}"), "\u{2764}");
    }

    #[test]
    fn ui_text_a_joiner_between_letters_keeps_both() {
        // Persian: the joiner only shapes the letters. No letter may vanish.
        assert_eq!(
            display_clean("\u{0645}\u{200D}\u{0646}"),
            "\u{0645}\u{0646}"
        );
    }

    #[test]
    fn ui_text_flags_become_two_letters() {
        assert_eq!(display_clean("\u{1F1F5}\u{1F1F0} hi"), "PK hi");
    }

    #[test]
    fn ui_text_combining_marks_are_capped() {
        let zalgo = format!("a{}b", "\u{0301}".repeat(50));
        let shown = display_clean(&zalgo);
        assert_eq!(shown.chars().count(), 4);
        assert_eq!(width(&shown), 2);
        // A mark with nothing before it is dropped.
        assert_eq!(display_clean("\u{0301}x"), "x");
    }

    #[test]
    fn ui_text_urdu_and_arabic_are_kept() {
        let urdu =
            "\u{0627}\u{0633}\u{0644}\u{0627}\u{0645} \u{0639}\u{0644}\u{06CC}\u{06A9}\u{0645}";
        assert_eq!(display_clean(urdu), urdu);
        let marked = "\u{0643}\u{064E}\u{062A}\u{064E}\u{0628}";
        assert_eq!(display_clean(marked), marked);
    }

    #[test]
    fn ui_text_a_huge_text_is_cut_before_work() {
        let huge = "x".repeat(2_000_000);
        assert_eq!(display_clean(&huge).chars().count(), LOOK_AT);
    }

    #[test]
    fn ui_text_widths_of_wide_characters() {
        assert_eq!(width("abc"), 3);
        assert_eq!(width("日本"), 4);
        assert_eq!(width("\u{1F600}"), 2);
        assert_eq!(width("e\u{0301}"), 1);
        // Each letter is its own cell, as the screen library places them,
        // whatever the whole-string width function says about this pair.
        assert_eq!(width("\u{0644}\u{0627}"), 2);
    }

    #[test]
    fn ui_text_cut_fits_and_never_splits_a_wide_character() {
        assert_eq!(cut("hello", 10), "hello");
        assert_eq!(cut("hello", 5), "hello");
        assert_eq!(cut("hello world", 8), "hello w…");
        assert_eq!(cut("日本語のテキスト", 7), "日本語…");
        assert_eq!(cut("日本語", 6), "日本語");
        assert_eq!(cut("日本語", 5), "日本…");
        assert_eq!(cut("abc", 0), "");
        assert_eq!(cut("abc", 1), "…");
        assert_eq!(cut("日本", 1), "…");
        for cols in 0..30 {
            for text in ["日本語のテキスト", "a😀b😀c😀d", "ab\u{0301}cd", ""] {
                assert!(width(&cut(text, cols)) <= cols, "{text} {cols}");
            }
        }
    }

    #[test]
    fn ui_text_squeeze_joins_white_space() {
        assert_eq!(squeeze("  a \n b\t\tc  "), "a b c");
        assert_eq!(squeeze("   "), "");
    }

    #[test]
    fn ui_text_sender_shows_the_name_or_the_address() {
        let own = "me@example.test";
        assert_eq!(
            sender_name("Ayesha Khan <ayesha@example.test>", own),
            "Ayesha Khan"
        );
        assert_eq!(
            sender_name("\"Khan, Ayesha\" <a@example.test>", own),
            "Khan, Ayesha"
        );
        assert_eq!(sender_name("<a@example.test>", own), "a@example.test");
        assert_eq!(sender_name("a@example.test", own), "a@example.test");
        assert_eq!(sender_name("Plain Name", own), "Plain Name");
        assert_eq!(sender_name("", own), "(unknown sender)");
        assert_eq!(sender_name("  \u{200B} ", own), "(unknown sender)");
        assert_eq!(sender_name("Me <ME@Example.test>", own), "me");
        assert_eq!(sender_name("me@example.test", own), "me");
    }

    #[test]
    fn ui_text_sender_name_that_looks_like_another_address_shows_the_real_one() {
        assert_eq!(
            sender_name("paypal@bank.example <evil@scam.example>", "me@example.test"),
            "evil@scam.example"
        );
        // Name and address the same: fine.
        assert_eq!(
            sender_name("a@example.test <a@example.test>", "me@example.test"),
            "a@example.test"
        );
    }
}
