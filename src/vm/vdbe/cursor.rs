//! Cursors: `VdbeCursor` (vdbeInt.h) and a port of the `BtCursor`
//! navigation of btree.c (`moveToRoot`, `moveToChild`, `moveToParent`,
//! `sqlite3BtreeFirst/Last/Next/Previous`, `sqlite3BtreeTableMoveto`,
//! `sqlite3BtreeIndexMoveto`, save/restore of the cursor position).
//!
//! A `BtCursor` holds a stack of parsed page snapshots. Pages are
//! reference-counted and the write pager is copy-on-write, so a snapshot stays
//! internally consistent after a write but no longer reflects the tree: before
//! a b-tree is modified every other cursor on it is *saved*
//! ([`BtCursor::save_position`]) and restored lazily by a key seek, exactly
//! like `saveAllCursors` / `restoreCursorPosition` in btree.c. Writes
//! themselves go through `crate::btree`'s keyed insert/delete functions; the
//! writing cursor saves the written key afterwards.

use super::mem::Mem;
use super::record::{
    CmpKind, UnpackedRecord, record_compare_general, record_compare_int, record_compare_string,
    record_unpack, sqlite3_vdbe_record_compare,
};
use crate::btree::cursor::read_payload;
use crate::btree::page::{BtreePage, PageType, Payload};
use crate::error::{Error, Result};
use crate::pager::{BtPager, Page, PageSource, WritePager};
use crate::value::Collation;
use crate::vm::schema::{KEYINFO_ORDER_DESC, KeyInfo};
use alloc::rc::Rc;
use alloc::vec::Vec;

/// `CURSOR_VALID`.
pub const CURSOR_VALID: u8 = 0;
/// `CURSOR_INVALID`.
pub const CURSOR_INVALID: u8 = 1;
/// `CURSOR_SKIPNEXT`.
pub const CURSOR_SKIPNEXT: u8 = 2;
/// `CURSOR_REQUIRESEEK`.
pub const CURSOR_REQUIRESEEK: u8 = 3;
/// `CURSOR_FAULT`.
pub const CURSOR_FAULT: u8 = 4;

/// `BTCURSOR_MAX_DEPTH`.
const BTCURSOR_MAX_DEPTH: usize = 20;

#[cfg_attr(feature = "fuzzcov", track_caller)]
fn corrupt(what: &str) -> Error {
    crate::fuzzcov::corrupt(alloc::format!("database disk image is malformed ({what})"))
}

/// A b-tree cursor (`struct BtCursor`).
pub struct BtCursor {
    /// `pgnoRoot`.
    pub root: u32,
    /// `pKeyInfo`: `None` for a table (intkey) b-tree.
    pub key_info: Option<Rc<KeyInfo>>,
    /// `eState`.
    pub e_state: u8,
    /// `skipNext`.
    pub skip_next: i32,
    /// `BTCF_AtLast`.
    at_last: bool,
    /// `apPage[]` + `pPage`, each with its `aiIdx[]`/`ix`.
    stack: PageStack,
    /// `nKey`: saved rowid (table) or key length (index).
    n_key: i64,
    /// `pKey`: saved index key (`None` when nothing is saved).
    p_key: Option<Vec<u8>>,
    /// The pages that `moveToRoot` last released, by depth (`spare[d]` was
    /// at depth `d`), so that a following descent through the same pages
    /// takes them back instead of fetching them from the pager again (each
    /// is moved, not shared, so that a write to the page need not copy
    /// it). Kept only while the b-tree is unchanged (see
    /// [`epoch`](Self::epoch)), and across executions of a statement by a
    /// recycled cursor (SQLite's page cache keeps the pages decoded).
    spare: Vec<Option<(BtreePage, usize)>>,
    /// The leaf [`table_descend`](Self::table_descend) last reached and the
    /// keys it holds, `(pgno, lo, hi)`: the keys in `(lo, hi]` are on it
    /// (`pgno` 0: unknown). Used only with [`reuse_pages`](Self::reuse_pages)
    /// (the tree cannot change), by [`table_moveto`](Self::table_moveto).
    leaf_bounds: (u32, i64, i64),
    /// The rowid of the cell a table seek of a read-only statement last
    /// landed on exactly, `(pgno, ix, rowid)` (`pgno` 0: none): while the
    /// cursor is still there, the next seek compares with it without
    /// reading the cell (`pCur->info.nKey` with `BTCF_ValidNKey`).
    key_stamp: (u32, usize, i64),
    /// Whether nothing can modify the b-tree while the cursor is open
    /// (a read-only statement), so released page snapshots stay current
    /// and may be reused. Anything that saves the cursor position (a write
    /// elsewhere) drops them.
    pub reuse_pages: bool,
    /// Whether the cursor still sits where its last
    /// [`index_moveto`](Self::index_moveto) left it, on a leaf, with no
    /// write to the b-tree since: the seek result then places an
    /// `OP_IdxInsert` of the sought key without re-checking the slot
    /// (`sqlite3BtreeInsert` trusting `seekResult`). Every other movement
    /// or write clears it.
    seek_valid: bool,
    /// The database's usable page size, read from the pager whenever the
    /// root page is loaded (so the row-reading paths need not ask the
    /// pager for it on every row).
    usable: usize,
    /// `BTREE_BULKLOAD` (`OPFLAG_BULKCSR` on `OP_OpenWrite`): balance as a
    /// bulk load (new pages near the start of the file, no rightward
    /// redistribution).
    pub bulk: bool,
    /// The allocations of this cursor's b-tree writes, kept for the next
    /// one (and across executions of a statement, with the cursor object).
    wbuf: crate::btree::engine::WriteScratch,
    // Page reuse on a writable pager (field appended at the end):
    /// The pager's [`btree_epoch`](crate::pager::PageSource::btree_epoch)
    /// of this cursor's b-tree at the last `moveToRoot` (or after the
    /// cursor's own last write, which leaves its path valid): when it is
    /// unchanged at the next one, no page of the b-tree was written in
    /// between and the pages below the root are kept as
    /// [`spare`](Self::spare)s, as with [`reuse_pages`](Self::reuse_pages).
    epoch: Option<[u64; 3]>,
    // Cursor pinning (field appended at the end):
    /// `BTCF_Pinned` (`OP_CursorLock`): saving the cursor's position, which
    /// a write to its b-tree through another cursor requires, fails with
    /// `SQLITE_CONSTRAINT_PINNED`.
    pub pinned: bool,
    // Write bookkeeping (field appended at the end):
    /// `BTCF_Multiple`: another cursor may be open on the same b-tree, so a
    /// write through this one must save the others first
    /// (`saveAllCursors`). Set unless the program's cursors were checked
    /// when this one opened.
    pub multiple: bool,
    // Restore hints (fields appended at the end):
    /// Where a table cursor was when it saved its position, root first
    /// (`(pgno, ix)` of each page of its path), on a pager that tracks
    /// changes to the shape of its b-trees
    /// ([`PageSource::shape_gen`]); empty when there is none.
    hint: Vec<(u32, u32)>,
    /// The pager's [`shape_gen`](PageSource::shape_gen) when
    /// [`hint`](Self::hint) was taken: while it is unchanged, no page of
    /// the path was split, merged, freed or rebalanced, so the saved row,
    /// if it still exists, is on the hinted leaf, a cell or two away at
    /// most, and the path to it is the hinted one.
    hint_shape: u64,
}

/// Whether the b-tree epoch `now` is known and equal to `then`. Compared
/// word by word in registers: the array comparison (`raw_eq`) reloads the
/// just-stored words with a wider vector load, which store forwarding
/// cannot serve.
#[inline(always)]
fn same_epoch(now: &Option<[u64; 3]>, then: &Option<[u64; 3]>) -> bool {
    match (now, then) {
        (Some(a), Some(b)) => (a[0] ^ b[0]) | (a[1] ^ b[1]) | (a[2] ^ b[2]) == 0,
        _ => false,
    }
}

/// The pages from the root to the cursor's page (`apPage[]` + `pPage`),
/// each with its cell index. The current page is held apart from its
/// ancestors so that reading it (every `OP_Column` / `OP_Next`) does not
/// go through the ancestors' buffer.
#[derive(Default)]
struct PageStack {
    /// The pages above the current one, root first (each `Some`: the
    /// `Option` lets the vector trade places with a cursor's spare pages).
    anc: Vec<Option<(BtreePage, usize)>>,
    /// The current page (`None`: the stack is empty).
    top: Option<(BtreePage, usize)>,
    /// The rowid of the current cell of a table leaf once read
    /// (`pCur->info.nKey` with `BTCF_ValidNKey`): forgotten whenever the
    /// current page or cell changes.
    top_key: core::cell::Cell<Option<i64>>,
}

impl PageStack {
    #[inline(always)]
    fn last(&self) -> Option<&(BtreePage, usize)> {
        self.top.as_ref()
    }

    #[inline(always)]
    fn last_mut(&mut self) -> Option<&mut (BtreePage, usize)> {
        self.top_key.set(None);
        self.top.as_mut()
    }

    #[inline]
    fn len(&self) -> usize {
        self.anc.len() + self.top.is_some() as usize
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.top.is_none()
    }

    #[inline(always)]
    fn push(&mut self, e: (BtreePage, usize)) {
        self.top_key.set(None);
        if let Some(t) = self.top.replace(e) {
            self.anc.push(Some(t));
        }
    }

    #[inline]
    fn pop(&mut self) -> Option<(BtreePage, usize)> {
        self.top_key.set(None);
        let t = self.top.take();
        self.top = self.anc.pop().flatten();
        t
    }

    /// Drop the current page (before the b-tree layer edits it, so that the
    /// pager need not copy it), keeping its ancestors: the stack then holds
    /// no current page until [`push`](Self::push) gives it one back.
    #[inline(always)]
    fn release_top(&mut self) {
        self.top_key.set(None);
        self.top = None;
    }

    #[inline]
    fn clear(&mut self) {
        self.anc.clear();
        self.top = None;
        self.top_key.set(None);
    }

    /// The pages above the current one, root first.
    #[inline]
    fn ancestors(&self) -> impl Iterator<Item = &(BtreePage, usize)> {
        self.anc.iter().flatten()
    }

    /// Make `spare` the stack's pages, root first, leaving the stack empty
    /// (the vectors trade places, so the ancestors are not moved).
    #[inline]
    fn move_to_spare(&mut self, spare: &mut Vec<Option<(BtreePage, usize)>>) {
        spare.clear();
        core::mem::swap(spare, &mut self.anc);
        spare.push(self.top.take());
        self.top_key.set(None);
    }
}

impl BtCursor {
    /// A cursor on the b-tree rooted at `root` (`sqlite3BtreeCursor`).
    pub fn new(root: u32, key_info: Option<Rc<KeyInfo>>) -> BtCursor {
        BtCursor {
            root,
            key_info,
            e_state: CURSOR_INVALID,
            skip_next: 0,
            at_last: false,
            stack: PageStack::default(),
            n_key: 0,
            p_key: None,
            spare: Vec::new(),
            leaf_bounds: (0, 0, 0),
            key_stamp: (0, 0, 0),
            reuse_pages: false,
            seek_valid: false,
            usable: 0,
            bulk: false,
            wbuf: Default::default(),
            epoch: None,
            pinned: false,
            multiple: true,
            hint: Vec::new(),
            hint_shape: 0,
        }
    }

