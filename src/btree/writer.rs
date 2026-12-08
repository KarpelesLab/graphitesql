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

use super::cellops::{self, CellBytes};
use super::page::{BtreePage, PageType, payload_split};
use crate::error::{Error, Result};
use crate::pager::{PageSource, WritePager};
use crate::util::varint;
use alloc::vec;
use alloc::vec::Vec;

/// A leaf cell in logical form: its rowid and its raw on-page bytes.
type LeafCell = (i64, CellBytes);

/// An interior-table cell in logical form: a left-child page and its separator
/// rowid.
type InteriorCell = (u32, i64);

/// One part of a multi-way interior split: its on-page cells and its right-most
/// child pointer.
type InteriorPart = (Vec<InteriorCell>, u32);

/// A node split bubbling up to the parent. The over-full page was repacked into
/// the original page (reused, keeping its page number) plus one or more brand-new
/// right-sibling pages, each of which individually fits. `first_key` is the
/// separator key (the largest rowid in the subtree) of the reused original page.
/// `siblings` lists the new sibling pages left-to-right, each paired with the
/// largest rowid in that sibling's subtree. For an interior split the *last*
/// sibling's key is a placeholder ([`i64::MAX`]) — the parent supplies the real
/// upper bound (its own separator for this child, or nothing when the child is
/// the parent's right-most). `siblings` is always non-empty.
struct Split {
    first_key: i64,
    siblings: Vec<(i64, u32)>,
}

/// Allocate a fresh, empty table b-tree (a single leaf page) and return its
/// root page number. Use this when creating a table.
pub fn create_table_root(wp: &mut WritePager) -> Result<u32> {
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;
    let root = wp.allocate_root_page()?;
    let buf = serialize_leaf(page_size, usable, 0, &[], None)?;
    wp.write_page(root, buf)?;
    Ok(root)
}

/// Insert (or replace) a row `(rowid, payload)` into the table b-tree at `root`.
pub fn insert_table(wp: &mut WritePager, root: u32, rowid: i64, payload: &[u8]) -> Result<()> {
    insert_table_at(wp, root, rowid, payload, None).map(|_| ())
}

/// [`insert_table`] with the leaf slot already known from a positioned cursor
/// (SQLite's `sqlite3BtreeInsert` with `OPFLAG_USESEEKRESULT`: no re-descent
/// from the root). The hint is checked against the leaf's neighbouring keys
/// and ignored when it does not hold.
///
/// Returns `true` when the cell went into the hinted leaf at the hinted index
/// without restructuring the tree (so a cursor there stays valid).
pub fn insert_table_at(
    wp: &mut WritePager,
    root: u32,
    rowid: i64,
    payload: &[u8],
    hint: Option<LeafSlot>,
) -> Result<bool> {
    let cell = build_leaf_cell(wp, rowid, payload)?;
    let (slot, hinted) = match hint.filter(|h| slot_holds(wp, h, rowid).unwrap_or(false)) {
        Some(h) => (h, true),
        None => (seek_table_leaf(wp, root, rowid)?, false),
    };
    if place_table_cell(wp, &slot, &cell)? {
        // `balance_quick` puts the cell on a new page.
        let quick = !slot.exists
            && wp.with_page(slot.page, |d| cellops::num_cells(d, slot.body))? == slot.idx;
        return Ok(hinted && !quick);
    }
    // A replaced row's overflow chain is released once the new cell is in.
    let old_ovfl = if slot.exists {
        let usable = wp.usable_size();
        wp.with_page(slot.page, |d| {
            cellops::cell_overflow(d, slot.body, PageType::LeafTable, slot.idx, usable)
        })??
    } else {
        0
    };
    match insert_rec(wp, root, rowid, cell, 0)? {
        Up::Fit => {}
        Up::Split(split) => grow_root(wp, root, split)?,
        // The root itself is a leaf that overflowed: deepen the tree (SQLite's
        // `balance_deeper`) and redistribute its cells across the new children.
        Up::LeafOverfull(cells) => deepen_leaf_root(wp, root, cells)?,
        Up::Rebuild => return Err(Error::Corrupt("unexpected rebuild on insert".into())),
    }
    free_overflow_chain(wp, old_ovfl)?;
    Ok(false)
}

/// Where a rowid lands in a table b-tree: the leaf page, the cell index, and
/// whether a cell with that rowid already exists there.
#[derive(Debug, Clone, Copy)]
pub struct LeafSlot {
    /// The leaf page.
    pub page: u32,
    /// Offset of its b-tree header (100 on page 1).
    pub body: usize,
    /// The cell index the rowid has (or would have).
    pub idx: usize,
    /// Whether the cell at `idx` has exactly this rowid.
    pub exists: bool,
    /// The leaf's parent page and whether the leaf is its right-most child
    /// (`None` when the leaf is the root).
    pub parent: Option<(u32, bool)>,
    /// Whether every page on the path from the root is its parent's
    /// right-most child (the leaf holds the largest keys of the tree).
    pub edge: bool,
}

/// Whether `slot` (from a cursor) is where `rowid` belongs: a leaf whose
/// neighbouring keys bracket it. A cheap guard so a stale hint can never
/// misorder the tree.
fn slot_holds(wp: &WritePager, slot: &LeafSlot, rowid: i64) -> Result<bool> {
    let usable = wp.usable_size();
    wp.with_page(slot.page, |d| -> Result<bool> {
        if cellops::page_type(*d.get(slot.body).ok_or_else(short_page)?)? != PageType::LeafTable {
            return Ok(false);
        }
        let n = cellops::num_cells(d, slot.body);
        let key_at = |i: usize| -> Result<i64> {
            let pc = cellops::cell_ptr(d, slot.body, 8, i, usable)?;
            let (_, n1) = varint::decode(&d[pc..usable])
                .ok_or_else(|| Error::Corrupt("bad leaf cell".into()))?;
            Ok(varint::decode_i64(&d[pc + n1..usable])
                .ok_or_else(|| Error::Corrupt("bad leaf rowid".into()))?
                .0)
        };
        if slot.exists {
            return Ok(slot.idx < n && key_at(slot.idx)? == rowid);
        }
        if slot.idx > n || (slot.idx > 0 && key_at(slot.idx - 1)? >= rowid) {
            return Ok(false);
        }
        if slot.idx < n && key_at(slot.idx)? <= rowid {
            return Ok(false);
        }
        // A key before the leaf's first cell or past its last one belongs
        // here only if no other leaf could hold it: trust that only when the
        // slot is strictly inside the leaf, or the leaf is the root, or (for
        // a key past the end) the leaf is on the right edge of the tree.
        if slot.idx == 0 && n > 0 && slot.parent.is_some() {
            return Ok(false);
        }
        Ok(slot.idx < n || slot.edge)
    })?
}

