//! fts3_write.c: incremental merges (`sqlite3Fts3Incrmerge`, the
//! `merge=A,B` command and automerge), appendable segments, and the
//! truncation of partly merged input segments.

use super::io::*;
use super::merge::{
    delete_segment, prefix_compress, promote_segments, read_end_block_field, segment_is_max_level,
    write_segdir, write_segment,
};
use super::segment::*;
use super::table::Fts3Tab;
use super::write::read_block;
use super::*;
use crate::error::Result;
use crate::value::Value;
use crate::vm::codegen::vtab::VtabCtx;
use alloc::vec::Vec;

/// `FTS_MAX_APPENDABLE_HEIGHT`.
const FTS_MAX_APPENDABLE_HEIGHT: usize = 16;

fn int(v: i64) -> Value {
    Value::Integer(v)
}

/// `struct NodeWriter`.
#[derive(Debug, Default, Clone)]
struct NodeWriter {
    /// `iBlock`.
    i_block: i64,
    /// `key`.
    key: Vec<u8>,
    /// `block` (`None`: never allocated).
    block: Option<Vec<u8>>,
}

impl NodeWriter {
    fn block_n(&self) -> usize {
        self.block.as_ref().map_or(0, Vec::len)
    }
}

/// `struct IncrmergeWriter`.
#[derive(Debug, Default)]
struct IncrmergeWriter {
    n_leaf_est: i64,
    n_work: i64,
    i_abs_level: i64,
    i_idx: i32,
    i_start: i64,
    i_end: i64,
    n_leaf_data: i64,
    b_no_leaf_data: bool,
    a_node_writer: [NodeWriter; FTS_MAX_APPENDABLE_HEIGHT],
}

/// `struct NodeReader`.
#[derive(Debug, Default)]
struct NodeReader<'a> {
    /// `aNode` (`None` at EOF).
    a_node: Option<&'a [u8]>,
    i_off: usize,
    i_child: i64,
    term: Vec<u8>,
    /// `aDoclist` / `nDoclist`.
    doclist: (usize, usize),
}

impl<'a> NodeReader<'a> {
    /// `nodeReaderInit`.
    fn init(a_node: Option<&'a [u8]>) -> Result<NodeReader<'a>> {
        let mut r = NodeReader {
            a_node,
            ..NodeReader::default()
        };
        if let Some(n) = a_node {
            if !n.is_empty() && n[0] != 0 {
                let (c, k) = get_varint(n, 1);
                r.i_child = c;
                r.i_off = 1 + k;
            } else {
                r.i_off = 1;
            }
            r.next()?;
        } else {
            r.i_off = 1;
        }
        Ok(r)
    }

    /// `nodeReaderNext`.
    fn next(&mut self) -> Result<()> {
        let Some(node) = self.a_node else {
            return Ok(());
        };
        let b_first = self.term.is_empty();
        if self.i_child != 0 && !b_first {
            self.i_child += 1;
        }
        if self.i_off >= node.len() {
            self.a_node = None;
        } else {
            let mut n_prefix = 0;
            if !b_first {
                let (v, k) = get_varint32(node, self.i_off);
                self.i_off += k;
                n_prefix = v as usize;
            }
            let (n_suffix, k) = get_varint32(node, self.i_off);
            self.i_off += k;
            let n_suffix = n_suffix as usize;
            if n_prefix > self.term.len()
                || n_suffix as i64 > node.len() as i64 - self.i_off as i64
                || n_suffix == 0
            {
                return Err(corrupt());
            }
            self.term.truncate(n_prefix);
            self.term
                .extend_from_slice(&node[self.i_off..self.i_off + n_suffix]);
            self.i_off += n_suffix;
            if self.i_child == 0 {
                let (nd, k) = get_varint32(node, self.i_off);
                self.i_off += k;
                let nd = nd as usize;
                if (node.len() as i64 - self.i_off as i64) < nd as i64 {
                    return Err(corrupt());
                }
                self.doclist = (self.i_off, nd);
                self.i_off += nd;
            }
        }
        Ok(())
    }

    fn doclist(&self) -> &'a [u8] {
        match self.a_node {
            Some(n) => &n[self.doclist.0..self.doclist.0 + self.doclist.1],
            None => &[],
        }
    }
}

