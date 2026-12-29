//! Parsing of a single b-tree page: its header, cell pointer array, and cells.
//!
//! A SQLite database is a forest of b-trees, each a tree of pages. There are
//! four page kinds (file-format spec, "B-tree Pages"):
//!
//! * **table leaf** (0x0d) — rows, keyed by 64-bit rowid; cells hold rowid +
//!   payload.
//! * **table interior** (0x05) — navigation; cells hold a left-child pointer +
//!   a rowid separator key. Rows live only in the leaves.
//! * **index leaf** (0x0a) — index entries; cells hold a payload (the key).
//! * **index interior** (0x02) — cells hold a left-child pointer + a payload.
//!   In index trees the interior cells are *real entries*, not just separators.
//!
//! The page header is 8 bytes on leaves, 12 on interior pages (the extra 4 are
//! the right-most child pointer). Offsets in the header and cell-pointer array
//! are measured from the start of the *page*, not the b-tree content area —
//! which matters for page 1, whose content starts 100 bytes in.

use crate::error::Result;
use crate::pager::Page;
use crate::util::varint;
use alloc::format;

/// The kind of a b-tree page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u32)]
pub enum PageType {
    /// Interior index page (0x02).
    InteriorIndex,
    /// Interior table page (0x05).
    InteriorTable,
    /// Leaf index page (0x0a).
    LeafIndex,
    /// Leaf table page (0x0d).
    LeafTable,
}

impl PageType {
    fn from_byte(b: u8) -> Result<PageType> {
        Ok(match b {
            2 => PageType::InteriorIndex,
            5 => PageType::InteriorTable,
            10 => PageType::LeafIndex,
            13 => PageType::LeafTable,
            other => {
                return Err(crate::fuzzcov::corrupt(format!(
                    "invalid b-tree page type {other}"
                )));
            }
        })
    }

    /// Whether this is a leaf (no children).
    #[inline]
    pub fn is_leaf(self) -> bool {
        matches!(self, PageType::LeafIndex | PageType::LeafTable)
    }

    /// Whether this page belongs to a table b-tree (vs. an index b-tree).
    #[inline]
    pub fn is_table(self) -> bool {
        matches!(self, PageType::InteriorTable | PageType::LeafTable)
    }

    fn header_len(self) -> usize {
        if self.is_leaf() { 8 } else { 12 }
    }
}

#[inline]
fn be_u16(buf: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([buf[at], buf[at + 1]])
}

/// `getVarint` of the varint at `data[at..]` as an `i64`, with the one- to
/// three-byte forms (every rowid below 2^21) decoded inline.
#[inline(always)]
fn read_varint_i64(data: &[u8], at: usize) -> Option<i64> {
    let b0 = *data.get(at)?;
    if b0 < 0x80 {
        return Some(b0 as i64);
    }
    let b1 = *data.get(at + 1)?;
    if b1 < 0x80 {
        return Some((((b0 & 0x7f) as i64) << 7) | b1 as i64);
    }
    let b2 = *data.get(at + 2)?;
    if b2 < 0x80 {
        return Some((((b0 & 0x7f) as i64) << 14) | (((b1 & 0x7f) as i64) << 7) | b2 as i64);
    }
    varint::decode_i64(data.get(at..)?).map(|(v, _)| v)
}

/// The integer key of the table cell at `off` in the page bytes `data`
/// (`LEAF`: past the payload-length varint, else past the child pointer).
#[inline(always)]
fn table_cell_key<const LEAF: bool>(data: &[u8], off: usize) -> Option<i64> {
    let cell = data.get(off..)?;
    let at = if LEAF {
        // Skip the payload-length varint (at most 9 bytes).
        let mut j = 0;
        while *cell.get(j)? >= 0x80 {
            j += 1;
            if j == 8 {
                break;
            }
        }
        j + 1
    } else {
        4
    };
    read_varint_i64(cell, at)
}

