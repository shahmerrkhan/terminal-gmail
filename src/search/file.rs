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
use super::pack;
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
            uses[w as usize] += 1;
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
        put_var(&mut out, u32::try_from(words.clone().count()).ok()?);
        for w in words {
            put_var(&mut out, rank[w as usize]);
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
    built.index.add_mails_packed(mails);
    Some(built)
}

/// Number the words of a freshly built index again, most used first, as a
/// loaded file has them, so the common ones take the fewest bytes. It goes
/// through the file's own encoding, in memory. False means the index could
/// not be read back and `built` is now empty: build it again.
#[must_use]
pub(crate) fn repack(account_id: i64, built: &mut Built) -> bool {
    match encode(account_id, built) {
        Some(plain) => reload(plain, account_id, built),
        // Not encoded: the index stays as it was.
        None => true,
    }
}

/// Replace `built` with what `plain` holds. The old index is dropped first, so
/// there are never two of them in memory. False leaves `built` empty.
fn reload(plain: Vec<u8>, account_id: i64, built: &mut Built) -> bool {
    *built = Built::default();
    let Some((mut fresh, mails)) = decode(&plain, account_id) else {
        return false;
    };
    drop(plain);
    fresh.index.add_mails_packed(mails);
    *built = fresh;
    true
}

