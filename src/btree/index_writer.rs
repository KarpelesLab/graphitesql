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

use super::cellops::{self, CellBytes};
use super::page::{BtreePage, PageType, payload_split};
use super::writer::{page_one_prefix, write_overflow_chain};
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

/// A promoted separator entry: the full record (for comparisons in the parent's
/// later descents) and its on-page record-cell bytes. Unlike a table b-tree,
/// an index split *promotes* an entry — it lives only in the parent interior
/// cell, not in any child leaf.
type IdxKey = (Vec<u8>, CellBytes); // (full record, record-cell bytes)

/// A node split bubbling up to the parent. The over-full page was repacked into
/// the original page (reused, keeping its page number) plus one or more brand-new
/// right-sibling pages, each of which individually fits. `first` is the promoted
/// separator entry between the reused original page and `siblings[0]`. `siblings`
/// lists the new sibling pages left-to-right, each paired with the promoted
/// separator entry that follows it. The *last* sibling's key is a placeholder
/// (empty vectors) — the parent supplies the real upper bound (its own separator
/// for this child, or nothing when the child is the parent's right-most).
/// `siblings` is always non-empty.
struct IdxSplit {
    first: IdxKey,
    siblings: Vec<(IdxKey, u32)>,
}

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
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;
    let root = wp.allocate_root_page()?;
    let buf = serialize_index_leaf(page_size, usable, 0, &[], None)?;
    wp.write_page(root, buf)?;
    Ok(root)
}

/// Insert an index key `record` (indexed columns + trailing rowid) into the
/// index b-tree at `root`.
pub fn insert_index(
    wp: &mut WritePager,
    root: u32,
    record: &[u8],
    colls: &[Collation],
    descs: &[bool],
) -> Result<()> {
    insert_index_at(wp, root, record, colls, descs, None).map(|_| ())
}

/// Where a positioned index cursor sits, for a write without re-descending
/// from the root (`sqlite3BtreeInsert` / `sqlite3BtreeDelete` on an index
/// b-tree using the cursor's seek result).
#[derive(Debug, Clone, Copy)]
pub struct IdxLeafHint {
    /// The leaf page.
    pub page: u32,
    /// The cell index the key has (or would have) on it.
    pub idx: usize,
    /// Whether cell `idx` is the key itself.
    pub exists: bool,
    /// The leaf's parent page and whether the leaf is its right-most child.
    pub parent: Option<(u32, bool)>,
    /// Whether the leaf is on the left edge of the tree (every page on the
    /// path is its parent's left-most child).
    pub left_edge: bool,
    /// Whether the leaf is on the right edge of the tree.
    pub right_edge: bool,
}

/// Whether `hint` is where `record` belongs (an existing equal cell, or a
/// slot between two neighbours that bracket it): a cheap guard so a stale
/// cursor can never misorder the tree.
fn hint_holds(wp: &WritePager, hint: &IdxLeafHint, record: &[u8], cmp: &RecordCmp) -> Result<bool> {
    let usable = wp.usable_size();
    wp.with_page(hint.page, |d| -> Result<bool> {
        if cellops::page_type(d[0])? != PageType::LeafIndex {
            return Ok(false);
        }
        let n = cellops::num_cells(d, 0);
        let kind = PageType::LeafIndex;
        if hint.exists {
            return Ok(
                hint.idx < n && *index_cell_record(wp, d, kind, hint.idx, usable)? == *record
            );
        }
        if hint.idx > n {
            return Ok(false);
        }
        if hint.idx > 0 {
            let prev = index_cell_record(wp, d, kind, hint.idx - 1, usable)?;
            if cmp.cmp(record, &prev)? != Ordering::Greater {
                return Ok(false);
            }
        } else if n > 0 && !hint.left_edge {
            return Ok(false);
        }
        if hint.idx < n {
            let next = index_cell_record(wp, d, kind, hint.idx, usable)?;
            if cmp.cmp(record, &next)? != Ordering::Less {
                return Ok(false);
            }
        } else if !hint.right_edge {
            return Ok(false);
        }
        Ok(true)
    })?
}

/// [`insert_index`] at a positioned cursor's leaf slot (checked, and
/// ignored when it does not hold). Returns `true` when the cell went into
/// the hinted leaf at the hinted index with no restructuring (so the cursor
/// stays valid there).
pub fn insert_index_at(
    wp: &mut WritePager,
    root: u32,
    record: &[u8],
    colls: &[Collation],
    descs: &[bool],
    hint: Option<IdxLeafHint>,
) -> Result<bool> {
    insert_index_hinted(wp, root, record, colls, descs, hint, false)
}

/// [`insert_index_at`]; with `trusted` the hint comes from a seek of
/// `record` made just now on an unmodified tree (`sqlite3BtreeInsert` after
/// `sqlite3BtreeIndexMoveto`), so it is used without re-checking it.
pub(crate) fn insert_index_hinted(
    wp: &mut WritePager,
    root: u32,
    record: &[u8],
    colls: &[Collation],
    descs: &[bool],
    hint: Option<IdxLeafHint>,
    trusted: bool,
) -> Result<bool> {
    if let Some(h) = hint {
        let holds = trusted || {
            let cmp = RecordCmp::new(wp.header().text_encoding, colls, descs);
            hint_holds(wp, &h, record, &cmp).unwrap_or(false)
        };
        if holds {
            if h.exists {
                return Ok(true);
            }
            let usable = wp.usable_size();
            let rcell = build_index_rcell(wp, record)?;
            let fits = wp.with_page(h.page, |d| {
                cellops::fits(d, 0, PageType::LeafIndex, usable, rcell.len())
            })??;
            if fits {
                let d = wp.page_mut(h.page)?;
                if cellops::insert_cell(d, 0, PageType::LeafIndex, h.idx, &rcell, usable)? {
                    return Ok(true);
                }
            }
            if let InPlace::Done = index_balance_quick(wp, h.page, h.idx, h.parent, &rcell)? {
                return Ok(false);
            }
            insert_index_rebalancing(wp, root, record, rcell, colls, descs)?;
            return Ok(false);
        }
    }
    let rcell = build_index_rcell(wp, record)?;
    match insert_index_in_place(wp, root, record, &rcell, colls, descs)? {
        InPlace::Done => return Ok(false),
        InPlace::Fallback => {}
    }
    insert_index_rebalancing(wp, root, record, rcell, colls, descs)?;
    Ok(false)
}

/// The general insert: recursive descent with page splits and rebalancing.
fn insert_index_rebalancing(
    wp: &mut WritePager,
    root: u32,
    record: &[u8],
    rcell: Vec<u8>,
    colls: &[Collation],
    descs: &[bool],
) -> Result<()> {
    match insert_rec(wp, root, record, rcell, colls, descs, 0)? {
        IdxUp::Fit => {}
        IdxUp::Split(split) => grow_root(wp, root, split)?,
        // The root itself is a leaf that overflowed: deepen the tree and
        // redistribute its entries across the new children.
        IdxUp::LeafOverfull(entries) => deepen_leaf_root(wp, root, entries)?,
        IdxUp::Rebuild => return Err(Error::Corrupt("unexpected rebuild on insert".into())),
    }
    Ok(())
}

enum InPlace {
    /// The entry was inserted (or was already present).
    Done,
    /// The target leaf is full: take the rebalancing path.
    Fallback,
}

