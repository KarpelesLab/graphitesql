//! json.c's JSONB machinery, behind the JSON SQL functions: the text to
//! JSONB translation (`jsonTranslateTextToBlob` / `jsonConvertTextToBlob`),
//! the renderings back to text (`jsonTranslateBlobToText`, pretty
//! printing), path lookups (`jsonLookupStep`), node returns
//! (`jsonReturnFromBlob`) and the in-place editors.
//!
//! As in SQLite, a document argument is turned into JSONB once
//! (`jsonParseFuncArg`: a blob `jsonArgIsJsonb` takes is used as is, any
//! other value's text is converted) and every function works on those
//! bytes. A blob that is JSONB to `jsonArgIsJsonb` but not well formed is
//! walked the same way, node by node, each walk lenient in its own way —
//! a header whose payload is not what its type says is often copied
//! through as is, and only some damage is reported as `malformed JSON`.

use super::json::{
    JSON_MAX_DEPTH, JSONB_ARRAY, JSONB_FALSE, JSONB_FLOAT, JSONB_FLOAT5, JSONB_INT, JSONB_INT5,
    JSONB_NULL, JSONB_OBJECT, JSONB_TEXT, JSONB_TEXT5, JSONB_TEXTJ, JSONB_TEXTRAW, JSONB_TRUE,
    JSONB_TYPE_NAME, jsonb_arg_is_jsonb, jsonb_payload_size,
};
use crate::error::{Error, Result};
use crate::value::Value;
use alloc::borrow::Cow;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

fn malformed() -> Error {
    Error::Error("malformed JSON".into())
}

fn text_value(b: Vec<u8>) -> Value {
    Value::Text(crate::value::Text::from_bytes(b))
}

// ---------------------------------------------------------------------
// JsonString
// ---------------------------------------------------------------------

/// A `JsonString` under construction, with its `eErr` bits.
#[derive(Debug, Default)]
pub(crate) struct JsonOut {
    pub(crate) buf: Vec<u8>,
    /// `JSTRING_MALFORMED`.
    pub(crate) malformed: bool,
    /// `JSTRING_TOODEEP`.
    pub(crate) too_deep: bool,
    /// `JSTRING_ERR`: an error already raised (the result is that error).
    pub(crate) err: Option<Error>,
}

impl JsonOut {
    /// An empty string with room for `n` bytes (json.c's `JsonString`
    /// starts in its 100-byte `zSpace[]`).
    pub(crate) fn with_capacity(n: usize) -> Self {
        JsonOut {
            buf: Vec::with_capacity(n),
            ..JsonOut::default()
        }
    }

    /// The text of the JSONB element `b[i]` will need about this many
    /// bytes: its size, plus some for the quotes and separators of a
    /// container's elements.
    fn capacity_for(b: &[u8], i: usize) -> usize {
        let (n, sz) = header(b, i);
        let total = n + sz;
        (total + total / 2 + 8).min(b.len() * 2 + 8)
    }

    fn has_err(&self) -> bool {
        self.malformed || self.too_deep || self.err.is_some()
    }

    /// `jsonReturnString`'s verdict: the text, or the error it reports.
    pub(crate) fn finish(self) -> Result<Vec<u8>> {
        if let Some(e) = self.err {
            Err(e)
        } else if self.too_deep {
            Err(Error::Error("JSON nested too deep".into()))
        } else if self.malformed {
            Err(malformed())
        } else {
            Ok(self.buf)
        }
    }

    /// `jsonStringTrimOneChar`.
    fn trim_one(&mut self) {
        self.buf.pop();
    }

    /// `jsonAppendSeparator`.
    pub(crate) fn separator(&mut self) {
        if let Some(&c) = self.buf.last()
            && c != b'['
            && c != b'{'
        {
            self.buf.push(b',');
        }
    }
}

/// `jsonIsOk[]`: a byte a string scan steps over.
static IS_OK: [bool; 256] = {
    let mut t = [false; 256];
    let mut c = 0x20;
    while c < 256 {
        t[c] = c != b'"' as usize && c != b'\'' as usize && c != b'\\' as usize;
        c += 1;
    }
    t
};

/// `jsonIsOk[c]`.
#[inline(always)]
fn is_ok(c: u8) -> bool {
    IS_OK[c as usize]
}

/// `jsonAppendControlChar`.
fn append_control_char(out: &mut Vec<u8>, c: u8) {
    let special = match c {
        0x08 => b'b',
        0x09 => b't',
        0x0a => b'n',
        0x0c => b'f',
        0x0d => b'r',
        _ => 0,
    };
    if special != 0 {
        out.extend_from_slice(&[b'\\', special]);
    } else {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        out.extend_from_slice(b"\\u00");
        out.push(HEX[(c >> 4) as usize]);
        out.push(HEX[(c & 0xf) as usize]);
    }
}

/// `jsonAppendString`: `z` as a JSON string literal.
pub(crate) fn append_string(out: &mut Vec<u8>, z: &[u8]) {
    out.push(b'"');
    for &c in z {
        if is_ok(c) || c == b'\'' {
            out.push(c);
        } else if c == b'"' || c == b'\\' {
            out.extend_from_slice(&[b'\\', c]);
        } else {
            append_control_char(out, c);
        }
    }
    out.push(b'"');
}

// ---------------------------------------------------------------------
// Blob to text
// ---------------------------------------------------------------------

/// `jsonConvertInteger`: a JSONB integer payload as an i64 (`Ok(Ok)`), a
/// double when too big (`Ok(Err)`), or a syntax error (`Err`).
fn convert_integer(z: &[u8]) -> core::result::Result<core::result::Result<i64, f64>, ()> {
    let sz = z.len();
    if sz == 0 {
        return Err(());
    }
    let mut k = 0;
    let mut neg = false;
    if z[0] == b'-' {
        neg = true;
        k = 1;
    } else if z[0] == b'+' {
        k = 1;
    }
    let mut u: u64 = 0;
    let mut overflow = 1.0f64;
    if k + 2 < sz && z[k] == b'0' && (z[k + 1] == b'x' || z[k + 1] == b'X') {
        k += 2;
        loop {
            let c = z[k];
            let Some(d) = (c as char).to_digit(16) else {
                return Err(());
            };
            if u >> 60 != 0 {
                overflow *= 16.0;
            } else {
                u = u * 16 + u64::from(d);
            }
            k += 1;
            if k >= sz {
                break;
            }
        }
    } else if k >= sz {
        return Err(());
    } else {
        loop {
            let c = z[k];
            if !c.is_ascii_digit() {
                return Err(());
            }
            if u >> 60 != 0 {
                overflow *= 10.0;
            } else {
                u = u * 10 + u64::from(c - b'0');
            }
            k += 1;
            if k >= sz {
                break;
            }
        }
    }
    if overflow > 1.0 || (u > 0x7fff_ffff_ffff_ffff && (!neg || u > 0x8000_0000_0000_0000)) {
        let r = overflow * u as f64;
        Ok(Err(if neg { -r } else { r }))
    } else {
        let i = u as i64;
        Ok(Ok(if neg && u != 0x8000_0000_0000_0000 {
            i.wrapping_neg()
        } else {
            i
        }))
    }
}

/// `%!0.17g`.
fn push_real(out: &mut Vec<u8>, r: f64) {
    out.extend_from_slice(crate::util::fpdecode::quote_real(r).as_bytes());
}

/// `jsonTranslateBlobToText`: append the JSON text of the element at
/// `b[i]` to `out`; the index just past it.
pub(crate) fn translate_to_text(b: &[u8], i: usize, out: &mut JsonOut, depth: &mut usize) -> usize {
    let (n, sz) = jsonb_payload_size(b, i);
    if n == 0 {
        out.malformed = true;
        return b.len() + 1;
    }
    let payload = &b[i + n..i + n + sz];
    match b[i] & 0x0f {
        JSONB_NULL => {
            out.buf.extend_from_slice(b"null");
            return i + 1;
        }
        JSONB_TRUE => {
            out.buf.extend_from_slice(b"true");
            return i + 1;
        }
        JSONB_FALSE => {
            out.buf.extend_from_slice(b"false");
            return i + 1;
        }
        JSONB_INT | JSONB_FLOAT => {
            if sz == 0 {
                out.malformed = true;
            } else {
                out.buf.extend_from_slice(payload);
            }
        }
        JSONB_INT5 => match convert_integer(payload) {
            Ok(Ok(v)) => out.buf.extend_from_slice(alloc::format!("{v}").as_bytes()),
            Ok(Err(r)) => push_real(&mut out.buf, r),
            Err(()) => out.malformed = true,
        },
        JSONB_FLOAT5 => 'f: {
            if sz == 0 {
                out.malformed = true;
                break 'f;
            }
            let mut k = 0;
            if payload[0] == b'-' {
                out.buf.push(b'-');
                if sz <= 1 {
                    out.malformed = true;
                    break 'f;
                }
                k = 1;
            }
            if payload[k] == b'.' {
                out.buf.push(b'0');
            }
            while k < sz {
                out.buf.push(payload[k]);
                if payload[k] == b'.' && (k + 1 == sz || !payload[k + 1].is_ascii_digit()) {
                    out.buf.push(b'0');
                }
                k += 1;
            }
        }
        JSONB_TEXT | JSONB_TEXTJ => {
            out.buf.push(b'"');
            out.buf.extend_from_slice(payload);
            out.buf.push(b'"');
        }
        JSONB_TEXT5 => translate_text5(payload, out),
        JSONB_TEXTRAW => append_string(&mut out.buf, payload),
        t @ (JSONB_ARRAY | JSONB_OBJECT) => {
            let object = t == JSONB_OBJECT;
            out.buf.push(if object { b'{' } else { b'[' });
            let mut j = i + n;
            let end = j + sz;
            *depth += 1;
            if *depth > JSON_MAX_DEPTH {
                out.too_deep = true;
            }
            let mut x = 0u32;
            while j < end && !out.has_err() {
                j = translate_to_text(b, j, out, depth);
                out.buf
                    .push(if !object || x & 1 != 0 { b',' } else { b':' });
                x += 1;
            }
            *depth -= 1;
            if (object && x & 1 != 0) || j > end {
                out.malformed = true;
            }
            if sz > 0 {
                out.trim_one();
            }
            out.buf.push(if object { b'}' } else { b']' });
        }
        _ => out.malformed = true,
    }
    i + n + sz
}

/// The `JSONB_TEXT5` case of [`translate_to_text`].
fn translate_text5(z: &[u8], out: &mut JsonOut) {
    let o = &mut out.buf;
    o.push(b'"');
    let mut z = z;
    while !z.is_empty() {
        let k = z
            .iter()
            .position(|&c| !(is_ok(c) || c == b'\''))
            .unwrap_or(z.len());
        if k > 0 {
            o.extend_from_slice(&z[..k]);
            if k >= z.len() {
                break;
            }
            z = &z[k..];
        }
        if z[0] == b'"' {
            o.extend_from_slice(b"\\\"");
            z = &z[1..];
            continue;
        }
        if z[0] <= 0x1f {
            append_control_char(o, z[0]);
            z = &z[1..];
            continue;
        }
        // (A backslash.)
        if z.len() < 2 {
            out.malformed = true;
            break;
        }
        let mut step = 2;
        match z[1] {
            b'\'' => o.push(b'\''),
            b'v' => o.extend_from_slice(b"\\u000b"),
            b'x' => {
                if z.len() < 4 {
                    out.malformed = true;
                    step = z.len();
                } else {
                    o.extend_from_slice(b"\\u00");
                    o.extend_from_slice(&z[2..4]);
                    step = 4;
                }
            }
            b'0' => o.extend_from_slice(b"\\u0000"),
            b'\r' => {
                if z.len() > 2 && z[2] == b'\n' {
                    step = 3;
                }
            }
            b'\n' => {}
            0xe2 => {
                if z.len() < 4 || z[2] != 0x80 || (z[3] != 0xa8 && z[3] != 0xa9) {
                    out.malformed = true;
                    step = z.len();
                } else {
                    step = 4;
                }
            }
            _ => o.extend_from_slice(&z[..2]),
        }
        z = &z[step.min(z.len())..];
    }
    out.buf.push(b'"');
}

/// The JSON text body (no quotes) of a `JSONB_TEXT5` payload.
pub(crate) fn text5_to_json(z: &[u8]) -> Vec<u8> {
    let mut o = JsonOut::default();
    translate_text5(z, &mut o);
    o.buf.pop();
    o.buf.remove(0);
    o.buf
}

/// The JSON text of a whole blob (`jsonReturnParse` /
/// `jsonReturnTextJsonFromBlob`), or the error it reports.
pub(crate) fn blob_text(b: &[u8]) -> Result<Vec<u8>> {
    let mut out = JsonOut::with_capacity(JsonOut::capacity_for(b, 0));
    translate_to_text(b, 0, &mut out, &mut 0);
    out.finish()
}

// ---------------------------------------------------------------------
// Escapes and labels
// ---------------------------------------------------------------------

/// `JSON_INVALID_CHAR`.
const JSON_INVALID_CHAR: u32 = 0x99999;

/// `jsonHexToInt` (no validation).
fn hex_to_int(h: u8) -> u32 {
    let h = u32::from(h) + 9 * (1 & (u32::from(h) >> 6));
    h & 0xf
}

