//! Shared-cache in-memory databases (`file:name?mode=memory&cache=shared`).
//!
//! Several connections opened on one [`SharedCache`] see the same in-memory
//! database. As in SQLite's shared-cache mode, they do not use file locks
//! against each other; access is coordinated by **table-level locks** with
//! SQLite's observable rules (btree.c `querySharedCacheTableLock` /
//! `sqlite3BtreeBeginTrans`):
//!
//! * at most one connection has a write transaction open at a time; another
//!   connection's write fails with `database table is locked`
//!   ([`Error::Locked`], `SQLITE_LOCKED_SHAREDCACHE`);
//! * a connection writing a table holds a write lock on it until its
//!   transaction ends; other connections reading that table fail with
//!   `database table is locked: <table>` — unless they set
//!   `PRAGMA read_uncommitted = 1`;
//! * a connection inside an explicit transaction holds read locks on the
//!   tables it has read until the transaction ends; another connection writing
//!   one of them fails with `database table is locked: <table>`;
//! * a schema change (DDL) locks the schema: other connections then fail with
//!   `database schema is locked: main` until the change commits;
//! * committed data is visible to every connection.
//!
//! Like SQLite's single `BtShared` page cache, the connections share their
//! pages: the connection holding the write transaction publishes its
//! uncommitted pages at each statement boundary, and every other connection
//! reads through them (see [`crate::pager::SharedPageView`]). The table locks
//! keep ordinary readers off the tables being written, so only a
//! `PRAGMA read_uncommitted = 1` reader — which skips the read locks —
//! observes uncommitted rows (a *dirty read*), exactly as in SQLite.
//!
//! The schema is shared the same way: every statement — including a `&self`
//! [`query`](Connection::query) — first re-checks the schema cookie and
//! re-reads the catalog when another connection changed it.

use super::{Backend, Connection, Statement};
use crate::error::{Error, Result};
use crate::pager::SharedPageView;
use crate::vfs::memory::MemoryVfs;
use alloc::collections::BTreeMap;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

/// The schema table's lock name (SQLite locks root page 1).
const SCHEMA: &str = "sqlite_master";

struct Inner {
    vfs: MemoryVfs,
    next_id: Cell<u64>,
    /// The connection with the open write transaction, if any.
    writer: Cell<Option<u64>>,
    /// Table locks: `(connection, lower-cased table, is_write)`.
    locks: RefCell<Vec<(u64, String, bool)>>,
    /// The writing connection's uncommitted pages, as of its last statement.
    dirty: RefCell<Option<Dirty>>,
}

/// The uncommitted state of the shared page cache.
struct Dirty {
    /// The connection that staged it (it reads its own pager instead).
    owner: u64,
    pages: BTreeMap<u32, Rc<Vec<u8>>>,
    page_count: u32,
}

/// One connection's view of the shared page cache's uncommitted pages.
struct View {
    inner: Rc<Inner>,
    id: u64,
}

impl View {
    fn with<R>(&self, f: impl FnOnce(&Dirty) -> Option<R>) -> Option<R> {
        match &*self.inner.dirty.borrow() {
            Some(d) if d.owner != self.id => f(d),
            _ => None,
        }
    }
}

impl SharedPageView for View {
    fn page(&self, number: u32) -> Option<Rc<Vec<u8>>> {
        self.with(|d| d.pages.get(&number).cloned())
    }
    fn page_count(&self) -> Option<u32> {
        self.with(|d| Some(d.page_count))
    }
}

/// A shared-cache in-memory database: every [`Connection`] opened on it with
/// [`Connection::open_shared`] sees the same data, with SQLite's shared-cache
/// table locking between them (see [`Error::Locked`]). The database lives as
/// long as any handle or connection on it.
///
/// ```
/// use graphitesql::{Connection, Error, SharedCache};
/// let cache = SharedCache::new();
/// let mut a = Connection::open_shared(&cache).unwrap();
/// let mut b = Connection::open_shared(&cache).unwrap();
/// a.execute("CREATE TABLE t(x)").unwrap();
/// a.execute("BEGIN").unwrap();
/// a.execute("INSERT INTO t VALUES (1)").unwrap();
/// // `a` holds the write transaction: `b` can neither write nor read `t`.
/// assert!(matches!(b.execute("INSERT INTO t VALUES (2)"), Err(Error::Locked(_))));
/// assert!(matches!(b.query("SELECT * FROM t"), Err(Error::Locked(_))));
/// a.execute("COMMIT").unwrap();
/// assert_eq!(b.query("SELECT count(*) FROM t").unwrap().rows[0][0],
///            graphitesql::Value::Integer(1));
/// ```
#[derive(Clone)]
pub struct SharedCache {
    inner: Rc<Inner>,
}

