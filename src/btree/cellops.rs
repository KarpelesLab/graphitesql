//! In-place cell edits on a single b-tree page.
//!
//! These are ports of SQLite's page-level primitives in `btree.c`
//! (`insertCell` / `allocateSpace` / `pageFindSlot` / `defragmentPage` /
//! `dropCell` / `freeSpace` / `btreeComputeFreeSpace`). They let the writer
//! add or remove one cell by touching only the cell-pointer array and the
//! bytes of that cell, instead of decoding the whole page into a cell list and
//! re-serializing it. Pages written this way may carry freeblocks and
//! fragmented bytes exactly as SQLite's own pages do; every reader in the crate
//! follows the cell-pointer array, and `PRAGMA integrity_check` accounts for
//! freeblocks/fragments the same way SQLite produces them.
//!
//! When a cell does not fit, [`insert_cell`] reports `false` and leaves the
//! page untouched; the caller then falls back to the balancing path.

use super::page::{PageType, payload_split};
use crate::error::{Error, Result};
use crate::util::varint;

/// The bytes of one cell moved by a rebalance: either borrowed from the page
/// it was read from (a shared, reference-counted page buffer plus a range —
/// no copy) or an owned buffer (a cell being inserted).
#[derive(Clone, Debug)]
pub(crate) enum CellBytes {
    /// A freshly built cell.
    Owned(alloc::vec::Vec<u8>),
    /// `data[start..start + len]` of a page buffer.
    Page {
        data: alloc::rc::Rc<alloc::vec::Vec<u8>>,
        start: usize,
        len: usize,
    },
}

impl CellBytes {
    /// An empty owned cell (a placeholder key).
    pub(crate) fn empty() -> CellBytes {
        CellBytes::Owned(alloc::vec::Vec::new())
    }

    /// The bytes `range` of `page` (which must be in bounds).
    pub(crate) fn of_page(page: &super::page::BtreePage, bytes: &[u8]) -> CellBytes {
        let data = page.data_rc();
        let start = bytes.as_ptr() as usize - data.as_ptr() as usize;
        debug_assert!(start + bytes.len() <= data.len());
        CellBytes::Page {
            data: alloc::rc::Rc::clone(data),
            start,
            len: bytes.len(),
        }
    }
}

impl core::ops::Deref for CellBytes {
    type Target = [u8];
    #[inline]
    fn deref(&self) -> &[u8] {
        match self {
            CellBytes::Owned(v) => v,
            CellBytes::Page { data, start, len } => &data[*start..*start + *len],
        }
    }
}

impl From<alloc::vec::Vec<u8>> for CellBytes {
    fn from(v: alloc::vec::Vec<u8>) -> CellBytes {
        CellBytes::Owned(v)
    }
}

#[inline]
fn get2(d: &[u8], at: usize) -> usize {
    ((d[at] as usize) << 8) | d[at + 1] as usize
}

#[inline]
fn put2(d: &mut [u8], at: usize, v: usize) {
    d[at] = (v >> 8) as u8;
    d[at + 1] = v as u8;
}

fn corrupt(what: &str) -> Error {
    Error::Corrupt(alloc::format!("btree page: {what}"))
}

/// Decode a b-tree page-type flag byte.
pub(crate) fn page_type(b: u8) -> Result<PageType> {
    Ok(match b {
        2 => PageType::InteriorIndex,
        5 => PageType::InteriorTable,
        10 => PageType::LeafIndex,
        13 => PageType::LeafTable,
        _ => return Err(corrupt("invalid page type")),
    })
}

/// B-tree page header length for `kind` (8 for leaves, 12 for interiors).
#[inline]
pub(crate) fn header_len(kind: PageType) -> usize {
    if kind.is_leaf() { 8 } else { 12 }
}

/// Number of cells on the page whose b-tree header starts at `body`.
#[inline]
pub(crate) fn num_cells(d: &[u8], body: usize) -> usize {
    get2(d, body + 3)
}

