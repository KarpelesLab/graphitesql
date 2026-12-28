//! Prepared statements stepped one row at a time (`sqlite3_prepare` /
//! `sqlite3_bind_*` / `sqlite3_step` / `sqlite3_column_*`).
//!
//! [`Connection::prepare`] returns a [`Statement`]; binding values and
//! calling [`Statement::query`] starts it and returns [`Rows`], whose
//! [`next`](Rows::next) runs the program to the next result row. A [`Row`]
//! borrows the program's result registers: reading a column copies nothing
//! until asked for an owned [`Value`]. Rows produced before a run-time error
//! have already been returned when [`Rows::next`] reports the error, exactly
//! as with `sqlite3_step`.
//!
//! ```
//! use graphitesql::{Connection, Value, ValueRef};
//!
//! let mut db = Connection::open_memory()?;
//! db.execute_batch("CREATE TABLE t(a, b); INSERT INTO t VALUES (1, 'one'), (2, 'two');")?;
//! let mut stmt = db.prepare("SELECT a, b FROM t WHERE a >= ?1 ORDER BY a")?;
//! stmt.bind(1, Value::Integer(2))?;
//! let mut rows = stmt.query()?;
//! assert_eq!(rows.columns(), ["a", "b"]);
//! while let Some(row) = rows.next()? {
//!     assert_eq!(row.get_ref(0), Some(ValueRef::Integer(2)));
//!     assert_eq!(row.get_ref(1), Some(ValueRef::Text("two")));
//! }
//! # Ok::<(), graphitesql::Error>(())
//! ```

use super::vm_route::{RunSlot, SelectRun, mem_to_value};
use super::{Connection, Opened, Params, QueryResult};
use crate::error::{Error, Result};
use crate::sql::ast::Statement as Ast;
use crate::sql::token::{Param, Token};
use crate::value::{Value, ValueRef, ValueType};
use crate::vm::vdbe::mem::{
    MEM_BLOB, MEM_INT, MEM_INTREAL, MEM_NULL, MEM_REAL, MEM_STR, MEM_ZERO, Mem,
};
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::OnceCell;

/// `SQLITE_MAX_SCHEMA_RETRY`: how many times a statement that keeps meeting
/// a stale schema before its first row is run again.
const SQLITE_MAX_SCHEMA_RETRY: usize = 50;

/// The error of a statement that writes, run through a [`Statement`] from
/// [`Connection::prepare`] (which borrows the connection immutably).
const READ_ONLY_STATEMENT: &str =
    "statement writes: prepare it with Connection::prepare_mut to run it";

impl Connection {
    /// Prepare a statement for row-at-a-time execution (`sqlite3_prepare`).
    ///
    /// The statement text is checked for syntax errors now; the statement is
    /// compiled (or its cached program reused) when it is started by
    /// [`Statement::query`]. A statement prepared this way runs anything
    /// [`query`](Self::query) runs, with the same results and errors.
    ///
    /// The [`Statement`] borrows the connection immutably, so it only reads:
    /// several can be open, and stepped, at once, but the connection cannot
    /// be written through ([`execute`](Self::execute) and friends) while one
    /// lives. To run statements that write (`INSERT`, `UPDATE`, `DELETE`,
    /// DDL, …) through a prepared statement, use
    /// [`prepare_mut`](Self::prepare_mut).
    pub fn prepare(&self, sql: &str) -> Result<Statement<'_>> {
        let (slot, kind) = self.prepare_parts(sql)?;
        Ok(Statement::new(Conn::Shared(self), sql, slot, kind))
    }

    /// Prepare a statement of any kind (`sqlite3_prepare`): unlike
    /// [`prepare`](Self::prepare), the [`Statement`] borrows the connection
    /// mutably, so it can also run statements that write: `INSERT`,
    /// `UPDATE`, `DELETE` (with or without `RETURNING`), DDL, transaction
    /// control, `PRAGMA`s that change the database or the connection.
    ///
    /// Run it with [`Statement::execute`] (the number of rows changed) or
    /// step its result rows with [`Statement::query`], as `sqlite3_step`
    /// does. Each run reuses the statement's compiled program (it is
    /// prepared again only when the schema changed), so a statement prepared
    /// once and re-run with new bindings skips the parse and the
    /// compilation:
    ///
    /// ```
    /// use graphitesql::{Connection, Value};
    ///
    /// let mut db = Connection::open_memory()?;
    /// db.execute("CREATE TABLE t(a, b)")?;
    /// let mut ins = db.prepare_mut("INSERT INTO t VALUES (?1, ?2)")?;
    /// for i in 0..10 {
    ///     ins.bind(1, Value::Integer(i))?;
    ///     ins.bind(2, Value::Text(format!("row {i}").into()))?;
    ///     assert_eq!(ins.execute()?, 1);
    /// }
    /// drop(ins);
    ///
    /// let mut del = db.prepare_mut("DELETE FROM t WHERE a < ?1 RETURNING b")?;
    /// del.bind(1, Value::Integer(2))?;
    /// let mut rows = del.query()?;
    /// while let Some(row) = rows.next()? {
    ///     println!("deleted {:?}", row.get(0));
    /// }
    /// drop(rows);
    /// assert_eq!(del.connection().changes(), 2);
    /// # Ok::<(), graphitesql::Error>(())
    /// ```
    ///
    /// The connection cannot be used otherwise while the statement lives;
    /// drop the statement first (only its SQL text, bindings and a
    /// reference to its program are kept: dropping and preparing it again
    /// finds the program in the connection's cache).
    pub fn prepare_mut(&mut self, sql: &str) -> Result<Statement<'_>> {
        let (slot, kind) = self.prepare_parts(sql)?;
        Ok(Statement::new(Conn::Mut(self), sql, slot, kind))
    }

    /// What [`prepare`](Self::prepare) checks and records.
    fn prepare_parts(&self, sql: &str) -> Result<(RunSlot, Kind)> {
        crate::util::stack::enter();
        let mut slot = RunSlot::default();
        // A text whose program is already cached parsed before (a SELECT).
        slot.hint = self.vm_text_hit(sql);
        let kind = if slot.hint.is_some() {
            Kind::Query
        } else {
            let stmt = self
                .parse_cached(sql)
                .map_err(|e| self.locate_error(sql, e))?;
            Kind::of(&stmt)
        };
        Ok((slot, kind))
    }
}

