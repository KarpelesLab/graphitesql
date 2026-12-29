//! The bodies (`xSFunc`) of the common built-in scalar functions, run on the
//! `OP_Function` argument registers directly — as func.c's read their
//! `sqlite3_value*` arguments (`sqlite3_value_text`, `sqlite3_value_int64`,
//! …) and set their result with `sqlite3_result_*` — without building
//! [`Value`](crate::value::Value)s.
//!
//! [`NATIVE`] maps each [`Fid`] to its body, if it has one here. A body
//! returns `false`, having set no result, for an argument it leaves to the
//! general path (`op_function`, `crate::func::call_scalar_fid`): an error
//! to raise (`abs(-9223372036854775808)`), a result past
//! `SQLITE_LIMIT_LENGTH`, or a case not covered here. Every body is only
//! called in a UTF-8 database, for an ordinary built-in, with a result
//! register that is not one of the arguments.
//!
//! Reading an argument converts its register as SQLite's accessors do:
//! `sqlite3_value_text` of a number keeps the number's text beside it in
//! the register (`MEM_Str`, `sqlite3VdbeMemStringify`) and expands a
//! zero-blob, `sqlite3_value_numeric_type` of a text gives the register
//! its numeric affinity (`applyNumericAffinity`), and
//! `sqlite3_value_int64` / `sqlite3_value_double` change nothing.

use super::exec::VdbeEnv;
use super::mem::{
    MEM_BLOB, MEM_INT, MEM_INTREAL, MEM_NULL, MEM_REAL, MEM_STR, MEM_TERM, MEM_ZERO, Mem,
};
use crate::func::Fid;
use crate::func::ops as eval;
use crate::util::float;
use alloc::vec::Vec;

