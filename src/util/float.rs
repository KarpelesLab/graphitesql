//! Pure-`core` floating-point helpers.
//!
//! `f64` methods like `trunc`, `floor`, `round`, `abs`, and `powi` live in
//! `std` (they bottom out in `libm`), so they are unavailable under `#![no_std]`
//! without an external dependency. graphitesql forbids dependencies, so we
//! implement the handful we need here, in safe `core` arithmetic. These cover
//! the magnitudes SQLite cares about and handle NaN/∞ defensively.
//!
//! The transcendental functions behind SQLite's math SQL functions (`exp`,
//! `ln`, `pow`, `sin`, `atan2`, …) are written to return the same bits as the
//! glibc libm the real `sqlite3` calls; the "libm-compatible transcendental
//! functions" section comment explains how each one gets there.

mod ibm;

/// Absolute value.
pub fn abs(x: f64) -> f64 {
    if x < 0.0 { -x } else { x }
}

/// Truncate toward zero.
pub fn trunc(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    // Any |x| >= 2^52 is already integral for f64.
    if abs(x) >= 4_503_599_627_370_496.0 {
        return x;
    }
    let t = (x as i64) as f64;
    // Like C `trunc` (which SQLite's `trunc()` calls), keep the sign of a zero
    // result: `trunc(-0.5)` is `-0.0`.
    if t == 0.0 && x.is_sign_negative() {
        -0.0
    } else {
        t
    }
}

/// Largest integer `<= x`.
pub fn floor(x: f64) -> f64 {
    let t = trunc(x);
    if t > x { t - 1.0 } else { t }
}

/// Round half away from zero (SQLite's `round()` rule).
pub fn round(x: f64) -> f64 {
    if !x.is_finite() {
        return x;
    }
    let bump = if x < 0.0 { -0.5 } else { 0.5 };
    trunc(x + bump)
}

/// IEEE floating remainder: `x - n·y` where `n = trunc(x/y)`, carrying the sign
/// of `x` (matching C `fmod`, which is what SQLite's `mod()` uses).
///
/// The naive `x - trunc(x/y)·y` is wrong whenever `x/y` overflows (e.g.
/// `mod(1e308, 1e-300)` would yield `±∞` instead of the true remainder), so this
/// reduces `|x|` by repeatedly subtracting `y` scaled up by powers of two — an
/// exact, overflow-free long division that reproduces glibc's result bit-for-bit.
pub fn fmod(x: f64, y: f64) -> f64 {
    if y == 0.0 || !x.is_finite() || y.is_nan() {
        return f64::NAN;
    }
    if y.is_infinite() {
        return x;
    }
    let sign = x < 0.0;
    let mut a = abs(x);
    let b = abs(y);
    if a < b {
        return x; // remainder is x itself
    }
    // Subtract the largest `b·2^k <= a` repeatedly. Doubling `b` is exact, and we
    // stop before `scaled + scaled` would exceed `a`, so nothing overflows.
    while a >= b {
        let mut scaled = b;
        while scaled + scaled <= a {
            scaled += scaled;
        }
        a -= scaled;
    }
    if sign { -a } else { a }
}

/// Integer power `base^exp` for small non-negative `exp` (used by `round(x, n)`).
pub fn powi(base: f64, exp: i32) -> f64 {
    if exp < 0 {
        return 1.0 / powi(base, -exp);
    }
    let mut acc = 1.0;
    let mut b = base;
    let mut e = exp as u32;
    while e > 0 {
        if e & 1 == 1 {
            acc *= b;
        }
        b *= b;
        e >>= 1;
    }
    acc
}

/// π.
pub const PI: f64 = core::f64::consts::PI;

/// Smallest integer `>= x`.
pub fn ceil(x: f64) -> f64 {
    -floor(-x)
}

/// Correctly-rounded square root (IEEE `sqrt`, as the hardware instruction
/// glibc uses computes it), via an exact integer square root of the
/// significand. With `std` the hardware instruction itself is used: IEEE
/// square root is correctly rounded, so both give the same bits.
pub fn sqrt(x: f64) -> f64 {
    if x.is_nan() || x < 0.0 {
        return f64::NAN;
    }
    #[cfg(feature = "std")]
    {
        std::primitive::f64::sqrt(x)
    }
    #[cfg(not(feature = "std"))]
    {
        sqrt_soft(x)
    }
}

/// The `no_std` [`sqrt`] (for positive, non-NaN `x`).
#[cfg_attr(feature = "std", allow(dead_code))]
fn sqrt_soft(x: f64) -> f64 {
    if x == 0.0 || !x.is_finite() {
        return x; // ±0 or +∞
    }
    let (_, mut m, mut e) = decompose(x);
    // Normalize the significand to 53 bits, then make the exponent even.
    let lz = m.leading_zeros() as i32 - 11;
    m <<= lz;
    e -= lz;
    if e & 1 != 0 {
        m <<= 1;
        e -= 1;
    }
    // sqrt(m·2^e) = sqrt(n)·2^((e-52)/2) with n = m·2^52 in [2^104, 2^106):
    // its root has 53 bits. Estimate it in floating point (`m` is exact as a
    // double; four Newton steps from the bit-trick seed reach full precision),
    // then settle `s = floor(sqrt(n))` exactly in integers. `sqrt(n)` rounds up
    // iff `n > s² + s` (`(s + 1/2)² = s² + s + 1/4`, so never a tie).
    let f = m as f64;
    let mut y = asd((asu(f) >> 1) + 0x1ff8_0000_0000_0000);
    for _ in 0..4 {
        y = 0.5 * (y + f / y);
    }
    let n = (m as u128) << 52;
    let mut s = (y * 67_108_864.0) as u64; // 2^26
    while (s as u128) * (s as u128) > n {
        s -= 1;
    }
    while ((s + 1) as u128) * ((s + 1) as u128) <= n {
        s += 1;
    }
    let mut q = s + (n - (s as u128) * (s as u128) > s as u128) as u64;
    let mut ee = (e - 52) / 2;
    if q == 1u64 << 53 {
        q >>= 1;
        ee += 1;
    }
    asd((((ee + 1075) as u64) << 52) | (q & ((1u64 << 52) - 1)))
}

/// Veltkamp split of a finite `f64` into hi+lo with non-overlapping mantissas.
#[inline]
fn split(a: f64) -> (f64, f64) {
    let c = 134_217_729.0 * a; // 2^27 + 1
    let hi = c - (c - a);
    (hi, a - hi)
}

/// Error-free product: returns `(p, e)` with `p = fl(a*b)` and `a*b = p + e`
/// (Dekker; exact while neither the split nor `e` overflows or underflows).
#[inline]
fn two_prod(a: f64, b: f64) -> (f64, f64) {
    let p = a * b;
    (p, prod_err_soft(a, b, p))
}

// ===========================================================================
// libm-compatible transcendental functions
// ===========================================================================
//
// SQLite's math functions call the host C library's libm (glibc on Linux), and
// SQLite renders reals with 17 significant digits, so every last-bit difference
// is visible in query output. The functions below therefore reproduce glibc's
// results bit-for-bit rather than merely approximating them:
//
// * `exp`, `ln` (`log`), `log2` and `pow` are ports of the ARM
//   optimized-routines algorithms glibc (and musl) ship, including their
//   tables. glibc is built with FMA contraction on x86-64, so each `a*b + c`
//   that the C compiler fuses is computed here with `fma` — the instruction
//   where the platform has a cheap one, else an exact emulation (`fma_fast`,
//   `fma_lazy` and friends below), or plain arithmetic where the product is
//   provably exact.
// * `log10`, `expm1`, `sinh`, `cosh` and `tanh` are ports of the fdlibm code
//   glibc still uses for them (again with the compiler's FMA fusions).
// * `sin`, `cos`, `tan` and `atan` are ports of the IBM Accurate
//   Mathematical Library routines glibc uses (module `ibm`), with the FMA
//   fusions of glibc's FMA build, which x86-64 selects at run time.
// * `atan2`, `asin`, `acos`, `asinh`, `acosh` and `atanh` are correctly
//   rounded here: evaluated in double-double arithmetic (~2^-100 relative
//   error), then rounded once. glibc's versions are correctly rounded or
//   within ~0.55 ulp.
//
// Portions derived from fdlibm carry its notice:
//
//   Copyright (C) 1993 by Sun Microsystems, Inc. All rights reserved.
//
//   Developed at SunPro, a Sun Microsystems, Inc. business.
//   Permission to use, copy, modify, and distribute this
//   software is freely granted, provided that this notice
//   is preserved.
//
// Portions derived from ARM optimized-routines (exp, log, log2, pow and their
// data tables) carry its notice:
//
//   Copyright (c) 2018, Arm Limited.
//   SPDX-License-Identifier: MIT
//
//   Permission is hereby granted, free of charge, to any person obtaining a
//   copy of this software and associated documentation files (the
//   "Software"), to deal in the Software without restriction, including
//   without limitation the rights to use, copy, modify, merge, publish,
//   distribute, sublicense, and/or sell copies of the Software, and to permit
//   persons to whom the Software is furnished to do so, subject to the
//   following conditions: The above copyright notice and this permission
//   notice shall be included in all copies or substantial portions of the
//   Software. THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND.

#[inline]
fn asu(x: f64) -> u64 {
    x.to_bits()
}

#[inline]
fn asd(u: u64) -> f64 {
    f64::from_bits(u)
}

/// Top 12 bits (sign and exponent) of a double.
#[inline]
fn top12(x: f64) -> u32 {
    (asu(x) >> 52) as u32
}

/// `2^k` for `-1022 <= k <= 1023`.
#[inline]
fn pow2(k: i32) -> f64 {
    asd(((k + 1023) as u64) << 52)
}

// ---------------------------------------------------------------------------
// Software fused multiply-add
// ---------------------------------------------------------------------------

/// Split a finite `f64` into `(negative, significand, exponent)` with
/// `|x| = significand · 2^exponent`.
fn decompose(x: f64) -> (bool, u64, i32) {
    let b = asu(x);
    let neg = (b >> 63) != 0;
    let be = ((b >> 52) & 0x7ff) as i32;
    let frac = b & ((1u64 << 52) - 1);
    if be == 0 {
        (neg, frac, -1074)
    } else {
        (neg, frac | (1u64 << 52), be - 1075)
    }
}

/// `hw_fma_or!(hw, soft)`: the expression `hw` (which may call
/// `f64::mul_add`) where the platform's own fused multiply-add is cheap — an
/// inlined instruction, or glibc's `fma` (which dispatches to the
/// instruction) — and `soft` everywhere else (`no_std`, musl, and the other
/// software-`fma` libcs, where `mul_add` is a slow library routine).
macro_rules! hw_fma_or {
    ($hw:expr, $soft:expr) => {{
        #[cfg(all(
            feature = "std",
            any(
                target_feature = "fma",
                target_arch = "aarch64",
                all(target_arch = "riscv64", target_feature = "d"),
                target_env = "gnu",
            )
        ))]
        {
            $hw
        }
        #[cfg(not(all(
            feature = "std",
            any(
                target_feature = "fma",
                target_arch = "aarch64",
                all(target_arch = "riscv64", target_feature = "d"),
                target_env = "gnu",
            )
        )))]
        {
            $soft
        }
    }};
}

/// Fused multiply-add: `a·b + c` rounded once (round-to-nearest-even), like C
/// `fma`: the platform's `f64::mul_add` where that is cheap (being exactly
/// rounded, it gives the same bits), else [`fma_fast`].
#[inline]
pub(crate) fn fma(a: f64, b: f64, c: f64) -> f64 {
    hw_fma_or!(std::primitive::f64::mul_add(a, b, c), fma_fast(a, b, c))
}

const EXP_MASK: u64 = 0x7ff0_0000_0000_0000;
const TWO_M53: f64 = asd_const(0x3ca0_0000_0000_0000); // 2^-53
const TWO_M54: f64 = asd_const(0x3c90_0000_0000_0000); // 2^-54

/// [`fma`] for the sites where `|a·b|` is usually far below `|a·b + c|` (a
/// Horner step, a small correction to a large term): the same bits, cheaper.
///
/// In software it first tries the doubly rounded `z = RN(c + RN(a·b))`. With
/// `p = RN(a·b)`, `c + p = z + w` exactly (TwoSum) and `|a·b - p| <=
/// ulp(p)/2`, so `a·b + c = z + w + δ` with `|δ| <= ulp(p)/2`. When `|w| +
/// ulp(p)/2` is below half the gap from `z` to its nearer neighbour
/// (`ulp(z)/2`, or `ulp(z)/4` when `z` is a power of two), `z` is the
/// correctly rounded `a·b + c` — the one `fma` gives. Only otherwise (`z`
/// close to a rounding boundary: a fraction `≈ ulp(p)/ulp(z)` of calls, plus
/// zeros, subnormals, ±∞ and NaN, where the test is false) does it fall back
/// to the exact [`fma_fast`]. The test itself is exact: `ulp(p)/2` and the
/// half gap are powers of two (a half gap that would be subnormal rounds to
/// 0 and fails the test), and a rounded `|w| + ulp(p)/2 < gap` implies the
/// exact one. When `p` is subnormal the `ulp(p)/2` term reads as 0, which is
/// still sound: `w` and the gap are then multiples of `2^-1074`, so `|w| <
/// gap` leaves room for `|δ| <= 2^-1075`.
#[inline]
fn fma_lazy(a: f64, b: f64, c: f64) -> f64 {
    hw_fma_or!(
        std::primitive::f64::mul_add(a, b, c),
        fma_lazy_soft(a, b, c)
    )
}

/// The software [`fma_lazy`].
#[cfg_attr(all(feature = "std", not(test)), allow(dead_code))]
#[inline]
fn fma_lazy_soft(a: f64, b: f64, c: f64) -> f64 {
    let p = a * b;
    let z = c + p;
    let bb = z - c;
    let w = (c - (z - bb)) + (p - bb);
    let zu = asu(z);
    let half_ulp_p = asd(asu(p) & EXP_MASK) * TWO_M53;
    let gap = asd(zu & EXP_MASK) * if zu << 12 == 0 { TWO_M54 } else { TWO_M53 };
    if asd(asu(w) & !(1u64 << 63)) + half_ulp_p < gap {
        z
    } else {
        fma_fast(a, b, c)
    }
}

/// The exact error `a·b - p` of the product `p = RN(a·b)`, i.e. `fma(a, b,
/// -p)`: in software, Dekker's error-free product, which is that same value
/// as long as nothing overflows and the error is not subnormal — true at every
/// call site (their operands stay within `2^±200` or so).
#[inline]
fn prod_err(a: f64, b: f64, p: f64) -> f64 {
    hw_fma_or!(
        std::primitive::f64::mul_add(a, b, -p),
        prod_err_soft(a, b, p)
    )
}

/// The software [`prod_err`] (Dekker).
#[inline]
fn prod_err_soft(a: f64, b: f64, p: f64) -> f64 {
    let (ah, al) = split(a);
    let (bh, bl) = split(b);
    ((ah * bh - p) + ah * bl + al * bh) + al * bl
}

/// `fma(a, b, c)` where `RN(a·b) + c` is exact — `a·b` and `-c` within a
/// factor of two (Sterbenz), as in `z·invc - 1` — so `RN((RN(a·b) + c) +
/// (a·b - RN(a·b)))` is the single rounding of `a·b + c`. The product error
/// comes from [`prod_err`].
#[inline]
fn fma_cancel(a: f64, b: f64, c: f64) -> f64 {
    hw_fma_or!(
        std::primitive::f64::mul_add(a, b, c),
        fma_cancel_soft(a, b, c)
    )
}

/// The software [`fma_cancel`].
#[cfg_attr(all(feature = "std", not(test)), allow(dead_code))]
#[inline]
fn fma_cancel_soft(a: f64, b: f64, c: f64) -> f64 {
    let p = a * b;
    (p + c) + prod_err_soft(a, b, p)
}

/// `a·b + c` rounded once, in floating-point arithmetic, by Boldo and
/// Melquiond's emulation ("Emulation of FMA and correctly rounded sums: proved
/// algorithms using rounding to odd", IEEE Trans. Computers 57(4), 2008):
///
/// ```text
/// (uh, ul) = a·b exactly        (Dekker's product, Veltkamp's split)
/// (th, tl) = c + uh exactly     (Knuth's TwoSum)
/// v        = tl + ul rounded to odd
/// result   = th + v rounded to nearest
/// ```
///
/// The theorem needs every step free of overflow and of underflow — `ul`
/// must be the exact error of the product — so it only runs where `a` and
/// `b` lie within `2^±500`, the product is above `2^-900` and `|c| < 2^1001`;
/// anything else (zeros, subnormals, ±∞, NaN, extreme exponents) goes to the
/// integer [`fma_soft`]. Rounding to odd: when `tl + ul` is inexact, the
/// rounded sum is moved to the odd neighbour on the exact sum's side, which
/// lets the final rounding see that the true value is not a midpoint.
#[cfg_attr(all(feature = "std", not(test)), allow(dead_code))]
#[inline]
fn fma_fast(a: f64, b: f64, c: f64) -> f64 {
    let ea = (asu(a) >> 52) & 0x7ff;
    let eb = (asu(b) >> 52) & 0x7ff;
    let ec = (asu(c) >> 52) & 0x7ff;
    if ea.wrapping_sub(0x3ff - 500) < 1000
        && eb.wrapping_sub(0x3ff - 500) < 1000
        && ea + eb >= 2 * 0x3ff - 900
        && ec < 0x3ff + 1001
    {
        return fma_bm(a, b, c);
    }
    fma_soft(a, b, c)
}