/// `fts3IncrmergeCsr`.
fn incrmerge_csr(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_abs_level: i64,
    n_seg: usize,
) -> Result<MultiSegReader> {
    let mut csr = MultiSegReader::default();
    let r = p.sql(db, SQL_SELECT_LEVEL, &[int(i_abs_level)])?;
    for (i, row) in r.rows.iter().enumerate() {
        if i >= n_seg {
            break;
        }
        let root = v_blob(row.get(4)).filter(|b| !b.is_empty());
        let seg = seg_reader_new(
            i as i32,
            false,
            v_int(row.get(1)),
            v_int(row.get(2)),
            v_int(row.get(3)),
            root.as_deref().unwrap_or(&[]),
        )?;
        csr.ap_segment.push(seg);
    }
    Ok(csr)
}

/// `fts3IncrmergePush`.
fn incrmerge_push(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    w: &mut IncrmergeWriter,
    z_term: &[u8],
) -> Result<()> {
    let n_node_size = p.n_node_size as usize;
    let mut i_ptr = w.a_node_writer[0].i_block;
    for i_layer in 1..FTS_MAX_APPENDABLE_HEIGHT {
        let mut i_next_ptr = 0i64;
        let node = &mut w.a_node_writer[i_layer];
        let n_prefix = prefix_compress(&node.key, z_term);
        let n_suffix = z_term.len() as i64 - n_prefix as i64;
        if n_suffix <= 0 {
            return Err(corrupt());
        }
        let n_space = varint_len(n_prefix as u64) + varint_len(n_suffix as u64) + n_suffix as usize;
        if node.key.is_empty() || node.block_n() + n_space <= n_node_size {
            let blk = node.block.get_or_insert_with(Vec::new);
            if blk.is_empty() {
                blk.push(i_layer as u8);
                put_varint(blk, i_ptr);
            }
            if !node.key.is_empty() {
                put_varint(blk, n_prefix as i64);
            }
            put_varint(blk, n_suffix);
            blk.extend_from_slice(&z_term[n_prefix..]);
            node.key = z_term.to_vec();
        } else {
            let blk = node.block.clone().unwrap_or_default();
            let i_block = node.i_block;
            write_segment(p, db, i_block, Some(&blk))?;
            let node = &mut w.a_node_writer[i_layer];
            let b = node.block.get_or_insert_with(Vec::new);
            b.clear();
            b.push(i_layer as u8);
            put_varint(b, i_ptr + 1);
            i_next_ptr = node.i_block;
            node.i_block += 1;
            node.key.clear();
        }
        if i_next_ptr == 0 {
            return Ok(());
        }
        i_ptr = i_next_ptr;
    }
    Err(corrupt())
}

/// `fts3AppendToNode`.
fn append_to_node(
    node: &mut Vec<u8>,
    prev: &mut Vec<u8>,
    z_term: &[u8],
    doclist: Option<&[u8]>,
) -> Result<()> {
    let b_first = prev.is_empty();
    let n_prefix = prefix_compress(prev, z_term);
    let n_suffix = z_term.len() as i64 - n_prefix as i64;
    if n_suffix <= 0 {
        return Err(corrupt());
    }
    *prev = z_term.to_vec();
    if !b_first {
        put_varint(node, n_prefix as i64);
    }
    put_varint(node, n_suffix);
    node.extend_from_slice(&z_term[n_prefix..]);
    if let Some(d) = doclist {
        put_varint(node, d.len() as i64);
        node.extend_from_slice(d);
    }
    Ok(())
}