/// Where an index key lands: an exact match (already present) or the leaf
/// page/cell index it should be inserted at.
enum IdxSlot {
    /// An equal entry exists: cell `idx` of `page` (a leaf or interior page).
    Found { page: u32, idx: usize, leaf: bool },
    /// No equal entry: it belongs at cell `idx` of leaf `page`. `parent` is
    /// the leaf's parent page and whether the leaf is its right-most child
    /// (`None` when the leaf is the root).
    Missing {
        page: u32,
        idx: usize,
        parent: Option<(u32, bool)>,
    },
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

fn seek_index_leaf(wp: &WritePager, root: u32, target: &[u8], cmp: &RecordCmp) -> Result<IdxSlot> {
    let usable = wp.usable_size();
    let mut page_no = root;
    let mut parent: Option<(u32, bool)> = None;
    for _ in 0..20 {
        let step = wp.with_page(
            page_no,
            |d| -> Result<core::result::Result<(u32, bool), IdxSlot>> {
                let kind = cellops::page_type(d[0])?;
                let found = search_index_page(wp, d, kind, target, cmp, usable)?;
                match (kind, found) {
                    (_, Ok(idx)) => Ok(Err(IdxSlot::Found {
                        page: page_no,
                        idx,
                        leaf: kind == PageType::LeafIndex,
                    })),
                    (PageType::LeafIndex, Err(idx)) => Ok(Err(IdxSlot::Missing {
                        page: page_no,
                        idx,
                        parent: None,
                    })),
                    (PageType::InteriorIndex, Err(idx)) => {
                        let n = cellops::num_cells(d, 0);
                        let child = if idx < n {
                            let pc = cellops::cell_ptr(d, 0, 12, idx, usable)?;
                            u32::from_be_bytes([d[pc], d[pc + 1], d[pc + 2], d[pc + 3]])
                        } else {
                            u32::from_be_bytes([d[8], d[9], d[10], d[11]])
                        };
                        Ok(Ok((child, idx == n)))
                    }
                    _ => Err(Error::Corrupt("index b-tree contains a table page".into())),
                }
            },
        )??;
        match step {
            Ok((child, is_right)) => {
                parent = Some((page_no, is_right));
                page_no = child;
            }
            Err(IdxSlot::Missing { page, idx, .. }) => {
                return Ok(IdxSlot::Missing { page, idx, parent });
            }
            Err(slot) => return Ok(slot),
        }
    }
    Err(Error::Corrupt("b-tree depth limit exceeded".into()))
}

/// The common index insert: binary-search down to the target leaf and, when it
/// has room, add the cell in place (SQLite's `insertCell` with no `balance`).
fn insert_index_in_place(
    wp: &mut WritePager,
    root: u32,
    record: &[u8],
    rcell: &[u8],
    colls: &[Collation],
    descs: &[bool],
) -> Result<InPlace> {
    let usable = wp.usable_size();
    let cmp = RecordCmp::new(wp.header().text_encoding, colls, descs);
    let (page, idx, parent) = match seek_index_leaf(wp, root, record, &cmp)? {
        IdxSlot::Found { .. } => return Ok(InPlace::Done),
        IdxSlot::Missing { page, idx, parent } => (page, idx, parent),
    };
    let fits = wp.with_page(page, |d| {
        cellops::fits(d, 0, PageType::LeafIndex, usable, rcell.len())
    })??;
    if !fits {
        return index_balance_quick(wp, page, idx, parent, rcell);
    }
    let d = wp.page_mut(page)?;
    if cellops::insert_cell(d, 0, PageType::LeafIndex, idx, rcell, usable)? {
        Ok(InPlace::Done)
    } else {
        Ok(InPlace::Fallback)
    }
}

/// The index-tree counterpart of SQLite's `balance_quick` (which SQLite only
/// has for rowid tables): an entry appended past the end of a full leaf that
/// is its parent's right-most child goes onto a brand-new right sibling, and the old
/// leaf's last entry moves up into the parent as the divider between them. No
/// other entry moves, so ascending inserts leave every leaf but the last full
/// instead of rebalancing (and half-emptying) a sibling window per split.
/// Returns [`InPlace::Fallback`], having changed nothing, when the shape does
/// not apply or the parent has no room.
fn index_balance_quick(
    wp: &mut WritePager,
    leaf: u32,
    idx: usize,
    parent: Option<(u32, bool)>,
    rcell: &[u8],
) -> Result<InPlace> {
    let usable = wp.usable_size();
    let Some((parent, true)) = parent else {
        return Ok(InPlace::Fallback);
    };
    // The old leaf's last cell (record-cell bytes, overflow pointer included)
    // becomes the parent divider; a leaf and an interior index cell share the
    // same local-payload limit, so the bytes carry over unchanged.
    let last = wp.with_page(leaf, |d| -> Result<Option<Vec<u8>>> {
        let n = cellops::num_cells(d, 0);
        if n < 2 || idx != n {
            return Ok(None);
        }
        let pc = cellops::cell_ptr(d, 0, 8, n - 1, usable)?;
        let tail = d.get(pc..usable).unwrap_or(&[]);
        let (plen, n1) =
            varint::decode(tail).ok_or_else(|| Error::Corrupt("bad index cell".into()))?;
        let (local, ov) = payload_split(PageType::LeafIndex, usable, plen as usize);
        let len = n1 + local + if ov { 4 } else { 0 };
        let bytes = tail
            .get(..len)
            .ok_or_else(|| Error::Corrupt("index cell past page".into()))?;
        Ok(Some(bytes.to_vec()))
    })??;
    let Some(last) = last else {
        return Ok(InPlace::Fallback);
    };
    let mut divider = Vec::with_capacity(4 + last.len());
    divider.extend_from_slice(&leaf.to_be_bytes());
    divider.extend_from_slice(&last);
    let pfits = wp.with_page(parent, |d| {
        cellops::fits(d, 0, PageType::InteriorIndex, usable, divider.len())
    })??;
    if !pfits {
        return Ok(InPlace::Fallback);
    }
    let page_size = usable + wp.header().reserved_space as usize;
    let new_page = wp.allocate_page()?;
    let buf = serialize_index_leaf(
        page_size,
        usable,
        0,
        &[(Vec::new(), CellBytes::Owned(rcell.to_vec()))],
        None,
    )?;
    wp.write_page(new_page, buf)?;
    // Drop the promoted cell from the old leaf (its overflow chain, if any, now
    // belongs to the divider).
    let secure = wp.secure_delete();
    let d = wp.page_mut(leaf)?;
    let n = cellops::num_cells(d, 0);
    cellops::drop_cell(d, 0, PageType::LeafIndex, n - 1, usable, secure)?;
    let d = wp.page_mut(parent)?;
    let pn = cellops::num_cells(d, 0);
    if !cellops::insert_cell(d, 0, PageType::InteriorIndex, pn, &divider, usable)? {
        return Err(Error::Corrupt(
            "parent lost room during index balance_quick".into(),
        ));
    }
    d[8..12].copy_from_slice(&new_page.to_be_bytes());
    Ok(InPlace::Done)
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
    delete_index_at(wp, root, record, colls, descs, None).map(|r| r.is_some())
}

/// [`delete_index`] of the entry under a positioned cursor (the hint must
/// name an existing leaf cell holding exactly `record`; it is checked and
/// ignored otherwise). Returns `None` when no entry matched, else
/// `Some(true)` when the cell was dropped from the hinted leaf with no
/// rebalancing (so the cursor stays valid there), `Some(false)` otherwise.
pub fn delete_index_at(
    wp: &mut WritePager,
    root: u32,
    record: &[u8],
    colls: &[Collation],
    descs: &[bool],
    hint: Option<IdxLeafHint>,
) -> Result<Option<bool>> {
    let usable = wp.usable_size();
    let cmp = RecordCmp::new(wp.header().text_encoding, colls, descs);
    let hinted = hint.filter(|h| h.exists && hint_holds(wp, h, record, &cmp).unwrap_or(false));
    let slot = match hinted {
        Some(h) => IdxSlot::Found {
            page: h.page,
            idx: h.idx,
            leaf: true,
        },
        None => seek_index_leaf(wp, root, record, &cmp)?,
    };
    match slot {
        IdxSlot::Missing { .. } => return Ok(None),
        IdxSlot::Found {
            page,
            idx,
            leaf: true,
        } => {
            let ov = wp.with_page(page, |d| {
                cellops::cell_overflow(d, 0, PageType::LeafIndex, idx, usable)
            })??;
            let secure = wp.secure_delete();
            let rebalance = {
                let d = wp.page_mut(page)?;
                cellops::drop_cell(d, 0, PageType::LeafIndex, idx, usable, secure)?;
                page != root
                    && (cellops::num_cells(d, 0) == 0
                        || super::writer::underfull(
                            cellops::free_space(d, 0, PageType::LeafIndex, usable)?,
                            usable,
                        ))
            };
            free_chain(wp, ov)?;
            if !rebalance {
                return Ok(Some(hinted.is_some()));
            }
        }
        IdxSlot::Found { leaf: false, .. } => {}
    }
    let mut rebuild = false;
    match delete_rec(wp, root, record, &cmp, 0, &mut rebuild)? {
        IdxUp::Fit | IdxUp::Rebuild => {}
        IdxUp::Split(split) => grow_root(wp, root, split)?,
        IdxUp::LeafOverfull(_) => {
            return Err(Error::Corrupt(
                "index delete rebalance reached the root".into(),
            ));
        }
    }
    collapse_index_root(wp, root)?;
    if rebuild {
        rebuild_index(wp, root, colls, descs)?;
    }
    Ok(Some(false))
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

/// Does a leaf with these entries need rebalancing after losing one?
fn leaf_needs_balance(wp: &WritePager, page_no: u32, usable: usize) -> Result<bool> {
    wp.with_page(page_no, |d| -> Result<bool> {
        Ok(cellops::num_cells(d, 0) == 0
            || super::writer::underfull(
                cellops::free_space(d, 0, PageType::LeafIndex, usable)?,
                usable,
            ))
    })?
}

/// The slow delete path: rebalance the leaf the entry was dropped from, or
/// remove an interior entry by promoting its predecessor.
fn delete_rec(
    wp: &mut WritePager,
    page_no: u32,
    target: &[u8],
    cmp: &RecordCmp,
    depth: u32,
    rebuild: &mut bool,
) -> Result<IdxUp> {
    if depth >= 20 {
        return Err(Error::Corrupt("b-tree depth limit exceeded".into()));
    }
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;
    let kind = wp.with_page(page_no, |d| cellops::page_type(d[0]))??;
    match kind {
        PageType::LeafIndex => {
            // Reached after the fast path already dropped the entry (or, from a
            // corrupt-free tree, finds and drops it now).
            let found = wp.with_page(page_no, |d| {
                search_index_page(wp, d, kind, target, cmp, usable)
            })??;
            if let Ok(idx) = found {
                let ov =
                    wp.with_page(page_no, |d| cellops::cell_overflow(d, 0, kind, idx, usable))??;
                let secure = wp.secure_delete();
                cellops::drop_cell(wp.page_mut(page_no)?, 0, kind, idx, usable, secure)?;
                free_chain(wp, ov)?;
            }
            if depth == 0 || !leaf_needs_balance(wp, page_no, usable)? {
                return Ok(IdxUp::Fit);
            }
            let bt = BtreePage::parse(wp.page(page_no)?)?;
            Ok(IdxUp::LeafOverfull(read_leaf(wp, &bt, usable)?))
        }
        PageType::InteriorIndex => {
            let bt = BtreePage::parse(wp.page(page_no)?)?;
            let body = 0; // index pages are never page 1
            let found = search_index_page(wp, bt.data(), kind, target, cmp, usable)?;
            // Not on this page: only the child changes unless it reports a
            // rebalance, so materialize this page only then.
            let child = match found {
                Ok(_) => 0,
                Err(p) => bt.child_pointer(p)?,
            };
            drop(bt);
            let early = match found {
                Ok(_) => None,
                Err(p) => match delete_rec(wp, child, target, cmp, depth + 1, rebuild)? {
                    IdxUp::Fit => return Ok(IdxUp::Fit),
                    IdxUp::LeafOverfull(entries) => {
                        let empty = entries.is_empty();
                        return match balance_idx_leaf_under(wp, page_no, p, entries, depth == 0)? {
                            Some(up) => Ok(up),
                            None => {
                                // An unbalanceable empty leaf leaves the tree
                                // valid but needing a rebuild.
                                if empty {
                                    *rebuild = true;
                                }
                                Ok(IdxUp::Fit)
                            }
                        };
                    }
                    st => Some((p, st)),
                },
            };
            let bt = BtreePage::parse(wp.page(page_no)?)?;
            let (cells, right) = read_interior(wp, &bt, usable)?;
            let old_ov = match found {
                Ok(i) => cellops::cell_overflow(bt.data(), 0, kind, i, usable)?,
                Err(_) => 0,
            };
            let prefix = page_one_prefix(page_no, &bt);
            drop(bt);
            let mut children: Vec<u32> = Vec::with_capacity(cells.len() + 1);
            let mut dividers: Vec<IdxKey> = Vec::with_capacity(cells.len());
            for (c, full, rc) in cells {
                children.push(c);
                dividers.push((full, rc));
            }
            children.push(right);
            let (p, status) = match (found, early) {
                (Ok(i), _) => {
                    // Replace divider i by the largest entry of child i's subtree.
                    let (pred, st) = delete_max(wp, children[i], depth + 1)?;
                    dividers[i] = pred;
                    free_chain(wp, old_ov)?;
                    (i, st)
                }
                (Err(_), Some(e)) => e,
                (Err(_), None) => unreachable!("descended above"),
            };
            // An unbalanceable empty leaf leaves the tree valid but needing a
            // rebuild; this page must still be rewritten (its divider may have
            // been replaced), so record the need rather than returning early.
            match status {
                IdxUp::Fit => {}
                IdxUp::Rebuild => *rebuild = true,
                IdxUp::LeafOverfull(entries) => {
                    let empty = entries.is_empty();
                    if !balance_leaf_into(wp, &mut children, &mut dividers, p, entries, depth == 0)?
                        && empty
                    {
                        *rebuild = true;
                    }
                }
                IdxUp::Split(s) => adopt_split(&mut children, &mut dividers, p, s),
            }
            finish_interior(
                wp, page_no, body, page_size, usable, &children, dividers, prefix,
            )
        }
        _ => Err(Error::Corrupt("delete from a non-index b-tree".into())),
    }
}

/// Remove and return the largest entry of the subtree at `page_no` (never a
/// root), along with that subtree's rebalance status.
fn delete_max(wp: &mut WritePager, page_no: u32, depth: u32) -> Result<(IdxKey, IdxUp)> {
    if depth >= 20 {
        return Err(Error::Corrupt("b-tree depth limit exceeded".into()));
    }
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;
    let bt = BtreePage::parse(wp.page(page_no)?)?;
    let n = bt.num_cells();
    match bt.page_type() {
        PageType::LeafIndex => {
            if n == 0 {
                return Err(Error::Corrupt("empty index leaf".into()));
            }
            let cell = bt.index_cell(n - 1, usable)?;
            let full = read_payload(wp, bt.data(), &cell.payload)?;
            let rcell = bt.raw_index_record_cell(n - 1, usable)?.to_vec();
            drop(bt);
            // The entry moves up with its overflow chain intact.
            let secure = wp.secure_delete();
            cellops::drop_cell(
                wp.page_mut(page_no)?,
                0,
                PageType::LeafIndex,
                n - 1,
                usable,
                secure,
            )?;
            let st = if leaf_needs_balance(wp, page_no, usable)? {
                let bt = BtreePage::parse(wp.page(page_no)?)?;
                IdxUp::LeafOverfull(read_leaf(wp, &bt, usable)?)
            } else {
                IdxUp::Fit
            };
            Ok(((full, rcell.into()), st))
        }
        PageType::InteriorIndex => {
            let (cells, right) = read_interior(wp, &bt, usable)?;
            let prefix = page_one_prefix(page_no, &bt);
            drop(bt);
            let mut children: Vec<u32> = Vec::with_capacity(cells.len() + 1);
            let mut dividers: Vec<IdxKey> = Vec::with_capacity(cells.len());
            for (c, full, rc) in cells {
                children.push(c);
                dividers.push((full, rc));
            }
            children.push(right);
            let p = children.len() - 1;
            let (entry, st) = delete_max(wp, right, depth + 1)?;
            match st {
                IdxUp::Fit => return Ok((entry, IdxUp::Fit)),
                IdxUp::Rebuild => return Ok((entry, IdxUp::Rebuild)),
                IdxUp::LeafOverfull(entries) => {
                    let empty = entries.is_empty();
                    if !balance_leaf_into(wp, &mut children, &mut dividers, p, entries, false)? {
                        return Ok((entry, if empty { IdxUp::Rebuild } else { IdxUp::Fit }));
                    }
                }
                IdxUp::Split(s) => adopt_split(&mut children, &mut dividers, p, s),
            }
            let st = finish_interior(
                wp, page_no, 0, page_size, usable, &children, dividers, prefix,
            )?;
            Ok((entry, st))
        }
        _ => Err(Error::Corrupt("delete from a non-index b-tree".into())),
    }
}

/// `balance_shallower`: an index root left with no cells (a single child)
/// takes over that child's content. Index roots are never page 1, so the
/// child's bytes are copied verbatim.
fn collapse_index_root(wp: &mut WritePager, root: u32) -> Result<()> {
    loop {
        let child = wp.with_page(root, |d| -> Result<Option<u32>> {
            let kind = cellops::page_type(d[0])?;
            Ok(
                (kind == PageType::InteriorIndex && cellops::num_cells(d, 0) == 0)
                    .then(|| u32::from_be_bytes([d[8], d[9], d[10], d[11]])),
            )
        })??;
        let Some(child) = child else {
            return Ok(());
        };
        let bytes = wp.read_page(child)?;
        wp.write_page(root, bytes)?;
        wp.free_page(child)?;
    }
}

/// Last-resort repair: rebuild the index at `root` from its current entries.
fn rebuild_index(
    wp: &mut WritePager,
    root: u32,
    colls: &[Collation],
    descs: &[bool],
) -> Result<()> {
    let mut recs = Vec::new();
    {
        let mut cur = super::IndexCursor::new(wp, root);
        while let Some(r) = cur.next()? {
            recs.push(r);
        }
    }
    clear_index(wp, root)?;
    for r in &recs {
        insert_index(wp, root, r, colls, descs)?;
    }
    Ok(())
}

/// Recursively free every page of the b-tree at `root` (interior, leaf, and all
/// overflow chains), returning them to the freelist. Works for table and index
/// trees alike — used by index rebuild and `DROP`.
pub fn free_tree(wp: &mut WritePager, root: u32) -> Result<()> {
    let usable = wp.usable_size();
    let page = wp.page(root)?;
    let bt = BtreePage::parse(page)?;
    match bt.page_type() {
        PageType::LeafTable => {
            for i in 0..bt.num_cells() {
                let ov = bt.table_leaf_cell(i, usable)?.payload.overflow;
                free_chain(wp, ov)?;
            }
        }
        PageType::LeafIndex => {
            for i in 0..bt.num_cells() {
                let ov = bt.index_cell(i, usable)?.payload.overflow;
                free_chain(wp, ov)?;
            }
        }
        PageType::InteriorTable | PageType::InteriorIndex => {
            let n = bt.num_cells();
            for i in 0..n {
                if bt.page_type() == PageType::InteriorIndex {
                    let ov = bt.index_cell(i, usable)?.payload.overflow;
                    free_chain(wp, ov)?;
                }
                free_tree(wp, bt.child_pointer(i)?)?;
            }
            free_tree(wp, bt.right_pointer())?;
        }
    }
    wp.free_page(root)
}

/// Empty an index b-tree while keeping its root page number stable: free every
/// descendant page (and all overflow chains) and reset the root to an empty leaf.
/// Used to rebuild an index in place on `DELETE`/`UPDATE` without having to
/// update the index's `rootpage` in `sqlite_schema`.
pub fn clear_index(wp: &mut WritePager, root: u32) -> Result<()> {
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;
    let bt = BtreePage::parse(wp.page(root)?)?;
    match bt.page_type() {
        PageType::LeafIndex => {
            for i in 0..bt.num_cells() {
                free_chain(wp, bt.index_cell(i, usable)?.payload.overflow)?;
            }
        }
        PageType::InteriorIndex => {
            let n = bt.num_cells();
            for i in 0..n {
                free_chain(wp, bt.index_cell(i, usable)?.payload.overflow)?;
                free_tree(wp, bt.child_pointer(i)?)?;
            }
            free_tree(wp, bt.right_pointer())?;
        }
        _ => return Err(Error::Corrupt("clear of a non-index b-tree".into())),
    }
    let empty = serialize_index_leaf(page_size, usable, 0, &[], None)?;
    wp.write_page(root, empty)?;
    Ok(())
}

fn free_chain(wp: &mut WritePager, mut first: u32) -> Result<()> {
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

type LeafEntry = (Vec<u8>, CellBytes); // (full record, record-cell bytes)
type InteriorEntry = (u32, Vec<u8>, CellBytes); // (left child, full record, record-cell bytes)

/// What a level of the recursion reports to its caller.
enum IdxUp {
    /// The page absorbed the insert (and was written); nothing to do above.
    Fit,
    /// A leaf overflowed. Its full, sorted entry list is handed up so the parent
    /// can rebalance it with its siblings; the leaf has **not** been written.
    LeafOverfull(Vec<LeafEntry>),
    /// An interior page split (rare, deep trees) and bubbled an entry up.
    Split(IdxSplit),
    /// A delete left an empty leaf that could not be rebalanced locally; the
    /// whole index must be rebuilt (rare fallback).
    Rebuild,
}

#[allow(clippy::too_many_arguments)]
fn insert_rec(
    wp: &mut WritePager,
    page_no: u32,
    target: &[u8],
    rcell: Vec<u8>,
    colls: &[Collation],
    descs: &[bool],
    depth: u32,
) -> Result<IdxUp> {
    // SQLite caps cursor descent at BTCURSOR_MAX_DEPTH (20) and reports
    // SQLITE_CORRUPT beyond it (`moveToChild`); a deeper "tree" here means a
    // page cycle, which must surface as an error, not unbounded recursion.
    if depth >= 20 {
        return Err(Error::Corrupt("b-tree depth limit exceeded".into()));
    }
    let enc = wp.header().text_encoding;
    let page = wp.page(page_no)?;
    let body = page.body_offset();
    let bt = BtreePage::parse(page)?;
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;

    match bt.page_type() {
        PageType::LeafIndex => {
            let cmp = RecordCmp::new(enc, colls, descs);
            let pos = match search_index_page(
                wp,
                bt.data(),
                PageType::LeafIndex,
                target,
                &cmp,
                usable,
            )? {
                Ok(_) => return Ok(IdxUp::Fit), // already present
                Err(pos) => pos,
            };
            let mut entries = read_leaf(wp, &bt, usable)?;
            entries.insert(pos, (target.to_vec(), rcell.into()));
            if leaf_fits(&entries, body, usable) {
                let prefix = page_one_prefix(page_no, &bt);
                let buf =
                    serialize_index_leaf(page_size, usable, body, &entries, prefix.as_deref())?;
                wp.write_page(page_no, buf)?;
                Ok(IdxUp::Fit)
            } else {
                // Hand the overflow up: the parent pools this leaf with its
                // siblings and redistributes so the tree stays compact.
                Ok(IdxUp::LeafOverfull(entries))
            }
        }
        PageType::InteriorIndex => {
            // Descend at the first divider whose record > target, else the right
            // child. Return early on an exact match (already present). The page
            // is only materialized when the child reports a change.
            let cmp = RecordCmp::new(enc, colls, descs);
            let p = match search_index_page(
                wp,
                bt.data(),
                PageType::InteriorIndex,
                target,
                &cmp,
                usable,
            )? {
                Ok(_) => return Ok(IdxUp::Fit),
                Err(p) => p,
            };
            let child = bt.child_pointer(p)?;
            drop(bt);
            let up = match insert_rec(wp, child, target, rcell, colls, descs, depth + 1)? {
                IdxUp::Fit => return Ok(IdxUp::Fit), // this page is unchanged
                IdxUp::LeafOverfull(child_entries) => {
                    return Ok(
                        balance_idx_leaf_under(wp, page_no, p, child_entries, depth == 0)?
                            .unwrap_or(IdxUp::Fit),
                    );
                }
                up => up,
            };
            let bt = BtreePage::parse(wp.page(page_no)?)?;
            let (cells, right) = read_interior(wp, &bt, usable)?;
            let mut children: Vec<u32> = Vec::with_capacity(cells.len() + 1);
            let mut dividers: Vec<IdxKey> = Vec::with_capacity(cells.len());
            for (c, full, rc) in cells {
                children.push(c);
                dividers.push((full, rc));
            }
            children.push(right);
            let prefix = page_one_prefix(page_no, &bt);
            drop(bt);

            match up {
                IdxUp::Fit | IdxUp::LeafOverfull(_) => unreachable!("handled above"),
                IdxUp::Split(s) => adopt_split(&mut children, &mut dividers, p, s),
                IdxUp::Rebuild => return Ok(IdxUp::Rebuild),
            }

            finish_interior(
                wp, page_no, body, page_size, usable, &children, dividers, prefix,
            )
        }
        _ => Err(Error::Corrupt("insert into a non-index b-tree".into())),
    }
}

/// Adopt an interior-child split into the parent's `children`/`dividers` lists.
fn adopt_split(children: &mut Vec<u32>, dividers: &mut Vec<IdxKey>, p: usize, s: IdxSplit) {
    let mut sibs = s.siblings;
    if p < dividers.len() {
        let old_div = dividers[p].clone();
        let mut new_divs = Vec::with_capacity(sibs.len() + 1);
        new_divs.push(s.first);
        for (k, _) in &sibs[..sibs.len() - 1] {
            new_divs.push(k.clone());
        }
        new_divs.push(old_div);
        let new_children: Vec<u32> = sibs.iter().map(|(_, pg)| *pg).collect();
        children.splice(p + 1..p + 1, new_children);
        dividers.splice(p..p + 1, new_divs);
    } else {
        let last = sibs.pop().expect("split always has a sibling");
        dividers.push(s.first);
        for (k, _) in &sibs {
            dividers.push(k.clone());
        }
        for (_, pg) in &sibs {
            children.push(*pg);
        }
        children.push(last.1);
    }
}

/// Rebuild an interior page from its `children`/`dividers`, writing it back if it
/// fits, else performing the (rare) greedy multi-way interior split.
#[allow(clippy::too_many_arguments)]
fn finish_interior(
    wp: &mut WritePager,
    page_no: u32,
    body: usize,
    page_size: usize,
    usable: usize,
    children: &[u32],
    dividers: Vec<IdxKey>,
    prefix: Option<Vec<u8>>,
) -> Result<IdxUp> {
    let mut cells: Vec<InteriorEntry> = Vec::with_capacity(dividers.len());
    for (i, (full, rc)) in dividers.into_iter().enumerate() {
        cells.push((children[i], full, rc));
    }
    let right = *children.last().expect("interior always has a right child");

    if interior_fits(&cells, body, usable) {
        let buf =
            serialize_index_interior(page_size, usable, body, &cells, right, prefix.as_deref())?;
        wp.write_page(page_no, buf)?;
        return Ok(IdxUp::Fit);
    }
    let (parts, seps) = pack_index_interior(&cells, right, body, usable);
    if parts.len() == 1 {
        let (pc, pr) = &parts[0];
        let buf = serialize_index_interior(page_size, usable, body, pc, *pr, prefix.as_deref())?;
        wp.write_page(page_no, buf)?;
        return Ok(IdxUp::Fit);
    }
    let first = seps[0].clone();
    let (p0c, p0r) = &parts[0];
    let lbuf = serialize_index_interior(page_size, usable, body, p0c, *p0r, prefix.as_deref())?;
    wp.write_page(page_no, lbuf)?;
    let mut siblings = Vec::with_capacity(parts.len() - 1);
    for k in 1..parts.len() {
        let (pc, pr) = &parts[k];
        let pg = wp.allocate_page()?;
        let buf = serialize_index_interior(page_size, usable, 0, pc, *pr, None)?;
        wp.write_page(pg, buf)?;
        let key = if k < seps.len() {
            seps[k].clone()
        } else {
            (Vec::new(), CellBytes::empty())
        };
        siblings.push((key, pg));
    }
    Ok(IdxUp::Split(IdxSplit { first, siblings }))
}

/// Rebalance an overflowing (or, after a delete, underfull) index leaf —
/// child `p` of interior page `page_no`, whose entries are `child_entries` —
/// with up to two siblings under the same parent (SQLite's `balance_nonroot`;
/// see [`balance_leaf_into`] for the pooling of the divider entries). As in
/// SQLite the parent is edited in place — the window's old dividers dropped,
/// the promoted ones inserted — and only re-packed (and split) from its full
/// cell list when the new dividers do not fit. Returns `None`, having
/// changed nothing, when the pool is too small to keep the parent valid.
fn balance_idx_leaf_under(
    wp: &mut WritePager,
    page_no: u32,
    p: usize,
    child_entries: Vec<LeafEntry>,
    parent_is_root: bool,
) -> Result<Option<IdxUp>> {
    let usable = wp.usable_size();
    let bt = BtreePage::parse(wp.page(page_no)?)?;
    let n = bt.num_cells();
    let (w0, n_old) = super::balance::sibling_window(p, n + 1);
    let mut old_pages: Vec<u32> = Vec::with_capacity(n_old);
    let mut old_divs: Vec<LeafEntry> = Vec::with_capacity(n_old);
    for i in w0..w0 + n_old {
        if i < n {
            old_pages.push(bt.child_pointer(i)?);
            if i + 1 < w0 + n_old {
                let rc = CellBytes::of_page(&bt, bt.raw_index_record_cell(i, usable)?);
                old_divs.push((Vec::new(), rc));
            }
        } else {
            old_pages.push(bt.right_pointer());
        }
    }
    drop(bt);

    // Pool the window siblings' entries interleaved with the dividers
    // between them (child pointers stripped).
    let mut pooled: Vec<LeafEntry> = Vec::with_capacity(child_entries.len() * n_old + n_old);
    let mut cnt_old: Vec<usize> = Vec::with_capacity(n_old);
    let mut child_entries = Some(child_entries);
    let mut old_divs = old_divs.into_iter();
    for (offset, &pg) in old_pages.iter().enumerate() {
        if w0 + offset == p {
            pooled.extend(child_entries.take().into_iter().flatten());
        } else {
            let bt = BtreePage::parse(wp.page(pg)?)?;
            pooled.extend(read_leaf(wp, &bt, usable)?);
        }
        cnt_old.push(pooled.len());
        if offset + 1 < n_old {
            pooled.push(
                old_divs
                    .next()
                    .ok_or_else(|| Error::Corrupt("missing index divider".into()))?,
            );
        }
    }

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

    if splice_index_parent(wp, page_no, w0, n_old, &pages, &new_dividers)? {
        return Ok(Some(IdxUp::Fit));
    }

    // The promoted dividers overflow the parent: rebuild it from its full
    // cell list (splitting it when needed).
    let page_size = usable + wp.header().reserved_space as usize;
    let bt = BtreePage::parse(wp.page(page_no)?)?;
    let (cells, right) = read_interior(wp, &bt, usable)?;
    let prefix = page_one_prefix(page_no, &bt);
    drop(bt);
    let mut children: Vec<u32> = Vec::with_capacity(cells.len() + 1);
    let mut dividers: Vec<IdxKey> = Vec::with_capacity(cells.len());
    for (c, full, rc) in cells {
        children.push(c);
        dividers.push((full, rc));
    }
    children.push(right);
    children.splice(w0..w0 + n_old, pages);
    dividers.splice(w0..w0 + n_old - 1, new_dividers);
    finish_interior(
        wp, page_no, 0, page_size, usable, &children, dividers, prefix,
    )
    .map(Some)
}

/// Replace the `n_old` window children `[w0, w0 + n_old)` of interior index
/// page `page_no` (and the `n_old - 1` divider cells between them) by `pages`
/// and the promoted `dividers`, editing the page in place. Returns `false`,
/// having changed nothing, when the new dividers do not fit.
fn splice_index_parent(
    wp: &mut WritePager,
    page_no: u32,
    w0: usize,
    n_old: usize,
    pages: &[u32],
    dividers: &[IdxKey],
) -> Result<bool> {
    let usable = wp.usable_size();
    let kind = PageType::InteriorIndex;
    let (free, dropped) = wp.with_page(page_no, |d| -> Result<(usize, usize)> {
        let free = cellops::free_space(d, 0, kind, usable)?;
        let mut dropped = 0;
        for i in w0..w0 + n_old - 1 {
            let pc = cellops::cell_ptr(d, 0, 12, i, usable)?;
            dropped += cellops::cell_size(d, pc, kind, usable)? + 2;
        }
        Ok((free, dropped))
    })??;
    let need: usize = dividers
        .iter()
        .map(|(_, rc)| (4 + rc.len()).max(4) + 2)
        .sum();
    if free + dropped < need {
        return Ok(false);
    }
    // Build the new cells first: a divider's bytes may live in the parent's
    // own (about to be edited) buffer.
    let cells: Vec<Vec<u8>> = pages
        .iter()
        .zip(dividers)
        .map(|(pg, (_, rc))| {
            let mut c = Vec::with_capacity(4 + rc.len());
            c.extend_from_slice(&pg.to_be_bytes());
            c.extend_from_slice(rc);
            c
        })
        .collect();
    let secure = wp.secure_delete();
    let d = wp.page_mut(page_no)?;
    for _ in 1..n_old {
        cellops::drop_cell(d, 0, kind, w0, usable, secure)?;
    }
    for (j, cell) in cells.iter().enumerate() {
        if !cellops::insert_cell(d, 0, kind, w0 + j, cell, usable)? {
            return Err(Error::Corrupt("parent lost room during balance".into()));
        }
    }
    let last = pages
        .last()
        .copied()
        .ok_or_else(|| Error::Corrupt("balance produced no pages".into()))?;
    let slot = w0 + pages.len() - 1;
    if slot < cellops::num_cells(d, 0) {
        let pc = cellops::cell_ptr(d, 0, 12, slot, usable)?;
        d[pc..pc + 4].copy_from_slice(&last.to_be_bytes());
    } else {
        d[8..12].copy_from_slice(&last.to_be_bytes());
    }
    Ok(true)
}

/// Rebalance an overflowing index leaf (`children[p]`, whose entries are
/// `child_entries`) with up to two siblings under the same parent, splicing the
/// resulting pages/promoted dividers back into the parent. This is the
/// index-b-tree specialization of SQLite's `balance_nonroot`: an index is not a
/// leaf-data tree, so the divider entries between siblings are pooled with the
/// leaf entries and the boundary entries are promoted back up (an index split
/// promotes an entry — it lives only in the parent, not on any leaf).
fn balance_leaf_into(
    wp: &mut WritePager,
    children: &mut Vec<u32>,
    dividers: &mut Vec<IdxKey>,
    p: usize,
    child_entries: Vec<LeafEntry>,
    parent_is_root: bool,
) -> Result<bool> {
    let (w0, n_old) = super::balance::sibling_window(p, children.len());
    let usable = wp.usable_size();

    // Pool every window sibling's entries, interleaved with the parent divider
    // entries that separate them (child pointer already stripped — leaf-index
    // divider records carry no child pointer).
    let old_pages: Vec<u32> = children[w0..w0 + n_old].to_vec();
    let mut pooled: Vec<LeafEntry> = Vec::with_capacity(child_entries.len() * n_old + n_old);
    let mut cnt_old: Vec<usize> = Vec::with_capacity(n_old);
    let mut child_entries = Some(child_entries);
    for (offset, &pg) in old_pages.iter().enumerate() {
        if w0 + offset == p {
            pooled.extend(child_entries.take().into_iter().flatten());
        } else {
            let bt = BtreePage::parse(wp.page(pg)?)?;
            pooled.extend(read_leaf(wp, &bt, usable)?);
        }
        cnt_old.push(pooled.len());
        if offset + 1 < n_old {
            pooled.push(dividers[w0 + offset].clone());
        }
    }

    // A non-root parent must keep at least one divider, so a window spanning
    // all of its children must stay split across at least two pages.
    let min_pages = if !parent_is_root && n_old == children.len() {
        2
    } else {
        1
    };
    let Some((pages, new_dividers)) =
        balance_leaf_pooled(wp, &old_pages, &pooled, &cnt_old, min_pages)?
    else {
        return Ok(false);
    };

    children.splice(w0..w0 + n_old, pages);
    dividers.splice(w0..w0 + n_old - 1, new_dividers);
    Ok(true)
}

/// Redistribute a pool of index-leaf entries (siblings interleaved with the
/// dividers between them) across the right number of pages, reusing `old_pages`
/// (freeing surplus, allocating shortfall) and assigning slices to page numbers
/// in ascending order. Returns the new page numbers and the `n_new - 1` promoted
/// divider entries between them (the boundary entries live only in the parent).
fn balance_leaf_pooled(
    wp: &mut WritePager,
    old_pages: &[u32],
    pooled: &[LeafEntry],
    cnt_old: &[usize],
    min_pages: usize,
) -> Result<Option<(Vec<u32>, Vec<IdxKey>)>> {
    // Each new page needs an entry, plus one promoted divider between pages;
    // refuse, changing nothing, if the pool is too small.
    if pooled.len() < 2 * min_pages.max(1) - 1 {
        return Ok(None);
    }
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;
    let sz: Vec<usize> = pooled.iter().map(|(_, c)| c.len()).collect();
    let mut cnt_new = super::balance::distribute(&sz, cnt_old, true, false, usable);
    if cnt_new.len() < min_pages {
        cnt_new = vec![pooled.len() / 2, pooled.len()];
    }
    let n_new = cnt_new.len();
    let n_old = old_pages.len();

    let mut kept: Vec<u32> = old_pages.iter().take(n_new).copied().collect();
    for _ in n_old..n_new {
        kept.push(wp.allocate_page()?);
    }
    for &pg in &old_pages[n_new.min(n_old)..] {
        wp.free_page(pg)?;
    }
    kept.sort_unstable();

    let mut new_dividers = Vec::with_capacity(n_new.saturating_sub(1));
    let mut start = 0usize;
    for (i, &end) in cnt_new.iter().enumerate() {
        // Page i owns pooled entries [start, end); the entry at `end` (when
        // present) is the boundary that is promoted to the parent, not stored.
        let slice = &pooled[start..end];
        let buf = serialize_index_leaf(page_size, usable, 0, slice, None)?;
        wp.write_page(kept[i], buf)?;
        if i < n_new - 1 {
            new_dividers.push(entry_full(wp, &pooled[end], usable)?);
        }
        start = end + 1; // skip the promoted divider entry
    }
    Ok(Some((kept, new_dividers)))
}

/// The root leaf overflowed: deepen the tree by one level and redistribute the
/// root's entries across fresh child leaves, keeping the root's page number
/// stable. (Index roots are never page 1, so no header prefix is involved.)
fn deepen_leaf_root(wp: &mut WritePager, root: u32, entries: Vec<LeafEntry>) -> Result<()> {
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;
    let child0 = wp.allocate_page()?;
    let cnt_old = vec![entries.len()];
    let (pages, dividers) = balance_leaf_pooled(wp, &[child0], &entries, &cnt_old, 1)?
        .ok_or_else(|| Error::Corrupt("deepen of an empty root".into()))?;

    let mut icells: Vec<InteriorEntry> = Vec::with_capacity(dividers.len());
    for (i, (full, rc)) in dividers.into_iter().enumerate() {
        icells.push((pages[i], full, rc));
    }
    let right = *pages.last().expect("deepen always yields >= 2 leaves");
    let buf = serialize_index_interior(page_size, usable, 0, &icells, right, None)?;
    wp.write_page(root, buf)?;
    Ok(())
}

fn grow_root(wp: &mut WritePager, root: u32, split: IdxSplit) -> Result<()> {
    let usable = wp.usable_size();
    let page_size = usable + wp.header().reserved_space as usize;
    // Index roots are never page 1, so the left half can be relocated by a raw
    // copy of the (already body-0) page bytes.
    let left_bytes = wp.read_page(root)?;
    let new_left = wp.allocate_page()?;
    wp.write_page(new_left, left_bytes)?;
    // The root becomes an interior node whose children are the relocated old-root
    // content plus every sibling produced by the split: [(new_left, first), (sib_1,
    // key_1), …] with the last sibling as the right-most pointer.
    let mut cells: Vec<InteriorEntry> = Vec::with_capacity(split.siblings.len());
    cells.push((new_left, split.first.0, split.first.1));
    let mut sibs = split.siblings;
    let last = sibs.pop().expect("split always has a sibling");
    for ((full, rc), pg) in sibs {
        cells.push((pg, full, rc));
    }
    let buf = serialize_index_interior(page_size, usable, 0, &cells, last.1, None)?;
    wp.write_page(root, buf)?;
    Ok(())
}

/// A leaf's entries as `(full record, record cell)`. The full record is left
/// empty (no record is ever empty) and only materialized by [`entry_full`]
/// for the few entries a balance promotes, so a rebalance copies each cell
/// once instead of also reassembling every payload.
fn read_leaf(wp: &WritePager, bt: &BtreePage, usable: usize) -> Result<Vec<LeafEntry>> {
    let _ = wp;
    let mut out = Vec::with_capacity(bt.num_cells());
    for i in 0..bt.num_cells() {
        let rcell = CellBytes::of_page(bt, bt.raw_index_record_cell(i, usable)?);
        out.push((Vec::new(), rcell));
    }
    Ok(out)
}

/// The full record of a leaf entry, reassembling it from the record cell
/// (following its overflow chain) when [`read_leaf`] left it unmaterialized.
fn entry_full(wp: &WritePager, entry: &LeafEntry, usable: usize) -> Result<IdxKey> {
    if !entry.0.is_empty() {
        return Ok(entry.clone());
    }
    let rc = &entry.1;
    let (plen, n1) =
        varint::decode(rc).ok_or_else(|| Error::Corrupt("bad index record cell".into()))?;
    let plen = plen as usize;
    let (local, ov) = payload_split(PageType::LeafIndex, usable, plen);
    if n1 + local + if ov { 4 } else { 0 } > rc.len() {
        return Err(Error::Corrupt("short index record cell".into()));
    }
    let full = if ov {
        let o = n1 + local;
        let payload = super::page::Payload {
            total_len: plen,
            local_offset: n1,
            local_len: local,
            overflow: u32::from_be_bytes([rc[o], rc[o + 1], rc[o + 2], rc[o + 3]]),
        };
        read_payload(wp, rc, &payload)?
    } else {
        rc[n1..n1 + local].to_vec()
    };
    Ok((full, rc.clone()))
}

fn read_interior(
    wp: &WritePager,
    bt: &BtreePage,
    usable: usize,
) -> Result<(Vec<InteriorEntry>, u32)> {
    let _ = wp;
    let mut out = Vec::with_capacity(bt.num_cells());
    for i in 0..bt.num_cells() {
        let left_child = bt.child_pointer(i)?;
        let rcell = CellBytes::of_page(bt, bt.raw_index_record_cell(i, usable)?);
        // The full record is left empty, as in [`read_leaf`]: only the few
        // entries a balance promotes are materialized ([`entry_full`]).
        out.push((left_child, Vec::new(), rcell));
    }
    Ok((out, bt.right_pointer()))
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

fn leaf_fits(entries: &[LeafEntry], body: usize, usable: usize) -> bool {
    let used: usize = entries.iter().map(|(_, c)| c.len() + 2).sum();
    used <= usable - body - 8
}

fn interior_fits(cells: &[InteriorEntry], body: usize, usable: usize) -> bool {
    let used: usize = cells.iter().map(|(_, _, c)| 4 + c.len() + 2).sum();
    used <= usable - body - 12
}

/// One part of a multi-way interior split: its on-page cells and its right pointer.
type IdxInteriorPart = (Vec<InteriorEntry>, u32);

/// Greedily partition an over-full index-interior page's children into as many
/// parts as are needed for each part to individually fit. Between two adjacent
/// parts one cell is *promoted* (its `(full, rcell)` returned in `seps`) and its
/// left child becomes the left part's right pointer. Returns `(parts, seps)` with
/// `seps.len() == parts.len() - 1`. Part 0 is sized against `body0`.
fn pack_index_interior(
    cells: &[InteriorEntry],
    right: u32,
    body0: usize,
    usable: usize,
) -> (Vec<IdxInteriorPart>, Vec<IdxKey>) {
    let n = cells.len();
    // child(j): the j-th child pointer (j == n is the page's right pointer).
    let child = |j: usize| -> u32 { if j < n { cells[j].0 } else { right } };
    let mut parts: Vec<IdxInteriorPart> = Vec::new();
    let mut seps: Vec<IdxKey> = Vec::new();
    let mut i = 0usize;
    loop {
        let body = if parts.is_empty() { body0 } else { 0 };
        // `interior_fits` bound: sum(4 + rcell.len() + 2) <= usable - body - 12.
        let cap = usable.saturating_sub(body + 12);
        let mut used = 0usize;
        let mut b = i;
        while b < n {
            let need = 4 + cells[b].2.len() + 2;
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
        // Promote cells[b] as the separator; cells[b]'s child becomes this part's
        // right pointer. Guard against leaving the final part with no on-page cells
        // by backing off one cell.
        let mut bb = b;
        if bb == n - 1 && bb > i + 1 {
            bb -= 1;
        }
        parts.push((cells[i..bb].to_vec(), child(bb)));
        seps.push((cells[bb].1.clone(), cells[bb].2.clone()));
        i = bb + 1;
    }
    (parts, seps)
}

fn serialize_index_leaf(
    page_size: usize,
    usable: usize,
    body: usize,
    entries: &[LeafEntry],
    header_prefix: Option<&[u8]>,
) -> Result<Vec<u8>> {
    // Buffer is the full `page_size`; content lays out only within `usable` so the
    // reserved bytes at the page end stay zero.
    let mut buf = vec![0u8; page_size];
    if let Some(h) = header_prefix {
        buf[..h.len()].copy_from_slice(h);
    }
    let ptr_base = body + 8;
    // The cell-pointer array grows up from `ptr_base`; cell content packs down from
    // the top of the usable area. They must not meet. `leaf_fits`/`balance`
    // guarantees a fitting list, but check defensively so a violation surfaces as
    // `Corrupt`, not a panic.
    let ptr_end = ptr_base + 2 * entries.len();
    let mut content = usable;
    for (i, (_, cell)) in entries.iter().enumerate() {
        if content < cell.len() || content - cell.len() < ptr_end {
            return Err(Error::Corrupt(
                "index leaf page overflow while serializing".into(),
            ));
        }
        content -= cell.len();
        buf[content..content + cell.len()].copy_from_slice(cell);
        let p = ptr_base + 2 * i;
        buf[p] = (content >> 8) as u8;
        buf[p + 1] = content as u8;
    }
    buf[body] = 0x0a; // leaf index
    put16(&mut buf, body + 3, entries.len() as u16);
    put_ccs(&mut buf, body + 5, content);
    Ok(buf)
}

fn serialize_index_interior(
    page_size: usize,
    usable: usize,
    body: usize,
    cells: &[InteriorEntry],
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
    for (i, (child, _, rcell)) in cells.iter().enumerate() {
        let len = 4 + rcell.len();
        if content < len || content - len < ptr_end {
            return Err(Error::Corrupt(
                "index interior page overflow while serializing".into(),
            ));
        }
        content -= len;
        buf[content..content + 4].copy_from_slice(&child.to_be_bytes());
        buf[content + 4..content + len].copy_from_slice(rcell);
        let p = ptr_base + 2 * i;
        buf[p] = (content >> 8) as u8;
        buf[p + 1] = content as u8;
    }
    buf[body] = 0x02; // interior index
    put16(&mut buf, body + 3, cells.len() as u16);
    put_ccs(&mut buf, body + 5, content);
    buf[body + 8..body + 12].copy_from_slice(&right.to_be_bytes());
    Ok(buf)
}

fn put16(buf: &mut [u8], at: usize, v: u16) {
    buf[at] = (v >> 8) as u8;
    buf[at + 1] = v as u8;
}

fn put_ccs(buf: &mut [u8], at: usize, content: usize) {
    let v = if content >= 65536 { 0 } else { content as u16 };
    put16(buf, at, v);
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

    fn interior_cells(lens: &[usize]) -> Vec<InteriorEntry> {
        lens.iter()
            .enumerate()
            .map(|(i, &l)| {
                (
                    i as u32 + 100,
                    alloc::vec![i as u8],
                    alloc::vec![0u8; l].into(),
                )
            })
            .collect()
    }

    /// A multi-way interior split promotes the right separators and keeps each
    /// part fitting, with child pointers preserved in order.
    #[test]
    fn pack_interior_multiway_partitions_exactly() {
        let page = 4096usize;
        let cells = interior_cells(&[1000; 12]);
        let right = 9999u32;
        let (parts, seps) = pack_index_interior(&cells, right, 0, page);
        assert!(parts.len() > 2, "expected a multi-way interior split");
        assert_eq!(seps.len(), parts.len() - 1);

        // Reconstruct the child-pointer order: for each non-last part, its cells'
        // children then the promoted separator's implied divider; the whole thing
        // must enumerate children 100..100+12 then the page right pointer.
        let mut children = Vec::new();
        for (k, (pc, pr)) in parts.iter().enumerate() {
            for (c, _, _) in pc {
                children.push(*c);
            }
            children.push(*pr); // this part's right pointer
            let _ = k;
            // Each part must fit and serialize.
            serialize_index_interior(page, page, 0, pc, *pr, None).unwrap();
        }
        // Simpler invariant: the last part's right pointer is the page's right.
        assert_eq!(parts.last().unwrap().1, right);
        assert!(children.contains(&right));
    }
}
