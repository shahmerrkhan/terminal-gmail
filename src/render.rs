//! Stored mail text or HTML turned into safe lines for the reader: links,
//! wrapping and quoted history. No terminal and no database here.
//!
//! Mail is untrusted. Every line goes through `ui::text` cleaning after any
//! decoding (so `&#27;` cannot become a terminal code), link addresses are
//! parsed and written out again in plain ASCII, very large or deeply nested
//! HTML is cut down before the converter sees it, and the converter runs on
//! its own thread so that a crash in it does not end the app. Nothing here
//! logs, and nothing is downloaded.

use html2text::config::{self, ImageRenderMode};
use html2text::render::RichAnnotation;
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

use crate::store::preview::reference;
use crate::ui::text::{clean_up_to, cut, width};

/// The most lines of one message that are prepared.
pub const MAX_LINES: usize = 4_000;
/// The longest single line, in characters.
const MAX_LINE_CHARS: usize = 20_000;
/// The longest body looked at, in bytes.
const MAX_SOURCE: usize = 600_000;
/// HTML nested deeper than this is shown as simple text.
const MAX_DEPTH: usize = 120;
/// The longest address that can be opened.
const MAX_URL: usize = 8_192;
/// A link written as its own address is shortened beyond this.
const SHORT_URL: usize = 48;
/// The converter is told not to wrap; wrapping is done here.
const NO_WRAP: usize = 10_000;

/// A link that can be opened: `http`, `https` or `mailto`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Link {
    /// The address that is shown before opening, and exactly what is opened.
    pub url: String,
    /// Where it really goes: the host (`xn--` form for other alphabets), or
    /// the mail address.
    pub site: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Piece {
    pub text: String,
    /// Index into [`Doc::links`].
    pub link: Option<usize>,
}

/// One line of the message before wrapping.
pub type Para = Vec<Piece>;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Doc {
    pub paras: Vec<Para>,
    pub links: Vec<Link>,
    /// Something was too big to show in full.
    pub cut: bool,
}

/// Checks an address from a mail. `None`: it is shown as plain text only.
pub fn vet(raw: &str) -> Option<Link> {
    let raw = raw.trim();
    if raw.len() > MAX_URL {
        return None;
    }
    // The parser drops tabs and newlines and encodes other control characters;
    // what it writes out is ASCII.
    let parsed = url::Url::parse(raw).ok()?;
    let site = match parsed.scheme() {
        "http" | "https" => parsed.host_str()?.to_string(),
        "mailto" => parsed.path().to_string(),
        _ => return None,
    };
    let url = parsed.to_string();
    if site.is_empty() || url.len() > MAX_URL || !url.is_ascii() {
        return None;
    }
    if url.bytes().any(|b| b <= b' ' || b == 0x7f) {
        return None;
    }
    Some(Link { url, site })
}

/// The address cut down for the screen, always keeping the site.
pub fn short_url(link: &Link, cols: usize) -> String {
    if width(&link.url) <= cols {
        return link.url.clone();
    }
    let mail = link.url.starts_with("mailto:");
    let scheme = link.url.split(':').next().unwrap_or_default();
    let base = if mail {
        format!("mailto:{}", link.site)
    } else {
        format!("{scheme}://{}/", link.site)
    };
    let rest = link.url.len().saturating_sub(base.len());
    let room = cols.saturating_sub(width(&base));
    // The site is never cut: its end is what says where a link goes.
    if rest == 0 {
        return base;
    }
    if room < 2 {
        return format!("{base}…");
    }
    let tail = &link.url[link.url.len() - rest..];
    format!("{base}{}", cut(tail, room))
}

fn clean(text: &str) -> String {
    let text = text.replace('\t', "    ").replace('\u{a0}', " ");
    clean_up_to(&text, MAX_LINE_CHARS)
}

fn head(text: &str) -> (&str, bool) {
    if text.len() <= MAX_SOURCE {
        return (text, false);
    }
    let mut at = MAX_SOURCE;
    while !text.is_char_boundary(at) {
        at -= 1;
    }
    (&text[..at], true)
}

impl Doc {
    /// The index of a link, adding it if it is new.
    fn link(&mut self, link: Link) -> usize {
        match self.links.iter().position(|l| *l == link) {
            Some(at) => at,
            None => {
                self.links.push(link);
                self.links.len() - 1
            }
        }
    }