/// The body of a built-in on its argument registers and result register,
/// with the connection and a scratch buffer kept between calls (see the
/// module documentation): `false` to leave the call to the general path,
/// with nothing set.
pub(crate) type NativeFn = fn(&mut [Mem], &mut Mem, &VdbeEnv<'_>, &mut Vec<u8>) -> bool;

/// The [`NativeFn`] of each [`Fid`] (indexed by `fid as usize`).
pub(crate) static NATIVE: [Option<NativeFn>; Fid::COUNT] = {
    let mut t: [Option<NativeFn>; Fid::COUNT] = [None; Fid::COUNT];
    let mut i = 0;
    while i < Fid::COUNT {
        t[i] = native_of(Fid::ALL[i]);
        i += 1;
    }
    t
};

/// The [`NativeFn`] of `fid`.
#[inline(always)]
pub(crate) fn native(fid: Fid) -> Option<NativeFn> {
    NATIVE.get(fid as usize).copied().flatten()
}

const fn native_of(fid: Fid) -> Option<NativeFn> {
    Some(match fid {
        Fid::length => length,
        Fid::octet_length => octet_length,
        Fid::like => like,
        Fid::glob => glob,
        Fid::abs => abs,
        Fid::sign => sign,
        Fid::r#typeof => type_of,
        Fid::unicode => unicode,
        Fid::instr => instr,
        Fid::upper => upper,
        Fid::lower => lower,
        Fid::quote => quote,
        Fid::trim => trim,
        Fid::ltrim => ltrim,
        Fid::rtrim => rtrim,
        Fid::substr | Fid::substring => substr,
        Fid::round => round,
        Fid::min => min,
        Fid::max => max,
        Fid::nullif => nullif,
        Fid::hex => hex,
        Fid::random => random,
        Fid::ceil | Fid::ceiling => ceil,
        Fid::floor => floor,
        Fid::trunc => trunc,
        Fid::sqrt => sqrt,
        Fid::exp => exp,
        Fid::sin => sin,
        Fid::cos => cos,
        Fid::tan => tan,
        Fid::asin => asin,
        Fid::acos => acos,
        Fid::atan => atan,
        Fid::sinh => sinh,
        Fid::cosh => cosh,
        Fid::tanh => tanh,
        Fid::asinh => asinh,
        Fid::acosh => acosh,
        Fid::atanh => atanh,
        Fid::degrees => degrees,
        Fid::radians => radians,
        Fid::ln => ln,
        Fid::log10 => log10,
        Fid::log2 => log2,
        Fid::log => log,
        Fid::pow | Fid::power => pow,
        Fid::r#mod => fmod,
        Fid::atan2 => atan2,
        Fid::pi => pi,
        Fid::char => char,
        Fid::unhex => unhex,
        Fid::concat => concat,
        Fid::concat_ws => concat_ws,
        Fid::replace => replace,
        Fid::printf | Fid::format => printf,
        Fid::json_object => json_object,
        Fid::json_array => json_array,
        Fid::jsonb_object => jsonb_object,
        Fid::jsonb_array => jsonb_array,
        _ => return None,
    })
}

// ---------------------------------------------------------------------
// The argument accessors (vdbeapi.c) and result setters.

/// The numeric flags of a register.
const MEM_NUMERIC: u16 = MEM_INT | MEM_INTREAL | MEM_REAL;

/// `SQLITE_LIMIT_LENGTH` (its default, `SQLITE_MAX_LENGTH`).
const MAX_LENGTH: usize = 1_000_000_000;

/// `sqlite3_value_type` results.
const SQLITE_INTEGER: i32 = 1;
const SQLITE_FLOAT: i32 = 2;
const SQLITE_TEXT: i32 = 3;
const SQLITE_BLOB: i32 = 4;
const SQLITE_NULL: i32 = 5;

/// `sqlite3_value_text(m)` (UTF-8), keeping the conversion in the
/// register, then `sqlite3_value_bytes(m)` worth of bytes: `false` for
/// NULL. A number's text is kept beside it (`MEM_Str`); a zero-blob is
/// expanded. The bytes are then `m.z`.
#[inline]
fn to_text(m: &mut Mem) -> bool {
    let f = m.flags;
    if f & (MEM_STR | MEM_BLOB) != 0 && f & MEM_NULL == 0 {
        if f & MEM_ZERO != 0 {
            m.expand_blob();
        }
        true
    } else if f & MEM_NUMERIC != 0 && f & MEM_NULL == 0 {
        m.stringify(false);
        true
    } else {
        false
    }
}

/// [`to_text`], then the bytes: `None` for NULL.
#[inline]
fn value_text(m: &mut Mem) -> Option<&[u8]> {
    if to_text(m) { Some(&m.z) } else { None }
}

/// `sqlite3_value_numeric_type(m)`: a text gets the register its numeric
/// affinity first (`applyNumericAffinity(pMem, 0)`).
#[inline]
fn numeric_type(m: &mut Mem) -> i32 {
    let t = m.value_type();
    if t == SQLITE_TEXT {
        text_affinity(m);
        m.value_type()
    } else {
        t
    }
}

/// [`numeric_type`]'s conversion of a text, out of the bodies' way.
#[cold]
#[inline(never)]
fn text_affinity(m: &mut Mem) {
    m.apply_numeric_affinity(false);
}

/// `sqlite3_value_double(m)` (`sqlite3VdbeRealValue`), with the reading
/// of a text or blob out of line.
#[inline(always)]
fn real_of(m: &Mem) -> f64 {
    if m.flags & MEM_REAL != 0 {
        m.r
    } else if m.flags & (MEM_INT | MEM_INTREAL) != 0 {
        m.i as f64
    } else {
        real_slow(m)
    }
}

/// [`real_of`] of a register that is not a number.
#[cold]
#[inline(never)]
fn real_slow(m: &Mem) -> f64 {
    m.real_value()
}

/// `sqlite3_value_int64(m)` (`sqlite3VdbeIntValue`), with the reading of
/// anything but an integer out of line.
#[inline(always)]
fn int_of(m: &Mem) -> i64 {
    if m.flags & (MEM_INT | MEM_INTREAL) != 0 {
        m.i
    } else {
        int_slow(m)
    }
}

/// The double of a register that is a number (`sqlite3_value_type`
/// SQLITE_INTEGER or SQLITE_FLOAT): `None` for anything else, which a body
/// leaves to its out-of-line half (so that its common case makes no
/// calls).
#[inline(always)]
fn number(m: &Mem) -> Option<f64> {
    if m.flags & MEM_NULL == 0 && m.flags & MEM_NUMERIC != 0 {
        Some(real_of(m))
    } else {
        None
    }
}

/// [`int_of`] of a register that is not an integer.
#[cold]
#[inline(never)]
fn int_slow(m: &Mem) -> i64 {
    m.int_value()
}

/// Whether register `m` is NULL (`sqlite3_value_type` SQLITE_NULL).
#[inline(always)]
fn is_null(m: &Mem) -> bool {
    m.flags & (MEM_NULL | MEM_STR | MEM_BLOB | MEM_NUMERIC) == 0 || m.flags & MEM_NULL != 0
}

/// Whether register `m` is a text value and nothing else (no NULL, number
/// or blob flag).
#[inline(always)]
fn is_text(m: &Mem) -> bool {
    m.flags & MEM_STR != 0 && m.flags & (MEM_NULL | MEM_NUMERIC | MEM_BLOB) == 0
}

/// `sqlite3_result_text` of the bytes `fill` writes (into the register's
/// own buffer).
#[inline]
fn set_text_with(out: &mut Mem, fill: impl FnOnce(&mut Vec<u8>)) {
    out.z.clear();
    fill(&mut out.z);
    out.flags = MEM_STR | MEM_TERM;
}

// ---------------------------------------------------------------------
// func.c

/// lengthFunc.
fn length(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [x] = args else { return false };
    let f = x.flags;
    if is_null(x) {
        out.set_null();
    } else if f & MEM_NUMERIC != 0 {
        // The text of a number is ASCII.
        to_text(x);
        out.set_int(x.z.len() as i64);
    } else if f & MEM_STR != 0 {
        out.set_int(super::exec_func::utf8_char_count(&x.z) as i64);
    } else {
        // A blob: sqlite3_value_bytes, a zero tail included.
        let n = x.z.len() as i64 + if f & MEM_ZERO != 0 { x.i.max(0) } else { 0 };
        out.set_int(n);
    }
    true
}

/// bytelengthFunc (octet_length).
fn octet_length(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [x] = args else { return false };
    let f = x.flags;
    if is_null(x) {
        out.set_null();
    } else if f & (MEM_STR | MEM_BLOB) == 0 {
        to_text(x);
        out.set_int(x.z.len() as i64);
    } else {
        let n = x.z.len() as i64 + if f & MEM_ZERO != 0 { x.i.max(0) } else { 0 };
        out.set_int(n);
    }
    true
}

/// likeFunc of two strings.
fn like(args: &mut [Mem], out: &mut Mem, env: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [pat, txt] = args else { return false };
    if !is_text(pat) || !is_text(txt) {
        return false;
    }
    let m = eval::like_match_escape_bytes(
        &pat.z,
        &txt.z,
        None,
        env.func_host.is_some_and(|s| s.case_sensitive_like()),
    );
    out.set_int(m as i64);
    true
}

/// globFunc (likeFunc) of two strings.
fn glob(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [pat, txt] = args else { return false };
    if !is_text(pat) || !is_text(txt) {
        return false;
    }
    out.set_int(eval::glob_match_bytes(&pat.z, &txt.z) as i64);
    true
}

/// absFunc.
fn abs(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [x] = args else { return false };
    if x.flags & (MEM_INT | MEM_NULL) == MEM_INT {
        // abs(-9223372036854775808): the general path's error.
        let Some(a) = x.i.checked_abs() else {
            return false;
        };
        out.set_int(a);
        return true;
    }
    if x.flags & (MEM_INT | MEM_NULL | MEM_REAL) == MEM_REAL {
        // (`abs` of -0.0 is 0.0.)
        out.set_real(x.r.abs());
        return true;
    }
    abs_other(x, out)
}

/// absFunc of a register that is neither an integer nor a real.
#[cold]
#[inline(never)]
fn abs_other(x: &mut Mem, out: &mut Mem) -> bool {
    match x.value_type() {
        SQLITE_INTEGER => {
            // abs(-9223372036854775808): the general path's error.
            let Some(a) = x.i.checked_abs() else {
                return false;
            };
            out.set_int(a);
        }
        SQLITE_NULL => out.set_null(),
        // `+ 0.0`: abs(-0.0) is 0.0.
        _ => out.set_real(float::abs(real_of(x)) + 0.0),
    }
    true
}

/// signFunc.
fn sign(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    if let [x] = args
        && let Some(r) = number(x)
    {
        out.set_int(sign_of(r));
        return true;
    }
    sign_other(args, out)
}

/// signFunc's result for `r`.
#[inline(always)]
fn sign_of(r: f64) -> i64 {
    if r < 0.0 {
        -1
    } else if r > 0.0 {
        1
    } else {
        0
    }
}

/// signFunc of anything but a number.
#[cold]
#[inline(never)]
fn sign_other(args: &mut [Mem], out: &mut Mem) -> bool {
    let [x] = args else { return false };
    let t = numeric_type(x);
    if t != SQLITE_INTEGER && t != SQLITE_FLOAT {
        out.set_null();
        return true;
    }
    out.set_int(sign_of(real_of(x)));
    true
}

/// typeofFunc.
fn type_of(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [x] = args else { return false };
    let t: &[u8] = match x.value_type() {
        SQLITE_INTEGER => b"integer",
        SQLITE_FLOAT => b"real",
        SQLITE_TEXT => b"text",
        SQLITE_BLOB => b"blob",
        _ => b"null",
    };
    out.set_str(t);
    true
}

/// unicodeFunc.
fn unicode(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [x] = args else { return false };
    match value_text(x) {
        Some(z) if z.first().is_some_and(|&c| c != 0) => {
            let mut i = 0;
            out.set_int(i64::from(eval::utf8_read(z, &mut i)));
        }
        _ => out.set_null(),
    }
    true
}

/// instrFunc.
fn instr(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [h, n] = args else { return false };
    let (th, tn) = (h.value_type(), n.value_type());
    if th == SQLITE_NULL || tn == SQLITE_NULL {
        out.set_null();
        return true;
    }
    if (h.flags | n.flags) & MEM_ZERO != 0 {
        return false;
    }
    // sqlite3_value_bytes of each (a number's text kept in its register);
    // a blob and a text are both read as text (from copies).
    if th != SQLITE_BLOB {
        to_text(h);
    }
    if tn != SQLITE_BLOB {
        to_text(n);
    }
    let both_blob = th == SQLITE_BLOB && tn == SQLITE_BLOB;
    out.set_int(crate::func::instr_bytes(&h.z, &n.z, both_blob));
    true
}

/// upperFunc / lowerFunc: `sqlite3Toupper` / `sqlite3Tolower` of every
/// byte (with the `unicode` feature, the Unicode case mapping of a
/// non-ASCII UTF-8 text).
#[inline(always)]
fn case_fold(args: &mut [Mem], out: &mut Mem, upper: bool) -> bool {
    let [x] = args else { return false };
    let Some(z) = value_text(x) else {
        out.set_null();
        return true;
    };
    #[cfg(feature = "unicode")]
    if !z.is_ascii()
        && let Ok(t) = core::str::from_utf8(z)
    {
        // (`str`'s mappings, final sigma included.)
        out.z = if upper {
            t.to_uppercase()
        } else {
            t.to_lowercase()
        }
        .into_bytes();
        out.flags = MEM_STR | MEM_TERM;
        return true;
    }
    set_text_with(out, |o| {
        if upper {
            o.extend(z.iter().map(u8::to_ascii_uppercase));
        } else {
            o.extend(z.iter().map(u8::to_ascii_lowercase));
        }
    });
    true
}

/// upperFunc.
fn upper(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    case_fold(args, out, true)
}

/// lowerFunc.
fn lower(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    case_fold(args, out, false)
}

/// quoteFunc.
fn quote(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [x] = args else { return false };
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    match x.value_type() {
        SQLITE_NULL => out.set_str(b"NULL"),
        SQLITE_INTEGER => {
            let mut buf = [0u8; 20];
            out.set_str(super::mem::i64_to_text(x.i, &mut buf));
        }
        SQLITE_FLOAT => {
            let r = real_of(x);
            if r.is_finite() {
                set_text_with(out, |o| crate::util::fpdecode::real_to_text_into(r, o));
            } else {
                out.set_str(if r < 0.0 { b"-9.0e+999" } else { b"9.0e+999" });
            }
        }
        SQLITE_TEXT => {
            // The text as a C string (to its first NUL), quotes doubled.
            let z = &x.z;
            let end = z.iter().position(|&b| b == 0).unwrap_or(z.len());
            set_text_with(out, |o| {
                o.reserve(end + 2);
                o.push(b'\'');
                for &b in &z[..end] {
                    if b == b'\'' {
                        o.push(b'\'');
                    }
                    o.push(b);
                }
                o.push(b'\'');
            });
        }
        _ => {
            if x.flags & MEM_ZERO != 0 {
                return false;
            }
            let z = &x.z;
            set_text_with(out, |o| {
                o.reserve(z.len() * 2 + 3);
                o.extend_from_slice(b"X'");
                for &b in z {
                    o.push(HEX[(b >> 4) as usize]);
                    o.push(HEX[(b & 15) as usize]);
                }
                o.push(b'\'');
            });
        }
    }
    true
}

/// trimFunc (`left` / `right`: which ends are trimmed).
#[inline(always)]
fn trim_ends(args: &mut [Mem], out: &mut Mem, left: bool, right: bool) -> bool {
    let (x, set) = match args {
        [x] => (x, None),
        [x, s] => (x, Some(s)),
        _ => return false,
    };
    if !to_text(x) {
        out.set_null();
        return true;
    }
    let set: &[u8] = match set {
        None => b" ",
        Some(s) => match value_text(s) {
            Some(z) => z,
            None => {
                out.set_null();
                return true;
            }
        },
    };
    let z = &x.z[..];
    let (lo, hi) = if set == b" " {
        // The default set: spaces.
        let mut lo = 0;
        let mut hi = z.len();
        if left {
            while lo < hi && z[lo] == b' ' {
                lo += 1;
            }
        }
        if right {
            while hi > lo && z[hi - 1] == b' ' {
                hi -= 1;
            }
        }
        (lo, hi)
    } else {
        crate::func::trim_bytes_range(z, set, left, right)
    };
    out.set_str(&z[lo..hi]);
    true
}

/// trimFunc of both ends.
fn trim(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    trim_ends(args, out, true, true)
}

/// trimFunc of the start (ltrim).
fn ltrim(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    trim_ends(args, out, true, false)
}

/// trimFunc of the end (rtrim).
fn rtrim(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    trim_ends(args, out, false, true)
}

/// substrFunc.
fn substr(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let (x, p1, p2) = match args {
        [x, p1] => (x, p1, None),
        [x, p1, p2] => (x, p1, Some(p2)),
        _ => return false,
    };
    let blob = x.value_type() == SQLITE_BLOB;
    // The bounds are sqlite3_value_int64 of any type; a NULL one gives
    // NULL.
    if !to_text(x) || is_null(p1) || p2.as_ref().is_some_and(|m| is_null(m)) {
        out.set_null();
        return true;
    }
    let (p1, p2) = (int_of(p1), p2.map(|m| int_of(m)));
    let z = &x.z[..];
    let (blob, lo, hi) = crate::func::substr_bytes_range(z, blob, p1, p2);
    if blob {
        out.set_blob(&z[lo..hi]);
    } else {
        out.set_str(&z[lo..hi]);
    }
    true
}

/// roundFunc.
fn round(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let (x, n) = match args {
        [x] => (x, 0),
        [x, n] => {
            if is_null(n) {
                out.set_null();
                return true;
            }
            (x, int_of(n).clamp(0, 30) as u32)
        }
        _ => return false,
    };
    if is_null(x) {
        out.set_null();
        return true;
    }
    let r = crate::func::round_half_away(real_of(x), n);
    // A negative zero result is zero.
    out.set_real(if r == 0.0 { 0.0 } else { r });
    true
}

/// minmaxFunc, of a BINARY collation (see [`func_call`]
/// (super::exec_func::func_call)): NULL if an argument is, else a copy of
/// the register of the least (greatest) argument (`sqlite3_result_value`:
/// `MEM_IntReal` and subtype included), the last (first) of equal ones.
#[inline(always)]
fn min_max(args: &mut [Mem], out: &mut Mem, is_min: bool) -> bool {
    if args.len() < 2 {
        return false;
    }
    if args
        .iter()
        .all(|m| m.flags & (MEM_INT | MEM_NULL) == MEM_INT)
    {
        // Integers (the common case).
        let mut best = 0;
        for i in 1..args.len() {
            let (b, x) = (args[best].i, args[i].i);
            if if is_min { b >= x } else { b < x } {
                best = i;
            }
        }
        out.set_int(args[best].i);
        if args[best].flags & super::mem::MEM_SUBTYPE != 0 {
            out.copy_from(&args[best]);
        }
        return true;
    }
    min_max_other(args, out, is_min)
}

/// [`min_max`] of anything but integers.
#[cold]
#[inline(never)]
fn min_max_other(args: &mut [Mem], out: &mut Mem, is_min: bool) -> bool {
    if args.iter().any(is_null) {
        out.set_null();
        return true;
    }
    let mask = if is_min { 0 } else { -1 };
    let mut best = 0;
    for i in 1..args.len() {
        if (super::mem::sqlite3_mem_compare(&args[best], &args[i], None) ^ mask) >= 0 {
            best = i;
        }
    }
    out.copy_from(&args[best]);
    true
}

/// minmaxFunc (min).
fn min(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    min_max(args, out, true)
}

/// minmaxFunc (max).
fn max(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    min_max(args, out, false)
}

/// nullifFunc, of a BINARY collation: NULL if the arguments compare
/// equal, else a copy of the first one's register (`sqlite3_result_value`).
fn nullif(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [a, b] = args else { return false };
    if a.flags & b.flags & MEM_INT != 0 && (a.flags | b.flags) & MEM_NULL == 0 {
        // Two integers (the common case).
        if a.i == b.i {
            out.set_null();
        } else {
            out.set_int(a.i);
            if a.flags & super::mem::MEM_SUBTYPE != 0 {
                out.copy_from(a);
            }
        }
        return true;
    }
    nullif_other(a, b, out)
}

/// [`nullif`] of anything but two integers.
#[cold]
#[inline(never)]
fn nullif_other(a: &Mem, b: &Mem, out: &mut Mem) -> bool {
    if super::mem::sqlite3_mem_compare(a, b, None) == 0 {
        out.set_null();
    } else {
        out.copy_from(a);
    }
    true
}

/// hexFunc: the hex of `sqlite3_value_blob` (a number's text; nothing for
/// NULL).
fn hex(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [x] = args else { return false };
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let z: &[u8] = value_text(x).unwrap_or_default();
    set_text_with(out, |o| {
        o.reserve(z.len() * 2);
        for &b in z {
            o.push(HEX[(b >> 4) as usize]);
            o.push(HEX[(b & 15) as usize]);
        }
    });
    true
}

/// randomFunc.
fn random(args: &mut [Mem], out: &mut Mem, env: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [] = args else { return false };
    out.set_int(env.func_host.map_or(0, |s| s.next_random()));
    true
}

/// ceilingFunc (ceil, ceiling, floor, trunc): an integer is itself, a real
/// rounded by `f`, anything else NULL.
#[inline(always)]
fn ceiling(args: &mut [Mem], out: &mut Mem, f: fn(f64) -> f64) -> bool {
    if let [x] = args {
        let fl = x.flags;
        if fl & (MEM_NULL | MEM_INT) == MEM_INT {
            out.set_int(x.i);
            return true;
        }
        if fl & MEM_NULL == 0 && fl & (MEM_REAL | MEM_INTREAL) != 0 {
            out.set_real(f(real_of(x)));
            return true;
        }
    }
    ceiling_other(args, out, f)
}

/// [`ceiling`] of anything but a number.
#[cold]
#[inline(never)]
fn ceiling_other(args: &mut [Mem], out: &mut Mem, f: fn(f64) -> f64) -> bool {
    let [x] = args else { return false };
    match numeric_type(x) {
        SQLITE_INTEGER => out.set_int(int_of(x)),
        SQLITE_FLOAT => out.set_real(f(real_of(x))),
        _ => out.set_null(),
    }
    true
}

/// ceilingFunc (ceil / ceiling).
fn ceil(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    ceiling(args, out, float::ceil)
}

/// ceilingFunc (floor).
fn floor(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    ceiling(args, out, float::floor)
}

/// ceilingFunc (trunc).
fn trunc(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    ceiling(args, out, float::trunc)
}

/// math1Func: `f` of a number (a NaN result is NULL), NULL otherwise.
#[inline(always)]
fn math1(args: &mut [Mem], out: &mut Mem, f: fn(f64) -> f64) -> bool {
    if let [x] = args
        && let Some(r) = number(x)
    {
        out.set_real(f(r));
        return true;
    }
    math1_other(args, out, f)
}

/// [`math1`] of anything but a number.
#[cold]
#[inline(never)]
fn math1_other(args: &mut [Mem], out: &mut Mem, f: fn(f64) -> f64) -> bool {
    let [x] = args else { return false };
    let t = numeric_type(x);
    if t != SQLITE_INTEGER && t != SQLITE_FLOAT {
        out.set_null();
    } else {
        out.set_real(f(real_of(x)));
    }
    true
}

/// Defines math1Func bodies.
macro_rules! math1_fns {
    ($($name:ident,)*) => {$(
        #[doc = concat!("math1Func (", stringify!($name), ").")]
        fn $name(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
            math1(args, out, float::$name)
        }
    )*};
}

math1_fns! {
    sqrt, exp, sin, cos, tan, asin, acos, atan, sinh, cosh, tanh, asinh, acosh, atanh, degrees,
    radians,
}

/// The double of a numeric argument of logFunc (`None`: not a number).
#[inline(always)]
fn log_arg(m: &mut Mem) -> Option<f64> {
    let t = numeric_type(m);
    (t == SQLITE_INTEGER || t == SQLITE_FLOAT).then(|| real_of(m))
}

/// logFunc of one argument, of base `f`.
#[inline(always)]
fn log1(args: &mut [Mem], out: &mut Mem, f: fn(f64) -> f64) -> bool {
    if let [x] = args
        && let Some(r) = number(x)
    {
        if r > 0.0 {
            out.set_real(f(r));
        } else {
            out.set_null();
        }
        return true;
    }
    log1_other(args, out, f)
}

/// [`log1`] of anything but a number.
#[cold]
#[inline(never)]
fn log1_other(args: &mut [Mem], out: &mut Mem, f: fn(f64) -> f64) -> bool {
    let [x] = args else { return false };
    match log_arg(x) {
        Some(x) if x > 0.0 => out.set_real(f(x)),
        _ => out.set_null(),
    }
    true
}

/// logFunc (ln).
fn ln(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    log1(args, out, float::ln)
}

/// logFunc (log10, and log of one argument).
fn log10(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    log1(args, out, float::log10)
}

/// logFunc (log2).
fn log2(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    log1(args, out, float::log2)
}

/// logFunc (log(X) and log(B, X)).
fn log(args: &mut [Mem], out: &mut Mem, env: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [b, x] = args else {
        return log10(args, out, env, &mut Vec::new());
    };
    let r = (|| {
        let b = log_arg(b).filter(|&b| b > 0.0)?;
        let b = float::ln(b);
        if b == 0.0 {
            return None;
        }
        let x = log_arg(x).filter(|&x| x > 0.0)?;
        Some(float::ln(x) / b)
    })();
    match r {
        Some(r) => out.set_real(r),
        None => out.set_null(),
    }
    true
}

/// math2Func: `f` of two numbers, NULL unless both are.
#[inline(always)]
fn math2(args: &mut [Mem], out: &mut Mem, f: fn(f64, f64) -> f64) -> bool {
    if let [a, b] = args
        && let (Some(a), Some(b)) = (number(a), number(b))
    {
        out.set_real(f(a, b));
        return true;
    }
    math2_other(args, out, f)
}

/// [`math2`] of anything but two numbers.
#[cold]
#[inline(never)]
fn math2_other(args: &mut [Mem], out: &mut Mem, f: fn(f64, f64) -> f64) -> bool {
    let [a, b] = args else { return false };
    let t = numeric_type(a);
    if t != SQLITE_INTEGER && t != SQLITE_FLOAT {
        out.set_null();
        return true;
    }
    let t = numeric_type(b);
    if t != SQLITE_INTEGER && t != SQLITE_FLOAT {
        out.set_null();
        return true;
    }
    out.set_real(f(real_of(a), real_of(b)));
    true
}

/// math2Func (pow / power).
fn pow(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    math2(args, out, float::pow)
}

/// math2Func (mod).
fn fmod(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    math2(args, out, float::fmod)
}

/// math2Func (atan2).
fn atan2(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    math2(args, out, float::atan2)
}

/// piFunc.
fn pi(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [] = args else { return false };
    out.set_real(float::PI);
    true
}

/// charFunc: the UTF-8 of each argument's `sqlite3_value_int64` (U+FFFD
/// for one out of range), with no surrogate check.
fn char(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    set_text_with(out, |o| {
        o.reserve(args.len() * 4);
        for m in args.iter() {
            let x = int_of(m);
            let x = if (0..=0x10_ffff).contains(&x) {
                x
            } else {
                0xfffd
            };
            let c = (x as u32) & 0x1f_ffff;
            if c < 0x80 {
                o.push(c as u8);
            } else if c < 0x800 {
                o.extend_from_slice(&[0xc0 + ((c >> 6) & 0x1f) as u8, 0x80 + (c & 0x3f) as u8]);
            } else if c < 0x1_0000 {
                o.extend_from_slice(&[
                    0xe0 + ((c >> 12) & 0x0f) as u8,
                    0x80 + ((c >> 6) & 0x3f) as u8,
                    0x80 + (c & 0x3f) as u8,
                ]);
            } else {
                o.extend_from_slice(&[
                    0xf0 + ((c >> 18) & 0x07) as u8,
                    0x80 + ((c >> 12) & 0x3f) as u8,
                    0x80 + ((c >> 6) & 0x3f) as u8,
                    0x80 + (c & 0x3f) as u8,
                ]);
            }
        }
    });
    true
}

/// The value of a hex digit (`sqlite3HexToInt`), `None` for another byte
/// (`sqlite3Isxdigit`).
#[inline(always)]
fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        b'A'..=b'F' => Some(c - b'A' + 10),
        _ => None,
    }
}

