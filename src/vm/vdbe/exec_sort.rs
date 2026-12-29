//! The VDBE sorter (vdbesort.c): `OP_SorterSort`'s in-memory sort.

use super::cursor::{SORTER_TYPE_INTEGER, SORTER_TYPE_TEXT, Sorter};
use super::mem::Mem;
use super::record::*;
use crate::vm::schema::{KEYINFO_ORDER_BIGNULL, KEYINFO_ORDER_DESC, KeyInfo};
use alloc::vec::Vec;

impl Sorter {
    /// `sqlite3VdbeSorterRewind` → `vdbeSorterSort`: SQLite's in-memory
    /// merge sort over the prepend-built record list (64 power-of-two
    /// slots), reproduced comparison for comparison by
    /// `util::sorter::sqlite_sort_by` — a user collation observes exactly
    /// SQLite's calls. Each comparison is `vdbeSorterCompare(p1, p2)`: the
    /// right-hand record is unpacked and compared against the left one's
    /// packed key; when every record's first field is an integer or a text
    /// (sorted with BINARY), `vdbeSorterCompareInt` /
    /// `vdbeSorterCompareText` compare the first fields in place and only
    /// fall back to the full comparison on a tie. Equal keys keep their
    /// insertion order.
    pub fn sort(&mut self, ki: &KeyInfo) {
        self.pos = 0;
        let mut scratch: Vec<Mem> = Vec::new();
        let recs = core::mem::take(&mut self.recs);
        let data = &self.data;
        let desc0 = ki.a_sort_flags.first().copied().unwrap_or(0) != 0;
        let multi = ki.n_key_field > 1;
        // The right-hand record stays while the merge advances the left
        // one: it is unpacked once for the run (`pbKey2Cached`).
        let mut unpacked = usize::MAX;
        // With `tail`, the first fields are known equal
        // (`vdbeSorterCompareTail`: the comparison skips them).
        let packed_ok = ki.enc <= crate::vm::vdbe::mem::SQLITE_UTF8
            && ki
                .a_coll
                .iter()
                .take(ki.n_key_field as usize)
                .all(|c| c.as_ref().is_none_or(|c| c.coll.is_binary()));
        let mut full = |a: &[u8], b: &[u8], bo: usize, tail: bool| -> i32 {
            if packed_ok && let Some(r) = compare_packed(ki, a, b, tail as usize) {
                return r;
            }
            if bo != unpacked {
                record_unpack(ki, b, &mut scratch);
                unpacked = bo;
            }
            let n = (ki.n_key_field as usize).min(scratch.len()) as u16;
            let mut r = UnpackedRecord::new(ki, &scratch, n, 0);
            if tail {
                record_compare_with_skip(a, &mut r, true)
            } else {
                sqlite3_vdbe_record_compare(a, &mut r)
            }
        };
        let mask = self.type_mask;
        // With a specialised first-field comparison, each record carries an
        // order-preserving 64-bit prefix of its first field: when two
        // prefixes differ they decide the comparison exactly as the full
        // first-field comparison would (the same calls, the same results,
        // only cheaper); equal prefixes fall through to it.
        let keyed = mask & (SORTER_TYPE_INTEGER | SORTER_TYPE_TEXT) != 0;
        let items: Vec<(u64, usize, usize)> = recs
            .iter()
            .map(|&(o, l)| {
                let key = if keyed {
                    first_field_key(&data[o..o + l], mask & SORTER_TYPE_INTEGER != 0)
                } else {
                    0
                };
                (key, o, l)
            })
            .collect();
        let sorted = crate::util::sorter::sqlite_sort_by(items, |&(ak, ao, al), &(bk, bo, bl)| {
            if ak != bk {
                let r = if ak < bk { -1 } else { 1 };
                return if desc0 { -r } else { r }.cmp(&0);
            }
            let a = &data[ao..ao + al];
            let b = &data[bo..bo + bl];
            let first = if mask & SORTER_TYPE_INTEGER != 0 {
                Some(compare_int_first(a, b))
            } else if mask & SORTER_TYPE_TEXT != 0 {
                Some(compare_text_first(a, b))
            } else {
                None
            };
            let res = match first {
                Some(0) if multi => full(a, b, bo, true),
                Some(0) => 0,
                Some(r) if desc0 => -r,
                Some(r) => r,
                None => full(a, b, bo, false),
            };
            res.cmp(&0)
        });
        self.recs = sorted.into_iter().map(|(_, o, l)| (o, l)).collect();
    }
}

