//! The database connection (`sqlite3 *db`): the [`Connection`] API and its
//! state.
//!
//! A statement is parsed ([`crate::sql`]), compiled by the SQLite-port code
//! generator to the VDBE program SQLite emits ([`crate::vm::codegen`], with
//! the connection's program cache: `vm_route`) and run on the VM
//! ([`crate::vm::vdbe`]). Around the program the connection does what
//! `sqlite3_step` / `sqlite3VdbeHalt` do in C: locks and the statement
//! journal (a pager savepoint), autocommit, transaction control and
//! savepoints, deferred foreign keys at COMMIT, hooks, the authorizer,
//! sessions, and the TEMP and attached databases (`vm_route_ddl`). It also
//! owns what lives outside the VM: backup, incremental blob I/O, shared
//! cache, VACUUM's image copy, ATTACH / DETACH.
//!
//! The [`Connection`] reads (`query`) and writes (`execute`) over a writable
//! pager, an in-memory database, or — read-only — a WAL-mode database (the
//! `-wal` overlay is detected automatically).

mod auth;
mod backup;
mod blob;
mod canon_names;
mod caret;
mod constraint_code;
mod cte_limit;
mod defensive;
mod deferred_file;
mod dqs;
pub(crate) mod integrity;
mod raw_sql;
mod schema_reload;
mod session_strm;
mod shared_cache;
pub mod stmt;
mod vm_misc;
mod vm_route;
#[cfg(feature = "capi")]
pub(crate) use vm_route::{VmStream, mem_to_value};
mod params;
mod vm_route_ddl;
mod vm_vtab_txn;
mod walk;

use crate::btree::{IndexCursor, TableCursor};
use crate::error::{Error, Result};
use crate::format::record::decode_record;
use crate::pager::{PageSource, WritePager};
use crate::schema::Schema;
use crate::sql::ast::*;
use crate::sql::{self};
use crate::value::Value;
use crate::vfs::{OpenFlags, Vfs};
use crate::vtab::{DynVTabModule, VTabRegistry};
use alloc::boxed::Box;
use alloc::format;
use alloc::rc::Rc;
use alloc::string::{String, ToString};
use alloc::vec::Vec;
pub use params::Params;

#[doc(hidden)]
pub use backup::BackupState;
pub use backup::{Backup, BackupStep};
pub use blob::Blob;
pub use shared_cache::SharedCache;

/// What [`Connection::query_open`] started.
///
/// The running program is kept inline: boxing it would cost an allocation
/// per query, and the value is moved only once, when the query starts.
#[allow(clippy::large_enum_variant)]
pub(crate) enum Opened<'s> {
    /// The complete result.
    Rows(QueryResult),
    /// A `SELECT` running on the VM, to be stepped.
    Select(vm_route::SelectRun<'s>),
}

/// The result of a query: column labels and the materialized rows.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct QueryResult {
    /// Result column labels, in order.
    pub columns: Vec<String>,
    /// Result rows, each with one value per column.
    pub rows: Vec<Vec<Value>>,
}

/// The storage backing a connection: a writable pager, or a read-only page
/// source (e.g. a WAL-mode database opened read-only).
enum Backend {
    Write(Box<WritePager>),
    Read(Box<dyn PageSource>),
}

impl Backend {
    fn source(&self) -> &dyn PageSource {
        match self {
            Backend::Write(w) => w.as_ref(),
            Backend::Read(r) => r.as_ref(),
        }
    }
    fn writer(&mut self) -> Result<&mut WritePager> {
        match self {
            Backend::Write(w) => Ok(w),
            Backend::Read(_) => Err(Error::Error("attempt to write a readonly database".into())),
        }
    }
    fn wal_mode(&self) -> bool {
        matches!(self, Backend::Write(w) if w.wal_mode())
    }
}

/// A database connection. Supports reading (`query`) and writing (`execute`),
/// over a file or in memory.
///
/// # Threading model (roadmap C9d)
///
/// A `Connection` follows a **per-thread ("thread-confined") model**: it is used
/// by **one thread at a time**, and it is neither `Send` nor `Sync`. To use
/// graphite from a thread pool, give **each thread its own `Connection`** (open
/// the same file path from each worker — the built-in `StdVfs` coordinates
/// cross-`Connection` access to one file through a process-local lock manager and
/// a shared wal-index). Do not move a live `Connection` between threads or share
/// one behind a lock.
///
/// ## Why `Connection` is not `Send`
///
/// Making the *whole* `Connection` type `Send` was investigated for C9d. It is
/// blocked by state that is fundamentally single-threaded and cannot be converted
/// without an architectural refactor that is out of proportion to the payoff.
/// The exact, remaining blockers (as surfaced by `assert_send::<Connection>()`)
/// are:
///
/// 1. **`Box<dyn `[`File`](crate::vfs::File)`>`** in the pager. The default
///    `StdVfs` file handle ([`StdFile`](crate::vfs::std_file::StdFile)) *is*
///    `Send` (it is `Mutex`/`Arc`/atomics), but the always-available in-memory
///    VFS handle ([`MemoryFile`](crate::vfs::memory::MemoryFile)) is deliberately
///    `Rc`/`RefCell`-based and `!Send` (it backs `:memory:` and must work in
///    `no_std`/wasm with no atomics). Because a `Connection` stores the file as a
///    single erased `Box<dyn File>` — the same concrete type for both VFSs — the
///    type is `Send` only if **every** `File` impl is, which `MemoryFile` is not.
///    Making only the `StdVfs`-backed connection `Send` would require making
///    `Connection` generic over the file type (a large, pervasive refactor).
/// 2. **`Box<dyn `[`PageSource`]`>`** (the read-only
///    backend) — same erased-trait-object situation as (1).
/// 3. The **session recorder** (`RefCell<SessionState>`, shared with a
///    [`Session`](crate::session::Session) via reference counting):
///    `Send` would need `Arc<Mutex<…>>` (a `std`-only primitive), not the
///    single-threaded `Rc<RefCell<…>>` the per-thread model calls for.
/// 4. Registered **user functions/aggregates and virtual-table modules**
///    (`Box<dyn Fn …>` / `Box<dyn DynVTabModule>`): `Send` would require adding a
///    `+ Send` bound to those public trait objects, a breaking API change that
///    would forbid non-`Send` user closures — and that buys nothing while (1)/(2)
///    keep the type `!Send` regardless.
///
/// Net: the payoff (a `Send` `Connection`) is unreachable within a clean,
/// non-breaking change, so graphite ships the documented per-thread model above.
/// The page cache and page buffers use `Rc<Vec<u8>>` (single-threaded, cheap);
/// were the `File`/`PageSource` blocker ever removed (e.g. by making `Connection`
/// generic over the VFS), those `Rc`s would need to become `Arc` too.
///
/// The `!Send`-ness is deliberate and enforced: the following must **not**
/// compile (if it ever does, the per-thread model above has silently changed and
/// this decision should be revisited):
///
/// ```compile_fail
/// fn assert_send<T: Send>() {}
/// assert_send::<graphitesql::Connection>();
/// ```
pub struct Connection {
    backend: Backend,
    schema: Schema,
    /// The `main` database's file path (empty for an in-memory database), as
    /// reported by `PRAGMA database_list`.
    main_file: String,
    /// Attached databases (`ATTACH … AS name`), in attachment order, each with
    /// its own backend and schema. The `main` database is the fields above; this
    /// list holds everything attached after it.
    attached: Vec<AttachedDb>,
    /// The `temp` database (`CREATE TEMP …`), created lazily on first use and
    /// invisible to other connections. Reported at seq 1 by `database_list`.
    temp_db: Option<AttachedDb>,
    /// True between `BEGIN` and `COMMIT`/`ROLLBACK`; suppresses autocommit.
    in_tx: bool,
    /// Whether foreign-key constraints are enforced (`PRAGMA foreign_keys`).
    /// Off by default, matching SQLite.
    foreign_keys: bool,
    /// Whether `LIKE` compares ASCII case-sensitively (`PRAGMA
    /// case_sensitive_like`). Off by default (SQLite folds ASCII case in `LIKE`);
    /// `GLOB` is always case-sensitive regardless of this flag.
    case_sensitive_like: bool,
    /// Whether the connection is in read-only mode (`PRAGMA query_only`). When on,
    /// any statement that would write to a database — INSERT/UPDATE/DELETE, every
    /// CREATE/DROP/ALTER, VACUUM, and ANALYZE — fails with `attempt to write a
    /// readonly database`; reads and read-only transactions are unaffected. Off by
    /// default.
    query_only: bool,
    /// `SQLITE_CorruptRdOnly`: a statement of the open transaction failed
    /// with SQLITE_CORRUPT, so writes fail with it until the transaction
    /// ends, and its COMMIT fails and rolls it back.
    pub(super) corrupt_rdonly: core::cell::Cell<bool>,
    /// The statement being run is `PRAGMA writable_schema = …`, which SQLite
    /// runs without locking the database (the flag is set at prepare), so
    /// `lockBtree`'s page-count check does not apply to it.
    pub(super) skip_page_check: core::cell::Cell<bool>,
    /// Whether CHECK constraints are skipped on INSERT/UPDATE (`PRAGMA
    /// ignore_check_constraints`). NOT NULL, UNIQUE, and foreign keys are
    /// unaffected. Off by default, matching SQLite.
    ignore_check_constraints: bool,
    /// `PRAGMA defer_foreign_keys`: when on, *every* foreign-key constraint
    /// behaves as `DEFERRABLE INITIALLY DEFERRED` for the current transaction —
    /// violations are checked at COMMIT rather than immediately. SQLite resets
    /// this to off automatically at each COMMIT or ROLLBACK, so it must be
    /// re-enabled per transaction.
    defer_foreign_keys: core::cell::Cell<bool>,
    /// The rows an `OR FAIL` statement changed before it failed (they stay
    /// changed, and count in `changes()`).
    stmt_fail_changes: core::cell::Cell<i64>,
    /// Set by an `OR FAIL` conflict before it raises: tells the statement-level
    /// atomicity wrapper to keep the rows changed before the failure (rather than
    /// rolling the statement back, which is the `OR ABORT` default).
    stmt_keep_partial: core::cell::Cell<bool>,
    /// Set by an `OR ROLLBACK` conflict before it raises: the surrounding
    /// transaction must be unwound, not just the current statement.
    stmt_rollback_tx: core::cell::Cell<bool>,
    /// Set (by the VM DML path) when the running statement's program does not
    /// need a statement journal (`Vdbe.usesStmtJournal` is false) and the
    /// main database's statement savepoint was therefore released before the
    /// program ran. See [`Connection::run_dml_atomic`].
    stmt_sp_skipped: core::cell::Cell<bool>,
    /// Whether triggers may fire other triggers (`PRAGMA recursive_triggers`).
    /// Off by default, matching SQLite: triggers then fire only at the top level.
    recursive_triggers: bool,
    /// Rows projected by the most recent `RETURNING` clause, drained by
    /// [`execute_returning`](Self::execute_returning). Populated as a side effect
    /// of `INSERT`/`UPDATE`/`DELETE` execution when the statement has a
    /// `RETURNING` list.
    returning_rows: core::cell::RefCell<Vec<Vec<Value>>>,
    /// The column names of the most recent `RETURNING` clause's program.
    returning_cols: core::cell::RefCell<Vec<String>>,
    /// Count of open savepoints. Like `in_tx`, a non-zero count suppresses
    /// autocommit so changes accumulate until the outermost savepoint is released.
    open_savepoints: usize,
    /// The rowid of the most recently inserted row (`last_insert_rowid()`).
    last_insert_rowid: core::cell::Cell<i64>,
    /// Rows modified by the most recent INSERT/UPDATE/DELETE (`changes()`).
    changes: core::cell::Cell<i64>,
    /// Rows modified since the connection opened (`total_changes()`).
    total_changes: core::cell::Cell<i64>,
    /// During a cross-database view read, the database whose catalog unqualified
    /// table names resolve against (so a view's body reads its own database's
    /// tables). `Main` at all other times; nested subqueries inherit it. Set and
    /// restored around [`scan_db_view`](Self::scan_db_view).
    read_default: core::cell::Cell<DbRef>,
    /// The database the in-flight top-level `INSERT`/`UPDATE`/`DELETE` writes to,
    /// resolved *before* the write target is swapped into the active `main` slot
    /// (a temp table shadows main; an attached target keeps its name). `Main` at
    /// all other times. Read by [`dml_target_db`](Self::dml_target_db) so a
    /// three-part column qualifier is validated against the target's real
    /// database name, not the swap-relative one `unqualified_db` would report.
    write_target: core::cell::Cell<DbRef>,
    /// The database physically swapped into the active `main` slot for the
    /// duration of a write to a non-main target (`Some(target)` only while that
    /// swap is live — set *after* `swap_db`, cleared *before* the swap is undone,
    /// so it is `None` during the pre-swap prematerialize window). Read by
    /// [`resolve_db`](Self::resolve_db) to invert the qualifier→slot mapping for a
    /// schema-qualified reference in the write's WHERE/SET (its subqueries): the
    /// target's own name and `main` are physically exchanged by the swap, but the
    /// name→slot lookup is not, so `main.t` / `aux.u` would otherwise resolve to
    /// the wrong database.
    swap_active: core::cell::Cell<Option<DbRef>>,
    /// Virtual-table modules registered on this connection, keyed by the name
    /// that follows `USING` in `CREATE VIRTUAL TABLE`. Seeded with the built-in
    /// `series` module; a public registration API is roadmap D4.
    vtab_registry: VTabRegistry,
    /// State for `random()`/`randomblob()`, advanced one SplitMix64 step per
    /// value. Seeded from the system clock under `std` (so each process run
    /// differs, like SQLite reseeding from the OS) and from a fixed constant in
    /// `no_std` builds (which have no entropy source) — non-determinism that no
    /// differential test can observe either way.
    rng_state: core::cell::Cell<u64>,
    /// `SQLITE_DBCONFIG_DQS_DML` / `_DDL`: whether a double-quoted identifier
    /// that names no column is a string literal in DML / DDL statements.
    dqs_dml: core::cell::Cell<bool>,
    dqs_ddl: core::cell::Cell<bool>,
    /// The setting in force for the running statement (see `dqs`).
    dqs_now: core::cell::Cell<bool>,
    /// `PRAGMA cache_size` setting, round-tripped verbatim (a positive value is a
    /// page count, a negative value is KiB; default −2000). graphite keeps every
    /// page resident, so this is reported back but does not bound a real cache.
    cache_size: core::cell::Cell<i64>,
    /// `PRAGMA data_version`: the counter, and the main database's file
    /// change counter last seen (see [`vm_data_version`](Self::vm_data_version)).
    dv_counter: core::cell::Cell<i64>,
    dv_seen_cc: core::cell::Cell<Option<u64>>,
    /// `PRAGMA analysis_limit` — the row sample cap `ANALYZE` would use (0 =
    /// unlimited). graphite always analyzes fully, so this is advisory; it is
    /// stored and reported back like sqlite (which clamps a negative value to 0).
    analysis_limit: core::cell::Cell<i64>,
    /// `PRAGMA busy_timeout` — the lock-wait timeout in ms (0 = no wait): how long
    /// a lock held by another connection or process is waited for before giving
    /// up with `Busy`. Mirrored into every database pager (which waits on the
    /// write lock and at commit); reported back like sqlite (which clamps a
    /// negative value to 0).
    busy_timeout: core::cell::Cell<i64>,
    /// `PRAGMA journal_size_limit` — the cap (bytes) sqlite would shrink a
    /// rollback/WAL journal back to (-1 = no limit, the default). graphite's
    /// journal handling does not honor it, so it is advisory; it is stored and
    /// reported back like sqlite, which clamps any negative value to -1.
    journal_size_limit: core::cell::Cell<i64>,
    /// `PRAGMA secure_delete` (0=off, 1=on, 2=fast), round-tripped like sqlite.
    /// When non-zero, freed pages are zeroed (the pager honors it); a
    /// per-connection runtime setting, not persisted in the file.
    secure_delete: core::cell::Cell<i64>,
    /// `PRAGMA automatic_index` (default on). The join planner (`where_plan`)
    /// models automatic indexes, so it stands down while this is off.
    automatic_index: core::cell::Cell<bool>,
    /// `PRAGMA cell_size_check` (default off). graphite already validates btree
    /// cells on every read, so the flag is inert; it is stored and reported back
    /// like sqlite for drop-in compatibility.
    cell_size_check: core::cell::Cell<bool>,
    /// `PRAGMA synchronous` (0=OFF, 1=NORMAL, 2=FULL, 3=EXTRA; default FULL).
    /// graphite has no fsync-policy knob, so this is advisory; it is stored and
    /// reported back like sqlite.
    synchronous: core::cell::Cell<i64>,
    /// `PRAGMA temp_store` (0=DEFAULT, 1=FILE, 2=MEMORY). graphite holds temp data
    /// in the pager regardless, so this is advisory; stored and reported back.
    temp_store: core::cell::Cell<i64>,
    /// `PRAGMA threads` — the max auxiliary sort threads. graphite is
    /// single-threaded, so this is advisory; stored and reported back like sqlite.
    threads: core::cell::Cell<i64>,
    /// `PRAGMA soft_heap_limit` — an advisory memory cap (bytes, 0 = unlimited).
    /// graphite does not bound its heap, so it is stored and reported back like
    /// sqlite (which echoes the value on set). (`hard_heap_limit` is deliberately
    /// left inert: sqlite *enforces* it — a small value OOMs — which graphite can't
    /// replicate, so echoing it would diverge; it stays a reported-0 no-op.)
    soft_heap_limit: core::cell::Cell<i64>,
    /// `PRAGMA wal_autocheckpoint` — the WAL frame threshold that triggers an
    /// automatic checkpoint (default 1000). Advisory here; stored and reported back.
    wal_autocheckpoint: core::cell::Cell<i64>,
    /// User-defined scalar functions registered via
    /// [`register_function`](Self::register_function), keyed by lowercased name.
    /// Built-in functions take precedence; these fill otherwise-unknown names.
    functions: alloc::collections::BTreeMap<String, ScalarFunction>,
    /// User-defined scalar functions that also receive the connection, registered
    /// via [`register_function_with_conn`](Self::register_function_with_conn).
    conn_functions: alloc::collections::BTreeMap<String, ConnScalarFunction>,
    /// User-defined aggregate functions registered via
    /// [`register_aggregate_function`](Self::register_aggregate_function), keyed by
    /// lowercased name. Built-in aggregates take precedence.
    aggregates: alloc::collections::BTreeMap<String, AggregateFactory>,
    /// The active change-tracking session's shared recorder, if a [`Session`]
    /// has been created on this connection (roadmap D5). `None` when no session
    /// is active, in which case the write-path hook
    /// ([`record_session_change`](Self::record_session_change)) is a no-op.
    /// Shared with the caller's [`Session`] via reference counting so DML pushes
    /// changes into the session the caller holds.
    session: core::cell::RefCell<
        Option<alloc::rc::Rc<core::cell::RefCell<crate::session::SessionState>>>,
    >,
    /// The data-change notification callback, the equivalent of
    /// `sqlite3_update_hook`: invoked once per inserted/updated/deleted row with
    /// the operation, the (schema, table) it belongs to, and the rowid. `None`
    /// when no hook is registered.
    #[allow(clippy::type_complexity)]
    update_hook: core::cell::RefCell<Option<Box<dyn FnMut(UpdateOp, &str, &str, i64)>>>,
    /// The commit callback, the equivalent of `sqlite3_commit_hook`: invoked just
    /// before a transaction (explicit `COMMIT`, an autocommit write, or the
    /// finalizing release of an implicit transaction's outermost savepoint) is
    /// committed. Returning a non-zero value converts the commit into a rollback
    /// (and fires the [`rollback_hook`](Self::rollback_hook)). `None` when unset.
    #[allow(clippy::type_complexity)]
    commit_hook: core::cell::RefCell<Option<Box<dyn FnMut() -> i32>>>,
    /// The rollback callback, the equivalent of `sqlite3_rollback_hook`: invoked
    /// whenever a transaction rolls back (explicit `ROLLBACK`, or a commit vetoed
    /// by the [`commit_hook`](Self::commit_hook)). `None` when unset.
    #[allow(clippy::type_complexity)]
    rollback_hook: core::cell::RefCell<Option<Box<dyn FnMut()>>>,
    /// The authorizer callback, the equivalent of `sqlite3_set_authorizer`:
    /// consulted while preparing a statement with the action code, two
    /// action-specific string arguments (e.g. table and column), the database
    /// name and the trigger / view context. Returning
    /// [`SQLITE_DENY`](AuthResult::Deny) rejects the statement; `SQLITE_OK` allows
    /// it. `None` when unset.
    #[allow(clippy::type_complexity)]
    authorizer: core::cell::RefCell<
        Option<Box<dyn FnMut(i32, Option<&str>, Option<&str>, Option<&str>, Option<&str>) -> i32>>,
    >,
    /// Run-time limits (`sqlite3_limit`), indexed by [`crate::limits`] category.
    limits: core::cell::Cell<[i32; crate::limits::N]>,
    /// Defensive mode (`SQLITE_DBCONFIG_DEFENSIVE`): shadow tables are read-only
    /// to ordinary SQL. See [`Connection::set_defensive`].
    defensive: core::cell::Cell<bool>,
    /// Nesting depth of [`Connection::execute_params`]: the engine's own
    /// statements (a virtual table maintaining its shadow tables) run nested
    /// and are exempt from defensive mode, like SQLite's `nVdbeExec` test.
    exec_depth: core::cell::Cell<u32>,
    /// Recently parsed statement texts, most recent first — the analogue of
    /// reusing a prepared `sqlite3_stmt`: re-running the same SQL (a bound-
    /// parameter `INSERT` in a loop) clones the cached AST instead of
    /// re-tokenizing and re-parsing it. Parsing depends only on the text, so
    /// entries never need invalidating. See [`parse_cached`](Self::parse_cached).
    stmt_cache: core::cell::RefCell<Vec<(String, Statement)>>,
    /// Open incremental-BLOB handles ([`Blob`]), expired when their row changes.
    blob_watch: blob::BlobRegistry,
    /// Membership in a shared-cache in-memory database ([`SharedCache`]), whose
    /// table locks this connection's statements honor. `None` otherwise.
    shared_cache: Option<shared_cache::Member>,
    /// `PRAGMA read_uncommitted`: in shared-cache mode, read tables another
    /// connection has write-locked instead of failing with `SQLITE_LOCKED`.
    read_uncommitted: core::cell::Cell<bool>,
    /// planner package: the `sqlite_stat1` loads (`sqlite3AnalysisLoad`) since
    /// the schema with this cookie was loaded, oldest first. See
    /// [`vm_stat1_loaded`](Self::vm_stat1_loaded).
    vm_stat_loads: core::cell::RefCell<Option<VmStatLoads>>,
    /// The last authorizer run answered `SQLITE_IGNORE` to a column read or
    /// a function: SQLite then codes NULL for it (the VM does, replaying
    /// [`auth_ignores`](Self::auth_ignores) while it compiles).
    auth_ignored: core::cell::Cell<bool>,
    /// The calls of the last authorizer run with their answers, replayed
    /// while the VM compiles the statement again to run it.
    auth_ignores: core::cell::RefCell<Vec<crate::vm::codegen::auth::AuthAnswer>>,
    // -- CLI error offsets (compat tails) --
    /// `DBFLAG_EncodingFixed`: a statement has read the schema
    /// (`sqlite3ReadSchema`), which is what decides whether a parse-action
    /// error located at a statement's terminator keeps its byte offset (see
    /// `ParseLimits::schema_read`).
    schema_read: core::cell::Cell<bool>,
    // VM-auth (fields appended at the end):
    /// The last authorizer run answered `SQLITE_IGNORE` to a statement-level
    /// action and the program SQLite runs for the statement does nothing:
    /// the statement is a silent no-op.
    auth_noop: core::cell::Cell<bool>,
    /// The authorizer the VM's code generator consults while
    /// [`vm_authorize`](Self::vm_authorize) compiles a statement (instead of
    /// the replay of the last run's answers).
    vm_auth_live: core::cell::RefCell<Option<crate::vm::codegen::auth::Authorizer>>,
    // VM-cache (field appended at the end):
    /// Bumped whenever a database is attached or detached or TEMP is
    /// created: the VM's prepared programs address the databases by index
    /// (`iDb`), so the program cache is keyed on it.
    vm_aux_gen: core::cell::Cell<u64>,
    /// The text of a statement [`vm_stream_start`](Self::vm_stream_start)
    /// authorized (`sqlite3_prepare`) but could not run on the VM: the
    /// materialising path that runs it next does not authorize it again.
    auth_prepared: core::cell::RefCell<Option<String>>,
    // Fresh-file page size (field appended at the end):
    /// `db->nextPagesize`: the last `PRAGMA page_size = N`, which VACUUM
    /// applies (0 when never set).
    next_page_size: core::cell::Cell<i32>,
    /// `db->nextAutovac`: the last `PRAGMA auto_vacuum = N` (-1: none),
    /// which the next VACUUM applies.
    next_autovac: core::cell::Cell<i32>,
    // Schema generations (field appended at the end):
    /// `pSchema->iGeneration` of each database by lower-cased name (absent:
    /// 0): bumped each time SQLite would reload that schema from scratch
    /// (ALTER TABLE's `renameReloadSchema`, VACUUM).
    vm_schema_gen: core::cell::RefCell<alloc::collections::BTreeMap<String, u32>>,
    // DDL area (field appended at the end):
    /// The connection state of the pragmas the VM ports that graphitesql
    /// does not otherwise keep (`db->flags` bits with no effect here, the
    /// locking mode, the spill size, ...).
    vm_pragma: core::cell::RefCell<crate::vm::codegen::pragma::PragmaExtra>,
    // Misc modules (field appended at the end):
    /// The state of `bytecode` / `sqlite_stmt` / `carray` and the shell
    /// modules (`crate::vtab::vm_stmt`).
    pub(crate) misc: crate::vtab::vm_stmt::ConnMisc,
    // Stale schema (field appended at the end):
    /// The main catalog is the one a failed ALTER TABLE's `OP_ParseSchema`
    /// loaded inside a transaction, not the file's (SQLite keeps the
    /// reloaded in-memory schema after the statement rollback until a
    /// statement's schema-cookie check resets it): the statement-start
    /// cookie check leaves it alone. See `Connection::vm_stale_reset`.
    vm_stale_main: core::cell::Cell<bool>,
    /// The main catalog as the failing ALTER TABLE program left it, before
    /// the statement rollback (installed as the stale schema).
    vm_stale_catalog: core::cell::RefCell<Option<Schema>>,
    // Collations (field appended at the end):
    /// The connection's collating sequences and collation-needed callback
    /// (`db->aCollSeq`, `db->xCollNeeded`), shared with the statements it
    /// prepares.
    collations: Rc<crate::collation::Collations>,
}

/// planner package: `(schema cookie, sqlite_stat1 loads)`.
type VmStatLoads = (u32, Rc<Vec<Vec<crate::vm::schema::Stat1Row>>>);

/// SQLite authorizer action codes, passed to the callback registered with
/// [`Connection::set_authorizer`].
#[allow(missing_docs)]
pub mod auth_action {
    pub const CREATE_INDEX: i32 = 1;
    pub const CREATE_TABLE: i32 = 2;
    pub const CREATE_TEMP_INDEX: i32 = 3;
    pub const CREATE_TEMP_TABLE: i32 = 4;
    pub const CREATE_TEMP_TRIGGER: i32 = 5;
    pub const CREATE_TEMP_VIEW: i32 = 6;
    pub const CREATE_TRIGGER: i32 = 7;
    pub const CREATE_VIEW: i32 = 8;
    pub const DELETE: i32 = 9;
    pub const DROP_INDEX: i32 = 10;
    pub const DROP_TABLE: i32 = 11;
    pub const DROP_TRIGGER: i32 = 16;
    pub const DROP_VIEW: i32 = 17;
    pub const INSERT: i32 = 18;
    pub const PRAGMA: i32 = 19;
    pub const READ: i32 = 20;
    pub const SELECT: i32 = 21;
    pub const TRANSACTION: i32 = 22;
    pub const UPDATE: i32 = 23;
    pub const ATTACH: i32 = 24;
    pub const DETACH: i32 = 25;
    pub const ALTER_TABLE: i32 = 26;
    pub const REINDEX: i32 = 27;
    pub const ANALYZE: i32 = 28;
    pub const CREATE_VTABLE: i32 = 29;
    pub const DROP_VTABLE: i32 = 30;
    pub const FUNCTION: i32 = 31;
    pub const SAVEPOINT: i32 = 32;
    pub const DROP_TEMP_INDEX: i32 = 12;
    pub const DROP_TEMP_TABLE: i32 = 13;
    pub const DROP_TEMP_TRIGGER: i32 = 14;
    pub const DROP_TEMP_VIEW: i32 = 15;
    pub const RECURSIVE: i32 = 33;
}