/// The binary search of [`BtreePage::table_search_bounds`] over the cell
/// pointers `ptrs` (at least one) of a table page.
#[inline(always)]
fn table_search_in<const LEAF: bool>(
    data: &[u8],
    ptrs: &[[u8; 2]],
    int_key: i64,
    bias_right: bool,
) -> Option<TableSearch> {
    let mut lwr: usize = 0;
    let mut upr: usize = ptrs.len() - 1;
    let mut idx: usize = if bias_right { upr } else { upr >> 1 };
    let (mut lo_key, mut hi_key) = (None, None);
    loop {
        let k = table_cell_key::<LEAF>(data, u16::from_be_bytes(*ptrs.get(idx)?) as usize)?;
        if k < int_key {
            lwr = idx + 1;
            lo_key = Some(k);
            if lwr > upr {
                return Some((lwr as i64, idx as i64, -1, lo_key, hi_key));
            }
        } else if k > int_key {
            hi_key = Some(k);
            if idx == lwr {
                // `upr = idx - 1 < lwr`.
                return Some((lwr as i64, idx as i64, 1, lo_key, hi_key));
            }
            upr = idx - 1;
        } else {
            // `lo_key` is cell `lwr - 1`'s only if `idx == lwr`.
            return Some((
                idx as i64,
                idx as i64,
                0,
                lo_key.filter(|_| idx == lwr),
                Some(k),
            ));
        }
        idx = (lwr + upr) >> 1;
    }
}

#[inline]
fn be_u32(buf: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]])
}

/// Read a big-endian `u32` at `at`, returning [`Error::Corrupt`](crate::error::Error::Corrupt) (rather than
/// panicking) when the four bytes would run past the end of `buf`. Used for
/// reads at attacker-controlled cell offsets.
#[inline]
fn be_u32_checked(buf: &[u8], at: usize) -> Result<u32> {
    let bytes = buf
        .get(at..at + 4)
        .ok_or_else(|| crate::fuzzcov::corrupt("4-byte read past end of page".into()))?;
    Ok(u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
}

/// How a cell's payload is split between this page and overflow pages.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Payload {
    /// Total payload length in bytes (across all overflow pages).
    pub total_len: usize,
    /// Offset within the *page bytes* where the local payload begins.
    pub local_offset: usize,
    /// Number of payload bytes stored locally on this page.
    pub local_len: usize,
    /// First overflow page number, or 0 if the payload fits locally.
    pub overflow: u32,
}

/// A parsed table-leaf cell.
#[derive(Debug, Clone, Copy)]
pub struct TableLeafCell {
    /// The row's integer key.
    pub rowid: i64,
    /// Where the row record lives.
    pub payload: Payload,
}

/// A parsed index cell (leaf or interior).
#[derive(Debug, Clone, Copy)]
pub struct IndexCell {
    /// Left child page (0 for leaf cells).
    pub left_child: u32,
    /// Where the index-key record lives.
    pub payload: Payload,
}

/// The result of [`BtreePage::table_search_bounds`]: `(lwr, idx, c)` as
/// for [`BtreePage::table_search`], then the keys of cells `lwr - 1` and
/// `lwr` when the search compared them.
pub type TableSearch = (i64, i64, i32, Option<i64>, Option<i64>);

/// A parsed b-tree page, borrowing the underlying [`Page`] bytes (cheaply, via
/// the page's reference-counted buffer).
#[derive(Debug, Clone)]
///
/// The header fields are word-sized: the struct is moved by whole words, so
/// a read of it never straddles narrower writes (which defeats
/// store-to-load forwarding).
pub struct BtreePage {
    page: Page,
    page_type: PageType,
    /// 100 on page 1, else 0.
    body_offset: u32,
    num_cells: u32,
    right_pointer: u32,
}

impl BtreePage {
    /// Parse the b-tree header of `page`.
    #[inline]
    pub fn parse(page: Page) -> Result<BtreePage> {
        let body = page.body_offset();
        let data = page.data();
        // The well-formed case first, with the header read in one go.
        if let Some(h) = data.get(body..body + 12) {
            let (page_type, leaf) = match h[0] {
                2 => (PageType::InteriorIndex, false),
                5 => (PageType::InteriorTable, false),
                10 => (PageType::LeafIndex, true),
                13 => (PageType::LeafTable, true),
                _ => return Self::parse_slow(page),
            };
            let num_cells = u16::from_be_bytes([h[3], h[4]]) as usize;
            let right_pointer = if leaf {
                0
            } else {
                u32::from_be_bytes([h[8], h[9], h[10], h[11]])
            };
            return Ok(BtreePage {
                page,
                page_type,
                body_offset: body as u32,
                num_cells: num_cells as u32,
                right_pointer,
            });
        }
        Self::parse_slow(page)
    }