/// `sqlite3VdbeRecordCompare` of record `a` against record `b` (as the
/// unpacked key) on fields `start..` without unpacking `b`, for keys
/// whose fields all compare with BINARY in a UTF-8 database: the same
/// result for NULLs, integers, reals, texts and blobs. `None` (the caller
/// unpacks) for anything else: an integer against a real, a NaN, a
/// reserved serial type, or a record that does not parse cleanly.
fn compare_packed(ki: &KeyInfo, a: &[u8], b: &[u8], start: usize) -> Option<i32> {
    if let Some(r) = compare_packed_small(ki, a, b, start) {
        return r;
    }
    compare_packed_general(ki, a, b, start)
}

/// The usual case of [`compare_packed`]: both records have one-byte
/// headers, and the fields compared are integers until one differs (or the
/// keys run out). `None` when the general comparison is needed (from the
/// start: nothing here has side effects).
#[inline(always)]
fn compare_packed_small(ki: &KeyInfo, a: &[u8], b: &[u8], start: usize) -> Option<Option<i32>> {
    /// Content sizes of serial types 0..=9 (`sqlite3SmallTypeSizes`).
    const LEN: [u8; 10] = [0, 1, 2, 3, 4, 6, 8, 8, 0, 0];
    let (&ha, &hb) = (a.first()?, b.first()?);
    if ha >= 0x80 || hb >= 0x80 {
        return None;
    }
    let (ha, hb) = (ha as usize, hb as usize);
    let (ta_all, tb_all) = (a.get(1..ha)?, b.get(1..hb)?);
    let (mut da, mut db) = (ha, hb);
    let n_key = ki.n_key_field as usize;
    for i in 0..n_key {
        let Some(&tb) = tb_all.get(i) else {
            // `b` has no more fields: all of its fields matched.
            return Some(Some(0));
        };
        let &ta = ta_all.get(i)?;
        // Integers only (1..=6, 8, 9): anything else takes the general path.
        if ta > 9 || tb > 9 || ta == 7 || tb == 7 || ta == 0 || tb == 0 {
            return None;
        }
        let (sa, sb) = (LEN[ta as usize] as usize, LEN[tb as usize] as usize);
        if i >= start {
            let va = int_at(ta, a.get(da..da + sa)?);
            let vb = int_at(tb, b.get(db..db + sb)?);
            if va != vb {
                let rc = if va < vb { -1 } else { 1 };
                let f = ki.a_sort_flags.get(i).copied().unwrap_or(0);
                // No NULL here: a non-zero flag is DESC (or NULLS LAST,
                // which only moves NULLs).
                return Some(Some(if f & KEYINFO_ORDER_DESC != 0 { -rc } else { rc }));
            }
        }
        da += sa;
        db += sb;
    }
    Some(Some(0))
}

/// The value of an integer field of serial type `t` (1..=6, 8, 9).
#[inline(always)]
fn int_at(t: u8, d: &[u8]) -> i64 {
    match t {
        8 => 0,
        9 => 1,
        _ => decode_int(t as u32, d),
    }
}

/// [`compare_packed`] of any records.
fn compare_packed_general(ki: &KeyInfo, a: &[u8], b: &[u8], start: usize) -> Option<i32> {
    // The class order of the comparison: NULL, number, text, blob.
    fn class(t: u32) -> u8 {
        match t {
            0 => 0,
            1..=9 => 1,
            _ if t & 1 == 1 => 2,
            _ => 3,
        }
    }
    fn int_of(t: u32, d: &[u8]) -> i64 {
        match t {
            8 => 0,
            9 => 1,
            _ => decode_int(t, d),
        }
    }
    fn real_of(d: &[u8]) -> Option<f64> {
        let r = f64::from_bits(u64::from_be_bytes(d.get(..8)?.try_into().ok()?));
        (!r.is_nan()).then_some(r)
    }
    let (ha, na) = get_varint32(a);
    let (hb, nb) = get_varint32(b);
    let (ha, hb) = (ha as usize, hb as usize);
    if ha > a.len() || hb > b.len() {
        return None;
    }
    let (mut ia, mut ib, mut da, mut db) = (na, nb, ha, hb);
    let n_key = ki.n_key_field as usize;
    for i in 0..n_key {
        if ib >= hb {
            // `b` has no more fields: all of its fields matched.
            return Some(0);
        }
        if ia >= ha {
            return None;
        }
        let (ta, la) = get_varint32(&a[ia..]);
        let (tb, lb) = get_varint32(&b[ib..]);
        ia += la;
        ib += lb;
        let (sa, sb) = (serial_type_len(ta) as usize, serial_type_len(tb) as usize);
        if matches!(ta, 10 | 11) || matches!(tb, 10 | 11) || da + sa > a.len() || db + sb > b.len()
        {
            return None;
        }
        if i >= start {
            let (va, vb) = (&a[da..da + sa], &b[db..db + sb]);
            let (ca, cb) = (class(ta), class(tb));
            let rc = if ca != cb {
                if ca < cb { -1 } else { 1 }
            } else {
                match ca {
                    0 => 0,
                    1 => match (ta == 7, tb == 7) {
                        (false, false) => int_of(ta, va).cmp(&int_of(tb, vb)) as i32,
                        (true, true) => {
                            let (x, y) = (real_of(va)?, real_of(vb)?);
                            if x < y {
                                -1
                            } else if x > y {
                                1
                            } else {
                                0
                            }
                        }
                        _ => return None,
                    },
                    _ => match va.cmp(vb) {
                        core::cmp::Ordering::Less => -1,
                        core::cmp::Ordering::Greater => 1,
                        core::cmp::Ordering::Equal => 0,
                    },
                }
            };
            if rc != 0 {
                let f = ki.a_sort_flags.get(i).copied().unwrap_or(0);
                let null = ta == 0 || tb == 0;
                if f != 0
                    && (f & KEYINFO_ORDER_BIGNULL == 0 || (f & KEYINFO_ORDER_DESC != 0) != null)
                {
                    return Some(-rc);
                }
                return Some(rc);
            }
        }
        da += sa;
        db += sb;
    }
    Some(0)
}