fn hex_to_int4(z: &[u8]) -> u32 {
    (hex_to_int(z[0]) << 12) + (hex_to_int(z[1]) << 8) + (hex_to_int(z[2]) << 4) + hex_to_int(z[3])
}

/// `sqlite3Utf8ReadLimited`.
fn utf8_read_limited(z: &[u8]) -> (u32, usize) {
    let mut c = u32::from(z[0]);
    let mut i = 1;
    if c >= 0xc0 {
        c = match c {
            0xc0..=0xdf => c - 0xc0,
            0xe0..=0xef => c - 0xe0,
            0xf0..=0xf7 => c - 0xf0,
            0xf8..=0xfb => c - 0xf8,
            0xfc..=0xfd => c - 0xfc,
            _ => 0,
        };
        let n = z.len().min(4);
        while i < n && z[i] & 0xc0 == 0x80 {
            c = (c << 6) + u32::from(0x3f & z[i]);
            i += 1;
        }
    }
    (c, i)
}

/// `jsonBytesToBypass`.
fn bytes_to_bypass(z: &[u8]) -> usize {
    let n = z.len();
    let mut i = 0;
    while i + 1 < n {
        if z[i] != b'\\' {
            return i;
        }
        if z[i + 1] == b'\n' {
            i += 2;
            continue;
        }
        if z[i + 1] == b'\r' {
            i += if i + 2 < n && z[i + 2] == b'\n' { 3 } else { 2 };
            continue;
        }
        if z[i + 1] == 0xe2
            && i + 3 < n
            && z[i + 2] == 0x80
            && (z[i + 3] == 0xa8 || z[i + 3] == 0xa9)
        {
            i += 4;
            continue;
        }
        break;
    }
    i
}

/// `jsonUnescapeOneChar`: the character of the escape at the start of `z`
/// (a backslash) and the escape's length.
fn unescape_one_char(z: &[u8]) -> (u32, usize) {
    let n = z.len();
    if n < 2 {
        return (JSON_INVALID_CHAR, n);
    }
    match z[1] {
        b'u' => {
            if n < 6 {
                return (JSON_INVALID_CHAR, n);
            }
            let v = hex_to_int4(&z[2..6]);
            if v & 0xfc00 == 0xd800 && n >= 12 && z[6] == b'\\' && z[7] == b'u' {
                let lo = hex_to_int4(&z[8..12]);
                if lo & 0xfc00 == 0xdc00 {
                    return (((v & 0x3ff) << 10) + (lo & 0x3ff) + 0x10000, 12);
                }
            }
            (v, 6)
        }
        b'b' => (0x08, 2),
        b'f' => (0x0c, 2),
        b'n' => (0x0a, 2),
        b'r' => (0x0d, 2),
        b't' => (0x09, 2),
        b'v' => (0x0b, 2),
        b'0' => (
            if n > 2 && z[2].is_ascii_digit() {
                JSON_INVALID_CHAR
            } else {
                0
            },
            2,
        ),
        c @ (b'\'' | b'"' | b'/' | b'\\') => (u32::from(c), 2),
        b'x' => {
            if n < 4 {
                return (JSON_INVALID_CHAR, n);
            }
            ((hex_to_int(z[2]) << 4) | hex_to_int(z[3]), 4)
        }
        0xe2 | b'\r' | b'\n' => {
            let skip = bytes_to_bypass(z);
            if skip == 0 {
                (JSON_INVALID_CHAR, n)
            } else if skip == n {
                (0, n)
            } else if z[skip] == b'\\' {
                let (c, l) = unescape_one_char(&z[skip..]);
                (c, skip + l)
            } else {
                let (c, l) = utf8_read_limited(&z[skip..]);
                (c, skip + l)
            }
        }
        _ => (JSON_INVALID_CHAR, 2),
    }
}

/// One character of a label for [`label_compare`].
fn label_char(z: &mut &[u8], raw: bool) -> u32 {
    if z.is_empty() {
        return 0;
    }
    if raw || z[0] != b'\\' {
        let c = z[0];
        if c >= 0xc0 {
            let (c, sz) = utf8_read_limited(z);
            *z = &z[sz..];
            c
        } else {
            *z = &z[1..];
            u32::from(c)
        }
    } else {
        let (c, n) = unescape_one_char(z);
        *z = &z[n.min(z.len())..];
        c
    }
}

/// `jsonLabelCompare`.
fn label_compare(left: &[u8], raw_left: bool, right: &[u8], raw_right: bool) -> bool {
    if raw_left && raw_right {
        return left == right;
    }
    let (mut l, mut r) = (left, right);
    loop {
        let cl = label_char(&mut l, raw_left);
        let cr = label_char(&mut r, raw_right);
        if cl != cr {
            return false;
        }
        if cl == 0 {
            return true;
        }
    }
}

// ---------------------------------------------------------------------
// Path lookup
// ---------------------------------------------------------------------

/// The failures of `jsonLookupStep`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LookupErr {
    /// `JSON_LOOKUP_ERROR`: the blob is damaged on the way.
    Error,
    /// `JSON_LOOKUP_NOTFOUND`.
    NotFound,
    /// `JSON_LOOKUP_TOODEEP`.
    TooDeep,
    /// `JSON_LOOKUP_PATHERROR`.
    PathError,
}

/// What a successful lookup leaves in the `JsonParse`.
#[derive(Debug, Default, Clone, Copy)]
pub(crate) struct Lookup {
    /// `iLabel`: the label of the element found, if an object member.
    pub(crate) label: usize,
    /// `iArrayIdx`: the index of the last array element stepped into.
    pub(crate) array_idx: u32,
    depth: usize,
}

/// The byte at `k` of a C-string path (`0` past its end or at a NUL).
fn pat(path: &[u8], k: usize) -> u8 {
    path.get(k).copied().unwrap_or(0)
}

/// `jsonbArrayCount`.
fn array_count(b: &[u8], root: usize) -> u64 {
    let (mut n, mut sz) = jsonb_payload_size(b, root);
    let end = root + n + sz;
    let mut i = root + n;
    let mut k = 0;
    while n > 0 && i < end {
        (n, sz) = jsonb_payload_size(b, i);
        i += sz + n;
        k += 1;
    }
    k
}

/// `jsonLookupStep` (read only): the element `path` (the part after `$`)
/// names under `b[root]`.
pub(crate) fn lookup(
    b: &[u8],
    root: usize,
    path: &[u8],
    label: usize,
    st: &mut Lookup,
) -> core::result::Result<usize, LookupErr> {
    let path = match path.iter().position(|&c| c == 0) {
        Some(n) => &path[..n],
        None => path,
    };
    if path.is_empty() {
        st.label = label;
        return Ok(root);
    }
    let ty = |k: usize| b.get(k).map_or(0xff, |&c| c & 0x0f);
    if path[0] == b'.' {
        let p = &path[1..];
        let (key, raw_key, i);
        if pat(p, 0) == b'"' {
            let mut k = 1;
            while pat(p, k) != 0 && pat(p, k) != b'"' {
                if pat(p, k) == b'\\' && pat(p, k + 1) != 0 {
                    k += 1;
                }
                k += 1;
            }
            key = &p[1..k];
            if pat(p, k) == 0 {
                return Err(LookupErr::PathError);
            }
            i = k + 1;
            raw_key = !key.contains(&b'\\');
        } else {
            let mut k = 0;
            while pat(p, k) != 0 && pat(p, k) != b'.' && pat(p, k) != b'[' {
                k += 1;
            }
            if k == 0 {
                return Err(LookupErr::PathError);
            }
            key = &p[..k];
            i = k;
            raw_key = true;
        }
        if ty(root) != JSONB_OBJECT {
            return Err(LookupErr::NotFound);
        }
        let (n, sz) = jsonb_payload_size(b, root);
        let mut j = root + n;
        let end = j + sz;
        while j < end {
            let x = ty(j);
            if !(JSONB_TEXT..=JSONB_TEXTRAW).contains(&x) {
                return Err(LookupErr::Error);
            }
            let (n, sz) = jsonb_payload_size(b, j);
            if n == 0 {
                return Err(LookupErr::Error);
            }
            let k = j + n;
            if k + sz >= end {
                return Err(LookupErr::Error);
            }
            let raw_label = x == JSONB_TEXT || x == JSONB_TEXTRAW;
            if label_compare(key, raw_key, &b[k..k + sz], raw_label) {
                let v = k + sz;
                if ty(v) > JSONB_OBJECT {
                    return Err(LookupErr::Error);
                }
                let (n, sz) = jsonb_payload_size(b, v);
                if n == 0 || v + n + sz > end {
                    return Err(LookupErr::Error);
                }
                st.depth += 1;
                if st.depth >= JSON_MAX_DEPTH {
                    return Err(LookupErr::TooDeep);
                }
                let rc = lookup(b, v, &p[i..], j, st);
                st.depth -= 1;
                return rc;
            }
            j = k + sz;
            if ty(j) > JSONB_OBJECT {
                return Err(LookupErr::Error);
            }
            let (n, sz) = jsonb_payload_size(b, j);
            if n == 0 {
                return Err(LookupErr::Error);
            }
            j += n + sz;
        }
        if j > end {
            return Err(LookupErr::Error);
        }
    } else if path[0] == b'[' {
        if ty(root) != JSONB_ARRAY {
            return Err(LookupErr::NotFound);
        }
        let (n, sz) = jsonb_payload_size(b, root);
        let mut i = 1;
        let mut kk: u64 = 0;
        while pat(path, i).is_ascii_digit() {
            if kk < 0xffff_ffff {
                kk = kk * 10 + u64::from(pat(path, i) - b'0');
            }
            i += 1;
        }
        if i < 2 || pat(path, i) != b']' {
            if pat(path, 1) == b'#' {
                kk = array_count(b, root);
                i = 2;
                if pat(path, 2) == b'-' && pat(path, 3).is_ascii_digit() {
                    let mut nn: u64 = 0;
                    i = 3;
                    while pat(path, i).is_ascii_digit() {
                        if nn < 0xffff_ffff {
                            nn = nn * 10 + u64::from(pat(path, i) - b'0');
                        }
                        i += 1;
                    }
                    if nn > kk {
                        return Err(LookupErr::NotFound);
                    }
                    kk -= nn;
                }
                if pat(path, i) != b']' {
                    return Err(LookupErr::PathError);
                }
            } else {
                return Err(LookupErr::PathError);
            }
        }
        let elem = kk;
        let mut j = root + n;
        let end = j + sz;
        while j < end {
            if kk == 0 {
                st.depth += 1;
                if st.depth >= JSON_MAX_DEPTH {
                    return Err(LookupErr::TooDeep);
                }
                st.array_idx = elem as u32;
                let rc = lookup(b, j, &path[i + 1..], 0, st);
                st.depth -= 1;
                return rc;
            }
            kk -= 1;
            let (n, sz) = jsonb_payload_size(b, j);
            if n == 0 {
                return Err(LookupErr::Error);
            }
            j += n + sz;
        }
        if j > end {
            return Err(LookupErr::Error);
        }
    } else {
        return Err(LookupErr::PathError);
    }
    Err(LookupErr::NotFound)
}

/// `jsonBadPathError`'s message for a failed lookup of `path`.
pub(crate) fn lookup_error(e: LookupErr, path: &str) -> Error {
    Error::Error(match e {
        LookupErr::Error => String::from("malformed JSON"),
        LookupErr::TooDeep => String::from("JSON path too deep"),
        _ => alloc::format!("bad JSON path: {}", super::json::path_q(path)),
    })
}

// ---------------------------------------------------------------------
// Returning nodes
// ---------------------------------------------------------------------

/// `jsonReturnFromBlob`: the SQL value of the element at `b[i]`; `e_mode`
/// 2 returns containers as JSONB, otherwise as JSON text. The flag is
/// whether the value is a container.
pub(crate) fn return_from_blob(b: &[u8], i: usize, e_mode: u8) -> Result<Value> {
    let (n, sz) = jsonb_payload_size(b, i);
    return_from_node(b, i, n, sz, e_mode)
}

/// [`return_from_blob`] of the node at `b[i]` whose header is `n` bytes
/// and payload `sz` bytes.
#[inline]
fn return_from_node(b: &[u8], i: usize, n: usize, sz: usize, e_mode: u8) -> Result<Value> {
    if n == 0 {
        return Err(malformed());
    }
    let payload = &b[i + n..i + n + sz];
    match b[i] & 0x0f {
        JSONB_NULL | JSONB_TRUE | JSONB_FALSE if sz != 0 => Err(malformed()),
        JSONB_NULL => Ok(Value::Null),
        JSONB_TRUE => Ok(Value::Integer(1)),
        JSONB_FALSE => Ok(Value::Integer(0)),
        JSONB_INT | JSONB_INT5 => match convert_integer(payload) {
            Ok(Ok(v)) => Ok(Value::Integer(v)),
            Ok(Err(mut r)) => {
                let x = usize::from(payload[0] == b'-' || payload[0] == b'+');
                let hex = payload.get(x) == Some(&b'0')
                    && matches!(payload.get(x + 1), Some(b'x' | b'X'));
                if !hex {
                    // A decimal integer too big for 64 bits: CAST(x AS REAL).
                    r = atof_c(payload).0;
                }
                Ok(Value::Real(r))
            }
            Err(()) => Err(malformed()),
        },
        JSONB_FLOAT | JSONB_FLOAT5 => {
            if sz == 0 {
                return Err(malformed());
            }
            let (r, rc) = atof_c(payload);
            if rc <= 0 {
                return Err(malformed());
            }
            Ok(Value::Real(r))
        }
        JSONB_TEXT | JSONB_TEXTRAW => Ok(text_value(payload.to_vec())),
        JSONB_TEXT5 | JSONB_TEXTJ => Ok(text_value(unescape_text(payload))),
        JSONB_ARRAY | JSONB_OBJECT => {
            let node = &b[i..i + n + sz];
            if e_mode == 2 {
                Ok(Value::Blob(node.to_vec()))
            } else {
                Ok(text_value(blob_text(node)?))
            }
        }
        _ => Err(malformed()),
    }
}