/// unhexFunc: the bytes of the hex digit pairs of the first argument (a C
/// string), which may be separated by characters of the second; NULL for
/// any other character or an odd digit.
fn unhex(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let (x, mut pass) = match args {
        [x] => (x, None),
        [x, p] => (x, Some(p)),
        _ => return false,
    };
    let has_hex = to_text(x);
    let has_pass = match pass.as_mut() {
        None => true,
        Some(p) => to_text(p),
    };
    if !has_hex || !has_pass {
        out.set_null();
        return true;
    }
    let pass: &[u8] = pass.map_or(&[][..], |p| &p.z[..]);
    let z = &x.z[..];
    // `strContainsChar`: whether the characters of `pass` include `ch`.
    let contains = |ch: u32| {
        let mut i = 0;
        while i < pass.len() {
            let start = i;
            // Utf8Read, which reads a NUL like any other byte here.
            let t = if pass[i] == 0 {
                i += 1;
                0
            } else {
                eval::utf8_read(pass, &mut i)
            };
            if i == start {
                i += 1;
            }
            if t == ch {
                return true;
            }
        }
        false
    };
    let at = |i: usize| z.get(i).copied().unwrap_or(0);
    let mut buf = core::mem::take(&mut out.z);
    buf.clear();
    let mut i = 0;
    let ok = 'scan: loop {
        let mut c = at(i);
        if c == 0 {
            break true;
        }
        while hex_digit(c).is_none() {
            let ch = eval::utf8_read(z, &mut i);
            if !contains(ch) {
                break 'scan false;
            }
            c = at(i);
            if c == 0 {
                break 'scan true;
            }
        }
        i += 1;
        let Some(d) = hex_digit(at(i)) else {
            break false;
        };
        i += 1;
        buf.push((hex_digit(c).unwrap_or(0) << 4) | d);
    };
    out.z = buf;
    if ok {
        out.flags = MEM_BLOB;
    } else {
        out.set_null();
    }
    true
}

