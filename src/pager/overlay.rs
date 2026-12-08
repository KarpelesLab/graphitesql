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

use alloc::collections::BTreeMap;
use alloc::collections::btree_map::Entry;
use alloc::rc::Rc;
use alloc::vec::Vec;

/// One savepoint's undo log: page → its overlay entry before the first change
/// made while this savepoint was innermost (`None` = the page was not staged).
type UndoLog = BTreeMap<u32, Option<Rc<Vec<u8>>>>;

/// Staged (dirty) pages plus the per-savepoint undo logs.
#[derive(Clone, Default)]
pub(crate) struct Overlay {
    pages: BTreeMap<u32, Rc<Vec<u8>>>,
    /// One log per open savepoint, innermost last.
    undo: Vec<UndoLog>,
}

impl Overlay {
    pub(crate) fn new() -> Overlay {
        Overlay::default()
    }

    #[inline]
    fn record(&mut self, n: u32, old: Option<Rc<Vec<u8>>>) {
        if let Some(log) = self.undo.last_mut()
            && let Entry::Vacant(e) = log.entry(n)
        {
            e.insert(old);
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
        if let Some(log) = self.undo.last_mut()
            && let Entry::Vacant(e) = log.entry(n)
        {
            e.insert(Some(Rc::clone(cur)));
        }
        Some(Rc::make_mut(cur))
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
            self.pages.clear();
            return;
        }
        let pages = core::mem::take(&mut self.pages);
        for (n, old) in pages {
            self.record(n, Some(old));
        }
    }

    /// Drop every staged page and every savepoint log (commit / full rollback).
    pub(crate) fn reset(&mut self) {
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
            for (n, old) in log {
                parent.entry(n).or_insert(old);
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
        while self.undo.len() > idx {
            let log = self.undo.pop().expect("checked non-empty");
            for (n, old) in log {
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
