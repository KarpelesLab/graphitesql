//! The write-side pager: buffered page mutations with atomic, journaled commit.
//!
//! All mutations during a transaction are buffered in an in-memory *overlay*
//! (page number → full page image). Nothing touches the database file until
//! [`commit`](WritePager::commit):
//!
//! * **ROLLBACK** is therefore trivial and always correct — drop the overlay.
//! * **COMMIT** is made crash-safe with a rollback journal: the original
//!   contents of every page about to be overwritten are written to a journal
//!   file and synced *before* the database file is modified; the journal is
//!   cleared only after the database is synced. A crash mid-commit leaves a
//!   journal that the next [`open`](WritePager::open) replays via recovery.
//!
//! Reads consult the overlay first, so within a transaction the pager is
//! read-your-writes consistent. It implements [`PageSource`], so the existing
//! b-tree cursors and schema reader work over it unchanged.

use super::overlay::{Overlay, StagedPage};
use super::pcache::{self, PageCache};
use super::wal::{SharedWalIndex, WalSnapshot};
use super::{Page, PageSource};
use crate::btree::page::{BtreePage, PageType};
use crate::btree::ptrmap::{self, PtrmapType};
use crate::error::{Error, Result};
use crate::format::header::HEADER_LEN;
use crate::format::{DatabaseHeader, TextEncoding};
use crate::vfs::File;
use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::{Cell, OnceCell, RefCell};

/// Bytes of journal page records gathered into one write at commit.
const JOURNAL_BATCH: usize = 1 << 20;

/// The 8-byte magic that opens every SQLite-format rollback journal.
///
/// SQLite writes these exact bytes at offset 0; a journal is only "well-formed"
/// (and therefore a candidate for hot-journal recovery) if they are present.
const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

/// Bytes occupied by the fixed fields of the journal header (magic, record
/// count, checksum nonce, initial page count, sector size, page size). The
/// header is then zero-padded out to [`JOURNAL_SECTOR`].
const JOURNAL_HDR_FIELDS: usize = 28;

/// Sector size assumed for the rollback journal. SQLite hard-codes 512 bytes
/// (there is no portable way to discover the true sector size), so we record the
/// same value at header offset 20 and pad the header out to this boundary. Each
/// page record begins on this boundary so a torn write of the header sector
/// cannot damage the page records that follow.
const JOURNAL_SECTOR: u64 = 512;

/// How long opening a database waits for the `SHARED` lock it reads the
/// header (and the connection its schema) under, while another connection or
/// process is writing — see [`WritePager::open_wal`].
pub(crate) const OPEN_BUSY_TIMEOUT_MS: i64 = 5_000;

/// Compute the 4-byte page checksum exactly as SQLite does: seed with the
/// per-transaction `nonce`, then add the unsigned byte value at offsets
/// `len-200, len-400, …` down to the first non-negative index. The sum wraps in
/// `u32`. A sparse sample (every 200th byte) is intentional — it is what SQLite
/// uses, so the value must match byte-for-byte for cross-recovery.
fn journal_page_checksum(nonce: u32, page: &[u8]) -> u32 {
    let mut cksum = nonce;
    // X starts at len-200 and steps down by 200 while >= 0.
    let mut x = page.len() as isize - 200;
    while x >= 0 {
        cksum = cksum.wrapping_add(page[x as usize] as u32);
        x -= 200;
    }
    cksum
}

/// Fixed file offset of the SQLite "lock byte". The page that contains this byte
/// is never used to store data; on databases larger than 1 GiB it falls on a
/// page after page 1 that the allocator skips.
const PENDING_BYTE: u64 = 0x4000_0000;

/// A pointer-map entry: the page's type and its parent page number.
type PtrmapEntry = (PtrmapType, u32);

/// Auto-vacuum mode of a database, as recorded in the file header.
///
/// SQLite encodes the mode in two header fields: `largest_root_page` (offset 52)
/// is non-zero iff auto-vacuum is enabled, and `incremental_vacuum` (offset 64)
/// distinguishes FULL (0) from INCREMENTAL (non-zero). See the file-format spec,
/// "The Database Header".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AutoVacuum {
    /// Auto-vacuum disabled (the default). `PRAGMA auto_vacuum` reports `0`.
    None,
    /// Full auto-vacuum: free pages are reclaimed automatically on each commit.
    /// `PRAGMA auto_vacuum` reports `1`.
    Full,
    /// Incremental auto-vacuum: free pages are tracked but only reclaimed on
    /// `PRAGMA incremental_vacuum`. `PRAGMA auto_vacuum` reports `2`.
    Incremental,
}

/// The checkpoint mode of `PRAGMA wal_checkpoint(...)` /
/// `sqlite3_wal_checkpoint_v2` — `SQLITE_CHECKPOINT_PASSIVE..TRUNCATE`. Ordered
/// so each mode includes everything the previous one does (the comparisons in
/// [`WritePager::checkpoint_mode`] mirror `wal.c`'s `eMode>=RESTART` checks).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum CheckpointMode {
    /// Copy what can be copied without blocking anyone; never reports busy.
    Passive,
    /// Also take the writer lock and report busy if readers limited the backfill.
    Full,
    /// Full, plus ensure the next writer restarts the WAL from the beginning.
    Restart,
    /// Restart, plus truncate the `-wal` file to zero bytes.
    Truncate,
}

impl CheckpointMode {
    /// Map a `PRAGMA wal_checkpoint(<arg>)` argument to a mode. Unrecognized
    /// names fall back to `Passive`, exactly like `pragma.c` (only `full`,
    /// `restart` and `truncate` are recognized, case-insensitively).
    pub fn from_name(name: &str) -> CheckpointMode {
        if name.eq_ignore_ascii_case("full") {
            CheckpointMode::Full
        } else if name.eq_ignore_ascii_case("restart") {
            CheckpointMode::Restart
        } else if name.eq_ignore_ascii_case("truncate") {
            CheckpointMode::Truncate
        } else {
            CheckpointMode::Passive
        }
    }
}

/// Another connection's uncommitted pages, as seen through a shared page
/// cache (SQLite's shared-cache mode, where every connection reads the one
/// `BtShared` pager — dirty pages included). Installed with
/// [`WritePager::set_shared_view`]; consulted on the read path after this
/// pager's own staged pages and before the file.
pub trait SharedPageView {
    /// The uncommitted image of page `number`, if another connection holds one.
    fn page(&self, number: u32) -> Option<Rc<Vec<u8>>>;
    /// The other connection's uncommitted page count, while it has one.
    fn page_count(&self) -> Option<u32>;
}

/// Staged page images by page number, shared without copying (see
/// [`WritePager::staged_pages`]).
pub type StagedPages = Vec<(u32, Rc<Vec<u8>>)>;

/// A writable pager over a database file, with an optional journal file.
pub struct WritePager {
    file: Box<dyn File>,
    journal: Option<Box<dyn File>>,
    header: DatabaseHeader,
    /// The header as it stands in the **last committed** database. `header` is
    /// mutated in place throughout a transaction (freelist trunk/count,
    /// `largest_root_page`, `user_version`, …), so on ROLLBACK it must be
    /// restored to the committed state — otherwise a stale freelist pointer left
    /// by the rolled-back transaction sends the next allocation reading a page
    /// that only ever existed in the discarded, grown file. Refreshed on every
    /// successful commit (and on the VACUUM image replace), restored by
    /// [`rollback`](Self::rollback).
    committed_header: DatabaseHeader,
    page_size: usize,
    /// Pages currently on disk (the durable page count). A `Cell` because the
    /// `&self` read path refreshes it at a statement boundary when a *foreign*
    /// connection's commit has grown the file (SQLite re-derives the page count
    /// from the fresh page 1 whenever the change counter moves —
    /// `pagerSharedLock`); see [`revalidate_read_cache`](Self::revalidate_read_cache).
    disk_pages: Cell<u32>,
    /// Logical page count including not-yet-flushed allocations. A `Cell` for
    /// the same statement-boundary refresh reason as [`disk_pages`](Self::disk_pages).
    page_count: Cell<u32>,
    /// `sqlite_dbpage`'s pager-level truncation (`sqlite3PagerTruncateImage`
    /// called from `dbpageSync`): the file is cut to this many pages at
    /// commit, while the b-tree page count (the header's) is left alone.
    image_trunc: Cell<Option<u32>>,
    /// Page 1 was overwritten with a raw image by `sqlite_dbpage` when the
    /// b-tree page count was this: the image's in-header page count then
    /// stands at commit (SQLite's b-tree only rewrites it when its own page
    /// count moves).
    raw_page1: Cell<Option<u32>>,
    overlay: Overlay,
    /// The `-wal` file handle, when one was supplied (file-backed databases).
    wal_file: Option<Box<dyn File>>,
    /// WAL runtime state; set when the database is in WAL mode. A `OnceCell`
    /// so the `&self` read path can attach it when another connection has
    /// switched the file into WAL mode (see [`sync_wal_mode`](Self::sync_wal_mode)).
    wal: OnceCell<WalRuntime>,
    /// The write lock currently held on the main file. A write transaction takes
    /// `Reserved` on its first staged page and upgrades to `Exclusive` while
    /// flushing at commit, so a second writer to the same file gets
    /// [`Error::Busy`](crate::Error::Busy). Released on commit/rollback.
    ///
    /// A `Cell` because the persistent read lock is taken lazily on the `&self`
    /// read path ([`begin_read_txn`](Self::begin_read_txn)) — the first `SELECT`
    /// inside an explicit transaction acquires `Shared` through a shared borrow.
    held: HeldLock,
    /// The [`HeldLock::session`] in which
    /// [`revalidate_read_cache`](Self::revalidate_read_cache) last checked the
    /// change counter under `SHARED`: while that lock has been held since, no
    /// connection — in this process or another — can have committed (a commit
    /// needs `EXCLUSIVE`, which every `SHARED` holder keeps out), so the
    /// statements of a read transaction check it once, as `pagerSharedLock`
    /// does (only when the pager goes from no lock to `SHARED`).
    validated_session: Cell<Option<u64>>,
    /// Whether an explicit read transaction is open on this connection. When set,
    /// the pager holds a persistent `Shared` lock for the whole read transaction
    /// (taken by [`begin_read_txn`](Self::begin_read_txn)) rather than only
    /// transiently per page. This makes the reader visible to a concurrent writer
    /// on the same file: the writer's commit-time upgrade to `Exclusive` BUSYs
    /// until the reader ends its transaction, matching SQLite's locking model
    /// (`pager.c` `PAGER_SHARED` held across a read txn). Multiple such readers
    /// still coexist (`Shared` is a counted lock). Cleared and the lock released
    /// by [`end_read_txn`](Self::end_read_txn). A `Cell` for the same `&self`
    /// reason as [`held`](Self::held).
    read_txn: Cell<bool>,
    /// Whether this connection is holding a *transient* autocommit read lock
    /// (ROADMAP C9b-3). A bare autocommit `SELECT` (no open transaction) takes a
    /// `Shared` lock for the duration of the statement so a foreign *process* mid-
    /// commit (holding `PENDING`/`EXCLUSIVE`) cannot be read torn; it is released the moment the statement finishes. Unlike
    /// [`read_txn`](Self::read_txn) this does not pin a repeatable-read snapshot —
    /// it exists only to gate the read against a concurrent foreign writer. Set by
    /// [`begin_autocommit_read`](Self::begin_autocommit_read), cleared by
    /// [`end_autocommit_read`](Self::end_autocommit_read). A `Cell` for the same
    /// `&self` read-path reason as [`held`](Self::held).
    transient_read: Cell<bool>,
    /// The busy timeout in milliseconds (`sqlite3_busy_timeout`; 0 = no busy
    /// handler). The pager invokes the busy handler where SQLite's does: taking
    /// the write lock when no transaction is open (`sqlite3BtreeBeginTrans`)
    /// and upgrading to `EXCLUSIVE` at commit (`pager_wait_on_lock`).
    busy_timeout: Cell<i64>,
    /// Open savepoints (innermost last); each snapshots the staged state so
    /// `ROLLBACK TO` can restore it.
    savepoints: Vec<Savepoint>,
    /// `PRAGMA secure_delete`: when set, the content of a page handed to the
    /// freelist is overwritten with zeros (so deleted data does not linger on
    /// disk). A per-connection runtime setting, not persisted in the file.
    secure_delete: Cell<bool>,
    /// Bounded LRU cache of **clean** pages read from the main file (ROADMAP
    /// C8c). It only ever holds pages served straight from disk — never an
    /// overlay (dirty) or WAL page, both of which `read_page` consults first — so
    /// no dirty page can be evicted from here. A long read-heavy scan evicts
    /// least-recently-used clean pages instead of growing without bound; an
    /// evicted page is simply re-read from disk. Wrapped in a `RefCell` because
    /// `read_page` takes `&self`.
    read_cache: RefCell<PageCache>,
    /// Coherency token for the clean read cache **on the read-only path** (ROADMAP
    /// C8c-2): the database change counter (page 1, bytes 24–27) that the cached
    /// clean pages were read under.
    ///
    /// A pure read-only connection holds no write lock, so — unlike a writer — it
    /// cannot assume the on-disk pages are stable between statements: another
    /// in-process `Connection` may commit and bump the change counter. Caching is
    /// therefore only sound while that counter is unchanged. The token is
    /// established/re-checked at a statement boundary by
    /// [`revalidate_read_cache`](Self::revalidate_read_cache): if page 1's on-disk
    /// counter differs from this token, the cache is stale and is dropped before
    /// the statement reads anything.
    ///
    /// `None` means "not yet validated this statement" — the read cache is not
    /// trusted until a revalidation stamps a token. The write path never consults
    /// this field (it clears the cache on lock transitions instead). A `Cell`
    /// because the read path runs through `&self`.
    read_cache_token: Cell<Option<u32>>,
    /// The change counter (header bytes 24–27) that
    /// [`sync_wal_mode`](Self::sync_wal_mode) read along with the journal-mode
    /// bytes right after `SHARED` was taken from none, for the statement's
    /// [`revalidate_read_cache`](Self::revalidate_read_cache) to use instead of
    /// reading the header again (`pagerSharedLock` reads the file version
    /// once). Taken by its first use; cleared at the next lock from none and
    /// whenever a write intent is acquired.
    header_peek: Cell<Option<u32>>,
    /// Shared-cache mode: the page cache's uncommitted pages of the connection
    /// holding the write transaction (see [`SharedPageView`]). `None` otherwise.
    shared_view: Option<Rc<dyn SharedPageView>>,
    /// (schema-shapes area) `Pager.mxPgno`: `PRAGMA max_page_count`. Growing
    /// the file past it fails with `SQLITE_FULL`.
    mx_pgno: Cell<u32>,
    /// (b-tree layout) `BtShared.pHasContent`: the pages freed as freelist
    /// leaves during this transaction (with the page count when the set was
    /// started; pages past it count as members). Reusing such a page keeps
    /// its current bytes, any other reused leaf starts zeroed — exactly the
    /// page images SQLite's allocator produces.
    has_content: Option<(u32, alloc::collections::BTreeSet<u32>)>,
    /// (journal modes) `Pager.journalMode` of the rollback journal: one of
    /// the `JOURNAL_*` constants (DELETE by default). Decides how a commit
    /// finalizes the journal (`pager_end_transaction`), or whether one is
    /// written at all (MEMORY/OFF).
    journal_mode: u8,
    // Fresh-file page layout (field appended at the end):
    /// This pager created the file (`create*`): until the first write that
    /// leaves the database non-empty, `PRAGMA page_size` / `PRAGMA
    /// encoding` may still reshape page 1 (SQLite writes nothing before the
    /// first write, so the page size and encoding are not fixed yet).
    created_fresh: bool,
    // Page-snapshot epoch (field appended at the end):
    /// Bumped whenever pages may change other than through the staged
    /// overlay (whose own generation counts those changes): the clean read
    /// cache is dropped, or the WAL read snapshot moves. Together with the
    /// overlay generation it is [`PageSource::page_epoch`].
    epoch: Cell<u64>,
    // Virtual-table state (field appended at the end):
    /// State the virtual-table modules keep with the database handle
    /// rather than with a connected table, so that it survives the
    /// reconnection of the table when the catalog is reloaded (FTS3's
    /// pending terms within a transaction): see
    /// [`PageSource::vtab_store`].
    vtab_store: VtabStore,
    // Cross-process journal-mode tracking (fields appended at the end):
    /// The main file's [`foreign_epoch`](File::foreign_epoch) at which this
    /// pager last compared its journal mode (rollback or WAL) with header
    /// byte 19 on disk. Another connection — possibly in another process —
    /// may switch the file into or out of WAL mode between two transactions;
    /// see [`sync_wal_mode`](Self::sync_wal_mode).
    mode_epoch: Cell<Option<u64>>,
    /// Set by [`sync_wal_mode`](Self::sync_wal_mode) on the `&self` read path
    /// when another connection took the file out of WAL mode: the WAL runtime
    /// is dropped by the next write-path lock (which needs `&mut self`).
    wal_left: Cell<bool>,
    /// `PRAGMA wal_autocheckpoint`: after a WAL commit leaves at least this
    /// many frames in the log, a PASSIVE checkpoint runs
    /// (`sqlite3WalDefaultHook`). 0 disables it.
    wal_autockpt: Cell<u32>,
    // Data-version tracking (field appended at the end):
    /// How many times this pager opened a WAL — at open on a WAL-mode
    /// file, on `PRAGMA journal_mode=WAL`, or following another connection's
    /// switch into WAL mode. SQLite's first read transaction on a freshly
    /// opened `Wal` always reports the wal-index header as changed (its copy
    /// starts zeroed), which resets the page cache and so bumps `PRAGMA
    /// data_version` once per open: see [`PageSource::wal_opens`].
    wal_opens: Cell<u64>,
    // Per-b-tree page epochs (fields appended at the end):
    /// How many [`Overlay::generation`] steps were b-tree writes made by a
    /// cursor and reported with [`note_btree_write`](Self::note_btree_write):
    /// the generation less this counts every other change (see
    /// [`PageSource::btree_epoch`]).
    attributed: u64,
    /// The overlay generation after the last reported write to a b-tree,
    /// by root page modulo [`ROOT_GENS`] (b-trees sharing a slot share it:
    /// a write to one only makes the cursors of the others re-read their
    /// pages).
    root_gens: [u64; ROOT_GENS],
    // Cache retention across transactions (field appended at the end):
    /// The clean read cache holds a page read while no lock was held (on
    /// the read-only path, between statements): a write transaction then
    /// drops the cache rather than keep it (see
    /// [`acquire_write_intent_slow`](Self::acquire_write_intent_slow)).
    unlocked_fill: Cell<bool>,
    /// Opened read-only (`SQLITE_OPEN_READONLY`, `BTS_READ_ONLY`): a write
    /// transaction, a checkpoint and the close-time checkpoint are refused
    /// with `attempt to write a readonly database`; `BEGIN IMMEDIATE`
    /// starts a read transaction.
    readonly: bool,
}

/// Slots of [`WritePager`]'s per-b-tree write generations.
const ROOT_GENS: usize = 64;

/// A starting value for [`WritePager`]'s page epoch unique to the pager
/// (its high half numbers the pagers), so that the epochs of two pagers
/// never compare equal: a cursor's snapshot of one pager's pages is never
/// taken for current on another (see [`PageSource::btree_epoch`]).
pub(crate) fn fresh_epoch() -> u64 {
    use core::sync::atomic::{AtomicUsize, Ordering};
    static PAGERS: AtomicUsize = AtomicUsize::new(1);
    (PAGERS.fetch_add(1, Ordering::Relaxed) as u64) << 32
}

/// The type of [`WritePager`]'s virtual-table state store.
pub type VtabStore =
    RefCell<alloc::collections::BTreeMap<alloc::string::String, Rc<dyn core::any::Any>>>;

/// `PAGER_JOURNALMODE_DELETE`: the journal is deleted at commit.
const JOURNAL_DELETE: u8 = 0;
/// `PAGER_JOURNALMODE_PERSIST`: the journal header is zeroed at commit.
const JOURNAL_PERSIST: u8 = 1;
/// `PAGER_JOURNALMODE_OFF`: no rollback journal is written.
const JOURNAL_OFF: u8 = 2;
/// `PAGER_JOURNALMODE_TRUNCATE`: the journal is truncated at commit.
const JOURNAL_TRUNCATE: u8 = 3;
/// `PAGER_JOURNALMODE_MEMORY`: the journal lives in memory (graphitesql's
/// staged overlay already provides ROLLBACK), so no journal file is written.
const JOURNAL_MEMORY: u8 = 4;

/// `SQLITE_DEFAULT_WAL_AUTOCHECKPOINT`: the default `PRAGMA wal_autocheckpoint`.
pub(crate) const DEFAULT_WAL_AUTOCHECKPOINT: u32 = 1000;

/// `SQLITE_MAX_PAGE_COUNT`: the default `Pager.mxPgno`.
pub const MAX_PAGE_COUNT_DEFAULT: u32 = 0xffff_fffe;

/// The lock level a [`WritePager`] holds, plus a counter of its **lock
/// sessions**: it moves on each time the level drops to
/// [`Unlocked`](crate::vfs::LockLevel::Unlocked), so two equal sessions mean
/// the lock was held throughout.
struct HeldLock {
    level: Cell<crate::vfs::LockLevel>,
    session: Cell<u64>,
}

impl Default for HeldLock {
    fn default() -> HeldLock {
        HeldLock {
            level: Cell::new(crate::vfs::LockLevel::Unlocked),
            session: Cell::new(0),
        }
    }
}

impl HeldLock {
    #[inline]
    fn get(&self) -> crate::vfs::LockLevel {
        self.level.get()
    }

    #[inline]
    fn set(&self, level: crate::vfs::LockLevel) {
        if level == crate::vfs::LockLevel::Unlocked {
            self.session.set(self.session.get().wrapping_add(1));
        }
        self.level.set(level);
    }

    /// The current lock session.
    #[inline]
    fn session(&self) -> u64 {
        self.session.get()
    }
}

/// A snapshot of the pager's staged state captured by `SAVEPOINT`.
struct Savepoint {
    name: alloc::borrow::Cow<'static, str>,
    /// Whether nothing was staged when the savepoint opened (it then
    /// represents exactly the committed state). The staged pages themselves
    /// are restored from the [`Overlay`]'s per-savepoint undo log.
    overlay_was_empty: bool,
    header: DatabaseHeader,
    page_count: u32,
}

/// Per-connection live WAL state. Committed frames now live in a **shared**
/// [`SharedWalIndex`] (keyed by path in the VFS) so multiple in-process
/// `Connection`s over the same file read WAL frames coherently (ROADMAP C9c):
///
/// * A reader pins [`snapshot`](WalRuntime::snapshot) (the shared index's
///   high-water mark at read-transaction start) and resolves every page against
///   frames ≤ that snapshot — so a concurrent writer's later commits are invisible
///   until the reader ends its transaction (repeatable read, `wal.c`'s `mxFrame`).
/// * A writer appends its committed frames to both the `-wal` file and the shared
///   index under the write-intent lock, so the next reader of any other connection
///   sees them.
///
/// [`salt`](WalRuntime::salt) and the append cursor for *this* connection's writes
/// are seeded from the shared index at commit time, so two connections writing in
/// turn produce one continuous, checksum-consistent WAL.
struct WalRuntime {
    /// The process-shared wal-index for this file (all connections share it).
    index: SharedWalIndex,
    /// This connection's pinned read snapshot: the frame high-water mark and the
    /// generation it was captured under. Refreshed to the latest commit at each
    /// autocommit statement boundary, but held fixed (pinned) while a read
    /// transaction is open. A `Cell` because the read path and the read-txn
    /// begin/end hooks run through `&self`.
    snapshot: Cell<WalSnapshot>,
    /// The exact `mx_frame` this connection registered as a pinned reader in the
    /// shared index, or `None` if it has no open read transaction. Tracked
    /// separately from [`snapshot`](WalRuntime::snapshot) so that a read-then-write
    /// transaction (whose snapshot advances at commit) still unregisters the mark
    /// it originally registered. A `Cell` for the same `&self` reason as
    /// [`snapshot`](WalRuntime::snapshot).
    registered_mark: Cell<Option<u32>>,
    /// Database size in pages at [`snapshot`](WalRuntime::snapshot) (cached from
    /// the newest visible commit frame, or the main file if none). A `Cell` so the
    /// autocommit snapshot refresh through `&self` can update it.
    db_size: Cell<u32>,
    /// This connection's WAL salts (used when it is the one appending frames).
    salt: [u8; 8],
    /// The wal-index [change sequence](super::wal::WalIndex) as of this
    /// connection's last look, `None` before the first: a different value
    /// means another connection changed the log since.
    seen_seq: Cell<Option<u64>>,
    /// SQLite's `Pager.dbFileVers` in WAL mode: the change counter of page 1
    /// as last read, which a commit that writes page 1 stamps plus one
    /// (`pager_write_changecounter`). Own commits leave it alone, so a run of
    /// commits stamps the same value; `None` when page 1 must be re-read —
    /// another connection changed the log, or a rollback discarded a staged
    /// page 1 — and the committed header's counter is current.
    file_vers: Cell<Option<u32>>,
    /// The wal-index [purge sequence](super::wal::WalIndex) as of
    /// [`snapshot`](WalRuntime::snapshot): part of what the page cache was
    /// filled under (see [`cache_view`](WalRuntime::cache_view)).
    purge: Cell<u64>,
    /// The `(generation, mx_frame, purge)` view the clean read cache holds
    /// pages of, `None` before the first read. Pages read from the log or the
    /// main file at one snapshot stay valid for as long as reads use that
    /// snapshot; when the snapshot moves on, the read path brings the cache
    /// up to date before using it (see [`WritePager::sync_wal_cache`]).
    cache_view: Cell<Option<(u64, u32, u64)>>,
}

impl WalRuntime {
    /// Read at the wal-index's newest snapshot from now on (an unpinned
    /// reader at a statement boundary, or after this connection's own
    /// commit or checkpoint). Returns that snapshot.
    fn adopt_latest(&self) -> WalSnapshot {
        let snap = self.index.with(|ix| {
            self.purge.set(ix.purge_seq());
            ix.snapshot()
        });
        self.snapshot.set(snap);
        snap
    }
}

/// The `-wal` handle `wal_file`, marked as [holding the log
/// open](File::hold_presence) — what lets the last connection to close tell
/// that it is the last (see [`WritePager::close_wal_if_last`]).
fn with_presence(wal_file: Option<Box<dyn File>>) -> Option<Box<dyn File>> {
    if let Some(w) = &wal_file {
        let _ = w.hold_presence();
    }
    wal_file
}

/// `SQLITE_VERSION_NUMBER`, which a commit stamps into header bytes 96..100
/// next to the change counter (`pager_write_changecounter`).
pub(crate) const SQLITE_VERSION_NUMBER: u32 = 3_055_000;

/// The [`Error::Io`] of a checkpoint of a database opened read-only (whose
/// file SQLite cannot write: `SQLITE_IOERR_WRITE`).
pub(crate) const IOERR_WRITE_READONLY: &str = "write to a database opened read-only";

/// `SQLITE_READONLY_ROLLBACK`: a read-only connection found a hot journal it
/// cannot roll back.
pub(crate) const SQLITE_READONLY_ROLLBACK: i32 = 776;

const WAL_MAGIC: u32 = 0x377f_0682; // base magic; the LSB carries the checksum endianness
const WAL_HDR_LEN: usize = 32;
const WAL_FRAME_HDR_LEN: usize = 24;

/// One frame written during a WAL commit, staged for publication into the shared
/// wal-index after the `-wal` file is synced: `(page_no, commit_db_size, bytes,
/// next append offset, running checksum)`.
type AppendedFrame = (u32, u32, Vec<u8>, u64, (u32, u32));

/// `lockBtree`'s page count: the in-header one when it is valid (written by
/// the transaction that set the change counter) and within the file, else
/// the file's.
fn logical_page_count(header: &DatabaseHeader, file_pages: u32) -> u32 {
    if header.size_in_pages_valid() && header.size_in_pages <= file_pages {
        header.size_in_pages
    } else {
        file_pages
    }
}