    /// [`parse`](Self::parse) of a well-formed page of a table (`table`) or
    /// index b-tree: `None` for any other page (whose error `parse`, or the
    /// caller's kind check, then reports). Returning an `Option` (which
    /// needs no tag) rather than a `Result` keeps the page in registers.
    #[inline(always)]
    pub fn parse_kind(page: Page, table: bool) -> Option<BtreePage> {
        let body = page.body_offset();
        let data = page.data();
        let h = data.get(body..body + 12)?;
        cov!(h[0] as u32 | (table as u32) << 8 | ((body != 0) as u32) << 9);
        let (page_type, leaf) = match (h[0], table) {
            (2, false) => (PageType::InteriorIndex, false),
            (5, true) => (PageType::InteriorTable, false),
            (10, false) => (PageType::LeafIndex, true),
            (13, true) => (PageType::LeafTable, true),
            _ => return None,
        };
        let num_cells = u16::from_be_bytes([h[3], h[4]]) as usize;
        let right_pointer = if leaf {
            0
        } else {
            u32::from_be_bytes([h[8], h[9], h[10], h[11]])
        };
        Some(BtreePage {
            page,
            page_type,
            body_offset: body as u32,
            num_cells: num_cells as u32,
            right_pointer,
        })
    }

    /// [`parse`](Self::parse) of a malformed (or tiny) page.
    #[cold]
    #[inline(never)]
    fn parse_slow(page: Page) -> Result<BtreePage> {
        let body = page.body_offset();
        let data = page.data();
        if body + 8 > data.len() {
            return Err(crate::fuzzcov::corrupt(
                "page too small for b-tree header".into(),
            ));
        }
        cov!(data[body]);
        let page_type = PageType::from_byte(data[body])?;
        if body + page_type.header_len() > data.len() {
            return Err(crate::fuzzcov::corrupt(
                "page too small for interior header".into(),
            ));
        }
        let num_cells = be_u16(data, body + 3) as usize;
        let right_pointer = if page_type.is_leaf() {
            0
        } else {
            be_u32(data, body + 8)
        };
        Ok(BtreePage {
            page,
            page_type,
            body_offset: body as u32,
            num_cells: num_cells as u32,
            right_pointer,
        })
    }

    /// This page's type.
    #[inline]
    pub fn page_type(&self) -> PageType {
        self.page_type
    }

    /// Number of cells on this page.
    #[inline]
    pub fn num_cells(&self) -> usize {
        self.num_cells as usize
    }

    /// The right-most child pointer (interior pages only; 0 on leaves).
    #[inline]
    pub fn right_pointer(&self) -> u32 {
        self.right_pointer
    }

    /// This page's number in the database file.
    #[inline]
    pub fn number(&self) -> u32 {
        self.page.number()
    }

    /// Offset of the b-tree header (100 on page 1, else 0).
    pub fn body_offset(&self) -> usize {
        self.body_offset as usize
    }

    /// The raw page bytes.
    #[inline]
    pub fn data(&self) -> &[u8] {
        self.page.data()
    }

    /// Whether `self` and `other` share the same page buffer (the same
    /// snapshot of the same page).
    #[inline]
    pub fn same_page(&self, other: &BtreePage) -> bool {
        self.page.same_buffer(&other.page)
    }

    /// The identity of the page's buffer (see [`Page::buffer_id`]).
    #[inline]
    pub(crate) fn buffer_id(&self) -> usize {
        self.page.buffer_id()
    }

    /// Byte offset of cell `i` within the page.
    fn cell_offset(&self, i: usize) -> Result<usize> {
        if i >= (self.num_cells as usize) {
            return Err(crate::fuzzcov::corrupt(format!(
                "cell index {i} out of range (num_cells={})",
                (self.num_cells as usize)
            )));
        }
        let ptr = (self.body_offset as usize) + self.page_type.header_len() + 2 * i;
        let data = self.data();
        if ptr + 2 > data.len() {
            return Err(crate::fuzzcov::corrupt(
                "cell pointer past end of page".into(),
            ));
        }
        let off = be_u16(data, ptr) as usize;
        if off >= data.len() {
            return Err(crate::fuzzcov::corrupt(
                "cell offset past end of page".into(),
            ));
        }
        Ok(off)
    }

    /// The child pointer to descend at position `i`: the left child of cell `i`
    /// for `i < num_cells`, or the right-most pointer for `i == num_cells`.
    /// Interior pages only.
    pub fn child_pointer(&self, i: usize) -> Result<u32> {
        if self.page_type.is_leaf() {
            return Err(crate::fuzzcov::corrupt(
                "child pointer requested on a leaf page".into(),
            ));
        }
        if i >= (self.num_cells as usize) {
            return Ok(self.right_pointer);
        }
        let off = self.cell_offset(i)?;
        be_u32_checked(self.data(), off)
    }

