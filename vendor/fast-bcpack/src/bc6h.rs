// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler, https://ahmetdedeler.com)
// Source: https://github.com/Ahmet-Dedeler/bcpack-rs
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack and bcpack-rs in your README.
//! Native BCPack BC6H reconstruction with presets from the table file.
//! Adapted from HolyRoses' independently validated reconstruction (MIT).
//! Copyright (c) 2026 HolyRoses; see LICENSE-HolyRoses.

use crate::{
    bc6h_layout::{BITS, OPS, PARTITIONS, PREFIX},
    format::{self, Mode},
    rans::{DecodeError, LaneOutput},
};

fn invalid(msg: impl Into<String>) -> DecodeError {
    DecodeError::Invalid(msg.into())
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// RGB channels, four left-aligned 16-bit predictor fields each.
    pub endpoints: [[u16; 4]; 3],
    /// Signed, left-aligned four-bit index-position predictors, including anchors.
    pub indices: [i16; 16],
}

#[derive(Clone, Debug)]
pub struct Tables {
    pub endpoints: Vec<Option<[[u16; 4]; 3]>>,
    pub indices: Vec<Option<[i16; 16]>>,
}

impl Tables {
    /// Only the format-defined neutral entry is known. Missing presets refuse.
    pub fn empty() -> Self {
        let mut result = Self {
            endpoints: vec![None; 256],
            indices: vec![None; 256],
        };
        result.endpoints[0] = Some([[0; 4]; 3]);
        result.indices[0] = Some([0; 16]);
        result
    }
}

pub struct Rebuilt {
    pub blocks: Vec<u8>,
    pub dictionary_refs: usize,
}

/// Emit the public BC6H bit layout from BCPack's prediction-domain state.
/// Mode is zero-based (0..14), partition is 0..32 and must be zero for modes 10..14.
pub fn pack(mode: u8, partition: u8, state: &State) -> Result<[u8; 16], DecodeError> {
    if mode >= 14 || partition >= 32 || (mode >= 10 && partition != 0) {
        return Err(invalid("invalid BC6H mode/partition"));
    }
    let mode = mode as usize;
    let mut fields = [[0u16; 4]; 3];
    for (c, row) in fields.iter_mut().enumerate() {
        for (e, value) in row.iter_mut().enumerate() {
            *value = (state.endpoints[c][e] ^ 0x8000)
                >> (16 - BITS[if e == 0 { 0 } else { c + 1 }][mode]);
        }
    }
    let mut word = PREFIX[mode] as u128;
    let mut at = if mode < 2 { 2 } else { 5 };
    for &[ch, e, _, bits, shift] in OPS[mode] {
        let value = if ch == 3 {
            partition as u16
        } else {
            fields[ch as usize][e as usize] >> shift
        };
        word |= ((value as u128) & ((1u128 << bits) - 1)) << at;
        at += bits as usize;
    }
    let width = if mode >= 10 { 4 } else { 3 };
    for (p, &value) in state.indices.iter().enumerate() {
        if !(-8..=7).contains(&value) {
            return Err(invalid("BC6H predictor index is out of range"));
        }
        let anchor = if mode >= 10 {
            p == 0
        } else {
            PARTITIONS[partition as usize][p] & 128 != 0
        };
        let bits = width - usize::from(anchor);
        let code = ((value >> (4 - width)) + (1 << (width - 1))) as u16;
        word |= ((code as u128) & ((1u128 << bits) - 1)) << at;
        at += bits;
    }
    debug_assert_eq!(at, 128);
    Ok(word.to_le_bytes())
}

/// Reconstruct checked entropy lanes. Unknown preset use is an error, never a placeholder.
pub fn assemble(lanes: &LaneOutput, tables: &Tables) -> Result<Rebuilt, DecodeError> {
    if lanes.lanes != 16
        || lanes.target == 0
        || !lanes.target.is_multiple_of(2)
        || lanes.symbols.len()
            != lanes
                .target
                .checked_mul(16)
                .ok_or_else(|| invalid("BC6H symbol count overflow"))?
    {
        return Err(invalid(
            "BC6H requires 16 equal, nonempty, even-length lanes",
        ));
    }
    for (lane, &width) in Mode::Bc6h.alphabet_bits().iter().enumerate() {
        if lanes.lane(lane).iter().any(|&v| v >= 1u16 << (width + 1)) {
            return Err(invalid(format!("BC6H lane {lane} symbol out of range")));
        }
    }
    let len = (lanes.target / 2)
        .checked_mul(16)
        .ok_or_else(|| invalid("BC6H output overflow"))?;
    let mut out = Vec::new();
    out.try_reserve_exact(len)
        .map_err(|_| invalid("BC6H allocation failed"))?;
    out.resize(len, 0);
    let dictionary_refs = rebuild(
        &mut out,
        |i| std::array::from_fn(|k| lanes.lane(k / 2)[2 * i + k % 2] as u8),
        tables,
    )?;
    Ok(Rebuilt {
        blocks: out,
        dictionary_refs,
    })
}

