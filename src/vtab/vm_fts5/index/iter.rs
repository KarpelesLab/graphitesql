//! fts5_index.c: the doclist-index iterator (`Fts5DlidxIter`), the segment
//! iterator (`Fts5SegIter`) and the multi-segment iterator (`Fts5Iter`,
//! the `aFirst[]` tournament), with the output callbacks
//! (`fts5IterSetOutputs_*`) and the position-list chunk iteration.

use super::query::Fts5TokenDataIter;
use super::*;
use crate::vtab::vm_fts5::config::{FTS5_CURRENT_VERSION, FTS5_DETAIL_FULL, FTS5_DETAIL_NONE};
use alloc::boxed::Box;
use core::cell::RefCell;

/// `FTS5_SEGITER_ONETERM`.
pub(super) const FTS5_SEGITER_ONETERM: i32 = 0x01;
/// `FTS5_SEGITER_REVERSE`.
pub(super) const FTS5_SEGITER_REVERSE: i32 = 0x02;

/// `fts5AddPgno`.
fn add_pgno(i_pgno: i32, n_delta: i64) -> i32 {
    let i_ret = i64::from(i_pgno) + n_delta;
    if i_ret > i64::from(FTS5_MAX_PGNO) {
        FTS5_MAX_PGNO + 1
    } else {
        i_ret as i32
    }
}

// ---- doclist index iterator -------------------------------------------

/// `struct Fts5DlidxLvl`.
#[derive(Debug, Clone, Default)]
pub(super) struct Fts5DlidxLvl {
    /// `pData`.
    p_data: Option<Fts5Data>,
    /// `iOff`.
    i_off: i64,
    /// `bEof`.
    b_eof: bool,
    /// `iFirstOff`.
    i_first_off: i64,
    /// `iLeafPgno`.
    i_leaf_pgno: i32,
    /// `iRowid`.
    i_rowid: i64,
}

/// `struct Fts5DlidxIter`.
#[derive(Debug, Clone, Default)]
pub(super) struct Fts5DlidxIter {
    /// `iSegid`.
    i_segid: i32,
    /// `aLvl[]` (`nLvl` is its length).
    a_lvl: Vec<Fts5DlidxLvl>,
}

/// `fts5DlidxLvlNext`.
fn dlidx_lvl_next(lvl: &mut Fts5DlidxLvl) -> bool {
    let Some(data) = lvl.p_data.as_ref() else {
        lvl.b_eof = true;
        return true;
    };
    let p = &data.p;
    let nn = i64::from(data.nn);
    if lvl.i_off == 0 {
        lvl.i_off = 1;
        let (pg, n) = gv32(p, 1);
        lvl.i_leaf_pgno = pg;
        lvl.i_off += n;
        let (r, n) = gv(p, lvl.i_off);
        lvl.i_rowid = r as i64;
        lvl.i_off += n;
        lvl.i_first_off = lvl.i_off;
    } else {
        let mut i_off = lvl.i_off;
        while i_off < nn && bt(p, i_off) == 0 {
            i_off += 1;
        }
        if i_off < nn {
            lvl.i_leaf_pgno = add_pgno(lvl.i_leaf_pgno, i_off - lvl.i_off + 1);
            let (v, n) = gv(p, i_off);
            i_off += n;
            lvl.i_rowid = lvl.i_rowid.wrapping_add(v as i64);
            lvl.i_off = i_off;
        } else {
            lvl.b_eof = true;
        }
    }
    lvl.b_eof
}

/// `fts5DlidxLvlPrev`.
fn dlidx_lvl_prev(lvl: &mut Fts5DlidxLvl) -> bool {
    let i_off = lvl.i_off;
    if i_off <= lvl.i_first_off {
        lvl.b_eof = true;
    } else {
        lvl.i_off = 0;
        dlidx_lvl_next(lvl);
        let Some(data) = lvl.p_data.as_ref() else {
            lvl.b_eof = true;
            return true;
        };
        let a = &data.p;
        let nn = i64::from(data.nn);
        loop {
            let mut n_zero = 0;
            let mut ii = lvl.i_off;
            while ii < nn && bt(a, ii) == 0 {
                n_zero += 1;
                ii += 1;
            }
            let (delta, n) = gv(a, ii);
            ii += n;
            if ii >= i_off {
                break;
            }
            lvl.i_leaf_pgno = add_pgno(lvl.i_leaf_pgno, n_zero + 1);
            lvl.i_rowid = lvl.i_rowid.wrapping_add(delta as i64);
            lvl.i_off = ii;
        }
    }
    lvl.b_eof
}

impl Fts5DlidxIter {
    /// `fts5DlidxIterFirst`.
    fn first(&mut self) -> bool {
        for lvl in self.a_lvl.iter_mut() {
            dlidx_lvl_next(lvl);
        }
        self.eof()
    }
    /// `fts5DlidxIterEof`.
    pub(super) fn eof(&self) -> bool {
        self.a_lvl.first().is_none_or(|l| l.b_eof)
    }
    /// `fts5DlidxIterRowid`.
    pub(super) fn rowid(&self) -> i64 {
        self.a_lvl.first().map_or(0, |l| l.i_rowid)
    }
    /// `fts5DlidxIterPgno`.
    pub(super) fn pgno(&self) -> i32 {
        self.a_lvl.first().map_or(0, |l| l.i_leaf_pgno)
    }
}

// ---- segment iterator --------------------------------------------------

/// The `xNext` method of a segment iterator.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum SegNext {
    /// `fts5SegIterNext`.
    #[default]
    Normal,
    /// `fts5SegIterNext_Reverse`.
    Reverse,
    /// `fts5SegIterNext_None`.
    None,
}

/// `Fts5TombstoneArray` (shared, reference counted).
#[derive(Debug, Clone, Default)]
pub(super) struct Fts5TombstoneArray {
    /// `apTombstone[]` (`nTombstone` is its length), loaded lazily.
    ap_tombstone: Vec<Option<Fts5Data>>,
}

/// `struct Fts5SegIter`.
#[derive(Debug, Clone, Default)]
pub(super) struct Fts5SegIter {
    /// `pSeg` (a copy; `None` for the hash iterator / an empty iterator).
    pub(super) p_seg: Option<Fts5StructureSegment>,
    /// The position `(level, segment)` of `pSeg` in the structure.
    pub(super) seg_loc: Option<(usize, usize)>,
    /// `flags`.
    pub(super) flags: i32,
    /// `iLeafPgno`.
    pub(super) i_leaf_pgno: i32,
    /// `pLeaf`.
    pub(super) p_leaf: Option<Fts5Data>,
    /// `pNextLeaf`.
    pub(super) p_next_leaf: Option<Fts5Data>,
    /// `iLeafOffset`.
    pub(super) i_leaf_offset: i64,
    /// `pTombArray`.
    pub(super) p_tomb_array: Option<Rc<RefCell<Fts5TombstoneArray>>>,
    /// `xNext`.
    pub(super) x_next: SegNext,
    /// `iTermLeafPgno`.
    pub(super) i_term_leaf_pgno: i32,
    /// `iTermLeafOffset`.
    pub(super) i_term_leaf_offset: i64,
    /// `iPgidxOff`.
    pub(super) i_pgidx_off: i64,
    /// `iEndofDoclist`.
    pub(super) i_endof_doclist: i64,
    /// `iRowidOffset`.
    pub(super) i_rowid_offset: usize,
    /// `aRowidOffset[]`.
    pub(super) a_rowid_offset: Vec<i64>,
    /// `pDlidx`.
    pub(super) p_dlidx: Option<Box<Fts5DlidxIter>>,
    /// `term`.
    pub(super) term: Vec<u8>,
    /// `iRowid`.
    pub(super) i_rowid: i64,
    /// `nPos`.
    pub(super) n_pos: i32,
    /// `bDel`.
    pub(super) b_del: bool,
    /// `bDelDup`.
    pub(super) b_del_dup: bool,
}

impl Fts5SegIter {
    fn segid(&self) -> i32 {
        self.p_seg.map_or(0, |s| s.i_segid)
    }
}

/// `fts5IndexSkipVarint`.
fn index_skip_varint(a: &[u8], i_off: &mut i64) {
    let i_end = *i_off + 9;
    loop {
        let b = bt(a, *i_off);
        *i_off += 1;
        if !(b & 0x80 != 0 && *i_off < i_end) {
            break;
        }
    }
}

// ---- multi-segment iterator --------------------------------------------

/// `struct Fts5CResult`.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Fts5CResult {
    /// `iFirst`.
    pub(super) i_first: usize,
    /// `bTermEq`.
    pub(super) b_term_eq: bool,
}

/// The `xSetOutputs` callback of an `Fts5Iter`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) enum SetOutputs {
    /// `fts5IterSetOutputs_Noop`.
    #[default]
    Noop,
    /// `fts5IterSetOutputs_None`.
    None,
    /// `fts5IterSetOutputs_Nocolset`.
    Nocolset,
    /// `fts5IterSetOutputs_ZeroColset`.
    ZeroColset,
    /// `fts5IterSetOutputs_Col`.
    Col,
    /// `fts5IterSetOutputs_Col100`.
    Col100,
    /// `fts5IterSetOutputs_Full`.
    Full,
}

/// `Fts5IndexIter` (+ the `Fts5Iter` behind it): an iterator over the
/// rowids (and position lists) of a term or prefix.
#[derive(Debug, Clone, Default)]
pub(crate) struct Fts5IndexIter {
    /// `iRowid`.
    pub i_rowid: i64,
    /// `bEof` (`sqlite3Fts5IterEof`).
    pub b_eof: bool,
    /// `pData` (owned; `nData` is [`Fts5IndexIter::n_data`]).
    pub(super) data: Vec<u8>,
    /// `nData`.
    pub(super) n_data: i32,
    /// `pTokenDataIter`.
    pub(super) p_token_data_iter: Option<Box<Fts5TokenDataIter>>,
    /// `pColset`.
    pub(super) p_colset: Option<Fts5Colset>,
    /// `xSetOutputs`.
    pub(super) x_set_outputs: SetOutputs,
    /// `nSeg`.
    pub(super) n_seg: usize,
    /// `bRev`.
    pub(super) b_rev: bool,
    /// `bSkipEmpty`.
    pub(super) b_skip_empty: bool,
    /// `iSwitchRowid`.
    pub(super) i_switch_rowid: i64,
    /// `aFirst[]`.
    pub(super) a_first: Vec<Fts5CResult>,
    /// `aSeg[]`.
    pub(super) a_seg: Vec<Fts5SegIter>,
    /// `pIndex->pConfig->eDetail` (for the functions without a config).
    pub(super) e_detail: i32,
}

