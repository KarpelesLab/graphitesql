//! fts3_write.c: the segment writer (`SegmentWriter` / `SegmentNode`),
//! segment merges (`fts3SegmentMerge`, `fts3PromoteSegments`), the
//! pending-terms flush and `optimize`.

use super::io::*;
use super::segment::*;
use super::table::Fts3Tab;
use super::write::*;
use super::*;
use crate::error::Result;
use crate::value::{Text, Value};
use crate::vm::codegen::vtab::VtabCtx;
use alloc::format;
use alloc::vec;
use alloc::vec::Vec;

fn int(v: i64) -> Value {
    Value::Integer(v)
}

/// `fts3WriteSegment`: `REPLACE INTO %_segments(blockid, block)` (a
/// `None` block binds NULL, the appendable-segment marker).
pub(crate) fn write_segment(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_block: i64,
    z: Option<&[u8]>,
) -> Result<()> {
    let b = match z {
        Some(z) => Value::Blob(z.to_vec()),
        None => Value::Null,
    };
    p.sql(db, SQL_INSERT_SEGMENTS, &[int(i_block), b])?;
    Ok(())
}

/// `sqlite3Fts3MaxLevel`.
pub(crate) fn max_level(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>) -> Result<i32> {
    let r = p.sql(db, SQL_SELECT_MXLEVEL, &[])?;
    Ok(v_int(first(&r)) as i32)
}

/// `fts3WriteSegdir`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn write_segdir(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_level: i64,
    i_idx: i32,
    i_start_block: i64,
    i_leaf_end_block: i64,
    i_end_block: i64,
    n_leaf_data: i64,
    root: &[u8],
) -> Result<()> {
    let end = if n_leaf_data == 0 {
        int(i_end_block)
    } else {
        Value::Text(Text::from_bytes(
            format!("{i_end_block} {n_leaf_data}").into_bytes(),
        ))
    };
    p.sql(
        db,
        SQL_INSERT_SEGDIR,
        &[
            int(i_level),
            int(i64::from(i_idx)),
            int(i_start_block),
            int(i_leaf_end_block),
            end,
            Value::Blob(root.to_vec()),
        ],
    )?;
    Ok(())
}

/// `fts3PrefixCompress`.
pub(crate) fn prefix_compress(prev: &[u8], next: &[u8]) -> usize {
    let mut n = 0;
    while n < prev.len() && n < next.len() && prev[n] == next[n] {
        n += 1;
    }
    n
}

/// `struct SegmentNode` (an interior node being built), in the writer's
/// arena.
#[derive(Debug, Default)]
struct SegNode {
    parent: Option<usize>,
    right: Option<usize>,
    leftmost: usize,
    n_entry: i32,
    /// `zTerm` (`None`: NULL, no term added yet).
    z_term: Option<Vec<u8>>,
    /// `aData` (the first `1 + FTS3_VARINT_MAX` bytes are reserved for
    /// the height and left-child pointer).
    data: Vec<u8>,
}

/// `struct SegmentWriter`.
#[derive(Debug, Default)]
pub(crate) struct SegmentWriter {
    nodes: Vec<SegNode>,
    /// `pTree`.
    tree: Option<usize>,
    /// `iFirst`.
    i_first: i64,
    /// `iFree`.
    i_free: i64,
    /// `zTerm` / `nTerm`.
    z_term: Vec<u8>,
    /// `aData` / `nData`.
    data: Vec<u8>,
    /// `nLeafData`.
    pub n_leaf_data: i64,
}

impl SegmentWriter {
    fn new_node(&mut self) -> usize {
        self.nodes.push(SegNode {
            data: vec![0; 1 + FTS3_VARINT_MAX],
            ..SegNode::default()
        });
        self.nodes.len() - 1
    }

