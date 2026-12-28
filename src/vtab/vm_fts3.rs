//! A port of SQLite's FTS3/FTS4 full-text search extension (ext/fts3) as
//! modules of the VM (`crate::vm::codegen::vtab::VtabModule`):
//!
//! * `fts3` / `fts4` ([`table`]): fts3.c (the virtual table, the query
//!   evaluation in [`eval`], the doclist merges in [`doclist`]),
//!   fts3_write.c ([`write`]: the pending-terms tables, the segment
//!   readers and writers, merges, incremental merges, the integrity check
//!   and xUpdate), fts3_expr.c ([`expr`]: the MATCH parser, standard query
//!   syntax) and fts3_snippet.c ([`snippet`]: `snippet()`, `offsets()`,
//!   `matchinfo()`).
//! * `fts4aux` ([`aux`]): fts3_aux.c.
//! * `fts3tokenize` ([`tokvtab`]) and the tokenizers ([`tokenizer`],
//!   [`unicode`]): fts3_tokenize_vtab.c, fts3_tokenizer.c,
//!   fts3_tokenizer1.c, fts3_porter.c, fts3_unicode.c, fts3_unicode2.c.
//!
//! The shadow tables (`%_content`, `%_segments`, `%_segdir`, `%_docsize`,
//! `%_stat`) are written by the very SQL statements fts3_write.c prepares,
//! compiled by the VM and run on the table's database ([`io`]), so that
//! the b-trees end up byte-identical to SQLite's.

// The port keeps the C code's indexed loops.
#![allow(clippy::needless_range_loop, clippy::explicit_counter_loop)]

pub(crate) mod authstmt;
pub(crate) mod aux;
pub(crate) mod doclist;
pub(crate) mod eval;
pub(crate) mod expr;
pub(crate) mod incrmerge;
pub(crate) mod io;
pub(crate) mod merge;
pub(crate) mod segment;
pub(crate) mod snippet;
pub(crate) mod table;
pub(crate) mod tokenizer;
pub(crate) mod tokvtab;
pub(crate) mod unicode;
pub(crate) mod update;
pub(crate) mod write;

use crate::error::Error;
use alloc::string::String;

// ---------------------------------------------------------------------
// fts3Int.h constants
// ---------------------------------------------------------------------

/// `SQLITE_FTS3_MAX_EXPR_DEPTH`.
pub(crate) const SQLITE_FTS3_MAX_EXPR_DEPTH: i32 = 12;
/// `FTS3_MERGE_COUNT`.
pub(crate) const FTS3_MERGE_COUNT: i32 = 16;
/// `FTS3_MAX_PENDING_DATA`.
pub(crate) const FTS3_MAX_PENDING_DATA: i64 = 1024 * 1024;
/// `FTS3_VARINT_MAX`.
pub(crate) const FTS3_VARINT_MAX: usize = 10;
/// `FTS3_BUFFER_PADDING`.
pub(crate) const FTS3_BUFFER_PADDING: usize = 8;
/// `FTS3_SEGDIR_MAXLEVEL`.
pub(crate) const FTS3_SEGDIR_MAXLEVEL: i64 = 1024;
/// `POS_COLUMN`.
pub(crate) const POS_COLUMN: u8 = 1;
/// `POS_END`.
pub(crate) const POS_END: u8 = 0;
/// `LARGEST_INT64`.
pub(crate) const LARGEST_INT64: i64 = i64::MAX;
/// `SMALLEST_INT64`.
pub(crate) const SMALLEST_INT64: i64 = i64::MIN;

/// `FTSQUERY_NEAR`.
pub(crate) const FTSQUERY_NEAR: i32 = 1;
/// `FTSQUERY_NOT`.
pub(crate) const FTSQUERY_NOT: i32 = 2;
/// `FTSQUERY_AND`.
pub(crate) const FTSQUERY_AND: i32 = 3;
/// `FTSQUERY_OR`.
pub(crate) const FTSQUERY_OR: i32 = 4;
/// `FTSQUERY_PHRASE`.
pub(crate) const FTSQUERY_PHRASE: i32 = 5;

/// `FTS3_SEGCURSOR_PENDING`.
pub(crate) const FTS3_SEGCURSOR_PENDING: i32 = -1;
/// `FTS3_SEGCURSOR_ALL`.
pub(crate) const FTS3_SEGCURSOR_ALL: i32 = -2;

/// `FTS3_SEGMENT_REQUIRE_POS`.
pub(crate) const FTS3_SEGMENT_REQUIRE_POS: i32 = 0x01;
/// `FTS3_SEGMENT_IGNORE_EMPTY`.
pub(crate) const FTS3_SEGMENT_IGNORE_EMPTY: i32 = 0x02;
/// `FTS3_SEGMENT_COLUMN_FILTER`.
pub(crate) const FTS3_SEGMENT_COLUMN_FILTER: i32 = 0x04;
/// `FTS3_SEGMENT_PREFIX`.
pub(crate) const FTS3_SEGMENT_PREFIX: i32 = 0x08;
/// `FTS3_SEGMENT_SCAN`.
pub(crate) const FTS3_SEGMENT_SCAN: i32 = 0x10;
/// `FTS3_SEGMENT_FIRST`.
pub(crate) const FTS3_SEGMENT_FIRST: i32 = 0x20;

