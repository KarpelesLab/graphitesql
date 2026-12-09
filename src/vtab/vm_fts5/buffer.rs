//! fts5_buffer.c and fts5_varint.c: growable byte buffers, the FTS5 varint
//! format (SQLite's), position-list readers / writers and the term set used
//! by the integrity check.
//!
//! `Fts5Buffer` is a plain `Vec<u8>` (`p` / `n` / `nSpace` are the vector's
//! pointer, length and capacity). The readers never index past the end of a
//! slice: where the C code relies on `FTS5_DATA_PADDING` zero bytes after a
//! page, a missing byte reads as 0.

use alloc::vec::Vec;

/// `Fts5Buffer`.
pub(crate) type Fts5Buffer = Vec<u8>;

/// The byte at `i`, or 0 past the end (the zero padding of the C buffers).
#[inline]
pub(crate) fn byte_at(a: &[u8], i: usize) -> u8 {
    a.get(i).copied().unwrap_or(0)
}

/// `sqlite3Fts5GetVarint`: the varint at the start of `p` and its length.
pub(crate) fn get_varint(p: &[u8]) -> (u64, usize) {
    let mut v: u64 = 0;
    for i in 0..8 {
        let b = byte_at(p, i);
        v = (v << 7) | u64::from(b & 0x7f);
        if b & 0x80 == 0 {
            return (v, i + 1);
        }
    }
    v = (v << 8) | u64::from(byte_at(p, 8));
    (v, 9)
}

/// `sqlite3Fts5GetVarint32` (`fts5GetVarint32`): a varint read as a 32-bit
/// value (values over 3 bytes are masked to 31 bits) and its length.
pub(crate) fn get_varint32(p: &[u8]) -> (u32, usize) {
    let a = byte_at(p, 0) as u32;
    if a & 0x80 == 0 {
        return (a, 1);
    }
    let b = byte_at(p, 1) as u32;
    if b & 0x80 == 0 {
        return (((a & 0x7f) << 7) | b, 2);
    }
    let c = byte_at(p, 2) as u32;
    if c & 0x80 == 0 {
        return (((a & 0x7f) << 14) | ((b & 0x7f) << 7) | c, 3);
    }
    let (v64, n) = get_varint(p);
    ((v64 as u32) & 0x7FFF_FFFF, n)
}

/// `fts5FastGetVarint32(a, iOff, nVal)`: read the varint at `*i_off` and
/// advance the offset.
#[inline]
pub(crate) fn fast_get_varint32(a: &[u8], i_off: &mut usize) -> u32 {
    let b = byte_at(a, *i_off);
    if b & 0x80 == 0 {
        *i_off += 1;
        return u32::from(b);
    }
    let (v, n) = get_varint32(a.get(*i_off..).unwrap_or(&[]));
    *i_off += n;
    v
}

/// `sqlite3Fts5PutVarint`: append the varint encoding of `v` to `out`,
/// returning the number of bytes written.
pub(crate) fn put_varint(out: &mut Vec<u8>, v: u64) -> usize {
    if v <= 0x7f {
        out.push(v as u8);
        return 1;
    }
    if v <= 0x3fff {
        out.push((((v >> 7) & 0x7f) | 0x80) as u8);
        out.push((v & 0x7f) as u8);
        return 2;
    }
    // fts5PutVarint64
    if v & (0xff00_0000u64 << 32) != 0 {
        let mut p = [0u8; 9];
        let mut v = v;
        p[8] = v as u8;
        v >>= 8;
        for i in (0..8).rev() {
            p[i] = ((v & 0x7f) | 0x80) as u8;
            v >>= 7;
        }
        out.extend_from_slice(&p);
        return 9;
    }
    let mut buf = [0u8; 10];
    let mut n = 0;
    let mut v = v;
    loop {
        buf[n] = ((v & 0x7f) | 0x80) as u8;
        n += 1;
        v >>= 7;
        if v == 0 {
            break;
        }
    }
    buf[0] &= 0x7f;
    for j in (0..n).rev() {
        out.push(buf[j]);
    }
    n
}

/// `sqlite3Fts5PutVarint` into a fixed buffer at `at` (the buffer must have
/// room): the number of bytes written.
pub(crate) fn put_varint_at(p: &mut [u8], at: usize, v: u64) -> usize {
    let mut tmp = Vec::with_capacity(9);
    let n = put_varint(&mut tmp, v);
    p[at..at + n].copy_from_slice(&tmp);
    n
}