impl WritePager {
    /// Open an existing database file for writing. Replays the journal first if a
    /// previous commit was interrupted.
    pub fn open(file: Box<dyn File>, journal: Option<Box<dyn File>>) -> Result<WritePager> {
        Self::open_wal(file, journal, None)
    }

    /// Like [`open`](Self::open), but also given the `-wal` companion file so the
    /// database can be opened (and reopened) in WAL mode.
    pub fn open_wal(
        file: Box<dyn File>,
        journal: Option<Box<dyn File>>,
        wal_file: Option<Box<dyn File>>,
    ) -> Result<WritePager> {
        Self::open_wal_mode(file, journal, wal_file, false)
    }

    /// [`open_wal`](Self::open_wal) of a database opened read-only (see
    /// [`set_readonly`](Self::set_readonly)): a hot journal is not rolled
    /// back but refused with `SQLITE_READONLY_ROLLBACK`
    /// ([`Error::ReadOnlyCode`]).
    pub fn open_wal_readonly(
        file: Box<dyn File>,
        journal: Option<Box<dyn File>>,
        wal_file: Option<Box<dyn File>>,
    ) -> Result<WritePager> {
        Self::open_wal_mode(file, journal, wal_file, true)
    }

    fn open_wal_mode(
        mut file: Box<dyn File>,
        mut journal: Option<Box<dyn File>>,
        wal_file: Option<Box<dyn File>>,
        readonly: bool,
    ) -> Result<WritePager> {
        use crate::vfs::LockLevel;
        // Like the start of a read transaction (`pagerSharedLock`): hold SHARED
        // while checking for a hot journal and reading the header (and WAL), so
        // a concurrent writer's commit can never be read half-done. A writer
        // holding the file is waited for (see `open_shared_lock`).
        Self::open_shared_lock(file.as_mut(), &mut journal, readonly)?;
        let file_size = file.size()?;
        if file_size < HEADER_LEN as u64 {
            return Err(Error::Corrupt("file too small to be a database".into()));
        }
        let mut head = [0u8; HEADER_LEN];
        file.read_exact_at(&mut head, 0)?;
        let header = DatabaseHeader::parse(&head)?;
        let page_size = header.page_size as usize;
        if file_size % page_size as u64 != 0 {
            return Err(Error::Corrupt(
                "file size not a multiple of page size".into(),
            ));
        }
        let pages = (file_size / page_size as u64) as u32;
        // If the database is in WAL mode, attach to the shared wal-index for this
        // path. Seed it from the `-wal` file if it is still empty (first open of
        // this file in the process); otherwise adopt whatever a sibling connection
        // has already published, so reads are coherent across connections.
        let mut header = header;
        // A WAL-mode file whose `-wal` holds no committed frame (absent, empty,
        // or only a header) is still in WAL mode: attach an empty log, so the
        // next commit appends frames instead of writing the main file in
        // rollback mode (`pagerOpenWalIfPresent` + `lockBtree`'s `page1[19]==2`).
        let wal = if header.read_version == 2 {
            match wal_file.as_deref() {
                Some(w) => Some(Self::attach_or_empty(w, page_size, pages)?),
                None => None,
            }
        } else {
            None
        };
        // The newest committed page 1 may live in the WAL; parse the header
        // *through* it, as sqlite reads page 1 via the WAL once the log is
        // attached (`pagerSharedLock` → `walFindFrame`). Without this the
        // header snapshot (change counter, user_version, freelist head, …) is
        // stale whenever page 1 was rewritten since the last checkpoint.
        if let Some(w) = &wal
            && let Some(p1) = w
                .index
                .with(|ix| ix.find_frame(1, w.snapshot.get().mx_frame))
        {
            header = DatabaseHeader::parse(&p1)?;
        }
        // `attach_wal` just reconciled the index with the disk, under the lock.
        if let Some(w) = &wal {
            let epoch = file.foreign_epoch();
            w.index.with(|ix| ix.set_disk_epoch(epoch));
        }
        // (An error above drops `file`, which releases its lock.)
        let _ = file.unlock(LockLevel::Unlocked);
        let page_count =
            logical_page_count(&header, wal.as_ref().map_or(pages, |w| w.db_size.get()));
        let opened = u64::from(wal.is_some());
        let mode_epoch = file.foreign_epoch();
        let wal = match wal {
            Some(w) => OnceCell::from(w),
            None => OnceCell::new(),
        };
        Ok(WritePager {
            file,
            journal,
            committed_header: header.clone(),
            header,
            page_size,
            disk_pages: Cell::new(pages),
            page_count: Cell::new(page_count),
            image_trunc: Cell::new(None),
            raw_page1: Cell::new(None),
            overlay: Overlay::new(),
            wal_file: with_presence(wal_file),
            wal,
            held: HeldLock::default(),
            validated_session: Cell::new(None),
            read_txn: Cell::new(false),
            transient_read: Cell::new(false),
            busy_timeout: Cell::new(0),
            readonly,
            savepoints: Vec::new(),
            secure_delete: Cell::new(false),
            read_cache: RefCell::new(PageCache::new(pcache::DEFAULT_CACHE_SIZE, page_size)),
            read_cache_token: Cell::new(None),
            header_peek: Cell::new(None),
            shared_view: None,
            mx_pgno: Cell::new(MAX_PAGE_COUNT_DEFAULT),
            has_content: None,
            journal_mode: JOURNAL_DELETE,
            created_fresh: false,
            epoch: Cell::new(fresh_epoch()),
            vtab_store: RefCell::default(),
            mode_epoch: Cell::new(mode_epoch),
            wal_left: Cell::new(false),
            wal_autockpt: Cell::new(DEFAULT_WAL_AUTOCHECKPOINT),
            wal_opens: Cell::new(opened),
            attributed: 0,
            root_gens: [0; ROOT_GENS],
            unlocked_fill: Cell::new(false),
        })
    }

    /// Create a brand-new, empty database (a single `sqlite_schema` leaf page).
    pub fn create(
        file: Box<dyn File>,
        journal: Option<Box<dyn File>>,
        page_size: u32,
    ) -> Result<WritePager> {
        Self::create_wal(file, journal, None, page_size)
    }

    /// Like [`create`](Self::create), with the `-wal` companion file available.
    pub fn create_wal(
        file: Box<dyn File>,
        journal: Option<Box<dyn File>>,
        wal_file: Option<Box<dyn File>>,
        page_size: u32,
    ) -> Result<WritePager> {
        Self::create_auto_vacuum(file, journal, wal_file, page_size, AutoVacuum::None)
    }

    /// Create a brand-new, empty database in the given auto-vacuum `mode`.
    ///
    /// For an *empty* database (just page 1, no user tables) SQLite records the
    /// mode purely in the header: `largest_root_page` (offset 52) is set to `1`
    /// when auto-vacuum is enabled (FULL or INCREMENTAL) and `0` when it is off,
    /// and `incremental_vacuum` (offset 64) is `1` for INCREMENTAL, `0`
    /// otherwise. The file is still a single page — no pointer-map page exists
    /// yet, so there is no ptrmap maintenance to do here. (Those values were
    /// confirmed empirically against `sqlite3 3.50.4`.)
    ///
    /// This is the storage foundation for auto-vacuum; the ptrmap *write*
    /// maintenance that keeps the map current as pages are allocated/freed is a
    /// separate concern layered on top.
    pub fn create_auto_vacuum(
        file: Box<dyn File>,
        journal: Option<Box<dyn File>>,
        wal_file: Option<Box<dyn File>>,
        page_size: u32,
        mode: AutoVacuum,
    ) -> Result<WritePager> {
        if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() {
            return Err(Error::Error(format!("invalid page size {page_size}")));
        }
        // Empty auto-vacuum db: page 1 is its own largest (and only) root.
        let (largest_root_page, incremental_vacuum) = match mode {
            AutoVacuum::None => (0, 0),
            AutoVacuum::Full => (1, 0),
            AutoVacuum::Incremental => (1, 1),
        };
        let header = DatabaseHeader {
            page_size,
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
            largest_root_page,
            text_encoding: TextEncoding::Utf8,
            user_version: 0,
            incremental_vacuum,
            application_id: 0,
            version_valid_for: 1,
            sqlite_version_number: SQLITE_VERSION_NUMBER,
        };
        let mut wp = WritePager {
            file,
            journal,
            committed_header: header.clone(),
            header,
            page_size: page_size as usize,
            disk_pages: Cell::new(0),
            page_count: Cell::new(1),
            image_trunc: Cell::new(None),
            raw_page1: Cell::new(None),
            overlay: Overlay::new(),
            wal_file: with_presence(wal_file),
            wal: OnceCell::new(),
            held: HeldLock::default(),
            validated_session: Cell::new(None),
            read_txn: Cell::new(false),
            transient_read: Cell::new(false),
            busy_timeout: Cell::new(0),
            readonly: false,
            savepoints: Vec::new(),
            secure_delete: Cell::new(false),
            read_cache: RefCell::new(PageCache::new(
                pcache::DEFAULT_CACHE_SIZE,
                page_size as usize,
            )),
            read_cache_token: Cell::new(None),
            header_peek: Cell::new(None),
            shared_view: None,
            mx_pgno: Cell::new(MAX_PAGE_COUNT_DEFAULT),
            has_content: None,
            journal_mode: JOURNAL_DELETE,
            created_fresh: true,
            epoch: Cell::new(fresh_epoch()),
            vtab_store: RefCell::default(),
            mode_epoch: Cell::new(None),
            wal_left: Cell::new(false),
            wal_autockpt: Cell::new(DEFAULT_WAL_AUTOCHECKPOINT),
            wal_opens: Cell::new(0),
            attributed: 0,
            root_gens: [0; ROOT_GENS],
            unlocked_fill: Cell::new(false),
        };
        // Page 1: db header (0..100) + an empty table-leaf b-tree at offset 100.
        let mut page1 = vec![0u8; page_size as usize];
        wp.header.write_to(&mut page1)?;
        write_empty_leaf_header(&mut page1, HEADER_LEN, page_size);
        wp.overlay.insert(1, page1);
        Ok(wp)
    }

    /// The database header (reflects in-transaction changes once committed).
    /// Touching it marks page 1 dirty so a header-only change (e.g.
    /// `PRAGMA user_version=…`) is still flushed by `commit`, which otherwise
    /// short-circuits when no pages changed.
    pub fn header_mut(&mut self) -> &mut DatabaseHeader {
        if !self.overlay.contains_key(&1)
            && let Ok(p) = self.read_page(1)
        {
            self.overlay.insert(1, p);
        }
        &mut self.header
    }

    /// Read the full bytes of page `number` (overlay first, then WAL, then disk).
    ///
    /// Clean pages read from the main file are served through a bounded LRU cache
    /// (the `read_cache` field) so a long scan does not grow the resident set
    /// without bound. The overlay (dirty pages) and the WAL are consulted *before*
    /// the cache, so the cache only ever holds — and only ever returns — clean
    /// on-disk pages; a dirty page is therefore never evictable from it.
    ///
    /// # Coherency
    ///
    /// The clean read cache is trusted under exactly two regimes, both of which
    /// guarantee the cached bytes still match the file:
    ///
    /// * **Write transaction** — this connection holds a write lock (`Reserved`+),
    ///   so it is the only writer and the on-disk clean pages cannot change beneath
    ///   the cache. The cache is cleared on every lock transition (see
    ///   `acquire_write_intent` and `release_locks`).
    /// * **Read-only, validated** — this connection holds no write lock, but a
    ///   statement boundary has just confirmed (via
    ///   [`revalidate_read_cache`](Self::revalidate_read_cache)) that page 1's
    ///   on-disk change counter still equals the token the cache was populated
    ///   under. A foreign `Connection` bumps that counter on every commit, so an
    ///   unchanged counter means no foreign write has landed since the cache was
    ///   filled. The token is `Some` only while that invariant holds; the next
    ///   statement re-checks and drops the cache if it changed.
    ///
    /// With neither regime active (`read_cache_token` is `None` and no write lock),
    /// the cache is bypassed and the page is read straight from disk, exactly as
    /// before — the read-only path stays correct even if the exec layer never calls
    /// the revalidation hook.
    pub fn read_page(&self, number: u32) -> Result<Vec<u8>> {
        let rc = self.read_page_rc(number)?;
        Ok(Rc::try_unwrap(rc).unwrap_or_else(|rc| rc.as_ref().clone()))
    }

    /// Run `f` over the current bytes of page `number` without copying them
    /// when the page is staged or cached (the common case on the write path).
    pub fn with_page<R>(&self, number: u32, f: impl FnOnce(&[u8]) -> R) -> Result<R> {
        if let Some(bytes) = self.overlay.get(&number) {
            return Ok(f(bytes));
        }
        let rc = self.read_page_rc(number)?;
        Ok(f(&rc))
    }

    /// The current image of page `number`, shared (no copy): the staged
    /// page when there is one, else the cached or freshly read page.
    pub(crate) fn page_rc(&self, number: u32) -> Result<Rc<Vec<u8>>> {
        if let Some(bytes) = self.overlay.get(&number) {
            return Ok(Rc::clone(bytes));
        }
        self.read_page_rc(number)
    }

    /// Mutable access to page `number` for an in-place edit: stages it in the
    /// overlay (reading it first if needed) and records its pre-image for any
    /// open savepoint, exactly as a [`write_page`](Self::write_page) of the
    /// edited bytes would.
    pub fn page_mut(&mut self, number: u32) -> Result<&mut Vec<u8>> {
        self.acquire_write_intent()?;
        if !self.overlay.contains_key(&number) {
            let bytes = self.read_page(number)?;
            self.overlay.insert(number, bytes);
        }
        Ok(self
            .overlay
            .get_mut(number)
            .expect("page staged just above"))
    }

    /// Page `number` staged for an in-place edit by the b-tree layer (see
    /// [`Overlay::edit`]): staged first if needed, its pre-image recorded
    /// for the open savepoints. The caller edits the buffer
    /// (`Rc::make_mut`) and stores the page's free space after the edit in
    /// [`n_free`](StagedPage::n_free) (or -1): SQLite's `MemPage.nFree`,
    /// kept with the page.
    #[inline(always)]
    pub(crate) fn edit_page(&mut self, number: u32) -> Result<&mut StagedPage> {
        if self.held.get() < crate::vfs::LockLevel::Reserved || !self.overlay.contains_key(&number)
        {
            self.stage_page(number)?;
        }
        Ok(self.overlay.edit(number).expect("page staged just above"))
    }

    /// What [`edit_page`](Self::edit_page) does first unless the write lock
    /// is held and page `number` staged already: take the lock, and stage
    /// the page with its current bytes.
    #[inline(never)]
    #[cold]
    fn stage_page(&mut self, number: u32) -> Result<()> {
        self.acquire_write_intent()?;
        if !self.overlay.contains_key(&number) {
            let bytes = self.read_page(number)?;
            self.overlay.insert(number, bytes);
        }
        Ok(())
    }

    /// The free space the b-tree layer last recorded for staged page
    /// `number` (see [`edit_page`](Self::edit_page)); -1 when unknown.
    #[inline]
    pub(crate) fn free_hint(&self, number: u32) -> i64 {
        self.overlay.n_free(number)
    }

    /// Record `n_free` as the free space of staged page `number`, which the
    /// b-tree layer just wrote, until the page next changes.
    #[inline]
    pub(crate) fn set_free_hint(&mut self, number: u32, n_free: i64) {
        self.overlay.set_n_free(number, n_free);
    }

    /// The generation of the staged pages (see [`Overlay::generation`]).
    #[inline]
    pub(crate) fn overlay_generation(&self) -> u64 {
        self.overlay.generation()
    }

    /// Report that the staged-page changes since generation `before` were
    /// one write to the b-tree rooted at `root` made through a cursor, which
    /// touched no page of another b-tree: cursors on other b-trees may then
    /// keep the pages they hold (see [`PageSource::btree_epoch`]).
    #[inline]
    pub(crate) fn note_btree_write(&mut self, root: u32, before: u64) {
        let now = self.overlay.generation();
        self.attributed += now.wrapping_sub(before);
        self.root_gens[root as usize % ROOT_GENS] = now;
    }

    /// Hand back the bytes of page `number` taken out of a
    /// [`page_mut`](Self::page_mut) borrow (`mem::take` of the buffer) after
    /// editing them. The page is still staged and its pre-image already
    /// recorded for the open savepoints, so this only stores the bytes (and
    /// counts as a write); it falls back to `page_mut` otherwise.
    pub fn put_back_page(&mut self, number: u32, data: Vec<u8>) -> Result<()> {
        if let Some(slot) = self.overlay.get_staged_unique(number) {
            *slot = data;
            return Ok(());
        }
        *self.page_mut(number)? = data;
        Ok(())
    }

    /// Whether `PRAGMA secure_delete` is on (freed cell bytes must be zeroed).
    pub fn secure_delete(&self) -> bool {
        self.secure_delete.get()
    }

    /// Install (or remove) the shared-cache view of another connection's
    /// uncommitted pages (see [`SharedPageView`]).
    pub fn set_shared_view(&mut self, view: Option<Rc<dyn SharedPageView>>) {
        self.shared_view = view;
    }

    /// This pager's staged (uncommitted) pages and logical page count, shared
    /// without copying — what a shared page cache exposes to the other
    /// connections on it.
    pub fn staged_pages(&self) -> (StagedPages, u32) {
        let pages = self
            .overlay
            .iter()
            .map(|(n, p)| (*n, Rc::clone(p)))
            .collect();
        (pages, self.page_count.get())
    }

    /// Drop the clean read cache (its pages may no longer be current): a
    /// new page epoch.
    fn clear_read_cache(&self) {
        self.read_cache.borrow_mut().clear();
        self.unlocked_fill.set(false);
        self.epoch.set(self.epoch.get().wrapping_add(1));
    }

    /// Bring the clean read cache in WAL mode up to the view of `snap` (and
    /// the runtime's purge sequence): what it holds was read at the
    /// [`cache_view`](WalRuntime::cache_view) snapshot, and only the pages
    /// of the frames in between can differ. Within one generation those are
    /// the frames `(old mx, new mx]`; across a restart of a fully backfilled
    /// log, every frame of the new generation (the pages of the old snapshot
    /// are all in the main file). Anything else — another restart, a reset,
    /// a purge, a snapshot behind the index — drops the whole cache, as
    /// SQLite's `pager_reset` does whenever the wal-index header changed.
    fn sync_wal_cache(&self, w: &WalRuntime, snap: WalSnapshot) {
        let view = (snap.generation, snap.mx_frame, w.purge.get());
        let old = w.cache_view.get();
        if old == Some(view) {
            return;
        }
        let mut cache = self.read_cache.borrow_mut();
        let kept = old.is_some_and(|(g, m, p)| {
            p == view.2
                && w.index.with(|ix| {
                    if ix.generation() != view.0 || view.1 > ix.mx_frame() {
                        return false;
                    }
                    let lo = if g == view.0 && m <= view.1 {
                        m
                    } else if ix.restarted_from() == Some((g, m)) {
                        0
                    } else {
                        return false;
                    };
                    ix.for_each_frame_page(lo, view.1, |pg| cache.invalidate(pg));
                    true
                })
        });
        if !kept {
            cache.clear();
        }
        drop(cache);
        w.cache_view.set(Some(view));
    }

    /// [`read_page`](Self::read_page), sharing the buffer when possible.
    ///
    /// The hot path of a b-tree descent (`sqlite3PagerGet` → `pcache1Fetch`
    /// finding the page): a staged page, or a clean page the read cache
    /// holds and may serve (rollback mode, no shared cache, see
    /// [`read_page`](Self::read_page)'s coherency rules). Everything else
    /// is [`read_page_rc_slow`](Self::read_page_rc_slow).
    #[inline]
    fn read_page_rc(&self, number: u32) -> Result<Rc<Vec<u8>>> {
        if let Some(bytes) = self.overlay.get(&number) {
            return Ok(Rc::clone(bytes));
        }
        let probed = self.shared_view.is_none()
            && self.wal.get().is_none()
            && number != 0
            && number <= self.disk_pages.get()
            && (self.held.get() >= crate::vfs::LockLevel::Reserved
                || self.read_cache_token.get().is_some());
        if probed && let Some(bytes) = self.read_cache.borrow_mut().get(number) {
            return Ok(bytes);
        }
        self.read_page_rc_slow(number, probed)
    }

    /// [`read_page_rc`](Self::read_page_rc) of a page its fast path does
    /// not serve; `probed`: the fast path looked the page up in the read
    /// cache already (and missed).
    #[inline(never)]
    fn read_page_rc_slow(&self, number: u32, probed: bool) -> Result<Rc<Vec<u8>>> {
        if let Some(bytes) = self.shared_view.as_ref().and_then(|v| v.page(number)) {
            return Ok(bytes);
        }
        // In WAL mode, the newest committed version of a page (up to this
        // connection's pinned snapshot) may live in the shared wal-index; any page
        // ≤ the snapshot db size that is *not* in the WAL comes from the main file
        // (checkpoint guarantees it is there). A sibling connection may have grown
        // or checkpointed the main file since this connection last synced its
        // `disk_pages`, so bound the read by the snapshot db size (not the
        // possibly-stale `disk_pages`).
        //
        // Either way the page is the one of this connection's snapshot, so —
        // like SQLite's page cache in WAL mode, which keeps its pages for as
        // long as the wal-index header is unchanged — it is cached under that
        // snapshot (see `sync_wal_cache`). Not once another connection took
        // the file out of WAL mode: the main file is then written in place.
        if let Some(w) = self.wal.get() {
            let cacheable = !self.wal_left.get();
            let snap = w.snapshot.get();
            if cacheable {
                self.sync_wal_cache(w, snap);
                if number <= w.db_size.get()
                    && let Some(bytes) = self.read_cache.borrow_mut().get(number)
                {
                    return Ok(bytes);
                }
            }
            let mut data = self.read_cache.borrow_mut().take_buffer(self.page_size);
            let buf = Rc::get_mut(&mut data).expect("a fresh buffer is unique");
            let in_wal = w
                .index
                .with(|ix| ix.read_frame_into(number, snap.mx_frame, buf));
            cov!(in_wal);
            if !in_wal {
                if number == 0 || number > w.db_size.get() {
                    return Err(crate::fuzzcov::corrupt(format!(
                        "page {number} out of range"
                    )));
                }
                self.file
                    .read_exact_at(buf, (number as u64 - 1) * self.page_size as u64)?;
            }
            if cacheable {
                self.read_cache
                    .borrow_mut()
                    .insert(number, Rc::clone(&data));
            }
            return Ok(data);
        }
        if number == 0 || number > self.disk_pages.get() {
            return Err(crate::fuzzcov::corrupt(format!(
                "page {number} out of range"
            )));
        }
        // Trust the cache under a write lock (we are the only writer) or on the
        // read-only path once a statement boundary has stamped a still-valid
        // change-counter token (see method docs).
        let cacheable = self.held.get() >= crate::vfs::LockLevel::Reserved
            || self.read_cache_token.get().is_some();
        if cacheable
            && !probed
            && let Some(bytes) = self.read_cache.borrow_mut().get(number)
        {
            return Ok(bytes);
        }
        // A page read with no lock held may come from a foreign commit
        // half-written under it: noted, so that a write transaction does
        // not keep it (see `unlocked_fill`).
        if cacheable && self.held.get() < crate::vfs::LockLevel::Shared {
            self.unlocked_fill.set(true);
        }
        // `read_exact_at` fills the whole buffer (or fails), so a recycled
        // one needs no zeroing.
        let mut data = if cacheable {
            self.read_cache.borrow_mut().take_buffer(self.page_size)
        } else {
            Rc::new(vec![0u8; self.page_size])
        };
        let buf = Rc::get_mut(&mut data).expect("a fresh buffer is unique");
        self.file
            .read_exact_at(buf, (number as u64 - 1) * self.page_size as u64)?;
        if cacheable {
            self.read_cache
                .borrow_mut()
                .insert(number, Rc::clone(&data));
        }
        Ok(data)
    }

    /// Revalidate the clean read cache against the database's on-disk **change
    /// counter** (page 1, bytes 24–27) at a statement boundary, for the read-only
    /// path (ROADMAP C8c-2).
    ///
    /// A pure read-only connection holds no write lock, so between statements a
    /// foreign in-process `Connection` may commit and rewrite pages under it. The
    /// change counter is SQLite's monotonic "the file changed" token: it is bumped
    /// on every commit. This method reads that counter directly from disk and:
    ///
    /// * if it differs from the token the cache was populated under (or the cache
    ///   was never validated), **drops the entire cache** and re-stamps the token,
    ///   so the upcoming statement re-reads fresh pages from disk;
    /// * if it is unchanged, leaves the cache intact — the cached clean pages are
    ///   still byte-identical to the file, so the statement may reuse them.
    ///
    /// Either way, after this call `read_cache_token` is `Some(current counter)`,
    /// which is what enables the cache for the duration of the statement (see
    /// [`read_page`](Self::read_page)). Call it once at the start of each read
    /// statement, before any page is read.
    ///
    /// A no-op while a write lock is held: a writer owns the file and manages the
    /// cache through its lock transitions, so the read-only token must not
    /// interfere. In WAL mode the change counter is not the authority for reads
    /// (the WAL is), so this also leaves the cache untouched there.
    ///
    /// Reading page 1 goes through [`read_page`](Self::read_page); costing one page
    /// read per statement (itself cached once the token is set), which is far
    /// cheaper than re-reading every page of every statement from disk.
    pub fn revalidate_read_cache(&self) {
        // In WAL mode the shared wal-index — not the change counter — is the read
        // authority. Advance this connection's read snapshot to the latest commit
        // so an autocommit statement sees a sibling connection's committed WAL
        // frames (ROADMAP C9c). A pinned reader (open read transaction) keeps its
        // fixed snapshot for repeatable read; a writer owns coherency through its
        // lock. Then leave the clean read cache alone (it is bypassed in WAL mode).
        if let Some(w) = self.wal.get() {
            if self.held.get() < crate::vfs::LockLevel::Reserved
                && w.registered_mark.get().is_none()
            {
                let before = (w.snapshot.get(), w.purge.get(), w.db_size.get());
                let (snap, logged) = w.index.with(|ix| {
                    w.purge.set(ix.purge_seq());
                    let snap = ix.snapshot();
                    (snap, ix.snapshot_db_size(snap.mx_frame))
                });
                w.snapshot.set(snap);
                // The snapshot db size comes from the newest visible WAL commit;
                // if the WAL was reset (checkpointed) it has none, so fall back to
                // the *current* main-file page count (a sibling may have grown or
                // checkpointed it since this connection last synced `disk_pages`).
                let db = logged
                    .or_else(|| self.main_file_page_count())
                    .unwrap_or(self.disk_pages.get());
                w.db_size.set(db);
                // Pages read before are still current unless the view moved.
                let (b_snap, b_purge, b_db) = before;
                if (b_snap.generation, b_snap.mx_frame, b_purge, b_db)
                    != (snap.generation, snap.mx_frame, w.purge.get(), db)
                {
                    self.epoch.set(self.epoch.get().wrapping_add(1));
                }
            }
            return;
        }
        // Under a write lock the writer already owns coherency.
        let held = self.held.get();
        if held >= crate::vfs::LockLevel::Reserved {
            return;
        }
        // Checked already under the SHARED lock held since: nothing can have
        // committed (see `validated_session`). Not with a shared cache, whose
        // writer's pages change without a commit.
        let shared = held == crate::vfs::LockLevel::Shared && self.shared_view.is_none();
        if shared
            && self.read_cache_token.get().is_some()
            && self.validated_session.get() == Some(self.held.session())
        {
            return;
        }
        self.validated_session
            .set(shared.then(|| self.held.session()));
        let current = match self.disk_change_counter() {
            Some(c) => c,
            // Could not read the counter (e.g. an empty/absent page 1): fall back
            // to the always-correct uncached path by clearing the token.
            None => {
                self.read_cache_token.set(None);
                self.clear_read_cache();
                return;
            }
        };
        if self.read_cache_token.get() != Some(current) {
            // The file changed under us (or this is the first statement): the
            // cached clean pages may be stale, so drop them and re-stamp.
            self.clear_read_cache();
            self.read_cache_token.set(Some(current));
            // A foreign commit may also have grown (or shrunk) the file, so the
            // page bound this pager derived at open is stale — SQLite re-derives
            // nPage from the fresh page 1 whenever the file version moves. No
            // staged state can exist here (no write lock is held), so the
            // logical count tracks the durable one.
            if let Some(pages) = self.main_file_page_count() {
                self.disk_pages.set(pages);
                self.page_count.set(self.disk_logical_page_count(pages));
            }
        }
    }