/// The result of an authorizer callback (`SQLITE_OK` / `SQLITE_DENY` /
/// `SQLITE_IGNORE`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AuthResult {
    /// Allow the action (`SQLITE_OK`, 0).
    Ok = 0,
    /// Reject the whole statement with an authorization error (`SQLITE_DENY`, 1).
    Deny = 1,
    /// Disallow this action without failing the statement (`SQLITE_IGNORE`, 2).
    /// graphitesql accepts it for a column read or function call (the NULL
    /// substitution is not modeled) and treats it like `Deny` otherwise.
    Ignore = 2,
}

/// The kind of row change reported to an [update hook](Connection::register_update_hook).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UpdateOp {
    /// A row was inserted.
    Insert,
    /// A row was updated.
    Update,
    /// A row was deleted.
    Delete,
}

/// A user-defined scalar function: it receives its evaluated argument values and
/// returns a result [`Value`] (or an error). Registered with
/// [`Connection::register_function`].
pub type ScalarFunction = Box<dyn Fn(&[Value]) -> Result<Value>>;

/// A user-defined scalar function that is also handed the [`Connection`] it runs
/// on (SQLite's `sqlite3_context_db_handle`), so it can run its own read-only
/// queries. Registered with [`Connection::register_function_with_conn`].
pub type ConnScalarFunction = Box<dyn Fn(&Connection, &[Value]) -> Result<Value>>;

/// A user-defined aggregate's accumulator: `step` is called once per group row
/// with the evaluated argument values, then `finalize` produces the result.
/// A fresh accumulator is created (by the registered factory) for each group.
pub trait AggregateFunction {
    /// Fold one row's argument values into the accumulator.
    fn step(&mut self, args: &[Value]) -> Result<()>;
    /// Produce the aggregate's value for the group.
    fn finalize(&mut self) -> Result<Value>;
}

/// Builds a fresh [`AggregateFunction`] accumulator per group. Registered with
/// [`Connection::register_aggregate_function`].
pub type AggregateFactory = Box<dyn Fn() -> Box<dyn AggregateFunction>>;

/// Initial seed for a connection's `random()` generator. Under `std` it mixes
/// the wall clock so repeated invocations of the binary produce different
/// sequences; `no_std` builds, lacking any entropy source, fall back to a fixed
/// constant (the SplitMix64 golden-ratio increment).
fn initial_rng_seed() -> u64 {
    #[cfg(feature = "std")]
    {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0);
        nanos ^ 0x9E37_79B9_7F4A_7C15
    }
    #[cfg(not(feature = "std"))]
    {
        0x9E37_79B9_7F4A_7C15
    }
}

/// Which database an operation targets: `main`, the lazily-created `temp`
/// database, or an attached database by index.
#[derive(Clone, Copy, PartialEq, Eq)]
enum DbRef {
    Main,
    Temp,
    Attached(usize),
}

/// An attached database (`ATTACH 'file' AS name`): its own storage and catalog.
struct AttachedDb {
    /// The schema name given in `ATTACH … AS name`.
    name: String,
    /// The file path it was attached from (empty for an in-memory attachment).
    file: String,
    backend: Backend,
    schema: Schema,
}

impl Connection {
    fn from_pager(db: WritePager) -> Result<Connection> {
        // Read the catalog under a SHARED lock (waiting, like the pager's open,
        // for a writer that holds the file) so a concurrent commit in another
        // process is never read half-written.
        // (Queued like a busy-handler wait for the duration of the read.)
        db.set_busy_timeout(crate::pager::OPEN_BUSY_TIMEOUT_MS);
        let took = crate::util::busy::retry(crate::pager::OPEN_BUSY_TIMEOUT_MS, || {
            db.begin_autocommit_read()
        });
        db.set_busy_timeout(0);
        let took = took?;
        let schema = Schema::read(&db);
        if took {
            db.end_autocommit_read();
        }
        let schema = schema?;
        let backend = Backend::Write(Box::new(db));
        Ok(Connection {
            backend,
            schema,
            main_file: String::new(),
            attached: Vec::new(),
            temp_db: None,
            in_tx: false,
            foreign_keys: false,
            case_sensitive_like: false,
            query_only: false,
            corrupt_rdonly: core::cell::Cell::new(false),
            skip_page_check: core::cell::Cell::new(false),
            ignore_check_constraints: false,
            defer_foreign_keys: core::cell::Cell::new(false),
            stmt_keep_partial: core::cell::Cell::new(false),
            stmt_fail_changes: core::cell::Cell::new(0),
            stmt_rollback_tx: core::cell::Cell::new(false),
            stmt_sp_skipped: core::cell::Cell::new(false),
            recursive_triggers: false,
            returning_rows: core::cell::RefCell::new(Vec::new()),
            returning_cols: core::cell::RefCell::new(Vec::new()),
            open_savepoints: 0,
            last_insert_rowid: core::cell::Cell::new(0),
            changes: core::cell::Cell::new(0),
            total_changes: core::cell::Cell::new(0),
            read_default: core::cell::Cell::new(DbRef::Main),
            write_target: core::cell::Cell::new(DbRef::Main),
            swap_active: core::cell::Cell::new(None),
            vtab_registry: VTabRegistry::with_builtins(),
            rng_state: core::cell::Cell::new(initial_rng_seed()),
            dqs_dml: core::cell::Cell::new(true),
            dqs_ddl: core::cell::Cell::new(true),
            dqs_now: core::cell::Cell::new(true),
            cache_size: core::cell::Cell::new(-2000),
            dv_counter: core::cell::Cell::new(1),
            dv_seen_cc: core::cell::Cell::new(None),
            analysis_limit: core::cell::Cell::new(0),
            busy_timeout: core::cell::Cell::new(0),
            journal_size_limit: core::cell::Cell::new(-1),
            secure_delete: core::cell::Cell::new(0),
            automatic_index: core::cell::Cell::new(true),
            cell_size_check: core::cell::Cell::new(false),
            synchronous: core::cell::Cell::new(2),
            temp_store: core::cell::Cell::new(0),
            threads: core::cell::Cell::new(0),
            soft_heap_limit: core::cell::Cell::new(0),
            wal_autocheckpoint: core::cell::Cell::new(1000),
            functions: alloc::collections::BTreeMap::new(),
            conn_functions: alloc::collections::BTreeMap::new(),
            aggregates: alloc::collections::BTreeMap::new(),
            session: core::cell::RefCell::new(None),
            update_hook: core::cell::RefCell::new(None),
            commit_hook: core::cell::RefCell::new(None),
            rollback_hook: core::cell::RefCell::new(None),
            authorizer: core::cell::RefCell::new(None),
            limits: core::cell::Cell::new(crate::limits::DEFAULTS),
            defensive: core::cell::Cell::new(false),
            exec_depth: core::cell::Cell::new(0),
            stmt_cache: core::cell::RefCell::new(Vec::new()),
            blob_watch: blob::BlobRegistry::default(),
            shared_cache: None,
            read_uncommitted: core::cell::Cell::new(false),
            vm_stat_loads: core::cell::RefCell::new(None),
            auth_ignored: core::cell::Cell::new(false),
            auth_ignores: core::cell::RefCell::new(Vec::new()),
            schema_read: core::cell::Cell::new(false),
            auth_noop: core::cell::Cell::new(false),
            vm_auth_live: core::cell::RefCell::new(None),
            vm_aux_gen: core::cell::Cell::new(0),
            auth_prepared: core::cell::RefCell::new(None),
            next_page_size: core::cell::Cell::new(0),
            next_autovac: core::cell::Cell::new(-1),
            vm_schema_gen: core::cell::RefCell::new(alloc::collections::BTreeMap::new()),
            vm_pragma: Default::default(),
            misc: Default::default(),
            vm_stale_main: core::cell::Cell::new(false),
            vm_stale_catalog: core::cell::RefCell::new(None),
            collations: Default::default(),
        })
    }

    fn from_read_backend(backend: Box<dyn PageSource>) -> Result<Connection> {
        let backend = Backend::Read(backend);
        let schema = Schema::read(backend.source())?;
        Ok(Connection {
            backend,
            schema,
            main_file: String::new(),
            attached: Vec::new(),
            temp_db: None,
            in_tx: false,
            foreign_keys: false,
            case_sensitive_like: false,
            query_only: false,
            corrupt_rdonly: core::cell::Cell::new(false),
            skip_page_check: core::cell::Cell::new(false),
            ignore_check_constraints: false,
            defer_foreign_keys: core::cell::Cell::new(false),
            stmt_keep_partial: core::cell::Cell::new(false),
            stmt_fail_changes: core::cell::Cell::new(0),
            stmt_rollback_tx: core::cell::Cell::new(false),
            stmt_sp_skipped: core::cell::Cell::new(false),
            recursive_triggers: false,
            returning_rows: core::cell::RefCell::new(Vec::new()),
            returning_cols: core::cell::RefCell::new(Vec::new()),
            open_savepoints: 0,
            last_insert_rowid: core::cell::Cell::new(0),
            changes: core::cell::Cell::new(0),
            total_changes: core::cell::Cell::new(0),
            read_default: core::cell::Cell::new(DbRef::Main),
            write_target: core::cell::Cell::new(DbRef::Main),
            swap_active: core::cell::Cell::new(None),
            vtab_registry: VTabRegistry::with_builtins(),
            rng_state: core::cell::Cell::new(initial_rng_seed()),
            dqs_dml: core::cell::Cell::new(true),
            dqs_ddl: core::cell::Cell::new(true),
            dqs_now: core::cell::Cell::new(true),
            cache_size: core::cell::Cell::new(-2000),
            dv_counter: core::cell::Cell::new(1),
            dv_seen_cc: core::cell::Cell::new(None),
            analysis_limit: core::cell::Cell::new(0),
            busy_timeout: core::cell::Cell::new(0),
            journal_size_limit: core::cell::Cell::new(-1),
            secure_delete: core::cell::Cell::new(0),
            automatic_index: core::cell::Cell::new(true),
            cell_size_check: core::cell::Cell::new(false),
            synchronous: core::cell::Cell::new(2),
            temp_store: core::cell::Cell::new(0),
            threads: core::cell::Cell::new(0),
            soft_heap_limit: core::cell::Cell::new(0),
            wal_autocheckpoint: core::cell::Cell::new(1000),
            functions: alloc::collections::BTreeMap::new(),
            conn_functions: alloc::collections::BTreeMap::new(),
            aggregates: alloc::collections::BTreeMap::new(),
            session: core::cell::RefCell::new(None),
            update_hook: core::cell::RefCell::new(None),
            commit_hook: core::cell::RefCell::new(None),
            rollback_hook: core::cell::RefCell::new(None),
            authorizer: core::cell::RefCell::new(None),
            limits: core::cell::Cell::new(crate::limits::DEFAULTS),
            defensive: core::cell::Cell::new(false),
            exec_depth: core::cell::Cell::new(0),
            stmt_cache: core::cell::RefCell::new(Vec::new()),
            blob_watch: blob::BlobRegistry::default(),
            shared_cache: None,
            read_uncommitted: core::cell::Cell::new(false),
            vm_stat_loads: core::cell::RefCell::new(None),
            auth_ignored: core::cell::Cell::new(false),
            auth_ignores: core::cell::RefCell::new(Vec::new()),
            schema_read: core::cell::Cell::new(false),
            auth_noop: core::cell::Cell::new(false),
            vm_auth_live: core::cell::RefCell::new(None),
            vm_aux_gen: core::cell::Cell::new(0),
            auth_prepared: core::cell::RefCell::new(None),
            next_page_size: core::cell::Cell::new(0),
            next_autovac: core::cell::Cell::new(-1),
            vm_schema_gen: core::cell::RefCell::new(alloc::collections::BTreeMap::new()),
            vm_pragma: Default::default(),
            misc: Default::default(),
            vm_stale_main: core::cell::Cell::new(false),
            vm_stale_catalog: core::cell::RefCell::new(None),
            collations: Default::default(),
        })
    }

    /// Open an existing database for reading and writing through `vfs`. Creates
    /// (and recovers from) a `<path>-journal` companion file.
    pub fn open_vfs(vfs: &dyn Vfs, path: &str) -> Result<Connection> {
        let main = vfs.open(path, OpenFlags::READ_WRITE)?;
        // An empty file (one a new connection created and no transaction
        // has written yet) is a new, empty database.
        if main.size()? == 0 {
            drop(main);
            return Connection::create_vfs(vfs, path, 4096);
        }
        let journal = vfs.open_companion(&journal_path(path))?;
        let wal = vfs.open_companion(&wal_path(path))?;
        let mut c = Connection::from_pager(WritePager::open_wal(main, Some(journal), Some(wal))?)?;
        c.main_file = path.to_string();
        Ok(c)
    }

    /// Open an existing database read-only through `vfs`. If a `<path>-wal` file
    /// is present, its committed frames are overlaid so WAL-mode databases read
    /// correctly.
    pub fn open_readonly_vfs(vfs: &dyn Vfs, path: &str) -> Result<Connection> {
        let main = vfs.open(path, OpenFlags::READ_ONLY)?;
        let wal_path = wal_path(path);
        if vfs.exists(&wal_path)? {
            let mut wal = vfs.open(&wal_path, OpenFlags::READ_ONLY)?;
            let reader = crate::pager::WalReader::open(main, wal.as_mut())?;
            let mut c = Connection::from_read_backend(Box::new(reader))?;
            c.main_file = path.to_string();
            return Ok(c);
        }
        let mut c = Connection::from_read_backend(Box::new(WritePager::open(main, None)?))?;
        c.main_file = path.to_string();
        Ok(c)
    }

    /// Create a new, empty database through `vfs`.
    pub fn create_vfs(vfs: &dyn Vfs, path: &str, page_size: u32) -> Result<Connection> {
        let main = vfs.open(path, OpenFlags::READ_WRITE_CREATE)?;
        let journal = vfs.open_companion(&journal_path(path))?;
        let wal = vfs.open_companion(&wal_path(path))?;
        // (The file stays empty until a transaction writes it.)
        let main: Box<dyn crate::vfs::File> = if main.size()? == 0 {
            Box::new(deferred_file::DeferredFile::new(main))
        } else {
            main
        };
        let db = deferred_file::fresh_pager(WritePager::create_wal(
            main,
            Some(journal),
            Some(wal),
            page_size,
        )?)?;
        let mut c = Connection::from_pager(db)?;
        c.main_file = path.to_string();
        Ok(c)
    }

    /// Open an existing database file for reading and writing (requires `std`).
    #[cfg(feature = "std")]
    #[cfg_attr(docsrs, doc(cfg(feature = "std")))]
    pub fn open(path: &str) -> Result<Connection> {
        Connection::open_vfs(&crate::vfs::std_file::StdVfs::new(), path)
    }

    /// Open an existing database file read-only (requires `std`).
    #[cfg(feature = "std")]
    #[cfg_attr(docsrs, doc(cfg(feature = "std")))]
    pub fn open_readonly(path: &str) -> Result<Connection> {
        Connection::open_readonly_vfs(&crate::vfs::std_file::StdVfs::new(), path)
    }

    /// Create a new database file with the default 4096-byte page size (`std`).
    #[cfg(feature = "std")]
    #[cfg_attr(docsrs, doc(cfg(feature = "std")))]
    pub fn create(path: &str) -> Result<Connection> {
        Connection::create_vfs(&crate::vfs::std_file::StdVfs::new(), path, 4096)
    }

    /// Create a fresh in-memory database (`:memory:`), always available, with
    /// the default 4096-byte page size. See
    /// [`open_memory_with_page_size`](Self::open_memory_with_page_size).
    pub fn open_memory() -> Result<Connection> {
        Self::open_memory_with_page_size(4096)
    }

    /// Create a fresh in-memory database (`:memory:`) with an explicit page
    /// size, always available. Useful on memory-constrained targets, where a
    /// smaller page size lowers the per-page memory cost.
    ///
    /// `page_size` must be a power of two from 512 to 65536 inclusive (SQLite's
    /// `SQLITE_MIN_PAGE_SIZE`..=`SQLITE_MAX_PAGE_SIZE`).
    ///
    /// # Errors
    /// [`crate::error::Error`] if `page_size` is not a valid page size.
    pub fn open_memory_with_page_size(page_size: u32) -> Result<Connection> {
        let vfs = crate::vfs::memory::MemoryVfs::new();
        let main = vfs.open("main", OpenFlags::READ_WRITE_CREATE)?;
        let db = deferred_file::fresh_pager(WritePager::create(main, None, page_size)?)?;
        Connection::from_pager(db)
    }

    /// Open a read-write in-memory database from a serialized database image —
    /// the equivalent of `sqlite3_deserialize()`. `bytes` must be a complete
    /// SQLite database file (such as one produced by
    /// [`serialize`](Self::serialize) or written by `sqlite3`); the image is
    /// copied into a private in-memory VFS and opened.
    ///
    /// Always available (`no_std` too), so a database can be loaded from a byte
    /// buffer without any filesystem.
    ///
    /// # Errors
    /// [`crate::error::Error`] if `bytes` is not a valid database image.
    pub fn deserialize(bytes: &[u8]) -> Result<Connection> {
        let vfs = crate::vfs::memory::MemoryVfs::new();
        {
            let mut main = vfs.open("main", OpenFlags::READ_WRITE_CREATE)?;
            main.write_all_at(bytes, 0)?;
            main.sync()?;
        }
        Connection::open_vfs(&vfs, "main")
    }

    /// Replace this connection's `main` database with the database image `bytes`
    /// (a complete SQLite file, as produced by [`serialize`](Self::serialize) or
    /// written by `sqlite3`), the primitive behind an online backup's destination
    /// side. Registered callbacks (update / commit / rollback hooks), functions,
    /// collations, and PRAGMA settings are preserved — only the stored data and its
    /// schema change. The connection must not be inside an open transaction. The
    /// restored image is held in memory (as with [`deserialize`](Self::deserialize));
    /// persist it to a file afterward with [`serialize`](Self::serialize) if needed.
    pub fn restore_from(&mut self, bytes: &[u8]) -> Result<()> {
        if self.in_tx || self.open_savepoints > 0 {
            return Err(Error::Error(
                "cannot restore into a connection with an active transaction".into(),
            ));
        }
        let mut fresh = Connection::deserialize(bytes)?;
        core::mem::swap(&mut self.backend, &mut fresh.backend);
        core::mem::swap(&mut self.schema, &mut fresh.schema);
        self.last_insert_rowid.set(0);
        self.changes.set(0);
        Ok(())
    }

    /// The schema catalog.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }

    /// The rowid of the most recently inserted row on this connection, the
    /// equivalent of `sqlite3_last_insert_rowid()` (and of the SQL
    /// `last_insert_rowid()` function). Returns 0 if no row has ever been
    /// inserted. A successful `INSERT` into a rowid table updates it; other
    /// statements leave it unchanged.
    pub fn last_insert_rowid(&self) -> i64 {
        self.last_insert_rowid.get()
    }

    /// The number of rows modified, inserted, or deleted by the most recently
    /// completed `INSERT`/`UPDATE`/`DELETE` statement — the equivalent of
    /// `sqlite3_changes()` (and the SQL `changes()` function). Statements that
    /// are not `INSERT`/`UPDATE`/`DELETE` leave it unchanged.
    pub fn changes(&self) -> i64 {
        self.changes.get()
    }

    /// The total number of rows modified, inserted, or deleted by
    /// `INSERT`/`UPDATE`/`DELETE` statements since this connection was opened —
    /// the equivalent of `sqlite3_total_changes()` (and the SQL
    /// `total_changes()` function).
    pub fn total_changes(&self) -> i64 {
        self.total_changes.get()
    }

    /// Whether the connection is in autocommit mode — the equivalent of
    /// `sqlite3_get_autocommit()`. Autocommit is on by default and is turned off
    /// by a `BEGIN` (or an outermost `SAVEPOINT`) until the matching
    /// `COMMIT`/`ROLLBACK` (or `RELEASE`) restores it.
    pub fn is_autocommit(&self) -> bool {
        !self.in_tx && self.open_savepoints == 0
    }

    /// Run a single `SELECT` and return all rows.
    ///
    /// Also answers `PRAGMA`s and `EXPLAIN` / `EXPLAIN QUERY PLAN` of any
    /// statement (which is never executed). A plain `EXPLAIN` lists a program
    /// in SQLite's eight columns (`addr, opcode, p1, p2, p3, p4, p5,
    /// comment`). graphitesql does not run SQLite's VDBE, so the listing equals
    /// SQLite's byte-for-byte only where SQLite's program follows from the
    /// schema alone: constant and single-table `SELECT`s, `BEGIN`/`COMMIT`/
    /// `ROLLBACK`, single-row literal `INSERT … VALUES`, `DELETE`/`UPDATE` of
    /// one row by rowid (or of every row, for `DELETE`), and `CREATE TABLE`
    /// without automatic indexes — on plain rowid tables without indexes,
    /// triggers, constraints or column defaults where it matters. Any other
    /// statement gets SQLite's program skeleton (`Init`, the cursors opened,
    /// a `Noop` naming the native operation, `Halt`, `Transaction`, `Goto`).
    pub fn query(&self, sql: &str) -> Result<QueryResult> {
        self.query_params(sql, &Params::default())
    }

    /// Formerly ran a `SELECT` on an experimental register engine. Every
    /// statement now runs on the VM: this is [`query`](Self::query) for a
    /// `SELECT` (anything else is `Unsupported`).
    #[deprecated(note = "every statement runs on the VM; use `query`")]
    pub fn query_vdbe(&self, sql: &str) -> Result<QueryResult> {
        let Statement::Select(_) = sql::parse_one(sql)? else {
            return Err(Error::Unsupported("query_vdbe expects SELECT"));
        };
        self.query(sql)
    }

    /// Formerly switched an experimental register engine for `SELECT` on or
    /// off. Every statement now runs on the VM, so this does nothing.
    #[deprecated(note = "every statement runs on the VM; this is a no-op")]
    pub fn set_use_vdbe(&self, on: bool) {
        let _ = on;
    }

    /// Acquire the persistent read (`Shared`) lock on the main database's pager
    /// when a read runs *inside an explicit transaction* (`BEGIN …` or an open
    /// `SAVEPOINT`), matching SQLite's DEFERRED transaction semantics (ROADMAP
    /// C9a): `BEGIN` alone takes no lock; the lock is taken at the **first read**
    /// within the transaction and held until COMMIT/ROLLBACK, so a concurrent
    /// writer's commit-time upgrade to `Exclusive` BUSYs until this reader ends.
    ///
    /// A no-op for autocommit reads (no open transaction never blocks a writer)
    /// and for a read-only backend (no pager to lock). Idempotent — safe to call
    /// on every read; the pager only takes the lock once. Runs through `&self`:
    /// the pager's lock state is interior-mutable.
    fn ensure_read_txn_lock(&self) -> Result<()> {
        if (self.in_tx || self.open_savepoints > 0)
            && let Backend::Write(w) = &self.backend
        {
            self.with_busy_retry(|| w.begin_read_txn())?;
        }
        Ok(())
    }

    /// Run a lock-acquisition `op`, honouring `PRAGMA busy_timeout`: on
    /// [`Error::Busy`] (a foreign process holds an incompatible lock), sleep with
    /// SQLite's default busy handler's escalating delay schedule and retry until the
    /// timeout elapses, then give up with `Busy`. A zero/negative timeout does not
    /// wait (the historical graphite behaviour). Only side-effect-free lock
    /// *acquisition* points are wrapped — a retry re-attempts the acquisition, never
    /// partially-applied work — so this is always safe. `no_std` cannot sleep, so it
    /// runs `op` once (busy_timeout stays advisory there), matching the `std == CI`
    /// build where it blocks.
    fn with_busy_retry<T>(&self, op: impl FnMut() -> Result<T>) -> Result<T> {
        crate::util::busy::retry(self.busy_timeout.get(), op)
    }

    /// `sqlite3_busy_timeout`: set the lock-wait timeout (ms, `<= 0` = no busy
    /// handler) of this connection and every database pager it holds, which
    /// waits with it on the write lock and at commit.
    pub(super) fn set_busy_timeout_all(&self, ms: i64) {
        self.busy_timeout.set(ms);
        let backends = core::iter::once(&self.backend)
            .chain(self.attached.iter().map(|a| &a.backend))
            .chain(self.temp_db.iter().map(|t| &t.backend));
        for b in backends {
            if let Backend::Write(w) = b {
                w.set_busy_timeout(ms);
            }
        }
    }

    /// `sqlite3_wal_autocheckpoint`: the WAL frame threshold of every
    /// database of the connection.
    pub(super) fn set_wal_autocheckpoint_all(&self, frames: i64) {
        self.wal_autocheckpoint.set(frames);
        let backends = core::iter::once(&self.backend)
            .chain(self.attached.iter().map(|a| &a.backend))
            .chain(self.temp_db.iter().map(|t| &t.backend));
        for b in backends {
            if let Backend::Write(w) = b {
                w.set_wal_autocheckpoint(frames);
            }
        }
    }

    /// Statement-boundary coherency hook (ROADMAP C8c-2): revalidate every
    /// backend's read cache against the current on-disk change counter before a
    /// read statement touches any page.
    ///
    /// A pure read-only connection over a read-write file caches clean pages keyed
    /// by the database change counter; another in-process `Connection` may commit
    /// between statements and bump that counter. Calling `revalidate_cache` once
    /// per statement drops the cache exactly when the file changed, so the reader
    /// always sees the newest committed data while still reusing cached pages when
    /// nothing changed. A no-op for write backends (a writer owns coherency through
    /// its lock) and for snapshot sources. Runs through `&self` (the cache state is
    /// interior-mutable). Covers the main database and every attached/temp one, so
    /// a cross-database read is coherent too.
    fn revalidate_read_caches(&self) {
        self.backend.source().revalidate_cache();
        if let Some(t) = &self.temp_db {
            t.backend.source().revalidate_cache();
        }
        for d in &self.attached {
            d.backend.source().revalidate_cache();
        }
    }

    /// Parse one statement, reusing the AST of a recently parsed identical
    /// text (see [`stmt_cache`](Self::stmt_cache)). Returns an owned clone, as
    /// execution consumes the statement.
    fn parse_cached(&self, sql: &str) -> Result<Statement> {
        /// Entries kept (a small LRU: a workload's hot statements).
        const CAPACITY: usize = 16;
        /// Longer texts (bulk scripts, huge literal `VALUES`) are not cached.
        const MAX_LEN: usize = 4096;
        let mut cache = self.stmt_cache.borrow_mut();
        if let Some(i) = cache.iter().position(|(k, _)| k == sql) {
            if i != 0 {
                let hit = cache.remove(i);
                cache.insert(0, hit);
            }
            self.skip_page_check
                .set(schema_reload::sets_writable_schema(&cache[0].1));
            return Ok(cache[0].1.clone());
        }
        let (stmt, deep) = sql::parser::parse_one_with_limits(sql, self.parse_limits())?;
        self.skip_page_check
            .set(schema_reload::sets_writable_schema(&stmt));
        // The statement's `cmd` action reads the schema (`sqlite3ReadSchema`),
        // except for the transaction-control and PRAGMA statements.
        if !matches!(
            stmt,
            Statement::Pragma(_)
                | Statement::Begin(_)
                | Statement::Commit
                | Statement::Rollback
                | Statement::Savepoint(_)
                | Statement::Release(_)
                | Statement::RollbackTo(_)
        ) {
            self.schema_read.set(true);
        }
        // A deeply nested tree is not worth a copy per execution.
        if sql.len() <= MAX_LEN && !deep {
            cache.truncate(CAPACITY - 1);
            cache.insert(0, (String::from(sql), stmt.clone()));
        }
        Ok(stmt)
    }

    /// Like [`query`](Self::query) but with bound parameters.
    ///
    /// The rows are collected from the same row-at-a-time run as
    /// [`prepare`](Self::prepare) + [`Statement::query`](stmt::Statement::query)
    /// steps; use those to read a large result without materializing it.
    pub fn query_params(&self, sql: &str, params: &Params) -> Result<QueryResult> {
        crate::util::stack::enter();
        let live = self.misc.stmt_begin(sql);
        let r = self.query_collect(sql, params, 0);
        self.misc.stmt_end(live);
        r.map_err(|e| self.locate_error(sql, e))
    }

    /// Run a query to completion, collecting its rows (no error location).
    /// `retry` counts the times it met a stale schema before its first row
    /// (`sqlite3Reprepare`).
    pub(crate) fn query_collect(
        &self,
        sql: &str,
        params: &Params,
        retry: usize,
    ) -> Result<QueryResult> {
        let mut slot = vm_route::RunSlot::default();
        let opened = self.query_open(sql, params, &mut slot)?;
        stmt::Rows::new(self, sql, params, opened, None, retry).collect_raw()
    }