/// [`return_from_blob`] into a register (the `sqlite3_result_*` calls of
/// `jsonReturnFromBlob` writing their `sqlite3_context`), reusing its
/// buffer: no intermediate value for the scalars and strings.
pub(crate) fn return_from_blob_into(
    b: &[u8],
    i: usize,
    e_mode: u8,
    out: &mut crate::vm::vdbe::mem::Mem,
) -> Result<()> {
    use crate::vm::vdbe::mem::{MEM_STR, MEM_TERM};
    let (n, sz) = jsonb_payload_size(b, i);
    if n == 0 {
        return Err(malformed());
    }
    let payload = &b[i + n..i + n + sz];
    match b[i] & 0x0f {
        JSONB_NULL | JSONB_TRUE | JSONB_FALSE if sz != 0 => return Err(malformed()),
        JSONB_NULL => out.set_null(),
        JSONB_TRUE => out.set_int(1),
        JSONB_FALSE => out.set_int(0),
        JSONB_INT | JSONB_INT5 => match convert_integer(payload) {
            Ok(Ok(v)) => out.set_int(v),
            _ => out.set_value(&return_from_node(b, i, n, sz, e_mode)?),
        },
        JSONB_FLOAT | JSONB_FLOAT5 if sz != 0 => {
            let (r, rc) = atof_c(payload);
            if rc <= 0 {
                return Err(malformed());
            }
            out.set_real(r);
        }
        JSONB_TEXT | JSONB_TEXTRAW => out.set_str(payload),
        JSONB_TEXT5 | JSONB_TEXTJ => {
            out.z.clear();
            unescape_text_into(payload, &mut out.z);
            out.flags = MEM_STR | MEM_TERM;
        }
        _ => out.set_value(&return_from_node(b, i, n, sz, e_mode)?),
    }
    Ok(())
}

/// The SQL text of a `JSONB_TEXTJ` / `JSONB_TEXT5` payload (the escapes
/// decoded as `jsonReturnFromBlob` does: an invalid one is dropped).
pub(crate) fn unescape_text(z: &[u8]) -> Vec<u8> {
    let mut o = Vec::with_capacity(z.len());
    unescape_text_into(z, &mut o);
    o
}

/// [`unescape_text`], appended to `o`.
pub(crate) fn unescape_text_into(z: &[u8], o: &mut Vec<u8>) {
    let sz = z.len();
    o.reserve(sz);
    let mut k = 0;
    while k < sz {
        let c = z[k];
        if c == b'\\' {
            let (v, esc) = unescape_one_char(&z[k..]);
            if v == 0 && k + esc == sz && matches!(z.get(k + 1), Some(b'\n' | b'\r' | 0xe2)) {
                // A JSON5 line continuation at the end of the string.
            } else if v <= 0x7f {
                o.push(v as u8);
            } else if v <= 0x7ff {
                o.push((0xc0 | (v >> 6)) as u8);
                o.push((0x80 | (v & 0x3f)) as u8);
            } else if v < 0x10000 {
                o.push((0xe0 | (v >> 12)) as u8);
                o.push((0x80 | ((v >> 6) & 0x3f)) as u8);
                o.push((0x80 | (v & 0x3f)) as u8);
            } else if v == JSON_INVALID_CHAR {
                // Silently ignore illegal unicode.
            } else {
                o.push((0xf0 | (v >> 18)) as u8);
                o.push((0x80 | ((v >> 12) & 0x3f)) as u8);
                o.push((0x80 | ((v >> 6) & 0x3f)) as u8);
                o.push((0x80 | (v & 0x3f)) as u8);
            }
            k += esc;
        } else {
            o.push(c);
            k += 1;
        }
    }
}

/// `sqlite3AtoF` of `sqlite3DbStrNDup(z)` (a C string): the value and
/// SQLite's return code (`> 0` for a well-formed number).
fn atof_c(z: &[u8]) -> (f64, i32) {
    let z = match z.iter().position(|&c| c == 0) {
        Some(n) => &z[..n],
        None => z,
    };
    let (r, rc) = crate::util::fpdecode::atof(z);
    (r, rc as i32)
}

/// `jsonbType[]` of the element at `b[i]`.
pub(crate) fn type_name(b: &[u8], i: usize) -> &'static str {
    JSONB_TYPE_NAME[(b[i] & 0x0f) as usize]
}

/// `jsonbArrayCount` of the element at `b[i]` when it is an array, else 0
/// (`json_array_length`).
pub(crate) fn array_length(b: &[u8], i: usize) -> i64 {
    if b[i] & 0x0f == JSONB_ARRAY {
        array_count(b, i) as i64
    } else {
        0
    }
}

// ---------------------------------------------------------------------
// Text to blob (`jsonReturnStringAsBlob` over text that may not parse)
// ---------------------------------------------------------------------

/// `jsonBlobAppendNode`, with an optional payload.
#[inline]
fn append_node(out: &mut Vec<u8>, ty: u8, sz: usize, payload: Option<&[u8]>) {
    if sz <= 11 {
        out.push(ty | ((sz as u8) << 4));
    } else if sz <= 0xff {
        out.extend_from_slice(&[ty | 0xc0, sz as u8]);
    } else if sz <= 0xffff {
        out.extend_from_slice(&[ty | 0xd0, (sz >> 8) as u8, sz as u8]);
    } else {
        out.extend_from_slice(&[
            ty | 0xe0,
            (sz >> 24) as u8,
            (sz >> 16) as u8,
            (sz >> 8) as u8,
            sz as u8,
        ]);
    }
    if let Some(p) = payload {
        out.extend_from_slice(p);
    }
}

/// `jsonBlobChangePayloadSize`: the change in the blob's length.
fn change_payload_size(out: &mut Vec<u8>, i: usize, sz: usize) -> i64 {
    let extra = match out[i] >> 4 {
        0..=11 => 0,
        12 => 1,
        13 => 2,
        14 => 4,
        _ => 8,
    };
    let needed = if sz <= 11 {
        0
    } else if sz <= 0xff {
        1
    } else if sz <= 0xffff {
        2
    } else {
        4
    };
    if needed > extra {
        for _ in 0..needed - extra {
            out.insert(i + 1, 0);
        }
    } else if extra > needed {
        out.drain(i + 1..i + 1 + (extra - needed));
    }
    let t = out[i] & 0x0f;
    match needed {
        0 => out[i] = t | ((sz as u8) << 4),
        1 => {
            out[i] = t | 0xc0;
            out[i + 1] = sz as u8;
        }
        2 => {
            out[i] = t | 0xd0;
            out[i + 1] = (sz >> 8) as u8;
            out[i + 2] = sz as u8;
        }
        _ => {
            out[i] = t | 0xe0;
            out[i + 1] = (sz >> 24) as u8;
            out[i + 2] = (sz >> 16) as u8;
            out[i + 3] = (sz >> 8) as u8;
            out[i + 4] = sz as u8;
        }
    }
    needed as i64 - extra as i64
}

/// `jsonIsspace`.
fn is_space(c: u8) -> bool {
    matches!(c, 0x09 | 0x0a | 0x0d | 0x20)
}

/// `sqlite3JsonId1`.
fn json_id1(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || c == b'$' || c >= 0x80
}

/// `sqlite3JsonId2`.
fn json_id2(c: u8) -> bool {
    json_id1(c) || c.is_ascii_digit()
}

/// `jsonIs4Hex`.
fn is_4hex(z: &[u8], k: usize) -> bool {
    (0..4).all(|d| z.get(k + d).is_some_and(u8::is_ascii_hexdigit))
}

/// The text-to-JSONB translation SQLite applies to the JSON text a
/// `jsonb_*` constructor built (`jsonTranslateTextToBlob`), keeping
/// whatever it appended before a syntax error.
struct TextToBlob<'a> {
    /// The text (read as NUL-terminated: [`at`](Self::at) is 0 past its
    /// end).
    z: &'a [u8],
    out: Vec<u8>,
    depth: usize,
    i_err: usize,
    /// `hasNonstd`: the text used a JSON5 extension.
    has_nonstd: bool,
}

