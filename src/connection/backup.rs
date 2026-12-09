//! The online backup API — the equivalent of `sqlite3_backup_init` /
//! `_step` / `_remaining` / `_pagecount` / `_finish` (SQLite's `backup.c`).
//!
//! A backup copies the source database page by page, `n` pages per
//! [`Backup::step`], into the destination. Following `backup.c`:
//!
//! * the destination is write-locked from the first step until the copy
//!   completes (or the backup is finished early, which rolls it back), so no
//!   other connection can write it meanwhile; it is replaced atomically by one
//!   commit when the last page has been copied;
//! * if the source is modified (by any connection) between steps, the copy
//!   restarts from page 1 on the next step;
//! * a step while the source connection holds uncommitted writes fails with
//!   [`Error::Busy`] (`SQLITE_BUSY`);
//! * the destination adopts the source's page size; when they differ and the
//!   destination is in WAL mode or is a non-empty in-memory database, the step
//!   fails with `attempt to write a readonly database` (`SQLITE_READONLY`);
//! * the destination's schema cookie becomes its old value + 1, and a WAL
//!   destination keeps WAL format bytes.
//!
//! Either side may name any database of its connection: `main`, `temp`, or
//! an attached database (`backup.c`'s `findBtree`). A `temp` database that does
//! not exist yet reads as empty on the source side and is created on the
//! destination side.

use super::{AttachedDb, Backend, Connection, DbRef};
use crate::error::{Error, Result};
use crate::pager::PageSource;
use crate::schema::Schema;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

/// The outcome of one [`Backup::step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackupStep {
    /// Pages remain to be copied (`SQLITE_OK`).
    More,
    /// The backup is complete and committed to the destination
    /// (`SQLITE_DONE`).
    Done,
}

/// The connection-independent state of an in-progress backup. [`Backup`] wraps
/// it with the two connections; the C API drives it directly.
#[doc(hidden)]
#[derive(Debug, Default)]
pub struct BackupState {
    /// Next source page to copy (1-based).
    next: u32,
    /// Source page count as of the last step.
    page_count: u32,
    /// Pages left to copy as of the last step.
    remaining: u32,
    /// The source change counter the in-progress copy started from.
    src_cc: Option<u32>,
    /// Source pages copied so far (page `i + 1` at index `i`).
    pages: Vec<Vec<u8>>,
    /// Whether the destination write lock is held.
    dest_locked: bool,
    /// The destination's schema cookie when it was locked.
    dest_cookie: u32,
    done: bool,
    /// The destination database's schema name.
    dest_name: String,
    /// The source database's schema name.
    src_name: String,
}

/// Resolve a backup database name (`findBtree`): `main`, `temp`/`temporary`
/// or an attached name; anything else is `unknown database <name>`.
fn find_db(conn: &Connection, name: &str) -> Result<DbRef> {
    conn.resolve_db(Some(name))
        .map_err(|_| Error::Error(format!("unknown database {name}")))
}

/// The backend holding `db`, or `None` for a `temp` database not created yet.
fn backend_of(conn: &Connection, db: DbRef) -> Option<&Backend> {
    match db {
        DbRef::Main => Some(&conn.backend),
        DbRef::Temp => conn.temp_db.as_ref().map(|t| &t.backend),
        DbRef::Attached(i) => conn.attached.get(i).map(|d| &d.backend),
    }
}

/// Whether `db` is an in-memory database (empty file name).
fn is_memory(conn: &Connection, db: DbRef) -> bool {
    match db {
        DbRef::Main => conn.main_file.is_empty(),
        DbRef::Temp => false,
        DbRef::Attached(i) => conn.attached.get(i).is_some_and(|d| d.file.is_empty()),
    }
}

/// The destination database's backend and schema slot, creating `temp` on
/// first use.
fn dest_parts<'c>(
    dest: &'c mut Connection,
    name: &str,
) -> Result<(&'c mut Backend, &'c mut Schema, bool)> {
    let db = find_db(dest, name)?;
    let mem = is_memory(dest, db);
    if db == DbRef::Temp {
        dest.ensure_temp()?;
    }
    Ok(match db {
        DbRef::Main => (&mut dest.backend, &mut dest.schema, mem),
        DbRef::Temp => {
            let t: &mut AttachedDb = dest.temp_db.as_mut().expect("temp db created above");
            (&mut t.backend, &mut t.schema, mem)
        }
        DbRef::Attached(i) => {
            let d = &mut dest.attached[i];
            (&mut d.backend, &mut d.schema, mem)
        }
    })
}

