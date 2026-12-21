//! fts3_write.c / fts3.c: the segment readers (`Fts3SegReader`), the
//! multi-segment reader (`Fts3MultiSegReader`) that merges them, and the
//! leaf selection of the segment b-trees (`fts3SelectLeaf`).

use super::doclist::{doclist_prev, first_filter};
use super::io::*;
use super::table::Fts3Tab;
use super::write::{PendingList, read_block};
use super::*;
use crate::error::Result;
use crate::value::Value;
use crate::vm::codegen::vtab::VtabCtx;
use alloc::vec::Vec;

fn int(v: i64) -> Value {
    Value::Integer(v)
}

/// The pending terms a pending-terms reader visits, and the next one.
pub(crate) type PendingElems = (Vec<(Vec<u8>, Vec<u8>)>, usize);

/// `struct Fts3SegReader`.
#[derive(Debug, Default, Clone)]
pub(crate) struct SegReader {
    /// `iIdx` (0x7FFFFFFF for the pending-terms reader).
    pub i_idx: i32,
    /// `bLookup`.
    pub b_lookup: bool,
    /// `rootOnly`.
    pub root_only: bool,
    /// `iStartBlock`.
    pub i_start_block: i64,
    /// `iLeafEndBlock`.
    pub i_leaf_end_block: i64,
    /// `iEndBlock`.
    pub i_end_block: i64,
    /// `iCurrentBlock`.
    pub i_current_block: i64,
    /// `aNode` (`None`: NULL, the reader is at EOF), without padding.
    pub a_node: Option<Vec<u8>>,
    /// `ppNextElem`: the pending terms left to visit (term, doclist with
    /// its 0x00 terminator), for a pending-terms reader.
    pub pending: Option<PendingElems>,
    /// `zTerm` / `nTerm`.
    pub z_term: Vec<u8>,
    /// `aDoclist` (offset in `a_node`).
    pub a_doclist: Option<usize>,
    /// `nDoclist`.
    pub n_doclist: usize,
    /// `pOffsetList` (offset in `a_node`).
    pub p_offset_list: Option<usize>,
    /// `nOffsetList`.
    pub n_offset_list: usize,
    /// `iDocid`.
    pub i_docid: i64,
}

impl SegReader {
    /// Mirror an in-place edit of a poslist that C made through a pointer
    /// into this reader's node buffer (see [`PoslistSrc`]).
    pub fn write_node(&mut self, off: usize, bytes: &[u8]) {
        if let Some(node) = self.a_node.as_mut() {
            for (i, &b) in bytes.iter().enumerate() {
                if let Some(x) = node.get_mut(off + i) {
                    *x = b;
                }
            }
        }
    }
    /// `fts3SegReaderIsPending`.
    pub fn is_pending(&self) -> bool {
        self.pending.is_some()
    }
    /// The node buffer (empty when NULL).
    pub fn node(&self) -> &[u8] {
        self.a_node.as_deref().unwrap_or(&[])
    }
    /// The current doclist.
    pub fn doclist(&self) -> &[u8] {
        let s = self.a_doclist.unwrap_or(0);
        let n = self.node();
        let e = (s + self.n_doclist).min(n.len());
        &n[s.min(e)..e]
    }
}

/// `fts3SegReaderSetEof`.
pub(crate) fn seg_reader_set_eof(seg: &mut SegReader) {
    seg.a_node = None;
}

