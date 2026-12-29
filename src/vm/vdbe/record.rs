//! Records: serial types, `OP_MakeRecord` encoding, `UnpackedRecord` and
//! `sqlite3VdbeRecordCompare` (vdbeaux.c).

use super::mem::*;
use crate::error::{Error, Result};
use crate::util::varint;
use crate::vm::schema::{KEYINFO_ORDER_BIGNULL, KEYINFO_ORDER_DESC, KeyInfo};
use alloc::vec::Vec;

/// `sqlite3SmallTypeSizes[]`: content size of serial types 0..=11.
const SMALL_TYPE_SIZES: [u8; 12] = [0, 1, 2, 3, 4, 6, 8, 8, 0, 0, 0, 0];

/// `sqlite3VdbeSerialTypeLen`.
#[inline]
pub fn serial_type_len(t: u32) -> u32 {
    if t >= 12 {
        (t - 12) / 2
    } else {
        SMALL_TYPE_SIZES[t as usize] as u32
    }
}

/// Read a varint32 (`getVarint32`): `(value, bytes)`; values past 32 bits
/// saturate to `u32::MAX` like the C macro.
#[inline]
pub fn get_varint32(b: &[u8]) -> (u32, usize) {
    if let Some(&b0) = b.first()
        && b0 < 0x80
    {
        return (b0 as u32, 1);
    }
    match varint::decode(b) {
        Some((v, n)) => (
            if v > u32::MAX as u64 {
                u32::MAX
            } else {
                v as u32
            },
            n,
        ),
        None => (0, b.len().max(1)),
    }
}

/// `vdbeRecordDecodeInt` / the integer arms of `sqlite3VdbeSerialGet`:
/// the big-endian, sign-extended integer of serial type `serial_type`
/// (1..=6, 8, 9; anything else is 0). `b` must hold the field's bytes.
#[inline(always)]
pub fn decode_int(serial_type: u32, b: &[u8]) -> i64 {
    match serial_type {
        1 => b[0] as i8 as i64,
        2 => i16::from_be_bytes([b[0], b[1]]) as i64,
        3 => ((i32::from_be_bytes([b[0], b[1], b[2], 0])) >> 8) as i64,
        4 => i32::from_be_bytes([b[0], b[1], b[2], b[3]]) as i64,
        5 => (i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], 0, 0])) >> 16,
        6 => i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]),
        9 => 1,
        _ => 0,
    }
}

/// `sqlite3VdbeSerialGet`: decode one field into `dest`.
#[inline]
pub fn serial_get(b: &[u8], serial_type: u32, dest: &mut Mem) {
    match serial_type {
        0 | 10 | 11 => dest.set_null(),
        1..=6 => dest.set_int(decode_int(serial_type, b)),
        7 => {
            let x = u64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7]]);
            let r = f64::from_bits(x);
            if r.is_nan() {
                dest.set_null();
            } else {
                dest.r = r;
                dest.flags = MEM_REAL;
            }
        }
        8 | 9 => dest.set_int(serial_type as i64 - 8),
        _ => {
            let len = ((serial_type - 12) / 2) as usize;
            if serial_type & 1 == 1 {
                dest.set_str(&b[..len]);
            } else {
                dest.set_blob(&b[..len]);
            }
        }
    }
}

/// [`make_record`] in a UTF-16 database: the text of `mems` (UTF-8 in the
/// registers) is stored in encoding `enc` (`sqlite3VdbeChangeEncoding`).
#[cold]
pub fn make_record_enc(
    mems: &mut [Mem],
    enc: u8,
    file_format: u8,
    st: &mut Vec<u32>,
    out: &mut Vec<u8>,
) {
    let mut tmp: Vec<Mem> = mems.to_vec();
    for m in &mut tmp {
        if m.flags & MEM_STR != 0 && m.flags & MEM_NULL == 0 {
            let mut z = Vec::with_capacity(m.z.len() * 2);
            sqlite3_vdbe_mem_translate(&m.z, SQLITE_UTF8, enc, &mut z);
            m.z = z;
        }
    }
    make_record(&mut tmp, file_format, st, out);
    // `MEM_IntReal` values stored as reals are converted in place, as in C.
    for (m, t) in mems.iter_mut().zip(&tmp) {
        m.flags = t.flags;
        m.r = t.r;
    }
}

