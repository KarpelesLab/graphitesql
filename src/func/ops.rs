//! SQLite value semantics shared by the built-in functions: type affinity,
//! numeric / text conversion (`sqlite3VdbeMemNumerify`, `sqlite3_value_text`),
//! the comparison order, truthiness, the rendering of REAL values, and the
//! `LIKE` / `GLOB` matcher (`patternCompare`).
//!
//! The rules mirror SQLite's documented behavior (`lang_expr.html`,
//! `datatype3.html`): `NULL` sorts first; values compare within the class
//! order NULL < numeric < text < blob; arithmetic coerces operands to
//! numbers.

use crate::value::Value;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
use core::cmp::Ordering;

/// A column's type affinity (SQLite, `datatype3.html` §3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Affinity {
    /// No conversion (BLOB / untyped).
    Blob,
    /// Prefer text.
    Text,
    /// Prefer a number, falling back to the original value.
    Numeric,
    /// Like Numeric, also turning integral reals into integers.
    Integer,
    /// Prefer a real.
    Real,
}

impl Affinity {
    /// Determine a column's affinity from its declared type name (the rules in
    /// `datatype3.html`: the first matching substring wins).
    pub fn from_type(type_name: Option<&str>) -> Affinity {
        let Some(t) = type_name else {
            return Affinity::Blob; // no datatype => BLOB (NONE) affinity
        };
        let t = t.to_ascii_uppercase();
        if t.contains("INT") {
            Affinity::Integer
        } else if t.contains("CHAR") || t.contains("CLOB") || t.contains("TEXT") {
            Affinity::Text
        } else if t.contains("BLOB") {
            Affinity::Blob
        } else if t.contains("REAL") || t.contains("FLOA") || t.contains("DOUB") {
            Affinity::Real
        } else {
            Affinity::Numeric
        }
    }

    /// Apply this affinity to a value for *storage* (SQLite coerces values to the
    /// column's affinity on insert/update).
    pub fn coerce(self, v: Value) -> Value {
        match self {
            Affinity::Blob => v,
            Affinity::Text => match v {
                Value::Integer(_) | Value::Real(_) => Value::Text(to_text(&v).into()),
                other => other,
            },
            Affinity::Real => match v {
                Value::Null | Value::Blob(_) => v,
                _ => match to_number_strict(&v) {
                    Some(n) => Value::Real(number_as_f64(&n)),
                    None => v,
                },
            },
            // INTEGER and NUMERIC affinity behave identically for storage: a
            // value (or fully-numeric text) is converted to INTEGER when it is an
            // integer that fits in i64, else REAL. So `'10.0'`, `'2e2'`, and the
            // real `10.0` all store as integers, while `10.5` and an out-of-range
            // integral real stay REAL — matching SQLite.
            Affinity::Integer | Affinity::Numeric => match v {
                Value::Null | Value::Blob(_) => v,
                Value::Real(r) => integral_real_to_int(r).unwrap_or(Value::Real(r)),
                Value::Integer(_) => v,
                Value::Text(_) => match to_number_strict(&v) {
                    Some(Value::Real(r)) => integral_real_to_int(r).unwrap_or(Value::Real(r)),
                    Some(n) => n,
                    None => v,
                },
            },
        }
    }
}

/// `Some(Integer)` when `r` is a finite integral real that fits exactly in an
/// `i64` (`[-2^63, 2^63)`), else `None`. This is the NUMERIC/INTEGER storage rule:
/// integral reals reduce to integers, but an out-of-range one stays REAL.
fn integral_real_to_int(r: f64) -> Option<Value> {
    if r.is_finite()
        && r == crate::util::float::trunc(r)
        && r >= i64::MIN as f64
        && r < 9_223_372_036_854_775_808.0
    {
        Some(Value::Integer(r as i64))
    } else {
        None
    }
}