/// The Boldo–Melquiond steps of [`fma_fast`], without its range check: `a`
/// and `b` finite within `2^±500`, `a·b` zero or above `2^-900`, `|c| <
/// 2^1001`. (A zero product is fine: every step is then exact.)
#[cfg_attr(all(feature = "std", not(test)), allow(dead_code))]
#[inline]
fn fma_bm(a: f64, b: f64, c: f64) -> f64 {
    let (uh, ul) = two_prod(a, b);
    let (th, tl) = two_sum(c, uh);
    let (s, e) = two_sum(tl, ul);
    let sb = asu(s);
    // `s == 0` implies `e == 0` (a sum that rounds to zero is exact).
    let v = if e != 0.0 && sb & 1 == 0 {
        // Toward the exact sum: away from zero when `e` has `s`'s sign.
        asd(if (asu(e) ^ sb) >> 63 == 0 {
            sb + 1
        } else {
            sb - 1
        })
    } else {
        s
    };
    th + v
}

/// [`fma`] at a site whose operands are known to meet [`fma_bm`]'s range
/// (checked in debug builds), skipping [`fma_fast`]'s range test.
#[inline]
fn fma_in_range(a: f64, b: f64, c: f64) -> f64 {
    debug_assert!(
        abs(a) < 1e150
            && abs(b) < 1e150
            && abs(c) < 1e300
            && (a * b == 0.0 || abs(a * b) > 1e-270)
            && (a == 0.0 || abs(a) > 1e-150)
            && (b == 0.0 || abs(b) > 1e-150),
        "fma_in_range({a:e}, {b:e}, {c:e})"
    );
    hw_fma_or!(std::primitive::f64::mul_add(a, b, c), fma_bm(a, b, c))
}

/// [`fma`] in 128-bit integer arithmetic: exact for every input, including
/// the subnormal range and overflow to ±∞ (the slow path of [`fma_fast`]).
#[cfg_attr(all(feature = "std", not(test)), allow(dead_code))]
fn fma_soft(a: f64, b: f64, c: f64) -> f64 {
    if a.is_finite() && b.is_finite() && !c.is_finite() {
        // The exact product is finite, even when `a * b` would overflow.
        return c;
    }
    if !a.is_finite() || !b.is_finite() || !c.is_finite() || a == 0.0 || b == 0.0 {
        return a * b + c;
    }
    if c == 0.0 {
        // The exact sum is the exact product: a single rounding of it.
        return a * b;
    }
    let (sa, ma, ea) = decompose(a);
    let (sb, mb, eb) = decompose(b);
    let (sc, mc, ec) = decompose(c);
    let sp = sa ^ sb;
    let mp = (ma as u128) * (mb as u128);
    // Normalize both operands so their leading bit sits at bit 125.
    let lp = 128 - mp.leading_zeros() as i32;
    let p = mp << (126 - lp);
    let ep = ea + eb - (126 - lp);
    let lc = 64 - mc.leading_zeros() as i32;
    let q = (mc as u128) << (126 - lc);
    let eq = ec - (126 - lc);
    let ((big, ebig, sbig), (small, esmall, ssmall)) = if ep > eq || (ep == eq && p >= q) {
        ((p, ep, sp), (q, eq, sc))
    } else {
        ((q, eq, sc), (p, ep, sp))
    };
    let d = (ebig - esmall) as u32;
    let (sm, sticky) = if d == 0 {
        (small, false)
    } else if d < 128 {
        (small >> d, small & ((1u128 << d) - 1) != 0)
    } else {
        (0, true)
    };
    let r = if sbig == ssmall {
        big + sm
    } else if sticky {
        // big - (sm + f) with f in (0,1) == (big - sm - 1) + (1 - f).
        big - sm - 1
    } else {
        big - sm
    };
    if r == 0 && !sticky {
        return 0.0;
    }
    let lr = 128 - r.leading_zeros() as i32;
    let mut e = ebig + lr - 53;
    if e < -1074 {
        e = -1074;
    }
    let shift = e - ebig;
    let mut m: u128 = if shift <= 0 {
        r << ((-shift) as u32)
    } else if shift >= 128 {
        0
    } else {
        let s = shift as u32;
        let mut m = r >> s;
        let rem = r & ((1u128 << s) - 1);
        let half = 1u128 << (s - 1);
        if rem > half || (rem == half && (sticky || (m & 1) == 1)) {
            m += 1;
        }
        m
    };
    if m == (1u128 << 53) {
        m >>= 1;
        e += 1;
    }
    let mag = if m >= (1u128 << 52) {
        let be = e + 1075;
        if be >= 2047 {
            0x7ff0_0000_0000_0000u64
        } else {
            ((be as u64) << 52) | ((m as u64) & ((1u64 << 52) - 1))
        }
    } else {
        m as u64
    };
    asd(mag | ((sbig as u64) << 63))
}

// ---------------------------------------------------------------------------
// exp / log / log2 / pow (ARM optimized-routines, as shipped by glibc)
// ---------------------------------------------------------------------------

const INV_LN2_N: f64 = asd_const(0x4067_1547_652b_82fe);
/// `NEG_LN2_HI_N` has 36 significant bits, so `kd·NEG_LN2_HI_N` is exact for
/// every `|kd| <= 189096` (checked exhaustively) and `fma(kd, NEG_LN2_HI_N,
/// x)` is plain `x + kd·NEG_LN2_HI_N`. The reduction only sees `|x| < 1024`,
/// `|kd| <= 189097`; at the very edge (`|x| > 1023.99`) the product may round,
/// but there `exp`/`pow` are `±∞` or `±0` whatever the last bits of `r`.
const NEG_LN2_HI_N: f64 = asd_const(0xbf76_2e42_fefa_0000);
const NEG_LN2_LO_N: f64 = asd_const(0xbd0c_f79a_bc9e_3b3a);
const EXP_SHIFT: f64 = asd_const(0x4338_0000_0000_0000);
const LOG_LN2_HI: f64 = asd_const(0x3fe6_2e42_fefa_3800);
const LOG_LN2_LO: f64 = asd_const(0x3d2e_f357_93c7_6730);
const INV_LN2_HI: f64 = asd_const(0x3ff7_1547_6520_0000);
const INV_LN2_LO: f64 = asd_const(0x3de7_05fc_2eef_a200);
const P1009: f64 = asd_const(0x7f00_0000_0000_0000); // 2^1009
const PM1022: f64 = asd_const(0x0010_0000_0000_0000); // 2^-1022

const fn asd_const(u: u64) -> f64 {
    f64::from_bits(u)
}

#[inline]
fn tabd(t: &[u64], i: usize) -> f64 {
    asd(t[i])
}

/// Result `scale·(1 + tmp)` for `exp` when it may overflow or underflow.
fn exp_specialcase(tmp: f64, sbits: u64, ki: u64) -> f64 {
    if ki & 0x8000_0000 == 0 {
        // k > 0: the exponent of scale might have overflowed by <= 460.
        let scale = asd(sbits.wrapping_sub(1009u64 << 52));
        return P1009 * fma(scale, tmp, scale);
    }
    // k < 0: care is needed in the subnormal range. (glibc's compiled code
    // does not fuse `scale*tmp` here: the product feeds two sums.)
    let scale = asd(sbits.wrapping_add(1022u64 << 52));
    let st = scale * tmp;
    let mut y = scale + st;
    if y < 1.0 {
        let lo = scale - y + st;
        let hi = 1.0 + y;
        let lo = 1.0 - hi + y + lo;
        y = (hi + lo) - 1.0;
        if y == 0.0 {
            y = 0.0;
        }
    }
    PM1022 * y
}

/// `e^x` (ARM optimized-routines `exp`, bit-exact with glibc).
fn exp_core(x: f64) -> f64 {
    let mut abstop = top12(x) & 0x7ff;
    if abstop.wrapping_sub(0x3c9) >= 0x408 - 0x3c9 {
        if abstop.wrapping_sub(0x3c9) >= 0x8000_0000 {
            // Tiny x (including 0): avoid spurious underflow.
            return 1.0 + x;
        }
        if abstop >= 0x409 {
            if asu(x) == asu(f64::NEG_INFINITY) {
                return 0.0;
            }
            if abstop >= 0x7ff {
                return 1.0 + x;
            }
            return if asu(x) >> 63 != 0 {
                0.0
            } else {
                f64::INFINITY
            };
        }
        // Large x is special-cased below.
        abstop = 0;
    }
    // exp(x) = 2^(k/N) * exp(r), with exp(r) in [2^(-1/2N),2^(1/2N)].
    let kd = fma_lazy(INV_LN2_N, x, EXP_SHIFT);
    let ki = asu(kd);
    let kd = kd - EXP_SHIFT;
    let r = fma_lazy(kd, NEG_LN2_LO_N, x + kd * NEG_LN2_HI_N);
    let idx = 2 * (ki % 128) as usize;
    let top = ki << 45;
    let tail = tabd(&EXP_TAB, idx);
    let sbits = EXP_TAB[idx + 1].wrapping_add(top);
    let r2 = r * r;
    let tmp = exp_poly(tail, r, r2);
    if abstop == 0 {
        return exp_specialcase(tmp, sbits, ki);
    }
    let scale = asd(sbits);
    fma_lazy(scale, tmp, scale)
}

/// `tail + r + r2·(C2 + r·C3) + r2·r2·(C4 + r·C5)` with glibc's fusions.
#[inline]
fn exp_poly(tail: f64, r: f64, r2: f64) -> f64 {
    let c = |i: usize| tabd(&EXP_POLY, i);
    let a = fma_lazy(r, c(1), c(0));
    let b = fma_lazy(r, c(3), c(2));
    let t = fma_lazy(r2, a, tail + r);
    fma_lazy(r2 * r2, b, t)
}

/// Natural logarithm (ARM optimized-routines `log`, bit-exact with glibc).
fn log_core(x: f64) -> f64 {
    let mut ix = asu(x);
    let top = (ix >> 48) as u32;
    const LO: u64 = 0x3fee_0000_0000_0000; // asuint64(1.0 - 0x1p-4)
    const HI: u64 = 0x3ff1_0900_0000_0000; // asuint64(1.0 + 0x1.09p-4)
    if ix.wrapping_sub(LO) < HI - LO {
        // Close to 1.0: handled separately.
        if ix == asu(1.0) {
            return 0.0;
        }
        let b = |i: usize| tabd(&LOG_POLY1, i);
        let r = x - 1.0;
        let r2 = r * r;
        let r3 = r * r2;
        let inner = fma_lazy(r3, b(10), fma_lazy(r2, b(9), fma_lazy(r, b(8), b(7))));
        let mid = fma_lazy(r3, inner, fma_lazy(r2, b(6), fma_lazy(r, b(5), b(4))));
        let outer = fma_lazy(r3, mid, fma_lazy(r2, b(3), fma_lazy(r, b(2), b(1))));
        let w = r * 134_217_728.0; // 0x1p27
        let rhi = r + w - w;
        let rlo = r - rhi;
        let w = rhi * rhi * b(0); // exact: b(0) == -0.5
        let hi = r + w;
        let mut lo = r - hi + w;
        lo = fma(b(0) * rlo, rhi + r, lo);
        let y = fma(r3, outer, lo);
        return y + hi;
    }
    if top.wrapping_sub(0x0010) >= 0x7ff0 - 0x0010 {
        // x < 0x1p-1022 or inf or nan.
        if ix.wrapping_mul(2) == 0 {
            return f64::NEG_INFINITY;
        }
        if ix == asu(f64::INFINITY) {
            return x;
        }
        if (top & 0x8000) != 0 || (top & 0x7ff0) == 0x7ff0 {
            return f64::NAN;
        }
        // Subnormal: normalize.
        ix = asu(x * 4_503_599_627_370_496.0); // 0x1p52
        ix = ix.wrapping_sub(52u64 << 52);
    }
    const OFF: u64 = 0x3fe6_0000_0000_0000;
    let tmp = ix.wrapping_sub(OFF);
    let i = ((tmp >> 45) % 128) as usize;
    let k = (tmp as i64) >> 52;
    let iz = ix.wrapping_sub(tmp & (0xfffu64 << 52));
    let invc = tabd(&LOG_TAB, 2 * i);
    let logc = tabd(&LOG_TAB, 2 * i + 1);
    let z = asd(iz);
    let r = fma_cancel(z, invc, -1.0);
    let kd = k as f64;
    // `kd·LOG_LN2_HI` is exact (11 + 42 bits), so this is the fused value.
    let w = kd * LOG_LN2_HI + logc;
    let hi = w + r;
    let lo = fma_in_range(kd, LOG_LN2_LO, w - hi + r);
    let a = |i: usize| tabd(&LOG_POLY, i);
    let r2 = r * r;
    let p = fma_lazy(r2, fma_lazy(r, a(4), a(3)), fma_lazy(r, a(2), a(1)));
    let t = fma_in_range(r2, a(0), lo);
    let t = fma_lazy(r * r2, p, t);
    t + hi
}

/// Base-2 logarithm (ARM optimized-routines `log2`, bit-exact with glibc).
fn log2_core(x: f64) -> f64 {
    let mut ix = asu(x);
    let top = (ix >> 48) as u32;
    const LO: u64 = 0x3fee_a4af_0000_0000; // asuint64(1.0 - 0x1.5b51p-5)
    const HI: u64 = 0x3ff0_b559_0000_0000; // asuint64(1.0 + 0x1.6ab2p-5)
    if ix.wrapping_sub(LO) < HI - LO {
        if ix == asu(1.0) {
            return 0.0;
        }
        let b = |i: usize| tabd(&LOG2_POLY1, i);
        let r = x - 1.0;
        let hi = r * INV_LN2_HI;
        let mut lo = fma(r, INV_LN2_LO, prod_err(r, INV_LN2_HI, hi));
        let r2 = r * r;
        let r4 = r2 * r2;
        let q = fma_lazy(r, b(1), b(0));
        let y = fma_lazy(r2, q, hi);
        lo += fma(r2, q, hi - y);
        let in1 = fma_lazy(r2, fma_lazy(r, b(5), b(4)), fma_lazy(r, b(3), b(2)));
        let in2 = fma_lazy(r2, fma_lazy(r, b(9), b(8)), fma_lazy(r, b(7), b(6)));
        let s = fma_lazy(r4, in2, in1);
        lo = fma(r4, s, lo);
        return y + lo;
    }
    if top.wrapping_sub(0x0010) >= 0x7ff0 - 0x0010 {
        if ix.wrapping_mul(2) == 0 {
            return f64::NEG_INFINITY;
        }
        if ix == asu(f64::INFINITY) {
            return x;
        }
        if (top & 0x8000) != 0 || (top & 0x7ff0) == 0x7ff0 {
            return f64::NAN;
        }
        ix = asu(x * 4_503_599_627_370_496.0);
        ix = ix.wrapping_sub(52u64 << 52);
    }
    const OFF: u64 = 0x3fe6_0000_0000_0000;
    let tmp = ix.wrapping_sub(OFF);
    let i = ((tmp >> 46) % 64) as usize;
    let k = (tmp as i64) >> 52;
    let iz = ix.wrapping_sub(tmp & (0xfffu64 << 52));
    let invc = tabd(&LOG2_TAB, 2 * i);
    let logc = tabd(&LOG2_TAB, 2 * i + 1);
    let z = asd(iz);
    let kd = k as f64;
    let r = fma_cancel(z, invc, -1.0);
    let t1 = r * INV_LN2_HI;
    let t2 = fma(r, INV_LN2_LO, prod_err(r, INV_LN2_HI, t1));
    let t3 = kd + logc;
    let hi = t3 + t1;
    let lo = t3 - hi + t1 + t2;
    let a = |i: usize| tabd(&LOG2_POLY, i);
    let r2 = r * r;
    let r4 = r2 * r2;
    let p = fma_lazy(
        r4,
        fma_lazy(r, a(5), a(4)),
        fma_lazy(r2, fma_lazy(r, a(3), a(2)), fma_lazy(r, a(1), a(0))),
    );
    fma(r2, p, lo) + hi
}