/// `OP_MakeRecord` core: encode `mems` (affinity already applied) into `out`
/// (cleared first). `file_format` is `p->minWriteFileFormat` (serial types 8
/// and 9 are used only when it is >= 4). Values with `MEM_IntReal` that need
/// 8 bytes are converted to real in place, exactly as the C code does.
/// `st` is scratch space for the serial types (reused to avoid allocating).
pub fn make_record(mems: &mut [Mem], file_format: u8, st: &mut Vec<u32>, out: &mut Vec<u8>) {
    let mut n_data: u64 = 0;
    let mut n_hdr: usize = 0;
    // Serial types are computed back-to-front in C; the order does not matter
    // for the result. The header is written as they are found, after a
    // placeholder for its size (one byte, unless the header is large).
    st.clear();
    out.clear();
    out.push(0);
    for rec in mems.iter_mut() {
        let t: u32;
        if rec.flags & MEM_NULL != 0 {
            t = if rec.flags & MEM_ZERO != 0 { 10 } else { 0 };
            n_hdr += 1;
        } else if rec.flags & (MEM_INT | MEM_INTREAL) != 0 {
            let i = rec.i;
            let uu: u64 = if i < 0 { !(i as u64) } else { i as u64 };
            n_hdr += 1;
            if uu <= 127 {
                if (i & 1) == i && file_format >= 4 {
                    t = 8 + uu as u32;
                } else {
                    n_data += 1;
                    t = 1;
                }
            } else if uu <= 32767 {
                n_data += 2;
                t = 2;
            } else if uu <= 8388607 {
                n_data += 3;
                t = 3;
            } else if uu <= 2147483647 {
                n_data += 4;
                t = 4;
            } else if uu <= 140737488355327 {
                n_data += 6;
                t = 5;
            } else {
                n_data += 8;
                if rec.flags & MEM_INTREAL != 0 {
                    rec.r = rec.i as f64;
                    rec.flags &= !MEM_INTREAL;
                    rec.flags |= MEM_REAL;
                    t = 7;
                } else {
                    t = 6;
                }
            }
        } else if rec.flags & MEM_REAL != 0 {
            n_hdr += 1;
            n_data += 8;
            t = 7;
        } else {
            rec.expand_blob();
            let len = rec.n() as u32;
            t = len * 2 + 12 + u32::from(rec.flags & MEM_STR != 0);
            n_data += len as u64;
            n_hdr += varint::len(t as u64);
        }
        varint::push(t as u64, out);
        st.push(t);
    }
    if n_hdr <= 126 {
        out[0] = (n_hdr + 1) as u8;
    } else {
        let nv = varint::len(n_hdr as u64);
        n_hdr += nv;
        if nv < varint::len(n_hdr as u64) {
            n_hdr += 1;
        }
        let mut v = [0u8; varint::MAX_LEN];
        let k = varint::encode(n_hdr as u64, &mut v);
        out.splice(0..1, v[..k].iter().copied());
    }
    out.reserve(n_data as usize);
    for (rec, &t) in mems.iter().zip(st.iter()) {
        let v = rec.i as u64;
        match t {
            0 | 8 | 9 | 10 => {}
            1 => out.push(v as u8),
            2 => out.extend_from_slice(&(v as u16).to_be_bytes()),
            3 => out.extend_from_slice(&(v as u32).to_be_bytes()[1..]),
            4 => out.extend_from_slice(&(v as u32).to_be_bytes()),
            5 => out.extend_from_slice(&v.to_be_bytes()[2..]),
            6 => out.extend_from_slice(&v.to_be_bytes()),
            7 => out.extend_from_slice(&rec.r.to_bits().to_be_bytes()),
            _ => out.extend_from_slice(&rec.z),
        }
    }
}

