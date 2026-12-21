// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler, https://ahmetdedeler.com)
// Source: https://github.com/Ahmet-Dedeler/bcpack-rs
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack and bcpack-rs in your README.
//! Block rebuild for BC3, BC4 and BC5: lane symbols -> blocks.
//!
//! All three keep, per block, a small state of endpoint fields and per-pixel
//! index *positions*. A position is where the pixel sits on the line from
//! endpoint 0 to endpoint 1: for the 3-bit alpha indices position 0 is
//! endpoint 0, 7 is endpoint 1 and 1..6 are the interpolated values in order
//! (BC4 codes 0, 2, 3, 4, 5, 6, 7, 1); for BC3's 2-bit colour indices the
//! positions 0..3 are BC1 codes 0, 2, 3, 1. Alpha endpoints are held 128
//! below their stored value (`stored = state ^ 0x80`), so the zero state is
//! the flat value 128.
//!
//! A block's state is the sum of two parts, element by element, modulo the
//! element's width:
//!
//! * a reference state: the endpoints of the endpoint reference and the
//!   positions of the index reference ([`crate::format`]: zero, an earlier
//!   block, or a dictionary entry);
//! * the residuals carried by the lanes: zigzag residuals for the endpoints,
//!   and for the indices one symbol per pixel pair (3-bit) or per 2x2
//!   quadrant (2-bit) that a fixed rank table turns into position residuals.
//!
//! Lane layouts (E and O are a lane's first and second symbol of a block):
//!
//! | mode | lanes 0, 1 | endpoints | indices |
//! |---|---|---|---|
//! | BC4 | one symbol each | lane 2 = e0, lane 3 = e1 | lane 4 + k = pixels 2k, 2k + 1 |
//! | BC5 | E/O interleaved | lane 2 = red e0 (E), e1 (O); lane 3 = green | lanes 4-7 red, 8-11 green: lane's E = pixels 4k, 4k + 1, O = 4k + 2, 4k + 3 |
//! | BC3 | E/O interleaved | lane 2 = alpha e0, e1; lanes 7, 8, 9 = R, G, B of colour 0 (E) and 1 (O) | lanes 3-6 alpha pairs as BC5; lane 10 = quadrants TL (E), TR (O), lane 11 = BL, BR |
//!
//! The rank tables and dictionaries are constants of the format. They are not
//! in the stream but in the table file (see [`crate::Tables`]), and each value
//! still carries a "known" flag for partial custom tables (see bcpack-rs'
//! [findings](https://github.com/Ahmet-Dedeler/bcpack-rs/blob/master/docs/findings/bc345-bc7.md)).

use crate::format::{self, Mode, Source, DICTIONARY};
use crate::rans::{DecodeError, LaneOutput};

/// Position on the alpha line -> BC4 3-bit code.
pub const ALPHA_CODE: [u8; 8] = [0, 2, 3, 4, 5, 6, 7, 1];
/// BC4 3-bit code -> position on the alpha line.
pub const ALPHA_POSITION: [u8; 8] = [0, 7, 1, 2, 3, 4, 5, 6];
/// Position on the colour line -> BC1 2-bit code.
pub const COLOUR_CODE: [u8; 4] = [0, 2, 3, 1];
/// BC1 2-bit code -> position on the colour line.
pub const COLOUR_POSITION: [u8; 4] = [0, 3, 1, 2];

/// Endpoint fields and index positions of one block (or dictionary entry).
///
/// | mode | `ep` | `ix` |
/// |---|---|---|
/// | BC4 | e0, e1 | 16 positions, raster order |
/// | BC5 | red e0, e1, green e0, e1 | red 0..16, green 16..32 |
/// | BC3 | alpha e0, e1, then R0 G0 B0 R1 G1 B1 | alpha 0..16, colour 16..32 |
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct State {
    pub ep: [u8; 8],
    pub ix: [u8; 32],
}

/// Which values of a [`State`] are *not* known (bit k = element k).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Unknown {
    pub ep: u8,
    pub ix: u32,
}

