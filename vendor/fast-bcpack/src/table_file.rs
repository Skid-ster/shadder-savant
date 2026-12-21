// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack in your README.
//! The format's constant tables as one file, `bcpack-tables.bin`, the way the
//! ports that decode BCPack (larp, Darner) already ship them.

use crate::{bc1, bc2, bc6h, bc7, bcn, tables::FREQ_TABLE, Error};
use std::array::from_fn;

const MODELS: usize = 128;
const BUCKETS: usize = 9;
const DICTIONARY: usize = 255;

/// Bytes of the table file (see [`Tables::parse`]).
pub const TABLES_SIZE: usize = MODELS * BUCKETS * 2
    + 256
    + 64
    + 256
    + 64
    + 64
    + 512 * 2
    + DICTIONARY * (6 + 16 + 8 + 32 + 2 + 16 + 4 + 32 + 25 + 33 + 50 + 66);

/// The format's constant tables, which every decode reads.
pub struct Tables {
    #[doc(hidden)]
    pub window: bc1::Window,
    #[doc(hidden)]
    pub quads: bc1::QuadTable,
    #[doc(hidden)]
    pub history: bc1::IndexHistory,
    #[doc(hidden)]
    pub bcn: [bcn::Tables; 3],
    pub(crate) packed: [Option<bcn::Packed>; 3],
    #[doc(hidden)]
    pub bc6h: bc6h::Tables,
    #[doc(hidden)]
    pub bc7: bc7::Tables,
    #[doc(hidden)]
    pub bc2: Option<bc2::Tables>,
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn bytes<const N: usize>(&mut self) -> [u8; N] {
        let (head, rest) = self.0.split_first_chunk().expect("the size is checked");
        self.0 = rest;
        *head
    }

    fn u8(&mut self) -> u8 {
        self.bytes::<1>()[0]
    }

    fn u16(&mut self) -> u16 {
        u16::from_le_bytes(self.bytes())
    }

    fn i16(&mut self) -> i16 {
        i16::from_le_bytes(self.bytes())
    }
}

