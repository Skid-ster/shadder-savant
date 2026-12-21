// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack in your README.
//! Block rebuild for BC2: lane symbols -> blocks. The reconstruction is
//! adapted from Xbox2Windows (MIT); see `THIRD_PARTY_NOTICES.md`.
//!
//! A BC2 block is 16 explicit 4-bit alpha values and a BC1 colour half. Its
//! state, like BC3's ([`crate::bcn`]), is the sum of a reference state and the
//! residuals in the lanes, but the alpha values come with the endpoints from
//! the endpoint reference. Alpha is held 8 below its stored value
//! (`stored = state ^ 8`), so the zero state is the flat value 8.
//!
//! Its 15 lanes carry two symbols a block, E and O:
//!
//! | lanes | symbols |
//! |---|---|
//! | 0, 1 | the references, E/O interleaved |
//! | 2 + k | zigzag alpha residuals of pixels 2k (E) and 2k + 1 (O) |
//! | 10, 11, 12 | zigzag R, G, B residuals of colour 0 (E) and 1 (O) |
//! | 13, 14 | quadrant ranks TL (E), TR (O), then BL, BR |
//!
//! The rank table and the dictionary are constants of the format that the
//! table file lacks; ports keep them apart, and [`crate::Tables::with_bc2`]
//! takes them as they are.

use crate::bcn::{self, Half, Rebuilt, COLOUR};
use crate::format::{self, Source, DICTIONARY};
use crate::rans::LaneOutput;
use crate::Error;

/// A block's or dictionary entry's state.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    /// Alpha of the 16 pixels, raster order, held 8 below the stored value.
    pub alpha: [u8; 16],
    /// R0 G0 B0 R1 G1 B1.
    pub endpoints: [u8; 6],
    /// Positions on the colour line, raster order (see [`bcn::COLOUR_CODE`]).
    pub indices: [u8; 16],
}

const ENDPOINT_BITS: [u32; 6] = [5, 6, 5, 5, 6, 5];

/// Quadrant rank -> position residuals of TL, TR, BL, BR.
pub type Rank = [[u8; 4]; 256];
/// Entries as 16 alpha values, R0 G0 B0 R1 G1 B1 and 16 positions (see [`State`]).
pub type Dictionary = [([u8; 16], [u8; 6], [u8; 16]); DICTIONARY];

/// The rank table and dictionary, as given and as words for the record path.
#[derive(Clone, Debug)]
pub struct Tables {
    pub rank: Rank,
    pub dictionary: Vec<State>,
    quads: [u32; 256],
    words: Vec<[u64; 2]>,
}

impl Tables {
    pub fn new(rank: &Rank, dictionary: &Dictionary) -> Result<Tables, Error> {
        if rank.iter().flatten().any(|&v| v > 3) {
            return Err(Error::new("a BC2 rank is out of range"));
        }
        let dictionary: Vec<State> = dictionary
            .iter()
            .map(|&(alpha, endpoints, indices)| State {
                alpha,
                endpoints,
                indices,
            })
            .collect();
        for st in &dictionary {
            let endpoints_fit = st
                .endpoints
                .iter()
                .zip(ENDPOINT_BITS)
                .all(|(&v, bits)| u32::from(v) >> bits == 0);
            if st.alpha.iter().any(|&v| v > 15)
                || !endpoints_fit
                || st.indices.iter().any(|&v| v > 3)
            {
                return Err(Error::new("a BC2 dictionary entry is out of range"));
            }
        }
        Ok(Tables {
            rank: *rank,
            quads: std::array::from_fn(|s| {
                let q = rank[s].map(u32::from);
                q[0] | q[1] << 2 | q[2] << 8 | q[3] << 10
            }),
            words: dictionary.iter().map(words).collect(),
            dictionary,
        })
    }
}

/// A state as the stored block.
pub fn pack(st: &State, out: &mut [u8]) {
    let alpha = st
        .alpha
        .iter()
        .enumerate()
        .fold(0u64, |acc, (p, &a)| acc | u64::from(a ^ 8) << (4 * p));
    out[..8].copy_from_slice(&alpha.to_le_bytes());
    bcn::pack_colour(&st.endpoints, &st.indices, &mut out[8..16]);
}

