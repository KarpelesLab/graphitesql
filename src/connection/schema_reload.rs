//! Cross-connection schema coherency.
//!
//! SQLite remembers the schema cookie (header offset 40) it loaded its schema
//! at, and every transaction start compares it with the file's
//! (`OP_Transaction` → `SQLITE_SCHEMA` → re-prepare after `sqlite3ResetOneSchema`).
//! Another connection — in this process or another one — that ran DDL has
//! bumped the cookie, so the stale catalog (and everything derived from it:
//! root pages, column lists, index lists) is dropped and re-read.
//!
//! Without this a connection kept using root pages of tables another
//! connection had dropped and re-created, failing with "index b-tree contains
//! a table page" or, in luckier shapes, silently writing into the wrong tree.
//!
//! The check is one page-1 read (normally a cache hit) at each statement that
//! may start a transaction; the catalog is only re-read when the cookie moved.

use super::{Backend, Connection};
use crate::error::Result;
use crate::pager::PageSource;
use crate::schema::Schema;

/// The schema cookie as page 1 of `src` holds it now. `None` for a database
/// with no page 1 yet (a brand-new empty file).
fn live_cookie(src: &dyn PageSource) -> Option<u32> {
    let p = src.page(1).ok()?;
    let b = p.data().get(40..44)?;
    Some(u32::from_be_bytes([b[0], b[1], b[2], b[3]]))
}

/// Whether `backend` is at a transaction boundary for schema purposes: it has
/// no staged (uncommitted) pages. A connection's own DDL bumps the in-memory
/// header cookie before page 1 is rewritten at commit, so mid-transaction the
/// page-1 cookie legitimately differs from the catalog's; nothing foreign can
/// change the schema then anyway (this connection holds the write lock).
fn at_boundary(backend: &Backend) -> bool {
    match backend {
        Backend::Write(w) => w.resident_dirty_pages() == 0,
        Backend::Read(_) => true,
    }
}

/// The freshly read catalog of `backend`, when its cookie no longer matches
/// `schema`'s; `None` when `schema` is still current.
fn reload_if_stale(backend: &Backend, schema: &Schema) -> Result<Option<Schema>> {
    if !at_boundary(backend) {
        return Ok(None);
    }
    let src = backend.source();
    match live_cookie(src) {
        Some(live) if live != schema.cookie() => Ok(Some(crate::vm::schema::VmSchema::reread(
            schema,
            Schema::read(src)?.with_cookie(live),
        ))),
        _ => Ok(None),
    }
}

impl Connection {
    /// `lockBtree`'s `nPage>nPageFile` check for `main` and every attached
    /// database: a header claiming more pages than the file holds is
    /// `SQLITE_CORRUPT`, unless `writable_schema` is on
    /// (`sqlite3WritableSchema`).
    fn check_page_count(&self) -> Result<()> {
        use crate::vm::codegen::pragma::db_flags::SQLITE_WriteSchema;
        if self.skip_page_check.get() {
            return Ok(());
        }
        let overflows = |b: &Backend| matches!(b, Backend::Write(w) if w.header_overflows_file());
        if overflows(&self.backend) || self.attached.iter().any(|d| overflows(&d.backend)) {
            let writable = self.vm_pragma.borrow().flags & SQLITE_WriteSchema != 0;
            if !writable || self.defensive.get() {
                return Err(crate::error::Error::Corrupt(
                    "database disk image is malformed".into(),
                ));
            }
        }
        Ok(())
    }