/// Descend the table b-tree at `root` to the leaf that owns `rowid`, reading
/// pages without copying them (binary search at every level, like SQLite's
/// `sqlite3BtreeTableMoveto`).
fn seek_table_leaf(wp: &WritePager, root: u32, rowid: i64) -> Result<LeafSlot> {
    let usable = wp.usable_size();
    let mut page_no = root;
    let mut parent = None;
    let mut edge = true;
    for _ in 0..20 {
        let body = if page_no == 1 {
            crate::format::header::HEADER_LEN
        } else {
            0
        };
        let step = wp.with_page(
            page_no,
            |d| -> Result<core::result::Result<(u32, bool), LeafSlot>> {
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
                        Ok(Ok((child, lo == n)))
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
                        Ok(Err(LeafSlot {
                            page: page_no,
                            body,
                            idx: lo,
                            exists,
                            parent: None,
                            edge: true,
                        }))
                    }
                    _ => Err(Error::Corrupt("table b-tree contains an index page".into())),
                }
            },
        )??;
        match step {
            Ok((child, is_right)) => {
                parent = Some((page_no, is_right));
                edge &= is_right;
                page_no = child;
            }
            Err(mut slot) => {
                slot.parent = parent;
                slot.edge = edge;
                return Ok(slot);
            }
        }
    }
    Err(Error::Corrupt("b-tree depth limit exceeded".into()))
}

fn short_page() -> Error {
    Error::Corrupt("page too small for b-tree header".into())
}

/// The common insert: the target leaf has room for the new cell, so add it in
/// place (SQLite's `insertCell` without a following `balance`). Returns
/// `false` — having changed nothing — when the rowid already exists or the
/// leaf is full; the caller then takes the rebalancing path.
fn place_table_cell(wp: &mut WritePager, slot: &LeafSlot, cell: &[u8]) -> Result<bool> {
    let usable = wp.usable_size();
    if slot.exists {
        return overwrite_table_cell(wp, slot, cell);
    }
    let fits = wp.with_page(slot.page, |d| {
        cellops::fits(d, slot.body, PageType::LeafTable, usable, cell.len())
    })??;
    if !fits {
        return balance_quick(wp, slot, cell);
    }
    let d = wp.page_mut(slot.page)?;
    cellops::insert_cell(d, slot.body, PageType::LeafTable, slot.idx, cell, usable)
}

/// Replace the existing cell at `slot` with `cell` without restructuring the
/// tree (SQLite's `sqlite3BtreeInsert` on a matching key: `btreeOverwriteCell`
/// when the sizes agree, else `dropCell` + `insertCell` on the same page).
/// Returns `false` — having changed nothing — when the new cell does not fit
/// in the leaf; the caller then takes the rebalancing path.
fn overwrite_table_cell(wp: &mut WritePager, slot: &LeafSlot, cell: &[u8]) -> Result<bool> {
    let usable = wp.usable_size();
    let new_sz = cell.len().max(4);
    let (pc, old_sz, free, old_ovfl) = wp.with_page(slot.page, |d| -> Result<_> {
        let pc = cellops::cell_ptr(d, slot.body, 8, slot.idx, usable)?;
        let old_sz = cellops::cell_size(d, pc, PageType::LeafTable, usable)?;
        let free = cellops::free_space(d, slot.body, PageType::LeafTable, usable)?;
        let ovfl = cellops::cell_overflow(d, slot.body, PageType::LeafTable, slot.idx, usable)?;
        Ok((pc, old_sz, free, ovfl))
    })??;
    if old_sz == new_sz {
        let d = wp.page_mut(slot.page)?;
        d[pc..pc + cell.len()].copy_from_slice(cell);
        d[pc + cell.len()..pc + new_sz].fill(0);
    } else {
        if free + old_sz < new_sz
            || (slot.parent.is_some() && underfull(free + old_sz - new_sz, usable))
        {
            // Overfull, or shrunk enough that `balance()` would merge it.
            return Ok(false);
        }
        let secure = wp.secure_delete();
        let d = wp.page_mut(slot.page)?;
        cellops::drop_cell(d, slot.body, PageType::LeafTable, slot.idx, usable, secure)?;
        if !cellops::insert_cell(d, slot.body, PageType::LeafTable, slot.idx, cell, usable)? {
            return Err(Error::Corrupt("leaf lost room during overwrite".into()));
        }
    }
    free_overflow_chain(wp, old_ovfl)?;
    Ok(true)
}

/// SQLite's `balance_quick`: an append past the last cell of a full leaf that
/// is its parent's right-most child (the shape of every ascending-rowid
/// insert) gets a brand-new right sibling holding only the new cell, and the
/// parent gains a divider for the old leaf. No cells move, so the old leaf
/// stays full. Returns `false` (nothing changed) when the shape does not
/// apply or the parent has no room for the divider.
fn balance_quick(wp: &mut WritePager, slot: &LeafSlot, cell: &[u8]) -> Result<bool> {
    let usable = wp.usable_size();
    let Some((parent, true)) = slot.parent else {
        return Ok(false);
    };
    if parent == 1 {
        return Ok(false);
    }
    // Divider: old leaf's page + its largest rowid.
    let (n, max_key) = wp.with_page(slot.page, |d| -> Result<(usize, i64)> {
        let n = cellops::num_cells(d, slot.body);
        if n == 0 {
            return Ok((0, 0));
        }
        let pc = cellops::cell_ptr(d, slot.body, 8, n - 1, usable)?;
        let (_, n1) =
            varint::decode(&d[pc..usable]).ok_or_else(|| Error::Corrupt("bad leaf cell".into()))?;
        let (key, _) = varint::decode_i64(&d[pc + n1..usable])
            .ok_or_else(|| Error::Corrupt("bad leaf rowid".into()))?;
        Ok((n, key))
    })??;
    if n == 0 || slot.idx != n {
        return Ok(false);
    }
    let mut divider = Vec::with_capacity(4 + varint::MAX_LEN);
    divider.extend_from_slice(&slot.page.to_be_bytes());
    let mut vbuf = [0u8; varint::MAX_LEN];
    let vl = varint::encode_i64(max_key, &mut vbuf);
    divider.extend_from_slice(&vbuf[..vl]);
    let pfits = wp.with_page(parent, |d| {
        cellops::fits(d, 0, PageType::InteriorTable, usable, divider.len())
    })??;
    if !pfits {
        return Ok(false);
    }
    let page_size = usable + wp.header().reserved_space as usize;
    let new_page = wp.allocate_page()?;
    let buf = serialize_leaf(
        page_size,
        usable,
        0,
        &[(0, CellBytes::Owned(cell.to_vec()))],
        None,
    )?;
    wp.write_page(new_page, buf)?;
    let d = wp.page_mut(parent)?;
    let pn = cellops::num_cells(d, 0);
    if !cellops::insert_cell(d, 0, PageType::InteriorTable, pn, &divider, usable)? {
        return Err(Error::Corrupt(
            "parent lost room during balance_quick".into(),
        ));
    }
    d[8..12].copy_from_slice(&new_page.to_be_bytes());
    Ok(true)
}

