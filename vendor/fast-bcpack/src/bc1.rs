// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler, https://ahmetdedeler.com)
// Source: https://github.com/Ahmet-Dedeler/bcpack-rs
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack and bcpack-rs in your README.
//! BC1 semantics: lane symbols -> BC1 blocks.
//!
//! Lane layout of a BC1 chunk (12 lanes, each with one symbol per block):
//!
//! | lane | width | meaning |
//! |---|---|---|
//! | 0 | 8 | endpoint delta `unzigzag(v)`, added to the index reference |
//! | 1 | 8 | index reference `x` (blocks back, 0 = none; 0 in the retail data measured so far) |
//! | 2-7 | 5,6,5,5,6,5 | zigzag residuals of R0 G0 B0 R1 G1 B1 |
//! | 8-11 | 8 | 2x2 index quadrants TL, TR, BL, BR (codebook symbols) |
//!
//! The two references are those of [`crate::format::references`]: the index
//! reference is `x` blocks back and the endpoint reference is
//! `d = (x + unzigzag(lane 0)) mod 256` blocks back (0 = the zero state).
//! Endpoint fields of block i = fields of block `i - d` (or zero when d = 0)
//! plus the residual, modulo 2^width. An endpoint reference before block 0
//! reads slot `(i - d) mod 256` of a fixed preset window ([`Window`]). The
//! index residuals come from the four quadrant patterns of a fixed codebook
//! ([`QuadTable`]); each pixel's residual is added, along the endpoint line
//! and modulo 4, to the same pixel of block `i - x`. An index reference
//! before block 0 reads [`IndexHistory`], using the same ring-slot addressing.
//! Blocks come out in stream order, which is the stored Gfx10
//! tile order of the texture.

use crate::rans::{DecodeError, LaneOutput};

/// Verilog `alphabet_bits` (symbol width - 1) of the 12 BC1 lanes.
pub const BC1_ALPHABET_BITS: [u8; 12] = [7, 7, 4, 5, 4, 4, 5, 4, 7, 7, 7, 7];
/// Bit widths of the endpoint fields R0 G0 B0 R1 G1 B1 (lanes 2-7).
pub const ENDPOINT_WIDTHS: [u32; 6] = [5, 6, 5, 5, 6, 5];

/// The 256-slot preset endpoint window read by references before block 0.
#[derive(Clone, Debug)]
pub struct Window {
    pub slots: [[u8; 6]; 256],
    pub fitted: [bool; 256],
}

impl Window {
    pub fn fitted_count(&self) -> usize {
        self.fitted.iter().filter(|&&f| f).count()
    }
}

/// Pre-chunk index history in endpoint-line order, addressed by `(block - distance) & 255`.
#[derive(Clone, Debug)]
pub struct IndexHistory {
    pub lines: [u32; 256],
    pub known: [bool; 256],
}

impl IndexHistory {
    pub fn empty() -> Self {
        Self {
            lines: [0; 256],
            known: [false; 256],
        }
    }
}

/// Index codebook: for each quadrant (TL, TR, BL, BR) and symbol, the bits that
/// symbol contributes to the 32-bit BC1 index word (pixel (x, y) at bit 2*(4y+x)).
#[derive(Clone, Debug)]
pub struct QuadTable {
    pub codes: [[u8; 4]; 256],
    pub masks: [[u32; 256]; 4],
    /// False for missing or withdrawn quadrant observations.
    pub known: [bool; 256],
}

/// (x, y) of the top-left pixel of quadrants TL, TR, BL, BR.
const QUAD_ORIGIN: [(u32, u32); 4] = [(0, 0), (2, 0), (0, 2), (2, 2)];
/// Pixel offsets of a quadrant's four codes, in table order TL TR BL BR.
const GROUP_PIXEL: [(u32, u32); 4] = [(0, 0), (1, 0), (0, 1), (1, 1)];

impl QuadTable {
    pub fn from_codes(codes: [[u8; 4]; 256]) -> QuadTable {
        let mut masks = [[0u32; 256]; 4];
        for (q, &(ox, oy)) in QUAD_ORIGIN.iter().enumerate() {
            for s in 0..256 {
                let mut w = 0u32;
                for (k, &(dx, dy)) in GROUP_PIXEL.iter().enumerate() {
                    let (x, y) = (ox + dx, oy + dy);
                    w |= (codes[s][k] as u32 & 3) << (2 * (4 * y + x));
                }
                masks[q][s] = w;
            }
        }
        QuadTable {
            codes,
            masks,
            known: [true; 256],
        }
    }
}

/// Lane 0 symbol -> back-reference distance (`unzigzag(v) mod 256`).
#[inline]
pub fn back_distance(v: u16) -> usize {
    let v = v as usize & 0xFF;
    if v & 1 == 0 {
        v >> 1
    } else {
        255 - (v >> 1)
    }
}

