//! Incremental BLOB I/O — the equivalent of `sqlite3_blob_open` / `_read` /
//! `_write` / `_bytes` / `_reopen` / `_close` (SQLite's `vdbeblob.c`).
//!
//! A [`Blob`] addresses one text or blob cell (`table.column` of one row) and
//! reads or overwrites byte ranges inside it without materializing the rest of
//! the row in the caller. It never changes the value's size. Error semantics
//! follow SQLite:
//!
//! * open fails for a missing table (`no such table: main.t`), a view, a
//!   virtual or `WITHOUT ROWID` table, a table with generated columns, a missing
//!   column (`no such column: "c"`), a missing row (`no such rowid: N`), or a
//!   value that is neither text nor blob (`cannot open value of type null` /
//!   `integer` / `real`);
//! * a writable handle cannot be opened on an indexed column (or, with
//!   `PRAGMA foreign_keys` on, a foreign-key child column): `cannot open indexed
//!   column for writing` / `cannot open foreign key column for writing`;
//! * once the row is updated or deleted by any statement on the connection the
//!   handle is *expired*: reads and writes fail with [`Error::Abort`]
//!   (`SQLITE_ABORT`) and [`Blob::len`] reports 0 — until [`Blob::reopen`];
//! * writing through a read-only handle fails with `attempt to write a readonly
//!   database`; a range past the end of the value is an error.
//!
//! Unlike SQLite, the handle does not borrow the connection: each operation
//! takes the [`Connection`] it was opened on (so the connection stays usable
//! for other statements while the handle is open, exactly as in C). A write
//! made outside an explicit transaction is committed immediately (SQLite holds
//! the write transaction open until the handle is closed).

use super::{Backend, Connection};
use crate::btree::{TableCursor, delete_table, insert_table};
use crate::error::{Error, Result};
use crate::format::record::{FieldLoc, record_fields};
use crate::schema::ObjectType;
use crate::sql::ast::{ColumnConstraint, Statement, TableConstraint};
use alloc::format;
use alloc::rc::Rc;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;

/// Shared between an open [`Blob`] and its connection, which marks it expired
/// when the row it addresses changes.
#[derive(Debug)]
pub(crate) struct BlobWatch {
    table: String,
    rowid: Cell<i64>,
    expired: Cell<bool>,
}

impl Connection {
    /// Expire every open blob handle on `table`'s row `rowid` (called for each
    /// row change). Cheap when no handle is open.
    pub(super) fn expire_blobs(&self, table: &str, rowid: i64) {
        let mut watch = self.blob_watch.borrow_mut();
        if watch.is_empty() {
            return;
        }
        watch.retain(|w| match w.upgrade() {
            Some(w) => {
                if w.rowid.get() == rowid && w.table.eq_ignore_ascii_case(table) {
                    w.expired.set(true);
                }
                true
            }
            None => false,
        });
    }

    fn owns_blob(&self, watch: &Rc<BlobWatch>) -> bool {
        self.blob_watch
            .borrow()
            .iter()
            .any(|w| w.upgrade().is_some_and(|w| Rc::ptr_eq(&w, watch)))
    }
}

