//! Opening the `main` database lazily, as SQLite does.
//!
//! `sqlite3_open` does not touch the database file: the first statement that
//! needs the schema (or the first transaction) takes the `SHARED` lock, rolls
//! a hot journal back, reads the header and the schema, and reports what goes
//! wrong there — `database is locked` while another process holds `PENDING`
//! or `EXCLUSIVE` (or reads while a hot journal needs the `EXCLUSIVE` lock of
//! its playback), `file is not a database` for a file that is not one —
//! under its busy handler. Each later statement tries again. A file emptied
//! meanwhile is a new, empty database.
//!
//! [`Connection::open_vfs`](super::Connection::open_vfs) and
//! [`Connection::open_readonly_vfs`](super::Connection::open_readonly_vfs)
//! of a non-empty file start *pending*: the `main` slot holds an empty
//! in-memory placeholder, and [`Connection::ensure_open`] — called where
//! SQLite would first read the database — opens the file then. Statements
//! that never read the database (`PRAGMA busy_timeout`, `BEGIN`, …) run on
//! the placeholder, as they run in SQLite without opening the btree.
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
    /// Opened read-only (`wal`, if any, is then the `-wal` to overlay).
    readonly: bool,
}

/// The state of a deferred open.
#[derive(Default)]
pub(super) enum PendingOpen {
    /// Open (or never deferred).
    #[default]
    Done,
    /// Not opened yet: the next [`Connection::ensure_open`] tries.
    Waiting(Box<PendingFiles>),
    /// Opened, but reading the schema was refused with
    /// [`Busy`](Error::Busy) (the pager's lock was given up in between, and
    /// another process got in): the next [`Connection::ensure_open`] reads
    /// it again, as SQLite's next statement does.
    Reading(Box<WritePager>),
    /// The open failed after the files were handed to the pager: every
    /// statement reports this.
    Failed(Error),
}

/// `SQLITE_NOTADB`.
fn not_a_database() -> Error {
    Error::Error(String::from("file is not a database"))
}