    /// [`new`](Self::new) reusing `self`'s page-stack allocation
    /// (a cursor slot recycled across executions of a statement).
    #[inline(always)]
    pub fn recycle(&mut self, root: u32, key_info: Option<Rc<KeyInfo>>) {
        // The pages parked by `park` stay for a cursor on the same b-tree
        // (whose epoch then tells whether they are still current: it also
        // tells the pager apart), the rest of the state goes.
        if root != self.root || key_info.is_none() != self.key_info.is_none() {
            self.spare.clear();
            self.epoch = None;
        }
        // Field by field (every field of `new`), keeping the allocations.
        self.root = root;
        self.key_info = key_info;
        self.e_state = CURSOR_INVALID;
        self.skip_next = 0;
        self.at_last = false;
        self.stack.clear();
        self.n_key = 0;
        self.p_key = None;
        self.leaf_bounds = (0, 0, 0);
        self.key_stamp = (0, 0, 0);
        self.reuse_pages = false;
        self.seek_valid = false;
        self.usable = 0;
        self.bulk = false;
        self.pinned = false;
        self.multiple = true;
    }

    /// Close the cursor for [`recycle`](Self::recycle), parking the pages
    /// it holds as [`spare`](Self::spare)s when the pager can tell later
    /// whether they are still current (see [`epoch`](Self::epoch)).
    #[inline(always)]
    pub fn park(&mut self) {
        if self.epoch.is_some() && !self.stack.is_empty() {
            self.stack.move_to_spare(&mut self.spare);
        } else {
            self.stack.clear();
            self.spare.clear();
        }
        self.seek_valid = false;
        self.leaf_bounds = (0, 0, 0);
        self.p_key = None;
        self.e_state = CURSOR_INVALID;
        self.at_last = false;
    }

    /// Whether this cursor is on a table (intkey) b-tree.
    #[inline]
    pub fn is_intkey(&self) -> bool {
        self.key_info.is_none()
    }

    /// `sqlite3BtreeClearCursor`.
    pub fn clear(&mut self) {
        self.seek_valid = false;
        self.stack.clear();
        self.spare.clear();
        self.leaf_bounds = (0, 0, 0);
        self.p_key = None;
        self.e_state = CURSOR_INVALID;
        self.at_last = false;
    }

    #[inline]
    fn page(&self) -> &BtreePage {
        &self.stack.last().expect("cursor has a page").0
    }

    /// The page the cursor is on and its cell index (`pPage`, `ix`).
    #[inline(always)]
    pub fn cur_entry(&self) -> Option<(&BtreePage, usize)> {
        self.stack.last().map(|(p, ix)| (p, *ix))
    }

    /// `pCur->ix`.
    #[inline]
    pub fn ix(&self) -> usize {
        self.stack.last().map_or(0, |e| e.1)
    }

    #[inline]
    fn set_ix(&mut self, ix: usize) {
        if let Some(e) = self.stack.last_mut() {
            e.1 = ix;
        }
    }

    #[inline(always)]
    fn load<P: PageSource + ?Sized>(&self, pg: &P, pgno: u32) -> Result<BtreePage> {
        if let Some(p) = pg.page_in_range(pgno)?
            && let Some(bp) = BtreePage::parse_kind(p, self.is_intkey())
        {
            return Ok(bp);
        }
        self.load_slow(pg, pgno)
    }

    /// [`load`](Self::load) of a page that is out of range, malformed or of
    /// the wrong kind: the error.
    #[cold]
    #[inline(never)]
    fn load_slow<P: PageSource + ?Sized>(&self, pg: &P, pgno: u32) -> Result<BtreePage> {
        if pgno == 0 || pgno > pg.page_count() {
            return Err(corrupt("page number out of range"));
        }
        let bp = BtreePage::parse(pg.page(pgno)?)?;
        if bp.page_type().is_table() != self.is_intkey() {
            return Err(corrupt("b-tree page of the wrong kind"));
        }
        Ok(bp)
    }

    /// `moveToRoot`: returns `Ok(false)` for `SQLITE_EMPTY`.
    #[inline]
    pub fn move_to_root(&mut self, pg: &dyn PageSource) -> Result<bool> {
        self.seek_valid = false;
        // The common case of a b-tree that is one page (a small ephemeral
        // table or index): the cursor is on the root already, which is
        // still current.
        if self.e_state < CURSOR_REQUIRESEEK
            && self.stack.anc.is_empty()
            && self.spare.is_empty()
            && let Some((p, _)) = &self.stack.top
            && p.page_type().is_leaf()
            && p.number() == self.root
            && (self.reuse_pages || same_epoch(&pg.btree_epoch(self.root), &self.epoch))
        {
            let n = p.num_cells();
            self.set_ix(0);
            self.at_last = false;
            self.e_state = if n > 0 { CURSOR_VALID } else { CURSOR_INVALID };
            return Ok(n > 0);
        }
        self.move_to_root_slow(pg)
    }

    /// [`move_to_root`](Self::move_to_root) past its common case.
    #[inline(never)]
    fn move_to_root_slow(&mut self, pg: &dyn PageSource) -> Result<bool> {
        if self.e_state >= CURSOR_REQUIRESEEK {
            if self.e_state == CURSOR_FAULT {
                return Err(corrupt("cursor fault"));
            }
            self.clear();
        }
        if self.stack.is_empty() {
            if self.root == 0 {
                self.e_state = CURSOR_INVALID;
                return Ok(false);
            }
            // The pages parked by an earlier execution, if the b-tree has
            // not changed since.
            let now = pg.btree_epoch(self.root);
            let parked = match self.spare.first_mut() {
                Some(slot) if same_epoch(&now, &self.epoch) => slot.take(),
                _ => None,
            };
            let root = match parked {
                Some((p, _)) if p.number() == self.root => p,
                _ => {
                    self.spare.clear();
                    self.load(pg, self.root)?
                }
            };
            self.stack.push((root, 0));
            self.usable = pg.usable_size();
            self.epoch = now;
        } else if self.reuse_pages {
            self.keep_spares();
        } else {
            // On a writable pager the pages are kept only while nothing has
            // been written to the b-tree since they were read.
            let now = pg.btree_epoch(self.root);
            if same_epoch(&now, &self.epoch) {
                self.keep_spares();
            } else {
                self.spare.clear();
                self.stack.clear();
                let root = self.load(pg, self.root)?;
                self.stack.push((root, 0));
                self.epoch = now;
            }
        }
        self.set_ix(0);
        self.at_last = false;
        let p = self.page();
        if p.num_cells() > 0 {
            self.e_state = CURSOR_VALID;
            Ok(true)
        } else if !p.page_type().is_leaf() {
            if self.root != 1 {
                return Err(corrupt("empty interior root"));
            }
            let sub = p.right_pointer();
            self.e_state = CURSOR_VALID;
            self.move_to_child(pg, sub)?;
            Ok(true)
        } else {
            self.e_state = CURSOR_INVALID;
            Ok(false)
        }
    }

    /// Back to the root, keeping the pages of the path as
    /// [`spare`](Self::spare)s (`spare[d]` the page at depth `d`).
    #[inline]
    fn keep_spares(&mut self) {
        if self.stack.anc.is_empty() {
            // The root is the current page already.
            self.spare.clear();
            return;
        }
        self.stack.move_to_spare(&mut self.spare);
        let root = self.spare[0].take().expect("the root").0;
        self.stack.push((root, 0));
    }

    /// `moveToChild`.
    fn move_to_child(&mut self, pg: &dyn PageSource, pgno: u32) -> Result<()> {
        if self.stack.len() >= BTCURSOR_MAX_DEPTH {
            return Err(corrupt("b-tree too deep"));
        }
        let reused = match self.spare.get_mut(self.stack.len()) {
            Some(slot) if slot.as_ref().is_some_and(|(p, _)| p.number() == pgno) => {
                slot.take().map(|(p, _)| p)
            }
            _ => None,
        };
        let child = match reused {
            Some(p) => p,
            None => self.load(pg, pgno)?,
        };
        if child.num_cells() < 1 {
            return Err(corrupt("empty child page"));
        }
        self.stack.push((child, 0));
        Ok(())
    }

    /// `moveToParent`.
    #[inline]
    fn move_to_parent(&mut self) {
        self.stack.pop();
    }

    /// `moveToLeftmost`.
    fn move_to_leftmost(&mut self, pg: &dyn PageSource) -> Result<()> {
        while !self.page().page_type().is_leaf() {
            let c = self.page().child_pointer(self.ix())?;
            self.move_to_child(pg, c)?;
        }
        Ok(())
    }

    /// `moveToRightmost`.
    fn move_to_rightmost(&mut self, pg: &dyn PageSource) -> Result<()> {
        while !self.page().page_type().is_leaf() {
            let n = self.page().num_cells();
            let c = self.page().right_pointer();
            self.set_ix(n);
            self.move_to_child(pg, c)?;
        }
        let n = self.page().num_cells();
        self.set_ix(n - 1);
        Ok(())
    }

    /// `sqlite3BtreeFirst`: `Ok(true)` if the table is empty.
    pub fn first(&mut self, pg: &dyn PageSource) -> Result<bool> {
        if self.move_to_root(pg)? {
            self.move_to_leftmost(pg)?;
            Ok(false)
        } else {
            Ok(true)
        }
    }

    /// `sqlite3BtreeLast`: `Ok(true)` if the table is empty.
    pub fn last(&mut self, pg: &dyn PageSource) -> Result<bool> {
        // On the last entry, a key that sorts after everything (OP_SeekEnd's
        // `seekResult = -1`) is inserted right here without another seek.
        if self.e_state == CURSOR_VALID && self.at_last {
            self.seek_valid = true;
            return Ok(false);
        }
        if self.move_to_root(pg)? {
            self.move_to_rightmost(pg)?;
            self.at_last = true;
            self.seek_valid = true;
            Ok(false)
        } else {
            Ok(true)
        }
    }

    /// `sqlite3BtreeEof`.
    #[inline]
    pub fn eof(&self) -> bool {
        self.e_state != CURSOR_VALID
    }

    /// The common case of [`next`](Self::next), which needs no pager: a
    /// valid cursor on a leaf that has a next cell moves to it (`true`);
    /// otherwise nothing happens (`false`) and `next` must be called.
    #[inline(always)]
    pub fn next_in_leaf(&mut self) -> bool {
        if self.e_state == CURSOR_VALID
            && let Some((p, ix)) = self.stack.last_mut()
            && *ix + 1 < p.num_cells()
            && p.page_type().is_leaf()
        {
            *ix += 1;
            self.seek_valid = false;
            self.at_last = false;
            return true;
        }
        false
    }

    /// `sqlite3BtreeNext`: `Ok(false)` is `SQLITE_DONE`.
    #[inline]
    pub fn next(&mut self, pg: &dyn PageSource) -> Result<bool> {
        // The common case inline (as in C): a valid cursor on a leaf that
        // has a next cell.
        if self.e_state == CURSOR_VALID
            && let Some((p, ix)) = self.stack.last_mut()
            && *ix + 1 < p.num_cells()
            && p.page_type().is_leaf()
        {
            *ix += 1;
            self.seek_valid = false;
            self.at_last = false;
            return Ok(true);
        }
        self.next_slow(pg)
    }

