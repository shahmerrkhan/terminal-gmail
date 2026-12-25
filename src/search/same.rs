//! Proof that the search gives the same matches in the same order as before
//! the speed fixes: the new index and runner against the old ones kept in
//! `reference.rs`, on made-up mail, through adds, removes, updates and date
//! changes, over many query shapes. Test code only.

use super::index::Index;
use super::reference;
use super::run::run;
use super::words::words;
use crate::secrets::key_from_passphrase;
use crate::store::Store;
use crate::store::messages::{NewMessage, body_state, flag};

const NOW: i64 = 1_700_000_000;
const BASE: i64 = 1_600_000_000;

/// A small repeatable source of numbers.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        self.0 >> 33
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

const VOCAB: [&str; 24] = [
    "app", "apple", "apply", "apt", "ape", "red", "green", "pie", "tart", "tree", "treat", "ann",
    "invoice", "lunch", "plan", "news", "big", "bigger", "snap", "snapple", "zed", "zeta", "x",
    "y",
];

/// A word, the common ones more often.
fn pick(rng: &mut Rng) -> &'static str {
    let a = rng.below(VOCAB.len());
    let b = rng.below(VOCAB.len());
    VOCAB[a.min(b)]
}

fn text(rng: &mut Rng, n: usize) -> String {
    (0..n).map(|_| pick(rng)).collect::<Vec<_>>().join(" ")
}

struct Pair {
    old: reference::index::Index,
    new: Index,
}

impl Pair {
    fn add(&mut self, id: u64, thrid: u64, ws: Vec<String>) {
        self.old.add_mail(id, thrid, ws.clone());
        self.new.add_mail(id, thrid, ws);
    }

    fn remove(&mut self, id: u64) {
        self.old.remove_mail(id);
        self.new.remove_mail(id);
    }

    fn update(&mut self, id: u64, ws: Vec<String>) {
        self.old.update_mail(id, ws.clone());
        self.new.update_mail(id, ws);
    }

    fn date(&mut self, thrid: u64, d: i64) {
        self.old.set_thread_date(thrid, d);
        self.new.set_thread_date(thrid, d);
    }
}

fn queries(rng: &mut Rng) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for _ in 0..30 {
        let (a, b, c) = (pick(rng), pick(rng), pick(rng));
        let p = a[..a.len().min(1 + rng.below(3))].to_string();
        out.extend([
            format!("{a} "),
            a.to_string(),
            p.clone(),
            format!("{a} {b} "),
            format!("{a} {b} {c} "),
            format!("\"{a} {b}\""),
            format!("\"{a} {b} {c}\""),
            format!("{a} OR {b}"),
            format!("{a} OR {b} OR {c}"),
            format!("{a} -{b}"),
            format!("{a} -{b} -{c}"),
            format!("-{a}"),
            format!("-{a} {b}"),
            format!("{a} {p}"),
            format!("(+{a} OR {b}) {c} "),
            format!("{{{a} {b}}} -{c}"),
            format!("{a} OR (+{b} -{c})"),
            format!("from:{a}"),
            format!("subject:{a} {b} "),
            format!("to:{a} OR {b} "),
            format!("{a} is:unread"),
            format!("{a} -is:unread"),
            format!("{a} label:Work"),
            format!("{a} {b} in:inbox"),
            format!("{a} has:attachment"),
            format!("{a} after:2020-09-20 before:2020-12-01"),
            format!("{a} older_than:1y"),
            format!("{a} {b} -label:Work is:starred"),
            format!("\"{a} {b}\" OR {c} "),
            format!("-\"{a} {b}\""),
            "is:unread".to_string(),
            "label:Work".to_string(),
            "zzz".to_string(),
            "zzz OR zzy".to_string(),
        ]);
    }
    out
}

/// The same mail put into a new index in one go, as a loaded file is.
fn bulk_loaded(index: &Index) -> Index {
    let mut out = Index::new();
    for (thrid, date) in index.dates() {
        out.set_thread_date(thrid, date);
    }
    let mails = index
        .mails()
        .map(|(id, thrid, ws)| {
            let ws = ws.iter().map(|w| out.word_number(index.word_text(*w)));
            (id, thrid, ws.collect())
        })
        .collect();
    out.add_mails_numbers(mails);
    out
}

#[test]
fn new_search_gives_the_same_results_as_the_old_search() {
    same_results(false);
}

#[test]
fn a_bulk_loaded_index_gives_the_same_results_as_the_old_search() {
    same_results(true);
}