/// Offset of cell `i` (read from the cell-pointer array), bounds-checked
/// against `usable`.
#[inline]
pub(crate) fn cell_ptr(
    d: &[u8],
    body: usize,
    hdr: usize,
    i: usize,
    usable: usize,
) -> Result<usize> {
    let pc = get2(d, body + hdr + 2 * i);
    if pc >= usable || pc < body + hdr {
        return Err(corrupt("cell offset out of range"));
    }
    Ok(pc)
}

/// The on-page size of the cell at `off` (SQLite's `cellSizePtr`, including
/// the 4-byte minimum), bounds-checked against `usable`.
pub(crate) fn cell_size(d: &[u8], off: usize, kind: PageType, usable: usize) -> Result<usize> {
    let tail = d
        .get(off..usable)
        .ok_or_else(|| corrupt("cell past page"))?;
    let size = match kind {
        PageType::InteriorTable => {
            let (_, n) = varint::decode(tail.get(4..).ok_or_else(|| corrupt("short cell"))?)
                .ok_or_else(|| corrupt("bad varint"))?;
            4 + n
        }
        PageType::LeafTable => {
            let (plen, n1) = varint::decode(tail).ok_or_else(|| corrupt("bad varint"))?;
            let (_, n2) = varint::decode(tail.get(n1..).ok_or_else(|| corrupt("short cell"))?)
                .ok_or_else(|| corrupt("bad varint"))?;
            let (local, ov) = payload_split(kind, usable, plen as usize);
            n1 + n2 + local + if ov { 4 } else { 0 }
        }
        PageType::LeafIndex | PageType::InteriorIndex => {
            let lead = if kind == PageType::InteriorIndex {
                4
            } else {
                0
            };
            let (plen, n1) = varint::decode(tail.get(lead..).ok_or_else(|| corrupt("short cell"))?)
                .ok_or_else(|| corrupt("bad varint"))?;
            let (local, ov) = payload_split(kind, usable, plen as usize);
            lead + n1 + local + if ov { 4 } else { 0 }
        }
    };
    let size = size.max(4);
    if off + size > usable {
        return Err(corrupt("cell extends past usable area"));
    }
    Ok(size)
}

/// The first overflow page of cell `idx` (0 when its payload is all local).
pub(crate) fn cell_overflow(
    d: &[u8],
    body: usize,
    kind: PageType,
    idx: usize,
    usable: usize,
) -> Result<u32> {
    if kind == PageType::InteriorTable {
        return Ok(0);
    }
    let pc = cell_ptr(d, body, header_len(kind), idx, usable)?;
    let lead = if kind == PageType::InteriorIndex {
        4
    } else {
        0
    };
    let (plen, _) = varint::decode(
        d.get(pc + lead..usable)
            .ok_or_else(|| corrupt("short cell"))?,
    )
    .ok_or_else(|| corrupt("bad varint"))?;
    let (_, ov) = payload_split(kind, usable, plen as usize);
    if !ov {
        return Ok(0);
    }
    let end = pc + cell_size(d, pc, kind, usable)?;
    Ok(u32::from_be_bytes([
        d[end - 4],
        d[end - 3],
        d[end - 2],
        d[end - 1],
    ]))
}

/// The cell-content-area start (`0` in the header means 65536), clamped to
/// the usable size: a page written before its file's reserved-bytes value was
/// raised can record a start inside the reserved tail, where no cell may live.
#[inline]
fn content_start(d: &[u8], body: usize, usable: usize) -> usize {
    let v = match get2(d, body + 5) {
        0 => 65536,
        v => v,
    };
    v.min(usable)
}

