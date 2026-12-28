//! A port of SQLite 3.55's Query Result Formatter (`ext/qrf/qrf.c`), the
//! subsystem the `sqlite3` CLI uses to render every query result since 3.54.
//!
//! The formatter takes a [`Spec`] (the C `sqlite3_qrf_spec`) plus a fully
//! materialized result (column names and rows of [`Value`]s) and produces the
//! exact bytes the C implementation would write. The port follows the C code
//! closely — including its NUL-terminated-string conventions, which are
//! modelled by reading past the end of a buffer as a `0` byte — so that column
//! widths, wrapping, alignment, quoting, and escaping match byte-for-byte.

use core::cell::Cell;
use graphitesql::Value;

/// `SQLITE_MAX_LENGTH`, the size limit of QRF's `sqlite3_str` output
/// (`mxAlloc`): a string reaching it fails with `SQLITE_TOOBIG`.
const STR_MAX: usize = 1_000_000_000;

// --- Style / encoding constants (identical values to qrf.h) -----------------

pub const STYLE_AUTO: u8 = 0;
pub const STYLE_BOX: u8 = 1;
pub const STYLE_COLUMN: u8 = 2;
pub const STYLE_COUNT: u8 = 3;
pub const STYLE_CSV: u8 = 4;
pub const STYLE_EQP: u8 = 5;
pub const STYLE_EXPLAIN: u8 = 6;
pub const STYLE_HTML: u8 = 7;
pub const STYLE_INSERT: u8 = 8;
pub const STYLE_JSON: u8 = 9;
pub const STYLE_JOBJECT: u8 = 10;
pub const STYLE_LINE: u8 = 11;
pub const STYLE_LIST: u8 = 12;
pub const STYLE_MARKDOWN: u8 = 13;
pub const STYLE_OFF: u8 = 14;
pub const STYLE_QUOTE: u8 = 15;
pub const STYLE_STATS: u8 = 16;
pub const STYLE_STATS_EST: u8 = 17;
pub const STYLE_STATS_VM: u8 = 18;
pub const STYLE_TABLE: u8 = 19;

pub const ESC_AUTO: u8 = 0;
pub const ESC_OFF: u8 = 1;
pub const ESC_ASCII: u8 = 2;
pub const ESC_SYMBOL: u8 = 3;

pub const TEXT_PLAIN: u8 = 1;
pub const TEXT_SQL: u8 = 2;
pub const TEXT_CSV: u8 = 3;
pub const TEXT_HTML: u8 = 4;
pub const TEXT_TCL: u8 = 5;
pub const TEXT_JSON: u8 = 6;
pub const TEXT_RELAXED: u8 = 7;

pub const BLOB_AUTO: u8 = 0;
pub const BLOB_TEXT: u8 = 1;
pub const BLOB_SQL: u8 = 2;
pub const BLOB_HEX: u8 = 3;
pub const BLOB_TCL: u8 = 4;
pub const BLOB_JSON: u8 = 5;
pub const BLOB_SIZE: u8 = 6;

/// `QRF_SW_Auto` / `QRF_Auto`.
pub const AUTO: u8 = 0;
/// `QRF_SW_Off` / `QRF_No`.
pub const NO: u8 = 1;
/// `QRF_SW_On` / `QRF_Yes`.
pub const YES: u8 = 2;
/// `QRF_Always`.
pub const ALWAYS: u8 = 3;

pub const ALIGN_LEFT: u8 = 1;
pub const ALIGN_CENTER: u8 = 2;
pub const ALIGN_RIGHT: u8 = 3;
pub const ALIGN_HMASK: u8 = 3;
pub const ALIGN_VMASK: u8 = 12;

pub const MAX_WIDTH: i64 = 10000;

/// The formatting specification (`sqlite3_qrf_spec`). `None` string fields are
/// the C NULL pointers.
#[derive(Clone, Default)]
pub struct Spec {
    pub style: u8,
    pub esc: u8,
    pub text: u8,
    pub title: u8,
    pub blob: u8,
    pub titles: u8,
    pub word_wrap: u8,
    pub text_jsonb: u8,
    pub dflt_align: u8,
    pub title_align: u8,
    pub split_column: u8,
    pub border: u8,
    pub wrap: i32,
    pub screen_width: i32,
    pub line_limit: i32,
    pub title_limit: i32,
    pub multi_insert: u32,
    pub char_limit: i32,
    pub widths: Vec<i16>,
    pub aligns: Vec<u8>,
    pub col_sep: Option<String>,
    pub row_sep: Option<String>,
    pub table_name: Option<String>,
    pub null: Option<String>,
    pub row_count: u8,
    pub ifmt: Option<String>,
    pub fpfmt: Option<String>,
}

/// `sqlite3_qrf_ckformat`: 0 = invalid, 1 = integer format, 2 = float format.
pub fn ckformat(z: &str) -> u8 {
    let z = z.as_bytes();
    let at = |i: usize| z.get(i).copied().unwrap_or(0);
    if at(0) != b'%' {
        return 0;
    }
    let mut i = 1;
    let mut n = 0;
    while b"+-,#0".contains(&at(i)) && at(i) != 0 {
        i += 1;
        n += 1;
    }
    if n > 5 {
        return 0;
    }
    if (b'1'..=b'9').contains(&at(i)) {
        let mut n = 0;
        while at(i).is_ascii_digit() {
            i += 1;
            n += 1;
        }
        if n > 3 {
            return 0;
        }
    }
    if at(i) == b'.' {
        i += 1;
        let mut n = 0;
        while at(i).is_ascii_digit() {
            i += 1;
            n += 1;
        }
        if n > 3 {
            return 0;
        }
    }
    if b"eEgGf".contains(&at(i)) && at(i) != 0 && at(i + 1) == 0 {
        return 2;
    }
    if b"dxXo".contains(&at(i)) && at(i) != 0 && at(i + 1) == 0 {
        return 1;
    }
    0
}

// --- Character classification ------------------------------------------------

fn is_space(c: u8) -> bool {
    matches!(c, b'\t' | b'\n' | 0x0b | 0x0c | b'\r' | b' ')
}
fn is_digit(c: u8) -> bool {
    c.is_ascii_digit()
}
fn is_alpha(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_'
}
fn is_alnum(c: u8) -> bool {
    is_alpha(c) || is_digit(c)
}

/// Read `z[i]`, or `0` past the end (the C NUL terminator).
#[inline]
fn at(z: &[u8], i: usize) -> u8 {
    z.get(i).copied().unwrap_or(0)
}

/// `(width, first code point)` spans; see `aQrfUWidth` in qrf.c.
const UWIDTH: &[(u8, u32)] = &[
    (0, 0x00300),
    (1, 0x00370),
    (0, 0x00483),
    (1, 0x00487),
    (0, 0x00488),
    (1, 0x0048a),
    (0, 0x00591),
    (1, 0x005be),
    (0, 0x005bf),
    (1, 0x005c0),
    (0, 0x005c1),
    (1, 0x005c3),
    (0, 0x005c4),
    (1, 0x005c6),
    (0, 0x005c7),
    (1, 0x005c8),
    (0, 0x00600),
    (1, 0x00604),
    (0, 0x00610),
    (1, 0x00616),
    (0, 0x0064b),
    (1, 0x0065f),
    (0, 0x00670),
    (1, 0x00671),
    (0, 0x006d6),
    (1, 0x006e5),
    (0, 0x006e7),
    (1, 0x006e9),
    (0, 0x006ea),
    (1, 0x006ee),
    (0, 0x0070f),
    (1, 0x00710),
    (0, 0x00711),
    (1, 0x00712),
    (0, 0x00730),
    (1, 0x0074b),
    (0, 0x007a6),
    (1, 0x007b1),
    (0, 0x007eb),
    (1, 0x007f4),
    (0, 0x00901),
    (1, 0x00903),
    (0, 0x0093c),
    (1, 0x0093d),
    (0, 0x00941),
    (1, 0x00949),
    (0, 0x0094d),
    (1, 0x0094e),
    (0, 0x00951),
    (1, 0x00955),
    (0, 0x00962),
    (1, 0x00964),
    (0, 0x00981),
    (1, 0x00982),
    (0, 0x009bc),
    (1, 0x009bd),
    (0, 0x009c1),
    (1, 0x009c5),
    (0, 0x009cd),
    (1, 0x009ce),
    (0, 0x009e2),
    (1, 0x009e4),
    (0, 0x00a01),
    (1, 0x00a03),
    (0, 0x00a3c),
    (1, 0x00a3d),
    (0, 0x00a41),
    (1, 0x00a43),
    (0, 0x00a47),
    (1, 0x00a49),
    (0, 0x00a4b),
    (1, 0x00a4e),
    (0, 0x00a70),
    (1, 0x00a72),
    (0, 0x00a81),
    (1, 0x00a83),
    (0, 0x00abc),
    (1, 0x00abd),
    (0, 0x00ac1),
    (1, 0x00ac6),
    (0, 0x00ac7),
    (1, 0x00ac9),
    (0, 0x00acd),
    (1, 0x00ace),
    (0, 0x00ae2),
    (1, 0x00ae4),
    (0, 0x00b01),
    (1, 0x00b02),
    (0, 0x00b3c),
    (1, 0x00b3d),
    (0, 0x00b3f),
    (1, 0x00b40),
    (0, 0x00b41),
    (1, 0x00b44),
    (0, 0x00b4d),
    (1, 0x00b4e),
    (0, 0x00b56),
    (1, 0x00b57),
    (0, 0x00b82),
    (1, 0x00b83),
    (0, 0x00bc0),
    (1, 0x00bc1),
    (0, 0x00bcd),
    (1, 0x00bce),
    (0, 0x00c3e),
    (1, 0x00c41),
    (0, 0x00c46),
    (1, 0x00c49),
    (0, 0x00c4a),
    (1, 0x00c4e),
    (0, 0x00c55),
    (1, 0x00c57),
    (0, 0x00cbc),
    (1, 0x00cbd),
    (0, 0x00cbf),
    (1, 0x00cc0),
    (0, 0x00cc6),
    (1, 0x00cc7),
    (0, 0x00ccc),
    (1, 0x00cce),
    (0, 0x00ce2),
    (1, 0x00ce4),
    (0, 0x00d41),
    (1, 0x00d44),
    (0, 0x00d4d),
    (1, 0x00d4e),
    (0, 0x00dca),
    (1, 0x00dcb),
    (0, 0x00dd2),
    (1, 0x00dd5),
    (0, 0x00dd6),
    (1, 0x00dd7),
    (0, 0x00e31),
    (1, 0x00e32),
    (0, 0x00e34),
    (1, 0x00e3b),
    (0, 0x00e47),
    (1, 0x00e4f),
    (0, 0x00eb1),
    (1, 0x00eb2),
    (0, 0x00eb4),
    (1, 0x00eba),
    (0, 0x00ebb),
    (1, 0x00ebd),
    (0, 0x00ec8),
    (1, 0x00ece),
    (0, 0x00f18),
    (1, 0x00f1a),
    (0, 0x00f35),
    (1, 0x00f36),
    (0, 0x00f37),
    (1, 0x00f38),
    (0, 0x00f39),
    (1, 0x00f3a),
    (0, 0x00f71),
    (1, 0x00f7f),
    (0, 0x00f80),
    (1, 0x00f85),
    (0, 0x00f86),
    (1, 0x00f88),
    (0, 0x00f90),
    (1, 0x00f98),
    (0, 0x00f99),
    (1, 0x00fbd),
    (0, 0x00fc6),
    (1, 0x00fc7),
    (0, 0x0102d),
    (1, 0x01031),
    (0, 0x01032),
    (1, 0x01033),
    (0, 0x01036),
    (1, 0x0103b),
    (0, 0x01058),
    (1, 0x0105a),
    (2, 0x01100),
    (0, 0x01160),
    (1, 0x01200),
    (0, 0x0135f),
    (1, 0x01360),
    (0, 0x01712),
    (1, 0x01715),
    (0, 0x01732),
    (1, 0x01735),
    (0, 0x01752),
    (1, 0x01754),
    (0, 0x01772),
    (1, 0x01774),
    (0, 0x017b4),
    (1, 0x017b6),
    (0, 0x017b7),
    (1, 0x017be),
    (0, 0x017c6),
    (1, 0x017c7),
    (0, 0x017c9),
    (1, 0x017d4),
    (0, 0x017dd),
    (1, 0x017de),
    (0, 0x0180b),
    (1, 0x0180e),
    (0, 0x018a9),
    (1, 0x018aa),
    (0, 0x01920),
    (1, 0x01923),
    (0, 0x01927),
    (1, 0x01929),
    (0, 0x01932),
    (1, 0x01933),
    (0, 0x01939),
    (1, 0x0193c),
    (0, 0x01a17),
    (1, 0x01a19),
    (0, 0x01b00),
    (1, 0x01b04),
    (0, 0x01b34),
    (1, 0x01b35),
    (0, 0x01b36),
    (1, 0x01b3b),
    (0, 0x01b3c),
    (1, 0x01b3d),
    (0, 0x01b42),
    (1, 0x01b43),
    (0, 0x01b6b),
    (1, 0x01b74),
    (0, 0x01dc0),
    (1, 0x01dcb),
    (0, 0x01dfe),
    (1, 0x01e00),
    (0, 0x0200b),
    (1, 0x02010),
    (0, 0x0202a),
    (1, 0x0202f),
    (0, 0x02060),
    (1, 0x02064),
    (0, 0x0206a),
    (1, 0x02070),
    (0, 0x020d0),
    (1, 0x020f0),
    (2, 0x02329),
    (1, 0x0232b),
    (2, 0x02e80),
    (0, 0x0302a),
    (2, 0x03030),
    (1, 0x0303f),
    (2, 0x03040),
    (0, 0x03099),
    (2, 0x0309b),
    (1, 0x0a4d0),
    (0, 0x0a806),
    (1, 0x0a807),
    (0, 0x0a80b),
    (1, 0x0a80c),
    (0, 0x0a825),
    (1, 0x0a827),
    (2, 0x0ac00),
    (1, 0x0d7a4),
    (2, 0x0f900),
    (1, 0x0fb00),
    (0, 0x0fb1e),
    (1, 0x0fb1f),
    (0, 0x0fe00),
    (2, 0x0fe10),
    (1, 0x0fe1a),
    (0, 0x0fe20),
    (1, 0x0fe24),
    (2, 0x0fe30),
    (1, 0x0fe70),
    (0, 0x0feff),
    (2, 0x0ff00),
    (1, 0x0ff61),
    (2, 0x0ffe0),
    (1, 0x0ffe7),
    (0, 0x0fff9),
    (1, 0x0fffc),
    (0, 0x10a01),
    (1, 0x10a04),
    (0, 0x10a05),
    (1, 0x10a07),
    (0, 0x10a0c),
    (1, 0x10a10),
    (0, 0x10a38),
    (1, 0x10a3b),
    (0, 0x10a3f),
    (1, 0x10a40),
    (0, 0x1d167),
    (1, 0x1d16a),
    (0, 0x1d173),
    (1, 0x1d183),
    (0, 0x1d185),
    (1, 0x1d18c),
    (0, 0x1d1aa),
    (1, 0x1d1ae),
    (0, 0x1d242),
    (1, 0x1d245),
    (2, 0x20000),
    (1, 0x2fffe),
    (2, 0x30000),
    (1, 0x3fffe),
    (0, 0xe0001),
    (1, 0xe0002),
    (0, 0xe0020),
    (1, 0xe0080),
    (0, 0xe0100),
    (1, 0xe01f0),
];