    /// The current number of pages in the **main** database file, read fresh from
    /// its size. Used in WAL mode to bound reads that fall through to the main
    /// file after a sibling connection has grown or checkpointed it (so a stale
    /// per-connection `disk_pages` does not reject a page that now exists).
    /// Returns `None` if the size cannot be read or is not a page multiple.
    fn main_file_page_count(&self) -> Option<u32> {
        let size = self.file.size().ok()?;
        if self.page_size == 0 || size % self.page_size as u64 != 0 {
            return None;
        }
        Some((size / self.page_size as u64) as u32)
    }

    /// `lockBtree`'s corruption check: at a transaction boundary, the valid
    /// in-header page count exceeds the pages the database holds (the
    /// file's, or the WAL snapshot's) — e.g. after `sqlite_dbpage` cut it
    /// below the b-tree. SQLite then fails every statement with
    /// `SQLITE_CORRUPT` unless `writable_schema` is on.
    pub fn header_overflows_file(&self) -> bool {
        let disk = self
            .wal
            .get()
            .map_or(self.disk_pages.get(), |w| w.db_size.get());
        self.overlay.is_empty()
            && disk > 0
            && self.committed_header.size_in_pages_valid()
            && self.committed_header.size_in_pages > disk
    }

    /// [`logical_page_count`] for a main file of `pages` pages, from the
    /// header as it stands on disk now.
    fn disk_logical_page_count(&self, pages: u32) -> u32 {
        let mut head = [0u8; HEADER_LEN];
        if pages == 0 || self.file.read_exact_at(&mut head, 0).is_err() {
            return pages;
        }
        DatabaseHeader::parse(&head).map_or(pages, |h| logical_page_count(&h, pages))
    }

    /// Read the database change counter (page 1, bytes 24–27, big-endian) straight
    /// from disk, bypassing the cache. Returns `None` if page 1 cannot be read.
    fn disk_change_counter(&self) -> Option<u32> {
        // The counter read under the lock this statement took, when it is
        // still held and nothing was written since (see `header_peek`).
        let peek = self.header_peek.take();
        if self.disk_pages.get() == 0 {
            return None;
        }
        if self.held.get() >= crate::vfs::LockLevel::Shared
            && let Some(c) = peek
        {
            return Some(c);
        }
        let mut hdr = [0u8; 28];
        self.file.read_exact_at(&mut hdr, 0).ok()?;
        Some(be32(&hdr, 24))
    }

    /// The change counter on disk, read with the lock held now: the one
    /// [`sync_wal_mode`](Self::sync_wal_mode) read when the lock was taken
    /// (left for [`disk_change_counter`](Self::disk_change_counter)), else
    /// read now (and kept the same way). `None` if page 1 cannot be read.
    fn locked_change_counter(&self) -> Option<u32> {
        if let Some(c) = self.header_peek.get() {
            return Some(c);
        }
        if self.disk_pages.get() == 0 {
            return None;
        }
        let mut hdr = [0u8; 28];
        self.file.read_exact_at(&mut hdr, 0).ok()?;
        let c = be32(&hdr, 24);
        self.header_peek.set(Some(c));
        Some(c)
    }

    /// Reconfigure the bounded clean-page read cache from a `cache_size` value
    /// (the `cache_size` PRAGMA convention: a positive value is a page count, a
    /// negative value is KiB of memory). Lowering it evicts the
    /// least-recently-used clean pages immediately. Dirty pages live in the
    /// overlay and are unaffected.
    pub fn set_cache_size(&self, cache_size: i64) {
        self.read_cache
            .borrow_mut()
            .set_cache_size(cache_size, self.page_size);
    }

    /// The number of **clean** pages currently resident in the read cache.
    /// Read-only accessor used to assert the LRU bound holds; not part of the
    /// stable API. Dirty (overlay) pages are not counted here — they are tracked
    /// separately and never evicted.
    #[doc(hidden)]
    pub fn resident_clean_pages(&self) -> usize {
        self.read_cache.borrow().len()
    }

    /// Cumulative `(hits, misses)` of the clean read cache since this pager was
    /// opened. A hit is a page served from cache; a miss is one that had to be
    /// read from disk. Read-only accessor used by tests to prove repeated
    /// same-page reads within a statement avoid disk; not part of the stable API.
    #[doc(hidden)]
    pub fn read_cache_stats(&self) -> (u64, u64) {
        self.read_cache.borrow().stats()
    }

    /// The number of dirty (staged, not-yet-committed) pages held in the overlay.
    /// These are never evictable. Read-only accessor for tests; not stable API.
    #[doc(hidden)]
    pub fn resident_dirty_pages(&self) -> usize {
        self.overlay.len()
    }

    /// Stage a full page image into the overlay.
    pub fn write_page(&mut self, number: u32, bytes: Vec<u8>) -> Result<()> {
        if bytes.len() != self.page_size {
            return Err(Error::Error("page image has wrong size".into()));
        }
        self.acquire_write_intent()?;
        self.overlay.insert(number, bytes);
        Ok(())
    }

    /// `sqlite3PagerTruncateImage`: cut the database file to its first
    /// `n_page` pages at commit (the staged pages past them are dropped).
    /// Used by `sqlite_dbpage`'s deferred truncation. Only the pager's size
    /// moves: the b-tree page count, and with it the in-header page count,
    /// stays as it was — as in SQLite, a truncation below the b-tree's size
    /// leaves a database that reads as corrupt.
    pub fn truncate_image(&mut self, n_page: u32) -> Result<()> {
        if n_page == 0 {
            return Ok(());
        }
        self.acquire_write_intent()?;
        let stale: Vec<u32> = self
            .overlay
            .keys()
            .copied()
            .filter(|&p| p > n_page)
            .collect();
        for p in stale {
            self.overlay.remove(&p);
        }
        self.image_trunc.set(Some(n_page));
        // The commit needs a staged page to run; page 1 joins it unchanged.
        if !self.overlay.contains_key(&1) {
            let page1 = self.read_page(1)?;
            self.overlay.insert(1, page1);
        }
        Ok(())
    }

    /// `sqlite_dbpage`'s page write: stage the raw image `bytes` as page
    /// `number`, which may lie past the end of the database (the file grows
    /// to it at commit; the b-tree page count does not move). A page-1 image
    /// brings its own header, but the commit still stamps the change counter
    /// from the file's (`pager_write_changecounter`).
    pub fn write_raw_page(&mut self, number: u32, bytes: Vec<u8>) -> Result<()> {
        if number == 1 {
            let mut h = DatabaseHeader::parse(&bytes)?;
            self.write_page(1, bytes)?;
            h.change_counter = self.header.change_counter;
            self.header = h;
            self.raw_page1.set(Some(self.page_count.get()));
        } else {
            self.write_page(number, bytes)?;
        }
        if let Some(t) = self.image_trunc.get()
            && number > t
        {
            // A write past the truncation point grows the pager again.
            self.image_trunc.set(Some(number));
        }
        Ok(())
    }

    /// Begin an explicit read transaction: acquire a **persistent** `Shared`
    /// (read) lock and hold it until [`end_read_txn`](Self::end_read_txn).
    ///
    /// The pager otherwise only touches `Shared` on the path to a write lock;
    /// pure reads are served without holding one. That is fine for autocommit
    /// reads, but an *open* read transaction (`BEGIN; SELECT …`) must keep the
    /// database's committed snapshot stable and — like SQLite — make itself
    /// visible to a concurrent writer, so the writer's commit-time upgrade to
    /// `Exclusive` BUSYs until this reader finishes. This method installs that
    /// persistent lock.
    ///
    /// - Idempotent: calling it again inside the same read transaction is a no-op.
    /// - If a *write* lock is already held (a read followed by a write in the same
    ///   transaction, or a write transaction that also reads), the existing
    ///   `Reserved`/`Exclusive` lock already excludes other writers, so this just
    ///   records that a read transaction is open without weakening the lock.
    /// - Multiple connections may hold the persistent `Shared` lock at once
    ///   (`Shared` is a counted lock); readers never block each other.
    ///
    /// Returns [`Error::Busy`] if a foreign writer already holds `Pending`/
    /// `Exclusive` on the file (a reader cannot start while a writer is draining
    /// readers, matching SQLite).
    ///
    /// Takes `&self`: the SQL read path (`SELECT`) runs through `&self`, and the
    /// C9a rule is to acquire the persistent lock lazily at the *first* read
    /// inside an explicit transaction. The lock state lives in `Cell`s and the
    /// `File::lock` trait method takes `&self`, so this needs no mutable borrow.
    pub fn begin_read_txn(&self) -> Result<()> {
        use crate::vfs::LockLevel;
        if self.held.get() < LockLevel::Shared {
            self.lock_shared_checked()?;
        }
        // In WAL mode, pin a stable snapshot for the whole read transaction and
        // register it with the shared index so a concurrent checkpoint cannot drop
        // the frames this reader still needs (`wal.c`'s per-reader mxFrame). Only
        // the *first* read inside the transaction pins it (idempotent thereafter).
        if let Some(w) = self.wal.get()
            && w.registered_mark.get().is_none()
        {
            let snap = w.index.with(|ix| {
                let s = ix.snapshot();
                ix.register_reader(s.mx_frame);
                w.purge.set(ix.purge_seq());
                s
            });
            w.snapshot.set(snap);
            self.epoch.set(self.epoch.get().wrapping_add(1));
            w.db_size.set(
                w.index
                    .with(|ix| ix.snapshot_db_size(snap.mx_frame))
                    .or_else(|| self.main_file_page_count())
                    .unwrap_or(self.disk_pages.get()),
            );
            w.registered_mark.set(Some(snap.mx_frame));
        }
        self.read_txn.set(true);
        Ok(())
    }

    /// End an explicit read transaction opened by
    /// [`begin_read_txn`](Self::begin_read_txn), releasing the persistent
    /// `Shared` lock so a waiting writer can now upgrade to `Exclusive`.
    ///
    /// Only the read-transaction bookkeeping and a *pure* `Shared` lock are
    /// dropped here. If the transaction turned into a write (the pager now holds
    /// `Reserved`/`Exclusive`), the lock is left to the write path's
    /// commit/rollback (`release_locks`) — ending the read side must not strand a
    /// half-committed writer. Idempotent when no read transaction is open.
    ///
    /// Takes `&self` (the lock state is interior-mutable) so the exec layer can
    /// release a read-only explicit transaction's lock on COMMIT/ROLLBACK without
    /// a mutable pager borrow.
    pub fn end_read_txn(&self) {
        use crate::vfs::LockLevel;
        self.read_txn.set(false);
        // Release this connection's pinned WAL reader mark so a checkpoint may now
        // reset the WAL. The next autocommit statement re-snapshots at the latest
        // commit.
        if let Some(w) = self.wal.get()
            && let Some(mark) = w.registered_mark.get()
        {
            w.index.with(|ix| ix.unregister_reader(mark));
            w.registered_mark.set(None);
        }
        if self.held.get() == LockLevel::Shared {
            let _ = self.file.unlock(LockLevel::Unlocked);
            self.held.set(LockLevel::Unlocked);
            // A foreign writer may now change the file: the next lock compares
            // the change counter with the one the clean read cache is stamped
            // with before trusting it (as in `release_locks`). (In WAL mode
            // the cache follows the read snapshot instead.)
            if self.wal.get().is_none() && self.shared_view.is_some() {
                self.clear_read_cache();
                self.read_cache_token.set(None);
            }
        }
    }

    /// Whether an explicit read transaction (persistent `Shared` lock) is open.
    /// Read-only accessor for tests and the exec layer's txn bookkeeping.
    pub fn in_read_txn(&self) -> bool {
        self.read_txn.get()
    }

    /// Take a **transient** `Shared` lock around a bare autocommit read (ROADMAP
    /// C9b-3), returning `true` if it was taken (so the caller knows to release it
    /// with [`end_autocommit_read`](Self::end_autocommit_read)).
    ///
    /// A bare autocommit `SELECT` otherwise reads without holding any lock, which is
    /// safe in-process (the cache + write locks coordinate) but lets a *foreign
    /// process* mid-commit be read torn: a cross-process writer writes the file
    /// under `EXCLUSIVE`, and without a `Shared` lock this reader never contends
    /// with it. Acquiring `Shared` makes the read wait for (or [`Error::Busy`]
    /// against) that foreign `PENDING`/`EXCLUSIVE` lock, exactly as an explicit read
    /// transaction does — but released immediately at statement end rather than
    /// pinned for a repeatable-read snapshot.
    ///
    /// A no-op (returns `false`) when a lock is already held — an explicit read/write
    /// transaction owns coordination — so it only ever fires for a true autocommit
    /// read. In-process this never adds contention: the OS lock is process-wide, so a
    /// sibling connection's write already holds it and `reconcile` is a no-op for a
    /// same-process `Shared` acquire; only a cross-process exclusive holder BUSYs.
    pub fn begin_autocommit_read(&self) -> Result<bool> {
        use crate::vfs::LockLevel;
        if self.read_txn.get() || self.transient_read.get() || self.held.get() >= LockLevel::Shared
        {
            return Ok(false);
        }
        self.lock_shared_checked()?;
        self.transient_read.set(true);
        Ok(true)
    }

    /// Take `SHARED` from no lock on the `&self` read path, then make sure no
    /// hot journal is waiting to be rolled back (`pagerSharedLock` →
    /// `hasHotJournal`). A hot journal means a writer died mid-commit and the
    /// database file may hold half its changes: it must not be read. Rolling it
    /// back needs the mutable write path (the next write transaction or open
    /// does it), so a reader drops its lock and reports [`Error::Busy`] — its
    /// busy handler then waits for that recovery instead of reading torn pages.
    fn lock_shared_checked(&self) -> Result<()> {
        use crate::vfs::LockLevel;
        if self.busy_timeout.get() > 0 {
            self.file.lock_wait(LockLevel::Shared)?;
        } else {
            self.file.lock(LockLevel::Shared)?;
        }
        self.held.set(LockLevel::Shared);
        let hot = match self.journal.as_deref() {
            // (A read-only connection reports a hot journal below.)
            Some(j) if !self.readonly => j
                .refresh_path()
                .and_then(|()| Self::journal_is_hot(self.file.as_ref(), j)),
            Some(j) => j.refresh_path().map(|()| false),
            None => Ok(false),
        };
        if !matches!(hot, Ok(false)) {
            let _ = self.file.unlock(LockLevel::Unlocked);
            self.held.set(LockLevel::Unlocked);
            hot?;
            return Err(Error::Busy);
        }
        if self.readonly
            && let Some(j) = self.journal.as_deref()
            && let Err(e) = Self::refuse_hot_journal(self.file.as_ref(), j)
        {
            let _ = self.file.unlock(LockLevel::Unlocked);
            self.held.set(LockLevel::Unlocked);
            return Err(e);
        }
        if let Err(e) = self.sync_wal_mode().and_then(|()| self.catch_up_wal()) {
            let _ = self.file.unlock(LockLevel::Unlocked);
            self.held.set(LockLevel::Unlocked);
            return Err(e);
        }
        Ok(())
    }

    /// Cross-process WAL coherence: bring the process-shared wal-index up to
    /// date with the on-disk `-wal` when another process may have changed it
    /// (the main file's [`foreign_epoch`](File::foreign_epoch) moved since the
    /// index was last reconciled). Called right after taking a lock from none,
    /// before anything is read — the stand-in for SQLite re-reading the `-shm`
    /// header at each transaction start (`walIndexReadHdr`).
    ///
    /// With at least `SHARED` held no other process is mid-write (a WAL-mode
    /// write transaction holds the exclusive lock throughout, see the std
    /// VFS), so the disk is stable while it is read. New committed frames
    /// past the index's end are appended (only the tail is read, so a log that
    /// grows by a few frames per transaction costs a few frames to follow); a
    /// log another process restarted (new salts) is re-read whole; a log it
    /// checkpointed away empties the index, and reads fall through to the
    /// main file.
    fn catch_up_wal(&self) -> Result<()> {
        let (Some(w), Some(f)) = (self.wal.get(), self.wal_file.as_deref()) else {
            return Ok(());
        };
        let Some(epoch) = self.file.foreign_epoch() else {
            return Ok(());
        };
        let ps = self.page_size;
        w.index.with(|ix| -> Result<()> {
            if ix.disk_epoch() == Some(epoch) {
                return Ok(());
            }
            // Another process may have deleted the `-wal` (leaving WAL mode,
            // or SQLite's last connection closing) and created a new one.
            f.refresh_path()?;
            let size = f.size()?;
            match read_wal_header(f, size, ps)? {
                None => {
                    if !ix.is_empty() {
                        let salt = ix.salt();
                        ix.reset(salt);
                        ix.note_foreign();
                    }
                    // No log on disk: another process may have committed
                    // frames and checkpointed them away (TRUNCATE, or its
                    // last close), or written in rollback mode, leaving no
                    // trace but the main file. Pages cached from it may be
                    // stale (SQLite would see a changed `-shm` header).
                    ix.purge();
                }
                Some(h) => {
                    let cont = ix.writer_state().filter(|&(off, _, salt, p)| {
                        salt == h.salt && p as usize == ps && off <= size
                    });
                    match cont {
                        Some((off, ck, _, _)) => {
                            for (pg, commit, data, next, ck) in
                                scan_wal_frames(f, size, off, ck, &h, ps)?
                            {
                                ix.append(pg, commit, h.salt, data, next, ck, ps as u32);
                                ix.note_foreign();
                            }
                        }
                        None => {
                            let frames =
                                scan_wal_frames(f, size, WAL_HDR_LEN as u64, h.cksum, &h, ps)?;
                            if !frames.is_empty() || ix.salt() != h.salt || !ix.is_empty() {
                                ix.note_foreign();
                            }
                            ix.reset_to(h.salt, h.ckpt_seq);
                            if let Some(&(_, _, _, off, ck)) = frames.last() {
                                let log = frames
                                    .into_iter()
                                    .map(|(p, c, d, _, _)| (p, c, d))
                                    .collect();
                                ix.seed(log, h.salt, off, ck, ps as u32, h.ckpt_seq, h.big_end);
                            }
                        }
                    }
                }
            }
            ix.set_disk_epoch(Some(epoch));
            Ok(())
        })
    }

    /// Whether `journal` is a hot rollback journal that
    /// [`recover`](Self::recover) would play back: non-empty, a valid header
    /// with at least one record, a non-empty database, and no live
    /// write-intent holder (whose transaction the journal would belong to) —
    /// in this process or, through its `RESERVED` byte, another one. Called
    /// with at least `SHARED` held, so no foreign process is mid-commit.
    fn journal_is_hot(file: &dyn File, journal: &dyn File) -> Result<bool> {
        Ok(Self::journal_would_play(file, journal)? && !file.check_reserved_lock()?)
    }

    /// [`journal_is_hot`](Self::journal_is_hot) without the live-writer check:
    /// whether [`recover`](Self::recover) would play `journal` back onto a
    /// non-empty `file`.
    fn journal_would_play(file: &dyn File, journal: &dyn File) -> Result<bool> {
        let jsize = journal.size()?;
        if jsize < JOURNAL_SECTOR {
            return Ok(false);
        }
        let mut hdr = [0u8; JOURNAL_HDR_FIELDS];
        journal.read_exact_at(&mut hdr, 0)?;
        if hdr[0..8] != JOURNAL_MAGIC || be32(&hdr, 8) == 0 {
            return Ok(false);
        }
        let sector = be32(&hdr, 20);
        let page_size = be32(&hdr, 24);
        if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() || sector == 0 {
            return Ok(false);
        }
        Ok(file.size()? > 0)
    }

    /// The write path's half of `hasHotJournal`: holding `SHARED`, roll a hot
    /// journal left by a crashed writer back before this transaction reads
    /// anything (escalating to `EXCLUSIVE` for the playback, then back down).
    fn recover_if_hot(&mut self) -> Result<()> {
        use crate::vfs::LockLevel;
        let Some(j) = self.journal.as_mut() else {
            return Ok(());
        };
        j.refresh_path()?;
        if j.size()? == 0 {
            return Ok(());
        }
        Self::recover_hot_journal_locked(self.file.as_mut(), j.as_mut())?;
        // Drop any escalation the playback took, back to this txn's SHARED.
        self.file.unlock(LockLevel::Shared)?;
        // Pages cached before the playback may hold the dead writer's changes.
        self.clear_read_cache();
        self.read_cache_token.set(None);
        Ok(())
    }

    /// Release the transient autocommit read lock taken by
    /// [`begin_autocommit_read`](Self::begin_autocommit_read). Idempotent; a no-op
    /// if no transient lock is held (e.g. the statement upgraded to a write, whose
    /// own commit/rollback path releases the lock instead). The clean read cache is
    /// left intact — the next statement's `revalidate_read_cache` drops it via the
    /// change-counter token if a foreign writer committed meanwhile.
    pub fn end_autocommit_read(&self) {
        use crate::vfs::LockLevel;
        if !self.transient_read.get() {
            return;
        }
        self.transient_read.set(false);
        // Only release if the statement did not escalate to a write lock (which the
        // write path owns and releases at commit/rollback).
        if self.held.get() == LockLevel::Shared {
            let _ = self.file.unlock(LockLevel::Unlocked);
            self.held.set(LockLevel::Unlocked);
        }
    }

    /// Take the write-intent (`RESERVED`) lock on the main file before staging
    /// changes, so a concurrent writer to the same file is rejected with
    /// [`Error::Busy`] rather than corrupting it. Idempotent within a transaction.
    /// Acquire the write intent (`RESERVED`, which excludes any foreign writer) and
    /// refresh a stale committed-state snapshot **now** — before a write statement
    /// navigates its b-tree.
    ///
    /// SQLite takes `RESERVED` at the start of a write statement
    /// (`sqlite3BtreeBeginTrans(WRITE)`), before reading any page on the write path.
    /// graphite otherwise acquires the write lock lazily at the first page *write*,
    /// so a write statement's b-tree navigation reads happen unlocked. A foreign
    /// process committing between that navigation and the first write would then be
    /// clobbered: the writer stages its change over the page images it read *before*
    /// the foreign commit, and re-writing them drops the foreign commit's rows and
    /// freelist/page-count updates — silent cross-process corruption (orphaned pages,
    /// index/table desync). Taking the lock up front makes the whole statement's
    /// navigation read fresh pages under the lock, with no window for a foreign
    /// commit. Idempotent within a transaction (a no-op once `RESERVED` is held).
    pub fn begin_write(&mut self) -> Result<()> {
        if self.readonly {
            // (`sqlite3BeginTransaction`: a read-only database's `BEGIN
            // IMMEDIATE` is a read transaction.)
            return self.begin_read_txn();
        }
        self.acquire_write_intent()
    }

    /// Open the database read-only (`SQLITE_OPEN_READONLY`): see
    /// [`is_readonly`](Self::is_readonly).
    pub fn set_readonly(&mut self, on: bool) {
        self.readonly = on;
    }

    /// Whether the database was opened read-only: its write transactions,
    /// checkpoints and close-time checkpoint fail with `attempt to write a
    /// readonly database` (`SQLITE_READONLY`).
    pub fn is_readonly(&self) -> bool {
        self.readonly
    }

    /// Whether this pager holds the write lock (a write transaction is
    /// open): nothing but this connection can change the database then.
    #[inline]
    pub(crate) fn holds_write_lock(&self) -> bool {
        self.held.get() >= crate::vfs::LockLevel::Reserved
    }

    /// `sqlite3PagerExclusiveLock`: at the start of a commit (`vdbeCommit`,
    /// before the commit hook runs), a rollback-journal pager holding the
    /// write lock upgrades to `EXCLUSIVE`, through the busy handler — even
    /// when the transaction changed nothing. A no-op in WAL mode and
    /// without a write transaction. On BUSY the transaction stays as it
    /// was (at most `PENDING` is kept, as in SQLite).
    pub fn exclusive_lock(&mut self) -> Result<()> {
        if self.wal.get().is_some() || !self.holds_write_lock() {
            return Ok(());
        }
        self.acquire_exclusive()
    }

    /// `BEGIN EXCLUSIVE`: like [`begin_write`](Self::begin_write), then — in
    /// rollback-journal mode — straight on to `EXCLUSIVE` (waiting for readers
    /// through the busy handler), as `sqlite3PagerBegin(exFlag)` does. In WAL
    /// mode the write lock alone is taken (readers never block a WAL writer).
    pub fn begin_write_exclusive(&mut self) -> Result<()> {
        if self.readonly {
            return self.begin_read_txn();
        }
        if self.wal.get().is_some() {
            self.acquire_write_intent()
        } else {
            self.acquire_exclusive()
        }
    }

    #[inline]
    fn acquire_write_intent(&mut self) -> Result<()> {
        if self.held.get() >= crate::vfs::LockLevel::Reserved {
            return Ok(());
        }
        self.acquire_write_intent_slow()
    }

    /// [`acquire_write_intent`](Self::acquire_write_intent) without the
    /// write lock held yet.
    #[inline(never)]
    fn acquire_write_intent_slow(&mut self) -> Result<()> {
        use crate::vfs::LockLevel;
        if self.readonly {
            return Err(Error::Error("attempt to write a readonly database".into()));
        }
        let entry = self.held.get();
        if entry == LockLevel::Unlocked {
            // No transaction open: `sqlite3BtreeBeginTrans` runs the busy
            // handler while the write lock is unavailable.
            let timeout = self.busy_timeout.get();
            crate::util::busy::retry(timeout, || self.write_intent_from_unlocked())?;
        } else {
            // Upgrading a read transaction's SHARED: never wait. The holder of the
            // conflicting lock may itself be waiting for this SHARED to go away
            // (the classic upgrade deadlock), so — like SQLite, which skips the
            // busy handler once a read transaction is open — report BUSY at once.
            self.file.lock(LockLevel::Reserved)?;
            self.held.set(LockLevel::Reserved);
            // `walBeginWriteTransaction`: in WAL mode, a read transaction
            // whose snapshot is no longer the newest commit cannot write
            // (its changes would be made to stale pages): SQLITE_BUSY_SNAPSHOT,
            // the read transaction going on.
            if let Err(e) = self.check_wal_snapshot_current() {
                let _ = self.file.unlock(LockLevel::Shared);
                self.held.set(LockLevel::Shared);
                return Err(e);
            }
        }
        // Entering a write transaction: a foreign connection over the same
        // VFS may have committed since the clean read cache was filled, so
        // it is kept only when the change counter on disk, read under this
        // lock, is still the one it was filled under (`pagerSharedLock`'s
        // `dbFileVers` check, which keeps SQLite's page cache across
        // transactions); otherwise pages are re-read from disk and re-cached
        // under the write lock. (In WAL mode the cache follows the read
        // snapshot instead: `sync_wal_cache`.)
        if self.wal.get().is_none() {
            let token = self.read_cache_token.get();
            if self.shared_view.is_some()
                || token.is_none()
                || self.unlocked_fill.get()
                || self.locked_change_counter() != token
            {
                self.clear_read_cache();
                self.read_cache_token.set(None);
            }
        }
        // …and, like SQLite's `pagerSharedLock` file-version check, the
        // header snapshot (freelist head/count, page count, …) this pager
        // parsed at open may predate that foreign commit. Writing with a
        // stale freelist head clobbers what is now a live b-tree page, so
        // re-derive the committed state before the first staged change.
        // (It may use the change counter read when SHARED was taken: that
        // lock has been held since, so no other connection committed.)
        let refreshed = self.refresh_foreign_state();
        // The header this transaction writes is not the one peeked at.
        self.header_peek.set(None);
        if let Err(e) = refreshed {
            if entry == LockLevel::Unlocked {
                self.release_locks();
            }
            return Err(e);
        }
        Ok(())
    }