/// Total free bytes on the page: the unallocated gap, every freeblock, and the
/// fragmented-byte count (SQLite's `btreeComputeFreeSpace`).
pub(crate) fn free_space(d: &[u8], body: usize, kind: PageType, usable: usize) -> Result<usize> {
    let hdr = header_len(kind);
    let n = num_cells(d, body);
    let first_cell = body + hdr + 2 * n;
    let top = content_start(d, body, usable);
    if top < first_cell || top > usable {
        return Err(corrupt("bad cell content start"));
    }
    let mut free = d[body + 7] as usize + top.saturating_sub(first_cell);
    let mut pc = get2(d, body + 1);
    let mut guard = 0;
    while pc != 0 {
        if pc < top || pc + 4 > usable {
            return Err(corrupt("freeblock out of range"));
        }
        let size = get2(d, pc + 2);
        let next = get2(d, pc);
        if next != 0 && next <= pc + size {
            return Err(corrupt("freeblocks out of order"));
        }
        if pc + size > usable {
            return Err(corrupt("freeblock past end"));
        }
        free += size;
        pc = next;
        guard += 1;
        if guard > usable {
            return Err(corrupt("freeblock loop"));
        }
    }
    Ok(free)
}

/// Whether a cell of `len` bytes (plus its pointer) fits on the page.
pub(crate) fn fits(
    d: &[u8],
    body: usize,
    kind: PageType,
    usable: usize,
    len: usize,
) -> Result<bool> {
    Ok(free_space(d, body, kind, usable)? >= len.max(4) + 2)
}

/// Repack every cell against the end of the usable area (cell order kept),
/// clearing the freeblock list and fragment count (SQLite's
/// `defragmentPage`, full-repack branch).
fn defragment(d: &mut [u8], body: usize, kind: PageType, usable: usize) -> Result<()> {
    let hdr = header_len(kind);
    let n = num_cells(d, body);
    let first_cell = body + hdr + 2 * n;
    let tmp: alloc::vec::Vec<u8> = d[..usable].to_vec();
    let mut cbrk = usable;
    for i in 0..n {
        let pc = cell_ptr(&tmp, body, hdr, i, usable)?;
        let size = cell_size(&tmp, pc, kind, usable)?;
        if cbrk < first_cell + size {
            return Err(corrupt("defragment overflow"));
        }
        cbrk -= size;
        d[cbrk..cbrk + size].copy_from_slice(&tmp[pc..pc + size]);
        put2(d, body + hdr + 2 * i, cbrk);
    }
    d[body + 1] = 0;
    d[body + 2] = 0;
    d[body + 7] = 0;
    put2(d, body + 5, if cbrk == 65536 { 0 } else { cbrk });
    d[first_cell..cbrk].fill(0);
    Ok(())
}

/// Find a freeblock slot of at least `nbyte` bytes (SQLite's `pageFindSlot`).
fn find_slot(d: &mut [u8], body: usize, nbyte: usize, usable: usize) -> Result<Option<usize>> {
    let mut addr = body + 1;
    let mut pc = get2(d, addr);
    if nbyte > usable {
        return Ok(None);
    }
    let max_pc = usable - nbyte;
    while pc != 0 && pc <= max_pc {
        let size = get2(d, pc + 2);
        if size >= nbyte {
            let x = size - nbyte;
            if x < 4 {
                if d[body + 7] > 57 {
                    return Ok(None);
                }
                // Unlink the whole slot; the remainder becomes fragment bytes.
                let next = get2(d, pc);
                put2(d, addr, next);
                d[body + 7] += x as u8;
                return Ok(Some(pc));
            }
            if x + pc > max_pc {
                return Err(corrupt("freeblock past end"));
            }
            put2(d, pc + 2, x);
            return Ok(Some(pc + x));
        }
        addr = pc;
        pc = get2(d, pc);
        if pc != 0 && pc <= addr {
            return Err(corrupt("freeblocks out of order"));
        }
    }
    Ok(None)
}