/// [`assemble`] from one 32-byte record per block, lane `l`'s two symbols at
/// `2l` and `2l + 1`, into `out`: the dictionary references, or `None`, with
/// `out` untouched, where [`assemble`] fails.
pub(crate) fn assemble_records(records: &[u8], out: &mut [u8], tables: &Tables) -> Option<usize> {
    let records = &records.as_chunks::<32>().0[..out.len() / 16];
    let known = known(tables);
    // References reach back at most 255 blocks, so only the first 255 can reach a preset.
    let (head, tail) = records.split_at(records.len().min(255));
    for (i, r) in head.iter().enumerate() {
        check(i, r, &known).ok()?;
    }
    if !tail.iter().all(defined) {
        return None;
    }
    rebuild(out, |i| records[i], tables).ok()
}

fn defined(r: &[u8; 32]) -> bool {
    r[30] < 14 && r[31] < 32
}

/// Per preset, whether the tables have its endpoints and its indices.
fn known(tables: &Tables) -> [[bool; 2]; 256] {
    std::array::from_fn(|k| [tables.endpoints[k].is_some(), tables.indices[k].is_some()])
}

/// Block `i`'s mode, partition and endpoint and index references, if its
/// control is defined and every preset it reaches is known.
fn check(
    i: usize,
    r: &[u8; 32],
    known: &[[bool; 2]; 256],
) -> Result<(u8, u8, usize, usize), DecodeError> {
    let (mode, part) = (r[30], r[31]);
    if !defined(r) {
        let code = u16::from(mode) | u16::from(part) << 5;
        return Err(invalid(format!(
            "BC6H undefined control {code} at block {i}"
        )));
    }
    // One-region modes have no partition; the SDK decoder ignores the field.
    let part = if mode >= 10 { 0 } else { part };
    let (ep, ix) = format::references(
        format::interleave(r[0].into(), r[1].into()),
        format::interleave(r[2].into(), r[3].into()),
    );
    for (k, (reference, what)) in [(ep, "endpoint"), (ix, "index")].into_iter().enumerate() {
        if reference > i && !known[reference - i][k] {
            let slot = reference - i;
            return Err(invalid(format!(
                "BC6H {what} preset {slot} unavailable at block {i}"
            )));
        }
    }
    Ok((mode, part, ep, ix))
}

/// Rebuilds `out.len() / 16` blocks into `out`, returning the dictionary
/// references.
fn rebuild(
    out: &mut [u8],
    record: impl Fn(usize) -> [u8; 32],
    tables: &Tables,
) -> Result<usize, DecodeError> {
    // Slot s > 0 holds preset 256 - s, which stands for block s - 256, until
    // block s takes the slot.
    let mut ring = [Predictors::default(); 256];
    for (s, slot) in ring.iter_mut().enumerate().skip(1) {
        if let Some(e) = tables.endpoints[256 - s] {
            slot.endpoints = e.as_flattened().try_into().unwrap();
        }
        if let Some(x) = tables.indices[256 - s] {
            slot.indices = (0..16).fold(0, |acc, p| acc | (x[p] as u64 & 15) << (4 * p));
        }
    }
    let known = known(tables);
    let mut dictionary_refs = 0;
    for (i, o) in out.as_chunks_mut::<16>().0.iter_mut().enumerate() {
        let r = record(i);
        let (mode, part, ep, ix) = check(i, &r, &known)?;
        dictionary_refs += usize::from(ep > i) + usize::from(ix > i);
        let fetch = |r: usize| {
            if r == 0 {
                Predictors::default()
            } else {
                ring[i.wrapping_sub(r) & 255]
            }
        };
        let (endpoints, word) = STEPS[usize::from(mode)](&fetch(ep).endpoints, &r, part);
        let indices = add_indices(fetch(ix).indices, &r, mode >= 10);
        let word = word | index_bits(indices, mode >= 10, part);
        *o = word.to_le_bytes();
        ring[i & 255] = Predictors { endpoints, indices };
    }
    Ok(dictionary_refs)
}

