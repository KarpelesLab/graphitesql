//! fts5_index.c: the segment writer (`Fts5SegWriter`), the hash flush
//! (`fts5FlushOneHash`), incremental / crisis / user merges, 'optimize',
//! secure-delete and the contentless-delete tombstone hash pages.

use super::iter::{Fts5Iter, Fts5SegIter, tombstone_keysize, tombstone_nslot};
use super::*;
use crate::value::Value;
use crate::vtab::vm_fts5::config::FTS5_DETAIL_NONE;

/// `struct Fts5PageWriter`.
#[derive(Debug, Clone, Default)]
struct Fts5PageWriter {
    /// `pgno`.
    pgno: i32,
    /// `iPrevPgidx`.
    i_prev_pgidx: i32,
    /// `buf`.
    buf: Vec<u8>,
    /// `pgidx`.
    pgidx: Vec<u8>,
    /// `term`.
    term: Vec<u8>,
}

/// `struct Fts5DlidxWriter`.
#[derive(Debug, Clone, Default)]
struct Fts5DlidxWriter {
    /// `pgno`.
    pgno: i32,
    /// `bPrevValid`.
    b_prev_valid: bool,
    /// `iPrev`.
    i_prev: i64,
    /// `buf`.
    buf: Vec<u8>,
}

/// `struct Fts5SegWriter`.
#[derive(Debug, Clone, Default)]
pub(super) struct Fts5SegWriter {
    /// `iSegid`.
    i_segid: i32,
    /// `writer`.
    writer: Fts5PageWriter,
    /// `iPrevRowid`.
    i_prev_rowid: i64,
    /// `bFirstRowidInDoclist`.
    b_first_rowid_in_doclist: bool,
    /// `bFirstRowidInPage`.
    b_first_rowid_in_page: bool,
    /// `bFirstTermInPage`.
    b_first_term_in_page: bool,
    /// `nLeafWritten`.
    n_leaf_written: i32,
    /// `nEmpty`.
    n_empty: i32,
    /// `aDlidx[]`.
    a_dlidx: Vec<Fts5DlidxWriter>,
    /// `btterm`.
    btterm: Vec<u8>,
    /// `iBtPage`.
    i_bt_page: i32,
}

/// `fts5DlidxExtractFirstRowid`.
fn dlidx_extract_first_rowid(buf: &[u8]) -> i64 {
    let (_, n) = gv(buf, 1);
    let i_off = 1 + n;
    gv(buf, i_off).0 as i64
}

/// `fts5PoslistPrefix`.
fn poslist_prefix(a_buf: &[u8], n_max: i64) -> i64 {
    let (_, mut ret) = gv32(a_buf, 0);
    if ret < n_max {
        loop {
            let (_, i) = gv32(a_buf, ret);
            if ret + i > n_max {
                break;
            }
            ret += i;
        }
    }
    ret
}

/// `fts5IndexTombstoneAddToPage`.
fn index_tombstone_add_to_page(pg: &mut Fts5Data, b_force: bool, n_pg: i64, i_rowid: u64) -> i32 {
    let sz_key = tombstone_keysize(pg);
    let n_slot = tombstone_nslot(pg);
    let n_elem = get_u32(&pg.p, 4);
    if n_slot <= 0 || n_pg <= 0 {
        return 1;
    }
    let mut i_slot = ((i_rowid / n_pg as u64) % n_slot as u64) as i64;
    let mut n_collide = n_slot;

    if sz_key == 4 && i_rowid > 0xFFFF_FFFF {
        return 2;
    }
    if i_rowid == 0 {
        ensure_len(&mut pg.p, 2);
        pg.p[1] = 0x01;
        return 0;
    }
    if !b_force && i64::from(n_elem) >= n_slot / 2 {
        return 1;
    }
    put_u32(&mut pg.p, 4, n_elem.wrapping_add(1));
    loop {
        let off = 8 + i_slot * sz_key;
        let used = if sz_key == 4 {
            get_u32(&pg.p, off) != 0
        } else {
            get_u64(&pg.p, off) != 0
        };
        if !used {
            break;
        }
        i_slot = (i_slot + 1) % n_slot;
        if n_collide == 0 {
            return 0;
        }
        n_collide -= 1;
    }
    let off = (8 + i_slot * sz_key) as usize;
    if sz_key == 4 {
        put_u32(&mut pg.p, off, i_rowid as u32);
    } else {
        put_u64(&mut pg.p, off, i_rowid);
    }
    0
}