    /// [`next`](Self::next) off the end of a page, or of a cursor that is
    /// not valid (`btreeNext`).
    #[inline(never)]
    fn next_slow(&mut self, pg: &dyn PageSource) -> Result<bool> {
        self.seek_valid = false;
        self.at_last = false;
        if self.e_state != CURSOR_VALID {
            self.restore(pg)?;
            if self.e_state == CURSOR_INVALID {
                return Ok(false);
            }
            if self.e_state == CURSOR_SKIPNEXT {
                self.e_state = CURSOR_VALID;
                if self.skip_next > 0 {
                    return Ok(true);
                }
            }
        }
        let ix = self.ix() + 1;
        self.set_ix(ix);
        let (n, leaf) = {
            let p = self.page();
            (p.num_cells(), p.page_type().is_leaf())
        };
        if ix >= n {
            if !leaf {
                let c = self.page().right_pointer();
                self.move_to_child(pg, c)?;
                self.move_to_leftmost(pg)?;
                return Ok(true);
            }
            loop {
                if self.stack.len() == 1 {
                    self.e_state = CURSOR_INVALID;
                    return Ok(false);
                }
                self.move_to_parent();
                if self.ix() < self.page().num_cells() {
                    break;
                }
            }
            if self.is_intkey() {
                return self.next_slow(pg);
            }
            return Ok(true);
        }
        if !leaf {
            self.move_to_leftmost(pg)?;
        }
        Ok(true)
    }

    /// `sqlite3BtreePrevious`: `Ok(false)` is `SQLITE_DONE`.
    pub fn previous(&mut self, pg: &dyn PageSource) -> Result<bool> {
        self.seek_valid = false;
        self.at_last = false;
        if self.e_state != CURSOR_VALID {
            self.restore(pg)?;
            if self.e_state == CURSOR_INVALID {
                return Ok(false);
            }
            if self.e_state == CURSOR_SKIPNEXT {
                self.e_state = CURSOR_VALID;
                if self.skip_next < 0 {
                    return Ok(true);
                }
            }
        }
        if !self.page().page_type().is_leaf() {
            let c = self.page().child_pointer(self.ix())?;
            self.move_to_child(pg, c)?;
            self.move_to_rightmost(pg)?;
            return Ok(true);
        }
        while self.ix() == 0 {
            if self.stack.len() == 1 {
                self.e_state = CURSOR_INVALID;
                return Ok(false);
            }
            self.move_to_parent();
        }
        let ix = self.ix() - 1;
        self.set_ix(ix);
        if self.is_intkey() && !self.page().page_type().is_leaf() {
            return self.previous(pg);
        }
        Ok(true)
    }

    /// `sqlite3BtreeTableMoveto`: position near `int_key`; returns `*pRes`.
    pub fn table_moveto(
        &mut self,
        pg: &dyn PageSource,
        int_key: i64,
        bias_right: bool,
    ) -> Result<i32> {
        self.seek_valid = false;
        if self.e_state == CURSOR_VALID && self.page().page_type().is_leaf() {
            let (pgno, ix) = (self.page().number(), self.ix());
            let (s_pgno, s_ix, s_key) = self.key_stamp;
            let cur = if self.reuse_pages && s_pgno == pgno && s_ix == ix {
                s_key
            } else {
                self.integer_key()?
            };
            if cur == int_key {
                return Ok(0);
            }
            if cur < int_key {
                if self.at_last {
                    return Ok(-1);
                }
                // `pCur->info.nKey+1 == intKey`: the next cell.
                let p = self.page();
                if cur + 1 == int_key && ix + 1 < p.num_cells() {
                    let next = match p.table_key(ix + 1) {
                        Some(k) => k,
                        None => p.table_leaf_rowid(ix + 1)?,
                    };
                    if next == int_key {
                        self.set_ix(ix + 1);
                        self.key_stamp = (pgno, ix + 1, int_key);
                        return Ok(0);
                    }
                }
                // On the b-tree's last leaf, a key past its last cell (an
                // append, e.g. the `OP_NotExists` of an INSERT of
                // increasing rowids) goes after that cell: where a descent
                // from the root would leave the cursor.
                if self.on_last_page() {
                    let n = p.num_cells();
                    let last = if ix + 1 == n {
                        cur
                    } else {
                        match p.table_key(n - 1) {
                            Some(k) => k,
                            None => p.table_leaf_rowid(n - 1)?,
                        }
                    };
                    if last < int_key {
                        self.set_ix(n - 1);
                        return Ok(-1);
                    }
                }
            }
            // The key falls inside the current leaf's key range (the
            // `nKey+1 == intKey` / `sqlite3BtreeNext` shortcut of
            // `sqlite3BtreeTableMoveto`, generalised): a descent from the
            // root would end on this very leaf, so search it directly. In a
            // tree that cannot change, the range the last descent found for
            // this leaf answers without reading its first and last cells.
            let (pgno, lo, hi) = self.leaf_bounds;
            if self.reuse_pages && pgno != 0 && pgno == self.page().number() {
                if lo < int_key && int_key <= hi {
                    return self.table_search_leaf(int_key, bias_right);
                }
            } else if self.leaf_covers(int_key)? {
                return self.table_search_leaf(int_key, bias_right);
            }
        }
        if !self.move_to_root(pg)? {
            return Ok(-1);
        }
        self.table_descend(pg, int_key, bias_right)
    }

    /// Whether the current (valid, leaf) table page holds keys on both sides
    /// of `int_key` (inclusive), so `int_key`'s slot is on this leaf.
    #[inline]
    fn leaf_covers(&self, int_key: i64) -> Result<bool> {
        let p = self.page();
        let n = p.num_cells();
        if n == 0 {
            return Ok(false);
        }
        let key_at = |i: usize| match p.table_key(i) {
            Some(k) => Ok(k),
            None => p.table_leaf_rowid(i),
        };
        Ok(key_at(0)? <= int_key && int_key <= key_at(n - 1)?)
    }

    /// The leaf-level binary search of [`table_moveto`](Self::table_moveto)
    /// on the current leaf page.
    fn table_search_leaf(&mut self, int_key: i64, bias_right: bool) -> Result<i32> {
        let p = self.page();
        if let Some((_, idx, c)) = p.table_search(int_key, bias_right) {
            if c == 0 {
                self.key_stamp = (p.number(), idx as usize, int_key);
            }
            self.set_ix(idx as usize);
            if c == 0 {
                self.stack.top_key.set(Some(int_key));
            }
            return Ok(c);
        }
        let n = p.num_cells();
        let mut lwr: i64 = 0;
        let mut upr: i64 = n as i64 - 1;
        let mut idx: i64 = if bias_right { upr } else { upr >> 1 };
        let c;
        loop {
            let k = match p.table_key(idx as usize) {
                Some(k) => k,
                None => p.table_leaf_rowid(idx as usize)?,
            };
            if k < int_key {
                lwr = idx + 1;
                if lwr > upr {
                    c = -1;
                    break;
                }
            } else if k > int_key {
                upr = idx - 1;
                if lwr > upr {
                    c = 1;
                    break;
                }
            } else {
                c = 0;
                break;
            }
            idx = (lwr + upr) >> 1;
        }
        self.set_ix(idx as usize);
        Ok(c)
    }

    /// The descent of [`table_moveto`](Self::table_moveto) from the root.
    fn table_descend(
        &mut self,
        pg: &dyn PageSource,
        int_key: i64,
        bias_right: bool,
    ) -> Result<i32> {
        // The key range of the current page, `(lo, hi]` (`known`: exact).
        let (mut lo, mut hi, mut known) = (i64::MIN, i64::MAX, self.reuse_pages);
        self.leaf_bounds = (0, 0, 0);
        loop {
            let p = self.page();
            let leaf = p.page_type() == PageType::LeafTable;
            if let Some((lwr, idx, c, lo_key, hi_key)) = p.table_search_bounds(int_key, bias_right)
            {
                if leaf {
                    let pgno = if known { p.number() } else { 0 };
                    if c == 0 {
                        self.key_stamp = (p.number(), idx as usize, int_key);
                    }
                    self.set_ix(idx as usize);
                    if c == 0 {
                        self.stack.top_key.set(Some(int_key));
                    }
                    self.leaf_bounds = (pgno, lo, hi);
                    return Ok(c);
                }
                let lwr = lwr as usize;
                if lwr > 0 {
                    match lo_key {
                        Some(k) => lo = k,
                        None => known = false,
                    }
                }
                if lwr < p.num_cells() {
                    match hi_key {
                        Some(k) => hi = k,
                        None => known = false,
                    }
                }
                let child = match p.child_pgno(lwr) {
                    Some(c) => c,
                    None => p.child_pointer(lwr)?,
                };
                self.set_ix(lwr);
                self.move_to_child(pg, child)?;
                continue;
            }
            known = false;
            let n = p.num_cells();
            let mut lwr: i64 = 0;
            let mut upr: i64 = n as i64 - 1;
            let mut idx: i64 = if bias_right { upr } else { upr >> 1 };
            let c;
            loop {
                let k = match p.table_key(idx as usize) {
                    Some(k) => k,
                    None if leaf => p.table_leaf_rowid(idx as usize)?,
                    None => p.table_interior_key(idx as usize)?,
                };
                if k < int_key {
                    lwr = idx + 1;
                    if lwr > upr {
                        c = -1;
                        break;
                    }
                } else if k > int_key {
                    upr = idx - 1;
                    if lwr > upr {
                        c = 1;
                        break;
                    }
                } else {
                    if leaf {
                        self.set_ix(idx as usize);
                        return Ok(0);
                    }
                    lwr = idx;
                    c = 0;
                    break;
                }
                idx = (lwr + upr) >> 1;
            }
            if leaf {
                self.set_ix(idx as usize);
                return Ok(c);
            }
            let lwr = lwr as usize;
            let child = p.child_pointer(lwr)?;
            self.set_ix(lwr);
            self.move_to_child(pg, child)?;
        }
    }

    /// Compare index cell `idx` of the current page with `key` (a cell
    /// that spills to overflow pages, or a malformed one).
    #[cold]
    #[inline(never)]
    fn index_cell_compare_slow(
        &self,
        pg: &dyn PageSource,
        idx: usize,
        key: &mut UnpackedRecord,
        usable: usize,
    ) -> Result<i32> {
        let p = self.page();
        let cell = p.index_cell(idx, usable)?;
        let pl = cell.payload;
        if pl.overflow == 0 {
            let rec = p
                .data()
                .get(pl.local_offset..pl.local_offset + pl.local_len)
                .ok_or_else(|| corrupt("index cell"))?;
            Ok(sqlite3_vdbe_record_compare(rec, key))
        } else {
            let buf = read_payload(pg, p.data(), &pl)?;
            Ok(sqlite3_vdbe_record_compare(&buf, key))
        }
    }

    /// `indexCellCompare`: compare index cell `idx` of the current page
    /// with `key`.
    #[inline(always)]
    fn index_cell_cmp(
        &self,
        pg: &dyn PageSource,
        idx: usize,
        key: &mut UnpackedRecord,
        usable: usize,
    ) -> Result<i32> {
        let max_local = BtreePage::index_max_local(usable);
        Ok(match self.page().index_cell_local_ml(idx, max_local) {
            Some(rec) => sqlite3_vdbe_record_compare(rec, key),
            None => self.index_cell_compare_slow(pg, idx, key, usable)?,
        })
    }