/// The order-preserving prefix of a record's first field for
/// [`Sorter::sort`]: an integer's value with the sign bit flipped, or a
/// text's first eight bytes big-endian (zero-padded: a shorter text that
/// is a prefix of a longer one compares no larger, and equal prefixes are
/// settled by the full comparison).
#[inline]
fn first_field_key(p: &[u8], int: bool) -> u64 {
    let off = p[0] as usize;
    if int {
        let t = p[1] as u32;
        let v = match t {
            8 => 0,
            9 => 1,
            _ => decode_int(t, &p[off..]),
        };
        (v as u64) ^ (1 << 63)
    } else {
        let (t, _) = get_varint32(&p[1..]);
        let n = (t.saturating_sub(13) / 2) as usize;
        let z = &p[off..];
        let mut w = [0u8; 8];
        let k = n.min(8).min(z.len());
        w[..k].copy_from_slice(&z[..k]);
        u64::from_be_bytes(w)
    }
}

/// The first-field comparison of `vdbeSorterCompareInt` (both first
/// fields are integers, serial types 1..=6, 8 or 9; one-byte headers).
fn compare_int_first(p1: &[u8], p2: &[u8]) -> i32 {
    let (s1, s2) = (p1[1], p2[1]);
    let v1 = &p1[p1[0] as usize..];
    let v2 = &p2[p2[0] as usize..];
    if s1 == s2 {
        const LEN: [u8; 10] = [0, 1, 2, 3, 4, 6, 8, 0, 0, 0];
        let n = LEN[s1 as usize] as usize;
        for i in 0..n {
            let res = v1[i] as i32 - v2[i] as i32;
            if res != 0 {
                if (v1[0] ^ v2[0]) & 0x80 != 0 {
                    return if v1[0] & 0x80 != 0 { -1 } else { 1 };
                }
                return res;
            }
        }
        0
    } else if s1 > 7 && s2 > 7 {
        s1 as i32 - s2 as i32
    } else {
        let mut res = if s2 > 7 {
            1
        } else if s1 > 7 {
            -1
        } else {
            s1 as i32 - s2 as i32
        };
        if res > 0 {
            if v1[0] & 0x80 != 0 {
                res = -1;
            }
        } else if v2[0] & 0x80 != 0 {
            res = 1;
        }
        res
    }
}

/// The first-field comparison of `vdbeSorterCompareText` (both first
/// fields are texts compared with BINARY; one-byte headers).
fn compare_text_first(p1: &[u8], p2: &[u8]) -> i32 {
    let (n1, _) = get_varint32(&p1[1..]);
    let (n2, _) = get_varint32(&p2[1..]);
    let v1 = &p1[p1[0] as usize..];
    let v2 = &p2[p2[0] as usize..];
    let n = ((n1.min(n2) - 13) / 2) as usize;
    match v1[..n].cmp(&v2[..n]) {
        core::cmp::Ordering::Less => -1,
        core::cmp::Ordering::Greater => 1,
        core::cmp::Ordering::Equal => (n1 as i64 - n2 as i64).signum() as i32,
    }
}