/// `fts3SegReaderNext`.
pub(crate) fn seg_reader_next(p: &Fts3Tab, db: &VtabCtx<'_, '_>, r: &mut SegReader) -> Result<()> {
    let at_end = match (&r.a_node, r.a_doclist) {
        (None, _) => true,
        (Some(n), None) => n.is_empty(),
        (Some(n), Some(o)) => o + r.n_doclist >= n.len(),
    };
    let mut p_next;
    if at_end {
        if let Some((elems, next)) = &mut r.pending {
            r.a_node = None;
            if *next < elems.len() {
                let (term, data) = &elems[*next];
                r.z_term = term.clone();
                r.n_doclist = data.len();
                r.a_node = Some(data.clone());
                r.a_doclist = Some(0);
                *next += 1;
            }
            return Ok(());
        }
        seg_reader_set_eof(r);
        if r.i_current_block >= r.i_leaf_end_block {
            return Ok(());
        }
        r.i_current_block += 1;
        r.a_node = Some(read_block(p, db, r.i_current_block)?);
        p_next = 0;
    } else {
        p_next = r.a_doclist.map_or(0, |o| o + r.n_doclist);
    }
    let node = r.a_node.as_ref().expect("node");
    let n_node = node.len();
    let (n_prefix, k) = get_varint32(node, p_next);
    p_next += k;
    let (n_suffix, k) = get_varint32(node, p_next);
    p_next += k;
    if n_suffix <= 0
        || (n_node as i64 - p_next as i64) < i64::from(n_suffix)
        || n_prefix as usize > r.z_term.len()
    {
        return Err(corrupt());
    }
    let (n_prefix, n_suffix) = (n_prefix as usize, n_suffix as usize);
    r.z_term.truncate(n_prefix);
    r.z_term.extend_from_slice(&node[p_next..p_next + n_suffix]);
    p_next += n_suffix;
    let (n_doclist, k) = get_varint32(node, p_next);
    p_next += k;
    r.n_doclist = n_doclist as usize;
    r.a_doclist = Some(p_next);
    r.p_offset_list = None;
    if r.n_doclist == 0
        || r.n_doclist as i64 > n_node as i64 - p_next as i64
        || node[p_next + r.n_doclist - 1] != 0
    {
        return Err(corrupt());
    }
    Ok(())
}

/// `fts3SegReaderFirstDocid`.
pub(crate) fn seg_reader_first_docid(p: &Fts3Tab, r: &mut SegReader) {
    let base = r.a_doclist.unwrap_or(0);
    if p.b_desc_idx && r.is_pending() {
        let mut eof = false;
        r.i_docid = 0;
        let dl = r.doclist().to_vec();
        let mut it = None;
        let mut n = 0usize;
        doclist_prev(false, &dl, &mut it, &mut r.i_docid, &mut n, &mut eof);
        r.n_offset_list = n;
        r.p_offset_list = it.map(|o| base + o);
    } else {
        let (d, n) = get_varint(r.node(), base);
        r.i_docid = d;
        r.p_offset_list = Some(base + n);
    }
}

/// `fts3SegReaderNextDocid`: advance to the next docid of the current
/// doclist; returns the previous position list as `(offset, length)` in
/// the reader's node (without its terminator).
pub(crate) fn seg_reader_next_docid(p: &Fts3Tab, r: &mut SegReader) -> (usize, usize) {
    let p0 = r.p_offset_list.unwrap_or(0);
    if p.b_desc_idx && r.is_pending() {
        let out = (p0, r.n_offset_list.saturating_sub(1));
        let base = r.a_doclist.unwrap_or(0);
        let dl = r.doclist().to_vec();
        let mut it = Some(p0 - base);
        let mut eof = false;
        let mut n = r.n_offset_list;
        doclist_prev(false, &dl, &mut it, &mut r.i_docid, &mut n, &mut eof);
        r.n_offset_list = n;
        r.p_offset_list = if eof { None } else { it.map(|o| base + o) };
        out
    } else {
        let node = r.a_node.as_deref().unwrap_or(&[]);
        let end = r.a_doclist.unwrap_or(0) + r.n_doclist;
        let mut q = p0;
        let mut c = 0u8;
        while (at(node, q) | c) != 0 {
            c = at(node, q) & 0x80;
            q += 1;
        }
        q += 1;
        let out = (p0, q - p0 - 1);
        // The list may have been edited in place by fts3EvalNearTrim().
        while q < end && at(node, q) == 0 {
            q += 1;
        }
        if q >= end {
            r.p_offset_list = None;
        } else {
            let (d, n) = get_varint_u(node, q);
            r.p_offset_list = Some(q + n);
            r.i_docid = if p.b_desc_idx {
                (r.i_docid as u64).wrapping_sub(d) as i64
            } else {
                (r.i_docid as u64).wrapping_add(d) as i64
            };
        }
        out
    }
}