/// `struct UnpackedRecord`: a search key held in registers.
pub struct UnpackedRecord<'a> {
    /// `pKeyInfo`.
    pub key_info: &'a KeyInfo,
    /// `aMem[]`: the key values (at least `n_field` of them).
    pub a_mem: &'a [Mem],
    /// `nField`.
    pub n_field: u16,
    /// `default_rc`: the result when all compared fields are equal.
    pub default_rc: i8,
    /// `eqSeen`: set when some comparison returned `default_rc` because all
    /// fields matched.
    pub eq_seen: bool,
    /// `errCode`: non-zero on corruption.
    pub err_code: u8,
    /// `r1`: the result when the record's first field is smaller than the
    /// key's (`-1`, or `1` for a DESC first field). Set by
    /// `find_compare`.
    pub r1: i8,
    /// `r2`: the result when the record's first field is larger.
    pub r2: i8,
    /// Which comparison `sqlite3VdbeFindCompare` picked: one of the
    /// `CMP_*` constants.
    pub cmp_kind: u8,
    /// `u.i`: the first key field's integer, for `vdbeRecordCompareInt`.
    key_i: i64,
    /// `u.z` / `n`: the first key field's text, for
    /// `vdbeRecordCompareString`.
    key_z: &'a [u8],
}

/// `sqlite3VdbeRecordCompare` (the general comparison).
const CMP_GENERAL: u8 = 0;
/// `vdbeRecordCompareInt`.
const CMP_INT: u8 = 1;
/// `vdbeRecordCompareString`.
const CMP_STRING: u8 = 2;

impl<'a> UnpackedRecord<'a> {
    /// A new key over `a_mem[..n_field]`.
    #[inline(always)]
    pub fn new(key_info: &'a KeyInfo, a_mem: &'a [Mem], n_field: u16, default_rc: i8) -> Self {
        let mut r = UnpackedRecord {
            key_info,
            a_mem,
            n_field,
            default_rc,
            eq_seen: false,
            err_code: 0,
            r1: -1,
            r2: 1,
            cmp_kind: CMP_GENERAL,
            key_i: 0,
            key_z: &[],
        };
        r.find_compare();
        r
    }

    /// `sqlite3VdbeFindCompare`: pick the specialised comparison for a key
    /// whose first field is an integer or a BINARY-collated string.
    #[inline(always)]
    fn find_compare(&mut self) {
        let ki = self.key_info;
        if ki.n_all_field > 13 || self.n_field == 0 {
            return;
        }
        let Some(first) = self.a_mem.first() else {
            return;
        };
        let sort0 = ki.a_sort_flags.first().copied().unwrap_or(0);
        if sort0 != 0 {
            if sort0 & KEYINFO_ORDER_BIGNULL != 0 {
                return;
            }
            self.r1 = 1;
            self.r2 = -1;
        }
        let flags = first.flags;
        if flags & MEM_INT != 0 {
            self.cmp_kind = CMP_INT;
            self.key_i = first.i;
        } else if flags & (MEM_REAL | MEM_INTREAL | MEM_NULL | MEM_BLOB) == 0
            && flags & MEM_STR != 0
            && ki.enc <= SQLITE_UTF8
            && ki
                .a_coll
                .first()
                .is_none_or(|c| c.as_ref().is_none_or(|c| c.coll.is_binary()))
        {
            self.cmp_kind = CMP_STRING;
            self.key_z = &first.z;
        }
    }
}

/// `sqlite3VdbeRecordUnpack`: decode the fields of a record into `out`
/// (at most `key_info.nKeyField + 1` fields, the `nField` that
/// `sqlite3VdbeAllocUnpackedRecord` sets). Existing entries of `out` are
/// reused so that repeated unpacking does not allocate.
pub fn record_unpack(key_info: &KeyInfo, rec: &[u8], out: &mut Vec<Mem>) {
    let mut u = 0usize;
    if !rec.is_empty() {
        let (sz_hdr, n) = get_varint32(rec);
        let mut idx = n;
        let mut d = sz_hdr as usize;
        let limit = key_info.n_key_field as usize + 1;
        while idx < sz_hdr as usize && idx < rec.len() && d <= rec.len() {
            let (t, n) = get_varint32(&rec[idx..]);
            idx += n;
            let len = serial_type_len(t) as usize;
            if u == out.len() {
                out.push(Mem::default());
            }
            let m = &mut out[u];
            if d + len <= rec.len() {
                serial_get(&rec[d..], t, m);
                if key_info.enc > SQLITE_UTF8 {
                    m.text_from_enc(key_info.enc);
                }
            } else {
                m.set_null();
            }
            d += len;
            u += 1;
            if u >= limit {
                break;
            }
        }
    }
    out.truncate(u);
}