    /// `cursorOnLastPage`: every page above the current one is on its
    /// right-most child.
    #[inline]
    fn on_last_page(&self) -> bool {
        self.stack.ancestors().all(|(p, ix)| *ix >= p.num_cells())
    }

    /// `sqlite3BtreeIndexMoveto`: position near `key`; returns `*pRes`.
    pub fn index_moveto(&mut self, pg: &dyn PageSource, key: &mut UnpackedRecord) -> Result<i32> {
        key.err_code = 0;
        let usable = pg.usable_size();
        // Skip a lot of work in two cases (as SQLite does): (1) the cursor
        // is on the very last entry and the key is not smaller than it — no
        // movement; (2) the cursor is on the last leaf and the key is not
        // smaller than that leaf's first entry — search that leaf only.
        let mut bypass = false;
        if self.e_state == CURSOR_VALID
            && self
                .stack
                .last()
                .is_some_and(|(p, _)| p.page_type().is_leaf())
            && self.on_last_page()
        {
            let (n, ix) = (self.page().num_cells(), self.ix());
            if ix + 1 == n {
                let c = self.index_cell_cmp(pg, ix, key, usable)?;
                if c <= 0 && key.err_code == 0 {
                    self.seek_valid = true;
                    return Ok(c);
                }
            }
            if self.stack.len() > 1
                && self.index_cell_cmp(pg, 0, key, usable)? <= 0
                && key.err_code == 0
            {
                self.at_last = false;
                bypass = true;
            } else {
                key.err_code = 0;
            }
        }
        if !bypass && !self.move_to_root(pg)? {
            return Ok(-1);
        }
        self.seek_valid = false;
        // The comparison picked once (`xRecordCompare`), so that each probe
        // calls it directly.
        match key.cmp_kind() {
            CmpKind::Int => self.index_descend(pg, key, usable, record_compare_int),
            CmpKind::String => self.index_descend(pg, key, usable, record_compare_string),
            CmpKind::General => self.index_descend(pg, key, usable, record_compare_general),
        }
    }

    /// After an index entry was deleted from a leaf that kept its place
    /// (the cursor left on the leaf with `skipNext` set to step to the
    /// entry that followed it): whether `key` falls strictly between the
    /// entries on both sides of the deleted one on this leaf, so that the
    /// slot of the deleted entry is the key's slot. When it is, the cursor
    /// is placed there as an [`index_moveto`](Self::index_moveto) would
    /// leave it (on the following entry, `pRes` 1) and `Some(1)` is
    /// returned, which spares a descent from the root for the usual
    /// `OP_Delete` + `OP_IdxInsert` of a REPLACE that re-inserts the
    /// conflicting key; `None`, with the cursor unchanged, otherwise.
    pub fn slot_after_delete(
        &mut self,
        pg: &dyn PageSource,
        key: &mut UnpackedRecord,
    ) -> Result<Option<i32>> {
        if self.e_state != CURSOR_SKIPNEXT || self.skip_next <= 0 {
            return Ok(None);
        }
        let Some((p, ix)) = self.stack.last() else {
            return Ok(None);
        };
        let (n, ix) = (p.num_cells(), *ix);
        if !p.page_type().is_leaf() || ix == 0 || ix >= n {
            return Ok(None);
        }
        let usable = pg.usable_size();
        key.err_code = 0;
        let below = self.index_cell_cmp(pg, ix - 1, key, usable)?;
        if below >= 0 || key.err_code != 0 {
            key.err_code = 0;
            return Ok(None);
        }
        let above = self.index_cell_cmp(pg, ix, key, usable)?;
        if above <= 0 || key.err_code != 0 {
            key.err_code = 0;
            return Ok(None);
        }
        self.e_state = CURSOR_VALID;
        self.skip_next = 0;
        self.at_last = false;
        self.seek_valid = true;
        Ok(Some(1))
    }

    /// The descent of [`index_moveto`](Self::index_moveto) from the current
    /// page, comparing cells with `cmp`.
    #[inline(always)]
    fn index_descend(
        &mut self,
        pg: &dyn PageSource,
        key: &mut UnpackedRecord,
        usable: usize,
        cmp: fn(&[u8], &mut UnpackedRecord) -> i32,
    ) -> Result<i32> {
        let max_local = BtreePage::index_max_local(usable);
        loop {
            let (n, leaf) = {
                let p = self.page();
                (p.num_cells(), p.page_type().is_leaf())
            };
            let mut lwr: i64 = 0;
            let mut upr: i64 = n as i64 - 1;
            let mut idx: i64 = upr >> 1;
            let mut c;
            let p = self.page();
            // The page's cell-pointer array, sliced once for every probe.
            let data = p.data();
            let skip = if leaf { 0 } else { 4 };
            let base = p.body_offset() + if leaf { 8 } else { 12 };
            let ptrs = data.get(base..base + 2 * n).unwrap_or(&[]);
            loop {
                let rec = ptrs
                    .get(2 * idx as usize..2 * idx as usize + 2)
                    .and_then(|w| {
                        let off = u16::from_be_bytes([w[0], w[1]]) as usize + skip;
                        BtreePage::local_index_record(data, off, max_local)
                    });
                c = match rec {
                    Some(rec) => cmp(rec, key),
                    None => self.index_cell_compare_slow(pg, idx as usize, key, usable)?,
                };
                // A comparison that meets a malformed record sets `errCode`
                // and returns 0 (as in C, it is checked on a match).
                if c < 0 {
                    lwr = idx + 1;
                } else if c > 0 {
                    upr = idx - 1;
                } else {
                    if key.err_code != 0 {
                        return Err(corrupt("index record"));
                    }
                    self.set_ix(idx as usize);
                    return Ok(0);
                }
                if lwr > upr {
                    break;
                }
                idx = (lwr + upr) >> 1;
            }
            if key.err_code != 0 {
                return Err(corrupt("index record"));
            }
            if leaf {
                self.set_ix(idx as usize);
                self.seek_valid = true;
                return Ok(c);
            }
            let lwr = lwr as usize;
            let child = match self.page().child_pgno(lwr) {
                Some(c) => c,
                None => self.page().child_pointer(lwr)?,
            };
            self.set_ix(lwr);
            self.move_to_child(pg, child)?;
        }
    }

    /// `sqlite3BtreeIntegerKey`: the rowid at the cursor (table b-tree).
    #[inline(always)]
    pub fn integer_key(&self) -> Result<i64> {
        if let Some(k) = self.stack.top_key.get() {
            return Ok(k);
        }
        let p = self.page();
        if p.page_type() == PageType::LeafTable
            && let Some(k) = p.table_key(self.ix())
        {
            self.stack.top_key.set(Some(k));
            return Ok(k);
        }
        p.table_leaf_rowid(self.ix())
    }

    /// The usable page size of the cursor's database (valid while the
    /// cursor holds a page).
    #[inline]
    pub fn usable(&self) -> usize {
        self.usable
    }

    /// The current cell's payload location and page (`getCellInfo`).
    #[inline(always)]
    pub fn payload_info(&self, usable: usize) -> Result<(&BtreePage, Payload)> {
        let p = self.page();
        if let Some(pl) = p.local_payload(self.ix(), usable) {
            return Ok((p, pl));
        }
        self.payload_info_slow(usable)
    }

    /// [`payload_info`](Self::payload_info) of a cell with overflow pages
    /// (or a malformed one).
    #[cold]
    #[inline(never)]
    fn payload_info_slow(&self, usable: usize) -> Result<(&BtreePage, Payload)> {
        let p = self.page();
        let pl = if self.is_intkey() {
            p.table_leaf_cell(self.ix(), usable)?.payload
        } else {
            p.index_cell(self.ix(), usable)?.payload
        };
        Ok((p, pl))
    }

    /// Run `f` over the whole payload at the cursor: borrowed straight from
    /// the page when it has no overflow, else assembled in `scratch`.
    #[inline]
    pub fn with_payload<R>(
        &self,
        pg: &dyn PageSource,
        scratch: &mut Vec<u8>,
        f: impl FnOnce(&[u8]) -> R,
    ) -> Result<R> {
        let (p, pl) = self.payload_info(self.usable)?;
        if pl.overflow == 0 {
            let rec = p
                .data()
                .get(pl.local_offset..pl.local_offset + pl.local_len)
                .ok_or_else(|| corrupt("cell payload"))?;
            return Ok(f(rec));
        }
        *scratch = read_payload(pg, p.data(), &pl)?;
        Ok(f(scratch))
    }

    /// Copy the whole payload at the cursor into `out` (`sqlite3BtreePayload`).
    pub fn payload_into(&self, pg: &dyn PageSource, out: &mut Vec<u8>) -> Result<()> {
        let (p, pl) = self.payload_info(self.usable)?;
        out.clear();
        if pl.overflow == 0 {
            out.extend_from_slice(
                p.data()
                    .get(pl.local_offset..pl.local_offset + pl.local_len)
                    .ok_or_else(|| corrupt("cell payload"))?,
            );
        } else {
            *out = read_payload(pg, p.data(), &pl)?;
        }
        Ok(())
    }

    /// `saveCursorPosition` (for a valid cursor) or `btreeReleaseAllCursorPages`
    /// (otherwise): called before the b-tree under the cursor is modified.
    pub fn save_position(&mut self, pg: &dyn PageSource) -> Result<()> {
        self.seek_valid = false;
        self.spare.clear();
        if self.pinned && self.pinned_would_save(pg)? {
            // saveCursorPosition: SQLITE_CONSTRAINT_PINNED.
            return Err(Error::ConstraintCode(
                "constraint failed".into(),
                19 | (11 << 8),
            ));
        }
        if self.e_state == CURSOR_VALID || self.e_state == CURSOR_SKIPNEXT {
            if self.e_state == CURSOR_SKIPNEXT {
                self.e_state = CURSOR_VALID;
            } else {
                self.skip_next = 0;
            }
            if self.is_intkey() {
                self.n_key = self.integer_key()?;
                self.hint.clear();
                if let Some(shape) = pg.shape_gen() {
                    for (p, ix) in self.stack.ancestors() {
                        self.hint.push((p.number(), *ix as u32));
                    }
                    if let Some((p, ix)) = self.stack.last() {
                        self.hint.push((p.number(), *ix as u32));
                    }
                    self.hint_shape = shape;
                }
            } else {
                let mut k = Vec::new();
                self.payload_into(pg, &mut k)?;
                self.n_key = k.len() as i64;
                self.p_key = Some(k);
            }
            self.stack.clear();
            self.e_state = CURSOR_REQUIRESEEK;
        } else if self.e_state == CURSOR_INVALID {
            self.stack.clear();
        }
        self.at_last = false;
        Ok(())
    }