/// `log(x)` as `y + tail` with ~15 extra bits (the `pow` helper).
fn pow_log_inline(ix: u64) -> (f64, f64) {
    const OFF: u64 = 0x3fe6_9555_0000_0000;
    let tmp = ix.wrapping_sub(OFF);
    let i = ((tmp >> 45) % 128) as usize;
    let k = (tmp as i64) >> 52;
    let iz = ix.wrapping_sub(tmp & (0xfffu64 << 52));
    let z = asd(iz);
    let kd = k as f64;
    let invc = tabd(&POW_LOG_TAB, 3 * i);
    let logc = tabd(&POW_LOG_TAB, 3 * i + 1);
    let logctail = tabd(&POW_LOG_TAB, 3 * i + 2);
    // `z·invc - 1` is exact here: `invc` has at most 8 significant bits and
    // `|z·invc - 1| < 2^-7`, so the result fits 53 bits (checked over every
    // table entry's `z` interval). Split `z` so both partial products are
    // exact too; `zhi·invc - 1` is exact by Sterbenz, and so is the final sum.
    let zhi = asd(iz & !0xff);
    let r = (zhi * invc - 1.0) + (z - zhi) * invc;
    // `kd·LOG_LN2_HI` is exact (11 + 42 bits).
    let t1 = kd * LOG_LN2_HI + logc;
    let t2 = t1 + r;
    let lo1 = fma_in_range(kd, LOG_LN2_LO, logctail);
    let lo2 = t1 - t2 + r;
    let a = |i: usize| tabd(&POW_LOG_POLY, i);
    let ar = a(0) * r;
    let ar2 = r * ar;
    let ar3 = r * ar2;
    let hi = t2 + ar2;
    let lo3 = prod_err(ar, r, ar2);
    let lo4 = t2 - hi + ar2;
    let inner = fma_lazy(ar2, fma_lazy(r, a(6), a(5)), fma_lazy(r, a(4), a(3)));
    let q = fma_lazy(ar2, inner, fma_lazy(r, a(2), a(1)));
    let lo = fma_in_range(ar3, q, lo1 + lo2 + lo3 + lo4);
    let y = hi + lo;
    let tail = hi - y + lo;
    (y, tail)
}

const SIGN_BIAS: u64 = 0x800 << 7;

/// `scale·(1 + tmp)` for `pow` when it may overflow or underflow.
fn pow_specialcase(tmp: f64, sbits: u64, ki: u64) -> f64 {
    if ki & 0x8000_0000 == 0 {
        let scale = asd(sbits.wrapping_sub(1009u64 << 52));
        let y = fma(scale, tmp, scale);
        return y * P1009;
    }
    let sbits = sbits.wrapping_add(1022u64 << 52);
    let scale = asd(sbits);
    let st = scale * tmp; // unfused, as in glibc's compiled code
    let mut y = scale + st;
    if abs(y) < 1.0 {
        let one = if y < 0.0 { -1.0 } else { 1.0 };
        let lo = scale - y + st;
        let hi = one + y;
        let lo = one - hi + y + lo;
        y = (hi + lo) - one;
        if y == 0.0 {
            y = asd(sbits & 0x8000_0000_0000_0000);
        }
    }
    PM1022 * y
}

/// `sign·exp(x + xtail)` (the `pow` helper).
fn pow_exp_inline(x: f64, xtail: f64, sign_bias: u64) -> f64 {
    let mut abstop = top12(x) & 0x7ff;
    if abstop.wrapping_sub(0x3c9) >= 0x408 - 0x3c9 {
        if abstop.wrapping_sub(0x3c9) >= 0x8000_0000 {
            let one = 1.0 + x;
            return if sign_bias != 0 { -one } else { one };
        }
        if abstop >= 0x409 {
            let neg = sign_bias != 0;
            return if asu(x) >> 63 != 0 {
                if neg { -0.0 } else { 0.0 }
            } else if neg {
                f64::NEG_INFINITY
            } else {
                f64::INFINITY
            };
        }
        abstop = 0;
    }
    let kd = fma_lazy(INV_LN2_N, x, EXP_SHIFT);
    let ki = asu(kd);
    let kd = kd - EXP_SHIFT;
    let r = fma_lazy(kd, NEG_LN2_LO_N, x + kd * NEG_LN2_HI_N);
    let r = r + xtail;
    let idx = 2 * (ki % 128) as usize;
    let top = ki.wrapping_add(sign_bias) << 45;
    let tail = tabd(&EXP_TAB, idx);
    let sbits = EXP_TAB[idx + 1].wrapping_add(top);
    let r2 = r * r;
    let tmp = exp_poly(tail, r, r2);
    if abstop == 0 {
        return pow_specialcase(tmp, sbits, ki);
    }
    let scale = asd(sbits);
    fma_lazy(scale, tmp, scale)
}

/// 0 if `iy` is not an integer, 1 if an odd integer, 2 if even.
fn checkint(iy: u64) -> u32 {
    let e = ((iy >> 52) & 0x7ff) as i32;
    if e < 0x3ff {
        return 0;
    }
    if e > 0x3ff + 52 {
        return 2;
    }
    let s = (0x3ff + 52 - e) as u32;
    if iy & ((1u64 << s) - 1) != 0 {
        return 0;
    }
    if iy & (1u64 << s) != 0 {
        return 1;
    }
    2
}

/// True for the bit patterns of 0, ±∞ and NaN.
fn zeroinfnan(i: u64) -> bool {
    i.wrapping_mul(2).wrapping_sub(1) >= asu(f64::INFINITY).wrapping_mul(2) - 1
}

/// `x^y` (ARM optimized-routines `pow`, bit-exact with glibc).
fn pow_core(x: f64, y: f64) -> f64 {
    let mut sign_bias = 0u64;
    let mut ix = asu(x);
    let iy = asu(y);
    let mut topx = top12(x);
    let topy = top12(y);
    if topx.wrapping_sub(0x001) >= 0x7ff - 0x001
        || (topy & 0x7ff).wrapping_sub(0x3be) >= 0x43e - 0x3be
    {
        if zeroinfnan(iy) {
            if iy.wrapping_mul(2) == 0 {
                return 1.0;
            }
            if ix == asu(1.0) {
                return 1.0;
            }
            if ix.wrapping_mul(2) > asu(f64::INFINITY).wrapping_mul(2)
                || iy.wrapping_mul(2) > asu(f64::INFINITY).wrapping_mul(2)
            {
                return x + y;
            }
            if ix.wrapping_mul(2) == asu(1.0).wrapping_mul(2) {
                return 1.0;
            }
            if (ix.wrapping_mul(2) < asu(1.0).wrapping_mul(2)) == (iy >> 63 == 0) {
                return 0.0;
            }
            return y * y;
        }
        if zeroinfnan(ix) {
            let mut x2 = x * x;
            if ix >> 63 != 0 && checkint(iy) == 1 {
                x2 = -x2;
            }
            return if iy >> 63 != 0 { 1.0 / x2 } else { x2 };
        }
        // x and y are non-zero finite.
        if ix >> 63 != 0 {
            let yint = checkint(iy);
            if yint == 0 {
                return f64::NAN;
            }
            if yint == 1 {
                sign_bias = SIGN_BIAS;
            }
            ix &= 0x7fff_ffff_ffff_ffff;
            topx &= 0x7ff;
        }
        if (topy & 0x7ff).wrapping_sub(0x3be) >= 0x43e - 0x3be {
            if ix == asu(1.0) {
                return 1.0;
            }
            if (topy & 0x7ff) < 0x3be {
                // |y| < 2^-65: x^y ~= 1 + y*log(x).
                return if ix > asu(1.0) { 1.0 + y } else { 1.0 - y };
            }
            return if (ix > asu(1.0)) == (topy < 0x800) {
                f64::INFINITY
            } else {
                0.0
            };
        }
        if topx == 0 {
            // Normalize a subnormal x so its exponent becomes negative.
            ix = asu(x * 4_503_599_627_370_496.0);
            ix &= 0x7fff_ffff_ffff_ffff;
            ix = ix.wrapping_sub(52u64 << 52);
        }
    }
    let (hi, lo) = pow_log_inline(ix);
    let ehi = y * hi;
    let elo = fma_in_range(y, lo, prod_err(y, hi, ehi));
    pow_exp_inline(ehi, elo, sign_bias)
}

