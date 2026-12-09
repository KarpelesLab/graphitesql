//! fts5_index.c: `sqlite3Fts5IndexQuery` — straight index lookups, prefix
//! queries merged from many terms (`fts5SetupPrefixIter`,
//! `fts5MergePrefixLists`) and the tokendata=1 machinery
//! (`Fts5TokenDataIter`, `sqlite3Fts5IterToken`).

use super::iter::{FTS5_SEGITER_ONETERM, Fts5Iter};
use super::*;
use crate::vtab::vm_fts5::buffer::{Fts5PoslistReader, poslist_next64, poslist_safe_append};
use crate::vtab::vm_fts5::config::{FTS5_DETAIL_FULL, FTS5_DETAIL_NONE};
use alloc::boxed::Box;

/// The `xVisit` callback of `fts5VisitEntries`.
type VisitFn<'a> = dyn FnMut(&mut Ctx<'_>, &Fts5Iter, Option<&[u8]>) -> Result<()> + 'a;

/// `FTS5_MERGE_NLIST`.
const FTS5_MERGE_NLIST: usize = 16;

/// `struct Fts5TokenDataMap`.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Fts5TokenDataMap {
    /// `iRowid`.
    i_rowid: i64,
    /// `iPos`.
    i_pos: i64,
    /// `iIter`.
    i_iter: i32,
    /// `nByte`.
    n_byte: i32,
}

/// `struct Fts5TokenDataIter`.
#[derive(Debug, Clone, Default)]
pub(crate) struct Fts5TokenDataIter {
    /// `aMap[]` (`nMap` is its length).
    pub(super) a_map: Vec<Fts5TokenDataMap>,
    /// `terms` (prefix queries).
    terms: Vec<u8>,
    /// `apIter[]` (full-token tokendata queries).
    ap_iter: Vec<Fts5Iter>,
}

impl Fts5TokenDataIter {
    /// `fts5TokendataIterAppendMap`.
    fn append_map(&mut self, i_iter: i32, n_byte: i32, i_rowid: i64, i_pos: i64) {
        self.a_map.push(Fts5TokenDataMap {
            i_rowid,
            i_pos,
            i_iter,
            n_byte,
        });
    }

    /// `fts5TokendataIterSortMap` (a stable merge sort in C).
    fn sort_map(&mut self) {
        self.a_map.sort_by_key(|a| (a.i_rowid, a.i_pos));
    }
}

/// `struct Fts5DoclistIter` (offsets into one buffer).
#[derive(Debug, Clone, Copy, Default)]
struct Fts5DoclistIter {
    /// `aEof` (the buffer length).
    a_eof: usize,
    /// `iRowid`.
    i_rowid: i64,
    /// `aPoslist` (`None` at EOF).
    a_poslist: Option<usize>,
    /// `nPoslist`.
    n_poslist: usize,
    /// `nSize`.
    n_size: usize,
}

impl Fts5DoclistIter {
    /// `fts5DoclistIterNext`.
    fn next(&mut self, buf: &[u8]) {
        let Some(ap) = self.a_poslist else {
            return;
        };
        let mut p = ap + self.n_size + self.n_poslist;
        if p >= self.a_eof {
            self.a_poslist = None;
        } else {
            let (d, n) = gv(buf, p as i64);
            p += n as usize;
            self.i_rowid = self.i_rowid.wrapping_add(d as i64);
            // Read position list size.
            if byte_at(buf, p) & 0x80 != 0 {
                let (n_pos, n) = gv32(buf, p as i64);
                self.n_size = n as usize;
                self.n_poslist = (n_pos >> 1) as usize;
            } else {
                self.n_poslist = usize::from(byte_at(buf, p) >> 1);
                self.n_size = 1;
            }
            self.a_poslist = Some(p);
            if p + self.n_poslist > self.a_eof {
                self.a_poslist = None;
            }
        }
    }