/// `vdbeCompareMemString` on raw bytes: `a` is the record's text (in the
/// key's encoding `key_info.enc`), `b` the key's (UTF-8).
fn compare_text(key_info: &KeyInfo, i: usize, a: &[u8], b: &[u8]) -> i32 {
    let coll = key_info.a_coll.get(i).and_then(|c| c.as_ref());
    if key_info.enc > SQLITE_UTF8 {
        return compare_text_utf16(key_info.enc, coll, a, b);
    }
    match coll {
        Some(c) => coll_compare(c, a, b),
        None => match memcmp_prefix(a, b) {
            core::cmp::Ordering::Less => -1,
            core::cmp::Ordering::Greater => 1,
            core::cmp::Ordering::Equal => (a.len() as i64 - b.len() as i64).signum() as i32,
        },
    }
}

/// [`compare_text`] in a UTF-16 database: a BINARY field compares the
/// UTF-16 bytes, any other collating sequence (registered for UTF-8) the
/// UTF-8 translations, as `vdbeCompareMemString` does.
#[cold]
fn compare_text_utf16(
    enc: u8,
    coll: Option<&crate::vm::schema::CollSeq>,
    a: &[u8],
    b: &[u8],
) -> i32 {
    match coll {
        Some(c) if !c.coll.is_binary() => {
            let mut a8 = Vec::with_capacity(a.len());
            sqlite3_vdbe_mem_translate(a, enc, SQLITE_UTF8, &mut a8);
            coll_compare(c, &a8, b)
        }
        _ => {
            let mut b16 = Vec::with_capacity(b.len() * 2);
            sqlite3_vdbe_mem_translate(b, SQLITE_UTF8, enc, &mut b16);
            match bytes_cmp(a, &b16) {
                core::cmp::Ordering::Less => -1,
                core::cmp::Ordering::Equal => 0,
                core::cmp::Ordering::Greater => 1,
            }
        }
    }
}

/// `sqlite3VdbeRecordCompareWithSkip` (with `bSkip == 0`): compare the
/// record `key1` against the unpacked key `p2`. Negative if `key1` is
/// smaller, positive if larger; when all of `p2`'s fields match, returns
/// `p2.default_rc` and sets `p2.eq_seen`.
///
/// This is the `xRecordCompare` that `sqlite3VdbeFindCompare` selected when
/// the key was built: the integer / string fast paths
/// (`vdbeRecordCompareInt`, `vdbeRecordCompareString`) or the general one.
#[inline(always)]
pub fn sqlite3_vdbe_record_compare(key1: &[u8], p2: &mut UnpackedRecord) -> i32 {
    match p2.cmp_kind {
        CMP_INT => record_compare_int(key1, p2),
        CMP_STRING => record_compare_string(key1, p2),
        _ => record_compare_with_skip(key1, p2, false),
    }
}

/// Which comparison [`UnpackedRecord::new`] picked
/// (`sqlite3VdbeFindCompare`).
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum CmpKind {
    /// `vdbeRecordCompareInt`.
    Int,
    /// `vdbeRecordCompareString`.
    String,
    /// `sqlite3VdbeRecordCompare`.
    General,
}

impl UnpackedRecord<'_> {
    /// The comparison [`sqlite3_vdbe_record_compare`] applies to this key.
    #[inline]
    pub fn cmp_kind(&self) -> CmpKind {
        match self.cmp_kind {
            CMP_INT => CmpKind::Int,
            CMP_STRING => CmpKind::String,
            _ => CmpKind::General,
        }
    }
}