impl Connection {
    /// `sqlite3_stmt_readonly` of `sql`: whether its program makes no direct
    /// change to a database file — no write transaction (`OP_Transaction`
    /// with P2 != 0), checkpoint, `VACUUM` or journal-mode change
    /// (`resolveP2Values`). Transaction control, `ATTACH` / `DETACH` and the
    /// pragmas that only change the connection are read-only; a virtual
    /// table that writes from a `SELECT` (FTS3 `optimize()`) does not count.
    /// The statement is compiled, not run. One that does not compile is
    /// judged by its kind.
    pub(crate) fn sql_readonly(&self, sql: &str) -> bool {
        let Ok(stmt) = self.parse_cached(sql) else {
            return true;
        };
        let (inner, explain) = match &stmt {
            Ast::Explain { stmt, .. } => (&**stmt, true),
            s => (s, false),
        };
        let prog = if super::vm_route_ddl::is_ddl_kind(inner) {
            self.vm_compile_ddl(inner, sql, explain)
        } else {
            self.vm_compile(inner)
        };
        match prog {
            Ok(prog) => prog_readonly(&prog),
            Err(_) => kind_readonly(inner),
        }
    }

    /// For an `EXPLAIN` (or `EXPLAIN QUERY PLAN`) of a statement that
    /// writes, whether that statement is an INSERT / UPDATE / DELETE
    /// (see [`explain_halt_begin`](Self::explain_halt_begin)); `None` for
    /// any other statement.
    pub(crate) fn explain_writes(&self, sql: &str) -> Option<bool> {
        let stmt = self.parse_cached(sql).ok()?;
        let Ast::Explain { stmt: inner, .. } = &stmt else {
            return None;
        };
        let dml = matches!(**inner, Ast::Insert(_) | Ast::Update(_) | Ast::Delete(_));
        (!self.sql_readonly(sql)).then_some(dml)
    }

    /// Whether `sql` is the statement [`prepared_enter`](Self::prepared_enter)
    /// marked: its authorizer answers are made the last run's (replayed by
    /// the compile that runs it) and the authorizer is not consulted.
    pub(super) fn preauth_replay(&self, sql: &str) -> bool {
        let pre = self.misc.preauth.borrow();
        let Some(p) = pre.as_ref().filter(|p| p.sql == sql) else {
            return false;
        };
        self.auth_noop.set(p.noop);
        self.auth_ignored.set(
            p.answers
                .iter()
                .any(|a| a.4 == crate::vm::codegen::auth::SQLITE_IGNORE),
        );
        self.auth_ignores.borrow_mut().clone_from(&p.answers);
        true
    }
}

#[cfg(feature = "capi")]
impl Connection {
    /// `sqlite3_prepare` of the C API: compile `sql` now, as SQLite does,
    /// so that its compile errors (`no such table`, a denial by the
    /// authorizer, …) fail the prepare, the authorizer is consulted now
    /// (and not again when the statement runs, unless it has expired by
    /// then: see [`prepared_enter`](Self::prepared_enter)), and its result
    /// columns and `sqlite3_stmt_readonly` are known before it runs.
    ///
    /// `Ok(None)`: a statement this does not compile ahead (shared-cache
    /// mode, a branch the VM does not compile); it is compiled when it runs.
    pub(crate) fn prepare_compile(&self, sql: &str) -> Result<Option<Prepared>> {
        crate::util::stack::enter();
        // Whether a statement has loaded the schema yet (`sqlite3Init`
        // reads it now otherwise).
        let loaded = self.schema_read.get();
        let stmt = self
            .parse_cached(sql)
            .map_err(|e| self.locate_error(sql, e))?;
        if self.shared_cache.is_some() {
            return Ok(None);
        }
        // Compiled against the schema as the connection has it; a failure
        // when another connection has changed the schema since is
        // `SQLITE_SCHEMA` (`schemaIsValid`): the schema is reloaded and the
        // statement compiled again.
        if !loaded {
            self.schema_went_stale();
        }
        self.misc.prep_no_sync.set(true);
        let r = self.prepare_attempt(&stmt, sql);
        self.misc.prep_no_sync.set(false);
        match r {
            Err(_) if self.schema_went_stale() => self.prepare_attempt(&stmt, sql),
            r => r,
        }
    }

    /// One compile of [`prepare_compile`](Self::prepare_compile).
    fn prepare_attempt(&self, stmt: &Ast, sql: &str) -> Result<Option<Prepared>> {
        let (inner, explain) = match stmt {
            Ast::Explain { stmt, query_plan } => (&**stmt, Some(*query_plan)),
            s => (s, None),
        };
        self.vm_sync_schema()
            .map_err(|e| self.locate_error(sql, e))?;
        let auth = if self.has_authorizer() {
            self.auth_noop.set(false);
            self.vm_authorize(stmt, sql)
                .map_err(|e| self.locate_error(sql, e))?;
            Some((self.auth_ignores.borrow().clone(), self.auth_noop.get()))
        } else {
            self.auth_ignored.set(false);
            None
        };
        let prog = if super::vm_route_ddl::is_ddl_kind(inner) {
            self.vm_compile_ddl(inner, sql, explain.is_some())
                .map(alloc::rc::Rc::new)
        } else if explain.is_some() {
            self.vm_explain_compile(inner).map(alloc::rc::Rc::new)
        } else {
            self.vm_prepare_cached(|s| s == inner, || inner.clone())
        };
        let prog = match prog {
            Ok(prog) => prog,
            // Not compiled by the VM here: the run reports what it meets.
            Err(Error::Unsupported(_)) => return Ok(None),
            Err(e) => return Err(self.locate_error(sql, e)),
        };
        let owned = |names: &[&str]| -> (Vec<String>, Vec<Option<String>>) {
            (
                names.iter().map(|n| String::from(*n)).collect(),
                alloc::vec![None; names.len()],
            )
        };
        let (columns, decltypes) = match explain {
            Some(false) => owned(&["addr", "opcode", "p1", "p2", "p3", "p4", "p5", "comment"]),
            Some(true) => owned(&["id", "parent", "notused", "detail"]),
            None => (prog.a_col_name.clone(), prog.a_col_decltype.clone()),
        };
        Ok(Some(Prepared {
            columns,
            decltypes,
            readonly: prog_readonly(&prog),
            auth,
            epoch: self.misc.stmt_epoch.get(),
            cache: Some(self.vm_stmt_cache()),
            checks_schema: prog
                .a_op
                .iter()
                .any(|op| op.opcode == crate::vm::opcodes::OP_Transaction),
            reprepared: false,
        }))
    }