/// `sqlite3_qrf_wcwidth`: estimated display width (0, 1 or 2) of code point `c`.
pub fn wcwidth(c: u32) -> i32 {
    if c < 0x300 {
        return 1;
    }
    let mut first = 0usize;
    let mut last = UWIDTH.len() - 1;
    while first + 1 < last {
        let mid = (first + last) / 2;
        let c_mid = UWIDTH[mid].1;
        if c_mid < c {
            first = mid;
        } else if c_mid > c {
            last = mid - 1;
        } else {
            return UWIDTH[mid].0 as i32;
        }
    }
    if UWIDTH[last].1 > c {
        return UWIDTH[first].0 as i32;
    }
    UWIDTH[last].0 as i32
}

/// `sqlite3_qrf_decode_utf8`: decode the multi-byte character at `z[i..]`,
/// returning `(byte length, code point)` (`(1, 0)` if malformed).
pub fn decode_utf8(z: &[u8], i: usize) -> (usize, u32) {
    let c0 = at(z, i) as u32;
    let c1 = at(z, i + 1) as u32;
    let c2 = at(z, i + 2) as u32;
    let c3 = at(z, i + 3) as u32;
    if (c0 & 0xe0) == 0xc0 && (c1 & 0xc0) == 0x80 {
        return (2, ((c0 & 0x1f) << 6) | (c1 & 0x3f));
    }
    if (c0 & 0xf0) == 0xe0 && (c1 & 0xc0) == 0x80 && (c2 & 0xc0) == 0x80 {
        return (3, ((c0 & 0x0f) << 12) | ((c1 & 0x3f) << 6) | (c2 & 0x3f));
    }
    if (c0 & 0xf8) == 0xf0 && (c1 & 0xc0) == 0x80 && (c2 & 0xc0) == 0x80 && (c3 & 0xc0) == 0x80 {
        return (
            4,
            ((c0 & 0x0f) << 18) | ((c1 & 0x3f) << 12) | ((c2 & 0x3f) << 6) | (c3 & 0x3f),
        );
    }
    (1, 0)
}

/// `qrfIsVt100`: the length of a VT100 escape at `z[i..]` (which starts with
/// ESC), or 0 if it is not one.
fn is_vt100(z: &[u8], i: usize) -> usize {
    if at(z, i + 1) != b'[' {
        return 0;
    }
    let mut k = 2;
    while (0x30..=0x3f).contains(&at(z, i + k)) {
        k += 1;
    }
    while (0x20..=0x2f).contains(&at(z, i + k)) {
        k += 1;
    }
    let c = at(z, i + k);
    if !(0x40..=0x7e).contains(&c) {
        return 0;
    }
    k + 1
}

/// `sqlite3_qrf_wcswidth`: display width of a (NUL-terminated) string.
pub fn wcswidth(z: &[u8]) -> i32 {
    let mut n = 0;
    let mut i = 0;
    while at(z, i) != 0 {
        let c = z[i];
        if c < b' ' {
            let k = if c == 0x1b { is_vt100(z, i) } else { 0 };
            i += if k > 0 { k } else { 1 };
        } else if c & 0x80 == 0 {
            n += 1;
            i += 1;
        } else {
            let (len, u) = decode_utf8(z, i);
            i += len;
            n += wcwidth(u);
        }
    }
    n
}

/// `qrfDisplayWidth`: width of the longest line in `z`, and the newline count.
fn display_width(z: &[u8]) -> (i32, i32) {
    let mut mx = 0;
    let mut n = 0;
    let mut n_nl = 0;
    let mut i = 0;
    while i < z.len() {
        let c = z[i];
        if c < b' ' {
            let k = if c == 0x1b { is_vt100(z, i) } else { 0 };
            if k > 0 {
                i += k;
            } else {
                if c == b'\t' {
                    n = (n + 8) & !7;
                } else if c == b'\n' || c == b'\r' {
                    n_nl += 1;
                    if n > mx {
                        mx = n;
                    }
                    n = 0;
                } else {
                    n += 1;
                }
                i += 1;
            }
        } else if c & 0x80 == 0 {
            n += 1;
            i += 1;
        } else {
            let (len, u) = decode_utf8(z, i);
            i += len;
            n += wcwidth(u);
        }
    }
    if mx > n {
        n = mx;
    }
    (n, n_nl)
}

/// `qrfHasWideChar`.
fn has_wide_char(z: &[u8]) -> bool {
    let mut i = 0;
    while at(z, i) != 0 {
        if z[i] >= 0xc0 {
            let (len, u) = decode_utf8(z, i);
            i += len;
            if wcwidth(u) > 1 {
                return true;
            }
        } else {
            i += 1;
        }
    }
    false
}

/// `qrfEscape`: escape control characters in `out[start..]` (other than TAB,
/// LF, and the CR of a CR-LF) as `^X` (Ascii) or a Unicode Control Picture
/// (Symbol).
///
/// `base` is where the `sqlite3_str` holding `out` starts (its last
/// `qrfWrite`): returns `false`, leaving `out` as is, when the escapes
/// would take that string to `max` (`SQLITE_TOOBIG`).
fn escape(e_esc: u8, out: &mut Vec<u8>, start: usize, base: usize, max: usize) -> bool {
    let src = &out[start..];
    let needs = |i: usize, c: u8| {
        c <= 0x1f && c != b'\t' && c != b'\n' && (c != b'\r' || at(src, i + 1) != b'\n')
    };
    let n_ctrl = src
        .iter()
        .enumerate()
        .filter(|&(i, &c)| needs(i, c))
        .count();
    if n_ctrl == 0 {
        return true;
    }
    let grow = if e_esc == ESC_SYMBOL {
        2 * n_ctrl
    } else {
        n_ctrl
    };
    if out.len().saturating_sub(base) + grow >= max {
        return false;
    }
    let mut res = Vec::with_capacity(src.len() + 8);
    for (i, &c) in src.iter().enumerate() {
        if needs(i, c) {
            if e_esc == ESC_SYMBOL {
                res.extend_from_slice(&[0xe2, 0x90, 0x80 + c]);
            } else {
                res.push(b'^');
                res.push(0x40 + c);
            }
        } else {
            res.push(c);
        }
    }
    out.truncate(start);
    out.extend_from_slice(&res);
    true
}

/// CSV quoting table: a field containing any byte marked here is quoted.
fn csv_quote(c: u8) -> bool {
    c <= 0x20 || c == b'"' || c == b'\'' || c >= 0x7f
}

/// SQLite's `%Q` (and `%#Q` when `alt`): an SQL string literal, using the
/// `unistr('…')` form when `alt` and the text holds a control character.
pub fn sql_quote(z: &[u8], alt: bool, out: &mut Vec<u8>) {
    let n_ctrl = z.iter().filter(|&&c| c <= 0x1f).count();
    if alt && n_ctrl > 0 {
        out.extend_from_slice(b"unistr('");
        for &c in z {
            if c == b'\'' {
                out.extend_from_slice(b"''");
            } else if c == b'\\' {
                out.extend_from_slice(b"\\\\");
            } else if c <= 0x1f {
                out.extend_from_slice(b"\\u00");
                out.push(if c >= 0x10 { b'1' } else { b'0' });
                out.push(b"0123456789abcdef"[(c & 0xf) as usize]);
            } else {
                out.push(c);
            }
        }
        out.extend_from_slice(b"')");
    } else {
        out.push(b'\'');
        for &c in z {
            out.push(c);
            if c == b'\'' {
                out.push(b'\'');
            }
        }
        out.push(b'\'');
    }
}

/// SQLite's `%w`: double every `"`.
pub fn escape_w(z: &[u8], out: &mut Vec<u8>) {
    for &c in z {
        out.push(c);
        if c == b'"' {
            out.push(b'"');
        }
    }
}

/// Truncate a byte string at its first NUL (C-string semantics).
fn cstr(z: &[u8]) -> &[u8] {
    match z.iter().position(|&b| b == 0) {
        Some(p) => &z[..p],
        None => z,
    }
}

/// `sqlite3_column_text` of a value, or `None` for NULL.
pub fn value_text(v: &Value) -> Option<Vec<u8>> {
    match v {
        Value::Null => None,
        Value::Integer(i) => Some(i.to_string().into_bytes()),
        Value::Real(r) => Some(graphitesql::func::ops::format_real(*r).into_bytes()),
        Value::Text(t) => Some(t.as_bytes().to_vec()),
        Value::Blob(b) => Some(b.clone()),
    }
}

/// Run SQLite's `printf(fmt, v)` through the engine.
fn engine_printf(fmt: &str, v: Value) -> Vec<u8> {
    match graphitesql::func::datetime::printf(&[Value::Text(fmt.into()), v]) {
        Value::Text(t) => t.as_bytes().to_vec(),
        _ => Vec::new(),
    }
}

/// `qrfJsonbQuickCheck`.
fn jsonb_quick_check(a: &[u8]) -> bool {
    if a.is_empty() {
        return false;
    }
    let x = (a[0] >> 4) as usize;
    if x <= 11 {
        return a.len() == 1 + x;
    }
    let n = if x < 14 { x - 11 } else { 4 * (x - 13) };
    if a.len() < 1 + n {
        return false;
    }
    let mut sz: u64 = a[1] as u64;
    for i in 1..n {
        sz = (sz << 8) + a[i + 1] as u64;
    }
    sz + n as u64 + 1 == a.len() as u64
}

