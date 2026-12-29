//! The pager: turns a [`File`] into numbered fixed-size pages.
//!
//! This is the boundary between "bytes in a file" and "the b-tree's pages".
//! Page numbers are 1-based, as in SQLite; page *N* lives at byte offset
//! `(N-1) * page_size`. Page 1 is special: its first 100 bytes are the database
//! header, so b-tree content on page 1 starts at offset 100 (see
//! [`Page::body_offset`]).
//!
//! This phase implements the **read side** only: an immutable, cached view of
//! the file. Dirty-page tracking, the rollback journal, WAL, and atomic commit
//! arrive in Phase 6/8. The read-through cache here is **bounded** by a
//! [`PageCache`]: it honors the `cache_size` PRAGMA and evicts
//! least-recently-used pages under memory pressure (ROADMAP C8c). Every page in a
//! read-only pager is clean, so eviction is transparent — an evicted page is
//! simply re-read from disk on the next access.

use crate::error::{Error, Result};
use crate::format::DatabaseHeader;
use crate::vfs::File;
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

pub(crate) mod mem;
mod overlay;
mod pagemap;
pub mod pcache;
pub mod wal;
pub mod write;
pub(crate) use mem::{BtPager, MemPager};
pub use pcache::PageCache;
pub use wal::{SharedWalIndex, WalIndex, WalReader, WalSnapshot};
pub(crate) use write::OPEN_BUSY_TIMEOUT_MS;
pub use write::{AutoVacuum, CheckpointMode, SharedPageView, WritePager};

/// A single database page: its number and its raw bytes.
///
/// The bytes are reference-counted so handing out a page is cheap and the cache
/// can share it with callers.
#[derive(Debug, Clone)]
pub struct Page {
    number: u32,
    data: Rc<Vec<u8>>,
}

impl Page {
    /// Build a page from raw bytes (used by writers and synthetic sources).
    pub fn from_bytes(number: u32, data: Vec<u8>) -> Page {
        Page {
            number,
            data: Rc::new(data),
        }
    }

    /// Build a page sharing an existing reference-counted buffer.
    pub(crate) fn from_rc(number: u32, data: Rc<Vec<u8>>) -> Page {
        Page { number, data }
    }

    /// This page's 1-based number.
    pub fn number(&self) -> u32 {
        self.number
    }

    /// The full raw bytes of the page (including the file header on page 1).
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// Whether `self` and `other` share one buffer.
    #[inline]
    pub fn same_buffer(&self, other: &Page) -> bool {
        Rc::ptr_eq(&self.data, &other.data)
    }

    /// An identity of this page's buffer (its address), to tell later
    /// whether another handle is to the same buffer without holding a
    /// reference to it meanwhile.
    #[inline]
    pub(crate) fn buffer_id(&self) -> usize {
        Rc::as_ptr(&self.data) as usize
    }

    /// Byte offset within this page where b-tree content begins: 100 on page 1
    /// (after the database header), 0 on every other page.
    pub fn body_offset(&self) -> usize {
        if self.number == 1 {
            crate::format::header::HEADER_LEN
        } else {
            0
        }
    }
}

/// A source of database pages.
///
/// Abstracts "where pages come from" so the b-tree cursors and the schema
/// reader work identically over a read-only [`Pager`] and the write-side pager
/// (which serves dirty in-transaction pages from its overlay).
pub trait PageSource {
    /// Fetch page `number` (1-based).
    fn page(&self, number: u32) -> Result<Page>;
    /// Fetch page `number` when it is a page of the database
    /// (`1..=page_count()`), `None` when it is out of range: the b-tree
    /// descent's `getAndInitPage` bound check and fetch in one call.
    #[inline]
    fn page_in_range(&self, number: u32) -> Result<Option<Page>> {
        if number == 0 || number > self.page_count() {
            return Ok(None);
        }
        self.page(number).map(Some)
    }
    /// The database header.
    fn header(&self) -> &DatabaseHeader;
    /// The header of a write transaction staged on this source, which page 1
    /// does not reflect until it commits (`None`, the default: page 1 is
    /// current).
    fn staged_header(&self) -> Option<&DatabaseHeader> {
        None
    }
    /// Usable bytes per page (page size minus reserved space).
    fn usable_size(&self) -> usize;
    /// Total number of pages.
    fn page_count(&self) -> u32;
    /// Whether SQLite would see this database as a file of no pages
    /// (`btreeInitPage`'s `nPage == 0`): graphitesql created it, no write
    /// transaction ever committed to it and none is open, so page 1 exists
    /// only in graphitesql's model. `PRAGMA page_count` reports 0 for it.
    /// `false` (the default) for a source that cannot tell.
    fn is_unwritten(&self) -> bool {
        false
    }

    /// A token that moves whenever a commit lands on this database, made by
    /// this connection or any other: what `PRAGMA data_version` and the
    /// other "did the database change?" checks compare. The default is the
    /// file change counter of page 1 as it reads now — every rollback-mode
    /// commit bumps it. A WAL-mode commit rewrites page 1 only when it
    /// changed it, so a WAL source answers from the wal-index instead (SQLite
    /// compares the wal-index header there).
    fn commit_token(&self) -> u64 {
        self.page(1)
            .ok()
            .and_then(|pg| {
                pg.data()
                    .get(24..28)
                    .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
            })
            .unwrap_or_else(|| self.header().change_counter)
            .into()
    }