#[rustfmt::skip]
const EXP_POLY: [u64; 4] = [
    0x3fdffffffffffdbd, 0x3fc555555555543c, 0x3fa55555cf172b91, 0x3f81111167a4d017,
];
#[rustfmt::skip]
const EXP_TAB: [u64; 256] = [
    0x0000000000000000, 0x3ff0000000000000,
    0x3c9b3b4f1a88bf6e, 0x3feff63da9fb3335,
    0xbc7160139cd8dc5d, 0x3fefec9a3e778061,
    0xbc905e7a108766d1, 0x3fefe315e86e7f85,
    0x3c8cd2523567f613, 0x3fefd9b0d3158574,
    0xbc8bce8023f98efa, 0x3fefd06b29ddf6de,
    0x3c60f74e61e6c861, 0x3fefc74518759bc8,
    0x3c90a3e45b33d399, 0x3fefbe3ecac6f383,
    0x3c979aa65d837b6d, 0x3fefb5586cf9890f,
    0x3c8eb51a92fdeffc, 0x3fefac922b7247f7,
    0x3c3ebe3d702f9cd1, 0x3fefa3ec32d3d1a2,
    0xbc6a033489906e0b, 0x3fef9b66affed31b,
    0xbc9556522a2fbd0e, 0x3fef9301d0125b51,
    0xbc5080ef8c4eea55, 0x3fef8abdc06c31cc,
    0xbc91c923b9d5f416, 0x3fef829aaea92de0,
    0x3c80d3e3e95c55af, 0x3fef7a98c8a58e51,
    0xbc801b15eaa59348, 0x3fef72b83c7d517b,
    0xbc8f1ff055de323d, 0x3fef6af9388c8dea,
    0x3c8b898c3f1353bf, 0x3fef635beb6fcb75,
    0xbc96d99c7611eb26, 0x3fef5be084045cd4,
    0x3c9aecf73e3a2f60, 0x3fef54873168b9aa,
    0xbc8fe782cb86389d, 0x3fef4d5022fcd91d,
    0x3c8a6f4144a6c38d, 0x3fef463b88628cd6,
    0x3c807a05b0e4047d, 0x3fef3f49917ddc96,
    0x3c968efde3a8a894, 0x3fef387a6e756238,
    0x3c875e18f274487d, 0x3fef31ce4fb2a63f,
    0x3c80472b981fe7f2, 0x3fef2b4565e27cdd,
    0xbc96b87b3f71085e, 0x3fef24dfe1f56381,
    0x3c82f7e16d09ab31, 0x3fef1e9df51fdee1,
    0xbc3d219b1a6fbffa, 0x3fef187fd0dad990,
    0x3c8b3782720c0ab4, 0x3fef1285a6e4030b,
    0x3c6e149289cecb8f, 0x3fef0cafa93e2f56,
    0x3c834d754db0abb6, 0x3fef06fe0a31b715,
    0x3c864201e2ac744c, 0x3fef0170fc4cd831,
    0x3c8fdd395dd3f84a, 0x3feefc08b26416ff,
    0xbc86a3803b8e5b04, 0x3feef6c55f929ff1,
    0xbc924aedcc4b5068, 0x3feef1a7373aa9cb,
    0xbc9907f81b512d8e, 0x3feeecae6d05d866,
    0xbc71d1e83e9436d2, 0x3feee7db34e59ff7,
    0xbc991919b3ce1b15, 0x3feee32dc313a8e5,
    0x3c859f48a72a4c6d, 0x3feedea64c123422,
    0xbc9312607a28698a, 0x3feeda4504ac801c,
    0xbc58a78f4817895b, 0x3feed60a21f72e2a,
    0xbc7c2c9b67499a1b, 0x3feed1f5d950a897,
    0x3c4363ed60c2ac11, 0x3feece086061892d,
    0x3c9666093b0664ef, 0x3feeca41ed1d0057,
    0x3c6ecce1daa10379, 0x3feec6a2b5c13cd0,
    0x3c93ff8e3f0f1230, 0x3feec32af0d7d3de,
    0x3c7690cebb7aafb0, 0x3feebfdad5362a27,
    0x3c931dbdeb54e077, 0x3feebcb299fddd0d,
    0xbc8f94340071a38e, 0x3feeb9b2769d2ca7,
    0xbc87deccdc93a349, 0x3feeb6daa2cf6642,
    0xbc78dec6bd0f385f, 0x3feeb42b569d4f82,
    0xbc861246ec7b5cf6, 0x3feeb1a4ca5d920f,
    0x3c93350518fdd78e, 0x3feeaf4736b527da,
    0x3c7b98b72f8a9b05, 0x3feead12d497c7fd,
    0x3c9063e1e21c5409, 0x3feeab07dd485429,
    0x3c34c7855019c6ea, 0x3feea9268a5946b7,
    0x3c9432e62b64c035, 0x3feea76f15ad2148,
    0xbc8ce44a6199769f, 0x3feea5e1b976dc09,
    0xbc8c33c53bef4da8, 0x3feea47eb03a5585,
    0xbc845378892be9ae, 0x3feea34634ccc320,
    0xbc93cedd78565858, 0x3feea23882552225,
    0x3c5710aa807e1964, 0x3feea155d44ca973,
    0xbc93b3efbf5e2228, 0x3feea09e667f3bcd,
    0xbc6a12ad8734b982, 0x3feea012750bdabf,
    0xbc6367efb86da9ee, 0x3fee9fb23c651a2f,
    0xbc80dc3d54e08851, 0x3fee9f7df9519484,
    0xbc781f647e5a3ecf, 0x3fee9f75e8ec5f74,
    0xbc86ee4ac08b7db0, 0x3fee9f9a48a58174,
    0xbc8619321e55e68a, 0x3fee9feb564267c9,
    0x3c909ccb5e09d4d3, 0x3feea0694fde5d3f,
    0xbc7b32dcb94da51d, 0x3feea11473eb0187,
    0x3c94ecfd5467c06b, 0x3feea1ed0130c132,
    0x3c65ebe1abd66c55, 0x3feea2f336cf4e62,
    0xbc88a1c52fb3cf42, 0x3feea427543e1a12,
    0xbc9369b6f13b3734, 0x3feea589994cce13,
    0xbc805e843a19ff1e, 0x3feea71a4623c7ad,
    0xbc94d450d872576e, 0x3feea8d99b4492ed,
    0x3c90ad675b0e8a00, 0x3feeaac7d98a6699,
    0x3c8db72fc1f0eab4, 0x3feeace5422aa0db,
    0xbc65b6609cc5e7ff, 0x3feeaf3216b5448c,
    0x3c7bf68359f35f44, 0x3feeb1ae99157736,
    0xbc93091fa71e3d83, 0x3feeb45b0b91ffc6,
    0xbc5da9b88b6c1e29, 0x3feeb737b0cdc5e5,
    0xbc6c23f97c90b959, 0x3feeba44cbc8520f,
    0xbc92434322f4f9aa, 0x3feebd829fde4e50,
    0xbc85ca6cd7668e4b, 0x3feec0f170ca07ba,
    0x3c71affc2b91ce27, 0x3feec49182a3f090,
    0x3c6dd235e10a73bb, 0x3feec86319e32323,
    0xbc87c50422622263, 0x3feecc667b5de565,
    0x3c8b1c86e3e231d5, 0x3feed09bec4a2d33,
    0xbc91bbd1d3bcbb15, 0x3feed503b23e255d,
    0x3c90cc319cee31d2, 0x3feed99e1330b358,
    0x3c8469846e735ab3, 0x3feede6b5579fdbf,
    0xbc82dfcd978e9db4, 0x3feee36bbfd3f37a,
    0x3c8c1a7792cb3387, 0x3feee89f995ad3ad,
    0xbc907b8f4ad1d9fa, 0x3feeee07298db666,
    0xbc55c3d956dcaeba, 0x3feef3a2b84f15fb,
    0xbc90a40e3da6f640, 0x3feef9728de5593a,
    0xbc68d6f438ad9334, 0x3feeff76f2fb5e47,
    0xbc91eee26b588a35, 0x3fef05b030a1064a,
    0x3c74ffd70a5fddcd, 0x3fef0c1e904bc1d2,
    0xbc91bdfbfa9298ac, 0x3fef12c25bd71e09,
    0x3c736eae30af0cb3, 0x3fef199bdd85529c,
    0x3c8ee3325c9ffd94, 0x3fef20ab5fffd07a,
    0x3c84e08fd10959ac, 0x3fef27f12e57d14b,
    0x3c63cdaf384e1a67, 0x3fef2f6d9406e7b5,
    0x3c676b2c6c921968, 0x3fef3720dcef9069,
    0xbc808a1883ccb5d2, 0x3fef3f0b555dc3fa,
    0xbc8fad5d3ffffa6f, 0x3fef472d4a07897c,
    0xbc900dae3875a949, 0x3fef4f87080d89f2,
    0x3c74a385a63d07a7, 0x3fef5818dcfba487,
    0xbc82919e2040220f, 0x3fef60e316c98398,
    0x3c8e5a50d5c192ac, 0x3fef69e603db3285,
    0x3c843a59ac016b4b, 0x3fef7321f301b460,
    0xbc82d52107b43e1f, 0x3fef7c97337b9b5f,
    0xbc892ab93b470dc9, 0x3fef864614f5a129,
    0x3c74b604603a88d3, 0x3fef902ee78b3ff6,
    0x3c83c5ec519d7271, 0x3fef9a51fbc74c83,
    0xbc8ff7128fd391f0, 0x3fefa4afa2a490da,
    0xbc8dae98e223747d, 0x3fefaf482d8e67f1,
    0x3c8ec3bc41aa2008, 0x3fefba1bee615a27,
    0x3c842b94c3a9eb32, 0x3fefc52b376bba97,
    0x3c8a64a931d185ee, 0x3fefd0765b6e4540,
    0xbc8e37bae43be3ed, 0x3fefdbfdad9cbe14,
    0x3c77893b4d91cd9d, 0x3fefe7c1819e90d8,
    0x3c5305c14160cc89, 0x3feff3c22b8f71f1,
];
#[rustfmt::skip]
const LOG_POLY: [u64; 5] = [
    0xbfe0000000000001, 0x3fd555555551305b, 0xbfcfffffffeb4590, 0x3fc999b324f10111, 0xbfc55575e506c89f,
];
#[rustfmt::skip]
const LOG_POLY1: [u64; 11] = [
    0xbfe0000000000000, 0x3fd5555555555577, 0xbfcffffffffffdcb, 0x3fc999999995dd0c,
    0xbfc55555556745a7, 0x3fc24924a344de30, 0xbfbfffffa4423d65, 0x3fbc7184282ad6ca,
    0xbfb999eb43b068ff, 0x3fb78182f7afd085, 0xbfb5521375d145cd,
];
#[rustfmt::skip]
const LOG_TAB: [u64; 256] = [
    0x3ff734f0c3e0de9f, 0xbfd7cc7f79e69000,
    0x3ff713786a2ce91f, 0xbfd76feec20d0000,
    0x3ff6f26008fab5a0, 0xbfd713e31351e000,
    0x3ff6d1a61f138c7d, 0xbfd6b85b38287800,
    0x3ff6b1490bc5b4d1, 0xbfd65d5590807800,
    0x3ff69147332f0cba, 0xbfd602d076180000,
    0x3ff6719f18224223, 0xbfd5a8ca86909000,
    0x3ff6524f99a51ed9, 0xbfd54f4356035000,
    0x3ff63356aa8f24c4, 0xbfd4f637c36b4000,
    0x3ff614b36b9ddc14, 0xbfd49da7fda85000,
    0x3ff5f66452c65c4c, 0xbfd445923989a800,
    0x3ff5d867b5912c4f, 0xbfd3edf439b0b800,
    0x3ff5babccb5b90de, 0xbfd396ce448f7000,
    0x3ff59d61f2d91a78, 0xbfd3401e17bda000,
    0x3ff5805612465687, 0xbfd2e9e2ef468000,
    0x3ff56397cee76bd3, 0xbfd2941b3830e000,
    0x3ff54725e2a77f93, 0xbfd23ec58cda8800,
    0x3ff52aff42064583, 0xbfd1e9e129279000,
    0x3ff50f22dbb2bddf, 0xbfd1956d2b48f800,
    0x3ff4f38f4734ded7, 0xbfd141679ab9f800,
    0x3ff4d843cfde2840, 0xbfd0edd094ef9800,
    0x3ff4bd3ec078a3c8, 0xbfd09aa518db1000,
    0x3ff4a27fc3e0258a, 0xbfd047e65263b800,
    0x3ff4880524d48434, 0xbfcfeb224586f000,
    0x3ff46dce1b192d0b, 0xbfcf474a7517b000,
    0x3ff453d9d3391854, 0xbfcea4443d103000,
    0x3ff43a2744b4845a, 0xbfce020d44e9b000,
    0x3ff420b54115f8fb, 0xbfcd60a22977f000,
    0x3ff40782da3ef4b1, 0xbfccc00104959000,
    0x3ff3ee8f5d57fe8f, 0xbfcc202956891000,
    0x3ff3d5d9a00b4ce9, 0xbfcb81178d811000,
    0x3ff3bd60c010c12b, 0xbfcae2c9ccd3d000,
    0x3ff3a5242b75dab8, 0xbfca45402e129000,
    0x3ff38d22cd9fd002, 0xbfc9a877681df000,
    0x3ff3755bc5847a1c, 0xbfc90c6d69483000,
    0x3ff35dce49ad36e2, 0xbfc87120a645c000,
    0x3ff34679984dd440, 0xbfc7d68fb4143000,
    0x3ff32f5cceffcb24, 0xbfc73cb83c627000,
    0x3ff3187775a10d49, 0xbfc6a39a9b376000,
    0x3ff301c8373e3990, 0xbfc60b3154b7a000,
    0x3ff2eb4ebb95f841, 0xbfc5737d76243000,
    0x3ff2d50a0219a9d1, 0xbfc4dc7b8fc23000,
    0x3ff2bef9a8b7fd2a, 0xbfc4462c51d20000,
    0x3ff2a91c7a0c1bab, 0xbfc3b08abc830000,
    0x3ff293726014b530, 0xbfc31b996b490000,
    0x3ff27dfa5757a1f5, 0xbfc2875490a44000,
    0x3ff268b39b1d3bbf, 0xbfc1f3b9f879a000,
    0x3ff2539d838ff5bd, 0xbfc160c8252ca000,
    0x3ff23eb7aac9083b, 0xbfc0ce7f57f72000,
    0x3ff22a012ba940b6, 0xbfc03cdc49fea000,
    0x3ff2157996cc4132, 0xbfbf57bdbc4b8000,
    0x3ff201201dd2fc9b, 0xbfbe370896404000,
    0x3ff1ecf4494d480b, 0xbfbd17983ef94000,
    0x3ff1d8f5528f6569, 0xbfbbf9674ed8a000,
    0x3ff1c52311577e7c, 0xbfbadc79202f6000,
    0x3ff1b17c74cb26e9, 0xbfb9c0c3e7288000,
    0x3ff19e010c2c1ab6, 0xbfb8a646b372c000,
    0x3ff18ab07bb670bd, 0xbfb78d01b3ac0000,
    0x3ff1778a25efbcb6, 0xbfb674f145380000,
    0x3ff1648d354c31da, 0xbfb55e0e6d878000,
    0x3ff151b990275fdd, 0xbfb4485cdea1e000,
    0x3ff13f0ea432d24c, 0xbfb333d94d6aa000,
    0x3ff12c8b7210f9da, 0xbfb22079f8c56000,
    0x3ff11a3028ecb531, 0xbfb10e4698622000,
    0x3ff107fbda8434af, 0xbfaffa6c6ad20000,
    0x3ff0f5ee0f4e6bb3, 0xbfadda8d4a774000,
    0x3ff0e4065d2a9fce, 0xbfabbcece4850000,
    0x3ff0d244632ca521, 0xbfa9a1894012c000,
    0x3ff0c0a77ce2981a, 0xbfa788583302c000,
    0x3ff0af2f83c636d1, 0xbfa5715e67d68000,
    0x3ff09ddb98a01339, 0xbfa35c8a49658000,
    0x3ff08cabaf52e7df, 0xbfa149e364154000,
    0x3ff07b9f2f4e28fb, 0xbf9e72c082eb8000,
    0x3ff06ab58c358f19, 0xbf9a55f152528000,
    0x3ff059eea5ecf92c, 0xbf963d62cf818000,
    0x3ff04949cdd12c90, 0xbf9228fb8caa0000,
    0x3ff038c6c6f0ada9, 0xbf8c317b20f90000,
    0x3ff02865137932a9, 0xbf8419355daa0000,
    0x3ff0182427ea7348, 0xbf781203c2ec0000,
    0x3ff008040614b195, 0xbf60040979240000,
    0x3fefe01ff726fa1a, 0x3f6feff384900000,
    0x3fefa11cc261ea74, 0x3f87dc41353d0000,
    0x3fef6310b081992e, 0x3f93cea3c4c28000,
    0x3fef25f63ceeadcd, 0x3f9b9fc114890000,
    0x3feee9c8039113e7, 0x3fa1b0d8ce110000,
    0x3feeae8078cbb1ab, 0x3fa58a5bd001c000,
    0x3fee741aa29d0c9b, 0x3fa95c8340d88000,
    0x3fee3a91830a99b5, 0x3fad276aef578000,
    0x3fee01e009609a56, 0x3fb07598e598c000,
    0x3fedca01e577bb98, 0x3fb253f5e30d2000,
    0x3fed92f20b7c9103, 0x3fb42edd8b380000,
    0x3fed5cac66fb5cce, 0x3fb606598757c000,
    0x3fed272caa5ede9d, 0x3fb7da76356a0000,
    0x3fecf26e3e6b2ccd, 0x3fb9ab434e1c6000,
    0x3fecbe6da2a77902, 0x3fbb78c7bb0d6000,
    0x3fec8b266d37086d, 0x3fbd431332e72000,
    0x3fec5894bd5d5804, 0x3fbf0a3171de6000,
    0x3fec26b533bb9f8c, 0x3fc067152b914000,
    0x3febf583eeece73f, 0x3fc147858292b000,
    0x3febc4fd75db96c1, 0x3fc2266ecdca3000,
    0x3feb951e0c864a28, 0x3fc303d7a6c55000,
    0x3feb65e2c5ef3e2c, 0x3fc3dfc33c331000,
    0x3feb374867c9888b, 0x3fc4ba366b7a8000,
    0x3feb094b211d304a, 0x3fc5933928d1f000,
    0x3feadbe885f2ef7e, 0x3fc66acd2418f000,
    0x3feaaf1d31603da2, 0x3fc740f8ec669000,
    0x3fea82e63fd358a7, 0x3fc815c0f51af000,
    0x3fea5740ef09738b, 0x3fc8e92954f68000,
    0x3fea2c2a90ab4b27, 0x3fc9bb3602f84000,
    0x3fea01a01393f2d1, 0x3fca8bed1c2c0000,
    0x3fe9d79f24db3c1b, 0x3fcb5b515c01d000,
    0x3fe9ae2505c7b190, 0x3fcc2967ccbcc000,
    0x3fe9852ef297ce2f, 0x3fccf635d5486000,
    0x3fe95cbaeea44b75, 0x3fcdc1bd3446c000,
    0x3fe934c69de74838, 0x3fce8c01b8cfe000,
    0x3fe90d4f2f6752e6, 0x3fcf5509c0179000,
    0x3fe8e6528effd79d, 0x3fd00e6c121fb800,
    0x3fe8bfce9fcc007c, 0x3fd071b80e93d000,
    0x3fe899c0dabec30e, 0x3fd0d46b9e867000,
    0x3fe87427aa2317fb, 0x3fd13687334bd000,
    0x3fe84f00acb39a08, 0x3fd1980d67234800,
    0x3fe82a49e8653e55, 0x3fd1f8ffe0cc8000,
    0x3fe8060195f40260, 0x3fd2595fd7636800,
    0x3fe7e22563e0a329, 0x3fd2b9300914a800,
    0x3fe7beb377dcb5ad, 0x3fd3187210436000,
    0x3fe79baa679725c2, 0x3fd377266dec1800,
    0x3fe77907f2170657, 0x3fd3d54ffbaf3000,
    0x3fe756cadbd6130c, 0x3fd432eee32fe000,
];
#[rustfmt::skip]
const LOG2_POLY: [u64; 6] = [
    0xbfe71547652b8339, 0x3fdec709dc3a04be, 0xbfd7154764702ffb,
    0x3fd2776c50034c48, 0xbfcec7b328ea92bc, 0x3fca6225e117f92e,
];
#[rustfmt::skip]
const LOG2_POLY1: [u64; 10] = [
    0xbfe71547652b82fe, 0x3fdec709dc3a03f7, 0xbfd71547652b7c3f, 0x3fd2776c50f05be4,
    0xbfcec709dd768fe5, 0x3fca61761ec4e736, 0xbfc7153fbc64a79b, 0x3fc484d154f01b4a,
    0xbfc289e4a72c383c, 0x3fc0b32f285aee66,
];
#[rustfmt::skip]
const LOG2_TAB: [u64; 128] = [
    0x3ff724286bb1acf8, 0xbfe1095feecdb000,
    0x3ff6e1f766d2cca1, 0xbfe08494bd76d000,
    0x3ff6a13d0e30d48a, 0xbfe00143aee8f800,
    0x3ff661ec32d06c85, 0xbfdefec5360b4000,
    0x3ff623fa951198f8, 0xbfddfdd91ab7e000,
    0x3ff5e75ba4cf026c, 0xbfdcffae0cc79000,
    0x3ff5ac055a214fb8, 0xbfdc043811fda000,
    0x3ff571ed0f166e1e, 0xbfdb0b67323ae000,
    0x3ff53909590bf835, 0xbfda152f5a2db000,
    0x3ff5014fed61addd, 0xbfd9217f5af86000,
    0x3ff4cab88e487bd0, 0xbfd8304db0719000,
    0x3ff49539b4334fee, 0xbfd74189f9a9e000,
    0x3ff460cbdfafd569, 0xbfd6552bb5199000,
    0x3ff42d664ee4b953, 0xbfd56b23a29b1000,
    0x3ff3fb01111dd8a6, 0xbfd483650f5fa000,
    0x3ff3c995b70c5836, 0xbfd39de937f6a000,
    0x3ff3991c4ab6fd4a, 0xbfd2baa1538d6000,
    0x3ff3698e0ce099b5, 0xbfd1d98340ca4000,
    0x3ff33ae48213e7b2, 0xbfd0fa853a40e000,
    0x3ff30d191985bdb1, 0xbfd01d9c32e73000,
    0x3ff2e025cab271d7, 0xbfce857da2fa6000,
    0x3ff2b404cf13cd82, 0xbfccd3c8633d8000,
    0x3ff288b02c7ccb50, 0xbfcb26034c14a000,
    0x3ff25e2263944de5, 0xbfc97c1c2f4fe000,
    0x3ff234563d8615b1, 0xbfc7d6023f800000,
    0x3ff20b46e33eaf38, 0xbfc633a71a05e000,
    0x3ff1e2eefdcda3dd, 0xbfc494f5e9570000,
    0x3ff1bb4a580b3930, 0xbfc2f9e424e0a000,
    0x3ff19453847f2200, 0xbfc162595afdc000,
    0x3ff16e06c0d5d73c, 0xbfbf9c9a75bd8000,
    0x3ff1485f47b7e4c2, 0xbfbc7b575bf9c000,
    0x3ff12358ad0085d1, 0xbfb960c60ff48000,
    0x3ff0fef00f532227, 0xbfb64ce247b60000,
    0x3ff0db2077d03a8f, 0xbfb33f78b2014000,
    0x3ff0b7e6d65980d9, 0xbfb0387d1a42c000,
    0x3ff0953efe7b408d, 0xbfaa6f9208b50000,
    0x3ff07325cac53b83, 0xbfa47a954f770000,
    0x3ff05197e40d1b5c, 0xbf9d23a8c50c0000,
    0x3ff03091c1208ea2, 0xbf916a2629780000,
    0x3ff0101025b37e21, 0xbf7720f8d8e80000,
    0x3fefc07ef9caa76b, 0x3f86fe53b1500000,
    0x3fef4465d3f6f184, 0x3fa11ccce10f8000,
    0x3feecc079f84107f, 0x3fac4dfc8c8b8000,
    0x3fee573a99975ae8, 0x3fb3aa321e574000,
    0x3fede5d6f0bd3de6, 0x3fb918a0d08b8000,
    0x3fed77b681ff38b3, 0x3fbe72e9da044000,
    0x3fed0cb5724de943, 0x3fc1dcd2507f6000,
    0x3feca4b2dc0e7563, 0x3fc476ab03dea000,
    0x3fec3f8ee8d6cb51, 0x3fc7074377e22000,
    0x3febdd2b4f020c4c, 0x3fc98ede8ba94000,
    0x3feb7d6c006015ca, 0x3fcc0db86ad2e000,
    0x3feb20366e2e338f, 0x3fce840aafcee000,
    0x3feac57026295039, 0x3fd0790ab4678000,
    0x3fea6d01bc2731dd, 0x3fd1ac056801c000,
    0x3fea16d3bc3ff18b, 0x3fd2db11d4fee000,
    0x3fe9c2d14967fead, 0x3fd406464ec58000,
    0x3fe970e4f47c9902, 0x3fd52dbe093af000,
    0x3fe920fb3982bcf2, 0x3fd651902050d000,
    0x3fe8d30187f759f1, 0x3fd771d2cdeaf000,
    0x3fe886e5ebb9f66d, 0x3fd88e9c857d9000,
    0x3fe83c97b658b994, 0x3fd9a80155e16000,
    0x3fe7f405ffc61022, 0x3fdabe186ed3d000,
    0x3fe7ad22181415ca, 0x3fdbd0f2aea0e000,
    0x3fe767dcf99eff8c, 0x3fdce0a43dbf4000,
];
#[rustfmt::skip]
const POW_LOG_POLY: [u64; 7] = [
    0xbfe0000000000000, 0xbfe5555555555560, 0x3fe0000000000006, 0x3fe999999959554e,
    0xbfe555555529a47a, 0xbff2495b9b4845e9, 0x3ff0002b8b263fc3,
];
#[rustfmt::skip]
const POW_LOG_TAB: [u64; 384] = [
    0x3ff6a00000000000, 0xbfd62c82f2b9c800, 0x3cfab42428375680,
    0x3ff6800000000000, 0xbfd5d1bdbf580800, 0xbd1ca508d8e0f720,
    0x3ff6600000000000, 0xbfd5767717455800, 0xbd2362a4d5b6506d,
    0x3ff6400000000000, 0xbfd51aad872df800, 0xbce684e49eb067d5,
    0x3ff6200000000000, 0xbfd4be5f95777800, 0xbd041b6993293ee0,
    0x3ff6000000000000, 0xbfd4618bc21c6000, 0x3d13d82f484c84cc,
    0x3ff5e00000000000, 0xbfd404308686a800, 0x3cdc42f3ed820b3a,
    0x3ff5c00000000000, 0xbfd3a64c55694800, 0x3d20b1c686519460,
    0x3ff5a00000000000, 0xbfd347dd9a988000, 0x3d25594dd4c58092,
    0x3ff5800000000000, 0xbfd2e8e2bae12000, 0x3d267b1e99b72bd8,
    0x3ff5600000000000, 0xbfd2895a13de8800, 0x3d15ca14b6cfb03f,
    0x3ff5600000000000, 0xbfd2895a13de8800, 0x3d15ca14b6cfb03f,
    0x3ff5400000000000, 0xbfd22941fbcf7800, 0xbd165a242853da76,
    0x3ff5200000000000, 0xbfd1c898c1699800, 0xbd1fafbc68e75404,
    0x3ff5000000000000, 0xbfd1675cababa800, 0x3d1f1fc63382a8f0,
    0x3ff4e00000000000, 0xbfd1058bf9ae4800, 0xbd26a8c4fd055a66,
    0x3ff4c00000000000, 0xbfd0a324e2739000, 0xbd0c6bee7ef4030e,
    0x3ff4a00000000000, 0xbfd0402594b4d000, 0xbcf036b89ef42d7f,
    0x3ff4a00000000000, 0xbfd0402594b4d000, 0xbcf036b89ef42d7f,
    0x3ff4800000000000, 0xbfcfb9186d5e4000, 0x3d0d572aab993c87,
    0x3ff4600000000000, 0xbfcef0adcbdc6000, 0x3d2b26b79c86af24,
    0x3ff4400000000000, 0xbfce27076e2af000, 0xbd172f4f543fff10,
    0x3ff4200000000000, 0xbfcd5c216b4fc000, 0x3d21ba91bbca681b,
    0x3ff4000000000000, 0xbfcc8ff7c79aa000, 0x3d27794f689f8434,
    0x3ff4000000000000, 0xbfcc8ff7c79aa000, 0x3d27794f689f8434,
    0x3ff3e00000000000, 0xbfcbc286742d9000, 0x3d194eb0318bb78f,
    0x3ff3c00000000000, 0xbfcaf3c94e80c000, 0x3cba4e633fcd9066,
    0x3ff3a00000000000, 0xbfca23bc1fe2b000, 0xbd258c64dc46c1ea,
    0x3ff3a00000000000, 0xbfca23bc1fe2b000, 0xbd258c64dc46c1ea,
    0x3ff3800000000000, 0xbfc9525a9cf45000, 0xbd2ad1d904c1d4e3,
    0x3ff3600000000000, 0xbfc87fa06520d000, 0x3d2bbdbf7fdbfa09,
    0x3ff3400000000000, 0xbfc7ab890210e000, 0x3d2bdb9072534a58,
    0x3ff3400000000000, 0xbfc7ab890210e000, 0x3d2bdb9072534a58,
    0x3ff3200000000000, 0xbfc6d60fe719d000, 0xbd10e46aa3b2e266,
    0x3ff3000000000000, 0xbfc5ff3070a79000, 0xbd1e9e439f105039,
    0x3ff3000000000000, 0xbfc5ff3070a79000, 0xbd1e9e439f105039,
    0x3ff2e00000000000, 0xbfc526e5e3a1b000, 0xbd20de8b90075b8f,
    0x3ff2c00000000000, 0xbfc44d2b6ccb8000, 0x3d170cc16135783c,
    0x3ff2c00000000000, 0xbfc44d2b6ccb8000, 0x3d170cc16135783c,
    0x3ff2a00000000000, 0xbfc371fc201e9000, 0x3cf178864d27543a,
    0x3ff2800000000000, 0xbfc29552f81ff000, 0xbd248d301771c408,
    0x3ff2600000000000, 0xbfc1b72ad52f6000, 0xbd2e80a41811a396,
    0x3ff2600000000000, 0xbfc1b72ad52f6000, 0xbd2e80a41811a396,
    0x3ff2400000000000, 0xbfc0d77e7cd09000, 0x3d0a699688e85bf4,
    0x3ff2400000000000, 0xbfc0d77e7cd09000, 0x3d0a699688e85bf4,
    0x3ff2200000000000, 0xbfbfec9131dbe000, 0xbd2575545ca333f2,
    0x3ff2000000000000, 0xbfbe27076e2b0000, 0x3d2a342c2af0003c,
    0x3ff2000000000000, 0xbfbe27076e2b0000, 0x3d2a342c2af0003c,
    0x3ff1e00000000000, 0xbfbc5e548f5bc000, 0xbd1d0c57585fbe06,
    0x3ff1c00000000000, 0xbfba926d3a4ae000, 0x3d253935e85baac8,
    0x3ff1c00000000000, 0xbfba926d3a4ae000, 0x3d253935e85baac8,
    0x3ff1a00000000000, 0xbfb8c345d631a000, 0x3d137c294d2f5668,
    0x3ff1a00000000000, 0xbfb8c345d631a000, 0x3d137c294d2f5668,
    0x3ff1800000000000, 0xbfb6f0d28ae56000, 0xbd269737c93373da,
    0x3ff1600000000000, 0xbfb51b073f062000, 0x3d1f025b61c65e57,
    0x3ff1600000000000, 0xbfb51b073f062000, 0x3d1f025b61c65e57,
    0x3ff1400000000000, 0xbfb341d7961be000, 0x3d2c5edaccf913df,
    0x3ff1400000000000, 0xbfb341d7961be000, 0x3d2c5edaccf913df,
    0x3ff1200000000000, 0xbfb16536eea38000, 0x3d147c5e768fa309,
    0x3ff1000000000000, 0xbfaf0a30c0118000, 0x3d2d599e83368e91,
    0x3ff1000000000000, 0xbfaf0a30c0118000, 0x3d2d599e83368e91,
    0x3ff0e00000000000, 0xbfab42dd71198000, 0x3d1c827ae5d6704c,
    0x3ff0e00000000000, 0xbfab42dd71198000, 0x3d1c827ae5d6704c,
    0x3ff0c00000000000, 0xbfa77458f632c000, 0xbd2cfc4634f2a1ee,
    0x3ff0c00000000000, 0xbfa77458f632c000, 0xbd2cfc4634f2a1ee,
    0x3ff0a00000000000, 0xbfa39e87b9fec000, 0x3cf502b7f526feaa,
    0x3ff0a00000000000, 0xbfa39e87b9fec000, 0x3cf502b7f526feaa,
    0x3ff0800000000000, 0xbf9f829b0e780000, 0xbd2980267c7e09e4,
    0x3ff0800000000000, 0xbf9f829b0e780000, 0xbd2980267c7e09e4,
    0x3ff0600000000000, 0xbf97b91b07d58000, 0xbd288d5493faa639,
    0x3ff0400000000000, 0xbf8fc0a8b0fc0000, 0xbcdf1e7cf6d3a69c,
    0x3ff0400000000000, 0xbf8fc0a8b0fc0000, 0xbcdf1e7cf6d3a69c,
    0x3ff0200000000000, 0xbf7fe02a6b100000, 0xbd19e23f0dda40e4,
    0x3ff0200000000000, 0xbf7fe02a6b100000, 0xbd19e23f0dda40e4,
    0x3ff0000000000000, 0x0000000000000000, 0x0000000000000000,
    0x3ff0000000000000, 0x0000000000000000, 0x0000000000000000,
    0x3fefc00000000000, 0x3f80101575890000, 0xbd10c76b999d2be8,
    0x3fef800000000000, 0x3f90205658938000, 0xbd23dc5b06e2f7d2,
    0x3fef400000000000, 0x3f98492528c90000, 0xbd2aa0ba325a0c34,
    0x3fef000000000000, 0x3fa0415d89e74000, 0x3d0111c05cf1d753,
    0x3feec00000000000, 0x3fa466aed42e0000, 0xbd2c167375bdfd28,
    0x3fee800000000000, 0x3fa894aa149fc000, 0xbd197995d05a267d,
    0x3fee400000000000, 0x3faccb73cdddc000, 0xbd1a68f247d82807,
    0x3fee200000000000, 0x3faeea31c006c000, 0xbd0e113e4fc93b7b,
    0x3fede00000000000, 0x3fb1973bd1466000, 0xbd25325d560d9e9b,
    0x3feda00000000000, 0x3fb3bdf5a7d1e000, 0x3d2cc85ea5db4ed7,
    0x3fed600000000000, 0x3fb5e95a4d97a000, 0xbd2c69063c5d1d1e,
    0x3fed400000000000, 0x3fb700d30aeac000, 0x3cec1e8da99ded32,
    0x3fed000000000000, 0x3fb9335e5d594000, 0x3d23115c3abd47da,
    0x3fecc00000000000, 0x3fbb6ac88dad6000, 0xbd1390802bf768e5,
    0x3feca00000000000, 0x3fbc885801bc4000, 0x3d2646d1c65aacd3,
    0x3fec600000000000, 0x3fbec739830a2000, 0xbd2dc068afe645e0,
    0x3fec400000000000, 0x3fbfe89139dbe000, 0xbd2534d64fa10afd,
    0x3fec000000000000, 0x3fc1178e8227e000, 0x3d21ef78ce2d07f2,
    0x3febe00000000000, 0x3fc1aa2b7e23f000, 0x3d2ca78e44389934,
    0x3feba00000000000, 0x3fc2d1610c868000, 0x3d039d6ccb81b4a1,
    0x3feb800000000000, 0x3fc365fcb0159000, 0x3cc62fa8234b7289,
    0x3feb400000000000, 0x3fc4913d8333b000, 0x3d25837954fdb678,
    0x3feb200000000000, 0x3fc527e5e4a1b000, 0x3d2633e8e5697dc7,
    0x3feae00000000000, 0x3fc6574ebe8c1000, 0x3d19cf8b2c3c2e78,
    0x3feac00000000000, 0x3fc6f0128b757000, 0xbd25118de59c21e1,
    0x3feaa00000000000, 0x3fc7898d85445000, 0xbd1c661070914305,
    0x3fea600000000000, 0x3fc8beafeb390000, 0xbd073d54aae92cd1,
    0x3fea400000000000, 0x3fc95a5adcf70000, 0x3d07f22858a0ff6f,
    0x3fea000000000000, 0x3fca93ed3c8ae000, 0xbd28724350562169,
    0x3fe9e00000000000, 0x3fcb31d8575bd000, 0xbd0c358d4eace1aa,
    0x3fe9c00000000000, 0x3fcbd087383be000, 0xbd2d4bc4595412b6,
    0x3fe9a00000000000, 0x3fcc6ffbc6f01000, 0xbcf1ec72c5962bd2,
    0x3fe9600000000000, 0x3fcdb13db0d49000, 0xbd2aff2af715b035,
    0x3fe9400000000000, 0x3fce530effe71000, 0x3cc212276041f430,
    0x3fe9200000000000, 0x3fcef5ade4dd0000, 0xbcca211565bb8e11,
    0x3fe9000000000000, 0x3fcf991c6cb3b000, 0x3d1bcbecca0cdf30,
    0x3fe8c00000000000, 0x3fd07138604d5800, 0x3cf89cdb16ed4e91,
    0x3fe8a00000000000, 0x3fd0c42d67616000, 0x3d27188b163ceae9,
    0x3fe8800000000000, 0x3fd1178e8227e800, 0xbd2c210e63a5f01c,
    0x3fe8600000000000, 0x3fd16b5ccbacf800, 0x3d2b9acdf7a51681,
    0x3fe8400000000000, 0x3fd1bf99635a6800, 0x3d2ca6ed5147bdb7,
    0x3fe8200000000000, 0x3fd214456d0eb800, 0x3d0a87deba46baea,
    0x3fe7e00000000000, 0x3fd2bef07cdc9000, 0x3d2a9cfa4a5004f4,
    0x3fe7c00000000000, 0x3fd314f1e1d36000, 0xbd28e27ad3213cb8,
    0x3fe7a00000000000, 0x3fd36b6776be1000, 0x3d116ecdb0f177c8,
    0x3fe7800000000000, 0x3fd3c25277333000, 0x3d183b54b606bd5c,
    0x3fe7600000000000, 0x3fd419b423d5e800, 0x3d08e436ec90e09d,
    0x3fe7400000000000, 0x3fd4718dc271c800, 0xbd2f27ce0967d675,
    0x3fe7200000000000, 0x3fd4c9e09e173000, 0xbd2e20891b0ad8a4,
    0x3fe7000000000000, 0x3fd522ae0738a000, 0x3d2ebe708164c759,
    0x3fe6e00000000000, 0x3fd57bf753c8d000, 0x3d1fadedee5d40ef,
    0x3fe6c00000000000, 0x3fd5d5bddf596000, 0xbd0a0b2a08a465dc,
];

