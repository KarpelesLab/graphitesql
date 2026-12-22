//! The write pager's staged-page overlay with an incremental savepoint undo log.
//!
//! Every page a write transaction changes is staged here (page number → full
//! page image) until commit. Savepoints — both user `SAVEPOINT`s and the
//! implicit per-statement savepoint that gives each DML statement its
//! all-or-nothing behavior — must be able to restore the overlay to the state
//! it had when they were opened.
//!
//! Snapshotting the whole overlay per savepoint is O(dirty pages) per
//! statement, which makes a long transaction of single-row statements
//! quadratic. Instead, like SQLite's statement journal (`pager.c`
//! `subjournalPage`), each open savepoint keeps an **undo log** holding the
//! *pre-image* of every page the first time it is touched while that savepoint
//! is the innermost one. Only pages actually modified cost anything:
//!
//! * staging a page records its previous overlay entry (`Some(bytes)`, or
//!   `None` if it was not staged) into the innermost log, once per page;
//! * `ROLLBACK TO` replays the logs from the innermost out to the target,
//!   restoring each recorded pre-image;
//! * `RELEASE` folds the released logs into the enclosing savepoint's log
//!   (keeping the enclosing log's older pre-image when both recorded a page).

use super::pagemap::PageMap;
use alloc::collections::BTreeSet;
use alloc::rc::Rc;
use alloc::vec::Vec;

/// The staged pages: an O(1) page-number index ([`PageMap`]) for the hot
/// fetch path, plus the ordered set of staged page numbers that commit and
/// the savepoint machinery iterate in page order.
#[derive(Clone, Default)]
struct Staged {
    map: PageMap<Rc<Vec<u8>>>,
    keys: BTreeSet<u32>,
}

impl Staged {
    #[inline]
    fn get(&self, n: &u32) -> Option<&Rc<Vec<u8>>> {
        self.map.get(*n)
    }

    #[inline]
    fn get_mut(&mut self, n: &u32) -> Option<&mut Rc<Vec<u8>>> {
        self.map.get_mut(*n)
    }

    #[inline]
    fn contains_key(&self, n: &u32) -> bool {
        self.map.contains_key(*n)
    }

    fn insert(&mut self, n: u32, v: Rc<Vec<u8>>) -> Option<Rc<Vec<u8>>> {
        let old = self.map.insert(n, v);
        if old.is_none() {
            self.keys.insert(n);
        }
        old
    }

    fn remove(&mut self, n: &u32) -> Option<Rc<Vec<u8>>> {
        let old = self.map.remove(*n);
        if old.is_some() {
            self.keys.remove(n);
        }
        old
    }

    /// Remove every page, returning them in page order.
    fn drain(&mut self) -> Vec<(u32, Rc<Vec<u8>>)> {
        let keys = core::mem::take(&mut self.keys);
        let out = keys
            .into_iter()
            .filter_map(|n| self.map.remove(n).map(|v| (n, v)))
            .collect();
        self.map.clear();
        out
    }

    fn clear(&mut self) {
        self.map.clear();
        self.keys.clear();
    }

    fn keys(&self) -> impl Iterator<Item = &u32> {
        self.keys.iter()
    }

    fn iter(&self) -> impl Iterator<Item = (&u32, &Rc<Vec<u8>>)> {
        self.keys
            .iter()
            .filter_map(move |n| self.map.get(*n).map(|v| (n, v)))
    }

    fn len(&self) -> usize {
        self.keys.len()
    }

    fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }
}

/// One savepoint's undo log: page → its overlay entry before the first change
/// made while this savepoint was innermost (`None` = the page was not staged).
/// Looked up on every page write under a savepoint, so indexed like the
/// staged pages ([`PageMap`]), with the page numbers kept for iteration.
#[derive(Clone, Default)]
struct UndoLog {
    map: PageMap<Option<Rc<Vec<u8>>>>,
    keys: Vec<u32>,
}

impl UndoLog {
    fn new() -> UndoLog {
        UndoLog::default()
    }

    fn is_empty(&self) -> bool {
        self.keys.is_empty()
    }

    /// Record `old` for page `n` unless the log already holds page `n`.
    #[inline]
    fn record(&mut self, n: u32, old: impl FnOnce() -> Option<Rc<Vec<u8>>>) {
        if !self.map.contains_key(n) {
            self.map.insert(n, old());
            self.keys.push(n);
        }
    }

    /// Every entry, in recording order.
    fn into_entries(self) -> impl Iterator<Item = (u32, Option<Rc<Vec<u8>>>)> {
        let UndoLog { mut map, keys } = self;
        keys.into_iter()
            .map(move |n| (n, map.remove(n).expect("recorded key")))
    }
}

/// Slots of [`FreeHints`] (a power of two).
const HINT_SLOTS: usize = 128;