/// Carve `nbyte` bytes for a new cell (SQLite's `allocateSpace`). The caller
/// has verified the total free space suffices.
fn allocate_space(
    d: &mut [u8],
    body: usize,
    kind: PageType,
    nbyte: usize,
    usable: usize,
) -> Result<usize> {
    let hdr = header_len(kind);
    let gap = body + hdr + 2 * num_cells(d, body);
    let mut top = content_start(d, body, usable);
    if gap > top || top > usable {
        return Err(corrupt("bad cell content start"));
    }
    if (d[body + 1] != 0 || d[body + 2] != 0)
        && gap + 2 <= top
        && let Some(pc) = find_slot(d, body, nbyte, usable)?
    {
        if pc <= gap {
            return Err(corrupt("freeblock overlaps pointer array"));
        }
        return Ok(pc);
    }
    if gap + 2 + nbyte > top {
        defragment(d, body, kind, usable)?;
        top = content_start(d, body, usable);
        if gap + 2 + nbyte > top {
            return Err(corrupt("no room after defragment"));
        }
    }
    top -= nbyte;
    put2(d, body + 5, top);
    Ok(top)
}

/// Insert `cell` (complete on-page bytes, including an interior page's 4-byte
/// left-child pointer) as cell number `idx`. Returns `false` — leaving the page
/// untouched — when it does not fit.
pub(crate) fn insert_cell(
    d: &mut [u8],
    body: usize,
    kind: PageType,
    idx: usize,
    cell: &[u8],
    usable: usize,
) -> Result<bool> {
    let sz = cell.len().max(4);
    let n = num_cells(d, body);
    if idx > n {
        return Err(corrupt("insert index out of range"));
    }
    if free_space(d, body, kind, usable)? < sz + 2 {
        return Ok(false);
    }
    let pc = allocate_space(d, body, kind, sz, usable)?;
    d[pc..pc + cell.len()].copy_from_slice(cell);
    d[pc + cell.len()..pc + sz].fill(0);
    let hdr = header_len(kind);
    let ptr = body + hdr + 2 * idx;
    let end = body + hdr + 2 * n;
    d.copy_within(ptr..end, ptr + 2);
    put2(d, ptr, pc);
    put2(d, body + 3, n + 1);
    Ok(true)
}

/// Return `size` bytes at `start` to the page's free space (SQLite's
/// `freeSpace`): inserted into the sorted freeblock list and coalesced with
/// neighbours, or absorbed into the unallocated gap when it borders the cell
/// content area.
fn free_space_at(
    d: &mut [u8],
    body: usize,
    start: usize,
    size: usize,
    usable: usize,
    secure: bool,
) -> Result<()> {
    let mut i_start = start;
    let mut i_end = start + size;
    let mut i_size;
    let mut i_ptr = body + 1;
    let mut i_free = get2(d, i_ptr);
    if i_free != 0 {
        while i_free != 0 && i_free < i_start {
            if i_free <= i_ptr {
                return Err(corrupt("freeblocks out of order"));
            }
            i_ptr = i_free;
            i_free = get2(d, i_ptr);
        }
        if i_free > usable.saturating_sub(4) {
            return Err(corrupt("freeblock past end"));
        }
        let mut n_frag = 0usize;
        if i_free != 0 && i_end + 3 >= i_free {
            if i_end > i_free {
                return Err(corrupt("freeblock overlap"));
            }
            n_frag = i_free - i_end;
            i_end = i_free + get2(d, i_free + 2);
            if i_end > usable {
                return Err(corrupt("freeblock past end"));
            }
            i_free = get2(d, i_free);
        }
        if i_ptr > body + 1 {
            let ptr_end = i_ptr + get2(d, i_ptr + 2);
            if ptr_end + 3 >= i_start {
                if ptr_end > i_start {
                    return Err(corrupt("freeblock overlap"));
                }
                n_frag += i_start - ptr_end;
                i_start = i_ptr;
            }
        }
        if n_frag > d[body + 7] as usize {
            return Err(corrupt("fragment count"));
        }
        d[body + 7] -= n_frag as u8;
    }
    i_size = i_end - i_start;
    if secure {
        d[i_start..i_end].fill(0);
    }
    let x = content_start(d, body, usable);
    if i_start <= x {
        if i_start < x || i_ptr != body + 1 {
            return Err(corrupt("freeblock before content area"));
        }
        put2(d, body + 1, i_free);
        put2(d, body + 5, i_end);
    } else {
        put2(d, i_ptr, i_start);
        put2(d, i_start, i_free);
        if i_size > 0xffff {
            i_size = 0xffff;
        }
        put2(d, i_start + 2, i_size);
    }
    Ok(())
}