/// SQLite rebalances a page after a delete once more than two thirds of it is
/// free (`balance()`: `nFree > usableSize*2/3`).
pub(crate) fn underfull(free: usize, usable: usize) -> bool {
    free > usable * 2 / 3
}

/// Delete the row with `rowid` from the table b-tree at `root`, if present.
/// Returns whether a row was removed.
///
/// The cell is dropped from its leaf in place (SQLite's `dropCell`) and any
/// overflow pages it used go back to the freelist. If that leaves a non-root
/// leaf more than two-thirds empty, it is rebalanced with its siblings
/// (SQLite's `balance_nonroot`), which merges pages as the tree shrinks, and a
/// root left with a single child absorbs it (`balance_shallower`).
pub fn delete_table(wp: &mut WritePager, root: u32, rowid: i64) -> Result<bool> {
    delete_table_at(wp, root, rowid, None).map(|r| r.is_some())
}

/// [`delete_table`] with the leaf slot of `rowid` already known from a
/// positioned cursor (SQLite's `sqlite3BtreeDelete`: no re-descent). The hint
/// is checked and ignored when it does not hold.
///
/// Returns `None` when no row has that rowid, else `Some(true)` when the
/// cell was dropped from the hinted leaf with no rebalancing (so a cursor
/// there stays valid), `Some(false)` otherwise.
pub fn delete_table_at(
    wp: &mut WritePager,
    root: u32,
    rowid: i64,
    hint: Option<LeafSlot>,
) -> Result<Option<bool>> {
    let usable = wp.usable_size();
    let (slot, hinted) =
        match hint.filter(|h| h.exists && slot_holds(wp, h, rowid).unwrap_or(false)) {
            Some(h) => (h, true),
            None => (seek_table_leaf(wp, root, rowid)?, false),
        };
    if !slot.exists {
        return Ok(None);
    }
    let overflow = wp.with_page(slot.page, |d| -> Result<u32> {
        let pc = cellops::cell_ptr(d, slot.body, 8, slot.idx, usable)?;
        let size = cellops::cell_size(d, pc, PageType::LeafTable, usable)?;
        let (plen, _) =
            varint::decode(&d[pc..usable]).ok_or_else(|| Error::Corrupt("bad cell".into()))?;
        let (_, ov) = payload_split(PageType::LeafTable, usable, plen as usize);
        Ok(if ov {
            u32::from_be_bytes([
                d[pc + size - 4],
                d[pc + size - 3],
                d[pc + size - 2],
                d[pc + size - 1],
            ])
        } else {
            0
        })
    })??;
    let secure = wp.secure_delete();
    let rebalance = {
        let d = wp.page_mut(slot.page)?;
        cellops::drop_cell(d, slot.body, PageType::LeafTable, slot.idx, usable, secure)?;
        slot.page != root
            && (cellops::num_cells(d, slot.body) == 0
                || underfull(
                    cellops::free_space(d, slot.body, PageType::LeafTable, usable)?,
                    usable,
                ))
    };
    free_overflow_chain(wp, overflow)?;
    if rebalance {
        match rebalance_rec(wp, root, rowid, 0)? {
            Up::Fit => {}
            Up::Split(split) => grow_root(wp, root, split)?,
            Up::LeafOverfull(_) => {
                return Err(Error::Corrupt("delete rebalance reached the root".into()));
            }
            Up::Rebuild => rebuild_table(wp, root)?,
        }
        collapse_root(wp, root)?;
    }
    Ok(Some(hinted && !rebalance))
}

/// Rebalance the (already shrunk) leaf on the path to `rowid` with its
/// siblings, propagating any interior split up the path.
fn rebalance_rec(wp: &mut WritePager, page_no: u32, rowid: i64, depth: u32) -> Result<Up> {
    if depth >= 20 {
        return Err(Error::Corrupt("b-tree depth limit exceeded".into()));
    }
    let page = wp.page(page_no)?;
    let body = page.body_offset();
    let bt = BtreePage::parse(page)?;
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;
    match bt.page_type() {
        PageType::LeafTable => Ok(Up::LeafOverfull(read_leaf_cells(&bt, usable)?)),
        PageType::InteriorTable => {
            let n = bt.num_cells();
            let p = interior_child_index(&bt, rowid)?;
            let child = bt.child_pointer(p)?;
            drop(bt);
            let split = match rebalance_rec(wp, child, rowid, depth + 1)? {
                Up::Fit => return Ok(Up::Fit),
                Up::Rebuild => return Ok(Up::Rebuild),
                Up::LeafOverfull(cells) => {
                    let empty = cells.is_empty();
                    return Ok(
                        match balance_leaf_under(wp, page_no, p, cells, depth == 0)? {
                            Some(up) => up,
                            // Too few cells to keep this parent valid: an underfull
                            // leaf may stay, an empty one forces a rebuild.
                            None if empty => Up::Rebuild,
                            None => Up::Fit,
                        },
                    );
                }
                Up::Split(s) => s,
            };
            // A child interior page split (rare): rebuild this page from its
            // full cell list.
            let bt = BtreePage::parse(wp.page(page_no)?)?;
            let mut children: Vec<u32> = Vec::with_capacity(n + 1);
            let mut dividers: Vec<i64> = Vec::with_capacity(n);
            for i in 0..n {
                children.push(bt.child_pointer(i)?);
                dividers.push(bt.table_interior_key(i)?);
            }
            children.push(bt.right_pointer());
            let prefix = page_one_prefix(page_no, &bt);
            drop(bt);
            adopt_split(&mut children, &mut dividers, p, split);
            finish_interior(
                wp, page_no, body, page_size, usable, &children, &dividers, prefix,
            )
        }
        _ => Err(Error::Corrupt("delete from a non-table b-tree".into())),
    }
}

