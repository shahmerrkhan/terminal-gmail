//! The saved index: one encrypted file next to the database. It is written
//! whole to `search.idx.new` and then renamed over `search.idx`, so a crash
//! leaves the old file or the new one, never half of each. The header (magic,
//! format number, nonce, salt) is not secret but is authenticated. Anything wrong
//! with a file (cut short, damaged, wrong key, other format, other account)
//! makes `load` answer `None`, and the caller rebuilds; nothing is reported
//! and nothing from the file is logged.

use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use ring::aead::{self, Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::{hkdf, pbkdf2};

use super::build::{Built, Mark};
use crate::secrets::DbKey;

const MAGIC: &[u8; 8] = b"TGMSIDX\0";
/// Bump when the layout changes. An older or newer file is rebuilt.
pub const FORMAT: u32 = 3;
const NONCE_LEN: usize = 12;
const SALT_LEN: usize = 16;
const HEADER_LEN: usize = 8 + 4 + NONCE_LEN + SALT_LEN;
/// PBKDF2 rounds used when a passphrase is set.
pub const STRETCH_ROUNDS: u32 = 600_000;
/// A small round count so tests stay fast.
#[cfg(test)]
pub(crate) const TEST_ROUNDS: u32 = 1_000;
/// The label that makes this key different from every other use of the
/// database key.
const CONTEXT: &[u8] = b"terminal-gmail search index file v1";

/// The key of the index file, derived from the database key. With a typed
/// passphrase the key is stretched with PBKDF2 and a salt that is new on
/// every save; with a random keyring key it is not.
pub struct SearchKey {
    secret: Vec<u8>,
    rounds: Option<NonZeroU32>,
}

struct Len32;

impl hkdf::KeyType for Len32 {
    fn len(&self) -> usize {
        32
    }
}

fn hkdf_key(material: &[u8]) -> LessSafeKey {
    let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, b"terminal-gmail");
    let prk = salt.extract(material);
    let mut bytes = [0u8; 32];
    // Cannot fail: 32 bytes is far below the limit of HKDF-SHA256.
    if let Ok(okm) = prk.expand(&[CONTEXT], Len32) {
        let _ = okm.fill(&mut bytes);
    }
    UnboundKey::new(&CHACHA20_POLY1305, &bytes)
        .map(LessSafeKey::new)
        .unwrap_or_else(|_| unreachable!("a 32-byte key fits ChaCha20-Poly1305"))
}

impl SearchKey {
    /// `rounds` is the PBKDF2 round count, used only for a passphrase key.
    /// Production passes [`STRETCH_ROUNDS`]; tests pass a small number.
    pub fn derive(db: &DbKey, rounds: u32) -> Self {
        Self {
            secret: db.pragma_literal().as_bytes().to_vec(),
            rounds: if db.is_passphrase() {
                NonZeroU32::new(rounds)
            } else {
                None
            },
        }
    }

    /// The key for a file with this salt.
    fn key_for(&self, salt: &[u8; SALT_LEN]) -> LessSafeKey {
        match self.rounds {
            None => hkdf_key(&self.secret),
            Some(rounds) => {
                let mut stretched = [0u8; 32];
                pbkdf2::derive(
                    pbkdf2::PBKDF2_HMAC_SHA256,
                    rounds,
                    salt,
                    &self.secret,
                    &mut stretched,
                );
                let key = hkdf_key(&stretched);
                stretched.fill(0);
                key
            }
        }
    }

    fn is_stretched(&self) -> bool {
        self.rounds.is_some()
    }
}

impl Drop for SearchKey {
    fn drop(&mut self) {
        self.secret.fill(0);
        std::hint::black_box(&self.secret);
    }
}

impl std::fmt::Debug for SearchKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SearchKey(..)")
    }
}

pub(crate) fn new_path(path: &Path) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_owned();
    name.push(".new");
    PathBuf::from(name)
}

// ---- writing ---------------------------------------------------------