/// `Fts5Iter`.
pub(super) type Fts5Iter = Fts5IndexIter;

impl Fts5IndexIter {
    /// `pData` / `nData`: the position list (detail=full), column list
    /// (detail=column) or nothing (detail=none: see [`Self::n_data`]) of the
    /// current row.
    pub fn data(&self) -> &[u8] {
        &self.data
    }
    /// `nData` (for detail=none, the `nPos` of the entry: 0 or 1).
    pub fn n_data(&self) -> i32 {
        self.n_data
    }
    /// `sqlite3Fts5IterNext`.
    pub fn next(&mut self, p: &mut Fts5Index, cfg: &Fts5Config, io: &mut dyn Fts5Io) -> Result<()> {
        let mut x = Ctx::new(p, cfg, io);
        if self.n_seg == 0 {
            x.tokendata_iter_next(self, false, 0)
        } else {
            x.multi_iter_next(self, false, 0)
        }
    }
    /// `sqlite3Fts5IterNextFrom`.
    pub fn next_from(
        &mut self,
        p: &mut Fts5Index,
        cfg: &Fts5Config,
        io: &mut dyn Fts5Io,
        i_match: i64,
    ) -> Result<()> {
        let mut x = Ctx::new(p, cfg, io);
        if self.n_seg == 0 {
            x.tokendata_iter_next(self, true, i_match)
        } else {
            x.multi_iter_next_from(self, i_match)
        }
    }
    /// `sqlite3Fts5IterTerm`: the current term (without the leading
    /// index-number byte).
    pub fn term(&self) -> &[u8] {
        let t = self.multi_iter_term();
        t.get(1..).unwrap_or(&[])
    }
    /// `sqlite3Fts5IterNextScan`.
    pub fn next_scan(
        &mut self,
        p: &mut Fts5Index,
        cfg: &Fts5Config,
        io: &mut dyn Fts5Io,
    ) -> Result<()> {
        let mut x = Ctx::new(p, cfg, io);
        x.multi_iter_next(self, false, 0)?;
        let i = self.first_idx();
        if let Some(seg) = self.a_seg.get_mut(i)
            && seg.p_leaf.is_some()
            && seg.term.first().copied() != Some(FTS5_MAIN_PREFIX)
        {
            seg.p_leaf = None;
            self.b_eof = true;
        }
        Ok(())
    }
    /// `sqlite3Fts5IterToken`: the full token (tokendata=1) of the
    /// instance of `token` at `(i_rowid, i_col, i_off)` (empty when there
    /// is no such mapping).
    #[allow(clippy::too_many_arguments)]
    pub fn token(
        &mut self,
        p: &mut Fts5Index,
        cfg: &Fts5Config,
        io: &mut dyn Fts5Io,
        token: &[u8],
        i_rowid: i64,
        i_col: i32,
        i_off: i32,
    ) -> Result<Vec<u8>> {
        Ctx::new(p, cfg, io).iter_token(self, token, i_rowid, i_col, i_off)
    }
    /// `sqlite3Fts5IndexIterClearTokendata`.
    pub fn clear_tokendata(&mut self) {
        let clear = self.n_seg == 0 || self.e_detail != FTS5_DETAIL_FULL;
        if let Some(t) = self.p_token_data_iter.as_mut()
            && clear
        {
            t.a_map.clear();
        }
    }
    /// `sqlite3Fts5IndexIterWriteTokendata`.
    pub fn write_tokendata(
        &mut self,
        token: &[u8],
        i_rowid: i64,
        i_col: i32,
        i_off: i32,
    ) -> Result<()> {
        self.index_iter_write_tokendata(token, i_rowid, i_col, i_off);
        Ok(())
    }

    /// `pIter->aFirst[1].iFirst`.
    pub(super) fn first_idx(&self) -> usize {
        self.a_first.get(1).map_or(0, |r| r.i_first)
    }

    /// `fts5MultiIterTerm`.
    pub(super) fn multi_iter_term(&self) -> &[u8] {
        self.a_seg
            .get(self.first_idx())
            .map_or(&[][..], |s| &s.term[..])
    }

    /// `fts5MultiIterRowid`.
    pub(super) fn multi_iter_rowid(&self) -> i64 {
        self.a_seg.get(self.first_idx()).map_or(0, |s| s.i_rowid)
    }

    /// `fts5MultiIterSetEof`.
    fn multi_iter_set_eof(&mut self) {
        let i = self.first_idx();
        let seg = &self.a_seg[i];
        self.b_eof = seg.p_leaf.is_none();
        self.i_switch_rowid = seg.i_rowid;
    }

    /// `fts5MultiIterIsEmpty`.
    pub(super) fn multi_iter_is_empty(&self) -> bool {
        let seg = &self.a_seg[self.first_idx()];
        seg.p_leaf.is_some() && seg.n_pos == 0
    }

    /// `fts5MultiIterDoCompare`.
    fn multi_iter_do_compare(&mut self, i_out: usize) -> usize {
        let n_seg = self.n_seg;
        let (i1, i2) = if i_out >= n_seg / 2 {
            let i1 = (i_out - n_seg / 2) * 2;
            (i1, i1 + 1)
        } else {
            (
                self.a_first[i_out * 2].i_first,
                self.a_first[i_out * 2 + 1].i_first,
            )
        };
        self.a_first[i_out].b_term_eq = false;

        let p1 = &self.a_seg[i1];
        let p2 = &self.a_seg[i2];
        let i_res = if p1.p_leaf.is_none() {
            i2
        } else if p2.p_leaf.is_none() {
            i1
        } else {
            let mut res = match buffer_compare(&p1.term, &p2.term) {
                core::cmp::Ordering::Less => -1,
                core::cmp::Ordering::Equal => 0,
                core::cmp::Ordering::Greater => 1,
            };
            if res == 0 {
                self.a_first[i_out].b_term_eq = true;
                if p1.i_rowid == p2.i_rowid {
                    // p2 is about to be advanced past this entry. If it, or
                    // an entry it shadowed, has the delete flag set, record
                    // this on p1.
                    let d = p2.b_del || p2.b_del_dup;
                    self.a_seg[i1].b_del_dup |= d;
                    self.a_seg[i2].b_del_dup = false;
                    return i2;
                }
                res = if (p1.i_rowid > p2.i_rowid) == self.b_rev {
                    -1
                } else {
                    1
                };
            }
            if res < 0 { i1 } else { i2 }
        };
        self.a_first[i_out].i_first = i_res;
        0
    }

    /// `fts5MultiIterAdvanceRowid`: `None` for C's 1 (the caller must use
    /// `fts5MultiIterAdvanced`), else the new first iterator.
    fn multi_iter_advance_rowid(&mut self, i_changed: usize) -> Option<usize> {
        let mut new = i_changed;
        let b_rev = self.b_rev;
        let nr = self.a_seg[new].i_rowid;
        if nr == self.i_switch_rowid || (nr < self.i_switch_rowid) == b_rev {
            let mut other = i_changed ^ 0x0001;
            self.i_switch_rowid = if b_rev { i64::MIN } else { i64::MAX };
            let mut i = (self.n_seg + i_changed) / 2;
            loop {
                if self.a_first[i].b_term_eq {
                    let new_rowid = self.a_seg[new].i_rowid;
                    let other_rowid = self.a_seg[other].i_rowid;
                    if new_rowid == other_rowid {
                        return None;
                    } else if (other_rowid > new_rowid) == b_rev {
                        self.i_switch_rowid = other_rowid;
                        new = other;
                    } else if (other_rowid > self.i_switch_rowid) == b_rev {
                        self.i_switch_rowid = other_rowid;
                    }
                }
                self.a_first[i].i_first = new;
                if i <= 1 {
                    break;
                }
                other = self.a_first[i ^ 0x0001].i_first;
                i /= 2;
            }
        }
        Some(new)
    }

    /// `fts5MultiIterAlloc` (also used for the output-less tokendata
    /// iterator).
    pub(super) fn alloc(n_seg: usize, e_detail: i32) -> Fts5Iter {
        let mut n_slot = 2;
        while n_slot < n_seg {
            n_slot *= 2;
        }
        Fts5Iter {
            n_seg: n_slot,
            a_first: alloc::vec![Fts5CResult::default(); n_slot],
            a_seg: alloc::vec![Fts5SegIter::default(); n_slot],
            e_detail,
            ..Default::default()
        }
    }
}

