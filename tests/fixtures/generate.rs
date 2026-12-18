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
