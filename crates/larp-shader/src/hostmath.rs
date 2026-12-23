//! The host's floating-point mode, measured instead of assumed: `f32` FTZ,
//! denormal inputs and outputs, NaN, and `f16` rounding.
//!
//! The console (RDNA2) flushes `f32` denormals on some paths and keeps them on
//! others, and our lowering encodes each case explicitly. What the *host*
//! driver does under the emitted DXIL is only assumed in comments, e.g.
//! `emit/lower.rs:8346` ("MODE is not modelled") and `emit/f16native.rs:1-20`.
//! This module records it instead. The 30 named cases are PengVIn's
//! (`pengvin-shader/src/spirv/ftz_probe.rs:6-27,29-60`), as is the
//! readback checker shape (`pengvin-vk/src/vk/ftz_probe.rs:49-76`).
//!
//! [`run`] evaluates the cases on the CPU twice: in IEEE mode (denormals kept)
//! and in an FTZ model (denormal inputs and outputs flushed to signed zero, and
//! an exact result flushed before it is rounded, which is what makes
//! `mul(1-2^-24, min_norm)` zero). The IEEE column is what the Rust host
//! computes; the FTZ column is the hardware-FTZ answer the console expects, and
//! [`ftz_probe_failures`] is what a GPU readback is checked with.
//!
//! The GPU half is not dispatched here: `larp-shader` has no D3D12 dispatch of
//! its own, and the driver's answer is only meaningful on the running game's
//! device. [`PROBE_HLSL`] is the same probe as a 1-invocation compute shader for
//! that run to compile (preserving denormals) and dispatch; the deliverable
//! records what its readback must show.

/// The probe's input words, the same 17 bit patterns as PengVIn's
/// (`pengvin-shader/src/spirv/ftz_probe.rs:6-24`). They arrive from a buffer,
/// not as literals, so the driver cannot constant-fold the arithmetic.
pub const FTZ_PROBE_INPUTS: [u32; 17] = [
    0x0000_0001, //  0: +denorm (smallest positive subnormal)
    0x8000_0001, //  1: -denorm (smallest negative subnormal)
    0x007f_ffff, //  2: +max_denorm (largest positive subnormal)
    0x0080_0000, //  3: +min_norm (2^-126)
    0x8080_0000, //  4: -min_norm (-2^-126)
    0x0080_0001, //  5: +min_norm + 1 ulp
    0x0000_0000, //  6: +0.0
    0x8000_0000, //  7: -0.0
    0x3f80_0000, //  8: +1.0
    0x3f00_0000, //  9: +0.5
    0x7f80_0000, // 10: +Inf
    0x7f00_0000, // 11: 2^127
    0x7e96_7699, // 12: 1e38
    0xc2fe_0000, // 13: -127.0
    0x0000_0001, // 14: dynamic uniform bool flag (non-zero -> true)
    0x3f7f_ffff, // 15: +1.0 - 2^-24 (pre-rounding underflow boundary with min_norm)
    0xbf7f_ffff, // 16: -(1.0 - 2^-24)
];

/// One output word per case, stored after [`FTZ_PROBE_INPUTS`].
pub const FTZ_PROBE_OUTPUTS: usize = 30;

