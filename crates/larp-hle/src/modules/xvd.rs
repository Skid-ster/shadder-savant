//! Xbox Virtual Disk (XVD / XVC) container reading: the public 4 KiB header,
//! the SHA-256 Merkle hash tree over the stored blocks, the mutable
//! logical-to-physical block map, and AES-128-CBC content decryption with a
//! caller-supplied content key.
//!
//! Ported from Blackwall's `src/loader/xvd_container.cpp`. Retail key and
//! licence acquisition is out of scope there too: an encrypted image is only
//! read after the caller supplies the 128-bit content key (CIK). The SHA-256
//! and AES-128 primitives are written out here because this crate has no
//! crypto dependency.

use std::fmt;
use std::fs::File;
use std::io;
use std::path::Path;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicU64, Ordering};

/// Magic at 0x200 in the image.
pub const MAGIC_OFFSET: usize = 0x200;
/// The header is the first 4 KiB page.
pub const MIN_HEADER_SIZE: usize = 0x1000;
/// The magic an XVD/XVC image starts with.
pub const MAGIC: &[u8; 8] = b"msft-xvd";
/// The user-data block ("page") size the tree and block map work in.
pub const BLOCK_SIZE: usize = 4096;
/// SHA-256 digests per 4 KiB hash-tree node page (32 bytes each).
pub const HASH_TREE_FANOUT: u32 = 128;
/// Deepest hash tree accepted (retail images use 1 to 3).
pub const MAX_HASH_TREE_LEVELS: u32 = 8;

/// Volume flag bits (publicly documented XVD header flags).
pub const FLAG_READ_ONLY: u32 = 1 << 0;
pub const FLAG_ENCRYPTION_DISABLED: u32 = 1 << 1;
pub const FLAG_DATA_INTEGRITY_DISABLED: u32 = 1 << 2;

// Public header field offsets, relative to the start of the image.
const OFF_VOLUME_FLAGS: usize = 0x208;
const OFF_FORMAT_VERSION: usize = 0x20C;
const OFF_DRIVE_SIZE: usize = 0x218;
const OFF_CONTENT_ID: usize = 0x220;
const OFF_CONTENT_TYPE: usize = 0x240;
const OFF_EMBEDDED_XVD_LENGTH: usize = 0x244;
const OFF_USER_DATA_OFFSET: usize = 0x250;
const OFF_USER_DATA_LENGTH: usize = 0x258;

// The integrity and block-mapping descriptor this parser understands, kept in
// the 4 KiB header behind the public fields. It is labelled with its own magic
// so an image without one is read exactly as before.
const OFF_INTEGRITY_MAGIC: usize = 0x260;
const OFF_HASH_TREE_LEVELS: usize = 0x268;
const OFF_HASH_TREE_FANOUT: usize = 0x26C;
const OFF_HASH_TREE_OFFSET: usize = 0x270;
const OFF_HASH_TREE_LENGTH: usize = 0x278;
const OFF_BLOCK_MAP_ENTRIES: usize = 0x280;
const OFF_BLOCK_MAP_OFFSET: usize = 0x288;
const OFF_INTEGRITY_ROOT_HASH: usize = 0x290;
const INTEGRITY_DESCRIPTOR_SIZE: usize = 0x2B0;
const INTEGRITY_MAGIC: &[u8; 8] = b"bwhtree1";

const HASH_DIGEST_SIZE: usize = 32;
const HASH_NODE_PAGE_SIZE: usize = HASH_TREE_FANOUT as usize * HASH_DIGEST_SIZE;

fn read_u32(data: &[u8], offset: usize) -> u32 {
    u32::from_le_bytes(data[offset..offset + 4].try_into().expect("4 bytes"))
}

fn read_u64(data: &[u8], offset: usize) -> u64 {
    u64::from_le_bytes(data[offset..offset + 8].try_into().expect("8 bytes"))
}

fn write_u32(data: &mut [u8], offset: usize, value: u32) {
    data[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
}

fn write_u64(data: &mut [u8], offset: usize, value: u64) {
    data[offset..offset + 8].copy_from_slice(&value.to_le_bytes());
}

fn align_up(value: u64, alignment: u64) -> u64 {
    value.div_ceil(alignment) * alignment
}

fn ranges_overlap(a_offset: u64, a_length: u64, b_offset: u64, b_length: u64) -> bool {
    if a_length == 0 || b_length == 0 {
        return false;
    }
    a_offset < b_offset.saturating_add(b_length) && b_offset < a_offset.saturating_add(a_length)
}

/// The number of node pages each hash-tree level holds, level 0 first. The
/// last entry is always the single node page whose digest is the root hash.
fn hash_tree_level_nodes(block_count: u64) -> Vec<u64> {
    let fanout = HASH_TREE_FANOUT as u64;
    let mut nodes = Vec::new();
    let mut level_nodes = block_count.div_ceil(fanout);
    if level_nodes == 0 {
        level_nodes = 1;
    }
    nodes.push(level_nodes);
    while level_nodes > 1 {
        level_nodes = level_nodes.div_ceil(fanout);
        nodes.push(level_nodes);
    }
    nodes
}

/// The per-page IV: the content id with the little-endian page index XORed
/// into its first eight bytes.
fn page_iv(content_id: &[u8; 16], page_index: u64) -> [u8; 16] {
    let mut iv = *content_id;
    for (i, byte) in iv.iter_mut().take(8).enumerate() {
        *byte ^= ((page_index >> (i * 8)) & 0xFF) as u8;
    }
    iv
}

/// What the header says about the container.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct XvdHeader {
    pub volume_flags: u32,
    pub format_version: u32,
    pub drive_size: u64,
    pub content_id: [u8; 16],
    pub content_type: u32,
    pub embedded_xvd_length: u32,
    pub user_data_offset: u64,
    pub user_data_length: u64,
    pub is_encrypted: bool,
    pub has_data_integrity: bool,
    pub valid: bool,
}

/// The optional integrity and block-mapping descriptor behind the public
/// header fields. Absent on every retail image; only believed when its magic
/// is present.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct XvdIntegrity {
    pub present: bool,
    pub hash_tree_present: bool,
    pub hash_tree_levels: u32,
    pub hash_tree_fanout: u32,
    pub hash_tree_offset: u64,
    pub hash_tree_length: u64,
    pub root_hash: [u8; 32],
    pub block_map_present: bool,
    pub block_map_entries: u32,
    pub block_map_offset: u64,
}

/// Counters of what the read path verified and remapped.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct XvdIntegrityStats {
    pub pages_verified: u64,
    pub verification_failures: u64,
    pub block_remaps: u64,
}

/// Why an XVD operation failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum XvdError {
    /// The image is not an XVD this parser understands.
    UnsupportedFormat(String),
    /// The header or the hash tree is malformed.
    Parse(String),
    /// The backing store could not be read.
    Io(String),
    /// A caller argument is out of range.
    InvalidArgument(String),
    /// A feature needs something the caller has not supplied (a content key).
    NotImplemented(String),
}

impl fmt::Display for XvdError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            XvdError::UnsupportedFormat(m) => write!(f, "unsupported XVD format: {m}"),
            XvdError::Parse(m) => write!(f, "XVD parse error: {m}"),
            XvdError::Io(m) => write!(f, "XVD I/O error: {m}"),
            XvdError::InvalidArgument(m) => write!(f, "XVD invalid argument: {m}"),
            XvdError::NotImplemented(m) => write!(f, "XVD unsupported operation: {m}"),
        }
    }
}

impl std::error::Error for XvdError {}

/// The result of an XVD operation.
pub type XvdResult<T> = Result<T, XvdError>;

// ===========================================================================
// SHA-256
// ===========================================================================

const SHA256_K: [u32; 64] = [
    0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4, 0xab1c5ed5,
    0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe, 0x9bdc06a7, 0xc19bf174,
    0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f, 0x4a7484aa, 0x5cb0a9dc, 0x76f988da,
    0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7, 0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967,
    0x27b70a85, 0x2e1b2138, 0x4d2c6dfc, 0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85,
    0xa2bfe8a1, 0xa81a664b, 0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070,
    0x19a4c116, 0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
    0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7, 0xc67178f2,
];

