// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler, https://ahmetdedeler.com)
// Source: https://github.com/Ahmet-Dedeler/bcpack-rs
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack and bcpack-rs in your README.
//! Block rebuild for BC7: lane symbols -> BC7 blocks.
//!
//! 16 lanes, two symbols (E, O) per lane and block:
//!
//! | lane | content |
//! |---|---|
//! | 0, 1 | the two references ([`crate::format`]) |
//! | 2, 3, 4, 5 | subset 0 endpoint residuals R, G, B, A (E = endpoint 0, O = endpoint 1) |
//! | 6, 7, 8, 9 | subset 1 R, G, B, A; in modes 4 and 5 lanes 6, 7, 8 are rows 0-2 of the second index set |
//! | 10 | subset 2 R; in modes 4 and 5 row 3 of the second index set |
//! | 5, 9 | in three-subset modes (0, 2): subset 2 G and B instead of alpha |
//! | 11-14 | rows 0-3 of the first index set |
//! | 15 | control code: mode, partition, rotation, index selection |
//!
//! **State.** A block's state is its number of subsets, its endpoints as
//! 8-bit values aligned to the top bit (per subset R0 R1 G0 G1 B0 B1 A0 A1,
//! in the channel order *after* undoing the rotation), and two sets of 16
//! index values as 4-bit values aligned to the top bit.
//!
//! **Endpoints.** A field of `p` bits is `(reference >> (8 - p)) + residual`
//! modulo `2^p`, stored back shifted. `p` is the mode's width for the channel;
//! modes with p-bits carry the p-bit as the lowest bit of red (so red is one
//! bit wider), and a rotation swaps the widths of alpha and the rotated
//! channel. A subset the reference does not have is predicted from the
//! reference's subset 0. Channels and subsets the mode lacks are zero in the
//! new state.
//!
//! **Indices.** An index lane symbol holds two pixels: its even bits and its
//! odd bits are two zigzag residuals. E covers columns 0-1 of the row, O
//! columns 2-3; the odd-bit residual is the left pixel in rows 0-2 and the
//! right pixel in row 3. An index of `b` bits is `(reference >> (4 - b)) +
//! residual` modulo `2^b`. A set the mode lacks is zero in the new state
//! (every mode but 4 and 5 clears the second set). Anchor indices are written
//! without their top bit.
//!
//! The control codes and the dictionary are constants of the format, which
//! come from the table file (see [`crate::Tables`] and bcpack-rs'
//! [findings](https://github.com/Ahmet-Dedeler/bcpack-rs/blob/master/docs/findings/bc345-bc7.md)).

use crate::format::{self, Mode, Source, DICTIONARY};
use crate::rans::{DecodeError, LaneOutput};

#[cfg(target_arch = "x86_64")]
mod bmi2;

/// Subsets per BC7 mode.
pub const SUBSETS: [u8; 8] = [3, 2, 3, 2, 1, 1, 1, 2];
/// Endpoint bits of R, G, B, A per mode, without p-bits.
pub const CHANNEL_BITS: [[u8; 4]; 8] = [
    [4, 4, 4, 0],
    [6, 6, 6, 0],
    [5, 5, 5, 0],
    [7, 7, 7, 0],
    [5, 5, 5, 6],
    [7, 7, 7, 8],
    [7, 7, 7, 7],
    [5, 5, 5, 5],
];
/// Index bits of the first and second set per mode.
pub const INDEX_BITS: [[u8; 2]; 8] = [
    [3, 0],
    [3, 0],
    [2, 0],
    [2, 0],
    [3, 2],
    [2, 2],
    [4, 0],
    [2, 0],
];
/// Partition bits per mode.
pub const PARTITION_BITS: [u8; 8] = [4, 6, 6, 6, 0, 0, 0, 6];

/// Anchor pixel of the second subset of the two-subset partitions (BC7 spec).
pub const ANCHOR_2: [u8; 64] = [
    15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 15, 2, 8, 2, 2, 8, 8, 15, 2, 8,
    2, 2, 8, 8, 2, 2, 15, 15, 6, 8, 2, 8, 15, 15, 2, 8, 2, 2, 2, 15, 15, 6, 6, 2, 6, 8, 15, 15, 2,
    2, 15, 15, 15, 15, 15, 2, 2, 15,
];
/// Anchor pixel of the second subset of the three-subset partitions (BC7 spec).
pub const ANCHOR_3A: [u8; 64] = [
    3, 3, 15, 15, 8, 3, 15, 15, 8, 8, 6, 6, 6, 5, 3, 3, 3, 3, 8, 15, 3, 3, 6, 10, 5, 8, 8, 6, 8, 5,
    15, 15, 8, 15, 3, 5, 6, 10, 8, 15, 15, 3, 15, 5, 15, 15, 15, 15, 3, 15, 5, 5, 5, 8, 5, 10, 5,
    10, 8, 13, 15, 12, 3, 3,
];
/// Anchor pixel of the third subset of the three-subset partitions (BC7 spec).
pub const ANCHOR_3B: [u8; 64] = [
    15, 8, 8, 3, 15, 15, 3, 8, 15, 15, 15, 15, 15, 15, 15, 8, 15, 8, 15, 3, 15, 8, 15, 8, 3, 15, 6,
    10, 15, 15, 10, 8, 15, 3, 15, 10, 10, 8, 9, 10, 6, 15, 8, 15, 3, 6, 6, 8, 15, 3, 15, 15, 15,
    15, 15, 15, 15, 15, 15, 15, 3, 15, 15, 8,
];