/// `sqlite3Fts3SegReaderNew`.
pub(crate) fn seg_reader_new(
    i_age: i32,
    b_lookup: bool,
    i_start_leaf: i64,
    i_end_leaf: i64,
    i_end_block: i64,
    root: &[u8],
) -> Result<SegReader> {
    let mut r = SegReader {
        i_idx: i_age,
        b_lookup,
        i_start_block: i_start_leaf,
        i_leaf_end_block: i_end_leaf,
        i_end_block,
        ..SegReader::default()
    };
    if i_start_leaf == 0 {
        if i_end_leaf != 0 {
            return Err(corrupt());
        }
        r.root_only = true;
        r.a_node = Some(root.to_vec());
    } else {
        r.i_current_block = i_start_leaf - 1;
    }
    Ok(r)
}

/// `sqlite3Fts3SegReaderPending`: a reader of the pending terms of index
/// `i_index` equal to (or, `b_prefix`, starting with) `z_term`.
pub(crate) fn seg_reader_pending(
    p: &Fts3Tab,
    i_index: usize,
    z_term: &[u8],
    b_prefix: bool,
) -> Option<SegReader> {
    let h = &p.a_index[i_index].h_pending;
    let mut elems: Vec<(Vec<u8>, Vec<u8>)> = Vec::new();
    let copy = |l: &PendingList| {
        let mut d = l.data.clone();
        d.push(0);
        d
    };
    if b_prefix {
        // The map iterates in term order (fts3CompareElemByTerm).
        for (k, l) in h.iter() {
            if z_term.is_empty() || (k.len() >= z_term.len() && &k[..z_term.len()] == z_term) {
                elems.push((k.clone(), copy(l)));
            }
        }
    } else if let Some(l) = h.get(z_term) {
        elems.push((z_term.to_vec(), copy(l)));
    }
    if elems.is_empty() {
        return None;
    }
    Some(SegReader {
        i_idx: 0x7FFF_FFFF,
        pending: Some((elems, 0)),
        ..SegReader::default()
    })
}

/// `fts3SegReaderCmp`.
pub(crate) fn seg_reader_cmp(l: &SegReader, r: &SegReader) -> i32 {
    let mut rc;
    if l.a_node.is_some() && r.a_node.is_some() {
        let rc2 = l.z_term.len() as i32 - r.z_term.len() as i32;
        rc = if rc2 < 0 {
            memcmp(&l.z_term, &r.z_term, l.z_term.len())
        } else {
            memcmp(&l.z_term, &r.z_term, r.z_term.len())
        };
        if rc == 0 {
            rc = rc2;
        }
    } else {
        rc = i32::from(l.a_node.is_none()) - i32::from(r.a_node.is_none());
    }
    if rc == 0 {
        rc = r.i_idx.wrapping_sub(l.i_idx);
    }
    rc
}

/// `fts3SegReaderDoclistCmp` / `fts3SegReaderDoclistCmpRev`.
fn seg_reader_doclist_cmp(rev: bool, l: &SegReader, r: &SegReader) -> i32 {
    let mut rc = i32::from(l.p_offset_list.is_none()) - i32::from(r.p_offset_list.is_none());
    if rc == 0 {
        if l.i_docid == r.i_docid {
            rc = r.i_idx.wrapping_sub(l.i_idx);
        } else if rev {
            rc = if l.i_docid < r.i_docid { 1 } else { -1 };
        } else {
            rc = if l.i_docid > r.i_docid { 1 } else { -1 };
        }
    }
    rc
}

/// `fts3SegReaderTermCmp`.
pub(crate) fn seg_reader_term_cmp(seg: &SegReader, z_term: &[u8]) -> i32 {
    let mut res = 0;
    if seg.a_node.is_some() {
        let n_term = z_term.len();
        res = if seg.z_term.len() > n_term {
            memcmp(&seg.z_term, z_term, n_term)
        } else {
            memcmp(&seg.z_term, z_term, seg.z_term.len())
        };
        if res == 0 {
            res = seg.z_term.len() as i32 - n_term as i32;
        }
    }
    res
}

/// `fts3SegReaderSort`.
pub(crate) fn seg_reader_sort(
    a: &mut [SegReader],
    n_segment: usize,
    n_suspect: usize,
    cmp: &dyn Fn(&SegReader, &SegReader) -> i32,
) {
    let mut n_suspect = n_suspect;
    if n_suspect == n_segment && n_suspect > 0 {
        n_suspect -= 1;
    }
    let mut i = n_suspect as isize - 1;
    while i >= 0 {
        let mut j = i as usize;
        while j + 1 < n_segment {
            if cmp(&a[j], &a[j + 1]) < 0 {
                break;
            }
            a.swap(j, j + 1);
            j += 1;
        }
        i -= 1;
    }
}

