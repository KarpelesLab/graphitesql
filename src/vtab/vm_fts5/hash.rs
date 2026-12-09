//! fts5_hash.c: the in-memory hash table of pending terms (`Fts5Hash`),
//! flushed into a new level-0 segment by fts5_index.c.
//!
//! The C table is a chained hash of `Fts5HashEntry` allocations (each one
//! holding the entry header, the key and the growing doclist), sorted on
//! demand by `fts5HashEntrySort` (a merge sort on the keys). Only the key
//! order is observable (scans and the flush visit entries in key order,
//! lookups are exact), so the port keeps the entries in a `BTreeMap` keyed
//! by the same key bytes: iteration order is the order `fts5HashEntrySort`
//! produces (`memcmp`, then length).
//!
//! The doclist bytes and the pending-data byte count (`*pnByte`, which
//! decides when fts5_index.c flushes) are computed exactly as in C,
//! including the size of the C entry header (`sizeof(Fts5HashEntry)` on a
//! 64-bit build, 48 bytes) so that flushes happen at the same points.

use super::buffer::{get_varint_len, put_varint};
use super::config::{FTS5_DETAIL_FULL, FTS5_DETAIL_NONE};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// `sizeof(Fts5HashEntry)` on a 64-bit build (counted in `*pnByte`).
const SZ_FTS5_HASH_ENTRY: i64 = 48;

/// `struct Fts5HashEntry` (without the key, which is the map key).
#[derive(Debug, Clone, Default)]
struct Fts5HashEntry {
    /// The data following the key: rowid varints and position lists.
    data: Vec<u8>,
    /// `iSzPoslist`: offset in `data` of the space reserved for the
    /// position-list size of the current rowid (`None` for C's 0).
    i_sz_poslist: Option<usize>,
    /// `bDel`.
    b_del: bool,
    /// `bContent`.
    b_content: bool,
    /// `iCol`.
    i_col: i16,
    /// `iPos`.
    i_pos: i32,
    /// `iRowid`.
    i_rowid: i64,
}

/// `struct Fts5Hash`.
#[derive(Debug, Clone, Default)]
pub(crate) struct Fts5Hash {
    /// `eDetail`.
    e_detail: i32,
    /// `aSlot[]`: the entries, keyed by `(index byte || term)`.
    entries: BTreeMap<Vec<u8>, Fts5HashEntry>,
    /// `pScan`: the keys of the current ordered scan.
    scan: Vec<Vec<u8>>,
    /// Position of `pScan` within `scan`.
    scan_pos: usize,
}

/// `fts5HashAddPoslistSize`: fill in the position-list size field (or the
/// detail=none delete markers) of the current rowid of `p` into `buf` (the
/// entry's own data, or a copy of it). Returns the number of bytes `buf`
/// grew by.
fn add_poslist_size(e_detail: i32, p: &Fts5HashEntry, buf: &mut Vec<u8>) -> usize {
    let Some(i_sz) = p.i_sz_poslist else {
        return 0;
    };
    let n_before = buf.len();
    if e_detail == FTS5_DETAIL_NONE {
        if p.b_del {
            buf.push(0x00);
            if p.b_content {
                buf.push(0x00);
            }
        }
    } else {
        let n_sz = n_before.saturating_sub(i_sz + 1); // Size in bytes
        let n_pos = n_sz * 2 + usize::from(p.b_del); // Value of nPos field
        if n_pos <= 127 {
            if let Some(b) = buf.get_mut(i_sz) {
                *b = n_pos as u8;
            }
        } else {
            let n_byte = get_varint_len(n_pos as u32);
            let mut v = Vec::with_capacity(9);
            put_varint(&mut v, n_pos as u64);
            // Replace the one reserved byte by the n_byte varint bytes.
            if i_sz < buf.len() {
                buf.splice(i_sz..i_sz + 1, v.iter().copied().take(n_byte));
            }
        }
    }
    buf.len() - n_before
}