impl core::fmt::Debug for SharedCache {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SharedCache")
            .field("connections", &(Rc::strong_count(&self.inner) - 1))
            .finish()
    }
}

impl Default for SharedCache {
    fn default() -> Self {
        Self::new()
    }
}

impl SharedCache {
    /// Create a new, empty shared-cache in-memory database.
    pub fn new() -> SharedCache {
        SharedCache {
            inner: Rc::new(Inner {
                vfs: MemoryVfs::new_unlocked(),
                next_id: Cell::new(1),
                writer: Cell::new(None),
                locks: RefCell::new(Vec::new()),
                dirty: RefCell::new(None),
            }),
        }
    }
}

/// A connection's membership in a shared cache.
pub(super) struct Member {
    inner: Rc<Inner>,
    id: u64,
    /// The schema cookie this connection's catalog was read at.
    cookie: Cell<u32>,
    /// How many of this connection's statements are running stepped one
    /// row at a time (`db->nVdbeRead`): their table locks are held until
    /// the last one ends, in autocommit mode too.
    reads: Cell<u32>,
}

impl Drop for Member {
    fn drop(&mut self) {
        self.release();
    }
}

fn locked(msg: String) -> Error {
    Error::Locked(msg)
}

impl Member {
    fn release(&self) {
        if self.inner.writer.get() == Some(self.id) {
            self.inner.writer.set(None);
        }
        let mut dirty = self.inner.dirty.borrow_mut();
        if dirty.as_ref().is_some_and(|d| d.owner == self.id) {
            *dirty = None;
        }
        drop(dirty);
        self.inner
            .locks
            .borrow_mut()
            .retain(|(c, _, _)| *c != self.id);
    }

    fn other_holds(&self, table: &str, write_only: bool) -> bool {
        self.inner
            .locks
            .borrow()
            .iter()
            .any(|(c, t, w)| *c != self.id && t == table && (*w || !write_only))
    }

    /// Take the shared cache's write transaction and a write lock on
    /// `target` (a lower-cased table name, or the schema).
    fn lock_write(&self, target: String) -> Result<()> {
        // One write transaction per shared cache (sqlite3BtreeBeginTrans).
        match self.inner.writer.get() {
            Some(w) if w != self.id => return Err(locked("database table is locked".into())),
            _ => {}
        }
        if self.other_holds(&target, false) {
            return Err(locked(alloc::format!("database table is locked: {target}")));
        }
        self.inner.writer.set(Some(self.id));
        self.add_lock(target, true);
        Ok(())
    }

    /// The read check for `table`: fail if another connection has it (or
    /// the schema) write-locked; inside a transaction (`!autocommit`), take
    /// a read lock. `read_uncommitted` skips the table check.
    fn lock_read(&self, table: &str, read_uncommitted: bool, autocommit: bool) -> Result<()> {
        if self.other_holds(SCHEMA, true) {
            return Err(locked("database schema is locked: main".into()));
        }
        if read_uncommitted {
            return Ok(());
        }
        let t = table.to_ascii_lowercase();
        if self.other_holds(&t, true) {
            return Err(locked(alloc::format!("database table is locked: {table}")));
        }
        if !autocommit || self.reads.get() > 0 {
            self.add_lock(t, false);
            self.add_lock(String::from(SCHEMA), false);
        }
        Ok(())
    }

    /// `btreeEndTransaction` while other statements of the connection still
    /// read (`downgradeAllSharedCacheTableLocks`): the write transaction
    /// ends, its write locks become read locks.
    fn downgrade(&self) {
        if self.inner.writer.get() == Some(self.id) {
            self.inner.writer.set(None);
        }
        let mut dirty = self.inner.dirty.borrow_mut();
        if dirty.as_ref().is_some_and(|d| d.owner == self.id) {
            *dirty = None;
        }
        drop(dirty);
        for l in self.inner.locks.borrow_mut().iter_mut() {
            if l.0 == self.id {
                l.2 = false;
            }
        }
    }

    /// `sqlite3BtreeLockTable` for the VM's `OP_TableLock`: a write lock,
    /// or the read check of [`lock_read`](Self::lock_read).
    pub(super) fn lock_table(
        &self,
        table: &str,
        write: bool,
        read_uncommitted: bool,
        autocommit: bool,
    ) -> Result<()> {
        if write {
            self.lock_write(table.to_ascii_lowercase())
        } else {
            self.lock_read(table, read_uncommitted, autocommit)
        }
    }

    fn add_lock(&self, table: String, write: bool) {
        let mut locks = self.inner.locks.borrow_mut();
        if let Some(l) = locks
            .iter_mut()
            .find(|(c, t, _)| *c == self.id && *t == table)
        {
            l.2 |= write;
        } else {
            locks.push((self.id, table, write));
        }
    }
}