/// `sqlite3VdbeRecordCompare` (the general comparison, not the fast paths
/// [`sqlite3_vdbe_record_compare`] may pick).
pub fn record_compare_general(key1: &[u8], p2: &mut UnpackedRecord) -> i32 {
    record_compare_with_skip(key1, p2, false)
}

/// `vdbeRecordCompareInt`: the key's first field is an integer.
#[inline(always)]
pub fn record_compare_int(key1: &[u8], p2: &mut UnpackedRecord) -> i32 {
    let &[h, serial_type, ..] = key1 else {
        return record_compare_with_skip(key1, p2, false);
    };
    if h >= 0x80 {
        return record_compare_with_skip(key1, p2, false);
    }
    let a = h as usize;
    // The field's bytes, read in one bounds check per serial type.
    macro_rules! be {
        ($n:literal) => {
            match key1.get(a..a + $n) {
                Some(b) => <[u8; $n]>::try_from(b).expect("n bytes"),
                None => return record_compare_with_skip(key1, p2, false),
            }
        };
    }
    let lhs = match serial_type {
        1 => be!(1)[0] as i8 as i64,
        2 => i16::from_be_bytes(be!(2)) as i64,
        3 => {
            let b = be!(3);
            (i32::from_be_bytes([b[0], b[1], b[2], 0]) >> 8) as i64
        }
        4 => i32::from_be_bytes(be!(4)) as i64,
        5 => {
            let b = be!(6);
            i64::from_be_bytes([b[0], b[1], b[2], b[3], b[4], b[5], 0, 0]) >> 16
        }
        6 => i64::from_be_bytes(be!(8)),
        8 => 0,
        9 => 1,
        _ => return record_compare_with_skip(key1, p2, false),
    };
    let v = p2.key_i;
    if v > lhs {
        p2.r1 as i32
    } else if v < lhs {
        p2.r2 as i32
    } else if p2.n_field > 1 {
        record_compare_with_skip(key1, p2, true)
    } else {
        p2.eq_seen = true;
        p2.default_rc as i32
    }
}

/// `vdbeRecordCompareString`: the key's first field is a BINARY string.
#[inline(always)]
pub fn record_compare_string(key1: &[u8], p2: &mut UnpackedRecord) -> i32 {
    let &[h, t, ..] = key1 else {
        return record_compare_with_skip(key1, p2, false);
    };
    if (h | t) >= 0x80 {
        // A multi-byte header size or serial type: the general path.
        return record_compare_with_skip(key1, p2, false);
    }
    let serial_type = t as u32;
    if serial_type < 12 {
        p2.r1 as i32
    } else if serial_type & 1 == 0 {
        p2.r2 as i32
    } else {
        let sz_hdr = h as usize;
        let n_str = ((serial_type - 12) / 2) as usize;
        let Some(a) = key1.get(sz_hdr..sz_hdr + n_str) else {
            p2.err_code = 11;
            return 0;
        };
        let b = p2.key_z;
        match memcmp_prefix(a, b) {
            core::cmp::Ordering::Greater => p2.r2 as i32,
            core::cmp::Ordering::Less => p2.r1 as i32,
            core::cmp::Ordering::Equal => {
                if n_str > b.len() {
                    p2.r2 as i32
                } else if n_str < b.len() {
                    p2.r1 as i32
                } else if p2.n_field > 1 {
                    record_compare_with_skip(key1, p2, true)
                } else {
                    p2.eq_seen = true;
                    p2.default_rc as i32
                }
            }
        }
    }
}

/// The REAL of serial type 7 at the start of `b` (at least 8 bytes),
/// `None` for a NaN (which `serial_get` reads as NULL).
#[inline(always)]
fn real_at(b: &[u8]) -> Option<f64> {
    let x = u64::from_be_bytes(b.get(..8)?.try_into().ok()?);
    let r = f64::from_bits(x);
    (!r.is_nan()).then_some(r)
}