    /// Adds a line, unless it would be a second blank one in a row.
    fn push(&mut self, para: Para) -> bool {
        let blank = |p: &Para| p.iter().all(|piece| piece.text.trim().is_empty());
        if blank(&para) && self.paras.last().is_none_or(blank) {
            return true;
        }
        if self.paras.len() >= MAX_LINES {
            self.cut = true;
            return false;
        }
        self.paras.push(para);
        true
    }
}

/// Plain text, with the addresses in it made into links. HTML comments and
/// character references, which some senders leave in, are read too.
pub fn text_to_doc(text: &str) -> Doc {
    let (text, too_long) = head(text);
    let mut doc = Doc {
        cut: too_long,
        ..Doc::default()
    };
    for line in decode_leftovers(text).lines() {
        let line = clean(line);
        let para = autolink(&mut doc, &line);
        if !doc.push(para) {
            break;
        }
    }
    doc
}

/// Removes HTML comments and decodes `&#39;` and friends.
fn decode_leftovers(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(['&', '<']) {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        if let Some(body) = rest.strip_prefix("<!--")
            && let Some(end) = body.find("-->")
        {
            rest = &body[end + 3..];
        } else if rest.starts_with('&')
            && let Some((c, used)) = reference(rest)
        {
            out.push(c);
            rest = &rest[used..];
        } else {
            out.push_str(&rest[..1]);
            rest = &rest[1..];
        }
    }
    out.push_str(rest);
    out
}

fn autolink(doc: &mut Doc, line: &str) -> Para {
    let mut para = Para::new();
    let mut plain_from = 0;
    let mut search = 0;
    let lower = line.to_ascii_lowercase();
    while search < line.len() {
        let next = ["http://", "https://", "mailto:"]
            .iter()
            .filter_map(|start| lower[search..].find(start))
            .min();
        let Some(start) = next.map(|n| search + n) else {
            break;
        };
        let end = line[start..]
            .find(|c: char| c.is_whitespace() || matches!(c, '<' | '>' | '"'))
            .map_or(line.len(), |n| start + n);
        let url =
            line[start..end].trim_end_matches(['.', ',', ';', ':', '!', '?', ')', ']', '\'', '}']);
        search = end.max(start + 1);
        let Some(link) = vet(url) else {
            continue;
        };
        if start > plain_from {
            para.push(Piece {
                text: line[plain_from..start].to_string(),
                link: None,
            });
        }
        let text = if url.len() > SHORT_URL {
            short_url(&link, SHORT_URL)
        } else {
            url.to_string()
        };
        let link = Some(doc.link(link));
        para.push(Piece { text, link });
        plain_from = start + url.len();
    }
    if plain_from < line.len() {
        para.push(Piece {
            text: line[plain_from..].to_string(),
            link: None,
        });
    }
    para
}

/// Does a "plain text" body hold HTML?
pub fn looks_like_html(text: &str) -> bool {
    let (start, _) = head(text);
    let lower: String = start
        .chars()
        .take(4_000)
        .collect::<String>()
        .to_ascii_lowercase();
    [
        "<html", "<body", "<div", "<table", "</p>", "<br>", "<br/>", "<br />",
    ]
    .iter()
    .any(|tag| lower.contains(tag))
}

/// How deeply the tags are nested, counted roughly and only up to the limit.
fn too_deep(html: &str) -> bool {
    // Tags that need no end, or that close by themselves.
    const FLAT: [&str; 24] = [
        "area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "source",
        "track", "wbr", "p", "li", "tr", "td", "th", "dt", "dd", "option", "tbody", "thead",
        "tfoot",
    ];
    let mut depth = 0usize;
    for part in html.split('<').skip(1) {
        let closing = part.starts_with('/');
        let name: String = part
            .trim_start_matches('/')
            .chars()
            .take_while(char::is_ascii_alphanumeric)
            .take(12)
            .collect::<String>()
            .to_ascii_lowercase();
        if !name.starts_with(|c: char| c.is_ascii_alphabetic()) || FLAT.contains(&name.as_str()) {
            continue;
        }
        if closing {
            depth = depth.saturating_sub(1);
        } else if !part.split('>').next().unwrap_or_default().ends_with('/') {
            depth += 1;
            if depth > MAX_DEPTH {
                return true;
            }
        }
    }
    false
}