    /// Whether SQLite's cursor would be positioned (so `saveCursorPosition`
    /// runs) where this one is. A delete here always keeps the position
    /// (`BTREE_SAVEPOSITION`), but a pinned cursor's own delete in SQLite
    /// does not: it returns to the root (`moveToRoot`), valid unless the
    /// b-tree is empty.
    fn pinned_would_save(&self, pg: &dyn PageSource) -> Result<bool> {
        Ok(match self.e_state {
            CURSOR_VALID | CURSOR_SKIPNEXT => true,
            CURSOR_REQUIRESEEK => {
                let root = self.load(pg, self.root)?;
                root.num_cells() > 0 || !root.page_type().is_leaf()
            }
            _ => false,
        })
    }

    /// Record that the cursor is logically at rowid `rowid` (table) or key
    /// `key` (index) after a write, to be re-seeked lazily.
    pub fn save_key(&mut self, rowid: i64, key: Option<&[u8]>) {
        self.seek_valid = false;
        self.hint.clear();
        self.stack.clear();
        self.spare.clear();
        self.at_last = false;
        self.skip_next = 0;
        self.n_key = rowid;
        self.p_key = key.map(|k| k.to_vec());
        self.e_state = CURSOR_REQUIRESEEK;
    }

    /// `btreeRestoreCursorPosition` (when `eState >= REQUIRESEEK`).
    pub fn restore(&mut self, pg: &dyn PageSource) -> Result<()> {
        if self.e_state < CURSOR_REQUIRESEEK {
            return Ok(());
        }
        if self.e_state == CURSOR_FAULT {
            return Err(corrupt("cursor fault"));
        }
        self.e_state = CURSOR_INVALID;
        self.seek_valid = false;
        self.stack.clear();
        cov!(self.p_key.is_some());
        let skip = if let Some(k) = self.p_key.take() {
            let ki = self.key_info.clone().ok_or_else(|| corrupt("saved key"))?;
            let mut mems: Vec<Mem> = Vec::new();
            record_unpack(&ki, &k, &mut mems);
            if mems.is_empty() || mems.len() > ki.n_all_field as usize {
                return Err(corrupt("saved index key"));
            }
            let n = mems.len() as u16;
            let mut r = UnpackedRecord::new(&ki, &mems, n, 0);
            self.index_moveto(pg, &mut r)?
        } else if self.restore_hinted(pg)? {
            0
        } else {
            self.table_moveto(pg, self.n_key, false)?
        };
        if skip != 0 {
            self.skip_next = skip;
        }
        if self.skip_next != 0 && self.e_state == CURSOR_VALID {
            self.e_state = CURSOR_SKIPNEXT;
        }
        Ok(())
    }

    /// The table seek of [`restore`](Self::restore) of a saved rowid by
    /// the [`hint`](Self::hint) of where the row was: when the b-tree's
    /// shape is unchanged since and the row is still on the hinted leaf,
    /// at the hinted cell or next to it, the cursor is placed on it along
    /// the hinted path, where a descent from the root would arrive, without
    /// one. `false`, with the cursor unchanged, otherwise.
    fn restore_hinted(&mut self, pg: &dyn PageSource) -> Result<bool> {
        let Some(&(leaf, ix)) = self.hint.last() else {
            return Ok(false);
        };
        if pg.shape_gen() != Some(self.hint_shape) {
            self.hint.clear();
            return Ok(false);
        }
        let page = self.load(pg, leaf)?;
        if page.page_type() != PageType::LeafTable {
            return Ok(false);
        }
        let key = self.n_key;
        let n = page.num_cells();
        let ix = ix as usize;
        let key_at = |i: usize| match page.table_key(i) {
            Some(k) => Ok(k),
            None => page.table_leaf_rowid(i),
        };
        // The row's cell: at the hinted index, or moved by one by an insert
        // or a delete before it.
        let found = if ix < n && key_at(ix)? == key {
            ix
        } else if ix + 1 < n && key_at(ix + 1)? == key {
            ix + 1
        } else if ix > 0 && ix - 1 < n && key_at(ix - 1)? == key {
            ix - 1
        } else {
            return Ok(false);
        };
        self.stack.clear();
        self.spare.clear();
        let path = core::mem::take(&mut self.hint);
        for &(pgno, i) in &path[..path.len() - 1] {
            let p = self.load(pg, pgno)?;
            self.stack.push((p, i as usize));
        }
        self.hint = path;
        self.stack.push((page, found));
        self.stack.top_key.set(Some(key));
        self.usable = pg.usable_size();
        self.epoch = pg.btree_epoch(self.root);
        self.e_state = CURSOR_VALID;
        Ok(true)
    }

    /// Where a write at seek result `loc` lands: the cursor's page and cell
    /// index (`pPage` / `ix`), the index moved past the current cell when
    /// the new entry goes after it (`sqlite3BtreeInsert`: `if( loc<0 &&
    /// pPage->nCell>0 ) idx = ++pCur->ix`); the root when the cursor holds
    /// no page.
    #[inline]
    fn write_leaf(&self, loc: i32) -> (u32, usize) {
        match self.stack.last() {
            None => (self.root, 0),
            Some((p, ix)) => (p.number(), *ix + usize::from(loc < 0 && p.num_cells() > 0)),
        }
    }

    /// `r`, the cursor cleared first when it is an error (a write that
    /// failed part way leaves the cursor without its page).
    #[inline]
    fn clear_on_err<T>(&mut self, r: Result<T>) -> Result<T> {
        if r.is_err() {
            self.clear();
        }
        r
    }

    /// The write path (`apPage[]` / `aiIdx[]`) of a write at `leaf`: the
    /// pages on the cursor's stack, root first (the cursor's own page,
    /// [`write_leaf`](Self::write_leaf), already released), then `leaf`.
    fn write_path(&mut self, leaf: (u32, usize)) -> crate::btree::engine::Path {
        let mut path = core::mem::take(&mut self.wbuf.path);
        path.clear();
        for (p, ix) in self.stack.ancestors() {
            path.push((p.number(), *ix));
        }
        if let Some((p, ix)) = self.stack.last() {
            path.push((p.number(), *ix));
        }
        path.push(leaf);
        path
    }

    /// Before the general insert of a `len`-byte payload that the leaf
    /// did not take in place (with [`write_path`](Self::write_path) built):
    /// when the payload is all local, the leaf is full and a balance
    /// follows, which edits the ancestors. They are released first, so
    /// that the pager hands them over rather than copying the pages this
    /// cursor shares. Returns whether they were; the cursor then saves its
    /// position afterwards, as after a balance.
    #[inline]
    fn release_for_balance(&mut self, len: usize) -> bool {
        let max_local = if self.is_intkey() {
            self.usable.saturating_sub(35)
        } else {
            BtreePage::index_max_local(self.usable)
        };
        if len > max_local {
            return false;
        }
        self.stack.clear();
        self.spare.clear();
        true
    }

    /// Whether the pages this cursor holds are current as of now: the
    /// b-tree has not been written since they were read (see
    /// [`epoch`](Self::epoch)).
    #[inline(always)]
    fn path_current<P: BtPager>(&self, wp: &P) -> bool {
        same_epoch(&wp.btree_epoch(self.root), &self.epoch)
    }

    /// After a write of this cursor that left its b-tree balanced as it
    /// was (only the cursor's page changed, the page `wbuf.page` holds when
    /// the write gave it back): the cursor's page again, its ancestors
    /// still being current. When they were current before the write
    /// (`current`), the cursor stays current: nothing else changed.
    #[inline(always)]
    fn after_write<P: BtPager>(&mut self, wp: &P, pgno: u32, current: bool) -> Result<BtreePage> {
        let page = match self.wbuf.page.take() {
            Some(buf) => match BtreePage::parse_kind(Page::from_rc(pgno, buf), self.is_intkey()) {
                Some(p) => p,
                None => self.load(wp, pgno)?,
            },
            None => self.load(wp, pgno)?,
        };
        // A spare at the depth of the page may be its old image.
        while self.spare.len() > self.stack.len() {
            self.spare.pop();
        }
        if current {
            self.epoch = wp.btree_epoch(self.root);
        }
        Ok(page)
    }

    /// Whether a seek result `loc` (from the last seek of this valid table
    /// cursor) still places `key` next to the current leaf cell.
    fn table_slot_holds(&self, key: i64, loc: i32) -> bool {
        let Some((p, ix)) = self.stack.last() else {
            return false;
        };
        if p.page_type() != PageType::LeafTable {
            return false;
        }
        let n = p.num_cells();
        let key_at = |i: usize| match p.table_key(i) {
            Some(k) => Ok(k),
            None => p.table_leaf_rowid(i),
        };
        let ix = *ix;
        let ok = |r: Result<bool>| r.unwrap_or(false);
        if n == 0 {
            return true;
        }
        if ix >= n {
            return false;
        }
        if loc < 0 {
            ok(key_at(ix).map(|k| k < key)) && (ix + 1 == n || ok(key_at(ix + 1).map(|k| k > key)))
        } else {
            ok(key_at(ix).map(|k| k > key)) && (ix == 0 || ok(key_at(ix - 1).map(|k| k < key)))
        }
    }

    /// `btreeOverwriteCell` when the entry under the cursor (which a seek
    /// result of `loc==0` placed, on a page that is current) holds a
    /// payload of the size of `payload` whose bytes on the page are
    /// already those of `payload`: the page is left alone (SQLite compares
    /// the bytes before `sqlite3PagerWrite`, in `btreeOverwriteContent`),
    /// and only the overflow pages that differ are written. Returns
    /// `false`, with nothing done, when the general write is needed.
    #[inline]
    fn overwrite_unchanged_page<P: BtPager>(&mut self, wp: &mut P, payload: &[u8]) -> Result<bool> {
        if self.e_state != CURSOR_VALID || self.stack.is_empty() {
            return Ok(false);
        }
        if !self.is_intkey() {
            // An index entry all on its page (the usual case, e.g. a key
            // inserted twice into the ephemeral index of an IN or DISTINCT).
            let max_local = BtreePage::index_max_local(self.usable);
            if let Some(old) = self.page().index_cell_local_ml(self.ix(), max_local) {
                return Ok(old == payload && self.path_current(wp));
            }
        }
        let Ok((p, pl)) = self.payload_info(self.usable) else {
            return Ok(false);
        };
        if pl.total_len != payload.len() || pl.local_len > payload.len() {
            return Ok(false);
        }
        let Some(old) = p
            .data()
            .get(pl.local_offset..pl.local_offset + pl.local_len)
        else {
            return Ok(false);
        };
        let new = &payload[..pl.local_len];
        // An UPDATE most often changes a trailing column: the last bytes
        // first, then the whole.
        if let (Some(a), Some(b)) = (old.last_chunk::<8>(), new.last_chunk::<8>())
            && u64::from_ne_bytes(*a) != u64::from_ne_bytes(*b)
        {
            return Ok(false);
        }
        if old != new || !self.path_current(wp) {
            return Ok(false);
        }
        if pl.overflow != 0 {
            let gen0 = wp.overlay_generation();
            crate::btree::engine::overwrite_overflow(wp, pl.overflow, pl.local_len, payload)?;
            if wp.overlay_generation() != gen0 {
                wp.note_btree_write(self.root, gen0);
                self.epoch = wp.btree_epoch(self.root);
            }
        }
        Ok(true)
    }