impl Ctx<'_> {
    // ---- doclist index ------------------------------------------------

    /// `fts5DlidxIterNextR`.
    fn dlidx_iter_next_r(&mut self, it: &mut Fts5DlidxIter, i_lvl: usize) -> Result<bool> {
        if dlidx_lvl_next(&mut it.a_lvl[i_lvl]) && i_lvl + 1 < it.a_lvl.len() {
            self.dlidx_iter_next_r(it, i_lvl + 1)?;
            if !it.a_lvl[i_lvl + 1].b_eof {
                let pg = it.a_lvl[i_lvl + 1].i_leaf_pgno;
                it.a_lvl[i_lvl] = Fts5DlidxLvl::default();
                let d = self.data_read(dlidx_rowid(it.i_segid, i_lvl as i32, pg))?;
                it.a_lvl[i_lvl].p_data = Some(d);
                dlidx_lvl_next(&mut it.a_lvl[i_lvl]);
            }
        }
        Ok(it.a_lvl[0].b_eof)
    }

    /// `fts5DlidxIterNext`.
    pub(super) fn dlidx_iter_next(&mut self, it: &mut Fts5DlidxIter) -> Result<bool> {
        self.dlidx_iter_next_r(it, 0)
    }

    /// `fts5DlidxIterLast`.
    fn dlidx_iter_last(&mut self, it: &mut Fts5DlidxIter) -> Result<()> {
        for i in (0..it.a_lvl.len()).rev() {
            let lvl = &mut it.a_lvl[i];
            while !dlidx_lvl_next(lvl) {}
            lvl.b_eof = false;
            if i > 0 {
                let pg = lvl.i_leaf_pgno;
                it.a_lvl[i - 1] = Fts5DlidxLvl::default();
                let d = self.data_read(dlidx_rowid(it.i_segid, (i - 1) as i32, pg))?;
                it.a_lvl[i - 1].p_data = Some(d);
            }
        }
        Ok(())
    }

    /// `fts5DlidxIterPrevR`.
    fn dlidx_iter_prev_r(&mut self, it: &mut Fts5DlidxIter, i_lvl: usize) -> Result<bool> {
        if dlidx_lvl_prev(&mut it.a_lvl[i_lvl]) && i_lvl + 1 < it.a_lvl.len() {
            self.dlidx_iter_prev_r(it, i_lvl + 1)?;
            if !it.a_lvl[i_lvl + 1].b_eof {
                let pg = it.a_lvl[i_lvl + 1].i_leaf_pgno;
                it.a_lvl[i_lvl] = Fts5DlidxLvl::default();
                let d = self.data_read(dlidx_rowid(it.i_segid, i_lvl as i32, pg))?;
                let lvl = &mut it.a_lvl[i_lvl];
                lvl.p_data = Some(d);
                while !dlidx_lvl_next(lvl) {}
                lvl.b_eof = false;
            }
        }
        Ok(it.a_lvl[0].b_eof)
    }

    /// `fts5DlidxIterPrev`.
    fn dlidx_iter_prev(&mut self, it: &mut Fts5DlidxIter) -> Result<bool> {
        self.dlidx_iter_prev_r(it, 0)
    }

    /// `fts5DlidxIterInit`.
    pub(super) fn dlidx_iter_init(
        &mut self,
        b_rev: bool,
        i_segid: i32,
        i_leaf_pg: i32,
    ) -> Result<Box<Fts5DlidxIter>> {
        let mut it = Box::new(Fts5DlidxIter {
            i_segid,
            a_lvl: Vec::new(),
        });
        let mut i = 0;
        loop {
            let i_rowid = dlidx_rowid(i_segid, i, i_leaf_pg);
            let d = self.data_read(i_rowid)?;
            let b_done = bt(&d.p, 0) & 0x0001 == 0;
            it.a_lvl.push(Fts5DlidxLvl {
                p_data: Some(d),
                ..Default::default()
            });
            if it.a_lvl.len() > (1 << FTS5_DATA_HEIGHT_B) {
                return Err(fts5_corrupt());
            }
            if b_done {
                break;
            }
            i += 1;
        }
        if !b_rev {
            it.first();
        } else {
            self.dlidx_iter_last(&mut it)?;
        }
        Ok(it)
    }

    // ---- segment iterator ---------------------------------------------

    /// `fts5IndexCorruptIter`.
    fn corrupt_iter(&self, it: &Fts5SegIter) -> Error {
        self.cfg.errmsg(format!(
            "fts5: corruption on page {}, segment {}, table \"{}\"",
            it.i_leaf_pgno,
            it.segid(),
            self.cfg.z_name
        ));
        fts5_corrupt()
    }

    /// `fts5SegIterNextPage`.
    pub(super) fn seg_iter_next_page(&mut self, it: &mut Fts5SegIter) -> Result<()> {
        it.p_leaf = None;
        it.i_leaf_pgno += 1;
        if let Some(nl) = it.p_next_leaf.take() {
            it.p_leaf = Some(nl);
        } else if let Some(seg) = it.p_seg.filter(|s| it.i_leaf_pgno <= s.pgno_last) {
            it.p_leaf = Some(self.leaf_read(segment_rowid(seg.i_segid, it.i_leaf_pgno))?);
        }
        if let Some(leaf) = it.p_leaf.as_ref() {
            it.i_pgidx_off = i64::from(leaf.sz_leaf);
            if leaf_is_termless(leaf) {
                it.i_endof_doclist = i64::from(leaf.nn) + 1;
            } else {
                let (v, n) = gv32(&leaf.p, it.i_pgidx_off);
                it.i_pgidx_off += n;
                it.i_endof_doclist = i64::from(v);
            }
        }
        Ok(())
    }

    /// `fts5SegIterLoadNPos`.
    pub(super) fn seg_iter_load_npos(&self, it: &mut Fts5SegIter) {
        let Some(leaf) = it.p_leaf.as_ref() else {
            return;
        };
        let mut i_off = it.i_leaf_offset;
        if self.e_detail() == FTS5_DETAIL_NONE {
            let i_eod = it.i_endof_doclist.min(i64::from(leaf.sz_leaf));
            it.b_del = false;
            it.n_pos = 1;
            if i_off < i_eod && bt(&leaf.p, i_off) == 0 {
                it.b_del = true;
                i_off += 1;
                if i_off < i_eod && bt(&leaf.p, i_off) == 0 {
                    it.n_pos = 1;
                    i_off += 1;
                } else {
                    it.n_pos = 0;
                }
            }
        } else {
            let n_sz = fgv32(&leaf.p, &mut i_off);
            it.b_del = n_sz & 0x0001 != 0;
            it.n_pos = n_sz >> 1;
        }
        it.i_leaf_offset = i_off;
    }

    /// `fts5SegIterLoadRowid`.
    fn seg_iter_load_rowid(&mut self, it: &mut Fts5SegIter) -> Result<()> {
        let mut i_off = it.i_leaf_offset;
        loop {
            let Some(leaf) = it.p_leaf.as_ref() else {
                return Err(self.corrupt_iter(it));
            };
            if i_off < i64::from(leaf.sz_leaf) {
                break;
            }
            self.seg_iter_next_page(it)?;
            if it.p_leaf.is_none() {
                return Err(self.corrupt_iter(it));
            }
            i_off = 4;
        }
        let leaf = it.p_leaf.as_ref().expect("leaf");
        let (v, n) = gv(&leaf.p, i_off);
        it.i_rowid = v as i64;
        it.i_leaf_offset = i_off + n;
        Ok(())
    }

    /// `fts5SegIterLoadTerm`.
    pub(super) fn seg_iter_load_term(&mut self, it: &mut Fts5SegIter, n_keep: i32) -> Result<()> {
        let Some(leaf) = it.p_leaf.as_ref() else {
            return Err(self.corrupt_iter(it));
        };
        let a = &leaf.p;
        let mut i_off = it.i_leaf_offset;
        let (n_new, n) = gv32(a, i_off);
        i_off += n;
        if i_off + i64::from(n_new) > i64::from(leaf.sz_leaf)
            || n_keep as usize > it.term.len()
            || n_new == 0
        {
            return Err(self.corrupt_iter(it));
        }
        it.term.truncate(n_keep as usize);
        it.term.extend_from_slice(sub(a, i_off, i64::from(n_new)));
        i_off += i64::from(n_new);
        it.i_term_leaf_offset = i_off;
        it.i_term_leaf_pgno = it.i_leaf_pgno;
        it.i_leaf_offset = i_off;
        if it.i_pgidx_off >= i64::from(leaf.nn) {
            it.i_endof_doclist = i64::from(leaf.nn) + 1;
        } else {
            let (n_extra, n) = gv32(a, it.i_pgidx_off);
            it.i_pgidx_off += n;
            it.i_endof_doclist += i64::from(n_extra);
        }
        self.seg_iter_load_rowid(it)
    }

    /// `fts5SegIterSetNext`.
    pub(super) fn seg_iter_set_next(&self, it: &mut Fts5SegIter) {
        it.x_next = if it.flags & FTS5_SEGITER_REVERSE != 0 {
            SegNext::Reverse
        } else if self.e_detail() == FTS5_DETAIL_NONE {
            SegNext::None
        } else {
            SegNext::Normal
        };
    }

    /// `fts5SegIterAllocTombstone`.
    pub(super) fn seg_iter_alloc_tombstone(&self, it: &mut Fts5SegIter) {
        if let Some(seg) = it.p_seg
            && seg.n_pg_tombstone > 0
        {
            it.p_tomb_array = Some(Rc::new(RefCell::new(Fts5TombstoneArray {
                ap_tombstone: alloc::vec![None; seg.n_pg_tombstone as usize],
            })));
        }
    }

    /// `fts5SegIterInit`.
    pub(super) fn seg_iter_init(
        &mut self,
        seg: Fts5StructureSegment,
        loc: (usize, usize),
        it: &mut Fts5SegIter,
    ) -> Result<()> {
        if seg.pgno_first == 0 {
            // A segment whose data has all been "trimmed" by an incremental
            // merge: leave the iterator empty (at EOF).
            return Ok(());
        }
        *it = Fts5SegIter::default();
        self.seg_iter_set_next(it);
        it.p_seg = Some(seg);
        it.seg_loc = Some(loc);
        it.i_leaf_pgno = seg.pgno_first - 1;
        loop {
            self.seg_iter_next_page(it)?;
            if !it.p_leaf.as_ref().is_some_and(|l| l.nn == 4) {
                break;
            }
        }
        if let Some(leaf) = it.p_leaf.as_ref() {
            it.i_leaf_offset = 4;
            it.i_pgidx_off = i64::from(leaf.sz_leaf) + 1;
            self.seg_iter_load_term(it, 0)?;
            self.seg_iter_load_npos(it);
            self.seg_iter_alloc_tombstone(it);
        }
        Ok(())
    }

    /// `fts5SegIterReverseInitPage`.
    pub(super) fn seg_iter_reverse_init_page(&self, it: &mut Fts5SegIter) {
        let e_detail = self.e_detail();
        let Some(leaf) = it.p_leaf.as_ref() else {
            return;
        };
        let a = &leaf.p;
        let mut n = i64::from(leaf.sz_leaf);
        let mut i = it.i_leaf_offset;
        let mut i_rowid_offset = 0usize;
        if n > it.i_endof_doclist {
            n = it.i_endof_doclist;
        }
        loop {
            if i >= n {
                break;
            }
            if e_detail == FTS5_DETAIL_NONE {
                if i < n && bt(a, i) == 0 {
                    i += 1;
                    if i < n && bt(a, i) == 0 {
                        i += 1;
                    }
                }
            } else {
                let (n_pos, _, len) = get_poslist_size(a, i);
                i += len;
                i += i64::from(n_pos);
            }
            if i >= n {
                break;
            }
            let (i_delta, len) = gv(a, i);
            i += len;
            it.i_rowid = it.i_rowid.wrapping_add(i_delta as i64);
            if i_rowid_offset < it.a_rowid_offset.len() {
                it.a_rowid_offset[i_rowid_offset] = it.i_leaf_offset;
            } else {
                it.a_rowid_offset.push(it.i_leaf_offset);
            }
            i_rowid_offset += 1;
            it.i_leaf_offset = i;
        }
        it.i_rowid_offset = i_rowid_offset;
        self.seg_iter_load_npos(it);
    }

    /// `fts5SegIterReverseNewPage`.
    fn seg_iter_reverse_new_page(&mut self, it: &mut Fts5SegIter) -> Result<()> {
        it.p_leaf = None;
        while it.i_leaf_pgno > it.i_term_leaf_pgno {
            it.i_leaf_pgno -= 1;
            let new = self.leaf_read(segment_rowid(it.segid(), it.i_leaf_pgno))?;
            if it.i_leaf_pgno == it.i_term_leaf_pgno {
                // iTermLeafOffset may be equal to szLeaf if the term is the
                // last thing on the page - i.e. the first rowid is on the
                // following page. In this case leave pLeaf==0 (EOF).
                if it.i_term_leaf_offset < i64::from(new.sz_leaf) {
                    it.p_leaf = Some(new);
                    it.i_leaf_offset = it.i_term_leaf_offset;
                }
            } else {
                let i_rowid_off = leaf_first_rowid_off(&new);
                if i_rowid_off != 0 {
                    if i_rowid_off >= new.sz_leaf {
                        return Err(self.corrupt_iter(it));
                    }
                    it.p_leaf = Some(new);
                    it.i_leaf_offset = i64::from(i_rowid_off);
                }
            }
            if let Some(leaf) = it.p_leaf.as_ref() {
                let (v, n) = gv(&leaf.p, it.i_leaf_offset);
                it.i_leaf_offset += n;
                it.i_rowid = v as i64;
                break;
            }
        }
        if let Some(leaf) = it.p_leaf.as_ref() {
            it.i_endof_doclist = i64::from(leaf.nn) + 1;
            self.seg_iter_reverse_init_page(it);
        }
        Ok(())
    }

    /// `fts5SegIterNext_Reverse`.
    fn seg_iter_next_reverse(&mut self, it: &mut Fts5SegIter) -> Result<()> {
        if it.i_rowid_offset > 0 {
            it.i_rowid_offset -= 1;
            it.i_leaf_offset = it.a_rowid_offset[it.i_rowid_offset];
            self.seg_iter_load_npos(it);
            let mut i_off = it.i_leaf_offset;
            if self.e_detail() != FTS5_DETAIL_NONE {
                i_off += i64::from(it.n_pos);
            }
            let leaf = it.p_leaf.as_ref().map_or(&[][..], |l| &l.p[..]);
            let (i_delta, _) = gv(leaf, i_off);
            it.i_rowid = it.i_rowid.wrapping_sub(i_delta as i64);
            Ok(())
        } else {
            self.seg_iter_reverse_new_page(it)
        }
    }

    /// The next entry of the in-memory hash scan as a leaf: `(term, leaf)`.
    fn hash_scan_next_entry(&mut self) -> Option<(Vec<u8>, Vec<u8>)> {
        let h = self.p.p_hash.as_mut()?;
        h.scan_next();
        h.scan_entry().map(|(k, d)| (k.to_vec(), d.to_vec()))
    }

    /// `fts5SegIterNext_None`.
    fn seg_iter_next_none(
        &mut self,
        it: &mut Fts5SegIter,
        pb_new_term: Option<&mut bool>,
    ) -> Result<()> {
        let Some(leaf) = it.p_leaf.as_ref() else {
            return Ok(());
        };
        let mut i_off = it.i_leaf_offset;
        let mut sz_leaf = i64::from(leaf.sz_leaf);

        // Next entry is on the next page.
        while it.p_seg.is_some() && i_off >= sz_leaf {
            self.seg_iter_next_page(it)?;
            let Some(leaf) = it.p_leaf.as_ref() else {
                return Ok(());
            };
            sz_leaf = i64::from(leaf.sz_leaf);
            it.i_rowid = 0;
            i_off = 4;
        }

        if i_off < it.i_endof_doclist {
            // Next entry is on the current page.
            let leaf = it.p_leaf.as_ref().expect("leaf");
            let (i_delta, n) = gv(&leaf.p, i_off);
            i_off += n;
            it.i_leaf_offset = i_off;
            it.i_rowid = it.i_rowid.wrapping_add(i_delta as i64);
        } else if it.flags & FTS5_SEGITER_ONETERM == 0 {
            if it.p_seg.is_some() {
                let leaf = it.p_leaf.as_ref().expect("leaf");
                let mut n_keep = 0;
                if i_off != i64::from(leaf_first_term_off(leaf)) {
                    let (v, n) = gv32(&leaf.p, i_off);
                    n_keep = v;
                    i_off += n;
                }
                it.i_leaf_offset = i_off;
                self.seg_iter_load_term(it, n_keep)?;
            } else {
                match self.hash_scan_next_entry() {
                    None => {
                        it.p_leaf = None;
                        return Ok(());
                    }
                    Some((z_term, list)) => {
                        let n_list = list.len() as i64;
                        let (v, n) = gv(&list, 0);
                        it.p_leaf = Some(Fts5Data::doclist(list));
                        it.i_endof_doclist = n_list;
                        it.term = z_term;
                        it.i_leaf_offset = n;
                        it.i_rowid = v as i64;
                    }
                }
            }
            if let Some(b) = pb_new_term {
                *b = true;
            }
        } else {
            it.p_leaf = None;
            return Ok(());
        }
        self.seg_iter_load_npos(it);
        Ok(())
    }

    /// `fts5SegIterNext`.
    fn seg_iter_next(
        &mut self,
        it: &mut Fts5SegIter,
        pb_new_term: Option<&mut bool>,
    ) -> Result<()> {
        let Some(leaf) = it.p_leaf.as_ref() else {
            return Ok(());
        };
        let mut b_new_term = false;
        let mut n_keep = 0;
        let n = i64::from(leaf.sz_leaf);
        let mut i_off = it.i_leaf_offset + i64::from(it.n_pos);
        let mut pb = pb_new_term;

        if i_off < n {
            // The next entry is on the current page.
            if i_off >= it.i_endof_doclist {
                b_new_term = true;
                if i_off != i64::from(leaf_first_term_off(leaf)) {
                    let (v, l) = gv32(&leaf.p, i_off);
                    n_keep = v;
                    i_off += l;
                }
            } else {
                let (i_delta, l) = gv(&leaf.p, i_off);
                i_off += l;
                it.i_rowid = it.i_rowid.wrapping_add(i_delta as i64);
            }
            it.i_leaf_offset = i_off;
        } else if it.p_seg.is_none() {
            let mut entry = None;
            if it.flags & FTS5_SEGITER_ONETERM == 0 {
                entry = self.hash_scan_next_entry();
            }
            match entry {
                None => it.p_leaf = None,
                Some((z_term, list)) => {
                    let n_list = list.len() as i64;
                    let (v, l) = gv(&list, 0);
                    it.p_leaf = Some(Fts5Data::doclist(list));
                    it.i_endof_doclist = n_list + 1;
                    it.term = z_term;
                    it.i_leaf_offset = l;
                    it.i_rowid = v as i64;
                    if let Some(b) = pb.as_deref_mut() {
                        *b = true;
                    }
                }
            }
        } else {
            i_off = 0;
            // Next entry is not on the current page.
            while i_off == 0 {
                self.seg_iter_next_page(it)?;
                let Some(leaf) = it.p_leaf.as_ref() else {
                    break;
                };
                let sz = i64::from(leaf.sz_leaf);
                i_off = i64::from(leaf_first_rowid_off(leaf));
                if i_off != 0 && i_off < sz {
                    let (v, l) = gv(&leaf.p, i_off);
                    i_off += l;
                    it.i_rowid = v as i64;
                    it.i_leaf_offset = i_off;
                    if leaf.nn > leaf.sz_leaf {
                        let (v, l) = gv32(&leaf.p, sz);
                        it.i_pgidx_off = sz + l;
                        it.i_endof_doclist = i64::from(v);
                    }
                } else if leaf.nn > leaf.sz_leaf {
                    let (v, l) = gv32(&leaf.p, sz);
                    it.i_pgidx_off = sz + l;
                    i_off = i64::from(v);
                    it.i_leaf_offset = i_off;
                    it.i_endof_doclist = i_off;
                    b_new_term = true;
                }
                if i_off >= sz {
                    // The first rowid offset in the page header (or the
                    // first term offset) points at the page footer.
                    return Err(self.corrupt_iter(it));
                }
            }
        }

        // Check if the iterator is now at EOF. If so, return early.
        if it.p_leaf.is_some() {
            if b_new_term {
                if it.flags & FTS5_SEGITER_ONETERM != 0 {
                    it.p_leaf = None;
                } else {
                    self.seg_iter_load_term(it, n_keep)?;
                    self.seg_iter_load_npos(it);
                    if let Some(b) = pb {
                        *b = true;
                    }
                }
            } else {
                let leaf = it.p_leaf.as_ref().expect("leaf");
                let n_sz = fgv32(&leaf.p, &mut it.i_leaf_offset);
                it.b_del = n_sz & 0x0001 != 0;
                it.n_pos = n_sz >> 1;
            }
        }
        Ok(())
    }

    /// `pIter->xNext(p, pIter, pbNewTerm)`.
    pub(super) fn seg_x_next(&mut self, it: &mut Fts5SegIter, pb: Option<&mut bool>) -> Result<()> {
        match it.x_next {
            SegNext::Reverse => self.seg_iter_next_reverse(it),
            SegNext::None => self.seg_iter_next_none(it, pb),
            SegNext::Normal => self.seg_iter_next(it, pb),
        }
    }

    /// `fts5SegIterReverse`.
    fn seg_iter_reverse(&mut self, it: &mut Fts5SegIter) -> Result<()> {
        let mut p_last: Option<Fts5Data> = None;
        let mut pgno_last = 0;

        if it.p_dlidx.is_some() && self.i_version() == FTS5_CURRENT_VERSION {
            let i_segid = it.segid();
            pgno_last = it.p_dlidx.as_ref().map_or(0, |d| d.pgno());
            p_last = Some(self.leaf_read(segment_rowid(i_segid, pgno_last))?);
        } else {
            let Some(leaf) = it.p_leaf.as_ref() else {
                return Ok(());
            };
            // Back iLeafOffset up so that it points to the start of the
            // position-list size field.
            let mut i_poslist = if it.i_term_leaf_pgno == it.i_leaf_pgno {
                it.i_term_leaf_offset
            } else {
                4
            };
            index_skip_varint(&leaf.p, &mut i_poslist);
            it.i_leaf_offset = i_poslist;

            // The last rowid in the doclist may not be on the current page.
            // Search forward to find the page containing the last rowid.
            if it.i_endof_doclist >= i64::from(leaf.sz_leaf) {
                let seg = it.p_seg.unwrap_or_default();
                let mut pgno = it.i_leaf_pgno + 1;
                while pgno <= seg.pgno_last {
                    let i_abs = segment_rowid(seg.i_segid, pgno);
                    let new = self.leaf_read(i_abs)?;
                    let i_rowid = leaf_first_rowid_off(&new);
                    let b_termless = leaf_is_termless(&new);
                    if i_rowid != 0 {
                        p_last = Some(new);
                        pgno_last = pgno;
                    }
                    if !b_termless {
                        break;
                    }
                    pgno += 1;
                }
            }
        }

        // If pLast is set, it is the page that contains the last rowid:
        // point the iterator at the first rowid on it.
        if let Some(last) = p_last {
            it.i_leaf_pgno = pgno_last;
            let i_off = i64::from(leaf_first_rowid_off(&last));
            if i_off >= i64::from(last.sz_leaf) {
                it.p_leaf = Some(last);
                return Err(self.corrupt_iter(it));
            }
            let (v, n) = gv(&last.p, i_off);
            it.i_rowid = v as i64;
            it.i_leaf_offset = i_off + n;
            it.i_endof_doclist = if leaf_is_termless(&last) {
                i64::from(last.nn) + 1
            } else {
                i64::from(leaf_first_term_off(&last))
            };
            it.p_leaf = Some(last);
        }
        self.seg_iter_reverse_init_page(it);
        Ok(())
    }

    /// `fts5SegIterLoadDlidx`.
    fn seg_iter_load_dlidx(&mut self, it: &mut Fts5SegIter) -> Result<()> {
        let b_rev = it.flags & FTS5_SEGITER_REVERSE != 0;
        let Some(leaf) = it.p_leaf.as_ref() else {
            return Ok(());
        };
        // If the current doclist ends on this page, there is no dlidx.
        if it.i_term_leaf_pgno == it.i_leaf_pgno && it.i_endof_doclist < i64::from(leaf.sz_leaf) {
            return Ok(());
        }
        it.p_dlidx = Some(self.dlidx_iter_init(b_rev, it.segid(), it.i_term_leaf_pgno)?);
        Ok(())
    }

    /// `fts5LeafSeek`.
    fn leaf_seek(&mut self, b_ge: bool, it: &mut Fts5SegIter, p_term: &[u8]) -> Result<()> {
        let n_term = p_term.len() as i64;
        let Some(leaf) = it.p_leaf.as_ref() else {
            return Ok(());
        };
        let mut n = i64::from(leaf.nn);
        let mut n_match: i64 = 0;
        let mut n_keep: i64 = 0;
        let mut n_new: i64;
        let mut b_end_of_page = false;

        let mut i_pgidx = i64::from(leaf.sz_leaf);
        let (v, l) = gv32(&leaf.p, i_pgidx);
        let mut i_term_off = i64::from(v);
        i_pgidx += l;
        let mut i_off = i_term_off;
        if i_off > n {
            return Err(self.corrupt_iter(it));
        }

        enum Outcome {
            Success,
            Failed,
        }
        let outcome;
        {
            let a = &leaf.p;
            loop {
                // Figure out how many new bytes are in this term.
                n_new = i64::from(fgv32(a, &mut i_off));
                if n_keep < n_match {
                    outcome = Outcome::Failed;
                    break;
                }
                if i_off + n_new > n {
                    return Err(self.corrupt_iter(it));
                }
                if n_keep == n_match {
                    let n_cmp = n_new.min(n_term - n_match);
                    let mut i = 0;
                    while i < n_cmp {
                        if bt(a, i_off + i) != p_term[(n_match + i) as usize] {
                            break;
                        }
                        i += 1;
                    }
                    n_match += i;
                    if n_term == n_match {
                        outcome = if i == n_new {
                            Outcome::Success
                        } else {
                            Outcome::Failed
                        };
                        break;
                    } else if i < n_new && bt(a, i_off + i) > p_term[n_match as usize] {
                        outcome = Outcome::Failed;
                        break;
                    }
                }
                if i_pgidx >= n {
                    b_end_of_page = true;
                    outcome = Outcome::Failed;
                    break;
                }
                let (v, l) = gv32(a, i_pgidx);
                i_pgidx += l;
                i_term_off += i64::from(v);
                i_off = i_term_off;
                if i_off >= n {
                    return Err(self.corrupt_iter(it));
                }
                // Read the nKeep field of the next term.
                n_keep = i64::from(fgv32(a, &mut i_off));
            }
        }

        if let Outcome::Failed = outcome {
            if !b_ge {
                it.p_leaf = None;
                return Ok(());
            } else if b_end_of_page {
                loop {
                    self.seg_iter_next_page(it)?;
                    let Some(leaf) = it.p_leaf.as_ref() else {
                        return Ok(());
                    };
                    if !leaf_is_termless(leaf) {
                        i_pgidx = i64::from(leaf.sz_leaf);
                        let (v, l) = gv32(&leaf.p, i_pgidx);
                        i_pgidx += l;
                        i_off = i64::from(v);
                        if i_off < 4 || i_off >= i64::from(leaf.sz_leaf) {
                            return Err(self.corrupt_iter(it));
                        }
                        n_keep = 0;
                        i_term_off = i_off;
                        n = i64::from(leaf.nn);
                        let (v, l) = gv32(&leaf.p, i_off);
                        n_new = i64::from(v);
                        i_off += l;
                        break;
                    }
                }
            }
        }

        // search_success:
        if i_off + n_new > n || n_new < 1 {
            return Err(self.corrupt_iter(it));
        }
        let leaf = it.p_leaf.as_ref().expect("leaf");
        let a = &leaf.p;
        it.i_leaf_offset = i_off + n_new;
        it.i_term_leaf_offset = it.i_leaf_offset;
        it.i_term_leaf_pgno = it.i_leaf_pgno;
        it.term.clear();
        it.term
            .extend_from_slice(&p_term[..(n_keep.max(0) as usize).min(p_term.len())]);
        it.term.extend_from_slice(sub(a, i_off, n_new));
        if i_pgidx >= n {
            it.i_endof_doclist = i64::from(leaf.nn) + 1;
        } else {
            let (n_extra, l) = gv32(a, i_pgidx);
            i_pgidx += l;
            it.i_endof_doclist = i_term_off + i64::from(n_extra);
        }
        it.i_pgidx_off = i_pgidx;
        self.seg_iter_load_rowid(it)?;
        self.seg_iter_load_npos(it);
        Ok(())
    }

    /// `fts5SegIterSeekInit`.
    pub(super) fn seg_iter_seek_init(
        &mut self,
        p_term: &[u8],
        flags: i32,
        seg: Fts5StructureSegment,
        loc: (usize, usize),
        it: &mut Fts5SegIter,
    ) -> Result<()> {
        let mut i_pg = 1;
        let b_ge = flags & FTS5INDEX_QUERY_SCAN != 0;
        let mut b_dlidx = false;
        *it = Fts5SegIter::default();
        it.p_seg = Some(seg);
        it.seg_loc = Some(loc);

        // Set iPg to the leaf page number that may contain the term.
        if let Some(val) = self.io.idx_select(seg.i_segid, p_term)? {
            // sqlite3_column_int(): 32 bits.
            let val = val as i32;
            i_pg = val >> 1;
            b_dlidx = val & 0x0001 != 0;
        }
        if i_pg < seg.pgno_first {
            i_pg = seg.pgno_first;
            b_dlidx = false;
        }

        it.i_leaf_pgno = i_pg - 1;
        self.seg_iter_next_page(it)?;
        if it.p_leaf.is_some() {
            self.leaf_seek(b_ge, it, p_term)?;
        }

        if !b_ge || flags & FTS5INDEX_QUERY_SCANONETERM != 0 {
            it.flags |= FTS5_SEGITER_ONETERM;
            if it.p_leaf.is_some() {
                if flags & FTS5INDEX_QUERY_DESC != 0 {
                    it.flags |= FTS5_SEGITER_REVERSE;
                }
                if b_dlidx && i_pg == it.i_term_leaf_pgno {
                    self.seg_iter_load_dlidx(it)?;
                }
                if flags & FTS5INDEX_QUERY_DESC != 0 {
                    self.seg_iter_reverse(it)?;
                }
            }
        }

        self.seg_iter_set_next(it);
        if flags & FTS5INDEX_QUERY_SCANONETERM == 0 {
            self.seg_iter_alloc_tombstone(it);
        }
        Ok(())
    }

    /// `fts5SegIterNextInit`.
    pub(super) fn seg_iter_next_init(
        &mut self,
        p_term: &[u8],
        seg: Fts5StructureSegment,
        loc: (usize, usize),
        it: &mut Fts5SegIter,
    ) -> Result<()> {
        let mut i_pg = -1;
        let mut b_dlidx = false;
        if let Some(val) = self.io.idx_next_select(seg.i_segid, p_term)? {
            i_pg = (val >> 1) as i32;
            b_dlidx = val & 0x0001 != 0;
        }
        *it = Fts5SegIter::default();
        it.p_seg = Some(seg);
        it.seg_loc = Some(loc);
        it.flags |= FTS5_SEGITER_ONETERM;
        if i_pg >= 0 {
            it.i_leaf_pgno = i_pg - 1;
            self.seg_iter_next_page(it)?;
            self.seg_iter_set_next(it);
        }
        if let Some(leaf) = it.p_leaf.as_ref() {
            it.i_pgidx_off = i64::from(leaf.sz_leaf);
            let (i_term_off, l) = gv32(&leaf.p, it.i_pgidx_off);
            it.i_pgidx_off += l;
            if i_term_off > leaf.sz_leaf {
                return Err(fts5_corrupt());
            }
            it.i_leaf_offset = i64::from(i_term_off);
            self.seg_iter_load_term(it, 0)?;
            self.seg_iter_load_npos(it);
            if b_dlidx {
                self.seg_iter_load_dlidx(it)?;
            }
        }
        Ok(())
    }

    /// `fts5SegIterHashInit`.
    fn seg_iter_hash_init(&mut self, p_term: Option<&[u8]>, flags: i32, it: &mut Fts5SegIter) {
        let mut leaf: Option<(Vec<u8>, Vec<u8>)> = None;
        let Some(h) = self.p.p_hash.as_mut() else {
            return;
        };
        if p_term.is_none() || flags & FTS5INDEX_QUERY_SCAN != 0 {
            h.scan_init(p_term);
            if let Some((z, list)) = h.scan_entry() {
                leaf = Some((z.to_vec(), list.to_vec()));
            }
            // The scan filled in the size field of all position lists: they
            // can no longer be appended to.
            self.p.b_delete = false;
        } else {
            let t = p_term.unwrap_or(&[]);
            if let Some(list) = h.query(t) {
                leaf = Some((t.to_vec(), list));
            }
            it.flags |= FTS5_SEGITER_ONETERM;
        }

        if let Some((z, list)) = leaf {
            it.term = z;
            let (v, n) = gv(&list, 0);
            let d = Fts5Data::doclist(list);
            it.i_endof_doclist = i64::from(d.nn);
            it.p_leaf = Some(d);
            it.i_leaf_offset = n;
            it.i_rowid = v as i64;
            if flags & FTS5INDEX_QUERY_DESC != 0 {
                it.flags |= FTS5_SEGITER_REVERSE;
                self.seg_iter_reverse_init_page(it);
            } else {
                self.seg_iter_load_npos(it);
            }
        }
        self.seg_iter_set_next(it);
    }

    /// `fts5SegIterGotoPage`.
    fn seg_iter_goto_page(&mut self, it: &mut Fts5SegIter, i_leaf_pgno: i32) -> Result<()> {
        if i_leaf_pgno > it.p_seg.map_or(0, |s| s.pgno_last) {
            return Err(self.corrupt_idx());
        }
        it.p_next_leaf = None;
        it.i_leaf_pgno = i_leaf_pgno - 1;
        loop {
            self.seg_iter_next_page(it)?;
            let Some(leaf) = it.p_leaf.as_ref() else {
                break;
            };
            let i_off = i64::from(leaf_first_rowid_off(leaf));
            if i_off > 0 {
                if i_off < 4 || i_off >= i64::from(leaf.sz_leaf) {
                    return Err(self.corrupt_idx());
                }
                let (v, n) = gv(&leaf.p, i_off);
                it.i_rowid = v as i64;
                it.i_leaf_offset = i_off + n;
                self.seg_iter_load_npos(it);
                break;
            } else if !leaf_is_termless(leaf) {
                // No rowids on this page, but there is another term: the
                // current doclist is finished.
                it.p_leaf = None;
                break;
            }
        }
        Ok(())
    }

    /// `fts5SegIterNextFrom`.
    fn seg_iter_next_from(&mut self, it: &mut Fts5SegIter, i_match: i64) -> Result<()> {
        let b_rev = it.flags & FTS5_SEGITER_REVERSE != 0;
        let Some(mut dl) = it.p_dlidx.take() else {
            return self.seg_x_next(it, None);
        };
        let r = (|| -> Result<()> {
            let mut i_leaf_pgno = it.i_leaf_pgno;
            let mut b_move = true;
            if !b_rev {
                while !dl.eof() && i_match > dl.rowid() {
                    i_leaf_pgno = dl.pgno();
                    self.dlidx_iter_next(&mut dl)?;
                }
                if i_leaf_pgno > it.i_leaf_pgno {
                    self.seg_iter_goto_page(it, i_leaf_pgno)?;
                    b_move = false;
                }
            } else {
                while !dl.eof() && i_match < dl.rowid() {
                    self.dlidx_iter_prev(&mut dl)?;
                }
                i_leaf_pgno = dl.pgno();
                if i_leaf_pgno < it.i_leaf_pgno {
                    it.i_leaf_pgno = i_leaf_pgno + 1;
                    self.seg_iter_reverse_new_page(it)?;
                    b_move = false;
                }
            }
            loop {
                if b_move {
                    self.seg_x_next(it, None)?;
                }
                if it.p_leaf.is_none() {
                    break;
                }
                if !b_rev && it.i_rowid >= i_match {
                    break;
                }
                if b_rev && it.i_rowid <= i_match {
                    break;
                }
                b_move = true;
            }
            Ok(())
        })();
        it.p_dlidx = Some(dl);
        r
    }

    // ---- multi-segment iterator ---------------------------------------

    /// `fts5MultiIterAdvanced`.
    fn multi_iter_advanced(
        &mut self,
        iter: &mut Fts5Iter,
        i_changed: usize,
        i_minset: usize,
    ) -> Result<()> {
        let mut i = (iter.n_seg + i_changed) / 2;
        while i >= i_minset && i > 0 {
            let i_eq = iter.multi_iter_do_compare(i);
            if i_eq != 0 {
                let mut seg = core::mem::take(&mut iter.a_seg[i_eq]);
                let r = self.seg_x_next(&mut seg, None);
                iter.a_seg[i_eq] = seg;
                r?;
                i = iter.n_seg + i_eq;
            }
            i /= 2;
        }
        Ok(())
    }

    /// `fts5MultiIterIsDeleted`.
    pub(super) fn multi_iter_is_deleted(&mut self, iter: &Fts5Iter) -> Result<bool> {
        let seg = &iter.a_seg[iter.first_idx()];
        if let (Some(_), Some(arr)) = (seg.p_leaf.as_ref(), seg.p_tomb_array.as_ref()) {
            let n_tomb = arr.borrow().ap_tombstone.len();
            if n_tomb == 0 {
                return Ok(false);
            }
            // Figure out which page the rowid might be present on.
            let i_pg = ((seg.i_rowid as u64) % n_tomb as u64) as usize;
            if arr.borrow().ap_tombstone[i_pg].is_none() {
                let d = self.data_read(tombstone_rowid(seg.segid(), i_pg as i32))?;
                arr.borrow_mut().ap_tombstone[i_pg] = Some(d);
            }
            let b = arr.borrow();
            let pg = b.ap_tombstone[i_pg].as_ref().expect("page");
            return Ok(index_tombstone_query(pg, n_tomb as i64, seg.i_rowid as u64));
        }
        Ok(false)
    }

    /// `fts5MultiIterNext`.
    pub(super) fn multi_iter_next(
        &mut self,
        iter: &mut Fts5Iter,
        b_from: bool,
        i_from: i64,
    ) -> Result<()> {
        if iter.b_eof || iter.a_seg.is_empty() {
            return Ok(());
        }
        let mut b_use_from = b_from;
        loop {
            let i_first = iter.first_idx();
            let mut b_new_term = false;
            {
                let mut seg = core::mem::take(&mut iter.a_seg[i_first]);
                let r = if b_use_from && seg.p_dlidx.is_some() {
                    self.seg_iter_next_from(&mut seg, i_from)
                } else {
                    self.seg_x_next(&mut seg, Some(&mut b_new_term))
                };
                iter.a_seg[i_first] = seg;
                r?;
            }

            let mut i_seg = i_first;
            let need = iter.a_seg[i_first].p_leaf.is_none() || b_new_term || {
                match iter.multi_iter_advance_rowid(i_first) {
                    None => true,
                    Some(f) => {
                        i_seg = f;
                        false
                    }
                }
            };
            if need {
                self.multi_iter_advanced(iter, i_first, 1)?;
                iter.multi_iter_set_eof();
                i_seg = iter.first_idx();
                if iter.a_seg[i_seg].p_leaf.is_none() {
                    return Ok(());
                }
            }

            if (!iter.b_skip_empty || iter.a_seg[i_seg].n_pos != 0)
                && !self.multi_iter_is_deleted(iter)?
            {
                self.set_outputs(iter, i_seg)?;
                return Ok(());
            }
            b_use_from = false;
        }
    }

    /// `fts5MultiIterNext2`: returns `*pbNewTerm`.
    pub(super) fn multi_iter_next2(&mut self, iter: &mut Fts5Iter) -> Result<bool> {
        let mut pb_new_term = false;
        loop {
            let i_first = iter.first_idx();
            let mut b_new_term = false;
            {
                let mut seg = core::mem::take(&mut iter.a_seg[i_first]);
                let r = self.seg_x_next(&mut seg, Some(&mut b_new_term));
                iter.a_seg[i_first] = seg;
                r?;
            }
            if iter.a_seg[i_first].p_leaf.is_none()
                || b_new_term
                || iter.multi_iter_advance_rowid(i_first).is_none()
            {
                self.multi_iter_advanced(iter, i_first, 1)?;
                iter.multi_iter_set_eof();
                pb_new_term = true;
            }
            if !(iter.multi_iter_is_empty() || self.multi_iter_is_deleted(iter)?) {
                break;
            }
        }
        Ok(pb_new_term)
    }

    /// `fts5MultiIterNextFrom`.
    pub(super) fn multi_iter_next_from(&mut self, iter: &mut Fts5Iter, i_match: i64) -> Result<()> {
        loop {
            self.multi_iter_next(iter, true, i_match)?;
            if iter.b_eof {
                break;
            }
            let i_rowid = iter.multi_iter_rowid();
            if !iter.b_rev && i_rowid >= i_match {
                break;
            }
            if iter.b_rev && i_rowid <= i_match {
                break;
            }
        }
        Ok(())
    }

    /// `fts5MultiIterFinishSetup`.
    pub(super) fn multi_iter_finish_setup(&mut self, iter: &mut Fts5Iter) -> Result<()> {
        for i_iter in (1..iter.n_seg).rev() {
            let i_eq = iter.multi_iter_do_compare(i_iter);
            if i_eq != 0 {
                let mut seg = core::mem::take(&mut iter.a_seg[i_eq]);
                let r = self.seg_x_next(&mut seg, None);
                iter.a_seg[i_eq] = seg;
                r?;
                self.multi_iter_advanced(iter, i_eq, i_iter)?;
            }
        }
        iter.multi_iter_set_eof();

        if (iter.b_skip_empty && iter.multi_iter_is_empty()) || self.multi_iter_is_deleted(iter)? {
            self.multi_iter_next(iter, false, 0)?;
        } else if !iter.b_eof {
            let i = iter.first_idx();
            self.set_outputs(iter, i)?;
        }
        Ok(())
    }

    /// `fts5MultiIterNew`: iterate over all segments (`i_level < 0`, plus
    /// the hash unless SKIPHASH), seeking to `p_term` if given; or over the
    /// first `n_segment` segments of level `i_level`.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn multi_iter_new(
        &mut self,
        s: &Fts5Structure,
        flags: i32,
        colset: Option<&Fts5Colset>,
        p_term: Option<&[u8]>,
        i_level: i32,
        n_segment: i32,
    ) -> Result<Fts5Iter> {
        let with_hash = self.p.p_hash.is_some() && flags & FTS5INDEX_QUERY_SKIPHASH == 0;
        let n_seg = if i_level < 0 {
            s.n_segment.max(0) as usize + usize::from(with_hash)
        } else {
            s.a_level
                .get(i_level as usize)
                .map_or(0, |l| l.a_seg.len())
                .min(n_segment.max(0) as usize)
        };
        let mut new = Fts5Iter::alloc(n_seg, self.e_detail());
        new.b_rev = flags & FTS5INDEX_QUERY_DESC != 0;
        new.b_skip_empty = flags & FTS5INDEX_QUERY_SKIPEMPTY != 0;
        new.p_colset = colset.cloned();
        if flags & FTS5INDEX_QUERY_NOOUTPUT == 0 {
            self.iter_set_output_cb(&mut new);
        }

        // Initialize each of the component segment iterators.
        let mut i_iter = 0;
        if i_level < 0 {
            if with_hash {
                let mut it = Fts5SegIter::default();
                self.seg_iter_hash_init(p_term, flags, &mut it);
                new.a_seg[i_iter] = it;
                i_iter += 1;
            }
            for (il, lvl) in s.a_level.iter().enumerate() {
                for is in (0..lvl.a_seg.len()).rev() {
                    if i_iter >= new.a_seg.len() {
                        return Err(fts5_corrupt());
                    }
                    let seg = lvl.a_seg[is];
                    let mut it = Fts5SegIter::default();
                    match p_term {
                        None => self.seg_iter_init(seg, (il, is), &mut it)?,
                        Some(t) => self.seg_iter_seek_init(t, flags, seg, (il, is), &mut it)?,
                    }
                    new.a_seg[i_iter] = it;
                    i_iter += 1;
                }
            }
        } else {
            let il = i_level as usize;
            for is in (0..n_seg).rev() {
                let seg = s.a_level[il].a_seg[is];
                let mut it = Fts5SegIter::default();
                self.seg_iter_init(seg, (il, is), &mut it)?;
                new.a_seg[i_iter] = it;
                i_iter += 1;
            }
        }
        self.multi_iter_finish_setup(&mut new)?;
        Ok(new)
    }

    /// `fts5MultiIterNew2`: an iterator over the doclist `data`.
    pub(super) fn multi_iter_new2(&mut self, data: Fts5Data, b_desc: bool) -> Fts5Iter {
        let mut new = Fts5Iter::alloc(2, self.e_detail());
        let mut it = Fts5SegIter {
            flags: FTS5_SEGITER_ONETERM,
            ..Default::default()
        };
        if data.sz_leaf > 0 {
            let (v, n) = gv(&data.p, 0);
            it.i_leaf_offset = n;
            it.i_rowid = v as i64;
            it.i_endof_doclist = i64::from(data.nn);
            it.p_leaf = Some(data);
            new.a_first[1].i_first = 1;
            if b_desc {
                new.b_rev = true;
                it.flags |= FTS5_SEGITER_REVERSE;
                self.seg_iter_reverse_init_page(&mut it);
            } else {
                self.seg_iter_load_npos(&mut it);
            }
        } else {
            new.b_eof = true;
        }
        self.seg_iter_set_next(&mut it);
        new.a_seg[1] = it;
        new
    }

    // ---- outputs ------------------------------------------------------

    /// `fts5IterSetOutputCb`.
    pub(super) fn iter_set_output_cb(&self, iter: &mut Fts5Iter) {
        let e_detail = self.e_detail();
        iter.x_set_outputs = if e_detail == FTS5_DETAIL_NONE {
            SetOutputs::None
        } else if let Some(cs) = iter.p_colset.as_ref() {
            if cs.ai_col.is_empty() {
                SetOutputs::ZeroColset
            } else if e_detail == FTS5_DETAIL_FULL {
                SetOutputs::Full
            } else if self.cfg.n_col <= 100 {
                SetOutputs::Col100
            } else {
                SetOutputs::Col
            }
        } else {
            SetOutputs::Nocolset
        };
    }

    /// `pIter->xSetOutputs(pIter, &pIter->aSeg[i_seg])`.
    pub(super) fn set_outputs(&mut self, iter: &mut Fts5Iter, i_seg: usize) -> Result<()> {
        match iter.x_set_outputs {
            SetOutputs::Noop => Ok(()),
            SetOutputs::None => {
                // fts5IterSetOutputs_None
                let seg = &iter.a_seg[i_seg];
                iter.i_rowid = seg.i_rowid;
                iter.n_data = seg.n_pos;
                // C leaves pData meaningless; keep data().len() == nData.
                iter.data.clear();
                iter.data.resize(seg.n_pos.max(0) as usize, 0);
                Ok(())
            }
            SetOutputs::Nocolset => {
                // fts5IterSetOutputs_Nocolset
                let seg = &mut iter.a_seg[i_seg];
                iter.i_rowid = seg.i_rowid;
                iter.n_data = seg.n_pos;
                iter.data.clear();
                let leaf = seg.p_leaf.as_ref().map_or(&[][..], |l| &l.p[..]);
                let sz_leaf = seg.p_leaf.as_ref().map_or(0, |l| i64::from(l.sz_leaf));
                if seg.i_leaf_offset + i64::from(seg.n_pos) <= sz_leaf {
                    // All data is stored on the current page.
                    iter.data
                        .extend_from_slice(sub(leaf, seg.i_leaf_offset, i64::from(seg.n_pos)));
                } else {
                    // The data is distributed over two or more pages.
                    let mut buf = core::mem::take(&mut iter.data);
                    let r = self.seg_iter_poslist(seg, None, &mut buf);
                    iter.data = buf;
                    r?;
                }
                iter.n_data = iter.data.len() as i32;
                Ok(())
            }
            SetOutputs::ZeroColset => {
                iter.n_data = 0;
                iter.data.clear();
                iter.b_eof = true;
                Ok(())
            }
            SetOutputs::Col => self.iter_set_outputs_col(iter, i_seg),
            SetOutputs::Col100 => {
                // fts5IterSetOutputs_Col100
                let n_col = self.cfg.n_col;
                let seg = &iter.a_seg[i_seg];
                let sz_leaf = seg.p_leaf.as_ref().map_or(0, |l| i64::from(l.sz_leaf));
                if seg.i_leaf_offset + i64::from(seg.n_pos) > sz_leaf || seg.n_pos > n_col {
                    return self.iter_set_outputs_col(iter, i_seg);
                }
                let leaf = seg.p_leaf.as_ref().map_or(&[][..], |l| &l.p[..]);
                let a = sub(leaf, seg.i_leaf_offset, i64::from(seg.n_pos));
                let ai_col: &[i32] = iter.p_colset.as_ref().map_or(&[][..], |c| &c.ai_col[..]);
                let mut i_prev: i32 = 0;
                let mut i_prev_out: i32 = 0;
                let mut j = 0;
                iter.i_rowid = seg.i_rowid;
                iter.data.clear();
                'out: for &b in a {
                    i_prev += i32::from(b) - 2;
                    while ai_col[j] < i_prev {
                        j += 1;
                        if j == ai_col.len() {
                            break 'out;
                        }
                    }
                    if ai_col[j] == i_prev {
                        iter.data.push(((i_prev - i_prev_out) + 2) as u8);
                        i_prev_out = i_prev;
                    }
                }
                iter.n_data = iter.data.len() as i32;
                Ok(())
            }
            SetOutputs::Full => {
                // fts5IterSetOutputs_Full
                let seg = &mut iter.a_seg[i_seg];
                iter.i_rowid = seg.i_rowid;
                let sz_leaf = seg.p_leaf.as_ref().map_or(0, |l| i64::from(l.sz_leaf));
                let colset = iter.p_colset.as_ref().expect("colset");
                if seg.i_leaf_offset + i64::from(seg.n_pos) <= sz_leaf {
                    let leaf = seg.p_leaf.as_ref().map_or(&[][..], |l| &l.p[..]);
                    let a = sub(leaf, seg.i_leaf_offset, i64::from(seg.n_pos));
                    index_extract_colset(colset, a, &mut iter.data);
                } else {
                    iter.data.clear();
                    let mut buf = core::mem::take(&mut iter.data);
                    let r = self.seg_iter_poslist(seg, Some(colset), &mut buf);
                    iter.data = buf;
                    r?;
                }
                iter.n_data = iter.data.len() as i32;
                Ok(())
            }
        }
    }

    /// `fts5IterSetOutputs_Col`.
    fn iter_set_outputs_col(&mut self, iter: &mut Fts5Iter, i_seg: usize) -> Result<()> {
        iter.data.clear();
        let mut buf = core::mem::take(&mut iter.data);
        let seg = &mut iter.a_seg[i_seg];
        let r = self.seg_iter_poslist(seg, iter.p_colset.as_ref(), &mut buf);
        iter.data = buf;
        r?;
        iter.i_rowid = iter.a_seg[i_seg].i_rowid;
        iter.n_data = iter.data.len() as i32;
        Ok(())
    }

    /// `fts5ChunkIterate`: call `x_chunk` for each chunk of the position
    /// list of `seg` (which may span pages).
    pub(super) fn chunk_iterate(
        &mut self,
        seg: &mut Fts5SegIter,
        x_chunk: &mut dyn FnMut(&mut Ctx<'_>, &[u8]) -> Result<()>,
    ) -> Result<()> {
        let mut n_rem = i64::from(seg.n_pos);
        let Some(leaf) = seg.p_leaf.as_ref() else {
            return Err(self.corrupt_idx());
        };
        let n_chunk = n_rem.min(i64::from(leaf.sz_leaf) - seg.i_leaf_offset);
        let mut pgno = seg.i_leaf_pgno;
        let mut pgno_save = 0;
        if n_chunk < 0 {
            return Err(self.corrupt_idx());
        }
        if seg.flags & FTS5_SEGITER_REVERSE == 0 {
            pgno_save = pgno + 1;
        }
        x_chunk(self, sub(&leaf.p, seg.i_leaf_offset, n_chunk))?;
        n_rem -= n_chunk;
        while n_rem > 0 {
            let Some(s) = seg.p_seg else {
                return Err(self.corrupt_idx());
            };
            pgno += 1;
            let data = self.leaf_read(segment_rowid(s.i_segid, pgno))?;
            let n_chunk = n_rem.min(i64::from(data.sz_leaf) - 4);
            x_chunk(self, sub(&data.p, 4, n_chunk))?;
            n_rem -= n_chunk.max(0);
            if pgno == pgno_save {
                seg.p_next_leaf = Some(data);
            }
        }
        Ok(())
    }

    /// `fts5SegiterPoslist`: append the position list of the current entry
    /// of `seg` (filtered by `colset`) to `buf`.
    pub(super) fn seg_iter_poslist(
        &mut self,
        seg: &mut Fts5SegIter,
        colset: Option<&Fts5Colset>,
        buf: &mut Vec<u8>,
    ) -> Result<()> {
        match colset {
            None => self.chunk_iterate(seg, &mut |_, chunk| {
                buf.extend_from_slice(chunk);
                Ok(())
            }),
            Some(cs) => {
                if self.e_detail() == FTS5_DETAIL_FULL {
                    // fts5PoslistFilterCallback
                    let mut e_state: i32 = i32::from(index_colset_test(cs, 0));
                    self.chunk_iterate(seg, &mut |x, chunk| {
                        poslist_filter_callback(x, cs, &mut e_state, chunk, buf)
                    })
                } else {
                    // fts5PoslistOffsetsCallback
                    let mut i_read: i64 = 0;
                    let mut i_write: i64 = 0;
                    let n_col = i64::from(self.cfg.n_col);
                    self.chunk_iterate(seg, &mut |x, chunk| {
                        let n_chunk = chunk.len() as i64;
                        let mut i: i64 = 0;
                        while i < n_chunk {
                            let (i_val, l) = gv32(chunk, i);
                            i += l;
                            i_read += i64::from(i_val) - 2;
                            if i > n_chunk || i_val < 2 || i_read >= n_col {
                                return Err(x.corrupt_idx());
                            }
                            if index_colset_test(cs, i_read) {
                                put_varint(buf, (i_read + 2 - i_write) as u64);
                                i_write = i_read;
                            }
                        }
                        Ok(())
                    })
                }
            }
        }
    }
}

