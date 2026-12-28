//! fts5_index.c: the FTS5 full-text index (segments, the structure record,
//! the in-memory pending-terms hash flush, merges, secure-delete, the
//! index iterators and the integrity check).
//!
//! Every C function is ported under its own name in snake case (the doc
//! comment names it). The C code keeps a sticky `p->rc`; the port returns
//! `Result` from every function that may fail, which has the same effect
//! (once an error is set, the C functions are no-ops until
//! `fts5IndexReturn`). All shadow-table access goes through [`Fts5Io`]
//! (one method per SQL statement of the C code; `sqlite3_blob` reads are
//! [`Fts5Io::data_read`]).
//!
//! Pointer-heavy C structures are ported as follows:
//!
//! * `Fts5Data` owns its bytes (plus `FTS5_DATA_PADDING` zero bytes, as in
//!   C); every read past a page is bounds-checked anyway (a missing byte
//!   reads as 0) so corrupt records never panic.
//! * `Fts5Structure` is reference counted (`Rc`) with copy-on-write
//!   (`Rc::make_mut` is `fts5StructureMakeWritable`).
//! * a segment iterator keeps a copy of its `Fts5StructureSegment` and the
//!   segment's position in the structure (for `fts5TrimSegments`).
//! * the iterator output `pData` is a buffer owned by the iterator.
//!
//! Submodules: [`iter`](self::iter) (doclist-index, segment and multi-segment
//! iterators), [`write`](self::write) (segment writer, flush, merges,
//! secure-delete, tombstones), [`query`](self::query) (queries, prefix
//! queries and tokendata), [`check`](self::check) (integrity check).

mod check;
mod iter;
mod query;
mod write;

#[cfg(test)]
mod tests;

use super::buffer::{byte_at, get_varint, get_varint32, put_varint};
use super::config::{FTS5_CURRENT_VERSION_SECUREDELETE, Fts5Config};
use super::hash::Fts5Hash;
use super::io::Fts5Io;
use super::{Fts5Colset, fts5_corrupt};
use crate::error::{Error, Result};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;

pub(crate) use iter::Fts5IndexIter;

/// `FTS5INDEX_QUERY_PREFIX`.
pub(crate) const FTS5INDEX_QUERY_PREFIX: i32 = 0x0001;
/// `FTS5INDEX_QUERY_DESC`.
pub(crate) const FTS5INDEX_QUERY_DESC: i32 = 0x0002;
/// `FTS5INDEX_QUERY_TEST_NOIDX`.
pub(crate) const FTS5INDEX_QUERY_TEST_NOIDX: i32 = 0x0004;
/// `FTS5INDEX_QUERY_SCAN`.
pub(crate) const FTS5INDEX_QUERY_SCAN: i32 = 0x0008;
/// `FTS5INDEX_QUERY_SKIPEMPTY`.
pub(crate) const FTS5INDEX_QUERY_SKIPEMPTY: i32 = 0x0010;
/// `FTS5INDEX_QUERY_NOOUTPUT`.
pub(crate) const FTS5INDEX_QUERY_NOOUTPUT: i32 = 0x0020;
/// `FTS5INDEX_QUERY_SKIPHASH`.
pub(crate) const FTS5INDEX_QUERY_SKIPHASH: i32 = 0x0040;
/// `FTS5INDEX_QUERY_NOTOKENDATA`.
pub(crate) const FTS5INDEX_QUERY_NOTOKENDATA: i32 = 0x0080;
/// `FTS5INDEX_QUERY_SCANONETERM`.
pub(crate) const FTS5INDEX_QUERY_SCANONETERM: i32 = 0x0100;

/// `FTS5_OPT_WORK_UNIT`: number of leaf pages per optimize step.
const FTS5_OPT_WORK_UNIT: i32 = 1000;
/// `FTS5_WORK_UNIT`: number of leaf pages in unit of work.
const FTS5_WORK_UNIT: i32 = 64;
/// `FTS5_MIN_DLIDX_SIZE`: add dlidx if this many empty pages.
const FTS5_MIN_DLIDX_SIZE: i32 = 4;
/// `FTS5_MAIN_PREFIX`.
const FTS5_MAIN_PREFIX: u8 = b'0';
/// `FTS5_MAX_LEVEL`.
const FTS5_MAX_LEVEL: usize = 64;
/// `FTS5_STRUCTURE_V2`.
const FTS5_STRUCTURE_V2: [u8; 4] = [0xFF, 0x00, 0x00, 0x01];
/// `FTS5_AVERAGES_ROWID`.
const FTS5_AVERAGES_ROWID: i64 = 1;
/// `FTS5_STRUCTURE_ROWID`.
const FTS5_STRUCTURE_ROWID: i64 = 10;
/// `FTS5_DATA_PAGE_B`.
const FTS5_DATA_PAGE_B: i64 = 31;
/// `FTS5_DATA_HEIGHT_B`.
const FTS5_DATA_HEIGHT_B: i64 = 5;
/// `FTS5_DATA_DLI_B`.
const FTS5_DATA_DLI_B: i64 = 1;
/// `FTS5_MAX_PGNO`.
const FTS5_MAX_PGNO: i32 = 0x7FFF_FF00;
/// `FTS5_DATA_ZERO_PADDING`.
const FTS5_DATA_ZERO_PADDING: usize = 8;
/// `FTS5_DATA_PADDING`.
const FTS5_DATA_PADDING: usize = 20;
/// `FTS5_MAX_SEGMENT`.
const FTS5_MAX_SEGMENT: i32 = super::config::FTS5_MAX_SEGMENT;