/// Take `SHARED` on `main` (waiting up to `timeout_ms` for a writer in
/// another process), roll a hot `journal` back (`hasHotJournal`: its
/// `EXCLUSIVE` lock waits for the readers of other processes), and check
/// that the file holds a database header. On success the lock is kept, for
/// the pager's open; on failure it is released. An empty file passes (it is
/// a new database).
///
/// A `readonly` connection cannot roll a hot journal back: it reports
/// `SQLITE_READONLY_ROLLBACK` (`pagerSharedLock`).
fn lock_and_check(
    main: &mut dyn File,
    journal: &mut Option<Box<dyn File>>,
    timeout_ms: i64,
    readonly: bool,
) -> Result<()> {
    crate::util::busy::retry(timeout_ms, || {
        // With a busy handler, SHARED is queued for in the OS (see
        // `File::lock_wait`), as the pager's read and write paths do: polled
        // for, it is only had in an instant between two other processes'
        // commits, which writers taking turns back to back may never leave.
        if timeout_ms > 0 {
            main.lock_wait(LockLevel::Shared)?;
        } else {
            main.lock(LockLevel::Shared)?;
        }
        let r = (|| {
            if let Some(j) = journal.as_deref_mut() {
                j.refresh_path()?;
                if readonly {
                    WritePager::refuse_hot_journal(main, j)?;
                } else if j.size()? > 0 {
                    WritePager::recover_hot_journal(main, j)?;
                }
            }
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
    })
}

/// An empty in-memory database (the placeholder of a pending open, and what
/// a read-only connection reads of an emptied file).
fn empty_pager() -> Result<WritePager> {
    let mem = crate::vfs::memory::MemoryVfs::new();
    let file = mem.open("main", OpenFlags::READ_WRITE_CREATE)?;
    deferred_file::fresh_pager(WritePager::create(file, None, 4096)?)
}

impl Connection {
    /// [`open_vfs`](Self::open_vfs) (or, `readonly`,
    /// [`open_readonly_vfs`](Self::open_readonly_vfs)) of a non-empty file:
    /// the open is deferred to the first statement that needs it.
    pub(super) fn open_vfs_lazy(
        path: &str,
        main: Box<dyn File>,
        journal: Option<Box<dyn File>>,
        wal: Option<Box<dyn File>>,
        readonly: bool,
    ) -> Result<Connection> {
        let mut c = Connection::from_pager(empty_pager()?)?;
        c.main_file = String::from(path);
        *c.pending_open.get_mut() = PendingOpen::Waiting(Box::new(PendingFiles {
            main,
            journal,
            wal,
            readonly,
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
            PendingOpen::Reading(db) => {
                drop(st);
                return self.read_opened(*db);
            }
            PendingOpen::Waiting(f) => f,
        };
        let mut files = files;
        let PendingFiles { main, journal, .. } = &mut *files;
        let readonly = !self.open_flags.write || self.main_readonly;
        if let Err(e) = lock_and_check(main.as_mut(), journal, self.busy_timeout.get(), readonly) {
            *st = PendingOpen::Waiting(files);
            return Err(e);
        }
        if files.readonly {
            let opened = Self::open_read_backend(*files).and_then(|b| {
                let schema = Schema::read(b.source())?;
                Ok((b, schema))
            });
            let (backend, schema) = match opened {
                Ok(x) => x,
                Err(e) => {
                    *st = PendingOpen::Failed(e.clone());
                    return Err(e);
                }
            };
            drop(st);
            let _ = self.backend.opened.set(Box::new(backend));
            self.schema.supersede(schema);
            self.stmt_cache.borrow_mut().clear();
            return Ok(());
        }
        let PendingFiles {
            main, journal, wal, ..
        } = *files;
        let db = match Self::open_write_pager(main, journal, wal) {
            Ok(db) => db,
            Err(e) => {
                *st = PendingOpen::Failed(e.clone());
                return Err(e);
            }
        };
        drop(st);
        self.read_opened(db)
    }

    /// The rest of [`ensure_open`](Self::ensure_open) once the pager is
    /// open: read the schema (under a lock of its own: the pager's open let
    /// its lock go) and install the database. A [`Busy`](Error::Busy) keeps
    /// the opened pager for the next statement to read again.
    fn read_opened(&self, mut db: WritePager) -> Result<()> {
        db.set_busy_timeout(self.busy_timeout.get());
        // (Opened with `OpenFlags::READ_ONLY`, or read-only anyway.)
        db.set_readonly(!self.open_flags.write || self.main_readonly);
        let read = crate::util::busy::retry(self.busy_timeout.get(), || db.begin_autocommit_read())
            .and_then(|took| {
                let schema = Schema::read(&db);
                if took {
                    db.end_autocommit_read();
                }
                schema
            });
        let schema = match read {
            Ok(schema) => schema,
            Err(e) => {
                *self.pending_open.borrow_mut() = match e {
                    Error::Busy => PendingOpen::Reading(Box::new(db)),
                    _ => PendingOpen::Failed(e.clone()),
                };
                return Err(e);
            }
        };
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

impl Connection {
    /// The pager of a pending read-write open, the `SHARED` lock of
    /// [`lock_and_check`] held: the database's, or — the file was emptied
    /// since the open — a new database's, which stays empty until a
    /// transaction writes it (as [`create_vfs`](Self::create_vfs) makes it).
    fn open_write_pager(
        main: Box<dyn File>,
        journal: Option<Box<dyn File>>,
        wal: Option<Box<dyn File>>,
    ) -> Result<WritePager> {
        if main.size()? == 0 {
            let _ = main.unlock(LockLevel::Unlocked);
            let main = Box::new(deferred_file::DeferredFile::new(main));
            return deferred_file::fresh_pager(WritePager::create_wal(main, journal, wal, 4096)?);
        }
        WritePager::open_wal(main, journal, wal)
    }

    /// The backend of a pending read-only open (its `SHARED` lock held):
    /// the file through its `-wal` if it had one, or an empty database if
    /// the file was emptied since the open.
    fn open_read_backend(files: PendingFiles) -> Result<Backend> {
        let PendingFiles { main, wal, .. } = files;
        if main.size()? == 0 {
            let _ = main.unlock(LockLevel::Unlocked);
            return Ok(Backend::Read(Box::new(empty_pager()?)));
        }
        let source: Box<dyn crate::pager::PageSource> = match wal {
            Some(mut wal) => {
                // (The overlay reads the log under no lock.)
                let _ = main.unlock(LockLevel::Unlocked);
                let r = crate::pager::WalReader::open(main, wal.as_mut());
                Box::new(r?)
            }
            None => Box::new(WritePager::open(main, None)?),
        };
        Ok(Backend::Read(source))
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
        // (The `encoding` getter reads it itself.)
        Statement::Pragma(p) if p.value.is_none() && p.name.eq_ignore_ascii_case("encoding") => {
            true
        }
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
    /// transaction on `main` (`OP_Transaction` with P1 0), vacuums it, or
    /// otherwise reaches its b-tree (`PRAGMA journal_mode`, a checkpoint,
    /// the page count, …), opens it first.
    pub(super) fn ensure_open_for(&self, prog: &crate::vm::vdbe::Vdbe) -> Result<()> {
        if self.open_pending()
            && prog.a_op.iter().any(|op| {
                use crate::vm::opcodes::{
                    OP_Checkpoint, OP_IncrVacuum, OP_JournalMode, OP_MaxPgcnt, OP_Pagecount,
                    OP_ReadCookie, OP_SetCookie, OP_Transaction, OP_Vacuum,
                };
                // (The opcodes that reach the b-tree of database P1.)
                [
                    OP_Transaction,
                    OP_Vacuum,
                    OP_JournalMode,
                    OP_Checkpoint,
                    OP_IncrVacuum,
                    OP_MaxPgcnt,
                    OP_Pagecount,
                    OP_ReadCookie,
                    OP_SetCookie,
                ]
                .contains(&op.opcode)
                    && op.p1 == 0
            })
        {
            self.ensure_open()?;
        }
        Ok(())
    }
}

/// The deferred-open state of a connection.
pub(super) type PendingCell = RefCell<PendingOpen>;