    /// `sqlite3_step` is about to run the statement `sql` that
    /// [`prepare_compile`](Self::prepare_compile) compiled as `p`. Unless
    /// it has expired since (`sqlite3_set_authorizer`, or a schema change
    /// its program would meet: SQLite prepares it again then, consulting
    /// the authorizer again), the paths that run it replay the answers the
    /// authorizer gave at prepare instead of calling it again, until
    /// [`prepared_leave`](Self::prepared_leave). Returns whether it had
    /// expired.
    pub(crate) fn prepared_enter(&self, p: &mut Prepared, sql: &str) -> bool {
        if !self.has_authorizer() {
            // Nothing to replay; the run prepares again what it must.
            p.reprepared = false;
            return false;
        }
        // The schema as the run will find it.
        self.schema_went_stale();
        let epoch = self.misc.stmt_epoch.get();
        let cache = Some(self.vm_stmt_cache());
        let same_schema = match (&p.cache, &cache) {
            (Some(a), Some(b)) => alloc::rc::Rc::ptr_eq(a, b),
            _ => false,
        };
        let current = p.epoch == epoch && (same_schema || !p.checks_schema);
        p.epoch = epoch;
        p.cache = cache;
        p.reprepared = !current;
        if current
            && let Some((answers, noop)) = &p.auth
            && self.has_authorizer()
        {
            *self.misc.preauth.borrow_mut() = Some(crate::vtab::vm_stmt::PreAuth {
                sql: String::from(sql),
                answers: answers.clone(),
                noop: *noop,
            });
        }
        !current
    }

    /// `schemaIsValid`: read the schema cookies of the databases as they
    /// are in the files now (under a read lock, as a statement starts),
    /// reloading a schema another connection changed. Returns whether one
    /// was reloaded.
    fn schema_went_stale(&self) -> bool {
        let took = if !self.in_tx
            && self.open_savepoints == 0
            && let super::Backend::Write(w) = &*self.backend
        {
            w.begin_autocommit_read().unwrap_or(false)
        } else {
            false
        };
        self.revalidate_read_caches();
        let before = self.vm_stmt_cache();
        let reloaded =
            self.vm_sync_schema().is_ok() && !alloc::rc::Rc::ptr_eq(&before, &self.vm_stmt_cache());
        if took && let super::Backend::Write(w) = &*self.backend {
            w.end_autocommit_read();
        }
        reloaded
    }

    /// The end of [`prepared_enter`](Self::prepared_enter): a statement
    /// prepared again by this run keeps the authorizer's new answers.
    pub(crate) fn prepared_leave(&self, p: &mut Prepared) {
        self.misc.preauth.borrow_mut().take();
        if core::mem::take(&mut p.reprepared) {
            p.auth = self
                .has_authorizer()
                .then(|| (self.auth_ignores.borrow().clone(), self.auth_noop.get()));
        }
    }
}

/// What the C API's `sqlite3_prepare` learns by compiling a statement
/// ([`Connection::prepare_compile`]).
#[cfg(feature = "capi")]
pub(crate) struct Prepared {
    /// The result column names (`sqlite3_column_name`).
    pub(crate) columns: Vec<String>,
    /// Their declared types (`sqlite3_column_decltype`).
    pub(crate) decltypes: Vec<Option<String>>,
    /// `sqlite3_stmt_readonly`.
    pub(crate) readonly: bool,
    /// The authorizer's answers and whether they made the statement a
    /// no-op; `None` when no authorizer was set.
    auth: Option<(Vec<crate::vm::codegen::auth::AuthAnswer>, bool)>,
    /// The statement-expiry epoch it was prepared at.
    epoch: u64,
    /// The program cache of the schema it was prepared against.
    cache: Option<alloc::rc::Rc<super::vm_route::VmStmtCache>>,
    /// Its program checks the schema cookie (`OP_Transaction`): a schema
    /// change expires it.
    checks_schema: bool,
    /// Expired when the current run started.
    reprepared: bool,
}

/// `sqlite3_stmt_readonly` of a compiled program: it makes no direct change
/// to a database file — no write transaction (`OP_Transaction` with P2 !=
/// 0), checkpoint, `VACUUM` or journal-mode change (`resolveP2Values`).
fn prog_readonly(prog: &crate::vm::vdbe::Vdbe) -> bool {
    use crate::vm::opcodes::{OP_Checkpoint, OP_JournalMode, OP_Transaction, OP_Vacuum};
    !prog.a_op.iter().any(|op| {
        (op.opcode == OP_Transaction && op.p2 != 0)
            || [OP_Checkpoint, OP_JournalMode, OP_Vacuum].contains(&op.opcode)
    })
}

/// `sqlite3_stmt_readonly` of a statement that does not compile, by kind.
fn kind_readonly(inner: &Ast) -> bool {
    matches!(
        inner,
        Ast::Select(_)
            | Ast::Commit
            | Ast::Rollback
            | Ast::RollbackTo(_)
            | Ast::Begin(crate::sql::ast::TransactionType::Deferred)
            | Ast::Savepoint(_)
            | Ast::Release(_)
            | Ast::Attach { .. }
            | Ast::Detach(_)
            | Ast::DetachExpr(_)
    )
}

/// The result columns of a [`Statement`]: those of its compiled program,
/// read in place, or computed for a statement not compiled yet.
enum StmtColumns {
    Prog(alloc::rc::Rc<crate::vm::vdbe::Vdbe>),
    Owned(Vec<String>, Vec<Option<String>>),
}

impl StmtColumns {
    fn names(&self) -> &[String] {
        match self {
            StmtColumns::Prog(p) => &p.a_col_name,
            StmtColumns::Owned(n, _) => n,
        }
    }

    fn decltypes(&self) -> &[Option<String>] {
        match self {
            StmtColumns::Prog(p) => &p.a_col_decltype,
            StmtColumns::Owned(_, d) => d,
        }
    }
}

/// The connection a [`Statement`] runs on.
enum Conn<'c> {
    /// From [`Connection::prepare`]: reads only.
    Shared(&'c Connection),
    /// From [`Connection::prepare_mut`]: runs anything.
    Mut(&'c mut Connection),
}

impl Conn<'_> {
    fn get(&self) -> &Connection {
        match self {
            Conn::Shared(c) => c,
            Conn::Mut(c) => c,
        }
    }
}

/// How a [`Statement`] runs, by the kind of statement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `SELECT`, `VALUES`, `EXPLAIN`: rows, through the read path.
    Query,
    /// `PRAGMA`: rows, through the read path unless it writes.
    Pragma,
    /// `INSERT` / `UPDATE` / `DELETE`, `returning` rows or not.
    Dml { returning: bool },
    /// Anything else (DDL, transaction control, `ATTACH`, `VACUUM`, …).
    Other,
}