/// `fts3IncrmergeAppend`.
fn incrmerge_append(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    w: &mut IncrmergeWriter,
    z_term: &[u8],
    a_doclist: &[u8],
) -> Result<()> {
    let n_term = z_term.len();
    let n_doclist = a_doclist.len();
    let leaf = &w.a_node_writer[0];
    let n_prefix = prefix_compress(&leaf.key, z_term);
    let n_suffix = n_term as i64 - n_prefix as i64;
    if n_suffix <= 0 {
        return Err(corrupt());
    }
    let mut n_space = (varint_len(n_prefix as u64)
        + varint_len(n_suffix as u64)
        + n_suffix as usize
        + varint_len(n_doclist as u64)
        + n_doclist) as i64;
    if leaf.block_n() > 0
        && leaf.block_n() as i64 + n_space > i64::from(p.n_node_size)
        && leaf.i_block < w.i_start + w.n_leaf_est
    {
        let blk = leaf.block.clone().unwrap_or_default();
        let i_block = leaf.i_block;
        write_segment(p, db, i_block, Some(&blk))?;
        w.n_work += 1;
        incrmerge_push(p, db, w, &z_term[..n_prefix + 1])?;
        let leaf = &mut w.a_node_writer[0];
        leaf.i_block += 1;
        leaf.key.clear();
        if let Some(b) = leaf.block.as_mut() {
            b.clear();
        }
        n_space =
            (1 + varint_len(n_term as u64) + n_term + varint_len(n_doclist as u64) + n_doclist)
                as i64;
    }
    w.n_leaf_data += n_space;
    let leaf = &mut w.a_node_writer[0];
    let blk = leaf.block.get_or_insert_with(Vec::new);
    if blk.is_empty() {
        blk.push(0);
    }
    append_to_node(blk, &mut leaf.key, z_term, Some(a_doclist))
}

/// `fts3IncrmergeRelease`: flush the outstanding nodes and write the
/// `%_segdir` record.
fn incrmerge_release(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    w: &mut IncrmergeWriter,
) -> Result<()> {
    let mut i_root: isize = FTS_MAX_APPENDABLE_HEIGHT as isize - 1;
    while i_root >= 0 {
        if w.a_node_writer[i_root as usize].block_n() > 0 {
            break;
        }
        i_root -= 1;
    }
    if i_root < 0 {
        return Ok(());
    }
    if i_root == 0 {
        // A synthetic root node pointing at the single leaf.
        let i_leaf = w.a_node_writer[0].i_block;
        let b = w.a_node_writer[1].block.get_or_insert_with(Vec::new);
        b.clear();
        b.push(0x01);
        put_varint(b, i_leaf);
        i_root = 1;
    }
    let i_root = i_root as usize;
    for i in 0..i_root {
        let node = &w.a_node_writer[i];
        if node.block_n() > 0 {
            let blk = node.block.clone().unwrap_or_default();
            let ib = node.i_block;
            write_segment(p, db, ib, Some(&blk))?;
        }
    }
    let root = w.a_node_writer[i_root].block.clone().unwrap_or_default();
    write_segdir(
        p,
        db,
        w.i_abs_level + 1,
        w.i_idx,
        w.i_start,
        w.a_node_writer[0].i_block,
        w.i_end,
        if w.b_no_leaf_data { 0 } else { w.n_leaf_data },
        &root,
    )
}

/// `fts3TermCmp`.
fn term_cmp(l: &[u8], r: &[u8]) -> i32 {
    let n = l.len().min(r.len());
    let mut res = if n > 0 { memcmp(l, r, n) } else { 0 };
    if res == 0 {
        res = l.len() as i32 - r.len() as i32;
    }
    res
}

/// `fts3IsAppendable`.
fn is_appendable(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>, i_end: i64) -> Result<bool> {
    let r = p.sql(db, SQL_SEGMENT_IS_APPENDABLE, &[int(i_end)])?;
    Ok(!r.rows.is_empty())
}