/// `qrfTitleLimit`: limit `z` to `n` display columns on one line (adding `...`
/// when truncated). Returns the resulting display width.
fn title_limit(z: &mut Vec<u8>, n_lim: i32) -> i32 {
    let mut i = 0usize;
    let mut n = 0i32;
    let mut ellipsis: Option<usize> = None;
    let mut n_ellipsis = 0;
    loop {
        let c = at(z, i);
        if c < b' ' {
            if c == 0 {
                ellipsis = None;
                break;
            }
            let k = if c == 0x1b { is_vt100(z, i) } else { 0 };
            if k > 0 {
                i += k;
            } else if c == b'\t' || c == b'\n' || c == b'\r' {
                z[i] = b' ';
            } else {
                i += 1;
            }
        } else if c & 0x80 == 0 {
            if n >= n_lim - 3 && ellipsis.is_none() {
                ellipsis = Some(i);
                n_ellipsis = n;
            }
            if n == n_lim {
                z.truncate(i);
                break;
            }
            n += 1;
            i += 1;
        } else {
            let (len, u) = decode_utf8(z, i);
            let w = wcwidth(u);
            if n + w > n_lim - 3 && ellipsis.is_none() {
                ellipsis = Some(i);
                n_ellipsis = n;
            }
            if n + w > n_lim {
                z.truncate(i);
                break;
            }
            i += len;
            n += w;
        }
    }
    if let Some(e) = ellipsis
        && n_lim >= 3
    {
        z.truncate(e);
        z.extend_from_slice(b"...");
        n = n_ellipsis + 3;
    }
    n
}

/// `qrfRelaxable`: true if text `z` can be shown unquoted in Relaxed mode.
fn relaxable(null: &[u8], z: &[u8]) -> bool {
    let z = cstr(z);
    if at(z, 0) == b'\'' || is_space(at(z, 0)) {
        return false;
    }
    if z.is_empty() {
        return !null.is_empty();
    }
    let n = z.len();
    if z[n - 1] == b'\'' || is_space(z[n - 1]) {
        return false;
    }
    if null == z {
        return false;
    }
    let mut i = (z[0] == b'-' || z[0] == b'+') as usize;
    if &z[i..] == b"Inf" {
        return false;
    }
    if at(z, i) == b'0' && (at(z, i + 1) == b'x' || at(z, i + 1) == b'X') {
        i += 2;
        let mut n = 0;
        while at(z, i + n).is_ascii_hexdigit() {
            n += 1;
        }
        return n == 0 || at(z, i + n) != 0;
    }
    if at(z, i) == b'.' && is_digit(at(z, i + 1)) {
        i += 1;
    } else if !is_digit(at(z, i)) {
        return true;
    } else {
        while is_digit(at(z, i)) {
            i += 1;
        }
        if at(z, i) == b'.' {
            i += 1;
        }
    }
    while is_digit(at(z, i)) {
        i += 1;
    }
    if at(z, i) == 0 {
        return false;
    }
    if at(z, i) == b'e' || at(z, i) == b'E' {
        i += 1;
        if at(z, i) == b'+' || at(z, i) == b'-' {
            i += 1;
        }
        if !is_digit(at(z, i)) {
            return true;
        }
        i += 1;
        while is_digit(at(z, i)) {
            i += 1;
        }
    }
    at(z, i) != 0
}

/// `qrf_need_quote`: whether an identifier must be double-quoted.
fn need_quote(name: &str) -> bool {
    let z = name.as_bytes();
    if z.is_empty() || !is_alpha(z[0]) {
        return true;
    }
    if !z.iter().all(|&c| is_alnum(c)) {
        return true;
    }
    is_keyword(name)
}

/// Converts a JSONB blob to JSON text (`json(X)`), if it is valid JSONB.
pub type JsonbFn<'a> = &'a dyn Fn(&[u8]) -> Option<Vec<u8>>;

/// The resolved formatter state (`Qrf`).
pub struct Qrf<'a> {
    spec: Spec,
    col_sep: Vec<u8>,
    row_sep: Vec<u8>,
    null: Vec<u8>,
    table_name: String,
    ifmt: Option<String>,
    cols: &'a [String],
    n_col: usize,
    n_row: i64,
    mx_width: i32,
    mx_height: i32,
    n_ins: u32,
    jsonb: Option<JsonbFn<'a>>,
    pub out: Vec<u8>,
    // Line style state.
    line_cols: Option<(i32, Vec<Vec<u8>>)>,
    // EQP state: (id, parent, text).
    eqp: Vec<(i64, i64, Vec<u8>)>,
    /// Rows pushed for a style that renders the whole result at the end.
    held: Vec<Vec<Value>>,
    /// `SQLITE_TOOBIG` of the output string: what follows is discarded.
    too_big: std::rc::Rc<Cell<bool>>,
    /// Where the output string starts in the buffer being rendered (the
    /// last `qrfWrite`).
    flushed: Cell<usize>,
    /// `mxAlloc` of the output string: the connection's length limit.
    str_max: usize,
}

impl<'a> Qrf<'a> {
    /// `qrfInitialize`: resolve the Auto settings of `spec` for a statement
    /// with `cols` result columns whose `sqlite3_stmt_isexplain()` is `explain`.
    pub fn new(spec: &Spec, cols: &'a [String], explain: u8, jsonb: Option<JsonbFn<'a>>) -> Self {
        let mut s = spec.clone();
        let orig_null_none = spec.null.is_none();
        if s.style > STYLE_TABLE {
            s.style = AUTO;
        }
        if s.esc > ESC_SYMBOL {
            s.esc = AUTO;
        }
        if s.text > TEXT_RELAXED {
            s.text = AUTO;
        }
        if s.title > TEXT_RELAXED {
            s.title = AUTO;
        }
        if s.blob > BLOB_SIZE {
            s.blob = AUTO;
        }
        let mut null: Option<String> = s.null.clone();
        if null.is_none() {
            null = Some(String::new());
        }
        loop {
            if let Some(f) = &s.fpfmt
                && ckformat(f) != 2
            {
                s.fpfmt = None;
            }
            match s.style {
                STYLE_AUTO => {
                    s.style = match explain {
                        0 => STYLE_BOX,
                        1 => STYLE_EXPLAIN,
                        _ => STYLE_EQP,
                    };
                    continue;
                }
                STYLE_LIST => {
                    if s.col_sep.is_none() {
                        s.col_sep = Some("|".into());
                    }
                    if s.row_sep.is_none() {
                        s.row_sep = Some("\n".into());
                    }
                }
                STYLE_JOBJECT | STYLE_JSON => {
                    s.text = TEXT_JSON;
                    null = Some("null".into());
                    if s.fpfmt.is_none() {
                        s.fpfmt = Some("%!0.17g".into());
                    }
                }
                STYLE_HTML => {
                    s.text = TEXT_HTML;
                    if orig_null_none {
                        null = Some("null".into());
                    }
                }
                STYLE_INSERT => {
                    s.text = TEXT_SQL;
                    null = Some("NULL".into());
                    if s.table_name.as_deref().is_none_or(str::is_empty) {
                        s.table_name = Some("tab".into());
                    }
                    if s.fpfmt.is_none() {
                        s.fpfmt = Some("%!0.17g".into());
                    }
                }
                STYLE_LINE => {
                    if s.col_sep.is_none() {
                        s.col_sep = Some(": ".into());
                    }
                }
                STYLE_CSV => {
                    s.style = STYLE_LIST;
                    s.text = TEXT_CSV;
                    s.col_sep = Some(",".into());
                    s.row_sep = Some("\r\n".into());
                    null = Some(String::new());
                    if s.esc == AUTO {
                        s.esc = ESC_OFF;
                    }
                }
                STYLE_QUOTE => {
                    s.text = TEXT_SQL;
                    null = Some("NULL".into());
                    s.col_sep = Some(",".into());
                    s.row_sep = Some("\n".into());
                }
                _ => {}
            }
            break;
        }
        if s.fpfmt.is_none() && (s.text == TEXT_SQL || s.text == TEXT_JSON) {
            s.fpfmt = Some("%!0.17g".into());
        }
        if s.esc == AUTO {
            s.esc = if s.text == TEXT_CSV {
                ESC_OFF
            } else {
                ESC_ASCII
            };
        }
        if s.text == AUTO {
            s.text = TEXT_PLAIN;
        }
        if s.title == AUTO {
            s.title = match s.style {
                STYLE_BOX | STYLE_COLUMN | STYLE_TABLE => TEXT_PLAIN,
                _ => s.text,
            };
        }
        if s.blob == AUTO {
            s.blob = match s.text {
                TEXT_SQL => BLOB_SQL,
                TEXT_CSV => BLOB_TCL,
                TEXT_TCL => BLOB_TCL,
                TEXT_JSON => BLOB_JSON,
                TEXT_HTML => BLOB_AUTO,
                _ => BLOB_TEXT,
            };
        }
        if s.titles == AUTO {
            s.titles = match s.style {
                STYLE_BOX | STYLE_CSV | STYLE_COLUMN | STYLE_TABLE | STYLE_MARKDOWN => YES,
                _ => NO,
            };
        }
        if s.word_wrap == AUTO {
            s.word_wrap = YES;
        }
        if s.text_jsonb == AUTO {
            s.text_jsonb = NO;
        }
        let col_sep = s.col_sep.clone().unwrap_or_else(|| ",".into());
        let row_sep = s.row_sep.clone().unwrap_or_else(|| "\n".into());
        let ifmt = match &s.ifmt {
            Some(f) if ckformat(f) == 1 => {
                // Insert "ll" before the conversion character.
                let (head, conv) = f.split_at(f.len() - 1);
                Some(format!("{head}ll{conv}"))
            }
            _ => None,
        };
        let mx_width = if s.screen_width <= 0 {
            i32::MAX
        } else {
            s.screen_width
        };
        let mx_height = if s.line_limit <= 0 {
            i32::MAX
        } else {
            s.line_limit
        };
        Qrf {
            table_name: s.table_name.clone().unwrap_or_default(),
            spec: s,
            col_sep: col_sep.into_bytes(),
            row_sep: row_sep.into_bytes(),
            null: null.unwrap_or_default().into_bytes(),
            ifmt,
            cols,
            n_col: cols.len(),
            n_row: 0,
            mx_width,
            mx_height,
            n_ins: 0,
            jsonb,
            out: Vec::new(),
            line_cols: None,
            eqp: Vec::new(),
            held: Vec::new(),
            too_big: std::rc::Rc::new(Cell::new(false)),
            flushed: Cell::new(0),
            str_max: STR_MAX,
        }
    }

    /// `qrfEncodeText`.
    fn encode_text(&self, out: &mut Vec<u8>, txt: &[u8]) {
        let txt = cstr(txt);
        let start = out.len();
        let mut text = self.spec.text;
        if text == TEXT_RELAXED {
            if relaxable(&self.null, txt) {
                out.extend_from_slice(txt);
                text = 0xff;
            } else {
                text = TEXT_SQL;
            }
        }
        match text {
            0xff => {}
            TEXT_SQL => sql_quote(txt, self.spec.esc != ESC_OFF, out),
            TEXT_CSV => {
                // C: an empty value, a special byte, or a value containing the
                // column separator (`strstr`, so an empty separator always
                // matches) is quoted.
                if txt.is_empty()
                    || txt.iter().any(|&c| csv_quote(c))
                    || self.col_sep.is_empty()
                    || txt
                        .windows(self.col_sep.len())
                        .any(|w| w == self.col_sep.as_slice())
                {
                    out.push(b'"');
                    escape_w(txt, out);
                    out.push(b'"');
                } else {
                    out.extend_from_slice(txt);
                }
            }
            TEXT_HTML => {
                for &c in txt {
                    match c {
                        b'>' => out.extend_from_slice(b"&gt;"),
                        b'&' => out.extend_from_slice(b"&amp;"),
                        b'<' => out.extend_from_slice(b"&lt;"),
                        b'"' => out.extend_from_slice(b"&quot;"),
                        b'\'' => out.extend_from_slice(b"&#39;"),
                        _ => out.push(c),
                    }
                }
            }
            TEXT_TCL | TEXT_JSON => {
                out.push(b'"');
                for &c in txt {
                    match c {
                        b'"' => out.extend_from_slice(b"\\\""),
                        b'\\' => out.extend_from_slice(b"\\\\"),
                        0x08 => out.extend_from_slice(b"\\b"),
                        0x0c => out.extend_from_slice(b"\\f"),
                        b'\n' => out.extend_from_slice(b"\\n"),
                        b'\r' => out.extend_from_slice(b"\\r"),
                        b'\t' => out.extend_from_slice(b"\\t"),
                        c if c < 0x20 => {
                            if text == TEXT_JSON {
                                out.extend_from_slice(format!("\\u{c:04x}").as_bytes());
                            } else {
                                out.extend_from_slice(format!("\\{c:03o}").as_bytes());
                            }
                        }
                        c => out.push(c),
                    }
                }
                out.push(b'"');
            }
            _ => out.extend_from_slice(txt),
        }
        if self.spec.esc != ESC_OFF {
            self.escape(out, start);
        }
    }