impl Kind {
    fn of(stmt: &Ast) -> Kind {
        match stmt {
            Ast::Select(_) | Ast::Explain { .. } => Kind::Query,
            Ast::Pragma(_) => Kind::Pragma,
            Ast::Insert(s) => Kind::Dml {
                returning: !s.returning.is_empty(),
            },
            Ast::Update(s) => Kind::Dml {
                returning: !s.returning.is_empty(),
            },
            Ast::Delete(s) => Kind::Dml {
                returning: !s.returning.is_empty(),
            },
            _ => Kind::Other,
        }
    }
}

/// A prepared statement (`sqlite3_stmt`), created by
/// [`Connection::prepare`] (reads only) or [`Connection::prepare_mut`] (any
/// statement).
///
/// Bind parameter values with [`bind`](Self::bind) /
/// [`bind_name`](Self::bind_name), then run it with
/// [`query`](Self::query) (stepping its result rows) or
/// [`execute`](Self::execute). The bindings persist across runs, so a
/// statement can be re-run with only the changed values re-bound
/// (`sqlite3_reset` keeps them; [`clear_bindings`](Self::clear_bindings)
/// clears them), and each run reuses the compiled program.
///
/// Parameters and result columns can be inspected before the statement runs
/// ([`parameter_count`](Self::parameter_count),
/// [`column_name`](Self::column_name),
/// [`column_decltype`](Self::column_decltype), …).
pub struct Statement<'c> {
    conn: Conn<'c>,
    sql: String,
    params: Params,
    slot: RunSlot,
    kind: Kind,
    /// The result column names and declared types, computed when first
    /// asked for after the statement was prepared or last run.
    columns: OnceCell<StmtColumns>,
    /// The parameter names by number (`None`: a `?`), computed when first
    /// asked for.
    vars: OnceCell<Vec<Option<String>>>,
}

impl core::fmt::Debug for Statement<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Statement")
            .field("sql", &self.sql)
            .field("params", &self.params)
            .finish_non_exhaustive()
    }
}