fn put_u32(out: &mut Vec<u8>, n: u32) {
    out.extend_from_slice(&n.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, n: u64) {
    out.extend_from_slice(&n.to_le_bytes());
}

/// A number in 1 to 5 bytes: 7 bits at a time, low part first, the top bit
/// of a byte says more follows.
fn put_var(out: &mut Vec<u8>, mut n: u32) {
    while n >= 0x80 {
        out.push((n & 0x7f) as u8 | 0x80);
        n >>= 7;
    }
    out.push(n as u8);
}

fn encode(account_id: i64, built: &Built) -> Option<Vec<u8>> {
    // Words used most come first in the dictionary, so they take one byte
    // in a mail instead of two.
    let mut uses: Vec<u32> = vec![0; built.index.word_number_bound()];
    for (_, _, words) in built.index.mails() {
        for w in words {
            uses[*w as usize] += 1;
        }
    }
    let mut list: Vec<(u32, &str)> = built.index.dictionary().collect();
    list.sort_by(|a, b| {
        uses[b.0 as usize]
            .cmp(&uses[a.0 as usize])
            .then(a.1.cmp(b.1))
    });
    // The file counts its words from 0 with no gaps; the index may have gaps.
    let mut rank: Vec<u32> = vec![u32::MAX; uses.len()];
    for (i, (id, _)) in list.iter().enumerate() {
        rank[*id as usize] = u32::try_from(i).ok()?;
    }
    let mut out = Vec::new();
    put_u64(&mut out, account_id as u64);
    put_u32(&mut out, u32::try_from(list.len()).ok()?);
    for (_, w) in &list {
        put_u32(&mut out, u32::try_from(w.len()).ok()?);
        out.extend_from_slice(w.as_bytes());
    }
    put_u64(&mut out, built.index.mail_count() as u64);
    for (id, thrid, words) in built.index.mails() {
        let mark = built.marks.get(&id).copied().unwrap_or(Mark {
            thrid,
            body_state: 0,
            has_body: false,
        });
        put_u64(&mut out, id);
        put_u64(&mut out, thrid);
        out.push(mark.body_state);
        out.push(u8::from(mark.has_body));
        put_var(&mut out, u32::try_from(words.len()).ok()?);
        for w in words {
            put_var(&mut out, rank[*w as usize]);
        }
    }
    let dates: Vec<(u64, i64)> = built.index.dates().collect();
    put_u64(&mut out, dates.len() as u64);
    for (thrid, date) in dates {
        put_u64(&mut out, thrid);
        put_u64(&mut out, date as u64);
    }
    Some(out)
}

/// Write `search.idx.new` (mode 0600 where modes exist), flushed to disk.
/// Returns its path. The old file is untouched.
pub fn write_new(
    path: &Path,
    key: &SearchKey,
    account_id: i64,
    built: &Built,
) -> io::Result<PathBuf> {
    let too_big = || io::Error::other("index too big to save");
    let mut body = encode(account_id, built).ok_or_else(too_big)?;
    let mut nonce_bytes = [0u8; NONCE_LEN];
    getrandom::fill(&mut nonce_bytes).map_err(|_| io::Error::other("no random numbers"))?;
    // A new salt on every save. Without a passphrase there is no stretching
    // and the salt is all zeros.
    let mut salt = [0u8; SALT_LEN];
    if key.is_stretched() {
        getrandom::fill(&mut salt).map_err(|_| io::Error::other("no random numbers"))?;
    }
    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend_from_slice(MAGIC);
    header.extend_from_slice(&FORMAT.to_le_bytes());
    header.extend_from_slice(&nonce_bytes);
    header.extend_from_slice(&salt);
    key.key_for(&salt)
        .seal_in_place_append_tag(
            Nonce::assume_unique_for_key(nonce_bytes),
            Aad::from(&header),
            &mut body,
        )
        .map_err(|_| io::Error::other("could not encrypt the index"))?;

    let temp = new_path(path);
    // A leftover from a crash: start clean so the mode below applies.
    match fs::remove_file(&temp) {
        Ok(()) => {}
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options.open(&temp)?;
    file.write_all(&header)?;
    file.write_all(&body)?;
    file.sync_all()?;
    Ok(temp)
}

/// The small file whose lock a save holds: `search.idx.lock`.
pub(crate) fn lock_path(path: &Path) -> PathBuf {
    let mut name: OsString = path.as_os_str().to_owned();
    name.push(".lock");
    PathBuf::from(name)
}

/// Save the index: write the new file, then rename it into place. Holds the
/// lock for the whole write, so two savers (two windows) take turns instead
/// of fighting over `search.idx.new`. A second saver waits for the first.
pub fn save(path: &Path, key: &SearchKey, account_id: i64, built: &Built) -> io::Result<()> {
    let lock = crate::platform::open_lock_file(&lock_path(path))?;
    lock.lock()?;
    // The lock is let go when `lock` is dropped, however this ends.
    let temp = write_new(path, key, account_id, built)?;
    fs::rename(&temp, path)
}

// ---- reading ---------------------------------------------------------

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take(&mut self, n: usize) -> Option<&'a [u8]> {
        let (head, rest) = self.0.split_at_checked(n)?;
        self.0 = rest;
        Some(head)
    }

    fn u8(&mut self) -> Option<u8> {
        self.take(1).map(|b| b[0])
    }

    fn u32(&mut self) -> Option<u32> {
        Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
    }

    fn u64(&mut self) -> Option<u64> {
        Some(u64::from_le_bytes(self.take(8)?.try_into().ok()?))
    }

    /// A number written by `put_var`. Longer than 5 bytes, or too big for 32
    /// bits, is damage.
    fn var(&mut self) -> Option<u32> {
        let mut n: u32 = 0;
        for shift in (0..35).step_by(7) {
            let byte = self.u8()?;
            n |= u32::from(byte & 0x7f).checked_shl(shift)?;
            if shift == 28 && byte > 0x0f {
                return None;
            }
            if byte & 0x80 == 0 {
                return Some(n);
            }
        }
        None
    }

    /// A count of items that each take at least `each` bytes: it cannot be
    /// more than what is left.
    fn count(&mut self, each: usize) -> Option<usize> {
        let n = usize::try_from(self.u64()?).ok()?;
        (n <= self.0.len() / each).then_some(n)
    }
}