// ---------------------------------------------------------------------------
// fdlibm-derived: log10, expm1, sinh, cosh, tanh
// ---------------------------------------------------------------------------

/// Base-10 logarithm of a positive normal-range input (fdlibm `e_log10.c`).
fn log10_core(x: f64) -> f64 {
    const TWO54: f64 = 18_014_398_509_481_984.0;
    const IVLN10: f64 = asd_const(0x3fdb_cb7b_1526_e50e);
    const LOG10_2HI: f64 = asd_const(0x3fd3_4413_509f_6000);
    const LOG10_2LO: f64 = asd_const(0x3d59_fef3_11f1_2b36);
    let mut x = x;
    let mut hx = asu(x) as i64;
    let mut k: i32 = 0;
    if hx < 0x0010_0000_0000_0000 {
        if hx & 0x7fff_ffff_ffff_ffff == 0 {
            return f64::NEG_INFINITY;
        }
        if hx < 0 {
            return f64::NAN;
        }
        k -= 54;
        x *= TWO54;
        hx = asu(x) as i64;
    }
    if hx >= 0x7ff0_0000_0000_0000 {
        return x + x;
    }
    k += ((hx >> 52) - 1023) as i32;
    let i = ((k as u32) >> 31) as i64;
    let hx = (hx & 0x000f_ffff_ffff_ffff) | ((0x3ff - i) << 52);
    let y = (k as i64 + i) as f64;
    let x = asd(hx as u64);
    let z = fma_lazy(y, LOG10_2LO, IVLN10 * log_core(x));
    // `y·LOG10_2HI` is exact (11 + 40 bits), so this is the fused value.
    y * LOG10_2HI + z
}

/// `e^x - 1` (fdlibm `s_expm1.c`, with glibc's FMA fusions).
fn expm1_core(x: f64) -> f64 {
    const O_THRESHOLD: f64 = asd_const(0x4086_2e42_fefa_39ef);
    const LN2_HI: f64 = asd_const(0x3fe6_2e42_fee0_0000);
    const LN2_LO: f64 = asd_const(0x3dea_39ef_3579_3c76);
    const INVLN2: f64 = asd_const(0x3ff7_1547_652b_82fe);
    const Q1: f64 = asd_const(0xbfa1_1111_1111_10f4);
    const Q2: f64 = asd_const(0x3f5a_01a0_19fe_5585);
    const Q3: f64 = asd_const(0xbf14_ce19_9eaa_dbb7);
    const Q4: f64 = asd_const(0x3ed0_cfca_86e6_5239);
    const Q5: f64 = asd_const(0xbe8a_fdb7_6e09_c32d);
    let mut x = x;
    let mut hx = (asu(x) >> 32) as u32;
    let xsb = hx & 0x8000_0000;
    hx &= 0x7fff_ffff;
    if hx >= 0x4043_687a {
        if hx >= 0x4086_2e42 {
            if hx >= 0x7ff0_0000 {
                if ((hx & 0xfffff) | (asu(x) as u32)) != 0 {
                    return x + x;
                }
                return if xsb == 0 { x } else { -1.0 };
            }
            if x > O_THRESHOLD {
                return f64::INFINITY;
            }
        }
        if xsb != 0 {
            return -1.0;
        }
    }
    let k: i32;
    let mut c = 0.0;
    if hx > 0x3fd6_2e42 {
        let (hi, lo);
        if hx < 0x3ff0_a2b2 {
            if xsb == 0 {
                hi = x - LN2_HI;
                lo = LN2_LO;
                k = 1;
            } else {
                hi = x + LN2_HI;
                lo = -LN2_LO;
                k = -1;
            }
        } else {
            k = fma(INVLN2, x, if xsb == 0 { 0.5 } else { -0.5 }) as i32;
            let t = k as f64;
            hi = x - t * LN2_HI; // exact
            lo = t * LN2_LO;
        }
        x = hi - lo;
        c = (hi - x) - lo;
    } else if hx < 0x3c90_0000 {
        return x;
    } else {
        k = 0;
    }
    let hfx = 0.5 * x;
    let hxs = x * hfx;
    let r1 = fma(hxs, Q1, 1.0);
    let h2 = hxs * hxs;
    let r2 = fma(hxs, Q3, Q2);
    let h4 = h2 * h2;
    let r3 = fma(hxs, Q5, Q4);
    let r1 = fma(h4, r3, fma(h2, r2, r1));
    let t = fma(-r1, hfx, 3.0);
    let e = hxs * ((r1 - t) / fma(-x, t, 6.0));
    if k == 0 {
        return x - fma(x, e, -hxs);
    }
    let e = fma(x, e - c, -c);
    let e = e - hxs;
    if k == -1 {
        return 0.5 * (x - e) - 0.5;
    }
    if k == 1 {
        return if x < -0.25 {
            -2.0 * (e - (x + 0.5))
        } else {
            1.0 + 2.0 * (x - e)
        };
    }
    let add_exp = |y: f64, k: i32| asd(asu(y).wrapping_add((k as i64 as u64) << 52));
    if k <= -2 || k > 56 {
        let y = 1.0 - (e - x);
        return add_exp(y, k) - 1.0;
    }
    if k < 20 {
        let t = asd(((0x3ff0_0000u32 - (0x20_0000u32 >> k)) as u64) << 32);
        let y = t - (e - x);
        add_exp(y, k)
    } else {
        let t = asd(((0x3ff - k) as u64) << 52);
        let y = x - (e + t);
        let y = y + 1.0;
        add_exp(y, k)
    }
}

