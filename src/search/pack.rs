//! A mail's word numbers packed into bytes: 7 bits a byte, low part first,
//! the high bit set while more bytes follow (LEB128). A byte below 0x80
//! therefore ends a number.

use memchr::memmem::Finder;

/// Append one number: 1 to 5 bytes.
pub(crate) fn push(out: &mut Vec<u8>, mut n: u32) {
    while n >= 0x80 {
        out.push((n & 0x7f) as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

/// The numbers of a record written by `push`.
pub(crate) fn numbers(bytes: &[u8]) -> Numbers<'_> {
    Numbers(bytes.iter())
}

#[derive(Clone)]
pub(crate) struct Numbers<'a>(std::slice::Iter<'a, u8>);

impl Iterator for Numbers<'_> {
    type Item = u32;

    #[inline]
    fn next(&mut self) -> Option<u32> {
        let mut byte = *self.0.next()?;
        let mut n = u32::from(byte & 0x7f);
        let mut shift = 7;
        while byte >= 0x80 {
            byte = *self.0.next()?;
            n |= u32::from(byte & 0x7f) << shift;
            shift += 7;
        }
        Some(n)
    }

    /// Without unpacking: the end bytes are counted.
    fn count(self) -> usize {
        count(self.0.as_slice())
    }
}

/// A record holding these numbers, with no spare room.
pub(crate) fn record(words: &[u32]) -> Box<[u8]> {
    let mut out = Vec::with_capacity(words.len() * 2);
    for &word in words {
        push(&mut out, word);
    }
    out.into_boxed_slice()
}

/// How many numbers a record holds.
pub(crate) fn count(bytes: &[u8]) -> usize {
    bytes.iter().filter(|&&b| b < 0x80).count()
}

/// A run of word numbers to look for in records.
pub(crate) struct Phrase(Finder<'static>);

impl Phrase {
    pub(crate) fn new(words: &[u32]) -> Phrase {
        Phrase(Finder::new(&record(words)).into_owned())
    }

    /// Whether the words appear in the record, next to each other and in
    /// order. An empty phrase never does.
    pub(crate) fn is_in(&self, record: &[u8]) -> bool {
        if self.0.needle().is_empty() {
            return false;
        }
        let mut from = 0;
        while let Some(found) = self.0.find(&record[from..]) {
            let at = from + found;
            // A hit that starts inside a longer number does not count. The
            // next one may overlap it.
            if at == 0 || record[at - 1] < 0x80 {
                return true;
            }
            from = at + 1;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both sides of every change in length.
    const EDGES: [u32; 10] = [
        0,
        127,
        128,
        16_383,
        16_384,
        2_097_151,
        2_097_152,
        268_435_455,
        268_435_456,
        u32::MAX,
    ];

    /// Small xorshift so the test needs no extra crate and is repeatable.
    struct Rng(u64);

    impl Rng {
        fn below(&mut self, n: usize) -> usize {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            (self.0 % n as u64) as usize
        }
    }

    #[test]
    fn numbers_round_trip() {
        for (word, len) in EDGES.into_iter().zip([1, 1, 2, 2, 3, 3, 4, 4, 5, 5]) {
            let bytes = record(&[word]);
            assert_eq!(bytes.len(), len, "{word}");
            assert_eq!(numbers(&bytes).collect::<Vec<_>>(), [word]);
        }
        let bytes = record(&EDGES);
        assert_eq!(numbers(&bytes).collect::<Vec<_>>(), EDGES);
        assert_eq!(count(&bytes), EDGES.len());
    }

    #[test]
    fn matches_like_plain_windows() {
        // 1 is the last byte of 128, and 0x80 0x01 is inside longer numbers.
        let mut pool = EDGES.to_vec();
        pool.extend([1, 2, 129, 255, 256, 16_385]);
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut found, mut missed) = (0, 0);
        for _ in 0..50_000 {
            // A few words a round, so there are many repeats.
            let few: Vec<u32> = (0..1 + rng.below(4))
                .map(|_| pool[rng.below(pool.len())])
                .collect();
            let words: Vec<u32> = (0..rng.below(24))
                .map(|_| few[rng.below(few.len())])
                .collect();
            let phrase: Vec<u32> = (0..1 + rng.below(4))
                .map(|_| few[rng.below(few.len())])
                .collect();
            let plain = words.windows(phrase.len()).any(|w| w == phrase);
            let bytes = record(&words);
            assert_eq!(
                Phrase::new(&phrase).is_in(&bytes),
                plain,
                "{phrase:?} in {words:?}"
            );
            assert_eq!(count(&bytes), words.len());
            if plain {
                found += 1;
            } else {
                missed += 1;
            }
        }
        assert!(found > 1000 && missed > 1000, "{found} {missed}");
    }

    #[test]
    fn a_real_hit_overlapping_a_rejected_one_is_found() {
        // 80 01 01 01: the hit at 1 starts inside 128, the one at 2 is real.
        assert!(Phrase::new(&[1, 1]).is_in(&record(&[128, 1, 1])));
        assert!(!Phrase::new(&[1, 1]).is_in(&record(&[128, 1])));
        assert!(!Phrase::new(&[1]).is_in(&record(&[128])));
    }

    #[test]
    fn ends_and_odd_sizes() {
        let bytes = record(&[300, 5, 16_384]);
        assert!(Phrase::new(&[300, 5]).is_in(&bytes));
        assert!(Phrase::new(&[5, 16_384]).is_in(&bytes));
        assert!(Phrase::new(&[300, 5, 16_384]).is_in(&bytes));
        assert!(!Phrase::new(&[300, 5, 16_384, 1]).is_in(&bytes));
        assert!(!Phrase::new(&[]).is_in(&bytes));
        assert!(!Phrase::new(&[]).is_in(&[]));
        assert!(!Phrase::new(&[0]).is_in(&[]));
        assert_eq!(numbers(&[]).next(), None);
        assert_eq!(count(&[]), 0);
    }
}