/// concatFuncCore: the text of the non-NULL arguments, `sep` between them.
#[inline(always)]
fn concat_core(args: &mut [Mem], out: &mut Mem, sep: &[u8]) -> bool {
    let mut n = 0usize;
    let mut count = 0usize;
    for m in args.iter_mut() {
        if to_text(m) {
            n += m.z.len();
            count += 1;
        }
    }
    if count > 1 {
        n += (count - 1) * sep.len();
    }
    if n > MAX_LENGTH {
        return false;
    }
    set_text_with(out, |o| {
        o.reserve(n);
        let mut first = true;
        for m in args.iter() {
            if is_null(m) {
                continue;
            }
            if !first {
                o.extend_from_slice(sep);
            }
            o.extend_from_slice(&m.z);
            first = false;
        }
    });
    true
}

/// concatFunc.
fn concat(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    if args.is_empty() {
        return false;
    }
    concat_core(args, out, b"")
}

/// concatwsFunc.
fn concat_ws(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [sep, rest @ ..] = args else { return false };
    if rest.is_empty() {
        return false;
    }
    if !to_text(sep) {
        out.set_null();
        return true;
    }
    concat_core(rest, out, &sep.z)
}

/// replaceFunc: every occurrence of the pattern in the subject (left to
/// right, not overlapping) replaced; an empty pattern (as a C string)
/// leaves the subject as it is.
fn replace(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let [s, p, r] = args else { return false };
    if !to_text(s) || !to_text(p) {
        out.set_null();
        return true;
    }
    let (subject, pattern) = (&s.z[..], &p.z[..]);
    let Some(&first) = pattern.first().filter(|&&c| c != 0) else {
        out.set_str(subject);
        return true;
    };
    if !to_text(r) {
        out.set_null();
        return true;
    }
    let rep = &r.z[..];
    let mut buf = core::mem::take(&mut out.z);
    buf.clear();
    buf.reserve(subject.len());
    let mut i = 0;
    let mut too_big = false;
    while i + pattern.len() <= subject.len() {
        // The next byte that may start the pattern.
        let Some(k) = subject[i..=subject.len() - pattern.len()]
            .iter()
            .position(|&c| c == first)
        else {
            break;
        };
        let at = i + k;
        if subject[at..at + pattern.len()] == *pattern {
            buf.extend_from_slice(&subject[i..at]);
            buf.extend_from_slice(rep);
            i = at + pattern.len();
            if buf.len() + (subject.len() - i) > MAX_LENGTH {
                too_big = true;
                break;
            }
        } else {
            buf.extend_from_slice(&subject[i..=at]);
            i = at + 1;
        }
    }
    if too_big {
        out.z = buf;
        return false;
    }
    buf.extend_from_slice(&subject[i..]);
    out.z = buf;
    out.flags = MEM_STR | MEM_TERM;
    true
}