    /// How many times this source opened a write-ahead log (at open on a
    /// WAL-mode database, or entering WAL mode later). SQLite's first read
    /// transaction after it opens a WAL always finds the wal-index header
    /// changed and resets the page cache, which counts as a change for
    /// `PRAGMA data_version`: one per open. 0 (the default) for a source
    /// that never opens one.
    fn wal_opens(&self) -> u64 {
        0
    }

    /// Bring the view [`commit_token`](Self::commit_token) reads up to date
    /// with commits made since — in another process too — when no read
    /// transaction pins it: what `PRAGMA data_version`'s read transaction
    /// does in SQLite. The default does nothing.
    fn refresh_commit_view(&self) {}

    /// Statement-boundary hook: revalidate any internal read cache against the
    /// current on-disk state before a new statement reads pages (ROADMAP C8c-2).
    ///
    /// A read-only connection over a read-write file caches clean pages keyed by
    /// the database change counter; another in-process `Connection` may commit
    /// between statements and bump that counter, so the cache must be dropped when
    /// it changes. The exec layer calls this once at the start of each read
    /// statement. The default is a no-op — sources without a coherency-sensitive
    /// cache (an immutable snapshot, or a source with no cache) need do nothing.
    fn revalidate_cache(&self) {}

    /// A token for the current contents of every page of this source: two
    /// equal readings mean that every page read between them is still
    /// current, so a cursor may keep using page snapshots it read earlier
    /// instead of fetching them again. `None` (the default) when the source
    /// cannot tell.
    fn page_epoch(&self) -> Option<(u64, u64)> {
        None
    }

    /// [`page_epoch`](Self::page_epoch) for the pages of one b-tree, the
    /// one rooted at `root`: two equal readings mean that no page of that
    /// b-tree changed in between, though pages of other b-trees may have
    /// (SQLite invalidates only the cursors of the b-tree written). The
    /// default answers for every page.
    fn btree_epoch(&self, root: u32) -> Option<[u64; 3]> {
        let _ = root;
        self.page_epoch().map(|(a, b)| [a, b, 0])
    }

    /// A counter of changes to the shape of the b-trees of this source:
    /// it moves whenever a page is allocated, freed or edited other than
    /// by an in-place edit of one leaf (a cell inserted, replaced or
    /// dropped without a rebalance). While it stands still the paths from
    /// the roots to the leaves are unchanged. `None` (the default) for a
    /// source that does not track it.
    fn shape_gen(&self) -> Option<u64> {
        None
    }

    /// `sqlite3PagerMaxPageCount` (`PRAGMA max_page_count`): set the page
    /// limit when `mx_page > 0` and return it. `None` for a source that
    /// never grows (the default).
    fn max_page_count(&self, _mx_page: u32) -> Option<u32> {
        None
    }

    /// The store of state the virtual-table modules keep with the database
    /// handle (`None`: a source that has none, e.g. a read-only one).
    fn vtab_store(&self) -> Option<&write::VtabStore> {
        None
    }
}

impl PageSource for Pager {
    fn page(&self, number: u32) -> Result<Page> {
        Pager::page(self, number)
    }
    fn header(&self) -> &DatabaseHeader {
        Pager::header(self)
    }
    fn usable_size(&self) -> usize {
        Pager::usable_size(self)
    }
    fn page_count(&self) -> u32 {
        Pager::page_count(self)
    }
}

/// Reads numbered pages from a database file.
///
/// Pages are served through a **bounded** [`PageCache`]: a long read-heavy
/// workload evicts least-recently-used pages instead of growing the resident set
/// without bound. Every page here is clean (this is the read side), so an evicted
/// page is just re-read from disk — results never change.
pub struct Pager {
    file: Box<dyn File>,
    header: DatabaseHeader,
    page_size: usize,
    page_count: u32,
    cache: RefCell<PageCache>,
}

impl Pager {
    /// Open a pager over `file`, reading and validating the database header.
    ///
    /// The page count is derived from the file size (the authoritative source
    /// for a reader); an empty file is rejected as not-a-database.
    pub fn open(file: Box<dyn File>) -> Result<Pager> {
        let file_size = file.size()?;
        if file_size < crate::format::header::HEADER_LEN as u64 {
            return Err(Error::Corrupt(format!(
                "file is {file_size} bytes, too small to be a database"
            )));
        }

        let mut head = [0u8; crate::format::header::HEADER_LEN];
        file.read_exact_at(&mut head, 0)?;
        let header = DatabaseHeader::parse(&head)?;
        let page_size = header.page_size as usize;

        if file_size % page_size as u64 != 0 {
            return Err(Error::Corrupt(format!(
                "file size {file_size} is not a multiple of page size {page_size}"
            )));
        }
        let page_count = (file_size / page_size as u64) as u32;

        Ok(Pager {
            file,
            header,
            page_size,
            page_count,
            cache: RefCell::new(PageCache::new(pcache::DEFAULT_CACHE_SIZE, page_size)),
        })
    }

