//! Mail text turned into search words: lowercase, no accents, split on
//! anything that is not a letter or digit. Pure text in, words out; nothing
//! here reads the store or logs, and no text is ever printed.

use crate::render;
use icu_normalizer::DecomposingNormalizer;

/// The most of one body (text or HTML) that is read, in bytes.
pub const MAX_BODY: usize = 1_000_000;

/// The words of one mail body. The plain text is used; when it is empty and
/// there is HTML, the readable form of the HTML is used instead.
pub fn body_words(text: &str, html: &str) -> Vec<String> {
    if !text.is_empty() {
        return words(text);
    }
    if html.is_empty() {
        return Vec::new();
    }
    let doc = render::html_to_doc(cap(html));
    let readable = doc
        .paras
        .iter()
        .map(|para| para.iter().map(|p| p.text.as_str()).collect::<String>())
        .collect::<Vec<_>>()
        .join("\n");
    words(&readable)
}

/// The words of any text (a subject, a sender, a body), after the size cap.
pub fn words(text: &str) -> Vec<String> {
    let folded = fold(cap(text));
    let mut out = Vec::new();
    let mut word = String::new();
    for c in folded.chars() {
        // Control characters, spaces, punctuation, emoji and invisible
        // characters are all "not a letter": they end a word.
        if c.is_alphanumeric() {
            word.push(c);
        } else if !word.is_empty() {
            out.push(std::mem::take(&mut word));
        }
    }
    if !word.is_empty() {
        out.push(word);
    }
    out
}

/// Lowercase text without accents. Plain ASCII has no accents and lowercases
/// one letter to one letter, so it skips the slow path.
fn fold(text: &str) -> String {
    if text.is_ascii() {
        return text.to_ascii_lowercase();
    }
    fold_full(text)
}

/// `fold` for any text.
fn fold_full(text: &str) -> String {
    let nfd = DecomposingNormalizer::new_nfd();
    let mut out = String::with_capacity(text.len());
    for c in nfd.normalize_iter(text.chars()) {
        if is_accent(c) {
            continue;
        }
        out.extend(c.to_lowercase());
    }
    // Lowercasing can compose nothing new that matters here, but a few
    // letters (such as capital I with dot) gain an accent when lowercased.
    if out.chars().any(is_accent) {
        out.retain(|c| !is_accent(c));
    }
    out
}

/// A combining accent mark.
fn is_accent(c: char) -> bool {
    matches!(c, '\u{0300}'..='\u{036F}' | '\u{1AB0}'..='\u{1AFF}' | '\u{1DC0}'..='\u{1DFF}' | '\u{20D0}'..='\u{20FF}' | '\u{FE20}'..='\u{FE2F}')
}

/// At most [`MAX_BODY`] bytes, cut at a character boundary.
fn cap(text: &str) -> &str {
    if text.len() <= MAX_BODY {
        return text;
    }
    let mut at = MAX_BODY;
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    &text[..at]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn w(text: &str) -> Vec<String> {
        words(text)
    }

    #[test]
    fn the_ascii_shortcut_folds_like_the_full_path() {
        let every: String = (0u8..128).map(char::from).collect();
        assert_eq!(fold(&every), fold_full(&every));
        let mut n: u64 = 1;
        for _ in 0..500 {
            let text: String = (0..60)
                .map(|_| {
                    n = n.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1);
                    char::from(((n >> 40) % 128) as u8)
                })
                .collect();
            assert_eq!(fold(&text), fold_full(&text));
            assert_eq!(words(&text), words_of(&fold_full(&text)));
        }
    }

    /// The splitting step of `words`, for text that is already folded.
    fn words_of(folded: &str) -> Vec<String> {
        folded
            .split(|c: char| !c.is_alphanumeric())
            .filter(|w| !w.is_empty())
            .map(str::to_string)
            .collect()
    }

    #[test]
    fn lowercases_and_splits() {
        assert_eq!(
            w("Hello, World! 2024-invoice"),
            ["hello", "world", "2024", "invoice"]
        );
    }

    #[test]
    fn strips_accents() {
        assert_eq!(
            w("Café Zürich naïve Ångström"),
            ["cafe", "zurich", "naive", "angstrom"]
        );
        // Already decomposed gives the same words.
        assert_eq!(w("Cafe\u{0301}"), ["cafe"]);
    }

    #[test]
    fn control_characters_end_words() {
        assert_eq!(
            w("a\x1b[2Jb\u{0}c\u{202E}d\u{200B}e"),
            ["a", "2jb", "c", "d", "e"]
        );
    }

    #[test]
    fn urdu_and_emoji_do_not_crash() {
        assert_eq!(w("اسلام علیکم 😀 日本語"), ["اسلام", "علیکم", "日本語"]);
        assert!(w("😀🎉📦").is_empty());
        assert!(w("\u{1F468}\u{200D}\u{1F469}").is_empty());
    }

    #[test]
    fn body_is_capped() {
        let big = "word ".repeat(MAX_BODY);
        let got = w(&big);
        assert_eq!(got.len(), MAX_BODY / 5);
        // A cut inside a multi-byte character does not panic.
        let wide = "é".repeat(MAX_BODY);
        assert_eq!(w(&wide).len(), 1);
    }

    #[test]
    fn html_is_used_only_when_text_is_empty() {
        let html = "<p>Hello <b>World</b></p><script>secret()</script>";
        assert_eq!(body_words("", html), ["hello", "world"]);
        assert_eq!(body_words("plain only", html), ["plain", "only"]);
        assert!(body_words("", "").is_empty());
    }

    #[test]
    fn odd_html_stays_bounded() {
        let deep = "<div>".repeat(50_000) + "text";
        let huge = format!("<p>{}</p>", "x ".repeat(MAX_BODY));
        assert!(body_words("", &deep).len() <= MAX_BODY);
        assert!(body_words("", &huge).len() <= MAX_BODY);
        assert!(body_words("", "<<<>>><a href=\"").len() <= 4);
    }
}