/// `fts3IncrmergeLoad`.
fn incrmerge_load(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_abs_level: i64,
    i_idx: i32,
    z_key: &[u8],
    w: &mut IncrmergeWriter,
) -> Result<()> {
    let r = p.sql(
        db,
        SQL_SELECT_SEGDIR,
        &[int(i_abs_level + 1), int(i64::from(i_idx))],
    )?;
    let Some(row) = r.rows.first() else {
        return Ok(());
    };
    let i_start = v_int(row.get(1));
    let i_leaf_end = v_int(row.get(2));
    let (i_end, n_leaf_data) = read_end_block_field(row.get(3));
    w.n_leaf_data = n_leaf_data;
    if w.n_leaf_data == SMALLEST_INT64 {
        w.n_leaf_data = 0;
        return Err(corrupt());
    }
    if w.n_leaf_data < 0 {
        w.n_leaf_data = -w.n_leaf_data;
    }
    w.b_no_leaf_data = w.n_leaf_data == 0;
    let Some(a_root) = v_blob(row.get(4)).filter(|b| !b.is_empty()) else {
        return Err(corrupt());
    };
    let mut b_appendable = is_appendable(p, db, i_end)?;
    if b_appendable {
        let a_leaf = read_block(p, db, i_leaf_end)?;
        let mut reader = NodeReader::init(Some(&a_leaf))?;
        while reader.a_node.is_some() {
            reader.next()?;
        }
        if term_cmp(z_key, &reader.term) <= 0 {
            b_appendable = false;
        }
    }
    if b_appendable {
        let n_height = a_root[0] as usize;
        if !(1..FTS_MAX_APPENDABLE_HEIGHT).contains(&n_height) {
            return Err(corrupt());
        }
        if i_start < 0 || i_end < i_start || i_end == LARGEST_INT64 {
            return Err(corrupt());
        }
        w.n_leaf_est = ((i_end - i_start) + 1) / FTS_MAX_APPENDABLE_HEIGHT as i64;
        w.i_start = i_start;
        w.i_end = i_end;
        w.i_abs_level = i_abs_level;
        w.i_idx = i_idx;
        for i in n_height + 1..FTS_MAX_APPENDABLE_HEIGHT {
            w.a_node_writer[i].i_block = w.i_start + i as i64 * w.n_leaf_est;
        }
        w.a_node_writer[n_height].i_block = w.i_start + w.n_leaf_est * n_height as i64;
        w.a_node_writer[n_height].block = Some(a_root.clone());
        let mut i = n_height as isize;
        while i >= 0 {
            let iu = i as usize;
            let blk = w.a_node_writer[iu].block.clone();
            if let Some(blk) = blk {
                let mut reader = NodeReader::init(Some(&blk))?;
                while reader.a_node.is_some() {
                    reader.next()?;
                }
                w.a_node_writer[iu].key = reader.term.clone();
                if iu > 0 {
                    let child = reader.i_child;
                    w.a_node_writer[iu - 1].i_block = child;
                    let a_block = read_block(p, db, child)?;
                    w.a_node_writer[iu - 1].block = Some(a_block);
                }
            }
            i -= 1;
        }
    }
    Ok(())
}

/// `fts3IncrmergeOutputIdx`.
fn incrmerge_output_idx(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_abs_level: i64,
) -> Result<i32> {
    let r = p.sql(db, SQL_NEXT_SEGMENT_INDEX, &[int(i_abs_level + 1)])?;
    Ok(v_int(first(&r)) as i32)
}

/// `fts3IncrmergeWriter`.
fn incrmerge_writer(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_abs_level: i64,
    i_idx: i32,
    n_segment: usize,
    w: &mut IncrmergeWriter,
) -> Result<()> {
    let r = p.sql(
        db,
        SQL_MAX_LEAF_NODE_ESTIMATE,
        &[int(i_abs_level), int(n_segment as i64)],
    )?;
    let n_leaf_est = v_int(first(&r));
    let r = p.sql(db, SQL_NEXT_SEGMENTS_ID, &[])?;
    if !r.rows.is_empty() {
        w.i_start = v_int(first(&r));
        w.i_end = w.i_start - 1;
        w.i_end += n_leaf_est * FTS_MAX_APPENDABLE_HEIGHT as i64;
    }
    write_segment(p, db, w.i_end, None)?;
    w.i_abs_level = i_abs_level;
    w.n_leaf_est = n_leaf_est;
    w.i_idx = i_idx;
    for i in 0..FTS_MAX_APPENDABLE_HEIGHT {
        w.a_node_writer[i].i_block = w.i_start + i as i64 * w.n_leaf_est;
    }
    Ok(())
}

/// `fts3RemoveSegdirEntry`.
fn remove_segdir_entry(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_abs_level: i64,
    i_idx: i32,
) -> Result<()> {
    p.sql(
        db,
        SQL_DELETE_SEGDIR_ENTRY,
        &[int(i_abs_level), int(i64::from(i_idx))],
    )?;
    Ok(())
}