    /// Give a position-less name-resolution error the source offset SQLite
    /// reports for it ([`caret::locate`]).
    fn locate_error(&self, sql: &str, e: Error) -> Error {
        // An offset the VM recorded (`sqlite3RecordErrorOffsetOfExpr`).
        let e = caret::vm_located(sql, e);
        match &e {
            Error::Error(m)
                if m.starts_with("no such column: ")
                    || m.starts_with("ambiguous column name: ")
                    || m.starts_with("parameters prohibited in ")
                    || m.starts_with("subqueries prohibited in ")
                    || m.starts_with("the \".\" operator prohibited in ") =>
            {
                match sql::parse_one(sql) {
                    Ok(stmt) => caret::locate(&stmt, sql, e),
                    Err(_) => e,
                }
            }
            _ => e,
        }
    }

    /// Start a query: a `SELECT` or `PRAGMA` the VM runs is started for
    /// row-at-a-time stepping ([`Opened::Select`], holding the statement's
    /// locks); any other row-producing statement (`EXPLAIN`, whose listing
    /// is computed from the compiled program at once, or a statement over a
    /// shared cache) is run to completion ([`Opened::Rows`]).
    pub(crate) fn query_open<'s>(
        &'s self,
        sql: &'s str,
        params: &'s Params,
        slot: &'s mut vm_route::RunSlot,
    ) -> Result<Opened<'s>> {
        let fast = self.vm_open_fast(sql, slot.hint.as_ref());
        self.query_open_with(sql, params, slot, fast)
    }

    /// [`query_open`](Self::query_open) given what
    /// [`vm_open_fast`](Self::vm_open_fast) already found for `sql`.
    pub(crate) fn query_open_with<'s>(
        &'s self,
        sql: &'s str,
        params: &'s Params,
        slot: &'s mut vm_route::RunSlot,
        fast: Option<Result<vm_route::FastStart>>,
    ) -> Result<Opened<'s>> {
        match fast {
            Some(Ok(fast)) => return Ok(Opened::Select(fast.start(self, params, slot))),
            Some(Err(e)) => return Err(e),
            None => {}
        }
        let stmt = self.parse_cached(sql)?;
        if self.shared_cache.is_some() {
            self.shared_cache_schema_check()?;
            self.shared_cache_refresh_ref()?;
        }
        let _dqs = self.dqs_scope(&stmt);
        // A statement `query` rejects (non-SELECT) is not prepared, so it is
        // not authorized either (the caller re-runs it through `execute`).
        if matches!(
            stmt,
            Statement::Select(_) | Statement::Pragma(_) | Statement::Explain { .. }
        ) && !self.run_authorizer(&stmt, sql)?
        {
            return Ok(Opened::Rows(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            }));
        }
        self.check_defensive(&stmt)?;
        // A bare autocommit `SELECT` takes a transient cross-process `Shared` lock for
        // the duration of the read (ROADMAP C9b-3), so a foreign process mid-write
        // can't be read torn. Acquired *before* revalidating the cache so the
        // change-counter read is itself covered, and released at statement end
        // (when a streamed `SELECT` finishes). A no-op inside an explicit
        // transaction (which holds its own lock) and for a read-only / in-memory
        // backend.
        let took_transient = if matches!(stmt, Statement::Select(_))
            && !self.in_tx
            && self.open_savepoints == 0
            && let Backend::Write(w) = &self.backend
        {
            self.with_busy_retry(|| w.begin_autocommit_read())?
        } else {
            false
        };
        let release = || {
            if took_transient && let Backend::Write(w) = &self.backend {
                w.end_autocommit_read();
            }
        };
        // Statement boundary: drop any read cache that a foreign commit has made
        // stale, so this statement sees the newest committed data (ROADMAP C8c-2).
        self.revalidate_read_caches();
        // ...and re-read a catalog another connection's DDL made stale.
        if let Err(e) = self.check_schema_cookie() {
            release();
            return Err(e);
        }
        let result = match stmt {
            Statement::Select(sel) => {
                if let Err(e) = self
                    .ensure_read_txn_lock()
                    .and_then(|()| self.check_cte_limit(&sel))
                {
                    release();
                    return Err(e);
                }
                if self.shared_cache.is_none() {
                    // Streamed: the run owns the transient lock now.
                    return self
                        .vm_open_select(sql, &sel, params, slot, took_transient)
                        .map(Opened::Select);
                }
                self.vm_query(sql, &sel, params)
            }
            Statement::Pragma(p) => {
                if self.shared_cache.is_none() {
                    // Streamed (a pragma takes no transient read lock).
                    return self.vm_open_pragma(&p, params, slot).map(Opened::Select);
                }
                self.vm_query_pragma(&p)
            }
            Statement::Explain { query_plan, stmt } => {
                if query_plan {
                    self.vm_explain_query_plan(&stmt, sql)
                } else if vm_route_ddl::is_ddl_kind(&stmt) {
                    self.vm_explain_ddl(&stmt, sql)
                } else {
                    self.vm_explain(&stmt)
                }
            }
            _ => Err(Error::Unsupported(
                "use execute() for non-SELECT statements",
            )),
        };
        release();
        self.shared_cache_end();
        result.map(Opened::Rows)
    }

    /// Execute a single non-`SELECT` statement, returning the number of rows
    /// affected (0 for DDL and transaction control).
    pub fn execute(&mut self, sql: &str) -> Result<usize> {
        self.execute_params(sql, &Params::default())
    }

    /// Register a virtual-table [`module`](crate::vtab::VTabModule) under `name`,
    /// the identifier used after `USING` in `CREATE VIRTUAL TABLE … USING <name>`.
    /// A module implementing [`VTabModule::update`](crate::vtab::VTabModule::update)
    /// makes its tables writable; the default leaves them read-only. Fails if a
    /// module is already registered under that name (case-insensitively).
    pub fn register_module(
        &mut self,
        name: &str,
        module: impl DynVTabModule + 'static,
    ) -> Result<()> {
        self.vtab_registry.register(name, Box::new(module))
    }

    /// Register a user-defined scalar function callable from SQL by `name`. `f`
    /// receives the evaluated argument values and returns a result [`Value`]. A
    /// built-in function of the same name takes precedence; registering an existing
    /// user function replaces it. The callback should validate its own argument
    /// count and types (returning an error otherwise), like SQLite's
    /// `sqlite3_create_function` callbacks.
    pub fn register_function(
        &mut self,
        name: &str,
        f: impl Fn(&[Value]) -> Result<Value> + 'static,
    ) {
        let name = name.to_ascii_lowercase();
        self.conn_functions.remove(&name);
        self.functions.insert(name, Box::new(f));
    }

    /// Remove a scalar or aggregate SQL function registered on this connection
    /// (the equivalent of `sqlite3_create_function` with NULL callbacks).
    /// Returns whether a function was removed. Built-in functions are not
    /// affected.
    pub fn unregister_function(&mut self, name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        let a = self.functions.remove(&name).is_some();
        let b = self.conn_functions.remove(&name).is_some();
        let c = self.aggregates.remove(&name).is_some();
        a || b || c
    }

    /// Like [`register_function`](Self::register_function), but `f` also receives
    /// the connection the statement runs on, so it can evaluate further queries
    /// with [`query`](Self::query) — the equivalent of a C function calling
    /// `sqlite3_context_db_handle` and preparing its own statements. Nested
    /// queries see the connection's current state; they should be read-only.
    /// Replaces any function of the same name registered either way.
    pub fn register_function_with_conn(
        &mut self,
        name: &str,
        f: impl Fn(&Connection, &[Value]) -> Result<Value> + 'static,
    ) {
        let name = name.to_ascii_lowercase();
        self.functions.remove(&name);
        self.conn_functions.insert(name, Box::new(f));
    }

    /// Register a user-defined aggregate function callable from SQL by `name`.
    /// `factory` builds a fresh [`AggregateFunction`] accumulator for each group;
    /// the engine calls `step` once per group row (with the evaluated arguments)
    /// then `finalize`. Built-in aggregates of the same name take precedence.
    pub fn register_aggregate_function(
        &mut self,
        name: &str,
        factory: impl Fn() -> Box<dyn AggregateFunction> + 'static,
    ) {
        self.aggregates
            .insert(name.to_ascii_lowercase(), Box::new(factory));
    }

    /// Register (or replace) a collating sequence callable as `COLLATE <name>`
    /// in SQL on **this connection** — `sqlite3_create_collation(db, name,
    /// SQLITE_UTF8, …)`. `cmp` compares two text values (text that is not
    /// valid UTF-8 reaches it through `String::from_utf8_lossy`). Names are
    /// case-insensitive; registering a built-in name (`NOCASE`, …) overrides
    /// it for explicit `COLLATE` uses on this connection.
    ///
    /// Other connections (even to the same file) do not see it, as in SQLite.
    /// A schema may name a sequence the connection lacks: only statements
    /// that need it fail (`no such collation sequence: X`), unless the
    /// [`collation_needed`](Self::collation_needed) callback supplies it.
    /// Works in `no_std` builds.
    pub fn create_collation<F>(&self, name: &str, cmp: F)
    where
        F: Fn(&str, &str) -> core::cmp::Ordering + 'static,
    {
        self.add_collation(crate::collation::CustomCollation::new(name, cmp));
    }

    /// [`create_collation`](Self::create_collation) for a comparator that
    /// takes the raw text bytes in encoding `enc` (`sqlite3_create_collation`
    /// with `SQLITE_UTF16LE` / `SQLITE_UTF16BE` / `SQLITE_UTF8`): values are
    /// translated to `enc` before each call. A name can be registered once
    /// per encoding; the registration in the database's encoding is
    /// preferred, else another one is used.
    pub fn create_collation_with_encoding<F>(
        &self,
        name: &str,
        enc: crate::collation::TextEncoding,
        cmp: F,
    ) where
        F: Fn(&[u8], &[u8]) -> core::cmp::Ordering + 'static,
    {
        self.add_collation(crate::collation::CustomCollation::with_encoding(
            name, enc, cmp,
        ));
    }

    /// Register (or replace, by name and encoding) a prepared
    /// [`CustomCollation`](crate::CustomCollation) on this connection.
    ///
    /// Replacing a sequence while statements of the connection are running
    /// is refused, as in SQLite: the registration is then left unchanged
    /// (see [`try_add_collation`](Self::try_add_collation), which reports
    /// it).
    pub fn add_collation(&self, coll: crate::collation::CustomCollation) {
        let _ = self.try_add_collation(coll);
    }

    /// [`create_collation`](Self::create_collation), reporting a refusal:
    /// replacing a sequence the connection has (a registration of the same
    /// name and encoding, or the built-in `BINARY`, `NOCASE`, `RTRIM`) while
    /// one of its statements is running (a [`Rows`](crate::Rows) not run to
    /// its end, a `query` / `execute` in progress) fails with
    /// `SQLITE_BUSY`, `unable to delete/modify collation sequence due to
    /// active statements` (`sqlite3_create_collation`). Registering a new
    /// name is always allowed.
    pub fn try_create_collation<F>(&self, name: &str, cmp: F) -> Result<()>
    where
        F: Fn(&str, &str) -> core::cmp::Ordering + 'static,
    {
        self.try_add_collation(crate::collation::CustomCollation::new(name, cmp))
    }

    /// [`create_collation_with_encoding`](Self::create_collation_with_encoding),
    /// reporting a refusal (see [`try_create_collation`](Self::try_create_collation)).
    pub fn try_create_collation_with_encoding<F>(
        &self,
        name: &str,
        enc: crate::collation::TextEncoding,
        cmp: F,
    ) -> Result<()>
    where
        F: Fn(&[u8], &[u8]) -> core::cmp::Ordering + 'static,
    {
        self.try_add_collation(crate::collation::CustomCollation::with_encoding(
            name, enc, cmp,
        ))
    }

    /// [`add_collation`](Self::add_collation), reporting a refusal (see
    /// [`try_create_collation`](Self::try_create_collation)).
    pub fn try_add_collation(&self, coll: crate::collation::CustomCollation) -> Result<()> {
        self.check_collation_change(self.collations.replaces(coll.name(), coll.encoding()))?;
        self.collations.add(coll);
        self.collations_changed();
        Ok(())
    }

    /// Remove every registration of the collating sequence `name` from this
    /// connection (`sqlite3_create_collation` with a NULL comparator).
    /// Returns whether one was registered (`false` too when the removal is
    /// refused because statements are running, see
    /// [`try_remove_collation`](Self::try_remove_collation)). The built-ins
    /// cannot be removed.
    pub fn remove_collation(&self, name: &str) -> bool {
        self.try_remove_collation(name).unwrap_or(false)
    }

    /// [`remove_collation`](Self::remove_collation), reporting a refusal:
    /// removing a registered sequence while a statement of the connection is
    /// running fails with `SQLITE_BUSY` (see
    /// [`try_create_collation`](Self::try_create_collation)).
    pub fn try_remove_collation(&self, name: &str) -> Result<bool> {
        self.check_collation_change(self.collations.has_name(name))?;
        let removed = self.collations.remove_collation(name);
        if removed {
            self.collations_changed();
        }
        Ok(removed)
    }

    /// Remove the registration of `name` for encoding `enc` only.
    pub fn remove_collation_encoding(
        &self,
        name: &str,
        enc: crate::collation::TextEncoding,
    ) -> bool {
        self.try_remove_collation_encoding(name, enc)
            .unwrap_or(false)
    }

    /// [`remove_collation_encoding`](Self::remove_collation_encoding),
    /// reporting a refusal (see [`try_remove_collation`](Self::try_remove_collation)).
    pub fn try_remove_collation_encoding(
        &self,
        name: &str,
        enc: crate::collation::TextEncoding,
    ) -> Result<bool> {
        self.check_collation_change(self.collations.replaces(name, enc))?;
        let removed = self.collations.remove_collation_encoding(name, enc);
        if removed {
            self.collations_changed();
        }
        Ok(removed)
    }

    #[cfg(feature = "capi")]
    /// Whether registering `name` for `enc` replaces a sequence the
    /// connection has (see [`Collations::replaces`](crate::Collations::replaces)).
    pub(crate) fn collations_replaces(
        &self,
        name: &str,
        enc: crate::collation::TextEncoding,
    ) -> bool {
        self.collations.replaces(name, enc)
    }

    /// `createCollation`'s check: an existing sequence (`replaces`) cannot
    /// be replaced or deleted while statements run (`db->nVdbeActive`).
    pub(crate) fn check_collation_change(&self, replaces: bool) -> Result<()> {
        if replaces && self.misc.n_active() > 0 {
            return Err(Error::Error(String::from(crate::error::COLLATION_BUSY)));
        }
        Ok(())
    }

    /// Install the collation-needed callback — `sqlite3_collation_needed`.
    /// When a statement being prepared names a collating sequence this
    /// connection does not have, `f` is called with the connection's
    /// registry, the database's text encoding and the missing name; it may
    /// register the sequence on the registry
    /// ([`Collations::create_collation`](crate::Collations::create_collation)),
    /// which the statement then uses. Replaces any previous callback.
    pub fn collation_needed<F>(&self, f: F)
    where
        F: Fn(&crate::collation::Collations, crate::collation::TextEncoding, &str) + 'static,
    {
        self.collations.set_collation_needed(Some(Rc::new(f)));
    }

    /// Remove the collation-needed callback.
    pub fn clear_collation_needed(&self) {
        self.collations.set_collation_needed(None);
    }

    /// A changed sequence changes how a schema's `COLLATE <name>` resolves
    /// (and invalidates the prepared programs, like SQLite's
    /// `sqlite3ExpirePreparedStatements`): drop the memoized catalog data.
    /// The indexes the planner stopped using for a missing sequence stay
    /// unused until the schema is reloaded (sqlite3KeyInfoOfIndex).
    fn collations_changed(&self) {
        let clear = |s: &crate::schema::Schema| {
            let marks = crate::vm::schema::VmSchema::carry_no_query(s);
            s.clear_memo();
            crate::vm::schema::VmSchema::set_no_query(s, marks);
        };
        clear(&self.schema);
        for db in self.attached.iter().chain(self.temp_db.as_ref()) {
            clear(&db.schema);
        }
    }

    /// The registry handle the statements this connection prepares resolve
    /// `COLLATE` names in.
    pub(crate) fn vm_collations(&self) -> Rc<crate::collation::Collations> {
        Rc::clone(&self.collations)
    }

    /// Register (or replace) a collating sequence on this connection — the
    /// older spelling of [`create_collation`](Self::create_collation)
    /// (which has no `Send` bound). Collations are per connection: other
    /// connections do not see it.
    pub fn register_collation<F>(&mut self, name: &str, cmp: F)
    where
        F: Fn(&str, &str) -> core::cmp::Ordering + Send + 'static,
    {
        self.create_collation(name, cmp);
    }

    /// Register a data-change notification callback — the equivalent of
    /// `sqlite3_update_hook`. `hook` is called once per row inserted, updated, or
    /// deleted by a subsequent statement, with the operation, the schema name
    /// (currently always `"main"`), the table name, and the rowid. Registering a
    /// new hook replaces any previous one.
    ///
    /// The callback must not modify the database (SQLite's rule); to keep this
    /// safe, the hook is temporarily removed while it runs, so a change it
    /// nonetheless triggers is not reported recursively.
    pub fn register_update_hook<F>(&self, hook: F)
    where
        F: FnMut(UpdateOp, &str, &str, i64) + 'static,
    {
        *self.update_hook.borrow_mut() = Some(Box::new(hook));
    }

    /// Remove any callback set by [`register_update_hook`](Self::register_update_hook).
    pub fn remove_update_hook(&self) {
        *self.update_hook.borrow_mut() = None;
    }

    /// Register a commit callback — the equivalent of `sqlite3_commit_hook`. The
    /// callback is invoked just before each transaction commits (an explicit
    /// `COMMIT`, an autocommit write statement, or the finalizing release of an
    /// implicit transaction's outermost savepoint). If it returns a non-zero
    /// value the commit is converted into a rollback (and the rollback hook, if
    /// any, fires). Registering a new hook replaces any previous one.
    ///
    /// The callback must not modify the database (SQLite's rule); it is
    /// temporarily removed while it runs, so a change it nonetheless attempts is
    /// not reported to it recursively.
    pub fn register_commit_hook<F>(&self, hook: F)
    where
        F: FnMut() -> i32 + 'static,
    {
        *self.commit_hook.borrow_mut() = Some(Box::new(hook));
    }

    /// Remove any callback set by [`register_commit_hook`](Self::register_commit_hook).
    pub fn remove_commit_hook(&self) {
        *self.commit_hook.borrow_mut() = None;
    }

    /// Register a rollback callback — the equivalent of `sqlite3_rollback_hook`.
    /// The callback is invoked whenever a transaction rolls back (an explicit
    /// `ROLLBACK`, or a commit vetoed by the commit hook). Registering a new hook
    /// replaces any previous one. As with the other hooks it is removed while it
    /// runs so it cannot recurse.
    pub fn register_rollback_hook<F>(&self, hook: F)
    where
        F: FnMut() + 'static,
    {
        *self.rollback_hook.borrow_mut() = Some(Box::new(hook));
    }

    /// Remove any callback set by [`register_rollback_hook`](Self::register_rollback_hook).
    pub fn remove_rollback_hook(&self) {
        *self.rollback_hook.borrow_mut() = None;
    }

    /// Fire the commit hook (if any), returning `true` when it vetoed the commit
    /// (returned non-zero). The hook is detached while it runs so it cannot
    /// recurse into itself. A no-op returning `false` when no hook is set.
    fn fire_commit_hook(&self) -> bool {
        let taken = self.commit_hook.borrow_mut().take();
        if let Some(mut hook) = taken {
            let veto = hook() != 0;
            // Restore unless the hook replaced itself while running.
            let mut slot = self.commit_hook.borrow_mut();
            if slot.is_none() {
                *slot = Some(hook);
            }
            veto
        } else {
            false
        }
    }

    /// Fire the rollback hook (if any). Detached while it runs so it cannot
    /// recurse.
    fn fire_rollback_hook(&self) {
        let taken = self.rollback_hook.borrow_mut().take();
        if let Some(mut hook) = taken {
            hook();
            let mut slot = self.rollback_hook.borrow_mut();
            if slot.is_none() {
                *slot = Some(hook);
            }
        }
    }

    /// Register an authorizer callback — the equivalent of
    /// `sqlite3_set_authorizer`. While preparing each statement the callback is
    /// consulted with an [action code](auth_action), two action-specific
    /// string arguments (e.g. a table and column, or a pragma name and value),
    /// the database name, and the innermost trigger or view the action comes
    /// from — the same calls, with the same arguments and in the same order, as
    /// SQLite makes (what the sqlite3 shell prints under `.auth on`): a `READ`
    /// per resolved column, a `FUNCTION` per function call, the nested
    /// `sqlite_master` writes of DDL, the compiled trigger programs of DML.
    /// Not reproduced: the internal statements of `ALTER TABLE` and `VACUUM`,
    /// and the `FUNCTION` checks SQLite makes when it codes a read of a column
    /// whose `DEFAULT` calls a function.
    ///
    /// Returning `SQLITE_DENY` (1) rejects the whole statement (`access to
    /// tbl.col is prohibited` for a `READ`, `not authorized to use function:
    /// NAME` for a `FUNCTION`, else `not authorized`); `SQLITE_OK` (0) allows
    /// it. `SQLITE_IGNORE` (2) of a `READ` or `FUNCTION` is accepted (SQLite
    /// would substitute NULL, which is not modeled) and of any other action
    /// rejects the statement.
    ///
    /// The callback is detached while it runs so it cannot recurse.
    pub fn set_authorizer<F>(&self, cb: F)
    where
        F: FnMut(i32, Option<&str>, Option<&str>, Option<&str>, Option<&str>) -> i32 + 'static,
    {
        *self.authorizer.borrow_mut() = Some(Box::new(cb));
        // sqlite3_set_authorizer expires the prepared statements (the
        // virtual tables' cached ones are prepared, and authorized, again).
        self.misc.stmt_epoch.set(self.misc.stmt_epoch.get() + 1);
    }

    /// Query or change a run-time limit — the equivalent of `sqlite3_limit`.
    ///
    /// `id` is one of the [`crate::limits`] categories. Returns the limit's
    /// prior value (or -1 for an unknown `id`). A negative `new_val` leaves the
    /// limit unchanged (a pure query); a value above the category's hard bound
    /// is clamped to it. Enforced categories include
    /// [`TRIGGER_STEPS`](crate::limits::TRIGGER_STEPS),
    /// [`SCHEMA`](crate::limits::SCHEMA) and [`CTES`](crate::limits::CTES).
    pub fn limit(&self, id: i32, new_val: i32) -> i32 {
        use crate::limits;
        if id < 0 || id as usize >= limits::N {
            return -1;
        }
        let i = id as usize;
        let mut all = self.limits.get();
        let old = all[i];
        if new_val >= 0 {
            let mut v = new_val.min(limits::HARD[i]);
            if id == limits::LENGTH && v < limits::MIN_LENGTH {
                v = limits::MIN_LENGTH;
            }
            all[i] = v;
            self.limits.set(all);
            // Parse-time limits shape what the statement cache holds.
            self.stmt_cache.borrow_mut().clear();
        }
        old
    }

    /// The parse-time limits (`EXPR_DEPTH`, `PARSER_DEPTH`, `COMPOUND_SELECT`).
    fn parse_limits(&self) -> sql::parser::ParseLimits {
        let l = self.limits.get();
        sql::parser::ParseLimits {
            expr_depth: l[crate::limits::EXPR_DEPTH as usize],
            parser_depth: l[crate::limits::PARSER_DEPTH as usize],
            compound_select: l[crate::limits::COMPOUND_SELECT as usize],
            schema_read: self.schema_read.get(),
        }
    }

    /// The current value of limit category `id` (a [`crate::limits`] constant).
    pub(crate) fn limit_value(&self, id: i32) -> i32 {
        self.limits.get()[id as usize]
    }

    /// `SQLITE_LIMIT_CTES`: reject a `SELECT` whose CTE expansion would reach
    /// the limit (`too many CTEs`), counting cursors as SQLite's expander does.
    fn check_cte_limit(&self, sel: &Select) -> Result<()> {
        self.check_cte_limit_with(|limit, view| cte_limit::check(sel, limit, view))
    }

    /// [`Self::check_cte_limit`] for a WITH-prefixed `INSERT`/`UPDATE`/`DELETE`.
    fn check_cte_limit_dml(&self, stmt: &Statement) -> Result<()> {
        self.check_cte_limit_with(|limit, view| cte_limit::check_dml(stmt, limit, view))
    }

    fn check_cte_limit_with(
        &self,
        run: impl FnOnce(i32, &dyn Fn(&str) -> Option<Select>) -> Result<()>,
    ) -> Result<()> {
        let limit = self.limit_value(crate::limits::CTES);
        let view = |name: &str| -> Option<Select> {
            let sql = self
                .temp_db
                .as_ref()
                .and_then(|t| cte_limit::view_sql_in(&t.schema, name))
                .or_else(|| cte_limit::view_sql_in(&self.schema, name))?;
            match sql::parse_one(&sql).ok()? {
                Statement::CreateView(cv) => Some(*cv.select),
                _ => None,
            }
        };
        run(limit, &view)
    }

    fn check_schema_limit(&self) -> Result<()> {
        let limit = self.limit_value(crate::limits::SCHEMA);
        // Each catalog counts its objects plus its own schema table.
        let over = |s: &Schema| s.objects().len() + 1 > limit.max(0) as usize;
        if over(&self.schema) || self.temp_db.as_ref().is_some_and(|d| over(&d.schema)) {
            return Err(Error::Error("too many schema objects".into()));
        }
        Ok(())
    }

    /// Remove any callback set by [`set_authorizer`](Self::set_authorizer).
    pub fn clear_authorizer(&self) {
        *self.authorizer.borrow_mut() = None;
        self.misc.stmt_epoch.set(self.misc.stmt_epoch.get() + 1);
    }

    /// Whether an authorizer is currently registered (a cheap pre-check so the
    /// classification walk is skipped entirely on the common no-authorizer path).
    pub(super) fn has_authorizer(&self) -> bool {
        self.authorizer.borrow().is_some()
    }

    /// Authorize a parsed statement before it runs, firing the authorizer for its
    /// statement-level action(s). Returns the authorization error on a denial.
    ///
    /// The statement's own code generator makes the calls
    /// ([`vm_authorize`](Self::vm_authorize)). Returns `Ok(false)` when an
    /// `SQLITE_IGNORE` answer made the statement a no-op.
    fn run_authorizer(&self, stmt: &Statement, sql: &str) -> Result<bool> {
        if self.auth_prepared.take().is_some_and(|t| t == sql) {
            return Ok(!self.auth_noop.get());
        }
        self.auth_noop.set(false);
        if !self.has_authorizer() {
            self.auth_ignored.set(false);
            return Ok(true);
        }
        self.vm_authorize(stmt, sql)?;
        Ok(!self.auth_noop.get())
    }

    /// Fire the update hook (if any) for one row change. Takes the callback out
    /// for the duration of the call so a reentrant change does not double-borrow
    /// or recurse; restores it afterward unless the callback replaced it.
    fn fire_update_hook(&self, op: UpdateOp, table: &str, rowid: i64) {
        let taken = self.update_hook.borrow_mut().take();
        if let Some(mut cb) = taken {
            cb(op, "main", table, rowid);
            let mut slot = self.update_hook.borrow_mut();
            if slot.is_none() {
                *slot = Some(cb);
            }
        }
    }

    /// Execute a `;`-separated script of one or more statements, like SQLite's
    /// `sqlite3_exec`. Each statement runs in order through the normal
    /// single-statement path (so per-statement `CREATE` text is preserved and
    /// each autocommits unless the script opens its own transaction); execution
    /// stops at the first error. `;` inside string literals, `--`/`/* */`
    /// comments, and `BEGIN…END` / `CASE…END` blocks does not split a statement.
    /// A `SELECT` runs and its rows are discarded (as `sqlite3_exec` does without
    /// a callback). [`execute`](Self::execute) stays single-statement.
    pub fn execute_batch(&mut self, sql: &str) -> Result<()> {
        for stmt in split_sql_script(sql) {
            if matches!(self.parse_cached(stmt), Ok(Statement::Select(_))) {
                self.query(stmt)?;
            } else {
                self.execute_params(stmt, &Params::default())?;
            }
        }
        Ok(())
    }

    /// Like [`execute`](Self::execute) but with bound parameters.
    pub fn execute_params(&mut self, sql: &str, params: &Params) -> Result<usize> {
        self.execute_params_hinted(sql, params, None)
    }

    /// [`execute_params`](Self::execute_params) with the program the
    /// statement's previous run found (see [`vm_route::DmlHint`]).
    pub(crate) fn execute_params_hinted(
        &mut self,
        sql: &str,
        params: &Params,
        hint: Option<&mut Option<vm_route::DmlHint>>,
    ) -> Result<usize> {
        if self.exec_depth.get() == 0 {
            self.settle_blob_tx()?;
        }
        crate::util::stack::enter();
        self.exec_depth.set(self.exec_depth.get() + 1);
        let live = self.misc.stmt_begin(sql);
        let r = if self.shared_cache.is_some() {
            let r = (if self.exec_depth.get() == 1 {
                self.refresh_schema().map(|_| ())
            } else {
                Ok(())
            })
            .and_then(|()| self.parse_cached(sql))
            .and_then(|stmt| self.shared_cache_admit(&stmt))
            .and_then(|()| self.execute_params_inner(sql, params, None));
            self.shared_cache_note_schema();
            r
        } else {
            self.execute_params_inner(sql, params, hint)
        };
        self.misc.stmt_end(live);
        let r = r.map_err(|e| self.classify_constraint(e));
        self.exec_depth.set(self.exec_depth.get() - 1);
        self.shared_cache_end();
        // Record the on-disk change counter this connection's own statement left
        // behind, so `PRAGMA data_version` does not mistake our own writes for a
        // foreign modification (sqlite's `SQLITE_FCNTL_DATA_VERSION` only tracks
        // *other* connections' commits). A read-only/in-memory backend has a
        // stable counter, so this is a cheap no-op there.
        let cc = self.backend.source().commit_token();
        self.dv_seen_cc.set(Some(cc));
        r.map_err(|e| self.locate_error(sql, e))
    }

    fn execute_params_inner(
        &mut self,
        sql: &str,
        params: &Params,
        hint: Option<&mut Option<vm_route::DmlHint>>,
    ) -> Result<usize> {
        if let Some(r) = self.vm_dml_fast(sql, params, hint) {
            return r;
        }
        let stmt = self.parse_cached(sql)?;
        let prev_dqs = self.dqs_now.get();
        self.dqs_enter(&stmt);
        let r = self.execute_parsed_stmt(stmt, sql, params);
        self.dqs_now.set(prev_dqs);
        r
    }

    fn execute_parsed_stmt(
        &mut self,
        stmt: Statement,
        sql: &str,
        params: &Params,
    ) -> Result<usize> {
        if !self.run_authorizer(&stmt, sql)? {
            return Ok(0);
        }
        self.check_defensive(&stmt)?;
        self.check_cte_limit_dml(&stmt)?;
        // Statement boundary: like the read path (`query_params`), drop any read
        // cache a foreign commit has made stale and refresh the durable page
        // bound before this statement touches pages — SQLite re-checks the file
        // version on every transaction start, reads and writes alike
        // (`pagerSharedLock`). A no-op mid-transaction (the write lock owns
        // coherency then).
        self.revalidate_read_caches();
        // Re-read a catalog another connection's DDL made stale (SQLite's
        // schema-cookie check at transaction start).
        self.check_schema_cookie_mut()?;
        // Transaction control: the program checks the transaction state,
        // then the connection applies the change (no autocommit around it).
        self.vm_route_txn(&stmt)?;
        match &stmt {
            Statement::Begin(ty) => {
                if self.in_tx {
                    return Err(Error::Error(
                        "cannot start a transaction within a transaction".into(),
                    ));
                }
                // `BEGIN IMMEDIATE` / `EXCLUSIVE`: main's `OP_Transaction`
                // (`sqlite3BtreeBeginTrans`) takes the write lock now, through
                // the busy handler, so no statement of the transaction can
                // later fail BUSY on it. On BUSY no transaction starts.
                if *ty != crate::sql::ast::TransactionType::Deferred
                    && self.open_savepoints == 0
                    && let Backend::Write(w) = &mut self.backend
                {
                    if *ty == crate::sql::ast::TransactionType::Exclusive {
                        w.begin_write_exclusive()?;
                    } else {
                        w.begin_write()?;
                    }
                }
                self.in_tx = true;
                return Ok(0);
            }
            Statement::Commit => {
                if !self.in_tx && self.open_savepoints == 0 {
                    return Err(Error::Error(
                        "cannot commit - no transaction is active".into(),
                    ));
                }
                self.blob_tx_guard("commit transaction")?;
                // sqlite3VdbeHalt: after an SQLITE_CORRUPT in the transaction
                // (SQLITE_CorruptRdOnly) the COMMIT fails and rolls it back.
                let corrupt = self.corrupt_rdonly.get();
                // Deferred foreign keys are verified here. On violation the
                // transaction stays open (SQLite leaves it active so the caller
                // can repair the data and COMMIT again) — nothing is committed.
                self.check_deferred_fks()?;
                // The VM's virtual tables: `sqlite3VtabSync`.
                self.vm_vtab_txn(vm_vtab_txn::VtabTxn::Sync)?;
                // The commit hook fires just before committing a *write*
                // transaction; a non-zero return converts the COMMIT to a
                // ROLLBACK (SQLite's `sqlite3_commit_hook` semantics).
                if corrupt
                    || (self.backend.writer()?.resident_dirty_pages() > 0
                        && self.fire_commit_hook())
                {
                    self.backend.writer()?.rollback();
                    let vtabs = self.vm_vtabs();
                    self.rollback_attached()?;
                    self.in_tx = false;
                    self.open_savepoints = 0;
                    self.defer_foreign_keys.set(false);
                    self.vm_vtab_txn_on(vtabs, vm_vtab_txn::VtabTxn::Rollback)?;
                    self.schema = Schema::read(self.backend.source())?;
                    self.fire_rollback_hook();
                    if corrupt {
                        self.corrupt_rdonly.set(false);
                        return Err(Error::Corrupt("database disk image is malformed".into()));
                    }
                    return Err(commit_hook_veto());
                }
                self.backend.writer()?.commit()?;
                // Cross-database transaction: commit the temp + attached
                // databases alongside main (a clean pager commit is a no-op).
                let vtabs = self.vm_vtabs();
                self.commit_attached()?;
                self.vm_vtab_txn_on(vtabs, vm_vtab_txn::VtabTxn::Commit)?;
                self.in_tx = false;
                self.open_savepoints = 0;
                // `PRAGMA defer_foreign_keys` is per-transaction: SQLite clears it
                // at each COMMIT/ROLLBACK.
                self.defer_foreign_keys.set(false);
                return Ok(0);
            }
            Statement::Savepoint(name) => {
                self.blob_tx_guard("open savepoint")?;
                // The VM's virtual tables: `sqlite3VtabSavepoint(BEGIN)`.
                let depth = self.open_savepoints as i32;
                self.vm_vtab_txn(vm_vtab_txn::VtabTxn::Savepoint(depth))?;
                self.backend.writer()?.savepoint(name);
                self.savepoint_attached(name)?;
                self.open_savepoints += 1;
                return Ok(0);
            }
            Statement::Release(name) => {
                self.blob_tx_guard("release savepoint")?;
                // A RELEASE that would commit the implicit transaction checks
                // the deferred foreign keys first: on a violation it fails and
                // everything stays open (sqlite3VdbeCheckFk in OP_Savepoint).
                if !self.in_tx && self.backend.writer()?.savepoint_position(name) == Some(0) {
                    self.check_deferred_fks()?;
                }
                self.backend.writer()?.release_savepoint(name)?;
                self.release_attached(name)?;
                self.open_savepoints = self.backend.writer()?.savepoint_depth();
                let depth = self.open_savepoints as i32;
                self.vm_vtab_txn(vm_vtab_txn::VtabTxn::Release(depth))?;
                // Releasing the outermost savepoint of an implicit transaction
                // finalizes it — verify deferred foreign keys first, then fire the
                // commit hook (a veto converts the finalizing commit to a rollback).
                if self.open_savepoints == 0 && !self.in_tx {
                    self.check_deferred_fks()?;
                    self.vm_vtab_txn(vm_vtab_txn::VtabTxn::Sync)?;
                    if self.backend.writer()?.resident_dirty_pages() > 0 && self.fire_commit_hook()
                    {
                        self.backend.writer()?.rollback();
                        let vtabs = self.vm_vtabs();
                        self.rollback_attached()?;
                        self.vm_vtab_txn_on(vtabs, vm_vtab_txn::VtabTxn::Rollback)?;
                        self.schema = Schema::read(self.backend.source())?;
                        self.fire_rollback_hook();
                        self.defer_foreign_keys.set(false);
                        return Err(commit_hook_veto());
                    } else {
                        self.backend.writer()?.commit()?;
                        let vtabs = self.vm_vtabs();
                        self.commit_attached()?;
                        self.vm_vtab_txn_on(vtabs, vm_vtab_txn::VtabTxn::Commit)?;
                        self.schema = crate::vm::schema::VmSchema::reread(
                            &self.schema,
                            Schema::read(self.backend.source())?,
                        );
                    }
                    // Finalizing the implicit transaction returns to autocommit —
                    // clear the per-transaction defer flag (as COMMIT does).
                    self.defer_foreign_keys.set(false);
                }
                return Ok(0);
            }
            Statement::RollbackTo(name) => {
                self.backend.writer()?.rollback_to_savepoint(name)?;
                self.abort_write_blobs();
                self.rollback_to_attached(name)?;
                self.open_savepoints = self.backend.writer()?.savepoint_depth();
                let depth = self.open_savepoints as i32;
                self.vm_vtab_txn(vm_vtab_txn::VtabTxn::RollbackTo(depth - 1))?;
                // The schema may have reverted to the savepoint's state.
                self.schema = Schema::read(self.backend.source())?;
                self.vm_stale_main.set(false);
                return Ok(0);
            }
            Statement::Rollback => {
                if !self.in_tx && self.open_savepoints == 0 {
                    return Err(Error::Error(
                        "cannot rollback - no transaction is active".into(),
                    ));
                }
                self.corrupt_rdonly.set(false);
                self.backend.writer()?.rollback();
                self.abort_write_blobs();
                // Cross-database transaction: roll back the temp + attached
                // databases too, discarding their staged changes.
                let vtabs = self.vm_vtabs();
                self.rollback_attached()?;
                self.in_tx = false;
                self.open_savepoints = 0;
                // `PRAGMA defer_foreign_keys` is per-transaction: SQLite clears it
                // at each COMMIT/ROLLBACK.
                self.defer_foreign_keys.set(false);
                self.vm_vtab_txn_on(vtabs, vm_vtab_txn::VtabTxn::Rollback)?;
                self.schema = Schema::read(self.backend.source())?;
                self.vm_stale_main.set(false);
                // The rollback hook fires whenever a transaction is rolled back.
                self.fire_rollback_hook();
                return Ok(0);
            }
            _ => {}
        }

        // A DDL/DML statement targeting a non-main database (`… aux.t`,
        // `CREATE TEMP …`, or an unqualified name that a temp table shadows) runs
        // against that database: a single write touches exactly one database, so
        // we make it the active `main` for the duration (swapping back
        // afterwards, even on error). Cross-database *joins* are handled
        // separately in the read path.
        let target = self.target_db(&stmt)?;
        if target == DbRef::Temp {
            self.ensure_temp()?;
        }
        self.fix_create(&stmt, sql, target)?;
        // A known schema qualifier on the statement's target (`UPDATE main.nope`,
        // `DROP VIEW aux.gone`) must survive into a missing-object error — the
        // deep lookup only knows the bare name. Capture it before `stmt` moves.
        let missing_qual: Option<(String, String)> = match &stmt {
            Statement::Insert(s) => s.schema.clone().map(|q| (q, s.table.clone())),
            Statement::Update(s) => s.schema.clone().map(|q| (q, s.table.clone())),
            Statement::Delete(s) => s.schema.clone().map(|q| (q, s.table.clone())),
            Statement::Alter(a) => a.schema.clone().map(|q| (q, a.table.clone())),
            Statement::Drop(s) => s.schema.clone().map(|q| (q, s.name.clone())),
            _ => None,
        };
        // Record the target's database for the duration of the write (the VM
        // addresses every database by its `iDb`, so the statement runs in
        // place whatever its target).
        let prev_write = self.write_target.replace(target);
        let r = self.exec_parsed(stmt, sql, params);
        self.write_target.set(prev_write);
        match missing_qual {
            Some((q, name)) => r.map_err(|e| Self::qualify_missing(Some(&q), &name, e)),
            None => r,
        }
    }

    /// The database a DDL/DML statement targets: an explicit `schema.` qualifier
    /// (including `CREATE TEMP …` → `Temp`), else — for DML/`DROP` — the temp
    /// database when it shadows the unqualified name, else `main`.
    /// attach.c's `DbFixer` checks of a new view or trigger (see
    /// [`crate::vm::codegen::attach::sqlite3_fix_create`]), made where SQLite
    /// makes them: once the object is known not to exist yet (and, for a
    /// trigger, its table to exist).
    fn fix_create(&self, stmt: &Statement, sql: &str, target: DbRef) -> Result<()> {
        let (name, ty) = match stmt {
            Statement::CreateView(cv) => (&cv.name, crate::schema::ObjectType::View),
            Statement::CreateTrigger(ct) => (&ct.name, crate::schema::ObjectType::Trigger),
            _ => return Ok(()),
        };
        let (i_db, schema) = match target {
            DbRef::Main => (0, Some(&self.schema)),
            DbRef::Temp => (1, self.temp_db.as_ref().map(|d| &d.schema)),
            DbRef::Attached(i) => (i as i32 + 2, self.attached.get(i).map(|d| &d.schema)),
        };
        let exists = schema.is_some_and(|s| {
            s.objects().iter().any(|o| {
                o.name.eq_ignore_ascii_case(name)
                    && (o.obj_type == ty
                        || ty == crate::schema::ObjectType::View
                            && o.obj_type == crate::schema::ObjectType::Table)
            })
        });
        let variables_first = matches!(stmt, Statement::CreateView(cv) if crate::vm::codegen::attach::select_has_variables(&cv.select));
        if exists && !variables_first {
            return Ok(());
        }
        if let Statement::CreateTrigger(ct) = stmt {
            // A qualified step target is a parse error, reported first.
            if ct.body.iter().any(|s| match s {
                Statement::Insert(i) => i.schema.is_some(),
                Statement::Update(u) => u.schema.is_some(),
                Statement::Delete(d) => d.schema.is_some(),
                _ => false,
            }) {
                return Ok(());
            }
            let has = |s: &Schema| {
                s.objects().iter().any(|o| {
                    o.name.eq_ignore_ascii_case(&ct.table)
                        && matches!(
                            o.obj_type,
                            crate::schema::ObjectType::Table | crate::schema::ObjectType::View
                        )
                })
            };
            if !(has(&self.schema)
                || self.temp_db.as_ref().is_some_and(|d| has(&d.schema))
                || self.attached.iter().any(|d| has(&d.schema)))
            {
                return Ok(());
            }
        }
        let mut names = Vec::with_capacity(2 + self.attached.len());
        names.push(String::from("main"));
        names.push(String::from("temp"));
        names.extend(self.attached.iter().map(|d| d.name.clone()));
        match crate::vm::codegen::attach::sqlite3_fix_create(stmt, sql, &names, i_db) {
            Some(e) => Err(e),
            None => Ok(()),
        }
    }

    fn target_db(&self, stmt: &Statement) -> Result<DbRef> {
        let resolved = |s: Option<&str>, name: &str| -> Result<DbRef> {
            match s {
                Some(_) => self.resolve_db(s),
                None => Ok(self.unqualified_db(name)),
            }
        };
        match stmt {
            // CREATE never temp-shadows: a bare `CREATE TABLE t` goes to main.
            Statement::CreateTable(s) => self.resolve_db(s.schema.as_deref()),
            Statement::Insert(s) => {
                self.resolve_db_or_missing(s.schema.as_deref(), &s.table, "table")
            }
            Statement::Update(s) => {
                self.resolve_db_or_missing(s.schema.as_deref(), &s.table, "table")
            }
            Statement::Delete(s) => {
                self.resolve_db_or_missing(s.schema.as_deref(), &s.table, "table")
            }
            // An unqualified `DROP TRIGGER`/`DROP INDEX` finds a temp object
            // first (`unqualified_db` only knows tables).
            Statement::Drop(s)
                if s.schema.is_none()
                    && matches!(s.kind, DropKind::Trigger | DropKind::Index)
                    && self.temp_db.as_ref().is_some_and(|t| {
                        t.schema.objects().iter().any(|o| {
                            o.name.eq_ignore_ascii_case(&s.name)
                                && matches!(
                                    (o.obj_type, s.kind),
                                    (crate::schema::ObjectType::Trigger, DropKind::Trigger)
                                        | (crate::schema::ObjectType::Index, DropKind::Index)
                                )
                        })
                    }) =>
            {
                Ok(DbRef::Temp)
            }
            Statement::Drop(s) => {
                let noun = match s.kind {
                    DropKind::Table => "table",
                    DropKind::Index => "index",
                    DropKind::View => "view",
                    DropKind::Trigger => "trigger",
                };
                // An unqualified view / index / trigger resolves like a table:
                // temp first, then main, then attached databases.
                let ty = match s.kind {
                    DropKind::Table => None,
                    DropKind::Index => Some(crate::schema::ObjectType::Index),
                    DropKind::View => Some(crate::schema::ObjectType::View),
                    DropKind::Trigger => Some(crate::schema::ObjectType::Trigger),
                };
                if s.schema.is_none()
                    && let Some(ty) = ty
                {
                    let has = |sc: &Schema| {
                        sc.objects()
                            .iter()
                            .any(|o| o.obj_type == ty && o.name.eq_ignore_ascii_case(&s.name))
                    };
                    if self.temp_db.as_ref().is_some_and(|t| has(&t.schema)) {
                        return Ok(DbRef::Temp);
                    }
                    if !has(&self.schema)
                        && let Some(i) = self.attached.iter().position(|d| has(&d.schema))
                    {
                        return Ok(DbRef::Attached(i));
                    }
                }
                self.resolve_db_or_missing(s.schema.as_deref(), &s.name, noun)
            }
            Statement::Alter(a) => {
                self.resolve_db_or_missing(a.schema.as_deref(), &a.table, "table")
            }
            // The index lives in the schema named on the index (or, unqualified,
            // wherever its table lives — so a temp table's index goes to temp).
            // (sqlite3CreateIndex: a bare name is TEMP's for a TEMP table,
            // else main's — never an attached database's.)
            Statement::CreateIndex(ci) => match &ci.schema {
                Some(_) => resolved(ci.schema.as_deref(), &ci.table),
                None => Ok(self.temp_or_main(&ci.table)),
            },
            // A view lives in the schema named on it (`CREATE TEMP VIEW` → temp);
            // an unqualified `CREATE VIEW` stays in main.
            Statement::CreateView(cv) => self.resolve_db(cv.schema.as_deref()),
            // A trigger lives in the schema named on it (or, unqualified,
            // wherever the table it fires on lives).
            // (sqlite3BeginTrigger resolves a bare name like CREATE INDEX.)
            Statement::CreateTrigger(ct) => match &ct.schema {
                Some(_) => resolved(ct.schema.as_deref(), &ct.table),
                None => Ok(self.temp_or_main(&ct.table)),
            },
            // A virtual table lives in the schema named on it; bare → main.
            Statement::CreateVirtualTable(cvt) => self.resolve_db(cvt.schema.as_deref()),
            _ => Ok(DbRef::Main),
        }
    }

    /// The database of a bare `CREATE INDEX` / `CREATE TRIGGER`: TEMP when
    /// its table is a TEMP table, else main.
    fn temp_or_main(&self, table: &str) -> DbRef {
        if self.temp_db.as_ref().is_some_and(|t| {
            t.schema.objects().iter().any(|o| {
                matches!(
                    o.obj_type,
                    crate::schema::ObjectType::Table | crate::schema::ObjectType::View
                ) && o.name.eq_ignore_ascii_case(table)
            })
        }) {
            DbRef::Temp
        } else {
            DbRef::Main
        }
    }

    /// Commit pending changes in the temp + attached databases, refreshing each
    /// catalog from its committed image. Part of a cross-database transaction
    /// commit; a clean pager commit is a no-op.
    fn commit_attached(&mut self) -> Result<()> {
        if let Some(t) = &mut self.temp_db {
            t.backend.writer()?.commit()?;
            t.schema =
                crate::vm::schema::VmSchema::reread(&t.schema, Schema::read(t.backend.source())?);
        }
        for d in &mut self.attached {
            d.backend.writer()?.commit()?;
            d.schema =
                crate::vm::schema::VmSchema::reread(&d.schema, Schema::read(d.backend.source())?);
        }
        Ok(())
    }

    /// Roll back staged changes in the temp + attached databases and reload each
    /// catalog. Part of a cross-database transaction rollback.
    fn rollback_attached(&mut self) -> Result<()> {
        if let Some(t) = &mut self.temp_db {
            t.backend.writer()?.rollback();
            t.schema = Schema::read(t.backend.source())?;
        }
        for d in &mut self.attached {
            d.backend.writer()?.rollback();
            d.schema = Schema::read(d.backend.source())?;
        }
        Ok(())
    }

    /// Open a savepoint in the temp + attached databases too, so a later
    /// `ROLLBACK TO`/`RELEASE` reaches their staged changes.
    fn savepoint_attached(&mut self, name: &str) -> Result<()> {
        if let Some(t) = &mut self.temp_db {
            t.backend.writer()?.savepoint(name);
        }
        for d in &mut self.attached {
            d.backend.writer()?.savepoint(name);
        }
        Ok(())
    }

    /// Release a savepoint in the temp + attached databases. A database attached
    /// after the savepoint was opened has no such savepoint; that is not an error
    /// here (it simply had nothing staged at that point).
    fn release_attached(&mut self, name: &str) -> Result<()> {
        if let Some(t) = &mut self.temp_db {
            let _ = t.backend.writer()?.release_savepoint(name);
        }
        for d in &mut self.attached {
            let _ = d.backend.writer()?.release_savepoint(name);
        }
        Ok(())
    }

    /// Roll the temp + attached databases back to a savepoint, reloading the
    /// catalog of each that actually had it (see [`release_attached`]).
    fn rollback_to_attached(&mut self, name: &str) -> Result<()> {
        if let Some(t) = &mut self.temp_db {
            let did = t.backend.writer()?.rollback_to_savepoint(name).is_ok();
            if did {
                t.schema = Schema::read(t.backend.source())?;
            }
        }
        for d in &mut self.attached {
            let did = d.backend.writer()?.rollback_to_savepoint(name).is_ok();
            if did {
                d.schema = Schema::read(d.backend.source())?;
            }
        }
        Ok(())
    }

    /// Make `db` the active `main` (or swap it back) by exchanging the backend
    /// and schema. Used around a write to a non-main database.
    fn swap_db(&mut self, db: DbRef) {
        match db {
            DbRef::Main => {}
            DbRef::Temp => {
                let t = self.temp_db.as_mut().expect("temp db exists");
                core::mem::swap(&mut self.backend, &mut t.backend);
                core::mem::swap(&mut self.schema, &mut t.schema);
            }
            DbRef::Attached(i) => self.swap_attached(i),
        }
    }

    fn swap_attached(&mut self, i: usize) {
        core::mem::swap(&mut self.backend, &mut self.attached[i].backend);
        core::mem::swap(&mut self.schema, &mut self.attached[i].schema);
    }

    /// Execute a parsed non-transaction-control statement on the active database.
    /// True when `stmt` is a DDL statement that will *definitely not write* — a
    /// `CREATE … IF NOT EXISTS` whose name already names an object (so it no-ops or
    /// errors without writing), or a `DROP … IF EXISTS` whose object is absent. Used
    /// to skip the eager write-lock for such no-ops so an every-open
    /// `CREATE … IF NOT EXISTS` does not contend. Deliberately conservative: it only
    /// returns true for these provably-no-write shapes, and a false negative merely
    /// takes the lock unnecessarily (harmless), never the reverse.
    fn stmt_is_noop_ddl(&self, stmt: &Statement) -> bool {
        use crate::schema::ObjectType;
        // A `CREATE … IF NOT EXISTS` is a no-op (or a no-write error) only when the
        // name collides in the SAME namespace: tables/views/indexes share one
        // namespace, triggers have their own. A trigger-name match does NOT stop a
        // `CREATE TABLE`, and a table-name match does NOT stop a `CREATE TRIGGER` —
        // those still write, so they must NOT be reported as no-ops (which would skip
        // the eager write lock). `exists_as` checks the right namespace.
        let exists_as = |n: &str, types: &[ObjectType]| {
            self.schema
                .objects()
                .iter()
                .any(|o| o.name.eq_ignore_ascii_case(n) && types.contains(&o.obj_type))
        };
        const TABLEISH: &[ObjectType] = &[ObjectType::Table, ObjectType::View, ObjectType::Index];
        match stmt {
            Statement::CreateTable(s) if s.if_not_exists => exists_as(&s.name, TABLEISH),
            Statement::CreateIndex(s) if s.if_not_exists => exists_as(&s.name, TABLEISH),
            Statement::CreateView(s) if s.if_not_exists => exists_as(&s.name, TABLEISH),
            Statement::CreateVirtualTable(s) if s.if_not_exists => exists_as(&s.name, TABLEISH),
            Statement::CreateTrigger(s) if s.if_not_exists => {
                exists_as(&s.name, &[ObjectType::Trigger])
            }
            // A `DROP … IF EXISTS` writes only if the object is present; over-locks
            // (harmlessly) if a same-name object of another kind exists.
            Statement::Drop(s) if s.if_exists => !exists_as(
                &s.name,
                &[
                    ObjectType::Table,
                    ObjectType::View,
                    ObjectType::Index,
                    ObjectType::Trigger,
                ],
            ),
            _ => false,
        }
    }

    fn exec_parsed(&mut self, mut stmt: Statement, sql: &str, params: &Params) -> Result<usize> {
        self.canonicalize_target_name(&mut stmt);
        // `PRAGMA query_only = ON` makes the connection read-only: any statement
        // that would open a write transaction (DML, every CREATE/DROP/ALTER,
        // VACUUM, ANALYZE) fails here before it runs, while reads, PRAGMAs, and
        // read-only transaction control pass through. This is the single write
        // chokepoint — DML reaches `run_dml_atomic` from below, and both the
        // main-target and swapped (temp/attached) paths call `exec_parsed`.
        if self.query_only && statement_writes_db(&stmt) {
            return Err(Error::Error("attempt to write a readonly database".into()));
        }
        if self.corrupt_rdonly.get() && statement_writes_db(&stmt) {
            return Err(Error::Corrupt("database disk image is malformed".into()));
        }
        // `changes()`/`total_changes()` track only INSERT/UPDATE/DELETE.
        let is_dml = matches!(
            stmt,
            Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)
        );
        // Writes to an `auto_vacuum` database are now supported: the write-side
        // pager maintains the pointer-map pages on commit (see
        // `WritePager::rebuild_ptrmap`), so the C6a guard that used to refuse
        // such writes has been lifted. auto_vacuum=NONE databases take the
        // unchanged plain write path.
        // An INSERT/UPDATE/DELETE is atomic: if it fails partway (a constraint
        // violation, a trigger `RAISE(ABORT)`, …) the rows it already changed are
        // undone, leaving the database as if the statement never ran — unless the
        // failing conflict policy was `OR FAIL`, which keeps the partial change.
        // We realise this with an internal savepoint snapshotting the writer
        // overlay(s) before the statement and rolling back to it on an
        // abort-class error. (A no-op for DDL, which doesn't set `is_dml`.)
        // Take the write lock (and refresh any foreign-committed state) BEFORE the
        // statement navigates its b-tree, so a concurrent process's commit can't land
        // between navigation and the write and be clobbered (see
        // `WritePager::begin_write`). This covers DML *and* every data-navigating DDL:
        // `CREATE INDEX`/`ANALYZE` scan the table before writing, `DROP` frees pages,
        // `ALTER`/`VACUUM` rewrite. A provably-no-op `IF NOT EXISTS` / `IF EXISTS` DDL
        // takes no lock — it never writes, and locking it would make an every-open
        // `CREATE … IF NOT EXISTS` needlessly contend (and re-fail an open under load).
        if statement_writes_db(&stmt) && !self.stmt_is_noop_ddl(&stmt) {
            self.backend.writer()?.begin_write()?;
            // Now that no foreign commit can intervene, re-check the schema
            // cookie (`OP_Transaction` p5): DDL that landed since the
            // statement-boundary check must not leave us on stale root pages.
            self.check_schema_cookie_mut()?;
        }
        if is_dml {
            self.stmt_keep_partial.set(false);
            self.stmt_rollback_tx.set(false);
            return self.run_dml_atomic(stmt, sql, params);
        }
        // A SELECT whose virtual table writes (`execute_returning`): the
        // write lock, then the DML path, its rows collected.
        if matches!(stmt, Statement::Select(_)) && self.misc.select_writes.get() {
            self.backend.writer()?.begin_write()?;
            self.check_schema_cookie_mut()?;
            self.stmt_keep_partial.set(false);
            self.stmt_rollback_tx.set(false);
            return self.run_dml_atomic(stmt, sql, params);
        }
        // A user-created object may not borrow the reserved `sqlite_` prefix.
        match &stmt {
            Statement::CreateTable(ct) => reject_reserved_name(&ct.name)?,
            Statement::CreateIndex(ci) => reject_reserved_name(&ci.name)?,
            Statement::CreateView(cv) => reject_reserved_name(&cv.name)?,
            Statement::CreateTrigger(ct) => reject_reserved_name(&ct.name)?,
            Statement::CreateVirtualTable(cvt) => reject_reserved_name(&cvt.name)?,
            Statement::Alter(a) => {
                if let AlterAction::RenameTable(new) = &a.action {
                    reject_reserved_name(new)?;
                }
            }
            _ => {}
        }
        let affected = match stmt {
            Statement::Select(_) => return Err(Error::Unsupported("use query() for SELECT")),
            Statement::Explain { .. } => return Err(Error::Unsupported("use query() for EXPLAIN")),
            _ => self.vm_route_ddl(&stmt, sql, params)?,
        };

        if self.autocommit_due() {
            // Autocommit: this statement is its own transaction. Fire the commit
            // hook when it wrote changes; a veto converts the implicit commit into
            // a rollback (the statement's changes are discarded).
            if self.backend.writer()?.resident_dirty_pages() > 0 && self.fire_commit_hook() {
                self.backend.writer()?.rollback();
                self.schema = Schema::read(self.backend.source())?;
                self.fire_rollback_hook();
                return Err(commit_hook_veto());
            } else {
                self.backend.writer()?.commit()?;
                // A VM program may also have written a TEMP / attached
                // database (`PRAGMA aux.user_version = N`).
                if self.swap_active.get().is_none() {
                    self.commit_other_dirty()?;
                }
                // Refresh the catalog from the committed image.
                self.schema = crate::vm::schema::VmSchema::reread(
                    &self.schema,
                    Schema::read(self.backend.source())?,
                );
            }
        }
        Ok(affected)
    }

    fn run_dml_atomic(&mut self, stmt: Statement, sql: &str, params: &Params) -> Result<usize> {
        self.run_dml_atomic_with(true, |c| c.vm_dml(&stmt, Some(sql), params))
    }

    /// [`run_dml_atomic`](Self::run_dml_atomic) with the program run by
    /// the closure `vm`. `stmt_journal`: whether the main database's
    /// statement savepoint is opened (`false` when the program is known not
    /// to need one, see [`skip_stmt_savepoint`](Self::skip_stmt_savepoint)).
    fn run_dml_atomic_with(
        &mut self,
        stmt_journal: bool,
        vm: impl FnOnce(&mut Self) -> Result<usize>,
    ) -> Result<usize> {
        // The write lock is taken in `exec_parsed` before this runs (so navigation
        // happens under the lock — see `WritePager::begin_write`); the savepoint below
        // then snapshots the already-refreshed committed state.
        if stmt_journal {
            self.backend.writer()?.savepoint_static(STMT_SP);
        }
        self.savepoint_attached(STMT_SP)?;
        // A nested statement keeps its own flag.
        let outer_skipped = self.stmt_sp_skipped.replace(!stmt_journal);
        let gen0 = self.backend.writer()?.write_generation();
        let result = vm(self);
        let skipped = self.stmt_sp_skipped.replace(outer_skipped);
        match result {
            Ok(affected) => {
                if !skipped {
                    let _ = self.backend.writer()?.release_savepoint(STMT_SP);
                }
                let _ = self.release_attached(STMT_SP);
                self.changes.set(affected as i64);
                self.total_changes
                    .set(self.total_changes.get() + affected as i64);
                if self.autocommit_due() {
                    // Autocommit write: fire the commit hook (a veto rolls the
                    // statement's changes back instead of committing).
                    if self.backend.writer()?.resident_dirty_pages() > 0 && self.fire_commit_hook()
                    {
                        self.backend.writer()?.rollback();
                        self.schema = Schema::read(self.backend.source())?;
                        self.fire_rollback_hook();
                        return Err(commit_hook_veto());
                    } else {
                        self.backend.writer()?.commit()?;
                        self.commit_other_dirty()?;
                        // DML leaves the catalog alone unless it bumped the
                        // schema cookie (e.g. creating `sqlite_sequence`), so
                        // keep the current one — and its parsed-SQL cache —
                        // when the cookie is unchanged.
                        if !self.schema.is_current(self.backend.source()) {
                            self.schema = Schema::read(self.backend.source())?;
                        }
                    }
                }
                Ok(affected)
            }
            Err(e) => {
                // Without a statement savepoint (`usesStmtJournal` false) the
                // program can only fail before its first write; should a write
                // have happened anyway (an I/O-class error inside the b-tree),
                // the statement cannot be undone on its own, so — like
                // `sqlite3VdbeHalt` for such errors — the whole transaction
                // is rolled back.
                let torn = skipped
                    && !self.stmt_keep_partial.get()
                    && self.backend.writer()?.write_generation() != gen0;
                // sqlite3VdbeHalt: a statement whose changes are rolled
                // back (`OR ABORT` / `OR ROLLBACK`) sets the change count to
                // 0 (`OR FAIL` keeps the rows it changed).
                if self.stmt_keep_partial.get() && !torn {
                    let n = self.stmt_fail_changes.get();
                    self.changes.set(n);
                    self.total_changes.set(self.total_changes.get() + n);
                } else {
                    self.changes.set(0);
                }
                if self.stmt_rollback_tx.get() || torn {
                    // `OR ROLLBACK`: discard the entire (implicit or explicit)
                    // transaction's staged changes.
                    self.backend.writer()?.rollback();
                    self.rollback_attached()?;
                    self.in_tx = false;
                    self.open_savepoints = 0;
                    self.schema = Schema::read(self.backend.source())?;
                } else if self.stmt_keep_partial.get() {
                    // `OR FAIL`: keep what was changed before the failure.
                    if !skipped {
                        let _ = self.backend.writer()?.release_savepoint(STMT_SP);
                    }
                    let _ = self.release_attached(STMT_SP);
                    if self.autocommit_due() {
                        self.backend.writer()?.commit()?;
                        self.commit_other_dirty()?;
                        self.schema = Schema::read(self.backend.source())?;
                    }
                } else {
                    // `OR ABORT` (the default): undo just this statement
                    // (nothing to undo in the main database when it ran
                    // without a statement savepoint: it wrote nothing).
                    if !skipped {
                        let _ = self.backend.writer()?.rollback_to_savepoint(STMT_SP);
                        let _ = self.backend.writer()?.release_savepoint(STMT_SP);
                    }
                    let _ = self.rollback_to_attached(STMT_SP);
                    let _ = self.release_attached(STMT_SP);
                    if self.autocommit_due() {
                        // Outside a transaction the rolled-back statement leaves
                        // nothing to commit; drop any other staged state too.
                        self.backend.writer()?.rollback();
                        self.rollback_attached()?;
                        self.schema = Schema::read(self.backend.source())?;
                    }
                }
                Err(e)
            }
        }
    }

    /// Called by the VM DML path once the statement's program is known: a
    /// program that does not need a statement journal (`usesStmtJournal`
    /// false — it cannot fail after its first write) runs without the main
    /// database's statement savepoint, like SQLite's `OP_Transaction`, which
    /// only opens a statement transaction for such programs. Skipping it
    /// spares the per-statement pre-image copy of every page the statement
    /// touches. The savepoint was opened just before by
    /// [`run_dml_atomic`](Self::run_dml_atomic), so it is the innermost one.
    pub(super) fn skip_stmt_savepoint(&mut self) {
        if self.stmt_sp_skipped.get() {
            // Not opened.
            return;
        }
        if let Ok(w) = self.backend.writer()
            && w.release_savepoint(STMT_SP).is_ok()
        {
            self.stmt_sp_skipped.set(true);
        }
    }

    /// Undo [`skip_stmt_savepoint`](Self::skip_stmt_savepoint) before a
    /// statement whose program met `SQLITE_SCHEMA` (having done nothing) is
    /// prepared again: the new program may need the statement savepoint.
    pub(super) fn reopen_stmt_savepoint(&mut self) -> Result<()> {
        if self.stmt_sp_skipped.replace(false) {
            self.backend.writer()?.savepoint_static(STMT_SP);
        }
        Ok(())
    }

    /// Execute an `INSERT`/`UPDATE`/`DELETE` with a `RETURNING` clause, returning
    /// the projected rows as a [`QueryResult`]. Without a `RETURNING` list the
    /// result has no columns and no rows (the statement still runs for its
    /// effects). Errors on `SELECT`/DDL — use [`query`](Self::query) or
    /// [`execute`](Self::execute) for those.
    pub fn execute_returning(&mut self, sql: &str, params: &Params) -> Result<QueryResult> {
        let r = self.execute_returning_inner(sql, params);
        r.map_err(|e| self.classify_constraint(e))
    }

    fn execute_returning_inner(&mut self, sql: &str, params: &Params) -> Result<QueryResult> {
        let stmt = self.parse_cached(sql)?;
        let prev_dqs = self.dqs_now.get();
        self.dqs_enter(&stmt);
        let r = self.execute_returning_stmt(stmt, sql, params);
        self.dqs_now.set(prev_dqs);
        r
    }

    fn execute_returning_stmt(
        &mut self,
        stmt: Statement,
        sql: &str,
        params: &Params,
    ) -> Result<QueryResult> {
        if !self.run_authorizer(&stmt, sql)? {
            return Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            });
        }
        self.check_defensive(&stmt)?;
        if matches!(stmt, Statement::Select(_)) {
            // A SELECT whose virtual table writes (`query` reported
            // VTAB_SELECT_WRITES): run on the write path, like DML.
            self.returning_rows.borrow_mut().clear();
            self.returning_cols.borrow_mut().clear();
            // A SELECT leaves `changes()` alone.
            let changes = self.changes.get();
            let prev = self.misc.select_writes.replace(true);
            let r = self.without_authorizer(|c| c.execute_params(sql, params));
            self.misc.select_writes.set(prev);
            self.changes.set(changes);
            r?;
            let rows = core::mem::take(&mut *self.returning_rows.borrow_mut());
            let columns = core::mem::take(&mut *self.returning_cols.borrow_mut());
            return Ok(QueryResult { columns, rows });
        }
        let returning: &[ResultColumn] = match &stmt {
            Statement::Insert(i) => &i.returning,
            Statement::Update(u) => &u.returning,
            Statement::Delete(d) => &d.returning,
            _ => {
                return Err(Error::Unsupported(
                    "execute_returning expects INSERT/UPDATE/DELETE",
                ));
            }
        };
        // `PRAGMA count_changes`: the statement returns its change count as
        // a row ("rows inserted" / "rows updated" / "rows deleted").
        let count_rows = self.vm_pragma.borrow().flags
            & crate::vm::codegen::pragma::db_flags::SQLITE_CountRows
            != 0;
        if returning.is_empty() && !count_rows {
            self.without_authorizer(|c| c.execute_params(sql, params))?;
            return Ok(QueryResult {
                columns: Vec::new(),
                rows: Vec::new(),
            });
        }
        self.returning_rows.borrow_mut().clear();
        self.returning_cols.borrow_mut().clear();
        // Already authorized above: the inner run must not re-consult it.
        self.without_authorizer(|c| c.execute_params(sql, params))?;
        let rows = core::mem::take(&mut *self.returning_rows.borrow_mut());
        let columns = core::mem::take(&mut *self.returning_cols.borrow_mut());
        Ok(QueryResult { columns, rows })
    }

    /// `ATTACH <expr> AS <name>`: open another database under `name`. An empty
    /// or `:memory:` path creates a fresh in-memory database; a real file path is
    /// not yet supported (track piece C5).
    fn exec_attach(&mut self, path: &str, name: &str) -> Result<()> {
        if name.eq_ignore_ascii_case("main")
            || name.eq_ignore_ascii_case("temp")
            || self
                .attached
                .iter()
                .any(|d| d.name.eq_ignore_ascii_case(name))
        {
            return Err(Error::Error(alloc::format!(
                "database {name} is already in use"
            )));
        }
        let (backend, file) = if path.is_empty() || path.eq_ignore_ascii_case(":memory:") {
            // A fresh in-memory database (same pattern as `open_memory`).
            let vfs = crate::vfs::memory::MemoryVfs::new();
            let f = vfs.open(name, OpenFlags::READ_WRITE_CREATE)?;
            let db = deferred_file::fresh_pager(WritePager::create(f, None, 4096)?)?;
            (Backend::Write(Box::new(db)), String::new())
        } else {
            (self.open_attached_file(path)?, String::from(path))
        };
        // attachFunc: a new database takes the main database's text
        // encoding; an existing one must already use it.
        let mut backend = backend;
        let main_enc = self.backend.source().header().text_encoding;
        if let Backend::Write(w) = &mut backend {
            w.reshape_if_pristine(None, Some(main_enc))?;
            w.set_busy_timeout(self.busy_timeout.get());
            w.set_wal_autocheckpoint(self.wal_autocheckpoint.get());
        }
        if backend.source().header().text_encoding != main_enc {
            return Err(Error::Error(
                "attached databases must use the same text encoding as main database".into(),
            ));
        }
        let schema = Schema::read(backend.source())?;
        self.vm_bump_generation(name, true);
        self.attached.push(AttachedDb {
            name: name.to_string(),
            file,
            backend,
            schema,
        });
        self.vm_aux_gen.set(self.vm_aux_gen.get() + 1);
        Ok(())
    }

    /// Open (or create, if absent/empty) a real file as an attached database's
    /// backend. Requires the `std` file VFS.
    #[cfg(feature = "std")]
    fn open_attached_file(&self, path: &str) -> Result<Backend> {
        let vfs = crate::vfs::std_file::StdVfs::new();
        let main = vfs.open(path, OpenFlags::READ_WRITE_CREATE)?;
        let journal = vfs.open_companion(&journal_path(path))?;
        // The `-wal` companion too: an attached WAL-mode database must append
        // its commits to its log, never write the main file in rollback mode.
        let wal = vfs.open_companion(&wal_path(path))?;
        let db = if main.size()? == 0 {
            // (The file stays empty until a transaction writes it.)
            let main = Box::new(deferred_file::DeferredFile::new(main));
            deferred_file::fresh_pager(WritePager::create_wal(
                main,
                Some(journal),
                Some(wal),
                4096,
            )?)?
        } else {
            WritePager::open_wal(main, Some(journal), Some(wal))?
        };
        Ok(Backend::Write(Box::new(db)))
    }

    #[cfg(not(feature = "std"))]
    fn open_attached_file(&self, _path: &str) -> Result<Backend> {
        Err(Error::Unsupported("ATTACH of a file database requires std"))
    }

    /// `DETACH <name>`: close an attached database. `main`/`temp` cannot be
    /// detached; an unknown name is an error.
    fn exec_detach(&mut self, name: &str) -> Result<()> {
        if name.eq_ignore_ascii_case("main") || name.eq_ignore_ascii_case("temp") {
            return Err(Error::Error(alloc::format!(
                "cannot detach database {name}"
            )));
        }
        match self
            .attached
            .iter()
            .position(|d| d.name.eq_ignore_ascii_case(name))
        {
            Some(i) => {
                let d = self.attached.remove(i);
                self.vm_pragma
                    .borrow_mut()
                    .db_state
                    .remove(&d.name.to_ascii_lowercase());
                self.vm_aux_gen.set(self.vm_aux_gen.get() + 1);
                Ok(())
            }
            None => Err(Error::Error(alloc::format!("no such database: {name}"))),
        }
    }

    /// `VACUUM`: rebuild the database into a fresh, compact image (no free pages,
    /// defragmented b-trees) and replace the file. Implemented by replaying the
    /// stored `CREATE` statements and re-inserting all rows into a throwaway
    /// in-memory database, then copying its pages over the main database inside
    /// one journaled (or WAL-appended) write transaction, so a crash mid-VACUUM
    /// recovers to the old image. A no-op for read-only backends.
    fn exec_vacuum(&mut self, into: Option<&str>) -> Result<()> {
        use crate::schema::ObjectType;
        // In-place VACUUM on a read-only backend is a no-op; `VACUUM … INTO`
        // only reads the source, so it proceeds regardless of the backend.
        if into.is_none() && !matches!(self.backend, Backend::Write(_)) {
            return Ok(());
        }
        let user_version = self.backend.source().header().user_version;

        // Snapshot the catalog: (type, name, tbl_name, rootpage, sql), in
        // `sqlite_schema` order.
        let objs: Vec<(ObjectType, String, String, u32, Option<String>)> = self
            .schema
            .objects()
            .iter()
            .map(|o| {
                (
                    o.obj_type,
                    o.name.clone(),
                    o.tbl_name.clone(),
                    o.rootpage,
                    o.sql.clone(),
                )
            })
            .collect();

        let quote = |n: &str| alloc::format!("\"{}\"", n.replace('"', "\"\""));

        // The tables with a b-tree of their own (`coalesce(rootpage,1)>0`):
        // a virtual table's shadow tables among them, which are copied like
        // any other table — the virtual table itself is only a schema row
        // (vacuum.c never calls a module's xCreate).
        let table_names: alloc::collections::BTreeSet<String> = objs
            .iter()
            .filter(|(ty, _, _, root, _)| *ty == ObjectType::Table && *root > 0)
            .map(|(_, n, _, _, _)| n.clone())
            .collect();

        // Build a compact copy in a throwaway in-memory database with the same
        // page size and auto-vacuum mode (SQLite's VACUUM keeps both).
        let (mut page_size, mut auto_vacuum, mut incremental, wal) = {
            let h = self.backend.source().header();
            (
                h.page_size,
                h.largest_root_page != 0,
                h.incremental_vacuum != 0,
                h.read_version == 2,
            )
        };
        // `db->nextAutovac` (the last `PRAGMA auto_vacuum = N`) when set.
        match self.next_autovac.get() {
            0 => (auto_vacuum, incremental) = (false, false),
            1 => (auto_vacuum, incremental) = (true, false),
            2 => (auto_vacuum, incremental) = (true, true),
            _ => {}
        }
        // `db->nextPagesize` (the last `PRAGMA page_size = N`): applied unless
        // the main database is in memory, or (in place) in WAL mode.
        let next = self.next_page_size.get();
        // (sqlite3PagerIsMemdb of the database vacuumed: TEMP's pager is a
        // temporary one.)
        let is_mem = match self.swap_active.get() {
            Some(DbRef::Temp) => true,
            Some(DbRef::Attached(i)) => self.attached.get(i).is_none_or(|a| a.file.is_empty()),
            _ => self.main_file.is_empty() || self.main_file == ":memory:",
        };
        if !is_mem
            && (into.is_some() || !wal)
            && (512..=65536).contains(&next)
            && (next as u32).is_power_of_two()
        {
            page_size = next as u32;
        }
        let mut tmp = {
            let vfs = crate::vfs::memory::MemoryVfs::new();
            let main = vfs.open("main", OpenFlags::READ_WRITE_CREATE)?;
            let mut db = WritePager::create(main, None, page_size)?;
            db.commit()?;
            // The copy keeps the text encoding (its records are copied
            // verbatim; its schema rows are written in it).
            db.reshape_if_pristine(None, Some(self.backend.source().header().text_encoding))?;
            Connection::from_pager(db)?
        };
        if auto_vacuum {
            tmp.execute(if incremental {
                "PRAGMA auto_vacuum=INCREMENTAL"
            } else {
                "PRAGMA auto_vacuum=FULL"
            })?;
        }
        // 1. Tables with a b-tree, but `sqlite_sequence` (this also
        //    recreates their automatic indexes).
        for (ty, name, _, root, sql) in &objs {
            if *ty == ObjectType::Table
                && *root > 0
                && let Some(s) = sql
            {
                if name.len() >= 7 && name[..7].eq_ignore_ascii_case("sqlite_") {
                    // An internal catalog table: its name is reserved for user
                    // DDL. `sqlite_sequence` comes with the first AUTOINCREMENT
                    // table (it is gone when none is left); the statistics
                    // tables are created (empty) by `ANALYZE sqlite_schema`
                    // (`openStatTable`), any it creates that the database does
                    // not have are dropped below.
                    if name.eq_ignore_ascii_case("sqlite_sequence") {
                        continue;
                    }
                    if tmp.schema.table(name).is_none()
                        && name.to_ascii_lowercase().starts_with("sqlite_stat")
                    {
                        tmp.execute("ANALYZE sqlite_schema")?;
                    }
                    if tmp.schema.table(name).is_none() {
                        return Err(Error::Error(format!(
                            "object name reserved for internal use: {name}"
                        )));
                    }
                    continue;
                }
                tmp.execute(s)?;
            }
        }
        // The statistics tables `ANALYZE sqlite_schema` made that the
        // database does not have.
        let extra: Vec<String> = tmp
            .schema
            .objects()
            .iter()
            .filter(|o| {
                o.obj_type == ObjectType::Table
                    && !table_names.contains(&o.name)
                    && !o.name.eq_ignore_ascii_case("sqlite_sequence")
            })
            .map(|o| o.name.clone())
            .collect();
        for name in extra {
            tmp.execute(&format!("DROP TABLE {}", quote(&name)))?;
        }
        // 2. Explicit secondary indexes (auto-indexes have no SQL).
        for (ty, _, _, _, sql) in &objs {
            if *ty == ObjectType::Index
                && let Some(s) = sql
            {
                tmp.execute(s)?;
            }
        }
        // 3. Copy every table's rows (`sqlite_sequence` too, when the copy
        //    has one), before triggers exist.
        for (ty, name, _, root, _) in &objs {
            if *ty == ObjectType::Table && *root > 0 {
                // Copy its b-tree and every index's b-tree verbatim, in key
                // order (SQLite's `xferOptimization`).
                self.vacuum_copy_table(&mut tmp, name, into.is_some())?;
            }
        }
        // 4. Views, triggers and virtual tables: their `sqlite_schema` rows,
        //    as they are, in order ("INSERT INTO vacuum_db.sqlite_schema
        //    SELECT*FROM main.sqlite_schema WHERE type IN('view','trigger')
        //    OR(type='table'AND rootpage=0)").
        {
            let w = tmp.backend.writer()?;
            for (ty, name, tbl_name, root, sql) in &objs {
                let typ = match ty {
                    ObjectType::View => "view",
                    ObjectType::Trigger => "trigger",
                    ObjectType::Table if *root == 0 => "table",
                    _ => continue,
                };
                let rowid = crate::vtab::vm_shadow::new_rowid(&*w, 1)?;
                let t = crate::vtab::vm_shadow::text;
                crate::vtab::vm_shadow::write_row(
                    w,
                    1,
                    rowid,
                    &[
                        t(typ),
                        t(name),
                        t(tbl_name),
                        Value::Integer(i64::from(*root)),
                        sql.as_deref().map_or(Value::Null, t),
                    ],
                )?;
            }
            // Commit the raw b-tree copies (written straight to the pager).
            w.commit()?;
        }

        // Snapshot the compact image's pages.
        let count = tmp.backend.source().page_count();
        let mut image = Vec::with_capacity(count as usize);
        for n in 1..=count {
            image.push(tmp.backend.source().page(n)?.data().to_vec());
        }

        // `VACUUM … INTO <file>`: write the image to a new database file.
        if let Some(expr) = into {
            return self.vacuum_write_into(expr, image);
        }

        // Plain `VACUUM`: copy the compact image over the main database inside
        // an ordinary write transaction (vacuum.c's `sqlite3BtreeCopyFile`), so
        // the commit is journaled — or appended to the WAL — like any other and
        // a crash mid-VACUUM recovers to the pre-VACUUM database.
        let old = self.backend.source().header().clone();
        if page_size != old.page_size {
            // A new page size: the rebuilt image replaces the file outright
            // (`sqlite3BtreeSetPageSize` + `sqlite3BtreeCopyFile`).
            let mut h = crate::format::DatabaseHeader::parse(&image[0])?;
            h.schema_cookie = old.schema_cookie.wrapping_add(1);
            h.default_cache_size = old.default_cache_size;
            h.text_encoding = old.text_encoding;
            h.user_version = user_version;
            h.application_id = old.application_id;
            h.change_counter = old.change_counter.wrapping_add(1);
            h.version_valid_for = h.change_counter;
            h.write_to(&mut image[0])?;
            let w = self.backend.writer()?;
            w.replace_image_with_page_size(image, page_size as usize)?;
            self.schema = Schema::read(self.backend.source())?;
            self.vm_bump_generation("main", false);
            return Ok(());
        }
        let w = self.backend.writer()?;
        if let Err(e) = w.stage_image(&image) {
            w.rollback();
            return Err(e);
        }
        // vacuum.c's `aCopy[]`: carry the meta values over, bumping the schema
        // cookie so every other connection reloads its schema. The change
        // counter continues from the original (the commit increments it), so a
        // sibling's cache can never mistake the new image for the old one.
        let h = w.header_mut();
        h.schema_cookie = old.schema_cookie.wrapping_add(1);
        h.default_cache_size = old.default_cache_size;
        h.text_encoding = old.text_encoding;
        h.user_version = user_version;
        h.application_id = old.application_id;
        h.change_counter = old.change_counter;
        // The journal mode (file-format bytes 18/19: 2 = WAL) is the file's,
        // not the scratch image's.
        h.read_version = old.read_version;
        h.write_version = old.write_version;
        if let Err(e) = w.commit() {
            w.rollback();
            return Err(e);
        }
        self.schema = Schema::read(self.backend.source())?;
        // sqlite3RunVacuum leaves the schema to be reloaded.
        self.vm_bump_generation("main", false);
        Ok(())
    }

    /// VACUUM's data copy for one ordinary table: stream the table's b-tree (a
    /// rowid table's `(rowid, record)` cells or a `WITHOUT ROWID` table's
    /// clustered records) and each of its indexes' records, in key order and
    /// byte for byte, into the freshly created (empty) same-named b-trees of
    /// `tmp`, bulk-loading them bottom-up. This is SQLite's transfer
    /// optimization: no row is decoded, re-evaluated, or searched for.
    ///
    /// As in the transfer, a plain VACUUM (not `INTO`) gives a rowid table
    /// with neither an INTEGER PRIMARY KEY nor an index new rowids, `1..n` in
    /// rowid order (`OP_NewRowid`).
    fn vacuum_copy_table(&self, tmp: &mut Connection, name: &str, into: bool) -> Result<()> {
        let src = self.backend.source();
        let Some(src_obj) = self.schema.table(name) else {
            return Ok(());
        };
        let Some(dst_root) = tmp.schema.table(name).map(|o| o.rootpage) else {
            return Ok(());
        };
        let meta = self.table_meta(name)?;
        let without_rowid = meta.without_rowid;
        let renumber = !without_rowid
            && !into
            && meta.ipk.is_none()
            && self.schema.indexes_on(name).next().is_none();
        {
            let w = tmp.backend.writer()?;
            if without_rowid {
                let mut cur = IndexCursor::new(src, src_obj.rootpage);
                let mut it = core::iter::from_fn(|| cur.next().transpose());
                crate::btree::bulk::bulk_load_index(w, dst_root, &mut it)?;
            } else {
                let mut cur = TableCursor::new(src, src_obj.rootpage);
                let mut started = false;
                let mut n: i64 = 0;
                let mut it =
                    core::iter::from_fn(|| {
                        let ok = if started { cur.next() } else { cur.first() };
                        started = true;
                        match ok {
                            Ok(false) => None,
                            Ok(true) => {
                                n += 1;
                                Some(cur.rowid().and_then(|r| {
                                    Ok((if renumber { n } else { r }, cur.payload()?))
                                }))
                            }
                            Err(e) => Some(Err(e)),
                        }
                    });
                crate::btree::bulk::bulk_load_table(w, dst_root, &mut it)?;
            }
        }
        for obj in self.schema.indexes_on(name) {
            let Some(dst) = tmp.schema.index(&obj.name).map(|o| o.rootpage) else {
                continue;
            };
            let w = tmp.backend.writer()?;
            let mut cur = IndexCursor::new(src, obj.rootpage);
            let mut it = core::iter::from_fn(|| cur.next().transpose());
            crate::btree::bulk::bulk_load_index(w, dst, &mut it)?;
        }
        Ok(())
    }

    /// Write a freshly-built compact page `image` to a NEW database file for
    /// `VACUUM … INTO <file>`. The target path comes from evaluating `expr`; it
    /// must not already exist (matching SQLite). `std`-only — creating a file
    /// needs the OS VFS.
    #[cfg(feature = "std")]
    fn vacuum_write_into(&self, path: &str, image: Vec<Vec<u8>>) -> Result<()> {
        // SQLite requires the target to be empty: an existing *non-empty* file is
        // rejected (it opens it as a database — a valid one is `output file already
        // exists`, anything else `file is not a database`), but an existing *empty*
        // (0-byte) file is written into. Both messages carry no path.
        match std::fs::metadata(path) {
            Ok(meta) if meta.len() > 0 => {
                let mut hdr = [0u8; 16];
                let looks_like_db = std::fs::File::open(path)
                    .and_then(|mut f| std::io::Read::read_exact(&mut f, &mut hdr).map(|()| hdr))
                    .is_ok_and(|h| &h == b"SQLite format 3\0");
                return Err(Error::Error(if looks_like_db {
                    "output file already exists".into()
                } else {
                    "file is not a database".into()
                }));
            }
            // An existing empty file: remove it so the fresh create starts clean.
            Ok(_) => {
                let _ = std::fs::remove_file(path);
            }
            Err(_) => {} // does not exist — the normal path
        }
        // sqlite3BtreeOpen of ":memory:" (the exact name) opens an in-memory
        // database: the copy is made, and nothing is written.
        if path == ":memory:" {
            return Ok(());
        }
        let old = self.backend.source().header().clone();
        let mut dst = Connection::create(path)?;
        let ps = image[0].len();
        dst.backend
            .writer()?
            .replace_image_with_page_size(image, ps)?;
        {
            // vacuum.c's `aCopy[]` (the schema cookie bumped, the rest
            // kept); the new file's first commit makes its change counter 1.
            let h = dst.backend.writer()?.header_mut();
            h.schema_cookie = old.schema_cookie.wrapping_add(1);
            h.default_cache_size = old.default_cache_size;
            h.text_encoding = old.text_encoding;
            h.user_version = old.user_version;
            h.application_id = old.application_id;
            h.change_counter = 0;
        }
        // Stamp page 1 (the header, incl. user_version) and flush to disk.
        let mut page1 = dst.backend.writer()?.read_page(1)?;
        dst.backend.writer()?.header().write_to(&mut page1)?;
        dst.backend.writer()?.write_page(1, page1)?;
        dst.backend.writer()?.commit()?;
        // (The new file is not in WAL mode: its `-wal` companion was never
        // created — see `Vfs::open_companion`.)
        drop(dst);
        if self.backend.source().is_unwritten() {
            // A source of no pages: its file format and text encoding were
            // never set (meta values 0), and the copy has none either (the
            // header model always holds them, so the bytes are cleared in
            // the file).
            let mut f = crate::vfs::std_file::StdVfs::new().open(path, OpenFlags::READ_WRITE)?;
            f.write_all_at(&[0; 4], 44)?;
            f.write_all_at(&[0; 4], 56)?;
            f.sync()?;
        }
        Ok(())
    }

    /// Without `std` there is no file VFS to create the target, so `VACUUM …
    /// INTO` is unsupported (the in-place form still works).
    #[cfg(not(feature = "std"))]
    fn vacuum_write_into(&self, _path: &str, _image: Vec<Vec<u8>>) -> Result<()> {
        Err(Error::Error(
            "VACUUM INTO requires the std feature (file I/O)".into(),
        ))
    }

    // ---- DDL / DML ----------------------------------------------------------

    /// The foreign keys declared by `table`, with child columns resolved and
    /// parent columns defaulted to the parent's primary key when omitted.
    fn foreign_keys_of(&self, table: &str) -> Result<Vec<ForeignKey>> {
        let Some(obj) = self.schema.table(table) else {
            return Ok(Vec::new());
        };
        let Some(sql) = &obj.sql else {
            return Ok(Vec::new());
        };
        let Statement::CreateTable(ct) = sql::parse_one(sql)? else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for col in &ct.columns {
            for c in &col.constraints {
                if let ColumnConstraint::References(fk) = c {
                    out.push(self.resolve_fk(fk)?);
                }
            }
        }
        for c in &ct.constraints {
            if let TableConstraint::ForeignKey(fk) = c {
                out.push(self.resolve_fk(fk)?);
            }
        }
        Ok(out)
    }

    /// Fill in a foreign key's parent columns from the parent's primary key when
    /// the `REFERENCES` clause omitted them.
    fn resolve_fk(&self, fk: &ForeignKey) -> Result<ForeignKey> {
        let mut fk = fk.clone();
        // (A dropped parent leaves the columns unknown; it holds no key.)
        if fk.ref_columns.is_empty() && self.schema.table(&fk.ref_table).is_some() {
            fk.ref_columns = self.primary_key_columns(&fk.ref_table)?;
        }
        Ok(fk)
    }

    /// The primary-key column names of `table` (the INTEGER PRIMARY KEY, or a
    /// declared PRIMARY KEY constraint).
    fn primary_key_columns(&self, table: &str) -> Result<Vec<String>> {
        let Some(obj) = self.schema.table(table) else {
            return Err(Error::Error(format!("no such table: {table}")));
        };
        let sql = obj.sql.as_deref().unwrap_or("");
        let Statement::CreateTable(ct) = sql::parse_one(sql)? else {
            return Ok(Vec::new());
        };
        for col in &ct.columns {
            if col
                .constraints
                .iter()
                .any(|c| matches!(c, ColumnConstraint::PrimaryKey { .. }))
            {
                return Ok(alloc::vec![col.name.clone()]);
            }
        }
        for c in &ct.constraints {
            if let TableConstraint::PrimaryKey(cols, _) = c {
                return Ok(cols.iter().map(|(n, _)| n.clone()).collect());
            }
        }
        Ok(Vec::new())
    }

    /// Verify every `DEFERRABLE INITIALLY DEFERRED` foreign key across all tables
    /// — run at `COMMIT` to catch a constraint that was temporarily violated
    /// inside the transaction and never repaired.
    fn check_deferred_fks(&self) -> Result<()> {
        if !self.foreign_keys {
            return Ok(());
        }
        // With `PRAGMA defer_foreign_keys` on, EVERY key was deferred this
        // transaction, so all of them must be verified now — not just the ones
        // declared `INITIALLY DEFERRED`.
        let defer_all = self.defer_foreign_keys.get();
        for obj in self.schema.objects() {
            if obj.obj_type != crate::schema::ObjectType::Table {
                continue;
            }
            let fks: Vec<ForeignKey> = self
                .foreign_keys_of(&obj.name)?
                .into_iter()
                .filter(|fk| defer_all || fk.initially_deferred)
                .collect();
            if fks.is_empty() {
                continue;
            }
            let meta = self.table_meta(&obj.name)?;
            // The child may be WITHOUT ROWID — scan by storage kind.
            for row in self.scan_rows(&meta)? {
                for fk in &fks {
                    if let Some(key) = self.child_key_values(&meta, fk, &row)
                        && !self.parent_has_key(fk, &key)?
                    {
                        return Err(Error::Constraint("FOREIGN KEY constraint failed".into()));
                    }
                }
            }
        }
        Ok(())
    }

    /// The child key values for `fk` from a child row, or `None` if any is NULL.
    fn child_key_values(
        &self,
        meta: &TableMeta,
        fk: &ForeignKey,
        values: &[Value],
    ) -> Option<Vec<Value>> {
        let mut key = Vec::with_capacity(fk.columns.len());
        for cname in &fk.columns {
            let pos = meta
                .columns
                .iter()
                .position(|c| c.name.eq_ignore_ascii_case(cname))?;
            let v = values.get(pos)?;
            if matches!(v, Value::Null) {
                return None;
            }
            key.push(v.clone());
        }
        Some(key)
    }

    /// Whether the parent table of `fk` has a row whose referenced columns equal
    /// `key`.
    fn parent_has_key(&self, fk: &ForeignKey, key: &[Value]) -> Result<bool> {
        // A missing parent table holds no key (sqlite3FkCheck counts the
        // child row as a violation once its parent was dropped).
        if self.schema.table(&fk.ref_table).is_none() {
            return Ok(false);
        }
        let pmeta = self.table_meta(&fk.ref_table)?;
        let positions = self.column_positions(&pmeta, &fk.ref_columns)?;
        // The parent may be WITHOUT ROWID — scan by storage kind.
        for row in self.scan_rows(&pmeta)? {
            if positions.iter().zip(key).all(|(&p, k)| {
                // SQLite compares under the *parent* key column's affinity and
                // collation: a text child '1' matches an INTEGER parent key 1 (and
                // 'x' cannot), and a NOCASE parent key matches case-insensitively.
                let (pv, kv) = crate::func::ops::apply_comparison_affinity(
                    row[p].clone(),
                    Some(pmeta.columns[p].affinity),
                    k.clone(),
                    None,
                );
                crate::value::cmp_values_coll_ref(&pv, &kv, &pmeta.columns[p].collation)
                    == core::cmp::Ordering::Equal
            }) {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Column positions in `meta` for the given names.
    fn column_positions(&self, meta: &TableMeta, names: &[String]) -> Result<Vec<usize>> {
        names
            .iter()
            .map(|n| {
                meta.columns
                    .iter()
                    .position(|c| c.name.eq_ignore_ascii_case(n))
                    .ok_or_else(|| Error::Error(format!("no such column: {n}")))
            })
            .collect()
    }

    /// Serialize the entire database into a byte vector holding a complete,
    /// valid SQLite database file — the equivalent of `sqlite3_serialize()`.
    ///
    /// Every page of the current committed database (WAL frames included, since
    /// the read is WAL-aware) is read in order and concatenated, so the result
    /// is byte-for-byte a database file that `sqlite3` opens with
    /// `PRAGMA integrity_check = ok` and identical contents. This backs the
    /// shell's `.backup`/`.save` commands and lets a caller snapshot a
    /// `:memory:` database.
    ///
    /// The read/write format version bytes on page 1 are normalized to the
    /// rollback-journal value, so a database currently in WAL mode serializes to
    /// a self-contained image that needs no companion `-wal` file.
    pub fn serialize(&self) -> Result<Vec<u8>> {
        let src = self.backend.source();
        let n = src.page_count();
        let page_size = src.header().page_size as usize;
        let mut out = Vec::with_capacity(n as usize * page_size);
        for i in 1..=n {
            out.extend_from_slice(src.page(i)?.data());
        }
        // Normalize the file-format read/write version bytes (offsets 18/19) to
        // 1 (rollback journal), so a WAL-mode database yields a standalone image.
        if out.len() >= 20 {
            if out[18] == 2 {
                out[18] = 1;
            }
            if out[19] == 2 {
                out[19] = 1;
            }
        }
        Ok(out)
    }

    /// Create a change-tracking [`Session`](crate::Session) on this connection
    /// (roadmap D5). Call [`Session::attach`](crate::Session::attach) to begin
    /// recording, run some `INSERT`/`UPDATE`/`DELETE`, then
    /// [`Session::changeset`](Self::session_changeset) — reached through the
    /// connection — to obtain the SQLite-compatible changeset blob.
    ///
    /// Only one session is active at a time; creating a new one replaces any
    /// previous session's recorder on this connection.
    pub fn create_session(&self) -> crate::session::Session {
        let state = alloc::rc::Rc::new(core::cell::RefCell::new(
            crate::session::SessionState::default(),
        ));
        *self.session.borrow_mut() = Some(state.clone());
        crate::session::Session::new(state)
    }

    /// Produce the changeset blob for `session`, reading the current values of
    /// changed rows live from the database (so coalesced inserts/updates carry
    /// their final values). Mirrors `sqlite3session_changeset`.
    ///
    /// The blob is byte-compatible with SQLite's session extension for the
    /// supported table shape (a rowid table with a single `INTEGER PRIMARY KEY`).
    pub fn session_changeset(&self, session: &crate::session::Session) -> Result<Vec<u8>> {
        // Snapshot the recorded changes, then serialize with a live row reader.
        // `serialize` calls back into the closure by table name + the row's
        // primary-key column values, and expects the row's current full column
        // values (visible columns, declared order) or `None` if it is gone.
        let state = session.state.borrow();
        // The closure reads live rows; the first error it hits is captured here
        // and surfaced after serialization.
        let mut err: Option<Error> = None;
        let bytes = crate::session::serialize(&state, |table, pk| {
            match self.session_read_row_by_pk(table, pk) {
                Ok(row) => row,
                Err(e) => {
                    err.get_or_insert(e);
                    None
                }
            }
        });
        if let Some(e) = err {
            return Err(e);
        }
        Ok(bytes)
    }

    /// Produce the **patchset** blob for `session`, reading the current values of
    /// changed rows live from the database. Mirrors `sqlite3session_patchset`.
    ///
    /// A patchset is the [`session_changeset`](Self::session_changeset) format
    /// with the old, non-primary-key values omitted: a `DELETE` record carries
    /// only the primary-key columns, and an `UPDATE` record carries only the
    /// primary-key columns plus the changed new values (no `old.*` record). The
    /// blob is byte-compatible with SQLite's session extension for every
    /// supported table shape (single `INTEGER PRIMARY KEY`, single non-integer
    /// PK, composite PK, and `WITHOUT ROWID`).
    ///
    /// A patchset produced here can be applied with
    /// [`changeset_apply`](Self::changeset_apply), which accepts both formats.
    pub fn session_patchset(&self, session: &crate::session::Session) -> Result<Vec<u8>> {
        let state = session.state.borrow();
        let mut err: Option<Error> = None;
        let bytes = crate::session::serialize_patchset(&state, |table, pk| {
            match self.session_read_row_by_pk(table, pk) {
                Ok(row) => row,
                Err(e) => {
                    err.get_or_insert(e);
                    None
                }
            }
        });
        if let Some(e) = err {
            return Err(e);
        }
        Ok(bytes)
    }

    /// Read the current full row (visible columns, declared order) of `table`
    /// whose primary-key columns equal `pk` (the PK column values, in column
    /// order). Returns `None` if no such row exists. Used by
    /// [`session_changeset`](Self::session_changeset) to re-read the live value
    /// of a recorded row at changeset time.
    ///
    /// This runs a `SELECT <cols> FROM t WHERE pk1 IS ?1 AND …` through the
    /// normal query engine, so it works uniformly for every supported PK shape
    /// (single/ composite/ non-integer/ WITHOUT ROWID) — mirroring SQLite's
    /// `sessionSelectStmt`, which likewise selects by the primary-key columns.
    fn session_read_row_by_pk(&self, table: &str, pk: &[Value]) -> Result<Option<Vec<Value>>> {
        let meta = self.table_meta(table)?;
        let Some((_, pk_positions)) = self.session_pk_layout(table, &meta)? else {
            // No declared PK — not a recorded shape; treat as "row not found".
            return Ok(None);
        };
        if pk_positions.len() != pk.len() {
            return Ok(None);
        }
        let quote = |n: &str| alloc::format!("\"{}\"", n.replace('"', "\"\""));
        let visible: Vec<&ColumnInfo> = meta.columns.iter().filter(|c| !c.hidden).collect();
        let cols_sql: Vec<String> = visible.iter().map(|c| quote(&c.name)).collect();
        let mut wheres: Vec<String> = Vec::with_capacity(pk.len());
        let mut positional: Vec<Value> = Vec::with_capacity(pk.len());
        for (pos, val) in pk_positions.iter().zip(pk) {
            if *pos >= visible.len() {
                return Ok(None);
            }
            positional.push(val.clone());
            wheres.push(alloc::format!(
                "{} IS ?{}",
                quote(&visible[*pos].name),
                positional.len()
            ));
        }
        let sql = alloc::format!(
            "SELECT {} FROM {} WHERE {}",
            cols_sql.join(","),
            quote(table),
            wheres.join(" AND ")
        );
        let params = Params {
            positional,
            named: Vec::new(),
        };
        let res = self.query_params(&sql, &params)?;
        Ok(res.rows.into_iter().next())
    }

    /// The session primary-key layout for `table`: per-visible-column PK flags
    /// (SQLite's `abPK`) and the PK column positions in column order. Returns
    /// `None` if the table has no declared primary key (the session module does
    /// not record such tables under its default configuration).
    ///
    /// For a single `INTEGER PRIMARY KEY` this is just that column; for a
    /// composite / non-integer / `WITHOUT ROWID` key it is every primary-key
    /// column, in declared order — exactly the columns SQLite flags as PK.
    fn session_pk_layout(
        &self,
        table: &str,
        meta: &TableMeta,
    ) -> Result<Option<(Vec<u8>, Vec<usize>)>> {
        let visible_ncol = meta.columns.iter().filter(|c| !c.hidden).count();
        // A single INTEGER PRIMARY KEY (rowid alias) is recorded directly: it is
        // the sole PK column, so its `abPK` byte is 1.
        if let Some(ipk) = meta.ipk {
            if ipk >= visible_ncol {
                return Ok(None);
            }
            let flags: Vec<u8> = (0..visible_ncol).map(|i| u8::from(i == ipk)).collect();
            return Ok(Some((flags, alloc::vec![ipk])));
        }
        // Otherwise re-derive the PK columns from the table's DDL. This covers a
        // composite PK, a non-integer single PK, and a WITHOUT ROWID table.
        let obj = match self.schema.table(table) {
            Some(o) => o,
            None => return Ok(None),
        };
        let Some(sql) = obj.sql.as_ref() else {
            return Ok(None);
        };
        let Statement::CreateTable(ct) = sql::parse_one(sql)? else {
            return Ok(None);
        };
        // `primary_key_positions` returns the PK columns in PRIMARY-KEY-clause
        // order. That order is the 1-based PK ordinal SQLite's `abPK`/table_xinfo
        // `pk` reports (so `PRIMARY KEY(b, a)` gives b→1, a→2). Build the per-
        // column ordinal byte array from it, keeping non-PK columns at 0.
        let pk_decl = primary_key_positions(&ct);
        if pk_decl.is_empty() {
            return Ok(None);
        }
        let mut flags: Vec<u8> = alloc::vec![0u8; visible_ncol];
        for (ordinal, &pos) in pk_decl.iter().enumerate() {
            if pos < visible_ncol {
                flags[pos] = (ordinal + 1) as u8;
            }
        }
        // The session hashes and stores primary-key *values* in column order (it
        // iterates columns 0..nCol and picks out the PK-flagged ones), regardless
        // of the PRIMARY KEY clause order. So the value positions are the flagged
        // columns in ascending column order.
        let pk_positions: Vec<usize> = (0..visible_ncol).filter(|i| flags[*i] != 0).collect();
        if pk_positions.is_empty() {
            return Ok(None);
        }
        Ok(Some((flags, pk_positions)))
    }

    /// Apply a changeset **or patchset** blob (as produced by
    /// [`session_changeset`](Self::session_changeset),
    /// [`session_patchset`](Self::session_patchset), or SQLite's session
    /// extension) to this connection's database, reproducing
    /// `sqlite3changeset_apply`'s default behaviour (roadmap D5). SQLite's apply
    /// accepts both formats, and so does this: a patchset's `DELETE`/`UPDATE`
    /// records (which omit the old, non-PK values) match their target row by
    /// primary key only.
    ///
    /// Each `INSERT`/`UPDATE`/`DELETE` record is applied to the matching table.
    /// The default conflict dispositions are honoured:
    ///
    /// * A `DELETE`/`UPDATE` whose target row is missing (`NOTFOUND`) or whose
    ///   recorded `old.*` values no longer match the live row (`DATA`) is
    ///   **omitted** (silently skipped).
    /// * An `INSERT` whose primary key already exists, or any change that hits a
    ///   constraint (`CONFLICT`/`CONSTRAINT`), **aborts** the whole apply: every
    ///   change made so far is rolled back and an error is returned.
    ///
    /// The entire apply runs inside a savepoint, so an abort leaves the database
    /// exactly as it was before the call.
    ///
    /// # Scope (first slice)
    ///
    /// Mirrors the generation side: rowid tables whose primary key is a single
    /// `INTEGER PRIMARY KEY` column. A table named in the changeset that is
    /// absent, of a different column count, or has a mismatched primary-key
    /// layout is treated as a schema mismatch and its changes are skipped (as
    /// SQLite does). Values of every storage class are supported.
    pub fn changeset_apply(&mut self, changeset: &[u8]) -> Result<()> {
        // The default conflict handler reproduces sqlite's default xConflict:
        // omit a DATA/NOTFOUND (missing / mismatched DELETE-UPDATE target),
        // abort a CONFLICT/CONSTRAINT (a colliding INSERT or a constraint hit).
        self.changeset_apply_with(changeset, |kind| match kind {
            crate::session::ConflictType::Data | crate::session::ConflictType::NotFound => {
                crate::session::ConflictAction::Omit
            }
            crate::session::ConflictType::Conflict | crate::session::ConflictType::Constraint => {
                crate::session::ConflictAction::Abort
            }
        })
    }

    /// Apply a changeset **or patchset** blob like
    /// [`changeset_apply`](Self::changeset_apply), but drive conflict resolution
    /// through the caller-supplied handler `on_conflict` — the equivalent of the
    /// `xConflict` callback of SQLite's `sqlite3changeset_apply`.
    ///
    /// For every change that cannot be applied cleanly the handler is called with
    /// the [`ConflictType`](crate::ConflictType) and returns a
    /// [`ConflictAction`](crate::ConflictAction):
    ///
    /// * [`Omit`](crate::ConflictAction::Omit) — skip this change, keep applying.
    /// * [`Replace`](crate::ConflictAction::Replace) — force the change through:
    ///   a [`Conflict`](crate::ConflictType::Conflict) `INSERT` deletes the
    ///   colliding row then inserts; a [`Data`](crate::ConflictType::Data)
    ///   `UPDATE`/`DELETE` is re-matched by primary key alone. `Replace` on a
    ///   [`NotFound`](crate::ConflictType::NotFound) or
    ///   [`Constraint`](crate::ConflictType::Constraint) conflict (where SQLite
    ///   does not permit it) is treated as `Abort`.
    /// * [`Abort`](crate::ConflictAction::Abort) — roll back every change made so
    ///   far and return an error.
    ///
    /// The whole apply runs inside a savepoint, so an abort restores the database
    /// to its state before the call. Supports the same table shapes as
    /// [`changeset_apply`](Self::changeset_apply) (any declared primary key). A
    /// `Replace` on an `INSERT` removes the primary-key-colliding row; a row that
    /// collides only on a *secondary* `UNIQUE` index surfaces as a separate
    /// `Constraint` conflict rather than being replaced.
    pub fn changeset_apply_with(
        &mut self,
        changeset: &[u8],
        mut on_conflict: impl FnMut(crate::session::ConflictType) -> crate::session::ConflictAction,
    ) -> Result<()> {
        let tables = crate::session::parse_changeset(changeset)?;
        if tables.is_empty() {
            return Ok(());
        }

        const SP: &str = "graphite_changeset_apply";
        // Wrap the whole apply in a savepoint so an abort (a CONFLICT/CONSTRAINT
        // under the default disposition, or a handler-requested Abort) rolls back
        // every change applied so far, exactly like sqlite's ROLLBACK-TO + RELEASE.
        self.execute_params(&alloc::format!("SAVEPOINT \"{SP}\""), &Params::default())?;

        let mut rebase = None;
        let result = self.changeset_apply_inner(&tables, &mut on_conflict, &mut rebase);

        match result {
            Ok(()) => {
                self.execute_params(&alloc::format!("RELEASE \"{SP}\""), &Params::default())?;
                Ok(())
            }
            Err(e) => {
                let _ = self
                    .execute_params(&alloc::format!("ROLLBACK TO \"{SP}\""), &Params::default());
                let _ =
                    self.execute_params(&alloc::format!("RELEASE \"{SP}\""), &Params::default());
                Err(e)
            }
        }
    }

    /// Apply a changeset like [`changeset_apply_with`](Self::changeset_apply_with)
    /// and, in addition, capture and return a **rebase** blob describing how each
    /// conflict was resolved. The blob configures a [`Rebaser`](crate::Rebaser)
    /// so a *local* changeset can be rebased onto these just-applied (remote)
    /// changes. Mirrors `sqlite3changeset_apply_v2`'s rebase output (roadmap D5).
    ///
    /// On a handler-requested `Abort` (or a constraint the handler aborts on) the
    /// apply rolls back and returns the error, and no rebase blob is produced.
    ///
    /// # Errors
    /// As [`changeset_apply_with`](Self::changeset_apply_with).
    pub fn changeset_apply_rebase(
        &mut self,
        changeset: &[u8],
        mut on_conflict: impl FnMut(crate::session::ConflictType) -> crate::session::ConflictAction,
    ) -> Result<Vec<u8>> {
        let tables = crate::session::parse_changeset(changeset)?;
        if tables.is_empty() {
            return Ok(Vec::new());
        }
        const SP: &str = "graphite_changeset_apply";
        self.execute_params(&alloc::format!("SAVEPOINT \"{SP}\""), &Params::default())?;
        let mut rebase = Some(Vec::new());
        let result = self.changeset_apply_inner(&tables, &mut on_conflict, &mut rebase);
        match result {
            Ok(()) => {
                self.execute_params(&alloc::format!("RELEASE \"{SP}\""), &Params::default())?;
                Ok(crate::session::serialize_rebase(
                    &rebase.unwrap_or_default(),
                ))
            }
            Err(e) => {
                let _ = self
                    .execute_params(&alloc::format!("ROLLBACK TO \"{SP}\""), &Params::default());
                let _ =
                    self.execute_params(&alloc::format!("RELEASE \"{SP}\""), &Params::default());
                Err(e)
            }
        }
    }

    /// The body of [`changeset_apply`](Self::changeset_apply), run inside the
    /// caller's savepoint. Returns `Err` to signal an abort (the caller rolls
    /// back).
    fn changeset_apply_inner(
        &mut self,
        tables: &[crate::session::TableChangeset],
        on_conflict: &mut dyn FnMut(crate::session::ConflictType) -> crate::session::ConflictAction,
        rebase: &mut Option<Vec<crate::session::RebaseEntry>>,
    ) -> Result<()> {
        for tbl in tables {
            // Resolve the target table; a missing table is a schema mismatch
            // (skip the whole table's changes), matching sqlite's xFilter=NULL
            // + "no such table" log-and-continue.
            let meta = match self.table_meta(&tbl.name) {
                Ok(m) => m,
                Err(_) => continue,
            };

            // Resolve the table's primary-key layout (single/composite/non-int/
            // WITHOUT ROWID). A table with no declared primary key is skipped.
            let Some((expected_pk, _)) = self.session_pk_layout(&tbl.name, &meta)? else {
                continue;
            };
            let cols: Vec<&ColumnInfo> = meta.columns.iter().filter(|c| !c.hidden).collect();
            // The changeset header's column count and PK-flag layout must match
            // the live table, otherwise skip (schema mismatch), matching sqlite.
            if cols.len() != tbl.ncol || expected_pk != tbl.pk_flags {
                continue;
            }
            let col_names: Vec<String> = cols.iter().map(|c| c.name.clone()).collect();

            for change in &tbl.changes {
                self.apply_one_change(
                    &tbl.name,
                    &col_names,
                    &tbl.pk_flags,
                    change,
                    on_conflict,
                    rebase,
                )?;
            }
        }
        Ok(())
    }

    /// Apply one parsed change record, resolving any conflict through
    /// `on_conflict` (see [`changeset_apply_with`](Self::changeset_apply_with)).
    /// Returns `Err` only when the change must abort the whole apply.
    #[allow(clippy::too_many_arguments)]
    fn apply_one_change(
        &mut self,
        table: &str,
        col_names: &[String],
        pk_flags: &[u8],
        change: &crate::session::ChangeRecord,
        on_conflict: &mut dyn FnMut(crate::session::ConflictType) -> crate::session::ConflictAction,
        rebase: &mut Option<Vec<crate::session::RebaseEntry>>,
    ) -> Result<()> {
        use crate::session::{ChangeOp, ConflictAction as CA, ConflictType as CT};

        let quote = |n: &str| alloc::format!("\"{}\"", n.replace('"', "\"\""));
        let qtable = quote(table);
        let ncol = col_names.len();
        let is_pk = |i: usize| pk_flags.get(i).copied().unwrap_or(0) != 0;
        // Capture a rebase record for a conflict resolved OMIT/REPLACE (a no-op
        // unless `changeset_apply_rebase` is collecting). Values follow SQLite's
        // `sessionRebaseAdd`: old for a DELETE or an UPDATE's PK columns, else new.
        let mut capture = |action: CA| {
            let Some(entries) = rebase.as_mut() else {
                return;
            };
            if !matches!(action, CA::Omit | CA::Replace) {
                return;
            }
            let mut values = Vec::with_capacity(ncol);
            for i in 0..ncol {
                let use_old =
                    change.op == ChangeOp::Delete || (change.op == ChangeOp::Update && is_pk(i));
                let src = if use_old { &change.old } else { &change.new };
                values.push(src.get(i).cloned().flatten());
            }
            entries.push(crate::session::RebaseEntry {
                table: table.to_string(),
                ncol,
                pk_flags: pk_flags.to_vec(),
                op: change.op,
                replace: matches!(action, CA::Replace),
                values,
            });
        };
        // The error returned when the handler aborts a conflict that carries no
        // underlying engine error (a handler-requested Abort, or a Replace where
        // sqlite does not permit one). Mirrors `sqlite3changeset_apply`'s
        // `SQLITE_ABORT`.
        let abort_err = || Error::Constraint(String::from("changeset apply aborted by conflict"));

        // A PK-only WHERE clause built from a change's PK columns, matching the
        // row by primary key alone (used to detect DATA vs NOTFOUND, and to
        // force a Replace through).
        let pk_where = |source: &[Option<Value>]| -> (String, Vec<Value>) {
            let mut wheres: Vec<String> = Vec::new();
            let mut positional: Vec<Value> = Vec::new();
            for (i, name) in col_names.iter().enumerate() {
                if is_pk(i) {
                    let v = source.get(i).and_then(|o| o.clone()).unwrap_or(Value::Null);
                    positional.push(v);
                    wheres.push(alloc::format!("{} IS ?{}", quote(name), positional.len()));
                }
            }
            (wheres.join(" AND "), positional)
        };

        match change.op {
            ChangeOp::Insert => {
                let cols_sql: Vec<String> = col_names.iter().map(|c| quote(c)).collect();
                let placeholders: Vec<String> =
                    (1..=ncol).map(|i| alloc::format!("?{i}")).collect();
                let sql = alloc::format!(
                    "INSERT INTO {qtable}({}) VALUES({})",
                    cols_sql.join(","),
                    placeholders.join(",")
                );
                let positional: Vec<Value> = change
                    .new
                    .iter()
                    .map(|v| v.clone().unwrap_or(Value::Null))
                    .collect();
                let params = Params {
                    positional,
                    named: Vec::new(),
                };
                match self.execute_params(&sql, &params) {
                    Ok(_) => Ok(()),
                    // Only a constraint violation is a changeset conflict; any
                    // other error propagates unchanged.
                    Err(e) if e.is_constraint() => {
                        // Classify: a colliding primary key is CONFLICT, any
                        // other constraint (secondary UNIQUE / NOT NULL / CHECK)
                        // is CONSTRAINT.
                        let pk_exists =
                            self.session_pk_row_exists(table, col_names, pk_flags, &change.new)?;
                        let kind = if pk_exists {
                            CT::Conflict
                        } else {
                            CT::Constraint
                        };
                        let action = on_conflict(kind);
                        capture(action);
                        match action {
                            CA::Omit => Ok(()),
                            CA::Abort => Err(e),
                            CA::Replace if kind == CT::Conflict => {
                                // Delete the primary-key-colliding row, then
                                // retry the insert.
                                let (w, wp) = pk_where(&change.new);
                                let _ = self.execute_params(
                                    &alloc::format!("DELETE FROM {qtable} WHERE {w}"),
                                    &Params {
                                        positional: wp,
                                        named: Vec::new(),
                                    },
                                )?;
                                match self.execute_params(&sql, &params) {
                                    Ok(_) => Ok(()),
                                    // A row that also collides on a secondary
                                    // UNIQUE index is a separate CONSTRAINT.
                                    Err(e2) if e2.is_constraint() => {
                                        let a2 = on_conflict(CT::Constraint);
                                        capture(a2);
                                        match a2 {
                                            CA::Omit => Ok(()),
                                            _ => Err(e2),
                                        }
                                    }
                                    Err(e2) => Err(e2),
                                }
                            }
                            // Replace is not permitted for a CONSTRAINT conflict;
                            // treat it as Abort (as sqlite does).
                            CA::Replace => Err(e),
                        }
                    }
                    Err(e) => Err(e),
                }
            }
            ChangeOp::Delete => {
                // Full match: primary key + every present old non-PK value.
                let mut wheres: Vec<String> = Vec::new();
                let mut positional: Vec<Value> = Vec::new();
                for (i, name) in col_names.iter().enumerate() {
                    let old = &change.old[i];
                    if is_pk(i) {
                        let v = old.clone().unwrap_or(Value::Null);
                        positional.push(v);
                        wheres.push(alloc::format!("{} IS ?{}", quote(name), positional.len()));
                    } else if let Some(v) = old {
                        positional.push(v.clone());
                        wheres.push(alloc::format!("{} IS ?{}", quote(name), positional.len()));
                    }
                }
                let sql = alloc::format!("DELETE FROM {qtable} WHERE {}", wheres.join(" AND "));
                let n = self.execute_params(
                    &sql,
                    &Params {
                        positional,
                        named: Vec::new(),
                    },
                )?;
                if n >= 1 {
                    return Ok(());
                }
                // 0 rows changed: DATA (the PK row exists but old.* differ) or
                // NOTFOUND (no row with that PK).
                let kind = if self.session_pk_row_exists(table, col_names, pk_flags, &change.old)? {
                    CT::Data
                } else {
                    CT::NotFound
                };
                let action = on_conflict(kind);
                capture(action);
                match action {
                    CA::Omit => Ok(()),
                    CA::Replace if kind == CT::Data => {
                        // Force the delete through, matched by primary key alone.
                        let (w, wp) = pk_where(&change.old);
                        let _ = self.execute_params(
                            &alloc::format!("DELETE FROM {qtable} WHERE {w}"),
                            &Params {
                                positional: wp,
                                named: Vec::new(),
                            },
                        )?;
                        Ok(())
                    }
                    // Abort, or Replace on a NOTFOUND (which sqlite forbids).
                    _ => Err(abort_err()),
                }
            }
            ChangeOp::Update => {
                let mut sets: Vec<String> = Vec::new();
                let mut wheres: Vec<String> = Vec::new();
                let mut positional: Vec<Value> = Vec::new();

                for (i, name) in col_names.iter().enumerate() {
                    if !is_pk(i)
                        && let Some(v) = &change.new[i]
                    {
                        positional.push(v.clone());
                        sets.push(alloc::format!("{}=?{}", quote(name), positional.len()));
                    }
                }
                if sets.is_empty() {
                    // No column actually changes; nothing to apply.
                    return Ok(());
                }
                for (i, name) in col_names.iter().enumerate() {
                    let old = &change.old[i];
                    if is_pk(i) {
                        let v = old.clone().unwrap_or(Value::Null);
                        positional.push(v);
                        wheres.push(alloc::format!("{} IS ?{}", quote(name), positional.len()));
                    } else if let Some(v) = old {
                        positional.push(v.clone());
                        wheres.push(alloc::format!("{} IS ?{}", quote(name), positional.len()));
                    }
                }
                let sql = alloc::format!(
                    "UPDATE {qtable} SET {} WHERE {}",
                    sets.join(","),
                    wheres.join(" AND ")
                );
                let n = self.execute_params(
                    &sql,
                    &Params {
                        positional,
                        named: Vec::new(),
                    },
                )?;
                if n >= 1 {
                    return Ok(());
                }
                // 0 rows changed: DATA or NOTFOUND, exactly like DELETE.
                let kind = if self.session_pk_row_exists(table, col_names, pk_flags, &change.old)? {
                    CT::Data
                } else {
                    CT::NotFound
                };
                let action = on_conflict(kind);
                capture(action);
                match action {
                    CA::Omit => Ok(()),
                    CA::Replace if kind == CT::Data => {
                        // Force the update through, matched by primary key alone.
                        let mut sets: Vec<String> = Vec::new();
                        let mut positional: Vec<Value> = Vec::new();
                        for (i, name) in col_names.iter().enumerate() {
                            if !is_pk(i)
                                && let Some(v) = &change.new[i]
                            {
                                positional.push(v.clone());
                                sets.push(alloc::format!("{}=?{}", quote(name), positional.len()));
                            }
                        }
                        let (w, wp) = pk_where(&change.old);
                        positional.extend(wp);
                        // Renumber the WHERE placeholders to follow the SET ones.
                        let mut idx = sets.len();
                        let w = w
                            .split(" AND ")
                            .map(|term| {
                                idx += 1;
                                // term is `"col" IS ?K`; rewrite the placeholder.
                                let cut = term.rfind('?').unwrap_or(term.len());
                                alloc::format!("{}?{}", &term[..cut], idx)
                            })
                            .collect::<Vec<_>>()
                            .join(" AND ");
                        let sql =
                            alloc::format!("UPDATE {qtable} SET {} WHERE {}", sets.join(","), w);
                        match self.execute_params(
                            &sql,
                            &Params {
                                positional,
                                named: Vec::new(),
                            },
                        ) {
                            Ok(_) => Ok(()),
                            Err(e) if e.is_constraint() => {
                                let a2 = on_conflict(CT::Constraint);
                                capture(a2);
                                match a2 {
                                    CA::Omit => Ok(()),
                                    _ => Err(e),
                                }
                            }
                            Err(e) => Err(e),
                        }
                    }
                    _ => Err(abort_err()),
                }
            }
        }
    }

    /// Whether a row whose primary-key columns equal `source`'s PK-flagged
    /// values exists in `table`. Used by [`apply_one_change`](Self::apply_one_change)
    /// to distinguish a `DATA` conflict (row present, values differ) from a
    /// `NOTFOUND` conflict, and a primary-key `CONFLICT` from a secondary
    /// `CONSTRAINT`.
    fn session_pk_row_exists(
        &self,
        table: &str,
        col_names: &[String],
        pk_flags: &[u8],
        source: &[Option<Value>],
    ) -> Result<bool> {
        let quote = |n: &str| alloc::format!("\"{}\"", n.replace('"', "\"\""));
        let mut wheres: Vec<String> = Vec::new();
        let mut positional: Vec<Value> = Vec::new();
        for (i, name) in col_names.iter().enumerate() {
            if pk_flags.get(i).copied().unwrap_or(0) != 0 {
                let v = source.get(i).and_then(|o| o.clone()).unwrap_or(Value::Null);
                positional.push(v);
                wheres.push(alloc::format!("{} IS ?{}", quote(name), positional.len()));
            }
        }
        if wheres.is_empty() {
            return Ok(false);
        }
        let sql = alloc::format!(
            "SELECT 1 FROM {} WHERE {} LIMIT 1",
            quote(table),
            wheres.join(" AND ")
        );
        let res = self.query_params(
            &sql,
            &Params {
                positional,
                named: Vec::new(),
            },
        )?;
        Ok(!res.rows.is_empty())
    }

    /// The session-recording part of
    /// [`record_session_change`](Self::record_session_change), with the
    /// change's `indirect` flag given (the VM passes its pre-update depth).
    #[allow(clippy::too_many_arguments)]
    fn session_record_row(
        &self,
        table: &str,
        meta: &TableMeta,
        op: crate::session::ChangeOp,
        rowid: i64,
        old_row: Option<&[Value]>,
        new_row: Option<&[Value]>,
        indirect: bool,
    ) {
        if self.session.borrow().is_none() {
            return;
        }
        // Resolve the primary-key layout (per-column flags + PK positions).
        let Ok(Some((pk_flags, pk_positions))) = self.session_pk_layout(table, meta) else {
            return;
        };
        let ncol = pk_flags.len();

        // Extract this row's primary-key values (column order). For an INTEGER
        // PRIMARY KEY column (a rowid alias) use the row's own value when it is a
        // concrete integer (so an UPDATE that changes the rowid keys correctly on
        // both the old and new value); fall back to the passed `rowid` when the
        // stored slot is NULL (e.g. an auto-assigned INSERT).
        let pk_values = |row: &[Value]| -> Option<Vec<Value>> {
            if row.len() < ncol {
                return None;
            }
            let mut out = Vec::with_capacity(pk_positions.len());
            for &p in &pk_positions {
                let v = if Some(p) == meta.ipk {
                    match &row[p] {
                        Value::Integer(i) => Value::Integer(*i),
                        _ => Value::Integer(rowid),
                    }
                } else {
                    row[p].clone()
                };
                out.push(v);
            }
            Some(out)
        };

        match op {
            crate::session::ChangeOp::Insert => {
                let Some(row) = new_row else { return };
                let Some(pk) = pk_values(row) else { return };
                // SQLite stores only the PK in an insert's original record; the
                // live row is re-read at changeset time. `old` here is unused.
                let old = alloc::vec![Value::Null; ncol];
                self.session
                    .borrow()
                    .as_ref()
                    .unwrap()
                    .borrow_mut()
                    .record(table, ncol, &pk_flags, op, pk, old, indirect);
            }
            crate::session::ChangeOp::Delete => {
                let Some(row) = old_row else { return };
                if row.len() < ncol {
                    return;
                }
                let Some(pk) = pk_values(row) else { return };
                self.session.borrow().as_ref().unwrap().borrow_mut().record(
                    table,
                    ncol,
                    &pk_flags,
                    op,
                    pk,
                    row[..ncol].to_vec(),
                    indirect,
                );
            }
            crate::session::ChangeOp::Update => {
                let (Some(oldr), Some(newr)) = (old_row, new_row) else {
                    return;
                };
                if oldr.len() < ncol || newr.len() < ncol {
                    return;
                }
                let (Some(old_pk), Some(new_pk)) = (pk_values(oldr), pk_values(newr)) else {
                    return;
                };
                {
                    let cell = self.session.borrow();
                    let state = cell.as_ref().unwrap();
                    // Change keyed by the OLD primary key (op = UPDATE).
                    state.borrow_mut().record(
                        table,
                        ncol,
                        &pk_flags,
                        crate::session::ChangeOp::Update,
                        old_pk,
                        oldr[..ncol].to_vec(),
                        indirect,
                    );
                    // Change keyed by the NEW primary key (op = INSERT). If the
                    // PK did not change this coalesces into the UPDATE above.
                    state.borrow_mut().record(
                        table,
                        ncol,
                        &pk_flags,
                        crate::session::ChangeOp::Insert,
                        new_pk,
                        alloc::vec![Value::Null; ncol],
                        indirect,
                    );
                }
            }
        }
    }

    /// Commit the temp / attached databases that hold staged changes: at an
    /// autocommit statement end, a TEMP trigger may have written a database
    /// other than the statement's own target.
    fn commit_other_dirty(&mut self) -> Result<()> {
        if let Some(t) = &mut self.temp_db
            && let Ok(w) = t.backend.writer()
            && w.resident_dirty_pages() > 0
        {
            w.commit()?;
            if !t.schema.is_current(t.backend.source()) {
                t.schema = crate::vm::schema::VmSchema::reread(
                    &t.schema,
                    Schema::read(t.backend.source())?,
                );
            }
        }
        for d in &mut self.attached {
            if let Ok(w) = d.backend.writer()
                && w.resident_dirty_pages() > 0
            {
                w.commit()?;
                if !d.schema.is_current(d.backend.source()) {
                    d.schema = crate::vm::schema::VmSchema::reread(
                        &d.schema,
                        Schema::read(d.backend.source())?,
                    );
                }
            }
        }
        Ok(())
    }

    // ---- index DDL & maintenance --------------------------------------------

    // ---- SELECT execution ---------------------------------------------------

    /// Scan a `WITHOUT ROWID` table's clustered index b-tree, decoding each entry
    /// (stored PK-first) back into declared column order.
    /// Scan a table's rows (declared column order) independent of its storage
    /// kind: rowid tables via [`scan_table`](Self::scan_table) (rowids dropped),
    /// WITHOUT ROWID (index-organized) tables via
    /// [`scan_without_rowid`](Self::scan_without_rowid). Used by the storage-kind
    /// agnostic foreign-key existence checks, where either side may be WITHOUT
    /// ROWID (a rowid `TableCursor` misreads an index-organized b-tree's pages as
    /// table-leaf pages: `table-leaf cell on non-table-leaf page`).
    fn scan_rows(&self, meta: &TableMeta) -> Result<Vec<Vec<Value>>> {
        if meta.without_rowid {
            self.scan_without_rowid(meta)
        } else {
            Ok(self.scan_table(meta)?.into_iter().map(|(_, r)| r).collect())
        }
    }

    fn scan_without_rowid(&self, meta: &TableMeta) -> Result<Vec<Vec<Value>>> {
        let encoding = self.backend.source().header().text_encoding;
        let mut cur = IndexCursor::new(self.backend.source(), meta.root);
        let mut out = Vec::new();
        while let Some(payload) = cur.next()? {
            let storage = decode_record(&payload, encoding)?;
            let mut row = unpermute_row(meta, storage);
            self.compute_generated(meta, &mut row)?;
            out.push(row);
        }
        Ok(out)
    }

    /// Resolve a `schema.` qualifier to a database: `None`/`main` → `Main`;
    /// `temp`/`temporary` → `Temp`; an attached name → `Attached(index)`; an
    /// unknown name is an error.
    fn resolve_db(&self, schema: Option<&str>) -> Result<DbRef> {
        match schema {
            // An unqualified name resolves against the active `main` slot — which,
            // during a write to a non-main target, is the swapped-in target. (An
            // unqualified name that also lives in the original main is the separate
            // Track-E residual, left as-is.)
            None => Ok(DbRef::Main),
            Some(s) if s.eq_ignore_ascii_case("main") => Ok(self.apply_swap(DbRef::Main)),
            Some(s) if s.eq_ignore_ascii_case("temp") || s.eq_ignore_ascii_case("temporary") => {
                Ok(self.apply_swap(DbRef::Temp))
            }
            Some(s) => self
                .attached
                .iter()
                .position(|d| d.name.eq_ignore_ascii_case(s))
                .map(DbRef::Attached)
                .map(|r| self.apply_swap(r))
                .ok_or_else(|| Error::Error(alloc::format!("unknown database {s}"))),
        }
    }

    /// During a write to a non-main target (`swap_active`), that database is
    /// physically in the active `main` slot and the original main is in the
    /// target's swapped-out slot — but the qualifier→slot lookup above is unchanged.
    /// Exchange the two so a *qualified* reference resolves to the right physical
    /// database: `main` → the target's old slot, the target's own name → `main`.
    /// A no-op outside a live swap, or for any other database.
    fn apply_swap(&self, raw: DbRef) -> DbRef {
        match self.swap_active.get() {
            None | Some(DbRef::Main) => raw,
            Some(DbRef::Attached(i)) => match raw {
                DbRef::Main => DbRef::Attached(i),
                DbRef::Attached(j) if j == i => DbRef::Main,
                other => other,
            },
            Some(DbRef::Temp) => match raw {
                DbRef::Main => DbRef::Temp,
                DbRef::Temp => DbRef::Main,
                other => other,
            },
        }
    }

    /// Resolve the database for a *table reference* (a query/DML/`DROP`/`ALTER`
    /// target), where SQLite reports an unknown schema qualifier as the
    /// referenced object being missing (`no such table: bad.t`) rather than
    /// `unknown database bad` — it reserves the latter for the `CREATE` forms,
    /// whose qualifier names a creation target rather than an object to look up.
    /// An unqualified name resolves like [`resolve_db`](Self::resolve_db) does
    /// for a bare target (a temp table can shadow `main`). `noun` is the object
    /// kind (`table`/`view`/`index`/`trigger`).
    fn resolve_db_or_missing(&self, schema: Option<&str>, name: &str, noun: &str) -> Result<DbRef> {
        match schema {
            None => Ok(self.unqualified_db(name)),
            Some(q) => self
                .resolve_db(schema)
                .map_err(|_| Error::Error(alloc::format!("no such {noun}: {q}.{name}"))),
        }
    }

    /// Re-attach an explicit schema qualifier to a `no such <kind>: <name>` error
    /// for a *known* database (`SELECT … FROM main.nope` → `no such table:
    /// main.nope`, not the bare `no such table: nope`). SQLite echoes the
    /// qualifier as written; the low-level lookups only know the bare object
    /// name, so the resolving call wraps its result with this. Noun-agnostic: it
    /// preserves whatever kind word the deep error produced (`table`/`view`/
    /// `index`/`trigger`) and only injects the qualifier. A no-op when the
    /// reference was unqualified, or when the error is not exactly this object's
    /// missing-object message (so an unrelated `no such column: …` is untouched).
    fn qualify_missing(schema: Option<&str>, name: &str, e: Error) -> Error {
        let Some(q) = schema else { return e };
        if let Error::Error(m) = &e
            && let Some(prefix) = m.strip_suffix(&alloc::format!(": {name}"))
            && prefix.starts_with("no such ")
        {
            return Error::Error(alloc::format!("{prefix}: {q}.{name}"));
        }
        e
    }

    /// The schema catalog and backend for a resolved database. `Temp` requires
    /// the temp database to exist (created by [`ensure_temp`](Self::ensure_temp)).
    fn db_parts(&self, db: DbRef) -> (&Schema, &Backend) {
        match db {
            DbRef::Main => (&self.schema, &self.backend),
            DbRef::Temp => {
                let t = self.temp_db.as_ref().expect("temp db exists");
                (&t.schema, &t.backend)
            }
            DbRef::Attached(i) => (&self.attached[i].schema, &self.attached[i].backend),
        }
    }

    /// The database an *unqualified* table name resolves to: the `temp` database
    /// when it holds the table (temp shadows main), else `main`.
    fn unqualified_db(&self, name: &str) -> DbRef {
        if let Some(t) = &self.temp_db
            && t.schema.table(name).is_some()
        {
            return DbRef::Temp;
        }
        // Inside a cross-database view read, unqualified names resolve in the
        // view's own database (when it has the table) before falling back to
        // main; nested subqueries inherit this via the shared cell.
        let def = self.read_default.get();
        if def != DbRef::Main {
            let (schema, _) = self.db_parts(def);
            if schema.table(name).is_some() {
                return def;
            }
        }
        // The active `main` schema wins next — SQLite resolves an unqualified name
        // main-first.
        if self.schema.table(name).is_some() {
            return DbRef::Main;
        }
        // Then attached databases, in attach order (SQLite's `main → temp →
        // attached` search). This lets `SELECT … FROM s` find a table living only
        // in an attached database; and, because a cross-database write swaps the
        // original `main` into the target's attached slot, it also lets a subquery
        // inside `UPDATE/DELETE aux.t …` resolve a `main` table while the write
        // targets `aux` (ROADMAP Track E). A name present in *both* the active db
        // and an attached one still binds to the active db, above.
        for (i, d) in self.attached.iter().enumerate() {
            if d.schema.table(name).is_some() {
                return DbRef::Attached(i);
            }
        }
        DbRef::Main
    }

    /// `iGeneration` of the database named `z_db`.
    pub(super) fn vm_schema_generation(&self, z_db: &str) -> u32 {
        self.vm_schema_gen
            .borrow()
            .get(&z_db.to_ascii_lowercase())
            .copied()
            .unwrap_or(0)
    }

    /// `s`, the schema of the database named `z_db`, at its generation.
    pub(super) fn vm_stamp_generation(
        &self,
        s: Rc<crate::vm::schema::VmSchema>,
        z_db: &str,
    ) -> Rc<crate::vm::schema::VmSchema> {
        s.with_generation(self.vm_schema_generation(z_db))
    }

    /// The schema of the database named `z_db` was reloaded from scratch
    /// (`sqlite3SchemaClear` bumps `iGeneration`); `reset` forgets it (a
    /// new attached database starts at 0).
    pub(super) fn vm_bump_generation(&self, z_db: &str, reset: bool) {
        let k = z_db.to_ascii_lowercase();
        let mut m = self.vm_schema_gen.borrow_mut();
        if reset {
            m.remove(&k);
        } else {
            *m.entry(k).or_insert(0) += 1;
        }
    }

    fn ensure_temp(&mut self) -> Result<()> {
        if self.temp_db.is_some() {
            return Ok(());
        }
        let vfs = crate::vfs::memory::MemoryVfs::new();
        let f = vfs.open("temp", OpenFlags::READ_WRITE_CREATE)?;
        let mut db = deferred_file::fresh_pager(WritePager::create(f, None, 4096)?)?;
        // TEMP uses the main database's text encoding (`ENC(db)`).
        db.reshape_if_pristine(None, Some(self.backend.source().header().text_encoding))?;
        let backend = Backend::Write(Box::new(db));
        let schema = Schema::read(backend.source())?;
        self.temp_db = Some(AttachedDb {
            name: "temp".into(),
            file: String::new(),
            backend,
            schema,
        });
        self.vm_aux_gen.set(self.vm_aux_gen.get() + 1);
        Ok(())
    }

    fn scan_table(&self, meta: &TableMeta) -> Result<Vec<(i64, Vec<Value>)>> {
        let encoding = self.backend.source().header().text_encoding;
        let mut rows = Vec::new();
        let mut cur = TableCursor::new(self.backend.source(), meta.root);
        let mut ok = cur.first()?;
        while ok {
            let rowid = cur.rowid()?;
            let values = self.decode_full_row(meta, rowid, &cur.payload()?, encoding)?;
            rows.push((rowid, values));
            ok = cur.next()?;
        }
        Ok(rows)
    }

    /// Decode a stored row into full column values: pad missing trailing columns
    /// with their `DEFAULT` (or NULL), and fill the INTEGER PRIMARY KEY column
    /// from the rowid. This is how `ALTER TABLE ADD COLUMN` defaults show up for
    /// rows written before the column existed.
    fn decode_full_row(
        &self,
        meta: &TableMeta,
        rowid: i64,
        payload: &[u8],
        encoding: crate::format::TextEncoding,
    ) -> Result<Vec<Value>> {
        let mut record = decode_record(payload, encoding)?;
        let n = meta.columns.len();
        // Fast path: no generated columns and no defaults to fill — the record
        // maps 1:1 onto the declared columns, so reuse its vector in place.
        if record.len() == n && meta.generated.iter().all(|g| g.is_none()) {
            promote_real_columns(meta, &mut record);
            if let Some(ipk) = meta.ipk
                && ipk < n
            {
                record[ipk] = Value::Integer(rowid);
            }
            return Ok(record);
        }
        let mut values = alloc::vec![Value::Null; n];
        // Map stored record values onto declared columns, skipping VIRTUAL
        // generated columns (which occupy no record slot). A record shorter than
        // the stored-column count means columns added by ALTER use their default.
        let mut ri = 0usize;
        for (i, def) in meta.defaults.iter().enumerate() {
            // A corrupt schema can leave `defaults` longer than the declared
            // column count (`values` is sized to `meta.columns`); stop rather
            // than index past the row so a malformed database errors/degrades
            // gracefully instead of panicking.
            if i >= n {
                break;
            }
            if meta.is_virtual(i) {
                continue;
            }
            if ri < record.len() {
                values[i] = core::mem::take(&mut record[ri]);
            } else if let Some(e) = def {
                values[i] = self.vm_eval_row_expr(e, &[], &[])?;
            }
            ri += 1;
        }
        promote_real_columns(meta, &mut values);
        if let Some(ipk) = meta.ipk
            && ipk < n
        {
            values[ipk] = Value::Integer(rowid);
        }
        self.compute_generated(meta, &mut values)?;
        Ok(values)
    }

    /// Fill in the VIRTUAL generated columns of `values` (computed on read).
    /// STORED generated columns are read back from the record, not recomputed.
    fn compute_generated(&self, meta: &TableMeta, values: &mut [Value]) -> Result<()> {
        if meta.generated.iter().all(|g| g.is_none()) {
            return Ok(());
        }
        self.eval_generated_in_order(meta, values, false)
    }

    /// Evaluate generated columns in dependency order, so a generated column may
    /// reference another declared *later* in the table (SQLite resolves these
    /// forward references). `recompute_stored` distinguishes the write path
    /// (all generated columns) from the read path (VIRTUAL only — STORED values
    /// are already materialized in `values` from the record). Cycles are rejected
    /// at CREATE (see `generated_column_loop`); the busy check here is a guard.
    fn eval_generated_in_order(
        &self,
        meta: &TableMeta,
        values: &mut [Value],
        recompute_stored: bool,
    ) -> Result<()> {
        let n = meta.columns.len();
        // Which generated columns this pass evaluates.
        let eval_set: Vec<bool> = (0..n)
            .map(|i| match &meta.generated[i] {
                Some((_, stored)) => recompute_stored || !*stored,
                None => false,
            })
            .collect();
        // Edges to the generated columns each expression references, in source
        // order (so cycle naming matches SQLite — the column whose expression
        // closes the cycle is the one reported).
        let mut deps: Vec<Vec<usize>> = alloc::vec![Vec::new(); n];
        for i in 0..n {
            if !eval_set[i] {
                continue;
            }
            let (expr, _) = meta.generated[i].as_ref().expect("eval_set => generated");
            walk::visit(expr, &mut |node| {
                if let Expr::Column {
                    table: None,
                    schema: None,
                    column,
                    ..
                } = node
                    && let Some(j) = meta
                        .columns
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case(column))
                    && eval_set[j]
                {
                    deps[i].push(j);
                }
            });
        }
        // Post-order DFS: 0 = unvisited, 1 = in-progress, 2 = done.
        let mut state = alloc::vec![0u8; n];
        for i in 0..n {
            if eval_set[i] && state[i] == 0 {
                self.eval_generated_dfs(i, meta, values, &deps, &mut state)?;
            }
        }
        Ok(())
    }

    /// One node of the generated-column dependency DFS: evaluate every
    /// referenced generated column first, then this one.
    fn eval_generated_dfs(
        &self,
        i: usize,
        meta: &TableMeta,
        values: &mut [Value],
        deps: &[Vec<usize>],
        state: &mut [u8],
    ) -> Result<()> {
        state[i] = 1;
        for k in 0..deps[i].len() {
            let j = deps[i][k];
            match state[j] {
                1 => {
                    return Err(Error::Error(format!(
                        "generated column loop on \"{}\"",
                        meta.columns[i].name
                    )));
                }
                0 => self.eval_generated_dfs(j, meta, values, deps, state)?,
                _ => {}
            }
        }
        let (expr, _) = meta.generated[i].as_ref().expect("eval_set => generated");
        let names: Vec<&str> = meta.columns.iter().map(|c| c.name.as_str()).collect();
        let v = self.vm_eval_row_expr(expr, &names, values)?;
        values[i] = meta.columns[i].affinity.coerce(v);
        state[i] = 2;
        Ok(())
    }

    /// The decoded layout of table `name` of the main database.
    /// `PRAGMA data_version` of the main database — SQLite's
    /// `SQLITE_FCNTL_DATA_VERSION`: stable for this connection, bumped when
    /// *another* connection commits. It starts at 1 and moves each time the
    /// file change counter differs from the one this connection's own writes
    /// or last read left behind (`dv_seen_cc`, updated after every `execute`),
    /// plus one for each WAL the pager opened.
    pub(super) fn vm_data_version(&self) -> i64 {
        // The *live* commit token: page 1's change counter, or in WAL mode
        // the wal-index state (a WAL commit need not rewrite page 1), which
        // the cached header does not see.
        let src = self.backend.source();
        src.refresh_commit_view();
        let cc = src.commit_token();
        match self.dv_seen_cc.get() {
            Some(prev) if prev != cc => {
                self.dv_counter.set(self.dv_counter.get().wrapping_add(1));
                self.dv_seen_cc.set(Some(cc));
            }
            None => self.dv_seen_cc.set(Some(cc)),
            _ => {}
        }
        // SQLite also counts each time the pager opened a WAL (its first
        // read on the new log resets the page cache): 2 on a WAL database
        // from the start, one more each time it enters WAL mode.
        self.dv_counter.get().wrapping_add(src.wal_opens() as i64)
    }

    /// The decoded layout of table `name` of the main database.
    fn table_meta(&self, name: &str) -> Result<Rc<TableMeta>> {
        if self.shared_cache.is_some() {
            self.shared_cache_read(name)?;
        }
        self.table_meta_in(&self.schema, name)
    }

    /// Like [`table_meta`](Self::table_meta) but resolving `name` in an explicit
    /// schema catalog (the `main` schema or an attached database's).
    ///
    /// Memoized in the catalog (SQLite keeps its resolved `Table` objects in
    /// the schema hash rather than re-deriving them per statement): the result
    /// is a pure function of the catalog, which a schema change replaces.
    fn table_meta_in(&self, schema: &Schema, name: &str) -> Result<Rc<TableMeta>> {
        let mut key = String::with_capacity(name.len() + 8);
        key.push_str("tmeta\0");
        key.push_str(name);
        schema.memo(&key, || self.build_table_meta(schema, name))
    }

    fn build_table_meta(&self, schema: &Schema, name: &str) -> Result<TableMeta> {
        // The schema catalog itself (`sqlite_schema` / `sqlite_master`, a
        // 5-column rowid table rooted at page 1).
        if is_main_schema_table(name) {
            return Ok(schema_table_meta());
        }
        let obj = schema
            .table(name)
            .ok_or_else(|| Error::Error(alloc::format!("no such table: {name}")))?;
        let sql = obj
            .sql
            .as_ref()
            .ok_or_else(|| Error::Corrupt("table has no CREATE statement".into()))?;
        let parsed = schema.parse_sql(sql)?;
        let Statement::CreateTable(ct) = &*parsed else {
            return Err(Error::Corrupt("schema sql is not CREATE TABLE".into()));
        };
        let columns: Vec<ColumnInfo> = ct
            .columns
            .iter()
            .map(|c| ColumnInfo {
                name: c.name.clone(),
                affinity: crate::func::ops::Affinity::from_type(c.type_name.as_deref()),
                collation: column_collation(&self.collations, c),
                hidden: false,
            })
            .collect();
        let defaults: Vec<Option<Expr>> = ct
            .columns
            .iter()
            .map(|c| {
                c.constraints.iter().find_map(|k| match k {
                    ColumnConstraint::Default(e, _) => Some(e.clone()),
                    _ => None,
                })
            })
            .collect();
        // A WITHOUT ROWID table has no rowid, so `INTEGER PRIMARY KEY` is an
        // ordinary column there (no rowid aliasing).
        let ipk = if ct.without_rowid {
            None
        } else {
            find_integer_primary_key(ct)
        };
        // Generated columns: `… AS (expr) [STORED|VIRTUAL]`.
        let generated: Vec<Option<(Expr, bool)>> = ct
            .columns
            .iter()
            .map(|c| {
                c.constraints.iter().find_map(|k| match k {
                    ColumnConstraint::Generated { expr, stored } => Some((expr.clone(), *stored)),
                    _ => None,
                })
            })
            .collect();
        // UNIQUE / PRIMARY KEY column sets that must be unique (the rowid IPK is
        // handled separately). Order matches SQLite's auto-index numbering.
        let unique = collect_unique_sets(ct, ipk);

        // WITHOUT ROWID: derive the PK-first storage order.
        let (without_rowid, storage_order, pk_len) = if ct.without_rowid {
            let pk_dir = primary_key_positions_dir(ct);
            if pk_dir.is_empty() {
                return Err(Error::Error(format!(
                    "PRIMARY KEY missing on table {}",
                    ct.name
                )));
            }
            let pk: Vec<usize> = pk_dir.iter().map(|(p, _)| *p).collect();
            // Storage order: PK columns first, then the remaining *stored*
            // columns (VIRTUAL generated columns are never written).
            let mut order = pk.clone();
            for (i, g) in generated.iter().enumerate() {
                let is_virtual = matches!(g, Some((_, false)));
                if !pk.contains(&i) && !is_virtual {
                    order.push(i);
                }
            }
            let pk_len = pk.len();
            (true, order, pk_len)
        } else {
            (false, Vec::new(), 0)
        };

        // STRICT tables: `ANY` columns have no affinity (values stored
        // exactly as supplied).
        let mut columns = columns;
        if ct.strict {
            for (col, c) in columns.iter_mut().zip(&ct.columns) {
                if strict_column_type(c.type_name.as_deref()).is_none_or(|t| t == StrictType::Any) {
                    col.affinity = crate::func::ops::Affinity::Blob; // ANY: store as-is
                }
            }
        }

        Ok(TableMeta {
            root: obj.rootpage,
            columns,
            defaults,
            unique,
            ipk,
            generated,
            without_rowid,
            storage_order,
            pk_len,
            wr_ipk_unnumbered: without_rowid && find_integer_primary_key(ct).is_some(),
        })
    }
}

#[derive(Clone)]
struct TableMeta {
    root: u32,
    columns: Vec<ColumnInfo>,
    /// Per-column `DEFAULT` expression, if declared (aligned with `columns`).
    defaults: Vec<Option<Expr>>,
    /// Column-index sets that must be UNIQUE (excludes the rowid IPK), each with
    /// its declared `ON CONFLICT` action (default `Abort`) and per-column `DESC`
    /// flags (aligned with the column positions; `true` = descending). The `DESC`
    /// flags order the auto-created `sqlite_autoindex_*` b-tree.
    unique: Vec<(Vec<usize>, OnConflict, Vec<bool>)>,
    ipk: Option<usize>,
    /// Per-column generated-column spec `(expr, stored)`, if the column is
    /// `… AS (expr) [STORED|VIRTUAL]`. `VIRTUAL` (stored = false) columns are not
    /// written to disk; `STORED` ones are. Aligned with `columns`.
    generated: Vec<Option<(Expr, bool)>>,
    /// `true` for a `WITHOUT ROWID` table (stored as a PK-clustered index b-tree
    /// rather than a rowid table b-tree).
    without_rowid: bool,
    /// For a `WITHOUT ROWID` table, the on-disk column order: PRIMARY KEY columns
    /// first (in key order), then the remaining columns in declared order. Empty
    /// for ordinary rowid tables. `pk_len` is how many leading entries are PK.
    storage_order: Vec<usize>,
    pk_len: usize,
    /// A `WITHOUT ROWID` table whose PRIMARY KEY is declared in the `INTEGER
    /// PRIMARY KEY` form: SQLite gives that PK no `sqlite_autoindex_*` number,
    /// so the autoindex numbering skips it (see [`TableMeta::autoindex_set`]).
    wr_ipk_unnumbered: bool,
}

/// Whether `name` refers to the main schema catalog table, which SQLite exposes
/// under both the modern `sqlite_schema` and the historical `sqlite_master`.
fn is_main_schema_table(name: &str) -> bool {
    name.eq_ignore_ascii_case("sqlite_schema") || name.eq_ignore_ascii_case("sqlite_master")
}

/// The pragmas graphite implements, spelled and ordered as sqlite's
/// `PRAGMA pragma_list` reports them (alphabetically). This is graphite's own
/// supported set — a subset of sqlite's `aPragmaName[]` — not a copy of a
/// particular sqlite build's list. Keep it in step with `run_pragma`'s arms.
/// The name of the internal per-statement savepoint (`run_dml_atomic`).
const STMT_SP: &str = "\u{0}graphite_stmt";

/// graphite's real compile-time options — the optional capabilities actually
/// built into this binary. Reported by `PRAGMA compile_options` using sqlite's
/// recognizable `ENABLE_*` spellings, but the *content* reflects graphite's own
/// feature set (never a copy of a particular sqlite build's list). Alphabetical.
pub(crate) fn compile_option_names() -> alloc::vec::Vec<&'static str> {
    let mut opts = alloc::vec![
        "ENABLE_DBSTAT_VTAB",
        "ENABLE_GEOPOLY",
        "ENABLE_JSON1",
        "ENABLE_MATH_FUNCTIONS",
        "ENABLE_RTREE",
    ];
    #[cfg(feature = "fts5")]
    opts.push("ENABLE_FTS5");
    #[cfg(feature = "unicode")]
    opts.push("ENABLE_ICU");
    opts.sort_unstable();
    opts
}

