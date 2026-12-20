//! The search query parser: text typed in the search bar becomes a small tree.
//!
//! Supported: words, `"phrases"`, `-term`, `OR`, `( )` grouping, `{ }` (any of),
//! `+word` (whole word, no prefix), and the operators `from:` `to:` `cc:`
//! `subject:` `label:` `in:` `is:` `has:` `after:` `before:` `older_than:`
//! `newer_than:`. Operators that need the server (`size:`, `in:trash`, ...)
//! are left out of the tree and listed in [`Query::unavailable`], so the bar
//! can say "not available offline".
//!
//! The input is untrusted and is typed live, so the parser is forgiving about
//! unclosed quotes and brackets, and strict only about size: more than
//! [`MAX_CHARS`] characters, [`MAX_TERMS`] terms or [`MAX_DEPTH`] levels of
//! brackets is refused. Query text is never logged and never put in an error.

use std::fmt;

/// The longest query accepted, in characters.
pub const MAX_CHARS: usize = 256;
/// The most terms (words, phrases, operators) accepted.
pub const MAX_TERMS: usize = 32;
/// The deepest nesting of `( )` and `{ }` accepted.
pub const MAX_DEPTH: usize = 4;

/// Why a query could not be read. The text of the query is never included.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum QueryError {
    TooLong,
    TooManyTerms,
    TooDeep,
    /// An operator was given a value it does not accept (the operator's own
    /// fixed name, never the typed value).
    BadValue(&'static str),
}

impl fmt::Display for QueryError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("can't read that search")
    }
}

impl std::error::Error for QueryError {}

/// Operators that only the server can answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unavailable {
    Size,
    Larger,
    Smaller,
    Trash,
    Spam,
    Drive,
    Important,
    Muted,
    Snoozed,
}

impl Unavailable {
    /// How the bar names it.
    pub fn name(self) -> &'static str {
        match self {
            Self::Size => "size:",
            Self::Larger => "larger:",
            Self::Smaller => "smaller:",
            Self::Trash => "in:trash",
            Self::Spam => "in:spam",
            Self::Drive => "has:drive",
            Self::Important => "important",
            Self::Muted => "muted",
            Self::Snoozed => "snoozed",
        }
    }
}