/// The comparator of doclist order for the table.
fn doclist_cmp_fn(p: &Fts3Tab) -> impl Fn(&SegReader, &SegReader) -> i32 {
    let rev = p.b_desc_idx;
    move |l, r| seg_reader_doclist_cmp(rev, l, r)
}

/// `struct Fts3SegFilter`.
#[derive(Debug, Default, Clone)]
pub(crate) struct SegFilter {
    /// `zTerm` / `nTerm` (`None`: NULL).
    pub z_term: Option<Vec<u8>>,
    /// `iCol`.
    pub i_col: i32,
    /// `flags`.
    pub flags: i32,
}

/// `struct Fts3MultiSegReader`.
#[derive(Debug, Default, Clone)]
pub(crate) struct MultiSegReader {
    /// `apSegment` / `nSegment`.
    pub ap_segment: Vec<SegReader>,
    /// `nAdvance`.
    pub n_advance: usize,
    /// `pFilter`.
    pub filter: Option<SegFilter>,
    /// `iColFilter`.
    pub i_col_filter: i32,
    /// `bRestart`.
    pub b_restart: bool,
    /// `bLookup`.
    pub b_lookup: bool,
    /// Output: `zTerm` / `nTerm`.
    pub z_term: Vec<u8>,
    /// Output: `aDoclist` / `nDoclist` (a copy).
    pub a_doclist: Vec<u8>,
}

/// `fts3SegReaderCursor` (fts3.c): add the readers of the segments of
/// `i_level` (and the pending terms when `i_level < 0`) to `csr`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn seg_reader_cursor_add(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_langid: i32,
    i_index: i32,
    i_level: i32,
    z_term: Option<&[u8]>,
    is_prefix: bool,
    is_scan: bool,
    csr: &mut MultiSegReader,
) -> Result<()> {
    if i_level < 0
        && !p.a_index.is_empty()
        && p.i_prev_langid == i_langid
        && let Some(seg) = seg_reader_pending(
            p,
            i_index as usize,
            z_term.unwrap_or(&[]),
            is_prefix || is_scan,
        )
    {
        csr.ap_segment.push(seg);
    }
    if i_level != FTS3_SEGCURSOR_PENDING {
        let r = if i_level < 0 {
            let lo = p.absolute_level(i_langid, i_index, 0);
            let hi = p.absolute_level(i_langid, i_index, FTS3_SEGDIR_MAXLEVEL as i32 - 1);
            p.sql(db, SQL_SELECT_LEVEL_RANGE, &[int(lo), int(hi)])?
        } else {
            let l = p.absolute_level(i_langid, i_index, i_level);
            p.sql(db, SQL_SELECT_LEVEL, &[int(l)])?
        };
        for row in &r.rows {
            let mut i_start_block = v_int(row.get(1));
            let mut i_leaves_end_block = v_int(row.get(2));
            let i_end_block = v_int(row.get(3));
            // sqlite3_column_blob() of an empty blob is NULL.
            let root = v_blob(row.get(4)).filter(|b| !b.is_empty());
            if i_start_block != 0
                && let (Some(term), Some(root)) = (z_term, root.as_deref())
            {
                let mut last = i_leaves_end_block;
                select_leaf(
                    p,
                    db,
                    term,
                    root,
                    Some(&mut i_start_block),
                    if is_prefix { Some(&mut last) } else { None },
                )?;
                if is_prefix {
                    i_leaves_end_block = last;
                }
                if !is_prefix && !is_scan {
                    i_leaves_end_block = i_start_block;
                }
            }
            let seg = seg_reader_new(
                csr.ap_segment.len() as i32 + 1,
                !is_prefix && !is_scan,
                i_start_block,
                i_leaves_end_block,
                i_end_block,
                root.as_deref().unwrap_or(&[]),
            )?;
            csr.ap_segment.push(seg);
        }
    }
    Ok(())
}

