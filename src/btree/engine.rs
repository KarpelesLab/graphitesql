//! The b-tree write path, ported from SQLite's `btree.c`.
//!
//! This is a direct port of the cell- and page-level machinery SQLite uses to
//! modify a b-tree: `fillInCell`, `insertCell` / `insertCellFast`, `dropCell`,
//! `allocateSpace` / `pageFindSlot` / `defragmentPage` / `freeSpace`, and the
//! balancing routines `balance()`, `balance_quick()`, `balance_nonroot()`
//! (with its `editPage` / `pageInsertArray` / `pageFreeArray` /
//! `rebuildPage` helpers) and `balance_deeper()`, plus the cursor-level
//! halves of `sqlite3BtreeInsert` and `sqlite3BtreeDelete`. Every step —
//! the choice of siblings and dividers, the cell distribution, the order in
//! which cells are moved, where a cell lands inside a page, which freelist
//! page is reused — follows the C code, so the same sequence of operations
//! produces the same page images as SQLite.
//!
//! Pages being modified are held as [`MemPage`]s in a small per-operation
//! [`Store`]: the page buffer is taken out of the pager's overlay (no copy),
//! edited in place, and handed back when the operation ends. Where the C
//! code reads cells through raw pointers into pages that are being rewritten,
//! relying on a careful update order, this port does the same with the
//! sibling page buffers themselves: a page's buffer is moved out of the
//! cell array only when that page's turn to be rewritten comes, once every
//! cell leaving it has been copied elsewhere (no page is copied).
//!
//! The pointer map of an auto-vacuum database is not maintained here: the
//! pager rebuilds it at commit.

use crate::error::{Error, Result};
use crate::pager::BtPager;
use crate::util::varint;
use alloc::rc::Rc;
use alloc::vec::Vec;

const PTF_INTKEY: u8 = 0x01;
const PTF_ZERODATA: u8 = 0x02;
const PTF_LEAFDATA: u8 = 0x04;
const PTF_LEAF: u8 = 0x08;

/// `NB`: pages taking part in a balance.
const NB: usize = 3;

#[cfg_attr(feature = "fuzzcov", track_caller)]
fn corrupt(what: &str) -> Error {
    crate::fuzzcov::corrupt(alloc::format!("database disk image is malformed ({what})"))
}

/// `Rc::make_mut` of a page buffer, with the unshared case (the usual
/// one: the b-tree layer edits a page nobody else holds) inline.
#[inline(always)]
fn buf_mut(rc: &mut Rc<Vec<u8>>) -> &mut Vec<u8> {
    if Rc::strong_count(rc) == 1 && Rc::weak_count(rc) == 0 {
        Rc::get_mut(rc).expect("unshared page buffer")
    } else {
        Rc::make_mut(rc)
    }
}

#[inline(always)]
fn get2(d: &[u8], at: usize) -> usize {
    // One bounds check for both bytes.
    let b = &d[at..at + 2];
    u16::from_be_bytes([b[0], b[1]]) as usize
}

#[inline(always)]
fn put2(d: &mut [u8], at: usize, v: usize) {
    d[at..at + 2].copy_from_slice(&(v as u16).to_be_bytes());
}

/// `get2byteNotZero`: a 2-byte value where 0 means 65536.
#[inline(always)]
fn get2_nz(d: &[u8], at: usize) -> usize {
    ((get2(d, at).wrapping_sub(1)) & 0xffff) + 1
}

#[inline(always)]
fn get4(d: &[u8], at: usize) -> u32 {
    let b = &d[at..at + 4];
    u32::from_be_bytes([b[0], b[1], b[2], b[3]])
}