impl Fts5Hash {
    /// `sqlite3Fts5HashNew`.
    pub fn new(e_detail: i32) -> Fts5Hash {
        Fts5Hash {
            e_detail,
            ..Default::default()
        }
    }

    /// `sqlite3Fts5HashClear`.
    pub fn clear(&mut self) {
        self.entries.clear();
        self.scan.clear();
        self.scan_pos = 0;
    }

    /// `sqlite3Fts5HashIsEmpty`.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// `nEntry`.
    pub fn n_entry(&self) -> usize {
        self.entries.len()
    }

    /// `sqlite3Fts5HashWrite`: add `(b_byte || token) -> (i_rowid, i_col,
    /// i_pos)` (a delete marker when `i_col < 0`), updating `*pn_byte`.
    pub fn write(
        &mut self,
        pn_byte: &mut i32,
        i_rowid: i64,
        i_col: i32,
        mut i_pos: i32,
        b_byte: u8,
        token: &[u8],
    ) {
        let e_detail = self.e_detail;
        let mut b_new = e_detail == FTS5_DETAIL_FULL;
        let mut key = Vec::with_capacity(token.len() + 1);
        key.push(b_byte);
        key.extend_from_slice(token);
        let n_key = key.len() as i64;
        let mut n_incr: i64 = 0;

        let p = match self.entries.get_mut(&key) {
            Some(p) => {
                n_incr -= SZ_FTS5_HASH_ENTRY + n_key + p.data.len() as i64;
                p
            }
            None => {
                // Create a new entry with the first rowid field.
                let mut e = Fts5HashEntry::default();
                put_varint(&mut e.data, i_rowid as u64);
                e.i_rowid = i_rowid;
                e.i_sz_poslist = Some(e.data.len());
                if e_detail != FTS5_DETAIL_NONE {
                    e.data.push(0);
                    e.i_col = if e_detail == FTS5_DETAIL_FULL { 0 } else { -1 };
                }
                self.entries.entry(key).or_insert(e)
            }
        };

        // If this is a new rowid, append the size field for the previous
        // entry, and the new rowid for this entry.
        if i_rowid != p.i_rowid {
            let i_diff = (i_rowid as u64).wrapping_sub(p.i_rowid as u64);
            let mut data = core::mem::take(&mut p.data);
            add_poslist_size(e_detail, p, &mut data);
            p.data = data;
            p.i_sz_poslist = None;
            p.b_del = false;
            p.b_content = false;
            put_varint(&mut p.data, i_diff);
            p.i_rowid = i_rowid;
            b_new = true;
            p.i_sz_poslist = Some(p.data.len());
            if e_detail != FTS5_DETAIL_NONE {
                p.data.push(0);
                p.i_col = if e_detail == FTS5_DETAIL_FULL { 0 } else { -1 };
                p.i_pos = 0;
            }
        }

        if i_col >= 0 {
            if e_detail == FTS5_DETAIL_NONE {
                p.b_content = true;
            } else {
                // Append a new column value, if necessary.
                if i_col != i32::from(p.i_col) {
                    if e_detail == FTS5_DETAIL_FULL {
                        p.data.push(0x01);
                        put_varint(&mut p.data, i_col as i64 as u64);
                        p.i_col = i_col as i16;
                        p.i_pos = 0;
                    } else {
                        b_new = true;
                        i_pos = i_col;
                        p.i_col = i_col as i16;
                    }
                }
                // Append the new position offset, if necessary.
                if b_new {
                    let v = i64::from(i_pos) - i64::from(p.i_pos) + 2;
                    put_varint(&mut p.data, v as u64);
                    p.i_pos = i_pos;
                }
            }
        } else {
            // This is a delete. Set the delete flag.
            p.b_del = true;
        }

        n_incr += SZ_FTS5_HASH_ENTRY + n_key + p.data.len() as i64;
        let n_new = i64::from(*pn_byte) + n_incr;
        *pn_byte = if n_new > 0x7FFF_FFFF {
            0x7FFF_FFFF
        } else {
            n_new as i32
        };
    }

