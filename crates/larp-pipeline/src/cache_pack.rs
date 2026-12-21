//! One file instead of one file per cache entry.
//!
//! The content-addressed [`Cache`](crate::Cache) keeps every entry as its own
//! small file under a two-level shard directory. With tens of thousands of
//! entries that is tens of thousands of files, and every hit is a path build,
//! a metadata probe, an open, a read and a close. This module keeps the same
//! entries in a single append-only file of CRC-checked records with an
//! in-memory key index and a cross-process lock, and can still read a
//! one-per-key directory so an existing cache is not lost.
//!
//! Layout:
//!
//! ```text
//! header  24 bytes: magic "LARPPACK", version u32, record header length u32, reserved u64
//! record  44 bytes: magic "LPRK", key [u8; 32], payload length u32, payload CRC32 u32
//!         then the payload bytes
//! ```
//!
//! Records are append-only and immutable. A hit is one index lookup and one
//! positioned read; the CRC is checked on every read and a bad record is
//! treated as a miss. The index lives in memory only: it is rebuilt by one
//! sequential scan when the file is opened.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, RwLock};

use anyhow::{Context, Result, bail};

use crate::{CacheKey, Converter};

/// Bytes before the first record: magic, version, record header length, reserved.
pub const HEADER_LEN: u64 = 24;
/// Bytes in front of every payload: magic, key, payload length, payload CRC32.
pub const RECORD_HEADER_LEN: u32 = 44;

const MAGIC: [u8; 8] = *b"LARPPACK";
const VERSION: u32 = 1;
const RECORD_MAGIC: u32 = u32::from_le_bytes(*b"LPRK");
/// A record larger than this is a corrupt length, not a cache entry.
const MAX_RECORD: u32 = 64 << 20;

/// Where one payload sits in the pack.
#[derive(Debug, Clone, Copy)]
struct Entry {
    /// Offset of the payload, just past its record header.
    offset: u64,
    len: u32,
}

/// A cache whose entries live in one packed file.
pub struct PackCache {
    path: PathBuf,
    file: File,
    /// A sidecar locked across processes; it outlives replacement of `file`.
    lockfile: File,
    /// Serialises threads of this process: an OS file lock is per handle.
    local: Mutex<()>,
    index: RwLock<HashMap<[u8; 32], Entry>>,
    /// End of the last record scanned; everything before it is in `index`.
    scanned: RwLock<u64>,
    /// An old one-per-key directory, read on a miss and migrated on request.
    legacy: Option<PathBuf>,
}

/// Held while a caller has the pack's cross-process lock.
pub struct PackLock<'a> {
    file: &'a File,
    _local: MutexGuard<'a, ()>,
}

impl Drop for PackLock<'_> {
    fn drop(&mut self) {
        let _ = self.file.unlock();
    }
}

impl PackCache {
    /// Opens (creating) the pack at `path`.
    pub fn open(path: impl Into<PathBuf>) -> Result<Self> {
        Self::open_inner(path.into(), None)
    }

    /// Opens the pack and remembers a one-per-key directory to fall back to.
    pub fn open_with_legacy(path: impl Into<PathBuf>, legacy: PathBuf) -> Result<Self> {
        Self::open_inner(path.into(), Some(legacy))
    }

    fn open_inner(path: PathBuf, legacy: Option<PathBuf>) -> Result<Self> {
        larp_core::ensure_outside_repo(&path)?;
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating {}", parent.display()))?;
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        let lock_path = lock_path(&path);
        let lockfile = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .with_context(|| format!("opening {}", lock_path.display()))?;
        let pack = PackCache {
            path,
            file,
            lockfile,
            local: Mutex::new(()),
            index: RwLock::new(HashMap::new()),
            scanned: RwLock::new(HEADER_LEN),
            legacy,
        };
        {
            let _held = pack.lock_exclusive()?;
            pack.initialize()?;
        }
        Ok(pack)
    }

