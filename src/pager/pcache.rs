//! A bounded page cache with LRU eviction (ROADMAP **C8c-1**).
//!
//! The pager historically kept *every* page it had read in an unbounded map, so
//! a long read-heavy workload grew the resident page set without bound. This
//! module is the abstraction that fixes that: a fixed-capacity map of
//! `page number → page bytes` that **evicts the least-recently-used entry** once
//! a new insert would exceed the configured capacity.
//!
//! # Safety model (matches SQLite)
//!
//! Only ever store **clean** pages here. A clean page can be dropped at any time
//! and simply re-read from disk on the next access, so eviction is completely
//! transparent — results are unchanged. A *dirty* page (modified in the current
//! transaction, not yet committed) must never live here, because evicting it
//! would lose the write; the write pager keeps dirty pages in a separate overlay
//! that this cache never touches.
//!
//! # Capacity
//!
//! The capacity follows the `cache_size` PRAGMA convention:
//!
//! * a **positive** value is a number of pages;
//! * a **negative** value is an amount of memory in **KiB**, converted to a page
//!   count using the page size (`KiB * 1024 / page_size`);
//! * SQLite's default is `-2000` (≈ 2 MiB).
//!
//! The capacity is always at least one page, so a single hot page is never
//! thrashed.
//!
//! # LRU policy
//!
//! Recency is tracked with a doubly-linked list threaded through a slab of
//! entries: every access (insert or hit) moves the entry to the front and
//! eviction takes the tail, both in O(1). The structure stays
//! dependency-free and `no_std`-friendly.

use super::pagemap::PageMap;
use alloc::rc::Rc;
use alloc::vec::Vec;

/// SQLite's default `cache_size`: `-2000`, i.e. ~2 MiB of page cache.
pub const DEFAULT_CACHE_SIZE: i64 = -2000;

/// Sentinel "no slot" link of the recency list.
const NIL: usize = usize::MAX;

/// One cached page: its bytes plus its links in the recency list.
struct Entry {
    number: u32,
    data: Rc<Vec<u8>>,
    /// Next more-recently-used slot (`NIL` at the MRU end).
    newer: usize,
    /// Next less-recently-used slot (`NIL` at the LRU end).
    older: usize,
}

/// A bounded LRU cache of clean page images, keyed by 1-based page number.
///
/// Entries live in a slab (`slots`) threaded on a doubly-linked recency list,
/// so a hit, an insert and an eviction are all O(1) map work (a radix table
/// indexed by page number) plus O(1) list relinking (no scan for the
/// least-recently-used page).
pub struct PageCache {
    /// Page number → slot in `slots`.
    map: PageMap<usize>,
    slots: Vec<Entry>,
    /// Free slots of `slots`.
    free: Vec<usize>,
    /// Most-recently-used slot.
    head: usize,
    /// Least-recently-used slot.
    tail: usize,
    /// Maximum number of resident pages. Always `>= 1`.
    capacity: usize,
    /// Number of [`get`](Self::get) calls served from a resident page. Purely
    /// observational (used by tests to prove the cache is doing work); never
    /// affects behavior.
    hits: u64,
    /// Number of [`get`](Self::get) calls that missed and had to be read from
    /// disk by the caller. Observational only.
    misses: u64,
    // Buffer recycling (fields appended at the end):
    /// A shared empty buffer that released slots point at (no allocation).
    empty: Rc<Vec<u8>>,
    /// Buffers of evicted pages nobody else held, for the next page read
    /// (pcache1 reuses an evicted page's memory the same way), so a scan
    /// that misses the cache allocates neither the page bytes nor the `Rc`
    /// around them. Every entry is uniquely owned.
    pool: Vec<Rc<Vec<u8>>>,
}

/// At most this many recycled page buffers are kept.
const POOL_MAX: usize = 8;

impl PageCache {
    /// Create a cache sized from a `cache_size` value and the page size.
    ///
    /// See the module docs for the sign convention. `page_size` is the database
    /// page size in bytes (used to turn a negative, KiB-denominated `cache_size`
    /// into a page count).
    pub fn new(cache_size: i64, page_size: usize) -> PageCache {
        PageCache {
            map: PageMap::default(),
            slots: Vec::new(),
            free: Vec::new(),
            head: NIL,
            tail: NIL,
            capacity: capacity_for(cache_size, page_size),
            hits: 0,
            misses: 0,
            empty: Rc::new(Vec::new()),
            pool: Vec::new(),
        }
    }

    /// Reconfigure the capacity from a new `cache_size` value, evicting the
    /// least-recently-used entries immediately if the cache is now over budget.
    pub fn set_cache_size(&mut self, cache_size: i64, page_size: usize) {
        self.capacity = capacity_for(cache_size, page_size);
        self.evict_to_capacity();
    }

