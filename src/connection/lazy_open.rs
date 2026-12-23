//! Opening the `main` database lazily, as SQLite does.
//!
//! `sqlite3_open` does not touch the database file: the first statement that
//! needs the schema (or the first transaction) takes the `SHARED` lock, reads
//! the header and the schema, and reports what goes wrong there — `database
//! is locked` while another process holds `PENDING` or `EXCLUSIVE`, `file is
//! not a database` for a file that is not one — under its busy handler. Each
//! later statement tries again.
//!
//! [`Connection::open_vfs`](super::Connection::open_vfs) still opens eagerly
//! when the file can be read right away (the lock is free and the header is
//! valid), which is indistinguishable from a deferred open. Otherwise the
//! connection starts *pending*: its `main` slot holds an empty in-memory
//! placeholder, and [`Connection::ensure_open`] — called where SQLite would
//! first read the database — opens the file then. Statements that never read
//! the database (`PRAGMA busy_timeout`, `BEGIN`, …) run on the placeholder,
//! as they run in SQLite without opening the btree.
//!
//! `ensure_open` runs through `&self` (a `SELECT` may be the first
//! statement), so the opened backend is installed beside the placeholder
//! ([`MainBackend`]) and the catalog through
//! [`Schema::supersede`](crate::schema::Schema::supersede); the next `&mut`
//! access settles it.

use super::{Backend, Connection, deferred_file};
use crate::error::{Error, Result};
use crate::format::header::{DatabaseHeader, HEADER_LEN};
use crate::pager::WritePager;
use crate::schema::Schema;
use crate::sql::ast::Statement;
use crate::vfs::{File, LockLevel, OpenFlags, Vfs};
use alloc::boxed::Box;
use alloc::string::String;
use core::cell::{OnceCell, RefCell};

/// The `main` database slot: the backend, plus the one a pending open
/// installed through `&self` (which wins until the next `&mut` access moves
/// it in).
pub(super) struct MainBackend {
    base: Backend,
    opened: OnceCell<Box<Backend>>,
}

impl MainBackend {
    pub(super) fn new(base: Backend) -> MainBackend {
        MainBackend {
            base,
            opened: OnceCell::new(),
        }
    }
}

impl core::ops::Deref for MainBackend {
    type Target = Backend;
    #[inline]
    fn deref(&self) -> &Backend {
        match self.opened.get() {
            Some(b) => b,
            None => &self.base,
        }
    }
}

impl core::ops::DerefMut for MainBackend {
    #[inline]
    fn deref_mut(&mut self) -> &mut Backend {
        if let Some(b) = self.opened.take() {
            self.base = *b;
        }
        &mut self.base
    }
}

/// The files of a `main` database not opened yet.
pub(super) struct PendingFiles {
    main: Box<dyn File>,
    journal: Option<Box<dyn File>>,
    wal: Option<Box<dyn File>>,
}

/// The state of a deferred open.
#[derive(Default)]
pub(super) enum PendingOpen {
    /// Open (or never deferred).
    #[default]
    Done,
    /// Not opened yet: the next [`Connection::ensure_open`] tries.
    Waiting(Box<PendingFiles>),
    /// The open failed after the files were handed to the pager: every
    /// statement reports this.
    Failed(Error),
}

/// `SQLITE_NOTADB`.
fn not_a_database() -> Error {
    Error::Error(String::from("file is not a database"))
}

/// Take `SHARED` on `main` (waiting up to `timeout_ms` for a writer in
/// another process) and check that it holds a database header. On success
/// the lock is kept, for the pager's open; on failure it is released.
fn lock_and_check(main: &dyn File, timeout_ms: i64) -> Result<()> {
    crate::util::busy::retry(timeout_ms, || main.lock(LockLevel::Shared))?;
    let r = (|| {
        let size = main.size()?;
        if size < HEADER_LEN as u64 {
            // `lockBtree`: a file shorter than a page holds no database
            // the pager could read (an empty one is opened as new).
            return if size == 0 {
                Ok(())
            } else {
                Err(not_a_database())
            };
        }
        let mut head = [0u8; HEADER_LEN];
        main.read_exact_at(&mut head, 0)?;
        DatabaseHeader::parse(&head).map_err(|_| not_a_database())?;
        Ok(())
    })();
    if r.is_err() {
        let _ = main.unlock(LockLevel::Unlocked);
    }
    r
}