    /// Validates the header, drops a torn tail and builds the index. Held locked.
    fn initialize(&self) -> Result<()> {
        let len = self.file.metadata()?.len();
        if len < HEADER_LEN {
            // Empty, or a header torn by a crash: nothing readable can be there.
            self.file.set_len(0)?;
            write_all_at(&self.file, &header(), 0)
                .with_context(|| format!("writing {}", self.path.display()))?;
        } else {
            let mut head = [0u8; HEADER_LEN as usize];
            read_exact_at(&self.file, &mut head, 0)
                .with_context(|| format!("reading {}", self.path.display()))?;
            if head[..8] != MAGIC {
                bail!("{} is not a cache pack", self.path.display());
            }
            let version = u32::from_le_bytes(head[8..12].try_into().unwrap());
            if version != VERSION {
                bail!(
                    "{} is a version {version} cache pack, not {VERSION}",
                    self.path.display()
                );
            }
            let record_header = u32::from_le_bytes(head[12..16].try_into().unwrap());
            if record_header != RECORD_HEADER_LEN {
                bail!(
                    "{} has {record_header}-byte record headers, not {RECORD_HEADER_LEN}",
                    self.path.display()
                );
            }
        }
        let len = self.file.metadata()?.len();
        let mut index = HashMap::new();
        let valid = scan(&self.file, HEADER_LEN, len, &mut index)?;
        if valid != len {
            self.file.set_len(valid)?;
        }
        *self.index.write().unwrap() = index;
        *self.scanned.write().unwrap() = valid;
        Ok(())
    }

    /// The packed file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The entry stored under `key`, or `None` when it is missing or corrupt.
    pub fn get(&self, key: &[u8; 32]) -> Result<Option<Vec<u8>>> {
        let entry = self.index.read().unwrap().get(key).copied();
        if let Some(entry) = entry {
            match self.read_entry(key, entry)? {
                Some(payload) => return Ok(Some(payload)),
                // A bad record is a miss, and is not tried again this run.
                None => {
                    self.index.write().unwrap().remove(key);
                }
            }
        }
        self.read_legacy(key)
    }

