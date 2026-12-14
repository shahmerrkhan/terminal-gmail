//! The short preview line of a conversation, made from a message's stored
//! plain text (migration 7).
//!
//! Some senders put HTML into their plain-text part. HTML comments (also the
//! Outlook `<!--[if ...]>` kind) are removed and character references such as
//! `&#39;` are decoded. Tags are left as they are (step 11 renders mail
//! properly). Runs of white space and of invisible padding characters are
//! collapsed, so they cannot use up the preview. Mail text is untrusted; the
//! screen cleans it again when drawing. Nothing here logs.

use rusqlite::Connection;
use rusqlite::functions::FunctionFlags;

use crate::ui::text::is_invisible;

/// How many characters of preview are kept.
pub const PREVIEW_CHARS: usize = 300;

/// The longest `&name;` looked for, in bytes, without the `&`.
const LONGEST_NAME: usize = 32;

/// Makes `tg_preview(text)` usable in the triggers. Every connection that
/// writes messages needs it, so `migrate` registers it first.
pub fn register(conn: &Connection) -> rusqlite::Result<()> {
    conn.create_scalar_function(
        "tg_preview",
        1,
        FunctionFlags::SQLITE_UTF8
            | FunctionFlags::SQLITE_DETERMINISTIC
            | FunctionFlags::SQLITE_INNOCUOUS,
        |ctx| {
            let body = ctx.get_raw(0).as_str_or_null()?.unwrap_or_default();
            Ok(preview_text(body))
        },
    )
}

/// The first [`PREVIEW_CHARS`] readable characters of `body`. It stops reading
/// as soon as it has them, so a huge body costs no more than a short one
/// (unless it starts with a huge comment).
pub fn preview_text(body: &str) -> String {
    let mut out = String::new();
    let mut count = 0;
    let mut space = false;
    let mut rest = body;
    while count < PREVIEW_CHARS {
        let Some(first) = rest.chars().next() else {
            break;
        };
        let (c, used) = if rest.starts_with("<!--") {
            // `<!-->` is a whole comment, so the search starts at the dashes.
            // A comment with no end hides everything after it.
            let used = rest[2..].find("-->").map_or(rest.len(), |at| at + 5);
            (' ', used)
        } else if first == '&' {
            reference(rest).unwrap_or(('&', 1))
        } else {
            (first, first.len_utf8())
        };
        rest = &rest[used..];
        if c.is_whitespace() || (c.is_control() && c != '\u{0}') {
            space = count > 0;
        } else if c != '\u{0}' && !is_invisible(c) {
            if space {
                out.push(' ');
                count += 1;
                space = false;
                if count == PREVIEW_CHARS {
                    break;
                }
            }
            out.push(c);
            count += 1;
        }
    }
    out
}

/// Reads one character reference at the start of `text` (which starts with
/// `&`): the character and how many bytes it took. `None` leaves the text as
/// it is.
pub(crate) fn reference(text: &str) -> Option<(char, usize)> {
    let end = text
        .bytes()
        .take(LONGEST_NAME + 2)
        .position(|b| b == b';')?;
    let name = &text[1..end];
    let c = if let Some(number) = name.strip_prefix('#') {
        let (digits, radix) = match number.strip_prefix(['x', 'X']) {
            Some(hex) => (hex, 16),
            None => (number, 10),
        };
        if digits.is_empty() || !digits.chars().all(|d| d.is_digit(radix)) {
            return None;
        }
        // A number that is no character shows nothing.
        u32::from_str_radix(digits, radix)
            .ok()
            .and_then(char::from_u32)
            .unwrap_or('\u{0}')
    } else {
        named(name)?
    };
    Some((c, end + 1))
}

/// The names seen in mail. Others stay as written.
fn named(name: &str) -> Option<char> {
    Some(match name {
        "amp" => '&',
        "lt" => '<',
        "gt" => '>',
        "quot" => '"',
        "apos" => '\'',
        "nbsp" | "ensp" | "emsp" | "thinsp" => ' ',
        "zwnj" => '\u{200C}',
        "zwj" => '\u{200D}',
        "shy" => '\u{AD}',
        "lrm" => '\u{200E}',
        "rlm" => '\u{200F}',
        "lsquo" => '‘',
        "rsquo" => '’',
        "sbquo" => '‚',
        "ldquo" => '“',
        "rdquo" => '”',
        "bdquo" => '„',
        "laquo" => '«',
        "raquo" => '»',
        "ndash" => '–',
        "mdash" => '—',
        "hellip" => '…',
        "bull" => '•',
        "middot" => '·',
        "copy" => '©',
        "reg" => '®',
        "trade" => '™',
        "deg" => '°',
        "times" => '×',
        "divide" => '÷',
        "plusmn" => '±',
        "frac12" => '½',
        "pound" => '£',
        "euro" => '€',
        "yen" => '¥',
        "cent" => '¢',
        "sect" => '§',
        "para" => '¶',
        "larr" => '←',
        "rarr" => '→',
        "iexcl" => '¡',
        "iquest" => '¿',
        "agrave" => 'à',
        "aacute" => 'á',
        "auml" => 'ä',
        "ccedil" => 'ç',
        "egrave" => 'è',
        "eacute" => 'é',
        "iacute" => 'í',
        "ntilde" => 'ñ',
        "oacute" => 'ó',
        "ouml" => 'ö',
        "uacute" => 'ú',
        "uuml" => 'ü',
        "szlig" => 'ß',
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preview_entities_are_decoded() {
        assert_eq!(
            preview_text("We&#39;ve &amp; you&#x2019;ve &quot;won&quot;&hellip;"),
            "We've & you’ve \"won\"…"
        );
        // Decoded once, not again.
        assert_eq!(preview_text("&amp;lt; &amp;#39;"), "&lt; &#39;");
        // Not references: left as written.
        assert_eq!(
            preview_text("A & B; AT&T &unknown; &#; &#x; &"),
            "A & B; AT&T &unknown; &#; &#x; &"
        );
    }

    #[test]
    fn preview_comments_are_removed() {
        assert_eq!(
            preview_text("<!--[if !mso]><!--> Hello <!--[if false]>x<![endif]--> there"),
            "Hello there"
        );
        assert_eq!(preview_text("Hi<!--> you <!-- a\nb --> all"), "Hi you all");
        assert_eq!(preview_text("Before <!--[if false]> never ends"), "Before");
        assert_eq!(preview_text("<!--"), "");
        // An escaped comment is text the sender meant to show.
        assert_eq!(preview_text("&lt;!-- shown --&gt;"), "<!-- shown -->");
    }

    #[test]
    fn preview_padding_and_bad_numbers_do_not_use_up_the_room() {
        let body = format!(
            "<!--{}-->{}Real words",
            "c".repeat(5_000),
            "&zwnj;&nbsp;\u{34F} ".repeat(500)
        );
        assert_eq!(preview_text(&body), "Real words");
        assert_eq!(preview_text("a&#0;b&#27;c&#99999999;d"), "ab cd");
        assert_eq!(preview_text(&"é ".repeat(1_000)).chars().count(), 300);
        assert_eq!(preview_text("<b>bold</b><br>"), "<b>bold</b><br>");
    }
}