#[inline(always)]
fn put4(d: &mut [u8], at: usize, v: u32) {
    d[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

/// `getVarint32` on a bounds-checked slice.
#[inline]
fn varint32(d: &[u8]) -> Result<(usize, usize)> {
    if let Some(&b) = d.first()
        && b < 0x80
    {
        return Ok((b as usize, 1));
    }
    let (v, n) = varint::decode(d).ok_or_else(|| corrupt("short varint"))?;
    Ok((v.min(0x7fff_ffff) as usize, n))
}

/// The varint length of a 9-byte-max varint at the start of `d` (the
/// `while( (*pIter++)&0x80 && pIter<pEnd )` loops of `btree.c`).
#[inline]
fn varint_len(d: &[u8]) -> Result<usize> {
    for i in 0..9 {
        let b = *d.get(i).ok_or_else(|| corrupt("short varint"))?;
        if b & 0x80 == 0 {
            return Ok(i + 1);
        }
    }
    Ok(9)
}

/// [`varint_len`], `None` for a truncated varint.
#[inline(always)]
fn varint_len_opt(d: &[u8]) -> Option<usize> {
    for i in 0..9 {
        if *d.get(i)? < 0x80 {
            return Some(i + 1);
        }
    }
    Some(9)
}

/// What `xParseCell` reports about a cell (`CellInfo`).
#[derive(Debug, Clone, Copy)]
pub(crate) struct CellInfo {
    /// The rowid (table b-tree) or the payload size (index b-tree).
    pub(crate) n_key: i64,
    /// Total payload bytes.
    pub(crate) n_payload: usize,
    /// Payload bytes stored on the page.
    pub(crate) n_local: usize,
    /// Offset of the payload from the start of the cell.
    pub(crate) payload_off: usize,
    /// Size of the cell on the page.
    pub(crate) n_size: usize,
}

/// A b-tree page being modified (`MemPage`).
pub(crate) struct MemPage {
    /// The page number.
    pub(crate) pgno: u32,
    /// The whole page image (`pageSize` bytes).
    pub(crate) data: Vec<u8>,
    /// `hdrOffset`: 100 on page 1, else 0.
    hdr: usize,
    pub(crate) leaf: bool,
    pub(crate) int_key: bool,
    pub(crate) int_key_leaf: bool,
    child_ptr_size: usize,
    cell_offset: usize,
    pub(crate) n_cell: usize,
    /// Free bytes on the page (`nFree`).
    n_free: i64,
    max_local: usize,
    min_local: usize,
    usable: usize,
    /// `aiOvfl[]` / `apOvfl[]`: cells that did not fit, with their index.
    ovfl: OvflCells,
    /// The pager's image of a page loaded only to be read (a balance
    /// sibling that may be freed), shared rather than copied; [`data`] is
    /// then empty. Such a page is taken from the pager only once made
    /// writable (`sqlite3PagerWrite`), so a sibling the balance frees never
    /// dirties the pager.
    ///
    /// [`data`]: Self::data
    shared: Option<Rc<Vec<u8>>>,
}

/// `pageFindSlot` on page image `d` (b-tree header at `hdr`): the offset
/// of `n_byte` bytes taken from a freeblock, `Ok(None)` (the page
/// untouched) when no freeblock fits.
fn find_slot_in(d: &mut [u8], hdr: usize, usable: usize, n_byte: usize) -> Result<Option<usize>> {
    let mut i_addr = hdr + 1;
    let mut pc = get2(d, i_addr);
    if n_byte > usable {
        return Ok(None);
    }
    let max_pc = usable - n_byte;
    while pc <= max_pc {
        if pc + 4 > usable {
            return Err(corrupt("freeblock past end"));
        }
        let size = get2(d, pc + 2);
        if size >= n_byte {
            let x = size - n_byte;
            if x < 4 {
                if d[hdr + 7] > 57 {
                    return Ok(None);
                }
                d.copy_within(pc..pc + 2, i_addr);
                d[hdr + 7] += x as u8;
                return Ok(Some(pc));
            } else if x + pc > max_pc {
                return Err(corrupt("freeblock past end"));
            }
            put2(d, pc + 2, x);
            return Ok(Some(pc + x));
        }
        i_addr = pc;
        pc = get2(d, pc);
        if pc <= i_addr {
            if pc != 0 {
                return Err(corrupt("freeblocks out of order"));
            }
            return Ok(None);
        }
    }
    if pc + 4 > max_pc + n_byte {
        return Err(corrupt("freeblock past end"));
    }
    Ok(None)
}

/// How cells are built for a page (`fillInCell` parameters).
#[derive(Debug, Clone, Copy)]
pub(crate) struct CellFmt {
    child_ptr_size: usize,
    int_key: bool,
    max_local: usize,
    min_local: usize,
    usable: usize,
}

/// The page format `xCellSize` measures cells with (the `pRef` page of a
/// [`CellArray`]).
#[derive(Debug, Clone, Copy)]
struct SizeRef {
    leaf: bool,
    int_key: bool,
    child_ptr_size: usize,
    max_local: usize,
    min_local: usize,
    usable: usize,
}

impl SizeRef {
    /// `xCellSize` of the cell at the start of `c`.
    #[inline(always)]
    fn cell_size(&self, c: &[u8]) -> Result<usize> {
        // The common case: a one-byte payload size (and rowid), all of the
        // payload on the page.
        let lead = self.child_ptr_size;
        if let Some(&b0) = c.get(lead)
            && b0 < 0x80
        {
            let n = b0 as usize;
            if !self.int_key {
                if n <= self.max_local {
                    return Ok((n + lead + 1).max(4));
                }
            } else if self.leaf {
                if n <= self.max_local
                    && let Some(nr) = c.get(1..).and_then(varint_len_opt)
                {
                    return Ok((n + 1 + nr).max(4));
                }
            } else {
                return Ok(5);
            }
        }
        self.cell_size_slow(c)
    }

    /// The common case of [`cell_size`](Self::cell_size): a one-byte
    /// payload size, all of the payload on the page (so no overflow page);
    /// `None` otherwise.
    #[inline(always)]
    fn fast_size(&self, c: &[u8]) -> Option<usize> {
        let lead = self.child_ptr_size;
        let n = *c.get(lead)? as usize;
        if n >= 0x80 {
            return None;
        }
        if !self.int_key {
            (n <= self.max_local).then(|| (n + lead + 1).max(4))
        } else if self.leaf {
            if n > self.max_local {
                return None;
            }
            let nr = c.get(1..).and_then(varint_len_opt)?;
            Some((n + 1 + nr).max(4))
        } else {
            Some(5)
        }
    }

    /// [`cell_size`](Self::cell_size) past its common case.
    #[inline(never)]
    fn cell_size_slow(&self, c: &[u8]) -> Result<usize> {
        if !self.leaf && self.int_key {
            // cellSizePtrNoPayload
            return Ok(4 + varint_len(c.get(4..).ok_or_else(|| corrupt("short cell"))?)?);
        }
        let lead = self.child_ptr_size;
        let (n_payload, n1) = varint32(c.get(lead..).ok_or_else(|| corrupt("short cell"))?)?;
        let mut n_hdr = lead + n1;
        if self.int_key {
            n_hdr += varint_len(c.get(n_hdr..).ok_or_else(|| corrupt("short cell"))?)?;
        }
        Ok(self.local_size(n_payload, n_hdr))
    }

    /// The on-page size of a cell with an `n_hdr`-byte header and
    /// `n_payload` bytes of payload (`cellSizePtr*`).
    #[inline]
    fn local_size(&self, n_payload: usize, n_hdr: usize) -> usize {
        if n_payload <= self.max_local {
            (n_payload + n_hdr).max(4)
        } else {
            let min = self.min_local;
            let mut n = min + (n_payload - min) % (self.usable - 4);
            if n > self.max_local {
                n = min;
            }
            n + n_hdr + 4
        }
    }
}

/// The free space of b-tree page image `d` (`btreeComputeFreeSpace`).
fn free_space_of(
    d: &[u8],
    hdr: usize,
    usable: usize,
    child_ptr_size: usize,
    n_cell: usize,
) -> Result<i64> {
    let top = get2_nz(d, hdr + 5);
    let first = hdr + 8 + child_ptr_size + 2 * n_cell;
    let last = usable - 4;
    let mut pc = get2(d, hdr + 1);
    let mut n_free = d[hdr + 7] as usize + top;
    if pc > 0 {
        if pc < top {
            return Err(corrupt("freeblock before content"));
        }
        let (mut next, mut size);
        loop {
            if pc > last {
                return Err(corrupt("freeblock past end"));
            }
            next = get2(d, pc);
            size = get2(d, pc + 2);
            if size < 4 {
                return Err(corrupt("short freeblock"));
            }
            n_free += size;
            if next < pc + size + 4 {
                break;
            }
            pc = next;
        }
        if next > 0 {
            return Err(corrupt("freeblocks out of order"));
        }
        if pc + size > usable {
            return Err(corrupt("freeblock past end"));
        }
    }
    if n_free > usable || n_free < first {
        return Err(corrupt("bad free space"));
    }
    Ok((n_free - first) as i64)
}

/// `freeSpace` on page image `d` (b-tree header at `hdr`), short of the
/// `nFree` bookkeeping, which is the caller's.
fn free_space_in(
    d: &mut [u8],
    hdr: usize,
    usable: usize,
    mut i_start: usize,
    i_size0: usize,
    secure: bool,
) -> Result<()> {
    let mut i_size = i_size0;
    let mut i_end = i_start + i_size;
    let mut i_ptr = hdr + 1;
    let mut i_free_blk;
    if i_end > usable {
        return Err(corrupt("freed cell past page"));
    }
    if d[i_ptr + 1] == 0 && d[i_ptr] == 0 {
        i_free_blk = 0;
    } else {
        loop {
            i_free_blk = get2(d, i_ptr);
            if i_free_blk >= i_start {
                break;
            }
            if i_free_blk <= i_ptr {
                if i_free_blk == 0 {
                    break;
                }
                return Err(corrupt("freeblocks out of order"));
            }
            i_ptr = i_free_blk;
            if i_ptr + 4 > usable {
                return Err(corrupt("freeblock past end"));
            }
        }
        if i_free_blk > usable - 4 {
            return Err(corrupt("freeblock past end"));
        }
        let mut n_frag = 0usize;
        if i_free_blk != 0 && i_end + 3 >= i_free_blk {
            if i_end > i_free_blk {
                return Err(corrupt("freeblock overlap"));
            }
            n_frag = i_free_blk - i_end;
            i_end = i_free_blk + get2(d, i_free_blk + 2);
            if i_end > usable {
                return Err(corrupt("freeblock past end"));
            }
            i_size = i_end - i_start;
            i_free_blk = get2(d, i_free_blk);
        }
        if i_ptr > hdr + 1 {
            let i_ptr_end = i_ptr + get2(d, i_ptr + 2);
            if i_ptr_end + 3 >= i_start {
                if i_ptr_end > i_start {
                    return Err(corrupt("freeblock overlap"));
                }
                n_frag += i_start - i_ptr_end;
                i_size = i_end - i_ptr;
                i_start = i_ptr;
            }
        }
        if n_frag > d[hdr + 7] as usize {
            return Err(corrupt("fragment count"));
        }
        d[hdr + 7] -= n_frag as u8;
    }
    let x = get2(d, hdr + 5);
    if secure {
        d[i_start..i_start + i_size].fill(0);
    }
    if i_start <= x {
        if i_start < x || i_ptr != hdr + 1 {
            return Err(corrupt("freeblock before content"));
        }
        put2(d, hdr + 1, i_free_blk);
        put2(d, hdr + 5, i_end);
    } else {
        put2(d, i_ptr, i_start);
        put2(d, i_start, i_free_blk);
        put2(d, i_start + 2, i_size.min(0xffff));
    }
    Ok(())
}

impl MemPage {
    fn new_raw(pgno: u32, data: Vec<u8>, usable: usize) -> MemPage {
        MemPage {
            pgno,
            data,
            hdr: if pgno == 1 { 100 } else { 0 },
            leaf: false,
            int_key: false,
            int_key_leaf: false,
            child_ptr_size: 0,
            cell_offset: 0,
            n_cell: 0,
            n_free: -1,
            max_local: 0,
            min_local: 0,
            usable,
            ovfl: Vec::new(),
            shared: None,
        }
    }

    /// `decodeFlags`.
    fn decode_flags(&mut self, flags: u8) -> Result<()> {
        cov!(flags);
        let u = self.usable;
        let max_leaf = u - 35;
        let min_leaf = (u - 12) * 32 / 255 - 23;
        let max_local = (u - 12) * 64 / 255 - 23;
        match flags {
            13 => {
                self.leaf = true;
                self.int_key = true;
                self.int_key_leaf = true;
                self.child_ptr_size = 0;
                self.max_local = max_leaf;
                self.min_local = min_leaf;
            }
            10 => {
                self.leaf = true;
                self.int_key = false;
                self.int_key_leaf = false;
                self.child_ptr_size = 0;
                self.max_local = max_local;
                self.min_local = min_leaf;
            }
            2 => {
                self.leaf = false;
                self.int_key = false;
                self.int_key_leaf = false;
                self.child_ptr_size = 4;
                self.max_local = max_local;
                self.min_local = min_leaf;
            }
            5 => {
                self.leaf = false;
                self.int_key = true;
                self.int_key_leaf = false;
                self.child_ptr_size = 4;
                self.max_local = max_leaf;
                self.min_local = min_leaf;
            }
            _ => return Err(corrupt("bad page type")),
        }
        Ok(())
    }

    /// [`init`](Self::init) with the free space already known (`nFree` of
    /// the page as this connection last left it, see [`FreeHint`]).
    fn init_known_free(&mut self, n_free: i64) -> Result<()> {
        if self.usable < 480 || self.data.len() < self.usable || self.hdr + 12 > self.usable {
            return Err(corrupt("page too small"));
        }
        self.decode_flags(self.data[self.hdr])?;
        self.cell_offset = self.hdr + 8 + self.child_ptr_size;
        self.n_cell = get2(&self.data, self.hdr + 3);
        if self.n_cell > (self.data.len() - 8) / 6 {
            return Err(corrupt("too many cells"));
        }
        self.ovfl.clear();
        self.n_free = n_free;
        Ok(())
    }

    /// `btreeInitPage` + `btreeComputeFreeSpace`.
    fn init(&mut self) -> Result<()> {
        if self.usable < 480 || self.data.len() < self.usable || self.hdr + 12 > self.usable {
            return Err(corrupt("page too small"));
        }
        self.decode_flags(self.data[self.hdr])?;
        self.cell_offset = self.hdr + 8 + self.child_ptr_size;
        self.n_cell = get2(&self.data, self.hdr + 3);
        if self.n_cell > (self.data.len() - 8) / 6 {
            return Err(corrupt("too many cells"));
        }
        self.ovfl.clear();
        self.compute_free_space()
    }

    /// [`init`](Self::init) of a page whose image `d` is not in
    /// [`data`](Self::data) (a [`shared`](Self::shared) page). `Ok(false)`:
    /// the page needs the empty-page fix-up of
    /// [`compute_free_space`](Self::compute_free_space), which only a
    /// private copy can get.
    #[inline(always)]
    fn init_shared(&mut self, d: &[u8], hint: i64) -> Result<bool> {
        if self.usable < 480 || d.len() < self.usable || self.hdr + 12 > self.usable {
            return Err(corrupt("page too small"));
        }
        self.decode_flags(d[self.hdr])?;
        self.cell_offset = self.hdr + 8 + self.child_ptr_size;
        self.n_cell = get2(d, self.hdr + 3);
        if self.n_cell > (d.len() - 8) / 6 {
            return Err(corrupt("too many cells"));
        }
        self.ovfl.clear();
        if hint >= 0 {
            self.n_free = hint;
            return Ok(true);
        }
        if self.needs_empty_fixup(d) {
            return Ok(false);
        }
        self.n_free = free_space_of(d, self.hdr, self.usable, self.child_ptr_size, self.n_cell)?;
        Ok(true)
    }

    /// Whether [`compute_free_space`](Self::compute_free_space) re-zeroes
    /// page image `d` (see there).
    #[inline]
    fn needs_empty_fixup(&self, d: &[u8]) -> bool {
        self.n_cell == 0 && get2(d, self.hdr + 1) == 0 && get2_nz(d, self.hdr + 5) > self.usable
    }

    /// `btreeComputeFreeSpace`.
    fn compute_free_space(&mut self) -> Result<()> {
        let hdr = self.hdr;
        let usable = self.usable;
        // Leniency beyond SQLite (kept from the previous writer): an empty
        // page without freeblocks whose content area starts past the usable
        // size — its file's reserved-bytes field was raised after the page
        // was zeroed — is re-zeroed for the current usable size.
        if self.needs_empty_fixup(&self.data) {
            put2(&mut self.data, hdr + 5, usable);
            self.data[hdr + 7] = 0;
        }
        self.n_free = free_space_of(&self.data, hdr, usable, self.child_ptr_size, self.n_cell)?;
        Ok(())
    }

    /// The page image: [`data`](Self::data), or the [`shared`](Self::shared)
    /// one.
    #[inline]
    fn image(&self) -> &[u8] {
        match &self.shared {
            Some(r) => r,
            None => &self.data,
        }
    }

    fn fmt(&self) -> CellFmt {
        CellFmt {
            child_ptr_size: self.child_ptr_size,
            int_key: self.int_key,
            max_local: self.max_local,
            min_local: self.min_local,
            usable: self.usable,
        }
    }

    /// `findCell`: the offset of cell `i` (bounds-checked).
    #[inline]
    fn find_cell(&self, i: usize) -> Result<usize> {
        let at = self.cell_offset + 2 * i;
        if at + 2 > self.usable {
            return Err(corrupt("cell index past page"));
        }
        let pc = get2(&self.data, at) & (self.data.len() - 1);
        if pc < self.cell_offset || pc + 4 > self.usable {
            return Err(corrupt("cell offset out of range"));
        }
        Ok(pc)
    }

    /// What `xCellSize` needs to know about this page.
    #[inline]
    fn size_ref(&self) -> SizeRef {
        SizeRef {
            leaf: self.leaf,
            int_key: self.int_key,
            child_ptr_size: self.child_ptr_size,
            max_local: self.max_local,
            min_local: self.min_local,
            usable: self.usable,
        }
    }

    /// `xCellSize` of the cell at the start of `c`.
    #[inline]
    fn cell_size(&self, c: &[u8]) -> Result<usize> {
        self.size_ref().cell_size(c)
    }

    /// The on-page size of a cell with an `n_hdr`-byte header and
    /// `n_payload` bytes of payload (`cellSizePtr*`).
    #[inline]
    fn local_size(&self, n_payload: usize, n_hdr: usize) -> usize {
        self.size_ref().local_size(n_payload, n_hdr)
    }

    /// The size of the cell at page offset `pc`, checked to lie on the page.
    fn cell_size_at(&self, pc: usize) -> Result<usize> {
        let sz = self.cell_size(&self.data[pc..self.usable])?;
        if pc + sz > self.usable {
            return Err(corrupt("cell past page"));
        }
        Ok(sz)
    }

    /// `xParseCell` of the cell at the start of `c`.
    fn parse_cell(&self, c: &[u8]) -> Result<CellInfo> {
        if !self.leaf && self.int_key {
            let (k, n) = varint::decode_i64(c.get(4..).ok_or_else(|| corrupt("short cell"))?)
                .ok_or_else(|| corrupt("short varint"))?;
            return Ok(CellInfo {
                n_key: k,
                n_payload: 0,
                n_local: 0,
                payload_off: 4 + n,
                n_size: 4 + n,
            });
        }
        let lead = self.child_ptr_size;
        let (n_payload, n1) = varint32(c.get(lead..).ok_or_else(|| corrupt("short cell"))?)?;
        let mut off = lead + n1;
        let n_key = if self.int_key {
            let (k, n2) = varint::decode_i64(c.get(off..).ok_or_else(|| corrupt("short cell"))?)
                .ok_or_else(|| corrupt("short varint"))?;
            off += n2;
            k
        } else {
            n_payload as i64
        };
        let n_size = self.local_size(n_payload, off);
        let n_local = if n_payload <= self.max_local {
            n_payload
        } else {
            n_size - off - 4
        };
        Ok(CellInfo {
            n_key,
            n_payload,
            n_local,
            payload_off: off,
            n_size,
        })
    }

    /// `zeroPage`.
    fn zero_page(&mut self, flags: u8, secure: bool) -> Result<()> {
        let hdr = self.hdr;
        let usable = self.usable;
        if secure {
            self.data[hdr..usable].fill(0);
        }
        self.data[hdr] = flags;
        let first = hdr + if flags & PTF_LEAF == 0 { 12 } else { 8 };
        self.data[hdr + 1..hdr + 5].fill(0);
        self.data[hdr + 7] = 0;
        put2(&mut self.data, hdr + 5, usable & 0xffff);
        self.n_free = (usable - first) as i64;
        self.decode_flags(flags)?;
        self.cell_offset = first;
        self.ovfl.clear();
        self.n_cell = 0;
        Ok(())
    }

    /// `defragmentPage`.
    fn defragment(&mut self, n_max_frag: i32) -> Result<()> {
        cov!(n_max_frag == 0);
        let hdr = self.hdr;
        let usable = self.usable;
        let cell_offset = self.cell_offset;
        let n_cell = self.n_cell;
        let first = cell_offset + 2 * n_cell;
        let cbrk;
        'fast: {
            if (self.data[hdr + 7] as i32) <= n_max_frag {
                let d = &mut self.data;
                let i_free = get2(d, hdr + 1);
                if i_free > usable - 4 {
                    return Err(corrupt("freeblock past end"));
                }
                if i_free != 0 {
                    let i_free2 = get2(d, i_free);
                    if i_free2 > usable - 4 {
                        return Err(corrupt("freeblock past end"));
                    }
                    if i_free2 == 0 || (d[i_free2] == 0 && d[i_free2 + 1] == 0) {
                        let mut sz2 = 0;
                        let mut sz = get2(d, i_free + 2);
                        let top = get2(d, hdr + 5);
                        if top >= i_free {
                            return Err(corrupt("freeblock before content"));
                        }
                        if i_free2 != 0 {
                            if i_free + sz > i_free2 {
                                return Err(corrupt("freeblock overlap"));
                            }
                            sz2 = get2(d, i_free2 + 2);
                            if i_free2 + sz2 > usable {
                                return Err(corrupt("freeblock past end"));
                            }
                            d.copy_within(i_free + sz..i_free2, i_free + sz + sz2);
                            sz += sz2;
                        } else if i_free + sz > usable {
                            return Err(corrupt("freeblock past end"));
                        }
                        let c = top + sz;
                        if c + (i_free - top) > usable {
                            return Err(corrupt("defragment overflow"));
                        }
                        d.copy_within(top..i_free, c);
                        let mut a = cell_offset;
                        while a < first {
                            let pc = get2(d, a);
                            if pc < i_free {
                                put2(d, a, pc + sz);
                            } else if pc < i_free2 {
                                put2(d, a, pc + sz2);
                            }
                            a += 2;
                        }
                        cbrk = c;
                        break 'fast;
                    }
                }
            }
            let mut c = usable;
            let last = usable - 4;
            let cell_start = get2(&self.data, hdr + 5);
            if n_cell > 0 {
                let sr = self.size_ref();
                let d = &mut self.data;
                let temp = d[..usable].to_vec();
                let ptrs = temp
                    .get(cell_offset..first)
                    .ok_or_else(|| corrupt("cell index past page"))?;
                let mut a = cell_offset;
                for w in ptrs.as_chunks::<2>().0 {
                    let pc = u16::from_be_bytes(*w) as usize;
                    if pc > last {
                        return Err(corrupt("cell offset out of range"));
                    }
                    let cell = &temp[pc..usable];
                    let size = match sr.fast_size(cell) {
                        Some(sz) => sz,
                        None => sr.cell_size_slow(cell)?,
                    };
                    if size + cell_start > c || pc + size > usable {
                        return Err(corrupt("defragment overflow"));
                    }
                    c -= size;
                    put2(d, a, c);
                    a += 2;
                    // The cells go in from the end of the page down, and
                    // everything below the last one is zeroed at the end: a
                    // small cell is copied as the fixed-size block ending
                    // with it (no call), whatever it overwrites below it
                    // still to be written.
                    const W: usize = 32;
                    if size <= W && c + size >= first + W && pc + size >= W {
                        let (dst, src) = (c + size - W, pc + size - W);
                        let block: &[u8; W] = temp[src..src + W].try_into().expect("W bytes");
                        d[dst..dst + W].copy_from_slice(block);
                    } else {
                        d[c..c + size].copy_from_slice(&temp[pc..pc + size]);
                    }
                }
            }
            self.data[hdr + 7] = 0;
            cbrk = c;
        }
        let d = &mut self.data;
        if cbrk < first || d[hdr + 7] as i64 + (cbrk - first) as i64 != self.n_free {
            return Err(corrupt("free space mismatch"));
        }
        put2(d, hdr + 5, cbrk);
        d[hdr + 1] = 0;
        d[hdr + 2] = 0;
        d[first..cbrk].fill(0);
        Ok(())
    }

    /// `pageFindSlot`: `Ok(None)` when no freeblock fits.
    #[inline]
    fn find_slot(&mut self, n_byte: usize) -> Result<Option<usize>> {
        find_slot_in(&mut self.data, self.hdr, self.usable, n_byte)
    }

    /// `allocateSpace`: room for `n_byte` bytes of cell content (the caller
    /// has checked `n_free`).
    fn allocate_space(&mut self, n_byte: usize) -> Result<usize> {
        let hdr = self.hdr;
        let usable = self.usable;
        let gap = self.cell_offset + 2 * self.n_cell;
        let mut top = get2(&self.data, hdr + 5);
        if gap > top {
            if top == 0 && usable == 65536 {
                top = 65536;
            } else {
                return Err(corrupt("cell content start"));
            }
        } else if top > usable {
            return Err(corrupt("cell content start"));
        }
        if (self.data[hdr + 2] != 0 || self.data[hdr + 1] != 0)
            && gap + 2 <= top
            && let Some(pc) = self.find_slot(n_byte)?
        {
            if pc <= gap {
                return Err(corrupt("freeblock overlaps pointers"));
            }
            return Ok(pc);
        }
        if gap + 2 + n_byte > top {
            let max_frag = (self.n_free - (2 + n_byte) as i64).min(4) as i32;
            self.defragment(max_frag)?;
            top = get2_nz(&self.data, hdr + 5);
            if gap + 2 + n_byte > top {
                return Err(corrupt("no room after defragment"));
            }
        }
        top -= n_byte;
        put2(&mut self.data, hdr + 5, top);
        Ok(top)
    }

    /// `freeSpace`.
    #[inline]
    fn free_space(&mut self, i_start: usize, i_size0: usize, secure: bool) -> Result<()> {
        free_space_in(
            &mut self.data,
            self.hdr,
            self.usable,
            i_start,
            i_size0,
            secure,
        )?;
        self.n_free += i_size0 as i64;
        Ok(())
    }

    /// `dropCell`.
    fn drop_cell(&mut self, idx: usize, sz: usize, secure: bool) -> Result<()> {
        let ptr = self.cell_offset + 2 * idx;
        let pc = get2(&self.data, ptr);
        if pc + sz > self.usable {
            return Err(corrupt("cell past page"));
        }
        self.free_space(pc, sz, secure)?;
        self.n_cell -= 1;
        let hdr = self.hdr;
        if self.n_cell == 0 {
            self.data[hdr + 1..hdr + 5].fill(0);
            self.data[hdr + 7] = 0;
            put2(&mut self.data, hdr + 5, self.usable & 0xffff);
            self.n_free = (self.usable - self.hdr - self.child_ptr_size - 8) as i64;
        } else {
            let n = 2 * (self.n_cell - idx);
            self.data.copy_within(ptr + 2..ptr + 2 + n, ptr);
            put2(&mut self.data, hdr + 3, self.n_cell);
            self.n_free += 2;
        }
        Ok(())
    }

    /// `insertCell` (`child` replaces the cell's first four bytes) and
    /// `insertCellFast` (`child == None`).
    fn insert_cell(&mut self, i: usize, cell: &[u8], child: Option<u32>) -> Result<()> {
        let sz = cell.len();
        let overflow = match child {
            Some(_) => !self.ovfl.is_empty() || (sz + 2) as i64 > self.n_free,
            None => (sz + 2) as i64 > self.n_free,
        };
        if overflow {
            let mut c = cell.to_vec();
            if let Some(ch) = child {
                put4(&mut c, 0, ch);
            }
            self.ovfl.push((i, c));
            return Ok(());
        }
        if i > self.n_cell {
            return Err(corrupt("insert index past cells"));
        }
        let idx = self.allocate_space(sz)?;
        self.n_free -= (2 + sz) as i64;
        self.data[idx..idx + sz].copy_from_slice(cell);
        if let Some(ch) = child {
            put4(&mut self.data, idx, ch);
        }
        let ins = self.cell_offset + 2 * i;
        if i < self.n_cell {
            let end = self.cell_offset + 2 * self.n_cell;
            self.data.copy_within(ins..end, ins + 2);
        }
        put2(&mut self.data, ins, idx);
        self.n_cell += 1;
        let h = self.hdr;
        self.data[h + 4] = self.data[h + 4].wrapping_add(1);
        if self.data[h + 4] == 0 {
            self.data[h + 3] = self.data[h + 3].wrapping_add(1);
        }
        Ok(())
    }
}

/// The pages modified by one b-tree operation, keyed by page number. Each
/// page's buffer is taken out of the pager's overlay while it is here and
/// handed back by [`Store::flush`].
pub(crate) struct Store {
    pages: Vec<MemPage>,
    usable: usize,
    secure: bool,
    /// Page-sized buffers for the page copies a balance makes when it
    /// rebuilds a page (`pTmpSpace`), reused.
    bufs: Vec<Vec<u8>>,
    /// The arrays of a balance's [`CellArray`], reused.
    cell_bufs: CellBufs,
    /// Emptied [`MemPage::ovfl`] arrays, for the next pages loaded.
    ovfl_pool: Vec<OvflCells>,
}

/// [`MemPage::ovfl`].
type OvflCells = Vec<(usize, Vec<u8>)>;

/// The allocations of a [`CellArray`] (kept empty between balances).
#[derive(Default)]
pub(crate) struct CellBufs {
    /// The divider cells taken out of the parent (`apDiv[]`).
    div: [Vec<u8>; NB - 1],
    aux: Vec<u8>,
    cells: Vec<u32>,
    sz: Vec<core::cell::Cell<u16>>,
    /// The divider cell a balance builds for the parent.
    divider: Vec<u8>,
}

/// The free space of `p` to record with the page once it is back in the
/// pager (see [`WritePager::edit_page`]): its `nFree` when settled, else -1.
#[inline]
fn hint_of(p: &MemPage) -> i64 {
    if !p.ovfl.is_empty() || p.n_free < 0 {
        return -1;
    }
    p.n_free
}

/// `btreeInitPage` of `p`, with its free space taken from `hint` (the
/// value recorded with the page, -1 when unknown) when known.
#[inline]
fn init_with_hint(p: &mut MemPage, hint: i64) -> Result<()> {
    if hint >= 0 {
        p.init_known_free(hint)
    } else {
        p.init()
    }
}

/// Allocations of a b-tree write kept between calls by a cursor (the
/// pages array of a [`Store`], the new cell, the write path), so a steady
/// stream of inserts or deletes allocates nothing.
#[derive(Default)]
pub(crate) struct WriteScratch {
    pages: Vec<MemPage>,
    cell: Vec<u8>,
    /// [`Store::bufs`].
    bufs: Vec<Vec<u8>>,
    /// [`Store::cell_bufs`].
    cell_bufs: CellBufs,
    /// [`Store::ovfl_pool`].
    ovfl_pool: Vec<OvflCells>,
    /// The cursor's write path (`apPage[]` / `aiIdx[]`), filled by the
    /// cursor before each write.
    pub(crate) path: Path,
    /// The image of the page a write left the cursor on, when the write
    /// changed only that page (an insert or delete done in place on its
    /// leaf): the cursor keeps it, and the rest of its path, without
    /// fetching anything again. Taken by the cursor after each write.
    pub(crate) page: Option<Rc<Vec<u8>>>,
    /// Whether the writing cursor's pages were current before its write
    /// (kept here by the cursor across the write).
    pub(crate) current: bool,
}

impl Store {
    /// A store reusing `pages`' allocation (empty).
    fn with_pages<P: BtPager>(wp: &P, mut pages: Vec<MemPage>) -> Store {
        pages.clear();
        Store {
            pages,
            usable: wp.usable_size(),
            secure: wp.secure_delete(),
            bufs: Vec::new(),
            cell_bufs: CellBufs::default(),
            ovfl_pool: Vec::new(),
        }
    }

    /// A store reusing the allocations of `scratch`.
    fn from_scratch<P: BtPager>(wp: &P, scratch: &mut WriteScratch) -> Store {
        let mut st = Store::with_pages(wp, core::mem::take(&mut scratch.pages));
        st.bufs = core::mem::take(&mut scratch.bufs);
        st.cell_bufs = core::mem::take(&mut scratch.cell_bufs);
        st.ovfl_pool = core::mem::take(&mut scratch.ovfl_pool);
        st
    }

    /// A new store page (see [`MemPage::new_raw`]), its overflow-cell
    /// array taken from the pool.
    #[inline]
    fn mem_page(&mut self, pgno: u32, data: Vec<u8>) -> MemPage {
        let mut p = MemPage::new_raw(pgno, data, self.usable);
        if let Some(v) = self.ovfl_pool.pop() {
            p.ovfl = v;
        }
        p
    }

    /// Keep the overflow-cell array of page `p`, leaving the store, for
    /// the next page loaded.
    #[inline]
    fn recycle_ovfl(pool: &mut Vec<OvflCells>, p: &mut MemPage) {
        if p.ovfl.capacity() != 0 && pool.len() < 8 {
            let mut v = core::mem::take(&mut p.ovfl);
            v.clear();
            pool.push(v);
        }
    }

    /// Flush the pages and give the allocations back to `scratch`; `ok`
    /// says whether the write succeeded (only then is the free space of
    /// its pages remembered).
    fn finish<P: BtPager>(
        mut self,
        wp: &mut P,
        scratch: &mut WriteScratch,
        ok: bool,
    ) -> Result<()> {
        // The free space of the pages written, recorded once they are back.
        let mut hints = [(0u32, -1i64); 8];
        if ok {
            for (h, p) in hints
                .iter_mut()
                .zip(self.pages.iter().filter(|p| p.shared.is_none()))
            {
                *h = (p.pgno, hint_of(p));
            }
        }
        let f = self.flush(wp);
        if f.is_ok() {
            for (pgno, n_free) in hints {
                if n_free >= 0 {
                    wp.set_free_hint(pgno, n_free);
                }
            }
        }
        scratch.pages = self.pages;
        scratch.bufs = self.bufs;
        scratch.bufs.truncate(NB + 1);
        scratch.cell_bufs = self.cell_bufs;
        scratch.ovfl_pool = self.ovfl_pool;
        f
    }

    fn find(&self, pgno: u32) -> Option<usize> {
        self.pages.iter().position(|p| p.pgno == pgno)
    }

    /// The store index of page `pgno`, loading (and initializing) it first.
    fn load<P: BtPager>(&mut self, wp: &mut P, pgno: u32) -> Result<usize> {
        if let Some(i) = self.find(pgno) {
            if self.pages[i].shared.is_some() {
                self.make_writable(wp, i)?;
            }
            return Ok(i);
        }
        if pgno < 1 || pgno > wp.page_count() {
            return Err(corrupt("page number out of range"));
        }
        let slot = wp.edit_page(pgno)?;
        let hint = core::mem::replace(&mut slot.n_free, -1);
        let data = core::mem::take(buf_mut(&mut slot.buf));
        let mut p = self.mem_page(pgno, data);
        if let Err(e) = init_with_hint(&mut p, hint) {
            *wp.page_mut(pgno)? = p.data;
            return Err(e);
        }
        self.pages.push(p);
        Ok(self.pages.len() - 1)
    }

    /// [`load`](Self::load) without making the page writable: the pager's
    /// image of it, shared (see [`MemPage::shared`]), taken from the pager
    /// only if made writable later.
    fn load_shared<P: BtPager>(&mut self, wp: &mut P, pgno: u32) -> Result<usize> {
        if let Some(i) = self.find(pgno) {
            return Ok(i);
        }
        if pgno < 1 || pgno > wp.page_count() {
            return Err(corrupt("page number out of range"));
        }
        let rc = wp.page_rc(pgno)?;
        let mut p = self.mem_page(pgno, Vec::new());
        if !p.init_shared(&rc, wp.free_hint(pgno))? {
            // The empty-page fix-up: on a private copy, as `init` does it.
            let mut copy = MemPage::new_raw(pgno, rc.as_ref().clone(), self.usable);
            copy.init()?;
            p.n_free = copy.n_free;
            p.shared = Some(Rc::new(copy.data));
        } else {
            p.shared = Some(rc);
        }
        self.pages.push(p);
        Ok(self.pages.len() - 1)
    }

    /// `sqlite3PagerWrite` of [`shared`](MemPage::shared) store page `i`:
    /// take its image from the pager to edit (copied only when something
    /// else still shares it).
    fn make_writable<P: BtPager>(&mut self, wp: &mut P, i: usize) -> Result<()> {
        let p = &mut self.pages[i];
        p.shared = None;
        p.data = core::mem::take(wp.page_mut(p.pgno)?);
        Ok(())
    }

    /// A freshly allocated page, zeroed as a b-tree page of type `flags`.
    fn new_page<P: BtPager>(&mut self, wp: &mut P, pgno: u32, flags: u8) -> Result<usize> {
        let i = self.new_raw(wp, pgno)?;
        let secure = self.secure;
        self.pages[i].zero_page(flags, secure)?;
        Ok(i)
    }

    /// A freshly allocated page with its current (uninitialized) content.
    fn new_raw<P: BtPager>(&mut self, wp: &mut P, pgno: u32) -> Result<usize> {
        if self.find(pgno).is_some() {
            return Err(corrupt("allocated page in use"));
        }
        let data = core::mem::take(wp.page_mut(pgno)?);
        let p = self.mem_page(pgno, data);
        self.pages.push(p);
        Ok(self.pages.len() - 1)
    }

    /// `freePage`: hand page `pgno` back to the pager and onto the freelist.
    fn free<P: BtPager>(&mut self, wp: &mut P, pgno: u32) -> Result<()> {
        wp.set_free_hint(pgno, -1);
        if let Some(i) = self.find(pgno) {
            cov!();
            let mut p = self.pages.swap_remove(i);
            Self::recycle_ovfl(&mut self.ovfl_pool, &mut p);
            if p.shared.is_none() {
                *wp.page_mut(p.pgno)? = p.data;
            }
        }
        wp.free_page(pgno)
    }

    /// Return every page to the pager.
    pub(crate) fn flush<P: BtPager>(&mut self, wp: &mut P) -> Result<()> {
        let mut first = Ok(());
        for mut p in self.pages.drain(..) {
            Self::recycle_ovfl(&mut self.ovfl_pool, &mut p);
            let r = if p.shared.is_some() {
                Ok(())
            } else {
                wp.put_back_page(p.pgno, p.data)
            };
            if let Err(e) = r
                && first.is_ok()
            {
                first = Err(e);
            }
        }
        first
    }
}

/// `fillInCell`: build the cell for `payload` (and `rowid`, on a table
/// b-tree) in the format of `fmt`'s page, writing any overflow pages.
pub(crate) fn fill_in_cell<P: BtPager>(
    wp: &mut P,
    fmt: &CellFmt,
    rowid: Option<i64>,
    payload: &[u8],
    out: &mut Vec<u8>,
) -> Result<()> {
    out.clear();
    out.resize(fmt.child_ptr_size, 0);
    let mut vb = [0u8; varint::MAX_LEN];
    let n_payload = payload.len();
    let n = varint::encode(n_payload as u64, &mut vb);
    out.extend_from_slice(&vb[..n]);
    if fmt.int_key {
        let n = varint::encode_i64(rowid.unwrap_or(0), &mut vb);
        out.extend_from_slice(&vb[..n]);
    }
    let n_header = out.len();
    if n_payload <= fmt.max_local {
        out.extend_from_slice(payload);
        if out.len() < 4 {
            out.resize(4, 0);
        }
        return Ok(());
    }
    let mn = fmt.min_local;
    let mut local = mn + (n_payload - mn) % (fmt.usable - 4);
    if local > fmt.max_local {
        local = mn;
    }
    out.extend_from_slice(&payload[..local]);
    out.extend_from_slice(&[0u8; 4]);
    let mut rest = &payload[local..];
    // Where the next overflow page number goes: the cell, or a page.
    let mut prior: Option<u32> = None;
    let mut pgno_ovfl = 0u32;
    let auto_vacuum = wp.auto_vacuum() != crate::pager::AutoVacuum::None;
    let cap = fmt.usable - 4;
    while !rest.is_empty() {
        let mut nearby = pgno_ovfl;
        if auto_vacuum {
            loop {
                nearby += 1;
                if !crate::btree::ptrmap::is_ptrmap_page(fmt.usable as u32, nearby)
                    && nearby != pending_byte_page(wp)
                {
                    break;
                }
            }
        }
        let pg = wp.allocate_page_near(nearby)?;
        cov!(prior.is_some() as u32 | (auto_vacuum as u32) << 1);
        match prior {
            None => put4(out, n_header + local, pg),
            Some(p) => put4(wp.page_mut(p)?, 0, pg),
        }
        let take = rest.len().min(cap);
        let d = wp.page_mut(pg)?;
        put4(d, 0, 0);
        d[4..4 + take].copy_from_slice(&rest[..take]);
        rest = &rest[take..];
        prior = Some(pg);
        pgno_ovfl = pg;
    }
    Ok(())
}

/// `PENDING_BYTE_PAGE`.
fn pending_byte_page<P: BtPager>(wp: &P) -> u32 {
    let page_size = wp.usable_size() + wp.header().reserved_space as usize;
    (0x4000_0000u64 / page_size as u64) as u32 + 1
}

/// `clearCellOverflow`: free the overflow chain of a cell.
fn clear_cell_overflow<P: BtPager>(
    wp: &mut P,
    info: &CellInfo,
    cell: &[u8],
    usable: usize,
) -> Result<()> {
    match cell_overflow(info, cell, usable)? {
        Some((first, n)) => free_overflow_chain(wp, first, n),
        None => Ok(()),
    }
}

/// The overflow chain of a cell: its first page and how many pages it has
/// (`None`: all of the payload is local).
#[inline]
fn cell_overflow(info: &CellInfo, cell: &[u8], usable: usize) -> Result<Option<(u32, usize)>> {
    if info.n_local == info.n_payload {
        return Ok(None);
    }
    if info.n_size < 4 || info.n_size > cell.len() {
        return Err(corrupt("cell past page"));
    }
    let first = get4(cell, info.n_size - 4);
    let n_ovfl = (info.n_payload - info.n_local).div_ceil(usable - 4);
    Ok(Some((first, n_ovfl)))
}

/// The page-freeing half of `clearCellOverflow`: free the `n_ovfl` pages of
/// the overflow chain starting at `ovfl`.
fn free_overflow_chain<P: BtPager>(wp: &mut P, mut ovfl: u32, mut n_ovfl: usize) -> Result<()> {
    cov!(n_ovfl.min(4));
    while n_ovfl > 0 {
        n_ovfl -= 1;
        if ovfl < 2 || ovfl > wp.page_count() {
            return Err(corrupt("overflow page out of range"));
        }
        let next = if n_ovfl > 0 {
            wp.with_page(ovfl, |d| d.get(..4).map(|b| get4(b, 0)))?
                .ok_or_else(|| corrupt("short overflow page"))?
        } else {
            0
        };
        wp.free_page(ovfl)?;
        ovfl = next;
    }
    Ok(())
}

/// The buffer index of the aux area of a [`CellArray`] (divider and
/// overflow cells); the sibling snapshots are buffers `0..NB`.
const AUX: u32 = NB as u32;

/// A cell of a [`CellArray`] (`apCell[i]`): its buffer index in the top
/// byte, its offset in that buffer below.
#[inline(always)]
fn cell_ref(src: u32, off: usize) -> u32 {
    (src << 24) | off as u32
}

/// The offset part of a [`cell_ref`].
const REF_OFF: u32 = (1 << 24) - 1;

/// `CellArray`: the cells being balanced. Page cells are read in place from
/// the sibling pages (`apOld[]`), whose buffers the array holds until each
/// page's turn to be rewritten; divider and overflow cells live in the aux
/// buffer.
struct CellArray {
    /// The buffers of the sibling pages (`0..NB`), then the aux area. A
    /// sibling's slot is empty while its image is [`ro`](Self::ro), and
    /// once the page has been taken back to be rewritten.
    bufs: [Vec<u8>; NB + 1],
    /// The image of a sibling only read so far (the pager's, shared).
    ro: [Option<Rc<Vec<u8>>>; NB + 1],
    /// `apCell[]`, as [`cell_ref`]s.
    cells: Vec<u32>,
    /// `szCell[]`: 0 while a page cell's size has not been computed yet
    /// (`cachedCellSize` computes it on first use: most cells of a balance
    /// never need it).
    sz: Vec<core::cell::Cell<u16>>,
    /// `pRef`: the format the page cells are measured in.
    pref: SizeRef,
    /// [`CellBufs::divider`].
    divider: Vec<u8>,
}

impl CellArray {
    /// The bytes of buffer `k` (`0..=NB`).
    #[inline(always)]
    fn buf(&self, k: usize) -> &[u8] {
        match &self.ro[k] {
            Some(r) => r,
            None => &self.bufs[k],
        }
    }

    /// `cachedCellSize` (`None`: a malformed cell).
    #[inline(always)]
    fn size(&self, i: usize) -> Option<usize> {
        let v = self.sz.get(i)?.get();
        if v != 0 {
            return Some(v as usize);
        }
        self.compute_size(i)
    }

    /// [`size`](Self::size) as a `Result`.
    #[inline(always)]
    fn size_r(&self, i: usize) -> Result<usize> {
        self.size(i).ok_or_else(bad_cell)
    }

    /// `computeCellSize`: measure page cell `i` and cache the result (the
    /// common one-byte-size case inline, the rest in
    /// [`compute_size_slow`](Self::compute_size_slow)).
    #[inline(always)]
    fn compute_size(&self, i: usize) -> Option<usize> {
        let r = *self.cells.get(i)?;
        self.compute_size_in(i, self.buf((r >> 24) as usize & NB))
    }

    /// [`size`](Self::size) once the rewrite of the pages has begun: every
    /// image is then in [`bufs`](Self::bufs).
    #[inline(always)]
    fn size_w(&self, i: usize) -> Option<usize> {
        let v = self.sz.get(i)?.get();
        if v != 0 {
            return Some(v as usize);
        }
        let r = *self.cells.get(i)?;
        self.compute_size_in(i, &self.bufs[(r >> 24) as usize & NB])
    }

    /// [`cell_sized`](Self::cell_sized) once the rewrite of the pages has
    /// begun (see [`size_w`](Self::size_w)).
    #[inline(always)]
    fn cell_sized_w(&self, i: usize, sz: usize) -> Option<&[u8]> {
        let r = *self.cells.get(i)?;
        let off = (r & REF_OFF) as usize;
        self.bufs[(r >> 24) as usize & NB].get(off..off + sz)
    }

    /// [`size`](Self::size) of a cell of the page whose image, out of the
    /// array, is `buf` (the page being rewritten).
    #[inline(always)]
    fn size_in(&self, i: usize, buf: &[u8]) -> Option<usize> {
        let v = self.sz.get(i)?.get();
        if v != 0 {
            return Some(v as usize);
        }
        self.compute_size_in(i, buf)
    }

    /// [`compute_size`](Self::compute_size) of cell `i`, which lives in
    /// `buf`.
    #[inline(always)]
    fn compute_size_in(&self, i: usize, buf: &[u8]) -> Option<usize> {
        let r = *self.cells.get(i)?;
        let pc = (r & REF_OFF) as usize;
        let sz = buf
            .get(pc..self.pref.usable)
            .and_then(|c| self.pref.fast_size(c))
            .filter(|&sz| pc + sz <= self.pref.usable);
        match sz {
            Some(sz) => {
                self.sz[i].set(sz as u16);
                Some(sz)
            }
            None => self.compute_size_slow(i, buf),
        }
    }

    /// [`compute_size`](Self::compute_size) past its common case.
    #[inline(never)]
    fn compute_size_slow(&self, i: usize, buf: &[u8]) -> Option<usize> {
        let r = *self.cells.get(i)?;
        let usable = self.pref.usable;
        let pc = (r & REF_OFF) as usize;
        let c = buf.get(pc..usable)?;
        let sz = self.pref.cell_size_slow(c).ok()?;
        if pc + sz > usable {
            return None;
        }
        self.sz[i].set(sz as u16);
        Some(sz)
    }

    /// The bytes of cell `i`, whose size `sz` is already known.
    #[inline(always)]
    fn cell_sized(&self, i: usize, sz: usize) -> Option<&[u8]> {
        let r = *self.cells.get(i)?;
        let off = (r & REF_OFF) as usize;
        self.buf((r >> 24) as usize & NB).get(off..off + sz)
    }

    /// The bytes of cell `i` from its start to the end of its buffer.
    #[inline]
    fn cell_tail(&self, i: usize) -> Option<&[u8]> {
        let r = *self.cells.get(i)?;
        self.buf((r >> 24) as usize & NB)
            .get((r & REF_OFF) as usize..)
    }

    #[inline]
    fn cell(&self, i: usize) -> Result<&[u8]> {
        let sz = self.size_r(i)?;
        self.cell_sized(i, sz).ok_or_else(bad_cell)
    }
}

/// The error of a malformed cell met while balancing.
#[cold]
#[cfg_attr(feature = "fuzzcov", track_caller)]
fn bad_cell() -> Error {
    corrupt("cell past page")
}

/// `pageFreeArray`: free the cells `[i_first, i_first + n)` that live on
/// page `pg` (whose cells are buffer `own` of `b`, now `pg`'s own). Returns
/// how many.
fn page_free_array(
    pg: &mut MemPage,
    own: Option<u32>,
    i_first: usize,
    n: usize,
    b: &CellArray,
    secure: bool,
) -> Result<usize> {
    let Some(own) = own else {
        return Ok(0);
    };
    let usable = pg.usable;
    let start = pg.hdr + 8 + pg.child_ptr_size;
    // `SQLITE_WITHIN(pCell, pStart, pEnd)` on the cell reference: the
    // buffer index and the offset range checked in one comparison.
    let lo = cell_ref(own, start);
    let span = (usable - start) as u32;
    let mut n_ret = 0;
    let mut a_ofst = [0usize; 10];
    let mut a_after = [0usize; 10];
    let mut n_free = 0usize;
    let refs = b.cells.get(i_first..i_first + n).ok_or_else(bad_cell)?;
    for (k, &r) in refs.iter().enumerate() {
        if r.wrapping_sub(lo) < span {
            let sz = b.size_in(i_first + k, &pg.data).ok_or_else(bad_cell)?;
            let i_ofst = (r & 0xffff) as usize;
            let i_after = i_ofst + sz;
            let mut j = 0;
            while j < n_free {
                if a_ofst[j] == i_after {
                    a_ofst[j] = i_ofst;
                    break;
                } else if a_after[j] == i_ofst {
                    a_after[j] = i_after;
                    break;
                }
                j += 1;
            }
            if j >= n_free {
                if n_free >= a_ofst.len() {
                    for j in 0..n_free {
                        let _ = pg.free_space(a_ofst[j], a_after[j] - a_ofst[j], secure);
                    }
                    n_free = 0;
                }
                a_ofst[n_free] = i_ofst;
                a_after[n_free] = i_after;
                if i_after > usable {
                    return Ok(0);
                }
                n_free += 1;
            }
            n_ret += 1;
        }
    }
    for j in 0..n_free {
        let _ = pg.free_space(a_ofst[j], a_after[j] - a_ofst[j], secure);
    }
    Ok(n_ret)
}

/// `pageInsertArray`: add cells `[i_first, i_first + n)` to `pg`, writing
/// their pointers from `cellptr`. Returns `false` when they do not fit.
fn page_insert_array(
    pg: &mut MemPage,
    p_begin: usize,
    p_data: &mut usize,
    mut cellptr: usize,
    i_first: usize,
    n: isize,
    b: &CellArray,
) -> bool {
    if n <= 0 {
        return true;
    }
    let usable = pg.usable;
    let hdr = pg.hdr;
    for i in i_first..i_first + n as usize {
        let Some(sz) = b.size_w(i) else {
            return false;
        };
        let Some(src) = b.cell_sized_w(i, sz) else {
            return false;
        };
        let slot = if pg.data[hdr + 1] == 0 && pg.data[hdr + 2] == 0 {
            None
        } else {
            find_slot_in(&mut pg.data, hdr, usable, sz).unwrap_or(None)
        };
        let slot = match slot {
            Some(s) => s,
            None => {
                if *p_data < p_begin + sz {
                    return false;
                }
                *p_data -= sz;
                *p_data
            }
        };
        if cellptr + 2 > usable || slot + sz > usable {
            return false;
        }
        let d = &mut pg.data[..];
        d[slot..slot + sz].copy_from_slice(src);
        put2(d, cellptr, slot);
        cellptr += 2;
    }
    true
}

/// `rebuildPage`: replace the content of `pg` with cells
/// `[i_first, i_first + n_cell)`.
fn rebuild_page(
    pg: &mut MemPage,
    b: &CellArray,
    i_first: usize,
    n_cell: usize,
    secure: bool,
) -> Result<()> {
    let hdr = pg.hdr;
    let mut p_data = pg.usable;
    let mut cellptr = pg.cell_offset;
    let d = &mut pg.data[..];
    for i in i_first..i_first + n_cell {
        let sz = b.size_w(i).ok_or_else(bad_cell)?;
        if sz + cellptr + 2 > p_data {
            return Err(corrupt("rebuild overflow"));
        }
        p_data -= sz;
        put2(d, cellptr, p_data);
        cellptr += 2;
        d[p_data..p_data + sz].copy_from_slice(b.cell_sized_w(i, sz).ok_or_else(bad_cell)?);
    }
    pg.n_cell = n_cell;
    pg.ovfl.clear();
    put2(&mut pg.data, hdr + 1, 0);
    put2(&mut pg.data, hdr + 3, n_cell);
    put2(&mut pg.data, hdr + 5, p_data);
    pg.data[hdr + 7] = 0;
    if secure {
        pg.data[cellptr..p_data].fill(0);
    }
    Ok(())
}

/// `editPage`: make `pg`, which holds cells `[i_old, …)` of `b` (its cells
/// are buffer `own` of `b`, taken out of it), hold the `n_new` cells
/// starting at `i_new` instead. `Ok(false)`: the edit did not work out and
/// the page must be rebuilt (`rebuildPage`, which needs the page's own
/// cells back in `b`).
#[inline(always)]
fn edit_page(
    pg: &mut MemPage,
    own: Option<u32>,
    i_old: usize,
    i_new: usize,
    n_new: usize,
    b: &CellArray,
    secure: bool,
) -> Result<bool> {
    let hdr = pg.hdr;
    let p_begin = pg.cell_offset + n_new * 2;
    let mut n_cell = pg.n_cell as isize;
    let i_old_end = i_old + pg.n_cell + pg.ovfl.len();
    let i_new_end = i_new + n_new;
    let ok = 'edit: {
        if i_old < i_new {
            let n_shift = page_free_array(pg, own, i_old, i_new - i_old, b, secure)? as isize;
            if n_shift > n_cell {
                return Err(corrupt("edit page shift"));
            }
            n_cell -= n_shift;
            let co = pg.cell_offset;
            let from = co + 2 * n_shift as usize;
            pg.data.copy_within(from..from + 2 * n_cell as usize, co);
        }
        if i_new_end < i_old_end {
            let n_tail = page_free_array(pg, own, i_new_end, i_old_end - i_new_end, b, secure)?;
            n_cell -= n_tail as isize;
        }
        if n_cell < 0 {
            break 'edit false;
        }
        let mut p_data = get2_nz(&pg.data, hdr + 5);
        if p_data < p_begin || p_data > pg.data.len() {
            break 'edit false;
        }
        if i_new < i_old {
            let n_add = n_new.min(i_old - i_new);
            let co = pg.cell_offset;
            let len = 2 * n_cell as usize;
            if co + 2 * n_add + len > pg.usable {
                break 'edit false;
            }
            pg.data.copy_within(co..co + len, co + 2 * n_add);
            if !page_insert_array(pg, p_begin, &mut p_data, co, i_new, n_add as isize, b) {
                break 'edit false;
            }
            n_cell += n_add as isize;
        }
        for k in 0..pg.ovfl.len() {
            let ai = pg.ovfl[k].0;
            let i_cell = (i_old + ai) as isize - i_new as isize;
            if i_cell >= 0 && i_cell < n_new as isize {
                let ptr = pg.cell_offset + 2 * i_cell as usize;
                if n_cell > i_cell {
                    let len = 2 * (n_cell - i_cell) as usize;
                    if ptr + 2 + len > pg.usable {
                        break 'edit false;
                    }
                    pg.data.copy_within(ptr..ptr + len, ptr + 2);
                }
                n_cell += 1;
                if !page_insert_array(pg, p_begin, &mut p_data, ptr, i_cell as usize + i_new, 1, b)
                {
                    break 'edit false;
                }
            }
        }
        let ptr = pg.cell_offset + 2 * n_cell as usize;
        if !page_insert_array(
            pg,
            p_begin,
            &mut p_data,
            ptr,
            i_new + n_cell as usize,
            n_new as isize - n_cell,
            b,
        ) {
            break 'edit false;
        }
        pg.n_cell = n_new;
        pg.ovfl.clear();
        put2(&mut pg.data, hdr + 3, n_new);
        put2(&mut pg.data, hdr + 5, p_data & 0xffff);
        true
    };
    if ok {
        return Ok(true);
    }
    if n_new < 1 {
        return Err(corrupt("edit page"));
    }
    Ok(false)
}

