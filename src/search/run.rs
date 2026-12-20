//! The query runner: a parsed query and the index become the first rows of
//! the result list. Words are answered by the index; everything that changes
//! often (read, starred, label, folder, dates, attachments) is read live from
//! the store, only for the conversations that get that far.
//!
//! A conversation matches when one query tree holds for it. Words in
//! `from:`, `to:`, `cc:` and `subject:` match anywhere in the mail (the index
//! does not tag words by field). Nothing here logs, and no query text is
//! printed or put in an error.

use std::cell::OnceCell;
use std::collections::HashSet;

use super::index::Index;
use super::query::{Date, Expr, Flag, Folder, Query, Span, SpanUnit, Term, Text};
use super::words::words;
use crate::store::threads::{ThreadRow, View};
use crate::store::{Store, StoreError};

/// How many results the first screen holds.
pub const PAGE: usize = 50;

/// How many candidates are loaded from the store at a time.
const CHUNK: usize = 100;

/// A list of conversations from the index, newest first.
struct Look {
    list: Vec<u64>,
    set: OnceCell<HashSet<u64>>,
}

impl Look {
    fn new(list: Vec<u64>) -> Self {
        Self {
            list,
            set: OnceCell::new(),
        }
    }

    fn has(&self, thrid: u64) -> bool {
        self.set
            .get_or_init(|| self.list.iter().copied().collect())
            .contains(&thrid)
    }
}

/// The query with the index already asked.
enum Node {
    /// Words, a phrase or a prefix: answered by the index.
    Look(Look),
    /// `label:`, resolved to a view.
    Label(View),
    /// Read live from the store.
    Live(Term),
    And(Vec<Node>),
    Or(Vec<Node>),
    Not(Box<Node>),
}

/// Whether the index alone decides the node.
fn exact(node: &Node) -> bool {
    match node {
        Node::Look(_) => true,
        Node::And(c) | Node::Or(c) => c.iter().all(exact),
        _ => false,
    }
}

struct Runner<'a> {
    index: &'a Index,
    store: &'a Store,
    account_id: i64,
    now: i64,
    labels: Vec<crate::store::labels::Label>,
}

/// Rows `skip..skip + limit` of the results, newest first. A query with
/// nothing searchable in it gives nothing.
pub fn run(
    index: &Index,
    store: &Store,
    account_id: i64,
    query: &Query,
    now: i64,
    skip: usize,
    limit: usize,
) -> Result<Vec<ThreadRow>, StoreError> {
    let Some(expr) = &query.expr else {
        return Ok(Vec::new());
    };
    let runner = Runner {
        index,
        store,
        account_id,
        now,
        labels: store.label_list(account_id)?,
    };
    let root = runner.compile(expr);
    let want = skip.saturating_add(limit);
    let (candidates, guaranteed) = match runner.candidates(&root) {
        Some(list) => (list, true),
        None => (index.all_threads(), false),
    };
    let mut hits: Vec<ThreadRow> = Vec::new();
    // Keeps pulling candidates until enough rows pass the live checks.
    for chunk in candidates.chunks(CHUNK) {
        if hits.len() >= want {
            break;
        }
        for row in store.threads_by_id(account_id, chunk)? {
            if hits.len() >= want {
                break;
            }
            if runner.holds(&root, &row, guaranteed)? {
                hits.push(row);
            }
        }
    }
    Ok(hits.into_iter().skip(skip).collect())
}