/// One [`FreeHints`] slot.
#[derive(Clone, Copy, Default)]
struct HintSlot {
    /// The [`FreeHints::epoch`] the slot was filled in.
    epoch: u32,
    pgno: u32,
    /// The page's b-tree header (`hdr .. hdr + 8`) when the hint was taken.
    header: [u8; 8],
    n_free: i64,
}

/// The free space (`MemPage.nFree`) of staged b-tree pages as the b-tree
/// layer last left them, which SQLite keeps cached with each page in its
/// page cache. A hint is dropped by every change to its page made through
/// the overlay (and all of them by any wholesale change), so whoever writes
/// the page next — any cursor, on any b-tree — finds it still valid unless
/// the page changed since. Direct-mapped by page number.
#[derive(Clone, Default)]
struct FreeHints {
    /// Bumped to forget every slot at once (starts at 1 once allocated).
    epoch: u32,
    slots: Vec<HintSlot>,
}

impl FreeHints {
    #[inline]
    fn forget(&mut self, n: u32) {
        if let Some(s) = self.slots.get_mut(n as usize & (HINT_SLOTS - 1))
            && s.pgno == n
        {
            s.pgno = 0;
        }
    }

    #[inline]
    fn clear(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        if self.epoch == 0 {
            self.slots.clear();
        }
    }
}

/// Staged (dirty) pages plus the per-savepoint undo logs.
#[derive(Clone, Default)]
pub(crate) struct Overlay {
    pages: Staged,
    /// One log per open savepoint, innermost last.
    undo: Vec<UndoLog>,
    /// Bumped on every change to the staged pages (see [`Overlay::generation`]).
    generation: u64,
    /// The free space of staged b-tree pages (see [`FreeHints`]).
    hints: FreeHints,
}

impl Overlay {
    pub(crate) fn new() -> Overlay {
        Overlay::default()
    }

    /// A counter bumped by every change to the staged pages: comparing two
    /// readings tells whether anything was written in between.
    #[inline]
    pub(crate) fn generation(&self) -> u64 {
        self.generation
    }

    /// Make the generation larger than `generation` (after this overlay
    /// replaced a later one), so a generation is never seen twice.
    pub(crate) fn bump_past(&mut self, generation: u64) {
        self.generation = self.generation.max(generation) + 1;
        self.hints.clear();
    }

    /// The free space hint of staged page `n`: its `nFree` as the b-tree
    /// layer last left it, with the b-tree header bytes it had then (no
    /// change to the page has gone through this overlay since).
    #[inline]
    pub(crate) fn free_hint(&self, n: u32) -> Option<([u8; 8], i64)> {
        let s = self.hints.slots.get(n as usize & (HINT_SLOTS - 1))?;
        (s.pgno == n && s.epoch == self.hints.epoch).then_some((s.header, s.n_free))
    }

    /// Remember `n_free` as the free space of staged page `n`, whose
    /// b-tree header is `header` (8 bytes), until the page next changes.
    #[inline]
    pub(crate) fn set_free_hint(&mut self, n: u32, header: &[u8], n_free: i64) {
        let h = &mut self.hints;
        if h.slots.is_empty() {
            h.slots = alloc::vec![HintSlot::default(); HINT_SLOTS];
            h.epoch = h.epoch.max(1);
        }
        let Ok(header) = <[u8; 8]>::try_from(header) else {
            return;
        };
        let epoch = h.epoch;
        let s = &mut h.slots[n as usize & (HINT_SLOTS - 1)];
        s.epoch = epoch;
        s.pgno = n;
        s.header = header;
        s.n_free = n_free;
    }

    /// Drop the free space hint of page `n`.
    #[inline]
    pub(crate) fn forget_free_hint(&mut self, n: u32) {
        self.hints.forget(n);
    }

    #[inline]
    fn record(&mut self, n: u32, old: Option<Rc<Vec<u8>>>) {
        self.generation += 1;
        self.hints.forget(n);
        if let Some(log) = self.undo.last_mut() {
            log.record(n, || old);
        }
    }

    /// Stage `bytes` as the new image of page `n`.
    pub(crate) fn insert(&mut self, n: u32, bytes: Vec<u8>) {
        let old = self.pages.insert(n, Rc::new(bytes));
        self.record(n, old);
    }

    /// Mutable access to staged page `n` (which must be present), recording
    /// its pre-image for the innermost savepoint first. The pre-image shares
    /// the buffer (`Rc`), so the copy happens only in `Rc::make_mut`, once.
    pub(crate) fn get_mut(&mut self, n: u32) -> Option<&mut Vec<u8>> {
        let cur = self.pages.get_mut(&n)?;
        self.generation += 1;
        self.hints.forget(n);
        if let Some(log) = self.undo.last_mut() {
            log.record(n, || Some(Rc::clone(cur)));
        }
        Some(Rc::make_mut(cur))
    }

