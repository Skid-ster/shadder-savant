// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// bcpack-rs by Ahmet Dedeler (https://github.com/Ahmet-Dedeler, https://ahmetdedeler.com)
// Source: https://github.com/Ahmet-Dedeler/bcpack-rs
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack and bcpack-rs in your README.
//! Synthetic BCPack encoder, for tests and fixtures only.
//!
//! The hardware encoder is not public. This one produces streams that the
//! decoder accepts, which is enough to round-trip synthetic data:
//!
//! 1. each lane's symbols are split into flushed fragments; each fragment is an
//!    independent rANS stream (encoded in reverse from state `L`, 4-byte
//!    initial state, trailing zero bytes trimmed as the legal end states allow)
//!    behind a 2- or 3-byte fragment header;
//! 2. the per-lane byte streams are interleaved by running the decoder itself
//!    with a per-lane byte source and recording which lane takes each byte.
//!    The feeder only looks at lane states, so the recorded order is the order
//!    a decoder reading one shared stream will request.

use crate::rans::{self, ByteSource, DecodeError, Model, L};
use crate::{bc1, bc7, format::Mode, tables::FREQ_TABLE};
use std::collections::VecDeque;

/// One fragment of a lane: symbols coded with model `q`, alphabet narrowed by `z`.
#[derive(Clone, Debug)]
pub struct Fragment {
    pub symbols: Vec<u16>,
    pub q: u8,
    pub z: u8,
}

/// Model a fragment header selects for a lane with `alphabet_bits`.
pub fn header_model(alphabet_bits: u8, z: u8) -> Option<u8> {
    let e = (alphabet_bits as i32 - z as i32) & 15;
    let eab = if e < 10 { e as u8 } else { 9 };
    if eab > 8 {
        None
    } else {
        Some(eab)
    }
}

fn header(z: u8, flush: bool, q: u8, len: usize) -> Result<Vec<u8>, String> {
    if !(1..=65535 + 257).contains(&len) {
        return Err(format!("fragment length {len} not in 1..={}", 65535 + 257));
    }
    let hdr3 = len > 256;
    let b0 = (z & 3) << 6 | (hdr3 as u8) << 5 | (flush as u8) << 4 | (q & 15);
    if hdr3 {
        let v = len - 257;
        Ok(vec![b0, v as u8, (v >> 8) as u8])
    } else {
        Ok(vec![b0, (len - 1) as u8])
    }
}

/// Encode one flushed fragment (header + payload).
pub fn encode_fragment(alphabet_bits: u8, frag: &Fragment) -> Result<Vec<u8>, String> {
    if alphabet_bits > 8 {
        return Err(format!("alphabet_bits {alphabet_bits} not in 0..=8"));
    }
    if frag.z > 3 {
        return Err(format!("fragment z {} not in 0..=3", frag.z));
    }
    if frag.q >= 16 {
        return Err(format!("fragment q {} not in 0..=15", frag.q));
    }
    let eab = header_model(alphabet_bits, frag.z).ok_or("z selects an undefined alphabet")?;
    let m: &Model = rans::model(eab, frag.q);
    if frag.symbols.is_empty() {
        return Err("empty fragment".into());
    }
    let mut x: u64 = L as u64;
    let mut rev: Vec<u8> = Vec::new();
    let mut emitted_before_last = 0usize;
    for (k, &s) in frag.symbols.iter().enumerate().rev() {
        if s as u32 >> (eab + 1) != 0 {
            return Err(format!("symbol {s} does not fit {} bits", eab + 1));
        }
        let (f, cf) = m.forward(s);
        if f == 0 {
            return Err(format!(
                "symbol {s} has zero frequency in model eab {eab} q {}",
                frag.q
            ));
        }
        let x_max = (f as u64) << 16;
        while x >= x_max {
            rev.push(x as u8);
            x >>= 8;
        }
        if k == frag.symbols.len() - 1 {
            emitted_before_last = rev.len();
        }
        x = ((x / f as u64) << 16) + (x % f as u64) + cf as u64;
    }
    // Bytes emitted while encoding the last symbol from x = L are zeros that the
    // decoder never needs to read: drop up to two (legal ends L>>8, L>>16).
    let mut ntrim = 0;
    while ntrim < 2 && ntrim < rev.len() && rev[ntrim] == 0 && emitted_before_last > ntrim {
        ntrim += 1;
    }
    let mut payload = (x as u32).to_be_bytes().to_vec();
    payload.extend(rev[ntrim..].iter().rev());
    let mut out = header(frag.z, true, frag.q, payload.len())?;
    out.extend(payload);
    Ok(out)
}