/// One word or one phrase. A `prefix` word is the one still being typed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Text {
    Word { text: String, prefix: bool },
    Phrase(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Field {
    From,
    To,
    Cc,
    Subject,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Folder {
    Inbox,
    Sent,
    Starred,
    Anywhere,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Flag {
    Unread,
    Read,
    Starred,
}

/// A calendar day, or seconds since 1970 when given as a bare number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Date {
    Ymd(i32, u8, u8),
    Epoch(i64),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanUnit {
    Day,
    Week,
    Month,
    Year,
}

/// A length of time such as `2d`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Span {
    pub count: u32,
    pub unit: SpanUnit,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Term {
    Text(Text),
    In(Field, Text),
    Label(String),
    Folder(Folder),
    Is(Flag),
    HasAttachment,
    After(Date),
    Before(Date),
    OlderThan(Span),
    NewerThan(Span),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expr {
    Term(Term),
    And(Vec<Expr>),
    Or(Vec<Expr>),
    Not(Box<Expr>),
}

/// A parsed query. `expr` is `None` when nothing searchable was typed.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Query {
    pub expr: Option<Expr>,
    pub unavailable: Vec<Unavailable>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Tok {
    Open,
    Close,
    BraceOpen,
    BraceClose,
    Or,
    Minus,
    Phrase(String),
    Word {
        text: String,
        prefix: bool,
    },
    Plus(String),
    Op {
        name: String,
        value: String,
        prefix: bool,
    },
}

const OPERATORS: [&str; 15] = [
    "from",
    "to",
    "cc",
    "subject",
    "label",
    "in",
    "is",
    "has",
    "after",
    "before",
    "older_than",
    "newer_than",
    "size",
    "larger",
    "smaller",
];

/// Reads a query. Control characters count as spaces.
pub fn parse(input: &str) -> Result<Query, QueryError> {
    let chars: Vec<char> = input
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    if chars.len() > MAX_CHARS {
        return Err(QueryError::TooLong);
    }
    let toks = tokenize(&chars)?;
    let mut p = Parser {
        toks,
        pos: 0,
        unavailable: Vec::new(),
    };
    let expr = p.or_expr(0)?;
    Ok(Query {
        expr,
        unavailable: p.unavailable,
    })
}

fn is_break(c: char) -> bool {
    c.is_whitespace() || matches!(c, '(' | ')' | '{' | '}')
}

fn tokenize(c: &[char]) -> Result<Vec<Tok>, QueryError> {
    let n = c.len();
    let mut toks = Vec::new();
    let mut terms = 0usize;
    let mut i = 0;
    while i < n {
        let ch = c[i];
        if ch.is_whitespace() {
            i += 1;
            continue;
        }
        match ch {
            '(' => toks.push(Tok::Open),
            ')' => toks.push(Tok::Close),
            '{' => toks.push(Tok::BraceOpen),
            '}' => toks.push(Tok::BraceClose),
            '-' => {
                // A lone dash is just a dash, not a negation.
                if i + 1 < n && !c[i + 1].is_whitespace() {
                    toks.push(Tok::Minus);
                }
            }
            '"' => {
                let (s, next) = quoted(c, i + 1);
                terms += 1;
                toks.push(Tok::Phrase(s));
                i = next;
                if terms > MAX_TERMS {
                    return Err(QueryError::TooManyTerms);
                }
                continue;
            }
            _ => {
                let start = i;
                let mut quoted_value = None;
                while i < n && !is_break(c[i]) {
                    if c[i] == '"' {
                        if i > start && c[i - 1] == ':' {
                            let (s, next) = quoted(c, i + 1);
                            quoted_value = Some(s);
                            i = next;
                        }
                        break;
                    }
                    i += 1;
                }
                let text: String = c[start..i].iter().collect();
                // A word that runs to the end of the input is still being typed.
                let at_end = i >= n && quoted_value.is_none();
                if text.is_empty() {
                    continue;
                }
                terms += 1;
                if terms > MAX_TERMS {
                    return Err(QueryError::TooManyTerms);
                }
                toks.push(word_token(text, quoted_value, at_end));
                continue;
            }
        }
        i += 1;
    }
    Ok(toks)
}

/// Reads up to the closing quote (or the end). Returns the text and the
/// position after the quote.
fn quoted(c: &[char], from: usize) -> (String, usize) {
    let mut j = from;
    while j < c.len() && c[j] != '"' {
        j += 1;
    }
    let s: String = c[from..j].iter().collect();
    (s, (j + 1).min(c.len().max(j)))
}

fn word_token(text: String, quoted_value: Option<String>, at_end: bool) -> Tok {
    if text == "OR" && quoted_value.is_none() {
        return Tok::Or;
    }
    if quoted_value.is_none()
        && let Some(rest) = text.strip_prefix('+')
    {
        return if rest.is_empty() {
            Tok::Word {
                text: String::new(),
                prefix: false,
            }
        } else {
            Tok::Plus(rest.to_string())
        };
    }
    if let Some(p) = text.find(':') {
        let name = text[..p].to_ascii_lowercase();
        if p > 0 && OPERATORS.contains(&name.as_str()) {
            return match quoted_value {
                Some(v) => Tok::Op {
                    name,
                    value: v,
                    prefix: false,
                },
                None => Tok::Op {
                    name,
                    value: text[p + 1..].to_string(),
                    prefix: at_end,
                },
            };
        }
    }
    match quoted_value {
        // `foo:"a b"` with an unknown name: the name, then a phrase, as words.
        Some(v) => Tok::Phrase(format!("{text}{v}")),
        None => Tok::Word {
            text,
            prefix: at_end,
        },
    }
}

struct Parser {
    toks: Vec<Tok>,
    pos: usize,
    unavailable: Vec<Unavailable>,
}

impl Parser {
    fn peek(&self) -> Option<&Tok> {
        self.toks.get(self.pos)
    }

    fn or_expr(&mut self, depth: usize) -> Result<Option<Expr>, QueryError> {
        let mut branches = Vec::new();
        loop {
            if let Some(e) = self.and_expr(depth)? {
                branches.push(e);
            }
            if self.peek() == Some(&Tok::Or) {
                self.pos += 1;
            } else {
                break;
            }
        }
        Ok(join(branches, Expr::Or))
    }

    fn and_expr(&mut self, depth: usize) -> Result<Option<Expr>, QueryError> {
        let mut items = Vec::new();
        loop {
            match self.peek() {
                None | Some(Tok::Or) => break,
                Some(Tok::Close | Tok::BraceClose) => {
                    if depth > 0 {
                        break;
                    }
                    self.pos += 1; // a stray closer at the top is ignored
                }
                Some(_) => {
                    if let Some(e) = self.unary(depth)? {
                        items.push(e);
                    }
                }
            }
        }
        Ok(join(items, Expr::And))
    }

    fn unary(&mut self, depth: usize) -> Result<Option<Expr>, QueryError> {
        let mut negated = false;
        while self.peek() == Some(&Tok::Minus) {
            self.pos += 1;
            negated = !negated;
        }
        let Some(tok) = self.peek().cloned() else {
            return Ok(None);
        };
        let expr = match tok {
            Tok::Or | Tok::Close | Tok::BraceClose => return Ok(None),
            Tok::Minus => return Ok(None),
            Tok::Open => {
                self.pos += 1;
                self.group(depth, false)?
            }
            Tok::BraceOpen => {
                self.pos += 1;
                self.group(depth, true)?
            }
            Tok::Phrase(s) => {
                self.pos += 1;
                (!s.trim().is_empty()).then_some(Expr::Term(Term::Text(Text::Phrase(s))))
            }
            Tok::Word { text, prefix } => {
                self.pos += 1;
                (!text.is_empty()).then_some(Expr::Term(Term::Text(Text::Word { text, prefix })))
            }
            Tok::Plus(text) => {
                self.pos += 1;
                Some(Expr::Term(Term::Text(Text::Word {
                    text,
                    prefix: false,
                })))
            }
            Tok::Op {
                name,
                value,
                prefix,
            } => {
                self.pos += 1;
                self.operator(&name, &value, prefix)?.map(Expr::Term)
            }
        };
        Ok(match (expr, negated) {
            (Some(e), true) => Some(Expr::Not(Box::new(e))),
            (e, _) => e,
        })
    }

    fn group(&mut self, depth: usize, any_of: bool) -> Result<Option<Expr>, QueryError> {
        let d = depth + 1;
        if d > MAX_DEPTH {
            return Err(QueryError::TooDeep);
        }
        let e = if any_of {
            let mut items = Vec::new();
            loop {
                match self.peek() {
                    None | Some(Tok::Close | Tok::BraceClose) => break,
                    Some(Tok::Or) => self.pos += 1,
                    Some(_) => {
                        if let Some(e) = self.unary(d)? {
                            items.push(e);
                        }
                    }
                }
            }
            join(items, Expr::Or)
        } else {
            self.or_expr(d)?
        };
        if matches!(self.peek(), Some(Tok::Close | Tok::BraceClose)) {
            self.pos += 1;
        }
        Ok(e)
    }

    fn note(&mut self, u: Unavailable) {
        if !self.unavailable.contains(&u) {
            self.unavailable.push(u);
        }
    }

    fn operator(
        &mut self,
        name: &str,
        value: &str,
        prefix: bool,
    ) -> Result<Option<Term>, QueryError> {
        let v = value.trim();
        let lower = v.to_lowercase();
        // Server-only operators are listed even before a value is typed.
        match name {
            "size" => return Ok(self.unavailable_op(Unavailable::Size)),
            "larger" => return Ok(self.unavailable_op(Unavailable::Larger)),
            "smaller" => return Ok(self.unavailable_op(Unavailable::Smaller)),
            _ => {}
        }
        if v.is_empty() {
            return Ok(None); // still being typed
        }
        let text = || {
            if prefix {
                Text::Word {
                    text: v.to_string(),
                    prefix: true,
                }
            } else if v.contains(char::is_whitespace) {
                Text::Phrase(v.to_string())
            } else {
                Text::Word {
                    text: v.to_string(),
                    prefix: false,
                }
            }
        };
        Ok(match name {
            "from" => Some(Term::In(Field::From, text())),
            "to" => Some(Term::In(Field::To, text())),
            "cc" => Some(Term::In(Field::Cc, text())),
            "subject" => Some(Term::In(Field::Subject, text())),
            "label" => match lower.as_str() {
                "important" => self.unavailable_op(Unavailable::Important),
                "snoozed" => self.unavailable_op(Unavailable::Snoozed),
                "muted" => self.unavailable_op(Unavailable::Muted),
                "trash" => self.unavailable_op(Unavailable::Trash),
                "spam" => self.unavailable_op(Unavailable::Spam),
                _ => Some(Term::Label(v.to_string())),
            },
            "in" => match lower.as_str() {
                "inbox" => Some(Term::Folder(Folder::Inbox)),
                "sent" => Some(Term::Folder(Folder::Sent)),
                "starred" => Some(Term::Folder(Folder::Starred)),
                "anywhere" => Some(Term::Folder(Folder::Anywhere)),
                "trash" => self.unavailable_op(Unavailable::Trash),
                "spam" => self.unavailable_op(Unavailable::Spam),
                "important" => self.unavailable_op(Unavailable::Important),
                "muted" => self.unavailable_op(Unavailable::Muted),
                "snoozed" => self.unavailable_op(Unavailable::Snoozed),
                _ => return Err(QueryError::BadValue("in")),
            },
            "is" => match lower.as_str() {
                "unread" => Some(Term::Is(Flag::Unread)),
                "read" => Some(Term::Is(Flag::Read)),
                "starred" => Some(Term::Is(Flag::Starred)),
                "important" => self.unavailable_op(Unavailable::Important),
                "muted" => self.unavailable_op(Unavailable::Muted),
                "snoozed" => self.unavailable_op(Unavailable::Snoozed),
                _ => return Err(QueryError::BadValue("is")),
            },
            "has" => match lower.as_str() {
                "attachment" => Some(Term::HasAttachment),
                "drive" => self.unavailable_op(Unavailable::Drive),
                _ => return Err(QueryError::BadValue("has")),
            },
            "after" => Some(Term::After(date(v).ok_or(QueryError::BadValue("after"))?)),
            "before" => Some(Term::Before(date(v).ok_or(QueryError::BadValue("before"))?)),
            "older_than" => Some(Term::OlderThan(
                span(&lower).ok_or(QueryError::BadValue("older_than"))?,
            )),
            "newer_than" => Some(Term::NewerThan(
                span(&lower).ok_or(QueryError::BadValue("newer_than"))?,
            )),
            _ => None,
        })
    }

    fn unavailable_op(&mut self, u: Unavailable) -> Option<Term> {
        self.note(u);
        None
    }
}

fn join(mut items: Vec<Expr>, make: fn(Vec<Expr>) -> Expr) -> Option<Expr> {
    match items.len() {
        0 => None,
        1 => items.pop(),
        _ => Some(make(items)),
    }
}

fn digits(s: &str) -> bool {
    !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit())
}

/// `2024/01/31`, `2024-1-31`, or seconds since 1970 (9 to 12 digits).
fn date(s: &str) -> Option<Date> {
    if digits(s) {
        return (9..=12)
            .contains(&s.len())
            .then(|| s.parse().ok())
            .flatten()
            .map(Date::Epoch);
    }
    let parts: Vec<&str> = s.split(['/', '-']).collect();
    let [y, m, d] = parts[..] else { return None };
    if !(digits(y) && digits(m) && digits(d)) || y.len() != 4 || m.len() > 2 || d.len() > 2 {
        return None;
    }
    let (y, m, d): (i32, u8, u8) = (y.parse().ok()?, m.parse().ok()?, d.parse().ok()?);
    let leap = (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let days = match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 => 28 + u8::from(leap),
        _ => return None,
    };
    ((1970..=2200).contains(&y) && (1..=days).contains(&d)).then_some(Date::Ymd(y, m, d))
}

/// `3d`, `2w`, `6m`, `1y` (up to 4 digits).
fn span(s: &str) -> Option<Span> {
    let unit = match s.chars().last()? {
        'd' => SpanUnit::Day,
        'w' => SpanUnit::Week,
        'm' => SpanUnit::Month,
        'y' => SpanUnit::Year,
        _ => return None,
    };
    let n = &s[..s.len() - 1];
    (digits(n) && n.len() <= 4)
        .then(|| n.parse().ok())
        .flatten()
        .map(|count| Span { count, unit })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn expr(q: &str) -> Expr {
        parse(q).unwrap().expr.unwrap()
    }
    fn word(t: &str, prefix: bool) -> Expr {
        Expr::Term(Term::Text(Text::Word {
            text: t.into(),
            prefix,
        }))
    }
    fn t(term: Term) -> Expr {
        Expr::Term(term)
    }

    #[test]
    fn words_and_prefix() {
        assert_eq!(
            expr("hello wor"),
            Expr::And(vec![word("hello", false), word("wor", true)])
        );
        assert_eq!(
            expr("hello wor "),
            Expr::And(vec![word("hello", false), word("wor", false)])
        );
        assert_eq!(expr("+wor"), word("wor", false));
        assert_eq!(parse("   ").unwrap(), Query::default());
    }

    #[test]
    fn phrases() {
        assert_eq!(
            expr("\"the end\""),
            t(Term::Text(Text::Phrase("the end".into())))
        );
        // Unclosed quote is read to the end.
        assert_eq!(
            expr("\"the en"),
            t(Term::Text(Text::Phrase("the en".into())))
        );
        assert_eq!(
            expr("subject:\"big news\" x"),
            Expr::And(vec![
                t(Term::In(Field::Subject, Text::Phrase("big news".into()))),
                word("x", true)
            ])
        );
    }

    #[test]
    fn negation() {
        assert_eq!(expr("-spam"), Expr::Not(Box::new(word("spam", true))));
        assert_eq!(expr("--spam"), word("spam", true));
        assert_eq!(
            expr("a - b"),
            Expr::And(vec![word("a", false), word("b", true)])
        );
        assert_eq!(
            expr("-\"a b\""),
            Expr::Not(Box::new(t(Term::Text(Text::Phrase("a b".into())))))
        );
        assert_eq!(
            expr("-is:unread x"),
            Expr::And(vec![
                Expr::Not(Box::new(t(Term::Is(Flag::Unread)))),
                word("x", true)
            ])
        );
    }

    #[test]
    fn or_and_groups() {
        assert_eq!(
            expr("a OR b"),
            Expr::Or(vec![word("a", false), word("b", true)])
        );
        assert_eq!(
            expr("a b OR c"),
            Expr::Or(vec![
                Expr::And(vec![word("a", false), word("b", false)]),
                word("c", true)
            ])
        );
        assert_eq!(
            expr("a (b OR c) "),
            Expr::And(vec![
                word("a", false),
                Expr::Or(vec![word("b", false), word("c", false)])
            ])
        );
        assert_eq!(
            expr("{a b c}"),
            Expr::Or(vec![word("a", false), word("b", false), word("c", false)])
        );
        assert_eq!(
            expr("-(a b)"),
            Expr::Not(Box::new(Expr::And(vec![
                word("a", false),
                word("b", false)
            ])))
        );
        // lower-case "or" is a word; unclosed and stray brackets are tolerated
        assert_eq!(
            expr("a or"),
            Expr::And(vec![word("a", false), word("or", true)])
        );
        assert_eq!(
            expr("(a b"),
            Expr::And(vec![word("a", false), word("b", true)])
        );
        assert_eq!(
            expr("a) b"),
            Expr::And(vec![word("a", false), word("b", true)])
        );
        assert_eq!(parse("OR OR ()").unwrap(), Query::default());
    }

    #[test]
    fn text_operators() {
        assert_eq!(
            expr("from:bob "),
            t(Term::In(
                Field::From,
                Text::Word {
                    text: "bob".into(),
                    prefix: false
                }
            ))
        );
        assert_eq!(
            expr("TO:bo"),
            t(Term::In(
                Field::To,
                Text::Word {
                    text: "bo".into(),
                    prefix: true
                }
            ))
        );
        assert_eq!(
            expr("cc:x@y.z "),
            t(Term::In(
                Field::Cc,
                Text::Word {
                    text: "x@y.z".into(),
                    prefix: false
                }
            ))
        );
        assert_eq!(
            expr("subject:hi "),
            t(Term::In(
                Field::Subject,
                Text::Word {
                    text: "hi".into(),
                    prefix: false
                }
            ))
        );
        assert_eq!(expr("label:Work "), t(Term::Label("Work".into())));
        assert_eq!(
            expr("label:\"My Stuff\""),
            t(Term::Label("My Stuff".into()))
        );
        assert_eq!(parse("from:").unwrap(), Query::default());
    }

    #[test]
    fn state_operators() {
        assert_eq!(expr("in:inbox"), t(Term::Folder(Folder::Inbox)));
        assert_eq!(expr("in:sent"), t(Term::Folder(Folder::Sent)));
        assert_eq!(expr("in:starred"), t(Term::Folder(Folder::Starred)));
        assert_eq!(expr("in:anywhere"), t(Term::Folder(Folder::Anywhere)));
        assert_eq!(expr("is:unread"), t(Term::Is(Flag::Unread)));
        assert_eq!(expr("is:read"), t(Term::Is(Flag::Read)));
        assert_eq!(expr("is:starred"), t(Term::Is(Flag::Starred)));
        assert_eq!(expr("has:attachment"), t(Term::HasAttachment));
        assert_eq!(parse("in:nowhere"), Err(QueryError::BadValue("in")));
        assert_eq!(parse("is:bogus"), Err(QueryError::BadValue("is")));
        assert_eq!(parse("has:bogus"), Err(QueryError::BadValue("has")));
    }

    #[test]
    fn date_operators() {
        assert_eq!(
            expr("after:2024/02/29"),
            t(Term::After(Date::Ymd(2024, 2, 29)))
        );
        assert_eq!(
            expr("before:2023-1-5"),
            t(Term::Before(Date::Ymd(2023, 1, 5)))
        );
        assert_eq!(
            expr("after:1700000000"),
            t(Term::After(Date::Epoch(1_700_000_000)))
        );
        assert_eq!(
            expr("older_than:2d"),
            t(Term::OlderThan(Span {
                count: 2,
                unit: SpanUnit::Day
            }))
        );
        assert_eq!(
            expr("newer_than:3W"),
            t(Term::NewerThan(Span {
                count: 3,
                unit: SpanUnit::Week
            }))
        );
        assert_eq!(
            expr("older_than:6m"),
            t(Term::OlderThan(Span {
                count: 6,
                unit: SpanUnit::Month
            }))
        );
        assert_eq!(
            expr("newer_than:1y"),
            t(Term::NewerThan(Span {
                count: 1,
                unit: SpanUnit::Year
            }))
        );
        for bad in [
            "after:2023/02/29",
            "after:2024/13/01",
            "before:soon",
            "older_than:d",
            "older_than:5x",
            "newer_than:12345d",
        ] {
            assert!(matches!(parse(bad), Err(QueryError::BadValue(_))), "{bad}");
        }
    }

    #[test]
    fn offline_unavailable_list() {
        let q = parse("size:1m larger:5M smaller:1k in:trash in:spam has:drive is:important is:muted is:snoozed").unwrap();
        assert_eq!(q.expr, None);
        assert_eq!(
            q.unavailable,
            vec![
                Unavailable::Size,
                Unavailable::Larger,
                Unavailable::Smaller,
                Unavailable::Trash,
                Unavailable::Spam,
                Unavailable::Drive,
                Unavailable::Important,
                Unavailable::Muted,
                Unavailable::Snoozed
            ]
        );
        // Mixed with searchable terms: they stay out of the tree, once each.
        let q = parse("hello in:trash in:trash -is:snoozed ").unwrap();
        assert_eq!(q.expr, Some(word("hello", false)));
        assert_eq!(
            q.unavailable,
            vec![Unavailable::Trash, Unavailable::Snoozed]
        );
        assert_eq!(
            parse("label:important ").unwrap().unavailable,
            vec![Unavailable::Important]
        );
        assert_eq!(Unavailable::Trash.name(), "in:trash");
    }

    #[test]
    fn limits() {
        assert_eq!(parse(&"a".repeat(257)), Err(QueryError::TooLong));
        assert!(parse(&"a".repeat(256)).is_ok());
        assert!(parse(&"a ".repeat(32)).is_ok());
        assert_eq!(parse(&"a ".repeat(33)), Err(QueryError::TooManyTerms));
        assert!(parse(&format!("{}a{}", "(".repeat(4), ")".repeat(4))).is_ok());
        assert_eq!(
            parse(&format!("{}a{}", "(".repeat(5), ")".repeat(5))),
            Err(QueryError::TooDeep)
        );
        assert_eq!(parse("{{{{{a"), Err(QueryError::TooDeep));
    }

    #[test]
    fn control_characters_are_spaces() {
        assert_eq!(
            expr("a\u{1b}[31m\0b "),
            Expr::And(vec![
                word("a", false),
                word("[31m", false),
                word("b", false)
            ])
        );
    }

    #[test]
    fn errors_never_hold_the_query() {
        let secret = "after:SECRETWORD";
        let e = parse(secret).unwrap_err();
        assert!(!format!("{e} {e:?}").contains("SECRET"));
        assert_eq!(e.to_string(), "can't read that search");
    }

    /// Small xorshift so the test needs no extra crate and is repeatable.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }
    }

    #[test]
    fn garbage_never_panics() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for _ in 0..3_000 {
            let len = (rng.next() % 700) as usize;
            let bytes: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
            let _ = parse(&String::from_utf8_lossy(&bytes));
        }
        // Random picks from the characters the parser cares about.
        let pieces = [
            "(",
            ")",
            "{",
            "}",
            "\"",
            "-",
            "+",
            " ",
            "OR",
            ":",
            "from:",
            "is:",
            "after:",
            "older_than:",
            "x",
            "é",
            "\u{0}",
            "--",
            "in:trash",
        ];
        for _ in 0..3_000 {
            let n = (rng.next() % 120) as usize;
            let s: String = (0..n)
                .map(|_| pieces[(rng.next() % pieces.len() as u64) as usize])
                .collect();
            let _ = parse(&s);
        }
        // Long, many-term, and deep inputs, on both sides of each limit.
        let long = [
            "x".repeat(10_000),
            "w ".repeat(500),
            "(".repeat(300),
            ")".repeat(300),
            "{(".repeat(100),
            "-".repeat(1_000),
            "\"".repeat(400),
            "OR ".repeat(200),
            format!("{}{}", "(a ".repeat(40), ")".repeat(40)),
            "a ".repeat(40),
            "é".repeat(300),
        ];
        for s in &long {
            let _ = parse(s);
        }
        assert!(parse(&"w ".repeat(500)).is_err());
        assert!(parse(&"(".repeat(300)).is_err());
    }
}