/// The child slot of interior table page `bt` that owns `rowid`: the first
/// cell whose key is `>= rowid`, else `num_cells` (the right-most child).
fn interior_child_index(bt: &BtreePage, rowid: i64) -> Result<usize> {
    let (mut lo, mut hi) = (0usize, bt.num_cells());
    while lo < hi {
        let mid = (lo + hi) / 2;
        let d = match bt.table_key(mid) {
            Some(k) => k,
            None => bt.table_interior_key(mid)?,
        };
        if d < rowid {
            lo = mid + 1;
        } else {
            hi = mid;
        }
    }
    Ok(lo)
}

/// `balance_shallower`: a root interior page left without cells (one child)
/// absorbs that child's content, when it fits (page 1 has 100 fewer bytes).
fn collapse_root(wp: &mut WritePager, root: u32) -> Result<()> {
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;
    loop {
        let page = wp.page(root)?;
        let body = page.body_offset();
        let bt = BtreePage::parse(page)?;
        if bt.page_type() != PageType::InteriorTable || bt.num_cells() != 0 {
            return Ok(());
        }
        let prefix = page_one_prefix(root, &bt);
        let child = bt.right_pointer();
        let cbt = BtreePage::parse(wp.page(child)?)?;
        let buf = match cbt.page_type() {
            PageType::LeafTable => {
                let cells = read_leaf_cells(&cbt, usable)?;
                if !leaf_fits(&cells, body, usable) {
                    return Ok(());
                }
                serialize_leaf(page_size, usable, body, &cells, prefix.as_deref())?
            }
            PageType::InteriorTable => {
                let n = cbt.num_cells();
                let mut cells = Vec::with_capacity(n);
                for i in 0..n {
                    cells.push((cbt.child_pointer(i)?, cbt.table_interior_key(i)?));
                }
                if !interior_fits(&cells, body, usable) {
                    return Ok(());
                }
                serialize_interior(
                    page_size,
                    usable,
                    body,
                    &cells,
                    cbt.right_pointer(),
                    prefix.as_deref(),
                )?
            }
            _ => return Err(Error::Corrupt("table root over a non-table page".into())),
        };
        drop(cbt);
        wp.write_page(root, buf)?;
        wp.free_page(child)?;
    }
}

/// Last-resort repair: rebuild the table b-tree at `root` compactly from its
/// current rows (root page number kept).
fn rebuild_table(wp: &mut WritePager, root: u32) -> Result<()> {
    let mut rows: Vec<(i64, Vec<u8>)> = Vec::new();
    {
        let mut cur = super::TableCursor::new(wp, root);
        let mut ok = cur.first()?;
        while ok {
            rows.push((cur.rowid()?, cur.payload()?));
            ok = cur.next()?;
        }
    }
    // `payload()` reassembles overflow content; drop the old chains with the
    // tree and let the inserts write fresh ones.
    clear_table(wp, root)?;
    for (rowid, payload) in &rows {
        insert_table(wp, root, *rowid, payload)?;
    }
    Ok(())
}