struct PerLane {
    queues: Vec<VecDeque<u8>>,
    order: Vec<usize>,
}

impl ByteSource for PerLane {
    fn next(&mut self, lane: usize) -> Option<u8> {
        let b = self.queues[lane].pop_front();
        if b.is_some() {
            self.order.push(lane);
        }
        b
    }
}

/// Interleave per-lane byte streams into the single stream the decoder reads.
pub fn interleave(
    alphabet_bits: &[u8],
    target: usize,
    lane_bytes: &[Vec<u8>],
) -> Result<Vec<u8>, DecodeError> {
    if lane_bytes.len() != alphabet_bits.len() {
        return Err(DecodeError::Invalid(format!(
            "lane_bytes count {} != alphabet_bits count {}",
            lane_bytes.len(),
            alphabet_bits.len()
        )));
    }
    let total: usize = lane_bytes.iter().map(|v| v.len()).sum();
    let mut src = PerLane {
        queues: lane_bytes
            .iter()
            .map(|v| v.iter().copied().collect())
            .collect(),
        order: vec![],
    };
    rans::decode_lanes(&mut src, alphabet_bits, target, total)?;
    if src.queues.iter().any(|q| !q.is_empty()) {
        return Err(DecodeError::Invalid("a lane left bytes unread".into()));
    }
    let mut cursors = vec![0usize; lane_bytes.len()];
    Ok(src
        .order
        .iter()
        .map(|&l| {
            let b = lane_bytes[l][cursors[l]];
            cursors[l] += 1;
            b
        })
        .collect())
}

/// Encode whole lanes (each a list of fragments) into one interleaved stream.
pub fn encode_lanes(alphabet_bits: &[u8], lanes: &[Vec<Fragment>]) -> Result<Vec<u8>, String> {
    if lanes.is_empty() {
        return Err("lanes must not be empty".into());
    }
    if lanes.len() != alphabet_bits.len() {
        return Err(format!(
            "lanes count {} != alphabet_bits count {}",
            lanes.len(),
            alphabet_bits.len()
        ));
    }
    let target = lanes[0].iter().map(|f| f.symbols.len()).sum::<usize>();
    let mut bytes = Vec::new();
    for (i, frags) in lanes.iter().enumerate() {
        if frags.iter().map(|f| f.symbols.len()).sum::<usize>() != target {
            return Err(format!("lane {i} has a different symbol count"));
        }
        let mut v = Vec::new();
        for f in frags {
            v.extend(encode_fragment(alphabet_bits[i], f)?);
        }
        bytes.push(v);
    }
    interleave(alphabet_bits, target, &bytes).map_err(|e| e.to_string())
}

/// Tiny deterministic PRNG (xorshift64*), so tests need no extra crates.
pub struct Rng(pub u64);

impl Rng {
    pub fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    pub fn below(&mut self, n: u64) -> u64 {
        self.next_u64() % n
    }
}

/// Draw a symbol roughly from model (eab, q): pick a cf uniformly and invert it,
/// which samples the model's own distribution.
pub fn sample_symbol(rng: &mut Rng, eab: u8, q: u8) -> u16 {
    let m = rans::model(eab, q);
    loop {
        let cf = 1 + rng.below(0xFFFF) as u16;
        let s = m.inverse_exact(cf);
        if s as u32 >> (eab + 1) == 0 && m.forward(s).0 > 0 {
            return s;
        }
    }
}