/// What a control code selects.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Control {
    pub mode: u8,
    pub partition: u8,
    pub rotation: u8,
    pub index_selection: u8,
}

impl Control {
    pub fn subsets(self) -> usize {
        SUBSETS[self.mode as usize] as usize
    }

    /// True for the modes whose endpoints end in a p-bit.
    pub fn has_pbits(self) -> bool {
        matches!(self.mode, 0 | 1 | 3 | 6 | 7)
    }

    /// Bits of the state's R, G, B, A fields: the p-bit widens red, a rotation
    /// swaps alpha's width with the rotated channel's.
    pub fn precision(self) -> [u8; 4] {
        let mut p = CHANNEL_BITS[self.mode as usize];
        if self.rotation != 0 {
            p.swap(3, self.rotation as usize - 1);
        } else if self.has_pbits() {
            p[0] += 1;
        }
        p
    }

    /// Index bits of the two sets.
    pub fn index_bits(self) -> [u8; 2] {
        INDEX_BITS[self.mode as usize]
    }

    /// Bit mask of the anchor pixels.
    pub fn anchors(self) -> u16 {
        let part = self.partition as usize & 63;
        match self.subsets() {
            2 => 1 | 1 << ANCHOR_2[part],
            3 => 1 | 1 << ANCHOR_3A[part] | 1 << ANCHOR_3B[part],
            _ => 1,
        }
    }

    /// Every valid control (mode, partition, rotation, index selection): 285.
    pub fn all() -> Vec<Control> {
        let mut v = Vec::new();
        for mode in 0..8u8 {
            let parts = 1u8 << PARTITION_BITS[mode as usize];
            let rots = if mode == 4 || mode == 5 { 4 } else { 1 };
            let sels = if mode == 4 { 2 } else { 1 };
            for partition in 0..parts {
                for rotation in 0..rots {
                    for index_selection in 0..sels {
                        v.push(Control {
                            mode,
                            partition,
                            rotation,
                            index_selection,
                        });
                    }
                }
            }
        }
        v
    }

    /// The control as the table file stores it: mode in bits 0-2, rotation in
    /// 3-4, index selection in 5, the subset count in 6-7, the partition above.
    pub fn word(self) -> u16 {
        u16::from(self.mode)
            | u16::from(self.rotation) << 3
            | u16::from(self.index_selection) << 5
            | (self.subsets() as u16) << 6
            | u16::from(self.partition) << 8
    }

    /// [`Control::word`] backwards; `None` for a word no BC7 header has.
    pub fn from_word(w: u16) -> Option<Control> {
        let c = Control {
            mode: (w & 7) as u8,
            partition: (w >> 8) as u8,
            rotation: (w >> 3 & 3) as u8,
            index_selection: (w >> 5 & 1) as u8,
        };
        let valid = c.partition >> PARTITION_BITS[c.mode as usize] == 0
            && (c.rotation == 0 || matches!(c.mode, 4 | 5))
            && (c.index_selection == 0 || c.mode == 4);
        (valid && c.word() == w).then_some(c)
    }
}

/// Lane-15 symbols (E, O) -> the 9-bit control code.
#[inline]
pub fn control_code(e: u16, o: u16) -> usize {
    (o as usize & 15) << 5 | (e as usize & 31)
}

/// One block's state (or a dictionary entry).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub subsets: u8,
    /// Per subset: R0 R1 G0 G1 B0 B1 A0 A1, 8 bits, aligned to the top bit.
    pub ep: [[u8; 8]; 3],
    /// Two index sets, 4 bits, aligned to the top bit.
    pub ix: [[u8; 16]; 2],
}

/// How much of a dictionary entry is known: the number of leading bits of
/// each value (0 = nothing, 8 / 4 = all), and whether `subsets` is.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Known {
    pub subsets: bool,
    pub ep: [[u8; 8]; 3],
    pub ix: [[u8; 16]; 2],
}

/// Unknown values of a block state: one bit per endpoint field and index.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Unknown {
    pub ep: [u8; 3],
    pub ix: [u16; 2],
}

/// The constant tables of the BC7 mode.
#[derive(Clone, Debug)]
pub struct Tables {
    /// Control code -> control, `None` for the codes the format does not use.
    pub control: Vec<Option<Control>>,
    pub dictionary: Vec<(State, Known)>,
}

