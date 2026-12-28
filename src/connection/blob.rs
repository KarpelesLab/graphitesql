//! Incremental BLOB I/O — the equivalent of `sqlite3_blob_open` / `_read` /
//! `_write` / `_bytes` / `_reopen` / `_close` (SQLite's `vdbeblob.c`).
//!
//! See [`Blob`] for the semantics. Internally an open handle behaves like
//! SQLite's blob statement: a writable handle is an *active write statement*
//! on its connection for as long as it is open, which defers the autocommit
//! commit (of its own writes and of any other statement) until the last
//! writable handle closes, and refuses `COMMIT`/`SAVEPOINT`/`RELEASE` meanwhile.

use super::{Backend, Connection, DbRef, Schema, autoindex_number};
use crate::btree::{TableCursor, delete_table, insert_table};
use crate::error::{Error, Result};
use crate::format::record::{FieldLoc, record_fields};
use crate::schema::ObjectType;
use crate::sql::ast::{ColumnConstraint, Expr, Statement, TableConstraint};
use alloc::format;
use alloc::rc::{Rc, Weak};
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

/// The handle is live.
const LIVE: u8 = 0;
/// The row changed (`query aborted`).
const EXPIRED: u8 = 1;
/// A `ROLLBACK` ended the handle's write transaction (`abort due to ROLLBACK`).
const ROLLED_BACK: u8 = 2;

/// Shared between an open [`Blob`] and its connection, which marks it expired
/// when the row it addresses changes.
#[derive(Debug)]
pub(crate) struct BlobWatch {
    table: String,
    rowid: Cell<i64>,
    state: Cell<u8>,
    writable: bool,
}

/// A connection's open blob handles and its pending blob transaction.
#[derive(Debug, Default)]
pub(crate) struct BlobRegistry {
    watches: RefCell<Vec<Weak<BlobWatch>>>,
    /// A writable handle wrote in autocommit mode: the implicit write
    /// transaction it holds commits once no writable handle remains.
    tx: Cell<bool>,
}

impl Connection {
    /// Whether any blob handle may be open (so row changes must be reported
    /// to [`expire_blobs`](Self::expire_blobs)).
    pub(super) fn blobs_open(&self) -> bool {
        !self.blob_watch.watches.borrow().is_empty()
    }

    /// Expire every open blob handle on `table`'s row `rowid` (called for each
    /// row change). Cheap when no handle is open.
    pub(super) fn expire_blobs(&self, table: &str, rowid: i64) {
        let mut watch = self.blob_watch.watches.borrow_mut();
        if watch.is_empty() {
            return;
        }
        watch.retain(|w| match w.upgrade() {
            Some(w) => {
                if w.rowid.get() == rowid && w.table.eq_ignore_ascii_case(table) {
                    w.state.set(w.state.get().max(EXPIRED));
                }
                true
            }
            None => false,
        });
    }

    /// A `ROLLBACK` (or `ROLLBACK TO`) trips every writable handle, as SQLite
    /// trips write cursors (`abort due to ROLLBACK`).
    pub(super) fn abort_write_blobs(&self) {
        for w in self.blob_watch.watches.borrow().iter() {
            if let Some(w) = w.upgrade()
                && w.writable
            {
                w.state.set(ROLLED_BACK);
            }
        }
    }

    /// Whether a writable blob handle is open — an active write statement in
    /// SQLite's terms (`db->nVdbeWrite > 0`).
    pub(super) fn blob_write_open(&self) -> bool {
        self.blob_watch
            .watches
            .borrow()
            .iter()
            .any(|w| w.upgrade().is_some_and(|w| w.writable))
    }

    /// Whether an autocommit statement should commit now: autocommit mode and
    /// no open writable blob handle nor other statement that writes with its
    /// halt pending (whose statement holds the transaction, like SQLite's
    /// `vdbeHalt` committing only when `nVdbeWrite` is 1).
    pub(super) fn autocommit_due(&self) -> bool {
        self.is_autocommit() && !self.blob_write_open() && !self.write_stmts.any()
    }