impl TextToBlob<'_> {
    fn at(&self, i: usize) -> u8 {
        self.z.get(i).copied().unwrap_or(0)
    }

    /// `json5Whitespace`.
    fn ws5(&self, mut n: usize) -> usize {
        let start = n;
        loop {
            match self.at(n) {
                0x09 | 0x0a | 0x0b | 0x0c | 0x0d | 0x20 => n += 1,
                b'/' => {
                    if self.at(n + 1) == b'*' && self.at(n + 2) != 0 {
                        let mut j = n + 3;
                        loop {
                            if self.at(j) == b'/' && self.at(j - 1) == b'*' {
                                break;
                            }
                            if self.at(j) == 0 {
                                return n - start;
                            }
                            j += 1;
                        }
                        n = j + 1;
                    } else if self.at(n + 1) == b'/' {
                        let mut j = n + 2;
                        loop {
                            let c = self.at(j);
                            if c == 0 || c == b'\n' || c == b'\r' {
                                break;
                            }
                            if c == 0xe2
                                && self.at(j + 1) == 0x80
                                && matches!(self.at(j + 2), 0xa8 | 0xa9)
                            {
                                j += 2;
                                break;
                            }
                            j += 1;
                        }
                        n = j;
                        if self.at(n) != 0 {
                            n += 1;
                        }
                    } else {
                        return n - start;
                    }
                }
                0xc2 if self.at(n + 1) == 0xa0 => n += 2,
                0xe1 if self.at(n + 1) == 0x9a && self.at(n + 2) == 0x80 => n += 3,
                0xe2 => {
                    if self.at(n + 1) == 0x80 {
                        let c = self.at(n + 2);
                        if c >= 0x80 && (c <= 0x8a || c == 0xa8 || c == 0xa9 || c == 0xaf) {
                            n += 3;
                        } else {
                            return n - start;
                        }
                    } else if self.at(n + 1) == 0x81 && self.at(n + 2) == 0x9f {
                        n += 3;
                    } else {
                        return n - start;
                    }
                }
                0xe3 if self.at(n + 1) == 0x80 && self.at(n + 2) == 0x80 => n += 3,
                0xef if self.at(n + 1) == 0xbb && self.at(n + 2) == 0xbf => n += 3,
                _ => return n - start,
            }
        }
    }

    fn spaces(&self, mut j: usize) -> usize {
        while is_space(self.at(j)) {
            j += 1;
        }
        j
    }

    /// One `jsonTranslateTextToBlob` step at `i`: the index past the
    /// value, `0` at the end of the text, or a negative code.
    fn step(&mut self, mut i: usize) -> i64 {
        let n_json = self.z.len();
        loop {
            let c = self.at(i);
            match c {
                b'{' | b'[' => return self.container(i, c == b'{', n_json),
                b'"' => return self.string(i),
                b'\'' => {
                    self.has_nonstd = true;
                    return self.string(i);
                }
                b't' | b'f' | b'n' => {
                    let (word, t): (&[u8], u8) = match c {
                        b't' => (b"true", JSONB_TRUE),
                        b'f' => (b"false", JSONB_FALSE),
                        _ => (b"null", JSONB_NULL),
                    };
                    let l = word.len();
                    if self.z.get(i..i + l) == Some(word) && !self.at(i + l).is_ascii_alphanumeric()
                    {
                        self.out.push(t);
                        return (i + l) as i64;
                    }
                    if c != b'n' {
                        self.i_err = i;
                        return -1;
                    }
                    return self.nan_inf(i);
                }
                b'+' | b'.' | b'-' | b'0'..=b'9' => return self.number(i),
                b'}' => {
                    self.i_err = i;
                    return -2;
                }
                b']' => {
                    self.i_err = i;
                    return -3;
                }
                b',' => {
                    self.i_err = i;
                    return -4;
                }
                b':' => {
                    self.i_err = i;
                    return -5;
                }
                0 => return 0,
                0x09 | 0x0a | 0x0d | 0x20 => {
                    i = self.spaces(i + 1);
                }
                0x0b | 0x0c | b'/' | 0xc2 | 0xe1 | 0xe2 | 0xe3 | 0xef => {
                    let j = self.ws5(i);
                    if j > 0 {
                        i += j;
                        self.has_nonstd = true;
                    } else {
                        self.i_err = i;
                        return -1;
                    }
                }
                _ => return self.nan_inf(i),
            }
        }
    }

    fn nan_inf(&mut self, i: usize) -> i64 {
        const NAMES: [(&[u8], bool); 5] = [
            (b"inf", true),
            (b"infinity", true),
            (b"nan", false),
            (b"qnan", false),
            (b"snan", false),
        ];
        let c = self.at(i).to_ascii_lowercase();
        for (m, is_float) in NAMES {
            if c != m[0] {
                continue;
            }
            let nn = m.len();
            let Some(w) = self.z.get(i..i + nn) else {
                continue;
            };
            if !w.eq_ignore_ascii_case(m) || self.at(i + nn).is_ascii_alphanumeric() {
                continue;
            }
            if is_float {
                append_node(&mut self.out, JSONB_FLOAT, 5, Some(b"9e999"));
            } else {
                self.out.push(JSONB_NULL);
            }
            self.has_nonstd = true;
            return (i + nn) as i64;
        }
        self.i_err = i;
        -1
    }

    fn container(&mut self, i: usize, object: bool, n_json: usize) -> i64 {
        let this = self.out.len();
        append_node(
            &mut self.out,
            if object { JSONB_OBJECT } else { JSONB_ARRAY },
            n_json - i,
            None,
        );
        let start = self.out.len();
        self.depth += 1;
        if self.depth > JSON_MAX_DEPTH {
            self.i_err = i;
            return -1;
        }
        let mut j = i + 1;
        loop {
            if object {
                let i_blob = self.out.len();
                let mut x = self.step(j);
                if x <= 0 {
                    if x == -2 {
                        j = self.i_err;
                        if self.out.len() != start {
                            self.has_nonstd = true;
                        }
                        break;
                    }
                    // json_parse_label_identifier
                    j += self.ws5(j);
                    match self.label_identifier(j, x) {
                        Some(k) => x = k as i64,
                        None => return -1,
                    }
                }
                let t = self.out[i_blob] & 0x0f;
                if !(JSONB_TEXT..=JSONB_TEXTRAW).contains(&t) {
                    let w = self.ws5(j);
                    if json_id1(self.at(j + w)) {
                        self.out.truncate(i_blob);
                        j += self.ws5(j);
                        match self.label_identifier(j, 0) {
                            Some(k) => x = k as i64,
                            None => return -1,
                        }
                    } else {
                        self.i_err = j;
                        return -1;
                    }
                }
                j = x as usize;
                if self.at(j) == b':' {
                    j += 1;
                } else {
                    let mut colon = false;
                    if is_space(self.at(j)) {
                        j = self.spaces(j + 1);
                        if self.at(j) == b':' {
                            j += 1;
                            colon = true;
                        }
                    }
                    if !colon {
                        let x = self.step(j);
                        if x != -5 {
                            if x != -1 {
                                self.i_err = j;
                            }
                            return -1;
                        }
                        j = self.i_err + 1;
                    }
                }
                let x = self.step(j);
                if x <= 0 {
                    if x != -1 {
                        self.i_err = j;
                    }
                    return -1;
                }
                j = x as usize;
                match self.after_item(j, -2) {
                    Ok(Some(k)) => {
                        j = k + 1;
                        continue;
                    }
                    Ok(None) => {
                        j = self.i_err;
                        break;
                    }
                    Err(()) => return -1,
                }
            } else {
                let x = self.step(j);
                if x <= 0 {
                    if x == -3 {
                        j = self.i_err;
                        if self.out.len() != start {
                            self.has_nonstd = true;
                        }
                        break;
                    }
                    if x != -1 {
                        self.i_err = j;
                    }
                    return -1;
                }
                j = x as usize;
                match self.after_item(j, -3) {
                    Ok(Some(k)) => {
                        j = k + 1;
                        continue;
                    }
                    Ok(None) => {
                        j = self.i_err;
                        break;
                    }
                    Err(()) => return -1,
                }
            }
        }
        let len = self.out.len() - start;
        let _ = change_payload_size(&mut self.out, this, len);
        self.depth -= 1;
        (j + 1) as i64
    }

    /// What follows an element (`,` → `Some(index of the comma)`, the
    /// closing bracket → `None` with `i_err` at it), or a syntax error.
    fn after_item(&mut self, mut j: usize, close: i64) -> core::result::Result<Option<usize>, ()> {
        let close_c = if close == -2 { b'}' } else { b']' };
        if self.at(j) == b',' {
            return Ok(Some(j));
        }
        if self.at(j) == close_c {
            self.i_err = j;
            return Ok(None);
        }
        if is_space(self.at(j)) {
            j = self.spaces(j + 1);
            if self.at(j) == b',' {
                return Ok(Some(j));
            }
            if self.at(j) == close_c {
                self.i_err = j;
                return Ok(None);
            }
        }
        let x = self.step(j);
        if x == -4 {
            return Ok(Some(self.i_err));
        }
        if x == close {
            return Ok(None);
        }
        self.i_err = j;
        Err(())
    }

    /// `json_parse_label_identifier`: a bare JSON5 label at `j`, the index
    /// past it.
    fn label_identifier(&mut self, j: usize, x: i64) -> Option<usize> {
        let mut op = JSONB_TEXT;
        let is_hex_u = |s: &Self, k: usize| s.at(k) == b'u' && is_4hex(s.z, k + 1);
        if json_id1(self.at(j)) || (self.at(j) == b'\\' && is_hex_u(self, j + 1)) {
            if self.at(j) == b'\\' {
                op = JSONB_TEXTJ;
            }
            let mut k = j + 1;
            loop {
                if json_id2(self.at(k)) && self.ws5(k) == 0 {
                    k += 1;
                } else if self.at(k) == b'\\' && is_hex_u(self, k + 1) {
                    op = JSONB_TEXTJ;
                    k += 1;
                } else {
                    break;
                }
            }
            append_node(&mut self.out, op, k - j, Some(&self.z[j..k]));
            self.has_nonstd = true;
            Some(k)
        } else {
            if x != -1 {
                self.i_err = j;
            }
            None
        }
    }

    fn string(&mut self, i: usize) -> i64 {
        let delim = self.at(i);
        let mut op = JSONB_TEXT;
        let mut j = i + 1;
        loop {
            if is_ok(self.at(j)) {
                if !is_ok(self.at(j + 1)) {
                    j += 1;
                } else if !is_ok(self.at(j + 2)) {
                    j += 2;
                } else {
                    j += 3;
                    continue;
                }
            }
            let c = self.at(j);
            if c == delim {
                break;
            } else if c == b'\\' {
                j += 1;
                let c = self.at(j);
                if matches!(c, b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't')
                    || (c == b'u' && is_4hex(self.z, j + 1))
                {
                    if op == JSONB_TEXT {
                        op = JSONB_TEXTJ;
                    }
                } else if c == b'\''
                    || c == b'v'
                    || c == b'\n'
                    || (c == b'0' && !self.at(j + 1).is_ascii_digit())
                    || (c == 0xe2
                        && self.at(j + 1) == 0x80
                        && matches!(self.at(j + 2), 0xa8 | 0xa9))
                    || (c == b'x'
                        && self.at(j + 1).is_ascii_hexdigit()
                        && self.at(j + 2).is_ascii_hexdigit())
                {
                    op = JSONB_TEXT5;
                    self.has_nonstd = true;
                } else if c == b'\r' {
                    if self.at(j + 1) == b'\n' {
                        j += 1;
                    }
                    op = JSONB_TEXT5;
                    self.has_nonstd = true;
                } else {
                    self.i_err = j;
                    return -1;
                }
            } else if c <= 0x1f {
                if c == 0 {
                    self.i_err = j;
                    return -1;
                }
                op = JSONB_TEXT5;
                self.has_nonstd = true;
            } else if c == b'"' {
                op = JSONB_TEXT5;
            }
            j += 1;
        }
        append_node(&mut self.out, op, j - 1 - i, Some(&self.z[i + 1..j]));
        (j + 1) as i64
    }

    fn number(&mut self, mut i: usize) -> i64 {
        let digit = |s: &Self, k: usize| s.at(k).is_ascii_digit();
        let xdigit = |s: &Self, k: usize| s.at(k).is_ascii_hexdigit();
        // Bit 0x01: JSON5. Bit 0x02: FLOAT.
        let mut t: u8 = 0;
        let mut seen_e = false;
        let c = self.at(i);
        let j;
        if c == b'+' {
            self.has_nonstd = true;
        }
        'finish: {
            if c == b'.' {
                if !digit(self, i + 1) {
                    self.i_err = i;
                    return -1;
                }
                self.has_nonstd = true;
                t = 0x03;
            } else if c <= b'0' {
                if c == b'0' {
                    if matches!(self.at(i + 1), b'x' | b'X') && xdigit(self, i + 2) {
                        self.has_nonstd = true;
                        t = 0x01;
                        let mut k = i + 3;
                        while xdigit(self, k) {
                            k += 1;
                        }
                        j = k;
                        break 'finish;
                    } else if digit(self, i + 1) {
                        self.i_err = i + 1;
                        return -1;
                    }
                } else {
                    // `-` or `+`
                    if !digit(self, i + 1) {
                        if matches!(self.at(i + 1), b'I' | b'i')
                            && self
                                .z
                                .get(i + 1..i + 4)
                                .is_some_and(|w| w.eq_ignore_ascii_case(b"inf"))
                        {
                            self.has_nonstd = true;
                            if c == b'-' {
                                append_node(&mut self.out, JSONB_FLOAT, 6, Some(b"-9e999"));
                            } else {
                                append_node(&mut self.out, JSONB_FLOAT, 5, Some(b"9e999"));
                            }
                            let long = self
                                .z
                                .get(i + 4..i + 9)
                                .is_some_and(|w| w.eq_ignore_ascii_case(b"inity"));
                            return (i + if long { 9 } else { 4 }) as i64;
                        }
                        if self.at(i + 1) == b'.' {
                            self.has_nonstd = true;
                            t |= 0x01;
                        } else {
                            self.i_err = i;
                            return -1;
                        }
                    } else if self.at(i + 1) == b'0' {
                        if digit(self, i + 2) {
                            self.i_err = i + 1;
                            return -1;
                        } else if matches!(self.at(i + 2), b'x' | b'X') && xdigit(self, i + 3) {
                            self.has_nonstd = true;
                            t |= 0x01;
                            let mut k = i + 4;
                            while xdigit(self, k) {
                                k += 1;
                            }
                            j = k;
                            break 'finish;
                        }
                    }
                }
            }
            // parse_number_2
            let mut k = i + 1;
            loop {
                let c = self.at(k);
                if c.is_ascii_digit() {
                    k += 1;
                    continue;
                }
                if c == b'.' {
                    if t & 0x02 != 0 {
                        self.i_err = k;
                        return -1;
                    }
                    t |= 0x02;
                    k += 1;
                    continue;
                }
                if c == b'e' || c == b'E' {
                    if self.at(k - 1) < b'0' {
                        if self.at(k - 1) == b'.' && k >= i + 2 && digit(self, k - 2) {
                            self.has_nonstd = true;
                            t |= 0x01;
                        } else {
                            self.i_err = k;
                            return -1;
                        }
                    }
                    if seen_e {
                        self.i_err = k;
                        return -1;
                    }
                    t |= 0x02;
                    seen_e = true;
                    let mut c = self.at(k + 1);
                    if c == b'+' || c == b'-' {
                        k += 1;
                        c = self.at(k + 1);
                    }
                    if !c.is_ascii_digit() {
                        self.i_err = k;
                        return -1;
                    }
                    k += 1;
                    continue;
                }
                break;
            }
            if self.at(k - 1) < b'0' {
                if self.at(k - 1) == b'.' && k >= i + 2 && digit(self, k - 2) {
                    self.has_nonstd = true;
                    t |= 0x01;
                } else {
                    self.i_err = k;
                    return -1;
                }
            }
            j = k;
        }
        if self.at(i) == b'+' {
            i += 1;
        }
        append_node(&mut self.out, JSONB_INT + t, j - i, Some(&self.z[i..j]));
        j as i64
    }
}

/// `jsonReturnStringAsBlob` of the JSON text `text`: its JSONB, as
/// `jsonTranslateTextToBlob` encodes it — or, the text being built from a
/// damaged blob, whatever JSONB the translation produced before it
/// stopped.
pub(crate) fn text_to_blob(text: &[u8]) -> Vec<u8> {
    text_to_blob_into(text, Vec::new())
}

/// [`text_to_blob`], into the buffer `out` (cleared first).
pub(crate) fn text_to_blob_into(text: &[u8], mut out: Vec<u8>) -> Vec<u8> {
    out.clear();
    out.reserve(text.len());
    let mut t = TextToBlob::new(text, out);
    t.step(0);
    t.out
}

impl<'a> TextToBlob<'a> {
    fn new(z: &'a [u8], out: Vec<u8>) -> Self {
        TextToBlob {
            z,
            out,
            depth: 0,
            i_err: 0,
            has_nonstd: false,
        }
    }
}

// ---------------------------------------------------------------------
// jsonAppendSqlValue
// ---------------------------------------------------------------------