/// The change counter (header bytes 24..28) of the source as it stands now —
/// read through the page source so WAL commits are seen.
fn change_counter(src: &dyn PageSource) -> Option<u32> {
    let p = src.page(1).ok()?;
    let b = p.data().get(24..28)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

impl BackupState {
    /// Validate a backup from `src`'s `src_name` database into `dest`'s
    /// `dest_name` (`sqlite3_backup_init`).
    pub fn new(
        dest: &Connection,
        dest_name: &str,
        src: &Connection,
        src_name: &str,
    ) -> Result<Self> {
        let d = find_db(dest, dest_name)?;
        find_db(src, src_name)?;
        if backend_of(dest, d).is_some_and(|b| !matches!(b, Backend::Write(_))) {
            return Err(Error::Error("attempt to write a readonly database".into()));
        }
        if dest.in_tx || dest.open_savepoints > 0 {
            return Err(Error::Error("destination database is in use".into()));
        }
        Ok(BackupState {
            next: 1,
            dest_name: String::from(dest_name),
            src_name: String::from(src_name),
            ..BackupState::default()
        })
    }

    /// Pages still to copy, as of the last step (`sqlite3_backup_remaining`).
    pub fn remaining(&self) -> u32 {
        self.remaining
    }

    /// Source pages, as of the last step (`sqlite3_backup_pagecount`).
    pub fn pagecount(&self) -> u32 {
        self.page_count
    }

    /// Whether the backup has completed.
    pub fn is_done(&self) -> bool {
        self.done
    }

    /// Copy up to `n_pages` pages (all remaining if negative); returns `true`
    /// once the backup is complete (`sqlite3_backup_step`).
    pub fn step(&mut self, dest: &mut Connection, src: &Connection, n_pages: i32) -> Result<bool> {
        if self.done {
            return Ok(true);
        }
        let src_db = find_db(src, &self.src_name)?;
        // A source mid write-transaction cannot be read consistently.
        if let Some(Backend::Write(w)) = backend_of(src, src_db)
            && w.resident_dirty_pages() > 0
        {
            return Err(Error::Busy);
        }
        src.revalidate_read_caches();
        // A `temp` source not created yet is an empty database.
        let empty;
        let source: &dyn PageSource = match backend_of(src, src_db) {
            Some(b) => b.source(),
            None => {
                empty = Connection::open_memory()?;
                empty.backend.source()
            }
        };
        let cc = change_counter(source);
        if self.src_cc.is_some() && self.src_cc != cc {
            // Modified since the copy began: start over (backup.c restarts).
            self.next = 1;
            self.pages.clear();
        }
        self.src_cc = cc;
        let src_ps = source.header().page_size as usize;

        if !self.dest_locked {
            let (backend, schema, mem) = dest_parts(dest, &self.dest_name)?;
            let mem_nonempty =
                mem && (backend.source().page_count() > 1 || !schema.objects().is_empty());
            let w = backend.writer()?;
            let dest_ps = w.header().page_size as usize;
            if src_ps != dest_ps && (w.wal_mode() || mem_nonempty) {
                return Err(Error::Error("attempt to write a readonly database".into()));
            }
            w.begin_write()?;
            self.dest_cookie = w.header().schema_cookie;
            self.dest_locked = true;
        }

        let nsrc = if src_db == DbRef::Temp && src.temp_db.is_none() {
            0
        } else {
            source.page_count()
        };
        let mut copied = 0i64;
        while (n_pages < 0 || copied < n_pages as i64) && self.next <= nsrc {
            let page = source.page(self.next)?;
            self.pages.push(page.data().to_vec());
            self.next += 1;
            copied += 1;
        }
        self.page_count = nsrc;
        self.remaining = nsrc + 1 - self.next;
        if self.next <= nsrc {
            return Ok(false);
        }
        match self.install(dest, src_ps) {
            Ok(()) => {
                self.done = true;
                self.dest_locked = false;
                self.pages = Vec::new();
                Ok(true)
            }
            Err(e) => {
                self.abort(dest);
                Err(e)
            }
        }
    }

    /// Commit the copied image into the destination.
    fn install(&mut self, dest: &mut Connection, src_ps: usize) -> Result<()> {
        let mut image = core::mem::take(&mut self.pages);
        if image.is_empty() {
            // An empty source: the destination becomes a fresh empty database.
            let fresh = Connection::open_memory_with_page_size(src_ps as u32)?;
            image.push(fresh.backend.source().page(1)?.data().to_vec());
        }
        let (backend, schema, _) = dest_parts(dest, &self.dest_name)?;
        let wal = matches!(&*backend, Backend::Write(w) if w.wal_mode());
        {
            let p1 = &mut image[0];
            p1[40..44].copy_from_slice(&self.dest_cookie.wrapping_add(1).to_be_bytes());
            if wal {
                p1[18] = 2;
                p1[19] = 2;
            }
        }
        let w = backend.writer()?;
        if w.header().page_size as usize == src_ps {
            w.stage_image(&image)?;
            w.commit()?;
        } else {
            w.replace_image_with_page_size(image, src_ps)?;
        }
        *schema = Schema::read(backend.source())?;
        Ok(())
    }

    /// Abandon an incomplete backup, releasing the destination lock without
    /// changing it (`sqlite3_backup_finish` before `SQLITE_DONE`).
    pub fn abort(&mut self, dest: &mut Connection) {
        if self.dest_locked && !self.done {
            if let Ok((backend, _, _)) = dest_parts(dest, &self.dest_name)
                && let Ok(w) = backend.writer()
            {
                w.rollback();
            }
            self.dest_locked = false;
        }
        self.pages = Vec::new();
    }
}

/// An online backup of one connection's database into another's — the Rust
/// counterpart of `sqlite3_backup`, following SQLite's `backup.c`: the
/// destination is write-locked from the first step and replaced atomically by
/// one commit when the last page is copied; a source modified between steps
/// restarts the copy; the destination adopts the source page size (refused for
/// a WAL or non-empty in-memory destination, like SQLite); the destination's
/// schema cookie is bumped. Either side may name `main`, `temp` or an attached
/// database.
///
/// ```
/// use graphitesql::{Backup, BackupStep, Connection};
/// let mut src = Connection::open_memory().unwrap();
/// src.execute("CREATE TABLE t(x)").unwrap();
/// src.execute("INSERT INTO t VALUES (42)").unwrap();
/// let mut dest = Connection::open_memory().unwrap();
/// {
///     let mut b = Backup::new(&mut dest, "main", &src, "main").unwrap();
///     while b.step(5).unwrap() == BackupStep::More {}
///     b.finish().unwrap();
/// }
/// let r = dest.query("SELECT x FROM t").unwrap();
/// assert_eq!(r.rows[0][0], graphitesql::Value::Integer(42));
/// ```
pub struct Backup<'a> {
    dest: &'a mut Connection,
    src: &'a Connection,
    state: BackupState,
}