/// Turn the decoded lanes of a BC2 chunk into blocks, a value at a time.
pub fn assemble(lanes: &LaneOutput, t: &Tables) -> Rebuilt {
    let n = lanes.target / 2;
    let mut out = vec![0u8; n * 16];
    let mut history = [State::default(); 256];
    let mut dictionary_refs = 0;
    for (i, block) in out.as_chunks_mut::<16>().0.iter_mut().enumerate() {
        let eo = |lane: usize, k: usize| lanes.lane(lane)[2 * i + k];
        let (er, xr) = format::references(
            format::interleave(eo(0, 0), eo(0, 1)),
            format::interleave(eo(1, 0), eo(1, 1)),
        );
        let get = |r: usize| match format::source(i, r) {
            Source::Zero => State::default(),
            Source::Block(j) => history[j & 255],
            Source::Dictionary(k) => t.dictionary[k],
        };
        dictionary_refs += usize::from(er > i) + usize::from(xr > i);
        let (e, x) = (get(er), get(xr));
        let mut st = State::default();
        for (p, a) in st.alpha.iter_mut().enumerate() {
            *a = (e.alpha[p] + format::residual(eo(2 + p / 2, p % 2), 4)) & 15;
        }
        for (f, v) in st.endpoints.iter_mut().enumerate() {
            let bits = ENDPOINT_BITS[f];
            *v = (e.endpoints[f] + format::residual(eo(10 + f % 3, f / 3), bits))
                & ((1 << bits) - 1);
        }
        for q in 0..4 {
            let rank = t.rank[usize::from(eo(13 + q / 2, q % 2) as u8)];
            let base = (q >> 1) * 8 + (q & 1) * 2;
            for (k, offset) in [0, 1, 4, 5].into_iter().enumerate() {
                let p = base + offset;
                st.indices[p] = (x.indices[p] + rank[k]) & 3;
            }
        }
        pack(&st, block);
        history[i & 255] = st;
    }
    Rebuilt {
        blocks: out,
        unfitted_blocks: 0,
        dictionary_refs,
    }
}

/// The alpha half: every field comes with the endpoints.
const ALPHA: Half = Half {
    endpoints: !0,
    tops: 0x8888_8888_8888_8888,
    ones: 0,
    mids: 0,
    flip: 0x8888_8888_8888_8888,
};

/// [`assemble`] from one record per block (see `rans::decode_records`), each
/// half-block held as one word, into `out`: the dictionary references.
pub(crate) fn assemble_records(records: &[u8], out: &mut [u8], t: &Tables) -> usize {
    let records = &records.as_chunks::<30>().0[..out.len() / 16];
    bcn::rebuild(out, [ALPHA, COLOUR], &t.words, |i| {
        let r = &records[i];
        let refs = format::references(
            format::interleave(r[0].into(), r[1].into()),
            format::interleave(r[2].into(), r[3].into()),
        );
        let alpha =
            |from: usize| nibbles(u64::from_le_bytes(r[from..from + 8].try_into().unwrap()));
        let zz = |v: u8| u64::from(v >> 1 ^ 0u8.wrapping_sub(v & 1));
        let c =
            |o: usize| (zz(r[20 + o]) & 31) << 11 | (zz(r[22 + o]) & 63) << 5 | zz(r[24 + o]) & 31;
        let quads = |k: usize, shift: u32| u64::from(t.quads[usize::from(r[26 + k])]) << shift;
        let colour =
            c(0) | c(1) << 16 | (quads(0, 0) | quads(1, 4) | quads(2, 16) | quads(3, 20)) << 32;
        (refs, [alpha(4) | alpha(12) << 32, colour])
    })
}

/// Eight 4-bit zigzag symbols, one a byte, as the nibbles of their residuals.
#[inline]
fn nibbles(v: u64) -> u64 {
    const LOW: u64 = 0x0101_0101_0101_0101;
    let (half, negative) = ((v >> 1) & (7 * LOW), (v & LOW) * 15);
    let mut x = (half ^ negative) & (15 * LOW);
    x = (x | x >> 4) & 0x00ff_00ff_00ff_00ff;
    x = (x | x >> 8) & 0x0000_ffff_0000_ffff;
    (x | x >> 16) & 0xffff_ffff
}

fn words(st: &State) -> [u64; 2] {
    let alpha = st
        .alpha
        .iter()
        .enumerate()
        .fold(0, |acc, (p, &a)| acc | u64::from(a) << (4 * p));
    let e = st.endpoints.map(u64::from);
    let endpoints = e[0] << 11 | e[1] << 5 | e[2] | (e[3] << 11 | e[4] << 5 | e[5]) << 16;
    let colour = st
        .indices
        .iter()
        .enumerate()
        .fold(endpoints, |acc, (p, &x)| acc | u64::from(x) << (32 + 2 * p));
    [alpha, colour]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn nibbles_unzigzag_each_byte() {
        for k in 0..16u64 {
            let v = (0..8).fold(0, |acc, b| acc | ((k + b) % 16) << (8 * b));
            let want = (0..8).fold(0, |acc, b| {
                acc | u64::from(format::residual(((k + b) % 16) as u16, 4)) << (4 * b)
            });
            assert_eq!(nibbles(v), want);
        }
    }
}