    /// `btreeOverwriteCell` of the table-leaf cell under the cursor when
    /// its payload is all on the page and of `payload`'s size (an UPDATE
    /// that changes no field's size), on a page that is current: the bytes
    /// are written in place when they differ (`btreeOverwriteContent`),
    /// with neither a new cell nor a re-read of the page, and the cursor
    /// stays on the cell. `current` / `gen0` are the cursor's
    /// [`path_current`](Self::path_current) and the pager's generation
    /// before the write. `Some(true)` when done; `Some(false)` when the
    /// payload's size differs from the cell's (no overwrite applies);
    /// `None` otherwise, with nothing changed (the cursor's page possibly
    /// released).
    #[inline]
    fn overwrite_same_size<P: BtPager>(
        &mut self,
        wp: &mut P,
        payload: &[u8],
        current: bool,
        gen0: u64,
    ) -> Result<Option<bool>> {
        let Some((p, ix)) = self.stack.last() else {
            return Ok(None);
        };
        if p.page_type() != PageType::LeafTable {
            return Ok(None);
        }
        let Some(pl) = p.local_payload(*ix, self.usable) else {
            return Ok(None);
        };
        if pl.total_len != payload.len() {
            return Ok(Some(false));
        }
        let range = pl.local_offset..pl.local_offset + pl.local_len;
        let (true, Some(old)) = (current, p.data().get(range.clone())) else {
            return Ok(None);
        };
        // Unchanged bytes leave the page alone (an UPDATE most often
        // changes a trailing field: the last bytes are compared first).
        let differ = match (old.last_chunk::<8>(), payload.last_chunk::<8>()) {
            (Some(a), Some(b)) if u64::from_ne_bytes(*a) != u64::from_ne_bytes(*b) => true,
            _ => old != payload,
        };
        if !differ {
            return Ok(Some(true));
        }
        let (pgno, ix, id) = (p.number(), *ix, p.buffer_id());
        // Release the page before editing it, so the pager need not copy
        // it; the cell is where the cursor saw it when the pager's image is
        // the very buffer the cursor held.
        self.stack.release_top();
        self.wbuf.page = None;
        let slot = match wp.edit_page(pgno) {
            Ok(s) => s,
            Err(e) => {
                self.clear();
                return Err(e);
            }
        };
        if Rc::as_ptr(&slot.buf) as usize != id {
            return Ok(None);
        }
        let d = match Rc::get_mut(&mut slot.buf) {
            Some(d) => d,
            None => Rc::make_mut(&mut slot.buf),
        };
        let Some(dst) = d.get_mut(range) else {
            return Ok(None);
        };
        dst.copy_from_slice(payload);
        self.wbuf.page = Some(Rc::clone(&slot.buf));
        wp.note_btree_write(self.root, gen0);
        let page = self.after_write(wp, pgno, true)?;
        self.stack.push((page, ix));
        Ok(Some(true))
    }

    /// `sqlite3BtreeInsert` on a table b-tree: insert or replace row `key`.
    /// With `seek` (`OPFLAG_USESEEKRESULT`) the cursor's last seek result
    /// places the cell without a fresh descent; otherwise the cursor seeks
    /// first (which is free when it already sits at or after the key's slot,
    /// e.g. appending after `OP_NewRowid`). Afterwards the cursor points at
    /// the new row: still valid when the page absorbed the cell, else saved
    /// for a lazy re-seek (`BTREE_SAVEPOSITION`).
    #[inline(always)]
    pub(crate) fn insert_table_row_on<P: BtPager>(
        &mut self,
        wp: &mut P,
        key: i64,
        payload: &[u8],
        seek: Option<i32>,
    ) -> Result<()> {
        self.seek_valid = false;
        let seek_loc = match seek {
            Some(loc)
                if loc != 0 && self.e_state == CURSOR_VALID && self.table_slot_holds(key, loc) =>
            {
                Some(loc)
            }
            _ => None,
        };
        // `BTCF_ValidNKey && pX->nKey==pCur->info.nKey`: the cursor already
        // sits on the row being replaced (only asked when the seek result
        // does not place the new row next to the cursor's).
        let on_key = seek_loc.is_none()
            && self.e_state == CURSOR_VALID
            && self
                .stack
                .last()
                .is_some_and(|(p, ix)| p.page_type() == PageType::LeafTable && *ix < p.num_cells())
            && self.integer_key().ok() == Some(key);
        let loc = match seek_loc {
            Some(loc) => loc,
            None if on_key => 0,
            None => self.table_moveto(&*wp, key, false)?,
        };
        let leaf = self.write_leaf(loc);
        let exists = loc == 0 && self.stack.last().is_some_and(|(p, _)| p.num_cells() > 0);
        let at_last = self.at_last && loc < 0;
        let current = self.path_current(wp);
        let gen0 = wp.overlay_generation();
        let done = exists
            && match self.overwrite_same_size(wp, payload, current, gen0)? {
                Some(done) => done,
                None => self.overwrite_unchanged_page(wp, payload)?,
            };
        if done {
            self.stack.top_key.set(Some(key));
            self.e_state = CURSOR_VALID;
            self.at_last = false;
            self.skip_next = 0;
            return Ok(());
        }
        // Release the page before editing it, so the pager need not copy it.
        self.stack.release_top();
        self.wbuf.page = None;
        let balanced = match crate::btree::engine::insert_leaf(
            wp,
            leaf,
            exists,
            on_key,
            Some(key),
            payload,
            &mut self.wbuf,
        ) {
            Ok(true) => false,
            Ok(false) => {
                let mut path = self.write_path(leaf);
                let released = self.release_for_balance(payload.len());
                let r = crate::btree::engine::insert_general(
                    wp,
                    &mut path,
                    exists,
                    on_key,
                    Some(key),
                    payload,
                    self.bulk,
                    &mut self.wbuf,
                );
                self.wbuf.path = path;
                self.clear_on_err(r)? || released
            }
            Err(e) => {
                self.clear();
                return Err(e);
            }
        };
        wp.note_btree_write(self.root, gen0);
        if balanced {
            self.save_key(key, None);
        } else {
            let page = self.after_write(wp, leaf.0, current)?;
            self.stack.push((page, leaf.1));
            self.stack.top_key.set(Some(key));
            self.e_state = CURSOR_VALID;
            self.at_last = at_last;
            self.skip_next = 0;
        }
        Ok(())
    }

    /// `sqlite3BtreeInsert` of row `key` on a table b-tree of a database
    /// (`insert_table_row_on` writes an ephemeral table's database too).
    pub fn insert_table_row(
        &mut self,
        wp: &mut WritePager,
        key: i64,
        payload: &[u8],
        seek: Option<i32>,
    ) -> Result<()> {
        self.insert_table_row_on(wp, key, payload, seek)
    }

    /// `sqlite3BtreeDelete` of the row under a valid table cursor on a
    /// database (`delete_table_row_on` writes an ephemeral table's too).
    pub fn delete_table_row(&mut self, wp: &mut WritePager) -> Result<()> {
        self.delete_table_row_on(wp)
    }

    /// `sqlite3BtreeInsert` of the index key `record` on an index b-tree of
    /// a database (`insert_index_entry_on` writes an ephemeral table's too).
    #[allow(clippy::too_many_arguments)]
    pub fn insert_index_entry(
        &mut self,
        wp: &mut WritePager,
        record: &[u8],
        colls: &[Collation],
        descs: &[bool],
        seek: Option<i32>,
        at_entry: bool,
        scratch: &mut Vec<Mem>,
    ) -> Result<()> {
        self.insert_index_entry_on(wp, record, colls, descs, seek, at_entry, scratch)
    }

    /// `sqlite3BtreeDelete` of the index entry `record` on a database
    /// (`delete_index_entry_on` writes an ephemeral table's too). Returns
    /// whether an entry was deleted.
    pub fn delete_index_entry(
        &mut self,
        wp: &mut WritePager,
        record: &[u8],
        colls: &[Collation],
        descs: &[bool],
    ) -> Result<bool> {
        self.delete_index_entry_on(wp, record, colls, descs)
    }

    /// After a delete that left the cursor's page in place: stay on it with
    /// `skipNext` set (so `Next` / `Prev` step to the right neighbour), or
    /// save the key when the page emptied (`CURSOR_SKIPNEXT` in
    /// `sqlite3BtreeDelete`).
    #[inline(always)]
    fn stay_after_delete<P: BtPager>(
        &mut self,
        wp: &P,
        (pgno, idx): (u32, usize),
        current: bool,
        rowid: i64,
        key: Option<&[u8]>,
    ) -> Result<()> {
        let page = self.after_write(wp, pgno, current)?;
        let n = page.num_cells();
        if n == 0 && pgno == self.root && page.page_type().is_leaf() {
            // The b-tree is empty now: where `moveToRoot` would leave the
            // cursor (a saved key would restore to nothing either), on the
            // root, which the next `Rewind` / `Last` takes as it is.
            self.stack.push((page, 0));
            self.at_last = false;
            self.skip_next = 0;
            self.e_state = CURSOR_INVALID;
            return Ok(());
        }
        if n == 0 {
            self.save_key(rowid, key);
            return Ok(());
        }
        let (ix, skip) = if idx >= n { (n - 1, -1) } else { (idx, 1) };
        self.stack.push((page, ix));
        self.at_last = false;
        self.skip_next = skip;
        self.e_state = CURSOR_SKIPNEXT;
        Ok(())
    }

    /// `sqlite3BtreeDelete` of the row under a valid table cursor, with
    /// `BTREE_SAVEPOSITION` semantics: when the leaf keeps cells and needs no
    /// rebalancing the cursor stays on it with `skipNext` set (so `Next` /
    /// `Prev` step to the right neighbour), else it saves the deleted key.
    #[inline(always)]
    pub(crate) fn delete_table_row_on<P: BtPager>(&mut self, wp: &mut P) -> Result<()> {
        self.seek_valid = false;
        let rowid = self.integer_key()?;
        if self.e_state != CURSOR_VALID || self.stack.is_empty() {
            return Err(corrupt("delete from an invalid cursor"));
        }
        let leaf = self.write_leaf(0);
        if self.delete_entry(wp, leaf)? {
            let current = core::mem::take(&mut self.wbuf.current);
            self.stay_after_delete(wp, leaf, current, rowid, None)
        } else {
            self.save_key(rowid, None);
            Ok(())
        }
    }

    /// `sqlite3BtreeDelete` of the entry at `leaf` (the cursor's page and
    /// cell, popped off the stack here): whether the page kept its place
    /// in the tree, with the cursor's ancestors.
    #[inline(always)]
    fn delete_entry<P: BtPager>(&mut self, wp: &mut P, leaf: (u32, usize)) -> Result<bool> {
        self.wbuf.current = self.path_current(wp);
        let gen0 = wp.overlay_generation();
        self.stack.release_top();
        self.wbuf.page = None;
        let kept = match crate::btree::engine::delete_leaf(
            wp,
            leaf,
            leaf.0 == self.root,
            &mut self.wbuf,
        ) {
            Ok(true) => true,
            Ok(false) => {
                let mut path = self.write_path(leaf);
                let r = crate::btree::engine::delete_general(wp, &mut path, &mut self.wbuf);
                self.wbuf.path = path;
                self.clear_on_err(r)?
            }
            Err(e) => {
                self.clear();
                return Err(e);
            }
        };
        wp.note_btree_write(self.root, gen0);
        Ok(kept)
    }