    /// The write lock just taken over a pinned WAL read snapshot: fails with
    /// [`Error::BusySnapshot`] when another connection (of this process, or —
    /// read from the `-wal` — of another) has committed since the snapshot
    /// was taken.
    fn check_wal_snapshot_current(&self) -> Result<()> {
        let Some(w) = self.wal.get() else {
            return Ok(());
        };
        if w.registered_mark.get().is_none() {
            return Ok(());
        }
        self.catch_up_wal()?;
        let mine = w.snapshot.get();
        let latest = w.index.with(|ix| ix.snapshot());
        if latest.mx_frame != mine.mx_frame || latest.generation != mine.generation {
            return Err(Error::BusySnapshot);
        }
        Ok(())
    }

    /// One busy-handler attempt at `UNLOCKED → SHARED → RESERVED` (with the
    /// hot-journal check in between, as `pagerSharedLock` does). On failure
    /// every lock taken is released again, so a retry starts from scratch and
    /// a refused writer never keeps a SHARED lock that would block the
    /// current writer.
    ///
    /// With a busy handler, a refused attempt then waits — holding no lock,
    /// so the other writer's commit is not held up — for the write lock to
    /// come free ([`File::wait_for_lock`], which queues for it in the OS),
    /// and tries again at once when it does (a few times at most): polling
    /// for the instant between the transactions of a writer that commits
    /// back to back could miss every one.
    fn write_intent_from_unlocked(&mut self) -> Result<()> {
        let mut tries = 0;
        loop {
            match self.write_intent_attempt() {
                Err(Error::Busy) if self.busy_timeout.get() > 0 && tries < 4 => {
                    if !self.file.wait_for_lock(crate::vfs::LockLevel::Reserved) {
                        return Err(Error::Busy);
                    }
                    tries += 1;
                }
                r => return r,
            }
        }
    }

    /// One attempt of [`write_intent_from_unlocked`](Self::write_intent_from_unlocked).
    fn write_intent_attempt(&mut self) -> Result<()> {
        use crate::vfs::LockLevel;
        let waiting = self.busy_timeout.get() > 0;
        let r = (|| {
            // With a busy handler, SHARED is queued for in the OS (see
            // `File::lock_wait`) rather than polled for.
            if waiting {
                self.file.lock_wait(LockLevel::Shared)?;
            } else {
                self.file.lock(LockLevel::Shared)?;
            }
            self.held.set(LockLevel::Shared);
            self.recover_if_hot()?;
            self.sync_wal_mode()?;
            self.drop_left_wal();
            self.catch_up_wal()?;
            self.file.lock(LockLevel::Reserved)
        })();
        match r {
            Ok(()) => {
                self.held.set(LockLevel::Reserved);
                Ok(())
            }
            Err(e) => {
                // `held` may still read Unlocked if SHARED itself failed; the
                // handle-level unlock is idempotent either way.
                self.held.set(LockLevel::Shared);
                self.release_locks();
                Err(e)
            }
        }
    }

    /// Re-derive this pager's committed-state snapshot (the parsed header —
    /// freelist head/count, auto-vacuum flags, schema cookie — and the page
    /// count) from the database itself, when a **foreign** connection's commit
    /// has changed the file since the snapshot was taken.
    ///
    /// This is the graphite analog of SQLite's `pagerSharedLock` stale-file
    /// detection: SQLite compares the file-version bytes of page 1 on every
    /// transaction start and, on a change, drops its page cache and re-reads
    /// page 1, from which `lockBtree`/`allocateBtreePage`/`freePage2` then read
    /// the freelist head and page count fresh. graphite instead caches those
    /// fields in [`header`](Self::header) at open, so without this refresh a
    /// second connection writes with a **stale freelist head / page count** —
    /// `free_page` then appends leaf entries into what is now a live b-tree
    /// page (clobbering its cell-pointer array), and `allocate_page` hands out
    /// page numbers another connection's tree already owns.
    ///
    /// Called on the transition into a write transaction (`Reserved`), before
    /// the first staged change. No-op while staged state exists (mid
    /// transaction) or when this pager holds uncommitted header-only edits
    /// (`header != committed_header`, e.g. a pending `PRAGMA user_version`),
    /// which must not be clobbered.
    fn refresh_foreign_state(&mut self) -> Result<()> {
        self.drop_left_wal();
        if !self.overlay.is_empty() || self.header != self.committed_header {
            return Ok(());
        }
        if let Some(w) = self.wal.get() {
            // A pinned read transaction keeps its snapshot (matching the
            // pre-existing WAL upgrade semantics); refresh only unpinned.
            if w.registered_mark.get().is_some() {
                return Ok(());
            }
            // Adopt the newest committed WAL state, then re-read page 1
            // *through the WAL* so the parsed header matches it.
            let snap = w.adopt_latest();
            self.epoch.set(self.epoch.get().wrapping_add(1));
            let db = w
                .index
                .with(|ix| ix.snapshot_db_size(snap.mx_frame))
                .or_else(|| self.main_file_page_count())
                .unwrap_or(self.disk_pages.get());
            w.db_size.set(db);
            if let Some(mf) = self.main_file_page_count() {
                self.disk_pages.set(mf);
            }
            let p1 = self.read_page(1)?;
            let hdr = DatabaseHeader::parse(&p1)?;
            self.page_count.set(logical_page_count(&hdr, db));
            // A commit leaves page 1 alone unless it changed it, so compare the
            // whole header, not the change counter.
            if hdr != self.header {
                self.adopt_committed_header(hdr);
            }
        } else {
            let Some(current) = self.disk_change_counter() else {
                return Ok(());
            };
            if current == self.header.change_counter {
                return Ok(()); // no foreign commit since our snapshot
            }
            let mut head = [0u8; HEADER_LEN];
            self.file.read_exact_at(&mut head, 0)?;
            let hdr = DatabaseHeader::parse(&head)?;
            let pages = self.main_file_page_count().unwrap_or(self.disk_pages.get());
            self.disk_pages.set(pages);
            self.page_count.set(logical_page_count(&hdr, pages));
            self.adopt_committed_header(hdr);
        }
        Ok(())
    }

    /// Install `hdr` as both the live and the committed header snapshot, and
    /// re-stamp any savepoints opened before the first write of this
    /// transaction (their staged state is empty, so they represent exactly
    /// this committed state — a `ROLLBACK TO` must not resurrect the stale
    /// pre-refresh header).
    fn adopt_committed_header(&mut self, hdr: DatabaseHeader) {
        self.header = hdr.clone();
        self.committed_header = hdr;
        let pc = self.page_count.get();
        for sp in &mut self.savepoints {
            if sp.overlay_was_empty {
                sp.header = self.header.clone();
                sp.page_count = pc;
            }
        }
    }

    /// Upgrade to the `EXCLUSIVE` lock for the flush phase of a commit.
    fn acquire_exclusive(&mut self) -> Result<()> {
        use crate::vfs::LockLevel;
        self.acquire_write_intent()?;
        if self.held.get() < LockLevel::Exclusive {
            // PENDING first, so no new reader starts while this writer waits for
            // the current ones to drain; then EXCLUSIVE — both through the busy
            // handler (`pager_wait_on_lock`; `unixLock` takes PENDING inside
            // the EXCLUSIVE request, and a reader in another process may hold
            // the PENDING byte for the instant it takes SHARED). On BUSY the
            // transaction stays open at PENDING if it got that far, as in
            // SQLite: COMMIT may simply be retried.
            let timeout = self.busy_timeout.get();
            let (file, held) = (&self.file, &self.held);
            crate::util::busy::retry(timeout, || {
                if held.get() < LockLevel::Pending {
                    file.lock(LockLevel::Pending)?;
                    held.set(LockLevel::Pending);
                }
                file.lock(LockLevel::Exclusive)
            })?;
            self.held.set(LockLevel::Exclusive);
        }
        Ok(())
    }

    /// Set the busy timeout (milliseconds; `<= 0` disables the busy handler)
    /// used when this pager waits for a lock — see `PRAGMA busy_timeout`.
    pub fn set_busy_timeout(&self, ms: i64) {
        self.busy_timeout.set(ms);
    }

    /// Drop all locks at the end of a transaction — the persistent read
    /// (`Shared`) lock as well as any write (`Reserved`/`Exclusive`) lock.
    fn release_locks(&mut self) {
        use crate::vfs::LockLevel;
        self.has_content = None;
        self.read_txn.set(false);
        // Drop this connection's pinned WAL reader mark (if any) so a checkpoint
        // may now reset the WAL, and so the next autocommit statement re-snapshots
        // at the latest commit. Mirrors the unpin in `end_read_txn`.
        if let Some(w) = self.wal.get()
            && let Some(mark) = w.registered_mark.get()
        {
            w.index.with(|ix| ix.unregister_reader(mark));
            w.registered_mark.set(None);
        }
        if self.held.get() != LockLevel::Unlocked {
            let _ = self.file.unlock(LockLevel::Unlocked);
            self.held.set(LockLevel::Unlocked);
            // Once unlocked, a foreign writer may change the file: the clean
            // read cache stays stamped with the change counter it matches,
            // which the next lock compares with the file's before trusting it
            // (see `revalidate_read_cache` and `acquire_write_intent_slow`).
            // A shared cache's pages change without a commit: dropped. (In
            // WAL mode the cache follows the read snapshot instead.)
            if self.wal.get().is_none() && self.shared_view.is_some() {
                self.clear_read_cache();
                self.read_cache_token.set(None);
            }
        }
    }

    /// `sqlite3PagerMaxPageCount`: set `mxPgno` when `mx_page > 0`, and
    /// return it.
    pub fn set_max_page_count(&self, mx_page: u32) -> u32 {
        if mx_page > 0 {
            self.mx_pgno.set(mx_page);
        }
        self.mx_pgno.get()
    }

    /// Allocate a page, reusing one from the freelist if available, otherwise
    /// extending the file. The returned page is staged zeroed in the overlay.
    ///
    /// In auto-vacuum mode the file is interleaved with pointer-map pages; when
    /// extending the file we must never hand out a ptrmap page number. If the
    /// next page would be a ptrmap page (or the lock-byte page), we allocate and
    /// zero it in place and advance to the following page.
    pub fn allocate_page(&mut self) -> Result<u32> {
        self.allocate_page_near(0)
    }

    /// [`allocate_page`](Self::allocate_page) preferring a freelist leaf close
    /// to page `nearby` (SQLite's `allocateBtreePage` in `BTALLOC_ANY` mode:
    /// the first trunk's leaf with the smallest distance to `nearby`, or its
    /// first leaf when `nearby` is 0).
    pub fn allocate_page_near(&mut self, nearby: u32) -> Result<u32> {
        // Open the write transaction (and refresh a stale committed-state
        // snapshot) *before* consulting the freelist head or page count —
        // SQLite's allocateBtreePage likewise runs only inside an open write
        // transaction, over a freshly-read page 1.
        self.acquire_write_intent()?;
        cov!(self.header.freelist_count > 0 && self.header.freelist_trunk != 0);
        if self.header.freelist_count > 0 && self.header.freelist_trunk != 0 {
            return self.alloc_from_freelist(nearby);
        }
        let auto_vacuum = self.auto_vacuum_on();
        let usable = self.usable_size() as u32;
        loop {
            // getPageNormal: a page past `mxPgno` is SQLITE_FULL.
            if self.page_count.get() >= self.mx_pgno.get() {
                return Err(Error::Error("database or disk is full".into()));
            }
            self.page_count.set(self.page_count.get() + 1);
            let n = self.page_count.get();
            if auto_vacuum && self.is_reserved_layout_page(n, usable) {
                // Materialize the ptrmap (or lock-byte) page zeroed and keep
                // going; its contents are filled in by `rebuild_ptrmap` at commit.
                self.overlay.insert(n, vec![0u8; self.page_size]);
                continue;
            }
            self.overlay.insert(n, vec![0u8; self.page_size]);
            return Ok(n);
        }
    }

    /// Allocate a page for a new b-tree root. Outside auto-vacuum this is
    /// [`allocate_page`](Self::allocate_page). In auto-vacuum mode, like
    /// SQLite's `btreeCreateTable`, the root goes right after the current
    /// largest root (skipping ptrmap / lock-byte pages): the page there is
    /// taken off the freelist, or, if it is a live non-root page, its content
    /// moves to a freshly allocated page and the one reference to it is
    /// re-pointed. Roots therefore stay packed at the front of the file, which
    /// the commit-time truncator relies on (it never moves a root). The page
    /// map is rebuilt at commit, so it is not touched here.
    pub fn allocate_root_page(&mut self) -> Result<u32> {
        if !self.auto_vacuum_on() {
            // `btreeCreateTable`: `allocateBtreePage(.., nearby=1, ..)`.
            return self.allocate_page_near(1);
        }
        let fresh = self.allocate_page()?;
        let usable = self.usable_size() as u32;
        let mut target = self.header.largest_root_page.max(1) + 1;
        while self.is_reserved_layout_page(target, usable) {
            target += 1;
        }
        let root = if target >= fresh {
            fresh
        } else {
            let (want, max_root) = self.compute_want()?;
            match want.get(&target) {
                // Roots already reach past `target` (the header is stale): no
                // packed slot to claim.
                _ if max_root >= target => fresh,
                Some(&(PtrmapType::FreePage, _)) => {
                    if self.swap_free_page(target, fresh)? {
                        target
                    } else {
                        fresh
                    }
                }
                Some(&(
                    kind @ (PtrmapType::Btree | PtrmapType::Overflow1 | PtrmapType::Overflow2),
                    parent,
                )) => {
                    let contents = self.read_page(target)?;
                    self.write_page(fresh, contents)?;
                    self.fix_reference(kind, parent, target, fresh, usable)?;
                    target
                }
                // A page not reachable from the schema yet (e.g. part of a tree
                // created earlier in this statement): leave it alone.
                _ => fresh,
            }
        };
        self.write_page(root, vec![0u8; self.page_size])?;
        if root > self.header.largest_root_page {
            self.header.largest_root_page = root;
        }
        Ok(root)
    }

    /// Replace free page `target` on the freelist with `with` (a page the
    /// caller owns), so `target` can be used. Returns `false` if `target` was
    /// not found on the list.
    fn swap_free_page(&mut self, target: u32, with: u32) -> Result<bool> {
        let mut prev: Option<u32> = None;
        let mut trunk = self.header.freelist_trunk;
        let mut guard = self.header.freelist_count as u64 + 1;
        while trunk != 0 && guard > 0 {
            guard -= 1;
            let mut tbytes = self.read_page(trunk)?;
            if trunk == target {
                // The trunk itself moves to `with`; re-point whoever named it.
                self.write_page(with, tbytes)?;
                match prev {
                    None => self.header.freelist_trunk = with,
                    Some(p) => {
                        let mut pb = self.read_page(p)?;
                        put32(&mut pb, 0, with);
                        self.write_page(p, pb)?;
                    }
                }
                return Ok(true);
            }
            let n = be32(&tbytes, 4) as usize;
            for i in 0..n {
                let off = 8 + 4 * i;
                if off + 4 > tbytes.len() {
                    break;
                }
                if be32(&tbytes, off) == target {
                    put32(&mut tbytes, off, with);
                    self.write_page(trunk, tbytes)?;
                    return Ok(true);
                }
            }
            prev = Some(trunk);
            trunk = be32(&tbytes, 0);
        }
        Ok(false)
    }

    /// Whether the database is in any auto-vacuum mode (FULL or INCREMENTAL).
    fn auto_vacuum_on(&self) -> bool {
        self.header.largest_root_page != 0
    }

    /// Whether `pgno` is a structural page that must not be handed out as data:
    /// a pointer-map page, or the page that contains the lock byte (only when the
    /// page size makes that byte fall on a page other than page 1).
    fn is_reserved_layout_page(&self, pgno: u32, usable: u32) -> bool {
        if ptrmap::is_ptrmap_page(usable, pgno) {
            return true;
        }
        // The lock byte lives at fixed file offset 2^30. The page holding it is
        // skipped by the allocator. For page sizes ≤ 1 GiB on small databases
        // this never triggers, but we stay correct for large files.
        let lock_page = (PENDING_BYTE / self.page_size as u64) as u32 + 1;
        lock_page > 1 && pgno == lock_page
    }

    /// Pop a page off the freelist (file-format spec, "The Freelist"). The
    /// freelist is trunk pages, each holding a next-trunk pointer, a leaf count,
    /// and that many free-page numbers.
    fn alloc_from_freelist(&mut self, nearby: u32) -> Result<u32> {
        let trunk = self.header.freelist_trunk;
        let mut tbytes = self.read_page(trunk)?;
        if tbytes.len() < 8 {
            // Held by the b-tree being edited (its buffer taken from the
            // overlay): a page both in a tree and on the freelist.
            return Err(crate::fuzzcov::corrupt("freelist trunk in use".into()));
        }
        let leaf_count = be32(&tbytes, 4);
        cov!((leaf_count > 0) as u32 | ((nearby > 0) as u32) << 1);
        if leaf_count > 0 {
            let k = leaf_count as usize;
            if k > self.usable_size() / 4 - 2 {
                return Err(crate::fuzzcov::corrupt("freelist trunk leaf count".into()));
            }
            // The leaf closest to `nearby` (the first one without a hint);
            // the last leaf moves into its slot and the trunk stays.
            let mut closest = 0usize;
            if nearby > 0 {
                let dist =
                    |i: usize| (i64::from(be32(&tbytes, 8 + 4 * i)) - i64::from(nearby)).abs();
                let mut best = dist(0);
                for i in 1..k {
                    let d2 = dist(i);
                    if d2 < best {
                        closest = i;
                        best = d2;
                    }
                }
            }
            let leaf = be32(&tbytes, 8 + 4 * closest);
            if leaf < 2 || leaf > self.page_count.get() {
                return Err(crate::fuzzcov::corrupt("freelist leaf out of range".into()));
            }
            // `btreeGetUnusedPage`: a leaf still referenced elsewhere (a
            // b-tree page being edited) is corrupt.
            if self.overlay.get(&leaf).is_some_and(|b| b.is_empty()) {
                return Err(crate::fuzzcov::corrupt("freelist leaf in use".into()));
            }
            if closest < k - 1 {
                let last = be32(&tbytes, 8 + 4 * (k - 1));
                put32(&mut tbytes, 8 + 4 * closest, last);
            }
            put32(&mut tbytes, 4, leaf_count - 1);
            self.write_page(trunk, tbytes)?;
            self.header.freelist_count = self.header.freelist_count.wrapping_sub(1);
            // `btreeGetHasContent`: a leaf freed earlier in this transaction
            // keeps its bytes; any other comes back zeroed (PAGER_GET_NOCONTENT).
            let has_content = self
                .has_content
                .as_ref()
                .is_some_and(|(size, set)| leaf > *size || set.contains(&leaf));
            cov!(has_content);
            if has_content {
                if !self.overlay.contains_key(&leaf) {
                    let bytes = self.read_page(leaf)?;
                    self.overlay.insert(leaf, bytes);
                }
            } else {
                self.overlay.insert(leaf, vec![0u8; self.page_size]);
            }
            Ok(leaf)
        } else {
            // No leaves: consume the trunk page itself (content and all); its
            // successor heads the list.
            let next = be32(&tbytes, 0);
            self.header.freelist_trunk = next;
            self.header.freelist_count = self.header.freelist_count.wrapping_sub(1);
            self.overlay.insert(trunk, tbytes);
            Ok(trunk)
        }
    }