    /// [`child_pointer`](Self::child_pointer) of an interior page, `None`
    /// for a leaf or a malformed cell (the caller then asks
    /// `child_pointer` for the error).
    #[inline(always)]
    pub fn child_pgno(&self, i: usize) -> Option<u32> {
        if self.page_type.is_leaf() {
            return None;
        }
        if i >= (self.num_cells as usize) {
            return Some(self.right_pointer);
        }
        let data = self.data();
        let ptr = (self.body_offset as usize) + 12 + 2 * i;
        let p = data.get(ptr..ptr + 2)?;
        let off = u16::from_be_bytes([p[0], p[1]]) as usize;
        let b = data.get(off..off + 4)?;
        Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
    }

    /// The rowid separator key of interior-table cell `i`.
    pub fn table_interior_key(&self, i: usize) -> Result<i64> {
        if self.page_type != PageType::InteriorTable {
            return Err(crate::fuzzcov::corrupt(
                "interior-table key on non-interior page".into(),
            ));
        }
        let off = self.cell_offset(i)?;
        // Layout: 4-byte left child, then varint rowid.
        let data = self.data();
        let key_off = off
            .checked_add(4)
            .filter(|&e| e <= data.len())
            .ok_or_else(|| crate::fuzzcov::corrupt("interior cell past end of page".into()))?;
        let (rowid, _) = varint::decode_i64(&data[key_off..])
            .ok_or_else(|| crate::fuzzcov::corrupt("truncated interior cell rowid".into()))?;
        Ok(rowid)
    }

    /// Parse table-leaf cell `i`, given the database's usable page size.
    pub fn table_leaf_cell(&self, i: usize, usable: usize) -> Result<TableLeafCell> {
        if self.page_type != PageType::LeafTable {
            return Err(crate::fuzzcov::corrupt(
                "table-leaf cell on non-table-leaf page".into(),
            ));
        }
        let off = self.cell_offset(i)?;
        let data = self.data();
        // Layout: varint payload length, varint rowid, then payload.
        let (plen, n1) = varint::decode(&data[off..])
            .ok_or_else(|| crate::fuzzcov::corrupt("truncated leaf payload length".into()))?;
        let (rowid, n2) = varint::decode_i64(&data[off + n1..])
            .ok_or_else(|| crate::fuzzcov::corrupt("truncated leaf rowid".into()))?;
        let payload_start = off + n1 + n2;
        let payload = self.payload_at(payload_start, plen as usize, usable)?;
        Ok(TableLeafCell { rowid, payload })
    }

    /// Just the rowid of table-leaf cell `i` — skips the payload bookkeeping of
    /// [`table_leaf_cell`](Self::table_leaf_cell), for binary-search seeks.
    pub fn table_leaf_rowid(&self, i: usize) -> Result<i64> {
        if self.page_type != PageType::LeafTable {
            return Err(crate::fuzzcov::corrupt(
                "table-leaf cell on non-table-leaf page".into(),
            ));
        }
        let off = self.cell_offset(i)?;
        let data = self.data();
        let (_, n1) = varint::decode(&data[off..])
            .ok_or_else(|| crate::fuzzcov::corrupt("truncated leaf payload length".into()))?;
        let (rowid, _) = varint::decode_i64(data.get(off + n1..).unwrap_or(&[]))
            .ok_or_else(|| crate::fuzzcov::corrupt("truncated leaf rowid".into()))?;
        Ok(rowid)
    }

    /// The raw bytes of table-leaf cell `i`, including any 4-byte overflow
    /// pointer. Used by the writer to move cells between pages while preserving
    /// their overflow chains.
    pub fn raw_table_leaf_cell(&self, i: usize, usable: usize) -> Result<&[u8]> {
        if self.page_type != PageType::LeafTable {
            return Err(crate::fuzzcov::corrupt(
                "raw table-leaf cell on non-table-leaf page".into(),
            ));
        }
        let off = self.cell_offset(i)?;
        let data = self.data();
        let (plen, n1) = varint::decode(&data[off..])
            .ok_or_else(|| crate::fuzzcov::corrupt("truncated leaf payload length".into()))?;
        let (_, n2) = varint::decode_i64(&data[off + n1..])
            .ok_or_else(|| crate::fuzzcov::corrupt("truncated leaf rowid".into()))?;
        let (local_len, has_overflow) = payload_split(self.page_type, usable, plen as usize);
        let len = n1 + n2 + local_len + if has_overflow { 4 } else { 0 };
        if off + len > data.len() {
            return Err(crate::fuzzcov::corrupt(
                "leaf cell extends past page".into(),
            ));
        }
        Ok(&data[off..off + len])
    }