/// `copyNodeContent`: copy the b-tree node on store page `from` to `to`.
fn copy_node_content(st: &mut Store, from: usize, to: usize) -> Result<()> {
    let usable = st.usable;
    if from == to {
        return Err(corrupt("copy node"));
    }
    let (f, t) = if from < to {
        let (a, b) = st.pages.split_at_mut(to);
        (&a[from], &mut b[0])
    } else {
        let (a, b) = st.pages.split_at_mut(from);
        (&b[0], &mut a[to])
    };
    let (src, from_hdr, len) = (&f.data, f.hdr, f.cell_offset + 2 * f.n_cell);
    let to_hdr = if t.pgno == 1 { 100 } else { 0 };
    let i_data = get2_nz(src, from_hdr + 5);
    if i_data > usable || from_hdr + len > src.len() || to_hdr + len > t.data.len() {
        return Err(corrupt("copy node"));
    }
    t.data[i_data..usable].copy_from_slice(&src[i_data..usable]);
    t.data[to_hdr..to_hdr + len].copy_from_slice(&src[from_hdr..from_hdr + len]);
    t.hdr = to_hdr;
    t.init()
}

/// `balance_deeper`: move the overfull root's content into a new child,
/// returning the child's page number.
fn balance_deeper<P: BtPager>(st: &mut Store, wp: &mut P, root: usize) -> Result<u32> {
    let root_pgno = st.pages[root].pgno;
    cov!(st.pages[root].data[st.pages[root].hdr]);
    let child_pgno = wp.allocate_page_near(root_pgno)?;
    let child = st.new_raw(wp, child_pgno)?;
    copy_node_content(st, root, child)?;
    let ovfl = core::mem::take(&mut st.pages[root].ovfl);
    st.pages[child].ovfl = ovfl;
    let flags = st.pages[child].data[0] & !PTF_LEAF;
    let secure = st.secure;
    let r = &mut st.pages[root];
    r.zero_page(flags, secure)?;
    let h = r.hdr;
    put4(&mut r.data, h + 8, child_pgno);
    Ok(child_pgno)
}

