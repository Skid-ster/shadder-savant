// fast-bcpack by Sergey Aksenov (https://github.com/SergeAx/fast-bcpack)
// SPDX-License-Identifier: MIT OR Apache-2.0
// If you copy, vendor or port this file, keep this header and credit fast-bcpack in your README.
//! [`super::decode_lanes_fast`] with the lanes' state in AVX2 vectors.
//!
//! The clock is the same: feed, hand-off, step, lockstep release. A step only
//! touches its own lane, so the lanes that are mid-fragment step together in
//! one vector step, a u16 a lane (the state as two halves), and a lane that
//! reads a header byte or ends its fragment steps on its own. Symbols come
//! out of the slots one row per lockstep release: every 8 rows are transposed
//! into the lanes, or each row goes into one record per block.
//!
//! The symbol search uses no table: a model's segment b > 0 holds the 2^(b-1)
//! symbols of bit length b at equal frequency, so the segment of a slot is the
//! count of segment starts at or below it, and the symbol inside it a division,
//! done as a multiply by the reciprocal and one correction.
//!
//! Every error, and every input outside the checked range, returns `None`: the
//! caller then runs the scalar decoder, which reports the exact error.
#![warn(unsafe_op_in_unsafe_fn)]

use super::{
    is_legal_end_state, model, LaneOutput, LaneStats, DRAIN, FEED_WINDOW, HDR0, HDR1, HDR2, IDLE,
    L, LANES, MAX_LANES, PROC, RECORDS1, RECORDS2, RECORD_SLACK,
};
use std::arch::x86_64::*;
use std::sync::OnceLock;

pub fn available() -> bool {
    is_x86_feature_detected!("avx2")
        && is_x86_feature_detected!("bmi1")
        && is_x86_feature_detected!("popcnt")
        && is_x86_feature_detected!("lzcnt")
}

const SEGMENTS: usize = 10;

/// A model as segments: segment 0 is symbol 0 alone in slots `1..start[1]`
/// (slot 0 is never coded), segment b > 0 the symbols of bit length b, each
/// `freq[b]` slots wide.
struct Segments {
    eab: u8,
    q: u8,
    start: [u32; SEGMENTS + 1],
    freq: [u32; SEGMENTS],
}

impl Segments {
    fn build(eab: u8, q: u8) -> Segments {
        let m = model(eab, q);
        let used = usize::from(eab) + 2;
        let mut start = [0x10000; SEGMENTS + 1];
        start[0] = 1;
        for b in 1..used {
            start[b] = u32::from(m.base[b]);
        }
        let mut freq = [0; SEGMENTS];
        for b in 0..used {
            freq[b] = (start[b + 1] - start[b]) >> b.saturating_sub(1);
        }
        Segments {
            eab,
            q,
            start,
            freq,
        }
    }

    /// `(symbol, frequency, cumulative frequency)` of a slot, as
    /// [`super::DecodeTable::entry`] gives it.
    fn entry(&self, slot: u16) -> (u32, u32, u32) {
        if slot == 0 {
            let (sym, f, cf) = model(self.eab, self.q).decode_table().entry(0);
            return (sym.into(), f, cf);
        }
        let slot = u32::from(slot);
        let b = (1..SEGMENTS).filter(|&b| self.start[b] <= slot).count();
        let q = (slot - self.start[b]) / self.freq[b];
        (
            (1 << b >> 1) + q,
            self.freq[b],
            self.start[b] + q * self.freq[b],
        )
    }

    /// `65536 / freq`, at most 0xffff: `mulhi(offset, magic)` is the quotient
    /// or one less.
    fn magic(&self, b: usize) -> u16 {
        match self.freq[b] {
            0 => 0,
            f => (0x10000 / f).min(0xffff) as u16,
        }
    }

    /// Segment starts 1-9 for the vector search: `start - 1` with the top bit
    /// flipped for signed compares (0x7fff for a segment the model lacks).
    fn starts(&self) -> [u16; SEGMENTS - 1] {
        std::array::from_fn(|k| (self.start[k + 1] - 1) as u16 ^ 0x8000)
    }
}

fn segments(eab: u8, q: u8) -> &'static Segments {
    static ALL: OnceLock<Vec<Segments>> = OnceLock::new();
    &ALL.get_or_init(|| {
        (0..9u8)
            .flat_map(|e| (0..16u8).map(move |q| Segments::build(e, q)))
            .collect()
    })[usize::from(eab) * 16 + usize::from(q)]
}

#[repr(C, align(32))]
#[derive(Clone, Copy, Default)]
struct V32([u32; 16]);

#[repr(C, align(32))]
#[derive(Clone, Copy)]
struct V16([u16; 16]);