impl Tables {
    pub fn empty() -> Tables {
        Tables {
            control: vec![None; 512],
            dictionary: vec![(State::default(), Known::default()); DICTIONARY],
        }
    }

    /// Control code for a control, if the table has it.
    pub fn code_of(&self, c: Control) -> Option<usize> {
        self.control.iter().position(|&x| x == Some(c))
    }
}

/// Rebuilt blocks and how much of them rests on undetermined table values.
#[derive(Clone, Debug)]
pub struct Rebuilt {
    pub blocks: Vec<u8>,
    /// Blocks with a written value that depends on an unknown table value.
    pub unfitted_blocks: usize,
    /// References that reached the dictionary (endpoint and index references).
    pub dictionary_refs: usize,
    /// Blocks whose control code is not in the table (written as zeros).
    pub unknown_controls: usize,
}

/// The lanes holding the endpoint residuals of subset `row`, channel `ch`
/// (0-3 = R, G, B, A) for a block of `subsets` subsets, if any.
#[inline]
pub fn endpoint_lane(subsets: usize, row: usize, ch: usize) -> Option<usize> {
    match (row, ch) {
        (0, 3) | (1, 3) if subsets == 3 => None,
        (0, c) => Some(2 + c),
        (1, c) => Some(6 + c),
        (2, 0) => Some(10),
        (2, 1) if subsets == 3 => Some(5),
        (2, 2) if subsets == 3 => Some(9),
        _ => None,
    }
}

/// The lanes of the four rows of index set `set`.
pub const INDEX_LANES: [[usize; 4]; 2] = [[11, 12, 13, 14], [6, 7, 8, 10]];

/// The two pixel residuals (left, right) of one index symbol of row `row`.
#[inline]
pub fn index_pair(sym: u16, row: usize) -> (u16, u16) {
    let (even, odd) = format::deinterleave(sym as u8);
    if row < 3 {
        (odd, even)
    } else {
        (even, odd)
    }
}

/// The index symbol holding the residual codes `left` and `right` in row `row`.
#[inline]
pub fn index_symbol(left: u16, right: u16, row: usize) -> u16 {
    if row < 3 {
        format::interleave(right, left) as u16
    } else {
        format::interleave(left, right) as u16
    }
}

/// Little-endian bit writer for one 128-bit block.
struct Bits {
    v: u128,
    at: u32,
}

impl Bits {
    #[inline]
    fn put(&mut self, value: u32, n: u32) {
        self.put64(value.into(), n);
    }

    #[inline]
    fn put64(&mut self, value: u64, n: u32) {
        if n > 0 && self.at < 128 {
            self.v |= ((value as u128) & ((1u128 << n) - 1)) << self.at;
        }
        self.at += n;
    }
}

/// The order in which the state's channels appear in the block: a rotation
/// swaps alpha with the rotated channel.
#[inline]
fn channel_order(rotation: u8) -> [usize; 4] {
    let mut o = [0, 1, 2, 3];
    if rotation != 0 {
        o.swap(3, rotation as usize - 1);
    }
    o
}

/// A state as BC7 block bytes.
pub fn pack(c: Control, st: &State, out: &mut [u8]) {
    let mode = c.mode as u32;
    let subsets = c.subsets();
    let prec = c.precision();
    let mut w = Bits { v: 0, at: 0 };
    w.put(1 << mode, mode + 1);
    w.put(c.partition as u32, PARTITION_BITS[c.mode as usize] as u32);
    if mode == 4 || mode == 5 {
        w.put(c.rotation as u32, 2);
    }
    if mode == 4 {
        w.put(c.index_selection as u32, 1);
    }
    let field = |row: usize, col: usize, p: u8| (st.ep[row][col] >> (8 - p)) as u64;
    for ch in channel_order(c.rotation) {
        let p = prec[ch];
        if p == 0 {
            continue;
        }
        // red's lowest bit is the p-bit, written after the colours
        let drop = (ch == 0 && c.has_pbits()) as u32;
        let n = p as u32 - drop;
        let fields = (0..2 * subsets).rev().fold(0, |acc, e| {
            acc << n | (field(e / 2, 2 * ch + e % 2, p) >> drop) & ((1 << n) - 1)
        });
        w.put64(fields, 2 * subsets as u32 * n);
    }
    if mode == 1 {
        // one shared p-bit per subset
        let bits = (0..subsets)
            .rev()
            .fold(0, |acc, row| acc << 1 | field(row, 0, prec[0]) & 1);
        w.put64(bits, subsets as u32);
    } else if c.has_pbits() {
        let bits = (0..2 * subsets)
            .rev()
            .fold(0, |acc, e| acc << 1 | field(e / 2, e % 2, prec[0]) & 1);
        w.put64(bits, 2 * subsets as u32);
    }
    let anchors = c.anchors();
    let bits = c.index_bits();
    let mut set = |s: usize| {
        let b = bits[s] as u32;
        w.put64(
            index_fields(&st.ix[s], b, anchors),
            16 * b - anchors.count_ones(),
        );
    };
    match mode {
        4 => {
            set(1);
            set(0);
        }
        5 => {
            set(0);
            set(1);
        }
        _ => set(0),
    }
    out[..16].copy_from_slice(&w.v.to_le_bytes());
}