/// `fts3RepackSegdirLevel`.
fn repack_segdir_level(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>, i_abs_level: i64) -> Result<()> {
    let r = p.sql(db, SQL_SELECT_INDEXES, &[int(i_abs_level)])?;
    let a_idx: Vec<i32> = r.rows.iter().map(|row| v_int(row.first()) as i32).collect();
    // (fts3SqlStmt(SQL_SHIFT_SEGDIR_ENTRY) is prepared whether used or not.)
    p.auth_stmt(db, SQL_SHIFT_SEGDIR_ENTRY, &[])?;
    p.b_ignore_savepoint = true;
    let mut rc = Ok(());
    for (i, &idx) in a_idx.iter().enumerate() {
        if idx != i as i32
            && let Err(e) = p.sql(
                db,
                SQL_SHIFT_SEGDIR_ENTRY,
                &[int(i as i64), int(i_abs_level), int(i64::from(idx))],
            )
        {
            rc = Err(e);
            break;
        }
    }
    p.b_ignore_savepoint = false;
    rc
}

/// `fts3StartNode`.
fn start_node(node: &mut Vec<u8>, i_height: u8, i_child: i64) {
    node.clear();
    node.push(i_height);
    if i_child != 0 {
        put_varint(node, i_child);
    }
}

/// `fts3TruncateNode`: the node without its terms smaller than `z_term`;
/// returns the image and the block number in the next layer down.
fn truncate_node(a_node: &[u8], z_term: &[u8]) -> Result<(Vec<u8>, i64)> {
    if a_node.is_empty() {
        return Err(corrupt());
    }
    let b_leaf = a_node[0] == 0;
    let mut new: Vec<u8> = Vec::new();
    let mut prev: Vec<u8> = Vec::new();
    let mut i_block = 0i64;
    let mut reader = NodeReader::init(Some(a_node))?;
    while reader.a_node.is_some() {
        let mut skip = false;
        if new.is_empty() {
            let res = term_cmp(&reader.term, z_term);
            if res < 0 || (!b_leaf && res == 0) {
                skip = true;
            } else {
                start_node(&mut new, a_node[0], reader.i_child);
                i_block = reader.i_child;
            }
        }
        if !skip {
            let dl = if reader.i_child == 0 {
                Some(reader.doclist())
            } else {
                None
            };
            let term = reader.term.clone();
            append_to_node(&mut new, &mut prev, &term, dl)?;
        }
        reader.next()?;
    }
    if new.is_empty() {
        start_node(&mut new, a_node[0], reader.i_child);
        i_block = reader.i_child;
    }
    Ok((new, i_block))
}

/// `fts3TruncateSegment`.
fn truncate_segment(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_abs_level: i64,
    i_idx: i32,
    z_term: &[u8],
) -> Result<()> {
    let r = p.sql(
        db,
        SQL_SELECT_SEGDIR,
        &[int(i_abs_level), int(i64::from(i_idx))],
    )?;
    let mut root: Option<Vec<u8>> = None;
    let mut i_block = 0i64;
    let mut i_old_start = 0i64;
    let mut i_new_start = 0i64;
    if let Some(row) = r.rows.first() {
        let a_root = v_blob(row.get(4)).unwrap_or_default();
        i_old_start = v_int(row.get(1));
        let (n, b) = truncate_node(&a_root, z_term)?;
        root = Some(n);
        i_block = b;
    }
    while i_block != 0 {
        i_new_start = i_block;
        let a_block = read_block(p, db, i_block)?;
        let (blk, b) = truncate_node(&a_block, z_term)?;
        i_block = b;
        write_segment(p, db, i_new_start, Some(&blk))?;
    }
    if i_new_start != 0 {
        p.sql(
            db,
            SQL_DELETE_SEGMENTS_RANGE,
            &[int(i_old_start), int(i_new_start - 1)],
        )?;
    }
    p.sql(
        db,
        SQL_CHOMP_SEGDIR,
        &[
            int(i_new_start),
            root.map_or(Value::Null, Value::Blob),
            int(i_abs_level),
            int(i64::from(i_idx)),
        ],
    )?;
    Ok(())
}