/// A synthetic [`TableMeta`] for the schema catalog (`sqlite_schema`): the
/// 5-column rowid table physically rooted at page 1. Read-only — writes are
/// rejected before reaching here.
fn schema_table_meta() -> TableMeta {
    let col = |n: &str, aff: crate::func::ops::Affinity| ColumnInfo {
        name: n.to_string(),
        affinity: aff,
        collation: crate::value::Collation::default(),
        hidden: false,
    };
    let columns = alloc::vec![
        col("type", crate::func::ops::Affinity::Text),
        col("name", crate::func::ops::Affinity::Text),
        col("tbl_name", crate::func::ops::Affinity::Text),
        col("rootpage", crate::func::ops::Affinity::Integer),
        col("sql", crate::func::ops::Affinity::Text),
    ];
    let n = columns.len();
    TableMeta {
        root: crate::schema::SCHEMA_ROOT_PAGE,
        columns,
        defaults: alloc::vec![None; n],
        unique: Vec::new(),
        ipk: None,
        generated: alloc::vec![None; n],
        without_rowid: false,
        storage_order: Vec::new(),
        pk_len: 0,
        wr_ipk_unnumbered: false,
    }
}

/// The rigid column type of a `STRICT` table column.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StrictType {
    Int,
    Real,
    Text,
    Blob,
    Any,
}

