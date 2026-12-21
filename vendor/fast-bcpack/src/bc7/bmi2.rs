// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack in your README.
//! [`super::pack`] with BMI2, for CPUs that run `pext` and `pdep` in hardware.
//!
//! A block's fields come from the state in a few groups, each gathered with
//! one `pext`:
//!
//! * each endpoint row (a subset's R0 R1 G0 G1 B0 B1 A0 A1 as one word, with
//!   alpha's pair swapped with the rotated channel's): its colour fields,
//!   which two `pdep`s spread over the channels' runs in the block;
//! * the same row's p-bits, which follow the colours;
//! * each index set (two words): its indices, the anchors' top bits left out.
//!
//! The masks depend on the mode, rotation and index selection ([`Layout`])
//! and, for the anchors, on the partition ([`ANCHOR_TOPS`]).
//!
//! AMD and Hygon CPUs before family 19h (Zen 3) run `pext` and `pdep` in
//! microcode; there [`fast`] is false and the scalar [`super::pack`] runs.
#![warn(unsafe_op_in_unsafe_fn)]

use super::{
    channel_order, Control, State, Tables, ANCHOR_2, ANCHOR_3A, ANCHOR_3B, PARTITION_BITS,
};
use std::arch::x86_64::{__cpuid, _pdep_u64, _pext_u64};
use std::sync::OnceLock;

/// Whether the CPU has the instructions [`pack`] is built for.
pub fn available() -> bool {
    is_x86_feature_detected!("bmi2") && is_x86_feature_detected!("popcnt")
}

/// Whether to rebuild blocks with [`pack`]: the CPU has it ([`available`])
/// and runs `pext` and `pdep` in hardware.
pub fn fast() -> bool {
    static FAST: OnceLock<bool> = OnceLock::new();
    *FAST.get_or_init(|| available() && !microcoded())
}

/// AMD and Hygon CPUs before family 19h (Zen 1 and Zen 2, Hygon's Dhyana)
/// run `pext` and `pdep` in microcode.
fn microcoded() -> bool {
    // SAFETY: every x86-64 CPU has CPUID leaves 0 and 1.
    #[allow(unused_unsafe)]
    let (id, eax) = unsafe { (__cpuid(0), __cpuid(1).eax) };
    let vendor = [id.ebx, id.edx, id.ecx].map(u32::to_le_bytes);
    let base = eax >> 8 & 0xf;
    let family = if base == 0xf {
        base + (eax >> 20 & 0xff)
    } else {
        base
    };
    matches!(vendor.as_flattened(), b"AuthenticAMD" | b"HygonGenuine") && family < 0x19
}

/// Where a control's fields go: all [`pack`] needs of it but the partition.
#[derive(Clone, Copy, Debug, Default)]
struct Layout {
    /// The mode bit, rotation and index selection.
    header: u64,
    /// Where the partition goes.
    partition_at: u32,
    subsets: usize,
    /// The shift of the pair that alpha's swaps with in a row word (48: none).
    swap: u32,
    /// The bits of a row word that are colour fields, p-bits left out.
    colour: u64,
    /// Per row, where its colour fields go: masks of the block's low and high
    /// word, and how many of them the low word takes.
    spread: [[u64; 2]; 3],
    spread_low: [u32; 3],
    /// The bits of a row word that are p-bits, how many, and where row 0's go.
    pbits: u64,
    pbits_per_row: u32,
    pbits_at: u32,
    /// Index sets in block order: the set, the index bits of each byte, and
    /// where its indices go.
    sets: [(usize, u64, u32); 2],
    set_count: usize,
}