/// `fts5PoslistFilterCallback`.
fn poslist_filter_callback(
    x: &mut Ctx<'_>,
    cs: &Fts5Colset,
    e_state: &mut i32,
    chunk: &[u8],
    buf: &mut Vec<u8>,
) -> Result<()> {
    let n_chunk = chunk.len() as i64;
    if n_chunk == 0 {
        return Ok(());
    }
    // Search through to find the first varint with value 1. This is the
    // start of the next columns hits.
    let mut i: i64 = 0;
    let mut i_start: i64 = 0;
    if *e_state == 2 {
        let i_col = fgv32(chunk, &mut i);
        if index_colset_test(cs, i64::from(i_col)) {
            *e_state = 1;
            buf.push(1);
        } else {
            *e_state = 0;
        }
    }
    loop {
        while i < n_chunk && bt(chunk, i) != 0x01 {
            index_skip_varint(chunk, &mut i);
        }
        if i > n_chunk {
            return Err(x.corrupt_idx());
        }
        if *e_state != 0 {
            buf.extend_from_slice(sub(chunk, i_start, i - i_start));
        }
        if i < n_chunk {
            i_start = i;
            i += 1;
            if i >= n_chunk {
                *e_state = 2;
            } else {
                let i_col = fgv32(chunk, &mut i);
                if i > n_chunk {
                    return Err(x.corrupt_idx());
                }
                *e_state = i32::from(index_colset_test(cs, i64::from(i_col)));
                if *e_state != 0 {
                    buf.extend_from_slice(sub(chunk, i_start, i - i_start));
                    i_start = i;
                }
            }
        }
        if i >= n_chunk {
            break;
        }
    }
    Ok(())
}

