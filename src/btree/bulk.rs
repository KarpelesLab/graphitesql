//! Bulk-loading an empty b-tree from entries that are already in key order.
//!
//! SQLite copies a table into a fresh b-tree in key order when it can (the
//! `xferOptimization` behind `VACUUM` and `INSERT INTO t SELECT * FROM u`, with
//! the `BTREE_APPEND` hint), so every insert lands at the right edge and the
//! tree is built without a search per row. This module does the same thing
//! bottom-up: it packs the entries into leaves left to right, then builds each
//! interior level over the one below it until a single node remains, which is
//! written to the (pre-allocated) root page. No key comparisons are made — the
//! caller guarantees the order (a table's rowids are checked to be ascending).
//!
//! Every page except the right-most of each level is filled as far as it can
//! go, and every interior page keeps at least one cell, so the result is a
//! valid, compact b-tree that passes `PRAGMA integrity_check`.

use super::index_writer::append_index_rcell;
use super::writer::append_leaf_cell;
use crate::error::Result;
use crate::pager::{PageSource, WritePager};
use crate::util::varint;
use alloc::vec;
use alloc::vec::Vec;

/// Page-type bytes.
const LEAF_TABLE: u8 = 0x0d;
const INTERIOR_TABLE: u8 = 0x05;
const LEAF_INDEX: u8 = 0x0a;
const INTERIOR_INDEX: u8 = 0x02;

/// Serialize one b-tree page (`root` is never page 1, so the header is at 0).
fn serialize(
    page_size: usize,
    usable: usize,
    kind: u8,
    cells: &[&[u8]],
    right: Option<u32>,
) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; page_size];
    let hdr = if right.is_some() { 12 } else { 8 };
    let ptr_end = hdr + 2 * cells.len();
    let mut content = usable;
    for (i, cell) in cells.iter().enumerate() {
        // A cell takes at least 4 bytes (fillInCell pads a smaller one with
        // zeros, so that it can become a freeblock).
        let sz = cell.len().max(4);
        if content < sz || content - sz < ptr_end {
            return Err(crate::fuzzcov::corrupt("bulk-load page overflow".into()));
        }
        content -= sz;
        buf[content..content + cell.len()].copy_from_slice(cell);
        buf[hdr + 2 * i..hdr + 2 * i + 2].copy_from_slice(&(content as u16).to_be_bytes());
    }
    buf[0] = kind;
    buf[3..5].copy_from_slice(&(cells.len() as u16).to_be_bytes());
    let ccs = if content >= 65536 { 0 } else { content as u16 };
    buf[5..7].copy_from_slice(&ccs.to_be_bytes());
    if let Some(r) = right {
        buf[8..12].copy_from_slice(&r.to_be_bytes());
    }
    Ok(buf)
}

/// The cells of a page being filled, back to back in one buffer (no
/// allocation per cell).
#[derive(Default)]
struct CellList {
    bytes: Vec<u8>,
    /// The end of each cell in `bytes`.
    ends: Vec<usize>,
}

impl CellList {
    fn len(&self) -> usize {
        self.ends.len()
    }

    fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// Record the bytes appended to [`bytes`](Self::bytes) since the last
    /// cell as a new cell; returns its size.
    fn close_cell(&mut self) -> usize {
        let start = self.ends.last().copied().unwrap_or(0);
        self.ends.push(self.bytes.len());
        self.bytes.len() - start
    }

    /// The first `n` cells.
    fn refs(&self, n: usize) -> Vec<&[u8]> {
        let mut start = 0;
        self.ends[..n]
            .iter()
            .map(|&end| {
                let c = &self.bytes[start..end];
                start = end;
                c
            })
            .collect()
    }

    /// Drop every cell but the last.
    fn keep_last(&mut self) {
        let n = self.ends.len();
        if n < 2 {
            return;
        }
        let start = self.ends[n - 2];
        self.bytes.drain(..start);
        self.ends.clear();
        self.ends.push(self.bytes.len());
    }

    /// Remove the last cell, returning it.
    fn pop(&mut self) -> Option<Vec<u8>> {
        self.ends.pop()?;
        let start = self.ends.last().copied().unwrap_or(0);
        Some(self.bytes.split_off(start))
    }

    /// Append `cell` as a new cell.
    fn push(&mut self, cell: &[u8]) {
        self.bytes.extend_from_slice(cell);
        self.close_cell();
    }

    fn clear(&mut self) {
        self.bytes.clear();
        self.ends.clear();
    }
}

/// Shared page writer: allocates (or, for the final top node, reuses `root`).
struct Sink {
    page_size: usize,
    usable: usize,
}

impl Sink {
    fn new(wp: &WritePager) -> Sink {
        let usable = wp.usable_size();
        Sink {
            page_size: usable + wp.header().reserved_space as usize,
            usable,
        }
    }

    /// Bytes available for cells + pointers on a page with an `hdr`-byte header.
    fn room(&self, hdr: usize) -> usize {
        self.usable - hdr
    }