    fn read_entry(&self, key: &[u8; 32], entry: Entry) -> Result<Option<Vec<u8>>> {
        let header_at = entry.offset - RECORD_HEADER_LEN as u64;
        let mut head = [0u8; RECORD_HEADER_LEN as usize];
        match read_exact_at(&self.file, &mut head, header_at) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
            Err(e) => {
                return Err(e).with_context(|| format!("reading {}", self.path.display()));
            }
        }
        if u32::from_le_bytes(head[0..4].try_into().unwrap()) != RECORD_MAGIC
            || &head[4..36] != key
        {
            return Ok(None);
        }
        let len = u32::from_le_bytes(head[36..40].try_into().unwrap());
        let crc = u32::from_le_bytes(head[40..44].try_into().unwrap());
        if len != entry.len {
            return Ok(None);
        }
        let mut payload = vec![0u8; len as usize];
        read_exact_at(&self.file, &mut payload, entry.offset)
            .with_context(|| format!("reading {}", self.path.display()))?;
        if crc32(&payload) != crc {
            return Ok(None);
        }
        Ok(Some(payload))
    }

    fn read_legacy(&self, key: &[u8; 32]) -> Result<Option<Vec<u8>>> {
        let Some(root) = &self.legacy else {
            return Ok(None);
        };
        let hex = hex_key(key);
        let path = root.join(&hex[..2]).join(&hex[2..]);
        match std::fs::read(&path) {
            Ok(bytes) => Ok(Some(bytes)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e).with_context(|| format!("reading {}", path.display())),
        }
    }

    /// Stores `payload` under `key` unless the key is already present.
    pub fn put(&self, key: &[u8; 32], payload: &[u8]) -> Result<()> {
        let _held = self.lock_exclusive()?;
        self.refresh()?;
        self.put_locked(key, payload)?;
        Ok(())
    }

    /// Appends a record unless `key` is already indexed. Held locked.
    fn put_locked(&self, key: &[u8; 32], payload: &[u8]) -> Result<bool> {
        if payload.len() as u64 > MAX_RECORD as u64 {
            bail!("cache entry of {} bytes is too large", payload.len());
        }
        if self.index.read().unwrap().contains_key(key) {
            return Ok(false);
        }
        let offset = self.file.metadata()?.len();
        let record = encode_record(key, payload);
        write_all_at(&self.file, &record, offset)
            .with_context(|| format!("writing {}", self.path.display()))?;
        self.index.write().unwrap().insert(
            *key,
            Entry {
                offset: offset + RECORD_HEADER_LEN as u64,
                len: payload.len() as u32,
            },
        );
        *self.scanned.write().unwrap() = offset + record.len() as u64;
        Ok(true)
    }

    /// Forgets `key` in the index, returning whether it was there: the next
    /// ask is a miss, and a later `put` appends a fresh record (`compact`
    /// reclaims the old one). Records are immutable, so no lock is needed:
    /// the worst a race with another writer can do is leave a duplicate.
    pub fn remove(&self, key: &[u8; 32]) -> bool {
        self.index.write().unwrap().remove(key).is_some()
    }

    /// Scans records appended since the index was built and drops a torn tail.
    /// Held locked.
    fn refresh(&self) -> Result<()> {
        let mut scanned = self.scanned.write().unwrap();
        let len = self.file.metadata()?.len();
        let mut index = self.index.write().unwrap();
        if len < *scanned {
            // The file was replaced or truncated: start over.
            index.clear();
            *scanned = HEADER_LEN;
        }
        let valid = scan(&self.file, *scanned, len, &mut index)?;
        if valid != len {
            self.file.set_len(valid)?;
        }
        *scanned = valid;
        Ok(())
    }

    /// Returns the cached output for `input`, converting and storing it on a miss.
    pub fn get_or_convert(&self, converter: &dyn Converter, input: &[u8]) -> Result<Vec<u8>> {
        let key = CacheKey::new(converter, input);
        if let Some(output) = self.get(key.as_bytes())? {
            return Ok(output);
        }
        let output = converter
            .convert(input)
            .with_context(|| format!("converter {} v{}", converter.id(), converter.version()))?;
        self.put(key.as_bytes(), &output)?;
        Ok(output)
    }

    /// Copies every entry of the legacy one-per-key directory into the pack.
    pub fn migrate_legacy(&self) -> Result<usize> {
        let Some(root) = &self.legacy else {
            return Ok(0);
        };
        let _held = self.lock_exclusive()?;
        self.refresh()?;
        let shards = match std::fs::read_dir(root) {
            Ok(shards) => shards,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(0),
            Err(e) => return Err(e).with_context(|| format!("reading {}", root.display())),
        };
        let mut imported = 0;
        for shard in shards {
            let shard = shard?;
            if !shard.file_type()?.is_dir() {
                continue;
            }
            let shard_name = shard.file_name();
            let Some(shard_name) = shard_name.to_str() else {
                continue;
            };
            if shard_name.len() != 2 {
                continue;
            }
            for entry in std::fs::read_dir(shard.path())? {
                let entry = entry?;
                if !entry.file_type()?.is_file() {
                    continue;
                }
                let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                    continue;
                };
                let Some(key) = parse_hex_key(&format!("{shard_name}{name}")) else {
                    continue;
                };
                let payload = std::fs::read(entry.path())
                    .with_context(|| format!("reading {}", entry.path().display()))?;
                if self.put_locked(&key, &payload)? {
                    imported += 1;
                }
            }
        }
        Ok(imported)
    }

    /// Rewrites the pack without duplicates or a torn tail, replacing it atomically.
    pub fn compact(&mut self) -> Result<()> {
        let held = self.lock_exclusive()?;
        self.refresh()?;
        let mut entries: Vec<([u8; 32], Entry)> = self
            .index
            .read()
            .unwrap()
            .iter()
            .map(|(key, entry)| (*key, *entry))
            .collect();
        entries.sort_unstable_by_key(|(key, _)| *key);

        let tmp = temp_path(&self.path);
        let written = (|| -> Result<()> {
            let mut out = OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(&tmp)
                .with_context(|| format!("creating {}", tmp.display()))?;
            out.write_all(&header())?;
            for (key, entry) in entries {
                let mut payload = vec![0u8; entry.len as usize];
                read_exact_at(&self.file, &mut payload, entry.offset)?;
                out.write_all(&encode_record(&key, &payload))?;
            }
            out.sync_all()?;
            Ok(())
        })();
        let replaced = written.and_then(|()| {
            // Readers with the old file open keep reading it; the name now
            // points at a complete file, never at a partial one.
            std::fs::rename(&tmp, &self.path)
                .with_context(|| format!("replacing {}", self.path.display()))
        });
        if replaced.is_err() {
            let _ = std::fs::remove_file(&tmp);
        }
        replaced?;
        drop(held);

        // Reopen the name (the old handle still sees the old file) and rebuild.
        self.file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&self.path)
            .with_context(|| format!("reopening {}", self.path.display()))?;
        let len = self.file.metadata()?.len();
        let mut index = HashMap::new();
        let valid = scan(&self.file, HEADER_LEN, len, &mut index)?;
        *self.index.write().unwrap() = index;
        *self.scanned.write().unwrap() = valid;
        Ok(())
    }

    /// Takes the cross-process lock, waiting for another process to release it.
    pub fn lock_exclusive(&self) -> Result<PackLock<'_>> {
        let local = self
            .local
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.lockfile
            .lock()
            .with_context(|| format!("locking {}", self.path.display()))?;
        Ok(PackLock {
            file: &self.lockfile,
            _local: local,
        })
    }

    /// Number of entries in the in-memory index.
    pub fn entries(&self) -> usize {
        self.index.read().unwrap().len()
    }
}