    /// `fts5DoclistIterInit`.
    fn init(buf: &[u8]) -> Fts5DoclistIter {
        let mut it = Fts5DoclistIter::default();
        if !buf.is_empty() {
            it.a_poslist = Some(0);
            it.a_eof = buf.len();
            it.n_size = 0;
            it.n_poslist = 0;
            // The first call reads the first rowid at offset 0.
            let mut p = 0usize;
            let (d, n) = gv(buf, 0);
            p += n as usize;
            it.i_rowid = d as i64;
            if byte_at(buf, p) & 0x80 != 0 {
                let (n_pos, n) = gv32(buf, p as i64);
                it.n_size = n as usize;
                it.n_poslist = (n_pos >> 1) as usize;
            } else {
                it.n_poslist = usize::from(byte_at(buf, p) >> 1);
                it.n_size = 1;
            }
            it.a_poslist = Some(p);
            if p + it.n_poslist > it.a_eof {
                it.a_poslist = None;
            }
        }
        it
    }
}

/// `fts5NextRowid`.
fn next_rowid(buf: &[u8], pi_off: &mut i64, pi_rowid: &mut i64) {
    let i = *pi_off;
    if i >= buf.len() as i64 {
        *pi_off = -1;
    } else {
        let (v, n) = gv(buf, i);
        *pi_off = i + n;
        *pi_rowid = pi_rowid.wrapping_add(v as i64);
    }
}

/// `fts5MergeRowidLists` (detail=none): merge `a_buf[0]` into `p1`.
fn merge_rowid_lists(p1: &mut Vec<u8>, a_buf: &[Vec<u8>]) {
    let p2: &[u8] = &a_buf[0];
    let mut i1: i64 = 0;
    let mut i2: i64 = 0;
    let mut i_rowid1: i64 = 0;
    let mut i_rowid2: i64 = 0;
    let mut i_out: i64 = 0;
    let mut out: Vec<u8> = Vec::with_capacity(p1.len() + p2.len() + 9);
    next_rowid(p1, &mut i1, &mut i_rowid1);
    next_rowid(p2, &mut i2, &mut i_rowid2);
    while i1 >= 0 || i2 >= 0 {
        if i1 >= 0 && (i2 < 0 || i_rowid1 < i_rowid2) {
            put_varint(&mut out, (i_rowid1 as u64).wrapping_sub(i_out as u64));
            i_out = i_rowid1;
            next_rowid(p1, &mut i1, &mut i_rowid1);
        } else {
            put_varint(&mut out, (i_rowid2 as u64).wrapping_sub(i_out as u64));
            i_out = i_rowid2;
            if i1 >= 0 && i_rowid1 == i_rowid2 {
                next_rowid(p1, &mut i1, &mut i_rowid1);
            }
            next_rowid(p2, &mut i2, &mut i_rowid2);
        }
    }
    *p1 = out;
}

/// `struct PrefixMerger`.
#[derive(Debug, Clone, Copy, Default)]
struct PrefixMerger {
    /// `iter`.
    iter: Fts5DoclistIter,
    /// `iPos`.
    i_pos: i64,
    /// `iOff`.
    i_off: usize,
    /// `aPos` (an offset into the merger's buffer).
    a_pos: usize,
    /// `pNext`.
    p_next: Option<usize>,
}

/// `fts5PrefixMergerInsertByRowid`.
fn prefix_merger_insert_by_rowid(m: &mut [PrefixMerger], head: &mut Option<usize>, p: usize) {
    if m[p].iter.a_poslist.is_some() {
        let mut prev: Option<usize> = None;
        let mut cur = *head;
        while let Some(c) = cur {
            if m[p].iter.i_rowid > m[c].iter.i_rowid {
                prev = Some(c);
                cur = m[c].p_next;
            } else {
                break;
            }
        }
        m[p].p_next = cur;
        match prev {
            None => *head = Some(p),
            Some(pr) => m[pr].p_next = Some(p),
        }
    }
}

/// `fts5PrefixMergerInsertByPosition`.
fn prefix_merger_insert_by_position(m: &mut [PrefixMerger], head: &mut Option<usize>, p: usize) {
    if m[p].i_pos >= 0 {
        let mut prev: Option<usize> = None;
        let mut cur = *head;
        while let Some(c) = cur {
            if m[p].i_pos > m[c].i_pos {
                prev = Some(c);
                cur = m[c].p_next;
            } else {
                break;
            }
        }
        m[p].p_next = cur;
        match prev {
            None => *head = Some(p),
            Some(pr) => m[pr].p_next = Some(p),
        }
    }
}

/// `fts5PrefixMergerNextPosition`.
fn prefix_merger_next_position(m: &mut PrefixMerger, buf: &[u8]) {
    let pl = sub(buf, m.a_pos as i64, m.iter.n_poslist as i64);
    poslist_next64(pl, &mut m.i_off, &mut m.i_pos);
}