impl<'c> Statement<'c> {
    fn new(conn: Conn<'c>, sql: &str, slot: RunSlot, kind: Kind) -> Statement<'c> {
        Statement {
            conn,
            sql: String::from(sql),
            params: Params::default(),
            slot,
            kind,
            columns: OnceCell::new(),
            vars: OnceCell::new(),
        }
    }

    /// Whether the statement makes no direct change to the database
    /// (`sqlite3_stmt_readonly`): `true` for a `SELECT`, a `PRAGMA` that
    /// reads or only changes the connection (`foreign_keys = ON`,
    /// `cache_size`), transaction control other than `BEGIN IMMEDIATE` /
    /// `EXCLUSIVE`, `ATTACH` and `DETACH`; `false` for `INSERT`, `UPDATE`,
    /// `DELETE`, DDL, `VACUUM`, `ANALYZE`, a `PRAGMA` that writes (or any
    /// `journal_mode`), and the `EXPLAIN` of a statement that writes. As in
    /// SQLite, a virtual table changing its shadow tables from a `SELECT`
    /// (FTS3 `optimize()`) does not make it a writer.
    ///
    /// Answered from the statement's compiled program (compiled now if it
    /// was not, but not run); one that does not compile is judged by its
    /// kind.
    pub fn readonly(&self) -> bool {
        self.conn.get().sql_readonly(&self.sql)
    }

    /// The statement's SQL text (`sqlite3_sql`).
    pub fn sql(&self) -> &str {
        &self.sql
    }

    /// The connection the statement runs on (`sqlite3_db_handle`), for
    /// [`changes`](Connection::changes),
    /// [`last_insert_rowid`](Connection::last_insert_rowid) and the other
    /// read-only accessors.
    pub fn connection(&self) -> &Connection {
        self.conn.get()
    }

    /// Bind `value` to the parameter numbered `index` (`?NNN`, or the
    /// `index`-th `?`), counting from 1 (`sqlite3_bind_*`). A parameter
    /// left unbound reads as `NULL`; a binding the statement has no
    /// parameter for is ignored. A named parameter can be bound by its
    /// number too (see [`parameter_index`](Self::parameter_index)), unless
    /// it is also bound by name.
    ///
    /// # Errors
    ///
    /// `index` 0 is out of range.
    pub fn bind(&mut self, index: usize, value: Value) -> Result<()> {
        let Some(i) = index.checked_sub(1) else {
            return Err(Error::Error(String::from("column index out of range")));
        };
        let p = &mut self.params.positional;
        if p.len() <= i {
            p.resize(i + 1, Value::Null);
        }
        p[i] = value;
        Ok(())
    }

    /// Bind `value` to the named parameter `name`, written with its sigil
    /// (`:id`, `@id`, `$id`) as in the SQL text.
    pub fn bind_name(&mut self, name: &str, value: Value) {
        let named = &mut self.params.named;
        match named.iter_mut().find(|(k, _)| k == name) {
            Some((_, v)) => *v = value,
            None => named.push((String::from(name), value)),
        }
    }

    /// Replace every binding with `params`.
    pub fn bind_params(&mut self, params: &Params) {
        self.params.clone_from(params);
    }

    /// Clear every binding (`sqlite3_clear_bindings`): all parameters read
    /// as `NULL` again.
    pub fn clear_bindings(&mut self) {
        self.params.positional.clear();
        self.params.named.clear();
    }

    /// The parameter names by number (index 0 is parameter 1).
    fn vars(&self) -> &[Option<String>] {
        self.vars.get_or_init(|| scan_parameters(&self.sql))
    }

    /// The number of SQL parameters (`sqlite3_bind_parameter_count`): the
    /// largest parameter number, so `?5` alone counts 5.
    pub fn parameter_count(&self) -> usize {
        self.vars().len()
    }

    /// The name of parameter `index`, counting from 1
    /// (`sqlite3_bind_parameter_name`): `:id`, `@id`, `$id` with its sigil,
    /// `?NNN` for a numbered parameter; `None` for a bare `?`, a number no
    /// parameter has, or one out of range.
    pub fn parameter_name(&self, index: usize) -> Option<&str> {
        self.vars().get(index.checked_sub(1)?)?.as_deref()
    }

    /// The number of the parameter named `name` (`sqlite3_bind_parameter_index`),
    /// written as in the SQL text (`:id`, `?3`), for [`bind`](Self::bind);
    /// `None` if there is none.
    pub fn parameter_index(&self, name: &str) -> Option<usize> {
        self.vars()
            .iter()
            .position(|n| n.as_deref() == Some(name))
            .map(|i| i + 1)
    }

    /// `sqlite3_stmt_scanstatus_v2()`: the per-loop counters of the
    /// statement's program, when it was prepared with
    /// [`Connection::set_stmt_scanstatus`] on (`None` otherwise, or before
    /// it was compiled). The counters add up over the runs until
    /// [`scan_status_reset`](Self::scan_status_reset).
    pub fn scan_status(&self) -> Option<crate::ScanStatusReport> {
        let prog = self
            .slot
            .prog_rc()
            .or(self.slot.hint.as_ref().map(|h| h.prog_rc()))?;
        prog.scan.as_deref().map(crate::ScanStatusReport::of)
    }

    /// `sqlite3_stmt_scanstatus_reset()`: zero the counters of
    /// [`scan_status`](Self::scan_status).
    pub fn scan_status_reset(&self) {
        let prog = self
            .slot
            .prog_rc()
            .or(self.slot.hint.as_ref().map(|h| h.prog_rc()));
        if let Some(s) = prog.and_then(|p| p.scan.as_deref()) {
            s.reset();
        }
    }

    /// The result column names and declared types (see
    /// [`Connection::vm_stmt_columns`]).
    fn columns(&self) -> &StmtColumns {
        self.columns.get_or_init(|| {
            let conn = self.conn.get();
            let prog = self
                .slot
                .prog_rc()
                .or(self.slot.hint.as_ref().map(|h| h.prog_rc()));
            if let Some(prog) = prog {
                // Read from the program: no copy of the names.
                return StmtColumns::Prog(alloc::rc::Rc::clone(prog));
            }
            let (names, decltypes) = conn
                .parse_cached(&self.sql)
                .ok()
                .and_then(|stmt| conn.vm_stmt_columns(&stmt))
                .unwrap_or_default();
            StmtColumns::Owned(names, decltypes)
        })
    }

    /// The number of result columns (`sqlite3_column_count`): 0 for a
    /// statement that returns no rows (an `INSERT` without `RETURNING`,
    /// DDL, …).
    ///
    /// Known before the statement runs: the statement is compiled then if
    /// it was not already (one that does not compile has no columns; running
    /// it reports the error). After a schema change the next run may have
    /// different columns, as `sqlite3_step` re-prepares the statement.
    pub fn column_count(&self) -> usize {
        self.columns().names().len()
    }

    /// The result column names, in order (see
    /// [`column_count`](Self::column_count)).
    pub fn column_names(&self) -> &[String] {
        self.columns().names()
    }

    /// The name of result column `i`, counting from 0
    /// (`sqlite3_column_name`); `None` past the last column.
    pub fn column_name(&self, i: usize) -> Option<&str> {
        self.columns().names().get(i).map(String::as_str)
    }

    /// The declared type of result column `i`, counting from 0
    /// (`sqlite3_column_decltype`): the type in the `CREATE TABLE` of the
    /// table column the result column is (followed through subqueries,
    /// views and CTEs), exactly as written there; `None` when it is an
    /// expression, a column declared without a type, or past the last
    /// column. A rowid reads as `INTEGER`.
    pub fn column_decltype(&self, i: usize) -> Option<&str> {
        self.columns().decltypes().get(i)?.as_deref()
    }

    /// Run the statement to completion with its current bindings,
    /// returning the number of rows it inserted, updated or deleted
    /// (`sqlite3_step` until `SQLITE_DONE`, then `sqlite3_changes`).
    ///
    /// Any result rows are discarded: 0 is returned for a `SELECT`, a
    /// `PRAGMA`, DDL and transaction control. An `INSERT` / `UPDATE` /
    /// `DELETE … RETURNING` returns the number of rows it changed; use
    /// [`query`](Self::query) to read its rows.
    ///
    /// # Errors
    ///
    /// The statement's errors, as [`Connection::execute`] reports them. A
    /// statement that writes, prepared with [`Connection::prepare`] (which
    /// borrows the connection immutably), fails with
    /// [`Error::Unsupported`]: prepare it with
    /// [`Connection::prepare_mut`].
    pub fn execute(&mut self) -> Result<usize> {
        self.columns = OnceCell::new();
        match self.kind {
            Kind::Query | Kind::Pragma => {
                let r = self.drain();
                match (&mut self.conn, r) {
                    // A SELECT whose virtual table writes (FTS3
                    // `optimize()`): run it on the write path.
                    (Conn::Mut(c), Err(Error::Unsupported(m)))
                        if m == crate::vm::codegen::vtab::VTAB_SELECT_WRITES =>
                    {
                        c.execute_returning(&self.sql, &self.params)?;
                        Ok(0)
                    }
                    (_, r) => r.map(|()| 0),
                }
            }
            Kind::Dml { returning } => {
                let Conn::Mut(c) = &mut self.conn else {
                    return Err(Error::Unsupported(READ_ONLY_STATEMENT));
                };
                if returning {
                    c.execute_returning(&self.sql, &self.params)
                        .map_err(|e| c.locate_error(&self.sql, e))?;
                    Ok(usize::try_from(c.changes()).unwrap_or(0))
                } else {
                    c.execute_params_hinted(&self.sql, &self.params, Some(&mut self.slot.dml_hint))
                }
            }
            Kind::Other => {
                let Conn::Mut(c) = &mut self.conn else {
                    return Err(Error::Unsupported(READ_ONLY_STATEMENT));
                };
                c.execute_params(&self.sql, &self.params)
            }
        }
    }

    /// Step every result row, discarding them.
    fn drain(&mut self) -> Result<()> {
        let mut rows = self.query()?;
        while rows.next()?.is_some() {}
        Ok(())
    }

    /// Start the statement with its current bindings, returning its result
    /// rows to be stepped with [`Rows::next`] (`sqlite3_step`).
    ///
    /// A `SELECT` or `PRAGMA` runs on the VM one row per [`Rows::next`]
    /// (on a shared cache too, holding its table locks until it ends). An
    /// `EXPLAIN` listing is computed from the compiled program; the
    /// `EXPLAIN` of a statement that writes halts like one (its end sets
    /// [`changes`](Connection::changes) to 0 for an INSERT / UPDATE /
    /// DELETE).
    ///
    /// On a statement from [`Connection::prepare_mut`], a `SELECT` whose
    /// virtual table writes (FTS3's `optimize()`, an `fts5vocab` table
    /// flushing its FTS5 table's pending terms inside a transaction) runs on
    /// the write path, to completion here; its rows are then returned one by
    /// one. An `INSERT` / `UPDATE` / `DELETE … RETURNING` makes its changes
    /// and computes its rows here (SQLite computes them all before handing
    /// out the first), but halts as `sqlite3_step` does: only once
    /// [`Rows::next`] steps past its last row, or the `Rows` is dropped,
    /// does it commit (in autocommit mode: the commit hook, the deferred
    /// foreign-key checks, the virtual tables' commit), and set
    /// [`changes`](Connection::changes). Any other statement that writes
    /// runs to completion here, as SQLite's first `sqlite3_step` does: one
    /// that writes a `PRAGMA`'s rows, and any other statement no rows.
    ///
    /// # Errors
    ///
    /// The errors [`Connection::query`] reports before producing a row: an
    /// unknown table or column, a busy database, … — and on a statement
    /// that writes, its errors. A statement that writes, prepared with
    /// [`Connection::prepare`], fails with [`Error::Unsupported`] (it must
    /// run through [`Connection::execute`], or be prepared with
    /// [`Connection::prepare_mut`]).
    pub fn query(&mut self) -> Result<Rows<'_>> {
        let Statement {
            conn,
            sql,
            params,
            slot,
            kind,
            columns,
            ..
        } = self;
        *columns = OnceCell::new();
        let sql: &str = sql;
        let params: &Params = params;
        crate::util::stack::enter();
        // On the write path? (Decided first: the rows returned borrow the
        // connection.)
        let mut fast = None;
        let write = match (&*conn, *kind) {
            (Conn::Shared(_), _) => false,
            // A SELECT whose virtual table writes (FTS3 `optimize()`),
            // judged from the program a re-run finds by its text (no parse,
            // no statement lookup), else from the statement.
            (Conn::Mut(c), Kind::Query) => match c.vm_open_fast(sql, slot.hint.as_ref()) {
                Some(Ok(f)) if !f.quiet() && c.prog_writes_vtab(f.prog()) => {
                    f.cancel(c);
                    true
                }
                Some(r) => {
                    fast = Some(r);
                    false
                }
                None => c.select_writes_vtab(sql),
            },
            (Conn::Mut(c), Kind::Pragma) => c
                .parse_cached(sql)
                .is_ok_and(|stmt| c.pragma_needs_execute(&stmt)),
            (Conn::Mut(_), Kind::Dml { .. } | Kind::Other) => true,
        };
        if write && let Conn::Mut(c) = conn {
            let c: &mut Connection = c;
            let mut halt = None;
            let result = match *kind {
                Kind::Query => c
                    .execute_returning(sql, params)
                    .map_err(|e| c.locate_error(sql, e)),
                // Its rows are handed out before it halts (commits).
                Kind::Dml { returning: true } => c
                    .execute_returning_deferred(sql, params)
                    .map(|(rows, h)| {
                        halt = h;
                        rows
                    })
                    .map_err(|e| c.locate_error(sql, e)),
                Kind::Dml { .. } => c
                    .execute_returning(sql, params)
                    .map_err(|e| c.locate_error(sql, e)),
                Kind::Pragma => c.execute_pragma(sql, params),
                _ => c
                    .execute_params(sql, params)
                    .map(|_| QueryResult::default()),
            }?;
            let mut rows = Rows::new(RowsConn::Mut(c), sql, params, Opened::Rows(result), None, 0);
            rows.halt = halt;
            return Ok(rows);
        }
        let conn: &Connection = conn.get();
        let fast = match fast {
            Some(f) => Some(f),
            None => conn.vm_open_fast(sql, slot.hint.as_ref()),
        };
        // Its `sqlite_stmt` entry, unless nothing it runs can see it.
        let live = match &fast {
            Some(Ok(f)) if f.quiet() => None,
            _ => conn.misc.stmt_begin(sql),
        };
        match conn.query_open_with(sql, params, slot, fast) {
            Ok(opened) => Ok(Rows::new(
                RowsConn::Shared(conn),
                sql,
                params,
                opened,
                live,
                0,
            )),
            Err(e) => {
                conn.misc.stmt_end(live);
                Err(conn.locate_error(sql, e))
            }
        }
    }
}