    /// [`escape`] of `out[start..]`, noting `SQLITE_TOOBIG`.
    fn escape(&self, out: &mut Vec<u8>, start: usize) {
        if !escape(self.spec.esc, out, start, self.flushed.get(), self.str_max) {
            self.too_big.set(true);
        }
    }

    /// Set the size limit of the output string (`SQLITE_LIMIT_LENGTH` of
    /// the connection, which `sqlite3_str_new(db)` takes).
    pub fn set_str_max(&mut self, n: i32) {
        self.str_max = usize::try_from(n).unwrap_or(STR_MAX);
    }

    /// `qrfEncodeCsvBlob`.
    fn encode_csv_blob(&self, out: &mut Vec<u8>, a: &[u8]) {
        let start = out.len();
        let sep = &self.col_sep;
        let quote = a.iter().any(|&c| csv_quote(c))
            || (sep.is_empty() && !a.is_empty())
            || (!sep.is_empty() && a.windows(sep.len()).any(|w| w == sep.as_slice()));
        if !quote {
            out.extend_from_slice(a);
        } else {
            out.push(b'"');
            escape_w(a, out);
            out.push(b'"');
        }
        if self.spec.esc != ESC_OFF {
            self.escape(out, start);
        }
    }

    /// `qrfRenderValue`.
    fn render_value(&self, out: &mut Vec<u8>, v: &Value) {
        if self.too_big.get() {
            return;
        }
        let start = out.len();
        match v {
            Value::Integer(i) => match &self.ifmt {
                Some(f) => out.extend_from_slice(&engine_printf(f, Value::Integer(*i))),
                None => out.extend_from_slice(i.to_string().as_bytes()),
            },
            Value::Real(r) => match &self.spec.fpfmt {
                Some(f) => out.extend_from_slice(&engine_printf(f, Value::Real(*r))),
                None => out.extend_from_slice(&value_text(v).unwrap_or_default()),
            },
            Value::Blob(b) => {
                if self.spec.text_jsonb == YES
                    && jsonb_quick_check(b)
                    && let Some(f) = self.jsonb
                    && let Some(json) = f(b)
                {
                    if self.spec.text == TEXT_SQL {
                        out.extend_from_slice(b"jsonb(");
                        self.encode_text(out, &json);
                        out.push(b')');
                    } else {
                        self.encode_text(out, &json);
                    }
                } else {
                    let per_byte = match self.spec.blob {
                        BLOB_HEX | BLOB_SQL => 2,
                        BLOB_TCL => 4,
                        BLOB_JSON => 6,
                        _ => 0,
                    };
                    if per_byte * b.len() + out.len().saturating_sub(self.flushed.get())
                        >= self.str_max
                    {
                        // The sqlite3_str_appendchar() making room fails.
                        self.too_big.set(true);
                        return;
                    }
                    match self.spec.blob {
                        BLOB_HEX | BLOB_SQL => {
                            if self.spec.blob == BLOB_SQL {
                                out.extend_from_slice(b"x'");
                            }
                            for &c in b {
                                out.push(b"0123456789abcdef"[(c >> 4) as usize]);
                                out.push(b"0123456789abcdef"[(c & 0xf) as usize]);
                            }
                            if self.spec.blob == BLOB_SQL {
                                out.push(b'\'');
                            }
                        }
                        BLOB_TCL | BLOB_JSON => {
                            out.push(b'"');
                            for &c in b {
                                if self.spec.blob == BLOB_TCL {
                                    out.push(b'\\');
                                    out.push(b'0' + ((c >> 6) & 3));
                                    out.push(b'0' + ((c >> 3) & 7));
                                    out.push(b'0' + (c & 7));
                                } else {
                                    out.extend_from_slice(b"\\u00");
                                    out.push(b"0123456789abcdef"[(c >> 4) as usize]);
                                    out.push(b"0123456789abcdef"[(c & 0xf) as usize]);
                                }
                            }
                            out.push(b'"');
                        }
                        BLOB_SIZE => {
                            out.extend_from_slice(format!("({}-byte blob)", b.len()).as_bytes());
                        }
                        _ => {
                            if self.spec.blob == BLOB_AUTO && self.spec.style == STYLE_HTML {
                                self.encode_text(out, b);
                            } else if self.spec.text == TEXT_CSV {
                                self.encode_csv_blob(out, b);
                            } else if !b.is_empty() {
                                // qrfWrite, then the blob into an empty string.
                                let s = out.len();
                                self.flushed.set(s);
                                if self.spec.esc != ESC_OFF && b.len() >= self.str_max {
                                    self.too_big.set(true);
                                } else {
                                    out.extend_from_slice(b);
                                    if self.spec.esc != ESC_OFF {
                                        self.escape(out, s);
                                    }
                                }
                            }
                        }
                    }
                }
            }
            Value::Null => {
                if self.spec.text == TEXT_HTML {
                    self.encode_text(out, &self.null);
                } else {
                    out.extend_from_slice(&self.null);
                }
            }
            Value::Text(t) => self.encode_text(out, t.as_bytes()),
        }
        let limit_set = self.spec.char_limit;
        if limit_set > 0 && (out.len() - start) as i64 > limit_set as i64 {
            let z = &out[start..];
            let limit = limit_set.max(4);
            let mut ii = 0usize;
            let mut w = 0i32;
            loop {
                let c = at(z, ii);
                if c < b' ' {
                    let k = if c == 0x1b { is_vt100(z, ii) } else { 0 };
                    if k > 0 {
                        ii += k;
                    } else if c == 0 {
                        // A NUL inside the value ends the C string scan too.
                        break;
                    } else {
                        ii += 1;
                    }
                } else if c & 0x80 == 0 {
                    w += 1;
                    if w > limit {
                        break;
                    }
                    ii += 1;
                } else {
                    let (len, u) = decode_utf8(z, ii);
                    w += wcwidth(u);
                    if w > limit {
                        break;
                    }
                    ii += len;
                }
            }
            if w > limit {
                out.truncate(start + ii);
                out.extend_from_slice(b"...");
            }
        }
        if out.len().saturating_sub(self.flushed.get()) >= self.str_max {
            self.too_big.set(true);
        }
    }

    /// Format a complete result set and return the output bytes.
    pub fn run(self, rows: &[Vec<Value>]) -> Vec<u8> {
        self.complete(rows)
    }

    /// Format one more row of a result read row by row (`qrfOneRow` for
    /// each `sqlite3_step`): the simple styles render it now, into the
    /// output [`take_output`](Self::take_output) drains; the columnar and
    /// explain styles, which size their columns over the whole result, keep
    /// it for [`finish`](Self::finish).
    pub fn push_row(&mut self, row: &[Value]) {
        match self.spec.style {
            STYLE_BOX | STYLE_COLUMN | STYLE_MARKDOWN | STYLE_TABLE | STYLE_EXPLAIN => {
                self.held.push(row.to_vec());
            }
            STYLE_STATS | STYLE_STATS_EST | STYLE_STATS_VM => {}
            _ => self.one_simple_row(row),
        }
    }

    /// The output rendered so far by [`push_row`](Self::push_row).
    pub fn take_output(&mut self) -> Vec<u8> {
        core::mem::take(&mut self.out)
    }

    /// End a result read row by row — after its last row, or after the rows
    /// before a run-time error, which QRF finishes the same way — and return
    /// the output not yet taken.
    pub fn finish(mut self) -> Vec<u8> {
        let rows = core::mem::take(&mut self.held);
        self.complete(&rows)
    }

    /// [`finish`](Self::finish), and whether the output failed with
    /// `SQLITE_TOOBIG` (`qrfStrErr`: the statement reports "string or blob
    /// too big").
    pub fn finish_checked(mut self) -> (Vec<u8>, bool) {
        let rows = core::mem::take(&mut self.held);
        let too_big = std::rc::Rc::clone(&self.too_big);
        let out = self.complete(&rows);
        (out, too_big.get())
    }

    /// [`run`](Self::run) of the rows not yet pushed.
    fn complete(mut self, rows: &[Vec<Value>]) -> Vec<u8> {
        match self.spec.style {
            STYLE_BOX | STYLE_COLUMN | STYLE_MARKDOWN | STYLE_TABLE => self.columnar(rows),
            STYLE_EXPLAIN => self.explain(rows),
            STYLE_STATS | STYLE_STATS_EST | STYLE_STATS_VM => {}
            _ => {
                for row in rows {
                    self.one_simple_row(row);
                }
                if self.too_big.get() {
                    return self.out;
                }
                if self.n_col > 0 && self.n_row == 0 && self.spec.titles == ALWAYS {
                    self.simple_title();
                }
                if self.n_col > 0 && self.spec.row_count == YES {
                    let plural = if self.n_row == 1 { "" } else { "s" };
                    let n = self.n_row;
                    match self.spec.style {
                        STYLE_LINE | STYLE_CSV | STYLE_LIST | STYLE_QUOTE => {
                            if self.spec.style == STYLE_LINE && n > 0 {
                                self.out.push(b'\n');
                            }
                            self.out
                                .extend_from_slice(format!("({n} row{plural})\n").as_bytes());
                        }
                        STYLE_HTML => self
                            .out
                            .extend_from_slice(format!("<!-- {n} row{plural} -->\n").as_bytes()),
                        STYLE_INSERT => {
                            let pre = if self.n_ins > 0 { ";\n" } else { "" };
                            self.out.extend_from_slice(
                                format!("{pre}/* {n} row{plural} inserted */\n").as_bytes(),
                            );
                            self.n_ins = 0;
                        }
                        _ => {}
                    }
                }
            }
        }
        if self.too_big.get() {
            // Everything after the failure is discarded.
            let keep = self.flushed.get().min(self.out.len());
            self.out.truncate(keep);
            return self.out;
        }
        self.finalize();
        self.out
    }

    /// `qrfFinalize`.
    fn finalize(&mut self) {
        match self.spec.style {
            STYLE_COUNT => {
                let n = self.n_row;
                self.out.extend_from_slice(format!("{n}\n").as_bytes());
            }
            STYLE_JSON => {
                if self.n_row > 0 {
                    self.out.extend_from_slice(b"}]\n");
                }
            }
            STYLE_JOBJECT => {
                if self.n_row > 0 {
                    self.out.extend_from_slice(b"}\n");
                }
            }
            STYLE_INSERT => {
                if self.n_ins > 0 {
                    self.out.extend_from_slice(b";\n");
                }
            }
            STYLE_EQP => self.eqp_render(),
            _ => {}
        }
    }

    /// `qrfSimpleTitle`.
    fn simple_title(&mut self) {
        match self.spec.style {
            STYLE_HTML => {
                let mut o = core::mem::take(&mut self.out);
                o.extend_from_slice(b"<tr>");
                for c in self.cols {
                    o.extend_from_slice(b"\n<th>");
                    self.encode_text(&mut o, c.as_bytes());
                }
                o.extend_from_slice(b"\n</tr>\n");
                self.out = o;
            }
            STYLE_QUOTE | STYLE_LIST => {
                let saved = self.spec.text;
                self.spec.text = self.spec.title;
                let mut o = core::mem::take(&mut self.out);
                for (i, c) in self.cols.iter().enumerate() {
                    if i > 0 {
                        o.extend_from_slice(&self.col_sep);
                    }
                    self.encode_text(&mut o, c.as_bytes());
                }
                o.extend_from_slice(&self.row_sep);
                self.out = o;
                self.spec.text = saved;
            }
            _ => {}
        }
    }

    /// The JSON/JObject body of one row.
    fn one_json_row(&self, o: &mut Vec<u8>, row: &[Value]) {
        for (i, c) in self.cols.iter().enumerate() {
            if i > 0 {
                o.push(b',');
            }
            self.encode_text(o, c.as_bytes());
            o.push(b':');
            self.render_value(o, &row[i]);
        }
    }