impl<'a> Backup<'a> {
    /// Prepare to copy `src`'s `src_name` database into `dest`'s `dest_name`
    /// database (each `"main"`, `"temp"` or an attached database's name).
    /// Nothing is copied until [`step`](Self::step).
    ///
    /// # Errors
    /// An unknown database name, a read-only destination, or a destination
    /// with an open transaction (`destination database is in use`).
    pub fn new(
        dest: &'a mut Connection,
        dest_name: &str,
        src: &'a Connection,
        src_name: &str,
    ) -> Result<Backup<'a>> {
        let state = BackupState::new(dest, dest_name, src, src_name)?;
        Ok(Backup { dest, src, state })
    }

    /// Copy up to `n_pages` more pages (every remaining page if `n_pages` is
    /// negative). Returns [`BackupStep::Done`] once the whole database has been
    /// copied and committed to the destination.
    ///
    /// # Errors
    /// [`Error::Busy`] if the source has uncommitted writes or the destination
    /// is locked by another connection; `attempt to write a readonly database`
    /// for a page-size change SQLite cannot make (WAL or non-empty in-memory
    /// destination); I/O errors.
    pub fn step(&mut self, n_pages: i32) -> Result<BackupStep> {
        if self.state.step(self.dest, self.src, n_pages)? {
            Ok(BackupStep::Done)
        } else {
            Ok(BackupStep::More)
        }
    }

    /// The number of pages still to be copied, as of the most recent step.
    pub fn remaining(&self) -> u32 {
        self.state.remaining()
    }

    /// The total number of pages in the source, as of the most recent step.
    pub fn pagecount(&self) -> u32 {
        self.state.pagecount()
    }

    /// End the backup. An incomplete backup is abandoned: the destination is
    /// left unchanged and unlocked.
    pub fn finish(mut self) -> Result<()> {
        self.state.abort(self.dest);
        Ok(())
    }
}

impl Drop for Backup<'_> {
    fn drop(&mut self) {
        self.state.abort(self.dest);
    }
}