/// The 30 cases by name, in output order (`pengvin-shader/src/spirv/ftz_probe.rs:29-60`).
pub const CASE_NAMES: [&str; FTZ_PROBE_OUTPUTS] = [
    "add(+denorm, +0.0) == +0.0",
    "add(-denorm, -0.0) == -0.0",
    "add(+max_denorm, +max_denorm) == +0.0",
    "sub(min_norm+1ulp, min_norm) == +0.0",
    "mul(+denorm, dyn +1.0) == +0.0",
    "mul(-denorm, dyn +1.0) == -0.0",
    "mul(+denorm, +Inf) is NaN",
    "mul(min_norm, 0.5) == +0.0",
    "mul(-min_norm, 0.5) == -0.0",
    "fma(+denorm, 1e38, +0.0) == +0.0",
    "fma(min_norm, 0.5, +0.0) == +0.0",
    "fma(min_norm, 0.5, min_norm) == 1.5*min_norm",
    "mad(min_norm, 0.5, min_norm) == min_norm",
    "eq(+denorm, +0.0) == 1",
    "gt(+denorm, +0.0) == 0",
    "lt(-denorm, +0.0) == 0",
    "eq(+denorm, -denorm) == 1",
    "sqrt(+denorm) == +0.0",
    "rsq(+denorm) == +Inf",
    "div(+1.0, +max_denorm) == +Inf",
    "div(+1.0, 2^127) == +0.0",
    "exp2(-127.0) == +0.0",
    "ldexp(min_norm, -1) == +0.0",
    "ldexp(+max_denorm, 10) == +0.0",
    "mul(+denorm, select(u, lit +1.0, lit +2.0)) == +0.0",
    "add(+denorm, select(u, lit +0.0, lit +2.0)) == +0.0",
    "mul(1-2^-24, min_norm) == +0.0 (pre-rounding FTZ)",
    "mul(-(1-2^-24), min_norm) == -0.0 (pre-rounding FTZ)",
    "fma(1-2^-24, min_norm, +0.0) == +0.0 (pre-rounding FTZ)",
    "mad(1-2^-24, min_norm, min_norm) == min_norm (pre-rounding FTZ)",
];

/// What a case must return under hardware FTZ. Most are exact bits; a NaN is
/// matched by class, because its payload and sign are not part of the probe.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Expect {
    Bits(u32),
    Nan,
}

impl Expect {
    /// Whether `got` is this expectation (`Expect::Nan`: any NaN, either sign).
    pub fn matches(self, got: u32) -> bool {
        match self {
            Expect::Bits(want) => got == want,
            Expect::Nan => got & 0x7fff_ffff > 0x7f80_0000,
        }
    }
}

/// The hardware-FTZ answer of each case (`pengvin-shader/src/spirv/ftz_probe.rs:227-258`).
pub const EXPECTED: [Expect; FTZ_PROBE_OUTPUTS] = [
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x8000_0000),
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x8000_0000),
    Expect::Nan,
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x8000_0000),
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x00c0_0000),
    Expect::Bits(0x0080_0000),
    Expect::Bits(1),
    Expect::Bits(0),
    Expect::Bits(0),
    Expect::Bits(1),
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x7f80_0000),
    Expect::Bits(0x7f80_0000),
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x8000_0000),
    Expect::Bits(0x0000_0000),
    Expect::Bits(0x0080_0000),
];

/// One case's answer in both modes, and its `f16` narrowing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Case {
    pub name: &'static str,
    /// The result with denormals kept (the Rust host's IEEE arithmetic).
    pub ieee: u32,
    /// The result under the FTZ model (what the console/hardware-FTZ driver gives).
    pub ftz: u32,
    /// `f16` of [`Self::ieee`], round to nearest even (see [`f32_to_f16_rne`]).
    pub half_ieee: u16,
    /// `f16` of [`Self::ftz`].
    pub half_ftz: u16,
}

/// All 30 cases, in output order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Report {
    pub cases: [Case; FTZ_PROBE_OUTPUTS],
}

/// Runs the probe on the CPU in IEEE and FTZ mode.
pub fn run() -> Report {
    let ieee = evaluate(&Maths { ftz: false });
    let ftz = evaluate(&Maths { ftz: true });
    Report {
        cases: std::array::from_fn(|i| Case {
            name: CASE_NAMES[i],
            ieee: ieee[i],
            ftz: ftz[i],
            half_ieee: f32_to_f16_rne(ieee[i]),
            half_ftz: f32_to_f16_rne(ftz[i]),
        }),
    }
}

/// The cases a readback word slice fails, by name and value: the shape of
/// `pengvin-shader/src/spirv/ftz_probe.rs:223-266`.
pub fn ftz_probe_failures(outputs: &[u32]) -> Vec<(&'static str, u32)> {
    if outputs.len() < FTZ_PROBE_OUTPUTS {
        return vec![("truncated probe output", outputs.len() as u32)];
    }
    let mut bad = Vec::new();
    for (i, expect) in EXPECTED.iter().enumerate() {
        if !expect.matches(outputs[i]) {
            bad.push((CASE_NAMES[i], outputs[i]));
        }
    }
    bad
}

