//! `sin`, `cos`, `tan` and `atan` as glibc computes them: a port of the IBM
//! Accurate Mathematical Library routines in glibc's
//! `sysdeps/ieee754/dbl-64` (`s_sin.c` with `branred.c`, `s_tan.c`,
//! `s_atan.c`, and their tables), unchanged from glibc 2.39 (at least)
//! through 2.43. They are not correctly rounded — about one result in
//! a thousand is an ulp from the correctly rounded one — so matching the
//! `sqlite3` CLI bit for bit means repeating their exact arithmetic.
//!
//! On x86_64 glibc picks, at run time, a build of these files compiled with
//! `-mfma -mavx2` whenever the CPU has FMA (every x86_64 CPU since 2013), and
//! GCC contracts `a*b + c` there into fused multiply-adds. Each [`fma`] below
//! stands exactly where that build (as disassembled from glibc 2.43's
//! `libm.so.6`) fuses — except where the product is exact, which makes the
//! fused and the plain expression equal — and every other operation is a
//! separately rounded IEEE operation, as in the C. `branred.c` has no FMA build and is ported without
//! any fusion. (aarch64 and other FMA-native targets compile the same sources
//! with the same contraction.)
//
// The algorithms and constants come from the GNU C Library, licensed under the
// GNU Lesser General Public License 2.1 or later; copyright (C) 2001-2026 Free
// Software Foundation, Inc. (originally written by International Business
// Machines Corp.).

use super::{abs, asd, asu, fma};

const SIGN: u64 = 1 << 63;

#[inline]
fn copysign(x: f64, y: f64) -> f64 {
    asd((asu(x) & !SIGN) | (asu(y) & SIGN))
}

/// The high 32 bits of `x` (`u.i[HIGH_HALF]` in glibc).
#[inline]
fn hi32(x: f64) -> u32 {
    (asu(x) >> 32) as u32
}

/// The low 32 bits of `x` (`u.i[LOW_HALF]`).
#[inline]
fn lo32(x: f64) -> u32 {
    asu(x) as u32
}

const fn d(u: u64) -> f64 {
    f64::from_bits(u)
}

// ---------------------------------------------------------------------------
// sin and cos (s_sin.c, usncs.h)
// ---------------------------------------------------------------------------

const S1: f64 = d(0xbfc5_5555_5555_5555);
const S2: f64 = d(0x3f81_1111_1111_0ece);
const S3: f64 = d(0xbf2a_01a0_19db_08b8);
const S4: f64 = d(0x3ec7_1de2_7b9a_7ed9);
const S5: f64 = d(0xbe5a_ddff_c2fc_df59);
const SN3: f64 = d(0xbfc5_5555_5555_5515);
const SN5: f64 = d(0x3f81_1110_e829_872f);
const CS2: f64 = 0.5;
const CS4: f64 = d(0xbfa5_5555_5555_5535);
const CS6: f64 = d(0x3f56_c16b_edd9_e239);
const BIG: f64 = d(0x42c8_0000_0000_0000); // 1.5·2^45
const HP0: f64 = d(0x3ff9_21fb_5444_2d18);
const HP1: f64 = d(0x3c91_a626_3314_5c07);
// MP1, MP2 and PP3 have 26, 27 and 26 significant bits, and the quotient
// `xn` of either reduction stays below 2^26 (|x| < 105414350 here, 1e8 in
// `tan`), so their products with `xn` are exact.
const MP1: f64 = d(0x3ff9_21fb_5800_0000);
const MP2: f64 = d(0xbe4d_de97_3c00_0000);
const PP3: f64 = d(0xbc8c_b3b3_9800_0000);
const PP4: f64 = d(0xbacd_747f_23e3_2ed7);
const HPINV: f64 = d(0x3fe4_5f30_6dc9_c883);
const TOINT: f64 = d(0x4338_0000_0000_0000); // 1.5·2^52

/// The `__sincostab` row for `u = BIG + |x|` (`round(|x|·128)` in its low
/// word).
#[inline]
fn sincos_row(u: f64) -> (f64, f64, f64, f64) {
    let r = &SINCOSTAB[lo32(u) as usize];
    (d(r[0]), d(r[1]), d(r[2]), d(r[3]))
}

/// `TAYLOR_SIN`: `sin(x + dx)` for `|x| < 0.126`.
#[inline]
fn taylor_sin(xx: f64, x: f64, dx: f64) -> f64 {
    let p = fma(fma(fma(fma(S5, xx, S4), xx, S3), xx, S2), xx, S1);
    let t = fma(fma(p, x, -(0.5 * dx)), xx, dx);
    x + t
}

/// `do_cos`: `cos(x + dx)` from the table row nearest `|x|`.
#[inline]
fn do_cos(x: f64, mut dx: f64) -> f64 {
    if x < 0.0 {
        dx = -dx;
    }
    let u = BIG + abs(x);
    let x = (abs(x) - (u - BIG)) + dx;
    let xx = x * x;
    let s = fma(x * xx, fma(xx, SN5, SN3), x);
    let c = xx * fma(xx, fma(xx, CS6, CS4), CS2);
    let (sn, ssn, cs, ccs) = sincos_row(u);
    let cor = fma(-sn, s, fma(-cs, c, fma(-s, ssn, ccs)));
    cs + cor
}

/// `do_sin`: `sin(x + dx)`, by Taylor series below 0.126, else from the
/// table row nearest `|x|`.
#[inline]
fn do_sin(x: f64, mut dx: f64) -> f64 {
    let xold = x;
    if abs(x) < 0.126 {
        return taylor_sin(x * x, x, dx);
    }
    if x <= 0.0 {
        dx = -dx;
    }
    let u = BIG + abs(x);
    let x = abs(x) - (u - BIG);
    let xx = x * x;
    let s = x + fma(x * xx, fma(xx, SN5, SN3), dx);
    let c = fma(x, dx, xx * fma(xx, fma(xx, CS6, CS4), CS2));
    let (sn, ssn, cs, ccs) = sincos_row(u);
    let cor = fma(cs, s, fma(-sn, c, fma(s, ccs, ssn)));
    copysign(sn + cor, xold)
}

/// `reduce_sincos`: `x = n·π/2 + a + da` for `|x| < 105414350`, returning
/// `(n mod 4, a, da)`.
#[inline]
fn reduce_sincos(x: f64) -> (u32, f64, f64) {
    let t = fma(x, HPINV, TOINT);
    let xn = t - TOINT;
    // `xn·MP1`, `xn·MP2` and `xn·PP3` are exact (see `MP1`), so glibc's
    // fused `x - xn·MP1` etc. are plain subtractions.
    let y = (x - xn * MP1) - xn * MP2;
    let n = lo32(t) & 3;
    let t2 = y - xn * PP3;
    let db = (y - t2) - xn * PP3;
    let b = fma(-xn, PP4, t2);
    let db = fma(-xn, PP4, t2 - b) + db;
    (n, b, db)
}

/// `do_sincos`: `sin(a + da)` for even `n`, `cos(a + da)` for odd, negated
/// when `n & 2`.
#[inline]
fn do_sincos(a: f64, da: f64, n: u32) -> f64 {
    let r = if n & 1 != 0 {
        do_cos(a, da)
    } else {
        do_sin(a, da)
    };
    if n & 2 != 0 { -r } else { r }
}

/// Sine, as glibc's `__sin`.
#[allow(clippy::eq_op)] // `x / x`, `x - x`: NaN for ±∞, as in glibc
pub fn sin(x: f64) -> f64 {
    let k = hi32(x) & 0x7fff_ffff;
    if k < 0x3e50_0000 {
        // |x| < 2^-26: sin(x) rounds to x.
        x
    } else if k < 0x3feb_6000 {
        // |x| < 0.855469
        do_sin(x, 0.0)
    } else if k < 0x4003_68fd {
        // |x| < 2.426265
        let t = HP0 - abs(x);
        copysign(do_cos(t, HP1), x)
    } else if k < 0x4199_21fb {
        // |x| < 105414350
        let (n, a, da) = reduce_sincos(x);
        do_sincos(a, da, n)
    } else if k < 0x7ff0_0000 {
        let (n, a, da) = branred(x);
        do_sincos(a, da, n)
    } else {
        x / x
    }
}

/// Cosine, as glibc's `__cos`.
#[allow(clippy::eq_op)] // `x / x`, `x - x`: NaN for ±∞, as in glibc
pub fn cos(x: f64) -> f64 {
    let k = hi32(x) & 0x7fff_ffff;
    if k < 0x3e40_0000 {
        // |x| < 2^-27: cos(x) rounds to 1.
        1.0
    } else if k < 0x3feb_6000 {
        do_cos(x, 0.0)
    } else if k < 0x4003_68fd {
        let y = HP0 - abs(x);
        let a = y + HP1;
        let da = (y - a) + HP1;
        do_sin(a, da)
    } else if k < 0x4199_21fb {
        let (n, a, da) = reduce_sincos(x);
        do_sincos(a, da, n + 1)
    } else if k < 0x7ff0_0000 {
        let (n, a, da) = branred(x);
        do_sincos(a, da, n + 1)
    } else {
        x / x
    }
}

// ---------------------------------------------------------------------------
// Payne–Hanek reduction (branred.c), no fusion
// ---------------------------------------------------------------------------

/// 2/π in base 2^24 digits.
const TOVERP: [f64; 75] = [
    10680707.0, 7228996.0, 1387004.0, 2578385.0, 16069853.0, 12639074.0, 9804092.0, 4427841.0,
    16666979.0, 11263675.0, 12935607.0, 2387514.0, 4345298.0, 14681673.0, 3074569.0, 13734428.0,
    16653803.0, 1880361.0, 10960616.0, 8533493.0, 3062596.0, 8710556.0, 7349940.0, 6258241.0,
    3772886.0, 3769171.0, 3798172.0, 8675211.0, 12450088.0, 3874808.0, 9961438.0, 366607.0,
    15675153.0, 9132554.0, 7151469.0, 3571407.0, 2607881.0, 12013382.0, 4155038.0, 6285869.0,
    7677882.0, 13102053.0, 15825725.0, 473591.0, 9065106.0, 15363067.0, 6271263.0, 9264392.0,
    5636912.0, 4652155.0, 7056368.0, 13614112.0, 10155062.0, 1944035.0, 9527646.0, 15080200.0,
    6658437.0, 6231200.0, 6832269.0, 16767104.0, 5075751.0, 3212806.0, 1398474.0, 7579849.0,
    6349435.0, 12618859.0, 4703257.0, 12806093.0, 14477321.0, 2786137.0, 12875403.0, 9837734.0,
    14528324.0, 13719321.0, 343717.0,
];

const SPLIT: f64 = 134_217_729.0; // 2^27 + 1
const BR_BIG: f64 = d(0x4338_0000_0000_0000); // 1.5·2^52
const BR_BIG1: f64 = d(0x4358_0000_0000_0000); // 1.5·2^54
const BR_MP2: f64 = d(0xbe4d_de97_4000_0000);
const TM600: f64 = d(0x1a70_0000_0000_0000); // 2^-600
const TM24: f64 = d(0x3e70_0000_0000_0000); // 2^-24

/// One half of `branred`: `x·(2/π)` (for `x` with 27 significant bits) as
/// the integer part mod 4 `sum` and the fraction `b + bb`.
#[inline]
fn branred_part(x: f64) -> (f64, f64, f64) {
    let k = ((hi32(x) >> 20) & 2047) as i32;
    let k = ((k - 450) / 24).max(0) as usize;
    let mut gor = d((0x63f - 24 * k as u64) << 52); // 2^(576-24k)
    let mut r = [0.0f64; 6];
    for (i, ri) in r.iter_mut().enumerate() {
        *ri = x * TOVERP[k + i] * gor;
        gor *= TM24;
    }
    let mut sum = 0.0;
    for ri in r.iter_mut().take(3) {
        let s = (*ri + BR_BIG) - BR_BIG;
        sum += s;
        *ri -= s;
    }
    let mut t = 0.0;
    for ri in r.iter().rev() {
        t += *ri;
    }
    let bb = (((((r[0] - t) + r[1]) + r[2]) + r[3]) + r[4]) + r[5];
    let s = (t + BR_BIG) - BR_BIG;
    sum += s;
    t -= s;
    let b = t + bb;
    let bb = (t - b) + bb;
    let s = (sum + BR_BIG1) - BR_BIG1;
    sum -= s;
    (sum, b, bb)
}

/// `__branred`: `x = n·π/2 + a + aa` for finite `|x| >= 105414350`,
/// returning `(n mod 4, a, aa)`.
fn branred(x: f64) -> (u32, f64, f64) {
    let x = x * TM600;
    let t = x * SPLIT;
    let x1 = t - (t - x);
    let x2 = x - x1;
    let (sum1, b1, bb1) = branred_part(x1);
    let (sum2, b2, bb2) = branred_part(x2);
    let mut sum = sum1 + sum2;
    let mut b = b1 + b2;
    let bb = if abs(b1) > abs(b2) {
        (b1 - b) + b2
    } else {
        (b2 - b) + b1
    };
    if b > 0.5 {
        b -= 1.0;
        sum += 1.0;
    } else if b < -0.5 {
        b += 1.0;
        sum -= 1.0;
    }
    let s = b + (bb + bb1 + bb2);
    let t = ((b - s) + bb) + (bb1 + bb2);
    let b = s * SPLIT;
    let t1 = b - (b - s);
    let t2 = s - t1;
    let b = s * HP0;
    let bb = (((t1 * MP1 - b) + t1 * BR_MP2) + t2 * MP1) + (t2 * BR_MP2 + s * HP1 + t * HP0);
    let s = b + bb;
    let t = (b - s) + bb;
    ((sum as i32 & 3) as u32, s, t)
}

// ---------------------------------------------------------------------------
// tan (s_tan.c, utan.h, utan.tbl)
// ---------------------------------------------------------------------------

const TD3: f64 = d(0x3fd5_5555_5555_5555);
const TD5: f64 = d(0x3fc1_1111_1111_07c6);
const TD7: f64 = d(0x3fab_a1ba_1cdb_8745);
const TD9: f64 = d(0x3f96_64ed_49cf_c666);
const TD11: f64 = d(0x3f82_385a_3cf2_e4ea);
const TE0: f64 = d(0x3fd5_5555_5555_4dbd);
const TE1: f64 = d(0x3fc1_1112_e0a6_b45f);
const MFFTNHF: f64 = -15.5;
const G1: f64 = d(0x3e4b_096c_0000_0000); // 1.259e-8
const G2: f64 = d(0x3faf_212d_0000_0000); // 0.0608
const G3: f64 = d(0x3fe9_2f1a_0000_0000); // 0.787
const G4: f64 = 25.0;
const G5: f64 = 1e8;
const TMP3: f64 = d(0xbc8c_b3b3_99d7_47f2);

/// `EADD`: `x + y` as `(z, zz)`, exactly.
#[inline]
fn eadd(x: f64, y: f64) -> (f64, f64) {
    let z = x + y;
    let zz = if abs(x) > abs(y) {
        (x - z) + y
    } else {
        (y - z) + x
    };
    (z, zz)
}

/// `tan(a + da)` (`-cot` when `odd`) for `|a| <= 0.0608`: the odd
/// polynomial, and for `-cot` the double-length reciprocal `DIV2`.
#[inline]
fn tan_poly(a: f64, da: f64, odd: bool) -> f64 {
    let a2 = a * a;
    let t2 = fma(a2, fma(a2, fma(a2, fma(a2, TD11, TD9), TD7), TD5), TD3);
    let t2 = fma(a * a2, t2, da);
    if odd {
        let (b, db) = eadd(a, t2);
        // DIV2 (1.0, 0.0, b, db, c, dc), with MUL12 as an exact product.
        let c = 1.0 / b;
        let u = c * b;
        let uu = fma(c, b, -u);
        let cc = fma(-c, db, ((1.0 - u) - uu) + 0.0) / b;
        let z = c + cc;
        let zz = (c - z) + cc;
        -(z + zz)
    } else {
        a + t2
    }
}

