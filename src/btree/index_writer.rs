//! Writing to index b-trees, and freeing whole b-trees.
//!
//! Index b-trees differ from table b-trees in two ways that matter here:
//!
//! * keys are *records* (the indexed columns followed by the rowid), compared
//!   field-by-field in SQLite's value order — not 64-bit rowids; and
//! * they are true B-trees: interior cells hold real entries, so a split
//!   *promotes* the middle entry up to the parent (it no longer lives below).
//!
//! The split/grow-root mechanics otherwise mirror [`super::writer`]. We reuse
//! the whole-page-rewrite strategy: read a node into a logical entry list,
//! modify it, and re-serialize canonically.
//!
//! Deletion from a B-tree interior is intricate; instead, index maintenance on
//! `DELETE`/`UPDATE` rebuilds the affected index ([`free_tree`] + repopulate),
//! which is simple and keeps `integrity_check` happy at some cost in work.

use super::cellops;
use super::page::{PageType, payload_split};
use super::writer::write_overflow_chain;
use crate::btree::cursor::read_payload;
use crate::error::{Error, Result};
use crate::format::TextEncoding;
use crate::format::record::decode_record;
use crate::pager::{PageSource, WritePager};
use crate::util::varint;
use crate::value::{Collation, Value, cmp_values_coll};
use alloc::borrow::Cow;
use alloc::vec;
use alloc::vec::Vec;
use core::cmp::Ordering;

/// Build a new index b-tree holding `records` (index keys in any order): sort
/// them into index order and bulk-load the tree bottom-up, as SQLite's
/// `CREATE INDEX` does (sorter + `BTREE_BULKLOAD`), instead of searching the
/// tree once per key. Keys that compare equal are stored once (as repeated
/// [`insert_index`] calls would). Returns the new root page.
pub fn build_index(
    wp: &mut WritePager,
    mut records: Vec<Vec<u8>>,
    colls: &[Collation],
    descs: &[bool],
) -> Result<u32> {
    let cmp = RecordCmp::new(wp.header().text_encoding, colls, descs);
    let mut err = None;
    records.sort_by(|a, b| match cmp.cmp(a, b) {
        Ok(o) => o,
        Err(e) => {
            err.get_or_insert(e);
            Ordering::Equal
        }
    });
    if let Some(e) = err {
        return Err(e);
    }
    let mut dedup_err = None;
    records.dedup_by(|b, a| match cmp.cmp(a, b) {
        Ok(o) => o == Ordering::Equal,
        Err(e) => {
            dedup_err.get_or_insert(e);
            false
        }
    });
    if let Some(e) = dedup_err {
        return Err(e);
    }
    let root = create_index_root(wp)?;
    let mut it = records.into_iter().map(Ok);
    super::bulk::bulk_load_index(wp, root, &mut it)?;
    Ok(root)
}

/// Allocate an empty index b-tree (a single leaf page) and return its root.
pub fn create_index_root(wp: &mut WritePager) -> Result<u32> {
    let root = wp.allocate_root_page()?;
    super::engine::zero_root(wp, root, super::engine::INDEX_LEAF)?;
    Ok(root)
}

/// Insert an index key `record` (indexed columns + trailing rowid) into the
/// index b-tree at `root` (a key already present is left as is).
pub fn insert_index(
    wp: &mut WritePager,
    root: u32,
    record: &[u8],
    colls: &[Collation],
    descs: &[bool],
) -> Result<()> {
    let cmp = RecordCmp::new(wp.header().text_encoding, colls, descs);
    let (mut path, found) = seek_index_path(wp, root, record, &cmp)?;
    if !found {
        super::engine::insert(wp, &mut path, false, false, None, record, false)?;
    }
    Ok(())
}