/// The arguments of [`printf`] (`PrintfArguments`): each register is read
/// once, in order (`getIntArg` / `getDoubleArg` / `getTextArg`).
struct MemArgs<'a>(&'a mut [Mem]);

impl MemArgs<'_> {
    /// The next argument register.
    #[inline]
    fn next(&mut self) -> Option<&mut Mem> {
        let (m, rest) = core::mem::take(&mut self.0).split_first_mut()?;
        self.0 = rest;
        Some(m)
    }
}

impl<'a> crate::func::datetime::PrintfArgSource<'a> for MemArgs<'a> {
    fn int(&mut self) -> i64 {
        self.next().map_or(0, |m| int_of(m))
    }

    fn double(&mut self) -> f64 {
        self.next().map_or(0.0, |m| real_of(m))
    }

    fn text(&mut self) -> Option<alloc::borrow::Cow<'a, [u8]>> {
        let (m, rest) = core::mem::take(&mut self.0).split_first_mut()?;
        self.0 = rest;
        if !to_text(m) {
            return None;
        }
        let z: &'a [u8] = &m.z;
        Some(alloc::borrow::Cow::Borrowed(c_str(z)))
    }
}

/// `z` as a C string: up to its first NUL.
#[inline]
fn c_str(z: &[u8]) -> &[u8] {
    match z.iter().position(|&c| c == 0) {
        Some(n) => &z[..n],
        None => z,
    }
}