    /// `fts3NodeAddTerm`.
    fn node_add_term(
        &mut self,
        n_node_size: i32,
        pp_tree: &mut Option<usize>,
        z_term: &[u8],
    ) -> Result<()> {
        if let Some(t) = *pp_tree {
            let node = &mut self.nodes[t];
            let n_data = node.data.len();
            let prev = node.z_term.as_deref().unwrap_or(&[]);
            let n_prefix = prefix_compress(prev, z_term);
            let n_suffix = z_term.len() as i64 - n_prefix as i64;
            if n_suffix <= 0 {
                return Err(corrupt());
            }
            let n_req = n_data
                + varint_len(n_prefix as u64)
                + varint_len(n_suffix as u64)
                + n_suffix as usize;
            if n_req as i64 <= i64::from(n_node_size) || node.z_term.is_none() {
                if node.z_term.is_some() {
                    put_varint(&mut node.data, n_prefix as i64);
                }
                put_varint(&mut node.data, n_suffix);
                node.data.extend_from_slice(&z_term[n_prefix..]);
                node.n_entry += 1;
                node.z_term = Some(z_term.to_vec());
                return Ok(());
            }
        }
        // A new node (a right-sibling of the current one).
        let new = self.new_node();
        if let Some(t) = *pp_tree {
            let mut parent = self.nodes[t].parent;
            let rc = self.node_add_term(n_node_size, &mut parent, z_term);
            if self.nodes[t].parent.is_none() {
                self.nodes[t].parent = parent;
            }
            self.nodes[t].right = Some(new);
            self.nodes[new].leftmost = self.nodes[t].leftmost;
            self.nodes[new].parent = parent;
            *pp_tree = Some(new);
            rc
        } else {
            self.nodes[new].leftmost = new;
            let mut pn = Some(new);
            let rc = self.node_add_term(n_node_size, &mut pn, z_term);
            *pp_tree = Some(new);
            rc
        }
    }

    /// `fts3TreeFinishNode`: the node image (from `nStart`).
    fn finish_node(&mut self, n: usize, i_height: i32, i_left_child: i64) -> usize {
        let n_start = FTS3_VARINT_MAX - varint_len(i_left_child as u64);
        let d = &mut self.nodes[n].data;
        d[n_start] = i_height as u8;
        put_varint_at(d, n_start + 1, i_left_child);
        n_start
    }
}

/// `fts3NodeWrite`: write the nodes of the level of `tree` and the levels
/// above; returns `(iLast, root image)`.
#[allow(clippy::too_many_arguments)]
fn node_write(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    w: &mut SegmentWriter,
    tree: usize,
    i_height: i32,
    i_leaf: i64,
    i_free: i64,
) -> Result<(i64, Vec<u8>)> {
    match w.nodes[tree].parent {
        None => {
            let n_start = w.finish_node(tree, i_height, i_leaf);
            Ok((i_free - 1, w.nodes[tree].data[n_start..].to_vec()))
        }
        Some(parent) => {
            let mut i_next_free = i_free;
            let mut i_next_leaf = i_leaf;
            let mut it = Some(w.nodes[tree].leftmost);
            while let Some(n) = it {
                let n_start = w.finish_node(n, i_height, i_next_leaf);
                let img = w.nodes[n].data[n_start..].to_vec();
                write_segment(p, db, i_next_free, Some(&img))?;
                i_next_free += 1;
                i_next_leaf += i64::from(w.nodes[n].n_entry) + 1;
                it = w.nodes[n].right;
            }
            node_write(p, db, w, parent, i_height + 1, i_free, i_next_free)
        }
    }
}