/// Descend the index b-tree at `root` towards `target` the way
/// `sqlite3BtreeIndexMoveto` does: the path of pages with their cell
/// indexes, ending either on the cell equal to `target` (`true`; it may be
/// on an interior page) or on the leaf slot where it belongs.
fn seek_index_path(
    wp: &WritePager,
    root: u32,
    target: &[u8],
    cmp: &RecordCmp,
) -> Result<(super::engine::Path, bool)> {
    let usable = wp.usable_size();
    let mut path = super::engine::Path::new();
    let mut page_no = root;
    for _ in 0..20 {
        let (child, idx, found) =
            wp.with_page(page_no, |d| -> Result<(Option<u32>, usize, bool)> {
                let kind = cellops::page_type(
                    *d.first()
                        .ok_or_else(|| Error::Corrupt("short page".into()))?,
                )?;
                let found = search_index_page(wp, d, kind, target, cmp, usable)?;
                match (kind, found) {
                    (_, Ok(idx)) => Ok((None, idx, true)),
                    (PageType::LeafIndex, Err(idx)) => Ok((None, idx, false)),
                    (PageType::InteriorIndex, Err(idx)) => {
                        let n = cellops::num_cells(d, 0);
                        let child = if idx < n {
                            let pc = cellops::cell_ptr(d, 0, 12, idx, usable)?;
                            u32::from_be_bytes([d[pc], d[pc + 1], d[pc + 2], d[pc + 3]])
                        } else {
                            u32::from_be_bytes([d[8], d[9], d[10], d[11]])
                        };
                        Ok((Some(child), idx, false))
                    }
                    _ => Err(Error::Corrupt("index b-tree contains a table page".into())),
                }
            })??;
        path.push((page_no, idx));
        match child {
            Some(c) => page_no = c,
            None => return Ok((path, found)),
        }
    }
    Err(Error::Corrupt("b-tree depth limit exceeded".into()))
}

/// The full record of index cell `i` on page `d` — borrowed straight from the
/// page when it has no overflow, else reassembled.
fn index_cell_record<'a>(
    wp: &WritePager,
    d: &'a [u8],
    kind: PageType,
    i: usize,
    usable: usize,
) -> Result<Cow<'a, [u8]>> {
    let hdr = cellops::header_len(kind);
    let pc = cellops::cell_ptr(d, 0, hdr, i, usable)?;
    let key_off = if kind == PageType::InteriorIndex {
        pc + 4
    } else {
        pc
    };
    let (plen, n1) = varint::decode(d.get(key_off..usable).unwrap_or(&[]))
        .ok_or_else(|| Error::Corrupt("bad index cell".into()))?;
    let plen = plen as usize;
    let start = key_off + n1;
    let (local, ov) = payload_split(kind, usable, plen);
    if start + local + if ov { 4 } else { 0 } > usable {
        return Err(Error::Corrupt("index cell past page".into()));
    }
    if !ov {
        return Ok(Cow::Borrowed(&d[start..start + local]));
    }
    let overflow = u32::from_be_bytes([
        d[start + local],
        d[start + local + 1],
        d[start + local + 2],
        d[start + local + 3],
    ]);
    let payload = super::page::Payload {
        total_len: plen,
        local_offset: start,
        local_len: local,
        overflow,
    };
    Ok(Cow::Owned(read_payload(wp, d, &payload)?))
}

/// Binary-search page `d` for `target`: `Ok(i)` on an exact match at cell
/// `i`, else `Err(i)` with the first cell greater than `target`.
fn search_index_page(
    wp: &WritePager,
    d: &[u8],
    kind: PageType,
    target: &[u8],
    cmp: &RecordCmp,
    usable: usize,
) -> Result<core::result::Result<usize, usize>> {
    let n = cellops::num_cells(d, 0);
    if cellops::header_len(kind) + 2 * n > usable {
        return Err(Error::Corrupt("cell pointer array past page".into()));
    }
    let (mut lo, mut hi) = (0usize, n);
    while lo < hi {
        let mid = (lo + hi) / 2;
        let rec = index_cell_record(wp, d, kind, mid, usable)?;
        match cmp.cmp(target, &rec)? {
            Ordering::Less => hi = mid,
            Ordering::Greater => lo = mid + 1,
            Ordering::Equal => return Ok(Ok(mid)),
        }
    }
    Ok(Err(lo))
}

