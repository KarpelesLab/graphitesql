//! Writing to table b-trees: cell construction (with overflow), insertion, and
//! node splitting.
//!
//! Single-cell changes are made in place (`cellops`: SQLite's `insertCell` /
//! `dropCell`), and so is the parent update after a leaf rebalance (the old
//! dividers dropped, the new ones inserted, as `balance_nonroot` does). Pages
//! that a rebalance fills from scratch — the new siblings, a split interior
//! page — are serialized with a canonical packed layout (cell-pointer array
//! right after the header, cell content packed against the end of the page,
//! no freeblocks). SQLite accepts any valid free-space layout, so both kinds of
//! page pass `PRAGMA integrity_check`.
//!
//! Insertion is the classic B-tree recursion: descend to the target leaf,
//! insert, and split bottom-up when a page overflows, propagating a separator to
//! the parent and growing a new root when the root itself splits. Index-tree
//! maintenance is handled in Phase 7.

use super::cellops;
use super::page::{BtreePage, PageType, payload_split};
use crate::error::{Error, Result};
use crate::pager::{PageSource, WritePager};
use crate::util::varint;
use alloc::vec;
use alloc::vec::Vec;

/// Allocate a fresh, empty table b-tree (a single leaf page) and return its
/// root page number. Use this when creating a table.
pub fn create_table_root(wp: &mut WritePager) -> Result<u32> {
    let root = wp.allocate_root_page()?;
    super::engine::zero_root(wp, root, super::engine::TABLE_LEAF)?;
    Ok(root)
}

/// Insert (or replace) a row `(rowid, payload)` into the table b-tree at `root`.
pub fn insert_table(wp: &mut WritePager, root: u32, rowid: i64, payload: &[u8]) -> Result<()> {
    let (mut path, exists) = seek_table_path(wp, root, rowid)?;
    super::engine::insert(wp, &mut path, exists, false, Some(rowid), payload, false)?;
    Ok(())
}

/// Descend the table b-tree at `root` to the leaf that owns `rowid`, reading
/// pages without copying them (binary search at every level, like SQLite's
/// `sqlite3BtreeTableMoveto`).
fn seek_table_path(wp: &WritePager, root: u32, rowid: i64) -> Result<(super::engine::Path, bool)> {
    let usable = wp.usable_size();
    let mut page_no = root;
    let mut path = super::engine::Path::new();
    for _ in 0..20 {
        let body = if page_no == 1 {
            crate::format::header::HEADER_LEN
        } else {
            0
        };
        let step = wp.with_page(
            page_no,
            |d| -> Result<core::result::Result<(u32, usize), (usize, bool)>> {
                let kind = cellops::page_type(*d.get(body).ok_or_else(short_page)?)?;
                let hdr = cellops::header_len(kind);
                let n = cellops::num_cells(d, body);
                if body + hdr + 2 * n > usable {
                    return Err(Error::Corrupt("cell pointer array past page".into()));
                }
                match kind {
                    PageType::InteriorTable => {
                        // First cell whose key >= rowid; else the right child.
                        let (mut lo, mut hi) = (0usize, n);
                        while lo < hi {
                            let mid = (lo + hi) / 2;
                            let pc = cellops::cell_ptr(d, body, hdr, mid, usable)?;
                            let (key, _) = varint::decode_i64(&d[pc + 4..usable])
                                .ok_or_else(|| Error::Corrupt("bad interior key".into()))?;
                            if key < rowid {
                                lo = mid + 1;
                            } else {
                                hi = mid;
                            }
                        }
                        let child = if lo < n {
                            let pc = cellops::cell_ptr(d, body, hdr, lo, usable)?;
                            u32::from_be_bytes([d[pc], d[pc + 1], d[pc + 2], d[pc + 3]])
                        } else {
                            u32::from_be_bytes([
                                d[body + 8],
                                d[body + 9],
                                d[body + 10],
                                d[body + 11],
                            ])
                        };
                        Ok(Ok((child, lo)))
                    }
                    PageType::LeafTable => {
                        let (mut lo, mut hi) = (0usize, n);
                        let mut exists = false;
                        while lo < hi {
                            let mid = (lo + hi) / 2;
                            let pc = cellops::cell_ptr(d, body, hdr, mid, usable)?;
                            let (_, n1) = varint::decode(&d[pc..usable])
                                .ok_or_else(|| Error::Corrupt("bad leaf cell".into()))?;
                            let (key, _) = varint::decode_i64(&d[pc + n1..usable])
                                .ok_or_else(|| Error::Corrupt("bad leaf rowid".into()))?;
                            match key.cmp(&rowid) {
                                core::cmp::Ordering::Less => lo = mid + 1,
                                core::cmp::Ordering::Greater => hi = mid,
                                core::cmp::Ordering::Equal => {
                                    lo = mid;
                                    exists = true;
                                    break;
                                }
                            }
                        }
                        Ok(Err((lo, exists)))
                    }
                    _ => Err(Error::Corrupt("table b-tree contains an index page".into())),
                }
            },
        )??;
        match step {
            Ok((child, idx)) => {
                path.push((page_no, idx));
                page_no = child;
            }
            Err((idx, exists)) => {
                path.push((page_no, idx));
                return Ok((path, exists));
            }
        }
    }
    Err(Error::Corrupt("b-tree depth limit exceeded".into()))
}