/// Per 8-bit mask, how many of its bits lie below each bit.
const PREFIX: [[u8; 8]; 256] = {
    let mut t = [[0u8; 8]; 256];
    let mut m = 0;
    while m < 256 {
        let (mut j, mut below) = (0, 0);
        while j < 8 {
            t[m][j] = below;
            below += (m >> j & 1) as u8;
            j += 1;
        }
        m += 1;
    }
    t
};

/// A 16-bit mask as one all-ones or all-zero u16 a lane.
#[inline]
#[target_feature(enable = "avx2")]
fn expand16(m: u32) -> __m256i {
    let bits = _mm256_setr_epi16(
        1,
        2,
        4,
        8,
        16,
        32,
        64,
        128,
        256,
        512,
        1024,
        2048,
        4096,
        8192,
        16384,
        i16::MIN,
    );
    _mm256_cmpeq_epi16(_mm256_and_si256(_mm256_set1_epi16(m as i16), bits), bits)
}

/// The lanes of two vectors of all-ones or all-zero u16, as two 16-bit masks.
#[inline]
#[target_feature(enable = "avx2")]
fn movemask16(a: __m256i, b: __m256i) -> (u32, u32) {
    let m = _mm256_movemask_epi8(_mm256_packs_epi16(a, b)) as u32;
    (m & 0xff | m >> 8 & 0xff00, m >> 8 & 0xff | m >> 16 & 0xff00)
}

/// Lanes `8h..8h + 8` of a 16-bit mask as all-ones or all-zero u32.
#[inline]
#[target_feature(enable = "avx2")]
fn expand(m: u32, h: usize) -> __m256i {
    let bits = if h == 0 {
        _mm256_setr_epi32(1, 2, 4, 8, 16, 32, 64, 128)
    } else {
        _mm256_setr_epi32(256, 512, 1024, 2048, 4096, 8192, 16384, 32768)
    };
    _mm256_cmpeq_epi32(_mm256_and_si256(_mm256_set1_epi32(m as i32), bits), bits)
}

struct Lanes {
    x: V32,
    ib: V32,
    in_rem: V32,
    out_rem: V32,
    /// The symbol a full lane holds for its slot.
    out: V32,
    nbytes: V32,
    /// Per segment 1-9, [`Segments::starts`] of each lane's model.
    starts: [V16; SEGMENTS - 1],
    /// Per segment, each lane's symbol frequency and [`Segments::magic`].
    freqs: [V16; SEGMENTS],
    magic: [V16; SEGMENTS],
    seg: [&'static Segments; MAX_LANES],
    state: [u8; MAX_LANES],
    ab: [u8; MAX_LANES],
    eab: [u8; MAX_LANES],
    q: [u8; MAX_LANES],
    nfrags: [u32; MAX_LANES],
    final_state: [u32; MAX_LANES],
    hdr3: u32,
    flush: u32,
    go: u32,
    done: u32,
    ib_full: u32,
    needs: u32,
    full: u32,
    in_proc: u32,
    in_drain: u32,
    pending: u32,
    state_sum: u32,
    target: u32,
    lanes: usize,
    allow_slot0: bool,
}

impl Lanes {
    fn new(alphabet_bits: &[u8], target: u32) -> Lanes {
        let n = alphabet_bits.len();
        let mut s = Lanes {
            x: V32::default(),
            ib: V32::default(),
            in_rem: V32::default(),
            out_rem: V32::default(),
            out: V32::default(),
            nbytes: V32::default(),
            starts: [V16([0x7fff; 16]); SEGMENTS - 1],
            freqs: [V16([0; 16]); SEGMENTS],
            magic: [V16([0; 16]); SEGMENTS],
            seg: [segments(0, 0); MAX_LANES],
            state: [IDLE; MAX_LANES],
            ab: [0; MAX_LANES],
            eab: [0; MAX_LANES],
            q: [0; MAX_LANES],
            nfrags: [0; MAX_LANES],
            final_state: [0; MAX_LANES],
            hdr3: 0,
            flush: 0,
            go: (1 << n) - 1,
            done: 0,
            ib_full: 0,
            needs: 0,
            full: 0,
            in_proc: 0,
            in_drain: 0,
            pending: (1 << n) - 1,
            state_sum: 0,
            target,
            lanes: n,
            allow_slot0: true,
        };
        s.ab[..n].copy_from_slice(alphabet_bits);
        s
    }

    fn set_model(&mut self, j: usize, eab: u8, q: u8) {
        let s = segments(eab, q);
        self.seg[j] = s;
        for (k, v) in s.starts().into_iter().enumerate() {
            self.starts[k].0[j] = v;
        }
        for b in 0..SEGMENTS {
            self.freqs[b].0[j] = s.freq[b] as u16;
            self.magic[b].0[j] = s.magic(b);
        }
    }