/// `jsonAppendSqlValue`: append `val` (a JSON-subtyped text when
/// `subtype`) to `out`. A JSONB blob is rendered as json.c renders it;
/// any other blob is the error `JSON cannot hold BLOB values` (unless an
/// error is already pending). Returns an error raised right away (into
/// the function context: an aggregate step fails with it).
pub(crate) fn append_sql_value(out: &mut JsonOut, val: &Value, subtype: bool) -> Option<Error> {
    match val {
        Value::Null => out.buf.extend_from_slice(b"null"),
        Value::Integer(i) => {
            use core::fmt::Write as _;
            let mut s = String::new();
            let _ = write!(s, "{i}");
            out.buf.extend_from_slice(s.as_bytes());
        }
        Value::Text(t) if subtype => out.buf.extend_from_slice(t.as_bytes()),
        Value::Text(t) => append_string(&mut out.buf, t.as_bytes()),
        Value::Blob(b) if jsonb_arg_is_jsonb(b) => {
            let was_deep = out.too_deep;
            translate_to_text(b, 0, out, &mut 0);
            if out.too_deep && !was_deep {
                return Some(Error::Error("JSON nested too deep".into()));
            }
        }
        Value::Blob(_) => {
            if !out.has_err() {
                let e = Error::Error("JSON cannot hold BLOB values".into());
                out.err = Some(e.clone());
                return Some(e);
            }
        }
        // `%!0.17g`.
        Value::Real(r) if r.is_infinite() => {
            out.buf
                .extend_from_slice(if *r < 0.0 { b"-9.0e+999" } else { b"9.0e+999" })
        }
        Value::Real(r) => out
            .buf
            .extend_from_slice(crate::func::ops::format_real(*r).as_bytes()),
    }
    None
}

/// `jsonAppendString` of the SQL text `s` (an object label).
pub(crate) fn append_label(out: &mut JsonOut, s: &[u8]) {
    append_string(&mut out.buf, s);
}

/// The result of a JSON constructor whose text is `out`: JSON text, or
/// (for `jsonb_*`) its JSONB.
pub(crate) fn constructor_result(out: JsonOut, jsonb: bool) -> Result<Value> {
    let text = out.finish()?;
    Ok(if jsonb {
        Value::Blob(text_to_blob(&text))
    } else {
        text_value(text)
    })
}

// ---------------------------------------------------------------------
// json_group_array / json_group_object
// ---------------------------------------------------------------------

/// The `JsonString` aggregate context of `json_group_array` /
/// `json_group_object` (`None` until the first step: `zBuf==0`).
#[derive(Debug, Default)]
pub(crate) struct GroupText(Option<JsonOut>);

impl GroupText {
    fn start(&mut self, open: u8) -> &mut JsonOut {
        self.0.get_or_insert_with(|| JsonOut {
            buf: alloc::vec![open],
            ..JsonOut::default()
        })
    }

    /// `jsonArrayStep`.
    pub(crate) fn array_step(&mut self, val: &Value, subtype: bool) -> Result<()> {
        let fresh = self.0.is_none();
        let s = self.start(b'[');
        if !fresh && s.buf.len() > 1 {
            s.buf.push(b',');
        }
        match append_sql_value(s, val, subtype) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    /// `jsonObjectStep`; `label` is `sqlite3_value_text` of the name
    /// (`None` for NULL), up to its first NUL.
    pub(crate) fn object_step(
        &mut self,
        label: Option<&[u8]>,
        val: &Value,
        subtype: bool,
    ) -> Result<()> {
        let fresh = self.0.is_none();
        let s = self.start(b'{');
        if !fresh && s.buf.len() > 1 {
            s.buf.push(b',');
        }
        match label {
            Some(z) => {
                let z = match z.iter().position(|&c| c == 0) {
                    Some(n) => &z[..n],
                    None => z,
                };
                append_string(&mut s.buf, z);
                s.buf.push(b':');
                match append_sql_value(s, val, subtype) {
                    Some(e) => Err(e),
                    None => Ok(()),
                }
            }
            None => {
                s.buf[0] = b'@';
                s.buf.push(b'@');
                Ok(())
            }
        }
    }

    /// `jsonGroupInverse`: drop the first element.
    pub(crate) fn inverse(&mut self) {
        let Some(s) = self.0.as_mut() else {
            return;
        };
        let z = &mut s.buf;
        let n = z.len();
        let mut in_str = false;
        let mut nest = 0i32;
        let mut i = 1;
        while i < n {
            let c = z[i];
            if c == b',' && !in_str && nest == 0 {
                break;
            }
            if c == b'"' {
                in_str = !in_str;
            } else if c == b'\\' {
                i += 1;
            } else if !in_str {
                if c == b'{' || c == b'[' {
                    nest += 1;
                }
                if c == b'}' || c == b']' {
                    nest -= 1;
                }
            }
            i += 1;
        }
        if i < n {
            z.drain(1..=i);
        } else {
            z.truncate(1);
        }
    }

    /// `jsonArrayCompute` / `jsonObjectCompute`: the current result.
    pub(crate) fn compute(&self, object: bool, jsonb: bool) -> Result<Value> {
        let Some(s) = &self.0 else {
            return Ok(if jsonb {
                Value::Blob(alloc::vec![if object { 0x0c } else { 0x0b }])
            } else {
                text_value(if object {
                    b"{}".to_vec()
                } else {
                    b"[]".to_vec()
                })
            });
        };
        if s.has_err() {
            let e = s.err.clone().unwrap_or_else(|| {
                if s.too_deep {
                    Error::Error("JSON nested too deep".into())
                } else {
                    malformed()
                }
            });
            return Err(e);
        }
        let mut z = s.buf.clone();
        z.push(if object { b'}' } else { b']' });
        if object && z[0] != b'{' {
            // Drop the NULL-label entries (`@`) and their commas.
            z[0] = b'{';
            let mut o: Vec<u8> = Vec::with_capacity(z.len());
            o.push(b'{');
            let mut in_str = false;
            let mut i = 1;
            while i < z.len() {
                let c = z[i];
                if c == b'"' {
                    in_str = !in_str;
                    o.push(b'"');
                } else if c == b'\\' {
                    o.push(b'\\');
                    i += 1;
                    o.push(z.get(i).copied().unwrap_or(0));
                } else if c == b'@' && !in_str {
                    if z.get(i + 1) == Some(&b',') {
                        i += 1;
                    } else if o.last() == Some(&b',') {
                        o.pop();
                    }
                } else {
                    o.push(c);
                }
                i += 1;
            }
            z = o;
        }
        Ok(if jsonb {
            Value::Blob(text_to_blob(&z))
        } else {
            text_value(z)
        })
    }
}

// ---------------------------------------------------------------------
// The SQL functions over a JSONB document
// ---------------------------------------------------------------------

/// `sqlite3_value_text` of a path argument: the model text (for messages)
/// and its bytes up to the first NUL; `None` for NULL.
fn path_arg(v: &Value) -> Option<(PathText<'_>, Cow<'_, [u8]>)> {
    let b: Cow<'_, [u8]> = match v {
        Value::Null => return None,
        // `jtext` then `text_bytes` give back the SQL bytes of a text or
        // a blob: they are borrowed.
        Value::Text(t) => Cow::Borrowed(t.as_bytes()),
        Value::Blob(b) => Cow::Borrowed(b),
        other => Cow::Owned(super::json::text_bytes(&super::json::jtext(other)).into_owned()),
    };
    let b = match b.iter().position(|&c| c == 0) {
        None => b,
        Some(n) => match b {
            Cow::Borrowed(x) => Cow::Borrowed(&x[..n]),
            Cow::Owned(mut x) => {
                x.truncate(n);
                Cow::Owned(x)
            }
        },
    };
    Some((PathText(v), b))
}

/// The text of a path argument, for an error message (`jtext`, built
/// only when an error needs it).
#[derive(Clone, Copy)]
struct PathText<'a>(&'a Value);

impl PathText<'_> {
    fn text(self) -> String {
        super::json::jtext(self.0)
    }
}

/// The abbreviated PATH forms of `->` / `->>` (jsonExtractFunc,
/// JSON_ABPATH), after the `$`, of the path argument's text `z` (to its
/// first NUL), as the text to put before and after `z`: an INTEGER is
/// `[N]` (`[#N]` when negative); text that is all alphanumerics and `_`
/// (the empty text too) is `.TEXT`; `[...]` (three bytes at least) is
/// itself; anything else is the quoted label `."TEXT"`.
fn arrow_path_affixes(integer: bool, z: &[u8]) -> (&'static [u8], &'static [u8]) {
    if integer {
        (
            if z.first() == Some(&b'-') {
                b"[#"
            } else {
                b"["
            },
            b"]",
        )
    } else if z.iter().all(|&c| c.is_ascii_alphanumeric() || c == b'_') {
        (b".", b"")
    } else if z.len() >= 3 && z[0] == b'[' && z[z.len() - 1] == b']' {
        (b"", b"")
    } else {
        (b".\"", b"\"")
    }
}

/// How [`extract`] returns a single result (`jsonExtractFunc`'s flags).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ExtractMode {
    /// `json_extract`: SQL values, containers as JSON text.
    Plain,
    /// `jsonb_extract` (`JSON_BLOB`): containers as JSONB.
    Blob,
    /// `->` (`JSON_JSON`): always JSON text.
    Json,
    /// `->>` (`JSON_SQL`).
    Sql,
}

/// `jsonExtractFunc` over the JSONB `b` (`json_extract`,
/// `jsonb_extract`, `->`, `->>`), and whether the result carries the JSON
/// subtype (json.c's `sqlite3_result_subtype(ctx, JSON_SUBTYPE)`: `->`
/// of a found element, `json_extract` of one path that selects an array
/// or object, and `json_extract` of several paths).
pub(crate) fn extract(b: &[u8], paths: &[Value], mode: ExtractMode) -> Result<(Value, bool)> {
    let ab_path = matches!(mode, ExtractMode::Json | ExtractMode::Sql);
    let multi = paths.len() > 1;
    let mut jx = if multi {
        JsonOut::with_capacity(100)
    } else {
        JsonOut::default()
    };
    if multi {
        jx.buf.push(b'[');
    }
    for p in paths {
        let Some((z, zb)) = path_arg(p) else {
            return Ok((Value::Null, false));
        };
        let mut st = Lookup::default();
        let r = if zb.first() == Some(&b'$') {
            lookup(b, 0, &zb[1..], 0, &mut st)
        } else if ab_path {
            // The path after its `$`, built on the stack when it is short.
            let (pre, post) = arrow_path_affixes(matches!(p, Value::Integer(_)), &zb);
            let n = pre.len() + zb.len() + post.len();
            let mut small = [0u8; 64];
            let mut big = Vec::new();
            let tail: &mut [u8] = if n <= small.len() {
                &mut small[..n]
            } else {
                big.resize(n, 0);
                &mut big
            };
            tail[..pre.len()].copy_from_slice(pre);
            tail[pre.len()..pre.len() + zb.len()].copy_from_slice(&zb);
            tail[pre.len() + zb.len()..].copy_from_slice(post);
            lookup(b, 0, tail, 0, &mut st)
        } else {
            return Err(lookup_error(LookupErr::PathError, &z.text()));
        };
        match r {
            Ok(j) => {
                if !multi {
                    return match mode {
                        ExtractMode::Json => {
                            let mut o = JsonOut::with_capacity(JsonOut::capacity_for(b, j));
                            translate_to_text(b, j, &mut o, &mut 0);
                            Ok((text_value(o.finish()?), true))
                        }
                        ExtractMode::Blob => Ok((return_from_blob(b, j, 2)?, false)),
                        ExtractMode::Plain => {
                            Ok((return_from_blob(b, j, 1)?, b[j] & 0x0f >= JSONB_ARRAY))
                        }
                        ExtractMode::Sql => Ok((return_from_blob(b, j, 1)?, false)),
                    };
                }
                jx.separator();
                translate_to_text(b, j, &mut jx, &mut 0);
            }
            Err(LookupErr::NotFound) => {
                if !multi {
                    return Ok((Value::Null, false));
                }
                jx.separator();
                jx.buf.extend_from_slice(b"null");
            }
            Err(e) => return Err(lookup_error(e, &z.text())),
        }
    }
    jx.buf.push(b']');
    let blob = mode == ExtractMode::Blob;
    Ok((constructor_result(jx, blob)?, !blob))
}

/// `json(B)` / `jsonb(B)` (`jsonReturnParse`): the text rendering, or the
/// blob itself.
pub(crate) fn json_func(b: &[u8], jsonb: bool) -> Result<Value> {
    Ok(if jsonb {
        Value::Blob(b.to_vec())
    } else {
        text_value(blob_text(b)?)
    })
}

/// The element a `json_type` / `json_array_length` path names: `Ok(None)`
/// when not found (and `Err` for the errors).
fn lookup_path(b: &[u8], p: &Value, bare_is_error: bool) -> Result<Option<Option<usize>>> {
    let Some((z, zb)) = path_arg(p) else {
        return Ok(None);
    };
    let tail: &[u8] = if zb.first() == Some(&b'$') {
        &zb[1..]
    } else if bare_is_error {
        return Err(lookup_error(LookupErr::PathError, &z.text()));
    } else {
        b"@"
    };
    match lookup(b, 0, tail, 0, &mut Lookup::default()) {
        Ok(i) => Ok(Some(Some(i))),
        Err(LookupErr::NotFound) => Ok(Some(None)),
        Err(e) => Err(lookup_error(e, &z.text())),
    }
}

/// `json_type(B [, PATH])` (`jsonTypeFunc`).
pub(crate) fn json_type(b: &[u8], path: Option<&Value>) -> Result<Value> {
    let i = match path {
        None => 0,
        Some(p) => match lookup_path(b, p, true)? {
            Some(Some(i)) => i,
            _ => return Ok(Value::Null),
        },
    };
    Ok(Value::Text(String::from(type_name(b, i)).into()))
}