fn short_page() -> Error {
    Error::Corrupt("page too small for b-tree header".into())
}

/// Delete the row with `rowid` from the table b-tree at `root`, if present.
/// Returns whether a row was removed.
pub fn delete_table(wp: &mut WritePager, root: u32, rowid: i64) -> Result<bool> {
    let (mut path, exists) = seek_table_path(wp, root, rowid)?;
    if !exists {
        return Ok(false);
    }
    super::engine::delete(wp, &mut path)?;
    Ok(true)
}

/// Empty a table b-tree while keeping its root page number stable: free every
/// descendant page (and overflow chain) and reset the root to an empty leaf.
/// Used to compact a table in place after deletes leave empty/underfull pages,
/// without having to rewrite the table's `rootpage` in `sqlite_schema`.
pub fn clear_table(wp: &mut WritePager, root: u32) -> Result<()> {
    super::engine::clear_database_page(wp, root, false)
}

/// Whether the table b-tree at `root` has any empty leaf page below an interior
/// page (i.e. reclaimable waste from deletes). A single-leaf table never does.
pub fn table_has_empty_leaf(wp: &dyn PageSource, root: u32) -> Result<bool> {
    fn walk(wp: &dyn PageSource, page_no: u32) -> Result<bool> {
        let bt = BtreePage::parse(wp.page(page_no)?)?;
        match bt.page_type() {
            PageType::LeafTable => Ok(bt.num_cells() == 0),
            PageType::InteriorTable => {
                for i in 0..bt.num_cells() {
                    if walk(wp, bt.child_pointer(i)?)? {
                        return Ok(true);
                    }
                }
                walk(wp, bt.right_pointer())
            }
            _ => Ok(false),
        }
    }
    let bt = BtreePage::parse(wp.page(root)?)?;
    if bt.page_type() == PageType::LeafTable {
        return Ok(false);
    }
    walk(wp, root)
}

/// Build the on-page cell bytes for a table-leaf row, allocating overflow pages
/// for any payload that does not fit locally.
pub(super) fn build_leaf_cell(wp: &mut WritePager, rowid: i64, payload: &[u8]) -> Result<Vec<u8>> {
    let usable = wp.usable_size();
    let (local_len, has_overflow) = payload_split(PageType::LeafTable, usable, payload.len());

    let mut cell = Vec::with_capacity(2 * varint::MAX_LEN + local_len + 4);
    let mut vbuf = [0u8; varint::MAX_LEN];
    let n = varint::encode(payload.len() as u64, &mut vbuf);
    cell.extend_from_slice(&vbuf[..n]);
    let n = varint::encode_i64(rowid, &mut vbuf);
    cell.extend_from_slice(&vbuf[..n]);
    cell.extend_from_slice(&payload[..local_len]);

    if has_overflow {
        let first = write_overflow_chain(wp, &payload[local_len..])?;
        cell.extend_from_slice(&first.to_be_bytes());
    }
    Ok(cell)
}

/// Write `data` across a chain of overflow pages, returning the first page.
pub(crate) fn write_overflow_chain(wp: &mut WritePager, data: &[u8]) -> Result<u32> {
    let cap = wp.usable_size() - 4; // bytes of payload per overflow page
    // Allocate all pages first so we know each page's successor.
    let n_pages = data.len().div_ceil(cap);
    let mut pages = Vec::with_capacity(n_pages);
    for _ in 0..n_pages {
        pages.push(wp.allocate_page()?);
    }
    let page_size = wp.usable_size() + wp.header().reserved_space as usize;
    for (i, &pno) in pages.iter().enumerate() {
        let next = if i + 1 < pages.len() { pages[i + 1] } else { 0 };
        let start = i * cap;
        let end = (start + cap).min(data.len());
        let mut buf = vec![0u8; page_size];
        buf[0..4].copy_from_slice(&next.to_be_bytes());
        buf[4..4 + (end - start)].copy_from_slice(&data[start..end]);
        wp.write_page(pno, buf)?;
    }
    Ok(pages[0])
}