impl Connection {
    /// Open a connection to the shared-cache in-memory database `cache` (see
    /// [`SharedCache`]).
    pub fn open_shared(cache: &SharedCache) -> Result<Connection> {
        let vfs = &cache.inner.vfs;
        let fresh = !crate::vfs::Vfs::exists(vfs, "main")?;
        let mut c = if fresh {
            Connection::create_vfs(vfs, "main", 4096)?
        } else {
            Connection::open_vfs(vfs, "main")?
        };
        c.main_file = String::new();
        let id = cache.inner.next_id.get();
        cache.inner.next_id.set(id + 1);
        if let Backend::Write(w) = &mut *c.backend {
            w.set_shared_view(Some(Rc::new(View {
                inner: cache.inner.clone(),
                id,
            })));
        }
        let cookie = c.live_schema_cookie();
        c.shared_cache = Some(Member {
            inner: cache.inner.clone(),
            id,
            cookie: Cell::new(cookie),
            reads: Cell::new(0),
        });
        Ok(c)
    }

    /// Open a connection to the process-wide (per thread) shared-cache
    /// in-memory database called `name` — what SQLite opens for the URI
    /// `file:<name>?mode=memory&cache=shared` (and `file::memory:?cache=shared`
    /// for the name `:memory:`). The database is created on first use and
    /// lives while any connection to it is open.
    #[cfg(feature = "std")]
    #[cfg_attr(docsrs, doc(cfg(feature = "std")))]
    pub fn open_shared_memory(name: &str) -> Result<Connection> {
        use alloc::collections::BTreeMap;
        use alloc::rc::Weak;
        std::thread_local! {
            static REGISTRY: RefCell<BTreeMap<String, Weak<Inner>>> =
                const { RefCell::new(BTreeMap::new()) };
        }
        let cache = REGISTRY.with(|r| {
            let mut r = r.borrow_mut();
            r.retain(|_, w| w.strong_count() > 0);
            match r.get(name).and_then(Weak::upgrade) {
                Some(inner) => SharedCache { inner },
                None => {
                    let c = SharedCache::new();
                    r.insert(String::from(name), Rc::downgrade(&c.inner));
                    c
                }
            }
        });
        Connection::open_shared(&cache)
    }