/// Remove cell `idx` from the page (SQLite's `dropCell`). The cell's bytes go
/// back to the page's free space; overflow chains are the caller's concern.
pub(crate) fn drop_cell(
    d: &mut [u8],
    body: usize,
    kind: PageType,
    idx: usize,
    usable: usize,
    secure: bool,
) -> Result<()> {
    let hdr = header_len(kind);
    let n = num_cells(d, body);
    if idx >= n {
        return Err(corrupt("drop index out of range"));
    }
    let pc = cell_ptr(d, body, hdr, idx, usable)?;
    let sz = cell_size(d, pc, kind, usable)?;
    free_space_at(d, body, pc, sz, usable, secure)?;
    let ptr = body + hdr + 2 * idx;
    let end = body + hdr + 2 * n;
    d.copy_within(ptr + 2..end, ptr);
    d[end - 2] = 0;
    d[end - 1] = 0;
    if n == 1 {
        // Last cell gone: reset to a pristine empty page.
        d[body + 1] = 0;
        d[body + 2] = 0;
        d[body + 7] = 0;
        put2(d, body + 5, if usable == 65536 { 0 } else { usable });
        put2(d, body + 3, 0);
        if secure {
            d[body + hdr..usable].fill(0);
        }
    } else {
        put2(d, body + 3, n - 1);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;

    fn empty_leaf(usable: usize) -> Vec<u8> {
        let mut d = vec![0u8; usable];
        d[0] = 0x0d;
        put2(&mut d, 5, usable);
        d
    }

    fn table_cell(rowid: u8, len: usize) -> Vec<u8> {
        let mut c = vec![len as u8, rowid];
        c.extend(core::iter::repeat_n(rowid, len));
        c
    }

    #[test]
    fn insert_drop_roundtrip_accounts_free_space() {
        let usable = 512;
        let mut d = empty_leaf(usable);
        let base = free_space(&d, 0, PageType::LeafTable, usable).unwrap();
        assert_eq!(base, usable - 8);
        let mut i = 0u8;
        while insert_cell(
            &mut d,
            0,
            PageType::LeafTable,
            i as usize,
            &table_cell(i, 20),
            usable,
        )
        .unwrap()
        {
            i += 1;
        }
        assert!(i > 10);
        // Drop every other cell, then refill: freeblocks must be reused.
        let n = num_cells(&d, 0);
        let mut k = 0;
        while k < num_cells(&d, 0) {
            drop_cell(&mut d, 0, PageType::LeafTable, k, usable, false).unwrap();
            k += 1;
        }
        assert_eq!(num_cells(&d, 0), n - n.div_ceil(2));
        let mut added = 0;
        while insert_cell(
            &mut d,
            0,
            PageType::LeafTable,
            0,
            &table_cell(99, 20),
            usable,
        )
        .unwrap()
        {
            added += 1;
        }
        assert_eq!(added, n.div_ceil(2));
        // Drop everything: page returns to pristine.
        while num_cells(&d, 0) > 0 {
            drop_cell(&mut d, 0, PageType::LeafTable, 0, usable, false).unwrap();
        }
        assert_eq!(
            free_space(&d, 0, PageType::LeafTable, usable).unwrap(),
            base
        );
    }
}