/// The largest rowid in the table b-tree at `root` (`None` when the table is
/// empty), found by following right-child pointers down to the last leaf and
/// decoding only its last cell's rowid — the cheap descent `OP_NewRowid` makes
/// through `sqlite3BtreeLast`. Falls back to a full cursor for the unusual
/// shape of an empty non-root leaf.
pub(crate) fn table_max_rowid(src: &dyn PageSource, root: u32) -> Result<Option<i64>> {
    let usable = src.usable_size();
    let mut page_no = root;
    for _ in 0..20 {
        let page = src.page(page_no)?;
        let d = page.data();
        let body = if page_no == 1 { 100 } else { 0 };
        match cellops::page_type(*d.get(body).unwrap_or(&0))? {
            PageType::InteriorTable => {
                let r = d.get(body + 8..body + 12).ok_or_else(short_page)?;
                page_no = u32::from_be_bytes([r[0], r[1], r[2], r[3]]);
            }
            PageType::LeafTable => {
                let n = cellops::num_cells(d, body);
                if n == 0 {
                    if page_no == root {
                        return Ok(None);
                    }
                    break; // an empty non-root leaf: let the cursor sort it out
                }
                let pc = cellops::cell_ptr(d, body, 8, n - 1, usable)?;
                let tail = d.get(pc..usable).ok_or_else(short_page)?;
                let (_, n1) = varint::decode(tail).ok_or_else(short_page)?;
                let (rowid, _) = varint::decode(&tail[n1..]).ok_or_else(short_page)?;
                return Ok(Some(rowid as i64));
            }
            _ => return Err(Error::Corrupt("table b-tree contains an index page".into())),
        }
    }
    let mut cur = super::TableCursor::new(src, root);
    Ok(if cur.last()? {
        Some(cur.rowid()?)
    } else {
        None
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::btree::TableCursor;
    use crate::format::TextEncoding;
    use crate::format::record::{decode_record, encode_record};
    use crate::value::Value;
    use crate::vfs::{OpenFlags, Vfs, memory::MemoryVfs};

    fn new_table_root(wp: &mut WritePager) -> u32 {
        create_table_root(wp).unwrap()
    }

    fn wp() -> WritePager {
        let vfs = MemoryVfs::new();
        let f = vfs.open("db", OpenFlags::READ_WRITE_CREATE).unwrap();
        WritePager::create(f, None, 4096).unwrap()
    }

    fn wp_sized(page_size: u32) -> WritePager {
        let vfs = MemoryVfs::new();
        let f = vfs.open("db", OpenFlags::READ_WRITE_CREATE).unwrap();
        WritePager::create(f, None, page_size).unwrap()
    }

    /// Insert rowids in a scrambled (non-sequential) order into a small-page tree
    /// so it grows several levels deep, then verify every row is present, in
    /// order, and the tree stays compact (sibling rebalancing avoided the
    /// 1-cell-per-page fragmentation the greedy splitter produced).
    #[test]
    fn deep_tree_random_order_is_compact_and_ordered() {
        let mut wp = wp_sized(512);
        let root = new_table_root(&mut wp);
        // 5001 is prime; i*104729 mod 5001 is a permutation of 0..5000.
        let n: i64 = 5001;
        for i in 0..n {
            let rowid = (i.wrapping_mul(104729)).rem_euclid(n) + 1;
            let rec = encode_record(&[Value::Integer(rowid), Value::Integer(rowid * 3)]);
            insert_table(&mut wp, root, rowid, &rec).unwrap();
        }
        // Scan back: strictly ascending, all present, payloads intact.
        let mut cur = TableCursor::new(&wp, root);
        let mut prev = 0i64;
        let mut count = 0i64;
        let mut ok = cur.first().unwrap();
        while ok {
            let rid = cur.rowid().unwrap();
            assert!(rid > prev, "out of order: {rid} after {prev}");
            prev = rid;
            let cols = decode_record(&cur.payload().unwrap(), TextEncoding::Utf8).unwrap();
            assert_eq!(cols[1], Value::Integer(rid * 3));
            count += 1;
            ok = cur.next().unwrap();
        }
        assert_eq!(count, n);
        // Compactness: a fragmented tree would use thousands of pages for 5001
        // tiny rows on 512-byte pages; a well-filled one uses ~120-150.
        assert!(
            wp.page_count() < 250,
            "tree fragmented: {} pages for {n} rows",
            wp.page_count()
        );
    }

    /// Delete every row of a deep small-page table in scrambled order: rows
    /// stay ordered, overflow chains are reclaimed, and the tree shrinks back
    /// to its root (sibling merges + root collapse).
    #[test]
    fn deep_tree_delete_all_merges_back_to_root() {
        let mut wp = wp_sized(512);
        let root = new_table_root(&mut wp);
        let n: i64 = 3001;
        for i in 0..n {
            let rowid = (i.wrapping_mul(104729)).rem_euclid(n) + 1;
            let big = if rowid % 97 == 0 {
                2000
            } else {
                (rowid % 40) as usize
            };
            let rec = encode_record(&[Value::Integer(rowid), Value::Blob(alloc::vec![7u8; big])]);
            insert_table(&mut wp, root, rowid, &rec).unwrap();
        }
        let peak = wp.page_count();
        for i in 0..n {
            let rowid = (i.wrapping_mul(7919)).rem_euclid(n) + 1;
            assert!(delete_table(&mut wp, root, rowid).unwrap());
            assert!(!delete_table(&mut wp, root, rowid).unwrap());
            if i % 500 == 0 {
                let mut cur = TableCursor::new(&wp, root);
                let (mut prev, mut count) = (0i64, 0i64);
                let mut ok = cur.first().unwrap();
                while ok {
                    let rid = cur.rowid().unwrap();
                    assert!(rid > prev);
                    prev = rid;
                    count += 1;
                    ok = cur.next().unwrap();
                }
                assert_eq!(count, n - i - 1);
            }
        }
        // Page 1 + the root remain; everything else is free.
        assert_eq!(wp.header().freelist_count + 2, peak);
    }

    #[test]
    fn insert_and_scan_back_small() {
        let mut wp = wp();
        let root = new_table_root(&mut wp);
        for i in 1..=20i64 {
            let rec = encode_record(&[Value::Null, Value::Text(alloc::format!("row{i}").into())]);
            insert_table(&mut wp, root, i, &rec).unwrap();
        }
        // Scan back via the read cursor over the same WritePager.
        let mut cur = TableCursor::new(&wp, root);
        let mut seen = Vec::new();
        let mut ok = cur.first().unwrap();
        while ok {
            seen.push(cur.rowid().unwrap());
            ok = cur.next().unwrap();
        }
        assert_eq!(seen, (1..=20).collect::<Vec<_>>());
    }

    #[test]
    fn insert_many_forces_splits() {
        let mut wp = wp();
        let root = new_table_root(&mut wp);
        // Enough rows to require multiple leaves and at least one interior level.
        for i in 1..=1000i64 {
            let rec = encode_record(&[Value::Null, Value::Integer(i * 7)]);
            insert_table(&mut wp, root, i, &rec).unwrap();
        }
        let mut cur = TableCursor::new(&wp, root);
        let mut count = 0i64;
        let mut prev = 0i64;
        let mut ok = cur.first().unwrap();
        while ok {
            let rid = cur.rowid().unwrap();
            assert!(rid > prev);
            prev = rid;
            // Verify the payload decodes and the stored column matches.
            let cols = decode_record(&cur.payload().unwrap(), TextEncoding::Utf8).unwrap();
            assert_eq!(cols[1], Value::Integer(rid * 7));
            count += 1;
            ok = cur.next().unwrap();
        }
        assert_eq!(count, 1000);
    }

    #[test]
    fn insert_with_overflow_payload() {
        let mut wp = wp();
        let root = new_table_root(&mut wp);
        let big = alloc::vec![0xABu8; 10_000];
        let rec = encode_record(&[Value::Null, Value::Blob(big.clone())]);
        insert_table(&mut wp, root, 1, &rec).unwrap();
        let mut cur = TableCursor::new(&wp, root);
        assert!(cur.first().unwrap());
        let cols = decode_record(&cur.payload().unwrap(), TextEncoding::Utf8).unwrap();
        assert_eq!(cols[1], Value::Blob(big));
    }
}