    /// The maximum number of resident pages.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    /// The number of pages currently resident.
    pub fn len(&self) -> usize {
        self.map.len()
    }

    /// Whether the cache is empty.
    pub fn is_empty(&self) -> bool {
        self.map.len() == 0
    }

    /// Unlink slot `i` from the recency list.
    fn unlink(&mut self, i: usize) {
        let (newer, older) = (self.slots[i].newer, self.slots[i].older);
        if newer == NIL {
            self.head = older;
        } else {
            self.slots[newer].older = older;
        }
        if older == NIL {
            self.tail = newer;
        } else {
            self.slots[older].newer = newer;
        }
    }

    /// Link slot `i` at the most-recently-used end.
    fn push_front(&mut self, i: usize) {
        self.slots[i].newer = NIL;
        self.slots[i].older = self.head;
        if self.head != NIL {
            self.slots[self.head].newer = i;
        } else {
            self.tail = i;
        }
        self.head = i;
    }

    /// Look up page `number`, marking it most-recently-used on a hit.
    pub fn get(&mut self, number: u32) -> Option<Rc<Vec<u8>>> {
        match self.map.get(number) {
            Some(&i) => {
                if self.head != i {
                    self.unlink(i);
                    self.push_front(i);
                }
                self.hits = self.hits.wrapping_add(1);
                Some(Rc::clone(&self.slots[i].data))
            }
            None => {
                self.misses = self.misses.wrapping_add(1);
                None
            }
        }
    }

    /// The resident copy of page `number`, without counting a hit or
    /// touching the recency order.
    pub fn peek(&self, number: u32) -> Option<&Rc<Vec<u8>>> {
        self.map.get(number).map(|&i| &self.slots[i].data)
    }

    /// Cumulative `(hits, misses)` since the cache was created. A *hit* is a
    /// [`get`](Self::get) served from a resident page; a *miss* is a `get` that
    /// found nothing (the caller then reads from disk). Observational only —
    /// used by tests to prove repeated same-page reads avoid disk.
    pub fn stats(&self) -> (u64, u64) {
        (self.hits, self.misses)
    }

    /// Insert (or refresh) page `number` with `data`, evicting the
    /// least-recently-used page first if the cache is at capacity.
    ///
    /// Only clean pages may be inserted — see the module docs.
    pub fn insert(&mut self, number: u32, data: Rc<Vec<u8>>) {
        if let Some(&i) = self.map.get(number) {
            // Refreshing an existing key does not grow the resident set.
            self.slots[i].data = data;
            if self.head != i {
                self.unlink(i);
                self.push_front(i);
            }
            return;
        }
        while self.map.len() >= self.capacity {
            if !self.evict_one() {
                break;
            }
        }
        let e = Entry {
            number,
            data,
            newer: NIL,
            older: NIL,
        };
        let i = match self.free.pop() {
            Some(i) => {
                self.slots[i] = e;
                i
            }
            None => {
                self.slots.push(e);
                self.slots.len() - 1
            }
        };
        self.push_front(i);
        self.map.insert(number, i);
    }

    /// Release slot `i` (already removed from the map).
    fn release(&mut self, i: usize) {
        self.unlink(i);
        // Drop the page bytes now rather than when the slot is reused,
        // keeping the buffer for the next read when it was ours alone.
        let old = core::mem::replace(&mut self.slots[i].data, Rc::clone(&self.empty));
        recycle(&mut self.pool, old);
        self.free.push(i);
    }

    /// A uniquely owned buffer of `len` bytes for reading a page into
    /// (fill it through `Rc::get_mut`), recycled from an evicted page when
    /// one is available: its contents are stale, the caller overwrites all
    /// of it.
    pub fn take_buffer(&mut self, len: usize) -> Rc<Vec<u8>> {
        if let Some(mut rc) = self.pool.pop()
            && let Some(b) = Rc::get_mut(&mut rc)
        {
            b.resize(len, 0);
            return rc;
        }
        Rc::new(alloc::vec![0u8; len])
    }

    /// Drop a single cached page if present (e.g. it just became dirty, or its
    /// on-disk contents changed). A no-op if the page is not resident.
    pub fn invalidate(&mut self, number: u32) {
        if let Some(i) = self.map.remove(number) {
            self.release(i);
        }
    }

    /// Drop every cached page (e.g. after a commit or a geometry change makes the
    /// whole snapshot potentially stale).
    pub fn clear(&mut self) {
        self.map.clear();
        for e in self.slots.drain(..) {
            if self.pool.len() >= POOL_MAX {
                break;
            }
            recycle(&mut self.pool, e.data);
        }
        self.slots.clear();
        self.free.clear();
        self.head = NIL;
        self.tail = NIL;
    }