    /// Refuse a transaction-control statement while a writable blob handle is
    /// open (`cannot commit transaction - SQL statements in progress`).
    pub(super) fn blob_tx_guard(&self, what: &str) -> Result<()> {
        if self.blob_write_open() || self.write_stmts.any() {
            return Err(Error::Error(format!(
                "cannot {what} - SQL statements in progress"
            )));
        }
        Ok(())
    }

    /// Commit the implicit transaction writable blob handles held once the last
    /// of them has closed (SQLite commits when the blob statement is
    /// finalized). Called at statement boundaries and by [`Blob::finish`].
    pub(super) fn settle_blob_tx(&mut self) -> Result<()> {
        if !self.blob_watch.tx.get() || !self.autocommit_due() {
            return Ok(());
        }
        self.blob_watch.tx.set(false);
        self.blob_watch
            .watches
            .borrow_mut()
            .retain(|w| w.strong_count() > 0);
        // `vdbeCommit`: EXCLUSIVE, the commit hook, the commit. A veto or
        // a failed commit (BUSY) rolls everything back (`sqlite3VdbeHalt`).
        let mut veto = false;
        let r = (|| -> Result<()> {
            self.commit_exclusive_lock()?;
            if let Backend::Write(w) = &*self.backend
                && w.resident_dirty_pages() > 0
                && self.fire_commit_hook()
            {
                veto = true;
                return Ok(());
            }
            if let Backend::Write(w) = &mut *self.backend {
                w.commit()?;
            }
            self.commit_attached()
        })();
        if veto || r.is_err() {
            let n = self.changes.get();
            self.halt_rollback_all()?;
            self.changes.set(n);
            return r;
        }
        if !self.schema.is_current(self.backend.source()) {
            self.schema = Schema::read(self.backend.source())?;
        }
        let cc = self.backend.source().commit_token();
        self.dv_seen_cc.set(Some(cc));
        Ok(())
    }

    fn owns_blob(&self, watch: &Rc<BlobWatch>) -> bool {
        self.blob_watch
            .watches
            .borrow()
            .iter()
            .any(|w| w.upgrade().is_some_and(|w| Rc::ptr_eq(&w, watch)))
    }

    /// Resolve a blob's database name like `sqlite3LocateTable`: an empty name
    /// searches `temp`, `main`, then the attached databases.
    fn blob_db(&self, db: &str, table: &str) -> Result<(DbRef, String)> {
        let missing = || {
            if db.is_empty() {
                Error::Error(format!("no such table: {table}"))
            } else {
                Error::Error(format!("no such table: {db}.{table}"))
            }
        };
        let has = |s: &Schema| {
            s.objects().iter().any(|o| {
                matches!(o.obj_type, ObjectType::Table | ObjectType::View)
                    && o.name.eq_ignore_ascii_case(table)
            })
        };
        let r = if db.is_empty() {
            let mut order = Vec::new();
            if self.temp_db.is_some() {
                order.push(DbRef::Temp);
            }
            order.push(DbRef::Main);
            order.extend((0..self.attached.len()).map(DbRef::Attached));
            order
                .into_iter()
                .find(|&r| has(self.db_parts(r).0))
                .ok_or_else(missing)?
        } else {
            let r = self.resolve_db(Some(db)).map_err(|_| missing())?;
            if r == DbRef::Temp && self.temp_db.is_none() {
                return Err(missing());
            }
            r
        };
        let name = match r {
            DbRef::Main => String::from("main"),
            DbRef::Temp => String::from("temp"),
            DbRef::Attached(i) => self.attached[i].name.clone(),
        };
        Ok((r, name))
    }

    /// The database a handle opened on `name` addresses now (`None` once it
    /// was detached).
    fn blob_db_now(&self, name: &str) -> Option<DbRef> {
        let r = self.resolve_db(Some(name)).ok()?;
        (r != DbRef::Temp || self.temp_db.is_some()).then_some(r)
    }

    fn blob_backend_mut(&mut self, r: DbRef) -> Result<&mut Backend> {
        match r {
            DbRef::Main => Ok(&mut *self.backend),
            DbRef::Temp => self
                .temp_db
                .as_mut()
                .map(|t| &mut t.backend)
                .ok_or_else(abort),
            DbRef::Attached(i) => self
                .attached
                .get_mut(i)
                .map(|d| &mut d.backend)
                .ok_or_else(abort),
        }
    }