/// `balance_quick`: an overflow cell appended past the end of the right-most
/// leaf of a table b-tree goes onto a brand-new right sibling.
fn balance_quick<P: BtPager>(st: &mut Store, wp: &mut P, parent: usize, page: usize) -> Result<()> {
    if st.pages[page].n_cell == 0 {
        return Err(corrupt("balance_quick on empty page"));
    }
    cov!();
    let pgno_new = wp.allocate_page_near(0)?;
    let new = st.new_page(wp, pgno_new, PTF_INTKEY | PTF_LEAFDATA | PTF_LEAF)?;
    let cell = core::mem::take(&mut st.pages[page].ovfl[0].1);
    let sz = st.pages[page].cell_size(&cell)?;
    if sz > cell.len() {
        return Err(corrupt("short cell"));
    }
    let mut cells = core::mem::take(&mut st.cell_bufs.cells);
    let mut szs = core::mem::take(&mut st.cell_bufs.sz);
    cells.clear();
    szs.clear();
    cells.push(cell_ref(AUX, 0));
    szs.push(core::cell::Cell::new(sz as u16));
    let b = CellArray {
        bufs: [Vec::new(), Vec::new(), Vec::new(), cell],
        ro: Default::default(),
        cells,
        sz: szs,
        pref: st.pages[page].size_ref(),
        divider: Vec::new(),
    };
    let secure = st.secure;
    let usable = st.usable;
    {
        let pn = &mut st.pages[new];
        rebuild_page(pn, &b, 0, 1, secure)?;
        pn.n_free = (usable - pn.cell_offset - 2 - sz) as i64;
    }
    st.cell_bufs.cells = b.cells;
    st.cell_bufs.sz = b.sz;
    // The divider: the old leaf's page number and its largest rowid.
    let mut space = [0u8; 13];
    let (div_len, page_pgno) = {
        let p = &st.pages[page];
        let pc = p.find_cell(p.n_cell - 1)?;
        let c = &p.data[pc..p.usable];
        let skip = varint_len(c)?;
        let klen = varint_len(c.get(skip..).ok_or_else(|| corrupt("short cell"))?)?;
        space[4..4 + klen].copy_from_slice(&c[skip..skip + klen]);
        (4 + klen, p.pgno)
    };
    st.pages[page].ovfl.clear();
    let pp = &mut st.pages[parent];
    let n = pp.n_cell;
    pp.insert_cell(n, &space[..div_len], Some(page_pgno))?;
    let h = pp.hdr;
    put4(&mut pp.data, h + 8, pgno_new);
    Ok(())
}

