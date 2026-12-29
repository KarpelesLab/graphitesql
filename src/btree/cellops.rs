//! Read-only cell-pointer helpers on a single b-tree page (the page-level
//! edit primitives live in [`super::engine`], a port of SQLite's `btree.c`).

use super::page::PageType;
use crate::error::{Error, Result};

#[inline]
fn get2(d: &[u8], at: usize) -> usize {
    ((d[at] as usize) << 8) | d[at + 1] as usize
}

#[cfg_attr(feature = "fuzzcov", track_caller)]
fn corrupt(what: &str) -> Error {
    crate::fuzzcov::corrupt(alloc::format!("btree page: {what}"))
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