/// The `STRICT` rigid type for a declared type name, or `None` if the name is
/// not one of the six allowed (`INT`/`INTEGER`/`REAL`/`TEXT`/`BLOB`/`ANY`) — in
/// which case a `STRICT` table rejects the `CREATE`.
fn strict_column_type(type_name: Option<&str>) -> Option<StrictType> {
    let t = type_name?.trim();
    if t.eq_ignore_ascii_case("INT") || t.eq_ignore_ascii_case("INTEGER") {
        Some(StrictType::Int)
    } else if t.eq_ignore_ascii_case("REAL") {
        Some(StrictType::Real)
    } else if t.eq_ignore_ascii_case("TEXT") {
        Some(StrictType::Text)
    } else if t.eq_ignore_ascii_case("BLOB") {
        Some(StrictType::Blob)
    } else if t.eq_ignore_ascii_case("ANY") {
        Some(StrictType::Any)
    } else {
        None
    }
}

impl TableMeta {
    /// The UNIQUE / PRIMARY KEY column set behind `sqlite_autoindex_<t>_<n>`.
    fn autoindex_set(&self, n: usize) -> Option<&(Vec<usize>, OnConflict, Vec<bool>)> {
        let i = n.checked_sub(1)?;
        if !self.wr_ipk_unnumbered {
            return self.unique.get(i);
        }
        let pk = &self.storage_order[..self.pk_len.min(self.storage_order.len())];
        self.unique.iter().filter(|u| u.0 != pk).nth(i)
    }