// ---------------------------------------------------------------------------
// Double-double arithmetic for the correctly-rounded functions
// ---------------------------------------------------------------------------

/// An unevaluated sum `hi + lo` with `|lo| <= ulp(hi)/2` (~106-bit precision).
#[derive(Clone, Copy)]
struct Dd {
    hi: f64,
    lo: f64,
}

impl Dd {
    const fn from_bits(h: u64, l: u64) -> Dd {
        Dd {
            hi: f64::from_bits(h),
            lo: f64::from_bits(l),
        }
    }
    const fn of(x: f64) -> Dd {
        Dd { hi: x, lo: 0.0 }
    }
    fn neg(self) -> Dd {
        Dd {
            hi: -self.hi,
            lo: -self.lo,
        }
    }
}

#[inline]
fn two_sum(a: f64, b: f64) -> (f64, f64) {
    let s = a + b;
    let bb = s - a;
    (s, (a - (s - bb)) + (b - bb))
}

#[inline]
fn dd_norm(a: f64, b: f64) -> Dd {
    let s = a + b;
    Dd {
        hi: s,
        lo: b - (s - a),
    }
}

fn dd_add(a: Dd, b: Dd) -> Dd {
    let (s, e) = two_sum(a.hi, b.hi);
    let (t, f) = two_sum(a.lo, b.lo);
    let n = dd_norm(s, e + t);
    dd_norm(n.hi, n.lo + f)
}

fn dd_sub(a: Dd, b: Dd) -> Dd {
    dd_add(a, b.neg())
}

fn dd_add_f(a: Dd, b: f64) -> Dd {
    let (s, e) = two_sum(a.hi, b);
    dd_norm(s, e + a.lo)
}

fn dd_mul(a: Dd, b: Dd) -> Dd {
    let (p, e) = two_prod(a.hi, b.hi);
    dd_norm(p, e + (a.hi * b.lo + a.lo * b.hi))
}

fn dd_mul_f(a: Dd, b: f64) -> Dd {
    let (p, e) = two_prod(a.hi, b);
    dd_norm(p, e + a.lo * b)
}

fn dd_div(a: Dd, b: Dd) -> Dd {
    let q1 = a.hi / b.hi;
    let r = dd_sub(a, dd_mul_f(b, q1));
    let q2 = r.hi / b.hi;
    let r = dd_sub(r, dd_mul_f(b, q2));
    let q3 = r.hi / b.hi;
    dd_add_f(dd_norm(q1, q2), q3)
}

fn dd_sqrt(a: Dd) -> Dd {
    if a.hi <= 0.0 {
        return Dd::of(0.0);
    }
    let s = sqrt(a.hi);
    let (p, e) = two_prod(s, s);
    dd_norm(s, ((a.hi - p) - e + a.lo) / (2.0 * s))
}

#[inline]
fn dd_tab(t: &[(u64, u64)], i: usize) -> Dd {
    Dd::from_bits(t[i].0, t[i].1)
}

/// Horner evaluation of `Σ coef[i]·z^i` in double-double.
fn dd_poly(z: Dd, coef: &[(u64, u64)]) -> Dd {
    let n = coef.len();
    let mut acc = dd_tab(coef, n - 1);
    for i in (0..n - 1).rev() {
        acc = dd_add(dd_mul(acc, z), dd_tab(coef, i));
    }
    acc
}

const PIO2_DD: Dd = Dd::from_bits(0x3ff921fb54442d18, 0x3c91a62633145c07);
const PI_DD: Dd = Dd::from_bits(0x400921fb54442d18, 0x3ca1a62633145c07);
const LN2_DD: Dd = Dd::from_bits(0x3fe62e42fefa39ef, 0x3c7abc9e3b39803f);
#[rustfmt::skip]
const ATAN_TAB: [(u64, u64); 65] = [
    (0x0000000000000000, 0x0000000000000000),
    (0x3f8fff555bbb729b, 0xbc2220c39d4dff50),
    (0x3f9ffd55bba97625, 0xbc35ec431444912c),
    (0x3fa7fb818430da2a, 0xbc086ef8f794f105),
    (0x3faff55bb72cfdea, 0xbc3c934d86d23f1d),
    (0x3fb3f59f0e7c559d, 0x3c5ac4ce285df847),
    (0x3fb7ee182602f10f, 0xbc5cfb654c0c3d98),
    (0x3fbbe39ebe6f07c3, 0x3c5f7b8f29a05987),
    (0x3fbfd5ba9aac2f6e, 0xbc4cd37686760c17),
    (0x3fc1e1fafb043727, 0xbc4b485914dacf8c),
    (0x3fc3d6eee8c6626c, 0x3c661a3b0ce9281b),
    (0x3fc5c9811e3ec26a, 0xbc5054ab2c010f3d),
    (0x3fc7b97b4bce5b02, 0x3c5347b0b4f881ca),
    (0x3fc9a6a8e96c8626, 0x3c4cf601e7b4348e),
    (0x3fcb90d7529260a2, 0x3c217b10d2e0e5ab),
    (0x3fcd77d5df205736, 0x3c6c648d1534597e),
    (0x3fcf5b75f92c80dd, 0x3c68ab6e3cf7afbd),
    (0x3fd09dc597d86362, 0x3c762e47390cb865),
    (0x3fd18bf5a30bf178, 0x3c630ca4748b1bf9),
    (0x3fd278372057ef46, 0xbc7077cdd36dfc81),
    (0x3fd362773707ebcc, 0xbc6963a544b672d8),
    (0x3fd44aa436c2af0a, 0xbc75d5e43c55b3ba),
    (0x3fd530ad9951cd4a, 0xbc62566480884082),
    (0x3fd614840309cfe2, 0xbc7a725715711f00),
    (0x3fd6f61941e4def1, 0xbc7c63aae6f6e918),
    (0x3fd7d5604b63b3f7, 0x3c769c885c2b249a),
    (0x3fd8b24d394a1b25, 0x3c7b6d0ba3748fa8),
    (0x3fd98cd5454d6b18, 0x3c79e6c988fd0a77),
    (0x3fda64eec3cc23fd, 0xbc724dec1b50b7ff),
    (0x3fdb3a911da65c6c, 0x3c7ae187b1ca5040),
    (0x3fdc0db4c94ec9f0, 0xbc7cc1ce70934c34),
    (0x3fdcde53432c1351, 0xbc7a2cfa4418f1ad),
    (0x3fddac670561bb4f, 0x3c7a2b7f222f65e2),
    (0x3fde77eb7f175a34, 0x3c70e53dc1bf3435),
    (0x3fdf40dd0b541418, 0xbc6a3992dc382a23),
    (0x3fe0039c73c1a40c, 0xbc8b32c949c9d593),
    (0x3fe0657e94db30d0, 0xbc7d5b495f6349e6),
    (0x3fe0c6145b5b43da, 0x3c5974fa13b5404f),
    (0x3fe1255d9bfbd2a9, 0xbc52bdaee1c0ee35),
    (0x3fe1835a88be7c13, 0x3c8c621cec00c301),
    (0x3fe1e00babdefeb4, 0xbc5928df287a668f),
    (0x3fe23b71e2cc9e6a, 0x3c6c421c9f38224e),
    (0x3fe2958e59308e31, 0xbc709e73b0c6c087),
    (0x3fe2ee628406cbca, 0x3c8c5d5e9ff0cf8d),
    (0x3fe345f01cce37bb, 0x3c81021137c71102),
    (0x3fe39c391cd4171a, 0xbc82304331d8bf46),
    (0x3fe3f13fb89e96f4, 0x3c7ecf8b492644f0),
    (0x3fe445065b795b56, 0xbc7f76d0163f79c8),
    (0x3fe4978fa3269ee1, 0x3c72419a87f2a458),
    (0x3fe4e8de5bb6ec04, 0x3c84a33dbeb3796c),
    (0x3fe538f57b89061f, 0xbc81bb74abda520c),
    (0x3fe587d81f732fbb, 0xbc75e5c9d8c5a950),
    (0x3fe5d58987169b18, 0x3c60028e4bc5e7ca),
    (0x3fe6220d115d7b8e, 0xbc62b785350ee8c1),
    (0x3fe66d663923e087, 0xbc76ea6febe8bbba),
    (0x3fe6b798920b3d99, 0xbc8a80386188c50e),
    (0x3fe700a7c5784634, 0xbc78c34d25aadef6),
    (0x3fe748978fba8e0f, 0x3c47b2a6165884a1),
    (0x3fe78f6bbd5d315e, 0x3c8406a089803740),
    (0x3fe7d528289fa093, 0x3c8560821e2f3aa9),
    (0x3fe819d0b7158a4d, 0xbc7bf76229d3b917),
    (0x3fe85d69576cc2c5, 0x3c66b66e7fc8b8c3),
    (0x3fe89ff5ff57f1f8, 0xbc855b9a5e177a1b),
    (0x3fe8e17aa99cc05e, 0xbc7ec182ab042f61),
    (0x3fe921fb54442d18, 0x3c81a62633145c07),
];
#[rustfmt::skip]
const LOG_TAB_DD: [(u64, u64); 47] = [
    (0xbfd68ac83e9c6a14, 0xbc5a64eadd740178),
    (0xbfd522ae0738a3d8, 0x3c68f7e9b38a6979),
    (0xbfd3c25277333184, 0x3c72ad27e50a8ec6),
    (0xbfd269621134db92, 0xbc7e0efadd9db02b),
    (0xbfd1178e8227e47c, 0x3c60e63a5f01c691),
    (0xbfcf991c6cb3b379, 0xbc6f665066f980a2),
    (0xbfcd1037f2655e7b, 0xbc660629242471a2),
    (0xbfca93ed3c8ad9e3, 0xbc6bcafa9de97203),
    (0xbfc823c16551a3c2, 0x3c61232ce70be781),
    (0xbfc5bf406b543db2, 0x3c21f5b44c0df7e7),
    (0xbfc365fcb0159016, 0xbc57d411a5b944ad),
    (0xbfc1178e8227e47c, 0x3c50e63a5f01c691),
    (0xbfbda727638446a2, 0xbc5401fa71733019),
    (0xbfb9335e5d594989, 0x3c5478a85704ccb7),
    (0xbfb4d3115d207eac, 0xbc5769f42c7842cc),
    (0xbfb08598b59e3a07, 0x3c5dd7009902bf32),
    (0xbfa894aa149fb343, 0xbc3a8be97660a23d),
    (0xbfa0415d89e74444, 0xbc4c05cf1d753622),
    (0xbf90205658935847, 0xbc327c8e8416e71f),
    (0x0000000000000000, 0x0000000000000000),
    (0x3f8fc0a8b0fc03e4, 0xbc183092c59642a1),
    (0x3f9f829b0e783300, 0x3c333e3f04f1ef23),
    (0x3fa77458f632dcfc, 0x3c418d3ca87b9296),
    (0x3faf0a30c01162a6, 0x3c485f325c5bbacd),
    (0x3fb341d7961bd1d1, 0xbc5b599f227becbb),
    (0x3fb6f0d28ae56b4c, 0xbc5906d99184b992),
    (0x3fba926d3a4ad563, 0x3c5942f48aa70ea9),
    (0x3fbe27076e2af2e6, 0xbc361578001e0162),
    (0x3fc0d77e7cd08e59, 0x3c69a5dc5e9030ac),
    (0x3fc29552f81ff523, 0x3c6301771c407dbf),
    (0x3fc44d2b6ccb7d1e, 0x3c69f4f6543e1f88),
    (0x3fc5ff3070a793d4, 0xbc5bc60efafc6f6e),
    (0x3fc7ab890210d909, 0x3c4be36b2d6a0608),
    (0x3fc9525a9cf456b4, 0x3c6d904c1d4e2e26),
    (0x3fcaf3c94e80bff3, 0xbc5398cff3641985),
    (0x3fcc8ff7c79a9a22, 0xbc64f689f8434012),
    (0x3fce27076e2af2e6, 0xbc461578001e0162),
    (0x3fcfb9186d5e3e2b, 0xbc6caaae64f21acb),
    (0x3fd0a324e27390e3, 0x3c77dcfde8061c03),
    (0x3fd1675cababa60e, 0x3c2ce63eab883717),
    (0x3fd22941fbcf7966, 0xbc776f5eb09628af),
    (0x3fd2e8e2bae11d31, 0xbc78f4cdb95ebdf9),
    (0x3fd3a64c556945ea, 0xbc6c68651945f97c),
    (0x3fd4618bc21c5ec2, 0x3c7f42decdeccf1d),
    (0x3fd51aad872df82d, 0x3c43927ac19f55e3),
    (0x3fd5d1bdbf5809ca, 0x3c74236383dc7fe1),
    (0x3fd686c81e9b14af, 0xbc6ddea0f7f58e3d),
];
#[rustfmt::skip]
const ATAN_COEF: [(u64, u64); 10] = [
    (0x3ff0000000000000, 0x0000000000000000),
    (0xbfd5555555555555, 0xbc75555555555555),
    (0x3fc999999999999a, 0xbc6999999999999a),
    (0xbfc2492492492492, 0xbc62492492492492),
    (0x3fbc71c71c71c71c, 0x3c5c71c71c71c71c),
    (0xbfb745d1745d1746, 0x3c4745d1745d1746),
    (0x3fb3b13b13b13b14, 0xbc53b13b13b13b14),
    (0xbfb1111111111111, 0xbc31111111111111),
    (0x3fae1e1e1e1e1e1e, 0x3c2e1e1e1e1e1e1e),
    (0xbfaaf286bca1af28, 0xbc4af286bca1af28),
];
#[rustfmt::skip]
const ATANH_COEF: [(u64, u64); 10] = [
    (0x3ff0000000000000, 0x0000000000000000),
    (0x3fd5555555555555, 0x3c75555555555555),
    (0x3fc999999999999a, 0xbc6999999999999a),
    (0x3fc2492492492492, 0x3c62492492492492),
    (0x3fbc71c71c71c71c, 0x3c5c71c71c71c71c),
    (0x3fb745d1745d1746, 0xbc4745d1745d1746),
    (0x3fb3b13b13b13b14, 0xbc53b13b13b13b14),
    (0x3fb1111111111111, 0x3c31111111111111),
    (0x3fae1e1e1e1e1e1e, 0x3c2e1e1e1e1e1e1e),
    (0x3faaf286bca1af28, 0x3c4af286bca1af28),
];

// ---------------------------------------------------------------------------
// Trigonometric functions
// ---------------------------------------------------------------------------

/// Sine, bit for bit as glibc's (a port of its IBM Accurate
/// Mathematical Library routine).
pub fn sin(x: f64) -> f64 {
    ibm::sin(x)
}

/// Cosine, bit for bit as glibc's (a port of its IBM Accurate
/// Mathematical Library routine).
pub fn cos(x: f64) -> f64 {
    ibm::cos(x)
}

/// Tangent, bit for bit as glibc's (a port of its IBM Accurate
/// Mathematical Library routine).
pub fn tan(x: f64) -> f64 {
    ibm::tan(x)
}

/// `atan(t)` in double-double for `0 <= t <= ~1`: `atan(c) + atan(u)` with
/// `c = j/64` from a table and `u = (t-c)/(1+c·t)`, `|u| <= 2^-7`.
fn atan_small_dd(t: Dd) -> Dd {
    let j = round(t.hi * 64.0) as usize;
    let c = j as f64 / 64.0;
    let u = dd_div(dd_add_f(t, -c), dd_add_f(dd_mul_f(t, c), 1.0));
    let s = dd_mul(u, dd_poly(dd_mul(u, u), &ATAN_COEF));
    if j == 0 {
        s
    } else {
        dd_add(dd_tab(&ATAN_TAB, j), s)
    }
}

/// `atan(t)` in double-double for finite `t >= 0` (`t.hi <= 2^70`).
fn atan_dd(t: Dd) -> Dd {
    if t.hi > 1.0 {
        dd_sub(PIO2_DD, atan_small_dd(dd_div(Dd::of(1.0), t)))
    } else {
        atan_small_dd(t)
    }
}

/// Arctangent, bit for bit as glibc's (a port of its IBM Accurate
/// Mathematical Library routine).
pub fn atan(x: f64) -> f64 {
    ibm::atan(x)
}