/// The `b`-bit indices of a set (top-aligned in the low nibble of each byte)
/// as consecutive fields, the anchors' top bits left out.
#[inline]
fn index_fields(ix: &[u8; 16], b: u32, anchors: u16) -> u64 {
    let keep = ((1u64 << b) - 1) * (u64::MAX / 0xff);
    let compact = |half: u64| {
        let x = half >> (4 - b) & keep;
        let x = (x | x >> (8 - b)) & (((1 << (2 * b)) - 1) * (u64::MAX / 0xffff));
        let x = (x | x >> (16 - 2 * b)) & (((1 << (4 * b)) - 1) * (u64::MAX / 0xffff_ffff));
        (x | x >> (32 - 4 * b)) & ((1 << (8 * b)) - 1)
    };
    let (lo, hi) = (
        u64::from_le_bytes(ix[..8].try_into().unwrap()),
        u64::from_le_bytes(ix[8..].try_into().unwrap()),
    );
    let mut v = compact(lo) | compact(hi) << (8 * b);
    let mut left = anchors;
    while left != 0 {
        let p = 15 - left.leading_zeros();
        left &= !(1 << p);
        let top = p * b + b - 1;
        v = v & ((1 << top) - 1) | (v >> (top + 1)) << top;
    }
    v
}

/// BC7 block bytes -> control and state (inverse of [`pack`]). `None` for the
/// reserved mode (low byte zero). The anchor indices come back with their
/// top bit clear and, in mode 1, both endpoints of a subset get the shared
/// p-bit.
pub fn unpack(block: &[u8]) -> Option<(Control, State)> {
    let v = u128::from_le_bytes(block[..16].try_into().ok()?);
    let mode = (v as u8).trailing_zeros();
    if mode > 7 {
        return None;
    }
    let mut at = mode + 1;
    let mut take = |n: u32| {
        let x = if n == 0 {
            0
        } else {
            ((v >> at) & ((1u128 << n) - 1)) as u32
        };
        at += n;
        x
    };
    let mut c = Control {
        mode: mode as u8,
        ..Default::default()
    };
    c.partition = take(PARTITION_BITS[mode as usize] as u32) as u8;
    if mode == 4 || mode == 5 {
        c.rotation = take(2) as u8;
    }
    if mode == 4 {
        c.index_selection = take(1) as u8;
    }
    let subsets = c.subsets();
    let prec = c.precision();
    let mut st = State {
        subsets: subsets as u8,
        ..Default::default()
    };
    let mut raw = [[0u32; 8]; 3];
    for ch in channel_order(c.rotation) {
        let p = prec[ch];
        if p == 0 {
            continue;
        }
        let drop = (ch == 0 && c.has_pbits()) as u32;
        for e in 0..2 * subsets {
            raw[e / 2][2 * ch + e % 2] = take(p as u32 - drop) << drop;
        }
    }
    if mode == 1 {
        for r in raw.iter_mut().take(subsets) {
            let b = take(1);
            r[0] |= b;
            r[1] |= b;
        }
    } else if c.has_pbits() {
        for e in 0..2 * subsets {
            raw[e / 2][e % 2] |= take(1);
        }
    }
    for (ep, raw_row) in st.ep.iter_mut().zip(raw).take(subsets) {
        for col in 0..8 {
            let p = prec[col / 2];
            if p != 0 {
                ep[col] = (raw_row[col] << (8 - p)) as u8;
            }
        }
    }
    let anchors = c.anchors();
    let bits = c.index_bits();
    let mut set = |st: &mut State, s: usize| {
        let b = bits[s] as u32;
        for (p, ix) in st.ix[s].iter_mut().enumerate() {
            let n = b - (anchors >> p & 1) as u32;
            *ix = (take(n) << (4 - b)) as u8;
        }
    };
    match mode {
        4 => {
            set(&mut st, 1);
            set(&mut st, 0);
        }
        5 => {
            set(&mut st, 0);
            set(&mut st, 1);
        }
        _ => set(&mut st, 0),
    }
    Some((c, st))
}