/// `sqlite3Fts3SegReaderCursor`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn seg_reader_cursor(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_langid: i32,
    i_index: i32,
    i_level: i32,
    z_term: Option<&[u8]>,
    is_prefix: bool,
    is_scan: bool,
) -> Result<MultiSegReader> {
    let mut csr = MultiSegReader::default();
    seg_reader_cursor_add(
        p, db, i_langid, i_index, i_level, z_term, is_prefix, is_scan, &mut csr,
    )?;
    Ok(csr)
}

/// `fts3ScanInteriorNode`.
fn scan_interior_node(
    z_term: &[u8],
    z_node: &[u8],
    mut pi_first: Option<&mut i64>,
    mut pi_last: Option<&mut i64>,
) -> Result<()> {
    let n_node = z_node.len();
    let mut csr = 0usize;
    let mut is_first_term = true;
    let mut buf: Vec<u8> = Vec::new();
    let (_, n) = get_varint_u(z_node, csr);
    csr += n;
    let (mut i_child, n) = get_varint_u(z_node, csr);
    csr += n;
    if csr > n_node {
        return Err(corrupt());
    }
    while csr < n_node && (pi_first.is_some() || pi_last.is_some()) {
        let mut n_prefix = 0i32;
        if !is_first_term {
            let (v, n) = get_varint32(z_node, csr);
            csr += n;
            n_prefix = v;
            if n_prefix as usize > buf.len() {
                return Err(corrupt());
            }
        }
        is_first_term = false;
        let (n_suffix, n) = get_varint32(z_node, csr);
        csr += n;
        if n_prefix as usize > csr
            || i64::from(n_suffix) > n_node as i64 - csr as i64
            || n_suffix == 0
        {
            return Err(corrupt());
        }
        buf.truncate(n_prefix as usize);
        buf.extend_from_slice(&z_node[csr..csr + n_suffix as usize]);
        csr += n_suffix as usize;
        let n_buffer = buf.len();
        let n_term = z_term.len();
        let cmp = memcmp(z_term, &buf, n_buffer.min(n_term));
        if pi_first.is_some()
            && (cmp < 0 || (cmp == 0 && n_buffer > n_term))
            && let Some(f) = pi_first.take()
        {
            *f = i_child as i64;
        }
        if pi_last.is_some()
            && cmp < 0
            && let Some(l) = pi_last.take()
        {
            *l = i_child as i64;
        }
        i_child = i_child.wrapping_add(1);
    }
    if let Some(f) = pi_first {
        *f = i_child as i64;
    }
    if let Some(l) = pi_last {
        *l = i_child as i64;
    }
    Ok(())
}

/// `FTS3_MAX_BTREE_HEIGHT`.
const FTS3_MAX_BTREE_HEIGHT: i32 = 32;

/// `fts3SelectLeaf`.
fn select_leaf(
    p: &Fts3Tab,
    db: &VtabCtx<'_, '_>,
    z_term: &[u8],
    z_node: &[u8],
    mut pi_leaf: Option<&mut i64>,
    mut pi_leaf2: Option<&mut i64>,
) -> Result<()> {
    let (i_height, _) = get_varint32(z_node, 0);
    if i_height > FTS3_MAX_BTREE_HEIGHT {
        return Err(corrupt());
    }
    scan_interior_node(
        z_term,
        z_node,
        pi_leaf.as_deref_mut(),
        pi_leaf2.as_deref_mut(),
    )?;
    if i_height > 1 {
        if let (Some(a), Some(b)) = (pi_leaf.as_deref(), pi_leaf2.as_deref())
            && *a != *b
        {
            let blk = read_block(p, db, *a)?;
            select_leaf(p, db, z_term, &blk, pi_leaf.as_deref_mut(), None)?;
            pi_leaf = None;
        }
        let id = match (&pi_leaf, &pi_leaf2) {
            (Some(a), _) => **a,
            (None, Some(b)) => **b,
            (None, None) => return Ok(()),
        };
        let blk = read_block(p, db, id)?;
        let (i_new_height, _) = get_varint32(&blk, 0);
        if i_new_height >= i_height {
            return Err(corrupt());
        }
        select_leaf(p, db, z_term, &blk, pi_leaf, pi_leaf2)?;
    }
    Ok(())
}