/// `fts3SegWriterAdd`.
pub(crate) fn seg_writer_add(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    pw: &mut Option<SegmentWriter>,
    z_term: &[u8],
    a_doclist: &[u8],
) -> Result<()> {
    if pw.is_none() {
        // `sqlite3_malloc64(p->nNodeSize)` of a page size an ignored
        // `PRAGMA page_size` left at 0 (see `Fts3AuthStmts::pgsz_ignored`).
        if p.auth.pgsz_ignored {
            return Err(crate::error::Error::Error(String::from("out of memory")));
        }
        let mut w = SegmentWriter::default();
        let r = p.sql(db, SQL_NEXT_SEGMENTS_ID, &[])?;
        if !r.rows.is_empty() {
            w.i_free = v_int(first(&r));
            w.i_first = w.i_free;
        }
        *pw = Some(w);
    }
    let w = pw.as_mut().expect("writer");
    let n_term = z_term.len();
    let n_doclist = a_doclist.len();
    let mut n_prefix = prefix_compress(&w.z_term, z_term);
    let mut n_suffix = n_term as i64 - n_prefix as i64;
    if n_suffix <= 0 {
        return Err(corrupt());
    }
    let mut n_req = (varint_len(n_prefix as u64)
        + varint_len(n_suffix as u64)
        + n_suffix as usize
        + varint_len(n_doclist as u64)
        + n_doclist) as i64;
    if !w.data.is_empty() && w.data.len() as i64 + n_req > i64::from(p.n_node_size) {
        // The current leaf node is full: write it out.
        if w.i_free == LARGEST_INT64 {
            return Err(corrupt());
        }
        let i_blk = w.i_free;
        w.i_free += 1;
        let data = core::mem::take(&mut w.data);
        write_segment(p, db, i_blk, Some(&data))?;
        p.n_leaf_add = p.n_leaf_add.wrapping_add(1);
        let w = pw.as_mut().expect("writer");
        let mut tree = w.tree;
        w.node_add_term(p.n_node_size, &mut tree, &z_term[..n_prefix + 1])?;
        w.tree = tree;
        w.z_term.clear();
        n_prefix = 0;
        n_suffix = n_term as i64;
        n_req = (1 + varint_len(n_term as u64) + n_term + varint_len(n_doclist as u64) + n_doclist)
            as i64;
    }
    let w = pw.as_mut().expect("writer");
    w.n_leaf_data += n_req;
    put_varint(&mut w.data, n_prefix as i64);
    put_varint(&mut w.data, n_suffix);
    w.data.extend_from_slice(&z_term[n_prefix..]);
    put_varint(&mut w.data, n_doclist as i64);
    w.data.extend_from_slice(a_doclist);
    w.z_term = z_term.to_vec();
    Ok(())
}

/// `fts3SegWriterFlush`.
pub(crate) fn seg_writer_flush(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    w: &mut SegmentWriter,
    i_level: i64,
    i_idx: i32,
) -> Result<()> {
    let r = if let Some(tree) = w.tree {
        let i_last_leaf = w.i_free;
        let blk = w.i_free;
        w.i_free += 1;
        let data = w.data.clone();
        write_segment(p, db, blk, Some(&data))?;
        let (i_first, i_free) = (w.i_first, w.i_free);
        let (i_last, root) = node_write(p, db, w, tree, 1, i_first, i_free)?;
        write_segdir(
            p,
            db,
            i_level,
            i_idx,
            w.i_first,
            i_last_leaf,
            i_last,
            w.n_leaf_data,
            &root,
        )
    } else {
        let data = w.data.clone();
        write_segdir(p, db, i_level, i_idx, 0, 0, 0, w.n_leaf_data, &data)
    };
    p.n_leaf_add = p.n_leaf_add.wrapping_add(1);
    r
}

/// `fts3SegmentMaxLevel`.
fn segment_max_level(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_langid: i32,
    i_index: i32,
) -> Result<i64> {
    let lo = p.absolute_level(i_langid, i_index, 0);
    let hi = p.absolute_level(i_langid, i_index, FTS3_SEGDIR_MAXLEVEL as i32 - 1);
    let r = p.sql(db, SQL_SELECT_SEGDIR_MAX_LEVEL, &[int(lo), int(hi)])?;
    Ok(v_int(first(&r)))
}

/// `fts3SegmentIsMaxLevel`.
pub(crate) fn segment_is_max_level(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_abs_level: i64,
) -> Result<bool> {
    let hi = ((i_abs_level as u64 / FTS3_SEGDIR_MAXLEVEL as u64) + 1) * FTS3_SEGDIR_MAXLEVEL as u64;
    let r = p.sql(
        db,
        SQL_SELECT_SEGDIR_MAX_LEVEL,
        &[int(i_abs_level + 1), int(hi as i64)],
    )?;
    Ok(matches!(first(&r), Some(Value::Null)))
}

/// `fts3DeleteSegment`.
pub(crate) fn delete_segment(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    seg: &SegReader,
) -> Result<()> {
    if seg.i_start_block != 0 {
        p.sql(
            db,
            SQL_DELETE_SEGMENTS_RANGE,
            &[int(seg.i_start_block), int(seg.i_end_block)],
        )?;
    }
    Ok(())
}