/// `tan(±(ya + yya))` (`-cot` when `odd`) for `0.0608 < ya <= 0.787`, from
/// the `xfg` row nearest `ya`; `sy` is the sign.
#[inline]
fn tan_table(ya: f64, yya: f64, sy: f64, odd: bool) -> f64 {
    let i = (MFFTNHF + 256.0 * ya) as usize;
    let r = &TAN_XFG[i];
    let z = (ya - d(r[0])) + yya;
    let z2 = z * z;
    let pz = fma(z * z2, fma(z2, TE1, TE0), z);
    let (fi, gi) = (d(r[1]), d(r[2]));
    if odd {
        let t2 = pz * (fi + gi) / (fi + pz);
        let y = gi - t2;
        -sy * y
    } else {
        let t2 = pz * (gi + fi) / (gi - pz);
        let y = fi + t2;
        sy * y
    }
}

/// `tan` (or `-cot` when `odd`) of the reduced argument `a + da`, `|a| <~ π/4`.
#[inline]
fn tan_reduced(a: f64, da: f64, odd: bool) -> f64 {
    let (ya, yya, sy) = if a < 0.0 {
        (-a, -da, -1.0)
    } else {
        (a, da, 1.0)
    };
    if ya <= G2 {
        tan_poly(a, da, odd)
    } else {
        tan_table(ya, yya, sy, odd)
    }
}

/// Tangent, as glibc's `__tan`.
#[allow(clippy::eq_op)] // `x / x`, `x - x`: NaN for ±∞, as in glibc
pub fn tan(x: f64) -> f64 {
    if hi32(x) & 0x7ff0_0000 == 0x7ff0_0000 {
        return x - x;
    }
    let w = if x < 0.0 { -x } else { x };
    if w <= G1 {
        // (I) |x| <= 1.259e-8: tan(x) rounds to x.
        return x;
    }
    if w <= G2 {
        // (II) |x| <= 0.0608
        let x2 = x * x;
        let t2 = fma(x2, fma(x2, fma(x2, fma(x2, TD11, TD9), TD7), TD5), TD3);
        return fma(x * x2, t2, x);
    }
    if w <= G3 {
        // (III) |x| <= 0.787
        return tan_table(w, 0.0, if x < 0.0 { -1.0 } else { 1.0 }, false);
    }
    if w <= G4 {
        // |x| <= 25: reduction by algorithm i.
        let t = fma(x, HPINV, TOINT);
        let xn = t - TOINT;
        let t1 = (x - xn * MP1) - xn * MP2;
        let n = lo32(t) & 1 != 0;
        let a = fma(-xn, TMP3, t1);
        let da = fma(-xn, TMP3, t1 - a);
        return tan_reduced(a, da, n);
    }
    if w <= G5 {
        // |x| <= 1e8: reduction by algorithm ii.
        let t = fma(x, HPINV, TOINT);
        let xn = t - TOINT;
        let t1 = (x - xn * MP1) - xn * MP2;
        let n = lo32(t) & 1 != 0;
        let t = t1 - xn * PP3;
        let da = (t1 - t) - xn * PP3;
        let a = fma(-xn, PP4, t);
        let da = fma(-xn, PP4, t - a) + da;
        let (a, da) = eadd(a, da);
        return tan_reduced(a, da, n);
    }
    // |x| > 1e8: reduction by algorithm iii.
    let (n, a, da) = branred(x);
    let (a, da) = eadd(a, da);
    tan_reduced(a, da, n & 1 != 0)
}

// ---------------------------------------------------------------------------
// atan (s_atan.c, atnat.h, uatan.tbl)
// ---------------------------------------------------------------------------

const AD3: f64 = d(0xbfd5_5555_5555_5555);
const AD5: f64 = d(0x3fc9_9999_9999_97fd);
const AD7: f64 = d(0xbfc2_4924_923f_7603);
const AD9: f64 = d(0x3fbc_71c6_e512_9a3b);
const AD11: f64 = d(0xbfb7_4580_22b1_3c25);
const AD13: f64 = d(0x3fb3_75f0_8b31_cbce);
const AA: f64 = d(0x3e4b_b67a_0000_0000); // 1.290e-8
const AB: f64 = 0.0625;
const AC: f64 = 1.0;
const AD: f64 = 16.0;
const AE: f64 = d(0x4334_9ff2_0000_0000); // 5.805e15
const HPI: f64 = HP0;
const HPI1: f64 = HP1;
const TWO52: f64 = d(0x4330_0000_0000_0000);

/// The `cij` row for `w` in `[1/16, 1)`: `round(256·w) - 16`.
#[inline]
fn atan_row(w: f64) -> &'static [u64; 7] {
    let i = ((TWO52 + 256.0 * w) - TWO52) as usize;
    &ATAN_CIJ[i - 16]
}

/// The `cij` Taylor polynomial without its constant term, over `z·c6 + …`.
#[inline]
fn atan_cij_poly(r: &[u64; 7], z: f64) -> f64 {
    fma(
        z,
        fma(z, fma(z, fma(z, d(r[6]), d(r[5])), d(r[4])), d(r[3])),
        d(r[2]),
    )
}

/// Arctangent, as glibc's `__atan`.
pub fn atan(x: f64) -> f64 {
    let ux = hi32(x);
    if ux & 0x7ff0_0000 == 0x7ff0_0000 && (ux & 0x000f_ffff) | lo32(x) != 0 {
        return x + x;
    }
    let u = if x < 0.0 { -x } else { x };
    if u < AC {
        if u < AB {
            if u < AA {
                return x;
            }
            // A <= u < B
            let v = x * x;
            let yy = fma(
                v,
                fma(v, fma(v, fma(v, fma(v, AD13, AD11), AD9), AD7), AD5),
                AD3,
            );
            return fma(x * v, yy, x);
        }
        // B <= u < C
        let r = atan_row(u);
        let z = u - d(r[0]);
        let yy = atan_cij_poly(r, z);
        return copysign(fma(yy, z, d(r[1])), x);
    }
    if u < AD {
        // C <= u < D
        let w = 1.0 / u;
        let t1 = w * u;
        let t2 = fma(w, u, -t1);
        let r = atan_row(w);
        let z = fma((1.0 - t1) - t2, w, w - d(r[0]));
        let yy = atan_cij_poly(r, z);
        let yy = fma(-z, yy, HPI1);
        let t1 = HPI - d(r[1]);
        return copysign(t1 + yy, x);
    }
    if u < AE {
        // D <= u < E
        let w = 1.0 / u;
        let v = w * w;
        let t1 = w * u;
        let t2 = fma(w, u, -t1);
        let yy = fma(
            v,
            fma(v, fma(v, fma(v, fma(v, AD13, AD11), AD9), AD7), AD5),
            AD3,
        );
        // ESUB (HPI, w, t3, cor)
        let t3 = HPI - w;
        let cor = if abs(HPI) > abs(w) {
            (HPI - t3) - w
        } else {
            HPI - (w + t3)
        };
        let q = fma(-((1.0 - t1) - t2), w, HPI1 + cor);
        let yy = fma(-(w * v), yy, q);
        return copysign(t3 + yy, x);
    }
    if x > 0.0 { HPI } else { -HPI }
}

// ---------------------------------------------------------------------------
// Tables (transcribed from glibc's sincostab.c, utan.tbl and uatan.tbl)
// ---------------------------------------------------------------------------