impl Ctx<'_> {
    // ---- segment writer -----------------------------------------------

    /// `fts5WriteDlidxClear`.
    fn write_dlidx_clear(&mut self, w: &mut Fts5SegWriter, b_flush: bool) -> Result<()> {
        for i in 0..w.a_dlidx.len() {
            if w.a_dlidx[i].buf.is_empty() {
                break;
            }
            if b_flush {
                let id = dlidx_rowid(w.i_segid, i as i32, w.a_dlidx[i].pgno);
                let buf = core::mem::take(&mut w.a_dlidx[i].buf);
                let r = self.data_write(id, &buf);
                w.a_dlidx[i].buf = buf;
                r?;
            }
            w.a_dlidx[i].buf.clear();
            w.a_dlidx[i].b_prev_valid = false;
        }
        Ok(())
    }

    /// `fts5WriteDlidxGrow`.
    fn write_dlidx_grow(w: &mut Fts5SegWriter, n_lvl: usize) {
        if n_lvl > w.a_dlidx.len() {
            w.a_dlidx.resize(n_lvl, Fts5DlidxWriter::default());
        }
    }

    /// `fts5WriteFlushDlidx`.
    fn write_flush_dlidx(&mut self, w: &mut Fts5SegWriter) -> Result<bool> {
        // If there were FTS5_MIN_DLIDX_SIZE or more empty leaf pages written
        // to the database, also write the doclist-index to disk.
        let b_flag = !w.a_dlidx[0].buf.is_empty() && w.n_empty >= FTS5_MIN_DLIDX_SIZE;
        self.write_dlidx_clear(w, b_flag)?;
        w.n_empty = 0;
        Ok(b_flag)
    }

    /// `fts5WriteFlushBtree`.
    fn write_flush_btree(&mut self, w: &mut Fts5SegWriter) -> Result<()> {
        if w.i_bt_page == 0 {
            return Ok(());
        }
        let b_flag = self.write_flush_dlidx(w)?;
        self.io.idx_insert(
            w.i_segid,
            &w.btterm,
            i64::from(b_flag) + (i64::from(w.i_bt_page) << 1),
        )?;
        w.i_bt_page = 0;
        Ok(())
    }

    /// `fts5WriteBtreeTerm`.
    fn write_btree_term(&mut self, w: &mut Fts5SegWriter, term: &[u8]) -> Result<()> {
        self.write_flush_btree(w)?;
        w.btterm.clear();
        w.btterm.extend_from_slice(term);
        w.i_bt_page = w.writer.pgno;
        Ok(())
    }

    /// `fts5WriteBtreeNoTerm`.
    fn write_btree_no_term(w: &mut Fts5SegWriter) {
        // If there were no rowids on the leaf page either and the
        // doclist-index has already been started, append an 0x00 byte to it.
        if w.b_first_rowid_in_page && !w.a_dlidx[0].buf.is_empty() {
            w.a_dlidx[0].buf.push(0);
        }
        // Increment the "number of sequential leaves without a term" counter.
        w.n_empty += 1;
    }

    /// `fts5WriteDlidxAppend`.
    fn write_dlidx_append(&mut self, w: &mut Fts5SegWriter, i_rowid: i64) -> Result<()> {
        let pgsz = self.cfg.pgsz as usize;
        let mut i = 0usize;
        let mut b_done = false;
        while !b_done {
            if w.a_dlidx[i].buf.len() >= pgsz {
                // The current doclist-index page is full. Write it to disk and
                // push a copy of iRowid up into the next level.
                w.a_dlidx[i].buf[0] = 0x01; // Not the root node
                let id = dlidx_rowid(w.i_segid, i as i32, w.a_dlidx[i].pgno);
                let buf = core::mem::take(&mut w.a_dlidx[i].buf);
                let r = self.data_write(id, &buf);
                w.a_dlidx[i].buf = buf;
                r?;
                Self::write_dlidx_grow(w, i + 2);
                if w.a_dlidx[i + 1].buf.is_empty() {
                    let i_first = dlidx_extract_first_rowid(&w.a_dlidx[i].buf);
                    // This was the root node. Push its first rowid up.
                    let pg = w.a_dlidx[i].pgno;
                    let up = &mut w.a_dlidx[i + 1];
                    up.pgno = pg;
                    put_varint(&mut up.buf, 0);
                    put_varint(&mut up.buf, pg as i64 as u64);
                    put_varint(&mut up.buf, i_first as u64);
                    up.b_prev_valid = true;
                    up.i_prev = i_first;
                }
                w.a_dlidx[i].buf.clear();
                w.a_dlidx[i].b_prev_valid = false;
                w.a_dlidx[i].pgno += 1;
            } else {
                b_done = true;
            }

            let i_val = if w.a_dlidx[i].b_prev_valid {
                (i_rowid as u64).wrapping_sub(w.a_dlidx[i].i_prev as u64)
            } else {
                let i_pgno = if i == 0 {
                    w.writer.pgno
                } else {
                    w.a_dlidx[i - 1].pgno
                };
                let d = &mut w.a_dlidx[i];
                put_varint(&mut d.buf, u64::from(!b_done));
                put_varint(&mut d.buf, i_pgno as i64 as u64);
                i_rowid as u64
            };
            let d = &mut w.a_dlidx[i];
            put_varint(&mut d.buf, i_val);
            d.b_prev_valid = true;
            d.i_prev = i_rowid;
            i += 1;
        }
        Ok(())
    }

    /// `fts5WriteFlushLeaf`.
    fn write_flush_leaf(&mut self, w: &mut Fts5SegWriter) -> Result<()> {
        // Set the szLeaf header field.
        let n = w.writer.buf.len() as u16;
        put_u16(&mut w.writer.buf, 2, n);
        if w.b_first_term_in_page {
            // No term was written to this page.
            Self::write_btree_no_term(w);
        } else {
            // Append the pgidx to the page buffer.
            let pgidx = core::mem::take(&mut w.writer.pgidx);
            w.writer.buf.extend_from_slice(&pgidx);
            w.writer.pgidx = pgidx;
        }
        // Write the page out to disk.
        let i_rowid = segment_rowid(w.i_segid, w.writer.pgno);
        self.data_write(i_rowid, &w.writer.buf)?;

        // Initialize the next page.
        w.writer.buf.clear();
        w.writer.pgidx.clear();
        w.writer.buf.extend_from_slice(&[0, 0, 0, 0]);
        w.writer.i_prev_pgidx = 0;
        w.writer.pgno += 1;
        w.n_leaf_written += 1;
        w.b_first_term_in_page = true;
        w.b_first_rowid_in_page = true;
        Ok(())
    }

    /// `fts5WriteAppendTerm`.
    pub(super) fn write_append_term(&mut self, w: &mut Fts5SegWriter, term: &[u8]) -> Result<()> {
        let n_term = term.len();
        let pgsz = self.cfg.pgsz as usize;

        // If the current leaf page is full, flush it to disk.
        if w.writer.buf.len() + w.writer.pgidx.len() + n_term + 2 >= pgsz && w.writer.buf.len() > 4
        {
            self.write_flush_leaf(w)?;
        }

        let delta = w.writer.buf.len() as i64 - i64::from(w.writer.i_prev_pgidx);
        put_varint(&mut w.writer.pgidx, delta as u64);
        w.writer.i_prev_pgidx = w.writer.buf.len() as i32;

        let n_prefix;
        if w.b_first_term_in_page {
            n_prefix = 0;
            if w.writer.pgno != 1 {
                // The first term on a leaf that is not the leftmost leaf:
                // add a split-key to the b-tree, one byte longer than the
                // prefix it shares with the previous term.
                let mut n = n_term;
                if !w.writer.term.is_empty() {
                    n = 1 + prefix_compress(&w.writer.term, term);
                }
                self.write_btree_term(w, &term[..n.min(n_term)])?;
            }
        } else {
            n_prefix = prefix_compress(&w.writer.term, term);
            put_varint(&mut w.writer.buf, n_prefix as u64);
        }

        // Append the number of bytes of new data, then the term data itself.
        put_varint(&mut w.writer.buf, (n_term - n_prefix) as u64);
        w.writer.buf.extend_from_slice(&term[n_prefix..]);

        // Update the Fts5PageWriter.term field.
        w.writer.term.clear();
        w.writer.term.extend_from_slice(term);
        w.b_first_term_in_page = false;
        w.b_first_rowid_in_page = false;
        w.b_first_rowid_in_doclist = true;
        w.a_dlidx[0].pgno = w.writer.pgno;
        Ok(())
    }

    /// `fts5WriteAppendRowid`.
    fn write_append_rowid(&mut self, w: &mut Fts5SegWriter, i_rowid: i64) -> Result<()> {
        if w.writer.buf.len() + w.writer.pgidx.len() >= self.cfg.pgsz as usize {
            self.write_flush_leaf(w)?;
        }
        // If this is to be the first rowid written to the page, set the
        // rowid-pointer in the page-header. Also append a value to the dlidx.
        if w.b_first_rowid_in_page {
            let n = w.writer.buf.len() as u16;
            put_u16(&mut w.writer.buf, 0, n);
            self.write_dlidx_append(w, i_rowid)?;
        }
        // Write the rowid.
        if w.b_first_rowid_in_doclist || w.b_first_rowid_in_page {
            put_varint(&mut w.writer.buf, i_rowid as u64);
        } else {
            put_varint(
                &mut w.writer.buf,
                (i_rowid as u64).wrapping_sub(w.i_prev_rowid as u64),
            );
        }
        w.i_prev_rowid = i_rowid;
        w.b_first_rowid_in_doclist = false;
        w.b_first_rowid_in_page = false;
        Ok(())
    }

    /// `fts5WriteAppendPoslistData`.
    fn write_append_poslist_data(&mut self, w: &mut Fts5SegWriter, a_data: &[u8]) -> Result<()> {
        let pgsz = i64::from(self.cfg.pgsz);
        let mut a = 0i64;
        let mut n = a_data.len() as i64;
        while (w.writer.buf.len() + w.writer.pgidx.len()) as i64 + n >= pgsz {
            let n_req = pgsz - w.writer.buf.len() as i64 - w.writer.pgidx.len() as i64;
            let mut n_copy = 0i64;
            while n_copy < n_req {
                n_copy += gv(a_data, a + n_copy).1;
            }
            let n_copy = n_copy.min(n);
            w.writer.buf.extend_from_slice(sub(a_data, a, n_copy));
            a += n_copy;
            n -= n_copy;
            self.write_flush_leaf(w)?;
        }
        if n > 0 {
            w.writer.buf.extend_from_slice(sub(a_data, a, n));
        }
        Ok(())
    }

    /// `fts5WriteFinish`: returns `*pnLeaf`.
    fn write_finish(&mut self, w: &mut Fts5SegWriter) -> Result<i32> {
        if w.writer.buf.len() > 4 {
            self.write_flush_leaf(w)?;
        }
        let n_leaf = w.writer.pgno - 1;
        if w.writer.pgno > 1 {
            self.write_flush_btree(w)?;
        }
        Ok(n_leaf)
    }

    /// `fts5WriteInit`.
    fn write_init(i_segid: i32) -> Fts5SegWriter {
        let mut w = Fts5SegWriter {
            i_segid,
            ..Default::default()
        };
        Self::write_dlidx_grow(&mut w, 1);
        w.writer.pgno = 1;
        w.b_first_term_in_page = true;
        w.i_bt_page = 1;
        // Initialize the 4-byte leaf-page header to 0x00.
        w.writer.buf.extend_from_slice(&[0, 0, 0, 0]);
        w
    }

    // ---- merges -------------------------------------------------------

    /// `fts5TrimSegments`.
    fn trim_segments(&mut self, iter: &Fts5Iter, s: &mut Fts5Structure) -> Result<()> {
        for seg in iter.a_seg.iter().take(iter.n_seg) {
            let (Some(pseg), Some((il, is))) = (seg.p_seg, seg.seg_loc) else {
                continue;
            };
            if seg.p_leaf.is_none() {
                // All keys from this input segment have been transferred to
                // the output: mark the segment empty.
                let t = &mut s.a_level[il].a_seg[is];
                t.pgno_last = 0;
                t.pgno_first = 0;
            } else {
                let i_off = seg.i_term_leaf_offset;
                let i_id = pseg.i_segid;
                let i_leaf_rowid = segment_rowid(i_id, seg.i_term_leaf_pgno);
                let data = self.leaf_read(i_leaf_rowid)?;
                if i_off > i64::from(data.sz_leaf) {
                    // The pages that the segments occupy overlap.
                    return Err(self.corrupt_rowid(i_leaf_rowid));
                }
                let mut buf: Vec<u8> = Vec::with_capacity(data.nn as usize);
                buf.extend_from_slice(&[0, 0, 0, 0]);
                put_varint(&mut buf, seg.term.len() as u64);
                buf.extend_from_slice(&seg.term);
                buf.extend_from_slice(sub(&data.p, i_off, i64::from(data.sz_leaf) - i_off));
                // Set the szLeaf field.
                let n = buf.len() as u16;
                put_u16(&mut buf, 2, n);
                // Set up the new page-index array.
                put_varint(&mut buf, 4);
                if seg.i_leaf_pgno == seg.i_term_leaf_pgno
                    && seg.i_endof_doclist < i64::from(data.sz_leaf)
                    && seg.i_pgidx_off <= i64::from(data.nn)
                {
                    let n_diff = i64::from(data.sz_leaf) - seg.i_endof_doclist;
                    let v = buf.len() as i64 - 1 - n_diff - 4;
                    put_varint(&mut buf, v as u64);
                    buf.extend_from_slice(sub(
                        &data.p,
                        seg.i_pgidx_off,
                        i64::from(data.nn) - seg.i_pgidx_off,
                    ));
                }
                s.a_level[il].a_seg[is].pgno_first = seg.i_term_leaf_pgno;
                self.data_delete(segment_rowid(i_id, 1), i_leaf_rowid)?;
                self.data_write(i_leaf_rowid, &buf)?;
            }
        }
        Ok(())
    }

    /// `fts5IndexMergeLevel`.
    fn index_merge_level(
        &mut self,
        s: &mut Fts5Structure,
        i_lvl: usize,
        pn_rem: Option<&mut i32>,
    ) -> Result<()> {
        let n_rem = pn_rem.as_deref().copied().unwrap_or(0);
        let e_detail = self.e_detail();
        let flags = FTS5INDEX_QUERY_NOOUTPUT;
        let mut term: Vec<u8> = Vec::new();
        let mut b_term_written = false;
        let n_input;
        let mut writer;
        let out_idx;

        if i_lvl >= s.a_level.len() {
            return Err(fts5_corrupt());
        }
        if s.a_level[i_lvl].n_merge != 0 {
            let Some(out) = s.a_level.get(i_lvl + 1).and_then(|l| l.a_seg.last()) else {
                return Err(fts5_corrupt());
            };
            n_input = s.a_level[i_lvl].n_merge as usize;
            out_idx = s.a_level[i_lvl + 1].a_seg.len() - 1;
            writer = Self::write_init(out.i_segid);
            writer.writer.pgno = out.pgno_last + 1;
            writer.i_bt_page = 0;
        } else {
            let i_segid = allocate_segid(s)?;
            // Extend the structure as required to ensure the output segment
            // exists.
            if i_lvl == s.a_level.len() - 1 {
                structure_add_level(s);
            }
            writer = Self::write_init(i_segid);
            let mut seg = Fts5StructureSegment {
                pgno_first: 1,
                i_segid,
                ..Default::default()
            };
            n_input = s.a_level[i_lvl].a_seg.len();
            // Set the range of origins that will go into the output segment.
            if s.n_origin_cntr > 0
                && let (Some(f), Some(l)) = (
                    s.a_level[i_lvl].a_seg.first(),
                    s.a_level[i_lvl].a_seg.last(),
                )
            {
                seg.i_origin1 = f.i_origin1;
                seg.i_origin2 = l.i_origin2;
            }
            s.a_level[i_lvl + 1].a_seg.push(seg);
            out_idx = s.a_level[i_lvl + 1].a_seg.len() - 1;
            s.n_segment += 1;
        }
        let b_oldest = s.a_level[i_lvl + 1].a_seg.len() == 1 && s.a_level.len() == i_lvl + 2;

        let mut iter = self.multi_iter_new(s, flags, None, None, i_lvl as i32, n_input as i32)?;
        while !iter.b_eof {
            let i_first = iter.first_idx();
            let mut seg_it = core::mem::take(&mut iter.a_seg[i_first]);
            let r = (|| -> Result<bool> {
                // If this entry has the delete flag set, or shadows an entry
                // with the delete flag set, set the delete flag on the output
                // (unless the output is the oldest segment).
                let b_del = if b_oldest {
                    false
                } else {
                    seg_it.b_del || seg_it.b_del_dup
                };
                seg_it.b_del_dup = false;

                if seg_it.term != term {
                    if pn_rem.is_some() && writer.n_leaf_written > n_rem {
                        return Ok(true);
                    }
                    term.clear();
                    term.extend_from_slice(&seg_it.term);
                    b_term_written = false;
                }

                // Check for key annihilation.
                if seg_it.n_pos == 0 && (b_oldest || !b_del) {
                    return Ok(false);
                }

                if !b_term_written {
                    // This is a new term. Append a term to the output segment.
                    self.write_append_term(&mut writer, &term)?;
                    b_term_written = true;
                }

                // Append the rowid to the output.
                self.write_append_rowid(&mut writer, seg_it.i_rowid)?;

                if e_detail == FTS5_DETAIL_NONE {
                    if b_del {
                        writer.writer.buf.push(0);
                        if seg_it.n_pos > 0 {
                            writer.writer.buf.push(0);
                        }
                    }
                } else {
                    // Append the position-list data to the output.
                    let n_pos = seg_it.n_pos * 2 + i32::from(b_del);
                    put_varint(&mut writer.writer.buf, n_pos as i64 as u64);
                    let w = &mut writer;
                    self.chunk_iterate(&mut seg_it, &mut |x, chunk| {
                        x.write_append_poslist_data(w, chunk)
                    })?;
                }
                Ok(false)
            })();
            iter.a_seg[i_first] = seg_it;
            if r? {
                break;
            }
            self.multi_iter_next(&mut iter, false, 0)?;
        }

        // Flush the last leaf page to disk. Set the output segment b-tree
        // height and last leaf page number at the same time.
        let n_leaf = self.write_finish(&mut writer)?;
        s.a_level[i_lvl + 1].a_seg[out_idx].pgno_last = n_leaf;

        if iter.b_eof {
            // Remove the redundant segments from the %_data table.
            for i in 0..n_input {
                let old = s.a_level[i_lvl].a_seg[i];
                let out = &mut s.a_level[i_lvl + 1].a_seg[out_idx];
                out.n_entry = out
                    .n_entry
                    .wrapping_add(old.n_entry.wrapping_sub(old.n_entry_tombstone));
                self.data_remove_segment(&old)?;
            }
            // Remove the redundant segments from the input level.
            s.a_level[i_lvl].a_seg.drain(0..n_input);
            s.n_segment -= n_input as i32;
            s.a_level[i_lvl].n_merge = 0;
            if s.a_level[i_lvl + 1].a_seg[out_idx].pgno_last == 0 {
                s.a_level[i_lvl + 1].a_seg.pop();
                s.n_segment -= 1;
            }
        } else {
            self.trim_segments(&iter, s)?;
            s.a_level[i_lvl].n_merge = n_input as i32;
        }

        if let Some(r) = pn_rem {
            *r -= writer.n_leaf_written;
        }
        Ok(())
    }

    /// `fts5IndexFindDeleteMerge`.
    fn index_find_delete_merge(&self, s: &Fts5Structure) -> i64 {
        let mut i_ret = -1;
        if self.cfg.b_contentless_delete && self.cfg.n_delete_merge > 0 {
            let mut n_best = 0i64;
            for (ii, lvl) in s.a_level.iter().enumerate() {
                let mut n_entry: i64 = 0;
                let mut n_tomb: i64 = 0;
                for seg in &lvl.a_seg {
                    n_entry = n_entry.wrapping_add(seg.n_entry as i64);
                    n_tomb = n_tomb.wrapping_add(seg.n_entry_tombstone as i64);
                }
                if n_entry > 0 {
                    let n_percent = i64::from((n_tomb.wrapping_mul(100) / n_entry) as i32);
                    if n_percent >= i64::from(self.cfg.n_delete_merge) && n_percent > n_best {
                        i_ret = ii as i64;
                        n_best = n_percent;
                    }
                }
                // If pLvl is already the input level to an ongoing merge, look
                // no further for a merge candidate.
                if lvl.n_merge != 0 {
                    break;
                }
            }
        }
        i_ret
    }

    /// `fts5IndexMerge`: returns true if any changes were made.
    fn index_merge(&mut self, s: &mut Fts5Structure, n_pg: i32, mut n_min: i32) -> Result<bool> {
        let mut n_rem = n_pg;
        let mut b_ret = false;
        while n_rem > 0 {
            if s.a_level.is_empty() {
                break;
            }
            let mut i_best_lvl: i64 = 0;
            let mut n_best = 0;
            for (i_lvl, lvl) in s.a_level.iter().enumerate() {
                if lvl.n_merge != 0 {
                    if lvl.n_merge > n_best {
                        i_best_lvl = i_lvl as i64;
                        n_best = n_min;
                    }
                    break;
                }
                if lvl.a_seg.len() as i32 > n_best {
                    n_best = lvl.a_seg.len() as i32;
                    i_best_lvl = i_lvl as i64;
                }
            }
            if n_best < n_min {
                i_best_lvl = self.index_find_delete_merge(s);
            }
            if i_best_lvl < 0 {
                break;
            }
            b_ret = true;
            let i_best = i_best_lvl as usize;
            self.index_merge_level(s, i_best, Some(&mut n_rem))?;
            if s.a_level[i_best].n_merge == 0 {
                structure_promote(i_best + 1, s);
            }
            if n_min == 1 {
                n_min = 2;
            }
        }
        Ok(b_ret)
    }

    /// `fts5IndexAutomerge`.
    fn index_automerge(&mut self, s: &mut Fts5Structure, n_leaf: i32) -> Result<()> {
        if self.cfg.n_automerge > 0 {
            let n_work_unit = self.p.n_work_unit.max(1) as u64;
            let n_write = s.n_write_counter;
            let n_leaf = n_leaf.max(0) as u64;
            let n_work =
                ((n_write.wrapping_add(n_leaf) / n_work_unit) - (n_write / n_work_unit)) as i32;
            s.n_write_counter = s.n_write_counter.wrapping_add(n_leaf);
            let n_rem = (n_work_unit as i64 * i64::from(n_work) * s.a_level.len() as i64) as i32;
            self.index_merge(s, n_rem, self.cfg.n_automerge)?;
        }
        Ok(())
    }

    /// `fts5IndexCrisismerge`.
    fn index_crisismerge(&mut self, s: &mut Fts5Structure) -> Result<()> {
        let n_crisis = self.cfg.n_crisis_merge.max(1) as usize;
        let mut i_lvl = 0;
        while i_lvl < s.a_level.len() && s.a_level[i_lvl].a_seg.len() >= n_crisis {
            self.index_merge_level(s, i_lvl, None)?;
            structure_promote(i_lvl + 1, s);
            i_lvl += 1;
        }
        Ok(())
    }

    // ---- secure delete --------------------------------------------------

    /// `fts5SecureDeleteIdxEntry`.
    fn secure_delete_idx_entry(&mut self, i_segid: i32, i_pgno: i32) -> Result<()> {
        if i_pgno != 1 {
            self.io.idx_delete_page(i_segid, i64::from(i_pgno))?;
        }
        Ok(())
    }

    /// `fts5SecureDeleteOverflow`: returns `*pbLastInDoclist`.
    fn secure_delete_overflow(&mut self, seg: &Fts5StructureSegment, i_pgno: i32) -> Result<bool> {
        let b_detail_none = self.e_detail() == FTS5_DETAIL_NONE;
        let mut b_last_in_doclist = true;
        let mut pgno = i_pgno;
        while pgno <= seg.pgno_last {
            let i_rowid = segment_rowid(seg.i_segid, pgno);
            let mut leaf = self.leaf_read(i_rowid)?;
            let sz = i64::from(leaf.sz_leaf);
            let nn = i64::from(leaf.nn);
            let mut i_next = i64::from(get_u16(&leaf.p, 0));
            if i_next != 0 {
                b_last_in_doclist = false;
            }
            if i_next == 0 && sz < nn {
                i_next = i64::from(gv32(&leaf.p, sz).0);
            }
            if i_next == 0 {
                // The page contains no terms or rowids. Replace it with an
                // empty page and move on to the right-hand peer.
                if !b_detail_none {
                    self.data_write(i_rowid, &[0x00, 0x00, 0x00, 0x04])?;
                }
            } else if b_detail_none {
                break;
            } else if i_next >= sz || nn < sz || i_next < 4 {
                return Err(self.corrupt_rowid(i_rowid));
            } else {
                let n_shift = i_next - 4;
                let mut a_idx: Vec<u8> = Vec::new();
                if nn > sz {
                    let mut i1 = sz;
                    let (i_first, l) = gv32(&leaf.p, i1);
                    i1 += l;
                    if i64::from(i_first) < i_next {
                        return Err(self.corrupt_rowid(i_rowid));
                    }
                    put_varint(&mut a_idx, (i64::from(i_first) - n_shift) as u64);
                    if i1 < nn {
                        a_idx.extend_from_slice(sub(&leaf.p, i1, nn - i1));
                    }
                }
                // Modify the contents of aPg[]. The new page is smaller.
                let mut n_pg = sz - n_shift;
                let a_pg = &mut leaf.p;
                let src = (4 + n_shift) as usize;
                let len = (n_pg - 4).max(0) as usize;
                ensure_len(a_pg, src + len);
                a_pg.copy_within(src..src + len, 4);
                put_u16(a_pg, 2, n_pg as u16);
                if get_u16(a_pg, 0) != 0 {
                    put_u16(a_pg, 0, 4);
                }
                if !a_idx.is_empty() {
                    let at = n_pg as usize;
                    ensure_len(a_pg, at + a_idx.len());
                    a_pg[at..at + a_idx.len()].copy_from_slice(&a_idx);
                    n_pg += a_idx.len() as i64;
                }
                let out = a_pg[..n_pg as usize].to_vec();
                self.data_write(i_rowid, &out)?;
                break;
            }
            pgno += 1;
        }
        Ok(b_last_in_doclist)
    }

    /// `fts5DoSecureDelete`: completely remove the entry `seg` points to.
    fn do_secure_delete(&mut self, seg: &mut Fts5SegIter) -> Result<()> {
        let b_detail_none = self.e_detail() == FTS5_DETAIL_NONE;
        let pseg = seg.p_seg.unwrap_or_default();
        let i_segid = pseg.i_segid;
        let Some(mut leaf) = seg.p_leaf.take() else {
            return Ok(());
        };
        let r = self.do_secure_delete_page(seg, &pseg, &mut leaf, b_detail_none, i_segid);
        seg.p_leaf = Some(leaf);
        r
    }

    /// The body of `fts5DoSecureDelete` (`leaf` is `pSeg->pLeaf`).
    fn do_secure_delete_page(
        &mut self,
        seg: &Fts5SegIter,
        pseg: &Fts5StructureSegment,
        leaf: &mut Fts5Data,
        b_detail_none: bool,
        i_segid: i32,
    ) -> Result<()> {
        let n_pg = i64::from(leaf.nn);
        let mut i_pg_idx = i64::from(leaf.sz_leaf); // Offset of page footer
        let a_idx: Vec<u8> = sub(&leaf.p, i_pg_idx, n_pg - i_pg_idx).to_vec();
        let n_idx = a_idx.len() as i64;
        let mut b_last_in_doclist = false;
        let mut i_del_key_off: i64 = 0; // Offset of deleted key, if any
        let mut i_delta: u64;
        let mut i_next_off: i64;

        // Set iStart, iDelta and iNextOff (see the C comments).
        let mut i_start = if seg.i_leaf_pgno == seg.i_term_leaf_pgno {
            seg.i_term_leaf_offset
        } else {
            i64::from(get_u16(&leaf.p, 0))
        };
        if i_start >= i_pg_idx || seg.i_leaf_offset > i_pg_idx {
            return Err(self.corrupt_idx());
        }
        {
            let a_pg = &leaf.p;
            let (d, l) = gv(a_pg, i_start);
            i_delta = d;
            let mut i_sop = i_start + l;
            if b_detail_none {
                let i_end = seg.i_leaf_offset
                    - if seg.b_del {
                        1 + i64::from(seg.n_pos)
                    } else {
                        0
                    };
                if i_end > i_pg_idx {
                    return Err(self.corrupt_idx());
                }
                while i_sop < i_end {
                    if bt(a_pg, i_sop) == 0x00 {
                        i_sop += 1;
                    }
                    if bt(a_pg, i_sop) == 0x00 {
                        i_sop += 1;
                    }
                    i_start = i_sop;
                    let (d, l) = gv(a_pg, i_start);
                    i_delta = d;
                    i_sop = i_start + l;
                }
                i_next_off = i_sop;
                if i_next_off < seg.i_endof_doclist && bt(a_pg, i_next_off) == 0x00 {
                    i_next_off += 1;
                }
                if i_next_off < seg.i_endof_doclist && bt(a_pg, i_next_off) == 0x00 {
                    i_next_off += 1;
                }
            } else {
                let (mut n_pos, l) = gv32(a_pg, i_sop);
                i_sop += l;
                while i_sop < seg.i_leaf_offset {
                    if n_pos < 0 || i64::from(n_pos / 2) >= seg.i_leaf_offset - i_sop {
                        return Err(self.corrupt_idx());
                    }
                    i_start = i_sop + i64::from(n_pos / 2);
                    let (d, l) = gv(a_pg, i_start);
                    i_delta = d;
                    i_sop = i_start + l;
                    let (np, l) = gv32(a_pg, i_sop);
                    n_pos = np;
                    i_sop += l;
                }
                if i_sop != seg.i_leaf_offset || seg.n_pos < 0 {
                    return Err(self.corrupt_idx());
                }
                i_next_off = if i64::from(seg.n_pos) >= i_pg_idx - i_sop {
                    i_pg_idx
                } else {
                    i_sop + i64::from(seg.n_pos)
                };
            }
        }

        let mut i_off = i_start;

        // If the position-list for the entry being removed flows over past
        // the end of this page, delete the portion on the next pages.
        if i_next_off >= i_pg_idx {
            let pgno = seg.i_leaf_pgno + 1;
            b_last_in_doclist = self.secure_delete_overflow(pseg, pgno)?;
            i_next_off = i_pg_idx;
        }

        if !seg.b_del {
            if i_next_off != i_pg_idx {
                // If iNextOff is the offset of a key on this page, the entry
                // is the last in its doclist.
                let mut i_key_off: i64 = 0;
                let mut i_idx: i64 = 0;
                while i_idx < n_idx {
                    let (i_val, l) = gv32(&a_idx, i_idx);
                    i_idx += l;
                    i_key_off += i64::from(i_val);
                    if i_key_off == i_next_off {
                        b_last_in_doclist = true;
                    }
                }
            }
            // If this is (a) the first rowid on a page and (b) is not
            // followed by another position list on the same page, set the
            // "first-rowid" field of the header to 0.
            if i64::from(get_u16(&leaf.p, 0)) == i_start
                && (b_last_in_doclist || i_next_off == i_pg_idx)
            {
                put_u16(&mut leaf.p, 0, 0);
            }
        }

        if seg.b_del {
            // Replace the entry by one with the delete-flag set but no
            // positions.
            i_off += put_varint_at(&mut leaf.p, i_off, i_delta);
            ensure_len(&mut leaf.p, i_off as usize + 1);
            leaf.p[i_off as usize] = if b_detail_none { 0x00 } else { 0x01 };
            i_off += 1;
        } else if !b_last_in_doclist {
            // Not the final position list in its doclist: simply removed.
            if i_next_off != i_pg_idx {
                let (i_next_delta, l) = gv(&leaf.p, i_next_off);
                i_next_off += l;
                if i_next_off > i_pg_idx {
                    return Err(self.corrupt_idx());
                }
                i_off += put_varint_at(&mut leaf.p, i_off, i_delta.wrapping_add(i_next_delta));
            }
        } else if seg.i_leaf_pgno == seg.i_term_leaf_pgno && i_start == seg.i_term_leaf_offset {
            // The last entry in the doclist, and also the first: the term
            // is removed entirely.
            let mut i_key: i64 = 0;
            let mut i_key_off: i64 = 0;

            // Set iKeyOff to the offset of the term that will be removed -
            // the last offset in the footer that is not greater than iStart.
            let mut i_idx: i64 = 0;
            while i_idx < n_idx {
                let (i_val, l) = gv32(&a_idx, i_idx);
                i_idx += l;
                if i_key_off + i64::from(i_val as u32) > i_start {
                    break;
                }
                i_key_off += i64::from(i_val);
                i_key += 1;
            }
            if i_key < 1 || i_key_off < 4 || i_key_off >= i_start {
                return Err(self.corrupt_idx());
            }

            // If the term being removed has a doclist-index, clear the
            // doclist-index flag of the %_idx entry.
            if seg.p_dlidx.is_some() {
                self.io
                    .idx_clear_dlidx(i_segid, i64::from(seg.i_term_leaf_pgno))?;
            }

            i_off = i_key_off;
            i_del_key_off = i_key_off;

            if i_next_off != i_pg_idx {
                // Another term follows on this page: move it to replace the
                // removed one.
                let mut n_prefix: u64 = 0;
                i_del_key_off = i_next_off;
                let (n_prefix2, l) = gv(&leaf.p, i_next_off);
                i_next_off += l;
                let (n_suffix2, l) = gv(&leaf.p, i_next_off);
                i_next_off += l;
                if i_key != 1 {
                    let (v, l) = gv(&leaf.p, i_key_off);
                    n_prefix = v;
                    i_key_off += l;
                }
                let (_n_suffix, l) = gv(&leaf.p, i_key_off);
                i_key_off += l;

                n_prefix = n_prefix.min(n_prefix2);
                let n_suffix = n_prefix2.wrapping_add(n_suffix2).wrapping_sub(n_prefix);

                if i_next_off > i_pg_idx
                    || n_suffix2 > (i_pg_idx - i_next_off) as u64
                    || n_prefix2 > seg.term.len() as u64
                    || (i_key_off as u64).wrapping_add(n_suffix) > i_pg_idx as u64
                {
                    return Err(self.corrupt_idx());
                }
                if i_key == 1 && seg.i_leaf_pgno != 1 && n_suffix2 > 0 {
                    // The %_idx key for the page is a prefix of the removed
                    // term: replace it with a prefix of the new first term
                    // one byte longer than the prefix it shares.
                    let n_new = n_prefix2 as usize + 1;
                    let mut a_new = seg.term[..n_new - 1].to_vec();
                    a_new.push(bt(&leaf.p, i_next_off));
                    self.io
                        .idx_key_update(&a_new, i_segid, i64::from(seg.i_leaf_pgno))?;
                }
                // Make sure the replacement fits.
                let n_need = varint_len(n_suffix)
                    + if i_key != 1 { varint_len(n_prefix) } else { 0 }
                    + if n_prefix2 > n_prefix {
                        (n_prefix2 - n_prefix) as i64
                    } else {
                        0
                    };
                if i_off + n_need > i_next_off {
                    return Err(self.corrupt_idx());
                }
                if i_key != 1 {
                    i_off += put_varint_at(&mut leaf.p, i_off, n_prefix);
                }
                i_off += put_varint_at(&mut leaf.p, i_off, n_suffix);
                if n_prefix2 > n_prefix {
                    let part = &seg.term[n_prefix as usize..n_prefix2 as usize];
                    let at = i_off as usize;
                    ensure_len(&mut leaf.p, at + part.len());
                    leaf.p[at..at + part.len()].copy_from_slice(part);
                    i_off += (n_prefix2 - n_prefix) as i64;
                }
                let n2 = n_suffix2 as usize;
                ensure_len(&mut leaf.p, i_next_off as usize + n2);
                leaf.p.copy_within(
                    i_next_off as usize..i_next_off as usize + n2,
                    i_off as usize,
                );
                i_off += n2 as i64;
                i_next_off += n2 as i64;
            }
        } else if i_start == 4 {
            // The entry being removed is the final one in its doclist, and
            // also the first thing on its leaf page: a term on a previous
            // leaf page may need to be removed as well.
            let mut i_pgno = seg.i_leaf_pgno - 1;
            while i_pgno > seg.i_term_leaf_pgno {
                let pg = self.leaf_read(segment_rowid(i_segid, i_pgno))?;
                if pg.nn != 4 {
                    break;
                }
                i_pgno -= 1;
            }
            if i_pgno == seg.i_term_leaf_pgno {
                let i_id = segment_rowid(i_segid, seg.i_term_leaf_pgno);
                let mut p_term = self.leaf_read(i_id)?;
                if i64::from(p_term.sz_leaf) == seg.i_term_leaf_offset {
                    let sz = i64::from(p_term.sz_leaf);
                    let a_term_idx: Vec<u8> =
                        sub(&p_term.p, sz, i64::from(p_term.nn) - sz).to_vec();
                    let mut n_term_idx = a_term_idx.len() as i64;
                    let mut i_term_idx: i64 = 0;
                    let mut i_term_off: i64 = 0;
                    // The page holds a term, so it has a footer.
                    if n_term_idx <= 0 {
                        return Err(self.corrupt_idx());
                    }
                    loop {
                        let (i_val, n_byte) = gv32(&a_term_idx, i_term_idx);
                        i_term_off += i64::from(i_val);
                        if i_term_idx + n_byte >= n_term_idx {
                            break;
                        }
                        i_term_idx += n_byte;
                    }
                    n_term_idx = i_term_idx;

                    if i_term_off > sz || i_term_off < 4 {
                        return Err(self.corrupt_idx());
                    }
                    let at = i_term_off as usize;
                    let part = &a_term_idx[..n_term_idx as usize];
                    ensure_len(&mut p_term.p, at + part.len());
                    p_term.p[at..at + part.len()].copy_from_slice(part);
                    put_u16(&mut p_term.p, 2, i_term_off as u16);
                    let out = p_term.p[..(i_term_off + n_term_idx) as usize].to_vec();
                    self.data_write(i_id, &out)?;
                    if seg.p_dlidx.is_some() {
                        self.io
                            .idx_clear_dlidx(i_segid, i64::from(seg.i_term_leaf_pgno))?;
                    }
                    if n_term_idx == 0 {
                        self.secure_delete_idx_entry(i_segid, seg.i_term_leaf_pgno)?;
                    }
                }
            }
        }

        // Final edits to the leaf page before writing it back to disk.
        let n_move = n_pg - i_next_off; // Number of bytes to move
        let n_shift = i_next_off - i_off; // Distance to move them
        if n_shift < 0 {
            // Removing an entry cannot make the page larger.
            return Err(self.corrupt_idx());
        }
        if n_move > 0 {
            let src = i_next_off as usize;
            ensure_len(&mut leaf.p, src + n_move as usize);
            leaf.p
                .copy_within(src..src + n_move as usize, i_off as usize);
        }
        i_pg_idx -= n_shift;
        let mut n_new_pg = i_pg_idx;
        put_u16(&mut leaf.p, 2, i_pg_idx as u16);

        let mut i_prev_key_out: i64 = 0;
        let mut i_key_in: i64 = 0;
        let mut i_idx: i64 = 0;
        while i_idx < n_idx {
            let (i_val, l) = gv32(&a_idx, i_idx);
            i_idx += l;
            i_key_in += i64::from(i_val);
            if i_key_in > n_pg {
                return Err(self.corrupt_idx());
            }
            if i_key_in != i_del_key_off {
                let i_key_out = i_key_in - if i_key_in > i_off { n_shift } else { 0 };
                if i_key_out < i_prev_key_out {
                    // Footer entries must be in ascending order.
                    return Err(self.corrupt_idx());
                }
                n_new_pg +=
                    put_varint_at(&mut leaf.p, n_new_pg, (i_key_out - i_prev_key_out) as u64);
                i_prev_key_out = i_key_out;
            }
        }

        if i_pg_idx == n_new_pg && n_idx > 0 && seg.i_leaf_pgno != 1 {
            self.secure_delete_idx_entry(i_segid, seg.i_leaf_pgno)?;
        }
        let out = leaf.p[..(n_new_pg.max(0) as usize).min(leaf.p.len())].to_vec();
        self.data_write(segment_rowid(i_segid, seg.i_leaf_pgno), &out)
    }

    /// `fts5FlushSecureDelete`: remove the entry for `(z_term, i_rowid)`
    /// from the segments of `s`.
    fn flush_secure_delete(
        &mut self,
        s: &Fts5Structure,
        z_term: &[u8],
        i_rowid: i64,
    ) -> Result<()> {
        // If the version number has not been set to SECUREDELETE, do so now.
        if self.i_version() != FTS5_CURRENT_VERSION_SECUREDELETE {
            self.io.config_write(
                "version",
                &Value::Integer(i64::from(FTS5_CURRENT_VERSION_SECUREDELETE)),
            )?;
            let cookie = self.i_cookie().wrapping_add(1);
            self.p.cfg_override = Some(CfgOverride {
                base_cookie: self.cfg.i_cookie,
                cookie,
                version: FTS5_CURRENT_VERSION_SECUREDELETE,
            });
        }

        let f = FTS5INDEX_QUERY_SKIPHASH;
        let mut iter = self.multi_iter_new(s, f, None, Some(z_term), -1, 0)?;
        if !iter.b_eof {
            let i_this = iter.multi_iter_rowid();
            if i_this < i_rowid {
                self.multi_iter_next_from(&mut iter, i_rowid)?;
            }
            if !iter.b_eof && i_rowid == iter.multi_iter_rowid() {
                let i = iter.first_idx();
                let mut seg = core::mem::take(&mut iter.a_seg[i]);
                self.do_secure_delete(&mut seg)?;
            }
        }
        Ok(())
    }

    // ---- flush --------------------------------------------------------

    /// `fts5FlushOneHash`.
    fn flush_one_hash(&mut self) -> Result<()> {
        // Obtain a reference to the index structure and allocate a new
        // segment-id for the new level-0 segment.
        let mut ps = self.structure_read()?;
        self.structure_invalidate();
        let mut hash = self.p.p_hash.take();
        let r = self.flush_one_hash_body(Rc::make_mut(&mut ps), hash.as_mut());
        self.p.p_hash = hash;
        r
    }

    /// The body of `fts5FlushOneHash` (the hash is taken out of the index
    /// while it is scanned).
    fn flush_one_hash_body(
        &mut self,
        s: &mut Fts5Structure,
        hash: Option<&mut Fts5Hash>,
    ) -> Result<()> {
        let mut pgno_last = 0;
        if let Some(hash) = hash.filter(|h| !h.is_empty()) {
            let i_segid = allocate_segid(s)?;
            let pgsz = i64::from(self.cfg.pgsz);
            let e_detail = self.e_detail();
            let b_secure_delete = self.cfg.b_secure_delete;
            let mut writer = Self::write_init(i_segid);

            // Begin scanning through hash table entries. This loop runs once
            // for each term/doclist currently stored within the hash table.
            hash.scan_init(None);
            while !hash.scan_eof() {
                let Some((z_term, p_doclist)) = hash.scan_entry() else {
                    break;
                };
                let n_doclist = p_doclist.len() as i64;
                if !b_secure_delete {
                    self.write_append_term(&mut writer, z_term)?;
                }

                let fill = (writer.writer.buf.len() + writer.writer.pgidx.len()) as i64;
                if !b_secure_delete && pgsz > fill + n_doclist {
                    // The entire doclist will fit on the current leaf.
                    writer.writer.buf.extend_from_slice(p_doclist);
                } else {
                    let mut b_term_written = !b_secure_delete;
                    let mut i_rowid: i64 = 0;
                    let mut i_prev: i64 = 0;
                    let mut i_off: i64 = 0;

                    // The entire doclist will not fit on this leaf: iterate
                    // through the poslists that make up the current doclist.
                    while i_off < n_doclist {
                        let (i_delta, l) = gv(p_doclist, i_off);
                        i_off += l;
                        i_rowid = i_rowid.wrapping_add(i_delta as i64);

                        // In secure delete mode, a delete entry edits the
                        // existing segments directly.
                        if b_secure_delete {
                            if e_detail == FTS5_DETAIL_NONE {
                                if i_off < n_doclist && bt(p_doclist, i_off) == 0x00 {
                                    self.flush_secure_delete(s, z_term, i_rowid)?;
                                    i_off += 1;
                                    if i_off < n_doclist && bt(p_doclist, i_off) == 0x00 {
                                        i_off += 1;
                                    } else {
                                        continue;
                                    }
                                }
                            } else {
                                let (_, b_del, _) = get_poslist_size(p_doclist, i_off);
                                if b_del {
                                    self.flush_secure_delete(s, z_term, i_rowid)?;
                                    if bt(p_doclist, i_off) == 0x01 {
                                        i_off += 1;
                                        continue;
                                    }
                                }
                            }
                        }

                        if !b_term_written {
                            self.write_append_term(&mut writer, z_term)?;
                            b_term_written = true;
                        }

                        if writer.b_first_rowid_in_page {
                            // First rowid on page.
                            let n = writer.writer.buf.len() as u16;
                            put_u16(&mut writer.writer.buf, 0, n);
                            put_varint(&mut writer.writer.buf, i_rowid as u64);
                            writer.b_first_rowid_in_page = false;
                            self.write_dlidx_append(&mut writer, i_rowid)?;
                        } else {
                            let d = (i_rowid as u64).wrapping_sub(i_prev as u64);
                            put_varint(&mut writer.writer.buf, d);
                        }
                        i_prev = i_rowid;

                        if e_detail == FTS5_DETAIL_NONE {
                            if i_off < n_doclist && bt(p_doclist, i_off) == 0 {
                                writer.writer.buf.push(0);
                                i_off += 1;
                                if i_off < n_doclist && bt(p_doclist, i_off) == 0 {
                                    writer.writer.buf.push(0);
                                    i_off += 1;
                                }
                            }
                            if (writer.writer.buf.len() + writer.writer.pgidx.len()) as i64 >= pgsz
                            {
                                self.write_flush_leaf(&mut writer)?;
                            }
                        } else {
                            let (n_pos, b_del, l) = get_poslist_size(p_doclist, i_off);
                            let mut n_copy = l;
                            if b_del && b_secure_delete {
                                put_varint(&mut writer.writer.buf, (i64::from(n_pos) * 2) as u64);
                                i_off += n_copy;
                                n_copy = i64::from(n_pos);
                            } else {
                                n_copy += i64::from(n_pos);
                            }
                            let fill = (writer.writer.buf.len() + writer.writer.pgidx.len()) as i64;
                            if fill + n_copy <= pgsz {
                                // The entire poslist will fit on the current leaf.
                                writer
                                    .writer
                                    .buf
                                    .extend_from_slice(sub(p_doclist, i_off, n_copy));
                            } else {
                                // Break the poslist into sections; each varint
                                // must be stored contiguously.
                                let p_poslist = sl(p_doclist, i_off);
                                let mut i_pos: i64 = 0;
                                loop {
                                    let n_space = pgsz
                                        - writer.writer.buf.len() as i64
                                        - writer.writer.pgidx.len() as i64;
                                    let n = if n_copy - i_pos <= n_space {
                                        n_copy - i_pos
                                    } else {
                                        poslist_prefix(sl(p_poslist, i_pos), n_space)
                                    };
                                    writer
                                        .writer
                                        .buf
                                        .extend_from_slice(sub(p_poslist, i_pos, n));
                                    i_pos += n.max(1);
                                    if (writer.writer.buf.len() + writer.writer.pgidx.len()) as i64
                                        >= pgsz
                                    {
                                        self.write_flush_leaf(&mut writer)?;
                                    }
                                    if i_pos >= n_copy {
                                        break;
                                    }
                                }
                            }
                            i_off += n_copy;
                        }
                    }
                }
                hash.scan_next();
            }
            pgno_last = self.write_finish(&mut writer)?;

            if pgno_last > 0 {
                // Update the structure.
                if s.a_level.is_empty() {
                    structure_add_level(s);
                }
                let mut seg = Fts5StructureSegment {
                    i_segid,
                    pgno_first: 1,
                    pgno_last,
                    ..Default::default()
                };
                if s.n_origin_cntr > 0 {
                    seg.i_origin1 = s.n_origin_cntr;
                    seg.i_origin2 = s.n_origin_cntr;
                    seg.n_entry = self.p.n_pending_row as i64 as u64;
                    s.n_origin_cntr += 1;
                }
                s.a_level[0].a_seg.push(seg);
                s.n_segment += 1;
                structure_promote(0, s);
            }
        }

        let n_leaf = pgno_last + self.p.n_contentless_delete;
        self.index_automerge(s, n_leaf)?;
        self.index_crisismerge(s)?;
        self.structure_write(s)
    }

    /// `fts5IndexFlush`.
    pub(super) fn index_flush(&mut self) -> Result<()> {
        // Unless it is empty, flush the hash table to disk.
        if let Some(e) = &self.p.flush_rc {
            return Err(e.clone());
        }
        if self.p.n_pending_data != 0 || self.p.n_contentless_delete != 0 {
            match self.flush_one_hash() {
                Ok(()) => {
                    if let Some(h) = self.p.p_hash.as_mut() {
                        h.clear();
                    }
                    self.p.n_pending_data = 0;
                    self.p.n_pending_row = 0;
                    self.p.n_contentless_delete = 0;
                }
                Err(e) => {
                    self.p.flush_rc = Some(e.clone());
                    return Err(e);
                }
            }
        }
        Ok(())
    }

    /// `sqlite3Fts5IndexOptimize`.
    pub(super) fn index_optimize(&mut self) -> Result<()> {
        self.index_flush()?;
        let ps = self.structure_read()?;
        self.structure_invalidate();
        let new = index_optimize_struct(&ps);
        drop(ps);
        if let Some(mut new) = new {
            let s = Rc::make_mut(&mut new);
            let Some(i_lvl) = s.a_level.iter().position(|l| !l.a_seg.is_empty()) else {
                return Ok(());
            };
            while i_lvl < s.a_level.len() && !s.a_level[i_lvl].a_seg.is_empty() {
                let mut n_rem = FTS5_OPT_WORK_UNIT;
                self.index_merge_level(s, i_lvl, Some(&mut n_rem))?;
            }
            self.structure_write(s)?;
        }
        Ok(())
    }

    /// `sqlite3Fts5IndexMerge`.
    pub(super) fn index_merge_cmd(&mut self, mut n_merge: i32) -> Result<()> {
        self.index_flush()?;
        let ps = self.structure_read()?;
        let mut n_min = self.cfg.n_usermerge;
        self.structure_invalidate();
        let mut cur = Some(ps);
        if n_merge < 0 {
            let new = cur.as_ref().and_then(index_optimize_struct);
            cur = new;
            n_min = 1;
            n_merge = if n_merge == i32::MIN {
                i32::MAX
            } else {
                -n_merge
            };
        }
        if let Some(mut ps) = cur
            && !ps.a_level.is_empty()
        {
            let s = Rc::make_mut(&mut ps);
            if self.index_merge(s, n_merge, n_min)? {
                self.structure_write(s)?;
            }
        }
        Ok(())
    }

    // ---- tombstones (contentless_delete=1) -----------------------------

    /// `fts5IndexTombstoneRehash`: returns non-zero if a page became
    /// overfull.
    fn index_tombstone_rehash(
        &mut self,
        seg: &Fts5StructureSegment,
        p_data1: Option<&Fts5Data>,
        i_pg1: i32,
        sz_key: i64,
        ap_out: &mut [Fts5Data],
    ) -> Result<i32> {
        let n_out = ap_out.len() as i64;
        // Initialize the headers of all the output pages.
        for pg in ap_out.iter_mut() {
            pg.p[0] = sz_key as u8;
            put_u32(&mut pg.p, 4, 0);
        }
        let mut res = 0;
        let mut ii = 0;
        while res == 0 && ii < seg.n_pg_tombstone {
            let owned;
            let data: &Fts5Data = if let Some(d) = p_data1.filter(|_| i_pg1 == ii) {
                d
            } else {
                owned = self.data_read(tombstone_rowid(seg.i_segid, ii))?;
                &owned
            };
            let sz_key_in = tombstone_keysize(data);
            let n_slot_in = (i64::from(data.nn) - 8) / sz_key_in;
            for i_in in 0..n_slot_in.max(0) {
                let off = 8 + i_in * sz_key_in;
                let i_val = if sz_key_in == 4 {
                    u64::from(get_u32(&data.p, off))
                } else {
                    get_u64(&data.p, off)
                };
                if i_val != 0 {
                    let pg = &mut ap_out[(i_val % n_out as u64) as usize];
                    res = index_tombstone_add_to_page(pg, false, n_out, i_val);
                    if res != 0 {
                        break;
                    }
                }
            }
            // If this is page 0 of the old hash, copy the rowid-0-flag.
            if ii == 0 {
                ap_out[0].p[1] = bt(&data.p, 1);
            }
            ii += 1;
        }
        Ok(res)
    }

    /// `fts5IndexTombstoneRebuild`: the pages of the new hash table.
    fn index_tombstone_rebuild(
        &mut self,
        seg: &Fts5StructureSegment,
        p_data1: Option<&Fts5Data>,
        i_pg1: i32,
        sz_key: i64,
    ) -> Result<Vec<Fts5Data>> {
        const MINSLOT: i64 = 32;
        let n_slot_per_page = MINSLOT.max((i64::from(self.cfg.pgsz) - 8) / sz_key);
        let mut n_slot: i64 = 0;
        let mut n_out: i64 = 0;

        if seg.n_pg_tombstone == 0 {
            // Case 1.
            n_out = 1;
            n_slot = MINSLOT;
        } else if seg.n_pg_tombstone == 1 {
            // Case 2.
            let n_elem = p_data1.map_or(0, |d| get_u32(&d.p, 4));
            if n_elem > (n_slot_per_page as u32) / 4 {
                n_out = 0;
            } else {
                n_out = 1;
                n_slot = (i64::from(n_elem) * 4).max(MINSLOT);
            }
        }
        if n_out == 0 {
            // Case 3.
            n_out = i64::from(seg.n_pg_tombstone) * 2 + 1;
            n_slot = n_slot_per_page;
        }

        loop {
            let sz_page = (8 + n_slot * sz_key) as usize;
            let mut ap_out: Vec<Fts5Data> = (0..n_out)
                .map(|_| {
                    let mut d = Fts5Data::new(alloc::vec![0u8; sz_page]);
                    d.sz_leaf = 0;
                    d
                })
                .collect();
            let res = self.index_tombstone_rehash(seg, p_data1, i_pg1, sz_key, &mut ap_out)?;
            if res == 0 {
                return Ok(ap_out);
            }
            // Not possible to rebuild the hash table: try with more pages.
            n_slot = n_slot_per_page;
            n_out = n_out * 2 + 1;
        }
    }

    /// `fts5IndexTombstoneAdd`: add a tombstone for `i_rowid` to the
    /// segment at `loc` of the cached structure.
    fn index_tombstone_add(&mut self, loc: (usize, usize), i_rowid: u64) -> Result<()> {
        self.p.n_contentless_delete += 1;
        let seg = {
            let s = self.p.p_struct.as_ref().ok_or_else(fts5_corrupt)?;
            s.a_level[loc.0].a_seg[loc.1]
        };
        let mut p_pg: Option<Fts5Data> = None;
        let mut i_pg: i32 = -1;

        if seg.n_pg_tombstone > 0 {
            i_pg = (i_rowid % seg.n_pg_tombstone as u64) as i32;
            let mut pg = self.data_read(tombstone_rowid(seg.i_segid, i_pg))?;
            if index_tombstone_add_to_page(&mut pg, false, i64::from(seg.n_pg_tombstone), i_rowid)
                == 0
            {
                let out = pg.bytes().to_vec();
                return self.data_write(tombstone_rowid(seg.i_segid, i_pg), &out);
            }
            p_pg = Some(pg);
        }

        // Have to rebuild the hash table. First figure out the key-size.
        let mut sz_key = p_pg.as_ref().map_or(4, tombstone_keysize);
        if i_rowid > 0xFFFF_FFFF {
            sz_key = 8;
        }

        // Rebuild the hash table.
        let mut ap_hash = self.index_tombstone_rebuild(&seg, p_pg.as_ref(), i_pg, sz_key)?;
        let n_hash = ap_hash.len();
        if n_hash > 0 {
            let i = (i_rowid % n_hash as u64) as usize;
            index_tombstone_add_to_page(&mut ap_hash[i], true, n_hash as i64, i_rowid);
            for (ii, pg) in ap_hash.iter().enumerate() {
                let id = tombstone_rowid(seg.i_segid, ii as i32);
                self.data_write(id, pg.bytes())?;
            }
            let s = {
                let ps = self.p.p_struct.as_mut().ok_or_else(fts5_corrupt)?;
                let s = Rc::make_mut(ps);
                s.a_level[loc.0].a_seg[loc.1].n_pg_tombstone = n_hash as i32;
                s.clone()
            };
            self.structure_write(&s)?;
        }
        Ok(())
    }

    /// `sqlite3Fts5IndexContentlessDelete`.
    pub(super) fn index_contentless_delete(&mut self, i_origin: i64, i_rowid: i64) -> Result<()> {
        let ps = self.structure_read()?;
        let mut b_found = false;
        for i_lvl in (0..ps.a_level.len()).rev() {
            for i_seg in (0..ps.a_level[i_lvl].a_seg.len()).rev() {
                let seg = ps.a_level[i_lvl].a_seg[i_seg];
                if seg.i_origin1 <= i_origin as u64 && seg.i_origin2 >= i_origin as u64 {
                    if !b_found {
                        let cur = self.p.p_struct.as_mut().ok_or_else(fts5_corrupt)?;
                        Rc::make_mut(cur).a_level[i_lvl].a_seg[i_seg].n_entry_tombstone += 1;
                        b_found = true;
                    }
                    self.index_tombstone_add((i_lvl, i_seg), i_rowid as u64)?;
                }
            }
        }
        Ok(())
    }
}