/// `fts3DeleteSegdir`.
fn delete_segdir(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_langid: i32,
    i_index: i32,
    i_level: i32,
    segs: &[SegReader],
) -> Result<()> {
    for s in segs {
        delete_segment(p, db, s)?;
    }
    if i_level == FTS3_SEGCURSOR_ALL {
        let lo = p.absolute_level(i_langid, i_index, 0);
        let hi = p.absolute_level(i_langid, i_index, FTS3_SEGDIR_MAXLEVEL as i32 - 1);
        p.sql(db, SQL_DELETE_SEGDIR_RANGE, &[int(lo), int(hi)])?;
    } else {
        let l = p.absolute_level(i_langid, i_index, i_level);
        p.sql(db, SQL_DELETE_SEGDIR_LEVEL, &[int(l)])?;
    }
    Ok(())
}

/// `fts3ReadEndBlockField`: `(iEndBlock, nByte)` of an `end_block` value.
pub(crate) fn read_end_block_field(v: Option<&Value>) -> (i64, i64) {
    let mut end_block = 0i64;
    let mut n_byte = 0i64;
    let Some(z) = value_text(v.unwrap_or(&Value::Null)) else {
        return (end_block, n_byte);
    };
    let at = |i: usize| z.get(i).copied().unwrap_or(0);
    let mut i = 0;
    let mut i_val: u64 = 0;
    while at(i).is_ascii_digit() {
        i_val = i_val.wrapping_mul(10).wrapping_add(u64::from(at(i) - b'0'));
        i += 1;
    }
    end_block = i_val as i64;
    while at(i) == b' ' {
        i += 1;
    }
    i_val = 0;
    let mut i_mul: i64 = 1;
    if at(i) == b'-' {
        i += 1;
        i_mul = -1;
    }
    while at(i).is_ascii_digit() {
        i_val = i_val * 10 + u64::from(at(i) - b'0');
        if i_val > FTS3_MAX_LEAFDATA {
            return (end_block, SMALLEST_INT64);
        }
        i += 1;
    }
    n_byte = (i_val as i64).wrapping_mul(i_mul);
    (end_block, n_byte)
}

/// `FTS3_MAX_LEAFDATA`.
const FTS3_MAX_LEAFDATA: u64 = 1 << 48;

/// `fts3PromoteSegments`.
pub(crate) fn promote_segments(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_abs_level: i64,
    n_byte: i64,
) -> Result<()> {
    let i_last = (i_abs_level / FTS3_SEGDIR_MAXLEVEL + 1) * FTS3_SEGDIR_MAXLEVEL - 1;
    let n_limit = (n_byte * 3) / 2;
    let r = p.sql(
        db,
        SQL_SELECT_LEVEL_RANGE2,
        &[int(i_abs_level + 1), int(i_last)],
    )?;
    let mut b_ok = false;
    for row in &r.rows {
        let (_, n_size) = read_end_block_field(row.get(2));
        if n_size <= 0 || n_size > n_limit {
            b_ok = false;
            break;
        }
        b_ok = true;
    }
    if b_ok {
        let mut i_idx = 0i64;
        // The rows of levels >= iAbsLevel (the statement sorts them before
        // the first is returned, so the updates do not disturb the scan).
        let r = p.sql(
            db,
            SQL_SELECT_LEVEL_RANGE2,
            &[int(i_abs_level), int(i_last)],
        )?;
        for row in &r.rows {
            let lvl = i64::from(v_int(row.first()) as i32);
            let idx = i64::from(v_int(row.get(1)) as i32);
            p.sql(db, SQL_UPDATE_LEVEL_IDX, &[int(i_idx), int(lvl), int(idx)])?;
            i_idx += 1;
        }
        p.sql(db, SQL_UPDATE_LEVEL, &[int(i_abs_level)])?;
    }
    Ok(())
}