/// Whether `sql` is an `EXPLAIN` (`EXPLAIN QUERY PLAN`), by its leading
/// keyword.
pub(crate) fn is_explain(sql: &str) -> bool {
    sql.trim_start()
        .get(..7)
        .is_some_and(|k| k.eq_ignore_ascii_case("EXPLAIN"))
}

/// The parameters of `sql` by number (index 0 is parameter 1), as
/// `sqlite3ExprAssignVarNumber` numbers them: a `?` takes the next number,
/// `?NNN` number NNN (named `?NNN` unless that number already has a name),
/// and a named parameter the number of its first occurrence, else the next.
pub(crate) fn scan_parameters(sql: &str) -> Vec<Option<String>> {
    let Ok(tokens) = crate::sql::token::tokenize(sql) else {
        return Vec::new();
    };
    let mut vars: Vec<Option<String>> = Vec::new();
    for t in &tokens {
        let Token::Param(p) = &t.token else {
            continue;
        };
        let text = sql.get(t.start..t.end).unwrap_or_default();
        match p {
            Param::Anonymous => vars.push(None),
            Param::Numbered(n) => {
                let x = *n as usize;
                if x == 0 {
                    continue;
                }
                if x > vars.len() {
                    vars.resize(x, None);
                }
                if vars[x - 1].is_none() {
                    vars[x - 1] = Some(String::from(text));
                }
            }
            Param::Named(name) => {
                if !vars.iter().any(|v| v.as_deref() == Some(name.as_str())) {
                    vars.push(Some(name.clone()));
                }
            }
        }
    }
    vars
}

/// The result rows of a running [`Statement`] (see [`Statement::query`]).
///
/// [`next`](Self::next) steps the statement to its next row. The statement
/// keeps the database's read lock until its last row has been read, an
/// error is returned, or the `Rows` is dropped (`sqlite3_reset`).
pub struct Rows<'s> {
    conn: RowsConn<'s>,
    sql: &'s str,
    params: &'s Params,
    state: State<'s>,
    /// The statement's entry in `sqlite_stmt`.
    live: Option<u64>,
    /// How many times the statement met a stale schema before its first
    /// row and was run again.
    retry: usize,
    /// The halt of an `INSERT` / `UPDATE` / `DELETE … RETURNING`, which
    /// commits once its rows have been handed out (see
    /// [`WriteStmts`](super::vm_route::WriteStmts)).
    halt: Option<super::vm_route::PendingHalt>,
}

/// The connection of a [`Rows`]: a statement that writes holds it mutably,
/// for its halt.
pub(super) enum RowsConn<'s> {
    Shared(&'s Connection),
    Mut(&'s mut Connection),
}

impl RowsConn<'_> {
    fn get(&self) -> &Connection {
        match self {
            RowsConn::Shared(c) => c,
            RowsConn::Mut(c) => c,
        }
    }
}