/// `fts5_dri`.
fn fts5_dri(segid: i64, dlidx: i64, height: i64, pgno: i64) -> i64 {
    (segid << (FTS5_DATA_PAGE_B + FTS5_DATA_HEIGHT_B + FTS5_DATA_DLI_B))
        .wrapping_add(dlidx << (FTS5_DATA_PAGE_B + FTS5_DATA_HEIGHT_B))
        .wrapping_add(height << FTS5_DATA_PAGE_B)
        .wrapping_add(pgno)
}

/// `FTS5_SEGMENT_ROWID`.
fn segment_rowid(segid: i32, pgno: i32) -> i64 {
    fts5_dri(i64::from(segid), 0, 0, i64::from(pgno))
}

/// `FTS5_DLIDX_ROWID`.
fn dlidx_rowid(segid: i32, height: i32, pgno: i32) -> i64 {
    fts5_dri(i64::from(segid), 1, i64::from(height), i64::from(pgno))
}

/// `FTS5_TOMBSTONE_ROWID`.
fn tombstone_rowid(segid: i32, ipg: i32) -> i64 {
    fts5_dri(i64::from(segid) + (1 << 16), 0, 0, i64::from(ipg))
}

// ---- bounds-checked byte access (C relies on zero padding) -------------

/// `a[i]`, 0 when out of range.
#[inline]
fn bt(a: &[u8], i: i64) -> u8 {
    if i < 0 { 0 } else { byte_at(a, i as usize) }
}

/// `&a[i]`, empty when out of range.
#[inline]
fn sl(a: &[u8], i: i64) -> &[u8] {
    if i < 0 {
        &[]
    } else {
        a.get(i as usize..).unwrap_or(&[])
    }
}

/// `a[i..i+n]`, clamped to the slice.
#[inline]
fn sub(a: &[u8], i: i64, n: i64) -> &[u8] {
    let s = sl(a, i);
    let n = if n < 0 { 0 } else { n as usize };
    &s[..n.min(s.len())]
}

/// `fts5GetVarint` at `a[i]`: `(value, bytes)`.
#[inline]
fn gv(a: &[u8], i: i64) -> (u64, i64) {
    let (v, n) = get_varint(sl(a, i));
    (v, n as i64)
}

/// `fts5GetVarint32` at `a[i]`: `(value, bytes)`.
#[inline]
fn gv32(a: &[u8], i: i64) -> (i32, i64) {
    let (v, n) = get_varint32(sl(a, i));
    (v as i32, n as i64)
}

/// `fts5FastGetVarint32(a, iOff, nVal)`.
#[inline]
fn fgv32(a: &[u8], i_off: &mut i64) -> i32 {
    let b = bt(a, *i_off);
    if b & 0x80 == 0 {
        *i_off += 1;
        i32::from(b)
    } else {
        let (v, n) = gv32(a, *i_off);
        *i_off += n;
        v
    }
}

/// `fts5GetU16`.
#[inline]
fn get_u16(a: &[u8], i: i64) -> i32 {
    (i32::from(bt(a, i)) << 8) + i32::from(bt(a, i + 1))
}

/// `fts5PutU16` (ignored out of range).
#[inline]
fn put_u16(a: &mut [u8], i: usize, v: u16) {
    if i + 2 <= a.len() {
        a[i] = (v >> 8) as u8;
        a[i + 1] = (v & 0xFF) as u8;
    }
}

/// `fts5GetU32`.
#[inline]
fn get_u32(a: &[u8], i: i64) -> u32 {
    u32::from_be_bytes([bt(a, i), bt(a, i + 1), bt(a, i + 2), bt(a, i + 3)])
}

/// `fts5GetU64`.
#[inline]
fn get_u64(a: &[u8], i: i64) -> u64 {
    (u64::from(get_u32(a, i)) << 32) | u64::from(get_u32(a, i + 4))
}

/// Grow `a` with zeros so that `a[..n]` exists.
#[inline]
fn ensure_len(a: &mut Vec<u8>, n: usize) {
    if a.len() < n {
        a.resize(n, 0);
    }
}

/// `fts5PutU32` (grows the buffer if needed).
#[inline]
fn put_u32(a: &mut Vec<u8>, i: usize, v: u32) {
    ensure_len(a, i + 4);
    a[i..i + 4].copy_from_slice(&v.to_be_bytes());
}

/// `fts5PutU64` (grows the buffer if needed).
#[inline]
fn put_u64(a: &mut Vec<u8>, i: usize, v: u64) {
    ensure_len(a, i + 8);
    a[i..i + 8].copy_from_slice(&v.to_be_bytes());
}

/// `sqlite3Fts5PutVarint` into `a` at `at` (growing it if needed): the
/// number of bytes written.
fn put_varint_at(a: &mut Vec<u8>, at: i64, v: u64) -> i64 {
    let mut tmp = Vec::with_capacity(9);
    let n = put_varint(&mut tmp, v);
    let at = at.max(0) as usize;
    ensure_len(a, at + n);
    a[at..at + n].copy_from_slice(&tmp);
    n as i64
}

/// `sqlite3Fts5GetVarintLen` for 64-bit values.
fn varint_len(v: u64) -> i64 {
    let mut tmp = Vec::with_capacity(9);
    put_varint(&mut tmp, v) as i64
}

/// `fts5BufferCompare` / `fts5Memcmp`-based comparison of two terms.
#[inline]
fn buffer_compare(a: &[u8], b: &[u8]) -> core::cmp::Ordering {
    a.cmp(b)
}

/// `fts5PrefixCompress`.
fn prefix_compress(old: &[u8], new: &[u8]) -> usize {
    old.iter()
        .zip(new.iter())
        .take_while(|(a, b)| a == b)
        .count()
}

/// `fts5GetPoslistSize`: `(nSz, bDel, bytes read)`.
fn get_poslist_size(a: &[u8], i: i64) -> (i32, bool, i64) {
    let mut n = i;
    let n_sz = fgv32(a, &mut n);
    (n_sz / 2, n_sz & 1 != 0, n - i)
}

