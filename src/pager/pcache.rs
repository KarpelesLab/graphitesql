//! A bounded page cache with (CLOCK-approximated) LRU eviction (ROADMAP
//! **C8c-1**).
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
//! # Replacement policy
//!
//! Recency is tracked the way a CLOCK cache does it: every resident page has
//! a *referenced* bit, set by each access, and the pages sit in a ring of
//! slots swept by a hand. Eviction advances the hand, clearing the bit of
//! each referenced page it passes (a second chance) and evicting the first
//! page found without it. A hit is then one map lookup and a flag store —
//! no relinking of a recency list — which is what keeps the "fetch a cached
//! page" path of a b-tree descent cheap (`pcache1Fetch`'s hash-lookup fast
//! path), while a page touched since the hand last passed is still never the
//! victim.
//!
//! Page 1 is kept warm: SQLite holds it (`BtShared.pPage1`) for the life of
//! every transaction, so it never leaves the cache while the database is in
//! use. Here the sweep passes over it unless it is the only page that could
//! go (a cache of a single page).
//!
//! The structure stays dependency-free and `no_std`-friendly.

use super::pagemap::PageMap;
use alloc::rc::Rc;
use alloc::vec::Vec;

/// SQLite's default `cache_size`: `-2000`, i.e. ~2 MiB of page cache.
pub const DEFAULT_CACHE_SIZE: i64 = -2000;

/// One cached page: its bytes, its slot in the ring and its referenced bit.
struct Entry {
    data: Rc<Vec<u8>>,
    /// Index of this page in [`PageCache::ring`].
    slot: u32,
    /// Accessed since the clock hand last passed it.
    referenced: bool,
}