impl Unknown {
    pub fn any(self) -> bool {
        self.ep != 0 || self.ix != 0
    }
}

/// Element widths of a mode's state.
#[derive(Clone, Copy, Debug)]
pub struct Layout {
    pub mode: Mode,
    /// Bits of each endpoint field (0 = unused).
    pub ep_bits: [u8; 8],
    /// Number of 3-bit positions, then of 2-bit positions.
    pub alpha_ix: usize,
    pub colour_ix: usize,
}

pub const BC3: Layout = Layout {
    mode: Mode::Bc3,
    ep_bits: [8, 8, 5, 6, 5, 5, 6, 5],
    alpha_ix: 16,
    colour_ix: 16,
};
pub const BC4: Layout = Layout {
    mode: Mode::Bc4,
    ep_bits: [8, 8, 0, 0, 0, 0, 0, 0],
    alpha_ix: 16,
    colour_ix: 0,
};
pub const BC5: Layout = Layout {
    mode: Mode::Bc5,
    ep_bits: [8, 8, 8, 8, 0, 0, 0, 0],
    alpha_ix: 32,
    colour_ix: 0,
};

impl Layout {
    pub fn of(mode: Mode) -> Option<&'static Layout> {
        match mode {
            Mode::Bc3 => Some(&BC3),
            Mode::Bc4 => Some(&BC4),
            Mode::Bc5 => Some(&BC5),
            _ => None,
        }
    }

    pub fn endpoints(&self) -> usize {
        self.ep_bits.iter().filter(|&&b| b != 0).count()
    }

    pub fn indices(&self) -> usize {
        self.alpha_ix + self.colour_ix
    }

    /// Bits of index element `p`.
    pub fn ix_bits(&self, p: usize) -> u32 {
        if p < self.alpha_ix {
            3
        } else {
            2
        }
    }
}

/// Rank table of the 3-bit index lanes: symbol (6 bits) -> position residuals
/// of the two pixels it covers.
#[derive(Clone, Debug)]
pub struct PairTable {
    pub pairs: [[u8; 2]; 64],
    pub known: [bool; 64],
}

impl PairTable {
    pub fn from_pairs(pairs: [[u8; 2]; 64]) -> PairTable {
        PairTable {
            pairs,
            known: [true; 64],
        }
    }

    /// Symbol for a pair of residuals, if the table has it.
    pub fn symbol(&self, a: u8, b: u8) -> Option<u16> {
        (0..64)
            .find(|&s| self.known[s] && self.pairs[s] == [a, b])
            .map(|s| s as u16)
    }
}

/// Rank table of BC3's colour index lanes: symbol (8 bits) -> position
/// residuals of a 2x2 quadrant in the order TL, TR, BL, BR.
#[derive(Clone, Debug)]
pub struct QuadTable {
    pub quads: [[u8; 4]; 256],
    pub known: [bool; 256],
}

impl QuadTable {
    pub fn from_quads(quads: [[u8; 4]; 256]) -> QuadTable {
        QuadTable {
            quads,
            known: [true; 256],
        }
    }

    pub fn symbol(&self, q: [u8; 4]) -> Option<u16> {
        (0..256)
            .find(|&s| self.known[s] && self.quads[s] == q)
            .map(|s| s as u16)
    }
}

/// The constant tables of one of the three modes.
#[derive(Clone, Debug)]
pub struct Tables {
    pub layout: &'static Layout,
    /// 3-bit pair ranks (alpha indices).
    pub pairs: PairTable,
    /// 2-bit quadrant ranks (BC3 colour indices; unused otherwise).
    pub quads: QuadTable,
    /// 255 entries and which of their values are unknown.
    pub dictionary: Vec<(State, Unknown)>,
}

impl Tables {
    /// Tables with every value unknown (identity-free; decodes structure only).
    pub fn empty(layout: &'static Layout) -> Tables {
        let all = Unknown {
            ep: ((1u32 << layout.endpoints()) - 1) as u8,
            ix: ((1u64 << layout.indices()) - 1) as u32,
        };
        Tables {
            layout,
            pairs: PairTable {
                pairs: [[0; 2]; 64],
                known: [false; 64],
            },
            quads: QuadTable {
                quads: [[0; 4]; 256],
                known: [false; 256],
            },
            dictionary: vec![(State::default(), all); DICTIONARY],
        }
    }
}