    fn write(
        &self,
        wp: &mut WritePager,
        page: Option<u32>,
        kind: u8,
        cells: &[&[u8]],
        right: Option<u32>,
    ) -> Result<u32> {
        let pno = match page {
            Some(p) => p,
            None => wp.allocate_page()?,
        };
        let buf = serialize(self.page_size, self.usable, kind, cells, right)?;
        wp.write_page(pno, buf)?;
        Ok(pno)
    }
}

/// Fill the empty table b-tree at `root` with the rows `next` yields, in
/// strictly ascending rowid order: each call writes the next row's record
/// into the (cleared) buffer it is given, reused for every row, and
/// returns its rowid, or `None` at the end.
pub fn bulk_load_table(
    wp: &mut WritePager,
    root: u32,
    next: &mut dyn FnMut(&mut Vec<u8>) -> Result<Option<i64>>,
) -> Result<()> {
    let sink = Sink::new(wp);
    let leaf_room = sink.room(8);
    // Completed leaves: (page, max rowid).
    let mut level: Vec<(u32, i64)> = Vec::new();
    let mut cells = CellList::default();
    let mut used = 0usize;
    let mut last_key: Option<i64> = None;
    let mut rec: Vec<u8> = Vec::new();
    loop {
        rec.clear();
        let Some(rowid) = next(&mut rec)? else {
            break;
        };
        if last_key.is_some_and(|k| k >= rowid) {
            return Err(crate::fuzzcov::corrupt(
                "bulk-load rows out of order".into(),
            ));
        }
        append_leaf_cell(wp, rowid, &rec, &mut cells.bytes)?;
        let len = cells.close_cell();
        if used + len.max(4) + 2 > leaf_room && cells.len() > 1 {
            let refs = cells.refs(cells.len() - 1);
            let p = sink.write(wp, None, LEAF_TABLE, &refs, None)?;
            level.push((p, last_key.unwrap_or(0)));
            cells.keep_last();
            used = 0;
        }
        used += len.max(4) + 2;
        last_key = Some(rowid);
    }
    let refs = cells.refs(cells.len());
    if level.is_empty() {
        sink.write(wp, Some(root), LEAF_TABLE, &refs, None)?;
        return Ok(());
    }
    let p = sink.write(wp, None, LEAF_TABLE, &refs, None)?;
    level.push((p, last_key.unwrap_or(0)));

    // Interior levels: cell = child (4) + varint(max rowid of child).
    let int_room = sink.room(12);
    loop {
        let cost = |i: usize| {
            let mut vb = [0u8; varint::MAX_LEN];
            4 + varint::encode_i64(level[i].1, &mut vb) + 2
        };
        let groups = group_interior(level.len(), int_room, &cost)?;
        let top = groups.len() == 1;
        let mut next: Vec<(u32, i64)> = Vec::with_capacity(groups.len());
        for &(a, b) in &groups {
            let mut owned: Vec<Vec<u8>> = Vec::with_capacity(b - a);
            for &(child, key) in &level[a..b] {
                let mut c = Vec::with_capacity(13);
                c.extend_from_slice(&child.to_be_bytes());
                let mut vb = [0u8; varint::MAX_LEN];
                let n = varint::encode_i64(key, &mut vb);
                c.extend_from_slice(&vb[..n]);
                owned.push(c);
            }
            let refs: Vec<&[u8]> = owned.iter().map(|c| c.as_slice()).collect();
            let target = if top { Some(root) } else { None };
            let p = sink.write(wp, target, INTERIOR_TABLE, &refs, Some(level[b].0))?;
            next.push((p, level[b].1));
        }
        if top {
            return Ok(());
        }
        level = next;
    }
}