/// SHA-256 of `data`.
pub fn sha256(data: &[u8]) -> [u8; 32] {
    let mut h: [u32; 8] = [
        0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
        0x5be0cd19,
    ];
    let bit_len = (data.len() as u64).wrapping_mul(8);
    let mut message = Vec::with_capacity(data.len() + 72);
    message.extend_from_slice(data);
    message.push(0x80);
    while message.len() % 64 != 56 {
        message.push(0);
    }
    message.extend_from_slice(&bit_len.to_be_bytes());

    let mut w = [0u32; 64];
    for chunk in message.chunks_exact(64) {
        for (i, word) in w.iter_mut().take(16).enumerate() {
            *word = u32::from_be_bytes(chunk[i * 4..i * 4 + 4].try_into().expect("4 bytes"));
        }
        for i in 16..64 {
            let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
            let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
            w[i] = w[i - 16]
                .wrapping_add(s0)
                .wrapping_add(w[i - 7])
                .wrapping_add(s1);
        }

        let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
        for i in 0..64 {
            let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
            let ch = (e & f) ^ (!e & g);
            let t1 = hh
                .wrapping_add(s1)
                .wrapping_add(ch)
                .wrapping_add(SHA256_K[i])
                .wrapping_add(w[i]);
            let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
            let maj = (a & b) ^ (a & c) ^ (b & c);
            let t2 = s0.wrapping_add(maj);
            hh = g;
            g = f;
            f = e;
            e = d.wrapping_add(t1);
            d = c;
            c = b;
            b = a;
            a = t1.wrapping_add(t2);
        }
        h[0] = h[0].wrapping_add(a);
        h[1] = h[1].wrapping_add(b);
        h[2] = h[2].wrapping_add(c);
        h[3] = h[3].wrapping_add(d);
        h[4] = h[4].wrapping_add(e);
        h[5] = h[5].wrapping_add(f);
        h[6] = h[6].wrapping_add(g);
        h[7] = h[7].wrapping_add(hh);
    }

    let mut out = [0u8; 32];
    for (i, word) in h.iter().enumerate() {
        out[i * 4..i * 4 + 4].copy_from_slice(&word.to_be_bytes());
    }
    out
}

// ===========================================================================
// AES-128
// ===========================================================================

fn gmul(mut a: u8, mut b: u8) -> u8 {
    let mut product = 0u8;
    for _ in 0..8 {
        if b & 1 != 0 {
            product ^= a;
        }
        let high = a & 0x80;
        a <<= 1;
        if high != 0 {
            a ^= 0x1B;
        }
        b >>= 1;
    }
    product
}

fn gf_pow(mut base: u8, mut exp: u8) -> u8 {
    let mut result = 1u8;
    while exp > 0 {
        if exp & 1 != 0 {
            result = gmul(result, base);
        }
        base = gmul(base, base);
        exp >>= 1;
    }
    result
}

/// The AES S-box: the affine transform of the GF(2^8) multiplicative inverse.
fn sbox_byte(x: u8) -> u8 {
    let inverse = if x == 0 { 0 } else { gf_pow(x, 254) };
    inverse
        ^ inverse.rotate_left(1)
        ^ inverse.rotate_left(2)
        ^ inverse.rotate_left(3)
        ^ inverse.rotate_left(4)
        ^ 0x63
}

fn sbox_table() -> &'static [u8; 256] {
    static TABLE: OnceLock<[u8; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let mut table = [0u8; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            *slot = sbox_byte(i as u8);
        }
        table
    })
}

fn inv_sbox_table() -> &'static [u8; 256] {
    static TABLE: OnceLock<[u8; 256]> = OnceLock::new();
    TABLE.get_or_init(|| {
        let forward = sbox_table();
        let mut table = [0u8; 256];
        for (i, &value) in forward.iter().enumerate() {
            table[value as usize] = i as u8;
        }
        table
    })
}

/// An expanded AES-128 key schedule.
struct Aes128 {
    round_keys: [u8; 176],
}

impl Aes128 {
    fn new(key: &[u8; 16]) -> Self {
        let sbox = sbox_table();
        let mut w = [0u8; 176];
        w[..16].copy_from_slice(key);
        let mut rcon = 1u8;
        for i in 4..44 {
            let base = (i - 1) * 4;
            let mut temp = [w[base], w[base + 1], w[base + 2], w[base + 3]];
            if i % 4 == 0 {
                temp = [temp[1], temp[2], temp[3], temp[0]];
                for t in &mut temp {
                    *t = sbox[*t as usize];
                }
                temp[0] ^= rcon;
                rcon = gmul(rcon, 2);
            }
            for j in 0..4 {
                w[i * 4 + j] = w[(i - 4) * 4 + j] ^ temp[j];
            }
        }
        Aes128 { round_keys: w }
    }

    fn add_round_key(&self, state: &mut [u8; 16], round: usize) {
        for i in 0..16 {
            state[i] ^= self.round_keys[round * 16 + i];
        }
    }

    fn encrypt_block(&self, state: &mut [u8; 16]) {
        let sbox = sbox_table();
        self.add_round_key(state, 0);
        for round in 1..10 {
            for byte in state.iter_mut() {
                *byte = sbox[*byte as usize];
            }
            shift_rows(state);
            mix_columns(state);
            self.add_round_key(state, round);
        }
        for byte in state.iter_mut() {
            *byte = sbox[*byte as usize];
        }
        shift_rows(state);
        self.add_round_key(state, 10);
    }

    fn decrypt_block(&self, state: &mut [u8; 16]) {
        let inv_sbox = inv_sbox_table();
        self.add_round_key(state, 10);
        for round in (1..10).rev() {
            inv_shift_rows(state);
            for byte in state.iter_mut() {
                *byte = inv_sbox[*byte as usize];
            }
            self.add_round_key(state, round);
            inv_mix_columns(state);
        }
        inv_shift_rows(state);
        for byte in state.iter_mut() {
            *byte = inv_sbox[*byte as usize];
        }
        self.add_round_key(state, 0);
    }
}

/// Row `r` shifts left by `r`; the state is column-major (`r + 4 * c`).
fn shift_rows(state: &mut [u8; 16]) {
    let old = *state;
    for r in 1..4 {
        for c in 0..4 {
            state[r + 4 * c] = old[r + 4 * ((c + r) % 4)];
        }
    }
}

fn inv_shift_rows(state: &mut [u8; 16]) {
    let old = *state;
    for r in 1..4 {
        for c in 0..4 {
            state[r + 4 * ((c + r) % 4)] = old[r + 4 * c];
        }
    }
}

fn mix_columns(state: &mut [u8; 16]) {
    for c in 0..4 {
        let i = 4 * c;
        let a = [state[i], state[i + 1], state[i + 2], state[i + 3]];
        state[i] = gmul(a[0], 2) ^ gmul(a[1], 3) ^ a[2] ^ a[3];
        state[i + 1] = a[0] ^ gmul(a[1], 2) ^ gmul(a[2], 3) ^ a[3];
        state[i + 2] = a[0] ^ a[1] ^ gmul(a[2], 2) ^ gmul(a[3], 3);
        state[i + 3] = gmul(a[0], 3) ^ a[1] ^ a[2] ^ gmul(a[3], 2);
    }
}

fn inv_mix_columns(state: &mut [u8; 16]) {
    for c in 0..4 {
        let i = 4 * c;
        let a = [state[i], state[i + 1], state[i + 2], state[i + 3]];
        state[i] = gmul(a[0], 14) ^ gmul(a[1], 11) ^ gmul(a[2], 13) ^ gmul(a[3], 9);
        state[i + 1] = gmul(a[0], 9) ^ gmul(a[1], 14) ^ gmul(a[2], 11) ^ gmul(a[3], 13);
        state[i + 2] = gmul(a[0], 13) ^ gmul(a[1], 9) ^ gmul(a[2], 14) ^ gmul(a[3], 11);
        state[i + 3] = gmul(a[0], 11) ^ gmul(a[1], 13) ^ gmul(a[2], 9) ^ gmul(a[3], 14);
    }
}

fn cbc_encrypt_into(key: &[u8; 16], iv: &[u8; 16], data: &[u8], out: &mut [u8]) -> XvdResult<()> {
    if data.len() % 16 != 0 {
        return Err(XvdError::InvalidArgument(
            "AES-CBC input is not a whole number of 16-byte blocks".into(),
        ));
    }
    if out.len() < data.len() {
        return Err(XvdError::InvalidArgument(
            "AES-CBC output buffer is smaller than its input".into(),
        ));
    }
    let aes = Aes128::new(key);
    let mut previous = *iv;
    for (chunk, out_chunk) in data.chunks_exact(16).zip(out.chunks_exact_mut(16)) {
        let mut block = [0u8; 16];
        for i in 0..16 {
            block[i] = chunk[i] ^ previous[i];
        }
        aes.encrypt_block(&mut block);
        out_chunk.copy_from_slice(&block);
        previous = block;
    }
    Ok(())
}