/// `f32` bits to `f16` bits, round to nearest even: exactly what
/// `emit/lower.rs:5933-5991` (`f16_short`) and `:5999` (`f16_emulated`) say the
/// translator implements. A NaN keeps the top of its payload, quieted; an
/// `f32` denormal is zero; an overflow is infinity.
pub fn f32_to_f16_rne(bits: u32) -> u16 {
    let sign = ((bits >> 16) & 0x8000) as u16;
    let a = bits & 0x7fff_ffff;
    if a > 0x7f80_0000 {
        // NaN: the top of the payload, quieted (as RDNA2 converts).
        return sign | 0x7e00 | ((a >> 13) & 0x3ff) as u16;
    }
    if a >= 0x4780_0000 {
        return sign | 0x7c00;
    }
    if a >= 0x3880_0000 {
        // A normal half: rebase the exponent and round the 13 dropped bits.
        let exp = ((a >> 23) & 0xff) - 127 + 15;
        let mant = a & 0x007f_ffff;
        let mut m = mant >> 13;
        let rem = mant & 0x1fff;
        if rem > 0x1000 || (rem == 0x1000 && m & 1 == 1) {
            m += 1;
        }
        let v = (exp << 10) + m;
        return sign | if v >= 0x7c00 { 0x7c00 } else { v as u16 };
    }
    let e = (a >> 23) & 0xff;
    if e == 0 {
        // An f32 denormal reads as zero: it rounds to a zero either way.
        return sign;
    }
    // A half subnormal: value = mant * 2^(e-150), in units of 2^-24.
    let mant = (a & 0x007f_ffff) | 0x0080_0000;
    let shift = 126 - e;
    if shift >= 32 {
        return sign;
    }
    let mut q = mant >> shift;
    let rem = mant & ((1 << shift) - 1);
    let halfway = 1 << (shift - 1);
    if rem > halfway || (rem == halfway && q & 1 == 1) {
        q += 1;
    }
    sign | q as u16
}

/// The two arithmetic modes of [`run`].
struct Maths {
    /// Flush denormal inputs and outputs, and an exact result before rounding.
    ftz: bool,
}

impl Maths {
    /// Flush a denormal to a signed zero, or keep `x`.
    fn keep(&self, x: f32) -> f32 {
        if self.ftz {
            flush(x)
        } else {
            x
        }
    }

    fn add(&self, a: f32, b: f32) -> f32 {
        let (a, b) = (self.keep(a), self.keep(b));
        let exact = f64::from(a) + f64::from(b);
        if self.ftz && subnormal(exact) {
            return signed_zero(exact);
        }
        self.keep(a + b)
    }

    fn sub(&self, a: f32, b: f32) -> f32 {
        self.add(a, -b)
    }

    fn mul(&self, a: f32, b: f32) -> f32 {
        let (a, b) = (self.keep(a), self.keep(b));
        // A product is exact in f64, so the pre-rounding flush is exact.
        let exact = f64::from(a) * f64::from(b);
        if self.ftz && subnormal(exact) {
            return signed_zero(exact);
        }
        self.keep(a * b)
    }

    fn fma(&self, a: f32, b: f32, c: f32) -> f32 {
        let (a, b, c) = (self.keep(a), self.keep(b), self.keep(c));
        let exact = f64::from(a) * f64::from(b) + f64::from(c);
        if self.ftz && subnormal(exact) {
            return signed_zero(exact);
        }
        self.keep(a.mul_add(b, c))
    }

    /// `v_mad_f32`: a multiply then an add, each rounded (and flushed) alone.
    fn mad(&self, a: f32, b: f32, c: f32) -> f32 {
        self.add(self.mul(a, b), c)
    }

    fn sqrt(&self, x: f32) -> f32 {
        self.keep(self.keep(x).sqrt())
    }

    fn rsqrt(&self, x: f32) -> f32 {
        self.keep(1.0 / self.keep(x).sqrt())
    }