/// Rebuilt blocks and how much of them rests on undetermined table values.
#[derive(Clone, Debug)]
pub struct Rebuilt {
    pub blocks: Vec<u8>,
    /// Blocks with at least one value that depends on an unknown table value.
    pub unfitted_blocks: usize,
    /// References that reached the dictionary (endpoint and index references).
    pub dictionary_refs: usize,
}

/// Lane symbols of one block -> the two references and the residual state.
/// `unk` gets the index elements whose rank symbol is unknown.
#[inline]
pub fn record(
    layout: &Layout,
    lanes: &LaneOutput,
    i: usize,
    t: &Tables,
    unk: &mut Unknown,
) -> (usize, usize, State) {
    let mut st = State::default();
    let pair = |st: &mut State, unk: &mut Unknown, base: usize, k: usize, sym: u16| {
        let s = sym as usize & 63;
        st.ix[base + 2 * k] = t.pairs.pairs[s][0];
        st.ix[base + 2 * k + 1] = t.pairs.pairs[s][1];
        if !t.pairs.known[s] {
            unk.ix |= 3 << (base + 2 * k);
        }
    };
    match layout.mode {
        Mode::Bc4 => {
            let (e, x) = format::references(lanes.lane(0)[i] as u8, lanes.lane(1)[i] as u8);
            st.ep[0] = format::residual(lanes.lane(2)[i], 8);
            st.ep[1] = format::residual(lanes.lane(3)[i], 8);
            for k in 0..8 {
                pair(&mut st, unk, 0, k, lanes.lane(4 + k)[i]);
            }
            (e, x, st)
        }
        _ => {
            let eo = |lane: usize| (lanes.lane(lane)[2 * i], lanes.lane(lane)[2 * i + 1]);
            let (d0, d1) = eo(0);
            let (x0, x1) = eo(1);
            let (e, x) = format::references(format::interleave(d0, d1), format::interleave(x0, x1));
            if layout.mode == Mode::Bc5 {
                for c in 0..2 {
                    let (a, b) = eo(2 + c);
                    st.ep[2 * c] = format::residual(a, 8);
                    st.ep[2 * c + 1] = format::residual(b, 8);
                    for l in 0..4 {
                        let (a, b) = eo(4 + 4 * c + l);
                        pair(&mut st, unk, 16 * c, 2 * l, a);
                        pair(&mut st, unk, 16 * c, 2 * l + 1, b);
                    }
                }
            } else {
                let (a, b) = eo(2);
                st.ep[0] = format::residual(a, 8);
                st.ep[1] = format::residual(b, 8);
                for l in 0..4 {
                    let (a, b) = eo(3 + l);
                    pair(&mut st, unk, 0, 2 * l, a);
                    pair(&mut st, unk, 0, 2 * l + 1, b);
                }
                for c in 0..3 {
                    let (a, b) = eo(7 + c);
                    st.ep[2 + c] = format::residual(a, layout.ep_bits[2 + c] as u32);
                    st.ep[5 + c] = format::residual(b, layout.ep_bits[5 + c] as u32);
                }
                let (tl, tr) = eo(10);
                let (bl, br) = eo(11);
                for (q, sym) in [tl, tr, bl, br].into_iter().enumerate() {
                    let s = sym as usize & 255;
                    let (ox, oy) = ((q & 1) * 2, (q >> 1) * 2);
                    for (k, (dx, dy)) in [(0, 0), (1, 0), (0, 1), (1, 1)].into_iter().enumerate() {
                        let p = 16 + 4 * (oy + dy) + ox + dx;
                        st.ix[p] = t.quads.quads[s][k];
                        if !t.quads.known[s] {
                            unk.ix |= 1 << p;
                        }
                    }
                }
            }
            (e, x, st)
        }
    }
}