/// `fts5IndexExtractColset`: the position list `pos` filtered by `colset`
/// (which has at least one column) into `out`.
fn index_extract_colset(colset: &Fts5Colset, pos: &[u8], out: &mut Vec<u8>) {
    let ai_col = &colset.ai_col;
    let n_col = ai_col.len();
    let p_end = pos.len();
    let mut p = 0usize;
    let mut a_copy = 0usize;
    let mut i = 0usize;
    let mut i_current: i32 = 0;
    out.clear();
    loop {
        while ai_col[i] < i_current {
            i += 1;
            if i == n_col {
                return;
            }
        }
        // Advance p until it points to pEnd or an 0x01 byte that is not
        // part of a varint.
        while p < p_end && pos[p] != 0x01 {
            while p < p_end {
                let b = pos[p];
                p += 1;
                if b & 0x80 == 0 {
                    break;
                }
            }
        }
        if ai_col[i] == i_current {
            out.extend_from_slice(sub(pos, a_copy as i64, p as i64 - a_copy as i64));
            if n_col == 1 {
                return;
            }
        }
        if p >= p_end {
            return;
        }
        a_copy = p;
        p += 1;
        let b = byte_at(pos, p);
        p += 1;
        i_current = i32::from(b);
        if b & 0x80 != 0 {
            p -= 1;
            let (v, l) = gv32(pos, p as i64);
            i_current = v;
            p += l as usize;
        }
    }
}