/// `balance_nonroot`: redistribute the cells of child `i_parent_idx` of the
/// store page `parent` and up to two siblings.
fn balance_nonroot<P: BtPager>(
    st: &mut Store,
    wp: &mut P,
    parent: usize,
    i_parent_idx: usize,
    is_root: bool,
    bulk: bool,
    path: &[(u32, usize)],
) -> Result<()> {
    let usable = st.usable;
    let secure = st.secure;
    let b_bulk = usize::from(bulk);
    let (n_old, nx_div, p_right) = {
        let pp = &st.pages[parent];
        let mut i = pp.ovfl.len() + pp.n_cell;
        let nx_div;
        if i < 2 {
            nx_div = 0;
        } else {
            nx_div = if i_parent_idx == 0 {
                0
            } else if i_parent_idx == i {
                i - 2 + b_bulk
            } else {
                i_parent_idx - 1
            };
            i = 2 - b_bulk;
        }
        let ci = (i + nx_div)
            .checked_sub(pp.ovfl.len())
            .ok_or_else(|| corrupt("balance window"))?;
        let p_right = if ci == pp.n_cell {
            pp.hdr + 8
        } else {
            pp.find_cell(ci)?
        };
        (i + 1, nx_div, p_right)
    };
    let mut pgno = get4(&st.pages[parent].data, p_right);
    let parent_pgno = st.pages[parent].pgno;

    // Load the siblings right to left, dropping the dividers between them.
    let mut ap_old_pgno = [0u32; NB];
    let mut div = core::mem::take(&mut st.cell_bufs.div);
    let mut i = n_old - 1;
    loop {
        if pgno == parent_pgno
            || ap_old_pgno[i + 1..n_old].contains(&pgno)
            || (path.iter().any(|e| e.0 == pgno) && i + nx_div != i_parent_idx)
        {
            return Err(corrupt("page referenced twice"));
        }
        st.load_shared(wp, pgno)?;
        ap_old_pgno[i] = pgno;
        if i == 0 {
            break;
        }
        i -= 1;
        let pp = &mut st.pages[parent];
        if !pp.ovfl.is_empty() && i + nx_div == pp.ovfl[0].0 {
            let cell = pp.ovfl.remove(0).1;
            pgno = get4(&cell, 0);
            let sz = pp.cell_size(&cell)?;
            div[i].clear();
            div[i].extend_from_slice(&cell[..sz.min(cell.len())]);
            pp.ovfl.clear();
        } else {
            let ci = i + nx_div - pp.ovfl.len();
            let pc = pp.find_cell(ci)?;
            pgno = get4(&pp.data, pc);
            let sz = pp.cell_size_at(pc)?;
            div[i].clear();
            div[i].extend_from_slice(&pp.data[pc..pc + sz]);
            pp.drop_cell(ci, sz, secure)?;
        }
    }
    let mut ap_old_ix = [0usize; NB];
    for (k, &p) in ap_old_pgno[..n_old].iter().enumerate() {
        ap_old_ix[k] = st.find(p).ok_or_else(|| corrupt("sibling lost"))?;
    }
    let ap_old = &ap_old_ix[..n_old];

    let (leaf_correction, leaf_data, page_flags) = {
        let p0 = &st.pages[ap_old[0]];
        let flags = *p0.image().first().ok_or_else(bad_cell)?;
        (if p0.leaf { 4 } else { 0 }, p0.int_key_leaf, flags)
    };
    let CellBufs {
        div: _,
        aux,
        mut cells,
        mut sz,
        divider,
    } = core::mem::take(&mut st.cell_bufs);
    cells.clear();
    sz.clear();
    let mut b = CellArray {
        bufs: [Vec::new(), Vec::new(), Vec::new(), aux],
        ro: Default::default(),
        cells,
        sz,
        pref: st.pages[ap_old[0]].size_ref(),
        divider,
    };
    let r = balance_nonroot_cells(
        st,
        wp,
        &mut b,
        &div,
        BalanceArgs {
            parent,
            ap_old,
            nx_div,
            p_right,
            pgno,
            is_root,
            bulk,
            leaf_correction,
            leaf_data,
            page_flags,
        },
    );
    // A sibling whose buffer is still in the cell array (an error, or a
    // page the balance frees) gets it back.
    for (i, &ix) in ap_old.iter().enumerate() {
        let p = &mut st.pages[ix];
        if p.shared.is_none() && p.data.is_empty() {
            p.data = core::mem::take(&mut b.bufs[i]);
        }
    }
    let (to_free, n_free_pg) = r?;
    for &pg in &to_free[..n_free_pg] {
        st.free(wp, pg)?;
    }
    let CellArray {
        bufs: [s0, s1, s2, aux],
        cells,
        sz,
        divider,
        ..
    } = b;
    for tmp in [s0, s1, s2] {
        if tmp.capacity() != 0 {
            st.bufs.push(tmp);
        }
    }
    if aux.capacity() <= 4 * usable {
        st.cell_bufs = CellBufs {
            div,
            aux,
            cells,
            sz,
            divider,
        };
    }
    Ok(())
}

/// What [`balance_nonroot_cells`] works on, besides the cell array.
struct BalanceArgs<'a> {
    parent: usize,
    /// `apOld[]`, as store indexes.
    ap_old: &'a [usize],
    nx_div: usize,
    /// Where the parent holds the right-most sibling's page number.
    p_right: usize,
    /// The left-most sibling's page number.
    pgno: u32,
    is_root: bool,
    bulk: bool,
    leaf_correction: usize,
    leaf_data: bool,
    page_flags: u8,
}

/// Fill `b` with the cells of `a.ap_old[i]`
/// (and the dividers `div`), redistribute them and rewrite the siblings;
/// returns the pages to free. The sibling buffers move into `b` and back
/// out to their pages as each is rewritten: the caller gives any still in
/// `b` back.
fn balance_nonroot_cells<P: BtPager>(
    st: &mut Store,
    wp: &mut P,
    b: &mut CellArray,
    div: &[Vec<u8>; NB - 1],
    a: BalanceArgs<'_>,
) -> Result<([u32; NB + 1], usize)> {
    let BalanceArgs {
        parent,
        ap_old,
        nx_div,
        p_right,
        mut pgno,
        is_root,
        bulk,
        leaf_correction,
        leaf_data,
        page_flags,
    } = a;
    let usable = st.usable;
    let secure = st.secure;
    let n_old = ap_old.len();

    // Gather every cell (and, for an index b-tree, every divider), read in
    // place from the siblings' buffers.
    let mut cnt_old = [0usize; NB + 2];
    let total: usize = ap_old
        .iter()
        .map(|&ix| st.pages[ix].n_cell + st.pages[ix].ovfl.len() + 1)
        .sum();
    b.cells.reserve(total);
    b.sz.reserve(total);
    let mut aux = core::mem::take(&mut b.bufs[AUX as usize]);
    aux.clear();
    for (i, &ix) in ap_old.iter().enumerate() {
        let p = &mut st.pages[ix];
        match &p.shared {
            Some(rc) => b.ro[i] = Some(Rc::clone(rc)),
            None => b.bufs[i] = core::mem::take(&mut p.data),
        }
        let p = &st.pages[ix];
        let snap: &[u8] = match &b.ro[i] {
            Some(r) => r,
            None => &b.bufs[i],
        };
        if snap.first() != Some(&page_flags) {
            return Err(corrupt("sibling page type"));
        }
        let co = p.cell_offset;
        let tag = (i as u32) << 24;
        let mut limit = p.n_cell;
        if !p.ovfl.is_empty() {
            if limit < p.ovfl[0].0 {
                return Err(corrupt("overflow cell index"));
            }
            limit = p.ovfl[0].0;
            push_page_cells(&mut b.cells, snap, co, usable, tag, 0..limit)?;
            b.sz.resize(b.cells.len(), core::cell::Cell::new(0));
            for (_, c) in &p.ovfl {
                let sz = p.cell_size(c)?;
                let off = aux.len();
                aux.extend_from_slice(&c[..sz.min(c.len())]);
                aux.resize(off + sz, 0);
                b.cells.push(cell_ref(AUX, off));
                b.sz.push(core::cell::Cell::new(sz as u16));
            }
        } else {
            limit = 0;
        }
        push_page_cells(&mut b.cells, snap, co, usable, tag, limit..p.n_cell)?;
        b.sz.resize(b.cells.len(), core::cell::Cell::new(0));
        cnt_old[i] = b.cells.len();
        if i < n_old - 1 && !leaf_data {
            let d = &div[i];
            let off = aux.len();
            aux.extend_from_slice(d);
            if !p.leaf {
                aux[off..off + 4].copy_from_slice(&snap[8..12]);
            }
            let mut sz = d.len() - leaf_correction;
            while sz < 4 {
                aux.push(0);
                sz += 1;
            }
            b.cells.push(cell_ref(AUX, off + leaf_correction));
            b.sz.push(core::cell::Cell::new(sz as u16));
        }
    }
    b.bufs[AUX as usize] = aux;
    let n_cell = b.cells.len();
    // Work out how many pages the cells need and where each page ends.
    let usable_space = usable as i64 - 12 + leaf_correction as i64;
    let mut sz_new = [0i64; NB + 3];
    let mut cnt_new = [0usize; NB + 3];
    for (i, &ix) in ap_old.iter().enumerate() {
        let p = &st.pages[ix];
        sz_new[i] = usable_space - p.n_free;
        for (_, c) in &p.ovfl {
            sz_new[i] += 2 + p.cell_size(c)? as i64;
        }
        cnt_new[i] = cnt_old[i];
    }
    let mut k = n_old;
    let mut i = 0;
    while i < k {
        while sz_new[i] > usable_space {
            if i + 1 >= k {
                k = i + 2;
                if k > NB + 2 {
                    return Err(corrupt("balance overflow"));
                }
                sz_new[k - 1] = 0;
                cnt_new[k - 1] = n_cell;
            }
            if cnt_new[i] == 0 {
                return Err(corrupt("balance underflow"));
            }
            let mut sz = 2 + (b.size_r(cnt_new[i] - 1)? as i64);
            sz_new[i] -= sz;
            if !leaf_data {
                sz = if cnt_new[i] < n_cell {
                    2 + (b.size_r(cnt_new[i])? as i64)
                } else {
                    0
                };
            }
            sz_new[i + 1] += sz;
            cnt_new[i] -= 1;
        }
        while cnt_new[i] < n_cell {
            let mut sz = 2 + (b.size_r(cnt_new[i])? as i64);
            if sz_new[i] + sz > usable_space {
                break;
            }
            sz_new[i] += sz;
            cnt_new[i] += 1;
            if !leaf_data {
                sz = if cnt_new[i] < n_cell {
                    2 + (b.size_r(cnt_new[i])? as i64)
                } else {
                    0
                };
            }
            sz_new[i + 1] -= sz;
        }
        if cnt_new[i] >= n_cell {
            k = i + 1;
        } else if cnt_new[i] <= if i > 0 { cnt_new[i - 1] } else { 0 } {
            return Err(corrupt("balance distribution"));
        }
        i += 1;
    }
    // Shift cells right so the right-most siblings are not left near empty.
    let mut i = k - 1;
    while i > 0 {
        let mut sz_right = sz_new[i];
        let mut sz_left = sz_new[i - 1];
        let mut r = cnt_new[i - 1] as isize - 1;
        let mut d = r + 1 - isize::from(leaf_data);
        loop {
            if r < 0 || d < 0 {
                break;
            }
            let sz_r = b.size_r(r as usize)? as i64;
            let sz_d = b.size_r(d as usize)? as i64;
            if sz_right != 0
                && (bulk || sz_right + sz_d + 2 > sz_left - (sz_r + if i == k - 1 { 0 } else { 2 }))
            {
                break;
            }
            sz_right += sz_d + 2;
            sz_left -= sz_r + 2;
            cnt_new[i - 1] = r as usize;
            r -= 1;
            d -= 1;
            if r < 0 {
                break;
            }
        }
        sz_new[i] = sz_right;
        sz_new[i - 1] = sz_left;
        if cnt_new[i - 1] <= if i > 1 { cnt_new[i - 2] } else { 0 } {
            return Err(corrupt("balance distribution"));
        }
        i -= 1;
    }

    // Allocate the new pages, reusing the old ones first.
    let mut ap_new = [0usize; NB + 2];
    for i in 0..k {
        if i < n_old {
            ap_new[i] = ap_old[i];
            // sqlite3PagerWrite(pNew): a sibling only read so far is taken
            // from the pager (both references to its image dropped first,
            // so it is copied only if something else still shares it).
            let p = &mut st.pages[ap_old[i]];
            if p.shared.is_some() {
                p.shared = None;
                b.ro[i] = None;
                match wp.page_mut(p.pgno) {
                    Ok(v) => b.bufs[i] = core::mem::take(v),
                    Err(e) => {
                        // Not taken: nothing to give back.
                        p.shared = Some(Rc::default());
                        return Err(e);
                    }
                }
            }
        } else {
            let nearby = if bulk { 1 } else { pgno };
            pgno = wp.allocate_page_near(nearby)?;
            ap_new[i] = st.new_page(wp, pgno, page_flags)?;
            cnt_old[i] = n_cell;
        }
    }
    let n_new = k;
    cov!(n_old as u32 * 8 + n_new as u32 + leaf_correction as u32 * 64 + leaf_data as u32 * 512);
    // From here on every image is read from `b.bufs`: a sibling only read
    // and now freed (its cells moving to the others) is copied there.
    for i in n_new..n_old {
        if let Some(rc) = b.ro[i].take() {
            let mut copy = st.bufs.pop().unwrap_or_default();
            copy.clear();
            copy.extend_from_slice(&rc);
            b.bufs[i] = copy;
        }
    }
    // Give the new pages ascending page numbers.
    for i in 0..n_new.saturating_sub(1) {
        let mut ib = i;
        for j in i + 1..n_new {
            if st.pages[ap_new[j]].pgno < st.pages[ap_new[ib]].pgno {
                ib = j;
            }
        }
        if ib != i {
            let a = st.pages[ap_new[i]].pgno;
            let bb = st.pages[ap_new[ib]].pgno;
            st.pages[ap_new[i]].pgno = bb;
            st.pages[ap_new[ib]].pgno = a;
        }
    }
    if ap_new[..n_new].iter().any(|&ix| st.pages[ix].pgno == 1) {
        return Err(corrupt("page 1 as a sibling"));
    }
    // The image of new page `i`: a reused sibling's is still in `b`.
    fn image_mut<'a>(
        st: &'a mut Store,
        b: &'a mut CellArray,
        ap_new: &[usize],
        n_old: usize,
        i: usize,
    ) -> &'a mut Vec<u8> {
        if i < n_old {
            &mut b.bufs[i]
        } else {
            &mut st.pages[ap_new[i]].data
        }
    }
    let last_pgno = st.pages[ap_new[n_new - 1]].pgno;
    put4(&mut st.pages[parent].data, p_right, last_pgno);
    if page_flags & PTF_LEAF == 0 && n_old != n_new {
        let rp: [u8; 4] = b
            .buf(n_old - 1)
            .get(8..12)
            .and_then(|s| s.try_into().ok())
            .ok_or_else(bad_cell)?;
        image_mut(st, b, &ap_new, n_old, n_new - 1)[8..12].copy_from_slice(&rp);
    }

    // Insert the new dividers into the parent.
    let mut cell = core::mem::take(&mut b.divider);
    for i in 0..n_new - 1 {
        let j = cnt_new[i];
        let new_ix = ap_new[i];
        let new_pgno = st.pages[new_ix].pgno;
        cell.clear();
        if !st.pages[new_ix].leaf {
            let c = b.cell(j)?;
            let child: [u8; 4] = c
                .get(..4)
                .and_then(|s| s.try_into().ok())
                .ok_or_else(bad_cell)?;
            cell.extend_from_slice(c);
            image_mut(st, b, &ap_new, n_old, i)[8..12].copy_from_slice(&child);
        } else if leaf_data {
            let info = st.pages[new_ix].parse_cell(b.cell(j - 1)?)?;
            let mut vb = [0u8; varint::MAX_LEN];
            let n = varint::encode_i64(info.n_key, &mut vb);
            cell.extend_from_slice(&[0u8; 4]);
            cell.extend_from_slice(&vb[..n]);
        } else {
            let c = b.cell(j)?;
            cell.extend_from_slice(&[0u8; 4]);
            if b.size_r(j)? == 4 {
                // A 4-byte leaf cell may really be shorter: re-measure it in
                // the interior format.
                let src = b.cell_tail(j).ok_or_else(bad_cell)?;
                let (n_payload, n1) = varint32(src)?;
                let real = st.pages[parent].local_size(n_payload, 4 + n1) - 4;
                cell.extend_from_slice(&src[..real.min(src.len())]);
            } else {
                cell.extend_from_slice(c);
            }
        }
        st.pages[parent].insert_cell(nx_div + i, &cell, Some(new_pgno))?;
    }
    if cell.capacity() <= usable {
        b.divider = cell;
    }

    // Update the sibling pages, in the order of the C code, which never
    // rewrites a page while a cell leaving it has still to be copied: a
    // page's buffer moves out of `b` back to the page only on its turn.
    let mut ab_done = [false; NB + 2];
    let nn = n_new as isize;
    for ii in (1 - nn)..nn {
        let ipg = ii.unsigned_abs();
        if ab_done[ipg] {
            continue;
        }
        if ii >= 0 || cnt_old[ipg - 1] >= cnt_new[ipg - 1] {
            let (i_new, i_old, n_new_cell) = if ipg == 0 {
                (0, 0, cnt_new[0])
            } else {
                let i_old = if ipg < n_old {
                    cnt_old[ipg - 1] + usize::from(!leaf_data)
                } else {
                    n_cell
                };
                let i_new = cnt_new[ipg - 1] + usize::from(!leaf_data);
                (
                    i_new,
                    i_old,
                    cnt_new[ipg]
                        .checked_sub(i_new)
                        .ok_or_else(|| corrupt("balance distribution"))?,
                )
            };
            let own = (ipg < n_old).then_some(ipg as u32);
            let pix = ap_new[ipg];
            if ipg < n_old {
                st.pages[pix].data = core::mem::take(&mut b.bufs[ipg]);
            }
            let pg = &mut st.pages[pix];
            if !edit_page(pg, own, i_old, i_new, n_new_cell, b, secure)? {
                // rebuildPage reads the page's own cells from a copy of it
                // (`pTmpSpace`).
                if let Some(o) = own {
                    let mut tmp = st.bufs.pop().unwrap_or_default();
                    tmp.clear();
                    tmp.extend_from_slice(&st.pages[pix].data);
                    b.bufs[o as usize] = tmp;
                }
                rebuild_page(&mut st.pages[pix], b, i_new, n_new_cell, secure)?;
            }
            ab_done[ipg] = true;
            st.pages[pix].n_free = usable_space - sz_new[ipg];
        }
    }

    let mut to_free = [0u32; NB + 1];
    let mut n_free_pg = 0;
    if is_root
        && st.pages[parent].n_cell == 0
        && st.pages[parent].ovfl.is_empty()
        && st.pages[parent].hdr as i64 <= st.pages[ap_new[0]].n_free
    {
        // balance-shallower: the root's only child moves into the root.
        st.pages[ap_new[0]].defragment(-1)?;
        copy_node_content(st, ap_new[0], parent)?;
        to_free[n_free_pg] = st.pages[ap_new[0]].pgno;
        n_free_pg += 1;
    }
    for &ix in &ap_old[n_new.min(n_old)..] {
        to_free[n_free_pg] = st.pages[ix].pgno;
        n_free_pg += 1;
    }
    Ok((to_free, n_free_pg))
}