    /// `qrfOneSimpleRow`.
    fn one_simple_row(&mut self, row: &[Value]) {
        if self.too_big.get() {
            return;
        }
        let mut o = core::mem::take(&mut self.out);
        self.flushed.set(o.len());
        match self.spec.style {
            STYLE_OFF | STYLE_COUNT => {}
            STYLE_JSON => {
                o.extend_from_slice(if self.n_row == 0 { b"[{" } else { b"},\n{" });
                self.one_json_row(&mut o, row);
            }
            STYLE_JOBJECT => {
                o.extend_from_slice(if self.n_row == 0 { b"{" } else { b"}\n{" });
                self.one_json_row(&mut o, row);
            }
            STYLE_HTML => {
                if self.n_row == 0 && self.spec.titles >= YES {
                    self.out = o;
                    self.simple_title();
                    o = core::mem::take(&mut self.out);
                }
                o.extend_from_slice(b"<tr>");
                for v in row {
                    o.extend_from_slice(b"\n<td>");
                    self.render_value(&mut o, v);
                }
                o.extend_from_slice(b"\n</tr>\n");
            }
            STYLE_INSERT => {
                let mx_ins = self.spec.multi_insert;
                let sz_start = o.len();
                if self.n_ins == 0 || self.n_ins >= mx_ins {
                    if self.n_ins > 0 {
                        o.extend_from_slice(b";\n");
                        self.n_ins = 0;
                    }
                    if need_quote(&self.table_name) {
                        o.extend_from_slice(b"INSERT INTO \"");
                        escape_w(self.table_name.as_bytes(), &mut o);
                        o.push(b'"');
                    } else {
                        o.extend_from_slice(b"INSERT INTO ");
                        o.extend_from_slice(self.table_name.as_bytes());
                    }
                    if self.spec.titles >= YES {
                        for (i, c) in self.cols.iter().enumerate() {
                            o.push(if i == 0 { b'(' } else { b',' });
                            if need_quote(c) {
                                o.push(b'"');
                                escape_w(c.as_bytes(), &mut o);
                                o.push(b'"');
                            } else {
                                o.extend_from_slice(c.as_bytes());
                            }
                        }
                        o.push(b')');
                    }
                    o.extend_from_slice(b" VALUES(");
                } else {
                    o.extend_from_slice(b",\n  (");
                }
                for (i, v) in row.iter().enumerate() {
                    if i > 0 {
                        o.push(b',');
                    }
                    self.render_value(&mut o, v);
                }
                self.n_ins = self.n_ins.wrapping_add((o.len() + 2 - sz_start) as u32);
                if self.n_ins >= mx_ins {
                    o.extend_from_slice(b");\n");
                    self.n_ins = 0;
                } else {
                    o.push(b')');
                }
            }
            STYLE_LINE => {
                if self.line_cols.is_none() {
                    let mut mx = 0;
                    let mut names = Vec::new();
                    for c in self.cols {
                        let mut z = c.as_bytes().to_vec();
                        if self.spec.title_limit > 0 {
                            title_limit(&mut z, self.spec.title_limit);
                        }
                        let sz = wcswidth(&z);
                        if sz > mx {
                            mx = sz;
                        }
                        names.push(z);
                    }
                    self.line_cols = Some((mx, names));
                }
                let (mxcw, names) = self.line_cols.as_ref().unwrap();
                let mxcw = *mxcw;
                if self.n_row > 0 {
                    o.push(b'\n');
                }
                let n_sep = self.col_sep.len() as i32;
                let mut mx_w = self.mx_width.saturating_sub(n_sep + mxcw);
                if mx_w < 2 {
                    mx_w = 2;
                }
                let b_ww = self.spec.word_wrap == YES;
                let row_base = self.flushed.get();
                let mut val_err = false;
                for (i, v) in row.iter().enumerate() {
                    width_print(&mut o, -mxcw, &names[i]);
                    o.extend_from_slice(&self.col_sep);
                    // Each value is rendered into a string of its own
                    // (pVal); after its SQLITE_TOOBIG it stays empty.
                    let mut val = Vec::new();
                    self.flushed.set(0);
                    if !val_err {
                        self.render_value(&mut val, v);
                    }
                    if self.too_big.get() {
                        val_err = true;
                        self.too_big.set(false);
                        val.clear();
                    }
                    let mut zv: &[u8] = &val;
                    let mut cnt = 0;
                    loop {
                        let (mut n_this, _n_wide, mut i_next) = wrap_line(zv, mx_w, b_ww);
                        if cnt > 0 {
                            o.extend(core::iter::repeat_n(b' ', (mxcw + n_sep) as usize));
                        }
                        cnt += 1;
                        if cnt > self.mx_height {
                            zv = b"...";
                            n_this = 3;
                            i_next = 3;
                        }
                        o.extend_from_slice(&zv[..n_this.min(zv.len())]);
                        o.push(b'\n');
                        zv = &zv[i_next.min(zv.len())..];
                        if at(zv, 0) == 0 {
                            break;
                        }
                    }
                }
                self.flushed.set(row_base);
                if val_err {
                    // qrfStrErr(p, pVal): the row is written, then the
                    // statement fails.
                    if o.len().saturating_sub(row_base) < self.str_max {
                        self.out = o;
                        self.n_row += 1;
                        self.too_big.set(true);
                        return;
                    }
                    self.too_big.set(true);
                }
            }
            STYLE_EQP => {
                let text = row.get(3).and_then(value_text).unwrap_or_default();
                let id = int_of(row.first());
                let parent = int_of(row.get(1));
                if text.first() == Some(&b'-') {
                    self.out = o;
                    self.eqp_render();
                    o = core::mem::take(&mut self.out);
                }
                self.eqp.push((id, parent, text));
            }
            _ => {
                if self.n_row == 0 && self.spec.titles >= YES {
                    self.out = o;
                    self.simple_title();
                    o = core::mem::take(&mut self.out);
                }
                for (i, v) in row.iter().enumerate() {
                    if i > 0 {
                        o.extend_from_slice(&self.col_sep);
                    }
                    self.render_value(&mut o, v);
                }
                o.extend_from_slice(&self.row_sep);
            }
        }
        if o.len().saturating_sub(self.flushed.get()) >= self.str_max {
            self.too_big.set(true);
        }
        if self.too_big.get() {
            // The string is reset: the row's output since the last write
            // is lost.
            o.truncate(self.flushed.get().min(o.len()));
        }
        self.out = o;
        self.n_row += 1;
    }

    /// `qrfEqpRender` (without scan-status cycles).
    fn eqp_render(&mut self) {
        if self.eqp.is_empty() {
            return;
        }
        let mut rows = core::mem::take(&mut self.eqp);
        if rows[0].2.first() == Some(&b'-') {
            if rows.len() == 1 {
                return;
            }
            let first = rows.remove(0);
            self.out.extend_from_slice(&first.2[3.min(first.2.len())..]);
            self.out.push(b'\n');
        } else {
            self.out.extend_from_slice(b"QUERY PLAN\n");
        }
        let mut prefix = Vec::new();
        eqp_render_level(&rows, 0, &mut prefix, &mut self.out);
    }

    /// `qrfExplain`: indented EXPLAIN bytecode listing.
    fn explain(&mut self, rows: &[Vec<Value>]) {
        let cols: Vec<&str> = self.cols.iter().map(String::as_str).collect();
        self.n_row += explain_listing(&mut self.out, &cols, rows, self.n_col, false) as i64;
    }

    /// `qrfColumnar`: Box, Column, Markdown and Table styles.
    fn columnar(&mut self, rows: &[Vec<Value>]) {
        let n_column = self.n_col;
        if n_column == 0 {
            return;
        }
        if rows.is_empty() && self.spec.titles != ALWAYS {
            if self.spec.row_count == YES {
                self.out.extend_from_slice(b"(0 rows)\n");
            }
            return;
        }
        let mut d = ColData {
            n_col: n_column,
            b_multi_row: false,
            n_margin: 0,
            az: Vec::new(),
            ai_wth: Vec::new(),
            ab_num: Vec::new(),
            a: vec![PerCol::default(); n_column],
        };
        if self.spec.titles >= YES {
            let saved = self.spec.text;
            self.spec.text = self.spec.title;
            for (i, c) in self.cols.iter().enumerate() {
                let mut z = Vec::new();
                self.encode_text(&mut z, c.as_bytes());
                let (w, n_nl) = if self.spec.title_limit != 0 {
                    (title_limit(&mut z, self.spec.title_limit), 0)
                } else {
                    display_width(&z)
                };
                d.az.push(z);
                d.ai_wth.push(w);
                d.ab_num.push(false);
                if w > d.a[i].mx_w {
                    d.a[i].mx_w = w;
                }
                if n_nl > 0 {
                    d.b_multi_row = true;
                }
            }
            self.spec.text = saved;
        }
        for row in rows {
            for (i, v) in row.iter().enumerate().take(n_column) {
                let mut z = Vec::new();
                self.render_value(&mut z, v);
                let (w, n_nl) = display_width(&z);
                d.ab_num
                    .push(matches!(v, Value::Integer(_) | Value::Real(_)));
                d.az.push(z);
                d.ai_wth.push(w);
                if w > d.a[i].mx_w {
                    d.a[i].mx_w = w;
                }
                if n_nl > 0 {
                    d.b_multi_row = true;
                }
            }
            self.n_row += 1;
        }

        // Compute the width and alignment of every column.
        if self.spec.titles == NO {
            self.load_alignment(&mut d);
        } else {
            let e = if self.spec.title_align == AUTO {
                ALIGN_CENTER
            } else {
                self.spec.title_align
            };
            for c in d.a.iter_mut() {
                c.e = e;
            }
        }
        for i in 0..n_column {
            let mut w: i32 = 0;
            if i < self.spec.widths.len() {
                w = self.spec.widths[i] as i32;
                if w == -32768 {
                    w = 0;
                    if self.spec.aligns.len() > i && (self.spec.aligns[i] & ALIGN_HMASK) == 0 {
                        d.a[i].e |= ALIGN_RIGHT;
                    }
                } else if w < 0 {
                    w = -w;
                    if self.spec.aligns.len() > i && (self.spec.aligns[i] & ALIGN_HMASK) == 0 {
                        d.a[i].e |= ALIGN_RIGHT;
                    }
                }
                if w != 0 {
                    d.a[i].fx = true;
                }
            }
            if w == 0 {
                w = d.a[i].mx_w;
                if self.spec.wrap > 0 && w > self.spec.wrap {
                    w = self.spec.wrap;
                    d.b_multi_row = true;
                    if w == 1 {
                        let mut jj = i;
                        while jj < d.az.len() {
                            if has_wide_char(&d.az[jj]) {
                                w = 2;
                                break;
                            }
                            jj += n_column;
                        }
                    }
                }
            } else if (!d.b_multi_row || w == 1) && d.a[i].mx_w > w {
                d.b_multi_row = true;
                if w == 1 {
                    w = 2;
                }
            }
            d.a[i].w = w;
        }

        let mut n_column = n_column;
        if n_column == 1
            && d.az.len() > 1
            && self.spec.split_column == YES
            && self.spec.style == STYLE_COLUMN
            && self.spec.titles == NO
            && self.spec.screen_width > d.a[0].w + 3
        {
            self.split_column(&mut d);
            n_column = d.n_col;
        } else {
            self.restrict_screen_width(&mut d);
        }

        let border = self.spec.border != NO;
        let (row_start, col_sep, row_sep): (Vec<u8>, Vec<u8>, Vec<u8>);
        let mut o = core::mem::take(&mut self.out);
        match self.spec.style {
            STYLE_BOX => {
                let (mut rs, cs, mut re) = if d.n_margin > 0 {
                    (
                        format!("{BOX_13} "),
                        format!(" {BOX_13} "),
                        format!(" {BOX_13}\n"),
                    )
                } else {
                    (
                        BOX_13.to_string(),
                        BOX_13.to_string(),
                        format!("{BOX_13}\n"),
                    )
                };
                if !border {
                    rs = rs[3..].to_string();
                    re = "\n".to_string();
                } else {
                    box_separator(&mut o, &d, BOX_R23, BOX_234, BOX_R34, false, border);
                }
                row_start = rs.into_bytes();
                col_sep = cs.into_bytes();
                row_sep = re.into_bytes();
            }
            STYLE_TABLE => {
                let (mut rs, cs, mut re): (&str, &str, &str) = if d.n_margin > 0 {
                    ("| ", " | ", " |\n")
                } else {
                    ("|", "|", "|\n")
                };
                if !border {
                    rs = &rs[1..];
                    re = "\n";
                } else {
                    row_separator(&mut o, &d, b'+', border);
                }
                row_start = rs.as_bytes().to_vec();
                col_sep = cs.as_bytes().to_vec();
                row_sep = re.as_bytes().to_vec();
            }
            STYLE_COLUMN => {
                const SPACE: &str = "     ";
                row_start = Vec::new();
                col_sep = if d.n_margin < 2 {
                    b" ".to_vec()
                } else if d.n_margin <= 5 {
                    SPACE.as_bytes()[5 - d.n_margin as usize..].to_vec()
                } else {
                    SPACE.as_bytes().to_vec()
                };
                row_sep = b"\n".to_vec();
            }
            _ => {
                let (rs, cs, re): (&str, &str, &str) = if d.n_margin > 0 {
                    ("| ", " | ", " |\n")
                } else {
                    ("|", "|", "|\n")
                };
                row_start = rs.as_bytes().to_vec();
                col_sep = cs.as_bytes().to_vec();
                row_sep = re.as_bytes().to_vec();
            }
        }

        let b_ww = self.spec.word_wrap == YES && d.b_multi_row;
        let b_rtrim = self.spec.style == STYLE_COLUMN
            || (!border && (self.spec.style == STYLE_BOX || self.spec.style == STYLE_TABLE));
        let n = d.az.len();
        let mut i = 0usize;
        while i < n {
            // Per-column cursors into the current row's cells.
            let mut cur: Vec<(usize, usize, bool)> = (0..n_column)
                .map(|j| (i + j, 0usize, d.ab_num[i + j]))
                .collect();
            let mut n_row = 0;
            let mut more;
            loop {
                o.extend_from_slice(&row_start);
                more = false;
                for j in 0..n_column {
                    let (cell, off, num) = cur[j];
                    let z = &d.az[cell][off..];
                    let (n_this, n_wide, i_next) = wrap_line(z, d.a[j].w, b_ww);
                    let n_ws = d.a[j].w - n_wide;
                    print_aligned(&mut o, d.a[j].e, num, &z[..n_this.min(z.len())], n_ws);
                    cur[j].1 = off + i_next;
                    if at(&d.az[cell], cur[j].1) != 0 {
                        more = true;
                    }
                    if j < n_column - 1 {
                        o.extend_from_slice(&col_sep);
                    } else {
                        if b_rtrim {
                            rtrim(&mut o);
                        }
                        o.extend_from_slice(&row_sep);
                    }
                }
                n_row += 1;
                if !(more && n_row < self.mx_height) {
                    break;
                }
            }
            if more {
                o.extend_from_slice(&row_start);
                for j in 0..n_column {
                    let (cell, off, num) = cur[j];
                    if at(&d.az[cell], off) == 0 {
                        o.extend(core::iter::repeat_n(b' ', d.a[j].w.max(0) as usize));
                    } else {
                        let ne = 3.min(d.a[j].w.max(0)) as usize;
                        print_aligned(&mut o, d.a[j].e, num, &b"..."[..ne], d.a[j].w - ne as i32);
                    }
                    if j < n_column - 1 {
                        o.extend_from_slice(&col_sep);
                    } else {
                        if b_rtrim {
                            rtrim(&mut o);
                        }
                        o.extend_from_slice(&row_sep);
                    }
                }
            }

            if (i == 0 || d.b_multi_row) && i + n_column < n {
                let is_title_sep = i == 0 && self.spec.titles >= YES;
                if is_title_sep {
                    self.load_alignment(&mut d);
                }
                match self.spec.style {
                    STYLE_TABLE => {
                        if is_title_sep || d.b_multi_row {
                            row_separator(&mut o, &d, b'+', border);
                        }
                    }
                    STYLE_BOX => {
                        if is_title_sep {
                            box_separator(&mut o, &d, DBL_123, DBL_1234, DBL_134, true, border);
                        } else if d.b_multi_row {
                            box_separator(&mut o, &d, BOX_123, BOX_1234, BOX_134, false, border);
                        }
                    }
                    STYLE_MARKDOWN => {
                        if is_title_sep {
                            row_separator(&mut o, &d, b'|', border);
                        }
                    }
                    STYLE_COLUMN => {
                        if is_title_sep {
                            column_separator(&mut o, &d, &col_sep, &row_sep);
                        } else if d.b_multi_row {
                            rtrim(&mut o);
                            o.push(b'\n');
                        }
                    }
                    _ => {}
                }
            }
            i += n_column;
        }

        if border || self.n_row == 0 {
            match self.spec.style {
                STYLE_BOX => {
                    if self.n_row > 0 {
                        box_separator(&mut o, &d, BOX_R12, BOX_124, BOX_R14, false, border);
                    } else {
                        box_separator(&mut o, &d, DBL_12, DBL_124, DBL_14, true, border);
                    }
                }
                STYLE_TABLE => row_separator(&mut o, &d, b'+', border),
                STYLE_MARKDOWN if self.n_row == 0 => row_separator(&mut o, &d, b'|', border),
                STYLE_COLUMN if self.n_row == 0 => column_separator(&mut o, &d, &col_sep, &row_sep),
                _ => {}
            }
        }
        if self.spec.row_count == YES {
            let n = self.n_row;
            let plural = if n == 1 { "" } else { "s" };
            o.extend_from_slice(format!("({n} row{plural})\n").as_bytes());
        }
        self.out = o;
    }