    /// `sqlite3Fts5HashQuery`: a copy of the doclist of `term` (index byte
    /// included), with the size field of its last position list filled in;
    /// `None` when there is no such entry.
    pub fn query(&self, term: &[u8]) -> Option<Vec<u8>> {
        let p = self.entries.get(term)?;
        let mut out = p.data.clone();
        add_poslist_size(self.e_detail, p, &mut out);
        Some(out)
    }

    /// `sqlite3Fts5HashScanInit` (`fts5HashEntrySort`): start an ordered
    /// scan of the entries whose key begins with `prefix` (all of them for
    /// `None`).
    pub fn scan_init(&mut self, prefix: Option<&[u8]>) {
        self.scan.clear();
        self.scan_pos = 0;
        match prefix {
            None => self.scan.extend(self.entries.keys().cloned()),
            Some(pre) => {
                for k in self.entries.range(pre.to_vec()..).map(|(k, _)| k) {
                    if !k.starts_with(pre) {
                        break;
                    }
                    self.scan.push(k.clone());
                }
            }
        }
    }

    /// `sqlite3Fts5HashScanNext`.
    pub fn scan_next(&mut self) {
        if self.scan_pos < self.scan.len() {
            self.scan_pos += 1;
        }
    }

    /// `sqlite3Fts5HashScanEof`.
    pub fn scan_eof(&self) -> bool {
        self.scan_pos >= self.scan.len()
    }

    /// `sqlite3Fts5HashScanEntry`: the key and doclist of the current scan
    /// entry (its last position-list size is filled in first), or `None`
    /// at EOF.
    pub fn scan_entry(&mut self) -> Option<(&[u8], &[u8])> {
        let key = self.scan.get(self.scan_pos)?;
        let e_detail = self.e_detail;
        let p = self.entries.get_mut(key)?;
        let mut data = core::mem::take(&mut p.data);
        add_poslist_size(e_detail, p, &mut data);
        p.data = data;
        p.i_sz_poslist = None;
        p.b_del = false;
        p.b_content = false;
        Some((key.as_slice(), p.data.as_slice()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vtab::vm_fts5::config::FTS5_DETAIL_COLUMNS;

    #[test]
    fn write_and_scan_full() {
        let mut h = Fts5Hash::new(FTS5_DETAIL_FULL);
        let mut n = 0;
        h.write(&mut n, 1, 0, 0, b'0', b"hello");
        h.write(&mut n, 1, 1, 2, b'0', b"hello");
        h.write(&mut n, 1, 0, 1, b'0', b"world");
        h.write(&mut n, 3, 0, 0, b'0', b"hello");
        assert!(n > 0);
        // hello: rowid 1, poslist [0:0] [1:2] = 02 01 01 04 -> size 4*2
        assert_eq!(h.query(b"0hello").unwrap(), [1, 8, 2, 1, 1, 4, 2, 2, 2]);
        h.scan_init(None);
        let (k, d) = h.scan_entry().unwrap();
        assert_eq!(k, b"0hello");
        assert_eq!(d, [1, 8, 2, 1, 1, 4, 2, 2, 2]);
        h.scan_next();
        let (k, d) = h.scan_entry().unwrap();
        assert_eq!(k, b"0world");
        assert_eq!(d, [1, 2, 3]);
        h.scan_next();
        assert!(h.scan_eof());
    }

    #[test]
    fn columns_and_none() {
        let mut h = Fts5Hash::new(FTS5_DETAIL_COLUMNS);
        let mut n = 0;
        h.write(&mut n, 5, 0, 0, b'0', b"a");
        h.write(&mut n, 5, 0, 3, b'0', b"a");
        h.write(&mut n, 5, 2, 1, b'0', b"a");
        assert_eq!(h.query(b"0a").unwrap(), [5, 4, 2, 4]);
        let mut h = Fts5Hash::new(FTS5_DETAIL_NONE);
        h.write(&mut n, 5, 0, 0, b'0', b"a");
        h.write(&mut n, 6, -1, 0, b'0', b"a");
        assert_eq!(h.query(b"0a").unwrap(), [5, 1, 0]);
    }
}