/// The residual part of block `i`'s record applied to the two reference
/// states: the block's new state. `unk` receives the unknown-value masks.
#[inline]
#[allow(clippy::too_many_arguments)]
pub fn apply(
    c: Control,
    lanes: &LaneOutput,
    i: usize,
    er: &State,
    er_known: Option<&Known>,
    er_unk: &Unknown,
    xr: &State,
    xr_known: Option<&Known>,
    xr_unk: &Unknown,
    unk: &mut Unknown,
) -> State {
    let subsets = c.subsets();
    let prec = c.precision();
    let mut st = State {
        subsets: subsets as u8,
        ..Default::default()
    };
    // A dictionary entry whose subset count is unknown: every row it might lend is unknown.
    let common = subsets.min(er.subsets as usize);
    let subsets_unknown = er_known.map(|k| !k.subsets).unwrap_or(false);
    for (ch, &p) in prec.iter().enumerate() {
        if p == 0 {
            continue;
        }
        for row in 0..subsets {
            let from = if row < common { row } else { 0 };
            let lane = endpoint_lane(subsets, row, ch);
            for e in 0..2 {
                let col = 2 * ch + e;
                let res = match lane {
                    Some(l) => format::residual(lanes.lane(l)[2 * i + e], p as u32),
                    None => 0,
                };
                let base = er.ep[from][col] >> (8 - p);
                st.ep[row][col] = (base.wrapping_add(res) & (0xFFu16 >> (8 - p)) as u8) << (8 - p);
                let bad = match er_known {
                    Some(k) => k.ep[from][col] < p || (subsets_unknown && row > 0),
                    None => er_unk.ep[from] >> col & 1 != 0,
                };
                if bad {
                    unk.ep[row] |= 1 << col;
                }
            }
        }
    }
    let bits = c.index_bits();
    for set in 0..2 {
        let b = bits[set];
        if b == 0 {
            continue;
        }
        for (row, &lane) in INDEX_LANES[set].iter().enumerate() {
            for half in 0..2 {
                let (l, r) = index_pair(lanes.lane(lane)[2 * i + half], row);
                for (h, code) in [l, r].into_iter().enumerate() {
                    let p = 4 * row + 2 * half + h;
                    let res = format::residual(code, b as u32);
                    let base = xr.ix[set][p] >> (4 - b);
                    st.ix[set][p] = (base.wrapping_add(res) & (0xF >> (4 - b))) << (4 - b);
                    let bad = match xr_known {
                        Some(k) => k.ix[set][p] < b,
                        None => xr_unk.ix[set] >> p & 1 != 0,
                    };
                    if bad {
                        unk.ix[set] |= 1 << p;
                    }
                }
            }
        }
    }
    st
}

/// Turn the decoded lanes of a BC7 chunk into blocks.
pub fn assemble(lanes: &LaneOutput, t: &Tables) -> Rebuilt {
    if dictionary_complete(t) {
        let lane: [&[u16]; 16] = std::array::from_fn(|l| lanes.lane(l));
        let record = |i: usize| std::array::from_fn(|k| lane[k / 2][2 * i + k % 2]);
        let mut out = vec![0u8; lanes.target / 2 * 16];
        if let Some(dictionary_refs) = assemble_complete(&mut out, record, t) {
            return Rebuilt {
                blocks: out,
                unfitted_blocks: 0,
                dictionary_refs,
                unknown_controls: 0,
            };
        }
    }
    assemble_tracked(lanes, t)
}

/// [`assemble`] from one 32-byte record per block, lane `l`'s two symbols at
/// `2l` and `2l + 1`, into `out`: the dictionary references, or `None`, with
/// `out` untouched, where [`assemble`] would count an unknown or unfitted
/// block, or the control has its reserved bit set.
pub(crate) fn assemble_records(records: &[u8], out: &mut [u8], t: &Tables) -> Option<usize> {
    if !dictionary_complete(t) {
        return None;
    }
    let records = &records.as_chunks::<32>().0[..out.len() / 16];
    let unknown = |r: &[u8; 32]| t.control[control_code(r[30].into(), r[31].into())].is_none();
    if records.iter().any(|r| r[31] & 16 != 0 || unknown(r)) {
        return None;
    }
    assemble_complete(out, |i| records[i].map(u16::from), t)
}

/// Whether every value of every dictionary entry is known: then no block can
/// depend on an unknown value unless its control is unknown.
fn dictionary_complete(t: &Tables) -> bool {
    let check = |t: &Tables| {
        t.dictionary.iter().all(|(_, k)| {
            k.subsets
                && k.ep.iter().flatten().all(|&b| b >= 8)
                && k.ix.iter().flatten().all(|&b| b >= 4)
        })
    };
    check(t)
}

/// What [`apply`] needs of a control besides its partition.
struct Plan {
    subsets: usize,
    /// The top `precision` bits of each endpoint byte of a row.
    ep_mask: u64,
    /// Per row, the channels with a residual lane: (lane, channel, 8 - precision).
    ep: [[(usize, usize, u32); 4]; 3],
    ep_len: [usize; 3],
    index_bits: [u8; 2],
}