/// `sqlite3Fts5GetVarintLen` (`iVal >= 128`; smaller values take 1 byte).
pub(crate) fn get_varint_len(i_val: u32) -> usize {
    if i_val < (1 << 7) {
        return 1;
    }
    if i_val < (1 << 14) {
        return 2;
    }
    if i_val < (1 << 21) {
        return 3;
    }
    if i_val < (1 << 28) {
        return 4;
    }
    5
}

/// `sqlite3Fts5BufferAppendVarint`.
#[inline]
pub(crate) fn append_varint(buf: &mut Fts5Buffer, v: i64) {
    put_varint(buf, v as u64);
}

/// `sqlite3Fts5BufferAppendBlob`.
#[inline]
pub(crate) fn append_blob(buf: &mut Fts5Buffer, data: &[u8]) {
    buf.extend_from_slice(data);
}

/// `sqlite3Fts5BufferAppendString` (without the terminator).
#[inline]
pub(crate) fn append_string(buf: &mut Fts5Buffer, z: &str) {
    buf.extend_from_slice(z.as_bytes());
}

/// `sqlite3Fts5BufferSet`.
#[inline]
pub(crate) fn buffer_set(buf: &mut Fts5Buffer, data: &[u8]) {
    buf.clear();
    buf.extend_from_slice(data);
}

/// `sqlite3Fts5Put32`.
#[inline]
pub(crate) fn put32(a: &mut [u8], v: i32) {
    a[..4].copy_from_slice(&(v as u32).to_be_bytes());
}

/// `sqlite3Fts5Get32`.
#[inline]
pub(crate) fn get32(a: &[u8]) -> i32 {
    u32::from_be_bytes([byte_at(a, 0), byte_at(a, 1), byte_at(a, 2), byte_at(a, 3)]) as i32
}

/// `FTS5_POS2COLUMN`.
#[inline]
pub(crate) fn pos2column(i_pos: i64) -> i32 {
    ((i_pos >> 32) & 0x7FFF_FFFF) as i32
}

/// `FTS5_POS2OFFSET`.
#[inline]
pub(crate) fn pos2offset(i_pos: i64) -> i32 {
    (i_pos & 0x7FFF_FFFF) as i32
}

/// `sqlite3Fts5PoslistNext64`: read the next position of the list `a` at
/// `*pi` into `*pi_off`. Returns true at EOF (with `*pi_off` set to -1).
pub(crate) fn poslist_next64(a: &[u8], pi: &mut usize, pi_off: &mut i64) -> bool {
    let n = a.len();
    let mut i = *pi;
    if i >= n {
        *pi_off = -1;
        return true;
    }
    let i_off = *pi_off;
    let mut i_val = fast_get_varint32(a, &mut i);
    if i_val <= 1 {
        if i_val == 0 {
            *pi = i;
            return false;
        }
        i_val = fast_get_varint32(a, &mut i);
        let i_off = i64::from(i_val) << 32;
        i_val = fast_get_varint32(a, &mut i);
        if i_val < 2 {
            // A corrupt record: stop parsing here.
            *pi_off = -1;
            return true;
        }
        *pi_off = i_off + (i64::from(i_val - 2) & 0x7FFF_FFFF);
    } else {
        *pi_off = (i_off & (0x7FFF_FFFFi64 << 32)) + ((i_off + i64::from(i_val - 2)) & 0x7FFF_FFFF);
    }
    *pi = i;
    false
}

/// `Fts5PoslistReader`: an iterator over a position list.
#[derive(Debug, Clone, Default)]
pub(crate) struct Fts5PoslistReader {
    /// `a` (a copy of the list).
    pub a: Vec<u8>,
    /// `i`: the current offset in `a`.
    pub i: usize,
    /// `bFlag`: for client use.
    pub b_flag: u8,
    /// `bEof`.
    pub b_eof: bool,
    /// `iPos`: `(iCol << 32) + iPos`.
    pub i_pos: i64,
}

impl Fts5PoslistReader {
    /// `sqlite3Fts5PoslistReaderInit`: returns `bEof`.
    pub fn init(a: &[u8]) -> Fts5PoslistReader {
        let mut r = Fts5PoslistReader {
            a: a.to_vec(),
            ..Default::default()
        };
        r.next();
        r
    }