    /// Whether the cursor is on the root of its b-tree, an empty leaf.
    #[inline]
    fn on_empty_root(&self) -> bool {
        self.stack.anc.is_empty()
            && self.stack.last().is_some_and(|(p, _)| {
                p.number() == self.root && p.num_cells() == 0 && p.page_type().is_leaf()
            })
    }

    /// `sqlite3BtreeInsert` on an index b-tree: insert the key `record`
    /// (`colls`/`descs` order its fields). The cursor seeks the key with
    /// the VM's record comparison first unless `seek` (`OPFLAG_USESEEKRESULT`)
    /// already places it; with `at_entry` the cursor sits on an entry with
    /// an equal key prefix, which the new key replaces (`loc==0`). The cursor
    /// stays on the new entry when its page absorbed it, else it is saved
    /// for a lazy re-seek.
    #[allow(clippy::too_many_arguments)]
    #[inline(always)]
    pub(crate) fn insert_index_entry_on<P: BtPager>(
        &mut self,
        wp: &mut P,
        record: &[u8],
        colls: &[Collation],
        descs: &[bool],
        seek: Option<i32>,
        at_entry: bool,
        scratch: &mut Vec<Mem>,
    ) -> Result<()> {
        let loc = match seek {
            Some(0) if at_entry && self.e_state == CURSOR_VALID => Some(0),
            Some(loc) if loc != 0 && self.e_state == CURSOR_VALID && self.seek_valid => Some(loc),
            // The b-tree is empty, as the seek found it (and nothing wrote
            // to it since): the entry goes onto the empty root.
            Some(loc)
                if loc != 0
                    && self.e_state == CURSOR_INVALID
                    && self.on_empty_root()
                    && self.path_current(wp) =>
            {
                Some(loc)
            }
            _ => self.seek_record(&*wp, record, scratch)?,
        };
        self.seek_valid = false;
        // Appending after the last entry keeps the cursor on the (new) last
        // entry, as `BTCF_AtLast` survives in `sqlite3BtreeInsert`.
        let at_last = self.at_last && matches!(loc, Some(l) if l < 0);
        let Some(loc) = loc else {
            // A key the cursor's KeyInfo cannot unpack: insert by a descent
            // of its own.
            crate::btree::index_writer::insert_index_on(wp, self.root, record, colls, descs)?;
            self.save_key(0, Some(record));
            return Ok(());
        };
        let leaf = self.write_leaf(loc);
        let exists = loc == 0 && self.stack.last().is_some_and(|(p, _)| p.num_cells() > 0);
        if exists && self.overwrite_unchanged_page(wp, record)? {
            self.at_last = false;
            self.skip_next = 0;
            return Ok(());
        }
        let current = self.path_current(wp);
        let gen0 = wp.overlay_generation();
        self.stack.release_top();
        self.wbuf.page = None;
        let balanced = match crate::btree::engine::insert_leaf(
            wp,
            leaf,
            exists,
            false,
            None,
            record,
            &mut self.wbuf,
        ) {
            Ok(true) => false,
            Ok(false) => {
                let mut path = self.write_path(leaf);
                let released = self.release_for_balance(record.len());
                let r = crate::btree::engine::insert_general(
                    wp,
                    &mut path,
                    exists,
                    false,
                    None,
                    record,
                    self.bulk,
                    &mut self.wbuf,
                );
                self.wbuf.path = path;
                self.clear_on_err(r)? || released
            }
            Err(e) => {
                self.clear();
                return Err(e);
            }
        };
        wp.note_btree_write(self.root, gen0);
        if balanced {
            self.save_key(0, Some(record));
        } else {
            let page = self.after_write(wp, leaf.0, current)?;
            self.stack.push((page, leaf.1));
            self.e_state = CURSOR_VALID;
            self.at_last = at_last;
            self.seek_valid = at_last;
            self.skip_next = 0;
        }
        Ok(())
    }

    /// Whether deleting the entry under this valid index cursor certainly
    /// leaves the cursor on its page (the page is the b-tree's root leaf,
    /// which a delete never rebalances, and the entry has no overflow
    /// pages): [`delete_index_entry`](Self::delete_index_entry) then never
    /// needs the entry's key, which the caller need not copy.
    pub fn delete_keeps_leaf(&self) -> bool {
        self.e_state == CURSOR_VALID
            && self.stack.anc.is_empty()
            && self.stack.last().is_some_and(|(p, ix)| {
                p.page_type() == PageType::LeafIndex
                    && p.number() == self.root
                    && p.index_cell_local_ml(*ix, BtreePage::index_max_local(self.usable))
                        .is_some()
            })
    }

    /// `sqlite3BtreeDelete` of the index entry `record` under the cursor
    /// (`BTREE_SAVEPOSITION` as in
    /// [`delete_table_row`](Self::delete_table_row)). Returns whether an
    /// entry was deleted.
    #[inline(always)]
    pub(crate) fn delete_index_entry_on<P: BtPager>(
        &mut self,
        wp: &mut P,
        record: &[u8],
        colls: &[Collation],
        descs: &[bool],
    ) -> Result<bool> {
        self.seek_valid = false;
        if self.e_state != CURSOR_VALID || self.stack.is_empty() {
            let found =
                crate::btree::index_writer::delete_index_on(wp, self.root, record, colls, descs)?;
            self.save_key(0, Some(record));
            return Ok(found);
        }
        let leaf = self.write_leaf(0);
        if self.delete_entry(wp, leaf)? {
            let current = core::mem::take(&mut self.wbuf.current);
            self.stay_after_delete(wp, leaf, current, 0, Some(record))?;
        } else {
            self.save_key(0, Some(record));
        }
        Ok(true)
    }

    /// Seek an index cursor to the encoded key `record`
    /// (`sqlite3BtreeIndexMoveto` on its unpacked form); `None` when the
    /// key cannot be unpacked against the cursor's `KeyInfo`.
    fn seek_record(
        &mut self,
        pg: &dyn PageSource,
        record: &[u8],
        scratch: &mut Vec<Mem>,
    ) -> Result<Option<i32>> {
        let Some(ki) = self.key_info.clone() else {
            return Ok(None);
        };
        record_unpack(&ki, record, scratch);
        if scratch.is_empty() || scratch.len() > ki.n_all_field as usize {
            return Ok(None);
        }
        let n = scratch.len() as u16;
        let mut r = UnpackedRecord::new(&ki, scratch, n, 0);
        Ok(Some(self.index_moveto(pg, &mut r)?))
    }

    /// `sqlite3BtreeCursorHasMoved`.
    #[inline]
    pub fn has_moved(&self) -> bool {
        self.e_state != CURSOR_VALID
    }

    /// `sqlite3BtreeCursorRestore`: returns `*pDifferentRow`.
    pub fn cursor_restore(&mut self, pg: &dyn PageSource) -> Result<bool> {
        self.restore(pg)?;
        Ok(self.e_state != CURSOR_VALID)
    }

    /// `sqlite3BtreeCount`: the number of entries in the b-tree.
    pub fn count(&mut self, pg: &dyn PageSource) -> Result<i64> {
        self.clear();
        if self.root == 0 {
            return Ok(0);
        }
        let mut total: i64 = 0;
        let mut todo: Vec<u32> = alloc::vec![self.root];
        while let Some(pgno) = todo.pop() {
            if todo.len() > 1_000_000 {
                return Err(corrupt("b-tree loop"));
            }
            let p = self.load(pg, pgno)?;
            let n = p.num_cells();
            if p.page_type().is_leaf() || !self.is_intkey() {
                total += n as i64;
            }
            if !p.page_type().is_leaf() {
                for i in 0..=n {
                    todo.push(p.child_pointer(i)?);
                }
            }
        }
        Ok(total)
    }
}

/// `CURTYPE_BTREE`.
pub const CURTYPE_BTREE: u8 = 0;
/// `CURTYPE_SORTER`.
pub const CURTYPE_SORTER: u8 = 1;
/// `CURTYPE_VTAB` (unsupported).
pub const CURTYPE_VTAB: u8 = 2;
/// `CURTYPE_PSEUDO`.
pub const CURTYPE_PSEUDO: u8 = 3;

/// `CACHE_STALE`.
pub const CACHE_STALE: u32 = 0;

/// `SORTER_TYPE_INTEGER`.
pub(super) const SORTER_TYPE_INTEGER: u8 = 0x01;
/// `SORTER_TYPE_TEXT`.
pub(super) const SORTER_TYPE_TEXT: u8 = 0x02;
/// `SORTER_TYPE_REAL`.
pub(super) const SORTER_TYPE_REAL: u8 = 0x04;

/// The sorter (`VdbeSorter`): an in-memory list of records sorted with
/// `sqlite3VdbeRecordCompare` on the key fields. The records are packed
/// one after another in a single buffer (the sorter's `aMemory` arena).
#[derive(Default)]
pub struct Sorter {
    /// The record bytes.
    pub(super) data: Vec<u8>,
    /// `(offset, length)` of each record in `data`, in insertion order
    /// until `SorterSort`, then in sorted order.
    pub(super) recs: Vec<(usize, usize)>,
    /// Read position after `SorterSort`.
    pub pos: usize,
    /// `typeMask`: which specialised comparison applies to every record's
    /// first field (`SORTER_TYPE_*`; 0 = the general one).
    pub(super) type_mask: u8,
}

impl Sorter {
    /// `sqlite3VdbeSorterInit`: the specialised comparisons are possible
    /// when the first field sorts with BINARY and without NULLS LAST, and
    /// the record header always fits in one byte.
    pub fn new(ki: &KeyInfo) -> Sorter {
        let binary = ki
            .a_coll
            .first()
            .is_none_or(|c| c.as_ref().is_none_or(|c| c.coll.is_binary()));
        let type_mask = if ki.n_all_field < 13
            && binary
            && ki.a_sort_flags.first().copied().unwrap_or(0)
                & crate::vm::schema::KEYINFO_ORDER_BIGNULL
                == 0
        {
            SORTER_TYPE_INTEGER | SORTER_TYPE_TEXT | SORTER_TYPE_REAL
        } else {
            0
        };
        Sorter {
            type_mask,
            ..Sorter::default()
        }
    }

    /// `sqlite3VdbeSorterWrite`: append a record.
    pub fn push(&mut self, rec: &[u8]) {
        let t = if rec.len() > 1 {
            super::record::get_varint32(&rec[1..]).0
        } else {
            0
        };
        if t > 0 && t < 10 {
            if t == 7 {
                self.type_mask &= SORTER_TYPE_REAL;
            } else {
                self.type_mask &= SORTER_TYPE_INTEGER | SORTER_TYPE_REAL;
            }
        } else if t > 10 && t & 1 != 0 {
            self.type_mask &= SORTER_TYPE_TEXT;
        } else {
            self.type_mask = 0;
        }
        self.recs.push((self.data.len(), rec.len()));
        self.data.extend_from_slice(rec);
    }

    /// Record `i` (in sorted order after `SorterSort`).
    #[inline]
    pub fn get(&self, i: usize) -> Option<&[u8]> {
        let &(off, len) = self.recs.get(i)?;
        self.data.get(off..off + len)
    }

    /// Number of records.
    #[inline]
    pub fn len(&self) -> usize {
        self.recs.len()
    }