/// One alpha (BC4) half-block: two endpoints and 16 positions.
#[inline]
pub fn pack_alpha(e0: u8, e1: u8, ix: &[u8], out: &mut [u8]) {
    let mut v = (e0 ^ 0x80) as u64 | ((e1 ^ 0x80) as u64) << 8;
    for (p, &pos) in ix.iter().take(16).enumerate() {
        v |= (ALPHA_CODE[pos as usize & 7] as u64) << (16 + 3 * p);
    }
    out[..8].copy_from_slice(&v.to_le_bytes());
}

/// One colour (BC1 layout) half-block: R0 G0 B0 R1 G1 B1 and 16 positions.
#[inline]
pub fn pack_colour(ep: &[u8], ix: &[u8], out: &mut [u8]) {
    let c0 = (ep[0] as u16) << 11 | (ep[1] as u16) << 5 | ep[2] as u16;
    let c1 = (ep[3] as u16) << 11 | (ep[4] as u16) << 5 | ep[5] as u16;
    let mut w = 0u32;
    for (p, &pos) in ix.iter().take(16).enumerate() {
        w |= (COLOUR_CODE[pos as usize & 3] as u32) << (2 * p);
    }
    out[0..2].copy_from_slice(&c0.to_le_bytes());
    out[2..4].copy_from_slice(&c1.to_le_bytes());
    out[4..8].copy_from_slice(&w.to_le_bytes());
}

/// A state as the mode's block bytes.
pub fn pack(layout: &Layout, st: &State, out: &mut [u8]) {
    match layout.mode {
        Mode::Bc4 => pack_alpha(st.ep[0], st.ep[1], &st.ix[..16], out),
        Mode::Bc5 => {
            pack_alpha(st.ep[0], st.ep[1], &st.ix[..16], &mut out[..8]);
            pack_alpha(st.ep[2], st.ep[3], &st.ix[16..], &mut out[8..]);
        }
        _ => {
            pack_alpha(st.ep[0], st.ep[1], &st.ix[..16], &mut out[..8]);
            pack_colour(&st.ep[2..8], &st.ix[16..], &mut out[8..]);
        }
    }
}

/// Block bytes back to a state (inverse of [`pack`]).
pub fn unpack(layout: &Layout, block: &[u8]) -> State {
    let mut st = State::default();
    let alpha = |b: &[u8], ep: &mut [u8], ix: &mut [u8]| {
        let v = u64::from_le_bytes(b[..8].try_into().unwrap());
        ep[0] = b[0] ^ 0x80;
        ep[1] = b[1] ^ 0x80;
        for (p, x) in ix.iter_mut().take(16).enumerate() {
            *x = ALPHA_POSITION[(v >> (16 + 3 * p)) as usize & 7];
        }
    };
    match layout.mode {
        Mode::Bc4 => alpha(block, &mut st.ep[0..2], &mut st.ix[..16]),
        Mode::Bc5 => {
            alpha(&block[..8], &mut st.ep[0..2], &mut st.ix[..16]);
            alpha(&block[8..], &mut st.ep[2..4], &mut st.ix[16..]);
        }
        _ => {
            alpha(&block[..8], &mut st.ep[0..2], &mut st.ix[..16]);
            let c0 = u16::from_le_bytes([block[8], block[9]]);
            let c1 = u16::from_le_bytes([block[10], block[11]]);
            let w = u32::from_le_bytes(block[12..16].try_into().unwrap());
            st.ep[2..8].copy_from_slice(&[
                (c0 >> 11) as u8,
                (c0 >> 5 & 63) as u8,
                (c0 & 31) as u8,
                (c1 >> 11) as u8,
                (c1 >> 5 & 63) as u8,
                (c1 & 31) as u8,
            ]);
            for p in 0..16 {
                st.ix[16 + p] = COLOUR_POSITION[(w >> (2 * p)) as usize & 3];
            }
        }
    }
    st
}

/// The rebuild's working set for one chunk: the last 256 states.
pub struct History {
    states: Vec<(State, Unknown)>,
}