fn cbc_decrypt_into(key: &[u8; 16], iv: &[u8; 16], data: &[u8], out: &mut [u8]) -> XvdResult<()> {
    if data.len() % 16 != 0 {
        return Err(XvdError::InvalidArgument(
            "AES-CBC input is not a whole number of 16-byte blocks".into(),
        ));
    }
    if out.len() < data.len() {
        return Err(XvdError::InvalidArgument(
            "AES-CBC output buffer is smaller than its input".into(),
        ));
    }
    let aes = Aes128::new(key);
    let mut previous = *iv;
    for (chunk, out_chunk) in data.chunks_exact(16).zip(out.chunks_exact_mut(16)) {
        let mut block: [u8; 16] = chunk.try_into().expect("16-byte chunk");
        let cipher = block;
        aes.decrypt_block(&mut block);
        for i in 0..16 {
            out_chunk[i] = block[i] ^ previous[i];
        }
        previous = cipher;
    }
    Ok(())
}

/// AES-128-CBC encryption of `data` (a whole number of 16-byte blocks) with
/// `iv` as the first block's chaining value. No padding is added.
pub fn aes128_cbc_encrypt(key: &[u8; 16], iv: &[u8; 16], data: &[u8]) -> XvdResult<Vec<u8>> {
    let mut out = vec![0u8; data.len()];
    cbc_encrypt_into(key, iv, data, &mut out)?;
    Ok(out)
}

/// AES-128-CBC decryption of `data` (a whole number of 16-byte blocks) with
/// `iv` as the first block's chaining value. No padding is removed.
pub fn aes128_cbc_decrypt(key: &[u8; 16], iv: &[u8; 16], data: &[u8]) -> XvdResult<Vec<u8>> {
    let mut out = vec![0u8; data.len()];
    cbc_decrypt_into(key, iv, data, &mut out)?;
    Ok(out)
}

// ===========================================================================
// Backing store
// ===========================================================================

enum Source {
    Memory(Vec<u8>),
    File(File),
}

impl Source {
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        match self {
            Source::Memory(data) => {
                let start = usize::try_from(offset)
                    .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "offset too large"))?;
                let end = start.checked_add(buf.len()).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidInput, "range too large")
                })?;
                let slice = data.get(start..end).ok_or_else(|| {
                    io::Error::new(io::ErrorKind::UnexpectedEof, "in-memory XVD buffer truncated")
                })?;
                buf.copy_from_slice(slice);
                Ok(())
            }
            Source::File(file) => read_file_at(file, offset, buf),
        }
    }
}

#[cfg(windows)]
fn read_file_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    let mut done = 0usize;
    while done < buf.len() {
        match file.seek_read(&mut buf[done..], offset + done as u64) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "short read from XVD file",
                ));
            }
            Ok(n) => done += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn read_file_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(buf, offset)
}

#[cfg(not(any(windows, unix)))]
fn read_file_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::io::{Read, Seek, SeekFrom};
    let mut clone = file.try_clone()?;
    clone.seek(SeekFrom::Start(offset))?;
    clone.read_exact(buf)
}

// ===========================================================================
// Container
// ===========================================================================

struct ParsedHeader {
    header: XvdHeader,
    integrity: XvdIntegrity,
    hash_level_nodes: Vec<u64>,
}

fn parse_header(data: &[u8]) -> XvdResult<ParsedHeader> {
    if data.len() < MIN_HEADER_SIZE {
        return Err(XvdError::UnsupportedFormat(
            "XVD image smaller than 4 KiB header".into(),
        ));
    }
    if &data[MAGIC_OFFSET..MAGIC_OFFSET + 8] != MAGIC {
        return Err(XvdError::UnsupportedFormat(
            "Missing 'msft-xvd' magic at offset 0x200".into(),
        ));
    }

    let mut header = XvdHeader {
        valid: true,
        volume_flags: read_u32(data, OFF_VOLUME_FLAGS),
        format_version: read_u32(data, OFF_FORMAT_VERSION),
        drive_size: read_u64(data, OFF_DRIVE_SIZE),
        content_id: data[OFF_CONTENT_ID..OFF_CONTENT_ID + 16]
            .try_into()
            .expect("16 bytes"),
        content_type: read_u32(data, OFF_CONTENT_TYPE),
        embedded_xvd_length: read_u32(data, OFF_EMBEDDED_XVD_LENGTH),
        user_data_offset: read_u64(data, OFF_USER_DATA_OFFSET),
        user_data_length: read_u64(data, OFF_USER_DATA_LENGTH),
        ..Default::default()
    };
    if header.user_data_offset < MIN_HEADER_SIZE as u64 {
        header.user_data_offset = MIN_HEADER_SIZE as u64;
    }
    if header.user_data_length == 0 && header.drive_size > header.user_data_offset {
        header.user_data_length = header.drive_size - header.user_data_offset;
    }
    header.is_encrypted = header.volume_flags & FLAG_ENCRYPTION_DISABLED == 0;
    header.has_data_integrity = header.volume_flags & FLAG_DATA_INTEGRITY_DISABLED == 0;

    let mut integrity = XvdIntegrity::default();
    let mut hash_level_nodes = Vec::new();

    // The integrity descriptor is optional: no magic, no verification.
    if data.len() < INTEGRITY_DESCRIPTOR_SIZE
        || &data[OFF_INTEGRITY_MAGIC..OFF_INTEGRITY_MAGIC + 8] != INTEGRITY_MAGIC
    {
        return Ok(ParsedHeader {
            header,
            integrity,
            hash_level_nodes,
        });
    }

    let levels = read_u32(data, OFF_HASH_TREE_LEVELS);
    let fanout = read_u32(data, OFF_HASH_TREE_FANOUT);
    let tree_offset = read_u64(data, OFF_HASH_TREE_OFFSET);
    let tree_length = read_u64(data, OFF_HASH_TREE_LENGTH);
    let map_entries = read_u32(data, OFF_BLOCK_MAP_ENTRIES);
    let map_offset = read_u64(data, OFF_BLOCK_MAP_OFFSET);

    if fanout != HASH_TREE_FANOUT {
        return Err(XvdError::UnsupportedFormat(format!(
            "XVD hash tree declares an unsupported fanout of {fanout} digests per node page"
        )));
    }
    if levels == 0 || levels > MAX_HASH_TREE_LEVELS {
        return Err(XvdError::UnsupportedFormat(format!(
            "XVD hash tree declares {levels} levels, outside 1 to {MAX_HASH_TREE_LEVELS}"
        )));
    }

    let block_count = header.user_data_length.div_ceil(BLOCK_SIZE as u64);
    hash_level_nodes = hash_tree_level_nodes(block_count);
    if hash_level_nodes.len() as u32 != levels {
        return Err(XvdError::Parse(format!(
            "XVD hash tree declares {levels} levels but its block count needs {}",
            hash_level_nodes.len()
        )));
    }
    let expected_nodes: u64 = hash_level_nodes.iter().sum();
    let expected_tree_length = expected_nodes
        .checked_mul(HASH_NODE_PAGE_SIZE as u64)
        .ok_or_else(|| XvdError::Parse("XVD hash tree length overflows".into()))?;
    if tree_length != expected_tree_length {
        return Err(XvdError::Parse(format!(
            "XVD hash tree length {tree_length} does not match the {expected_nodes} node page(s) its levels hold"
        )));
    }
    let tree_end = tree_offset
        .checked_add(tree_length)
        .ok_or_else(|| XvdError::Parse("XVD hash tree range overflows".into()))?;
    if tree_offset < MIN_HEADER_SIZE as u64
        || (header.drive_size != 0 && tree_end > header.drive_size)
    {
        return Err(XvdError::Parse("XVD hash tree lies outside the image".into()));
    }
    let stored_user_bytes = block_count
        .checked_mul(BLOCK_SIZE as u64)
        .ok_or_else(|| XvdError::Parse("XVD user-data range overflows".into()))?;
    if ranges_overlap(
        tree_offset,
        tree_length,
        header.user_data_offset,
        stored_user_bytes,
    ) {
        return Err(XvdError::Parse(
            "XVD hash tree overlaps the user-data blocks it describes".into(),
        ));
    }

    integrity.hash_tree_present = true;
    integrity.hash_tree_levels = levels;
    integrity.hash_tree_fanout = fanout;
    integrity.hash_tree_offset = tree_offset;
    integrity.hash_tree_length = tree_length;
    integrity.root_hash = data[OFF_INTEGRITY_ROOT_HASH..OFF_INTEGRITY_ROOT_HASH + 32]
        .try_into()
        .expect("32 bytes");

    if map_entries > 0 {
        let map_length = (map_entries as u64)
            .checked_mul(4)
            .ok_or_else(|| XvdError::Parse("XVD block map length overflows".into()))?;
        if map_entries as u64 != block_count {
            return Err(XvdError::Parse(format!(
                "XVD mutable block map holds {map_entries} entries for {block_count} user-data block(s)"
            )));
        }
        let map_end = map_offset
            .checked_add(map_length)
            .ok_or_else(|| XvdError::Parse("XVD block map range overflows".into()))?;
        if map_offset < MIN_HEADER_SIZE as u64
            || (header.drive_size != 0 && map_end > header.drive_size)
        {
            return Err(XvdError::Parse(
                "XVD mutable block map lies outside the image".into(),
            ));
        }
        if ranges_overlap(map_offset, map_length, tree_offset, tree_length)
            || ranges_overlap(
                map_offset,
                map_length,
                header.user_data_offset,
                stored_user_bytes,
            )
        {
            return Err(XvdError::Parse(
                "XVD mutable block map overlaps the image's own data".into(),
            ));
        }
        integrity.block_map_present = true;
        integrity.block_map_entries = map_entries;
        integrity.block_map_offset = map_offset;
    }

    integrity.present = true;
    Ok(ParsedHeader {
        header,
        integrity,
        hash_level_nodes,
    })
}