/// `fts3IncrmergeChomp`: returns the number of segments not deleted.
fn incrmerge_chomp(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    i_abs_level: i64,
    csr: &MultiSegReader,
) -> Result<usize> {
    let mut n_rem = 0;
    let n = csr.ap_segment.len();
    let mut i = n as isize - 1;
    while i >= 0 {
        let Some(seg) = csr.ap_segment.iter().find(|s| s.i_idx == i as i32) else {
            return Err(corrupt());
        };
        if seg.a_node.is_none() {
            delete_segment(p, db, seg)?;
            remove_segdir_entry(p, db, i_abs_level, seg.i_idx)?;
        } else {
            let term = seg.z_term.clone();
            truncate_segment(p, db, i_abs_level, seg.i_idx, &term)?;
            n_rem += 1;
        }
        i -= 1;
    }
    if n_rem != n {
        repack_segdir_level(p, db, i_abs_level)?;
    }
    Ok(n_rem)
}

/// `fts3IncrmergeHintStore`.
fn hint_store(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>, hint: &[u8]) -> Result<()> {
    p.sql(db, SQL_REPLACE_STAT, &[int(1), Value::Blob(hint.to_vec())])?;
    Ok(())
}

/// `fts3IncrmergeHintLoad`.
fn hint_load(p: &mut Fts3Tab, db: &mut VtabCtx<'_, '_>) -> Result<Vec<u8>> {
    let r = p.sql(db, SQL_SELECT_STAT, &[int(1)])?;
    Ok(first(&r).and_then(|v| v_blob(Some(v))).unwrap_or_default())
}

/// `fts3IncrmergeHintPush`.
fn hint_push(hint: &mut Vec<u8>, i_abs_level: i64, n_input: i32) {
    put_varint(hint, i_abs_level);
    put_varint(hint, i64::from(n_input));
}

/// `fts3IncrmergeHintPop`.
fn hint_pop(hint: &mut Vec<u8>) -> Result<(i64, i32)> {
    let n_hint = hint.len();
    if n_hint == 0 {
        return Err(corrupt());
    }
    let mut i = n_hint - 1;
    if hint[i] & 0x80 != 0 {
        return Err(corrupt());
    }
    while i > 0 && hint[i - 1] & 0x80 != 0 {
        i -= 1;
    }
    if i == 0 {
        return Err(corrupt());
    }
    i -= 1;
    while i > 0 && hint[i - 1] & 0x80 != 0 {
        i -= 1;
    }
    let start = i;
    let (lvl, k) = get_varint(hint, i);
    i += k;
    let (n, k) = get_varint32(hint, i);
    i += k;
    hint.truncate(start);
    if i != n_hint {
        return Err(corrupt());
    }
    Ok((lvl, n))
}