/// glibc's `__sincostab`: `sin(i/128)` and `cos(i/128)` as double-doubles
/// (`sn, ssn, cs, ccs`), `i = 0..110`.
#[rustfmt::skip]
const SINCOSTAB: [[u64; 4]; 110] = [
    [0x0000000000000000, 0x0000000000000000, 0x3ff0000000000000, 0x0000000000000000],
    [0x3f7fffeaaaaeeeef, 0xbc1e45e2ec67b77c, 0x3fefffc000155552, 0x3c8f4a01a0196dae],
    [0x3f8fffaaaaeeeed5, 0xbc02ab639a9f0777, 0x3fefff000155549f, 0x3c828a28a03a5ef3],
    [0x3f97ff7001033255, 0x3bfefe2b51527336, 0x3feffdc006bff7e6, 0x3c8ae6dae86977bd],
    [0x3f9ffeaaaeeee86f, 0xbc3cd406fb224ae2, 0x3feffc00155527d3, 0xbc83b54492d89b5b],
    [0x3fa3feb2b12d45d5, 0x3c34ec54203d1c11, 0x3feff9c03414a7ba, 0x3c6991f4be6c59bf],
    [0x3fa7fdc01032fba9, 0xbc4599bdf46e997a, 0x3feff7006bfdf99f, 0xbc78b3b560648d5f],
    [0x3fabfc6d78586dac, 0x3c18e4fd03dbf236, 0x3feff3c0c8103a31, 0x3c74856dbddc0e66],
    [0x3faffaaaeeed4edb, 0xbc42d16d32684b69, 0x3feff0015549f4d3, 0x3c8328387b99426f],
    [0x3fb1fc343d808bef, 0xbc5f3d32e6f3be4f, 0x3fefebc222a8ef9f, 0x3c57934934f54c77],
    [0x3fb3facb12d1755b, 0xbc5921915299468c, 0x3fefe7034129ef6f, 0xbc6cbf4337c96f97],
    [0x3fb5f911fd10b737, 0xbc50184f02be9102, 0x3fefe1c4c3c873eb, 0xbc35a9c9057c4a02],
    [0x3fb7f701032550e4, 0x3c3afc2d1800501a, 0x3fefdc06bf7e6b9b, 0x3c831902b535f8db],
    [0x3fb9f4902d55d1f9, 0x3c52696d7eac1dc1, 0x3fefd5c94b43e000, 0xbc62e768cb4f92f9],
    [0x3fbbf1b78568391d, 0x3c5e91841dea4cc8, 0x3fefcf0c800e99b1, 0x3c6ea3d786d186ac],
    [0x3fbdee6f16c1cce6, 0xbc450f8e2fb71673, 0x3fefc7d078d1bc88, 0x3c8075d2447db685],
    [0x3fbfeaaeee86ee36, 0xbc4afcb2bcc6f03b, 0x3fefc015527d5bd3, 0x3c8b68f35094efb8],
    [0x3fc0f3378ddd71d1, 0x3c6d8468724f0f9e, 0x3fefb7db2bfe0695, 0x3c821dadf4f65ab1],
    [0x3fc1f0d3d7afceaf, 0xbc66ef95099769a5, 0x3fefaf22263c4bd3, 0xbc552ace133a2769],
    [0x3fc2ee285e4ab88f, 0xbc6e4d0f05dee058, 0x3fefa5ea641c36f2, 0x3c404da6ed17cc7c],
    [0x3fc3eb312c5d66cb, 0x3c647d666b66cb91, 0x3fef9c340a7cc428, 0x3c8c5b6b063b7462],
    [0x3fc4e7ea4dc5f27b, 0x3c5949db2ac072fc, 0x3fef91ff40374d01, 0xbc67d03f4d3a9e4c],
    [0x3fc5e44fcfa126f3, 0xbc66f443063f89b6, 0x3fef874c2e1eecf6, 0xbc8c6514e1332b16],
    [0x3fc6e05dc05a4d4c, 0xbbd32c5c8b81c940, 0x3fef7c1afeffde24, 0xbc78f55bc47540b1],
    [0x3fc7dc102fbaf2b5, 0x3c45ab50e23c97c3, 0x3fef706bdf9ece1c, 0xbc8698c80c36dcb4],
    [0x3fc8d7632efaa944, 0xbc620fa262cbb953, 0x3fef643efeb82acd, 0x3c76b00ac1fe28ac],
    [0x3fc9d252d0cec312, 0x3c59c43d80b1137d, 0x3fef57948cff6797, 0x3c6e3a0d3e03b1d5],
    [0x3fcaccdb297a0765, 0xbc59883b57d6cdeb, 0x3fef4a6cbd1e3a79, 0x3c813df0edaebb57],
    [0x3fcbc6f84edc6199, 0x3c69c1a56a7b0cab, 0x3fef3cc7c3b3d16e, 0xbc621a3ad28a3494],
    [0x3fccc0a6588289a3, 0xbc6868d09bc87c6b, 0x3fef2ea5d753ffed, 0x3c8cc4215f56d583],
    [0x3fcdb9e15fb5a5d0, 0xbc632e20d6cc6fc2, 0x3fef20073086649f, 0x3c7b940416c1984b],
    [0x3fceb2a57f8ae5a3, 0xbc60be06af572ceb, 0x3fef10ec09c5873b, 0x3c8d9072762c1283],
    [0x3fcfaaeed4f31577, 0xbc615d88508e32b8, 0x3fef01549f7deea1, 0x3c8d3c1e99e5cafd],
    [0x3fd0515cbf65155c, 0xbc79b8c29dfd8ec8, 0x3feef141300d2f26, 0xbc82aa1b08ded372],
    [0x3fd0cd00cef36436, 0xbc79fb0a0c93e2b5, 0x3feee0b1fbc0f11c, 0xbc4bfd2380bbc3b1],
    [0x3fd14861aa94ddeb, 0xbc6be881b5b615a4, 0x3feecfa744d5efa1, 0xbc556d0a4af541d0],
    [0x3fd1c37d64c6b876, 0x3c746076fe0dcff5, 0x3feebe214f76efa8, 0xbc802f9f12ba543e],
    [0x3fd23e52111aaf36, 0xbc74f080334eff18, 0x3feeac2061bbaf4f, 0x3c62c1d53e94658d],
    [0x3fd2b8ddc43eb49f, 0x3c61553899f2d807, 0x3fee99a4c3a7cd83, 0xbc82264b1bc53ce8],
    [0x3fd3331e94049f87, 0x3c7e0cb6b40c302c, 0x3fee86aebf29a9ed, 0x3c89397afdbb58a7],
    [0x3fd3ad129769d3d8, 0x3c003d5504878398, 0x3fee733ea0193d40, 0xbc86428b3546ce13],
    [0x3fd426b7e69ee697, 0xbc7f09c75705c59f, 0x3fee5f54b436e9d0, 0x3c87eb0fd02fc8bc],
    [0x3fd4a00c9b0f3d20, 0x3c7823ba6bb08ead, 0x3fee4af14b2a449c, 0xbc868ca02e8a6833],
    [0x3fd5190ecf68a77a, 0x3c7b357155eef0f3, 0x3fee3614b680d6a5, 0xbc727793aa015237],
    [0x3fd591bc9fa2f597, 0x3c67c74bac3fe0cb, 0x3fee20bf49acd6c1, 0xbc5660aec7ef636c],
    [0x3fd60a1429078775, 0x3c5b1fd80ba89133, 0x3fee0af15a03dbce, 0x3c5fe8e702771ae6],
    [0x3fd682138a38d7f7, 0xbc7d889202444aad, 0x3fedf4ab3ebd875e, 0xbc8e2d8a7e6736c4],
    [0x3fd6f9b8e33a0255, 0x3c742bc14ee9da0d, 0x3feddded50f228d6, 0xbc6e80c8d42ba2bf],
    [0x3fd7710255764214, 0xbc66ead7314bb6ce, 0x3fedc6b7eb995912, 0x3c54b364776dcd35],
    [0x3fd7e7ee03c86d4e, 0xbc7b63bcdabf5af2, 0x3fedaf0b6b888e83, 0x3c8a249e2b5e5cea],
    [0x3fd85e7a12826949, 0x3c78a40e9b5face0, 0x3fed96e82f71a9dc, 0x3c8ff61bd5d2039d],
    [0x3fd8d4a4a774992f, 0x3c744a02ea766326, 0x3fed7e4e97e17b4a, 0xbc63b770352bed94],
    [0x3fd94a6be9f546c5, 0xbc769ce13e683f58, 0x3fed653f073e4040, 0xbc876236434bec37],
    [0x3fd9bfce02e80510, 0x3c709e39a320b0a4, 0x3fed4bb9e1c619e0, 0x3c8f34bb77858f61],
    [0x3fda34c91cc50cca, 0xbc5a310e3b50cecd, 0x3fed31bf8d8d7c06, 0x3c7e60dd3089cbdd],
    [0x3fdaa95b63a09277, 0xbc66293eb13c0381, 0x3fed1750727d94f0, 0x3c80d52b1ec1a48e],
    [0x3fdb1d8305321617, 0xbc7ae242cb99f519, 0x3fecfc6cfa52ad9f, 0x3c88b5b5508f2a0d],
    [0x3fdb913e30dbac43, 0xbc7e38ad2f6c3ff1, 0x3fece115909a82e5, 0x3c81f139bb31109a],
    [0x3fdc048b17b140a3, 0x3c619fe6757e9fa7, 0x3fecc54aa2b2972e, 0x3c64ee162ba83a98],
    [0x3fdc7767ec7fd19e, 0xbc5eb14d1a3d5826, 0x3feca90c9fc67d0b, 0xbc646a81485e3462],
    [0x3fdce9d2e3d4a51f, 0xbc62fc8a12dae298, 0x3fec8c5bf8ce1a84, 0x3c7ab3d1a1590123],
    [0x3fdd5bca34047661, 0x3c728a44a75fc29c, 0x3fec6f39208be53b, 0xbc8741dbfbaadb42],
    [0x3fddcd4c15329c9a, 0x3c70d4c6e171fd9a, 0x3fec51a48b8b175e, 0xbc61bbb43b9aa880],
    [0x3fde3e56c1582a69, 0xbc50a4821099f88f, 0x3fec339eb01ddd81, 0xbc8caaf5ee82c5c0],
    [0x3fdeaee8744b05f0, 0xbc5789b43c9b027d, 0x3fec1528065b7d50, 0xbc8892111312e828],
    [0x3fdf1eff6bc4f97b, 0x3c717212f8a7525c, 0x3febf641081e7536, 0x3c8b7bd71628a9a1],
    [0x3fdf8e99e76abc97, 0x3c59d950af2d00a3, 0x3febd6ea310294f5, 0x3c731bbcc88c109d],
    [0x3fdffdb628d2f57a, 0x3c6f4a992e905b6a, 0x3febb723fe630f32, 0x3c772bd2452d0a39],
    [0x3fe0362939c69955, 0xbc82d8cd78397b01, 0x3feb96eeef58840e, 0x3c545a3cc78fade0],
    [0x3fe06d3686946e5b, 0x3c83f5ae4538ff1b, 0x3feb764b84b704c2, 0xbc8f5848c21b389b],
    [0x3fe0a4021e9e1001, 0xbc86f643a13914f6, 0x3feb553a410c104e, 0x3c58ff7947027a16],
    [0x3fe0da8b26b5672e, 0xbc8a58def0bee909, 0x3feb33bba89c8948, 0x3c8ea6a51d1f6ca9],
    [0x3fe110d0c4b69c3b, 0x3c8d918998809981, 0x3feb11d04162a4c6, 0x3c71dd561efbc0c2],
    [0x3fe146d21f8b7f82, 0x3c7bf9535e2739a8, 0x3feaef78930bd275, 0xbc7f836279746f94],
    [0x3fe17c8e5f2eedb0, 0x3c635e57102e2488, 0x3feaccb526f69de5, 0x3c88fb6a8dd6b6cc],
    [0x3fe1b204acb02fdd, 0xbc5f190c70cbb5ff, 0x3feaa98688308913, 0xbc0b83d607cd5070],
    [0x3fe1e7343236574c, 0x3c722a3fa4f41d5a, 0x3fea85ed4373e02d, 0x3c69be06385ec792],
    [0x3fe21c1c1b0394cf, 0x3c5e5b324b23aa31, 0x3fea61e9e72586af, 0x3c858330e2fd453f],
    [0x3fe250bb93788bbb, 0x3c7ea3d02457bcce, 0x3fea3d7d0352bdcf, 0xbc868dbaeca19669],
    [0x3fe28511c917a067, 0xbc801df1d9a16b70, 0x3fea18a729aee445, 0x3c395e25736c0358],
    [0x3fe2b91dea88421e, 0xbc8fa371db216ab0, 0x3fe9f368ed912f85, 0xbc81d200c5791606],
    [0x3fe2ecdf279a3082, 0x3c8d3557e0e7e37e, 0x3fe9cdc2e3f25e5c, 0x3c83f99112993f62],
    [0x3fe32054b148bc4f, 0x3c8f6b42095a135b, 0x3fe9a7b5a36a6514, 0x3c8722cfcc9fa7a9],
    [0x3fe3537db9be0367, 0x3c6b327e7af040f0, 0x3fe98141c42e1310, 0x3c8d1ff80488f08d],
    [0x3fe386597456282b, 0xbc710fada93b07a8, 0x3fe95a67e00cb1fd, 0xbc80befda21f862d],
    [0x3fe3b8e715a2840a, 0xbc797653a7d2f07b, 0x3fe93328926d9e92, 0xbc8bb77003600cda],
    [0x3fe3eb25d36cd53a, 0xbc5be570e1570fc0, 0x3fe90b84784ddaf7, 0xbc70feb10ab93b87],
    [0x3fe41d14e4ba6790, 0x3c84608fd287ecf5, 0x3fe8e37c303d9ad1, 0xbc6463a4b53d4bf8],
    [0x3fe44eb381cf386b, 0xbc83ed6c1e6a5505, 0x3fe8bb105a5dc900, 0x3c8863e03e9474c1],
    [0x3fe48000e431159f, 0xbc8b194a7463ed10, 0x3fe89241985d871f, 0x3c8c48d9c413ed84],
    [0x3fe4b0fc46aab761, 0x3c20da05738cc59a, 0x3fe869108d77a6c6, 0x3c7338ffe2bfe9dd],
    [0x3fe4e1a4e54ed51b, 0xbc8a492f89b7c76a, 0x3fe83f7dde701ca0, 0xbc4152cf609bc6e8],
    [0x3fe511f9fd7b351c, 0xbc85c0e861c48831, 0x3fe8158a31916d5d, 0xbc6de8b90b8228de],
    [0x3fe541facddbb724, 0x3c7232c28520d391, 0x3fe7eb362eaa1488, 0x3c5a1d65a4a5959f],
    [0x3fe571a6966d59b3, 0x3c5c843b4d0fb198, 0x3fe7c0827f09e54f, 0xbc6c73d6d72aee68],
    [0x3fe5a0fc98813a12, 0xbc8d82e2b7d4227b, 0x3fe7956fcd7f6543, 0xbc8ab276e9d45ae4],
    [0x3fe5cffc16bf8f0d, 0x3c896cb370eb578a, 0x3fe769fec655211f, 0xbc6827d5cf8c68c5],
    [0x3fe5fea4552a9e57, 0x3c80b6cef7ee20b7, 0x3fe73e30174efba1, 0xbc65d3ae3d94ad5f],
    [0x3fe62cf49921ac79, 0xbc8edd9855b6241a, 0x3fe712046fa77678, 0x3c8425b0a5029c81],
    [0x3fe65aec2963e755, 0x3c8126f96b71053c, 0x3fe6e57c800cf55e, 0x3c860286dedbd0a6],
    [0x3fe6888a4e134b2f, 0xbc86b7d37644d5e6, 0x3fe6b898fa9efb5d, 0x3c715ac786ccf4b2],
    [0x3fe6b5ce50b7821a, 0xbc65d5158f702e0f, 0x3fe68b5a92eb6253, 0xbc89a91ad985f89c],
    [0x3fe6e2b77c40bde1, 0xbc70e729857fad53, 0x3fe65dc1fdeb8cba, 0xbc597c1b47337c77],
    [0x3fe70f451d0a8c40, 0x3c697ede3885770d, 0x3fe62fcff20191c7, 0x3c6d9143895756ef],
    [0x3fe73b7680dea578, 0xbc72248306dc12a2, 0x3fe6018526f563df, 0x3c846ca5e0e432d0],
    [0x3fe7674af6f7b524, 0x3c7e9d3f94ac84a8, 0x3fe5d2e255f1f17a, 0x3c80314104c8892b],
    [0x3fe792c1d0041d52, 0xbc8abf05eeb354eb, 0x3fe5a3e839824077, 0x3c8428aa2759be62],
    [0x3fe7bdda5e28b3c2, 0x3c4ad1197ccd0393, 0x3fe574978d8e83f2, 0x3c8f4714af282d23],
    [0x3fe7e893f5037959, 0x3c80eefbaa650c4c, 0x3fe544f10f592ca5, 0xbc8e7ae8e6c7a62f],
    [0x3fe812ede9ae4ba4, 0xbc87830adf402dda, 0x3fe514f57d7bf3da, 0x3c747a108073c259],
];