/// Walks records from `from`, adding each to `index`. Stops at the first
/// record that does not fit, and returns the offset where the valid run ends.
fn scan(
    file: &File,
    from: u64,
    len: u64,
    index: &mut HashMap<[u8; 32], Entry>,
) -> Result<u64> {
    let mut offset = from;
    while offset + RECORD_HEADER_LEN as u64 <= len {
        let mut head = [0u8; RECORD_HEADER_LEN as usize];
        read_exact_at(file, &mut head, offset)?;
        if u32::from_le_bytes(head[0..4].try_into().unwrap()) != RECORD_MAGIC {
            break;
        }
        let key: [u8; 32] = head[4..36].try_into().unwrap();
        let payload_len = u32::from_le_bytes(head[36..40].try_into().unwrap());
        if payload_len > MAX_RECORD
            || offset + RECORD_HEADER_LEN as u64 + payload_len as u64 > len
        {
            break;
        }
        index.insert(
            key,
            Entry {
                offset: offset + RECORD_HEADER_LEN as u64,
                len: payload_len,
            },
        );
        offset += RECORD_HEADER_LEN as u64 + payload_len as u64;
    }
    Ok(offset)
}

fn header() -> [u8; HEADER_LEN as usize] {
    let mut head = [0u8; HEADER_LEN as usize];
    head[..8].copy_from_slice(&MAGIC);
    head[8..12].copy_from_slice(&VERSION.to_le_bytes());
    head[12..16].copy_from_slice(&RECORD_HEADER_LEN.to_le_bytes());
    head
}

fn encode_record(key: &[u8; 32], payload: &[u8]) -> Vec<u8> {
    let mut record = Vec::with_capacity(RECORD_HEADER_LEN as usize + payload.len());
    record.extend_from_slice(&RECORD_MAGIC.to_le_bytes());
    record.extend_from_slice(key);
    record.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    record.extend_from_slice(&crc32(payload).to_le_bytes());
    record.extend_from_slice(payload);
    record
}

fn lock_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(".lock");
    PathBuf::from(name)
}

fn temp_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(format!(".tmp-{}", std::process::id()));
    PathBuf::from(name)
}

/// The 64-character hex name of a key, as the one-per-key cache spells it.
fn hex_key(key: &[u8; 32]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in key {
        out.push(DIGITS[(byte >> 4) as usize] as char);
        out.push(DIGITS[(byte & 0xf) as usize] as char);
    }
    out
}