/// Where a [`Rows`] stands.
///
/// The running program is kept inline: boxing it would cost an allocation
/// per query, and the value is moved only once, when the query starts.
#[allow(clippy::large_enum_variant)]
enum State<'s> {
    /// A `SELECT` running on the VM. `row` holds the current row when it had
    /// to be converted (a zero-filled blob is materialized).
    Select {
        run: SelectRun<'s>,
        row: Option<Vec<Value>>,
    },
    /// A complete result being returned row by row.
    Rows {
        result: QueryResult,
        /// The index of the next row; the current one is the one before.
        next: usize,
    },
    /// Finished (the column names are kept).
    Done(Columns<'s>),
}

/// The column names of a finished [`Rows`].
enum Columns<'s> {
    Borrowed(&'s [String]),
    Owned(Vec<String>),
}

impl core::fmt::Debug for Rows<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Rows")
            .field("sql", &self.sql)
            .field("columns", &self.columns())
            .finish_non_exhaustive()
    }
}

impl<'s> Rows<'s> {
    pub(super) fn new(
        conn: RowsConn<'s>,
        sql: &'s str,
        params: &'s Params,
        opened: Opened<'s>,
        live: Option<u64>,
        retry: usize,
    ) -> Rows<'s> {
        let state = match opened {
            Opened::Rows(result) => State::Rows { result, next: 0 },
            Opened::Select(run) => State::Select { run, row: None },
        };
        Rows {
            conn,
            sql,
            params,
            state,
            live,
            retry,
            halt: None,
        }
    }

    /// The result column names (`sqlite3_column_name`), in order.
    pub fn columns(&self) -> &[String] {
        match &self.state {
            State::Select { run, .. } => run.columns(),
            State::Rows { result, .. } => &result.columns,
            State::Done(Columns::Borrowed(c)) => c,
            State::Done(Columns::Owned(c)) => c,
        }
    }

    /// The number of result columns (`sqlite3_column_count`).
    pub fn column_count(&self) -> usize {
        self.columns().len()
    }

    /// The connection the statement runs on (`sqlite3_db_handle`), for
    /// [`changes`](Connection::changes),
    /// [`is_autocommit`](Connection::is_autocommit) and the other read-only
    /// accessors while its rows are being stepped. (An `INSERT` / `UPDATE`
    /// / `DELETE … RETURNING` has made its changes before its first row,
    /// but `changes()` counts them, and an autocommit statement commits,
    /// only once it is stepped past its last row or dropped.)
    pub fn connection(&self) -> &Connection {
        self.conn.get()
    }

    /// Step to the next result row (`sqlite3_step`): `Ok(None)` once every
    /// row has been returned.
    ///
    /// # Errors
    ///
    /// A run-time error of the statement (a constraint, an overflow, a
    /// malformed JSON argument, …). The rows before it have been returned;
    /// the statement is finished and later calls return `Ok(None)`.
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Row<'_>>> {
        crate::util::stack::enter();
        match self.advance() {
            Ok(true) => Ok(Some(self.current())),
            Ok(false) => Ok(None),
            Err(e) => Err(self.conn.get().locate_error(self.sql, e)),
        }
    }

    /// The row the last [`advance`](Self::advance) stopped on.
    fn current(&self) -> Row<'_> {
        let data = match &self.state {
            State::Select { row: Some(v), .. } => RowData::Values(v),
            State::Select { run, row: None } => RowData::Mem(run.row()),
            State::Rows { result, next } => RowData::Values(&result.rows[*next - 1]),
            State::Done(_) => RowData::Values(&[]),
        };
        Row {
            data,
            columns: self.columns(),
        }
    }

    /// Step to the next row (`true`) or the end (`false`), without
    /// locating errors.
    fn advance(&mut self) -> Result<bool> {
        match &mut self.state {
            State::Select { run, row } => {
                let first = !run.started;
                let r = self.conn.get().select_run_step(run);
                match r {
                    Ok(true) => {
                        let regs = run.row();
                        if regs.iter().any(|m| m.flags & MEM_ZERO != 0) {
                            *row = Some(regs.iter().map(mem_to_value).collect());
                        } else {
                            *row = None;
                        }
                        Ok(true)
                    }
                    Ok(false) => {
                        self.finish(true);
                        Ok(false)
                    }
                    Err(e) => {
                        self.finish(false);
                        if first && self.conn.get().select_schema_retry(&e) {
                            // Nothing ran: run the statement again on the
                            // reloaded schema.
                            if self.retry >= SQLITE_MAX_SCHEMA_RETRY {
                                return Err(Error::Error(String::from(
                                    "database schema has changed",
                                )));
                            }
                            let result = self.conn.get().query_collect(
                                self.sql,
                                self.params,
                                self.retry + 1,
                            )?;
                            self.state = State::Rows { result, next: 0 };
                            return self.advance();
                        }
                        Err(e)
                    }
                }
            }
            State::Rows { result, next } => {
                // The first step of an EXPLAIN of a statement that writes:
                // it counts as one until it halts.
                if *next == 0 && self.halt.is_none() && is_explain(self.sql) {
                    let c = self.conn.get();
                    self.halt = c
                        .explain_writes(self.sql)
                        .map(|dml| c.explain_halt_begin(dml));
                }
                if *next < result.rows.len() {
                    *next += 1;
                    Ok(true)
                } else {
                    // Past the last row: the statement halts.
                    let r = self.halt();
                    self.finish(true);
                    r.map(|()| false)
                }
            }
            State::Done(_) => Ok(false),
        }
    }

    /// The deferred halt of a statement that writes, if it is pending.
    fn halt(&mut self) -> Result<()> {
        match (self.halt.take(), &mut self.conn) {
            (Some(h), RowsConn::Mut(c)) => c.write_stmt_halt(h),
            // (Nothing can have written through a shared connection: there
            // is nothing to commit.)
            (Some(h), RowsConn::Shared(c)) => {
                c.write_stmt_halt_ref(h);
                Ok(())
            }
            (None, _) => Ok(()),
        }
    }

    /// End the statement, releasing its locks (a reset halts a statement
    /// that writes, its error unreported).
    fn finish(&mut self, completed: bool) {
        let _ = self.halt();
        let done = match &self.state {
            State::Select { run, .. } => State::Done(Columns::Borrowed(run.columns())),
            State::Rows { .. } => State::Done(Columns::Owned(Vec::new())),
            State::Done(_) => {
                self.conn.get().misc.stmt_end(self.live.take());
                return;
            }
        };
        match core::mem::replace(&mut self.state, done) {
            State::Select { run, .. } => {
                self.conn.get().select_run_finish(run, self.sql, completed)
            }
            State::Rows { result, .. } => self.state = State::Done(Columns::Owned(result.columns)),
            State::Done(_) => {}
        }
        self.conn.get().misc.stmt_end(self.live.take());
    }

    /// Every remaining row, collected (errors not located).
    pub(super) fn collect_raw(mut self) -> Result<QueryResult> {
        // A complete result is handed over as is.
        if let State::Rows { result, next: 0 } = &mut self.state {
            let result = core::mem::take(result);
            self.state = State::Done(Columns::Owned(Vec::new()));
            return Ok(result);
        }
        let columns = self.columns().to_vec();
        let mut rows = Vec::new();
        while self.advance()? {
            rows.push(self.current().to_vec());
        }
        Ok(QueryResult { columns, rows })
    }
}

