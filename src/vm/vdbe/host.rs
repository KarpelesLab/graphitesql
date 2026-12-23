//! The connection services a running program reaches (`sqlite3 *db` as
//! the VDBE and the SQL functions see it): the counters behind
//! `last_insert_rowid()` / `changes()`, the PRNG of `random()`, application
//! functions and aggregates, shared-cache table locks, and the statements
//! the virtual tables of `crate::vtab` prepare and run.
//!
//! Implemented by the connection (a query's program) and by a field-wise
//! view of it (a write program, which holds the pager mutably). Every
//! method has a connection-less default.

use crate::error::Result;
use crate::value::Value;
use alloc::vec::Vec;

/// See the [module documentation](self).
pub trait FuncHost {
    /// `PRAGMA data_version` of database `i_db` (`BTREE_DATA_VERSION`):
    /// stable across the connection's own commits, changed by another
    /// connection's. `None` when the host does not track it.
    fn data_version(&self, _i_db: i32) -> Option<i64> {
        None
    }
    /// `last_insert_rowid()` — rowid of the most recently inserted row.
    fn last_insert_rowid(&self) -> i64 {
        0
    }
    /// `changes()` — rows modified by the most recent INSERT/UPDATE/DELETE.
    fn changes(&self) -> i64 {
        0
    }
    /// Whether `PRAGMA case_sensitive_like` is ON for this connection, making the
    /// `LIKE` operator and the `like()` function compare ASCII case-sensitively
    /// (`GLOB` is always case-sensitive regardless). Default `false` — SQLite's
    /// case-insensitive default — for the rowless/connection-less contexts.
    fn case_sensitive_like(&self) -> bool {
        false
    }
    /// `total_changes()` — rows modified since the connection opened.
    fn total_changes(&self) -> i64 {
        0
    }
    /// The VM's `OP_TableLock`: take a shared-cache read or write lock on
    /// `table` for the running statement (`sqlite3BtreeLockTable`). The
    /// default (no shared cache) always succeeds.
    fn table_lock(&self, _table: &str, _write: bool) -> Result<()> {
        Ok(())
    }
    /// One pseudo-random `i64`, advancing the connection's generator — backs
    /// `random()` and `randomblob()`. The default (no connection in scope, e.g.
    /// rowless constant evaluation) is a fixed 0.
    fn next_random(&self) -> i64 {
        0
    }
    /// Invoke a user-defined scalar function registered on the connection (via
    /// `Connection::register_function`) with its evaluated argument values.
    /// Returns `None` when no function is registered under `name` (lowercased), so
    /// the caller can fall back to "no such function". The default is `None`.
    fn call_udf(&self, _name: &str, _args: &[Value]) -> Option<Result<Value>> {
        None
    }
    /// A fresh accumulator of the user-defined aggregate function `name`
    /// (lowercased) registered on the connection
    /// (`Connection::register_aggregate_function`), for the VM's
    /// `OP_AggStep`. `None` when there is no such aggregate.
    fn new_app_aggregate(
        &self,
        _name: &str,
    ) -> Option<alloc::boxed::Box<dyn crate::connection::AggregateFunction>> {
        None
    }
    /// The VM's `pragma_<name>` eponymous virtual tables (pragma.c
    /// `pragmaVtabFilter`): run `PRAGMA [schema.]name[=arg]` on the
    /// connection and return its result rows. `None` when the host cannot
    /// run pragmas (the connection-less defaults, a write statement's
    /// field-wise view).
    fn vtab_pragma_rows(
        &self,
        _schema: Option<&str>,
        _name: &str,
        _arg: Option<&Value>,
    ) -> Option<Result<Vec<Vec<Value>>>> {
        None
    }
    /// `sqlite3_prepare_v2` for the VM's `bytecode` / `tables_used` /
    /// `sqlite_stmt` tables: the program of the first statement of `sql`,
    /// compiled on the connection but not run. `None` when the host cannot
    /// compile statements.
    fn vtab_prepare(&self, _sql: &str) -> Option<Result<crate::vm::vdbe::Vdbe>> {
        None
    }
    /// Run the query `sql` on the connection for a virtual table
    /// (`tables_used`, `completion`): its rows.
    fn vtab_query(&self, _sql: &str) -> Option<Result<Vec<Vec<Value>>>> {
        None
    }
    /// The statements of the connection (`sqlite_stmt`), oldest first.
    fn vtab_live_stmts(&self) -> Option<Vec<crate::vtab::vm_stmt::LiveStmt>> {
        None
    }
    /// The array bound to parameter `var` (`carray`).
    fn vtab_carray(&self, _var: i64) -> Option<alloc::rc::Rc<crate::vtab::vm_carray::CArray>> {
        None
    }
    /// Whether an array is bound to parameter `var`: `OP_Variable` gives
    /// the NULL it reads the pointer mark.
    fn vm_pointer_param(&self, _var: i32) -> bool {
        false
    }
    /// `db->autoCommit` for the VM's virtual tables: whether the end of the
    /// running statement commits (`xSync` / `xCommit` at `OP_Halt`).
    fn vm_autocommit(&self) -> bool {
        true
    }
    /// `db->nSavepoint` (the open SAVEPOINTs) for the VM's virtual tables.
    fn vm_savepoint_depth(&self) -> i32 {
        0
    }
    /// Whether the read-only statement running could be run again on the
    /// write path, for a virtual table that writes from a SELECT (FTS3's
    /// `optimize()`, `fts5vocab` flushing its table's pending terms):
    /// [`VtabCtx::writer`](crate::vm::codegen::vtab::VtabCtx::writer) then
    /// reports [`VTAB_SELECT_WRITES`](crate::vm::codegen::vtab::VTAB_SELECT_WRITES)
    /// instead of a read-only database.
    fn vm_select_can_write(&self) -> bool {
        false
    }
    /// `db->nVdbeWrite > 0`: a statement that writes (INSERT, UPDATE,
    /// DELETE; not a SELECT run on the write path) is running, so a
    /// module's nested `SAVEPOINT` fails `SQLITE_BUSY` (FTS3's
    /// `optimize()`).
    fn vm_write_stmt_active(&self) -> bool {
        false
    }
    /// Lend the connection's authorizer callback (`db->xAuth`) to a
    /// virtual table preparing one of its internal statements: `None` when
    /// none is set. Give it back with
    /// [`vtab_auth_restore`](Self::vtab_auth_restore).
    fn vtab_auth_take(&self) -> Option<alloc::boxed::Box<crate::vm::codegen::auth::AuthFn>> {
        None
    }
    /// Give back the callback [`vtab_auth_take`](Self::vtab_auth_take) lent.
    fn vtab_auth_restore(&self, _cb: alloc::boxed::Box<crate::vm::codegen::auth::AuthFn>) {}
    /// The connection's statement-expiry epoch
    /// (`sqlite3ExpirePreparedStatements`): a statement a module cached at
    /// an older epoch is prepared again before its next use.
    fn vtab_stmt_epoch(&self) -> u64 {
        0
    }
    /// The connection state shared with the code generator (`None`
    /// without a connection).
    fn vtab_conn_ext(&self) -> Option<alloc::rc::Rc<crate::vtab::vm_stmt::VmConnExt>> {
        None
    }
}