impl Layout {
    fn of(c: Control) -> Layout {
        let mode = u32::from(c.mode);
        let (subsets, prec) = (c.subsets(), c.precision());
        let mut l = Layout {
            subsets,
            ..Layout::default()
        };
        l.header = 1 << mode;
        let mut at = mode + 1;
        l.partition_at = at;
        at += u32::from(PARTITION_BITS[c.mode as usize]);
        if mode == 4 || mode == 5 {
            l.header |= u64::from(c.rotation) << at;
            at += 2;
        }
        if mode == 4 {
            l.header |= u64::from(c.index_selection) << at;
            at += 1;
        }
        l.swap = 16 * ((u32::from(c.rotation) + 3) & 3);
        let mut spread = [0u128; 3];
        for (pair, ch) in channel_order(c.rotation).into_iter().enumerate() {
            let p = u32::from(prec[ch]);
            if p == 0 {
                continue;
            }
            // a field is the top bits of its byte, red's p-bit below them
            let n = p - u32::from(ch == 0 && c.has_pbits());
            let top = ((1u64 << n) - 1) << (8 - n);
            l.colour |= (top | top << 8) << (16 * pair);
            for e in 0..2 * subsets {
                spread[e / 2] |= ((1u128 << n) - 1) << at;
                at += n;
            }
        }
        for (row, s) in spread.into_iter().enumerate() {
            l.spread[row] = [s as u64, (s >> 64) as u64];
            l.spread_low[row] = (s as u64).count_ones();
        }
        let pbit = 1u64 << (8 - prec[0]);
        (l.pbits, l.pbits_per_row) = match c.mode {
            1 => (pbit, 1),
            _ if c.has_pbits() => (pbit | pbit << 8, 2),
            _ => (0, 0),
        };
        l.pbits_at = at;
        at += l.pbits_per_row * subsets as u32;
        let order: &[usize] = match c.mode {
            4 => &[1, 0],
            5 => &[0, 1],
            _ => &[0],
        };
        for (k, &set) in order.iter().enumerate() {
            let b = u32::from(c.index_bits()[set]);
            l.sets[k] = (set, (0xf0 >> b & 0xf) * (u64::MAX / 0xff), at);
            // one anchor per subset
            at += 16 * b - subsets as u32;
        }
        l.set_count = order.len();
        debug_assert_eq!(at, 128, "{c:?}");
        l
    }
}

/// The layouts of the controls with partition 0, by mode, rotation and index
/// selection (as [`super::plan`]); a default one where no control has them.
fn layouts() -> &'static [Layout; 64] {
    static ALL: OnceLock<[Layout; 64]> = OnceLock::new();
    ALL.get_or_init(|| {
        std::array::from_fn(|k| {
            let c = Control {
                mode: (k >> 3) as u8,
                partition: 0,
                rotation: (k >> 1 & 3) as u8,
                index_selection: (k & 1) as u8,
            };
            Control::from_word(c.word()).map_or_else(Layout::default, Layout::of)
        })
    })
}

fn layout(all: &[Layout; 64], c: Control) -> &Layout {
    &all[usize::from(c.mode & 7) << 3
        | usize::from(c.rotation & 3) << 1
        | usize::from(c.index_selection & 1)]
}

/// Per subset count and partition, the top bit of each anchor's index byte,
/// as an index set's low and high word.
const ANCHOR_TOPS: [[[u64; 2]; 64]; 3] = {
    let mut t = [[[0u64; 2]; 64]; 3];
    let mut part = 0;
    while part < 64 {
        let anchors = [
            1u32,
            1 | 1 << ANCHOR_2[part],
            1 | 1 << ANCHOR_3A[part] | 1 << ANCHOR_3B[part],
        ];
        let mut s = 0;
        while s < 3 {
            let mut px = 0;
            while px < 16 {
                if anchors[s] >> px & 1 != 0 {
                    t[s][part][px / 8] |= 8 << (8 * (px % 8));
                }
                px += 1;
            }
            s += 1;
        }
        part += 1;
    }
    t
};