/// Fill the empty index (or `WITHOUT ROWID`) b-tree at `root` with the
/// records `next` yields, which must already be in the index's sort order
/// (e.g. read in order from another b-tree with the same key definition):
/// each call writes the next record into the (cleared) buffer it is given
/// and returns `true`, or `false` at the end.
pub fn bulk_load_index(
    wp: &mut WritePager,
    root: u32,
    next: &mut dyn FnMut(&mut Vec<u8>) -> Result<bool>,
) -> Result<()> {
    let sink = Sink::new(wp);
    let leaf_room = sink.room(8);
    // Completed children of the level being built, and the separator record
    // cell (on-page bytes, no child pointer) that follows each child but the
    // last: `seps.len() == children.len()` while building leaves (the last one
    // pending), trimmed to `children.len() - 1` once the level is closed.
    let mut children: Vec<u32> = Vec::new();
    let mut seps: Vec<Vec<u8>> = Vec::new();
    let mut cells = CellList::default();
    let mut used = 0usize;
    // A record that did not fit the full leaf: it becomes the separator after
    // that leaf once a following entry exists to start the next leaf.
    let mut pending: Option<Vec<u8>> = None;
    // The cells of the most recently flushed leaf, kept in case its last entry
    // has to become a separator after all (see below).
    let mut flushed = CellList::default();
    let mut rec: Vec<u8> = Vec::new();
    loop {
        rec.clear();
        if !next(&mut rec)? {
            break;
        }
        append_index_rcell(wp, &rec, &mut cells.bytes)?;
        let len = cells.close_cell();
        if let Some(sep) = pending.take() {
            // The previous leaf was flushed; `sep` separates it from this one.
            seps.push(sep);
        }
        if used + len.max(4) + 2 > leaf_room && cells.len() > 1 {
            let cell = cells.pop().unwrap_or_default();
            let refs = cells.refs(cells.len());
            children.push(sink.write(wp, None, LEAF_INDEX, &refs, None)?);
            core::mem::swap(&mut flushed, &mut cells);
            cells.clear();
            used = 0;
            pending = Some(cell);
            continue;
        }
        used += len.max(4) + 2;
    }
    if let Some(last) = pending.take() {
        // Nothing followed the last separator candidate, so it is the sole
        // entry of the final leaf, and the previous leaf's last entry moves up
        // to separate the two (that leaf keeps at least one entry: a leaf
        // always holds several maximal cells).
        let prev = *children.last().unwrap_or(&root);
        let sep = flushed
            .pop()
            .ok_or_else(|| crate::fuzzcov::corrupt("bulk-load leaf bookkeeping".into()))?;
        if flushed.is_empty() {
            return Err(crate::fuzzcov::corrupt("bulk-load leaf bookkeeping".into()));
        }
        let refs = flushed.refs(flushed.len());
        sink.write(wp, Some(prev), LEAF_INDEX, &refs, None)?;
        seps.push(sep);
        cells.push(&last);
    }
    let refs = cells.refs(cells.len());
    if children.is_empty() {
        sink.write(wp, Some(root), LEAF_INDEX, &refs, None)?;
        return Ok(());
    }
    children.push(sink.write(wp, None, LEAF_INDEX, &refs, None)?);
    debug_assert_eq!(seps.len() + 1, children.len());

    // Interior levels: child `i` and separator `i` form a cell; the separator
    // after a node's right-most child is promoted to the next level.
    let int_room = sink.room(12);
    loop {
        let n = children.len();
        let cost = |i: usize| 4 + seps[i].len() + 2;
        let groups = group_interior(n, int_room, &cost)?;
        let top = groups.len() == 1;
        let mut next_children: Vec<u32> = Vec::with_capacity(groups.len());
        let mut next_seps: Vec<Vec<u8>> = Vec::with_capacity(groups.len());
        for (g, &(a, b)) in groups.iter().enumerate() {
            let mut owned: Vec<Vec<u8>> = Vec::with_capacity(b - a);
            for i in a..b {
                let mut c = Vec::with_capacity(4 + seps[i].len());
                c.extend_from_slice(&children[i].to_be_bytes());
                c.extend_from_slice(&seps[i]);
                owned.push(c);
            }
            let refs: Vec<&[u8]> = owned.iter().map(|c| c.as_slice()).collect();
            let target = if top { Some(root) } else { None };
            next_children.push(sink.write(wp, target, INTERIOR_INDEX, &refs, Some(children[b]))?);
            if g + 1 < groups.len() {
                next_seps.push(core::mem::take(&mut seps[b]));
            }
        }
        if top {
            return Ok(());
        }
        children = next_children;
        seps = next_seps;
    }
}

/// Split the `n` children of one level into the nodes of the level above.
/// A group `[a, b]` holds a cell for each child `i in a..b` (its key — the max
/// rowid for a table, separator `i` for an index — costing `cost(i)` bytes with
/// its pointer) and uses child `b` as its right pointer; the next group starts
/// at child `b + 1` (in an index, separator `b` is promoted to the parent).
/// Groups are filled greedily, and every group keeps at least one cell.
fn group_interior(
    n: usize,
    room: usize,
    cost: &dyn Fn(usize) -> usize,
) -> Result<Vec<(usize, usize)>> {
    let mut groups: Vec<(usize, usize)> = Vec::new();
    let mut start = 0usize;
    loop {
        let mut used = 0usize;
        let mut b = start;
        while b + 1 < n && used + cost(b) <= room {
            used += cost(b);
            b += 1;
        }
        groups.push((start, b));
        if b + 1 >= n {
            break;
        }
        start = b + 1;
        if start == n - 1 {
            // Only one child would remain: a group needs a cell, so take one
            // child back from the previous group (it has plenty).
            let (pa, pb) = groups.pop().unwrap_or((0, 0));
            if pb < pa + 2 {
                return Err(crate::fuzzcov::corrupt(
                    "bulk-load interior grouping".into(),
                ));
            }
            // prev = [pa, pb-1] promoting sep pb-1; last = [pb, n-1] with the
            // cell (child pb, sep pb).
            groups.push((pa, pb - 1));
            groups.push((pb, n - 1));
            break;
        }
    }
    if groups.iter().any(|&(a, b)| a == b) && n > 1 {
        return Err(crate::fuzzcov::corrupt(
            "bulk-load interior grouping".into(),
        ));
    }
    Ok(groups)
}