/// Parse a value as a number only if it is *entirely* a valid numeric literal
/// (no trailing junk), else `None`. Used for affinity coercion, where SQLite
/// only converts text that fully looks like a number.
pub(crate) fn to_number_strict(v: &Value) -> Option<Value> {
    match v {
        Value::Integer(_) | Value::Real(_) => Some(v.clone()),
        Value::Text(s) => {
            // sqlite3AtoF reads a C string: an embedded NUL ends the text.
            let full = s.as_str();
            let t = full.find('\0').map_or(full, |i| &full[..i]).trim();
            if let Ok(i) = t.parse::<i64>() {
                Some(Value::Integer(i))
            } else {
                parse_decimal_f64(t).map(Value::Real)
            }
        }
        _ => None,
    }
}

/// Apply SQLite comparison affinity to a pair of operands before comparing.
/// Apply SQLite's pre-comparison affinity rules to a pair of operands, given each
/// operand's affinity (`None` = no affinity, e.g. a literal):
///
/// * if one side has numeric affinity and the other does not, NUMERIC affinity is
///   applied to the other (text/blob/no-affinity → number where possible);
/// * else if one side has TEXT affinity and the other has *no* affinity (a
///   literal), TEXT affinity is applied to that literal;
/// * otherwise the operands are compared as stored.
///
/// The second rule deliberately does **not** fire when the other side is a
/// typeless column (BLOB/NONE affinity): SQLite compares `none_col = text_col`
/// without coercion, so `1 = '1'` across such columns is false.
pub fn apply_comparison_affinity(
    l: Value,
    la: Option<Affinity>,
    r: Value,
    ra: Option<Affinity>,
) -> (Value, Value) {
    let numeric = |a: Option<Affinity>| {
        matches!(
            a,
            Some(Affinity::Integer | Affinity::Real | Affinity::Numeric)
        )
    };
    if numeric(la) && !numeric(ra) {
        (l, Affinity::Numeric.coerce(r))
    } else if numeric(ra) && !numeric(la) {
        (Affinity::Numeric.coerce(l), r)
    } else if la == Some(Affinity::Text) && ra.is_none() {
        (l, Affinity::Text.coerce(r))
    } else if ra == Some(Affinity::Text) && la.is_none() {
        (Affinity::Text.coerce(l), r)
    } else {
        (l, r)
    }
}

// ---- value semantics --------------------------------------------------------

/// SQLite's total comparison order across storage classes (see
/// [`crate::value::cmp_values`]).
pub fn compare(a: &Value, b: &Value) -> Ordering {
    crate::value::cmp_values(a, b)
}

/// Three-valued truthiness: `None` is SQL `NULL`.
pub fn truth(v: &Value) -> Option<bool> {
    match v {
        Value::Null => None,
        Value::Integer(i) => Some(*i != 0),
        Value::Real(r) => Some(*r != 0.0),
        Value::Text(_) | Value::Blob(_) => Some(number_as_f64(&to_number(v)) != 0.0),
    }
}

/// Coerce a value to a number (Integer or Real), or `Value::Null`.
pub fn to_number(v: &Value) -> Value {
    match v {
        Value::Integer(_) | Value::Real(_) => v.clone(),
        Value::Null => Value::Null,
        // A non-UTF-8 text keeps its numeric (ASCII) prefix, as for a blob.
        Value::Text(s) => match core::str::from_utf8(s.as_bytes()) {
            Ok(t) => parse_number(t),
            Err(_) => parse_number(&String::from_utf8_lossy(s.as_bytes())),
        },
        // SQLite reads a blob's bytes *as a text string* and applies the same
        // text→number rule (so `abs(x'3132')` is 12, not 0). The numeric prefix
        // is ASCII, so a lossy UTF-8 view preserves it; trailing invalid bytes
        // become non-digits that end the prefix just as they would in SQLite.
        Value::Blob(b) => parse_number(&String::from_utf8_lossy(b)),
    }
}

/// Parse `t` as an f64 the way SQLite's text→number conversion does: like
/// `f64::from_str` but rejecting the word forms (`inf`, `infinity`, `nan`) that
/// Rust accepts and SQLite does not. A numeric *overflow* such as `1e400` is
/// still a valid number and yields ±Inf.
pub(crate) fn parse_decimal_f64(t: &str) -> Option<f64> {
    let body = t.strip_prefix(['+', '-']).unwrap_or(t);
    match body.as_bytes().first() {
        // A SQLite numeric literal begins with a digit or a decimal point;
        // anything else ("inf", "nan", "0x…" — Rust rejects hex anyway) is not a
        // number to SQLite.
        Some(c) if c.is_ascii_digit() || *c == b'.' => crate::util::fpdecode::parse_f64(t),
        _ => None,
    }
}