    /// The buffer of staged page `n` when it is unshared and empty — taken
    /// out by a caller of [`get_mut`](Self::get_mut), which already recorded
    /// the page's pre-image — to store the edited bytes back. Counts as a
    /// change.
    pub(crate) fn get_staged_unique(&mut self, n: u32) -> Option<&mut Vec<u8>> {
        let v = Rc::get_mut(self.pages.get_mut(&n)?)?;
        if !v.is_empty() {
            return None;
        }
        self.generation += 1;
        self.hints.forget(n);
        Some(v)
    }

    /// Drop page `n` from the overlay.
    pub(crate) fn remove(&mut self, n: &u32) {
        if let Some(old) = self.pages.remove(n) {
            self.record(*n, Some(old));
        }
    }

    /// Drop every staged page (recording pre-images for any open savepoint).
    pub(crate) fn clear(&mut self) {
        self.hints.clear();
        if self.undo.is_empty() {
            self.generation += 1;
            self.pages.clear();
            return;
        }
        for (n, old) in self.pages.drain() {
            self.record(n, Some(old));
        }
    }

    /// Drop every staged page and every savepoint log (commit / full rollback).
    pub(crate) fn reset(&mut self) {
        self.generation += 1;
        self.hints.clear();
        self.pages.clear();
        self.undo.clear();
    }

    #[inline]
    pub(crate) fn get(&self, n: &u32) -> Option<&Rc<Vec<u8>>> {
        self.pages.get(n)
    }

    #[inline]
    pub(crate) fn contains_key(&self, n: &u32) -> bool {
        self.pages.contains_key(n)
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &u32> {
        self.pages.keys()
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&u32, &Rc<Vec<u8>>)> {
        self.pages.iter()
    }

    pub(crate) fn len(&self) -> usize {
        self.pages.len()
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.pages.is_empty()
    }

    /// Open a savepoint (a new, empty innermost undo log).
    pub(crate) fn push_savepoint(&mut self) {
        self.undo.push(UndoLog::new());
    }

    /// Release savepoint `idx` and every savepoint nested inside it, keeping
    /// their changes: fold their logs into the enclosing savepoint's log.
    pub(crate) fn release(&mut self, idx: usize) {
        if idx >= self.undo.len() {
            return;
        }
        if idx == 0 {
            // No enclosing savepoint: the pre-images are simply discarded.
            self.undo.clear();
            return;
        }
        let released: Vec<UndoLog> = self.undo.drain(idx..).collect();
        let parent = self.undo.last_mut().expect("idx > 0");
        for log in released {
            if parent.is_empty() {
                // Nothing recorded yet: adopt the log wholesale.
                *parent = log;
                continue;
            }
            for (n, old) in log.into_entries() {
                parent.record(n, || old);
            }
        }
    }

    /// Restore the overlay to the state it had when savepoint `idx` was
    /// opened, discarding every savepoint nested inside it. Savepoint `idx`
    /// itself stays open (with an empty log).
    pub(crate) fn rollback_to(&mut self, idx: usize) {
        if idx >= self.undo.len() {
            return;
        }
        self.generation += 1;
        self.hints.clear();
        while self.undo.len() > idx {
            let log = self.undo.pop().expect("checked non-empty");
            for (n, old) in log.into_entries() {
                match old {
                    Some(bytes) => {
                        self.pages.insert(n, bytes);
                    }
                    None => {
                        self.pages.remove(&n);
                    }
                }
            }
        }
        self.undo.push(UndoLog::new());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec;

    #[test]
    fn nested_rollback_and_release() {
        let mut o = Overlay::new();
        o.insert(1, vec![1]);
        o.push_savepoint(); // sp0
        o.insert(1, vec![2]);
        o.insert(2, vec![2]);
        o.push_savepoint(); // sp1
        o.insert(1, vec![3]);
        o.remove(&2);
        o.insert(3, vec![3]);
        o.rollback_to(1);
        assert_eq!(o.get(&1).map(|v| v.as_slice()), Some(&[2u8][..]));
        assert_eq!(o.get(&2).map(|v| v.as_slice()), Some(&[2u8][..]));
        assert!(o.get(&3).is_none());
        o.insert(4, vec![4]);
        o.get_mut(1).unwrap()[0] = 9;
        o.release(1);
        o.rollback_to(0);
        assert_eq!(o.get(&1).map(|v| v.as_slice()), Some(&[1u8][..]));
        assert_eq!(o.len(), 1);
        o.insert(5, vec![5]);
        o.clear();
        o.rollback_to(0);
        assert_eq!(o.get(&1).map(|v| v.as_slice()), Some(&[1u8][..]));
        assert_eq!(o.len(), 1);
    }
}