impl Connection {
    /// [`open_vfs`](Self::open_vfs) of a non-empty file: open it now when
    /// that does not wait (and the header is a database's), else defer the
    /// open to the first statement that needs it.
    pub(super) fn open_vfs_lazy(
        vfs: &dyn Vfs,
        path: &str,
        main: Box<dyn File>,
    ) -> Result<Connection> {
        let journal = vfs.open_companion(&super::journal_path(path))?;
        let wal = vfs.open_companion(&super::wal_path(path))?;
        if lock_and_check(main.as_ref(), 0).is_ok() {
            // (The pager's open re-takes the SHARED lock this holds.)
            let mut c =
                Connection::from_pager(WritePager::open_wal(main, Some(journal), Some(wal))?)?;
            c.main_file = String::from(path);
            return Ok(c);
        }
        let mem = crate::vfs::memory::MemoryVfs::new();
        let placeholder = mem.open("main", OpenFlags::READ_WRITE_CREATE)?;
        let db = deferred_file::fresh_pager(WritePager::create(placeholder, None, 4096)?)?;
        let mut c = Connection::from_pager(db)?;
        c.main_file = String::from(path);
        *c.pending_open.get_mut() = PendingOpen::Waiting(Box::new(PendingFiles {
            main,
            journal: Some(journal),
            wal: Some(wal),
        }));
        Ok(c)
    }

    /// Whether the `main` database is still waiting for its deferred open.
    pub(super) fn open_pending(&self) -> bool {
        !matches!(*self.pending_open.borrow(), PendingOpen::Done)
    }

    /// Open the `main` database if its open was deferred (see the module
    /// docs): take the lock under the busy handler, read the header and the
    /// schema. Reports `database is locked` or `file is not a database` as
    /// SQLite's first statement does; a later call tries again.
    pub(super) fn ensure_open(&self) -> Result<()> {
        if !self.open_pending() {
            return Ok(());
        }
        let mut st = self.pending_open.borrow_mut();
        let files = match core::mem::take(&mut *st) {
            PendingOpen::Done => return Ok(()),
            PendingOpen::Failed(e) => {
                *st = PendingOpen::Failed(e.clone());
                return Err(e);
            }
            PendingOpen::Waiting(f) => f,
        };
        if let Err(e) = lock_and_check(files.main.as_ref(), self.busy_timeout.get()) {
            *st = PendingOpen::Waiting(files);
            return Err(e);
        }
        let PendingFiles { main, journal, wal } = *files;
        let opened = WritePager::open_wal(main, journal, wal).and_then(|db| {
            db.set_busy_timeout(self.busy_timeout.get());
            let took =
                crate::util::busy::retry(self.busy_timeout.get(), || db.begin_autocommit_read())?;
            let schema = Schema::read(&db);
            if took {
                db.end_autocommit_read();
            }
            Ok((db, schema?))
        });
        let (mut db, schema) = match opened {
            Ok(x) => x,
            Err(e) => {
                *st = PendingOpen::Failed(e.clone());
                return Err(e);
            }
        };
        drop(st);
        db.set_wal_autocheckpoint(self.wal_autocheckpoint.get());
        // The savepoints opened before (they hold nothing: no statement
        // wrote the placeholder) go on with the database.
        if let Backend::Write(w) = &*self.backend {
            for name in w.savepoint_names() {
                db.savepoint(name);
            }
        }
        let _ = self
            .backend
            .opened
            .set(Box::new(Backend::Write(Box::new(db))));
        self.schema.supersede(schema);
        self.stmt_cache.borrow_mut().clear();
        Ok(())
    }
}

/// Whether compiling `stmt` reads the schema (`sqlite3ReadSchema`), so a
/// deferred open happens at its prepare: everything but transaction control
/// and the pragmas without `PragFlg_NeedSchema` (those open at their first
/// `OP_Transaction` on `main`, see [`Connection::ensure_open_for`]).
pub(super) fn reads_schema(stmt: &Statement) -> bool {
    match stmt {
        Statement::Begin(_)
        | Statement::Commit
        | Statement::Rollback
        | Statement::Savepoint(_)
        | Statement::Release(_)
        | Statement::RollbackTo(_)
        | Statement::Vacuum { .. } => false,
        Statement::Explain { stmt, .. } => reads_schema(stmt),
        Statement::Pragma(p) => crate::vm::codegen::pragma::pragma_locate(&p.name)
            // `PragFlg_NeedSchema`.
            .is_some_and(|pn| pn.m_prag_flg & 0x01 != 0),
        _ => true,
    }
}

impl Connection {
    /// A deferred open of `main` happens as a statement that reads the
    /// schema is parsed, before the statement takes any lock (its write
    /// lock must be the opened database's).
    pub(super) fn ensure_open_before(&self, stmt: &Statement) -> Result<()> {
        if self.open_pending() && reads_schema(stmt) {
            self.ensure_open()?;
        }
        Ok(())
    }

    /// The run-time half of the deferred open: a program that begins a
    /// transaction on `main` (`OP_Transaction` with P1 0), or vacuums it,
    /// opens it first.
    pub(super) fn ensure_open_for(&self, prog: &crate::vm::vdbe::Vdbe) -> Result<()> {
        if self.open_pending()
            && prog.a_op.iter().any(|op| {
                use crate::vm::opcodes::{OP_Transaction, OP_Vacuum};
                (op.opcode == OP_Transaction || op.opcode == OP_Vacuum) && op.p1 == 0
            })
        {
            self.ensure_open()?;
        }
        Ok(())
    }
}

/// The deferred-open state of a connection.
pub(super) type PendingCell = RefCell<PendingOpen>;