    /// Why column `cname` of `table` (in `schema`) cannot be opened for
    /// writing: a foreign-key child column (with `PRAGMA foreign_keys` on), or
    /// a column an index keys on (or any expression index, or a partial
    /// index's `WHERE` reads) — `vdbeblob.c`'s checks.
    fn blob_write_fault(
        &self,
        schema: &Schema,
        table: &str,
        sql: &str,
        cname: &str,
    ) -> Result<Option<&'static str>> {
        let mut fault = None;
        if self.foreign_keys
            && let Ok(Statement::CreateTable(ct)) = crate::sql::parse_one(sql)
        {
            let in_fk = ct.columns.iter().any(|c| {
                c.name.eq_ignore_ascii_case(cname)
                    && c.constraints
                        .iter()
                        .any(|k| matches!(k, ColumnConstraint::References(_)))
            }) || ct.constraints.iter().any(|k| {
                matches!(k, TableConstraint::ForeignKey(fk)
                    if fk.columns.iter().any(|c| c.eq_ignore_ascii_case(cname)))
            });
            if in_fk {
                fault = Some("foreign key");
            }
        }
        let needle = format!("column: \"{}\"", cname.to_ascii_lowercase());
        let refs_col = |e: &Expr| format!("{e:?}").to_ascii_lowercase().contains(&needle);
        let meta = self.table_meta_in(schema, table)?;
        let col = meta
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(cname));
        for ix in schema
            .objects()
            .iter()
            .filter(|o| o.obj_type == ObjectType::Index && o.tbl_name.eq_ignore_ascii_case(table))
        {
            match &ix.sql {
                Some(isql) => {
                    let parsed = schema.parse_sql(isql)?;
                    let Statement::CreateIndex(ci) = &*parsed else {
                        continue;
                    };
                    for term in &ci.columns {
                        let mut e = &term.expr;
                        while let Expr::Collate { expr, .. } = e {
                            e = expr;
                        }
                        match e {
                            Expr::Column { column, .. } if !column.eq_ignore_ascii_case(cname) => {}
                            _ => fault = Some("indexed"),
                        }
                    }
                    if ci.where_clause.as_ref().is_some_and(refs_col) {
                        fault = Some("indexed");
                    }
                }
                None => {
                    if let Some(n) = autoindex_number(&ix.name, &ix.tbl_name)
                        && let Some((cols, _, _)) = meta.autoindex_set(n)
                        && col.is_some_and(|c| cols.contains(&c))
                    {
                        fault = Some("indexed");
                    }
                }
            }
        }
        Ok(fault)
    }
}

/// An open incremental-I/O handle on one text/blob value — the Rust
/// counterpart of `sqlite3_blob`.
///
/// A [`Blob`] addresses one text or blob cell (`db.table.column` of one row)
/// and reads or overwrites byte ranges inside it without materializing the
/// rest of the row in the caller. It never changes the value's size. Error
/// semantics follow SQLite:
///
/// * open fails for a missing table (`no such table: main.t`), a view, a
///   virtual or `WITHOUT ROWID` table, a table with generated columns, a missing
///   column (`no such column: "c"`), a missing row (`no such rowid: N`), or a
///   value that is neither text nor blob (`cannot open value of type null` /
///   `integer` / `real`);
/// * a writable handle cannot be opened on an indexed column (or, with
///   `PRAGMA foreign_keys` on, a foreign-key child column): `cannot open indexed
///   column for writing` / `cannot open foreign key column for writing`;
/// * once the row is updated or deleted by any statement on the connection the
///   handle is *expired*: reads and writes fail with [`Error::Abort`]
///   (`SQLITE_ABORT`, `query aborted`) and [`Blob::len`] reports 0 — until
///   [`Blob::reopen`];
/// * writing through a read-only handle fails with `attempt to write a readonly
///   database`; a range past the end of the value is an error.
///
/// **Transactions** follow SQLite, where an open handle is an active
/// statement. A *writable* handle is an active write statement: in autocommit
/// mode its writes — and those of any other statement run on the connection
/// while a writable handle is open — stay uncommitted until the last writable
/// handle is closed; [`Blob::finish`] commits right away, while a handle that
/// is [`close`](Blob::close)d or dropped commits at the connection's next
/// [`execute`](Connection::execute)-family call. While a writable handle is
/// open, `COMMIT`, `SAVEPOINT` and `RELEASE` fail with `cannot commit
/// transaction - SQL statements in progress` (resp. `open`/`release
/// savepoint`), and `ROLLBACK` (or `ROLLBACK TO`) aborts the handle: further
/// I/O fails with `abort due to ROLLBACK`. Inside an explicit transaction the
/// writes are simply part of it.
///
/// Unlike SQLite, the handle does not borrow the connection: each operation
/// takes the [`Connection`] it was opened on (so the connection stays usable
/// for other statements while the handle is open, exactly as in C).
#[derive(Debug)]
pub struct Blob {
    /// The canonical name of the database holding the table.
    db: String,
    table: String,
    column: String,
    col: usize,
    root: u32,
    writable: bool,
    /// The value's length in bytes.
    len: usize,
    watch: Rc<BlobWatch>,
}