/// printfFunc (printf / format): `sqlite3_str_appendf` of the format (a C
/// string) with the other arguments, in SQL-function mode.
fn printf(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, scratch: &mut Vec<u8>) -> bool {
    let [fmt, rest @ ..] = args else {
        out.set_null();
        return true;
    };
    if !to_text(fmt) {
        out.set_null();
        return true;
    }
    let f = c_str(&fmt.z);
    let mut buf = core::mem::take(&mut out.z);
    buf.clear();
    let r = crate::func::datetime::printf_into(f, &mut MemArgs(rest), &mut buf, scratch);
    out.z = buf;
    if r.is_err() {
        // "string or blob too big", from the general path.
        return false;
    }
    out.flags = MEM_STR | MEM_TERM;
    true
}

// ---------------------------------------------------------------------
// json.c

/// jsonAppendSqlValue of register `v` to the JSON text `buf`: `false` for
/// a blob (JSONB, or the error "JSON cannot hold BLOB values"), which the
/// general path appends.
#[inline]
fn json_append_value(buf: &mut Vec<u8>, v: &mut Mem) -> bool {
    match v.value_type() {
        SQLITE_NULL => buf.extend_from_slice(b"null"),
        SQLITE_FLOAT => {
            // `%!0.17g`.
            let r = real_of(v);
            if r.is_infinite() {
                buf.extend_from_slice(if r < 0.0 { b"-9.0e+999" } else { b"9.0e+999" });
            } else {
                crate::util::fpdecode::real_to_text_into(r, buf);
            }
        }
        SQLITE_INTEGER => {
            to_text(v);
            buf.extend_from_slice(&v.z);
        }
        SQLITE_TEXT => {
            to_text(v);
            if v.flags & super::mem::MEM_SUBTYPE != 0 && v.e_subtype == crate::func::JSON_SUBTYPE {
                buf.extend_from_slice(&v.z);
            } else {
                crate::func::json_blob::append_string(buf, &v.z);
            }
        }
        _ => return false,
    }
    true
}