/// `sqlite3AtoF`'s infinity word: optional leading whitespace, an optional
/// sign, then exactly `inf` (any case) ending the string.
fn parse_inf_word(s: &str) -> Option<f64> {
    let t = s.trim_start_matches([' ', '\t', '\n', '\x0b', '\x0c', '\r']);
    let (neg, body) = match t.as_bytes().first() {
        Some(b'-') => (true, &t[1..]),
        Some(b'+') => (false, &t[1..]),
        _ => (false, t),
    };
    if body.eq_ignore_ascii_case("inf") {
        Some(if neg {
            f64::NEG_INFINITY
        } else {
            f64::INFINITY
        })
    } else {
        None
    }
}

/// Parse the leading signed-integer prefix of `s` the way SQLite's
/// `sqlite3Atoi64` does for `CAST(text AS INTEGER)`: skip leading ASCII
/// whitespace, an optional sign, then decimal digits only — stopping at the
/// first non-digit (so `.`/`e`/letters end it). No digits yields 0; overflow
/// saturates to `i64::MIN`/`i64::MAX`.
fn parse_int_prefix(s: &str) -> i64 {
    let b = s.as_bytes();
    let mut i = 0;
    while i < b.len() && b[i].is_ascii_whitespace() {
        i += 1;
    }
    let neg = match b.get(i) {
        Some(b'-') => {
            i += 1;
            true
        }
        Some(b'+') => {
            i += 1;
            false
        }
        _ => false,
    };
    let start = i;
    // Accumulate as a negative magnitude so `i64::MIN` is representable exactly.
    let mut acc: i64 = 0;
    let mut overflow = false;
    while i < b.len() && b[i].is_ascii_digit() {
        let d = (b[i] - b'0') as i64;
        match acc.checked_mul(10).and_then(|x| x.checked_sub(d)) {
            Some(v) => acc = v,
            None => {
                overflow = true;
                break;
            }
        }
        i += 1;
    }
    if i == start {
        return 0;
    }
    if overflow {
        return if neg { i64::MIN } else { i64::MAX };
    }
    if neg {
        acc
    } else {
        acc.checked_neg().unwrap_or(i64::MAX)
    }
}

fn parse_number(s: &str) -> Value {
    // 3.55's `sqlite3AtoF` reads `[ws][+-]Inf` (case-insensitive, nothing after
    // it — not even whitespace) as an infinity.
    if let Some(r) = parse_inf_word(s) {
        return Value::Real(r);
    }
    let t = s.trim();
    if let Ok(i) = t.parse::<i64>() {
        return Value::Integer(i);
    }
    if let Some(f) = parse_decimal_f64(t) {
        return Value::Real(f);
    }
    // SQLite uses the longest valid numeric prefix; approximate that, including a
    // trailing exponent so `'3.5e2xyz'` reads `3.5e2` (350.0), not `3.5`.
    let mut end = 0;
    let bytes = t.as_bytes();
    let mut seen_dot = false;
    let mut seen_digit = false;
    while end < bytes.len() {
        let c = bytes[end];
        if c.is_ascii_digit() {
            seen_digit = true;
            end += 1;
        } else if c == b'.' && !seen_dot {
            seen_dot = true;
            end += 1;
        } else if (c == b'-' || c == b'+') && end == 0 {
            // leading sign ok
            end += 1;
        } else if (c == b'e' || c == b'E') && seen_digit {
            // An exponent `[eE][+-]?digit+` extends (and ends) the number. If no
            // digit follows, the `e` is trailing junk and the prefix stops here.
            let mut k = end + 1;
            if k < bytes.len() && (bytes[k] == b'+' || bytes[k] == b'-') {
                k += 1;
            }
            if k < bytes.len() && bytes[k].is_ascii_digit() {
                while k < bytes.len() && bytes[k].is_ascii_digit() {
                    k += 1;
                }
                end = k;
            }
            break;
        } else {
            break;
        }
    }
    if !seen_digit {
        return Value::Integer(0);
    }
    let prefix = &t[..end];
    if let Ok(i) = prefix.parse::<i64>() {
        Value::Integer(i)
    } else if let Some(f) = crate::util::fpdecode::parse_f64(prefix) {
        Value::Real(f)
    } else {
        Value::Integer(0)
    }
}