fn plan(c: Control) -> &'static Plan {
    static PLANS: std::sync::OnceLock<Vec<Plan>> = std::sync::OnceLock::new();
    let all = PLANS.get_or_init(|| {
        (0..64)
            .map(|k| {
                let c = Control {
                    mode: k >> 3,
                    partition: 0,
                    rotation: k >> 1 & 3,
                    index_selection: k & 1,
                };
                let (subsets, prec) = (c.subsets(), c.precision());
                let mut p = Plan {
                    subsets,
                    ep_mask: 0,
                    ep: [[(0, 0, 0); 4]; 3],
                    ep_len: [0; 3],
                    index_bits: c.index_bits(),
                };
                for (ch, &bits) in prec.iter().enumerate() {
                    if bits == 0 {
                        continue;
                    }
                    let top = u64::from(0xffu8 << (8 - bits));
                    p.ep_mask |= (top | top << 8) << (16 * ch);
                    for row in 0..subsets {
                        if let Some(lane) = endpoint_lane(subsets, row, ch) {
                            p.ep[row][p.ep_len[row]] = (lane, ch, 8 - u32::from(bits));
                            p.ep_len[row] += 1;
                        }
                    }
                }
                p
            })
            .collect()
    });
    &all[usize::from(c.mode & 7) << 3
        | usize::from(c.rotation & 3) << 1
        | usize::from(c.index_selection & 1)]
}

/// Per index width 2-4, row kind (rows 0-2, row 3) and symbol: its two pixel
/// residuals, each top-aligned in the low nibble of a byte, left pixel first.
const PAIRS: [[[u16; 256]; 2]; 3] = {
    let mut t = [[[0u16; 256]; 2]; 3];
    let mut b = 2;
    while b <= 4 {
        let mut s = 0;
        while s < 256 {
            let (mut even, mut odd) = (0i32, 0i32);
            let mut k = 0;
            while k < 4 {
                even |= (s >> (2 * k) & 1) << k;
                odd |= (s >> (2 * k + 1) & 1) << k;
                k += 1;
            }
            let (odd, even) = (index_residual(odd, b), index_residual(even, b));
            t[b - 2][0][s as usize] = odd | even << 8;
            t[b - 2][1][s as usize] = even | odd << 8;
            s += 1;
        }
        b += 1;
    }
    t
};

const fn index_residual(code: i32, bits: usize) -> u16 {
    ((code >> 1 ^ -(code & 1)) << (4 - bits) & 0xf) as u16
}

/// [`assemble_tracked`] for a complete dictionary into `out`, block `i`'s
/// symbols from `record(i)` (lane `l`'s at `2l` and `2l + 1`): the dictionary
/// references, or `None` at the first block whose control is unknown. Blocks
/// are packed with BMI2 where the CPU runs it fast.
fn assemble_complete(
    out: &mut [u8],
    record: impl Fn(usize) -> [u16; 32],
    t: &Tables,
) -> Option<usize> {
    #[cfg(target_arch = "x86_64")]
    if bmi2::fast() {
        // SAFETY: the CPU has the features `bmi2::assemble_complete` is built for.
        return unsafe { bmi2::assemble_complete(out, record, t) };
    }
    rebuild(out, record, t, |c, st, block| pack(c, st, block))
}

/// [`assemble_complete`] with blocks packed by `pack`.
#[inline(always)]
fn rebuild(
    out: &mut [u8],
    record: impl Fn(usize) -> [u16; 32],
    t: &Tables,
    pack: impl Fn(Control, &State, &mut [u8; 16]),
) -> Option<usize> {
    // References reach back at most 255 blocks: a 256-slot ring. While block
    // i < 255 is rebuilt, its slots past i hold the dictionary entries that
    // stand for the blocks before the chunk (entry k for block -1 - k).
    let mut hist: [State; 256] = std::array::from_fn(|s| {
        if s == 0 {
            State::default()
        } else {
            t.dictionary[255 - s].0
        }
    });
    let zero = State::default();
    let mut dict_refs = 0usize;
    for (i, block) in out.as_chunks_mut::<16>().0.iter_mut().enumerate() {
        let r = record(i);
        let (er, xr) = format::references(
            format::interleave(r[0], r[1]),
            format::interleave(r[2], r[3]),
        );
        let c = t.control[control_code(r[30], r[31])]?;
        dict_refs += usize::from(er > i) + usize::from(xr > i);
        let e = if er == 0 {
            &zero
        } else {
            &hist[i.wrapping_sub(er) & 255]
        };
        let x = if xr == 0 {
            &zero
        } else {
            &hist[i.wrapping_sub(xr) & 255]
        };
        let p = plan(c);
        let mut st = State {
            subsets: p.subsets as u8,
            ..Default::default()
        };
        let common = p.subsets.min(e.subsets as usize);
        for row in 0..p.subsets {
            let from = if row < common { row } else { 0 };
            let base = u64::from_le_bytes(e.ep[from]) & p.ep_mask;
            let mut res = 0u64;
            for &(l, ch, shift) in &p.ep[row][..p.ep_len[row]] {
                let pair = |s: u16| u64::from((format::unzigzag(s) << shift) as u8);
                res |= (pair(r[2 * l]) | pair(r[2 * l + 1]) << 8) << (16 * ch);
            }
            const TOPS: u64 = 0x8080_8080_8080_8080;
            st.ep[row] = (((base & !TOPS) + (res & !TOPS)) ^ ((base ^ res) & TOPS)).to_le_bytes();
        }
        for set in 0..2 {
            let b = usize::from(p.index_bits[set]);
            if b == 0 {
                continue;
            }
            let keep = (0xfu8 << (4 - b) & 0xf) as u128 * (u128::MAX / 0xff);
            let base = u128::from_le_bytes(x.ix[set]) & keep;
            let mut res = 0u128;
            for (row, &l) in INDEX_LANES[set].iter().enumerate() {
                for half in 0..2 {
                    let pair =
                        PAIRS[b - 2][usize::from(row == 3)][usize::from(r[2 * l + half] as u8)];
                    res |= u128::from(pair) << (8 * (4 * row + 2 * half));
                }
            }
            // Each byte holds a nibble, so the low three bits of two of them cannot carry out.
            const TOPS: u128 = 0x0808_0808_0808_0808_0808_0808_0808_0808;
            st.ix[set] = (((base & !TOPS) + (res & !TOPS)) ^ ((base ^ res) & TOPS)).to_le_bytes();
        }
        pack(c, &st, block);
        hist[i & 255] = st;
    }
    Some(dict_refs)
}