    /// The rollback-journal mode (`PRAGMA journal_mode`) as SQLite names it:
    /// `delete`, `persist`, `off`, `truncate` or `memory`.
    pub fn journal_mode_name(&self) -> &'static str {
        match self.journal_mode {
            JOURNAL_PERSIST => "persist",
            JOURNAL_OFF => "off",
            JOURNAL_TRUNCATE => "truncate",
            JOURNAL_MEMORY => "memory",
            _ => "delete",
        }
    }

    /// Set the rollback-journal mode from its name (case-insensitive);
    /// returns `false` (and changes nothing) for a name that is not one of
    /// the rollback-journal modes. Leaving DELETE mode keeps the (empty)
    /// journal file; entering it deletes a persisted one, as SQLite does.
    pub fn set_journal_mode_name(&mut self, name: &str) -> bool {
        let mode = match name.to_ascii_lowercase().as_str() {
            "delete" => JOURNAL_DELETE,
            "persist" => JOURNAL_PERSIST,
            "off" => JOURNAL_OFF,
            "truncate" => JOURNAL_TRUNCATE,
            "memory" => JOURNAL_MEMORY,
            _ => return false,
        };
        if mode == JOURNAL_DELETE
            && self.journal_mode != JOURNAL_DELETE
            && let Some(j) = self.journal.as_mut()
            && j.size().unwrap_or(0) > 0
        {
            // `sqlite3PagerSetJournalMode`: switching from PERSIST/TRUNCATE
            // to DELETE removes the leftover journal.
            let _ = j.delete_self();
        }
        self.journal_mode = mode;
        true
    }

    /// Set `PRAGMA secure_delete`: when `on`, the content of a freed page is
    /// zeroed before it joins the freelist.
    pub fn set_secure_delete(&self, on: bool) {
        self.secure_delete.set(on);
    }

    /// Return `page` to the freelist (appending it as a leaf of the first trunk
    /// if there is room, else making it a new trunk page).
    pub fn free_page(&mut self, page: u32) -> Result<()> {
        // Open the write transaction (and refresh a stale committed-state
        // snapshot) *before* reading the freelist head: appending a leaf entry
        // through a stale trunk pointer would clobber what a foreign commit
        // has since turned into a live b-tree page (SQLite's freePage2 runs
        // over a freshly-read page 1 for the same reason).
        self.acquire_write_intent()?;
        let trunk = self.header.freelist_trunk;
        // SQLite's freePage2 adds a leaf only while nLeaf < usableSize/4 - 8:
        // although the format tolerates usable/4 - 2 entries, newer SQLite
        // deliberately avoids the last six so files stay readable by pre-3.6.0
        // versions. Match it so graphite's freelist trunks fill like SQLite's.
        let max_leaves = (self.usable_size() / 4).saturating_sub(8) as u32;
        if trunk != 0 {
            let Some(leaf_count) = self.with_page(trunk, |t| (t.len() >= 8).then(|| be32(t, 4)))?
            else {
                return Err(crate::fuzzcov::corrupt("freelist trunk in use".into()));
            };
            cov!((leaf_count < max_leaves) as u32 | (self.secure_delete.get() as u32) << 1);
            if leaf_count < max_leaves {
                // Edit the trunk in place (no copy of the whole page).
                let idx = 8 + 4 * leaf_count as usize;
                let tbytes = self.page_mut(trunk)?;
                put32(tbytes, idx, page);
                put32(tbytes, 4, leaf_count + 1);
                // With secure_delete, overwrite the freed page's old content. As a
                // freelist *leaf* it carries no required bytes, so a zero page is
                // valid (integrity_check ignores freelist-leaf content).
                if self.secure_delete.get() {
                    self.write_page(page, vec![0u8; self.page_size])?;
                }
                self.header.freelist_count = self.header.freelist_count.wrapping_add(1); // put4byte(nFree+1)
                // `btreeSetHasContent`.
                let n_page = self.page_count.get();
                let (size, set) = self
                    .has_content
                    .get_or_insert_with(|| (n_page, alloc::collections::BTreeSet::new()));
                if page <= *size {
                    set.insert(page);
                }
                return Ok(());
            }
        }
        // Make `page` a new trunk pointing at the previous head. Like
        // SQLite's freePage2, only the first eight bytes are written; the rest
        // of the page keeps its old content (zeroed under secure_delete).
        let mut nb = if self.secure_delete.get() {
            vec![0u8; self.page_size]
        } else {
            self.read_page(page)?
        };
        cov!(trunk != 0);
        put32(&mut nb, 0, trunk); // next trunk
        put32(&mut nb, 4, 0); // leaf count
        self.write_page(page, nb)?;
        self.header.freelist_trunk = page;
        self.header.freelist_count = self.header.freelist_count.wrapping_add(1); // put4byte(nFree+1)
        Ok(())
    }

    /// Rebuild every pointer-map page from the current logical page contents.
    ///
    /// Only called in auto-vacuum mode, just before a commit flushes pages. It
    /// derives the (type, parent) of every tracked page by walking the b-tree
    /// forest (roots from `sqlite_schema`, plus page 1's own schema tree) and the
    /// freelist, then re-stages the affected ptrmap pages into the overlay so the
    /// flush writes them. This whole-map rebuild keeps the ptrmap correct across
    /// arbitrary structural changes (splits, merges, overflow chains, frees)
    /// without threading parent bookkeeping through every b-tree writer.
    ///
    /// It also stamps `largest_root_page` = max root page number, which
    /// `integrity_check` requires to match exactly.
    /// Derive the desired pointer-map entries `(type, parent)` for every tracked
    /// page from the current logical page contents, plus the largest root page
    /// number. Shared by [`rebuild_ptrmap`](Self::rebuild_ptrmap) and the
    /// FULL-mode commit-time relocator, which needs the same parent bookkeeping
    /// to fix references to moved pages.
    fn compute_want(&self) -> Result<(BTreeMap<u32, PtrmapEntry>, u32)> {
        let mut want: BTreeMap<u32, PtrmapEntry> = BTreeMap::new();
        // 1. Discover all b-tree roots: the schema tree (page 1) and every
        //    `rootpage` recorded in sqlite_schema. Roots get a RootPage entry
        //    (page 1 is never tracked). Then walk each tree for Btree/overflow.
        let mut roots: Vec<u32> = Vec::new();
        roots.push(1);
        let mut max_root = 1u32;
        for root in self.schema_roots()? {
            if root >= 2 {
                want.insert(root, (PtrmapType::RootPage, 0));
            }
            if root > max_root {
                max_root = root;
            }
            roots.push(root);
        }
        for root in roots {
            self.walk_btree_ptrmap(root, &mut want)?;
        }
        // 2. Freelist pages (trunk + leaves) are FreePage with parent 0.
        self.walk_freelist_ptrmap(&mut want)?;
        Ok((want, max_root))
    }

    fn rebuild_ptrmap(&mut self) -> Result<()> {
        let usable = self.usable_size() as u32;
        // Desired (type, parent) for every tracked page, plus the max root page.
        let (want, max_root) = self.compute_want()?;

        // Keep the header's largest_root_page in sync.
        self.header.largest_root_page = max_root;

        // Materialize the ptrmap pages: gather the entries that fall on each,
        //    and write them. Pages with no live entry keep their slot's previous
        //    bytes (integrity_check never reads an unreferenced slot).
        let mut by_map: BTreeMap<u32, Vec<(u32, PtrmapEntry)>> = BTreeMap::new();
        for (&pgno, &ent) in &want {
            // A b-tree or freelist that links to page 1 or to a pointer-map
            // page is corrupt (ptrmapPut: `key==0` / `offset<0`).
            if pgno < 2 || ptrmap::is_ptrmap_page(usable, pgno) {
                return Err(crate::fuzzcov::corrupt(
                    "database disk image is malformed".into(),
                ));
            }
            let map = ptrmap::ptrmap_pageno(usable, pgno);
            by_map.entry(map).or_default().push((pgno, ent));
        }
        for (map_pg, entries) in by_map {
            let mut page = if self.has_page(map_pg) {
                self.read_page(map_pg)?
            } else {
                vec![0u8; self.page_size]
            };
            for (pgno, (kind, parent)) in entries {
                let off = ptrmap::ptrmap_entry_offset(usable, pgno);
                let enc = ptrmap::encode_entry(kind, parent);
                page[off..off + ptrmap::ENTRY_SIZE].copy_from_slice(&enc);
            }
            self.overlay.insert(map_pg, page);
        }
        Ok(())
    }

    /// Run FULL-mode commit-time truncation, best-effort: only in FULL auto-vacuum
    /// mode, and any error rolls back to the pre-relocation staged state so the
    /// commit proceeds via the sound "leave freed pages in place" path. A
    /// sound-but-not-maximally-compact file is always acceptable; a corrupt one
    /// never is.
    fn maybe_autovacuum_truncate(&mut self) {
        if self.auto_vacuum() != AutoVacuum::Full {
            return;
        }
        let saved_overlay = self.overlay.clone();
        let saved_header = self.header.clone();
        let saved_count = self.page_count.get();
        // `limit == 0` ⇒ reclaim as much as possible (full compaction).
        if self.autovacuum_truncate(0).is_err() {
            let generation = self.overlay.generation();
            self.overlay = saved_overlay;
            self.overlay.bump_past(generation);
            self.header = saved_header;
            self.page_count.set(saved_count);
        }
    }

    /// `PRAGMA incremental_vacuum(n)`: reclaim up to `n` free pages off the end of
    /// the file for an `auto_vacuum=INCREMENTAL` database, returning the number of
    /// pages actually removed. When `n <= 0` it reclaims as many as possible (full
    /// compaction). The reclaimed pages are dropped from the staged image; a
    /// subsequent [`commit`](Self::commit) makes the smaller file durable.
    ///
    /// Outside INCREMENTAL mode this is a no-op that reclaims nothing, matching
    /// SQLite (which does nothing for `auto_vacuum` NONE/FULL). Like the FULL-mode
    /// commit-time truncation it reuses, it is best-effort: any internal relocation
    /// error rolls the staged state back to its pre-reclamation form, so the worst
    /// case is a sound-but-less-compact file, never a corrupt one.
    pub fn incremental_vacuum(&mut self, n: i64) -> Result<u32> {
        if self.auto_vacuum() != AutoVacuum::Incremental {
            return Ok(0);
        }
        // `n <= 0` ⇒ unbounded (`limit == 0`); otherwise cap the pages truncated.
        let limit = if n <= 0 {
            0
        } else {
            n.min(u32::MAX as i64) as u32
        };
        let before = self.page_count.get();
        cov!(limit == 0);
        let saved_overlay = self.overlay.clone();
        let saved_header = self.header.clone();
        let saved_count = self.page_count.get();
        if self.autovacuum_truncate(limit).is_err() {
            let generation = self.overlay.generation();
            self.overlay = saved_overlay;
            self.overlay.bump_past(generation);
            self.header = saved_header;
            self.page_count.set(saved_count);
            return Ok(0);
        }
        // Dropping only trailing free pages changes nothing but the header and
        // the page count; stage page 1 so the commit (which skips an empty
        // overlay) still persists them and truncates the file.
        if self.page_count.get() != before && self.overlay.is_empty() {
            let p1 = self.read_page(1)?;
            self.write_page(1, p1)?;
        }
        Ok(before - self.page_count.get())
    }

    /// FULL `auto_vacuum` commit-time truncation (SQLite's `autoVacuumCommit`).
    ///
    /// Relocates pages from the end of the file into lower-numbered free slots and
    /// shrinks `page_count`, so the file stays compact after deletes. Runs only in
    /// FULL mode, just before [`rebuild_ptrmap`](Self::rebuild_ptrmap) regenerates
    /// the pointer map and `largest_root_page` from the relocated structure.
    ///
    /// The relocation moves each trailing data page into the lowest free page,
    /// then fixes the single pointer that referenced it (a parent's child pointer,
    /// an overflow holder's link, or the previous overflow page's next-pointer),
    /// looked up from the freshly-derived `want` map. B-tree **root** pages are
    /// never relocated: their page number is cached in the executor's in-memory
    /// schema, which this layer must not invalidate. When the lowest movable page
    /// is a root (or no free slot remains, or a structural page blocks the way),
    /// the loop stops and leaves the remaining pages in place — still sound, just
    /// less compact. Freed pages that survive below the new size are rebuilt onto
    /// the freelist; everything above it is simply truncated away.
    ///
    /// Any error leaves the staged state untouched-enough that the caller can fall
    /// back to the in-place path; callers treat a relocation error as "skip
    /// truncation" rather than failing the commit.
    ///
    /// `limit` bounds how many pages are truncated off the end: `0` means
    /// unbounded (full compaction, the FULL-mode commit behavior), while a
    /// non-zero `limit` stops once that many trailing pages have been removed —
    /// the bound `PRAGMA incremental_vacuum(n)` relies on. The relocation,
    /// reference-fixing, freelist-rebuild and root/lock-byte safety rules are
    /// identical in both cases.
    fn autovacuum_truncate(&mut self, limit: u32) -> Result<()> {
        let usable = self.usable_size() as u32;
        let (want, _max_root) = self.compute_want()?;

        // The set of currently-free data pages (freelist trunk + leaves). We empty
        // the freelist and rebuild it at the end from whatever stays free below the
        // truncation point.
        let mut free: alloc::collections::BTreeSet<u32> = alloc::collections::BTreeSet::new();
        {
            let mut probe: BTreeMap<u32, PtrmapEntry> = BTreeMap::new();
            self.walk_freelist_ptrmap(&mut probe)?;
            for (pg, (kind, _)) in probe {
                if kind == PtrmapType::FreePage {
                    free.insert(pg);
                }
            }
        }
        if free.is_empty() {
            return Ok(()); // nothing to reclaim
        }
        // Detach the existing freelist; we rebuild it from `free` at the end.
        self.header.freelist_trunk = 0;
        self.header.freelist_count = 0;

        // Translation from a moved page's old number to its new (lower) number,
        // so a later fixup that names a since-relocated parent/holder/prev follows
        // it to where its bytes now live.
        let mut moved: BTreeMap<u32, u32> = BTreeMap::new();
        let resolve = |moved: &BTreeMap<u32, u32>, p: u32| -> u32 { *moved.get(&p).unwrap_or(&p) };

        let lock_page = (PENDING_BYTE / self.page_size as u64) as u32 + 1;
        let is_lock = |p: u32| lock_page > 1 && p == lock_page;

        let start = self.page_count.get();
        let mut last = self.page_count.get();
        while last > 1 {
            // Stop once `limit` trailing pages have been truncated (0 = unbounded).
            // Counting pages removed from the *end* of the file, not relocations,
            // matches `PRAGMA incremental_vacuum(n)`: each pass shrinks the file by
            // one page, whether that tail page was free/structural (dropped) or a
            // live page displaced by relocating it into a lower free slot.
            if limit != 0 && start - last >= limit {
                break;
            }
            // Trailing structural / free pages can be dropped without moving.
            if ptrmap::is_ptrmap_page(usable, last) {
                // A ptrmap page at the very end tracks only now-gone pages.
                self.overlay.remove(&last);
                last -= 1;
                continue;
            }
            if is_lock(last) {
                break; // never relocate across the lock-byte page
            }
            if free.remove(&last) {
                // A free page at the tail: just drop it.
                self.overlay.remove(&last);
                last -= 1;
                continue;
            }
            // `last` is a live data page. Find the lowest free slot below it that
            // is itself usable (not a ptrmap/lock page).
            let dest = free
                .iter()
                .copied()
                .find(|&f| f < last && !ptrmap::is_ptrmap_page(usable, f) && !is_lock(f));
            let Some(dest) = dest else {
                break; // no free slot below: cannot compact further
            };

            let (kind, parent) = match want.get(&last) {
                Some(&e) => e,
                // A live page with no ptrmap entry would be a bug; bail to the
                // safe in-place path rather than risk corruption.
                None => {
                    return Err(crate::fuzzcov::corrupt(
                        "relocate: page not in ptrmap".into(),
                    ));
                }
            };
            if kind == PtrmapType::RootPage {
                break; // do not relocate roots (in-memory schema caches them)
            }

            // Move the page contents into `dest`.
            let contents = self.read_page(last)?;
            self.overlay.insert(dest, contents);
            self.overlay.remove(&last);
            free.remove(&dest);
            moved.insert(last, dest);

            // Fix the one reference that pointed at `last`.
            self.fix_reference(kind, resolve(&moved, parent), last, dest, usable)?;

            last -= 1;
        }

        // Rebuild the freelist from the pages that remain free at or below the new
        // size; free pages above it were truncated away.
        let survivors: Vec<u32> = free.iter().copied().filter(|&pg| pg <= last).collect();
        for pg in survivors {
            self.free_page(pg)?;
        }

        // Apply the new page count and drop any overlay pages past the end.
        self.page_count.set(last);
        let stale: Vec<u32> = self.overlay.keys().copied().filter(|&p| p > last).collect();
        for p in stale {
            self.overlay.remove(&p);
        }
        Ok(())
    }

    /// Rewrite the single on-page pointer that referenced page `old` so it points
    /// at `new`, given the moved page's ptrmap `kind` and its (already
    /// move-resolved) `holder` page. Used by [`autovacuum_truncate`].
    fn fix_reference(
        &mut self,
        kind: PtrmapType,
        holder: u32,
        old: u32,
        new: u32,
        usable: u32,
    ) -> Result<()> {
        cov!(kind as u8);
        match kind {
            PtrmapType::Btree => {
                // `holder` is the parent b-tree page; find the child pointer == old.
                let mut bytes = self.read_page(holder)?;
                let bt = BtreePage::parse(Page::from_bytes(holder, bytes.clone()))?;
                let mut fixed = false;
                for i in 0..=bt.num_cells() {
                    if bt.child_pointer(i)? == old {
                        let off = bt.child_pointer_offset(i)?;
                        bytes[off..off + 4].copy_from_slice(&new.to_be_bytes());
                        fixed = true;
                        break;
                    }
                }
                if !fixed {
                    return Err(crate::fuzzcov::corrupt(
                        "relocate: child pointer not found".into(),
                    ));
                }
                self.overlay.insert(holder, bytes);
            }
            PtrmapType::Overflow1 => {
                // `holder` is a b-tree page; one of its cells owns the chain whose
                // first page is `old`. Rewrite that cell's first-overflow pointer.
                let mut bytes = self.read_page(holder)?;
                let bt = BtreePage::parse(Page::from_bytes(holder, bytes.clone()))?;
                let mut fixed = false;
                for i in 0..bt.num_cells() {
                    if let Some(off) = bt.cell_overflow_offset(i, usable as usize)?
                        && u32::from_be_bytes([
                            bytes[off],
                            bytes[off + 1],
                            bytes[off + 2],
                            bytes[off + 3],
                        ]) == old
                    {
                        bytes[off..off + 4].copy_from_slice(&new.to_be_bytes());
                        fixed = true;
                        break;
                    }
                }
                if !fixed {
                    return Err(crate::fuzzcov::corrupt(
                        "relocate: overflow holder not found".into(),
                    ));
                }
                self.overlay.insert(holder, bytes);
            }
            PtrmapType::Overflow2 => {
                // `holder` is the previous overflow page; its first 4 bytes are the
                // next-pointer that named `old`.
                let mut bytes = self.read_page(holder)?;
                if u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) != old {
                    return Err(crate::fuzzcov::corrupt(
                        "relocate: overflow link mismatch".into(),
                    ));
                }
                bytes[0..4].copy_from_slice(&new.to_be_bytes());
                self.overlay.insert(holder, bytes);
            }
            PtrmapType::RootPage | PtrmapType::FreePage => {
                return Err(crate::fuzzcov::corrupt(
                    "relocate: unexpected page kind".into(),
                ));
            }
        }
        Ok(())
    }

    /// Whether page `n` currently exists (in the overlay, WAL, or on disk).
    fn has_page(&self, n: u32) -> bool {
        if self.overlay.contains_key(&n) {
            return true;
        }
        if let Some(w) = self.wal.get()
            && w.index
                .with(|ix| ix.find_frame_no(n, w.snapshot.get().mx_frame))
                .is_some()
        {
            return true;
        }
        n >= 1 && n <= self.disk_pages.get()
    }

    /// Read the `rootpage` of every object in `sqlite_schema` (the table b-tree
    /// rooted at page 1), returning `(rootpage, _)` pairs. Rows with a null/zero
    /// root (views, triggers) are skipped.
    fn schema_roots(&self) -> Result<Vec<u32>> {
        let enc = self.header.text_encoding;
        let mut out = Vec::new();
        let mut stack = alloc::vec![1u32];
        while let Some(pg) = stack.pop() {
            let bt = BtreePage::parse(Page::from_bytes(pg, self.read_page(pg)?))?;
            match bt.page_type() {
                PageType::LeafTable => {
                    let usable = self.usable_size();
                    for i in 0..bt.num_cells() {
                        let cell = bt.table_leaf_cell(i, usable)?;
                        let full =
                            crate::btree::cursor::read_payload(self, bt.data(), &cell.payload)?;
                        let cols = crate::format::record::decode_record(&full, enc)?;
                        // sqlite_schema column 3 is `rootpage`.
                        if let Some(crate::value::Value::Integer(r)) = cols.get(3)
                            && *r > 0
                        {
                            out.push(*r as u32);
                        }
                    }
                }
                PageType::InteriorTable => {
                    for i in 0..bt.num_cells() {
                        stack.push(bt.child_pointer(i)?);
                    }
                    stack.push(bt.right_pointer());
                }
                _ => {
                    return Err(crate::fuzzcov::corrupt(
                        "sqlite_schema is not a table b-tree".into(),
                    ));
                }
            }
        }
        Ok(out)
    }

    /// Walk the b-tree rooted at `root`, recording the ptrmap entry of every
    /// non-root page below it: child pages get `Btree(parent)`, and each cell's
    /// overflow chain gets `Overflow1(holding page)` then `Overflow2(prev)`.
    fn walk_btree_ptrmap(&self, root: u32, want: &mut BTreeMap<u32, PtrmapEntry>) -> Result<()> {
        let usable = self.usable_size();
        // Iterative DFS over (page, is_root) so we don't record the root as Btree.
        let mut stack = alloc::vec![root];
        while let Some(pg) = stack.pop() {
            let bt = BtreePage::parse(Page::from_bytes(pg, self.read_page(pg)?))?;
            match bt.page_type() {
                PageType::LeafTable => {
                    for i in 0..bt.num_cells() {
                        let ov = bt.table_leaf_cell(i, usable)?.payload.overflow;
                        self.record_overflow_chain(ov, pg, want)?;
                    }
                }
                PageType::LeafIndex => {
                    for i in 0..bt.num_cells() {
                        let ov = bt.index_cell(i, usable)?.payload.overflow;
                        self.record_overflow_chain(ov, pg, want)?;
                    }
                }
                PageType::InteriorTable => {
                    for i in 0..bt.num_cells() {
                        let child = bt.child_pointer(i)?;
                        want_once(want, child, (PtrmapType::Btree, pg))?;
                        stack.push(child);
                    }
                    let r = bt.right_pointer();
                    want_once(want, r, (PtrmapType::Btree, pg))?;
                    stack.push(r);
                }
                PageType::InteriorIndex => {
                    for i in 0..bt.num_cells() {
                        let ov = bt.index_cell(i, usable)?.payload.overflow;
                        self.record_overflow_chain(ov, pg, want)?;
                        let child = bt.child_pointer(i)?;
                        want_once(want, child, (PtrmapType::Btree, pg))?;
                        stack.push(child);
                    }
                    let r = bt.right_pointer();
                    want_once(want, r, (PtrmapType::Btree, pg))?;
                    stack.push(r);
                }
            }
        }
        Ok(())
    }

    /// Record the ptrmap entries for an overflow chain whose owning cell lives on
    /// `holder`: first page `Overflow1(holder)`, the rest `Overflow2(prev)`.
    fn record_overflow_chain(
        &self,
        first: u32,
        holder: u32,
        want: &mut BTreeMap<u32, PtrmapEntry>,
    ) -> Result<()> {
        if first == 0 {
            return Ok(());
        }
        want_once(want, first, (PtrmapType::Overflow1, holder))?;
        let mut prev = first;
        let mut cur = {
            let pg = self.read_page(first)?;
            u32::from_be_bytes([pg[0], pg[1], pg[2], pg[3]])
        };
        while cur != 0 {
            want_once(want, cur, (PtrmapType::Overflow2, prev))?;
            let pg = self.read_page(cur)?;
            prev = cur;
            cur = u32::from_be_bytes([pg[0], pg[1], pg[2], pg[3]]);
        }
        Ok(())
    }

    /// Record `FreePage(0)` for every page on the freelist (trunk pages and the
    /// leaf pages they list).
    fn walk_freelist_ptrmap(&self, want: &mut BTreeMap<u32, PtrmapEntry>) -> Result<()> {
        let mut trunk = self.header.freelist_trunk;
        let mut guard = 0u32;
        let cap = self.header.freelist_count.saturating_add(8);
        while trunk != 0 {
            guard += 1;
            if guard > cap {
                return Err(crate::fuzzcov::corrupt("freelist trunk cycle".into()));
            }
            want_once(want, trunk, (PtrmapType::FreePage, 0))?;
            let tb = self.read_page(trunk)?;
            let next = u32::from_be_bytes([tb[0], tb[1], tb[2], tb[3]]);
            let leaf_count = u32::from_be_bytes([tb[4], tb[5], tb[6], tb[7]]);
            if leaf_count as usize > self.usable_size() / 4 - 2 {
                return Err(corrupt_ptrmap());
            }
            for i in 0..leaf_count as usize {
                let idx = 8 + 4 * i;
                let leaf = u32::from_be_bytes([tb[idx], tb[idx + 1], tb[idx + 2], tb[idx + 3]]);
                want_once(want, leaf, (PtrmapType::FreePage, 0))?;
            }
            trunk = next;
        }
        Ok(())
    }

    /// Discard all staged changes (ROLLBACK).
    pub fn rollback(&mut self) {
        cov!(self.wal.get().is_some());
        // A discarded page 1 is read back from the log or the file, which
        // refreshes SQLite's `dbFileVers` (`pagerUndoCallback`).
        if let Some(w) = self.wal.get()
            && (self.overlay.contains_key(&1) || self.header != self.committed_header)
        {
            w.file_vers.set(None);
        }
        self.overlay.reset();
        // `header` was mutated in place during the transaction (freelist
        // trunk/count, `largest_root_page`, `user_version`, …); restore it to the
        // last committed state. Skipping this leaves a stale freelist pointer that
        // sends the next allocation reading a page that only existed in the
        // discarded, grown file (a spurious "page N out of range").
        self.header = self.committed_header.clone();
        // The durable page count is the last WAL commit's in WAL mode, else the
        // main file's.
        self.page_count.set(logical_page_count(
            &self.committed_header,
            match self.wal.get() {
                Some(w) => w.db_size.get(),
                None => self.disk_pages.get(),
            },
        ));
        self.image_trunc.set(None);
        self.raw_page1.set(None);
        self.savepoints.clear();
        self.release_locks();
    }

    /// Open a savepoint, snapshotting the current staged state.
    pub fn savepoint(&mut self, name: &str) {
        self.push_savepoint(alloc::borrow::Cow::Owned(String::from(name)));
    }

    /// [`savepoint`](Self::savepoint) with a static name (no allocation; the
    /// per-statement savepoint is opened for every DML statement).
    pub fn savepoint_static(&mut self, name: &'static str) {
        self.push_savepoint(alloc::borrow::Cow::Borrowed(name));
    }

    fn push_savepoint(&mut self, name: alloc::borrow::Cow<'static, str>) {
        self.overlay.push_savepoint();
        self.savepoints.push(Savepoint {
            name,
            overlay_was_empty: self.overlay.is_empty(),
            header: self.header.clone(),
            page_count: self.page_count.get(),
        });
    }

    /// A counter that changes whenever a page is staged, edited, or dropped:
    /// two equal readings mean nothing was written in between (used to tell
    /// whether a statement run without a statement savepoint changed anything
    /// before it failed).
    pub fn write_generation(&self) -> u64 {
        self.overlay.generation()
    }

    /// The names of the open savepoints, outermost first.
    pub fn savepoint_names(&self) -> impl Iterator<Item = &str> {
        self.savepoints.iter().map(|s| &*s.name)
    }

    /// Number of open savepoints.
    pub fn savepoint_depth(&self) -> usize {
        self.savepoints.len()
    }

    /// The stack position of the innermost savepoint named `name` (0 is the
    /// outermost), as `RELEASE name` / `ROLLBACK TO name` find it.
    pub fn savepoint_position(&self, name: &str) -> Option<usize> {
        self.savepoints
            .iter()
            .rposition(|s| s.name.eq_ignore_ascii_case(name))
    }

    /// `RELEASE name`: drop the named savepoint and any nested inside it, keeping
    /// the staged changes. Errors if there is no such savepoint.
    pub fn release_savepoint(&mut self, name: &str) -> Result<()> {
        match self
            .savepoints
            .iter()
            .rposition(|s| s.name.eq_ignore_ascii_case(name))
        {
            Some(idx) => {
                self.savepoints.truncate(idx);
                self.overlay.release(idx);
                Ok(())
            }
            None => Err(Error::Error(format!("no such savepoint: {name}"))),
        }
    }

    /// `ROLLBACK TO name`: restore the staged state to the named savepoint and
    /// discard any nested inside it, but keep the savepoint open.
    pub fn rollback_to_savepoint(&mut self, name: &str) -> Result<()> {
        match self
            .savepoints
            .iter()
            .rposition(|s| s.name.eq_ignore_ascii_case(name))
        {
            Some(idx) => {
                cov!(idx.min(3));
                self.overlay.rollback_to(idx);
                let snap = &self.savepoints[idx];
                self.header = snap.header.clone();
                self.page_count.set(snap.page_count);
                self.savepoints.truncate(idx + 1);
                Ok(())
            }
            None => Err(Error::Error(format!("no such savepoint: {name}"))),
        }
    }

    /// Atomically flush all staged changes to the database file.
    pub fn commit(&mut self) -> Result<()> {
        if self.overlay.is_empty() {
            // A read-only transaction still ends its savepoints.
            self.savepoints.clear();
            self.release_locks();
            return Ok(());
        }
        // In WAL mode, append the dirty pages as WAL frames instead.
        cov!(self.wal.get().is_some());
        if self.wal.get().is_some() {
            return self.commit_wal();
        }
        // Take the EXCLUSIVE lock for the flush (no other writer or reader).
        self.acquire_exclusive()?;
        // In auto-vacuum mode, first relocate-and-truncate (FULL only), then bring
        // the pointer-map pages up to date before flushing.
        if self.auto_vacuum_on() {
            self.maybe_autovacuum_truncate();
            self.rebuild_ptrmap()?;
        }
        // The file is about to change: until the commit is complete the
        // clean read cache is not known to match it.
        self.read_cache_token.set(None);
        // Refresh header bookkeeping and re-stamp page 1.
        self.header.change_counter = self.header.change_counter.wrapping_add(1);
        if self.raw_page1.take() != Some(self.page_count.get()) {
            self.header.size_in_pages = self.page_count.get();
        }
        self.header.version_valid_for = self.header.change_counter;
        self.header.sqlite_version_number = SQLITE_VERSION_NUMBER;
        self.restamp_page1()?;

        // 1. Journal the originals of pages that already exist on disk
        //    (MEMORY/OFF keep no journal file: ROLLBACK uses the overlay).
        let journaled = self.journal.is_some()
            && self.journal_mode != JOURNAL_OFF
            && self.journal_mode != JOURNAL_MEMORY;
        if journaled {
            self.write_journal()?;
        }

        // 2. Write all dirty pages, then make sure the file is exactly sized:
        //    like `sqlite3PagerCommitPhaseOne`, truncate only a shrinking file
        //    (or extend one whose last page was not written).
        //    The pager's size (`dbSize`) is the file's, grown by the pages
        //    written past its end and by b-tree growth, cut by a b-tree shrink
        //    (vacuum) or by `sqlite_dbpage`'s truncation; the b-tree's page
        //    count may sit below it.
        let page_size = self.page_size as u64;
        let mut top = 0u32;
        for (n, bytes) in self.overlay.iter() {
            self.file.write_all_at(bytes, (*n as u64 - 1) * page_size)?;
            top = top.max(*n);
        }
        let (count, disk) = (self.page_count.get(), self.disk_pages.get());
        let committed = logical_page_count(&self.committed_header, disk);
        let mut pager_size = if count < committed {
            count
        } else {
            disk.max(count).max(top)
        };
        if let Some(t) = self.image_trunc.take() {
            pager_size = pager_size.min(t);
        }
        if pager_size != disk.max(top) {
            let want = pager_size as u64 * page_size;
            if self.file.size()? != want {
                self.file.truncate(want)?;
            }
        }
        self.file.sync()?;

        // 3. Finalize the journal — the commit is now durable
        //    (`pager_end_transaction`).
        if journaled {
            self.finalize_journal()?;
        }

        self.disk_pages.set(pager_size);
        // The next transaction's b-tree reads its page count from the header
        // (`lockBtree`).
        self.page_count
            .set(logical_page_count(&self.header, pager_size));
        // The header just became durable: it is now the committed state a later
        // ROLLBACK must restore to.
        self.committed_header = self.header.clone();
        // The pages written are now the file's: like SQLite's page cache,
        // whose dirty pages become clean ones at commit, the clean read cache
        // takes them and stays current, stamped with the change counter just
        // written (the next transaction keeps it unless another connection
        // commits meanwhile). A file that shrank drops it instead.
        let retain = self.shared_view.is_none() && pager_size >= disk;
        if retain {
            let mut cache = self.read_cache.borrow_mut();
            for (n, bytes) in self.overlay.iter() {
                if *n <= pager_size {
                    cache.insert(*n, Rc::clone(bytes));
                }
            }
        }
        self.overlay.reset();
        if !retain {
            self.clear_read_cache();
        }
        if self.shared_view.is_none() {
            // Either way the cache now matches the file just committed.
            self.read_cache_token.set(Some(self.header.change_counter));
        }
        self.savepoints.clear();
        self.release_locks();
        Ok(())
    }

    /// Whether the database is in WAL mode.
    pub fn wal_mode(&self) -> bool {
        self.wal.get().is_some()
    }

    /// The auto-vacuum mode recorded in the file header.
    ///
    /// Derived from `largest_root_page` (non-zero ⇒ auto-vacuum on) and
    /// `incremental_vacuum` (non-zero ⇒ INCREMENTAL), matching how SQLite
    /// reports `PRAGMA auto_vacuum`.
    pub fn auto_vacuum(&self) -> AutoVacuum {
        if self.header.largest_root_page == 0 {
            AutoVacuum::None
        } else if self.header.incremental_vacuum != 0 {
            AutoVacuum::Incremental
        } else {
            AutoVacuum::Full
        }
    }

    /// Switch an *empty* database (page 1 only, no user tables) into the given
    /// auto-vacuum `mode` by stamping the header fields, mirroring how SQLite
    /// honours `PRAGMA auto_vacuum=FULL|INCREMENTAL` only before any table is
    /// created. Returns `Ok(true)` if the mode was applied, `Ok(false)` if the
    /// database already contains data (in which case SQLite makes the pragma a
    /// no-op until the next `VACUUM`, which we mirror).
    pub fn set_auto_vacuum_if_empty(&mut self, mode: AutoVacuum) -> Result<bool> {
        // "Empty" means a single page whose schema b-tree has no rows.
        if self.page_count.get() != 1 {
            return Ok(false);
        }
        let p1 = self.read_page(1)?;
        let bt = BtreePage::parse(Page::from_bytes(1, p1))?;
        let non_empty = match bt.page_type() {
            PageType::LeafTable => bt.num_cells() != 0,
            _ => true,
        };
        if non_empty {
            return Ok(false);
        }
        let (largest_root_page, incremental_vacuum) = match mode {
            AutoVacuum::None => (0, 0),
            AutoVacuum::Full => (1, 0),
            AutoVacuum::Incremental => (1, 1),
        };
        let h = self.header_mut();
        h.largest_root_page = largest_root_page;
        h.incremental_vacuum = incremental_vacuum;
        Ok(true)
    }

    /// Whether the database is still as [`create`](Self::create) left it —
    /// in SQLite's terms the file is still empty, so its page size and text
    /// encoding are not fixed: this pager created it, it is a single empty
    /// `sqlite_schema` page with no schema change, user/application id,
    /// free page or pending write, and it is not in WAL mode.
    pub fn is_pristine(&self) -> bool {
        if !self.created_fresh
            || self.page_count.get() != 1
            || self.wal.get().is_some()
            || self.header.read_version == 2
            || self.header.schema_cookie != 0
            || self.header.user_version != 0
            || self.header.application_id != 0
            || self.header.freelist_count != 0
            || self.overlay.keys().any(|&k| k != 1)
        {
            return false;
        }
        let Ok(p1) = self.read_page(1) else {
            return false;
        };
        BtreePage::parse(Page::from_bytes(1, p1))
            .is_ok_and(|bt| bt.page_type() == PageType::LeafTable && bt.num_cells() == 0)
    }

    /// Rewrite a [pristine](Self::is_pristine) database's page 1 with a new
    /// `page_size` and/or text `encoding` (`sqlite3BtreeSetPageSize` and
    /// `ENC(db)` before the first write). Returns `Ok(false)` (nothing
    /// changed) when the database is no longer pristine or `page_size` is not
    /// a valid page size (SQLite ignores those).
    pub fn reshape_if_pristine(
        &mut self,
        page_size: Option<u32>,
        encoding: Option<TextEncoding>,
    ) -> Result<bool> {
        if !self.is_pristine() {
            return Ok(false);
        }
        let mut header = self.header.clone();
        if let Some(ps) = page_size {
            if !(512..=65536).contains(&ps) || !ps.is_power_of_two() {
                return Ok(false);
            }
            header.page_size = ps;
        }
        if let Some(enc) = encoding {
            header.text_encoding = enc;
        }
        if header == self.header {
            return Ok(true);
        }
        let ps = header.page_size;
        let mut page1 = vec![0u8; ps as usize];
        header.write_to(&mut page1)?;
        write_empty_leaf_header(&mut page1, HEADER_LEN, ps);
        self.replace_image_with_page_size(vec![page1], ps as usize)?;
        Ok(true)
    }

    /// Switch the database into WAL mode (`PRAGMA journal_mode = WAL`). Stamps the
    /// file header's read/write version = 2 via a normal journaled commit, then
    /// initializes empty WAL state. A no-op if already in WAL mode or if no
    /// `-wal` file was supplied (e.g. a bare in-memory database).
    ///
    /// The whole switch runs under the write lock — taken before anything is
    /// looked at, so a switch another process made meanwhile is followed
    /// rather than redone (truncating the `-wal` it may already have written
    /// frames to), and held until the header says WAL, so no other process
    /// can attach to the fresh log before it is consistent.
    pub fn set_wal_mode(&mut self) -> Result<bool> {
        if self.wal.get().is_some() {
            return Ok(true);
        }
        if self.wal_file.is_none() {
            return Ok(false);
        }
        let entry = self.held.get();
        self.acquire_write_intent()?;
        let r = self.set_wal_mode_locked();
        if r.is_err() || (entry < crate::vfs::LockLevel::Reserved && self.overlay.is_empty()) {
            if r.is_err() {
                self.rollback();
            }
            self.release_locks();
        }
        r
    }

    /// [`set_wal_mode`](Self::set_wal_mode) with the write lock held.
    fn set_wal_mode_locked(&mut self) -> Result<bool> {
        if self.wal.get().is_some() {
            return Ok(true); // switched by another connection meanwhile
        }
        // Fresh WAL: truncate any stale -wal and start with new salts.
        if let Some(w) = self.wal_file.as_mut() {
            w.truncate(0)?;
            w.sync()?;
        }
        let salt = (self.header.change_counter as u64)
            .wrapping_mul(0x9E37_79B9)
            .to_be_bytes();
        // Attach to (and reset) the shared wal-index for this path so sibling
        // connections observe the fresh, empty WAL.
        let index = self
            .wal_file
            .as_ref()
            .and_then(|w| w.wal_index())
            .unwrap_or_default();
        let snapshot = index.with(|ix| {
            ix.reset(salt);
            ix.snapshot()
        });
        // Persist the WAL version bytes in the main header (a rollback-journal
        // commit, still before the runtime is installed).
        if self.header.read_version != 2 || self.header.write_version != 2 {
            self.header.read_version = 2;
            self.header.write_version = 2;
            let mut page1 = self.read_page(1)?;
            self.header.write_to(&mut page1)?;
            self.overlay.insert(1, page1);
            self.commit()?; // journaled commit of the header change
        }
        let pages = self.page_count.get();
        self.wal_opens.set(self.wal_opens.get() + 1);
        self.install_wal(WalRuntime {
            index,
            snapshot: Cell::new(snapshot),
            registered_mark: Cell::new(None),
            db_size: Cell::new(pages),
            salt,
            seen_seq: Cell::new(None),
            file_vers: Cell::new(None),
            purge: Cell::new(0),
            cache_view: Cell::new(None),
        });
        self.mode_epoch.set(self.file.foreign_epoch());
        Ok(true)
    }

    /// Leave WAL mode for the rollback-journal mode `mode` — `OP_JournalMode`
    /// out of WAL: `sqlite3PagerCloseWal` (take the EXCLUSIVE lock, checkpoint
    /// the whole log into the main file and delete the `-wal`), then
    /// `sqlite3PagerSetJournalMode(mode)` and `sqlite3BtreeSetVersion(1)` —
    /// header bytes 18–19 rewritten to 1 by a rollback-journal transaction.
    /// [`Error::Busy`] when another connection holds a lock on the file or
    /// still reads from the log. A no-op outside WAL mode.
    pub fn close_wal(&mut self, mode: &str) -> Result<()> {
        if self.wal.get().is_none() {
            return Ok(());
        }
        if !self.overlay.is_empty() {
            return Err(Error::Error(
                "cannot change out of wal mode from within a transaction".into(),
            ));
        }
        // pagerExclusiveLock: no other connection may hold a lock.
        if let Err(e) = self.acquire_exclusive() {
            self.release_locks();
            return Err(e);
        }
        let Some(index) = self.wal.get().map(|w| w.index.clone()) else {
            // Another connection took the file out of WAL mode meanwhile.
            self.set_journal_mode_name(mode);
            self.release_locks();
            return Ok(());
        };
        let page_size = self.page_size as u64;
        // sqlite3WalClose: a checkpoint with the exclusive lock held.
        let r = self.checkpoint_locked(&index, page_size, CheckpointMode::Truncate);
        match r {
            Ok((false, log, ckpt)) if ckpt >= log => {}
            Ok(_) => {
                self.release_locks();
                return Err(Error::Busy);
            }
            Err(e) => {
                self.release_locks();
                return Err(e);
            }
        }
        // The log is empty and the main file holds every page: delete the
        // `-wal` (the wal-index is left reset for any later WAL user).
        index.with(|ix| ix.restart_hdr());
        if let Some(w) = self.wal_file.as_mut()
            && !w.delete_self()?
        {
            w.truncate(0)?;
        }
        self.wal.take();
        let pages = self.main_file_page_count().unwrap_or(self.disk_pages.get());
        self.disk_pages.set(pages);
        self.page_count.set(pages);
        self.clear_read_cache();
        self.read_cache_token.set(None);
        self.epoch.set(self.epoch.get().wrapping_add(1));
        self.set_journal_mode_name(mode);
        // sqlite3BtreeSetVersion(pBt, 1).
        if self.header.read_version != 1 || self.header.write_version != 1 {
            self.header.read_version = 1;
            self.header.write_version = 1;
            let mut page1 = self.read_page(1)?;
            self.header.write_to(&mut page1)?;
            self.overlay.insert(1, page1);
            self.commit()?;
        } else {
            self.release_locks();
        }
        Ok(())
    }

    /// `sqlite3WalClose` when this connection closes: if it is the last one
    /// on the database, in this process or another, checkpoint the whole log
    /// into the main file and delete the `-wal`, as SQLite does. The test is
    /// SQLite's — the EXCLUSIVE lock on the database (no other connection in
    /// a transaction) — plus, since graphitesql's connections hold no lock
    /// between transactions, no other handle on the database in this process
    /// and no other handle anywhere with the `-wal` open (each holds it
    /// [announced](File::hold_presence)). Best effort: anything short of
    /// that — a busy lock, a reader, an error — leaves the log in place, as a
    /// failed checkpoint does in SQLite.
    pub fn close_wal_if_last(&mut self) {
        use crate::vfs::LockLevel;
        if self.wal.get().is_none() || self.wal_file.is_none() || self.wal_left.get() {
            return;
        }
        // `sqlite3PagerClose` → `pagerUnlockAndRollback` first.
        self.rollback();
        if self.readonly || !self.file.sole_handle_in_process() {
            return;
        }
        // No busy handler at close (`sqlite3WalClose` tries the lock once).
        self.busy_timeout.set(0);
        let _ = (|| -> Result<()> {
            self.write_intent_from_unlocked()?;
            self.drop_left_wal();
            let Some(index) = self.wal.get().map(|w| w.index.clone()) else {
                return Ok(());
            };
            self.file.lock(LockLevel::Pending)?;
            self.held.set(LockLevel::Pending);
            self.file.lock(LockLevel::Exclusive)?;
            self.held.set(LockLevel::Exclusive);
            if !self
                .wal_file
                .as_deref()
                .is_some_and(|w| matches!(w.sole_opener(), Ok(true)))
            {
                return Ok(());
            }
            let page_size = self.page_size as u64;
            let (busy, log, ckpt) =
                self.checkpoint_locked(&index, page_size, CheckpointMode::Passive)?;
            if busy || ckpt < log {
                return Ok(());
            }
            // Every frame is in the (synced) main file: a fresh log starts
            // over, as after `walIndexClose` deleted the `-shm`.
            index.with(|ix| {
                let salt = ix.salt();
                ix.reset(salt);
                ix.set_disk_epoch(None);
            });
            if let Some(w) = self.wal_file.as_mut() {
                w.delete_self()?;
            }
            Ok(())
        })();
        self.release_locks();
    }

    /// Stage page 1 with the in-memory header written over its first bytes.
    fn restamp_page1(&mut self) -> Result<()> {
        if !self.overlay.contains_key(&1) {
            let p = self.read_page(1)?;
            self.overlay.insert(1, p);
        }
        let page1 = self.overlay.get_mut(1).expect("page 1 staged just above");
        self.header.write_to(page1)
    }

    /// Notice a change another connection made to the log since this one
    /// last looked: SQLite then resets its page cache, so page 1 — and with
    /// it [`file_vers`](WalRuntime::file_vers) — is read afresh.
    fn note_wal_changes(&self) {
        if let Some(w) = self.wal.get() {
            let seq = w.index.with(|ix| ix.change_seq());
            match w.seen_seq.get() {
                Some(s) if s == seq => {}
                seen => {
                    if seen.is_some() {
                        w.file_vers.set(None);
                    }
                    w.seen_seq.set(Some(seq));
                }
            }
        }
    }

    /// Record the log's current state as seen, after this connection changed
    /// it (a commit or a checkpoint, both preceded by
    /// [`note_wal_changes`](Self::note_wal_changes) under the same lock).
    fn mark_wal_seen(&self) {
        if let Some(w) = self.wal.get() {
            w.seen_seq.set(Some(w.index.with(|ix| ix.change_seq())));
        }
    }

    /// Commit the overlay as WAL frames appended to the `-wal` file.
    fn commit_wal(&mut self) -> Result<()> {
        self.note_wal_changes();
        cov!(self.auto_vacuum_on());
        if self.auto_vacuum_on() {
            self.maybe_autovacuum_truncate();
            self.rebuild_ptrmap()?;
        }
        let new_count = self.page_count.get();
        // The pager's size (the commit frame's `nTruncate`): the snapshot's,
        // grown by the pages written past it (`sqlite_dbpage`) and by b-tree
        // growth, cut by a b-tree shrink or `sqlite_dbpage`'s truncation.
        let snap_size = self.wal.get().map_or(new_count, |w| w.db_size.get());
        let mut pager_size = if new_count < logical_page_count(&self.committed_header, snap_size) {
            new_count
        } else {
            let top = self.overlay.keys().copied().max().unwrap_or(0);
            snap_size.max(new_count).max(top)
        };
        if let Some(t) = self.image_trunc.take() {
            pager_size = pager_size.min(t);
        }
        // Page 1 goes into the log only when this transaction changed it —
        // staged it, edited the header, or resized the database (SQLite's
        // `allocateBtreePage`/`sqlite3BtreeUpdateMeta` dirty page 1 for those)
        // — or when nothing else would carry the commit mark. Its change
        // counter is then the last-read one plus one (`pagerWalFrames` →
        // `pager_write_changecounter`), not a per-commit increment.
        let page1_dirty = self.overlay.contains_key(&1)
            || self.header != self.committed_header
            || new_count != self.committed_header.size_in_pages
            || !self.overlay.keys().any(|&n| n <= pager_size);
        if page1_dirty {
            let w = self.wal.get().expect("wal mode");
            let base = w
                .file_vers
                .get()
                .unwrap_or(self.committed_header.change_counter);
            w.file_vers.set(Some(base));
            self.header.change_counter = base.wrapping_add(1);
            if self.raw_page1.take() != Some(new_count) {
                self.header.size_in_pages = new_count;
            }
            self.header.version_valid_for = self.header.change_counter;
            self.header.sqlite_version_number = SQLITE_VERSION_NUMBER;
            self.restamp_page1()?;
        }

        let page_size = self.page_size;
        // Pages past the new end of the database are never read again: they
        // stay out of the log (`pagerWalFrames`' `nTruncate` filter).
        let pages: Vec<(u32, Rc<Vec<u8>>)> = self
            .overlay
            .iter()
            .filter(|(k, _)| **k <= pager_size)
            .map(|(k, v)| (*k, v.clone()))
            .collect();
        let wal = self.wal.get_mut().expect("wal mode");
        let index = wal.index.clone();
        let file = self.wal_file.as_mut().expect("wal file");

        // `walRestartLog`: if every committed frame has been backfilled into the
        // main file by a checkpoint and no reader still resolves pages from the
        // log, restart the log — the new frames then overwrite the WAL file from
        // the beginning (under a fresh header with an incremented checkpoint
        // sequence and new salts) instead of appending forever. sqlite gates this
        // on the writer holding read-slot 0 (reading from the db only) and on the
        // read-slot locks being free; graphite's equivalent is "no pinned reader
        // marks at all", which is safely conservative.
        index.with(|ix| {
            if ix.mx_frame() > 0
                && ix.n_backfill() == ix.mx_frame()
                && ix.min_reader_mark().is_none()
            {
                ix.restart_hdr();
            }
        });

        // Continue whatever the shared index already published (a sibling
        // connection may have written the header and earlier frames); if the WAL
        // is empty, we write a fresh header — `sqlite3WalFrames`'s `iFrame==0`
        // branch: magic (native-endian checksum bit), format 3007000, page size,
        // the checkpoint sequence, and the salts in force. Reading the shared
        // writer state under the write-intent lock is safe: WAL writers serialize
        // on that lock.
        let (mut offset, mut cksum, salt, big_end) =
            match index.with(|ix| (ix.writer_state(), ix.big_end_cksum())) {
                (Some((off, ck, salt, _ps)), be) => (off, ck, salt, be),
                (None, _) => {
                    let (ckpt_seq, ix_salt) = index.with(|ix| (ix.ckpt_seq(), ix.salt()));
                    // A restarted/attached index carries its own salts; a
                    // never-seeded one falls back to this connection's.
                    let salt = if ix_salt == [0u8; 8] {
                        wal.salt
                    } else {
                        ix_salt
                    };
                    let big_end = super::wal::NATIVE_BIG_ENDIAN;
                    let (hdr, cksum) = wal_header(page_size, ckpt_seq, salt);
                    file.write_all_at(&hdr, 0)?;
                    (WAL_HDR_LEN as u64, cksum, salt, big_end)
                }
            };

        let n = pages.len();
        let frame_len = WAL_FRAME_HDR_LEN + page_size;
        // Frames written this commit, to publish into the shared index after sync:
        // (page_no, commit_db_size, bytes, next append offset, running checksum).
        let mut appended: Vec<AppendedFrame> = Vec::with_capacity(n);
        for (i, (page_no, data)) in pages.iter().enumerate() {
            // The last frame of the commit carries the post-commit db size.
            let db_size = if i + 1 == n { pager_size } else { 0 };
            let mut fhdr = [0u8; WAL_FRAME_HDR_LEN];
            fhdr[0..4].copy_from_slice(&page_no.to_be_bytes());
            fhdr[4..8].copy_from_slice(&db_size.to_be_bytes());
            fhdr[8..16].copy_from_slice(&salt);
            let (c0, c1) = super::wal::checksum(big_end, cksum.0, cksum.1, &fhdr[0..8]);
            let (c0, c1) = super::wal::checksum(big_end, c0, c1, data);
            fhdr[16..20].copy_from_slice(&c0.to_be_bytes());
            fhdr[20..24].copy_from_slice(&c1.to_be_bytes());
            let mut frame = Vec::with_capacity(frame_len);
            frame.extend_from_slice(&fhdr);
            frame.extend_from_slice(data);
            file.write_all_at(&frame, offset)?;
            offset += frame_len as u64;
            cksum = (c0, c1);
            appended.push((*page_no, db_size, data.to_vec(), offset, cksum));
        }
        file.sync()?;

        // Publish the durable frames into the shared wal-index and refresh this
        // connection's snapshot to include its own writes.
        wal.salt = salt;
        index.with(|ix| {
            for (page_no, db_size, data, next_off, ck) in appended {
                ix.append(page_no, db_size, salt, data, next_off, ck, page_size as u32);
            }
        });
        let snapshot = wal.adopt_latest();
        self.epoch.set(self.epoch.get().wrapping_add(1));
        wal.db_size.set(pager_size);
        self.raw_page1.set(None);
        self.page_count
            .set(logical_page_count(&self.header, pager_size));
        // The committed pages stay in the cache, as SQLite's dirty pages
        // become clean ones at commit: bring it to the new snapshot (which
        // drops their old versions), then add them.
        let wal = self.wal.get().expect("wal mode");
        self.sync_wal_cache(wal, snapshot);
        {
            let mut cache = self.read_cache.borrow_mut();
            for (page_no, data) in pages {
                cache.insert(page_no, data);
            }
        }
        // The header just became durable in the WAL: it is now the committed
        // state a later ROLLBACK must restore to.
        self.committed_header = self.header.clone();
        self.overlay.reset();
        self.savepoints.clear();
        self.auto_checkpoint();
        self.mark_wal_seen();
        // WAL writers serialize via the write-intent lock taken in write_page;
        // readers stay concurrent. Release it now that the frames are durable.
        self.release_locks();
        Ok(())
    }

    /// Set `PRAGMA wal_autocheckpoint` (`sqlite3_wal_autocheckpoint`): the
    /// log size in frames from which a commit runs a PASSIVE checkpoint; 0
    /// (or a negative value) disables it.
    pub fn set_wal_autocheckpoint(&self, frames: i64) {
        self.wal_autockpt
            .set(frames.clamp(0, u32::MAX as i64) as u32);
    }

    /// `sqlite3WalDefaultHook`: once a commit leaves at least
    /// [`wal_autockpt`](Self::wal_autockpt) frames in the log, checkpoint it
    /// PASSIVE. Runs at the end of [`commit_wal`](Self::commit_wal), still
    /// under the write lock — which, in WAL mode, also keeps every other
    /// process out (the std VFS holds the exclusive lock for it), so the log is exactly this index. Failures are
    /// ignored, as SQLite's hook ignores them: the commit is already durable.
    ///
    /// SQLite's next writer restarts a fully backfilled log, whichever process
    /// it is in, because the backfill mark lives in the shared `-shm`. Here it
    /// is per-process, so once other processes are known to write this log,
    /// the restart is made on disk right away (a fresh `-wal` header with new
    /// salts, as `walRestartLog` writes) rather than left to a writer that
    /// cannot know the log was backfilled.
    fn auto_checkpoint(&mut self) {
        let n = self.wal_autockpt.get();
        let Some(index) = self.wal.get().map(|w| w.index.clone()) else {
            return;
        };
        if n == 0 || index.with(|ix| ix.mx_frame()) < n {
            return;
        }
        let page_size = self.page_size as u64;
        let Ok((_, log, ckpt)) = self.checkpoint_locked(&index, page_size, CheckpointMode::Passive)
        else {
            return;
        };
        let restart = log > 0
            && ckpt >= log
            && index.with(|ix| ix.foreign_seen() && ix.min_reader_mark().is_none());
        if restart {
            let (ckpt_seq, salt) = index.with(|ix| {
                ix.restart_hdr();
                (ix.ckpt_seq(), ix.salt())
            });
            let (hdr, _) = wal_header(self.page_size, ckpt_seq, salt);
            if let Some(f) = self.wal_file.as_mut() {
                let _ = f.write_all_at(&hdr, 0);
            }
            if let Some(w) = self.wal.get_mut() {
                w.salt = salt;
                w.adopt_latest();
            }
            self.epoch.set(self.epoch.get().wrapping_add(1));
        }
    }

    /// Checkpoint with the default mode graphite has always used for
    /// `PRAGMA wal_checkpoint` and the internal flush points (VACUUM):
    /// [`CheckpointMode::Truncate`], which folds every committed frame into the
    /// main file and — when no reader blocks it — truncates the `-wal` to zero
    /// bytes. See [`checkpoint_mode`](Self::checkpoint_mode) for the full
    /// `sqlite3WalCheckpoint` mode semantics.
    pub fn checkpoint(&mut self) -> Result<()> {
        self.checkpoint_mode(CheckpointMode::Truncate).map(|_| ())
    }

    /// `sqlite3WalCheckpoint` with `SQLITE_CHECKPOINT_NOOP`: no checkpoint,
    /// only the wal-index's `(busy, mxFrame, nBackfill)` — `(0, -1, -1)`
    /// without a WAL.
    pub fn checkpoint_noop(&self) -> (i64, i64, i64) {
        match self.wal.get() {
            None => (0, -1, -1),
            Some(wal) => wal
                .index
                .with(|ix| (0, ix.mx_frame() as i64, ix.n_backfill() as i64)),
        }
    }

    /// Checkpoint the WAL in the given `mode` — the port of `wal.c`'s
    /// `sqlite3WalCheckpoint`/`walCheckpoint`. Returns the
    /// `(busy, log, checkpointed)` triple that `PRAGMA wal_checkpoint` reports:
    /// `busy` is 1 when the requested work was blocked by an active reader or
    /// writer, `log` is the total number of frames in the WAL, and
    /// `checkpointed` is the number of those now backfilled into the main
    /// database file. On a rollback-journal (non-WAL) database the triple is
    /// `(0, -1, -1)`, matching sqlite.
    ///
    /// Mode semantics (`R-62920…`/`R-10421…` and friends in `wal.c`):
    ///
    /// * **Passive** — copy as many frames as possible without blocking: the
    ///   backfill stops at the oldest pinned reader mark, and the `-wal` file is
    ///   left in place. Never reports busy.
    /// * **Full** — like Passive, but takes the writer lock (an active writer
    ///   downgrades the run to Passive and reports busy) and reports busy when a
    ///   pinned reader kept the backfill short of the log's end.
    /// * **Restart** — Full, plus: once everything is backfilled, require that no
    ///   reader still resolves pages from the log, so the **next writer restarts
    ///   the WAL file from the beginning** (via `walRestartLog` at the next
    ///   commit). The `-wal` bytes are not touched here.
    /// * **Truncate** — Restart, plus the log is restarted immediately
    ///   (`walRestartHdr`) and the `-wal` file is truncated to zero bytes; the
    ///   reported triple is then `(0, 0, 0)`.
    ///
    /// graphite has no busy handler, so every "block until" in sqlite is an
    /// immediate busy here — exactly how sqlite behaves with no handler set.
    ///
    /// The main file is truncated to the committed page count and synced only
    /// when the *entire* log was backfilled, mirroring `walCheckpoint`'s
    /// `mxSafeFrame==mxFrame` gate; a partial backfill leaves both untouched
    /// beyond the copied pages.
    pub fn checkpoint_mode(&mut self, mode: CheckpointMode) -> Result<(i64, i64, i64)> {
        use crate::vfs::LockLevel;
        if self.wal.get().is_none() {
            return Ok((0, -1, -1));
        }
        if self.readonly {
            // (SQLite's checkpoint writes the file opened read-only, which
            // the OS refuses: SQLITE_IOERR_WRITE.)
            return Err(Error::Io(IOERR_WRITE_READONLY.into()));
        }
        let page_size = self.page_size as u64;

        // The checkpoint lock. With a WAL writer holding the exclusive lock
        // throughout (see the std VFS), SHARED is SQLite's
        // `WAL_CKPT_LOCK`: no other process can be writing (a writer holds the
        // file exclusively), and taking it from none brings the wal-index up
        // to date with the `-wal` first — so the pages copied are the log's
        // newest, never an older version than another process already copied.
        // FULL/RESTART/TRUNCATE also take the writer lock — `RESERVED`, which
        // also keeps every other process's readers out — through the busy
        // handler; if a writer holds it the run downgrades to PASSIVE and
        // reports busy at the end (`sqlite3WalCheckpoint`'s
        // `eMode2 = SQLITE_CHECKPOINT_PASSIVE`). A checkpoint lock that cannot
        // be had is `SQLITE_BUSY` before anything is counted: `(1, -1, -1)`.
        let entry = self.held.get();
        let mut mode2 = mode;
        let mut upgraded = false;
        if entry == LockLevel::Unlocked {
            let mut locked = false;
            if mode != CheckpointMode::Passive {
                let timeout = self.busy_timeout.get();
                match crate::util::busy::retry(timeout, || self.write_intent_from_unlocked()) {
                    Ok(()) => locked = true,
                    Err(Error::Busy) => mode2 = CheckpointMode::Passive,
                    Err(e) => return Err(e),
                }
            }
            if !locked {
                match self.lock_shared_checked() {
                    Ok(()) => {}
                    Err(Error::Busy) => return Ok((1, -1, -1)),
                    Err(e) => return Err(e),
                }
            }
        } else if mode != CheckpointMode::Passive && entry < LockLevel::Reserved {
            // Inside a read transaction: upgrade without waiting.
            match self.file.lock(LockLevel::Reserved) {
                Ok(()) => {
                    self.held.set(LockLevel::Reserved);
                    upgraded = true;
                }
                Err(Error::Busy) => mode2 = CheckpointMode::Passive,
                Err(e) => return Err(e),
            }
        }
        let result = match self.wal.get().map(|w| w.index.clone()) {
            Some(index) if !self.wal_left.get() => self.checkpoint_locked(&index, page_size, mode2),
            // The lock showed another connection took the file out of WAL
            // mode meanwhile.
            _ => Ok((false, u32::MAX, u32::MAX)),
        };
        if entry == LockLevel::Unlocked {
            self.release_locks();
            self.drop_left_wal();
        } else if upgraded {
            let _ = self.file.unlock(entry);
            self.held.set(entry);
        }
        let (mut busy, log, ckpt) = result?;
        if log == u32::MAX {
            return Ok((0, -1, -1));
        }
        if mode2 != mode {
            busy = true; // downgraded by an active writer ⇒ SQLITE_BUSY
        }
        Ok((busy as i64, log as i64, ckpt as i64))
    }

    /// The body of [`checkpoint_mode`](Self::checkpoint_mode) — `walCheckpoint`
    /// itself — run with any writer-lock bookkeeping handled by the caller.
    /// Returns `(busy, log_frames, backfilled_frames)`.
    fn checkpoint_locked(
        &mut self,
        index: &SharedWalIndex,
        page_size: u64,
        mode: CheckpointMode,
    ) -> Result<(bool, u32, u32)> {
        self.note_wal_changes();
        cov!(mode as u32);
        let (mx, n_backfill, min_mark, full_db_size) = index.with(|ix| {
            (
                ix.mx_frame(),
                ix.n_backfill(),
                ix.min_reader_mark(),
                ix.full_db_size(),
            )
        });
        let mut busy = false;

        if n_backfill < mx {
            // The last frame safe to backfill: frames beyond the oldest pinned
            // reader mark might overwrite pages that reader still resolves from
            // the main file, so stop there (`mxSafeFrame`). With no busy handler
            // a pinned reader is simply respected, never waited out.
            let mut mx_safe = mx;
            if let Some(m) = min_mark
                && m < mx_safe
            {
                mx_safe = m;
            }
            if n_backfill < mx_safe {
                // A database larger than the file plus the log plus the
                // pending-byte page is corrupt (`walCheckpoint`; a page
                // `sqlite_dbpage` wrote far past the end gets here).
                let n_req = full_db_size as u64 * page_size;
                let n_size = self.file.size()?;
                if n_size < n_req && n_size + 65536 + u64::from(mx) * page_size < n_req {
                    return Err(crate::fuzzcov::corrupt(
                        "database disk image is malformed".into(),
                    ));
                }
                // Copy each page's newest safe frame into the main file, skipping
                // pages beyond the committed size (`iDbpage>mxPage`).
                for (page_no, data) in index.with(|ix| ix.backfill_pages(mx_safe)) {
                    if page_no == 0 || page_no > full_db_size {
                        continue;
                    }
                    self.file
                        .write_all_at(&data, (page_no as u64 - 1) * page_size)?;
                }
                if mx_safe == mx {
                    // The whole log is now in the main file: shrink it to the
                    // committed size and make it durable (the second fsync that
                    // makes resetting the WAL safe).
                    self.file.truncate(full_db_size as u64 * page_size)?;
                    self.file.sync()?;
                    self.disk_pages.set(full_db_size);
                }
                index.with(|ix| ix.set_n_backfill(mx_safe));
                // The main file now holds, for each page copied, its newest
                // frame up to a mark no reader is pinned below: the version
                // every snapshot that can still read it from the main file
                // sees. The read cache, which follows the snapshot, stays.
            }
        }

        let backfilled = index.with(|ix| ix.n_backfill());
        if mode != CheckpointMode::Passive {
            if backfilled < mx {
                busy = true; // a reader kept the backfill short of the log's end
            } else if mode >= CheckpointMode::Restart {
                // Block until no reader is using the log — graphite cannot wait,
                // so any pinned reader means busy (sqlite's read-slot locks).
                if index.with(|ix| ix.min_reader_mark()).is_some() {
                    busy = true;
                } else if mode == CheckpointMode::Truncate {
                    // `walRestartHdr` first (so the shared state never claims
                    // frames the file no longer has), then truncate the `-wal`.
                    index.with(|ix| ix.restart_hdr());
                    if let Some(w) = self.wal_file.as_mut() {
                        w.truncate(0)?;
                        w.sync()?;
                    }
                }
            }
        }

        // Refresh this connection's own view — unless it holds a pinned read
        // transaction, whose snapshot must stay put.
        let wal = self.wal.get().expect("wal mode");
        if wal.registered_mark.get().is_none() {
            wal.adopt_latest();
            self.epoch.set(self.epoch.get().wrapping_add(1));
            if full_db_size != 0 {
                wal.db_size.set(full_db_size);
            }
        }
        let salt = index.with(|ix| ix.salt());
        if salt != [0u8; 8] {
            self.wal.get_mut().expect("wal mode").salt = salt;
        }

        self.mark_wal_seen();
        let (log, ckpt) = index.with(|ix| (ix.mx_frame(), ix.n_backfill()));
        Ok((busy, log, ckpt))
    }

    /// Replace the entire database file with a freshly-built, compact `image`
    /// (page 1 first, carrying the new header). Used by `VACUUM INTO` and backup
    /// onto a fresh/page-size-changing destination. Bypasses the
    /// rollback journal — the rebuild is all-or-nothing on success. In WAL mode
    /// the image is written to the main file and the WAL is reset empty.
    pub fn replace_image(&mut self, image: Vec<Vec<u8>>) -> Result<()> {
        if image.is_empty() || image[0].len() != self.page_size {
            return Err(Error::Error("invalid VACUUM image".into()));
        }
        let ps = self.page_size as u64;
        for (i, bytes) in image.iter().enumerate() {
            self.file.write_all_at(bytes, i as u64 * ps)?;
        }
        self.file.truncate(image.len() as u64 * ps)?;
        self.file.sync()?;
        let count = image.len() as u32;
        self.header = DatabaseHeader::parse(&image[0])?;
        self.disk_pages.set(count);
        self.page_count.set(count);
        self.overlay.clear();
        // The whole file was rewritten; drop the clean read cache.
        self.clear_read_cache();
        // Reset any WAL: its frames now refer to the pre-VACUUM image.
        if let Some(w) = self.wal.get() {
            let index = w.index.clone();
            if let Some(f) = self.wal_file.as_mut() {
                f.truncate(0)?;
                f.sync()?;
            }
            self.header.read_version = 2;
            self.header.write_version = 2;
            let salt = (count as u64).wrapping_mul(0x9E37_79B9).to_be_bytes();
            let snapshot = index.with(|ix| {
                ix.reset(salt);
                ix.snapshot()
            });
            self.install_wal(WalRuntime {
                index,
                snapshot: Cell::new(snapshot),
                registered_mark: Cell::new(None),
                db_size: Cell::new(count),
                salt,
                seen_seq: Cell::new(None),
                file_vers: Cell::new(None),
                purge: Cell::new(0),
                cache_view: Cell::new(None),
            });
        }
        // The rebuilt image is now the committed state a later ROLLBACK restores.
        self.committed_header = self.header.clone();
        Ok(())
    }

    /// Stage a complete replacement database `image` (page 1 first) as the
    /// content of the current write transaction — the destination side of an
    /// online backup. Every page goes through the overlay (so the commit is
    /// journaled / appended to the WAL like any other), pages past the image's
    /// end are dropped, and the header is adopted from the image's page 1. The
    /// image must use this pager's page size. Nothing is durable until
    /// [`commit`](Self::commit); [`rollback`](Self::rollback) discards it.
    pub fn stage_image(&mut self, image: &[Vec<u8>]) -> Result<()> {
        if image.is_empty() || image.iter().any(|p| p.len() != self.page_size) {
            return Err(Error::Error("invalid backup image".into()));
        }
        self.acquire_write_intent()?;
        for (i, p) in image.iter().enumerate() {
            self.overlay.insert(i as u32 + 1, p.clone());
        }
        let n = image.len() as u32;
        let extra: Vec<u32> = self.overlay.keys().copied().filter(|&k| k > n).collect();
        for k in extra {
            self.overlay.remove(&k);
        }
        self.page_count.set(n);
        self.header = DatabaseHeader::parse(&image[0])?;
        Ok(())
    }

    /// [`replace_image`](Self::replace_image) with a possibly different page
    /// size: the pager adopts `page_size` (the image's). Used when an online
    /// backup copies a database with another page size over a rollback-journal
    /// (or still empty in-memory) destination, which SQLite allows. Refused in
    /// WAL mode, where SQLite cannot change the page size either.
    pub fn replace_image_with_page_size(
        &mut self,
        image: Vec<Vec<u8>>,
        page_size: usize,
    ) -> Result<()> {
        if page_size != self.page_size {
            if self.wal.get().is_some() {
                return Err(Error::Error("attempt to write a readonly database".into()));
            }
            self.page_size = page_size;
            *self.read_cache.borrow_mut() = PageCache::new(-2000, page_size);
        }
        self.overlay.clear();
        self.savepoints.clear();
        self.replace_image(image)?;
        self.release_locks();
        Ok(())
    }

    /// Attach to the shared wal-index for this database (used on open, ROADMAP
    /// C9c). The **on-disk `-wal` is authoritative**: it is always parsed to
    /// establish the committed state (so a reopen after a crash trusts the disk,
    /// not a stale in-memory index). The shared index is then reconciled — adopted
    /// as-is when it already matches the disk (a live sibling published it in
    /// lockstep), or reseeded from the disk otherwise. Returns the per-connection
    /// [`WalRuntime`] with a fresh read snapshot, or `None` if there is no
    /// committed WAL data.
    fn attach_wal(wal: &dyn File, page_size: usize) -> Result<Option<WalRuntime>> {
        let index = wal.wal_index().unwrap_or_default();

        // Parse the on-disk `-wal` (authoritative committed state).
        let size = wal.size()?;
        if size < WAL_HDR_LEN as u64 {
            // No on-disk WAL. If a sibling has a live in-memory index (e.g. an
            // in-memory VFS whose truncate keeps the bytes but the index holds the
            // committed frames), adopt it; otherwise there is nothing to attach.
            return Self::attach_from_index_only(index);
        }
        let mut hdr = [0u8; WAL_HDR_LEN];
        wal.read_exact_at(&mut hdr, 0)?;
        cov!();
        let magic = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        if magic & 0xFFFF_FFFE != WAL_MAGIC {
            return Self::attach_from_index_only(index);
        }
        let big_endian = (magic & 1) == 1;
        let wal_ps = u32::from_be_bytes([hdr[8], hdr[9], hdr[10], hdr[11]]) as usize;
        if wal_ps != page_size {
            return Self::attach_from_index_only(index);
        }
        let ckpt_seq = u32::from_be_bytes([hdr[12], hdr[13], hdr[14], hdr[15]]);
        let mut salt = [0u8; 8];
        salt.copy_from_slice(&hdr[16..24]);
        let (h0, h1) = super::wal::checksum(big_endian, 0, 0, &hdr[0..24]);
        if h0 != u32::from_be_bytes([hdr[24], hdr[25], hdr[26], hdr[27]])
            || h1 != u32::from_be_bytes([hdr[28], hdr[29], hdr[30], hdr[31]])
        {
            return Self::attach_from_index_only(index);
        }
        let frame_len = WAL_FRAME_HDR_LEN + page_size;
        let (mut s0, mut s1) = (h0, h1);
        let mut off = WAL_HDR_LEN as u64;
        // Every valid frame in commit order: (page_no, commit_db_size, data).
        let mut log: Vec<(u32, u32, Vec<u8>)> = Vec::new();
        // The count/offset/cksum as of the last *committed* frame.
        let mut committed_len = 0usize;
        let mut committed_off = WAL_HDR_LEN as u64;
        let mut committed_cksum = (h0, h1);
        let mut db_size = 0u32;
        while off + frame_len as u64 <= size {
            let mut fhdr = [0u8; WAL_FRAME_HDR_LEN];
            wal.read_exact_at(&mut fhdr, off)?;
            let mut page = vec![0u8; page_size];
            wal.read_exact_at(&mut page, off + WAL_FRAME_HDR_LEN as u64)?;
            if fhdr[8..16] != salt {
                break;
            }
            let (c0, c1) = super::wal::checksum(big_endian, s0, s1, &fhdr[0..8]);
            let (c0, c1) = super::wal::checksum(big_endian, c0, c1, &page);
            if c0 != u32::from_be_bytes([fhdr[16], fhdr[17], fhdr[18], fhdr[19]])
                || c1 != u32::from_be_bytes([fhdr[20], fhdr[21], fhdr[22], fhdr[23]])
            {
                break;
            }
            s0 = c0;
            s1 = c1;
            let page_no = u32::from_be_bytes([fhdr[0], fhdr[1], fhdr[2], fhdr[3]]);
            let commit = u32::from_be_bytes([fhdr[4], fhdr[5], fhdr[6], fhdr[7]]);
            log.push((page_no, commit, page));
            off += frame_len as u64;
            if commit != 0 {
                committed_len = log.len();
                committed_off = off;
                committed_cksum = (s0, s1);
                db_size = commit;
            }
        }
        if committed_len == 0 {
            // The on-disk WAL has no complete commit. Do not adopt a stale index —
            // the disk is authoritative and says nothing is committed.
            return Ok(None);
        }
        // Drop any trailing frames past the last commit (torn/uncommitted tail).
        log.truncate(committed_len);
        let snapshot = index.with(|ix| {
            // Reconcile: keep the shared index only if it already matches the disk
            // exactly (same salt and same committed extent — a live sibling
            // published it). Otherwise the disk is authoritative: reseed.
            let matches_disk = ix.writer_state().is_some_and(|(off, _, s, ps)| {
                off == committed_off && s == salt && ps == page_size as u32
            });
            if !matches_disk {
                ix.seed(
                    log,
                    salt,
                    committed_off,
                    committed_cksum,
                    page_size as u32,
                    ckpt_seq,
                    big_endian,
                );
            }
            ix.snapshot()
        });
        Ok(Some(WalRuntime {
            index,
            snapshot: Cell::new(snapshot),
            registered_mark: Cell::new(None),
            db_size: Cell::new(db_size),
            salt,
            seen_seq: Cell::new(None),
            file_vers: Cell::new(None),
            purge: Cell::new(0),
            cache_view: Cell::new(None),
        }))
    }

    /// [`attach_wal`](Self::attach_wal) for a file whose header says WAL
    /// mode: when the `-wal` holds no committed frame, an empty log (seeded
    /// from the on-disk header's salts and checkpoint sequence when it has a
    /// valid one) so the database stays in WAL mode. `main_pages` is the main
    /// file's page count, the database size while the log is empty.
    fn attach_or_empty(wal: &dyn File, page_size: usize, main_pages: u32) -> Result<WalRuntime> {
        if let Some(rt) = Self::attach_wal(wal, page_size)? {
            return Ok(rt);
        }
        let index = wal.wal_index().unwrap_or_default();
        let size = wal.size()?;
        let hdr = read_wal_header(wal, size, page_size)?;
        let (snapshot, salt) = index.with(|ix| {
            // The disk is authoritative: it has no committed frame, so neither
            // may the index.
            match &hdr {
                Some(h) => ix.reset_to(h.salt, h.ckpt_seq),
                None if !ix.is_empty() => {
                    let salt = ix.salt();
                    ix.reset(salt);
                }
                None => {}
            }
            (ix.snapshot(), ix.salt())
        });
        Ok(WalRuntime {
            index,
            snapshot: Cell::new(snapshot),
            registered_mark: Cell::new(None),
            db_size: Cell::new(main_pages),
            salt,
            seen_seq: Cell::new(None),
            file_vers: Cell::new(None),
            purge: Cell::new(0),
            cache_view: Cell::new(None),
        })
    }

    /// Install `rt` as this pager's WAL runtime (replacing any previous one).
    fn install_wal(&mut self, rt: WalRuntime) {
        self.wal.take();
        let _ = self.wal.set(rt);
    }

    /// Follow a journal-mode change made by another connection — possibly in
    /// another process — since this pager last looked: header byte 19 of the
    /// main file says whether the database is in WAL mode (`lockBtree`'s
    /// `page1[19]==2` check, run at every transaction start in SQLite). Called
    /// with a lock held, right after taking it from none, before anything is
    /// read.
    ///
    /// * Into WAL mode: attach the (possibly empty) log, so reads resolve
    ///   pages through it and the next commit appends frames.
    /// * Out of WAL mode: the leaver checkpointed every frame into the main
    ///   file and deleted the `-wal`, so the shared index is emptied (reads
    ///   fall through to the main file) and the runtime is dropped by the next
    ///   write lock ([`wal_left`](Self::wal_left)).
    fn sync_wal_mode(&self) -> Result<()> {
        let Some(wf) = self.wal_file.as_deref() else {
            return Ok(());
        };
        self.header_peek.set(None);
        let epoch = self.file.foreign_epoch();
        if epoch.is_some() && self.mode_epoch.get() == epoch {
            return Ok(());
        }
        // Bytes 18–19 say the journal mode; the same read takes the change
        // counter (24–27), which the statement's cache revalidation would
        // otherwise read again (one read per transaction, as `pagerSharedLock`
        // does). The size is only looked at when the read fails: one call
        // less on a path every transaction takes.
        let mut b = [0u8; 28];
        if let Err(e) = self.file.read_exact_at(&mut b, 0) {
            if self.file.size()? < HEADER_LEN as u64 {
                return Ok(()); // a database still being created
            }
            return Err(e);
        }
        self.header_peek.set(Some(be32(&b, 24)));
        let disk_wal = b[19] == 2;
        match self.wal.get() {
            None if disk_wal => {
                wf.refresh_path()?;
                let pages = self.main_file_page_count().unwrap_or(self.disk_pages.get());
                let rt = Self::attach_or_empty(wf, self.page_size, pages)?;
                self.page_count.set(rt.db_size.get());
                self.disk_pages.set(pages);
                let _ = self.wal.set(rt);
                self.wal_opens.set(self.wal_opens.get() + 1);
                self.wal_left.set(false);
                self.clear_read_cache();
                self.read_cache_token.set(None);
            }
            Some(w) if !disk_wal => {
                w.index.with(|ix| {
                    if !ix.is_empty() {
                        let salt = ix.salt();
                        ix.reset(salt);
                    }
                });
                w.adopt_latest();
                if let Some(pages) = self.main_file_page_count() {
                    w.db_size.set(pages);
                    self.disk_pages.set(pages);
                    self.page_count.set(pages);
                }
                self.epoch.set(self.epoch.get().wrapping_add(1));
                self.wal_left.set(true);
            }
            Some(_) => self.wal_left.set(false),
            None => {}
        }
        self.mode_epoch.set(epoch);
        Ok(())
    }

    /// The write path's half of [`sync_wal_mode`](Self::sync_wal_mode): drop
    /// the WAL runtime of a file another connection took out of WAL mode.
    fn drop_left_wal(&mut self) {
        if self.wal_left.replace(false) && self.wal.get().is_some() {
            self.wal.take();
            let pages = self.main_file_page_count().unwrap_or(self.disk_pages.get());
            self.disk_pages.set(pages);
            self.page_count.set(pages);
            self.clear_read_cache();
            self.read_cache_token.set(None);
        }
    }

    /// Attach purely from a live in-memory shared index when the on-disk `-wal`
    /// carries no parseable committed state (e.g. a `MemoryVfs` whose `-wal` bytes
    /// were reset but whose shared index still holds the sibling's frames).
    /// Returns `None` if the index is also empty.
    fn attach_from_index_only(index: SharedWalIndex) -> Result<Option<WalRuntime>> {
        let (snapshot, db_size, salt) = index.with(|ix| {
            let snap = ix.snapshot();
            let db = ix.snapshot_db_size(snap.mx_frame).unwrap_or(0);
            let salt = ix.writer_state().map(|(_, _, s, _)| s).unwrap_or([0; 8]);
            (snap, db, salt)
        });
        if db_size == 0 {
            return Ok(None);
        }
        Ok(Some(WalRuntime {
            index,
            snapshot: Cell::new(snapshot),
            registered_mark: Cell::new(None),
            db_size: Cell::new(db_size),
            salt,
            seen_seq: Cell::new(None),
            file_vers: Cell::new(None),
            purge: Cell::new(0),
            cache_view: Cell::new(None),
        }))
    }

    /// Write the SQLite-format rollback journal: the originals of every page
    /// this commit is about to overwrite, in the on-disk byte layout that the
    /// real `sqlite3` (and our own [`recover`](Self::recover)) plays back to undo
    /// an interrupted transaction.
    ///
    /// Layout (all integers big-endian), matching the file-format spec:
    /// * **Header** (zero-padded out to one [`JOURNAL_SECTOR`]): the 8-byte
    ///   [`JOURNAL_MAGIC`]; record count (offset 8); a per-transaction checksum
    ///   nonce (offset 12); the initial database size in pages (offset 16); the
    ///   sector size (offset 20); and the page size (offset 24).
    /// * **Page records** (packed contiguously after the header sector): for each
    ///   saved page, its 4-byte page number, its full original content, then the
    ///   4-byte [`journal_page_checksum`].
    ///
    /// The record count at offset 8 is written *after* the page records, mirroring
    /// SQLite's two-flush commit: the page bodies are durable before the header
    /// advertises how many records to trust, so a crash before the final sync
    /// leaves a count of 0 (an empty, ignorable journal) rather than a header that
    /// promises records that were never written.
    fn write_journal(&mut self) -> Result<()> {
        cov!(self.journal_mode);
        // Collect originals of pages being overwritten (those already on disk),
        // plus every on-disk page the commit's truncation will cut off: a crash
        // after the truncate must be able to restore them (backup.c journals the
        // truncated tail the same way before shrinking the destination).
        let disk = self.disk_pages.get();
        let keep = self.page_count.get();
        let tail = (keep.saturating_add(1)..=disk).filter(|n| !self.overlay.contains_key(n));
        let mut pages: Vec<u32> = self
            .overlay
            .keys()
            .copied()
            .filter(|&n| n <= disk)
            .chain(tail)
            .collect();
        pages.sort_unstable();
        // The originals, read where they still are in the clean read cache
        // (which, under the write lock, holds exactly the bytes on disk; it
        // is dropped after the commit anyway) and from the file otherwise.
        let mut originals: Vec<(u32, Rc<Vec<u8>>)> = Vec::with_capacity(pages.len());
        for n in pages {
            let cached = self.read_cache.borrow().peek(n).cloned();
            let bytes = match cached {
                Some(b) if b.len() == self.page_size => b,
                _ => {
                    let mut buf = vec![0u8; self.page_size];
                    self.file
                        .read_exact_at(&mut buf, (n as u64 - 1) * self.page_size as u64)?;
                    Rc::new(buf)
                }
            };
            originals.push((n, bytes));
        }
        // A per-transaction nonce: deterministic (no RNG dependency) but varying
        // commit-to-commit via the change counter, so a stale page left over from
        // a previous journal fails this transaction's checksum.
        let nonce = (self.header.change_counter)
            .wrapping_mul(0x9E37_79B1)
            .wrapping_add(self.disk_pages.get().wrapping_mul(2_654_435_761));
        let page_size = self.page_size as u64;
        let j = self.journal.as_mut().unwrap();
        // No truncate first: a DELETE-mode journal starts out absent and a
        // TRUNCATE-mode one empty; a PERSIST-mode leftover is overwritten from
        // the header on, its stale tail made unreachable below.

        // Header, padded with zeros out to a full sector.
        let mut hdr = vec![0u8; JOURNAL_SECTOR as usize];
        hdr[0..8].copy_from_slice(&JOURNAL_MAGIC);
        // Record count is filled in after the records are synced (see below).
        hdr[12..16].copy_from_slice(&nonce.to_be_bytes());
        hdr[16..20].copy_from_slice(&self.disk_pages.get().to_be_bytes());
        hdr[20..24].copy_from_slice(&(JOURNAL_SECTOR as u32).to_be_bytes());
        hdr[24..28].copy_from_slice(&(page_size as u32).to_be_bytes());
        debug_assert_eq!(JOURNAL_HDR_FIELDS, 28);
        j.write_all_at(&hdr, 0)?;

        // Page records begin on the sector boundary. They are written in
        // batches of whole records rather than three writes per page (the
        // bytes are the same).
        let mut off = JOURNAL_SECTOR;
        let rec_len = page_size as usize + 8;
        let per_batch = (JOURNAL_BATCH / rec_len).max(1);
        let mut batch: Vec<u8> = Vec::with_capacity(rec_len * per_batch.min(originals.len()));
        for chunk in originals.chunks(per_batch) {
            batch.clear();
            for (n, bytes) in chunk {
                batch.extend_from_slice(&n.to_be_bytes());
                batch.extend_from_slice(bytes);
                let cksum = journal_page_checksum(nonce, bytes);
                batch.extend_from_slice(&cksum.to_be_bytes());
            }
            j.write_all_at(&batch, off)?;
            off += batch.len() as u64;
        }
        // `syncJournal`: if a stale segment header (a PERSIST-mode leftover)
        // follows the records, zero its first byte so recovery stops there.
        let next_hdr = off.div_ceil(JOURNAL_SECTOR) * JOURNAL_SECTOR;
        if j.size()? >= next_hdr + JOURNAL_MAGIC.len() as u64 {
            let mut magic = [0u8; 8];
            j.read_exact_at(&mut magic, next_hdr)?;
            if magic == JOURNAL_MAGIC {
                j.write_all_at(&[0u8], next_hdr)?;
            }
        }
        // Sync the records, then publish the count and sync the header sector.
        j.sync()?;
        let nrec = originals.len() as u32;
        j.write_all_at(&nrec.to_be_bytes(), 8)?;
        j.sync()?;
        Ok(())
    }

    /// `pager_end_transaction`'s journal half: delete (DELETE), truncate
    /// (TRUNCATE) or zero the header of (PERSIST) the journal of a commit
    /// that has just become durable.
    fn finalize_journal(&mut self) -> Result<()> {
        let mode = self.journal_mode;
        let Some(j) = self.journal.as_mut() else {
            return Ok(());
        };
        cov!(mode);
        match mode {
            JOURNAL_PERSIST => {
                // `zeroJournalHdr`: overwrite the 28-byte header, then sync.
                j.write_all_at(&[0u8; JOURNAL_HDR_FIELDS], 0)?;
                j.sync()?;
            }
            JOURNAL_TRUNCATE => {
                j.truncate(0)?;
                j.sync()?;
            }
            _ => {
                // DELETE: unlink the journal (no sync needed). A file that
                // cannot delete itself is emptied instead.
                if !j.delete_self()? {
                    j.truncate(0)?;
                    j.sync()?;
                }
            }
        }
        Ok(())
    }

    /// Detect and recover a **hot** rollback journal at open, under the locking
    /// interlock of `pager.c`'s `pagerSharedLock`/`hasHotJournal`. Recovery must
    /// never run unlocked: a journal accompanied by a live `RESERVED` holder
    /// belongs to a transaction *in progress*, and playing it back would destroy
    /// that writer's committed baseline.
    ///
    /// The protocol, ported step for step:
    ///
    /// 1. Take a `SHARED` lock on the database (fails `Busy` against a writer
    ///    mid-commit holding `EXCLUSIVE`, exactly like `pager_wait_on_lock` with
    ///    no busy handler).
    /// 2. `hasHotJournal`: the journal is hot only if no connection holds a
    ///    `RESERVED`-or-stronger lock, the database is non-empty, and the
    ///    journal's first byte is non-zero. A journal next to an *empty* database
    ///    is a stale remnant and is discarded (under a transient `RESERVED`)
    ///    without playback.
    /// 3. If hot, upgrade **directly to `EXCLUSIVE`** — deliberately skipping
    ///    `RESERVED` so a concurrent opener cannot mistake mid-rollback for a
    ///    live writer and start reading — then play the journal back.
    ///
    /// Returns holding `SHARED`; the caller reads the header under it and then
    /// releases it (graphite's open holds no persistent lock).
    ///
    /// SQLite's open never touches the file (the first statement does, under
    /// its busy handler), so it never reports `SQLITE_BUSY`. graphite reads the
    /// header and schema eagerly at open, so it instead waits — up to
    /// [`OPEN_BUSY_TIMEOUT_MS`] — for a writer in another process (or one
    /// mid-commit in this one) to finish, before giving up with
    /// [`Error::Busy`].
    fn open_shared_lock(
        file: &mut dyn File,
        journal: &mut Option<Box<dyn File>>,
        readonly: bool,
    ) -> Result<()> {
        use crate::vfs::LockLevel;
        crate::util::busy::retry(OPEN_BUSY_TIMEOUT_MS, || {
            file.lock_wait(LockLevel::Shared)?;
            let r = match journal.as_deref_mut() {
                Some(j) if readonly => j
                    .refresh_path()
                    .and_then(|()| Self::refuse_hot_journal(file, j)),
                Some(j) => j.refresh_path().and_then(|()| {
                    // No journal bytes: nothing can be hot (the common fast path).
                    if j.size()? > 0 {
                        Self::recover_hot_journal_locked(file, j)
                    } else {
                        Ok(())
                    }
                }),
                None => Ok(()),
            };
            match r {
                // Drop any escalation recovery took; keep SHARED for the reads.
                Ok(()) => file.unlock(LockLevel::Shared),
                Err(e) => {
                    let _ = file.unlock(LockLevel::Unlocked);
                    Err(e)
                }
            }
        })
    }

    /// `hasHotJournal` and the playback for a deferred open, which holds
    /// `SHARED` on `file` and waits through its own busy handler: steps 2–3
    /// of [`open_shared_lock`](Self::open_shared_lock), back to `SHARED`
    /// after. [`Error::Busy`] while another connection reads (the playback
    /// needs `EXCLUSIVE`).
    /// `hasHotJournal` for a read-only connection, which cannot roll a hot
    /// journal back: `SQLITE_READONLY_ROLLBACK` when `journal` is hot — it
    /// starts with a non-zero byte, the database is not empty, and no live
    /// writer holds `RESERVED` (whose transaction it would be). Called with
    /// `SHARED` held.
    pub(crate) fn refuse_hot_journal(file: &dyn File, journal: &dyn File) -> Result<()> {
        if journal.size()? == 0 || file.check_reserved_lock()? || file.size()? == 0 {
            return Ok(());
        }
        let mut first = [0u8; 1];
        journal.read_exact_at(&mut first, 0)?;
        if first[0] == 0 {
            return Ok(());
        }
        Err(Error::ReadOnlyCode(SQLITE_READONLY_ROLLBACK))
    }

    pub(crate) fn recover_hot_journal(file: &mut dyn File, journal: &mut dyn File) -> Result<()> {
        Self::recover_hot_journal_locked(file, journal)?;
        file.unlock(crate::vfs::LockLevel::Shared)
    }

    /// Steps 2–3 of [`open_shared_lock`](Self::open_shared_lock), run under
    /// the `SHARED` lock (so the wrapper can release it on every path).
    fn recover_hot_journal_locked(file: &mut dyn File, journal: &mut dyn File) -> Result<()> {
        use crate::vfs::LockLevel;
        // A live RESERVED holder means the journal belongs to an in-progress
        // transaction: not hot, leave it alone (`hasHotJournal`'s
        // `sqlite3OsCheckReservedLock` gate).
        if file.check_reserved_lock()? {
            return Ok(());
        }
        // A journal next to a zero-length database is a remnant of a prior
        // database with the same name (or an aborted initial transaction):
        // discard it rather than play it back, under a transient RESERVED so a
        // concurrent opener does not race the discard. A refused lock simply
        // leaves the journal for the next opener, like sqlite's benign path.
        if file.size()? == 0 {
            if file.lock(LockLevel::Reserved).is_ok() {
                journal.truncate(0)?;
            }
            return Ok(());
        }
        // Hot only if the journal actually starts with a non-zero byte (a zeroed
        // header — journal_mode=PERSIST leftovers — is not hot and must not
        // trigger the EXCLUSIVE escalation).
        let mut first = [0u8; 1];
        journal.read_exact_at(&mut first, 0)?;
        if first[0] == 0 {
            return Ok(());
        }
        // Upgrade straight to EXCLUSIVE (never RESERVED on the way) and roll the
        // journal back. `recover` re-validates the header under the lock, so a
        // false positive here is handled the way sqlite handles ticket #3883.
        file.lock(LockLevel::Exclusive)?;
        Self::recover(file, journal)
    }

    /// Replay a hot SQLite-format journal onto `file`, restoring the pre-commit
    /// state, then clear it.
    ///
    /// Mirrors SQLite's hot-journal recovery: validate the header magic, read the
    /// initial page count / sector size / page size, then play back each page
    /// record (page number, original content, checksum) into the database file.
    /// Records whose checksum does not match the header nonce are treated as the
    /// torn tail of an interrupted write and stop the replay — everything up to
    /// that point is still rolled back. Finally the database is truncated to its
    /// recorded initial size and the journal is truncated away.
    ///
    /// A journal whose record count is `0` (or whose magic is absent) is not hot
    /// and is ignored. When a segment's count is `-1`/`0xFFFFFFFF` (SQLite's
    /// cache-spill sentinel) or otherwise larger than the remaining file, recovery
    /// reads records until the next segment header or end of file.
    ///
    /// SQLite may append **multiple journal segments** (each a sector-aligned
    /// header followed by its records) when the page cache spills mid-transaction;
    /// every segment shares the same page size and sector size, but carries its
    /// own record count and checksum nonce. Recovery walks each segment in turn,
    /// playing every valid record back, so a large interrupted transaction is
    /// fully rolled back.
    fn recover(file: &mut dyn File, journal: &mut dyn File) -> Result<()> {
        let jsize = journal.size()?;
        if jsize < JOURNAL_SECTOR {
            return Ok(()); // too small to hold a header: nothing to do
        }
        // Read the first header to learn the geometry and the original db size.
        let mut hdr = [0u8; JOURNAL_HDR_FIELDS];
        journal.read_exact_at(&mut hdr, 0)?;
        if hdr[0..8] != JOURNAL_MAGIC {
            return Ok(()); // not a SQLite journal (or zeroed/persist-invalidated)
        }
        let orig_pages = be32(&hdr, 16);
        let sector = be32(&hdr, 20) as u64;
        cov!();
        let page_size = be32(&hdr, 24) as u64;
        if !(512..=65536).contains(&page_size) || !page_size.is_power_of_two() || sector == 0 {
            return Ok(()); // bogus geometry: not a journal we can trust
        }
        // The first segment must carry at least one record to be hot.
        if be32(&hdr, 8) == 0 {
            return Ok(());
        }

        let rec_len = 4 + page_size + 4;
        let mut seg_off = 0u64;
        let mut played_any = false;
        // Walk each journal segment (header + records), sector-aligned.
        while seg_off + JOURNAL_HDR_FIELDS as u64 <= jsize {
            let mut sh = [0u8; JOURNAL_HDR_FIELDS];
            journal.read_exact_at(&mut sh, seg_off)?;
            if sh[0..8] != JOURNAL_MAGIC {
                break; // no further segment
            }
            let nrec = be32(&sh, 8);
            let nonce = be32(&sh, 12);
            // Records begin on the sector boundary after this segment's header.
            let recs_start = seg_off + sector;
            if recs_start > jsize {
                break;
            }
            let avail = (jsize - recs_start) / rec_len;
            // -1/over-large count ⇒ read all that fit before the next thing.
            let want = if nrec as u64 > avail {
                avail
            } else {
                nrec as u64
            };
            let mut off = recs_start;
            let mut played = 0u64;
            for _ in 0..want {
                let mut nb = [0u8; 4];
                journal.read_exact_at(&mut nb, off)?;
                let n = u32::from_be_bytes(nb);
                let mut buf = vec![0u8; page_size as usize];
                journal.read_exact_at(&mut buf, off + 4)?;
                let mut cb = [0u8; 4];
                journal.read_exact_at(&mut cb, off + 4 + page_size)?;
                // A mismatched checksum (or a zero page number) marks the torn
                // tail of an interrupted write: stop here, having rolled back the
                // valid prefix, exactly as SQLite does.
                if n == 0 || u32::from_be_bytes(cb) != journal_page_checksum(nonce, &buf) {
                    break;
                }
                file.write_all_at(&buf, (n as u64 - 1) * page_size)?;
                played_any = true;
                played += 1;
                off += rec_len;
            }
            // Advance to the next segment: past the records, padded up to the
            // next sector boundary. If this segment was truncated early (torn
            // tail) there can be no further valid segment.
            if played < want {
                break;
            }
            let consumed = recs_start + played * rec_len;
            let next = consumed.div_ceil(sector) * sector;
            if next <= seg_off {
                break; // no forward progress: avoid looping
            }
            seg_off = next;
        }

        if !played_any {
            return Ok(());
        }
        // Restore the original length, discarding pages appended by the aborted tx.
        file.truncate(orig_pages as u64 * page_size)?;
        file.sync()?;
        // The rolled-back journal is finalized in the default (DELETE) mode.
        if !journal.delete_self()? {
            journal.truncate(0)?;
            journal.sync()?;
        }
        Ok(())
    }
}