/// Field-by-field comparison of two encoded records in index order, without
/// decoding them into `Value`s where avoidable (SQLite's
/// `sqlite3VdbeRecordCompare`). Equivalent to [`cmp_records`].
struct RecordCmp<'a> {
    enc: TextEncoding,
    colls: &'a [Collation],
    descs: &'a [bool],
}

impl<'a> RecordCmp<'a> {
    fn new(enc: TextEncoding, colls: &'a [Collation], descs: &'a [bool]) -> Self {
        RecordCmp { enc, colls, descs }
    }

    fn cmp(&self, a: &[u8], b: &[u8]) -> Result<Ordering> {
        if self.enc != TextEncoding::Utf8
            || self.colls.iter().any(|c| matches!(c, Collation::Custom(_)))
        {
            return cmp_records(a, b, self.enc, self.colls, self.descs);
        }
        let mut fa = Fields::new(a)?;
        let mut fb = Fields::new(b)?;
        let mut i = 0usize;
        loop {
            let (x, y) = match (fa.next()?, fb.next()?) {
                (Some(x), Some(y)) => (x, y),
                (None, None) => return Ok(Ordering::Equal),
                (None, Some(_)) => return Ok(Ordering::Less),
                (Some(_), None) => return Ok(Ordering::Greater),
            };
            let coll = self.colls.get(i).copied().unwrap_or_default();
            let o = cmp_fields(x, y, coll);
            let o = if self.descs.get(i).copied().unwrap_or(false) {
                o.reverse()
            } else {
                o
            };
            if o != Ordering::Equal {
                return Ok(o);
            }
            i += 1;
        }
    }
}

/// Iterator over `(serial type, body bytes)` of a record's fields.
struct Fields<'a> {
    rec: &'a [u8],
    hdr: usize,
    hdr_end: usize,
    body: usize,
}

impl<'a> Fields<'a> {
    fn new(rec: &'a [u8]) -> Result<Self> {
        let (h, n) =
            varint::decode(rec).ok_or_else(|| Error::Corrupt("bad record header".into()))?;
        let h = h as usize;
        if h > rec.len() || h < n {
            return Err(Error::Corrupt("bad record header length".into()));
        }
        Ok(Fields {
            rec,
            hdr: n,
            hdr_end: h,
            body: h,
        })
    }

    fn next(&mut self) -> Result<Option<(u64, &'a [u8])>> {
        if self.hdr >= self.hdr_end {
            return Ok(None);
        }
        let (st, n) = varint::decode(&self.rec[self.hdr..self.hdr_end])
            .ok_or_else(|| Error::Corrupt("bad serial type".into()))?;
        self.hdr += n;
        let len = crate::value::SerialType(st)
            .content_len()
            .ok_or_else(|| Error::Corrupt("reserved serial type".into()))?;
        let end = self.body + len;
        if end > self.rec.len() {
            return Err(Error::Corrupt("record body too short".into()));
        }
        let body = &self.rec[self.body..end];
        self.body = end;
        Ok(Some((st, body)))
    }
}

/// Decode an integer field (serial types 1-6, 8, 9; the body has exactly the
/// serial type's length).
#[inline]
fn int_field(st: u64, b: &[u8]) -> i64 {
    match st {
        8 => 0,
        9 => 1,
        _ => {
            let mut v: u64 = 0;
            for &x in b {
                v = (v << 8) | u64::from(x);
            }
            let shift = 64 - 8 * b.len() as u32;
            ((v << shift) as i64) >> shift
        }
    }
}

/// Decode a numeric (or NULL) field; never allocates.
fn numeric_field(st: u64, b: &[u8]) -> Value {
    match st {
        1..=6 | 8 | 9 => Value::Integer(int_field(st, b)),
        7 => Value::Real(f64::from_be_bytes([
            b[0], b[1], b[2], b[3], b[4], b[5], b[6], b[7],
        ])),
        _ => Value::Null,
    }
}