/// [`assemble`], tracking which blocks depend on unknown table values.
fn assemble_tracked(lanes: &LaneOutput, t: &Tables) -> Rebuilt {
    let n = lanes.target / 2;
    let mut out = vec![0u8; n * 16];
    let mut hist: Vec<(State, Unknown)> = vec![(State::default(), Unknown::default()); 256];
    let zero = (State::default(), Unknown::default());
    let (mut unfitted, mut dict_refs, mut bad_controls) = (0usize, 0usize, 0usize);
    let (l0, l1, l15) = (lanes.lane(0), lanes.lane(1), lanes.lane(15));
    for i in 0..n {
        let (er, xr) = format::references(
            format::interleave(l0[2 * i], l0[2 * i + 1]),
            format::interleave(l1[2 * i], l1[2 * i + 1]),
        );
        let code = control_code(l15[2 * i], l15[2 * i + 1]);
        let Some(c) = t.control[code] else {
            // Unknown header: nothing can be written, and every later block that
            // refers to this one is unknown too.
            bad_controls += 1;
            unfitted += 1;
            hist[i & 255] = (
                State::default(),
                Unknown {
                    ep: [0xFF; 3],
                    ix: [0xFFFF; 2],
                },
            );
            continue;
        };
        let (es, xs) = (format::source(i, er), format::source(i, xr));
        dict_refs += matches!(es, Source::Dictionary(_)) as usize
            + matches!(xs, Source::Dictionary(_)) as usize;
        let pick = |s: Source| -> (&State, Option<&Known>, &Unknown) {
            match s {
                Source::Zero => (&zero.0, None, &zero.1),
                Source::Block(j) => (&hist[j & 255].0, None, &hist[j & 255].1),
                Source::Dictionary(k) => (&t.dictionary[k].0, Some(&t.dictionary[k].1), &zero.1),
            }
        };
        let (e, ek, eu) = pick(es);
        let (x, xk, xu) = pick(xs);
        let mut unk = Unknown::default();
        let st = apply(c, lanes, i, e, ek, eu, x, xk, xu, &mut unk);
        unfitted += (unk != Unknown::default()) as usize;
        pack(c, &st, &mut out[i * 16..i * 16 + 16]);
        hist[i & 255] = (st, unk);
    }
    Rebuilt {
        blocks: out,
        unfitted_blocks: unfitted,
        dictionary_refs: dict_refs,
        unknown_controls: bad_controls,
    }
}

/// Decode the 16 lane symbol streams of a BCPack BC7 chunk of `unpacked_len` bytes.
pub fn decode_symbols(chunk: &[u8], unpacked_len: usize) -> Result<LaneOutput, DecodeError> {
    if unpacked_len == 0 || !unpacked_len.is_multiple_of(16) {
        return Err(DecodeError::Invalid(
            "BC7 output size must contain whole blocks".into(),
        ));
    }
    Mode::Bc7.decode_symbols(chunk, unpacked_len / 16)
}