    /// Whether column `i` is a VIRTUAL generated column (computed, never stored).
    fn is_virtual(&self, i: usize) -> bool {
        matches!(self.generated[i], Some((_, false)))
    }
}

impl Connection {}

impl crate::vm::vdbe::host::FuncHost for Connection {
    fn data_version(&self, i_db: i32) -> Option<i64> {
        Some(if i_db == 0 { self.vm_data_version() } else { 1 })
    }
    fn table_lock(&self, table: &str, write: bool) -> Result<()> {
        self.shared_cache_table_lock(table, write)
    }
    fn vm_autocommit(&self) -> bool {
        self.is_autocommit()
    }
    fn vm_savepoint_depth(&self) -> i32 {
        self.open_savepoints as i32
    }
    fn vm_select_can_write(&self) -> bool {
        matches!(self.backend, Backend::Write(_)) && !self.query_only
    }
    fn vtab_auth_take(&self) -> Option<Box<crate::vm::codegen::auth::AuthFn>> {
        self.auth_lend()
    }
    fn vtab_auth_restore(&self, cb: Box<crate::vm::codegen::auth::AuthFn>) {
        self.auth_unlend(cb);
    }
    fn vtab_stmt_epoch(&self) -> u64 {
        self.misc.stmt_epoch.get()
    }
    fn vtab_pragma_rows(
        &self,
        schema: Option<&str>,
        name: &str,
        arg: Option<&Value>,
    ) -> Option<Result<Vec<Vec<Value>>>> {
        // pragmaVtabFilter's `PRAGMA [%Q.]name[=%s|=%Q]`: a numeric argument
        // is spliced as is, anything else as a quoted string.
        let value = arg.map(|v| {
            Expr::literal(match v {
                Value::Integer(i) => Literal::Integer(*i),
                Value::Real(r) => Literal::Real(*r),
                other => Literal::Str(crate::func::ops::to_text(other)),
            })
        });
        let p = Pragma {
            schema: schema.map(String::from),
            name: String::from(name),
            value,
        };
        Some(self.vm_query_pragma(&p).map(|r| r.rows))
    }
    fn vtab_prepare(&self, sql: &str) -> Option<Result<crate::vm::vdbe::Vdbe>> {
        Some(self.misc_vtab_prepare(sql))
    }
    fn vtab_query(&self, sql: &str) -> Option<Result<Vec<Vec<Value>>>> {
        Some(self.misc_vtab_query(sql))
    }
    fn vtab_live_stmts(&self) -> Option<Vec<crate::vtab::vm_stmt::LiveStmt>> {
        Some(self.misc.stmts.borrow().clone())
    }
    fn vtab_carray(&self, var: i64) -> Option<Rc<crate::vtab::vm_carray::CArray>> {
        self.misc.carray(var)
    }
    fn vm_pointer_param(&self, var: i32) -> bool {
        let b = self.misc.carrays.borrow();
        !b.is_empty() && b.iter().any(|(v, _)| *v == i64::from(var))
    }
    fn last_insert_rowid(&self) -> i64 {
        self.last_insert_rowid.get()
    }
    fn changes(&self) -> i64 {
        self.changes.get()
    }
    fn total_changes(&self) -> i64 {
        self.total_changes.get()
    }
    fn case_sensitive_like(&self) -> bool {
        self.case_sensitive_like
    }
    fn next_random(&self) -> i64 {
        // SplitMix64: advance a 64-bit counter by the golden-ratio increment,
        // then avalanche. Good distribution, tiny state, no_std-friendly, and
        // works from any seed (including 0).
        let s = self.rng_state.get().wrapping_add(0x9E37_79B9_7F4A_7C15);
        self.rng_state.set(s);
        let mut z = s;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^= z >> 31;
        z as i64
    }
    fn call_udf(&self, name: &str, args: &[Value]) -> Option<Result<Value>> {
        if let Some(f) = self.functions.get(name) {
            return Some(f(args));
        }
        self.conn_functions.get(name).map(|f| f(self, args))
    }
    fn new_app_aggregate(&self, name: &str) -> Option<Box<dyn AggregateFunction>> {
        self.aggregates.get(name).map(|f| f())
    }
}

