//! The VDBE sorter (vdbesort.c): `OP_SorterSort`'s in-memory sort.

use super::cursor::{SORTER_TYPE_INTEGER, SORTER_TYPE_TEXT, Sorter};
use super::mem::Mem;
use super::record::*;
use crate::vm::schema::KeyInfo;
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
        let mut full = |a: &[u8], b: &[u8]| -> i32 {
            record_unpack(ki, b, &mut scratch);
            let n = (ki.n_key_field as usize).min(scratch.len()) as u16;
            let mut r = UnpackedRecord::new(ki, &scratch, n, 0);
            sqlite3_vdbe_record_compare(a, &mut r)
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
                Some(0) if multi => full(a, b),
                Some(0) => 0,
                Some(r) if desc0 => -r,
                Some(r) => r,
                None => full(a, b),
            };
            res.cmp(&0)
        });
        self.recs = sorted.into_iter().map(|(_, o, l)| (o, l)).collect();
    }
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