/// glibc's `xfg` (utan.tbl) without the unused last column: `x_i`,
/// `tan(x_i)` and `1/tan(x_i)` for `x_i ≈ i/256`, `i = 16..201`.
#[rustfmt::skip]
const TAN_XFG: [[u64; 3]; 186] = [
    [0x3fb000001e519d60, 0x3fb0055796c4e240, 0x402ff554628127b7],
    [0x3fb100001b1a7010, 0x3fb10668aab892b7, 0x402e12c7be3fdf74],
    [0x3fb200002505e350, 0x3fb2079bff547824, 0x402c65c5de853633],
    [0x3fb2fffffcdc4252, 0x3fb308f35eb16c68, 0x402ae5dae56be74f],
    [0x3fb3ffffe3ff849f, 0x3fb40a71154999cc, 0x40298c43046b7352],
    [0x3fb4ffffedc9590f, 0x3fb50c17429bdd80, 0x4028538491b5d674],
    [0x3fb6000000ee83f7, 0x3fb60de7da80cc21, 0x40273724ef21a2a7],
    [0x3fb6ffffeb05ea41, 0x3fb70fe4b8c51bea, 0x40263370fae562ff],
    [0x3fb7ffffdc0515f7, 0x3fb812101db54498, 0x402545530e7eab5c],
    [0x3fb8ffffe384d7ab, 0x3fb9146c2a8d3727, 0x40246a33fd57f3fd],
    [0x3fb9ffffe4832347, 0x3fba16fad50e1050, 0x40239fe2c5537a96],
    [0x3fbb0000274540e3, 0x3fbb19be7ae68517, 0x4022e4813637e946],
    [0x3fbbfffffebf2e9b, 0x3fbc1cb88369cd19, 0x4022367617aef223],
    [0x3fbd000023529045, 0x3fbd1febc11d7ef7, 0x4021945fb8e43d4e],
    [0x3fbdffffd872a829, 0x3fbe23598ee4d6b7, 0x4020fd0c76195d5f],
    [0x3fbeffffff323b84, 0x3fbf2704ec9073e5, 0x40206f713020200f],
    [0x3fc000000ce79195, 0x3fc01577bc30cc61, 0x401fd549d6564a88],
    [0x3fc07fffee40e918, 0x3fc0978d8279ac01, 0x401edbb59294bc03],
    [0x3fc100000cc091fd, 0x3fc119c544dfb2f7, 0x401df0bb067d8e18],
    [0x3fc180000d9936a1, 0x3fc19c1fb9085a4b, 0x401d131a71ce3629],
    [0x3fc1ffffed5f3188, 0x3fc21e9dee74bf2d, 0x401c41b6ff0cd655],
    [0x3fc2800005f06a51, 0x3fc2a141550b313f, 0x401b7b921702e6d2],
    [0x3fc2fffffe3d339e, 0x3fc3240aa75f76df, 0x401abfc8fcb6409d],
    [0x3fc37fffed888d6f, 0x3fc3a6fb13cc5db7, 0x401a0d8f8ed5320d],
    [0x3fc4000002ca050d, 0x3fc42a13e25776bb, 0x4019642dfa84c2bc],
    [0x3fc47ffff2531f5c, 0x3fc4ad55deb73404, 0x4018c2fef86e9035],
    [0x3fc5000013774992, 0x3fc530c27d0ee307, 0x4018296c370caf35],
    [0x3fc57fffedddcb2d, 0x3fc5b45a5db4347d, 0x401796ee52190c0e],
    [0x3fc5fffff41949a0, 0x3fc6381f13bf986a, 0x40170b092d2255fd],
    [0x3fc67ffff834d3a1, 0x3fc6bc118ec85952, 0x4016854c62cf2268],
    [0x3fc6fffffd9106ea, 0x3fc74032f298f6f7, 0x401605511f4f84a9],
    [0x3fc780000f649a4f, 0x3fc7c4846ca53abc, 0x40158ab94809d175],
    [0x3fc7ffffef06bbd8, 0x3fc84906df7d76ad, 0x4015152edd2b30a6],
    [0x3fc88000021c6334, 0x3fc8cdbbd965f986, 0x4014a46251b74296],
    [0x3fc8fffff38d0756, 0x3fc952a428e173c7, 0x4014380b17b59ebd],
    [0x3fc98000104efca1, 0x3fc9d7c14644d23c, 0x4013cfe5cb1eabd5],
    [0x3fca000009417b30, 0x3fca5d14096d76aa, 0x40136bb4b3723db0],
    [0x3fca7fffeb1c23ec, 0x3fcae29dab60288d, 0x40130b3e783071d7],
    [0x3fcafffffb171c13, 0x3fcb685fa221a96b, 0x4012ae4dd8c0747d],
    [0x3fcb80000aba44be, 0x3fcbee5aecdf241f, 0x401254b1c6fad63b],
    [0x3fcc0000113d2a3e, 0x3fcc7490b3e92543, 0x4011fe3c9a62c035],
    [0x3fcc7ffff49e00ce, 0x3fccfb020f59eab0, 0x4011aac3e956a631],
    [0x3fcd000005f611ab, 0x3fcd81b089e6844e, 0x40115a1ff391268d],
    [0x3fcd800014764ceb, 0x3fce089d27debf0d, 0x40110c2bfbc84740],
    [0x3fce000014bcea76, 0x3fce8fc916dbc820, 0x4010c0c5a00ca48e],
    [0x3fce7ffffd7995bd, 0x3fcf173588b50424, 0x401077ccbe02169a],
    [0x3fcf00000cc35436, 0x3fcf9ee3fd21a40b, 0x401031231ee7ffe8],
    [0x3fcf800001d1da33, 0x3fd0136ab7dbe15c, 0x400fd95977d559e5],
    [0x3fd00000060c13b2, 0x3fd05785aaad4f18, 0x400f549e2675d182],
    [0x3fd0400003885492, 0x3fd09bc3660542d7, 0x400ed3e2df3f5fec],
    [0x3fd08000052f5a13, 0x3fd0e0249a195045, 0x400e56f8fa68f2c8],
    [0x3fd0c00002ba1af5, 0x3fd124a9e2e7f24b, 0x400dddb4bffe633f],
    [0x3fd0fffff76642c1, 0x3fd16953e162ffe6, 0x400d67ed0311d5d5],
    [0x3fd14000033602f0, 0x3fd1ae235f49508e, 0x400cf57ab8708266],
    [0x3fd17ffffefd1a13, 0x3fd1f318db2a9ba1, 0x400c86398d11009e],
    [0x3fd1bffff718365d, 0x3fd238350c41e3ac, 0x400c1a06e02be47c],
    [0x3fd1ffffff001e00, 0x3fd27d78b2f6395e, 0x400bb0c1f2fe9a85],
    [0x3fd23ffffe425a6a, 0x3fd2c2e4618faabe, 0x400b4a4c190b18df],
    [0x3fd28000059ec1db, 0x3fd30878d8583884, 0x400ae6880cd82bc2],
    [0x3fd2c000000dd081, 0x3fd34e36affdb6d8, 0x400a855a5270fc15],
    [0x3fd2fffffc1dcd2b, 0x3fd3941ea95875bc, 0x400a26a8aa9502b6],
    [0x3fd33ffff6c0d4a0, 0x3fd3da31739845f5, 0x4009ca5a4d2573a0],
    [0x3fd3800006b16793, 0x3fd4206fdbc088f0, 0x400970579344e33a],
    [0x3fd3c00007358fa3, 0x3fd466da6f23311d, 0x4009188a5aa612ea],
    [0x3fd3fffffc3b18cf, 0x3fd4ad71e9282e6b, 0x4008c2dd641e643d],
    [0x3fd44000000dd2a8, 0x3fd4f4371fa3f2d1, 0x40086f3c6072f821],
    [0x3fd47ffffbb43713, 0x3fd53b2ab3ac333c, 0x40081d943da56692],
    [0x3fd4bffffb113bf4, 0x3fd5824d6e8ed9c2, 0x4007cdd2a8add00f],
    [0x3fd4fffff7f087c9, 0x3fd5c9a007446496, 0x40077fe6444588eb],
    [0x3fd54000088b3814, 0x3fd61123564125f9, 0x400733be6281a765],
    [0x3fd57ffff7d55966, 0x3fd658d7e194a5d5, 0x4006e94b73b47d1f],
    [0x3fd5c00008bf2490, 0x3fd6a0beb775b28d, 0x4006a07e15b6ec28],
    [0x3fd6000009fa853f, 0x3fd6e8d865a66cfd, 0x400659481c701269],
    [0x3fd6400007595fca, 0x3fd73125c0556a7c, 0x4006139bbaae9d02],
    [0x3fd68000031687da, 0x3fd779a792e2cfd0, 0x4005cf6bcae0882b],
    [0x3fd6bffff5c8cfe2, 0x3fd7c25e9fb452ed, 0x40058cabc561f1cd],
    [0x3fd6fffff81df231, 0x3fd80b4bcfb4dab5, 0x40054b4f8d3ca5d3],
    [0x3fd73ffffa71385e, 0x3fd8546fe007a9b6, 0x40050b4bb3b22176],
    [0x3fd78000024a9c2b, 0x3fd89dcba7fcf5cf, 0x4004cc953159cbe1],
    [0x3fd7c00002eb62b8, 0x3fd8e75fec0ba5cf, 0x40048f218731eeea],
    [0x3fd80000054a52d1, 0x3fd9312d8bb822e9, 0x400452e69170a729],
    [0x3fd83ffff93a00a3, 0x3fd97b354bb9ad2a, 0x400417daae924e7f],
    [0x3fd87ffffbdc91c1, 0x3fd9c5782771b601, 0x4003ddf478855799],
    [0x3fd8bffff6d215e6, 0x3fda0ff6e0ea4a0b, 0x4003a52b189a0989],
    [0x3fd9000002f734ef, 0x3fda5ab2736bf579, 0x40036d75e9244ca6],
    [0x3fd9400004eef8b4, 0x3fdaa5ab9fb6e3d0, 0x400336ccc9089cb7],
    [0x3fd98000041ec76a, 0x3fdaf0e35176c7e4, 0x40030127cb0b9506],
    [0x3fd9c00008044e47, 0x3fdb3c5a77071224, 0x4002cc7f50d75ec7],
    [0x3fda000001f8235b, 0x3fdb8811e725782e, 0x400298cc18fbfb37],
    [0x3fda3ffffb8c6f08, 0x3fdbd40a97b086f3, 0x40026607154de04b],
    [0x3fda7ffffb3d63e1, 0x3fdc20457d9a3b8a, 0x400234297e60bfbb],
    [0x3fdabffff5f45c48, 0x3fdc6cc37b8d45e6, 0x4002032cdb1ace69],
    [0x3fdb00000508b34c, 0x3fdcb985a27e8d37, 0x4001d30ad4459a2b],
    [0x3fdb40000a84710c, 0x3fdd068cc3e50155, 0x4001a3bd775034dd],
    [0x3fdb7ffff692e9d8, 0x3fdd53d9c49d6627, 0x4001753efe18066a],
    [0x3fdbc0000280f14d, 0x3fdda16de4e81013, 0x40014789a38ea052],
    [0x3fdc0000001121d1, 0x3fddef49eac018f0, 0x40011a9820b8be0c],
    [0x3fdc3ffffef662aa, 0x3fde3d6eea0c7070, 0x4000ee6532f46ccd],
    [0x3fdc800009845818, 0x3fde8bddf36a8b1b, 0x4000c2ebcac73476],
    [0x3fdcbffffb0493bf, 0x3fdeda97e0c60d10, 0x40009827251c7836],
    [0x3fdcfffffd52961f, 0x3fdf299defb3e44b, 0x40006e1274e459f5],
    [0x3fdd3ffffe2319a4, 0x3fdf78f117139490, 0x400044a93e737e94],
    [0x3fdd7ffffa4de596, 0x3fdfc892638f49e8, 0x40001be7231057a5],
    [0x3fddbffffe729a69, 0x3fe00c417c6ab019, 0x3fffe78fbf612660],
    [0x3fde000009d66802, 0x3fe03461f6b883cf, 0x3fff988ebc05a87c],
    [0x3fde3ffffb211657, 0x3fe05cab191db8e8, 0x3fff4ac37bcfe6be],
    [0x3fde80000a3f068a, 0x3fe0851d95fb54f0, 0x3ffefe26144ca408],
    [0x3fdec00001adb060, 0x3fe0adb9dc7b54f9, 0x3ffeb2af5ebe52a7],
    [0x3fdeffffff5c0d01, 0x3fe0d68092550a8d, 0x3ffe68580d71fdf0],
    [0x3fdf3ffff93d5fcc, 0x3fe0ff7245cb4374, 0x3ffe1f193cce5040],
    [0x3fdf7ffffa0dd18f, 0x3fe1288f944dd508, 0x3ffdd6ec298b874d],
    [0x3fdfbffffd3a9f1a, 0x3fe151d913750f3e, 0x3ffd8fca5806a27e],
    [0x3fdffffffc481400, 0x3fe17b4f598944ca, 0x3ffd49ad82532170],
    [0x3fe01fffff53786c, 0x3fe1a4f307d83d47, 0x3ffd048f851bffeb],
    [0x3fe03ffffee301b7, 0x3fe1cec4b8a6a382, 0x3ffcc06a7c519db6],
    [0x3fe06000006e36bf, 0x3fe1f8c5114eb8be, 0x3ffc7d38a34d6786],
    [0x3fe07ffffd60aa43, 0x3fe222f4abeccecb, 0x3ffc3af477342ac4],
    [0x3fe0a000037762e8, 0x3fe24d543f99efe8, 0x3ffbf99875f54fab],
    [0x3fe0bfffff1c6921, 0x3fe277e4598e35d0, 0x3ffbb91f8addd186],
    [0x3fe0dfffff07154b, 0x3fe2a2a5b6bc3986, 0x3ffb79848301646d],
    [0x3fe1000002fcdda4, 0x3fe2cd9902a59f1e, 0x3ffb3ac2705219bf],
    [0x3fe1200001ce1140, 0x3fe2f8bedf0a67c2, 0x3ffafcd49ab8ae2a],
    [0x3fe1400004d0f355, 0x3fe3241808fcc7bf, 0x3ffabfb6497b9a36],
    [0x3fe1600000fb0c8a, 0x3fe34fa52471618b, 0x3ffa83630d26d117],
    [0x3fe18000026f10b3, 0x3fe37b66f7579056, 0x3ffa47d66b4cf4b1],
    [0x3fe19ffffd0978f8, 0x3fe3a75e290cc78c, 0x3ffa0d0c36c21315],
    [0x3fe1bffffd94840b, 0x3fe3d38b85b4e4a4, 0x3ff9d30032f2ecef],
    [0x3fe1dffffbda1ea1, 0x3fe3ffefbf3cee2f, 0x3ff999ae6770fed8],
    [0x3fe1fffffc989533, 0x3fe42c8b9c27900c, 0x3ff96112e0d9f1ac],
    [0x3fe22000012b8d26, 0x3fe4595fe11975ca, 0x3ff92929cdaa4e80],
    [0x3fe2400004f4d6af, 0x3fe4866d4d224131, 0x3ff8f1ef815c34e8],
    [0x3fe25ffffcc07bda, 0x3fe4b3b498b7d010, 0x3ff8bb6073e7ffa1],
    [0x3fe28000042d9639, 0x3fe4e136b64540d1, 0x3ff88578f4374938],
    [0x3fe2a00003be29a0, 0x3fe50ef452bffd96, 0x3ff85035c0042c06],
    [0x3fe2bffffaa91f12, 0x3fe53cee3e2f4e0d, 0x3ff81b938542df07],
    [0x3fe2dffffe884891, 0x3fe56b256c1a2470, 0x3ff7e78ee422ea70],
    [0x3fe2fffffe87152b, 0x3fe5999a9beaaaa1, 0x3ff7b424d18fe9b3],
    [0x3fe31fffffc1a721, 0x3fe5c84eafe0e564, 0x3ff78152338db8d4],
    [0x3fe33fffff70a372, 0x3fe5f74282191d64, 0x3ff74f141122bcae],
    [0x3fe360000436e836, 0x3fe62676fde6ccff, 0x3ff71d677644252c],
    [0x3fe37ffffcbe9641, 0x3fe655ecee9ffdaf, 0x3ff6ec49a6fc0515],
    [0x3fe39fffffb6d6ca, 0x3fe685a55e67a1e1, 0x3ff6bbb7bc2ae969],
    [0x3fe3c00004934fec, 0x3fe6b5a12cc07d75, 0x3ff68baf10b02ef8],
    [0x3fe3e00003f5cf7f, 0x3fe6e5e13e59def6, 0x3ff65c2d0e61500f],
    [0x3fe4000005280ad9, 0x3fe7166691ab4c3e, 0x3ff62d2f19f01c90],
    [0x3fe42000049efb65, 0x3fe7473218af3b9d, 0x3ff5feb2b86465e4],
    [0x3fe440000035ccb6, 0x3fe77844cb4ff1e5, 0x3ff5d0b57c455428],
    [0x3fe4600003346717, 0x3fe7a99fba258778, 0x3ff5a334f4392254],
    [0x3fe4800003002575, 0x3fe7db43d836768f, 0x3ff5762edcf97e0c],
    [0x3fe4a000055bf381, 0x3fe80d3235edeefa, 0x3ff549a0ea46e31f],
    [0x3fe4c00004ce10e3, 0x3fe83f6bd67dc1a8, 0x3ff51d88ed82bcc4],
    [0x3fe4e000016c60e1, 0x3fe871f1ca0aaf31, 0x3ff4f1e4bdacbf16],
    [0x3fe4ffffff966f0a, 0x3fe8a4c52bff2dae, 0x3ff4c6b23917657e],
    [0x3fe520000076e6eb, 0x3fe8d7e7175651e8, 0x3ff49bef4f459b05],
    [0x3fe5400003d12d3b, 0x3fe90b58a976ed56, 0x3ff47199fdf24af4],
    [0x3fe55ffffce7fa8d, 0x3fe93f1af03a3a09, 0x3ff447b05f13234b],
    [0x3fe580000331b46a, 0x3fe9732f38e83134, 0x3ff41e3068d8b41b],
    [0x3fe59ffffc14848e, 0x3fe9a7968471b489, 0x3ff3f5185de3aa73],
    [0x3fe5bffffb7cd395, 0x3fe9dc5224a8b955, 0x3ff3cc664f8fff15],
    [0x3fe5e000000dcc40, 0x3fea11634df5b93e, 0x3ff3a41875853228],
    [0x3fe6000002efd2fc, 0x3fea46cb30d16323, 0x3ff37c2d187962ae],
    [0x3fe61ffffeb8088a, 0x3fea7c8b053920c0, 0x3ff354a2891769a9],
    [0x3fe6400000f3ca06, 0x3feab2a428a1911a, 0x3ff32d770a6f0a4a],
    [0x3fe65ffffe9ec2f4, 0x3feae917d4ce7239, 0x3ff306a90751a948],
    [0x3fe6800003d43966, 0x3feb1fe7708b998a, 0x3ff2e036d7a153c7],
    [0x3fe69ffffab67783, 0x3feb57142e575464, 0x3ff2ba1f05006cb6],
    [0x3fe6bffffcb65f89, 0x3feb8e9f981efd2f, 0x3ff2945fe948d9f7],
    [0x3fe6dffffc5609a9, 0x3febc68afaed6ff1, 0x3ff26ef81533411e],
    [0x3fe6fffffc4eef86, 0x3febfed7c62205fe, 0x3ff249e60e70978c],
    [0x3fe72000004d98b3, 0x3fec3787716968ad, 0x3ff2252861be7751],
    [0x3fe73ffffc155075, 0x3fec709b5ec6fd4e, 0x3ff200bdb5d53311],
    [0x3fe760000498c203, 0x3fecaa15323d08c1, 0x3ff1dca493433f65],
    [0x3fe77fffff1e5636, 0x3fece3f64147c12c, 0x3ff1b8dbbfe294a8],
    [0x3fe7a0000226d45a, 0x3fed1e404120eb7f, 0x3ff19561d15f8278],
    [0x3fe7c0000250a5aa, 0x3fed58f4b112a1e1, 0x3ff172358a59d565],
    [0x3fe7e0000482f82e, 0x3fed94153576bdf0, 0x3ff14f55a22a1c5b],
    [0x3fe800000205003e, 0x3fedcfa364d69ff7, 0x3ff12cc0e37eb26f],
    [0x3fe81ffffbf99411, 0x3fee0ba0ebf98f51, 0x3ff10a7616ddd5d6],
    [0x3fe840000248e3a3, 0x3fee480f9bb7f565, 0x3ff0e873fb84e05c],
    [0x3fe860000145c157, 0x3fee84f10a10b3ab, 0x3ff0c6b97cbd7b1e],
    [0x3fe88000022631b9, 0x3feec2470be1f047, 0x3ff0a5456d0b3ee6],
    [0x3fe8a000045f7828, 0x3fef00136c45ba1c, 0x3ff08416af2a0f09],
    [0x3fe8bfffffc686cf, 0x3fef3e57f03c824b, 0x3ff0632c33502220],
    [0x3fe8dffffd8644c6, 0x3fef7d168774261d, 0x3ff04284dd5b3019],
    [0x3fe8fffffe4e7937, 0x3fefbc511a99a641, 0x3ff0221f9f69840b],
    [0x3fe920000435251f, 0x3feffc099eb22390, 0x3ff001fb6f7c51e8],
];