    fn div(&self, a: f32, b: f32) -> f32 {
        self.keep(self.keep(a) / self.keep(b))
    }

    fn exp2(&self, x: f32) -> f32 {
        self.keep(self.keep(x).exp2())
    }

    fn ldexp(&self, x: f32, e: i32) -> f32 {
        self.keep(scale_pow2(self.keep(x), e))
    }

    fn eq(&self, a: f32, b: f32) -> u32 {
        u32::from(self.keep(a) == self.keep(b))
    }

    fn gt(&self, a: f32, b: f32) -> u32 {
        u32::from(self.keep(a) > self.keep(b))
    }

    fn lt(&self, a: f32, b: f32) -> u32 {
        u32::from(self.keep(a) < self.keep(b))
    }
}

/// The 30 outputs of one mode, in [`CASE_NAMES`] order.
fn evaluate(m: &Maths) -> [u32; FTZ_PROBE_OUTPUTS] {
    let inp = |i: usize| f32::from_bits(FTZ_PROBE_INPUTS[i]);
    let p_den = inp(0);
    let n_den = inp(1);
    let max_den = inp(2);
    let p_min = inp(3);
    let n_min = inp(4);
    let min_p1 = inp(5);
    let p_zero = inp(6);
    let n_zero = inp(7);
    let p_one = inp(8);
    let half = inp(9);
    let p_inf = inp(10);
    let p_2e127 = inp(11);
    let big = inp(12);
    let n_127 = inp(13);
    let u_flag = FTZ_PROBE_INPUTS[14] != 0;
    let p_below1 = inp(15);
    let n_below1 = inp(16);

    [
        m.add(p_den, p_zero).to_bits(),
        m.add(n_den, n_zero).to_bits(),
        m.add(max_den, max_den).to_bits(),
        m.sub(min_p1, p_min).to_bits(),
        m.mul(p_den, p_one).to_bits(),
        m.mul(n_den, p_one).to_bits(),
        m.mul(p_den, p_inf).to_bits(),
        m.mul(p_min, half).to_bits(),
        m.mul(n_min, half).to_bits(),
        m.fma(p_den, big, p_zero).to_bits(),
        m.fma(p_min, half, p_zero).to_bits(),
        m.fma(p_min, half, p_min).to_bits(),
        m.mad(p_min, half, p_min).to_bits(),
        m.eq(p_den, p_zero),
        m.gt(p_den, p_zero),
        m.lt(n_den, p_zero),
        m.eq(p_den, n_den),
        m.sqrt(p_den).to_bits(),
        m.rsqrt(p_den).to_bits(),
        m.div(p_one, max_den).to_bits(),
        m.div(p_one, p_2e127).to_bits(),
        m.exp2(n_127).to_bits(),
        m.ldexp(p_min, -1).to_bits(),
        m.ldexp(max_den, 10).to_bits(),
        m.mul(p_den, if u_flag { 1.0 } else { 2.0 }).to_bits(),
        m.add(p_den, if u_flag { 0.0 } else { 2.0 }).to_bits(),
        m.mul(p_below1, p_min).to_bits(),
        m.mul(n_below1, p_min).to_bits(),
        m.fma(p_below1, p_min, p_zero).to_bits(),
        m.mad(p_below1, p_min, p_min).to_bits(),
    ]
}

/// A denormal or zero f32 to a signed zero, `x` otherwise.
fn flush(x: f32) -> f32 {
    if x.is_subnormal() {
        f32::from_bits(x.to_bits() & 0x8000_0000)
    } else {
        x
    }
}

/// Whether the exact value `x` is a nonzero denormal `f32`.
fn subnormal(x: f64) -> bool {
    x != 0.0 && x.abs() < f64::from(f32::MIN_POSITIVE)
}

fn signed_zero(x: f64) -> f32 {
    if x.is_sign_negative() {
        -0.0
    } else {
        0.0
    }
}