/// BCPack BC7 chunk bytes -> BC7 blocks in stream order.
pub fn decode(chunk: &[u8], unpacked_len: usize, t: &Tables) -> Result<Rebuilt, DecodeError> {
    let lanes = decode_symbols(chunk, unpacked_len)?;
    let out = assemble(&lanes, t);
    if out.unknown_controls != 0 || out.unfitted_blocks != 0 {
        return Err(DecodeError::Invalid(format!(
            "{} unknown BC7 controls; {} blocks depend on unknown table entries",
            out.unknown_controls, out.unfitted_blocks
        )));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::Rng;

    #[test]
    fn pack_matches_the_one_bit_field_at_a_time_writer() {
        let mut rng = Rng(0x9ac4);
        for c in Control::all() {
            for _ in 0..64 {
                let mut st = State {
                    subsets: c.subsets() as u8,
                    ..Default::default()
                };
                for b in st.ep.iter_mut().flatten().chain(st.ix.iter_mut().flatten()) {
                    *b = rng.below(256) as u8;
                }
                let (mut fast, mut reference) = ([0u8; 16], [0u8; 16]);
                pack(c, &st, &mut fast);
                pack_reference(c, &st, &mut reference);
                assert_eq!(fast, reference, "{c:?}");
            }
        }
    }

    fn pack_reference(c: Control, st: &State, out: &mut [u8]) {
        let mode = c.mode as u32;
        let subsets = c.subsets();
        let prec = c.precision();
        let mut w = Bits { v: 0, at: 0 };
        w.put(1 << mode, mode + 1);
        w.put(c.partition as u32, PARTITION_BITS[c.mode as usize] as u32);
        if mode == 4 || mode == 5 {
            w.put(c.rotation as u32, 2);
        }
        if mode == 4 {
            w.put(c.index_selection as u32, 1);
        }
        let field = |row: usize, col: usize, p: u8| (st.ep[row][col] >> (8 - p)) as u32;
        for ch in channel_order(c.rotation) {
            let p = prec[ch];
            if p == 0 {
                continue;
            }
            // red's lowest bit is the p-bit, written after the colours
            let drop = (ch == 0 && c.has_pbits()) as u32;
            for e in 0..2 * subsets {
                w.put(field(e / 2, 2 * ch + e % 2, p) >> drop, p as u32 - drop);
            }
        }
        if mode == 1 {
            // one shared p-bit per subset
            for row in 0..subsets {
                w.put(field(row, 0, prec[0]) & 1, 1);
            }
        } else if c.has_pbits() {
            for e in 0..2 * subsets {
                w.put(field(e / 2, e % 2, prec[0]) & 1, 1);
            }
        }
        let anchors = c.anchors();
        let bits = c.index_bits();
        let mut set = |s: usize| {
            let b = bits[s] as u32;
            for (p, &ix) in st.ix[s].iter().enumerate() {
                let n = b - (anchors >> p & 1) as u32;
                w.put((ix >> (4 - b)) as u32, n);
            }
        };
        match mode {
            4 => {
                set(1);
                set(0);
            }
            5 => {
                set(0);
                set(1);
            }
            _ => set(0),
        }
        out[..16].copy_from_slice(&w.v.to_le_bytes());
    }

    #[test]
    fn complete_dictionary_path_matches_the_tracked_one() {
        let tables = crate::Tables::parse(&crate::encode::synthetic_tables(7)).unwrap();
        let t = &tables.bc7;
        assert!(dictionary_complete(t));
        let codes: Vec<usize> = (0..512).filter(|&c| t.control[c].is_some()).collect();
        let mut rng = Rng(0xbc7);
        for blocks in [1, 2, 255, 256, 257, 3000] {
            let target = 2 * blocks;
            let mut symbols = vec![0u16; 16 * target];
            for (l, &ab) in format::BC7_ALPHABET_BITS.iter().enumerate() {
                for s in &mut symbols[l * target..(l + 1) * target] {
                    *s = rng.below(1 << (ab + 1)) as u16;
                }
            }
            for i in 0..blocks {
                let code = codes[rng.below(codes.len() as u64) as usize];
                symbols[15 * target + 2 * i] = (code & 31) as u16;
                symbols[15 * target + 2 * i + 1] = (code >> 5) as u16;
            }
            let lanes = LaneOutput {
                lanes: 16,
                target,
                symbols,
                consumed: 0,
                cycles: 0,
                stats: Vec::new(),
            };
            let fast = assemble(&lanes, t);
            let tracked = assemble_tracked(&lanes, t);
            assert_eq!(fast.blocks, tracked.blocks, "{blocks} blocks");
            assert_eq!(
                (
                    fast.unfitted_blocks,
                    fast.dictionary_refs,
                    fast.unknown_controls
                ),
                (
                    tracked.unfitted_blocks,
                    tracked.dictionary_refs,
                    tracked.unknown_controls
                )
            );
            let mut unknown = lanes.clone();
            let free = (0..512).find(|&c| t.control[c].is_none()).unwrap();
            unknown.symbols[15 * target + 2 * (blocks - 1)] = (free & 31) as u16;
            unknown.symbols[15 * target + 2 * (blocks - 1) + 1] = (free >> 5) as u16;
            let lane: [&[u16]; 16] = std::array::from_fn(|l| unknown.lane(l));
            let record = |i: usize| std::array::from_fn(|k| lane[k / 2][2 * i + k % 2]);
            assert!(assemble_complete(&mut vec![0; blocks * 16], record, t).is_none());
            assert_eq!(
                assemble(&unknown, t).blocks,
                assemble_tracked(&unknown, t).blocks
            );
        }
    }
}