fn number_as_f64(v: &Value) -> f64 {
    match v {
        Value::Integer(i) => *i as f64,
        Value::Real(r) => *r,
        _ => 0.0,
    }
}

/// Coerce a value to i64.
pub fn to_i64(v: &Value) -> i64 {
    match to_number(v) {
        Value::Integer(i) => i,
        Value::Real(r) => r as i64,
        _ => 0,
    }
}

/// Coerce a value to f64.
pub fn to_f64(v: &Value) -> f64 {
    number_as_f64(&to_number(v))
}

/// Coerce a value to an i64 the way SQLite's `sqlite3_value_int64`
/// (`sqlite3VdbeIntValue`) does — the conversion used for a scalar function's
/// *integer* argument (`char()`, `substr()` offsets, `zeroblob()`, `printf`
/// `%d`, …). This differs from [`to_i64`] for text/blob operands: it takes the
/// leading **integer** prefix (`sqlite3Atoi64`, stopping at `.`/`e`/any
/// non-digit) rather than parsing a full floating-point literal. So `'1e3'`
/// yields `1` here but `1000` via [`to_i64`]'s numeric parse. INTEGER and REAL
/// values convert identically to [`to_i64`] (a real truncates toward zero).
pub fn to_int_value(v: &Value) -> i64 {
    match v {
        Value::Integer(i) => *i,
        Value::Real(r) => *r as i64,
        Value::Text(s) => match core::str::from_utf8(s.as_bytes()) {
            Ok(t) => parse_int_prefix(t),
            Err(_) => parse_int_prefix(&String::from_utf8_lossy(s.as_bytes())),
        },
        Value::Blob(b) => parse_int_prefix(&String::from_utf8_lossy(b)),
        Value::Null => 0,
    }
}

/// A value's bytes as an owned vector (see [`text_bytes_cow`] for the
/// borrowing form).
pub(crate) fn text_bytes(v: &Value) -> Vec<u8> {
    match v {
        Value::Blob(b) => b.clone(),
        // A text value contributes its raw bytes verbatim (which may be non-UTF-8).
        Value::Text(s) => s.as_bytes().to_vec(),
        other => to_text(other).into_bytes(),
    }
}

/// Render a value as text (for `||`, CAST to TEXT, etc.).
pub fn to_text(v: &Value) -> String {
    match v {
        Value::Null => String::new(),
        Value::Integer(i) => i.to_string(),
        Value::Real(r) => format_real(*r),
        Value::Text(s) => s.as_str().to_string(),
        Value::Blob(b) => String::from_utf8_lossy(b).into_owned(),
    }
}

/// Format a real the way SQLite renders doubles in text contexts:
/// `vdbeMemRenderNum`'s `%!.17g` (17 significant digits, shortened when a
/// shorter form round-trips; scientific notation when the decimal exponent is
/// `< -4` or `>= 17`; always with a decimal point and a two-digit signed
/// exponent, e.g. `1.0e+20`). An infinity renders as `Inf`/`-Inf`.
pub fn format_real(r: f64) -> String {
    if r.is_nan() {
        return String::new();
    }
    crate::util::fpdecode::real_to_text(r)
}

// ---- LIKE / GLOB ------------------------------------------------------------

/// `likeFunc` (func.c) over raw text bytes: `patternCompare` with the LIKE
/// wildcards. Both operands are read with SQLite's lenient `sqlite3Utf8Read`
/// and end at their first NUL byte (they are C strings in SQLite), so a
/// non-UTF-8 operand matches on the exact codepoints SQLite would see.
///
/// An escape character equal to `%` or `_` takes that wildcard's meaning
/// away (`backupInfo` in `likeFunc`). A trailing escape character (with
/// nothing left to escape) never matches, as in SQLite 3.55.
pub fn like_match_escape_bytes(
    pattern: &[u8],
    text: &[u8],
    escape: Option<char>,
    case_sensitive: bool,
) -> bool {
    let mut info = CompareInfo {
        match_all: u32::from(b'%'),
        match_one: u32::from(b'_'),
        match_set: 0,
        no_case: !case_sensitive,
    };
    let escape = match escape {
        Some(e) => {
            let e = e as u32;
            if e == info.match_all {
                info.match_all = 0;
            }
            if e == info.match_one {
                info.match_one = 0;
            }
            e
        }
        None => 0,
    };
    pattern_compare(pattern, text, &info, escape)
}