fn abort() -> Error {
    Error::Abort("query aborted".into())
}

impl Blob {
    /// Open the `column` value of row `rowid` in `db.table` for incremental
    /// I/O; `writable` requests write access. `db` is `"main"`, `"temp"` or an
    /// attached database's name; an empty `db` searches them like an
    /// unqualified table name (`temp`, `main`, then attached databases).
    ///
    /// # Errors
    /// See [`Blob`] for the SQLite-compatible error cases.
    pub fn open(
        conn: &Connection,
        db: &str,
        table: &str,
        column: &str,
        rowid: i64,
        writable: bool,
    ) -> Result<Blob> {
        conn.ensure_open()?;
        let (dbref, dbname) = conn.blob_db(db, table)?;
        let schema = conn.db_parts(dbref).0;
        let find = |ty: ObjectType| {
            schema
                .objects()
                .iter()
                .find(|o| o.obj_type == ty && o.name.eq_ignore_ascii_case(table))
        };
        if find(ObjectType::View).is_some() {
            return Err(Error::Error(format!("cannot open view: {table}")));
        }
        let Some(obj) = find(ObjectType::Table) else {
            return Err(Error::Error(format!("no such table: {dbname}.{table}")));
        };
        let name = obj.name.clone();
        let sql = obj.sql.clone().unwrap_or_default();
        if sql
            .trim_start()
            .get(..14)
            .is_some_and(|p| p.eq_ignore_ascii_case("create virtual"))
        {
            return Err(Error::Error(format!("cannot open virtual table: {table}")));
        }
        let meta = if dbref == DbRef::Main {
            conn.table_meta(&name)?
        } else {
            conn.table_meta_in(schema, &name)?
        };
        if meta.without_rowid {
            return Err(Error::Error(format!(
                "cannot open table without rowid: {table}"
            )));
        }
        if meta.generated.iter().any(Option::is_some) {
            return Err(Error::Error(format!(
                "cannot open table with generated columns: {table}"
            )));
        }
        let Some(col) = meta
            .columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(column))
        else {
            return Err(Error::Error(format!("no such column: \"{column}\"")));
        };
        if writable
            && let Some(f) = conn.blob_write_fault(schema, &name, &sql, &meta.columns[col].name)?
        {
            return Err(Error::Error(format!("cannot open {f} column for writing")));
        }
        let watch = Rc::new(BlobWatch {
            table: name.clone(),
            rowid: Cell::new(rowid),
            state: Cell::new(LIVE),
            writable,
        });
        let mut blob = Blob {
            db: dbname,
            table: name,
            column: meta.columns[col].name.clone(),
            col,
            root: meta.root,
            writable,
            len: 0,
            watch,
        };
        blob.seek(conn, rowid)?;
        conn.blob_watch
            .watches
            .borrow_mut()
            .push(Rc::downgrade(&blob.watch));
        Ok(blob)
    }

    /// Locate the value in row `rowid` (blobSeekToRow).
    fn seek(&mut self, conn: &Connection, rowid: i64) -> Result<()> {
        let (_, loc) = self.locate(conn, rowid)?;
        if loc.serial < 12 {
            let ty = match loc.serial {
                0 => "null",
                7 => "real",
                _ => "integer",
            };
            return Err(Error::Error(format!("cannot open value of type {ty}")));
        }
        self.len = loc.len;
        self.watch.rowid.set(rowid);
        self.watch.state.set(LIVE);
        Ok(())
    }

    /// The row's record and the value's location in it.
    fn locate(&self, conn: &Connection, rowid: i64) -> Result<(Vec<u8>, FieldLoc)> {
        let dbref = conn.blob_db_now(&self.db).ok_or_else(abort)?;
        let source = conn.db_parts(dbref).1.source();
        let mut cur = TableCursor::new(source, self.root);
        if !cur.seek(rowid)? {
            return Err(Error::Error(format!("no such rowid: {rowid}")));
        }
        let rec = cur.payload()?;
        let mut fields = Vec::new();
        record_fields(&rec, &mut fields)?;
        // A column added after the row was written is absent from its record:
        // SQLite sees a NULL there.
        let loc = fields.get(self.col).copied().unwrap_or(FieldLoc {
            serial: 0,
            start: rec.len(),
            len: 0,
        });
        Ok((rec, loc))
    }

    fn state_error(&self) -> Error {
        if self.watch.state.get() == ROLLED_BACK {
            Error::Abort("abort due to ROLLBACK".into())
        } else {
            abort()
        }
    }

    /// Re-validate before I/O: the handle must belong to `conn`, be unexpired,
    /// and its table must still exist at the same root.
    fn check(&self, conn: &Connection) -> Result<(Vec<u8>, FieldLoc)> {
        if !conn.owns_blob(&self.watch) {
            return Err(Error::Error(
                "blob handle used with a different connection".into(),
            ));
        }
        if self.watch.state.get() != LIVE {
            return Err(self.state_error());
        }
        let alive = conn.blob_db_now(&self.db).is_some_and(|r| {
            conn.db_parts(r)
                .0
                .objects()
                .iter()
                .find(|o| o.obj_type == ObjectType::Table && o.name == self.table)
                .is_some_and(|o| o.rootpage == self.root)
        });
        if !alive {
            self.watch.state.set(EXPIRED);
            return Err(abort());
        }
        conn.revalidate_read_caches();
        match self.locate(conn, self.watch.rowid.get()) {
            // A rolled-back change may have moved the value within the row; an
            // unchanged length is required (SQLite re-seeks and retries).
            Ok((rec, loc)) if loc.serial >= 12 && loc.len == self.len => Ok((rec, loc)),
            _ => {
                self.watch.state.set(EXPIRED);
                Err(abort())
            }
        }
    }

    /// The size of the value in bytes (`sqlite3_blob_bytes`); 0 once the
    /// handle has expired.
    pub fn len(&self) -> usize {
        if self.watch.state.get() != LIVE {
            0
        } else {
            self.len
        }
    }

    /// Whether [`len`](Self::len) is 0.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// The rowid of the row the handle currently addresses.
    pub fn rowid(&self) -> i64 {
        self.watch.rowid.get()
    }

    /// The table and column the handle was opened on.
    pub fn target(&self) -> (&str, &str) {
        (&self.table, &self.column)
    }

    /// The name of the database (`main`, `temp` or an attached database's
    /// name) holding the handle's table.
    pub fn database(&self) -> &str {
        &self.db
    }

    /// Whether the handle was opened for writing.
    pub fn is_writable(&self) -> bool {
        self.writable
    }

    /// Read `buf.len()` bytes starting at `offset` (`sqlite3_blob_read`).
    ///
    /// # Errors
    /// [`Error::Abort`] if the handle expired; an error if the range extends
    /// past the end of the value.
    pub fn read_at(&self, conn: &Connection, buf: &mut [u8], offset: usize) -> Result<()> {
        if offset.checked_add(buf.len()).is_none_or(|e| e > self.len) {
            return Err(Error::Error("SQL logic error".into()));
        }
        let (rec, loc) = self.check(conn)?;
        buf.copy_from_slice(&rec[loc.start + offset..loc.start + offset + buf.len()]);
        Ok(())
    }

    /// Overwrite `data.len()` bytes starting at `offset` (`sqlite3_blob_write`).
    /// The value's size never changes. The change joins the open transaction —
    /// in autocommit mode the implicit one the writable handle holds until it
    /// is closed (see [`Blob`]).
    ///
    /// # Errors
    /// `attempt to write a readonly database` for a read-only handle;
    /// [`Error::Abort`] if the handle expired; [`Error::Busy`] if another
    /// connection holds the database's write lock; an error if the range
    /// extends past the end of the value.
    pub fn write_at(&mut self, conn: &mut Connection, data: &[u8], offset: usize) -> Result<()> {
        if offset.checked_add(data.len()).is_none_or(|e| e > self.len) {
            return Err(Error::Error("SQL logic error".into()));
        }
        let (mut rec, loc) = self.check(conn)?;
        if !self.writable || conn.query_only {
            return Err(Error::Error("attempt to write a readonly database".into()));
        }
        let dbref = conn.blob_db_now(&self.db).ok_or_else(abort)?;
        if !matches!(conn.db_parts(dbref).1, Backend::Write(_)) {
            return Err(Error::Error("attempt to write a readonly database".into()));
        }
        if dbref == DbRef::Main && conn.shared_cache.is_some() {
            conn.shared_cache_write(self.table.to_ascii_lowercase())?;
        }
        rec[loc.start + offset..loc.start + offset + data.len()].copy_from_slice(data);
        if conn.is_autocommit() {
            conn.blob_watch.tx.set(true);
        }
        let rowid = self.watch.rowid.get();
        let root = self.root;
        let w = conn.blob_backend_mut(dbref)?.writer()?;
        w.begin_write()?;
        // Atomic per call: a failure leaves the value as it was.
        const SP: &str = "\u{0}graphite_blob";
        w.savepoint(SP);
        // Delete first so the old overflow chain is freed, then re-insert.
        let r = delete_table(w, root, rowid).and_then(|_| insert_table(w, root, rowid, &rec));
        if r.is_err() {
            let _ = w.rollback_to_savepoint(SP);
        }
        let _ = w.release_savepoint(SP);
        // Publish the change to a shared page cache's other connections.
        conn.shared_cache_end();
        r
    }

    /// Point the handle at another row of the same table and column
    /// (`sqlite3_blob_reopen`), clearing an expiry.
    ///
    /// # Errors
    /// `no such rowid: N` or `cannot open value of type …`; the handle is then
    /// expired ([`Error::Abort`] on further I/O).
    pub fn reopen(&mut self, conn: &Connection, rowid: i64) -> Result<()> {
        if !conn.owns_blob(&self.watch) {
            return Err(Error::Error(
                "blob handle used with a different connection".into(),
            ));
        }
        if self.watch.state.get() == ROLLED_BACK {
            return Err(self.state_error());
        }
        conn.revalidate_read_caches();
        let r = self.seek(conn, rowid);
        if r.is_err() {
            self.watch.state.set(EXPIRED);
            self.watch.rowid.set(rowid);
        }
        r
    }

    /// Close the handle (`sqlite3_blob_close`). Dropping it is equivalent. In
    /// autocommit mode the transaction a writable handle held is committed at
    /// the connection's next statement once no writable handle remains; use
    /// [`finish`](Self::finish) to commit immediately.
    pub fn close(self) -> Result<()> {
        Ok(())
    }

    /// Close the handle and, in autocommit mode, commit the implicit write
    /// transaction if this was the last open writable handle — exactly
    /// `sqlite3_blob_close` finalizing the blob statement.
    ///
    /// # Errors
    /// I/O errors from the commit.
    pub fn finish(self, conn: &mut Connection) -> Result<()> {
        let owned = conn.owns_blob(&self.watch);
        drop(self);
        if owned {
            conn.settle_blob_tx()?;
            conn.shared_cache_end();
        }
        Ok(())
    }
}

impl Drop for Connection {
    /// Closing the connection settles the implicit transaction of blob handles
    /// that were closed (or dropped) without [`Blob::finish`] — SQLite commits
    /// it in `sqlite3_blob_close`. Best effort: errors cannot be reported here.
    fn drop(&mut self) {
        if self.blob_watch.tx.get() {
            let _ = self.settle_blob_tx();
        }
    }
}