impl Default for History {
    fn default() -> Self {
        History {
            states: vec![(State::default(), Unknown::default()); 256],
        }
    }
}

impl History {
    #[inline]
    fn get<'a>(
        &'a self,
        t: &'a Tables,
        src: Source,
        zero: &'a (State, Unknown),
    ) -> &'a (State, Unknown) {
        match src {
            Source::Zero => zero,
            Source::Block(j) => &self.states[j & 255],
            Source::Dictionary(k) => &t.dictionary[k],
        }
    }
}

/// Turn the decoded lanes of a BC3, BC4 or BC5 chunk into blocks.
pub fn assemble(lanes: &LaneOutput, t: &Tables) -> Rebuilt {
    let layout = t.layout;
    let per = layout.mode.symbols_per_block();
    let bb = layout.mode.block_bytes();
    let n = lanes.target / per;
    let mut out = vec![0u8; n * bb];
    let mut hist = History::default();
    let zero = (State::default(), Unknown::default());
    let (mut unfitted, mut dict_refs) = (0usize, 0usize);
    let (ne, ni) = (layout.endpoints(), layout.indices());
    let mut ep_mask = [0u8; 8];
    for (k, mask) in ep_mask.iter_mut().take(ne).enumerate() {
        *mask = ((1u16 << layout.ep_bits[k]) - 1) as u8;
    }
    for i in 0..n {
        let mut unk = Unknown::default();
        let (er, xr, mut st) = record(layout, lanes, i, t, &mut unk);
        let (es, xs) = (format::source(i, er), format::source(i, xr));
        dict_refs += matches!(es, Source::Dictionary(_)) as usize
            + matches!(xs, Source::Dictionary(_)) as usize;
        let (e, eu) = hist.get(t, es, &zero);
        for (k, &mask) in ep_mask.iter().take(ne).enumerate() {
            st.ep[k] = st.ep[k].wrapping_add(e.ep[k]) & mask;
        }
        unk.ep |= eu.ep;
        let (x, xu) = hist.get(t, xs, &zero);
        for p in 0..ni {
            let m = if p < layout.alpha_ix { 7 } else { 3 };
            st.ix[p] = (st.ix[p] + x.ix[p]) & m;
        }
        unk.ix |= xu.ix;
        unfitted += unk.any() as usize;
        pack(layout, &st, &mut out[i * bb..(i + 1) * bb]);
        hist.states[i & 255] = (st, unk);
    }
    Rebuilt {
        blocks: out,
        unfitted_blocks: unfitted,
        dictionary_refs: dict_refs,
    }
}

/// [`assemble`] from one record per block (see `rans::decode_records`), each
/// half-block held as one word, into `out`: the dictionary references. The
/// caller has every table value known (`p`), so that no block can be unfitted.
pub(crate) fn assemble_records(records: &[u8], out: &mut [u8], t: &Tables, p: &Packed) -> usize {
    let refs = |r: &[u8; 24]| {
        format::references(
            format::interleave(r[0].into(), r[1].into()),
            format::interleave(r[2].into(), r[3].into()),
        )
    };
    let endpoints = |e0: u8, e1: u8| u64::from(zigzag(e0)) | u64::from(zigzag(e1)) << 8;
    let blocks = out.len() / t.layout.mode.block_bytes();
    match t.layout.mode {
        Mode::Bc4 => {
            let records = &records.as_chunks::<12>().0[..blocks];
            rebuild(out, [ALPHA], &p.dictionary, |i| {
                let r = &records[i];
                let alpha = endpoints(r[2], r[3]) | p.pairs(r, 4);
                (format::references(r[0], r[1]), [alpha])
            })
        }
        Mode::Bc5 => {
            let records = &records.as_chunks::<24>().0[..blocks];
            rebuild(out, [ALPHA; 2], &p.dictionary, |i| {
                let r = &records[i];
                let red = endpoints(r[4], r[5]) | p.pairs(r, 8);
                let green = endpoints(r[6], r[7]) | p.pairs(r, 16);
                (refs(r), [red, green])
            })
        }
        _ => {
            let records = &records.as_chunks::<24>().0[..blocks];
            rebuild(out, [ALPHA, COLOUR], &p.dictionary, |i| {
                let r = &records[i];
                let alpha = endpoints(r[4], r[5]) | p.pairs(r, 6);
                let c = |o: usize| {
                    u64::from(zigzag(r[14 + o]) & 31) << 11
                        | u64::from(zigzag(r[16 + o]) & 63) << 5
                        | u64::from(zigzag(r[18 + o]) & 31)
                };
                let quads =
                    |k: usize, shift: u32| u64::from(p.quads[usize::from(r[20 + k])]) << shift;
                let colour = c(0)
                    | c(1) << 16
                    | (quads(0, 0) | quads(1, 4) | quads(2, 16) | quads(3, 20)) << 32;
                (refs(r), [alpha, colour])
            })
        }
    }
}