/// Empty a table b-tree while keeping its root page number stable: free every
/// descendant page (and overflow chain) and reset the root to an empty leaf.
/// Used to compact a table in place after deletes leave empty/underfull pages,
/// without having to rewrite the table's `rootpage` in `sqlite_schema`.
pub fn clear_table(wp: &mut WritePager, root: u32) -> Result<()> {
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;
    let bt = BtreePage::parse(wp.page(root)?)?;
    let body = if root == 1 {
        crate::format::header::HEADER_LEN
    } else {
        0
    };
    let prefix = page_one_prefix(root, &bt);
    match bt.page_type() {
        PageType::LeafTable => {
            for i in 0..bt.num_cells() {
                free_overflow_chain(wp, bt.table_leaf_cell(i, usable)?.payload.overflow)?;
            }
        }
        PageType::InteriorTable => {
            let n = bt.num_cells();
            for i in 0..n {
                super::free_tree(wp, bt.child_pointer(i)?)?;
            }
            super::free_tree(wp, bt.right_pointer())?;
        }
        _ => return Err(Error::Corrupt("clear of a non-table b-tree".into())),
    }
    let empty = serialize_leaf(page_size, usable, body, &[], prefix.as_deref())?;
    wp.write_page(root, empty)?;
    Ok(())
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

/// Return an overflow-page chain (starting at `first`, 0 = none) to the freelist.
fn free_overflow_chain(wp: &mut WritePager, mut first: u32) -> Result<()> {
    while first != 0 {
        let next = wp.with_page(first, |p| {
            p.get(..4)
                .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
        })?;
        let next = next.ok_or_else(|| Error::Corrupt("short overflow page".into()))?;
        wp.free_page(first)?;
        first = next;
    }
    Ok(())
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

/// What a level of the recursion reports to its caller.
enum Up {
    /// The page absorbed the insert (and was written); nothing to do above.
    Fit,
    /// A leaf overflowed. The full, still-sorted cell list is handed up so the
    /// parent can rebalance this leaf together with its siblings (SQLite's
    /// `balance_nonroot`); the overflowing leaf has **not** been written.
    LeafOverfull(Vec<LeafCell>),
    /// An interior page split (rare, deep trees) and bubbled a separator up.
    Split(Split),
    /// A delete left an empty leaf that could not be rebalanced locally; the
    /// whole tree must be rebuilt (rare fallback).
    Rebuild,
}

fn insert_rec(
    wp: &mut WritePager,
    page_no: u32,
    rowid: i64,
    cell: Vec<u8>,
    depth: u32,
) -> Result<Up> {
    // SQLite caps cursor descent at BTCURSOR_MAX_DEPTH (20) and reports
    // SQLITE_CORRUPT beyond it (`moveToChild`); a deeper "tree" here means a
    // page cycle, which must surface as an error, not unbounded recursion.
    if depth >= 20 {
        return Err(Error::Corrupt("b-tree depth limit exceeded".into()));
    }
    let page = wp.page(page_no)?;
    let body = page.body_offset();
    let bt = BtreePage::parse(page)?;
    let usable = wp.usable_size();
    let page_size = wp.usable_size() + wp.header().reserved_space as usize;

    match bt.page_type() {
        PageType::LeafTable => {
            let mut cells = read_leaf_cells(&bt, usable)?;
            match cells.binary_search_by(|(r, _)| r.cmp(&rowid)) {
                Ok(pos) => cells[pos] = (rowid, cell.into()), // replace existing rowid
                Err(pos) => cells.insert(pos, (rowid, cell.into())),
            }
            if leaf_fits(&cells, body, usable) {
                let header_prefix = page_one_prefix(page_no, &bt);
                let buf =
                    serialize_leaf(page_size, usable, body, &cells, header_prefix.as_deref())?;
                wp.write_page(page_no, buf)?;
                Ok(Up::Fit)
            } else {
                // Hand the overflow up: the parent pools this leaf with its
                // siblings and redistributes so the tree stays compact.
                Ok(Up::LeafOverfull(cells))
            }
        }
        PageType::InteriorTable => {
            let n = bt.num_cells();
            // Descend at the first divider whose key >= rowid, else the right
            // child (binary search; the page is only materialized when the
            // child reports a change).
            let p = interior_child_index(&bt, rowid)?;
            let child = bt.child_pointer(p)?;
            drop(bt);
            let up = match insert_rec(wp, child, rowid, cell, depth + 1)? {
                Up::Fit => return Ok(Up::Fit), // this page is unchanged
                Up::LeafOverfull(child_cells) => {
                    return Ok(balance_leaf_under(wp, page_no, p, child_cells, depth == 0)?
                        .unwrap_or(Up::Fit));
                }
                up => up,
            };
            let bt = BtreePage::parse(wp.page(page_no)?)?;
            let mut children: Vec<u32> = Vec::with_capacity(n + 1);
            let mut dividers: Vec<i64> = Vec::with_capacity(n);
            for i in 0..n {
                children.push(bt.child_pointer(i)?);
                dividers.push(bt.table_interior_key(i)?);
            }
            children.push(bt.right_pointer());
            let prefix = page_one_prefix(page_no, &bt);
            drop(bt);

            match up {
                Up::Fit | Up::LeafOverfull(_) => return Ok(Up::Fit),
                Up::Split(s) => adopt_split(&mut children, &mut dividers, p, s),
                Up::Rebuild => return Ok(Up::Rebuild),
            }

            finish_interior(
                wp, page_no, body, page_size, usable, &children, &dividers, prefix,
            )
        }
        _ => Err(Error::Corrupt("insert into a non-table b-tree".into())),
    }
}

/// Adopt an interior-child split into the parent's `children`/`dividers` lists.
/// The reused child keeps its slot but gets a new upper separator (`first_key`);
/// each fresh sibling is spliced in after it with its own separator.
fn adopt_split(children: &mut Vec<u32>, dividers: &mut Vec<i64>, p: usize, s: Split) {
    let mut sibs = s.siblings;
    if p < dividers.len() {
        // Descended into a non-right child: replace divider[p] with the reused
        // child's new separator, then the new siblings' separators, then the old
        // separator (which bounds the last new sibling).
        let old_div = dividers[p];
        let mut new_divs = Vec::with_capacity(sibs.len() + 1);
        new_divs.push(s.first_key);
        for (k, _) in &sibs[..sibs.len() - 1] {
            new_divs.push(*k);
        }
        new_divs.push(old_div);
        let new_children: Vec<u32> = sibs.iter().map(|(_, pg)| *pg).collect();
        children.splice(p + 1..p + 1, new_children);
        dividers.splice(p..p + 1, new_divs);
    } else {
        // Descended into the right-most child: it keeps its page (now a normal
        // cell with separator `first_key`); the last new sibling becomes the new
        // right-most pointer.
        let last = sibs.pop().expect("split always has a sibling");
        dividers.push(s.first_key);
        for (k, _) in &sibs {
            dividers.push(*k);
        }
        for (_, pg) in &sibs {
            children.push(*pg);
        }
        children.push(last.1);
    }
}

/// Rebuild an interior page from its `children`/`dividers` lists, writing it back
/// if it fits, else performing the (rare) greedy multi-way interior split and
/// bubbling a [`Split`] up.
#[allow(clippy::too_many_arguments)]
fn finish_interior(
    wp: &mut WritePager,
    page_no: u32,
    body: usize,
    page_size: usize,
    usable: usize,
    children: &[u32],
    dividers: &[i64],
    prefix: Option<Vec<u8>>,
) -> Result<Up> {
    let mut cells: Vec<(u32, i64)> = Vec::with_capacity(dividers.len());
    for i in 0..dividers.len() {
        cells.push((children[i], dividers[i]));
    }
    let right = *children.last().expect("interior always has a right child");

    if interior_fits(&cells, body, usable) {
        let buf = serialize_interior(page_size, usable, body, &cells, right, prefix.as_deref())?;
        wp.write_page(page_no, buf)?;
        return Ok(Up::Fit);
    }
    // Robust multi-way interior split (interiors overflow only in deep trees).
    let (parts, seps) = pack_interior(&cells, right, body, usable);
    if parts.len() == 1 {
        let (pc, pr) = &parts[0];
        let buf = serialize_interior(page_size, usable, body, pc, *pr, prefix.as_deref())?;
        wp.write_page(page_no, buf)?;
        return Ok(Up::Fit);
    }
    let first_key = seps[0];
    let (p0c, p0r) = &parts[0];
    let left_buf = serialize_interior(page_size, usable, body, p0c, *p0r, prefix.as_deref())?;
    wp.write_page(page_no, left_buf)?;
    let mut siblings = Vec::with_capacity(parts.len() - 1);
    for k in 1..parts.len() {
        let (pc, pr) = &parts[k];
        let pg = wp.allocate_page()?;
        let buf = serialize_interior(page_size, usable, 0, pc, *pr, None)?;
        wp.write_page(pg, buf)?;
        let key = if k < seps.len() { seps[k] } else { i64::MAX };
        siblings.push((key, pg));
    }
    Ok(Up::Split(Split {
        first_key,
        siblings,
    }))
}

/// Rebalance an overflowing (or, after a delete, underfull) leaf — child `p`
/// of interior page `page_no`, whose cells are `child_cells` — together with
/// up to two of its siblings under the same parent. This is the table-b-tree
/// specialization of SQLite's `balance_nonroot`: because a table leaf is a
/// leaf-data node, divider keys are regenerated (largest rowid of each new
/// page) rather than pooled. As in SQLite, the parent is edited in place —
/// the window's old dividers are dropped (`dropCell`) and the new ones
/// inserted (`insertCell`) — instead of being rebuilt; only when the new
/// dividers do not fit is the parent re-packed (and split) from its full cell
/// list. Returns `None`, having changed nothing, when the pool has too few
/// cells to keep the parent valid.
fn balance_leaf_under(
    wp: &mut WritePager,
    page_no: u32,
    p: usize,
    child_cells: Vec<LeafCell>,
    parent_is_root: bool,
) -> Result<Option<Up>> {
    let usable = wp.usable_size();
    let page = wp.page(page_no)?;
    let body = page.body_offset();
    let bt = BtreePage::parse(page)?;
    let n = bt.num_cells();
    let (w0, n_old) = super::balance::sibling_window(p, n + 1);
    let mut old_pages: Vec<u32> = Vec::with_capacity(n_old);
    for i in w0..w0 + n_old {
        old_pages.push(if i < n {
            bt.child_pointer(i)?
        } else {
            bt.right_pointer()
        });
    }
    drop(bt);

    // Pool every window sibling's cells in order. Table leaves are leaf-data, so
    // the parent dividers are not pooled — they are redundant rowid separators.
    let mut pooled: Vec<LeafCell> = Vec::new();
    let mut cnt_old: Vec<usize> = Vec::with_capacity(n_old);
    let mut child_cells = Some(child_cells);
    for (offset, &pg) in old_pages.iter().enumerate() {
        if w0 + offset == p {
            pooled.extend(child_cells.take().into_iter().flatten());
        } else {
            let bt = BtreePage::parse(wp.page(pg)?)?;
            pooled.extend(read_leaf_cells(&bt, usable)?);
        }
        cnt_old.push(pooled.len());
    }

    // A non-root parent must keep at least one divider (SQLite never leaves a
    // non-root interior page empty), so when the window spans all of its
    // children the pool must stay split across at least two pages.
    let min_pages = if !parent_is_root && n_old == n + 1 {
        2
    } else {
        1
    };
    let Some((pages, new_dividers)) =
        balance_leaf_pooled(wp, &old_pages, &pooled, &cnt_old, min_pages)?
    else {
        return Ok(None);
    };
    drop(pooled);

    if splice_table_parent(wp, page_no, body, w0, n_old, &pages, &new_dividers)? {
        return Ok(Some(Up::Fit));
    }

    // The new dividers overflow the parent: rebuild it from its full cell
    // list (splitting it when needed).
    let page_size = usable + wp.header().reserved_space as usize;
    let bt = BtreePage::parse(wp.page(page_no)?)?;
    let mut children: Vec<u32> = Vec::with_capacity(n + 1);
    let mut dividers: Vec<i64> = Vec::with_capacity(n);
    for i in 0..n {
        children.push(bt.child_pointer(i)?);
        dividers.push(bt.table_interior_key(i)?);
    }
    children.push(bt.right_pointer());
    let prefix = page_one_prefix(page_no, &bt);
    drop(bt);
    children.splice(w0..w0 + n_old, pages);
    dividers.splice(w0..w0 + n_old - 1, new_dividers);
    finish_interior(
        wp, page_no, body, page_size, usable, &children, &dividers, prefix,
    )
    .map(Some)
}

/// Replace the `n_old` window children `[w0, w0 + n_old)` of interior table
/// page `page_no` (and the `n_old - 1` dividers between them) by `pages` and
/// `dividers`, editing the page in place (`dropCell` / `insertCell`, as
/// `balance_nonroot` updates the parent). Returns `false`, having changed
/// nothing, when the new dividers do not fit.
fn splice_table_parent(
    wp: &mut WritePager,
    page_no: u32,
    body: usize,
    w0: usize,
    n_old: usize,
    pages: &[u32],
    dividers: &[i64],
) -> Result<bool> {
    let usable = wp.usable_size();
    let kind = PageType::InteriorTable;
    let (free, dropped) = wp.with_page(page_no, |d| -> Result<(usize, usize)> {
        let free = cellops::free_space(d, body, kind, usable)?;
        let mut dropped = 0;
        for i in w0..w0 + n_old - 1 {
            let pc = cellops::cell_ptr(d, body, 12, i, usable)?;
            dropped += cellops::cell_size(d, pc, kind, usable)? + 2;
        }
        Ok((free, dropped))
    })??;
    let need: usize = dividers
        .iter()
        .map(|k| interior_cell_len(*k).max(4) + 2)
        .sum();
    if free + dropped < need {
        return Ok(false);
    }
    let secure = wp.secure_delete();
    let d = wp.page_mut(page_no)?;
    for _ in 1..n_old {
        cellops::drop_cell(d, body, kind, w0, usable, secure)?;
    }
    let mut cell = [0u8; 4 + varint::MAX_LEN];
    for (j, (pg, key)) in pages.iter().zip(dividers).enumerate() {
        cell[..4].copy_from_slice(&pg.to_be_bytes());
        let l = varint::encode_i64(*key, &mut cell[4..]);
        if !cellops::insert_cell(d, body, kind, w0 + j, &cell[..4 + l], usable)? {
            return Err(Error::Corrupt("parent lost room during balance".into()));
        }
    }
    // The child pointer after the new dividers: the left child of the cell
    // that followed the window, or the right-most pointer.
    let last = pages.last().copied().ok_or_else(short_page)?;
    let slot = w0 + pages.len() - 1;
    if slot < cellops::num_cells(d, body) {
        let pc = cellops::cell_ptr(d, body, 12, slot, usable)?;
        d[pc..pc + 4].copy_from_slice(&last.to_be_bytes());
    } else {
        d[body + 8..body + 12].copy_from_slice(&last.to_be_bytes());
    }
    Ok(true)
}

/// Redistribute a pool of table-leaf cells across the right number of pages,
/// reusing `old_pages` (freeing any surplus, allocating any shortfall) and
/// assigning slices to page numbers in ascending order (matching SQLite's
/// rekey-to-ascending step). Returns the new page numbers left-to-right and the
/// `n_new - 1` divider rowids between them (the largest rowid of each page but
/// the last).
fn balance_leaf_pooled(
    wp: &mut WritePager,
    old_pages: &[u32],
    pooled: &[LeafCell],
    cnt_old: &[usize],
    min_pages: usize,
) -> Result<Option<(Vec<u32>, Vec<i64>)>> {
    // Every new page must hold at least one cell (an empty non-root leaf is
    // unreadable to SQLite); refuse, changing nothing, if the pool is too small.
    if pooled.len() < min_pages.max(1) {
        return Ok(None);
    }
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;
    let sz: Vec<usize> = pooled.iter().map(|(_, c)| c.len()).collect();
    let mut cnt_new = super::balance::distribute(&sz, cnt_old, true, true, usable);
    if cnt_new.len() < min_pages {
        cnt_new = alloc::vec![pooled.len() / 2, pooled.len()];
    }
    let n_new = cnt_new.len();
    let n_old = old_pages.len();

    // Reuse old pages where possible, allocate the rest, free the surplus, then
    // assign slices to page numbers in ascending order.
    let mut kept: Vec<u32> = old_pages.iter().take(n_new).copied().collect();
    for _ in n_old..n_new {
        kept.push(wp.allocate_page()?);
    }
    for &pg in &old_pages[n_new.min(n_old)..] {
        wp.free_page(pg)?;
    }
    kept.sort_unstable();

    let mut dividers = Vec::with_capacity(n_new.saturating_sub(1));
    let mut start = 0usize;
    for (i, &end) in cnt_new.iter().enumerate() {
        let slice = &pooled[start..end];
        let buf = serialize_leaf(page_size, usable, 0, slice, None)?;
        wp.write_page(kept[i], buf)?;
        if i < n_new - 1 {
            dividers.push(slice.last().expect("non-empty new page").0);
        }
        start = end;
    }
    Ok(Some((kept, dividers)))
}

/// The root leaf overflowed: deepen the tree by one level (SQLite's
/// `balance_deeper`) and redistribute the root's cells across fresh child leaves,
/// keeping the root's page number (and, for page 1, its database header) stable.
fn deepen_leaf_root(wp: &mut WritePager, root: u32, cells: Vec<LeafCell>) -> Result<()> {
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;
    let bt = BtreePage::parse(wp.page(root)?)?;
    let body = if root == 1 {
        crate::format::header::HEADER_LEN
    } else {
        0
    };
    let prefix = page_one_prefix(root, &bt);
    drop(bt);

    // A single "old page" holds all the root's cells; balancing splits it into
    // the necessary leaves. Allocate it as the reuse slot (matching balance_deeper
    // allocating the child, then balance_nonroot reusing it).
    let child0 = wp.allocate_page()?;
    let cnt_old = vec![cells.len()];
    let (pages, dividers) = balance_leaf_pooled(wp, &[child0], &cells, &cnt_old, 1)?
        .ok_or_else(|| Error::Corrupt("deepen of an empty root".into()))?;

    // The root becomes an interior node over the new leaves.
    let mut icells: Vec<(u32, i64)> = Vec::with_capacity(dividers.len());
    for (i, d) in dividers.iter().enumerate() {
        icells.push((pages[i], *d));
    }
    let right = *pages.last().expect("deepen always yields >= 2 leaves");
    let buf = serialize_interior(page_size, usable, body, &icells, right, prefix.as_deref())?;
    wp.write_page(root, buf)?;
    Ok(())
}

/// Grow a new root after the old root split, keeping the root page number stable
/// (relocate the old root's content to a fresh page, make the root an interior
/// node with two children).
fn grow_root(wp: &mut WritePager, root: u32, split: Split) -> Result<()> {
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;

    let old = wp.page(root)?;
    let body = old.body_offset();
    let bt = BtreePage::parse(old)?;
    let header_prefix = page_one_prefix(root, &bt);

    // Move the old root's (reused-page) content to a new page at body offset 0.
    let new_left = wp.allocate_page()?;
    let relocated = reserialize(wp, &bt, usable, page_size)?;
    wp.write_page(new_left, relocated)?;

    // The root becomes an interior node whose children are the relocated old-root
    // content plus every sibling produced by the split: [(new_left, first_key),
    // (sib_1, key_1), …] with the last sibling as the right-most pointer.
    let mut cells: Vec<(u32, i64)> = Vec::with_capacity(split.siblings.len());
    cells.push((new_left, split.first_key));
    let mut sibs = split.siblings;
    let last = sibs.pop().expect("split always has a sibling");
    for (k, pg) in sibs {
        cells.push((pg, k));
    }
    let buf = serialize_interior(
        page_size,
        usable,
        body,
        &cells,
        last.1,
        header_prefix.as_deref(),
    )?;
    wp.write_page(root, buf)?;
    Ok(())
}

/// Re-serialize a page's cells at body offset 0 (used when relocating a root,
/// which may be page 1 with a 100-byte prefix that the new page must not keep).
fn reserialize(
    wp: &WritePager,
    bt: &BtreePage,
    usable: usize,
    page_size: usize,
) -> Result<Vec<u8>> {
    match bt.page_type() {
        PageType::LeafTable => {
            let cells = read_leaf_cells(bt, usable)?;
            serialize_leaf(page_size, usable, 0, &cells, None)
        }
        PageType::InteriorTable => {
            let n = bt.num_cells();
            let mut cells = Vec::with_capacity(n);
            for i in 0..n {
                cells.push((bt.child_pointer(i)?, bt.table_interior_key(i)?));
            }
            serialize_interior(page_size, usable, 0, &cells, bt.right_pointer(), None)
        }
        _ => {
            let _ = wp;
            Err(Error::Corrupt("relocate of non-table page".into()))
        }
    }
}

fn read_leaf_cells(bt: &BtreePage, usable: usize) -> Result<Vec<LeafCell>> {
    if bt.page_type() != PageType::LeafTable {
        return Err(Error::Corrupt(
            "raw table-leaf cell on non-table-leaf page".into(),
        ));
    }
    let n = bt.num_cells();
    let data = bt.data_rc();
    let d: &[u8] = data;
    let ptrs = bt.body_offset() + 8;
    if ptrs + 2 * n > d.len() {
        return Err(Error::Corrupt("cell pointer past end of page".into()));
    }
    let mut cells = Vec::with_capacity(n);
    for i in 0..n {
        // One pass per cell: its offset, payload length, and rowid (the
        // layout is varint payload length, varint rowid, local payload,
        // optional 4-byte overflow pointer).
        let off = usize::from(u16::from_be_bytes([d[ptrs + 2 * i], d[ptrs + 2 * i + 1]]));
        if off >= d.len() {
            return Err(Error::Corrupt("cell offset past end of page".into()));
        }
        let (plen, n1) = varint::decode(&d[off..])
            .ok_or_else(|| Error::Corrupt("truncated leaf payload length".into()))?;
        let (rowid, n2) = varint::decode_i64(&d[off + n1..])
            .ok_or_else(|| Error::Corrupt("truncated leaf rowid".into()))?;
        let (local_len, has_overflow) = payload_split(PageType::LeafTable, usable, plen as usize);
        let len = n1 + n2 + local_len + if has_overflow { 4 } else { 0 };
        if off + len > d.len() {
            return Err(Error::Corrupt("leaf cell extends past page".into()));
        }
        cells.push((
            rowid,
            CellBytes::Page {
                data: alloc::rc::Rc::clone(data),
                start: off,
                len,
            },
        ));
    }
    Ok(cells)
}

/// For page 1, return its first 100 bytes so a rewrite preserves the database
/// header region (commit later re-stamps it). For other pages, `None`.
pub(crate) fn page_one_prefix(page_no: u32, bt: &BtreePage) -> Option<Vec<u8>> {
    if page_no == 1 {
        Some(bt.data()[..crate::format::header::HEADER_LEN].to_vec())
    } else {
        None
    }
}

fn leaf_fits(cells: &[LeafCell], body: usize, usable: usize) -> bool {
    let used: usize = cells.iter().map(|(_, c)| c.len() + 2).sum();
    used <= usable - body - 8
}

fn interior_fits(cells: &[(u32, i64)], body: usize, usable: usize) -> bool {
    let used: usize = cells.iter().map(|(_, k)| interior_cell_len(*k) + 2).sum();
    used <= usable - body - 12
}

fn interior_cell_len(key: i64) -> usize {
    4 + varint::len(key as u64)
}

/// Greedily partition an over-full interior page's children into as many parts as
/// are needed for each part to individually fit. Children are the cells' left
/// pointers plus the page's right pointer. Between two adjacent parts one cell's
/// key is *promoted* (returned in the second tuple element) and its child becomes
/// the left part's right pointer. Returns `(parts, separators)` where each part is
/// `(on-page cells, right pointer)` and `separators.len() == parts.len() - 1`.
/// Part 0 is sized against `body0`; later parts against a body-0 page.
fn pack_interior(
    cells: &[InteriorCell],
    right: u32,
    body0: usize,
    usable: usize,
) -> (Vec<InteriorPart>, Vec<i64>) {
    let n = cells.len();
    // child(j): the j-th child pointer (j == n is the page's right pointer).
    let child = |j: usize| -> u32 { if j < n { cells[j].0 } else { right } };
    let mut parts: Vec<InteriorPart> = Vec::new();
    let mut seps: Vec<i64> = Vec::new();
    let mut i = 0usize; // first child index of the current group
    loop {
        let body = if parts.is_empty() { body0 } else { 0 };
        // `interior_fits` bound: sum(cell_len + 2) <= usable - body - 12.
        let cap = usable.saturating_sub(body + 12);
        let mut used = 0usize;
        let mut b = i;
        while b < n {
            let need = interior_cell_len(cells[b].1) + 2;
            if b == i || used + need <= cap {
                used += need;
                b += 1;
            } else {
                break;
            }
        }
        if b >= n {
            // Last part: on-page cells cells[i..n], right pointer = page's `right`.
            parts.push((cells[i..n].to_vec(), right));
            break;
        }
        // Not the last part: promote cells[b] as the separator; cells[b]'s child
        // becomes this part's right pointer. Guard against leaving the final part
        // with no on-page cells by backing off one cell (unreachable for real
        // page sizes, where a group holds hundreds of tiny interior cells).
        let mut bb = b;
        if bb == n - 1 && bb > i + 1 {
            bb -= 1;
        }
        parts.push((cells[i..bb].to_vec(), child(bb)));
        seps.push(cells[bb].1);
        i = bb + 1;
    }
    (parts, seps)
}

fn serialize_leaf(
    page_size: usize,
    usable: usize,
    body: usize,
    cells: &[LeafCell],
    header_prefix: Option<&[u8]>,
) -> Result<Vec<u8>> {
    // The on-disk buffer is the full `page_size`; cell content is laid out only in
    // the `usable = page_size - reserved` region so the reserved bytes at the page
    // end stay zero (SQLite rejects any cell that extends into the reserved area).
    let mut buf = vec![0u8; page_size];
    if let Some(h) = header_prefix {
        buf[..h.len()].copy_from_slice(h);
    }
    let ptr_base = body + 8;
    // The cell-pointer array grows up from `ptr_base`; cell content is packed down
    // from the top of the usable area. They must not meet — otherwise a content
    // byte would land in the pointer array (or the pointer offsets would point past
    // the usable end). The caller (`leaf_fits`/`balance`) guarantees a fitting list,
    // but check defensively so an invariant violation surfaces as `Corrupt`, never a
    // panic.
    let ptr_end = ptr_base + 2 * cells.len();
    let mut content = usable;
    for (i, (_, cell)) in cells.iter().enumerate() {
        if content < cell.len() || content - cell.len() < ptr_end {
            return Err(Error::Corrupt(
                "leaf page overflow while serializing".into(),
            ));
        }
        content -= cell.len();
        buf[content..content + cell.len()].copy_from_slice(cell);
        let p = ptr_base + 2 * i;
        buf[p] = (content >> 8) as u8;
        buf[p + 1] = content as u8;
    }
    buf[body] = 0x0d;
    write_u16(&mut buf, body + 3, cells.len() as u16);
    write_cell_content_start(&mut buf, body + 5, content, page_size);
    Ok(buf)
}

fn serialize_interior(
    page_size: usize,
    usable: usize,
    body: usize,
    cells: &[(u32, i64)],
    right: u32,
    header_prefix: Option<&[u8]>,
) -> Result<Vec<u8>> {
    // Buffer is the full `page_size`; content lays out only within `usable` so the
    // reserved bytes at the page end stay zero.
    let mut buf = vec![0u8; page_size];
    if let Some(h) = header_prefix {
        buf[..h.len()].copy_from_slice(h);
    }
    let ptr_base = body + 12;
    let ptr_end = ptr_base + 2 * cells.len();
    let mut content = usable;
    for (i, (child, key)) in cells.iter().enumerate() {
        let mut cell = Vec::with_capacity(interior_cell_len(*key));
        cell.extend_from_slice(&child.to_be_bytes());
        let mut vbuf = [0u8; varint::MAX_LEN];
        let n = varint::encode_i64(*key, &mut vbuf);
        cell.extend_from_slice(&vbuf[..n]);

        if content < cell.len() || content - cell.len() < ptr_end {
            return Err(Error::Corrupt(
                "interior page overflow while serializing".into(),
            ));
        }
        content -= cell.len();
        buf[content..content + cell.len()].copy_from_slice(&cell);
        let p = ptr_base + 2 * i;
        buf[p] = (content >> 8) as u8;
        buf[p + 1] = content as u8;
    }
    buf[body] = 0x05;
    write_u16(&mut buf, body + 3, cells.len() as u16);
    write_cell_content_start(&mut buf, body + 5, content, page_size);
    buf[body + 8..body + 12].copy_from_slice(&right.to_be_bytes());
    Ok(buf)
}

fn write_u16(buf: &mut [u8], at: usize, v: u16) {
    buf[at] = (v >> 8) as u8;
    buf[at + 1] = v as u8;
}

fn write_cell_content_start(buf: &mut [u8], at: usize, content: usize, page_size: usize) {
    // A full page (content == page_size) with no cells stores the sentinel for
    // 65536, else the value; 65536 itself is stored as 0.
    let v = if content >= 65536 { 0 } else { content as u16 };
    write_u16(buf, at, v);
    let _ = page_size;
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
        // Allocate an empty leaf page to serve as a table root.
        let usable = wp.usable_size();
        let page_size = usable + wp.header().reserved_space as usize;
        let root = wp.allocate_page().unwrap();
        let buf = serialize_leaf(page_size, usable, 0, &[], None).unwrap();
        wp.write_page(root, buf).unwrap();
        root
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
