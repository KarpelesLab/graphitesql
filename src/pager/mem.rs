//! The page store of the b-tree writer, and a memory-only one for
//! ephemeral tables.
//!
//! The b-tree layer (`crate::btree::engine` and the VM cursors' writes)
//! edits pages through [`BtPager`]: the write pager of a database
//! ([`WritePager`], with its journal, savepoint undo logs, locks and page
//! cache) or a [`MemPager`], the private database of one ephemeral table
//! (`OP_OpenEphemeral`). SQLite keeps an ephemeral table in a temporary
//! database whose pages stay in its page cache; nothing of it is ever
//! visible, so the [`MemPager`] keeps the pages in a vector indexed by page
//! number and nothing else: no journal, no undo copies, no locks, no
//! eviction.

use super::overlay::StagedPage;
use super::write::{AutoVacuum, WritePager, fresh_epoch};
use super::{Page, PageSource};
use crate::error::{Error, Result};
use crate::format::DatabaseHeader;
use crate::format::header::TextEncoding;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;

/// What the b-tree writer needs of a pager.
pub(crate) trait BtPager: PageSource {
    /// Mutable access to page `number` for an in-place edit.
    fn page_mut(&mut self, number: u32) -> Result<&mut Vec<u8>>;
    /// Run `f` over the current bytes of page `number`.
    fn with_page<R>(&self, number: u32, f: impl FnOnce(&[u8]) -> R) -> Result<R>;
    /// The current image of page `number`, shared.
    fn page_rc(&self, number: u32) -> Result<Rc<Vec<u8>>>;
    /// Page `number` for an in-place edit, with the free space the b-tree
    /// layer last recorded for it (see [`WritePager::edit_page`]).
    fn edit_page(&mut self, number: u32) -> Result<&mut StagedPage>;
    /// The free space last recorded for page `number`, -1 when unknown.
    fn free_hint(&self, number: u32) -> i64;
    /// Record `n_free` as the free space of page `number`.
    fn set_free_hint(&mut self, number: u32, n_free: i64);
    /// A counter bumped by every change to the pages.
    fn overlay_generation(&self) -> u64;
    /// Report that the changes since generation `before` were one write to
    /// the b-tree rooted at `root` (see [`PageSource::btree_epoch`]).
    fn note_btree_write(&mut self, root: u32, before: u64);
    /// `PRAGMA secure_delete`.
    fn secure_delete(&self) -> bool;
    /// The auto-vacuum mode.
    fn auto_vacuum(&self) -> AutoVacuum;
    /// Return page `number` to the freelist.
    fn free_page(&mut self, number: u32) -> Result<()>;
    /// Allocate a page.
    fn allocate_page(&mut self) -> Result<u32>;
    /// Allocate a page, preferring one close to `nearby`.
    fn allocate_page_near(&mut self, nearby: u32) -> Result<u32>;
    /// Allocate the root page of a new b-tree.
    fn allocate_root_page(&mut self) -> Result<u32>;
    /// Hand back the bytes of page `number` taken out of a
    /// [`page_mut`](Self::page_mut) borrow.
    fn put_back_page(&mut self, number: u32, data: Vec<u8>) -> Result<()>;
}

impl BtPager for WritePager {
    #[inline(always)]
    fn page_mut(&mut self, number: u32) -> Result<&mut Vec<u8>> {
        WritePager::page_mut(self, number)
    }
    #[inline(always)]
    fn with_page<R>(&self, number: u32, f: impl FnOnce(&[u8]) -> R) -> Result<R> {
        WritePager::with_page(self, number, f)
    }
    #[inline(always)]
    fn page_rc(&self, number: u32) -> Result<Rc<Vec<u8>>> {
        WritePager::page_rc(self, number)
    }
    #[inline(always)]
    fn edit_page(&mut self, number: u32) -> Result<&mut StagedPage> {
        WritePager::edit_page(self, number)
    }
    #[inline(always)]
    fn free_hint(&self, number: u32) -> i64 {
        WritePager::free_hint(self, number)
    }
    #[inline(always)]
    fn set_free_hint(&mut self, number: u32, n_free: i64) {
        WritePager::set_free_hint(self, number, n_free)
    }
    #[inline(always)]
    fn overlay_generation(&self) -> u64 {
        WritePager::overlay_generation(self)
    }
    #[inline(always)]
    fn note_btree_write(&mut self, root: u32, before: u64) {
        WritePager::note_btree_write(self, root, before)
    }
    #[inline(always)]
    fn secure_delete(&self) -> bool {
        WritePager::secure_delete(self)
    }
    #[inline(always)]
    fn auto_vacuum(&self) -> AutoVacuum {
        WritePager::auto_vacuum(self)
    }
    #[inline(always)]
    fn free_page(&mut self, number: u32) -> Result<()> {
        WritePager::free_page(self, number)
    }
    #[inline(always)]
    fn allocate_page(&mut self) -> Result<u32> {
        WritePager::allocate_page(self)
    }
    #[inline(always)]
    fn allocate_page_near(&mut self, nearby: u32) -> Result<u32> {
        WritePager::allocate_page_near(self, nearby)
    }
    #[inline(always)]
    fn allocate_root_page(&mut self) -> Result<u32> {
        WritePager::allocate_root_page(self)
    }
    #[inline(always)]
    fn put_back_page(&mut self, number: u32, data: Vec<u8>) -> Result<()> {
        WritePager::put_back_page(self, number, data)
    }
}