/// Unbiased binary exponent of a finite non-zero `x` (subnormals included).
fn ilogb(x: f64) -> i32 {
    let b = asu(x) & 0x7fff_ffff_ffff_ffff;
    let e = (b >> 52) as i32;
    if e == 0 {
        -1011 - b.leading_zeros() as i32
    } else {
        e - 1023
    }
}

/// `x·2^k`, exact while the result stays normal.
fn scale2(x: f64, k: i32) -> f64 {
    if k > 1023 {
        x * pow2(1023) * pow2(k - 1023)
    } else if k < -1022 {
        x * pow2(-1022) * pow2(k + 1022)
    } else {
        x * pow2(k)
    }
}

/// Two-argument arctangent with quadrant resolution (correctly rounded).
///
/// Follows IEEE signed-zero conventions (matching SQLite/`atan2(3)`): the sign
/// bits of `y` *and* `x` — including `-0.0` — select the branch, so e.g.
/// `atan2(-0.0, -1) = -π` and `atan2(0.0, -0.0) = +π`.
pub fn atan2(y: f64, x: f64) -> f64 {
    if y.is_nan() || x.is_nan() {
        return y + x;
    }
    let y_neg = y.is_sign_negative();
    let x_neg = x.is_sign_negative();
    let sgn = |v: f64| if y_neg { -v } else { v };
    if y == 0.0 {
        return if x_neg { sgn(PI_DD.hi) } else { y };
    }
    if x == 0.0 {
        return sgn(PIO2_DD.hi);
    }
    if x.is_infinite() {
        if y.is_infinite() {
            let v = if x_neg {
                dd_mul_f(PI_DD, 0.75).hi
            } else {
                PIO2_DD.hi * 0.5
            };
            return sgn(v);
        }
        return if x_neg { sgn(PI_DD.hi) } else { sgn(0.0) };
    }
    if y.is_infinite() {
        return sgn(PIO2_DD.hi);
    }
    let ey = ilogb(y);
    let ex = ilogb(x);
    if ey - ex > 70 {
        return sgn(PIO2_DD.hi);
    }
    if ex - ey > 70 {
        // |y/x| < 2^-69: atan2 is y/x (x > 0) or ±π (x < 0) after rounding.
        return if x_neg { sgn(PI_DD.hi) } else { y / x };
    }
    let xs = scale2(abs(x), -ex);
    let ys = scale2(abs(y), -ex);
    let mut a = atan_dd(dd_div(Dd::of(ys), Dd::of(xs)));
    if x_neg {
        a = dd_sub(PI_DD, a);
    }
    sgn(a.hi)
}

/// Arcsine (correctly rounded, matching glibc).
pub fn asin(x: f64) -> f64 {
    if x.is_nan() || !(-1.0..=1.0).contains(&x) {
        return f64::NAN;
    }
    let a = abs(x);
    if a < 1.0e-9 {
        return x;
    }
    let v = if a == 1.0 {
        PIO2_DD.hi
    } else {
        // asin(a) = atan(a / sqrt(1 - a²)), with 1 - a² exact in dd.
        let (p, e) = two_prod(a, a);
        let (s, t) = two_sum(1.0, -p);
        let w = dd_add_f(dd_norm(s, t), -e);
        atan_dd(dd_div(Dd::of(a), dd_sqrt(w))).hi
    };
    if x < 0.0 { -v } else { v }
}

/// Arccosine (correctly rounded, matching glibc).
pub fn acos(x: f64) -> f64 {
    if x.is_nan() || !(-1.0..=1.0).contains(&x) {
        return f64::NAN;
    }
    if x == 1.0 {
        return 0.0;
    }
    if x == -1.0 {
        return PI_DD.hi;
    }
    // acos(x) = 2·atan(sqrt((1-x)/(1+x))).
    let (a, b) = two_sum(1.0, -x);
    let (c, d) = two_sum(1.0, x);
    let q = dd_div(dd_norm(a, b), dd_norm(c, d));
    2.0 * atan_dd(dd_sqrt(q)).hi
}

// ---------------------------------------------------------------------------
// Logarithms in double-double (for asinh / acosh / atanh)
// ---------------------------------------------------------------------------

/// `atanh(s) = s + s³/3 + s⁵/5 + …` for `|s| <= 2^-6`.
fn atanh_series_dd(s: Dd) -> Dd {
    dd_mul(s, dd_poly(dd_mul(s, s), &ATANH_COEF))
}

/// Natural log of a positive, normal double-double.
fn log_dd(x: Dd) -> Dd {
    let mut k = ilogb(x.hi);
    let mut m = Dd {
        hi: scale2(x.hi, -k),
        lo: scale2(x.lo, -k),
    };
    if m.hi > core::f64::consts::SQRT_2 {
        m = Dd {
            hi: m.hi * 0.5,
            lo: m.lo * 0.5,
        };
        k += 1;
    }
    let j = round(m.hi * 64.0) as usize; // 45..=91
    let c = j as f64 / 64.0;
    let s = dd_div(dd_add_f(m, -c), dd_add_f(m, c));
    let ser = dd_mul_f(atanh_series_dd(s), 2.0);
    let base = dd_add(dd_mul_f(LN2_DD, k as f64), dd_tab(&LOG_TAB_DD, j - 45));
    dd_add(base, ser)
}

/// `log(1 + u)` for a double-double `u > -1`.
fn log1p_dd(u: Dd) -> Dd {
    if abs(u.hi) < 0.015_625 {
        let s = dd_div(u, dd_add_f(u, 2.0));
        dd_mul_f(atanh_series_dd(s), 2.0)
    } else {
        log_dd(dd_add_f(u, 1.0))
    }
}

/// Inverse hyperbolic sine (correctly rounded, matching glibc).
pub fn asinh(x: f64) -> f64 {
    if !x.is_finite() || abs(x) < 1.0e-9 {
        return x;
    }
    let a = abs(x);
    let v = if a > 268_435_456.0 {
        // asinh(a) = ln(2a) + 1/(4a²) - …
        let l = dd_add(log_dd(Dd::of(a)), LN2_DD);
        dd_add_f(l, 0.25 / (a * a))
    } else if a > 2.0 {
        let (p, e) = two_prod(a, a);
        let w = dd_add_f(dd_add_f(dd_norm(p, e), 1.0), 0.0);
        log_dd(dd_add_f(dd_sqrt(w), a))
    } else {
        // log1p(a + a²/(1 + sqrt(1 + a²)))
        let (p, e) = two_prod(a, a);
        let a2 = dd_norm(p, e);
        let den = dd_add_f(dd_sqrt(dd_add_f(a2, 1.0)), 1.0);
        log1p_dd(dd_add_f(dd_div(a2, den), a))
    };
    if x < 0.0 { -v.hi } else { v.hi }
}

/// Inverse hyperbolic cosine (correctly rounded, matching glibc).
pub fn acosh(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    if x < 1.0 {
        return f64::NAN;
    }
    if x == 1.0 {
        return 0.0;
    }
    if x.is_infinite() {
        return x;
    }
    let v = if x > 268_435_456.0 {
        let l = dd_add(log_dd(Dd::of(x)), LN2_DD);
        dd_add_f(l, -0.25 / (x * x))
    } else if x >= 2.0 {
        let (p, e) = two_prod(x, x);
        let w = dd_add_f(dd_norm(p, e), -1.0);
        log_dd(dd_add_f(dd_sqrt(w), x))
    } else {
        // log1p(t + sqrt(2t + t²)), t = x - 1 (exact).
        let t = x - 1.0;
        let (p, e) = two_prod(t, t);
        let w = dd_add_f(dd_norm(p, e), 2.0 * t);
        log1p_dd(dd_add_f(dd_sqrt(w), t))
    };
    v.hi
}

/// Inverse hyperbolic tangent (correctly rounded, matching glibc).
pub fn atanh(x: f64) -> f64 {
    if x.is_nan() {
        return x;
    }
    let a = abs(x);
    if a > 1.0 {
        return f64::NAN;
    }
    if a == 1.0 {
        return if x > 0.0 {
            f64::INFINITY
        } else {
            f64::NEG_INFINITY
        };
    }
    if a < 1.0e-9 {
        return x;
    }
    let v = if a < 0.015_625 {
        atanh_series_dd(Dd::of(a))
    } else {
        let (p, q) = two_sum(1.0, a);
        let (r, s) = two_sum(1.0, -a);
        let ratio = dd_div(dd_norm(p, q), dd_norm(r, s));
        dd_mul_f(log_dd(ratio), 0.5)
    };
    if x < 0.0 { -v.hi } else { v.hi }
}

// ---------------------------------------------------------------------------
// Public wrappers with SQLite's domain conventions
// ---------------------------------------------------------------------------

/// `e^x`, bit-exact with glibc's `exp`.
pub fn exp(x: f64) -> f64 {
    exp_core(x)
}

/// Natural logarithm, bit-exact with glibc's `log`.
///
/// Non-positive inputs are a *domain error*: `ln(x)` for `x <= 0` returns `NaN`
/// (which the dispatch layer maps to SQL `NULL`, matching SQLite's `ln(0)` and
/// `ln(-1)`), rather than the mathematical `-∞` limit at zero.
pub fn ln(x: f64) -> f64 {
    if x.is_nan() || x <= 0.0 {
        return f64::NAN;
    }
    log_core(x)
}

/// Base-10 logarithm (`NaN` for `x <= 0`, like [`ln`]).
pub fn log10(x: f64) -> f64 {
    if x.is_nan() || x <= 0.0 {
        return f64::NAN;
    }
    log10_core(x)
}

/// Base-2 logarithm (`NaN` for `x <= 0`, like [`ln`]).
pub fn log2(x: f64) -> f64 {
    if x.is_nan() || x <= 0.0 {
        return f64::NAN;
    }
    log2_core(x)
}

/// `base^y`, bit-exact with glibc's `pow` (so a negative base to a non-integer
/// power is `NaN`, `0^negative` is `+∞`, and overflow is `±∞`).
pub fn pow(base: f64, y: f64) -> f64 {
    pow_core(base, y)
}

/// Hyperbolic sine (fdlibm `e_sinh.c`).
pub fn sinh(x: f64) -> f64 {
    const SHUGE: f64 = 1.0e307;
    let jx = (asu(x) >> 32) as u32 as i32;
    let ix = jx & 0x7fff_ffff;
    if ix >= 0x7ff0_0000 {
        return x + x;
    }
    let h = if jx < 0 { -0.5 } else { 0.5 };
    if ix < 0x4036_0000 {
        if ix < 0x3e30_0000 {
            return x;
        }
        let t = expm1_core(abs(x));
        if ix < 0x3ff0_0000 {
            return h * (2.0 * t - t * t / (t + 1.0)); // `2·t` is exact
        }
        return h * (t + t / (t + 1.0));
    }
    if ix < 0x4086_2e42 {
        return h * exp_core(abs(x));
    }
    let lx = asu(x) as u32;
    if ix < 0x4086_33ce || (ix == 0x4086_33ce && lx <= 0x8fb9_f87d) {
        let w = exp_core(0.5 * abs(x));
        let t = h * w;
        return t * w;
    }
    x * SHUGE
}

/// Hyperbolic cosine (fdlibm `e_cosh.c`).
pub fn cosh(x: f64) -> f64 {
    let ix = ((asu(x) >> 32) as u32) & 0x7fff_ffff;
    if ix < 0x4036_0000 {
        if ix < 0x3fd6_2e43 {
            if ix < 0x3c80_0000 {
                return 1.0;
            }
            let t = expm1_core(abs(x));
            let w = 1.0 + t;
            return 1.0 + (t * t) / (w + w);
        }
        let t = exp_core(abs(x));
        return 0.5 * t + 0.5 / t; // `0.5·t` is exact
    }
    if ix < 0x4086_2e42 {
        return 0.5 * exp_core(abs(x));
    }
    let fix = asu(x) & 0x7fff_ffff_ffff_ffff;
    if fix <= 0x4086_33ce_8fb9_f87d {
        let w = exp_core(0.5 * abs(x));
        let t = 0.5 * w;
        return t * w;
    }
    if ix >= 0x7ff0_0000 {
        return x * x;
    }
    f64::INFINITY
}

/// Hyperbolic tangent (fdlibm `s_tanh.c`).
pub fn tanh(x: f64) -> f64 {
    let jx = (asu(x) >> 32) as u32 as i32;
    let lx = asu(x) as u32;
    let ix = jx & 0x7fff_ffff;
    if ix >= 0x7ff0_0000 {
        return if jx >= 0 {
            1.0 / x + 1.0
        } else {
            1.0 / x - 1.0
        };
    }
    let z = if ix < 0x4036_0000 {
        if (ix as u32 | lx) == 0 {
            return x;
        }
        if ix < 0x3c80_0000 {
            return x * (1.0 + x);
        }
        if ix >= 0x3ff0_0000 {
            let t = expm1_core(2.0 * abs(x));
            1.0 - 2.0 / (t + 2.0)
        } else {
            let t = expm1_core(-2.0 * abs(x));
            -t / (t + 2.0)
        }
    } else {
        1.0
    };
    if jx >= 0 { z } else { -z }
}

/// Degrees from radians. Grouped as `x · (180/π)` to match SQLite bit-for-bit.
pub fn degrees(x: f64) -> f64 {
    x * (180.0 / PI)
}