impl Drop for WritePager {
    fn drop(&mut self) {
        self.close_wal_if_last();
    }
}

impl PageSource for WritePager {
    fn vtab_store(&self) -> Option<&VtabStore> {
        Some(&self.vtab_store)
    }
    fn page(&self, number: u32) -> Result<Page> {
        Ok(Page::from_rc(number, self.read_page_rc(number)?))
    }
    #[inline]
    fn page_in_range(&self, number: u32) -> Result<Option<Page>> {
        // `page_count` without the dynamic call, for the usual pager.
        let max = if self.shared_view.is_none() && self.wal.get().is_none() {
            self.page_count.get()
        } else {
            PageSource::page_count(self)
        };
        if number == 0 || number > max {
            return Ok(None);
        }
        Ok(Some(Page::from_rc(number, self.read_page_rc(number)?)))
    }
    fn header(&self) -> &DatabaseHeader {
        &self.header
    }
    fn refresh_commit_view(&self) {
        use crate::vfs::LockLevel;
        // In rollback mode the change counter is read afresh anyway; only a
        // switch into WAL mode (which opens the log) needs following, and
        // only a pager with a `-wal` can make it.
        if self.wal.get().is_none() && self.wal_file.is_none() {
            return;
        }
        if self.held.get() != LockLevel::Unlocked
            || self
                .wal
                .get()
                .is_some_and(|w| w.registered_mark.get().is_some())
        {
            return;
        }
        // Taking SHARED from none follows another process's commits into
        // the wal-index (and another connection's switch into WAL mode);
        // the statement-start refresh then adopts them.
        if self.lock_shared_checked().is_ok() {
            self.revalidate_read_cache();
            let _ = self.file.unlock(LockLevel::Unlocked);
            self.held.set(LockLevel::Unlocked);
        }
    }
    fn commit_token(&self) -> u64 {
        match self.wal.get() {
            // The snapshot this connection reads, in the terms of the
            // wal-index header: a commit moves `mx_frame`, a restart the
            // generation and the salts.
            Some(w) => {
                let snap = w.snapshot.get();
                let salt = w.index.with(|ix| ix.salt());
                let mut h = snap.generation.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                h ^= u64::from(snap.mx_frame);
                h = h.wrapping_mul(0x0100_0000_01b3) ^ u64::from_be_bytes(salt);
                // Keep it apart from a rollback-mode change counter.
                h | 1 << 63
            }
            None => {
                let p1 = self.page(1).ok();
                p1.as_ref()
                    .and_then(|pg| pg.data().get(24..28))
                    .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
                    .unwrap_or(self.header.change_counter)
                    .into()
            }
        }
    }
    fn staged_header(&self) -> Option<&DatabaseHeader> {
        // Page 1 keeps the old header until `commit` re-stamps it.
        (!self.overlay.is_empty()).then_some(&self.header)
    }
    fn usable_size(&self) -> usize {
        self.header.usable_size() as usize
    }
    fn is_unwritten(&self) -> bool {
        // The connection commits the page 1 of a database it creates with
        // the change counter 0 (`newDatabase` leaves it 0); the commit of a
        // write transaction (which stages page 1, as `newDatabase` does)
        // advances it.
        self.overlay.is_empty() && self.committed_header.change_counter == 0 && self.is_pristine()
    }
    fn page_count(&self) -> u32 {
        // In WAL mode, reads see the snapshot's page count (which a sibling's
        // commit may have advanced beyond this connection's own logical count).
        // While a write transaction is staged (overlay non-empty) the logical
        // count is authoritative — the writer is mid-transaction over its own
        // pages. Outside WAL, the logical count as before.
        if self.overlay.is_empty()
            && let Some(n) = self.shared_view.as_ref().and_then(|v| v.page_count())
        {
            return n;
        }
        match self.wal.get() {
            Some(w) if self.overlay.is_empty() => logical_page_count(&self.header, w.db_size.get()),
            _ => self.page_count.get(),
        }
    }
    fn revalidate_cache(&self) {
        self.revalidate_read_cache();
    }
    fn page_epoch(&self) -> Option<(u64, u64)> {
        // Another connection's uncommitted pages (shared cache) change
        // without this pager knowing; pages read from a file nobody holds a
        // lock or coherency token on may change under it.
        if self.shared_view.is_some()
            || (self.wal.get().is_none()
                && self.held.get() < crate::vfs::LockLevel::Reserved
                && self.read_cache_token.get().is_none())
        {
            return None;
        }
        Some((self.overlay.generation(), self.epoch.get()))
    }
    #[inline(always)]
    fn btree_epoch(&self, root: u32) -> Option<[u64; 3]> {
        if self.shared_view.is_some()
            || (self.wal.get().is_none()
                && self.held.get() < crate::vfs::LockLevel::Reserved
                && self.read_cache_token.get().is_none())
        {
            return None;
        }
        let g = self.overlay.generation();
        let r = self.root_gens[root as usize % ROOT_GENS];
        Some([g.wrapping_sub(self.attributed), self.epoch.get(), r])
    }
    fn max_page_count(&self, mx_page: u32) -> Option<u32> {
        Some(self.set_max_page_count(mx_page))
    }
    fn wal_opens(&self) -> u64 {
        self.wal_opens.get()
    }
}