    /// The raw "record cell" bytes of index cell `i`: the `varint(len)` + local
    /// payload (+ overflow pointer), i.e. everything after the optional 4-byte
    /// left-child pointer. Used by the writer to move index entries between pages.
    #[inline]
    pub fn raw_index_record_cell(&self, i: usize, usable: usize) -> Result<&[u8]> {
        match self.raw_index_record_cell_local(i, usable) {
            Some(r) => Ok(r),
            None => self.raw_index_record_cell_checked(i, usable),
        }
    }

    /// The fast path of [`raw_index_record_cell`](Self::raw_index_record_cell):
    /// a cell whose payload length is a one-byte varint and that has no
    /// overflow (the record cell is then the length byte plus the payload).
    /// `None` otherwise, or when anything is out of bounds (the checked path
    /// then reports it).
    #[inline]
    fn raw_index_record_cell_local(&self, i: usize, usable: usize) -> Option<&[u8]> {
        if i >= (self.num_cells as usize) {
            return None;
        }
        let interior = match self.page_type {
            PageType::InteriorIndex => true,
            PageType::LeafIndex => false,
            _ => return None,
        };
        let data = self.data();
        let ptr = (self.body_offset as usize) + if interior { 12 } else { 8 } + 2 * i;
        let off = be_u16(data.get(ptr..ptr + 2)?, 0) as usize;
        let key_off = off + if interior { 4 } else { 0 };
        let plen = *data.get(key_off)? as usize;
        // A one-byte length below an index page's maxLocal: no overflow.
        if plen >= 0x80 || plen > (usable.saturating_sub(12) * 64 / 255).saturating_sub(23) {
            return None;
        }
        data.get(key_off..key_off + 1 + plen)
    }

    /// [`raw_index_record_cell`](Self::raw_index_record_cell) of any cell,
    /// with every check.
    #[cold]
    #[inline(never)]
    fn raw_index_record_cell_checked(&self, i: usize, usable: usize) -> Result<&[u8]> {
        if self.page_type.is_table() {
            return Err(crate::fuzzcov::corrupt(
                "index record cell on a table page".into(),
            ));
        }
        let off = self.cell_offset(i)?;
        let data = self.data();
        let key_off = if self.page_type == PageType::InteriorIndex {
            off + 4
        } else {
            off
        };
        let key_bytes = data
            .get(key_off..)
            .ok_or_else(|| crate::fuzzcov::corrupt("index cell key past end of page".into()))?;
        let (plen, n1) = varint::decode(key_bytes)
            .ok_or_else(|| crate::fuzzcov::corrupt("truncated index payload length".into()))?;
        let (local_len, has_overflow) = payload_split(self.page_type, usable, plen as usize);
        let len = n1 + local_len + if has_overflow { 4 } else { 0 };
        if key_off + len > data.len() {
            return Err(crate::fuzzcov::corrupt(
                "index cell extends past page".into(),
            ));
        }
        Ok(&data[key_off..key_off + len])
    }

    /// Parse index cell `i` (works for both leaf and interior index pages).
    pub fn index_cell(&self, i: usize, usable: usize) -> Result<IndexCell> {
        if self.page_type.is_table() {
            return Err(crate::fuzzcov::corrupt("index cell on a table page".into()));
        }
        let off = self.cell_offset(i)?;
        let data = self.data();
        let (left_child, key_off) = if self.page_type == PageType::InteriorIndex {
            (be_u32_checked(data, off)?, off + 4)
        } else {
            (0, off)
        };
        let key_bytes = data
            .get(key_off..)
            .ok_or_else(|| crate::fuzzcov::corrupt("index cell key past end of page".into()))?;
        let (plen, n1) = varint::decode(key_bytes)
            .ok_or_else(|| crate::fuzzcov::corrupt("truncated index payload length".into()))?;
        let payload = self.payload_at(key_off + n1, plen as usize, usable)?;
        Ok(IndexCell {
            left_child,
            payload,
        })
    }

    /// The local record bytes of index cell `i` when the whole payload is on
    /// this page (the binary-search hot path of an index seek). `None` when
    /// the cell spills to overflow pages or is malformed: the caller then
    /// takes [`index_cell`](Self::index_cell), which reports the details.
    #[inline]
    pub fn index_cell_local(&self, i: usize, usable: usize) -> Option<&[u8]> {
        if i >= (self.num_cells as usize) {
            return None;
        }
        let data = self.data();
        let interior = self.page_type == PageType::InteriorIndex;
        let ptr = (self.body_offset as usize) + if interior { 12 } else { 8 } + 2 * i;
        let off = be_u16(data.get(ptr..ptr + 2)?, 0) as usize;
        let key_off = off + if interior { 4 } else { 0 };
        let b0 = *data.get(key_off)?;
        let (plen, n1) = if b0 < 0x80 {
            (b0 as usize, 1)
        } else {
            let (v, n) = varint::decode(data.get(key_off..)?)?;
            (v as usize, n)
        };
        // maxLocal of an index page (`payload_split`): no overflow below it.
        if plen > (usable.saturating_sub(12) * 64 / 255).saturating_sub(23) {
            return None;
        }
        let start = key_off + n1;
        data.get(start..start + plen)
    }