/// Radians from degrees. Grouped as `x · (π/180)` to match SQLite bit-for-bit
/// (a left-to-right `x·π/180` rounds the intermediate `x·π` and can differ in
/// the last digit).
pub fn radians(x: f64) -> f64 {
    x * (PI / 180.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn close(a: f64, b: f64) {
        assert!((a - b).abs() <= 1e-10 * (1.0 + b.abs()), "{a} vs {b}");
    }

    #[test]
    #[allow(clippy::approx_constant)] // literal reference values for known angles
    fn transcendental() {
        close(sqrt(2.0), core::f64::consts::SQRT_2);
        close(sqrt(1e300), 1e150);
        close(exp(1.0), core::f64::consts::E);
        close(ln(core::f64::consts::E), 1.0);
        close(ln(1000.0), 6.907_755_278_982_137);
        close(log10(1000.0), 3.0);
        close(log2(1024.0), 10.0);
        close(pow(2.0, 0.5), core::f64::consts::SQRT_2);
        close(pow(9.0, 0.5), 3.0);
        close(sin(1.0), 0.841_470_984_807_896_5);
        close(cos(1.0), 0.540_302_305_868_139_8);
        close(tan(1.0), 1.557_407_724_654_902_3);
        close(sin(10.0), -0.544_021_110_889_369_8);
        close(atan(1.0), PI / 4.0);
        close(atan2(1.0, 1.0), PI / 4.0);
        close(asin(0.5), 0.523_598_775_598_298_9);
        close(acos(0.5), 1.047_197_551_196_597_7);
        close(sinh(1.0), 1.175_201_193_643_801_4);
        close(cosh(1.0), 1.543_080_634_815_243_7);
        close(tanh(0.5), 0.462_117_157_260_009_8);
        close(asinh(1.0), 0.881_373_587_019_543);
        close(acosh(2.0), 1.316_957_896_924_816_7);
        close(atanh(0.5), 0.549_306_144_334_054_8);
        close(degrees(PI), 180.0);
        close(radians(180.0), PI);
        close(ceil(2.1), 3.0);
        close(ceil(-2.1), -2.0);
    }

    #[test]
    fn basics() {
        assert_eq!(abs(-3.5), 3.5);
        assert_eq!(trunc(3.9), 3.0);
        assert_eq!(trunc(-3.9), -3.0);
        assert_eq!(floor(-3.1), -4.0);
        assert_eq!(round(2.5), 3.0);
        assert_eq!(round(-2.5), -3.0);
        assert_eq!(round(2.4), 2.0);
        assert_eq!(powi(10.0, 3), 1000.0);
        assert_eq!(powi(2.0, 10), 1024.0);
        assert_eq!(fmod(7.5, 2.0), 1.5);
    }

    #[test]
    fn fmod_is_overflow_free() {
        // Normal cases keep C-`fmod` semantics (sign of the dividend).
        assert_eq!(fmod(7.5, 2.0), 1.5);
        assert_eq!(fmod(-7.5, 2.0), -1.5);
        assert_eq!(fmod(7.5, -2.0), 1.5);
        assert_eq!(fmod(1e10, 3.0), 1.0);
        assert_eq!(fmod(3.0, 7.0), 3.0);
        // A division `x/y` that would overflow no longer poisons the result to
        // `±∞`; the true (glibc-equal) remainder is returned.
        assert_eq!(fmod(1e308, 1e-300), 1e308 % 1e-300);
        assert!(fmod(1e308, 1e-300).is_finite());
        // Domain: zero divisor and non-finite dividend are NaN (⇒ SQL NULL).
        assert!(fmod(5.0, 0.0).is_nan());
        assert!(fmod(f64::INFINITY, 2.0).is_nan());
        assert_eq!(fmod(2.0, f64::INFINITY), 2.0);
    }

    #[test]
    fn exp_overflow_underflow() {
        // A large argument overflows to +∞ (SQLite renders this as `Inf`), the
        // mirror underflows to the gradual-underflow tail rather than NaN.
        assert!(exp(710.0).is_infinite() && exp(710.0) > 0.0);
        assert!(exp(1000.0).is_infinite());
        // A huge argument must not overflow the internal i32 exponent cast.
        assert!(exp(1e308).is_infinite());
        assert_eq!(exp(-1000.0), 0.0);
        assert_eq!(exp(-1e308), 0.0);
        // `exp(-745)` lands on the smallest positive subnormal (matches SQLite's
        // `4.94065645841247e-324`); `exp(-746)` flushes to exactly 0.
        assert_eq!(exp(-745.0), f64::from_bits(1));
        assert_eq!(exp(-746.0), 0.0);
        // Edge of the finite range stays finite and accurate.
        assert!(exp(709.0).is_finite());
        close(exp(709.0), 8.218_407_461_554_972e307);
        // Improved accuracy: these now round to SQLite's 15-significant-digit
        // output (previously ~1 ulp low).
        close(exp(1.0), core::f64::consts::E);
    }

    #[test]
    fn ln_domain_is_nan() {
        // `ln(x <= 0)` is a domain error (NaN ⇒ SQL NULL), not the `-∞` limit, so
        // the dispatch layer reports NULL exactly like SQLite's `ln(0)`/`ln(-1)`.
        assert!(ln(0.0).is_nan());
        assert!(ln(-1.0).is_nan());
        assert!(log2(0.0).is_nan());
        assert!(log10(0.0).is_nan());
    }

    #[test]
    fn pow_edges() {
        // Poles and overflow yield ±∞; a negative base keeps its parity sign even
        // beyond the exact-`powi` range.
        assert!(pow(0.0, -1.0).is_infinite() && pow(0.0, -1.0) > 0.0);
        assert!(pow(0.0, -0.5).is_infinite() && pow(0.0, -0.5) > 0.0);
        assert_eq!(pow(0.0, 0.5), 0.0);
        assert!(pow(2.0, 2000.0).is_infinite());
        assert!(pow(-2.0, 2000.0).is_infinite() && pow(-2.0, 2000.0) > 0.0);
        assert!(pow(-2.0, 1025.0).is_infinite() && pow(-2.0, 1025.0) < 0.0);
        // Non-integer power of a negative base is a domain error.
        assert!(pow(-8.0, 1.0 / 3.0).is_nan());
        // `x**0.5` routed through the correctly-rounded sqrt.
        assert_eq!(pow(2.0, 0.5), sqrt(2.0));
        assert_eq!(pow(0.5, -0.5), sqrt(2.0));
        assert_eq!(pow(0.0, 0.0), 1.0);
    }

    #[test]
    fn atan2_signed_zero() {
        // IEEE signed-zero conventions: the sign bits of both arguments select
        // the branch (matches SQLite / atan2(3)).
        close(atan2(-0.0, -1.0), -PI);
        close(atan2(0.0, -1.0), PI);
        close(atan2(0.0, -0.0), PI);
        close(atan2(-0.0, -0.0), -PI);
        // On the +x axis the result is ±0 (rendered as `0.0` either way).
        assert_eq!(atan2(-0.0, 1.0), 0.0);
        assert_eq!(atan2(0.0, 1.0), 0.0);
    }

    #[test]
    fn trig_large_argument_bounded_and_accurate() {
        // Before the Payne–Hanek reduction, `k as i64` overflowed for |x| past
        // ~9.2e18, so `sin(1e20)` returned ~-1.5e45 (nonsense). Every result must
        // now stay in [-1, 1] and match the libm reference sqlite uses.
        for &x in &[1e15, 1e18, 1e20, 1e100, 1e300] {
            for &s in &[1.0, -1.0] {
                let v = s * x;
                assert!(sin(v).abs() <= 1.0, "sin({v}) = {} out of range", sin(v));
                assert!(cos(v).abs() <= 1.0, "cos({v}) = {} out of range", cos(v));
                // sin² + cos² == 1 to full precision confirms the reduction is
                // internally consistent (a bad `k`/`r` breaks this identity).
                let id = sin(v) * sin(v) + cos(v) * cos(v);
                assert!((id - 1.0).abs() < 1e-12, "sin²+cos²({v}) = {id}");
            }
        }
        // Reference values from sqlite3 3.50.4 (system libm).
        close(sin(1e20), -0.645_251_285_265_781);
        close(cos(1e20), 0.763_970_404_441_728);
        close(tan(1e20), -0.844_602_463_019_884);
        close(sin(1e300), -0.817_881_912_115_909);
        // Boundary just below the fast-path cutoff stays accurate too.
        close(sin(1.6e6), -0.541_401_092_198_301);
    }

    #[test]
    fn sqrt_correctly_rounded() {
        // A case the previous reduced-scale rounding missed by one ulp.
        assert_eq!(sqrt(5.740_547_787_712_544e29), 757_664_027_634_448.5);
        assert_eq!(sqrt(4.0), 2.0);
        assert_eq!(sqrt(0.0), 0.0);
        assert!(sqrt(-1.0).is_nan());
        // Subnormal inputs (the old Newton iteration was off here).
        assert_eq!(
            sqrt(f64::from_bits(0x0003_4beb_e47d_8b92)).to_bits(),
            0x1fed_0ce2_2e5e_4a47
        );
        assert_eq!(sqrt(f64::from_bits(1)), 2.2227587494850775e-162);
    }

    /// The `no_std` square root gives the hardware's bits.
    #[cfg(feature = "std")]
    #[test]
    fn sqrt_soft_matches_hardware() {
        let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
        for i in 0..1_000_000u64 {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            // Positive finite doubles, subnormals included, and squares of
            // doubles and their neighbours (exact roots, near-midpoints).
            let bits = match i % 4 {
                0 => x >> 12,
                1 => {
                    let r = f64::from_bits((x & 0x3fff_ffff_ffff_ffff) | 0x2000_0000_0000_0000);
                    (r * r).to_bits().wrapping_add((x >> 62).wrapping_sub(1))
                }
                _ => x & 0x7fef_ffff_ffff_ffff,
            };
            let v = f64::from_bits(bits);
            assert_eq!(sqrt_soft(v).to_bits(), v.sqrt().to_bits(), "{v:e}");
        }
        for v in [
            0.0,
            f64::INFINITY,
            f64::MIN_POSITIVE,
            f64::MAX,
            1.0,
            2.0,
            0.25,
        ] {
            assert_eq!(sqrt_soft(v).to_bits(), v.sqrt().to_bits());
        }
    }

    #[test]
    fn libm_bit_exact() {
        // Reference bits from glibc 2.43 (what the sqlite3 CLI computes).
        let cases: [(f64, u64); 13] = [
            (atan(0.5), 0x3fdd_ac67_0561_bb4f),
            (exp(1.0), 0x4005_bf0a_8b14_5769),
            (ln(10.0), 0x4002_6bb1_bbb5_5516),
            (pow(2.5, 3.5), 0x4038_b48e_2979_3d2f),
            (sin(1e22), 0xbfeb_453a_b76b_f397),
            (tan(1.0), 0x3ff8_eb24_5cbe_e3a6),
            (asinh(1.0), 0x3fec_3436_6179_d427),
            (cosh(2.0), 0x400e_18fa_0df2_d9bc),
            (log10(2.0), 0x3fd3_4413_509f_79ff),
            (log2(3.0), 0x3ff9_5c01_a39f_bd68),
            (exp(-740.0), 0x0000_0000_0000_0055),
            (acos(0.3), 0x3ff4_41f5_ecbe_ef59),
            (atanh(0.5), 0x3fe1_93ea_7aad_030b),
        ];
        for (i, (got, want)) in cases.iter().enumerate() {
            assert_eq!(got.to_bits(), *want, "case {i}: {got}");
        }
        assert_eq!(tanh(0.3).to_bits(), 0x3fd2_a4dd_a7d9_14fa);
    }

    #[test]
    fn fma_single_rounding() {
        // 0.1·0.2 differs from its rounded product by a tiny residual.
        assert_eq!(
            fma(0.1, 0.2, -0.020_000_000_000_000_004),
            -1.665_334_536_937_734_8e-18
        );
        let e = f64::EPSILON;
        assert_eq!(fma(1.0 + e, 1.0 - e, -1.0), -(e * e));
        // Results in the subnormal range round once.
        assert_eq!(fma(f64::from_bits(1), 0.5, 0.0), 0.0);
        let t = powi(2.0, -600);
        assert_eq!(fma(-t, t, f64::from_bits(1)), f64::from_bits(1));
        assert!(fma(1e308, 10.0, 1.0).is_infinite());
    }

    /// xorshift64* for the randomized fma checks.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
        }
        /// A random double with an exponent in `[lo, hi]` and a random sign.
        fn mag(&mut self, lo: i32, hi: i32) -> f64 {
            let e = lo + (self.next() % (hi - lo + 1) as u64) as i32;
            let m = self.next() & ((1u64 << 52) - 1);
            asd((self.next() & (1u64 << 63)) | (((e + 1023) as u64) << 52) | m)
        }
    }

    /// Specials and boundary values for the fma checks.
    const FMA_EDGES: [f64; 18] = [
        0.0,
        -0.0,
        1.0,
        -1.0,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NAN,
        f64::MAX,
        -f64::MAX,
        f64::MIN_POSITIVE,
        -f64::MIN_POSITIVE,
        f64::from_bits(1),
        f64::from_bits(0x8000_0000_0000_0001),
        f64::from_bits(0x000f_ffff_ffff_ffff),
        f64::EPSILON,
        1.0 + f64::EPSILON,
        1.0 - f64::EPSILON / 2.0,
        3.0,
    ];

    /// `n` fma operand triples: random bit patterns, every magnitude, near
    /// cancellation, sums that land on or next to a rounding midpoint (the
    /// double-rounding traps), power-of-two gaps, the subnormal range and
    /// overflow, plus every combination of [`FMA_EDGES`].
    fn fma_cases(seed: u64, n: u64, mut f: impl FnMut(f64, f64, f64)) {
        for &a in &FMA_EDGES {
            for &b in &FMA_EDGES {
                for &c in &FMA_EDGES {
                    f(a, b, c);
                }
            }
        }
        let mut r = Rng(seed | 1);
        for i in 0..n {
            let (a, b, c) = match i % 10 {
                0 => (asd(r.next()), asd(r.next()), asd(r.next())),
                1 => (r.mag(-60, 60), r.mag(-60, 60), r.mag(-130, 130)),
                2 => {
                    // Near-total cancellation.
                    let (a, b) = (r.mag(-40, 40), r.mag(-40, 40));
                    let k = asd(0x3ff0_0000_0000_0000 + (r.next() & 0xff));
                    (a, b, -(a * b) * k)
                }
                3 | 4 => {
                    // a·b ≈ ±half an ulp of c (or a quarter, below a power
                    // of two): RN(a·b) is often exactly that, and only the
                    // product's tail decides the rounding.
                    let c = if i % 20 == 3 {
                        asd(r.next() & 0xfff0_0000_0000_0000 | 0x3ff0_0000_0000_0000)
                    } else {
                        r.mag(-20, 20)
                    };
                    let u = asd(asu(c).wrapping_add(1) & 0x7fff_ffff_ffff_ffff)
                        - asd(asu(c) & 0x7fff_ffff_ffff_ffff);
                    let h = u * [0.5, -0.5, 0.25, -0.25, 1.5][(r.next() % 5) as usize];
                    let b = r.mag(-30, 30);
                    let a = h / b;
                    (a, b, c)
                }
                5 => {
                    // a·b + c within a few ulps of a midpoint of the
                    // product's own grid.
                    let (a, b) = (r.mag(-30, 30), r.mag(-30, 30));
                    let p = a * b;
                    let u = asd(asu(p).wrapping_add(1)) - p;
                    let c = u * (((r.next() % 64) as f64) - 32.0) * 0.5;
                    (a, b, c)
                }
                6 => (r.mag(-1074, -900), r.mag(-200, 200), r.mag(-1074, -1000)),
                7 => {
                    // Products down where their tail is subnormal, with a
                    // tiny or a cancelling addend.
                    let (a, b) = (r.mag(-600, -400), r.mag(-600, -400));
                    let k = asd(0x3ff0_0000_0000_0000 + (r.next() & 0xff));
                    (
                        a,
                        b,
                        if i % 20 == 7 {
                            r.mag(-1074, -1022)
                        } else {
                            -(a * b) * k
                        },
                    )
                }
                8 => (r.mag(500, 1023), r.mag(-10, 520), r.mag(990, 1023)),
                _ => (r.mag(-520, 520), r.mag(-520, 520), r.mag(-1074, 1023)),
            };
            f(a, b, c);
        }
    }

    fn same_bits(x: f64, y: f64) -> bool {
        x.to_bits() == y.to_bits() || (x.is_nan() && y.is_nan())
    }

    /// Check the software fmas against `reference` on `n` cases: the exact
    /// [`fma_fast`] and [`fma_lazy_soft`] everywhere, and the shortcut
    /// helpers ([`fma_cancel_soft`], [`prod_err_soft`]) where their
    /// preconditions hold.
    fn check_soft_fmas(seed: u64, n: u64, reference: impl Fn(f64, f64, f64) -> f64) {
        fma_cases(seed, n, |a, b, c| {
            let want = reference(a, b, c);
            for (name, got) in [
                ("fast", fma_fast(a, b, c)),
                ("lazy", fma_lazy_soft(a, b, c)),
            ] {
                assert!(
                    same_bits(got, want),
                    "fma_{name}({a:e}, {b:e}, {c:e}) = {got:e}, want {want:e}"
                );
            }
            let p = a * b;
            let in_range = |x: f64| x == 0.0 || (abs(x) > 1e-250 && abs(x) < 1e250);
            if in_range(a) && in_range(b) && in_range(p) && p != 0.0 {
                let e = prod_err_soft(a, b, p);
                assert!(same_bits(e, reference(a, b, -p)), "prod_err({a:e}, {b:e})");
                // fma_cancel's precondition: RN(a·b) and -c within 2x.
                let c2 = -p * (1.0 + (asu(c) % 1024) as f64 / 1100.0);
                let want = reference(a, b, c2);
                assert!(
                    same_bits(fma_cancel_soft(a, b, c2), want),
                    "cancel({a:e}, {b:e}, {c2:e})"
                );
            }
        });
    }

    /// The software fmas round as the platform's does.
    #[cfg(feature = "std")]
    #[test]
    fn soft_fmas_match_mul_add() {
        check_soft_fmas(0x2545_f491_4f6c_dd1d, 2_000_000, f64::mul_add);
    }

    /// The fast fmas agree with the exact integer one (also runs `no_std`).
    #[test]
    fn soft_fmas_match_integer_fma() {
        check_soft_fmas(0x9e37_79b9_7f4a_7c15, 300_000, fma_soft);
    }

    /// The integer fma rounds as the platform's does.
    #[cfg(feature = "std")]
    #[test]
    fn fma_soft_matches_mul_add() {
        fma_cases(0x1234_5678_9abc_def1, 300_000, |a, b, c| {
            let (soft, hard) = (fma_soft(a, b, c), a.mul_add(b, c));
            assert!(
                same_bits(soft, hard),
                "fma({a:e}, {b:e}, {c:e}): {soft:e} vs {hard:e}"
            );
        });
    }

    /// The long run: `cargo test --release --lib -- --ignored soft_fmas`.
    #[cfg(feature = "std")]
    #[test]
    #[ignore]
    fn soft_fmas_match_mul_add_long() {
        for seed in 1..=100u64 {
            check_soft_fmas(
                seed.wrapping_mul(0x9e37_79b9_7f4a_7c15),
                5_000_000,
                f64::mul_add,
            );
        }
    }

    /// Arguments where glibc's sin, cos, tan and atan are not correctly
    /// rounded (the correctly rounded result is the other neighbour), with
    /// glibc 2.43's bits.
    #[test]
    fn trig_matches_glibc_off_by_an_ulp() {
        type Case = (fn(f64) -> f64, u64, u64);
        let f: [Case; 8] = [
            (sin, 0xbfd3_3b3c_adc1_fad0, 0xbfd2_f17b_052b_0494),
            (sin, 0x3fbd_39ca_b7c4_94c0, 0x3fbd_298c_ed26_87f0),
            (cos, 0x4002_0738_8e75_a1fa, 0xbfe4_3070_9e29_6dda),
            (cos, 0xbff3_7f8d_4d7d_ff39, 0x3fd6_1333_d42c_fd46),
            (tan, 0xbff8_2b71_1012_cbc0, 0xc030_9807_5082_7811),
            (tan, 0xbfd7_285d_ffaf_8b70, 0xbfd8_3967_5cb0_5458),
            (atan, 0x3fb8_6ad5_aec1_78c0, 0x3fb8_57fb_6ac6_491f),
            (atan, 0xbfc2_631d_d8ed_d720, 0xbfc2_4322_5560_aa1f),
        ];
        for (i, (g, x, want)) in f.iter().enumerate() {
            assert_eq!(g(f64::from_bits(*x)).to_bits(), *want, "case {i}");
        }
    }

    #[test]
    fn trunc_keeps_sign_of_zero() {
        assert!(trunc(-0.5).is_sign_negative() && trunc(-0.5) == 0.0);
        assert!(floor(-0.0).is_sign_negative());
        assert!(ceil(-0.5).is_sign_negative());
        assert_eq!(floor(-0.5), -1.0);
        assert_eq!(ceil(0.5), 1.0);
    }
}