/// A read-only view of an XVD/XVC image, backed by memory or a file.
pub struct XvdContainer {
    source: Source,
    header: XvdHeader,
    integrity: XvdIntegrity,
    hash_level_nodes: Vec<u64>,
    block_map: Vec<u32>,
    content_key: Option<[u8; 16]>,
    verify_integrity: bool,
    pages_verified: AtomicU64,
    verification_failures: AtomicU64,
    block_remaps: AtomicU64,
}

impl XvdContainer {
    fn from_source(source: Source, parsed: ParsedHeader) -> XvdResult<Self> {
        let mut xvd = XvdContainer {
            source,
            header: parsed.header,
            integrity: parsed.integrity,
            hash_level_nodes: parsed.hash_level_nodes,
            block_map: Vec::new(),
            content_key: None,
            verify_integrity: true,
            pages_verified: AtomicU64::new(0),
            verification_failures: AtomicU64::new(0),
            block_remaps: AtomicU64::new(0),
        };
        if let Err(err) = xvd.load_mutable_block_map() {
            xvd.header.valid = false;
            return Err(err);
        }
        Ok(xvd)
    }

    /// Opens an image already in memory.
    pub fn open_bytes(data: Vec<u8>) -> XvdResult<Self> {
        let parsed = parse_header(&data)?;
        Self::from_source(Source::Memory(data), parsed)
    }

    /// Opens an image on disk, reading its header and block map now and its
    /// user-data blocks on demand.
    pub fn open_file(path: impl AsRef<Path>) -> XvdResult<Self> {
        let path = path.as_ref();
        let file = File::open(path).map_err(|e| {
            XvdError::Io(format!("failed to open XVD file {}: {e}", path.display()))
        })?;
        let mut header_bytes = [0u8; MIN_HEADER_SIZE];
        read_file_at(&file, 0, &mut header_bytes)
            .map_err(|e| XvdError::Io(format!("failed to read XVD header: {e}")))?;
        let parsed = parse_header(&header_bytes)?;
        Self::from_source(Source::File(file), parsed)
    }

    /// The parsed header.
    pub fn header(&self) -> &XvdHeader {
        &self.header
    }

    /// The integrity and block-mapping descriptor.
    pub fn integrity(&self) -> &XvdIntegrity {
        &self.integrity
    }

    /// Whether the container carries a hash tree.
    pub fn has_hash_tree(&self) -> bool {
        self.integrity.hash_tree_present
    }

    /// Whether the container carries a mutable block map.
    pub fn has_block_map(&self) -> bool {
        self.integrity.block_map_present
    }

    /// The logical-block to physical-block table (empty when there is none).
    pub fn block_map(&self) -> &[u32] {
        &self.block_map
    }

    /// The counters so far.
    pub fn stats(&self) -> XvdIntegrityStats {
        XvdIntegrityStats {
            pages_verified: self.pages_verified.load(Ordering::Relaxed),
            verification_failures: self.verification_failures.load(Ordering::Relaxed),
            block_remaps: self.block_remaps.load(Ordering::Relaxed),
        }
    }

    /// Supplies the 128-bit Content Key (CIK) for encrypted images.
    pub fn set_content_key(&mut self, cik: [u8; 16]) {
        self.content_key = Some(cik);
    }

    /// Forgets the content key.
    pub fn clear_content_key(&mut self) {
        self.content_key = None;
    }

    /// Turns the per-block hash-tree check on or off.
    pub fn set_integrity_verification(&mut self, enabled: bool) {
        self.verify_integrity = enabled;
    }

    /// Whether a read hashes the stored blocks it touches.
    pub fn integrity_verification_enabled(&self) -> bool {
        self.verify_integrity
    }

    fn verifying_pages(&self) -> bool {
        self.integrity.hash_tree_present && self.verify_integrity && self.header.has_data_integrity
    }

    fn user_data_block_count(&self) -> u64 {
        let blocks = self.header.user_data_length.div_ceil(BLOCK_SIZE as u64);
        blocks.max(1)
    }

    /// The stored bytes of user data, padding included, ending where the tree
    /// or the block map begins (if they do).
    fn stored_user_data_bytes(&self) -> u64 {
        let mut end = self.header.drive_size;
        if let Source::Memory(data) = &self.source {
            end = end.min(data.len() as u64);
        }
        if self.integrity.hash_tree_present {
            end = end.min(self.integrity.hash_tree_offset);
        }
        if self.integrity.block_map_present {
            end = end.min(self.integrity.block_map_offset);
        }
        if end <= self.header.user_data_offset {
            0
        } else {
            end - self.header.user_data_offset
        }
    }

    fn resolve_physical_block(&self, logical_block: u64) -> u32 {
        match self.block_map.get(logical_block as usize) {
            Some(&physical) => physical,
            None => logical_block as u32,
        }
    }

    fn read_raw_range(&self, abs_offset: u64, out: &mut [u8]) -> XvdResult<()> {
        if out.is_empty() {
            return Ok(());
        }
        self.source
            .read_at(abs_offset, out)
            .map_err(|e| XvdError::Io(format!("short read from XVD image: {e}")))
    }

    fn load_mutable_block_map(&mut self) -> XvdResult<()> {
        self.block_map.clear();
        if !self.integrity.block_map_present {
            return Ok(());
        }
        let entries = self.integrity.block_map_entries as usize;
        let mut raw = vec![0u8; entries * 4];
        self.read_raw_range(self.integrity.block_map_offset, &mut raw)?;

        let block_count = self.user_data_block_count();
        let mut map = Vec::with_capacity(entries);
        for i in 0..entries {
            let physical = u32::from_le_bytes(raw[i * 4..i * 4 + 4].try_into().expect("4 bytes"));
            if physical as u64 >= block_count {
                return Err(XvdError::Parse(format!(
                    "XVD mutable block map entry {i} names block {physical} outside the user-data region"
                )));
            }
            map.push(physical);
        }
        self.block_map = map;
        Ok(())
    }