    /// Evict the single least-recently-used entry. Returns `false` if the cache
    /// is empty (nothing to evict).
    fn evict_one(&mut self) -> bool {
        if self.tail == NIL {
            return false;
        }
        let i = self.tail;
        self.map.remove(self.slots[i].number);
        self.release(i);
        true
    }

    /// Evict least-recently-used entries until the resident set fits the
    /// capacity (used after the capacity is lowered).
    fn evict_to_capacity(&mut self) {
        while self.map.len() > self.capacity {
            if !self.evict_one() {
                break;
            }
        }
    }
}

/// Keep `buf` in `pool` for a later [`PageCache::take_buffer`] when nobody
/// else holds it.
fn recycle(pool: &mut Vec<Rc<Vec<u8>>>, mut buf: Rc<Vec<u8>>) {
    if pool.len() < POOL_MAX && Rc::get_mut(&mut buf).is_some_and(|b| !b.is_empty()) {
        pool.push(buf);
    }
}

/// Convert a `cache_size` value (SQLite convention) and a page size into a page
/// capacity of at least one page.
fn capacity_for(cache_size: i64, page_size: usize) -> usize {
    let pages = if cache_size >= 0 {
        cache_size as u64
    } else {
        // Negative: |cache_size| KiB of memory, divided by the page size.
        let kib = (cache_size as i128).unsigned_abs() as u64;
        let bytes = kib.saturating_mul(1024);
        let ps = page_size.max(1) as u64;
        bytes / ps
    };
    (pages as usize).max(1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    fn page(byte: u8, size: usize) -> Rc<Vec<u8>> {
        Rc::new(vec![byte; size])
    }

    #[test]
    fn positive_cache_size_is_a_page_count() {
        let c = PageCache::new(10, 4096);
        assert_eq!(c.capacity(), 10);
    }

    #[test]
    fn negative_cache_size_is_kib_of_memory() {
        // -2000 KiB / 4096 bytes per page = 500 pages.
        let c = PageCache::new(-2000, 4096);
        assert_eq!(c.capacity(), 500);
        // -2000 KiB / 1024 bytes per page = 2000 pages.
        let c = PageCache::new(-2000, 1024);
        assert_eq!(c.capacity(), 2000);
    }

    #[test]
    fn capacity_is_at_least_one() {
        assert_eq!(PageCache::new(0, 4096).capacity(), 1);
        assert_eq!(PageCache::new(-1, 65536).capacity(), 1);
    }

    #[test]
    fn evicts_least_recently_used() {
        let mut c = PageCache::new(2, 4096);
        c.insert(1, page(1, 4096));
        c.insert(2, page(2, 4096));
        // Touch page 1 so page 2 is now the LRU victim.
        assert!(c.get(1).is_some());
        c.insert(3, page(3, 4096));
        assert_eq!(c.len(), 2);
        assert!(c.get(1).is_some(), "recently used page 1 survived");
        assert!(c.get(2).is_none(), "LRU page 2 was evicted");
        assert!(c.get(3).is_some(), "newly inserted page 3 present");
    }

    #[test]
    fn never_exceeds_capacity() {
        let mut c = PageCache::new(3, 4096);
        for n in 1..=100u32 {
            c.insert(n, page(n as u8, 4096));
            assert!(c.len() <= 3, "resident set stayed within capacity");
        }
        assert_eq!(c.len(), 3);
    }

    #[test]
    fn refresh_does_not_grow_or_evict() {
        let mut c = PageCache::new(2, 4096);
        c.insert(1, page(1, 4096));
        c.insert(2, page(2, 4096));
        // Re-inserting an existing key must not evict the other resident page.
        c.insert(1, page(9, 4096));
        assert_eq!(c.len(), 2);
        assert!(c.get(2).is_some());
        assert_eq!(c.get(1).unwrap()[0], 9);
    }

    #[test]
    fn shrinking_capacity_evicts_immediately() {
        let mut c = PageCache::new(5, 4096);
        for n in 1..=5u32 {
            c.insert(n, page(n as u8, 4096));
        }
        assert_eq!(c.len(), 5);
        c.set_cache_size(2, 4096);
        assert_eq!(c.capacity(), 2);
        assert_eq!(c.len(), 2);
    }

    #[test]
    fn invalidate_and_clear() {
        let mut c = PageCache::new(4, 4096);
        c.insert(1, page(1, 4096));
        c.insert(2, page(2, 4096));
        c.invalidate(1);
        assert!(c.get(1).is_none());
        assert!(c.get(2).is_some());
        c.clear();
        assert!(c.is_empty());
    }
}