/// A parsed, checksum-valid `-wal` header.
struct WalHeader {
    salt: [u8; 8],
    ckpt_seq: u32,
    big_end: bool,
    /// The header checksum — the seed of the first frame's running checksum.
    cksum: (u32, u32),
}

/// A fresh `-wal` header — `sqlite3WalFrames`'s `iFrame==0` branch: magic
/// (native-endian checksum bit), format 3007000, page size, checkpoint
/// sequence, salts and the header checksum, which is returned too (the seed
/// of the first frame's running checksum).
fn wal_header(page_size: usize, ckpt_seq: u32, salt: [u8; 8]) -> ([u8; WAL_HDR_LEN], (u32, u32)) {
    let big_end = super::wal::NATIVE_BIG_ENDIAN;
    let mut hdr = [0u8; WAL_HDR_LEN];
    hdr[0..4].copy_from_slice(&(WAL_MAGIC | big_end as u32).to_be_bytes());
    hdr[4..8].copy_from_slice(&3_007_000u32.to_be_bytes()); // format version
    hdr[8..12].copy_from_slice(&(page_size as u32).to_be_bytes());
    hdr[12..16].copy_from_slice(&ckpt_seq.to_be_bytes());
    hdr[16..24].copy_from_slice(&salt);
    let (h0, h1) = super::wal::checksum(big_end, 0, 0, &hdr[0..24]);
    hdr[24..28].copy_from_slice(&h0.to_be_bytes());
    hdr[28..32].copy_from_slice(&h1.to_be_bytes());
    (hdr, (h0, h1))
}