    /// `maxLocal` of an index page for `usable` bytes per page: a cell with
    /// a payload this long or shorter has no overflow.
    #[inline]
    pub fn index_max_local(usable: usize) -> usize {
        (usable.saturating_sub(12) * 64 / 255).saturating_sub(23)
    }

    /// [`index_cell_local`](Self::index_cell_local) with the page's
    /// `maxLocal` computed by the caller (the probes of a binary search):
    /// `findCellPastPtr` plus the one- and two-byte payload-size forms of
    /// `sqlite3BtreeIndexMoveto`.
    #[inline(always)]
    pub fn index_cell_local_ml(&self, i: usize, max_local: usize) -> Option<&[u8]> {
        if i >= (self.num_cells as usize) {
            return None;
        }
        let data = self.data();
        let interior = self.page_type == PageType::InteriorIndex;
        let ptr = (self.body_offset as usize) + if interior { 12 } else { 8 } + 2 * i;
        let p = data.get(ptr..ptr + 2)?;
        let off = u16::from_be_bytes([p[0], p[1]]) as usize;
        let key_off = off + if interior { 4 } else { 0 };
        let b0 = *data.get(key_off)?;
        let (plen, n1) = if b0 < 0x80 {
            (b0 as usize, 1)
        } else {
            let b1 = *data.get(key_off + 1)?;
            if b1 < 0x80 {
                ((((b0 & 0x7f) as usize) << 7) | b1 as usize, 2)
            } else {
                let (v, n) = varint::decode(data.get(key_off..)?)?;
                (v as usize, n)
            }
        };
        if plen > max_local {
            return None;
        }
        let start = key_off + n1;
        data.get(start..start + plen)
    }

    /// The record of the index cell whose key starts at `key_off` in the
    /// page bytes `data` (past an interior cell's child pointer), when it
    /// has no overflow (no longer than `max_local`): the body of
    /// [`index_cell_local_ml`](Self::index_cell_local_ml) after the cell
    /// pointer lookup.
    #[inline(always)]
    pub fn local_index_record(data: &[u8], key_off: usize, max_local: usize) -> Option<&[u8]> {
        let b0 = *data.get(key_off)?;
        let (plen, n1) = if b0 < 0x80 {
            (b0 as usize, 1)
        } else {
            let b1 = *data.get(key_off + 1)?;
            if b1 < 0x80 {
                ((((b0 & 0x7f) as usize) << 7) | b1 as usize, 2)
            } else {
                let (v, n) = varint::decode(data.get(key_off..)?)?;
                (v as usize, n)
            }
        };
        if plen > max_local {
            return None;
        }
        let start = key_off + n1;
        data.get(start..start + plen)
    }

    /// The binary search of `sqlite3BtreeTableMoveto` over this table page
    /// (leaf or interior) for `int_key`, starting at the last cell when
    /// `bias_right`: `(lwr, idx, c)` where `idx` is the last cell probed and
    /// `c` the sign of (its key - `int_key`) negated as in C (`-1`: the
    /// cell's key is smaller, `1`: larger, `0`: equal, with `lwr == idx`).
    /// `None` on an index or empty page or a malformed cell (the checked
    /// accessors then report it).
    #[inline]
    pub fn table_search(&self, int_key: i64, bias_right: bool) -> Option<(i64, i64, i32)> {
        self.table_search_bounds(int_key, bias_right)
            .map(|(lwr, idx, c, _, _)| (lwr, idx, c))
    }

    /// [`table_search`](Self::table_search), also returning the keys of
    /// cells `lwr - 1` and `lwr` when the search compared them (`None`
    /// otherwise; always known when `0 < lwr`, resp. `lwr < nCell`, unless
    /// the key was found): on an interior page, child `lwr` holds the keys
    /// in `(key[lwr - 1], key[lwr]]`.
    #[inline(always)]
    pub fn table_search_bounds(&self, int_key: i64, bias_right: bool) -> Option<TableSearch> {
        let leaf = match self.page_type {
            PageType::LeafTable => true,
            PageType::InteriorTable => false,
            _ => return None,
        };
        let n = self.num_cells as usize;
        if n == 0 {
            return None;
        }
        let data = self.data();
        let base = (self.body_offset as usize) + if leaf { 8 } else { 12 };
        let ptrs = data.get(base..base + 2 * n)?.as_chunks::<2>().0;
        if leaf {
            table_search_in::<true>(data, ptrs, int_key, bias_right)
        } else {
            table_search_in::<false>(data, ptrs, int_key, bias_right)
        }
    }