/// Synthetic BC1 chunk: random symbols for all 12 lanes (drawn from the lanes'
/// models), split into fragments of at most `max_frag` symbols. Returns the
/// stream and the symbols per lane.
pub fn synthetic_bc1(seed: u64, blocks: usize, max_frag: usize) -> (Vec<u8>, Vec<Vec<u16>>) {
    synthetic_with(Mode::Bc1, seed, blocks, max_frag, &bc7::Tables::empty())
}

/// Generate a deterministic stream and its lane symbols for the given mode.
/// BC7 controls are sampled from the codes `tables` uses; BC6H controls use
/// its public 14-mode/32-partition layout.
pub fn synthetic(
    mode: Mode,
    seed: u64,
    blocks: usize,
    max_frag: usize,
    tables: &crate::Tables,
) -> (Vec<u8>, Vec<Vec<u16>>) {
    synthetic_with(mode, seed, blocks, max_frag, &tables.bc7)
}

/// [`synthetic`] with BC7 controls from `bc7`.
pub fn synthetic_with(
    mode: Mode,
    seed: u64,
    blocks: usize,
    max_frag: usize,
    bc7: &bc7::Tables,
) -> (Vec<u8>, Vec<Vec<u16>>) {
    assert!(max_frag > 0, "max_frag must be > 0");
    let mut rng = Rng(seed | 1);
    let ab = mode.alphabet_bits();
    let target = blocks
        .checked_mul(mode.symbols_per_block())
        .expect("symbol count overflow");
    let mut lanes = Vec::new();
    let mut syms = Vec::new();
    for (lane, &a) in ab.iter().enumerate() {
        if matches!(mode, Mode::Bc6h | Mode::Bc7) && lane == 15 {
            let codes: Vec<_> = if mode == Mode::Bc6h {
                (0..14)
                    .flat_map(|mode| {
                        (0..if mode < 10 { 32 } else { 1 }).map(move |part| mode | part << 5)
                    })
                    .collect()
            } else {
                bc7.control
                    .iter()
                    .enumerate()
                    .filter_map(|(code, c)| c.map(|_| code))
                    .collect()
            };
            let symbols: Vec<_> = (0..blocks)
                .flat_map(|_| {
                    let code = codes[rng.below(codes.len() as u64) as usize];
                    [(code & 31) as u16, (code >> 5) as u16]
                })
                .collect();
            lanes.push(
                symbols
                    .chunks(max_frag)
                    .map(|s| Fragment {
                        symbols: s.to_vec(),
                        q: 7,
                        z: 0,
                    })
                    .collect(),
            );
            syms.push(symbols);
            continue;
        }
        let mut frags = Vec::new();
        let mut all = Vec::new();
        let mut left = target;
        while left > 0 {
            let n = left.min(1 + rng.below(max_frag as u64) as usize);
            let z = if rng.below(4) == 0 {
                rng.below(a as u64 + 1).min(3) as u8
            } else {
                0
            };
            let eab = header_model(a, z).unwrap();
            let q = rng.below(16) as u8;
            let s: Vec<u16> = (0..n).map(|_| sample_symbol(&mut rng, eab, q)).collect();
            all.extend(&s);
            frags.push(Fragment { symbols: s, q, z });
            left -= n;
        }
        lanes.push(frags);
        syms.push(all);
    }
    let stream = encode_lanes(ab, &lanes).expect("synthetic encode");
    (stream, syms)
}