    /// `qrfLoadAlignment`.
    fn load_alignment(&self, d: &mut ColData) {
        for i in 0..d.n_col {
            d.a[i].e = self.spec.dflt_align;
            if i < self.spec.aligns.len() {
                let ax = self.spec.aligns[i];
                if ax & ALIGN_HMASK != 0 {
                    d.a[i].e = (ax & ALIGN_HMASK) | (d.a[i].e & ALIGN_VMASK);
                }
            } else if i < self.spec.widths.len() && self.spec.widths[i] < 0 {
                d.a[i].e = ALIGN_RIGHT | (d.a[i].e & ALIGN_VMASK);
            }
        }
    }

    /// `qrfSplitColumn`.
    fn split_column(&self, d: &mut ColData) {
        let mut n_col = 1usize;
        let mut aw: Vec<i32> = Vec::new();
        let mut n_col_next = 2usize;
        let n = d.az.len();
        let mut n_row = 1usize;
        while let Some(aw_new) = valid_layout(d, n_col_next, self.spec.screen_width) {
            aw = aw_new;
            n_col = n_col_next;
            n_row = n.div_ceil(n_col);
            if n_row == 1 {
                break;
            }
            n_col_next += 1;
            while n.div_ceil(n_col_next) == n_row {
                n_col_next += 1;
            }
        }
        if n_col == 1 {
            return;
        }
        let total = n_row * n_col;
        let mut az = vec![Vec::new(); total];
        let mut ai_wth = vec![0; total];
        let mut ab_num = vec![false; total];
        for i in 0..n {
            let j = (i % n_row) * n_col + (i / n_row);
            az[j] = core::mem::take(&mut d.az[i]);
            ab_num[j] = d.ab_num[i];
            ai_wth[j] = d.ai_wth[i];
        }
        let e = d.a[0].e;
        let mut a = Vec::with_capacity(n_col);
        for &w in aw.iter().take(n_col) {
            a.push(PerCol {
                w,
                mx_w: w,
                e,
                fx: w != 0,
            });
        }
        d.az = az;
        d.ai_wth = ai_wth;
        d.ab_num = ab_num;
        d.a = a;
        d.n_col = n_col;
        let w: i32 = d.a.iter().map(|c| c.w).sum();
        let margin = (self.spec.screen_width - w) / (n_col as i32 - 1);
        d.n_margin = margin.min(5);
    }

    /// `qrfRestrictScreenWidth`.
    fn restrict_screen_width(&self, d: &mut ColData) {
        d.n_margin = 2;
        if self.spec.screen_width == 0 {
            return;
        }
        let n_col = d.n_col as i32;
        let mut sep_w = if self.spec.style == STYLE_COLUMN {
            n_col * 2 - 2
        } else {
            let mut s = n_col * 3 + 1;
            if self.spec.border == NO {
                s -= 2;
            }
            s
        };
        let mut sum_w: i64 = 0;
        for c in &d.a {
            sum_w += c.w as i64;
        }
        if sum_w > i32::MAX as i64 {
            return;
        }
        if self.spec.screen_width as i64 >= sum_w + sep_w as i64 {
            return;
        }
        d.n_margin = 0;
        sep_w = if self.spec.style == STYLE_COLUMN {
            n_col - 1
        } else {
            let mut s = n_col + 1;
            if self.spec.border == NO {
                s -= 2;
            }
            s
        };
        let target_w = (self.spec.screen_width - sep_w) as i64;
        const MIN_SQUOZE: i32 = 8;
        const MIN_EX_SQUOZE: i32 = 16;
        while sum_w > target_w {
            let mut ix: Option<usize> = None;
            let mut mx = 0;
            for (i, c) in d.a.iter().enumerate() {
                let w = c.w;
                if !c.fx && w > mx && w > MIN_SQUOZE && (w > MIN_EX_SQUOZE || w * 2 > c.mx_w) {
                    ix = Some(i);
                    mx = w;
                }
            }
            let Some(ix) = ix else { break };
            let mut gain = if mx >= MIN_SQUOZE * 2 {
                mx / 2
            } else {
                mx - MIN_SQUOZE
            } as i64;
            if sum_w - gain < target_w {
                gain = sum_w - target_w;
            }
            sum_w -= gain;
            d.a[ix].w -= gain as i32;
            d.b_multi_row = true;
        }
    }
}

fn int_of(v: Option<&Value>) -> i64 {
    match v {
        Some(Value::Integer(i)) => *i,
        Some(Value::Real(r)) => *r as i64,
        Some(Value::Text(t)) => t.as_str().trim().parse().unwrap_or(0),
        _ => 0,
    }
}

/// `qrfEqpRenderLevel`.
fn eqp_render_level(
    rows: &[(i64, i64, Vec<u8>)],
    id: i64,
    prefix: &mut Vec<u8>,
    out: &mut Vec<u8>,
) {
    let kids: Vec<usize> = (0..rows.len()).filter(|&k| rows[k].1 == id).collect();
    for (idx, &k) in kids.iter().enumerate() {
        let last = idx + 1 == kids.len();
        out.extend_from_slice(prefix);
        out.extend_from_slice(if last { b"`--" } else { b"|--" });
        out.extend_from_slice(&rows[k].2);
        out.push(b'\n');
        if prefix.len() < 400 - 7 {
            let n = prefix.len();
            prefix.extend_from_slice(if last { b"   " } else { b"|  " });
            eqp_render_level(rows, rows[k].0, prefix, out);
            prefix.truncate(n);
        }
    }
}

#[derive(Clone, Default)]
struct PerCol {
    w: i32,
    mx_w: i32,
    e: u8,
    fx: bool,
}

struct ColData {
    n_col: usize,
    b_multi_row: bool,
    n_margin: i32,
    az: Vec<Vec<u8>>,
    ai_wth: Vec<i32>,
    ab_num: Vec<bool>,
    a: Vec<PerCol>,
}

/// `qrfValidLayout`.
fn valid_layout(d: &ColData, n_col: usize, n_sw: i32) -> Option<Vec<i32>> {
    let n = d.az.len();
    let nr = n.div_ceil(n_col);
    let mut aw = vec![0i32; n_col];
    let mut w = 0;
    for i in 0..n {
        if i % nr == 0 {
            if i > 0 {
                aw[i / nr - 1] = w;
            }
            w = d.ai_wth[i];
        } else if d.ai_wth[i] > w {
            w = d.ai_wth[i];
        }
    }
    aw[n_col - 1] = w;
    let t: i64 = aw.iter().map(|&x| x as i64).sum::<i64>() + 2 * (n_col as i64 - 1);
    if t > n_sw as i64 {
        return None;
    }
    Some(aw)
}

const BOX_24: &str = "\u{2500}";
const BOX_13: &str = "\u{2502}";
const BOX_123: &str = "\u{251c}";
const BOX_134: &str = "\u{2524}";
const BOX_234: &str = "\u{252c}";
const BOX_124: &str = "\u{2534}";
const BOX_1234: &str = "\u{253c}";
const BOX_R12: &str = "\u{2570}";
const BOX_R23: &str = "\u{256d}";
const BOX_R34: &str = "\u{256e}";
const BOX_R14: &str = "\u{256f}";
const DBL_24: &str = "\u{2550}";
const DBL_123: &str = "\u{255e}";
const DBL_134: &str = "\u{2561}";
const DBL_1234: &str = "\u{256a}";
const DBL_12: &str = "\u{2558}";
const DBL_14: &str = "\u{255b}";
const DBL_124: &str = "\u{2567}";

fn box_line(o: &mut Vec<u8>, n: i32, dbl: bool) {
    let s = if dbl { DBL_24 } else { BOX_24 };
    for _ in 0..n.max(0) {
        o.extend_from_slice(s.as_bytes());
    }
}