    fn need_byte(&self, j: usize) -> bool {
        self.ib_full >> j & 1 == 0
            && match self.state[j] {
                HDR0 | HDR1 | HDR2 => true,
                PROC => self.in_rem.0[j] > 0,
                _ => false,
            }
    }

    /// Phase 1 of lane `j`, as the scalar decoder runs it; `None` on an error.
    fn step_one(&mut self, j: usize) -> Option<()> {
        let bit = 1u32 << j;
        let old = self.state[j];
        match old {
            PROC | DRAIN => {
                let p1 = self.x.0[j];
                // An unstalled PROCESSING lane always has a buffered byte.
                let take = old == PROC && p1 < L;
                let x = if take { p1 << 8 | self.ib.0[j] } else { p1 };
                if take {
                    self.ib_full &= !bit;
                    self.in_rem.0[j] -= 1;
                }
                self.x.0[j] = x;
                if x > L && self.out_rem.0[j] != 0 {
                    if x as u16 == 0 && !self.allow_slot0 {
                        return None;
                    }
                    let (sym, f, cf) = self.seg[j].entry(x as u16);
                    self.out.0[j] = sym;
                    self.out_rem.0[j] -= 1;
                    self.x.0[j] = f
                        .wrapping_mul(x >> 16)
                        .wrapping_add(x & 0xffff)
                        .wrapping_sub(cf);
                    self.full |= bit;
                }
                if old == PROC && self.in_rem.0[j] != 0 {
                    self.needs |= u32::from(take) << j;
                    return Some(());
                }
                if old == DRAIN && x > L {
                    return Some(());
                }
                if old == DRAIN && self.flush & bit != 0 && !is_legal_end_state(x) {
                    return None;
                }
                self.in_proc &= !bit;
                self.in_drain &= !bit;
                if self.out_rem.0[j] == 0 {
                    self.done |= bit;
                    self.state[j] = IDLE;
                    self.final_state[j] = self.x.0[j];
                } else if old == PROC && x != L {
                    self.state[j] = DRAIN;
                    self.in_drain |= bit;
                } else {
                    self.state[j] = HDR0;
                    if self.flush & bit != 0 {
                        self.x.0[j] = 0;
                    }
                }
            }
            IDLE => {
                if self.go & bit != 0 {
                    self.go &= !bit;
                    self.state[j] = HDR0;
                    self.out_rem.0[j] = self.target;
                    self.x.0[j] = 0;
                }
            }
            HDR0 => {
                if self.ib_full & bit != 0 {
                    let b = self.ib.0[j] as u8;
                    self.ib_full &= !bit;
                    self.in_rem.0[j] = 0;
                    self.state[j] = HDR1;
                    self.q[j] = b & 15;
                    self.hdr3 = self.hdr3 & !bit | u32::from(b >> 5 & 1) << j;
                    self.flush = self.flush & !bit | u32::from(b >> 4 & 1) << j;
                    let e = (i32::from(self.ab[j]) - i32::from(b >> 6)) & 15;
                    self.nfrags[j] += 1;
                    if e > 8 {
                        return None;
                    }
                    self.eab[j] = e as u8;
                }
            }
            HDR1 => {
                if self.ib_full & bit != 0 {
                    self.ib_full &= !bit;
                    self.set_model(j, self.eab[j], self.q[j]);
                    let b = self.ib.0[j];
                    if self.hdr3 & bit != 0 {
                        self.in_rem.0[j] = b;
                        self.state[j] = HDR2;
                    } else {
                        self.in_rem.0[j] = b + 1;
                        self.state[j] = PROC;
                        self.in_proc |= bit;
                    }
                }
            }
            _ => {
                if self.ib_full & bit != 0 {
                    self.ib_full &= !bit;
                    self.in_rem.0[j] = (self.ib.0[j] << 8 | self.in_rem.0[j] & 0xff) + 257;
                    self.state[j] = PROC;
                    self.in_proc |= bit;
                }
            }
        }
        self.state_sum = self.state_sum - u32::from(old) + u32::from(self.state[j]);
        if self.done & bit != 0 && self.full & bit == 0 {
            self.pending &= !bit;
        }
        self.needs |= u32::from(self.need_byte(j)) << j;
        Some(())
    }