/// `SQLITE_FULL`.
fn sqlite_full() -> Error {
    Error::Error(String::from("database or disk is full"))
}

// ---- Fts5Data ----------------------------------------------------------

/// `struct Fts5Data`: a record read from `%_data` (or a doclist built in
/// memory), followed by `FTS5_DATA_PADDING` zero bytes.
#[derive(Debug, Clone, Default)]
pub(crate) struct Fts5Data {
    /// `p` (record bytes + padding).
    p: Vec<u8>,
    /// `nn`: size of the record in bytes.
    nn: i32,
    /// `szLeaf`: size of the leaf without the page-index.
    sz_leaf: i32,
}

impl Fts5Data {
    /// A record holding `v` (padded).
    fn new(mut v: Vec<u8>) -> Fts5Data {
        let nn = v.len() as i32;
        v.resize(v.len() + FTS5_DATA_PADDING, 0);
        Fts5Data {
            p: v,
            nn,
            sz_leaf: 0,
        }
    }
    /// A doclist record (`nn == szLeaf`).
    fn doclist(v: Vec<u8>) -> Fts5Data {
        let mut d = Fts5Data::new(v);
        d.sz_leaf = d.nn;
        d
    }
    /// The record bytes (without padding).
    fn bytes(&self) -> &[u8] {
        sub(&self.p, 0, i64::from(self.nn))
    }
}

/// `fts5LeafIsTermless`.
#[inline]
fn leaf_is_termless(x: &Fts5Data) -> bool {
    x.sz_leaf >= x.nn
}

/// `fts5LeafFirstRowidOff`.
#[inline]
fn leaf_first_rowid_off(x: &Fts5Data) -> i32 {
    get_u16(&x.p, 0)
}

/// `fts5LeafFirstTermOff`.
#[inline]
fn leaf_first_term_off(x: &Fts5Data) -> i32 {
    gv32(&x.p, i64::from(x.sz_leaf)).0
}

// ---- structure ---------------------------------------------------------

/// `struct Fts5StructureSegment`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Fts5StructureSegment {
    /// `iSegid`.
    i_segid: i32,
    /// `pgnoFirst`.
    pgno_first: i32,
    /// `pgnoLast`.
    pgno_last: i32,
    /// `iOrigin1`.
    i_origin1: u64,
    /// `iOrigin2`.
    i_origin2: u64,
    /// `nPgTombstone`.
    n_pg_tombstone: i32,
    /// `nEntryTombstone`.
    n_entry_tombstone: u64,
    /// `nEntry`.
    n_entry: u64,
}

/// `struct Fts5StructureLevel` (`nSeg` is `a_seg.len()`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Fts5StructureLevel {
    /// `nMerge`.
    n_merge: i32,
    /// `aSeg[]`: `aSeg[0]` is the oldest.
    a_seg: Vec<Fts5StructureSegment>,
}

/// `struct Fts5Structure` (`nLevel` is `a_level.len()`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Fts5Structure {
    /// `nWriteCounter`.
    n_write_counter: u64,
    /// `nOriginCntr`.
    n_origin_cntr: u64,
    /// `nSegment`.
    n_segment: i32,
    /// `aLevel[]`.
    a_level: Vec<Fts5StructureLevel>,
}

/// `fts5SegmentSize`.
fn segment_size(s: &Fts5StructureSegment) -> i32 {
    1 + s.pgno_last - s.pgno_first
}

/// `fts5StructureDecode`: `(cookie, structure)`.
fn structure_decode(p_data: &[u8], n_data: i64) -> Result<(i32, Fts5Structure)> {
    let i_cookie = get_u32(p_data, 0) as i32;
    let mut i: i64 = 4;
    let mut b_structure_v2 = false;
    if sub(p_data, 4, 4) == FTS5_STRUCTURE_V2 {
        i += 4;
        b_structure_v2 = true;
    }
    let (n_level, n) = gv32(p_data, i);
    i += n;
    let (mut n_segment, n) = gv32(p_data, i);
    i += n;
    if !(0..=FTS5_MAX_SEGMENT).contains(&n_level) || !(0..=FTS5_MAX_SEGMENT).contains(&n_segment) {
        return Err(fts5_corrupt());
    }
    let mut ret = Fts5Structure {
        n_segment,
        ..Default::default()
    };
    let (wc, n) = gv(p_data, i);
    ret.n_write_counter = wc;
    i += n;
    let mut n_origin_cntr: u64 = 0;
    for i_lvl in 0..n_level {
        if i >= n_data {
            return Err(fts5_corrupt());
        }
        let (n_merge, n) = gv32(p_data, i);
        i += n;
        let (n_total, n) = gv32(p_data, i);
        i += n;
        if n_total < n_merge {
            return Err(fts5_corrupt());
        }
        n_segment -= n_total;
        let mut lvl = Fts5StructureLevel {
            n_merge,
            a_seg: Vec::new(),
        };
        for _ in 0..n_total {
            if i >= n_data {
                return Err(fts5_corrupt());
            }
            let mut seg = Fts5StructureSegment::default();
            let (v, n) = gv32(p_data, i);
            seg.i_segid = v;
            i += n;
            let (v, n) = gv32(p_data, i);
            seg.pgno_first = v;
            i += n;
            let (v, n) = gv32(p_data, i);
            seg.pgno_last = v;
            i += n;
            if b_structure_v2 {
                let (v, n) = gv(p_data, i);
                seg.i_origin1 = v;
                i += n;
                let (v, n) = gv(p_data, i);
                seg.i_origin2 = v;
                i += n;
                let (v, n) = gv32(p_data, i);
                seg.n_pg_tombstone = v;
                i += n;
                let (v, n) = gv(p_data, i);
                seg.n_entry_tombstone = v;
                i += n;
                let (v, n) = gv(p_data, i);
                seg.n_entry = v;
                i += n;
                n_origin_cntr = n_origin_cntr.max(seg.i_origin2);
            }
            if seg.pgno_last < seg.pgno_first || seg.pgno_last > FTS5_MAX_PGNO {
                return Err(fts5_corrupt());
            }
            lvl.a_seg.push(seg);
        }
        if i_lvl > 0 && ret.a_level[(i_lvl - 1) as usize].n_merge != 0 && n_total == 0 {
            return Err(fts5_corrupt());
        }
        if i_lvl == n_level - 1 && lvl.n_merge != 0 {
            return Err(fts5_corrupt());
        }
        ret.a_level.push(lvl);
    }
    if n_segment != 0 {
        return Err(fts5_corrupt());
    }
    if b_structure_v2 {
        ret.n_origin_cntr = n_origin_cntr.wrapping_add(1);
    }
    Ok((i_cookie, ret))
}

