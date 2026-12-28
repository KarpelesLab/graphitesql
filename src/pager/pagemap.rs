//! A page-number-indexed map with O(1) lookup.
//!
//! SQLite's pager finds a cached page through a hash table keyed by page
//! number (`pcache1Fetch`), so the hot "fetch page N" path costs a constant,
//! not a tree walk. [`PageMap`] is the dependency-free equivalent: a
//! two-level radix table — a top-level vector of lazily allocated chunks of
//! [`CHUNK`] slots — indexed directly by the page number. A chunk is freed
//! as soon as its last entry is removed, so memory stays proportional to the
//! number of entries (plus one pointer per [`CHUNK`] page numbers up to the
//! largest one), which keeps a bounded cache bounded; lookup, insert, and
//! remove are two index operations.

use alloc::boxed::Box;
use alloc::vec::Vec;

/// log2 of the number of slots per chunk.
const CHUNK_BITS: u32 = 8;
/// Slots per chunk.
const CHUNK: usize = 1 << CHUNK_BITS;

/// A map from page number to `T` with O(1) access (see the module docs).
#[derive(Clone)]
pub(crate) struct PageMap<T> {
    chunks: Vec<Option<Chunk<T>>>,
    len: usize,
}

/// One chunk of slots and how many of them are occupied. The slots are a
/// fixed-size array, so indexing it by the low bits of a page number needs
/// no bounds check.
#[derive(Clone)]
struct Chunk<T> {
    used: usize,
    slots: Box<[Option<T>; CHUNK]>,
}

impl<T> Chunk<T> {
    fn new() -> Chunk<T> {
        let mut v = Vec::with_capacity(CHUNK);
        v.resize_with(CHUNK, || None);
        let slots: Box<[Option<T>; CHUNK]> = match v.into_boxed_slice().try_into() {
            Ok(b) => b,
            Err(_) => unreachable!("a chunk has CHUNK slots"),
        };
        Chunk { used: 0, slots }
    }
}

impl<T> Default for PageMap<T> {
    fn default() -> Self {
        PageMap {
            chunks: Vec::new(),
            len: 0,
        }
    }
}

#[inline]
fn split(n: u32) -> (usize, usize) {
    ((n >> CHUNK_BITS) as usize, n as usize & (CHUNK - 1))
}

impl<T> PageMap<T> {
    /// The value for page `n`.
    #[inline]
    pub(crate) fn get(&self, n: u32) -> Option<&T> {
        let (c, i) = split(n);
        self.chunks.get(c)?.as_ref()?.slots[i].as_ref()
    }

    /// Mutable access to the value for page `n`.
    #[inline]
    pub(crate) fn get_mut(&mut self, n: u32) -> Option<&mut T> {
        let (c, i) = split(n);
        self.chunks.get_mut(c)?.as_mut()?.slots[i].as_mut()
    }

    /// Whether page `n` has a value.
    #[inline]
    pub(crate) fn contains_key(&self, n: u32) -> bool {
        self.get(n).is_some()
    }

    /// Set the value for page `n`, returning the previous one.
    pub(crate) fn insert(&mut self, n: u32, v: T) -> Option<T> {
        let (c, i) = split(n);
        if c >= self.chunks.len() {
            self.chunks.resize_with(c + 1, || None);
        }
        let chunk = self.chunks[c].get_or_insert_with(Chunk::new);
        let old = chunk.slots[i].replace(v);
        if old.is_none() {
            chunk.used += 1;
            self.len += 1;
        }
        old
    }

    /// Remove page `n`'s value, returning it.
    pub(crate) fn remove(&mut self, n: u32) -> Option<T> {
        let (c, i) = split(n);
        let slot = self.chunks.get_mut(c)?;
        let chunk = slot.as_mut()?;
        let old = chunk.slots[i].take();
        if old.is_some() {
            self.len -= 1;
            chunk.used -= 1;
            if chunk.used == 0 {
                *slot = None;
            }
        }
        old
    }

    /// Number of pages with a value.
    #[inline]
    pub(crate) fn len(&self) -> usize {
        self.len
    }

    /// Remove every value, releasing the chunks.
    pub(crate) fn clear(&mut self) {
        self.chunks.clear();
        self.len = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn insert_get_remove() {
        let mut m: PageMap<u32> = PageMap::default();
        assert!(m.get(0).is_none() && m.get(5000).is_none());
        assert_eq!(m.insert(1, 10), None);
        assert_eq!(m.insert(4097, 20), None);
        assert_eq!(m.insert(1, 11), Some(10));
        assert_eq!(m.len(), 2);
        assert_eq!(m.get(1), Some(&11));
        assert_eq!(m.get(4097), Some(&20));
        *m.get_mut(4097).unwrap() += 1;
        assert_eq!(m.remove(4097), Some(21));
        assert!(m.chunks[4097 >> CHUNK_BITS].is_none(), "empty chunk freed");
        assert_eq!(m.remove(4097), None);
        assert!(!m.contains_key(4097) && m.contains_key(1));
        assert_eq!(m.len(), 1);
        m.clear();
        assert_eq!(m.len(), 0);
        assert!(m.get(1).is_none());
    }
}