/// `sqlite3Fts3Incrmerge`: write about `n_merge` leaf blocks, merging
/// `n_min` segments at a time.
pub(crate) fn incrmerge(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    n_merge: i32,
    n_min: i32,
) -> Result<()> {
    let mut n_rem = i64::from(n_merge);
    let mut hint = hint_load(p, db)?;
    let mut b_dirty_hint = false;
    let mut n_seg: i64;
    let mut i_abs_level: i64 = 0;
    while n_rem > 0 {
        let n_mod = FTS3_SEGDIR_MAXLEVEL * i64::from(p.n_index);
        let mut b_use_hint = false;
        let r = p.sql(db, SQL_FIND_MERGE_LEVEL, &[int(i64::from(2.max(n_min)))])?;
        if let Some(row) = r.rows.first() {
            i_abs_level = v_int(row.first());
            n_seg = i64::from(v_int(row.get(1)) as i32);
        } else {
            n_seg = -1;
        }
        if !hint.is_empty() {
            let saved = hint.clone();
            let (i_hint_abs_level, n_hint_seg) = hint_pop(&mut hint)?;
            if n_seg < 0 || (i_abs_level % n_mod) >= (i_hint_abs_level % n_mod) {
                i_abs_level = i_hint_abs_level;
                n_seg = i64::from(n_min).max(n_seg).min(i64::from(n_hint_seg));
                b_use_hint = true;
                b_dirty_hint = true;
            } else {
                hint = saved;
            }
        }
        if n_seg <= 0 {
            break;
        }
        if i_abs_level < 0 || i_abs_level > (n_mod << 32) {
            return Err(corrupt());
        }
        let mut w = IncrmergeWriter::default();
        let mut flags = FTS3_SEGMENT_REQUIRE_POS;
        let i_idx = incrmerge_output_idx(p, db, i_abs_level)?;
        if (i_idx == 0 || (b_use_hint && i_idx == 1))
            && segment_is_max_level(p, db, i_abs_level + 1)?
        {
            flags |= FTS3_SEGMENT_IGNORE_EMPTY;
        }
        let mut csr = incrmerge_csr(p, db, i_abs_level, n_seg as usize)?;
        if csr.ap_segment.len() as i64 == n_seg {
            seg_reader_start(
                p,
                db,
                &mut csr,
                SegFilter {
                    z_term: None,
                    i_col: 0,
                    flags,
                },
            )?;
            let b_empty = !seg_reader_step(p, db, &mut csr)?;
            if b_use_hint && i_idx > 0 {
                let key = csr.z_term.clone();
                incrmerge_load(p, db, i_abs_level, i_idx - 1, &key, &mut w)?;
            } else {
                incrmerge_writer(p, db, i_abs_level, i_idx, csr.ap_segment.len(), &mut w)?;
            }
            let mut n_seg_rem = n_seg as usize;
            if w.n_leaf_est != 0 {
                if !b_empty {
                    loop {
                        let term = csr.z_term.clone();
                        let dl = core::mem::take(&mut csr.a_doclist);
                        incrmerge_append(p, db, &mut w, &term, &dl)?;
                        let more = seg_reader_step(p, db, &mut csr)?;
                        if !more || w.n_work >= n_rem {
                            break;
                        }
                    }
                }
                n_rem -= 1 + w.n_work;
                n_seg_rem = incrmerge_chomp(p, db, i_abs_level, &csr)?;
                if n_seg_rem != 0 {
                    b_dirty_hint = true;
                    hint_push(&mut hint, i_abs_level, n_seg_rem as i32);
                }
            }
            if n_seg_rem != 0 {
                w.n_leaf_data = -w.n_leaf_data;
            }
            incrmerge_release(p, db, &mut w)?;
            if n_seg_rem == 0 && !w.b_no_leaf_data {
                let n = w.n_leaf_data;
                promote_segments(p, db, i_abs_level + 1, n)?;
            }
        }
    }
    if b_dirty_hint {
        hint_store(p, db, &hint)?;
    }
    Ok(())
}

/// `fts3Getint`.
fn getint(z: &[u8], i: &mut usize) -> i32 {
    let mut v: i32 = 0;
    while *i < z.len() && z[*i].is_ascii_digit() && v < 214_748_363 {
        v = 10 * v + i32::from(z[*i] - b'0');
        *i += 1;
    }
    v
}

/// `fts3DoIncrmerge`: the `merge=A,B` command.
pub(crate) fn do_incrmerge(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    z_param: &[u8],
) -> Result<()> {
    let mut n_min = p.merge_count() / 2;
    let mut i = 0usize;
    let n_merge = getint(z_param, &mut i);
    if at(z_param, i) == b',' && at(z_param, i + 1) != 0 {
        i += 1;
        n_min = getint(z_param, &mut i);
    }
    if at(z_param, i) != 0 || n_min < 2 {
        return Err(rc_err(SQLITE_ERROR));
    }
    if p.b_has_stat == 0 {
        super::table::create_stat_table(p, db)?;
    }
    incrmerge(p, db, n_merge, n_min)
}

/// `fts3DoAutoincrmerge`: the `automerge=X` command.
pub(crate) fn do_autoincrmerge(
    p: &mut Fts3Tab,
    db: &mut VtabCtx<'_, '_>,
    z_param: &[u8],
) -> Result<()> {
    let mut i = 0usize;
    p.n_autoincrmerge = getint(z_param, &mut i);
    if p.n_autoincrmerge == 1 || p.n_autoincrmerge > p.merge_count() {
        p.n_autoincrmerge = 8;
    }
    if p.b_has_stat == 0 {
        super::table::create_stat_table(p, db)?;
    }
    let v = i64::from(p.n_autoincrmerge);
    p.sql(db, SQL_REPLACE_STAT, &[int(2), int(v)])?;
    Ok(())
}