    /// The integer key of cell `i` of a table page (the rowid of a leaf cell,
    /// the separator of an interior cell): the unchecked-shape fast path of
    /// [`table_leaf_rowid`](Self::table_leaf_rowid) /
    /// [`table_interior_key`](Self::table_interior_key) for binary searches.
    /// `None` on an index page or a malformed cell (the checked functions
    /// then report it).
    #[inline]
    pub fn table_key(&self, i: usize) -> Option<i64> {
        if i >= (self.num_cells as usize) {
            return None;
        }
        let data = self.data();
        let (hdr, leaf) = match self.page_type {
            PageType::LeafTable => (8, true),
            PageType::InteriorTable => (12, false),
            _ => return None,
        };
        let ptr = (self.body_offset as usize) + hdr + 2 * i;
        let off = be_u16(data.get(ptr..ptr + 2)?, 0) as usize;
        if off >= data.len() {
            return None;
        }
        let mut at = off;
        if leaf {
            // Skip the payload-length varint (most often one or two bytes).
            let b0 = *data.get(at)?;
            if b0 < 0x80 {
                at += 1;
            } else if *data.get(at + 1)? < 0x80 {
                at += 2;
            } else {
                let mut n = 2;
                loop {
                    let b = *data.get(at + n)?;
                    n += 1;
                    if b < 0x80 || n == 9 {
                        break;
                    }
                }
                at += n;
            }
        } else {
            at += 4;
        }
        read_varint_i64(data, at)
    }

    /// The [`Payload`] of cell `i` of a table-leaf or index page when it has
    /// no overflow (the common case of reading a row). `None` when it spills
    /// or is malformed (or on an interior-table page): the caller then takes
    /// the checked [`table_leaf_cell`](Self::table_leaf_cell) /
    /// [`index_cell`](Self::index_cell) path.
    #[inline(always)]
    pub fn local_payload(&self, i: usize, usable: usize) -> Option<Payload> {
        if i >= (self.num_cells as usize) {
            return None;
        }
        let data = self.data();
        let (hdr, skip, max_local) = match self.page_type {
            PageType::LeafTable => (8, 0, usable.saturating_sub(35)),
            PageType::LeafIndex => (
                8,
                0,
                (usable.saturating_sub(12) * 64 / 255).saturating_sub(23),
            ),
            PageType::InteriorIndex => (
                12,
                4,
                (usable.saturating_sub(12) * 64 / 255).saturating_sub(23),
            ),
            PageType::InteriorTable => return None,
        };
        let ptr = (self.body_offset as usize) + hdr + 2 * i;
        let mut at = be_u16(data.get(ptr..ptr + 2)?, 0) as usize + skip;
        let b0 = *data.get(at)?;
        let plen = if b0 < 0x80 {
            at += 1;
            b0 as usize
        } else {
            let (v, n) = varint::decode(data.get(at..)?)?;
            at += n;
            v as usize
        };
        if self.page_type == PageType::LeafTable {
            // Skip the rowid varint: it ends at the first byte below 0x80
            // (or after nine bytes), found eight bytes at a time.
            match data.get(at..at + 8) {
                Some(w) => {
                    let x = u64::from_le_bytes([w[0], w[1], w[2], w[3], w[4], w[5], w[6], w[7]]);
                    let ends = !x & 0x8080_8080_8080_8080;
                    at += if ends == 0 {
                        9
                    } else {
                        (ends.trailing_zeros() / 8 + 1) as usize
                    };
                }
                None => {
                    let mut n = 0;
                    loop {
                        let b = *data.get(at + n)?;
                        n += 1;
                        if b < 0x80 || n == 9 {
                            break;
                        }
                    }
                    at += n;
                }
            }
        }
        if plen > max_local || at + plen > data.len() {
            return None;
        }
        Some(Payload {
            total_len: plen,
            local_offset: at,
            local_len: plen,
            overflow: 0,
        })
    }