/// `struct compareInfo` (func.c): the wildcard characters of LIKE / GLOB.
struct CompareInfo {
    /// `matchAll`: `%` or `*` (0 = none).
    match_all: u32,
    /// `matchOne`: `_` or `?` (0 = none).
    match_one: u32,
    /// `matchSet`: `[` for GLOB, 0 for LIKE.
    match_set: u32,
    /// `noCase`: fold ASCII case.
    no_case: bool,
}

/// `sqlite3Utf8Trans1`: the low bits contributed by each lead byte 0xC0..=0xFF.
const UTF8_TRANS1: [u8; 64] = [
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
    0x10, 0x11, 0x12, 0x13, 0x14, 0x15, 0x16, 0x17, 0x18, 0x19, 0x1a, 0x1b, 0x1c, 0x1d, 0x1e, 0x1f,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0a, 0x0b, 0x0c, 0x0d, 0x0e, 0x0f,
    0x00, 0x01, 0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x00, 0x01, 0x02, 0x03, 0x00, 0x01, 0x00, 0x00,
];

/// `Utf8Read` / `sqlite3Utf8Read` (func.c, utf.c) over a C string held in a
/// slice: the character at `*i` (advancing past it), or 0 at the end of the
/// slice or at a NUL byte (the terminator; `*i` is then left alone).
#[inline(always)]
pub(crate) fn utf8_read(z: &[u8], i: &mut usize) -> u32 {
    let c = match z.get(*i) {
        Some(&b) => u32::from(b),
        None => return 0,
    };
    if c == 0 {
        return 0;
    }
    *i += 1;
    if c < 0xc0 {
        return c;
    }
    utf8_read_multi(z, i, c)
}

/// The multi-byte tail of [`utf8_read`].
#[inline(never)]
fn utf8_read_multi(z: &[u8], i: &mut usize, lead: u32) -> u32 {
    let mut c = u32::from(UTF8_TRANS1[(lead - 0xc0) as usize]);
    while let Some(&b) = z.get(*i) {
        if b & 0xc0 != 0x80 {
            break;
        }
        c = (c << 6) + u32::from(b & 0x3f);
        *i += 1;
    }
    if c < 0x80 || (c & 0xffff_f800) == 0xd800 || (c & 0xffff_fffe) == 0xfffe {
        c = 0xfffd;
    }
    c
}

/// `strcspn(z + from, {a, b})` stopping at the terminator too: the index of
/// the first byte at or after `from` that is `a` or `b`, or `None` if the
/// string ends (slice end or NUL byte) first. Scans sixteen bytes at a time.
#[inline]
fn find_either(z: &[u8], from: usize, a: u8, b: u8) -> Option<usize> {
    let mut i = from;
    // Sixteen bytes at a time, in a form the compiler turns into vector
    // compares and a byte mask (`strcspn` does the same in libc).
    while let Some(chunk) = z.get(i..i + 16) {
        let mut m = 0u32;
        for (k, &c) in chunk.iter().enumerate() {
            m |= u32::from((c == a) | (c == b) | (c == 0)) << k;
        }
        if m != 0 {
            let j = i + m.trailing_zeros() as usize;
            return if z[j] == 0 { None } else { Some(j) };
        }
        i += 16;
    }
    while let Some(&c) = z.get(i) {
        if c == a || c == b {
            return Some(i);
        }
        if c == 0 {
            return None;
        }
        i += 1;
    }
    None
}

/// The literal (or set) that follows a run of `%`/`*` in the pattern, from
/// which a failed match resumes with the next candidate text position.
struct StarPoint {
    /// Pattern index to resume at: just past the literal, or at the `[`.
    resume: usize,
    /// The literal character (`None`: a GLOB `[...]` set follows the star).
    lit: Option<u32>,
    /// Text index of the next candidate position.
    next: usize,
    /// An ASCII literal's two cases (`zStop`), and the two cases of the
    /// ordinary ASCII pattern character after it (`nx`/`ny`, 0 = none).
    stop: [u8; 4],
}