/// Mails to add to an index: ID, conversation, packed word numbers.
type Mails = Vec<(u64, u64, Box<[u8]>)>;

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
    // The index's own number for each word of the file. Given in dictionary
    // order, which is most used first.
    let mut built = Built::default();
    let own: Vec<u32> = dict.iter().map(|w| built.index.word_number(w)).collect();
    drop(dict);
    let mut used = vec![false; built.index.word_number_bound()];
    // Mails come before dates in the file; hold them until the dates are set
    // so each lands in its place at once.
    let nmails = r.count(8 + 8 + 1 + 1 + 1)?;
    let mut batch = Vec::with_capacity(nmails);
    let mut ids = std::collections::HashSet::with_capacity(nmails);
    let mut record = Vec::new();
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
        record.clear();
        for _ in 0..n {
            let rank = usize::try_from(r.var()?).ok()?;
            let number = *own.get(rank)?;
            used[number as usize] = true;
            // Written afresh, never copied: a number stored longer than it
            // needs to be would break phrase matching.
            pack::push(&mut record, number);
        }
        if !ids.insert(id) {
            // A mail twice in one file: damaged.
            return None;
        }
        built.marks.insert(
            id,
            Mark {
                thrid,
                body_state,
                has_body,
            },
        );
        batch.push((id, thrid, Box::from(record.as_slice())));
    }
    let ndates = r.count(16)?;
    for _ in 0..ndates {
        let thrid = r.u64()?;
        let date = r.u64()? as i64;
        built.index.set_thread_date(thrid, date);
    }
    if !r.0.is_empty() {
        return None;
    }
    // Only a damaged file has a word no mail holds.
    built.index.release_unused(&used);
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

    /// The decrypted body of a saved file.
    fn plain_of(path: &Path, key: &SearchKey) -> Vec<u8> {
        let mut bytes = fs::read(path).unwrap();
        let (header, sealed) = bytes.split_at_mut(HEADER_LEN);
        let nonce = Nonce::try_assume_unique_for_key(&header[12..12 + NONCE_LEN]).unwrap();
        let salt: [u8; SALT_LEN] = header[12 + NONCE_LEN..].try_into().unwrap();
        key.key_for(&salt)
            .open_in_place(nonce, Aad::from(&*header), sealed)
            .unwrap()
            .to_vec()
    }

    /// The same body with mails and dates in ID order (they are written in
    /// hash-map order).
    fn in_id_order(plain: &[u8]) -> Vec<u8> {
        let mut r = Reader(plain);
        let mut out = r.take(8).unwrap().to_vec();
        let nwords = r.u32().unwrap();
        put_u32(&mut out, nwords);
        for _ in 0..nwords {
            let len = r.u32().unwrap();
            put_u32(&mut out, len);
            out.extend_from_slice(r.take(len as usize).unwrap());
        }
        let nmails = r.u64().unwrap();
        put_u64(&mut out, nmails);
        let mut mails = Vec::new();
        for _ in 0..nmails {
            let start = r.0;
            let id = r.u64().unwrap();
            r.take(10).unwrap();
            for _ in 0..r.var().unwrap() {
                r.var().unwrap();
            }
            mails.push((id, &start[..start.len() - r.0.len()]));
        }
        mails.sort_unstable();
        for (_, mail) in mails {
            out.extend_from_slice(mail);
        }
        let ndates = r.u64().unwrap();
        put_u64(&mut out, ndates);
        let mut dates: Vec<(u64, u64)> = (0..ndates)
            .map(|_| (r.u64().unwrap(), r.u64().unwrap()))
            .collect();
        assert!(r.0.is_empty());
        dates.sort_unstable();
        for (thrid, date) in dates {
            put_u64(&mut out, thrid);
            put_u64(&mut out, date);
        }
        out
    }

    /// Mails with more than 127 words, many of them used equally often.
    fn many_words() -> Vec<(u64, u64, Vec<String>)> {
        let w = |n: usize| format!("w{n:03}");
        vec![
            (1, 1, (0..200).map(w).collect()),
            (2, 1, (150..200).rev().map(w).collect()),
            (3, 2, [190, 3, 190, 3, 190, 199].map(w).to_vec()),
            (4, 3, (100..140).chain(100..120).map(w).collect()),
        ]
    }

    fn built_from(mails: &[(u64, u64, Vec<String>)]) -> Built {
        let mut built = Built::default();
        // Words that come and go leave free numbers behind.
        built
            .index
            .add_mail(999, 9, vec!["gone".into(), "lost".into()]);
        for (id, thrid, words) in mails {
            built.index.add_mail(*id, *thrid, words.clone());
            built.marks.insert(
                *id,
                Mark {
                    thrid: *thrid,
                    body_state: 2,
                    has_body: true,
                },
            );
        }
        built.index.remove_mail(999);
        for t in 1..=3 {
            built.index.set_thread_date(t, 1_000 - t as i64);
        }
        built
    }

    /// What a save of `built_from(mails)` must hold, worked out from the text.
    fn expected(mails: &[(u64, u64, Vec<String>)]) -> Vec<u8> {
        let mut uses = std::collections::BTreeMap::<&str, usize>::new();
        for word in mails.iter().flat_map(|m| &m.2) {
            *uses.entry(word).or_default() += 1;
        }
        let mut list: Vec<(&str, usize)> = uses.into_iter().collect();
        list.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
        let mut out = Vec::new();
        put_u64(&mut out, 7);
        put_u32(&mut out, list.len() as u32);
        for (word, _) in &list {
            put_u32(&mut out, word.len() as u32);
            out.extend_from_slice(word.as_bytes());
        }
        put_u64(&mut out, mails.len() as u64);
        for (id, thrid, words) in mails {
            put_u64(&mut out, *id);
            put_u64(&mut out, *thrid);
            out.extend_from_slice(&[2, 1]);
            put_var(&mut out, words.len() as u32);
            for word in words {
                let rank = list.iter().position(|w| w.0 == word).unwrap();
                put_var(&mut out, rank as u32);
            }
        }
        put_u64(&mut out, 3);
        for t in 1..=3u64 {
            put_u64(&mut out, t);
            put_u64(&mut out, 1_000 - t);
        }
        out
    }

    #[test]
    fn a_save_holds_exactly_these_bytes() {
        let d = dir("bytes");
        let path = d.join("search.idx");
        let key = pass("hunter two");
        let mails = many_words();
        save(&path, &key, 7, &built_from(&mails)).unwrap();
        assert_eq!(in_id_order(&plain_of(&path, &key)), expected(&mails));
        // And again from the loaded file.
        let back = load(&path, &key, 7).unwrap();
        save(&path, &key, 7, &back).unwrap();
        assert_eq!(in_id_order(&plain_of(&path, &key)), expected(&mails));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn phrases_among_very_many_words_survive_a_save_and_load() {
        let d = dir("manywords");
        let path = d.join("search.idx");
        let key = pass("hunter two");
        let word = |n: usize| format!("v{n}");
        let mut mails: Vec<Vec<usize>> = (0..100)
            .map(|m| (m * 200..(m + 1) * 200).collect())
            .collect();
        // Mails that mix low and high numbers around the size edges.
        let edges = [0, 1, 126, 127, 128, 129, 16_383, 16_384, 16_385, 19_999];
        for m in 0..40 {
            mails.push(
                (0..30)
                    .map(|i| edges[(i * 7 + m * (i + 3)) % edges.len()])
                    .collect(),
            );
        }
        let mut built = Built::default();
        let mut old = crate::search::reference::index::Index::new();
        for (i, mail) in mails.iter().enumerate() {
            let text: Vec<String> = mail.iter().map(|n| word(*n)).collect();
            let (id, thrid) = (i as u64 + 1, i as u64 % 50 + 1);
            built.index.add_mail(id, thrid, text.clone());
            old.add_mail(id, thrid, text);
        }
        for t in 1..=50 {
            built.index.set_thread_date(t, (t % 7) as i64);
            old.set_thread_date(t, (t % 7) as i64);
        }
        save(&path, &key, 1, &built).unwrap();
        let back = load(&path, &key, 1).unwrap();
        let mut queries: Vec<Vec<usize>> = Vec::new();
        for a in edges {
            for b in edges {
                queries.push(vec![a, b]);
            }
        }
        for mail in &mails {
            queries.push(mail[..3].to_vec());
            queries.push(mail[mail.len() - 3..].to_vec());
        }
        let mut found = 0;
        for q in queries {
            let text: Vec<String> = q.iter().map(|n| word(*n)).collect();
            let text: Vec<&str> = text.iter().map(String::as_str).collect();
            let want = old.phrase(&text);
            found += usize::from(!want.is_empty());
            assert_eq!(built.index.phrase(&text), want, "{q:?}");
            assert_eq!(back.index.phrase(&text), want, "{q:?} after load");
        }
        assert!(found > 200);
        let _ = fs::remove_dir_all(&d);
    }

    /// A file body with these words and mails (ID, ranks), written by hand.
    fn crafted(words: &[&str], mails: &[(u64, &[u32])]) -> Vec<u8> {
        let mut out = Vec::new();
        put_u64(&mut out, 1);
        put_u32(&mut out, words.len() as u32);
        for word in words {
            put_u32(&mut out, word.len() as u32);
            out.extend_from_slice(word.as_bytes());
        }
        put_u64(&mut out, mails.len() as u64);
        for (id, ranks) in mails {
            put_u64(&mut out, *id);
            put_u64(&mut out, *id);
            out.extend_from_slice(&[2, 1]);
            put_var(&mut out, ranks.len() as u32);
            for rank in *ranks {
                put_var(&mut out, *rank);
            }
        }
        put_u64(&mut out, 0);
        out
    }

    fn opened(plain: &[u8]) -> Built {
        let (mut built, mails) = decode(plain, 1).unwrap();
        built.index.add_mails_packed(mails);
        built
    }

    #[test]
    fn a_loaded_index_numbers_words_in_dictionary_order() {
        let built = opened(&crafted(&["cc", "aa", "bb"], &[(1, &[2, 0, 1])]));
        for (number, word) in ["cc", "aa", "bb"].into_iter().enumerate() {
            assert_eq!(built.index.word_text(number as u32), word);
        }
    }

    #[test]
    fn a_word_no_mail_uses_is_not_kept() {
        let built = opened(&crafted(&["aa", "unused", "bb"], &[(1, &[0, 2])]));
        assert_eq!(built.index.word_count(), 2);
        assert!(built.index.prefix("u").is_empty());
        assert_eq!(built.index.phrase(&["aa", "bb"]), vec![1]);
    }

    #[test]
    fn a_word_twice_in_the_dictionary_is_merged() {
        // The second "aa" shifts every later number.
        let plain = crafted(&["aa", "aa", "bb", "cc"], &[(1, &[0, 2, 3]), (2, &[1, 3])]);
        let built = opened(&plain);
        assert_eq!(built.index.word_count(), 3);
        assert_eq!(built.index.word("aa").len(), 2);
        assert_eq!(built.index.phrase(&["bb", "cc"]), vec![1]);
        assert_eq!(built.index.phrase(&["aa", "cc"]), vec![2]);
    }

    #[test]
    fn a_number_stored_too_long_still_matches_phrases() {
        let mut plain = crafted(&["aa", "bb"], &[(1, &[0, 1])]);
        // Rewrite the two one-byte ranks, before the dates count, as longer ones.
        let at = plain.len() - 8 - 2;
        plain.splice(at..at + 2, [0x80, 0x00, 0x81, 0x00]);
        let built = opened(&plain);
        assert_eq!(built.index.phrase(&["aa", "bb"]), vec![1]);
        assert_eq!(built.index.record_bytes(), 2);
    }

    #[test]
    fn a_copy_that_cannot_be_read_back_leaves_an_empty_index() {
        let mut built = sample();
        assert!(!reload(vec![1, 2, 3], 1, &mut built));
        assert_eq!(built.index.mail_count(), 0);
        assert!(built.marks.is_empty());
    }

    #[test]
    fn repacking_keeps_answers_marks_and_the_saved_bytes() {
        let d = dir("repack");
        let path = d.join("search.idx");
        let key = pass("hunter two");
        let mails = many_words();
        let mut built = built_from(&mails);
        let before = built.index.record_bytes();
        let marks = built.marks.clone();
        let mut old = crate::search::reference::index::Index::new();
        for (id, thrid, words) in &mails {
            old.add_mail(*id, *thrid, words.clone());
        }
        for t in 1..=3 {
            old.set_thread_date(t, 1_000 - t as i64);
        }
        assert!(repack(7, &mut built));
        assert!(built.index.record_bytes() <= before);
        assert_eq!(built.marks, marks);
        save(&path, &key, 7, &built).unwrap();
        assert_eq!(in_id_order(&plain_of(&path, &key)), expected(&mails));
        let check = |built: &Built, old: &crate::search::reference::index::Index| {
            let words = ["w003", "w100", "w101", "w190", "w199", "new"];
            assert_eq!(built.index.all_threads(), old.all_threads());
            for a in words {
                assert_eq!(built.index.word(a), old.word(a));
                assert_eq!(built.index.prefix(&a[..2]), old.prefix(&a[..2]));
                for b in words {
                    assert_eq!(built.index.all_of(&[a, b]), old.all_of(&[a, b]));
                    assert_eq!(built.index.any_of(&[a, b]), old.any_of(&[a, b]));
                    assert_eq!(built.index.phrase(&[a, b]), old.phrase(&[a, b]));
                }
            }
        };
        check(&built, &old);
        let text: Vec<String> = ["new", "w003", "w190"].map(str::to_string).to_vec();
        built.index.add_mail(5, 2, text.clone());
        old.add_mail(5, 2, text.clone());
        built.index.update_mail(1, text.clone());
        old.update_mail(1, text);
        built.index.remove_mail(2);
        old.remove_mail(2);
        built.index.set_thread_date(2, 5_000);
        old.set_thread_date(2, 5_000);
        check(&built, &old);
        let _ = fs::remove_dir_all(&d);
    }
}