/// A bounded cache of clean page images, keyed by 1-based page number,
/// evicting with the CLOCK approximation of least-recently-used (see the
/// module docs).
///
/// The entries live in a radix table indexed by page number, so a hit, an
/// insert and an invalidation are O(1) map work; the ring of resident page
/// numbers is what the eviction hand sweeps.
pub struct PageCache {
    /// Page number → entry.
    map: PageMap<Entry>,
    /// The page number in each slot (0: a free slot).
    ring: Vec<u32>,
    /// Free slots of `ring`.
    free: Vec<u32>,
    /// The next slot the eviction sweep looks at.
    hand: usize,
    /// Maximum number of resident pages. Always `>= 1`.
    capacity: usize,
    /// Number of [`get`](Self::get) calls served from a resident page. Purely
    /// observational (used by tests to prove the cache is doing work); never
    /// affects behavior.
    hits: u64,
    /// Number of [`get`](Self::get) calls that missed and had to be read from
    /// disk by the caller. Observational only.
    misses: u64,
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
            ring: Vec::new(),
            free: Vec::new(),
            hand: 0,
            capacity: capacity_for(cache_size, page_size),
            hits: 0,
            misses: 0,
            pool: Vec::new(),
        }
    }

    /// Reconfigure the capacity from a new `cache_size` value, evicting
    /// entries immediately if the cache is now over budget.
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

    /// Look up page `number`, marking it recently used on a hit.
    #[inline]
    pub fn get(&mut self, number: u32) -> Option<Rc<Vec<u8>>> {
        match self.map.get_mut(number) {
            Some(e) => {
                e.referenced = true;
                self.hits = self.hits.wrapping_add(1);
                Some(Rc::clone(&e.data))
            }
            None => {
                self.misses = self.misses.wrapping_add(1);
                None
            }
        }
    }

    /// The resident copy of page `number`, without counting a hit or
    /// touching the recency state.
    pub fn peek(&self, number: u32) -> Option<&Rc<Vec<u8>>> {
        self.map.get(number).map(|e| &e.data)
    }

    /// Cumulative `(hits, misses)` since the cache was created. A *hit* is a
    /// [`get`](Self::get) served from a resident page; a *miss* is a `get` that
    /// found nothing (the caller then reads from disk). Observational only —
    /// used by tests to prove repeated same-page reads avoid disk.
    pub fn stats(&self) -> (u64, u64) {
        (self.hits, self.misses)
    }

    /// Insert (or refresh) page `number` with `data`, evicting a page first
    /// if the cache is at capacity.
    ///
    /// Only clean pages may be inserted — see the module docs.
    pub fn insert(&mut self, number: u32, data: Rc<Vec<u8>>) {
        if let Some(e) = self.map.get_mut(number) {
            // Refreshing an existing key does not grow the resident set.
            e.data = data;
            e.referenced = true;
            return;
        }
        while self.map.len() >= self.capacity {
            if !self.evict_one() {
                break;
            }
        }
        let slot = match self.free.pop() {
            Some(i) => {
                self.ring[i as usize] = number;
                i
            }
            None => {
                self.ring.push(number);
                (self.ring.len() - 1) as u32
            }
        };
        self.map.insert(
            number,
            Entry {
                data,
                slot,
                // Referenced only once used again: a page read once goes
                // before the ones in use (it sits furthest from the hand).
                referenced: false,
            },
        );
    }

    /// Drop entry `e` (already removed from the map), keeping its buffer for
    /// the next read when it was ours alone.
    fn release(&mut self, e: Entry) {
        self.ring[e.slot as usize] = 0;
        self.free.push(e.slot);
        recycle(&mut self.pool, e.data);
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
        if let Some(e) = self.map.remove(number) {
            self.release(e);
        }
    }

    /// Drop every cached page (e.g. after a commit or a geometry change makes the
    /// whole snapshot potentially stale).
    pub fn clear(&mut self) {
        let mut i = 0;
        while self.pool.len() < POOL_MAX && i < self.ring.len() {
            let n = self.ring[i];
            if n != 0
                && let Some(e) = self.map.remove(n)
            {
                recycle(&mut self.pool, e.data);
            }
            i += 1;
        }
        self.map.clear();
        self.ring.clear();
        self.free.clear();
        self.hand = 0;
    }

    /// Evict one page: the first one the clock hand finds unreferenced
    /// (page 1 only when no other page could go). Returns `false` if the
    /// cache is empty (nothing to evict).
    fn evict_one(&mut self) -> bool {
        if self.map.len() == 0 {
            return false;
        }
        let n_slot = self.ring.len();
        // Two full turns clear every referenced bit; past them only page 1
        // can be left, and it goes then.
        let mut steps = 0;
        loop {
            if self.hand >= n_slot {
                self.hand = 0;
            }
            let n = self.ring[self.hand];
            self.hand += 1;
            steps += 1;
            if n == 0 {
                continue;
            }
            let Some(e) = self.map.get_mut(n) else {
                continue;
            };
            if steps <= 2 * n_slot + 1 && (e.referenced || n == 1) {
                e.referenced = false;
                continue;
            }
            if let Some(e) = self.map.remove(n) {
                self.release(e);
            }
            return true;
        }
    }

    /// Evict entries until the resident set fits the capacity (used after
    /// the capacity is lowered).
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
        c.insert(2, page(2, 4096));
        c.insert(3, page(3, 4096));
        // Touch page 2 so page 3 is now the victim.
        assert!(c.get(2).is_some());
        c.insert(4, page(4, 4096));
        assert_eq!(c.len(), 2);
        assert!(c.get(2).is_some(), "recently used page 2 survived");
        assert!(c.get(3).is_none(), "unused page 3 was evicted");
        assert!(c.get(4).is_some(), "newly inserted page 4 present");
    }

    #[test]
    fn page_one_stays_warm() {
        let mut c = PageCache::new(3, 4096);
        c.insert(1, page(1, 4096));
        for n in 2..=50u32 {
            c.insert(n, page(n as u8, 4096));
            assert!(c.len() <= 3);
            assert!(c.peek(1).is_some(), "page 1 kept while other pages can go");
        }
        // A one-page cache still holds only one page.
        c.set_cache_size(1, 4096);
        assert_eq!(c.len(), 1);
        c.insert(60, page(60, 4096));
        assert_eq!(c.len(), 1);
        assert!(c.peek(60).is_some());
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
