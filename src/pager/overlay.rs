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

/// One staged page: its image and what the b-tree layer last decoded of
/// it, kept with the page as SQLite keeps a page's `MemPage` with the page
/// in its cache.
#[derive(Clone)]
pub(crate) struct StagedPage {
    /// The page image.
    pub(crate) buf: Rc<Vec<u8>>,
    /// The page's free space (`MemPage.nFree`) as the b-tree layer last
    /// left it, -1 when unknown. Every change to the page other than a
    /// b-tree [`edit`](Overlay::edit) (which stores it afresh) resets it,
    /// so a value found here describes the page as it stands.
    pub(crate) n_free: i64,
    /// The id of the undo log ([`Overlay::log_id`]) known to hold this
    /// page's pre-image already (0: none known), so a page edited again
    /// under the same savepoint skips the undo-log lookup — SQLite's
    /// `pInJournal` / `subjRequiresPage` bit test.
    logged: u64,
}

impl StagedPage {
    /// A page `buf` of unknown free space.
    pub(crate) fn new(buf: Rc<Vec<u8>>) -> StagedPage {
        StagedPage {
            buf,
            n_free: -1,
            logged: 0,
        }
    }
}

/// The staged pages: an O(1) page-number index ([`PageMap`]) for the hot
/// fetch path, plus the ordered set of staged page numbers that commit and
/// the savepoint machinery iterate in page order.
#[derive(Clone, Default)]
struct Staged {
    map: PageMap<StagedPage>,
    keys: BTreeSet<u32>,
}

impl Staged {
    #[inline]
    fn get(&self, n: &u32) -> Option<&Rc<Vec<u8>>> {
        self.map.get(*n).map(|s| &s.buf)
    }

    #[inline]
    fn slot_mut(&mut self, n: &u32) -> Option<&mut StagedPage> {
        self.map.get_mut(*n)
    }

    #[inline]
    fn contains_key(&self, n: &u32) -> bool {
        self.map.contains_key(*n)
    }

    fn insert(&mut self, n: u32, buf: Rc<Vec<u8>>) -> Option<Rc<Vec<u8>>> {
        let old = self.map.insert(
            n,
            StagedPage {
                buf,
                n_free: -1,
                logged: 0,
            },
        );
        if old.is_none() {
            self.keys.insert(n);
        }
        old.map(|s| s.buf)
    }

    fn remove(&mut self, n: &u32) -> Option<Rc<Vec<u8>>> {
        let old = self.map.remove(*n);
        if old.is_some() {
            self.keys.remove(n);
        }
        old.map(|s| s.buf)
    }

    /// Remove every page, returning them in page order.
    fn drain(&mut self) -> Vec<(u32, Rc<Vec<u8>>)> {
        let keys = core::mem::take(&mut self.keys);
        let out = keys
            .into_iter()
            .filter_map(|n| self.map.remove(n).map(|v| (n, v.buf)))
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
            .filter_map(move |n| self.map.get(*n).map(|v| (n, &v.buf)))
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

/// Staged (dirty) pages plus the per-savepoint undo logs.
#[derive(Clone, Default)]
pub(crate) struct Overlay {
    pages: Staged,
    /// One log per open savepoint, innermost last.
    undo: Vec<UndoLog>,
    /// Bumped on every change to the staged pages (see [`Overlay::generation`]).
    generation: u64,
    /// The id of the innermost undo log: a fresh value each time a log
    /// becomes innermost by being opened (see [`StagedPage::logged`]).
    log_id: u64,
    /// The last id handed out.
    last_log_id: u64,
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
    }

    /// Staged page `n` for an in-place edit by the b-tree layer: its
    /// pre-image is recorded for the innermost savepoint first (as by
    /// [`get_mut`](Self::get_mut)) and the change counted. The caller makes
    /// the buffer unique (`Rc::make_mut`, which copies only when the
    /// pre-image or a reader shares it) and leaves in
    /// [`n_free`](StagedPage::n_free) the page's free space after the edit
    /// (or -1); the value found there on entry describes the page before
    /// it.
    #[inline]
    pub(crate) fn edit(&mut self, n: u32) -> Option<&mut StagedPage> {
        let slot = self.pages.slot_mut(&n)?;
        self.generation += 1;
        if slot.logged != self.log_id {
            record_edit(&mut self.undo, n, slot, self.log_id);
        }
        Some(slot)
    }

    /// The free space recorded for staged page `n` (see
    /// [`StagedPage::n_free`]); -1 when unknown or not staged.
    #[inline]
    pub(crate) fn n_free(&self, n: u32) -> i64 {
        self.pages.map.get(n).map_or(-1, |s| s.n_free)
    }

    /// Record `n_free` as the free space of staged page `n`.
    #[inline]
    pub(crate) fn set_n_free(&mut self, n: u32, n_free: i64) {
        if let Some(s) = self.pages.slot_mut(&n) {
            s.n_free = n_free;
        }
    }

    #[inline]
    fn record(&mut self, n: u32, old: Option<Rc<Vec<u8>>>) {
        self.generation += 1;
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
        let cur = self.pages.slot_mut(&n)?;
        self.generation += 1;
        cur.n_free = -1;
        if let Some(log) = self.undo.last_mut() {
            log.record(n, || Some(Rc::clone(&cur.buf)));
        }
        Some(Rc::make_mut(&mut cur.buf))
    }

    /// The buffer of staged page `n` when it is unshared and empty — taken
    /// out by a caller of [`get_mut`](Self::get_mut), which already recorded
    /// the page's pre-image — to store the edited bytes back. Counts as a
    /// change.
    pub(crate) fn get_staged_unique(&mut self, n: u32) -> Option<&mut Vec<u8>> {
        let slot = self.pages.slot_mut(&n)?;
        let v = Rc::get_mut(&mut slot.buf)?;
        if !v.is_empty() {
            return None;
        }
        self.generation += 1;
        slot.n_free = -1;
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
        self.new_log_id();
    }

    /// Give the innermost undo log a fresh id: no staged page is known to
    /// be recorded in it.
    fn new_log_id(&mut self) {
        self.last_log_id += 1;
        self.log_id = self.last_log_id;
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
        self.new_log_id();
    }
}

/// [`Overlay::edit`] past its common case: record staged page `n`'s
/// pre-image in the innermost undo log (if any) unless already there, and
/// stamp the page with that log's id.
#[inline]
fn record_edit(undo: &mut [UndoLog], n: u32, slot: &mut StagedPage, log_id: u64) {
    if let Some(log) = undo.last_mut() {
        log.record(n, || Some(Rc::clone(&slot.buf)));
        slot.logged = log_id;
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