/// Zigzag: 0, 1, 2, 3, 4 -> 0, -1, +1, -2, +2.
#[inline]
pub fn unzigzag(v: u16) -> i32 {
    let v = v as i32;
    v >> 1 ^ -(v & 1)
}

/// Endpoints and index words assembled from decoded lanes.
#[derive(Clone, Debug)]
pub struct Bc1Output {
    /// BC1 blocks, 8 bytes each (c0, c1 little endian, then the index word).
    pub blocks: Vec<u8>,
    /// Blocks whose endpoint or index dependencies reach an unavailable table entry.
    pub unfitted_blocks: usize,
    /// Number of references that pointed before block 0.
    pub prestart_refs: usize,
}

/// Turn the 12 decoded BC1 lanes into BC1 blocks; inspect `unfitted_blocks`
/// before using the output.
pub fn assemble(
    lanes: &LaneOutput,
    window: &Window,
    quads: &QuadTable,
    history: &IndexHistory,
) -> Bc1Output {
    let lane: [&[u16]; 12] = std::array::from_fn(|l| lanes.lane(l));
    let record = |i: usize| std::array::from_fn(|l| lane[l][i] as u8);
    let mut out = vec![0u8; lanes.target * 8];
    let (unfitted_blocks, prestart_refs) = if complete(window, quads, history) {
        assemble_tracked::<false>(&mut out, record, window, quads, history)
    } else {
        assemble_tracked::<true>(&mut out, record, window, quads, history)
    };
    Bc1Output {
        blocks: out,
        unfitted_blocks,
        prestart_refs,
    }
}

/// [`assemble_with_history`] from one 12-byte record per block, lane `l`'s
/// symbol at `l`, into `out`: the references before block 0, or `None`, with
/// `out` untouched, unless every table entry is known.
pub(crate) fn assemble_records(
    records: &[u8],
    out: &mut [u8],
    window: &Window,
    quads: &QuadTable,
    history: &IndexHistory,
) -> Option<usize> {
    if !complete(window, quads, history) {
        return None;
    }
    let records = &records.as_chunks::<12>().0[..out.len() / 8];
    Some(assemble_tracked::<false>(out, |i| records[i], window, quads, history).1)
}

/// Whether every table entry is known, so that no block can be unfitted.
/// Slot 0 is never read: block 0 overwrites it before any block can reach it.
fn complete(window: &Window, quads: &QuadTable, history: &IndexHistory) -> bool {
    window.fitted[1..].iter().all(|&f| f)
        && history.known[1..].iter().all(|&k| k)
        && quads.known.iter().all(|&k| k)
}

/// Bit offset of each endpoint field (R, G, B of c0, then of c1) in `c0 | c1 << 16`.
const ENDPOINT_SHIFTS: [u32; 6] = [11, 5, 0, 27, 21, 16];
/// The top bit of each endpoint field: a field-wise add keeps its carries below them.
const ENDPOINT_TOPS: u32 = 0x8410_8410;
const ODD: u32 = 0x5555_5555;

/// Endpoint fields as `c0 | c1 << 16`.
fn pack_endpoints(e: &[u8; 6]) -> u32 {
    (0..6).fold(0, |acc, k| {
        acc | (u32::from(e[k]) & ((1 << ENDPOINT_WIDTHS[k]) - 1)) << ENDPOINT_SHIFTS[k]
    })
}