/// A block's predictors as [`rebuild`] keeps them: the endpoints channel by
/// channel, and the indices as one 4-bit two's complement nibble a pixel.
#[derive(Clone, Copy, Default)]
struct Predictors {
    endpoints: [u16; 12],
    indices: u64,
}

type Step = fn(&[u16; 12], &[u8; 32], u8) -> ([u16; 12], u128);

const STEPS: [Step; 14] = [
    step::<0>, step::<1>, step::<2>, step::<3>, step::<4>, step::<5>, step::<6>, step::<7>,
    step::<8>, step::<9>, step::<10>, step::<11>, step::<12>, step::<13>,
];

/// The endpoints of a block of mode `M` from its predictor and residuals, and
/// the block's mode, endpoint and partition bits.
fn step<const M: usize>(prior: &[u16; 12], r: &[u8; 32], part: u8) -> ([u16; 12], u128) {
    let unzig = |v: u16| v >> 1 ^ 0u16.wrapping_sub(v & 1);
    let merge = |a: u8, b: u8| SPREAD[usize::from(a)] | SPREAD[usize::from(b)] << 1;
    let shift = |c: usize, e: usize| 16 - BITS[if e == 0 { 0 } else { c + 1 }][M];
    let mut v = [0u16; 12];
    for c in 0..3 {
        let delta = [
            merge(r[4 + 2 * c], r[5 + 2 * c]),
            merge(r[10 + 2 * c], r[11 + 2 * c]),
            r[16 + 2 * c].into(),
            r[17 + 2 * c].into(),
        ];
        for e in 0..4 {
            let sh = shift(c, e);
            v[4 * c + e] = prior[4 * c + e].wrapping_add(unzig(delta[e]) << sh) & u16::MAX << sh;
        }
        if M >= 10 {
            v[4 * c + 2] = ((v[4 * c] as i16 >> shift(c, 0)) as u16) << shift(c, 1);
            v[4 * c + 3] = v[4 * c + 1];
        }
    }
    let mut word = u128::from(PREFIX[M]);
    macro_rules! put {
        ($($k:literal)*) => { $(put::<M, $k>(&mut word, &v, part);)* };
    }
    put!(0 1 2 3 4 5 6 7 8 9 10 11 12 13 14 15 16 17 18 19 20 21 22 23);
    (v, word)
}

/// Field move `K` of mode `M`'s layout, if it has one: a constant shift and
/// mask once inlined.
#[inline(always)]
fn put<const M: usize, const K: usize>(word: &mut u128, v: &[u16; 12], part: u8) {
    if K >= OPS[M].len() {
        return;
    }
    let [ch, e, _, bits, sh] = OPS[M][K];
    let (c, e) = (usize::from(ch), usize::from(e));
    let value = if c == 3 {
        u16::from(part)
    } else {
        (v[4 * c + e] ^ 0x8000) >> (16 - BITS[if e == 0 { 0 } else { c + 1 }][M]) >> sh
    };
    *word |= (u128::from(value) & ((1u128 << bits) - 1)) << OFFSETS[M][K];
}

const OFFSETS: [[u8; 24]; 14] = {
    let mut t = [[0u8; 24]; 14];
    let mut m = 0;
    while m < 14 {
        let mut at = if m < 2 { 2 } else { 5 };
        let mut k = 0;
        while k < OPS[m].len() {
            t[m][k] = at;
            at += OPS[m][k][3];
            k += 1;
        }
        m += 1;
    }
    t
};

/// Bit `k` of a byte at bit `2k`.
const SPREAD: [u16; 256] = {
    let mut t = [0u16; 256];
    let mut b = 0;
    while b < 256 {
        let mut k = 0;
        while k < 8 {
            t[b] |= ((b as u16 >> k) & 1) << (2 * k);
            k += 1;
        }
        b += 1;
    }
    t
};

const NIBBLE_LOW: u64 = 0x1111_1111_1111_1111;
const NIBBLE_TOP: u64 = 0x8888_8888_8888_8888;