impl Ctx<'_> {
    /// `fts5MergePrefixLists`: merge the doclists `a_buf[]` into `p1`.
    fn merge_prefix_lists(&mut self, p1: &mut Vec<u8>, a_buf: &[Vec<u8>]) -> Result<()> {
        let n_buf = a_buf.len();
        let bufs: Vec<&[u8]> = a_buf
            .iter()
            .map(|b| b.as_slice())
            .chain(core::iter::once(p1.as_slice()))
            .collect();
        let mut m = alloc::vec![PrefixMerger::default(); n_buf + 1];
        let mut head: Option<usize> = Some(n_buf);
        let mut n_out = 0usize;
        let mut i_last_rowid: i64 = 0;

        // Initialize a doclist-iterator for each input buffer, in a list in
        // ascending order of rowid.
        m[n_buf].iter = Fts5DoclistIter::init(bufs[n_buf]);
        for i in 0..n_buf {
            m[i].iter = Fts5DoclistIter::init(bufs[i]);
            prefix_merger_insert_by_rowid(&mut m, &mut head, i);
            n_out += a_buf[i].len();
        }
        if n_out == 0 {
            return Ok(());
        }
        // Note: in C the head starts as aMerger[nBuf] even when p1 is empty
        // (aPoslist==0); InsertByRowid then never links before it... C uses
        // pHead = &aMerger[nBuf] unconditionally.
        let mut out: Vec<u8> = Vec::with_capacity(n_out + p1.len() + 9 + 10 * n_buf);

        while let Some(h) = head {
            // fts5MergeAppendDocid
            let rid = m[h].iter.i_rowid;
            put_varint(&mut out, (rid as u64).wrapping_sub(i_last_rowid as u64));
            i_last_rowid = rid;

            if m[h]
                .p_next
                .is_some_and(|n| i_last_rowid == m[n].iter.i_rowid)
            {
                // Merge data from two or more poslists.
                let mut i_prev: i64 = 0;
                let mut n_tmp = FTS5_DATA_ZERO_PADDING;
                let mut p_save = Some(h);
                head = None;
                while let Some(s) = p_save.filter(|&s| m[s].iter.i_rowid == i_last_rowid) {
                    let next = m[s].p_next;
                    m[s].i_off = 0;
                    m[s].i_pos = 0;
                    m[s].a_pos = m[s].iter.a_poslist.unwrap_or(0) + m[s].iter.n_size;
                    let buf = bufs[s];
                    prefix_merger_next_position(&mut m[s], buf);
                    n_tmp += m[s].iter.n_poslist + 10;
                    prefix_merger_insert_by_position(&mut m, &mut head, s);
                    p_save = next;
                }

                let Some(h0) = head.filter(|&h| m[h].p_next.is_some()) else {
                    return Err(self.corrupt_idx());
                };
                let mut tmp: Vec<u8> = Vec::with_capacity(n_tmp + n_buf * 10);

                let p_this = h0;
                head = m[p_this].p_next;
                poslist_safe_append(&mut tmp, &mut i_prev, m[p_this].i_pos);
                prefix_merger_next_position(&mut m[p_this], bufs[p_this]);
                prefix_merger_insert_by_position(&mut m, &mut head, p_this);

                while let Some(h) = head.filter(|&h| m[h].p_next.is_some()) {
                    let p_this = h;
                    if m[p_this].i_pos != i_prev {
                        poslist_safe_append(&mut tmp, &mut i_prev, m[p_this].i_pos);
                    }
                    prefix_merger_next_position(&mut m[p_this], bufs[p_this]);
                    head = m[p_this].p_next;
                    prefix_merger_insert_by_position(&mut m, &mut head, p_this);
                }

                let Some(h) = head else {
                    return Err(self.corrupt_idx());
                };
                if m[h].i_pos != i_prev {
                    poslist_safe_append(&mut tmp, &mut i_prev, m[h].i_pos);
                }
                let n_tail = m[h].iter.n_poslist as i64 - m[h].i_off as i64;

                if n_tail < 0 || tmp.len() as i64 + n_tail > (n_tmp - FTS5_DATA_ZERO_PADDING) as i64
                {
                    return Err(self.corrupt_idx());
                }
                put_varint(&mut out, ((tmp.len() as i64 + n_tail) * 2) as u64);
                out.extend_from_slice(&tmp);
                if n_tail > 0 {
                    out.extend_from_slice(sub(bufs[h], (m[h].a_pos + m[h].i_off) as i64, n_tail));
                }

                head = p_save;
                for i in 0..n_buf + 1 {
                    if m[i].iter.a_poslist.is_some() && m[i].iter.i_rowid == i_last_rowid {
                        m[i].iter.next(bufs[i]);
                        prefix_merger_insert_by_rowid(&mut m, &mut head, i);
                    }
                }
            } else {
                // Copy poslist from pHead to output.
                let p_this = h;
                let it = m[p_this].iter;
                out.extend_from_slice(sub(
                    bufs[p_this],
                    it.a_poslist.unwrap_or(0) as i64,
                    (it.n_poslist + it.n_size) as i64,
                ));
                m[p_this].iter.next(bufs[p_this]);
                head = m[p_this].p_next;
                prefix_merger_insert_by_rowid(&mut m, &mut head, p_this);
            }
        }
        *p1 = out;
        Ok(())
    }

    /// `xMerge` of a prefix setup.
    fn prefix_merge(&mut self, b_none: bool, p1: &mut Vec<u8>, a_buf: &[Vec<u8>]) -> Result<()> {
        if b_none {
            merge_rowid_lists(p1, a_buf);
            Ok(())
        } else {
            self.merge_prefix_lists(p1, a_buf)
        }
    }

    /// `fts5VisitEntries`.
    fn visit_entries(
        &mut self,
        colset: Option<&Fts5Colset>,
        p_token: &[u8],
        b_prefix: bool,
        x_visit: &mut VisitFn<'_>,
    ) -> Result<()> {
        let flags = if b_prefix { FTS5INDEX_QUERY_SCAN } else { 0 }
            | FTS5INDEX_QUERY_SKIPEMPTY
            | FTS5INDEX_QUERY_NOOUTPUT;
        let s = self.structure_read()?;
        let mut p1 = self.multi_iter_new(&s, flags, colset, Some(p_token), -1, 0)?;
        self.iter_set_output_cb(&mut p1);
        let mut b_new_term = true;
        while !p1.b_eof {
            let i = p1.first_idx();
            self.set_outputs(&mut p1, i)?;
            let mut new_term: Option<Vec<u8>> = None;
            if b_new_term {
                let t = &p1.a_seg[i].term;
                if t.len() < p_token.len() || !t.starts_with(p_token) {
                    break;
                }
                new_term = Some(t.clone());
            }
            x_visit(self, &p1, new_term.as_deref())?;
            b_new_term = self.multi_iter_next2(&mut p1)?;
        }
        Ok(())
    }

    /// `fts5SetupPrefixIter`.
    fn setup_prefix_iter(
        &mut self,
        b_desc: bool,
        i_idx: i32,
        p_token: &mut [u8],
        colset: Option<&Fts5Colset>,
    ) -> Result<Fts5Iter> {
        let e_detail = self.e_detail();
        let b_none = e_detail == FTS5_DETAIL_NONE;
        let (n_merge, n_buf) = if b_none {
            (1usize, 32usize)
        } else {
            (FTS5_MERGE_NLIST - 1, (FTS5_MERGE_NLIST - 1) * 8)
        };
        let mut tokendata: Option<(Fts5TokenDataIter, i32, i32)> = None;
        if i_idx == 0
            && e_detail == FTS5_DETAIL_FULL
            && (self.cfg.b_insttoken || self.cfg.b_insttoken_query.get())
        {
            tokendata = Some((Fts5TokenDataIter::default(), 0, 0));
        }
        let mut a_buf: Vec<Vec<u8>> = alloc::vec![Vec::new(); n_buf];
        let mut doclist: Vec<u8> = Vec::new();
        let mut i_last_rowid: i64 = 0;
        self.structure_read()?;

        {
            let mut cb = |x: &mut Ctx<'_>, p1: &Fts5Iter, p_new: Option<&[u8]>| -> Result<()> {
                // prefixIterSetupCb
                if p1.n_data > 0 {
                    if p1.i_rowid <= i_last_rowid && !doclist.is_empty() {
                        let mut i = 0;
                        while !doclist.is_empty() {
                            let i1 = i * n_merge;
                            if i1 + n_merge > n_buf {
                                break;
                            }
                            let mut stored = false;
                            for b in a_buf.iter_mut().skip(i1).take(n_merge) {
                                if b.is_empty() {
                                    core::mem::swap(&mut doclist, b);
                                    doclist.clear();
                                    stored = true;
                                    break;
                                }
                            }
                            if !stored {
                                x.prefix_merge(b_none, &mut doclist, &a_buf[i1..i1 + n_merge])?;
                                for b in a_buf.iter_mut().skip(i1).take(n_merge) {
                                    b.clear();
                                }
                            }
                            i += 1;
                        }
                        i_last_rowid = 0;
                    }
                    // xAppend
                    let delta = (p1.i_rowid as u64).wrapping_sub(i_last_rowid as u64);
                    put_varint(&mut doclist, delta);
                    if !b_none {
                        put_varint(&mut doclist, (i64::from(p1.n_data) * 2) as u64);
                        doclist.extend_from_slice(&p1.data);
                    }
                    i_last_rowid = p1.i_rowid;
                }
                if let Some((t, i_term_off, n_term_byte)) = tokendata.as_mut() {
                    prefix_iter_setup_tokendata_cb(t, i_term_off, n_term_byte, p1, p_new);
                }
                Ok(())
            };

            // If iIdx is non-zero, it is the number of a prefix-index for
            // prefixes 1 character longer than the prefix being queried for.
            // The doclist for the prefix itself comes from the main index.
            if i_idx != 0 {
                p_token[0] = FTS5_MAIN_PREFIX;
                self.visit_entries(colset, p_token, false, &mut cb)?;
            }
            p_token[0] = FTS5_MAIN_PREFIX + i_idx as u8;
            self.visit_entries(colset, p_token, true, &mut cb)?;
        }

        let mut i = 0;
        while i < n_buf {
            self.prefix_merge(b_none, &mut doclist, &a_buf[i..i + n_merge])?;
            i += n_merge;
        }

        let data = Fts5Data::doclist(doclist);
        let mut ret = self.multi_iter_new2(data, b_desc);
        if let Some((mut t, _, _)) = tokendata {
            t.sort_map();
            ret.p_token_data_iter = Some(Box::new(t));
        }
        Ok(ret)
    }

    /// `fts5IterSetOutputsTokendata`.
    fn iter_set_outputs_tokendata(&mut self, iter: &mut Fts5Iter) {
        let e_detail = self.e_detail();
        let Some(mut t) = iter.p_token_data_iter.take() else {
            iter.b_eof = true;
            return;
        };
        let mut n_hit = 0;
        let mut i_rowid = i64::MIN;
        let mut i_min = 0usize;
        iter.n_data = 0;
        iter.data.clear();
        for (ii, p) in t.ap_iter.iter().enumerate() {
            if !p.b_eof {
                if n_hit == 0 || p.i_rowid < i_rowid {
                    i_rowid = p.i_rowid;
                    n_hit = 1;
                    iter.data.clear();
                    iter.data.extend_from_slice(&p.data);
                    iter.n_data = p.n_data;
                    i_min = ii;
                } else if p.i_rowid == i_rowid {
                    n_hit += 1;
                }
            }
        }

        if n_hit == 0 {
            iter.b_eof = true;
        } else {
            iter.b_eof = false;
            iter.i_rowid = i_rowid;
            if n_hit == 1 && e_detail == FTS5_DETAIL_FULL {
                t.append_map(i_min as i32, 0, i_rowid, -1);
            } else if n_hit > 1 && e_detail != FTS5_DETAIL_NONE {
                let mut readers: Vec<Fts5PoslistReader> = Vec::new();
                let mut to_iter: Vec<usize> = Vec::new();
                for (ii, p) in t.ap_iter.iter().enumerate() {
                    if i_rowid == p.i_rowid && !p.b_eof {
                        to_iter.push(ii);
                        readers.push(Fts5PoslistReader::init(&p.data));
                    }
                }
                iter.data.clear();
                let mut i_prev: i64 = 0;
                loop {
                    let mut i_min_pos = i64::MAX;
                    let mut i_min = 0;
                    // Find smallest position.
                    for (ii, r) in readers.iter().enumerate() {
                        if !r.b_eof && r.i_pos < i_min_pos {
                            i_min_pos = r.i_pos;
                            i_min = ii;
                        }
                    }
                    // If all readers were at EOF, break out of the loop.
                    if i_min_pos == i64::MAX {
                        break;
                    }
                    poslist_safe_append(&mut iter.data, &mut i_prev, i_min_pos);
                    readers[i_min].next();
                    if e_detail == FTS5_DETAIL_FULL {
                        t.append_map(to_iter[i_min] as i32, 0, i_rowid, i_min_pos);
                    }
                }
                iter.n_data = iter.data.len() as i32;
            }
        }
        iter.p_token_data_iter = Some(t);
    }

    /// `fts5TokendataIterNext`.
    pub(super) fn tokendata_iter_next(
        &mut self,
        iter: &mut Fts5Iter,
        b_from: bool,
        i_from: i64,
    ) -> Result<()> {
        let Some(mut t) = iter.p_token_data_iter.take() else {
            iter.b_eof = true;
            return Ok(());
        };
        let mut r = Ok(());
        for p in t.ap_iter.iter_mut() {
            if !p.b_eof && (p.i_rowid == iter.i_rowid || (b_from && p.i_rowid < i_from)) {
                r = if b_from {
                    self.multi_iter_next_from(p, i_from)
                } else {
                    self.multi_iter_next(p, false, 0)
                };
                if r.is_err() {
                    break;
                }
            }
        }
        iter.p_token_data_iter = Some(t);
        r?;
        self.iter_set_outputs_tokendata(iter);
        Ok(())
    }

    /// `fts5SetupTokendataIter`: a non-prefix query on a tokendata=1 table.
    fn setup_tokendata_iter(
        &mut self,
        p_token: &[u8],
        colset: Option<&Fts5Colset>,
    ) -> Result<Fts5Iter> {
        let flags = FTS5INDEX_QUERY_SCANONETERM | FTS5INDEX_QUERY_SCAN;
        self.index_flush()?;
        let s = self.structure_read()?;
        let mut set: Vec<Fts5Iter> = Vec::new();
        let mut p_small: Option<Vec<u8>> = None;

        loop {
            let mut new = Fts5Iter::alloc(s.n_segment.max(0) as usize, self.e_detail());
            let b_seek: Vec<u8> = match p_small.as_ref() {
                Some(sm) => {
                    let mut v = sm.clone();
                    v.push(0);
                    v
                }
                None => p_token.to_vec(),
            };

            let mut pos = 0usize;
            {
                let mut prev = set.last_mut();
                for (il, lvl) in s.a_level.iter().enumerate() {
                    for is in (0..lvl.a_seg.len()).rev() {
                        if pos >= new.a_seg.len() {
                            return Err(fts5_corrupt());
                        }
                        let seg = lvl.a_seg[is];
                        let mut b_done = false;
                        let mut it = Default::default();
                        if let Some(pv) = prev.as_deref_mut() {
                            let prev_it = &mut pv.a_seg[pos];
                            let small = p_small.as_deref().unwrap_or(&[]);
                            if small != prev_it.term.as_slice() {
                                it = core::mem::take(prev_it);
                                b_done = true;
                            } else if prev_it
                                .p_leaf
                                .as_ref()
                                .is_some_and(|l| prev_it.i_endof_doclist > i64::from(l.sz_leaf))
                            {
                                self.seg_iter_next_init(
                                    &b_seek[..b_seek.len() - 1],
                                    seg,
                                    (il, is),
                                    &mut it,
                                )?;
                                b_done = true;
                            }
                        }
                        if !b_done {
                            self.seg_iter_seek_init(&b_seek, flags, seg, (il, is), &mut it)?;
                        }
                        if let Some(pv) = prev.as_deref_mut() {
                            if let Some(ta) = pv.a_seg[pos].p_tomb_array.as_ref() {
                                it.p_tomb_array = Some(Rc::clone(ta));
                            }
                        } else {
                            self.seg_iter_alloc_tombstone(&mut it);
                        }
                        new.a_seg[pos] = it;
                        pos += 1;
                    }
                }
                // fts5TokendataSetTermIfEof
                if let (Some(pv), Some(sm)) = (prev, p_small.as_ref())
                    && pv.a_seg[0].p_leaf.is_none()
                {
                    pv.a_seg[0].term.clone_from(sm);
                }
            }

            new.b_skip_empty = true;
            new.p_colset = colset.cloned();
            self.iter_set_output_cb(&mut new);

            // Find the smallest term that any segment-iterator points to.
            // Set any iterator that points to a term that does not match
            // pToken to EOF.
            p_small = None;
            for it in new.a_seg.iter_mut() {
                if !is_tokendata_prefix(&it.term, p_token) {
                    it.p_leaf = None;
                }
                if it.p_leaf.is_some()
                    && p_small
                        .as_ref()
                        .is_none_or(|sm| sm.as_slice() > it.term.as_slice())
                {
                    p_small = Some(it.term.clone());
                }
            }
            if p_small.is_none() {
                break;
            }
            set.push(new);
        }

        for it in set.iter_mut() {
            for seg in it.a_seg.iter_mut() {
                seg.flags |= FTS5_SEGITER_ONETERM;
            }
            self.multi_iter_finish_setup(it)?;
        }

        let mut ret = Fts5Iter::alloc(0, self.e_detail());
        ret.n_seg = 0;
        if set.is_empty() {
            ret.p_token_data_iter = Some(Box::default());
            ret.b_eof = true;
        } else {
            ret.p_token_data_iter = Some(Box::new(Fts5TokenDataIter {
                ap_iter: set,
                ..Default::default()
            }));
            self.iter_set_outputs_tokendata(&mut ret);
        }
        Ok(ret)
    }

    /// `sqlite3Fts5IndexQuery`.
    pub(super) fn index_query(
        &mut self,
        p_token: &[u8],
        flags: i32,
        colset: Option<&Fts5Colset>,
    ) -> Result<Fts5Iter> {
        let mut buf: Vec<u8> = Vec::with_capacity(p_token.len() + 1);
        buf.push(0);
        buf.extend_from_slice(p_token);
        let mut b_tokendata = self.cfg.b_tokendata;
        let n_prefix = (self.cfg.n_prefix.max(0) as usize).min(self.cfg.a_prefix.len());

        // NOTOKENDATA / SCAN: treat each token of a tokendata=1 table
        // individually.
        if flags & (FTS5INDEX_QUERY_NOTOKENDATA | FTS5INDEX_QUERY_SCAN) != 0 {
            b_tokendata = false;
        }
        // fts5SetupTokendataIter() flushes the hash table: on a tokendata=1
        // table, flush first.
        if self.cfg.b_tokendata {
            self.index_flush()?;
        }

        // Figure out which index to search.
        let mut i_idx = 0usize;
        let mut i_prefix_idx = 0i32;
        if flags & FTS5INDEX_QUERY_PREFIX != 0 {
            let n_char = index_charlen(p_token);
            i_idx = 1;
            while i_idx <= n_prefix {
                let n_idx_char = self.cfg.a_prefix[i_idx - 1];
                if n_idx_char == n_char {
                    break;
                }
                if n_idx_char == n_char + 1 {
                    i_prefix_idx = i_idx as i32;
                }
                i_idx += 1;
            }
        }

        if b_tokendata && i_idx == 0 {
            buf[0] = FTS5_MAIN_PREFIX;
            self.setup_tokendata_iter(&buf, colset)
        } else if i_idx <= n_prefix {
            // Straight index lookup.
            let s = self.structure_read()?;
            buf[0] = FTS5_MAIN_PREFIX + i_idx as u8;
            self.multi_iter_new(
                &s,
                flags | FTS5INDEX_QUERY_SKIPEMPTY,
                colset,
                Some(&buf),
                -1,
                0,
            )
        } else {
            // Scan multiple terms in the main index for a prefix query.
            let b_desc = flags & FTS5INDEX_QUERY_DESC != 0;
            let mut ret = self.setup_prefix_iter(b_desc, i_prefix_idx, &mut buf, colset)?;
            self.iter_set_output_cb(&mut ret);
            let i = ret.first_idx();
            if ret.a_seg[i].p_leaf.is_some() {
                self.set_outputs(&mut ret, i)?;
            }
            Ok(ret)
        }
    }

    /// `fts5SetupPrefixIterTokendata`.
    fn setup_prefix_iter_tokendata(&mut self, iter: &mut Fts5Iter, p_token: &[u8]) -> Result<()> {
        let mut t = Fts5TokenDataIter::default();
        let mut token: Vec<u8> = Vec::with_capacity(p_token.len() + 1);
        token.push(FTS5_MAIN_PREFIX);
        token.extend_from_slice(p_token);
        let mut i_term_off = 0;
        let mut n_term_byte = 0;
        self.visit_entries(None, &token, true, &mut |_, p1, p_new| {
            prefix_iter_setup_tokendata_cb(&mut t, &mut i_term_off, &mut n_term_byte, p1, p_new);
            Ok(())
        })?;
        t.sort_map();
        iter.p_token_data_iter = Some(Box::new(t));
        Ok(())
    }

    /// `sqlite3Fts5IterToken`.
    pub(super) fn iter_token(
        &mut self,
        iter: &mut Fts5Iter,
        p_token: &[u8],
        i_rowid: i64,
        i_col: i32,
        i_off: i32,
    ) -> Result<Vec<u8>> {
        let i_pos = (i64::from(i_col) << 32) + i64::from(i_off);
        if iter.p_token_data_iter.is_none() {
            self.setup_prefix_iter_tokendata(iter, p_token)?;
        }
        let t = iter.p_token_data_iter.as_ref().expect("tokendata");
        let a_map = &t.a_map;
        let mut i1 = 0usize;
        let mut i2 = a_map.len();
        let mut i_test = 0usize;
        while i2 > i1 {
            i_test = (i1 + i2) / 2;
            let m = &a_map[i_test];
            if m.i_rowid < i_rowid {
                i1 = i_test + 1;
            } else if m.i_rowid > i_rowid {
                i2 = i_test;
            } else if m.i_pos < i_pos {
                if m.i_pos < 0 {
                    break;
                }
                i1 = i_test + 1;
            } else if m.i_pos > i_pos {
                i2 = i_test;
            } else {
                break;
            }
        }
        if i2 > i1 {
            let m = &a_map[i_test];
            if iter.n_seg == 0 {
                if let Some(p) = t.ap_iter.get(m.i_iter as usize) {
                    return Ok(p.a_seg[0].term.get(1..).unwrap_or(&[]).to_vec());
                }
            } else {
                return Ok(sub(&t.terms, i64::from(m.i_iter), i64::from(m.n_byte)).to_vec());
            }
        }
        Ok(Vec::new())
    }
}