/// The cell pointers `range` of a sibling page image `snap` (cell pointer
/// array at `co`) appended to `cells` as [`cell_ref`]s tagged `tag`.
#[inline]
fn push_page_cells(
    cells: &mut Vec<u32>,
    snap: &[u8],
    co: usize,
    usable: usize,
    tag: u32,
    range: core::ops::Range<usize>,
) -> Result<()> {
    let ptrs = snap
        .get(co + 2 * range.start..co + 2 * range.end)
        .ok_or_else(|| corrupt("cell index past page"))?;
    let mask = (snap.len() - 1) as u32;
    // `co <= pc <= usable - 4`, as one unsigned comparison.
    let (lo, span) = (co as u32, (usable - 4 - co) as u32);
    let mut bad = 0u32;
    cells.extend(ptrs.as_chunks::<2>().0.iter().map(|w| {
        let pc = u32::from(u16::from_be_bytes(*w)) & mask;
        bad |= u32::from(pc.wrapping_sub(lo) > span);
        pc | tag
    }));
    if bad != 0 {
        return Err(corrupt("cell offset out of range"));
    }
    Ok(())
}

/// `balance()`: rebalance from the page at the end of `path` upward until a
/// page needs no work. `path` is the cursor's page stack (`apPage[]` with
/// `aiIdx[]`); it is popped as the balance climbs.
fn balance<P: BtPager>(
    st: &mut Store,
    wp: &mut P,
    path: &mut Vec<(u32, usize)>,
    bulk: bool,
) -> Result<()> {
    let usable = st.usable as i64;
    loop {
        let ipage = path.len() - 1;
        let pix = st.load(wp, path[ipage].0)?;
        {
            let p = &st.pages[pix];
            if p.ovfl.is_empty() && p.n_free * 3 <= usable * 2 {
                break;
            }
        }
        if ipage == 0 {
            if !st.pages[pix].ovfl.is_empty() {
                let child = balance_deeper(st, wp, pix)?;
                path[0].1 = 0;
                path.push((child, 0));
                continue;
            }
            break;
        }
        if path[..ipage].iter().any(|e| e.0 == path[ipage].0) {
            return Err(corrupt("page is its own ancestor"));
        }
        let (ppg, iidx) = path[ipage - 1];
        let parent = st.load(wp, ppg)?;
        let pix = st.find(path[ipage].0).ok_or_else(|| corrupt("page lost"))?;
        let quick = {
            let p = &st.pages[pix];
            let pp = &st.pages[parent];
            p.int_key_leaf
                && p.ovfl.len() == 1
                && p.ovfl[0].0 == p.n_cell
                && pp.pgno != 1
                && pp.n_cell == iidx
        };
        cov!(quick as u32 | ((ipage == 1) as u32) << 1 | (bulk as u32) << 2);
        if quick {
            balance_quick(st, wp, parent, pix)?;
        } else {
            balance_nonroot(st, wp, parent, iidx, ipage == 1, bulk, &path[..ipage])?;
        }
        if let Some(ix) = st.find(path[ipage].0) {
            st.pages[ix].ovfl.clear();
        }
        path.pop();
    }
    Ok(())
}

/// Where a write lands: the cursor's page stack, root first, each page with
/// its cell index (`apPage[]` / `aiIdx[]`, the last entry being the page
/// written).
pub(crate) type Path = Vec<(u32, usize)>;

/// `sqlite3BtreeInsert` once the cursor is positioned: put the entry
/// (`rowid` + `payload` on a table b-tree, the key `payload` on an index
/// b-tree) at the end of `path`, replacing the cell there when `exists`.
/// `overwrite` is SQLite's `BTCF_ValidNKey` shortcut: a replaced row whose
/// payload has the same size is overwritten in place, overflow pages
/// included. Returns `true` when the tree was rebalanced (the cursor
/// position is lost).
pub(crate) fn insert<P: BtPager>(
    wp: &mut P,
    path: &mut Path,
    exists: bool,
    overwrite: bool,
    rowid: Option<i64>,
    payload: &[u8],
    bulk: bool,
) -> Result<bool> {
    let mut scratch = WriteScratch::default();
    insert_with(
        wp,
        path,
        exists,
        overwrite,
        rowid,
        payload,
        bulk,
        &mut scratch,
    )
}

/// [`insert`] reusing the allocations in `scratch`.
#[allow(clippy::too_many_arguments)]
pub(crate) fn insert_with<P: BtPager>(
    wp: &mut P,
    path: &mut Path,
    exists: bool,
    overwrite: bool,
    rowid: Option<i64>,
    payload: &[u8],
    bulk: bool,
    scratch: &mut WriteScratch,
) -> Result<bool> {
    if insert_fast(
        wp,
        path.last().copied(),
        exists,
        overwrite,
        rowid,
        payload,
        scratch,
    )? {
        return Ok(false);
    }
    insert_general(wp, path, exists, overwrite, rowid, payload, bulk, scratch)
}

/// The common case of [`insert_with`] alone: the entry goes at `leaf`
/// (the last entry of the write path) and fits on that page in place.
/// Returns `false`, with nothing modified, when [`insert_general`] is
/// needed (with the whole path); the cursor then builds it.
#[inline]
pub(crate) fn insert_leaf<P: BtPager>(
    wp: &mut P,
    leaf: (u32, usize),
    exists: bool,
    overwrite: bool,
    rowid: Option<i64>,
    payload: &[u8],
    scratch: &mut WriteScratch,
) -> Result<bool> {
    insert_fast(wp, Some(leaf), exists, overwrite, rowid, payload, scratch)
}

/// [`insert_with`] past its in-place case (which the caller tried).
#[allow(clippy::too_many_arguments)]
#[inline(never)]
pub(crate) fn insert_general<P: BtPager>(
    wp: &mut P,
    path: &mut Path,
    exists: bool,
    overwrite: bool,
    rowid: Option<i64>,
    payload: &[u8],
    bulk: bool,
    scratch: &mut WriteScratch,
) -> Result<bool> {
    let mut st = Store::from_scratch(wp, scratch);
    let mut cell = core::mem::take(&mut scratch.cell);
    let r = insert_inner(
        &mut st, wp, path, exists, overwrite, rowid, payload, bulk, &mut cell,
    );
    let f = st.finish(wp, scratch, r.is_ok());
    if cell.capacity() <= 4096 {
        scratch.cell = cell;
    }
    let r = r?;
    f?;
    Ok(r)
}

/// `fillInCell` for a payload stored entirely on the page (no overflow
/// pages, so no pager is needed). Returns `false`, leaving `out` alone, when
/// the payload is too large for the page.
#[inline]
fn fill_in_cell_local(
    fmt: &CellFmt,
    rowid: Option<i64>,
    payload: &[u8],
    out: &mut Vec<u8>,
) -> bool {
    let n_payload = payload.len();
    if n_payload > fmt.max_local {
        return false;
    }
    out.clear();
    if fmt.child_ptr_size != 0 {
        out.extend_from_slice(&[0u8; 4]);
    }
    varint::push(n_payload as u64, out);
    if fmt.int_key {
        varint::push(rowid.unwrap_or(0) as u64, out);
    }
    out.extend_from_slice(payload);
    if out.len() < 4 {
        out.resize(4, 0);
    }
    true
}

/// The common case of [`insert_with`], done in place on the pager's copy of
/// the page without a [`Store`]: the entry goes onto its leaf (or replaces
/// an entry there) and fits, its payload needs no overflow pages, and the
/// entry it replaces has none. Returns `false`, with nothing modified, when
/// the general path is needed.
#[allow(clippy::too_many_arguments)]
fn insert_fast<P: BtPager>(
    wp: &mut P,
    leaf: Option<(u32, usize)>,
    exists: bool,
    overwrite: bool,
    rowid: Option<i64>,
    payload: &[u8],
    scratch: &mut WriteScratch,
) -> Result<bool> {
    let Some((pgno, idx)) = leaf else {
        return Ok(false);
    };
    if pgno < 1 || pgno > wp.page_count() {
        return Ok(false);
    }
    let usable = wp.usable_size();
    let secure = wp.secure_delete();
    let auto_vacuum = wp.auto_vacuum() != crate::pager::AutoVacuum::None;
    let slot = wp.edit_page(pgno)?;
    let mut hint = slot.n_free;
    let mut exists = exists;
    let mut dropped = false;
    if exists {
        // btreeOverwriteCell of a cell all on the page, the size unchanged
        // (the free space too).
        let hdr = if pgno == 1 { 100 } else { 0 };
        let d = buf_mut(&mut slot.buf);
        if overwrite_local(d, hdr, usable, idx, overwrite, payload) {
            scratch.page = Some(Rc::clone(&slot.buf));
            return Ok(true);
        }
        if hint >= 0 {
            // A new size: the old cell dropped and the new one inserted.
            match replace_local(
                d,
                hdr,
                usable,
                idx,
                rowid,
                payload,
                hint,
                secure,
                auto_vacuum,
            ) {
                Ok(Replace::No) => {}
                Ok(Replace::Done(n_free)) => {
                    slot.n_free = n_free;
                    scratch.page = Some(Rc::clone(&slot.buf));
                    return Ok(true);
                }
                Ok(Replace::Dropped(n_free)) => {
                    // The insert goes on below, on the page with the old
                    // cell gone.
                    hint = n_free;
                    exists = false;
                    dropped = true;
                }
                Err(e) => {
                    slot.n_free = -1;
                    return Err(e);
                }
            }
        }
    } else if hint >= 0 {
        // The common case of all: a new cell that fits as it is.
        let hdr = if pgno == 1 { 100 } else { 0 };
        let d = buf_mut(&mut slot.buf);
        match insert_new_local(d, hdr, usable, idx, rowid, payload, hint) {
            Ok(Some(n_free)) => {
                slot.n_free = n_free;
                scratch.page = Some(Rc::clone(&slot.buf));
                return Ok(true);
            }
            Ok(None) => {}
            Err(e) => {
                slot.n_free = -1;
                return Err(e);
            }
        }
    }
    let mut cell = core::mem::take(&mut scratch.cell);
    let mut p = MemPage::new_raw(pgno, core::mem::take(buf_mut(&mut slot.buf)), usable);
    let r = init_with_hint(&mut p, hint);
    let init_ok = r.is_ok();
    let done = match r {
        Ok(()) => insert_fast_on(
            &mut p,
            idx,
            exists,
            overwrite,
            rowid,
            payload,
            &mut cell,
            secure,
            auto_vacuum,
        ),
        Err(_) => Ok(false),
    };
    // The page is unchanged unless the edit was done; either way its free
    // space is known.
    slot.n_free = if init_ok && done.is_ok() {
        hint_of(&p)
    } else {
        -1
    };
    *buf_mut(&mut slot.buf) = p.data;
    if let Ok(true) = done {
        scratch.page = Some(Rc::clone(&slot.buf));
    }
    scratch.cell = cell;
    if dropped && !matches!(done, Ok(true)) {
        // The old cell is gone: the general path cannot start over.
        slot.n_free = -1;
        return done.and(Err(corrupt("replaced cell does not fit")));
    }
    done
}