/// The text between the tags, for HTML the converter is not given.
fn strip_tags(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(at) = rest.find('<') {
        out.push_str(&rest[..at]);
        rest = &rest[at..];
        let lower: String = rest
            .chars()
            .take(8)
            .collect::<String>()
            .to_ascii_lowercase();
        let hidden = ["style", "script"]
            .iter()
            .find(|name| lower[1..].starts_with(**name));
        let end = match hidden {
            // Their content is not text.
            Some(name) => find_ignoring_case(rest, &format!("</{name}")),
            None => Some(0),
        };
        let Some(close) = end.and_then(|from| rest[from..].find('>').map(|n| from + n)) else {
            return out;
        };
        if ["<br", "<p", "</p", "<div", "</div", "<tr", "<li"]
            .iter()
            .any(|tag| lower.starts_with(tag))
        {
            out.push('\n');
        } else {
            out.push(' ');
        }
        rest = &rest[close + 1..];
    }
    out.push_str(rest);
    out
}

fn find_ignoring_case(text: &str, what: &str) -> Option<usize> {
    text.to_ascii_lowercase().find(&what.to_ascii_lowercase())
}

/// HTML as tidy lines. Never fails: HTML the converter cannot take is shown
/// as the text between its tags.
pub fn html_to_doc(html: &str) -> Doc {
    let (html, too_long) = head(html);
    let converted = if too_deep(html) { None } else { convert(html) };
    let mut doc = converted.unwrap_or_else(|| {
        let mut doc = text_to_doc(&strip_tags(html));
        doc.cut = true;
        doc
    });
    doc.cut |= too_long;
    doc
}

/// Runs the converter on a thread of its own, named `render` so that the
/// panic hook leaves the screen alone.
fn convert(html: &str) -> Option<Doc> {
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .name("render".into())
            .stack_size(16 * 1024 * 1024)
            .spawn_scoped(scope, || convert_here(html))
            .ok()?
            .join()
            .ok()
            .flatten()
    })
}

fn convert_here(html: &str) -> Option<Doc> {
    let lines = config::rich()
        // Layout tables are read cell after cell, not side by side.
        .raw_mode(true)
        // Leaves out what the mail hides (`display:none` and the like).
        .use_doc_css()
        .empty_img_mode(ImageRenderMode::Replace("picture"))
        .allow_width_overflow()
        .lines_from_read(html.as_bytes(), NO_WRAP)
        .ok()?;
    let mut doc = Doc::default();
    for line in lines {
        let mut para = Para::new();
        // Text of a picture that is not finished yet.
        let mut image: Option<(String, Option<usize>)> = None;
        for part in line.tagged_strings() {
            let link = part.tag.iter().rev().find_map(|a| match a {
                RichAnnotation::Link(url) => vet(url),
                _ => None,
            });
            let link = link.map(|l| doc.link(l));
            if part
                .tag
                .iter()
                .any(|a| matches!(a, RichAnnotation::Image(_)))
            {
                match &mut image {
                    Some((text, l)) if *l == link => text.push_str(&part.s),
                    _ => {
                        finish_image(&mut para, image.take());
                        image = Some((part.s.clone(), link));
                    }
                }
                continue;
            }
            finish_image(&mut para, image.take());
            add(&mut para, clean(&part.s), link);
        }
        finish_image(&mut para, image.take());
        // A line of only border or rule characters is one short rule.
        let all: String = para.iter().map(|p| p.text.as_str()).collect();
        if all.chars().count() > 20 && all.chars().all(|c| matches!(c, '─' | '-' | '═' | ' ')) {
            para = vec![Piece {
                text: "──────────".into(),
                link: None,
            }];
        }
        // A long address written out as the link's own text is shortened.
        for piece in &mut para {
            if let Some(index) = piece.link
                && piece.text.len() > SHORT_URL
                && !piece.text.contains(' ')
                && vet(&piece.text).is_some_and(|l| l == doc.links[index])
            {
                piece.text = short_url(&doc.links[index], SHORT_URL);
            }
        }
        if !doc.push(para) {
            break;
        }
    }
    Some(doc)
}

fn finish_image(para: &mut Para, image: Option<(String, Option<usize>)>) {
    let Some((text, link)) = image else {
        return;
    };
    let text = clean(&text);
    let text = text.trim();
    // A picture with no description and no link is usually a tracker.
    if text == "picture" && link.is_none() {
        return;
    }
    add(para, format!("[image: {text}]"), link);
}