/// `json_array_length(B [, PATH])` (`jsonArrayLengthFunc`).
pub(crate) fn json_array_length(b: &[u8], path: Option<&Value>) -> Result<Value> {
    let i = match path {
        None => 0,
        Some(p) => match lookup_path(b, p, false)? {
            None => return Ok(Value::Null),
            // Not found: the length is 0 but the result stays NULL.
            Some(None) => return Ok(Value::Null),
            Some(Some(i)) => i,
        },
    };
    Ok(Value::Integer(array_length(b, i)))
}

// ---------------------------------------------------------------------
// Editing (json_set / json_insert / json_replace / json_array_insert /
// json_remove / json_patch) and json_pretty
// ---------------------------------------------------------------------

/// `JEDIT_*`.
const JEDIT_DEL: u8 = 1;
const JEDIT_REPL: u8 = 2;
const JEDIT_INS: u8 = 3;
const JEDIT_SET: u8 = 4;
const JEDIT_AINS: u8 = 5;

/// The edit operations of [`insert_into_blob`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum EditOp {
    /// `json_replace`.
    Replace,
    /// `json_insert`.
    Insert,
    /// `json_set`.
    Set,
    /// `json_array_insert`.
    ArrayInsert,
}

/// `JSON_LOOKUP_NOTARRAY`, beside the read-only lookup errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EditErr {
    Lookup(LookupErr),
    NotArray,
}

impl From<LookupErr> for EditErr {
    fn from(e: LookupErr) -> Self {
        EditErr::Lookup(e)
    }
}

/// An editable `JsonParse`.
struct JParse {
    b: Vec<u8>,
    delta: i64,
    e_edit: u8,
    ins: Vec<u8>,
    depth: usize,
    label: usize,
}

impl JParse {
    fn new(b: Vec<u8>) -> Self {
        JParse {
            b,
            delta: 0,
            e_edit: 0,
            ins: Vec::new(),
            depth: 0,
            label: 0,
        }
    }

    fn ty(&self, i: usize) -> u8 {
        self.b.get(i).map_or(0xff, |&c| c & 0x0f)
    }

    /// `jsonbPayloadSize`, with its allowance for a pending `delta`.
    fn psize(&self, i: usize) -> (usize, usize) {
        let (n, sz) = header(&self.b, i);
        if n == 0 {
            return (0, 0);
        }
        let len = self.b.len() as i64;
        let end = (i + n + sz) as i64;
        if end > len && end > len - self.delta {
            return (0, 0);
        }
        (n, sz)
    }

    /// `jsonBlobEdit`.
    fn edit(&mut self, del: usize, n_del: usize, ins: Option<&[u8]>, n_ins: usize) {
        let d = n_ins as i64 - n_del as i64;
        if (-8..0).contains(&d)
            && let Some(a) = ins
            && blob_overwrite(&mut self.b[del..], a, (-d) as usize)
        {
            return;
        }
        if d != 0 {
            let tail = del + n_del;
            if tail <= self.b.len() {
                let filler = core::iter::repeat_n(0u8, n_ins);
                self.b.splice(del..tail, filler);
            }
            self.delta += d;
        }
        if let Some(a) = ins
            && n_ins > 0
        {
            self.b[del..del + n_ins].copy_from_slice(&a[..n_ins]);
        }
    }

    /// `jsonAfterEditSizeAdjust`.
    fn after_edit_size_adjust(&mut self, root: usize) {
        let (_, sz) = header_unbounded(&self.b, root);
        let sz = (sz as i64 + self.delta).max(0) as usize;
        self.delta += change_payload_size(&mut self.b, root, sz);
    }

    /// `jsonLookupStep` with `eEdit`: `prev` is the path byte before
    /// `path` (`zPath[-1]`).
    fn lookup_step(
        &mut self,
        root: usize,
        path: &[u8],
        prev: u8,
        label: usize,
    ) -> core::result::Result<usize, EditErr> {
        if path.is_empty() {
            if self.e_edit != 0 {
                let (n, sz) = self.psize(root);
                let mut sz = sz + n;
                let mut root = root;
                match self.e_edit {
                    JEDIT_DEL => {
                        if label > 0 {
                            sz += root - label;
                            root = label;
                        }
                        self.edit(root, sz, None, 0);
                    }
                    JEDIT_INS => {}
                    JEDIT_AINS => {
                        if prev != b']' || label != 0 {
                            return Err(EditErr::NotArray);
                        }
                        let ins = core::mem::take(&mut self.ins);
                        self.edit(root, 0, Some(&ins), ins.len());
                        self.ins = ins;
                    }
                    _ => {
                        let ins = core::mem::take(&mut self.ins);
                        self.edit(root, sz, Some(&ins), ins.len());
                        self.ins = ins;
                    }
                }
            }
            self.label = label;
            return Ok(root);
        }
        if path[0] == b'.' {
            let p = &path[1..];
            let (key, raw_key, i);
            if pat(p, 0) == b'"' {
                let mut k = 1;
                while pat(p, k) != 0 && pat(p, k) != b'"' {
                    if pat(p, k) == b'\\' && pat(p, k + 1) != 0 {
                        k += 1;
                    }
                    k += 1;
                }
                key = &p[1..k];
                if pat(p, k) == 0 {
                    return Err(LookupErr::PathError.into());
                }
                i = k + 1;
                raw_key = !key.contains(&b'\\');
            } else {
                let mut k = 0;
                while pat(p, k) != 0 && pat(p, k) != b'.' && pat(p, k) != b'[' {
                    k += 1;
                }
                if k == 0 {
                    return Err(LookupErr::PathError.into());
                }
                key = &p[..k];
                i = k;
                raw_key = true;
            }
            if self.ty(root) != JSONB_OBJECT {
                return Err(LookupErr::NotFound.into());
            }
            let (n, sz) = self.psize(root);
            let mut j = root + n;
            let end = j + sz;
            while j < end {
                let x = self.ty(j);
                if !(JSONB_TEXT..=JSONB_TEXTRAW).contains(&x) {
                    return Err(LookupErr::Error.into());
                }
                let (n, sz) = self.psize(j);
                if n == 0 {
                    return Err(LookupErr::Error.into());
                }
                let k = j + n;
                if k + sz >= end {
                    return Err(LookupErr::Error.into());
                }
                let raw_label = x == JSONB_TEXT || x == JSONB_TEXTRAW;
                if label_compare(key, raw_key, &self.b[k..k + sz], raw_label) {
                    let v = k + sz;
                    if self.ty(v) > JSONB_OBJECT {
                        return Err(LookupErr::Error.into());
                    }
                    let (n, sz) = self.psize(v);
                    if n == 0 || v + n + sz > end {
                        return Err(LookupErr::Error.into());
                    }
                    self.depth += 1;
                    if self.depth >= JSON_MAX_DEPTH {
                        return Err(LookupErr::TooDeep.into());
                    }
                    let key_prev = p.get(i.wrapping_sub(1)).copied().unwrap_or(b'.');
                    let rc = self.lookup_step(v, &p[i..], key_prev, j);
                    self.depth -= 1;
                    if self.delta != 0 {
                        self.after_edit_size_adjust(root);
                    }
                    return rc;
                }
                j = k + sz;
                if self.ty(j) > JSONB_OBJECT {
                    return Err(LookupErr::Error.into());
                }
                let (n, sz) = self.psize(j);
                if n == 0 {
                    return Err(LookupErr::Error.into());
                }
                j += n + sz;
            }
            if j > end {
                return Err(LookupErr::Error.into());
            }
            if self.e_edit >= JEDIT_INS {
                let rest = &p[i..];
                if self.e_edit == JEDIT_AINS && rest.last() != Some(&b']') {
                    return Err(EditErr::NotArray);
                }
                let mut ix = Vec::new();
                append_node(
                    &mut ix,
                    if raw_key { JSONB_TEXTRAW } else { JSONB_TEXT5 },
                    key.len(),
                    None,
                );
                let v = self.create_edit_substructure(rest)?;
                let mut all = ix;
                all.extend_from_slice(key);
                all.extend_from_slice(&v);
                let n_all = all.len();
                self.edit(j, 0, Some(&all), n_all);
                if self.delta != 0 {
                    self.after_edit_size_adjust(root);
                }
                return Ok(0);
            }
        } else if path[0] == b'[' {
            if self.ty(root) != JSONB_ARRAY {
                return Err(LookupErr::NotFound.into());
            }
            let (n, sz) = self.psize(root);
            let mut i = 1;
            let mut kk: u64 = 0;
            while pat(path, i).is_ascii_digit() {
                if kk < 0xffff_ffff {
                    kk = kk * 10 + u64::from(pat(path, i) - b'0');
                }
                i += 1;
            }
            if i < 2 || pat(path, i) != b']' {
                if pat(path, 1) == b'#' {
                    kk = array_count_d(self, root);
                    i = 2;
                    if pat(path, 2) == b'-' && pat(path, 3).is_ascii_digit() {
                        let mut nn: u64 = 0;
                        i = 3;
                        while pat(path, i).is_ascii_digit() {
                            if nn < 0xffff_ffff {
                                nn = nn * 10 + u64::from(pat(path, i) - b'0');
                            }
                            i += 1;
                        }
                        if nn > kk {
                            return Err(LookupErr::NotFound.into());
                        }
                        kk -= nn;
                    }
                    if pat(path, i) != b']' {
                        return Err(LookupErr::PathError.into());
                    }
                } else {
                    return Err(LookupErr::PathError.into());
                }
            }
            let mut j = root + n;
            let end = j + sz;
            while j < end {
                if kk == 0 {
                    self.depth += 1;
                    if self.depth >= JSON_MAX_DEPTH {
                        return Err(LookupErr::TooDeep.into());
                    }
                    let rc = self.lookup_step(j, &path[i + 1..], b']', 0);
                    self.depth -= 1;
                    if self.delta != 0 {
                        self.after_edit_size_adjust(root);
                    }
                    return rc;
                }
                kk -= 1;
                let (n, sz) = self.psize(j);
                if n == 0 {
                    return Err(LookupErr::Error.into());
                }
                j += n + sz;
            }
            if j > end {
                return Err(LookupErr::Error.into());
            }
            if kk > 0 {
                return Err(LookupErr::NotFound.into());
            }
            if self.e_edit >= JEDIT_INS {
                let v = self.create_edit_substructure(&path[i + 1..])?;
                let n_v = v.len();
                self.edit(j, 0, Some(&v), n_v);
                if self.delta != 0 {
                    self.after_edit_size_adjust(root);
                }
                return Ok(0);
            }
        } else {
            return Err(LookupErr::PathError.into());
        }
        Err(LookupErr::NotFound.into())
    }

    /// `jsonCreateEditSubstructure`: the JSONB to insert for the path
    /// tail `tail` that does not exist yet.
    fn create_edit_substructure(&mut self, tail: &[u8]) -> core::result::Result<Vec<u8>, EditErr> {
        if tail.is_empty() {
            return Ok(self.ins.clone());
        }
        let mut sub = JParse::new(alloc::vec![if tail[0] == b'.' {
            JSONB_OBJECT
        } else {
            JSONB_ARRAY
        }]);
        sub.e_edit = self.e_edit;
        sub.ins = self.ins.clone();
        sub.depth = self.depth + 1;
        if sub.depth >= JSON_MAX_DEPTH {
            return Err(LookupErr::TooDeep.into());
        }
        // (The byte before the tail is the end of a label or a `]`.)
        sub.lookup_step(0, tail, 0, 0)?;
        Ok(sub.b)
    }
}

/// The header of the element at `b[i]` with no check of its payload
/// against the blob's end.
fn header_unbounded(b: &[u8], i: usize) -> (usize, usize) {
    let at = |k: usize| usize::from(b.get(k).copied().unwrap_or(0));
    let x = at(i) >> 4;
    match x {
        0..=11 => (1, x),
        12 => (2, at(i + 1)),
        13 => (3, (at(i + 1) << 8) | at(i + 2)),
        14 => (
            5,
            (at(i + 1) << 24) | (at(i + 2) << 16) | (at(i + 3) << 8) | at(i + 4),
        ),
        _ => (
            9,
            (at(i + 5) << 24) | (at(i + 6) << 16) | (at(i + 7) << 8) | at(i + 8),
        ),
    }
}

/// The header of the element at `b[i]` as `jsonbPayloadSize` reads it,
/// without the check of the payload against the end.
fn header(b: &[u8], i: usize) -> (usize, usize) {
    let n = b.len();
    let Some(&h) = b.get(i) else {
        return (0, 0);
    };
    match h >> 4 {
        x @ 0..=11 => (1, usize::from(x)),
        12 if i + 1 < n => (2, usize::from(b[i + 1])),
        13 if i + 2 < n => (3, (usize::from(b[i + 1]) << 8) | usize::from(b[i + 2])),
        14 if i + 4 < n => (
            5,
            u32::from_be_bytes([b[i + 1], b[i + 2], b[i + 3], b[i + 4]]) as usize,
        ),
        15 if i + 8 < n && b[i + 1..i + 5].iter().all(|&c| c == 0) => (
            9,
            u32::from_be_bytes([b[i + 5], b[i + 6], b[i + 7], b[i + 8]]) as usize,
        ),
        _ => (0, 0),
    }
}