/// Parses a 64-character hex key; `None` for anything else.
fn parse_hex_key(text: &str) -> Option<[u8; 32]> {
    fn nibble(b: u8) -> Option<u8> {
        match b {
            b'0'..=b'9' => Some(b - b'0'),
            b'a'..=b'f' => Some(b - b'a' + 10),
            b'A'..=b'F' => Some(b - b'A' + 10),
            _ => None,
        }
    }
    if text.len() != 64 {
        return None;
    }
    let mut key = [0u8; 32];
    for (i, pair) in text.as_bytes().chunks_exact(2).enumerate() {
        key[i] = nibble(pair[0])? << 4 | nibble(pair[1])?;
    }
    Some(key)
}

/// CRC32 (IEEE 802.3, the polynomial every zip and PNG uses).
fn crc32(data: &[u8]) -> u32 {
    let mut crc = !0u32;
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(windows)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_read(buf, offset) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => {
                buf = &mut buf[read..];
                offset += read as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(windows)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        match file.seek_write(buf, offset) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(written) => {
                buf = &buf[written..];
                offset += written as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn read_exact_at(file: &File, mut buf: &mut [u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        match file.read_at(buf, offset) {
            Ok(0) => return Err(std::io::ErrorKind::UnexpectedEof.into()),
            Ok(read) => {
                buf = &mut buf[read..];
                offset += read as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn write_all_at(file: &File, mut buf: &[u8], mut offset: u64) -> std::io::Result<()> {
    use std::os::unix::fs::FileExt;
    while !buf.is_empty() {
        match file.write_at(buf, offset) {
            Ok(0) => return Err(std::io::ErrorKind::WriteZero.into()),
            Ok(written) => {
                buf = &buf[written..];
                offset += written as u64;
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::TryLockError;
    use std::io::Write;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    /// A fresh directory outside the source tree, removed when dropped.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "larp-cache-pack-{name}-{}",
                std::process::id()
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir(&dir).unwrap();
            Scratch(dir)
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn crc32_matches_the_standard_check_value() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
        assert_eq!(crc32(b""), 0);
    }

    #[test]
    fn hex_keys_round_trip() {
        let key = [0x0f; 32];
        assert_eq!(parse_hex_key(&hex_key(&key)), Some(key));
        assert_eq!(parse_hex_key("nope"), None);
        assert_eq!(parse_hex_key(&"g".repeat(64)), None);
    }

    #[test]
    fn entries_round_trip_through_the_pack() {
        let scratch = Scratch::new("roundtrip");
        let pack = PackCache::open(scratch.0.join("pack")).unwrap();
        assert_eq!(pack.get(&[9; 32]).unwrap(), None);

        pack.put(&[1; 32], b"first").unwrap();
        pack.put(&[2; 32], b"").unwrap();
        assert_eq!(pack.get(&[1; 32]).unwrap().as_deref(), Some(&b"first"[..]));
        assert_eq!(pack.get(&[2; 32]).unwrap().as_deref(), Some(&b""[..]));
        assert_eq!(pack.get(&[3; 32]).unwrap(), None);
        assert_eq!(pack.entries(), 2);

        // A second handle sees what the first one wrote.
        let other = PackCache::open(scratch.0.join("pack")).unwrap();
        assert_eq!(other.get(&[1; 32]).unwrap().as_deref(), Some(&b"first"[..]));
    }

    #[test]
    fn putting_the_same_key_twice_keeps_one_record() {
        let scratch = Scratch::new("dup");
        let path = scratch.0.join("pack");
        let pack = PackCache::open(&path).unwrap();
        pack.put(&[5; 32], b"one").unwrap();
        pack.put(&[5; 32], b"one").unwrap();
        assert_eq!(pack.entries(), 1);
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            HEADER_LEN + RECORD_HEADER_LEN as u64 + 3
        );
    }

    #[test]
    fn the_format_overhead_is_a_header_and_a_record_header() {
        let scratch = Scratch::new("overhead");
        let path = scratch.0.join("pack");
        let pack = PackCache::open(&path).unwrap();
        pack.put(&[0xAB; 32], &[0u8; 100]).unwrap();
        pack.put(&[0xCD; 32], b"tiny").unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            HEADER_LEN
                + (RECORD_HEADER_LEN as u64 + 100)
                + (RECORD_HEADER_LEN as u64 + 4)
        );
        // The median shader entry is 15.4 KB: the record header is under 0.3%.
        let share = RECORD_HEADER_LEN as f64 / (RECORD_HEADER_LEN as f64 + 15_400.0);
        assert!(share < 0.003, "record header share {share}");
    }

    #[test]
    fn a_corrupted_record_is_a_miss_not_a_wrong_answer() {
        let scratch = Scratch::new("crc");
        let path = scratch.0.join("pack");
        let pack = PackCache::open(&path).unwrap();
        let key = [1; 32];
        pack.put(&key, b"payload").unwrap();

        let mut bytes = std::fs::read(&path).unwrap();
        let payload_at = (HEADER_LEN + RECORD_HEADER_LEN as u64) as usize;
        bytes[payload_at] ^= 0xff;
        std::fs::write(&path, &bytes).unwrap();

        assert_eq!(pack.get(&key).unwrap(), None, "CRC mismatch is a miss");
        assert_eq!(pack.get(&key).unwrap(), None, "the bad record is dropped");
        let reopened = PackCache::open(&path).unwrap();
        assert_eq!(reopened.get(&key).unwrap(), None, "still a miss after reopen");
    }

    #[test]
    fn a_torn_tail_is_dropped_and_the_good_records_survive() {
        let scratch = Scratch::new("torn");
        let path = scratch.0.join("pack");
        let pack = PackCache::open(&path).unwrap();
        pack.put(&[1; 32], b"one").unwrap();
        pack.put(&[2; 32], b"two").unwrap();
        drop(pack);

        let good = std::fs::metadata(&path).unwrap().len();
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&[0xAA; 13]).unwrap();
        drop(file);

        let reopened = PackCache::open(&path).unwrap();
        assert_eq!(std::fs::metadata(&path).unwrap().len(), good);
        assert_eq!(reopened.get(&[1; 32]).unwrap().as_deref(), Some(&b"one"[..]));
        assert_eq!(reopened.get(&[2; 32]).unwrap().as_deref(), Some(&b"two"[..]));
    }

    #[test]
    fn compacting_replaces_the_file_atomically() {
        let scratch = Scratch::new("compact");
        let path = scratch.0.join("pack");
        let mut pack = PackCache::open(&path).unwrap();
        pack.put(&[1; 32], b"one").unwrap();
        pack.put(&[2; 32], b"two").unwrap();
        // A torn tail that a later append could sit behind.
        let mut file = OpenOptions::new().append(true).open(&path).unwrap();
        file.write_all(&[0xBB; 9]).unwrap();
        drop(file);

        pack.compact().unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            HEADER_LEN + (RECORD_HEADER_LEN as u64 + 3) * 2
        );
        let left: Vec<String> = std::fs::read_dir(&scratch.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .filter(|name| !name.ends_with(".lock"))
            .collect();
        assert_eq!(left, vec!["pack".to_string()], "no temporary file is left");

        let reopened = PackCache::open(&path).unwrap();
        assert_eq!(reopened.get(&[1; 32]).unwrap().as_deref(), Some(&b"one"[..]));
        assert_eq!(reopened.get(&[2; 32]).unwrap().as_deref(), Some(&b"two"[..]));
    }

    const LOCK_PROBE_ENV: &str = "LARP_CACHE_PACK_LOCK_PROBE";

    /// In a child process: 0 when the lock was free, 3 when another process holds it.
    fn lock_probe(lock: &Path) -> i32 {
        let file = File::open(lock).unwrap();
        match file.try_lock() {
            Ok(()) => 0,
            Err(TryLockError::WouldBlock) => 3,
            Err(TryLockError::Error(e)) => panic!("lock probe failed: {e}"),
        }
    }

    #[test]
    fn the_lock_is_exclusive_across_processes() {
        if let Some(lock) = std::env::var_os(LOCK_PROBE_ENV) {
            std::process::exit(lock_probe(Path::new(&lock)));
        }
        let scratch = Scratch::new("xproc");
        let pack = PackCache::open(scratch.0.join("pack")).unwrap();
        let lock = scratch.0.join("pack.lock");
        let probe = || {
            let out = std::process::Command::new(std::env::current_exe().unwrap())
                .args([
                    "--exact",
                    "cache_pack::tests::the_lock_is_exclusive_across_processes",
                    "--test-threads=1",
                ])
                .env(LOCK_PROBE_ENV, &lock)
                .output()
                .unwrap();
            assert!(
                out.status.success() || out.status.code() == Some(3),
                "child failed: {:?}\n{}",
                out.status,
                String::from_utf8_lossy(&out.stderr)
            );
            out.status.code().unwrap()
        };

        let held = pack.lock_exclusive().unwrap();
        assert_eq!(probe(), 3, "another process must not take a held lock");
        drop(held);
        assert_eq!(probe(), 0, "the lock is free after release");
    }

    #[test]
    fn a_removed_key_is_a_miss_and_is_appended_again() {
        let scratch = Scratch::new("remove");
        let path = scratch.0.join("pack");
        let pack = PackCache::open(&path).unwrap();
        pack.put(&[3; 32], b"bad").unwrap();

        assert!(pack.remove(&[3; 32]));
        assert_eq!(pack.get(&[3; 32]).unwrap(), None, "a removed key is a miss");
        assert!(!pack.remove(&[3; 32]), "removing it again does nothing");

        pack.put(&[3; 32], b"good").unwrap();
        assert_eq!(pack.get(&[3; 32]).unwrap().as_deref(), Some(&b"good"[..]));
        // The old record stays in the file until compaction, which drops it.
        let mut pack = pack;
        pack.compact().unwrap();
        assert_eq!(
            std::fs::metadata(&path).unwrap().len(),
            HEADER_LEN + RECORD_HEADER_LEN as u64 + 4
        );
        let reopened = PackCache::open(&path).unwrap();
        assert_eq!(reopened.get(&[3; 32]).unwrap().as_deref(), Some(&b"good"[..]));
    }

    #[test]
    fn an_existing_one_per_key_directory_is_still_readable() {
        let scratch = Scratch::new("legacy");
        let legacy = scratch.0.join("cache");
        let key = [7; 32];
        let hex = hex_key(&key);
        std::fs::create_dir_all(legacy.join(&hex[..2])).unwrap();
        std::fs::write(legacy.join(&hex[..2]).join(&hex[2..]), b"old").unwrap();
        // Something that is not an entry: a temporary file left by a crash.
        std::fs::write(legacy.join(".tmp-1-2"), b"junk").unwrap();

        let pack = PackCache::open_with_legacy(scratch.0.join("pack"), legacy.clone()).unwrap();
        assert_eq!(
            pack.get(&key).unwrap().as_deref(),
            Some(&b"old"[..]),
            "a miss in the pack falls back to the directory"
        );

        assert_eq!(pack.migrate_legacy().unwrap(), 1);
        std::fs::remove_file(legacy.join(&hex[..2]).join(&hex[2..])).unwrap();
        assert_eq!(
            pack.get(&key).unwrap().as_deref(),
            Some(&b"old"[..]),
            "after migration the entry is served from the pack"
        );
    }

    #[test]
    fn a_converter_runs_once_through_the_pack() {
        struct Count(AtomicUsize);
        impl Converter for Count {
            fn id(&self) -> &'static str {
                "count"
            }
            fn version(&self) -> u32 {
                1
            }
            fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
                self.0.fetch_add(1, Ordering::Relaxed);
                Ok(input.iter().rev().copied().collect())
            }
        }
        let scratch = Scratch::new("convert");
        let pack = PackCache::open(scratch.0.join("pack")).unwrap();
        let count = Count(AtomicUsize::new(0));
        assert_eq!(pack.get_or_convert(&count, b"abc").unwrap(), b"cba");
        assert_eq!(pack.get_or_convert(&count, b"abc").unwrap(), b"cba");
        assert_eq!(count.0.load(Ordering::Relaxed), 1);
    }
}