/// `fts5StructureAddLevel`.
fn structure_add_level(s: &mut Fts5Structure) {
    s.a_level.push(Fts5StructureLevel::default());
}

/// `fts5StructurePromoteTo`.
fn structure_promote_to(i_promote: usize, sz_promote: i32, s: &mut Fts5Structure) {
    if s.a_level[i_promote].n_merge == 0 {
        for il in i_promote + 1..s.a_level.len() {
            if s.a_level[il].n_merge != 0 {
                return;
            }
            while let Some(last) = s.a_level[il].a_seg.last() {
                if segment_size(last) > sz_promote {
                    return;
                }
                let seg = s.a_level[il].a_seg.pop().expect("segment");
                s.a_level[i_promote].a_seg.insert(0, seg);
            }
        }
    }
}

/// `fts5StructurePromote`.
fn structure_promote(i_lvl: usize, s: &mut Fts5Structure) {
    if i_lvl >= s.a_level.len() {
        return;
    }
    let Some(seg) = s.a_level[i_lvl].a_seg.last() else {
        return;
    };
    let sz_seg = 1 + seg.pgno_last - seg.pgno_first;
    let mut i_promote: i64 = -1;
    let mut sz_promote = 0;

    // Check for condition (a).
    let mut i_tst = i_lvl as i64 - 1;
    while i_tst >= 0 && s.a_level[i_tst as usize].a_seg.is_empty() {
        i_tst -= 1;
    }
    if i_tst >= 0 {
        let sz_max = s.a_level[i_tst as usize]
            .a_seg
            .iter()
            .map(|x| x.pgno_last - x.pgno_first + 1)
            .fold(0, i32::max);
        if sz_max >= sz_seg {
            i_promote = i_tst;
            sz_promote = sz_max;
        }
    }
    if i_promote < 0 {
        i_promote = i_lvl as i64;
        sz_promote = sz_seg;
    }
    structure_promote_to(i_promote as usize, sz_promote, s);
}

// ---- the index ---------------------------------------------------------

/// The configuration changes `fts5FlushSecureDelete` makes to `pConfig`
/// (`iCookie++`, `iVersion = 5`). The index only has a shared reference to
/// the configuration, so they are kept here (valid while the
/// configuration's cookie is still `base_cookie`) and applied by
/// [`Fts5Index::load_config`] / [`Fts5Index::sync_config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CfgOverride {
    base_cookie: i32,
    cookie: i32,
    version: i32,
}

/// `struct Fts5Index`: one table's index, alive as long as the table is
/// connected (it carries the pending-terms hash between statements of a
/// transaction, and the cached structure).
#[derive(Debug, Default)]
pub(crate) struct Fts5Index {
    /// `nWorkUnit`.
    n_work_unit: i32,
    /// `pHash`.
    p_hash: Option<Fts5Hash>,
    /// `nPendingData`.
    n_pending_data: i32,
    /// `iWriteRowid`.
    i_write_rowid: i64,
    /// `bDelete`.
    b_delete: bool,
    /// `nContentlessDelete`.
    n_contentless_delete: i32,
    /// `nPendingRow`.
    n_pending_row: i32,
    /// `flushRc`.
    flush_rc: Option<Error>,
    /// `bInSync`.
    b_in_sync: bool,
    /// `nRead`.
    n_read: i32,
    /// `iStructVersion`.
    i_struct_version: i64,
    /// `pStruct`.
    p_struct: Option<Rc<Fts5Structure>>,
    /// Bumped each time `pStruct` is replaced (`sqlite3Fts5StructureRef`).
    struct_gen: u64,
    /// The cookie of the structure record `pStruct` was read from.
    struct_cookie: i32,
    /// Pending configuration changes (see [`CfgOverride`]).
    cfg_override: Option<CfgOverride>,
    /// Set when the structure was read from disk since the last
    /// [`Fts5Index::load_config`]: the cookie read (the `pConfig->iCookie
    /// != iCookie` check of `fts5StructureReadUncached` is done there).
    config_check: Option<i32>,
    /// The authorizer calls of the `sqlite3Fts5ConfigLoad` a structure
    /// read implies are owed (the structure was read early, by
    /// [`Fts5Index::load_config_early`]): they are made at the next
    /// structure read, where the C module reads it.
    config_auth_pending: bool,
    /// [`Fts5Index::load_config_early`] is running.
    config_auth_silent: bool,
    /// A structure read's `sqlite3Fts5ConfigLoad` failed preparing its
    /// statement (after setting the default values, `pgsz` among them).
    config_load_failed: bool,
}