pub(crate) struct Packed {
    /// A pair rank's two residuals as one 6-bit field.
    pairs: [u8; 64],
    /// A quadrant rank's residuals at the top-left quadrant of a colour index word.
    quads: [u32; 256],
    dictionary: Vec<[u64; 2]>,
}

impl Packed {
    pub(crate) fn build(t: &Tables) -> Option<Packed> {
        let complete = t.pairs.known.iter().all(|&k| k)
            && (t.layout.colour_ix == 0 || t.quads.known.iter().all(|&k| k))
            && t.dictionary.iter().all(|(_, u)| !u.any());
        complete.then(|| Packed {
            pairs: std::array::from_fn(|s| t.pairs.pairs[s][0] | t.pairs.pairs[s][1] << 3),
            quads: std::array::from_fn(|s| {
                let q = t.quads.quads[s].map(u32::from);
                q[0] | q[1] << 2 | q[2] << 8 | q[3] << 10
            }),
            dictionary: t
                .dictionary
                .iter()
                .map(|(st, _)| pack_words(t.layout, st))
                .collect(),
        })
    }

    /// The position residuals of 16 pixels from the 8 pair ranks at `r[from..]`.
    #[inline]
    fn pairs<const N: usize>(&self, r: &[u8; N], from: usize) -> u64 {
        (0..8).fold(0, |acc, k| {
            acc | u64::from(self.pairs[usize::from(r[from + k] & 63)]) << (16 + 6 * k)
        })
    }
}

#[inline]
fn zigzag(v: u8) -> u8 {
    v >> 1 ^ 0u8.wrapping_sub(v & 1)
}

/// A half-block as one word: its endpoint fields in the low bits, then one
/// field per pixel position.
#[derive(Clone, Copy)]
pub(crate) struct Half {
    pub(crate) endpoints: u64,
    /// The top bit of each field: a field-wise add keeps its carries below them.
    pub(crate) tops: u64,
    pub(crate) ones: u64,
    pub(crate) mids: u64,
    /// Bits that differ between the state and the stored endpoints.
    pub(crate) flip: u64,
}

const ALPHA: Half = Half {
    endpoints: 0xffff,
    tops: 0x9249_2492_4924_8080,
    ones: 0x2492_4924_9249_0000,
    mids: 0x4924_9249_2492_0000,
    flip: 0x8080,
};

/// Endpoints as stored, `c0 | c1 << 16`, then 2-bit positions.
pub(crate) const COLOUR: Half = Half {
    endpoints: 0xffff_ffff,
    tops: 0xaaaa_aaaa_8410_8410,
    ones: 0x5555_5555_0000_0000,
    mids: 0,
    flip: 0,
};

impl Half {
    #[inline]
    fn add(self, a: u64, b: u64) -> u64 {
        ((a & !self.tops) + (b & !self.tops)) ^ ((a ^ b) & self.tops)
    }

    /// The stored half-block: a position's code is the position plus one,
    /// except that the two ends come out as 0 and 1 and swap.
    #[inline]
    fn block(self, s: u64) -> u64 {
        let c = self.add(s & !self.endpoints, self.ones);
        let ends = !(c | c >> 1 & self.mids) >> 1 & self.ones;
        (s & self.endpoints ^ self.flip) | c ^ ends
    }
}