    /// `sqlite3Fts5PoslistReaderNext`: returns `bEof`.
    pub fn next(&mut self) -> bool {
        if poslist_next64(&self.a, &mut self.i, &mut self.i_pos) {
            self.b_eof = true;
        }
        self.b_eof
    }
}

/// `sqlite3Fts5PoslistSafeAppend`.
pub(crate) fn poslist_safe_append(buf: &mut Fts5Buffer, pi_prev: &mut i64, i_pos: i64) {
    if i_pos >= *pi_prev {
        const COLMASK: i64 = 0x7FFF_FFFFi64 << 32;
        if (i_pos & COLMASK) != (*pi_prev & COLMASK) {
            buf.push(1);
            put_varint(buf, (i_pos >> 32) as u64);
            *pi_prev = i_pos & COLMASK;
        }
        put_varint(buf, ((i_pos - *pi_prev) + 2) as u64);
        *pi_prev = i_pos;
    }
}

/// `Fts5PoslistWriter`.
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Fts5PoslistWriter {
    /// `iPrev`.
    pub i_prev: i64,
}

impl Fts5PoslistWriter {
    /// `sqlite3Fts5PoslistWriterAppend`.
    pub fn append(&mut self, buf: &mut Fts5Buffer, i_pos: i64) {
        poslist_safe_append(buf, &mut self.i_prev, i_pos);
    }
}

/// `sqlite3Fts5IsBareword`.
pub(crate) fn is_bareword(t: u8) -> bool {
    const A: [u8; 128] = [
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x00 .. 0x0F
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, // 0x10 .. 0x1F
        0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, // 0x20 .. 0x2F
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, 0, // 0x30 .. 0x3F
        0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // 0x40 .. 0x4F
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 1, // 0x50 .. 0x5F
        0, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, // 0x60 .. 0x6F
        1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 1, 0, 0, 0, 0, 0, // 0x70 .. 0x7F
    ];
    (t & 0x80) != 0 || A[t as usize] != 0
}

/// `Fts5Termset`: a set of `(iIdx, term)` pairs (hash table of 512 slots,
/// as in C, so iteration-independent behaviour is identical).
#[derive(Debug, Clone)]
pub(crate) struct Fts5Termset {
    ap_hash: Vec<Vec<(i32, Vec<u8>)>>,
}

impl Default for Fts5Termset {
    fn default() -> Self {
        Fts5Termset {
            ap_hash: alloc::vec![Vec::new(); 512],
        }
    }
}

impl Fts5Termset {
    /// `sqlite3Fts5TermsetNew`.
    pub fn new() -> Fts5Termset {
        Fts5Termset::default()
    }

    /// `sqlite3Fts5TermsetAdd`: add the entry; returns `*pbPresent` (it was
    /// already there).
    pub fn add(&mut self, i_idx: i32, term: &[u8]) -> bool {
        let mut hash: u32 = 13;
        for &c in term.iter().rev() {
            // `pTerm[i]` is a (signed) char in C.
            hash = (hash << 3) ^ hash ^ (c as i8 as i32 as u32);
        }
        hash = (hash << 3) ^ hash ^ (i_idx as u32);
        let slot = (hash % 512) as usize;
        let bucket = &mut self.ap_hash[slot];
        if bucket.iter().any(|(i, t)| *i == i_idx && t == term) {
            return true;
        }
        bucket.push((i_idx, term.to_vec()));
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn varint_roundtrip() {
        for &v in &[
            0u64,
            1,
            127,
            128,
            16383,
            16384,
            2_097_151,
            2_097_152,
            (1 << 28) - 1,
            1 << 28,
            u32::MAX as u64,
            1 << 40,
            (1 << 56) - 1,
            1 << 56,
            u64::MAX,
        ] {
            let mut b = Vec::new();
            let n = put_varint(&mut b, v);
            assert_eq!(n, b.len());
            assert_eq!(get_varint(&b), (v, n), "{v}");
        }
    }

    #[test]
    fn poslist_roundtrip() {
        let mut buf = Vec::new();
        let mut w = Fts5PoslistWriter::default();
        let pos = [0i64, 3, 7, (1 << 32) + 2, (1 << 32) + 9, (3 << 32)];
        for &p in &pos {
            w.append(&mut buf, p);
        }
        let mut r = Fts5PoslistReader::init(&buf);
        let mut got = Vec::new();
        while !r.b_eof {
            got.push(r.i_pos);
            r.next();
        }
        assert_eq!(got, pos);
    }
}
