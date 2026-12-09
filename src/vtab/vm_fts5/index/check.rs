//! fts5_index.c: the integrity check (`sqlite3Fts5IndexIntegrityCheck`,
//! including the `%_idx` b-tree / doclist-index checks of each segment).
//! The SQLITE_DEBUG-only extra checks (`fts5TestTerm`,
//! `fts5TestDlidxReverse`) are not ported.

use super::*;
use crate::vtab::vm_fts5::buffer::poslist_next64;
use crate::vtab::vm_fts5::config::FTS5_DETAIL_NONE;

impl Ctx<'_> {
    /// `fts5IndexIntegrityCheckEmpty`: leaves `i_first..=i_last` exist and
    /// contain no terms; those from `i_no_rowid` contain no rowids either.
    fn index_integrity_check_empty(
        &mut self,
        seg: &Fts5StructureSegment,
        i_first: i32,
        i_no_rowid: i32,
        i_last: i32,
    ) -> Result<()> {
        let mut i = i_first;
        while i <= i_last {
            let leaf = self.leaf_read(segment_rowid(seg.i_segid, i))?;
            if !leaf_is_termless(&leaf) || (i >= i_no_rowid && leaf_first_rowid_off(&leaf) != 0) {
                return Err(self.corrupt_rowid(segment_rowid(seg.i_segid, i)));
            }
            i += 1;
        }
        Ok(())
    }

    /// `fts5IntegrityCheckPgidx`.
    fn integrity_check_pgidx(&mut self, i_rowid: i64, leaf: &Fts5Data) -> Result<()> {
        let mut i_term_off: i64 = 0;
        let mut ii = i64::from(leaf.sz_leaf);
        let sz = i64::from(leaf.sz_leaf);
        let mut buf1: Vec<u8> = Vec::new();
        let mut buf2: Vec<u8> = Vec::new();
        while ii < i64::from(leaf.nn) {
            let (n_incr, l) = gv32(&leaf.p, ii);
            ii += l;
            i_term_off += i64::from(n_incr);
            let mut i_off = i_term_off;
            if i_off >= sz {
                return Err(self.corrupt_rowid(i_rowid));
            } else if i_term_off == i64::from(n_incr) {
                let (n_byte, l) = gv32(&leaf.p, i_off);
                i_off += l;
                if i_off + i64::from(n_byte) > sz {
                    return Err(self.corrupt_rowid(i_rowid));
                }
                buf1.clear();
                buf1.extend_from_slice(sub(&leaf.p, i_off, i64::from(n_byte)));
            } else {
                let (n_keep, l) = gv32(&leaf.p, i_off);
                i_off += l;
                let (n_byte, l) = gv32(&leaf.p, i_off);
                i_off += l;
                if n_keep as usize > buf1.len() || i_off + i64::from(n_byte) > sz {
                    return Err(self.corrupt_rowid(i_rowid));
                }
                buf1.truncate(n_keep as usize);
                buf1.extend_from_slice(sub(&leaf.p, i_off, i64::from(n_byte)));
                if buffer_compare(&buf1, &buf2) != core::cmp::Ordering::Greater {
                    return Err(self.corrupt_rowid(i_rowid));
                }
            }
            buf2.clone_from(&buf1);
        }
        Ok(())
    }

    /// `fts5IndexIntegrityCheckSegment`.
    fn index_integrity_check_segment(&mut self, seg: &Fts5StructureSegment) -> Result<()> {
        let b_secure_delete = self.i_version() == FTS5_CURRENT_VERSION_SECUREDELETE;
        let mut i_idx_prev_leaf = seg.pgno_first - 1;
        let mut i_dlidx_prev_leaf = seg.pgno_last;
        if seg.pgno_first == 0 {
            return Ok(());
        }
        let rows = self.io.idx_segment_rows(seg.i_segid)?;

        // Iterate through the b-tree hierarchy.
        for (z_idx_term, idx_leaf, idx_dlidx) in rows {
            let i_idx_leaf = idx_leaf as i32;
            let b_idx_dlidx = idx_dlidx != 0;

            // If the leaf in question has already been trimmed from the
            // segment, ignore this b-tree entry.
            if i_idx_leaf < seg.pgno_first {
                continue;
            }
            if i_idx_leaf > seg.pgno_last {
                return Err(self.corrupt_rowid(segment_rowid(seg.i_segid, i_idx_leaf)));
            }
            let i_row = segment_rowid(seg.i_segid, i_idx_leaf);
            let leaf = self.leaf_read(i_row)?;

            // Check that the leaf contains at least one term, and that it is
            // equal to or larger than the split-key in zIdxTerm. Also check
            // that a rowid pointer within the page header points before the
            // term.
            if leaf.nn <= leaf.sz_leaf {
                if z_idx_term.is_empty()
                    && self.i_version() == FTS5_CURRENT_VERSION_SECUREDELETE
                    && leaf.nn == leaf.sz_leaf
                    && leaf.nn == 4
                {
                    // The very first page in a segment keeps its %_idx entry
                    // even if all its terms are removed by secure-delete.
                } else {
                    return Err(self.corrupt_rowid(i_row));
                }
            } else {
                let mut i_off = i64::from(leaf_first_term_off(&leaf));
                let i_rowid_off = i64::from(leaf_first_rowid_off(&leaf));
                if i_rowid_off >= i_off || i_off >= i64::from(leaf.sz_leaf) {
                    return Err(self.corrupt_rowid(i_row));
                }
                let (n_term, l) = gv32(&leaf.p, i_off);
                i_off += l;
                if i_off + i64::from(n_term) > i64::from(leaf.sz_leaf) {
                    return Err(self.corrupt_rowid(i_row));
                }
                let t = sub(&leaf.p, i_off, i64::from(n_term));
                if buffer_compare(t, &z_idx_term) == core::cmp::Ordering::Less {
                    return Err(self.corrupt_rowid(i_row));
                }
                self.integrity_check_pgidx(i_row, &leaf)?;
            }

            // Check that the leaves following the previous b-tree leaf exist
            // and contain no terms.
            self.index_integrity_check_empty(
                seg,
                i_idx_prev_leaf + 1,
                i_dlidx_prev_leaf + 1,
                i_idx_leaf - 1,
            )?;

            // If there is a doclist-index, check that it looks right.
            if b_idx_dlidx {
                let mut i_prev_leaf = i_idx_leaf;
                let i_segid = seg.i_segid;
                let mut i_pg = 0;
                let mut dl = self.dlidx_iter_init(false, i_segid, i_idx_leaf)?;
                while !dl.eof() {
                    // Check any rowid-less pages before the current leaf.
                    i_pg = i_prev_leaf + 1;
                    while i_pg < dl.pgno() {
                        let i_key = segment_rowid(i_segid, i_pg);
                        let leaf = self.leaf_read(i_key)?;
                        if leaf_first_rowid_off(&leaf) != 0 {
                            return Err(self.corrupt_rowid(i_key));
                        }
                        i_pg += 1;
                    }
                    i_prev_leaf = dl.pgno();

                    // Check that the leaf page indicated by the iterator
                    // really does contain the rowid suggested by the same.
                    let i_key = segment_rowid(i_segid, i_prev_leaf);
                    let leaf = self.leaf_read(i_key)?;
                    let i_rowid_off = leaf_first_rowid_off(&leaf);
                    if i_rowid_off >= leaf.sz_leaf {
                        return Err(self.corrupt_rowid(i_key));
                    } else if !b_secure_delete || i_rowid_off > 0 {
                        let i_dl_rowid = dl.rowid();
                        let i_rowid = gv(&leaf.p, i64::from(i_rowid_off)).0 as i64;
                        if i_rowid < i_dl_rowid || (!b_secure_delete && i_rowid != i_dl_rowid) {
                            return Err(self.corrupt_rowid(i_key));
                        }
                    }
                    self.dlidx_iter_next(&mut dl)?;
                }
                i_dlidx_prev_leaf = i_pg;
            } else {
                i_dlidx_prev_leaf = seg.pgno_last;
            }
            i_idx_prev_leaf = i_idx_leaf;
        }
        Ok(())
    }

    /// `sqlite3Fts5IndexIntegrityCheck`.
    pub(super) fn index_integrity_check(&mut self, cksum: u64, b_use_cksum: bool) -> Result<()> {
        let e_detail = self.e_detail();
        let mut cksum2: u64 = 0;
        let mut poslist: Vec<u8> = Vec::new();
        let flags = FTS5INDEX_QUERY_NOOUTPUT;

        // Load the FTS index structure.
        let s = self.structure_read()?;

        // Check that the internal nodes of each segment match the leaves.
        for lvl in &s.a_level {
            for seg in &lvl.a_seg {
                self.index_integrity_check_segment(seg)?;
            }
        }

        // Compute the checksum of the actual contents of the index.
        let mut iter = self.multi_iter_new(&s, flags, None, None, -1, 0)?;
        while !iter.b_eof {
            let i_rowid = iter.multi_iter_rowid();
            let z = iter.multi_iter_term().to_vec();
            if e_detail == FTS5_DETAIL_NONE {
                if !iter.multi_iter_is_empty() {
                    cksum2 ^= entry_cksum(i_rowid, 0, 0, -1, &z);
                }
            } else {
                poslist.clear();
                let i = iter.first_idx();
                let mut seg = core::mem::take(&mut iter.a_seg[i]);
                let r = self.seg_iter_poslist(&mut seg, None, &mut poslist);
                iter.a_seg[i] = seg;
                r?;
                poslist.extend_from_slice(&[0, 0, 0, 0]);
                let mut i_off = 0usize;
                let mut i_pos: i64 = 0;
                while !poslist_next64(&poslist, &mut i_off, &mut i_pos) {
                    let i_col = crate::vtab::vm_fts5::buffer::pos2column(i_pos);
                    let i_tok_off = crate::vtab::vm_fts5::buffer::pos2offset(i_pos);
                    cksum2 ^= entry_cksum(i_rowid, i_col, i_tok_off, -1, &z);
                }
            }
            self.multi_iter_next(&mut iter, false, 0)?;
        }

        if b_use_cksum && cksum != cksum2 {
            self.cfg.errmsg(format!(
                "fts5: checksum mismatch for table \"{}\"",
                self.cfg.z_name
            ));
            return Err(fts5_corrupt());
        }
        Ok(())
    }
}