/// `jsonbArrayCount` over an editable parse.
fn array_count_d(p: &JParse, root: usize) -> u64 {
    let (mut n, mut sz) = p.psize(root);
    let end = root + n + sz;
    let mut i = root + n;
    let mut k = 0;
    while n > 0 && i < end {
        (n, sz) = p.psize(i);
        i += sz + n;
        k += 1;
    }
    k
}

/// `jsonBlobOverwrite`: write `ins`, its header widened by `d` bytes,
/// over `out` (an optimization that is part of the bytes SQLite writes).
fn blob_overwrite(out: &mut [u8], ins: &[u8], d: usize) -> bool {
    const TYPES: [u8; 8] = [0xc0, 0xd0, 0, 0xe0, 0, 0, 0, 0xf0];
    if ins[0] & 0x0f <= 2 {
        return false;
    }
    let (mut i, hdr) = match ins[0] >> 4 {
        12 => {
            if (1u32 << d) & 0x8a == 0 {
                return false;
            }
            (d + 2, 2)
        }
        13 => {
            if d != 2 && d != 6 {
                return false;
            }
            (d + 3, 3)
        }
        14 => {
            if d != 4 {
                return false;
            }
            (9, 5)
        }
        15 => return false,
        _ => {
            if (1u32 << d) & 0x116 == 0 {
                return false;
            }
            (d + 1, 1)
        }
    };
    out[0] = (ins[0] & 0x0f) | TYPES[i - 2];
    out[i..i + ins.len() - hdr].copy_from_slice(&ins[hdr..]);
    let mut sz = ins.len() - hdr;
    loop {
        i -= 1;
        out[i] = (sz & 0xff) as u8;
        if i == 1 {
            break;
        }
        sz >>= 8;
    }
    true
}

/// `jsonConvertTextToBlob`: the JSONB of the JSON text `text`, or `None`
/// when it is malformed.
pub(crate) fn convert_text_to_blob(text: &[u8]) -> Option<Vec<u8>> {
    parse_text(text).ok().map(|p| p.blob)
}

/// A JSON text converted to JSONB (`jsonConvertTextToBlob`).
pub(crate) struct ParsedText {
    pub(crate) blob: Vec<u8>,
    /// `hasNonstd`: the text used JSON5 extensions.
    pub(crate) has_nonstd: bool,
}

/// `jsonConvertTextToBlob`: the JSONB of the JSON text `text` (read up to
/// its first NUL), or the byte offset of the syntax error (`iErr`).
pub(crate) fn parse_text(text: &[u8]) -> core::result::Result<ParsedText, usize> {
    parse_text_into(text, Vec::new())
}

/// [`parse_text`], building the JSONB in the allocation of `buf`.
pub(crate) fn parse_text_into(
    text: &[u8],
    mut buf: Vec<u8>,
) -> core::result::Result<ParsedText, usize> {
    buf.clear();
    buf.reserve(text.len());
    let mut t = TextToBlob::new(text, buf);
    let i = t.step(0);
    if i <= 0 {
        return Err(t.i_err);
    }
    let mut i = t.spaces(i as usize);
    if t.at(i) != 0 {
        i += t.ws5(i);
        if t.at(i) != 0 {
            return Err(i);
        }
        t.has_nonstd = true;
    }
    Ok(ParsedText {
        blob: t.out,
        has_nonstd: t.has_nonstd,
    })
}

/// `sqlite3_value_text` of a non-NULL argument: its bytes (all of them,
/// embedded NULs included, as `sqlite3_value_bytes` counts them).
pub(crate) fn arg_text(v: &Value) -> Cow<'_, [u8]> {
    match v {
        Value::Text(t) => Cow::Borrowed(t.as_bytes()),
        Value::Blob(b) => Cow::Borrowed(b),
        Value::Integer(i) => Cow::Owned(alloc::format!("{i}").into_bytes()),
        Value::Null => Cow::Borrowed(&[]),
        other => Cow::Owned(crate::func::ops::to_text(other).into_bytes()),
    }
}

/// `JSON_CACHE_SIZE`: the parses a [`JsonCache`] keeps.
const JSON_CACHE_SIZE: usize = 4;

/// json.c's `JsonCache` (the statement's `JSON_CACHE_ID` auxdata): the
/// JSONB of the last JSON texts the statement's JSON functions parsed,
/// oldest first, so that a document read by several functions (or
/// several times) is converted once.
#[derive(Default)]
pub(crate) struct JsonCache {
    a: core::cell::RefCell<Vec<CacheEntry>>,
}

/// `a == b`, compared eight bytes at a time in line (the documents of a
/// column are often the same length, and differ early).
#[inline]
fn same_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let ((ca, ra), (cb, rb)) = (a.as_chunks::<8>(), b.as_chunks::<8>());
    ca.iter()
        .zip(cb)
        .all(|(x, y)| u64::from_ne_bytes(*x) == u64::from_ne_bytes(*y))
        && ra == rb
}

/// One [`JsonCache`] line: the text and its JSONB.
struct CacheEntry {
    text: Vec<u8>,
    blob: Rc<Vec<u8>>,
}

impl JsonCache {
    /// Drop every entry (`jsonCacheDelete`).
    pub(crate) fn clear(&self) {
        let mut a = self.a.borrow_mut();
        if !a.is_empty() {
            a.clear();
        }
    }

    /// `jsonCacheSearch`: the cached JSONB of `z`, made the most recently
    /// used entry.
    fn search(&self, z: &[u8]) -> Option<Rc<Vec<u8>>> {
        let mut a = self.a.borrow_mut();
        let i = a.iter().position(|e| same_bytes(&e.text, z))?;
        let e = a.remove(i);
        let blob = Rc::clone(&e.blob);
        a.push(e);
        Some(blob)
    }

    /// `jsonConvertTextToBlob` + `jsonCacheInsert`: the JSONB of the text
    /// `z`, which joins the cache (the least recently used entry, whose
    /// allocations are reused, leaves it when it is full); `None` when
    /// it does not parse.
    fn parse(&self, z: &[u8]) -> Option<Rc<Vec<u8>>> {
        let mut a = self.a.borrow_mut();
        let mut e = if a.len() >= JSON_CACHE_SIZE {
            a.remove(0)
        } else {
            CacheEntry {
                text: Vec::new(),
                blob: Rc::new(Vec::new()),
            }
        };
        match Rc::get_mut(&mut e.blob) {
            // No caller holds the evicted JSONB: convert into its buffer.
            Some(slot) => *slot = parse_text_into(z, core::mem::take(slot)).ok()?.blob,
            None => e.blob = Rc::new(parse_text(z).ok()?.blob),
        }
        e.text.clear();
        e.text.extend_from_slice(z);
        let blob = Rc::clone(&e.blob);
        a.push(e);
        Some(blob)
    }
}

/// The JSONB of a document argument ([`doc_arg`]): the argument's own
/// bytes, a conversion, or a [`JsonCache`] entry.
pub(crate) enum Doc<'a> {
    Borrowed(&'a [u8]),
    Owned(Vec<u8>),
    Shared(Rc<Vec<u8>>),
}

impl core::ops::Deref for Doc<'_> {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        match self {
            Doc::Borrowed(b) => b,
            Doc::Owned(b) => b,
            Doc::Shared(b) => b,
        }
    }
}

impl Doc<'_> {
    /// The JSONB, owned.
    fn into_owned(self) -> Vec<u8> {
        match self {
            Doc::Borrowed(b) => b.to_vec(),
            Doc::Owned(b) => b,
            Doc::Shared(b) => Rc::try_unwrap(b).unwrap_or_else(|b| b.to_vec()),
        }
    }
}

/// `jsonParseFuncArg`: the JSONB of a document argument (`None` for NULL)
/// — a blob `jsonArgIsJsonb` takes as is, anything else its text
/// converted (`jsonConvertTextToBlob`), `malformed JSON` when it does not
/// parse. A text argument is looked up in, and its conversion added to,
/// the statement's `cache`.
pub(crate) fn doc_arg<'a>(v: &'a Value, cache: Option<&JsonCache>) -> Result<Option<Doc<'a>>> {
    match v {
        Value::Null => Ok(None),
        Value::Blob(b) if jsonb_arg_is_jsonb(b) => Ok(Some(Doc::Borrowed(b))),
        Value::Text(t) if cache.is_some() && !t.as_bytes().is_empty() => {
            let z = t.as_bytes();
            match cache.and_then(|c| c.search(z).or_else(|| c.parse(z))) {
                Some(b) => Ok(Some(Doc::Shared(b))),
                None => Err(malformed()),
            }
        }
        other => {
            let z = arg_text(other);
            if z.is_empty() {
                return Err(malformed());
            }
            match parse_text(&z) {
                Ok(p) => Ok(Some(Doc::Owned(p.blob))),
                Err(_) => Err(malformed()),
            }
        }
    }
}

/// [`doc_arg`], owned (for the editors).
fn doc_blob(v: &Value, cache: Option<&JsonCache>) -> Result<Option<Vec<u8>>> {
    Ok(doc_arg(v, cache)?.map(Doc::into_owned))
}

/// `jsonFunctionArgToBlob`: the JSONB of a value argument.
fn value_blob(v: &Value, subtype: bool) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    match v {
        Value::Null => out.push(JSONB_NULL),
        Value::Blob(b) => {
            if !jsonb_arg_is_jsonb(b) {
                return Err(Error::Error("JSON cannot hold BLOB values".into()));
            }
            out.extend_from_slice(b);
        }
        Value::Text(t) => {
            if subtype {
                return convert_text_to_blob(t.as_bytes()).ok_or_else(malformed);
            }
            append_node(
                &mut out,
                JSONB_TEXTRAW,
                t.as_bytes().len(),
                Some(t.as_bytes()),
            );
        }
        Value::Real(r) => {
            let z = crate::func::ops::to_text(&Value::Real(*r));
            let z = z.as_bytes();
            if z.first() == Some(&b'I') {
                append_node(&mut out, JSONB_FLOAT, 5, Some(b"9e999"));
            } else if z.starts_with(b"-I") {
                append_node(&mut out, JSONB_FLOAT, 6, Some(b"-9e999"));
            } else {
                append_node(&mut out, JSONB_FLOAT, z.len(), Some(z));
            }
        }
        Value::Integer(i) => {
            let z = alloc::format!("{i}");
            append_node(&mut out, JSONB_INT, z.len(), Some(z.as_bytes()));
        }
    }
    Ok(out)
}

/// `jsonReturnParse`: the edited document as JSON text, or as JSONB.
fn return_parse(b: Vec<u8>, jsonb: bool) -> Result<Value> {
    if jsonb {
        Ok(Value::Blob(b))
    } else {
        Ok(text_value(blob_text(&b)?))
    }
}

fn edit_error(e: EditErr, path: &str) -> Error {
    match e {
        EditErr::NotArray => Error::Error(alloc::format!(
            "not an array element: {}",
            super::json::path_q(path)
        )),
        EditErr::Lookup(e) => lookup_error(e, path),
    }
}

/// `jsonInsertIntoBlob` (`json_set`, `json_insert`, `json_replace`,
/// `json_array_insert` and their `jsonb_*` forms): `args` are the document
/// and the path/value pairs, `subtype(i)` whether argument `i` carries the
/// JSON subtype.
pub(crate) fn insert_into_blob(
    args: &[Value],
    op: EditOp,
    subtype: impl Fn(usize) -> bool,
    jsonb: bool,
    cache: Option<&JsonCache>,
) -> Result<Value> {
    let e_edit = match op {
        EditOp::Replace => JEDIT_REPL,
        EditOp::Insert => JEDIT_INS,
        EditOp::Set => JEDIT_SET,
        EditOp::ArrayInsert => JEDIT_AINS,
    };
    let Some(b) = doc_blob(&args[0], cache)? else {
        return Ok(Value::Null);
    };
    let mut p = JParse::new(b);
    let mut i = 1;
    while i + 1 < args.len() {
        let Some((z, zb)) = path_arg(&args[i]) else {
            i += 2;
            continue;
        };
        if zb.first() != Some(&b'$') {
            return Err(lookup_error(LookupErr::PathError, &z.text()));
        }
        let ax = value_blob(&args[i + 1], subtype(i + 1))?;
        let rc: core::result::Result<usize, EditErr> = if zb.len() == 1 {
            match e_edit {
                JEDIT_REPL | JEDIT_SET => {
                    let n = p.b.len();
                    let n_ax = ax.len();
                    p.edit(0, n, Some(&ax), n_ax);
                    Ok(0)
                }
                JEDIT_AINS => Err(EditErr::NotArray),
                _ => Ok(0),
            }
        } else {
            p.e_edit = e_edit;
            p.ins = ax;
            p.delta = 0;
            p.depth = 0;
            p.lookup_step(0, &zb[1..], b'$', 0)
        };
        match rc {
            Ok(_) | Err(EditErr::Lookup(LookupErr::NotFound)) => {}
            Err(e) => return Err(edit_error(e, &z.text())),
        }
        i += 2;
    }
    return_parse(p.b, jsonb)
}