impl Drop for Rows<'_> {
    fn drop(&mut self) {
        self.finish(false);
    }
}

/// One result row of a [`Rows`], borrowed from the running statement until
/// the next [`Rows::next`].
///
/// Columns are numbered from 0 (or found by name with
/// [`column_index`](Self::column_index)). Reading a column through
/// [`get_ref`](Self::get_ref) or [`get_bytes`](Self::get_bytes) borrows the
/// value; [`get`](Self::get) and [`to_vec`](Self::to_vec) copy it out;
/// [`column_type`](Self::column_type) tells its storage class.
#[derive(Clone, Copy)]
pub struct Row<'r> {
    data: RowData<'r>,
    /// The result column names.
    columns: &'r [String],
}

#[derive(Clone, Copy)]
enum RowData<'r> {
    Mem(&'r [Mem]),
    Values(&'r [Value]),
}

impl core::fmt::Debug for Row<'_> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_list()
            .entries((0..self.len()).filter_map(|i| self.get_ref(i)))
            .finish()
    }
}

impl<'r> Row<'r> {
    /// The number of columns.
    pub fn len(&self) -> usize {
        match self.data {
            RowData::Mem(m) => m.len(),
            RowData::Values(v) => v.len(),
        }
    }

    /// Whether the row has no columns.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// A borrowed view of column `i` (`sqlite3_column_*`), `None` past the
    /// last column.
    ///
    /// Text that is not valid UTF-8 reads as `""` here (as through
    /// [`Text::as_str`](crate::Text::as_str)); [`get`](Self::get) and
    /// [`get_bytes`](Self::get_bytes) return its exact bytes.
    pub fn get_ref(&self, i: usize) -> Option<ValueRef<'r>> {
        Some(match self.data {
            RowData::Mem(m) => mem_ref(m.get(i)?),
            RowData::Values(v) => match v.get(i)? {
                Value::Null => ValueRef::Null,
                Value::Integer(n) => ValueRef::Integer(*n),
                Value::Real(r) => ValueRef::Real(*r),
                Value::Text(t) => ValueRef::Text(t.as_str()),
                Value::Blob(b) => ValueRef::Blob(b),
            },
        })
    }

    /// The bytes of column `i` if it is text or a blob (exact, even for
    /// text that is not valid UTF-8); `None` for another type or past the
    /// last column.
    pub fn get_bytes(&self, i: usize) -> Option<&'r [u8]> {
        match self.data {
            RowData::Mem(m) => {
                let m = m.get(i)?;
                (m.flags & MEM_NULL == 0 && m.flags & (MEM_STR | MEM_BLOB) != 0)
                    .then_some(m.z.as_slice())
            }
            RowData::Values(v) => match v.get(i)? {
                Value::Text(t) => Some(t.as_bytes()),
                Value::Blob(b) => Some(b),
                _ => None,
            },
        }
    }

    /// An owned copy of column `i`, `None` past the last column.
    pub fn get(&self, i: usize) -> Option<Value> {
        match self.data {
            RowData::Mem(m) => m.get(i).map(mem_to_value),
            RowData::Values(v) => v.get(i).cloned(),
        }
    }

    /// An owned copy of every column.
    pub fn to_vec(&self) -> Vec<Value> {
        match self.data {
            RowData::Mem(m) => m.iter().map(mem_to_value).collect(),
            RowData::Values(v) => v.to_vec(),
        }
    }

    /// The result column names (`sqlite3_column_name`), in order.
    pub fn column_names(&self) -> &'r [String] {
        self.columns
    }

    /// The index of the column named `name`, compared case-insensitively
    /// (ASCII); the first one when several have that name. `None` if there
    /// is none.
    pub fn column_index(&self, name: &str) -> Option<usize> {
        self.columns
            .iter()
            .position(|c| c.eq_ignore_ascii_case(name))
    }

    /// A borrowed view of the column named `name` (see
    /// [`column_index`](Self::column_index) and [`get_ref`](Self::get_ref)),
    /// `None` if there is none.
    pub fn get_ref_by_name(&self, name: &str) -> Option<ValueRef<'r>> {
        self.get_ref(self.column_index(name)?)
    }

    /// An owned copy of the column named `name` (see
    /// [`column_index`](Self::column_index)), `None` if there is none.
    pub fn get_by_name(&self, name: &str) -> Option<Value> {
        self.get(self.column_index(name)?)
    }

    /// The storage class of column `i`'s value (`sqlite3_column_type`):
    /// the type the value has, which with SQLite's dynamic typing need not
    /// match the column's declared type. `None` past the last column.
    pub fn column_type(&self, i: usize) -> Option<ValueType> {
        Some(match self.data {
            RowData::Mem(m) => {
                let f = m.get(i)?.flags;
                if f & MEM_NULL != 0 {
                    ValueType::Null
                } else if f & MEM_INT != 0 {
                    ValueType::Integer
                } else if f & (MEM_REAL | MEM_INTREAL) != 0 {
                    ValueType::Real
                } else if f & MEM_STR != 0 {
                    ValueType::Text
                } else if f & MEM_BLOB != 0 {
                    ValueType::Blob
                } else {
                    ValueType::Null
                }
            }
            RowData::Values(v) => v.get(i)?.value_type(),
        })
    }
}

/// The [`ValueRef`] of a result register (`sqlite3_column_*`; see
/// [`mem_to_value`]).
fn mem_ref(m: &Mem) -> ValueRef<'_> {
    let f = m.flags;
    if f & MEM_NULL != 0 {
        ValueRef::Null
    } else if f & MEM_INT != 0 {
        ValueRef::Integer(m.i)
    } else if f & MEM_INTREAL != 0 {
        ValueRef::Real(m.i as f64)
    } else if f & MEM_REAL != 0 {
        ValueRef::Real(m.r)
    } else if f & MEM_STR != 0 {
        ValueRef::Text(core::str::from_utf8(&m.z).unwrap_or(""))
    } else if f & MEM_BLOB != 0 {
        // A zero-filled blob's row is materialized (see `Rows::advance`).
        ValueRef::Blob(&m.z)
    } else {
        ValueRef::Null
    }
}