/// Compare two UTF-8 record fields under `coll` (built-in collations only).
fn cmp_fields(x: (u64, &[u8]), y: (u64, &[u8]), coll: Collation) -> Ordering {
    let (cx, cy) = (field_class(x.0), field_class(y.0));
    if cx != cy {
        return cx.cmp(&cy);
    }
    match cx {
        0 => Ordering::Equal,
        // Two integers (the common case): compare them directly.
        1 if x.0 != 7 && y.0 != 7 => int_field(x.0, x.1).cmp(&int_field(y.0, y.1)),
        1 => crate::value::cmp_values(&numeric_field(x.0, x.1), &numeric_field(y.0, y.1)),
        3 => x.1.cmp(y.1),
        _ => cmp_text_bytes(x.1, y.1, coll),
    }
}

/// A serial type's comparison class: NULL 0, numeric 1, TEXT 2, BLOB 3.
fn field_class(st: u64) -> u8 {
    match st {
        0 => 0,
        1..=9 => 1,
        s if s >= 12 && s % 2 == 0 => 3,
        _ => 2,
    }
}

/// Compare two UTF-8 TEXT bodies under a built-in collation.
fn cmp_text_bytes(x: &[u8], y: &[u8], coll: Collation) -> Ordering {
    match coll {
        Collation::NoCase => x
            .iter()
            .map(|b| b.to_ascii_lowercase())
            .cmp(y.iter().map(|b| b.to_ascii_lowercase())),
        Collation::RTrim => trim_spaces(x).cmp(trim_spaces(y)),
        _ => x.cmp(y),
    }
}

fn trim_spaces(b: &[u8]) -> &[u8] {
    let mut end = b.len();
    while end > 0 && b[end - 1] == b' ' {
        end -= 1;
    }
    &b[..end]
}

/// Remove the index entry equal to `record` (indexed columns + trailing rowid)
/// from the index b-tree at `root`. Returns whether it was present.
///
/// A leaf entry is dropped in place (SQLite's `dropCell`); a leaf left more
/// than two-thirds empty is rebalanced with its siblings. An entry living on
/// an interior page is replaced by its in-order predecessor (the largest entry
/// of its left subtree), exactly as SQLite's `sqlite3BtreeDelete` does.
pub fn delete_index(
    wp: &mut WritePager,
    root: u32,
    record: &[u8],
    colls: &[Collation],
    descs: &[bool],
) -> Result<bool> {
    let cmp = RecordCmp::new(wp.header().text_encoding, colls, descs);
    let (mut path, found) = seek_index_path(wp, root, record, &cmp)?;
    if found {
        super::engine::delete(wp, &mut path)?;
    }
    Ok(found)
}

/// Make the index (or `WITHOUT ROWID`) b-tree at `root` hold exactly
/// `records`, touching only the entries that differ from its current content
/// (deletes first, then inserts) instead of clearing and refilling the tree.
pub fn replace_index_contents(
    wp: &mut WritePager,
    root: u32,
    mut records: Vec<Vec<u8>>,
    colls: &[Collation],
    descs: &[bool],
) -> Result<()> {
    let mut old = Vec::new();
    {
        let mut cur = super::IndexCursor::new(wp, root);
        while let Some(r) = cur.next()? {
            old.push(r);
        }
    }
    old.sort_unstable();
    records.sort_unstable();
    records.dedup();
    let (mut i, mut j) = (0usize, 0usize);
    let mut to_del: Vec<&[u8]> = Vec::new();
    let mut to_ins: Vec<&[u8]> = Vec::new();
    while i < old.len() || j < records.len() {
        match (old.get(i), records.get(j)) {
            (Some(a), Some(b)) if a == b => {
                i += 1;
                j += 1;
            }
            (Some(a), Some(b)) if a < b => {
                to_del.push(a);
                i += 1;
            }
            (Some(a), None) => {
                to_del.push(a);
                i += 1;
            }
            (_, Some(b)) => {
                to_ins.push(b);
                j += 1;
            }
            (None, None) => break,
        }
    }
    for r in &to_del {
        if !delete_index(wp, root, r, colls, descs)? {
            // The tree disagrees with its own scan (cannot happen on a sound
            // tree): fall back to a full refill.
            clear_index(wp, root)?;
            for r in &records {
                insert_index(wp, root, r, colls, descs)?;
            }
            return Ok(());
        }
    }
    for r in &to_ins {
        insert_index(wp, root, r, colls, descs)?;
    }
    Ok(())
}

