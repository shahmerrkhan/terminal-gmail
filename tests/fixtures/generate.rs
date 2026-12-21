//! The made-up mail that the speed test uses: a fixed-seed random number
//! generator, text, hard-to-draw subjects, senders and conversation sizes.
//!
//! One copy, shared by `src/bench.rs` (writes straight into a database) and
//! `tests/bench_sync.rs` (serves it from the fake server), each through
//! `#[path]`. It has no dependencies, so both can include it. Nothing here is
//! real mail: it is made up from the seed.

#![allow(dead_code)]

/// A small fixed-seed random number generator, so every run makes the same
/// mailbox.
pub struct Rng(pub u64);

impl Rng {
    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
}

pub const WORDS: [&str; 16] = [
    "quarterly",
    "invoice",
    "meeting",
    "report",
    "schedule",
    "update",
    "review",
    "budget",
    "project",
    "family",
    "dinner",
    "travel",
    "ticket",
    "account",
    "welcome",
    "thanks",
];

pub fn lorem(rng: &mut Rng, chars: usize) -> String {
    let mut out = String::with_capacity(chars + 16);
    while out.len() < chars {
        out.push_str(WORDS[rng.below(16) as usize]);
        out.push(if rng.below(12) == 0 { '\n' } else { ' ' });
    }
    out
}

/// Subjects that are hard on a screen: wide, joined, right to left, very long,
/// empty, invisible characters and escape sequences.
pub fn hostile_subject(rng: &mut Rng) -> String {
    match rng.below(9) {
        0 => "😀 Your 🎉 order 📦 has shipped".into(),
        1 => "\u{1F468}\u{200D}\u{1F469}\u{200D}\u{1F467} family photos \u{1F1F5}\u{1F1F0}".into(),
        2 => "اسلام علیکم، آپ کا اکاؤنٹ تصدیق کریں".into(),
        3 => "السلام عليكم ورحمة الله، تأكيد الحجز".into(),
        4 => "日本語の件名がとても長い場合でも列が崩れないこと".into(),
        5 => "x".repeat(5_000),
        6 => String::new(),
        7 => "invoice\u{202E}fdp.exe \u{200B}\u{FEFF}\u{2066}".into(),
        _ => "Z\u{0301}\u{0302}\u{0303}\u{0304}a\u{0300}\u{0301}\u{0302}lgo \x1b[2J".into(),
    }
}

pub const SENDERS: [&str; 10] = [
    "Ayesha Khan <ayesha@example.test>",
    "\"Khan, Bilal\" <bilal@example.test>",
    "GitHub <noreply@example.test>",
    "billing@example.test",
    "Dr. Sana Malik <sana@example.test>",
    "Newsletter Team <news@example.test>",
    "اسلام آباد دفتر <office@example.test>",
    "田中 太郎 <tanaka@example.test>",
    "Support <help@example.test>",
    "me@example.test",
];

/// One made-up conversation size: mostly 1 to 3, a few long ones.
pub fn thread_size(rng: &mut Rng) -> u32 {
    match rng.below(1000) {
        0..=699 => 1,
        700..=949 => 2 + rng.below(9) as u32,
        950..=994 => 11 + rng.below(90) as u32,
        _ => 101 + rng.below(1900) as u32,
    }
}

/// Syllables for made-up words. Three of them make one word: 40 * 40 * 40
/// combinations, far more than the 5,000 that are used.
const SYLLABLES: [&str; 40] = [
    "ba", "be", "bo", "ka", "ke", "ki", "ko", "da", "de", "di", "do", "fa", "fe", "fo", "ga", "go",
    "ha", "he", "hi", "ho", "la", "le", "li", "lo", "ma", "me", "mi", "mo", "na", "ne", "no", "pa",
    "pe", "po", "ra", "re", "ri", "sa", "se", "ta",
];

/// A made-up vocabulary where word number `n` (counting from 0) is used
/// about 1 / (n + 1) as often as word 0, which is how real mail behaves: a
/// few words everywhere, most words almost nowhere. Used by `bench search`
/// only; the plain generator above is left as it was.
pub struct Zipf {
    words: Vec<String>,
    /// Running total of the weights, for picking a word by one random number.
    totals: Vec<u64>,
}

impl Zipf {
    pub const SIZE: usize = 5_000;

    pub fn new() -> Self {
        let words: Vec<String> = (0..Self::SIZE)
            .map(|i| {
                format!(
                    "{}{}{}",
                    SYLLABLES[i % 40],
                    SYLLABLES[(i / 40) % 40],
                    SYLLABLES[(i / 1_600) % 40]
                )
            })
            .collect();
        let mut sum = 0u64;
        let totals = (0..Self::SIZE)
            .map(|i| {
                sum += 1_000_000 / (i as u64 + 1);
                sum
            })
            .collect();
        Self { words, totals }
    }

    /// Word number `n` (0 is the most common).
    pub fn word(&self, n: usize) -> &str {
        &self.words[n.min(Self::SIZE - 1)]
    }

    pub fn pick(&self, rng: &mut Rng) -> &str {
        let total = self.totals[Self::SIZE - 1];
        let r = rng.below(total);
        &self.words[self.totals.partition_point(|&t| t <= r)]
    }

    /// About `chars` characters of words, with a line break now and then.
    pub fn text(&self, rng: &mut Rng, chars: usize) -> String {
        let mut out = String::with_capacity(chars + 16);
        while out.len() < chars {
            out.push_str(self.pick(rng));
            out.push(if rng.below(12) == 0 { '\n' } else { ' ' });
        }
        out
    }
}