/// `patternCompare` (func.c): whether `s` matches the LIKE / GLOB pattern
/// `p`. `match_other` is the escape character (LIKE, 0 = none) or `[` (GLOB).
///
/// The C function recurses at each `%`/`*` and gives up on the whole match
/// (`SQLITE_NOWILDCARDMATCH`) when the text after a wildcard cannot match;
/// that is the same as resuming only from the most recent wildcard, which is
/// what this loop does (no recursion, so no stack growth for long patterns).
/// The fast paths are C's: after a wildcard, an ASCII literal is located in
/// the text with a `strcspn` over both of its cases, a non-ASCII one by
/// reading characters.
fn pattern_compare(p: &[u8], s: &[u8], info: &CompareInfo, match_other: u32) -> bool {
    let (match_all, match_one, no_case) = (info.match_all, info.match_one, info.no_case);
    let mut pi = 0usize;
    let mut si = 0usize;
    // `zEscaped`: one past the last escaped pattern character.
    let mut escaped = usize::MAX;
    let mut star: Option<StarPoint> = None;
    'resume: loop {
        // Match from (pi, si); a mismatch breaks out to the star resumption.
        'scan: loop {
            let mut c = utf8_read(p, &mut pi);
            if c == 0 {
                if s.get(si).copied().unwrap_or(0) == 0 {
                    return true;
                }
                break 'scan;
            }
            if c == match_all {
                // Skip further wildcards; each `_`/`?` consumes one character.
                loop {
                    c = utf8_read(p, &mut pi);
                    if c == match_all {
                        continue;
                    }
                    if c == match_one && match_one != 0 {
                        if utf8_read(s, &mut si) == 0 {
                            return false;
                        }
                        continue;
                    }
                    break;
                }
                if c == 0 {
                    return true;
                }
                let lit = if c == match_other {
                    if info.match_set == 0 {
                        c = utf8_read(p, &mut pi);
                        if c == 0 {
                            // A trailing escape (nothing to escape) never
                            // matches: SQLITE_NOWILDCARDMATCH.
                            return false;
                        }
                        Some(c)
                    } else {
                        // `[` is a single byte: resume at it.
                        pi -= 1;
                        None
                    }
                } else {
                    Some(c)
                };
                let mut stop = [0u8; 4];
                if let Some(c) = lit
                    && c < 0x80
                {
                    // `zStop`, and the inline check of the next character.
                    let mut nx = p.get(pi).copied().unwrap_or(0);
                    let n = u32::from(nx);
                    if nx >= 0x80 || n == match_all || n == match_one || n == match_other {
                        nx = 0;
                    }
                    let c = c as u8;
                    stop = if no_case {
                        [
                            c.to_ascii_uppercase(),
                            c.to_ascii_lowercase(),
                            nx.to_ascii_uppercase(),
                            nx.to_ascii_lowercase(),
                        ]
                    } else {
                        [c, c, nx, nx]
                    };
                }
                star = Some(StarPoint {
                    resume: pi,
                    lit,
                    next: si,
                    stop,
                });
                break 'scan;
            }
            if c == match_other {
                if info.match_set == 0 {
                    c = utf8_read(p, &mut pi);
                    if c == 0 {
                        // A trailing escape never matches: SQLITE_NOMATCH.
                        break 'scan;
                    }
                    escaped = pi;
                } else {
                    let mut prior_c = 0u32;
                    let mut seen = false;
                    let mut invert = false;
                    let c = utf8_read(s, &mut si);
                    if c == 0 {
                        break 'scan;
                    }
                    let mut c2 = utf8_read(p, &mut pi);
                    if c2 == u32::from(b'^') {
                        invert = true;
                        c2 = utf8_read(p, &mut pi);
                    }
                    if c2 == u32::from(b']') {
                        if c == u32::from(b']') {
                            seen = true;
                        }
                        c2 = utf8_read(p, &mut pi);
                    }
                    while c2 != 0 && c2 != u32::from(b']') {
                        let next = p.get(pi).copied().unwrap_or(0);
                        if c2 == u32::from(b'-') && next != b']' && next != 0 && prior_c > 0 {
                            c2 = utf8_read(p, &mut pi);
                            if c >= prior_c && c <= c2 {
                                seen = true;
                            }
                            prior_c = 0;
                        } else {
                            if c == c2 {
                                seen = true;
                            }
                            prior_c = c2;
                        }
                        c2 = utf8_read(p, &mut pi);
                    }
                    if c2 == 0 || seen == invert {
                        break 'scan;
                    }
                    continue 'scan;
                }
            }
            let c2 = utf8_read(s, &mut si);
            if c == c2 {
                continue;
            }
            if no_case && c < 0x80 && c2 < 0x80 && (c as u8).eq_ignore_ascii_case(&(c2 as u8)) {
                continue;
            }
            if c == match_one && pi != escaped && c2 != 0 {
                continue;
            }
            break 'scan;
        }
        // Mismatch: resume after the last wildcard at its next candidate.
        let Some(st) = star.as_mut() else {
            return false;
        };
        match st.lit {
            Some(c) if c < 0x80 => {
                let [a, b, nx, ny] = st.stop;
                loop {
                    let Some(j) = find_either(s, st.next, a, b) else {
                        return false;
                    };
                    st.next = j + 1;
                    if nx != 0 {
                        let n = s.get(j + 1).copied().unwrap_or(0);
                        if n != nx && n != ny {
                            continue;
                        }
                    }
                    break;
                }
            }
            Some(c) => loop {
                let c2 = utf8_read(s, &mut st.next);
                if c2 == 0 {
                    return false;
                }
                if c2 == c {
                    break;
                }
            },
            None => {
                si = st.next;
                if utf8_read(s, &mut st.next) == 0 {
                    return false;
                }
                pi = st.resume;
                escaped = usize::MAX;
                continue 'resume;
            }
        }
        si = st.next;
        pi = st.resume;
        escaped = usize::MAX;
    }
}