/// The `(Fts5Index, Fts5Config, shadow tables)` triple the C functions
/// reach through `p` / `p->pConfig`.
pub(crate) struct Ctx<'a> {
    p: &'a mut Fts5Index,
    cfg: &'a Fts5Config,
    io: &'a mut dyn Fts5Io,
}

impl<'a> Ctx<'a> {
    fn new(p: &'a mut Fts5Index, cfg: &'a Fts5Config, io: &'a mut dyn Fts5Io) -> Ctx<'a> {
        Ctx { p, cfg, io }
    }

    /// `pConfig->iVersion` (including a pending secure-delete bump).
    fn i_version(&self) -> i32 {
        match self.p.cfg_override {
            Some(o) if o.base_cookie == self.cfg.i_cookie => o.version,
            _ => self.cfg.i_version,
        }
    }

    /// `pConfig->iCookie` (including a pending secure-delete bump).
    fn i_cookie(&self) -> i32 {
        match self.p.cfg_override {
            Some(o) if o.base_cookie == self.cfg.i_cookie => o.cookie,
            _ => self.cfg.i_cookie,
        }
    }

    /// `pConfig->eDetail`.
    fn e_detail(&self) -> i32 {
        self.cfg.e_detail
    }

    /// `fts5IndexCorruptRowid`.
    fn corrupt_rowid(&self, i_rowid: i64) -> Error {
        self.cfg.errmsg(format!(
            "fts5: corruption found reading blob {} from table \"{}\"",
            i_rowid, self.cfg.z_name
        ));
        fts5_corrupt()
    }

    /// `fts5IndexCorruptIdx`.
    fn corrupt_idx(&self) -> Error {
        self.cfg
            .errmsg(format!("fts5: corruption in table \"{}\"", self.cfg.z_name));
        fts5_corrupt()
    }

    /// `fts5DataRead`.
    fn data_read(&mut self, i_rowid: i64) -> Result<Fts5Data> {
        let r = self.io.data_read(i_rowid);
        self.p.n_read = self.p.n_read.wrapping_add(1);
        match r? {
            Some(v) => Ok(Fts5Data::new(v)),
            None => Err(self.corrupt_rowid(i_rowid)),
        }
    }

    /// `fts5LeafRead`.
    fn leaf_read(&mut self, i_rowid: i64) -> Result<Fts5Data> {
        let mut ret = self.data_read(i_rowid)?;
        if ret.nn >= 4 {
            ret.sz_leaf = get_u16(&ret.p, 2);
        }
        if ret.sz_leaf < 4 || ret.sz_leaf > ret.nn {
            return Err(self.corrupt_rowid(i_rowid));
        }
        Ok(ret)
    }

    /// `fts5DataWrite`.
    fn data_write(&mut self, i_rowid: i64, data: &[u8]) -> Result<()> {
        self.io.data_write(i_rowid, data)
    }

    /// `fts5DataDelete`.
    fn data_delete(&mut self, i_first: i64, i_last: i64) -> Result<()> {
        self.io.data_delete_range(i_first, i_last)
    }

    /// `fts5DataRemoveSegment`.
    fn data_remove_segment(&mut self, seg: &Fts5StructureSegment) -> Result<()> {
        let i_segid = seg.i_segid;
        let i_first = segment_rowid(i_segid, 0);
        let i_last = segment_rowid(i_segid + 1, 0) - 1;
        self.data_delete(i_first, i_last)?;
        if seg.n_pg_tombstone != 0 {
            let i_tomb1 = tombstone_rowid(i_segid, 0);
            let i_tomb2 = tombstone_rowid(i_segid, seg.n_pg_tombstone - 1);
            self.data_delete(i_tomb1, i_tomb2)?;
        }
        self.io.idx_delete_segment(i_segid)
    }

    /// `fts5StructureReadUncached`: `(cookie, structure)`. The
    /// `sqlite3Fts5ConfigLoad` call on a cookie change is done by
    /// [`Fts5Index::load_config`] (it needs a mutable configuration).
    fn structure_read_uncached(&mut self) -> Result<(i32, Fts5Structure)> {
        let data = self.data_read(FTS5_STRUCTURE_ROWID)?;
        match structure_decode(&data.p, i64::from(data.nn)) {
            Ok(r) => Ok(r),
            Err(e) => {
                self.cfg.errmsg(format!(
                    "fts5: corrupt structure record for table \"{}\"",
                    self.cfg.z_name
                ));
                Err(e)
            }
        }
    }

    /// `fts5IndexDataVersion`.
    fn index_data_version(&mut self) -> Result<i64> {
        self.io.data_version()
    }

    /// `fts5StructureRead`.
    fn structure_read(&mut self) -> Result<Rc<Fts5Structure>> {
        if self.p.p_struct.is_none() {
            self.p.i_struct_version = self.index_data_version()?;
            let (cookie, s) = self.structure_read_uncached()?;
            // fts5StructureReadUncached's sqlite3Fts5ConfigLoad (its rows
            // are read by `load_config`): the statement is prepared now.
            if self.cfg.pgsz == 0 || self.cfg.i_cookie != cookie {
                if self.p.config_auth_silent {
                    self.p.config_auth_pending = true;
                } else {
                    self.config_load_auth()?;
                }
            }
            self.p.p_struct = Some(Rc::new(s));
            self.p.struct_cookie = cookie;
            self.p.config_check = Some(cookie);
            self.p.struct_gen += 1;
        }
        if self.p.config_auth_pending && !self.p.config_auth_silent {
            self.p.config_auth_pending = false;
            self.config_load_auth()?;
        }
        Ok(self.p.p_struct.clone().expect("structure"))
    }

    /// The prepare of `sqlite3Fts5ConfigLoad`'s statement (its authorizer
    /// calls); a failure is noted for [`Fts5Index::load_config`].
    fn config_load_auth(&mut self) -> Result<()> {
        let r = self.io.config_load_auth();
        if r.is_err() {
            self.p.config_load_failed = true;
        }
        r
    }

    /// `fts5StructureInvalidate`.
    fn structure_invalidate(&mut self) {
        self.p.p_struct = None;
        self.p.config_auth_pending = false;
    }

    /// `fts5StructureWrite`.
    fn structure_write(&mut self, s: &Fts5Structure) -> Result<()> {
        let mut buf: Vec<u8> = Vec::with_capacity(64);
        let mut i_cookie = self.i_cookie();
        if i_cookie < 0 {
            i_cookie = 0;
        }
        buf.extend_from_slice(&(i_cookie as u32).to_be_bytes());
        if s.n_origin_cntr > 0 {
            buf.extend_from_slice(&FTS5_STRUCTURE_V2);
        }
        put_varint(&mut buf, s.a_level.len() as u64);
        put_varint(&mut buf, s.n_segment as i64 as u64);
        put_varint(&mut buf, s.n_write_counter);
        for lvl in &s.a_level {
            put_varint(&mut buf, lvl.n_merge as i64 as u64);
            put_varint(&mut buf, lvl.a_seg.len() as u64);
            for seg in &lvl.a_seg {
                put_varint(&mut buf, seg.i_segid as i64 as u64);
                put_varint(&mut buf, seg.pgno_first as i64 as u64);
                put_varint(&mut buf, seg.pgno_last as i64 as u64);
                if s.n_origin_cntr > 0 {
                    put_varint(&mut buf, seg.i_origin1);
                    put_varint(&mut buf, seg.i_origin2);
                    put_varint(&mut buf, seg.n_pg_tombstone as i64 as u64);
                    put_varint(&mut buf, seg.n_entry_tombstone);
                    put_varint(&mut buf, seg.n_entry);
                }
            }
        }
        self.data_write(FTS5_STRUCTURE_ROWID, &buf)
    }

    /// `fts5IndexDiscardData`.
    fn index_discard_data(&mut self) {
        if let Some(h) = self.p.p_hash.as_mut() {
            h.clear();
            self.p.n_pending_data = 0;
            self.p.n_pending_row = 0;
            self.p.flush_rc = None;
        }
        self.p.n_contentless_delete = 0;
    }
}

impl Fts5Index {
    /// `sqlite3Fts5IndexOpen` with `bCreate == 0` (no I/O).
    pub fn new(cfg: &Fts5Config) -> Fts5Index {
        let _ = cfg;
        Fts5Index {
            n_work_unit: FTS5_WORK_UNIT,
            ..Default::default()
        }
    }