/// `fts3SegmentMerge`: `Ok(false)` for `SQLITE_DONE` (nothing to merge).
pub(crate) fn segment_merge(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_langid: i32,
    i_index: i32,
    i_level: i32,
) -> Result<bool> {
    let mut csr = seg_reader_cursor(p, db, i_langid, i_index, i_level, None, true, false)?;
    if csr.ap_segment.is_empty() {
        return Ok(true);
    }
    let mut i_max_level = 0i64;
    if i_level != FTS3_SEGCURSOR_PENDING {
        i_max_level = segment_max_level(p, db, i_langid, i_index)?;
    }
    let i_new_level;
    let mut i_idx = 0;
    let b_ignore_empty;
    if i_level == FTS3_SEGCURSOR_ALL {
        if csr.ap_segment.len() == 1 && !csr.ap_segment[0].is_pending() {
            return Ok(false);
        }
        i_new_level = i_max_level;
        b_ignore_empty = true;
    } else {
        i_new_level = p.absolute_level(i_langid, i_index, i_level + 1);
        i_idx = allocate_segdir_idx(p, db, i_langid, i_index, i_level + 1)?;
        b_ignore_empty = i_level != FTS3_SEGCURSOR_PENDING && i_new_level > i_max_level;
    }
    let filter = SegFilter {
        z_term: None,
        i_col: 0,
        flags: FTS3_SEGMENT_REQUIRE_POS
            | if b_ignore_empty {
                FTS3_SEGMENT_IGNORE_EMPTY
            } else {
                0
            },
    };
    seg_reader_start(p, db, &mut csr, filter)?;
    let mut writer: Option<SegmentWriter> = None;
    while seg_reader_step(p, db, &mut csr)? {
        let term = core::mem::take(&mut csr.z_term);
        let dl = core::mem::take(&mut csr.a_doclist);
        seg_writer_add(p, db, &mut writer, &term, &dl)?;
        csr.z_term = term;
    }
    if i_level != FTS3_SEGCURSOR_PENDING {
        let segs = core::mem::take(&mut csr.ap_segment);
        delete_segdir(p, db, i_langid, i_index, i_level, &segs)?;
    }
    if let Some(w) = writer.as_mut() {
        seg_writer_flush(p, db, w, i_new_level, i_idx)?;
        if i_level == FTS3_SEGCURSOR_PENDING || i_new_level < i_max_level {
            let n = w.n_leaf_data;
            promote_segments(p, db, i_new_level, n)?;
        }
    }
    Ok(true)
}

/// `sqlite3Fts3PendingTermsFlush`.
pub(crate) fn pending_terms_flush(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>) -> Result<()> {
    for i in 0..p.n_index {
        let lang = p.i_prev_langid;
        segment_merge(p, db, lang, i, FTS3_SEGCURSOR_PENDING)?;
    }
    if p.b_has_stat != 0 && p.n_autoincrmerge == 0xff && p.n_leaf_add > 0 {
        let r = p.sql(db, SQL_SELECT_STAT, &[int(2)])?;
        if let Some(v) = first(&r) {
            p.n_autoincrmerge = v_int(Some(v)) as i32;
            if p.n_autoincrmerge == 1 {
                p.n_autoincrmerge = 8;
            }
        } else {
            p.n_autoincrmerge = 0;
        }
    }
    pending_terms_clear(p);
    Ok(())
}

/// `fts3DoOptimize`: `Ok(false)` for `SQLITE_DONE` (with `b_return_done`).
pub(crate) fn do_optimize(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    b_return_done: bool,
) -> Result<bool> {
    pending_terms_flush(p, db)?;
    let mut b_seen_done = false;
    let r = p.sql(
        db,
        SQL_SELECT_ALL_LANGID,
        &[int(i64::from(p.i_prev_langid)), int(i64::from(p.n_index))],
    )?;
    for row in &r.rows {
        let i_langid = v_int(row.first()) as i32;
        for i in 0..p.n_index {
            if !segment_merge(p, db, i_langid, i, FTS3_SEGCURSOR_ALL)? {
                b_seen_done = true;
            }
        }
    }
    Ok(!(b_return_done && b_seen_done))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn end_block_field() {
        let t = |s: &str| Value::Text(Text::from_bytes(s.as_bytes().to_vec()));
        assert_eq!(read_end_block_field(Some(&t("12 345"))), (12, 345));
        assert_eq!(read_end_block_field(Some(&t("7 -9"))), (7, -9));
        assert_eq!(read_end_block_field(Some(&Value::Integer(5))), (5, 0));
    }
}