impl Runner<'_> {
    fn compile(&self, expr: &Expr) -> Node {
        match expr {
            Expr::Term(Term::Text(t) | Term::In(_, t)) => Node::Look(Look::new(self.look(t))),
            Expr::Term(Term::Label(name)) => Node::Label(self.label_view(name)),
            Expr::Term(term) => Node::Live(term.clone()),
            Expr::And(c) => Node::And(c.iter().map(|e| self.compile(e)).collect()),
            Expr::Or(c) => Node::Or(c.iter().map(|e| self.compile(e)).collect()),
            Expr::Not(e) => Node::Not(Box::new(self.compile(e))),
        }
    }

    /// The typed name against the account's labels, ignoring case; a name
    /// not in the list is tried as typed.
    fn label_view(&self, typed: &str) -> View {
        let same = |name: &str| name.to_lowercase() == typed.to_lowercase();
        let raw = self
            .labels
            .iter()
            .find(|l| same(&l.name) || same(&crate::store::labels::display_name(&l.name)))
            .map_or_else(|| typed.to_string(), |l| l.name.clone());
        View::Label(raw)
    }

    fn look(&self, text: &Text) -> Vec<u64> {
        let (typed, prefix) = match text {
            Text::Word { text, prefix } => (text, *prefix),
            Text::Phrase(text) => (text, false),
        };
        let ws = words(typed);
        match ws.as_slice() {
            [] => Vec::new(),
            [one] if prefix => self.index.prefix(one),
            [one] => self.index.word(one),
            many => {
                let refs: Vec<&str> = many.iter().map(String::as_str).collect();
                self.index.phrase(&refs)
            }
        }
    }

    /// Conversations that can match, newest first, if the index can narrow
    /// them down: a superset of the matches (the live checks still run).
    fn candidates(&self, node: &Node) -> Option<Vec<u64>> {
        match node {
            Node::Look(l) => Some(l.list.clone()),
            Node::And(children) => {
                let mut lists: Vec<Vec<u64>> =
                    children.iter().filter_map(|c| self.candidates(c)).collect();
                if lists.is_empty() {
                    return None;
                }
                lists.sort_by_key(Vec::len);
                let mut out = lists.remove(0);
                for other in lists {
                    let set: HashSet<u64> = other.into_iter().collect();
                    out.retain(|t| set.contains(t));
                }
                Some(out)
            }
            Node::Or(children) => {
                let mut all: HashSet<u64> = HashSet::new();
                for c in children {
                    all.extend(self.candidates(c)?);
                }
                let mut out: Vec<u64> = all.into_iter().collect();
                out.sort_by_key(|t| std::cmp::Reverse(self.index.list_key(*t)));
                Some(out)
            }
            _ => None,
        }
    }

    /// Whether the conversation matches. `guaranteed` says the candidate
    /// list already holds only conversations that pass the index parts.
    fn holds(&self, node: &Node, row: &ThreadRow, guaranteed: bool) -> Result<bool, StoreError> {
        match node {
            Node::Look(l) => Ok(guaranteed || l.has(row.gm_thrid)),
            Node::Label(view) => Ok(self
                .store
                .view_thread(self.account_id, view, row.gm_thrid)?
                .is_some()),
            Node::Live(term) => self.live(term, row),
            Node::And(c) => {
                for child in c {
                    if !self.holds(child, row, guaranteed)? {
                        return Ok(false);
                    }
                }
                Ok(true)
            }
            Node::Or(c) => {
                if guaranteed && exact(node) {
                    return Ok(true);
                }
                for child in c {
                    if self.holds(child, row, false)? {
                        return Ok(true);
                    }
                }
                Ok(false)
            }
            Node::Not(inner) => Ok(!self.holds(inner, row, false)?),
        }
    }

    fn live(&self, term: &Term, row: &ThreadRow) -> Result<bool, StoreError> {
        let in_view = |view: View| -> Result<bool, StoreError> {
            Ok(self
                .store
                .view_thread(self.account_id, &view, row.gm_thrid)?
                .is_some())
        };
        Ok(match term {
            Term::Is(Flag::Unread) => row.unread_count > 0,
            Term::Is(Flag::Read) => row.unread_count == 0,
            Term::Is(Flag::Starred) => row.starred,
            Term::Folder(Folder::Anywhere) => true,
            Term::Folder(Folder::Starred) => row.starred,
            Term::Folder(Folder::Inbox) => in_view(View::Inbox(None))?,
            Term::Folder(Folder::Sent) => in_view(View::Sent)?,
            Term::HasAttachment => self
                .store
                .thread_has_attachment(self.account_id, row.gm_thrid)?,
            Term::After(d) => row.last_date >= start_of(*d),
            Term::Before(d) => row.last_date < start_of(*d),
            Term::OlderThan(s) => row.last_date < self.now.saturating_sub(seconds(*s)),
            Term::NewerThan(s) => row.last_date >= self.now.saturating_sub(seconds(*s)),
            // Words and labels are compiled to other nodes.
            Term::Text(_) | Term::In(..) | Term::Label(_) => false,
        })
    }
}

/// Seconds since 1970 of the start of a day (UTC), or the number given.
fn start_of(date: Date) -> i64 {
    match date {
        Date::Epoch(n) => n,
        Date::Ymd(y, m, d) => days_from_civil(i64::from(y), i64::from(m), i64::from(d)) * 86_400,
    }
}