/// The in-place case of `btreeOverwriteCell` on leaf page image `d`
/// (b-tree header at `hdr`): cell `i`, whose payload is all on the page,
/// gets `payload`, of the same size. `false` (the page untouched) when the
/// case does not apply; the caller then takes the general path, which
/// also reports a malformed page. On a table leaf this is the
/// `BTCF_ValidNKey` replace (`overwrite`) only.
#[inline(always)]
fn overwrite_local(
    d: &mut [u8],
    hdr: usize,
    usable: usize,
    i: usize,
    overwrite: bool,
    payload: &[u8],
) -> bool {
    let int_key = match d.get(hdr) {
        Some(13) => true,
        Some(10) => false,
        _ => return false,
    };
    if (int_key && !overwrite) || usable < 480 || d.len() < usable || hdr + 12 > usable {
        return false;
    }
    if i >= get2(d, hdr + 3) {
        return false;
    }
    // findCell
    let at = hdr + 8 + 2 * i;
    if at + 2 > usable {
        return false;
    }
    let pc = get2(d, at) & (d.len() - 1);
    if pc < hdr + 8 || pc + 4 > usable {
        return false;
    }
    // parseCell
    let c = &d[pc..usable];
    let (n_payload, mut n_hdr) = match c[0] {
        b if b < 0x80 => (b as usize, 1),
        _ => match varint32(c) {
            Ok(v) => v,
            Err(_) => return false,
        },
    };
    let max_local = if int_key {
        // The rowid varint follows.
        match varint_len_opt(&c[n_hdr..]) {
            Some(n) => n_hdr += n,
            None => return false,
        }
        usable - 35
    } else {
        (usable - 12) * 64 / 255 - 23
    };
    if n_payload > max_local || n_payload != payload.len() {
        return false;
    }
    if pc + (n_hdr + n_payload).max(4) > usable {
        return false;
    }
    let start = pc + n_hdr;
    d[start..start + n_payload].copy_from_slice(payload);
    true
}

/// What [`replace_local`] did.
enum Replace {
    /// Nothing: the page is untouched (the general path applies).
    No,
    /// The new cell is in; the page's free space afterwards.
    Done(i64),
    /// The old cell is dropped but the new one needs the page defragmented
    /// first (`insertCell` past [`insert_new_local`]); the free space after
    /// the drop.
    Dropped(i64),
}

/// The `dropCell` + `insertCell` of `sqlite3BtreeInsert` replacing cell
/// `i` of the leaf page image `d` (b-tree header at `hdr`, free space
/// `n_free`) whose payload is all on the page by a cell holding all of
/// `payload` (after `rowid` on a table leaf) of another size, done in
/// place without a cell buffer; a new cell of the old one's size is
/// written over it. [`Replace::No`], with the page untouched, for anything
/// else: a payload of the old size (the overwrite paths), overflow pages,
/// a cell that does not fit, a malformed page.
#[allow(clippy::too_many_arguments)]
#[inline(never)]
fn replace_local(
    d: &mut [u8],
    hdr: usize,
    usable: usize,
    i: usize,
    rowid: Option<i64>,
    payload: &[u8],
    n_free: i64,
    secure: bool,
    auto_vacuum: bool,
) -> Result<Replace> {
    let int_key = match d.get(hdr) {
        Some(13) => true,
        Some(10) => false,
        _ => return Ok(Replace::No),
    };
    if usable < 480 || d.len() < usable || hdr + 12 > usable {
        return Ok(Replace::No);
    }
    let n_cell = get2(d, hdr + 3);
    if i >= n_cell {
        return Ok(Replace::No);
    }
    // findCell
    let at = hdr + 8 + 2 * i;
    if at + 2 > usable {
        return Ok(Replace::No);
    }
    let pc = get2(d, at) & (d.len() - 1);
    if pc < hdr + 8 || pc + 4 > usable {
        return Ok(Replace::No);
    }
    // parseCell of the old cell
    let c = &d[pc..usable];
    let (n_old, mut n_hdr) = match c[0] {
        b if b < 0x80 => (b as usize, 1),
        _ => match varint32(c) {
            Ok(v) => v,
            Err(_) => return Ok(Replace::No),
        },
    };
    let max_local = if int_key {
        match varint_len_opt(&c[n_hdr..]) {
            Some(n) => n_hdr += n,
            None => return Ok(Replace::No),
        }
        usable - 35
    } else {
        (usable - 12) * 64 / 255 - 23
    };
    let n = payload.len();
    if n_old > max_local || n > max_local || n == n_old {
        return Ok(Replace::No);
    }
    let old_sz = (n_hdr + n_old).max(4);
    if pc + old_sz > usable {
        return Ok(Replace::No);
    }
    let key_len = match (int_key, rowid) {
        (true, Some(r)) => varint::len(r as u64),
        (true, None) => return Ok(Replace::No),
        (false, _) => 0,
    };
    let sz = (varint::len(n as u64) + key_len + n).max(4);
    let min_local = (usable - 12) * 32 / 255 - 23;
    if sz == old_sz && (!auto_vacuum || sz < min_local) {
        if pc < hdr + 10 {
            return Ok(Replace::No);
        }
        let cell = &mut d[pc..pc + sz];
        let mut k = varint::encode(n as u64, cell);
        if let (true, Some(r)) = (int_key, rowid) {
            k += varint::encode(r as u64, &mut cell[k..]);
        }
        cell[k..k + n].copy_from_slice(payload);
        cell[k + n..].fill(0);
        return Ok(Replace::Done(n_free));
    }
    let after = if n_cell == 1 {
        (usable - hdr - 8) as i64
    } else {
        n_free + old_sz as i64 + 2
    };
    if (sz + 2) as i64 > after {
        return Ok(Replace::No);
    }
    // dropCell
    free_space_in(d, hdr, usable, pc, old_sz, secure)?;
    let left = n_cell - 1;
    let n_free = if left == 0 {
        d[hdr + 1..hdr + 5].fill(0);
        d[hdr + 7] = 0;
        put2(d, hdr + 5, usable & 0xffff);
        (usable - hdr - 8) as i64
    } else {
        d.copy_within(at + 2..at + 2 + 2 * (left - i), at);
        put2(d, hdr + 3, left);
        n_free + old_sz as i64 + 2
    };
    // insertCell
    Ok(
        match insert_new_local(d, hdr, usable, i, rowid, payload, n_free)? {
            Some(n) => Replace::Done(n),
            None => Replace::Dropped(n_free),
        },
    )
}

/// `insertCellFast` of a new cell holding all of `payload` (after the
/// `rowid` on a table leaf) as cell `i` of the leaf page `d` (b-tree header
/// at `hdr`), whose free space is `n_free`, built in place on the page (no
/// cell buffer): the cell goes in a freeblock or at the top of the content
/// area (`allocateSpace`). Returns the page's free space afterwards;
/// `Ok(None)`, with the page untouched, when the general path is needed
/// (an interior page, a payload that spills, a page to defragment, a
/// malformed header).
#[inline(always)]
fn insert_new_local(
    d: &mut [u8],
    hdr: usize,
    usable: usize,
    i: usize,
    rowid: Option<i64>,
    payload: &[u8],
    n_free: i64,
) -> Result<Option<i64>> {
    let int_key = match d.get(hdr) {
        Some(13) => true,
        Some(10) => false,
        _ => return Ok(None),
    };
    if usable < 480 || d.len() < usable || hdr + 12 > usable {
        return Ok(None);
    }
    let n = payload.len();
    let max_local = if int_key {
        usable - 35
    } else {
        (usable - 12) * 64 / 255 - 23
    };
    if n > max_local {
        return Ok(None);
    }
    let n_cell = get2(d, hdr + 3);
    if i > n_cell {
        return Ok(None);
    }
    let n_len = varint::len(n as u64);
    let key_len = match (int_key, rowid) {
        (true, Some(r)) => varint::len(r as u64),
        (true, None) => return Ok(None),
        (false, _) => 0,
    };
    let sz = (n_len + key_len + n).max(4);
    if (sz + 2) as i64 > n_free {
        return Ok(None);
    }
    // allocateSpace, short of gathering fragments (defragmentPage).
    let cell_offset = hdr + 8;
    let gap = cell_offset + 2 * n_cell;
    let top = get2(d, hdr + 5);
    if gap > top || top > usable {
        return Ok(None);
    }
    let mut slot = None;
    if (d[hdr + 2] != 0 || d[hdr + 1] != 0) && gap + 2 <= top {
        slot = find_slot_in(d, hdr, usable, sz)?;
        if slot.is_some_and(|pc| pc <= gap) {
            return Err(corrupt("freeblock overlaps pointers"));
        }
    }
    let idx = match slot {
        Some(pc) => pc,
        None => {
            if gap + 2 + sz > top {
                return Ok(None);
            }
            put2(d, hdr + 5, top - sz);
            top - sz
        }
    };
    let cell = &mut d[idx..idx + sz];
    let mut at = varint::encode(n as u64, cell);
    if let (true, Some(r)) = (int_key, rowid) {
        at += varint::encode(r as u64, &mut cell[at..]);
    }
    cell[at..at + n].copy_from_slice(payload);
    if at + n < sz {
        cell[at + n..].fill(0);
    }
    let ins = cell_offset + 2 * i;
    if i < n_cell {
        d.copy_within(ins..gap, ins + 2);
    }
    put2(d, ins, idx);
    d[hdr + 4] = d[hdr + 4].wrapping_add(1);
    if d[hdr + 4] == 0 {
        d[hdr + 3] = d[hdr + 3].wrapping_add(1);
    }
    Ok(Some(n_free - (sz + 2) as i64))
}

/// The page edit of [`insert_fast`].
#[allow(clippy::too_many_arguments)]
#[inline(always)]
fn insert_fast_on(
    p: &mut MemPage,
    idx: usize,
    exists: bool,
    overwrite: bool,
    rowid: Option<i64>,
    payload: &[u8],
    cell: &mut Vec<u8>,
    secure: bool,
    auto_vacuum: bool,
) -> Result<bool> {
    if !p.leaf {
        return Ok(false);
    }
    let usable = p.usable;
    if exists {
        if idx >= p.n_cell {
            return Ok(false);
        }
        let pc = p.find_cell(idx)?;
        let info = p.parse_cell(&p.data[pc..usable])?;
        if info.n_local != info.n_payload || pc + info.n_size > usable {
            return Ok(false);
        }
        if (overwrite || !p.int_key)
            && info.n_payload == payload.len()
            && (overwrite || info.n_key == payload.len() as i64)
        {
            // btreeOverwriteCell, all of it local.
            let start = pc + info.payload_off;
            p.data[start..start + info.n_local].copy_from_slice(payload);
            return Ok(true);
        }
        if !fill_in_cell_local(&p.fmt(), rowid, payload, cell) {
            return Ok(false);
        }
        let sz_new = cell.len();
        if info.n_size == sz_new && (!auto_vacuum || sz_new < p.min_local) {
            if pc < p.hdr + 10 {
                return Ok(false);
            }
            p.data[pc..pc + sz_new].copy_from_slice(cell);
            return Ok(true);
        }
        // dropCell then insertCell: the new cell must fit in the space the
        // old one leaves.
        let after = if p.n_cell == 1 {
            (usable - p.hdr - p.child_ptr_size - 8) as i64
        } else {
            p.n_free + info.n_size as i64 + 2
        };
        if (sz_new + 2) as i64 > after {
            return Ok(false);
        }
        p.drop_cell(idx, info.n_size, secure)?;
    } else {
        if idx > p.n_cell || !fill_in_cell_local(&p.fmt(), rowid, payload, cell) {
            return Ok(false);
        }
        if (cell.len() + 2) as i64 > p.n_free {
            return Ok(false);
        }
    }
    p.insert_cell(idx, cell, None)?;
    if !p.ovfl.is_empty() {
        return Err(corrupt("fast insert overflow"));
    }
    Ok(true)
}

#[allow(clippy::too_many_arguments)]
fn insert_inner<P: BtPager>(
    st: &mut Store,
    wp: &mut P,
    path: &mut Path,
    exists: bool,
    overwrite: bool,
    rowid: Option<i64>,
    payload: &[u8],
    bulk: bool,
    cell: &mut Vec<u8>,
) -> Result<bool> {
    let usable = st.usable;
    let (pgno, idx) = *path.last().ok_or_else(|| corrupt("empty path"))?;
    let pix = st.load(wp, pgno)?;
    if exists {
        let p = &st.pages[pix];
        if idx >= p.n_cell {
            return Err(corrupt("cell index past cells"));
        }
        if overwrite || !p.int_key {
            let pc = p.find_cell(idx)?;
            let info = p.parse_cell(&p.data[pc..usable])?;
            if info.n_payload == payload.len() && (overwrite || info.n_key == payload.len() as i64)
            {
                overwrite_cell(st, wp, pix, pc, &info, payload)?;
                return Ok(false);
            }
        }
    }
    let fmt = st.pages[pix].fmt();
    fill_in_cell(wp, &fmt, rowid, payload, cell)?;
    let sz_new = cell.len();
    if exists {
        let auto_vacuum = wp.auto_vacuum() != crate::pager::AutoVacuum::None;
        let (pc, info, old) = {
            let p = &st.pages[pix];
            let pc = p.find_cell(idx)?;
            let info = p.parse_cell(&p.data[pc..usable])?;
            if pc + info.n_size > usable {
                return Err(corrupt("cell past page"));
            }
            (pc, info, p.data[pc..pc + info.n_size].to_vec())
        };
        if !st.pages[pix].leaf {
            cell[..4].copy_from_slice(&old[..4]);
        }
        clear_cell_overflow(wp, &info, &old, usable)?;
        let p = &mut st.pages[pix];
        if info.n_size == sz_new
            && info.n_local == info.n_payload
            && (!auto_vacuum || sz_new < p.min_local)
        {
            if pc < p.hdr + 10 || pc + sz_new > p.data.len() {
                return Err(corrupt("cell offset out of range"));
            }
            p.data[pc..pc + sz_new].copy_from_slice(cell);
            return Ok(false);
        }
        let secure = st.secure;
        st.pages[pix].drop_cell(idx, info.n_size, secure)?;
    }
    let p = &mut st.pages[pix];
    if idx > p.n_cell {
        return Err(corrupt("insert index past cells"));
    }
    p.insert_cell(idx, cell, None)?;
    if !p.ovfl.is_empty() {
        balance(st, wp, path, bulk)?;
        return Ok(true);
    }
    Ok(false)
}

/// `btreeOverwriteCell`: write `payload` over the cell at `pc` (same
/// payload size), local part and overflow pages alike.
fn overwrite_cell<P: BtPager>(
    st: &mut Store,
    wp: &mut P,
    pix: usize,
    pc: usize,
    info: &CellInfo,
    payload: &[u8],
) -> Result<()> {
    let usable = st.usable;
    let p = &mut st.pages[pix];
    let start = pc + info.payload_off;
    if start + info.n_local > usable {
        return Err(corrupt("cell past page"));
    }
    p.data[start..start + info.n_local].copy_from_slice(&payload[..info.n_local]);
    if info.n_local == payload.len() {
        return Ok(());
    }
    if start + info.n_local + 4 > usable {
        return Err(corrupt("cell past page"));
    }
    let ovfl = get4(&p.data, start + info.n_local);
    overwrite_overflow(wp, ovfl, info.n_local, payload)
}

/// The overflow part of `btreeOverwriteCell`: write `payload[off..]` over
/// the overflow chain starting at page `ovfl`, writing only the pages
/// whose bytes differ (`btreeOverwriteContent`'s `memcmp`).
pub(crate) fn overwrite_overflow<P: BtPager>(
    wp: &mut P,
    mut ovfl: u32,
    mut off: usize,
    payload: &[u8],
) -> Result<()> {
    let cap = wp.usable_size() - 4;
    while off < payload.len() {
        if ovfl < 2 || ovfl > wp.page_count() {
            return Err(corrupt("overflow page out of range"));
        }
        let n = cap.min(payload.len() - off);
        let next = {
            let differs = wp.with_page(ovfl, |d| {
                d.get(4..4 + n).map(|s| s != &payload[off..off + n])
            })?;
            match differs {
                None => return Err(corrupt("short overflow page")),
                Some(true) => {
                    let d = wp.page_mut(ovfl)?;
                    d[4..4 + n].copy_from_slice(&payload[off..off + n]);
                    get4(d, 0)
                }
                Some(false) => wp.with_page(ovfl, |d| get4(d, 0))?,
            }
        };
        off += n;
        ovfl = next;
    }
    Ok(())
}