/// `sqlite3VdbeRecordCompareWithSkip`: the general comparison; with `skip`
/// the first fields are known to be equal and are not compared again.
#[inline(never)]
pub(crate) fn record_compare_with_skip(key1: &[u8], p2: &mut UnpackedRecord, skip: bool) -> i32 {
    let n_key1 = key1.len();
    if n_key1 == 0 {
        p2.err_code = 11;
        return 0;
    }
    let (sz_hdr1, n0) = get_varint32(key1);
    let sz_hdr1 = sz_hdr1 as usize;
    let mut idx1 = n0;
    let mut d1 = sz_hdr1;
    if d1 > n_key1 {
        p2.err_code = 11;
        return 0;
    }
    let mut i = 0usize;
    if p2.n_field == 0 {
        p2.eq_seen = true;
        return p2.default_rc as i32;
    }
    if skip {
        // The tail of the loop below after an equal first field (which the
        // caller compared), so the result is the same as without `skip`.
        let (t, n) = get_varint32(&key1[idx1.min(n_key1)..]);
        i = 1;
        d1 += serial_type_len(t) as usize;
        if d1 > n_key1 {
            p2.eq_seen = true;
            return p2.default_rc as i32;
        }
        idx1 += n;
        if idx1 >= sz_hdr1 {
            p2.err_code = 11;
            return 0;
        }
    }
    loop {
        let rhs = &p2.a_mem[i];
        let mut rc: i32 = 0;
        let serial_type: u32;
        let byte_at = |k: usize| -> u32 { key1.get(k).copied().unwrap_or(0) as u32 };
        if rhs.flags & (MEM_INT | MEM_INTREAL) != 0 {
            serial_type = byte_at(idx1);
            if serial_type >= 10 {
                rc = if serial_type == 10 { -1 } else { 1 };
            } else if serial_type == 0 {
                rc = -1;
            } else if serial_type == 7 {
                if d1 + 8 > n_key1 {
                    p2.err_code = 11;
                    return 0;
                }
                match real_at(&key1[d1..]) {
                    None => rc = -1,
                    Some(r) => rc = -sqlite3_int_float_compare(rhs.i, r),
                }
            } else {
                let len = serial_type_len(serial_type) as usize;
                if d1 + len > n_key1 {
                    p2.err_code = 11;
                    return 0;
                }
                let lhs = decode_int(serial_type, &key1[d1..]);
                let r = rhs.i;
                rc = if lhs < r {
                    -1
                } else if lhs > r {
                    1
                } else {
                    0
                };
            }
        } else if rhs.flags & MEM_REAL != 0 {
            serial_type = byte_at(idx1);
            if serial_type >= 10 {
                rc = if serial_type == 10 { -1 } else { 1 };
            } else if serial_type == 0 {
                rc = -1;
            } else {
                let len = serial_type_len(serial_type) as usize;
                if d1 + len > n_key1 {
                    p2.err_code = 11;
                    return 0;
                }
                if serial_type == 7 {
                    match real_at(&key1[d1..]) {
                        Some(r) if r < rhs.r => rc = -1,
                        Some(r) if r > rhs.r => rc = 1,
                        Some(_) => {}
                        None => rc = -1,
                    }
                } else {
                    let lhs = decode_int(serial_type, &key1[d1..]);
                    rc = sqlite3_int_float_compare(lhs, rhs.r);
                }
            }
        } else if rhs.flags & MEM_STR != 0 {
            let (t, _) = get_varint32(&key1[idx1.min(n_key1)..]);
            serial_type = t;
            if serial_type < 12 {
                rc = -1;
            } else if serial_type & 1 == 0 {
                rc = 1;
            } else {
                let n = ((serial_type - 12) / 2) as usize;
                if d1 + n > n_key1 || p2.key_info.n_all_field as usize <= i {
                    p2.err_code = 11;
                    return 0;
                }
                rc = compare_text(p2.key_info, i, &key1[d1..d1 + n], &rhs.z);
            }
        } else if rhs.flags & MEM_BLOB != 0 {
            let (t, _) = get_varint32(&key1[idx1.min(n_key1)..]);
            serial_type = t;
            if serial_type < 12 || serial_type & 1 == 1 {
                rc = -1;
            } else {
                let n_str = ((serial_type - 12) / 2) as usize;
                if d1 + n_str > n_key1 {
                    p2.err_code = 11;
                    return 0;
                }
                let a = &key1[d1..d1 + n_str];
                if rhs.flags & MEM_ZERO != 0 {
                    if !a.iter().all(|&b| b == 0) {
                        rc = 1;
                    } else {
                        rc = (n_str as i64 - rhs.i).signum() as i32;
                    }
                } else {
                    rc = match memcmp_prefix(a, &rhs.z) {
                        core::cmp::Ordering::Less => -1,
                        core::cmp::Ordering::Greater => 1,
                        core::cmp::Ordering::Equal => {
                            (n_str as i64 - rhs.n() as i64).signum() as i32
                        }
                    };
                }
            }
        } else {
            serial_type = byte_at(idx1);
            let is_nan_real =
                serial_type == 7 && d1 + 8 <= n_key1 && real_at(&key1[d1..]).is_none();
            if !(serial_type == 0 || serial_type == 10 || is_nan_real) {
                rc = 1;
            }
        }

        if rc != 0 {
            let sort_flags = p2.key_info.a_sort_flags.get(i).copied().unwrap_or(0);
            if sort_flags != 0
                && ((sort_flags & KEYINFO_ORDER_BIGNULL) == 0
                    || ((sort_flags & KEYINFO_ORDER_DESC) != 0)
                        != (serial_type == 0 || (rhs.flags & MEM_NULL) != 0))
            {
                rc = -rc;
            }
            return rc;
        }

        i += 1;
        if i == p2.n_field as usize {
            break;
        }
        d1 += serial_type_len(serial_type) as usize;
        if d1 > n_key1 {
            break;
        }
        idx1 += varint::len(serial_type as u64);
        if idx1 >= sz_hdr1 {
            p2.err_code = 11;
            return 0;
        }
    }
    p2.eq_seen = true;
    p2.default_rc as i32
}