impl Fts5IndexIter {
    /// `sqlite3Fts5IndexIterWriteTokendata` (without the error code: it
    /// can only fail on OOM in C).
    pub(super) fn index_iter_write_tokendata(
        &mut self,
        token: &[u8],
        i_rowid: i64,
        i_col: i32,
        i_off: i32,
    ) {
        let i_pos = (i64::from(i_col) << 32) + i64::from(i_off);
        if self.n_seg > 0 {
            // This is a prefix term iterator.
            let t = self.p_token_data_iter.get_or_insert_with(Box::default);
            let off = t.terms.len() as i32;
            t.append_map(off, token.len() as i32, i_rowid, i_pos);
            t.terms.extend_from_slice(token);
        } else if let Some(t) = self.p_token_data_iter.as_mut() {
            let found = t
                .ap_iter
                .iter()
                .position(|it| it.a_seg[0].term.get(1..) == Some(token));
            if let Some(ii) = found {
                t.append_map(ii as i32, 0, i_rowid, i_pos);
            }
        }
    }
}

/// `prefixIterSetupTokendataCb`.
fn prefix_iter_setup_tokendata_cb(
    t: &mut Fts5TokenDataIter,
    i_term_off: &mut i32,
    n_term_byte: &mut i32,
    p1: &Fts5Iter,
    p_new: Option<&[u8]>,
) {
    if let Some(new) = p_new {
        *n_term_byte = new.len() as i32 - 1;
        *i_term_off = t.terms.len() as i32;
        t.terms.extend_from_slice(new.get(1..).unwrap_or(&[]));
    }
    let mut i_pos_off = 0usize;
    let mut i_pos: i64 = 0;
    let data = sub(&p1.data, 0, i64::from(p1.n_data));
    while !poslist_next64(data, &mut i_pos_off, &mut i_pos) {
        t.append_map(*i_term_off, *n_term_byte, p1.i_rowid, i_pos);
    }
}

/// `fts5IsTokendataPrefix`.
fn is_tokendata_prefix(buf: &[u8], p_token: &[u8]) -> bool {
    buf.len() >= p_token.len()
        && buf.starts_with(p_token)
        && (buf.len() == p_token.len() || buf[p_token.len()] == 0x00)
}