    /// The schema cookie as it stands in the database now (page 1, read through
    /// the pager after a statement-boundary revalidation, so another
    /// connection's committed schema change is seen).
    fn live_schema_cookie(&self) -> u32 {
        self.revalidate_read_caches();
        self.backend
            .source()
            .page(1)
            .ok()
            .and_then(|p| {
                p.data()
                    .get(40..44)
                    .map(|b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
            })
            .unwrap_or(0)
    }

    /// Re-read this connection's schema catalog from the database — picking up
    /// tables, indexes, views and triggers another connection created or
    /// dropped since this connection last loaded it (SQLite does this
    /// automatically by re-preparing on `SQLITE_SCHEMA`).
    ///
    /// Connections on a [`SharedCache`] do it automatically at the start of
    /// every statement, [`query`](Self::query) included. A no-op inside an
    /// open transaction. Returns whether the catalog was reloaded.
    ///
    /// # Errors
    /// I/O or corruption errors reading `sqlite_schema`.
    pub fn refresh_schema(&mut self) -> Result<bool> {
        if !self.is_autocommit() {
            return Ok(false);
        }
        let live = self.live_schema_cookie();
        if let Some(m) = &self.shared_cache {
            if m.cookie.get() == live {
                return Ok(false);
            }
            m.cookie.set(live);
        }
        self.schema = crate::schema::Schema::read(self.backend.source())?;
        Ok(true)
    }

    /// The `&self` form of [`refresh_schema`](Self::refresh_schema), run before
    /// a read statement on a shared cache: a catalog another connection
    /// changed is superseded in place (see [`Schema::supersede`]).
    ///
    /// [`Schema::supersede`]: crate::schema::Schema::supersede
    pub(super) fn shared_cache_refresh_ref(&self) -> Result<()> {
        let Some(m) = &self.shared_cache else {
            return Ok(());
        };
        if !self.is_autocommit() || self.exec_depth.get() != 0 {
            return Ok(());
        }
        let live = self.live_schema_cookie();
        if m.cookie.get() != live {
            self.schema
                .supersede(crate::schema::Schema::read(self.backend.source())?);
            m.cookie.set(live);
        }
        Ok(())
    }

    /// Note this connection's own schema change (its catalog is current).
    pub(super) fn shared_cache_note_schema(&self) {
        if let Some(m) = &self.shared_cache {
            m.cookie.set(self.live_schema_cookie());
        }
    }

    /// Shared-cache admission for one statement about to run: take the write
    /// transaction and the target's write lock for a writing statement.
    pub(super) fn shared_cache_admit(&self, stmt: &Statement) -> Result<()> {
        if self.shared_cache.is_none() {
            return Ok(());
        }
        // Transaction control never needs the schema (a reader can always end
        // its transaction).
        if !matches!(
            stmt,
            Statement::Begin(_)
                | Statement::Commit
                | Statement::Rollback
                | Statement::Savepoint(_)
                | Statement::Release(_)
                | Statement::RollbackTo(_)
        ) {
            self.shared_cache_schema_check()?;
        }
        let target: Option<String> = match stmt {
            Statement::Insert(s) => Some(s.table.to_ascii_lowercase()),
            Statement::Update(s) => Some(s.table.to_ascii_lowercase()),
            Statement::Delete(s) => Some(s.table.to_ascii_lowercase()),
            Statement::CreateTable(_)
            | Statement::CreateIndex(_)
            | Statement::CreateView(_)
            | Statement::CreateVirtualTable(_)
            | Statement::CreateTrigger(_)
            | Statement::Drop(_)
            | Statement::Alter(_)
            | Statement::Vacuum { .. }
            | Statement::Analyze(_)
            | Statement::Reindex { .. } => Some(String::from(SCHEMA)),
            _ => None,
        };
        match target {
            Some(t) => self.shared_cache_write(t),
            None => Ok(()),
        }
    }

    /// Take the shared cache's write transaction and a write lock on `target`
    /// (a lower-cased table name, or the schema).
    pub(super) fn shared_cache_write(&self, target: String) -> Result<()> {
        match &self.shared_cache {
            Some(m) => m.lock_write(target),
            None => Ok(()),
        }
    }

    /// The VM's `OP_TableLock` (see [`Member::lock_table`]).
    pub(super) fn shared_cache_table_lock(&self, table: &str, write: bool) -> Result<()> {
        match &self.shared_cache {
            Some(m) => m.lock_table(
                table,
                write,
                self.read_uncommitted.get(),
                self.is_autocommit(),
            ),
            None => Ok(()),
        }
    }

    /// Every statement needs the schema: fail while another connection holds
    /// an uncommitted schema change (`database schema is locked: main`).
    pub(super) fn shared_cache_schema_check(&self) -> Result<()> {
        match &self.shared_cache {
            Some(m) if m.other_holds(SCHEMA, true) => {
                Err(locked("database schema is locked: main".into()))
            }
            _ => Ok(()),
        }
    }

    /// Shared-cache read check for `table` (called whenever a statement
    /// resolves a main-schema table): fail if another connection has it (or
    /// the schema) write-locked; inside a transaction, take a read lock.
    pub(super) fn shared_cache_read(&self, table: &str) -> Result<()> {
        match &self.shared_cache {
            Some(m) => m.lock_read(table, self.read_uncommitted.get(), self.is_autocommit()),
            None => Ok(()),
        }
    }

    /// A statement stepped one row at a time starts (`false`: not on a
    /// shared cache): until [`shared_cache_stream_end`](Self::shared_cache_stream_end)
    /// the table locks it takes are held, as SQLite's read transaction
    /// holds them while a statement runs.
    pub(super) fn shared_cache_stream_begin(&self) -> bool {
        match &self.shared_cache {
            Some(m) => {
                m.reads.set(m.reads.get() + 1);
                true
            }
            None => false,
        }
    }

    /// The end of a [`shared_cache_stream_begin`](Self::shared_cache_stream_begin)
    /// statement: the end of a statement.
    pub(super) fn shared_cache_stream_end(&self) {
        if let Some(m) = &self.shared_cache {
            m.reads.set(m.reads.get().saturating_sub(1));
            self.shared_cache_end();
        }
    }

    /// Statement end: outside a transaction every lock is released; a
    /// connection still holding the write transaction publishes its
    /// uncommitted pages to the shared page cache.
    pub(super) fn shared_cache_end(&self) {
        let Some(m) = &self.shared_cache else {
            return;
        };
        if self.exec_depth.get() != 0 {
            return;
        }
        if self.autocommit_due() {
            if m.reads.get() == 0 {
                m.release();
            } else {
                m.downgrade();
            }
        } else if m.inner.writer.get() == Some(m.id)
            && let Backend::Write(w) = &*self.backend
        {
            let (pages, page_count) = w.staged_pages();
            *m.inner.dirty.borrow_mut() = (!pages.is_empty()).then(|| Dirty {
                owner: m.id,
                pages: pages.into_iter().collect(),
                page_count,
            });
        }
    }
}