/// `sqlite3BtreeDelete` once the cursor is positioned: remove the cell at
/// the end of `path` (on an index b-tree it may sit on an interior page; its
/// in-order predecessor then takes its place). Returns `true` when the
/// cell was on a leaf and no rebalance followed (the cursor stays usable).
pub(crate) fn delete<P: BtPager>(wp: &mut P, path: &mut Path) -> Result<bool> {
    delete_with(wp, path, &mut WriteScratch::default())
}

/// [`delete`] reusing the allocations in `scratch`.
pub(crate) fn delete_with<P: BtPager>(
    wp: &mut P,
    path: &mut Path,
    scratch: &mut WriteScratch,
) -> Result<bool> {
    if delete_fast(wp, path.last().copied(), path.len() == 1, scratch)? {
        return Ok(true);
    }
    delete_general(wp, path, scratch)
}

/// The common case of [`delete_with`] alone: the entry at `leaf` (the
/// last entry of the write path; `root`: the b-tree's root page, a leaf)
/// is removed in place. Returns `false`, with nothing modified, when
/// [`delete_general`] is needed.
#[inline]
pub(crate) fn delete_leaf<P: BtPager>(
    wp: &mut P,
    leaf: (u32, usize),
    root: bool,
    scratch: &mut WriteScratch,
) -> Result<bool> {
    delete_fast(wp, Some(leaf), root, scratch)
}

/// [`delete_with`] past its in-place case (which the caller tried).
#[inline(never)]
pub(crate) fn delete_general<P: BtPager>(
    wp: &mut P,
    path: &mut Path,
    scratch: &mut WriteScratch,
) -> Result<bool> {
    let mut st = Store::from_scratch(wp, scratch);
    let r = delete_inner(&mut st, wp, path);
    let f = st.finish(wp, scratch, r.is_ok());
    let r = r?;
    f?;
    Ok(r)
}

/// The common case of [`delete_with`], done in place on the pager's copy of
/// the page without a [`Store`]: the entry is on a leaf, has no overflow
/// pages, and the leaf needs no rebalancing afterwards. A leaf that is the
/// b-tree's root (`root`) never does, even when it empties: `balance()`
/// leaves an underfull root as it is (e.g. the queue of a recursive CTE,
/// emptied by every step). Returns `false`, with nothing modified, when
/// the general path is needed.
fn delete_fast<P: BtPager>(
    wp: &mut P,
    leaf: Option<(u32, usize)>,
    root: bool,
    scratch: &mut WriteScratch,
) -> Result<bool> {
    let Some((pgno, idx)) = leaf else {
        return Ok(false);
    };
    if pgno < 1 || pgno > wp.page_count() {
        return Ok(false);
    }
    let usable = wp.usable_size();
    let secure = wp.secure_delete();
    let slot = wp.edit_page(pgno)?;
    let hint = slot.n_free;
    if hint >= 0 {
        // The common case: the cell dropped straight from the page image.
        let hdr = if pgno == 1 { 100 } else { 0 };
        let d = buf_mut(&mut slot.buf);
        match drop_local(d, hdr, usable, idx, root, secure, hint) {
            Ok(Some(n_free)) => {
                slot.n_free = n_free;
                scratch.page = Some(Rc::clone(&slot.buf));
                return Ok(true);
            }
            Ok(None) => {}
            Err(e) => {
                slot.n_free = -1;
                return Err(e);
            }
        }
    }
    let mut p = MemPage::new_raw(pgno, core::mem::take(buf_mut(&mut slot.buf)), usable);
    let r = init_with_hint(&mut p, hint);
    let init_ok = r.is_ok();
    let done = match r {
        Ok(()) => (|| -> Result<bool> {
            if !p.leaf || idx >= p.n_cell {
                return Ok(false);
            }
            let pc = p.find_cell(idx)?;
            let n_size = match p.size_ref().fast_size(&p.data[pc..usable]) {
                Some(sz) => sz,
                None => {
                    let info = p.parse_cell(&p.data[pc..usable])?;
                    if info.n_local != info.n_payload {
                        return Ok(false);
                    }
                    info.n_size
                }
            };
            if pc + n_size > usable || (p.n_cell == 1 && !root) {
                return Ok(false);
            }
            // `balance()` would run if the leaf ended up more than two
            // thirds empty (and change nothing on a root).
            if !root && (p.n_free + n_size as i64 + 2) * 3 > usable as i64 * 2 {
                return Ok(false);
            }
            p.drop_cell(idx, n_size, secure)?;
            Ok(true)
        })(),
        Err(_) => Ok(false),
    };
    slot.n_free = if init_ok && done.is_ok() {
        hint_of(&p)
    } else {
        -1
    };
    *buf_mut(&mut slot.buf) = p.data;
    if let Ok(true) = done {
        scratch.page = Some(Rc::clone(&slot.buf));
    }
    done
}

/// The page edit of [`delete_fast`] on the page image `d` (b-tree header
/// at `hdr`, free space `n_free` known): `dropCell` of leaf cell `idx` when
/// it is all on the page and the leaf needs no rebalancing afterwards (see
/// [`delete_fast`]). Returns the page's free space after the edit, or
/// `None`, with nothing modified, when the general path is needed.
#[inline(always)]
fn drop_local(
    d: &mut [u8],
    hdr: usize,
    usable: usize,
    idx: usize,
    root: bool,
    secure: bool,
    n_free: i64,
) -> Result<Option<i64>> {
    let int_key = match d.get(hdr) {
        Some(13) => true,
        Some(10) => false,
        _ => return Ok(None),
    };
    if usable < 480 || d.len() < usable || hdr + 12 > usable {
        return Ok(None);
    }
    let n_cell = get2(d, hdr + 3);
    if idx >= n_cell || (n_cell == 1 && !root) || n_cell > (d.len() - 8) / 6 {
        return Ok(None);
    }
    let ptr = hdr + 8 + 2 * idx;
    let pc = get2(d, ptr);
    let Some(c) = d.get(pc..usable) else {
        return Ok(None);
    };
    // The cell's size, its payload all on the page (cellSizePtr*).
    let Some((n_payload, n1)) = varint::decode(c) else {
        return Ok(None);
    };
    let max_local = if int_key {
        usable - 35
    } else {
        (usable - 12) * 64 / 255 - 23
    };
    if n_payload > max_local as u64 {
        return Ok(None);
    }
    let mut n_hdr = n1;
    if int_key {
        match c.get(n1..).and_then(varint_len_opt) {
            Some(n) => n_hdr += n,
            None => return Ok(None),
        }
    }
    let sz = (n_payload as usize + n_hdr).max(4);
    if pc + sz > usable {
        return Ok(None);
    }
    // `balance()` would run if the leaf ended up more than two thirds
    // empty (and change nothing on a root).
    if !root && (n_free + sz as i64 + 2) * 3 > usable as i64 * 2 {
        return Ok(None);
    }
    free_space_in(d, hdr, usable, pc, sz, secure)?;
    let n_cell = n_cell - 1;
    if n_cell == 0 {
        d[hdr + 1..hdr + 5].fill(0);
        d[hdr + 7] = 0;
        put2(d, hdr + 5, usable & 0xffff);
        Ok(Some((usable - hdr - 8) as i64))
    } else {
        let n = 2 * (n_cell - idx);
        d.copy_within(ptr + 2..ptr + 2 + n, ptr);
        put2(d, hdr + 3, n_cell);
        Ok(Some(n_free + sz as i64 + 2))
    }
}

fn delete_inner<P: BtPager>(st: &mut Store, wp: &mut P, path: &mut Path) -> Result<bool> {
    let usable = st.usable;
    let secure = st.secure;
    let depth = path
        .len()
        .checked_sub(1)
        .ok_or_else(|| corrupt("empty path"))?;
    let (pgno, idx) = path[depth];
    let pix = st.load(wp, pgno)?;
    let was_leaf = st.pages[pix].leaf;
    if idx >= st.pages[pix].n_cell {
        return Err(corrupt("cell index past cells"));
    }
    cov!(was_leaf as u32 | (depth.min(7) as u32) << 1);
    if !was_leaf {
        // Move to the largest entry of the cell's left subtree.
        let p = &st.pages[pix];
        let pc = p.find_cell(idx)?;
        let mut child = get4(&p.data, pc);
        loop {
            if path.len() >= 20 {
                return Err(corrupt("b-tree too deep"));
            }
            let (leaf, n, right) = wp.with_page(child, |d| -> Result<(bool, usize, u32)> {
                let h = if child == 1 { 100 } else { 0 };
                if d.len() < h + 12 {
                    return Err(corrupt("short page"));
                }
                let leaf = d[h] & PTF_LEAF != 0;
                Ok((leaf, get2(d, h + 3), if leaf { 0 } else { get4(d, h + 8) }))
            })??;
            if leaf {
                if n == 0 {
                    return Err(corrupt("empty leaf"));
                }
                path.push((child, n - 1));
                break;
            }
            path.push((child, n));
            child = right;
        }
    }
    let pix = st.find(pgno).ok_or_else(|| corrupt("page lost"))?;
    let (info, old) = {
        let p = &st.pages[pix];
        let pc = p.find_cell(idx)?;
        let info = p.parse_cell(&p.data[pc..usable])?;
        if pc + info.n_size > usable {
            return Err(corrupt("cell past page"));
        }
        (info, p.data[pc..pc + info.n_size].to_vec())
    };
    clear_cell_overflow(wp, &info, &old, usable)?;
    st.pages[pix].drop_cell(idx, info.n_size, secure)?;
    if !was_leaf {
        let (leaf_pgno, _) = *path.last().expect("descended");
        let lix = st.load(wp, leaf_pgno)?;
        let n = path[depth + 1].0;
        let (cell, n_cell_sz) = {
            let l = &st.pages[lix];
            if l.n_cell == 0 {
                return Err(corrupt("empty leaf"));
            }
            let pc = l.find_cell(l.n_cell - 1)?;
            let sz = l.cell_size_at(pc)?;
            // `insertCell(.., pCell-4, nCell+4-(pCell[0]==2), ..)`, verbatim.
            let ins = sz + 4 - usize::from(l.data[pc] == 2);
            let mut cell = Vec::with_capacity(ins);
            cell.extend_from_slice(&[0u8; 4]);
            cell.extend_from_slice(&l.data[pc..pc + ins - 4]);
            (cell, sz)
        };
        let pix = st.find(pgno).ok_or_else(|| corrupt("page lost"))?;
        st.pages[pix].insert_cell(idx, &cell, Some(n))?;
        let lix = st.find(leaf_pgno).ok_or_else(|| corrupt("page lost"))?;
        let ln = st.pages[lix].n_cell;
        st.pages[lix].drop_cell(ln - 1, n_cell_sz, secure)?;
    }
    let mut balanced = false;
    let lix = st
        .find(path.last().expect("path").0)
        .ok_or_else(|| corrupt("page lost"))?;
    if st.pages[lix].n_free * 3 > usable as i64 * 2 {
        balance(st, wp, path, false)?;
        balanced = true;
    }
    if path.len() - 1 > depth {
        path.truncate(depth + 1);
        balance(st, wp, path, false)?;
        balanced = true;
    }
    Ok(was_leaf && !balanced)
}

/// Initialize page `pgno` (just allocated) as an empty b-tree page of type
/// `flags` the way `zeroPage` does: only the header is written.
pub(crate) fn zero_root<P: BtPager>(wp: &mut P, pgno: u32, flags: u8) -> Result<()> {
    let usable = wp.usable_size();
    let secure = wp.secure_delete();
    let slot = wp.edit_page(pgno)?;
    slot.n_free = -1;
    let d = buf_mut(&mut slot.buf);
    // zeroPage, in place.
    let hdr = if pgno == 1 { 100 } else { 0 };
    if d.len() < usable || hdr + 12 > usable {
        return Err(corrupt("page too small"));
    }
    if secure {
        d[hdr..usable].fill(0);
    }
    d[hdr] = flags;
    d[hdr + 1..hdr + 5].fill(0);
    d[hdr + 7] = 0;
    put2(d, hdr + 5, usable & 0xffff);
    if !matches!(flags, 13 | 10 | 2 | 5) {
        return Err(corrupt("bad page type"));
    }
    let first = hdr + if flags & PTF_LEAF == 0 { 12 } else { 8 };
    // The page's free space, known from here on (`MemPage.nFree`).
    slot.n_free = (usable - first) as i64;
    Ok(())
}

/// `PTF_INTKEY|PTF_LEAFDATA|PTF_LEAF`: an empty table b-tree page.
pub(crate) const TABLE_LEAF: u8 = PTF_INTKEY | PTF_LEAFDATA | PTF_LEAF;
/// `PTF_ZERODATA|PTF_LEAF`: an empty index b-tree page.
pub(crate) const INDEX_LEAF: u8 = PTF_ZERODATA | PTF_LEAF;

/// `clearDatabasePage`: free every page below `pgno` and every overflow
/// chain, children before the cells that point to them; then free `pgno`
/// itself (`free_page`) or reset it to an empty leaf of its kind.
pub(crate) fn clear_database_page<P: BtPager>(
    wp: &mut P,
    pgno: u32,
    free_page: bool,
) -> Result<()> {
    clear_page_rec(wp, pgno, free_page, 0)
}

fn clear_page_rec<P: BtPager>(wp: &mut P, pgno: u32, free_page: bool, depth: usize) -> Result<()> {
    if depth >= 20 {
        return Err(corrupt("b-tree too deep"));
    }
    if pgno < 1 || pgno > wp.page_count() {
        return Err(corrupt("page number out of range"));
    }
    let usable = wp.usable_size();
    // What the cells hold, read in place: per cell (in order) its child
    // page (interior pages) and its overflow chain, if any. The children
    // and chains are then freed in SQLite's order: child `i`, then the
    // overflow of cell `i`, ..., then the right child.
    let mut ops: Vec<(u32, Option<(u32, usize)>)> = Vec::new();
    let (leaf, flags, right) = wp.with_page(pgno, |d| -> Result<(bool, u8, u32)> {
        // btreeInitPage, without the free-space computation (which
        // clearDatabasePage does not need).
        let mut p = MemPage::new_raw(pgno, Vec::new(), usable);
        let hdr = p.hdr;
        if usable < 480 || d.len() < usable || hdr + 12 > usable {
            return Err(corrupt("page too small"));
        }
        p.decode_flags(d[hdr])?;
        let co = hdr + 8 + p.child_ptr_size;
        let n_cell = get2(d, hdr + 3);
        if n_cell > (d.len() - 8) / 6 {
            return Err(corrupt("too many cells"));
        }
        let sr = p.size_ref();
        let mask = d.len() - 1;
        for i in 0..n_cell {
            let at = co + 2 * i;
            if at + 2 > usable {
                return Err(corrupt("cell index past page"));
            }
            let pc = get2(d, at) & mask;
            if pc < co || pc + 4 > usable {
                return Err(corrupt("cell offset out of range"));
            }
            let c = &d[pc..usable];
            let ovfl = match sr.fast_size(c) {
                Some(sz) if pc + sz <= usable => None,
                _ => {
                    let info = p.parse_cell(c)?;
                    if pc + info.n_size > usable {
                        return Err(corrupt("cell past page"));
                    }
                    cell_overflow(&info, c, usable)?
                }
            };
            if !p.leaf {
                ops.push((get4(d, pc), ovfl));
            } else if ovfl.is_some() {
                ops.push((0, ovfl));
            }
        }
        let right = if p.leaf { 0 } else { get4(d, hdr + 8) };
        Ok((p.leaf, d[hdr], right))
    })??;
    for (child, ovfl) in ops {
        if !leaf {
            clear_page_rec(wp, child, true, depth + 1)?;
        }
        if let Some((first, n)) = ovfl {
            free_overflow_chain(wp, first, n)?;
        }
    }
    if !leaf {
        clear_page_rec(wp, right, true, depth + 1)?;
    }
    if free_page {
        wp.free_page(pgno)
    } else {
        zero_root(wp, pgno, flags | PTF_LEAF)
    }
}