    /// The `bCreate` part of `sqlite3Fts5IndexOpen`: create `%_data` and
    /// `%_idx` (`sqlite3Fts5CreateTable`) and `sqlite3Fts5IndexReinit`.
    pub fn create(&mut self, cfg: &Fts5Config, io: &mut dyn Fts5Io) -> Result<()> {
        io.create_shadow_table("data", "id INTEGER PRIMARY KEY, block BLOB", false)?;
        io.create_shadow_table("idx", "segid, term, pgno, PRIMARY KEY(segid, term)", true)?;
        self.reinit(cfg, io)
    }

    /// `sqlite3Fts5IndexQuery`.
    pub fn query(
        &mut self,
        cfg: &Fts5Config,
        io: &mut dyn Fts5Io,
        token: &[u8],
        flags: i32,
        colset: Option<&Fts5Colset>,
    ) -> Result<Fts5IndexIter> {
        Ctx::new(self, cfg, io).index_query(token, flags, colset)
    }

    /// `sqlite3Fts5IndexCloseReader` (there is no blob handle to close).
    pub fn close_reader(&mut self) {}

    /// `sqlite3Fts5IndexWrite`.
    pub fn write(
        &mut self,
        cfg: &Fts5Config,
        io: &mut dyn Fts5Io,
        i_col: i32,
        i_pos: i32,
        token: &[u8],
    ) -> Result<()> {
        let _ = io;
        let hash = self
            .p_hash
            .get_or_insert_with(|| Fts5Hash::new(cfg.e_detail));
        // Add the entry to the main terms index.
        hash.write(
            &mut self.n_pending_data,
            self.i_write_rowid,
            i_col,
            i_pos,
            FTS5_MAIN_PREFIX,
            token,
        );
        let n_prefix = (cfg.n_prefix.max(0) as usize).min(cfg.a_prefix.len());
        for (i, &n_char) in cfg.a_prefix.iter().enumerate().take(n_prefix) {
            let n_byte = charlen_to_bytelen(token, n_char);
            if n_byte > 0 {
                hash.write(
                    &mut self.n_pending_data,
                    self.i_write_rowid,
                    i_col,
                    i_pos,
                    FTS5_MAIN_PREFIX + i as u8 + 1,
                    &token[..n_byte as usize],
                );
            }
        }
        Ok(())
    }

    /// `sqlite3Fts5IndexBeginWrite`.
    pub fn begin_write(
        &mut self,
        cfg: &Fts5Config,
        io: &mut dyn Fts5Io,
        b_delete: bool,
        i_rowid: i64,
    ) -> Result<()> {
        // Allocate the hash table if it has not already been allocated.
        if self.p_hash.is_none() {
            self.p_hash = Some(Fts5Hash::new(cfg.e_detail));
        }
        // Flush the hash table to disk if required.
        let mut rc = Ok(());
        if i_rowid < self.i_write_rowid
            || (i_rowid == self.i_write_rowid && !self.b_delete)
            || self.n_pending_data > cfg.n_hash_size
        {
            rc = Ctx::new(self, cfg, io).index_flush();
        }
        self.i_write_rowid = i_rowid;
        self.b_delete = b_delete;
        if !b_delete {
            self.n_pending_row += 1;
        }
        rc
    }