/// `qrfBoxSeparator`.
fn box_separator(
    o: &mut Vec<u8>,
    d: &ColData,
    s1: &str,
    s2: &str,
    s3: &str,
    dbl: bool,
    border: bool,
) {
    if d.n_col > 0 {
        if border {
            o.extend_from_slice(s1.as_bytes());
        }
        box_line(o, d.a[0].w + d.n_margin, dbl);
        for c in &d.a[1..d.n_col] {
            o.extend_from_slice(s2.as_bytes());
            box_line(o, c.w + d.n_margin, dbl);
        }
        if border {
            o.extend_from_slice(s3.as_bytes());
        }
    }
    o.push(b'\n');
}

/// `qrfRowSeparator`.
fn row_separator(o: &mut Vec<u8>, d: &ColData, sep: u8, border: bool) {
    if d.n_col > 0 {
        if border {
            o.push(sep);
        }
        o.extend(core::iter::repeat_n(
            b'-',
            (d.a[0].w + d.n_margin).max(0) as usize,
        ));
        for c in &d.a[1..d.n_col] {
            o.push(sep);
            o.extend(core::iter::repeat_n(
                b'-',
                (c.w + d.n_margin).max(0) as usize,
            ));
        }
        if border {
            o.push(sep);
        }
    }
    o.push(b'\n');
}

/// `qrfColumnSeparator`.
fn column_separator(o: &mut Vec<u8>, d: &ColData, col_sep: &[u8], row_sep: &[u8]) {
    for j in 0..d.n_col {
        o.extend(core::iter::repeat_n(b'-', d.a[j].w.max(0) as usize));
        if j < d.n_col - 1 {
            o.extend_from_slice(col_sep);
        } else {
            rtrim(o);
            o.extend_from_slice(row_sep);
        }
    }
}

/// `qrfRTrim`.
fn rtrim(o: &mut Vec<u8>) {
    while o.last() == Some(&b' ') {
        o.pop();
    }
}

/// `qrfWidthPrint`: `z` padded to `w` display columns (right-justified when
/// `w` is negative), truncated if wider.
pub fn width_print(o: &mut Vec<u8>, w: i32, z: &[u8]) {
    let w = w.clamp(-10_000_000, 10_000_000);
    let aw = w.abs();
    let mut i = 0usize;
    let mut n = 0;
    loop {
        let c = at(z, i);
        if c == 0 {
            break;
        }
        if c & 0xc0 == 0xc0 {
            let (len, u) = decode_utf8(z, i);
            let x = wcwidth(u);
            if x + n > aw {
                break;
            }
            i += len;
            n += x;
        } else if c == 0x1b && is_vt100(z, i) > 0 {
            i += is_vt100(z, i);
        } else if c < 0x20 {
            i += 1;
        } else if n >= aw {
            break;
        } else {
            n += 1;
            i += 1;
        }
    }
    let i = i.min(z.len());
    if n >= aw {
        o.extend_from_slice(&z[..i]);
    } else if w < 0 {
        o.extend(core::iter::repeat_n(b' ', (aw - n) as usize));
        o.extend_from_slice(&z[..i]);
    } else {
        o.extend_from_slice(&z[..i]);
        o.extend(core::iter::repeat_n(b' ', (aw - n) as usize));
    }
}

/// `qrfWrapLine`: returns `(bytes on this line, its display width, offset of
/// the next line)`.
fn wrap_line(z: &[u8], w: i32, b_wrap: bool) -> (usize, i32, usize) {
    if at(z, 0) == 0 {
        return (0, 0, 0);
    }
    let mut n = 0i32;
    let mut i = 0usize;
    let mut c;
    loop {
        c = at(z, i);
        if c >= 0xc0 {
            let (len, u) = decode_utf8(z, i);
            let wcw = wcwidth(u);
            if wcw + n > w {
                break;
            }
            i += len;
            n += wcw;
            if n > w {
                break;
            }
            continue;
        }
        if c >= b' ' {
            if n == w {
                break;
            }
            n += 1;
            i += 1;
            continue;
        }
        if c == 0 || c == b'\n' {
            break;
        }
        if c == b'\r' && at(z, i + 1) == b'\n' {
            i += 1;
            c = at(z, i);
            break;
        }
        if c == b'\t' {
            let wcw = 8 - (n & 7);
            if n + wcw > w {
                break;
            }
            n += wcw;
            i += 1;
            continue;
        }
        let k = if c == 0x1b { is_vt100(z, i) } else { 0 };
        if k > 0 {
            i += k;
        } else if n == w {
            break;
        } else {
            n += 1;
            i += 1;
        }
    }
    if c == 0 {
        return (i, n, i);
    }
    if c == b'\n' {
        return (i, n, i + 1);
    }
    if b_wrap && at(z, i) != 0 && !is_space(at(z, i)) && is_alnum(c) == is_alnum(at(z, i)) {
        let half = (i / 2) as isize;
        let mut k = i as isize - 1;
        while k >= half {
            if is_space(at(z, k as usize)) {
                break;
            }
            k -= 1;
        }
        if k < half && half > 0 {
            k = i as isize;
            while k >= half {
                let ku = k as usize;
                if is_alnum(at(z, ku - 1)) != is_alnum(at(z, ku)) && (at(z, ku) & 0xc0) != 0x80 {
                    break;
                }
                k -= 1;
            }
        }
        if k >= half {
            i = k as usize;
            n = display_width(&z[..i.min(z.len())]).0;
        }
    }
    let n_this = i;
    while matches!(at(z, i), b' ' | b'\t' | b'\r') {
        i += 1;
    }
    (n_this, n, i)
}

/// `qrfAppendWithTabs`: append `z`, expanding tabs and showing other control
/// characters as Unicode Control Pictures.
fn append_with_tabs(o: &mut Vec<u8>, z: &[u8]) {
    let mut col: u32 = 0;
    let mut i = 0usize;
    while i < z.len() {
        let c = z[i];
        if c < b' ' {
            let k = if c == 0x1b { is_vt100(z, i) } else { 0 };
            if k > 0 {
                o.extend_from_slice(&z[i..(i + k).min(z.len())]);
                i += k;
            } else if c == b'\t' {
                let k = 8 - (col & 7);
                o.extend(core::iter::repeat_n(b' ', k as usize));
                col += k;
                i += 1;
            } else if c == b'\r' && i + 1 == z.len() {
                i += 1;
            } else {
                col += 1;
                o.extend_from_slice(&[0xe2, 0x90, 0x80 + c]);
                i += 1;
            }
        } else if c & 0x80 == 0 {
            o.push(c);
            i += 1;
            col += 1;
        } else {
            let (len, u) = decode_utf8(z, i);
            o.extend_from_slice(&z[i..(i + len).min(z.len())]);
            i += len;
            col += wcwidth(u) as u32;
        }
    }
}

/// `qrfPrintAligned`.
fn print_aligned(o: &mut Vec<u8>, e: u8, num: bool, z: &[u8], n_ws: i32) {
    let mut align = e & ALIGN_HMASK;
    if align == AUTO && num {
        align = ALIGN_RIGHT;
    }
    let n_ws = n_ws.max(0) as usize;
    if align == ALIGN_CENTER {
        o.extend(core::iter::repeat_n(b' ', n_ws / 2));
        append_with_tabs(o, z);
        o.extend(core::iter::repeat_n(b' ', n_ws - n_ws / 2));
    } else if align == ALIGN_RIGHT {
        o.extend(core::iter::repeat_n(b' ', n_ws));
        append_with_tabs(o, z);
    } else {
        append_with_tabs(o, z);
        o.extend(core::iter::repeat_n(b' ', n_ws));
    }
}

/// SQLite's 147 SQL keywords (`sqlite3_keyword_name` order).
pub const KEYWORDS: [&str; 147] = [
    "REINDEX",
    "INDEXED",
    "INDEX",
    "DESC",
    "ESCAPE",
    "EACH",
    "CHECK",
    "KEY",
    "BEFORE",
    "FOREIGN",
    "FOR",
    "IGNORE",
    "REGEXP",
    "EXPLAIN",
    "INSTEAD",
    "ADD",
    "DATABASE",
    "AS",
    "SELECT",
    "TABLE",
    "LEFT",
    "THEN",
    "END",
    "DEFERRABLE",
    "ELSE",
    "EXCLUDE",
    "DELETE",
    "TEMPORARY",
    "TEMP",
    "OR",
    "ISNULL",
    "NULLS",
    "SAVEPOINT",
    "INTERSECT",
    "TIES",
    "NOTNULL",
    "NOT",
    "NO",
    "NULL",
    "LIKE",
    "EXCEPT",
    "TRANSACTION",
    "ACTION",
    "ON",
    "NATURAL",
    "ALTER",
    "RAISE",
    "EXCLUSIVE",
    "EXISTS",
    "CONSTRAINT",
    "INTO",
    "OFFSET",
    "OF",
    "SET",
    "TRIGGER",
    "RANGE",
    "GENERATED",
    "DETACH",
    "HAVING",
    "GLOB",
    "BEGIN",
    "INNER",
    "REFERENCES",
    "UNIQUE",
    "QUERY",
    "WITHOUT",
    "WITH",
    "OUTER",
    "RELEASE",
    "ATTACH",
    "BETWEEN",
    "NOTHING",
    "GROUPS",
    "GROUP",
    "CASCADE",
    "ASC",
    "DEFAULT",
    "CASE",
    "COLLATE",
    "CREATE",
    "CURRENT_DATE",
    "IMMEDIATE",
    "JOIN",
    "INSERT",
    "MATCH",
    "PLAN",
    "ANALYZE",
    "PRAGMA",
    "MATERIALIZED",
    "DEFERRED",
    "DISTINCT",
    "IS",
    "UPDATE",
    "VALUES",
    "VIRTUAL",
    "ALWAYS",
    "WHEN",
    "WHERE",
    "RECURSIVE",
    "ABORT",
    "AFTER",
    "RENAME",
    "AND",
    "DROP",
    "PARTITION",
    "AUTOINCREMENT",
    "TO",
    "IN",
    "CAST",
    "COLUMN",
    "COMMIT",
    "CONFLICT",
    "CROSS",
    "CURRENT_TIMESTAMP",
    "CURRENT_TIME",
    "CURRENT",
    "PRECEDING",
    "FAIL",
    "LAST",
    "FILTER",
    "REPLACE",
    "FIRST",
    "FOLLOWING",
    "FROM",
    "FULL",
    "LIMIT",
    "IF",
    "ORDER",
    "RESTRICT",
    "OTHERS",
    "OVER",
    "RETURNING",
    "RIGHT",
    "ROLLBACK",
    "ROWS",
    "ROW",
    "UNBOUNDED",
    "UNION",
    "USING",
    "VACUUM",
    "VIEW",
    "WINDOW",
    "DO",
    "BY",
    "INITIALLY",
    "ALL",
    "PRIMARY",
];

/// `sqlite3_keyword_check`: case-insensitive keyword test.
pub fn is_keyword(name: &str) -> bool {
    KEYWORDS.iter().any(|k| k.eq_ignore_ascii_case(name))
}

/// `qrfApproxInt64`: `n` with three significant digits and a K/M/G/T/P/E
/// suffix once it reaches 10000.
fn approx_int64(out: &mut Vec<u8>, mut n: i64) {
    const SUFFIX: [u8; 6] = *b"KMGTPE";
    if n < 0 {
        n = if n == i64::MIN { i64::MAX } else { -n };
        out.push(b'-');
    }
    if n < 10000 {
        out.extend_from_slice(format!("{n:4} ").as_bytes());
        return;
    }
    if n >= 9_223_372_036_854_775_800 {
        out.extend_from_slice(format!("{:.2}E", 1e-18 * n as f64).as_bytes());
        return;
    }
    for i in 1..=18usize {
        n = (n + 5) / 10;
        if n < 10000 {
            let v = n as i32;
            let s = match i % 3 {
                0 => format!("{}.{:02}", v / 1000, (v % 1000) / 10),
                1 => format!("{:2}.{}", v / 100, (v % 100) / 10),
                _ => format!("{:4}", v / 10),
            };
            out.extend_from_slice(s.as_bytes());
            out.push(SUFFIX[i / 3]);
            break;
        }
    }
}