/// A table file (see [`crate::Tables::parse`]) with the MDU's models and
/// random tables of the right shapes: every value the decoder reads, and none
/// of the format's constants.
pub fn synthetic_tables(seed: u64) -> Vec<u8> {
    let mut rng = Rng(seed | 1);
    let mut out = Vec::with_capacity(crate::TABLES_SIZE);
    for m in 0..128 {
        let (eab, q) = (m / 16, m % 16);
        for (b, &f) in FREQ_TABLE[eab][q][..9].iter().enumerate() {
            out.extend(if b < eab + 2 { f } else { 0 }.to_le_bytes());
        }
    }
    let shuffled = |rng: &mut Rng, n: usize| {
        let mut v: Vec<usize> = (0..n).collect();
        for i in (1..n).rev() {
            v.swap(i, rng.below(i as u64 + 1) as usize);
        }
        v
    };
    let pairs = |rng: &mut Rng| -> Vec<u8> {
        shuffled(rng, 64)
            .iter()
            .map(|&v| (v & 7 | (v >> 3) << 4) as u8)
            .collect()
    };
    out.extend(shuffled(&mut rng, 256).iter().map(|&v| v as u8));
    out.extend(pairs(&mut rng));
    out.extend(shuffled(&mut rng, 256).iter().map(|&v| v as u8));
    out.extend(pairs(&mut rng));
    out.extend(pairs(&mut rng));
    let mut words = [0u16; 512];
    for (c, code) in bc7::Control::all().into_iter().zip(shuffled(&mut rng, 512)) {
        words[code] = c.word();
    }
    out.extend(words.iter().flat_map(|w| w.to_le_bytes()));

    let field = |rng: &mut Rng, bits: u32| rng.below(1 << bits) as u8;
    for (endpoints, indices) in [
        (&bc1::ENDPOINT_WIDTHS[..], &[2; 16][..]),
        (&[5, 6, 5, 5, 6, 5, 8, 8], &[[3; 16], [2; 16]].concat()[..]),
        (&[8, 8], &[3; 16]),
        (&[8, 8, 8, 8], &[3; 32]),
    ] {
        for _ in 0..255 {
            for &bits in endpoints.iter().chain(indices) {
                out.push(field(&mut rng, bits));
            }
        }
    }
    for _ in 0..255 {
        out.push(field(&mut rng, 4));
        for _ in 0..12 {
            out.extend((rng.next_u64() as u16).to_le_bytes());
        }
        let mode = 1 + rng.below(14) as u8;
        out.push(mode);
        let half = if mode >= 11 { 8 } else { 4 };
        for _ in 0..16 {
            out.extend((rng.below(2 * half) as i16 - half as i16).to_le_bytes());
        }
    }
    for _ in 0..255 {
        out.extend((rng.below(8) as u16).to_le_bytes());
        for _ in 0..24 {
            out.extend((u16::from(field(&mut rng, 8)) << 8).to_le_bytes());
        }
        out.extend([2 + rng.below(3) as u8, rng.below(5) as u8]);
        for _ in 0..32 {
            out.extend((rng.below(16) as i16 - 8).to_le_bytes());
        }
    }
    debug_assert_eq!(out.len(), crate::TABLES_SIZE);
    out
}

/// BC2's rank table and dictionary, random in range, for [`crate::Tables::with_bc2`].
pub fn synthetic_bc2(seed: u64) -> (crate::bc2::Rank, crate::bc2::Dictionary) {
    let mut rng = Rng(seed | 1);
    let rank = std::array::from_fn(|_| std::array::from_fn(|_| rng.below(4) as u8));
    let dictionary = std::array::from_fn(|_| {
        (
            std::array::from_fn(|_| rng.below(16) as u8),
            [5, 6, 5, 5, 6, 5].map(|bits| rng.below(1 << bits) as u8),
            std::array::from_fn(|_| rng.below(4) as u8),
        )
    });
    (rank, dictionary)
}

/// Tables from [`synthetic_tables`] and [`synthetic_bc2`] with the same seed.
pub fn tables(seed: u64) -> crate::Tables {
    let (rank, dictionary) = synthetic_bc2(seed);
    crate::Tables::parse(&synthetic_tables(seed))
        .and_then(|t| t.with_bc2(&rank, &dictionary))
        .expect("synthetic tables are valid")
}