    /// `sqlite3Fts5IndexSync`.
    pub fn sync(&mut self, cfg: &Fts5Config, io: &mut dyn Fts5Io) -> Result<()> {
        if self.b_in_sync {
            return Ok(());
        }
        self.b_in_sync = true;
        let rc = Ctx::new(self, cfg, io).index_flush();
        self.b_in_sync = false;
        rc
    }

    /// `sqlite3Fts5IndexRollback`.
    pub fn rollback(&mut self, cfg: &Fts5Config, io: &mut dyn Fts5Io) -> Result<()> {
        let mut x = Ctx::new(self, cfg, io);
        x.index_discard_data();
        x.structure_invalidate();
        Ok(())
    }

    /// `sqlite3Fts5IndexGetAverages`: `*pnRow` returned, `anSize[]` filled.
    pub fn get_averages(
        &mut self,
        cfg: &Fts5Config,
        io: &mut dyn Fts5Io,
        an_size: &mut [i64],
    ) -> Result<i64> {
        let n_col = (cfg.n_col.max(0) as usize).min(an_size.len());
        for v in an_size.iter_mut() {
            *v = 0;
        }
        let data = Ctx::new(self, cfg, io).data_read(FTS5_AVERAGES_ROWID)?;
        let mut n_row = 0;
        if data.nn != 0 {
            let mut i: i64 = 0;
            let (v, n) = gv(&data.p, i);
            n_row = v as i64;
            i += n;
            let mut i_col = 0;
            while i < i64::from(data.nn) && i_col < n_col {
                let (v, n) = gv(&data.p, i);
                an_size[i_col] = v as i64;
                i += n;
                i_col += 1;
            }
        }
        Ok(n_row)
    }

    /// `sqlite3Fts5IndexSetAverages`.
    pub fn set_averages(
        &mut self,
        cfg: &Fts5Config,
        io: &mut dyn Fts5Io,
        data: &[u8],
    ) -> Result<()> {
        Ctx::new(self, cfg, io).data_write(FTS5_AVERAGES_ROWID, data)
    }

    /// `sqlite3Fts5IndexIntegrityCheck`.
    pub fn integrity_check(
        &mut self,
        cfg: &Fts5Config,
        io: &mut dyn Fts5Io,
        cksum: u64,
        b_use_cksum: bool,
    ) -> Result<()> {
        Ctx::new(self, cfg, io).index_integrity_check(cksum, b_use_cksum)
    }

    /// `sqlite3Fts5IndexSetCookie`: overwrite the first 4 bytes of the
    /// structure record (the `sqlite3_blob_write`).
    pub fn set_cookie(&mut self, cfg: &Fts5Config, io: &mut dyn Fts5Io, i_new: i32) -> Result<()> {
        let _ = cfg;
        match io.data_read(FTS5_STRUCTURE_ROWID)? {
            Some(mut v) if v.len() >= 4 => {
                v[..4].copy_from_slice(&(i_new as u32).to_be_bytes());
                io.data_write(FTS5_STRUCTURE_ROWID, &v)
            }
            Some(_) => Err(Error::Error(String::from("SQL logic error"))),
            None => Err(Error::Error(String::from("no such rowid: 10"))),
        }
    }

    /// `sqlite3Fts5IndexReadCookie`: the cookie at the start of the
    /// structure record, or `cfg.i_cookie` (unchanged) when there is no
    /// structure record or it is shorter than 4 bytes.
    pub fn read_cookie(&mut self, cfg: &Fts5Config, io: &mut dyn Fts5Io) -> Result<i32> {
        match io.data_read(FTS5_STRUCTURE_ROWID)? {
            Some(v) if v.len() >= 4 => Ok(get_u32(&v, 0) as i32),
            _ => Ok(cfg.i_cookie),
        }
    }

    /// `sqlite3Fts5IndexReads`.
    pub fn reads(&self) -> i32 {
        self.n_read
    }

    /// `sqlite3Fts5IndexReinit`.
    pub fn reinit(&mut self, cfg: &Fts5Config, io: &mut dyn Fts5Io) -> Result<()> {
        let mut x = Ctx::new(self, cfg, io);
        x.structure_invalidate();
        x.index_discard_data();
        let tmp = Fts5Structure {
            n_origin_cntr: u64::from(cfg.b_contentless_delete),
            ..Default::default()
        };
        x.data_write(FTS5_AVERAGES_ROWID, &[])?;
        x.structure_write(&tmp)
    }

    /// `sqlite3Fts5IndexOptimize`.
    pub fn optimize(&mut self, cfg: &Fts5Config, io: &mut dyn Fts5Io) -> Result<()> {
        Ctx::new(self, cfg, io).index_optimize()
    }

    /// `sqlite3Fts5IndexMerge`.
    pub fn merge(&mut self, cfg: &Fts5Config, io: &mut dyn Fts5Io, n_merge: i32) -> Result<()> {
        Ctx::new(self, cfg, io).index_merge_cmd(n_merge)
    }

    /// Whether a flush ([`sync`](Self::sync)) has anything to write: the
    /// pending terms, or contentless deletes.
    pub fn has_pending(&self) -> bool {
        self.n_pending_data != 0 || self.n_contentless_delete != 0
    }

    /// `sqlite3Fts5IndexReset`: invalidate the cached structure if another
    /// connection wrote the database (`PRAGMA data_version` changed).
    pub fn reset(&mut self, io: &mut dyn Fts5Io) -> Result<()> {
        let v = io.data_version()?;
        if v != self.i_struct_version {
            self.p_struct = None;
            self.config_auth_pending = false;
        }
        Ok(())
    }