/// `sqlite3VdbeIdxRowid`: the rowid stored as the last field of an index
/// record.
#[inline]
pub fn sqlite3_vdbe_idx_rowid(rec: &[u8]) -> Result<i64> {
    match idx_rowid(rec) {
        Some(v) => Ok(v),
        None => Err(idx_rowid_corrupt()),
    }
}

#[cold]
#[inline(never)]
fn idx_rowid_corrupt() -> Error {
    Error::Corrupt("index record rowid".into())
}

/// [`sqlite3_vdbe_idx_rowid`] with `None` for a malformed record. As in C,
/// the rowid's serial type is the varint at the last byte of the header.
#[inline(always)]
pub fn idx_rowid(rec: &[u8]) -> Option<i64> {
    let sz_hdr = match rec.first() {
        Some(&b) if b < 0x80 => b as usize,
        _ => get_varint32(rec).0 as usize,
    };
    if sz_hdr < 3 || sz_hdr > rec.len() {
        return None;
    }
    let t = match rec[sz_hdr - 1] {
        b if b < 0x80 => b as u32,
        _ => get_varint32(&rec[sz_hdr - 1..]).0,
    };
    if !(1..=9).contains(&t) || t == 7 {
        return None;
    }
    let len = serial_type_len(t) as usize;
    let at = rec.len().checked_sub(len)?;
    Some(decode_int(t, &rec[at..]))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::record::encode_record;
    use crate::value::Value;

    #[test]
    fn make_record_matches_format_encoder() {
        let vals = [
            Value::Integer(0),
            Value::Integer(1),
            Value::Integer(-1),
            Value::Integer(300),
            Value::Integer(1 << 40),
            Value::Integer(i64::MIN),
            Value::Real(2.5),
            Value::Null,
            Value::Text("hello".into()),
            Value::Blob(alloc::vec![1, 2, 3]),
        ];
        let mut mems: Vec<Mem> = vals
            .iter()
            .map(|v| {
                let mut m = Mem::default();
                m.set_value(v);
                m
            })
            .collect();
        let mut out = Vec::new();
        make_record(&mut mems, 4, &mut Vec::new(), &mut out);
        assert_eq!(out, encode_record(&vals));
        // Round-trip compare: equal key → default_rc.
        let ki = KeyInfo::alloc(vals.len(), 0);
        let mut r = UnpackedRecord::new(&ki, &mems, mems.len() as u16, -1);
        assert_eq!(sqlite3_vdbe_record_compare(&out, &mut r), -1);
        assert!(r.eq_seen);
    }

    #[test]
    fn make_record_large_header_matches_format_encoder() {
        // Headers of 126, 127 and 128+ bytes: the header-size varint grows
        // to two bytes.
        for n in [60usize, 125, 126, 127, 128, 200, 9000] {
            let vals: Vec<Value> = (0..n)
                .map(|i| match i % 3 {
                    0 => Value::Integer(i as i64 * 1000),
                    1 => Value::Text("x".repeat(i % 70).into()),
                    _ => Value::Null,
                })
                .collect();
            let mut mems: Vec<Mem> = vals
                .iter()
                .map(|v| {
                    let mut m = Mem::default();
                    m.set_value(v);
                    m
                })
                .collect();
            let mut out = alloc::vec![1, 2, 3];
            make_record(&mut mems, 4, &mut Vec::new(), &mut out);
            assert_eq!(out, encode_record(&vals), "{n} fields");
        }
    }

    #[test]
    fn fast_compares_match_general() {
        let vals = [
            Value::Null,
            Value::Integer(0),
            Value::Integer(1),
            Value::Integer(-1),
            Value::Integer(127),
            Value::Integer(-129),
            Value::Integer(40000),
            Value::Integer(-9_000_000),
            Value::Integer(1 << 33),
            Value::Integer(-(1 << 45)),
            Value::Integer(i64::MAX),
            Value::Integer(i64::MIN),
            Value::Real(0.5),
            Value::Real(-1e10),
            Value::Text("".into()),
            Value::Text("a".into()),
            Value::Text("ab".into()),
            Value::Text("abc".into()),
            Value::Text("b".into()),
            Value::Blob(alloc::vec![]),
            Value::Blob(alloc::vec![0x61, 0x62]),
        ];
        let tails = [
            Value::Integer(3),
            Value::Integer(7),
            Value::Text("z".into()),
        ];
        for desc in [0u8, KEYINFO_ORDER_DESC] {
            let mut ki = KeyInfo::alloc(2, 0);
            ki.a_sort_flags[0] = desc;
            for a in &vals {
                for ta in &tails {
                    let rec = encode_record(&[a.clone(), ta.clone()]);
                    for b in &vals {
                        for nf in 1..=2u16 {
                            for tb in &tails {
                                for drc in [-1i8, 0, 1] {
                                    let mut mems = [Mem::default(), Mem::default()];
                                    mems[0].set_value(b);
                                    mems[1].set_value(tb);
                                    let mut fast = UnpackedRecord::new(&ki, &mems, nf, drc);
                                    let mut slow = UnpackedRecord::new(&ki, &mems, nf, drc);
                                    slow.cmp_kind = CMP_GENERAL;
                                    let x = sqlite3_vdbe_record_compare(&rec, &mut fast);
                                    let y = sqlite3_vdbe_record_compare(&rec, &mut slow);
                                    assert_eq!(
                                        (x.signum(), fast.eq_seen, fast.err_code),
                                        (y.signum(), slow.eq_seen, slow.err_code),
                                        "{a:?},{ta:?} vs {b:?},{tb:?} nf={nf} desc={desc}"
                                    );
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn idx_rowid() {
        let mut mems = [Mem::default(), Mem::default()];
        mems[0].set_str(b"x");
        mems[1].set_int(77);
        let mut out = Vec::new();
        make_record(&mut mems, 4, &mut Vec::new(), &mut out);
        assert_eq!(sqlite3_vdbe_idx_rowid(&out).unwrap(), 77);
    }
}