/// `TOMBSTONE_KEYSIZE`.
pub(super) fn tombstone_keysize(pg: &Fts5Data) -> i64 {
    if bt(&pg.p, 0) == 4 { 4 } else { 8 }
}

/// `TOMBSTONE_NSLOT`.
pub(super) fn tombstone_nslot(pg: &Fts5Data) -> i64 {
    if pg.nn > 16 {
        (i64::from(pg.nn) - 8) / tombstone_keysize(pg)
    } else {
        1
    }
}

/// `fts5IndexTombstoneQuery`.
fn index_tombstone_query(pg: &Fts5Data, n_hash_table: i64, i_rowid: u64) -> bool {
    let sz_key = tombstone_keysize(pg);
    let n_slot = tombstone_nslot(pg);
    if n_slot <= 0 || n_hash_table <= 0 {
        return false;
    }
    let mut i_slot = ((i_rowid / n_hash_table as u64) % n_slot as u64) as i64;
    let mut n_collide = n_slot;
    if i_rowid == 0 {
        return bt(&pg.p, 1) != 0;
    }
    loop {
        let off = 8 + i_slot * sz_key;
        let v = if sz_key == 4 {
            u64::from(get_u32(&pg.p, off))
        } else {
            get_u64(&pg.p, off)
        };
        if v == 0 {
            break;
        }
        if v == i_rowid {
            return true;
        }
        if n_collide == 0 {
            break;
        }
        n_collide -= 1;
        i_slot = (i_slot + 1) % n_slot;
    }
    false
}