    /// `sqlite3Fts5IndexLoadConfig` (reloads `cfg` from `%_config` when the
    /// structure cookie changed). Also applies the configuration changes
    /// made by a secure-delete flush (see [`Fts5Index::sync_config`]).
    pub fn load_config(&mut self, cfg: &mut Fts5Config, io: &mut dyn Fts5Io) -> Result<()> {
        self.sync_config(cfg);
        self.config_load_failed = false;
        if let Err(e) = Ctx::new(self, cfg, io).structure_read() {
            // sqlite3Fts5ConfigLoad set the default values (a non-zero
            // `pgsz`) before its statement failed.
            if core::mem::take(&mut self.config_load_failed) {
                cfg.load_defaults();
            }
            return Err(e);
        }
        let Some(i_cookie) = self.config_check.take() else {
            return Ok(());
        };
        if cfg.pgsz == 0 || cfg.i_cookie != i_cookie {
            let rows = io.config_rows()?;
            if let Err(e) = cfg.load_rows(&rows, i_cookie) {
                self.p_struct = None;
                self.config_auth_pending = false;
                return Err(e);
            }
        }
        Ok(())
    }

    /// Whether a structure read's configuration load failed preparing its
    /// statement since the last call.
    pub fn take_config_load_failed(&mut self) -> bool {
        core::mem::take(&mut self.config_load_failed)
    }

    /// [`load_config`](Self::load_config) done before the C module would
    /// read the structure (xUpdate reloads the configuration up front): the
    /// authorizer calls of the configuration load are made at the next
    /// structure read instead.
    pub fn load_config_early(&mut self, cfg: &mut Fts5Config, io: &mut dyn Fts5Io) -> Result<()> {
        self.config_auth_silent = true;
        let r = self.load_config(cfg, io);
        self.config_auth_silent = false;
        r
    }

    /// Apply to `cfg` the `pConfig->iCookie++; pConfig->iVersion = 5` that
    /// `fts5FlushSecureDelete` did while the index only had a shared
    /// reference to the configuration.
    pub fn sync_config(&mut self, cfg: &mut Fts5Config) {
        if let Some(o) = self.cfg_override.take()
            && o.base_cookie == cfg.i_cookie
        {
            cfg.i_cookie = o.cookie;
            cfg.i_version = o.version;
        }
    }

    /// `sqlite3Fts5IndexGetOrigin`.
    pub fn get_origin(&mut self, cfg: &Fts5Config, io: &mut dyn Fts5Io) -> Result<i64> {
        let s = Ctx::new(self, cfg, io).structure_read()?;
        Ok(s.n_origin_cntr as i64)
    }

    /// `sqlite3Fts5IndexContentlessDelete`.
    pub fn contentless_delete(
        &mut self,
        cfg: &Fts5Config,
        io: &mut dyn Fts5Io,
        i_origin: i64,
        i_rowid: i64,
    ) -> Result<()> {
        Ctx::new(self, cfg, io).index_contentless_delete(i_origin, i_rowid)
    }

    /// `sqlite3Fts5StructureRef` + `sqlite3Fts5StructureTest`: an opaque
    /// token identifying the structure object currently cached in
    /// `p->pStruct` (no I/O; fts5vocab compares two tokens to detect that
    /// the cached structure was replaced under an open cursor, which C
    /// does by pointer comparison). 0 when no structure is cached.
    pub fn structure_token(&self) -> u64 {
        if self.p_struct.is_some() {
            self.struct_gen
        } else {
            0
        }
    }
}

/// `sqlite3Fts5IndexEntryCksum`.
pub(crate) fn entry_cksum(i_rowid: i64, i_col: i32, i_pos: i32, i_idx: i32, term: &[u8]) -> u64 {
    let mut ret = i_rowid as u64;
    ret = ret.wrapping_add((ret << 3).wrapping_add(i64::from(i_col) as u64));
    ret = ret.wrapping_add((ret << 3).wrapping_add(i64::from(i_pos) as u64));
    if i_idx >= 0 {
        ret = ret.wrapping_add(
            (ret << 3).wrapping_add((i64::from(FTS5_MAIN_PREFIX) + i64::from(i_idx)) as u64),
        );
    }
    for &c in term {
        // `pTerm[i]` is a (signed) char in C.
        ret = ret.wrapping_add((ret << 3).wrapping_add(c as i8 as i64 as u64));
    }
    ret
}

/// `sqlite3Fts5IndexCharlenToBytelen`.
pub(crate) fn charlen_to_bytelen(p: &[u8], n_char: i32) -> i32 {
    let n_byte = p.len();
    let mut n = 0usize;
    let mut i = 0;
    while i < n_char {
        if n >= n_byte {
            return 0; // Input contains fewer than nChar chars
        }
        let c = p[n];
        n += 1;
        if c >= 0xc0 {
            if n >= n_byte {
                return 0;
            }
            while p[n] & 0xc0 == 0x80 {
                n += 1;
                if n >= n_byte {
                    if i + 1 == n_char {
                        break;
                    }
                    return 0;
                }
            }
        }
        i += 1;
    }
    n as i32
}

/// `fts5IndexCharlen`.
fn index_charlen(p_in: &[u8]) -> i32 {
    let mut n_char = 0;
    let mut i = 0;
    while i < p_in.len() {
        let c = p_in[i];
        i += 1;
        if c >= 0xc0 {
            while i < p_in.len() && (p_in[i] & 0xc0) == 0x80 {
                i += 1;
            }
        }
        n_char += 1;
    }
    n_char
}

/// `fts5IndexColsetTest`.
fn index_colset_test(colset: &Fts5Colset, i_col: i64) -> bool {
    colset.ai_col.iter().any(|&c| i64::from(c) == i_col)
}