/// Whether a value is the given text (used to match `sqlite_schema` columns).
/// A commit vetoed by the commit hook: SQLite rolls the transaction back and
/// fails the statement with `SQLITE_CONSTRAINT_COMMITHOOK` (531), whose
/// message is the generic `constraint failed`.
fn commit_hook_veto() -> Error {
    Error::ConstraintCode(String::from("constraint failed"), 531)
}

// ─── R-Tree byte-compatible on-disk node format (D3c) ───────────────────────
//
// SQLite stores an R-Tree as a b-tree of fixed-size nodes in `<name>_node`
// (`nodeno INTEGER PRIMARY KEY, data`), with `<name>_rowid` (rowid → leaf nodeno)
// and `<name>_parent` (node → parent node) maps. A node blob is: 2-byte BE depth
// (the tree height; meaningful only in the root, nodeno 1, else 0) + 2-byte BE
// cell count, then cells, zero-padded to the node size. Each cell is an 8-byte BE
// key (leaf: rowid; interior: child nodeno) followed by `n_coord` 4-byte BE
// coordinates (f32 for `rtree`, i32 for `rtree_i32`), laid out per dimension as
// (min, max).
//
// graphite reuses its M1 reader to get the current entries, applies the
// insert/delete, then BULK-REBUILDS a valid tree and rewrites the three shadow
// tables. SQLite reads any structurally-valid R-Tree (rtreecheck does not require
// a particular shape), so a simple balanced bulk build is byte-readable without
// reproducing SQLite's incremental quadratic-split tree shape.