/// jsonAppendSeparator.
#[inline(always)]
fn json_separator(buf: &mut Vec<u8>) {
    if let Some(&c) = buf.last()
        && c != b'['
        && c != b'{'
    {
        buf.push(b',');
    }
}

/// The JSON text `buf` as the result (`jsonReturnString`, with the JSON
/// subtype), or `false` (`buf` given back to `out`) past
/// `SQLITE_LIMIT_LENGTH`.
#[inline]
fn json_result(out: &mut Mem, buf: Vec<u8>) -> bool {
    let ok = buf.len() <= MAX_LENGTH;
    out.z = buf;
    if ok {
        out.flags = MEM_STR | MEM_TERM | super::mem::MEM_SUBTYPE;
        out.e_subtype = crate::func::JSON_SUBTYPE;
    }
    ok
}

/// The JSON text of jsonObjectFunc's arguments in `buf` (cleared first):
/// `false` for an argument the general path takes (a label that is not
/// TEXT: its error; a blob).
#[inline]
fn json_object_text(args: &mut [Mem], buf: &mut Vec<u8>) -> bool {
    if !args.len().is_multiple_of(2) {
        return false;
    }
    buf.clear();
    buf.push(b'{');
    for [k, v] in args.as_chunks_mut::<2>().0 {
        // A label must be TEXT: the general path's error.
        if k.value_type() != SQLITE_TEXT {
            return false;
        }
        to_text(k);
        json_separator(buf);
        crate::func::json_blob::append_string(buf, &k.z);
        buf.push(b':');
        if !json_append_value(buf, v) {
            return false;
        }
    }
    buf.push(b'}');
    true
}