/// Appends text, joining it to the piece before if it has the same link.
fn add(para: &mut Para, text: String, link: Option<usize>) {
    if text.is_empty() {
        return;
    }
    match para.last_mut() {
        Some(last) if last.link == link => last.text.push_str(&text),
        _ => para.push(Piece { text, link }),
    }
}

/// Which lines are quoted history or a signature, as ranges to fold. Nothing
/// is folded if nothing would be left.
pub fn quoted_ranges(doc: &Doc, reply: bool) -> Vec<std::ops::Range<usize>> {
    let texts: Vec<String> = doc
        .paras
        .iter()
        .map(|p| p.iter().map(|piece| piece.text.as_str()).collect())
        .collect();
    let n = texts.len();
    let quoted = |i: usize| texts[i].trim_start().starts_with('>');
    let blank = |i: usize| texts[i].trim().is_empty();
    let mut ranges = Vec::new();
    let mut i = 0;
    while i < n {
        let line = texts[i].trim();
        if line.starts_with("-----Original Message-----") || (reply && line == "--") {
            ranges.push(i..n);
            break;
        }
        // "On ..., someone wrote:" directly before a quote goes with it.
        let introduces =
            line.ends_with("wrote:") && (i + 1..n).find(|&j| !blank(j)).is_some_and(quoted);
        if quoted(i) || introduces {
            let mut end = i + 1;
            for j in i + 1..n {
                if quoted(j) {
                    end = j + 1;
                } else if !blank(j) {
                    break;
                }
            }
            if end - i >= 2 {
                ranges.push(i..end);
            }
            i = end;
            continue;
        }
        i += 1;
    }
    let left = (0..n).any(|i| !blank(i) && !ranges.iter().any(|r| r.contains(&i)));
    if left { ranges } else { Vec::new() }
}

/// One line wrapped to `cols` columns. Breaks at spaces where it can, never
/// inside a character, and repeats the `>` marks of a quote.
pub fn wrap(para: &[Piece], cols: usize) -> Vec<Para> {
    let cols = cols.max(4);
    let all: String = para.iter().map(|p| p.text.as_str()).collect();
    let marks: String = all.chars().take_while(|c| matches!(c, '>' | ' ')).collect();
    let prefix = if marks.contains('>') && marks.len() + 4 <= cols {
        marks
    } else {
        String::new()
    };

    let mut lines: Vec<Para> = Vec::new();
    let mut line = Para::new();
    let mut used = 0;
    let new_line = |lines: &mut Vec<Para>, line: &mut Para| {
        if let Some(last) = line.last_mut() {
            last.text.truncate(last.text.trim_end().len());
        }
        lines.push(std::mem::take(line));
        let mut next = Para::new();
        add(&mut next, prefix.clone(), None);
        *line = next;
    };
    for piece in para {
        for word in piece.text.split_inclusive(' ') {
            let solid = width(word.trim_end_matches(' '));
            if used + solid > cols && used > width(&prefix) && solid + width(&prefix) <= cols {
                new_line(&mut lines, &mut line);
                used = width(&prefix);
            }
            for cluster in word.graphemes(true) {
                let w = UnicodeWidthStr::width(cluster);
                if used + w > cols {
                    // A space that does not fit is dropped.
                    if cluster == " " {
                        continue;
                    }
                    new_line(&mut lines, &mut line);
                    used = width(&prefix);
                }
                add(&mut line, cluster.to_string(), piece.link);
                used += w;
            }
        }
    }
    lines.push(line);
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_wrap_breaks_at_spaces_and_keeps_quote_marks() {
        let text = |lines: Vec<Para>| -> Vec<String> {
            lines
                .iter()
                .map(|l| l.iter().map(|p| p.text.as_str()).collect())
                .collect()
        };
        let para = vec![Piece {
            text: "> alpha beta gamma".into(),
            link: None,
        }];
        assert_eq!(text(wrap(&para, 10)), ["> alpha", "> beta", "> gamma"]);
        let long = vec![Piece {
            text: "abcdefghij日本語".into(),
            link: None,
        }];
        assert_eq!(text(wrap(&long, 6)), ["abcdef", "ghij日", "本語"]);
    }

    #[test]
    fn render_depth_counts_only_tags_that_nest() {
        assert!(!too_deep(&"<p>x<br>".repeat(1_000)));
        assert!(!too_deep(&"<div>x</div>".repeat(1_000)));
        assert!(too_deep(&"<div>".repeat(200)));
    }
}