/// Load the saved index. `None` for any problem at all.
pub fn load(path: &Path, key: &SearchKey, account_id: i64) -> Option<Built> {
    let mut bytes = fs::read(path).ok()?;
    if bytes.len() < HEADER_LEN + aead::CHACHA20_POLY1305.tag_len() {
        return None;
    }
    let (header, sealed) = bytes.split_at_mut(HEADER_LEN);
    if &header[..8] != MAGIC || header[8..12] != FORMAT.to_le_bytes() {
        return None;
    }
    let nonce = Nonce::try_assume_unique_for_key(&header[12..12 + NONCE_LEN]).ok()?;
    let salt: [u8; SALT_LEN] = header[12 + NONCE_LEN..].try_into().ok()?;
    let plain = key
        .key_for(&salt)
        .open_in_place(nonce, Aad::from(&*header), sealed)
        .ok()?;
    let (mut built, mails) = decode(plain, account_id)?;
    // The decrypted file is not needed while the word lists are made.
    drop(bytes);
    built.index.add_mails_numbers(mails);
    Some(built)
}

/// Mails to add to an index: ID, conversation, word numbers.
type Mails = Vec<(u64, u64, Vec<u32>)>;

/// The file's contents: an index that has the dates and words, and the mails
/// still to be added to it.
fn decode(plain: &[u8], account_id: i64) -> Option<(Built, Mails)> {
    let mut r = Reader(plain);
    if r.u64()? != account_id as u64 {
        return None;
    }
    let nwords = usize::try_from(r.u32()?).ok()?;
    if nwords > r.0.len() / 4 {
        return None;
    }
    let mut dict: Vec<String> = Vec::with_capacity(nwords);
    for _ in 0..nwords {
        let len = usize::try_from(r.u32()?).ok()?;
        dict.push(String::from_utf8(r.take(len)?.to_vec()).ok()?);
    }
    // Mails come before dates in the file; hold them until the dates are set
    // so each lands in its place at once.
    struct Row {
        id: u64,
        mark: Mark,
        /// Numbers in the file's dictionary, until the index gives its own.
        words: Vec<u32>,
    }
    let nmails = r.count(8 + 8 + 1 + 1 + 1)?;
    let mut rows = Vec::with_capacity(nmails);
    for _ in 0..nmails {
        let id = r.u64()?;
        let thrid = r.u64()?;
        let body_state = r.u8()?;
        let has_body = match r.u8()? {
            0 => false,
            1 => true,
            _ => return None,
        };
        let n = usize::try_from(r.var()?).ok()?;
        if n > r.0.len() {
            return None;
        }
        let mut words = Vec::with_capacity(n);
        for _ in 0..n {
            let number = r.var()?;
            if usize::try_from(number).ok()? >= dict.len() {
                return None;
            }
            words.push(number);
        }
        rows.push(Row {
            id,
            mark: Mark {
                thrid,
                body_state,
                has_body,
            },
            words,
        });
    }
    let ndates = r.count(16)?;
    let mut built = Built::default();
    for _ in 0..ndates {
        let thrid = r.u64()?;
        let date = r.u64()? as i64;
        built.index.set_thread_date(thrid, date);
    }
    if !r.0.is_empty() {
        return None;
    }
    // The index's own number for each word of the file, given on first use.
    let mut own: Vec<Option<u32>> = vec![None; dict.len()];
    let mut batch = Vec::with_capacity(rows.len());
    let mut ids = std::collections::HashSet::with_capacity(rows.len());
    for mut row in rows {
        if !ids.insert(row.id) {
            // A mail twice in one file: damaged.
            return None;
        }
        for number in &mut row.words {
            let slot = &mut own[*number as usize];
            *number = match *slot {
                Some(id) => id,
                None => {
                    let id = built.index.word_number(&dict[*number as usize]);
                    *slot = Some(id);
                    id
                }
            };
        }
        built.marks.insert(row.id, row.mark);
        batch.push((row.id, row.mark.thrid, row.words));
    }
    Some((built, batch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secrets::{key_from_passphrase, raw_key};

    fn sample() -> Built {
        let mut built = Built::default();
        built
            .index
            .add_mail(10, 1, vec!["zebra".into(), "quartz".into()]);
        built.index.set_thread_date(1, 1_600_000_000);
        built.marks.insert(
            10,
            Mark {
                thrid: 1,
                body_state: 2,
                has_body: true,
            },
        );
        built
    }

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("tg-file-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn pass(text: &str) -> SearchKey {
        SearchKey::derive(&key_from_passphrase(text).unwrap(), TEST_ROUNDS)
    }

    fn salt_of(path: &Path) -> Vec<u8> {
        let bytes = fs::read(path).unwrap();
        bytes[12 + NONCE_LEN..HEADER_LEN].to_vec()
    }

    #[test]
    fn a_passphrase_file_saves_and_loads_the_same() {
        let d = dir("same");
        let path = d.join("search.idx");
        let key = pass("hunter two");
        save(&path, &key, 1, &sample()).unwrap();
        let back = load(&path, &key, 1).unwrap();
        assert_eq!(back.index.word("zebra"), sample().index.word("zebra"));
        assert_eq!(back.index.word("quartz"), vec![1]);
        assert_eq!(back.index.mail_count(), 1);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_saved_index_with_gaps_in_its_word_numbers_loads_the_same() {
        let d = dir("gaps");
        let path = d.join("search.idx");
        let key = pass("hunter two");
        let mut built = sample();
        let ws = |t: &str| t.split(' ').map(str::to_string).collect::<Vec<_>>();
        built.index.add_mail(11, 2, ws("red apple pie"));
        built.index.add_mail(12, 2, ws("only here"));
        built.index.add_mail(13, 3, ws("apple red pie pie"));
        built.index.set_thread_date(2, 5);
        built.index.set_thread_date(3, 9);
        // Frees the numbers of "only" and "here"; the next new words reuse them.
        built.index.remove_mail(12);
        built.index.add_mail(14, 3, ws("fresh words"));
        save(&path, &key, 1, &built).unwrap();
        let back = load(&path, &key, 1).unwrap();
        for q in [
            vec!["apple"],
            vec!["pie"],
            vec!["fresh"],
            vec!["only"],
            vec!["zebra"],
        ] {
            assert_eq!(back.index.word(q[0]), built.index.word(q[0]));
        }
        assert_eq!(
            back.index.phrase(&["red", "apple"]),
            built.index.phrase(&["red", "apple"])
        );
        assert_eq!(back.index.phrase(&["pie", "pie"]), vec![3]);
        assert_eq!(back.index.prefix("f"), built.index.prefix("f"));
        assert_eq!(back.index.all_threads(), built.index.all_threads());
        assert_eq!(back.index.mail_count(), built.index.mail_count());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn numbers_in_the_file_round_trip_and_a_bad_one_is_refused() {
        for n in [
            0,
            1,
            127,
            128,
            16_383,
            16_384,
            2_097_151,
            2_097_152,
            u32::MAX,
        ] {
            let mut out = Vec::new();
            put_var(&mut out, n);
            assert_eq!(
                out.len(),
                if n < 128 {
                    1
                } else if n < 16_384 {
                    2
                } else {
                    out.len()
                }
            );
            let mut r = Reader(&out);
            assert_eq!(r.var(), Some(n));
            assert!(r.0.is_empty());
        }
        // Too many bytes, too big for 32 bits, and cut short.
        assert_eq!(Reader(&[0x80, 0x80, 0x80, 0x80, 0x80, 0x01]).var(), None);
        assert_eq!(Reader(&[0xff, 0xff, 0xff, 0xff, 0x1f]).var(), None);
        assert_eq!(Reader(&[0x80, 0x80]).var(), None);
        assert_eq!(Reader(&[]).var(), None);
    }

    #[test]
    fn a_file_in_the_old_format_is_rebuilt_not_read() {
        let d = dir("oldformat");
        let path = d.join("search.idx");
        save(&path, &pass("right"), 1, &sample()).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        assert_eq!(bytes[8..12], FORMAT.to_le_bytes());
        bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
        fs::write(&path, &bytes).unwrap();
        assert!(load(&path, &pass("right"), 1).is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn savers_at_once_take_turns_and_leave_one_good_file() {
        let d = dir("race");
        let path = d.join("search.idx");
        let key = std::sync::Arc::new(pass("hunter two"));
        let mut savers = Vec::new();
        for _ in 0..8 {
            let (path, key) = (path.clone(), std::sync::Arc::clone(&key));
            savers.push(std::thread::spawn(move || {
                for _ in 0..4 {
                    save(&path, &key, 1, &sample())?;
                }
                Ok::<(), io::Error>(())
            }));
        }
        for saver in savers {
            saver.join().unwrap().unwrap();
        }
        let back = load(&path, &key, 1).unwrap();
        assert_eq!(back.index.word("quartz"), vec![1]);
        assert!(!new_path(&path).exists());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_save_lets_go_of_its_lock() {
        let d = dir("unlock");
        let path = d.join("search.idx");
        save(&path, &pass("hunter two"), 1, &sample()).unwrap();
        let again = crate::platform::open_lock_file(&lock_path(&path)).unwrap();
        assert!(again.try_lock().is_ok());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn two_salts_give_two_keys() {
        let key = pass("hunter two");
        let (a, b) = ([1u8; SALT_LEN], [2u8; SALT_LEN]);
        let seal = |salt: &[u8; SALT_LEN]| {
            let mut data = b"same text".to_vec();
            key.key_for(salt)
                .seal_in_place_append_tag(
                    Nonce::assume_unique_for_key([0; NONCE_LEN]),
                    Aad::empty(),
                    &mut data,
                )
                .unwrap();
            data
        };
        assert_ne!(seal(&a), seal(&b));
        assert_eq!(seal(&a), seal(&a));
    }

    #[test]
    fn every_save_has_a_new_salt() {
        let d = dir("salts");
        let path = d.join("search.idx");
        let key = pass("hunter two");
        save(&path, &key, 1, &sample()).unwrap();
        let first = salt_of(&path);
        save(&path, &key, 1, &sample()).unwrap();
        let second = salt_of(&path);
        assert_eq!(first.len(), SALT_LEN);
        assert_ne!(first, second);
        assert_ne!(first, vec![0u8; SALT_LEN]);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_wrong_passphrase_or_old_format_is_missing() {
        let d = dir("missing");
        let path = d.join("search.idx");
        save(&path, &pass("right"), 1, &sample()).unwrap();
        assert!(load(&path, &pass("wrong"), 1).is_none());
        // Old format: format number 1 and the old, shorter header.
        let mut old = fs::read(&path).unwrap();
        old[8..12].copy_from_slice(&1u32.to_le_bytes());
        old.drain(12 + NONCE_LEN..HEADER_LEN);
        fs::write(&path, &old).unwrap();
        assert!(load(&path, &pass("right"), 1).is_none());
        // Short garbage after the header must not panic either.
        fs::write(&path, &old[..20]).unwrap();
        assert!(load(&path, &pass("right"), 1).is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn without_a_passphrase_there_is_no_stretching() {
        let d = dir("raw");
        let path = d.join("search.idx");
        let raw = raw_key(&"ab".repeat(32));
        let key = SearchKey::derive(&raw, TEST_ROUNDS);
        assert!(!key.is_stretched());
        save(&path, &key, 1, &sample()).unwrap();
        assert_eq!(salt_of(&path), vec![0u8; SALT_LEN]);
        // The key does not depend on the round count.
        let other = SearchKey::derive(&raw, 5);
        assert!(load(&path, &other, 1).is_some());
        let _ = fs::remove_dir_all(&d);
    }
}