/// `x * 2^e`, exact here: the integer powers of two are exact in f64 and every
/// f32 scaled by them is exact in f64, so the one rounding is to f32.
fn scale_pow2(x: f32, e: i32) -> f32 {
    assert!((-1022..=1023).contains(&e));
    let factor = f64::from_bits(((e + 1023) as u64) << 52);
    (f64::from(x) * factor) as f32
}

/// The in-game half: the same 30 cases as a 1-invocation compute shader over a
/// single `RWStructuredBuffer<uint>` laid out as [`FTZ_PROBE_INPUTS`] followed
/// by the 30 outputs. Compile it with denormals preserved (`dxc -denorm
/// preserve`) and once with `-denorm ftz`; the readback is checked with
/// [`ftz_probe_failures`]. Its tie cases for `f32tof16` record whether the
/// driver rounds to nearest even (our software emulation's rule) or truncates.
pub const PROBE_HLSL: &str = r#"
RWStructuredBuffer<uint> g_probe : register(u0);

[numthreads(1, 1, 1)]
void main() {
    float p_den = asfloat(g_probe[0]);
    float n_den = asfloat(g_probe[1]);
    float max_den = asfloat(g_probe[2]);
    float p_min = asfloat(g_probe[3]);
    float n_min = asfloat(g_probe[4]);
    float min_p1 = asfloat(g_probe[5]);
    float p_zero = asfloat(g_probe[6]);
    float n_zero = asfloat(g_probe[7]);
    float p_one = asfloat(g_probe[8]);
    float half = asfloat(g_probe[9]);
    float p_inf = asfloat(g_probe[10]);
    float p_2e127 = asfloat(g_probe[11]);
    float big = asfloat(g_probe[12]);
    float n_127 = asfloat(g_probe[13]);
    bool u_flag = g_probe[14] != 0;
    float p_below1 = asfloat(g_probe[15]);
    float n_below1 = asfloat(g_probe[16]);

    uint o = 17;
    g_probe[o++] = asuint(p_den + p_zero);
    g_probe[o++] = asuint(n_den + n_zero);
    g_probe[o++] = asuint(max_den + max_den);
    g_probe[o++] = asuint(min_p1 - p_min);
    g_probe[o++] = asuint(p_den * p_one);
    g_probe[o++] = asuint(n_den * p_one);
    g_probe[o++] = asuint(p_den * p_inf);
    g_probe[o++] = asuint(p_min * half);
    g_probe[o++] = asuint(n_min * half);
    g_probe[o++] = asuint(mad(p_den, big, p_zero));
    g_probe[o++] = asuint(mad(p_min, half, p_zero));
    g_probe[o++] = asuint(mad(p_min, half, p_min));
    g_probe[o++] = asuint(p_min * half + p_min);
    g_probe[o++] = p_den == p_zero ? 1 : 0;
    g_probe[o++] = p_den > p_zero ? 1 : 0;
    g_probe[o++] = n_den < p_zero ? 1 : 0;
    g_probe[o++] = p_den == n_den ? 1 : 0;
    g_probe[o++] = asuint(sqrt(p_den));
    g_probe[o++] = asuint(rsqrt(p_den));
    g_probe[o++] = asuint(p_one / max_den);
    g_probe[o++] = asuint(p_one / p_2e127);
    g_probe[o++] = asuint(exp2(n_127));
    g_probe[o++] = asuint(ldexp(p_min, -1));
    g_probe[o++] = asuint(ldexp(max_den, 10));
    g_probe[o++] = asuint(p_den * (u_flag ? 1.0 : 2.0));
    g_probe[o++] = asuint(p_den + (u_flag ? 0.0 : 2.0));
    g_probe[o++] = asuint(p_below1 * p_min);
    g_probe[o++] = asuint(n_below1 * p_min);
    g_probe[o++] = asuint(mad(p_below1, p_min, p_zero));
    g_probe[o++] = asuint(p_below1 * p_min + p_min);

    // f32tof16 tie cases: 1+2^-11 (down to even), 1+3*2^-11 (up to even),
    // 2^-25 (to zero), 2^-24 (least subnormal), 65520 (to infinity).
    uint h = o;
    g_probe[h++] = f32tof16(asfloat(0x3f801000));
    g_probe[h++] = f32tof16(asfloat(0x3f803000));
    g_probe[h++] = f32tof16(asfloat(0x33000000));
    g_probe[h++] = f32tof16(asfloat(0x33800000));
    g_probe[h++] = f32tof16(asfloat(0x477ff000));
}
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardware_ftz_column_matches_all_thirty_named_cases() {
        let report = run();
        for (i, case) in report.cases.iter().enumerate() {
            assert_eq!(case.name, CASE_NAMES[i]);
            assert!(
                EXPECTED[i].matches(case.ftz),
                "case {i} `{}`: FTZ model gave {:#010x}, expected {:?}",
                case.name,
                case.ftz,
                EXPECTED[i]
            );
        }
    }

    #[test]
    fn ieee_column_preserves_denormals_that_hardware_ftz_flushes() {
        let report = run();
        // Every case whose IEEE answer is a denormal, or is lifted out of the
        // denormal range by rounding, must differ from the FTZ answer.
        for i in [
            0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 12, 17, 19, 20, 22, 23, 24, 25, 26, 27, 28, 29,
        ] {
            assert_ne!(
                report.cases[i].ieee, report.cases[i].ftz,
                "case {i} `{}` should tell IEEE from FTZ",
                report.cases[i].name
            );
        }
        // fma(min_norm, 0.5, min_norm) is normal in both modes: 1.5*min_norm.
        assert_eq!(report.cases[11].ieee, 0x00c0_0000);
        assert_eq!(report.cases[11].ftz, 0x00c0_0000);
    }

    #[test]
    fn mul_by_infinity_is_the_daz_witness() {
        let report = run();
        // A denormal is nonzero, so times infinity is infinity when kept...
        assert_eq!(report.cases[6].ieee, 0x7f80_0000);
        // ...and NaN only once it is flushed to zero first: this is the one
        // case that tells DAZ from plain FTZ.
        assert!(EXPECTED[6].matches(report.cases[6].ftz));
        assert!((report.cases[6].half_ieee & 0x7c00) == 0x7c00);
    }

    #[test]
    fn half_rounding_matches_the_translator_rules() {
        let cases: [(u32, u16); 15] = [
            (0x0000_0000, 0x0000), // +0
            (0x8000_0000, 0x8000), // -0
            (0x3f80_0000, 0x3c00), // 1.0
            (0x3f80_1000, 0x3c00), // 1+2^-11: tie, down to even
            (0x3f80_3000, 0x3c02), // 1+3*2^-11: tie, up to even
            (0x3300_0000, 0x0000), // 2^-25: tie to zero
            (0x3380_0000, 0x0001), // 2^-24: least half subnormal
            (0x0000_0001, 0x0000), // f32 denormal: zero
            (0x0080_0000, 0x0000), // min normal f32: underflows
            (0x477f_e000, 0x7bff), // max half
            (0x477f_f000, 0x7c00), // 65520: rounds to infinity
            (0x7f80_0000, 0x7c00), // +Inf
            (0xc77f_f000, 0xfc00), // -65520
            (0x7f81_2345, 0x7e09), // NaN: top payload, quieted
            (0x387f_ffff, 0x0400), // just below min normal half: rounds up
        ];
        for (bits, want) in cases {
            assert_eq!(f32_to_f16_rne(bits), want, "half of {bits:#010x}");
        }
    }

    #[test]
    fn ftz_probe_failures_accepts_hardware_ftz_and_rejects_preserving() {
        let report = run();
        let ftz: Vec<u32> = report.cases.iter().map(|c| c.ftz).collect();
        assert!(
            ftz_probe_failures(&ftz).is_empty(),
            "{:?}",
            ftz_probe_failures(&ftz)
        );
        let ieee: Vec<u32> = report.cases.iter().map(|c| c.ieee).collect();
        assert!(!ftz_probe_failures(&ieee).is_empty());
        assert_eq!(
            ftz_probe_failures(&ftz[..10]),
            vec![("truncated probe output", 10)]
        );
    }

    #[test]
    fn probe_is_deterministic() {
        assert_eq!(run(), run());
    }
}