/// An open incremental-I/O handle on one text/blob value — the Rust
/// counterpart of `sqlite3_blob`.
///
/// A [`Blob`] addresses one text or blob cell (`table.column` of one row) and
/// reads or overwrites byte ranges inside it without materializing the rest of
/// the row in the caller. It never changes the value's size. Error semantics
/// follow SQLite:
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
///   (`SQLITE_ABORT`) and [`Blob::len`] reports 0 — until [`Blob::reopen`];
/// * writing through a read-only handle fails with `attempt to write a readonly
///   database`; a range past the end of the value is an error.
///
/// Unlike SQLite, the handle does not borrow the connection: each operation
/// takes the [`Connection`] it was opened on (so the connection stays usable
/// for other statements while the handle is open, exactly as in C). A write
/// made outside an explicit transaction is committed immediately (SQLite holds
/// the write transaction open until the handle is closed).
#[derive(Debug)]
pub struct Blob {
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
    /// Open the `column` value of row `rowid` in `db.table` (`db` must be
    /// `"main"`) for incremental I/O; `writable` requests write access.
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
        if !db.eq_ignore_ascii_case("main") {
            return Err(Error::Error(format!("no such table: {db}.{table}")));
        }
        let schema = &conn.schema;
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
            return Err(Error::Error(format!("no such table: main.{table}")));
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
        let meta = conn.table_meta(&name, None)?;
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
        if writable {
            let mut fault = None;
            if conn.foreign_keys
                && let Ok(Statement::CreateTable(ct)) = crate::sql::parse_one(&sql)
            {
                let cname = &meta.columns[col].name;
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
            let needle = format!(
                "column: \"{}\"",
                meta.columns[col].name.to_ascii_lowercase()
            );
            for ix in conn.build_indexes_of(&name)? {
                let partial_uses = ix
                    .partial
                    .as_ref()
                    .is_some_and(|p| format!("{p:?}").to_ascii_lowercase().contains(&needle));
                if ix.cols.contains(&col) || ix.key_exprs.is_some() || partial_uses {
                    fault = Some("indexed");
                }
            }
            if let Some(f) = fault {
                return Err(Error::Error(format!("cannot open {f} column for writing")));
            }
        }
        let watch = Rc::new(BlobWatch {
            table: name.clone(),
            rowid: Cell::new(rowid),
            expired: Cell::new(false),
        });
        let mut blob = Blob {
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
        self.watch.expired.set(false);
        Ok(())
    }

    /// The row's record and the value's location in it.
    fn locate(&self, conn: &Connection, rowid: i64) -> Result<(Vec<u8>, FieldLoc)> {
        let source = conn.backend.source();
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

    /// Re-validate before I/O: the handle must belong to `conn`, be unexpired,
    /// and its table must still exist at the same root.
    fn check(&self, conn: &Connection) -> Result<(Vec<u8>, FieldLoc)> {
        if !conn.owns_blob(&self.watch) {
            return Err(Error::Error(
                "blob handle used with a different connection".into(),
            ));
        }
        if self.watch.expired.get()
            || conn
                .schema
                .objects()
                .iter()
                .find(|o| o.obj_type == ObjectType::Table && o.name == self.table)
                .is_none_or(|o| o.rootpage != self.root)
        {
            self.watch.expired.set(true);
            return Err(abort());
        }
        conn.revalidate_read_caches();
        match self.locate(conn, self.watch.rowid.get()) {
            // A rolled-back change may have moved the value within the row; an
            // unchanged length is required (SQLite re-seeks and retries).
            Ok((rec, loc)) if loc.serial >= 12 && loc.len == self.len => Ok((rec, loc)),
            _ => {
                self.watch.expired.set(true);
                Err(abort())
            }
        }
    }

    /// The size of the value in bytes (`sqlite3_blob_bytes`); 0 once the
    /// handle has expired.
    pub fn len(&self) -> usize {
        if self.watch.expired.get() {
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
    /// The value's size never changes. Outside an explicit transaction the
    /// change is committed immediately; inside one it is part of it.
    ///
    /// # Errors
    /// `attempt to write a readonly database` for a read-only handle;
    /// [`Error::Abort`] if the handle expired; an error if the range extends
    /// past the end of the value.
    pub fn write_at(&mut self, conn: &mut Connection, data: &[u8], offset: usize) -> Result<()> {
        if offset.checked_add(data.len()).is_none_or(|e| e > self.len) {
            return Err(Error::Error("SQL logic error".into()));
        }
        let (mut rec, loc) = self.check(conn)?;
        if !self.writable {
            return Err(Error::Error("attempt to write a readonly database".into()));
        }
        if !matches!(conn.backend, Backend::Write(_)) || conn.query_only {
            return Err(Error::Error("attempt to write a readonly database".into()));
        }
        rec[loc.start + offset..loc.start + offset + data.len()].copy_from_slice(data);
        let autocommit = conn.is_autocommit();
        let rowid = self.watch.rowid.get();
        let w = conn.backend.writer()?;
        w.begin_write()?;
        // Delete first so the old overflow chain is freed, then re-insert.
        let r =
            delete_table(w, self.root, rowid).and_then(|_| insert_table(w, self.root, rowid, &rec));
        if autocommit {
            match r {
                Ok(()) => w.commit()?,
                Err(e) => {
                    w.rollback();
                    return Err(e);
                }
            }
            let cc = conn.backend.source().header().change_counter;
            conn.dv_seen_cc.set(Some(cc));
        } else {
            r?;
        }
        Ok(())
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
        conn.revalidate_read_caches();
        let r = self.seek(conn, rowid);
        if r.is_err() {
            self.watch.expired.set(true);
            self.watch.rowid.set(rowid);
        }
        r
    }

    /// Close the handle (`sqlite3_blob_close`). Dropping it is equivalent;
    /// writes are already durable (or part of the open transaction).
    pub fn close(self) -> Result<()> {
        Ok(())
    }
}