/// `GLOB` over raw text bytes (`patternCompare` with `globInfo`): both
/// operands are read with SQLite's lenient `sqlite3Utf8Read` and end at their
/// first NUL byte, as in SQLite.
pub fn glob_match_bytes(pattern: &[u8], text: &[u8]) -> bool {
    let info = CompareInfo {
        match_all: u32::from(b'*'),
        match_one: u32::from(b'?'),
        match_set: u32::from(b'['),
        no_case: false,
    };
    pattern_compare(pattern, text, &info, u32::from(b'['))
}

// Reference implementations (the former matchers), for the tests.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn comparison_class_order() {
        assert_eq!(compare(&Value::Null, &Value::Integer(0)), Ordering::Less);
        assert_eq!(
            compare(&Value::Integer(5), &Value::Text("a".into())),
            Ordering::Less
        );
        assert_eq!(
            compare(&Value::Integer(2), &Value::Real(2.0)),
            Ordering::Equal
        );
        assert_eq!(
            compare(&Value::Text("abc".into()), &Value::Text("abd".into())),
            Ordering::Less
        );
    }

    #[test]
    fn real_formatting() {
        assert_eq!(format_real(3.0), "3.0");
        assert_eq!(format_real(2.5), "2.5");
        // %!.17g compatibility with sqlite 3.55.
        assert_eq!(format_real(35.0 / 3.0), "11.666666666666666");
        assert_eq!(format_real(1.0 / 3.0), "0.33333333333333332");
        assert_eq!(format_real(0.1), "0.1");
        assert_eq!(format_real(0.1 + 0.2), "0.30000000000000004");
        assert_eq!(format_real(1e20), "1.0e+20");
        assert_eq!(format_real(1e-10), "1.0e-10");
        assert_eq!(format_real(1e17), "1.0e+17");
        assert_eq!(format_real(1e16), "10000000000000000.0");
        assert_eq!(format_real(0.0001), "0.0001");
        assert_eq!(format_real(0.00001), "1.0e-05");
        assert_eq!(format_real(-2.5), "-2.5");
        assert_eq!(format_real(0.0), "0.0");
    }
}