/// `sqlite3Fts3MsrOvfl`.
pub(crate) fn msr_ovfl(p: &Fts3Tab, db: &VtabCtx<'_, '_>, msr: &MultiSegReader) -> Result<i32> {
    let mut n_ovfl = 0;
    let pgsz = p.n_pgsz;
    for r in &msr.ap_segment {
        if !r.is_pending() && !r.root_only {
            let mut jj = r.i_start_block;
            while jj <= r.i_leaf_end_block {
                let n_blob = read_block(p, db, jj)?.len() as i32;
                if n_blob + 35 > pgsz {
                    n_ovfl += (n_blob + 34) / pgsz;
                }
                jj += 1;
            }
        }
    }
    Ok(n_ovfl)
}

/// `fts3SegReaderStart`.
fn seg_reader_start_term(
    p: &Fts3Tab,
    db: &VtabCtx<'_, '_>,
    csr: &mut MultiSegReader,
    z_term: Option<&[u8]>,
) -> Result<()> {
    let n_seg = csr.ap_segment.len();
    if !csr.b_restart {
        for seg in csr.ap_segment.iter_mut() {
            let mut res = 0;
            loop {
                seg_reader_next(p, db, seg)?;
                match z_term {
                    Some(t) => {
                        res = seg_reader_term_cmp(seg, t);
                        if res >= 0 {
                            break;
                        }
                    }
                    None => break,
                }
            }
            if seg.b_lookup && res != 0 {
                seg_reader_set_eof(seg);
            }
        }
    }
    seg_reader_sort(&mut csr.ap_segment, n_seg, n_seg, &seg_reader_cmp);
    Ok(())
}

/// `sqlite3Fts3SegReaderStart`.
pub(crate) fn seg_reader_start(
    p: &Fts3Tab,
    db: &VtabCtx<'_, '_>,
    csr: &mut MultiSegReader,
    filter: SegFilter,
) -> Result<()> {
    let z = filter.z_term.clone();
    csr.filter = Some(filter);
    seg_reader_start_term(p, db, csr, z.as_deref())
}

/// `sqlite3Fts3MsrIncrStart`.
pub(crate) fn msr_incr_start(
    p: &Fts3Tab,
    db: &VtabCtx<'_, '_>,
    csr: &mut MultiSegReader,
    i_col: i32,
    z_term: &[u8],
) -> Result<()> {
    seg_reader_start_term(p, db, csr, Some(z_term))?;
    let n_segment = csr.ap_segment.len();
    let mut i = 0;
    while i < n_segment {
        let seg = &csr.ap_segment[i];
        if seg.a_node.is_none() || seg_reader_term_cmp(seg, z_term) != 0 {
            break;
        }
        i += 1;
    }
    csr.n_advance = i;
    for k in 0..csr.n_advance {
        seg_reader_first_docid(p, &mut csr.ap_segment[k]);
    }
    let cmp = doclist_cmp_fn(p);
    seg_reader_sort(&mut csr.ap_segment, i, i, &cmp);
    csr.i_col_filter = i_col;
    Ok(())
}

/// `sqlite3Fts3MsrIncrRestart`.
pub(crate) fn msr_incr_restart(csr: &mut MultiSegReader) {
    csr.n_advance = 0;
    csr.b_restart = true;
    for s in csr.ap_segment.iter_mut() {
        s.p_offset_list = None;
        s.n_offset_list = 0;
        s.i_docid = 0;
    }
}

/// `fts3ColumnFilter`: the part of poslist `list[start..start+n]` for
/// column `i_col`, as `(start, n)`; with `b_zero`, anything after it up to
/// the old end is zeroed.
pub(crate) fn column_filter(
    i_col: i32,
    b_zero: bool,
    list: &mut [u8],
    start: usize,
    n: usize,
) -> (usize, usize) {
    let end = start + n;
    let mut p_list = start;
    let mut n_list = n as i64;
    let mut i_current = 0;
    let mut q = start;
    loop {
        let mut c = 0u8;
        while q < end && ((c | at(list, q)) & 0xFE) != 0 {
            c = at(list, q) & 0x80;
            q += 1;
        }
        if i_col == i_current {
            n_list = (q - p_list) as i64;
            break;
        }
        n_list -= (q - p_list) as i64;
        p_list = q;
        if n_list <= 0 {
            break;
        }
        q = p_list + 1;
        let (v, k) = get_varint32(list, q);
        q += k;
        i_current = v;
    }
    let n_list = n_list.max(0) as usize;
    if b_zero && end > p_list + n_list {
        let from = (p_list + n_list).min(end).min(list.len());
        let to = end.min(list.len());
        for b in &mut list[from..to] {
            *b = 0;
        }
    }
    (p_list, n_list)
}