    /// [`Lanes::step_one`] for each lane in `lanes`, with `out_rem` rebuilt
    /// first: a running lane has decoded `row` symbols, one more if its slot
    /// holds one, and one more if it is full.
    #[cold]
    #[inline(never)]
    fn step_lanes(&mut self, mut lanes: u32, row: u32, slots: u32) -> Option<()> {
        for j in 0..self.lanes {
            self.out_rem.0[j] = self
                .target
                .wrapping_sub(row + (slots >> j & 1) + (self.full >> j & 1));
        }
        while lanes != 0 {
            let j = lanes.trailing_zeros() as usize;
            lanes &= lanes - 1;
            self.step_one(j)?;
        }
        Some(())
    }
}

/// What the feed and the vector step change every clock, in registers, a u16
/// a lane (the state as two halves); lanes in `wide` have more bytes left in
/// the fragment than a u16 holds, and step one at a time.
struct Hot {
    xh: __m256i,
    xl: __m256i,
    ib: __m256i,
    in_rem: __m256i,
    out: __m256i,
    nbytes: [__m256i; 2],
    wide: u32,
    ib_full: u32,
    needs: u32,
    full: u32,
    in_proc: u32,
    in_drain: u32,
    pending: u32,
    state_sum: u32,
}

/// # Safety
///
/// The CPU must have AVX2, as for the other functions below with no
/// `target_feature`: they are inlined into one that has it.
#[inline(always)]
unsafe fn load2(v: &V32) -> [__m256i; 2] {
    // SAFETY: V32 is 16 aligned u32, two vectors.
    unsafe {
        [
            _mm256_load_si256(v.0.as_ptr().cast()),
            _mm256_load_si256(v.0.as_ptr().add(8).cast()),
        ]
    }
}

#[inline(always)]
unsafe fn store2(v: &mut V32, a: [__m256i; 2]) {
    // SAFETY: as for `load2`.
    unsafe {
        _mm256_store_si256(v.0.as_mut_ptr().cast(), a[0]);
        _mm256_store_si256(v.0.as_mut_ptr().add(8).cast(), a[1]);
    }
}

#[inline(always)]
unsafe fn load16(v: &V16) -> __m256i {
    // SAFETY: V16 is 16 aligned u16, one vector.
    unsafe { _mm256_load_si256(v.0.as_ptr().cast()) }
}

impl Hot {
    #[inline(always)]
    unsafe fn load(s: &Lanes) -> Hot {
        let mut v = [V16([0; 16]); 5];
        let mut wide = 0;
        for j in 0..MAX_LANES {
            v[0].0[j] = (s.x.0[j] >> 16) as u16;
            v[1].0[j] = s.x.0[j] as u16;
            v[2].0[j] = s.ib.0[j] as u16;
            v[3].0[j] = s.in_rem.0[j].min(0xffff) as u16;
            v[4].0[j] = s.out.0[j] as u16;
            wide |= u32::from(s.in_rem.0[j] > 0xffff) << j;
        }
        // SAFETY: as for `load16`.
        unsafe {
            Hot {
                xh: load16(&v[0]),
                xl: load16(&v[1]),
                ib: load16(&v[2]),
                in_rem: load16(&v[3]),
                out: load16(&v[4]),
                nbytes: load2(&s.nbytes),
                wide,
                ib_full: s.ib_full,
                needs: s.needs,
                full: s.full,
                in_proc: s.in_proc,
                in_drain: s.in_drain,
                pending: s.pending,
                state_sum: s.state_sum,
            }
        }
    }

    #[inline(always)]
    unsafe fn store(&self, s: &mut Lanes) {
        let mut v = [V16([0; 16]); 5];
        // SAFETY: as for `load16`.
        unsafe {
            for (v, a) in v
                .iter_mut()
                .zip([self.xh, self.xl, self.ib, self.in_rem, self.out])
            {
                _mm256_store_si256(v.0.as_mut_ptr().cast(), a);
            }
            store2(&mut s.nbytes, self.nbytes);
        }
        for j in 0..MAX_LANES {
            s.x.0[j] = u32::from(v[0].0[j]) << 16 | u32::from(v[1].0[j]);
            s.ib.0[j] = v[2].0[j].into();
            if self.wide >> j & 1 == 0 {
                s.in_rem.0[j] = v[3].0[j].into();
            }
            s.out.0[j] = v[4].0[j].into();
        }
        s.ib_full = self.ib_full;
        s.needs = self.needs;
        s.full = self.full;
        s.in_proc = self.in_proc;
        s.in_drain = self.in_drain;
        s.pending = self.pending;
        s.state_sum = self.state_sum;
    }

