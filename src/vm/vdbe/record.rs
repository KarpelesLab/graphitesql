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

/// Big-endian integer of `n` bytes, sign-extended.
#[inline]
fn be_int(b: &[u8], n: usize) -> i64 {
    let mut v: i64 = if b[0] & 0x80 != 0 { -1 } else { 0 };
    for &x in &b[..n] {
        v = (v << 8) | x as i64;
    }
    v
}

/// `vdbeRecordDecodeInt` / the integer arms of `sqlite3VdbeSerialGet`.
#[inline]
pub fn decode_int(serial_type: u32, b: &[u8]) -> i64 {
    match serial_type {
        1 => be_int(b, 1),
        2 => be_int(b, 2),
        3 => be_int(b, 3),
        4 => be_int(b, 4),
        5 => be_int(b, 6),
        6 => be_int(b, 8),
        8 => 0,
        9 => 1,
        _ => 0,
    }
}

/// `sqlite3VdbeSerialGet`: decode one field into `dest`.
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

/// `OP_MakeRecord` core: encode `mems` (affinity already applied) into `out`
/// (cleared first). `file_format` is `p->minWriteFileFormat` (serial types 8
/// and 9 are used only when it is >= 4). Values with `MEM_IntReal` that need
/// 8 bytes are converted to real in place, exactly as the C code does.
/// `st` is scratch space for the serial types (reused to avoid allocating).
pub fn make_record(mems: &mut [Mem], file_format: u8, st: &mut Vec<u32>, out: &mut Vec<u8>) {
    let mut n_data: u64 = 0;
    let mut n_hdr: usize = 0;
    // Serial types are computed back-to-front in C; the order does not matter
    // for the result.
    st.clear();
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
        st.push(t);
    }
    if n_hdr <= 126 {
        n_hdr += 1;
    } else {
        let nv = varint::len(n_hdr as u64);
        n_hdr += nv;
        if nv < varint::len(n_hdr as u64) {
            n_hdr += 1;
        }
    }
    out.clear();
    out.reserve(n_hdr + n_data as usize);
    let mut buf = [0u8; 9];
    let n = varint::encode(n_hdr as u64, &mut buf);
    out.extend_from_slice(&buf[..n]);
    for &t in st.iter() {
        let n = varint::encode(t as u64, &mut buf);
        out.extend_from_slice(&buf[..n]);
    }
    for (rec, &t) in mems.iter().zip(st.iter()) {
        match t {
            0 | 8 | 9 | 10 => {}
            1..=6 => {
                let len = SMALL_TYPE_SIZES[t as usize] as usize;
                let v = (rec.i as u64).to_be_bytes();
                out.extend_from_slice(&v[8 - len..]);
            }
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
}

impl<'a> UnpackedRecord<'a> {
    /// A new key over `a_mem[..n_field]`.
    pub fn new(key_info: &'a KeyInfo, a_mem: &'a [Mem], n_field: u16, default_rc: i8) -> Self {
        UnpackedRecord {
            key_info,
            a_mem,
            n_field,
            default_rc,
            eq_seen: false,
            err_code: 0,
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

/// `vdbeCompareMemString` on raw bytes: `a` is the record's text.
fn compare_text(key_info: &KeyInfo, i: usize, a: &[u8], b: &[u8]) -> i32 {
    match key_info.a_coll.get(i).and_then(|c| c.as_ref()) {
        Some(c) => coll_compare(c, a, b),
        None => {
            let n = a.len().min(b.len());
            match a[..n].cmp(&b[..n]) {
                core::cmp::Ordering::Less => -1,
                core::cmp::Ordering::Greater => 1,
                core::cmp::Ordering::Equal => (a.len() as i64 - b.len() as i64).signum() as i32,
            }
        }
    }
}

/// `sqlite3VdbeRecordCompareWithSkip` (with `bSkip == 0`): compare the
/// record `key1` against the unpacked key `p2`. Negative if `key1` is
/// smaller, positive if larger; when all of `p2`'s fields match, returns
/// `p2.default_rc` and sets `p2.eq_seen`.
pub fn sqlite3_vdbe_record_compare(key1: &[u8], p2: &mut UnpackedRecord) -> i32 {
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
    let mut mem1 = Mem::default();
    if p2.n_field == 0 {
        p2.eq_seen = true;
        return p2.default_rc as i32;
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
                serial_get(&key1[d1..], 7, &mut mem1);
                if mem1.flags & MEM_NULL != 0 {
                    rc = -1;
                } else {
                    rc = -sqlite3_int_float_compare(rhs.i, mem1.r);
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
                    serial_get(&key1[d1..], 7, &mut mem1);
                    if mem1.flags & MEM_NULL != 0 || mem1.r < rhs.r {
                        rc = -1;
                    } else if mem1.r > rhs.r {
                        rc = 1;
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
                    let n = n_str.min(rhs.n());
                    rc = match a[..n].cmp(&rhs.z[..n]) {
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
            let is_nan_real = serial_type == 7 && d1 + 8 <= n_key1 && {
                serial_get(&key1[d1..], 7, &mut mem1);
                mem1.flags & MEM_NULL != 0
            };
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
pub fn sqlite3_vdbe_idx_rowid(rec: &[u8]) -> Result<i64> {
    let corrupt = || Error::Corrupt("index record rowid".into());
    let (sz_hdr, n) = get_varint32(rec);
    let sz_hdr = sz_hdr as usize;
    if sz_hdr < 3 || sz_hdr > rec.len() {
        return Err(corrupt());
    }
    // The last serial type in the header.
    let mut idx = n;
    let mut last = 0u32;
    while idx < sz_hdr {
        let (t, n) = get_varint32(&rec[idx..]);
        last = t;
        idx += n;
    }
    if !(1..=9).contains(&last) || last == 7 {
        return Err(corrupt());
    }
    let len = serial_type_len(last) as usize;
    if len > rec.len() {
        return Err(corrupt());
    }
    Ok(decode_int(last, &rec[rec.len() - len..]))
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
    fn idx_rowid() {
        let mut mems = [Mem::default(), Mem::default()];
        mems[0].set_str(b"x");
        mems[1].set_int(77);
        let mut out = Vec::new();
        make_record(&mut mems, 4, &mut Vec::new(), &mut out);
        assert_eq!(sqlite3_vdbe_idx_rowid(&out).unwrap(), 77);
    }
}