/// `buf[s..s + n]`, reading zeros past its end the way C reads into the
/// `FTS3_NODE_PADDING` after a node: on a corrupt doclist the varint and
/// column-list scans can step past the end of the buffer.
fn padded(buf: &[u8], s: usize, n: usize) -> Vec<u8> {
    (s..s + n).map(|i| at(buf, i)).collect()
}

/// Where a poslist handed out by [`msr_incr_next`] lives in C: in the
/// node buffer of the segment with this `iIdx`, at this offset (`None`:
/// a private copy, `pMsr->aBuffer`).
pub(crate) type PoslistSrc = Option<(i32, usize)>;

/// `sqlite3Fts3MsrIncrNext`: the next docid and its poslist (`None` at
/// EOF).
pub(crate) fn msr_incr_next(
    p: &Fts3Tab,
    msr: &mut MultiSegReader,
) -> Option<(i64, Vec<u8>, PoslistSrc)> {
    let n_merge = msr.n_advance;
    if n_merge == 0 {
        return None;
    }
    let cmp = doclist_cmp_fn(p);
    loop {
        msr.ap_segment[0].p_offset_list?;
        let i_docid = msr.ap_segment[0].i_docid;
        let (off, n) = seg_reader_next_docid(p, &mut msr.ap_segment[0]);
        let mut j = 1;
        while j < n_merge
            && msr.ap_segment[j].p_offset_list.is_some()
            && msr.ap_segment[j].i_docid == i_docid
        {
            seg_reader_next_docid(p, &mut msr.ap_segment[j]);
            j += 1;
        }
        // The reader the poslist came from, before the sort moves it.
        let i_idx = msr.ap_segment[0].i_idx;
        seg_reader_sort(&mut msr.ap_segment, n_merge, j, &cmp);
        // C tests the reader that is first *after* the sort: a poslist is
        // copied to `aBuffer` when that one is the pending-terms reader
        // (whichever reader it came from), else it is used (and edited,
        // by fts3ColumnFilter and fts3EvalNearTrim) in place.
        let pending = msr.ap_segment[0].is_pending();
        let seg = msr.ap_segment.iter_mut().find(|s| s.i_idx == i_idx)?;
        let out = if n > 0 && pending {
            // fts3MsrBufferData: a copy (with its terminator).
            let mut owned = padded(seg.node(), off, n + 1);
            let (mut s, mut nl) = (0usize, n);
            if msr.i_col_filter >= 0 {
                (s, nl) = column_filter(msr.i_col_filter, true, &mut owned, 0, n);
            }
            (nl > 0).then(|| (padded(&owned, s, nl), None))
        } else {
            let (mut s, mut nl) = (off, n);
            if msr.i_col_filter >= 0
                && let Some(node) = seg.a_node.as_mut()
            {
                (s, nl) = column_filter(msr.i_col_filter, true, node, off, n);
            }
            (nl > 0).then(|| (padded(seg.node(), s, nl), Some((i_idx, s))))
        };
        if let Some((list, src)) = out {
            return Some((i_docid, list, src));
        }
    }
}