/// The conventional `<path>-journal` companion file name.
fn journal_path(path: &str) -> String {
    let mut p = String::from(path);
    p.push_str("-journal");
    p
}

/// The conventional `<path>-wal` companion file name.
fn wal_path(path: &str) -> String {
    let mut p = String::from(path);
    p.push_str("-wal");
    p
}

/// Split a `;`-separated SQL script into trimmed statement slices for
/// [`Connection::execute_batch`]. Reuses the tokenizer, so string literals and
/// `--`/`/* */` comments never split a statement, and tracks `BEGIN…END` /
/// `CASE…END` nesting so a `;` inside a trigger body or `CASE` expression is not
/// a boundary. A leading `BEGIN` (transaction control) does not open a block —
/// only a mid-statement one (e.g. `CREATE TRIGGER … BEGIN`) does. Comment-only
/// and empty segments are dropped.
fn split_sql_script(sql: &str) -> Vec<&str> {
    let toks = match sql::token::tokenize(sql) {
        Ok(t) => t,
        // Let the caller surface the real parse error on the whole input.
        Err(_) => return alloc::vec![sql.trim()],
    };
    let mut out = Vec::new();
    let mut depth: u32 = 0;
    let mut seg_start = 0usize;
    let mut seen = false;
    for sp in &toks {
        match &sp.token {
            sql::token::Token::Semicolon if depth == 0 => {
                if seen {
                    out.push(sql[seg_start..sp.start].trim());
                }
                seg_start = sp.end;
                seen = false;
            }
            sql::token::Token::Word(w) => {
                match w.to_ascii_uppercase().as_str() {
                    "BEGIN" if seen => depth += 1,
                    "CASE" => depth += 1,
                    "END" => depth = depth.saturating_sub(1),
                    _ => {}
                }
                seen = true;
            }
            _ => seen = true,
        }
    }
    if seen {
        out.push(sql[seg_start..].trim());
    }
    out
}

/// Whether a statement opens a write transaction against a database, and so is
/// refused under `PRAGMA query_only = ON`. This mirrors SQLite, which blocks
/// every DML and schema change plus `VACUUM` and `ANALYZE` (the latter writes
/// `sqlite_stat1`), while letting `SELECT`, `PRAGMA`, `ATTACH`/`DETACH`, and
/// transaction/savepoint control through. `REINDEX` is intentionally excluded:
/// graphite models it as a no-op (indexes are kept current on every write), so
/// it never opens a write transaction here — the lone residual versus SQLite,
/// which blocks a `REINDEX` that would actually rebuild an existing index.
fn statement_writes_db(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::CreateTable(_)
            | Statement::CreateIndex(_)
            | Statement::CreateView(_)
            | Statement::CreateVirtualTable(_)
            | Statement::CreateTrigger(_)
            | Statement::Drop(_)
            | Statement::Alter(_)
            | Statement::Vacuum { .. }
            | Statement::Analyze(_)
    )
}

/// The `sqlite_` name prefix is reserved for SQLite's own catalog objects
/// (`sqlite_sequence`, `sqlite_stat1`, the implicit `sqlite_autoindex_*`, …).
/// A user `CREATE TABLE/INDEX/VIEW/TRIGGER/VIRTUAL TABLE` — or an
/// `ALTER … RENAME TO` — that names a new object with this prefix is rejected
/// (case-insensitively), preserving the name exactly as the user wrote it.
/// Internal catalog creations call the `exec_create_*` helpers directly and so
/// bypass this check, which only guards the user statement-dispatch path.
fn reject_reserved_name(name: &str) -> Result<()> {
    if name.len() >= 7 && name[..7].eq_ignore_ascii_case("sqlite_") {
        return Err(Error::Error(format!(
            "object name reserved for internal use: {name}"
        )));
    }
    Ok(())
}

/// The declared collating sequence of a column (`COLLATE name`), `BINARY` if
/// none or unrecognized.
fn column_collation(
    colls: &crate::collation::Collations,
    col: &ColumnDef,
) -> crate::value::Collation {
    col.constraints
        .iter()
        .find_map(|c| match c {
            ColumnConstraint::Collate(name) => colls.locate(name, 1),
            _ => None,
        })
        .unwrap_or_default()
}

/// The UNIQUE / non-rowid PRIMARY KEY column-index sets of a table, in
/// declaration order (column-level constraints first, in column order, then
/// table-level constraints). This is exactly the order SQLite numbers its
/// `sqlite_autoindex_<table>_<n>` automatic indexes.
fn collect_unique_sets(
    ct: &CreateTable,
    ipk: Option<usize>,
) -> Vec<(Vec<usize>, OnConflict, Vec<bool>)> {
    let col_pos = |name: &str| {
        ct.columns
            .iter()
            .position(|c| c.name.eq_ignore_ascii_case(name))
    };
    // Each unique set carries its declared `ON CONFLICT` action (default `Abort`),
    // applied when an INSERT/UPDATE without its own `OR <action>` violates it, and
    // its per-column `DESC` flags (aligned with the positions) that order the
    // auto-created `sqlite_autoindex_*` b-tree.
    let mut unique: Vec<(Vec<usize>, OnConflict, Vec<bool>)> = Vec::new();
    for (i, c) in ct.columns.iter().enumerate() {
        for k in &c.constraints {
            match k {
                // A column-level `UNIQUE` has no direction syntax (always ASC).
                ColumnConstraint::Unique(oc) => {
                    unique.push((alloc::vec![i], *oc, alloc::vec![false]))
                }
                // A column-level `PRIMARY KEY [ASC|DESC]` on a non-rowid-alias
                // column builds an auto UNIQUE index honouring the direction.
                ColumnConstraint::PrimaryKey {
                    on_conflict,
                    descending,
                    ..
                } if Some(i) != ipk => {
                    unique.push((alloc::vec![i], *on_conflict, alloc::vec![*descending]))
                }
                _ => {}
            }
        }
    }
    for tc in &ct.constraints {
        let (cols, oc): (Vec<(&str, bool)>, OnConflict) = match tc {
            TableConstraint::Unique(n, oc) => {
                (n.iter().map(|(nm, d)| (nm.as_str(), *d)).collect(), *oc)
            }
            TableConstraint::PrimaryKey(n, oc) => {
                (n.iter().map(|(nm, d)| (nm.as_str(), *d)).collect(), *oc)
            }
            _ => continue,
        };
        let idxs: Option<Vec<usize>> = cols.iter().map(|(n, _)| col_pos(n)).collect();
        if let Some(set) = idxs {
            // Skip a single-column PK that is the rowid alias.
            if !(set.len() == 1 && Some(set[0]) == ipk) {
                let descs: Vec<bool> = cols.iter().map(|(_, d)| *d).collect();
                unique.push((set, oc, descs));
            }
        }
    }
    unique
}

/// The auto-vacuum mode recorded in a database header: 0 = NONE, 1 = FULL,
/// 2 = INCREMENTAL. Auto-vacuum is on iff the largest-root-page field is
/// non-zero; the incremental-vacuum flag then selects the mode.
fn auto_vacuum_mode(header: &crate::format::DatabaseHeader) -> u32 {
    if header.largest_root_page == 0 {
        0
    } else if header.incremental_vacuum == 0 {
        1
    } else {
        2
    }
}

/// The inverse of [`permute_row`]: storage order back to declared column order.
/// Only ever runs on a value read back from a `WITHOUT ROWID` clustered index, so
/// it also realifies an integer-serialized `REAL`-column value (see
/// [`promote_real_columns`]).
fn unpermute_row(meta: &TableMeta, storage: Vec<Value>) -> Vec<Value> {
    let mut row = alloc::vec![Value::Null; meta.columns.len()];
    for (k, &col) in meta.storage_order.iter().enumerate() {
        if let Some(v) = storage.get(k) {
            row[col] = v.clone();
        }
    }
    promote_real_columns(meta, &mut row);
    row
}

/// The column positions of a table's PRIMARY KEY, in key order (column-level
/// `PRIMARY KEY` or a table-level `PRIMARY KEY(...)`). Empty if none.
fn primary_key_positions(ct: &CreateTable) -> Vec<usize> {
    primary_key_positions_dir(ct)
        .into_iter()
        .map(|(p, _)| p)
        .collect()
}

/// Like [`primary_key_positions`] but pairs each PK column position with its
/// declared `DESC` flag (`true` = descending). The direction comes from a
/// column-level `PRIMARY KEY DESC` or from each column's `ASC`/`DESC` in a
/// table-level `PRIMARY KEY(col …)`. Used to order a `WITHOUT ROWID` table's
/// clustered b-tree; secondary auto-indexes ignore it (a separate deferral).
fn primary_key_positions_dir(ct: &CreateTable) -> Vec<(usize, bool)> {
    for (i, c) in ct.columns.iter().enumerate() {
        if let Some(descending) = c.constraints.iter().find_map(|k| match k {
            ColumnConstraint::PrimaryKey { descending, .. } => Some(*descending),
            _ => None,
        }) {
            return alloc::vec![(i, descending)];
        }
    }
    for tc in &ct.constraints {
        if let TableConstraint::PrimaryKey(cols, _) = tc {
            let pos: Option<Vec<(usize, bool)>> = cols
                .iter()
                .map(|(n, desc)| {
                    ct.columns
                        .iter()
                        .position(|c| c.name.eq_ignore_ascii_case(n))
                        .map(|p| (p, *desc))
                })
                .collect();
            if let Some(pos) = pos {
                return pos;
            }
        }
    }
    Vec::new()
}

/// Parse the `<n>` from `sqlite_autoindex_<table>_<n>` (1-based), if `name` is an
/// automatic index for `table`.
fn autoindex_number(name: &str, table: &str) -> Option<usize> {
    let prefix = alloc::format!("sqlite_autoindex_{table}_");
    name.strip_prefix(&prefix)?.parse::<usize>().ok()
}

fn find_integer_primary_key(ct: &CreateTable) -> Option<usize> {
    for (i, c) in ct.columns.iter().enumerate() {
        let is_integer = c
            .type_name
            .as_deref()
            .is_some_and(|t| t.eq_ignore_ascii_case("integer"));
        // A column-level `INTEGER PRIMARY KEY` is the rowid alias — EXCEPT when it
        // carries the `DESC` keyword, which sqlite treats as an ordinary table
        // (the column gets its own index and the rowid is auto-assigned). `ASC`
        // and the table-level `PRIMARY KEY(col)` form remain aliases.
        let is_pk_alias = c.constraints.iter().any(|k| {
            matches!(
                k,
                ColumnConstraint::PrimaryKey {
                    descending: false,
                    ..
                }
            )
        });
        if is_integer && is_pk_alias {
            return Some(i);
        }
    }
    // Table-level single-column PRIMARY KEY over an INTEGER column.
    for tc in &ct.constraints {
        if let TableConstraint::PrimaryKey(cols, _) = tc
            && cols.len() == 1
            && let Some(i) = ct.columns.iter().position(|c| c.name == cols[0].0)
            && ct.columns[i]
                .type_name
                .as_deref()
                .is_some_and(|t| t.eq_ignore_ascii_case("integer"))
        {
            return Some(i);
        }
    }
    None
}

/// A column of a [`TableMeta`].
#[derive(Debug, Clone)]
pub(crate) struct ColumnInfo {
    /// The column's name.
    pub name: String,
    /// The column's type affinity (Blob/NONE when unknown).
    pub affinity: crate::func::ops::Affinity,
    /// The column's declared collating sequence (`BINARY` by default).
    pub collation: crate::value::Collation,
    /// A hidden column (e.g. `json_each`'s `json`/`root` input columns) is
    /// resolvable by name but excluded from `*` / `tbl.*` expansion.
    pub hidden: bool,
}

fn promote_real_columns(meta: &TableMeta, values: &mut [Value]) {
    for (i, col) in meta.columns.iter().enumerate() {
        if col.affinity == crate::func::ops::Affinity::Real
            && let Value::Integer(n) = values[i]
        {
            values[i] = Value::Real(n as f64);
        }
    }
}