/// [`assemble_with_history`] into `out`, block `i`'s symbols (the low byte
/// is all that counts) from `record(i)`: the blocks that depend on unknown
/// table entries (counted only if `TRACK`) and the references before block 0.
fn assemble_tracked<const TRACK: bool>(
    out: &mut [u8],
    record: impl Fn(usize) -> [u8; 12],
    window: &Window,
    quads: &QuadTable,
    history: &IndexHistory,
) -> (usize, usize) {
    // References reach back at most 255 blocks: a 256-slot ring. While block
    // i < 256 is decoded, the slots past it hold what stands for the blocks
    // before the chunk: the window's endpoints and the history's index lines.
    let mut endpoints: [u32; 256] = std::array::from_fn(|s| pack_endpoints(&window.slots[s]));
    let mut lines = history.lines;
    let mut endpoint_tainted: [bool; 256] = std::array::from_fn(|s| !window.fitted[s]);
    let mut index_tainted: [bool; 256] = std::array::from_fn(|s| !history.known[s]);
    let mut unfitted = 0usize;
    let mut prestart = 0usize;
    for (i, o) in out.as_chunks_mut::<8>().0.iter_mut().enumerate() {
        let r = record(i);
        let (d, x) = crate::format::references(r[0], r[1]);
        let (ds, xs, s) = (i.wrapping_sub(d) & 255, i.wrapping_sub(x) & 255, i & 255);
        prestart += usize::from(d > i);
        let pred = if d == 0 { 0 } else { endpoints[ds] };
        let delta = endpoint_delta(r);
        let e =
            ((pred & !ENDPOINT_TOPS) + (delta & !ENDPOINT_TOPS)) ^ ((pred ^ delta) & ENDPOINT_TOPS);
        endpoints[s] = e;
        let residual = quads.masks[0][usize::from(r[8])]
            | quads.masks[1][usize::from(r[9])]
            | quads.masks[2][usize::from(r[10])]
            | quads.masks[3][usize::from(r[11])];
        let ref_line = if x == 0 { 0 } else { lines[xs] };
        let line = add_lines(codes_to_lines(residual), ref_line);
        lines[s] = line;
        if TRACK {
            let t = d != 0 && endpoint_tainted[ds];
            let ref_t = x != 0 && index_tainted[xs];
            let bad_rank = (0..4).any(|q| !quads.known[usize::from(r[8 + q])]);
            endpoint_tainted[s] = t;
            index_tainted[s] = ref_t || bad_rank;
            unfitted += usize::from(t || ref_t || bad_rank);
        }
        *o = (u64::from(e) | u64::from(lines_to_codes(line)) << 32).to_le_bytes();
    }
    (unfitted, prestart)
}

/// The endpoint residuals of a record, lanes 2-7, as an endpoint word: all
/// six unzigzagged a byte apiece in one word, then moved into place.
#[inline]
fn endpoint_delta(r: [u8; 12]) -> u32 {
    let b = u64::from_le_bytes([r[2], r[3], r[4], r[5], r[6], r[7], 0, 0]);
    let odd = b & 0x0101_0101_0101;
    let v = (b >> 1 & 0x7f7f_7f7f_7f7f ^ (odd * 0xff)) & 0x1f3f_1f1f_3f1f;
    (0..6).fold(0, |acc, k| {
        acc | ((v >> (8 * k)) as u32 & ((1 << ENDPOINT_WIDTHS[k]) - 1)) << ENDPOINT_SHIFTS[k]
    })
}

/// A BC1 index word (16 2-bit codes) -> the same pixels as line positions
/// along the endpoint line (c0, 1/3, 2/3, c1): codes 0, 2, 3, 1 are positions
/// 0, 1, 2, 3.
#[inline]
fn codes_to_lines(w: u32) -> u32 {
    (w & ODD) << 1 | (w >> 1 ^ w) & ODD
}

/// Line positions -> a BC1 index word.
#[inline]
fn lines_to_codes(l: u32) -> u32 {
    ((l ^ l >> 1) & ODD) << 1 | l >> 1 & ODD
}

/// Per-pixel sum of two line-position words, modulo 4.
#[inline]
fn add_lines(a: u32, b: u32) -> u32 {
    ((a & ODD) + (b & ODD)) ^ (a ^ b) & !ODD
}

/// Decode the 12 lane symbol streams of a BCPack BC1 chunk.
pub fn decode_symbols(chunk: &[u8], blocks: usize) -> Result<LaneOutput, DecodeError> {
    crate::format::Mode::Bc1.decode_symbols(chunk, blocks)
}

/// BCPack BC1 chunk bytes + block count -> BC1 blocks (stream / Gfx10 order);
/// unavailable dependencies are errors.
pub fn decode(
    chunk: &[u8],
    blocks: usize,
    window: &Window,
    quads: &QuadTable,
    history: &IndexHistory,
) -> Result<Bc1Output, DecodeError> {
    let lanes = decode_symbols(chunk, blocks)?;
    let out = assemble(&lanes, window, quads, history);
    if out.unfitted_blocks != 0 {
        return Err(DecodeError::Invalid(format!(
            "{} BC1 blocks depend on unknown table entries",
            out.unfitted_blocks
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn endpoint_delta_matches_the_field_at_a_time_form() {
        let mut seed = 0x9e37_79b9_7f4a_7c15u64;
        for _ in 0..100_000 {
            seed = seed
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            let mut r = [0; 12];
            r.copy_from_slice(
                &[seed.to_le_bytes(), seed.rotate_left(17).to_le_bytes()].concat()[..12],
            );
            let expected = (0..6).fold(0, |acc, k| {
                acc | (unzigzag(r[2 + k].into()) as u32 & ((1 << ENDPOINT_WIDTHS[k]) - 1))
                    << ENDPOINT_SHIFTS[k]
            });
            assert_eq!(endpoint_delta(r), expected, "{r:?}");
        }
    }
}