fn same_results(bulk: bool) {
    let mut rng = Rng(7);
    let dir = std::env::temp_dir().join(format!("tg-same-{}-{bulk}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("mail.db"), &key_from_passphrase("test").unwrap()).unwrap();
    let account = store.add_account("me@example.test").unwrap();
    let work = crate::store::labels::Label {
        name: "Work".into(),
        delimiter: "/".into(),
        selectable: true,
    };
    store.save_label_list(account, &[work]).unwrap();

    let mut pair = Pair {
        old: reference::index::Index::new(),
        new: Index::new(),
    };
    let threads = 60u64;
    let mut batch = Vec::new();
    let mut texts: Vec<(u64, u64, String)> = Vec::new();
    for i in 0..400u64 {
        let thrid = 1 + rng.next() % threads;
        let id = 1000 + i;
        // Few dates, so many conversations tie.
        let date = BASE + 1000 * (1 + rng.below(12)) as i64;
        let subject = text(&mut rng, 3);
        let n = 4 + rng.below(8);
        let body = text(&mut rng, n);
        batch.push(NewMessage {
            gm_msgid: id,
            gm_thrid: thrid,
            labels: if rng.below(3) == 0 {
                "\\\\Inbox\nWork"
            } else {
                "\\\\Inbox"
            }
            .into(),
            flags: if rng.below(3) == 0 { 0 } else { flag::SEEN },
            internal_date: Some(date),
            subject: subject.clone(),
            from_addr: "Ann <ann@example.test>".into(),
            body_text: body.clone(),
            body_state: body_state::COMPLETE,
            attachment_count: u32::from(rng.below(5) == 0),
            ..NewMessage::default()
        });
        let mut ws = words(&subject);
        ws.extend(words(&body));
        ws.extend(words("Ann <ann@example.test>"));
        pair.add(id, thrid, ws);
        texts.push((id, thrid, format!("{subject} {body}")));
    }
    store.save_batch(account, &batch).unwrap();
    for t in 1..=threads {
        pair.date(t, BASE + 1000 * (1 + (t % 12) as i64));
    }

    if bulk {
        pair.new = bulk_loaded(&pair.new);
    }

    let check = |pair: &Pair, rng: &mut Rng, round: &str| {
        // The index itself, every shape.
        for _ in 0..40 {
            let (a, b, c) = (pick(rng), pick(rng), pick(rng));
            let p = &a[..a.len().min(2)];
            assert_eq!(pair.new.word(a), pair.old.word(a), "{round} word");
            assert_eq!(pair.new.prefix(p), pair.old.prefix(p), "{round} prefix");
            assert_eq!(
                pair.new.all_of(&[a, b]),
                pair.old.all_of(&[a, b]),
                "{round}"
            );
            assert_eq!(pair.new.any_of(&[a, b, c]), pair.old.any_of(&[a, b, c]));
            assert_eq!(
                pair.new.phrase(&[a, b]),
                pair.old.phrase(&[a, b]),
                "{round}"
            );
        }
        assert_eq!(pair.new.all_threads(), pair.old.all_threads(), "{round}");
        assert_eq!(pair.new.mail_count(), pair.old.mail_count());
        // The whole runner.
        let mut rng = Rng(99);
        let mut nonempty = 0;
        for q in queries(&mut rng) {
            let query = super::parse(&q).unwrap();
            for (skip, limit) in [(0, 50), (3, 5), (0, 1)] {
                let want: Vec<u64> =
                    reference::run::run(&pair.old, &store, account, &query, NOW, skip, limit)
                        .unwrap()
                        .iter()
                        .map(|r| r.gm_thrid)
                        .collect();
                let got: Vec<u64> = run(&pair.new, &store, account, &query, NOW, skip, limit)
                    .unwrap()
                    .iter()
                    .map(|r| r.gm_thrid)
                    .collect();
                assert_eq!(got, want, "{round}: query {q:?} skip {skip} limit {limit}");
                nonempty += usize::from(!want.is_empty());
            }
        }
        assert!(nonempty > 1000, "the made-up mail should match often");
    };

    check(&pair, &mut rng, "start");

    // Changes: mails removed, words changed, conversations moved, new mail.
    for round in 0..3 {
        for _ in 0..40 {
            let (id, thrid, _) = texts[rng.below(texts.len())].clone();
            match rng.below(4) {
                0 => pair.remove(id),
                1 => pair.update(id, words(&text(&mut rng, 6))),
                2 => pair.date(thrid, BASE + 500 * rng.below(30) as i64),
                _ => pair.add(5000 + rng.next() % 50, thrid, words(&text(&mut rng, 5))),
            }
        }
        check(&pair, &mut rng, &format!("after change {round}"));
    }
    let _ = std::fs::remove_dir_all(&dir);
}