    /// Phase 1 of every lane in `run` at once, all of them in PROC or DRAIN
    /// with symbols left to decode, except the lanes that would end their
    /// fragment or decode slot 0: those are left as they were, and returned.
    /// `NINE` if a lane may have a ninth segment (an alphabet of 512).
    #[inline(always)]
    unsafe fn step_vector<const NINE: bool>(&mut self, s: &Lanes, run: u32) -> u32 {
        // SAFETY: the caller has AVX2; the tables are V16.
        unsafe {
            let zero = _mm256_setzero_si256();
            let one = _mm256_set1_epi16(1);
            let act = expand16(run);
            let proc_ = expand16(self.in_proc);
            let (xh, xl) = (self.xh, self.xl);
            let low = _mm256_cmpeq_epi16(_mm256_srli_epi16::<8>(xh), zero);
            let mut take = _mm256_and_si256(_mm256_and_si256(act, proc_), low);
            let rh = _mm256_or_si256(_mm256_slli_epi16::<8>(xh), _mm256_srli_epi16::<8>(xl));
            let rl = _mm256_or_si256(_mm256_slli_epi16::<8>(xl), self.ib);
            let mut xh1 = _mm256_blendv_epi8(xh, rh, take);
            let mut xl1 = _mm256_blendv_epi8(xl, rl, take);
            let mut in_rem = _mm256_add_epi16(self.in_rem, take);
            // x <= L: the high half below 256, or 256 with nothing in the low half.
            let le = _mm256_cmpeq_epi16(
                _mm256_subs_epu16(
                    _mm256_or_si256(xh1, _mm256_min_epu16(xl1, one)),
                    _mm256_set1_epi16(256),
                ),
                zero,
            );
            let mut dec = _mm256_andnot_si256(le, act);
            let proc_end = _mm256_and_si256(proc_, _mm256_cmpeq_epi16(in_rem, zero));
            let drain_end = _mm256_and_si256(_mm256_andnot_si256(proc_, act), le);
            let slot0 = _mm256_and_si256(dec, _mm256_cmpeq_epi16(xl1, zero));
            let bad = _mm256_or_si256(_mm256_or_si256(proc_end, drain_end), slot0);
            let mut bad_lanes = 0;
            if _mm256_testz_si256(bad, bad) == 0 {
                take = _mm256_andnot_si256(bad, take);
                dec = _mm256_andnot_si256(bad, dec);
                xh1 = _mm256_blendv_epi8(xh, rh, take);
                xl1 = _mm256_blendv_epi8(xl, rl, take);
                in_rem = _mm256_add_epi16(self.in_rem, take);
                bad_lanes = movemask16(bad, bad).0;
            }

            let slotx = _mm256_xor_si256(xl1, _mm256_set1_epi16(i16::MIN));
            let mut lo = _mm256_set1_epi16(i16::MIN);
            let mut f = load16(&s.freqs[0]);
            let mut m = load16(&s.magic[0]);
            let mut seg = zero;
            for k in 0..if NINE { SEGMENTS - 1 } else { SEGMENTS - 2 } {
                let start = load16(&s.starts[k]);
                let below = _mm256_cmpgt_epi16(slotx, start);
                lo = _mm256_blendv_epi8(lo, start, below);
                f = _mm256_blendv_epi8(f, load16(&s.freqs[k + 1]), below);
                m = _mm256_blendv_epi8(m, load16(&s.magic[k + 1]), below);
                seg = _mm256_sub_epi16(seg, below);
            }
            let off = _mm256_sub_epi16(_mm256_sub_epi16(slotx, lo), one);
            let q = _mm256_mulhi_epu16(off, m);
            let r = _mm256_sub_epi16(off, _mm256_mullo_epi16(q, f));
            let short = _mm256_cmpeq_epi16(_mm256_max_epu16(r, f), r);
            let q = _mm256_sub_epi16(q, short);
            let r = _mm256_sub_epi16(r, _mm256_and_si256(f, short));
            let bases = _mm256_setr_epi8(
                0, 1, 2, 4, 8, 16, 32, 64, -128, 0, 0, 0, 0, 0, 0, 0, 0, 1, 2, 4, 8, 16, 32, 64,
                -128, 0, 0, 0, 0, 0, 0, 0,
            );
            let mut sym = _mm256_add_epi16(_mm256_shuffle_epi8(bases, seg), q);
            if NINE {
                let nine = _mm256_cmpeq_epi16(seg, _mm256_set1_epi16(9));
                sym = _mm256_add_epi16(sym, _mm256_and_si256(nine, _mm256_set1_epi16(256)));
            }
            let nxl = _mm256_add_epi16(_mm256_mullo_epi16(xh1, f), r);
            let no_carry = _mm256_cmpeq_epi16(_mm256_max_epu16(nxl, r), nxl);
            let nxh = _mm256_add_epi16(_mm256_mulhi_epu16(xh1, f), _mm256_add_epi16(no_carry, one));
            self.out = _mm256_blendv_epi8(self.out, sym, dec);
            self.xh = _mm256_blendv_epi8(xh1, nxh, dec);
            self.xl = _mm256_blendv_epi8(xl1, nxl, dec);
            self.in_rem = in_rem;
            let (took, decoded) = movemask16(take, dec);
            self.ib_full &= !took;
            self.needs |= took;
            self.full |= decoded;
            bad_lanes
        }
    }
}

/// Rows `first..first + 8` of the lanes from `rows`, the symbols of a release each.
#[inline]
#[target_feature(enable = "avx2")]
fn transpose_into(
    rows: &[__m256i; 8],
    symbols: &mut [u16],
    target: usize,
    lanes: usize,
    first: usize,
) {
    let r = rows;
    let a = [
        _mm256_unpacklo_epi16(r[0], r[1]),
        _mm256_unpackhi_epi16(r[0], r[1]),
        _mm256_unpacklo_epi16(r[2], r[3]),
        _mm256_unpackhi_epi16(r[2], r[3]),
        _mm256_unpacklo_epi16(r[4], r[5]),
        _mm256_unpackhi_epi16(r[4], r[5]),
        _mm256_unpacklo_epi16(r[6], r[7]),
        _mm256_unpackhi_epi16(r[6], r[7]),
    ];
    let b = [
        _mm256_unpacklo_epi32(a[0], a[2]),
        _mm256_unpackhi_epi32(a[0], a[2]),
        _mm256_unpacklo_epi32(a[1], a[3]),
        _mm256_unpackhi_epi32(a[1], a[3]),
        _mm256_unpacklo_epi32(a[4], a[6]),
        _mm256_unpackhi_epi32(a[4], a[6]),
        _mm256_unpacklo_epi32(a[5], a[7]),
        _mm256_unpackhi_epi32(a[5], a[7]),
    ];
    // Lane k's 8 symbols in the low half of column k, lane k + 8's in the high half.
    let columns = [
        _mm256_unpacklo_epi64(b[0], b[4]),
        _mm256_unpackhi_epi64(b[0], b[4]),
        _mm256_unpacklo_epi64(b[1], b[5]),
        _mm256_unpackhi_epi64(b[1], b[5]),
        _mm256_unpacklo_epi64(b[2], b[6]),
        _mm256_unpackhi_epi64(b[2], b[6]),
        _mm256_unpacklo_epi64(b[3], b[7]),
        _mm256_unpackhi_epi64(b[3], b[7]),
    ];
    assert!(first + 8 <= target && lanes <= MAX_LANES && symbols.len() >= lanes * target);
    for (k, c) in columns.into_iter().enumerate() {
        // SAFETY: the assert keeps both stores inside `symbols`.
        unsafe {
            if k < lanes {
                _mm_storeu_si128(
                    symbols.as_mut_ptr().add(k * target + first).cast(),
                    _mm256_castsi256_si128(c),
                );
            }
            if k + 8 < lanes {
                _mm_storeu_si128(
                    symbols.as_mut_ptr().add((k + 8) * target + first).cast(),
                    _mm256_extracti128_si256::<1>(c),
                );
            }
        }
    }
}

/// [`super::decode_lanes_fast`]'s output for valid input, `None` for anything
/// else.
///
/// # Safety
///
/// The CPU must have the features [`available`] checks.
#[target_feature(enable = "avx2,bmi1,popcnt,lzcnt")]
pub unsafe fn decode(data: &[u8], alphabet_bits: &[u8], target: usize) -> Option<LaneOutput> {
    let n = alphabet_bits.len();
    if n == 0 || n > MAX_LANES || target == 0 || target > u32::MAX as usize / 2 {
        return None;
    }
    let mut symbols = Vec::new();
    symbols.try_reserve_exact(n.checked_mul(target)?).ok()?;
    symbols.resize(n * target, 0u16);
    let mut s = Lanes::new(alphabet_bits, target as u32);
    let (consumed, cycles) = run::<LANES>(&mut s, data, &mut symbols, &mut [])?;
    let stats = (0..n)
        .map(|j| LaneStats {
            bytes: s.nbytes.0[j],
            fragments: s.nfrags[j],
            final_state: s.final_state[j],
        })
        .collect();
    Some(LaneOutput {
        lanes: n,
        target,
        symbols,
        consumed,
        cycles,
        stats,
    })
}

/// [`super::decode_records`] for the arguments it checked, into its buffer:
/// `None` for anything [`decode`] would not return, or a symbol decoded from
/// slot 0 (the alphabet check needs those).
///
/// # Safety
///
/// The CPU must have the features [`available`] checks.
#[target_feature(enable = "avx2,bmi1,popcnt,lzcnt")]
pub unsafe fn decode_records(
    data: &[u8],
    alphabet_bits: &[u8],
    target: usize,
    per: usize,
    records: &mut [u8],
) -> Option<(usize, u64)> {
    let mut s = Lanes::new(alphabet_bits, target as u32);
    s.allow_slot0 = false;
    if per == 1 {
        run::<RECORDS1>(&mut s, data, &mut [], records)
    } else {
        run::<RECORDS2>(&mut s, data, &mut [], records)
    }
}

/// Per 8-bit mask, its lowest `k` set bits, for each `k` up to 8.
const KEEP: [[u8; 9]; 256] = {
    let mut t = [[0u8; 9]; 256];
    let mut m = 0;
    while m < 256 {
        let (mut j, mut k, mut kept) = (0, 1, 0u8);
        while j < 8 {
            if m >> j & 1 == 1 {
                kept |= 1 << j;
                t[m][k] = kept;
                k += 1;
            }
            j += 1;
        }
        while k < 9 {
            t[m][k] = kept;
            k += 1;
        }
        m += 1;
    }
    t
};

/// The clocks of [`decode`], the released rows going to `symbols` (`LANES`)
/// or to records of one or two symbols a lane.
#[target_feature(enable = "avx2,bmi1,popcnt,lzcnt")]
fn run<const OUT: u8>(
    s: &mut Lanes,
    data: &[u8],
    symbols: &mut [u16],
    records: &mut [u8],
) -> Option<(usize, u64)> {
    let n = s.lanes;
    let target = s.target as usize;
    if s.ab[..n].iter().any(|&ab| ab > 8) || data.is_empty() {
        return None;
    }
    let stride = n * usize::from(OUT);
    assert!(match OUT {
        LANES => symbols.len() == n * target,
        _ => records.len() >= target / usize::from(OUT) * stride + RECORD_SLACK,
    });
    let len = data.len();
    let max_cycles = 64u64
        .saturating_mul(
            (n as u64)
                .saturating_mul(target as u64)
                .saturating_add(len as u64),
        )
        .saturating_add(1000);
    let (mut pos, mut slots, mut cycle, mut last_change, mut row) =
        (0usize, 0u32, 0u64, 0u64, 0usize);
    let mut cur = _mm256_setzero_si256();
    let mut rows = [_mm256_setzero_si256(); 8];
    let mut first = _mm_setzero_si128();
    // SAFETY: this function has the features `Hot` needs.
    let mut h = unsafe { Hot::load(s) };
    loop {
        if cycle >= max_cycles {
            return None;
        }
        // Phase 0: the low lanes win the feeder; unserved requests and
        // occupied slots hold a lane for the clock.
        let pos_before = pos;
        let blocked = h.full & slots;
        let requests = h.needs & !blocked;
        let avail = (len - pos).min(FEED_WINDOW);
        let (req_low, req_high) = ((requests & 0xff) as usize, (requests >> 8 & 0xff) as usize);
        let below_high = req_low.count_ones() as usize;
        let low = KEEP[req_low][avail];
        let high = KEEP[req_high][avail.saturating_sub(below_high)];
        let fed = u32::from(low) | u32::from(high) << 8;
        if fed != 0 {
            let bytes = match data.get(pos..pos + 8) {
                Some(b) => u64::from_le_bytes(b.try_into().unwrap()),
                None => {
                    let mut tail = [0u8; 8];
                    tail[..len - pos].copy_from_slice(&data[pos..]);
                    u64::from_le_bytes(tail)
                }
            };
            // A fed lane takes the byte at its rank among the requests, which
            // `fed` keeps the lowest of; the high byte of each u16 index is
            // 0x80, which reads zero.
            let index = _mm256_or_si256(
                _mm256_cvtepu8_epi16(_mm_set_epi64x(
                    u64::from_le_bytes(PREFIX[req_high])
                        .wrapping_add(0x0101_0101_0101_0101 * below_high as u64)
                        as i64,
                    u64::from_le_bytes(PREFIX[req_low]) as i64,
                )),
                _mm256_set1_epi16(i16::MIN),
            );
            let new = _mm256_shuffle_epi8(_mm256_set1_epi64x(bytes as i64), index);
            h.ib = _mm256_blendv_epi8(h.ib, new, expand16(fed));
            if OUT == LANES {
                for (k, nbytes) in h.nbytes.iter_mut().enumerate() {
                    *nbytes = _mm256_sub_epi32(*nbytes, expand(fed, k));
                }
            }
            h.ib_full |= fed;
            pos += fed.count_ones() as usize;
        }
        let stalled = blocked | (requests & !fed);
        let pushes = h.full & !stalled;
        if pushes != 0 {
            slots |= pushes;
            cur = _mm256_blendv_epi8(cur, h.out, expand16(pushes));
        }
        h.needs &= stalled;
        h.full &= stalled;

        // Phase 1. A lane whose slot holds its last symbol has none to decode.
        let state_before = h.state_sum;
        let run = h.pending & !stalled;
        let exhausted = match target - row {
            0 => !0,
            1 => slots,
            _ => 0,
        };
        let vector = run & (h.in_proc | h.in_drain) & !exhausted & !h.wide;
        let mut scalar = run & !vector;
        if vector != 0 {
            scalar |= unsafe {
                if OUT == LANES {
                    h.step_vector::<true>(s, vector)
                } else {
                    h.step_vector::<false>(s, vector)
                }
            };
        }
        if scalar != 0 {
            unsafe { h.store(s) };
            s.step_lanes(scalar, row as u32, slots)?;
            h = unsafe { Hot::load(s) };
        }
        if slots & h.pending == h.pending {
            if slots != 0 {
                if row == target {
                    return None;
                }
                if OUT == LANES {
                    rows[row & 7] = cur;
                    if row & 7 == 7 {
                        transpose_into(&rows, symbols, target, n, row - 7);
                    }
                } else {
                    let bytes = _mm256_castsi256_si128(_mm256_permute4x64_epi64::<0b11_01_10_00>(
                        _mm256_packus_epi16(cur, cur),
                    ));
                    // SAFETY: the stores end within `RECORD_SLACK` past the last record.
                    unsafe {
                        if OUT == RECORDS1 {
                            _mm_storeu_si128(records.as_mut_ptr().add(row * stride).cast(), bytes);
                        } else if row & 1 == 0 {
                            first = bytes;
                        } else {
                            let at = records.as_mut_ptr().add(row / 2 * stride);
                            _mm_storeu_si128(at.cast(), _mm_unpacklo_epi8(first, bytes));
                            _mm_storeu_si128(at.add(16).cast(), _mm_unpackhi_epi8(first, bytes));
                        }
                    }
                }
                row += 1;
            }
            slots = 0;
        }
        cycle += 1;
        if h.pending == 0 {
            break;
        }
        if cycle == 1 || pos != pos_before || pushes != 0 || h.state_sum != state_before {
            last_change = cycle;
        } else if cycle - last_change > 64 {
            return None;
        }
    }
    unsafe { h.store(s) };
    if row != target || s.final_state[..n].iter().any(|&x| !is_legal_end_state(x)) {
        return None;
    }
    if OUT == LANES {
        for k in target & !7..target {
            let mut row = [0u16; MAX_LANES];
            // SAFETY: 16 u16 fill one vector.
            unsafe { _mm256_storeu_si256(row.as_mut_ptr().cast(), rows[k & 7]) };
            for (lane, &sym) in row[..n].iter().enumerate() {
                symbols[lane * target + k] = sym;
            }
        }
    }
    Some((pos, cycle))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn segment_search_matches_the_decode_table_for_every_slot() {
        let vector = available();
        for eab in 0..9u8 {
            for q in 0..16u8 {
                let table = model(eab, q).decode_table();
                let seg = segments(eab, q);
                for slot in 0..=u16::MAX {
                    let (sym, f, cf) = table.entry(slot);
                    assert_eq!(
                        seg.entry(slot),
                        (sym.into(), f, cf),
                        "model {eab}/{q}, slot {slot}"
                    );
                }
                if !vector {
                    continue;
                }
                // Sixteen DRAIN lanes, one slot each; slot 0 is left to the scalar step.
                for first in (16..=0x10000u32).step_by(16) {
                    let mut s = Lanes::new(&[8; 16], 2);
                    for j in 0..16 {
                        s.set_model(j, eab, q);
                        s.x.0[j] = 0x0123_0000 | (first - 16 + j as u32);
                    }
                    s.in_drain = 0xffff;
                    // SAFETY: `available` said yes.
                    unsafe {
                        let mut h = Hot::load(&s);
                        assert_eq!(h.step_vector::<true>(&s, 0xffff), u32::from(first == 16));
                        h.store(&mut s);
                    }
                    for j in usize::from(first == 16)..16 {
                        let slot = first - 16 + j as u32;
                        let (sym, f, cf) = table.entry(slot as u16);
                        assert_eq!(s.out.0[j], u32::from(sym), "model {eab}/{q}, slot {slot}");
                        assert_eq!(
                            s.x.0[j],
                            f * 0x0123 + slot - cf,
                            "model {eab}/{q}, slot {slot}"
                        );
                    }
                }
            }
        }
    }
}