/// The page size of an ephemeral table's database.
const MEM_PAGE_SIZE: u32 = 4096;

/// The private database of an ephemeral table: its pages in memory,
/// indexed by page number, each with the free space the b-tree layer last
/// recorded for it (`MemPage.nFree`). Page 1 holds a database header and
/// an empty table b-tree, as in a new database; the ephemeral table is the
/// b-tree on page 1 (a table) or on page 2 (an index).
pub struct MemPager {
    /// Page `n` at index `n - 1`.
    pages: Vec<StagedPage>,
    /// Freed pages, for reuse.
    free: Vec<u32>,
    /// Buffers of pages dropped by [`clear`](Self::clear), for reuse.
    pool: Vec<Rc<Vec<u8>>>,
    header: DatabaseHeader,
    /// Bumped on every change to a page (see [`PageSource::btree_epoch`]).
    generation: u64,
    /// The changes made by writes reported through `note_btree_write`.
    attributed: u64,
    /// The generation after the last reported b-tree write.
    root_gen: u64,
    /// Unique to this pager (see `fresh_epoch`).
    epoch: u64,
    /// Bumped by every change other than an in-place leaf edit (see
    /// [`PageSource::shape_gen`]).
    shape: u64,
}

impl MemPager {
    /// A new empty database: page 1 only (an empty table b-tree).
    pub fn new() -> MemPager {
        let header = DatabaseHeader {
            page_size: MEM_PAGE_SIZE,
            write_version: 1,
            read_version: 1,
            reserved_space: 0,
            change_counter: 1,
            size_in_pages: 1,
            freelist_trunk: 0,
            freelist_count: 0,
            schema_cookie: 0,
            schema_format: 4,
            default_cache_size: 0,
            largest_root_page: 0,
            text_encoding: TextEncoding::Utf8,
            user_version: 0,
            incremental_vacuum: 0,
            application_id: 0,
            version_valid_for: 1,
            sqlite_version_number: super::write::SQLITE_VERSION_NUMBER,
        };
        let mut page1 = vec![0u8; MEM_PAGE_SIZE as usize];
        // A fixed-size buffer: writing the header cannot fail.
        let _ = header.write_to(&mut page1);
        let hdr = crate::format::header::HEADER_LEN;
        page1[hdr] = 0x0d;
        page1[hdr + 5..hdr + 7].copy_from_slice(&(MEM_PAGE_SIZE as u16).to_be_bytes());
        MemPager {
            pages: vec![StagedPage::new(Rc::new(page1))],
            free: Vec::new(),
            pool: Vec::new(),
            header,
            generation: 0,
            attributed: 0,
            root_gen: 0,
            epoch: fresh_epoch(),
            shape: 0,
        }
    }

    /// Empty the database down to its first `keep` pages (the b-tree root
    /// and the pages before it): `sqlite3BtreeClearTable` of the one
    /// b-tree, whose root the caller re-initializes. The dropped pages'
    /// buffers are kept for reuse.
    pub fn truncate(&mut self, keep: u32) {
        self.generation += 1;
        self.shape += 1;
        let keep = (keep as usize).max(1);
        if self.pages.len() > keep {
            for p in self.pages.drain(keep..) {
                if self.pool.len() < 64 && Rc::strong_count(&p.buf) == 1 {
                    self.pool.push(p.buf);
                }
            }
        }
        self.free.clear();
    }

    #[inline(always)]
    fn slot(&self, number: u32) -> Option<&StagedPage> {
        self.pages.get((number as usize).wrapping_sub(1))
    }

    #[inline(always)]
    fn slot_mut(&mut self, number: u32) -> Result<&mut StagedPage> {
        self.generation += 1;
        self.pages
            .get_mut((number as usize).wrapping_sub(1))
            .ok_or_else(out_of_range)
    }

    /// A zeroed page buffer, recycled when one is at hand.
    fn fresh_buf(&mut self) -> Rc<Vec<u8>> {
        match self.pool.pop() {
            Some(mut b) => {
                if let Some(v) = Rc::get_mut(&mut b) {
                    v.fill(0);
                    return b;
                }
                Rc::new(vec![0u8; MEM_PAGE_SIZE as usize])
            }
            None => Rc::new(vec![0u8; MEM_PAGE_SIZE as usize]),
        }
    }
}