/// `fts5AllocateSegid`.
fn allocate_segid(s: &Fts5Structure) -> Result<i32> {
    if s.n_segment >= FTS5_MAX_SEGMENT {
        return Err(sqlite_full());
    }
    const N: usize = (FTS5_MAX_SEGMENT as usize).div_ceil(32);
    let mut a_used = [0u32; N];
    for lvl in &s.a_level {
        for seg in &lvl.a_seg {
            let i_id = seg.i_segid;
            if i_id <= FTS5_MAX_SEGMENT && i_id > 0 {
                a_used[((i_id - 1) / 32) as usize] |= 1u32 << ((i_id - 1) % 32);
            }
        }
    }
    let mut i = 0;
    while i < N && a_used[i] == 0xFFFF_FFFF {
        i += 1;
    }
    if i >= N {
        return Err(sqlite_full());
    }
    let mask = a_used[i];
    let mut i_segid = 0;
    while mask & (1u32 << i_segid) != 0 {
        i_segid += 1;
    }
    Ok(i_segid + 1 + (i as i32) * 32)
}

/// `fts5IndexOptimizeStruct`.
fn index_optimize_struct(s: &Rc<Fts5Structure>) -> Option<Rc<Fts5Structure>> {
    let n_seg = s.n_segment;
    if n_seg == 0 {
        return None;
    }
    for lvl in &s.a_level {
        let n_this = lvl.a_seg.len() as i32;
        let n_merge = lvl.n_merge;
        if n_this > 0 && (n_this == n_seg || (n_this == n_seg - 1 && n_merge == n_this)) {
            if n_seg == 1 && n_this == 1 && lvl.a_seg[0].n_pg_tombstone == 0 {
                return None;
            }
            return Some(Rc::clone(s));
        }
    }
    let n_level = (s.a_level.len() + 1).min(FTS5_MAX_LEVEL);
    let mut new = Fts5Structure {
        n_write_counter: s.n_write_counter,
        n_origin_cntr: s.n_origin_cntr,
        n_segment: n_seg,
        a_level: alloc::vec![Fts5StructureLevel::default(); n_level],
    };
    // Add all segments, oldest first, to the last level.
    let out = &mut new.a_level[n_level - 1].a_seg;
    for lvl in s.a_level.iter().rev() {
        out.extend_from_slice(&lvl.a_seg);
    }
    Some(Rc::new(new))
}