/// Read and validate the `-wal` header (`None` when there is no usable log:
/// too short, bad magic, another page size, or a bad header checksum).
fn read_wal_header(wal: &dyn File, size: u64, page_size: usize) -> Result<Option<WalHeader>> {
    if size < WAL_HDR_LEN as u64 {
        return Ok(None);
    }
    let mut hdr = [0u8; WAL_HDR_LEN];
    wal.read_exact_at(&mut hdr, 0)?;
    let magic = be32(&hdr, 0);
    if magic & 0xFFFF_FFFE != WAL_MAGIC || be32(&hdr, 8) as usize != page_size {
        return Ok(None);
    }
    let big_end = magic & 1 == 1;
    let (h0, h1) = super::wal::checksum(big_end, 0, 0, &hdr[0..24]);
    if h0 != be32(&hdr, 24) || h1 != be32(&hdr, 28) {
        return Ok(None);
    }
    let mut salt = [0u8; 8];
    salt.copy_from_slice(&hdr[16..24]);
    Ok(Some(WalHeader {
        salt,
        ckpt_seq: be32(&hdr, 12),
        big_end,
        cksum: (h0, h1),
    }))
}

/// The committed frames of the `-wal` from byte `off` on, continuing the
/// running checksum `seed`: every frame up to the last commit frame whose salt
/// and checksum chain are valid (a torn or uncommitted tail is left out), each
/// as `(page, commit_db_size, data, next offset, running checksum)`.
fn scan_wal_frames(
    wal: &dyn File,
    size: u64,
    mut off: u64,
    seed: (u32, u32),
    h: &WalHeader,
    page_size: usize,
) -> Result<Vec<AppendedFrame>> {
    let frame_len = (WAL_FRAME_HDR_LEN + page_size) as u64;
    let (mut s0, mut s1) = seed;
    let mut frames: Vec<AppendedFrame> = Vec::new();
    let mut committed = 0usize;
    let mut buf = vec![0u8; frame_len as usize];
    while off + frame_len <= size {
        wal.read_exact_at(&mut buf, off)?;
        let (fhdr, page) = buf.split_at(WAL_FRAME_HDR_LEN);
        if fhdr[8..16] != h.salt {
            break;
        }
        let (c0, c1) = super::wal::checksum(h.big_end, s0, s1, &fhdr[0..8]);
        let (c0, c1) = super::wal::checksum(h.big_end, c0, c1, page);
        if c0 != be32(fhdr, 16) || c1 != be32(fhdr, 20) {
            break;
        }
        (s0, s1) = (c0, c1);
        off += frame_len;
        let commit = be32(fhdr, 4);
        frames.push((be32(fhdr, 0), commit, page.to_vec(), off, (s0, s1)));
        if commit != 0 {
            committed = frames.len();
        }
    }
    frames.truncate(committed);
    Ok(frames)
}

#[inline]
fn be32(b: &[u8], at: usize) -> u32 {
    u32::from_be_bytes([b[at], b[at + 1], b[at + 2], b[at + 3]])
}

#[inline]
fn put32(b: &mut [u8], at: usize, v: u32) {
    b[at..at + 4].copy_from_slice(&v.to_be_bytes());
}

/// Write an empty table-leaf b-tree header at `offset` within `page`.
fn write_empty_leaf_header(page: &mut [u8], offset: usize, page_size: u32) {
    page[offset] = 0x0d; // leaf table b-tree
    page[offset + 1] = 0; // first freeblock
    page[offset + 2] = 0;
    page[offset + 3] = 0; // num cells = 0
    page[offset + 4] = 0;
    // Cell content area start: top of page (page_size, or 0 if 65536).
    let ccs: u16 = if page_size == 65536 {
        0
    } else {
        page_size as u16
    };
    page[offset + 5] = (ccs >> 8) as u8;
    page[offset + 6] = ccs as u8;
    page[offset + 7] = 0; // fragmented free bytes
}

/// The `SQLITE_CORRUPT` of a b-tree / overflow / freelist walk.
#[cfg_attr(feature = "fuzzcov", track_caller)]
fn corrupt_ptrmap() -> Error {
    crate::fuzzcov::corrupt("database disk image is malformed".into())
}

/// Record `pgno`'s pointer-map entry; a page reached twice (a cycle, or a
/// page shared by two trees / chains / the freelist) is corrupt.
fn want_once(want: &mut BTreeMap<u32, PtrmapEntry>, pgno: u32, ent: PtrmapEntry) -> Result<()> {
    if want.insert(pgno, ent).is_some() {
        return Err(corrupt_ptrmap());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::vfs::{OpenFlags, Vfs, memory::MemoryVfs};

    fn mem_wp() -> WritePager {
        let vfs = MemoryVfs::new();
        let file = vfs.open("db", OpenFlags::READ_WRITE_CREATE).unwrap();
        WritePager::create(file, None, 4096).unwrap()
    }

    #[test]
    fn create_yields_valid_empty_db() {
        let mut wp = mem_wp();
        wp.commit().unwrap();
        // Page 1 parses as a header with one page.
        let p1 = wp.read_page(1).unwrap();
        let h = DatabaseHeader::parse(&p1).unwrap();
        assert_eq!(h.page_size, 4096);
        assert_eq!(h.size_in_pages, 1);
        assert_eq!(p1[100], 0x0d); // empty leaf
    }

    #[test]
    fn auto_vacuum_header_bytes_match_sqlite() {
        // Empirically confirmed against sqlite3 3.50.4: an empty auto-vacuum db
        // sets largest_root_page (offset 52) = 1, with incremental_vacuum
        // (offset 64) = 0 for FULL and = 1 for INCREMENTAL. NONE leaves both 0.
        for (mode, lrp, inc, reported) in [
            (AutoVacuum::None, 0u32, 0u32, AutoVacuum::None),
            (AutoVacuum::Full, 1, 0, AutoVacuum::Full),
            (AutoVacuum::Incremental, 1, 1, AutoVacuum::Incremental),
        ] {
            let vfs = MemoryVfs::new();
            let file = vfs.open("db", OpenFlags::READ_WRITE_CREATE).unwrap();
            let mut wp = WritePager::create_auto_vacuum(file, None, None, 4096, mode).unwrap();
            wp.commit().unwrap();
            let p1 = wp.read_page(1).unwrap();
            assert_eq!(be32(&p1, 52), lrp, "largest_root_page for {mode:?}");
            assert_eq!(be32(&p1, 64), inc, "incremental_vacuum for {mode:?}");
            // The header round-trips and the mode is reported back.
            let h = DatabaseHeader::parse(&p1).unwrap();
            assert_eq!(h.largest_root_page, lrp);
            assert_eq!(h.incremental_vacuum, inc);
            assert_eq!(wp.auto_vacuum(), reported);
            // And a reopen still reports the mode.
            let file = vfs.open("db", OpenFlags::READ_WRITE).unwrap();
            let wp2 = WritePager::open(file, None).unwrap();
            assert_eq!(wp2.auto_vacuum(), reported);
        }
    }

    #[test]
    fn allocate_and_readback() {
        let mut wp = mem_wp();
        let n = wp.allocate_page().unwrap();
        assert_eq!(n, 2);
        let mut img = vec![0u8; 4096];
        img[0] = 0x0d;
        wp.write_page(n, img).unwrap();
        wp.commit().unwrap();
        assert_eq!(wp.page_count(), 2);
        assert_eq!(wp.read_page(2).unwrap()[0], 0x0d);
    }

    #[test]
    fn rollback_discards_overlay() {
        let mut wp = mem_wp();
        wp.commit().unwrap(); // establish baseline (1 page)
        wp.allocate_page().unwrap();
        wp.rollback();
        assert_eq!(wp.page_count(), 1);
    }

    #[test]
    fn journal_recovery_restores_originals() {
        // Simulate a crash: write a journal, corrupt the file, then recover.
        let vfs = MemoryVfs::new();
        {
            let file = vfs.open("db", OpenFlags::READ_WRITE_CREATE).unwrap();
            let jf = vfs
                .open("db-journal", OpenFlags::READ_WRITE_CREATE)
                .unwrap();
            let mut wp = WritePager::create(file, Some(jf), 4096).unwrap();
            wp.commit().unwrap(); // 1-page db on disk, journal cleared
        }
        // Manually craft a SQLite-format journal as if a commit had begun: save
        // page 1's original content with a valid header + checksum.
        let orig_p1 = {
            let f = vfs.open("db", OpenFlags::READ_ONLY).unwrap();
            let mut b = vec![0u8; 4096];
            f.read_exact_at(&mut b, 0).unwrap();
            b
        };
        {
            let mut j = vfs.open("db-journal", OpenFlags::READ_WRITE).unwrap();
            let nonce = 0x1234_5678u32;
            let mut hdr = vec![0u8; JOURNAL_SECTOR as usize];
            hdr[0..8].copy_from_slice(&JOURNAL_MAGIC);
            hdr[8..12].copy_from_slice(&1u32.to_be_bytes()); // nrec
            hdr[12..16].copy_from_slice(&nonce.to_be_bytes());
            hdr[16..20].copy_from_slice(&1u32.to_be_bytes()); // orig pages
            hdr[20..24].copy_from_slice(&(JOURNAL_SECTOR as u32).to_be_bytes());
            hdr[24..28].copy_from_slice(&4096u32.to_be_bytes());
            j.write_all_at(&hdr, 0).unwrap();
            let mut off = JOURNAL_SECTOR;
            j.write_all_at(&1u32.to_be_bytes(), off).unwrap();
            off += 4;
            j.write_all_at(&orig_p1, off).unwrap();
            off += 4096;
            let cksum = journal_page_checksum(nonce, &orig_p1);
            j.write_all_at(&cksum.to_be_bytes(), off).unwrap();
            j.sync().unwrap();
        }
        // Corrupt the live file.
        {
            let mut f = vfs.open("db", OpenFlags::READ_WRITE).unwrap();
            f.write_all_at(&[0xFFu8; 16], 0).unwrap();
        }
        // Reopen: recovery should restore page 1 from the journal.
        let file = vfs.open("db", OpenFlags::READ_WRITE).unwrap();
        let jf = vfs.open("db-journal", OpenFlags::READ_WRITE).unwrap();
        let wp = WritePager::open(file, Some(jf)).unwrap();
        assert_eq!(wp.read_page(1).unwrap(), orig_p1);
    }

    /// A multi-segment journal (two sector-aligned headers, each with its own
    /// records and nonce) is fully played back — covering SQLite's cache-spill
    /// layout.
    #[test]
    fn multi_segment_journal_recovery() {
        let vfs = MemoryVfs::new();
        // Baseline 3-page db.
        {
            let file = vfs.open("db", OpenFlags::READ_WRITE_CREATE).unwrap();
            let jf = vfs
                .open("db-journal", OpenFlags::READ_WRITE_CREATE)
                .unwrap();
            let mut wp = WritePager::create(file, Some(jf), 4096).unwrap();
            for _ in 0..2 {
                let p = wp.allocate_page().unwrap();
                let mut b = vec![0u8; 4096];
                b[0] = 0x0d;
                wp.write_page(p, b).unwrap();
            }
            wp.commit().unwrap();
        }
        // Originals to restore.
        let originals: Vec<(u32, Vec<u8>)> = (1u32..=3)
            .map(|n| {
                let f = vfs.open("db", OpenFlags::READ_ONLY).unwrap();
                let mut b = vec![0u8; 4096];
                f.read_exact_at(&mut b, (n as u64 - 1) * 4096).unwrap();
                (n, b)
            })
            .collect();
        // Mutate the live file so recovery has something to undo.
        {
            let mut f = vfs.open("db", OpenFlags::READ_WRITE).unwrap();
            for n in 1u32..=3 {
                f.write_all_at(&[0xAA; 64], (n as u64 - 1) * 4096).unwrap();
            }
        }
        // Build a two-segment journal: segment A saves pages 1,2; segment B
        // (its own header on the next sector boundary) saves page 3.
        let write_seg =
            |buf: &mut Vec<u8>, base: u64, nonce: u32, recs: &[(u32, &Vec<u8>)], orig: u32| {
                let mut hdr = vec![0u8; JOURNAL_SECTOR as usize];
                hdr[0..8].copy_from_slice(&JOURNAL_MAGIC);
                hdr[8..12].copy_from_slice(&(recs.len() as u32).to_be_bytes());
                hdr[12..16].copy_from_slice(&nonce.to_be_bytes());
                hdr[16..20].copy_from_slice(&orig.to_be_bytes());
                hdr[20..24].copy_from_slice(&(JOURNAL_SECTOR as u32).to_be_bytes());
                hdr[24..28].copy_from_slice(&4096u32.to_be_bytes());
                let need = (base + JOURNAL_SECTOR) as usize;
                if buf.len() < need {
                    buf.resize(need, 0);
                }
                buf[base as usize..need].copy_from_slice(&hdr);
                for (n, data) in recs {
                    buf.extend_from_slice(&n.to_be_bytes());
                    buf.extend_from_slice(data);
                    buf.extend_from_slice(&journal_page_checksum(nonce, data).to_be_bytes());
                }
                // Pad up to the next sector boundary so the next header is aligned.
                while !(buf.len() as u64).is_multiple_of(JOURNAL_SECTOR) {
                    buf.push(0);
                }
            };
        let mut jbytes = Vec::new();
        write_seg(
            &mut jbytes,
            0,
            0x1111_1111,
            &[(1, &originals[0].1), (2, &originals[1].1)],
            3,
        );
        let seg_b_base = jbytes.len() as u64;
        write_seg(
            &mut jbytes,
            seg_b_base,
            0x2222_2222,
            &[(3, &originals[2].1)],
            3,
        );
        {
            let mut j = vfs.open("db-journal", OpenFlags::READ_WRITE).unwrap();
            j.truncate(0).unwrap();
            j.write_all_at(&jbytes, 0).unwrap();
            j.sync().unwrap();
        }
        // Recover and assert all three pages were restored.
        let file = vfs.open("db", OpenFlags::READ_WRITE).unwrap();
        let jf = vfs.open("db-journal", OpenFlags::READ_WRITE).unwrap();
        let wp = WritePager::open(file, Some(jf)).unwrap();
        for (n, data) in &originals {
            assert_eq!(&wp.read_page(*n).unwrap(), data, "page {n} restored");
        }
    }
}