/// [`super::pack`] of a control with layout `l`.
#[inline]
#[target_feature(enable = "bmi2,popcnt")]
fn pack(l: &Layout, c: Control, st: &State, out: &mut [u8; 16]) {
    let mut lo = l.header | u64::from(c.partition) << l.partition_at;
    let (mut hi, mut pbits) = (0u64, 0u64);
    for row in 0..l.subsets {
        let mut w = u64::from_le_bytes(st.ep[row]);
        let swap = (w >> l.swap ^ w >> 48) & 0xffff;
        w ^= swap << l.swap | swap << 48;
        let fields = _pext_u64(w, l.colour);
        lo |= _pdep_u64(fields, l.spread[row][0]);
        hi |= _pdep_u64(fields >> l.spread_low[row], l.spread[row][1]);
        pbits |= _pext_u64(w, l.pbits) << (row as u32 * l.pbits_per_row);
    }
    let mut v = u128::from(lo) | u128::from(hi) << 64 | u128::from(pbits) << l.pbits_at;
    let tops = &ANCHOR_TOPS[l.subsets - 1][usize::from(c.partition & 63)];
    for &(set, keep, at) in &l.sets[..l.set_count] {
        let (m0, m1) = (keep & !tops[0], keep & !tops[1]);
        let ix = u128::from_le_bytes(st.ix[set]);
        let fields = _pext_u64(ix as u64, m0) | _pext_u64((ix >> 64) as u64, m1) << m0.count_ones();
        v |= u128::from(fields) << at;
    }
    *out = v.to_le_bytes();
}

/// [`super::rebuild`] with [`pack`].
///
/// # Safety
///
/// The CPU must have BMI2 and POPCNT ([`available`]).
#[target_feature(enable = "bmi2,popcnt")]
pub(super) unsafe fn assemble_complete(
    out: &mut [u8],
    record: impl Fn(usize) -> [u16; 32],
    t: &Tables,
) -> Option<usize> {
    let all = layouts();
    super::rebuild(out, record, t, |c, st, block| {
        pack(layout(all, c), c, st, block)
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::encode::Rng;

    #[test]
    fn pack_matches_the_scalar_one() {
        if !available() {
            return;
        }
        let mut rng = Rng(0xb312);
        for c in Control::all() {
            for _ in 0..64 {
                let mut st = State {
                    subsets: c.subsets() as u8,
                    ..Default::default()
                };
                for b in st.ep.iter_mut().flatten().chain(st.ix.iter_mut().flatten()) {
                    *b = rng.below(256) as u8;
                }
                let (mut fast, mut scalar) = ([0u8; 16], [0u8; 16]);
                // SAFETY: checked above.
                unsafe { pack(layout(layouts(), c), c, &st, &mut fast) };
                super::super::pack(c, &st, &mut scalar);
                assert_eq!(fast, scalar, "{c:?}");
            }
        }
    }

    #[test]
    fn rebuild_matches_the_scalar_one() {
        if !available() {
            return;
        }
        let tables = crate::Tables::parse(&crate::encode::synthetic_tables(11)).unwrap();
        let t = &tables.bc7;
        let codes: Vec<usize> = (0..512).filter(|&c| t.control[c].is_some()).collect();
        let free = (0..512).find(|&c| t.control[c].is_none()).unwrap();
        let mut rng = Rng(0x7e3);
        for blocks in [1, 2, 255, 256, 257, 3000] {
            let mut records: Vec<[u16; 32]> = (0..blocks)
                .map(|_| {
                    let mut r: [u16; 32] = std::array::from_fn(|_| rng.below(256) as u16);
                    let code = codes[rng.below(codes.len() as u64) as usize];
                    (r[30], r[31]) = ((code & 31) as u16, (code >> 5) as u16);
                    r
                })
                .collect();
            let (mut fast, mut scalar) = (vec![0; blocks * 16], vec![0; blocks * 16]);
            // SAFETY: checked above.
            let refs = unsafe { assemble_complete(&mut fast, |i| records[i], t) };
            let scalar_refs = super::super::rebuild(
                &mut scalar,
                |i| records[i],
                t,
                |c, st, b| super::super::pack(c, st, b),
            );
            assert!(refs.is_some());
            assert_eq!((fast, refs), (scalar, scalar_refs), "{blocks} blocks");
            records[blocks - 1][30] = (free & 31) as u16;
            records[blocks - 1][31] = (free >> 5) as u16;
            // SAFETY: checked above.
            let refs = unsafe { assemble_complete(&mut vec![0; blocks * 16], |i| records[i], t) };
            assert_eq!(refs, None);
        }
    }
}