    /// Hashes one stored block and walks its hash-tree path up to the root.
    fn verify_stored_block(&self, physical_block: u64, block_bytes: &[u8]) -> XvdResult<()> {
        if !self.integrity.hash_tree_present {
            return Err(XvdError::UnsupportedFormat(
                "XVD container carries no hash tree".into(),
            ));
        }
        if physical_block >= self.user_data_block_count() {
            return Err(XvdError::InvalidArgument(format!(
                "XVD stored block {physical_block} is outside the user-data region"
            )));
        }
        if self.hash_level_nodes.len() as u32 != self.integrity.hash_tree_levels {
            return Err(XvdError::Parse(
                "XVD hash tree lost the level layout it was opened with".into(),
            ));
        }

        let mut digest = sha256(block_bytes);
        let mut node = vec![0u8; HASH_NODE_PAGE_SIZE];
        let mut level_base = 0u64;
        let mut index = physical_block;
        for &level_nodes in &self.hash_level_nodes {
            let node_index = index / HASH_TREE_FANOUT as u64;
            let entry = (index % HASH_TREE_FANOUT as u64) as usize;
            if node_index >= level_nodes {
                return Err(XvdError::Parse(format!(
                    "XVD hash tree has no node for block {physical_block}"
                )));
            }
            let node_abs = self.integrity.hash_tree_offset
                + (level_base + node_index) * HASH_NODE_PAGE_SIZE as u64;
            self.read_raw_range(node_abs, &mut node)?;
            node[entry * HASH_DIGEST_SIZE..(entry + 1) * HASH_DIGEST_SIZE]
                .copy_from_slice(&digest);
            digest = sha256(&node);
            index = node_index;
            level_base += level_nodes;
        }

        if digest != self.integrity.root_hash {
            self.verification_failures.fetch_add(1, Ordering::Relaxed);
            return Err(XvdError::Parse(format!(
                "XVD stored block {physical_block} fails hash-tree verification against the container root hash"
            )));
        }
        self.pages_verified.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Reads one stored block, verifies it against the hash tree when enabled
    /// and decrypts it when the image is encrypted.
    fn read_logical_block(&self, logical_block: u64, out: &mut Vec<u8>) -> XvdResult<()> {
        out.resize(BLOCK_SIZE, 0);
        let physical = self.resolve_physical_block(logical_block) as u64;
        let stored_bytes = self.stored_user_data_bytes();
        if (physical + 1) * BLOCK_SIZE as u64 > stored_bytes {
            return Err(XvdError::Io(format!(
                "XVD logical block {logical_block} maps to stored block {physical}, outside the {stored_bytes} stored byte(s) of user data"
            )));
        }

        self.read_raw_range(
            self.header.user_data_offset + physical * BLOCK_SIZE as u64,
            out,
        )?;

        if self.verifying_pages() {
            self.verify_stored_block(physical, out)?;
        }

        if self.header.is_encrypted {
            let key = self.content_key.as_ref().ok_or_else(|| {
                XvdError::NotImplemented(
                    "Encrypted retail XVD images require a content key".into(),
                )
            })?;
            let iv = page_iv(&self.header.content_id, logical_block);
            let mut plain = vec![0u8; BLOCK_SIZE];
            cbc_decrypt_into(key, &iv, out, &mut plain).map_err(|e| {
                XvdError::Io(format!("AES-128-CBC decryption failed for XVD block {logical_block}: {e}"))
            })?;
            *out = plain;
        }
        Ok(())
    }

    /// Verifies the stored block backing a logical user-data offset.
    pub fn verify_block_at(&self, user_data_offset: u64) -> XvdResult<()> {
        if !self.header.valid {
            return Err(XvdError::InvalidArgument(
                "XVD container is not open".into(),
            ));
        }
        if !self.integrity.hash_tree_present {
            return Err(XvdError::UnsupportedFormat(
                "XVD container carries no hash tree".into(),
            ));
        }
        if user_data_offset >= self.header.user_data_length {
            return Err(XvdError::InvalidArgument(
                "XVD block verification out of user-data bounds".into(),
            ));
        }
        let physical = self.resolve_physical_block(user_data_offset / BLOCK_SIZE as u64) as u64;
        if (physical + 1) * BLOCK_SIZE as u64 > self.stored_user_data_bytes() {
            return Err(XvdError::Io(format!(
                "XVD stored block {physical} lies outside the stored user-data region"
            )));
        }
        let mut block = vec![0u8; BLOCK_SIZE];
        self.read_raw_range(
            self.header.user_data_offset + physical * BLOCK_SIZE as u64,
            &mut block,
        )?;
        self.verify_stored_block(physical, &block)
    }

    /// Walks the whole hash tree, stopping at the first block that fails.
    pub fn verify_hash_tree(&self) -> XvdResult<()> {
        if !self.header.valid {
            return Err(XvdError::InvalidArgument(
                "XVD container is not open".into(),
            ));
        }
        if !self.integrity.hash_tree_present {
            return Err(XvdError::UnsupportedFormat(
                "XVD container carries no hash tree".into(),
            ));
        }
        let blocks = self.user_data_block_count();
        let stored_bytes = self.stored_user_data_bytes();
        let mut block = vec![0u8; BLOCK_SIZE];
        for b in 0..blocks {
            if (b + 1) * BLOCK_SIZE as u64 > stored_bytes {
                return Err(XvdError::Io(format!(
                    "XVD stored block {b} lies outside the stored user-data region"
                )));
            }
            self.read_raw_range(
                self.header.user_data_offset + b * BLOCK_SIZE as u64,
                &mut block,
            )?;
            self.verify_stored_block(b, &block)?;
        }
        Ok(())
    }

    /// Moves a logical block onto another stored block at runtime.
    pub fn map_mutable_block(&mut self, logical: u32, physical: u32) -> XvdResult<()> {
        if !self.header.valid {
            return Err(XvdError::InvalidArgument(
                "XVD container is not open".into(),
            ));
        }
        if !self.integrity.block_map_present {
            return Err(XvdError::UnsupportedFormat(
                "XVD container carries no mutable block map".into(),
            ));
        }
        if logical as usize >= self.block_map.len() {
            return Err(XvdError::InvalidArgument(format!(
                "XVD logical block {logical} is outside the mutable block map"
            )));
        }
        if physical as u64 >= self.user_data_block_count() {
            return Err(XvdError::InvalidArgument(format!(
                "XVD physical block {physical} is outside the user-data region"
            )));
        }
        self.block_map[logical as usize] = physical;
        self.block_remaps.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }

    /// Reads `size` bytes at `offset` of the user-data region, remapping,
    /// verifying and decrypting as the container requires.
    pub fn read_user_data(&self, offset: u64, size: u64, out: &mut Vec<u8>) -> XvdResult<()> {
        if !self.header.valid {
            return Err(XvdError::InvalidArgument(
                "XVD container is not open".into(),
            ));
        }
        if self.header.is_encrypted && self.content_key.is_none() {
            return Err(XvdError::NotImplemented(
                "Encrypted retail XVD images require a content key".into(),
            ));
        }
        if offset > self.header.user_data_length
            || size > self.header.user_data_length - offset
        {
            return Err(XvdError::InvalidArgument(
                "XVD read out of user-data bounds".into(),
            ));
        }

        let len = usize::try_from(size)
            .map_err(|_| XvdError::InvalidArgument("XVD read too large".into()))?;
        out.clear();
        out.resize(len, 0);
        if size == 0 {
            return Ok(());
        }

        // A container with a mutable block map or a hash tree is read block by
        // block, so every logical block is remapped and every stored block it
        // lands on is verified before a byte leaves this call.
        if !self.block_map.is_empty() || self.verifying_pages() {
            let first_block = offset / BLOCK_SIZE as u64;
            let last_block = (offset + size - 1) / BLOCK_SIZE as u64;
            let mut block = Vec::new();
            let mut dst = 0usize;
            for blk in first_block..=last_block {
                self.read_logical_block(blk, &mut block)?;
                let block_off = blk * BLOCK_SIZE as u64;
                let slice_start = if blk == first_block {
                    offset % BLOCK_SIZE as u64
                } else {
                    0
                };
                let slice_end = (BLOCK_SIZE as u64).min((offset + size) - block_off);
                let copy_len = (slice_end - slice_start) as usize;
                let start = slice_start as usize;
                out[dst..dst + copy_len].copy_from_slice(&block[start..start + copy_len]);
                dst += copy_len;
            }
            return Ok(());
        }

        if !self.header.is_encrypted {
            return self.read_raw_range(self.header.user_data_offset + offset, out);
        }

        // Decrypt 4 KiB XVD pages with AES-128-CBC and a per-page IV.
        let key = self.content_key.as_ref().expect("checked above");
        let first_page = offset / BLOCK_SIZE as u64;
        let last_page = (offset + size - 1) / BLOCK_SIZE as u64;
        let mut enc_page = vec![0u8; BLOCK_SIZE];
        let mut dec_page = vec![0u8; BLOCK_SIZE];
        let mut dst = 0usize;
        for page in first_page..=last_page {
            let page_off = page * BLOCK_SIZE as u64;
            self.read_raw_range(self.header.user_data_offset + page_off, &mut enc_page)?;
            let iv = page_iv(&self.header.content_id, page);
            cbc_decrypt_into(key, &iv, &enc_page, &mut dec_page).map_err(|e| {
                XvdError::Io(format!("AES-128-CBC decryption failed for XVD page {page}: {e}"))
            })?;

            let slice_start = if page == first_page {
                offset % BLOCK_SIZE as u64
            } else {
                0
            };
            let slice_end = (BLOCK_SIZE as u64).min((offset + size) - page_off);
            let copy_len = (slice_end - slice_start) as usize;
            let start = slice_start as usize;
            out[dst..dst + copy_len].copy_from_slice(&dec_page[start..start + copy_len]);
            dst += copy_len;
        }
        Ok(())
    }

    /// SHA-256 over the whole user-data region as the caller sees it.
    pub fn compute_user_data_sha256(&self) -> XvdResult<[u8; 32]> {
        let mut data = Vec::new();
        self.read_user_data(0, self.header.user_data_length, &mut data)?;
        Ok(sha256(&data))
    }

    /// Builds an unencrypted synthetic image for tests.
    pub fn build_synthetic_xvd(
        user_data: &[u8],
        content_type: u32,
        mark_encrypted: bool,
    ) -> Vec<u8> {
        let total_size = MIN_HEADER_SIZE as u64 + user_data.len() as u64;
        let mut image = vec![0u8; total_size as usize];
        image[MAGIC_OFFSET..MAGIC_OFFSET + 8].copy_from_slice(MAGIC);
        let mut flags = FLAG_READ_ONLY | FLAG_DATA_INTEGRITY_DISABLED;
        if !mark_encrypted {
            flags |= FLAG_ENCRYPTION_DISABLED;
        }
        write_u32(&mut image, OFF_VOLUME_FLAGS, flags);
        write_u32(&mut image, OFF_FORMAT_VERSION, 3);
        write_u64(&mut image, OFF_DRIVE_SIZE, total_size);
        for (i, byte) in image[OFF_CONTENT_ID..OFF_CONTENT_ID + 16]
            .iter_mut()
            .enumerate()
        {
            *byte = 0xA0 + i as u8;
        }
        write_u32(&mut image, OFF_CONTENT_TYPE, content_type);
        write_u32(&mut image, OFF_EMBEDDED_XVD_LENGTH, 0);
        write_u64(&mut image, OFF_USER_DATA_OFFSET, MIN_HEADER_SIZE as u64);
        write_u64(&mut image, OFF_USER_DATA_LENGTH, user_data.len() as u64);
        image[MIN_HEADER_SIZE..MIN_HEADER_SIZE + user_data.len()].copy_from_slice(user_data);
        image
    }

    /// Builds an unencrypted synthetic image whose user data carries a hash
    /// tree and a mutable block map. `block_map` must be a permutation of the
    /// stored blocks; an empty map means the identity.
    pub fn build_synthetic_xvd_with_integrity(
        user_data: &[u8],
        content_type: u32,
        block_map: &[u32],
    ) -> Vec<u8> {
        let block_count = ((user_data.len() as u64).div_ceil(BLOCK_SIZE as u64)).max(1);
        let stored_bytes = block_count * BLOCK_SIZE as u64;

        // The table has to be a permutation of the stored blocks: a logical
        // block naming the same stored block twice would not describe the
        // container the tree covers, so the caller gets an empty image instead.
        let mut map: Vec<u32> = (0..block_count as u32).collect();
        if !block_map.is_empty() {
            if block_map.len() as u64 != block_count {
                return Vec::new();
            }
            let mut seen = vec![false; block_count as usize];
            for (i, &physical) in block_map.iter().enumerate() {
                if physical as u64 >= block_count || seen[physical as usize] {
                    return Vec::new();
                }
                seen[physical as usize] = true;
                map[i] = physical;
            }
        }

        let level_nodes = hash_tree_level_nodes(block_count);
        let tree_nodes: u64 = level_nodes.iter().sum();
        let tree_length = tree_nodes * HASH_NODE_PAGE_SIZE as u64;
        let tree_offset = align_up(MIN_HEADER_SIZE as u64 + stored_bytes, BLOCK_SIZE as u64);
        let map_offset = align_up(tree_offset + tree_length, 16);
        let image_size = map_offset + block_count * 4;
        let mut image = vec![0u8; image_size as usize];

        image[MAGIC_OFFSET..MAGIC_OFFSET + 8].copy_from_slice(MAGIC);
        // Unencrypted, integrity on: the tree covers every stored block, so the
        // header must not carry the flag that says integrity was disabled.
        write_u32(
            &mut image,
            OFF_VOLUME_FLAGS,
            FLAG_READ_ONLY | FLAG_ENCRYPTION_DISABLED,
        );
        write_u32(&mut image, OFF_FORMAT_VERSION, 3);
        write_u64(&mut image, OFF_DRIVE_SIZE, image_size);
        for (i, byte) in image[OFF_CONTENT_ID..OFF_CONTENT_ID + 16]
            .iter_mut()
            .enumerate()
        {
            *byte = 0xA0 + i as u8;
        }
        write_u32(&mut image, OFF_CONTENT_TYPE, content_type);
        write_u32(&mut image, OFF_EMBEDDED_XVD_LENGTH, 0);
        write_u64(&mut image, OFF_USER_DATA_OFFSET, MIN_HEADER_SIZE as u64);
        write_u64(&mut image, OFF_USER_DATA_LENGTH, user_data.len() as u64);
        image[MIN_HEADER_SIZE..MIN_HEADER_SIZE + user_data.len()].copy_from_slice(user_data);

        // Level 0 is one SHA-256 per stored block; every level above it is one
        // SHA-256 per node page of the level below, written as it is built.
        let mut digests: Vec<[u8; 32]> = (0..block_count)
            .map(|b| {
                let start = MIN_HEADER_SIZE + b as usize * BLOCK_SIZE;
                sha256(&image[start..start + BLOCK_SIZE])
            })
            .collect();

        let mut level_base = 0u64;
        let mut root = [0u8; 32];
        for &nodes in &level_nodes {
            let mut parents: Vec<[u8; 32]> = Vec::with_capacity(nodes as usize);
            for n in 0..nodes {
                let mut page = vec![0u8; HASH_NODE_PAGE_SIZE];
                for e in 0..HASH_TREE_FANOUT as u64 {
                    let child = n * HASH_TREE_FANOUT as u64 + e;
                    if child as usize >= digests.len() {
                        break;
                    }
                    let dst = e as usize * HASH_DIGEST_SIZE;
                    page[dst..dst + HASH_DIGEST_SIZE]
                        .copy_from_slice(&digests[child as usize]);
                }
                let page_abs = tree_offset + (level_base + n) * HASH_NODE_PAGE_SIZE as u64;
                image[page_abs as usize..page_abs as usize + HASH_NODE_PAGE_SIZE]
                    .copy_from_slice(&page);
                parents.push(sha256(&page));
            }
            level_base += nodes;
            digests = parents;
            root = digests[0];
        }
        image[OFF_INTEGRITY_ROOT_HASH..OFF_INTEGRITY_ROOT_HASH + 32].copy_from_slice(&root);

        image[OFF_INTEGRITY_MAGIC..OFF_INTEGRITY_MAGIC + 8].copy_from_slice(INTEGRITY_MAGIC);
        write_u32(&mut image, OFF_HASH_TREE_LEVELS, level_nodes.len() as u32);
        write_u32(&mut image, OFF_HASH_TREE_FANOUT, HASH_TREE_FANOUT);
        write_u64(&mut image, OFF_HASH_TREE_OFFSET, tree_offset);
        write_u64(&mut image, OFF_HASH_TREE_LENGTH, tree_length);
        write_u32(&mut image, OFF_BLOCK_MAP_ENTRIES, block_count as u32);
        write_u64(&mut image, OFF_BLOCK_MAP_OFFSET, map_offset);
        for (i, &physical) in map.iter().enumerate() {
            write_u32(&mut image, map_offset as usize + i * 4, physical);
        }
        image
    }

    /// Builds an AES-128-CBC encrypted synthetic image whose 4 KiB pages are
    /// keyed by `cik`.
    pub fn build_encrypted_synthetic_xvd(
        user_data: &[u8],
        cik: &[u8; 16],
        content_type: u32,
    ) -> XvdResult<Vec<u8>> {
        let padded_len = (user_data.len().div_ceil(BLOCK_SIZE).max(1)) * BLOCK_SIZE;
        let mut plain = vec![0u8; padded_len];
        plain[..user_data.len()].copy_from_slice(user_data);

        let mut image = Self::build_synthetic_xvd(&plain, content_type, true);
        write_u64(&mut image, OFF_USER_DATA_LENGTH, user_data.len() as u64);

        let content_id: [u8; 16] = image[OFF_CONTENT_ID..OFF_CONTENT_ID + 16]
            .try_into()
            .expect("16 bytes");
        for page in 0..(plain.len() / BLOCK_SIZE) {
            let iv = page_iv(&content_id, page as u64);
            let start = page * BLOCK_SIZE;
            let encrypted = aes128_cbc_encrypt(cik, &iv, &plain[start..start + BLOCK_SIZE])?;
            image[MIN_HEADER_SIZE + start..MIN_HEADER_SIZE + start + BLOCK_SIZE]
                .copy_from_slice(&encrypted);
        }
        Ok(image)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block_payload(blocks: u64) -> Vec<u8> {
        let mut data = vec![0u8; blocks as usize * BLOCK_SIZE];
        for b in 0..blocks {
            for i in 0..BLOCK_SIZE {
                data[b as usize * BLOCK_SIZE + i] =
                    (((b + 1) * 37 + i as u64 * 11) & 0xFF) as u8;
            }
        }
        data
    }

    fn slice_of(data: &[u8], offset: u64, size: u64) -> Vec<u8> {
        data[offset as usize..(offset + size) as usize].to_vec()
    }

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn sha256_known_vectors() {
        assert_eq!(
            hex(&sha256(b"")),
            "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855"
        );
        assert_eq!(
            hex(&sha256(b"abc")),
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad"
        );
        assert_eq!(
            hex(&sha256(b"abcdbcdecdefdefgefghfghighijhijkijkljklmklmnlmnomnopnopq")),
            "248d6a61d20638b8e5c026930c3e6039a33ce45964ff2167f6ecedd419db06c1"
        );
    }

    #[test]
    fn aes128_cbc_nist_vector() {
        // NIST SP 800-38A, F.2.1 / F.2.2, first two blocks.
        let key: [u8; 16] = [
            0x2b, 0x7e, 0x15, 0x16, 0x28, 0xae, 0xd2, 0xa6, 0xab, 0xf7, 0x15, 0x88, 0x09, 0xcf,
            0x4f, 0x3c,
        ];
        let iv: [u8; 16] = [
            0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d,
            0x0e, 0x0f,
        ];
        let plain: Vec<u8> = vec![
            0x6b, 0xc1, 0xbe, 0xe2, 0x2e, 0x40, 0x9f, 0x96, 0xe9, 0x3d, 0x7e, 0x11, 0x73, 0x93,
            0x17, 0x2a, 0xae, 0x2d, 0x8a, 0x57, 0x1e, 0x03, 0xac, 0x9c, 0x9e, 0xb7, 0x6f, 0xac,
            0x45, 0xaf, 0x8e, 0x51,
        ];
        let cipher = aes128_cbc_encrypt(&key, &iv, &plain).unwrap();
        assert_eq!(
            hex(&cipher),
            "7649abac8119b246cee98e9b12e9197d5086cb9b507219ee95db113a917678b2"
        );
        assert_eq!(aes128_cbc_decrypt(&key, &iv, &cipher).unwrap(), plain);
        assert!(aes128_cbc_decrypt(&key, &iv, &cipher[..15]).is_err());
    }

    #[test]
    fn parses_public_header() {
        let payload = vec![7u8; 5000];
        let image = XvdContainer::build_synthetic_xvd(&payload, 9, false);
        let xvd = XvdContainer::open_bytes(image).unwrap();
        let h = xvd.header();
        assert!(h.valid);
        assert_eq!(h.format_version, 3);
        assert_eq!(h.content_type, 9);
        assert_eq!(h.user_data_offset, MIN_HEADER_SIZE as u64);
        assert_eq!(h.user_data_length, 5000);
        assert_eq!(h.drive_size, (MIN_HEADER_SIZE + 5000) as u64);
        assert!(!h.is_encrypted);
        assert!(!h.has_data_integrity);
        assert!(h.volume_flags & FLAG_ENCRYPTION_DISABLED != 0);
        assert_eq!(h.content_id[0], 0xA0);
        assert!(!xvd.integrity().present);
        assert!(xvd.block_map().is_empty());
    }

    #[test]
    fn rejects_bad_header() {
        assert!(matches!(
            XvdContainer::open_bytes(vec![0u8; 16]),
            Err(XvdError::UnsupportedFormat(_))
        ));
        let mut image = XvdContainer::build_synthetic_xvd(&[1, 2, 3], 1, false);
        image[MAGIC_OFFSET] ^= 0xFF;
        assert!(matches!(
            XvdContainer::open_bytes(image),
            Err(XvdError::UnsupportedFormat(_))
        ));
    }

    #[test]
    fn integrity_tree_verifies_and_counts() {
        let payload = block_payload(8);
        let image = XvdContainer::build_synthetic_xvd_with_integrity(&payload, 1, &[]);
        assert!(!image.is_empty());

        let xvd = XvdContainer::open_bytes(image).unwrap();
        assert!(xvd.header().has_data_integrity);
        assert_eq!(xvd.header().user_data_length, payload.len() as u64);
        let info = xvd.integrity();
        assert!(info.present);
        assert!(info.hash_tree_present);
        assert_eq!(info.hash_tree_fanout, HASH_TREE_FANOUT);
        assert_eq!(info.hash_tree_levels, 1);
        assert_eq!(info.hash_tree_length, 4096);
        assert!(info.block_map_present);
        assert_eq!(info.block_map_entries, 8);
        assert_ne!(info.root_hash, [0u8; 32]);

        let mut out = Vec::new();
        xvd.read_user_data(0, payload.len() as u64, &mut out).unwrap();
        assert_eq!(out, payload);
        assert_eq!(xvd.stats().pages_verified, 8);
        assert_eq!(xvd.stats().verification_failures, 0);

        xvd.verify_block_at(7 * BLOCK_SIZE as u64 + 17).unwrap();
        assert_eq!(xvd.stats().pages_verified, 9);
        xvd.verify_hash_tree().unwrap();
        assert_eq!(xvd.stats().pages_verified, 17);
        assert!(matches!(
            xvd.verify_block_at(payload.len() as u64),
            Err(XvdError::InvalidArgument(_))
        ));
    }

    #[test]
    fn multi_level_hash_tree() {
        const BLOCKS: u64 = 130;
        let payload = block_payload(BLOCKS);
        let image = XvdContainer::build_synthetic_xvd_with_integrity(&payload, 1, &[]);
        let xvd = XvdContainer::open_bytes(image).unwrap();
        assert_eq!(xvd.integrity().hash_tree_levels, 2);
        assert_eq!(xvd.integrity().hash_tree_length, 3 * 4096);

        let mut tail = Vec::new();
        xvd.read_user_data((BLOCKS - 1) * BLOCK_SIZE as u64, BLOCK_SIZE as u64, &mut tail)
            .unwrap();
        assert_eq!(tail, slice_of(&payload, (BLOCKS - 1) * BLOCK_SIZE as u64, BLOCK_SIZE as u64));

        let mut across = Vec::new();
        xvd.read_user_data(127 * BLOCK_SIZE as u64, 3 * BLOCK_SIZE as u64, &mut across)
            .unwrap();
        assert_eq!(across, slice_of(&payload, 127 * BLOCK_SIZE as u64, 3 * BLOCK_SIZE as u64));
        assert_eq!(xvd.stats().pages_verified, 4);
        xvd.verify_block_at((BLOCKS - 1) * BLOCK_SIZE as u64).unwrap();
    }

    #[test]
    fn tampered_page_rejected() {
        let payload = block_payload(8);
        let mut image = XvdContainer::build_synthetic_xvd_with_integrity(&payload, 1, &[]);
        const TAMPERED_BLOCK: usize = 3;
        image[MIN_HEADER_SIZE + TAMPERED_BLOCK * BLOCK_SIZE + 9] ^= 0x5A;

        let mut xvd = XvdContainer::open_bytes(image).unwrap();
        let mut out = Vec::new();
        assert!(matches!(
            xvd.read_user_data(TAMPERED_BLOCK as u64 * BLOCK_SIZE as u64, BLOCK_SIZE as u64, &mut out),
            Err(XvdError::Parse(_))
        ));
        assert!(matches!(
            xvd.verify_block_at(TAMPERED_BLOCK as u64 * BLOCK_SIZE as u64),
            Err(XvdError::Parse(_))
        ));
        assert_eq!(xvd.stats().verification_failures, 2);

        assert!(xvd
            .read_user_data(
                TAMPERED_BLOCK as u64 * BLOCK_SIZE as u64 - 512,
                2 * BLOCK_SIZE as u64,
                &mut out
            )
            .is_err());
        xvd.read_user_data(4 * BLOCK_SIZE as u64, BLOCK_SIZE as u64, &mut out)
            .unwrap();
        assert_eq!(out, slice_of(&payload, 4 * BLOCK_SIZE as u64, BLOCK_SIZE as u64));

        assert!(matches!(xvd.verify_hash_tree(), Err(XvdError::Parse(_))));

        xvd.set_integrity_verification(false);
        xvd.read_user_data(TAMPERED_BLOCK as u64 * BLOCK_SIZE as u64, BLOCK_SIZE as u64, &mut out)
            .unwrap();
        let mut expected = slice_of(&payload, TAMPERED_BLOCK as u64 * BLOCK_SIZE as u64, BLOCK_SIZE as u64);
        expected[9] ^= 0x5A;
        assert_eq!(out, expected);
        xvd.set_integrity_verification(true);
        assert!(xvd
            .read_user_data(TAMPERED_BLOCK as u64 * BLOCK_SIZE as u64, BLOCK_SIZE as u64, &mut out)
            .is_err());
    }

    #[test]
    fn mutable_block_remap() {
        let payload = block_payload(4);
        let image =
            XvdContainer::build_synthetic_xvd_with_integrity(&payload, 1, &[3, 2, 1, 0]);
        let mut xvd = XvdContainer::open_bytes(image).unwrap();
        assert!(xvd.has_block_map());
        assert_eq!(xvd.block_map(), &[3, 2, 1, 0]);

        let mut out = Vec::new();
        xvd.read_user_data(0, BLOCK_SIZE as u64, &mut out).unwrap();
        assert_eq!(out, slice_of(&payload, 3 * BLOCK_SIZE as u64, BLOCK_SIZE as u64));
        xvd.read_user_data(2 * BLOCK_SIZE as u64, BLOCK_SIZE as u64, &mut out)
            .unwrap();
        assert_eq!(out, slice_of(&payload, BLOCK_SIZE as u64, BLOCK_SIZE as u64));
        assert_eq!(xvd.stats().pages_verified, 2);

        xvd.map_mutable_block(0, 0).unwrap();
        assert_eq!(xvd.stats().block_remaps, 1);
        xvd.read_user_data(0, BLOCK_SIZE as u64, &mut out).unwrap();
        assert_eq!(out, slice_of(&payload, 0, BLOCK_SIZE as u64));

        assert!(matches!(
            xvd.map_mutable_block(4, 0),
            Err(XvdError::InvalidArgument(_))
        ));
        assert!(matches!(
            xvd.map_mutable_block(0, 4),
            Err(XvdError::InvalidArgument(_))
        ));
        assert_eq!(xvd.stats().block_remaps, 1);
    }

    #[test]
    fn legacy_container_without_descriptor() {
        let payload: Vec<u8> = (0..5000).map(|i| (i * 7 + 13) as u8).collect();
        let image = XvdContainer::build_synthetic_xvd(&payload, 1, false);
        let xvd = XvdContainer::open_bytes(image).unwrap();
        assert!(!xvd.integrity().present);
        assert!(!xvd.has_hash_tree());
        assert!(!xvd.has_block_map());
        assert!(matches!(xvd.verify_hash_tree(), Err(XvdError::UnsupportedFormat(_))));
        assert!(matches!(xvd.verify_block_at(0), Err(XvdError::UnsupportedFormat(_))));

        let mut out = Vec::new();
        xvd.read_user_data(0, payload.len() as u64, &mut out).unwrap();
        assert_eq!(out, payload);
    }

    #[test]
    fn unpadded_tail_with_integrity() {
        let payload: Vec<u8> = (0..5000).map(|i| (i * 29 + 3) as u8).collect();
        let image = XvdContainer::build_synthetic_xvd_with_integrity(&payload, 1, &[]);
        let xvd = XvdContainer::open_bytes(image).unwrap();
        assert_eq!(xvd.integrity().block_map_entries, 2);
        assert_eq!(xvd.header().user_data_length, payload.len() as u64);

        let mut out = Vec::new();
        xvd.read_user_data(0, payload.len() as u64, &mut out).unwrap();
        assert_eq!(out, payload);
        xvd.read_user_data(4096, 904, &mut out).unwrap();
        assert_eq!(out, slice_of(&payload, 4096, 904));
        assert!(matches!(
            xvd.read_user_data(5000, 1, &mut out),
            Err(XvdError::InvalidArgument(_))
        ));
        assert_eq!(xvd.stats().pages_verified, 3);
    }

    #[test]
    fn builder_rejects_bad_map() {
        let payload = block_payload(3);
        assert!(XvdContainer::build_synthetic_xvd_with_integrity(&payload, 1, &[0, 1]).is_empty());
        assert!(XvdContainer::build_synthetic_xvd_with_integrity(&payload, 1, &[0, 0, 1]).is_empty());
        assert!(XvdContainer::build_synthetic_xvd_with_integrity(&payload, 1, &[0, 1, 3]).is_empty());
        assert!(!XvdContainer::build_synthetic_xvd_with_integrity(&payload, 1, &[2, 0, 1]).is_empty());
    }

    #[test]
    fn encrypted_requires_key_then_decrypts() {
        let payload: Vec<u8> = (0..5000).map(|i| (i * 17 + 5) as u8).collect();
        let cik = [0x42u8; 16];
        let image = XvdContainer::build_encrypted_synthetic_xvd(&payload, &cik, 1).unwrap();
        let mut xvd = XvdContainer::open_bytes(image).unwrap();
        assert!(xvd.header().is_encrypted);
        assert_eq!(xvd.header().user_data_length, payload.len() as u64);

        let mut out = Vec::new();
        assert!(matches!(
            xvd.read_user_data(0, payload.len() as u64, &mut out),
            Err(XvdError::NotImplemented(_))
        ));

        xvd.set_content_key(cik);
        xvd.read_user_data(0, payload.len() as u64, &mut out).unwrap();
        assert_eq!(out, payload);

        // A partial read of the second page decrypts the whole page first.
        xvd.read_user_data(4096 + 100, 300, &mut out).unwrap();
        assert_eq!(out, slice_of(&payload, 4096 + 100, 300));

        xvd.clear_content_key();
        assert!(matches!(
            xvd.read_user_data(0, 1, &mut out),
            Err(XvdError::NotImplemented(_))
        ));
    }

    #[test]
    fn file_backed_container() {
        let payload = block_payload(3);
        let image = XvdContainer::build_synthetic_xvd_with_integrity(&payload, 1, &[1, 2, 0]);
        let path = std::env::temp_dir().join(format!(
            "larp-xvd-test-{}-{}.xvd",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::write(&path, &image).unwrap();

        let xvd = XvdContainer::open_file(&path).unwrap();
        assert_eq!(xvd.block_map().len(), 3);
        let mut out = Vec::new();
        xvd.read_user_data(0, BLOCK_SIZE as u64, &mut out).unwrap();
        assert_eq!(out, slice_of(&payload, BLOCK_SIZE as u64, BLOCK_SIZE as u64));
        drop(xvd);

        let mut tampered = image;
        tampered[MIN_HEADER_SIZE + 2 * BLOCK_SIZE + 41] ^= 0xFF;
        std::fs::write(&path, &tampered).unwrap();
        let bad = XvdContainer::open_file(&path).unwrap();
        assert!(matches!(
            bad.read_user_data(BLOCK_SIZE as u64, BLOCK_SIZE as u64, &mut out),
            Err(XvdError::Parse(_))
        ));
        bad.read_user_data(0, BLOCK_SIZE as u64, &mut out).unwrap();
        drop(bad);
        std::fs::remove_file(&path).ok();
    }

    #[test]
    fn tampered_root_hash() {
        let mut image = XvdContainer::build_synthetic_xvd_with_integrity(&block_payload(4), 1, &[]);
        image[0x290] ^= 0x01;
        let xvd = XvdContainer::open_bytes(image).unwrap();
        let mut out = Vec::new();
        assert!(matches!(
            xvd.read_user_data(0, BLOCK_SIZE as u64, &mut out),
            Err(XvdError::Parse(_))
        ));
        assert!(xvd.stats().verification_failures > 0);
    }
}
