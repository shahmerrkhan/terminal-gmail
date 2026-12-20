//! The saved index: one encrypted file next to the database. It is written
//! whole to `search.idx.new` and then renamed over `search.idx`, so a crash
//! leaves the old file or the new one, never half of each. The header (magic,
//! format number, nonce) is not secret but is authenticated. Anything wrong
//! with a file (cut short, damaged, wrong key, other format, other account)
//! makes `load` answer `None`, and the caller rebuilds; nothing is reported
//! and nothing from the file is logged.

use std::collections::HashMap;
use std::ffi::OsString;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use ring::aead::{self, Aad, CHACHA20_POLY1305, LessSafeKey, Nonce, UnboundKey};
use ring::hkdf;

use super::build::{Built, Mark};
use crate::secrets::DbKey;

const MAGIC: &[u8; 8] = b"TGMSIDX\0";
/// Bump when the layout changes. An older or newer file is rebuilt.
pub const FORMAT: u32 = 1;
const NONCE_LEN: usize = 12;
const HEADER_LEN: usize = 8 + 4 + NONCE_LEN;
/// The label that makes this key different from every other use of the
/// database key.
const CONTEXT: &[u8] = b"terminal-gmail search index file v1";

/// The key of the index file, derived from the database key.
pub struct SearchKey(LessSafeKey);

struct Len32;

impl hkdf::KeyType for Len32 {
    fn len(&self) -> usize {
        32
    }
}

impl SearchKey {
    pub fn derive(db: &DbKey) -> Self {
        let salt = hkdf::Salt::new(hkdf::HKDF_SHA256, b"terminal-gmail");
        let prk = salt.extract(db.pragma_literal().as_bytes());
        let mut bytes = [0u8; 32];
        // Cannot fail: 32 bytes is far below the limit of HKDF-SHA256.
        if let Ok(okm) = prk.expand(&[CONTEXT], Len32) {
            let _ = okm.fill(&mut bytes);
        }
        let key = UnboundKey::new(&CHACHA20_POLY1305, &bytes)
            .map(LessSafeKey::new)
            .unwrap_or_else(|_| unreachable!("a 32-byte key fits ChaCha20-Poly1305"));
        Self(key)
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

fn encode(account_id: i64, built: &Built) -> Option<Vec<u8>> {
    let mut dict: HashMap<&str, u32> = HashMap::new();
    let mut list: Vec<&str> = Vec::new();
    for (_, _, words) in built.index.mails() {
        for w in words {
            if !dict.contains_key(w.as_str()) {
                dict.insert(w, u32::try_from(list.len()).ok()?);
                list.push(w);
            }
        }
    }
    let mut out = Vec::new();
    put_u64(&mut out, account_id as u64);
    put_u32(&mut out, u32::try_from(list.len()).ok()?);
    for w in &list {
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
        put_u32(&mut out, u32::try_from(words.len()).ok()?);
        for w in words {
            put_u32(&mut out, dict[w.as_str()]);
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
    let mut header = Vec::with_capacity(HEADER_LEN);
    header.extend_from_slice(MAGIC);
    header.extend_from_slice(&FORMAT.to_le_bytes());
    header.extend_from_slice(&nonce_bytes);
    key.0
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

/// Save the index: write the new file, then rename it into place.
pub fn save(path: &Path, key: &SearchKey, account_id: i64, built: &Built) -> io::Result<()> {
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
    let nonce = Nonce::try_assume_unique_for_key(&header[12..]).ok()?;
    let plain = key
        .0
        .open_in_place(nonce, Aad::from(&*header), sealed)
        .ok()?;
    decode(plain, account_id)
}

fn decode(plain: &[u8], account_id: i64) -> Option<Built> {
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
        words: Vec<String>,
    }
    let nmails = r.count(8 + 8 + 1 + 1 + 4)?;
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
        let n = usize::try_from(r.u32()?).ok()?;
        if n > r.0.len() / 4 {
            return None;
        }
        let mut words = Vec::with_capacity(n);
        for _ in 0..n {
            words.push(dict.get(usize::try_from(r.u32()?).ok()?)?.clone());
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
    for row in rows {
        built.index.add_mail(row.id, row.mark.thrid, row.words);
        built.marks.insert(row.id, row.mark);
    }
    Some(built)
}