/// Days since 1970-01-01 of a calendar day.
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// A span in seconds. A month is 30 days and a year 365.
fn seconds(span: Span) -> i64 {
    let day = 86_400_i64;
    let unit = match span.unit {
        SpanUnit::Day => day,
        SpanUnit::Week => 7 * day,
        SpanUnit::Month => 30 * day,
        SpanUnit::Year => 365 * day,
    };
    i64::from(span.count).saturating_mul(unit)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::search::query::parse;
    use crate::secrets::key_from_passphrase;
    use crate::store::messages::{NewMessage, body_state, flag};

    const NOW: i64 = 1_700_000_000;
    /// 2020-09-13, so a bare number is a valid `after:`.
    const B: i64 = 1_600_000_000;
    static NEXT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

    struct Fixture {
        store: Store,
        account: i64,
        index: Index,
        _dir: std::path::PathBuf,
    }

    struct Mail {
        thrid: u64,
        date: i64,
        subject: &'static str,
        body: &'static str,
        unread: bool,
        labels: &'static str,
        attachments: u32,
    }

    fn mail(thrid: u64, date: i64, subject: &'static str, body: &'static str) -> Mail {
        Mail {
            thrid,
            date,
            subject,
            body,
            unread: false,
            labels: "\\\\Inbox",
            attachments: 0,
        }
    }

    fn fixture(name: &str, mails: &[Mail]) -> Fixture {
        let dir = std::env::temp_dir().join(format!(
            "tg-run-{name}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let store =
            Store::open(&dir.join("mail.db"), &key_from_passphrase("test").unwrap()).unwrap();
        let account = store.add_account("me@example.test").unwrap();
        let mut index = Index::new();
        let mut batch = Vec::new();
        for m in mails {
            let id = m.thrid * 10;
            batch.push(NewMessage {
                gm_msgid: id,
                gm_thrid: m.thrid,
                labels: m.labels.into(),
                flags: if m.unread { 0 } else { flag::SEEN },
                internal_date: Some(m.date),
                subject: m.subject.into(),
                from_addr: "Ann <ann@example.test>".into(),
                body_text: m.body.into(),
                body_state: body_state::COMPLETE,
                attachment_count: m.attachments,
                ..NewMessage::default()
            });
            let mut ws = words(m.subject);
            ws.extend(words(m.body));
            ws.extend(words("Ann <ann@example.test>"));
            index.add_mail(id, m.thrid, ws);
            index.set_thread_date(m.thrid, m.date);
        }
        store.save_batch(account, &batch).unwrap();
        let work = crate::store::labels::Label {
            name: "Work".into(),
            delimiter: "/".into(),
            selectable: true,
        };
        store.save_label_list(account, &[work]).unwrap();
        Fixture {
            store,
            account,
            index,
            _dir: dir,
        }
    }

    fn ids(f: &Fixture, q: &str, skip: usize, limit: usize) -> Vec<u64> {
        let query = parse(q).unwrap();
        run(&f.index, &f.store, f.account, &query, NOW, skip, limit)
            .unwrap()
            .iter()
            .map(|r| r.gm_thrid)
            .collect()
    }

    fn sample() -> Fixture {
        let mut m = vec![
            mail(1, B + 1000, "Lunch plan", "red apple pie today"),
            mail(2, B + 3000, "Apple news", "the apple tart recipe"),
            mail(3, B + 2000, "Invoice", "green apple and pie"),
            mail(4, B + 4000, "Hello", "nothing here"),
        ];
        m[0].unread = true;
        m[1].labels = "\\\\Inbox\nWork";
        m[2].attachments = 1;
        m[2].labels = "\\\\Sent";
        fixture("sample", &m)
    }

    #[test]
    fn run_words_phrases_not_or_and_prefix_in_list_order() {
        let f = sample();
        assert_eq!(ids(&f, "apple", 0, 50), [2, 3, 1]);
        assert_eq!(ids(&f, "apple pie", 0, 50), [3, 1]);
        assert_eq!(ids(&f, "\"apple pie\"", 0, 50), [1]);
        assert_eq!(ids(&f, "apple -pie", 0, 50), [2]);
        assert_eq!(ids(&f, "tart OR invoice", 0, 50), [2, 3]);
        assert_eq!(ids(&f, "-apple", 0, 50), [4]);
        assert_eq!(ids(&f, "app", 0, 50), [2, 3, 1]);
        assert_eq!(ids(&f, "+app", 0, 50), Vec::<u64>::new());
        assert_eq!(ids(&f, "apple ", 0, 50), [2, 3, 1]);
        assert_eq!(ids(&f, "(tart OR invoice) apple", 0, 50), [2, 3]);
        assert_eq!(ids(&f, "nosuchword", 0, 50), Vec::<u64>::new());
    }

    #[test]
    fn run_field_operators_match_anywhere() {
        let f = sample();
        assert_eq!(ids(&f, "subject:invoice", 0, 50), [3]);
        assert_eq!(ids(&f, "from:ann", 0, 50), [4, 2, 3, 1]);
        assert_eq!(ids(&f, "to:tart", 0, 50), [2]);
        assert_eq!(ids(&f, "cc:invoice", 0, 50), [3]);
    }

    #[test]
    fn run_live_filters_read_the_store() {
        let f = sample();
        assert_eq!(ids(&f, "apple is:unread", 0, 50), [1]);
        assert_eq!(ids(&f, "apple is:read", 0, 50), [2, 3]);
        assert_eq!(ids(&f, "is:unread OR invoice", 0, 50), [3, 1]);
        assert_eq!(ids(&f, "apple label:work", 0, 50), [2]);
        assert_eq!(ids(&f, "apple in:sent", 0, 50), [3]);
        assert_eq!(ids(&f, "apple in:inbox", 0, 50), [2, 1]);
        assert_eq!(ids(&f, "apple in:anywhere", 0, 50), [2, 3, 1]);
        assert_eq!(ids(&f, "has:attachment", 0, 50), [3]);
        assert_eq!(ids(&f, "apple -has:attachment", 0, 50), [2, 1]);
        assert_eq!(ids(&f, "label:nosuch", 0, 50), Vec::<u64>::new());
        assert_eq!(ids(&f, "is:starred", 0, 50), Vec::<u64>::new());
    }

    #[test]
    fn run_date_filters() {
        let f = sample();
        assert_eq!(ids(&f, &format!("apple after:{}", B + 1500), 0, 50), [2, 3]);
        assert_eq!(
            ids(&f, &format!("apple before:{}", B + 2500), 0, 50),
            [3, 1]
        );
        // The whole fixture is on 2020-09-13.
        assert_eq!(ids(&f, "after:2020-09-14", 0, 50), Vec::<u64>::new());
        assert_eq!(ids(&f, "before:2020-09-14", 0, 50), [4, 2, 3, 1]);
        assert_eq!(ids(&f, "after:2020-09-13", 0, 50), [4, 2, 3, 1]);
        assert_eq!(ids(&f, "apple older_than:1d", 0, 50), [2, 3, 1]);
        assert_eq!(ids(&f, "apple newer_than:1d", 0, 50), Vec::<u64>::new());
        assert_eq!(days_from_civil(2000, 3, 1), 11_017);
        assert_eq!(days_from_civil(1969, 12, 31), -1);
    }

    #[test]
    fn run_nothing_searchable_gives_nothing() {
        let f = sample();
        assert!(ids(&f, "", 0, 50).is_empty());
        assert!(ids(&f, "size:100", 0, 50).is_empty());
    }

    #[test]
    fn run_skips_conversations_the_store_no_longer_has() {
        let mut f = sample();
        f.index.add_mail(999, 77, words("apple ghost"));
        f.index.set_thread_date(77, 9999);
        assert_eq!(ids(&f, "apple", 0, 50), [2, 3, 1]);
    }

    #[test]
    fn run_keeps_pulling_until_it_has_a_full_page() {
        // 300 matching conversations. The 250 newest are read; only the 50
        // oldest are unread, so the first chunks are filtered to nothing.
        let mut m = Vec::new();
        for i in 1..=300u64 {
            let mut x = mail(i, 1000 + i as i64, "Bulk", "needle");
            x.unread = i <= 60;
            m.push(x);
        }
        let f = fixture("bulk", &m);
        let all = ids(&f, "needle is:unread", 0, 50);
        assert_eq!(all.len(), 50);
        assert_eq!(all[0], 60);
        assert_eq!(all[49], 11);
        // Paging: the next rows follow, and the last page is short.
        assert_eq!(
            ids(&f, "needle is:unread", 50, 50),
            (1..=10).rev().collect::<Vec<u64>>()
        );
        assert_eq!(ids(&f, "needle is:unread", 10, 5), [50, 49, 48, 47, 46]);
        // No filter: exactly one page of the newest.
        let page = ids(&f, "needle", 0, PAGE);
        assert_eq!(page.len(), PAGE);
        assert_eq!(page[0], 300);
    }

    #[test]
    fn run_prefix_finds_every_matching_word_newest_first() {
        let f = fixture(
            "prefix",
            &[
                mail(1, 100, "a", "apple"),
                mail(2, 300, "b", "application"),
                mail(3, 200, "c", "apply"),
                mail(4, 400, "d", "ape"),
                mail(5, 500, "e", "snapple"),
            ],
        );
        assert_eq!(ids(&f, "app", 0, 50), [2, 3, 1]);
        assert_eq!(ids(&f, "ap", 0, 50), [4, 2, 3, 1]);
        assert_eq!(ids(&f, "appl", 0, 50), [2, 3, 1]);
        assert_eq!(ids(&f, "apple", 0, 50), [1]);
    }
}