impl Tables {
    /// Reads the table file: 128 x 9 u16 model frequencies, which must be the
    /// MDU's; the rank tables (BC1 256 B, BC3 alpha 64 B and colour 256 B, BC4
    /// 64 B, BC5 64 B); 512 u16 BC7 control words, 0 for an unused code; then
    /// 255 dictionary entries per format in format order: BC1 6 + 16 B, BC3
    /// 8 + 32 B, BC4 2 + 16 B, BC5 4 + 32 B, BC6H (u8 mode, 12 u16, u8 mode,
    /// 16 i16), BC7 (u16 control, 24 u16, 2 u8, 32 i16). Little-endian, no
    /// padding.
    pub fn parse(bytes: &[u8]) -> Result<Tables, Error> {
        if bytes.len() != TABLES_SIZE {
            return Err(Error::new("the table file has the wrong size"));
        }
        let mut r = Reader(bytes);
        for m in 0..MODELS {
            let (eab, q) = (m / 16, m % 16);
            for (b, &mdu) in FREQ_TABLE[eab][q][..BUCKETS].iter().enumerate() {
                if r.u16() != if b < eab + 2 { mdu } else { 0 } {
                    return Err(Error::new("the table file's rANS models are not the MDU's"));
                }
            }
        }
        let rank1: [u8; 256] = r.bytes();
        let rank3a: [u8; 64] = r.bytes();
        let rank3c: [u8; 256] = r.bytes();
        let ranks = [rank3a, r.bytes(), r.bytes()];
        let mut bc7 = bc7::Tables::empty();
        for c in &mut bc7.control {
            *c = match r.u16() {
                0 => None,
                w => Some(
                    bc7::Control::from_word(w)
                        .ok_or(Error::new("a BC7 control word is no BC7 header"))?,
                ),
            };
        }

        let mut window = bc1::Window {
            slots: [[0; 6]; 256],
            fitted: [false; 256],
        };
        let mut history = bc1::IndexHistory::empty();
        for k in 0..DICTIONARY {
            let (ep, ix) = (r.bytes::<6>(), r.bytes::<16>());
            let wide = ep
                .iter()
                .zip(bc1::ENDPOINT_WIDTHS)
                .any(|(&v, w)| v >> w != 0);
            if wide || ix.iter().any(|&p| p > 3) {
                return Err(Error::new("a BC1 dictionary entry is out of range"));
            }
            // Dictionary entry k stands for block -1 - k.
            let s = DICTIONARY - k;
            window.slots[s] = ep;
            window.fitted[s] = true;
            history.lines[s] = ix.iter().rev().fold(0, |w, &p| w << 2 | u32::from(p));
            history.known[s] = true;
        }
        let quads = bc1::QuadTable::from_codes(from_fn(|s| {
            from_fn(|k| bcn::COLOUR_CODE[usize::from(rank1[s] >> (2 * k) & 3)])
        }));

        let mut bcn = [&bcn::BC3, &bcn::BC4, &bcn::BC5].map(bcn::Tables::empty);
        for (t, rank) in bcn.iter_mut().zip(ranks) {
            let layout = t.layout;
            t.pairs = bcn::PairTable::from_pairs(from_fn(|s| [rank[s] & 7, rank[s] >> 4 & 7]));
            if layout.colour_ix != 0 {
                t.quads =
                    bcn::QuadTable::from_quads(from_fn(|s| from_fn(|k| rank3c[s] >> (2 * k) & 3)));
            }
            for (state, unknown) in &mut t.dictionary {
                let n = layout.endpoints();
                state.ep[..n].fill_with(|| r.u8());
                // BC3 stores the colour endpoints before the alpha ones.
                if layout.colour_ix != 0 {
                    state.ep.rotate_right(2);
                }
                state.ix[..layout.indices()].fill_with(|| r.u8());
                let wide = (0..n).any(|j| u32::from(state.ep[j]) >> layout.ep_bits[j] != 0)
                    || (0..layout.indices())
                        .any(|p| u32::from(state.ix[p]) >> layout.ix_bits(p) != 0);
                if wide {
                    return Err(Error::new(format!(
                        "a {} dictionary entry is out of range",
                        layout.mode.name().to_uppercase()
                    )));
                }
                *unknown = bcn::Unknown::default();
            }
        }
        let packed = [0, 1, 2].map(|k| bcn::Packed::build(&bcn[k]));

        let mut bc6h = bc6h::Tables::empty();
        for s in 1..=DICTIONARY {
            // The endpoint entry's mode byte plays no part in decoding.
            r.u8();
            let e: [u16; 12] = from_fn(|_| r.u16());
            let wide = match r.u8() {
                1..=10 => false,
                11..=14 => true,
                _ => return Err(Error::new("a BC6H dictionary entry has no mode")),
            };
            let ix: [i16; 16] = from_fn(|_| r.i16());
            let limit = if wide { 8 } else { 4 };
            if ix.iter().any(|v| !(-limit..limit).contains(v)) {
                return Err(Error::new("a BC6H dictionary entry is out of range"));
            }
            bc6h.endpoints[s] = Some(from_fn(|c| from_fn(|k| e[3 * k + c])));
            // The decoder keeps indices four bits wide.
            bc6h.indices[s] = Some(ix.map(|v| if wide { v } else { v * 2 }));
        }

        for (state, known) in &mut bc7.dictionary {
            let control = r.u16();
            let rows: [u16; 24] = from_fn(|_| r.u16());
            let bits: [u8; 2] = r.bytes();
            let ix: [i16; 32] = from_fn(|_| r.i16());
            if rows.iter().any(|v| v & 0xff != 0) || bits.iter().any(|&b| b > 4) {
                return Err(Error::new("a BC7 dictionary entry is out of range"));
            }
            // An entry without a subset count builds on its first row alone.
            state.subsets = ((control & 0xff) >> 6).max(1) as u8;
            state.ep = from_fn(|row| from_fn(|c| (rows[8 * row + c] >> 8) as u8));
            state.ix = from_fn(|set| {
                let b = bits[set];
                from_fn(|p| match b {
                    0 => 0,
                    b => ((ix[16 * set + p] as u8) & ((1 << b) - 1)) << (4 - b),
                })
            });
            *known = bc7::Known {
                subsets: true,
                ep: [[8; 8]; 3],
                ix: [[4; 16]; 2],
            };
        }
        Ok(Tables {
            window,
            quads,
            history,
            bcn,
            packed,
            bc6h,
            bc7,
            bc2: None,
        })
    }

    /// Adds BC2's rank table and dictionary, which the table file lacks, in
    /// the shape ports keep them: quadrant rank -> position residuals of TL,
    /// TR, BL, BR; entries of 16 alpha values held 8 below the stored ones,
    /// R0 G0 B0 R1 G1 B1, and 16 colour line positions.
    pub fn with_bc2(
        mut self,
        rank: &bc2::Rank,
        dictionary: &bc2::Dictionary,
    ) -> Result<Tables, Error> {
        self.bc2 = Some(bc2::Tables::new(rank, dictionary)?);
        Ok(self)
    }
}