/// Recursively free every page of the b-tree at `root` (interior, leaf, and all
/// overflow chains), returning them to the freelist. Works for table and index
/// trees alike — used by index rebuild and `DROP`.
pub fn free_tree(wp: &mut WritePager, root: u32) -> Result<()> {
    // `btreeDropTable`: clear the tree (the root becomes an empty leaf),
    // then free the root.
    super::engine::clear_database_page(wp, root, false)?;
    wp.free_page(root)
}

/// Empty an index b-tree while keeping its root page number stable: free every
/// descendant page (and all overflow chains) and reset the root to an empty leaf.
/// Used to rebuild an index in place on `DELETE`/`UPDATE` without having to
/// update the index's `rootpage` in `sqlite_schema`.
pub fn clear_index(wp: &mut WritePager, root: u32) -> Result<()> {
    super::engine::clear_database_page(wp, root, false)
}

pub(super) fn build_index_rcell(wp: &mut WritePager, record: &[u8]) -> Result<Vec<u8>> {
    let usable = wp.usable_size();
    let (local, has_overflow) = payload_split(PageType::LeafIndex, usable, record.len());
    let mut cell = Vec::with_capacity(varint::MAX_LEN + local + 4);
    let mut vbuf = [0u8; varint::MAX_LEN];
    let n = varint::encode(record.len() as u64, &mut vbuf);
    cell.extend_from_slice(&vbuf[..n]);
    cell.extend_from_slice(&record[..local]);
    if has_overflow {
        let first = write_overflow_chain(wp, &record[local..])?;
        cell.extend_from_slice(&first.to_be_bytes());
    }
    Ok(cell)
}

fn cmp_records(
    a: &[u8],
    b: &[u8],
    enc: TextEncoding,
    colls: &[Collation],
    descs: &[bool],
) -> Result<Ordering> {
    let va = decode_record(a, enc)?;
    let vb = decode_record(b, enc)?;
    for (i, (x, y)) in va.iter().zip(vb.iter()).enumerate() {
        let c = colls.get(i).copied().unwrap_or_default();
        let o = cmp_values_coll(x, y, c);
        let o = if descs.get(i).copied().unwrap_or(false) {
            o.reverse()
        } else {
            o
        };
        if o != Ordering::Equal {
            return Ok(o);
        }
    }
    Ok(va.len().cmp(&vb.len()))
}