    /// Whether the sorter holds no record.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.recs.is_empty()
    }

    /// `sqlite3VdbeSorterReset`: drop every record.
    pub fn clear(&mut self) {
        self.data.clear();
        self.recs.clear();
        self.pos = 0;
    }
}

/// Where the cached row of `OP_Column` lives.
#[derive(Default)]
pub struct RowCache {
    /// The page the (local) payload is on; `None` when it is in `buf`.
    pub page: Option<BtreePage>,
    /// Byte offset of the payload within `page`.
    pub start: usize,
    /// Payload length.
    pub len: usize,
    /// Payload copy for overflowing cells and pseudo cursors.
    pub buf: Vec<u8>,
}

impl RowCache {
    /// The cached record bytes.
    #[inline(always)]
    pub fn row(&self) -> &[u8] {
        match &self.page {
            Some(p) => &p.data()[self.start..self.start + self.len],
            None => &self.buf,
        }
    }
}

/// The page store of an ephemeral table's private database.
pub type EphPager = crate::pager::MemPager;

/// An ephemeral table's private database, shared by the cursors open on
/// it (the one that `OP_OpenEphemeral` opened and its `OP_OpenDup`
/// duplicates).
pub type EphDb = Rc<core::cell::RefCell<EphPager>>;

/// A VDBE cursor (`struct VdbeCursor`).
pub struct VdbeCursor {
    /// `eCurType`.
    pub e_cur_type: u8,
    /// `iDb` (-1 for ephemeral/sorter/pseudo).
    pub i_db: i32,
    /// `nullRow`.
    pub null_row: bool,
    /// `deferredMoveto`.
    pub deferred_moveto: bool,
    /// `isTable`.
    pub is_table: bool,
    /// `isEphemeral`.
    pub is_ephemeral: bool,
    /// `seekHit`.
    pub seek_hit: u16,
    /// The `BTREE_SEEK_EQ` cursor hint (`OPFLAG_SEEKEQ`).
    pub seek_eq: bool,
    /// `seqCount`.
    pub seq_count: i64,
    /// `movetoTarget`.
    pub moveto_target: i64,
    /// `pAltCursor` (cursor number).
    pub alt_cursor: Option<usize>,
    /// `aAltMap`.
    pub a_alt_map: Vec<u32>,
    /// Where `a_alt_map` was copied from (the address and length of the
    /// `OP_DeferredSeek`'s P4 array), so that the next row's seek by the
    /// same instruction need not copy it again.
    pub alt_map_src: (usize, usize),
    /// `seekResult` (for pseudo cursors: the data register).
    pub seek_result: i32,
    /// `cacheStatus` (`CACHE_STALE` when the header cache is invalid).
    pub cache_status: u32,
    /// `nField`.
    pub n_field: u16,
    /// `nHdrParsed`.
    pub n_hdr_parsed: u16,
    /// `szRow`/`payloadSize` of the cached row.
    pub payload_size: u32,
    /// `iHdrOffset`.
    pub i_hdr_offset: u32,
    /// The integer value of column `col_memo.0` of the cached row, decoded
    /// by the last `OP_Column` (`usize::MAX`: none): an inner loop that
    /// re-reads an outer row's column gets it without decoding the record
    /// again. Reset whenever a row is cached (`cacheStatus` set current).
    pub col_memo: (usize, i64),
    /// `aType[]`.
    pub a_type: Vec<u32>,
    /// `aOffset[]` (`aOffset[0]` is the header size).
    pub a_offset: Vec<u32>,
    /// The cached row.
    pub row: RowCache,
    /// `pKeyInfo`.
    pub key_info: Option<Rc<KeyInfo>>,
    /// The b-tree cursor (`uc.pCursor`).
    pub bt: BtCursor,
    /// The private database of an ephemeral table, shared by the cursors
    /// that `OP_OpenDup` opened on it (`ub.pBtx`).
    pub eph: Option<EphDb>,
    /// Per-column collations/directions for the index writer.
    pub colls: Vec<Collation>,
    /// Per-column `DESC` flags for the index writer.
    pub descs: Vec<bool>,
    /// The sorter (`uc.pSorter`).
    pub sorter: Option<Sorter>,
}

impl VdbeCursor {
    /// `allocateCursor`.
    pub fn new(e_cur_type: u8, i_db: i32, n_field: u16, bt: BtCursor) -> VdbeCursor {
        let key_info = bt.key_info.clone();
        let (colls, descs) = match &key_info {
            Some(ki) => (
                ki.a_coll
                    .iter()
                    .map(|c| c.as_ref().map_or(Collation::Binary, |c| c.coll.clone()))
                    .collect(),
                ki.a_sort_flags
                    .iter()
                    .map(|f| f & KEYINFO_ORDER_DESC != 0)
                    .collect(),
            ),
            None => (Vec::new(), Vec::new()),
        };
        VdbeCursor {
            e_cur_type,
            i_db,
            null_row: true,
            deferred_moveto: false,
            is_table: key_info.is_none(),
            is_ephemeral: false,
            seek_hit: 0,
            seek_eq: false,
            seq_count: 0,
            moveto_target: 0,
            alt_cursor: None,
            a_alt_map: Vec::new(),
            alt_map_src: (0, 0),
            seek_result: 0,
            cache_status: CACHE_STALE,
            n_field,
            n_hdr_parsed: 0,
            payload_size: 0,
            i_hdr_offset: 0,
            col_memo: (usize::MAX, 0),
            a_type: Vec::new(),
            a_offset: Vec::new(),
            row: RowCache::default(),
            key_info,
            bt,
            eph: None,
            colls,
            descs,
            sorter: None,
        }
    }
}

impl VdbeCursor {
    /// [`new`](Self::new) for a b-tree cursor in a recycled slot: every
    /// field is reset as `new` sets it, but the buffers (`aType`/`aOffset`,
    /// the row copy, the page stack, and the index writer's collation lists
    /// when the `KeyInfo` is the same) keep their allocations — the reuse of
    /// a statement's cursor memory across `sqlite3_reset`.
    #[inline(always)]
    pub fn recycle(
        &mut self,
        e_cur_type: u8,
        i_db: i32,
        n_field: u16,
        root: u32,
        key_info: Option<Rc<KeyInfo>>,
    ) {
        let same_ki = match (&self.key_info, &key_info) {
            (Some(a), Some(b)) => Rc::ptr_eq(a, b),
            (None, None) => true,
            _ => false,
        };
        if !same_ki {
            self.colls.clear();
            self.descs.clear();
            if let Some(ki) = &key_info {
                self.colls.extend(
                    ki.a_coll
                        .iter()
                        .map(|c| c.as_ref().map_or(Collation::Binary, |c| c.coll.clone())),
                );
                self.descs
                    .extend(ki.a_sort_flags.iter().map(|f| f & KEYINFO_ORDER_DESC != 0));
            }
        }
        // Field by field (every field of `new`), keeping the allocations.
        self.bt.recycle(root, key_info.clone());
        self.e_cur_type = e_cur_type;
        self.i_db = i_db;
        self.null_row = true;
        self.deferred_moveto = false;
        self.is_table = key_info.is_none();
        self.is_ephemeral = false;
        self.seek_hit = 0;
        self.seek_eq = false;
        self.seq_count = 0;
        self.moveto_target = 0;
        self.alt_cursor = None;
        self.a_alt_map.clear();
        self.alt_map_src = (0, 0);
        self.seek_result = 0;
        self.cache_status = CACHE_STALE;
        self.n_field = n_field;
        self.n_hdr_parsed = 0;
        self.payload_size = 0;
        self.i_hdr_offset = 0;
        self.col_memo = (usize::MAX, 0);
        // Sized for the table's columns up front (keeping the allocation),
        // so that the statement's first OP_Column takes the fast path. The
        // entries past `nHdrParsed` are written before they are read, so a
        // recycled cursor's (already long enough) arrays are kept as they
        // are.
        if self.a_type.len() < n_field as usize {
            self.a_type.resize(n_field as usize, 0);
        }
        if self.a_offset.len() <= n_field as usize {
            self.a_offset.resize(n_field as usize + 1, 0);
        }
        self.row.page = None;
        self.row.start = 0;
        self.row.len = 0;
        self.row.buf.clear();
        self.key_info = key_info;
        self.eph = None;
        self.sorter = None;
    }

    /// Whether the cursor's ephemeral table is open on another cursor too
    /// (an `OP_OpenDup` group): a write through this one saves the
    /// positions of the others first (`saveAllCursors`).
    #[inline(always)]
    pub fn eph_shared(&self) -> bool {
        self.eph.as_ref().is_some_and(|e| Rc::strong_count(e) > 1)
    }

    /// Drop what a closed cursor must not keep (page snapshots, an
    /// ephemeral database, sorter rows, large buffers) while keeping its
    /// small buffers for [`recycle`](Self::recycle).
    #[inline(always)]
    pub fn release(&mut self) {
        // The pages of a database that goes with the cursor are not kept.
        if self.eph.is_some() {
            self.bt.clear();
        } else {
            self.bt.park();
        }
        self.row.page = None;
        if self.row.buf.capacity() > 4096 {
            self.row.buf = Vec::new();
        }
        self.eph = None;
        self.sorter = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::format::record::encode_record;
    use crate::value::Value;
    use crate::vfs::Vfs;

    fn mem_db() -> WritePager {
        let vfs = crate::vfs::memory::MemoryVfs::new();
        let file = vfs
            .open("db", crate::vfs::OpenFlags::READ_WRITE_CREATE)
            .unwrap();
        WritePager::create(file, None, 512).unwrap()
    }

    #[test]
    fn table_navigation_multi_level() {
        let mut wp = mem_db();
        let root = crate::btree::create_table_root(&mut wp).unwrap();
        let big = alloc::vec![7u8; 60];
        for i in 1..=500i64 {
            let rec = encode_record(&[Value::Integer(i * 2), Value::Blob(big.clone())]);
            crate::btree::insert_table(&mut wp, root, i * 2, &rec).unwrap();
        }
        let mut c = BtCursor::new(root, None);
        assert!(!c.first(&wp).unwrap());
        let mut n = 0;
        let mut prev = 0;
        loop {
            let k = c.integer_key().unwrap();
            assert!(k > prev);
            prev = k;
            n += 1;
            if !c.next(&wp).unwrap() {
                break;
            }
        }
        assert_eq!(n, 500);
        assert!(!c.last(&wp).unwrap());
        assert_eq!(c.integer_key().unwrap(), 1000);
        let mut m = 1;
        while c.previous(&wp).unwrap() {
            m += 1;
        }
        assert_eq!(m, 500);
        assert_eq!(c.table_moveto(&wp, 500, false).unwrap(), 0);
        assert_eq!(c.integer_key().unwrap(), 500);
        let r = c.table_moveto(&wp, 501, false).unwrap();
        let k = c.integer_key().unwrap();
        assert!((r < 0 && k == 500) || (r > 0 && k == 502));
        assert_eq!(c.count(&wp).unwrap(), 500);
        // Save/restore across a delete of the current row.
        c.table_moveto(&wp, 500, false).unwrap();
        c.save_position(&wp).unwrap();
        crate::btree::delete_table(&mut wp, root, 500).unwrap();
        assert!(c.next(&wp).unwrap());
        assert_eq!(c.integer_key().unwrap(), 502);
    }
}