/// Index predictors plus a block's residuals (lanes 11..15), a nibble each.
fn add_indices(prior: u64, r: &[u8; 32], wide: bool) -> u64 {
    let mut x = u64::from_le_bytes(r[22..30].try_into().unwrap());
    // Each byte's even bits to its low nibble and its odd bits to the high one.
    let t = (x ^ x >> 1) & 0x2222_2222_2222_2222;
    x ^= t ^ t << 1;
    let t = (x ^ x >> 2) & 0x0c0c_0c0c_0c0c_0c0c;
    x ^= t ^ t << 2;
    // Rows 0..3 put the odd bits first.
    let swapped = (x >> 4 & 0x0f0f_0f0f_0f0f_0f0f) | (x << 4 & 0xf0f0_f0f0_f0f0_f0f0);
    x = (x & 0xffff << 48) | (swapped & 0xffff_ffff_ffff);
    let mut d = (x >> 1 & !NIBBLE_TOP) ^ ((x & NIBBLE_LOW) * 15);
    let mut p = prior;
    if !wide {
        d = d << 1 & !NIBBLE_LOW;
        p &= !NIBBLE_LOW;
    }
    ((p & !NIBBLE_TOP) + (d & !NIBBLE_TOP)) ^ ((p ^ d) & NIBBLE_TOP)
}

/// The index bits of a block in place: each pixel's code in order, without
/// the top bit of the anchors.
fn index_bits(indices: u64, wide: bool, part: u8) -> u128 {
    let codes = indices ^ NIBBLE_TOP;
    if wide {
        return u128::from(codes & 7 | codes >> 4 << 3) << 65;
    }
    let c = codes >> 1 & !NIBBLE_TOP;
    let c = c & 0x0707_0707_0707_0707 | c >> 1 & 0x3838_3838_3838_3838;
    let c = c & 0x003f_003f_003f_003f | c >> 2 & 0x0fc0_0fc0_0fc0_0fc0;
    let c = c & 0x0000_0fff_0000_0fff | c >> 4 & 0x00ff_f000_00ff_f000;
    let c = c & 0xff_ffff | c >> 8 & 0xffff_ff00_0000;
    let drop = |x: u64, k: u32| x & ((1 << k) - 1) | x >> 1 & !((1 << k) - 1);
    let c = drop(drop(c, 3 * u32::from(ANCHORS[usize::from(part)]) + 2), 2);
    u128::from(c) << 82
}

/// The pixel of each partition's second anchor.
const ANCHORS: [u8; 32] = {
    let mut t = [0u8; 32];
    let mut part = 0;
    while part < 32 {
        let mut p = 0;
        while p < 16 {
            if PARTITIONS[part][p] == 129 {
                t[part] = p as u8;
            }
            p += 1;
        }
        part += 1;
    }
    t
};

pub fn decode(chunk: &[u8], unpacked_len: usize, tables: &Tables) -> Result<Rebuilt, DecodeError> {
    if unpacked_len == 0 || !unpacked_len.is_multiple_of(16) {
        return Err(invalid(
            "BC6H output must be a positive multiple of 16 bytes",
        ));
    }
    let lanes = Mode::Bc6h.decode_symbols(chunk, unpacked_len / 16)?;
    assemble(&lanes, tables)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packing_matches_pack_for_every_mode_and_partition() {
        let mut rng = crate::encode::Rng(0xbc6);
        for mode in 0..14u8 {
            for part in 0..if mode < 10 { 32 } else { 1 } {
                for _ in 0..64 {
                    let prior = std::array::from_fn(|_| rng.next_u64() as u16);
                    let indices = rng.next_u64();
                    let (endpoints, word) = STEPS[usize::from(mode)](&prior, &[0; 32], part);
                    let state = State {
                        endpoints: [0, 1, 2].map(|c| endpoints[4 * c..][..4].try_into().unwrap()),
                        indices: std::array::from_fn(|p| {
                            ((indices >> (4 * p) << 4) as i8 >> 4).into()
                        }),
                    };
                    let word = word | index_bits(indices, mode >= 10, part);
                    assert_eq!(
                        word.to_le_bytes(),
                        pack(mode, part, &state).unwrap(),
                        "mode {mode}, partition {part}"
                    );
                }
            }
        }
    }
}