    /// Reconfigure the bounded page cache from a `cache_size` value (the
    /// `cache_size` PRAGMA convention: a positive value is a page count, a
    /// negative value is KiB of memory). Lowering it evicts the
    /// least-recently-used pages immediately.
    pub fn set_cache_size(&self, cache_size: i64) {
        self.cache
            .borrow_mut()
            .set_cache_size(cache_size, self.page_size);
    }

    /// The number of pages currently resident in the cache. Read-only accessor
    /// used to assert the bound holds; not part of the stable API.
    #[doc(hidden)]
    pub fn resident_pages(&self) -> usize {
        self.cache.borrow().len()
    }

    /// The parsed database header.
    pub fn header(&self) -> &DatabaseHeader {
        &self.header
    }

    /// The page size in bytes.
    pub fn page_size(&self) -> usize {
        self.page_size
    }

    /// The number of pages in the database file.
    pub fn page_count(&self) -> u32 {
        self.page_count
    }

    /// The number of usable bytes per page (page size minus reserved space).
    pub fn usable_size(&self) -> usize {
        self.header.usable_size() as usize
    }

    /// Fetch page `number` (1-based), reading it from the file on a cache miss.
    pub fn page(&self, number: u32) -> Result<Page> {
        if number == 0 || number > self.page_count {
            return Err(Error::Corrupt(format!(
                "page {number} out of range 1..={}",
                self.page_count
            )));
        }
        if let Some(data) = self.cache.borrow_mut().get(number) {
            return Ok(Page { number, data });
        }

        let mut buf = vec![0u8; self.page_size];
        let offset = (number as u64 - 1) * self.page_size as u64;
        self.file.read_exact_at(&mut buf, offset)?;
        let data = Rc::new(buf);
        self.cache.borrow_mut().insert(number, Rc::clone(&data));
        Ok(Page { number, data })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::TextEncoding;
    use crate::vfs::{OpenFlags, Vfs, memory::MemoryVfs};

    /// Build a minimal but valid 2-page database in a MemoryVfs and return it.
    fn synthetic_db() -> (MemoryVfs, alloc::string::String) {
        let vfs = MemoryVfs::new();
        let path = alloc::string::String::from("db");
        let page_size = 4096u32;

        let header = DatabaseHeader {
            page_size,
            write_version: 1,
            read_version: 1,
            reserved_space: 0,
            change_counter: 1,
            size_in_pages: 2,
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
            sqlite_version_number: 3_046_001,
        };

        let mut f = vfs.open(&path, OpenFlags::READ_WRITE_CREATE).unwrap();
        let mut page1 = vec![0u8; page_size as usize];
        header.write_to(&mut page1).unwrap();
        page1[100] = 0xAA; // marker in page 1 body
        f.write_all_at(&page1, 0).unwrap();

        let mut page2 = vec![0u8; page_size as usize];
        page2[0] = 0xBB; // marker in page 2
        f.write_all_at(&page2, page_size as u64).unwrap();

        (vfs, path)
    }

    #[test]
    fn opens_and_reports_geometry() {
        let (vfs, path) = synthetic_db();
        let file = vfs.open(&path, OpenFlags::READ_ONLY).unwrap();
        let pager = Pager::open(file).unwrap();
        assert_eq!(pager.page_size(), 4096);
        assert_eq!(pager.page_count(), 2);
        assert_eq!(pager.usable_size(), 4096);
        assert_eq!(pager.header().text_encoding, TextEncoding::Utf8);
    }

    #[test]
    fn page1_body_offset_and_content() {
        let (vfs, path) = synthetic_db();
        let file = vfs.open(&path, OpenFlags::READ_ONLY).unwrap();
        let pager = Pager::open(file).unwrap();

        let p1 = pager.page(1).unwrap();
        assert_eq!(p1.number(), 1);
        assert_eq!(p1.body_offset(), 100);
        assert_eq!(p1.data()[100], 0xAA);
        // The header round-trips back out of page 1's raw bytes.
        let reparsed = DatabaseHeader::parse(p1.data()).unwrap();
        assert_eq!(&reparsed, pager.header());

        let p2 = pager.page(2).unwrap();
        assert_eq!(p2.body_offset(), 0);
        assert_eq!(p2.data()[0], 0xBB);
    }

    #[test]
    fn caching_returns_shared_bytes() {
        let (vfs, path) = synthetic_db();
        let file = vfs.open(&path, OpenFlags::READ_ONLY).unwrap();
        let pager = Pager::open(file).unwrap();
        let a = pager.page(2).unwrap();
        let b = pager.page(2).unwrap();
        assert!(Rc::ptr_eq(&a.data, &b.data)); // same cached allocation
    }

    #[test]
    fn out_of_range_pages_error() {
        let (vfs, path) = synthetic_db();
        let file = vfs.open(&path, OpenFlags::READ_ONLY).unwrap();
        let pager = Pager::open(file).unwrap();
        assert!(pager.page(0).is_err());
        assert!(pager.page(3).is_err());
    }
}