/// `jsonRemoveFunc` (`json_remove` / `jsonb_remove`).
pub(crate) fn remove(args: &[Value], jsonb: bool, cache: Option<&JsonCache>) -> Result<Value> {
    let Some(b) = doc_blob(&args[0], cache)? else {
        return Ok(Value::Null);
    };
    let mut p = JParse::new(b);
    for a in &args[1..] {
        let Some((z, zb)) = path_arg(a) else {
            return Ok(Value::Null);
        };
        if zb.first() != Some(&b'$') {
            return Err(lookup_error(LookupErr::PathError, &z.text()));
        }
        if zb.len() == 1 {
            return Ok(Value::Null);
        }
        p.e_edit = JEDIT_DEL;
        p.delta = 0;
        match p.lookup_step(0, &zb[1..], b'$', 0) {
            Ok(_) | Err(EditErr::Lookup(LookupErr::NotFound)) => {}
            Err(e) => return Err(edit_error(e, &z.text())),
        }
    }
    return_parse(p.b, jsonb)
}

/// The failures of `jsonMergePatch`.
enum MergeErr {
    Malformed,
    TooDeep,
}

/// `jsonMergePatch`: apply the RFC 7396 patch at `patch[ip]` to the
/// target at `t.b[it]`.
fn merge_patch(
    t: &mut JParse,
    it: usize,
    patch: &[u8],
    ip: usize,
    depth: usize,
) -> core::result::Result<(), MergeErr> {
    let psize_p = |i: usize| jsonb_payload_size(patch, i);
    if patch[ip] & 0x0f != JSONB_OBJECT {
        let (n, sz) = psize_p(ip);
        let sz_patch = n + sz;
        let (n, sz) = t.psize(it);
        let sz_target = n + sz;
        t.edit(it, sz_target, Some(&patch[ip..ip + sz_patch]), sz_patch);
        return Ok(());
    }
    if t.b[it] & 0x0f != JSONB_OBJECT {
        let (n, sz) = t.psize(it);
        t.edit(it + n, sz, None, 0);
        let x = t.b[it];
        t.b[it] = (x & 0xf0) | JSONB_OBJECT;
    }
    let (n, sz) = psize_p(ip);
    if n == 0 {
        return Err(MergeErr::Malformed);
    }
    let mut ipc = ip + n;
    let ip_end = ipc + sz;
    let (n, sz) = t.psize(it);
    if n == 0 {
        return Err(MergeErr::Malformed);
    }
    let it_start = it + n;
    let it_end_be = it_start + sz;
    while ipc < ip_end {
        let ip_label = ipc;
        let ep_label = patch[ipc] & 0x0f;
        if !(JSONB_TEXT..=JSONB_TEXTRAW).contains(&ep_label) {
            return Err(MergeErr::Malformed);
        }
        let (np_label, szp_label) = psize_p(ipc);
        if np_label == 0 {
            return Err(MergeErr::Malformed);
        }
        let ip_value = ipc + np_label + szp_label;
        if ip_value >= ip_end {
            return Err(MergeErr::Malformed);
        }
        let (np_value, szp_value) = psize_p(ip_value);
        if np_value == 0 {
            return Err(MergeErr::Malformed);
        }
        ipc = ip_value + np_value + szp_value;
        if ipc > ip_end {
            return Err(MergeErr::Malformed);
        }
        let mut itc = it_start;
        let it_end = (it_end_be as i64 + t.delta) as usize;
        let (mut it_label, mut nt_label, mut szt_label) = (0, 0, 0);
        let (mut nt_value, mut szt_value, mut it_value) = (0, 0, 0);
        while itc < it_end {
            it_label = itc;
            let et_label = t.b[itc] & 0x0f;
            if !(JSONB_TEXT..=JSONB_TEXTRAW).contains(&et_label) {
                return Err(MergeErr::Malformed);
            }
            (nt_label, szt_label) = t.psize(itc);
            if nt_label == 0 {
                return Err(MergeErr::Malformed);
            }
            it_value = it_label + nt_label + szt_label;
            if it_value >= it_end {
                return Err(MergeErr::Malformed);
            }
            (nt_value, szt_value) = t.psize(it_value);
            if nt_value == 0 {
                return Err(MergeErr::Malformed);
            }
            if it_value + nt_value + szt_value > it_end {
                return Err(MergeErr::Malformed);
            }
            let equal = label_compare(
                &patch[ip_label + np_label..ip_label + np_label + szp_label],
                ep_label == JSONB_TEXT || ep_label == JSONB_TEXTRAW,
                &t.b[it_label + nt_label..it_label + nt_label + szt_label],
                et_label == JSONB_TEXT || et_label == JSONB_TEXTRAW,
            );
            if equal {
                break;
            }
            itc = it_value + nt_value + szt_value;
        }
        let x = patch[ip_value] & 0x0f;
        if itc < it_end {
            if x == 0 {
                t.edit(
                    it_label,
                    nt_label + szt_label + nt_value + szt_value,
                    None,
                    0,
                );
            } else {
                let saved = t.delta;
                t.delta = 0;
                if depth >= JSON_MAX_DEPTH {
                    return Err(MergeErr::TooDeep);
                }
                merge_patch(t, it_value, patch, ip_value, depth + 1)?;
                t.delta += saved;
            }
        } else if x > 0 {
            let sz_new = szp_label + np_label;
            if patch[ip_value] & 0x0f != JSONB_OBJECT {
                let total = szp_value + np_value + sz_new;
                t.edit(it_end, 0, None, total);
                t.b[it_end..it_end + sz_new].copy_from_slice(&patch[ip_label..ip_label + sz_new]);
                t.b[it_end + sz_new..it_end + total]
                    .copy_from_slice(&patch[ip_value..ip_value + szp_value + np_value]);
            } else {
                t.edit(it_end, 0, None, sz_new + 1);
                t.b[it_end..it_end + sz_new].copy_from_slice(&patch[ip_label..ip_label + sz_new]);
                t.b[it_end + sz_new] = 0x00;
                let saved = t.delta;
                t.delta = 0;
                if depth >= JSON_MAX_DEPTH {
                    return Err(MergeErr::TooDeep);
                }
                merge_patch(t, it_end + sz_new, patch, ip_value, depth + 1)?;
                t.delta += saved;
            }
        }
    }
    if t.delta != 0 {
        t.after_edit_size_adjust(it);
    }
    Ok(())
}

/// `jsonPatchFunc` (`json_patch` / `jsonb_patch`).
pub(crate) fn patch(
    target: &Value,
    p: &Value,
    jsonb: bool,
    cache: Option<&JsonCache>,
) -> Result<Value> {
    let Some(tb) = doc_blob(target, cache)? else {
        return Ok(Value::Null);
    };
    let Some(pb) = doc_blob(p, cache)? else {
        return Ok(Value::Null);
    };
    let mut t = JParse::new(tb);
    match merge_patch(&mut t, 0, &pb, 0, 0) {
        Ok(()) => return_parse(t.b, jsonb),
        Err(MergeErr::TooDeep) => Err(Error::Error("JSON nested too deep".into())),
        Err(MergeErr::Malformed) => Err(malformed()),
    }
}

/// `jsonTranslateBlobToPrettyText`.
fn pretty_text(b: &[u8], i: usize, out: &mut JsonOut, indent: &[u8], level: &mut usize) -> usize {
    let (n, sz) = jsonb_payload_size(b, i);
    if n == 0 {
        out.malformed = true;
        return b.len() + 1;
    }
    let push_indent = |out: &mut JsonOut, level: usize| {
        for _ in 0..level {
            out.buf.extend_from_slice(indent);
        }
    };
    match b[i] & 0x0f {
        t @ (JSONB_ARRAY | JSONB_OBJECT) => {
            let object = t == JSONB_OBJECT;
            let mut j = i + n;
            let end = j + sz;
            out.buf.push(if object { b'{' } else { b'[' });
            if j < end {
                out.buf.push(b'\n');
                *level += 1;
                if *level >= JSON_MAX_DEPTH {
                    out.too_deep = true;
                }
                while !out.has_err() {
                    push_indent(out, *level);
                    if object {
                        j = translate_to_text(b, j, out, &mut 0);
                        if j > end {
                            out.malformed = true;
                            break;
                        }
                        out.buf.extend_from_slice(b": ");
                    }
                    j = pretty_text(b, j, out, indent, level);
                    if j >= end {
                        if !object && j > end {
                            out.malformed = true;
                        }
                        break;
                    }
                    out.buf.extend_from_slice(b",\n");
                }
                out.buf.push(b'\n');
                *level -= 1;
                push_indent(out, *level);
            }
            out.buf.push(if object { b'}' } else { b']' });
            end
        }
        _ => translate_to_text(b, i, out, &mut 0),
    }
}

/// `jsonPrettyFunc` over the JSONB `b`; `indent` is the INDENT argument
/// (`None`: four spaces).
pub(crate) fn pretty(b: &[u8], indent: Option<&Value>) -> Result<Value> {
    let ind = match indent.and_then(path_arg) {
        Some((_, zb)) => zb,
        None => Cow::Borrowed(&b"    "[..]),
    };
    let mut out = JsonOut::default();
    pretty_text(b, 0, &mut out, &ind, &mut 0);
    Ok(text_value(out.finish()?))
}

// ---------------------------------------------------------------------
// The SQL functions' entry points (jsonParseFuncArg + the walks above)
// ---------------------------------------------------------------------

/// `json(X)` / `jsonb(X)` (`jsonRemoveFunc` with one argument).
pub(crate) fn json_fn(v: &Value, jsonb: bool, cache: Option<&JsonCache>) -> Result<Value> {
    match doc_arg(v, cache)? {
        None => Ok(Value::Null),
        Some(Doc::Owned(b)) if jsonb => Ok(Value::Blob(b)),
        Some(b) => json_func(&b, jsonb),
    }
}

/// `json_type(X [, PATH])` (`jsonTypeFunc`).
pub(crate) fn json_type_fn(v: &[Value], cache: Option<&JsonCache>) -> Result<Value> {
    match doc_arg(&v[0], cache)? {
        None => Ok(Value::Null),
        Some(b) => json_type(&b, v.get(1)),
    }
}

/// `json_array_length(X [, PATH])` (`jsonArrayLengthFunc`).
pub(crate) fn json_array_length_fn(v: &[Value], cache: Option<&JsonCache>) -> Result<Value> {
    match doc_arg(&v[0], cache)? {
        None => Ok(Value::Null),
        Some(b) => json_array_length(&b, v.get(1)),
    }
}

/// `json_extract` / `jsonb_extract` / `->` / `->>` (`jsonExtractFunc`);
/// `paths` holds at least one path.
/// The flag is whether the result carries the JSON subtype (see
/// [`extract`]).
pub(crate) fn extract_fn(
    doc: &Value,
    paths: &[Value],
    mode: ExtractMode,
    cache: Option<&JsonCache>,
) -> Result<(Value, bool)> {
    match doc_arg(doc, cache)? {
        None => Ok((Value::Null, false)),
        Some(b) => extract(&b, paths, mode),
    }
}

/// `json_pretty(X [, INDENT])` (`jsonPrettyFunc`).
pub(crate) fn pretty_fn(v: &[Value], cache: Option<&JsonCache>) -> Result<Value> {
    match doc_arg(&v[0], cache)? {
        None => Ok(Value::Null),
        Some(b) => pretty(&b, v.get(1)),
    }
}

/// `json_quote(X)` (`jsonQuoteFunc`); `subtype`: X carries the JSON
/// subtype.
pub(crate) fn quote_fn(v: &Value, subtype: bool) -> Result<Value> {
    let mut out = JsonOut::with_capacity(match v {
        Value::Text(t) => t.byte_len() + 2,
        _ => 24,
    });
    if let Some(e) = append_sql_value(&mut out, v, subtype) {
        return Err(e);
    }
    Ok(text_value(out.finish()?))
}

/// `json_valid(X [, FLAGS])` (`jsonValidFunc`), FLAGS already checked.
pub(crate) fn valid_fn(v: &Value, flags: i64) -> Value {
    match v {
        Value::Null => Value::Null,
        Value::Blob(b) if jsonb_arg_is_jsonb(b) => Value::Integer(
            (flags & 0x04 != 0
                || (flags & 0x08 != 0 && super::json::jsonb_validity_check(b, 0, b.len(), 1) == 0))
                as i64,
        ),
        other => {
            if flags & 0x03 == 0 {
                return Value::Integer(0);
            }
            let z = arg_text(other);
            let ok = !z.is_empty()
                && matches!(parse_text(&z), Ok(p) if flags & 0x02 != 0 || !p.has_nonstd);
            Value::Integer(ok as i64)
        }
    }
}

/// `json_error_position(X)` (`jsonErrorFunc`).
pub(crate) fn error_position_fn(v: &Value) -> Value {
    match v {
        Value::Null => Value::Null,
        Value::Blob(b) if jsonb_arg_is_jsonb(b) => {
            Value::Integer(super::json::jsonb_validity_check(b, 0, b.len(), 1) as i64)
        }
        other => {
            let z = arg_text(other);
            match parse_text(&z) {
                Ok(_) => Value::Integer(0),
                Err(i_err) => {
                    // The byte offset as a character offset.
                    let n = z
                        .iter()
                        .take(i_err)
                        .take_while(|&&c| c != 0)
                        .filter(|&&c| c & 0xc0 != 0x80)
                        .count();
                    Value::Integer(n as i64 + 1)
                }
            }
        }
    }
}