    /// The `&self` schema-validity check run at the start of a read statement
    /// (after the statement-boundary cache revalidation): a catalog another
    /// connection changed is superseded in place (see [`Schema::supersede`]).
    /// Covers `main` and every attached database (the `temp` database is
    /// private to this connection). Shared-cache members use their own
    /// mechanism (`shared_cache_refresh_ref`).
    pub(super) fn check_schema_cookie(&self) -> Result<()> {
        self.check_page_count()?;
        if self.shared_cache.is_some() {
            return Ok(());
        }
        let mut changed = false;
        if self.vm_stale_main.get() {
            // The schema a failed ALTER TABLE reloaded stands (see
            // `vm_stale_main`).
        } else if let Some(s) = reload_if_stale(&self.backend, &self.schema)? {
            self.schema.supersede(s);
            changed = true;
        }
        for d in &self.attached {
            if let Some(s) = reload_if_stale(&d.backend, &d.schema)? {
                d.schema.supersede(s);
                changed = true;
            }
        }
        if changed {
            self.schema_reloaded();
        }
        Ok(())
    }

    /// The `&mut self` form of [`check_schema_cookie`](Self::check_schema_cookie),
    /// used on the write path once the write lock is held (so no foreign
    /// commit can slip in between the check and the statement's writes). It
    /// replaces the catalog outright rather than growing a supersession chain.
    pub(super) fn check_schema_cookie_mut(&mut self) -> Result<()> {
        self.check_page_count()?;
        if self.shared_cache.is_some() {
            return Ok(());
        }
        if self.vm_stale_main.get() {
            return Ok(());
        }
        if let Some(s) = reload_if_stale(&self.backend, &self.schema)? {
            self.schema = s;
            self.schema_reloaded();
        }
        Ok(())
    }

    /// Drop the caches derived from a catalog that was just re-read. The
    /// per-table metadata (`TableMeta`, index lists, the VM schema) lives in
    /// the catalog's own memo and went away with it; the parsed-statement
    /// cache lives on the connection.
    fn schema_reloaded(&self) {
        self.stmt_cache.borrow_mut().clear();
    }
}

/// Whether `stmt` is `PRAGMA [schema.]writable_schema = ON|OFF|…` (not
/// `= RESET`): SQLite changes a flag and reloads nothing, so the catalog —
/// which `sqlite_schema` edits made under the flag may no longer match —
/// stays as it is.
pub(super) fn keeps_catalog(stmt: &crate::sql::ast::Statement) -> bool {
    use crate::sql::ast::{Expr, Literal};
    sets_writable_schema(stmt)
        && !matches!(stmt, crate::sql::ast::Statement::Pragma(p) if match &p.value {
            Some(Expr::Literal(Literal::Str(s), _)) => s.eq_ignore_ascii_case("reset"),
            Some(Expr::Column { table: None, column, .. }) => column.eq_ignore_ascii_case("reset"),
            _ => false,
        })
}

/// Whether `pr` is `PRAGMA [schema.]writable_schema = RESET`, which reloads
/// every schema of the connection (`sqlite3ResetAllSchemasOfConnection`).
pub(super) fn resets_schemas(pr: &crate::sql::ast::Pragma) -> bool {
    let stmt = crate::sql::ast::Statement::Pragma(pr.clone());
    sets_writable_schema(&stmt) && !keeps_catalog(&stmt)
}

impl Connection {
    /// `sqlite3ResetAllSchemasOfConnection` through `&self` (a `PRAGMA
    /// writable_schema = RESET` stepped as a query): the catalogs of `main`,
    /// `temp` and the attached databases are read again.
    pub(super) fn reset_all_schemas(&self) -> Result<()> {
        self.schema.supersede(Schema::read(self.backend.source())?);
        for d in self.temp_db.iter().chain(&self.attached) {
            d.schema.supersede(Schema::read(d.backend.source())?);
        }
        self.schema_reloaded();
        Ok(())
    }
}

/// Whether `stmt` is `PRAGMA [schema.]writable_schema = …`.
pub(super) fn sets_writable_schema(stmt: &crate::sql::ast::Statement) -> bool {
    matches!(stmt, crate::sql::ast::Statement::Pragma(p)
        if p.value.is_some() && p.name.eq_ignore_ascii_case("writable_schema"))
}