/// The number of entries in the b-tree at `root` — rows of a table b-tree or
/// keys of an index b-tree — counted from page headers alone without decoding a
/// single cell (SQLite's `sqlite3BtreeCount`, behind `OP_Count`).
pub(crate) fn btree_entry_count(src: &dyn PageSource, root: u32) -> Result<u64> {
    let mut total = 0u64;
    let mut stack: Vec<(u32, u32)> = vec![(root, 0)];
    while let Some((page_no, depth)) = stack.pop() {
        if depth >= 20 {
            return Err(Error::Corrupt("b-tree depth limit exceeded".into()));
        }
        let page = src.page(page_no)?;
        let d = page.data();
        let body = if page_no == 1 { 100 } else { 0 };
        let kind = cellops::page_type(*d.get(body).unwrap_or(&0))?;
        let n = cellops::num_cells(d, body);
        match kind {
            PageType::LeafTable | PageType::LeafIndex => total += n as u64,
            PageType::InteriorTable | PageType::InteriorIndex => {
                if kind == PageType::InteriorIndex {
                    total += n as u64; // interior index cells are entries too
                }
                let usable = src.usable_size();
                for i in 0..n {
                    let pc = cellops::cell_ptr(d, body, 12, i, usable)?;
                    let child = d
                        .get(pc..pc + 4)
                        .ok_or_else(|| Error::Corrupt("cell past page".into()))?;
                    stack.push((
                        u32::from_be_bytes([child[0], child[1], child[2], child[3]]),
                        depth + 1,
                    ));
                }
                let r = d
                    .get(body + 8..body + 12)
                    .ok_or_else(|| Error::Corrupt("short page".into()))?;
                stack.push((u32::from_be_bytes([r[0], r[1], r[2], r[3]]), depth + 1));
            }
        }
    }
    Ok(total)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::btree::index_seek::index_range_records;
    use crate::format::record::encode_record;
    use crate::value::cmp_values;
    use crate::vfs::{OpenFlags, Vfs, memory::MemoryVfs};

    /// Insert index records with scrambled keys into a small-page tree so it
    /// grows several levels deep, then verify the index holds every entry, in
    /// key order, and stays compact (sibling rebalancing avoided fragmentation).
    #[test]
    fn deep_index_random_order_is_compact_and_ordered() {
        let vfs = MemoryVfs::new();
        let f = vfs.open("db", OpenFlags::READ_WRITE_CREATE).unwrap();
        let mut wp = WritePager::create(f, None, 512).unwrap();
        let root = create_index_root(&mut wp).unwrap();

        // 5001 is prime; key = i*104729 mod 5001 is a permutation of 0..5000.
        let n: i64 = 5001;
        for i in 0..n {
            let key = (i.wrapping_mul(104729)).rem_euclid(n);
            let rec = encode_record(&[Value::Integer(key), Value::Integer(i)]);
            insert_index(&mut wp, root, &rec, &[], &[]).unwrap();
        }

        let recs = index_range_records(&wp, root, None, None, &[], &[]).unwrap();
        assert_eq!(recs.len(), n as usize);
        let mut prev = -1i64;
        for r in &recs {
            let key = match r[0] {
                Value::Integer(k) => k,
                _ => panic!("bad key"),
            };
            assert!(key > prev, "index out of order: {key} after {prev}");
            prev = key;
        }
        assert!(
            wp.page_count() < 300,
            "index fragmented: {} pages for {n} entries",
            wp.page_count()
        );
    }

    /// Insert scrambled keys into a deep small-page index, delete them all in
    /// another scrambled order (exercising leaf drops, interior-entry
    /// predecessor promotion and sibling merges), checking order throughout.
    #[test]
    fn deep_index_delete_all_shrinks_and_stays_ordered() {
        let vfs = MemoryVfs::new();
        let f = vfs.open("db", OpenFlags::READ_WRITE_CREATE).unwrap();
        let mut wp = WritePager::create(f, None, 512).unwrap();
        let root = create_index_root(&mut wp).unwrap();
        let n: i64 = 3001;
        let key = |i: i64| (i.wrapping_mul(104729)).rem_euclid(n);
        let rec = |k: i64| {
            encode_record(&[
                Value::Text(alloc::format!("key-{k:05}-{}", "x".repeat((k % 7) as usize)).into()),
                Value::Integer(k),
            ])
        };
        for i in 0..n {
            insert_index(&mut wp, root, &rec(key(i)), &[], &[]).unwrap();
        }
        let peak = wp.page_count();
        for i in 0..n {
            let k = (i.wrapping_mul(7919)).rem_euclid(n);
            assert!(delete_index(&mut wp, root, &rec(k), &[], &[]).unwrap());
            assert!(!delete_index(&mut wp, root, &rec(k), &[], &[]).unwrap());
            if i % 500 == 0 || i == n - 1 {
                let recs = index_range_records(&wp, root, None, None, &[], &[]).unwrap();
                assert_eq!(recs.len(), (n - i - 1) as usize);
                for w in recs.windows(2) {
                    assert!(cmp_values(&w[0][0], &w[1][0]) == Ordering::Less);
                }
            }
        }
        // Every page but the root went back to the freelist.
        assert_eq!(wp.header().freelist_count + 2, peak);
    }
}