// SQLite result codes the port passes around.
/// `SQLITE_ERROR`.
pub(crate) const SQLITE_ERROR: i32 = 1;
/// `SQLITE_NOMEM`.
pub(crate) const SQLITE_NOMEM: i32 = 7;
/// `SQLITE_TOOBIG`.
pub(crate) const SQLITE_TOOBIG: i32 = 18;
/// `SQLITE_CONSTRAINT`.
pub(crate) const SQLITE_CONSTRAINT: i32 = 19;
/// `SQLITE_MISMATCH`.
pub(crate) const SQLITE_MISMATCH: i32 = 20;
/// `SQLITE_CORRUPT_VTAB`.
pub(crate) const SQLITE_CORRUPT_VTAB: i32 = 267;

/// `SQLITE_READONLY`.
const SQLITE_READONLY: i32 = 8;

/// `sqlite3ErrStr(SQLITE_READONLY)`, the error of a write to a read-only
/// database.
const READONLY_MSG: &str = "attempt to write a readonly database";

/// `SQLITE_AUTH`.
const SQLITE_AUTH: i32 = 23;

/// `sqlite3ErrStr(SQLITE_AUTH)`: an internal statement the authorizer
/// denied, reported by its code alone.
const AUTH_MSG: &str = "authorization denied";

/// The error a method returns with result code `rc` and no message of its
/// own (`sqlite3ErrStr(rc)` is what the VM reports).
pub(crate) fn rc_err(rc: i32) -> Error {
    match rc {
        SQLITE_CORRUPT_VTAB => {
            Error::CorruptCode(String::from("database disk image is malformed"), rc)
        }
        11 => Error::Corrupt(String::from("database disk image is malformed")),
        SQLITE_CONSTRAINT => Error::ConstraintCode(String::from("constraint failed"), 19),
        SQLITE_NOMEM => Error::Error(String::from("out of memory")),
        SQLITE_TOOBIG => Error::Error(String::from("string or blob too big")),
        SQLITE_MISMATCH => Error::Error(String::from("datatype mismatch")),
        SQLITE_READONLY => Error::Error(String::from(READONLY_MSG)),
        SQLITE_AUTH => Error::Error(String::from(AUTH_MSG)),
        _ => Error::Error(String::from("SQL logic error")),
    }
}

/// `FTS_CORRUPT_VTAB`.
pub(crate) fn corrupt() -> Error {
    rc_err(SQLITE_CORRUPT_VTAB)
}

/// The primary result code of an error (for the module boundary, where
/// only `zErrMsg` or `sqlite3ErrStr(rc)` reaches the user).
pub(crate) fn err_rc(e: &Error) -> i32 {
    match e {
        Error::Corrupt(_) | Error::CorruptCode(..) => SQLITE_CORRUPT_VTAB,
        Error::Constraint(_) | Error::ConstraintCode(..) => SQLITE_CONSTRAINT,
        Error::Busy | Error::BusySnapshot => 5,
        Error::Locked(_) => 6,
        Error::Error(m) if m == READONLY_MSG => SQLITE_READONLY,
        Error::Error(m) if m == AUTH_MSG => SQLITE_AUTH,
        e if e.code() & 0xff == SQLITE_MISMATCH => SQLITE_MISMATCH,
        e if e.code() & 0xff == SQLITE_TOOBIG => SQLITE_TOOBIG,
        _ => SQLITE_ERROR,
    }
}

// ---------------------------------------------------------------------
// Varints (fts3.c): FTS3 varints are little-endian base-128, up to 10
// bytes. Reads past the end of a buffer see zero bytes, as the C code
// reads the zero padding it allocates after every buffer.
// ---------------------------------------------------------------------

/// The byte at `i` of `a`, or 0 past its end (the padding).
#[inline]
pub(crate) fn at(a: &[u8], i: usize) -> u8 {
    a.get(i).copied().unwrap_or(0)
}

/// `sqlite3Fts3PutVarint`: append `v` to `out`; the number of bytes.
pub(crate) fn put_varint(out: &mut alloc::vec::Vec<u8>, v: i64) -> usize {
    let mut vu = v as u64;
    let n0 = out.len();
    loop {
        out.push(((vu & 0x7f) | 0x80) as u8);
        vu >>= 7;
        if vu == 0 {
            break;
        }
    }
    let last = out.len() - 1;
    out[last] &= 0x7f;
    out.len() - n0
}

/// `sqlite3Fts3PutVarint` into `buf[at..]` (which must be large enough).
pub(crate) fn put_varint_at(buf: &mut [u8], pos: usize, v: i64) -> usize {
    let mut vu = v as u64;
    let mut q = pos;
    loop {
        buf[q] = ((vu & 0x7f) | 0x80) as u8;
        q += 1;
        vu >>= 7;
        if vu == 0 {
            break;
        }
    }
    buf[q - 1] &= 0x7f;
    q - pos
}