/// glibc's `cij` (uatan.tbl): `x_0` and the coefficients of the Taylor
/// expansion of `atan` about it, for `x_0 ≈ i/256`, `i = 16..256`.
#[rustfmt::skip]
const ATAN_CIJ: [[u64; 7]; 241] = [
    [0x3fb0400665e0244e, 0x3fb03a737b53dd20, 0x3fefdf1fcf5cfb72, 0xbfb01eb3ce2ae4c2, 0xbfd4d29edd58a40d, 0x3fafda4ad907a18a, 0x3fc814df4df65b18],
    [0x3fb0fffdb9b88cd8, 0x3fb0f99c63645300, 0x3fefdc08a3ded30f, 0xbfb0d9dc669c1aed, 0xbfd4c669f7138de2, 0x3fb0a12f29d085a7, 0x3fc7f0eecfd48d20],
    [0x3fb1fff15a73d4f1, 0x3fb1f85f2bee2040, 0x3fefd7b342b56d31, 0xbfb1d2b7b69dea40, 0xbfd4b5523922ecc9, 0x3fb18f93522b1a04, 0x3fc7bead5660f061],
    [0x3fb2fffdb2524aa2, 0x3fb2f716e71790a0, 0x3fefd31f53b496a4, 0xbfb2cad84aab7374, 0xbfd4a34b58dd2fb2, 0x3fb27c0ad0cecc18, 0x3fc789d25d2743d7],
    [0x3fb3fffe0573f3ac, 0x3fb3f59d1702f6a0, 0x3fefce4db071acc2, 0xbfb3c20f64db3686, 0xbfd49059eb3bfe93, 0x3fb36659caf74fed, 0x3fc752691c011fb0],
    [0x3fb4ffef894384d6, 0x3fb4f3ed0ce204c0, 0x3fefc93ea8ea5a01, 0xbfb4b84f7b5457c9, 0xbfd47c807401f2f9, 0x3fb44e64b4f67209, 0x3fc7187d4c540b77],
    [0x3fb5fff8df406528, 0x3fb5f22b3c73d820, 0x3fefc3f1b1f60f13, 0xbfb5adb2cb7fa73b, 0xbfd467be2b1eb555, 0x3fb5343599edc463, 0x3fc6dc1b238f5059],
    [0x3fb7000f8c4f0d56, 0x3fb6f04b495a2fa0, 0x3fefbe67340dce97, 0xbfb6a2244d98e1ad, 0xbfd4521614064df1, 0x3fb617aa2ba78a66, 0x3fc69d4f50a3d7ac],
    [0x3fb8000fbb4057cf, 0x3fb7ee27be2cd3a0, 0x3fefb8a039ec9246, 0xbfb7957731d9c773, 0xbfd43b8db6dc7d72, 0x3fb6f88ad69547df, 0x3fc65c26f633ce8c],
    [0x3fb8fff239cf2b7f, 0x3fb8ebb79f979e80, 0x3fefb29d435506e1, 0xbfb8879a69b9cdb5, 0xbfd4242885feafa9, 0x3fb7d6bab6191a0e, 0x3fc618afa7cb8bb5],
    [0x3fb9fff96e2f0772, 0x3fb9e93ad32a9480, 0x3fefac5d04a3ec40, 0xbfb978c253f6ea97, 0xbfd40be3089c36f6, 0x3fb8b25c885aeb77, 0x3fc5d2f763cadce1],
    [0x3fbb00026316b097, 0x3fbae68cce24cc00, 0x3fefa5e0938c5c66, 0xbfba68c376f14e4b, 0xbfd3f2c31696cd7c, 0x3fb98b3b722a2cb4, 0x3fc58b0c9067ad62],
    [0x3fbc0008604f58b1, 0x3fbbe3a705650780, 0x3fef9f285a7a2773, 0xbfbb578f3d5ac0a4, 0xbfd3d8cbf767119f, 0x3fba613dc7e31b88, 0x3fc540fdf5594565],
    [0x3fbd00026cca4eba, 0x3fbce07ec1298a80, 0x3fef9834e8d36c4a, 0xbfbc45135bcac5fe, 0xbfd3be018b5236f1, 0x3fbb34472e991970, 0x3fc4f4dab8adb373],
    [0x3fbdfff4b2b47fca, 0x3fbddd164a051d80, 0x3fef910678dcc895, 0xbfbd3149f0966844, 0xbfd3a266744f9a5f, 0x3fbc0446edb7f27a, 0x3fc4a6b2583f9eca],
    [0x3fbf000aa9a05be0, 0x3fbed996a3bda540, 0x3fef899c1b8ba97f, 0xbfbe1c512287a677, 0xbfd385f8edc130bb, 0x3fbcd14bf306ff50, 0x3fc45694a667a72b],
    [0x3fbffffaba8f63de, 0x3fbfd5b569fe4780, 0x3fef81f84863dc7d, 0xbfbf05dbd1518706, 0xbfd368c44687a69c, 0x3fbd9b081b3868da, 0x3fc40491c345adfc],
    [0x3fc07ffa6eccada8, 0x3fc068d00a396400, 0x3fef7a19f1fcfc6b, 0xbfbfee0c861df0df, 0xbfd34ac65a586c0c, 0x3fbe618f189d637a, 0x3fc3b0ba195779d4],
    [0x3fc1000333432713, 0x3fc0e6b0f203d1a0, 0x3fef7200fe0eb463, 0xbfc06a72e15cb19a, 0xbfd32c00b8db761e, 0x3fbf24d8a11f5e3e, 0x3fc35b1e569e85dd],
    [0x3fc17ffcda1c4811, 0x3fc1646229ebda00, 0x3fef69af7d558737, 0xbfc0dd170b33969b, 0xbfd30c7d33ac50d1, 0x3fbfe4aa9be43f0f, 0x3fc303cf692539cb],
    [0x3fc1ffff3cca418d, 0x3fc1e1fa3b978ea0, 0x3fef612445d421a9, 0xbfc14f03acac8aa8, 0xbfd2ec3962e675a3, 0x3fc0508c2fa6b426, 0x3fc2aade780a6467],
    [0x3fc27ff7d9c78922, 0x3fc25f661b91e640, 0x3fef5860f52e192c, 0xbfc1c023e5de2394, 0xbfd2cb3d6bee0abd, 0x3fc0acfb5e075c1a, 0x3fc2505cdffe453a],
    [0x3fc2fff7a1fc1aaa, 0x3fc2dcb583257c40, 0x3fef4f64c719b6fb, 0xbfc2308261514083, 0xbfd2a9887f7b72d5, 0x3fc107a77c887402, 0x3fc1f45c2c3cd6d1],
    [0x3fc380059d78e15e, 0x3fc359ee6ac98ee0, 0x3fef462f944cec16, 0xbfc2a020d85b87a9, 0xbfd2871c2e4ab369, 0x3fc1608dc31a65d9, 0x3fc196ee130bbe50],
    [0x3fc400049f431b1a, 0x3fc3d6f36bd65360, 0x3fef3cc3dd99b68a, 0xbfc30ee1b3dd00ed, 0xbfd26403f8482664, 0x3fc1b792fe136626, 0x3fc138246eac7440],
    [0x3fc48004e01d95a1, 0x3fc453d386f00cc0, 0x3fef3320e3970539, 0xbfc37ccf0a5279aa, 0xbfd2403f3b151d5d, 0x3fc20cbbe331c9e6, 0x3fc0d81139e3f097],
    [0x3fc4fff7aa9382dd, 0x3fc4d07f8c590a80, 0x3fef294834df28e0, 0xbfc3e9d85b43915c, 0xbfd21bd5eb8845a2, 0x3fc25ff8ac6ac8ad, 0x3fc076c688ed96ca],
    [0x3fc58006352408be, 0x3fc54d1ec39a73e0, 0x3fef1f3709ae009c, 0xbfc4561cb9be8550, 0xbfd1f6c00053f52e, 0x3fc2b15def783be9, 0x3fc014568615239b],
    [0x3fc5ffff2b193f81, 0x3fc5c9804f73e000, 0x3fef14f1ae110e29, 0xbfc4c16e9098b3d2, 0xbfd1d10f8f058241, 0x3fc300c6a14fa897, 0x3fbf61a6d56607c0],
    [0x3fc680084460e6e1, 0x3fc645c804a55e20, 0x3fef0a758fa36ec5, 0xbfc52be9d62fa883, 0xbfd1aabd69a74048, 0x3fc34e451679eb02, 0x3fbe989ef7c14c3d],
    [0x3fc6fffb9e99a846, 0x3fc6c1d04b35fd40, 0x3feeffc63ef8ef95, 0xbfc5956b76a2fe63, 0xbfd183d8ddc78ddf, 0x3fc399bdac606d66, 0x3fbdcdba070d286a],
    [0x3fc780080ffcd490, 0x3fc73dc5b55758e0, 0x3feef4e0457e2065, 0xbfc5fe167d6ff9bc, 0xbfd15c579fadd384, 0x3fc3e34773e52d32, 0x3fbd011c9a65ae4b],
    [0x3fc80006148e79c1, 0x3fc7b9812b7f8ca0, 0x3feee9c7701687ed, 0xbfc665c70e1ef36d, 0xbfd13449ccbcbdab, 0x3fc42ac75c71b3e8, 0x3fbc32eb3e81980e],
    [0x3fc880060f487c17, 0x3fc83511bc0e3640, 0x3feede7ad2d55329, 0xbfc6cc8737e644ba, 0xbfd10bae60597557, 0x3fc4704313e26fbe, 0x3fbb634a6fb18bf4],
    [0x3fc90004d3518d76, 0x3fc8b0738874c100, 0x3feed2fb2ed6673b, 0xbfc732512a6ebac3, 0xbfd0e28a6924232f, 0x3fc4b3b573bcc03f, 0x3fba925e8c72507f],
    [0x3fc97fffd2f20d5c, 0x3fc92ba351af5920, 0x3feec7493d32449f, 0xbfc7971fc308255f, 0xbfd0b8e2d572d28f, 0x3fc4f51a337448fe, 0x3fb9c04bcfcbc620],
    [0x3fca0005bf80f060, 0x3fc9a6ae6e9e8960, 0x3feebb641ef200e7, 0xbfc7fafb6e96e5c1, 0xbfd08eb6ec6ad647, 0x3fc53475f53d0ba6, 0x3fb8ed364433c20e],
    [0x3fca7ff7deeca8e4, 0x3fca2176948578e0, 0x3feeaf4f328ff98b, 0xbfc85dc958149b1c, 0xbfd06414f933a1ab, 0x3fc571b760c45a8f, 0x3fb81941be58c308],
    [0x3fcaffff7defd553, 0x3fca9c229eba6b80, 0x3feea30710a85e10, 0xbfc8bfa67f9dea61, 0xbfd038f35a474e8f, 0x3fc5acf030c225d2, 0x3fb74491d062812f],
    [0x3fcb7ffe669932a5, 0x3fcb1694cff6dfe0, 0x3fee968f1921d387, 0xbfc92078e075d95a, 0xbfd00d60526793c4, 0x3fc5e61073842a52, 0x3fb66f49c5331d5a],
    [0x3fcbfff9b44759f3, 0x3fcb90d15073a2a0, 0x3fee89e756598313, 0xbfc98041cfb9203d, 0xbfcfc2bcbed91b37, 0x3fc61d196d4fc2fc, 0x3fb5998c9411537e],
    [0x3fcc80075568f3ec, 0x3fcc0aec4a31dbe0, 0x3fee7d0e18f270a8, 0xbfc9df0ef522b132, 0xbfcf69d42179c242, 0x3fc6521336646fcd, 0x3fb4c37cdc699095],
    [0x3fccfff8601a799f, 0x3fcc84b849db66a0, 0x3fee7008a0ee780e, 0xbfca3cbb3a403934, 0xbfcf102fd490be32, 0x3fc684ea037d4137, 0x3fb3ed3cd9ec855a],
    [0x3fcd7ff97bbf1497, 0x3fccfe5f1e008ce0, 0x3fee62d2f04615c7, 0xbfca996515aade2c, 0xbfceb5b90b44b682, 0x3fc6b5af92ec8d57, 0x3fb316ee60d831ae],
    [0x3fce000840209b20, 0x3fcd77ddb145a760, 0x3fee556dbe1dfdf1, 0xbfcaf5082186af0f, 0xbfce5a799420489d, 0x3fc6e462454feb2c, 0x3fb240b2d2945a8c],
    [0x3fce8000c0ae943c, 0x3fcdf1113ca10100, 0x3fee47dd59e7308b, 0xbfcb4f889439f69f, 0xbfcdfe93798de600, 0x3fc710f58f267389, 0x3fb16aab1a8a373e],
    [0x3fcf00036d532803, 0x3fce6a17cb4e5c80, 0x3fee3a1ee3d0f6c2, 0xbfcba8fb6e31f768, 0xbfcda1f7e6a382e3, 0x3fc73b75b36ac4c0, 0x3fb094f7a3470b0a],
    [0x3fcf7ffa48b8afc3, 0x3fcee2dbe1654560, 0x3fee2c3543f2ab37, 0xbfcc014f598207d6, 0xbfcd44bf1efe809a, 0x3fc763dc698a561e, 0x3faf7f70a7cf78a3],
    [0x3fd00002eb334fae, 0x3fcf5b7b77ab25e0, 0x3fee1e1d78a5c127, 0xbfcc5898c555d571, 0xbfcce6d9b706cf86, 0x3fc78a350823f643, 0x3fadd6190b9118e8],
    [0x3fd03ffca8af86fe, 0x3fcfd3cbb53a0c00, 0x3fee0fdcfdcbac8b, 0xbfccaeb76c3246ff, 0xbfcc8870d6e19ad3, 0x3fc7ae73d2c48e91, 0x3fac2e260510fdb0],
    [0x3fd07ffcd38984b7, 0x3fd025f75732d4a0, 0x3fee017049c17ab3, 0xbfcd03c29afe5028, 0xbfcc29719a2c1833, 0x3fc7d0a569041dcf, 0x3faa87d3f497c653],
    [0x3fd0bfff1ed2add7, 0x3fd061edcd7f7420, 0x3fedf2d8da96b750, 0xbfcd57b2c777881e, 0xbfcbc9ea8692b503, 0x3fc7f0c942abf9e7, 0x3fa8e35e04b42bb4],
    [0x3fd10003a8515cda, 0x3fd09dc9027416a0, 0x3fede41734899950, 0xbfcdaa867983ede4, 0xbfcb69e3999706b6, 0x3fc80ee1b0f126db, 0x3fa740fe17ee9bab],
    [0x3fd14001f3af9cc5, 0x3fd0d980b6e1aba0, 0x3fedd52de0412681, 0xbfcdfc316863b28b, 0xbfcb0971c55b8d5a, 0x3fc82aeda6731aac, 0x3fa5a0ecc73bd8f0],
    [0x3fd18003b6122509, 0x3fd1151daa1e67a0, 0x3fedc61b2e0c1f32, 0xbfce4cbeb9ba6b7e, 0xbfcaa88e90c2431c, 0x3fc844f48bcbda5e, 0x3fa4036150e585ff],
    [0x3fd1bfffa6a2a153, 0x3fd15096e7a18dc0, 0x3fedb6e1e1218f3f, 0xbfce9c219621d6a2, 0xbfca475022627b04, 0x3fc85cf5ff8b908e, 0x3fa268919833c0d6],
    [0x3fd1fffd2d345aaf, 0x3fd18bf3053bf760, 0x3feda780cc3acb29, 0xbfceea622aa756ae, 0xbfc9e5b347ed9793, 0x3fc872f887ab542a, 0x3fa0d0b2158e9e9a],
    [0x3fd23ffcf14cf05a, 0x3fd1c7324d568460, 0x3fed97f855f32d3d, 0xbfcf378021d457c8, 0xbfc983bef065b845, 0x3fc886fffba70cd8, 0x3f9e77ebaeb85ccc],
    [0x3fd27ffe0bae6fc9, 0x3fd202539a27c160, 0x3fed88494619176e, 0xbfcf83795c0ac9ec, 0xbfc9217c5e645195, 0x3fc8990ff4264515, 0x3f9b551ce6b92e65],
    [0x3fd2c001a297a7de, 0x3fd23d57acb927c0, 0x3fed7873e4958fb6, 0xbfcfce4e43572249, 0xbfc8bef19f3560f3, 0x3fc8a92cdf7f0e5b, 0x3f983958116f3b19],
    [0x3fd2fffe7267616a, 0x3fd27835b2f378c0, 0x3fed687b13906586, 0xbfd00bf9afda1a0f, 0xbfc85c34c197ad7d, 0x3fc8b7591e99f0a7, 0x3f9524fa6525c365],
    [0x3fd33ffe48153b20, 0x3fd2b2f66a2fdcc0, 0x3fed585cf827fbe4, 0xbfd03039b45a6918, 0xbfc7f93e5dfc3f72, 0x3fc8c39bc5210022, 0x3f92185e168fb62e],
    [0x3fd380038122579a, 0x3fd2ed9baf6ec1e0, 0x3fed4819872f20d3, 0xbfd053e81f4c1031, 0xbfc79612621ffd79, 0x3fc8cdf9db9d9dfc, 0x3f8e27b480c6852f],
    [0x3fd3c0033ef39141, 0x3fd3281b4668c700, 0x3fed37b418590d1a, 0xbfd076fea3ef2560, 0xbfc732c93033287a, 0x3fc8d676ca2e5458, 0x3f882f85d80944b1],
    [0x3fd4000163fa0e31, 0x3fd362787b565000, 0x3fed272c47a813da, 0xbfd0997f493b9d88, 0xbfc6cf643da9fe3c, 0x3fc8dd18c1cd3331, 0x3f8248d1f70f6e07],
    [0x3fd4400374071092, 0x3fd39cb80f0a4000, 0x3fed16813ba47a6b, 0xbfd0bb6cd8788947, 0xbfc66be2589596a6, 0x3fc8e1e5c9b3ec1e, 0x3f78e868d20fab86],
    [0x3fd48000c880f200, 0x3fd3d6d1deffb460, 0x3fed05b5cadc576c, 0xbfd0dcc2a1d352c2, 0xbfc608583d7d2574, 0x3fc8e4e303208bc0, 0x3f6ac9096379e732],
    [0x3fd4c0004d97d2cb, 0x3fd410cbf3a2e220, 0x3fecf4c8bb7ed511, 0xbfd0fd8437766a49, 0xbfc5a4c25aabc13c, 0x3fc8e616c80dac4b, 0x3f4038aab04695c2],
    [0x3fd4fffd9397539f, 0x3fd44aa206a7dec0, 0x3fece3bbcf479dde, 0xbfd11daf4d122984, 0xbfc5412eb1024df0, 0x3fc8e5871b2c560d, 0xbf625da8951c088d],
    [0x3fd53ffff304715f, 0x3fd4845a791f3900, 0x3fecd28da45e0fd8, 0xbfd13d478d61f221, 0xbfc4dd98d3e9bb99, 0x3fc8e33a0f181507, 0xbf743c33d08bd25c],
    [0x3fd58002e88ea386, 0x3fd4bdf0f575d6c0, 0x3fecc14002035609, 0xbfd15c4ab808071e, 0xbfc47a0eb2945fcf, 0x3fc8df35fc056447, 0xbf7f2011b00a45cd],
    [0x3fd5bffd70f4d590, 0x3fd4f75d284d7ae0, 0x3fecafd5f2de98b6, 0xbfd17ab4a2b42f42, 0xbfc416a51c285a92, 0x3fc8d982511d6c5a, 0xbf84ecc177008605],
    [0x3fd5fffdb70d6e53, 0x3fd530ab8e2ff500, 0x3fec9e4c32d2429d, 0xbfd1988c35190681, 0xbfc3b34cbf748319, 0x3fc8d22498d3a613, 0xbf8a33d4aa295f9f],
    [0x3fd63ffc5c7399e2, 0x3fd569d54f022e80, 0x3fec8ca558dd180f, 0xbfd1b5ce1d701de4, 0xbfc35017a7806a5a, 0x3fc8c92456c01cf9, 0xbf8f64d9942059e1],
    [0x3fd67ffd9a1ac7d2, 0x3fd5a2ddf50031e0, 0x3fec7ae0ceff6deb, 0xbfd1d27c7c8c245b, 0xbfc2ed05c6aa933f, 0x3fc8be87ddc5cf1f, 0xbf923fb6d594386f],
    [0x3fd6bffd6f7b9353, 0x3fd5dbc1b4e066c0, 0x3fec6900456b591a, 0xbfd1ee95c2d6d0aa, 0xbfc28a23b11086f7, 0x3fc8b256dde22d5a, 0xbf94c19a489d85a4],
    [0x3fd6fffbf02a83e4, 0x3fd614806a237dc0, 0x3fec57044cc81773, 0xbfd20a1a4b9029ca, 0xbfc2277789f5fb1c, 0x3fc8a4989b09e911, 0xbf9737ec130d419a],
    [0x3fd73ffe128c213a, 0x3fd64d1e42499480, 0x3fec44ec129c0d30, 0xbfd2250c83787259, 0xbfc1c4ffd55be4fc, 0x3fc8955336b2d603, 0xbf99a2842e43df46],
    [0x3fd77ffbea0cdc7a, 0x3fd6859405b0e220, 0x3fec32ba687132c0, 0xbfd23f697273497e, 0xbfc162cecd39b037, 0x3fc8848ffa930aaf, 0xbf9c013da4554412],
    [0x3fd7c003f18edab8, 0x3fd6bdee4127bee0, 0x3fec206bc01607bd, 0xbfd259375fee2f42, 0xbfc100d4307761e1, 0x3fc872525dfec556, 0xbf9e53f67958f973],
    [0x3fd7fffd41f35c4c, 0x3fd6f616da6607a0, 0x3fec0e07cddc8437, 0xbfd2726cbfb4daea, 0xbfc09f3be0db1472, 0x3fc85ea92a95aa1b, 0xbfa04d47d872cfa2],
    [0x3fd8400326c7c46b, 0x3fd72e2596b8be00, 0x3febfb874cdedf38, 0xbfd28b14d09404f3, 0xbfc03de1e7fb61f2, 0x3fc84993acb33be9, 0xbfa16a769b1de607],
    [0x3fd88003ca90b179, 0x3fd7660aa104a220, 0x3febe8eff236e2f6, 0xbfd2a32919a94ddf, 0xbfbfb9ce0856a081, 0x3fc8331f33f70280, 0xbfa2817af01308cc],
    [0x3fd8c003e9692fd5, 0x3fd79dc9f0b2cb00, 0x3febd640f2966495, 0xbfd2baabfd6ec2ea, 0xbfbef892e08e9c2d, 0x3fc81b52031873e3, 0xbfa39249ac12113d],
    [0x3fd8fffe35be5c5f, 0x3fd7d55ebdccdfc0, 0x3febc37c6eabcf77, 0xbfd2d19c2d74f445, 0xbfbe382ce63f2cdb, 0x3fc802360e6fe2ae, 0xbfa49cd90e66ab41],
    [0x3fd94002aa8974cd, 0x3fd80cd6b8afd880, 0x3febb09e4468ccba, 0xbfd2e7ffec84e686, 0xbfbd787688c659e8, 0x3fc7e7ccc2f15460, 0xbfa5a120b410d3ed],
    [0x3fd98002e08efdea, 0x3fd8442534856920, 0x3feb9dab3f290478, 0xbfd2fdd2bb81edef, 0xbfbcb9a531e68398, 0x3fc7cc23c2dbb11b, 0xbfa69f1998467e78],
    [0x3fd9c00275294b6b, 0x3fd87b4d299f6200, 0x3feb8aa2de96cf1f, 0xbfd313168c4d45d2, 0xbfbbfbb7edce4dba, 0x3fc7af418907fec9, 0xbfa796be07419f55],
    [0x3fda0002f3e490ec, 0x3fd8b24fc21a4500, 0x3feb77853b5ef7dd, 0xbfd327cc8eae70cd, 0xbfbb3eb3d49e40da, 0x3fc7912d4d93f7ea, 0xbfa888099e21606a],
    [0x3fda3fff458461b6, 0x3fd8e9287754d2c0, 0x3feb64546a0daf0e, 0xbfd33bf3dc2a9a3f, 0xbfba82b14917d003, 0x3fc771f17c7566cf, 0xbfa972f93d700dd8],
    [0x3fda800287e12aae, 0x3fd91fe0a5dfd000, 0x3feb510da0d82e05, 0xbfd34f90a76ad312, 0xbfb9c798deec35ad, 0x3fc751908a0ef43e, 0xbfaa578b0872efc8],
    [0x3fdac00149a86c84, 0x3fd9566e5c4516e0, 0x3feb3db4dd03f6b6, 0xbfd362a0291c1f82, 0xbfb90d9503f6df60, 0x3fc7301825091e92, 0xbfab35be577a022b],
    [0x3fdaffff2f4cc2e1, 0x3fd98cd494226540, 0x3feb2a499297200a, 0xbfd375245153fd01, 0xbfb854a3ae3de27e, 0x3fc70d8e7eb3f331, 0xbfac0d93b6ad570e],
    [0x3fdb4000c2f3711e, 0x3fd9c31701cdc4c0, 0x3feb16caea63781b, 0xbfd3871f3665b649, 0xbfb79cc03f70fbc6, 0x3fc6e9f9061dfc2e, 0xbfacdf0cd837f9c3],
    [0x3fdb8000a777e180, 0x3fd9f930f3748f20, 0x3feb033b0fb0162a, 0xbfd3989025978cab, 0xbfb6e6025c765aab, 0x3fc6c5629c16d678, 0xbfadaa2c92a16ebf],
    [0x3fdbbffd087e14ed, 0x3fda2f20bf0ddb00, 0x3feaef9b1cce6e94, 0xbfd3a9778b73e3c3, 0xbfb6307709efd1cc, 0x3fc69fd458408d3a, 0xbfae6ef6d2e48013],
    [0x3fdc0000f0086783, 0x3fda64ef8d448080, 0x3feadbe835990b5a, 0xbfd3b9d927241b86, 0xbfb57c06c20e4001, 0x3fc6794f90e6c8ab, 0xbfaf2d709a630a27],
    [0x3fdc4001863e58f8, 0x3fda9a941c3a1ba0, 0x3feac82635ed7dd2, 0xbfd3c9b30c075b50, 0xbfb4c8d7a429793c, 0x3fc651e295903c22, 0xbfafe59ff0f8b649],
    [0x3fdc7ffc6c62c3bf, 0x3fdad00c580a5840, 0x3feab45662d1d808, 0xbfd3d905acbb06ec, 0xbfb416f7421e42dc, 0x3fc62996e5608efd, 0xbfb04bc5f14b649a],
    [0x3fdcc00234b2a209, 0x3fdb0565f68f3b40, 0x3feaa0741e3dc946, 0xbfd3e7d5e2db674e, 0xbfb3663ea4833ffe, 0x3fc60069c4f0392b, 0xbfb0a19e38b10201],
    [0x3fdcfffcaac5f9f9, 0x3fdb3a8e59c45cc0, 0x3fea8c86d2389c24, 0xbfd3f61f8362b2cb, 0xbfb2b6f1c6c746a6, 0x3fc5d671426d2946, 0xbfb0f45d4981ce75],
    [0x3fdd40040d800c64, 0x3fdb6f9988af6580, 0x3fea78877498ced2, 0xbfd403e8ef8975c0, 0xbfb208d4bea81e2b, 0x3fc5aba5283ffa4e, 0xbfb1440811705130],
    [0x3fdd7ffeb0e64500, 0x3fdba4722324e140, 0x3fea647e8c5ad680, 0xbfd4112da03f042d, 0xbfb15c339580389c, 0x3fc5801e49d9889e, 0xbfb190a3ef96554f],
    [0x3fddbffe2dfcf4eb, 0x3fdbd9269f1d27a0, 0x3fea50671ac286ca, 0xbfd41df2590a4de1, 0xbfb0b0e48bd1efa5, 0x3fc553d8702506d0, 0xbfb1da36ada415a6],
    [0x3fddfffd8a34bbc2, 0x3fdc0db2c4f7a2c0, 0x3fea3c432ef70bb3, 0xbfd42a3716ee647c, 0xbfb006fadb6270bb, 0x3fc526de86f08de6, 0xbfb220c67e5061fb],
    [0x3fde3ffdd26415c0, 0x3fdc421758282940, 0x3fea2812f391ddcb, 0xbfd435fd18eddf0a, 0xbfaebcf288a589af, 0x3fc4f9374cf96163, 0xbfb26459f6a18481],
    [0x3fde7fff37f72672, 0x3fdc765467aa3dc0, 0x3fea13d6d6ce86b3, 0xbfd4414574037e91, 0xbfad6ec93b2cc445, 0x3fc4caea0564f101, 0xbfb2a4f80c49cd64],
    [0x3fdebffda11bc00f, 0x3fdcaa6685e23660, 0x3fe9ff90a25c2396, 0xbfd44c108a64724f, 0xbfac23992f871e82, 0x3fc49c010afbfb85, 0xbfb2e2a80f0ff3fe],
    [0x3fdeffff3313756d, 0x3fdcde529d30cc20, 0x3fe9eb3edff9491f, 0xbfd456607e6abaae, 0xbfaadb4c3e8aa98d, 0x3fc46c7f25d8ff7d, 0xbfb31d71a71d448d],
    [0x3fdf4001914b856e, 0x3fdd1216aac1bb20, 0x3fe9d6e2c9bc4315, 0xbfd46036004e7e91, 0xbfa995f7fb901f89, 0x3fc43c6d3f5be04a, 0xbfb3555cce8abf92],
    [0x3fdf8003cd144428, 0x3fdd45b1d93e9640, 0x3fe9c27d256fdfeb, 0xbfd4699209f7c145, 0xbfa853a9ed521174, 0x3fc40bd32b27751f, 0xbfb38a71cfa5c5f2],
    [0x3fdfc00200545bd9, 0x3fdd7920f536d960, 0x3fe9ae0faae99ea5, 0xbfd4727538dd66f4, 0xbfa7147db5484f74, 0x3fc3dabaf8efc373, 0xbfb3bcb93ea6b864],
    [0x3fdffffbda6f2aa8, 0x3fddac63b420faa0, 0x3fe9999aed4d0cab, 0xbfd47ae0bfcc6072, 0xbfa5d87c25bf7a4a, 0x3fc3a92bf5999ee5, 0xbfb3ec3bf7f09d08],
    [0x3fe01fffa65118c8, 0x3fdddf852bf70c00, 0x3fe9851aecd72ae5, 0xbfd482d78f5794c5, 0xbfa49f682e4a020b, 0x3fc3772225a156da, 0xbfb4190319f58064],
    [0x3fe040019c0b0556, 0x3fde127dfa2ba200, 0x3fe9709308c17a55, 0xbfd48a59957a7efd, 0xbfa369762648f2bb, 0x3fc344ab592569b1, 0xbfb4431803752ddb],
    [0x3fe05fffc24501db, 0x3fde4547a495bcc0, 0x3fe95c064f225b79, 0xbfd491672163f5b8, 0xbfa236d34b79b89f, 0x3fc311d4b530b7be, 0xbfb46a844d931476],
    [0x3fe07ffe865125fc, 0x3fde77e92a5fad60, 0x3fe947725c13b0ea, 0xbfd498026f33abca, 0xbfa1075ade947c6b, 0x3fc2de9dd8d5e01b, 0xbfb48f51ca17ca60],
    [0x3fe0a002107eac25, 0x3fdeaa6908243180, 0x3fe932d4f339824b, 0xbfd49e2d7145f475, 0xbf9fb5d800571424, 0x3fc2ab0685d1cf84, 0xbfb4b18a7dbbbabe],
    [0x3fe0bfff7376e5d4, 0x3fdedcb5f79ff560, 0x3fe91e358ee1b492, 0xbfd4a3e749498453, 0xbf9d63e4be685c6f, 0x3fc27726c4b1f032, 0xbfb4d1389e6ecc3a],
    [0x3fe0dffe1715ee2e, 0x3fdf0edb9be1bb80, 0x3fe9098fd993bd60, 0xbfd4a9329b84e907, 0xbf9b185ae07dba5e, 0x3fc242f8f2d7a804, 0xbfb4ee668ddaa340],
    [0x3fe100017f3d776c, 0x3fdf40df6119e100, 0x3fe8f4e1fb44bcfb, 0xbfd4ae1116e3467e, 0xbf98d304cf368422, 0x3fc20e7d736708ae, 0xbfb5091ed7b3658d],
    [0x3fe11ffefd8c7b65, 0x3fdf72b08fd21560, 0x3fe8e0334770fb0a, 0xbfd4b2825c0f6783, 0xbf9694ac7ffe0364, 0x3fc1d9cbe529bf4c, 0xbfb5216c2c73e5f0],
    [0x3fe14000afa3ee71, 0x3fdfa45ee3324d60, 0x3fe8cb7d9ff684df, 0xbfd4b68917add34d, 0xbf945ca367276e70, 0x3fc1a4d9a1fbf3b1, 0xbfb537595fba2374],
    [0x3fe15fff73336187, 0x3fdfd5df3de48d00, 0x3fe8b6c60cbe3546, 0xbfd4ba259b291bcb, 0xbf922b6f5fb712cc, 0x3fc16fb855e28b0b, 0xbfb54af1633f423c],
    [0x3fe17fff6c447b82, 0x3fe0039c0208ecc0, 0x3fe8a20a48f15926, 0xbfd4bd59a5808ac3, 0xbf9000cd5eef6f2a, 0x3fc13a66ebe54aa7, 0xbfb55c3f45420ce4],
    [0x3fe19fffae932b61, 0x3fe01c33e0091bc0, 0x3fe88d4b55664e00, 0xbfd4c026579f5abb, 0xbf8bb9a68797c32a, 0x3fc104ec95d4f64e, 0xbfb56b4e2bbc325e],
    [0x3fe1bfffba12ae50, 0x3fe034b6d3aba020, 0x3fe87889ebdccf04, 0xbfd4c28ce6d463c1, 0xbf877f1cb36211fc, 0x3fc0cf4fb90b11e7, 0xbfb5782952dcbe1a],
    [0x3fe1e0014b459e41, 0x3fe04d262dc05800, 0x3fe863c551625b6a, 0xbfd4c48eaffdd399, 0xbf8351cb603059ca, 0x3fc09992de65d0d9, 0xbfb582dc087bb367],
    [0x3fe2000032306f33, 0x3fe0657ebafb6ce0, 0x3fe84f00a1e2eec3, 0xbfd4c62cb79ec8c6, 0xbf7e6488d95de8d1, 0x3fc063c2661df241, 0xbfb58b71aaa63bad],
    [0x3fe22000d30a486c, 0x3fe07dc3d2165080, 0x3fe83a3966b3e5bf, 0xbfd4c7687de04dee, 0xbf763ff7800f052f, 0x3fc02ddc28f35edd, 0xbfb591f5a351cf91],
    [0x3fe23ffe215e03fc, 0x3fe095f19f380a00, 0x3fe8257348be5f3f, 0xbfd4c8431b793f77, 0xbf6c6e63625993b8, 0x3fbfefdb8c5e4b3b, 0xbfb5967366fe9ca7],
    [0x3fe260006833d65d, 0x3fe0ae0e6496a8c0, 0x3fe810a945b44aa3, 0xbfd4c8be055b407a, 0xbf5920a7ae83f0a4, 0x3fbf83dc860a6a5e, 0xbfb598f670d98ee7],
    [0x3fe28000e82d4d50, 0x3fe0c615095f5300, 0x3fe7fbe01e9337b7, 0xbfd4c8da573c6f6a, 0x3f38b6c7c50f565d, 0x3fbf17dbc9c4b6ca, 0xbfb5998a45d6dae0],
    [0x3fe29fff203b6a0b, 0x3fe0de0530852720, 0x3fe7e7188520538d, 0xbfd4c899668c6963, 0x3f6286ecbeca8ab0, 0x3fbeabe49b6ac5bd, 0xbfb5983a575a9684],
    [0x3fe2c001e91a9d93, 0x3fe0f5e3f7817a20, 0x3fe7d24e63a45d97, 0xbfd4c7fc5f83c46d, 0x3f70e1995d9c800a, 0x3fbe3fe93721a8e0, 0xbfb59512377da840],
    [0x3fe2dfffc6fb4948, 0x3fe10daa4ce36040, 0x3fe7bd883e39011f, 0xbfd4c704b5eae11f, 0x3f786398192c622b, 0x3fbdd412b62ba357, 0xbfb5901d5f0e020e],
    [0x3fe2ffff39cb4eed, 0x3fe1255d0970ad60, 0x3fe7a8c2365b7a9b, 0xbfd4c5b38925f532, 0x3f7fcb03785e3070, 0x3fbd68540eedf3b3, 0xbfb58967479c252a],
    [0x3fe31ffe002e31cb, 0x3fe13cfa81fd3780, 0x3fe793fe1bbe9667, 0xbfd4c40a3046f4c7, 0x3f838bae8f5e6bf1, 0x3fbcfcbd83775c98, 0xbfb580fb62e887ab],
    [0x3fe34000edc7bffd, 0x3fe1548644d05200, 0x3fe77f39244a1da5, 0xbfd4c2099fb764c1, 0x3f8724e2851b0be5, 0x3fbc9147507c76e0, 0xbfb576e519c7f0ab],
    [0x3fe36001ce042830, 0x3fe16bfbc1656ae0, 0x3fe76a77ad3b2b77, 0xbfd4bfb374aac296, 0x3f8ab07005b229c2, 0x3fbc260e87dca54b, 0xbfb56b2fc90df763],
    [0x3fe37ffe89b8fc54, 0x3fe1835977d0ba80, 0x3fe755bb660caa3d, 0xbfd4bd09308bb975, 0x3f8e2e26fe0a1240, 0x3fbbbb2218790f26, 0xbfb55de6c094f3da],
    [0x3fe3a0019b4da842, 0x3fe19aa7100cd140, 0x3fe740fdd801f889, 0xbfd4ba0b2c32c656, 0x3f90cf998eca44a2, 0x3fbb5066c9863443, 0xbfb54f15406672b5],
    [0x3fe3c000ce6b63e8, 0x3fe1b1dd1d0b0ae0, 0x3fe72c45f28670e6, 0xbfd4b6bb92422e2e, 0x3f928141a0d32146, 0x3fbae60637452321, 0xbfb53ec677d91f56],
    [0x3fe3dfff114a2607, 0x3fe1c8fdc6ff6f20, 0x3fe71792206847a7, 0xbfd4b31b669bd306, 0x3f942c3a04ffd28a, 0x3fba7bfde7fc0825, 0xbfb52d0582f471ba],
    [0x3fe3ffffc1da9b7d, 0x3fe1e00b7f2e8840, 0x3fe702e084371133, 0xbfd4af2b8012fbe4, 0x3f95d0b4bfc47f4b, 0x3fba1249d80ab6c5, 0xbfb519dd69a4108d],
    [0x3fe41ffee11d9c33, 0x3fe1f70367c3ec20, 0x3fe6ee34026a76a0, 0xbfd4aaed96514b12, 0x3f976e8307ba2905, 0x3fb9a8fe261a1221, 0xbfb505591d552ba0],
    [0x3fe43ffffa174676, 0x3fe20de80faff860, 0x3fe6d98a9ea6d162, 0xbfd4a6626b927b3b, 0x3f9905d8f84adbb0, 0x3fb94015dd484db5, 0xbfb4ef83783eef44],
    [0x3fe45fff0d457fa4, 0x3fe224b69f675300, 0x3fe6c4e73a093351, 0xbfd4a18bcbf2bff8, 0x3f9a968a84bb8c16, 0x3fb8d7a493fbb975, 0xbfb4d8673b37e4fb],
    [0x3fe47ffe8f910e57, 0x3fe23b70dd92b840, 0x3fe6b04889b04359, 0xbfd49c6a974b07ff, 0x3f9c20be25f20251, 0x3fb86fa882e9673d, 0xbfb4c00f0d12f550],
    [0x3fe4a0017323fc6b, 0x3fe25218e34e3420, 0x3fe69bacf277fe27, 0xbfd496ff7f856aba, 0x3f9da49e9928150c, 0x3fb8081e3eb66a26, 0xbfb4a68578ab06c5],
    [0x3fe4c000b1bf0500, 0x3fe268a9bd8b2c80, 0x3fe6871942abbd42, 0xbfd4914cec74e64a, 0x3f9f21ded0c3eeec, 0x3fb7a1225b30aa05, 0xbfb48bd4ec53ef43],
    [0x3fe4e0011d07207b, 0x3fe27f26da64f7a0, 0x3fe6728aa7cfbeb2, 0xbfd48b533fcbb247, 0x3fa04c60a7354a41, 0x3fb73aaaeff6f27a, 0xbfb47007b81a6bb2],
    [0x3fe4fffe5f36eb46, 0x3fe2958d35ddd180, 0x3fe65e04307b6af3, 0xbfd48514828bb6e6, 0x3fa1048e48993ed9, 0x3fb6d4cb468d7c59, 0xbfb453280d484989],
    [0x3fe520012afdf759, 0x3fe2abe2eb1c3280, 0x3fe649808dc5daad, 0xbfd47e902c11e3b7, 0x3fa1b9ae88e1b343, 0x3fb66f6cff4501bf, 0xbfb4353ffcd6b8de],
    [0x3fe54001dfdb2423, 0x3fe2c222ab0402c0, 0x3fe63504e7e657fb, 0xbfd477c8eee53fa9, 0x3fa26b9a696cd845, 0x3fb60aad6a3aa6ef, 0xbfb416597704e1f4],
    [0x3fe55ffe72d2a74f, 0x3fe2d84b16be7240, 0x3fe62092ce54aede, 0xbfd470c07b764156, 0x3fa31a4c4d9abee7, 0x3fb5a697a899a63d, 0xbfb3f67e49fa7fb1],
    [0x3fe58000ee716c33, 0x3fe2ee63284f3fe0, 0x3fe60c24181c5720, 0xbfd46975c383b0c1, 0x3fa3c5ffc40a1a5a, 0x3fb543110b7b3b72, 0xbfb3d5b821700401],
    [0x3fe59fff9825cd2a, 0x3fe304642defcf40, 0x3fe5f7bf3c14a317, 0xbfd461ec227a4cde, 0x3fa46e856da8d837, 0x3fb4e03c6162f4c8, 0xbfb3b410857f5976],
    [0x3fe5bffdfe2a42cd, 0x3fe31a50a5110dc0, 0x3fe5e36233cf1268, 0xbfd45a23f68b7dbc, 0x3fa513f5de40f0e9, 0x3fb47e12de05901e, 0xbfb39190da5cabb5],
    [0x3fe5e00057330799, 0x3fe3302b75253480, 0x3fe5cf0a901da45a, 0xbfd4521d552754cf, 0x3fa5b66bbbf000bb, 0x3fb41c8bd2baf7b2, 0xbfb36e425f53241a],
    [0x3fe600014d6055da, 0x3fe345f0ff2eda60, 0x3fe5babbf2ea5900, 0xbfd449dab2008754, 0x3fa655d118f56fbb, 0x3fb3bbbb89a0c1b2, 0xbfb34a2e2e8d60fc],
    [0x3fe620012c3809cb, 0x3fe35ba1812d5040, 0x3fe5a676671e49e9, 0xbfd4415d230e6216, 0x3fa6f22d6b05c7f7, 0x3fb35ba4cfe6b72b, 0xbfb3255d3c3bfa3b],
    [0x3fe6400087b47ecc, 0x3fe3713d69715580, 0x3fe59239c8fb0e69, 0xbfd438a5a5bd1f6e, 0x3fa78b897f9b13cf, 0x3fb2fc4974f57c8f, 0xbfb2ffd8566caaca],
    [0x3fe66000a746397f, 0x3fe386c59d968940, 0x3fe57e0583073c58, 0xbfd42fb4fe3d0083, 0x3fa821f14b9e1eeb, 0x3fb29da91952ee82, 0xbfb2d9a8245866a8],
    [0x3fe68000e4e3094b, 0x3fe39c39b5fe3900, 0x3fe569da36dd131e, 0xbfd4268c74778fe0, 0x3fa8b5679ab0310f, 0x3fb23fc8f2e43205, 0xbfb2b2d526483573],
    [0x3fe6a001e2e37787, 0x3fe3b19a27d52620, 0x3fe555b7b5d865cd, 0xbfd41d2cf1600cd3, 0x3fa945f54b79e859, 0x3fb1e2aa46a0b02d, 0xbfb28b67b508a35b],
    [0x3fe6bffe0df4bbfb, 0x3fe3c6e346f2b6e0, 0x3fe541a1b658afbe, 0xbfd41399388da137, 0x3fa9d387e5b3c2ba, 0x3fb18660173397f9, 0xbfb2636801db4945],
    [0x3fe6dfffea406cea, 0x3fe3dc1c1bb3d400, 0x3fe52d91d33ffe8e, 0xbfd409cf36bcffe9, 0x3faa5e54174405af, 0x3fb12acedc041806, 0xbfb23ade160d6557],
    [0x3fe70000ed01ea65, 0x3fe3f14054e51400, 0x3fe5198c5c8b9119, 0xbfd3ffd1f2ea4ff7, 0x3faae643308c81cd, 0x3fb0d00c1960aaf7, 0xbfb211d1d2f50d25],
    [0x3fe7200200d515eb, 0x3fe40650983bb3e0, 0x3fe50590f2175c71, 0xbfd3f5a2361bb15c, 0x3fab6b5f9b536afc, 0x3fb07617a731624d, 0xbfb1e84af1a8c054],
    [0x3fe740011323de6d, 0x3fe41b4b9483e720, 0x3fe4f1a11027ba01, 0xbfd3eb41bb978c8f, 0x3fabeda77765626a, 0x3fb01cf997f58c8a, 0xbfb1be5103074348],
    [0x3fe75fff25cab4ca, 0x3fe430320001d5c0, 0x3fe4ddbc4573fb6c, 0xbfd3e0b141f21d2a, 0x3fac6d25d1bda00f, 0x3faf89625935ee68, 0xbfb193eb6f8e0689],
    [0x3fe77ffe90921f76, 0x3fe445056cc6af00, 0x3fe4c9e14cffbdae, 0xbfd3d5f10b247ec4, 0x3face9ea943f4516, 0x3faeda73f24a8af1, 0xbfb16921776aac42],
    [0x3fe79ffe47b2f83b, 0x3fe459c535c19f20, 0x3fe4b610fc8f20bd, 0xbfd3cb0273df2a0d, 0x3fad63f823c5d6de, 0x3fae2d319c5116ab, 0xbfb13dfa326e2972],
    [0x3fe7bfff2f1e79a9, 0x3fe46e71f84df5c0, 0x3fe4a24af586b1bd, 0xbfd3bfe62ef81e5b, 0x3faddb58738896f0, 0x3fad819a2515de78, 0xbfb1127c9026fdd0],
    [0x3fe7e001973c8d05, 0x3fe4830bf0fb9580, 0x3fe48e8f3466b08e, 0xbfd3b49d1c53a01a, 0x3fae501325103eed, 0x3facd7af5290f4af, 0xbfb0e6af57ef003b],
    [0x3fe7ffff69efc092, 0x3fe4978f431c3800, 0x3fe47ae1a3e1064a, 0xbfd3a92a666c50c4, 0x3faec2194098a4be, 0x3fac2f942eee57e0, 0xbfb0ba99290d5730],
    [0x3fe82001c52b5232, 0x3fe4ac01d2b83340, 0x3fe4673cd31b7cf5, 0xbfd39d8bc67d05f0, 0x3faf31922a81b5d5, 0x3fab891b8aa20e90, 0xbfb08e407adcefd6],
    [0x3fe84000bd4d4e3f, 0x3fe4c05e9b1dbc60, 0x3fe453a5c8d629f7, 0xbfd391c513e9ef47, 0x3faf9e6917383d6b, 0x3faae471278e21b9, 0xbfb061ab9cf54d10],
    [0x3fe860018c869cbd, 0x3fe4d4a8fd2285a0, 0x3fe4401979b82471, 0xbfd385d55c3e2929, 0x3fb0045b7b2c8ff2, 0x3faa417c39d7ca4f, 0xbfb034e0b767b7d4],
    [0x3fe87ffeb5db3710, 0x3fe4e8dd8b93bca0, 0x3fe42c9b66c6e6bf, 0xbfd379bfa32ee2a1, 0x3fb038386187fe0f, 0x3fa9a05a8b3a0b33, 0xbfb007e5caee03a9],
    [0x3fe8a000863c77e3, 0x3fe4fd018fcd1e80, 0x3fe41926a8a8093f, 0xbfd36d81b5ee344d, 0x3fb06adc2841f292, 0x3fa900e42484560b, 0xbfafb58162792f0a],
    [0x3fe8bfff0ed982af, 0x3fe5111016e28ac0, 0x3fe405c0389112ee, 0xbfd3611f89d38dc7, 0x3fb09c3db450b9f7, 0x3fa86342312d0c4a, 0xbfaf5aee3a6ca012],
    [0x3fe8e00002c3aeae, 0x3fe5250cc0ab0a40, 0x3fe3f264c65593c5, 0xbfd35497d82be900, 0x3fb0cc6968546d39, 0x3fa7c759db8499fd, 0xbfaf001d36a32337],
    [0x3fe90000ecbfa97b, 0x3fe538f60e8d4ee0, 0x3fe3df15f4119333, 0xbfd347ec7d2149f4, 0x3fb0fb5efa921d3c, 0x3fa72d3869693e89, 0xbfaea51923a0f5f3],
    [0x3fe91fffd251c01c, 0x3fe54ccad3f3bd20, 0x3fe3cbd51554dd15, 0xbfd33b1f2bc94245, 0x3fb1291f2fc4c3f6, 0x3fa694e81b7a765c, 0xbfae49ec826e86f6],
    [0x3fe94001d90af4e6, 0x3fe5608e4d4ec640, 0x3fe3b89f3445ef72, 0xbfd32e2eb7bbd79a, 0x3fb155b4e401d071, 0x3fa5fe513a256f1c, 0xbfadeea1890ff662],
    [0x3fe9600104fd6c17, 0x3fe5743cd5673c20, 0x3fe3a57809ebc6e2, 0xbfd3211e6da5039c, 0x3fb1811b4e62286b, 0x3fa5699071bece9d, 0xbfad934223911641],
    [0x3fe980002d214b82, 0x3fe587d83b0d6120, 0x3fe3925e01eaac3e, 0xbfd313ee08425504, 0x3fb1ab5a02bdb571, 0x3fa4d6989ebd70b8, 0xbfad37d7f482965a],
    [0x3fe99ffdeb980651, 0x3fe59b5fb16ba7a0, 0x3fe37f5210b1ab7a, 0xbfd3069ef993d676, 0x3fb1d472cded25a8, 0x3fa445702d0abd9a, 0xbfacdc6c56221aa1],
    [0x3fe9bfffe5504053, 0x3fe5aed6b55de6a0, 0x3fe36c50fa91c51e, 0xbfd2f92fbe311e56, 0x3fb1fc705be3af05, 0x3fa3b5fdacd5cdc7, 0xbfac81085adbb9b8],
    [0x3fe9e0016e60a234, 0x3fe5c23a79acd480, 0x3fe3595da5fab2ea, 0xbfd2eba31ddeceea, 0x3fb2235035736518, 0x3fa3285622f9fd28, 0xbfac25b4ce8b2259],
    [0x3fe9ffffb685741b, 0x3fe5d5895ad40460, 0x3fe34679d832b8d3, 0xbfd2ddfb230eda41, 0x3fb24912b23c0ba2, 0x3fa29c854c4e86da, 0xbfabca7a37002a55],
    [0x3fea20019d59b943, 0x3fe5e8c78c187ea0, 0x3fe333a19ede2183, 0xbfd2d035b0043779, 0x3fb26dc37ab9110c, 0x3fa2126c959cfc0e, 0xbfab6f60d556233e],
    [0x3fea3fffbe9e153f, 0x3fe5fbf0a9c08ae0, 0x3fe320d96f7861aa, 0xbfd2c256c2200f18, 0x3fb2915da6795293, 0x3fa18a2b256a8fde, 0xbfab1470a67a4e89],
    [0x3fea5ffe7a23a1ce, 0x3fe60f0763200600, 0x3fe30e1ed13d395e, 0xbfd2b45d44403932, 0x3fb2b3e9c967f013, 0x3fa103ad35d002b8, 0xbfaab9b16496a8f1],
    [0x3fea800157f250b8, 0x3fe6220ddd6453a0, 0x3fe2fb6fcfffcc1e, 0xbfd2a6486f8d8291, 0x3fb2d56f03654cc3, 0x3fa07ee34bb6e7a6, 0xbfaa5f2a87992f03],
    [0x3feaa000dd839d49, 0x3fe634ffb412c9a0, 0x3fe2e8d0e2d59e01, 0xbfd2981c5467cfdd, 0x3fb2f5e8ff1fadb5, 0x3f9ff7d6a3ba803c, 0xbfaa04e346af8db7],
    [0x3feac000770df220, 0x3fe647defef70020, 0x3fe2d640220aff7f, 0xbfd289d836f9e74f, 0x3fb3155ee509140a, 0x3f9ef56b61ab0b7f, 0xbfa9aae298ce391f],
    [0x3feae001125bbe48, 0x3fe65aac57a24d20, 0x3fe2c3bd1bfb3559, 0xbfd27b7c6dde55dd, 0x3fb333d515c4c270, 0x3f9df67a9bac4ecf, 0xbfa9512f363a972b],
    [0x3feafffe7c321839, 0x3fe66d65569b83c0, 0x3fe2b14a53fbf8d9, 0xbfd26d0b9cfa03ce, 0x3fb3514b2caa2e0c, 0x3f9cfb224597be9a, 0xbfa8f7cf99110022],
    [0x3feb1ffe75486924, 0x3fe6800d68cefb40, 0x3fe29ee48e6aa814, 0xbfd25e83e8afa7eb, 0x3fb36dc9fb0e8ac8, 0x3f9c0331ad5d66ca, 0xbfa89ec9fedb1e8b],
    [0x3feb40015fb8deb8, 0x3fe692a4d137c500, 0x3fe28c8babff668e, 0xbfd24fe5d8e71e0a, 0x3fb389551297317a, 0x3f9b0ea31d844655, 0xbfa846246914067d],
    [0x3feb6000386c27b9, 0x3fe6a5278cdf6fc0, 0x3fe27a43c5758db8, 0xbfd2413559cadce0, 0x3fb3a3e9ee34ae91, 0x3f9a1da81c5fff05, 0xbfa7ede49ec8aac6],
    [0x3feb8000d1efddb3, 0x3fe6b7990accb660, 0x3fe268099983aab2, 0xbfd2327076047e08, 0x3fb3bd90f132139b, 0x3f99301058deb3e1, 0xbfa796102d194ce9],
    [0x3feb9ffe42cc4047, 0x3fe6c9f686445e60, 0x3fe255e0069f871f, 0xbfd2239a25461639, 0x3fb3d649a926c127, 0x3f9845fbc5a21f70, 0xbfa73eac68e20be6],
    [0x3febc001951aeaad, 0x3fe6dc453c4e45a0, 0x3fe243c1ff6573b0, 0xbfd214aee38fa7e7, 0x3fb3ee1e5ea1330f, 0x3f975f242bcce6df, 0xbfa6e7be6f3902c5],
    [0x3febdffe6616fe11, 0x3fe6ee7e27106fe0, 0x3fe231b697b587f0, 0xbfd205b5240fef32, 0x3fb4050944eb818c, 0x3f967bde108160f9, 0xbfa6914b271d18ad],
    [0x3febffff54511c72, 0x3fe700a7643bbb40, 0x3fe21fb7e1823c8b, 0xbfd1f6a89a854f7a, 0x3fb41b1571f04837, 0x3f959bd8bbd10f7c, 0xbfa63b5741f03711],
    [0x3fec2000c537593e, 0x3fe712bef36d6400, 0x3fe20dc7f754b2d5, 0xbfd1e78b9d24dbed, 0x3fb4304394f485e0, 0x3f94bf29122a6884, 0xbfa5e5e73d2aa4e9],
    [0x3fec4000ddd35719, 0x3fe724c3d7fa3000, 0x3fe1fbe7f2a8b1bf, 0xbfd1d85fb25dddf6, 0x3fb44495d2e3b20f, 0x3f93e5d67fcc1b30, 0xbfa590ff62d0d00f],
    [0x3fec6000402375b6, 0x3fe736b67dff3720, 0x3fe1ea1786c92387, 0xbfd1c92531ddfc58, 0x3fb4580ff8b6cbc2, 0x3f930fd700ce998e, 0xbfa53ca3cb299e5f],
    [0x3fec7fff19904fe4, 0x3fe748970f395860, 0x3fe1d856a825ba33, 0xbfd1b9dca75e0fc5, 0x3fb46ab579f8fd7d, 0x3f923d23a5a90afe, 0xbfa4e8d85d2f574b],
    [0x3fec9ffef9e2409d, 0x3fe75a6679e7f1c0, 0x3fe1c6a48740d2e9, 0xbfd1aa85f198392c, 0x3fb47c8a808c583a, 0x3f916dac857f2526, 0xbfa495a0d0477576],
    [0x3fecc001e038ef72, 0x3fe76c25e6815140, 0x3fe1b50019bdadf8, 0xbfd19b20b4a469ae, 0x3fb48d9342387ea2, 0x3f90a15f7305baf5, 0xbfa44300acae4e17],
    [0x3fecdffeeb72037f, 0x3fe77dd07a7a4aa0, 0x3fe1a36e4f1f6702, 0xbfd18bb1d0992cf8, 0x3fb49dce5aa4990d, 0x3f8fb0dd63759665, 0xbfa3f0fb4d2f0c0f],
    [0x3fecffffea4839ed, 0x3fe78f6bb17088c0, 0x3fe191e9cf32122f, 0xbfd17c35220400ac, 0x3fb4ad440a159641, 0x3f8e252c80894ca9, 0xbfa39f93df89c265],
    [0x3fed1ffdec3ec8b2, 0x3fe7a0f3c8c6c880, 0x3fe18076729f01d6, 0xbfd16cae98515540, 0x3fb4bbf41b0933ff, 0x3f8c9ff5e09a60cd, 0xbfa34ecd662a5704],
    [0x3fed3fff7084edd4, 0x3fe7b26c5f02f220, 0x3fe16f10b9973206, 0xbfd15d1b9e1e0a54, 0x3fb4c9e4ac2c9a30, 0x3f8b20ddefce76cc, 0xbfa2feaab888bc37],
    [0x3fed5ffe8d728e7c, 0x3fe7c3d2488d7e80, 0x3fe15dbbe622a5a7, 0xbfd14d7fa305ceb2, 0x3fb4d716417bf1c7, 0x3f89a81ee19fe239, 0xbfa2af2e84ddad07],
    [0x3fed7fff70aa3b03, 0x3fe7d527db239580, 0x3fe14c75be4fea01, 0xbfd13dd92ad706aa, 0x3fb4e38db49d32aa, 0x3f88357a37df2b6d, 0xbfa2605b507cd77b],
    [0x3fed9fff1434fba3, 0x3fe7e66b82c8a720, 0x3fe13b3fed9b7fed, 0xbfd12e2a3ac9d646, 0x3fb4ef4ce7b01cf5, 0x3f86c905d25fd52d, 0xbfa21233798666ef],
    [0x3fedbffea8c8de8c, 0x3fe7f79df4a0a520, 0x3fe12a19d7fc2119, 0xbfd11e72c6be19df, 0x3fb4fa57634e1b91, 0x3f8562a647f96df5, 0xbfa1c4b9373af599],
    [0x3fede00026573df5, 0x3fe808c04dbcb960, 0x3fe119027903e4b9, 0xbfd10eb25cdfed06, 0x3fb504b0cca681fa, 0x3f8402386f3cde09, 0xbfa177ee9ba8fa6a],
    [0x3fedfffe35009b66, 0x3fe819cfc2cb5340, 0x3fe107fcb1c942b5, 0xbfd0feec230d7d92, 0x3fb50e5a75c5b4f1, 0x3f82a7e8e3c139d8, 0xbfa12bd593fa642b],
    [0x3fee2000492d4c68, 0x3fe82ad05ccb8680, 0x3fe0f704928e55df, 0xbfd0ef1cee0b0721, 0x3fb51759937bfb74, 0x3f8153592bc9fddb, 0xbfa0e06fea1d1824],
    [0x3fee40009412bb65, 0x3fe83bbf14001a60, 0x3fe0e61d37f485da, 0xbfd0df481b2bd37d, 0x3fb51faf64024d14, 0x3f8004b99b849698, 0xbfa095bf450a2434],
    [0x3fee5fff4758ef2f, 0x3fe84c9c1531c180, 0x3fe0d5468b7fece7, 0xbfd0cf6e105bfe1e, 0x3fb5275ef9c5e03a, 0x3f7d77f217aa1137, 0xbfa04bc52a6891e1],
    [0x3fee8000380f819f, 0x3fe85d6974ccc060, 0x3fe0c47e8f1da5b5, 0xbfd0bf8d62ad700f, 0x3fb52e6c1f3fbc2b, 0x3f7af1c3ee24ad7d, 0xbfa00282fece26c9],
    [0x3feea000a6d8cb7b, 0x3fe86e25d00e3a60, 0x3fe0b3c6ba314d62, 0xbfd0afa7e7cb2d84, 0x3fb534d908e9071f, 0x3f7877044ce5e5c9, 0xbf9f73f40eb7c9d5],
    [0x3feec0005a13ba60, 0x3fe87ed119b163e0, 0x3fe0a31f2ebb7ad7, 0xbfd09fbe33a3fce1, 0x3fb53aa889d9af5d, 0x3f760799f7f7040b, 0xbf9ee456d3f0b3fb],
    [0x3feedfff58f8dd18, 0x3fe88f6b6681ca80, 0x3fe09287ec4360b3, 0xbfd08fd0b7ce07e5, 0x3fb53fdd7bdedd3f, 0x3f73a36670c52e66, 0xbf9e56305dca7315],
    [0x3feeffffbe033400, 0x3fe89ff5dd4d7960, 0x3fe081ffdffe15bd, 0xbfd07fdedae56c0f, 0x3fb5447af84d6f5d, 0x3f714a247982941e, 0xbf9dc98281e68835],
    [0x3fef2001e6b5125d, 0x3fe8b070bbe88160, 0x3fe07186df7122e2, 0xbfd06fe8de905325, 0x3fb54883b5deec7a, 0x3f6df762b4a186d5, 0xbf9d3e4ede20f495],
    [0x3fef3ffdf770e0db, 0x3fe8c0d809e96380, 0x3fe06120f5a576a9, 0xbfd05ff31d2912ff, 0x3fb54bf98cd1001f, 0x3f6970fc6e90dc16, 0xbf9cb496d8eb587e],
    [0x3fef5ffe4e16da33, 0x3fe8d13129bccdc0, 0x3fe050c8d33ba4e9, 0xbfd04ff8d74c83d2, 0x3fb54ee0592bb252, 0x3f64ff617193eeb5, 0xbf9c2c5ba459ac86],
    [0x3fef80004576ff2e, 0x3fe8e17acce443a0, 0x3fe0407fd8a97b6c, 0xbfd03ffbc91b3e55, 0x3fb5513a5f3357f7, 0x3f60a2ba14c92b53, 0xbf9ba59e3e70df71],
    [0x3fef9fff39b6a330, 0x3fe8f1b2a7f515a0, 0x3fe0304863064158, 0xbfd02ffeacbaada8, 0x3fb55309f27448c0, 0x3f58b6d64850006b, 0xbf9b205f742323df],
    [0x3fefc001aa76c0b9, 0x3fe901dc15d66d80, 0x3fe0201f28d9b4aa, 0xbfd01ffea98d4c38, 0x3fb55452089780f8, 0x3f5050b57f35c5bb, 0xbf9a9c9fe19247af],
    [0x3fefdffe39a592ca, 0x3fe911f26d88a780, 0x3fe01008e40c6538, 0xbfd01000d31688de, 0x3fb55514e32f1816, 0x3f402a154e1628d2, 0xbf9a1a5ff4faf5a0],
    [0x3feff8018e92d1b0, 0x3fe91dfb9bb4bf00, 0x3fe003ffb884c5a9, 0xbfd003ff3876a954, 0x3fb555515539ddfb, 0x3f2007e77b95e6c2, 0xbf99b9a718a3ba58],
];