/// `sqlite3Fts3SegReaderStep`: `Ok(true)` (`SQLITE_ROW`) with the next
/// term and doclist in `csr.z_term` / `csr.a_doclist`, `Ok(false)` at the
/// end.
pub(crate) fn seg_reader_step(
    p: &Fts3Tab,
    db: &VtabCtx<'_, '_>,
    csr: &mut MultiSegReader,
) -> Result<bool> {
    let filter = csr.filter.clone().unwrap_or_default();
    let is_ignore_empty = filter.flags & FTS3_SEGMENT_IGNORE_EMPTY != 0;
    let is_require_pos = filter.flags & FTS3_SEGMENT_REQUIRE_POS != 0;
    let is_col_filter = filter.flags & FTS3_SEGMENT_COLUMN_FILTER != 0;
    let is_prefix = filter.flags & FTS3_SEGMENT_PREFIX != 0;
    let is_scan = filter.flags & FTS3_SEGMENT_SCAN != 0;
    let is_first = filter.flags & FTS3_SEGMENT_FIRST != 0;
    let n_segment = csr.ap_segment.len();
    let cmp = doclist_cmp_fn(p);
    if n_segment == 0 {
        return Ok(false);
    }
    loop {
        for i in 0..csr.n_advance {
            let seg = &mut csr.ap_segment[i];
            if seg.b_lookup {
                seg_reader_set_eof(seg);
            } else {
                seg_reader_next(p, db, seg)?;
            }
        }
        let n_adv = csr.n_advance;
        seg_reader_sort(&mut csr.ap_segment, n_segment, n_adv, &seg_reader_cmp);
        csr.n_advance = 0;
        if csr.ap_segment[0].a_node.is_none() {
            return Ok(false);
        }
        csr.z_term = csr.ap_segment[0].z_term.clone();
        let n_term = csr.z_term.len();
        if let Some(ft) = &filter.z_term
            && !is_scan
            && (n_term < ft.len()
                || (!is_prefix && n_term > ft.len())
                || memcmp(&csr.z_term, ft, ft.len()) != 0)
        {
            return Ok(false);
        }
        let mut n_merge = 1;
        while n_merge < n_segment
            && csr.ap_segment[n_merge].a_node.is_some()
            && csr.ap_segment[n_merge].z_term == csr.z_term
        {
            n_merge += 1;
        }
        let mut row = false;
        if n_merge == 1
            && !is_ignore_empty
            && !is_first
            && (!p.b_desc_idx || !csr.ap_segment[0].is_pending())
        {
            csr.a_doclist = csr.ap_segment[0].doclist().to_vec();
            row = true;
        } else {
            let mut out: Vec<u8> = Vec::new();
            let mut i_prev: i64 = 0;
            for i in 0..n_merge {
                seg_reader_first_docid(p, &mut csr.ap_segment[i]);
            }
            seg_reader_sort(&mut csr.ap_segment, n_merge, n_merge, &cmp);
            while csr.ap_segment[0].p_offset_list.is_some() {
                let i_docid = csr.ap_segment[0].i_docid;
                let (off, n) = seg_reader_next_docid(p, &mut csr.ap_segment[0]);
                let mut list: Vec<u8> = csr.ap_segment[0].node()[off..off + n].to_vec();
                let mut j = 1;
                while j < n_merge
                    && csr.ap_segment[j].p_offset_list.is_some()
                    && csr.ap_segment[j].i_docid == i_docid
                {
                    seg_reader_next_docid(p, &mut csr.ap_segment[j]);
                    j += 1;
                }
                if is_col_filter {
                    let n0 = list.len();
                    let (s, k) = column_filter(filter.i_col, false, &mut list, 0, n0);
                    list = list[s..s + k].to_vec();
                }
                if !is_ignore_empty || !list.is_empty() {
                    let i_delta = if p.b_desc_idx && !out.is_empty() {
                        if i_prev <= i_docid {
                            return Err(corrupt());
                        }
                        (i_prev as u64).wrapping_sub(i_docid as u64) as i64
                    } else {
                        if !out.is_empty() && i_prev >= i_docid {
                            return Err(corrupt());
                        }
                        (i_docid as u64).wrapping_sub(i_prev as u64) as i64
                    };
                    if is_first {
                        let n_write = first_filter(i_delta, &list, &mut out);
                        if n_write != 0 {
                            i_prev = i_docid;
                        }
                    } else {
                        put_varint(&mut out, i_delta);
                        i_prev = i_docid;
                        if is_require_pos {
                            out.extend_from_slice(&list);
                            out.push(0);
                        }
                    }
                }
                seg_reader_sort(&mut csr.ap_segment, n_merge, j, &cmp);
            }
            if !out.is_empty() {
                csr.a_doclist = out;
                row = true;
            }
        }
        csr.n_advance = n_merge;
        if row {
            return Ok(true);
        }
    }
}