/// `sqlite3Fts3GetVarintU`: the value at `a[i..]` and its length.
pub(crate) fn get_varint_u(a: &[u8], i: usize) -> (u64, usize) {
    let mut b: u64 = 0;
    let mut p = i;
    let mut shift = 0;
    // The C code reads at most 10 bytes (shift 0..63).
    loop {
        let c = u64::from(at(a, p));
        p += 1;
        b = b.wrapping_add((c & 0x7f) << shift);
        if c & 0x80 == 0 || shift >= 63 {
            break;
        }
        shift += 7;
    }
    (b, p - i)
}

/// `sqlite3Fts3GetVarint`.
pub(crate) fn get_varint(a: &[u8], i: usize) -> (i64, usize) {
    let (v, n) = get_varint_u(a, i);
    (v as i64, n)
}

/// `sqlite3Fts3GetVarintBounded`: as [`get_varint`], bytes at or past
/// `end` reading as zero.
pub(crate) fn get_varint_bounded(a: &[u8], i: usize, end: usize) -> (i64, usize) {
    let mut b: u64 = 0;
    let mut p = i;
    let mut shift = 0;
    while shift <= 63 {
        let c = if p < end { u64::from(at(a, p)) } else { 0 };
        p += 1;
        b = b.wrapping_add((c & 0x7f) << shift);
        if c & 0x80 == 0 {
            break;
        }
        shift += 7;
    }
    (b as i64, p - i)
}

/// `fts3GetVarint32` / `sqlite3Fts3GetVarint32`: a varint truncated to a
/// non-negative 32-bit value.
pub(crate) fn get_varint32(a: &[u8], i: usize) -> (i32, usize) {
    let mut v: u32 = u32::from(at(a, i));
    if v & 0x80 == 0 {
        return (v as i32, 1);
    }
    v &= 0x7f;
    let b1 = u32::from(at(a, i + 1));
    v |= b1 << 7;
    if v & 0x4000 == 0 {
        return (v as i32, 2);
    }
    v &= 0x3fff;
    let b2 = u32::from(at(a, i + 2));
    v |= b2 << 14;
    if v & 0x20_0000 == 0 {
        return (v as i32, 3);
    }
    v &= 0x1f_ffff;
    let b3 = u32::from(at(a, i + 3));
    v |= b3 << 21;
    if v & 0x1000_0000 == 0 {
        return (v as i32, 4);
    }
    v &= 0x0fff_ffff;
    let b4 = u32::from(at(a, i + 4));
    ((v | ((b4 & 0x07) << 28)) as i32, 5)
}

/// `sqlite3Fts3VarintLen`.
pub(crate) fn varint_len(v: u64) -> usize {
    let mut i = 0;
    let mut v = v;
    loop {
        i += 1;
        v >>= 7;
        if v == 0 {
            return i;
        }
    }
}

/// `sqlite3_strnicmp(a, b, n) == 0` on byte strings (shorter strings end
/// with a NUL).
pub(crate) fn strnicmp_eq(a: &[u8], b: &[u8], n: usize) -> bool {
    for i in 0..n {
        let x = at(a, i).to_ascii_lowercase();
        let y = at(b, i).to_ascii_lowercase();
        if x != y {
            return false;
        }
        if x == 0 {
            return true;
        }
    }
    true
}

/// `memcmp(a, b, n)` with C sign semantics.
pub(crate) fn memcmp(a: &[u8], b: &[u8], n: usize) -> i32 {
    for i in 0..n {
        let x = at(a, i);
        let y = at(b, i);
        if x != y {
            return i32::from(x) - i32::from(y);
        }
    }
    0
}

/// The text of a string for `%Q`: single-quoted, quotes doubled.
pub(crate) fn quote_q(z: &str) -> String {
    let mut s = String::with_capacity(z.len() + 2);
    s.push('\'');
    for c in z.chars() {
        if c == '\'' {
            s.push('\'');
        }
        s.push(c);
    }
    s.push('\'');
    s
}

/// An identifier double-quoted (`"%w"`).
pub(crate) fn quote_id(z: &str) -> String {
    let mut s = String::with_capacity(z.len() + 2);
    s.push('"');
    for c in z.chars() {
        if c == '"' {
            s.push('"');
        }
        s.push(c);
    }
    s.push('"');
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    #[test]
    fn varint_roundtrip() {
        for v in [
            0i64,
            1,
            127,
            128,
            300,
            16383,
            16384,
            1 << 40,
            -1,
            i64::MIN,
            i64::MAX,
        ] {
            let mut b = Vec::new();
            let n = put_varint(&mut b, v);
            assert_eq!(n, b.len());
            assert_eq!(n, varint_len(v as u64));
            assert_eq!(get_varint(&b, 0), (v, n));
        }
        let mut b = Vec::new();
        put_varint(&mut b, 0x7fff_ffff);
        assert_eq!(get_varint32(&b, 0).0, 0x7fff_ffff);
    }
}