/// The JSON text of jsonArrayFunc's arguments in `buf` (cleared first):
/// `false` for a blob argument, which the general path appends.
#[inline]
fn json_array_text(args: &mut [Mem], buf: &mut Vec<u8>) -> bool {
    buf.clear();
    buf.push(b'[');
    for v in args.iter_mut() {
        json_separator(buf);
        if !json_append_value(buf, v) {
            return false;
        }
    }
    buf.push(b']');
    true
}

/// jsonObjectFunc (json_object).
fn json_object(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let mut buf = core::mem::take(&mut out.z);
    if !json_object_text(args, &mut buf) {
        out.z = buf;
        return false;
    }
    json_result(out, buf)
}

/// jsonArrayFunc (json_array).
fn json_array(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, _: &mut Vec<u8>) -> bool {
    let mut buf = core::mem::take(&mut out.z);
    if !json_array_text(args, &mut buf) {
        out.z = buf;
        return false;
    }
    json_result(out, buf)
}

/// The JSON text `text` as a JSONB result (`jsonReturnStringAsBlob`, with
/// the JSON subtype, as jsonArrayFunc / jsonObjectFunc set it), or `false`
/// (nothing set) past `SQLITE_LIMIT_LENGTH`.
#[inline]
fn jsonb_result(out: &mut Mem, text: &[u8]) -> bool {
    if text.len() > MAX_LENGTH {
        return false;
    }
    let blob = crate::func::json_blob::text_to_blob_into(text, core::mem::take(&mut out.z));
    let ok = blob.len() <= MAX_LENGTH;
    out.z = blob;
    if ok {
        out.flags = MEM_BLOB | super::mem::MEM_SUBTYPE;
        out.e_subtype = crate::func::JSON_SUBTYPE;
    }
    ok
}

/// jsonObjectFunc (jsonb_object).
fn jsonb_object(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, scratch: &mut Vec<u8>) -> bool {
    json_object_text(args, scratch) && jsonb_result(out, scratch)
}

/// jsonArrayFunc (jsonb_array).
fn jsonb_array(args: &mut [Mem], out: &mut Mem, _: &VdbeEnv<'_>, scratch: &mut Vec<u8>) -> bool {
    json_array_text(args, scratch) && jsonb_result(out, scratch)
}