impl Default for MemPager {
    fn default() -> Self {
        MemPager::new()
    }
}

#[cold]
fn out_of_range() -> Error {
    crate::fuzzcov::corrupt("database disk image is malformed".into())
}

impl PageSource for MemPager {
    #[inline]
    fn page(&self, number: u32) -> Result<Page> {
        match self.slot(number) {
            Some(s) => Ok(Page::from_rc(number, Rc::clone(&s.buf))),
            None => Err(out_of_range()),
        }
    }
    #[inline]
    fn page_in_range(&self, number: u32) -> Result<Option<Page>> {
        Ok(self
            .slot(number)
            .map(|s| Page::from_rc(number, Rc::clone(&s.buf))))
    }
    fn header(&self) -> &DatabaseHeader {
        &self.header
    }
    #[inline]
    fn usable_size(&self) -> usize {
        MEM_PAGE_SIZE as usize
    }
    #[inline]
    fn page_count(&self) -> u32 {
        self.pages.len() as u32
    }
    #[inline]
    fn page_epoch(&self) -> Option<(u64, u64)> {
        Some((self.generation, self.epoch))
    }
    #[inline]
    fn shape_gen(&self) -> Option<u64> {
        Some(self.shape)
    }
    #[inline]
    fn btree_epoch(&self, _root: u32) -> Option<[u64; 3]> {
        Some([
            self.generation.wrapping_sub(self.attributed),
            self.epoch,
            self.root_gen,
        ])
    }
}

impl BtPager for MemPager {
    #[inline]
    fn page_mut(&mut self, number: u32) -> Result<&mut Vec<u8>> {
        self.shape += 1;
        let s = self.slot_mut(number)?;
        s.n_free = -1;
        Ok(Rc::make_mut(&mut s.buf))
    }
    #[inline]
    fn with_page<R>(&self, number: u32, f: impl FnOnce(&[u8]) -> R) -> Result<R> {
        match self.slot(number) {
            Some(s) => Ok(f(&s.buf)),
            None => Err(out_of_range()),
        }
    }
    #[inline]
    fn page_rc(&self, number: u32) -> Result<Rc<Vec<u8>>> {
        match self.slot(number) {
            Some(s) => Ok(Rc::clone(&s.buf)),
            None => Err(out_of_range()),
        }
    }
    #[inline(always)]
    fn edit_page(&mut self, number: u32) -> Result<&mut StagedPage> {
        self.slot_mut(number)
    }
    #[inline(always)]
    fn free_hint(&self, number: u32) -> i64 {
        self.slot(number).map_or(-1, |s| s.n_free)
    }
    #[inline(always)]
    fn set_free_hint(&mut self, number: u32, n_free: i64) {
        if let Some(s) = self.pages.get_mut((number as usize).wrapping_sub(1)) {
            s.n_free = n_free;
        }
    }
    #[inline(always)]
    fn overlay_generation(&self) -> u64 {
        self.generation
    }
    #[inline(always)]
    fn note_btree_write(&mut self, _root: u32, before: u64) {
        let now = self.generation;
        self.attributed += now.wrapping_sub(before);
        self.root_gen = now;
    }
    #[inline(always)]
    fn secure_delete(&self) -> bool {
        false
    }
    #[inline(always)]
    fn auto_vacuum(&self) -> AutoVacuum {
        AutoVacuum::None
    }
    fn free_page(&mut self, number: u32) -> Result<()> {
        if number <= 1 || number as usize > self.pages.len() {
            return Err(out_of_range());
        }
        self.generation += 1;
        self.shape += 1;
        self.free.push(number);
        Ok(())
    }
    fn allocate_page(&mut self) -> Result<u32> {
        self.generation += 1;
        self.shape += 1;
        if let Some(n) = self.free.pop() {
            let i = n as usize - 1;
            match Rc::get_mut(&mut self.pages[i].buf) {
                Some(v) => v.fill(0),
                None => self.pages[i].buf = self.fresh_buf(),
            }
            self.pages[i].n_free = -1;
            return Ok(n);
        }
        if self.pages.len() >= u32::MAX as usize - 1 {
            return Err(Error::Error("database or disk is full".into()));
        }
        let buf = self.fresh_buf();
        self.pages.push(StagedPage::new(buf));
        Ok(self.pages.len() as u32)
    }
    #[inline]
    fn allocate_page_near(&mut self, _nearby: u32) -> Result<u32> {
        self.allocate_page()
    }
    #[inline]
    fn allocate_root_page(&mut self) -> Result<u32> {
        self.allocate_page()
    }
    fn put_back_page(&mut self, number: u32, data: Vec<u8>) -> Result<()> {
        self.shape += 1;
        let s = self.slot_mut(number)?;
        s.n_free = -1;
        match Rc::get_mut(&mut s.buf) {
            Some(v) => *v = data,
            None => s.buf = Rc::new(data),
        }
        Ok(())
    }
}