fn pack_words(layout: &Layout, st: &State) -> [u64; 2] {
    let alpha = |ep: &[u8], ix: &[u8]| {
        ix[..16]
            .iter()
            .enumerate()
            .fold(u64::from(ep[0]) | u64::from(ep[1]) << 8, |acc, (p, &x)| {
                acc | u64::from(x) << (16 + 3 * p)
            })
    };
    match layout.mode {
        Mode::Bc4 => [alpha(&st.ep, &st.ix), 0],
        Mode::Bc5 => [alpha(&st.ep, &st.ix), alpha(&st.ep[2..], &st.ix[16..])],
        _ => {
            let e = st.ep.map(u64::from);
            let endpoints = e[2] << 11 | e[3] << 5 | e[4] | (e[5] << 11 | e[6] << 5 | e[7]) << 16;
            let colour = st.ix[16..]
                .iter()
                .enumerate()
                .fold(endpoints, |acc, (p, &x)| acc | u64::from(x) << (32 + 2 * p));
            [alpha(&st.ep, &st.ix), colour]
        }
    }
}

/// Rebuilds the blocks of `out`, `8 * H` bytes each, returning the dictionary
/// references.
pub(crate) fn rebuild<const H: usize>(
    out: &mut [u8],
    halves: [Half; H],
    dictionary: &[[u64; 2]],
    block: impl Fn(usize) -> ((usize, usize), [u64; H]),
) -> usize {
    // As in BC7: slot s > 0 holds dictionary entry 255 - s, which stands for
    // block s - 256, until block s takes the slot.
    let mut ring: [[u64; H]; 256] = std::array::from_fn(|s| {
        std::array::from_fn(|h| if s == 0 { 0 } else { dictionary[255 - s][h] })
    });
    let mut dict_refs = 0usize;
    for (i, o) in out.chunks_exact_mut(8 * H).enumerate() {
        let ((er, xr), res) = block(i);
        dict_refs += usize::from(er > i) + usize::from(xr > i);
        let e = if er == 0 {
            [0; H]
        } else {
            ring[i.wrapping_sub(er) & 255]
        };
        let x = if xr == 0 {
            [0; H]
        } else {
            ring[i.wrapping_sub(xr) & 255]
        };
        let st: [u64; H] = std::array::from_fn(|h| {
            let half = halves[h];
            half.add(e[h] & half.endpoints | x[h] & !half.endpoints, res[h])
        });
        for (h, half) in halves.iter().enumerate() {
            o[8 * h..8 * h + 8].copy_from_slice(&half.block(st[h]).to_le_bytes());
        }
        ring[i & 255] = st;
    }
    dict_refs
}

/// Decode the lane symbols of a BC3, BC4 or BC5 chunk whose unpacked size is
/// `unpacked_len` bytes.
pub fn decode_symbols(
    mode: Mode,
    chunk: &[u8],
    unpacked_len: usize,
) -> Result<LaneOutput, DecodeError> {
    if Layout::of(mode).is_none()
        || unpacked_len == 0
        || !unpacked_len.is_multiple_of(mode.block_bytes())
    {
        return Err(DecodeError::Invalid(
            "BC3/BC4/BC5 output size must contain whole blocks".into(),
        ));
    }
    mode.decode_symbols(chunk, unpacked_len / mode.block_bytes())
}

/// BCPack BC3, BC4 or BC5 chunk bytes -> blocks in stream order.
pub fn decode(chunk: &[u8], unpacked_len: usize, t: &Tables) -> Result<Rebuilt, DecodeError> {
    let lanes = decode_symbols(t.layout.mode, chunk, unpacked_len)?;
    let out = assemble(&lanes, t);
    if out.unfitted_blocks != 0 {
        return Err(DecodeError::Invalid(format!(
            "{} blocks depend on unknown table entries",
            out.unfitted_blocks
        )));
    }
    Ok(out)
}