/// `qrfStatsHeight`: the depth of entry `i` in the plan tree (1 for a
/// top-level line).
fn stats_height(e: &[graphitesql::ScanStatusEntry], i: usize) -> usize {
    let mut i_pid = e[i].select_id;
    let mut ret = 1;
    while i_pid != 0 {
        let before = i_pid;
        for x in e {
            if x.select_id == i_pid {
                i_pid = x.parent_id;
            }
        }
        ret += 1;
        // (SQLite would spin on an id no entry has.)
        if i_pid == before || ret > e.len() + 1 {
            break;
        }
    }
    ret
}

/// `qrfExplain`: the indented bytecode listing of `rows` (columns `cols`,
/// of which the first `n_col` are shown), into `out`; returns the number
/// of rows. The first four columns are `addr`, `opcode`, `p1` and `p2`.
/// With `vm` the rows are those of the `bytecode()` query of
/// `qrfScanStatusVm` (`addr` .. `comment`, `nexec`, `cycles`), shown in
/// its `QRF_STYLE_StatsVm` column order.
fn explain_listing(
    out: &mut Vec<u8>,
    cols: &[&str],
    rows: &[Vec<Value>],
    n_col: usize,
    vm: bool,
) -> usize {
    let mut ai_indent: Vec<i32> = Vec::new();
    let mut ab_yield: Vec<bool> = Vec::new();
    const NEXT: &[&str] = &["Next", "Prev", "VPrev", "VNext", "SorterNext", "Return"];
    const YIELD: &[&str] = &["Yield", "SeekLT", "SeekGT", "RowSetRead", "Rewind"];
    for (i_op, row) in rows.iter().enumerate() {
        let i_addr = int_of(row.first());
        let op = row.get(1).and_then(value_text).unwrap_or_default();
        let op = String::from_utf8_lossy(&op).into_owned();
        let p1 = int_of(row.get(2));
        let p2 = int_of(row.get(3));
        let p2op = p2 + (i_op as i64 - i_addr);
        ab_yield.push(YIELD.contains(&op.as_str()));
        ai_indent.push(0);
        // (A forward Next, as in a window frame loop, indents nothing.)
        if NEXT.contains(&op.as_str()) && p2op > 0 && (p2op as usize) < i_op {
            for x in &mut ai_indent[p2op as usize..i_op] {
                *x += 2;
            }
        }
        if op == "Goto" && p2op < i_op as i64 && p2op >= 0 && (ab_yield[p2op as usize] || p1 != 0) {
            for x in &mut ai_indent[p2op as usize..i_op] {
                *x += 2;
            }
        }
    }
    const EXPLAIN_WIDTH: [i32; 8] = [4, 13, 4, 4, 4, 13, 2, 13];
    const EXPLAIN_MAP: [usize; 8] = [0, 1, 2, 3, 4, 5, 6, 7];
    const SCAN_EXP_WIDTH: [i32; 10] = [4, 15, 6, 13, 4, 4, 4, 13, 2, 13];
    const SCAN_EXP_MAP: [usize; 10] = [0, 9, 8, 1, 2, 3, 4, 5, 6, 7];
    let (widths, map, i_indent): (&[i32], &[usize], usize) = if vm {
        (&SCAN_EXP_WIDTH, &SCAN_EXP_MAP, 3)
    } else {
        (&EXPLAIN_WIDTH, &EXPLAIN_MAP, 1)
    };
    let n_arg = n_col.min(widths.len());
    for (i_op, row) in rows.iter().enumerate() {
        if i_op == 0 {
            for (i, w) in widths.iter().enumerate().take(n_arg) {
                let name = cols.get(map[i]).copied().unwrap_or("");
                width_print(out, *w, name.as_bytes());
                out.extend_from_slice(if i == n_arg - 1 { b"\n" } else { b"  " });
            }
            for (i, w) in widths.iter().enumerate().take(n_arg) {
                out.extend(core::iter::repeat_n(b'-', *w as usize));
                out.extend_from_slice(if i == n_arg - 1 { b"\n" } else { b"  " });
            }
        }
        for (i, &w0) in widths.iter().enumerate().take(n_arg) {
            let mut sep: &[u8] = b"  ";
            let mut w = w0;
            let val = row.get(map[i]).and_then(value_text).unwrap_or_default();
            let val = cstr(&val).to_vec();
            if i == n_arg - 1 {
                w = 0;
            }
            let len = wcswidth(&val);
            if len > w {
                w = len;
                sep = b" ";
            }
            if i == i_indent && i_op < ai_indent.len() {
                out.extend(core::iter::repeat_n(b' ', ai_indent[i_op] as usize));
            }
            width_print(out, w, &val);
            if i == n_arg - 1 {
                out.push(b'\n');
            } else {
                out.extend_from_slice(sep);
            }
        }
    }
    rows.len()
}

/// `.scanstats vm` (`qrfScanStatusVm`): the bytecode listing of the
/// statement that just ran, `explain` being its `EXPLAIN` rows (`addr`,
/// `opcode`, `p1` .. `p5`, `comment`), with the run count (`nexec`) and the
/// cycles of each instruction from `report`. graphitesql's cycles are run
/// counts (see [`graphitesql::ScanStatusReport::n_exec`]), so the cycles
/// column shows the run count and its share of the total.
pub fn scan_stats_vm(report: &graphitesql::ScanStatusReport, explain: &[Vec<Value>]) -> Vec<u8> {
    // The run counts follow the listing: the top-level program's, then
    // each trigger sub-program's (whose addresses start again at 0).
    let n_exec = |i: usize| -> i64 { report.n_exec.get(i).map_or(0, |&n| n as i64) };
    // `sum(ncycle) OVER ()`: over the listed instructions.
    let total: i64 = (0..explain.len()).map(n_exec).sum();
    // OP_Init counts the program's runs in its P1 (`pOp->p1++`); each
    // sub-program starts with its own.
    let init_p1 = |i: usize| {
        explain
            .get(i)
            .filter(|r| r.get(1).and_then(value_text).is_some_and(|o| o == b"Init"))
            .map(|r| int_of(r.get(2)) + n_exec(i))
    };
    // The first row of the program each row belongs to.
    let mut start = 0;
    let prog_start: Vec<usize> = explain
        .iter()
        .enumerate()
        .map(|(i, r)| {
            if int_of(r.first()) == 0 {
                start = i;
            }
            start
        })
        .collect();
    let rows: Vec<Vec<Value>> = explain
        .iter()
        .enumerate()
        .map(|(i, r)| {
            let n = n_exec(i);
            let mut row: Vec<Value> = r.iter().take(8).cloned().collect();
            row.resize(8, Value::Null);
            // The instructions that rewrite themselves when they run.
            let op = row[1].clone();
            let op = value_text(&op).unwrap_or_default();
            match op.as_slice() {
                b"Init" if prog_start[i] == i => {
                    if let Some(p1) = init_p1(i) {
                        row[2] = Value::Integer(p1);
                    }
                }
                // OP_Once remembers the run it fired in (`aOp[0].p1` of its
                // program).
                b"Once" if n > 0 => {
                    if let Some(p1) = init_p1(prog_start[i]) {
                        row[2] = Value::Integer(p1);
                    }
                }
                // OP_AggStep becomes OP_AggStep1 once its context is made.
                b"AggStep" if n > 0 => row[1] = Value::Text(String::from("AggStep1").into()),
                // OP_String8 becomes OP_String, P1 the length of P4.
                b"String8" if n > 0 => {
                    let len = row.get(5).and_then(value_text).map_or(0, |t| t.len());
                    row[1] = Value::Text(String::from("String").into());
                    row[2] = Value::Integer(len as i64);
                    let comment = row.get(7).and_then(value_text).unwrap_or_default();
                    let comment = String::from_utf8_lossy(&comment);
                    row[7] = Value::Text(format!("{comment} (len={len})").into());
                }
                _ => {}
            }
            row.push(Value::Integer(n));
            // format('% 6s (%.2f%%)', <ncycle, abbreviated>, <share>)
            let fig = if n < 100_000 {
                format!("{n} ")
            } else if n < 100_000_000 {
                format!("{}K", n / 1_000)
            } else if n < 100_000_000_000 {
                format!("{}M", n / 1_000_000)
            } else {
                format!("{}G", n / 1_000_000_000)
            };
            let pct = if total > 0 {
                n as f64 * 100.0 / total as f64
            } else {
                0.0
            };
            row.push(Value::Text(format!("{fig:>6} ({pct:.2}%)").into()));
            row
        })
        .collect();
    const COLS: [&str; 10] = [
        "addr", "opcode", "p1", "p2", "p3", "p4", "p5", "comment", "nexec", "cycles",
    ];
    let mut out = Vec::new();
    explain_listing(&mut out, &COLS, &rows, COLS.len(), true);
    out
}

/// `.scanstats on|est`: `qrfEqpStats` then `qrfEqpRender` of the
/// `QRF_STYLE_Stats` / `QRF_STYLE_StatsEst` styles, for the scan status
/// of the statement that just ran.
pub fn scan_stats(report: &graphitesql::ScanStatusReport, est: bool) -> Vec<u8> {
    let e = &report.entries;
    let mut n_width = 0usize;
    for i in 0..e.len() {
        let n = e[i].explain.as_deref().map_or(0, str::len) + stats_height(e, i) * 3;
        n_width = n_width.max(n);
    }
    n_width += 2;
    let n_total = report.total_cycles;
    let mut rows: Vec<(i64, i64, Vec<u8>)> = Vec::new();
    let mut prev_pid = -1;
    let mut r_est_cum = 1.0f64;
    for (i, x) in e.iter().enumerate() {
        if x.parent_id != prev_pid {
            prev_pid = x.parent_id;
            r_est_cum = 1.0;
        }
        let r_est = x.est;
        r_est_cum *= r_est;
        let (id, pid) = (i64::from(x.select_id), i64::from(x.parent_id));
        if x.n_cycle >= 0 || x.n_loop >= 0 || x.n_visit >= 0 {
            let mut stats = Vec::new();
            let mut n_sp = 0;
            if x.n_cycle >= 0 && n_total > 0 {
                approx_int64(&mut stats, x.n_cycle);
                let pct = (100.0 * x.n_cycle as f64 + n_total as f64 / 2.0) / n_total as f64;
                // `%3.0f`: printf rounds half away from zero.
                stats.extend_from_slice(format!(" {:3}%", (pct + 0.5).floor() as i64).as_bytes());
                n_sp = 2;
            }
            if x.n_loop >= 0 {
                stats.resize(stats.len() + n_sp, b' ');
                approx_int64(&mut stats, x.n_loop);
                n_sp = 2;
                if est {
                    stats.extend_from_slice(b"  ");
                    approx_int64(&mut stats, (r_est_cum / r_est) as i64);
                }
            }
            if x.n_visit >= 0 {
                stats.resize(stats.len() + n_sp, b' ');
                approx_int64(&mut stats, x.n_visit);
                if est {
                    stats.extend_from_slice(b"  ");
                    approx_int64(&mut stats, r_est_cum as i64);
                }
            }
            let w = n_width.saturating_sub(stats_height(e, i) * 3);
            let mut line = format!("{:<w$} ", x.explain.as_deref().unwrap_or("")).into_bytes();
            line.extend_from_slice(&stats);
            rows.push((id, pid, line));
        } else if let Some(z) = &x.explain {
            rows.push((id, pid, z.as_bytes().to_vec()));
        }
    }
    // qrfEqpRender(p, nCycle)
    let mut out = Vec::new();
    if rows.is_empty() {
        return out;
    }
    if rows[0].2.first() == Some(&b'-') {
        if rows.len() == 1 {
            return out;
        }
        let first = rows.remove(0);
        out.extend_from_slice(&first.2[3.min(first.2.len())..]);
        out.push(b'\n');
    } else if n_total > 0 {
        let n_sp = n_width - 2;
        let pad = |out: &mut Vec<u8>, n: usize| out.resize(out.len() + n, b' ');
        pad(&mut out, n_sp);
        if est {
            out.extend_from_slice(b"Cycles      Loops  (est)  Rows   (est)\n");
            pad(&mut out, n_sp);
            out.extend_from_slice(b"----------  ------------  ------------\n");
        } else {
            out.extend_from_slice(b"Cycles      Loops  Rows \n");
            pad(&mut out, n_sp);
            out.extend_from_slice(b"----------  -----  -----\n");
        }
        out.extend_from_slice(b"QUERY PLAN");
        pad(&mut out, n_sp.saturating_sub(10));
        approx_int64(&mut out, n_total);
        out.extend_from_slice(b" 100%\n");
    } else {
        out.extend_from_slice(b"QUERY PLAN\n");
    }
    let mut prefix = Vec::new();
    eqp_render_level(&rows, 0, &mut prefix, &mut out);
    out
}