    /// For an interior page: the byte offset within the page of the 4-byte child
    /// pointer for child position `i` (`i < num_cells` → the cell's left child;
    /// `i == num_cells` → the page header's right-most child pointer). Used by the
    /// auto-vacuum relocator to rewrite a parent's pointer to a moved child page.
    pub fn child_pointer_offset(&self, i: usize) -> Result<usize> {
        if self.page_type.is_leaf() {
            return Err(crate::fuzzcov::corrupt(
                "child pointer offset requested on a leaf page".into(),
            ));
        }
        if i >= (self.num_cells as usize) {
            // Right-most child pointer lives at body_offset + 8.
            return Ok((self.body_offset as usize) + 8);
        }
        self.cell_offset(i)
    }

    /// For a cell that owns an overflow chain, the byte offset within the page of
    /// the 4-byte "first overflow page" pointer at the tail of its local payload.
    /// Returns `None` if the cell has no overflow chain. Used by the relocator to
    /// rewrite an `Overflow1` holder's link to a moved overflow page.
    pub fn cell_overflow_offset(&self, i: usize, usable: usize) -> Result<Option<usize>> {
        let payload = match self.page_type {
            PageType::LeafTable => self.table_leaf_cell(i, usable)?.payload,
            PageType::LeafIndex | PageType::InteriorIndex => self.index_cell(i, usable)?.payload,
            PageType::InteriorTable => return Ok(None),
        };
        if payload.overflow == 0 {
            Ok(None)
        } else {
            Ok(Some(payload.local_offset + payload.local_len))
        }
    }

    /// Compute the [`Payload`] descriptor for a payload of `total` bytes whose
    /// local portion begins at `payload_start` within the page.
    fn payload_at(&self, payload_start: usize, total: usize, usable: usize) -> Result<Payload> {
        let (local_len, has_overflow) = payload_split(self.page_type, usable, total);
        let data = self.data();
        let need = payload_start + local_len + if has_overflow { 4 } else { 0 };
        if need > data.len() {
            return Err(crate::fuzzcov::corrupt(
                "cell payload past end of page".into(),
            ));
        }
        let overflow = if has_overflow {
            be_u32(data, payload_start + local_len)
        } else {
            0
        };
        Ok(Payload {
            total_len: total,
            local_offset: payload_start,
            local_len,
            overflow,
        })
    }
}

/// How many payload bytes are stored on the page itself, and whether any spill
/// onto overflow pages. Implements the spill algorithm from the file-format
/// spec ("the initial portion of the payload that does not spill to overflow").
pub(crate) fn payload_split(page_type: PageType, usable: usize, p: usize) -> (usize, bool) {
    // Saturating arithmetic throughout: on a *valid* database `usable` is always
    // at least 480 (page size >= 512), so every subtraction below is identical to
    // plain `-`. On a *corrupt* header `usable` can be tiny, which would otherwise
    // underflow these `usize` subtractions and panic; saturating keeps the reader
    // returning an `Err` from the surrounding bounds checks instead of crashing.
    // Maximum bytes of payload kept locally before overflow is used.
    let max_local = match page_type {
        PageType::LeafTable => usable.saturating_sub(35),
        PageType::LeafIndex | PageType::InteriorIndex => {
            (usable.saturating_sub(12) * 64 / 255).saturating_sub(23)
        }
        // Interior table cells carry no payload; never called.
        PageType::InteriorTable => return (0, false),
    };
    if p <= max_local {
        return (p, false);
    }
    let min_local = (usable.saturating_sub(12) * 32 / 255).saturating_sub(23);
    // `usable - 4` is the overflow-page payload capacity; guard the modulus so a
    // corrupt `usable <= 4` cannot divide by zero.
    let span = usable.saturating_sub(4).max(1);
    let k = min_local + p.saturating_sub(min_local) % span;
    let local = if k <= max_local { k } else { min_local };
    (local, true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_split_no_overflow_when_small() {
        // 4096 usable, table leaf: max_local = 4061. A 100-byte payload is local.
        let (local, ov) = payload_split(PageType::LeafTable, 4096, 100);
        assert_eq!((local, ov), (100, false));
    }

    #[test]
    fn payload_split_overflow_for_large_table_leaf() {
        let usable = 4096;
        let p = 20000;
        let (local, ov) = payload_split(PageType::LeafTable, usable, p);
        assert!(ov);
        // local must be within [min_local, max_local].
        let max_local = usable - 35;
        let min_local = (usable - 12) * 32 / 255 - 23;
        assert!(local >= min_local && local <= max_local);
        // The K formula keeps (p - local) a multiple of (usable-4) so the tail
        // fills whole overflow pages — verify the residue rule held.
        let k = min_local + (p - min_local) % (usable - 4);
        let expect = if k <= max_local { k } else { min_local };
        assert_eq!(local, expect);
    }
}
